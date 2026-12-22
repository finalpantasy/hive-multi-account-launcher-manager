//! Shared helpers for the small state files that many Hive processes touch at once (hooks run
//! from ~100 chats). Two pieces:
//! - [`lock`]: a cross-process lock on `<file>.lock`, taken by opening it with no sharing. The OS
//!   frees it when the holder drops it or dies, and the lock file is never deleted, so a live
//!   holder is never cut out from under.
//! - [`write_atomic`] and [`update`]: write to a temp name unique to this process and call, then
//!   rename over the target. A reader sees the old file or the new one, never half of one.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long [`lock`] waits for another holder before giving up.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The longest a hook waits for a lock (hook timeouts are 5 s): on timeout it skips its update.
pub const HOOK_WAIT: Duration = Duration::from_secs(1);

/// A held lock; released on drop.
pub struct Lock {
    _f: File,
}

fn lock_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

/// Take the lock for `path` (the lock file is `<path>.lock`), waiting up to 5 seconds.
/// None when the folder is missing or the wait ran out: the caller skips its write.
pub fn lock(path: &Path) -> Option<Lock> {
    lock_for(path, LOCK_WAIT)
}

pub fn lock_for(path: &Path, wait: Duration) -> Option<Lock> {
    let lp = lock_path(path);
    let start = Instant::now();
    let mut tries = 0u32;
    loop {
        // share_mode(0): while one handle is open, every other open fails.
        match OpenOptions::new().write(true).create(true).share_mode(0).open(&lp) {
            Ok(f) => return Some(Lock { _f: f }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {}
        }
        if start.elapsed() >= wait {
            return None;
        }
        // Back off with a little jitter so many waiters do not all hammer the folder at once.
        let ms = (1u64 << tries.min(4)) + (std::process::id() as u64 + tries as u64 * 7) % 5;
        tries += 1;
        std::thread::sleep(Duration::from_millis(ms));
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A temp name beside `path`, unique to this process and call.
fn tmp_name(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    PathBuf::from(s)
}

/// Write `bytes` to `path` through a temp file and a rename. The rename is retried briefly
/// (a reader can hold the target for a moment). No temp file is left behind on failure.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_name(path);
    let r = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        let mut last = Ok(());
        for _ in 0..40 {
            last = std::fs::rename(&tmp, path);
            if last.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        last
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Locked read-modify-write: take the lock, read `path` (None when missing), call `f`, and
/// when it returns bytes write them atomically. False when the lock could not be taken or the
/// write failed. A folder that does not exist is not created.
#[allow(dead_code)]
pub fn update(path: &Path, f: impl FnOnce(Option<Vec<u8>>) -> Option<Vec<u8>>) -> bool {
    update_wait(path, LOCK_WAIT, f)
}

/// [`update`] with its own limit on the wait for the lock.
pub fn update_wait(path: &Path, wait: Duration, f: impl FnOnce(Option<Vec<u8>>) -> Option<Vec<u8>>) -> bool {
    let Some(_guard) = lock_for(path, wait) else { return false };
    let old = match std::fs::read(path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // Locked or unreadable right now (scanner, indexer): never mistake it for an empty file.
        Err(_) => return false,
    };
    let new = f(old);
    match new {
        Some(b) => write_atomic(path, &b).is_ok(),
        None => true,
    }
}

/// [`update`] for a JSON file: `f` edits the value (the default when the file is missing or
/// does not parse) and returns whether to save it.
#[allow(dead_code)]
pub fn update_json<T: serde::Serialize + serde::de::DeserializeOwned + Default>(path: &Path, f: impl FnOnce(&mut T) -> bool) -> bool {
    update_json_wait(path, LOCK_WAIT, f)
}

pub fn update_json_wait<T: serde::Serialize + serde::de::DeserializeOwned + Default>(path: &Path, wait: Duration, f: impl FnOnce(&mut T) -> bool) -> bool {
    update_wait(path, wait, |old| {
        let mut v: T = match old {
            None => T::default(),
            Some(b) => match serde_json::from_slice(&b) {
                Ok(v) => v,
                Err(_) => {
                    // Keep the unreadable bytes before the default replaces them.
                    let mut bad = path.as_os_str().to_owned();
                    bad.push(".bad");
                    if !b.is_empty() {
                        let _ = std::fs::write(std::path::PathBuf::from(bad), &b);
                    }
                    T::default()
                }
            },
        };
        if f(&mut v) { serde_json::to_vec(&v).ok() } else { None }
    })
}

/// Write `s` to `w` and flush, ignoring a closed or broken pipe. `print!` panics there, and a
/// hook built with panic = "abort" would exit non-zero.
pub fn emit_to<W: Write>(w: &mut W, s: &str) -> bool {
    w.write_all(s.as_bytes()).and_then(|_| w.flush()).is_ok()
}

/// [`emit_to`] on stdout.
pub fn out(s: &str) -> bool {
    emit_to(&mut std::io::stdout(), s)
}

/// [`out`] plus a line break.
pub fn outln(s: &str) -> bool {
    out(&format!("{s}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hive-fsutil-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unreadable_or_corrupt_file_is_never_silently_replaced() {
        let d = temp("bad");
        let p = d.join("s.json");
        // A directory where the file should be: read fails with something other than NotFound.
        let blocked = d.join("blocked.json");
        std::fs::create_dir_all(&blocked).unwrap();
        let mut ran = false;
        assert!(!update_wait(&blocked, Duration::from_secs(2), |_| { ran = true; Some(b"x".to_vec()) }));
        assert!(!ran && blocked.is_dir());
        // Missing file: f sees None.
        assert!(update_json_wait::<Vec<u32>>(&p, Duration::from_secs(2), |v| { v.push(1); true }));
        // Corrupt file: old bytes are kept in .bad before the default is written.
        std::fs::write(&p, b"{not json").unwrap();
        assert!(update_json_wait::<Vec<u32>>(&p, Duration::from_secs(2), |v| { v.push(2); true }));
        assert_eq!(std::fs::read(d.join("s.json.bad")).unwrap(), b"{not json");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[2]");
    }

    #[test]
    fn eight_threads_lose_no_update_and_never_tear_the_file() {
        hammer(8, 50);
    }

    /// The full size (about 85 s under load): `cargo test --release -- --ignored thirty_two`.
    #[test]
    #[ignore]
    fn thirty_two_threads_lose_no_update_and_never_tear_the_file() {
        hammer(32, 200);
    }

    fn hammer(threads: u64, per: u64) {
        let d = temp("conc");
        let path = d.join("n.json");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A reader checks that every read is whole JSON while the writers run.
        let reader = {
            let (p, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut torn = 0;
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                    if let Ok(b) = std::fs::read(&p) {
                        if serde_json::from_slice::<std::collections::HashMap<String, u64>>(&b).is_err() {
                            torn += 1;
                        }
                    }
                }
                torn
            })
        };
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..per {
                        let ok = update_json_wait::<std::collections::HashMap<String, u64>>(&p, Duration::from_secs(120), |m| {
                            *m.entry("n".into()).or_default() += 1;
                            true
                        });
                        assert!(ok, "an update was refused");
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(reader.join().unwrap(), 0, "a reader saw torn JSON");
        let m: std::collections::HashMap<String, u64> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(m["n"], threads * per);
        assert!(std::fs::read_dir(&d).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")), "no temp file left");
        let _ = std::fs::remove_dir_all(&d);
    }

    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    #[test]
    fn a_closed_pipe_is_reported_not_a_panic() {
        assert!(!emit_to(&mut Closed, "text"));
        let mut v = Vec::new();
        assert!(emit_to(&mut v, "ok"));
        assert_eq!(v, b"ok");
    }

    #[test]
    fn a_second_taker_waits_and_the_lock_file_survives() {
        let d = temp("lock");
        let path = d.join("x.json");
        let g = lock(&path).unwrap();
        assert!(lock_for(&path, Duration::from_millis(50)).is_none(), "held lock must refuse a second taker");
        drop(g);
        assert!(lock_for(&path, Duration::from_millis(50)).is_some());
        assert!(d.join("x.json.lock").exists(), "the lock file is never deleted");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_folder_is_not_created_and_the_update_is_refused() {
        let d = temp("missing").join("nope");
        assert!(!update(&d.join("a.json"), |_| Some(b"{}".to_vec())));
        assert!(!d.exists());
    }
}
