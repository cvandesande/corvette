//! Stateless session tokens: an HMAC-SHA256-signed, length-prefixed payload with idle
//! expiry and sliding refresh, and the `session.key` signing key beside the user store.

use std::fs;
use std::path::Path;

use aws_lc_rs::{constant_time, digest, hmac, rand};

use super::store::{self, SESSION_KEY_FILE, StoreError, User};

pub const KEY_BYTES: usize = 32;
const DIGEST_BYTES: usize = 32;
const DAY_SECONDS: u64 = 86_400;
const IDLE_WINDOW_SECONDS: u64 = 365 * DAY_SECONDS;
const REFRESH_AFTER_SECONDS: u64 = DAY_SECONDS;
const TOKEN_VERSION: u8 = 1;

#[derive(Debug)]
pub enum SessionError {
    Io { path: String, reason: String },
    KeyFile { path: String, reason: String },
    Random,
    WrongKeyLength { got: usize },
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, reason } | Self::KeyFile { path, reason } => {
                write!(f, "session key file {path}: {reason}")
            }
            Self::Random => write!(f, "session key generation failed"),
            Self::WrongKeyLength { got } => {
                write!(f, "session key is {got} bytes, expected {KEY_BYTES}")
            }
        }
    }
}

impl std::error::Error for SessionError {}

impl From<StoreError> for SessionError {
    fn from(e: StoreError) -> Self {
        Self::Io {
            path: e.to_string(),
            reason: "atomic write failed".to_owned(),
        }
    }
}

#[derive(Clone)]
pub struct SigningKey {
    bytes: [u8; KEY_BYTES],
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningKey(<redacted>)")
    }
}

impl SigningKey {
    /// A fresh key of `KEY_BYTES` random bytes.
    /// # Errors
    /// `Random` when the system randomness source fails.
    pub fn random() -> Result<Self, SessionError> {
        let mut bytes = [0u8; KEY_BYTES];
        rand::fill(&mut bytes).map_err(|_| SessionError::Random)?;
        Ok(Self { bytes })
    }

    /// Adopt an existing key from its raw bytes, as an operator-configured previous key.
    /// # Errors
    /// `WrongKeyLength` when `bytes` is not `KEY_BYTES` long.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SessionError> {
        let Ok(bytes) = <[u8; KEY_BYTES]>::try_from(bytes) else {
            return Err(SessionError::WrongKeyLength { got: bytes.len() });
        };
        Ok(Self { bytes })
    }

    /// Parses a hex key, the shape `session.key` holds and `auth.previous_session_key` carries.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        hex_decode(text.trim()).map(|bytes| Self { bytes })
    }

    /// The key at `dir/session.key`, created at first start with random bytes at mode
    /// `0600` before content exists and stored as hex.
    /// # Errors
    /// `Io` when the file cannot be read or written, `KeyFile` when existing content is
    /// not one hex key, `Random` when a fresh key cannot be generated.
    pub fn load_or_create(dir: &Path) -> Result<Self, SessionError> {
        let path = dir.join(SESSION_KEY_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(SessionError::Io {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                });
            }
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            let key = Self::random()?;
            store::save_atomic(&path, &format!("{}\n", key.to_hex()))?;
            return Ok(key);
        }
        let bytes = hex_decode(trimmed).ok_or_else(|| SessionError::KeyFile {
            path: path.display().to_string(),
            reason: format!(
                "expected {KEY_BYTES} bytes as {} hex characters",
                KEY_BYTES * 2
            ),
        })?;
        Ok(Self { bytes })
    }

    fn to_hex(&self) -> String {
        let mut out = String::with_capacity(KEY_BYTES * 2);
        for byte in self.bytes {
            out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0F)]));
        }
        out
    }

    fn mac_key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.bytes)
    }
}

#[derive(PartialEq, Eq)]
pub enum Verdict {
    Valid {
        user: String,
        reissued: Option<String>,
    },
    Expired,
    BadSignature,
    UnknownUser,
    GenerationStale,
    PasswordChanged,
    Malformed,
}

impl std::fmt::Debug for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Valid { user, reissued } => f
                .debug_struct("Valid")
                .field("user", user)
                .field("reissued", &reissued.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Expired => f.write_str("Expired"),
            Self::BadSignature => f.write_str("BadSignature"),
            Self::UnknownUser => f.write_str("UnknownUser"),
            Self::GenerationStale => f.write_str("GenerationStale"),
            Self::PasswordChanged => f.write_str("PasswordChanged"),
            Self::Malformed => f.write_str("Malformed"),
        }
    }
}

struct Claims {
    name: String,
    session_generation: u64,
    issued_at: u64,
    last_refresh: u64,
    expiry: u64,
    password_digest: [u8; DIGEST_BYTES],
}

/// A signed token string for `user` issued at `now` (seconds), idle-expiring after 365 days.
#[must_use]
pub fn issue(user: &User, key: &SigningKey, now: u64) -> String {
    sign(
        &Claims {
            name: user.name.clone(),
            session_generation: user.session_generation,
            issued_at: now,
            last_refresh: now,
            expiry: now.saturating_add(IDLE_WINDOW_SECONDS),
            password_digest: password_digest(&user.password),
        },
        key,
    )
}

/// Check `token` against `users` and `keys` (current first, then any previous) at `now`.
///
/// A valid token older than 1 day since issue or last refresh comes back re-issued with
/// refreshed times; expiry is last refresh + 365 days and refresh extends it with no cap.
/// Signature, digest and generation checks decide before the expiry check.
/// An empty `keys` list can never validate a token and yields no refresh.
#[must_use]
pub fn verify(token: &str, users: &[User], keys: &[SigningKey], now: u64) -> Verdict {
    let Some((payload, mac)) = split_token(token) else {
        return Verdict::Malformed;
    };
    if mac.len() != DIGEST_BYTES {
        return Verdict::Malformed;
    }
    let Some(claims) = parse_claims(&payload) else {
        return Verdict::Malformed;
    };
    let signature_ok = keys
        .iter()
        .any(|key| hmac::verify(&key.mac_key(), &payload, &mac).is_ok());
    if !signature_ok {
        return Verdict::BadSignature;
    }
    let Some(user) = users.iter().find(|u| u.name == claims.name) else {
        return Verdict::UnknownUser;
    };
    if constant_time::verify_slices_are_equal(
        &claims.password_digest,
        &password_digest(&user.password),
    )
    .is_err()
    {
        return Verdict::PasswordChanged;
    }
    if claims.session_generation < user.session_generation {
        return Verdict::GenerationStale;
    }
    if now > claims.expiry {
        return Verdict::Expired;
    }
    let name = claims.name.clone();
    let needs_refresh = now.saturating_sub(claims.last_refresh) > REFRESH_AFTER_SECONDS;
    let reissued = match (needs_refresh, keys.first()) {
        (true, Some(current)) => Some(sign(
            &Claims {
                last_refresh: now,
                expiry: now.saturating_add(IDLE_WINDOW_SECONDS),
                ..claims
            },
            current,
        )),
        (true, None) | (false, _) => None,
    };
    Verdict::Valid {
        user: name,
        reissued,
    }
}

fn password_digest(stored_hash: &str) -> [u8; DIGEST_BYTES] {
    let digest = digest::digest(&digest::SHA256, stored_hash.as_bytes());
    digest
        .as_ref()
        .try_into()
        .expect("SHA-256 output is 32 bytes")
}

fn sign(claims: &Claims, key: &SigningKey) -> String {
    let payload = serialize(claims);
    let mac = hmac::sign(&key.mac_key(), &payload);
    format!(
        "{}.{}",
        b64url_encode(&payload),
        b64url_encode(mac.as_ref())
    )
}

fn serialize(claims: &Claims) -> Vec<u8> {
    let mut payload = Vec::with_capacity(9 + claims.name.len() + 4 * 8 + DIGEST_BYTES);
    payload.push(TOKEN_VERSION);
    // A name longer than `u64::MAX` cannot exist in memory; such a token parses as malformed.
    payload.extend_from_slice(
        &u64::try_from(claims.name.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    payload.extend_from_slice(claims.name.as_bytes());
    for value in [
        claims.session_generation,
        claims.issued_at,
        claims.last_refresh,
        claims.expiry,
    ] {
        payload.extend_from_slice(&value.to_be_bytes());
    }
    payload.extend_from_slice(&claims.password_digest);
    payload
}

fn split_token(token: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let (payload, mac) = token.split_once('.')?;
    if payload.contains('.') || mac.contains('.') {
        return None;
    }
    Some((b64url_decode(payload)?, b64url_decode(mac)?))
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    const fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.rest.len() < n {
            return None;
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Some(head)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
}

fn parse_claims(payload: &[u8]) -> Option<Claims> {
    let mut reader = Reader { rest: payload };
    if reader.take(1)? != [TOKEN_VERSION] {
        return None;
    }
    let name_len = usize::try_from(reader.u64()?).ok()?;
    let name = std::str::from_utf8(reader.take(name_len)?).ok()?.to_owned();
    let session_generation = reader.u64()?;
    let issued_at = reader.u64()?;
    let last_refresh = reader.u64()?;
    let expiry = reader.u64()?;
    let password_digest = reader.take(DIGEST_BYTES)?.try_into().ok()?;
    reader.rest.is_empty().then_some(Claims {
        name,
        session_generation,
        issued_at,
        last_refresh,
        expiry,
        password_digest,
    })
}

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let bits = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        let quads = [bits >> 18, (bits >> 12) & 63, (bits >> 6) & 63, bits & 63];
        for (i, quad) in quads.iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(
                    B64URL_ALPHABET[usize::try_from(*quad).unwrap_or(0)],
                ));
            }
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let body = text.as_bytes();
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3);
    let mut bits: u32 = 0;
    let mut held = 0u32;
    for &c in body {
        let value = u32::try_from(B64URL_ALPHABET.iter().position(|&a| a == c)?).ok()?;
        bits = (bits << 6) | value;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push(u8::try_from((bits >> held) & 0xFF).ok()?);
        }
    }
    // Reject non-canonical tails: an encoding of unused non-zero bits decodes to bytes no canonical encoder produced.
    (held < 6 && bits & ((1 << held) - 1) == 0).then_some(out)
}

fn hex_decode(text: &str) -> Option<[u8; KEY_BYTES]> {
    let body = text.as_bytes();
    if body.len() != KEY_BYTES * 2 {
        return None;
    }
    let digit = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; KEY_BYTES];
    for (i, pair) in body.chunks_exact(2).enumerate() {
        out[i] = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DAY: u64 = DAY_SECONDS;
    const OLD_KEY: [u8; KEY_BYTES] = [7; KEY_BYTES];
    const NEW_KEY: [u8; KEY_BYTES] = [9; KEY_BYTES];

    fn store_user(name: &str) -> User {
        User {
            name: name.to_owned(),
            password: "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$aGV4ZGlnZXN0".to_owned(),
            role: "admin".to_owned(),
            session_generation: 0,
        }
    }

    fn key(bytes: &[u8]) -> SigningKey {
        SigningKey::from_bytes(bytes).expect("test key")
    }

    fn valid_user(verdict: Verdict) -> (String, Option<String>) {
        match verdict {
            Verdict::Valid { user, reissued } => (user, reissued),
            other => panic!("expected Valid, got {other:?}"),
        }
    }

    #[test]
    fn session_expiry_and_refresh() {
        let user = store_user("admin");
        let signing = key(&OLD_KEY);
        let users = [user.clone()];
        let keys = [signing.clone()];
        let token = issue(&user, &signing, 0);

        let (who, reissued) = valid_user(verify(&token, &users, &keys, 0));
        assert_eq!(who, "admin");
        assert!(reissued.is_none(), "a fresh token must not refresh");
        let (who, reissued) = valid_user(verify(&token, &users, &keys, DAY));
        assert_eq!(who, "admin");
        assert!(
            reissued.is_none(),
            "exactly 1 day old is not older than 1 day"
        );
        let (who, reissued) = valid_user(verify(&token, &users, &keys, DAY + 1));
        assert_eq!(who, "admin");
        assert!(reissued.is_some(), "older than 1 day re-issues");

        let (who, _) = valid_user(verify(&token, &users, &keys, 364 * DAY));
        assert_eq!(who, "admin", "364 idle days still valid");
        let (who, _) = valid_user(verify(&token, &users, &keys, 365 * DAY));
        assert_eq!(who, "admin", "the expiry second itself is still valid");
        assert_eq!(
            verify(&token, &users, &keys, 365 * DAY + 1),
            Verdict::Expired
        );

        let mut chain = issue(&user, &signing, 0);
        for day in 1..=800 {
            let now = day * (DAY + 1);
            let (_, reissued) = valid_user(verify(&chain, &users, &keys, now));
            chain = reissued.expect("each step is older than 1 day and refreshes");
        }
        let (who, _) = valid_user(verify(&chain, &users, &keys, 800 * (DAY + 1)));
        assert_eq!(who, "admin", "refreshes extend expiry with no absolute cap");

        let stale_copy = issue(&user, &signing, 0);
        let (old_payload, _) = decode_parts(&stale_copy);
        let refreshed_times = sign(
            &Claims {
                issued_at: 0,
                last_refresh: 365 * DAY,
                expiry: 730 * DAY,
                ..parse_claims(&old_payload).expect("claims")
            },
            &signing,
        );
        let (who, _) = valid_user(verify(&refreshed_times, &users, &keys, 729 * DAY));
        assert_eq!(
            who, "admin",
            "expiry follows the last refresh, not the issue time"
        );
    }

    #[test]
    fn session_invalidated_by_password_change() {
        let user = store_user("admin");
        let signing = key(&OLD_KEY);
        let token = issue(&user, &signing, 0);
        assert!(matches!(
            verify(
                &token,
                std::slice::from_ref(&user),
                std::slice::from_ref(&signing),
                0,
            ),
            Verdict::Valid { .. }
        ));
        let changed = User {
            password: "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$bmV3ZGln".to_owned(),
            ..user
        };
        assert_eq!(
            verify(&token, &[changed], &[signing], 0),
            Verdict::PasswordChanged
        );
    }

    #[test]
    fn old_generation_cookie_refused() {
        let user = store_user("admin");
        let signing = key(&OLD_KEY);
        let token = issue(&user, &signing, 0);
        let logged_out = User {
            session_generation: 1,
            ..user
        };
        assert_eq!(
            verify(
                &token,
                std::slice::from_ref(&logged_out),
                std::slice::from_ref(&signing),
                0,
            ),
            Verdict::GenerationStale
        );
        let fresh = issue(&logged_out, &signing, 0);
        let (who, _) = valid_user(verify(&fresh, &[logged_out], &[signing], 0));
        assert_eq!(who, "admin");
    }

    #[test]
    fn session_survives_key_rotation() {
        let user = store_user("admin");
        let old = key(&OLD_KEY);
        let new = key(&NEW_KEY);
        let keys = [new.clone(), old.clone()];
        let by_old = issue(&user, &old, 0);
        let by_new = issue(&user, &new, 0);
        let (who, _) = valid_user(verify(&by_old, std::slice::from_ref(&user), &keys, 0));
        assert_eq!(
            who, "admin",
            "token signed by the previous key still verifies"
        );
        let (who, _) = valid_user(verify(&by_new, &[user], &keys, 0));
        assert_eq!(who, "admin");
    }

    #[test]
    fn session_rejected_after_key_dropped() {
        let user = store_user("admin");
        let old = key(&OLD_KEY);
        let new = key(&NEW_KEY);
        let by_old = issue(&user, &old, 0);
        assert_eq!(verify(&by_old, &[user], &[new], 0), Verdict::BadSignature);
    }

    #[test]
    fn tampered_tokens_are_refused() {
        let user = store_user("admin");
        let signing = key(&OLD_KEY);
        let users = [user.clone()];
        let keys = [signing.clone()];
        let token = issue(&user, &signing, 0);
        let (payload, mac) = decode_parts(&token);

        let mut user_byte = payload.clone();
        user_byte[10] ^= 0x01;
        assert_eq!(
            verify(&encode_parts(&user_byte, &mac), &users, &keys, 0),
            Verdict::BadSignature
        );

        for offset in [15, 30, 45] {
            let mut times = payload.clone();
            times[offset] ^= 0x01;
            assert_eq!(
                verify(&encode_parts(&times, &mac), &users, &keys, 0),
                Verdict::BadSignature,
                "payload byte {offset}"
            );
        }

        let mut mac_flip = mac;
        mac_flip[0] ^= 0x01;
        assert_eq!(
            verify(&encode_parts(&payload, &mac_flip), &users, &keys, 0),
            Verdict::BadSignature
        );
    }

    #[test]
    fn separator_in_username_cannot_forge() {
        let weird = store_user("a.12.0.0.0.9999999999.a");
        let admin = store_user("admin");
        let signing = key(&OLD_KEY);
        let users = [weird.clone(), admin.clone()];
        let keys = [signing.clone()];

        let token = issue(&weird, &signing, 0);
        let (who, _) = valid_user(verify(&token, &users, &keys, 0));
        assert_eq!(who, weird.name, "the separators do not shift any field");

        let (weird_payload, weird_mac) = decode_parts(&issue(&weird, &signing, 0));
        let forged = encode_parts(
            &serialize(&Claims {
                name: "admin".to_owned(),
                ..parse_claims(&weird_payload).expect("claims")
            }),
            &weird_mac,
        );
        assert_eq!(
            verify(&forged, &users, &keys, 0),
            Verdict::BadSignature,
            "the signature covers the name field, an attacker cannot swap it"
        );

        let (admin_payload, admin_mac) = decode_parts(&issue(&admin, &signing, 0));
        let repainted = encode_parts(
            &serialize(&Claims {
                name: weird.name,
                ..parse_claims(&admin_payload).expect("claims")
            }),
            &admin_mac,
        );
        assert_eq!(verify(&repainted, &users, &keys, 0), Verdict::BadSignature);
    }

    #[test]
    fn malformed_inputs_are_refused_never_panicking() {
        let user = store_user("admin");
        let signing = key(&OLD_KEY);
        let users = [user];
        let keys = [signing.clone()];
        let (payload, mac) = decode_parts(&issue(&users[0], &signing, 0));
        let good = encode_parts(&payload, &mac);

        let mut truncated_payload = payload.clone();
        truncated_payload.truncate(payload.len() - 1);
        let mut with_junk = payload.clone();
        with_junk.push(0xFF);
        let mut huge_name_len = vec![TOKEN_VERSION];
        huge_name_len.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut version_two = payload.clone();
        version_two[0] = 2;
        let empty_payload: Vec<u8> = Vec::new();

        let cases = [
            String::new(),
            ".".to_owned(),
            "..".to_owned(),
            "a".to_owned(),
            "a.".to_owned(),
            ".b".to_owned(),
            "%%%.!!".to_owned(),
            format!("{good}.{good}.extra"),
            format!("{}.=", b64url_encode(&payload)),
            "A".repeat(100_000),
            format!(
                "{}.{}",
                b64url_encode(&truncated_payload),
                b64url_encode(&mac)
            ),
            format!("{}.{}", b64url_encode(&with_junk), b64url_encode(&mac)),
            format!("{}.{}", b64url_encode(&huge_name_len), b64url_encode(&mac)),
            format!("{}.{}", b64url_encode(&version_two), b64url_encode(&mac)),
            format!("{}.{}", b64url_encode(&empty_payload), b64url_encode(&mac)),
            format!("{}.{}", b64url_encode("é".as_bytes()), b64url_encode(&mac)),
            b64url_encode(&payload),
        ];
        for case in cases {
            let verdict = verify(&case, &users, &keys, 0);
            assert!(
                !matches!(verdict, Verdict::Valid { .. }),
                "accepted malformed input: {verdict:?}"
            );
        }
    }

    #[test]
    fn session_key_created_at_mode_0600() {
        let dir = scratch("keymode");
        let first = SigningKey::load_or_create(&dir).expect("create key");
        let mode_at_creation = store::TEMP_MODE_AT_CREATION.load(Ordering::Relaxed) & 0o777;
        assert_eq!(
            mode_at_creation, 0o600,
            "the temp backing the key carries 0600 from creation, not a later chmod"
        );
        let mode = fs::metadata(dir.join(SESSION_KEY_FILE))
            .expect("key file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "stored key file");
        let second = SigningKey::load_or_create(&dir).expect("reload key");
        assert_eq!(
            issue(&store_user("admin"), &first, 0),
            issue(&store_user("admin"), &second, 0),
            "the stored key reloads unchanged"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn key_file_content_and_debug_never_leak_bytes() {
        let leaked = [0xABu8; KEY_BYTES];
        let signing = key(&leaked);
        let printed = format!("{signing:?}");
        assert!(printed.contains("<redacted>"), "{printed}");
        assert!(!printed.contains("abababababababab"), "{printed}");
        assert!(!format!("{:?}", issue(&store_user("u"), &signing, 0)).is_empty());

        let dir = scratch("badkey");
        fs::write(dir.join(SESSION_KEY_FILE), "no-thirty-two-hex-here").expect("write");
        let error = SigningKey::load_or_create(&dir).expect_err("bad key file");
        let printed = format!("{error}");
        assert!(
            !printed.contains("no-thirty-two-hex-here"),
            "the error names the shape, never the content: {printed}"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    fn decode_parts(token: &str) -> (Vec<u8>, Vec<u8>) {
        split_token(token).expect("valid token shape")
    }

    fn encode_parts(payload: &[u8], mac: &[u8]) -> String {
        format!("{}.{}", b64url_encode(payload), b64url_encode(mac))
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-auth-session-{}-{name}",
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }
}
