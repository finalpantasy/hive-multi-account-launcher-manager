//! Token and cost statistics for the dashboard, read from Claude Code's own
//! transcripts (~/.claude/projects/<folder>/<session>.jsonl, subagents included).
//!
//! Each assistant reply carries its usage: input, cache writes (5-minute and 1-hour),
//! cache reads, output, the model, and whether it ran in fast mode. A reply is written
//! several times while it streams (up to 25 copies with the same message id and
//! request id), so each counts once, as its last (largest) copy. Every account shares
//! the one transcripts folder: a transcript's session id is matched to an account
//! through that account's chat records (their cliSessionId); the rest are chats run in
//! a terminal or elsewhere.
//!
//! The first read covers every file (it can be many GB) on worker threads; after
//! that only files whose size or time changed are read again. Codex compresses a rollout
//! about a week old to `<name>.jsonl.zst`: those are decoded as a stream (see `Unzst`). Cost is the API price
//! of the same tokens, for comparison: a subscription doesn't bill per token.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[path = "idxlog.rs"]
mod idxlog;

// ---- prices -----------------------------------------------------------------

/// API prices per million tokens: (input, output, cache read). Claude cache writes cost
/// 1.25x input (5-minute) and 2x input (1-hour). From the claude-api reference,
/// 2026-10-06; the 4.1-and-older Opus rate is from memory. OpenAI rows are in `OPENAI`.
fn price(model: &str) -> Option<(f64, f64, f64)> {
    // OpenAI (Codex) standard tier, short context, from developers.openai.com/api/docs/pricing
    // (platform.openai.com/docs/pricing redirects there), fetched 2026-12-22: (input, output,
    // cached input). gpt-daybreak-blue-latest is not on that page, so it stays unpriced.
    const OPENAI: [(&str, (f64, f64, f64)); 8] = [
        ("gpt-6.3-astra", (8.0, 40.0, 0.40)),
        ("gpt-6.2-astra", (8.0, 40.0, 0.40)),
        ("gpt-6.2-sol", (2.0, 10.0, 0.10)),
        ("gpt-6.1-sol", (2.0, 10.0, 0.10)),
        ("gpt-6.1-terra", (1.0, 5.0, 0.05)),
        ("gpt-6-astra", (10.0, 50.0, 1.0)),
        ("gpt-6-sol", (2.0, 10.0, 0.20)),
        ("gpt-6-luna", (0.10, 0.50, 0.01)),
    ];
    // Google Gemini API standard tier, from ai.google.dev/gemini-api/docs/pricing (now
    // aistudio.google.com/docs/pricing), fetched 2026-11-26: (input, output incl. thinking, cached
    // input) per 1M tokens. Exact names only (the two tiered hydrogen names are explicit rows below). Models with a price that changes by date or by prompt size
    // (gemini-4-carbon and -argon rise on 2026-12-01, 3.x Flash on 2027-01-01, 3.1 Pro above 200k)
    // and models not on the page stay unpriced: tokens only.
    const GEMINI: [(&str, (f64, f64, f64)); 8] = [
        ("gemini-4-neon", (3.0, 15.0, 0.15)),
        ("gemini-4-hydrogen", (1.5, 7.5, 0.075)),
        // Not on Google's page: priced at the base gemini-4-hydrogen rate (2026-11-26).
        ("gemini-4-hydrogen-tiered-high", (1.5, 7.5, 0.075)),
        ("gemini-4-hydrogen-tiered-xhigh", (1.5, 7.5, 0.075)),
        ("gemini-3.5-flash-lite", (0.30, 2.50, 0.03)),
        ("gemini-3.1-flash-lite", (0.25, 1.50, 0.025)),
        ("gemini-2.5-flash-lite", (0.10, 0.40, 0.01)),
        ("gemini-3-flash-preview", (0.50, 3.0, 0.05)),
    ];
    if model.starts_with("gemini-") {
        return GEMINI.iter().find(|(m, _)| *m == model).map(|(_, v)| *v);
    }
    // Moonshot's Kimi API, from platform.kimi.ai/docs/pricing/chat (platform.moonshot.ai redirects
    // there), fetched 2026-11-26: (input, output incl. thinking, cached input) per 1M tokens, flat
    // across context sizes. A 5-minute cache write costs the input price and a 1-hour one twice that
    // (the page's "5m writes" and "1h writes" columns). Exact names only: `kimi-code/k3.1-pro` in Kimi
    // Code's files is `kimi-k3.1-pro` here (see `kimi::model_name`); `kimi-for-coding`, `k3-256k` and
    // the K2.8 preview are not on the page and stay unpriced (tokens only).
    const KIMI: [(&str, (f64, f64, f64)); 6] = [
        ("kimi-k3.1-pro", (2.0, 10.0, 0.20)),
        ("kimi-k3.1-pro-highspeed", (4.0, 20.0, 0.20)),
        ("kimi-k3", (3.0, 15.0, 0.30)),
        ("kimi-k2.7-code", (0.95, 4.0, 0.19)),
        ("kimi-k2.7-code-highspeed", (1.90, 8.0, 0.38)),
        ("kimi-k2.6", (0.95, 4.0, 0.16)),
    ];
    if model.starts_with("kimi-") {
        return KIMI.iter().find(|(m, _)| *m == model).map(|(_, v)| *v);
    }
    const TABLE: [(&str, (f64, f64, f64)); 25] = [
        ("claude-fable-5", (10.0, 50.0, 1.0)),
        ("claude-fable-5-1", (10.0, 50.0, 0.25)),
        ("claude-fable-5-2", (8.0, 40.0, 0.20)),
        ("claude-mythos-5", (10.0, 50.0, 1.0)),
        ("claude-mythos-5-1", (10.0, 50.0, 0.25)),
        ("claude-mythos-5-2", (8.0, 40.0, 0.20)),
        ("claude-opus-5-6", (4.0, 20.0, 0.20)),
        ("claude-opus-5-5", (4.0, 20.0, 0.20)),
        ("claude-opus-5", (5.0, 25.0, 0.50)),
        ("claude-opus-4-8", (5.0, 25.0, 0.50)),
        ("claude-opus-4-7", (5.0, 25.0, 0.50)),
        ("claude-opus-4-6", (5.0, 25.0, 0.50)),
        ("claude-opus-4-5", (5.0, 25.0, 0.50)),
        ("claude-opus-4-1", (15.0, 75.0, 1.50)),
        ("claude-opus-4", (15.0, 75.0, 1.50)),
        ("claude-sonnet-5-6", (2.0, 10.0, 0.10)),
        ("claude-sonnet-5-5", (2.0, 10.0, 0.10)),
        ("claude-sonnet-5", (2.0, 10.0, 0.20)),
        ("claude-sonnet-4-6", (3.0, 15.0, 0.30)),
        ("claude-sonnet-4-5", (3.0, 15.0, 0.30)),
        ("claude-sonnet-4", (3.0, 15.0, 0.30)),
        ("claude-haiku-5-5", (0.10, 0.50, 0.01)),
        // A prompt over 100k tokens (see `HAIKU_LONG`).
        ("claude-haiku-5-5:long", (0.50, 2.50, 0.05)),
        ("claude-haiku-4-5", (1.0, 5.0, 0.10)),
        ("claude-3-5-haiku", (0.80, 4.0, 0.08)),
    ];
    // Longest matching prefix: "claude-opus-5-5" before "claude-opus-5".
    // A Claude prefix must end on a name boundary: "claude-fable-5-20260101" is not "claude-fable-5-2".
    let long = model.ends_with(":long");
    TABLE
        .iter()
        .chain(OPENAI.iter())
        .filter(|(p, _)| {
            if let Some(base) = p.strip_suffix(":long") {
                long && model.starts_with(base)
            } else if p.starts_with("claude-") {
                model.strip_prefix(p).is_some_and(|r| r.is_empty() || r.starts_with(['-', ':', '[', '@']))
            } else {
                model.starts_with(p)
            }
        })
        .max_by_key(|(p, _)| p.len())
        .map(|(_, v)| *v)
}

/// Haiku 5.5 charges five times as much for a reply whose prompt is over this many tokens. Such
/// replies are grouped as "claude-haiku-5-5:long".
const HAIKU_LONG: u64 = 100_000;

/// Dollars for these tokens on this model; None when the model has no known price.
pub fn cost(model: &str, fast: bool, t: &Tokens) -> Option<f64> {
    let (i, o, r) = price(model)?;
    let m = 1e-6 * if fast { 2.0 } else { 1.0 };
    // OpenAI and Gemini have no cache-write surcharge: a write is plain input. Kimi's 5-minute write is
    // plain input too and its 1-hour write is double.
    let (w5, w1h) = if model.starts_with("gpt-") || model.starts_with("gemini-") {
        (1.0, 1.0)
    } else if model.starts_with("kimi-") {
        (1.0, 2.0)
    } else {
        (1.25, 2.0)
    };
    Some(m * (t.input as f64 * i + t.w5 as f64 * i * w5 + t.w1h as f64 * i * w1h + t.read as f64 * r + t.output as f64 * o))
}

/// A friendlier model name: "claude-opus-5-5" becomes "Opus 5.5".
pub fn model_label(model: &str) -> String {
    // OpenAI's: "gpt-6.1-sol" becomes "GPT-6.1 Sol"; others like "codex-auto-review" read as words.
    let cap = |w: &str| {
        let mut c = w.chars();
        c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str())
    };
    if let Some(rest) = model.strip_prefix("gpt-") {
        let mut parts = rest.split('-');
        let ver = parts.next().unwrap_or("");
        let tail: Vec<String> = parts.map(cap).collect();
        return if tail.is_empty() { format!("GPT-{ver}") } else { format!("GPT-{ver} {}", tail.join(" ")) };
    }
    // Gemini's: "gemini-3.5-flash-lite" becomes "Gemini 3.5 Flash Lite".
    if model.starts_with("gemini-") || model.starts_with("kimi-") {
        return model.split('-').map(cap).collect::<Vec<_>>().join(" ");
    }
    if !model.starts_with("claude-") {
        return cap(&model.replace('-', " "));
    }
    if let Some(base) = model.strip_suffix(":long") {
        return format!("{} long", model_label(base));
    }
    let m = model.strip_prefix("claude-").unwrap_or(model);
    let mut parts = m.split('-').filter(|p| !(p.len() == 8 && p.chars().all(|c| c.is_ascii_digit())));
    let Some(family) = parts.next() else { return model.to_string() };
    let ver: Vec<&str> = parts.collect();
    let mut name = family.to_string();
    if let Some(f) = name.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    if ver.is_empty() { name } else { format!("{name} {}", ver.join(".")) }
}

// ---- the index ----------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq)]
pub struct Tokens {
    pub input: u64,
    /// Cache writes kept 5 minutes and 1 hour.
    pub w5: u64,
    pub w1h: u64,
    /// Cache reads.
    pub read: u64,
    pub output: u64,
    pub replies: u64,
}

impl Tokens {
    pub fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.w5 += o.w5;
        self.w1h += o.w1h;
        self.read += o.read;
        self.output += o.output;
        self.replies += o.replies;
    }
    pub fn total(&self) -> u64 {
        self.input + self.w5 + self.w1h + self.read + self.output
    }
}

/// One group of replies in one file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    /// Local date as yyyymmdd, and the hour (0-23).
    pub day: u32,
    pub hour: u8,
    pub session: String,
    pub model: String,
    /// The working folder's name.
    pub project: String,
    pub fast: bool,
}

/// A reply seen in the last stretch of a Claude transcript. Streamed copies of one reply can sit a
/// few lines apart, so a later read starts from these and never counts a reply twice.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct TailReply {
    id: String,
    req: String,
    key: Key,
    t: Tokens,
    /// Byte offset just after the reply's newest copy.
    end: u64,
}

/// What a Codex rollout read needs to carry on from where it stopped.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct CodexState {
    model: String,
    project: String,
    copied_until: u64,
    /// Recent response ids with the offset after their newest line.
    recent: Vec<(String, u64)>,
}

impl CodexState {
    /// The state at the start of a rollout.
    fn start() -> CodexState {
        CodexState { model: "codex".into(), project: "(no folder)".into(), ..CodexState::default() }
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct FileEntry {
    size: u64,
    mtime: u64,
    groups: Vec<(Key, Tokens)>,
    /// Transcripts only grow: the byte after the last complete line read (0: no resume).
    #[serde(default)]
    off: u64,
    /// Fingerprints that show the bytes before `off` are still the same: the first `HEAD_LEN` bytes
    /// (or fewer in a short file) and the `SEAM_LEN` bytes just before `off`.
    #[serde(default)]
    head: u64,
    #[serde(default)]
    seam: u64,
    #[serde(default)]
    tail: Vec<TailReply>,
    #[serde(default)]
    codex: Option<CodexState>,
    /// Size and time of the `.jsonl.zst` this entry already covers (Codex): it is not decoded again
    /// until one of them changes.
    #[serde(default)]
    zst: Option<(u64, u64)>,
}

/// The newest replies (Claude) and response ids (Codex) of a read are kept to find their later copies:
/// streamed copies of one reply sit within a few lines of each other.
const TAIL_KEEP: usize = 24;
const IDS_KEEP: usize = 64;
/// A file untouched this long (seconds) keeps no tail.
const QUIET_SECS: u64 = 3600;
const HEAD_LEN: u64 = 4096;
/// Warm-up saves of the whole index (tens of MB) happen at most this often (seconds) ...
const SAVE_EVERY_SECS: u64 = 3600;
/// ... or sooner once this much new transcript data has been read since the last save.
const SAVE_AFTER_BYTES: u64 = 256 << 20;
/// A pass over this many files or bytes is saved before the next piece starts.
const CHUNK_FILES: usize = 600;
const CHUNK_BYTES: u64 = 256 << 20;
static UNSAVED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the saved index file (`age` seconds old; None: missing) should be rewritten now.
fn save_due(age: Option<u64>, unsaved_bytes: u64) -> bool {
    age.map_or(true, |a| a >= SAVE_EVERY_SECS) || unsaved_bytes >= SAVE_AFTER_BYTES
}

/// Split sizes (biggest first) into runs of at most `CHUNK_FILES` files or about `CHUNK_BYTES` bytes
/// (bigger files go `min_files` to a run, so every thread has one). Returns the end index of each run.
fn chunk_ends(sizes: &[u64], min_files: usize) -> Vec<usize> {
    let mut ends = Vec::new();
    let (mut files, mut bytes) = (0usize, 0u64);
    for (i, sz) in sizes.iter().enumerate() {
        if files >= min_files.max(1) && (files >= CHUNK_FILES || bytes + sz > CHUNK_BYTES) {
            ends.push(i);
            files = 0;
            bytes = 0;
        }
        files += 1;
        bytes += sz;
    }
    if files > 0 {
        ends.push(sizes.len());
    }
    ends
}
const SEAM_LEN: u64 = 64;

/// Bytes read from transcripts since start (a measure for tests and the log).
pub static BYTES_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Test and benchmark switch: read every changed file from byte 0, as before card 141.
pub static NO_RESUME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The state a read leaves for the next one.
#[derive(Default)]
struct Resume {
    off: u64,
    head: u64,
    seam: u64,
    tail: Vec<TailReply>,
    codex: Option<CodexState>,
}

fn hash_at(f: &mut std::fs::File, pos: u64, len: u64) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut b = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(pos)).ok()?;
    f.read_exact(&mut b).ok()?;
    Some(fnv(&b))
}

/// Fingerprints for a read that stopped at `off`.
fn fingerprints(f: &mut std::fs::File, off: u64) -> (u64, u64) {
    if off == 0 {
        return (0, 0);
    }
    let head = hash_at(f, 0, off.min(HEAD_LEN)).unwrap_or(0);
    let seam = hash_at(f, off - off.min(SEAM_LEN), off.min(SEAM_LEN)).unwrap_or(0);
    (head, seam)
}

/// Why `prev` cannot be carried on (None: it can). Leaves the file positioned at the stop point
/// when it can.
fn resume_blocker(f: &mut std::fs::File, prev: &FileEntry, size: u64) -> Option<&'static str> {
    use std::io::{Seek, SeekFrom};
    if NO_RESUME.load(std::sync::atomic::Ordering::Relaxed) {
        return Some("resume off");
    }
    if prev.off == 0 || prev.head == 0 || prev.seam == 0 {
        return Some("no stop point");
    }
    if size < prev.off {
        return Some("shrunk");
    }
    if hash_at(f, 0, prev.off.min(HEAD_LEN)) != Some(prev.head) {
        return Some("head changed");
    }
    if hash_at(f, prev.off - prev.off.min(SEAM_LEN), prev.off.min(SEAM_LEN)) != Some(prev.seam) {
        return Some("seam changed");
    }
    if f.seek(SeekFrom::Start(prev.off)).is_err() {
        return Some("seek failed");
    }
    None
}

/// Whether `prev` can be carried on: the file is at least as long as what was read and the start and
/// the stretch before the stop point are unchanged. Leaves the file positioned at the stop point.
/// A file that had a stop point but cannot be resumed is logged with the failed check (a full re-read follows).
fn can_resume(f: &mut std::fs::File, prev: &FileEntry, size: u64) -> bool {
    match resume_blocker(f, prev, size) {
        None => true,
        Some(why) => {
            if prev.off > 0 && why != "resume off" {
                crate::log(&format!("index: full re-read, {why} (was {} bytes read, now {size})", prev.off));
            }
            false
        }
    }
}

/// 4: transcripts are read from where the last read stopped. (An older saved index is still
/// good: its entries have no stop point, so a changed file is read in full once.)
const INDEX_VERSION: u32 = 4;
/// The previous version, whose entries stay valid.
const INDEX_VERSION_COMPAT: u32 = 3;

/// `...\subagents\workflows\<run>\agent-*.jsonl`
fn is_workflow_file(path: &str) -> bool {
    let parts: Vec<&str> = path.split(['\\', '/']).collect();
    parts.windows(2).any(|w| w == ["subagents", "workflows"])
}

/// Where a transcript comes from.
#[derive(Clone, Debug)]
pub enum Source {
    /// Claude Code: the account is found later from the session id.
    Claude,
    /// Codex rollouts of this sign-in ("Codex" or an extra sign-in's name).
    Codex(String),
    /// Antigravity's per-chat databases under one data folder (`conversations\*.db`), as "Antigravity".
    Antigravity(String),
    /// Kimi Code's wire files (`agents/*/wire.jsonl` under each session, helper agents included), as "Kimi Code".
    Kimi(String),
}

/// Sessions written as this prefix plus an account name belong to that account directly.
pub const DIRECT: char = '\u{1}';

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Index {
    version: u32,
    files: HashMap<String, FileEntry>,
    /// What the saved file holds (see `idxlog`); not data.
    #[serde(skip)]
    saved: idxlog::Saved,
}

impl idxlog::Sig for FileEntry {
    fn sig(&self) -> u64 {
        idxlog::mix(&[self.size, self.mtime, self.off, self.head, self.seam, self.groups.len() as u64, self.tail.len() as u64, self.zst.map_or(0, |z| z.0), self.zst.map_or(0, |z| z.1)])
    }
}

impl idxlog::Sig for ChatFile {
    fn sig(&self) -> u64 {
        idxlog::mix(&[self.size, self.mtime, self.offset, self.head, self.ctx_at, self.hours.len() as u64, self.recent.len() as u64])
    }
}

impl Index {
    /// The saved index: the append-only log form, or the old single-object file (kept once as `.bak`;
    /// the next save writes the log form).
    pub fn load(path: &Path) -> Index {
        let mut index = Self::load_saved(path);
        // Workflow helpers' files used to be saved as empty (their replies were all skipped):
        // forget those entries so the next update reads them again.
        index.files.retain(|k, e| !(e.groups.is_empty() && is_workflow_file(k)));
        index
    }

    fn load_saved(path: &Path) -> Index {
        if let Some((version, files, saved)) = idxlog::load::<FileEntry>(path) {
            if version == INDEX_VERSION || version == INDEX_VERSION_COMPAT {
                return Index { version: INDEX_VERSION, files, saved };
            }
            return Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        }
        let old = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
            .filter(|i| i.version == INDEX_VERSION || i.version == INDEX_VERSION_COMPAT);
        match old {
            Some(i) => {
                idxlog::keep_backup(path);
                Index { version: INDEX_VERSION, ..i }
            }
            None => Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() },
        }
    }

    /// Writes only what changed since the last save (a rewrite now and then). Returns the bytes written.
    pub fn save(&self, path: &Path) -> u64 {
        idxlog::save(path, self.version, &self.files, &self.saved)
    }

    /// The tray's warm-up save, throttled: the saved copy is only rewritten once it is `SAVE_EVERY_SECS`
    /// old or `SAVE_AFTER_BYTES` of new transcript data have been read since the last save. A skipped
    /// save costs nothing but a slightly longer resume next time (the saved offsets are still valid).
    /// `read_bytes`: transcript bytes read by this update. Returns whether it saved.
    pub fn save_throttled(&self, path: &Path, read_bytes: u64) -> bool {
        let age = std::fs::metadata(path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
        let unsaved = UNSAVED_BYTES.fetch_add(read_bytes, std::sync::atomic::Ordering::Relaxed) + read_bytes;
        if !save_due(age, unsaved) {
            return false;
        }
        self.save(path);
        UNSAVED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Read the files that are new or changed under `root` (and drop the ones that are
    /// gone). Returns how many files were read. `progress(done, of)` is called as it goes.
    #[allow(dead_code)]
    pub fn update(&mut self, roots: &[(PathBuf, Source)], progress: &(dyn Fn(usize, usize) + Sync)) -> usize {
        self.update_with(roots, progress, false)
    }

    /// `background`: the read threads run at low CPU and disk priority (the tray's warm-up).
    pub fn update_with(&mut self, roots: &[(PathBuf, Source)], progress: &(dyn Fn(usize, usize) + Sync), background: bool) -> usize {
        self.update_with_checkpoint(roots, progress, background, &|_, _| {}, &|| false)
    }

    /// `update_with`, calling `checkpoint` with the index after each piece of a big pass (see `chunk_ends`)
    /// but the last, so a long pass saves its progress and a restart does not repeat all of it. It is told when
    /// everything but the compressed sessions is in. Once `stop`
    /// says so no further file is started; what was read by then is kept.
    pub fn update_with_checkpoint(
        &mut self,
        roots: &[(PathBuf, Source)],
        progress: &(dyn Fn(usize, usize) + Sync),
        background: bool,
        checkpoint: &dyn Fn(&Index, bool),
        stop: &(dyn Fn() -> bool + Sync),
    ) -> usize {
        let mut all: Vec<Todo> = Vec::new();
        for (root, src) in roots {
            let mut found = Vec::new();
            let mut packed = Vec::new();
            if matches!(src, Source::Antigravity(_)) {
                antigravity_files(root, &mut found);
            } else if matches!(src, Source::Kimi(_)) {
                crate::kimi::wire_files(root, &mut found);
            } else if matches!(src, Source::Codex(_)) {
                walk_files(root, &mut found, Some(&mut packed), &mut Vec::new());
            } else {
                walk(root, &mut found);
            }
            all.extend(found.into_iter().map(|(path, size, mtime)| Todo { key: path.to_string_lossy().to_string(), path, size, mtime, src: src.clone(), zst: false }));
            // A compressed rollout goes by its plain name, so it is the same entry before and after. While
            // both are there the plain one counts.
            let plain: std::collections::HashSet<String> = if packed.is_empty() { Default::default() } else { all.iter().map(|t| t.key.clone()).collect() };
            for (path, size, mtime) in packed {
                let key = path.to_string_lossy().trim_end_matches(ZST).to_string();
                if !plain.contains(&key) {
                    all.push(Todo { key, path, size, mtime, src: src.clone(), zst: true });
                }
            }
        }
        let seen: std::collections::HashSet<String> = all.iter().map(|t| t.key.clone()).collect();
        // Gone files go, but only under a folder that could be read this time: a folder
        // that is missing for a moment (or a source switched off) keeps what it had. So does a
        // rollout that was compressed while the folder was being listed.
        let readable: Vec<String> = roots.iter().filter(|(r, _)| r.is_dir()).map(|(r, _)| r.to_string_lossy().to_string()).collect();
        self.files.retain(|k, _| seen.contains(k) || !readable.iter().any(|r| k.starts_with(r.as_str())) || Path::new(&format!("{k}{ZST}")).is_file());
        let files = &mut self.files;
        let mut todo: Vec<Todo> = all
            .into_iter()
            .filter(|t| match files.get_mut(&t.key) {
                None => true,
                Some(e) if t.zst => {
                    let mark = Some((t.size, t.mtime));
                    if e.zst != mark && read_to_end_before(e, t) {
                        e.zst = mark;
                    }
                    e.zst != mark
                }
                Some(e) => e.size != t.size || e.mtime != t.mtime,
            })
            .collect();
        // Entries read while their chat was busy kept their saved tail for good once it went quiet.
        let now = crate::time::now();
        for v in self.files.values_mut().filter(|v| now.saturating_sub(v.mtime) > QUIET_SECS) {
            v.tail.clear();
            if let Some(c) = v.codex.as_mut() {
                c.recent.clear();
            }
        }
        // Biggest first, so one huge file does not leave a single thread working at the end. Compressed
        // ones last, newest first: today's numbers do not wait for the first pass over thousands of old
        // rollouts, and this month's come before last month's.
        todo.sort_by(|a, b| a.zst.cmp(&b.zst).then_with(|| if a.zst { b.mtime.cmp(&a.mtime) } else { b.size.cmp(&a.size) }));
        let n = todo.len();
        if n == 0 {
            return 0;
        }
        let done = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(2, |c| c.get()).clamp(1, 6);
        // Chunk by what will be read (the growth of a file already indexed), not by file size: a warm-up of 60 big
        // chats that grew a little each was cut into a dozen pieces, each one rewriting the 28 MB index.
        let sizes: Vec<u64> = todo.iter().map(|t| self.files.get(&t.key).filter(|e| !t.zst && e.off > 0 && e.off <= t.size).map_or(t.size, |e| t.size - e.off)).collect();
        // The compressed ones start a piece of their own, so everything else is handed over before them.
        let first_zst = todo.iter().position(|t| t.zst).unwrap_or(n);
        let mut ends = chunk_ends(&sizes[..first_zst], threads);
        ends.extend(chunk_ends(&sizes[first_zst..], ZST_THREADS).into_iter().map(|e| e + first_zst));
        let mut from = 0;
        for (ci, &to) in ends.iter().enumerate() {
            let chunk = &todo[from..to];
            from = to;
            let threads = if chunk.first().is_some_and(|t| t.zst) { threads.min(ZST_THREADS) } else { threads };
            let next = std::sync::atomic::AtomicUsize::new(0);
            let files = &self.files;
            let results: Vec<Vec<(String, FileEntry)>> = std::thread::scope(|s| {
                let handles: Vec<_> = (0..threads)
                    .map(|_| {
                        s.spawn(|| {
                            let _bg = background.then(low_priority);
                            if !background {
                                below_normal();
                            }
                            let mut out = Vec::new();
                            while !stop() {
                                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let Some(t) = chunk.get(i) else { break };
                                let (p, size) = (&t.path, t.size);
                                let prev = files.get(&t.key);
                                let entry = |(groups, r): (Vec<(Key, Tokens)>, Resume)| FileEntry { size, mtime: t.mtime, groups, off: r.off, head: r.head, seam: r.seam, tail: r.tail, codex: r.codex, zst: None };
                                let read = match &t.src {
                                    Source::Claude => Some(entry(read_file_from(p, prev, size))),
                                    Source::Codex(account) if t.zst => read_codex_zst(t, account, prev),
                                    // Nothing read (in use, or compressed since it was listed): what was known stays
                                    // and the next pass looks again.
                                    Source::Codex(account) => Some(entry(read_codex_from(p, account, prev, size))).filter(|e| e.off > 0),
                                    Source::Antigravity(account) => Some(entry((read_antigravity(p, account), Resume::default()))),
                                    Source::Kimi(account) => Some(entry(read_kimi_from(p, account, prev, size))),
                                };
                                out.extend(read.map(|e| (t.key.clone(), e)));
                                let d = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                                if t.zst || d % 25 == 0 || d == n {
                                    progress(d, n);
                                }
                            }
                            out
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
            });
            // A file nobody has written to for an hour has no reply still streaming: its saved tail would
            // only make the index bigger (every file's newest replies), so it is dropped.
            let now = crate::time::now();
            for (k, mut v) in results.into_iter().flatten() {
                if now.saturating_sub(v.mtime) > QUIET_SECS {
                    v.tail.clear();
                    if let Some(c) = v.codex.as_mut() {
                        c.recent.clear();
                    }
                }
                self.files.insert(k, v);
            }
            if stop() {
                break;
            }
            if ci + 1 < ends.len() {
                checkpoint(self, to == first_zst);
            }
        }
        done.into_inner()
    }

    pub fn files_len(&self) -> usize {
        self.files.len()
    }

    pub fn groups(&self) -> impl Iterator<Item = &(Key, Tokens)> {
        self.files.values().flat_map(|f| f.groups.iter())
    }
}

/// Codex adds this to a rollout's name when it compresses it.
const ZST: &str = ".zst";
/// The first pass over old compressed rollouts can be close to a hundred GB: two threads leave the PC usable.
const ZST_THREADS: usize = 2;

/// One listed file. `key` is its name in the index: the path, without `.zst` for a compressed one.
struct Todo {
    key: String,
    path: PathBuf,
    size: u64,
    mtime: u64,
    src: Source,
    zst: bool,
}

/// Whether `e` was read to the end before its file was compressed to `t`: the .zst header gives the plain
/// size. (Codex writes it; without one the file is decoded once, as an equal time in seconds proves nothing.)
fn read_to_end_before(e: &FileEntry, t: &Todo) -> bool {
    e.off > 0 && zst_plain_size(&t.path) == Some(e.off)
}

/// The decompressed size a .zst file's header states, if it does.
fn zst_plain_size(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut b = Vec::new();
    std::fs::File::open(path).ok()?.take(18).read_to_end(&mut b).ok()?;
    if b.get(..4)? != [0x28, 0xb5, 0x2f, 0xfd] {
        return None;
    }
    let d = *b.get(4)?;
    let single = d & 0x20 != 0;
    let len = match d >> 6 {
        0 if !single => return None,
        0 => 1,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    // The window byte (absent in a single segment) and the dictionary id come first.
    let at = 5 + usize::from(!single) + [0, 1, 2, 4][(d & 3) as usize];
    let n = b.get(at..at + len)?.iter().rev().fold(0u64, |n, x| n << 8 | *x as u64);
    Some(if len == 2 { n + 256 } else { n })
}

/// A file that remembers a failed read, to tell it from damaged data.
struct Disk {
    f: std::fs::File,
    failed: bool,
}

impl std::io::Read for Disk {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let r = self.f.read(b);
        self.failed |= r.as_ref().is_err_and(|e| e.kind() != std::io::ErrorKind::Interrupted);
        r
    }
}

/// The plain bytes of a .zst file as a stream (all its frames), a block at a time: memory stays at the
/// frame's window (2 MB in Codex's files) whatever the file's size.
struct Unzst {
    src: BufReader<Disk>,
    dec: ruzstd::decoding::FrameDecoder,
    in_frame: bool,
    frames: usize,
    /// Plain bytes given out so far.
    out: u64,
    /// The data ended early or is not valid.
    damaged: bool,
}

impl Unzst {
    fn new(f: std::fs::File) -> Unzst {
        Unzst { src: BufReader::with_capacity(1 << 18, Disk { f, failed: false }), dec: ruzstd::decoding::FrameDecoder::new(), in_frame: false, frames: 0, out: 0, damaged: false }
    }

    fn next(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        use std::io::{Error, ErrorKind, Read};
        loop {
            if self.in_frame {
                if self.dec.can_collect() > 0 {
                    return self.dec.read(b);
                }
                if self.dec.is_finished() {
                    self.in_frame = false;
                    continue;
                }
                self.dec.decode_blocks(&mut self.src, ruzstd::decoding::BlockDecodingStrategy::UptoBlocks(1)).map_err(Error::other)?;
                continue;
            }
            if self.src.fill_buf()?.is_empty() {
                // An empty file is one that is about to be written.
                return if self.frames > 0 { Ok(0) } else { Err(ErrorKind::UnexpectedEof.into()) };
            }
            match self.dec.reset(&mut self.src) {
                Ok(()) => {
                    self.in_frame = true;
                    self.frames += 1;
                }
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                    if std::io::copy(&mut self.src.by_ref().take(length as u64), &mut std::io::sink())? < length as u64 {
                        return Err(ErrorKind::UnexpectedEof.into());
                    }
                }
                Err(e) => return Err(Error::other(e)),
            }
        }
    }
}

impl std::io::Read for Unzst {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if self.damaged || b.is_empty() {
            return Ok(0);
        }
        let r = self.next(b);
        match &r {
            Ok(n) => self.out += *n as u64,
            Err(_) => self.damaged = true,
        }
        r
    }
}

/// Every transcript under `dir`: (path, size, modified seconds).
fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, u64)>) {
    walk_checked(dir, out, &mut Vec::new());
}

/// `walk`, also listing the folders that could not be read.
fn walk_checked(dir: &Path, out: &mut Vec<(PathBuf, u64, u64)>, failed: &mut Vec<PathBuf>) {
    walk_files(dir, out, None, failed);
}

/// `walk_checked`, also listing the compressed rollouts (`.jsonl.zst`) in `packed` when it is given.
fn walk_files(dir: &Path, out: &mut Vec<(PathBuf, u64, u64)>, mut packed: Option<&mut Vec<(PathBuf, u64, u64)>>, failed: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        failed.push(dir.to_path_buf());
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            walk_files(&p, out, packed.as_deref_mut(), failed);
            continue;
        }
        let list = if p.extension().is_some_and(|x| x == "jsonl") {
            &mut *out
        } else if let Some(z) = packed.as_deref_mut().filter(|_| p.to_string_lossy().ends_with(".jsonl.zst")) {
            z
        } else {
            continue;
        };
        if let Ok(m) = e.metadata() {
            let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            list.push((p, m.len(), mtime));
        }
    }
}

/// `walk` with the project folders split over a few threads (thousands of files to list).
struct Walked {
    found: Vec<(PathBuf, u64, u64)>,
    /// Folders whose listing failed (what is under them is unknown, not gone).
    failed: Vec<PathBuf>,
    /// The root itself could not be listed: nothing is known.
    root_failed: bool,
}

fn walk_parallel(root: &Path) -> Walked {
    let mut found = Vec::new();
    let mut dirs = Vec::new();
    let mut root_failed = false;
    let listing = std::fs::read_dir(root);
    if listing.is_err() {
        root_failed = true;
    }
    if let Ok(rd) = listing {
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                if let Ok(m) = e.metadata() {
                    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                    found.push((p, m.len(), mtime));
                }
            }
        }
    }
    let threads = 4;
    type Part = (Vec<(PathBuf, u64, u64)>, Vec<PathBuf>);
    let parts: Vec<Part> = std::thread::scope(|s| {
        let dirs = &dirs;
        let hs: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    let _bg = low_priority();
                    let mut out = Vec::new();
                    let mut failed = Vec::new();
                    for d in dirs.iter().skip(t).step_by(threads) {
                        walk_checked(d, &mut out, &mut failed);
                    }
                    (out, failed)
                })
            })
            .collect();
        // A thread that died leaves its folders unknown: treat the whole listing as failed.
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| (Vec::new(), vec![root.to_path_buf()]))).collect()
    });
    let mut failed = Vec::new();
    for (f, bad) in parts {
        found.extend(f);
        failed.extend(bad);
    }
    Walked { found, failed, root_failed }
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    message: Option<Msg>,
}

#[derive(Deserialize)]
struct Msg {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_creation: Option<CacheWrites>,
    speed: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CacheWrites {
    ephemeral_5m_input_tokens: u64,
    ephemeral_1h_input_tokens: u64,
}

/// A line longer than this is skipped, not held in memory (no usage record comes near it).
const MAX_LINE: usize = 32 << 20;
/// How much of a line's start `each_line_if` shows before the rest is gathered.
const LINE_HEAD: usize = 160;

/// Calls `f(line, offset after the line)` for every complete line from the reader's position
/// (at byte `start` of the file) and returns the offset after the last one. A last line with no
/// newline yet is still being written: it is left for the next read.
fn each_line(r: &mut impl BufRead, start: u64, f: impl FnMut(&[u8], u64)) -> u64 {
    each_line_if(r, start, |_| true, f)
}

/// `each_line` for the lines whose first `LINE_HEAD` bytes `want` accepts; the others are passed over
/// without being copied.
fn each_line_if(r: &mut impl BufRead, start: u64, want: impl Fn(&[u8]) -> bool, mut f: impl FnMut(&[u8], u64)) -> u64 {
    let mut buf = Vec::new();
    let mut pos = start;
    'lines: loop {
        buf.clear();
        buf.shrink_to(1 << 20);
        let mut n = 0u64;
        // Whether this line is wanted, once enough of it was seen.
        let mut keep = None;
        loop {
            let b = match r.fill_buf() {
                Ok(b) if !b.is_empty() => b,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                _ => break 'lines,
            };
            let nl = memchr::memchr(b'\n', b);
            let part = &b[..nl.map_or(b.len(), |i| i + 1)];
            let took = part.len();
            n += took as u64;
            if nl.is_some() && n == took as u64 {
                // The usual case: the whole line is in the reader's buffer.
                if want(&part[..took.min(LINE_HEAD)]) {
                    f(part, pos + n);
                }
                r.consume(took);
                break;
            }
            if keep != Some(false) {
                buf.extend_from_slice(part);
                if keep.is_none() && (nl.is_some() || buf.len() >= LINE_HEAD) {
                    keep = Some(want(&buf[..buf.len().min(LINE_HEAD)]));
                }
                if keep == Some(false) || buf.len() > MAX_LINE {
                    keep = Some(false);
                    buf.clear();
                }
            }
            r.consume(took);
            if nl.is_some() {
                if keep == Some(true) {
                    f(&buf, pos + n);
                }
                break;
            }
        }
        pos += n;
    }
    pos
}

/// One transcript's replies, each counted once, grouped.
#[cfg(test)]
fn read_file(path: &Path) -> Vec<(Key, Tokens)> {
    read_file_from(path, None, 0).0
}

/// As `read_file`, carrying on from `prev` when the file only grew (`size`: its size now). The
/// replies kept from the end of the last read are taken out of the saved groups and counted again
/// together with the new lines, so a reply that streams across two reads still counts once.
fn read_file_from(path: &Path, prev: Option<&FileEntry>, size: u64) -> (Vec<(Key, Tokens)>, Resume) {
    let Ok(mut f) = std::fs::File::open(path) else { return (Vec::new(), Resume::default()) };
    let mut groups: BTreeMap<Key, Tokens> = BTreeMap::new();
    // (message id, request id) -> (key, tokens, end offset); the copy with the most output wins.
    let mut replies: HashMap<(String, String), (Key, Tokens, u64)> = HashMap::new();
    let mut start = 0;
    match prev.filter(|p| can_resume(&mut f, p, size)) {
        Some(p) => {
            start = p.off;
            groups = p.groups.iter().cloned().collect();
            for t in &p.tail {
                if let Some(g) = groups.get_mut(&t.key) {
                    g.input = g.input.saturating_sub(t.t.input);
                    g.w5 = g.w5.saturating_sub(t.t.w5);
                    g.w1h = g.w1h.saturating_sub(t.t.w1h);
                    g.read = g.read.saturating_sub(t.t.read);
                    g.output = g.output.saturating_sub(t.t.output);
                    g.replies = g.replies.saturating_sub(t.t.replies);
                    if g.replies == 0 {
                        groups.remove(&t.key);
                    }
                }
                replies.insert((t.id.clone(), t.req.clone()), (t.key.clone(), t.t, t.end));
            }
        }
        None => {
            use std::io::Seek;
            let _ = f.rewind();
        }
    }
    let mut r = BufReader::with_capacity(1 << 20, f);
    // A resumed or forked chat starts with a copy of its parent's lines, still under the
    // parent's session id; the parent's own file counts those. (A chat's file is named
    // after its session; helpers' files anywhere under "subagents", workflows included, are not.)
    let own = !path.components().any(|c| c.as_os_str() == "subagents");
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let has = |b: &[u8], k: &[u8]| b.windows(k.len()).any(|w| w == k);
    let end = each_line(&mut r, start, |buf, line_end| {
        if !has(buf, b"\"usage\"") || !has(buf, b"\"assistant\"") {
            return;
        }
        let Some((id, k, t)) = reply(buf) else { return };
        if own && !k.session.is_empty() && k.session != stem {
            return;
        }
        let e = replies.entry(id).or_insert_with(|| (k.clone(), t, line_end));
        e.2 = line_end;
        if t.output >= e.1.output {
            e.0 = k;
            e.1 = t;
        }
    });
    BYTES_READ.fetch_add(end.saturating_sub(start), std::sync::atomic::Ordering::Relaxed);
    let mut tail = Vec::new();
    for ((id, req), (k, t, at)) in replies {
        groups.entry(k.clone()).or_default().add(&t);
        tail.push(TailReply { id, req, key: k, t, end: at });
    }
    tail.sort_by(|a, b| a.end.cmp(&b.end).then_with(|| a.id.cmp(&b.id)).then_with(|| a.req.cmp(&b.req)));
    // Replies without ids all share one slot, so that slot always stays; of the rest the newest few.
    let newest = tail.len().saturating_sub(TAIL_KEEP);
    let mut seen_n = 0;
    tail.retain(|r| {
        seen_n += 1;
        seen_n > newest || (r.id.is_empty() && r.req.is_empty())
    });
    let mut f = r.into_inner();
    let (head, seam) = fingerprints(&mut f, end);
    (groups.into_iter().collect(), Resume { off: end, head, seam, tail, codex: None })
}

/// One assistant reply line: its identity, group and tokens.
fn reply(line: &[u8]) -> Option<((String, String), Key, Tokens)> {
    let l: Line = serde_json::from_slice(line).ok()?;
    if l.kind.as_deref() != Some("assistant") {
        return None;
    }
    let m = l.message?;
    let u = m.usage?;
    let model = m.model.unwrap_or_default();
    if model.is_empty() || model == "<synthetic>" {
        return None;
    }
    let (day, hour) = local_day(l.timestamp.as_deref()?)?;
    let (w5, w1h) = match &u.cache_creation {
        Some(c) if c.ephemeral_5m_input_tokens + c.ephemeral_1h_input_tokens > 0 => (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens),
        _ => (u.cache_creation_input_tokens, 0),
    };
    let project = l
        .cwd
        .as_deref()
        .and_then(|c| Path::new(c.trim_end_matches(['\\', '/'])).file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "(no folder)".into());
    let t = Tokens { input: u.input_tokens, w5, w1h, read: u.cache_read_input_tokens, output: u.output_tokens, replies: 1 };
    let long = model.starts_with("claude-haiku-5-5") && t.input + t.w5 + t.w1h + t.read > HAIKU_LONG;
    let model = if long { format!("{model}:long") } else { model };
    let key = Key { day, hour, session: l.session_id.unwrap_or_default(), model, project, fast: u.speed.as_deref() == Some("fast") };
    Some(((m.id.unwrap_or_default(), l.request_id.unwrap_or_default()), key, t))
}

/// "2026-10-15T16:12:07.369Z" as the local date (yyyymmdd) and hour.
fn local_day(ts: &str) -> Option<(u32, u8)> {
    local_day_secs(utc_secs(ts)?)
}

/// Unix seconds as the local date (yyyymmdd) and hour.
fn local_day_secs(secs: u64) -> Option<(u32, u8)> {
    let st = crate::time::local(secs);
    Some((st.wYear as u32 * 10000 + st.wMonth as u32 * 100 + st.wDay as u32, st.wHour as u8))
}

#[derive(Deserialize)]
struct CodexLine {
    timestamp: Option<String>,
    ordinal: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<serde_json::Value>,
}

/// One Codex rollout: each response's tokens once (by response id), with the model and
/// folder of its turn. A forked chat starts with a copy of its parent's history (the
/// records before `forked_from_ordinal_exclusive`): those count in the parent only.
/// OpenAI's input count includes the cached part, so cached input is moved to `read`.
#[cfg(test)]
fn read_codex(path: &Path, account: &str) -> Vec<(Key, Tokens)> {
    read_codex_from(path, account, None, 0).0
}

/// As `read_codex`, carrying on from `prev` when the file only grew: the saved groups, the turn's
/// model and folder, the fork point and the recent response ids pick up where the last read stopped.
fn read_codex_from(path: &Path, account: &str, prev: Option<&FileEntry>, size: u64) -> (Vec<(Key, Tokens)>, Resume) {
    let Ok(mut f) = std::fs::File::open(path) else { return (Vec::new(), Resume::default()) };
    let resumed = prev.filter(|p| p.codex.is_some() && can_resume(&mut f, p, size));
    let (start, mut groups, state) = match resumed {
        Some(p) => (p.off, p.groups.iter().cloned().collect::<BTreeMap<Key, Tokens>>(), p.codex.clone().unwrap_or_default()),
        None => {
            use std::io::Seek;
            let _ = f.rewind();
            (0, BTreeMap::new(), CodexState::start())
        }
    };
    let mut r = BufReader::with_capacity(1 << 20, f);
    let (end, state) = codex_lines(&mut r, start, account, &mut groups, state);
    BYTES_READ.fetch_add(end.saturating_sub(start), std::sync::atomic::Ordering::Relaxed);
    let mut f = r.into_inner();
    let (head, seam) = fingerprints(&mut f, end);
    (groups.into_iter().collect(), Resume { off: end, head, seam, tail: Vec::new(), codex: Some(state) })
}

/// A compressed rollout, counted from its start (a stop point in the plain file saves nothing here: the
/// stream has to be decoded up to it anyway), so the result replaces what was known. None: leave the index
/// as it is and try again next time (the file could not be read, or is damaged and new enough to be still
/// being written). An older damaged one keeps the better of what was known and what could be read, and is
/// tried again when its size or time changes.
fn read_codex_zst(t: &Todo, account: &str, prev: Option<&FileEntry>) -> Option<FileEntry> {
    let f = std::fs::File::open(&t.path).ok()?;
    let mut r = BufReader::with_capacity(1 << 18, Unzst::new(f));
    let mut groups = BTreeMap::new();
    let (end, _) = codex_lines(&mut r, 0, account, &mut groups, CodexState::start());
    BYTES_READ.fetch_add(t.size, std::sync::atomic::Ordering::Relaxed);
    let z = r.into_inner();
    if z.src.get_ref().failed {
        return None;
    }
    let zst = Some((t.size, t.mtime));
    let entry = FileEntry { size: z.out, mtime: t.mtime, groups: groups.into_iter().collect(), zst, ..FileEntry::default() };
    if !z.damaged {
        return Some(entry);
    }
    if crate::time::now().saturating_sub(t.mtime) <= QUIET_SECS {
        return None;
    }
    crate::log(&format!("index: a compressed Codex session is damaged after {} bytes; counted up to there", z.out));
    Some(match prev {
        Some(p) if p.off.max(p.size) > end => FileEntry { zst, ..p.clone() },
        // No size: should the plain file come back, it is read.
        _ => FileEntry { size: 0, ..entry },
    })
}

/// The kind of a rollout line that matters here, from its first bytes.
fn codex_kind(head: &[u8]) -> Option<u8> {
    let has = |k: &[u8]| head.windows(k.len()).any(|w| w == k);
    if has(b"\"token_usage_record\"") {
        Some(2)
    } else if has(b"\"turn_context\"") {
        Some(1)
    } else if has(b"\"session_meta\"") {
        Some(0)
    } else {
        None
    }
}

/// Adds the usage in a rollout's lines (from byte `start` on) to `groups`. Returns the offset after the last
/// complete line and the state to carry on with.
fn codex_lines(r: &mut impl BufRead, start: u64, account: &str, groups: &mut BTreeMap<Key, Tokens>, state: CodexState) -> (u64, CodexState) {
    let CodexState { mut model, mut project, mut copied_until, recent } = state;
    let mut seen: HashMap<String, u64> = recent.into_iter().collect();
    let session = format!("{DIRECT}{account}");
    // Only the short records matter; skip the big ones before parsing.
    let end = each_line_if(r, start, |head| codex_kind(head).is_some(), |buf, line_end| {
        let Some(kind) = codex_kind(&buf[..buf.len().min(LINE_HEAD)]) else { return };
        let Ok(l) = serde_json::from_slice::<CodexLine>(buf) else { return };
        let Some(p) = l.payload else { return };
        match kind {
            0 if l.kind.as_deref() == Some("session_meta") => {
                copied_until = p.get("forked_from_ordinal_exclusive").and_then(|v| v.as_u64()).unwrap_or(0);
            }
            1 if l.kind.as_deref() == Some("turn_context") => {
                if let Some(m) = p.get("model").and_then(|v| v.as_str()) {
                    model = m.to_string();
                }
                if let Some(c) = p.get("cwd").and_then(|v| v.as_str()) {
                    project = Path::new(c.trim_end_matches(['\\', '/'])).file_name().map_or_else(|| c.to_string(), |n| n.to_string_lossy().to_string());
                }
            }
            2 if l.kind.as_deref() == Some("token_usage_record") => {
                if l.ordinal.is_some_and(|o| o < copied_until) {
                    return;
                }
                let id = p.get("response_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                if !id.is_empty() && seen.insert(id, line_end).is_some() {
                    return;
                }
                let Some(u) = p.get("usage") else { return };
                let n = |k: &str| u.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                let Some((day, hour)) = l.timestamp.as_deref().and_then(local_day) else { return };
                let cached = n("cached_input_tokens");
                let t = Tokens { input: n("input_tokens").saturating_sub(cached), w5: n("cache_write_input_tokens"), w1h: 0, read: cached, output: n("output_tokens"), replies: 1 };
                let key = Key { day, hour, session: session.clone(), model: model.clone(), project: project.clone(), fast: false };
                groups.entry(key).or_default().add(&t);
            }
            _ => {}
        }
    });
    // A repeat of a response id re-arms nothing: only ids first seen (or seen again) near the end stay.
    let mut recent: Vec<(String, u64)> = seen.into_iter().collect();
    recent.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    recent.drain(..recent.len().saturating_sub(IDS_KEEP));
    (end, CodexState { model, project, copied_until, recent })
}

/// Antigravity's conversation databases under `root` (its data folder): (path, size, modified seconds).
/// The write-ahead log counts toward both, since new calls land there before the database file moves.
fn antigravity_files(root: &Path, out: &mut Vec<(PathBuf, u64, u64)>) {
    let secs = |m: &std::fs::Metadata| m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    for e in std::fs::read_dir(root.join("conversations")).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "db") {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let (mut size, mut mtime) = (m.len(), secs(&m));
        let mut wal = p.as_os_str().to_os_string();
        wal.push("-wal");
        if let Ok(w) = std::fs::metadata(&wal) {
            size += w.len();
            mtime = mtime.max(secs(&w));
        }
        out.push((p, size, mtime));
    }
}

/// One Antigravity conversation: each model call's tokens, grouped by hour, model and folder. Uses
/// the proven field map in `antigravity.rs`: `input` is the uncached prompt, `cache_read` the cached
/// prompt, `output` includes thinking. The folder comes from the data folder's chat summaries.
fn read_antigravity(path: &Path, account: &str) -> Vec<(Key, Tokens)> {
    let calls = crate::antigravity::read_calls(path);
    if calls.is_empty() {
        return Vec::new();
    }
    let id = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let project = path
        .parent()
        .and_then(|c| c.parent())
        .map(|root| crate::antigravity::chats_in(&root.join("conversation_summaries.db")))
        .and_then(|chats| chats.into_iter().find(|c| c.id == id))
        .and_then(|c| c.project())
        .unwrap_or_else(|| "(no folder)".to_string());
    let fallback = std::fs::metadata(path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let session = format!("{DIRECT}{account}");
    let mut groups: BTreeMap<Key, Tokens> = BTreeMap::new();
    for (c, at) in calls {
        let Some((day, hour)) = local_day_secs(at.unwrap_or(fallback)) else { continue };
        let t = Tokens { input: c.input, w5: c.cache_write, w1h: 0, read: c.cache_read, output: c.output, replies: 1 };
        let key = Key { day, hour, session: session.clone(), model: c.model.clone(), project: project.clone(), fast: false };
        groups.entry(key).or_default().add(&t);
    }
    groups.into_iter().collect()
}

/// One Kimi Code wire file (the chat's own or a helper agent's): each `usage.record` once, grouped by
/// hour and model, in the chat's workspace folder. `input` is the uncached input (proven in `kimi.rs`),
/// so cache reads and writes are added on top; `output` includes thinking.
#[cfg(test)]
fn read_kimi(path: &Path, account: &str) -> Vec<(Key, Tokens)> {
    read_kimi_from(path, account, None, 0).0
}

/// As `read_kimi`, carrying on from `prev` when the file only grew.
fn read_kimi_from(path: &Path, account: &str, prev: Option<&FileEntry>, size: u64) -> (Vec<(Key, Tokens)>, Resume) {
    let Ok(mut f) = std::fs::File::open(path) else { return (Vec::new(), Resume::default()) };
    let (start, mut groups) = match prev.filter(|p| can_resume(&mut f, p, size)) {
        Some(p) => (p.off, p.groups.iter().cloned().collect::<BTreeMap<Key, Tokens>>()),
        None => (0, BTreeMap::new()),
    };
    if start == 0 {
        use std::io::Seek;
        let _ = f.rewind();
    }
    let mut r = BufReader::with_capacity(1 << 20, f);
    let project = crate::kimi::project_of_wire(path);
    let fallback = std::fs::metadata(path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let session = format!("{DIRECT}{account}");
    let end = each_line(&mut r, start, |line, _| {
        let Some(c) = crate::kimi::parse_usage(line) else { return };
        let Some((day, hour)) = local_day_secs(if c.at_ms > 0 { c.at_ms / 1000 } else { fallback }) else { return };
        let t = Tokens { input: c.input, w5: c.cache_write, w1h: 0, read: c.cache_read, output: c.output, replies: 1 };
        let key = Key { day, hour, session: session.clone(), model: c.model.clone(), project: project.clone(), fast: false };
        groups.entry(key).or_default().add(&t);
    });
    BYTES_READ.fetch_add(end.saturating_sub(start), std::sync::atomic::Ordering::Relaxed);
    let mut f = r.into_inner();
    let (head, seam) = fingerprints(&mut f, end);
    (groups.into_iter().collect(), Resume { off: end, head, seam, ..Resume::default() })
}

pub fn utc_secs(ts: &str) -> Option<u64> {
    let n = |a: usize, b: usize| ts.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, s) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?, n(17, 19)?);
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + s).ok()
}

// ---- top chats this week ----------------------------------------------------------
//
// A second, byte-offset index just for "which chats burned the most in the last 7 days
// and which are past 300k". Per transcript file it keeps the size, time, how far it has
// been read, hourly token totals by model family and the last turn's context size, so a
// refresh reads only the bytes appended since. Lines older than the window are skipped
// before parsing, and files untouched for longer than the window are never read.

/// Model families shown in a chat's mix.
pub const FAMILIES: [&str; 5] = ["Opus", "Sonnet", "Haiku", "Fable", "Other"];

/// Context size past which a chat should be handed off.
pub const HANDOFF_AT: u64 = 300_000;

/// Days the "top chats" window covers.
pub const WINDOW_DAYS: u64 = 7;

/// 0 Opus, 1 Sonnet, 2 Haiku, 3 Fable (and Mythos), 4 anything else.
pub fn family(model: &str) -> usize {
    let m = model.to_ascii_lowercase();
    if m.contains("opus") {
        0
    } else if m.contains("sonnet") {
        1
    } else if m.contains("haiku") {
        2
    } else if m.contains("fable") || m.contains("mythos") {
        3
    } else {
        4
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct Recent {
    id: String,
    hour: u32,
    fam: u8,
    total: u64,
    output: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct ChatFile {
    size: u64,
    mtime: u64,
    /// Bytes read so far (always the end of a complete line).
    offset: u64,
    /// Hash of the file's first bytes; 0 when not known yet. A mismatch means the file was replaced.
    head: u64,
    /// The chat this file belongs to (a helper's file belongs to its parent's chat).
    session: String,
    /// A chat's own file, not a helper's.
    main: bool,
    /// UTC hour (seconds / 3600) -> tokens by family.
    hours: BTreeMap<u32, [u64; 5]>,
    /// The latest copies of recent replies, so a streamed reply counts once.
    recent: Vec<Recent>,
    /// Context of the last turn (input + cache read + cache write) and when it was.
    ctx: u64,
    ctx_at: u64,
}

const CHAT_VERSION: u32 = 1;
const RECENT_KEEP: usize = 32;

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ChatIndex {
    version: u32,
    files: HashMap<String, ChatFile>,
    /// Entries were added, changed or dropped since the last `take_dirty`.
    #[serde(skip)]
    dirty: bool,
    /// What the saved file holds (see `idxlog`); not data.
    #[serde(skip)]
    saved: idxlog::Saved,
}

/// Which entries survive a listing: seen ones, ones outside the root, and ones under a
/// folder that could not be listed. Nothing is dropped when the root itself failed.
fn keep_entry(key: &str, seen: &std::collections::HashSet<String>, root: &Path, failed: &[PathBuf], root_failed: bool) -> bool {
    if root_failed || seen.contains(key) {
        return true;
    }
    let k = Path::new(key);
    !k.starts_with(root) || failed.iter().any(|d| k.starts_with(d))
}

/// One chat's week.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TopChat {
    pub session: String,
    /// Tokens in the window (input, output, cache read and cache write).
    pub tokens: u64,
    /// The same by family (see `FAMILIES`).
    pub mix: [u64; 5],
    /// Current context size: the last turn's input plus cache.
    pub context: u64,
    /// When that last turn ran (unix seconds).
    pub last: u64,
}

impl TopChat {
    pub fn past_handoff(&self) -> bool {
        self.context > HANDOFF_AT
    }
}

fn fnv(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in b {
        h = (h ^ *x as u64).wrapping_mul(0x100_0000_01b3);
    }
    h | 1
}

fn head_hash(path: &Path) -> u64 {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return 0 };
    let mut b = [0u8; 256];
    let mut n = 0;
    while n < b.len() {
        match f.read(&mut b[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    // A file shorter than the sample is still growing: its start is not yet a fingerprint.
    if n < b.len() { 0 } else { fnv(&b) }
}

/// Drops back to normal when it goes out of scope.
pub struct Background(bool);

impl Drop for Background {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.0 {
            unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END};
                SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
    }
}

/// Background mode for this thread (lower CPU and disk I/O priority) until the guard drops;
/// below-normal CPU priority if that mode is refused.
pub fn low_priority() -> Background {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_BELOW_NORMAL};
        if SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 {
            return Background(true);
        }
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    Background(false)
}

/// Below-normal CPU priority for this thread, for good. (Background mode also slows its disk reads: far too
/// slow for a pass someone is waiting for.)
fn below_normal() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// The chat a transcript belongs to, and whether it is the chat's own file.
fn chat_of(path: &Path) -> (String, bool) {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let parent = path.parent();
    if parent.and_then(|d| d.file_name()).is_some_and(|n| n == "subagents") {
        let s = parent.and_then(|d| d.parent()).and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or(stem);
        (s, false)
    } else {
        (stem, true)
    }
}

impl ChatFile {
    /// Read from `self.offset` to the last complete line, keeping lines newer than `cutoff` (seconds).
    fn read_more(&mut self, path: &Path, cutoff: u64) {
        use std::io::{Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(path) else { return };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut r = BufReader::with_capacity(1 << 20, f);
        let mut buf = Vec::new();
        let has = |b: &[u8], k: &[u8]| b.windows(k.len()).any(|w| w == k);
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if buf.last() != Some(&b'\n') {
                break; // a line still being written: read it next time
            }
            self.offset += buf.len() as u64;
            if !has(&buf, b"\"usage\"") || !has(&buf, b"\"assistant\"") {
                continue;
            }
            // Skip old lines without parsing them.
            const TS: &[u8] = b"\"timestamp\":\"";
            if let Some(i) = buf.windows(TS.len()).position(|w| w == TS) {
                let s = i + TS.len();
                if let Some(secs) = buf.get(s..s + 19).and_then(|b| std::str::from_utf8(b).ok()).and_then(utc_secs) {
                    if secs < cutoff {
                        continue;
                    }
                }
            }
            self.take(&buf);
        }
    }

    fn take(&mut self, line: &[u8]) {
        let Ok(l) = serde_json::from_slice::<Line>(line) else { return };
        if l.kind.as_deref() != Some("assistant") {
            return;
        }
        let Some(m) = l.message else { return };
        let Some(u) = m.usage else { return };
        let model = m.model.unwrap_or_default();
        if model.is_empty() || model == "<synthetic>" {
            return;
        }
        let Some(secs) = l.timestamp.as_deref().and_then(utc_secs) else { return };
        // A resumed chat starts with a copy of its parent's lines under the parent's id.
        if self.main && l.session_id.as_deref().is_some_and(|s| !s.is_empty() && s != self.session) {
            return;
        }
        let writes = match &u.cache_creation {
            Some(c) if c.ephemeral_5m_input_tokens + c.ephemeral_1h_input_tokens > 0 => c.ephemeral_5m_input_tokens + c.ephemeral_1h_input_tokens,
            _ => u.cache_creation_input_tokens,
        };
        let total = u.input_tokens + u.output_tokens + u.cache_read_input_tokens + writes;
        let (hour, fam) = ((secs / 3600) as u32, family(&model) as u8);
        let id = format!("{}\u{1}{}", m.id.unwrap_or_default(), l.request_id.unwrap_or_default());
        let sidechain = l.sidechain.unwrap_or(false);
        if self.main && !sidechain && secs >= self.ctx_at {
            self.ctx = u.input_tokens + u.cache_read_input_tokens + writes;
            self.ctx_at = secs;
        }
        let keyed = id.len() > 1;
        if keyed {
            if let Some(old) = self.recent.iter_mut().find(|r| r.id == id) {
                if u.output_tokens >= old.output {
                    if let Some(h) = self.hours.get_mut(&old.hour) {
                        h[old.fam as usize] = h[old.fam as usize].saturating_sub(old.total);
                    }
                    self.hours.entry(hour).or_default()[fam as usize] += total;
                    *old = Recent { id, hour, fam, total, output: u.output_tokens };
                }
                return;
            }
        }
        self.hours.entry(hour).or_default()[fam as usize] += total;
        if keyed {
            self.recent.push(Recent { id, hour, fam, total, output: u.output_tokens });
            if self.recent.len() > RECENT_KEEP {
                self.recent.remove(0);
            }
        }
    }

    fn prune(&mut self, cutoff: u64) {
        let keep = (cutoff / 3600) as u32;
        self.hours.retain(|h, _| *h >= keep);
        self.recent.retain(|r| r.hour >= keep);
    }
}

impl ChatIndex {
    pub fn load(path: &Path) -> ChatIndex {
        if let Some((version, files, saved)) = idxlog::load::<ChatFile>(path) {
            if version == CHAT_VERSION {
                return ChatIndex { version, files, dirty: false, saved };
            }
            return ChatIndex { version: CHAT_VERSION, files: HashMap::new(), dirty: false, saved: Default::default() };
        }
        let old = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<ChatIndex>(&b).ok()).filter(|i| i.version == CHAT_VERSION);
        match old {
            Some(i) => {
                idxlog::keep_backup(path);
                i
            }
            None => ChatIndex { version: CHAT_VERSION, files: HashMap::new(), dirty: false, saved: Default::default() },
        }
    }

    /// Writes only what changed since the last save (a rewrite now and then). Returns the bytes written.
    pub fn save(&self, path: &Path) -> u64 {
        idxlog::save(path, self.version, &self.files, &self.saved)
    }

    /// True once if the index changed (entries read, added or dropped) since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Bring the index up to date for the transcripts under `root`. Stops starting new
    /// files after `budget`. Returns (files read, files still waiting).
    pub fn update(&mut self, root: &Path, now: u64, budget: std::time::Duration) -> (usize, usize) {
        let window = WINDOW_DAYS * 86_400;
        // One day of slack either side of the window.
        let cutoff = now.saturating_sub(window + 86_400);
        let walked = walk_parallel(root);
        let found = walked.found;
        if self.version != CHAT_VERSION {
            self.version = CHAT_VERSION;
        }
        let seen: std::collections::HashSet<String> = found.iter().map(|(p, ..)| p.to_string_lossy().to_string()).collect();
        // Gone files go, but not under a folder that could not be listed this time.
        let before = self.files.len();
        self.files.retain(|k, _| keep_entry(k, &seen, root, &walked.failed, walked.root_failed));
        if self.files.len() != before {
            self.dirty = true;
        }
        // (path, key, size, mtime, entry to continue)
        let mut todo: Vec<(PathBuf, String, u64, u64, ChatFile)> = Vec::new();
        for (p, size, mtime) in found {
            let key = p.to_string_lossy().to_string();
            match self.files.get_mut(&key) {
                Some(e) if e.size == size && e.mtime == mtime => {}
                Some(e) => {
                    let head = if e.head == 0 { 0 } else { head_hash(&p) };
                    if size < e.offset || (e.head != 0 && head != e.head) {
                        // Truncated or replaced: start again from the top.
                        let (session, main) = chat_of(&p);
                        todo.push((p, key, size, mtime, ChatFile { session, main, ..ChatFile::default() }));
                    } else {
                        todo.push((p, key, size, mtime, e.clone()));
                    }
                }
                None if mtime < cutoff => {
                    // Too old to matter: remember it as read, so only later appends are read.
                    let (session, main) = chat_of(&p);
                    let head = head_hash(&p);
                    self.files.insert(key, ChatFile { size, mtime, offset: size, head, session, main, ..ChatFile::default() });
                    self.dirty = true;
                }
                None => {
                    let (session, main) = chat_of(&p);
                    todo.push((p, key, size, mtime, ChatFile { session, main, ..ChatFile::default() }));
                }
            }
        }
        // Biggest unread part first.
        todo.sort_by(|a, b| (b.2.saturating_sub(b.4.offset)).cmp(&a.2.saturating_sub(a.4.offset)));
        let n = todo.len();
        if n == 0 {
            return (0, 0);
        }
        let started = std::time::Instant::now();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(2, |c| c.get()).clamp(1, 3);
        let results: Vec<Vec<(String, ChatFile)>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let _bg = low_priority();
                        let mut out = Vec::new();
                        loop {
                            if started.elapsed() > budget {
                                break;
                            }
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((p, key, size, mtime, entry)) = todo.get(i) else { break };
                            let mut e = entry.clone();
                            if e.head == 0 {
                                e.head = head_hash(p);
                            }
                            e.read_more(p, cutoff);
                            e.size = *size;
                            e.mtime = *mtime;
                            e.prune(cutoff);
                            out.push((key.clone(), e));
                        }
                        out
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let mut read = 0;
        for (k, v) in results.into_iter().flatten() {
            self.files.insert(k, v);
            read += 1;
        }
        if read > 0 {
            self.dirty = true;
        }
        (read, n.saturating_sub(read))
    }

    /// The `n` chats with the most tokens in the last 7 days.
    pub fn top(&self, now: u64, n: usize) -> Vec<TopChat> {
        let from = (now.saturating_sub(WINDOW_DAYS * 86_400) / 3600) as u32;
        let mut by: HashMap<&str, TopChat> = HashMap::new();
        for f in self.files.values() {
            let mut mix = [0u64; 5];
            for (_, h) in f.hours.range(from..) {
                for i in 0..5 {
                    mix[i] += h[i];
                }
            }
            let tokens: u64 = mix.iter().sum();
            if tokens == 0 && !(f.main && f.ctx_at >= now.saturating_sub(WINDOW_DAYS * 86_400)) {
                continue;
            }
            let e = by.entry(f.session.as_str()).or_insert_with(|| TopChat { session: f.session.clone(), ..TopChat::default() });
            e.tokens += tokens;
            for i in 0..5 {
                e.mix[i] += mix[i];
            }
            if f.main && f.ctx_at >= e.last {
                e.context = f.ctx;
                e.last = f.ctx_at;
            }
        }
        let mut v: Vec<TopChat> = by.into_values().filter(|c| c.tokens > 0).collect();
        v.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.session.cmp(&b.session)));
        v.truncate(n);
        v
    }
}

// ---- totals for the dashboard ---------------------------------------------------

#[derive(Clone, Copy, Default, Debug)]
pub struct Agg {
    pub tokens: Tokens,
    pub cost: f64,
}

impl Agg {
    fn add(&mut self, t: &Tokens, c: f64) {
        self.tokens.add(t);
        self.cost += c;
    }
}

#[derive(Debug)]
pub struct Summary {
    pub total: Agg,
    /// Day (yyyymmdd) -> account -> totals.
    pub by_day: BTreeMap<u32, BTreeMap<String, Agg>>,
    pub by_account: BTreeMap<String, Agg>,
    pub by_model: BTreeMap<String, Agg>,
    pub by_project: BTreeMap<String, Agg>,
    /// Day (yyyymmdd) -> Claude tokens by model family (see `FAMILIES`); Codex (direct) sessions are left out.
    pub by_day_family: BTreeMap<u32, [u64; 5]>,
    /// Tokens on models with no known price (left out of cost).
    pub unpriced: u64,
    /// Weekday (0 = Sunday) x hour.
    pub by_hour: [[Agg; 24]; 7],
}

impl Default for Summary {
    fn default() -> Summary {
        Summary {
            total: Agg::default(),
            by_day: BTreeMap::new(),
            by_account: BTreeMap::new(),
            by_model: BTreeMap::new(),
            by_project: BTreeMap::new(),
            by_day_family: BTreeMap::new(),
            unpriced: 0,
            by_hour: [[Agg::default(); 24]; 7],
        }
    }
}

/// Name for transcripts that match no account's chats.
pub const OTHER: &str = "Terminal and other";

/// Totals from `from_day` (yyyymmdd) on, for the accounts `keep` allows.
pub fn summarize(index: &Index, account_of: &HashMap<String, String>, from_day: u32, keep: &dyn Fn(&str) -> bool) -> Summary {
    let mut s = Summary::default();
    for (k, t) in index.groups() {
        if k.day < from_day {
            continue;
        }
        let account = match k.session.strip_prefix(DIRECT) {
            Some(direct) => direct,
            None => account_of.get(&k.session).map_or(OTHER, String::as_str),
        };
        if !keep(account) {
            continue;
        }
        let c = cost(&k.model, k.fast, t);
        if c.is_none() {
            s.unpriced += t.total();
        }
        let c = c.unwrap_or(0.0);
        s.total.add(t, c);
        s.by_day.entry(k.day).or_default().entry(account.to_string()).or_default().add(t, c);
        s.by_account.entry(account.to_string()).or_default().add(t, c);
        s.by_model.entry(model_label(&k.model)).or_default().add(t, c);
        s.by_project.entry(k.project.clone()).or_default().add(t, c);
        // Direct (Codex) sessions are not Claude tokens: leave them out of the family shares.
        if !k.session.starts_with(DIRECT) {
            s.by_day_family.entry(k.day).or_default()[family(&k.model)] += t.total();
        }
        s.by_hour[weekday(k.day)][(k.hour as usize).min(23)].add(t, c);
    }
    s
}

// ---- model share and the last week ---------------------------------------------

/// Each family's share (0..1) of a day's tokens; None for a day with no tokens.
pub fn day_shares(by_day_family: &BTreeMap<u32, [u64; 5]>, day: u32) -> Option<[f64; 5]> {
    let f = by_day_family.get(&day)?;
    let total: u64 = f.iter().sum();
    if total == 0 {
        return None;
    }
    let mut out = [0.0; 5];
    for i in 0..5 {
        out[i] = f[i] as f64 / total as f64;
    }
    Some(out)
}

/// The Opus share (percent, 1 to 100) above which the model-share strip marks a day red.
/// Off unless `HIVE_OPUS_ALERT` holds a number such as `60` or `60%`.
pub fn parse_alert(v: Option<&str>) -> Option<f64> {
    let n: f64 = v?.trim().trim_end_matches('%').trim().parse().ok()?;
    (n.is_finite() && (1.0..=100.0).contains(&n)).then_some(n)
}

pub fn opus_alert() -> Option<f64> {
    parse_alert(std::env::var("HIVE_OPUS_ALERT").ok().as_deref())
}

/// True when a day's Opus share is at or over the threshold.
pub fn opus_over(shares: &[f64; 5], alert: Option<f64>) -> bool {
    alert.is_some_and(|a| shares[0] * 100.0 >= a)
}

/// Tokens by account and model family from `from_day` (yyyymmdd) on, for every account.
pub fn week_by_account(index: &Index, account_of: &HashMap<String, String>, from_day: u32) -> BTreeMap<String, [u64; 5]> {
    let mut out: BTreeMap<String, [u64; 5]> = BTreeMap::new();
    for (k, t) in index.groups() {
        if k.day < from_day {
            continue;
        }
        let account = match k.session.strip_prefix(DIRECT) {
            Some(direct) => direct,
            None => account_of.get(&k.session).map_or(OTHER, String::as_str),
        };
        let slot = match out.get_mut(account) {
            Some(s) => s,
            None => out.entry(account.to_string()).or_default(),
        };
        slot[family(&k.model)] += t.total();
    }
    out
}

/// Chats whose last turn left more than 300k of context (a missed hand-off).
pub fn missed_handoffs(chats: &[TopChat]) -> usize {
    chats.iter().filter(|c| c.past_handoff()).count()
}

/// Day of the week (0 = Sunday) of a yyyymmdd date.
pub fn weekday(day: u32) -> usize {
    let (y, m, d) = ((day / 10000) as i64, ((day / 100) % 100) as i64, (day % 100) as i64);
    let ts = format!("{y:04}-{m:02}-{d:02}T12:00:00Z");
    utc_secs(&ts).map_or(0, |s| ((s / 86_400 + 4) % 7) as usize)
}

// ---- when a limit will be reached -------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Forecast {
    /// Already at 100%.
    Reached,
    /// At this pace, 100% at this time (before the reset).
    At(u64),
    /// At this pace it lasts until the reset.
    Lasts,
    /// Not enough samples to tell.
    Unknown,
}

/// Where the use in `samples` ((seconds, percent), oldest first) is heading: the pace
/// over the newest `window` seconds, projected to 100% and compared with `reset`.
pub fn forecast(samples: &[(u64, u8)], window: u64, reset: Option<u64>) -> Forecast {
    let Some(&(t1, p1)) = samples.last() else { return Forecast::Unknown };
    if p1 >= 100 {
        return Forecast::Reached;
    }
    // From the oldest sample in the window, but not across a reset (a drop in %).
    let mut start = (t1, p1);
    for &(t, p) in samples.iter().rev().skip(1) {
        if t1.saturating_sub(t) > window || p > start.1 {
            break;
        }
        start = (t, p);
    }
    let (t0, p0) = start;
    let dt = t1.saturating_sub(t0);
    if dt < 20 * 60 {
        return Forecast::Unknown;
    }
    if p1 <= p0 {
        return Forecast::Lasts;
    }
    let per_sec = (p1 - p0) as f64 / dt as f64;
    let at = t1 + ((100 - p1) as f64 / per_sec) as u64;
    match reset {
        Some(r) if at >= r => Forecast::Lasts,
        _ => Forecast::At(at),
    }
}

// ---- limit log ---------------------------------------------------------------

/// The usage levels worth recording, in percent of a window.
pub const LEVELS: [u8; 3] = [80, 95, 100];
/// Lines older than this are dropped from limits.jsonl (at most once a day).
const LIMIT_KEEP_SECS: u64 = 90 * 86_400;
/// A sample this far below the one before it means the window reset.
const RESET_DROP: u8 = 10;

/// One account passing one level in one window: a line of limits.jsonl.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Crossing {
    /// When the sample showing it was taken (seconds).
    pub t: u64,
    pub account: String,
    /// "5h" or "week".
    pub window: String,
    /// 80, 95 or 100.
    pub level: u8,
    /// The sample's own percent.
    pub pct: u8,
    /// When the window resets (seconds), when known.
    pub reset: Option<u64>,
}

/// Where one account's window stood after the last sample read.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct WinState {
    t: u64,
    pct: u8,
    /// Highest level already logged in this window.
    lvl: u8,
    /// When this window resets, as last seen (only the newest sample of a read knows it).
    #[serde(default)]
    reset: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Debug)]
struct LimitState {
    /// "<account>|5h" or "<account>|week".
    windows: BTreeMap<String, WinState>,
    /// Seconds of the last prune of limits.jsonl.
    last_prune: u64,
}

/// Two reset times this close belong to the same window (a reset time is an estimate).
const RESET_SAME: u64 = 3600;

/// Feed one sample to a window of `span` seconds; returns the levels it newly passed
/// (upward, once per window). A sample not newer than the last one read is ignored.
/// A new window starts when the reset time changed, when the sample is a whole span
/// after the last one, or (reset times not telling) when the percent fell 10+ points.
/// Equal reset times mean the same window even through a dip.
fn step(w: &mut WinState, t: u64, pct: u8, span: u64, reset: Option<u64>) -> Vec<u8> {
    if w.t > 0 && t <= w.t {
        return Vec::new();
    }
    let both = reset.zip(w.reset);
    let same = both.is_some_and(|(a, b)| a.abs_diff(b) <= RESET_SAME);
    let changed = both.is_some_and(|(a, b)| a.abs_diff(b) > RESET_SAME);
    let gap = w.t > 0 && t - w.t >= span;
    if changed || gap || (!same && pct.saturating_add(RESET_DROP) <= w.pct) {
        w.lvl = 0; // a new window
    }
    if reset.is_some() {
        w.reset = reset;
    }
    let mut out = Vec::new();
    for l in LEVELS {
        if pct >= l && l > w.lvl {
            out.push(l);
            w.lvl = l;
        }
    }
    w.t = t;
    w.pct = pct;
    out
}

/// One account's samples for [`record_limits`]: (seconds, 5-hour %, weekly %), oldest
/// first, plus the current resets.
pub struct LimitInput {
    pub account: String,
    pub samples: Vec<(u64, u8, u8)>,
    pub five_reset: Option<u64>,
    pub week_reset: Option<u64>,
}

static LIMIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Log every new crossing in `inputs` to `<dir>/limits.jsonl` and return them (oldest
/// first). Which samples were already read is kept in `<dir>/limits-state.json`, so
/// this can run as often as it likes; samples from before it first ran are read too,
/// with their own times. Also drops lines over 90 days old, at most once a day.
pub fn record_limits(dir: &Path, inputs: &[LimitInput], now: u64) -> Vec<Crossing> {
    use std::io::Write;
    let _guard = LIMIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_path = dir.join("limits-state.json");
    let log_path = dir.join("limits.jsonl");
    // The tray and a dashboard process both run this: one at a time across processes too, so
    // the prune's rewrite cannot drop a line another process just appended. If the lock is not
    // free, do nothing: the state is unchanged, so the next call reads the same samples.
    let Some(_file_lock) = crate::fsutil::lock(&dir.join("limits")) else { return Vec::new() };
    let loaded: Option<LimitState> = std::fs::read_to_string(&state_path).ok().and_then(|t| serde_json::from_str(&t).ok());
    // No usable state (first run, or a damaged file): samples already covered by the log
    // rebuild the state but are not logged again.
    let floor: HashMap<String, u64> = if loaded.is_some() { HashMap::new() } else { newest_logged(&log_path) };
    let mut state = loaded.unwrap_or_default();
    let mut found = Vec::new();
    for inp in inputs {
        let last = inp.samples.last().map(|s| s.0);
        for (t, fh, sd) in &inp.samples {
            // Only the newest sample's reset is known to belong to it.
            let newest = Some(*t) == last;
            for (key, pct, reset, span) in [("5h", *fh, inp.five_reset, 5 * 3600), ("week", *sd, inp.week_reset, 7 * 86_400)] {
                let w = state.windows.entry(format!("{}|{key}", inp.account)).or_default();
                for level in step(w, *t, pct, span, if newest { reset } else { None }) {
                    if now.saturating_sub(*t) > LIMIT_KEEP_SECS || floor.get(&format!("{}|{key}", inp.account)).is_some_and(|f| *t <= *f) {
                        continue; // old enough to be pruned, or already in the log
                    }
                    found.push(Crossing {
                        t: *t,
                        account: inp.account.clone(),
                        window: key.into(),
                        level,
                        pct,
                        // Only the newest sample's window is the one the reset belongs to.
                        reset: if newest { reset } else { None },
                    });
                }
            }
        }
    }
    found.sort_by_key(|c| c.t);
    if !found.is_empty() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
            for c in &found {
                if let Ok(line) = serde_json::to_string(c) {
                    let _ = writeln!(f, "{line}");
                }
            }
        }
    }
    let mut dirty = !found.is_empty() || !state_path.exists();
    if now.saturating_sub(state.last_prune) >= 86_400 {
        prune_limits(&log_path, now);
        state.last_prune = now;
        dirty = true;
    }
    if dirty {
        if let Ok(text) = serde_json::to_string(&state) {
            // Written beside and renamed over, so a crash never leaves half a file.
            let _ = crate::fsutil::write_atomic(&state_path, text.as_bytes());
        }
    }
    found
}

/// [`record_limits`], then one `log` line for each crossing from the last hour (older
/// ones, found when catching up, only go to the file). Shared by the tray and the dashboard.
pub fn record_and_log(dir: &Path, inputs: &[LimitInput], now: u64, log: &dyn Fn(&str)) -> Vec<Crossing> {
    let found = record_limits(dir, inputs, now);
    for c in found.iter().filter(|c| now.saturating_sub(c.t) <= 3600) {
        let reset = c.reset.map_or("unknown".to_string(), |r| format!("{r}"));
        log(&format!("limit: {} passed {}% of its {} window (sample {}%, resets {})", c.account, c.level, if c.window == "5h" { "5-hour" } else { "weekly" }, c.pct, reset));
    }
    found
}

/// The newest logged time per "<account>|<window>" in limits.jsonl.
fn newest_logged(path: &Path) -> HashMap<String, u64> {
    let mut out: HashMap<String, u64> = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    for c in text.lines().filter_map(|l| serde_json::from_str::<Crossing>(l).ok()) {
        let e = out.entry(format!("{}|{}", c.account, c.window)).or_default();
        *e = (*e).max(c.t);
    }
    out
}

/// Rewrite the log without lines older than 90 days.
fn prune_limits(path: &Path, now: u64) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let cut = now.saturating_sub(LIMIT_KEEP_SECS);
    let kept: Vec<&str> = text.lines().filter(|l| serde_json::from_str::<Crossing>(l).map_or(false, |c| c.t >= cut)).collect();
    if kept.len() == text.lines().count() {
        return;
    }
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    let _ = crate::fsutil::write_atomic(path, out.as_bytes());
}

/// Per account: how many times it passed 95% (either window) in the last 7 days, and
/// when it last did (in the whole log).
pub fn past95(dir: &Path, now: u64) -> HashMap<String, (u32, Option<u64>)> {
    let mut out: HashMap<String, (u32, Option<u64>)> = HashMap::new();
    let Ok(text) = std::fs::read_to_string(dir.join("limits.jsonl")) else { return out };
    for c in text.lines().filter_map(|l| serde_json::from_str::<Crossing>(l).ok()).filter(|c| c.level == 95) {
        let e = out.entry(c.account).or_default();
        if now.saturating_sub(c.t) <= 7 * 86_400 {
            e.0 += 1;
        }
        e.1 = e.1.max(Some(c.t));
    }
    out
}

/// The dashboard's line for one account; `when` formats the time of the last crossing.
pub fn past95_text(count: u32, last: Option<u64>, when: &dyn Fn(u64) -> String) -> String {
    match (count, last) {
        (0, None) => "95%+: none logged".into(),
        (0, Some(t)) => format!("95%+: none in 7 days, last {}", when(t)),
        (n, Some(t)) => format!("95%+: {n} in 7 days, last {}", when(t)),
        (n, None) => format!("95%+: {n} in 7 days"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hive-limits-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn five(account: &str, pcts: &[u8], start: u64) -> LimitInput {
        LimitInput { account: account.into(), samples: pcts.iter().enumerate().map(|(i, p)| (start + i as u64 * 900, *p, 10)).collect(), five_reset: Some(start + 99_999), week_reset: None }
    }

    #[test]
    fn crossings_are_logged_once_per_window_going_up() {
        let dir = limit_dir("ac1");
        let now = 1_800_000_000;
        let got = record_limits(&dir, &[five("Personal", &[70, 82, 85, 96, 40, 81], now - 10_000)], now);
        let levels: Vec<u8> = got.iter().map(|c| c.level).collect();
        assert_eq!(levels, vec![80, 95, 80], "{got:?}");
        assert!(got.iter().all(|c| c.window == "5h" && c.account == "Personal"));
        // Reading the same samples again adds nothing; the file holds the three lines.
        assert!(record_limits(&dir, &[five("Personal", &[70, 82, 85, 96, 40, 81], now - 10_000)], now).is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("limits.jsonl")).unwrap().lines().count(), 3);
        // A jump past several levels logs each; the week is tracked apart from the 5 hours.
        let mut inp = five("Team", &[50, 100], now - 5_000);
        inp.samples[1].2 = 96;
        let got = record_limits(&dir, &[inp], now);
        let seen: Vec<(String, u8)> = got.iter().map(|c| (c.window.clone(), c.level)).collect();
        assert!(seen.contains(&("5h".into(), 80)) && seen.contains(&("5h".into(), 95)) && seen.contains(&("5h".into(), 100)));
        assert!(seen.contains(&("week".into(), 80)) && seen.contains(&("week".into(), 95)) && !seen.contains(&("week".into(), 100)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_crossings_reach_the_log_callback_and_old_ones_do_not() {
        let dir = limit_dir("log");
        let now = 1_800_000_000;
        let lines = std::cell::RefCell::new(Vec::new());
        let log = |m: &str| lines.borrow_mut().push(m.to_string());
        // 96% an hour and a half ago (file only), a reset, then 97% ten minutes ago.
        let inp = LimitInput { account: "A".into(), samples: vec![(now - 5_400, 96, 1), (now - 4_000, 40, 1), (now - 600, 97, 1)], five_reset: None, week_reset: None };
        let got = record_and_log(&dir, &[inp], now, &log);
        assert_eq!(got.len(), 4, "80 and 95, twice: {got:?}");
        let l = lines.borrow();
        assert_eq!(l.len(), 2, "{l:?}");
        assert!(l.iter().all(|m| m.starts_with("limit: A passed ") && m.contains("5-hour")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_reset_or_a_long_gap_starts_a_new_window_and_a_dip_with_the_same_reset_does_not() {
        // 96, then 88 a long gap later: a new window, so 88 logs 80 again (95 is not reached).
        let dir = limit_dir("gap");
        let now = 1_800_000_000;
        let inp = LimitInput { account: "A".into(), samples: vec![(now - 40_000, 96, 1), (now - 1_000, 88, 1)], five_reset: None, week_reset: None };
        let levels: Vec<u8> = record_limits(&dir, &[inp], now).iter().map(|c| c.level).collect();
        assert_eq!(levels, vec![80, 95, 80]);
        let _ = std::fs::remove_dir_all(&dir);
        // The reset time moved between two reads, with the percent barely lower: new window.
        let dir = limit_dir("moved");
        let mk = |t: u64, pct: u8, reset: u64| LimitInput { account: "A".into(), samples: vec![(t, pct, 1)], five_reset: Some(reset), week_reset: None };
        assert_eq!(record_limits(&dir, &[mk(now - 3_000, 96, now + 2_000)], now).len(), 2);
        assert!(record_limits(&dir, &[mk(now - 2_000, 97, now + 2_100)], now).is_empty(), "same window, same reset within the tolerance");
        let got = record_limits(&dir, &[mk(now - 1_000, 90, now + 18_000)], now);
        assert_eq!(got.iter().map(|c| c.level).collect::<Vec<_>>(), vec![80], "a new reset time is a new window");
        let _ = std::fs::remove_dir_all(&dir);
        // A 12-point dip with an unchanged reset is the same window: 95 is not logged twice.
        let dir = limit_dir("dip");
        assert_eq!(record_limits(&dir, &[mk(now - 3_000, 96, now + 2_000)], now).len(), 2);
        assert!(record_limits(&dir, &[mk(now - 2_000, 84, now + 2_000)], now).is_empty());
        assert!(record_limits(&dir, &[mk(now - 1_000, 97, now + 2_000)], now).is_empty(), "no second 95 after a dip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lost_or_damaged_state_file_does_not_log_old_crossings_again() {
        let dir = limit_dir("lost");
        let now = 1_800_000_000;
        let inp = || five("A", &[70, 82, 96, 40, 81], now - 10_000);
        assert_eq!(record_limits(&dir, &[inp()], now).len(), 3);
        for damage in [None, Some("{\"windows\": {\"A|5")] {
            let st = dir.join("limits-state.json");
            match damage {
                None => std::fs::remove_file(&st).unwrap(),
                Some(text) => std::fs::write(&st, text).unwrap(),
            }
            assert!(record_limits(&dir, &[inp()], now).is_empty(), "old samples are not logged again");
            assert_eq!(std::fs::read_to_string(dir.join("limits.jsonl")).unwrap().lines().count(), 3);
            // The rebuilt state still catches a new crossing.
            let more = LimitInput { account: "A".into(), samples: inp().samples.into_iter().chain([(now, 97, 10)]).collect(), five_reset: None, week_reset: None };
            let got = record_limits(&dir, &[more], now);
            assert_eq!(got.iter().map(|c| c.level).collect::<Vec<_>>(), vec![95]);
            // Put the log back to three lines for the next round.
            let text = std::fs::read_to_string(dir.join("limits.jsonl")).unwrap();
            std::fs::write(dir.join("limits.jsonl"), text.lines().take(3).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        }
        assert!(!dir.join("limits-state.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_reset_time_goes_only_on_the_newest_sample() {
        let dir = limit_dir("reset");
        let now = 1_800_000_000;
        let got = record_limits(&dir, &[five("A", &[85, 50, 90], now - 3_000)], now);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].reset, None);
        assert_eq!(got[1].reset, Some(now - 3_000 + 99_999));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_90_day_prune_runs_once_a_day_and_keeps_newer_lines() {
        let dir = limit_dir("ac2");
        let now = 1_800_000_000;
        let day = 86_400;
        let line = |t: u64| serde_json::to_string(&Crossing { t, account: "A".into(), window: "5h".into(), level: 95, pct: 96, reset: None }).unwrap();
        let path = dir.join("limits.jsonl");
        std::fs::write(&path, format!("{}\n{}\n{}\n", line(now - 100 * day), line(now - 89 * day), line(now - 5 * day))).unwrap();
        record_limits(&dir, &[], now);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2, "the 100-day-old line goes, the 89-day-old stays");
        // Within the same day nothing is pruned, even if a line has gone stale since.
        std::fs::write(&path, format!("{}\n{}\n", line(now - 100 * day), line(now - day))).unwrap();
        record_limits(&dir, &[], now + 3_600);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2, "no second prune inside a day");
        record_limits(&dir, &[], now + day + 10);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1, "pruned again a day later");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seven_day_counts_and_their_text() {
        let dir = limit_dir("ac3");
        let now = 1_800_000_000;
        let day = 86_400;
        let line = |a: &str, t: u64, level: u8| serde_json::to_string(&Crossing { t, account: a.into(), window: "5h".into(), level, pct: level, reset: None }).unwrap();
        let text = [line("A", now - 10 * day, 95), line("A", now - 2 * day, 95), line("A", now - day, 95), line("A", now - day, 100), line("B", now - 3 * day, 80)].join("\n");
        std::fs::write(dir.join("limits.jsonl"), text + "\n").unwrap();
        let c = past95(&dir, now);
        assert_eq!(c["A"], (2, Some(now - day)));
        assert!(!c.contains_key("B"));
        let when = |t: u64| format!("t{}", now - t);
        assert_eq!(past95_text(2, Some(now - day), &when), format!("95%+: 2 in 7 days, last t{day}"));
        assert_eq!(past95_text(0, Some(now - 10 * day), &when), format!("95%+: none in 7 days, last t{}", 10 * day));
        assert_eq!(past95_text(0, None, &when), "95%+: none logged");
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn a_resumed_chats_copied_lines_are_not_counted_again() {
        let dir = std::env::temp_dir().join(format!("sb-stats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let line = |session: &str, id: &str| format!(r#"{{"type":"assistant","timestamp":"2026-10-15T16:00:00.000Z","sessionId":"{session}","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-opus-5-5","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#);
        let file = dir.join("child.jsonl");
        std::fs::write(&file, format!("{}\n{}\n", line("parent", "1"), line("child", "2"))).unwrap();
        let replies: u64 = read_file(&file).iter().map(|(_, t)| t.replies).sum();
        assert_eq!(replies, 1, "the line copied from the parent is the parent's");
        let sub = dir.join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let helper = sub.join("agent-1.jsonl");
        std::fs::write(&helper, format!("{}\n", line("parent", "3"))).unwrap();
        assert_eq!(read_file(&helper).len(), 1, "a helper's own file keeps its lines");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prices_pick_the_longest_prefix() {
        assert_eq!(price("claude-opus-5-5").unwrap().0, 4.0);
        assert_eq!(price("claude-opus-5").unwrap().0, 5.0);
        assert_eq!(price("claude-sonnet-4-5-20250929").unwrap().0, 3.0);
        assert_eq!(price("claude-fable-5-1").unwrap().0, 10.0);
        assert!(price("gpt-6").is_none());
        assert!(price("gpt-daybreak-blue-latest").is_none());
        assert_eq!(price("gpt-6.2-sol").unwrap(), (2.0, 10.0, 0.10));
        assert_eq!(price("gpt-6-sol").unwrap().2, 0.20);
        assert_eq!(price("gpt-6.2-astra").unwrap().0, 8.0);
        assert_eq!(price("gpt-6.3-astra").unwrap(), (8.0, 40.0, 0.40));
        assert_eq!(price("gpt-6-luna").unwrap().1, 0.50);
        // Codex: 1M uncached input + 1M cached + 1M output on gpt-6.2-sol = 2 + 0.1 + 10.
        let c = Tokens { input: 1_000_000, w5: 0, w1h: 0, read: 1_000_000, output: 1_000_000, replies: 1 };
        assert!((cost("gpt-6.2-sol", false, &c).unwrap() - 12.1).abs() < 1e-9);
        // and on gpt-6.3-astra = 8 + 0.4 + 40.
        assert!((cost("gpt-6.3-astra", false, &c).unwrap() - 48.4).abs() < 1e-9);
        assert!(cost("gpt-daybreak-blue-latest", false, &c).is_none());
        let t = Tokens { input: 1_000_000, w5: 0, w1h: 1_000_000, read: 1_000_000, output: 1_000_000, replies: 1 };
        // 4 + 8 (1-hour write, 2x) + 0.2 + 20
        assert!((cost("claude-opus-5-5", false, &t).unwrap() - 32.2).abs() < 1e-9);
        assert!((cost("claude-opus-5-5", true, &t).unwrap() - 64.4).abs() < 1e-9);
    }

    #[test]
    fn model_labels_read_well() {
        assert_eq!(model_label("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(model_label("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(model_label("claude-haiku-5-5"), "Haiku 5.5");
        assert_eq!(model_label("gpt-6.1-sol"), "GPT-6.1 Sol");
        assert_eq!(model_label("codex-auto-review"), "Codex auto review");
    }

    #[test]
    fn utc_times_parse() {
        assert_eq!(utc_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(utc_secs("2026-10-15T16:12:07.369Z"), Some(1_792_080_727));
        assert_eq!(utc_secs("bad"), None);
    }

    #[test]
    fn a_streamed_reply_counts_once_as_its_last_copy() {
        let dir = std::env::temp_dir().join(format!("ca-stats-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("S.jsonl"); // a chat file is named after its session
        let line = |out: u64, id: &str| {
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"2026-10-15T16:12:07.369Z\",\"sessionId\":\"S\",\"cwd\":\"F:\\\\dev\\\\proj\",\"requestId\":\"r{id}\",\"message\":{{\"id\":\"m{id}\",\"model\":\"claude-opus-5-5\",\"content\":[{{\"type\":\"text\",\"text\":\"the word usage\"}}],\"usage\":{{\"input_tokens\":2,\"output_tokens\":{out},\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":50,\"cache_creation\":{{\"ephemeral_5m_input_tokens\":0,\"ephemeral_1h_input_tokens\":50}}}}}}}}\n"
            )
        };
        let text = [line(5, "1"), line(9, "1"), line(7, "1"), line(3, "2"), "{\"type\":\"user\",\"message\":{\"content\":\"\\\"usage\\\" assistant\"}}\n".into()].concat();
        std::fs::write(&p, text).unwrap();
        let g = read_file(&p);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(g.len(), 1);
        let (k, t) = &g[0];
        assert_eq!((k.project.as_str(), k.session.as_str(), k.model.as_str()), ("proj", "S", "claude-opus-5-5"));
        assert_eq!((t.replies, t.output, t.input, t.read, t.w1h, t.w5), (2, 12, 4, 200, 100, 0));
    }

    fn grp(day: u32, session: &str, model: &str, read: u64) -> (Key, Tokens) {
        (Key { day, hour: 10, session: session.into(), model: model.into(), project: "p".into(), fast: false }, Tokens { read, replies: 1, ..Tokens::default() })
    }

    fn share_fixture() -> (Index, HashMap<String, String>) {
        let groups = vec![
            grp(20261116, "s1", "claude-opus-5-5", 600),
            grp(20261116, "s1", "claude-sonnet-5-5", 400),
            grp(20261117, "s2", "claude-opus-5-5", 100),
            grp(20261117, "s2", "claude-haiku-5-5", 100),
            grp(20261117, "s2", "claude-fable-5-1", 200),
            grp(20261117, &format!("{DIRECT}Codex"), "gpt-6.1-sol", 600),
            grp(20261110, "s2", "claude-opus-5-5", 9_999),
        ];
        let mut files = HashMap::new();
        files.insert("f".to_string(), FileEntry { size: 1, mtime: 1, groups, ..FileEntry::default() });
        let map: HashMap<String, String> = [("s1", "Personal"), ("s2", "Team")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        (Index { version: INDEX_VERSION, files, saved: Default::default() }, map)
    }

    #[test]
    fn model_share_per_day_from_existing_index_data() {
        let (idx, map) = share_fixture();
        let s = summarize(&idx, &map, 20261111, &|_| true);
        assert!(!s.by_day_family.contains_key(&20261110), "days before the range are left out");
        let d1 = day_shares(&s.by_day_family, 20261116).unwrap();
        assert!((d1[0] - 0.6).abs() < 1e-9 && (d1[1] - 0.4).abs() < 1e-9 && d1[2] == 0.0, "{d1:?}");
        let d2 = day_shares(&s.by_day_family, 20261117).unwrap();
        // Opus 100, Haiku 100, Fable 200 of 400; the 600 Codex tokens are not Claude tokens.
        assert_eq!(d2, [0.25, 0.0, 0.25, 0.5, 0.0]);
        assert!((d2.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert!(day_shares(&s.by_day_family, 20261118).is_none());
        // The account filter narrows the shares like every other total.
        let only = summarize(&idx, &map, 20261111, &|a| a == "Personal");
        assert_eq!(only.by_day_family.len(), 1);
    }

    #[test]
    fn last_week_by_account_and_model_and_missed_handoffs() {
        let (idx, map) = share_fixture();
        let w = week_by_account(&idx, &map, 20261111);
        assert_eq!(w["Personal"], [600, 400, 0, 0, 0]);
        assert_eq!(w["Team"], [100, 0, 100, 200, 0]);
        assert_eq!(w["Codex"], [0, 0, 0, 0, 600], "a direct (Codex) session is its own account");
        assert_eq!(w.len(), 3);
        // Unknown sessions land in "Terminal and other".
        let mut idx2 = idx;
        idx2.files.get_mut("f").unwrap().groups.push(grp(20261117, "zz", "claude-opus-5-5", 50));
        assert_eq!(week_by_account(&idx2, &map, 20261111)[OTHER][0], 50);
        let chat = |s: &str, ctx: u64| TopChat { session: s.into(), tokens: 1, context: ctx, ..TopChat::default() };
        let chats = vec![chat("a", 400_000), chat("b", 300_000), chat("c", 300_001), chat("d", 0)];
        assert_eq!(missed_handoffs(&chats), 2, "past 300k means over, not at, the line");
    }

    #[test]
    fn opus_alert_is_off_by_default_and_marks_days_at_or_over() {
        assert_eq!(parse_alert(None), None);
        assert_eq!(parse_alert(Some("")), None);
        assert_eq!(parse_alert(Some("abc")), None);
        assert_eq!(parse_alert(Some("0")), None);
        assert_eq!(parse_alert(Some("101")), None);
        assert_eq!(parse_alert(Some("NaN")), None);
        assert_eq!(parse_alert(Some("60")), Some(60.0));
        assert_eq!(parse_alert(Some(" 62.5% ")), Some(62.5));
        let (idx, map) = share_fixture();
        let s = summarize(&idx, &map, 20261111, &|_| true);
        let red: Vec<u32> = s.by_day_family.keys().copied().filter(|d| opus_over(&day_shares(&s.by_day_family, *d).unwrap(), Some(60.0))).collect();
        assert_eq!(red, vec![20261116], "Opus 60% is at the line; 25% is not");
        // A heavy Codex day must not dilute the Opus share: Opus 700, Sonnet 300, Codex 2000.
        let mut idx2 = idx;
        let g = &mut idx2.files.get_mut("f").unwrap().groups;
        g.push(grp(20261120, "s1", "claude-opus-5-5", 700));
        g.push(grp(20261120, "s1", "claude-sonnet-5-5", 300));
        g.push(grp(20261120, &format!("{DIRECT}Codex"), "gpt-6.1-sol", 2000));
        let s2 = summarize(&idx2, &map, 20261111, &|_| true);
        let sh = day_shares(&s2.by_day_family, 20261120).unwrap();
        assert!((sh[0] - 0.7).abs() < 1e-9 && sh[4] == 0.0, "{sh:?}");
        assert!(opus_over(&sh, Some(60.0)));
        assert!(s.by_day_family.keys().all(|d| !opus_over(&day_shares(&s.by_day_family, *d).unwrap(), None)));
    }

    #[test]
    fn dashboard_refresh_over_a_large_index_stays_under_a_second() {
        let models = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-1"];
        let mut files = HashMap::new();
        for f in 0..2_000u32 {
            let groups = (0..100u32).map(|g| grp(20260901 + (g % 80), &format!("s{}", f % 400), models[(g % 4) as usize], 1_000 + g as u64)).collect();
            files.insert(format!("f{f}"), FileEntry { size: 1, mtime: 1, groups, ..FileEntry::default() });
        }
        let idx = Index { version: INDEX_VERSION, files, saved: Default::default() };
        let map: HashMap<String, String> = (0..400).map(|i| (format!("s{i}"), format!("A{}", i % 5))).collect();
        let started = std::time::Instant::now();
        let s = summarize(&idx, &map, 20260901, &|_| true);
        let w = week_by_account(&idx, &map, 20260915);
        let took = started.elapsed();
        assert_eq!(s.by_day_family.len(), 80);
        assert_eq!(w.len(), 5);
        assert!(took.as_millis() < 1000, "200k groups took {took:?}");
    }

    #[test]
    fn weekdays() {
        assert_eq!(weekday(20261015), 4); // a Thursday
        assert_eq!(weekday(20261011), 0);
    }

    #[test]
    fn gemini_models_are_priced_by_exact_name_and_codenames_stay_unpriced() {
        let t = Tokens { input: 1_000_000, w5: 0, w1h: 0, read: 1_000_000, output: 1_000_000, replies: 3 };
        // gemini-4-neon: $3 input + $0.15 cached + $15 output (output already includes thinking).
        let c = cost("gemini-4-neon", false, &t).unwrap();
        assert!((c - 18.15).abs() < 1e-9, "{c}");
        let h = cost("gemini-4-hydrogen", false, &t).unwrap();
        assert!((h - (1.5 + 0.075 + 7.5)).abs() < 1e-9, "{h}");
        let f = cost("gemini-3.5-flash-lite", false, &t).unwrap();
        assert!((f - (0.30 + 0.03 + 2.50)).abs() < 1e-9, "{f}");
        // The two tiered hydrogen names are priced at the base hydrogen rate.
        for m in ["gemini-4-hydrogen-tiered-high", "gemini-4-hydrogen-tiered-xhigh"] {
            assert!((cost(m, false, &t).unwrap() - h).abs() < 1e-9, "{m}");
        }
        assert!(cost("gemini-4-hydrogen-tiered-low", false, &t).is_none());
        // Not on the pricing page, or priced by a rule Hive does not model: tokens only.
        for m in ["gemini-3.8-flash-low", "gemini-4-carbon", "antigravity-1532", "gemini-4-neon-extra"] {
            assert!(cost(m, false, &t).is_none(), "{m} must stay unpriced");
        }
        // A cache write is plain input for Gemini (no Claude surcharge).
        let w = Tokens { input: 0, w5: 1_000_000, w1h: 0, read: 0, output: 0, replies: 1 };
        assert!((cost("gemini-4-neon", false, &w).unwrap() - 3.0).abs() < 1e-9);
        assert_eq!(model_label("gemini-3.5-flash-lite"), "Gemini 3.5 Flash Lite");
        assert_eq!(model_label("gemini-4-neon"), "Gemini 4 Neon");
    }

    #[test]
    fn kimi_models_are_priced_by_the_price_page_and_unlisted_ones_stay_unpriced() {
        let t = Tokens { input: 1_000_000, w5: 0, w1h: 0, read: 1_000_000, output: 1_000_000, replies: 3 };
        // kimi-k3.1-pro: $2.00 input + $0.20 cached + $10.00 output.
        assert!((cost("kimi-k3.1-pro", false, &t).unwrap() - 12.20).abs() < 1e-9);
        // highspeed doubles the base; kimi-k3 is $3 / $0.30 / $15.
        assert!((cost("kimi-k3.1-pro-highspeed", false, &t).unwrap() - 24.20).abs() < 1e-9);
        assert!((cost("kimi-k3", false, &t).unwrap() - 18.30).abs() < 1e-9);
        // The model name Kimi Code writes maps to the page's name, exactly.
        let name = crate::kimi::model_name("kimi-code/k3.1-pro");
        assert!(cost(&name, false, &t).is_some());
        // Not on the page: tokens only.
        for m in ["kimi-for-coding", "kimi-for-coding-highspeed", "kimi-k3-256k", "kimi-k3.1-pro-turbo", "kimi-code"] {
            assert!(cost(m, false, &t).is_none(), "{m} must stay unpriced");
        }
        // A 5-minute cache write is plain input; a 1-hour one is double (the page's write columns).
        let w = Tokens { input: 0, w5: 1_000_000, w1h: 1_000_000, read: 0, output: 0, replies: 1 };
        assert!((cost("kimi-k3.1-pro", false, &w).unwrap() - 6.0).abs() < 1e-9);
        assert_eq!(model_label("kimi-k3.1-pro"), "Kimi K3.1 Pro");
    }

    #[test]
    fn codex_rollouts_count_each_response_once_and_skip_a_forks_copy() {
        let dir = std::env::temp_dir().join(format!("ca-codex-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("rollout.jsonl");
        let rec = |ord: u64, id: &str| format!("{{\"timestamp\":\"2026-10-15T18:48:40.581Z\",\"ordinal\":{ord},\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"{id}\",\"usage\":{{\"input_tokens\":1000,\"cached_input_tokens\":800,\"output_tokens\":50}}}}}}\n");
        let text = [
            "{\"timestamp\":\"2026-10-15T18:00:00Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{\"forked_from_ordinal_exclusive\":10}}\n".to_string(),
            rec(5, "copied"),
            "{\"timestamp\":\"2026-10-15T18:00:00Z\",\"ordinal\":11,\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6.1-sol\",\"cwd\":\"F:\\\\dev\\\\sample-game\"}}\n".into(),
            rec(12, "a"),
            rec(13, "a"),
            rec(14, "b"),
        ]
        .concat();
        std::fs::write(&p, text).unwrap();
        let g = read_codex(&p, "Codex");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(g.len(), 1);
        let (k, t) = &g[0];
        assert_eq!((k.model.as_str(), k.project.as_str(), k.session.as_str()), ("gpt-6.1-sol", "sample-game", "\u{1}Codex"));
        assert_eq!((t.replies, t.input, t.read, t.output), (2, 400, 1600, 100));
    }

    #[test]
    fn forecasts() {
        let h = 3600;
        // 10% an hour from 40%: 100% in 6 h, before a reset 10 h away.
        let s = [(0, 30), (h, 40)];
        assert_eq!(forecast(&s, 5 * h, Some(11 * h)), Forecast::At(7 * h));
        assert_eq!(forecast(&s, 5 * h, Some(4 * h)), Forecast::Lasts);
        assert_eq!(forecast(&[(0, 50), (h, 50)], 5 * h, None), Forecast::Lasts);
        assert_eq!(forecast(&[(0, 99), (h, 100)], 5 * h, None), Forecast::Reached);
        assert_eq!(forecast(&[(0, 10), (60, 20)], 5 * h, None), Forecast::Unknown, "too short to tell");
        // A reset in the window (80 then 5): the pace counts only after it.
        assert_eq!(forecast(&[(0, 80), (h, 5), (2 * h, 15)], 5 * h, None), Forecast::At(2 * h + 85 * 360));
    }

    // ---- top chats ----

    const NOW: &str = "2026-11-23T12:00:00Z";

    fn chat_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hive-top-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        dir
    }

    /// One assistant line: time, message id, model, input, output, cache read, cache write.
    fn ln(session: &str, ts: &str, id: &str, model: &str, i: u64, o: u64, r: u64, w: u64) -> String {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"sessionId\":\"{session}\",\"requestId\":\"req_{id}\",\"message\":{{\"id\":\"msg_{id}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":{i},\"output_tokens\":{o},\"cache_read_input_tokens\":{r},\"cache_creation_input_tokens\":{w}}}}}}}\n"
        )
    }

    fn now() -> u64 {
        utc_secs(NOW).unwrap()
    }

    const SECS: std::time::Duration = std::time::Duration::from_secs(60);

    #[test]
    fn top_chats_count_the_window_mix_context_and_handoff_mark() {
        let dir = chat_dir("ac1");
        // Chat A: Opus twice (the second streamed in two copies), Sonnet once, one reply 10 days old.
        let mut a = String::new();
        a += &ln("aaa", "2026-11-13T10:00:00.000Z", "old", "claude-opus-5-5", 1, 1_000_000, 0, 0);
        a += &ln("aaa", "2026-11-20T10:00:00.000Z", "1", "claude-opus-5-5", 10, 90, 900, 0);
        a += &ln("aaa", "2026-11-21T10:00:00.000Z", "2", "claude-opus-5-5", 10, 5, 500, 100);
        a += &ln("aaa", "2026-11-21T10:00:01.000Z", "2", "claude-opus-5-5", 10, 50, 500, 100);
        a += &ln("aaa", "2026-11-22T10:00:00.000Z", "3", "claude-sonnet-5-5", 20, 80, 3_000, 900);
        std::fs::write(dir.join("proj/aaa.jsonl"), a).unwrap();
        // A helper's file counts toward chat A's tokens but not its context.
        std::fs::create_dir_all(dir.join("proj/aaa/subagents")).unwrap();
        std::fs::write(dir.join("proj/aaa/subagents/agent-1.jsonl"), ln("aaa", "2026-11-22T11:00:00.000Z", "h1", "claude-haiku-5-5", 100, 100, 800_000, 0)).unwrap();
        // Chat B: a smaller week but 350k of context on its last turn.
        let mut b = ln("bbb", "2026-11-22T09:00:00.000Z", "b1", "claude-opus-5-5", 5, 5, 100, 0);
        b += &ln("bbb", "2026-11-23T09:00:00.000Z", "b2", "claude-opus-5-5", 50_000, 100, 300_000, 0);
        std::fs::write(dir.join("proj/bbb.jsonl"), b).unwrap();
        // Chat C: only a copied line under another chat's id (a resumed chat) and a synthetic reply.
        let mut c = ln("zzz", "2026-11-22T09:00:00.000Z", "c1", "claude-opus-5-5", 1, 1, 1, 1);
        c += &ln("ccc", "2026-11-22T09:00:00.000Z", "c2", "<synthetic>", 1, 1, 1, 1);
        std::fs::write(dir.join("proj/ccc.jsonl"), c).unwrap();

        let mut idx = ChatIndex::default();
        let (read, left) = idx.update(&dir, now(), SECS);
        assert_eq!((read, left), (4, 0));
        let top = idx.top(now(), 10);
        assert_eq!(top.len(), 2, "{top:?}");
        let (a, b) = (&top[0], &top[1]);
        assert_eq!(a.session, "aaa", "ranked by tokens: {top:?}");
        // Opus: reply 1 plus the larger copy of reply 2 (output 50), counted once.
        let opus = (10 + 90 + 900) + (10 + 50 + 500 + 100);
        assert_eq!(a.mix, [opus, 20 + 80 + 3_000 + 900, 100 + 100 + 800_000, 0, 0], "{a:?}");
        assert_eq!(a.tokens, a.mix.iter().sum::<u64>());
        // Context is the last main-chain turn (Sonnet's), not the helper's 800k.
        assert_eq!(a.context, 20 + 3_000 + 900);
        assert!(!a.past_handoff());
        assert_eq!(b.session, "bbb");
        assert_eq!(b.tokens, (5 + 5 + 100) + (50_000 + 100 + 300_000));
        assert_eq!(b.context, 350_000);
        assert!(b.past_handoff());
        assert_eq!(b.mix, [b.tokens, 0, 0, 0, 0]);
        assert!(a.tokens > b.tokens);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_chats_window_slides_and_old_files_are_not_read() {
        let dir = chat_dir("ac1b");
        std::fs::write(dir.join("proj/new.jsonl"), ln("new", "2026-11-23T01:00:00.000Z", "1", "claude-opus-5-5", 1, 1, 1, 1)).unwrap();
        let mut idx = ChatIndex::default();
        idx.update(&dir, now(), SECS);
        assert_eq!(idx.top(now(), 10).len(), 1);
        // Eight days later nothing is in the window.
        assert!(idx.top(now() + 8 * 86_400, 10).is_empty());
        // A file last touched long before "now" is remembered as read, without being parsed.
        std::fs::write(dir.join("proj/old.jsonl"), ln("old", "2026-11-23T01:00:00.000Z", "2", "claude-opus-5-5", 1, 1, 1, 1)).unwrap();
        idx.update(&dir, now() + 40 * 86_400, SECS);
        let old = &idx.files[&dir.join("proj").join("old.jsonl").to_string_lossy().to_string()];
        assert!(old.hours.is_empty() && old.offset == old.size && old.size > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_chats_append_reads_only_new_bytes_and_a_replaced_file_starts_over() {
        let dir = chat_dir("ac2");
        let f = dir.join("proj").join("ddd.jsonl");
        let l1 = ln("ddd", "2026-11-22T10:00:00.000Z", "1", "claude-opus-5-5", 100, 100, 100, 100);
        let l2 = ln("ddd", "2026-11-22T10:01:00.000Z", "2", "claude-opus-5-5", 100, 100, 100, 100);
        std::fs::write(&f, format!("{l1}{l2}")).unwrap();
        let mut idx = ChatIndex::default();
        idx.update(&dir, now(), SECS);
        let key = f.to_string_lossy().to_string();
        assert_eq!(idx.files[&key].offset, (l1.len() + l2.len()) as u64);
        assert_eq!(idx.top(now(), 5)[0].tokens, 800);
        // Change an already-read line in place (same length, other numbers) and append a third.
        // Only the appended bytes are read, so the change is not seen.
        let l2x = l2.replace("\"output_tokens\":100", "\"output_tokens\":999");
        assert_eq!(l2x.len(), l2.len());
        let l3 = ln("ddd", "2026-11-22T10:02:00.000Z", "3", "claude-opus-5-5", 100, 100, 100, 100);
        std::fs::write(&f, format!("{l1}{l2x}{l3}")).unwrap();
        let before = idx.files[&key].offset;
        idx.update(&dir, now(), SECS);
        assert_eq!(idx.files[&key].offset, before + l3.len() as u64);
        assert_eq!(idx.top(now(), 5)[0].tokens, 1200, "appended lines add; earlier ones are not read again");
        // A half-written last line waits for its newline.
        let l4 = ln("ddd", "2026-11-22T10:03:00.000Z", "4", "claude-opus-5-5", 100, 100, 100, 100);
        let (half, rest) = l4.split_at(l4.len() / 2);
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str(half);
        std::fs::write(&f, &text).unwrap();
        idx.update(&dir, now(), SECS);
        assert_eq!(idx.top(now(), 5)[0].tokens, 1200);
        text.push_str(rest);
        std::fs::write(&f, &text).unwrap();
        idx.update(&dir, now(), SECS);
        assert_eq!(idx.top(now(), 5)[0].tokens, 1600);
        // Truncated: shorter than what was read, so it starts again from byte 0.
        std::fs::write(&f, ln("ddd", "2026-11-22T10:00:00.000Z", "9", "claude-sonnet-5-5", 1, 2, 3, 4)).unwrap();
        idx.update(&dir, now(), SECS);
        let t = &idx.top(now(), 5)[0];
        assert_eq!((t.tokens, t.mix[1]), (10, 10), "{t:?}");
        // Replaced by a longer file with other first bytes: also read from 0.
        let long = format!(
            "{}{}",
            ln("ddd", "2026-11-22T11:00:00.000Z", "a", "claude-haiku-5-5", 7, 7, 7, 7),
            ln("ddd", "2026-11-22T11:01:00.000Z", "b", "claude-haiku-5-5", 8, 8, 8, 8)
        );
        std::fs::write(&f, long.repeat(3)).unwrap();
        idx.update(&dir, now(), SECS);
        let t = &idx.top(now(), 5)[0];
        // Both ids repeat three times: a repeated id counts once (28 and 32).
        assert_eq!((t.tokens, t.mix[2]), (60, 60), "{t:?}");
        // Saved and loaded, it carries on.
        let saved = dir.join("chats.json");
        idx.save(&saved);
        assert_eq!(ChatIndex::load(&saved).top(now(), 5), idx.top(now(), 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_chats_work_per_refresh_is_capped() {
        let dir = chat_dir("cap");
        for i in 0..5 {
            std::fs::write(dir.join(format!("proj/s{i}.jsonl")), ln(&format!("s{i}"), "2026-11-22T10:00:00.000Z", "1", "claude-opus-5-5", 1, 1, 1, 1)).unwrap();
        }
        let mut idx = ChatIndex::default();
        let (read, left) = idx.update(&dir, now(), std::time::Duration::ZERO);
        assert_eq!((read, left), (0, 5));
        let (read, left) = idx.update(&dir, now(), SECS);
        assert_eq!((read, left), (5, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }


    // ---- fix round ----

    #[test]
    fn top_chats_keep_entries_under_unlistable_folders_and_a_missing_root() {
        let seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let root = Path::new("C:\\data\\projects");
        let under_bad = "C:\\data\\projects\\bad\\a.jsonl";
        let under_good = "C:\\data\\projects\\good\\b.jsonl";
        let elsewhere = "C:\\other\\c.jsonl";
        let failed = vec![PathBuf::from("C:\\data\\projects\\bad")];
        assert!(keep_entry(under_bad, &seen, root, &failed, false), "a folder that failed to list keeps its entries");
        assert!(!keep_entry(under_good, &seen, root, &failed, false), "a listed folder drops entries that are gone");
        assert!(keep_entry(elsewhere, &seen, root, &failed, false));
        assert!(keep_entry(under_good, &seen, root, &[], true), "a failed root drops nothing");
        // End to end: the root vanishes for a moment, the index keeps everything.
        let dir = chat_dir("gone");
        std::fs::write(dir.join("proj").join("x.jsonl"), ln("x", "2026-11-22T10:00:00.000Z", "1", "claude-opus-5-5", 1, 1, 1, 1)).unwrap();
        let mut idx = ChatIndex::default();
        idx.update(&dir, now(), SECS);
        assert!(idx.take_dirty());
        assert!(!idx.take_dirty());
        let moved = dir.with_extension("away");
        std::fs::rename(&dir, &moved).unwrap();
        let (read, left) = idx.update(&dir, now(), SECS);
        assert_eq!((read, left), (0, 0));
        assert_eq!(idx.top(now(), 5).len(), 1, "a missing root must not empty the index");
        assert!(!idx.take_dirty());
        // The root is back but the file was deleted: now it goes, and that counts as a change.
        std::fs::rename(&moved, &dir).unwrap();
        std::fs::remove_file(dir.join("proj").join("x.jsonl")).unwrap();
        idx.update(&dir, now(), SECS);
        assert!(idx.top(now(), 5).is_empty());
        assert!(idx.take_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn set_old(path: &Path) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(utc_secs("2026-10-01T00:00:00Z").unwrap())).unwrap();
    }

    #[test]
    fn top_chats_a_replaced_old_file_is_detected_by_its_stored_head() {
        let dir = chat_dir("oldhead");
        let f = dir.join("proj").join("eee.jsonl");
        let old = ln("eee", "2026-09-01T10:00:00.000Z", "o", "claude-opus-5-5", 1, 1, 1, 1);
        std::fs::write(&f, old.repeat(2)).unwrap();
        set_old(&f);
        let mut idx = ChatIndex::default();
        idx.update(&dir, now(), SECS);
        let key = f.to_string_lossy().to_string();
        assert!(idx.files[&key].head != 0 && idx.files[&key].hours.is_empty(), "stored without being parsed");
        // Replaced by another, longer file whose first lines are recent: read from 0.
        let r1 = ln("eee", "2026-11-22T10:00:00.000Z", "r1", "claude-opus-5-5", 10, 10, 10, 10);
        let r2 = ln("eee", "2026-11-22T10:01:00.000Z", "r2", "claude-opus-5-5", 20, 20, 20, 20);
        std::fs::write(&f, format!("{r1}{r2}{r1}")).unwrap();
        set_old(&f);
        assert!(std::fs::metadata(&f).unwrap().len() > idx.files[&key].offset);
        idx.update(&dir, now(), SECS);
        assert_eq!(idx.top(now(), 5)[0].tokens, 40 + 80, "both lines counted: the file was read from byte 0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_chats_a_small_growing_file_is_not_taken_for_a_replaced_one() {
        let dir = chat_dir("small");
        let f = dir.join("proj").join("fff.jsonl");
        let mini = |id: &str, out: u32| {
            format!("{{\"type\":\"assistant\",\"timestamp\":\"2026-11-22T10:00:00.000Z\",\"message\":{{\"id\":\"{id}\",\"model\":\"m\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":{out}}}}}}}\n")
        };
        let (l1, l2) = (mini("a", 1), mini("b", 1));
        assert!(l1.len() < 256);
        std::fs::write(&f, &l1).unwrap();
        let mut idx = ChatIndex::default();
        idx.update(&dir, now(), SECS);
        let key = f.to_string_lossy().to_string();
        assert_eq!(idx.files[&key].head, 0, "under 256 bytes: no fingerprint yet");
        assert_eq!(idx.top(now(), 5)[0].tokens, 2);
        // Grow past 256 bytes; the first line is also changed in place (same length), which a
        // re-read from byte 0 would show.
        let l1x = mini("a", 9);
        assert_eq!(l1x.len(), l1.len());
        std::fs::write(&f, format!("{l1x}{l2}{}", mini("c", 1))).unwrap();
        idx.update(&dir, now(), SECS);
        assert!(idx.files[&key].head != 0);
        assert_eq!(idx.top(now(), 5)[0].tokens, 2 + 2 + 2, "only the appended lines were read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real transcripts, read only: `cargo test --release real_top -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_top_chats_timing() {
        let root = crate::claude::projects_dir();
        let cache = std::env::temp_dir().join(format!("hive-top-real-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let t = std::time::Instant::now();
        let mut idx = ChatIndex::load(&cache);
        let (read, left) = idx.update(&root, crate::time::now(), std::time::Duration::from_secs(480));
        let first = t.elapsed();
        idx.save(&cache);
        let size = std::fs::metadata(&cache).map_or(0, |m| m.len());
        let t = std::time::Instant::now();
        let mut again = ChatIndex::load(&cache);
        let loaded = t.elapsed();
        let tw = std::time::Instant::now();
        let all = walk_parallel(&root).found;
        let walked = (tw.elapsed(), all.len());
        let t2 = std::time::Instant::now();
        let (read2, left2) = again.update(&root, crate::time::now(), std::time::Duration::from_secs(480));
        let second = t2.elapsed();
        println!("TIMING first: {first:?} read {read} left {left}; cache {size} bytes, load {loaded:?}; second: {second:?} read {read2} left {left2}; walk alone {:?} over {} files", walked.0, walked.1);
        for (i, c) in again.top(crate::time::now(), 10).iter().enumerate() {
            println!("TOP {} tokens {} context {} mix {:?} past300k {}", i + 1, c.tokens, c.context, c.mix, c.past_handoff());
        }
        let _ = std::fs::remove_file(&cache);
    }
}

/// Card 141: files that only grow are read from where the last read stopped.
#[cfg(test)]
mod grow_tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    fn scratch(tag: &str) -> PathBuf {
        let base = std::env::var_os("HIVE_SCRATCH").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("hive-grow-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn claude_line(out: u64, id: u32, ts: &str, session: &str) -> String {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"sessionId\":\"{session}\",\"cwd\":\"F:\\\\dev\\\\proj\",\"requestId\":\"r{id}\",\"message\":{{\"id\":\"m{id}\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":2,\"output_tokens\":{out},\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":50}}}}}}\n"
        )
    }

    /// Replies with streamed copies spread over other lines, in two hours, and an id-less pair.
    fn claude_text(session: &str) -> String {
        let mut t = String::new();
        t.push_str("{\"type\":\"user\",\"message\":{\"content\":\"x\"}}\n");
        for i in 0..6u32 {
            let ts = if i < 3 { "2026-10-15T16:12:07.369Z" } else { "2026-10-15T18:12:07.369Z" };
            t.push_str(&claude_line(3 + i as u64, i, ts, session));
            t.push_str("{\"type\":\"user\",\"message\":{\"content\":\"y\"}}\n");
            t.push_str(&claude_line(9 + i as u64, i, ts, session));
            t.push_str(&claude_line(7, i, ts, session));
            if i % 2 == 0 {
                t.push_str(&claude_line(1 + i as u64, i + 100, ts, session));
            }
        }
        // two lines with no ids at all: they share one slot
        for out in [4u64, 8] {
            t.push_str(&claude_line(out, 0, "2026-10-15T18:12:07.369Z", session).replace("\"requestId\":\"r0\",", "").replace("\"id\":\"m0\",", ""));
        }
        t
    }

    fn codex_text() -> String {
        let rec = |ord: u64, id: &str, ts: &str| format!("{{\"timestamp\":\"{ts}\",\"ordinal\":{ord},\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"{id}\",\"usage\":{{\"input_tokens\":1000,\"cached_input_tokens\":800,\"output_tokens\":50}}}}}}\n");
        let ctx = |ord: u64, model: &str, cwd: &str| format!("{{\"timestamp\":\"2026-10-15T18:00:00Z\",\"ordinal\":{ord},\"type\":\"turn_context\",\"payload\":{{\"model\":\"{model}\",\"cwd\":\"{cwd}\"}}}}\n");
        let mut t = String::from("{\"timestamp\":\"2026-10-15T18:00:00Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{\"forked_from_ordinal_exclusive\":3}}\n");
        t.push_str(&rec(1, "copied", "2026-10-15T18:48:40.581Z"));
        t.push_str(&ctx(4, "gpt-6.1-sol", "F:\\\\dev\\\\one"));
        t.push_str(&rec(5, "a", "2026-10-15T18:48:40.581Z"));
        t.push_str("{\"timestamp\":\"2026-10-15T18:00:00Z\",\"type\":\"response_item\",\"payload\":{\"text\":\"filler\"}}\n");
        t.push_str(&rec(6, "a", "2026-10-15T18:48:40.581Z"));
        t.push_str(&rec(7, "b", "2026-10-15T19:48:40.581Z"));
        t.push_str(&ctx(8, "gpt-6.2-sol", "F:\\\\dev\\\\two"));
        t.push_str(&rec(9, "c", "2026-10-15T19:48:40.581Z"));
        t.push_str(&rec(10, "b", "2026-10-15T19:48:40.581Z"));
        t.push_str(&rec(11, "d", "2026-10-15T20:48:40.581Z"));
        t
    }

    fn kimi_text() -> String {
        let mut t = String::new();
        for i in 0..8u64 {
            t.push_str(&format!("{{\"type\":\"usage.record\",\"model\":\"kimi-code/k3.1-pro\",\"time\":{},\"usage\":{{\"inputOther\":{},\"output\":5,\"inputCacheRead\":7,\"inputCacheCreation\":1}}}}\n", 1_792_080_727_000u64 + i * 3_600_000, 10 + i));
            t.push_str("{\"type\":\"other\"}\n");
        }
        t
    }

    fn sorted(mut g: Vec<(Key, Tokens)>) -> Vec<(Key, Tokens)> {
        g.sort_by(|a, b| a.0.cmp(&b.0));
        g
    }

    fn fresh(src: &Source, p: &Path) -> Vec<(Key, Tokens)> {
        sorted(match src {
            Source::Claude => read_file(p),
            Source::Codex(a) => read_codex(p, a),
            Source::Kimi(a) => read_kimi(p, a),
            Source::Antigravity(_) => Vec::new(),
        })
    }

    fn indexed(idx: &Index) -> Vec<(Key, Tokens)> {
        // groups of one file can share a key only in different files, so merge by key
        let mut m: BTreeMap<Key, Tokens> = BTreeMap::new();
        for (k, t) in idx.groups() {
            m.entry(k.clone()).or_default().add(t);
        }
        m.into_iter().collect()
    }

    /// Index the prefix, append the rest, update; the result must equal one full read.
    fn grow_and_compare(src: &Source, dir: &Path, p: &Path, full: &[u8], cut: usize) {
        std::fs::write(p, &full[..cut]).unwrap();
        let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        let roots = [(dir.to_path_buf(), src.clone())];
        idx.update(&roots, &|_, _| {});
        let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(&full[cut..]).unwrap();
        drop(f);
        idx.update(&roots, &|_, _| {});
        assert_eq!(indexed(&idx), fresh(src, p), "cut at {cut} of {}", full.len());
    }

    fn cuts(text: &[u8]) -> Vec<usize> {
        let mut v = vec![0, 1, text.len() / 2, text.len()];
        for (i, b) in text.iter().enumerate() {
            if *b == b'\n' {
                v.push(i + 1);
                v.push(i + 2);
                v.push(i);
                v.push(i + 31);
            }
        }
        v.retain(|c| *c <= text.len());
        v.sort();
        v.dedup();
        v
    }

    #[test]
    fn claude_growth_equals_a_full_read_at_every_cut() {
        let dir = scratch("claude");
        let text = claude_text("S");
        let p = dir.join("S.jsonl");
        for cut in cuts(text.as_bytes()) {
            grow_and_compare(&Source::Claude, &dir, &p, text.as_bytes(), cut);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_helper_files_and_forked_copies_grow_the_same() {
        let dir = scratch("claude-sub");
        std::fs::create_dir_all(dir.join("subagents")).unwrap();
        // a helper file keeps lines of any session; a chat file skips other sessions' copies
        let mut text = claude_text("S");
        text.push_str(&claude_line(5, 900, "2026-10-15T18:12:07.369Z", "PARENT"));
        text.push_str(&claude_line(6, 901, "2026-10-15T18:12:07.369Z", "S"));
        for p in [dir.join("subagents").join("agent-1.jsonl"), dir.join("S.jsonl")] {
            for cut in cuts(text.as_bytes()) {
                grow_and_compare(&Source::Claude, &dir, &p, text.as_bytes(), cut);
            }
            let _ = std::fs::remove_file(&p);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_growth_equals_a_full_read_at_every_cut() {
        let dir = scratch("codex");
        let text = codex_text();
        let p = dir.join("rollout.jsonl");
        let src = Source::Codex("Codex".into());
        for cut in cuts(text.as_bytes()) {
            grow_and_compare(&src, &dir, &p, text.as_bytes(), cut);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reply_split_across_two_reads_counts_once() {
        let dir = scratch("split");
        let p = dir.join("S.jsonl");
        let (a, b) = (claude_line(5, 1, "2026-10-15T16:12:07.369Z", "S"), claude_line(9, 1, "2026-10-15T16:12:07.369Z", "S"));
        std::fs::write(&p, &a).unwrap();
        let (g1, r1) = read_file_from(&p, None, a.len() as u64);
        assert_eq!(g1[0].1.replies, 1);
        std::fs::write(&p, format!("{a}{b}")).unwrap();
        let prev = FileEntry { size: a.len() as u64, groups: g1, off: r1.off, head: r1.head, seam: r1.seam, tail: r1.tail, ..FileEntry::default() };
        let (g2, _) = read_file_from(&p, Some(&prev), (a.len() + b.len()) as u64);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(g2.len(), 1);
        assert_eq!((g2[0].1.replies, g2[0].1.output), (1, 9));
    }

    #[test]
    fn kimi_growth_equals_a_full_read() {
        let dir = scratch("kimi");
        let wire = dir.join("ws").join("session_1").join("agents").join("main").join("wire.jsonl");
        std::fs::create_dir_all(wire.parent().unwrap()).unwrap();
        let text = kimi_text();
        let src = Source::Kimi("Kimi Code".into());
        for cut in cuts(text.as_bytes()) {
            std::fs::write(&wire, &text.as_bytes()[..cut]).unwrap();
            let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
            let roots = [(dir.clone(), src.clone())];
            idx.update(&roots, &|_, _| {});
            let mut f = std::fs::OpenOptions::new().append(true).open(&wire).unwrap();
            f.write_all(&text.as_bytes()[cut..]).unwrap();
            drop(f);
            idx.update(&roots, &|_, _| {});
            assert_eq!(indexed(&idx), fresh(&src, &wire), "cut {cut}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A saved entry with a marker group that a full read would not produce: kept only if the
    /// read carried on from the saved state.
    fn marked(p: &Path, text: &str) -> (FileEntry, Key) {
        let (g, r) = read_file_from(p, None, text.len() as u64);
        let key = Key { day: 1, hour: 1, session: "marker".into(), model: "m".into(), project: "p".into(), fast: false };
        let mut groups = g;
        groups.push((key.clone(), Tokens { replies: 1, ..Tokens::default() }));
        (FileEntry { size: text.len() as u64, groups, off: r.off, head: r.head, seam: r.seam, tail: r.tail, ..FileEntry::default() }, key)
    }

    #[test]
    fn append_resumes_but_shrink_head_change_and_missing_stop_point_read_in_full() {
        let dir = scratch("modes");
        let p = dir.join("S.jsonl");
        let text = claude_text("S");
        let half = text[..text.len() / 2].rfind('\n').unwrap() + 1;
        std::fs::write(&p, &text[..half]).unwrap();
        let (entry, key) = marked(&p, &text[..half]);
        let has_marker = |g: &[(Key, Tokens)]| g.iter().any(|(k, _)| *k == key);
        // grew, same start: carried on
        std::fs::write(&p, &text).unwrap();
        assert!(has_marker(&read_file_from(&p, Some(&entry), text.len() as u64).0));
        // shrunk below the stop point: full read
        std::fs::write(&p, &text[..half / 2]).unwrap();
        assert!(!has_marker(&read_file_from(&p, Some(&entry), (half / 2) as u64).0));
        // longer, but the start differs: full read
        let other = text.replacen("\"type\":\"user\"", "\"type\":\"usr\"", 1);
        std::fs::write(&p, &other).unwrap();
        assert!(!has_marker(&read_file_from(&p, Some(&entry), other.len() as u64).0));
        // bytes just before the stop point rewritten: full read
        let mut edited = text.clone().into_bytes();
        edited[half - 5] = b'#';
        std::fs::write(&p, &edited).unwrap();
        assert!(!has_marker(&read_file_from(&p, Some(&entry), edited.len() as u64).0));
        // an entry from an older index has no stop point: full read
        std::fs::write(&p, &text).unwrap();
        let old = FileEntry { off: 0, head: 0, seam: 0, tail: Vec::new(), ..entry.clone() };
        assert!(!has_marker(&read_file_from(&p, Some(&old), text.len() as u64).0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_policy_throttles_the_big_rewrite() {
        // missing file, old file, or a lot of new data: save
        assert!(save_due(None, 0));
        assert!(save_due(Some(SAVE_EVERY_SECS), 0));
        assert!(save_due(Some(5), SAVE_AFTER_BYTES));
        // a fresh file and little new data: skip
        assert!(!save_due(Some(5), 10 << 20));
        assert!(!save_due(Some(SAVE_EVERY_SECS - 1), SAVE_AFTER_BYTES - 1));
        // through the real method: a fresh file is left alone, a missing one is written
        let dir = scratch("throttle");
        let f = dir.join("hive-stats.json");
        let idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        UNSAVED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(idx.save_throttled(&f, 1000));
        let first = std::fs::read(&f).unwrap();
        let mut bigger = idx.clone();
        bigger.files.insert("a".into(), FileEntry::default());
        assert!(!bigger.save_throttled(&f, 1000));
        assert_eq!(std::fs::read(&f).unwrap(), first);
        assert!(bigger.save_throttled(&f, SAVE_AFTER_BYTES));
        assert_ne!(std::fs::read(&f).unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn log_entry(i: u64) -> FileEntry {
        FileEntry { size: 1000 + i, mtime: 5 + i, off: 1000 + i, head: 7, seam: 9, ..FileEntry::default() }
    }

    fn same_entries(a: &Index, b: &Index) -> bool {
        a.files.len() == b.files.len() && a.files.iter().all(|(k, v)| b.files.get(k).is_some_and(|w| serde_json::to_string(v).unwrap() == serde_json::to_string(w).unwrap()))
    }

    /// Card 170: a save writes only the changed entries; a load gives the same entries back.
    #[test]
    fn index_log_appends_only_changes_and_round_trips() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("hive-idxlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("hive-stats.json");
        let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        for i in 0..3000 {
            idx.files.insert(format!("C:\\p\\{i}.jsonl"), log_entry(i));
        }
        let full = idx.save(&f);
        assert!(full > 100_000);
        assert_eq!(idx.save(&f), 0, "nothing changed: nothing written");
        idx.files.insert("C:\\p\\5.jsonl".into(), log_entry(99_999));
        idx.files.remove("C:\\p\\6.jsonl");
        idx.files.insert("C:\\new.jsonl".into(), log_entry(1));
        let small = idx.save(&f);
        assert!(small > 0 && small * 50 < full, "appended {small} of {full}");
        let back = Index::load(&f);
        assert!(same_entries(&idx, &back));
        // a loaded index carries on appending
        let mut back = back;
        back.files.insert("C:\\newer.jsonl".into(), log_entry(2));
        assert!(back.save(&f) < small * 2);
        assert!(same_entries(&back, &Index::load(&f)));
        // a file someone else changed is rewritten, not appended to
        std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b"{\"k\":\"x\",\"e\":null}\n").unwrap();
        back.files.insert("C:\\again.jsonl".into(), log_entry(3));
        assert!(back.save(&f) > full / 2);
        assert!(same_entries(&back, &Index::load(&f)));
        // a cut-off last line is ignored on load and healed by the next save
        std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(b"{\"k\":\"cut\",\"e\":{\"si").unwrap();
        let mut cut = Index::load(&f);
        assert!(same_entries(&back, &cut));
        cut.files.insert("C:\\heal.jsonl".into(), log_entry(4));
        cut.save(&f);
        assert!(same_entries(&cut, &Index::load(&f)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card 170: the old single-object file loads, is kept once as .bak, and migrates to the same entries.
    #[test]
    fn old_format_index_loads_and_migrates() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("hive-idxold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("hive-stats.json");
        let mut old = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        for i in 0..50 {
            old.files.insert(format!("C:\\p\\{i}.jsonl"), log_entry(i));
        }
        std::fs::File::create(&f).unwrap().write_all(&serde_json::to_vec(&old).unwrap()).unwrap();
        let old_bytes = std::fs::read(&f).unwrap();
        let loaded = Index::load(&f);
        assert!(same_entries(&old, &loaded));
        assert_eq!(std::fs::read(dir.join("hive-stats.json.bak")).unwrap(), old_bytes);
        loaded.save(&f);
        assert!(std::fs::read(&f).unwrap().starts_with(b"{\"hive_log\":1"));
        assert!(same_entries(&old, &Index::load(&f)));
        // the chat index too
        let c = dir.join("hive-ctx-index.json");
        let mut chats = ChatIndex { version: CHAT_VERSION, ..ChatIndex::default() };
        chats.files.insert("C:\\c\\a.jsonl".into(), ChatFile { size: 4, mtime: 5, offset: 4, head: 6, session: "s".into(), main: true, ctx: 9, ctx_at: 11, ..ChatFile::default() });
        std::fs::File::create(&c).unwrap().write_all(&serde_json::to_vec(&chats).unwrap()).unwrap();
        let cl = ChatIndex::load(&c);
        assert_eq!(serde_json::to_string(&cl.files).unwrap(), serde_json::to_string(&chats.files).unwrap());
        cl.save(&c);
        assert_eq!(serde_json::to_string(&ChatIndex::load(&c).files).unwrap(), serde_json::to_string(&chats.files).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card 170 (AC2, AC3): on a copy of the real files (HIVE_IDX_COPY=<dir with hive-stats.json etc.>) the old
    /// file and the migrated log hold the same entries, and the best-of-5 load times are printed. Run by hand.
    #[test]
    #[ignore]
    fn real_copy_migrates_with_identical_entries_and_timing() {
        fn dump<T: Serialize>(files: &HashMap<String, T>) -> String {
            let mut v: Vec<_> = files.iter().map(|(k, e)| format!("{k}{}", serde_json::to_string(e).unwrap())).collect();
            v.sort();
            v.join("\n")
        }
        fn best(f: &dyn Fn() -> (usize, String)) -> (u128, usize, String) {
            let mut r = (u128::MAX, 0, String::new());
            for _ in 0..3 {
                let t = std::time::Instant::now();
                let (n, s) = f();
                let ms = t.elapsed().as_millis();
                if ms < r.0 {
                    r = (ms, n, s);
                }
            }
            r
        }
        let Some(dir) = std::env::var_os("HIVE_IDX_COPY").map(PathBuf::from) else { return };
        for name in ["hive-stats.json", "hive-ctx-index.json"] {
            let f = dir.join(name);
            let old_size = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            let load = |p: &Path| -> (usize, String) {
                if name == "hive-stats.json" {
                    let i = Index::load(p);
                    (i.files.len(), String::new())
                } else {
                    let i = ChatIndex::load(p);
                    (i.files.len(), String::new())
                }
            };
            let full = |p: &Path| -> (usize, String) {
                if name == "hive-stats.json" {
                    let i = Index::load(p);
                    (i.files.len(), dump(&i.files))
                } else {
                    let i = ChatIndex::load(p);
                    (i.files.len(), dump(&i.files))
                }
            };
            let (old_ms, _, _) = best(&|| load(&f));
            let (n, before) = full(&f);
            let written = if name == "hive-stats.json" { Index::load(&f).save(&f) } else { ChatIndex::load(&f).save(&f) };
            let (new_ms, _, _) = best(&|| load(&f));
            let (n2, after) = full(&f);
            assert_eq!((n, &before), (n2, &after), "{name}: entries differ after migration");
            println!("IDX {name}: old {old_size} bytes load {old_ms} ms ({n} entries); migrated {} bytes (first save wrote {written}) load {new_ms} ms; identical", std::fs::metadata(&f).unwrap().len());
        }
    }

    #[test]
    fn chunks_cover_every_file_and_stay_bounded() {
        assert!(chunk_ends(&[], 1).is_empty());
        assert_eq!(chunk_ends(&[1, 2, 3], 1), vec![3]);
        let many = vec![1u64; CHUNK_FILES * 2 + 5];
        assert_eq!(chunk_ends(&many, 1), vec![CHUNK_FILES, CHUNK_FILES * 2, CHUNK_FILES * 2 + 5]);
        // a huge file stands alone; the next small ones form their own run
        let ends = chunk_ends(&[CHUNK_BYTES * 2, 10, 10], 1);
        assert_eq!(ends, vec![1, 3]);
        // with several threads the huge ones share a run
        assert_eq!(chunk_ends(&[CHUNK_BYTES * 2, CHUNK_BYTES * 2, CHUNK_BYTES * 2, 10], 2), vec![2, 4]);
    }

    #[test]
    fn checkpoint_runs_between_pieces_and_every_file_is_read() {
        let dir = scratch("chunks");
        let n = CHUNK_FILES + 3;
        for i in 0..n {
            std::fs::write(dir.join(format!("s{i}.jsonl")), "{}\n").unwrap();
        }
        let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let read = idx.update_with_checkpoint(&[(dir.clone(), Source::Claude)], &|_, _| {}, false, &|i, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            seen.store(i.files.len(), std::sync::atomic::Ordering::Relaxed);
        }, &|| false);
        assert_eq!(read, n);
        assert_eq!(idx.files.len(), n);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), CHUNK_FILES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stopped_pass_keeps_what_it_read_and_the_next_one_reads_the_rest() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let dir = scratch("stopped");
        let n = 200;
        for i in 0..n {
            std::fs::write(dir.join(format!("s{i}.jsonl")), "{}\n").unwrap();
        }
        let roots = [(dir.clone(), Source::Claude)];
        let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
        let (asked, saves) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let read = idx.update_with_checkpoint(&roots, &|_, _| {}, false, &|_, _| _ = saves.fetch_add(1, Relaxed), &|| asked.fetch_add(1, Relaxed) >= 50);
        assert_eq!(read, 50);
        assert_eq!(idx.files.len(), 50);
        assert_eq!(saves.load(Relaxed), 0);
        assert_eq!(idx.update(&roots, &|_, _| {}), n - 50);
        assert_eq!(idx.files.len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_blocker_names_the_failed_check() {
        let dir = scratch("blocker");
        let p = dir.join("a.jsonl");
        let text: String = (0..400).map(|i| format!("{{\"type\":\"user\",\"n\":{i}}}\n")).collect();
        std::fs::write(&p, &text).unwrap();
        let mut f = std::fs::File::open(&p).unwrap();
        let off = text.len() as u64;
        let (head, seam) = fingerprints(&mut f, off);
        let prev = FileEntry { size: off, off, head, seam, ..Default::default() };
        assert_eq!(resume_blocker(&mut f, &prev, off + 10), None);
        assert_eq!(resume_blocker(&mut f, &prev, off - 1), Some("shrunk"));
        assert_eq!(resume_blocker(&mut f, &FileEntry::default(), off), Some("no stop point"));
        let bad_head = FileEntry { head: head ^ 1, ..prev.clone() };
        assert_eq!(resume_blocker(&mut f, &bad_head, off + 10), Some("head changed"));
        let bad_seam = FileEntry { seam: seam ^ 1, ..prev.clone() };
        assert_eq!(resume_blocker(&mut f, &bad_seam, off + 10), Some("seam changed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_versions() {
        let dir = scratch("version");
        let f = dir.join("hive-stats.json");
        let body = |v: u32| format!("{{\"version\":{v},\"files\":{{\"a\":{{\"size\":1,\"mtime\":2,\"groups\":[]}}}}}}");
        for (v, kept) in [(2u32, false), (3, true), (INDEX_VERSION, true), (5, false)] {
            std::fs::write(&f, body(v)).unwrap();
            let i = Index::load(&f);
            assert_eq!(!i.files.is_empty(), kept, "version {v}");
            assert_eq!(i.version, INDEX_VERSION);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- real data (ignored; run with --ignored --test-threads=1) ----

    /// Byte offsets for a cut near `frac` of the file: (after a newline, a few bytes into the next line).
    fn real_cuts(path: &Path, frac: f64) -> (u64, u64) {
        let size = std::fs::metadata(path).unwrap().len();
        let target = (size as f64 * frac) as u64;
        let mut f = std::fs::File::open(path).unwrap();
        f.seek(SeekFrom::Start(target)).unwrap();
        let mut b = vec![0u8; 1 << 20];
        let n = f.read(&mut b).unwrap();
        let nl = b[..n].iter().position(|c| *c == b'\n').map_or(target, |i| target + i as u64 + 1);
        (nl, (nl + 7).min(size))
    }

    /// HIVE_GROW_FILES = "claude|<path>;codex|<path>;..."; HIVE_SCRATCH = a folder on a fast drive.
    #[test]
    #[ignore]
    fn real_growth_equals_a_full_read() {
        let list = std::env::var("HIVE_GROW_FILES").expect("HIVE_GROW_FILES");
        for item in list.split(';').filter(|s| !s.is_empty()) {
            let (kind, path) = item.split_once('|').unwrap();
            let real = PathBuf::from(path);
            let src = if kind == "codex" { Source::Codex("Codex".into()) } else { Source::Claude };
            let size = std::fs::metadata(&real).unwrap().len();
            for (label, frac, mid) in [("line boundary", 0.6, false), ("mid-line", 0.85, true)] {
                let (nl, mid_cut) = real_cuts(&real, frac);
                let cut = if mid { mid_cut } else { nl };
                let dir = scratch("real");
                let parent = real.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let sub = if parent == "subagents" { dir.join("subagents") } else { dir.clone() };
                std::fs::create_dir_all(&sub).unwrap();
                let p = sub.join(real.file_name().unwrap());
                let mut src_f = std::fs::File::open(&real).unwrap();
                let mut out = std::fs::File::create(&p).unwrap();
                std::io::copy(&mut (&mut src_f).take(cut), &mut out).unwrap();
                drop(out);
                let mut idx = Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() };
                let roots = [(dir.clone(), src.clone())];
                let t = std::time::Instant::now();
                let b0 = BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
                idx.update(&roots, &|_, _| {});
                let b1 = BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
                let first = t.elapsed();
                let mut out = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                std::io::copy(&mut src_f, &mut out).unwrap();
                drop(out);
                let t = std::time::Instant::now();
                idx.update(&roots, &|_, _| {});
                let b2 = BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
                let second = t.elapsed();
                let t = std::time::Instant::now();
                let whole = fresh(&src, &p);
                let full = t.elapsed();
                let equal = indexed(&idx) == whole;
                println!("GROW {kind} size {size} cut {cut} ({label}) first_read {} B {} ms, resume_read {} B {} ms, full_read {} ms, equal {equal}, groups {}", b1 - b0, first.as_millis(), b2 - b1, second.as_millis(), full.as_millis(), whole.len());
                let _ = std::fs::remove_dir_all(&dir);
                assert!(equal, "{item} cut {cut}");
            }
        }
    }

    /// HIVE_BENCH_INDEX = an index file (a copy, never the real one); HIVE_NO_RESUME=1 reads every
    /// changed file from byte 0 (the old way); HIVE_BENCH_SAVE=1 saves it. Reads the real folders read-only.
    #[test]
    #[ignore]
    fn real_index_update_timing() {
        let file = PathBuf::from(std::env::var("HIVE_BENCH_INDEX").expect("HIVE_BENCH_INDEX"));
        NO_RESUME.store(std::env::var("HIVE_NO_RESUME").is_ok(), std::sync::atomic::Ordering::Relaxed);
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap();
        let roots = vec![
            (crate::claude::projects_dir(), Source::Claude),
            (home.join(".codex").join("sessions"), Source::Codex("Codex".into())),
            (home.join(".codex").join("archived_sessions"), Source::Codex("Codex".into())),
            (crate::kimi::sessions_root(), Source::Kimi("Kimi Code".into())),
        ];
        let t = std::time::Instant::now();
        let mut idx = Index::load(&file);
        let load = t.elapsed();
        let before = idx.files.len();
        let b0 = BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
        let t = std::time::Instant::now();
        let read = idx.update(&roots, &|_, _| {});
        let took = t.elapsed();
        let b1 = BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
        if std::env::var("HIVE_BENCH_SAVE").is_ok() {
            idx.save(&file);
        }
        println!("BENCH resume {} index_load {} ms, files before {before} after {}, read {read} files, {} bytes, update {} ms", !NO_RESUME.load(std::sync::atomic::Ordering::Relaxed), load.as_millis(), idx.files.len(), b1 - b0, took.as_millis());
    }

    /// HIVE_BENCH_INDEX = a saved index: the work between a click and the first drawn numbers
    /// (read the saved file, summarize the 30-day range with no account map).
    #[test]
    #[ignore]
    fn real_saved_index_open_timing() {
        let file = PathBuf::from(std::env::var("HIVE_BENCH_INDEX").expect("HIVE_BENCH_INDEX"));
        let t = std::time::Instant::now();
        let idx = Index::load(&file);
        let load = t.elapsed();
        let t = std::time::Instant::now();
        let s = summarize(&idx, &HashMap::new(), 20261101, &|_| true);
        let sum = t.elapsed();
        let _ = s;
        println!("OPEN files {} file_bytes {} load {} ms summarize {} ms", idx.files.len(), std::fs::metadata(&file).map_or(0, |m| m.len()), load.as_millis(), sum.as_millis());
    }
    #[test]
    fn workflow_helper_replies_count_and_cached_empty_entries_are_read_again() {
        let dir = std::env::temp_dir().join(format!("hive-stats-wf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run = dir.join("projects").join("p").join("PARENT").join("subagents").join("workflows").join("wf_1");
        std::fs::create_dir_all(&run).unwrap();
        let file = run.join("agent-abc.jsonl");
        std::fs::write(&file, concat!(r#"{"type":"assistant","timestamp":"2026-10-15T16:00:00.000Z","sessionId":"PARENT","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":5}}}"#, "\n")).unwrap();
        assert_eq!(read_file(&file).iter().map(|(_, t)| t.output).sum::<u64>(), 5);

        let roots = [(dir.join("projects"), Source::Claude)];
        let saved = dir.join("index.json");
        let mut idx = Index::load(&saved);
        idx.update(&roots, &|_, _| {});
        // What the old code saved: same size and time, no groups.
        for e in idx.files.values_mut() {
            e.groups.clear();
        }
        idx.save(&saved);
        let mut again = Index::load(&saved);
        assert!(again.files.is_empty());
        assert_eq!(again.update(&roots, &|_, _| {}), 1);
        assert!(again.files.values().all(|e| !e.groups.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checked_claude_prices_and_long_haiku() {
        let read = Tokens { read: 1_000_000, ..Tokens::default() };
        let out = Tokens { output: 1_000_000, ..Tokens::default() };
        for (model, r, o) in [
            ("claude-sonnet-5-5", 0.10, 10.0),
            ("claude-fable-5", 1.0, 50.0),
            ("claude-fable-5-20260601", 1.0, 50.0),
            ("claude-mythos-5", 1.0, 50.0),
            ("claude-fable-5-1", 0.25, 50.0),
            ("claude-fable-5-2", 0.20, 40.0),
            ("claude-mythos-5-2", 0.20, 40.0),
            ("claude-haiku-5-5", 0.01, 0.50),
            ("claude-haiku-5-5-20261001", 0.01, 0.50),
            ("claude-haiku-5-5:long", 0.05, 2.50),
            ("claude-haiku-5-5-20261001:long", 0.05, 2.50),
        ] {
            assert!((cost(model, false, &read).unwrap() - r).abs() < 1e-9, "{model} read");
            assert!((cost(model, false, &out).unwrap() - o).abs() < 1e-9, "{model} output");
        }
        assert_eq!(model_label("claude-haiku-5-5:long"), "Haiku 5.5 long");
        let line = |read: u64| format!(r#"{{"type":"assistant","timestamp":"2026-10-15T16:00:00.000Z","message":{{"model":"claude-haiku-5-5","usage":{{"input_tokens":1,"cache_read_input_tokens":{read},"output_tokens":1}}}}}}"#);
        assert_eq!(reply(line(99_999).as_bytes()).unwrap().1.model, "claude-haiku-5-5");
        assert_eq!(reply(line(100_000).as_bytes()).unwrap().1.model, "claude-haiku-5-5:long");
    }

    /// One zstd frame of stored (uncompressed) blocks, with the plain size in its header or not.
    fn zst_stored(text: &[u8], sized: bool) -> Vec<u8> {
        let mut v = vec![0x28, 0xb5, 0x2f, 0xfd, if sized { 0x80 } else { 0 }, 0x58];
        if sized {
            v.extend((text.len() as u32).to_le_bytes());
        }
        let parts: Vec<&[u8]> = text.chunks(100).collect();
        for (i, p) in parts.iter().enumerate() {
            let h = (p.len() as u32) << 3 | u32::from(i + 1 == parts.len());
            v.extend(&h.to_le_bytes()[..3]);
            v.extend(*p);
        }
        v
    }

    /// One zstd frame as a real encoder writes it.
    fn zst_packed(text: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(text, ruzstd::encoding::CompressionLevel::Fastest)
    }

    /// Two days old: quiet for long enough not to be still written.
    fn set_old(path: &Path) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    fn no_index() -> Index {
        Index { version: INDEX_VERSION, files: HashMap::new(), saved: Default::default() }
    }

    /// A Codex folder for `rollout.jsonl`, `rollout.jsonl.zst` or both, and what the full text counts to.
    struct Packed {
        dir: PathBuf,
        plain: PathBuf,
        zst: PathBuf,
        roots: [(PathBuf, Source); 1],
        want: Vec<(Key, Tokens)>,
    }

    fn packed(tag: &str) -> Packed {
        let dir = scratch(tag);
        let plain = dir.join("rollout.jsonl");
        std::fs::write(&plain, codex_text()).unwrap();
        let want = fresh(&Source::Codex("Codex".into()), &plain);
        assert!(!want.is_empty());
        std::fs::remove_file(&plain).unwrap();
        Packed { zst: dir.join("rollout.jsonl.zst"), roots: [(dir.clone(), Source::Codex("Codex".into()))], dir, plain, want }
    }

    fn pass(idx: &mut Index, p: &Packed) -> usize {
        idx.update(&p.roots, &|_, _| {})
    }

    #[test]
    fn zst_headers_give_the_plain_size() {
        let dir = scratch("zst-head");
        let f = dir.join("x.zst");
        let size = |b: &[u8]| {
            std::fs::write(&f, b).unwrap();
            zst_plain_size(&f)
        };
        assert_eq!(size(&zst_stored(&[b'x'; 1234], true)), Some(1234));
        assert_eq!(size(&zst_stored(b"x", false)), None);
        // two headers of real Codex files
        assert_eq!(size(&[0x28, 0xb5, 0x2f, 0xfd, 0xa0, 0x27, 0xac, 0x01, 0x00, 0xfd]), Some(0x1ac27));
        assert_eq!(size(&[0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x58, 0x4a, 0x0b, 0xad, 0x00, 0x8c]), Some(0xad0b4a));
        // one byte (single segment) and two bytes (which start at 256)
        assert_eq!(size(&[0x28, 0xb5, 0x2f, 0xfd, 0x20, 7]), Some(7));
        assert_eq!(size(&[0x28, 0xb5, 0x2f, 0xfd, 0x60, 1, 0]), Some(257));
        for bad in [&b""[..], b"{}\n", &[0x28, 0xb5, 0x2f, 0xfd], &[0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x58, 1]] {
            assert_eq!(size(bad), None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_indexed_rollout_that_is_compressed_keeps_its_totals_unread() {
        let p = packed("zst-keep");
        std::fs::write(&p.plain, codex_text()).unwrap();
        let mut idx = no_index();
        assert_eq!(pass(&mut idx, &p), 1);
        std::fs::remove_file(&p.plain).unwrap();
        // The right size in the header, then nonsense: it can only pass if it is not decoded.
        let mut bytes = zst_stored(codex_text().as_bytes(), true);
        bytes.truncate(10);
        bytes.extend([0xff; 50]);
        std::fs::write(&p.zst, bytes).unwrap();
        assert_eq!(pass(&mut idx, &p), 0);
        assert_eq!(indexed(&idx), p.want);
        // Another .zst, whose header may lack the size: decoded at most once, same totals.
        std::fs::write(&p.zst, zst_packed(codex_text().as_bytes())).unwrap();
        pass(&mut idx, &p);
        assert_eq!(indexed(&idx), p.want);
        assert_eq!(pass(&mut idx, &p), 0);
        // Gone for good: dropped.
        std::fs::remove_file(&p.zst).unwrap();
        pass(&mut idx, &p);
        assert_eq!(idx.files_len(), 0);
        let _ = std::fs::remove_dir_all(&p.dir);
    }

    #[test]
    fn a_never_seen_zst_counts_once_and_so_does_a_pair() {
        let p = packed("zst-new");
        let text = codex_text();
        let (a, b) = text.as_bytes().split_at(text.len() / 2);
        // several frames, with a skippable one between them
        let mut frames = zst_packed(a);
        frames.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]);
        frames.extend(zst_stored(b, true));
        for bytes in [zst_packed(text.as_bytes()), zst_stored(text.as_bytes(), true), zst_stored(text.as_bytes(), false), frames] {
            std::fs::write(&p.zst, bytes).unwrap();
            let mut idx = no_index();
            assert_eq!(pass(&mut idx, &p), 1);
            assert_eq!(indexed(&idx), p.want);
            assert_eq!(pass(&mut idx, &p), 0);
            // saved and loaded, it is still known
            let file = p.dir.join("hive-stats.json");
            let _ = std::fs::remove_file(&file);
            idx.save(&file);
            let mut idx = Index::load(&file);
            assert_eq!(pass(&mut idx, &p), 0);
            assert_eq!(indexed(&idx), p.want);
            // the plain file next to it (or back again) is the same session
            std::fs::write(&p.plain, &text).unwrap();
            pass(&mut idx, &p);
            assert_eq!(indexed(&idx), p.want);
            let mut both = no_index();
            assert_eq!(pass(&mut both, &p), 1);
            assert_eq!(indexed(&both), p.want);
            std::fs::remove_file(&p.plain).unwrap();
        }
        // Only Codex compresses: another source's .zst is not its transcript.
        assert_eq!(no_index().update(&[(p.dir.clone(), Source::Claude)], &|_, _| {}), 0);
        let _ = std::fs::remove_dir_all(&p.dir);
    }

    #[test]
    fn a_truncated_zst_is_retried_later() {
        let p = packed("zst-cut");
        for full in [zst_packed(codex_text().as_bytes()), zst_stored(codex_text().as_bytes(), true)] {
            for cut in [0, 3, 5, 12, full.len() / 2, full.len() - 1] {
                // New: maybe still being written, so nothing is recorded and every pass tries again.
                std::fs::write(&p.zst, &full[..cut]).unwrap();
                let mut idx = no_index();
                assert_eq!(pass(&mut idx, &p), 1);
                assert_eq!(idx.files_len(), 0, "cut at {cut}");
                assert_eq!(pass(&mut idx, &p), 1);
                std::fs::write(&p.zst, &full).unwrap();
                pass(&mut idx, &p);
                assert_eq!(indexed(&idx), p.want);
                // Old: read once, then left alone until it changes.
                std::fs::write(&p.zst, &full[..cut]).unwrap();
                set_old(&p.zst);
                let mut idx = no_index();
                assert_eq!(pass(&mut idx, &p), 1);
                assert_eq!(pass(&mut idx, &p), 0);
                std::fs::write(&p.zst, &full).unwrap();
                set_old(&p.zst);
                assert_eq!(pass(&mut idx, &p), 1);
                assert_eq!(indexed(&idx), p.want);
            }
        }
        // A damaged .zst takes nothing away from what the plain file gave.
        std::fs::remove_file(&p.zst).unwrap();
        std::fs::write(&p.plain, codex_text()).unwrap();
        let mut idx = no_index();
        pass(&mut idx, &p);
        std::fs::remove_file(&p.plain).unwrap();
        std::fs::write(&p.zst, &zst_packed(codex_text().as_bytes())[..40]).unwrap();
        pass(&mut idx, &p);
        assert_eq!(indexed(&idx), p.want);
        set_old(&p.zst);
        pass(&mut idx, &p);
        assert_eq!(indexed(&idx), p.want);
        assert_eq!(pass(&mut idx, &p), 0);
        let _ = std::fs::remove_dir_all(&p.dir);
    }

    #[test]
    fn a_partly_read_rollout_that_grew_and_was_compressed_is_complete() {
        let p = packed("zst-grown");
        let text = codex_text();
        for cut in cuts(text.as_bytes()) {
            for bytes in [zst_packed(text.as_bytes()), zst_stored(text.as_bytes(), true)] {
                std::fs::write(&p.plain, &text.as_bytes()[..cut]).unwrap();
                let mut idx = no_index();
                pass(&mut idx, &p);
                std::fs::remove_file(&p.plain).unwrap();
                std::fs::write(&p.zst, bytes).unwrap();
                pass(&mut idx, &p);
                assert_eq!(indexed(&idx), p.want, "cut at {cut}");
                assert_eq!(pass(&mut idx, &p), 0);
                std::fs::remove_file(&p.zst).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&p.dir);
    }

    #[test]
    fn lines_split_across_buffers_read_the_same_and_huge_ones_are_passed_over() {
        let text = b"short\n{\"keep\":1}\n\nskip this one\nlast without end";
        for cap in [1, 2, 7, 1000] {
            let mut got = Vec::new();
            let mut r = BufReader::with_capacity(cap, &text[..]);
            let end = each_line_if(&mut r, 10, |h| !h.starts_with(b"skip"), |l, at| got.push((l.to_vec(), at)));
            assert_eq!(got, vec![(b"short\n".to_vec(), 16), (b"{\"keep\":1}\n".to_vec(), 27), (b"\n".to_vec(), 28)]);
            assert_eq!(end, 42);
        }
        // A line over the limit is not handed on, and the one after it is.
        let long = std::io::repeat(b'x').take(MAX_LINE as u64 + 5);
        let mut r = BufReader::with_capacity(1 << 16, long.chain(&b"\nnext\n"[..]));
        let mut got = Vec::new();
        let end = each_line(&mut r, 0, |l, _| got.push(l.to_vec()));
        assert_eq!(got, vec![b"next\n".to_vec()]);
        assert_eq!(end, MAX_LINE as u64 + 11);
    }

    /// HIVE_ZST_DIR = a scratch folder for a throwaway index, HIVE_ZST_SUB = only these folders under Codex's home. Counts the real Codex sessions, read only, from
    /// nothing, and prints the last 30 days without and with the compressed ones, the time and peak memory.
    #[test]
    #[ignore]
    fn real_codex_zst_backfill() {
        let dir = PathBuf::from(std::env::var("HIVE_ZST_DIR").expect("HIVE_ZST_DIR"));
        let file = dir.join("zst-test-index.json");
        let _ = std::fs::remove_file(&file);
        let home = crate::codex::home(&crate::config::Config::default());
        let subs = std::env::var("HIVE_ZST_SUB").unwrap_or("sessions;archived_sessions".into());
        let roots: Vec<_> = subs.split(';').map(|s| (home.join(s), Source::Codex("Codex".into()))).collect();
        let day = local_day_secs(crate::time::now() - 29 * 86400).unwrap().0;
        let peak = || unsafe {
            use windows_sys::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
            let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32);
            m.PeakWorkingSetSize >> 20
        };
        let show = |what: &str, idx: &Index| {
            for (name, from) in [("30 days", day), ("all time", 0)] {
                let s = summarize(idx, &HashMap::new(), from, &|_| true);
                println!("ZST {what}, {name}: {} files, {} tokens, ${:.2}, unpriced {}", idx.files.len(), s.total.tokens.total(), s.total.cost, s.unpriced);
                if from > 0 {
                    for (m, a) in &s.by_model {
                        println!("ZST   {m}: {} tokens, ${:.2}", a.tokens.total(), a.cost);
                    }
                }
            }
        };
        let saves = std::sync::atomic::AtomicUsize::new(0);
        // HIVE_ZST_SECS: only a sample, that many seconds of it.
        let most = std::env::var("HIVE_ZST_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
        let t = std::time::Instant::now();
        let mut idx = Index::load(&file);
        let progress = |d: usize, n: usize| {
            if d % 500 == 0 || d == n {
                println!("ZST {d} of {n}, {} s, peak {} MB", t.elapsed().as_secs(), peak());
            }
        };
        let read = idx.update_with_checkpoint(&roots, &progress, false, &|i, _| {
            i.save(&file);
            saves.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }, &|| t.elapsed().as_secs() >= most);
        idx.save(&file);
        println!("ZST pass: {read} files, {} MB on disk, {} s, {} checkpoints, peak {} MB, index {} bytes", BYTES_READ.load(std::sync::atomic::Ordering::Relaxed) >> 20, t.elapsed().as_secs(), saves.load(std::sync::atomic::Ordering::Relaxed), peak(), std::fs::metadata(&file).unwrap().len());
        let plain = Index { files: idx.files.iter().filter(|(_, e)| e.zst.is_none()).map(|(k, e)| (k.clone(), e.clone())).collect(), ..no_index() };
        show("before (plain files only)", &plain);
        show("after", &idx);
        println!("ZST damaged {}", idx.files.values().filter(|e| e.zst.is_some() && e.size == 0).count());
        // Some of them by name, to check against another decoder.
        let mut some: Vec<_> = idx.files.iter().filter(|(_, e)| e.zst.is_some_and(|z| z.0 > 1 << 20)).collect();
        some.sort_by_key(|(k, _)| fnv(k.as_bytes()));
        for (k, e) in some.iter().take(12) {
            let mut t = Tokens::default();
            e.groups.iter().for_each(|(_, g)| t.add(g));
            println!("ZSTFILE|{k}|{}|{}|{}|{}|{}|{}", e.size, t.input, t.w5, t.read, t.output, t.replies);
        }
        let t = std::time::Instant::now();
        let mut again = Index::load(&file);
        let read = again.update(&roots, &|_, _| {});
        println!("ZST second pass: {read} files, {} ms", t.elapsed().as_millis());
    }
}
