//! Clés de traçage : durée, instance, usage unique, falsification.

use data_encoding::BASE64URL_NOPAD;
use ruche_debug::cle::{Authority, Claims, KEY_TTL, KeyError, KeyRegistry, sign, verify};

const T: u64 = 1_800_000_000;

fn claims() -> Claims {
    Claims::new(
        "alice".parse().unwrap(),
        "a/x".parse().unwrap(),
        "web".parse().unwrap(),
        "web-1".into(),
        "bob".into(),
        T,
    )
    .unwrap()
}

fn authority() -> Authority {
    Authority::from_seed(&*Authority::new_seed().unwrap()).unwrap()
}

#[test]
fn valid_for_15_minutes() {
    assert_eq!(KEY_TTL, 900);
    let a = authority();
    let k = sign(&a, &claims());
    assert!(k.starts_with("RUCHET1."));
    assert_eq!(verify(&a.public(), &k, "web-1", T), Ok(claims_like(&k)));
    assert!(verify(&a.public(), &k, "web-1", T + 899).is_ok());
    let e = verify(&a.public(), &k, "web-1", T + 900);
    assert_eq!(e, Err(KeyError::Expired));
    assert_eq!(
        verify(&a.public(), &k, "web-1", T - 1),
        Err(KeyError::NotYet)
    );
}

fn claims_like(k: &str) -> Claims {
    let body = k.split('.').nth(1).unwrap();
    serde_json::from_slice(&BASE64URL_NOPAD.decode(body.as_bytes()).unwrap()).unwrap()
}

#[test]
fn bound_to_instance() {
    let a = authority();
    let k = sign(&a, &claims());
    let e = verify(&a.public(), &k, "web-2", T);
    assert_eq!(e, Err(KeyError::OtherInstance));
}

#[test]
fn tampered_claims_refused() {
    let a = authority();
    let k = sign(&a, &claims());
    let parts: Vec<&str> = k.split('.').collect();
    let mut c = claims_like(&k);
    c.expires += 3600;
    let body = BASE64URL_NOPAD.encode(&serde_json::to_vec(&c).unwrap());
    let forged = format!("{}.{}.{}", parts[0], body, parts[2]);
    for bad in [
        forged.as_str(),
        "",
        "RUCHET1",
        "RUCHET1..",
        "RUCHET1.a.b",
        &k[..k.len() - 1],
    ] {
        let e = verify(&a.public(), bad, "web-1", T);
        assert_eq!(e, Err(KeyError::Invalid), "{bad}");
    }
}

#[test]
fn other_namespace_authority_refused() {
    let k = sign(&authority(), &claims());
    let e = verify(&authority().public(), &k, "web-1", T);
    assert_eq!(e, Err(KeyError::Invalid));
}

#[test]
fn single_use() {
    let mut r = KeyRegistry::default();
    let c = claims();
    // Inconnue : émise avant un redémarrage du démon.
    assert_eq!(r.redeem(&c, T), Err(KeyError::Unknown));
    r.issued(&c, T);
    assert_eq!(r.redeem(&c, T), Ok(()));
    assert_eq!(r.redeem(&c, T), Err(KeyError::Used));
}

#[test]
fn revoked_key_refused_and_expired_ones_forgotten() {
    let mut r = KeyRegistry::default();
    let (c, d) = (claims(), claims());
    assert_ne!(c.id, d.id);
    r.issued(&c, T);
    r.issued(&d, T);
    assert_eq!(r.revoke(|k| k.id == c.id), 1);
    assert_eq!(r.redeem(&c, T), Err(KeyError::Revoked));
    assert_eq!(r.redeem(&d, T), Ok(()));
    r.issued(&claims(), T + 900);
    assert_eq!(r.len(), 1, "les clés mortes ne s'accumulent pas");
}

#[test]
fn seed_and_key_are_not_printed() {
    let seed = Authority::new_seed().unwrap();
    let a = Authority::from_seed(&*seed).unwrap();
    assert_eq!(a.public(), Authority::from_seed(&*seed).unwrap().public());
    assert_eq!(format!("{a:?}"), "Authority(***)");
}
