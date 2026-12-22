//! The Antigravity App launches this process. Only this process gets its agentapi context.
//! No shell, open port, keyboard, focus change, or access to the app's credentials.
#![windows_subsystem = "windows"]
#[path = "../fsutil.rs"]
#[allow(dead_code)]
mod fsutil;
use serde_json::{json, Value};
use std::{
    env, fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
fn save(path: &Path, data: Value) -> bool {
    fsutil::write_atomic(path, data.to_string().as_bytes()).is_ok()
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn call(bin: &Path, args: &[&str]) -> Result<Value, String> {
    let mut child = Command::new(bin)
        .arg("agentapi")
        .args(args)
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "agentapi unavailable")?;
    let output = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut v = Vec::new();
        let _ = output.take(1048576).read_to_end(&mut v);
        v
    });
    let start = std::time::Instant::now();
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(35) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("agentapi timeout. Check the thread before resending".into());
        }
        std::thread::sleep(Duration::from_millis(80));
    };
    let data = reader.join().unwrap_or_default();
    let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    if !status.success() || v.get("error").is_some() {
        let e = v["error"].as_str().unwrap_or("");
        return Err(if e.contains("project") {
            "Antigravity rejected the project"
        } else if e.contains("ermission") {
            "Antigravity permission denied"
        } else {
            "agentapi did not confirm delivery"
        }
        .into());
    }
    if v.get("response").is_none_or(Value::is_null) {
        return Err("No valid agentapi response. Check the app".into());
    }
    Ok(v)
}
// Only acknowledge an app event written by this sidecar, matching the request itself.
fn event<F: Fn(&Value) -> bool>(since: SystemTime, test: F) -> Result<Value, String> {
    let base = PathBuf::from(env::var_os("USERPROFILE").ok_or("No user profile")?)
        .join(".gemini/antigravity/sidecar_data/hive-bridge/events");
    for _ in 0..12 {
        let mut paths = fs::read_dir(&base)
            .map_err(|_| "No provider events")?
            .flatten()
            .map(|e| e.path())
            .collect::<Vec<_>>();
        paths.sort();
        for file in paths.iter().rev().take(10) {
            if file
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < since)
            {
                continue;
            }
            if let Some(v) = read(file) {
                if v["error"] == "" && test(&v["payload"]) {
                    return Ok(v["payload"].clone());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150))
    }
    Err("No matching Antigravity event. Check the conversation before sending again".into())
}
fn app_project() -> Result<String, String> {
    let g = PathBuf::from(env::var_os("USERPROFILE").ok_or("No profile")?).join(".gemini/config");
    let cfg = read(&g.join("config.json")).ok_or("Cannot read Antigravity config")?;
    let a = &cfg["sidecars"]["hive-bridge"];
    let id = a["projectId"]
        .as_str()
        .filter(|s| uuid(s))
        .ok_or("Missing Hive sidecar project")?;
    let project = read(&g.join("projects").join(format!("{id}.json"))).ok_or("No app project")?;
    if a["enabled"] != true
        || project["sidecar"]["sidecarId"] != "hive-bridge"
        || project["id"] != id
    {
        return Err("Wrong app project".into());
    }
    Ok(id.to_owned())
}
fn handle(dir: &Path, bin: &Path, j: &Value) -> Result<Value, String> {
    let route = j["route"]
        .as_str()
        .filter(|s| valid(s))
        .ok_or("invalid route")?;
    let req = j["request"]
        .as_str()
        .filter(|s| valid(s))
        .ok_or("invalid request")?;
    let r = read(&dir.join("routes").join(format!("{route}.json"))).ok_or("route missing")?;
    let text = j["text"]
        .as_str()
        .filter(|s| s.starts_with("[Hive ") && s.len() <= 16000 && !s.contains('\0'))
        .ok_or("invalid message")?;
    if dir.join("paused").exists()
        || r["app"] != "antigravity"
        || r["thread"] != j["thread"]
        || r["bound"] != j["bound"]
        || r["pending"] != req
        || j["expires"]
            .as_u64()
            .is_none_or(|t| t < now() || t > now() + 60)
    {
        return Err("stale request or changed route".into());
    }
    let id = r["thread"].as_str().ok_or("bad thread")?;
    let project = app_project()?;
    if r["account"] != "desktop" || r["provider_project"] != project {
        return Err("Receiver project changed".into());
    }
    let bound = r["bound"]
        .as_str()
        .filter(|s| valid(s))
        .ok_or("Invalid binding")?;
    let receipt =
        read(&dir.join("messages").join(format!("{bound}.{req}.json"))).ok_or("Missing receipt")?;
    let marker = receipt["marker"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Missing marker")?;
    if receipt["state"] != "dispatching"
        || receipt["route"] != route
        || receipt["thread"] != id
        || !text.starts_with(marker)
    {
        return Err("Receipt mismatch".into());
    }
    let since = SystemTime::now();
    let tid = if id.is_empty() {
        if r["owned"] != true {
            return Err("Invalid new thread".into());
        }
        call(
            bin,
            &[
                "new-conversation",
                &format!("--title=Hive Bridge - {route}"),
                text,
            ],
        )?;
        let data = event(since, |p| p["newConversation"]["prompt"] == text)?;
        data["newConversation"]["conversationId"]
            .as_str()
            .filter(|s| uuid(s))
            .ok_or("No new conversation ID")?
            .to_owned()
    } else {
        if !uuid(id) {
            return Err("invalid destination".into());
        }
        let before = now();
        call(bin, &["get-conversation-metadata", id])?;
        let data = event(since, |p| {
            p["conversationMetadata"]["metadata"]["rootConversationId"] == id
        })?;
        let meta = &data["conversationMetadata"]["metadata"];
        if meta["parentConversationId"] != ""
            || (r["owned"] == true && meta["projectId"] != project)
        {
            return Err("Conversation project mismatch".into());
        }
        if dir.join("paused").exists()
            || now().abs_diff(before) > 30
            || j["expires"].as_u64().is_none_or(|e| now() > e)
        {
            return Err("paused or expired".into());
        }
        call(bin, &["send-message", "--as-user", id, text])?;
        event(since, |p| {
            p["sendMessage"]["recipientId"] == id && p["sendMessage"]["content"] == text
        })?;
        id.to_string()
    };
    Ok(json!({"thread":tid,"accepted":true}))
}
fn recover(dir: &Path) -> bool {
    let file = dir.join("claimed.json");
    if !file.exists() {
        return true;
    }
    let Some(j) = read(&file) else { return false };
    let ack = dir.join("ack.json");
    if !read(&ack).is_some_and(|v| v["token"] == j["token"])
        && !save(
            &ack,
            json!({"token":j["token"],"response":{"error":"Receiver stopped mid-delivery. Check the chat. No retry."}}),
        )
    {
        return false;
    }
    fs::remove_file(file).is_ok()
}
fn main() {
    if env::var_os("ANTIGRAVITY_LS_ADDRESS").is_none() {
        return;
    }
    let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return;
    };
    let dir = local.join("Hive/Bridge");
    let bin = local.join("Programs/antigravity/resources/bin/language_server.exe");
    if fs::create_dir_all(&dir).is_err() || !bin.is_file() {
        return;
    }
    let Some(_lock) = fsutil::lock(&dir.join("receiver")) else {
        return;
    };
    if !recover(&dir) {
        return;
    }
    let pending = dir.join("dispatch.json");
    let mut last = 0;
    loop {
        if dir.join("stop-receiver").exists() {
            let _ = fs::remove_file(dir.join("online.json"));
            break;
        }
        if now().saturating_sub(last) >= 5 {
            last = now();
            save(
                &dir.join("online.json"),
                json!({"at":last,"pid":std::process::id()}),
            );
        }
        if pending.exists() && !dir.join("claimed.json").exists() {
            let file = dir.join("claimed.json");
            if fs::rename(&pending, &file).is_ok() {
                if let Some(j) = read(&file) {
                    let response = handle(&dir, &bin, &j).unwrap_or_else(|e| json!({"error":e}));
                    if !save(
                        &dir.join("ack.json"),
                        json!({"token":j["token"],"response":response}),
                    ) {
                        break;
                    }
                }
                let _ = fs::remove_file(&file);
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_ids() {
        assert!(uuid("12345678-1234-1234-1234-123456789abc"));
        assert!(!uuid("--model=anything"));
        assert!(!valid("../escape"));
        assert!(!valid(""));
        assert!(!valid("bad:route"));
    }
    #[test]
    fn unknown_route_never_starts_provider() {
        assert!(handle(
            Path::new("missing"),
            Path::new("missing"),
            &json!({"route":"x","request":"test"})
        )
        .is_err());
    }
}
