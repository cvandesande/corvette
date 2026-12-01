//! The first-start copy of Frigate's user table into an empty store.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Row, types::ValueRef};

use super::store::{Store, User};
use crate::api_server::database::open_read_only;

/// Frigate's `user` columns; `SQLite` does not enforce the column widths, so the import does.
const USER_QUERY: &str = "SELECT username, role, password_hash FROM user";
const MAX_USERNAME_CHARS: usize = 30;
const MAX_ROLE_CHARS: usize = 20;

const PBKDF2_PREFIX: &str = "pbkdf2_sha256$";
const PBKDF2_MIN_ITERATIONS: u32 = 10_000;
const PBKDF2_MAX_ITERATIONS: u32 = 5_000_000;
const PBKDF2_SALT_CHARS: usize = 32;
// 32 raw bytes encode as 43 base64 characters plus one `=` pad.
const PBKDF2_DIGEST_CHARS: usize = 44;

/// How `import_frigate_users` ended; a failure state carries a one-line reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportState {
    NothingToImport,
    Imported,
    StoreNotEmpty,
    DatabaseUnreadable(String),
    StoreWriteFailed(String),
}

/// The import's state plus its two counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    pub state: ImportState,
    pub imported: usize,
    pub skipped: usize,
}

/// Copies Frigate's `user` table into `store`, only while the store has no users.
///
/// The emptiness check and the batch's single atomic save run under the store's write lock, so a
/// concurrent first-run account makes this write nothing. Frigate's database is opened read-only
/// and never modified; any failure there leaves the store empty, first-run page still available.
#[must_use]
pub fn import_frigate_users(frigate_db_path: &Path, store: &Store) -> ImportOutcome {
    let rows = match read_rows(frigate_db_path) {
        Ok(rows) => rows,
        Err(reason) => {
            return ImportOutcome {
                state: ImportState::DatabaseUnreadable(reason),
                imported: 0,
                skipped: 0,
            };
        }
    };
    let (batch, skipped) = build_batch(&rows);
    if batch.is_empty() {
        return ImportOutcome {
            state: ImportState::NothingToImport,
            imported: 0,
            skipped,
        };
    }
    match store.import_all(&batch) {
        Ok(true) => ImportOutcome {
            state: ImportState::Imported,
            imported: batch.len(),
            skipped,
        },
        Ok(false) => ImportOutcome {
            state: ImportState::StoreNotEmpty,
            imported: 0,
            skipped: 0,
        },
        Err(err) => ImportOutcome {
            state: ImportState::StoreWriteFailed(one_line(&err.to_string())),
            imported: 0,
            skipped: 0,
        },
    }
}

/// The startup line naming this import's result: counts, or the failure's reason.
#[must_use]
pub fn counts_line(outcome: &ImportOutcome) -> String {
    match &outcome.state {
        ImportState::Imported => format!(
            "corvette-api-server: frigate user import: {} imported, {} skipped",
            outcome.imported, outcome.skipped
        ),
        ImportState::NothingToImport => format!(
            "corvette-api-server: frigate user import: nothing to import, {} skipped",
            outcome.skipped
        ),
        ImportState::StoreNotEmpty => {
            "corvette-api-server: frigate user import: store already has users".to_owned()
        }
        ImportState::DatabaseUnreadable(reason) => format!(
            "corvette-api-server: frigate user import: frigate database unreadable: {reason}"
        ),
        ImportState::StoreWriteFailed(reason) => {
            format!("corvette-api-server: frigate user import: store write failed: {reason}")
        }
    }
}

struct FrigateRow {
    username: Option<String>,
    role: Option<String>,
    password_hash: Option<String>,
}

fn read_rows(path: &Path) -> Result<Vec<FrigateRow>, String> {
    let connection = open_read_only(path).map_err(|err| one_line(&err.to_string()))?;
    let mut statement = connection
        .prepare(USER_QUERY)
        .map_err(|err| one_line(&err.to_string()))?;
    statement
        .query_map([], |row| {
            Ok(FrigateRow {
                username: text_field(row, 0),
                role: text_field(row, 1),
                password_hash: text_field(row, 2),
            })
        })
        .map_err(|err| one_line(&err.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| one_line(&err.to_string()))
}

fn text_field(row: &Row, column: usize) -> Option<String> {
    match row.get_ref(column).ok()? {
        ValueRef::Text(text) => String::from_utf8(text.to_vec()).ok(),
        _ => None,
    }
}

fn build_batch(rows: &[FrigateRow]) -> (Vec<User>, usize) {
    let mut names: HashSet<String> = HashSet::new();
    let mut batch = Vec::new();
    let mut skipped = 0;
    for row in rows {
        match user_from(row, &mut names) {
            Some(user) => batch.push(user),
            None => skipped += 1,
        }
    }
    (batch, skipped)
}

fn user_from(row: &FrigateRow, names: &mut HashSet<String>) -> Option<User> {
    let name = row
        .username
        .as_deref()
        .filter(|name| !name.is_empty() && name.chars().count() <= MAX_USERNAME_CHARS)?;
    let role = row
        .role
        .as_deref()
        .filter(|role| !role.is_empty() && role.chars().count() <= MAX_ROLE_CHARS)?;
    let password = row
        .password_hash
        .as_deref()
        .filter(|hash| frigate_hash_parses(hash))?;
    if !names.insert(name.to_owned()) {
        return None;
    }
    Some(User {
        name: name.to_owned(),
        password: password.to_owned(),
        role: role.to_owned(),
        session_generation: 0,
    })
}

fn frigate_hash_parses(hash: &str) -> bool {
    let Some(rest) = hash.strip_prefix(PBKDF2_PREFIX) else {
        return false;
    };
    let parts = rest.splitn(4, '$').collect::<Vec<_>>();
    let [iterations, salt, digest] = parts.as_slice() else {
        return false;
    };
    iterations
        .parse::<u32>()
        .is_ok_and(|count| (PBKDF2_MIN_ITERATIONS..=PBKDF2_MAX_ITERATIONS).contains(&count))
        && salt.len() == PBKDF2_SALT_CHARS
        && salt.bytes().all(|byte| byte.is_ascii_hexdigit())
        && digest.len() == PBKDF2_DIGEST_CHARS
        && digest.as_bytes()[..PBKDF2_DIGEST_CHARS - 1]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
        && digest.as_bytes()[PBKDF2_DIGEST_CHARS - 1] == b'='
}

fn one_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::super::hash::{self, Scheme, Verification};
    use super::*;
    use rusqlite::Connection;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PASSWORD: &str = "correct horse battery staple";
    const IMPORTED_HASH: &str = "pbkdf2_sha256$600000$00112233445566778899aabbccddeeff$r8oIh7GIJV9SXhXjD1qloLIQo+JTv6+WMEEfB4K7ZXM=";
    const OTHER_HASH: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-auth-import-{}-{tag}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    // The `user` table as its migrations build it; no primary key on request lets a fixture hold two rows for one username.
    fn user_db(path: &Path, primary_key: bool) -> Connection {
        let connection = Connection::open(path).expect("create fixture database");
        let key = if primary_key { " PRIMARY KEY" } else { "" };
        connection
            .execute_batch(&format!(
                "CREATE TABLE user (username VARCHAR(30){key}, password_hash VARCHAR(120), role VARCHAR(20) NOT NULL DEFAULT 'admin');"
            ))
            .expect("create user table");
        connection
    }

    fn insert_user(connection: &Connection, username: &str, hash: &str, role: &str) {
        connection
            .execute(
                "INSERT INTO user (username, password_hash, role) VALUES (?1, ?2, ?3)",
                rusqlite::params![username, hash, role],
            )
            .expect("insert user");
    }

    fn first_run_user() -> User {
        User {
            name: "first".to_owned(),
            password: OTHER_HASH.to_owned(),
            role: "admin".to_owned(),
            session_generation: 0,
        }
    }

    fn seeded_store_dir(tag: &str) -> (PathBuf, PathBuf) {
        let dir = scratch(tag);
        let db_path = dir.join("frigate.db");
        {
            let fixture = user_db(&db_path, true);
            insert_user(&fixture, "watcher", IMPORTED_HASH, "viewer");
        }
        (dir, db_path)
    }

    #[tokio::test]
    async fn imported_frigate_user_logs_in() {
        let (dir, db_path) = seeded_store_dir("logs-in");
        let store = Store::open(&dir).expect("open store");
        let outcome = import_frigate_users(&db_path, &store);
        assert_eq!(outcome.state, ImportState::Imported);
        assert_eq!((outcome.imported, outcome.skipped), (1, 0));
        let users = store.users().expect("users");
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].name, "watcher");
        assert_eq!(users[0].role, "viewer");
        assert_eq!(users[0].password, IMPORTED_HASH);
        assert_eq!(users[0].session_generation, 0);
        assert_eq!(
            hash::verify(IMPORTED_HASH, PASSWORD).await,
            Verification::Matched(Scheme::FrigatePbkdf2)
        );
        assert_eq!(
            store
                .verify_and_upgrade("watcher", PASSWORD)
                .await
                .expect("verify and upgrade"),
            Verification::Matched(Scheme::FrigatePbkdf2)
        );
        let stored = store.users().expect("reloaded")[0].password.clone();
        assert!(stored.starts_with("$argon2id$"), "{stored}");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn import_leaves_frigate_database_untouched() {
        let (dir, db_path) = seeded_store_dir("untouched");
        // The mode here fails a read-write open outright; bytes and mtime prove it did not write.
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444))
            .expect("read-only fixture");
        let bytes_before = fs::read(&db_path).expect("bytes before");
        let mtime_before = fs::metadata(&db_path)
            .expect("metadata before")
            .modified()
            .expect("mtime before");
        let store = Store::open(&dir).expect("open store");
        assert_eq!(
            import_frigate_users(&db_path, &store).state,
            ImportState::Imported
        );
        assert_eq!(fs::read(&db_path).expect("bytes after"), bytes_before);
        assert_eq!(
            fs::metadata(&db_path)
                .expect("metadata after")
                .modified()
                .expect("mtime after"),
            mtime_before
        );
        for sidecar in ["frigate.db-wal", "frigate.db-shm"] {
            assert!(
                !dir.join(sidecar).exists(),
                "{sidecar} appeared next to the database"
            );
        }
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).expect("restore mode");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn import_only_into_empty_store() {
        let (dir, db_path) = seeded_store_dir("empty-store");
        let store = Store::open(&dir).expect("open store");
        assert_eq!(
            import_frigate_users(&db_path, &store).state,
            ImportState::Imported
        );
        let second = import_frigate_users(&db_path, &store);
        assert_eq!(second.state, ImportState::StoreNotEmpty);
        assert_eq!((second.imported, second.skipped), (0, 0));
        assert_eq!(store.users().expect("users").len(), 1);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn import_skips_bad_rows() {
        let dir = scratch("bad-rows");
        let db_path = dir.join("frigate.db");
        let long_name = "u".repeat(31);
        let long_role = "r".repeat(21);
        let long_hash = format!("{IMPORTED_HASH}xxxxxxxxxx");
        {
            let fixture = user_db(&db_path, false);
            insert_user(&fixture, "keeper", IMPORTED_HASH, "viewer");
            insert_user(&fixture, "keeper2", OTHER_HASH, "admin");
            insert_user(&fixture, "keeper2", IMPORTED_HASH, "admin");
            insert_user(&fixture, "badhash", "plaintext-not-a-hash", "admin");
            insert_user(&fixture, "", IMPORTED_HASH, "admin");
            insert_user(&fixture, &long_name, IMPORTED_HASH, "admin");
            insert_user(&fixture, "longrole", IMPORTED_HASH, &long_role);
            insert_user(&fixture, "longhash", &long_hash, "admin");
            insert_user(&fixture, "norole", IMPORTED_HASH, "");
        }
        let store = Store::open(&dir).expect("open store");
        let outcome = import_frigate_users(&db_path, &store);
        assert_eq!(outcome.state, ImportState::Imported);
        assert_eq!((outcome.imported, outcome.skipped), (2, 7));
        let users = store.users().expect("users");
        let names: Vec<&str> = users.iter().map(|user| user.name.as_str()).collect();
        assert_eq!(names, ["keeper", "keeper2"]);
        assert!(
            users
                .iter()
                .find(|user| user.name == "keeper2")
                .expect("keeper2")
                .password
                == OTHER_HASH,
            "the duplicate keeps the first row's hash"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn import_missing_or_unusable_database_leaves_store_empty() {
        type Case = (&'static str, fn(&Path));
        let dir = scratch("unreadable");
        let cases: Vec<Case> = vec![
            ("missing", |_| {}),
            ("empty", |path| {
                fs::write(path, []).expect("empty file");
            }),
            ("garbage", |path| {
                fs::write(path, b"definitely not a database file").expect("garbage file");
            }),
            ("table-absent", |path| {
                let database = Connection::open(path).expect("create fixture database");
                database
                    .execute_batch("CREATE TABLE reviewsegment (id INTEGER);")
                    .expect("create other table");
            }),
            ("columns-absent", |path| {
                let database = Connection::open(path).expect("create fixture database");
                database
                    .execute_batch("CREATE TABLE user (username VARCHAR(30));")
                    .expect("create short table");
            }),
        ];
        for (tag, prepare) in cases {
            let case_dir = dir.join(tag);
            fs::create_dir_all(&case_dir).expect("case dir");
            let db_path = case_dir.join("frigate.db");
            prepare(&db_path);
            let store = Store::open(&case_dir).expect("open store");
            let outcome = import_frigate_users(&db_path, &store);
            let ImportState::DatabaseUnreadable(reason) = &outcome.state else {
                panic!(
                    "{tag}: expected DatabaseUnreadable, got {:?}",
                    outcome.state
                );
            };
            assert!(!reason.is_empty(), "{tag}: answered without a reason");
            assert!(
                store.users().expect("users").is_empty(),
                "{tag}: the store was written"
            );
            if tag == "missing" {
                assert!(!db_path.exists(), "the import created a database file");
            }
        }
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn import_and_first_run_race_leave_one_source_of_truth() {
        for round in 0..12 {
            let (dir, db_path) = seeded_store_dir(&format!("race-{round}"));
            {
                let fixture = Connection::open(&db_path).expect("open fixture database");
                insert_user(&fixture, "admin", OTHER_HASH, "admin");
            }
            let store = Store::open(&dir).expect("open store");
            let barrier = Barrier::new(2);
            let (imported, created) = std::thread::scope(|scope| {
                let importer = scope.spawn(|| {
                    barrier.wait();
                    import_frigate_users(&db_path, &store)
                });
                let creator = scope.spawn(|| {
                    barrier.wait();
                    store.create_first(&first_run_user())
                });
                (
                    importer.join().expect("import thread"),
                    creator.join().expect("create thread"),
                )
            });
            let users = store.users().expect("users");
            assert!(!users.is_empty(), "round {round}: every user was lost");
            assert!(
                users.len() <= 2,
                "round {round}: both writers wrote: {users:?}"
            );
            match imported.state {
                ImportState::Imported => {
                    assert_eq!(users.len(), 2, "round {round}: imported rows were lost");
                    assert!(
                        created.is_err(),
                        "round {round}: first-run create also claimed the empty store"
                    );
                }
                ImportState::StoreNotEmpty => {
                    assert_eq!(
                        users.len(),
                        1,
                        "round {round}: the first-run account was lost"
                    );
                }
                other => panic!("round {round}: unexpected import outcome {other:?}"),
            }
            fs::remove_dir_all(&dir).expect("cleanup");
        }
    }

    #[test]
    fn counts_line_has_no_username_or_hash() {
        let (dir, db_path) = seeded_store_dir("counts");
        let store = Store::open(&dir).expect("open store");
        let imported = import_frigate_users(&db_path, &store);
        let cases = vec![
            imported.clone(),
            ImportOutcome {
                state: ImportState::NothingToImport,
                imported: 0,
                skipped: 2,
            },
            ImportOutcome {
                state: ImportState::StoreNotEmpty,
                imported: 0,
                skipped: 0,
            },
            ImportOutcome {
                state: ImportState::DatabaseUnreadable("no such table: user".to_owned()),
                imported: 0,
                skipped: 0,
            },
            ImportOutcome {
                state: ImportState::StoreWriteFailed("permission denied".to_owned()),
                imported: 0,
                skipped: 0,
            },
        ];
        for outcome in cases {
            let line = counts_line(&outcome);
            for secret in ["watcher", "viewer", IMPORTED_HASH, PASSWORD] {
                assert!(!line.contains(secret), "{line}");
            }
        }
        assert!(counts_line(&imported).contains("1 imported"));
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
