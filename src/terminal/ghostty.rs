use std::process::Command;

use super::{JUMP_TIMEOUT, RunOutcome, run_with_timeout};

#[derive(Debug, PartialEq, Eq)]
pub enum FocusError {
    Unreachable(String),
    Failed(String),
}

const FOCUS_SCRIPT: &str = r#"on run argv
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
end run"#;

fn tty_path(ps_tty: &str) -> Option<String> {
    let name = ps_tty.trim();
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| format!("/dev/{name}"))
}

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

fn classify_output(success: bool, stdout: &str, stderr: &str) -> Result<(), FocusError> {
    if success {
        let out = stdout.trim();
        if out == "ok" {
            return Ok(());
        }
        if out == "not_found" {
            return Err(FocusError::Failed(
                "Ghostty terminal is no longer open".into(),
            ));
        }
    }
    let lower = stderr.to_ascii_lowercase();
    if stderr.contains("-1743") || lower.contains("not authorized") {
        return Err(FocusError::Unreachable(
            "allow Automation for Ghostty in macOS Privacy & Security settings".into(),
        ));
    }
    let first = stderr
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("osascript failed");
    Err(FocusError::Failed(first.trim().to_string()))
}

pub fn focus(pid: Option<u32>) -> Result<(), FocusError> {
    if !cfg!(target_os = "macos") {
        return Err(FocusError::Unreachable(
            "Ghostty jump is only available on macOS".into(),
        ));
    }
    let pid =
        pid.ok_or_else(|| FocusError::Failed("no agent process to find its terminal by".into()))?;
    let tty = tty_of(pid)?;
    let mut cmd = Command::new("osascript");
    cmd.args(["-e", FOCUS_SCRIPT, "--", tty.as_str()]);
    match run_with_timeout(&mut cmd, JUMP_TIMEOUT) {
        Ok(RunOutcome::Exited(status, stdout, stderr)) => {
            classify_output(status.success(), &stdout, &stderr)
        }
        Ok(RunOutcome::TimedOut) => Err(FocusError::Failed("timed out waiting for Ghostty".into())),
        Err(e) => Err(FocusError::Failed(format!("cannot run osascript: {e}"))),
    }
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

    #[test]
    fn classifies_osascript_outcomes() {
        assert_eq!(classify_output(true, "ok\n", ""), Ok(()));
        assert_eq!(
            classify_output(true, "not_found\n", ""),
            Err(FocusError::Failed(
                "Ghostty terminal is no longer open".into()
            ))
        );
        assert_eq!(
            classify_output(
                false,
                "",
                "execution error: Not authorized to send Apple events to Ghostty. (-1743)\n"
            ),
            Err(FocusError::Unreachable(
                "allow Automation for Ghostty in macOS Privacy & Security settings".into()
            ))
        );
        assert_eq!(
            classify_output(false, "", "Ghostty got an error: something went wrong\n"),
            Err(FocusError::Failed(
                "Ghostty got an error: something went wrong".into()
            ))
        );
    }
}
