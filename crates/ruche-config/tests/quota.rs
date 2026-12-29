//! `[quota]` d'un namespace.
use std::path::Path;

use ruche_config::niveau::requis;
use ruche_config::{Diagnostic, NamespaceSpec, Object, Quota, load};
use ruche_core::Memory;

fn lire(nom: &str, parent: &str, suite: &str) -> Result<NamespaceSpec, Vec<Diagnostic>> {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"{parent}\"\n{suite}"
    );
    load(Path::new("n.toml"), &src).map(|l| match l.object {
        Object::Namespace(n) => n,
        _ => unreachable!(),
    })
}

fn equipe(suite: &str) -> Result<NamespaceSpec, Vec<Diagnostic>> {
    lire("boutique", "plateforme", suite)
}

/// L'unique erreur, avec son aide.
fn erreur(r: Result<NamespaceSpec, Vec<Diagnostic>>) -> (&'static str, String) {
    let e = r.unwrap_err();
    assert_eq!(e.len(), 1, "{e:?}");
    let aide = e[0].help.clone().unwrap_or_default();
    (e[0].code, format!("{} {aide}", e[0].message))
}

#[test]
fn quota_is_read() {
    let n = equipe("[quota]\nmemory = \"8Gi\"\ndisque = \"100Gi\"\nprojets = 10\n").unwrap();
    let attendu = Quota {
        memory: Some(Memory(8 << 30)),
        disque: Some(Memory(100 << 30)),
        projets: Some(10),
    };
    assert_eq!(n.quota, Some(attendu));
    let projet = lire("site", "boutique", "[quota]\nmemory = \"1Gi\"\n").unwrap();
    assert_eq!(projet.quota.unwrap().memory, Some(Memory(1 << 30)));
}

#[test]
fn empty_quota_section_is_refused() {
    let (code, texte) = erreur(equipe("[quota]\n"));
    assert_eq!(code, "R0106");
    assert!(texte.contains("memory"), "{texte}");
}

#[test]
fn projects_quota_is_from_1_to_255() {
    for n in [0, 256] {
        let (code, _) = erreur(equipe(&format!("[quota]\nprojets = {n}\n")));
        assert_eq!(code, "R0107", "{n}");
    }
    for n in [1, 255] {
        equipe(&format!("[quota]\nprojets = {n}\n")).unwrap();
    }
}

#[test]
fn projects_quota_belongs_to_a_team() {
    let (code, texte) = erreur(lire("site", "boutique", "[quota]\nprojets = 2\n"));
    assert_eq!(code, "R0836");
    assert!(texte.contains("boutique"), "{texte}");
}

/// Les accepter sans les appliquer tromperait.
#[test]
fn not_yet_available_fields_say_so() {
    for champ in ["cpu = \"4\"", "debit_disque = \"50Mi\""] {
        let (_, texte) = erreur(equipe(&format!("[quota]\nmemory = \"1Gi\"\n{champ}\n")));
        assert!(texte.contains("pas encore disponible"), "{texte}");
    }
}

#[test]
fn a_namespace_without_quota_serializes_as_before() {
    let o = Object::Namespace(equipe("").unwrap());
    assert!(!serde_json::to_string(&o).unwrap().contains("quota\":null"));
    assert_eq!(requis(&o), None);
}

#[test]
fn quota_needs_the_new_level() {
    let o = Object::Namespace(equipe("[quota]\nmemory = \"8Gi\"\n").unwrap());
    let r = requis(&o).unwrap();
    assert_eq!((r.champ, r.niveau), ("quota", 3));
}
