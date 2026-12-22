//! `Hive.exe --idle [hours]`: Claude Desktop Code chats that have been quiet for a while and the
//! memory each one holds (its claude.exe plus the MCP servers and tools under it). Read only:
//! Hive never ends a chat's processes. The safe way to free one is Claude's own archive
//! (see README, "Idle chats").
//!
//! A chat's process is the `claude.exe ... --output-format stream-json` that Claude Desktop starts
//! under its window; `--session-id=<uuid>` or `--resume=<uuid>` names the conversation (the
//! `cliSessionId` in the chat's record). A process with neither is a spare Desktop keeps warm for
//! the next new chat. Idle time is the newer of the transcript's last write and the record's
//! last activity.

use std::collections::HashMap;
use std::path::Path;

use crate::config::Config;
use crate::procs::{self, Proc};
use crate::{claude, time};

pub const DEFAULT_HOURS: f64 = 6.0;

pub struct Idle {
    pub account: String,
    pub title: String,
    pub pid: u32,
    pub idle_hours: f64,
    pub bytes: u64,
    pub procs: usize,
}

/// `--resume=<id>` or `--session-id=<id>` in a command line.
pub fn session_of(cmd: &str) -> Option<String> {
    for key in ["--session-id=", "--resume="] {
        if let Some(i) = cmd.find(key) {
            let id: String = cmd[i + key.len()..].chars().take_while(|c| c.is_ascii_hexdigit() || *c == '-').collect();
            if id.len() == 36 {
                return Some(id);
            }
        }
    }
    None
}

/// Seconds since the transcript of `session` was last written, if one exists under `projects`.
fn transcript_age(projects: &Path, session: &str, now: u64) -> Option<u64> {
    let name = format!("{session}.jsonl");
    for e in std::fs::read_dir(projects).ok()?.flatten() {
        if let Ok(m) = std::fs::metadata(e.path().join(&name)) {
            let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            return Some(now.saturating_sub(t));
        }
    }
    None
}

/// Every chat process of every open Claude account, idle at least `min_hours`, biggest first.
/// The second value is the spare (unclaimed) processes: (count, bytes).
pub fn scan(cfg: &Config, procs: &[Proc], min_hours: f64) -> (Vec<Idle>, (usize, u64)) {
    let now = time::now();
    let projects = claude::projects_dir();
    let mains = procs::main_pids(cfg, procs);
    let mut out = Vec::new();
    let mut spare = (0usize, 0u64);
    for a in &cfg.accounts {
        let Some(&main) = mains.get(&a.name) else { continue };
        let titles: HashMap<String, (String, u64)> = claude::chats(cfg, a).into_iter().map(|c| (c.cli, (c.title, c.last))).collect();
        for (pid, _) in procs::tree(procs, main, &procs::skip_list(&mains, main)) {
            if !procs.iter().any(|p| p.pid == pid && p.name.eq_ignore_ascii_case("claude.exe")) {
                continue;
            }
            let Some(cmd) = procs::command_line(pid) else { continue };
            if !cmd.contains("stream-json") || cmd.contains("--type=") {
                continue;
            }
            let tree = procs::tree(procs, pid, &[std::process::id()]);
            let bytes: u64 = tree.iter().map(|(p, _)| procs::private_bytes(*p)).sum();
            let Some(sid) = session_of(&cmd) else {
                spare.0 += 1;
                spare.1 += bytes;
                continue;
            };
            let (title, last_ms) = titles.get(&sid).cloned().unwrap_or_else(|| (format!("(no record) {}", &sid[..8]), 0));
            // Newest sign of life: transcript write or record activity. Unknown counts as busy.
            let ages = [transcript_age(&projects, &sid, now), (last_ms > 0).then(|| now.saturating_sub(last_ms / 1000))];
            let Some(age) = ages.into_iter().flatten().min() else { continue };
            let idle_hours = age as f64 / 3600.0;
            if idle_hours >= min_hours {
                out.push(Idle { account: a.name.clone(), title, pid, idle_hours, bytes, procs: tree.len() });
            }
        }
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    (out, spare)
}

pub fn mb(bytes: u64) -> u64 {
    bytes >> 20
}

pub fn render(list: &[Idle], spare: (usize, u64), hours: f64) -> String {
    let mut s = String::new();
    let total: u64 = list.iter().map(|i| i.bytes).sum();
    let w = list.iter().map(|i| i.account.chars().count()).max().unwrap_or(0).max(7);
    s.push_str(&format!("{:<w$} {:>6} {:>8} {:>5} {:>8}  {}\n", "ACCOUNT", "IDLE h", "MB", "PROCS", "PID", "CHAT"));
    for i in list {
        let title: String = i.title.chars().take(60).collect();
        s.push_str(&format!("{:<w$} {:>6.1} {:>8} {:>5} {:>8}  {}\n", i.account, i.idle_hours, mb(i.bytes), i.procs, i.pid, title));
    }
    s.push_str(&format!("{} chats idle {hours} h or more hold {} MB in total (read only, nothing was ended)\n", list.len(), mb(total)));
    if spare.0 > 0 {
        s.push_str(&format!("plus {} spare Claude processes with no chat yet holding {} MB (Desktop keeps them warm)\n", spare.0, mb(spare.1)));
    }
    s.push_str("Pinned and working chats cannot be told apart from files: check the sidebar, then archive from Claude (archiving ends a chat's process and keeps the chat).\n");
    s
}

pub fn cli(args: &[String]) {
    crate::console();
    let hours = args.first().and_then(|a| a.parse::<f64>().ok()).filter(|h| *h >= 0.0).unwrap_or(DEFAULT_HOURS);
    let Some(cfg) = crate::load() else { return };
    let procs = procs::list();
    let (list, spare) = scan(&cfg, &procs, hours);
    print!("{}", render(&list, spare, hours));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_come_from_either_flag() {
        let id = "11111111-2222-3333-4444-555555555555";
        assert_eq!(session_of(&format!("x.exe --resume={id} --foo")).as_deref(), Some(id));
        assert_eq!(session_of(&format!("x.exe --a --session-id={id}")).as_deref(), Some(id));
        assert_eq!(session_of("x.exe --output-format stream-json --await-claim"), None);
        assert_eq!(session_of("x.exe --resume=short"), None);
    }

    #[test]
    fn render_totals_and_sorts_as_given() {
        let l = vec![
            Idle { account: "Team".into(), title: "A".into(), pid: 1, idle_hours: 9.5, bytes: 600 << 20, procs: 4 },
            Idle { account: "Max".into(), title: "B".into(), pid: 2, idle_hours: 7.0, bytes: 400 << 20, procs: 2 },
        ];
        let r = render(&l, (2, 800 << 20), 6.0);
        assert!(r.contains("2 chats idle 6 h or more hold 1000 MB"));
        assert!(r.contains("plus 2 spare") && r.contains("800 MB"));
    }
}
