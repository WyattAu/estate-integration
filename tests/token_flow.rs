#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]
//! Coverage suite — `token_flow`: tokenkit 1.0.1.
//!
//! The bearer-token workflow the estate's HTTP seams speak:
//!
//! 1. **Mint** — `encode_standard` signs a claims set (HS256); the
//!    refresh variant mints the paired refresh token;
//! 2. **Transport** — `extract_bearer_token` recovers the token from
//!    an `Authorization` header;
//! 3. **Validate** — the round trip returns the claims; a tampered
//!    signature, a wrong-key validator, and an expired token are all
//!    rejected.

use chrono::{Duration as ChronoDuration, Utc};
use tokenkit::claims::StandardClaims;
use tokenkit::extractors::extract_bearer_token;
use tokenkit::service::{JwtAlgorithm, JwtConfig, JwtService};

fn claims(sub: &str, ttl_seconds: i64) -> StandardClaims {
    let now = Utc::now();
    StandardClaims {
        sub: Some(sub.to_string()),
        iss: Some("estate-issuer".to_string()),
        aud: Some("estate-audience".to_string()),
        exp: Some(now + ChronoDuration::seconds(ttl_seconds)),
        iat: Some(now),
        ..StandardClaims::default()
    }
}

fn hs256_service(secret: &str) -> JwtService {
    JwtService::new(JwtConfig {
        algorithm: JwtAlgorithm::HS256,
        secret: secret.to_string(),
        issuer: Some("estate-issuer".to_string()),
        audiences: vec!["estate-audience".to_string()],
        ..JwtConfig::default()
    })
}

#[test]
fn mint_validate_round_trip() {
    let service = hs256_service("estate-signing-secret-32-chars-ok");
    let token = service
        .encode_standard(claims("user-42", 3600))
        .expect("mint succeeds");

    let validated = service.validate(&token).expect("own signature validates");
    assert_eq!(validated.sub.as_deref(), Some("user-42"));
    assert_eq!(validated.iss.as_deref(), Some("estate-issuer"));
    assert_eq!(validated.aud.as_deref(), Some("estate-audience"));
    assert!(validated.exp.is_some(), "expiry survives the round trip");
    assert!(validated.jti.is_some(), "the mint assigns a jti");
}

#[test]
fn bearer_header_extraction() {
    let service = hs256_service("estate-signing-secret-32-chars-ok");
    let token = service
        .encode_standard(claims("user-42", 3600))
        .expect("mint succeeds");

    let extracted =
        extract_bearer_token(&format!("Bearer {token}")).expect("bearer scheme extracts");
    assert_eq!(extracted, token, "extraction recovers the exact token");
    assert!(
        extract_bearer_token("Basic dXNlcjpwYXNz").is_none(),
        "non-bearer schemes extract to None"
    );
}

#[test]
fn tampered_signature_is_rejected() {
    let service = hs256_service("estate-signing-secret-32-chars-ok");
    let mut token = service
        .encode_standard(claims("user-42", 3600))
        .expect("mint succeeds");

    // Flip the final signature character: same length, different bytes.
    let last = token.pop().expect("non-empty token");
    token.push(if last == 'A' { 'B' } else { 'A' });

    assert!(
        service.validate(&token).is_err(),
        "a flipped signature bit must not validate"
    );
}

#[test]
fn wrong_key_validator_rejects() {
    let mint = hs256_service("estate-signing-secret-32-chars-ok");
    let check = hs256_service("a-different-secret-entirely-32-ch");

    let token = mint.encode_standard(claims("user-42", 3600)).expect("mint");
    assert!(
        check.validate(&token).is_err(),
        "a validator with a different secret rejects the token"
    );
}

#[test]
fn expired_token_is_rejected() {
    let service = hs256_service("estate-signing-secret-32-chars-ok");
    let token = service
        .encode_standard(claims("user-42", -3600))
        .expect("minting an already-expired token succeeds");

    assert!(
        service.validate(&token).is_err(),
        "an hour-stale token is beyond any default leeway"
    );
}

#[test]
fn refresh_tokens_pair_with_access_tokens() {
    let service = hs256_service("estate-signing-secret-32-chars-ok");

    let access = service
        .encode_standard(claims("user-42", 3600))
        .expect("access mint");
    let refresh = service
        .encode_refresh_standard(claims("user-42", 86_400))
        .expect("refresh mint");

    assert_ne!(access, refresh, "the two token kinds differ");
    service.validate(&access).expect("access validates");
    service.validate(&refresh).expect("refresh validates");
}
