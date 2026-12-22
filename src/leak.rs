//! Leak watchdog (card 142).
//!
//! One leaking program can hold millions of handles and fill commit until the PC freezes, with nothing
//! warning first.
//! Every 60 seconds the tray takes one cheap sample (one NtQuerySystemInformation call plus
//! GetPerformanceInfo, a few milliseconds) and raises a toast naming the offender when
//!   - a process holds over 500,000 handles,
//!   - commit is over 85% of the commit limit,
//!   - (the process and conhost counts stay in the log line but no longer alert, card 146) and
//!   - over 200 processes (25 with cleanup on) are orphans (card 145): parent gone, older than 30 minutes (reported grouped by image).
//! Alerts never close anything. Each cause is announced at most once per 30 minutes.
//! Card 154: cleanup also ends childless orphaned Claude Code agents with a quiet transcript and orphaned MCP node servers; the alert counts only orphans it will not end (Claude Desktop mains excluded).
//! Card 146: every 10 ticks it ends orphans over the age limit, by PID, only tail, grep, sleep, timeout,
//! head, conhost and bash running a wait loop. Off (Hive only watches) unless HIVE_ORPHAN_CLEANUP=1.
//!
//! Test knobs (environment, read when the tray starts): HIVE_LEAK_HANDLES, HIVE_LEAK_COMMIT_PCT,
//! HIVE_LEAK_PROCS, HIVE_LEAK_CONHOST, HIVE_LEAK_ORPHANS (default 200, 25 with cleanup on), HIVE_LEAK_ORPHAN_MINS (default 30),
//! HIVE_LEAK_EVERY_SECS, HIVE_LEAK_COOLDOWN_SECS.
//! `Hive.exe --leak-check` prints one sample and what would alert.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
    fn NtQueryInformationProcess(process: *mut core::ffi::c_void, class: u32, info: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
}

const SYSTEM_PROCESS_INFORMATION: u32 = 5;
const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;

pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub handles: u32,
    /// Private commit charge in bytes (PagefileUsage).
    pub commit: u64,
    /// Creation time, FILETIME (100 ns since 1601); 0 when unknown.
    pub created: u64,
}

pub struct Sample {
    pub procs: Vec<Proc>,
    /// Orphans older than the limit, grouped by image name (lowercase), biggest group first.
    pub orphans: Vec<(String, usize)>,
    /// System-wide handle count (GetPerformanceInfo).
    pub total_handles: u64,
    pub commit_bytes: u64,
    pub limit_bytes: u64,
    /// Free and total physical RAM (GetPerformanceInfo).
    pub phys_free_bytes: u64,
    pub phys_total_bytes: u64,
    pub took_ms: f64,
}

impl Sample {
    pub fn commit_pct(&self) -> f64 {
        if self.limit_bytes == 0 {
            0.0
        } else {
            self.commit_bytes as f64 * 100.0 / self.limit_bytes as f64
        }
    }
}

#[derive(Clone)]
pub struct Limits {
    pub handles: u32,
    pub commit_pct: f64,
    #[allow(dead_code)] // kept so the env knobs still parse
    pub procs: usize,
    #[allow(dead_code)]
    pub conhost: usize,
    pub orphans: usize,
    pub orphan_age: Duration,
    pub every: Duration,
    pub cooldown: Duration,
}

impl Limits {
    pub fn from_env() -> Limits {
        fn num<T: std::str::FromStr>(key: &str, default: T) -> T {
            std::env::var(key).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
        }
        Limits {
            handles: num("HIVE_LEAK_HANDLES", 500_000),
            commit_pct: num("HIVE_LEAK_COMMIT_PCT", 85.0),
            procs: num("HIVE_LEAK_PROCS", 1_500),
            conhost: num("HIVE_LEAK_CONHOST", 300),
            orphans: num("HIVE_LEAK_ORPHANS", if cleanup_enabled() { 25 } else { 200 }),
            orphan_age: Duration::from_secs(num("HIVE_LEAK_ORPHAN_MINS", 30u64) * 60),
            every: Duration::from_secs(num("HIVE_LEAK_EVERY_SECS", 60u64).max(1)),
            cooldown: Duration::from_secs(num("HIVE_LEAK_COOLDOWN_SECS", 30 * 60u64)),
        }
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// One snapshot of every process: pid, parent, name, handle count, commit charge.
pub fn sample(orphan_age: Duration) -> Option<Sample> {
    let started = Instant::now();
    let mut words: Vec<u64> = vec![0; (2 << 20) / 8];
    let mut ret = 0u32;
    loop {
        let bytes = words.len() * 8;
        let st = unsafe { NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, words.as_mut_ptr().cast(), bytes as u32, &mut ret) };
        if st == 0 {
            break;
        }
        if st as u32 == STATUS_INFO_LENGTH_MISMATCH {
            let want = (ret as usize + (256 << 10)).max(bytes * 2);
            if want > (256 << 20) {
                return None;
            }
            words = vec![0; want.div_ceil(8)];
            continue;
        }
        return None;
    }
    let base = words.as_ptr() as usize;
    let buf: &[u8] = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) };
    let mut procs = Vec::with_capacity(1024);
    let mut off = 0usize;
    // x64 SYSTEM_PROCESS_INFORMATION: next@0, ImageName@56 (len u16, ptr@64), pid@80, ppid@88, handles@96, PagefileUsage@184.
    while off + 208 <= buf.len() {
        let next = u32_at(buf, off) as usize;
        let name_len = u16::from_le_bytes([buf[off + 56], buf[off + 57]]) as usize;
        let name_ptr = u64_at(buf, off + 64) as usize;
        let name = if name_len > 0 && name_ptr >= base && name_ptr + name_len <= base + buf.len() {
            let o = name_ptr - base;
            let units: Vec<u16> = buf[o..o + name_len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&units)
        } else if u64_at(buf, off + 80) == 0 {
            "System Idle Process".to_string()
        } else {
            String::new()
        };
        procs.push(Proc {
            pid: u64_at(buf, off + 80) as u32,
            ppid: u64_at(buf, off + 88) as u32,
            name,
            handles: u32_at(buf, off + 96),
            commit: u64_at(buf, off + 184),
            created: u64_at(buf, off + 32),
        });
        if next == 0 {
            break;
        }
        off += next;
    }
    let mut pi: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
    pi.cb = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
    let ok = unsafe { GetPerformanceInfo(&mut pi, pi.cb) } != 0;
    let page = if ok { pi.PageSize as u64 } else { 4096 };
    let mut orphans = orphans(&procs, now_filetime(), orphan_age);
    // Live chats never count, whether or not the cleanup is on.
    orphans = minus_ended(orphans, &desktop_mains(&procs, now_filetime(), orphan_age, &crate::procs::command_line));
    if cleanup_enabled() {
        // Card 154: only orphans the cleanup will NOT end can alert.
        let now = now_filetime();
        let min = (orphan_age.as_secs() as u128 * 10_000_000) as u64;
        let created: HashMap<u32, u64> = procs.iter().map(|p| (p.pid, p.created)).collect();
        let in_use = hosts_in_use(&procs);
        let ended = select_victims(&procs, now, orphan_age, &crate::procs::command_line, &|c| transcript_quiet(c, orphan_age), &in_use);
        let ended: Vec<Victim> = ended.into_iter().filter(|v| procs.iter().find(|p| p.pid == v.pid).is_some_and(|p| is_orphan(p, &created, now, min))).collect();
        let consoles: Vec<Victim> = procs
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case("conhost.exe") && in_use.contains(&p.pid) && is_orphan(p, &created, now, min))
            .map(|p| Victim { pid: p.pid, created: p.created, name: p.name.to_lowercase() })
            .collect();
        orphans = minus_ended(minus_ended(orphans, &ended), &consoles);
    }
    Some(Sample {
        procs,
        orphans,
        total_handles: if ok { pi.HandleCount as u64 } else { 0 },
        commit_bytes: if ok { pi.CommitTotal as u64 * page } else { 0 },
        limit_bytes: if ok { pi.CommitLimit as u64 * page } else { 0 },
        phys_free_bytes: if ok { pi.PhysicalAvailable as u64 * page } else { 0 },
        phys_total_bytes: if ok { pi.PhysicalTotal as u64 * page } else { 0 },
        took_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Claude Desktop main processes outlive their launcher by design: live chats, never a leak.
fn desktop_mains(procs: &[Proc], now: u64, min_age: Duration, cmd: &dyn Fn(u32) -> Option<String>) -> Vec<Victim> {
    let min = (min_age.as_secs() as u128 * 10_000_000) as u64;
    let created: HashMap<u32, u64> = procs.iter().map(|p| (p.pid, p.created)).collect();
    procs
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("claude.exe") && is_orphan(p, &created, now, min))
        .filter(|p| cmd(p.pid).is_some_and(|c| !is_leftover_agent(&c) && { let l = c.to_lowercase(); l.contains("--user-data-dir") || l.contains("windowsapps") }))
        .map(|p| Victim { pid: p.pid, created: p.created, name: "claude.exe".into() })
        .collect()
}

/// Current time as a FILETIME (100 ns since 1601), the unit of `Proc::created`.
fn now_filetime() -> u64 {
    let since_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    since_unix.as_secs() * 10_000_000 + u64::from(since_unix.subsec_nanos()) / 100 + 116_444_736_000_000_000
}

/// Windows' own processes whose launcher exits by design; never counted as orphans.
const NOT_ORPHANS: [&str; 8] = ["system", "registry", "system idle process", "smss.exe", "csrss.exe", "wininit.exe", "winlogon.exe", "explorer.exe"];

/// Card 154: only processes that come from chats and tools can be leftovers. Ordinary apps whose
/// launcher exited (discord, steam, antigravity, abletonaudiocpl, anything with a window) never count.
const TOOL_IMAGES: [&str; 22] = [
    "bash.exe", "sh.exe", "conhost.exe", "node.exe", "python.exe", "pythonw.exe", "py.exe", "tail.exe", "grep.exe", "head.exe", "sleep.exe", "timeout.exe",
    "cmd.exe", "powershell.exe", "pwsh.exe", "cargo.exe", "rustc.exe", "claude.exe", "uvx.exe", "npx.exe", "git.exe", "curl.exe",
];

pub fn is_tool_image(name: &str) -> bool {
    TOOL_IMAGES.contains(&name.to_lowercase().as_str())
}

/// Processes whose parent is gone (no such pid, or a pid reused by something created later),
/// older than `min_age`, grouped by lowercase image name, biggest group first. Reports only.
pub fn orphans(procs: &[Proc], now: u64, min_age: Duration) -> Vec<(String, usize)> {
    let created: HashMap<u32, u64> = procs.iter().map(|p| (p.pid, p.created)).collect();
    let min = (min_age.as_secs() as u128 * 10_000_000) as u64;
    let mut by: HashMap<String, usize> = HashMap::new();
    for p in procs {
        if p.ppid == 0 || p.pid == 0 || p.created == 0 || now.saturating_sub(p.created) < min {
            continue;
        }
        let name = p.name.to_lowercase();
        if NOT_ORPHANS.contains(&name.as_str()) || !is_tool_image(&name) {
            continue;
        }
        let parent_gone = match created.get(&p.ppid) {
            None => true,
            Some(&c) => c > p.created,
        };
        if parent_gone {
            *by.entry(name).or_default() += 1;
        }
    }
    let mut out: Vec<(String, usize)> = by.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// Orphan groups with the victims the cleanup will end taken out.
pub fn minus_ended(orphans: Vec<(String, usize)>, ended: &[Victim]) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = orphans
        .into_iter()
        .map(|(n, c)| (n.clone(), c.saturating_sub(ended.iter().filter(|v| v.name == n).count())))
        .filter(|(_, c)| *c > 0)
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// "orphans 38: bash 13, tail 11, sleep 9, conhost 3, node 2" (top 5 by count).
fn orphan_summary(o: &[(String, usize)]) -> String {
    let total: usize = o.iter().map(|(_, c)| c).sum();
    if total == 0 {
        return "orphans 0".into();
    }
    let list: Vec<String> = o.iter().take(5).map(|(nm, c)| format!("{} {c}", nm.strip_suffix(".exe").unwrap_or(nm))).collect();
    format!("orphans {total}: {}", list.join(", "))
}

pub struct Alert {
    /// Same cause, same key: announced once per cooldown.
    pub key: String,
    /// Toast body (a balloon holds 255 characters).
    pub text: String,
}

fn n(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn gb(bytes: u64) -> String {
    format!("{:.0}", bytes as f64 / (1u64 << 30) as f64)
}

fn shown(name: &str) -> &str {
    if name.is_empty() {
        "an unnamed process"
    } else {
        name
    }
}

/// Free physical RAM is under 10% of the total (only then can the PC itself freeze).
fn ram_low(s: &Sample) -> bool {
    s.phys_total_bytes > 0 && s.phys_free_bytes * 10 < s.phys_total_bytes
}

/// Body of the commit alert: commit (RAM plus page file) is nearly full, so new programs and
/// builds may fail to start; free physical RAM is shown because it is a different thing.
fn commit_text(s: &Sample, biggest: &str) -> String {
    let free = if s.phys_total_bytes > 0 { format!(" {} GB of RAM is free.", gb(s.phys_free_bytes)) } else { String::new() };
    let risk = if ram_low(s) { "New programs and builds may fail to start and the PC may freeze." } else { "New programs and builds may fail to start." };
    format!("Commit (RAM plus page file) nearly full: {} of {} GB ({:.0}%).{free} {risk} Biggest: {}. Nothing was closed.", gb(s.commit_bytes), gb(s.limit_bytes), s.commit_pct(), biggest)
}

/// Toast title for an alert: the commit alert only says "freeze" when RAM is also low.
pub fn toast_title(a: &Alert, s: &Sample) -> &'static str {
    if a.key != "commit" {
        "Possible leak: PC may freeze"
    } else if ram_low(s) {
        "Memory nearly full: PC may freeze"
    } else {
        "Memory commit nearly full"
    }
}

/// What is wrong in this sample, worst first.
pub fn evaluate(s: &Sample, lim: &Limits) -> Vec<Alert> {
    let mut out = Vec::new();
    let tail = format!("Commit {:.0}%, {} processes. Nothing was closed.", s.commit_pct(), n(s.procs.len() as u64));
    let mut big: Vec<&Proc> = s.procs.iter().filter(|p| p.handles > lim.handles).collect();
    big.sort_by(|a, b| b.handles.cmp(&a.handles));
    for p in big.iter().take(3) {
        out.push(Alert {
            key: format!("handles:{}:{}", p.pid, p.name.to_lowercase()),
            text: format!("{} (PID {}) holds {} handles, over {}. {tail}", shown(&p.name), p.pid, n(p.handles as u64), n(lim.handles as u64)),
        });
    }
    if s.limit_bytes > 0 && s.commit_pct() > lim.commit_pct {
        let mut top: Vec<&Proc> = s.procs.iter().collect();
        top.sort_by(|a, b| b.commit.cmp(&a.commit));
        let list: Vec<String> = top.iter().take(3).map(|p| format!("{} {} GB", shown(&p.name), gb(p.commit))).collect();
        out.push(Alert {
            key: "commit".into(),
            text: commit_text(s, &list.join(", ")),
        });
    }
    let orphan_total: usize = s.orphans.iter().map(|(_, c)| c).sum();
    if orphan_total > lim.orphans {
        out.push(Alert {
            key: "orphans".into(),
            text: format!("{} (parent gone, over {} min old, limit {}). Nothing was closed.", orphan_summary(&s.orphans).replacen("orphans", "Orphaned processes", 1), lim.orphan_age.as_secs() / 60, lim.orphans),
        });
    }
    out
}

static LAST_SENT: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
static TICKS: AtomicU32 = AtomicU32::new(0);

/// Alerts not announced within the cooldown; marks them as announced.
fn due(alerts: Vec<Alert>, cooldown: Duration) -> Vec<Alert> {
    let mut seen = LAST_SENT.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    seen.retain(|_, t| now.duration_since(*t) < cooldown);
    alerts
        .into_iter()
        .filter(|a| {
            if seen.contains_key(&a.key) {
                false
            } else {
                seen.insert(a.key.clone(), now);
                true
            }
        })
        .collect()
}

fn metrics_line(s: &Sample) -> String {
    let top = s.procs.iter().max_by_key(|p| p.handles);
    format!(
        "leak watch: {} processes, {} handles, commit {:.0}% ({} of {} GB), most handles {} ({}), {}, sample {:.1} ms",
        n(s.procs.len() as u64),
        n(s.total_handles),
        s.commit_pct(),
        gb(s.commit_bytes),
        gb(s.limit_bytes),
        top.map_or("none".into(), |p| shown(&p.name).to_string()),
        top.map_or(0, |p| p.handles),
        orphan_summary(&s.orphans),
        s.took_ms
    )
}

// ---- card 146: end orphaned wait loops ----

/// Images the cleanup may end outright.
const KILL_IMAGES: [&str; 5] = ["tail.exe", "grep.exe", "sleep.exe", "timeout.exe", "head.exe"];
const CLEANUP_EVERY_TICKS: u32 = 10;

/// Off unless HIVE_ORPHAN_CLEANUP=1: Hive watches, it does not end programs on its own.
pub fn cleanup_enabled() -> bool {
    std::env::var("HIVE_ORPHAN_CLEANUP").is_ok_and(|v| v.trim() == "1")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Victim {
    pub pid: u32,
    pub created: u64,
    pub name: String,
}

/// A bash command line that is a wait loop.
pub fn is_wait_loop(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    ["until", "while", "sleep", "tail -f", "grep --line-buffered"].iter().any(|k| c.contains(k))
}

/// A node command line that is an MCP server.
pub fn is_mcp_server(cmd: &str) -> bool {
    // "mcp" must be a name of its own (a path segment or package), not a substring of anything.
    let c = cmd.to_lowercase();
    c.contains("modelcontextprotocol")
        || c.split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '\\' ||ch == '"')
            .any(|s| {
                let s = s.rsplit_once('.').map_or(s, |(stem, _)| stem); // gateway-mcp.mjs -> gateway-mcp
                s == "mcp" || s.starts_with("mcp-") || s.starts_with("mcp_") || s.ends_with("-mcp") || s.ends_with("_mcp")
            })
}

/// A claude.exe command line that is a Claude Code agent (not the Desktop app or one of its helpers).
pub fn is_leftover_agent(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    !c.contains("--user-data-dir") && !c.contains("--type=") && !c.contains("windowsapps") && session_id(&c).is_some()
}

/// The session id after --resume or --session-id.
fn session_id(cmd: &str) -> Option<String> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    let ok = |id: &str| id.len() >= 8 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    for (i, a) in parts.iter().enumerate() {
        // Desktop chat agents use the equals form (`--resume=<uuid>`); others use a space.
        let id = if let Some(v) = a.strip_prefix("--resume=").or_else(|| a.strip_prefix("--session-id=")) {
            v
        } else if matches!(*a, "--resume" | "--session-id" | "-r") {
            match parts.get(i + 1) {
                Some(n) => n,
                None => continue,
            }
        } else {
            continue;
        };
        let id = id.trim_matches('"');
        if ok(id) {
            return Some(id.to_string());
        }
    }
    None
}

/// True when the transcript `<id>.jsonl` exists under a Claude projects folder and has had no
/// write for `min` or longer. Missing transcript means not quiet (never end on a guess).
fn transcript_quiet(cmd: &str, min: Duration) -> bool {
    let Some(id) = session_id(&cmd.to_lowercase()) else { return false };
    let file = format!("{id}.jsonl");
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let mut roots = vec![std::path::PathBuf::from(&home).join(".claude").join("projects")];
    if let Ok(rd) = std::fs::read_dir(std::path::Path::new(&home).join("ClaudeProfiles")) {
        roots.extend(rd.flatten().map(|e| e.path().join(".claude").join("projects")));
    }
    let mut newest: Option<std::time::SystemTime> = None;
    for r in roots {
        let Ok(rd) = std::fs::read_dir(r) else { continue };
        for d in rd.flatten() {
            if let Ok(m) = std::fs::metadata(d.path().join(&file)).and_then(|m| m.modified()) {
                newest = Some(newest.map_or(m, |n| n.max(m)));
            }
        }
    }
    newest.is_some_and(|m| m.elapsed().unwrap_or_default() >= min)
}

fn is_orphan(p: &Proc, created: &HashMap<u32, u64>, now: u64, min: u64) -> bool {
    if p.ppid == 0 || p.pid == 0 || p.created == 0 || now.saturating_sub(p.created) < min {
        return false;
    }
    if NOT_ORPHANS.contains(&p.name.to_lowercase().as_str()) || !is_tool_image(&p.name) {
        return false;
    }
    match created.get(&p.ppid) {
        None => true,
        Some(&c) => c > p.created,
    }
}

/// PID of the console host (conhost.exe) a process is attached to; None without a console or access.
/// In a program's first milliseconds Windows still names the program that started it.
fn console_host(pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const PROCESS_CONSOLE_HOST_PROCESS: u32 = 49;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut host = 0usize;
        let st = NtQueryInformationProcess(h, PROCESS_CONSOLE_HOST_PROCESS, (&mut host as *mut usize).cast(), std::mem::size_of::<usize>() as u32, std::ptr::null_mut());
        CloseHandle(h);
        // The low two bits are flags.
        (st == 0 && host & !3 != 0).then_some((host & !3) as u32)
    }
}

/// Console hosts that still serve a live process, whoever started them. A console host closes by
/// itself when its last program exits, and a program whose console was ended cannot start others
/// (they fail with 0xC0000142), so these are never ended and never count as leftovers.
fn hosts_in_use(procs: &[Proc]) -> HashSet<u32> {
    procs.iter().filter(|p| p.pid != 0 && !p.name.eq_ignore_ascii_case("conhost.exe")).filter_map(|p| console_host(p.pid)).collect()
}

/// Orphans over `min_age` the cleanup may end: only KILL_IMAGES, conhost.exe (never one in `in_use`), and bash.exe whose
/// command line (from `cmd`) is a wait loop. Everything else is never selected.
pub fn select_victims(procs: &[Proc], now: u64, min_age: Duration, cmd: &dyn Fn(u32) -> Option<String>, quiet: &dyn Fn(&str) -> bool, in_use: &HashSet<u32>) -> Vec<Victim> {
    let created: HashMap<u32, u64> = procs.iter().map(|p| (p.pid, p.created)).collect();
    let min = (min_age.as_secs() as u128 * 10_000_000) as u64;
    let mut out = Vec::new();
    for p in procs {
        let name = p.name.to_lowercase();
        let allowed = KILL_IMAGES.contains(&name.as_str()) || name == "conhost.exe";
        if !allowed && !["bash.exe", "claude.exe", "node.exe"].contains(&name.as_str()) {
            continue;
        }
        if !is_orphan(p, &created, now, min) {
            continue;
        }
        if name == "bash.exe" && !cmd(p.pid).map(|c| is_wait_loop(&c)).unwrap_or(false) {
            continue;
        }
        if name == "claude.exe" || name == "node.exe" {
            // Card 154: only a childless leftover agent or MCP server. Claude Desktop's own main
            // process (a launcher parent that exited) is a live chat and is never touched.
            if procs.iter().any(|q| q.ppid == p.pid && !q.name.eq_ignore_ascii_case("conhost.exe")) {
                continue;
            }
            let Some(c) = cmd(p.pid) else { continue };
            let ok = if name == "node.exe" { is_mcp_server(&c) } else { is_leftover_agent(&c) && quiet(&c) };
            if !ok {
                continue;
            }
        }
        out.push(Victim { pid: p.pid, created: p.created, name });
    }
    // The console host of an ended claude or node goes with it (it becomes an orphan once its parent is gone).
    let parents: std::collections::HashSet<u32> = out.iter().filter(|v| v.name == "claude.exe" || v.name == "node.exe").map(|v| v.pid).collect();
    for p in procs {
        if p.name.eq_ignore_ascii_case("conhost.exe") && parents.contains(&p.ppid) && !out.iter().any(|v| v.pid == p.pid) {
            out.push(Victim { pid: p.pid, created: p.created, name: "conhost.exe".into() });
        }
    }
    // Ending a conhost tears down its console and anything still attached. Keep it when a process
    // that is not a victim shares its (dead) parent, or when any process is its child.
    let ended: std::collections::HashSet<u32> = out.iter().filter(|v| v.name != "conhost.exe").map(|v| v.pid).collect();
    out.retain(|v| {
        v.name != "conhost.exe" || !in_use.contains(&v.pid) && {
            let ppid = procs.iter().find(|p| p.pid == v.pid).map(|p| p.ppid).unwrap_or(0);
            !procs.iter().any(|q| {
                q.pid != v.pid && (q.ppid == v.pid || (q.ppid == ppid && !ended.contains(&q.pid) && !q.name.eq_ignore_ascii_case("conhost.exe")))
            })
        }
    });
    out
}

/// "orphan cleanup: ended 5 (tail 3, grep 2)"
fn cleanup_line(verb: &str, ended: &[Victim]) -> String {
    let mut by: HashMap<&str, usize> = HashMap::new();
    for v in ended {
        *by.entry(v.name.strip_suffix(".exe").unwrap_or(&v.name)).or_default() += 1;
    }
    let mut l: Vec<(&str, usize)> = by.into_iter().collect();
    l.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let parts: Vec<String> = l.iter().map(|(n, c)| format!("{n} {c}")).collect();
    format!("orphan cleanup: {verb} {} ({})", ended.len(), parts.join(", "))
}

/// End one victim by pid after re-checking creation time and image on the opened handle.
fn end_one(v: &Victim) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, v.pid);
        if h.is_null() {
            return false;
        }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let mut ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 && (((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64) == v.created;
        if ok {
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 && {
                let full = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
                full.rsplit(['\\', '/']).next() == Some(v.name.as_str())
            };
        }
        let done = ok && TerminateProcess(h, 1) != 0;
        CloseHandle(h);
        done
    }
}

/// One cleanup pass. `dry` only reports. `only_pid` (test hook) limits it to one pid.
pub fn cleanup(procs: &[Proc], min_age: Duration, dry: bool, only_pid: Option<u32>) -> Vec<Victim> {
    let mut v = select_victims(procs, now_filetime(), min_age, &crate::procs::command_line, &|c| transcript_quiet(c, min_age), &hosts_in_use(procs));
    if let Some(p) = only_pid {
        v.retain(|x| x.pid == p);
    }
    if !dry {
        v.retain(end_one);
    }
    v
}

/// Timer body in the tray: sample, and toast when something is over its line.
pub fn tick(lim: &Limits) {
    let Some(s) = sample(lim.orphan_age) else { return };
    let count = TICKS.fetch_add(1, Ordering::Relaxed);
    if cleanup_enabled() && count % CLEANUP_EVERY_TICKS == CLEANUP_EVERY_TICKS - 1 {
        let ended = cleanup(&s.procs, lim.orphan_age, false, None);
        if !ended.is_empty() {
            crate::log(&cleanup_line("ended", &ended));
        }
    }
    let alerts = evaluate(&s, lim);
    let fresh = due(alerts, lim.cooldown);
    if fresh.is_empty() {
        if count % 10 == 0 {
            crate::log(&metrics_line(&s));
        }
        return;
    }
    crate::log(&metrics_line(&s));
    for a in &fresh {
        crate::log(&format!("leak alert: {}", a.text));
    }
    let more = if fresh.len() > 1 { format!(" (+{} more, see hive.log)", fresh.len() - 1) } else { String::new() };
    let mut text = format!("{}{more}", fresh[0].text);
    if text.chars().count() > 250 {
        text = text.chars().take(247).collect::<String>() + "...";
    }
    let sent = crate::tray::leak_toast(toast_title(&fresh[0], &s), &text);
    crate::log(&format!("leak alert toast {}", if sent { "sent" } else { "NOT shown (no tray icon yet)" }));
}

/// `Hive.exe --leak-check`: one sample on the console, plus what would alert.
pub fn cli(args: &[String]) {
    crate::console();
    let lim = Limits::from_env();
    let Some(s) = sample(lim.orphan_age) else {
        println!("could not read the process list");
        return;
    };
    println!("{}", metrics_line(&s));
    let mut top: Vec<&Proc> = s.procs.iter().collect();
    top.sort_by(|a, b| b.handles.cmp(&a.handles));
    for p in top.iter().take(5) {
        println!("  {:>10} handles  {:>6} MB commit  PID {:<7} {}", n(p.handles as u64), p.commit >> 20, p.pid, shown(&p.name));
    }
    let alerts = evaluate(&s, &lim);
    if alerts.is_empty() {
        println!("nothing over its line (handles {}, commit {:.0}%, orphans {})", n(lim.handles as u64), lim.commit_pct, lim.orphans);
    }
    for a in alerts {
        println!("WOULD ALERT: {}", a.text);
    }
    // Test hooks: --cleanup-dry / --cleanup [--only-pid N]; age comes from HIVE_LEAK_ORPHAN_MINS.
    let only = args.iter().position(|a| a == "--only-pid").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok());
    let dry = args.iter().any(|a| a == "--cleanup-dry");
    if dry || args.iter().any(|a| a == "--cleanup") {
        let ended = cleanup(&s.procs, lim.orphan_age, dry, only);
        if ended.is_empty() {
            println!("orphan cleanup: nothing to end");
        } else {
            for v in &ended {
                println!("  {} PID {}", v.name, v.pid);
            }
            println!("{}", cleanup_line(if dry { "would end" } else { "ended" }, &ended));
        }
    }
    println!("orphan cleanup is {}", if cleanup_enabled() { "on" } else { "off (HIVE_ORPHAN_CLEANUP=1 turns it on)" });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_claude_windows_are_never_leftovers() {
        let age = Duration::from_secs(30 * 60);
        let now = 1_000_000_000_000_000;
        let p = |pid, name: &str| Proc { pid, ppid: 999_999, name: name.into(), handles: 1, commit: 1, created: 1 };
        let procs = vec![p(10, "claude.exe"), p(11, "claude.exe"), p(12, "claude.exe"), p(13, "tail.exe")];
        let cmd = |pid| match pid {
            10 => Some(r#""C:\Program Files\WindowsApps\Claude_1\app\Claude.exe""#.to_string()),
            11 => Some(r#"Claude.exe --user-data-dir="C:\P\Team""#.to_string()),
            12 => Some("claude.exe --resume 01234567-89ab-cdef-0123-456789abcdef".to_string()),
            _ => None,
        };
        let live: Vec<u32> = desktop_mains(&procs, now, age, &cmd).iter().map(|v| v.pid).collect();
        assert_eq!(live, [10, 11], "a leftover agent still counts");
        let left = minus_ended(orphans(&procs, now, age), &desktop_mains(&procs, now, age, &cmd));
        assert_eq!(left, [("claude.exe".to_string(), 1), ("tail.exe".to_string(), 1)]);
    }
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn proc(pid: u32, name: &str, handles: u32, commit: u64) -> Proc {
        Proc { pid, ppid: 1, name: name.into(), handles, commit, created: 0 }
    }

    fn quiet() -> Sample {
        Sample { orphans: vec![], procs: vec![proc(4, "System", 3000, 0), proc(10, "a.exe", 100, 1 << 30)], total_handles: 3100, commit_bytes: 10 << 30, limit_bytes: 100 << 30, phys_free_bytes: 105 << 30, phys_total_bytes: 256 << 30, took_ms: 1.0 }
    }

    fn cp(pid: u32, ppid: u32, name: &str, created: u64) -> Proc {
        Proc { pid, ppid, name: name.into(), handles: 0, commit: 0, created }
    }

    #[test]
    fn cleanup_selects_only_allowed_old_orphans() {
        let hr = 36_000_000_000u64; // one hour of FILETIME
        let now = 1000 * hr;
        let old = now - 2 * hr;
        let young = now - hr / 10;
        let cmds = |pid: u32| match pid {
            20 => Some("bash -c until false; do sleep 1; done".to_string()),
            21 => Some("bash -c echo hi".to_string()),
            _ => None,
        };
        let v = vec![
            cp(5, 1, "explorer.exe", old),
            cp(10, 99, "tail.exe", old),
            cp(11, 99, "grep.exe", old),
            cp(12, 99, "sleep.exe", old),
            cp(13, 99, "timeout.exe", old),
            cp(14, 99, "head.exe", old),
            cp(15, 99, "CONHOST.EXE", old),
            cp(20, 99, "bash.exe", old),
            cp(21, 99, "bash.exe", old),
            cp(22, 99, "bash.exe", old), // command line unreadable
            cp(30, 99, "claude.exe", old),
            cp(31, 99, "node.exe", old),
            cp(32, 99, "python.exe", old),
            cp(33, 99, "Hive.exe", old),
            cp(40, 99, "tail.exe", young),
            cp(50, 5, "tail.exe", old),  // live parent
            cp(60, 70, "tail.exe", old), // parent pid reused: parent created later
            cp(70, 1, "cmd.exe", now - hr / 100),
        ];
        let got: Vec<u32> = select_victims(&v, now, Duration::from_secs(1800), &cmds, &|_| true, &HashSet::new()).iter().map(|x| x.pid).collect();
        assert_eq!(got, vec![10, 11, 12, 13, 14, 20, 60]); // conhost 15 kept: live sibling 30 (claude) shares parent 99
    }

    #[test]
    fn card168_session_id_reads_the_equals_form() {
        let id = "11111111-2222-3333-4444-555555555555";
        let eq = format!("claude.exe --output-format stream-json --verbose --resume={id} --permission-mode default");
        assert_eq!(session_id(&eq).as_deref(), Some(id));
        assert_eq!(session_id(&format!("claude.exe --session-id=\"{id}\"")).as_deref(), Some(id));
        assert_eq!(session_id(&format!("claude.exe --resume {id}")).as_deref(), Some(id));
        assert!(is_leftover_agent(&eq));
        assert_eq!(session_id("claude.exe --resume=zz"), None);
        assert_eq!(session_id("claude.exe --resume"), None);
    }

    #[test]
    fn card154_claude_and_node_rules() {
        let hr = 36_000_000_000u64;
        let now = 1000 * hr;
        let old = now - 2 * hr;
        let age = Duration::from_secs(1800);
        let sid = "--resume 0a1b2c3d-1111-2222-3333-444455556666";
        let cmds = |pid: u32| match pid {
            // Desktop mains: launcher parent gone, many children
            10 => Some("C:/Program Files/WindowsApps/Claude_1/app/Claude.exe --user-data-dir=C:/P/Team".to_string()),
            // Desktop main with no children still never ended
            11 => Some("C:/Program Files/WindowsApps/Claude_1/app/Claude.exe --user-data-dir=C:/P/Other".to_string()),
            20 => Some(format!("claude.exe --output-format stream-json {sid}")),
            21 => Some(format!("claude.exe {sid}")), // has a live child
            22 => Some("claude.exe --print".to_string()), // no session id
            30 => Some("node.exe C:/x/gateway-mcp.mjs".to_string()),
            31 => Some("node.exe -e require('http').createServer()".to_string()),
            32 => Some("node.exe C:/x/mcp-server.js".to_string()), // has a live child
            _ => None,
        };
        let v = vec![
            cp(10, 99, "claude.exe", old),
            cp(15, 10, "claude.exe", old),
            cp(11, 99, "claude.exe", old),
            cp(20, 99, "claude.exe", old),
            cp(25, 20, "conhost.exe", old),
            cp(21, 99, "claude.exe", old),
            cp(26, 21, "python.exe", old),
            cp(22, 99, "claude.exe", old),
            cp(30, 99, "node.exe", old),
            cp(31, 99, "node.exe", old),
            cp(32, 99, "node.exe", old),
            cp(33, 32, "python.exe", old),
        ];
        let quiet = |c: &str| c.contains("0a1b2c3d");
        let got: Vec<u32> = select_victims(&v, now, age, &cmds, &quiet, &HashSet::new()).iter().map(|x| x.pid).collect();
        assert_eq!(got, vec![20, 30, 25]); // 25: console of ended claude 20
        let busy = |_: &str| false;
        let got: Vec<u32> = select_victims(&v, now, age, &cmds, &busy, &HashSet::new()).iter().map(|x| x.pid).collect();
        assert_eq!(got, vec![30]); // transcript still written: claude 20 kept
        assert!(is_mcp_server("node C:/a/mcp-gateway/gateway.mjs") && !is_mcp_server("node -e http"));
        assert!(!is_mcp_server("node C:/dev/mcpanel/server.js") && !is_mcp_server(r"node C:\dev\dumpcmp\run.js"));
        assert!(is_mcp_server(r"node C:\x\node_modules\@modelcontextprotocol\server-fs\dist\index.js") && is_mcp_server("node x/filesystem-mcp/i.js"));
    }

    fn op_at(pid: u32, ppid: u32, name: &str, created: u64) -> Proc {
        Proc { pid, ppid, name: name.into(), handles: 0, commit: 0, created }
    }

    #[test]
    fn card154_ordinary_apps_never_count_as_orphans() {
        let hr = 36_000_000_000u64;
        let now = 1000 * hr;
        let old = now - 2 * hr;
        let v = vec![
            op_at(10, 99, "Discord.exe", old),
            op_at(11, 99, "steam.exe", old),
            op_at(12, 99, "abletonaudiocpl.exe", old),
            op_at(13, 99, "antigravity.exe", old),
            op_at(14, 99, "bash.exe", old),
            op_at(15, 99, "Python.exe", old),
        ];
        let got = orphans(&v, now, Duration::from_secs(1800));
        assert_eq!(orphan_summary(&got), "orphans 2: bash 1, python 1");
    }

    #[test]
    fn card154_alert_counts_only_what_cleanup_keeps() {
        let ended = vec![
            Victim { pid: 1, created: 0, name: "bash.exe".into() },
            Victim { pid: 2, created: 0, name: "bash.exe".into() },
            Victim { pid: 3, created: 0, name: "node.exe".into() },
        ];
        let left = minus_ended(vec![("bash.exe".into(), 9), ("claude.exe".into(), 4), ("node.exe".into(), 1)], &ended);
        assert_eq!(left, vec![("bash.exe".to_string(), 7), ("claude.exe".to_string(), 4)]);
        // 30 bash orphans all ending: nothing left, no alert
        let all = vec![Victim { pid: 1, created: 0, name: "bash.exe".into() }; 30];
        assert!(minus_ended(vec![("bash.exe".into(), 30)], &all).is_empty());
        let lim = Limits::from_env();
        let mut s = quiet();
        s.orphans = minus_ended(vec![("bash.exe".into(), 30)], &all);
        assert!(evaluate(&s, &lim).is_empty());
        s.orphans = vec![("claude.exe".into(), lim.orphans + 1)];
        assert!(evaluate(&s, &lim)[0].text.contains(&format!("claude {}", lim.orphans + 1)));
    }

    #[test]
    fn conhost_kept_with_live_sibling_or_child_ended_otherwise() {
        let hr = 36_000_000_000u64;
        let now = 1000 * hr;
        let old = now - 2 * hr;
        let no_cmd = |_: u32| None;
        let age = Duration::from_secs(1800);
        let pids = |v: &[Proc]| select_victims(v, now, age, &no_cmd, &|_| true, &HashSet::new()).iter().map(|x| x.pid).collect::<Vec<_>>();
        // live non-victim sibling (a node server on the same dead parent): kept
        assert_eq!(pids(&[cp(1, 99, "conhost.exe", old), cp(2, 99, "node.exe", old)]), Vec::<u32>::new());
        // a child of the conhost itself: kept
        assert_eq!(pids(&[cp(1, 99, "conhost.exe", old), cp(3, 1, "node.exe", old)]), Vec::<u32>::new());
        // no siblings: ended
        assert_eq!(pids(&[cp(1, 99, "conhost.exe", old)]), vec![1]);
        // siblings are all victims (tail, sleep) or other conhosts: ended
        assert_eq!(pids(&[cp(1, 99, "conhost.exe", old), cp(2, 99, "tail.exe", old), cp(3, 99, "sleep.exe", old), cp(4, 99, "conhost.exe", old)]), vec![1, 2, 3, 4]);
        // a sibling that is too young to be a victim keeps the conhost
        assert_eq!(pids(&[cp(1, 99, "conhost.exe", old), cp(2, 99, "tail.exe", now)]), Vec::<u32>::new());
    }

    #[test]
    fn conhost_serving_a_live_process_is_never_ended() {
        let hr = 36_000_000_000u64;
        let now = 1000 * hr;
        let old = now - 2 * hr;
        // A queued job: its shell (99) is gone, the job itself hangs off another dead parent (98).
        let v = [cp(1, 99, "conhost.exe", old), cp(2, 98, "turn.exe", old), cp(3, 97, "conhost.exe", old)];
        let got = select_victims(&v, now, Duration::from_secs(1800), &|_| None, &|_| true, &HashSet::from([1]));
        assert_eq!(got.iter().map(|x| x.pid).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn hosts_in_use_finds_the_console_of_a_live_child() {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: its own hidden console, as a shell started by an agent has.
        let mut c = std::process::Command::new("cmd.exe").args(["/c", "set /p x="]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).creation_flags(0x0800_0000).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        let (mut host, mut used) = (None, HashSet::new());
        while host.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            let s = sample(Duration::from_secs(1800)).expect("sample");
            used = hosts_in_use(&s.procs);
            host = s.procs.iter().find(|p| p.ppid == c.id() && p.name.eq_ignore_ascii_case("conhost.exe") && Some(p.pid) == console_host(c.id())).map(|p| p.pid);
        }
        drop(c.stdin.take());
        let _ = c.wait();
        assert!(used.contains(&host.expect("child has a console host of its own")));
    }

    #[test]
    fn wait_loop_detection_and_cleanup_line() {
        assert!(is_wait_loop("bash -c 'tail -F x'") && is_wait_loop("grep --line-buffered x") && is_wait_loop("while true"));
        assert!(!is_wait_loop("bash --login -i"));
        let e: Vec<Victim> = ["tail.exe", "tail.exe", "grep.exe"].iter().enumerate().map(|(i, n)| Victim { pid: i as u32, created: 1, name: n.to_string() }).collect();
        assert_eq!(cleanup_line("ended", &e), "orphan cleanup: ended 3 (tail 2, grep 1)");
    }

    #[test]
    fn quiet_pc_does_not_alert() {
        assert!(evaluate(&quiet(), &Limits::from_env()).is_empty());
    }

    #[test]
    fn four_causes_each_name_the_offender() {
        let lim = Limits::from_env();
        let mut s = quiet();
        s.procs.push(proc(77, "game.exe", 4_400_000, 30 << 30));
        s.commit_bytes = 90 << 30;
        let a = evaluate(&s, &lim);
        assert_eq!(a.len(), 2);
        assert!(a[0].text.starts_with("game.exe (PID 77) holds 4,400,000 handles"), "{}", a[0].text);
        assert!(a[1].text.starts_with("Commit (RAM plus page file) nearly full: 90 of 100 GB") && a[1].text.contains("Biggest: game.exe 30 GB"), "{}", a[1].text);
        let mut s = quiet();
        for i in 0..1600 {
            s.procs.push(proc(1000 + i, if i % 2 == 0 { "conhost.exe" } else { "python.exe" }, 50, 0));
        }
        assert!(evaluate(&s, &lim).is_empty(), "process or conhost count alone must not alert");
        s.commit_bytes = 90 << 30;
        let a = evaluate(&s, &lim);
        assert_eq!(a.len(), 1);
        assert!(a.iter().all(|x| x.text.chars().count() < 250), "{:?}", a.iter().map(|x| x.text.len()).collect::<Vec<_>>());
    }

    #[test]
    fn memory_alert_names_top_three_and_ignores_process_count() {
        let lim = Limits::from_env();
        let mut s = quiet();
        s.limit_bytes = 200 << 30;
        s.commit_bytes = 176 << 30;
        for i in 0..1900 {
            s.procs.push(proc(1000 + i, "bash.exe", 20, (i as u64 + 1) << 20));
        }
        s.procs.push(proc(7, "big.exe", 5, 40 << 30));
        let a = evaluate(&s, &lim);
        assert_eq!(a.len(), 1);
        assert!(a[0].text.starts_with("Commit (RAM plus page file) nearly full: 176 of 200 GB (88%)."), "{}", a[0].text);
        assert!(a[0].text.contains("Biggest: big.exe 40 GB, bash.exe 2 GB, bash.exe 2 GB"), "{}", a[0].text);
        // AC3: 105 GB of RAM free says commit, shows free RAM, never freeze
        assert!(a[0].text.contains("105 GB of RAM is free"), "{}", a[0].text);
        assert!(!a[0].text.contains("freeze"), "{}", a[0].text);
        assert_eq!(toast_title(&a[0], &s), "Memory commit nearly full");
        let mut low = quiet();
        low.limit_bytes = 200 << 30;
        low.commit_bytes = 190 << 30;
        low.phys_free_bytes = 10 << 30;
        let b = evaluate(&low, &lim);
        assert!(b[0].text.contains("may freeze"), "{}", b[0].text);
        assert!(toast_title(&b[0], &low).contains("freeze"));
        s.commit_bytes = 100 << 30;
        assert!(evaluate(&s, &lim).is_empty());
    }

    #[test]
    fn exact_limits_do_not_alert() {
        let lim = Limits::from_env();
        let mut s = quiet();
        s.procs.push(proc(5, "x.exe", lim.handles, 0));
        s.commit_bytes = 85 << 30;
        assert!(evaluate(&s, &lim).is_empty());
    }

    #[test]
    fn cooldown_announces_once() {
        let mk = || vec![Alert { key: "unit-test-key".into(), text: "x".into() }];
        assert_eq!(due(mk(), Duration::from_secs(60)).len(), 1);
        assert_eq!(due(mk(), Duration::from_secs(60)).len(), 0);
        assert_eq!(due(mk(), Duration::ZERO).len(), 1);
    }

    #[test]
    fn live_sample_matches_windows() {
        let s = sample(Duration::from_secs(1800)).expect("sample");
        assert!(s.procs.len() > 20, "{} processes", s.procs.len());
        assert!(s.total_handles > 1000 && s.limit_bytes > s.commit_bytes / 2);
        let me = std::process::id();
        let mine = s.procs.iter().find(|p| p.pid == me).expect("own process in the list");
        let mut real = 0u32;
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut real) };
        assert!(mine.name.to_lowercase().contains("hive"), "name {:?}", mine.name);
        assert!((mine.handles as i64 - real as i64).abs() < 40, "snapshot {} vs GetProcessHandleCount {}", mine.handles, real);
        assert!(mine.commit > (1 << 20));
        assert!(mine.ppid != 0);
    }

    const MIN: u64 = 60 * 10_000_000;

    fn op(pid: u32, ppid: u32, name: &str, age_min: u64) -> Proc {
        let now = 1_000_000 * MIN;
        Proc { pid, ppid, name: name.into(), handles: 1, commit: 0, created: now - age_min * MIN }
    }

    #[test]
    fn orphans_group_by_image_and_respect_age() {
        let now = 1_000_000 * MIN;
        let age = Duration::from_secs(30 * 60);
        let mut v = vec![op(1, 0, "System", 9000), op(2, 1, "live-parent.exe", 500)];
        for i in 0..3 {
            v.push(op(10 + i, 999, "bash.exe", 120)); // parent 999 does not exist
        }
        v.push(op(20, 999, "Tail.exe", 45));
        v.push(op(21, 999, "tail.exe", 31));
        v.push(op(22, 999, "sleep.exe", 29)); // too young
        v.push(op(23, 2, "child.exe", 100)); // parent alive and older
        v.push(op(24, 999, "explorer.exe", 900)); // never counted
        v.push(op(25, 999, "node.exe", 0)); // brand new
        let got = orphans(&v, now, age);
        assert_eq!(got, vec![("bash.exe".to_string(), 3), ("tail.exe".to_string(), 2)]);
        assert_eq!(orphan_summary(&got), "orphans 5: bash 3, tail 2");
        assert_eq!(orphan_summary(&[]), "orphans 0");
    }

    #[test]
    fn reused_parent_pid_counts_as_orphan_and_summary_keeps_top_five() {
        let now = 1_000_000 * MIN;
        // Parent pid 50 exists but was created after the child: the real parent died and the pid was reused.
        let mut v = vec![op(50, 1, "cmd.exe", 10), op(51, 50, "conhost.exe", 200)];
        for (i, nm) in ["bash.exe", "sh.exe", "node.exe", "python.exe", "tail.exe", "grep.exe"].iter().enumerate() {
            v.push(op(100 + i as u32, 777, nm, 100));
        }
        let got = orphans(&v, now, Duration::from_secs(1800));
        assert_eq!(got.len(), 7);
        assert_eq!(orphan_summary(&got).matches(',').count(), 4);
    }

    #[test]
    fn orphan_alert_over_limit_only() {
        let lim = Limits::from_env();
        let mut s = quiet();
        s.orphans = vec![("bash.exe".into(), lim.orphans)];
        assert!(evaluate(&s, &lim).is_empty());
        s.orphans = vec![("bash.exe".into(), lim.orphans), ("tail.exe".into(), 1)];
        let a = evaluate(&s, &lim);
        assert_eq!(a.len(), 1);
        assert!(a[0].text.contains(&format!("bash {}, tail 1", lim.orphans)) && a[0].key == "orphans", "{}", a[0].text);
    }

    #[test]
    fn thousands() {
        assert_eq!(n(0), "0");
        assert_eq!(n(999), "999");
        assert_eq!(n(4_402_113), "4,402,113");
    }
}
