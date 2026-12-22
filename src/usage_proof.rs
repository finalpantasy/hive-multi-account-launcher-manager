//! "Is it used?": counts real tool calls that use Hive's features, from the chat transcripts.
//!
//! Only the command text of a Bash / PowerShell tool call (Claude) or a function_call /
//! custom_tool_call (Codex) counts, and only when the program is in command position. Heredoc
//! bodies, quoted arguments (echo, grep patterns), comments and the rules text never count.
//! Every tool call id counts once, because forked chats copy history.
//!
//! The scan is incremental like the token index: per file the byte after the last complete line,
//! the start fingerprint, and the small list of feature hits. Files untouched for 9 days are skipped.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const KEEP_DAYS: u64 = 8;
const VERSION: u32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Feature {
    MemSearch,
    NoteOpen,
    HiveCtx,
    Inbox,
    Turn,
    Dirscape,
    MemList,
    Trim,
}

pub const FEATURES: [Feature; 8] = [Feature::MemSearch, Feature::NoteOpen, Feature::HiveCtx, Feature::Inbox, Feature::Turn, Feature::Dirscape, Feature::MemList, Feature::Trim];

impl Feature {
    pub fn label(self) -> &'static str {
        match self {
            Feature::MemSearch => "Memory search",
            Feature::NoteOpen => "Memory notes opened",
            Feature::HiveCtx => "HiveContext commands",
            Feature::Inbox => "Hive inbox",
            Feature::Turn => "turn",
            Feature::Dirscape => "Dirscape",
            Feature::MemList => "Memory list at chat start",
            Feature::Trim => "Output trimming",
        }
    }
    pub fn automatic(self) -> bool {
        matches!(self, Feature::MemList | Feature::Trim)
    }
    fn idx(self) -> usize {
        FEATURES.iter().position(|f| *f == self).unwrap_or(0)
    }
}

// ---------------------------------------------------------------- shell text

pub struct Cmd {
    pub prog: String,
    pub args: Vec<String>,
    pub cwd: String,
}

/// Remove heredoc and here-string bodies (bash `<<EOF`, PowerShell `@' ... '@`).
fn strip_bodies(text: &str) -> String {
    let mut out = String::new();
    let mut end: Option<(String, bool)> = None; // (terminator, powershell style)
    for line in text.lines() {
        if let Some((term, ps)) = &end {
            let t = if *ps { line } else { line.trim() };
            if t.trim_end() == term.as_str() || (!*ps && line.trim_start_matches('\t').trim_end() == term.as_str()) {
                end = None;
            }
            continue;
        }
        let tl = line.trim_end();
        if tl.ends_with("@'") || tl.ends_with("@\"") {
            end = Some((if tl.ends_with("@'") { "'@" } else { "\"@" }.to_string(), true));
            out.push_str(&tl[..tl.len() - 2]);
            out.push('\n');
            continue;
        }
        if let Some(i) = line.find("<<") {
            let rest = &line[i + 2..];
            if !rest.starts_with('<') && !line[..i].ends_with('<') {
                let r = rest.trim_start_matches('-').trim_start();
                let r = r.trim_start_matches(['\'', '"', '\\']);
                let word: String = r.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                if !word.is_empty() {
                    end = Some((word, false));
                    out.push_str(&line[..i]);
                    out.push('\n');
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Split into command segments of tokens. Quotes group, `; | & ( ) { }` and newlines separate
/// commands, a `#` at the start of a word is a comment.
fn segments(text: &str) -> Vec<Vec<String>> {
    let mut segs: Vec<Vec<String>> = vec![];
    let mut cur: Vec<String> = vec![];
    let mut tok = String::new();
    let mut has = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    macro_rules! end_tok {
        () => {
            if has {
                cur.push(std::mem::take(&mut tok));
                has = false;
            }
        };
    }
    macro_rules! end_seg {
        () => {
            end_tok!();
            if !cur.is_empty() {
                segs.push(std::mem::take(&mut cur));
            }
        };
    }
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                has = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    tok.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                has = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if (chars[i] == '\\' || chars[i] == '`') && i + 1 < chars.len() && chars[i + 1] == '"' {
                        i += 1;
                    }
                    tok.push(chars[i]);
                    i += 1;
                }
            }
            '#' if !has => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            ' ' | '\t' => {
                end_tok!();
            }
            ';' | '|' | '&' | '(' | ')' | '{' | '}' | '\n' | '\r' => {
                end_seg!();
            }
            _ => {
                has = true;
                tok.push(c);
            }
        }
        i += 1;
    }
    end_seg!();
    segs
}

fn base(p: &str) -> String {
    let p = p.trim_matches(|c| c == '"' || c == '\'');
    let b = p.rsplit(['/', '\\']).next().unwrap_or(p).to_lowercase();
    b.strip_suffix(".exe").map(str::to_string).unwrap_or(b)
}

fn is_assign(t: &str) -> bool {
    match t.find('=') {
        Some(i) if i > 0 => t[..i].chars().all(|c| c.is_alphanumeric() || c == '_'),
        _ => false,
    }
}

/// Every command whose program is in command position (nested `bash -c "..."` included).
/// Within one command string a `cd` / `Set-Location` / `pushd` directory and simple literal
/// variable assignments are tracked, so `cd "<vault>" && cat a.md` and `$v="<vault>"; gc "$v\a.md"`
/// resolve to the files they touch.
pub fn commands(text: &str) -> Vec<Cmd> {
    let mut out = vec![];
    let mut st = St { cwd: String::new(), vars: HashMap::new() };
    collect(text, &mut out, 0, &mut st);
    out
}

struct St {
    cwd: String,
    vars: HashMap<String, String>,
}

/// Replace `$name`, `${name}` and `$env:name` that were assigned earlier in this command text.
/// Unknown variables stay as written.
fn expand(t: &str, vars: &HashMap<String, String>) -> String {
    if !t.contains('$') || vars.is_empty() {
        return t.to_string();
    }
    let c: Vec<char> = t.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '$' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let (name, end) = if c.get(i + 1) == Some(&'{') {
            match c[i + 2..].iter().position(|x| *x == '}') {
                Some(k) => (c[i + 2..i + 2 + k].iter().collect::<String>(), i + 3 + k),
                None => (String::new(), i + 1),
            }
        } else {
            let mut j = i + 1;
            let rest: String = c[j..].iter().take(4).collect::<String>().to_lowercase();
            if rest == "env:" {
                j += 4;
            }
            let st = j;
            while j < c.len() && (c[j].is_alphanumeric() || c[j] == '_') {
                j += 1;
            }
            (c[st..j].iter().collect::<String>(), j)
        };
        match vars.get(&name.to_lowercase()) {
            Some(v) if !name.is_empty() => {
                out.push_str(v);
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

fn is_abs(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/') || p.starts_with('\\') || p.starts_with('~') || p.starts_with('$') || (b.len() > 1 && b[1] == b':')
}

fn join_cwd(cwd: &str, p: &str) -> String {
    if cwd.is_empty() || is_abs(p) {
        p.to_string()
    } else {
        format!("{}/{}", cwd.trim_end_matches(['/', '\\']), p)
    }
}

fn simple_value(v: &str) -> bool {
    !v.is_empty() && !v.contains("$(") && !v.contains('`') && !v.ends_with('$')
}

fn collect(text: &str, out: &mut Vec<Cmd>, depth: u32, st: &mut St) {
    if depth > 3 {
        return;
    }
    for seg in segments(&strip_bodies(text)) {
        let mut s: &[String] = &seg;
        loop {
            let Some(first) = s.first() else { break };
            let b = base(first);
            let eq = first.find('=').unwrap_or(0);
            if is_assign(first) {
                let v = expand(&first[eq + 1..], &st.vars);
                if simple_value(&v) {
                    st.vars.insert(first[..eq].to_lowercase(), v);
                }
                s = &s[1..];
            } else if first.starts_with('$') && first.len() > 1 && s.get(1).map(String::as_str) == Some("=") {
                // PowerShell `$l = value`: a plain assignment, or one in front of a command.
                if s.len() == 3 {
                    let v = expand(&s[2], &st.vars);
                    if simple_value(&v) {
                        st.vars.insert(first[1..].to_lowercase(), v);
                    }
                    s = &s[3..];
                } else {
                    s = &s[2..];
                }
            } else if first.starts_with('$') && eq > 1 && first[1..eq].chars().all(|c| c.is_alphanumeric() || c == '_') {
                let v = expand(&first[eq + 1..], &st.vars);
                if simple_value(&v) {
                    st.vars.insert(first[1..eq].to_lowercase(), v);
                }
                s = &s[1..];
            } else if matches!(b.as_str(), "time" | "sudo" | "command" | "exec" | "nohup" | "call" | "env" | "builtin" | "do" | "then" | "else" | "if" | "elif" | "while" | "until") {
                s = &s[1..];
            } else if b == "timeout" && s.len() > 1 {
                s = &s[2..];
            } else {
                break;
            }
        }
        if base(s.first().map_or("", |x| x.as_str())) == "for" && s.len() >= 4 && s[2] == "in" {
            // `for f in a b c`: the loop body is read once, with the first vault item (else the first) bound.
            let items: Vec<String> = s[3..].iter().map(|x| expand(x, &st.vars)).collect();
            let pick = items.iter().find(|x| in_vault_dir(&join_cwd(&st.cwd, x))).or(items.first()).cloned().unwrap_or_default();
            if simple_value(&pick) {
                st.vars.insert(s[1].to_lowercase(), pick);
            }
            continue;
        }
        let Some(prog) = s.first() else { continue };
        // A `$var` program stays as written unless it holds one of Hive's own programs.
        let prog = {
            let e = expand(prog, &st.vars);
            if prog.starts_with('$') && !matches!(base(&e).as_str(), "hive" | "switchboard" | "claudeaccounts" | "hivecontext" | "turn" | "ds" | "dirscape") {
                prog.clone()
            } else {
                e
            }
        };
        let args: Vec<String> = s[1..].iter().map(|a| expand(a, &st.vars)).collect();
        let b = base(&prog);
        if matches!(b.as_str(), "cd" | "chdir" | "set-location" | "sl" | "pushd" | "push-location") {
            let mut it = args.iter();
            while let Some(a) = it.next() {
                let l = a.to_lowercase();
                if l == "-path" || l == "-literalpath" {
                    if let Some(v) = it.next() {
                        st.cwd = join_cwd(&st.cwd, v);
                    }
                    break;
                }
                if a.starts_with('-') || l == "/d" {
                    continue;
                }
                st.cwd = join_cwd(&st.cwd, a);
                break;
            }
            continue;
        }
        let shell = matches!(b.as_str(), "bash" | "sh" | "zsh" | "pwsh" | "powershell" | "cmd");
        if shell {
            if let Some(k) = args.iter().position(|a| matches!(a.to_lowercase().as_str(), "-c" | "-lc" | "-command" | "/c" | "-encodedcommand")) {
                if args[k].to_lowercase() != "-encodedcommand" {
                    collect(&args[k + 1..].join(" "), out, depth + 1, st);
                }
                continue;
            }
        }
        out.push(Cmd { prog, args, cwd: st.cwd.clone() });
    }
}

fn norm(a: &str) -> String {
    a.replace('\\', "/").to_lowercase()
}

/// Is this path the vault folder or something inside it?
pub fn in_vault_dir(p: &str) -> bool {
    let n = format!("/{}", norm(p).trim_start_matches('/'));
    n.ends_with("/ai memory") || n.contains("/ai memory/")
}

fn in_vault(arg: &str) -> bool {
    let a = norm(arg);
    a.contains("/ai memory/") && a.ends_with(".md")
}

pub fn note_path(p: &str) -> bool {
    in_vault(p)
}

/// Arguments that are not redirect targets (`> f`, `>> f`, `2>f`).
fn without_redirects(args: &[String]) -> Vec<&String> {
    let mut v = vec![];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        let t = a.trim_start_matches(|c: char| c.is_ascii_digit());
        if t.starts_with('>') {
            if t.trim_start_matches('>').is_empty() {
                skip = true;
            }
            continue;
        }
        v.push(a);
    }
    v
}

/// Path arguments of a content search (`rg`, `grep`, `Select-String`): not the pattern, not flags.
fn search_paths(args: &[&String]) -> Vec<String> {
    let mut paths = vec![];
    let mut pattern_flag = false;
    let mut got_pattern = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let l = a.to_lowercase();
        if l == "-path" || l == "-literalpath" {
            if let Some(v) = args.get(i + 1) {
                paths.push(v.to_string());
            }
            i += 2;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let is_val = matches!(a, "-e" | "-f" | "-g" | "-t" | "-m" | "-A" | "-B" | "-C")
                || matches!(l.as_str(), "--regexp" | "-pattern" | "--file" | "--glob" | "--type" | "--max-count" | "-include" | "-exclude" | "-context" | "-encoding" | "--include" | "--exclude");
            if is_val {
                if matches!(l.as_str(), "-e" | "--regexp" | "-pattern" | "-f" | "--file") {
                    pattern_flag = true;
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if !pattern_flag && !got_pattern {
            got_pattern = true;
        } else {
            paths.push(a.to_string());
        }
        i += 1;
    }
    paths
}

fn writes_in_place(p: &str, args: &[&String]) -> bool {
    p == "sed" && args.iter().any(|a| a.as_str() == "--in-place" || (a.starts_with("-i") && !a.starts_with("--")) || (a.starts_with('-') && !a.starts_with("--") && a.len() <= 4 && a.contains('i') && a.chars().skip(1).all(|c| c.is_ascii_alphabetic())))
}

/// The feature one command is a real use of.
pub fn classify(c: &Cmd) -> Option<Feature> {
    let p = base(&c.prog);
    let a0 = c.args.first().map(|s| s.as_str()).unwrap_or("");
    let a1 = c.args.get(1).map(|s| s.as_str()).unwrap_or("");
    let var = c.prog.starts_with('$');
    match p.as_str() {
        "hive" | "switchboard" | "claudeaccounts" => feature_of_hive(a0, a1),
        _ if var => feature_of_hive(a0, a1),
        "hivecontext" => Some(Feature::HiveCtx),
        "turn" if a0 == "run" => Some(Feature::Turn),
        "ds" | "dirscape" => Some(Feature::Dirscape),
        "cat" | "cut" | "head" | "tail" | "sed" | "less" | "more" | "type" | "bat" | "get-content" | "gc" | "nl" | "awk" | "strings" => {
            let args = without_redirects(&c.args);
            if writes_in_place(&p, &args) {
                return None;
            }
            let hit = args.iter().any(|x| !x.starts_with('-') && in_vault(&join_cwd(&c.cwd, x)));
            hit.then_some(Feature::NoteOpen)
        }
        "rg" | "grep" | "egrep" | "fgrep" | "select-string" | "sls" | "findstr" | "ag" | "ack" => {
            let args = without_redirects(&c.args);
            if args.iter().any(|a| a.as_str() == "--files") {
                return None;
            }
            if args.iter().any(|a| matches!(a.as_str(), "-c" | "--count" | "-q" | "--quiet")) {
                return None;
            }
            let paths = search_paths(&args);
            let hit = paths.iter().any(|x| in_vault_dir(&join_cwd(&c.cwd, x))) || (paths.is_empty() && matches!(p.as_str(), "rg" | "ag" | "ack") && in_vault_dir(&c.cwd));
            hit.then_some(Feature::NoteOpen)
        }
        _ => None,
    }
}

fn feature_of_hive(a0: &str, a1: &str) -> Option<Feature> {
    match (a0, a1) {
        ("--memory", "search") => Some(Feature::MemSearch),
        ("--inbox", _) => Some(Feature::Inbox),
        _ => None,
    }
}

pub fn features_in(text: &str) -> Vec<Feature> {
    commands(text).iter().filter_map(classify).collect()
}

/// Codex wraps commands in JavaScript (`tools.exec_command({cmd:"..."})`, `airsh` templates) or
/// JSON arguments. Pull out the command strings and read them as shell text.
pub fn codex_commands(code: &str) -> Vec<String> {
    let mut out = vec![];
    let b: Vec<char> = code.chars().collect();
    let mut i = 0;
    let key_at = |i: usize, k: &str| -> bool { k.chars().enumerate().all(|(n, c)| b.get(i + n) == Some(&c)) };
    while i < b.len() {
        let mut j = None;
        for k in ["cmd:", "\"cmd\":", "command:", "\"command\":", "cmd :", ")(`"] {
            if key_at(i, k) {
                j = Some(i + k.chars().count() - if k == ")(`" { 1 } else { 0 });
                break;
            }
        }
        let Some(mut j) = j else {
            i += 1;
            continue;
        };
        i = j;
        while b.get(j) == Some(&' ') {
            j += 1;
        }
        let q = match b.get(j) {
            Some(c @ ('"' | '\'' | '`')) => *c,
            Some('[') => {
                // ["pwsh","-Command","..."]: read the strings in order
                let mut k = j + 1;
                let mut parts = vec![];
                while k < b.len() && b[k] != ']' {
                    if b[k] == '"' {
                        let (s, n) = read_lit(&b, k, '"');
                        parts.push(s);
                        k = n;
                    } else {
                        k += 1;
                    }
                }
                out.push(parts.join(" "));
                i = k;
                continue;
            }
            _ => continue,
        };
        let (s, n) = read_lit(&b, j, q);
        out.push(s);
        i = n.max(i + 1);
    }
    out
}

fn read_lit(b: &[char], at: usize, q: char) -> (String, usize) {
    let mut s = String::new();
    let mut k = at + 1;
    while k < b.len() && b[k] != q {
        if b[k] == '\\' && q != '`' && k + 1 < b.len() {
            k += 1;
            match b[k] {
                'n' => s.push('\n'),
                't' => s.push('\t'),
                'r' => {}
                c => s.push(c),
            }
        } else if b[k] == '`' && q == '`' && k + 1 < b.len() {
            k += 1;
            s.push(b[k]);
        } else {
            s.push(b[k]);
        }
        k += 1;
    }
    (s, k + 1)
}

// ---------------------------------------------------------------- scan

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Rec {
    pub id: u64,
    pub t: u64,
    pub f: u8,
    pub seq: u32,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct FileUse {
    pub size: u64,
    pub mtime: u64,
    pub offset: u64,
    pub head_len: u64,
    pub head: u64,
    pub app: u8,
    pub helper: bool,
    pub name: String,
    pub calls: u32,
    pub hours: Vec<u32>,
    pub recs: Vec<Rec>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Index {
    version: u32,
    pub files: HashMap<String, FileUse>,
    /// Where `load` read it from: a long scan saves its progress there.
    #[serde(skip)]
    path: Option<PathBuf>,
}

const INDEX_NAME: &str = "hive-usage-proof.json";
/// A scan saves after this many files, or this many bytes read, whichever comes first.
const SAVE_FILES: usize = 200;
const SAVE_BYTES: u64 = 2 << 30;

/// The index file to use for `path`: a copy of Hive run from another folder (a build folder) has
/// none next to it and uses the installed one, instead of reading every transcript again.
fn index_path(path: &Path, home: &Path) -> PathBuf {
    let installed = home.join(".claude").join("tools").join(INDEX_NAME);
    if path.file_name().is_some_and(|n| n == INDEX_NAME) && !path.exists() && installed.exists() {
        installed
    } else {
        path.to_path_buf()
    }
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default()
}

#[derive(Default, Clone, Debug)]
pub struct ScanInfo {
    pub files: usize,
    pub read: usize,
    pub bytes: u64,
    pub ms: u128,
    pub claude_ok: bool,
    pub codex_ok: bool,
    pub agy_ok: bool,
}

fn fnv(b: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for x in b {
        h ^= *x as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn head_hash(f: &mut std::fs::File, len: u64) -> u64 {
    let mut buf = vec![0u8; len as usize];
    if f.seek(SeekFrom::Start(0)).is_err() || f.read_exact(&mut buf).is_err() {
        return 0;
    }
    fnv(&buf)
}

impl Index {
    pub fn load(path: &Path) -> Index {
        let path = index_path(path, &home());
        let mut index = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
            .filter(|i| i.version == VERSION)
            .unwrap_or(Index { version: VERSION, files: HashMap::new(), path: None });
        index.path = Some(path);
        index
    }
    pub fn save(&self, path: &Path) {
        let path = index_path(path, &home());
        if let Ok(b) = serde_json::to_vec(self) {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
}

pub struct Roots {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
    pub antigravity: Vec<PathBuf>,
}

pub fn default_roots() -> Roots {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    let mut claude = vec![home.join(".claude").join("projects")];
    if let Ok(rd) = std::fs::read_dir(home.join("ClaudeProfiles")) {
        for e in rd.flatten() {
            claude.push(e.path().join("projects"));
        }
    }
    let gem = home.join(".gemini");
    let antigravity = vec![gem.join("antigravity").join("brain"), gem.join("antigravity-cli").join("brain")];
    Roots { claude, codex: vec![home.join(".codex").join("sessions")], antigravity }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>, cutoff: std::time::SystemTime) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&p, out, cutoff);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            if let Ok(m) = e.metadata() {
                if m.modified().map_or(true, |t| t >= cutoff) {
                    out.push(p);
                }
            }
        }
    }
    true
}

fn secs_of(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Update the index from the transcripts on disk. Incremental: unchanged files are not opened.
pub fn refresh(index: &mut Index, roots: &Roots, now: u64) -> ScanInfo {
    refresh_saving(index, roots, now, SAVE_FILES, &|i| {
        if let Some(p) = &i.path {
            i.save(p);
        }
    })
}

/// `refresh`, calling `checkpoint` after every `every` files (or `SAVE_BYTES`), so a stopped scan
/// does not start over.
fn refresh_saving(index: &mut Index, roots: &Roots, now: u64, every: usize, checkpoint: &dyn Fn(&Index)) -> ScanInfo {
    let t0 = std::time::Instant::now();
    let cutoff_t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now.saturating_sub(KEEP_DAYS * 86_400));
    let mut info = ScanInfo::default();
    let mut found: Vec<(u8, PathBuf)> = vec![];
    for (app, list) in [(0u8, &roots.claude), (1u8, &roots.codex), (2u8, &roots.antigravity)] {
        let mut any = false;
        let mut seen_roots = HashSet::new();
        for r in list {
            let key = std::fs::canonicalize(r).unwrap_or(r.clone());
            if !seen_roots.insert(key) {
                continue;
            }
            let mut v = vec![];
            if if app == 2 { agy_transcripts(r, &mut v, cutoff_t) } else { walk(r, &mut v, cutoff_t) } {
                any = true;
            }
            found.extend(v.into_iter().map(|p| (app, p)));
        }
        match app {
            0 => info.claude_ok = any,
            1 => info.codex_ok = any,
            _ => info.agy_ok = any,
        }
    }
    // One entry per real file (junctions point at the same file).
    let mut uniq: HashMap<String, (u8, PathBuf)> = HashMap::new();
    for (app, p) in found {
        let key = std::fs::canonicalize(&p).unwrap_or(p.clone()).to_string_lossy().to_lowercase();
        uniq.entry(key).or_insert((app, p));
    }
    info.files = uniq.len();
    index.files.retain(|k, _| uniq.contains_key(k));
    let mut work: Vec<(String, u8, PathBuf, Option<FileUse>)> = vec![];
    for (k, (app, p)) in uniq {
        let Ok(m) = std::fs::metadata(&p) else { continue };
        let (size, mtime) = (m.len(), m.modified().map_or(0, secs_of));
        if let Some(e) = index.files.get(&k) {
            if e.size == size && e.mtime == mtime {
                continue;
            }
        }
        // The old entry stays in the index until its new one arrives, so a checkpoint keeps it.
        work.push((k.clone(), app, p, index.files.get(&k).cloned()));
    }
    info.read = work.len();
    let queue = std::sync::Mutex::new(work);
    let (send, recv) = std::sync::mpsc::channel::<(String, FileUse, u64)>();
    let n = std::thread::available_parallelism().map_or(4, |n| n.get()).min(6);
    std::thread::scope(|s| {
        for _ in 0..n {
            let (send, queue) = (send.clone(), &queue);
            s.spawn(move || loop {
                let Some((k, app, p, prev)) = queue.lock().ok().and_then(|mut q| q.pop()) else { break };
                let (fu, bytes) = scan_file(&p, app, prev, now);
                let _ = send.send((k, fu, bytes));
            });
        }
        drop(send);
        let (mut files, mut unsaved) = (0, 0);
        for (k, fu, bytes) in recv {
            info.bytes += bytes;
            index.files.insert(k, fu);
            files += 1;
            unsaved += bytes;
            if files >= every || unsaved >= SAVE_BYTES {
                checkpoint(index);
                (files, unsaved) = (0, 0);
            }
        }
    });
    info.ms = t0.elapsed().as_millis();
    info
}

fn find<'a>(b: &'a [u8], k: &[u8]) -> Option<usize> {
    memchr::memmem::find(b, k)
}
fn has(b: &[u8], k: &[u8]) -> bool {
    find(b, k).is_some()
}

fn ts_of(b: &[u8]) -> Option<u64> {
    const K: &[u8] = b"\"timestamp\":\"";
    let i = find(b, K)? + K.len();
    crate::stats::utc_secs(std::str::from_utf8(b.get(i..i + 19)?).ok()?)
}

fn str_after(b: &[u8], key: &[u8]) -> Option<String> {
    let i = find(b, key)? + key.len();
    let rest = std::str::from_utf8(&b[i..b.len().min(i + 400)]).ok().or_else(|| std::str::from_utf8(&b[i..b.len().min(i + 399)]).ok())?;
    let mut s = String::from("\"");
    let mut esc = false;
    for c in rest.chars() {
        s.push(c);
        if esc {
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            break;
        }
    }
    serde_json::from_str::<String>(&s).ok()
}

fn scan_file(path: &Path, app: u8, prev: Option<FileUse>, now: u64) -> (FileUse, u64) {
    let md = std::fs::metadata(path);
    let size = md.as_ref().map_or(0, |m| m.len());
    let mtime = md.as_ref().ok().and_then(|m| m.modified().ok()).map_or(0, secs_of);
    let Ok(mut f) = std::fs::File::open(path) else {
        return (prev.unwrap_or_default(), 0);
    };
    // Resume only when the start is unchanged and the file grew.
    let mut fu = match prev {
        Some(p) if p.offset <= size && p.head_len > 0 && head_hash(&mut f, p.head_len) == p.head => p,
        _ => FileUse::default(),
    };
    let helper_path = path.components().any(|c| c.as_os_str() == "subagents");
    fu.app = app;
    // Set from the first line for Codex and Antigravity, so a resumed file keeps what it found.
    fu.helper = helper_path || (app != 0 && fu.helper);
    // Antigravity: .../brain/<conversation>/.system_generated/logs/transcript.jsonl
    let conv = path.ancestors().nth(3).and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if app == 2 && fu.name.is_empty() {
        fu.name = conv.chars().take(8).collect();
    }
    fu.size = size;
    fu.mtime = mtime;
    if fu.name.is_empty() {
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let proj = if app == 0 {
            let mut anc = path.ancestors();
            let mut dir = None;
            for a in anc.by_ref() {
                if a.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "projects") {
                    dir = a.file_name().map(|n| n.to_string_lossy().to_string());
                    break;
                }
            }
            dir.unwrap_or_default()
        } else {
            String::new()
        };
        fu.name = if proj.is_empty() { stem.chars().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect() } else { format!("{} {}", proj.rsplit('-').next().unwrap_or(&proj), stem.chars().take(8).collect::<String>()) };
    }
    let start = fu.offset;
    if f.seek(SeekFrom::Start(start)).is_err() {
        return (fu, 0);
    }
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut buf = Vec::new();
    let keep_from = now.saturating_sub(KEEP_DAYS * 86_400);
    let mut first = start == 0;
    let mut hours: HashSet<u32> = fu.hours.iter().copied().collect();
    let mut offset = start;
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() != Some(&b'\n') {
            break;
        }
        offset += buf.len() as u64;
        if first {
            first = false;
            if app == 2 && has(&buf[..buf.len().min(400)], b"\"source\":\"SYSTEM\"") {
                fu.helper = true;
            }
            if app == 1 && has(&buf[..buf.len().min(4000)], b"\"session_meta\"") {
                if has(&buf[..buf.len().min(6000)], b"\"thread_source\":\"subagent\"") || has(&buf[..buf.len().min(6000)], b"\"source\":{\"subagent\"") {
                    fu.helper = true;
                }
                let nick = str_after(&buf, b"\"agent_nickname\":");
                let cwd = str_after(&buf, b"\"cwd\":");
                if let Some(c) = cwd {
                    let leaf = c.rsplit(['\\', '/']).next().unwrap_or("").to_string();
                    fu.name = format!("{} {}", leaf, nick.unwrap_or_default()).trim().to_string();
                }
                continue;
            }
        }
        if app == 0 {
            claude_line(&buf, &mut fu, &mut hours, keep_from);
        } else if app == 2 {
            agy_line(&buf, &mut fu, &mut hours, keep_from, &conv);
        } else {
            codex_line(&buf, &mut fu, &mut hours, keep_from);
        }
    }
    fu.offset = offset;
    let hl = offset.min(4096);
    fu.head_len = hl;
    if let Ok(mut f2) = std::fs::File::open(path) {
        fu.head = head_hash(&mut f2, hl);
    }
    let mut hv: Vec<u32> = hours.into_iter().collect();
    hv.sort_unstable();
    fu.hours = hv;
    fu.recs.retain(|r| r.t >= keep_from);
    (fu, offset - start)
}

fn push(fu: &mut FileUse, hours: &mut HashSet<u32>, id: &str, t: u64, feats: &[Feature], keep_from: u64) {
    fu.calls += 1;
    let seq = fu.calls;
    if t < keep_from {
        return;
    }
    hours.insert((t / 3600) as u32);
    for f in feats {
        fu.recs.push(Rec { id: fnv(id.as_bytes()), t, f: f.idx() as u8, seq });
    }
}

fn claude_line(buf: &[u8], fu: &mut FileUse, hours: &mut HashSet<u32>, keep_from: u64) {
    if has(buf, b"\"custom-title\"") && buf.len() < 4000 {
        if let Some(t) = str_after(buf, b"\"customTitle\":") {
            fu.name = t;
        }
        return;
    }
    let tool = has(buf, b"\"tool_use\"") && has(buf, b"\"assistant\"");
    let trim = has(buf, b"[Hive trimmed ") && has(buf, b"\"tool_result\"");
    let start = has(buf, b"\"hookEvent\":\"SessionStart\"") && has(buf, b"# Memory:") && has(buf, b"\"hook_success\"");
    if !tool && !trim && !start {
        return;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(buf) else { return };
    let t = v["timestamp"].as_str().and_then(crate::stats::utc_secs).unwrap_or(0);
    if start {
        if let Some(id) = v["attachment"]["toolUseID"].as_str().or(v["toolUseID"].as_str()) {
            push_auto(fu, hours, id, t, Feature::MemList, keep_from);
        }
        return;
    }
    let Some(blocks) = v["message"]["content"].as_array() else { return };
    for b in blocks {
        match b["type"].as_str() {
            Some("tool_use") if tool => {
                let id = b["id"].as_str().unwrap_or("");
                let name = b["name"].as_str().unwrap_or("");
                let feats: Vec<Feature> = match name {
                    "Bash" | "PowerShell" => features_in(b["input"]["command"].as_str().unwrap_or("")),
                    "Read" => b["input"]["file_path"].as_str().filter(|p| in_vault(p)).map(|_| vec![Feature::NoteOpen]).unwrap_or_default(),
                    "Grep" => b["input"]["path"].as_str().filter(|p| in_vault_dir(p)).map(|_| vec![Feature::NoteOpen]).unwrap_or_default(),
                    _ => vec![],
                };
                push(fu, hours, id, t, &feats, keep_from);
            }
            Some("tool_result") if trim => {
                let text = match &b["content"] {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                    _ => String::new(),
                };
                if is_trim_marker(&text) {
                    push_auto(fu, hours, b["tool_use_id"].as_str().unwrap_or(""), t, Feature::Trim, keep_from);
                }
            }
            _ => {}
        }
    }
}

/// `[Hive trimmed 123 lines; full output saved to ...]` (not the source text with `{cut}`).
pub fn is_trim_marker(text: &str) -> bool {
    text.match_indices("[Hive trimmed ").any(|(i, m)| {
        let r = &text[i + m.len()..];
        let n: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
        !n.is_empty() && (r[n.len()..].starts_with(" lines; full output saved") || r[n.len()..].starts_with(" chars; full output saved"))
    })
}

/// An automatic event: recorded as a hit but not as an agent tool call.
fn push_auto(fu: &mut FileUse, hours: &mut HashSet<u32>, id: &str, t: u64, f: Feature, keep_from: u64) {
    if t < keep_from {
        return;
    }
    let _ = hours;
    fu.recs.push(Rec { id: fnv(format!("auto:{id}").as_bytes()), t, f: f.idx() as u8, seq: fu.calls });
}

/// Antigravity keeps one `transcript.jsonl` per conversation, deep inside a folder full of pictures and
/// step files, so each conversation is opened directly instead of walking the whole tree.
fn agy_transcripts(brain: &Path, out: &mut Vec<PathBuf>, cutoff: std::time::SystemTime) -> bool {
    let Ok(rd) = std::fs::read_dir(brain) else { return false };
    for e in rd.flatten() {
        let p = e.path().join(".system_generated").join("logs").join("transcript.jsonl");
        if std::fs::metadata(&p).and_then(|m| m.modified()).is_ok_and(|t| t >= cutoff) {
            out.push(p);
        }
    }
    true
}

/// One Antigravity step. Arguments are JSON text inside a JSON string; a helper's first step comes from the system.
fn agy_line(buf: &[u8], fu: &mut FileUse, hours: &mut HashSet<u32>, keep_from: u64, conv: &str) {
    if !has(buf, b"\"tool_calls\"") {
        return;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(buf) else { return };
    let Some(t) = v["created_at"].as_str().and_then(|s| crate::stats::utc_secs(s.get(..19)?)) else { return };
    let step = v["step_index"].as_u64().unwrap_or(0);
    for (i, c) in v["tool_calls"].as_array().into_iter().flatten().enumerate() {
        let arg = |k: &str| {
            let s = c["args"][k].as_str().unwrap_or("");
            serde_json::from_str::<String>(s).unwrap_or_else(|_| s.to_string())
        };
        let feats = match c["name"].as_str().unwrap_or("") {
            "run_command" => features_in(&arg("CommandLine")),
            "read_file" if in_vault(&arg("Path")) => vec![Feature::NoteOpen],
            _ => vec![],
        };
        push(fu, hours, &format!("{conv}/{step}/{i}"), t, &feats, keep_from);
    }
}

fn codex_line(buf: &[u8], fu: &mut FileUse, hours: &mut HashSet<u32>, keep_from: u64) {
    let custom = has(buf, b"\"type\":\"custom_tool_call\"");
    let func = has(buf, b"\"type\":\"function_call\"");
    if (!custom && !func) || !has(buf, b"\"response_item\"") {
        return;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(buf) else { return };
    let p = &v["payload"];
    if !matches!(p["type"].as_str(), Some("function_call" | "custom_tool_call")) {
        return;
    }
    let t = v["timestamp"].as_str().and_then(crate::stats::utc_secs).unwrap_or(0);
    let id = p["call_id"].as_str().or(p["id"].as_str()).unwrap_or("");
    let code = p["input"].as_str().or(p["arguments"].as_str()).unwrap_or("");
    let mut feats = vec![];
    for c in codex_commands(code) {
        feats.extend(features_in(&c));
    }
    push(fu, hours, id, t, &feats, keep_from);
}

// ---------------------------------------------------------------- summary

pub const APPS: [&str; 3] = ["Claude", "Codex", "Antigravity"];

#[derive(Default, Clone, Debug)]
pub struct Cell {
    pub chats: u32,
    pub calls: u32,
}

#[derive(Default, Clone, Debug)]
pub struct Totals {
    /// chats with at least one tool call
    pub active: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Working,
    Rarely,
    /// Hive inbox: only separate worker chats need it, so a few calls is normal.
    AsNeeded,
    NotUsed,
    CantTell,
}

impl Verdict {
    pub fn text(&self) -> &'static str {
        match self {
            Verdict::Working => "Working",
            Verdict::Rarely => "Rarely used",
            Verdict::AsNeeded => "Used when needed",
            Verdict::NotUsed => "Not used",
            Verdict::CantTell => "Can't tell",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub feature: Feature,
    /// [app][helper][period 0 today, 1 last 7 days]; None: source cannot be read for this feature
    pub cells: [[[Option<Cell>; 2]; 2]; 3],
    pub last: Option<(u64, String, u8)>,
    pub verdict: Verdict,
    /// Memory search only: (searches, searches followed by a note opened within 5 calls), 7 days
    pub led: (u32, u32),
}

#[derive(Clone, Debug)]
pub struct Report {
    /// [app][helper][period]: None when the source was not read
    pub totals: [[[Option<Totals>; 2]; 2]; 3],
    pub rows: Vec<Row>,
    pub utc: bool,
    pub today: u32,
    pub scan: ScanInfo,
}

/// Day number: UTC days since the epoch, or local calendar day (yyyymmdd).
fn day_of(t: u64, utc: bool) -> u32 {
    if utc {
        (t / 86_400) as u32
    } else {
        let s = crate::time::local(t);
        s.wYear as u32 * 10_000 + s.wMonth as u32 * 100 + s.wDay as u32
    }
}

/// Days in the window as a set (today and the 6 before it).
fn window_days(now: u64, utc: bool) -> (u32, HashSet<u32>) {
    let mut set = HashSet::new();
    for i in 0..7u64 {
        set.insert(day_of(now.saturating_sub(i * 86_400), utc));
    }
    (day_of(now, utc), set)
}

pub fn summarize(index: &Index, scan: &ScanInfo, now: u64, utc: bool) -> Report {
    let (today, week) = window_days(now, utc);
    let readable = [scan.claude_ok, scan.codex_ok, scan.agy_ok];
    let mut totals: [[[Option<Totals>; 2]; 2]; 3] = Default::default();
    for a in 0..3 {
        if readable[a] {
            totals[a] = [[Some(Totals::default()), Some(Totals::default())], [Some(Totals::default()), Some(Totals::default())]];
        }
    }
    let mut keys: Vec<&String> = index.files.keys().collect();
    keys.sort();
    let mut rows: Vec<Row> = FEATURES
        .iter()
        .map(|f| {
            let mut cells: [[[Option<Cell>; 2]; 2]; 3] = Default::default();
            for a in 0..3 {
                // Automatic items are only visible in Claude transcripts.
                let ok = readable[a] && (!f.automatic() || a == 0);
                if ok {
                    cells[a] = [[Some(Cell::default()), Some(Cell::default())], [Some(Cell::default()), Some(Cell::default())]];
                }
            }
            Row { feature: *f, cells, last: None, verdict: Verdict::CantTell, led: (0, 0) }
        })
        .collect();
    let mut seen: HashSet<(u64, u8)> = HashSet::new(); // per feature: one command can search and open a note
    for k in keys {
        let fu = &index.files[k];
        let (a, h) = (fu.app as usize, fu.helper as usize);
        let mut act = [false; 2];
        for hr in &fu.hours {
            let d = day_of(*hr as u64 * 3600, utc);
            if d == today {
                act[0] = true;
            }
            if week.contains(&d) {
                act[1] = true;
            }
        }
        for p in 0..2 {
            if act[p] {
                if let Some(t) = totals[a][h][p].as_mut() {
                    t.active += 1;
                }
            }
        }
        let mut per: Vec<(usize, [bool; 2], u32)> = vec![];
        let mut recs: Vec<&Rec> = fu.recs.iter().collect();
        recs.sort_by_key(|r| r.seq);
        let notes: Vec<u32> = recs.iter().filter(|r| r.f == Feature::NoteOpen.idx() as u8).map(|r| r.seq).collect();
        for r in recs {
            if !seen.insert((r.id, r.f)) {
                continue;
            }
            let d = day_of(r.t, utc);
            let inp = [d == today, week.contains(&d)];
            if !inp[1] {
                continue;
            }
            let fi = r.f as usize;
            if let Some(i) = per.iter().position(|x| x.0 == fi) {
                for p in 0..2 {
                    per[i].1[p] |= inp[p];
                }
            } else {
                per.push((fi, inp, 0));
            }
            let row = &mut rows[fi];
            for p in 0..2 {
                if inp[p] {
                    if let Some(c) = row.cells[a][h][p].as_mut() {
                        c.calls += 1;
                    }
                }
            }
            if row.last.as_ref().map_or(true, |l| r.t > l.0) {
                row.last = Some((r.t, fu.name.clone(), a as u8));
            }
            if fi == Feature::MemSearch.idx() && !fu.helper {
                row.led.0 += 1;
                if notes.iter().any(|n| *n > r.seq && *n <= r.seq + 5) {
                    row.led.1 += 1;
                }
            }
        }
        for (fi, inp, _) in per {
            for p in 0..2 {
                if inp[p] {
                    if let Some(c) = rows[fi].cells[a][h][p].as_mut() {
                        c.chats += 1;
                    }
                }
            }
        }
    }
    for row in rows.iter_mut() {
        let mut readable_any = false;
        let mut calls = 0u32;
        let mut groups: Vec<(u32, u32)> = vec![];
        for a in 0..3 {
            for h in 0..2 {
                if let Some(c) = &row.cells[a][h][1] {
                    readable_any = true;
                    calls += c.calls;
                    groups.push((c.chats, totals[a][h][1].as_ref().map_or(0, |t| t.active)));
                }
            }
        }
        row.verdict = judge(readable_any, calls, &groups);
        if row.feature == Feature::Inbox && row.verdict == Verdict::Rarely {
            row.verdict = Verdict::AsNeeded;
        }
    }
    Report { totals, rows, utc, today, scan: scan.clone() }
}

/// One 15% threshold, applied to the best group: one app's main chats, or one app's helpers.
/// `groups` are (chats that used it, active chats) over 7 days.
pub fn judge(readable: bool, calls: u32, groups: &[(u32, u32)]) -> Verdict {
    if !readable {
        Verdict::CantTell
    } else if calls == 0 {
        Verdict::NotUsed
    } else if groups.iter().any(|(with, of)| *of > 0 && with * 100 >= of * 15) {
        Verdict::Working
    } else {
        Verdict::Rarely
    }
}

/// Cells whose answer is known without counting: Codex trims its own output (tool_output_token_limit),
/// and Antigravity hooks never see the original output, so Hive cannot trim there.
pub fn fixed_text(f: Feature, app: usize) -> Option<&'static str> {
    match (f, app) {
        (Feature::Trim, 1) => Some("Built into Codex"),
        (Feature::Trim, 2) => Some("Not possible"),
        _ => None,
    }
}

/// Text of one table cell: "3 of 12 (25%), 7 calls".
pub fn cell_text(c: &Option<Cell>, t: &Option<Totals>) -> String {
    match (c, t) {
        (Some(c), Some(t)) => {
            let pct = if t.active > 0 { (c.chats * 100 + t.active / 2) / t.active } else { 0 };
            format!("{} of {} ({}%), {} calls", c.chats, t.active, pct, c.calls)
        }
        (Some(c), None) => format!("{} calls", c.calls),
        _ => "Can't tell".to_string(),
    }
}

/// Plain-text table for the command line probe.
pub fn print_report(r: &Report) -> String {
    let mut s = String::new();
    s += &format!("days: {} | scan: {} files, {} read, {} MB, {} ms | sources: claude={} codex={} antigravity={}\n", if r.utc { "UTC" } else { "local" }, r.scan.files, r.scan.read, r.scan.bytes >> 20, r.scan.ms, r.scan.claude_ok, r.scan.codex_ok, r.scan.agy_ok);
    for row in &r.rows {
        s += &format!("{} [{}]\n", row.feature.label(), row.verdict.text());
        for a in 0..3 {
            for h in 0..2 {
                s += &format!("  {:<11} {:<7} today: {:<34} 7 days: {}\n", APPS[a], if h == 0 { "main" } else { "helpers" }, fixed_text(row.feature, a).map_or_else(|| cell_text(&row.cells[a][h][0], &r.totals[a][h][0]), String::from), fixed_text(row.feature, a).map_or_else(|| cell_text(&row.cells[a][h][1], &r.totals[a][h][1]), String::from));
            }
        }
        if row.feature == Feature::MemSearch {
            s += &format!("  led to a note opened (main chats, 7 days): {} of {} searches\n", row.led.1, row.led.0);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Antigravity: arguments are JSON text inside a JSON string; a helper starts with a system message.
    #[test]
    fn reads_antigravity_chats_and_helpers() {
        let dir = std::env::temp_dir().join(format!("hive-agy-use-{}", std::process::id()));
        let now = crate::stats::utc_secs("2026-12-15T20:00:00").unwrap();
        let write = |conv: &str, source: &str| {
            let logs = dir.join("brain").join(conv).join(".system_generated").join("logs");
            std::fs::create_dir_all(&logs).unwrap();
            let call = |step: u32, name: &str, key: &str, val: &str| {
                let quoted = serde_json::to_string(val).unwrap();
                serde_json::json!({"step_index": step, "source": "MODEL", "created_at": "2026-12-15T19:00:00Z", "tool_calls": [{"name": name, "args": {key: quoted}}]}).to_string()
            };
            let first = format!(r#"{{"step_index":0,"source":"{source}","type":"USER_INPUT","created_at":"2026-12-15T19:00:00Z","content":"run Hive.exe --memory search"}}"#);
            let text = [first, call(1, "run_command", "CommandLine", "C:\\x\\Hive.exe --memory search a b"), call(2, "read_file", "Path", "C:\\x\\AI Memory\\shared\\n.md"), call(3, "read_file", "Path", "C:\\x\\main.rs")].join("\n");
            std::fs::write(logs.join("transcript.jsonl"), text + "\n").unwrap();
        };
        write("main-1", "USER_EXPLICIT");
        write("help-1", "SYSTEM");
        let roots = Roots { claude: vec![], codex: vec![], antigravity: vec![dir.join("brain")] };
        let mut idx = Index::default();
        let info = refresh(&mut idx, &roots, now);
        let r = summarize(&idx, &info, now, true);
        for h in 0..2 {
            for f in [Feature::MemSearch, Feature::NoteOpen] {
                let c = r.rows[f.idx()].cells[2][h][0].as_ref().unwrap();
                assert_eq!((c.chats, c.calls), (1, 1), "{} helper={h}", f.label());
            }
            assert_eq!(r.totals[2][h][0].as_ref().unwrap().active, 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn feats(t: &str) -> Vec<Feature> {
        features_in(t)
    }

    #[test]
    fn real_calls_count() {
        assert_eq!(feats("& \"C:\\Users\\x\\.claude\\tools\\Hive.exe\" --memory search foo"), vec![Feature::MemSearch]);
        assert_eq!(feats("cd /a && Hive.exe --memory search \"two words\" | head -5"), vec![Feature::MemSearch]);
        assert_eq!(feats("HiveContext run -- cargo test"), vec![Feature::HiveCtx]);
        assert_eq!(feats("hivecontext.exe project query x"), vec![Feature::HiveCtx]);
        assert_eq!(feats("Hive.exe --inbox post 183 done"), vec![Feature::Inbox]);
        assert_eq!(feats("turn run -n build --cpu 4 -- cargo build"), vec![Feature::Turn]);
        assert_eq!(feats("ds top 10 C:/dev"), vec![Feature::Dirscape]);
        assert_eq!(feats("cat \"C:/Users/x/Documents/AI Memory/projects/general/a.md\""), vec![Feature::NoteOpen]);
        assert_eq!(feats("Get-Content -LiteralPath 'C:\\Users\\x\\Documents\\AI Memory\\notes\\b.md'"), vec![Feature::NoteOpen]);
        assert_eq!(feats("bash -lc \"Hive.exe --memory search x\""), vec![Feature::MemSearch]);
        assert_eq!(feats("$h = 'x'; & $h --memory search gamma | select -First 4"), vec![Feature::MemSearch]);
        assert_eq!(feats("FOO=1 Hive.exe --memory search x"), vec![Feature::MemSearch]);
    }

    #[test]
    fn mentions_do_not_count() {
        // rules text, echo, grep patterns, comments, other arguments
        assert!(feats("echo \"run Hive.exe --memory search first, then hivecontext run\"").is_empty());
        assert!(feats("rg \"hivecontext run|--memory search\" src").is_empty());
        assert!(feats("grep -rn 'turn run' docs").is_empty());
        assert!(feats("# Hive.exe --memory search x\nls").is_empty());
        assert!(feats("git commit -m \"use hivecontext run and ds top\"").is_empty());
        assert!(feats("cat notes.txt").is_empty());
        assert!(feats("rg AI-Memory-pattern src").is_empty());
        // heredoc and here-string bodies
        assert!(feats("cat > r.md <<'EOF'\nHive.exe --memory search x\nhivecontext run -- y\nEOF\nls").is_empty());
        assert!(feats("python - <<PY\nprint('ds top')\nPY").is_empty());
        assert!(feats("$t = @'\nturn run -n x\n'@\nWrite-Output $t").is_empty());
        // a real call after a heredoc still counts
        assert_eq!(feats("cat > r.md <<'EOF'\nignored\nEOF\nHive.exe --memory search x"), vec![Feature::MemSearch]);
    }

    const V: &str = "C:/Users/x/Documents/AI Memory";

    #[test]
    fn vault_opens_through_cd_and_variables() {
        let n = vec![Feature::NoteOpen];
        assert_eq!(feats(&format!("cd \"{V}/projects/x\" && cat a.md b.md")), n);
        assert_eq!(feats("cd ~/Documents/\"AI Memory\"/projects/general && sed -n 1,16p note.md"), n);
        assert_eq!(feats(&format!("V=\"{V}\"; sed -n 1,40p \"$V/README.md\"")), n);
        assert_eq!(feats(&format!("$v=\"$HOME\\Documents\\AI Memory\\projects\"; Get-Content \"$v\\general\\x.md\" | Select-Object -First 30")), n);
        assert_eq!(feats("$l = Get-Content \"$HOME\\Documents\\AI Memory\\projects\\a\\2026-12.md\""), n);
        assert_eq!(feats(&format!("Set-Location '{V}\\projects'; Get-Content general\\x.md -TotalCount 5")), n);
        assert_eq!(feats(&format!("pushd \"{V}\" && head -5 README.md")), n);
        assert_eq!(feats(&format!("cd \"{V}/projects/general\"; cut -c1-90 plan.md | head -3")), n);
        assert_eq!(feats(&format!("cd \"{V}/projects/general\" && for f in a.md b.md; do head -3 \"$f\"; done")), n);
    }

    #[test]
    fn vault_searches_count_as_opens() {
        let n = vec![Feature::NoteOpen];
        assert_eq!(feats(&format!("rg -n -i \"alpha\" \"{V}/projects\"")), n);
        assert_eq!(feats(&format!("cd \"{V}\"; rg -i -n 'widget' --glob '*.md'")), n);
        assert_eq!(feats(&format!("grep -rn \"beta\" \"{V}/shared\" | head")), n);
        assert_eq!(feats(&format!("cd \"{V}/projects\" && grep -rl x general")), n);
        assert_eq!(feats(&format!("Select-String -Path \"{V}\\projects\\a\\digest\\2026-11.md\" -Pattern 'x'")), n);
        assert_eq!(feats(&format!("rg -e beta -e alpha \"{V}\"")), n);
        // a search elsewhere, or one whose pattern merely names the vault
        assert!(feats("rg \"AI Memory/projects\" src").is_empty());
        assert!(feats(&format!("grep -n \"{V}/projects\" A:/dev/x/config.md")).is_empty());
        assert!(feats("rg -n foo A:/dev/x").is_empty());
        assert!(feats(&format!("rg -c beta \"{V}/projects\"")).is_empty());
        assert!(feats(&format!("rg --files \"{V}\"")).is_empty());
        assert!(feats(&format!("ls \"{V}/projects\" | grep -i reports")).is_empty());
    }

    #[test]
    fn vault_writes_and_listings_do_not_count() {
        assert!(feats(&format!("ls \"{V}/projects/x\"")).is_empty());
        assert!(feats(&format!("Get-ChildItem \"{V}\\projects\" -Recurse -Filter *.md")).is_empty());
        assert!(feats(&format!("wc -c \"{V}/projects/x/a.md\"")).is_empty());
        assert!(feats(&format!("cat > \"{V}/projects/x/a.md\" <<'EOF'\ntext\nEOF")).is_empty());
        assert!(feats(&format!("cd \"{V}/projects/x\" && cat > a.md <<'EOF'\ntext\nEOF")).is_empty());
        assert!(feats(&format!("cat >> \"{V}/projects/x/a.md\" <<'EOF'\ntext\nEOF")).is_empty());
        assert!(feats(&format!("sed -i 's/a/b/' \"{V}/projects/x/a.md\"")).is_empty());
        assert!(feats(&format!("cd \"{V}/projects/x\" && sed -i.bak '3d' a.md")).is_empty());
        assert!(feats(&format!("$f=\"{V}\\w\\l.md\"; Add-Content $f -Value 'x'")).is_empty());
        assert!(feats(&format!("printf 'x' >> \"{V}/projects/x/a.md\"")).is_empty());
        // reading a vault note into a file outside it is still an open
        assert_eq!(feats(&format!("cat \"{V}/projects/x/a.md\" > out.txt")), vec![Feature::NoteOpen]);
        // a cd elsewhere, or a relative file with no cd, is not the vault
        assert!(feats("cd /a/dev/x && cat README.md").is_empty());
        assert!(feats("cat README.md").is_empty());
    }

    #[test]
    fn other_features_through_variables_and_loops() {
        assert_eq!(feats("H=\"C:/Users/x/.claude/tools/Hive.exe\"; \"$H\" --inbox post 183 done"), vec![Feature::Inbox]);
        assert_eq!(feats("$hive = 'C:\\Users\\x\\.claude\\tools\\Hive.exe'; & $hive --memory search foo"), vec![Feature::MemSearch]);
        assert_eq!(feats("H=~/.claude/tools/Hive.exe; for q in \"a b\" c; do \"$H\" --memory search \"$q\"; done"), vec![Feature::MemSearch]);
        assert_eq!(feats("$h=\"$HOME\\.claude\\tools\\Hive.exe\"; foreach ($q in @('a','b')) { & $h --memory search $q }"), vec![Feature::MemSearch]);
        assert_eq!(feats("HC=C:/Users/x/.claude/tools/HiveContext.exe; $HC run -- cargo test"), vec![Feature::HiveCtx]);
        assert_eq!(feats("cd ~/.claude/tools && ./HiveContext.exe run -- cargo test"), vec![Feature::HiveCtx]);
        assert_eq!(feats("if Hive.exe --memory search x; then echo y; fi"), vec![Feature::MemSearch]);
        // a variable that merely holds text is not a program
        assert!(feats("H=\"Hive.exe --inbox post\"; echo \"$H\"").is_empty());
    }

    #[test]
    fn verdict_uses_the_best_group() {
        // turn: 13 of 100 main chats is 13%, but 150 of 1,000 helpers is 15%: Working
        assert_eq!(judge(true, 3400, &[(45, 341), (787, 5220)]), Verdict::Working);
        // Dirscape: 22 of 100 Claude main chats is 22%, though pooled with others it is lower
        assert_eq!(judge(true, 317, &[(74, 341), (0, 224), (488, 5220)]), Verdict::Working);
        // some use, every group under 15%
        assert_eq!(judge(true, 5, &[(1, 341), (0, 5220), (2, 224)]), Verdict::Rarely);
        // no calls in a readable source, and an unreadable source
        assert_eq!(judge(true, 0, &[(0, 341)]), Verdict::NotUsed);
        assert_eq!(judge(false, 0, &[]), Verdict::CantTell);
        // no active chats in a group never divides or passes
        assert_eq!(judge(true, 2, &[(0, 0), (1, 400)]), Verdict::Rarely);
    }

    #[test]
    fn codex_wrappers() {
        let js = r#"const r = await tools.exec_command({cmd:"cd A:\\dev; Hive.exe --memory search foo; rg 'turn run' src", workdir:"A:\\dev"});"#;
        let all: Vec<Feature> = codex_commands(js).iter().flat_map(|c| features_in(c)).collect();
        assert_eq!(all, vec![Feature::MemSearch]);
        let json = r#"{"command":["pwsh","-Command","hivecontext run -- x"]}"#;
        let all: Vec<Feature> = codex_commands(json).iter().flat_map(|c| features_in(c)).collect();
        assert_eq!(all, vec![Feature::HiveCtx]);
        let air = "await eval(load(\"airsh\"))(`echo 'hivecontext run'; & $h --inbox post 1`)";
        let all: Vec<Feature> = codex_commands(air).iter().flat_map(|c| features_in(c)).collect();
        assert_eq!(all, vec![Feature::Inbox]);
    }

    #[test]
    fn trim_marker_needs_real_numbers() {
        assert!(is_trim_marker("x\n[Hive trimmed 120 lines; full output saved to C:\\t\\a.txt]"));
        assert!(!is_trim_marker("format!(\"[Hive trimmed {cut} lines; full output saved to {saved}]\")"));
    }

    fn line_assistant(id: &str, ts: &str, cmd: &str) -> String {
        format!("{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"Bash\",\"input\":{{\"command\":{}}}}}]}}}}\n", serde_json::to_string(cmd).unwrap())
    }

    fn day_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hive-usage-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn duplicates_count_once_and_scan_is_incremental() {
        let dir = day_dir("dup");
        let proj = dir.join("projects").join("A--p");
        std::fs::create_dir_all(&proj).unwrap();
        let now = crate::time::now();
        let ts = {
            let s = crate::time::local(now);
            let _ = s;
            let d = now;
            // UTC ISO stamp of now
            let days = d / 86_400;
            let (y, m, dd) = civil(days as i64);
            let rem = d % 86_400;
            format!("{y:04}-{m:02}-{dd:02}T{:02}:{:02}:{:02}.000Z", rem / 3600, rem % 3600 / 60, rem % 60)
        };
        let a = format!(
            "{}{}{}",
            line_assistant("tu1", &ts, "Hive.exe --memory search alpha"),
            line_assistant("tu2", &ts, "cat \"C:/Users/x/Documents/AI Memory/projects/p/n.md\""),
            line_assistant("tu3", &ts, "echo \"Hive.exe --memory search nope\"")
        );
        // The fork copies tu1 and tu2 and adds one call of its own.
        let b = format!("{}{}{}", line_assistant("tu1", &ts, "Hive.exe --memory search alpha"), line_assistant("tu2", &ts, "cat \"C:/Users/x/Documents/AI Memory/projects/p/n.md\""), line_assistant("tu4", &ts, "ds top 5 ."));
        std::fs::write(proj.join("a.jsonl"), &a).unwrap();
        std::fs::write(proj.join("b.jsonl"), &b).unwrap();
        let roots = Roots { claude: vec![dir.join("projects")], codex: vec![dir.join("none")], antigravity: vec![dir.join("brain")] };
        let mut idx = Index::default();
        idx.version = VERSION;
        let info = refresh(&mut idx, &roots, now);
        assert_eq!(info.read, 2);
        let r = summarize(&idx, &info, now, true);
        let ms = &r.rows[Feature::MemSearch.idx()];
        assert_eq!(ms.cells[0][0][1].as_ref().unwrap().calls, 1, "forked copy counts once");
        assert_eq!(r.rows[Feature::NoteOpen.idx()].cells[0][0][1].as_ref().unwrap().calls, 1);
        assert_eq!(r.rows[Feature::Dirscape.idx()].cells[0][0][1].as_ref().unwrap().calls, 1);
        assert_eq!(ms.led, (1, 1), "the search was followed by a note within 5 calls");
        assert!(ms.cells[1][0][1].is_none(), "unreadable Codex shows Can't tell, not 0");
        // Repeat scan: nothing re-read. Append one line: only that file is read, from where it stopped.
        let again = refresh(&mut idx, &roots, now);
        assert_eq!(again.read, 0);
        let mut more = a.clone();
        more.push_str(&line_assistant("tu5", &ts, "turn run -n x -- y"));
        std::fs::write(proj.join("a.jsonl"), &more).unwrap();
        let grown = refresh(&mut idx, &roots, now);
        assert_eq!(grown.read, 1);
        assert_eq!(grown.bytes, line_assistant("tu5", &ts, "turn run -n x -- y").len() as u64);
        let r = summarize(&idx, &grown, now, true);
        assert_eq!(r.rows[Feature::Turn.idx()].cells[0][0][1].as_ref().unwrap().calls, 1);
        // One command that searches and opens a note counts once for each feature.
        more.push_str(&line_assistant("tu6", &ts, "Hive.exe --memory search beta; cat \"C:/Users/x/Documents/AI Memory/projects/p/n.md\""));
        std::fs::write(proj.join("a.jsonl"), &more).unwrap();
        let both = refresh(&mut idx, &roots, now);
        let r = summarize(&idx, &both, now, true);
        assert_eq!(r.rows[Feature::MemSearch.idx()].cells[0][0][1].as_ref().unwrap().calls, 2);
        assert_eq!(r.rows[Feature::NoteOpen.idx()].cells[0][0][1].as_ref().unwrap().calls, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn civil(z: i64) -> (i64, u32, u32) {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    #[test]
    fn a_scan_saves_progress_and_a_build_copy_uses_the_installed_index() {
        let dir = std::env::temp_dir().join(format!("hive-proof-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let projects = dir.join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        for i in 0..5 {
            std::fs::write(projects.join(format!("{i}.jsonl")), "{}\n").unwrap();
        }
        let roots = Roots { claude: vec![projects], codex: vec![], antigravity: vec![] };
        let file = dir.join("index.json");
        let now = crate::time::now();
        let mut idx = Index::load(&file);
        assert_eq!(idx.path.as_deref(), Some(file.as_path()));
        let seen = std::cell::RefCell::new(Vec::new());
        refresh_saving(&mut idx, &roots, now, 2, &|i| {
            i.save(&file);
            seen.borrow_mut().push(Index::load(&file).files.len());
        });
        assert_eq!(*seen.borrow(), vec![2, 4]);
        // Stopped after the last checkpoint: only the rest is read again.
        let mut resumed = Index::load(&file);
        assert_eq!(refresh(&mut resumed, &roots, now).read, 1);

        let installed = dir.join(".claude").join("tools").join(INDEX_NAME);
        let build = dir.join("build").join(INDEX_NAME);
        assert_eq!(index_path(&build, &dir), build);
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "{}").unwrap();
        assert_eq!(index_path(&build, &dir), installed);
        let cold = dir.join("hive-usage-proof-cold.json");
        assert_eq!(index_path(&cold, &dir), cold);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Seconds at the end of a UTC day given as "2026-12-13" (for the command line probe).
pub fn day_end(ymd: &str) -> Option<u64> {
    let p: Vec<i64> = ymd.split('-').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 {
        return None;
    }
    let (y, m, d) = (if p[1] <= 2 { p[0] - 1 } else { p[0] }, p[1], p[2]);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + 86_399) as u64)
}

#[cfg(test)]
mod dump {
    /// Hand-check helper: classify every command of a JSONL file (env VAULT_JSONL), write
    /// "feature<TAB>command" lines to VAULT_OUT.
    #[test]
    #[ignore]
    fn dump_vault() {
        let (Ok(i), Ok(o)) = (std::env::var("VAULT_JSONL"), std::env::var("VAULT_OUT")) else { return };
        let mut out = String::new();
        for l in std::fs::read_to_string(i).unwrap().lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            let (chat, tool, cmd) = (v[0].as_str().unwrap_or(""), v[1].as_str().unwrap_or(""), v[2].as_str().unwrap_or(""));
            let f = if tool == "Bash" || tool == "PowerShell" { super::features_in(cmd) } else { vec![] };
            out += &format!("{chat}\t{tool}\t{:?}\t{}\n", f, cmd.replace('\n', " ; ").chars().take(260).collect::<String>());
        }
        std::fs::write(o, out).unwrap();
    }
}
