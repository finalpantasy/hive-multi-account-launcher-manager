//! Kimi Code (Moonshot's coding agent app): one row, token counts and cost, chats, alerts and memory.
//!
//! Everything comes from Kimi Code's own files under `%USERPROFILE%\.kimi-code` (or `$KIMI_CODE_HOME`)
//! and works offline. Hive never reads its sign-in data (`credentials\`, `server.token`, `device_id`)
//! and never opens the network. Hive never writes to Kimi's files except the one marked block of the
//! memory switch in `AGENTS.md`.
//!
//! - `sessions\<workspace>\session_<id>\state.json`: the chat's title, folder and archived flag.
//! - `sessions\<workspace>\session_<id>\agents\<main|agent-n>\wire.jsonl`: one JSON event per line.
//!   `main` is the chat itself; `agent-n` are helper agents (subagents, goal agents) of the same chat.
//! - `projects.json` / `workspaces.json`: workspace id to folder.
//!
//! Field meanings were proven on real records (checked 2026-11-26), numbers only:
//! - `usage.record` carries `usage: {inputOther, output, inputCacheRead, inputCacheCreation}` once per
//!   model call. `inputOther` is the uncached input; the cached part is separate. Proof: the
//!   `token_counting.measured` line right after a call equals `inputOther + inputCacheRead + output`
//!   of that call (4232 + 168704 + 155 = 173091; 466 + 172800 + 147 = 173413; 7103 + 173056 + 178 = 180337).
//!   So `token_counting.measured`, `token_counting.turn_recorded` and the `usage` of `step.end` events are
//!   derived views of the same calls: Hive counts `usage.record` only.
//! - A helper agent's calls are written once, in its own `agents\agent-n\wire.jsonl`. The parent's
//!   `subagent.completed` event repeats their sum (agent-0: 13 records, 110616 + 14926 + 775936 = the
//!   event's inputOther, output and inputCacheRead exactly), so it is never counted.
//! - `usageScope` is `turn` for ordinary calls and `session` for the summarizing call of a compaction
//!   (its input plus cache read equals the compaction's `tokensBefore`): a real call, counted once.
//!
//! A chat finishing is a `turn.ended` event with `reason: completed`. A chat waiting for you is an
//! `AskUserQuestion` tool call without its `tool.result` yet. Approvals are only written after you
//! decide (`permission.record_approval_result`), so there is nothing to see while one is pending.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::config::Config;

// ---- where things are --------------------------------------------------------------------

/// `$KIMI_CODE_HOME`, else `%USERPROFILE%\.kimi-code`.
pub fn home() -> PathBuf {
    match std::env::var_os("KIMI_CODE_HOME").filter(|v| !v.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join(".kimi-code"),
    }
}

pub fn sessions_root() -> PathBuf {
    home().join("sessions")
}

/// `Kimi Code.exe`, if installed for this user.
pub fn app_exe() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Programs").join("Kimi Code").join("Kimi Code.exe");
    p.is_file().then_some(p)
}

pub fn installed() -> bool {
    app_exe().is_some() || sessions_root().is_dir()
}

pub fn running(procs: &[crate::procs::Proc]) -> bool {
    procs.iter().any(|p| p.name.eq_ignore_ascii_case("Kimi Code.exe"))
}

/// Open (or bring forward) Kimi Code. A second launch of the Electron app hands over to the running one.
pub fn open() -> bool {
    let Some(exe) = app_exe() else { return false };
    crate::win::shell_open(&exe.to_string_lossy(), None);
    true
}

/// Every `session_*` folder under `root` (a `sessions` folder): (workspace id, session folder).
pub fn session_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for ws in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !ws.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let wsid = ws.file_name().to_string_lossy().to_string();
        for s in std::fs::read_dir(ws.path()).into_iter().flatten().flatten() {
            if s.file_name().to_string_lossy().starts_with("session_") && s.file_type().is_ok_and(|t| t.is_dir()) {
                out.push((wsid.clone(), s.path()));
            }
        }
    }
    out
}

fn secs_of(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

/// Every wire file under `root`: (path, size, modified seconds). The main agent's and every helper's.
pub fn wire_files(root: &Path, out: &mut Vec<(PathBuf, u64, u64)>) {
    for (_, s) in session_dirs(root) {
        for a in std::fs::read_dir(s.join("agents")).into_iter().flatten().flatten() {
            let p = a.path().join("wire.jsonl");
            if let Ok(m) = std::fs::metadata(&p) {
                out.push((p, m.len(), secs_of(&m)));
            }
        }
    }
}

// ---- workspaces ----------------------------------------------------------------------------

/// A folder's own name: `C:\Work\Projects` is "Projects"; a drive root stays "A:".
pub fn folder_name(root: &str) -> String {
    let t = root.trim_end_matches(['\\', '/']);
    Path::new(t).file_name().map_or_else(|| t.to_string(), |n| n.to_string_lossy().to_string())
}

/// Workspace id to folder name, from `projects.json` and `workspaces.json` in `home`.
pub fn workspace_folders(home: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (file, key) in [("workspaces.json", "workspaces"), ("projects.json", "projects")] {
        let Ok(b) = std::fs::read(home.join(file)) else { continue };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) else { continue };
        for (id, w) in v.get(key).and_then(|m| m.as_object()).into_iter().flatten() {
            if let Some(root) = w.get("root").and_then(|r| r.as_str()) {
                out.insert(id.clone(), folder_name(root));
            }
        }
    }
    out
}

/// A session's state file: (title, folder it was started in, archived).
fn state_of(session: &Path) -> (String, String, bool) {
    let Ok(b) = std::fs::read(session.join("state.json")) else { return (String::new(), String::new(), false) };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) else { return (String::new(), String::new(), false) };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    (s("title"), s("cwd"), v.get("archived").and_then(|x| x.as_bool()).unwrap_or(false))
}

/// The folder name a wire file's chat works in: its workspace's folder, else the folder in its state file.
pub fn project_of_wire(wire: &Path) -> String {
    // <root>\<workspace>\session_<id>\agents\<agent>\wire.jsonl
    let session = wire.parent().and_then(|a| a.parent()).and_then(|a| a.parent());
    let wsid = session.and_then(|s| s.parent()).and_then(|w| w.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let home = session.and_then(|s| s.parent()).and_then(|w| w.parent()).and_then(|r| r.parent()).map(Path::to_path_buf).unwrap_or_else(home);
    if let Some(f) = workspace_folders(&home).get(&wsid) {
        return f.clone();
    }
    match session.map(state_of) {
        Some((_, cwd, _)) if !cwd.is_empty() => folder_name(&cwd),
        _ => "(no folder)".to_string(),
    }
}

// ---- tokens --------------------------------------------------------------------------------

/// One model call, from a `usage.record` line.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// Moonshot's model name (see `model_name`).
    pub model: String,
    /// Uncached input.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub at_ms: u64,
}

#[derive(Deserialize)]
struct UsageLine {
    #[serde(rename = "type")]
    kind: String,
    model: Option<String>,
    time: Option<u64>,
    usage: Option<UsageFields>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct UsageFields {
    input_other: u64,
    output: u64,
    input_cache_read: u64,
    input_cache_creation: u64,
}

/// Kimi Code's model id as Moonshot's price page names it: `kimi-code/k3.1-pro` is `kimi-k3.1-pro`.
/// Names Kimi Code uses that the page does not list (`kimi-for-coding`) keep their own name.
pub fn model_name(raw: &str) -> String {
    let m = raw.strip_prefix("kimi-code/").unwrap_or(raw);
    let k_digit = m.strip_prefix('k').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    if k_digit { format!("kimi-{m}") } else { m.to_string() }
}

/// A `usage.record` line as a call; None for every other line.
pub fn parse_usage(line: &[u8]) -> Option<Call> {
    if !line.starts_with(b"{\"type\":\"usage.record\"") {
        return None;
    }
    let l: UsageLine = serde_json::from_slice(line).ok()?;
    if l.kind != "usage.record" {
        return None;
    }
    let u = l.usage?;
    Some(Call {
        model: model_name(l.model.as_deref().unwrap_or("kimi-code")),
        input: u.input_other,
        output: u.output,
        cache_read: u.input_cache_read,
        cache_write: u.input_cache_creation,
        at_ms: l.time.unwrap_or(0),
    })
}

/// Every model call in one wire file.
#[allow(dead_code)]
pub fn read_calls(path: &Path) -> Vec<Call> {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else { return Vec::new() };
    let mut r = std::io::BufReader::with_capacity(1 << 20, f);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Some(c) = parse_usage(&buf) {
            out.push(c);
        }
    }
    out
}

// ---- chats ---------------------------------------------------------------------------------

/// One chat (a main agent's wire file plus its state file).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub project: String,
    pub cwd: String,
    /// A turn is running.
    pub busy: bool,
    /// An `AskUserQuestion` is waiting for your answer.
    pub waiting: bool,
    /// When the last turn ended, and whether it ended normally.
    pub last_end_ms: u64,
    pub last_end_done: bool,
    /// The chat's wire file's modified time, seconds.
    pub modified: u64,
    /// The first line of its last reply (only when asked for).
    pub said: String,
}

/// What the end of a wire file says about its chat.
#[derive(Debug, Default, PartialEq)]
pub struct Tail {
    pub busy: bool,
    pub waiting: bool,
    pub last_end_ms: u64,
    pub last_end_done: bool,
    pub said: String,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The id after `"toolCallId":"` in a line, without parsing the (possibly huge) line.
fn call_id(line: &[u8]) -> Option<&[u8]> {
    let k = b"\"toolCallId\":\"";
    let i = find(line, k)? + k.len();
    let n = line[i..].iter().position(|&c| c == b'"')?;
    Some(&line[i..i + n])
}

/// Read the lines of a wire file's end (oldest first) and say whether the chat is running, waiting
/// for an answer, and when its last turn ended.
pub fn scan_lines<'a>(lines: impl Iterator<Item = &'a [u8]>, with_said: bool) -> Tail {
    let mut t = Tail::default();
    let mut pending: HashSet<Vec<u8>> = HashSet::new();
    let mut said: Option<&[u8]> = None;
    for line in lines {
        if line.starts_with(b"{\"type\":\"turn.ended\"") {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
                t.last_end_ms = v.get("time").and_then(|x| x.as_u64()).unwrap_or(0);
                t.last_end_done = v.get("reason").and_then(|x| x.as_str()) == Some("completed");
            }
            t.busy = false;
            pending.clear();
        } else if line.starts_with(b"{\"type\":\"turn.prompt\"") {
            t.busy = true;
        } else if line.starts_with(b"{\"type\":\"context.append_loop_event\"") {
            let head = &line[..line.len().min(200)];
            let Some(i) = find(head, b"\"event\":{\"type\":\"") else { continue };
            let rest = &head[i + 17..];
            let kind = &rest[..rest.iter().position(|&c| c == b'"').unwrap_or(rest.len())];
            match kind {
                b"step.begin" | b"content.part" => {
                    t.busy = true;
                    if with_said && kind == b"content.part" && find(line, b"\"part\":{\"type\":\"text\"").is_some() {
                        said = Some(line);
                    }
                }
                b"tool.call" => {
                    t.busy = true;
                    if find(line, b"\"name\":\"AskUserQuestion\"").is_some() {
                        if let Some(id) = call_id(line) {
                            pending.insert(id.to_vec());
                        }
                    }
                }
                b"tool.result" => {
                    t.busy = true;
                    if !pending.is_empty() {
                        if let Some(id) = call_id(line) {
                            pending.remove(id);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    t.waiting = t.busy && !pending.is_empty();
    if let Some(line) = said {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
            let text = v.pointer("/event/part/text").and_then(|x| x.as_str()).unwrap_or("");
            t.said = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
        }
    }
    t
}

/// The last megabyte of a wire file, as whole lines.
fn read_tail(path: &Path) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let take = len.min(1 << 20);
    f.seek(SeekFrom::Start(len - take)).ok()?;
    let mut buf = vec![0u8; take as usize];
    f.read_exact(&mut buf).ok()?;
    if len > take {
        // Drop the cut first line.
        let nl = buf.iter().position(|&c| c == b'\n').map_or(buf.len(), |i| i + 1);
        buf.drain(..nl);
    }
    Some(buf)
}

/// What was last read of one chat, so an unchanged chat costs two `stat` calls instead of a 1 MB read.
struct ChatRead {
    len: u64,
    mtime: Option<std::time::SystemTime>,
    with_said: bool,
    tail: Tail,
    state_key: (u64, Option<std::time::SystemTime>),
    state: (String, String, bool),
}

static READ_CACHE: std::sync::Mutex<Option<HashMap<PathBuf, ChatRead>>> = std::sync::Mutex::new(None);
// How many tails were really read (tests count them).
thread_local! { pub static TAIL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// A chat's state and wire tail; read again only when its wire or state file changed.
fn cached_read(session: &Path, wire: &Path, m: &std::fs::Metadata, with_said: bool) -> Option<(String, String, bool, Tail)> {
    let sm = std::fs::metadata(session.join("state.json")).ok();
    let state_key = (sm.as_ref().map_or(0, |x| x.len()), sm.as_ref().and_then(|x| x.modified().ok()));
    let (len, mtime) = (m.len(), m.modified().ok());
    let mut guard = READ_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(c) = map.get(wire) {
        if c.len == len && c.mtime == mtime && c.with_said >= with_said && c.state_key == state_key {
            let t = Tail { busy: c.tail.busy, waiting: c.tail.waiting, last_end_ms: c.tail.last_end_ms, last_end_done: c.tail.last_end_done, said: if with_said { c.tail.said.clone() } else { String::new() } };
            return Some((c.state.0.clone(), c.state.1.clone(), c.state.2, t));
        }
    }
    drop(guard);
    let state = state_of(session);
    if state.2 {
        return Some((state.0, state.1, true, Tail::default()));
    }
    let buf = read_tail(wire)?;
    TAIL_READS.with(|c| c.set(c.get() + 1));
    let t = scan_lines(buf.split(|&c| c == b'\n').filter(|l| !l.is_empty()), true);
    let mut guard = READ_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let out = (state.0.clone(), state.1.clone(), false, Tail { busy: t.busy, waiting: t.waiting, last_end_ms: t.last_end_ms, last_end_done: t.last_end_done, said: if with_said { t.said.clone() } else { String::new() } });
    guard.get_or_insert_with(HashMap::new).insert(wire.to_path_buf(), ChatRead { len, mtime, with_said: true, tail: t, state_key, state });
    Some(out)
}

/// A turn that has written nothing for this long is taken as dead (Kimi Code closed mid-turn).
const STALE_SECS: u64 = 30 * 60;

/// The chats under one `sessions` folder whose wire file changed at or after `since` (seconds).
/// Archived chats and chats with no wire file are left out; helper agents are never chats.
pub fn chats_in(root: &Path, since: u64, with_said: bool) -> Vec<Chat> {
    let now = crate::time::now();
    let folders = workspace_folders(root.parent().unwrap_or(root));
    let mut out = Vec::new();
    for (wsid, s) in session_dirs(root) {
        let wire = s.join("agents").join("main").join("wire.jsonl");
        let Ok(m) = std::fs::metadata(&wire) else { continue };
        let modified = secs_of(&m);
        if modified < since {
            continue;
        }
        let Some((title, cwd, archived, t)) = cached_read(&s, &wire, &m, with_said) else { continue };
        if archived {
            continue;
        }
        let fresh = now.saturating_sub(modified) < STALE_SECS;
        let project = folders.get(&wsid).cloned().or_else(|| Some(folder_name(&cwd)).filter(|_| !cwd.is_empty())).unwrap_or_else(|| "(no folder)".to_string());
        out.push(Chat {
            id: s.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            title: title.trim().to_string(),
            project,
            cwd,
            busy: t.busy && fresh,
            waiting: t.waiting && fresh,
            last_end_ms: t.last_end_ms,
            last_end_done: t.last_end_done,
            modified,
            said: t.said,
        });
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

/// Chats changed in the last `days` days; nothing when the row is switched off.
pub fn all_chats(cfg: &Config, days: u64, with_said: bool) -> Vec<Chat> {
    if !cfg.kimi.enabled {
        return Vec::new();
    }
    chats_in(&sessions_root(), crate::time::now().saturating_sub(days * crate::time::DAY), with_said)
}

/// Size and time of the files whose change means "look again" (cheap: no reads).
pub fn signature() -> u64 {
    static LOOK: std::sync::Mutex<MainFiles> = std::sync::Mutex::new(MainFiles { root: None, listed: None, ws: Vec::new(), root_time: None, mains: Vec::new() });
    match LOOK.lock() {
        Ok(mut m) => signature_in(&sessions_root(), &mut m),
        Err(_) => signature_slow(&sessions_root()),
    }
}

/// The main agents' wire files, found by listing every folder under the sessions root. Listing took most of the
/// time of each look (about 16 ms, every 4 s), so the list is kept: each look only reads the size and time of the
/// known files, and lists again when a workspace folder changed (a new session) or after a minute.
pub struct MainFiles {
    root: Option<PathBuf>,
    listed: Option<std::time::Instant>,
    /// Workspace folders and their modified time when listed.
    ws: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    root_time: Option<std::time::SystemTime>,
    mains: Vec<PathBuf>,
}

fn dir_time(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

fn list_mains(root: &Path, m: &mut MainFiles) {
    m.root = Some(root.to_path_buf());
    m.listed = Some(std::time::Instant::now());
    m.root_time = dir_time(root);
    m.ws = std::fs::read_dir(root).into_iter().flatten().flatten().filter(|w| w.file_type().is_ok_and(|t| t.is_dir())).map(|w| (w.path(), dir_time(&w.path()))).collect();
    m.mains = session_dirs(root).into_iter().map(|(_, s)| s.join("agents").join("main").join("wire.jsonl")).collect();
}

pub fn signature_in(root: &Path, m: &mut MainFiles) -> u64 {
    let stale = m.root.as_deref() != Some(root)
        || m.listed.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        || dir_time(root) != m.root_time
        || m.ws.iter().any(|(w, t)| dir_time(w) != *t);
    if stale {
        list_mains(root, m);
    }
    let mut h = 0u64;
    for p in &m.mains {
        if let Ok(md) = std::fs::metadata(p) {
            h = h.wrapping_mul(1_000_003).wrapping_add(md.len()).wrapping_mul(31).wrapping_add(secs_of(&md));
        }
    }
    h
}

/// The same value without keeping anything (used when the kept list is unavailable, and by the tests).
pub fn signature_slow(root: &Path) -> u64 {
    let mut h = 0u64;
    let mut files = Vec::new();
    wire_files(root, &mut files);
    for (p, size, mtime) in files {
        if p.parent().and_then(|a| a.file_name()).is_some_and(|n| n == "main") {
            h = h.wrapping_mul(1_000_003).wrapping_add(size).wrapping_mul(31).wrapping_add(mtime);
        }
    }
    h
}

// ---- alerts ------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlertKind {
    Finished,
    Waiting,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub id: String,
    /// The chat's title, else its folder (the card shows nothing else).
    pub title: String,
    pub kind: AlertKind,
    pub folder: String,
}

struct Seen {
    waiting: bool,
    /// The end time of the last turn already told about (or already there at the first look).
    told_end: u64,
}

/// A finished turn is told about once its chat has been quiet this long: goal and queued turns
/// follow each other within a few milliseconds and are one run to the user.
const SETTLE_MS: u64 = 2_500;

/// Remembers each chat's last state between looks; `update` returns what is news. The first look
/// only records (no cards for chats that were already waiting when Hive started).
#[derive(Default)]
pub struct Watch {
    seen: HashMap<String, Seen>,
    primed: bool,
    /// A finished turn is still settling: look again soon even if no file changes.
    pub settling: bool,
}

fn title_of(c: &Chat) -> String {
    if !c.title.is_empty() {
        return c.title.clone();
    }
    if c.project != "(no folder)" && !c.project.is_empty() {
        return c.project.clone();
    }
    "Kimi Code chat".to_string()
}

impl Watch {
    pub fn update(&mut self, now_ms: u64, now: &[Chat]) -> Vec<Alert> {
        let mut out = Vec::new();
        self.settling = false;
        for c in now {
            let prev = self.seen.get(&c.id);
            let alert = |kind| Alert { id: c.id.clone(), title: title_of(c), kind, folder: c.cwd.clone() };
            let mut told_end = prev.map_or(c.last_end_ms, |p| p.told_end);
            if self.primed {
                if c.waiting && !prev.is_some_and(|p| p.waiting) {
                    out.push(alert(AlertKind::Waiting));
                } else if !c.busy && !c.waiting && c.last_end_ms > told_end {
                    if now_ms.saturating_sub(c.last_end_ms) >= SETTLE_MS {
                        if c.last_end_done {
                            out.push(alert(AlertKind::Finished));
                        }
                        told_end = c.last_end_ms;
                    } else {
                        self.settling = true;
                    }
                }
            }
            self.seen.insert(c.id.clone(), Seen { waiting: c.waiting, told_end });
        }
        self.seen.retain(|id, _| now.iter().any(|c| &c.id == id));
        self.primed = true;
        out
    }
}

// ---- memory: one marked block in Kimi Code's global AGENTS.md ------------------------------

/// Kimi Code reads `AGENTS.md` from its home folder for every chat (`$KIMI_CODE_HOME` or `~\.kimi-code`),
/// next to `~\.agents\AGENTS.md`. Its hooks (`[[hooks]]` in config.toml) only show a message to the
/// user, so the instructions file is the supported way to give its agents a standing instruction.
pub fn rules_file() -> PathBuf {
    home().join("AGENTS.md")
}

/// Add or remove Hive's block in `path` (same marked block, backup and removal rules as Antigravity's).
pub fn set_rule(path: &Path, on: bool, vault: &str, exe: &str) -> Result<bool, String> {
    crate::antigravity::set_rule(path, on, &crate::antigravity::rule_block(vault, exe))
}

/// Apply the Settings switch to the real instructions file.
pub fn sync_memory(cfg: &Config) -> Result<bool, String> {
    let vault = crate::memory::vault().to_string_lossy().to_string();
    let exe = crate::exe_dir().join("Hive.exe").to_string_lossy().to_string();
    set_rule(&rules_file(), cfg.kimi.memory, &vault, &exe)
}

// ---- doctor ------------------------------------------------------------------------------

pub fn doctor_report(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    let found = installed();
    out.push(format!("Kimi Code:         {}", if found { format!("found{}", app_exe().map_or(String::new(), |p| format!(" ({})", p.display()))) } else { "not found".into() }));
    if !found {
        return out;
    }
    out.push(format!("Kimi Code row:     {}", if cfg.kimi.enabled { "on" } else { "off (Settings > Show Kimi Code)" }));
    let sessions = session_dirs(&sessions_root());
    let readable = chats_in(&sessions_root(), 0, false).len();
    out.push(format!("Sessions readable: {}", if sessions.is_empty() { "none".to_string() } else { format!("{readable} of {} chats have a readable wire file", sessions.len()) }));
    // Token decode: in the newest wire file with calls, each call's tokens must add up to the
    // `token_counting.measured` line that follows it (uncached + cache read + output).
    let mut files = Vec::new();
    wire_files(&sessions_root(), &mut files);
    files.sort_by(|a, b| b.2.cmp(&a.2));
    let mut decode = "no wire file with model calls yet".to_string();
    for (p, ..) in files.iter().take(6) {
        let Some(buf) = read_tail(p) else { continue };
        let (mut last, mut checked, mut bad) = (None::<u64>, 0, 0);
        for line in buf.split(|&c| c == b'\n') {
            if let Some(c) = parse_usage(line) {
                last = Some(c.input + c.cache_read + c.cache_write + c.output);
            } else if line.starts_with(b"{\"type\":\"token_counting.measured\"") {
                if let (Some(sum), Ok(v)) = (last.take(), serde_json::from_slice::<serde_json::Value>(line)) {
                    checked += 1;
                    if v.get("tokens").and_then(|x| x.as_u64()) != Some(sum) {
                        bad += 1;
                    }
                }
            }
        }
        if checked > 0 {
            decode = if bad == 0 { format!("OK ({checked} calls checked, tokens = uncached + cache read + output on all)") } else { format!("CHECK ({bad} of {checked} calls do not add up; Kimi Code may have changed its format)") };
            break;
        }
    }
    out.push(format!("Token decode:      {decode}"));
    let present = crate::antigravity::rule_present(&rules_file());
    out.push(format!("Memory block:      {} ({}; Settings switch is {})", if present { "on" } else { "off" }, rules_file().display(), if cfg.kimi.memory { "on" } else { "off" }));
    out.push("Usage limits:      not on disk (Kimi Code keeps its plan limits on Moonshot's servers; Hive stays offline), so no limit bars".to_string());
    out
}

// ---- tests -------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE: &str = r#"{"type":"usage.record","agentId":"main","model":"kimi-code/k3.1-pro","usageScope":"turn","usage":{"inputOther":4232,"output":155,"inputCacheRead":168704,"inputCacheCreation":0},"time":1795565861679}"#;

    fn ended(reason: &str, t: u64) -> String {
        format!(r#"{{"type":"turn.ended","agentId":"main","turnId":3,"reason":"{reason}","durationMs":5,"time":{t}}}"#)
    }
    fn ev(kind: &str, extra: &str) -> String {
        format!(r#"{{"type":"context.append_loop_event","agentId":"main","event":{{"type":"{kind}"{extra}}},"time":1}}"#)
    }
    fn scan(lines: &[String], said: bool) -> Tail {
        scan_lines(lines.iter().map(|l| l.as_bytes()), said)
    }

    #[test]
    fn a_usage_record_gives_the_four_counts_and_the_price_page_model_name() {
        let c = parse_usage(USAGE.as_bytes()).unwrap();
        assert_eq!((c.input, c.output, c.cache_read, c.cache_write), (4232, 155, 168704, 0));
        assert_eq!(c.model, "kimi-k3.1-pro");
        assert_eq!(c.at_ms, 1795565861679);
        // The derived and repeated views are not calls.
        assert!(parse_usage(br#"{"type":"token_counting.measured","agentId":"main","tokens":173091,"time":1}"#).is_none());
        assert!(parse_usage(br#"{"type":"subagent.completed","usage":{"inputOther":1,"output":1,"inputCacheRead":1,"inputCacheCreation":0}}"#).is_none());
        assert!(parse_usage(b"not json").is_none());
    }

    #[test]
    fn model_names_follow_the_price_page_and_unknown_ones_keep_their_own() {
        assert_eq!(model_name("kimi-code/k3.1-pro"), "kimi-k3.1-pro");
        assert_eq!(model_name("k3"), "kimi-k3");
        assert_eq!(model_name("kimi-code/kimi-for-coding"), "kimi-for-coding");
        assert_eq!(model_name("kimi-code/k3.1-pro-highspeed"), "kimi-k3.1-pro-highspeed");
    }

    #[test]
    fn folders_come_from_the_root_with_a_drive_root_kept_as_is() {
        assert_eq!(folder_name("C:\\Work\\Projects"), "Projects");
        assert_eq!(folder_name("g:/My Drive/Sample Folder"), "Sample Folder");
        assert_eq!(folder_name("A:\\"), "A:");
    }

    #[test]
    fn a_running_turn_is_busy_and_a_completed_one_is_idle_with_its_end_time() {
        let running = vec![ev("step.begin", ""), ev("content.part", r#","part":{"type":"think","think":"x"}"#)];
        let t = scan(&running, false);
        assert!(t.busy && !t.waiting);
        let mut done = running.clone();
        done.push(ended("completed", 5000));
        let t = scan(&done, false);
        assert!(!t.busy && t.last_end_ms == 5000 && t.last_end_done);
        let t = scan(&[ev("step.begin", ""), ended("cancelled", 7000)], false);
        assert!(!t.busy && t.last_end_ms == 7000 && !t.last_end_done);
    }

    #[test]
    fn a_question_without_its_result_is_waiting_and_answering_clears_it() {
        let call = ev("tool.call", r#","args":{},"name":"AskUserQuestion","step":1,"toolCallId":"tool_abc""#);
        let other = ev("tool.call", r#","args":{},"name":"Bash","step":1,"toolCallId":"tool_xyz""#);
        let result = ev("tool.result", r#","parentUuid":"u","result":{},"toolCallId":"tool_abc""#);
        assert!(scan(&[ev("step.begin", ""), call.clone()], false).waiting);
        assert!(!scan(&[ev("step.begin", ""), other.clone()], false).waiting);
        let t = scan(&[call.clone(), result], false);
        assert!(!t.waiting && t.busy);
        // A cancelled turn drops its open question.
        assert!(!scan(&[call, ended("cancelled", 9)], false).waiting);
    }

    #[test]
    fn the_last_reply_is_its_first_text_line() {
        let a = ev("content.part", r#","block":1,"part":{"type":"text","text":"\n  first line\nsecond"}"#);
        let think = ev("content.part", r#","part":{"type":"think","think":"hmm"}"#);
        let t = scan(&[a, think, ended("completed", 1)], true);
        assert_eq!(t.said, "first line");
    }

    fn chat(id: &str, busy: bool, waiting: bool, end: u64, done: bool) -> Chat {
        Chat { id: id.into(), title: format!("title {id}"), project: "proj".into(), cwd: "C:/p".into(), busy, waiting, last_end_ms: end, last_end_done: done, ..Default::default() }
    }

    #[test]
    fn a_finished_turn_is_one_card_and_a_subagent_or_cancelled_turn_is_none() {
        let mut w = Watch::default();
        // The first look only records.
        assert!(w.update(100_000, &[chat("a", false, false, 90_000, true)]).is_empty());
        // The chat runs, then ends: one Finished card once it has been quiet for the settle time.
        assert!(w.update(101_000, &[chat("a", true, false, 90_000, true)]).is_empty());
        assert!(w.update(110_000, &[chat("a", false, false, 109_000, true)]).is_empty());
        assert!(w.settling);
        let out = w.update(112_000, &[chat("a", false, false, 109_000, true)]);
        assert_eq!(out, vec![Alert { id: "a".into(), title: "title a".into(), kind: AlertKind::Finished, folder: "C:/p".into() }]);
        assert!(!w.settling);
        // Not told twice.
        assert!(w.update(120_000, &[chat("a", false, false, 109_000, true)]).is_empty());
        // A cancelled turn (stop pressed) is no card, and neither is it later.
        assert!(w.update(130_000, &[chat("a", false, false, 128_000, false)]).is_empty());
        assert!(w.update(140_000, &[chat("a", false, false, 128_000, false)]).is_empty());
    }

    #[test]
    fn goal_turns_that_follow_each_other_are_one_run_and_questions_alert_once() {
        let mut w = Watch::default();
        w.update(1_000, &[chat("a", false, false, 500, true)]);
        // Turn ended a few ms ago: still settling, no card; the next turn starts, no card.
        assert!(w.update(50_000, &[chat("a", false, false, 49_998, true)]).is_empty());
        assert!(w.update(50_100, &[chat("a", true, false, 49_998, true)]).is_empty());
        // A question: one Waiting card, not repeated while it stays open.
        let out = w.update(60_000, &[chat("a", true, true, 49_998, true)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, AlertKind::Waiting);
        assert!(w.update(64_000, &[chat("a", true, true, 49_998, true)]).is_empty());
    }

    #[test]
    fn a_chat_already_waiting_at_start_is_not_news_and_the_title_falls_back_to_the_folder() {
        let mut w = Watch::default();
        assert!(w.update(1, &[chat("a", true, true, 0, false)]).is_empty());
        let mut c = chat("b", false, false, 0, false);
        c.title.clear();
        assert_eq!(title_of(&c), "proj");
        c.project = "(no folder)".into();
        assert_eq!(title_of(&c), "Kimi Code chat");
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hive-kimi-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_the_main_agent_makes_a_chat_and_reading_changes_no_file() {
        let home = temp("chats");
        let sess = home.join("sessions").join("wm_1").join("session_s1");
        for agent in ["main", "agent-0"] {
            let d = sess.join("agents").join(agent);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("wire.jsonl"), format!("{}\n{}\n{}\n", ev("step.begin", ""), USAGE, ended("completed", 42))).unwrap();
        }
        std::fs::write(sess.join("state.json"), r#"{"title":"A made-up chat","cwd":"A:\\","archived":false}"#).unwrap();
        std::fs::write(home.join("projects.json"), r#"{"projects":{"wm_1":{"root":"C:\\Work\\Projects","name":"x"}}}"#).unwrap();
        let before: Vec<_> = [sess.join("state.json"), sess.join("agents/main/wire.jsonl"), sess.join("agents/agent-0/wire.jsonl"), home.join("projects.json")]
            .iter()
            .map(|p| (std::fs::read(p).unwrap(), std::fs::metadata(p).unwrap().modified().unwrap()))
            .collect();
        let chats = chats_in(&home.join("sessions"), 0, true);
        assert_eq!(chats.len(), 1, "the helper agent is not a chat");
        assert_eq!((chats[0].title.as_str(), chats[0].project.as_str()), ("A made-up chat", "Projects"));
        assert!(!chats[0].busy && chats[0].last_end_ms == 42 && chats[0].last_end_done);
        // Both wire files are token sources; the project comes from the workspace.
        let mut files = Vec::new();
        wire_files(&home.join("sessions"), &mut files);
        assert_eq!(files.len(), 2);
        assert_eq!(project_of_wire(&sess.join("agents/agent-0/wire.jsonl")), "Projects");
        assert_eq!(read_calls(&sess.join("agents/main/wire.jsonl")).len(), 1);
        let after: Vec<_> = [sess.join("state.json"), sess.join("agents/main/wire.jsonl"), sess.join("agents/agent-0/wire.jsonl"), home.join("projects.json")]
            .iter()
            .map(|p| (std::fs::read(p).unwrap(), std::fs::metadata(p).unwrap().modified().unwrap()))
            .collect();
        assert_eq!(before, after, "reading left every file as it was");
        // An archived chat is left out.
        std::fs::write(sess.join("state.json"), r#"{"title":"Gone","archived":true}"#).unwrap();
        assert!(chats_in(&home.join("sessions"), 0, false).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_unchanged_chat_is_not_read_again_and_only_the_chat_that_grew_is() {
        use std::io::Write;
        let home = temp("cache");
        let line = format!("{}
", ev("content.part", &format!(",\"pad\":\"{}\"", "x".repeat(2000))));
        let body = line.repeat(600); // ~1.2 MB per wire
        for i in 0..24 {
            let sess = home.join("sessions").join("wm_1").join(format!("session_s{i}"));
            std::fs::create_dir_all(sess.join("agents").join("main")).unwrap();
            std::fs::write(sess.join("agents/main/wire.jsonl"), format!("{body}{}
", ended("completed", 7))).unwrap();
            std::fs::write(sess.join("state.json"), r#"{"title":"t","cwd":"A:\\","archived":false}"#).unwrap();
        }
        let root = home.join("sessions");
        let reads = || TAIL_READS.with(|c| c.get());
        let t0 = std::time::Instant::now();
        let first = chats_in(&root, 0, true);
        let cold = t0.elapsed();
        assert_eq!((first.len(), reads()), (24, 24));
        let t1 = std::time::Instant::now();
        let second = chats_in(&root, 0, true);
        let warm = t1.elapsed();
        assert_eq!(reads(), 24, "nothing changed, nothing re-read");
        assert_eq!(first, second);
        eprintln!("kimi chats_in, 24 x 1.2 MB: cold {cold:?}, warm {warm:?}");
        // One chat grows: only it is read again, and the new state shows.
        let w = root.join("wm_1/session_s3/agents/main/wire.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(&w).unwrap();
        writeln!(f, "{}", ev("step.begin", "")).unwrap();
        drop(f);
        let third = chats_in(&root, 0, true);
        assert_eq!(reads(), 25);
        assert_eq!(third.iter().filter(|c| c.busy).map(|c| c.id.as_str()).collect::<Vec<_>>(), ["session_s3"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_memory_switch_adds_one_marked_block_with_a_backup_and_removes_exactly_it() {
        let home = temp("rule");
        let file = home.join("AGENTS.md");
        let original = "# My own Kimi notes\r\nKeep answers short.\r\n";
        std::fs::write(&file, original).unwrap();
        assert!(set_rule(&file, true, "A:\\Vault", "A:\\Hive.exe").unwrap());
        let on = std::fs::read_to_string(&file).unwrap();
        assert!(on.starts_with(original) && on.contains("A:\\Vault") && on.contains("--memory search"));
        assert_eq!(on.matches("hive-memory:begin").count(), 1);
        assert!(crate::antigravity::rule_present(&file));
        assert_eq!(std::fs::read_to_string(home.join("AGENTS.md.hive-backup")).unwrap(), original);
        // Switching on again changes nothing.
        assert!(!set_rule(&file, true, "A:\\Vault", "A:\\Hive.exe").unwrap());
        assert!(set_rule(&file, false, "A:\\Vault", "A:\\Hive.exe").unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        // A file Hive made is deleted again when it is switched off.
        let fresh = home.join("new").join("AGENTS.md");
        assert!(set_rule(&fresh, true, "v", "e").unwrap());
        assert!(fresh.is_file());
        assert!(set_rule(&fresh, false, "v", "e").unwrap());
        assert!(!fresh.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_kept_list_gives_the_same_signature_and_sees_new_sessions_and_writes() {
        let root = std::env::temp_dir().join(format!("hive-kimi-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let wire = |ws: &str, sess: &str, agent: &str, text: &str| {
            let d = root.join(ws).join(sess).join("agents").join(agent);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("wire.jsonl"), text).unwrap();
        };
        wire("w1", "session_a", "main", "one");
        wire("w1", "session_a", "helper", "h");
        wire("w2", "session_b", "main", "two");
        let mut m = MainFiles { root: None, listed: None, ws: Vec::new(), root_time: None, mains: Vec::new() };
        let first = signature_in(&root, &mut m);
        assert_eq!(first, signature_slow(&root));
        assert_eq!(signature_in(&root, &mut m), first, "nothing changed");
        wire("w1", "session_a", "main", "one, longer");
        let grown = signature_in(&root, &mut m);
        assert_ne!(grown, first, "a write to a known file shows at once");
        assert_eq!(grown, signature_slow(&root));
        wire("w1", "session_c", "main", "new");
        std::thread::sleep(std::time::Duration::from_millis(30));
        wire("w3", "session_d", "main", "newer workspace");
        let more = signature_in(&root, &mut m);
        assert_eq!(more, signature_slow(&root), "new sessions are found without waiting a minute");
        assert_ne!(more, grown);
        let _ = std::fs::remove_dir_all(&root);
    }
}
