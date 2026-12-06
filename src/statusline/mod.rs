//! `swarmy statusline`: Claude Code's status line as a source of exact limit readings, and a
//! short line about the fleet for Claude Code to show.
//!
//! When `settings.json` has `"statusLine": {"type": "command", "command": "swarmy statusline"}`,
//! Claude Code runs the command after each model response and passes a JSON on stdin
//! ([`input`]). For subscribers it carries `rate_limits.{five_hour,seven_day}.{used_percentage,
//! resets_at}`, taken from the response itself: the real numbers, no extra request. `swarmy
//! statusline` writes them to `<data>/statusline/<seat id>.json` ([`reading`]) and prints a short
//! line ([`render`]). The dashboard reads those files as limit readings of the seat's account.
//!
//! It runs after every response, so it must stay fast: no index, no scan of transcripts.

pub mod input;
pub mod reading;
pub mod render;

use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::Utc;

use input::parse_input;
use reading::{file_for, live_from, read, write};
use render::{Extra, render};

/// The config dir of the Claude Code that runs us: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn current_config_dir(home: &Path) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

/// How far back from its end the status line reads a transcript for the last response's owner.
const TAIL_MAX_BYTES: u64 = 1 << 20;

/// Keeps this call's limit reading when it says something new (`reading::next`): only when the
/// numbers moved, or the kept reading names another account than the seat's login does, is the
/// transcript's tail read for whose numbers they are and since when, so an unchanged line costs
/// two small file reads. The file is the dashboard's trigger.
fn record(
    input: &input::Input,
    data: &Path,
    vault: &Path,
    home: &Path,
    dir: &Path,
    now: chrono::DateTime<Utc>,
) {
    let Some(windows) = reading::windows(input) else {
        return;
    };
    let file = file_for(data, dir);
    let old = read(&file);
    let grant = crate::claude::credentials::grant_account(dir);
    // A kept reading of another account than the login's (booked under a stale owner by an
    // older swarmy, or before a `/login`) is looked at again even when the numbers repeat.
    let foreign = |o: &reading::LiveLimits| {
        grant
            .as_ref()
            .is_some_and(|g| !o.account.same_account(&g.account))
    };
    if reading::same_numbers(old.as_ref(), &windows) && !old.as_ref().is_some_and(foreign) {
        return;
    }
    let tail = input
        .transcript_path
        .as_deref()
        .and_then(|p| crate::claude::transcript::tail(Path::new(p), TAIL_MAX_BYTES).ok())
        .unwrap_or_default();
    let seat_account = || {
        crate::claude::config_json::read_seat_file(&crate::claude::seats::claude_json_of(dir, home))
            .ok()
            .and_then(|cj| cj.account)
    };
    let at = tail.last_response.filter(|t| *t <= now).unwrap_or(now);
    // The account the response went out under, when the login names it and its file has not
    // changed since the response: Claude Code sends each request with what `.credentials.json`
    // holds. A file written after the response (a refresh, another login) says nothing about it.
    let sent_as = grant.filter(|g| g.written_at <= at).map(|g| g.account);
    // A response after the vault switched the seat ran under the seat's login: Claude Code reads
    // `.credentials.json` again, but a session begun before the switch keeps writing
    // `session-owner` records of the account it started with (verified on 2.1.332). Until the
    // login or the seat's profile names the new account, nobody is known to book the numbers to.
    let switch = crate::vault::last_switch(vault, &crate::claude::seats::seat_id(dir))
        .unwrap_or_else(|e| {
            crate::diag::log("statusline", &format!("vault unreadable: {e:#}"));
            None
        });
    let account = match (switch, tail.owner) {
        (Some(sw), _) if at >= sw.at => sent_as.or_else(|| {
            sw.account_known
                .then(|| seat_account().map(|a| a.id()))
                .flatten()
        }),
        // The same stale `session-owner` records after a login the vault did not make (a
        // `/login` in the session, or the vault's change not seen yet): the login names
        // another account than the owner, so the owner is not who the request went out for.
        (_, Some(owner)) if sent_as.as_ref().is_some_and(|g| !owner.same_account(g)) => sent_as,
        // Else the session's owner is who the response was for; the seat's login only fills in
        // (or supplies the organization uuid when an older transcript's `session-owner` had none).
        (_, Some(owner)) if owner.has_org() => Some(owner),
        (_, Some(owner)) => Some(owner.completed(seat_account().map(|a| a.id()).as_ref(), &[])),
        (_, None) => sent_as.or_else(|| seat_account().map(|a| a.id())),
    };
    let Some(account) = account else {
        // Nobody to book the numbers to: better no reading than one under a guessed account.
        return;
    };
    let Some(live) = live_from(input, dir, account, at) else {
        return;
    };
    if let Some(new) = reading::next(old.as_ref(), live)
        && let Err(e) = write(&file, &new)
    {
        crate::diag::log(
            "statusline",
            &format!("cannot write {}: {e}", file.display()),
        );
    }
}

/// `swarmy statusline [--then CMD]`: record, then print (after the user's own status line).
pub fn run(
    dirs: &crate::config::Dirs,
    config: &crate::config::Config,
    then: Option<&str>,
) -> anyhow::Result<()> {
    let conf = &config.statusline;
    let mut text = String::new();
    let _ = std::io::stdin().read_to_string(&mut text);
    let input = parse_input(&text);
    let dir = current_config_dir(&dirs.home);
    let now = Utc::now();
    record(&input, &dirs.data, &dirs.vault_dir(), &dirs.home, &dir, now);
    let fleet = crate::fleet::read_fresh(&crate::fleet::path(&dirs.data), conf.fresh_seconds, now);
    // No dashboard running: find the sessions that wait for the user ourselves.
    let waiting = if fleet.is_some()
        || !conf
            .segments
            .contains(&crate::config::StatusSegment::Attention)
    {
        Vec::new()
    } else {
        // The seats the dashboard would find, short of running processes.
        crate::claude::seats::discover(&crate::claude::seats::Candidates {
            home: &dirs.home,
            env_dirs: vec![dir.clone()],
            configured: config.seats_of(&dirs.home, crate::core::harness::Harness::Claude),
        })
        .iter()
        .flat_map(|s| crate::claude::registry::waiting_sessions(&s.sessions_dir()))
        .map(|w| {
            (
                w.session_id.to_string(),
                w.label(),
                w.what.clone(),
                w.pane.clone(),
            )
        })
        .collect()
    };
    let seat_key = crate::claude::seats::seat_id(&dir);
    let columns: usize = std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(120);
    let theirs = then
        .and_then(|cmd| run_previous(cmd, &text))
        .filter(|s| !s.trim().is_empty());
    let theirs_w = theirs
        .as_ref()
        .map(|t| render::visible_width(t.trim_end()) + 3)
        .unwrap_or(0);
    let x = Extra {
        fleet,
        waiting,
        seat_key,
        mask: conf.mask || std::env::var_os("SWARMY_MASK").is_some(),
        color: std::env::var_os("NO_COLOR").is_none(),
        segments: conf.segments.clone(),
        width: columns
            .saturating_sub(conf.reserve as usize + theirs_w + 4)
            .max(20),
        lines: conf.lines,
        branch: input
            .workspace
            .as_ref()
            .and_then(|w| w.current_dir.as_deref())
            .filter(|_| conf.lines >= 2)
            .and_then(|d| branch_of(Path::new(d))),
    };
    let mine = render(&input, &x, now);
    match theirs {
        Some(t) => println!("{} │ {mine}", t.trim_end()),
        None => println!("{mine}"),
    }
    Ok(())
}

/// The status line the user had before: same stdin, its first line of output.
fn run_previous(cmd: &str, stdin: &str) -> Option<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?
    } else {
        Command::new("sh")
            .args(["-c", cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?
    };
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(stdin.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string(),
    )
}

/// The current git branch of `dir`, read from `.git/HEAD` (never by running git).
fn branch_of(dir: &Path) -> Option<String> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let git = d.join(".git");
        let head = if git.is_dir() {
            git.join("HEAD")
        } else if git.is_file() {
            let t = std::fs::read_to_string(&git).ok()?;
            let gd = t
                .lines()
                .find_map(|l| l.strip_prefix("gitdir:"))?
                .trim()
                .to_string();
            let gd = if Path::new(&gd).is_absolute() {
                PathBuf::from(gd)
            } else {
                d.join(gd)
            };
            gd.join("HEAD")
        } else {
            cur = d.parent();
            continue;
        };
        let h = std::fs::read_to_string(head).ok()?;
        return Some(match h.trim().strip_prefix("ref: refs/heads/") {
            Some(b) => b.to_string(),
            None => h.trim().chars().take(8).collect(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review H2 and M5 end to end: the reading is booked to the owner of the session's last
    /// response (not to the seat's login now) and dated by that response; the same numbers again
    /// write nothing.
    #[test]
    fn a_reading_names_the_sessions_owner_and_the_response_time() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let dir = home.join(".claude-work");
        std::fs::create_dir_all(&dir).unwrap();
        // The seat now holds acc-b; the session's last response ran under acc-a.
        std::fs::write(
            dir.join(".claude.json"),
            r#"{"oauthAccount": {"accountUuid": "acc-b"}}"#,
        )
        .unwrap();
        let transcript = dir.join("s1.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"session-owner","accountUuid":"acc-a","sessionId":"s1"}"#, "\n",
                r#"{"type":"assistant","timestamp":"2026-11-22T09:00:00Z","message":{"id":"m1","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#, "\n",
            ),
        )
        .unwrap();
        let input = |pct: f64| {
            parse_input(&format!(
                r#"{{"session_id":"s1","transcript_path":{},"rate_limits":{{"seven_day":{{"used_percentage":{pct},"resets_at":1795960000}}}}}}"#,
                // A JSON string: Windows paths carry backslashes.
                serde_json::Value::String(transcript.display().to_string())
            ))
        };
        let now = "2026-11-22T11:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        record(&input(40.0), &data, &vault, &home, &dir, now);
        let file = file_for(&data, &dir);
        let r = read(&file).unwrap();
        assert_eq!(r.account.as_str(), "acc-a");
        assert_eq!(
            r.at,
            "2026-11-22T09:00:00Z"
                .parse::<chrono::DateTime<Utc>>()
                .unwrap()
        );
        // Later, on `refreshInterval`, the same numbers: nothing is written, the time stays.
        let stamp = std::fs::metadata(&file).unwrap().modified().unwrap();
        record(
            &input(40.0),
            &data,
            &vault,
            &home,
            &dir,
            now + chrono::Duration::minutes(30),
        );
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), stamp);
        // Without a transcript the seat's login names the account, dated now.
        std::fs::remove_file(&transcript).unwrap();
        record(
            &input(41.0),
            &data,
            &vault,
            &home,
            &dir,
            now + chrono::Duration::hours(1),
        );
        let r = read(&file).unwrap();
        assert_eq!(
            (r.account.as_str(), r.at),
            ("acc-b", now + chrono::Duration::hours(1))
        );
    }

    #[test]
    fn same_account_uuid_in_two_organizations_records_distinct_accounts() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let dir_team = home.join(".claude");
        let dir_max = home.join(".claude-work");
        std::fs::create_dir_all(&dir_team).unwrap();
        std::fs::create_dir_all(&dir_max).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount": {"accountUuid": "acc-1", "organizationUuid": "org-team"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir_max.join(".claude.json"),
            r#"{"oauthAccount": {"accountUuid": "acc-1", "organizationUuid": "org-max"}}"#,
        )
        .unwrap();
        let tr_team = dir_team.join("s1.jsonl");
        std::fs::write(
            &tr_team,
            concat!(
                r#"{"type":"session-owner","accountUuid":"acc-1","organizationUuid":"org-team","sessionId":"s1"}"#, "\n",
                r#"{"type":"assistant","timestamp":"2026-11-22T09:00:00Z","message":{"id":"m1","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#, "\n",
            ),
        )
        .unwrap();
        let tr_max = dir_max.join("s2.jsonl");
        std::fs::write(
            &tr_max,
            concat!(
                r#"{"type":"session-owner","accountUuid":"acc-1","organizationUuid":"org-max","sessionId":"s2"}"#, "\n",
                r#"{"type":"assistant","timestamp":"2026-11-22T09:05:00Z","message":{"id":"m2","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#, "\n",
            ),
        )
        .unwrap();
        let mk = |tr: &Path, pct: f64| {
            parse_input(&format!(
                r#"{{"session_id":"s","transcript_path":{},"rate_limits":{{"seven_day":{{"used_percentage":{pct},"resets_at":1795960000}}}}}}"#,
                serde_json::Value::String(tr.display().to_string())
            ))
        };
        let now = "2026-11-22T10:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        record(&mk(&tr_team, 12.0), &data, &vault, &home, &dir_team, now);
        record(&mk(&tr_max, 67.0), &data, &vault, &home, &dir_max, now);
        let r_team = read(&file_for(&data, &dir_team)).unwrap();
        let r_max = read(&file_for(&data, &dir_max)).unwrap();
        assert_eq!(r_team.account.as_str(), "acc-1/org-team");
        assert_eq!(r_team.seven_day.unwrap().0, 12.0);
        assert_eq!(r_max.account.as_str(), "acc-1/org-max");
        assert_eq!(r_max.seven_day.unwrap().0, 67.0);
    }

    /// Seen on Claude Code 2.1.332: the vault switches a seat while a session runs there. The
    /// session's responses go out under the new login at once (Claude Code reads
    /// `.credentials.json` again) and report the new account's limits, but its `session-owner`
    /// records keep naming the account it started with. A response after the switch is booked to
    /// the seat's login; an idle session's line repeating a response from before the switch is
    /// still its owner's.
    #[test]
    fn after_a_vault_switch_a_reading_is_the_seats_login_whatever_the_owner_says() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let seat = |label: &str, acc: &str| {
            let dir = home.join(format!(".claude-{label}"));
            std::fs::create_dir_all(&dir).unwrap();
            let creds = serde_json::json!({"claudeAiOauth": {"accessToken": format!("acc-{acc}"),
                "refreshToken": format!("r-{acc}"), "expiresAt": 1_795_377_583_375_i64}});
            std::fs::write(dir.join(".credentials.json"), creds.to_string()).unwrap();
            let cj = serde_json::json!({"oauthAccount": {"accountUuid": acc,
                "organizationUuid": format!("org-{acc}")}});
            std::fs::write(dir.join(".claude.json"), cj.to_string()).unwrap();
            crate::claude::seats::Seat::new(label, dir.clone(), dir.join(".claude.json"), false)
        };
        let (work, spare) = (seat("work", "a"), seat("spare", "b"));
        let mut v = crate::vault::Vault::open(&vault).unwrap();
        v.edit(|tx| tx.capture(&work, Some("a"))).unwrap();
        v.edit(|tx| tx.capture(&spare, Some("b"))).unwrap();

        let transcript = work.dir.join("s1.jsonl");
        let response = |ts: chrono::DateTime<Utc>| {
            format!(
                r#"{{"type":"assistant","timestamp":"{}","message":{{"id":"m{}","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#,
                ts.to_rfc3339(),
                ts.timestamp_millis()
            )
        };
        let owner = r#"{"type":"session-owner","accountUuid":"a","organizationUuid":"org-a","sessionId":"s1"}"#;
        let before = Utc::now() - chrono::Duration::hours(1);
        std::fs::write(&transcript, format!("{owner}\n{}\n", response(before))).unwrap();
        let input = |pct: f64| {
            parse_input(&format!(
                r#"{{"session_id":"s1","transcript_path":{},"rate_limits":{{"seven_day":{{"used_percentage":{pct},"resets_at":1795960000}}}}}}"#,
                serde_json::Value::String(transcript.display().to_string())
            ))
        };
        let file = file_for(&data, &work.dir);
        let booked = || {
            let r = read(&file).unwrap();
            (r.account.as_str().to_string(), r.seven_day.unwrap().0)
        };

        v.edit(|tx| tx.switch(&work, "b")).unwrap();
        // The session sat idle through the switch: its line repeats a response from before it.
        let now = Utc::now() + chrono::Duration::minutes(1);
        record(&input(80.0), &data, &vault, &home, &work.dir, now);
        assert_eq!(booked(), ("a/org-a".to_string(), 80.0));

        // It answers again: under the new login, while its owner record still says `a`.
        let after = Utc::now();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        std::io::Write::write_all(&mut f, format!("{owner}\n{}\n", response(after)).as_bytes())
            .unwrap();
        record(&input(91.0), &data, &vault, &home, &work.dir, now);
        assert_eq!(booked(), ("b/org-b".to_string(), 91.0));
    }

    fn ts(s: &str) -> chrono::DateTime<Utc> {
        s.parse().unwrap()
    }

    /// A seat whose login names its account (`accountUuid`/`organizationUuid`, as recent Claude
    /// Code writes it), the credentials written at `written`, the profile naming the same.
    fn named_login(dir: &Path, acc: &str, written: chrono::DateTime<Utc>) {
        std::fs::create_dir_all(dir).unwrap();
        let creds = serde_json::json!({"claudeAiOauth": {"accessToken": format!("acc-{acc}"),
            "refreshToken": format!("r-{acc}"), "expiresAt": 1_795_377_583_375_i64,
            "accountUuid": acc, "organizationUuid": format!("org-{acc}")}});
        let path = dir.join(".credentials.json");
        std::fs::write(&path, creds.to_string()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written.into())
            .unwrap();
        let cj = serde_json::json!({"oauthAccount": {"accountUuid": acc,
            "organizationUuid": format!("org-{acc}")}});
        std::fs::write(dir.join(".claude.json"), cj.to_string()).unwrap();
    }

    /// A transcript line of a response at `at`.
    fn response_at(at: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{at}","message":{{"id":"m-{at}","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#
        )
    }

    fn week_input(transcript: &Path, pct: f64) -> input::Input {
        parse_input(&format!(
            r#"{{"session_id":"s1","transcript_path":{},"rate_limits":{{"seven_day":{{"used_percentage":{pct},"resets_at":1795960000}}}}}}"#,
            serde_json::Value::String(transcript.display().to_string())
        ))
    }

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
    }

    const OWNER_OLD: &str = r#"{"type":"session-owner","accountUuid":"old","organizationUuid":"org-old","sessionId":"s1"}"#;

    /// Seen on Claude Code 2.1.337: a `/login` in a running session, which the vault did not
    /// make. The session's requests go out under the new login, its `session-owner` records keep
    /// naming the account it started with, and the vault records no switch. The login names its
    /// account: a response after the login file was written is the login's, one from before it
    /// (an idle session repeating its last line) still the owner's.
    #[test]
    fn after_a_login_the_vault_did_not_make_a_reading_is_the_logins_not_the_stale_owners() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let dir = home.join(".claude-work");
        named_login(&dir, "new", ts("2026-12-05T21:05:19Z"));
        let transcript = dir.join("s1.jsonl");
        let file = file_for(&data, &dir);
        let booked = || {
            let r = read(&file).unwrap();
            (r.account.as_str().to_string(), r.seven_day.unwrap().0)
        };
        let now = ts("2026-12-05T23:30:00Z");

        // The session's last response came before the login: its owner's numbers.
        append(
            &transcript,
            &format!("{OWNER_OLD}\n{}\n", response_at("2026-12-05T20:58:37Z")),
        );
        record(
            &week_input(&transcript, 74.0),
            &data,
            &vault,
            &home,
            &dir,
            now,
        );
        assert_eq!(booked(), ("old/org-old".to_string(), 74.0));

        // It answers under the new login while its owner record still says `old`.
        append(
            &transcript,
            &format!("{OWNER_OLD}\n{}\n", response_at("2026-12-05T23:27:33Z")),
        );
        record(
            &week_input(&transcript, 23.0),
            &data,
            &vault,
            &home,
            &dir,
            now,
        );
        assert_eq!(booked(), ("new/org-new".to_string(), 23.0));
    }

    /// A reading an older swarmy booked to the stale owner is booked again to the login's
    /// account at the next line, though the numbers did not move; once it is the login's, the
    /// same numbers write nothing again.
    #[test]
    fn a_kept_reading_of_another_account_than_the_logins_is_booked_again_on_the_same_numbers() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let dir = home.join(".claude-work");
        named_login(&dir, "new", ts("2026-12-05T21:05:19Z"));
        let transcript = dir.join("s1.jsonl");
        let file = file_for(&data, &dir);
        let stale = reading::LiveLimits {
            v: reading::VERSION,
            at: ts("2026-12-05T23:27:33Z"),
            account: crate::core::ids::AccountId::new("old/org-old"),
            config_dir: dir.display().to_string(),
            session_id: Some("s1".into()),
            five_hour: None,
            seven_day: Some((
                23.0,
                chrono::DateTime::from_timestamp(1_795_960_000, 0).unwrap(),
            )),
        };
        write(&file, &stale).unwrap();
        append(
            &transcript,
            &format!("{OWNER_OLD}\n{}\n", response_at("2026-12-05T23:40:00Z")),
        );
        let now = ts("2026-12-05T23:41:00Z");
        record(
            &week_input(&transcript, 23.0),
            &data,
            &vault,
            &home,
            &dir,
            now,
        );
        let r = read(&file).unwrap();
        assert_eq!(
            (r.account.as_str(), r.seven_day.unwrap().0, r.at),
            ("new/org-new", 23.0, ts("2026-12-05T23:40:00Z"))
        );
        let stamp = std::fs::metadata(&file).unwrap().modified().unwrap();
        record(
            &week_input(&transcript, 23.0),
            &data,
            &vault,
            &home,
            &dir,
            now + chrono::Duration::minutes(5),
        );
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), stamp);
    }

    /// The login's file written after the response (Claude Code refreshed the token, or another
    /// login came in) says nothing about that response: the owner keeps it, and a refresh of the
    /// owner's own login changes nothing either.
    #[test]
    fn a_login_file_written_after_the_response_leaves_the_response_to_its_owner() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let dir = home.join(".claude-work");
        let transcript = dir.join("s1.jsonl");
        named_login(&dir, "new", ts("2026-12-06T05:01:19Z"));
        // After the dir exists: a seat's id is its canonical path (`/private/var` on macOS).
        let file = file_for(&data, &dir);
        append(
            &transcript,
            &format!("{OWNER_OLD}\n{}\n", response_at("2026-12-06T04:00:00Z")),
        );
        let now = ts("2026-12-06T05:02:00Z");
        record(
            &week_input(&transcript, 30.0),
            &data,
            &vault,
            &home,
            &dir,
            now,
        );
        assert_eq!(read(&file).unwrap().account.as_str(), "old/org-old");

        // The owner's own login, refreshed after the response: still the owner's.
        named_login(&dir, "old", ts("2026-12-06T05:01:30Z"));
        record(
            &week_input(&transcript, 31.0),
            &data,
            &vault,
            &home,
            &dir,
            now,
        );
        assert_eq!(read(&file).unwrap().account.as_str(), "old/org-old");
    }

    /// After a vault switch to a login whose profile the vault had not saved, `.claude.json`
    /// still names the previous account and the numbers used to go nowhere. A login that names
    /// its account says whose they are.
    #[test]
    fn after_a_vault_switch_a_login_that_names_its_account_books_the_numbers_before_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let (data, home) = (t.path().join("data"), t.path().join("home"));
        let vault = data.join("vault");
        let (work_dir, spare_dir) = (home.join(".claude-work"), home.join(".claude-spare"));
        let long_ago = Utc::now() - chrono::Duration::days(1);
        named_login(&work_dir, "a", long_ago);
        named_login(&spare_dir, "b", long_ago);
        let seat = |label: &str, dir: &Path| {
            crate::claude::seats::Seat::new(
                label,
                dir.to_path_buf(),
                dir.join(".claude.json"),
                false,
            )
        };
        let (work, spare) = (seat("work", &work_dir), seat("spare", &spare_dir));
        let mut v = crate::vault::Vault::open(&vault).unwrap();
        v.edit(|tx| tx.capture(&work, Some("a"))).unwrap();
        // b is saved without its profile: after the switch, nobody vouches for work's profile.
        std::fs::write(spare_dir.join(".claude.json"), "{}").unwrap();
        v.edit(|tx| tx.capture(&spare, Some("b"))).unwrap();
        v.edit(|tx| tx.switch(&work, "b")).unwrap();
        let sw = crate::vault::last_switch(&vault, &work.id)
            .unwrap()
            .unwrap();
        assert!(!sw.account_known, "the profile still names a");

        let transcript = work_dir.join("s1.jsonl");
        let owner = r#"{"type":"session-owner","accountUuid":"a","organizationUuid":"org-a","sessionId":"s1"}"#;
        let after = (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        append(&transcript, &format!("{owner}\n{}\n", response_at(&after)));
        record(
            &week_input(&transcript, 12.0),
            &data,
            &vault,
            &home,
            &work_dir,
            Utc::now() + chrono::Duration::minutes(1),
        );
        let r = read(&file_for(&data, &work_dir)).unwrap();
        assert_eq!(
            (r.account.as_str(), r.seven_day.unwrap().0),
            ("b/org-b", 12.0)
        );
    }
}
