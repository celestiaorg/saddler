//! PKCE helpers the browser sign-ins share.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

/// 32 random bytes, base64url.
pub(crate) fn random_secret() -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| e.to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

/// A PKCE verifier and its S256 challenge.
pub(crate) fn pkce() -> Result<(String, String), String> {
    let verifier = random_secret()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}
