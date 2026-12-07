//! Process tests for the operator `reset-password` and `list-users` subcommands.

use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::session::{self, SigningKey};
use corvette_nvr::api_server::auth::store::{
    SESSION_KEY_FILE, Store, USER_LOCK_FILE, USER_STORE_FILE, User,
};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const PASSWORD: &str = "correct horse battery staple";
const REPLACEMENT: &str = "a replacement password";
const ELEVEN_CHARS: &str = "elevenchars";

fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "corvette-recovery-{}-{name}",
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

async fn seed(dir: &Path) -> Store {
    std::fs::create_dir_all(dir).expect("auth dir");
    let store = Store::open(dir).expect("store opens");
    store
        .create(&User {
            name: "admin".to_owned(),
            password: hash::mint(PASSWORD).await.expect("mint"),
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed admin");
    store
}

fn store_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("store dir") {
        let path = entry.expect("dir entry").path();
        let name = path
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        let bytes = std::fs::read(&path).expect("read file");
        if name == USER_LOCK_FILE {
            assert!(bytes.is_empty(), "{USER_LOCK_FILE} stays contentless");
            continue;
        }
        files.insert(name, bytes);
    }
    files
}

struct Bin {
    child: Option<Child>,
}

impl Drop for Bin {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_recovery(args: &[&str], stdin_text: &str, auth_dir: Option<&Path>) -> Bin {
    spawn_recovery_bin(
        env!("CARGO_BIN_EXE_corvette-api-server"),
        args,
        stdin_text,
        auth_dir,
    )
}

fn spawn_recovery_bin(
    binary: &str,
    args: &[&str],
    stdin_text: &str,
    auth_dir: Option<&Path>,
) -> Bin {
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match auth_dir {
        Some(dir) => {
            command.env("CORVETTE_AUTH_DIR", dir);
        }
        None => {
            command.env_remove("CORVETTE_AUTH_DIR");
        }
    }
    let mut child = command.spawn().expect("binary spawns");
    {
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin
            .write_all(stdin_text.as_bytes())
            .expect("stdin written");
    }
    Bin { child: Some(child) }
}

fn finish(bin: &mut Bin, case: &str, limit: Duration) -> Output {
    let Some(mut child) = bin.child.take() else {
        panic!("{case}: binary already reaped");
    };
    let started = Instant::now();
    loop {
        match child.try_wait().expect("child polled") {
            Some(_) => return child.wait_with_output().expect("reaped"),
            None if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{case}: binary kept running past {limit:?}");
            }
        }
    }
}

fn run(args: &[&str], stdin_text: &str, dir: &Path) -> Output {
    let mut bin = spawn_recovery(args, stdin_text, Some(dir));
    finish(&mut bin, "recovery run", Duration::from_secs(30))
}

fn run_nvr(args: &[&str], stdin_text: &str, dir: &Path) -> Output {
    let mut bin = spawn_recovery_bin(
        env!("CARGO_BIN_EXE_corvette-nvr"),
        args,
        stdin_text,
        Some(dir),
    );
    finish(&mut bin, "merged run", Duration::from_secs(30))
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .trim_end()
        .to_owned()
}

fn stderr_after_starting_line(output: &Output) -> String {
    let text = stderr(output);
    let (first, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    assert!(
        first.starts_with(
            "corvette-nvr unit=\"startup\" event=starting detail=\"name=corvette-nvr version="
        ) && first.contains(" commit=")
            && first.ends_with('\"'),
        "unexpected first line: {first:?}"
    );
    rest.to_owned()
}

fn assert_quiet(output: &Output) {
    let printed = format!("{}{}", stdout(output), stderr(output));
    assert!(
        !printed.contains(REPLACEMENT),
        "echoed the password: {printed}"
    );
}

#[tokio::test]
async fn reset_updates_hash_and_old_token_stops_verifying() {
    let dir = scratch("reset-ok");
    let store = seed(&dir).await;
    let key = SigningKey::load_or_create(&dir).expect("signing key");
    let old_user = store.users().expect("users").remove(0);
    let token = session::issue(&old_user, &key, 1_700_000_000);
    let output = run(
        &["reset-password", "admin"],
        &format!("{REPLACEMENT}\n"),
        &dir,
    );
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "password updated for admin\n");
    assert_quiet(&output);
    let stored = std::fs::read_to_string(dir.join(USER_STORE_FILE)).expect("read store");
    assert!(
        stored.contains("$argon2id$v=19$m=19456,t=2,p=1$"),
        "stored: {stored}"
    );
    let reopened = Store::open(&dir).expect("reopen");
    let verdict = session::verify(
        &token,
        &reopened.users().expect("users"),
        std::slice::from_ref(&key),
        1_700_000_001,
    );
    assert!(
        matches!(
            verdict,
            session::Verdict::PasswordChanged | session::Verdict::GenerationStale
        ),
        "{verdict:?}"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn empty_stdin_line_exits_four_and_changes_nothing() {
    let dir = scratch("empty");
    seed(&dir).await;
    let before = store_files(&dir);
    let output = run(&["reset-password", "admin"], "\n", &dir);
    assert_eq!(code(&output), 4);
    assert_eq!(
        stderr(&output),
        "corvette-api-server: the password read from standard input is empty"
    );
    assert_eq!(store_files(&dir), before);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn short_stdin_line_exits_four_and_changes_nothing() {
    let dir = scratch("short");
    seed(&dir).await;
    let before = store_files(&dir);
    let output = run(
        &["reset-password", "admin"],
        &format!("{ELEVEN_CHARS}\n"),
        &dir,
    );
    assert_eq!(code(&output), 4);
    assert_eq!(
        stderr(&output),
        "corvette-api-server: password shorter than 12 characters"
    );
    assert_eq!(store_files(&dir), before);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn unknown_user_exits_three_and_changes_nothing() {
    let dir = scratch("unknown");
    seed(&dir).await;
    let before = store_files(&dir);
    let output = run(
        &["reset-password", "ghost"],
        &format!("{REPLACEMENT}\n"),
        &dir,
    );
    assert_eq!(code(&output), 3);
    assert_eq!(
        stderr(&output),
        "corvette-api-server: no user ghost in the store"
    );
    assert_eq!(store_files(&dir), before);
    assert_quiet(&output);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn wrong_argument_counts_exit_two() {
    let dir = scratch("usage");
    seed(&dir).await;
    let reset = run(&["reset-password"], "\n", &dir);
    assert_eq!(code(&reset), 2);
    assert_eq!(
        stderr(&reset),
        "corvette-api-server: reset-password needs one user name"
    );
    let list = run(&["list-users", "admin"], "", &dir);
    assert_eq!(code(&list), 2);
    assert_eq!(
        stderr(&list),
        "corvette-api-server: list-users takes no arguments"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn missing_auth_dir_exits_two_for_both_commands() {
    let dir = scratch("no-env");
    seed(&dir).await;
    let mut reset = spawn_recovery(
        &["reset-password", "admin"],
        &format!("{REPLACEMENT}\n"),
        None,
    );
    let reset = finish(&mut reset, "no-env reset", Duration::from_secs(10));
    assert_eq!(code(&reset), 2);
    assert_eq!(
        stderr(&reset),
        "corvette-api-server: CORVETTE_AUTH_DIR is not set; it names the store folder"
    );
    assert_quiet(&reset);
    let mut list = spawn_recovery(&["list-users"], "", None);
    let list = finish(&mut list, "no-env list", Duration::from_secs(10));
    assert_eq!(code(&list), 2);
    assert_eq!(
        stderr(&list),
        "corvette-api-server: CORVETTE_AUTH_DIR is not set; it names the store folder"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn store_without_users_file_exits_two_naming_it() {
    let dir = scratch("no-users");
    seed(&dir).await;
    std::fs::remove_file(dir.join(USER_STORE_FILE)).expect("remove store file");
    let before = store_files(&dir);
    for args in [&["reset-password", "admin"][..], &["list-users"][..]] {
        let output = run(args, &format!("{REPLACEMENT}\n"), &dir);
        assert_eq!(code(&output), 2);
        assert_eq!(
            stderr(&output),
            format!(
                "corvette-api-server: {} is missing; this command creates no store",
                dir.join(USER_STORE_FILE).display()
            )
        );
        assert_eq!(store_files(&dir), before);
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn store_without_session_key_exits_two_naming_it() {
    let dir = scratch("no-key");
    seed(&dir).await;
    std::fs::remove_file(dir.join(SESSION_KEY_FILE)).expect("remove key file");
    let before = store_files(&dir);
    let output = run(
        &["reset-password", "admin"],
        &format!("{REPLACEMENT}\n"),
        &dir,
    );
    assert_eq!(code(&output), 2);
    assert_eq!(
        stderr(&output),
        format!(
            "corvette-api-server: {} is missing; this command creates no store",
            dir.join(SESSION_KEY_FILE).display()
        )
    );
    assert_eq!(store_files(&dir), before);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn list_users_prints_name_and_role_lines_only() {
    let dir = scratch("list");
    let store = seed(&dir).await;
    store
        .create(&User {
            name: "viewer1".to_owned(),
            password: "argon2id-placeholder".to_owned(),
            role: "viewer".to_owned(),
            session_generation: 0,
        })
        .expect("seed viewer");
    let output = run(&["list-users"], "", &dir);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "admin admin\nviewer1 viewer\n");
    assert!(
        !stdout(&output).contains('$'),
        "hashes stay inside the file"
    );
    assert!(stderr(&output).is_empty());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn held_store_lock_holds_the_reset_until_released() {
    let dir = scratch("lock");
    seed(&dir).await;
    let before = std::fs::read(dir.join(USER_STORE_FILE)).expect("read store");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(USER_LOCK_FILE))
        .expect("lock file");
    lock.lock().expect("flock held");
    let mut bin = spawn_recovery(
        &["reset-password", "admin"],
        &format!("{REPLACEMENT}\n"),
        Some(&dir),
    );
    // Past the child's startup, one Argon2 hash and a save.
    std::thread::sleep(Duration::from_secs(2));
    let child = bin.child.as_mut().expect("child");
    assert!(
        child.try_wait().expect("child polled").is_none(),
        "reset must wait for the held lock"
    );
    assert_eq!(
        std::fs::read(dir.join(USER_STORE_FILE)).expect("read store"),
        before,
        "users.toml untouched while the lock is held"
    );
    drop(lock);
    let output = finish(&mut bin, "lock release", Duration::from_secs(10));
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let after = std::fs::read(dir.join(USER_STORE_FILE)).expect("read store");
    assert_ne!(after, before, "the hash changes once the lock frees");
    assert!(String::from_utf8_lossy(&after).contains("$argon2id$v=19$m=19456,t=2,p=1$"));
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn merged_binary_short_password_exits_four_and_changes_nothing() {
    let dir = scratch("nvr-short");
    seed(&dir).await;
    let before = store_files(&dir);
    let output = run_nvr(
        &["reset-password", "admin"],
        &format!("{ELEVEN_CHARS}\n"),
        &dir,
    );
    assert_eq!(code(&output), 4);
    assert_eq!(
        stderr_after_starting_line(&output),
        "corvette-nvr: password shorter than 12 characters"
    );
    assert_eq!(store_files(&dir), before);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn merged_binary_list_users_prints_name_and_role_lines() {
    let dir = scratch("nvr-list");
    seed(&dir).await;
    let output = run_nvr(&["list-users"], "", &dir);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "admin admin\n");
    assert!(stderr_after_starting_line(&output).is_empty());
    std::fs::remove_dir_all(dir).expect("cleanup");
}
