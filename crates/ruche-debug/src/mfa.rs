//! Second facteur d'une personne : invitation, enrôlement, vérification.
//!
//! Ces fonctions modifient l'état en mémoire ; l'appelant doit l'enregistrer
//! avant de répondre, sinon un code pourrait servir deux fois.

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use ring::digest;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::totp::{STEP, totp};

/// Échecs consécutifs avant blocage.
const FAILURES_MAX: u32 = 5;
/// Durée du blocage, en secondes.
pub const LOCK: u64 = 15 * 60;
/// Durée de vie d'une invitation, en secondes.
pub const INVITATION_TTL: u64 = 24 * 3600;

/// Refus du second facteur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MfaError {
    /// Invitation absente, fausse, déjà utilisée ou expirée.
    #[error("invitation inconnue, déjà utilisée ou expirée")]
    Invitation,
    /// Second facteur déjà en place.
    #[error("cette personne a déjà un second facteur")]
    AlreadyEnrolled,
    /// Pas de second facteur.
    #[error("aucun second facteur enregistré")]
    NotEnrolled,
    /// Code faux, trop vieux ou déjà utilisé.
    #[error("code refusé : faux, expiré ou déjà utilisé ({left} essai(s) avant blocage)")]
    Wrong {
        /// Essais restants.
        left: u32,
    },
    /// Trop d'échecs.
    #[error("trop de codes faux : second facteur bloqué 15 minutes")]
    Blocked {
        /// Fin du blocage (secondes Unix).
        until: u64,
    },
    /// Aléa système indisponible.
    #[error("aléa système indisponible")]
    Random,
}

/// Invitation en attente ; le code lui-même n'est jamais gardé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invitation {
    /// SHA-256 du code.
    pub hash: String,
    /// Expiration (secondes Unix).
    pub expires: u64,
}

/// État du second facteur d'une personne, rangé dans l'état répliqué.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MfaState {
    /// Secret en service, scellé.
    pub secret: Option<Vec<u8>>,
    /// Secret remis mais pas encore confirmé par un premier code, scellé.
    pub pending: Option<Vec<u8>>,
    /// Invitation en attente.
    pub invitation: Option<Invitation>,
    /// Dernier pas accepté : aucun code de ce pas ou d'avant ne passe.
    pub last_step: u64,
    /// Échecs consécutifs.
    pub failures: u32,
    /// Bloqué jusqu'à (secondes Unix).
    pub locked_until: Option<u64>,
}

fn random<const N: usize>() -> Result<[u8; N], MfaError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| MfaError::Random)?;
    Ok(b)
}

fn invitation_hash(code: &str) -> String {
    let clean: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    HEXLOWER.encode(digest::digest(&digest::SHA256, clean.as_bytes()).as_ref())
}

/// Crée une invitation (elle remplace la précédente) et renvoie son code.
pub fn invite(state: &mut MfaState, now: u64) -> Result<String, MfaError> {
    if state.secret.is_some() {
        return Err(MfaError::AlreadyEnrolled);
    }
    let code = BASE32_NOPAD.encode(&random::<10>()?);
    state.invitation = Some(Invitation {
        hash: invitation_hash(&code),
        expires: now + INVITATION_TTL,
    });
    Ok(code)
}

/// Consomme l'invitation et tire un secret, à sceller dans `pending`.
pub fn begin(state: &mut MfaState, code: &str, now: u64) -> Result<Zeroizing<[u8; 20]>, MfaError> {
    let valid = state
        .invitation
        .as_ref()
        .is_some_and(|i| now < i.expires && i.hash == invitation_hash(code));
    if !valid {
        return Err(MfaError::Invitation);
    }
    let secret = Zeroizing::new(random::<20>()?);
    state.invitation = None;
    Ok(secret)
}

fn parse(code: &str) -> Option<u32> {
    let digits: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// Vérifie un code : pas courant, précédent ou suivant, jamais deux fois.
/// Cinq échecs de suite bloquent 15 minutes.
pub fn check(state: &mut MfaState, secret: &[u8], code: &str, unix: u64) -> Result<(), MfaError> {
    if let Some(until) = state.locked_until {
        if unix < until {
            return Err(MfaError::Blocked { until });
        }
        state.locked_until = None;
    }
    let given = parse(code);
    let current = unix / STEP;
    let mut found = None;
    // Les trois pas sont toujours calculés : le temps de réponse ne dit rien.
    for step in current.saturating_sub(1)..=current + 1 {
        let diff = totp(secret, step * STEP) ^ given.unwrap_or(u32::MAX);
        if diff == 0 && step > state.last_step {
            found = Some(step);
        }
    }
    if let Some(step) = found {
        state.last_step = step;
        state.failures = 0;
        return Ok(());
    }
    state.failures += 1;
    if state.failures >= FAILURES_MAX {
        state.failures = 0;
        state.locked_until = Some(unix + LOCK);
        return Err(MfaError::Wrong { left: 0 });
    }
    Err(MfaError::Wrong {
        left: FAILURES_MAX - state.failures,
    })
}
