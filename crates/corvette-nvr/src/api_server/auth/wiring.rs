//! Login startup and operator commands shared by every binary that owns the API socket.

use std::path::Path;
use std::process::ExitCode;

use super::hash;
use super::identity::{IDENTITY_ENV, IdentityMode, IdentityState, PREVIOUS_SESSION_KEY_ENV};
use super::import::{counts_line, import_frigate_users};
use super::rate_limit::{PROXY_DEPTH_ENV, proxy_depth_from_setting};
use super::recovery::{self, RecoveryError};
use super::session::SigningKey;
use super::store::{AUTH_DIR_ENV, StoreError};

#[derive(Debug)]
pub struct IdentitySetup {
    pub identity: IdentityState,
    pub proxy_depth: usize,
}

impl IdentitySetup {
    /// # Errors
    /// Startup-refusal text without a binary prefix, naming the offending key.
    pub fn from_env() -> Result<Self, String> {
        let mode = match std::env::var(IDENTITY_ENV) {
            Err(_env_not_set) => IdentityMode::Headers,
            Ok(value) => IdentityMode::parse(&value)?,
        };
        let proxy_depth = proxy_depth_from_setting(std::env::var(PROXY_DEPTH_ENV).ok().as_deref())?;
        let auth_dir = std::env::var(AUTH_DIR_ENV).ok();
        let identity = IdentityState::open(mode, auth_dir.as_deref().map(Path::new))?;
        let identity = match std::env::var(PREVIOUS_SESSION_KEY_ENV) {
            Err(_env_not_set) => identity,
            Ok(text) => match SigningKey::from_hex(&text) {
                Some(key) => identity.with_previous_key(key),
                None => {
                    return Err(format!(
                        "{PREVIOUS_SESSION_KEY_ENV} must be a signing key as hex; remove it to sign with the stored key alone"
                    ));
                }
            },
        };
        Ok(Self {
            identity,
            proxy_depth,
        })
    }

    pub fn seed_store(&self, frigate_db: &Path) {
        let Some(store) = self.identity.store() else {
            return;
        };
        if frigate_db.exists() && store.users().is_ok_and(|users| users.is_empty()) {
            eprintln!("{}", counts_line(&import_frigate_users(frigate_db, store)));
        }
    }
}

/// Runs `reset-password` or `list-users` when argv names one; `None` names neither.
pub async fn operator_subcommand(bin: &str, args: &[String]) -> Option<ExitCode> {
    match args.get(1).map(String::as_str) {
        Some("reset-password") => Some(reset_password(bin, args).await),
        Some("list-users") => Some(list_users(bin, args)),
        _ => None,
    }
}

async fn reset_password(bin: &str, args: &[String]) -> ExitCode {
    let Some(user) = args.get(2).filter(|_| args.len() == 3) else {
        eprintln!("{bin}: reset-password needs one user name");
        return ExitCode::from(2);
    };
    let user = user.as_str();
    let Some(dir) = auth_dir_or_refuse(bin) else {
        return ExitCode::from(2);
    };
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) => {
            eprintln!("{bin}: the password read from standard input is empty");
            return ExitCode::from(4);
        }
        Ok(_) => {}
        Err(err) => {
            eprintln!("{bin}: read standard input: {err}");
            return ExitCode::from(1);
        }
    }
    let body = line.strip_suffix('\n').unwrap_or(&line);
    let password = body.strip_suffix('\r').unwrap_or(body);
    if password.is_empty() {
        eprintln!("{bin}: the password read from standard input is empty");
        return ExitCode::from(4);
    }
    if password.chars().count() < hash::MIN_PASSWORD_LEN {
        eprintln!(
            "{bin}: password shorter than {} characters",
            hash::MIN_PASSWORD_LEN
        );
        return ExitCode::from(4);
    }
    match recovery::reset_password(Path::new(&dir), user, password).await {
        Ok(()) => {
            println!("password updated for {user}");
            ExitCode::SUCCESS
        }
        Err(err) => report_recovery_error(bin, err),
    }
}

fn list_users(bin: &str, args: &[String]) -> ExitCode {
    if args.len() != 2 {
        eprintln!("{bin}: list-users takes no arguments");
        return ExitCode::from(2);
    }
    let Some(dir) = auth_dir_or_refuse(bin) else {
        return ExitCode::from(2);
    };
    match recovery::list_users(Path::new(&dir)) {
        Ok(users) => {
            for user in &users {
                println!("{} {}", user.name, user.role);
            }
            ExitCode::SUCCESS
        }
        Err(err) => report_recovery_error(bin, err),
    }
}

fn auth_dir_or_refuse(bin: &str) -> Option<String> {
    match std::env::var(AUTH_DIR_ENV) {
        Ok(dir) => Some(dir),
        Err(_env_not_set) => {
            eprintln!("{bin}: {AUTH_DIR_ENV} is not set; it names the store folder");
            None
        }
    }
}

fn report_recovery_error(bin: &str, err: RecoveryError) -> ExitCode {
    match err {
        RecoveryError::NotInitialised(path) => {
            eprintln!("{bin}: {path} is missing; this command creates no store");
            ExitCode::from(2)
        }
        RecoveryError::Store(StoreError::NoSuchUser(name)) => {
            eprintln!("{bin}: no user {name} in the store");
            ExitCode::from(3)
        }
        other => {
            eprintln!("{bin}: {other}");
            ExitCode::from(1)
        }
    }
}
