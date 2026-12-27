//! The signature of a release, shared with `examples/release.rs`, which makes it.

use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub type Version = (u16, u16, u16);

pub fn parse_version(text: &str) -> Option<Version> {
    let mut parts = text.trim().split('.').map(|p| p.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim();
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Covers the version as well, so an old release cannot be passed off as a new one.
fn message(program: &[u8], version: &str) -> Vec<u8> {
    [b"glide release\n", version.as_bytes(), b"\n", &Sha256::digest(program)[..]].concat()
}

#[allow(dead_code)] // Only the release tool signs.
pub fn sign(program: &[u8], version: &str, key: &SigningKey) -> String {
    use ed25519_dalek::Signer;
    format!("{version}\n{}\n", hex(&key.sign(&message(program, version)).to_bytes()))
}

/// Checks the text of a signature file against a program. Returns the version it is signed as.
pub fn check(program: &[u8], signature: &[u8], public: &str) -> Result<Version, String> {
    let text = std::str::from_utf8(signature).map_err(|_| "unreadable signature")?;
    let (version, rest) = text.split_once('\n').ok_or("incomplete signature")?;
    let signature = Signature::from_bytes(&unhex(rest).ok_or("incomplete signature")?);
    let public = VerifyingKey::from_bytes(&unhex(public).ok_or("no public key built in")?).map_err(|e| e.to_string())?;
    public.verify_strict(&message(program, version), &signature).map_err(|_| "the signature does not match")?;
    parse_version(version).ok_or_else(|| "unreadable version".into())
}
