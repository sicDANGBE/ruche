//! Second facteur : vecteurs de la RFC 6238, réutilisation, blocage, invitation.

use ruche_debug::mfa::{self, INVITATION_TTL, LOCK, MfaError, MfaState};
use ruche_debug::totp::{otpauth, totp};

const SECRET: &[u8] = b"12345678901234567890";
const T: u64 = 1_800_000_000;

fn code(t: u64) -> String {
    format!("{:06}", totp(SECRET, t))
}

fn enrolled() -> MfaState {
    MfaState {
        secret: Some(vec![1]),
        ..MfaState::default()
    }
}

#[test]
fn rfc6238_vectors() {
    for (t, want) in [
        (59, 287_082),
        (1_111_111_109, 81_804),
        (1_234_567_890, 5_924),
        (2_000_000_000, 279_037),
    ] {
        assert_eq!(totp(SECRET, t), want, "t={t}");
    }
}

#[test]
fn code_not_reusable() {
    let mut s = enrolled();
    assert_eq!(mfa::check(&mut s, SECRET, &code(T), T), Ok(()));
    assert!(
        mfa::check(&mut s, SECRET, &code(T), T).is_err(),
        "même code"
    );
    // Un code plus ancien que le dernier accepté est refusé aussi.
    assert!(mfa::check(&mut s, SECRET, &code(T - 30), T).is_err());
    assert_eq!(mfa::check(&mut s, SECRET, &code(T + 30), T + 30), Ok(()));
}

#[test]
fn previous_and_next_step_accepted_only() {
    for (d, ok) in [
        (-60i64, false),
        (-30, true),
        (0, true),
        (30, true),
        (60, false),
    ] {
        let c = code(T.checked_add_signed(d).unwrap());
        let r = mfa::check(&mut enrolled(), SECRET, &c, T);
        assert_eq!(r.is_ok(), ok, "décalage {d}");
    }
}

#[test]
fn malformed_codes_are_refused_and_spaces_ignored() {
    for c in ["", "12345", "1234567", "abcdef", "+12345", "٠١٢٣٤٥"] {
        assert!(mfa::check(&mut enrolled(), SECRET, c, T).is_err(), "{c}");
    }
    let c = code(T);
    let spaced = format!(" {} {} ", &c[..3], &c[3..]);
    assert_eq!(mfa::check(&mut enrolled(), SECRET, &spaced, T), Ok(()));
}

#[test]
fn five_failures_lock_15_minutes() {
    let mut s = enrolled();
    for left in [4, 3, 2, 1] {
        let r = mfa::check(&mut s, SECRET, "", T);
        assert_eq!(r, Err(MfaError::Wrong { left }));
    }
    let until = T + LOCK;
    assert_eq!(LOCK, 900);
    let locked = Err(MfaError::Blocked { until });
    let r = mfa::check(&mut s, SECRET, "", T);
    assert_eq!(r, Err(MfaError::Wrong { left: 0 }));
    assert_eq!(
        mfa::check(&mut s, SECRET, &code(T), T),
        locked,
        "code juste"
    );
    let t = until - 1;
    assert_eq!(mfa::check(&mut s, SECRET, &code(t), t), locked);
    assert_eq!(mfa::check(&mut s, SECRET, &code(until), until), Ok(()));
    let r = mfa::check(&mut s, SECRET, "", until);
    assert_eq!(r, Err(MfaError::Wrong { left: 4 }), "compteur remis à zéro");
}

#[test]
fn invitation_single_use_and_expires() {
    let mut s = MfaState::default();
    assert_eq!(
        mfa::begin(&mut s, "X", T).unwrap_err(),
        MfaError::Invitation
    );
    let c = mfa::invite(&mut s, T).unwrap();
    assert_eq!(INVITATION_TTL, 86_400);
    let json = serde_json::to_string(&s).unwrap();
    assert!(!json.contains(&c), "seule l'empreinte est gardée");
    assert!(mfa::begin(&mut s.clone(), "AAAA", T).is_err());
    assert!(mfa::begin(&mut s.clone(), &c, T + INVITATION_TTL).is_err());
    // Recopiée à la main : casse et espaces sans importance.
    let typed = format!(" {} ", c.to_lowercase());
    let secret = mfa::begin(&mut s, &typed, T + INVITATION_TTL - 1).unwrap();
    assert_eq!(secret.len(), 20);
    assert_eq!(mfa::begin(&mut s, &c, T).unwrap_err(), MfaError::Invitation);
    let c2 = mfa::invite(&mut s, T).unwrap();
    assert_ne!(c, c2);
}

#[test]
fn enrolled_person_is_not_invited_again() {
    let r = mfa::invite(&mut enrolled(), T);
    assert_eq!(r.unwrap_err(), MfaError::AlreadyEnrolled);
}

#[test]
fn otpauth_address() {
    assert_eq!(
        otpauth("alice", SECRET),
        "otpauth://totp/Ruche:alice?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Ruche&algorithm=SHA1&digits=6&period=30"
    );
}
