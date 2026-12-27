//! Focusing the iTerm2 session a Claude Code runs in (macOS, via AppleScript).

use super::osascript::{App, FocusError};

/// Finds the session by its `unique ID`.
const ITERM2: App = App {
    name: "iTerm2",
    window: "session",
    script: r#"on run argv
    set targetId to item 1 of argv
    tell application "iTerm2"
        repeat with w in windows
            repeat with t in tabs of w
                repeat with s in sessions of t
                    if unique ID of s is targetId then
                        select w
                        select t
                        select s
                        activate
                        return "ok"
                    end if
                end repeat
            end repeat
        end repeat
    end tell
    return "not_found"
end run"#,
};

pub fn focus(session_id: &str) -> Result<(), FocusError> {
    ITERM2.only_on_macos()?;
    ITERM2.focus(session_id)
}
