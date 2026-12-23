//! What each `relais` subcommand does.

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use relais_core::artifacts::{Entry, Library, Publisher};
use relais_core::claude::cli as claude;
use relais_core::claude::desktop_app::{DesktopApp, DESKTOP_QUIT_WAIT, DESKTOP_SIGN_IN_WAIT};
use relais_core::claude::desktop_carry::OwnConversations;
use relais_core::claude::desktop_switch::{self, SignIn, Started, SwitchPlan};
use relais_core::claude::{desktop_identity, transcripts, usage_probe};
use relais_core::logins::LoginState;
use relais_core::registry::{self, Account};
use relais_core::service::{Relais, SignedIn, MEASURED_LATELY};
use relais_core::usage::Availability;
use relais_core::{integration, Error, Layout};

use crate::format;
use crate::i18n::t;

/// A failure already worded for the user, or one from the core.
pub enum Failure {
    Core(Error),
    Message(String),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure::Core(error)
    }
}

impl Failure {
    pub fn describe(&self) -> String {
        match self {
            Failure::Message(message) => message.clone(),
            Failure::Core(Error::UnknownAccount(alias)) => {
                t("error.unknown_account", &[("alias", alias)])
            }
            Failure::Core(Error::DuplicateAlias(alias)) => {
                t("error.duplicate_alias", &[("alias", alias)])
            }
            Failure::Core(Error::DuplicateEmail(email)) => {
                t("error.duplicate_email", &[("email", email)])
            }
            Failure::Core(Error::NoAccounts) => t("error.no_accounts", &[]),
            Failure::Core(Error::AlreadyOnDefaultProfile(alias)) => {
                t("error.adopt_nothing_to_do", &[("alias", alias)])
            }
            Failure::Core(Error::NoDefaultProfileAccount) => {
                t("error.adopt_no_default_account", &[])
            }
            Failure::Core(Error::ClaudeNotFound) => t("error.claude_not_found", &[]),
            Failure::Core(Error::DesktopStillRunning) => t("desktop.still_running", &[]),
            Failure::Core(Error::DesktopNotOpened) => t("desktop.open_failed", &[]),
            Failure::Core(other) => t("error.generic", &[("details", &other.to_string())]),
        }
    }
}

pub type Outcome = Result<i32, Failure>;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn warn(message: String) {
    eprintln!("{}", t("warn.prefix", &[("message", &message)]));
}

fn claude_binary() -> Result<PathBuf, Failure> {
    let override_path = std::env::var_os(claude::CLAUDE_BIN_ENV).map(PathBuf::from);
    claude::find_claude_binary(
        override_path.as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
    .ok_or(Failure::Core(Error::ClaudeNotFound))
}

fn load() -> Result<Relais, Failure> {
    Ok(Relais::load(Layout::from_env()?)?)
}

fn require_accounts(relais: &Relais) -> Result<(), Failure> {
    if relais.registry.accounts.is_empty() {
        return Err(Failure::Core(Error::NoAccounts));
    }
    Ok(())
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

/// Ignores Ctrl+C and Ctrl+\ in Relais while Claude runs in the foreground, so
/// they reach Claude only and Relais is still there when Claude exits.
struct IgnoreInterrupts {
    previous: [(i32, usize); 2],
}

extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

const SIGINT: i32 = 2;
const SIGQUIT: i32 = 3;
const SIG_IGN: usize = 1;

impl IgnoreInterrupts {
    fn new() -> Self {
        // SAFETY: `signal` with SIG_IGN only changes this process's disposition.
        let previous = unsafe {
            [
                (SIGINT, signal(SIGINT, SIG_IGN)),
                (SIGQUIT, signal(SIGQUIT, SIG_IGN)),
            ]
        };
        IgnoreInterrupts { previous }
    }
}

impl Drop for IgnoreInterrupts {
    fn drop(&mut self) {
        for (signum, handler) in self.previous {
            // SAFETY: restores the disposition saved in `new`.
            unsafe {
                signal(signum, handler);
            }
        }
    }
}

/// Runs Claude Code for one profile and waits for it.
fn run_claude(
    binary: &Path,
    config_dir: Option<&Path>,
    args: &[OsString],
    cwd: Option<&Path>,
) -> Result<ExitStatus, Failure> {
    let mut command = claude::command_for_profile(binary, config_dir);
    command.args(args);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let mut child = command
        .spawn()
        .map_err(|e| Failure::Message(t("error.generic", &[("details", &e.to_string())])))?;
    // Installed after the spawn: an ignored signal would be inherited by Claude.
    let _guard = IgnoreInterrupts::new();
    child
        .wait()
        .map_err(|e| Failure::Message(t("error.generic", &[("details", &e.to_string())])))
}

/// Links the profile and syncs shared settings; problems are reported, never fatal.
fn prepare(relais: &Relais, account: &Account) {
    if let Err(error) = relais.prepare_profile(account) {
        warn(t(
            "warn.profile",
            &[("alias", &account.alias), ("details", &error.to_string())],
        ));
    }
    if let Err(error) = relais.sync_shared_config(now()) {
        warn(t("warn.sync", &[("details", &error.to_string())]));
    }
}

pub fn init(alias: Option<String>) -> Outcome {
    let binary = claude_binary()?;
    let mut relais = load()?;
    if !relais.registry.accounts.is_empty() {
        println!("{}", t("init.already", &[]));
        return list_accounts();
    }
    let status = claude::auth_status(&binary, None)?;
    if !status.logged_in {
        return Err(Failure::Message(t("error.not_logged_in_default", &[])));
    }
    let identity = claude::read_account_identity(&relais.layout.claude_global_config)?;
    let email = status
        .email
        .clone()
        .or_else(|| identity.as_ref().and_then(|i| i.email.clone()));
    let alias = match alias {
        Some(alias) => validate_alias(&alias)?,
        None => alias_from_email(email.as_deref()),
    };
    relais.registry.add(Account {
        alias: alias.clone(),
        email: email.clone(),
        account_uuid: identity.as_ref().and_then(|i| i.account_uuid.clone()),
        org_id: identity
            .as_ref()
            .and_then(|i| i.org_id.clone())
            .or(status.org_id),
        config_dir: None,
        chrome_profile: None,
        color: None,
    })?;
    relais.save()?;
    println!(
        "{}",
        t(
            "init.done",
            &[
                ("alias", &alias),
                ("email", email.as_deref().unwrap_or("?"))
            ]
        )
    );
    println!("{}", t("init.next", &[]));
    Ok(0)
}

fn validate_alias(alias: &str) -> Result<String, Failure> {
    let valid = !alias.is_empty()
        && alias.len() <= 32
        && alias
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if valid {
        Ok(alias.to_string())
    } else {
        Err(Failure::Message(t("error.invalid_alias", &[])))
    }
}

fn alias_from_email(email: Option<&str>) -> String {
    let local = email.and_then(|e| e.split('@').next()).unwrap_or("main");
    let cleaned: String = local
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "main".to_string()
    } else {
        cleaned
    }
}

/// Adds an account. `target` is an email (the name is derived from it and the
/// sign-in must match it) or a short name.
pub fn account_add(target: &str) -> Outcome {
    let binary = claude_binary()?;
    let mut relais = load()?;
    require_accounts(&relais)?;
    let taken: Vec<String> = relais
        .registry
        .accounts
        .iter()
        .map(|a| a.alias.clone())
        .collect();
    let taken: Vec<&str> = taken.iter().map(String::as_str).collect();
    let (alias, expected_email) = if target.contains('@') {
        (
            registry::alias_from_email(target, &taken),
            Some(target.trim().to_string()),
        )
    } else {
        (validate_alias(target)?, None)
    };
    if let Some(email) = &expected_email {
        if is_registered(&relais, email, &alias) {
            return Err(Failure::Core(Error::DuplicateEmail(email.clone())));
        }
    }
    let config_dir = relais.layout.profile_dir(&alias);
    let account_dir = config_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| config_dir.clone());
    let chrome_profile = format!("Relais-{alias}");
    relais.registry.add(Account {
        alias: alias.clone(),
        email: None,
        account_uuid: None,
        org_id: None,
        config_dir: Some(config_dir.clone()),
        chrome_profile: Some(chrome_profile.clone()),
        color: None,
    })?;
    let account = relais
        .registry
        .get(&alias)
        .cloned()
        .ok_or_else(|| Error::UnknownAccount(alias.clone()))?;
    prepare(&relais, &account);

    println!("{}", t("add.signin", &[("alias", &alias)]));
    let mut login = claude::command_for_profile(&binary, Some(&config_dir));
    login.args(["auth", "login", "--claudeai"]);
    if let Some(opener) = write_browser_opener(&account_dir, &chrome_profile) {
        login.env("BROWSER", opener);
    }
    let login = login
        .status()
        .map_err(|e| Failure::Message(t("error.generic", &[("details", &e.to_string())])))?;
    let status = claude::auth_status(&binary, Some(&config_dir))
        .ok()
        .filter(|s| s.logged_in);
    let Some(status) = status.filter(|_| login.success()) else {
        forget_profile(&account_dir);
        return Err(Failure::Message(t(
            "error.login_failed",
            &[("alias", &alias)],
        )));
    };

    let email = status.email.clone();
    if let (Some(expected), Some(actual)) = (&expected_email, &email) {
        if !expected.eq_ignore_ascii_case(actual) {
            forget_profile(&account_dir);
            return Err(Failure::Message(t(
                "error.wrong_account",
                &[("expected", expected), ("actual", actual)],
            )));
        }
    }
    if let Some(email) = &email {
        if is_registered(&relais, email, &alias) {
            forget_profile(&account_dir);
            return Err(Failure::Core(Error::DuplicateEmail(email.clone())));
        }
    }
    let identity = claude::read_account_identity(&config_dir.join(".claude.json"))?;
    if let Some(entry) = relais
        .registry
        .accounts
        .iter_mut()
        .find(|a| a.alias == alias)
    {
        entry.email = email.clone();
        entry.account_uuid = identity.as_ref().and_then(|i| i.account_uuid.clone());
        entry.org_id = identity
            .as_ref()
            .and_then(|i| i.org_id.clone())
            .or(status.org_id.clone());
    }
    relais.save()?;
    prepare(&relais, &account);
    relais.note_login(&alias, &status, now());
    println!(
        "{}",
        t(
            "add.done",
            &[
                ("alias", &alias),
                ("email", email.as_deref().unwrap_or("?"))
            ]
        )
    );
    Ok(0)
}

fn is_registered(relais: &Relais, email: &str, except_alias: &str) -> bool {
    relais.registry.accounts.iter().any(|other| {
        other.alias != except_alias
            && other
                .email
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(email))
    })
}

/// Removes an account folder that never got registered. `remove_dir_all`
/// deletes symbolic links themselves and never what they point to, so
/// `~/.claude` is untouched.
fn forget_profile(account_dir: &Path) {
    let _ = std::fs::remove_dir_all(account_dir);
}

/// The Chrome application to open sign-in pages with: `$RELAIS_CHROME_APP`,
/// else Google Chrome when it is installed.
fn chrome_app() -> Option<String> {
    if let Some(app) = std::env::var_os("RELAIS_CHROME_APP").and_then(|a| a.into_string().ok()) {
        return Some(app);
    }
    Path::new("/Applications/Google Chrome.app")
        .exists()
        .then(|| "Google Chrome".to_string())
}

/// Writes the script Claude Code runs as `BROWSER` during sign-in: it opens
/// the page in this account's own Chrome profile, so the browser where
/// another account is signed in to claude.ai is left alone.
fn write_browser_opener(account_dir: &Path, chrome_profile: &str) -> Option<PathBuf> {
    let app = chrome_app()?;
    std::fs::create_dir_all(account_dir).ok()?;
    let path = account_dir.join("open-browser");
    let script = format!(
        "#!/bin/sh\n# Opens Claude's sign-in page in this account's own Chrome profile.\nexec /usr/bin/open -na {} --args --profile-directory={} \"$@\"\n",
        shell_quote(&app),
        shell_quote(chrome_profile)
    );
    std::fs::write(&path, script).ok()?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).ok()?;
    Some(path)
}

/// Signs an account in again, in its own profile; the sign-in page opens in
/// the account's own Chrome profile. A sign-in with another email is signed
/// out again, so the profile never carries the wrong account.
pub fn account_login(alias: &str) -> Outcome {
    let binary = claude_binary()?;
    let relais = load()?;
    let account = relais
        .registry
        .get(alias)
        .cloned()
        .ok_or_else(|| Error::UnknownAccount(alias.to_string()))?;
    prepare(&relais, &account);
    println!("{}", t("login.signin", &[("alias", alias)]));
    // Without a Chrome profile of its own the page opens wherever claude.ai
    // is already signed in: the wrong account there would sign this one out.
    if account.chrome_profile.is_none() || account.config_dir.is_none() {
        let email = account.email.clone().unwrap_or_default();
        println!(
            "{}",
            t(
                "login.default_browser",
                &[("alias", alias), ("email", &email)]
            )
        );
    }
    let config_dir = account.config_dir.as_deref();
    let mut login = claude::command_for_profile(&binary, config_dir);
    login.args(["auth", "login", "--claudeai"]);
    if let (Some(dir), Some(chrome_profile)) = (config_dir, &account.chrome_profile) {
        let account_dir = dir.parent().unwrap_or(dir);
        if let Some(opener) = write_browser_opener(account_dir, chrome_profile) {
            login.env("BROWSER", opener);
        }
    }
    let login = login
        .status()
        .map_err(|e| Failure::Message(t("error.generic", &[("details", &e.to_string())])))?;
    let status = claude::auth_status(&binary, config_dir)
        .ok()
        .filter(|s| s.logged_in && login.success())
        .ok_or_else(|| Failure::Message(t("error.relogin_failed", &[("alias", alias)])))?;
    if let (Some(expected), Some(actual)) = (&account.email, &status.email) {
        if !expected.eq_ignore_ascii_case(actual) {
            let _ = claude::command_for_profile(&binary, config_dir)
                .args(["auth", "logout"])
                .status();
            return Err(Failure::Message(t(
                "error.relogin_wrong_account",
                &[("expected", expected), ("actual", actual)],
            )));
        }
    }
    relais.note_login(alias, &status, now());
    println!(
        "{}",
        t(
            "login.done",
            &[
                ("alias", alias),
                ("email", status.email.as_deref().unwrap_or("?"))
            ]
        )
    );
    Ok(0)
}

/// Records that someone signed another account in on the default profile
/// (`/login` inside Claude Code): that account takes the profile, and the one
/// recorded there until now moves to a profile of its own.
pub fn account_adopt(alias: Option<String>) -> Outcome {
    let binary = claude_binary()?;
    let mut relais = load()?;
    require_accounts(&relais)?;
    let alias = alias.map(|a| validate_alias(&a)).transpose()?;
    let status = claude::auth_status(&binary, None)
        .ok()
        .filter(|s| s.logged_in)
        .ok_or_else(|| Failure::Message(t("error.adopt_not_signed_in", &[])))?;
    let identity = claude::read_account_identity(&relais.layout.claude_global_config)?;
    let email = status
        .email
        .clone()
        .or_else(|| identity.as_ref().and_then(|i| i.email.clone()))
        .ok_or_else(|| Failure::Message(t("error.adopt_unknown_email", &[])))?;
    let previous_email = relais
        .registry
        .find_by_config_dir(None)
        .and_then(|a| a.email.clone())
        .unwrap_or_else(|| "?".to_string());
    let adoption = relais.adopt_default_profile(
        SignedIn {
            email: email.clone(),
            account_uuid: identity.as_ref().and_then(|i| i.account_uuid.clone()),
            org_id: identity
                .as_ref()
                .and_then(|i| i.org_id.clone())
                .or(status.org_id),
        },
        alias.as_deref(),
        now(),
    )?;
    relais.save()?;
    println!(
        "{}",
        t(
            "adopt.done",
            &[
                ("alias", &adoption.alias),
                ("email", &email),
                ("previous", &adoption.previous),
                ("previous_email", &previous_email),
            ]
        )
    );
    Ok(0)
}

/// Signs accounts in again, one after the other: those signed out or ending
/// soon, or every account with `all` so that they all end on the same day.
pub fn account_renew(all: bool) -> Outcome {
    let relais = load()?;
    require_accounts(&relais)?;
    check_logins(&relais)?;
    let now = now();
    let due = if all {
        relais
            .registry
            .accounts
            .iter()
            .map(|account| account.alias.clone())
            .collect()
    } else {
        relais.accounts_to_renew(now)
    };
    if due.is_empty() {
        println!("{}", t("renew.none", &[]));
        print_logins(&relais, now);
        return Ok(0);
    }
    let interactive = std::io::stdin().is_terminal();
    for alias in &due {
        if interactive {
            let email = relais
                .registry
                .get(alias)
                .and_then(|account| account.email.clone())
                .unwrap_or_default();
            print!("{}", t("renew.ask", &[("alias", alias), ("email", &email)]));
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            if answer.trim().eq_ignore_ascii_case("s") {
                continue;
            }
        }
        // One account that fails does not stop the others.
        if let Err(failure) = account_login(alias) {
            warn(failure.describe());
        }
    }
    check_logins(&relais)?;
    print_logins(&relais, self::now());
    Ok(0)
}

/// Asks Claude Code about every account's sign-in, side by side.
fn check_logins(relais: &Relais) -> Result<(), Failure> {
    let binary = claude_binary()?;
    let now = now();
    std::thread::scope(|scope| {
        for account in &relais.registry.accounts {
            let binary = &binary;
            scope.spawn(move || {
                // Best effort: an account not checked keeps what was known.
                let _ = relais.check_login(&account.alias, binary, now);
            });
        }
    });
    Ok(())
}

/// Every account with the date its sign-in ends.
fn print_logins(relais: &Relais, now: i64) {
    for account in &relais.registry.accounts {
        let state = relais
            .login_of(&account.alias)
            .map_or(LoginState::Unknown, |login| login.state(now));
        let key = match state {
            LoginState::Holds(_) | LoginState::Ending(_) => "renew.until",
            LoginState::SignedOut => "renew.signed_out",
            LoginState::Unknown => "renew.unknown",
        };
        let date = match state {
            LoginState::Holds(at) | LoginState::Ending(at) => format::date(at),
            _ => String::new(),
        };
        println!("{}", t(key, &[("alias", &account.alias), ("date", &date)]));
    }
}

pub fn account_remove(alias: &str) -> Outcome {
    let mut relais = load()?;
    let removed = relais.registry.remove(alias)?;
    relais.save()?;
    let dir = removed
        .config_dir
        .unwrap_or_else(|| relais.layout.claude_dir.clone());
    println!(
        "{}",
        t(
            "remove.done",
            &[("alias", alias), ("dir", &dir.display().to_string())]
        )
    );
    Ok(0)
}

/// Lists the accounts. With `refresh`, first asks Claude Code (`/usage`,
/// nothing billed) for the limits of every account the status line has not
/// measured lately, so each shows when its week starts over.
pub fn list(refresh: bool) -> Outcome {
    if refresh {
        refresh_usage(&load()?);
    }
    list_accounts()
}

fn refresh_usage(relais: &Relais) {
    let Ok(binary) = claude_binary() else {
        return;
    };
    let now = now();
    std::thread::scope(|scope| {
        for account in &relais.registry.accounts {
            // Figures Claude Code fetched itself a moment ago need no asking again.
            let fetched = relais
                .adopt_cached_usage(&account.alias)
                .is_some_and(|reading| now - reading.observed_at < MEASURED_LATELY);
            // The account the terminals run on is measured by the status line.
            if fetched || relais.measured_lately(&account.alias, now) {
                continue;
            }
            let binary = &binary;
            scope.spawn(move || {
                // Fail open: an account not measured keeps its last figures.
                let _ = relais.refresh_usage(&account.alias, binary, chrono::Local::now());
            });
        }
    });
}

fn list_accounts() -> Outcome {
    let relais = load()?;
    require_accounts(&relais)?;
    let now = now();
    let width = relais
        .registry
        .accounts
        .iter()
        .map(|a| a.alias.len())
        .max()
        .unwrap_or(0);
    let email_width = relais
        .registry
        .accounts
        .iter()
        .map(|a| a.email.as_deref().unwrap_or("").len())
        .max()
        .unwrap_or(0);
    for account in &relais.registry.accounts {
        let marker = if relais.registry.active.as_deref() == Some(account.alias.as_str()) {
            "●"
        } else {
            " "
        };
        let usage = format::usage(relais.usage_of(&account.alias).as_ref(), now);
        println!(
            "{marker} {:<width$}  {:<email_width$}  {usage}",
            account.alias,
            account.email.as_deref().unwrap_or(""),
        );
        let login = relais
            .login_of(&account.alias)
            .map(|login| login.state(now));
        if let Some(line) = login.and_then(|state| format::login(state, &account.alias, now)) {
            println!("    {line}");
        }
        for line in format::resets(&relais.resets_of(&account.alias), now) {
            println!("    {line}");
        }
    }
    Ok(0)
}

pub fn switch(target: &str) -> Outcome {
    let mut relais = load()?;
    require_accounts(&relais)?;
    let now = now();
    let alias = match target {
        "next" => relais.registry.neighbour(1).map(|a| a.alias.clone()),
        "prev" | "previous" => relais.registry.neighbour(-1).map(|a| a.alias.clone()),
        "best" => Some(
            relais
                .best_other_account(now)
                .ok_or_else(|| Failure::Message(t("error.no_better_account", &[])))?,
        ),
        alias => Some(alias.to_string()),
    }
    .ok_or(Failure::Core(Error::NoAccounts))?;
    let left = relais.registry.active.clone().filter(|from| *from != alias);
    relais.registry.set_active(&alias)?;
    relais.save()?;
    if let Some(from) = &left {
        warn_without_copy(&relais, from);
    }
    if let Some(account) = relais.registry.get(&alias).cloned() {
        prepare(&relais, &account);
    }
    let usage = format!(
        " ({})",
        format::usage(relais.usage_of(&alias).as_ref(), now)
    );
    println!(
        "{}",
        t("switch.done", &[("alias", &alias), ("usage", &usage)])
    );
    println!("{}", t("switch.note", &[]));
    Ok(0)
}

pub fn sync() -> Outcome {
    let relais = load()?;
    require_accounts(&relais)?;
    relais.sync_shared_config(now())?;
    Ok(0)
}

/// Runs Claude Code with the active account, or with `account_override`.
/// Never stands in Claude's way: without accounts, it runs Claude unchanged.
pub fn exec(account_override: Option<&str>, args: Vec<OsString>) -> Outcome {
    let binary = claude_binary()?;
    // A profile the caller named (`CLAUDE_CONFIG_DIR=… claude auth login`, a
    // shell of a session already running in one) is theirs: the active account
    // never replaces it. Signing in would otherwise land in the wrong profile.
    let chosen = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    if let (None, Some(dir)) = (account_override, &chosen) {
        return run_claude(&binary, Some(Path::new(dir)), &args, None).map(exit_code);
    }
    let mut relais = match load() {
        Ok(relais) if !relais.registry.accounts.is_empty() => relais,
        _ => return run_claude(&binary, None, &args, None).map(exit_code),
    };
    let folder_account = std::env::current_dir()
        .ok()
        .and_then(|cwd| relais.account_of_folder(&cwd));
    let alias = match (
        account_override,
        folder_account,
        relais.registry.active.clone(),
    ) {
        (Some(alias), _, _) => alias.to_string(),
        (None, Some(alias), _) | (None, None, Some(alias)) => alias,
        (None, None, None) => return run_claude(&binary, None, &args, None).map(exit_code),
    };
    let account = relais
        .registry
        .get(&alias)
        .cloned()
        .ok_or_else(|| Error::UnknownAccount(alias.clone()))?;
    prepare(&relais, &account);
    let status = run_claude(&binary, account.config_dir.as_deref(), &args, None)?;

    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let print_mode = args.iter().any(|a| a == "-p" || a == "--print");
    if interactive && !print_mode {
        if let Some(continued) = offer_to_continue(&mut relais, &account, &binary)? {
            return Ok(exit_code(continued));
        }
    }
    Ok(exit_code(status))
}

/// When the account that just ran is limited, offers to carry the
/// conversation over to the account with the most room left.
fn offer_to_continue(
    relais: &mut Relais,
    account: &Account,
    binary: &Path,
) -> Result<Option<ExitStatus>, Failure> {
    let now = now();
    let reading = relais.usage_of(&account.alias);
    let Some(Availability::Limited { until, exact }) =
        reading.as_ref().map(|r| r.availability(now))
    else {
        return Ok(None);
    };
    let Some(best) = relais.best_account_other_than(&account.alias, now) else {
        return Ok(None);
    };
    let best_used = format::used_now(relais.usage_of(&best).as_ref(), now)
        .map(format::percent)
        .unwrap_or_else(|| "?".to_string());
    let prompt = if exact {
        t(
            "exec.limited_prompt",
            &[
                ("alias", &account.alias),
                ("in", &format::remaining(until, now)),
                ("time", &format::time(until, now)),
                ("best", &best),
                ("pct", &best_used),
            ],
        )
    } else {
        t(
            "exec.limited_prompt_unknown",
            &[
                ("alias", &account.alias),
                ("best", &best),
                ("pct", &best_used),
            ],
        )
    };
    restore_terminal();
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    if !wants_to_continue(&read_answer(ANSWER_WAIT)) {
        eprintln!();
        return Ok(None);
    }

    relais.registry.set_active(&best)?;
    relais.save()?;
    let next = relais
        .registry
        .get(&best)
        .cloned()
        .ok_or_else(|| Error::UnknownAccount(best.clone()))?;
    prepare(relais, &next);
    let session = reading.and_then(|r| r.session_id);
    let resume_args = resume_args(&relais.layout, session.as_deref());
    eprintln!("{}", t("exec.continuing", &[("alias", &best)]));
    run_claude(binary, next.config_dir.as_deref(), &resume_args, None).map(Some)
}

/// How long the question asked when Claude exits waits for an answer.
const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Only an explicit yes carries the conversation over. Anything else is a no:
/// an empty line, no answer, and bytes that are not text, such as the escape
/// sequences a terminal sends for keys while an enhanced keyboard mode Claude
/// Code turned on is still active.
fn wants_to_continue(answer: &[u8]) -> bool {
    let answer = String::from_utf8_lossy(answer).trim().to_lowercase();
    ["o", "oui", "y", "yes"].contains(&answer.as_str())
}

/// Reads one answer as raw bytes, up to the end of the line, giving up after
/// `wait`: an answer that never comes must not hold the terminal.
fn read_answer(wait: std::time::Duration) -> Vec<u8> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        let mut stdin = std::io::stdin().lock();
        while let Ok(1) = std::io::Read::read(&mut stdin, &mut byte) {
            if byte[0] == b'\n' || byte[0] == b'\r' {
                break;
            }
            answer.push(byte[0]);
        }
        let _ = sender.send(answer);
    });
    receiver.recv_timeout(wait).unwrap_or_default()
}

/// Puts the terminal back in its ordinary mode before asking anything: Claude
/// Code may have left keys reported as escape sequences or the line discipline
/// off, and then Enter never ends the answer.
fn restore_terminal() {
    // Kitty keyboard protocol, modifyOtherKeys, bracketed paste, focus events,
    // mouse reporting off; cursor shown.
    eprint!("\x1b[<u\x1b[>4;0m\x1b[?2004l\x1b[?1004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?25h");
    let _ = std::io::stderr().flush();
    if let Ok(tty) = std::fs::File::open("/dev/tty") {
        let _ = std::process::Command::new("stty")
            .arg("sane")
            .stdin(tty)
            .status();
    }
}

/// `--resume <id>` when the session belongs to this directory, else `--continue`.
fn resume_args(layout: &Layout, session_id: Option<&str>) -> Vec<OsString> {
    let projects = layout.claude_dir.join("projects");
    let here = std::env::current_dir()
        .ok()
        .and_then(|d| d.canonicalize().ok());
    if let Some(id) = session_id {
        if let Ok(Some(conversation)) = transcripts::find_conversation(&projects, id) {
            let same_dir = conversation
                .cwd
                .as_deref()
                .and_then(|cwd| Path::new(cwd).canonicalize().ok())
                .is_some_and(|cwd| Some(cwd) == here);
            if same_dir {
                return vec!["--resume".into(), id.into()];
            }
        }
    }
    vec!["--continue".into()]
}

pub fn conversations(limit: usize) -> Outcome {
    let relais = load()?;
    let now = now();
    let recent = relais.recent_conversations(limit, now)?;
    if recent.is_empty() {
        println!("{}", t("conversations.empty", &[]));
        return Ok(0);
    }
    let home = relais.layout.home.display().to_string();
    let width = recent
        .iter()
        .filter_map(|c| c.account.as_deref())
        .map(|alias| alias.chars().count())
        .max()
        .unwrap_or(1);
    for recent in recent {
        let conversation = &recent.conversation;
        let cwd = conversation
            .cwd
            .as_deref()
            .unwrap_or("")
            .replacen(&home, "~", 1);
        println!(
            "{}  {:<12}  {:<width$}  {}  {}",
            conversation.session_id.chars().take(8).collect::<String>(),
            format::age(recent.last_activity, now),
            recent.account.as_deref().unwrap_or("—"),
            conversation.title.as_deref().unwrap_or("—"),
            cwd
        );
    }
    Ok(0)
}

/// Resumes a conversation with the active account, from its own directory.
pub fn continue_conversation(session_id: Option<&str>, desktop: bool) -> Outcome {
    let binary = claude_binary()?;
    let relais = load()?;
    let projects = relais.layout.claude_dir.join("projects");
    let conversation = match session_id {
        Some(id) => transcripts::find_conversation(&projects, id)?,
        None => transcripts::list_conversations(&projects, 1)?
            .into_iter()
            .next(),
    }
    .ok_or_else(|| Failure::Message(t("continue.none", &[])))?;
    let account = relais.registry.active().cloned();
    if let Some(account) = &account {
        prepare(&relais, account);
    }
    let config_dir = account.as_ref().and_then(|a| a.config_dir.clone());
    let cwd = conversation
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir());
    let mut args: Vec<OsString> = Vec::new();
    if desktop {
        args.push("--desktop".into());
    }
    args.push("--resume".into());
    args.push(conversation.session_id.clone().into());
    run_claude(&binary, config_dir.as_deref(), &args, cwd.as_deref()).map(exit_code)
}

/// Records the usage Claude Code hands to the status line, then renders the
/// user's own status line with the same input. Never fails the status line.
pub fn statusline(command: Vec<OsString>) -> Outcome {
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);

    let layout = Layout::from_env().ok();
    if let Some(layout) = &layout {
        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        let recorded = Relais::load(layout.clone())
            .and_then(|relais| relais.record_statusline(config_dir.as_deref(), &input, now()));
        if let Err(error) = recorded {
            log_line(layout, "statusline", &error.to_string());
        }
    }

    let mut user_command = if let Some((program, rest)) = command.split_first() {
        let mut c = Command::new(program);
        c.args(rest);
        c
    } else {
        let Some(text) = layout
            .as_ref()
            .and_then(integration::statusline_original_command)
        else {
            return Ok(0);
        };
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(text);
        c
    };
    let Ok(mut child) = user_command.stdin(Stdio::piped()).spawn() else {
        return Ok(0);
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&input);
    }
    Ok(child.wait().map(exit_code).unwrap_or(0))
}

fn log_line(layout: &Layout, name: &str, message: &str) {
    let dir = layout.log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{name}.log")))
    {
        let _ = writeln!(file, "{} {message}", chrono::Utc::now().to_rfc3339());
    }
}

fn own_executable() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("relais"))
}

fn own_statusline_command() -> String {
    format!(
        "{} statusline",
        shell_quote(&own_executable().display().to_string())
    )
}

fn shell_quote(text: &str) -> String {
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

fn report(change: integration::Change, done: &str, already: &str) -> Outcome {
    let key = match change {
        integration::Change::Done => done,
        integration::Change::AlreadyDone => already,
    };
    println!("{}", t(key, &[]));
    Ok(0)
}

/// Points Claude Code's status line at `relais statusline`.
pub fn statusline_install() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::install_statusline(&layout, &own_statusline_command(), now())?;
    report(change, "statusline.installed", "statusline.already")
}

pub fn statusline_uninstall() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::uninstall_statusline(&layout, now())?;
    report(change, "statusline.uninstalled", "statusline.not_installed")
}

pub fn shell_init(shell: &str) -> Outcome {
    match shell {
        "zsh" | "bash" | "sh" => {
            print!("{}", integration::SHELL_FUNCTION);
            Ok(0)
        }
        _ => Err(Failure::Message(t(
            "error.generic",
            &[("details", &format!("unsupported shell: {shell}"))],
        ))),
    }
}

/// Adds the `claude` function to `~/.zshrc`.
pub fn shell_install() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::install_shell(&layout, &own_executable(), now())?;
    report(change, "shell.installed", "shell.already")
}

pub fn shell_uninstall() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::uninstall_shell(&layout, now())?;
    report(change, "shell.uninstalled", "shell.not_installed")
}

pub fn doctor() -> Outcome {
    let relais = load()?;
    match claude_binary() {
        Ok(binary) => {
            let version = Command::new(&binary)
                .arg("--version")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            println!(
                "✓ {}",
                t(
                    "doctor.claude",
                    &[
                        ("path", &binary.display().to_string()),
                        ("version", &version)
                    ]
                )
            );
            let active = relais.registry.active.clone().unwrap_or_else(|| "—".into());
            println!(
                "✓ {}",
                t(
                    "doctor.accounts",
                    &[
                        ("count", &relais.registry.accounts.len().to_string()),
                        ("active", &active)
                    ]
                )
            );
            for account in &relais.registry.accounts {
                doctor_account(&relais, account, &binary);
            }
        }
        Err(failure) => println!("✗ {}", failure.describe()),
    }
    if integration::statusline_installed(&relais.layout) {
        println!("✓ {}", t("doctor.statusline_on", &[]));
    } else {
        println!("✗ {}", t("doctor.statusline_off", &[]));
    }
    if integration::shell_installed(&relais.layout) {
        println!("✓ {}", t("doctor.shell_on", &[]));
    } else {
        println!("✗ {}", t("doctor.shell_off", &[]));
    }
    if integration::artifacts_installed(&relais.layout) {
        println!("✓ {}", t("doctor.artifacts_on", &[]));
    } else {
        println!("✗ {}", t("doctor.artifacts_off", &[]));
    }
    Ok(0)
}

/// Opens Claude Code in the folder Relais measures from, once per account
/// waiting (the active one when none is), so the user can answer what it asks.
/// The sync then shares the answers with every profile.
pub fn allow_measure() -> Outcome {
    let relais = load()?;
    let binary = claude_binary()?;
    let workspace = relais.measure_workspace()?;
    let mut accounts = relais.accounts_awaiting_setup();
    if accounts.is_empty() {
        accounts.extend(relais.registry.active());
    }
    println!("{}", t("measure.allow", &[]));
    for account in accounts {
        println!(
            "{}",
            t("measure.allow_account", &[("alias", &account.alias)])
        );
        claude::command_for_profile(&binary, account.config_dir.as_deref())
            .arg("--safe-mode")
            .current_dir(&workspace)
            .status()
            .map_err(|e| Error::Command(e.to_string()))?;
    }
    let _ = relais.sync_shared_config(now());
    refresh_usage(&load()?);
    Ok(0)
}

fn folder_or_cwd(folder: Option<&Path>) -> Result<PathBuf, Failure> {
    let folder = match folder {
        Some(folder) => folder.to_path_buf(),
        None => std::env::current_dir().map_err(|e| Error::Command(e.to_string()))?,
    };
    Ok(std::fs::canonicalize(&folder).unwrap_or(folder))
}

/// The folders tied to an account.
pub fn folders() -> Outcome {
    let rules = load()?.folder_rules();
    if rules.is_empty() {
        println!("{}", t("folder.none", &[]));
    }
    for (folder, alias) in rules {
        println!("{folder}  {alias}");
    }
    Ok(0)
}

pub fn folder_set(alias: &str, folder: Option<&Path>) -> Outcome {
    let folder = folder_or_cwd(folder)?;
    load()?.set_folder(&folder, alias)?;
    let shown = folder.display().to_string();
    println!(
        "{}",
        t("folder.set", &[("folder", &shown), ("alias", alias)])
    );
    Ok(0)
}

pub fn folder_remove(folder: Option<&Path>) -> Outcome {
    let folder = folder_or_cwd(folder)?;
    let key = if load()?.remove_folder(&folder)? {
        "folder.removed"
    } else {
        "folder.not_tied"
    };
    println!("{}", t(key, &[("folder", &folder.display().to_string())]));
    Ok(0)
}

/// Records what Claude Code's Artifact tool just published: its hook runs
/// this in the background. It never fails and prints nothing, so Claude never
/// hears about Relais; a problem goes to `~/.relais/logs/artifacts.log`.
pub fn artifact_record() -> Outcome {
    let mut input = Vec::new();
    let _ = std::io::stdin()
        .take(64 * 1024 * 1024)
        .read_to_end(&mut input);
    let Ok(layout) = Layout::from_env() else {
        return Ok(0);
    };
    let recorded = serde_json::from_slice::<serde_json::Value>(&input)
        .map_err(|e| e.to_string())
        .and_then(|event| {
            let registry =
                registry::Registry::load(&layout.accounts_file()).map_err(|e| e.to_string())?;
            Library::new(&layout)
                .record(&registry, &event, &Publisher::from_env(), now())
                .map_err(|e| e.to_string())
        });
    if let Err(error) = recorded {
        log_line(&layout, "artifacts", &error);
    }
    // A hook an older Relais installed misses the artifacts server's tools.
    if let Err(error) = integration::refresh_artifacts_hook(&layout, now()) {
        log_line(&layout, "artifacts", &error.to_string());
    }
    // The skill a newer Relais words differently reaches the next session.
    if let Err(error) = integration::refresh_artifacts_skill(&layout) {
        log_line(&layout, "artifacts", &error.to_string());
    }
    Ok(0)
}

/// The artifacts kept on this Mac, the latest first.
pub fn artifacts(json: bool) -> Outcome {
    let layout = Layout::from_env()?;
    let library = Library::new(&layout);
    // Best effort: a copy left scattered by an earlier version is put back first.
    let _ = library.repair();
    let entries = library.list()?;
    if json {
        let text =
            serde_json::to_string_pretty(&entries).map_err(|e| Failure::Message(e.to_string()))?;
        println!("{text}");
        return Ok(0);
    }
    if entries.is_empty() {
        println!("{}", t("artifacts.none", &[]));
        if !integration::artifacts_installed(&layout) {
            println!("{}", t("artifacts.not_recording", &[]));
        }
        return Ok(0);
    }
    let now = now();
    for entry in &entries {
        let account = entry
            .account
            .clone()
            .or_else(|| entry.email.clone())
            .unwrap_or_else(|| "?".into());
        println!(
            "{}  {}  [{account}]",
            format::age(entry.updated, now),
            entry.title
        );
        println!("    {}", entry.url);
        if !entry.missing.is_empty() {
            println!("    {}", t(copy_state(entry), &[]));
        }
        if let Some(earlier) = entry
            .continues
            .as_deref()
            .and_then(|key| entries.iter().find(|e| e.key == key))
        {
            println!("    {}", t("artifacts.follows", &[("url", &earlier.url)]));
        }
    }
    Ok(0)
}

fn copy_state(entry: &Entry) -> &'static str {
    if entry.files.is_empty() {
        "artifacts.no_copy"
    } else {
        "artifacts.behind"
    }
}

/// The artifacts, of every account, whose copy is missing or behind.
pub fn artifacts_missing() -> Outcome {
    let library = Library::new(&Layout::from_env()?);
    let mut entries = library.list()?;
    entries.retain(|e| !e.missing.is_empty() && e.owned != Some(false));
    if entries.is_empty() {
        println!("{}", t("artifacts.none_missing", &[]));
    }
    for entry in &entries {
        let account = entry.account.as_deref().unwrap_or("?");
        println!("{}  [{account}]", entry.title);
        println!("    {}", entry.url);
        println!("    {}", t(copy_state(entry), &[]));
    }
    Ok(0)
}

/// Makes `folder` the whole copy of an artifact already noted.
pub fn artifacts_keep(artifact: &str, folder: &Path) -> Outcome {
    let library = Library::new(&Layout::from_env()?);
    let Some(entry) = library.keep(artifact, folder, now())? else {
        return Err(Failure::Message(t(
            "artifacts.not_found",
            &[("query", artifact)],
        )));
    };
    println!(
        "{}",
        t(
            "artifacts.kept",
            &[
                ("title", &entry.title),
                ("files", &entry.files.len().to_string())
            ]
        )
    );
    Ok(0)
}

/// Says which artifacts of the account being left have no up-to-date copy.
fn warn_without_copy(relais: &Relais, from: &str) {
    let entries = Library::new(&relais.layout)
        .without_copy(from)
        .unwrap_or_default();
    if entries.is_empty() {
        return;
    }
    let key = if entries.len() == 1 {
        "artifacts.switch_one"
    } else {
        "artifacts.switch_many"
    };
    let count = entries.len().to_string();
    warn(t(key, &[("n", &count), ("alias", from)]));
}

/// The page of the latest copy of the artifact matching `query`.
pub fn artifacts_path(query: &str) -> Outcome {
    let layout = Layout::from_env()?;
    let library = Library::new(&layout);
    let _ = library.repair();
    let Some(entry) = library.find(query)? else {
        return Err(Failure::Message(t(
            "artifacts.not_found",
            &[("query", query)],
        )));
    };
    if entry.files.is_empty() {
        return Err(Failure::Message(t(
            "artifacts.path_no_copy",
            &[("title", &entry.title), ("url", &entry.url)],
        )));
    }
    if !entry.missing.is_empty() {
        warn(t("artifacts.behind", &[]));
    }
    println!("{}", library.path_of(&entry).display());
    Ok(0)
}

/// Has Claude Code hand every published artifact to Relais, and installs the skill.
pub fn artifacts_install() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::install_artifacts(&layout, &own_executable(), now())?;
    report(change, "artifacts.installed", "artifacts.already")
}

pub fn artifacts_uninstall() -> Outcome {
    let layout = Layout::from_env()?;
    let change = integration::uninstall_artifacts(&layout, now())?;
    report(change, "artifacts.uninstalled", "artifacts.not_installed")
}

/// What each project consumed this week, from the transcripts on this Mac.
pub fn projects() -> Outcome {
    let relais = load()?;
    relais.refresh_project_usage(now())?;
    let usage = relais.project_usage(now());
    let total: u64 = usage.iter().map(|project| project.tokens).sum();
    let width = usage.iter().map(|p| p.project.len()).max().unwrap_or(0);
    for project in usage.iter().take(10) {
        let share = project.tokens * 100 / total.max(1);
        println!("{:<width$}  {share:>3}%", project.project);
    }
    if usage.is_empty() {
        println!("{}", t("projects.none", &[]));
    }
    Ok(0)
}

fn doctor_measure(relais: &Relais, account: &Account) {
    let Some(reason) = relais.usage_failure(&account.alias) else {
        return;
    };
    let alias = account.alias.as_str();
    let line = if usage_probe::awaits_the_user(&reason) {
        t("doctor.measure_setup", &[("alias", alias)])
    } else {
        t(
            "doctor.measure_failed",
            &[("alias", alias), ("reason", &reason)],
        )
    };
    println!("✗ {line}");
}

fn doctor_account(relais: &Relais, account: &Account, binary: &Path) {
    doctor_measure(relais, account);
    let status = claude::auth_status(binary, account.config_dir.as_deref());
    // Kept either way: `relais list` then says which account is signed out.
    if let Ok(status) = &status {
        relais.note_login(&account.alias, status, now());
    }
    match status {
        Ok(status) if status.logged_in => {
            let ends = status.login_expires_at;
            let actual = status.email.unwrap_or_default();
            let expected = account.email.clone().unwrap_or_default();
            if expected.is_empty() || actual.eq_ignore_ascii_case(&expected) {
                let key = match ends {
                    Some(_) => "doctor.account_ok_until",
                    None => "doctor.account_ok",
                };
                let date = ends.map(format::date).unwrap_or_default();
                println!(
                    "✓ {}",
                    t(
                        key,
                        &[
                            ("alias", &account.alias),
                            ("email", &actual),
                            ("date", &date)
                        ]
                    )
                );
            } else {
                let key = if account.is_default_profile() {
                    "doctor.account_mismatch_default"
                } else {
                    "doctor.account_mismatch"
                };
                println!(
                    "✗ {}",
                    t(
                        key,
                        &[
                            ("alias", &account.alias),
                            ("actual", &actual),
                            ("expected", &expected)
                        ]
                    )
                );
            }
        }
        _ => println!(
            "✗ {}",
            t("doctor.account_signed_out", &[("alias", &account.alias)])
        ),
    }
    if let Ok(Some(report)) = relais.prepare_profile(account) {
        let count = report.created.len() + report.already_linked.len();
        println!(
            "✓ {}",
            t(
                "doctor.links",
                &[("alias", &account.alias), ("count", &count.to_string())]
            )
        );
        let odd: Vec<String> = report
            .conflicts
            .iter()
            .chain(&report.foreign_links)
            .cloned()
            .collect();
        if !odd.is_empty() {
            println!(
                "✗ {}",
                t(
                    "doctor.conflicts",
                    &[("alias", &account.alias), ("names", &odd.join(", "))]
                )
            );
        }
    }
}

/// Without an account: which account Claude Desktop uses, and which
/// accounts are ready for it. With one: closes the app, parks the sign-in in
/// place, puts that account's back with the workspace carried to it, and
/// opens the app again; new terminals follow. `--dry-run` only says what
/// would happen.
pub fn desktop(alias: Option<&str>, dry_run: bool, own: Option<OwnConversations>) -> Outcome {
    let mut relais = load()?;
    let Some(alias) = alias else {
        let in_place = desktop_switch::signed_in_account(&relais.layout, &relais.registry).ok();
        for account in &relais.registry.accounts {
            let here = in_place.as_deref() == Some(account.alias.as_str());
            let marker = if here { "●" } else { " " };
            let state = if here {
                t("desktop.in_place", &[])
            } else if desktop_identity::is_parked(&relais.layout, &account.alias)
                || desktop_identity::has_old_folder(&relais.layout, &account.alias)
            {
                t("desktop.ready", &[])
            } else {
                t("desktop.no_folder", &[])
            };
            println!("{marker} {:<20}  {state}", account.alias);
        }
        return Ok(0);
    };
    let account = relais
        .registry
        .get(alias)
        .cloned()
        .ok_or_else(|| Error::UnknownAccount(alias.to_string()))?;
    let email = account.email.clone().unwrap_or_else(|| alias.to_string());
    let inside_app = std::env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("claude-desktop");
    let app = DesktopApp::from_env();
    if desktop_switch::is_interrupted(&relais.layout) {
        if dry_run || inside_app {
            println!("{}", t("desktop.interrupted_pending", &[]));
            return Ok(2);
        }
        if app.is_running() {
            println!("{}", t("desktop.closing", &[]));
        }
        desktop_switch::undo_interrupted(&relais.layout, &app)?;
        println!("{}", t("desktop.interrupted", &[]));
    }
    let plan =
        desktop_switch::plan(&relais.layout, &relais.registry, alias).map_err(desktop_failure)?;
    if plan.is_noop() {
        println!("{}", t("desktop.already", &[("alias", alias)]));
        return Ok(0);
    }
    describe_plan(&plan, &email);
    warn_without_copy(&relais, &plan.from);
    let live = relais.live_desktop_sessions(now());
    if !live.is_empty() {
        println!(
            "{}",
            t(
                "desktop.plan_live",
                &[("conversations", &conversation_count(live.len()))]
            )
        );
    }
    if let Some(version) = app.untested_version() {
        println!("{}", t("desktop.untested", &[("version", &version)]));
    }
    if dry_run {
        println!("{}", t("desktop.dry_run", &[]));
        return Ok(0);
    }
    if !plan.own.is_empty() && own.is_none() {
        let conversations = conversation_count(plan.own.len());
        println!(
            "{}",
            t(
                "desktop.need_choice",
                &[("to", alias), ("conversations", &conversations)]
            )
        );
        return Ok(2);
    }
    if inside_app {
        println!("{}", t("desktop.inside_app", &[]));
        return Ok(2);
    }

    if app.is_running() {
        println!("{}", t("desktop.closing", &[]));
        app.quit(DESKTOP_QUIT_WAIT)?;
    }
    let applied = desktop_switch::apply(
        &relais.layout,
        &relais.registry,
        alias,
        own,
        app.is_running(),
        now(),
    )
    .map_err(desktop_failure)?;

    relais.registry.set_active(alias)?;
    relais.save()?;
    prepare(&relais, &account);

    let wait = if app.is_scripted() {
        std::time::Duration::from_secs(3)
    } else {
        DESKTOP_SIGN_IN_WAIT
    };
    let message =
        match desktop_switch::open_and_confirm(&relais.layout, &app, &applied, now(), wait)? {
            Started::SignedIn => t("desktop.signed_in", &[("alias", alias)]),
            Started::NotConfirmed => t("desktop.switched", &[("alias", alias)]),
            Started::SignedOut => t("desktop.sign_in", &[("alias", alias), ("email", &email)]),
        };
    println!("{message}");
    println!("{}", t("desktop.terminal_follows", &[("alias", alias)]));
    for session in live {
        let title = session.title.unwrap_or_else(|| session.id.clone());
        println!(
            "{}",
            t(
                "desktop.interrupted_session",
                &[("title", &title), ("id", &session.id)]
            )
        );
    }
    Ok(0)
}

fn conversation_count(count: usize) -> String {
    let key = if count == 1 {
        "desktop.conversations.one"
    } else {
        "desktop.conversations.other"
    };
    t(key, &[("count", &count.to_string())])
}

/// Puts what switches set aside back in the app's list. The app must be
/// closed; a session running inside it would die with it, so it is not closed
/// from here.
pub fn desktop_bring_back() -> Outcome {
    let relais = load()?;
    let running = DesktopApp::from_env().is_running();
    let brought = desktop_switch::bring_back_set_aside(&relais.layout, &relais.registry, running)
        .map_err(desktop_failure)?;
    if brought.conversations == 0 && brought.left == 0 {
        println!("{}", t("desktop.brought_back_none", &[]));
        return Ok(0);
    }
    if brought.conversations > 0 {
        let conversations = conversation_count(brought.conversations);
        println!(
            "{}",
            t("desktop.brought_back", &[("conversations", &conversations)])
        );
    }
    if brought.left > 0 {
        let conversations = conversation_count(brought.left);
        println!(
            "{}",
            t(
                "desktop.brought_back_left",
                &[("conversations", &conversations)]
            )
        );
    }
    Ok(0)
}

fn describe_plan(plan: &SwitchPlan, email: &str) {
    let to = plan.to.as_str();
    println!(
        "{}",
        t(
            "desktop.plan",
            &[
                ("from", &plan.from),
                ("to", to),
                ("conversations", &conversation_count(plan.conversations)),
            ],
        )
    );
    let sign_in = match plan.sign_in {
        SignIn::Parked => t("desktop.plan_sign_in.parked", &[("to", to)]),
        SignIn::OldFolder => t("desktop.plan_sign_in.old_folder", &[("to", to)]),
        SignIn::None => t("desktop.plan_sign_in.none", &[("to", to), ("email", email)]),
    };
    println!("{sign_in}");
    if !plan.own.is_empty() {
        println!(
            "{}",
            t(
                "desktop.plan_own",
                &[
                    ("to", to),
                    ("conversations", &conversation_count(plan.own.len()))
                ],
            )
        );
    }
    if plan.duplicates > 0 {
        println!(
            "{}",
            t(
                "desktop.plan_duplicates",
                &[
                    ("to", to),
                    ("conversations", &conversation_count(plan.duplicates))
                ],
            )
        );
    }
}

/// The desktop switch's refusals, in words.
fn desktop_failure(error: Error) -> Failure {
    match error {
        Error::UnknownSignedInAccount(_) => {
            Failure::Message(t("error.desktop_unknown_account", &[]))
        }
        Error::MissingAccountIds(alias) => {
            Failure::Message(t("error.desktop_missing_ids", &[("alias", &alias)]))
        }
        Error::IncompatibleDesktop(what) => {
            Failure::Message(t("error.desktop_incompatible", &[("what", &what)]))
        }
        Error::Conflict(path) => Failure::Message(t(
            "error.desktop_conflict",
            &[("path", &path.display().to_string())],
        )),
        other => Failure::Core(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_carries_the_conversation_over() {
        assert!(wants_to_continue(b"o\n"));
        assert!(wants_to_continue(b"Oui\n"));
        assert!(wants_to_continue(b"y\r\n"));
        assert!(wants_to_continue(b"  yes  \n"));
    }

    #[test]
    fn anything_else_is_a_no_even_bytes_a_terminal_mangled() {
        assert!(!wants_to_continue(b"\n"));
        assert!(!wants_to_continue(b""));
        assert!(!wants_to_continue(b"n\n"));
        assert!(!wants_to_continue(b"non\n"));
        assert!(!wants_to_continue(b"\xff\n"));
        assert!(!wants_to_continue("é\n".as_bytes()));
        assert!(!wants_to_continue(b"\x1b[13u"));
        assert!(!wants_to_continue(b"\x1b[110;1u\x1b[13u"));
    }
}
