//! `Hive.exe --ioprofile`: run each tray poll once or a few times against the real data and print the
//! bytes it read and wrote (process I/O counters), so the tray's disk traffic can be attributed to a
//! timer without ETW. Headless: no tray, no hooks, no cards. Data files resolve next to the exe, so run
//! a copy of the build in its own folder (with a copy of hive.json) and a private TEMP.

use crate::config::Config;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};

pub fn counters() -> (u64, u64) {
    unsafe {
        let mut c: IO_COUNTERS = std::mem::zeroed();
        GetProcessIoCounters(GetCurrentProcess(), &mut c);
        (c.ReadTransferCount, c.WriteTransferCount)
    }
}

/// Bytes read, bytes written and milliseconds for one call of `f`.
pub fn measure<T>(f: impl FnOnce() -> T) -> (u64, u64, u128, T) {
    let (r0, w0) = counters();
    let t = Instant::now();
    let v = f();
    let ms = t.elapsed().as_millis();
    let (r1, w1) = counters();
    (r1 - r0, w1 - w0, ms, v)
}

fn row<T>(name: &str, n: usize, gap: Duration, mut f: impl FnMut() -> T) {
    let mut r = Vec::new();
    for i in 0..n {
        if i > 0 && !gap.is_zero() {
            std::thread::sleep(gap);
        }
        let (rb, wb, ms, _) = measure(&mut f);
        r.push((rb, wb, ms));
    }
    let avg = |g: fn(&(u64, u64, u128)) -> u64| r.iter().map(g).sum::<u64>() / r.len().max(1) as u64;
    let line: Vec<String> = r.iter().map(|x| format!("{}K/{}K/{}ms", x.0 >> 10, x.1 >> 10, x.2)).collect();
    println!("{name:34} n={n} avg read {:>8} KB  write {:>8} KB  | {}", avg(|x| x.0) >> 10, avg(|x| x.1) >> 10, line.join(" "));
}

pub fn cli(args: &[String], cfg: &Config) {
    let gap = Duration::from_secs(args.first().and_then(|s| s.parse().ok()).unwrap_or(4));
    println!("(read KB / write KB / ms per call; gap between calls {gap:?})");
    row("antigravity::signature", 3, Duration::ZERO, crate::antigravity::signature);
    row("antigravity::all_chats", 6, gap, || crate::antigravity::all_chats(cfg).len());
    row("kimi::signature", 3, Duration::ZERO, crate::kimi::signature);
    row("events::read_since(tail)", 3, Duration::ZERO, || crate::events::read_since(u64::MAX / 2).0.len());
    row("events::read_recent", 1, Duration::ZERO, || crate::events::read_recent().len());
    row("claude usage x accounts", 3, Duration::ZERO, || {
        for a in &cfg.accounts {
            let org = match crate::claude::org(cfg, a) {
                crate::claude::Org::Id(id) => Some(id),
                _ => None,
            };
            let _ = crate::claude::usage(cfg, a, org.as_deref());
            let _ = crate::claude::usage_samples(cfg, a, org.as_deref());
        }
    });
    row("scan_alarms", 3, Duration::from_secs(5), || crate::tray::scan_alarms(cfg).ctx.len());
}

// ---- live attribution inside the tray (HIVE_IOPROF=1, test runs only) ----------------------------

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// True when `HIVE_IOPROF` is set: the tray counts the bytes each section reads and writes, logs a
/// table every minute, and (so a test tray cannot disturb the real one) uses its own window class and
/// mutex, shows no cards and starts no vault or leak jobs.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("HIVE_IOPROF").is_some())
}

/// Live profiling on the real tray: `HIVE_IOPROF_LIVE=1` in the tray's environment, or an empty file named
/// `hive-ioprof` next to hive.json (delete it to stop). Read once at start. Only counts and logs: the real
/// tray keeps its own mutex, window class, cards, vault and leak jobs. Off by default.
pub fn live() -> bool {
    static LIVE: OnceLock<bool> = OnceLock::new();
    *LIVE.get_or_init(|| !on() && (std::env::var_os("HIVE_IOPROF_LIVE").is_some() || crate::data_file("hive-ioprof").exists()))
}

/// Counting is active (test tray or live profiling).
pub fn active() -> bool {
    on() || live()
}

static TABLE: Mutex<BTreeMap<&'static str, (u64, u64, u64)>> = Mutex::new(BTreeMap::new());

/// Adds the process I/O done between its creation and its drop to the row `name`. Process-wide counters:
/// work on other threads in the same moment lands in the row too (the report says so).
pub struct Guard(&'static str, (u64, u64));

pub fn section(name: &'static str) -> Option<Guard> {
    active().then(|| Guard(name, counters()))
}

impl Drop for Guard {
    fn drop(&mut self) {
        let (r, w) = counters();
        if let Ok(mut t) = TABLE.lock() {
            let e = t.entry(self.0).or_default();
            e.0 += r.saturating_sub(self.1 .0);
            e.1 += w.saturating_sub(self.1 .1);
            e.2 += 1;
        }
    }
}

/// Every minute: the whole process's bytes and each section's, to hive.log.
pub fn start_reporter() {
    if !active() {
        return;
    }
    std::thread::spawn(|| {
        let mut last = counters();
        loop {
            std::thread::sleep(Duration::from_secs(60));
            let now = counters();
            let rows: Vec<String> = TABLE
                .lock()
                .map(|mut t| std::mem::take(&mut *t).into_iter().map(|(k, v)| format!("{k}={}K/{}K/{}x", v.0 >> 10, v.1 >> 10, v.2)).collect())
                .unwrap_or_default();
            crate::log(&format!("ioprof{} 60s: total {}K read {}K written | {}", if live() { " live" } else { "" }, (now.0 - last.0) >> 10, (now.1 - last.1) >> 10, rows.join(" ")));
            last = now;
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn live_profiler_is_off_without_flag_and_sections_do_nothing() {
        if std::env::var_os("HIVE_IOPROF").is_none() && std::env::var_os("HIVE_IOPROF_LIVE").is_none() && !crate::data_file("hive-ioprof").exists() {
            assert!(!super::live());
            assert!(!super::active());
            assert!(super::section("x").is_none());
        }
    }

    #[test]
    fn guard_counts_bytes_into_a_row() {
        let g = super::Guard("test row", super::counters());
        let _ = std::fs::read(std::env::current_exe().unwrap());
        drop(g);
        let t = super::TABLE.lock().unwrap();
        let e = t.get("test row").unwrap();
        assert!(e.0 > 0 && e.2 == 1);
    }
}
