//! `[quota]` d'un namespace.
use std::path::Path;

use ruche_config::niveau::requis;
use ruche_config::{Diagnostic, NamespaceSpec, Object, Quota, load};
use ruche_core::{Cpu, Memory};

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
    let n = equipe("[quota]\ncpu = \"4\"\nmemory = \"8Gi\"\ndisque = \"100Gi\"\ndebit_disque = \"50Mi\"\nprojets = 10\n").unwrap();
    let attendu = Quota {
        cpu: Some(Cpu(4000)),
        debit_disque: Some(Memory(50 << 20)),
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

/// Le noyau refuse une part plus petite, et un débit trop bas fige les services.
#[test]
fn a_share_too_small_to_work_is_refused() {
    for champ in ["cpu = \"9m\"", "debit_disque = \"1023Ki\""] {
        let (code, texte) = erreur(equipe(&format!("[quota]\n{champ}\n")));
        assert_eq!(code, "R0107", "{texte}");
    }
    equipe("[quota]\ncpu = \"10m\"\ndebit_disque = \"1Mi\"\n").unwrap();
}

#[test]
fn the_disk_rate_belongs_to_a_team() {
    let (code, texte) = erreur(lire(
        "site",
        "boutique",
        "[quota]\ndebit_disque = \"5Mi\"\n",
    ));
    assert_eq!(code, "R0836");
    assert!(texte.contains("boutique"), "{texte}");
    lire("site", "boutique", "[quota]\ncpu = \"1\"\n").unwrap();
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
