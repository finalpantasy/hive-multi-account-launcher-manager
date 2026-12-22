//! Claude Code CLI sessions are resumable from the Code tab's /resume picker.
//! Never launch a window, take over an existing Desktop chat, or switch accounts.
use super::{uuid, Res};
use std::{
    env,
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub fn executable() -> Res<PathBuf> {
    let exe = PathBuf::from(env::var_os("USERPROFILE").ok_or("No Windows profile")?)
        .join(".local/bin/claude.exe");
    if !exe.is_file() {
        return Err("No native Claude Code installation".into());
    }
    if [
        "CLAUDE_CONFIG_DIR",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|key| env::var_os(key).is_some())
    {
        return Err(
            "Claude profile override present. Only the default local CLI is enrolled.".into(),
        );
    }
    Ok(exe)
}
pub fn check(tid: &str) -> Res<()> {
    if !uuid(tid) {
        return Err("Bad Claude session".into());
    }
    let cfg = crate::load().ok_or("Hive settings unavailable")?;
    if cfg
        .accounts
        .iter()
        .any(|a| crate::claude::chats(&cfg, a).iter().any(|c| c.cli == tid))
    {
        return Err(
            "Already opened in Claude Desktop. Use a bound Desktop listener instead.".into(),
        );
    }
    Ok(())
}
pub fn send(workspace: &Path, name: &str, tid: &str, first: bool, msg: &str) -> Res<String> {
    let mut c = Command::new(executable()?);
    c.args([
        "-p",
        "--output-format",
        "json",
        "--tools",
        "",
        "--strict-mcp-config",
        "--setting-sources",
        "user",
        "--max-turns",
        "1",
    ]);
    if first {
        c.args([
            "--session-id",
            tid,
            "--name",
            &format!("Hive Bridge - {name}"),
        ]);
    } else {
        c.args(["--resume", tid]);
    }
    let mut child = c
        .current_dir(workspace)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Cannot start Claude Code")?;
    let out = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.take(4194304).read_to_end(&mut bytes);
        bytes
    });
    if child
        .stdin
        .take()
        .unwrap()
        .write_all(msg.as_bytes())
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Claude Code input failed".into());
    }
    let start = Instant::now();
    loop {
        if let Ok(Some(s)) = child.try_wait() {
            if !s.success() {
                return Err(
                    "Claude Code failed. Check local sign-in or session availability.".into(),
                );
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(240) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Claude Code timed out".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let v: serde_json::Value = serde_json::from_slice(&reader.join().unwrap_or_default())
        .map_err(|_| "Malformed Claude Code reply")?;
    if v["session_id"] != tid || v["is_error"] != false || v["subtype"] != "success" {
        return Err("Claude Code did not confirm this session".into());
    }
    v["result"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Missing Claude Code reply".into())
}
