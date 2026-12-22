//! Settings file (hive.json next to the exe).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Account {
    pub name: String,
    pub purpose: String,
    pub email: String,
    /// The normal Claude profile (no --user-data-dir). Only one account should have this.
    pub default_profile: bool,
    /// Opened by "--startup" (Windows sign-in), in list order.
    pub startup: bool,
    /// Reopen it if it closes while the tray app is running.
    pub keep_running: bool,
    /// Weekly limit reset from Claude's Settings > Usage, e.g. "Tue 2:00 AM".
    /// "" = work it out from the usage history.
    pub weekly_reset: String,
    /// Keys this version doesn't know, kept so a save never drops them.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            name: String::new(),
            purpose: String::new(),
            email: String::new(),
            default_profile: false,
            startup: true,
            keep_running: false,
            weekly_reset: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct DriveWait {
    pub enabled: bool,
    /// Folder that must be readable before startup accounts open.
    pub path: String,
    /// 0 = wait until it appears (the tray menu has "Open now").
    pub timeout_minutes: u32,
}

impl Default for DriveWait {
    fn default() -> Self {
        Self { enabled: true, path: String::new(), timeout_minutes: 0 }
    }
}

impl DriveWait {
    /// The folder to wait for: the saved path, else the first "My Drive" found (probed once, lazily,
    /// so loading the config never touches the drive letters).
    pub fn resolved_path(&self) -> String {
        if !self.path.trim().is_empty() {
            return self.path.clone();
        }
        static GUESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        GUESS.get_or_init(guess_drive_path).clone()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub accounts: Vec<Account>,
    /// Account that Claude in Chrome is handed back to after windows open. "" = leave it.
    pub chrome_account: String,
    pub wait_for_drive: DriveWait,
    pub launch_delay_seconds: u32,
    /// Where extra profiles live. "" = %USERPROFILE%\ClaudeProfiles
    pub profiles_root: String,
    /// Claude.exe to use. "" = find the Store app automatically.
    pub claude_exe: String,
    /// Shortcut that opens the flyout from anywhere, e.g. "Ctrl+Alt+Shift+C". "" = none.
    pub hotkey: String,
    /// More shortcuts, off unless set: "account:<name>" (bring that account
    /// forward, or open it), "use_next", "open_all" -> e.g. "Ctrl+Alt+1".
    pub hotkeys: BTreeMap<String, String>,
    /// The Settings tab last shown (0 General, 1 Usage, 2 Alerts, 3 Shortcuts).
    pub settings_tab: u8,
    /// Codex usage row (reads Codex's own session logs).
    pub codex: CodexCfg,
    /// Antigravity row, usage, alerts and memory (reads Antigravity's own files, offline).
    pub antigravity: AntigravityCfg,
    /// Kimi Code row, usage, alerts and memory (reads Kimi Code's own files, offline).
    pub kimi: KimiCfg,
    /// Notify when an account's usage crosses this percent (0 = off).
    pub alert_percent: u8,
    /// "Use next" picks the account whose week resets soonest among those still
    /// below this share used (of both the week and the 5-hour limit).
    pub use_next_below: u8,
    /// Which usage bars each row shows and which comes first (and is drawn big):
    /// "week_5h" (default), "week", "5h_week" or "5h".
    pub usage_bars: String,
    /// Sound with this app's notifications: "soft" (a quiet chime), "windows" (the usual sound) or "none".
    pub alert_sound: String,
    /// How long alerts stay up: "windows" (Windows' own brief notification), "30", "120"
    /// (seconds on this app's alert card) or "until" (the card stays until closed).
    pub alert_card: String,
    /// "card" (this app's own alert card) or "windows" (Windows' brief notification).
    pub alert_style: String,
    /// Which monitor alert cards sit on: its device name (for example DISPLAY2). "" = the primary monitor.
    pub card_monitor: String,
    /// That monitor's left-to-right position, the fallback when its device name changed.
    pub card_monitor_index: Option<usize>,
    /// Which corner alert cards stack from: "top_left", "top_right", "bottom_left" or "bottom_right".
    pub card_corner: String,
    /// Daily usage summary notification, e.g. "9:00 AM". "" = off.
    pub daily_summary: String,
    /// Keep Claude's usage check running (nudge.rs): "" off, "away" whenever you're
    /// away from the keyboard, or a time like "3:00 AM" (that hour, if you're away).
    pub usage_nudge: String,
    /// Flyout pinned: stays open as a normal window with a taskbar button.
    pub pinned: bool,
    pub pinned_at: Option<[i32; 2]>,
    /// Alert when a Code chat finishes or needs you (needs the hooks from --hook-entry).
    pub notify_chats: bool,
    /// Only alert when a chat needs you (permission prompt, question), not on every finished turn.
    pub notify_only_waiting: bool,
    /// Alert when a chat finishes a turn. None: follow the two older keys above.
    pub alert_finished: Option<bool>,
    /// Alert when a chat needs you. None: follow the older keys above.
    pub alert_needs_me: Option<bool>,
    /// A reply that ends with a question (or an "Asks" list) counts as needing you.
    pub alert_questions: bool,
    /// Close a chat's alert card once you open that chat yourself (Claude chats).
    pub close_card_on_open: bool,
    /// "Hand off soon" context cards and the context note in chats past 300k. Off unless turned on.
    pub handoff_reminders: bool,
    /// A permission request's card pulses until it closes (steady when off).
    pub blink_permission: bool,
    /// Show the flyout's "Waiting for you" list (the chats are tracked either way).
    pub waiting_list: bool,
    /// A small name tag on each open Claude window, so you can tell them apart.
    pub show_tags: bool,
    /// One taskbar button (with its own colored icon) per account, instead of all under Claude's.
    pub separate_taskbar: bool,
    /// Move a window back to its saved spot when this app opens it.
    pub restore_on_open: bool,
    /// Where each account's window sat when "Save layout" was last used.
    pub layout: Layout,
    pub org_names: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            chrome_account: String::new(),
            wait_for_drive: DriveWait::default(),
            launch_delay_seconds: 6,
            profiles_root: String::new(),
            claude_exe: String::new(),
            hotkey: "Ctrl+Alt+Shift+C".into(),
            hotkeys: BTreeMap::new(),
            settings_tab: 0,
            codex: CodexCfg::default(),
            antigravity: AntigravityCfg::default(),
            kimi: KimiCfg::default(),
            alert_percent: 90,
            use_next_below: 95,
            usage_bars: "week_5h".into(),
            alert_sound: "soft".into(),
            alert_card: "until".into(),
            alert_style: "card".into(),
            card_monitor: String::new(),
            card_monitor_index: None,
            card_corner: "bottom_right".into(),
            daily_summary: "9:00 AM".into(),
            usage_nudge: String::new(),
            pinned: false,
            pinned_at: None,
            notify_chats: true,
            notify_only_waiting: false,
            alert_finished: None,
            alert_needs_me: None,
            alert_questions: true,
            close_card_on_open: true,
            handoff_reminders: false,
            blink_permission: true,
            waiting_list: false,
            show_tags: true,
            separate_taskbar: true,
            restore_on_open: true,
            layout: Layout::default(),
            org_names: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Saved window positions, one slot per account.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Layout {
    /// When it was saved, for the flyout's tooltip. "" = never saved.
    pub saved_at: String,
    pub slots: BTreeMap<String, Slot>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Slot {
    /// Display the window was on, e.g. "\\.\DISPLAY2".
    pub monitor: String,
    /// That display's rectangle when saved (left, top, right, bottom), to find it again if its name changed.
    pub monitor_rect: [i32; 4],
    pub maximized: bool,
    /// Window rectangle relative to the display's top-left corner.
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct CodexCfg {
    pub enabled: bool,
    /// Codex home folder. "" = %USERPROFILE%\.codex
    pub home: String,
    /// App to open from the Codex row.
    pub app_id: String,
    /// You turned Codex alerts on: keep this app in Codex's notify setting (re-added if a Codex update drops it).
    pub alerts: bool,
    /// More Codex sign-ins, each in its own window and Codex folder. The main one
    /// above (row "Codex") stays the app's normal window and ~/.codex.
    pub accounts: Vec<CodexAccount>,
}

/// Antigravity: one sign-in, one row. Everything is read from `~/.gemini` (never the network).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AntigravityCfg {
    /// Show the row and count its tokens.
    pub enabled: bool,
    /// Cards when an Antigravity chat finishes or waits for approval.
    pub alerts: bool,
    /// Hive keeps one marked rule in Antigravity's global rules file (GEMINI.md) that points its agents
    /// at the shared memory vault. Off by default; switching it off removes exactly that block.
    pub memory: bool,
}

impl Default for AntigravityCfg {
    fn default() -> Self {
        Self { enabled: crate::antigravity::installed(), alerts: true, memory: false }
    }
}

/// Kimi Code: one sign-in, one row. Everything is read from `~/.kimi-code` (never the network).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct KimiCfg {
    /// Show the row and count its tokens.
    pub enabled: bool,
    /// Cards when a Kimi Code chat finishes or asks you a question.
    pub alerts: bool,
    /// Hive keeps one marked block in Kimi Code's global AGENTS.md that points its agents at the
    /// shared memory vault. Off by default; switching it off removes exactly that block.
    pub memory: bool,
}

impl Default for KimiCfg {
    fn default() -> Self {
        Self { enabled: crate::kimi::installed(), alerts: true, memory: false }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct CodexAccount {
    pub name: String,
    pub purpose: String,
    /// Opened by "--startup" (Windows sign-in), after the Claude accounts.
    pub startup: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for CodexAccount {
    fn default() -> Self {
        Self { name: String::new(), purpose: String::new(), startup: false, extra: BTreeMap::new() }
    }
}

impl Default for CodexCfg {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join(".codex");
        Self { enabled: home.join("sessions").is_dir(), home: String::new(), app_id: "OpenAI.Codex_2p2nqsd0c76g0!App".into(), alerts: false, accounts: Vec::new() }
    }
}

impl Config {
    /// Alert when a chat finishes a turn.
    pub fn alerts_finished(&self) -> bool {
        self.alert_finished.unwrap_or(self.notify_chats && !self.notify_only_waiting)
    }

    /// Alert when a chat needs you (a question or a permission prompt).
    pub fn alerts_needs_me(&self) -> bool {
        self.alert_needs_me.unwrap_or(self.notify_chats)
    }

    /// Flip one of the two chat alerts; both are then stored explicitly.
    pub fn toggle_alert(&mut self, finished: bool) {
        let (mut f, mut n) = (self.alerts_finished(), self.alerts_needs_me());
        if finished {
            f = !f;
        } else {
            n = !n;
        }
        self.alert_finished = Some(f);
        self.alert_needs_me = Some(n);
    }

    pub fn find(&self, name: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.name.eq_ignore_ascii_case(name))
    }

    /// One of the extra Codex sign-ins.
    pub fn find_codex(&self, name: &str) -> Option<&CodexAccount> {
        self.codex.accounts.iter().find(|a| a.name.eq_ignore_ascii_case(name))
    }

    /// Every name that gets a tag color: Claude accounts, then (with extra Codex
    /// sign-ins) the main "Codex" and each extra one.
    pub fn tag_names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.accounts.iter().map(|a| a.name.as_str()).collect();
        if !self.codex.accounts.is_empty() {
            v.push("Codex");
            v.extend(self.codex.accounts.iter().map(|a| a.name.as_str()));
        }
        v
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name))
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("{}: {e}", path.display()))?;
        // Hand edits: percentages past 100 mean "always".
        cfg.alert_percent = cfg.alert_percent.min(100);
        cfg.use_next_below = cfg.use_next_below.min(100);
        Ok(cfg)
    }

    /// Load the settings file, creating it from the old PowerShell launcher's
    /// claude-profiles.json the first time.
    pub fn load_or_migrate(path: &Path) -> Result<Config, String> {
        if path.exists() {
            return Self::load(path);
        }
        // A second copy of the app (a download, a backup) takes the list of the copy that
        // starts with Windows, so accounts removed there don't come back here.
        let cfg = crate::tray::startup_exe()
            .and_then(|exe| adopt(&exe.with_file_name("hive.json"), path))
            .unwrap_or_else(|| migrate(&path.with_file_name("claude-profiles.json")));
        cfg.save(path)?;
        crate::log(&format!("created {} with {} accounts", path.display(), cfg.accounts.len()));
        Ok(cfg)
    }

    /// Save changes made since `base` (this settings object as last loaded or saved) without
    /// undoing what another program or a hand edit wrote meanwhile: those changes are taken into
    /// `self` first. Refuses to write over a file that no longer parses.
    pub fn save_over(&mut self, path: &Path, base: &serde_json::Value) -> Result<(), String> {
        let _lock = crate::fsutil::lock_for(path, std::time::Duration::from_secs(2));
        if _lock.is_none() {
            crate::log("settings save: no lock after 2 s, saving anyway");
        }
        if path.exists() {
            let disk = Self::load(path)?.snapshot();
            if disk != *base {
                let merged = merge3(base, &disk, &self.snapshot());
                *self = serde_json::from_value(merged).map_err(|e| format!("{}: {e}", path.display()))?;
                crate::log("settings save: kept changes another program made to the settings file");
            }
        }
        self.save(path)
    }

    /// The settings as plain JSON, to compare against later.
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Own temp file per process: the tray and a CLI run may save at the same moment.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
    }
}

/// Three-way merge of settings: what `ours` changed since `base` wins, everything else comes from
/// `disk`. Objects merge key by key; lists and plain values are taken whole.
fn merge3(base: &serde_json::Value, disk: &serde_json::Value, ours: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value::{Null, Object};
    if ours == base {
        return disk.clone();
    }
    let (Object(b), Object(d), Object(o)) = (base, disk, ours) else { return ours.clone() };
    let mut out = serde_json::Map::new();
    for k in o.keys().chain(d.keys().filter(|k| !o.contains_key(*k))) {
        let v = match (b.get(k), d.get(k), o.get(k)) {
            (Some(b), Some(d), Some(o)) => merge3(b, d, o),
            (None, Some(d), Some(o)) => merge3(&Null, d, o),
            (Some(b), None, Some(o)) if o == b => continue, // removed on disk, untouched here
            (_, None, Some(o)) => o.clone(),
            (Some(_), Some(_), None) => continue, // removed here
            (_, Some(d), None) => d.clone(),
            (_, None, None) => continue,
        };
        out.insert(k.clone(), v);
    }
    Object(out)
}

/// Whether handoff reminders are on in the settings file at `path`. Read by the hooks after
/// every tool call, so it parses only the file and fails to off (missing, unreadable or broken).
pub fn handoff_reminders_at(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')).ok().and_then(|v| v.get("handoff_reminders").and_then(|b| b.as_bool())).unwrap_or(false)
}

/// The first Google Drive "My Drive" folder found (Drive mounts it as a drive letter).
fn guess_drive_path() -> String {
    "DEFGHIJKLMNOPQRSTUVWXYZ"
        .chars()
        .map(|c| format!("{c}:\\My Drive"))
        .find(|p| Path::new(p).is_dir())
        .unwrap_or_else(|| "G:\\My Drive".into())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct OldConfig {
    profiles: Vec<OldProfile>,
    org_names: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct OldProfile {
    name: String,
    purpose: String,
    email: String,
}

/// The settings of the copy at `theirs`, when it is another copy with at least one account.
fn adopt(theirs: &Path, ours: &Path) -> Option<Config> {
    if theirs == ours {
        return None;
    }
    Config::load(theirs).ok().filter(|c| !c.accounts.is_empty())
}

/// Profile folders that are backups or were set aside, not accounts to open.
fn set_aside(folder: &str) -> bool {
    let n = folder.to_ascii_lowercase();
    n.starts_with('.') || n.contains(".before-") || n.contains("-removed-")
}

fn migrate(old_path: &Path) -> Config {
    let old: OldConfig = std::fs::read_to_string(old_path)
        .ok()
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();

    let mut cfg = Config { org_names: old.org_names, ..Config::default() };
    let mut names: Vec<(String, String, String)> =
        old.profiles.into_iter().map(|p| (p.name, p.purpose, p.email)).collect();
    if names.is_empty() {
        names.push(("Personal".into(), String::new(), String::new()));
    }
    // The old "All" also opened every folder under ClaudeProfiles.
    let root: PathBuf = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("ClaudeProfiles");
    if let Ok(dirs) = std::fs::read_dir(&root) {
        for d in dirs.flatten() {
            let n = d.file_name().to_string_lossy().to_string();
            if d.path().is_dir() && !set_aside(&n)
                && !names.iter().any(|(x, _, _)| x.eq_ignore_ascii_case(&n))
            {
                names.push((n, String::new(), String::new()));
            }
        }
    }
    for (name, purpose, email) in names {
        let is_team = name.eq_ignore_ascii_case("Team");
        cfg.accounts.push(Account {
            default_profile: name.eq_ignore_ascii_case("Personal"),
            keep_running: is_team,
            name,
            purpose,
            email,
            ..Account::default()
        });
    }
    // Old order: Personal first, Team last (Claude in Chrome ends on Team).
    cfg.accounts.sort_by_key(|a| (!a.default_profile, a.name.eq_ignore_ascii_case("Team")));
    if cfg.find("Team").is_some() {
        cfg.chrome_account = "Team".into();
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_does_not_probe_drive_letters() {
        assert!(DriveWait::default().path.is_empty());
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.wait_for_drive.path.is_empty());
        let set = DriveWait { path: "Q:/My Drive".into(), ..DriveWait::default() };
        assert_eq!(set.resolved_path(), "Q:/My Drive");
    }

    #[test]
    fn unknown_keys_survive_a_save() {
        let text = r#"{"accounts":[{"name":"Work","color":"blue"}],"my_note":"keep me","launch_delay_seconds":3}"#;
        let cfg: Config = serde_json::from_str(text).unwrap();
        assert_eq!(cfg.launch_delay_seconds, 3);
        assert!(cfg.accounts[0].startup, "missing startup defaults to true");
        let back = serde_json::to_string(&cfg).unwrap();
        assert!(back.contains("\"my_note\":\"keep me\""), "{back}");
        assert!(back.contains("\"color\":\"blue\""), "{back}");
    }

    #[test]
    fn card_position_defaults_and_round_trips() {
        // An old file without the new keys: primary monitor, bottom right.
        let old: Config = serde_json::from_str(r#"{"accounts":[]}"#).unwrap();
        assert_eq!(old.card_monitor, "");
        assert_eq!(old.card_monitor_index, None);
        assert_eq!(old.card_corner, "bottom_right");
        let mut cfg = Config::default();
        cfg.card_monitor = "DISPLAY3".into();
        cfg.card_monitor_index = Some(2);
        cfg.card_corner = "bottom_left".into();
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.card_monitor, "DISPLAY3");
        assert_eq!(back.card_monitor_index, Some(2));
        assert_eq!(back.card_corner, "bottom_left");
    }

    #[test]
    fn a_second_copy_takes_the_list_of_the_installed_one() {
        let dir = std::env::temp_dir().join(format!("ca-adopt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (theirs, ours) = (dir.join("installed.json"), dir.join("second.json"));
        std::fs::write(&theirs, r#"{"accounts":[{"name":"Personal"},{"name":"Team"}]}"#).unwrap();
        let names: Vec<_> = adopt(&theirs, &ours).unwrap().accounts.into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["Personal", "Team"]);
        assert!(adopt(&ours, &ours).is_none(), "its own file");
        assert!(adopt(&dir.join("gone.json"), &ours).is_none(), "no file there");
        std::fs::write(&theirs, r#"{"accounts":[]}"#).unwrap();
        assert!(adopt(&theirs, &ours).is_none(), "an empty list");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn folders_set_aside_are_not_accounts() {
        assert!(set_aside("Spare-claude-removed-20260101"));
        assert!(set_aside("Team.before-20261001"));
        assert!(set_aside(".cache"));
        assert!(!set_aside("Spare") && !set_aside("Work"));
    }

    #[test]
    fn old_launcher_file_migrates() {
        let dir = std::env::temp_dir().join(format!("ca-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("claude-profiles.json");
        std::fs::write(&old, "\u{feff}{\"profiles\":[{\"name\":\"Team\",\"purpose\":\"p\",\"email\":\"e@x\"},{\"name\":\"Personal\"}],\"orgNames\":{\"abc\":\"Org\"}}").unwrap();
        let cfg = migrate(&old);
        let names: Vec<_> = cfg.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names.first(), Some(&"Personal"));
        assert_eq!(names.last(), Some(&"Team"));
        assert!(cfg.find("personal").unwrap().default_profile);
        assert!(cfg.find("Team").unwrap().keep_running);
        assert_eq!(cfg.chrome_account, "Team");
        assert_eq!(cfg.org_names.get("abc").map(String::as_str), Some("Org"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn card_187_new_keys_default_and_survive_a_save() {
        let dir = std::env::temp_dir().join(format!("hive-187-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hive.json");
        std::fs::write(&p, "{\"accounts\":[]}").unwrap();
        let mut cfg = Config::load(&p).unwrap();
        assert!(!cfg.handoff_reminders, "reminders default off, also for an old file");
        assert!(cfg.blink_permission, "blink defaults on");
        assert!(!cfg.waiting_list, "waiting list defaults off");
        assert!(!handoff_reminders_at(&p));
        cfg.handoff_reminders = true;
        cfg.blink_permission = false;
        cfg.waiting_list = true;
        cfg.save(&p).unwrap();
        let back = Config::load(&p).unwrap();
        assert!(back.handoff_reminders && !back.blink_permission && back.waiting_list);
        assert!(handoff_reminders_at(&p));
        // Unreadable or broken files read as off.
        assert!(!handoff_reminders_at(&dir.join("missing.json")));
        std::fs::write(&p, "{\"handoff_reminders\":tru").unwrap();
        assert!(!handoff_reminders_at(&p));
        std::fs::write(&p, "{\"handoff_reminders\":\"yes\"}").unwrap();
        assert!(!handoff_reminders_at(&p));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bom_and_broken_files() {
        let dir = std::env::temp_dir().join(format!("ca-test2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hive.json");
        std::fs::write(&p, "\u{feff}{\"accounts\":[]}").unwrap();
        assert!(Config::load(&p).is_ok());
        std::fs::write(&p, "{\"accounts\":[},").unwrap();
        assert!(Config::load(&p).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- card 189: a save keeps what another program wrote -----------------------------------

    #[test]
    fn save_keeps_changes_made_on_disk_meanwhile() {
        let dir = std::env::temp_dir().join(format!("hive-189-save-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("hive.json");
        let first: Config = serde_json::from_str(r#"{"accounts": []}"#).unwrap();
        first.save(&p).unwrap();
        let mut tray = Config::load(&p).unwrap();
        let base = tray.snapshot();
        // The command line saves a window layout, someone else flips a switch.
        let mut other = Config::load(&p).unwrap();
        other.layout.saved_at = Default::default();
        other.waiting_list = !other.waiting_list;
        other.save(&p).unwrap();
        // The tray changes something else and saves its older copy.
        tray.handoff_reminders = !tray.handoff_reminders;
        tray.save_over(&p, &base).unwrap();
        let now = Config::load(&p).unwrap();
        assert_eq!((now.waiting_list, now.handoff_reminders), (other.waiting_list, !first.handoff_reminders));
        assert_eq!(tray.waiting_list, other.waiting_list, "the tray takes the other change too");
        // A file that no longer parses is left alone.
        std::fs::write(&p, "{ typo").unwrap();
        assert!(tray.save_over(&p, &base).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ typo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge3_prefers_our_change_and_keeps_theirs() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let base = j(r#"{"a":1,"b":1,"m":{"x":1,"y":1},"gone":1}"#);
        let disk = j(r#"{"a":2,"b":2,"m":{"x":2,"y":1,"z":9},"gone":1}"#);
        let ours = j(r#"{"a":1,"b":3,"m":{"x":1,"y":5}}"#);
        assert_eq!(merge3(&base, &disk, &ours), j(r#"{"a":2,"b":3,"m":{"x":2,"y":5,"z":9}}"#));
    }

    #[test]
    fn handoff_reminders_are_off_unless_the_file_says_on() {
        let p = std::env::temp_dir().join(format!("hive-189-rem-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(!handoff_reminders_at(&p), "missing file");
        for (text, on) in [("", false), ("{}", false), ("{ typo", false), (r#"{"handoff_reminders": false}"#, false), (r#"{"handoff_reminders": true}"#, true)] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(handoff_reminders_at(&p), on, "{text}");
        }
        let _ = std::fs::remove_file(&p);
    }
}
