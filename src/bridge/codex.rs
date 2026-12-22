//! Codex app-server receiver for visible local desktop threads.
//!
//! Each delivery uses the supported stdio app-server protocol, so Codex owns
//! thread persistence and the desktop app can discover the resulting session.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);

struct AppServer {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<String>,
    next_id: u64,
    deadline: Instant,
    active_thread: Option<String>,
    active_turn: Option<String>,
    pending_turn_events: Vec<Value>,
    completed_messages: Vec<Value>,
    completed_turn: Option<Value>,
}

impl AppServer {
    fn spawn(home: &Path, workspace: &Path) -> Result<Self, String> {
        let executable = codex_executable()?;
        let mut command = Command::new(executable);
        command.args([
            "app-server",
            "--stdio",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--disable",
            "multi_agent_v2",
            "-c",
            r#"web_search="disabled""#,
        ]);
        // Apply overrides to this process alone, then require the server's effective inventory
        // to confirm all MCP servers are disabled before submitting any user text.
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
        for line in config.lines() {
            if let Some(name) = line
                .trim()
                .strip_prefix("[mcp_servers.")
                .and_then(|s| s.strip_suffix(']'))
            {
                if !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    command
                        .arg("-c")
                        .arg(format!("mcp_servers.{name}.enabled=false"));
                }
            }
        }
        command
            .current_dir(workspace)
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_INTERNAL_ORIGINATOR_OVERRIDE")
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("Could not start the Codex app server: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Codex app server has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Codex app server has no stdout".to_string())?;
        let (tx, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            child,
            stdin: Some(stdin),
            messages,
            next_id: 1,
            deadline: Instant::now() + RESPONSE_TIMEOUT,
            active_thread: None,
            active_turn: None,
            pending_turn_events: Vec::new(),
            completed_messages: Vec::new(),
            completed_turn: None,
        })
    }

    fn write_message(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "Codex app server stdin is closed".to_string())?;
        serde_json::to_writer(&mut *stdin, message)
            .map_err(|e| format!("Could not encode app-server request: {e}"))?;
        stdin
            .write_all(b"\n")
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("Could not write to Codex app server: {e}"))
    }

    fn next_message(&self) -> Result<Value, String> {
        let line = match self.messages.recv_timeout(
            self.deadline
                .checked_duration_since(Instant::now())
                .ok_or("Codex delivery timed out")?,
        ) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                return Err("Timed out waiting for the Codex app server".to_string())
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("Codex app server closed its output".to_string())
            }
        };
        serde_json::from_str(&line).map_err(|e| format!("Codex app server sent invalid JSON: {e}"))
    }

    fn handle_event(&mut self, message: &Value) -> Result<(), String> {
        if let (Some(id), Some(method)) = (
            message.get("id"),
            message.get("method").and_then(Value::as_str),
        ) {
            // Approval requests require a human decision; this receiver cannot
            // answer them without an interactive surface, so fail closed.
            return self.write_message(&json!({
                "id": id,
                "error": {"code": -32601, "message": format!("Hive receiver cannot answer app-server request {method}")}
            }));
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(params) = message.get("params") else {
            return Ok(());
        };
        if params.get("threadId").and_then(Value::as_str) != self.active_thread.as_deref() {
            return Ok(());
        }
        if method != "item/completed" && method != "turn/completed" {
            return Ok(());
        }
        if self.active_turn.is_none() {
            self.pending_turn_events.push(message.clone());
            return Ok(());
        }
        self.record_turn_event(method, params);
        Ok(())
    }

    fn record_turn_event(&mut self, method: &str, params: &Value) {
        let event_turn = if method == "turn/completed" {
            params
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
        } else {
            params.get("turnId").and_then(Value::as_str)
        };
        if event_turn != self.active_turn.as_deref() {
            return;
        }
        if method == "item/completed" {
            if let Some(item) = params.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                    self.completed_messages.push(item.clone());
                }
            }
        } else if let Some(turn) = params.get("turn") {
            self.completed_turn = Some(turn.clone());
        }
    }

    fn expect_turn(&mut self, turn_id: String) {
        self.active_turn = Some(turn_id);
        for event in std::mem::take(&mut self.pending_turn_events) {
            let method = event.get("method").and_then(Value::as_str).unwrap_or("");
            if let Some(params) = event.get("params") {
                self.record_turn_event(method, params);
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_message(&json!({"id": id, "method": method, "params": params}))?;
        loop {
            let message = self.next_message()?;
            if message.get("id") == Some(&json!(id)) {
                if let Some(error) = message.get("error") {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("request failed");
                    return Err(format!("Codex app-server {method}: {detail}"));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_event(&message)?;
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_message(&json!({"method": method, "params": params}))
    }

    fn wait_for_turn(&mut self) -> Result<String, String> {
        while self.completed_turn.is_none() {
            let message = self.next_message()?;
            self.handle_event(&message)?;
        }
        let turn = self.completed_turn.as_ref().unwrap();
        let status = turn
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if status != "completed" {
            let detail = turn
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(status);
            return Err(format!("Codex turn did not complete: {detail}"));
        }
        let items = turn.get("items").and_then(Value::as_array);
        let reply = items
            .and_then(|items| final_agent_message(items))
            .or_else(|| final_agent_message(&self.completed_messages))
            .unwrap_or_default();
        if reply.trim().is_empty() {
            return Err("Codex completed without a text reply".to_string());
        }
        Ok(reply.trim().to_string())
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn codex_executable() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        let package = if cfg!(target_arch = "aarch64") {
            "codex-win32-arm64"
        } else {
            "codex-win32-x64"
        };
        let triple = if cfg!(target_arch = "aarch64") {
            "aarch64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-msvc"
        };
        candidates.push(
            appdata
                .join("npm")
                .join("node_modules")
                .join("@openai")
                .join("codex")
                .join("node_modules")
                .join("@openai")
                .join(package)
                .join("vendor")
                .join(triple)
                .join("bin")
                .join("codex.exe"),
        );
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles").map(PathBuf::from) {
        let windows_apps = program_files.join("WindowsApps");
        if let Ok(entries) = std::fs::read_dir(windows_apps) {
            let mut packages: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|name| name.starts_with("OpenAI.Codex_"))
                })
                .collect();
            packages.sort();
            packages.reverse();
            candidates.extend(
                packages
                    .into_iter()
                    .map(|package| package.join("app").join("resources").join("codex.exe")),
            );
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            "Codex native CLI was not found in its supported install locations".to_string()
        })
}

fn final_agent_message(items: &[Value]) -> Option<String> {
    let messages: Vec<&Value> = items
        .iter()
        .filter(|item| {
            item.get("type").and_then(Value::as_str) == Some("agentMessage")
                && item
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .collect();
    messages
        .iter()
        .rev()
        .find(|item| item.get("phase").and_then(Value::as_str) == Some("final_answer"))
        .or_else(|| messages.last())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Send one user message to a Codex desktop-visible local thread and return its id and reply.
/// A `thread` is resumed as-is; callers must supply only IDs they recorded as Hive-created.
pub fn deliver(
    home: &Path,
    workspace: &Path,
    thread: Option<&str>,
    text: &str,
    mut record: impl FnMut(&str, Option<&str>) -> Result<(), String>,
) -> Result<(String, String), String> {
    if text.trim().is_empty() {
        return Err("Message text is empty".to_string());
    }
    if !home.is_dir() {
        return Err(format!(
            "Codex home {} does not exist; refusing profile fallback",
            home.display()
        ));
    }
    let home = std::fs::canonicalize(home)
        .map_err(|e| format!("Could not resolve Codex home {}: {e}", home.display()))?;
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|e| format!("Could not resolve workspace {}: {e}", workspace.display()))?;
    let mut server = AppServer::spawn(&home, &workspace)?;
    server.request(
        "initialize",
        json!({
            "clientInfo": {"name": "hive", "title": "Hive", "version": env!("CARGO_PKG_VERSION")}
        }),
    )?;
    server.notify("initialized", json!({}))?;

    let workspace_text = workspace.to_string_lossy().into_owned();
    let mut params =
        json!({"cwd":workspace_text,"sandbox":"read-only","approvalPolicy":"on-request"});
    let op = if let Some(id) = thread {
        if !super::uuid(id) {
            return Err("Invalid Codex thread".into());
        }
        params["threadId"] = json!(id);
        "thread/resume"
    } else {
        "thread/start"
    };
    let response = server.request(op, params)?;
    let thread_id = response["thread"]["id"]
        .as_str()
        .filter(|id| super::uuid(id))
        .ok_or("Missing Codex thread ID")?
        .to_owned();
    if thread.is_some_and(|id| id != thread_id) {
        return Err("Unexpected Codex thread".into());
    }
    if response["approvalPolicy"] != "on-request"
        || response["sandbox"]["type"] != "readOnly"
        || response["sandbox"]["networkAccess"] != false
        || response["thread"]["cwd"]
            .as_str()
            .and_then(|s| std::fs::canonicalize(s).ok())
            .as_ref()
            != Some(&workspace)
    {
        return Err("Codex workspace or sandbox mismatch. Nothing sent.".into());
    }
    let inventory = server.request(
        "mcpServerStatus/list",
        json!({"threadId":thread_id,"limit":100}),
    )?;
    if !inventory["nextCursor"].is_null()
        || inventory["data"]
            .as_array()
            .is_none_or(|rows| rows.iter().any(|row| row["runtimeStatus"] != "disabled"))
    {
        return Err("Unexpected Codex MCP access. Nothing sent.".into());
    }
    record(&thread_id, None)?;
    server.active_thread = Some(thread_id.clone());
    let turn = server.request(
        "turn/start",
        json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": text}]
        }),
    )?;
    let turn_id = turn
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Codex app server did not return the started turn id".to_string())?;
    record(&thread_id, Some(turn_id))?;
    server.expect_turn(turn_id.to_string());
    let reply = server.wait_for_turn()?;
    Ok((thread_id, reply))
}
