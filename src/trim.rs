//! Tool-output trimmer: `Hive.exe --trim-hook`, a Claude Code PostToolUse hook.
//!
//! Reads the hook JSON on stdin. When a Bash, PowerShell or MCP tool returned more than
//! HIVE_TRIM_LIMIT characters (default 12000), it prints the documented
//! `hookSpecificOutput.updatedToolOutput` reply: the first 60 and last 40 lines plus one note
//! line naming the hidden lines, plus the error lines among them. The full text is saved under
//! `%TEMP%\hive-trim` (kept 7 days, 500 MB at most; HIVE_TRIM_DIR overrides the folder, tests use
//! it). Anything else prints nothing, and the hook always exits 0. Read, Edit, Write and every
//! other built-in tool are never touched, and neither are calls that name the hive-trim folder.
//! Shell file reads (`sed -n a,bp`, `head`, `tail`, `cat`, `Get-Content`) and `git diff`/`show`
//! are left alone up to 30,000 characters; a longer one says on its first line that a part is missing.

use serde_json::{json, Value};
use std::path::PathBuf;

const DEFAULT_LIMIT: usize = 12_000;
/// The limit for a file read: what was asked for by line range must arrive whole.
const READ_LIMIT: usize = 30_000;
const HEAD_LINES: usize = 60;
const TAIL_LINES: usize = 40;
const KEEP_SECS: u64 = 7 * 86_400;
const KEEP_BYTES: u64 = 500 * 1024 * 1024;
/// At most this many error lines are shown from the hidden part.
const ERROR_LINES: usize = 40;
/// One line is never kept longer than this many characters (a minified blob is a single line).
const MAX_LINE: usize = 400;
/// When the text has few lines, keep this many characters at each end instead.
const HEAD_CHARS: usize = 6_000;
const TAIL_CHARS: usize = 4_000;

pub fn limit() -> usize {
    std::env::var("HIVE_TRIM_LIMIT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_LIMIT)
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("HIVE_TRIM_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    std::env::temp_dir().join("hive-trim")
}

/// Only shell and MCP tools are ever trimmed.
fn eligible(tool: &str) -> bool {
    tool == "Bash" || tool == "PowerShell" || tool.starts_with("mcp__")
}

/// The first `max` characters.
fn clip_end(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

/// The last `max` characters.
fn clip_start(s: &str, max: usize) -> &str {
    if max == 0 {
        return "";
    }
    s.char_indices().rev().nth(max - 1).map_or(s, |(i, _)| &s[i..])
}

fn clip_line(l: &str) -> String {
    if l.chars().count() <= MAX_LINE {
        l.to_string()
    } else {
        format!("{} [line cut at {} chars]", clip_end(l, MAX_LINE), MAX_LINE)
    }
}

/// A compiler error, test failure or stack trace line.
fn is_error_line(l: &str) -> bool {
    let low = l.to_ascii_lowercase();
    ["error:", "error[", "fatal:"].iter().any(|k| low.contains(k))
        || ["FAILED", "FAIL:", "--- FAIL", "panicked", "Traceback", "AssertionError"].iter().any(|k| l.contains(k))
        || l.starts_with("FAIL ")
}

/// The error lines among `hidden` (whose first line is number `first`), numbered.
fn errors_in(hidden: &[&str], first: usize) -> String {
    let found: Vec<(usize, &&str)> = hidden.iter().enumerate().filter(|(_, l)| is_error_line(l)).collect();
    if found.is_empty() {
        return String::new();
    }
    let mut out = format!("\n[error lines in the hidden part, {} of {}]", found.len().min(ERROR_LINES), found.len());
    for (i, l) in found.iter().take(ERROR_LINES) {
        out.push_str(&format!("\n{}: {}", first + i, clip_line(l.trim_end_matches('\r'))));
    }
    out
}

fn note(cut: usize, unit: &str, saved: &str, from: usize, to: usize) -> String {
    format!("[Hive trimmed {cut} {unit}; full output saved to {saved}; hidden: lines {from}-{to}, read them with: sed -n '{from},{to}p' \"{saved}\"]")
}

/// Shorten `text`; `saved` is where the full text was written.
fn shorten(text: &str, saved: &str, limit: usize) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > HEAD_LINES + TAIL_LINES {
        let cut = lines.len() - HEAD_LINES - TAIL_LINES;
        let head: Vec<String> = lines[..HEAD_LINES].iter().map(|l| clip_line(l)).collect();
        let tail: Vec<String> = lines[lines.len() - TAIL_LINES..].iter().map(|l| clip_line(l)).collect();
        let (head, tail) = (head.join("\n"), tail.join("\n"));
        let mark = note(cut, "lines", saved, HEAD_LINES + 1, HEAD_LINES + cut);
        // 100 long lines can still be big: then cut by characters instead.
        if head.chars().count() + mark.chars().count() + tail.chars().count() <= limit {
            let errors = errors_in(&lines[HEAD_LINES..HEAD_LINES + cut], HEAD_LINES + 1);
            return format!("{head}\n{mark}{errors}\n{tail}");
        }
    }
    // Scale to the limit so a small HIVE_TRIM_LIMIT never keeps more than it allows.
    let head = clip_end(text, HEAD_CHARS.min(limit * 3 / 5));
    let tail = clip_start(text, TAIL_CHARS.min(limit * 2 / 5));
    let cut = text.chars().count().saturating_sub(head.chars().count() + tail.chars().count());
    // The lines the cut touches, the partly shown ones included.
    let from = head.matches('\n').count() + 1;
    let to = (lines.len() - tail.matches('\n').count()).max(from);
    let errors = errors_in(&lines[from - 1..to], from);
    format!("{head}\n{}{errors}\n{tail}", note(cut, "chars", saved, from, to))
}

/// Write the full text, then drop saved copies that are old or over the size cap.
fn save(text: &str, id: &str) -> Option<PathBuf> {
    let d = dir();
    std::fs::create_dir_all(&d).ok()?;
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(40).collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.as_millis())
        .unwrap_or(0);
    let mut path = d.join(format!("{stamp}-{id}.txt"));
    let mut n = 0;
    while path.exists() {
        n += 1;
        path = d.join(format!("{stamp}-{id}-{n}.txt"));
    }
    std::fs::write(&path, text).ok()?;
    prune(&d, &path, KEEP_SECS, KEEP_BYTES);
    Some(path)
}

/// Delete `.txt` copies older than `max_age` seconds, then the oldest ones over `max_bytes`.
/// `new` (just written) always stays.
fn prune(d: &std::path::Path, new: &std::path::Path, max_age: u64, max_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
    let mut total = std::fs::metadata(new).map_or(0, |m| m.len());
    for (t, len, p) in files {
        if p == new {
            continue;
        }
        total += len;
        if total > max_bytes || t.elapsed().is_ok_and(|a| a.as_secs() > max_age) {
            let _ = std::fs::remove_file(p);
        }
    }
}

// ---- which shell commands are file reads --------------------------------------

/// The first pipeline stage of each statement of a command, and whether it sends its output to a
/// file or takes a here-document.
fn statements(cmd: &str) -> Vec<(Vec<String>, bool)> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let (mut words, mut word): (Vec<String>, String) = (Vec::new(), String::new());
    let (mut quote, mut redirect, mut piped) = (None::<char>, false, false);
    let mut here: Vec<String> = Vec::new();
    let mut i = 0;
    while i <= chars.len() {
        let c = chars.get(i).copied().unwrap_or('\n');
        let next = chars.get(i + 1).copied();
        if let Some(q) = quote {
            if i < chars.len() {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' && next == Some('"') {
                    word.push('"');
                    i += 1;
                } else {
                    word.push(c);
                }
                i += 1;
                continue;
            }
        }
        let end = c == ';' || c == '\n' || (c == '&' && next == Some('&')) || (c == '|' && next == Some('|'));
        if end || c == '|' || c == ' ' || c == '\t' || c == '\r' {
            if !word.is_empty() {
                if !piped {
                    words.push(std::mem::take(&mut word));
                }
                word.clear();
            }
            if end {
                if !words.is_empty() {
                    out.push((std::mem::take(&mut words), redirect));
                }
                (redirect, piped) = (false, false);
                if c == '&' || (c == '|' && next == Some('|')) {
                    i += 1;
                }
                // Here-document bodies are data, not commands.
                if c == '\n' {
                    for delim in here.drain(..) {
                        while i + 1 < chars.len() {
                            let from = i + 1;
                            let to = chars[from..].iter().position(|c| *c == '\n').map_or(chars.len(), |n| from + n);
                            i = to;
                            if chars[from..to].iter().collect::<String>().trim() == delim {
                                break;
                            }
                        }
                    }
                }
            } else if c == '|' {
                piped = true;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == '#' && word.is_empty() {
            while chars.get(i + 1).is_some_and(|c| *c != '\n') {
                i += 1;
            }
        } else if c == '<' && next == Some('<') && chars.get(i + 2) != Some(&'<') {
            let delim: String = chars[i + 2..]
                .iter()
                .skip_while(|c| matches!(c, '-' | ' ' | '\'' | '"' | '\\'))
                .take_while(|c| c.is_alphanumeric() || **c == '_')
                .collect();
            if !delim.is_empty() {
                here.push(delim);
                redirect |= !piped;
            }
            i += 1;
        } else if c == '>' {
            // `2>` and `>&2` leave stdout where it is.
            if !piped && word != "2" && next != Some('&') {
                redirect = true;
            }
            if word == "2" || word == "1" || word == "&" {
                word.clear();
            }
            // The target is not an argument of the command.
            let mut j = i + 1;
            while matches!(chars.get(j), Some('>' | '&' | ' ')) {
                j += 1;
            }
            while chars.get(j).is_some_and(|c| !matches!(c, ' ' | '\n' | ';' | '|' | '&')) {
                j += 1;
            }
            i = j;
            continue;
        } else {
            word.push(c);
        }
        i += 1;
    }
    out
}

/// Does this one command print file content: cat, sed -n, head, tail, type, Get-Content,
/// `git diff`/`show`, or a grep/rg with context lines on named files.
fn reads_files(words: &[String]) -> bool {
    let mut w = words.iter().map(String::as_str).skip_while(|w| {
        matches!(*w, "do" | "then" | "else" | "{" | "(" | "&" | "sudo" | "time" | "nice" | "timeout" | "command" | "=")
            || w.starts_with('$')
            || w.chars().all(|c| c.is_ascii_digit())
            || w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    });
    let Some(head) = w.next() else { return false };
    let head = head.trim_start_matches(['(', '{', '&']).rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
    let head = head.strip_suffix(".exe").unwrap_or(&head);
    let args: Vec<&str> = w.collect();
    match head {
        "cat" | "head" | "tail" | "type" | "nl" | "bat" | "gc" | "get-content" => true,
        "sed" => args.iter().any(|a| (a.starts_with('-') && !a.starts_with("--") && a.contains('n')) || *a == "--quiet" || *a == "--silent"),
        "git" => {
            let mut a = args.iter();
            while let Some(x) = a.next() {
                if *x == "-C" || *x == "-c" {
                    a.next();
                } else if !x.starts_with('-') {
                    return *x == "diff" || *x == "show";
                }
            }
            false
        }
        "grep" | "rg" => {
            let (mut context, mut positional, mut pattern_flag) = (false, 0, false);
            let mut a = args.iter();
            while let Some(x) = a.next() {
                if let Some(long) = x.strip_prefix("--") {
                    context |= long.starts_with("context") || long.starts_with("after-context") || long.starts_with("before-context");
                } else if let Some(short) = x.strip_prefix('-').filter(|s| !s.is_empty()) {
                    let letters = short.trim_end_matches(|c: char| c.is_ascii_digit());
                    context |= letters.contains(['A', 'B', 'C']);
                    pattern_flag |= letters.ends_with('e');
                    // A flag whose value is the next word.
                    if letters.len() == short.len() && letters.ends_with(['A', 'B', 'C', 'e', 'g', 't', 'm']) {
                        a.next();
                    }
                } else {
                    positional += 1;
                }
            }
            context && positional >= if pattern_flag { 1 } else { 2 }
        }
        _ => false,
    }
}

/// Put on top of a file read that was cut, so nobody takes it for the whole file.
const CUT_READ: &str = "[Hive: this file read is NOT complete, its middle is missing; the line below that starts with \"[Hive trimmed\" says which lines and how to read them]\n";

/// A command whose output must arrive whole.
fn is_file_read(cmd: &str) -> bool {
    statements(cmd).iter().any(|(words, redirect)| !redirect && reads_files(words))
}

/// Trim one string field when it is over the limit.
fn trim_text(text: &str, limit: usize, id: &str) -> Option<String> {
    if text.chars().count() <= limit {
        return None;
    }
    let path = save(text, id)?;
    let out = shorten(text, &path.display().to_string(), limit);
    // Never hand back something as big as the original (tiny limit, text barely over it).
    if out.len() >= text.len() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(out)
}

/// The full hook reply for this input, or None when nothing should change.
pub fn respond(input: &str, limit: usize) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    if v.get("hook_event_name").and_then(Value::as_str).is_some_and(|e| e != "PostToolUse") {
        return None;
    }
    let tool = v.get("tool_name")?.as_str()?;
    if !eligible(tool) {
        return None;
    }
    if let Some(input) = v.get("tool_input") {
        // Reading a saved copy back must give all of it; file reads and diffs must be exact.
        if input.to_string().contains("hive-trim") {
            return None;
        }
    }
    let read = !tool.starts_with("mcp__") && v.pointer("/tool_input/command").and_then(Value::as_str).is_some_and(is_file_read);
    let limit = if read { limit.max(READ_LIMIT) } else { limit };
    let trim_text = |s: &str, limit: usize, id: &str| {
        let cut = trim_text(s, limit, id)?;
        Some(if read { format!("{CUT_READ}{cut}") } else { cut })
    };
    let id = v.get("tool_use_id").and_then(Value::as_str).unwrap_or("call");
    let resp = v.get("tool_response")?;
    // Claude Code already saved this output and swapped in a preview: leave it alone.
    if resp.get("persistedOutputPath").and_then(Value::as_str).is_some_and(|p| !p.is_empty()) {
        return None;
    }
    let new: Value = match resp {
        // A failed call is the error text; an MCP result may also be plain text.
        Value::String(s) => Value::String(trim_text(s, limit, id)?),
        // MCP content blocks: trim each text block, keep the rest as it is.
        Value::Array(blocks) => {
            let mut changed = false;
            let out: Vec<Value> = blocks
                .iter()
                .map(|b| {
                    let t = b.get("text").and_then(Value::as_str);
                    if let (Some("text"), Some(t)) = (b.get("type").and_then(Value::as_str), t) {
                        if let Some(n) = trim_text(t, limit, id) {
                            changed = true;
                            let mut b2 = b.clone();
                            b2["text"] = Value::String(n);
                            return b2;
                        }
                    }
                    b.clone()
                })
                .collect();
            if !changed {
                return None;
            }
            Value::Array(out)
        }
        // Bash and PowerShell: {stdout, stderr, interrupted, isImage}. Keep every other field.
        Value::Object(o) if o.get("stdout").is_some_and(Value::is_string) => {
            if o.get("isImage").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let mut o2 = o.clone();
            let mut changed = false;
            for key in ["stdout", "stderr"] {
                if let Some(s) = o.get(key).and_then(Value::as_str) {
                    if let Some(n) = trim_text(s, limit, &format!("{id}-{key}")) {
                        o2.insert(key.into(), Value::String(n));
                        changed = true;
                    }
                }
            }
            if !changed {
                return None;
            }
            Value::Object(o2)
        }
        _ => return None,
    };
    Some(
        json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": new}})
            .to_string(),
    )
}

/// `--trim-hook`: never fails, never blocks; bad input prints nothing.
pub fn cli() {
    crate::hooks::arm_watchdog(crate::hooks::PROCESS_DEADLINE);
    let buf = crate::hooks::read_bounded(std::io::stdin(), crate::hooks::STDIN_DEADLINE);
    let input = String::from_utf8_lossy(&buf);
    if let Some(out) = respond(&input, limit()) {
        // A closed pipe must not panic: the build aborts on panic and the hook would exit non-zero.
        let _ = crate::fsutil::outln(&out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hive-trim-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::env::set_var("HIVE_TRIM_DIR", &d);
        d
    }

    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i} {}", "x".repeat(20))).collect::<Vec<_>>().join("\n")
    }

    fn hook(tool: &str, resp: Value) -> String {
        json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": {},
               "tool_response": resp, "tool_use_id": "toolu_01ABC"})
        .to_string()
    }

    fn updated(out: &str) -> Value {
        let v: Value = serde_json::from_str(out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        v["hookSpecificOutput"]["updatedToolOutput"].clone()
    }

    #[test]
    fn bash_over_limit_keeps_head_and_tail() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("bash");
        let full = lines(1000);
        let inp = hook("Bash", json!({"stdout": full, "stderr": "", "interrupted": false, "isImage": false}));
        let out = respond(&inp, 12_000).expect("trimmed");
        let u = updated(&out);
        let s = u["stdout"].as_str().unwrap();
        assert!(s.starts_with("line 1 "));
        assert!(s.contains("line 60 "));
        assert!(!s.contains("line 61 "));
        assert!(s.contains("line 961 "));
        assert!(s.ends_with(&format!("line 1000 {}", "x".repeat(20))));
        assert!(s.contains("[Hive trimmed 900 lines; full output saved to "));
        assert_eq!(u["stderr"], "");
        assert_eq!(u["interrupted"], false);
        assert_eq!(u["isImage"], false);
        // The saved file holds everything.
        let saved: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(std::fs::read_to_string(saved[0].path()).unwrap(), full);
        assert!(s.contains(&saved[0].path().display().to_string()));
    }

    #[test]
    fn small_limit_never_grows_the_text() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("small");
        // 5000 chars in 30 lines, limit 2000: result must be shorter than the input.
        let text = (0..30).map(|i| format!("{i:02} {}", "y".repeat(163))).collect::<Vec<_>>().join("
");
        assert!(text.len() > 2000 && text.len() < 10_000);
        let inp = hook("Bash", json!({"stdout": text, "stderr": "", "interrupted": false, "isImage": false}));
        let u = updated(&respond(&inp, 2000).expect("trimmed"));
        let s = u["stdout"].as_str().unwrap();
        assert!(s.len() < text.len(), "{} !< {}", s.len(), text.len());
        assert!(!s.contains("trimmed 0 chars"));
        // 150 lines, 8000 chars, limit 3000.
        let text2 = (0..150).map(|i| format!("{i:03} {}", "z".repeat(49))).collect::<Vec<_>>().join("
");
        let inp = hook("Bash", json!({"stdout": text2, "stderr": "", "interrupted": false, "isImage": false}));
        let u = updated(&respond(&inp, 3000).expect("trimmed"));
        assert!(u["stdout"].as_str().unwrap().len() < text2.len());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn barely_over_tiny_limit_is_left_alone() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("barely");
        // Over the limit by 10 chars: the note alone would make it bigger, so no change, no file.
        let text = "a".repeat(110);
        let inp = hook("Bash", json!({"stdout": text, "stderr": "", "interrupted": false, "isImage": false}));
        assert!(respond(&inp, 100).is_none());
        assert!(!d.exists() || std::fs::read_dir(&d).unwrap().count() == 0);
    }

    #[test]
    fn powershell_works_like_bash() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        temp("ps");
        let inp = hook("PowerShell", json!({"stdout": lines(500), "stderr": "warn", "interrupted": false, "isImage": false}));
        let u = updated(&respond(&inp, 12_000).expect("trimmed"));
        assert!(u["stdout"].as_str().unwrap().contains("[Hive trimmed 400 lines"));
        assert_eq!(u["stderr"], "warn");
    }

    #[test]
    fn under_limit_prints_nothing() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("under");
        let inp = hook("Bash", json!({"stdout": lines(100), "stderr": "", "interrupted": false, "isImage": false}));
        assert!(respond(&inp, 12_000).is_none());
        assert!(!d.exists());
    }

    #[test]
    fn read_edit_write_are_never_trimmed() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("never");
        for t in ["Read", "Edit", "Write", "Grep", "Glob", "WebFetch", "Agent"] {
            let inp = hook(t, json!(lines(2000)));
            assert!(respond(&inp, 1000).is_none(), "{t}");
        }
        assert!(!d.exists());
    }

    #[test]
    fn mcp_string_and_blocks() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        temp("mcp");
        let inp = hook("mcp__reports__run_sql", json!(lines(600)));
        let u = updated(&respond(&inp, 12_000).expect("string"));
        assert!(u.as_str().unwrap().contains("[Hive trimmed 500 lines"));
        let inp = hook(
            "mcp__x__y",
            json!([{"type": "text", "text": lines(600)}, {"type": "image", "data": "abc"}]),
        );
        let u = updated(&respond(&inp, 12_000).expect("blocks"));
        assert!(u[0]["text"].as_str().unwrap().contains("[Hive trimmed 500 lines"));
        assert_eq!(u[1]["type"], "image");
        // Short blocks stay as they are.
        let inp = hook("mcp__x__y", json!([{"type": "text", "text": "short"}]));
        assert!(respond(&inp, 12_000).is_none());
    }

    #[test]
    fn few_long_lines_are_cut_by_characters() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        temp("long");
        let blob = "a".repeat(100_000);
        let inp = hook("Bash", json!({"stdout": blob, "stderr": "", "interrupted": false, "isImage": false}));
        let u = updated(&respond(&inp, 12_000).expect("trimmed"));
        let s = u["stdout"].as_str().unwrap();
        assert!(s.len() < 11_000, "{}", s.len());
        assert!(s.contains("[Hive trimmed 90000 chars; full output saved to "));
    }

    #[test]
    fn image_and_bad_input_are_left_alone() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        temp("bad");
        let inp = hook("Bash", json!({"stdout": lines(900), "stderr": "", "interrupted": false, "isImage": true}));
        assert!(respond(&inp, 100).is_none());
        assert!(respond("not json", 100).is_none());
        assert!(respond("", 100).is_none());
        assert!(respond("{}", 100).is_none());
        let other = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_response": lines(900)}).to_string();
        assert!(respond(&other, 100).is_none());
    }

    #[test]
    fn persisted_output_is_left_alone() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("persisted");
        let inp = hook("Bash", json!({"stdout": lines(1000), "stderr": "", "interrupted": false, "isImage": false,
            "persistedOutputPath": "/tmp/out.txt", "persistedOutputSize": 40000}));
        assert!(respond(&inp, 12_000).is_none());
        assert!(!d.exists() || std::fs::read_dir(&d).unwrap().count() == 0);
    }

    #[test]
    fn empty_or_missing_persisted_path_still_trims() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        for (tag, extra) in [("pmiss", json!({})), ("pnull", json!({"persistedOutputPath": null})),
                             ("pempty", json!({"persistedOutputPath": ""}))] {
            let d = temp(tag);
            let mut r = json!({"stdout": lines(1000), "stderr": "", "interrupted": false, "isImage": false});
            for (k, v) in extra.as_object().unwrap() {
                r[k] = v.clone();
            }
            assert!(respond(&hook("Bash", r), 12_000).is_some(), "{tag}");
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "{tag}");
        }
    }

    fn aged(p: &std::path::Path, secs: u64) {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn file_reads_and_diffs_are_left_whole() {
        for c in [
            "cat src/main.rs",
            "cd /a/x && cat y.rs",
            "cd x; sed -n '1,200p' a.rs | head -50",
            "head -c 4000 a.json",
            "echo ==; tail -n 300 log.txt",
            "type notes.txt",
            "Get-Content -LiteralPath 'C:\\a b\\c.md' | Select-Object -Skip 5",
            "$x = Get-Content f.txt; $x",
            "for f in a b; do cat $f; done",
            "git diff",
            "cd r && git -C sub --no-pager show HEAD~1 -- a.rs",
            "rg -n -A3 -B2 'fn main' src/main.rs",
            "grep -rnC 5 pattern src/",
            "grep --context=4 -e pat file.c",
            "python gen.py > o.txt; cat o.txt",
            "cat a.txt 2>/dev/null",
            "LANG=C timeout 10 /usr/bin/cat.exe a",
        ] {
            assert!(is_file_read(c), "{c}");
        }
        for c in [
            "cargo test --release 2>&1 | tail -50",
            "cargo build && ls",
            "rg -n pattern src",
            "rg -C3 pattern",
            "grep -n 'a;cat b' file",
            "cat a b > joined.txt",
            "cat > run.py <<'EOF'\ncat = 1\ncat x\nEOF\npython run.py",
            "git log --oneline",
            "git commit -m 'git diff'",
            "sed -i s/a/b/ f",
            "echo 'cat x'",
            "# it's here\nls",
        ] {
            assert!(!is_file_read(c), "{c}");
        }
    }

    #[test]
    fn respond_skips_reads_and_the_saved_folder() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("skip");
        let with = |tool: &str, input: Value| {
            json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": input, "tool_use_id": "t",
                   "tool_response": {"stdout": lines(1000), "stderr": ""}})
            .to_string()
        };
        for input in [json!({"command": "cd x && cat y"}), json!({"command": "rg foo C:/Temp/hive-trim/1-t.txt"})] {
            assert!(respond(&with("Bash", input.clone()), 12_000).is_none(), "{input}");
        }
        assert!(respond(&with("mcp__fs__read", json!({"path": "C:/Temp/hive-trim/1.txt"})), 12_000).is_none());
        assert!(respond(&with("PowerShell", json!({"command": "Get-Content a.log -Tail 1000"})), 500).is_none(), "a small HIVE_TRIM_LIMIT is not for reads");
        assert!(!d.exists());
        assert!(respond(&with("Bash", json!({"command": "cargo test"})), 12_000).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn line_range_reads_are_whole_to_30k_and_never_cut_silently() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("range");
        let ask = |tool: &str, cmd: &str, out: &str| {
            respond(&json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": {"command": cmd}, "tool_use_id": "t",
                            "tool_response": {"stdout": out, "stderr": ""}}).to_string(), 12_000)
        };
        let (fits, over) = ("é".repeat(READ_LIMIT), lines(1200));
        assert!(over.chars().count() > READ_LIMIT);
        for (tool, cmd) in [
            ("Bash", "sed -n 10,900p src/a.rs"),
            ("Bash", "sed -n '10,900p;900q' src/a.rs"),
            ("Bash", "head -n 900 a.txt"),
            ("Bash", "head -900 a.txt"),
            ("Bash", "tail -n 900 a.txt"),
            ("Bash", "tail -n +40 a.txt | head -n 900"),
            ("PowerShell", "Get-Content a.txt -TotalCount 900"),
            ("PowerShell", "Get-Content -Path 'C:\\x y\\a.txt' -Tail 900"),
            ("PowerShell", "(Get-Content a.txt)[10..900]"),
        ] {
            assert!(ask(tool, cmd, &fits).is_none(), "{cmd}");
            let u = updated(&ask(tool, cmd, &over).expect(cmd));
            let s = u["stdout"].as_str().unwrap();
            assert!(s.starts_with("[Hive: this file read is NOT complete"), "{cmd}");
            assert!(s.contains("[Hive trimmed ") && s.contains("read them with: sed -n '"), "{cmd}");
        }
        // Other output keeps the usual limit and has no such line.
        let u = updated(&ask("Bash", "cargo test | tail -n 900", &over).unwrap());
        assert!(u["stdout"].as_str().unwrap().starts_with("line 1 "));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hidden_error_lines_and_range_are_shown() {
        let mut all: Vec<String> = (1..=1000).map(|i| format!("line {i}")).collect();
        all[99] = "error[E0308]: mismatched types".into();
        all[199] = "test a::b ... FAILED".into();
        all[299] = "thread 'x' panicked at src/a.rs:1".into();
        let out = shorten(&all.join("\n"), "S", 12_000);
        assert!(out.contains("[Hive trimmed 900 lines; full output saved to S; hidden: lines 61-960"));
        for want in ["100: error[E0308]", "200: test a::b ... FAILED", "300: thread 'x' panicked"] {
            assert!(out.contains(want), "{want}");
        }
        assert!(crate::usage_proof::is_trim_marker(&out));
        // At most 40 of them.
        let many = vec!["error: x"; 500].join("\n");
        assert!(shorten(&many, "S", 12_000).contains("part, 40 of 400]"));
        // Few very long lines: cut by characters, the error line still named. Non-ASCII counts as characters.
        let long = format!("{}\nerror: boom\n{}", "é".repeat(20_000), "é".repeat(20_000));
        let out = shorten(&long, "S", 12_000);
        assert!(out.contains("2: error: boom"));
        assert!(out.contains("hidden: lines 1-3"));
        assert!(out.contains(&format!("trimmed {} chars", long.chars().count() - 10_000)));
    }

    #[test]
    fn saved_copies_expire_by_age_and_size_not_count() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = temp("prune");
        let all: Vec<_> = (0..205).map(|i| save("x", &format!("id{i}")).unwrap()).collect();
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 205);
        aged(&all[0], KEEP_SECS + 60);
        aged(&all[1], KEEP_SECS - 600);
        let new = save("x", "last").unwrap();
        assert!(!all[0].exists() && all[1].exists() && new.exists());
        // Over the size cap the oldest go first; the new one stays even when it alone fills it.
        prune(&d, &new, KEEP_SECS, 3);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
        assert!(new.exists() && !all[1].exists());
        prune(&d, &new, KEEP_SECS, 0);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn limit_env_and_default() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("HIVE_TRIM_LIMIT");
        assert_eq!(limit(), 12_000);
        std::env::set_var("HIVE_TRIM_LIMIT", "500");
        assert_eq!(limit(), 500);
        std::env::set_var("HIVE_TRIM_LIMIT", "junk");
        assert_eq!(limit(), 12_000);
        std::env::remove_var("HIVE_TRIM_LIMIT");
    }
}
