//! Claude Code hooks, ported from the Python scripts in `~/.claude/hooks` (card 142).
//!
//! `Hive.exe --hook <name>` reads the hook's JSON from stdin and behaves like the script of the
//! same name: context-guard, quiet-tests (and its `--summarize` half), image-guard,
//! start-session-model, agent-type. A Python run cost 120 to 165 ms plus a console host; this
//! costs a few milliseconds and none, and the .py files stay as the reference.
//!
//! Parity notes (what differs on purpose):
//! - Garbage input (JSON that is not an object) made the scripts crash with a traceback and exit 1;
//!   here it exits 0 and prints nothing.
//! - Output ends in "\n"; Python's stdout on Windows wrote "\r\n". Claude parses JSON, so the
//!   difference is invisible.
//! - quiet-tests rewrites commands to call this exe instead of `python quiet_tests.py`.
//! - A timestamp without a time zone is read as UTC (Claude's transcripts always carry one).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use regex::Regex;

// ---------------------------------------------------------------------------------------------
// JSON the way Python's json module does it: objects keep insertion order, numbers keep their
// text, dumps uses ", " and ": " and escapes everything outside printable ASCII.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Obj(v) => v.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Python truthiness.
    fn truthy(&self) -> bool {
        match self {
            J::Null => false,
            J::Bool(b) => *b,
            J::Num(raw) => {
                if raw.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                    raw.trim_start_matches('-').bytes().any(|c| c != b'0')
                } else {
                    raw.parse::<f64>().map_or(true, |f| f != 0.0)
                }
            }
            J::Str(s) => !s.is_empty(),
            J::Arr(v) => !v.is_empty(),
            J::Obj(v) => !v.is_empty(),
        }
    }

    fn as_str(&self) -> Option<&str> {
        if let J::Str(s) = self {
            Some(s)
        } else {
            None
        }
    }

    fn s(text: &str) -> J {
        J::Str(text.to_string())
    }
}

/// `x.get(key)` that is None when missing, JSON null or any other falsy value (Python's `or`).
fn truthy_get<'a>(j: &'a J, key: &str) -> Option<&'a J> {
    j.get(key).filter(|v| v.truthy())
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

pub fn parse(text: &str) -> Option<J> {
    let mut p = Parser { b: text.as_bytes(), i: 0, depth: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i == p.b.len() {
        Some(v)
    } else {
        None
    }
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn lit(&mut self, s: &str) -> bool {
        if self.b[self.i..].starts_with(s.as_bytes()) {
            self.i += s.len();
            true
        } else {
            false
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Option<J> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
            if self.lit("Infinity") {
                return Some(J::Num("-Infinity".into()));
            }
        }
        match self.peek()? {
            b'0' => self.i += 1,
            b'1'..=b'9' => {
                self.digits();
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            let save = self.i;
            self.i += 1;
            if self.digits() == 0 {
                self.i = save;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let save = self.i;
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                self.i = save;
            }
        }
        Some(J::Num(String::from_utf8_lossy(&self.b[start..self.i]).into_owned()))
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.b.get(self.i..self.i + 4)?;
        let s = std::str::from_utf8(h).ok()?;
        if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        self.i += 4;
        u32::from_str_radix(s, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.i += 1; // opening quote
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = self.peek()?;
            match c {
                b'"' => {
                    self.i += 1;
                    return String::from_utf8(out).ok();
                }
                b'\\' => {
                    self.i += 1;
                    let e = self.peek()?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) && self.b[self.i..].starts_with(b"\\u") {
                                let save = self.i;
                                self.i += 2;
                                match self.hex4() {
                                    Some(lo) if (0xDC00..0xE000).contains(&lo) => 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00),
                                    _ => {
                                        self.i = save;
                                        0xFFFD
                                    }
                                }
                            } else {
                                hi
                            };
                            char::from_u32(cp).unwrap_or('\u{FFFD}')
                        }
                        _ => return None,
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                0..=0x1f => return None,
                _ => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn value(&mut self) -> Option<J> {
        if self.depth > 400 {
            return None;
        }
        match self.peek()? {
            b'"' => self.string().map(J::Str),
            b'{' => {
                self.i += 1;
                self.depth += 1;
                let mut v: Vec<(String, J)> = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    self.depth -= 1;
                    return Some(J::Obj(v));
                }
                loop {
                    self.ws();
                    if self.peek() != Some(b'"') {
                        return None;
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.peek() != Some(b':') {
                        return None;
                    }
                    self.i += 1;
                    self.ws();
                    let val = self.value()?;
                    match v.iter_mut().find(|(a, _)| *a == k) {
                        Some(e) => e.1 = val,
                        None => v.push((k, val)),
                    }
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
                self.depth -= 1;
                Some(J::Obj(v))
            }
            b'[' => {
                self.i += 1;
                self.depth += 1;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    self.depth -= 1;
                    return Some(J::Arr(v));
                }
                loop {
                    self.ws();
                    v.push(self.value()?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
                self.depth -= 1;
                Some(J::Arr(v))
            }
            b'n' => self.lit("null").then_some(J::Null),
            b't' => self.lit("true").then_some(J::Bool(true)),
            b'f' => self.lit("false").then_some(J::Bool(false)),
            b'N' => self.lit("NaN").then(|| J::Num("NaN".into())),
            b'I' => self.lit("Infinity").then(|| J::Num("Infinity".into())),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }
}

/// Python's repr of a float.
fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Infinity".into() } else { "Infinity".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let sign = if f < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = exp as usize + 1;
            let mut d = digits.clone();
            while d.len() < int_len {
                d.push('0');
            }
            let (i, frac) = d.split_at(int_len);
            format!("{sign}{i}.{}", if frac.is_empty() { "0" } else { frac })
        } else {
            format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let m = if rest.is_empty() { first.to_string() } else { format!("{first}.{rest}") };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

fn dump_num(raw: &str) -> String {
    if raw == "NaN" || raw == "Infinity" || raw == "-Infinity" {
        return raw.into();
    }
    if raw.trim_start_matches('-').bytes().all(|c| c.is_ascii_digit()) {
        let t = raw.trim_start_matches('-');
        if t.bytes().all(|c| c == b'0') {
            return "0".into();
        }
        return raw.into();
    }
    py_float(raw.parse::<f64>().unwrap_or(0.0))
}

fn dump_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
        }
    }
    out.push('"');
}

pub fn dumps(j: &J) -> String {
    let mut out = String::new();
    dump(j, &mut out);
    out
}

fn dump(j: &J, out: &mut String) {
    match j {
        J::Null => out.push_str("null"),
        J::Bool(true) => out.push_str("true"),
        J::Bool(false) => out.push_str("false"),
        J::Num(raw) => out.push_str(&dump_num(raw)),
        J::Str(s) => dump_str(s, out),
        J::Arr(v) => {
            out.push('[');
            for (i, x) in v.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump(x, out);
            }
            out.push(']');
        }
        J::Obj(v) => {
            out.push('{');
            for (i, (k, x)) in v.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_str(k, out);
                out.push_str(": ");
                dump(x, out);
            }
            out.push('}');
        }
    }
}

fn obj(pairs: Vec<(&str, J)>) -> J {
    J::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn hook_output(event_name: &str, extra: Vec<(&str, J)>) -> J {
    let mut inner = vec![("hookEventName", J::s(event_name))];
    inner.extend(extra);
    obj(vec![("hookSpecificOutput", obj(inner))])
}

fn emit(j: &J) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{}", dumps(j));
    let _ = o.flush();
}

// ---------------------------------------------------------------------------------------------
// Python string and path helpers.
// ---------------------------------------------------------------------------------------------

/// `str.isspace()` for one character.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// `str.splitlines()`.
fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let is_break = matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}');
        if !is_break {
            continue;
        }
        out.push(&s[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(j, '\n')) = it.peek() {
                it.next();
                end = j + 1;
            }
        }
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `bytes.decode("utf-8", "ignore")`.
fn decode_ignore(mut b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let (good, rest) = b.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(good).unwrap_or(""));
                let skip = e.error_len().unwrap_or(rest.len());
                b = &rest[skip..];
            }
        }
    }
}

/// `bytes.decode("utf-8", "replace")`.
fn decode_replace(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const SEP: char = '\\';

/// ntpath.splitroot: (drive, root, tail).
fn nt_splitroot(p: &str) -> (String, String, String) {
    let norm: String = p.replace('/', "\\");
    let nb: Vec<char> = norm.chars().collect();
    let orig: Vec<char> = p.chars().collect();
    let take = |a: usize, b: usize| -> String { orig[a.min(orig.len())..b.min(orig.len())].iter().collect() };
    if nb.first() == Some(&SEP) {
        if nb.get(1) == Some(&SEP) {
            let Some(i) = nb[2..].iter().position(|c| *c == SEP).map(|i| i + 2) else {
                return (p.to_string(), String::new(), String::new());
            };
            let Some(j) = nb[i + 1..].iter().position(|c| *c == SEP).map(|j| j + i + 1) else {
                return (p.to_string(), String::new(), String::new());
            };
            return (take(0, j), take(j, j + 1), take(j + 1, orig.len()));
        }
        return (String::new(), take(0, 1), take(1, orig.len()));
    }
    if nb.get(1) == Some(&':') {
        if nb.get(2) == Some(&SEP) {
            return (take(0, 2), take(2, 3), take(3, orig.len()));
        }
        return (take(0, 2), String::new(), take(2, orig.len()));
    }
    (String::new(), String::new(), p.to_string())
}

fn nt_isabs(s: &str) -> bool {
    let head: Vec<char> = s.chars().take(3).map(|c| if c == '/' { SEP } else { c }).collect();
    (head.get(1) == Some(&':') && head.get(2) == Some(&SEP)) || (head.first() == Some(&SEP) && head.get(1) == Some(&SEP))
}

fn nt_join(a: &str, b: &str) -> String {
    let (mut rd, mut rr, mut rp) = nt_splitroot(a);
    let (pd, pr, pp) = nt_splitroot(b);
    if !pr.is_empty() {
        if !pd.is_empty() || rd.is_empty() {
            rd = pd;
        }
        rr = pr;
        rp = pp;
    } else {
        if !pd.is_empty() && pd != rd {
            if pd.to_lowercase() != rd.to_lowercase() {
                return b.to_string();
            }
            rd = pd;
        }
        if !rp.is_empty() && !rp.ends_with(['\\', '/']) {
            rp.push(SEP);
        }
        rp.push_str(&pp);
    }
    if !rp.is_empty() && rr.is_empty() && !rd.is_empty() && !rd.ends_with([':', '\\', '/']) {
        return format!("{rd}{SEP}{rp}");
    }
    format!("{rd}{rr}{rp}")
}

fn nt_normpath(p: &str) -> String {
    let (drive, root, tail) = nt_splitroot(&p.replace('/', "\\"));
    let mut out: Vec<&str> = Vec::new();
    for comp in tail.split(SEP) {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." {
            out.push(comp);
        } else if out.last().is_some_and(|l| *l != "..") {
            out.pop();
        } else if root.is_empty() {
            out.push(comp);
        }
    }
    let joined = format!("{drive}{root}{}", out.join("\\"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

fn nt_normcase(p: &str) -> String {
    p.replace('/', "\\").to_lowercase()
}

/// ntpath.splitext.
fn nt_splitext(p: &str) -> (&str, &str) {
    let sep = p.rfind(['\\', '/']);
    let Some(dot) = p.rfind('.') else { return (p, "") };
    if sep.is_some_and(|s| dot < s) {
        return (p, "");
    }
    let start = sep.map_or(0, |s| s + 1);
    if p[start..dot].chars().any(|c| c != '.') {
        (&p[..dot], &p[dot..])
    } else {
        (p, "")
    }
}

fn is_file(p: &str) -> bool {
    !p.is_empty() && std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Longest wait for a hook's stdin, and the longest a hook process may live. Past either, a hook
/// gives up quietly (exit 0, no output; exit 2 would block Claude Code). Both must end before
/// Claude's own limit in settings.json (prompt-hook 5 s, post-tool and trim-hook 10 s, the
/// PreToolUse hooks 15 s), which also counts the time Windows takes to start the process.
pub const STDIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
pub const PROCESS_DEADLINE: std::time::Duration = std::time::Duration::from_secs(6);

/// The longest `--hook <args>` may live.
fn deadline_for(args: &[String]) -> std::time::Duration {
    let secs = match args.first().map(String::as_str) {
        Some("prompt-hook") => 3,
        // Not a hook: it prints the result of a finished test run, whatever its log's size.
        Some("quiet-tests") if args.len() > 1 => 20,
        // rtk alone may take 3 s.
        Some("quiet-tests" | "image-guard" | "start-session-model" | "agent-type") => 10,
        _ => return PROCESS_DEADLINE,
    };
    std::time::Duration::from_secs(secs)
}

/// Read `r` to its end on a helper thread; empty when it does not finish within `deadline`.
pub fn read_bounded<R: Read + Send + 'static>(r: R, deadline: std::time::Duration) -> Vec<u8> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.take(64 * 1024 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx.recv_timeout(deadline).unwrap_or_default()
}

/// After `after`, end this process with exit 0 and no output.
pub fn arm_watchdog(after: std::time::Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        std::process::exit(0);
    });
}

fn read_stdin() -> Vec<u8> {
    read_bounded(std::io::stdin(), STDIN_DEADLINE)
}

/// `json.load(sys.stdin)`: Some only for a JSON object.
fn stdin_event() -> Option<J> {
    let text = decode_replace(&read_stdin());
    parse(&text).filter(|j| matches!(j, J::Obj(_)))
}

fn temp_dir() -> PathBuf {
    for k in ["TMPDIR", "TEMP", "TMP"] {
        if let Ok(v) = std::env::var(k) {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    if let Ok(v) = std::env::var("LOCALAPPDATA") {
        if !v.is_empty() {
            return PathBuf::from(v).join("Temp");
        }
    }
    std::env::temp_dir()
}

// ---------------------------------------------------------------------------------------------
// context-guard (context_guard.py)
// ---------------------------------------------------------------------------------------------

const LIMIT: i64 = 300_000;
const STEP: i64 = 50_000;
const TAIL_BYTES: u64 = 1_000_000;

/// Tokens in the newest main-chain usage line of the last `TAIL_BYTES`; None when that
/// stretch has no usage line (the caller then leaves its state alone).
fn context_tokens(path: &str) -> Option<i64> {
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.seek(SeekFrom::End(0)).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = decode_ignore(&buf);
    for line in splitlines(&text).into_iter().rev() {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Some(entry) = parse(line) else { continue };
        if !matches!(entry, J::Obj(_)) {
            continue;
        }
        if entry.get("isSidechain").is_some_and(|v| v.truthy()) {
            continue;
        }
        let usage = truthy_get(&entry, "message").and_then(|m| truthy_get(m, "usage"));
        if let Some(u) = usage {
            let n = |k: &str| match u.get(k) {
                Some(J::Num(raw)) => raw.parse::<i64>().unwrap_or_else(|_| raw.parse::<f64>().map_or(0, |f| f as i64)),
                _ => 0,
            };
            return Some(n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens"));
        }
    }
    None
}

/// A session id made safe for use as a file name.
fn safe_name(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(100).collect();
    if t.is_empty() { "unknown".into() } else { t }
}

fn context_guard() {
    let Some(event) = stdin_event() else { return };
    if let Some(note) = guard_note(&event) {
        emit(&hook_output(guard_event_name(&event), vec![("additionalContext", J::Str(note))]));
    }
}

fn guard_event_name(event: &J) -> &str {
    truthy_get(event, "hook_event_name").and_then(|v| v.as_str()).unwrap_or("PostToolUse")
}

#[cfg(test)]
thread_local! {
    /// Tests never read the real hive.json: they set this (default on, as the guard tests expect).
    static TEST_REMINDERS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(not(test))]
fn reminders_on() -> bool {
    crate::config::handoff_reminders_at(&crate::config_path())
}

#[cfg(test)]
fn reminders_on() -> bool {
    TEST_REMINDERS.with(|c| c.get())
}

/// The context-guard decision for one event: Some(note) when a warning is due (state file updated).
fn guard_note(event: &J) -> Option<String> {
    if event.get("agent_id").is_some_and(|v| v.truthy()) {
        return None;
    }
    // Off by default (Settings > Alerts > Handoff reminders): one small file read, and "off"
    // whenever hive.json cannot be read.
    if !reminders_on() {
        return None;
    }
    let path = truthy_get(event, "transcript_path").and_then(|v| v.as_str()).unwrap_or("");
    if !is_file(path) {
        return None;
    }
    let tokens = context_tokens(path)?;
    let state_dir = temp_dir().join("claude-context-guard");
    let session = truthy_get(event, "session_id").and_then(|v| v.as_str()).unwrap_or("unknown");
    let state = state_dir.join(format!("{}.txt", safe_name(session)));
    if tokens < LIMIT {
        let _ = std::fs::remove_file(&state);
        return None;
    }
    let step = (tokens - LIMIT) / STEP;
    if std::fs::create_dir_all(&state_dir).is_err() {
        return None;
    }
    if let Ok(text) = std::fs::read(&state) {
        let text = decode_replace(&text);
        let t = py_strip(&text);
        let seen = if t.is_empty() { Some(-1) } else { t.parse::<i64>().ok() };
        if seen.is_some_and(|s| s >= step) {
            return None;
        }
    }
    if std::fs::write(&state, step.to_string()).is_err() {
        return None;
    }
    Some(format!(
        "Context is at {}k tokens; the user's limit is 300k. Finish the step in progress, then write a handoff with the handoff skill and tell the user to continue in a fresh chat. Start no new work in this chat unless the user says to keep going here.",
        tokens / 1000
    ))
}

type Note = Option<(String, String)>;

fn note_of(text: &str) -> Note {
    let e = parse(text).filter(|j| matches!(j, J::Obj(_)))?;
    guard_note(&e).map(|n| (guard_event_name(&e).to_string(), n))
}

/// `Hive.exe --post-tool`: context-guard plus trim-hook for one PostToolUse event, one process.
fn post_tool() {
    let text = decode_replace(&read_stdin());
    let trimmed = crate::trim::respond(&text, crate::trim::limit());
    if let Some(out) = merge_post(trimmed, note_of(&text)) {
        let _ = crate::fsutil::outln(&out);
    }
}

/// Trim's JSON output with the guard note added as `additionalContext`; either alone passes through as before.
pub fn merge_post(trimmed: Option<String>, note: Note) -> Option<String> {
    match (trimmed, note) {
        (t, None) => t,
        (None, Some((name, n))) => Some(dumps(&hook_output(&name, vec![("additionalContext", J::Str(n))]))),
        (Some(t), Some((_, n))) => {
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&t) else { return Some(t) };
            if let Some(h) = v.get_mut("hookSpecificOutput").and_then(|h| h.as_object_mut()) {
                h.insert("additionalContext".into(), serde_json::Value::String(n));
            }
            Some(v.to_string())
        }
    }
}

/// `Hive.exe --prompt-hook`: `--memory prompt` plus context-guard for UserPromptSubmit, one process.
fn prompt_hook() {
    let text = decode_replace(&read_stdin());
    let input = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
    let mem = crate::memory::prompt_output(&input);
    if let Some(out) = merge_prompt(&mem, note_of(&text)) {
        let _ = crate::fsutil::out(&out);
    }
}

/// Memory text is plain context; a guard note joins it in one `additionalContext` JSON line.
pub fn merge_prompt(mem: &str, note: Note) -> Option<String> {
    match note {
        None => (!mem.is_empty()).then(|| mem.to_string()),
        Some((name, n)) => {
            let ctx = if mem.is_empty() { n } else { format!("{}\n{n}", mem.trim_end_matches('\n')) };
            Some(format!("{}\n", dumps(&hook_output(&name, vec![("additionalContext", J::Str(ctx))]))))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// start-session-model (start_session_model.py) and agent-type (agent_type.py)
// ---------------------------------------------------------------------------------------------

fn deny(reason: String) {
    emit(&hook_output(
        "PreToolUse",
        vec![("permissionDecision", J::s("deny")), ("permissionDecisionReason", J::Str(reason))],
    ));
}

const START_GUIDE: &str = "Pass `model` and `effort` for this chat (leaving them out copies yours, usually Opus high). Pick the cheapest that will do this task well:\n- claude-haiku-5-5, effort low: mechanical, easy-to-check work (lookups, renames, formatting, bulk edits, copying a known pattern).\n- claude-sonnet-5-6, effort medium: the default (normal coding, UI, tests, research, writing).\n- claude-sonnet-5-6, effort high: tricky but bounded work.\n- claude-opus-5-6, effort high: only architecture, unclear root-cause bugs, security, hard algorithms, coordinators, or a Sonnet attempt that failed on reasoning; say why in one line of the brief.\nThen call start_session again with both.";

fn start_session_model() {
    let Some(event) = stdin_event() else { return };
    let empty = J::Obj(vec![]);
    let args = truthy_get(&event, "tool_input").unwrap_or(&empty);
    if args.get("proposal_id").is_some_and(|v| v.truthy()) {
        return;
    }
    if args.get("context").and_then(|v| v.as_str()) == Some("fork") || args.get("target").and_then(|v| v.as_str()) == Some("cloud") {
        return;
    }
    if args.get("initiation").and_then(|v| v.as_str()) == Some("offer") && !args.get("prompt").is_some_and(|v| v.truthy()) {
        return;
    }
    let missing: Vec<&str> = ["model", "effort"].into_iter().filter(|k| !args.get(k).is_some_and(|v| v.truthy())).collect();
    if missing.is_empty() {
        return;
    }
    deny(format!("Missing {}. {}", missing.join(" and "), START_GUIDE));
}

const AGENT_GUIDE: &str = "Use subagent_type \"worker\" for work that needs only files, shell and the web (search, read, edit, write, tests, builds, research): it carries no connector tools, so it starts much smaller. If the task needs a connector, browser or app tool, or this chat has no \"worker\" type (chats started before it existed), call again with subagent_type \"general-purpose\" and put [general] in the description.";

fn agent_type() {
    let Some(event) = stdin_event() else { return };
    let empty = J::Obj(vec![]);
    let args = truthy_get(&event, "tool_input").unwrap_or(&empty);
    let kind = truthy_get(args, "subagent_type").and_then(|v| v.as_str()).unwrap_or("general-purpose");
    if py_strip(kind) != "general-purpose" {
        return;
    }
    let desc = truthy_get(args, "description").and_then(|v| v.as_str()).unwrap_or("");
    if desc.to_lowercase().contains("[general]") {
        return;
    }
    deny(AGENT_GUIDE.to_string());
}

// ---------------------------------------------------------------------------------------------
// image-guard (image_opened_guard.py)
// ---------------------------------------------------------------------------------------------

const IMAGE_EXTS: [&str; 6] = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];
const SLACK_SECONDS: f64 = 1.0;
const TRANSCRIPT_WINDOW: u64 = 48 * 1024 * 1024;

/// Comparable absolute path; accepts Git Bash /c/... and forward or back slashes.
fn norm_path(path: &str, cwd: &str) -> String {
    let mut p = py_strip(path).to_string();
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        p = format!("{}:/{}", b[1] as char, &p[3..]);
    }
    if !nt_isabs(&p) {
        let base = if cwd.is_empty() {
            std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            cwd.to_string()
        };
        p = nt_join(&base, &p);
    }
    nt_normcase(&nt_normpath(&p))
}

/// datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp() for the shapes Claude writes.
fn parse_ts(text: &str) -> Option<f64> {
    let t = text.replace('Z', "+00:00");
    let c: Vec<char> = t.chars().collect();
    let num = |a: usize, b: usize| -> Option<i64> {
        let s: String = c.get(a..b)?.iter().collect();
        if s.chars().all(|d| d.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    if c.get(4) != Some(&'-') || c.get(7) != Some(&'-') {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if !(1..=12).contains(&mo) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if d > mdays[(mo - 1) as usize] || y < 1 {
        return None;
    }
    let (mut h, mut mi, mut s, mut micro) = (0i64, 0i64, 0i64, 0i64);
    let mut offset = 0i64;
    let mut i = 10;
    if i < c.len() {
        i += 1; // any single separator character
        h = num(i, i + 2)?;
        i += 2;
        if c.get(i) == Some(&':') {
            mi = num(i + 1, i + 3)?;
            i += 3;
            if c.get(i) == Some(&':') {
                s = num(i + 1, i + 3)?;
                i += 3;
                if c.get(i) == Some(&'.') || c.get(i) == Some(&',') {
                    let st = i + 1;
                    let mut e = st;
                    while c.get(e).is_some_and(|x| x.is_ascii_digit()) {
                        e += 1;
                    }
                    if e == st {
                        return None;
                    }
                    let mut frac: String = c[st..e].iter().take(6).collect();
                    while frac.len() < 6 {
                        frac.push('0');
                    }
                    micro = frac.parse().ok()?;
                    i = e;
                }
            }
        }
        if h > 23 || mi > 59 || s > 59 {
            return None;
        }
        if i < c.len() {
            let sign = match c[i] {
                '+' => 1,
                '-' => -1,
                _ => return None,
            };
            let oh = num(i + 1, i + 3)?;
            let mut om = 0;
            let mut j = i + 3;
            if c.get(j) == Some(&':') {
                om = num(j + 1, j + 3)?;
                j += 3;
            } else if j + 2 <= c.len() && num(j, j + 2).is_some() {
                om = num(j, j + 2)?;
                j += 2;
            }
            if j != c.len() || oh > 23 || om > 59 {
                return None;
            }
            offset = sign * (oh * 3600 + om * 60);
        }
    }
    // Days since 1970-01-01 (proleptic Gregorian).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + s - offset;
    Some((secs * 1_000_000 + micro) as f64 / 1e6)
}

/// Latest successful Read time per file in one transcript. Err is any condition that made the
/// script raise (it then let the call through).
fn read_times(transcript: &str, cwd: &str) -> Result<(HashMap<String, f64>, bool), ()> {
    // Transcripts reach hundreds of MB: stream line by line, and only decode lines that can matter.
    let mut file = std::fs::File::open(transcript).map_err(|_| ())?;
    // Only the newest TRANSCRIPT_WINDOW bytes: the latest read of a file is what matters, and a
    // whole multi-hundred-MB transcript outran the 20 s watchdog (which then allowed silently).
    let size = file.metadata().map_err(|_| ())?.len();
    let truncated = size > TRANSCRIPT_WINDOW;
    if truncated {
        std::io::Seek::seek(&mut file, SeekFrom::Start(size - TRANSCRIPT_WINDOW)).map_err(|_| ())?;
    }
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    if truncated {
        let mut skip = Vec::new();
        let _ = std::io::BufRead::read_until(&mut reader, b'\n', &mut skip); // partial first line
    }
    let wanted = regex::bytes::Regex::new(r#""Read"|"tool_result""#).map_err(|_| ())?;
    let mut pending: HashMap<String, (String, f64)> = HashMap::new();
    let mut done: HashMap<String, f64> = HashMap::new();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match std::io::BufRead::read_until(&mut reader, b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return Err(()),
        }
        if !wanted.is_match(&buf) {
            continue;
        }
        let text = decode_ignore(&buf);
        for line in text.split('\r') {
            if !line.contains("\"Read\"") && !line.contains("\"tool_result\"") {
                continue;
            }
            let Some(entry) = parse(line) else { continue };
            let J::Obj(_) = &entry else { return Err(()) };
            let message = truthy_get(&entry, "message");
            let content = match message {
                Some(m @ J::Obj(_)) => m.get("content"),
                Some(_) => return Err(()),
                None => None,
            };
            let Some(J::Arr(blocks)) = content else { continue };
            for block in blocks {
                let J::Obj(_) = block else { continue };
                let kind = block.get("type").and_then(|v| v.as_str());
                if kind == Some("tool_use") && block.get("name").and_then(|v| v.as_str()) == Some("Read") {
                    let input = truthy_get(block, "input");
                    let path = match input {
                        Some(i @ J::Obj(_)) => i.get("file_path"),
                        Some(_) => return Err(()),
                        None => None,
                    };
                    if let Some(p) = path.filter(|p| p.truthy()) {
                        if let Some(ts) = truthy_get(&entry, "timestamp") {
                            let p = p.as_str().ok_or(())?;
                            let ts = parse_ts(ts.as_str().ok_or(())?).ok_or(())?;
                            let id = block.get("id").map(dumps).unwrap_or_else(|| "null".into());
                            pending.insert(id, (norm_path(p, cwd), ts));
                        }
                    }
                } else if kind == Some("tool_result") {
                    let id = block.get("tool_use_id").map(dumps).unwrap_or_else(|| "null".into());
                    if let Some((path, when)) = pending.remove(&id) {
                        if !block.get("is_error").is_some_and(|v| v.truthy()) {
                            let prev = done.get(&path).copied().unwrap_or(0.0);
                            done.insert(path, when.max(prev));
                        }
                    }
                }
            }
        }
    }
    Ok((done, truncated))
}

fn mtime(path: &str) -> Option<f64> {
    use std::time::UNIX_EPOCH;
    let d = std::fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(d.as_secs() as f64 + d.subsec_nanos() as f64 * 1e-9)
}

fn image_check(event: &J) -> Result<Option<(Vec<String>, Vec<String>)>, ()> {
    let tool_input = truthy_get(event, "tool_input");
    let files: Vec<J> = match tool_input {
        Some(t @ J::Obj(_)) => match truthy_get(t, "files") {
            Some(J::Arr(v)) => v.clone(),
            Some(_) => return Err(()),
            None => vec![],
        },
        Some(_) => return Err(()),
        None => vec![],
    };
    let cwd = match truthy_get(event, "cwd") {
        Some(J::Str(s)) => s.clone(),
        Some(_) => return Err(()),
        None => String::new(),
    };
    let mut images: Vec<(String, String)> = Vec::new();
    for f in &files {
        let f = f.as_str().ok_or(())?;
        let ext = nt_splitext(f).1.to_lowercase();
        if IMAGE_EXTS.contains(&ext.as_str()) {
            images.push((f.to_string(), norm_path(f, &cwd)));
        }
    }
    if images.is_empty() {
        return Ok(None);
    }
    let mut transcript = match truthy_get(event, "transcript_path") {
        Some(J::Str(s)) => s.clone(),
        Some(_) => return Err(()),
        None => String::new(),
    };
    if let Some(agent) = truthy_get(event, "agent_id") {
        let id = match agent {
            J::Str(s) => s.clone(),
            J::Num(n) => n.clone(),
            _ => return Err(()),
        };
        let base = nt_splitext(&transcript).0.to_string();
        let own = nt_join(&nt_join(&base, "subagents"), &format!("agent-{id}.jsonl"));
        if is_file(&own) {
            transcript = own;
        }
    }
    if !is_file(&transcript) {
        return Ok(None);
    }
    let (seen, truncated) = read_times(&transcript, &cwd)?;
    let (mut unopened, mut stale) = (Vec::new(), Vec::new());
    for (raw, path) in images {
        if !is_file(&path) {
            continue;
        }
        match seen.get(&path) {
            // Only the transcript's tail was read: an image not seen there may have been opened earlier.
            None if truncated => {}
            None => unopened.push(raw),
            Some(t) => {
                if mtime(&path).ok_or(())? > t + SLACK_SECONDS {
                    stale.push(raw);
                }
            }
        }
    }
    Ok(Some((unopened, stale)))
}

fn image_guard() {
    let Some(event) = stdin_event() else { return };
    let Ok(Some((unopened, stale))) = image_check(&event) else { return };
    if unopened.is_empty() && stale.is_empty() {
        return;
    }
    let mut detail = Vec::new();
    if !unopened.is_empty() {
        detail.push(format!("Not opened in this chat: {}.", unopened.join(", ")));
    }
    if !stale.is_empty() {
        detail.push(format!("Changed since you opened it: {}.", stale.join(", ")));
    }
    deny(format!(
        "Open each image with Read and check it shows what you are about to tell the user, then send it again. {}",
        detail.join(" ")
    ));
}

// ---------------------------------------------------------------------------------------------
// quiet-tests (quiet_tests.py)
// ---------------------------------------------------------------------------------------------

const KEEP_LOGS: usize = 30;
const CONTEXT_AFTER: usize = 4;
const MAX_FAIL_LINES: usize = 120;
const TAIL_PASS: usize = 5;
const TAIL_FAIL: usize = 15;
const RTK_PS_OK: &[&str] = &[
    "git", "gh", "cargo", "pytest", "ruff", "vitest", "jest", "npm", "npx", "pnpm", "bun", "bunx", "tsc", "lint", "prettier", "format",
    "playwright", "docker", "dotnet", "kubectl", "next", "prisma", "ctest",
];

fn test_cmd() -> Regex {
    Regex::new(concat!(
        r"(?:^|[;&\n(]\s*)(?:\w+=\S*\s+)*(?:",
        r"(?:\S*python[\d.]*(?:\.exe)?|py|uv\s+run(?:\s+python)?)\s+(?:-\S+\s+)*-m\s+pytest",
        r"|(?:uv\s+run\s+)?pytest",
        r"|cargo\s+(?:\+\S+\s+)?(?:test|nextest\s+run)",
        r"|(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?test",
        r"|(?:npx\s+|pnpm\s+(?:exec\s+)?)?vitest",
        r")\b"
    ))
    .expect("test regex")
}

fn fail_line() -> Regex {
    Regex::new(concat!(
        r"FAIL|ERROR|error(?:\[E\d+\])?:|panicked at|Traceback|AssertionError|Exception|",
        r"^E\s|^---- .+ ----$|^failures:|test result:|^\s*[×✗]|\d+ (?:failed|errors?)\b"
    ))
    .expect("fail regex")
}

fn pass_line() -> Regex {
    Regex::new(r"test result:|\d+ passed|Tests?\s+\d+|Test Files|Ran \d+ tests?|^OK\b|warning:").expect("pass regex")
}

/// `(?<!\|)\|(?!\|)|--format|--pretty|--name-only|--porcelain`
fn rtk_skip(cmd: &str) -> bool {
    if ["--format", "--pretty", "--name-only", "--porcelain"].iter().any(|s| cmd.contains(s)) {
        return true;
    }
    let b = cmd.as_bytes();
    (0..b.len()).any(|i| b[i] == b'|' && (i == 0 || b[i - 1] != b'|') && b.get(i + 1) != Some(&b'|'))
}

/// Command words rtk 1.1.0 to 1.4.0 can rewrite: its rules' first words and wrappers, its built-in
/// filters' first words (`match_command` in the exe), plus its own subcommand names that are also
/// real programs.
const RTK_WORDS: &[&str] = &[
    "git", "yadm", "gh", "glab", "cargo", "pnpm", "npm", "npx", "pnpx", "cat", "head", "tail", "grep", "rg", "ast-grep", "ls", "find", "tsc",
    "biome", "eslint", "lint", "prettier", "ng", "next", "jest", "vitest", "ctest", "playwright", "prisma", "docker", "kubectl", "oc", "tree",
    "diff", "curl", "wget", "mypy", "ruff", "sqlfluff", "pytest", "pip", "pip3", "uv", "go", "golangci-lint", "golangci", "sbt", "bundle", "rake",
    "rails", "rspec", "rubocop", "php", "phpunit", "phpstan", "pest", "paratest", "ecs", "pint", "aws", "psql", "bun", "bunx", "deno",
    "ansible-playbook", "brew", "composer", "df", "dotnet", "du", "fail2ban-client", "gcloud", "gradlew", "gradle", "hadolint", "helm",
    "iptables", "make", "markdownlint", "mix", "mvn", "mvnw", "mvnd", "ping", "pio", "poetry", "pre-commit", "ps", "pulumi", "quarto", "rsync",
    "shellcheck", "shopify", "sops", "swift", "systemctl", "terraform", "nix", "tofu", "trunk", "yamllint", "wc", "gt", "liquibase", "env",
    "format", "phpt", "rtk", "basedpyright", "g", "gcc", "java", "jira", "jj", "jq", "just", "mise", "nx", "ollama", "oxlint", "skopeo", "ssh",
    "stat", "task", "turbo", "ty", "xcodebuild",
];

/// The rtk.exe sizes the word list was checked against (1.1.0 and 1.4.0). Any other build is
/// asked every time until it has agreed with the list `RTK_AGREE` times in a row.
const RTK_CHECKED_SIZES: [u64; 2] = [18_172_928, 19_708_928];
const RTK_AGREE: u32 = 200;

/// What is known about one unchecked rtk build, in `hive-rtk-list.txt` next to the exe:
/// `<size> <times it agreed>` or `<size> bad`.
#[derive(Debug, PartialEq, Clone, Copy)]
enum RtkList {
    Trusted,
    Learning(u32),
    Bad,
}

fn rtk_list_state(size: u64, note: &str) -> RtkList {
    if RTK_CHECKED_SIZES.contains(&size) {
        return RtkList::Trusted;
    }
    let mut it = note.split_whitespace();
    if it.next().and_then(|s| s.parse::<u64>().ok()) != Some(size) {
        return RtkList::Learning(0); // another build's note
    }
    match it.next() {
        Some("bad") => RtkList::Bad,
        n => match n.and_then(|n| n.parse().ok()).unwrap_or(0) {
            n if n >= RTK_AGREE => RtkList::Trusted,
            n => RtkList::Learning(n),
        },
    }
}

fn rtk_list_file() -> PathBuf {
    crate::exe_dir().join("hive-rtk-list.txt")
}

fn rtk_size(rtk: &str) -> Option<u64> {
    std::fs::metadata(rtk).map(|m| m.len()).ok()
}

/// An unchecked rtk build answered a command the list says it never rewrites: count it.
fn rtk_learn(file: &Path, size: u64, rewrote: bool) {
    crate::fsutil::update_wait(file, std::time::Duration::from_millis(200), |old| {
        let old = old.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let RtkList::Learning(n) = rtk_list_state(size, &old) else { return None };
        if rewrote {
            crate::log(&format!("rtk build of {size} bytes rewrites a command missing from RTK_WORDS: asking it every time"));
            return Some(format!("{size} bad\n").into_bytes());
        }
        if n + 1 == RTK_AGREE {
            crate::log(&format!("rtk build of {size} bytes agreed with the word list {RTK_AGREE} times: trusting the list"));
        }
        Some(format!("{size} {}\n", n + 1).into_bytes())
    });
}

/// True when no word of the command is one rtk rewrites, so `rtk hook claude` would print
/// nothing: every word (split on anything but letters, digits, `_`, `-`) is checked, quoted or not.
fn rtk_unlisted(cmd: &str) -> bool {
    !cmd.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|w| !w.is_empty() && RTK_WORDS.iter().any(|k| k.eq_ignore_ascii_case(w)))
}

/// shutil.which("rtk") on Windows (without the current-directory rule), then the WinGet package.
/// The PATH scan costs 60 to 120 ms on this PC (one slow folder), so a hit is remembered next to
/// the exe, keyed on the environment that produced it and re-checked with one stat.
fn find_rtk() -> Option<String> {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let key = format!("{}\u{1}{}\u{1}{}", var("PATH"), var("PATHEXT"), var("LOCALAPPDATA"));
    let cache = crate::exe_dir().join("hive-rtk-path.txt");
    if let Ok(text) = std::fs::read_to_string(&cache) {
        let mut it = text.split('\n');
        if it.next() == Some(key.as_str()) {
            if let Some(p) = it.next().filter(|p| is_file(p)) {
                return Some(p.to_string());
            }
        }
    }
    let found = find_rtk_scan();
    if let Some(p) = &found {
        let _ = std::fs::write(&cache, format!("{key}\n{p}\n"));
    }
    found
}

fn find_rtk_scan() -> Option<String> {
    let pathext = std::env::var("PATHEXT").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC".into());
    let exts: Vec<&str> = pathext.split(';').filter(|e| !e.is_empty()).collect();
    let mut seen: Vec<String> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(';') {
            let dir = dir.trim_matches('"');
            if dir.is_empty() {
                continue;
            }
            let key = nt_normcase(dir);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            for e in &exts {
                let name = nt_join(dir, &format!("rtk{e}"));
                if is_file(&name) {
                    return Some(name);
                }
            }
        }
    }
    let local = std::env::var("LOCALAPPDATA").ok()?;
    let pk = Path::new(&local).join("Microsoft").join("WinGet").join("Packages");
    for e in std::fs::read_dir(pk).ok()?.flatten() {
        if e.file_name().to_string_lossy().to_lowercase().starts_with("rtk-ai.rtk_") {
            let exe = e.path().join("rtk.exe");
            if exe.is_file() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn dirname(p: &str) -> String {
    match p.rfind(['\\', '/']) {
        Some(i) => {
            let head = &p[..i];
            let trimmed = head.trim_end_matches(['\\', '/']);
            if trimmed.is_empty() || trimmed.ends_with(':') {
                p[..=i].to_string()
            } else {
                trimmed.to_string()
            }
        }
        None => String::new(),
    }
}

/// Run `rtk hook claude` with the event on stdin; None on any failure or after 3 seconds.
fn run_rtk(rtk: &str, event: &J) -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000; // DETACHED_PROCESS made rtk 5x slower (340 ms vs 65 ms)
    let mut child = Command::new(rtk)
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let input = dumps(event).into_bytes();
    let mut stdin = child.stdin.take()?;
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let reader = std::thread::spawn(move || {
        let mut o = Vec::new();
        let _ = stdout.read_to_end(&mut o);
        o
    });
    let drain = std::thread::spawn(move || {
        let mut e = Vec::new();
        let _ = stderr.read_to_end(&mut e);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let _ = writer.join();
    let out = reader.join().ok()?;
    let _ = drain.join();
    Some(decode_replace(&out))
}

fn rtk_rewrite(event: &J, tool: &str, cmd: &str, rtk: &Option<String>) -> Option<String> {
    let rtk = rtk.as_ref()?;
    if rtk_skip(cmd) {
        return None;
    }
    // Some(size) while an unchecked build still has to prove the list right.
    let mut learning = None;
    if rtk_unlisted(cmd) {
        let size = rtk_size(rtk)?;
        match rtk_list_state(size, &std::fs::read_to_string(rtk_list_file()).unwrap_or_default()) {
            RtkList::Trusted => return None,
            RtkList::Learning(_) => learning = Some(size),
            RtkList::Bad => {}
        }
    }
    let out = run_rtk(rtk, event)?;
    let out = py_strip(&out);
    if let Some(size) = learning {
        rtk_learn(&rtk_list_file(), size, !out.is_empty());
    }
    if out.is_empty() {
        return None;
    }
    let parsed = parse(out)?;
    let new = parsed.get("hookSpecificOutput")?.get("updatedInput")?.get("command")?.as_str()?.to_string();
    if new.is_empty() || new == cmd {
        return None;
    }
    let call = Regex::new(r"\brtk\s+(\S+)").ok()?;
    let subs: Vec<&str> = call.captures_iter(&new).filter_map(|c| c.get(1)).map(|m| m.as_str()).collect();
    if subs.contains(&"find") || (tool == "PowerShell" && !subs.iter().all(|s| RTK_PS_OK.contains(s))) {
        return None;
    }
    let folder = dirname(rtk);
    if tool == "PowerShell" {
        return Some(format!("$env:Path = '{folder};' + $env:Path\n{new}"));
    }
    let fwd = folder.replace('\\', "/");
    let posix = {
        let b = fwd.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            format!("/{}{}", (b[0] as char).to_ascii_lowercase(), &fwd[2..])
        } else {
            fwd
        }
    };
    Some(format!("export PATH=\"{posix}:$PATH\"\n{new}"))
}

fn log_dir() -> String {
    let base = std::env::var("TEMP").ok().unwrap_or_else(|| std::env::var("USERPROFILE").unwrap_or_default());
    let mut b = base.replace('/', "\\");
    while b.len() > 3 && b.ends_with('\\') {
        b.pop();
    }
    if b.ends_with('\\') {
        format!("{b}claude-test-logs")
    } else {
        format!("{b}\\claude-test-logs")
    }
}

fn rewrite(tool: &str, cmd: &str, log: &str) -> String {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "Hive.exe".into());
    if tool == "PowerShell" {
        let (log, exe) = (log.replace('\'', "''"), exe.replace('\'', "''"));
        return format!(
            "& {{\n{cmd}\n}} 2>&1 | ForEach-Object {{ \"$_\" }} | Out-File -FilePath '{log}' -Encoding utf8\n\
             $__qtEc = $LASTEXITCODE; if ($null -eq $__qtEc) {{ $__qtEc = 0 }}\n\
             & '{exe}' --hook quiet-tests --summarize '{log}' $__qtEc | Out-Host\n\
             exit $__qtEc"
        );
    }
    let q = |p: &str| p.replace('\\', "/").replace('\'', "'\\''");
    let (log, exe) = (q(log), q(&exe));
    format!("{{\n{cmd}\n}} >'{log}' 2>&1\n__qt_ec=$?\n'{exe}' --hook quiet-tests --summarize '{log}' $__qt_ec")
}

fn local_stamp() -> String {
    let t = crate::time::local(crate::time::now());
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn quiet_tests() {
    let bytes = read_stdin();
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&bytes);
    let Ok(text) = std::str::from_utf8(bytes) else { return };
    let Some(event) = parse(text).filter(|j| matches!(j, J::Obj(_))) else { return };
    let tool = event.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    let cmd = truthy_get(&event, "tool_input").and_then(|t| truthy_get(t, "command")).and_then(|c| c.as_str()).unwrap_or("");
    if (tool != "Bash" && tool != "PowerShell") || cmd.contains("full-output") {
        return;
    }
    let rtk = find_rtk();
    let new = match rtk_rewrite(&event, tool, cmd, &rtk) {
        Some(n) => n,
        None => {
            if cmd.contains('|') || cmd.replace("2>&1", "").contains('>') || !test_cmd().is_match(cmd) {
                return;
            }
            let dir = log_dir();
            if std::fs::create_dir_all(&dir).is_err() {
                return;
            }
            let mut logs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("log")))
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .collect();
            logs.sort_by_key(|l| l.0);
            let drop = logs.len().saturating_sub(KEEP_LOGS);
            for (t, p) in &logs[..drop] {
                // A log touched in the last hour may belong to a test still running.
                if t.elapsed().is_ok_and(|e| e.as_secs() > 3600) {
                    let _ = std::fs::remove_file(p);
                }
            }
            let log = format!("{dir}\\{}-{}.log", local_stamp(), std::process::id());
            rewrite(tool, cmd, &log)
        }
    };
    let mut input = match truthy_get(&event, "tool_input") {
        Some(J::Obj(v)) => v.clone(),
        _ => return,
    };
    match input.iter_mut().find(|(k, _)| k == "command") {
        Some(e) => e.1 = J::Str(new),
        None => input.push(("command".into(), J::Str(new))),
    }
    emit(&hook_output("PreToolUse", vec![("updatedInput", J::Obj(input))]));
}

fn summarize(log: &str, code: i32) -> ! {
    let bytes = match std::fs::read(log) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&bytes);
    let text = decode_replace(bytes);
    let lines = splitlines(&text);
    let mut shown: Vec<&str> = Vec::new();
    if code == 0 {
        let pass = pass_line();
        let hits: Vec<&str> = lines.iter().copied().filter(|l| pass.is_match(l)).collect();
        if !hits.is_empty() {
            shown = hits[hits.len().saturating_sub(20)..].to_vec();
        } else {
            let nonblank: Vec<&str> = lines.iter().copied().filter(|l| !l.chars().all(py_isspace)).collect();
            shown = nonblank[nonblank.len().saturating_sub(TAIL_PASS)..].to_vec();
        }
    } else {
        let fail = fail_line();
        let mut keep: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for (i, l) in lines.iter().enumerate() {
            if fail.is_match(l) {
                keep.extend(i..(i + CONTEXT_AFTER + 1).min(lines.len()));
            }
        }
        let picked: Vec<usize> = keep.into_iter().take(MAX_FAIL_LINES).collect();
        let idx: Vec<usize> = if !picked.is_empty() {
            let mut s: std::collections::BTreeSet<usize> = picked.into_iter().collect();
            s.extend(lines.len().saturating_sub(TAIL_FAIL)..lines.len());
            s.into_iter().collect()
        } else {
            (lines.len().saturating_sub(60)..lines.len()).collect()
        };
        let mut prev: Option<usize> = None;
        for i in idx {
            if prev.is_some_and(|p| i != p + 1) {
                shown.push("...");
            }
            shown.push(lines[i]);
            prev = Some(i);
        }
    }
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "[quiet-tests] exit={code}, {} lines, full log: {log}", lines.len());
    let _ = writeln!(o, "{}", shown.join("\n"));
    let _ = o.flush();
    drop(o);
    std::process::exit(code);
}

// ---------------------------------------------------------------------------------------------

/// `Hive.exe --hook <name> [args]`
pub fn cli(args: &[String]) {
    arm_watchdog(deadline_for(args));
    match args.first().map(String::as_str) {
        Some("context-guard") => context_guard(),
        Some("post-tool") => post_tool(),
        Some("prompt-hook") => prompt_hook(),
        Some("quiet-tests") => {
            if args.len() == 4 && args[1] == "--summarize" {
                match args[3].trim().parse::<i32>() {
                    Ok(code) => summarize(&args[2], code),
                    Err(_) => std::process::exit(1),
                }
            }
            quiet_tests();
        }
        Some("image-guard") => image_guard(),
        Some("start-session-model") => start_session_model(),
        Some("agent-type") => agent_type(),
        _ => {
            let mut e = std::io::stderr().lock();
            let _ = writeln!(e, "Hive --hook context-guard | quiet-tests | image-guard | start-session-model | agent-type");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Blocker;
    impl Read for Blocker {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(std::time::Duration::from_secs(30));
            Ok(0)
        }
    }

    #[test]
    fn blocked_stdin_gives_up_at_the_deadline() {
        let t = std::time::Instant::now();
        let v = read_bounded(Blocker, std::time::Duration::from_millis(200));
        assert!(v.is_empty());
        assert!(t.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn normal_stdin_is_read_whole() {
        let v = read_bounded(std::io::Cursor::new(b"{\"a\":1}".to_vec()), std::time::Duration::from_secs(5));
        assert_eq!(v, b"{\"a\":1}");
    }

    #[test]
    fn dumps_like_python() {
        let j = parse(r#"{"b": 1, "a": [1.0, 2e3, "é\n", null, true], "b": 2}"#).unwrap();
        assert_eq!(dumps(&j), r#"{"b": 2, "a": [1.0, 2000.0, "\u00e9\n", null, true]}"#.replace("\\n", "\\n"));
    }

    #[test]
    fn float_repr() {
        assert_eq!(py_float(1e21), "1e+21");
        assert_eq!(py_float(0.0001), "0.0001");
        assert_eq!(py_float(0.00001), "1e-05");
        assert_eq!(py_float(123456789012345680.0), "1.2345678901234568e+17");
        assert_eq!(py_float(-2.5), "-2.5");
    }

    #[test]
    fn splits_like_python() {
        assert_eq!(splitlines("a\r\nb\rc\n"), vec!["a", "b", "c"]);
        assert_eq!(splitlines("a\u{2028}b"), vec!["a", "b"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
    }

    #[test]
    fn paths() {
        assert_eq!(norm_path("/c/Users/X/a.png", ""), "c:\\users\\x\\a.png");
        assert_eq!(norm_path("a/../b.png", "C:\\Work"), "c:\\work\\b.png");
        assert_eq!(nt_splitext("C:\\a.b\\c").1, "");
        assert_eq!(nt_splitext("x.PNG").1, ".PNG");
    }

    #[test]
    fn timestamps() {
        assert_eq!(parse_ts("1970-01-01T00:00:01.500Z"), Some(1.5));
        assert_eq!(parse_ts("2026-12-03T10:00:00+01:00"), parse_ts("2026-12-03T09:00:00Z"));
        assert_eq!(parse_ts("nonsense"), None);
    }

    #[test]
    fn rtk_word_filter() {
        assert!(rtk_unlisted("echo hi") && rtk_unlisted("node a.js"));
        for c in ["git status", "cd x && ls", "just test", "jq . a", "g++ a.cc", "stat a", "java -jar spring.jar", "env A=1 turbo build"] {
            assert!(!rtk_unlisted(c), "{c}");
        }
    }

    #[test]
    fn a_new_rtk_build_earns_trust_and_loses_it() {
        assert_eq!(rtk_list_state(19_708_928, ""), RtkList::Trusted);
        assert_eq!(rtk_list_state(5, "4 200"), RtkList::Learning(0), "another build's count does not carry over");
        let f = std::env::temp_dir().join(format!("hive-189-rtk-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&f);
        let state = |size| rtk_list_state(size, &std::fs::read_to_string(&f).unwrap_or_default());
        rtk_learn(&f, 5, false);
        assert_eq!(state(5), RtkList::Learning(1));
        std::fs::write(&f, format!("5 {}", RTK_AGREE - 1)).unwrap();
        rtk_learn(&f, 5, false);
        assert_eq!(state(5), RtkList::Trusted);
        rtk_learn(&f, 6, true);
        assert_eq!(state(6), RtkList::Bad);
        rtk_learn(&f, 6, false);
        assert_eq!(state(6), RtkList::Bad);
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_file(format!("{}.lock", f.display()));
    }

    #[test]
    fn hooks_give_up_before_claude_does() {
        let d = |a: &[&str]| deadline_for(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).as_secs();
        assert!(d(&["prompt-hook"]) < 5 && d(&["post-tool"]) < 10 && PROCESS_DEADLINE.as_secs() < 10);
        for h in ["quiet-tests", "image-guard", "start-session-model", "agent-type"] {
            assert!(d(&[h]) < 15, "{h}");
        }
        assert_eq!(d(&["quiet-tests", "--summarize", "log", "0"]), 20);
        assert!(STDIN_DEADLINE.as_secs() < d(&["prompt-hook"]));
    }

    #[test]
    fn no_fresh_chat_note_reaches_claude_with_reminders_off() {
        TEST_REMINDERS.with(|c| c.set(false));
        for (i, name) in ["PostToolUse", "UserPromptSubmit"].iter().enumerate() {
            let e = dumps(&guard_event_at(420_000, &format!("none{i}"))).replace("PostToolUse", name);
            let note = note_of(&e);
            assert!(note.is_none(), "{name}");
            assert!(merge_post(None, note.clone()).is_none() && merge_prompt("", note).is_none(), "{name}");
        }
        TEST_REMINDERS.with(|c| c.set(true));
        assert!(note_of(&dumps(&guard_event_at(420_000, "none-on"))).is_some(), "the same event warns with reminders on");
    }

    #[test]
    fn rtk_skip_rules() {
        assert!(rtk_skip("a | b"));
        assert!(!rtk_skip("a || b"));
        assert!(rtk_skip("git log --format=x"));
    }

    #[test]
    fn context_tokens_is_none_without_a_usage_line_and_names_are_safe() {
        let dir = std::env::temp_dir().join(format!("hive-ctx-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("t.jsonl");
        std::fs::write(&f, "{\"type\":\"user\"}\n").unwrap();
        assert_eq!(context_tokens(f.to_str().unwrap()), None);
        std::fs::write(&f, "{\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":10}}}\n").unwrap();
        assert_eq!(context_tokens(f.to_str().unwrap()), Some(15));
        assert_eq!(safe_name(r"..\..\x/y"), "______x_y");
        assert_eq!(safe_name(""), "unknown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_test_command_escapes_single_quotes_in_paths() {
        let ps = rewrite("PowerShell", "cargo test", r"C:\o'brien\a.log");
        assert!(ps.contains(r"'C:\o''brien\a.log'"), "{ps}");
        let sh = rewrite("Bash", "cargo test", r"C:\o'brien\a.log");
        assert!(sh.contains(r"'C:/o'\''brien/a.log'"), "{sh}");
    }

    // ---- card 187: handoff reminders switch --------------------------------------------------

    fn guard_event_at(tokens: u64, tag: &str) -> J {
        let dir = std::env::temp_dir().join(format!("hive-187-{}-{tag}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tr = dir.join("t.jsonl");
        std::fs::write(&tr, format!("{{\"message\":{{\"usage\":{{\"input_tokens\":1000,\"cache_read_input_tokens\":{},\"cache_creation_input_tokens\":0}}}}}}\n", tokens - 1000)).unwrap();
        let e = serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {},
            "tool_response": "ok", "tool_use_id": "toolu_187", "session_id": format!("s187-{}-{tag}", std::process::id()),
            "transcript_path": tr.to_string_lossy()});
        parse(&e.to_string()).unwrap()
    }

    #[test]
    fn guard_note_follows_the_handoff_reminders_switch() {
        for (tokens, on_warns) in [(260_000u64, false), (310_000, true), (360_000, true)] {
            TEST_REMINDERS.with(|c| c.set(false));
            assert!(guard_note(&guard_event_at(tokens, &format!("off{tokens}"))).is_none(), "off at {tokens}");
            TEST_REMINDERS.with(|c| c.set(true));
            assert_eq!(guard_note(&guard_event_at(tokens, &format!("on{tokens}"))).is_some(), on_warns, "on at {tokens}");
        }
        TEST_REMINDERS.with(|c| c.set(true));
    }

    // ---- card 171: merged hooks -------------------------------------------------------------

    fn warn_event(tool: &str, resp: &str, tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("hive-171-{}-{tag}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tr = dir.join("t.jsonl");
        std::fs::write(&tr, "{\"message\":{\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":400000,\"cache_creation_input_tokens\":0}}}\n").unwrap();
        let e = serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": {},
            "tool_response": resp, "tool_use_id": "toolu_171", "session_id": format!("s171-{}-{tag}", std::process::id()),
            "transcript_path": tr.to_string_lossy()});
        e.to_string()
    }

    fn old_guard_output(text: &str) -> Option<String> {
        // What `--hook context-guard` prints for this event, byte for byte.
        let e = parse(text)?;
        guard_note(&e).map(|n| format!("{}\n", dumps(&hook_output(guard_event_name(&e), vec![("additionalContext", J::Str(n))]))))
    }

    fn big() -> String {
        (1..=800).map(|i| format!("line {i} {}", "x".repeat(40))).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn post_tool_merge_matches_old_pair() {
        for (tool, resp, tag) in [("Bash", big(), "big"), ("Bash", "ok".to_string(), "small"), ("mcp__x__y", big(), "mcp")] {
            let text = warn_event(tool, &resp, tag);
            let trimmed = crate::trim::respond(&text, 12000);
            // The guard state file is per session: the old guard run is a separate session id copy.
            let old_g = old_guard_output(&text.replace("s171-", "o171-"));
            let g = old_g.as_deref().map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap());
            let note = note_of(&text);
            let merged = merge_post(trimmed.clone(), note).unwrap();
            let m: serde_json::Value = serde_json::from_str(&merged).unwrap();
            assert_eq!(m["hookSpecificOutput"]["hookEventName"], "PostToolUse");
            assert_eq!(m["hookSpecificOutput"]["additionalContext"], g.as_ref().unwrap()["hookSpecificOutput"]["additionalContext"], "{tag}");
            match &trimmed {
                Some(t) => {
                    let t: serde_json::Value = serde_json::from_str(t).unwrap();
                    assert_eq!(m["hookSpecificOutput"]["updatedToolOutput"], t["hookSpecificOutput"]["updatedToolOutput"], "{tag}");
                }
                None => assert!(m["hookSpecificOutput"].get("updatedToolOutput").is_none(), "{tag}"),
            }
        }
    }

    #[test]
    fn post_tool_without_note_is_trim_output_unchanged_and_without_trim_is_guard_output() {
        let t = Some("{\"a\":1}".to_string());
        assert_eq!(merge_post(t.clone(), None), t);
        assert_eq!(merge_post(None, None), None);
        let g = merge_post(None, Some(("PostToolUse".into(), "n".into()))).unwrap();
        assert_eq!(format!("{g}\n"), format!("{}\n", dumps(&hook_output("PostToolUse", vec![("additionalContext", J::s("n"))]))));
    }

    #[test]
    fn prompt_merge_matches_old_pair() {
        // No warning: memory text exactly as `--memory prompt` printed it; empty prints nothing.
        assert_eq!(merge_prompt("mem line\n", None).as_deref(), Some("mem line\n"));
        assert_eq!(merge_prompt("", None), None);
        // Warning only: exactly the old guard line.
        let n = ("UserPromptSubmit".to_string(), "warn".to_string());
        assert_eq!(merge_prompt("", Some(n.clone())).unwrap(), format!("{}\n", dumps(&hook_output("UserPromptSubmit", vec![("additionalContext", J::s("warn"))]))));
        // Both: one JSON line carrying memory text then the note.
        let both = merge_prompt("mem line\n", Some(n)).unwrap();
        let v: serde_json::Value = serde_json::from_str(both.trim()).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "mem line\nwarn");
    }
}
