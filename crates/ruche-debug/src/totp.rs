//! Codes à usage unique fondés sur l'heure (RFC 6238) : HMAC-SHA1, 30 s,
//! 6 chiffres, seul réglage que toutes les applications reconnaissent.

use data_encoding::BASE32_NOPAD;
use ring::hmac;

/// Durée d'un pas, en secondes.
pub const STEP: u64 = 30;

/// Code valable à l'instant `unix` (secondes).
pub fn totp(secret: &[u8], unix: u64) -> u32 {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let tag = hmac::sign(&key, &(unix / STEP).to_be_bytes());
    let mac = tag.as_ref();
    let at = usize::from(mac[mac.len() - 1] & 0x0f);
    let word = u32::from_be_bytes([mac[at], mac[at + 1], mac[at + 2], mac[at + 3]]);
    (word & 0x7fff_ffff) % 1_000_000
}

/// Secret tel qu'on le saisit dans une application.
pub fn base32(secret: &[u8]) -> String {
    BASE32_NOPAD.encode(secret)
}

/// Adresse à donner à une application d'authentification.
pub fn otpauth(person: &str, secret: &[u8]) -> String {
    format!(
        "otpauth://totp/Ruche:{person}?secret={}&issuer=Ruche&algorithm=SHA1&digits=6&period={STEP}",
        base32(secret)
    )
}
