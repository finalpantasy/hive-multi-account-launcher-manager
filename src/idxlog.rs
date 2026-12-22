//! The big index files (hive-stats.json, hive-ctx-index.json, hive-top-chats.json) as an append-only
//! log: one line per file entry, `{"k":<path>,"e":<entry>}` (`"e":null` drops the key), after a header
//! line `{"hive_log":1,"version":N}`. Later lines win. A save appends only the entries that changed
//! since the last one and rewrites the whole file ("compacts") only when the appended part has grown
//! past a quarter of it, or when the file is not what this process last wrote. A load parses the lines
//! on several threads. A file in the old single-object format still loads (the caller reads it, and
//! the first save writes the log form; the old file is kept once as `.bak`).
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A cheap fingerprint of everything in an entry that can change; equal means "no need to write it again".
pub trait Sig {
    fn sig(&self) -> u64;
}

/// Mixes numbers into one fingerprint.
pub fn mix(parts: &[u64]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for p in parts {
        h = (h ^ *p).wrapping_mul(0x100000001b3);
        h ^= h >> 29;
    }
    h
}

/// What the last load or save left on disk.
#[derive(Default, Clone)]
struct State {
    path: PathBuf,
    /// key -> fingerprint of the entry as saved.
    sigs: HashMap<String, u64>,
    /// File length after our last write (`UNKNOWN`: do not append, rewrite).
    len: u64,
    /// Length of the file after its last compaction.
    base: u64,
}

const UNKNOWN: u64 = u64::MAX;
/// Never compact for less appended data than this.
const MIN_APPEND: u64 = 1 << 20;

/// The save state an index carries (not part of its data).
#[derive(Default)]
pub struct Saved(Mutex<Option<State>>);

impl Clone for Saved {
    fn clone(&self) -> Saved {
        Saved(Mutex::new(self.0.lock().ok().and_then(|s| s.clone())))
    }
}

#[derive(Deserialize)]
struct Rec<V> {
    k: String,
    #[serde(default = "none")]
    e: Option<V>,
}
fn none<V>() -> Option<V> {
    None
}

fn header(version: u32) -> Vec<u8> {
    format!("{{\"hive_log\":1,\"version\":{version}}}\n").into_bytes()
}

/// The new-format file: (version, entries, save state), or None when the file is missing or in the old format.
pub fn load<V: DeserializeOwned + Send + Sig>(path: &Path) -> Option<(u32, HashMap<String, V>, Saved)> {
    let bytes = std::fs::read(path).ok()?;
    let nl = bytes.iter().position(|b| *b == b'\n')?;
    #[derive(Deserialize)]
    struct Head {
        hive_log: u32,
        version: u32,
    }
    let head: Head = serde_json::from_slice(&bytes[..nl]).ok()?;
    if head.hive_log != 1 {
        return None;
    }
    let body = &bytes[nl + 1..];
    let lines: Vec<&[u8]> = body.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let parse = |part: &[&[u8]]| -> Vec<(Rec<V>, u64, u64)> {
        part.iter()
            .filter_map(|l| serde_json::from_slice::<Rec<V>>(l).ok().map(|r| (r, l.len() as u64 + 1)))
            .map(|(r, n)| {
                let s = r.e.as_ref().map_or(0, |v| v.sig());
                (r, s, n)
            })
            .collect()
    };
    let recs: Vec<Vec<(Rec<V>, u64, u64)>> = if threads < 2 || lines.len() < 512 {
        vec![parse(&lines)]
    } else {
        let per = lines.len().div_ceil(threads);
        std::thread::scope(|s| {
            let hs: Vec<_> = lines.chunks(per).map(|c| s.spawn(move || parse(c))).collect();
            hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        })
    };
    let mut map: HashMap<String, V> = HashMap::with_capacity(lines.len());
    let mut sigs: HashMap<String, u64> = HashMap::with_capacity(lines.len());
    // Bytes of the newest line of each key: the size a compacted file would have.
    let mut live: HashMap<String, u64> = HashMap::with_capacity(lines.len());
    for (r, s, n) in recs.into_iter().flatten() {
        match r.e {
            Some(v) => {
                live.insert(r.k.clone(), n);
                sigs.insert(r.k.clone(), s);
                map.insert(r.k, v);
            }
            None => {
                live.remove(&r.k);
                sigs.remove(&r.k);
                map.remove(&r.k);
            }
        }
    }
    let len = bytes.len() as u64;
    // A last line cut off mid-write: the next save rewrites the file instead of appending to it.
    let clean = bytes.last() == Some(&b'\n');
    // Superseded lines already in the file count as appended. Taking the whole length as the base let every
    // restart add another quarter: 50 MB of entries had become a 169 MB file.
    let base = (nl as u64 + 1 + live.values().sum::<u64>()).min(len);
    let state = State { path: path.to_path_buf(), sigs, len: if clean { len } else { UNKNOWN }, base };
    Some((head.version, map, Saved(Mutex::new(Some(state)))))
}

/// Keeps the old-format file once as `<name>.bak` (before the first save in the new format replaces it).
pub fn keep_backup(path: &Path) {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    let bak = PathBuf::from(bak);
    if path.exists() && !bak.exists() {
        let _ = std::fs::copy(path, &bak);
    }
}

fn line<V: Serialize>(buf: &mut Vec<u8>, k: &str, v: Option<&V>) {
    buf.extend_from_slice(b"{\"k\":");
    let _ = serde_json::to_writer(&mut *buf, k);
    buf.extend_from_slice(b",\"e\":");
    match v {
        Some(v) => {
            let _ = serde_json::to_writer(&mut *buf, v);
        }
        None => buf.extend_from_slice(b"null"),
    }
    buf.extend_from_slice(b"}\n");
}

/// Save `files` to `path`. Appends the changes when it can, else rewrites the file. Returns the bytes written.
pub fn save<V: Serialize + Sig>(path: &Path, version: u32, files: &HashMap<String, V>, saved: &Saved) -> u64 {
    let Ok(mut guard) = saved.0.lock() else { return 0 };
    let st = guard.get_or_insert_with(|| State { len: UNKNOWN, base: 0, ..State::default() });
    let on_disk = std::fs::metadata(path).ok().map(|m| m.len());
    let known = st.path == path && st.len != UNKNOWN && on_disk == Some(st.len);
    if known {
        let mut buf = Vec::new();
        let mut changed: Vec<(&String, u64)> = Vec::new();
        for (k, v) in files {
            let s = v.sig();
            if st.sigs.get(k) != Some(&s) {
                line(&mut buf, k, Some(v));
                changed.push((k, s));
            }
        }
        let gone: Vec<String> = st.sigs.keys().filter(|k| !files.contains_key(*k)).cloned().collect();
        for k in &gone {
            line::<V>(&mut buf, k, None);
        }
        if buf.is_empty() {
            return 0;
        }
        if (st.len - st.base) + buf.len() as u64 <= (st.base / 4).max(MIN_APPEND) {
            use std::io::Write;
            let ok = std::fs::OpenOptions::new().append(true).open(path).and_then(|mut f| f.write_all(&buf)).is_ok();
            if ok {
                st.len += buf.len() as u64;
                for (k, s) in changed {
                    st.sigs.insert(k.clone(), s);
                }
                for k in gone {
                    st.sigs.remove(&k);
                }
                return buf.len() as u64;
            }
            st.len = UNKNOWN;
            return 0;
        }
    }
    // Rewrite everything.
    let mut buf = header(version);
    for (k, v) in files {
        line(&mut buf, k, Some(v));
    }
    if crate::fsutil::write_atomic(path, &buf).is_ok() {
        *st = State { path: path.to_path_buf(), sigs: files.iter().map(|(k, v)| (k.clone(), v.sig())).collect(), len: buf.len() as u64, base: buf.len() as u64 };
        buf.len() as u64
    } else {
        st.len = UNKNOWN;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct E {
        n: u64,
        pad: String,
    }
    impl Sig for E {
        fn sig(&self) -> u64 {
            self.n
        }
    }

    /// A restart (load) between saves must not let superseded lines pile up.
    #[test]
    fn file_stays_bounded_across_restarts() {
        let path = std::env::temp_dir().join(format!("hive-idxlog-{}.json", std::process::id()));
        let entry = |n| E { n, pad: "x".repeat(20_000) };
        let mut files: HashMap<String, E> = (0..200).map(|i| (format!("k{i}"), entry(0))).collect();
        save(&path, 1, &files, &Saved::default());
        let full = std::fs::metadata(&path).unwrap().len();
        for round in 1..=40u64 {
            let (_, back, saved) = load::<E>(&path).unwrap();
            files = back;
            for i in 0..40 {
                files.insert(format!("k{i}"), entry(round));
            }
            save(&path, 1, &files, &saved);
            let len = std::fs::metadata(&path).unwrap().len();
            assert!(len <= full + (full / 4).max(MIN_APPEND) + 1000, "round {round}: {len} from {full}");
        }
        let (_, back, _) = load::<E>(&path).unwrap();
        assert_eq!((back.len(), back["k0"].n, back["k199"].n), (200, 40, 0));
        let _ = std::fs::remove_file(&path);
    }
}
