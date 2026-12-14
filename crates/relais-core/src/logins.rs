//! Each account's sign-in with Claude: whether it holds, and the date it ends.
//! Claude Code states both (`claude auth status`, `loginExpiresAt`): a sign-in
//! ends at a date set when it is made, about four weeks later, which using the
//! account never moves. Relais reads no credential.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::claude::cli::AuthStatus;
use crate::error::{Error, Result};
use crate::fsutil;

/// A sign-in ending within this time is worth renewing now.
pub const ENDING_SOON: i64 = 5 * 86_400;

/// What was last seen of an account's sign-in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Login {
    /// Signed in with the account's own address.
    pub signed_in: bool,
    /// Unix seconds when Claude Code says the sign-in ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub checked_at: i64,
    /// The end date the user was already told about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginState {
    /// No check yet, or a Claude Code that states no end date.
    Unknown,
    SignedOut,
    /// Ends at this time, within [`ENDING_SOON`].
    Ending(i64),
    Holds(i64),
}

impl Login {
    pub fn state(&self, now: i64) -> LoginState {
        if !self.signed_in {
            return LoginState::SignedOut;
        }
        match self.expires_at {
            Some(at) if at <= now => LoginState::SignedOut,
            Some(at) if at - now <= ENDING_SOON => LoginState::Ending(at),
            Some(at) => LoginState::Holds(at),
            None => LoginState::Unknown,
        }
    }
}

/// One file for all accounts: `~/.relais/logins.json`.
#[derive(Debug, Clone)]
pub struct LoginStore {
    path: PathBuf,
}

impl LoginStore {
    pub fn new(relais_dir: &Path) -> Self {
        LoginStore {
            path: relais_dir.join("logins.json"),
        }
    }

    pub fn all(&self) -> BTreeMap<String, Login> {
        fsutil::read_json(&self.path)
            .ok()
            .flatten()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, alias: &str) -> Option<Login> {
        self.all().remove(alias)
    }

    /// Keeps what Claude Code just said of `alias`, whose account signs in
    /// with `email`. A profile holding another address is not this account's
    /// sign-in.
    pub fn note(
        &self,
        alias: &str,
        status: &AuthStatus,
        email: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let another = match (&status.email, email) {
            (Some(there), Some(ours)) => !there.eq_ignore_ascii_case(ours),
            _ => false,
        };
        let signed_in = status.logged_in && !another;
        // Checks run side by side, one per account.
        let _lock = self.lock()?;
        let mut all = self.all();
        let told = all.get(alias).and_then(|known| known.told);
        all.insert(
            alias.to_string(),
            Login {
                signed_in,
                expires_at: status.login_expires_at.filter(|_| signed_in),
                checked_at: now,
                told,
            },
        );
        self.save(&all)
    }

    /// Accounts whose sign-in ends soon and that the user has not been told
    /// about for that date; they are noted as told.
    pub fn take_ending(&self, now: i64) -> Result<Vec<(String, i64)>> {
        let _lock = self.lock()?;
        let mut all = self.all();
        let mut due = Vec::new();
        for (alias, login) in &mut all {
            if let LoginState::Ending(at) = login.state(now) {
                if login.told != Some(at) {
                    login.told = Some(at);
                    due.push((alias.clone(), at));
                }
            }
        }
        if !due.is_empty() {
            self.save(&all)?;
        }
        Ok(due)
    }

    fn lock(&self) -> Result<fsutil::ConfigLock> {
        fsutil::ConfigLock::acquire(&self.path, Duration::from_secs(10))
    }

    fn save(&self, all: &BTreeMap<String, Login>) -> Result<()> {
        let value = serde_json::to_value(all).map_err(|e| Error::Json {
            path: self.path.clone(),
            source: e,
        })?;
        fsutil::write_json_atomic(&self.path, &value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_797_260_000;
    const DAY: i64 = 86_400;

    fn status(email: &str, ends: Option<i64>) -> AuthStatus {
        AuthStatus {
            logged_in: true,
            email: Some(email.into()),
            org_id: None,
            org_name: None,
            subscription_type: None,
            login_expires_at: ends,
        }
    }

    fn login(signed_in: bool, ends: Option<i64>) -> Login {
        Login {
            signed_in,
            expires_at: ends,
            checked_at: NOW,
            told: None,
        }
    }

    #[test]
    fn a_sign_in_is_holding_ending_or_gone() {
        assert_eq!(
            login(true, Some(NOW + 20 * DAY)).state(NOW),
            LoginState::Holds(NOW + 20 * DAY)
        );
        assert_eq!(
            login(true, Some(NOW + 3 * DAY)).state(NOW),
            LoginState::Ending(NOW + 3 * DAY)
        );
        assert_eq!(login(true, Some(NOW - 1)).state(NOW), LoginState::SignedOut);
        assert_eq!(login(false, None).state(NOW), LoginState::SignedOut);
        assert_eq!(login(true, None).state(NOW), LoginState::Unknown);
    }

    #[test]
    fn a_profile_holding_another_address_is_not_signed_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoginStore::new(dir.path());

        store
            .note(
                "work",
                &status("other@example.com", Some(NOW + DAY)),
                Some("work@example.com"),
                NOW,
            )
            .unwrap();

        let known = store.get("work").unwrap();
        assert!(!known.signed_in);
        assert_eq!(known.expires_at, None);
    }

    #[test]
    fn checks_run_side_by_side_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoginStore::new(dir.path());

        std::thread::scope(|scope| {
            for n in 0..12 {
                let store = store.clone();
                scope.spawn(move || {
                    let alias = format!("a{n}");
                    store
                        .note(&alias, &status("x@example.com", None), None, NOW)
                        .unwrap();
                });
            }
        });

        assert_eq!(store.all().len(), 12);
    }

    #[test]
    fn an_end_date_is_told_once_and_again_after_a_new_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = LoginStore::new(dir.path());
        let work = |ends| status("work@example.com", Some(ends));
        let note = |ends| {
            store
                .note("work", &work(ends), Some("work@example.com"), NOW)
                .unwrap()
        };

        note(NOW + 3 * DAY);
        assert_eq!(
            store.take_ending(NOW).unwrap(),
            vec![("work".to_string(), NOW + 3 * DAY)]
        );
        note(NOW + 3 * DAY);
        assert!(store.take_ending(NOW).unwrap().is_empty());

        note(NOW + 4 * DAY);
        assert_eq!(store.take_ending(NOW).unwrap().len(), 1);
    }
}
