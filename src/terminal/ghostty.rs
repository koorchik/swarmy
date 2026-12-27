//! Focusing the Ghostty terminal an agent runs in (macOS, via AppleScript). Ghostty's script
//! ids have nothing to do with the `GHOSTTY_SURFACE_ID` it gives its shells: what both sides
//! know is the TTY, which its terminals name since Ghostty 1.4.

use std::process::Command;

use super::osascript::{App, FocusError};
use super::{JUMP_TIMEOUT, RunOutcome, run_with_timeout};

/// Finds the terminal by its TTY's path.
const GHOSTTY: App = App {
    name: "Ghostty",
    window: "terminal",
    script: r#"on run argv
    set targetTty to item 1 of argv
    tell application "Ghostty"
        repeat with t in terminals
            if tty of t is targetTty then
                focus t
                activate
                return "ok"
            end if
        end repeat
    end tell
    return "not_found"
end run"#,
};

/// The terminal of the process `pid` (the agent's).
pub fn focus(pid: u32) -> Result<(), FocusError> {
    GHOSTTY.only_on_macos()?;
    GHOSTTY.focus(&tty_of(pid)?)
}

/// The path of a process's TTY. Asked for at the jump only: the dashboard starts no process to
/// show where an agent runs.
fn tty_of(pid: u32) -> Result<String, FocusError> {
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "tty=", "-p"]).arg(pid.to_string());
    match run_with_timeout(&mut cmd, JUMP_TIMEOUT) {
        Ok(RunOutcome::Exited(_, stdout, _)) => tty_path(&stdout).ok_or_else(|| {
            FocusError::Failed("the agent's process is gone or has no terminal".into())
        }),
        Ok(RunOutcome::TimedOut) => Err(FocusError::Failed("timed out waiting for ps".into())),
        Err(e) => Err(FocusError::Failed(format!("cannot run ps: {e}"))),
    }
}

/// `ps` prints a TTY without its dir (`ttys004`), `??` for none, nothing for a process gone.
fn tty_path(ps_tty: &str) -> Option<String> {
    let name = ps_tty.trim();
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| format!("/dev/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_tty_ps_names() {
        assert_eq!(tty_path("ttys004\n"), Some("/dev/ttys004".into()));
        assert_eq!(tty_path("??\n"), None);
        assert_eq!(tty_path(""), None);
    }
}
