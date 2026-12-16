//! Password hashing: Argon2id mints, Argon2id and Frigate's PBKDF2 verify, digest compares constant-time.
//!
//! Mint parameters are OWASP's second listed password-storage set, `m=19456` KiB (19 MiB), `t=2`, `p=1`,
//! one hash at a time so the working set fits the deployed container's 64 Mi limit.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};

use argon2::{Algorithm, Argon2, Params, Version};
use tokio::sync::{Mutex, MutexGuard};

const ARGON2_M_KIB: u32 = 19_456;
const ARGON2_T: u32 = 2;
const ARGON2_P: u32 = 1;
const HASH_BYTES: usize = 32;
const SALT_BYTES: usize = 16;

const PBKDF2_PREFIX: &str = "pbkdf2_sha256$";
const PBKDF2_MIN_ITERATIONS: u32 = 10_000;
const PBKDF2_MAX_ITERATIONS: u32 = 5_000_000;
const PBKDF2_SALT_CHARS: usize = 32;

/// Set-time floor only; verify never applies it, so imported shorter passwords keep working.
pub const MIN_PASSWORD_LEN: usize = 12;

static HASH_QUEUE: Mutex<()> = Mutex::const_new(());
static HASH_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static HASH_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);

#[must_use]
pub fn hashes_in_flight_high_water() -> usize {
    HASH_HIGH_WATER.load(Ordering::SeqCst)
}

pub fn reset_hashes_in_flight_high_water() {
    HASH_HIGH_WATER.store(0, Ordering::SeqCst);
}

struct HashSlot {
    _guard: MutexGuard<'static, ()>,
}

impl HashSlot {
    async fn acquire() -> Self {
        let guard = HASH_QUEUE.lock().await;
        let now = HASH_IN_FLIGHT
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        HASH_HIGH_WATER.fetch_max(now, Ordering::SeqCst);
        Self { _guard: guard }
    }
}

impl Drop for HashSlot {
    fn drop(&mut self) {
        HASH_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Argon2id,
    FrigatePbkdf2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    Matched(Scheme),
    Mismatch,
    Unusable,
}

#[derive(Debug)]
pub enum HashError {
    PasswordTooShort,
    RandomSource,
    HashFunction,
}

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PasswordTooShort => {
                write!(f, "password shorter than {MIN_PASSWORD_LEN} characters")
            }
            Self::RandomSource => write!(f, "salt generation failed"),
            Self::HashFunction => write!(f, "argon2 derivation failed"),
        }
    }
}

impl std::error::Error for HashError {}

/// Hash `password` for storage as an Argon2id PHC string.
/// # Errors
/// `PasswordTooShort` under the set-time floor; other variants are environmental.
pub async fn mint(password: &str) -> Result<String, HashError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(HashError::PasswordTooShort);
    }
    derive_phc(password).await
}

/// Re-hash an already-accepted password (upgrade on login); the set-time minimum does not apply.
pub(crate) async fn rehash(password: &str) -> Result<String, HashError> {
    derive_phc(password).await
}

async fn derive_phc(password: &str) -> Result<String, HashError> {
    let _slot = HashSlot::acquire().await;
    let mut salt = [0u8; SALT_BYTES];
    aws_lc_rs::rand::fill(&mut salt).map_err(|_| HashError::RandomSource)?;
    let ctx = argon2_context(ARGON2_M_KIB, ARGON2_T, ARGON2_P).ok_or(HashError::HashFunction)?;
    let mut digest = [0u8; HASH_BYTES];
    ctx.hash_password_into(password.as_bytes(), &salt, &mut digest)
        .map_err(|_| HashError::HashFunction)?;
    Ok(format!(
        "$argon2id$v=19$m={ARGON2_M_KIB},t={ARGON2_T},p={ARGON2_P}${}${}",
        b64_encode(&salt, b'+', b'/'),
        b64_encode(&digest, b'+', b'/'),
    ))
}

/// Check `password` against a stored `$argon2id$...` or Frigate `pbkdf2_sha256$...` string.
/// A stored string outside those shapes, or with costs outside the stored bounds, answers `Unusable`.
pub async fn verify(stored: &str, password: &str) -> Verification {
    let _slot = HashSlot::acquire().await;
    if let Some(rest) = stored.strip_prefix("$argon2id$") {
        return argon2_matches(rest, password);
    }
    if let Some(rest) = stored.strip_prefix(PBKDF2_PREFIX) {
        return pbkdf2_matches(rest, password);
    }
    Verification::Unusable
}

// A stored hash names its own cost, so verification caps what a stored string may ask
// for: at most 64 MiB, 10 passes, and 4 lanes, so no stored hash stalls the hash slot.
const STORED_M_KIB_MAX: u32 = 65_536;
const STORED_T_MAX: u32 = 10;
const STORED_P_MAX: u32 = 4;

fn argon2_context(m_kib: u32, t: u32, p: u32) -> Option<Argon2<'static>> {
    let params = Params::new(m_kib, t, p, Some(HASH_BYTES)).ok()?;
    Some(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

fn argon2_matches(rest: &str, password: &str) -> Verification {
    let fields = rest.split('$').collect::<Vec<_>>();
    let [version, costs, salt, hash] = fields.as_slice() else {
        return Verification::Unusable;
    };
    if *version != "v=19" {
        return Verification::Unusable;
    }
    let Some((m, t, p)) = parse_costs(costs) else {
        return Verification::Unusable;
    };
    if m > STORED_M_KIB_MAX || t > STORED_T_MAX || p > STORED_P_MAX {
        return Verification::Unusable;
    }
    let (Some(salt), Some(expected)) = (
        b64_decode(salt, b'+', b'/'),
        b64_decode(hash, b'+', b'/').filter(|d| d.len() == HASH_BYTES),
    ) else {
        return Verification::Unusable;
    };
    let Some(ctx) = argon2_context(m, t, p) else {
        return Verification::Unusable;
    };
    let mut derived = [0u8; HASH_BYTES];
    if ctx
        .hash_password_into(password.as_bytes(), &salt, &mut derived)
        .is_err()
    {
        return Verification::Unusable;
    }
    aws_lc_rs::constant_time::verify_slices_are_equal(&derived, &expected)
        .map_or(Verification::Mismatch, |()| {
            Verification::Matched(Scheme::Argon2id)
        })
}

fn parse_costs(costs: &str) -> Option<(u32, u32, u32)> {
    let mut fields = costs.split(',');
    let m = fields.next()?.strip_prefix("m=")?.parse().ok()?;
    let t = fields.next()?.strip_prefix("t=")?.parse().ok()?;
    let p = fields.next()?.strip_prefix("p=")?.parse().ok()?;
    fields.next().is_none().then_some((m, t, p))
}

fn pbkdf2_matches(rest: &str, password: &str) -> Verification {
    let fields = rest.splitn(4, '$').collect::<Vec<_>>();
    let [iterations, salt, digest] = fields.as_slice() else {
        return Verification::Unusable;
    };
    let Some(iterations) = iterations
        .parse::<NonZeroU32>()
        .ok()
        .filter(|i| (PBKDF2_MIN_ITERATIONS..=PBKDF2_MAX_ITERATIONS).contains(&i.get()))
    else {
        return Verification::Unusable;
    };
    if salt.len() != PBKDF2_SALT_CHARS || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Verification::Unusable;
    }
    let Some(expected) = b64_decode(digest, b'+', b'/').filter(|d| d.len() == HASH_BYTES) else {
        return Verification::Unusable;
    };
    aws_lc_rs::pbkdf2::verify(
        aws_lc_rs::pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt.as_bytes(),
        password.as_bytes(),
        &expected,
    )
    .map_or(Verification::Mismatch, |()| {
        Verification::Matched(Scheme::FrigatePbkdf2)
    })
}

/// alphabet byte for a masked six-bit group; `sixty_two` and `sixty_three` are the tail
const fn six_bit_char(value: u8, sixty_two: u8, sixty_three: u8) -> u8 {
    match value {
        0..=25 => b'A'.saturating_add(value),
        26..=51 => b'a'.saturating_add(value.saturating_sub(26)),
        52..=61 => b'0'.saturating_add(value.saturating_sub(52)),
        62 => sixty_two,
        _ => sixty_three,
    }
}

/// The six-bit group a character stands for, or `None` when the alphabet has no such character.
pub(super) const fn b64_value(byte: u8, sixty_two: u8, sixty_three: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte.saturating_sub(b'A')),
        b'a'..=b'z' => Some(byte.saturating_sub(b'a').saturating_add(26)),
        b'0'..=b'9' => Some(byte.saturating_sub(b'0').saturating_add(52)),
        _ if byte == sixty_two => Some(62),
        _ if byte == sixty_three => Some(63),
        _ => None,
    }
}

pub(super) fn b64_encode(bytes: &[u8], sixty_two: u8, sixty_three: u8) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    for chunk in bytes.chunks(3) {
        let mut padded = [0u8; 3];
        let (head, _) = padded.split_at_mut(chunk.len());
        head.copy_from_slice(chunk);
        let [first, second, third] = padded;
        let quads = [
            first >> 2,
            ((first << 4) & 63) | (second >> 4),
            ((second << 2) & 63) | (third >> 6),
            third & 63,
        ];
        for value in quads.into_iter().take(chunk.len().saturating_add(1)) {
            out.push(char::from(six_bit_char(value, sixty_two, sixty_three)));
        }
    }
    out
}

pub(super) fn b64_decode(text: &str, sixty_two: u8, sixty_three: u8) -> Option<Vec<u8>> {
    let mut body = text.as_bytes();
    let pads = body.iter().rev().take_while(|&&c| c == b'=').count();
    if pads > 2 {
        return None;
    }
    body = body.split_at(body.len().saturating_sub(pads)).0;
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((body.len() / 4).saturating_mul(3));
    let mut bits: u32 = 0;
    let mut held = 0u32;
    for &c in body {
        bits = (bits << 6) | u32::from(b64_value(c, sixty_two, sixty_three)?);
        held = held.saturating_add(6);
        if held >= 8 {
            held = held.saturating_sub(8);
            out.push(u8::try_from((bits >> held) & 0xFF).ok()?);
        }
    }
    // Reject non-canonical tails: an encoding of unused non-zero bits decodes to bytes no canonical encoder produced.
    ((bits >> held) << held == bits).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: &str = "0123456789abcdef0123456789abcdef";
    const VECTOR_DEFAULT: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";
    const VECTOR_100K: &str = "pbkdf2_sha256$100000$0123456789abcdef0123456789abcdef$aaJvxLFiTNKezCskRKqHYlFXXGXetK+e/72erb1BlcY=";
    const VECTOR_BOUND: &str = "pbkdf2_sha256$10000$0123456789abcdef0123456789abcdef$0jUHdVINY7AMK6tf+BR+J+WHUz+OMcUz5PNSyiezd9Y=";
    const VECTOR_SHORT_PW: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$FVFmR3FaH0IZpy4q1N8NOzRz/SLAmXc0QJiVq9HRkDg=";
    const PASSWORD: &str = "correct horse battery staple";

    fn frigate_vector(iterations: u32) -> String {
        format!("pbkdf2_sha256${iterations}${SALT}$junk")
    }

    #[tokio::test]
    async fn stored_argon2_costs_beyond_the_stored_bounds_are_unusable() {
        let b64 = "AAAAAAAAAAAAAAAAAAAAAA==";
        let hash = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        for costs in [
            "m=65537,t=2,p=1",
            "m=19456,t=11,p=1",
            "m=19456,t=2,p=5",
            "m=4294967295,t=4294967295,p=4294967295",
        ] {
            let stored = format!("$argon2id$v=19${costs}${b64}${hash}");
            assert_eq!(
                verify(&stored, PASSWORD).await,
                Verification::Unusable,
                "{costs} must be refused without hashing or panicking"
            );
        }
    }

    #[tokio::test]
    async fn hash_params_and_length() {
        let minted = mint(PASSWORD).await.expect("mint");
        assert!(
            minted.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{minted}"
        );
        assert_eq!(
            verify(&minted, PASSWORD).await,
            Verification::Matched(Scheme::Argon2id)
        );
        assert_ne!(
            verify(&minted, "wrong horse battery staple").await,
            Verification::Matched(Scheme::Argon2id)
        );

        assert!(
            VECTOR_DEFAULT
                .split('$')
                .next_back()
                .is_some_and(|b| b.ends_with('=')),
            "Frigate base64 carries padding"
        );
        for vector in [VECTOR_DEFAULT, VECTOR_100K, VECTOR_BOUND] {
            assert_eq!(
                verify(vector, PASSWORD).await,
                Verification::Matched(Scheme::FrigatePbkdf2),
                "{vector}"
            );
        }
        assert_eq!(
            verify(VECTOR_DEFAULT, "wrong").await,
            Verification::Mismatch
        );
        assert_eq!(
            verify(
                &VECTOR_DEFAULT.replacen("$600000$", "$600001$", 1),
                PASSWORD
            )
            .await,
            Verification::Mismatch,
            "the stored count is recomputed, not a constant"
        );

        assert_eq!(
            verify(&frigate_vector(9_999), PASSWORD).await,
            Verification::Unusable
        );
        assert_eq!(
            verify(&frigate_vector(5_000_001), PASSWORD).await,
            Verification::Unusable
        );
        assert_eq!(
            verify("pbkdf2_sha256$600000$0123456789abcdef0123456789abcde$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=", PASSWORD).await,
            Verification::Unusable
        );
        assert_eq!(
            verify("bcrypt$whatever", PASSWORD).await,
            Verification::Unusable
        );

        assert_eq!(
            verify(VECTOR_SHORT_PW, "shortone").await,
            Verification::Matched(Scheme::FrigatePbkdf2)
        );
        assert!(matches!(
            mint("shortone").await,
            Err(HashError::PasswordTooShort)
        ));
        assert!(mint("exactly twelve").await.is_ok());
        assert!(matches!(
            mint("eleven chrs").await,
            Err(HashError::PasswordTooShort)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn at_most_one_hash_in_flight() {
        reset_hashes_in_flight_high_water();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                tokio::spawn(async {
                    let mut results = Vec::new();
                    for _ in 0..2 {
                        results.push(verify(VECTOR_BOUND, PASSWORD).await);
                    }
                    results
                })
            })
            .collect();
        for task in tasks {
            let results = task.await.expect("task");
            assert!(
                results
                    .iter()
                    .all(|v| *v == Verification::Matched(Scheme::FrigatePbkdf2))
            );
        }
        assert_eq!(hashes_in_flight_high_water(), 1);
    }

    #[tokio::test]
    async fn wrong_digests_are_refused_without_early_return() {
        let minted = mint(PASSWORD).await.expect("mint");
        assert_eq!(
            verify(&minted, PASSWORD).await,
            Verification::Matched(Scheme::Argon2id)
        );
        assert_eq!(
            verify(&minted, "wrong horse battery staple").await,
            Verification::Mismatch,
            "equal-length wrong argon2id digest: refused as a whole, no partial-match signal"
        );
        let (head, _) = minted.rsplit_once('$').expect("phc digest field");
        let short = format!("{head}${}", b64_encode(&[7u8; 24], b'+', b'/'));
        assert_eq!(
            verify(&short, PASSWORD).await,
            Verification::Unusable,
            "different-length argon2id digest: refused by shape"
        );
        assert_eq!(
            verify(VECTOR_DEFAULT, "wrong horse battery staple").await,
            Verification::Mismatch,
            "equal-length wrong pbkdf2 digest: refused as a whole"
        );
        let short = format!(
            "pbkdf2_sha256$600000${SALT}${}",
            b64_encode(&[7u8; 24], b'+', b'/')
        );
        assert_eq!(
            verify(&short, PASSWORD).await,
            Verification::Unusable,
            "different-length pbkdf2 digest: refused by shape"
        );
    }

    #[tokio::test]
    async fn pbkdf2_count_bound_refuses_out_of_range_counts() {
        const VALID_DIGEST: &str = "aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";
        let vector = |count: u32| format!("pbkdf2_sha256${count}${SALT}${VALID_DIGEST}");
        for too_low in [0, 1, 9_999] {
            assert_eq!(
                verify(&vector(too_low), PASSWORD).await,
                Verification::Unusable,
                "{too_low} is below the floor"
            );
        }
        for too_high in [5_000_001, 4_000_000_000, u32::MAX] {
            assert_eq!(
                verify(&vector(too_high), PASSWORD).await,
                Verification::Unusable,
                "{too_high} is above the ceiling"
            );
        }
        assert_eq!(
            verify(&vector(10_000), PASSWORD).await,
            Verification::Mismatch,
            "10000 is inside the bound and recomputes"
        );
        assert_eq!(
            verify(&vector(5_000_000), PASSWORD).await,
            Verification::Mismatch,
            "5000000 is inside the bound and recomputes"
        );
    }

    #[test]
    fn base64_round_trips_padded_and_unpadded() {
        let bytes: Vec<u8> = (0..=255u8).take(64).collect();
        let encoded = b64_encode(&bytes, b'+', b'/');
        assert!(!encoded.contains('='));
        let unpadded = b64_decode(&encoded, b'+', b'/').expect("unpadded decode");
        assert_eq!(unpadded, bytes);
        let padded = format!("{encoded}{}", "=".repeat((4 - encoded.len() % 4) % 4));
        let with_pads = b64_decode(&padded, b'+', b'/').expect("padded decode");
        assert_eq!(with_pads, bytes);
        assert!(b64_decode("a", b'+', b'/').is_none());
        assert!(b64_decode("YQ==", b'+', b'/').is_some());
        assert!(b64_decode("Y!==", b'+', b'/').is_none());
        assert_eq!(b64_decode("", b'+', b'/').expect("empty"), Vec::<u8>::new());
    }

    #[test]
    fn base64_decode_refuses_truncated_pads_and_foreign_characters() {
        for text in ["a", "abcde", "A===", "====", "-", "+_"] {
            let refused = b64_decode(text, b'+', b'/').is_none();
            assert!(refused, "{text} must be refused");
        }
    }

    #[test]
    fn base64_tail_bits_must_be_canonical() {
        for (sixty_two, sixty_three) in [(b'+', b'/'), (b'-', b'_')] {
            assert_eq!(b64_decode("AA", sixty_two, sixty_three), Some(vec![0]));
            assert_eq!(b64_decode("ABA", sixty_two, sixty_three), Some(vec![0, 16]));
            assert!(b64_decode("AB", sixty_two, sixty_three).is_none());
            assert!(b64_decode("ABB", sixty_two, sixty_three).is_none());
        }
    }
}
