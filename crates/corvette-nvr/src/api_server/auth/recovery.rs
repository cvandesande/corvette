use std::path::Path;

use super::hash;
use super::store::{self, SESSION_KEY_FILE, Store, StoreError, USER_STORE_FILE};

#[derive(Debug)]
pub enum RecoveryError {
    Store(StoreError),
    Hash(hash::HashError),
    NotInitialised(String),
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(err) => write!(f, "{err}"),
            Self::Hash(err) => write!(f, "{err}"),
            Self::NotInitialised(path) => {
                write!(f, "{path} is missing; this command creates no store")
            }
        }
    }
}

impl std::error::Error for RecoveryError {}

/// Replace `user`'s stored hash in the store at `dir` with a fresh hash of `password`.
///
/// # Errors
pub async fn reset_password(dir: &Path, user: &str, password: &str) -> Result<(), RecoveryError> {
    require_initialised(dir)?;
    let fresh = hash::mint(password).await.map_err(RecoveryError::Hash)?;
    open(dir)?
        .set_user_password(user, &fresh)
        .map_err(RecoveryError::Store)?;
    Ok(())
}

/// The users of the store at `dir`; their hashes stay inside the file.
///
/// # Errors
pub fn list_users(dir: &Path) -> Result<Vec<store::User>, RecoveryError> {
    require_initialised(dir)?;
    open(dir)?.users().map_err(RecoveryError::Store)
}

fn open(dir: &Path) -> Result<Store, RecoveryError> {
    Store::open(dir).map_err(RecoveryError::Store)
}

fn require_initialised(dir: &Path) -> Result<(), RecoveryError> {
    for path in [
        dir.to_path_buf(),
        dir.join(USER_STORE_FILE),
        dir.join(SESSION_KEY_FILE),
    ] {
        if !path.exists() {
            return Err(RecoveryError::NotInitialised(path.display().to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PASSWORD: &str = "correct horse battery staple";
    const VECTOR: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";

    fn scratch(name: &str) -> std::path::PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-recovery-unit-{}-{name}",
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn seeded(dir: &Path) {
        Store::open(dir)
            .expect("open")
            .create(&store::User {
                name: "admin".to_owned(),
                password: VECTOR.to_owned(),
                role: "admin".to_owned(),
                session_generation: 0,
            })
            .expect("seed admin");
    }

    #[tokio::test]
    async fn uninitialised_folder_refuses_and_creates_nothing() {
        let dir = scratch("guard");
        let outcome = reset_password(&dir, "admin", PASSWORD).await;
        let Err(RecoveryError::NotInitialised(path)) = outcome else {
            panic!("an empty folder is not a store: {outcome:?}");
        };
        assert!(path.ends_with(USER_STORE_FILE), "{path}");
        assert!(
            !dir.join(SESSION_KEY_FILE).exists(),
            "the guard creates nothing"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn store_missing_session_key_refuses_naming_it() {
        let dir = scratch("no-key");
        seeded(&dir);
        fs::remove_file(dir.join(SESSION_KEY_FILE)).expect("remove key");
        let outcome = list_users(&dir);
        let Err(RecoveryError::NotInitialised(path)) = outcome else {
            panic!("a missing key file must refuse: {outcome:?}");
        };
        assert!(path.ends_with(SESSION_KEY_FILE), "{path}");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn unknown_user_reaches_the_store_as_no_such_user() {
        let dir = scratch("ghost");
        seeded(&dir);
        let outcome = reset_password(&dir, "ghost", PASSWORD).await;
        assert!(
            matches!(
                outcome,
                Err(RecoveryError::Store(StoreError::NoSuchUser(_)))
            ),
            "{outcome:?}"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn list_prints_rows_and_reset_bumps_the_stored_generation() {
        let dir = scratch("seeded");
        seeded(&dir);
        let rows: Vec<(String, String)> = list_users(&dir)
            .expect("list")
            .into_iter()
            .map(|user| (user.name, user.role))
            .collect();
        assert_eq!(rows, vec![("admin".to_owned(), "admin".to_owned())]);
        reset_password(&dir, "admin", "a replacement password")
            .await
            .expect("reset lands");
        let users = Store::open(&dir).expect("reopen").users().expect("users");
        let admin = users.first().expect("admin row");
        assert_eq!(admin.session_generation, 1);
        assert!(
            admin.password.starts_with("$argon2id$"),
            "{}",
            admin.password
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
