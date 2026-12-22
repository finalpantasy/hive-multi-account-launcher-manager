use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

fn workspace_root(value: &str) -> Option<PathBuf> {
    let value = value.trim_start_matches('\u{feff}').trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    let root = PathBuf::from(value);
    if !root.is_absolute()
        || !matches!(root.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || !root.join("AGENTS.md").is_file()
        || crate::memory::project_of(value).is_some()
    {
        return None;
    }
    // A link with a private-looking name must not open a non-private target.
    let resolved = std::fs::canonicalize(&root).ok()?;
    if crate::memory::project_of(resolved.to_str()?).is_some() {
        return None;
    }
    Some(root)
}

pub fn configured() -> Option<PathBuf> {
    let file = std::fs::File::open(crate::exe_dir().join("private-codex-workspace.txt")).ok()?;
    let mut input = String::new();
    file.take(2049).read_to_string(&mut input).ok()?;
    if input.len() > 2048 {
        return None;
    }
    workspace_root(&input)
}

pub fn open() -> Result<(), String> {
    let root = configured().ok_or("The private Codex workspace is unavailable or not configured.")?;
    let win = std::env::var_os("SystemRoot").map(PathBuf::from).ok_or("Windows system path is unavailable.")?;
    let shell = win.join(Path::new(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    // Resolve the installed package on each launch; Store updates change its path.
    // No workbook, prompt, summary, or script is read from the workspace.
    let status = Command::new(shell)
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; $p=Get-AppxPackage -Name OpenAI.Codex | Select-Object -First 1; if(!$p){exit 2}; $cli=Join-Path $p.InstallLocation 'app/resources/codex.exe'; if(!(Test-Path -LiteralPath $cli -PathType Leaf)){exit 2}; & $cli app $env:HIVE_PRIVATE_CODEX_WORKSPACE; exit $LASTEXITCODE"])
        .env("HIVE_PRIVATE_CODEX_WORKSPACE", &root)
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Could not start the Codex workspace launcher.")?;
    if status.success() { Ok(()) } else { Err("Codex could not open the private workspace.".into()) }
}

#[cfg(test)]
mod tests {
    use super::workspace_root;

    #[test]
    fn private_workspace_requires_an_existing_excluded_project_and_one_path() {
        let root = std::env::temp_dir().join(format!("hive-launch-test-{}", std::process::id()));
        let excluded = root.join("Read AI");
        let normal = root.join("ordinary");
        for p in [&excluded, &normal] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join("AGENTS.md"), "").unwrap();
        }
        let name = excluded.to_str().unwrap();
        let selected = workspace_root(name);
        let unsafe_inputs_rejected = workspace_root(normal.to_str().unwrap()).is_none()
            && workspace_root(&format!("{name}\n--unsafe")).is_none()
            && workspace_root("Read AI").is_none()
            && workspace_root(root.join("Read AI missing").to_str().unwrap()).is_none();
        for p in [&excluded, &normal] {
            std::fs::remove_file(p.join("AGENTS.md")).unwrap();
            std::fs::remove_dir(p).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
        assert_eq!(selected, Some(excluded));
        assert!(unsafe_inputs_rejected);
    }
}
