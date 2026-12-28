//! Une machine qui a déjà des services entre dans un cluster.

#[path = "common/noeuds.rs"]
mod noeuds;

use noeuds::*;
use serde_json::Value;

/// Namespace `nom`, réglé comme `maison`.
fn espace(nom: &str) -> String {
    domaine().replace("\"maison\"", &format!("\"{nom}\""))
}

/// Dans `jardin` au lieu de `maison`.
fn jardin(toml: &str) -> String {
    toml.replace("namespace = \"maison\"", "namespace = \"jardin\"")
}

/// Service qu'une porte peut viser.
fn ouvert(nom: &str, fin: &str) -> String {
    service(nom, None, fin).replace("[image]", "ports = [80]\n[image]")
}

/// Le maître, avec ses services, et une machine qui a les siens.
fn deux(d: &std::path::Path) -> (Machine, Machine) {
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| Machine::neuve(d, "a"));
        let b = Machine::neuve(d, "b");
        (a.join().unwrap(), b)
    });
    for m in [&a, &b] {
        assert!(deverrouiller(m, &parts(m)).status.success());
    }
    a.appliquer(&espace("maison"));
    a.appliquer(&service("web", None, ""));
    b.appliquer(&espace("jardin"));
    b.appliquer(&jardin(&secret("mdp", "tomate")));
    b.appliquer(&jardin(&ouvert(
        "api",
        "[env]\nMDP = { secret = \"mdp\" }\n",
    )));
    b.appliquer(&jardin(&service("base", None, VOLUME)));
    b.appliquer(&jardin(&porte("api")));
    b.ok(&["stop", "base", "-n", "jardin"]);
    (a, b)
}

const VOLUME: &str = "[volumes.donnees]\npath = \"/donnees\"\nsize = \"1Gi\"\n";

fn inscrire(a: &Machine, b: &Machine) -> String {
    a.ok(&["node", "add", "pc", &b.carte(&[])]);
    a.carte(&[])
}

fn services(m: &Machine) -> Vec<String> {
    let v = etat(m);
    let mut noms: Vec<String> = (v["services"].as_array().unwrap().iter())
        .map(|s| s["nom"].as_str().unwrap().to_owned())
        .collect();
    noms.sort();
    noms
}

fn arrete(m: &Machine, nom: &str) -> bool {
    m.ok(&["status"])
        .lines()
        .any(|l| l.contains(nom) && l.contains("arrêt"))
}

fn ensemble(a: &Machine, b: &Machine) {
    for m in [a, b] {
        jusqua("tous les services", || {
            services(m) == ["api", "base", "web"]
        });
        jusqua("à leur place", || {
            est_sur(m, "api", "pc") && est_sur(m, "base", "pc") && est_sur(m, "web", &nom(a))
        });
    }
}

fn nom(a: &Machine) -> String {
    let n = a.noeuds().into_iter().find(|n| n["ici"] == true).unwrap();
    n["nom"].as_str().unwrap().to_owned()
}

fn souci(m: &Machine, de: &str) -> Option<String> {
    let n = m.noeuds().into_iter().find(|n| n["nom"] == de)?;
    n["souci"].as_str().map(str::to_owned)
}

#[test]
fn services_and_secrets_follow_their_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = deux(d.path());
    let carte = inscrire(&a, &b);
    let dit = b.ok(&["join", &carte]);
    assert!(dit.contains("2 services"), "{dit}");
    // L'état d'avant est gardé, à l'endroit affiché.
    let ancien = b.data.join("state.avant");
    assert!(dit.contains(&*ancien.to_string_lossy()), "{dit}");
    assert!(ancien.is_dir());
    ensemble(&a, &b);
    // Un service arrêté reste arrêté.
    for m in [&a, &b] {
        jusqua("base arrêtée", || arrete(m, "base"));
        assert!(!arrete(m, "api"));
    }
    // Ses propres parts n'ouvrent plus rien ; le cluster lui remet ses secrets.
    assert!(!deverrouiller(&b, &parts(&b)).status.success());
    jusqua("secrets remis", || attend(&b) == 0);
    let audit = String::from_utf8(std::fs::read(a.data.join("audit.log")).unwrap()).unwrap();
    assert!(audit.contains("node-rattacher"), "{audit}");
    for m in [&a, &b] {
        assert!(!sur_disque(m, "tomate"));
    }
    // Et après une coupure.
    let b = b.redemarrer();
    jusqua("secrets remis", || attend(&b) == 0);
    ensemble(&a, &b);
}

#[test]
fn conflict_changes_nothing_on_either_side() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = deux(d.path());
    a.appliquer(&ouvert("api", ""));
    a.appliquer(&porte("api"));
    a.appliquer(&espace("jardin").replace("compat", "durci"));
    let carte = inscrire(&a, &b);
    let avant = (services(&a), services(&b));
    let o = b.ruche(&["join", &carte]);
    refuse(&o, "R1532");
    let dit = err(&o);
    assert!(dit.contains("namespace `jardin`"), "{dit}");
    assert!(dit.contains("api.example.org"), "{dit}");
    assert_eq!((services(&a), services(&b)), avant);
    assert!(!b.data.join("state.avant").exists());
    // La raison se lit des deux côtés, et chacun change encore ses services.
    jusqua("raison affichée", || {
        [&a, &b]
            .iter()
            .all(|m| souci(m, "pc").is_some_and(|s| s.contains("jardin")))
    });
    b.appliquer(&jardin(&service("autre", None, "")));
    b.ok(&["delete", "service", "autre", "-n", "jardin"]);
    // Conflits levés : la même commande suffit.
    a.ok(&["delete", "porte", "api", "-n", "maison"]);
    a.ok(&["delete", "service", "api", "-n", "maison"]);
    a.appliquer(&espace("jardin"));
    b.ok(&["join", &carte]);
    ensemble(&a, &b);
}

#[test]
fn a_locked_master_takes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = deux(d.path());
    let a = a.redemarrer();
    let carte = inscrire(&a, &b);
    let dit = b.ok(&["join", &carte]);
    assert!(dit.contains("ruche unlock"), "{dit}");
    assert_eq!(services(&a), ["web"]);
    assert_eq!(services(&b), ["api", "base"]);
    assert!(deverrouiller(&a, &parts(&a)).status.success());
    ensemble(&a, &b);
}

#[test]
fn leaving_gives_the_machine_its_services_back() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = deux(d.path());
    let carte = inscrire(&a, &b);
    b.ok(&["join", &carte]);
    ensemble(&a, &b);
    a.ok(&["node", "evict", "pc"]);
    jusqua("seule", || b.noeuds().is_empty());
    jusqua("ses services", || services(&b) == ["api", "base"]);
    // Ses parts valent à nouveau, et son état change encore.
    assert!(deverrouiller(&b, &parts(&b)).status.success());
    b.appliquer(&jardin(&secret("mdp", "courge")));
}

/// À chaque étape : seule comme avant, ou rattachée ; jamais entre les deux.
fn coupee(etape: &str, chez_le_maitre: bool, deverrouillee: bool) {
    let d = tempfile::tempdir().unwrap();
    let (mut a, mut b) = deux(d.path());
    let carte = inscrire(&a, &b);
    let coupee = if chez_le_maitre { &mut a } else { &mut b };
    let vieille = std::mem::replace(coupee, Machine::neuve(d.path(), "c"));
    *coupee = vieille.couper_a(etape);
    let ouvrir = parts(coupee);
    assert!(deverrouiller(coupee, &ouvrir).status.success());
    let mut join = b.commande().args(["join", &carte]).spawn().unwrap();
    let coupee = if chez_le_maitre { &mut a } else { &mut b };
    jusqua("coupure", || coupee.child.try_wait().unwrap().is_some());
    let _ = join.kill();
    let _ = join.wait();
    let c = std::mem::replace(coupee, Machine::neuve(d.path(), "d"));
    *coupee = c.redemarrer();
    match etape {
        "ecrit" => assert!(rattachees(coupee)),
        // On ne sait pas encore si le cluster a ses services : rien ne change.
        "prepare" => {
            assert_eq!(services(coupee), ["api", "base"]);
            appliquer_refuse(coupee, &jardin(&service("autre", None, "")), "R1533");
            jusqua("raison affichée", || {
                souci(coupee, "pc").is_some_and(|s| s.contains("ruche unlock"))
            });
            assert!(!rattachees(&a));
        }
        _ => {}
    }
    let coupee = if chez_le_maitre { &a } else { &b };
    if deverrouillee {
        assert!(deverrouiller(coupee, &ouvrir).status.success(), "{etape}");
    }
    ensemble(&a, &b);
    b.ok(&["join", &carte]);
    jusqua("secrets remis", || attend(&b) == 0);
}

/// Rien dans l'état du maître, ou tout.
fn rattachees(a: &Machine) -> bool {
    let s: Vec<Value> = etat(a)["services"].as_array().unwrap().clone();
    let siens = s.iter().filter(|s| s["namespace"] == "jardin").count();
    assert!(siens == 0 || siens == 2, "{s:?}");
    siens == 2
}

#[test]
fn power_cut_before_asking() {
    coupee("prepare", false, true);
}

/// Le maître a tout écrit, et sa réponse ne part pas.
#[test]
fn power_cut_of_the_master() {
    coupee("ecrit", true, true);
}

/// Ses services sont dans le cluster : elle n'a pas besoin de ses parts.
#[test]
fn power_cut_before_the_copy() {
    coupee("reponse", false, false);
}

#[test]
fn power_cut_after_the_copy() {
    coupee("copie", false, false);
}

/// Coupée juste après avoir pris une copie encore vide, et le maître avec elle :
/// ses services repartent de son état d'avant, avec ses propres parts.
#[test]
fn power_cut_of_both_machines() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, mut b) = deux(d.path());
    let carte = inscrire(&a, &b);
    b = b.couper_a("copie");
    assert!(deverrouiller(&b, &parts(&b)).status.success());
    let mut join = b.commande().args(["join", &carte]).spawn().unwrap();
    jusqua("coupure", || b.child.try_wait().unwrap().is_some());
    a.child.kill().unwrap();
    a.child.wait().unwrap();
    let _ = join.wait();
    let b = b.redemarrer();
    assert_eq!(services(&b), ["api", "base"]);
    assert!(deverrouiller(&b, &parts(&b)).status.success());
    let a = a.redemarrer();
    ensemble(&a, &b);
}

/// Un maître qui ne peut encore rien écrire le dit, avec quoi faire.
#[test]
fn a_machine_never_seen_is_named_and_nothing_is_audited() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = deux(d.path());
    let c = Machine::neuve(d.path(), "c");
    a.ok(&["node", "add", "ionos", &c.carte(&[]), "--temoin"]);
    let carte = inscrire(&a, &b);
    b.ok(&["join", &carte]);
    jusqua("raison affichée", || {
        souci(&b, "pc").is_some_and(|s| s.contains("ionos") && s.contains("node evict"))
    });
    let audit = std::fs::read(a.data.join("audit.log")).unwrap();
    assert!(!contient(&audit, "node-rattacher"));
    c.ok(&["join", &carte]);
    b.ok(&["join", &carte]);
    ensemble(&a, &b);
}

/// Sans service, il n'y a rien à reprendre : ce qu'elle laisse est dit.
#[test]
fn what_an_empty_machine_leaves_is_listed() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (Machine::neuve(d.path(), "a"), Machine::neuve(d.path(), "b"));
    b.appliquer(&espace("jardin"));
    let carte = inscrire(&a, &b);
    let dit = b.ok(&["join", &carte]);
    assert!(dit.contains("namespace jardin"), "{dit}");
}

/// Un maître en 0.4 ne sait pas reprendre des services : rien ne change.
#[test]
#[ignore = "demande le binaire publié : RUCHE_ANCIEN=… cargo test -- --ignored"]
fn an_older_master_takes_nothing() {
    let ancien = std::path::PathBuf::from(std::env::var("RUCHE_ANCIEN").unwrap());
    let d = tempfile::tempdir().unwrap();
    let a = Machine::neuve_de(d.path(), "a", Some(&ancien));
    a.appliquer(&espace("maison"));
    let b = Machine::neuve(d.path(), "b");
    assert!(deverrouiller(&b, &parts(&b)).status.success());
    b.appliquer(&espace("jardin"));
    b.appliquer(&jardin(&service("api", None, "")));
    let carte = inscrire(&a, &b);
    b.ruche(&["join", &carte]);
    jusqua("raison affichée", || {
        souci(&b, "pc").is_some_and(|s| s.contains("mettez-le d'abord à jour"))
    });
    assert_eq!(services(&b), ["api"]);
    b.appliquer(&jardin(&service("autre", None, "")));
}
