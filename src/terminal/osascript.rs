//! Focusing a window of a terminal app through its AppleScript (macOS): iTerm2, Ghostty.

use std::process::Command;

use super::{JUMP_TIMEOUT, RunOutcome, run_with_timeout};

/// A terminal app that AppleScript can focus.
pub(super) struct App {
    pub name: &'static str,
    /// What the app calls the thing that is focused, for messages.
    pub window: &'static str,
    /// A fixed script that gets its target as `argv[1]` (never interpolated) and returns
    /// `ok` or `not_found`.
    pub script: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FocusError {
    Unreachable(String),
    Failed(String),
}

impl App {
    pub(super) fn focus(&self, target: &str) -> Result<(), FocusError> {
        let mut cmd = Command::new("osascript");
        cmd.args(["-e", self.script, "--", target]);
        match run_with_timeout(&mut cmd, JUMP_TIMEOUT) {
            Ok(RunOutcome::Exited(status, stdout, stderr)) => {
                self.classify(status.success(), &stdout, &stderr)
            }
            Ok(RunOutcome::TimedOut) => Err(FocusError::Failed(format!(
                "timed out waiting for {}",
                self.name
            ))),
            Err(e) => Err(FocusError::Failed(format!("cannot run osascript: {e}"))),
        }
    }

    /// The app is a macOS one: elsewhere there is nothing to ask.
    pub(super) fn only_on_macos(&self) -> Result<(), FocusError> {
        if cfg!(target_os = "macos") {
            return Ok(());
        }
        Err(FocusError::Unreachable(format!(
            "{} jump is only available on macOS",
            self.name
        )))
    }

    fn classify(&self, success: bool, stdout: &str, stderr: &str) -> Result<(), FocusError> {
        let App { name, window, .. } = self;
        if success {
            let out = stdout.trim();
            if out == "ok" {
                return Ok(());
            }
            if out == "not_found" {
                return Err(FocusError::Failed(format!(
                    "{name} {window} is no longer open"
                )));
            }
        }
        let lower = stderr.to_ascii_lowercase();
        if stderr.contains("-1743") || lower.contains("not authorized") {
            return Err(FocusError::Unreachable(format!(
                "allow Automation for {name} in macOS Privacy & Security settings"
            )));
        }
        let first = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("osascript failed");
        Err(FocusError::Failed(first.trim().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_osascript_outcomes() {
        let app = App {
            name: "iTerm2",
            window: "session",
            script: "",
        };
        assert_eq!(app.classify(true, "ok\n", ""), Ok(()));
        assert_eq!(
            app.classify(true, "not_found\n", ""),
            Err(FocusError::Failed(
                "iTerm2 session is no longer open".into()
            ))
        );
        assert_eq!(
            app.classify(
                false,
                "",
                "execution error: Not authorized to send Apple events to iTerm2. (-1743)\n"
            ),
            Err(FocusError::Unreachable(
                "allow Automation for iTerm2 in macOS Privacy & Security settings".into()
            ))
        );
        assert_eq!(
            app.classify(false, "", "iTerm2 got an error: something went wrong\n"),
            Err(FocusError::Failed(
                "iTerm2 got an error: something went wrong".into()
            ))
        );
    }
}
