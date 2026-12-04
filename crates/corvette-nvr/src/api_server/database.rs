//! Read-only `SQLite` opens; this service never writes what it opens (#4 I3).

use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

pub const DB_PATH_ENV: &str = "CORVETTE_API_DB_PATH";

pub const DEFAULT_DB_PATH: &str = "/config/frigate.db";

const BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// Strictly read-only open; plain `Connection::open` would allow writes.
pub(crate) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let uri = read_only_uri(path);
    let connection = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(connection)
}

/// `file:` URI with `%`, `?`, `#` and non-ASCII encoded against injection.
fn read_only_uri(path: &Path) -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut uri = String::from("file:");
    for byte in path.to_string_lossy().as_bytes() {
        match byte {
            b'%' => uri.push_str("%25"),
            b'?' => uri.push_str("%3F"),
            b'#' => uri.push_str("%23"),
            0x01..=0x1F | 0x7F | 0x80..=0xFF => {
                uri.push('%');
                uri.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
                uri.push(HEX_DIGITS[usize::from(byte & 0x0F)] as char);
            }
            _ => uri.push(char::from(*byte)),
        }
    }
    uri.push_str("?mode=ro");
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "corvette-db-test-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn the_uri_encodes_the_parameter_characters_and_leaves_the_rest() {
        let path = Path::new("/db/room 1?x#20%3");
        let uri = read_only_uri(path);
        assert_eq!(uri, "file:/db/room 1%3Fx%2320%253?mode=ro");
        assert!(uri.contains("mode=ro"));
        assert!(!uri.contains("immutable"));
    }

    #[test]
    fn a_write_attempt_is_refused_and_changes_nothing() {
        let dir = temp_dir("write-refused");
        let path = dir.join("frigate.db");
        {
            let writer = Connection::open(&path).expect("create test database");
            writer
                .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE events (id INTEGER);")
                .expect("set up WAL database");
            writer
                .execute("INSERT INTO events (id) VALUES (1)", [])
                .expect("seed row");
        }

        let reader = open_read_only(&path).expect("open read-only");
        let write_attempt = reader.execute("INSERT INTO events (id) VALUES (2)", []);
        match write_attempt {
            Err(rusqlite::Error::SqliteFailure(err, Some(message))) => {
                assert_eq!(err.code, rusqlite::ErrorCode::ReadOnly);
                assert!(message.to_ascii_lowercase().contains("readonly"));
            }
            other => panic!("a write through a read-only open must fail, got {other:?}"),
        }
        drop(reader);

        let checker = Connection::open(&path).expect("reopen read-write");
        let rows: i64 = checker
            .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(rows, 1, "the refused write must have changed nothing");
        drop(checker);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
