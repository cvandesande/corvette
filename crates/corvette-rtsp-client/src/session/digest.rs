//! Client-side RFC 2617 Digest auth, unqualified form only: every camera tested (Reolink hardware and the mock built to match it) issues no `qop`, so a `qop` challenge is rejected rather than computed against an unvalidated algorithm.

use super::hex_encode;
use md5::{Digest as _, Md5};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Challenge {
    pub realm: String,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChallengeError {
    NotDigest,
    MissingField(&'static str),
    UnsupportedQop,
}

impl std::fmt::Display for ChallengeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDigest => write!(f, "WWW-Authenticate challenge is not a Digest challenge"),
            Self::MissingField(field) => {
                write!(f, "Digest challenge is missing required field '{field}'")
            }
            Self::UnsupportedQop => {
                write!(f, "Digest challenge declares qop, which is not supported")
            }
        }
    }
}

impl std::error::Error for ChallengeError {}

pub(super) fn parse_challenge(header_value: &str) -> Result<Challenge, ChallengeError> {
    let rest = header_value
        .trim()
        .strip_prefix("Digest ")
        .ok_or(ChallengeError::NotDigest)?;

    let mut realm = None;
    let mut nonce = None;
    let mut has_qop = false;

    for field in rest.split(',') {
        let Some((key, value)) = field.trim().split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "realm" => realm = Some(value.to_string()),
            "nonce" => nonce = Some(value.to_string()),
            "qop" => has_qop = true,
            _ => {}
        }
    }

    if has_qop {
        return Err(ChallengeError::UnsupportedQop);
    }

    Ok(Challenge {
        realm: realm.ok_or(ChallengeError::MissingField("realm"))?,
        nonce: nonce.ok_or(ChallengeError::MissingField("nonce"))?,
    })
}

/// Camera credentials plus the challenge most recently accepted on this connection.
///
/// `Debug` deliberately redacts `password`.
#[derive(Clone)]
pub(super) struct DigestAuth {
    username: String,
    password: String,
    challenge: Challenge,
}

impl std::fmt::Debug for DigestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestAuth")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("challenge", &self.challenge)
            .finish()
    }
}

impl DigestAuth {
    pub(super) const fn new(username: String, password: String, challenge: Challenge) -> Self {
        Self {
            username,
            password,
            challenge,
        }
    }

    pub(super) fn set_challenge(&mut self, challenge: Challenge) {
        self.challenge = challenge;
    }

    pub(super) fn authorization_header(&self, method: &str, uri: &str) -> String {
        let ha1 = hex_md5(format!(
            "{}:{}:{}",
            self.username, self.challenge.realm, self.password
        ));
        let ha2 = hex_md5(format!("{method}:{uri}"));
        let response = hex_md5(format!("{ha1}:{}:{ha2}", self.challenge.nonce));

        format!(
            r#"Digest username="{}", realm="{}", nonce="{}", uri="{}", response="{}""#,
            self.username, self.challenge.realm, self.challenge.nonce, uri, response
        )
    }
}

fn hex_md5(input: impl AsRef<[u8]>) -> String {
    hex_encode(&Md5::digest(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_realm_and_nonce_challenge() {
        let challenge =
            parse_challenge(r#"Digest realm="mock-camera", nonce="abc123""#).expect("parses");
        assert_eq!(challenge.realm, "mock-camera");
        assert_eq!(challenge.nonce, "abc123");
    }

    #[test]
    fn rejects_a_non_digest_scheme() {
        assert_eq!(
            parse_challenge("Basic realm=\"mock-camera\""),
            Err(ChallengeError::NotDigest)
        );
    }

    #[test]
    fn rejects_a_qop_challenge_rather_than_silently_mis_authenticating() {
        assert_eq!(
            parse_challenge(r#"Digest realm="r", nonce="n", qop="auth""#),
            Err(ChallengeError::UnsupportedQop)
        );
    }

    #[test]
    fn computes_the_documented_rfc_2617_response() {
        let auth = DigestAuth::new(
            "admin".to_string(),
            "test-password-not-real".to_string(),
            Challenge {
                realm: "mock-camera".to_string(),
                nonce: "noncevalue".to_string(),
            },
        );
        let header = auth.authorization_header("DESCRIBE", "rtsp://127.0.0.1/stream/");

        let ha1 = hex_md5("admin:mock-camera:test-password-not-real");
        let ha2 = hex_md5("DESCRIBE:rtsp://127.0.0.1/stream/");
        let expected_response = hex_md5(format!("{ha1}:noncevalue:{ha2}"));

        assert!(header.contains(&format!(r#"response="{expected_response}""#)));
    }

    #[test]
    fn digest_auth_debug_never_prints_the_plaintext_password() {
        let auth = DigestAuth::new(
            "admin".to_string(),
            "test-password-not-real".to_string(),
            Challenge {
                realm: "mock-camera".to_string(),
                nonce: "noncevalue".to_string(),
            },
        );
        let debug = format!("{auth:?}");
        assert!(debug.contains("admin"));
        assert!(
            !debug.contains("test-password-not-real"),
            "Debug output must redact the password: {debug}"
        );
    }
}
