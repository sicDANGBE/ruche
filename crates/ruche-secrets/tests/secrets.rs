use ruche_config::{Kind, ObjectKey};
use ruche_secrets::{Share, init_master, new_namespace_key, open, seal, unlock};

fn key(ns: &str) -> ObjectKey {
    ObjectKey {
        kind: Kind::Secret,
        namespace: ns.parse().unwrap(),
        name: "pg".parse().unwrap(),
    }
}

#[test]
fn two_of_three_unlock() {
    let (master, shares, check) = init_master().unwrap();
    for (a, b) in [(0, 1), (0, 2), (1, 2), (2, 0)] {
        let k = unlock(&[shares[a].clone(), shares[b].clone()], &check).unwrap();
        assert!(k.same_as(&master));
    }
}

#[test]
fn one_share_fails() {
    let (_, shares, check) = init_master().unwrap();
    assert!(unlock(&[shares[0].clone()], &check).is_err());
}

#[test]
fn wrong_share_detected_by_check() {
    let (_, shares, check) = init_master().unwrap();
    let (_, other, _) = init_master().unwrap();
    let err = unlock(&[shares[0].clone(), other[1].clone()], &check).unwrap_err();
    assert!(err.to_string().contains("ne reconstituent pas"), "{err}");
}

#[test]
fn share_text_roundtrip_and_typo_detected() {
    let (_, shares, _) = init_master().unwrap();
    let text = shares[0].to_text();
    assert!(text.starts_with("RUCHE1-"));
    assert_eq!(Share::from_text(&text).unwrap(), shares[0]);
    assert_eq!(
        Share::from_text(&text.to_lowercase().replace('-', " ")).unwrap(),
        shares[0]
    );
    let mut chars: Vec<char> = text.chars().collect();
    let i = chars.len() - 3;
    chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
    let typo: String = chars.into_iter().collect();
    assert!(
        Share::from_text(&typo)
            .unwrap_err()
            .to_string()
            .contains("faute de frappe")
    );
}

#[test]
fn seal_open_roundtrip() {
    let (master, _, _) = init_master().unwrap();
    let ns = new_namespace_key(&master).unwrap();
    let sealed = seal(&master, &ns, b"mot de passe", &key("a/x")).unwrap();
    assert!(!sealed.ciphertext.windows(12).any(|w| w == b"mot de passe"));
    assert_eq!(
        &open(&master, &ns, &sealed, &key("a/x")).unwrap()[..],
        b"mot de passe"
    );
}

#[test]
fn aad_mismatch_fails() {
    let (master, _, _) = init_master().unwrap();
    let ns = new_namespace_key(&master).unwrap();
    let sealed = seal(&master, &ns, b"x", &key("a/x")).unwrap();
    assert!(open(&master, &ns, &sealed, &key("b/y")).is_err());
}

#[test]
fn other_master_cannot_open() {
    let (m1, _, _) = init_master().unwrap();
    let (m2, _, _) = init_master().unwrap();
    let ns = new_namespace_key(&m1).unwrap();
    let sealed = seal(&m1, &ns, b"x", &key("a/x")).unwrap();
    assert!(open(&m2, &ns, &sealed, &key("a/x")).is_err());
}

#[test]
fn master_key_never_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (master, _, check) = init_master().unwrap();
    check.save(&dir.path().join("master.check")).unwrap();
    let ns = new_namespace_key(&master).unwrap();
    std::fs::write(dir.path().join("ns.key"), ns.to_bytes()).unwrap();
    let raw = master.expose_for_test();
    for e in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(e.unwrap().path()).unwrap();
        assert!(!bytes.windows(32).any(|w| w == raw));
    }
    let loaded = ruche_secrets::MasterCheck::load(&dir.path().join("master.check")).unwrap();
    assert_eq!(loaded, check);
}

#[test]
fn master_key_debug_is_redacted() {
    let (master, _, _) = init_master().unwrap();
    assert_eq!(format!("{master:?}"), "MasterKey(***)");
}
