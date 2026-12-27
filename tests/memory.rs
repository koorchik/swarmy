//! How the installed binary holds its memory.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    reason = "a test binary: a failed read is a failed test"
)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Huge pages are off for the whole process: with them a few live bytes keep 2 MB in memory, and
/// the dashboard held twice what it does without.
#[test]
fn huge_pages_are_off() {
    let dir = tempfile::tempdir().unwrap();
    // The guard waits for its input, so there is time to look at it.
    let mut child = Command::new(env!("CARGO_BIN_EXE_swarmy"))
        .arg("guard")
        .env("HOME", dir.path())
        .env("SWARMY_DATA_DIR", dir.path().join("data"))
        .env("SWARMY_ISOLATED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let status = format!("/proc/{}/status", child.id());
    let until = Instant::now() + Duration::from_secs(10);
    let line = loop {
        let text = std::fs::read_to_string(&status).unwrap();
        // Kernels before 5.0 do not say.
        let line = text.lines().find(|l| l.starts_with("THP_enabled:"));
        let line = line.map(str::to_owned);
        if line.as_deref().is_none_or(|l| l.ends_with('0')) || Instant::now() > until {
            break line;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(child.stdin.take());
    child.wait().unwrap();
    assert!(line.as_deref().is_none_or(|l| l.ends_with('0')), "{line:?}");
}
