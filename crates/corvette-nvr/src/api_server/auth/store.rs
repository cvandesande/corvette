//! The `users.toml` credential store: one in-process mutex plus one cross-process
//! file lock over every read-modify-write.
//!
//! Files are created mode `0600` before content exists, writes land via
//! temp + fsync + rename + directory sync.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
#[cfg(test)]
use std::sync::atomic::AtomicU32;

use std::collections::BTreeMap;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

use super::hash::{self, Scheme, Verification};

pub const AUTH_DIR_ENV: &str = "CORVETTE_AUTH_DIR";
pub const USER_STORE_FILE: &str = "users.toml";
pub const SESSION_KEY_FILE: &str = "session.key";
pub const USER_LOCK_FILE: &str = "users.lock";

/// Covers every read-modify-write of `users.toml`; a poisoned lock only interrupts a write before its rename, so the file stays intact and the lock is reusable.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Mode of the most recent temp file, recorded in `save_atomic` between creation and the content write.
#[cfg(test)]
pub(crate) static TEMP_MODE_AT_CREATION: AtomicU32 = AtomicU32::new(0);

fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Exclusive cross-process lock on `users.lock`, taken after the in-process mutex so
/// two threads of one process never queue on a flock a sibling thread already holds.
fn lock_users_file(dir: &Path) -> Result<File, StoreError> {
    let path = dir.join(USER_LOCK_FILE);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|e| StoreError::Io {
            path: display(&path),
            reason: e.to_string(),
        })?;
    loop {
        match file.lock() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(StoreError::Io {
                    path: display(&path),
                    reason: e.to_string(),
                });
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub password: String,
    pub role: String,
    pub session_generation: u64,
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("name", &self.name)
            .field("password", &"<redacted>")
            .field("role", &self.role)
            .field("session_generation", &self.session_generation)
            .finish()
    }
}

#[derive(Debug)]
pub enum StoreError {
    Io { path: String, reason: String },
    NotADirectory(String),
    BadToml { path: String, reason: String },
    UserExists(String),
    NoSuchUser(String),
    LastAdmin,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, reason } => write!(f, "store file {path}: {reason}"),
            Self::NotADirectory(path) => write!(f, "store path {path} is not a directory"),
            Self::BadToml { path, reason } => {
                write!(f, "store file {path} is not valid TOML: {reason}")
            }
            Self::UserExists(name) => write!(f, "user {name} already exists"),
            Self::NoSuchUser(name) => write!(f, "no user {name} in the store"),
            Self::LastAdmin => write!(f, "the store must keep at least one admin"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// # Errors
    /// `NotADirectory` when absent or not a directory, `Io` when the files cannot be created.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        let meta = fs::metadata(dir).map_err(|_| StoreError::NotADirectory(display(dir)))?;
        if !meta.is_dir() {
            return Err(StoreError::NotADirectory(display(dir)));
        }
        create_at_0600(&dir.join(USER_STORE_FILE))?;
        create_at_0600(&dir.join(SESSION_KEY_FILE))?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// # Errors
    /// `BadToml` or `Io` reading the store file.
    pub fn users(&self) -> Result<Vec<User>, StoreError> {
        users_in(&self.load()?).into_iter().map(user_from).collect()
    }

    /// Append `user` only while the store is empty; the emptiness check runs under the store lock.
    /// # Errors
    /// `UserExists` when any user already stands; store read/save errors otherwise.
    pub fn create_first(&self, user: &User) -> Result<(), StoreError> {
        self.write(|users| {
            if !users.is_empty() {
                return Err(StoreError::UserExists("first user".to_owned()));
            }
            append(users, user);
            Ok(())
        })
    }

    pub(crate) fn import_all(&self, batch: &[User]) -> Result<bool, StoreError> {
        let batch = batch.to_vec();
        self.write(move |users| {
            if !users.is_empty() {
                return Ok(false);
            }
            for user in &batch {
                append(users, user);
            }
            Ok(true)
        })
    }

    /// # Errors
    /// `UserExists` when the name is taken; store read/save errors otherwise.
    pub fn create(&self, user: &User) -> Result<(), StoreError> {
        let user = user.clone();
        self.write(move |users| {
            if index_of(users, &user.name).is_some() {
                return Err(StoreError::UserExists(user.name.clone()));
            }
            append(users, &user);
            Ok(())
        })
    }

    pub(crate) fn set_user_role(&self, name: &str, role: &str) -> Result<User, StoreError> {
        let name = name.to_owned();
        let role = role.to_owned();
        self.write(move |users| {
            let index =
                index_of(users, &name).ok_or_else(|| StoreError::NoSuchUser(name.clone()))?;
            let current = table_at(users, index)?
                .get("role")
                .and_then(Item::as_str)
                .unwrap_or_default()
                .to_owned();
            let admins = users
                .iter()
                .filter(|row| row.get("role").and_then(Item::as_str) == Some("admin"))
                .count();
            if current == "admin" && role != "admin" && admins < 2 {
                return Err(StoreError::LastAdmin);
            }
            let row = table_at(users, index)?;
            row.insert("role", value(role.as_str()));
            user_from(row)
        })
    }

    pub(crate) fn set_user_password(&self, name: &str, hash: &str) -> Result<User, StoreError> {
        let name = name.to_owned();
        let hash = hash.to_owned();
        self.write(move |users| {
            let index =
                index_of(users, &name).ok_or_else(|| StoreError::NoSuchUser(name.clone()))?;
            let row = table_at(users, index)?;
            row.insert("password", value(hash.as_str()));
            let next = row
                .get("session_generation")
                .and_then(Item::as_integer)
                .unwrap_or(0)
                .saturating_add(1);
            row.insert("session_generation", value(next));
            user_from(row)
        })
    }

    pub(crate) fn bump_generation(&self, name: &str) -> Result<User, StoreError> {
        let name = name.to_owned();
        self.write(move |users| {
            let index =
                index_of(users, &name).ok_or_else(|| StoreError::NoSuchUser(name.clone()))?;
            let next = table_at(users, index)?
                .get("session_generation")
                .and_then(Item::as_integer)
                .unwrap_or(0)
                .saturating_add(1);
            let row = table_at(users, index)?;
            row.insert("session_generation", value(next));
            user_from(row)
        })
    }

    pub(crate) fn delete_user(&self, name: &str) -> Result<(), StoreError> {
        let name = name.to_owned();
        self.write(move |users| {
            let index =
                index_of(users, &name).ok_or_else(|| StoreError::NoSuchUser(name.clone()))?;
            let target_role = table_at(users, index)?
                .get("role")
                .and_then(Item::as_str)
                .unwrap_or_default()
                .to_owned();
            let admins = users
                .iter()
                .filter(|row| row.get("role").and_then(Item::as_str) == Some("admin"))
                .count();
            if target_role == "admin" && admins < 2 {
                return Err(StoreError::LastAdmin);
            }
            let mut rows: Vec<Table> = users.iter().cloned().collect();
            rows.retain(|row| row.get("name").and_then(Item::as_str) != Some(name.as_str()));
            users.clear();
            for row in rows {
                users.push(row);
            }
            Ok(())
        })
    }

    /// The `auth.roles` table, role name to camera list; absent reads empty.
    /// # Errors
    /// `BadToml` when `auth.roles` or an entry of it has the wrong shape.
    pub fn roles(&self) -> Result<BTreeMap<String, Vec<String>>, StoreError> {
        let doc = self.load()?;
        match doc.get("auth").and_then(|auth| auth.get("roles")) {
            None | Some(Item::None) => Ok(BTreeMap::new()),
            Some(Item::Table(table)) => table
                .iter()
                .map(|(name, entry)| {
                    let listed = entry
                        .as_array()
                        .ok_or_else(|| self.bad_toml("auth.roles entry is not a camera list"))?;
                    let cameras = listed
                        .iter()
                        .map(|camera| {
                            camera.as_str().map(str::to_owned).ok_or_else(|| {
                                self.bad_toml("auth.roles camera entry is not a string")
                            })
                        })
                        .collect::<Result<Vec<String>, StoreError>>()?;
                    Ok((name.to_owned(), cameras))
                })
                .collect(),
            Some(_) => Err(self.bad_toml("auth.roles is not a table")),
        }
    }

    /// Record `role`'s camera list; an empty list means every camera.
    /// # Errors
    /// Store read/save errors.
    pub fn set_role(&self, role: &str, cameras: &[String]) -> Result<(), StoreError> {
        let role = role.to_owned();
        let _guard = lock_store();
        let _cross = lock_users_file(&self.dir)?;
        let mut doc = self.load()?;
        let Item::Table(auth) = doc.entry("auth").or_insert_with(toml_edit::table) else {
            return Err(self.bad_toml("auth is not a table"));
        };
        let Item::Table(roles) = auth.entry("roles").or_insert_with(toml_edit::table) else {
            return Err(self.bad_toml("auth.roles is not a table"));
        };
        let mut list = Array::new();
        for camera in cameras {
            list.push(camera.clone());
        }
        roles.insert(&role, Item::Value(list.into()));
        auth.set_implicit(true);
        save_atomic(&self.path(), &doc.to_string())?;
        Ok(())
    }

    /// # Errors
    /// Store read/save errors; a verified Frigate PBKDF2 hash is replaced by a fresh Argon2id one, and a failed rewrite leaves the older hash and the login intact.
    pub async fn verify_and_upgrade(
        &self,
        name: &str,
        password: &str,
    ) -> Result<Verification, StoreError> {
        let Some(stored) = self.find(name)?.map(|u| u.password) else {
            return Ok(Verification::Mismatch);
        };
        let outcome = hash::verify(&stored, password).await;
        if outcome == Verification::Matched(Scheme::FrigatePbkdf2)
            && let Ok(fresh) = hash::rehash(password).await
            && let Err(error) = self.replace_password_if(name, &stored, &fresh)
        {
            corvette_log::warn(
                corvette_log::Component::Api,
                format_args!("password upgrade for {name} did not land: {error}"),
            );
        }
        Ok(outcome)
    }

    fn find(&self, name: &str) -> Result<Option<User>, StoreError> {
        Ok(self.users()?.into_iter().find(|u| u.name == name))
    }

    /// Swap in `new_hash` only while `name` still carries `old_hash`, reporting whether it landed.
    fn replace_password_if(
        &self,
        name: &str,
        old_hash: &str,
        new_hash: &str,
    ) -> Result<bool, StoreError> {
        let name = name.to_owned();
        let old_hash = old_hash.to_owned();
        let new_hash = new_hash.to_owned();
        self.write(move |users| match index_of(users, &name) {
            Some(i) => {
                let row = table_at(users, i)?;
                let landed = row.get("password").and_then(Item::as_str) == Some(old_hash.as_str());
                if landed {
                    row.insert("password", value(new_hash.as_str()));
                }
                Ok(landed)
            }
            None => Err(StoreError::NoSuchUser(name.clone())),
        })
    }

    fn write<R>(
        &self,
        edit: impl FnOnce(&mut ArrayOfTables) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        let _guard = lock_store();
        let _cross = lock_users_file(&self.dir)?;
        let mut doc = self.load()?;
        let outcome = {
            let Item::Table(auth) = doc.entry("auth").or_insert_with(toml_edit::table) else {
                return Err(self.bad_toml("auth is not a table"));
            };
            let Item::ArrayOfTables(rows) = auth
                .entry("user")
                .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()))
            else {
                return Err(self.bad_toml("auth.user is not an array of tables"));
            };
            edit(rows)?
        };
        if let Some(Item::Table(auth)) = doc.get_mut("auth") {
            auth.set_implicit(true);
        }
        save_atomic(&self.path(), &doc.to_string())?;
        Ok(outcome)
    }

    fn bad_toml(&self, reason: &str) -> StoreError {
        StoreError::BadToml {
            path: display(&self.path()),
            reason: reason.to_owned(),
        }
    }

    fn load(&self) -> Result<DocumentMut, StoreError> {
        let path = self.path();
        let text = if path.exists() {
            fs::read_to_string(&path).map_err(|e| StoreError::Io {
                path: display(&path),
                reason: e.to_string(),
            })?
        } else {
            String::new()
        };
        text.parse::<DocumentMut>()
            .map_err(|e| StoreError::BadToml {
                path: display(&path),
                reason: e.to_string(),
            })
    }

    fn path(&self) -> PathBuf {
        self.dir.join(USER_STORE_FILE)
    }
}

fn users_in(doc: &DocumentMut) -> Vec<&Table> {
    doc.get("auth")
        .and_then(|auth| auth.get("user"))
        .and_then(Item::as_array_of_tables)
        .map(ArrayOfTables::iter)
        .map(Iterator::collect)
        .unwrap_or_default()
}

fn user_from(row: &Table) -> Result<User, StoreError> {
    let field = |key: &str| -> Result<String, StoreError> {
        row.get(key)
            .and_then(Item::as_str)
            .map(str::to_owned)
            .ok_or_else(|| StoreError::BadToml {
                path: String::new(),
                reason: format!("user entry lacks {key}"),
            })
    };
    let session_generation = row
        .get("session_generation")
        .and_then(Item::as_integer)
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or(0);
    Ok(User {
        name: field("name")?,
        password: field("password")?,
        role: field("role")?,
        session_generation,
    })
}

fn index_of(users: &ArrayOfTables, name: &str) -> Option<usize> {
    users
        .iter()
        .position(|row| row.get("name").and_then(Item::as_str) == Some(name))
}

fn table_at(users: &mut ArrayOfTables, index: usize) -> Result<&mut Table, StoreError> {
    users.get_mut(index).ok_or_else(|| StoreError::BadToml {
        path: String::new(),
        reason: "no such user row".to_owned(),
    })
}

fn append(users: &mut ArrayOfTables, user: &User) {
    let mut row = Table::new();
    row.insert("name", value(user.name.as_str()));
    row.insert("password", value(user.password.as_str()));
    row.insert("role", value(user.role.as_str()));
    let generation = i64::try_from(user.session_generation).unwrap_or(i64::MAX);
    row.insert("session_generation", value(generation));
    users.push(row);
}

fn create_at_0600(path: &Path) -> Result<(), StoreError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {
            let parent = path.parent().ok_or_else(|| StoreError::Io {
                path: display(path),
                reason: "path carries no directory".to_owned(),
            })?;
            sync_dir(parent)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(StoreError::Io {
            path: display(path),
            reason: e.to_string(),
        }),
    }
}

/// Unique temp created mode `0600`, one fsync, rename over the target, then a directory fsync so the entry lands too.
pub(crate) fn save_atomic(path: &Path, text: &str) -> Result<(), StoreError> {
    static TEMP_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let dir = path.parent().ok_or_else(|| StoreError::Io {
        path: display(path),
        reason: "path carries no directory".to_owned(),
    })?;
    let stem = path
        .file_name()
        .map_or("store", |n| n.to_str().unwrap_or("store"));
    let temp = dir.join(format!(
        ".{stem}.tmp-{}-{}",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let landed = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        #[cfg(test)]
        {
            let mode = fs::metadata(&temp).map_or(0, |m| m.permissions().mode());
            TEMP_MODE_AT_CREATION.store(mode, Ordering::Relaxed);
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        open_sync_close(dir)
    })();
    landed.map_err(|e| StoreError::Io {
        path: display(path),
        reason: e.to_string(),
    })
}

fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    open_sync_close(dir).map_err(|e| StoreError::Io {
        path: display(dir),
        reason: e.to_string(),
    })
}

fn open_sync_close(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    const FRIGATE_ADMIN: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";
    const PASSWORD: &str = "correct horse battery staple";

    fn scratch(name: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-auth-store-{}-{name}",
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("scratch cleanup");
        }
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn sample(name: &str) -> User {
        User {
            name: name.to_owned(),
            password: FRIGATE_ADMIN.to_owned(),
            role: "admin".to_owned(),
            session_generation: 0,
        }
    }

    #[test]
    fn store_and_key_created_at_mode_0600() {
        let dir = scratch("mode");
        let store = Store::open(&dir).expect("open");
        for file in [USER_STORE_FILE, SESSION_KEY_FILE] {
            let mode = fs::metadata(dir.join(file))
                .expect("file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
        store.create(&sample("admin")).expect("create");
        let mode = fs::metadata(dir.join(USER_STORE_FILE))
            .expect("file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "saved store");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn temp_mode_is_0600_at_creation_before_content() {
        let dir = scratch("tempmode");
        let store = Store::open(&dir).expect("open");
        store.create(&sample("admin")).expect("create");
        let mode = TEMP_MODE_AT_CREATION.load(Ordering::Relaxed) & 0o777;
        assert_eq!(
            mode, 0o600,
            "temp must carry 0600 from creation, not from a later chmod"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn roles_round_trip_through_the_store_file() {
        let dir = scratch("roles");
        let store = Store::open(&dir).expect("open");
        assert!(store.roles().expect("absent table").is_empty());
        store.create(&sample("admin")).expect("create user");
        store
            .set_role(
                "worker",
                &["front".to_owned(), "back".to_owned(), "gone".to_owned()],
            )
            .expect("set role");
        store.set_role("wide", &[]).expect("set empty role");
        store
            .set_role("worker", &["front".to_owned()])
            .expect("role is replaced not appended");
        let reopened = Store::open(&dir).expect("reopen");
        let roles = reopened.roles().expect("roles after reopen");
        assert_eq!(
            roles.get("worker").map(Vec::as_slice),
            Some(&["front".to_owned()][..])
        );
        assert_eq!(roles.get("wide"), Some(&Vec::new()));
        assert_eq!(roles.get("ghost"), None);
        assert_eq!(
            reopened.users().expect("users").len(),
            1,
            "roles write keeps users"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn roles_wrong_shapes_answer_bad_toml() {
        let dir = scratch("roles-shapes");
        let store = Store::open(&dir).expect("open");
        let cases = [
            "[auth]\nroles = \"front\"\n",
            "[auth]\n[auth.roles]\nworker = \"front\"\n",
            "[auth]\n[auth.roles]\nworker = [3]\n",
            "[auth]\n[auth.roles]\nworker = [\"front\"]\nworker_extra = 4\n",
        ];
        for text in cases {
            fs::write(store.path(), text).expect("plant shape");
            let outcome = store.roles();
            let Err(StoreError::BadToml { .. }) = outcome else {
                panic!("{text:?} must refuse, got {outcome:?}");
            };
        }
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn roles_write_stays_at_mode_0600_and_survives_a_user_write() {
        let dir = scratch("roles-mode");
        let store = Store::open(&dir).expect("open");
        store
            .set_role("worker", &["front".to_owned()])
            .expect("set role before any user");
        store.create(&sample("admin")).expect("create");
        let mode = fs::metadata(store.path())
            .expect("store file")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "roles row must not widen the store mode"
        );
        let roles = store.roles().expect("roles");
        assert_eq!(
            roles.get("worker").map(Vec::as_slice),
            Some(&["front".to_owned()][..])
        );
        store.create(&sample("second")).expect("create second");
        let roles = store.roles().expect("roles after user write");
        assert_eq!(
            roles.get("worker").map(Vec::as_slice),
            Some(&["front".to_owned()][..])
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn debug_output_never_prints_hash_or_password() {
        let hash = hash::mint(PASSWORD).await.expect("real argon2id hash");
        let user = User {
            name: "admin".to_owned(),
            password: hash.clone(),
            role: "admin".to_owned(),
            session_generation: 3,
        };
        let printed = format!("{user:?}");
        assert!(
            printed.contains("admin") && printed.contains("<redacted>"),
            "{printed}"
        );
        assert!(
            !printed.contains(&hash) && !printed.contains(PASSWORD),
            "{printed}"
        );

        let dir = scratch("debug");
        let store = Store::open(&dir).expect("open");
        store.create(&user).expect("create");
        let printed = format!("{store:?}");
        assert!(
            !printed.contains(&hash) && !printed.contains(PASSWORD),
            "{printed}"
        );

        let store_errors = [
            StoreError::Io {
                path: "users.toml".to_owned(),
                reason: "permission denied".to_owned(),
            },
            StoreError::NotADirectory("nope".to_owned()),
            StoreError::BadToml {
                path: "users.toml".to_owned(),
                reason: "unterminated string".to_owned(),
            },
            StoreError::UserExists("admin".to_owned()),
            StoreError::NoSuchUser("admin".to_owned()),
        ];
        let hash_errors = [
            hash::HashError::PasswordTooShort,
            hash::HashError::RandomSource,
            hash::HashError::HashFunction,
        ];
        let printed_all: Vec<String> = store_errors
            .iter()
            .map(|e| format!("{e:?}"))
            .chain(hash_errors.iter().map(|e| format!("{e:?}")))
            .collect();
        for printed in printed_all {
            assert!(
                !printed.contains(&hash) && !printed.contains(PASSWORD),
                "{printed}"
            );
        }
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn users_round_trip_save_load() {
        let dir = scratch("roundtrip");
        let store = Store::open(&dir).expect("open");
        let mut second = sample("viewer1");
        second.role = "viewer".to_owned();
        second.password = "argon2id-placeholder".to_owned();
        store.create(&sample("admin")).expect("create admin");
        store.create(&second).expect("create viewer");
        let reopened = Store::open(&dir).expect("reopen");
        let users = reopened.users().expect("reload");
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].name, "admin");
        assert_eq!(users[0].password, FRIGATE_ADMIN);
        assert_eq!(users[1].role, "viewer");
        assert_eq!(users[1].password, "argon2id-placeholder");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn session_generation_round_trips() {
        let dir = scratch("generation");
        let store = Store::open(&dir).expect("open");
        let mut user = sample("admin");
        user.session_generation = 41;
        store.create(&user).expect("create");
        let reopened = Store::open(&dir).expect("reopen");
        assert_eq!(
            reopened
                .users()
                .expect("users")
                .first()
                .expect("user")
                .session_generation,
            41
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn concurrent_first_run_creates_one_account() {
        let dir = scratch("firstrun");
        let store = Arc::new(Store::open(&dir).expect("open"));
        let barrier = Arc::new(std::sync::Barrier::new(6));
        let outcomes: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..6 {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    store.create_first(&sample("admin"))
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("thread"))
                .collect()
        });
        assert_eq!(
            outcomes.iter().filter(|r| r.is_ok()).count(),
            1,
            "exactly one creator wins"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|r| matches!(r, Err(StoreError::UserExists(_))))
                .count(),
            5
        );
        assert_eq!(store.users().expect("users").len(), 1);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn upgrade_does_not_lose_concurrent_create() {
        let dir = scratch("upgrade");
        let store = Arc::new(Store::open(&dir).expect("open"));
        store.create(&sample("admin")).expect("create");
        let runtime = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
        for round in 0..12 {
            let upgrading = {
                let store = Arc::clone(&store);
                let runtime = Arc::clone(&runtime);
                std::thread::spawn(move || {
                    runtime.block_on(store.verify_and_upgrade("admin", PASSWORD))
                })
            };
            store
                .create(&User {
                    name: format!("extra{round}"),
                    password: "placeholder".to_owned(),
                    role: "viewer".to_owned(),
                    session_generation: 0,
                })
                .expect("create extra");
            upgrading.join().expect("upgrade thread").expect("verify");
        }
        let users = store.users().expect("users");
        assert_eq!(users.len(), 13, "every concurrent create survived");
        assert!(
            users
                .iter()
                .find(|u| u.name == "admin")
                .expect("admin")
                .password
                .starts_with("$argon2id$")
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn frigate_hash_upgrades_to_argon2id() {
        let dir = scratch("upgrade-path");
        let store = Store::open(&dir).expect("open");
        store.create(&sample("admin")).expect("create");
        let outcome = store
            .verify_and_upgrade("admin", PASSWORD)
            .await
            .expect("verify");
        assert_eq!(outcome, Verification::Matched(Scheme::FrigatePbkdf2));
        let stored = stored_password(&store);
        assert!(stored.starts_with("$argon2id$"), "{stored}");
        let again = store
            .verify_and_upgrade("admin", PASSWORD)
            .await
            .expect("reverify");
        assert_eq!(again, Verification::Matched(Scheme::Argon2id));
        assert_eq!(
            store
                .verify_and_upgrade("admin", "wrong password")
                .await
                .expect("wrong"),
            Verification::Mismatch
        );
        assert!(stored_password(&store).starts_with("$argon2id$"));
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn a_failed_password_upgrade_warns_and_keeps_answering_login() {
        let dir = scratch("upgrade-warn");
        let store = Store::open(&dir).expect("open");
        store.create(&sample("admin")).expect("create");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).expect("read-only dir");
        let (outcome, captured) =
            crate::startup::captured_while(store.verify_and_upgrade("admin", PASSWORD)).await;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("writable again");
        assert_eq!(
            outcome.expect("verify"),
            Verification::Matched(Scheme::FrigatePbkdf2),
            "the login answer does not depend on the upgrade write"
        );
        assert!(
            captured.iter().any(
                |(level, component, sentence)| *level == corvette_log::Level::Warn
                    && *component == corvette_log::Component::Api
                    && sentence.starts_with("password upgrade for admin did not land:")
            ),
            "the failed upgrade is warned about: {captured:?}"
        );
        assert!(
            stored_password(&store).starts_with("pbkdf2_sha256$"),
            "the older hash stays in place after the refused rewrite"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    fn stored_password(store: &Store) -> String {
        store
            .users()
            .expect("users")
            .first()
            .expect("admin")
            .password
            .clone()
    }

    fn store_dir_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(dir).expect("store dir") {
            let path = entry.expect("dir entry").path();
            let name = path
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned();
            let bytes = fs::read(&path).expect("read file");
            if name == USER_LOCK_FILE {
                assert!(bytes.is_empty(), "{USER_LOCK_FILE} stays contentless");
                continue;
            }
            files.insert(name, bytes);
        }
        files
    }

    #[tokio::test]
    async fn password_reset_of_unknown_name_leaves_the_store_byte_identical() {
        let dir = scratch("reset-unknown");
        let store = Store::open(&dir).expect("open");
        store.create(&sample("admin")).expect("create");
        let fresh = hash::mint(PASSWORD).await.expect("mint");
        let before = store_dir_files(&dir);
        let outcome = store.set_user_password("ghost", &fresh);
        assert!(
            matches!(outcome, Err(StoreError::NoSuchUser(_))),
            "{outcome:?}"
        );
        assert_eq!(store_dir_files(&dir), before);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn password_reset_replaces_hash_bumps_generation_keeps_other_rows() {
        let dir = scratch("reset-row");
        let store = Store::open(&dir).expect("open");
        store.create(&sample("admin")).expect("create admin");
        let mut viewer = sample("viewer1");
        viewer.role = "viewer".to_owned();
        viewer.password = "argon2id-placeholder".to_owned();
        store.create(&viewer).expect("create viewer");
        let fresh = hash::mint(PASSWORD).await.expect("mint");
        let updated = store.set_user_password("admin", &fresh).expect("reset");
        assert_eq!(updated.password, fresh);
        assert_eq!(updated.session_generation, 1);
        let users = store.users().expect("users");
        let kept = users
            .iter()
            .find(|u| u.name == "viewer1")
            .expect("viewer row");
        assert_eq!(kept.password, "argon2id-placeholder");
        assert_eq!(kept.session_generation, 0);
        let mode = fs::metadata(store.path())
            .expect("store file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the reset keeps the store mode");
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
