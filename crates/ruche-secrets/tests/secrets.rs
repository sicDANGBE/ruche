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

#[test]
fn labeled_seal_and_derived_keys() {
    let (master, _, _) = ruche_secrets::init_master().unwrap();
    let ns = new_namespace_key(&master).unwrap();
    let back = ruche_secrets::WrappedKey::from_bytes(&ns.to_bytes()).unwrap();
    assert_eq!(back, ns);
    let sealed = ruche_secrets::seal_labeled(&master, &ns, b"cle privee", "acme/cert/a").unwrap();
    assert!(!sealed.windows(10).any(|w| w == b"cle privee"));
    assert_eq!(
        &*ruche_secrets::open_labeled(&master, &ns, &sealed, "acme/cert/a").unwrap(),
        b"cle privee"
    );
    assert!(
        ruche_secrets::open_labeled(&master, &ns, &sealed, "acme/cert/b").is_err(),
        "étiquette liée"
    );
    let other = new_namespace_key(&master).unwrap();
    assert!(ruche_secrets::open_labeled(&master, &other, &sealed, "acme/cert/a").is_err());
    let k1 = ruche_secrets::derive_key(&master, &ns, "volume/pg/data").unwrap();
    let k2 = ruche_secrets::derive_key(&master, &back, "volume/pg/data").unwrap();
    let k3 = ruche_secrets::derive_key(&master, &ns, "volume/pg/wal").unwrap();
    assert_eq!(*k1, *k2, "stable");
    assert_ne!(*k1, *k3);
    assert!(ruche_secrets::WrappedKey::from_bytes(&[0; 10]).is_err());
}

#[test]
fn rewrap_changes_the_master_but_not_what_it_protects() {
    let (old, old_shares, _) = init_master().unwrap();
    let (new, new_shares, _) = init_master().unwrap();
    let before = new_namespace_key(&old).unwrap();
    let sealed = seal(&old, &before, b"x", &key("a/x")).unwrap();
    let volume = ruche_secrets::derive_key(&old, &before, "volume/pg").unwrap();

    let after = ruche_secrets::rewrap(&old, &new, &before).unwrap();
    assert_eq!(&open(&new, &after, &sealed, &key("a/x")).unwrap()[..], b"x");
    let same = ruche_secrets::derive_key(&new, &after, "volume/pg").unwrap();
    assert_eq!(*volume, *same, "les volumes gardent leur clé");
    assert!(!ruche_secrets::opens(&old, &after));
    assert!(ruche_secrets::rewrap(&new, &old, &before).is_err());

    use ruche_secrets::unlock_wrapped;
    assert!(unlock_wrapped(&new_shares[..2], &after).is_ok());
    assert!(unlock_wrapped(&old_shares[..2], &after).is_err());
    assert!(unlock_wrapped(&old_shares, &after).is_err());
    let mixed = [old_shares[0].clone(), new_shares[1].clone()];
    assert!(unlock_wrapped(&mixed, &after).is_err());
}

#[test]
fn check_is_replaced_in_one_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("master.check");
    let (_, _, a) = init_master().unwrap();
    let (_, _, b) = init_master().unwrap();
    a.save(&path).unwrap();
    // Reste d'une écriture coupée.
    std::fs::write(path.with_extension("neuf"), "x").unwrap();
    b.save(&path).unwrap();
    assert_eq!(ruche_secrets::MasterCheck::load(&path).unwrap(), b);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// Une clé de projet passe de la clé maître à la clé de copie, puis à une autre
/// clé maître, sans rien perdre.
#[test]
fn copy_key_carries_project_keys_across_a_rekey() {
    use ruche_secrets::{cle_de_copie, opens, rewrap};
    let (old, _, _) = init_master().unwrap();
    let (new, _, _) = init_master().unwrap();
    let copie = new_namespace_key(&old).unwrap();
    let projet = new_namespace_key(&old).unwrap();
    let sealed = seal(&old, &projet, b"x", &key("a/x")).unwrap();

    let dans_la_copie = rewrap(&old, &cle_de_copie(&old, &copie).unwrap(), &projet).unwrap();
    assert!(!opens(&old, &dans_la_copie), "les anciennes parts seules");

    let copie = rewrap(&old, &new, &copie).unwrap();
    let cle = cle_de_copie(&new, &copie).unwrap();
    let rendue = rewrap(&cle, &new, &dans_la_copie).unwrap();
    assert_eq!(
        &open(&new, &rendue, &sealed, &key("a/x")).unwrap()[..],
        b"x"
    );
    assert!(cle_de_copie(&old, &copie).is_err());
    let autre = new_namespace_key(&new).unwrap();
    let autre = cle_de_copie(&new, &autre).unwrap();
    assert!(!opens(&autre, &dans_la_copie), "une clé par machine");
}
