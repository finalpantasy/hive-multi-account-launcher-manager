//! Skein (working name): a tray app that opens several Claude Desktop accounts
//! side by side, each in its own profile folder.
//!
//!   Hive.exe                           tray icon and flyout (or show the flyout if already running)
//!   Hive.exe           --startup       tray icon, wait for Google Drive, open startup accounts
//!   Hive.exe           --add-account   tray icon plus the Add account form
//!   Hive.exe           --open <name>   open one account and exit
//!   Hive.exe           --open-all      open every account and exit
//!   Hive.exe           --quit <name>   close that account's window completely
//!   Hive.exe           --save-layout   remember where each open Claude window is
//!   Hive.exe           --restore-layout  put the open windows back where they were saved
//!   Hive.exe           --event stop|notify   (run by Claude Code hooks) record a chat alert
//!   Hive.exe           --inbox post|read|hook   worker inbox file
//!   Hive.exe           --hook-entry    print the hooks to add to Claude Code's settings.json
//!   Hive.exe           --status        print each account's state
//!   Hive.exe           --idle [hours]  list Code chats idle that long, with the memory each holds (read only)

#![windows_subsystem = "windows"]

/// The app's name everywhere it is shown. One place to change it.
pub const APP_NAME: &str = "Hive";

mod bridge;
mod antigravity;
mod card;
mod chatmove;
mod claude;
mod codex;
mod config;
mod context;
mod demo;
mod doctor;
mod events;
mod fsutil;
mod hooks;
mod idle;
mod ioprof;
mod leak;
mod inbox;
mod kimi;
mod launcher;
mod layout;
mod memory;
mod nudge;
mod procs;
mod queue;
mod runner;
mod sound;
mod stats;
mod time;
mod trim;
mod usage_proof;
mod tags;
mod taskbar;
mod tray;
mod ui;
mod watch;
mod win;
mod private_workspace;

use std::path::PathBuf;

use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A data file next to the exe. The app was "Claude Accounts" until 2026-10-15 and
/// "Switchboard" until 2026-10-16: a file still under an old name is moved to the new one
/// the first time it's needed.
pub fn data_file(name: &str) -> PathBuf {
    let p = exe_dir().join(name);
    if !p.exists() {
        if let Some(rest) = name.strip_prefix("hive") {
            for prefix in OLD_PREFIXES {
                let old = exe_dir().join(format!("{prefix}{rest}"));
                if old.exists() {
                    // If the move fails (the file is locked), keep using the old file:
                    // never start over with a new empty one.
                    if std::fs::rename(&old, &p).is_err() {
                        return old;
                    }
                    break;
                }
            }
        }
    }
    p
}

/// What data file names started with before, newest first.
const OLD_PREFIXES: [&str; 2] = ["switchboard", "claude-accounts"];

/// File names the app had before it was called Hive. Identical copies are kept under
/// them, since other programs may call them: Claude Code hooks, Codex's hooks (trusted by
/// their exact command) and notify setting, pinned taskbar buttons.
pub const OLD_EXES: [&str; 2] = ["Switchboard.exe", "ClaudeAccounts.exe"];

pub fn config_path() -> PathBuf {
    data_file("hive.json")
}

pub fn log_path() -> PathBuf {
    data_file("hive.log")
}

pub fn log(msg: &str) {
    use std::io::Write;
    let path = log_path();
    if std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    let new = !path.exists();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        if new {
            // A UTF-8 mark, so Notepad and PowerShell 5 show non-ASCII titles right.
            let _ = f.write_all(b"\xEF\xBB\xBF");
        }
        let _ = writeln!(f, "{} {}", win::timestamp(), msg);
    }
}

/// A panic ends Hive at once (panic = "abort") and nobody sees stderr: say where in hive.log first.
fn log_panics() {
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("crash: {}", info.to_string().replace('\n', " ")));
        old(info);
    }));
}

fn console() {
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn load() -> Option<config::Config> {
    match config::Config::load_or_migrate(&config_path()) {
        Ok(c) => Some(c),
        Err(e) => {
            println!("settings error: {e}");
            None
        }
    }
}

fn cli_status() {
    console();
    let Some(cfg) = load() else { return };
    let w = cfg.accounts.iter().map(|a| a.name.chars().count()).max().unwrap_or(0).max(7);
    println!("{:<w$} {:<26} {:<8} {:<5} {:<6} {}", "ACCOUNT", "STATE", "STARTUP", "KEEP", "CHROME", "FOLDER");
    for a in &cfg.accounts {
        let (_, state) = claude::status(&cfg, a);
        println!(
            "{:<w$} {:<26} {:<8} {:<5} {:<6} {}",
            a.name,
            state,
            if a.startup { "yes" } else { "no" },
            if a.keep_running { "yes" } else { "no" },
            if claude::chrome_is(&cfg, a) { "yes" } else { "" },
            claude::data_dir(&cfg, a).display()
        );
    }
    if !cfg.codex.accounts.is_empty() {
        let mains = procs::main_pids(&cfg, &procs::list());
        for a in &cfg.codex.accounts {
            let state = if mains.contains_key(&a.name) { "open (Codex)" } else { "closed (Codex)" };
            println!(
                "{:<w$} {:<26} {:<8} {:<5} {:<6} {}",
                a.name,
                state,
                if a.startup { "yes" } else { "no" },
                "",
                "",
                codex::account_dir(&cfg, &a.name).display()
            );
        }
    }
    let drive = &cfg.wait_for_drive;
    println!();
    println!("Claude.exe:        {}", claude::claude_exe(&cfg).map(|p| p.display().to_string()).unwrap_or("NOT FOUND".into()));
    println!(
        "Drive wait:        {} ({}: {})",
        if drive.enabled { "on" } else { "off" },
        drive.resolved_path(),
        if claude::drive_ready(&drive.resolved_path()) { "ready" } else { "not ready" }
    );
    println!("Start with Windows: {}", if tray::startup_enabled() { "on" } else { "off" });
    println!("Settings:          {}", config_path().display());
    let next = tray::use_next(&cfg).unwrap_or_else(|| "none (every account is past the line)".into());
    println!("Use next:          {next}  [soonest reset under {}%]", cfg.use_next_below);
    let found = doctor::all(&cfg);
    println!();
    if found.is_empty() {
        println!("Setup check:       no problems found");
    }
    for p in found {
        println!("Setup check:       {p}");
    }
}

fn cli_open(names: &[String], all: bool) {
    console();
    let Some(cfg) = load() else { return };
    let list: Vec<_> = if all {
        cfg.accounts.clone()
    } else {
        let wanted = names.join(" ");
        if let Some(c) = cfg.find_codex(&wanted) {
            if let Err(e) = codex::open_account(&cfg, &c.name) {
                println!("Couldn't open {}: {e}", c.name);
            }
            return;
        }
        if wanted.eq_ignore_ascii_case("Codex") {
            codex::open(&cfg);
            return;
        }
        match cfg.find(&wanted) {
            Some(a) => vec![a.clone()],
            None => {
                println!("No account called \"{wanted}\". Accounts: {}", cfg.accounts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", "));
                return;
            }
        }
    };
    // The running tray restores a window's saved spot only when it expects that window.
    for a in list.iter().filter(|a| !claude::is_running(&cfg, a)) {
        tray::tell_expect(&a.name);
    }
    launcher::run_blocking(&cfg, list);
    for (title, text) in launcher::take_notes() {
        println!("{title}: {text}");
    }
}

/// Close one account's window completely (no confirmation: the command is the confirmation).
fn cli_quit(names: &[String]) {
    console();
    let Some(cfg) = load() else { return };
    let wanted = names.join(" ");
    match cfg.find(&wanted) {
        Some(a) => match procs::quit(&cfg, a) {
            Ok(()) => println!("Quit {}", a.name),
            Err(e) => println!("{e}"),
        },
        None => println!("No account called \"{wanted}\"."),
    }
}

/// Save or restore the window layout from the command line.
fn cli_layout(save: bool, only: &[String]) {
    console();
    let Some(mut cfg) = load() else { return };
    let base = cfg.snapshot();
    let only = only.join(" ");
    let only = (!only.is_empty()).then_some(only);
    if save {
        let (mut lay, mut saved, left_out) = layout::save(&cfg);
        if let Some(n) = &only {
            lay.slots.retain(|k, _| k.eq_ignore_ascii_case(n));
            saved.retain(|s| s.to_ascii_lowercase().starts_with(&n.to_ascii_lowercase()));
        }
        if saved.is_empty() {
            println!("No open Claude window to save.");
            return;
        }
        cfg.layout.slots.extend(lay.slots);
        cfg.layout.saved_at = lay.saved_at;
        match cfg.save_over(&config_path(), &base) {
            Ok(()) => println!("Saved: {}.{}", saved.join(", "), if left_out.is_empty() { String::new() } else { format!(" Left out (hidden or minimized): {}.", left_out.join(", ")) }),
            Err(e) => println!("Couldn't save: {e}"),
        }
    } else {
        if let Some(n) = &only {
            cfg.layout.slots.retain(|k, _| k.eq_ignore_ascii_case(n));
        }
        let (moved, closed, hidden) = layout::restore(&cfg);
        println!("Moved {moved}. Not open: {}. Hidden: {}.", closed.join(", "), hidden.join(", "));
    }
}

/// Claude windows opened from here must not inherit our output pipe: a script
/// reading our output would wait for it to close until Claude exits.
fn keep_std_handles_private() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let h = GetStdHandle(id);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Cold-search phases (card 175): `Hive.exe --bench search` times each step of the chat index
/// in this process, writing nothing. Needs hive.json and hive-chats.json next to the exe.
fn bench_search() {
    console();
    let Some(cfg) = load() else { return };
    let ms = |t: std::time::Instant| t.elapsed().as_secs_f64() * 1000.0;
    let file = data_file("hive-chats.json");
    let t = std::time::Instant::now();
    let mut cache = claude::ChatCache::load(&file);
    println!("cache load            {:>9.1} ms", ms(t));
    let t = std::time::Instant::now();
    let mut files = 0;
    for a in &cfg.accounts {
        let t1 = std::time::Instant::now();
        let n = claude::chat_files(&cfg, a).len();
        files += n;
        println!("  walk {:<18} {:>9.1} ms ({n} files)", a.name, ms(t1));
    }
    println!("walk all              {:>9.1} ms ({files} files)", ms(t));
    let t = std::time::Instant::now();
    let n: usize = cfg.accounts.iter().map(|a| claude::chats_cached(&cfg, a, &mut cache).len()).sum();
    println!("index with cache      {:>9.1} ms ({n} chats, changed={})", ms(t), cache.changed);
    let t = std::time::Instant::now();
    let mut empty = claude::ChatCache::default();
    let n: usize = cfg.accounts.iter().map(|a| claude::chats_cached(&cfg, a, &mut empty).len()).sum();
    println!("index no cache        {:>9.1} ms ({n} chats)", ms(t));
}

/// `Hive.exe --bench search-dump`: the chat index as search sees it (same order as the tray),
/// then the first 20 hits of 10 fixed queries. Read-only; for before/after diffs.
fn bench_search_dump() {
    console();
    let Some(cfg) = load() else { return };
    let mut cache = claude::ChatCache::load(&data_file("hive-chats.json"));
    let mut all: Vec<(String, claude::Chat)> = Vec::new();
    for a in &cfg.accounts {
        all.extend(claude::chats_cached(&cfg, a, &mut cache).into_iter().map(|c| (a.name.clone(), c)));
    }
    all.sort_by(|a, b| b.1.last.cmp(&a.1.last));
    println!("index {}", all.len());
    for (a, c) in &all {
        println!("{a}|{}|{}|{}|{}|{}", c.id, c.last, c.archived, c.cli, c.title);
    }
    for q in ["hive", "card", "search", "ads", "team", "fix bug", "work", "blender", "notes", "report"] {
        println!("== {q}");
        let words: Vec<&str> = q.split_whitespace().collect();
        for (a, c) in all.iter().filter(|(a, c)| words.iter().all(|w| c.title.to_lowercase().contains(w) || a.to_lowercase().contains(w))).take(20) {
            println!("{a}|{}|{}", c.id, c.title);
        }
    }
}

/// Time each piece of work the flyout does when it opens (for tuning; not in --help).
fn bench() {
    console();
    let Some(cfg) = load() else { return };
    if std::env::args().nth(2).as_deref() == Some("search-dump") {
        return bench_search_dump();
    }
    if std::env::args().nth(2).as_deref() == Some("search") {
        return bench_search();
    }
    if std::env::args().nth(2).as_deref() == Some("ticks") {
        return bench_ticks(&cfg);
    }
    let time = |label: &str, f: &mut dyn FnMut() -> usize| {
        let mut runs = Vec::new();
        let mut n = 0;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            n = f();
            runs.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!("{label:<28} {:>8.1} {:>8.1} {:>8.1} ms   ({n})", runs[0], runs[1], runs[2]);
    };
    println!("{:<28} {:>8} {:>8} {:>8}", "step", "run 1", "run 2", "run 3");
    time("process list", &mut || procs::list().len());
    time("main window per account", &mut || procs::main_pids(&cfg, &procs::list()).len());
    time("memory per account", &mut || procs::memory(&cfg).len());
    time("is_running x accounts", &mut || cfg.accounts.iter().filter(|a| claude::is_running(&cfg, a)).count());
    time("org from logs x accounts", &mut || cfg.accounts.iter().filter(|a| matches!(claude::org(&cfg, a), claude::Org::Id(_))).count());
    time("usage x accounts", &mut || cfg.accounts.iter().filter_map(|a| claude::usage(&cfg, a, None)).count());
    time("codex usage", &mut || codex::read(&cfg).map_or(0, |c| c.windows.len()));
    time("chat index (all accounts)", &mut || cfg.accounts.iter().map(|a| claude::chats(&cfg, a).len()).sum());
    let mut cache = claude::ChatCache::default();
    time("chat index, cached", &mut || cfg.accounts.iter().map(|a| claude::chats_cached(&cfg, a, &mut cache).len()).sum());
    let file = std::env::temp_dir().join("hive-bench-chats.json");
    cache.changed = true;
    cache.save(&file);
    time("chat index, after restart", &mut || {
        let mut c = claude::ChatCache::load(&file);
        cfg.accounts.iter().map(|a| claude::chats_cached(&cfg, a, &mut c).len()).sum()
    });
    let _ = std::fs::remove_file(&file);
    time("one chat title (alerts)", &mut || {
        let a = &cfg.accounts[0];
        let id = claude::chats(&cfg, a).first().map(|c| c.id.clone()).unwrap_or_default();
        let t = std::time::Instant::now();
        let n = claude::chat_title(&cfg, a, &id).map_or(0, |s| s.len());
        println!("    (title lookup alone: {:.1} ms)", t.elapsed().as_secs_f64() * 1000.0);
        n
    });
    time("setup check", &mut || doctor::problems(&cfg).len());
    bench_ticks(&cfg);
}

/// What the tray's idle timers cost per call (card 149): `Hive.exe --bench ticks` runs only these.
fn bench_ticks(cfg: &config::Config) {
    let cfg = cfg.clone();
    let time = |label: &str, f: &mut dyn FnMut() -> usize| {
        let mut runs = Vec::new();
        let mut n = 0;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            n = f();
            runs.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!("{label:<28} {:>8.1} {:>8.1} {:>8.1} ms   ({n})", runs[0], runs[1], runs[2]);
    };
    // Idle timer bodies (card 149): each averaged over 20 calls, ms per call.
    let avg = |label: &str, f: &mut dyn FnMut() -> usize| {
        let _ = f();
        let t = std::time::Instant::now();
        let mut n = 0;
        for _ in 0..20 {
            n = f();
        }
        println!("{label:<28} {:>8.2} ms/call   ({n})", t.elapsed().as_secs_f64() * 1000.0 / 20.0);
    };
    avg("tick: antigravity sig", &mut || antigravity::signature() as usize & 1);
    avg("tick: kimi sig", &mut || kimi::signature() as usize & 1);
    avg("tick: idle_secs", &mut || win::idle_secs() as usize & 1);
    avg("tick: leak sample", &mut || leak::sample(std::time::Duration::from_secs(600)).map_or(0, |s| s.procs.len()));
    avg("tick: muted chats focus", &mut || {
        let m = card::muted_chats();
        for (account, chat, _) in &m {
            if let Some(acc) = cfg.find(account) {
                let _ = claude::focused_at(&cfg, acc, chat);
            }
        }
        m.len()
    });
    avg("tick: one focused_at", &mut || {
        let a = &cfg.accounts[0];
        let id = claude::chats(&cfg, a).first().map(|c| c.id.clone()).unwrap_or_default();
        claude::focused_at(&cfg, a, &id).map_or(0, |v| v as usize & 1)
    });
    {
        let mut chats = Vec::new();
        for run in 1..=4 {
            let t = std::time::Instant::now();
            chats = antigravity::all_chats(&cfg);
            println!("{:<28} {:>8.1} ms   ({} chats, {} non-sub)", format!("agy all_chats run {run}"), t.elapsed().as_secs_f64() * 1000.0, chats.len(), chats.iter().filter(|c| !c.sub).count());
        }
        let mut w = antigravity::Watch::default();
        let t = std::time::Instant::now();
        w.update(time::now_ms(), &chats);
        println!("{:<28} {:>8.1} ms", "agy watch.update #1", t.elapsed().as_secs_f64() * 1000.0);
        let t = std::time::Instant::now();
        w.update(time::now_ms(), &chats);
        println!("{:<28} {:>8.1} ms", "agy watch.update #2", t.elapsed().as_secs_f64() * 1000.0);
        let kchats = kimi::all_chats(&cfg, 1, false);
        let mut k = kimi::Watch::default();
        let t = std::time::Instant::now();
        k.update(time::now_ms(), &kchats);
        k.update(time::now_ms(), &kchats);
        println!("{:<28} {:>8.1} ms for 2   ({} chats)", "kimi watch.update", t.elapsed().as_secs_f64() * 1000.0, kchats.len());
    }
    time("alarm scan (2-min thread)", &mut || tray::bench_scan_alarms(&cfg));
    avg("tick: tray_slot per account", &mut || procs::main_pids(&cfg, &procs::list()).values().filter_map(|&pid| taskbar::tray_slot(pid)).count());
    avg("tick: usage_samples x acc", &mut || cfg.accounts.iter().map(|a| claude::usage_samples(&cfg, a, None).len()).sum());
    avg("tick: usage+samples+limits", &mut || {
        let mut inputs = Vec::new();
        for a in &cfg.accounts {
            let org = match claude::org(&cfg, a) { claude::Org::Id(id) => Some(id), claude::Org::SignedOut => continue, claude::Org::Unknown => None };
            let Some(u) = claude::usage(&cfg, a, org.as_deref()) else { continue };
            inputs.push(stats::LimitInput { account: a.name.clone(), samples: claude::usage_samples(&cfg, a, org.as_deref()), five_reset: u.five_reset, week_reset: u.week_reset.map(|w| w.0) });
        }
        let t = std::time::Instant::now();
        stats::record_and_log(&exe_dir(), &inputs, time::now(), &|_m: &str| {});
        println!("    (record_and_log alone: {:.1} ms, {} samples)", t.elapsed().as_secs_f64() * 1000.0, inputs.iter().map(|i| i.samples.len()).sum::<usize>());
        inputs.len()
    });
}

fn cli_move_chats(args: &[String]) {
    console();
    let Some(cfg) = load() else { return };
    let flag = |f: &str| args.iter().any(|a| a.eq_ignore_ascii_case(f));
    let only = args.iter().position(|a| a == "--only").and_then(|i| args.get(i + 1)).map(|s| s.as_str());
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with("--") && Some(a.as_str()) != only).collect();
    let (Some(from), Some(to)) = (names.first().and_then(|n| cfg.find(n)), names.get(1).and_then(|n| cfg.find(n))) else {
        println!("Usage: --move-chats <from> <to> [--only local_id] [--include-work] [--go]");
        return;
    };
    match chatmove::plan(&cfg, from, to, flag("--include-work"), only) {
        Err(e) => println!("{e}"),
        Ok(p) => {
            println!("{} -> {}\n  {}", p.from.display(), p.to.display(), chatmove::describe(&p));
            if flag("--go") {
                println!("{}", chatmove::apply(&p).unwrap_or_else(|e| e));
            } else {
                println!("Dry run. Add --go to copy.");
            }
        }
    }
}

fn main() {
    keep_std_handles_private();
    log_panics();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map(|s| s.to_ascii_lowercase());
    match first.as_deref() {
        Some("--bridge") => bridge::cli(&args[1..]),
        Some("--status") => cli_status(),
        Some("--context") => context::cli(&args[1..]),
        Some("--idle") => idle::cli(&args[1..]),
        Some("--ioprofile") => {
            console();
            if let Some(cfg) = load() {
                ioprof::cli(&args[1..], &cfg);
            }
        }
        Some("--doctor") => {
            console();
            if let Some(cfg) = load() {
                if !doctor::cli(&args[1..], &cfg) {
                    std::process::exit(1);
                }
            }
        }
        Some("--dashboard") => {
            let memory = args.get(1).is_some_and(|a| a.eq_ignore_ascii_case("memory"));
            if !tray::tell_dashboard(memory as usize) {
                console();
                println!("{} isn't running. Start it first, then run --dashboard again.", APP_NAME);
            }
        }
        // Print the "Is it used?" numbers; first scan, then a repeat scan, both timed.
        // --utc counts UTC days, --cold ignores the saved index.
        Some("--usage-proof") => {
            console();
            let utc = args.iter().any(|a| a == "--utc");
            let cold = args.iter().any(|a| a == "--cold");
            let file = if cold { std::env::temp_dir().join("hive-usage-proof-cold.json") } else { data_file("hive-usage-proof.json") };
            if cold {
                let _ = std::fs::remove_file(&file);
            }
            let mut idx = usage_proof::Index::load(&file);
            let roots = usage_proof::default_roots();
            let now = time::now();
            let first = usage_proof::refresh(&mut idx, &roots, now);
            println!("first scan: {} ms, {} files read of {}, {} MB", first.ms, first.read, first.files, first.bytes >> 20);
            let again = usage_proof::refresh(&mut idx, &roots, now);
            println!("repeat scan: {} ms, {} files read", again.ms, again.read);
            idx.save(&file);
            let at = args.iter().position(|a| a == "--day").and_then(|i| args.get(i + 1)).and_then(|d| usage_proof::day_end(d)).unwrap_or(now);
            print!("{}", usage_proof::print_report(&usage_proof::summarize(&idx, &first, at, utc)));
        }
        Some("--bench") => bench(),
        // Draw the Settings tabs off screen at 100% and 150% (for layout checks).
        Some("--render") => {
            console();
            if let (Some(cfg), Some(dir)) = (load(), args.get(1)) {
                let opts = tray::opts_of(&cfg, &Default::default());
                for f in ui::render_preview(opts, std::path::Path::new(dir)) {
                    println!("{f}");
                }
            }
        }
        // For checking the question finder on a real chat transcript.
        Some("--find-question") => {
            console();
            let q = args.get(1).and_then(|p| events::question_in_transcript(std::path::Path::new(p)));
            println!("{}", q.unwrap_or_else(|| "(no question)".into()));
        }
        // --move-chats <from> <to> [--only local_id] [--include-work] [--go]: dry run unless --go.
        // --undo-move: remove what the last move added.
        Some("--move-chats") => cli_move_chats(&args[1..]),
        Some("--undo-move") => {
            console();
            if let Some(cfg) = load() {
                println!("{}", chatmove::undo(&cfg).unwrap_or_else(|e| e));
            }
        }
        Some("--open") => cli_open(&args[1..], false),
        Some("--open-all") => cli_open(&[], true),
        Some("--quit") => cli_quit(&args[1..]),
        Some("--event") => events::cli(&args[1..]),
        // The shared memory vault: the start-of-chat hook, and its upkeep.
        Some("--memory") => memory::cli(&args[1..]),
        Some("--open-private-workspace") => {
            console();
            let result = if args.get(1).map(String::as_str) == Some("--check") {
                private_workspace::configured().map(|_| ()).ok_or_else(|| "The private Codex workspace is unavailable or not configured.".to_string())
            } else if args.len() == 1 {
                private_workspace::open()
            } else {
                Err("Usage: --open-private-workspace [--check]".into())
            };
            match result {
                Ok(()) => println!("Private Codex workspace ready."),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        // The worker inbox: post, read and hook (see inbox.rs).
        Some("--inbox") => inbox::cli(&args[1..]),
        // The shared job queue (see queue.rs).
        Some("--queue") => queue::cli(&args[1..]),
        // PostToolUse hook that shortens big Bash, PowerShell and MCP output (see trim.rs).
        Some("--trim-hook") => trim::cli(),
        // Claude Code hooks ported from Python: context guard, quiet tests, image guard (see hooks.rs).
        Some("--hook") => hooks::cli(&args[1..]),
        // One-process hooks (card 171): context-guard + trim, memory prompt + context-guard.
        Some("--post-tool") => hooks::cli(&["post-tool".to_string()]),
        Some("--prompt-hook") => hooks::cli(&["prompt-hook".to_string()]),
        Some("--leak-check") => leak::cli(&args[1..]),
        Some("--hook-entry") => {
            console();
            println!("{}", events::hook_entry());
        }
        Some("--save-layout") => cli_layout(true, &args[1..]),
        Some("--restore-layout") => cli_layout(false, &args[1..]),
        Some("--tray-quiet") => tray::run(tray::Start::Quiet),
        Some("--startup") => tray::run(tray::Start::Startup),
        Some("--add-account") => tray::run(tray::Start::AddDialog),
        // Sample accounts and chats instead of real ones, for screenshots.
        Some("--card-demo") => card::demo(&args[1..]),
        Some("--demo") => {
            demo::enable();
            tray::run(tray::Start::Normal)
        }
        Some("--help") | Some("-h") | Some("/?") => {
            console();
            println!("Hive [--bridge help | --startup | --add-account | --open <name> | --open-all | --status]");
        }
        None => tray::run(tray::Start::Normal),
        Some(_) => {
            console();
            eprintln!("{}", unknown_command_line(&args[0]));
            std::process::exit(1);
        }
    }
}

/// True when the first argument (already lowercased) may start or show the tray.
/// Everything else that is not a known command is an error, never a tray start.
#[allow(dead_code)]
fn starts_tray(first: Option<&str>) -> bool {
    matches!(first, None | Some("--tray-quiet") | Some("--startup") | Some("--add-account") | Some("--demo"))
}

fn unknown_command_line(arg: &str) -> String {
    format!("Hive: unknown command \"{arg}\"; run Hive.exe --help")
}

#[cfg(test)]
mod start_tests {
    use super::*;

    #[test]
    fn tray_starts_only_for_known_cases() {
        for a in [None, Some("--tray-quiet"), Some("--startup"), Some("--add-account"), Some("--demo")] {
            assert!(starts_tray(a), "{a:?}");
        }
    }

    #[test]
    fn unknown_and_typos_do_not_start_tray() {
        for a in ["--no-such-flag", "--hok", "--startu", "hook", "", "--hook-x"] {
            assert!(!starts_tray(Some(a)), "{a}");
        }
    }

    #[test]
    fn known_commands_are_not_tray_starts() {
        for a in ["--bridge", "--hook", "--event", "--memory", "--inbox", "--queue", "--trim-hook", "--post-tool", "--prompt-hook", "--leak-check", "--render", "--usage-proof", "--help"] {
            assert!(!starts_tray(Some(a)), "{a}");
        }
    }

    #[test]
    fn error_line_format() {
        assert_eq!(unknown_command_line("--x"), "Hive: unknown command \"--x\"; run Hive.exe --help");
    }
}
