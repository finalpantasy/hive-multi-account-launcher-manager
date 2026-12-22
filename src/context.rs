//! Optional local context tools. Resolve only beside this executable.
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

fn helper() -> io::Result<Command> {
    let path = std::env::current_exe()?.with_file_name("HiveContext.exe");
    Ok(Command::new(path))
}

pub fn cli(args: &[String]) -> ! {
    crate::console();
    match helper().and_then(|mut cmd| cmd.args(args).status()) {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("HiveContext unavailable: {err}");
            std::process::exit(2)
        }
    }
}

pub fn dashboard() -> io::Result<()> {
    helper()?
        .args(["dashboard", "--open"])
        .creation_flags(0x08000000 | 0x4000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}
