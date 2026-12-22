//! JSON Web Tokens, read without verifying them.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;

/// The claims of a JWT, unverified; `None` for an opaque token.
pub(crate) fn claims(token: &str) -> Option<Value> {
    part(token, 1)
}

/// A JWT's header (0) or claims (1), unverified.
pub(crate) fn part(token: &str, part: usize) -> Option<Value> {
    let seg = token.split('.').nth(part)?;
    let raw = URL_SAFE_NO_PAD.decode(seg.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// An unsigned JWT of `claims`. The signature is a placeholder: parsers want
/// three non-empty parts.
#[cfg(all(feature = "remote-auth", any(feature = "codex", feature = "chatgpt")))]
pub(crate) fn unsigned(claims: &Value) -> String {
    let b64 = |v: &[u8]| URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.{}",
        b64(br#"{"alg":"none","typ":"JWT"}"#),
        b64(claims.to_string().as_bytes()),
        b64(b"standin"),
    )
}
