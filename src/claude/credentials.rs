//! The OAuth login of a seat: `claudeAiOauth` in `<config dir>/.credentials.json` (Linux and
//! Windows) or, on macOS, a Keychain item. Token values never leave this module except through
//! `Secret`, which does not print them.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::core::ids::AccountId;
pub use crate::core::login::{LoginMeta, Secret};

/// The account a seat's login names itself, and when its credentials file was last written.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantAccount {
    pub account: AccountId,
    pub written_at: DateTime<Utc>,
}

/// The account of the login in `config_dir`'s `.credentials.json`, when the grant names it
/// (`accountUuid`/`organizationUuid`, written by recent Claude Code versions). Unlike the
/// profile in `.claude.json` and the transcripts' `session-owner` records, it always describes
/// the login Claude Code sends requests with: it reads that file again when it changes
/// (verified on 2.1.332). None without the file (macOS keeps the login in the Keychain), for a
/// signed-out seat, a grant that names no account, or a file that cannot be read. One small
/// read, for `swarmy statusline` and `swarmy guard`; the tokens go no further than this call.
pub fn grant_account(config_dir: &Path) -> Option<GrantAccount> {
    let path = config_dir.join(".credentials.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let written_at = DateTime::<Utc>::from(std::fs::metadata(&path).ok()?.modified().ok()?);
    let account = parse_login(&text).ok()??.meta().account?;
    Some(GrantAccount {
        account: AccountId::new(account),
        written_at,
    })
}

/// Extracts `claudeAiOauth` from the text of a credentials file or of a backup holding just
/// `{"claudeAiOauth": {...}}`.
pub fn parse_login(text: &str) -> anyhow::Result<Option<Secret>> {
    let v: Value = serde_json::from_str(text)?;
    Ok(v.get("claudeAiOauth")
        .filter(|x| x.is_object())
        .cloned()
        .map(Secret::new)
        .filter(Secret::has_token))
}

/// Puts `login` into the credentials file text, keeping every other key (`mcpOAuth` tokens belong
/// to the config dir, not to the account, and must survive a switch).
pub fn with_login(text: Option<&str>, login: &Secret) -> anyhow::Result<String> {
    let mut m: serde_json::Map<String, Value> = match text {
        Some(t) if !t.trim().is_empty() => serde_json::from_str(t)?,
        _ => serde_json::Map::new(),
    };
    m.insert("claudeAiOauth".into(), login.expose().clone());
    Ok(serde_json::to_string(&m)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREDS: &str = r#"{"mcpOAuth":{"plugin:x|1":{"accessToken":"m"}},
      "claudeAiOauth":{"accessToken":"sk-a","refreshToken":"sk-r","expiresAt":1795377583375,
      "refreshTokenExpiresAt":1797969583375,"scopes":["user:inference"],"subscriptionType":"max",
      "rateLimitTier":"default_claude_max_20x"}}"#;

    #[test]
    fn parses_meta_without_exposing_tokens() {
        let s = parse_login(CREDS).unwrap().unwrap();
        let m = s.meta();
        assert_eq!(m.fingerprint, crate::core::login::fingerprint("sk-r"));
        assert_eq!(m.fingerprint.len(), 16);
        assert_eq!(m.subscription_type.as_deref(), Some("max"));
        assert!(m.refresh_expires_at.is_some());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("sk-a") && !dbg.contains("sk-r"), "{dbg}");
    }

    #[test]
    fn replacing_the_login_keeps_mcp_tokens() {
        let other = Secret::new(serde_json::json!({"accessToken": "sk-b", "refreshToken": "sk-q"}));
        let out = with_login(Some(CREDS), &other).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "sk-q");
        assert_eq!(v["mcpOAuth"]["plugin:x|1"]["accessToken"], "m");
        let fresh = with_login(None, &other).unwrap();
        assert!(fresh.contains("sk-q"));
    }

    #[test]
    fn backup_files_hold_just_the_login() {
        assert!(
            parse_login(r#"{"claudeAiOauth":{"refreshToken":"x"}}"#)
                .unwrap()
                .is_some()
        );
        assert!(parse_login(r#"{"mcpOAuth":{}}"#).unwrap().is_none());
    }

    #[test]
    fn a_grant_names_its_account_only_when_it_carries_one() {
        let t = tempfile::tempdir().unwrap();
        let write = |text: &str| std::fs::write(t.path().join(".credentials.json"), text).unwrap();
        assert_eq!(
            grant_account(t.path()),
            None,
            "no file (macOS: the Keychain)"
        );
        write(CREDS);
        assert_eq!(
            grant_account(t.path()),
            None,
            "an older grant names no account"
        );
        write(
            r#"{"claudeAiOauth":{"accessToken":"sk-a","refreshToken":"sk-r",
            "accountUuid":"u1","organizationUuid":"org-1"}}"#,
        );
        let g = grant_account(t.path()).unwrap();
        assert_eq!(g.account, AccountId::new("u1/org-1"));
        let mtime = std::fs::metadata(t.path().join(".credentials.json"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(g.written_at, DateTime::<Utc>::from(mtime));
        // Signing out leaves the object with empty tokens: no login, so no account.
        write(r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","accountUuid":"u1"}}"#);
        assert_eq!(grant_account(t.path()), None);
        write("{not json");
        assert_eq!(grant_account(t.path()), None);
    }
}
