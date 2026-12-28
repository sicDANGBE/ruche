//! `ruche node` et `ruche join` entre vrais démons, sans conteneurs.

#[path = "common/noeuds.rs"]
mod noeuds;
#[path = "restaurer_cluster/mod.rs"]
mod restaurer;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noeuds::*;
use ruche_lien::{Attente, ClePublique, Flux, Identite, Lien, Machine as Autre, Role};
use ruche_state::{Options, Registre, StateNode};
use serde_json::Value;

/// Lance une commande avec 2 parts de la clé maître que `de` a créée.
fn avec_parts(m: &Machine, args: &[&str], de: &Machine) -> Output {
    let dit = std::fs::read_to_string(de.data.with_extension("parts")).unwrap();
    let parts = dit.split_whitespace().filter(|p| p.starts_with("RUCHE1-"));
    let parts: Vec<&str> = parts.take(2).collect();
    let mut c = m.commande();
    let piped = c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = piped.stderr(Stdio::piped()).spawn().unwrap();
    let texte = format!("{}\n", parts.join("\n"));
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(texte.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn duo(d: &Path) -> (Machine, Machine) {
    (Machine::neuve(d, "a"), Machine::neuve(d, "b"))
}

fn trio(d: &Path) -> (Machine, Machine, Machine) {
    let (a, b) = duo(d);
    let c = Machine::neuve(d, "c");
    relier(&[&a, &b, &c], &["b", "c"]);
    (a, b, c)
}

fn mon_nom(m: &Machine) -> String {
    let ici = m.noeuds().into_iter().find(|n| n["ici"] == true).unwrap();
    ici["nom"].as_str().unwrap().to_owned()
}

fn nulle_part() -> String {
    format!("127.0.0.1:{}", port_libre())
}

#[test]
fn cards_link_machines_in_any_order() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    assert!(a.noeuds().is_empty(), "seule");
    // Inscrite d'abord, puis elle rejoint.
    let t = a.ok(&["node", "add", "ionos", &b.carte(&[]), "--temoin"]);
    assert!(t.contains("ionos : inscrite"), "{t}");
    let t = b.ok(&["join", &a.carte(&[])]);
    assert!(t.contains("« ionos »"), "{t}");
    // Elle attend d'abord, puis elle est inscrite.
    let t = c.ok(&["join", &a.carte(&[])]);
    assert!(t.contains("en attente"), "{t}");
    let t2 = c.ok(&["node"]);
    assert!(t2.contains("attend d'être inscrite"), "{t2}");
    let carte = t
        .lines()
        .find_map(|l| l.trim().strip_prefix("sudo ruche node add <nom> "));
    a.ok(&["node", "add", "pc", carte.unwrap()]);
    for m in [&a, &b, &c] {
        jusqua("trois machines reliées", || m.presentes() == 3);
        let vues: Vec<_> = m.noeuds().into_iter().skip(1).collect();
        let vues: Vec<_> = vues.iter().map(|n| (&n["nom"], &n["role"])).collect();
        // Le témoin passe après les machines de confiance.
        let (pc, ionos) = (Value::from("pc"), Value::from("ionos"));
        let (second, temoin) = (Value::from("second"), Value::from("temoin"));
        assert_eq!(vues, [(&pc, &second), (&ionos, &temoin)]);
    }
    assert!(contient(&a.ecrits(), "node-add") && contient(&b.ecrits(), "node-join"));
    // Refaire les mêmes commandes ne change rien.
    let avant = a.noeuds();
    let t = a.ok(&["node", "add", "ionos", &b.carte(&[]), "--temoin"]);
    assert!(t.contains("déjà inscrite"), "{t}");
    b.ok(&["join", &a.carte(&[])]);
    let cles = |v: &[Value]| v.iter().map(|n| n["empreinte"].clone()).collect::<Vec<_>>();
    assert_eq!(cles(&a.noeuds()), cles(&avant));
    // Le lien revient seul après un redémarrage de chaque côté.
    let (a, b) = (a.redemarrer(), b.redemarrer());
    for m in [&a, &b, &c] {
        jusqua("reliées après redémarrage", || m.presentes() == 3);
    }
    // Seule la machine qui a créé le cluster inscrit, et une machine reliée
    // ne passe pas dans un autre cluster.
    let autre = Machine::neuve(d.path(), "d");
    refuse(&b.ruche(&["node", "add", "x", &autre.carte(&[])]), "R1507");
    refuse(&b.ruche(&["join", &autre.carte(&[])]), "R1504");
}

/// Une seule des deux a besoin d'être joignable, l'une ou l'autre.
#[test]
fn either_side_may_be_hidden() {
    for cachee in [0, 1] {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = duo(d.path());
        let nulle = nulle_part();
        [&a, &b][cachee].carte(&[&nulle]);
        // L'adresse donnée est retenue.
        assert_eq!(
            [&a, &b][cachee].carte(&[]),
            [&a, &b][cachee].carte(&[&nulle])
        );
        relier(&[&a, &b], &["b"]);
        assert_eq!(a.noeuds()[cachee]["adresses"], Value::from(vec![nulle]));
        let (a, b) = (a.redemarrer(), b.redemarrer());
        for m in [&a, &b] {
            jusqua("reliées après redémarrage", || m.presentes() == 2);
        }
    }
}

#[test]
fn bad_cards_change_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let carte = a.carte(&[]);
    let mut abimee = carte.clone().into_bytes();
    abimee[20] ^= 1;
    let abimee = String::from_utf8(abimee).unwrap();
    for c in [&abimee, "bonjour", "ruche1."] {
        refuse(&b.ruche(&["join", c]), "R1502");
        refuse(&b.ruche(&["node", "add", "a", c]), "R1502");
    }
    refuse(&a.ruche(&["join", &carte]), "R1502");
    refuse(&a.ruche(&["node", "add", "Pas Un Nom", &carte]), "R1505");
    refuse(
        &a.ruche(&["node", "carte", "--adresse", "https://a.test"]),
        "R1508",
    );
    assert!(a.noeuds().is_empty() && b.noeuds().is_empty());
    // Une arrivée en attente s'annule, ou change de machine attendue.
    let c = Machine::neuve(d.path(), "c");
    b.ok(&["join", &c.carte(&[])]);
    refuse(&b.ruche(&["node", "add", "x", &carte]), "R1504");
    b.ok(&["join", "--annuler"]);
    assert!(b.ok(&["node"]).contains("seule"));
    b.ok(&["join", &c.carte(&[])]);
    relier(&[&a, &b], &["b"]);
}

#[test]
fn join_needs_unlock_when_services_exist() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    b.appliquer("api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\n[images]\nniveau = \"compat\"\n");
    b.appliquer("api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\n[image]\nref = \"docker.io/x/y@sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n");
    let o = b.ruche(&["join", &a.carte(&[])]);
    refuse(&o, "R1503");
    assert!(err(&o).contains("ruche unlock"), "{}", err(&o));
    assert!(b.ok(&["node"]).contains("seule"));
}

fn disque(machine: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"/mnt/coffre\"\nusage = \"sauvegarde\"\n"
    )
}

/// Sa clé de copie resterait derrière elle : ses copies, illisibles.
#[test]
fn join_refused_when_it_has_backups() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    b.appliquer(&disque("pc"));
    let refus = |quoi: &str| {
        let o = b.ruche(&["join", &a.carte(&[])]);
        refuse(&o, "R1503");
        assert!(err(&o).contains(quoi), "{}", err(&o));
    };
    refus("disque de sauvegarde");
    let ouvrir = avec_parts(&b, &["unlock"], &b);
    assert!(ouvrir.status.success(), "{}", err(&ouvrir));
    let o = avec_parts(&b, &["sauvegarde", "cle"], &b);
    assert!(o.status.success(), "{}", err(&o));
    // Sans le disque, la clé reste.
    b.ok(&["delete", "disque", "coffre", "-n", "plateforme"]);
    refus("clé de copie");
    assert!(b.ok(&["node"]).contains("seule"));
}

/// Machine perdue, disque sauvé : une autre donne son mot de passe.
#[test]
fn another_machine_gives_the_copy_password() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    relier(&[&a, &b], &["pc"]);
    let f = d.path().join("disque.toml");
    std::fs::write(&f, disque("pc")).unwrap();
    let f = f.to_str().unwrap();
    jusqua("version de pc connue", || {
        a.ruche(&["apply", "-f", f]).status.success()
    });
    let nom_a = mon_nom(&a);
    let cle = ["sauvegarde", "cle"];
    let autre = |nom: &str| avec_parts(&a, &[&cle[..], &["--machine", nom]].concat(), &a);
    // Seule la machine crée la sienne.
    refuse(&autre("pc"), "R1719");
    refuse(&autre("inconnue"), "R1719");
    for m in [&a, &b] {
        jusqua("ouverte", || {
            avec_parts(m, &["unlock"], &a).status.success()
        });
    }
    let mots = [&a, &b].map(|m| {
        jusqua("clé", || avec_parts(m, &cle, &a).status.success());
        avec_parts(m, &cle, &a).stdout
    });
    assert_ne!(mots[0], mots[1]);
    let o = autre(&nom_a);
    assert_eq!(o.stdout, mots[0], "{}", err(&o));
    let o = autre("pc");
    assert_eq!(o.stdout, mots[1], "{}", err(&o));
    let (data, port) = (b.data.clone(), b.port);
    drop(b);
    assert_eq!(autre("pc").stdout, mots[1], "machine perdue");
    // Sortie du cluster, elle n'a plus de nom : son numéro suffit.
    let b = Machine::demarrer(data, port);
    jusqua("reliée", || a.presentes() == 2);
    b.ok(&["node", "evict", "pc"]);
    jusqua("a seule", || a.noeuds().len() == 1);
    refuse(&autre("pc"), "R1719");
    assert_eq!(autre("2").stdout, mots[1]);
}

#[test]
fn a_changed_key_is_never_accepted_silently() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    relier(&[&a, &b], &["pc"]);
    // Machine réinstallée, ou quelqu'un qui se fait passer pour elle.
    let o = a.ruche(&["node", "add", "pc", &c.carte(&[])]);
    refuse(&o, "R1505");
    assert!(err(&o).contains("autre clé"), "{}", err(&o));
    refuse(&a.ruche(&["node", "add", "autre", &b.carte(&[])]), "R1505");
    refuse(
        &a.ruche(&["node", "add", "pc", &b.carte(&[]), "--temoin"]),
        "R1514",
    );
    assert_eq!(a.presentes(), 2);
    let t = a.ok(&["node", "add", "pc", &c.carte(&[]), "--remplacer"]);
    assert!(t.contains("remplacée"), "{t}");
    c.ok(&["join", &a.carte(&[])]);
    jusqua("la nouvelle reliée", || c.presentes() == 2);
    jusqua("l'ancienne seule", || b.noeuds().is_empty());
}

#[test]
fn machines_file_declares_the_cluster() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    let f = d.path().join("machines.toml");
    let f = f.to_str().unwrap();
    let table = |nom: &str, m: &Machine, plus: &str| {
        format!("[machines.{nom}]\ncarte = \"{}\"\n{plus}\n", m.carte(&[]))
    };
    let (ta, tb) = (table("dsm01", &a, ""), table("ionos", &b, "temoin = true"));
    let tc = table("pc", &c, "");
    // Les machines rejoignent sans attendre la déclaration.
    for m in [&b, &c] {
        m.ok(&["join", &a.carte(&[])]);
    }
    // Une seule erreur : rien ne change.
    std::fs::write(
        f,
        format!("{ta}{tb}[machines.pc]\ncarte = \"ruche1.faux\"\n"),
    )
    .unwrap();
    refuse(&a.ruche(&["node", "apply", "-f", f]), "R1502");
    std::fs::write(f, "[machine.pc]\n").unwrap();
    refuse(&a.ruche(&["node", "apply", "-f", f]), "R1515");
    assert!(a.noeuds().is_empty());
    std::fs::write(f, format!("{ta}{tb}{tc}")).unwrap();
    a.ok(&["node", "apply", "-f", f]);
    for m in [&a, &b, &c] {
        jusqua("cluster déclaré", || m.presentes() == 3);
    }
    assert_eq!(mon_nom(&a), "dsm01", "nommée par le fichier");
    let t = a.ok(&["node", "apply", "-f", f]);
    assert_eq!(t.matches("déjà inscrite").count(), 3, "{t}");
    // Retirée du fichier : signalée, puis retirée si on le demande.
    std::fs::write(f, format!("{ta}{tc}")).unwrap();
    let o = a.ruche(&["node", "apply", "-f", f]);
    assert!(err(&o).contains("gardées : ionos"), "{}", err(&o));
    assert_eq!(a.noeuds().len(), 3, "gardée");
    // Deux appels qui se croisent peuvent couper le lien un instant.
    jusqua("toujours reliée", || a.presentes() == 3);
    let t = a.ok(&["node", "apply", "-f", f, "--retirer"]);
    assert!(t.contains("ionos : retirée"), "{t}");
    jusqua("ionos seule", || b.noeuds().is_empty());
    assert_eq!(a.noeuds().len(), 2);
}

#[test]
fn evict_cuts_the_link_everywhere() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, mut c) = trio(d.path());
    refuse(&b.ruche(&["node", "evict", "c"]), "R1507");
    refuse(&a.ruche(&["node", "evict", "absente"]), "R1512");
    assert!(!a.ok(&["node", "evict", "b"]).contains("absent"));
    jusqua("b seule", || b.noeuds().is_empty());
    for x in [&a, &c] {
        jusqua("b oubliée", || x.noeuds().len() == 2 && x.presentes() == 2);
    }
    // Absente au moment de l'exclusion : sa clé ne lui ouvre plus rien.
    c.child.kill().unwrap();
    c.child.wait().unwrap();
    jusqua("c absente", || a.presentes() == 1);
    assert!(a.ok(&["node", "evict", "c"]).contains("Il était absent"));
    let c = Machine::demarrer(c.data.clone(), c.port);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!((c.presentes(), a.noeuds().len()), (1, 1));
    // Inscrites à nouveau, sous un autre numéro, elles reviennent.
    relier(&[&a, &b, &c], &["b", "c"]);
}

#[test]
fn founder_leaves_last_and_can_start_again() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    relier(&[&a, &b], &["b"]);
    let fondateur = mon_nom(&a);
    refuse(&a.ruche(&["node", "evict", &fondateur]), "R1511");
    assert!(!b.ok(&["node", "evict", "b"]).contains("ne l'ont pas su"));
    assert!(b.noeuds().is_empty());
    assert_eq!(a.noeuds().len(), 1);
    assert!(contient(&a.ecrits(), "node-leave"));
    a.ok(&["node", "evict", &fondateur]);
    assert!(a.noeuds().is_empty());
    refuse(&a.ruche(&["node", "evict", &fondateur]), "R1512");
    relier(&[&a, &b], &["b"]);
}

#[test]
fn reserved_port_is_used_then_given_back() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    relier(&[&a, &b], &["b"]);
    let (nom, port) = (mon_nom(&a), port_libre());
    refuse(&a.ruche(&["node", "port", &nom, "30010"]), "R1513");
    let ouvert = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    a.ok(&["node", "port", &nom, &port.to_string()]);
    jusqua("port réservé ouvert", ouvert);
    let premiere = || b.noeuds()[0]["adresses"][0].as_str().unwrap().to_owned();
    jusqua("adresse apprise", || {
        premiere() == format!("127.0.0.1:{port}")
    });
    assert_eq!((a.presentes(), b.presentes()), (2, 2));
    a.ok(&["node", "port", &nom, "443"]);
    jusqua("port réservé fermé", || !ouvert());
    jusqua("retour au 443", || premiere() == a.adresse());
}

/// L'adresse du maître se corrige après coup, et la bonne reste.
#[test]
fn the_founder_address_can_be_corrected() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    let nulle = nulle_part();
    for m in [&b, &c] {
        m.carte(&[&nulle]);
    }
    a.carte(&[&nulle]);
    a.ok(&["node", "add", "b", &b.carte(&[])]);
    // Corrigée par sa carte.
    let carte = a.carte(&[&a.adresse()]);
    assert_eq!(a.noeuds()[0]["adresses"][0], a.adresse());
    b.ok(&["join", &carte]);
    jusqua("b reliée", || b.presentes() == 2);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(b.presentes(), 2, "l'ancienne adresse est revenue");
    // Corrigée par le fichier déclaré.
    let voulue = format!("localhost:{}", a.port);
    let f = d.path().join("m.toml");
    let nom = mon_nom(&a);
    let id = Identite::ouvrir(&a.data).unwrap();
    let autre = carte_de(id.cle(), &voulue);
    std::fs::write(&f, format!("[machines.{nom}]\ncarte = \"{autre}\"\n")).unwrap();
    a.ok(&["node", "apply", "-f", f.to_str().unwrap()]);
    assert_eq!(a.noeuds()[0]["adresses"][0], voulue.as_str());
    jusqua("b l'apprend", || {
        b.noeuds()[0]["adresses"][0] == voulue.as_str()
    });
}

/// Une machine piratée qui ne répond plus ne retarde pas son exclusion, et
/// Ctrl-C ne l'annule pas.
#[tokio::test(flavor = "multi_thread")]
async fn evict_does_not_wait_for_the_evicted() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = tokio::task::block_in_place(|| {
        let (a, b) = duo(d.path());
        relier(&[&a, &b], &["b"]);
        (a, b)
    });
    let (l, _, _tx) = pirater(b, Arc::new(Sourd)).await;
    tokio::task::block_in_place(|| {
        jusqua("pirate relié", || a.presentes() == 2);
        // Le temps que le registre lui soit envoyé, sans réponse.
        std::thread::sleep(Duration::from_millis(500));
        let mut c = a.commande();
        let debut = Instant::now();
        let mut c = c.args(["node", "evict", "b"]).spawn().unwrap();
        jusqua("b exclue", || a.noeuds().len() == 1);
        assert!(
            debut.elapsed() < Duration::from_secs(1),
            "{:?}",
            debut.elapsed()
        );
        c.kill().unwrap();
        c.wait().unwrap();
        jusqua("exclusion notée", || contient(&a.ecrits(), "node-evict"));
    });
    let mut p = l.presences();
    let coupee = p.wait_for(|p| p.values().all(|p| !p.reliee));
    let r = tokio::time::timeout(Duration::from_secs(4), coupee).await;
    assert!(r.is_ok(), "toujours reliée");
}

/// Un membre ne change pas le registre, seul le fondateur le fait ; et un
/// ancien registre ne revient pas.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_cannot_push_a_registry() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = tokio::task::block_in_place(|| trio(d.path()));
    let (l, mut r, _tx) = pirater(b, Arc::new(Muet)).await;
    let (ida, idb, idc) = (
        r.fondateur,
        r.nommee("b").unwrap().id,
        r.nommee("c").unwrap().id,
    );
    let mut p = l.presences();
    let reliees = p.wait_for(|p| {
        [ida, idc]
            .iter()
            .all(|i| p.get(i).is_some_and(|p| p.reliee))
    });
    let ok = tokio::time::timeout(Duration::from_secs(20), reliees).await;
    ok.expect("pirate relié").unwrap();
    // Il se fait maître, ou retire c ; avec le bon fondateur, puis le sien.
    r.revision += 100;
    r.retirer(idc);
    let mut faux = r.clone();
    faux.fondateur = idb;
    for r in [&r, &faux] {
        for vers in [ida, idc] {
            let corps = serde_json::to_vec(r).unwrap();
            let rep = l.appeler(vers, 1, corps, Duration::from_secs(5)).await;
            assert!(
                matches!(&rep, Err(ruche_lien::LienError::Refus(_))),
                "{rep:?}"
            );
        }
    }
    assert_eq!((a.noeuds().len(), c.noeuds().len()), (3, 3));
}

/// Renoncer puis inscrire aussitôt laisse l'entrée ouverte.
#[test]
fn cancel_then_add_right_away() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    a.carte(&[&nulle_part()]);
    let (ca, cb) = (a.carte(&[]), b.carte(&[]));
    b.ok(&["join", &ca]);
    b.ok(&["join", "--annuler"]);
    b.ok(&["node", "add", "a", &ca]);
    a.ok(&["join", &cb]);
    for m in [&a, &b] {
        jusqua("reliées", || m.presentes() == 2);
    }
}

fn copier(de: &Path, vers: &Path) {
    let o = Command::new("cp").arg("-a").args([de, vers]).output();
    assert!(o.unwrap().status.success());
}

/// Le fondateur, rétabli depuis une sauvegarde, reprend la main sur les
/// machines qui ont un registre plus récent que le sien.
#[test]
fn a_restored_founder_is_obeyed() {
    let d = tempfile::tempdir().unwrap();
    retablir(&d, trio(d.path()));
}

/// De même quand les autres votaient déjà : il attend alors leur accord.
#[test]
fn a_restored_founder_is_obeyed_once_all_vote() {
    let d = tempfile::tempdir().unwrap();
    retablir(&d, trio_votant(d.path()));
}

fn retablir(d: &tempfile::TempDir, (mut a, b, c): (Machine, Machine, Machine)) {
    a.child.kill().unwrap();
    a.child.wait().unwrap();
    let sauvegarde = d.path().join("sauvegarde");
    copier(&a.data, &sauvegarde);
    let a = Machine::demarrer(a.data.clone(), a.port);
    let nom = mon_nom(&a);
    let (p1, p2) = (port_libre(), port_libre());
    // S'il n'est pas seul votant, il n'est maître qu'après une élection.
    let des_que_maitre = |a: &Machine, args: &[&str]| {
        jusqua("maître à nouveau", || {
            let o = a.ruche(args);
            assert!(
                o.status.success() || err(&o).contains("R1507"),
                "{}",
                err(&o)
            );
            o.status.success()
        });
    };
    des_que_maitre(&a, &["node", "port", &nom, &p1.to_string()]);
    des_que_maitre(&a, &["node", "port", &nom, &p2.to_string()]);
    let neuve = format!("127.0.0.1:{p2}");
    for m in [&b, &c] {
        jusqua("à jour", || m.noeuds()[0]["adresses"][0] == neuve.as_str());
    }
    let (data, port) = (a.data.clone(), a.port);
    drop(a);
    std::fs::remove_dir_all(&data).unwrap();
    copier(&sauvegarde, &data);
    let a = Machine::demarrer(data, port);
    des_que_maitre(&a, &["node", "evict", "b"]);
    jusqua("c oublie b", || c.noeuds().len() == 2 && c.presentes() == 2);
}

/// Coupe la machine et prend sa place, avec sa clé et un autre programme.
async fn pirater(
    mut b: Machine,
    service: Arc<dyn ruche_lien::Service>,
) -> (Arc<Lien>, Registre, impl Sized) {
    b.child.kill().unwrap();
    b.child.wait().unwrap();
    let dossier = b.data.join("state");
    let etat = StateNode::open(&dossier, 1, Options::default());
    let etat = etat.await.unwrap();
    etat.wait_applied(Duration::from_secs(10)).await.unwrap();
    let local = ruche_state::Local::ouvrir(&b.data, &etat.read()).unwrap();
    let r = local.lire("registre").unwrap().unwrap();
    let r: Registre = serde_json::from_slice(&r).unwrap();
    let id = Identite::ouvrir(&b.data).unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let l = Lien::demarrer(id, Arc::new(r.clone()), rx, service, "0.2.0").unwrap();
    (l, r, tx)
}

/// Carte écrite sans passer par la machine.
fn carte_de(cle: ClePublique, adresse: &str) -> String {
    let mut b = postcard::to_stdvec(&(cle.octets(), vec![adresse])).unwrap();
    let c = blake3::hash(&b);
    b.extend_from_slice(&c.as_bytes()[..4]);
    format!("ruche1.{}", data_encoding::BASE64URL_NOPAD.encode(&b))
}

/// Relié, mais ne répond jamais.
#[derive(Debug)]
struct Sourd;

impl ruche_lien::Service for Sourd {
    fn appel(&self, _: Autre, _: u8, _: Vec<u8>) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(std::future::pending())
    }
    fn flux(&self, _: Autre, _: Vec<u8>, _: Flux) -> Attente<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Debug)]
struct Muet;

impl ruche_lien::Service for Muet {
    fn appel(&self, _: Autre, _: u8, _: Vec<u8>) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn flux(&self, _: Autre, _: Vec<u8>, _: Flux) -> Attente<'_, ()> {
        Box::pin(async {})
    }
}

fn identite(d: &Path, nom: &str) -> Identite {
    let dossier = d.join(nom);
    std::fs::create_dir(&dossier).unwrap();
    Identite::ouvrir(&dossier).unwrap()
}

/// Registre inventé, où `moi` est membre du cluster de `cible`.
fn invente(cible: (ClePublique, String), moi: ClePublique) -> Arc<Registre> {
    let mut r = Registre::nouveau("a".parse().unwrap(), cible.0, vec![cible.1]);
    r.ajouter("faux".parse().unwrap(), moi, Role::Confiance, vec![]);
    Arc::new(r)
}

/// Quelqu'un qui a les cartes de toutes les machines, leurs adresses, et le
/// vrai programme, mais pas leurs clés privées.
#[tokio::test(flavor = "multi_thread")]
async fn stolen_cards_open_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, attente) = tokio::task::block_in_place(|| {
        let (a, b) = duo(d.path());
        relier(&[&a, &b], &["b"]);
        // Une machine qui attend encore n'est pas plus ouverte.
        let c = Machine::neuve(d.path(), "c");
        c.ok(&["join", &a.carte(&[])]);
        (a, b, c)
    });
    let mut liens = Vec::new();
    for (i, m) in [&a, &b, &attente].into_iter().enumerate() {
        let voleur = identite(d.path(), &format!("voleur{i}"));
        let r = invente((m.cle(), m.adresse()), voleur.cle());
        // La poignée de main TLS elle-même échoue.
        let tcp = tokio::net::TcpStream::connect(m.adresse()).await.unwrap();
        let cfg = ruche_lien::tls::client(&voleur, m.cle()).unwrap();
        let s = tokio_rustls::TlsConnector::from(cfg)
            .connect(ruche_lien::tls::nom(), tcp)
            .await;
        if let Ok(mut s) = s {
            // TLS 1.3 : le refus arrive avec le premier octet attendu.
            let lu = tokio::io::AsyncReadExt::read(&mut s, &mut [0u8; 1]).await;
            // Une alerte TLS, pas une simple coupure par le lien.
            let e = lu.unwrap_err();
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::InvalidData,
                "machine {i} : {e}"
            );
        }
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let l = Lien::demarrer(voleur, r, rx, Arc::new(Muet), "0.2.0").unwrap();
        liens.push((l, tx));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    for (l, _) in &liens {
        assert!(l.presences().borrow().values().all(|p| !p.reliee));
        let e = l.appeler(1, 1, vec![], Duration::from_secs(1)).await;
        assert!(e.is_err());
    }
    assert_eq!((a.noeuds().len(), a.presentes(), b.presentes()), (2, 2, 2));
}

type Octets = Arc<Mutex<Vec<u8>>>;

/// Relais entre deux machines, qui garde tout ce qui passe dans chaque sens.
fn ecoute(vers: String) -> (String, Arc<Mutex<Vec<[Octets; 2]>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let adresse = l.local_addr().unwrap().to_string();
    let tout = Arc::new(Mutex::new(Vec::new()));
    let note = tout.clone();
    std::thread::spawn(move || {
        for aller in l.incoming().map_while(Result::ok) {
            let Ok(retour) = std::net::TcpStream::connect(&vers) else {
                continue;
            };
            let garde = [Octets::default(), Octets::default()];
            note.lock().unwrap().push(garde.clone());
            let sens = [
                (aller.try_clone().unwrap(), retour.try_clone().unwrap()),
                (retour, aller),
            ];
            for ((mut de, mut vers), g) in sens.into_iter().zip(garde) {
                std::thread::spawn(move || {
                    let mut t = [0u8; 16384];
                    while let Ok(n @ 1..) = de.read(&mut t) {
                        g.lock().unwrap().extend(&t[..n]);
                        if vers.write_all(&t[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = vers.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (adresse, tout)
}

/// Rien de lisible entre deux machines, sans aucun réglage : que des
/// enregistrements TLS chiffrés, et ni nom, ni adresse, ni clé publique.
#[test]
fn nothing_is_readable_on_the_wire() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let (relais, tout) = ecoute(a.adresse());
    // Seul chemin entre les deux : l'écoute.
    a.carte(&[&relais]);
    b.carte(&[&nulle_part()]);
    relier(&[&a, &b], &["nom-tres-reconnaissable"]);
    std::thread::sleep(Duration::from_secs(2));
    let mut chiffres = 0;
    for garde in tout.lock().unwrap().iter() {
        for sens in garde {
            let o = sens.lock().unwrap();
            for clair in ["reconnaissable", "machines", "adresses", "127.0.0.1"] {
                assert!(!contient(&o, clair), "« {clair} » en clair");
            }
            for m in [&a, &b] {
                let cle = *m.cle().octets();
                assert!(!o.windows(32).any(|w| w == cle), "clé publique en clair");
            }
            // Enregistrements : type, version (2), longueur (2), contenu.
            let mut reste = &o[..];
            let mut clairs = 0;
            while let [t, 3, _, h, l, suite @ ..] = reste {
                let n = usize::from(u16::from_be_bytes([*h, *l]));
                match t {
                    // Salutation seule : le reste de la poignée est chiffré.
                    22 => clairs += 1,
                    // Changement de chiffrement, sans contenu (compatibilité).
                    20 => assert_eq!(n, 1),
                    23 => chiffres += 1,
                    t => panic!("enregistrement {t}"),
                }
                reste = suite.get(n..).unwrap_or_default();
            }
            assert!(reste.len() < 5, "des octets hors TLS");
            assert!(clairs <= 1, "{clairs} messages en clair");
        }
    }
    assert!(chiffres > 10, "l'écoute n'a rien vu : {chiffres}");
}

/// Un homme du milieu qui détourne l'adresse et répond avec sa propre clé.
#[tokio::test(flavor = "multi_thread")]
async fn man_in_the_middle_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let pirate = identite(d.path(), "pirate");
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let detour = l.local_addr().unwrap().to_string();
    let (a, b) = tokio::task::block_in_place(|| {
        let (a, b) = duo(d.path());
        a.carte(&[&detour]);
        b.carte(&[&nulle_part()]);
        a.ok(&["node", "add", "b", &b.carte(&[])]);
        (a, b)
    });
    // Il accepterait b, dont il connaît la clé publique.
    let r = invente((a.cle(), a.adresse()), b.cle());
    let tls = ruche_lien::tls::serveur(&pirate, r).unwrap();
    let recus = tokio::spawn(async move {
        let mut refus = 0;
        while refus < 2 {
            let (tcp, _) = l.accept().await.unwrap();
            let s = tokio_rustls::TlsAcceptor::from(tls.clone())
                .accept(tcp)
                .await;
            assert!(s.is_err(), "b a parlé au pirate");
            refus += 1;
        }
    });
    tokio::task::block_in_place(|| b.ok(&["join", &a.carte(&[])]));
    recus.await.unwrap();
    assert!(b.noeuds().is_empty(), "toujours en attente");
    assert_eq!(a.presentes(), 1);
}

fn espace(nom: &str) -> String {
    MAISON.replace("maison", nom)
}

fn connait(m: &Machine, nom: &str) -> bool {
    let o = m.ruche(&["get", "namespace", "--json"]);
    contient(&o.stdout, &format!("\"{nom}\""))
}

/// Trois machines qui votent toutes.
fn trio_votant(d: &Path) -> (Machine, Machine, Machine) {
    let t = trio(d);
    for m in [&t.0, &t.1, &t.2] {
        jusqua("trois voix", || votantes(m) == 3);
    }
    t
}

#[test]
fn state_is_copied_and_written_from_anywhere() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    a.appliquer(MAISON);
    a.appliquer(SERVICE);
    relier(&[&a, &b], &["b"]);
    jusqua("copie faite", || connait(&b, "maison"));
    // À deux, seul le maître vote : la panne de l'autre ne bloque rien.
    jusqua("copie sans voix", || {
        b.noeuds().iter().any(|n| n["copie"] == "copie")
    });
    b.appliquer(&espace("bureau"));
    jusqua("écrit par b, lu par a", || connait(&a, "bureau"));
    drop(b);
    a.appliquer(&espace("cave"));
    let a = a.redemarrer();
    assert!(connait(&a, "cave"));
}

#[test]
fn second_takes_over_then_the_chosen_master_returns() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, b, c) = trio_votant(d.path());
    let nom = mon_nom(&a);
    a.child.kill().unwrap();
    a.child.wait().unwrap();
    for m in [&b, &c] {
        jusqua("b prend la suite", || maitre(m).as_deref() == Some("b"));
    }
    c.appliquer(&espace("pendant"));
    let a = Machine::demarrer(a.data.clone(), a.port);
    jusqua("rattrapage", || connait(&a, "pendant"));
    jusqua("elle suit b", || maitre(&a).as_deref() == Some("b"));
    let debut = Instant::now();
    while maitre(&b).as_deref() != Some(nom.as_str()) {
        assert!(
            debut.elapsed() < Duration::from_secs(45),
            "a n'est pas revenue"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(debut.elapsed() > Duration::from_secs(20));
}

#[test]
fn new_order_moves_the_master_at_once() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    let nom = mon_nom(&a);
    refuse(&c.ruche(&["node", "ordre", "b", &nom, "c"]), "R1507");
    a.ok(&["node", "ordre", "b", &nom, "c"]);
    for m in [&a, &b, &c] {
        jusqua("b est maître", || maitre(m).as_deref() == Some("b"));
    }
    refuse(&b.ruche(&["node", "ordre", "b", &nom]), "R1506");
    refuse(&b.ruche(&["node", "ordre", "b", &nom, "x"]), "R1512");
    // Le registre se change sur le maître, qui n'est plus la même machine.
    let v = Machine::neuve(d.path(), "v");
    b.ok(&["node", "role", "c", "temoin"]);
    refuse(&b.ruche(&["node", "ordre", "c", "b", &nom]), "R1506");
    refuse(&b.ruche(&["node", "role", "b", "temoin"]), "R1506");
    b.ok(&["node", "add", "v", &v.carte(&[])]);
    v.ok(&["join", &b.carte(&[])]);
    jusqua("la quatrième copie", || {
        v.noeuds()
            .iter()
            .any(|n| n["nom"] == "v" && n["copie"] == "vote")
    });
}

/// Exclure deux machines coup sur coup ne fait pas perdre la majorité à celle
/// qui reste.
#[test]
fn evicting_everyone_leaves_a_working_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    for x in ["b", "c"] {
        assert!(!a.ok(&["node", "evict", x]).contains("absent"));
    }
    a.appliquer(MAISON);
    assert_eq!(votantes(&a), 1);
    for m in [&b, &c] {
        jusqua("seule", || m.noeuds().is_empty());
    }
    relier(&[&a, &b, &c], &["b", "c"]);
    // La même chose, quand elles partent d'elles-mêmes.
    jusqua("trois voix", || votantes(&a) == 3);
    b.ok(&["node", "evict", "b"]);
    c.ok(&["node", "evict", "c"]);
    a.appliquer(&espace("bureau"));
}

/// Une machine rentre dans son état d'avant quand elle sort du cluster.
#[test]
fn leaving_gives_the_old_state_back() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    b.appliquer(&espace("avant"));
    a.appliquer(&espace("commun"));
    relier(&[&a, &b], &["b"]);
    jusqua("copie faite", || {
        connait(&b, "commun") && !connait(&b, "avant")
    });
    b.ok(&["node", "evict", "b"]);
    jusqua("seule", || b.noeuds().is_empty());
    assert!(connait(&b, "avant") && !connait(&b, "commun"));
    jusqua("a seule", || a.noeuds().len() == 1);
    b.appliquer(&espace("apres"));
}

#[test]
fn a_stopping_master_names_its_successor() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, b, c) = trio_votant(d.path());
    let pid = nix::unistd::Pid::from_raw(a.child.id().cast_signed());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    a.child.wait().unwrap();
    // Bien avant une élection.
    let debut = Instant::now();
    jusqua("b est maître", || maitre(&b).as_deref() == Some("b"));
    assert!(
        debut.elapsed() < Duration::from_millis(900),
        "{:?}",
        debut.elapsed()
    );
    jusqua("c le sait", || maitre(&c).as_deref() == Some("b"));
    c.appliquer(&espace("pendant"));
}

/// Abîme, dans le journal d'une machine arrêtée, le dernier ordre qui contient
/// `texte`.
fn abimer(data: &Path, texte: &str) {
    use redb::{ReadableDatabase, ReadableTable};
    const LOG: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("log");
    let fichiers = std::fs::read_dir(data.join("state")).unwrap();
    let base = fichiers.map(|f| f.unwrap().path());
    let base = base
        .filter(|p| p.is_file())
        .max_by_key(|p| p.metadata().unwrap().len());
    let db = redb::Database::open(base.unwrap()).unwrap();
    let lu = db.begin_read().unwrap().open_table(LOG).unwrap();
    let entrees = lu.iter().unwrap().rev().map(|e| {
        let (k, v) = e.unwrap();
        (k.value(), v.value().to_vec())
    });
    let (cle, mut v) = entrees
        .into_iter()
        .find(|(_, v)| contient(v, texte))
        .unwrap();
    let i = (0..v.len())
        .find(|i| v[*i..].starts_with(texte.as_bytes()))
        .unwrap();
    v[i] ^= 1;
    drop(lu);
    let tx = db.begin_write().unwrap();
    tx.open_table(LOG).unwrap().insert(cle, &v[..]).unwrap();
    tx.commit().unwrap();
}

#[test]
fn a_damaged_copy_is_found_and_made_again() {
    let d = tempfile::tempdir().unwrap();
    let (a, mut b, c) = trio_votant(d.path());
    a.appliquer(&espace("cave"));
    jusqua("copie", || connait(&b, "cave") && connait(&c, "cave"));
    b.child.kill().unwrap();
    b.child.wait().unwrap();
    abimer(&b.data, "cave");
    let b = Machine::demarrer(b.data.clone(), b.port);
    assert!(!connait(&b, "cave"), "l'essai n'a rien abîmé");
    let debut = Instant::now();
    while !connait(&b, "cave") {
        assert!(
            debut.elapsed() < Duration::from_secs(30),
            "copie pas refaite : {:?}",
            a.noeuds()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    jusqua("b vote à nouveau", || votantes(&a) == 3);
    let journal = a.ok(&["audit", "list"]);
    assert!(journal.contains("node-copie-refaite"), "{journal}");
    assert!(b.noeuds().iter().all(|n| n["souci"].is_null()));
}

/// Met une machine à jour, comme `ruche install` : arrêt propre, autre binaire.
fn mettre_a_jour(mut m: Machine) -> Machine {
    let pid = nix::unistd::Pid::from_raw(m.child.id().cast_signed());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    m.child.wait().unwrap();
    Machine::demarrer(m.data.clone(), m.port)
}

/// Un cluster de la version publiée d'avant passe à celle-ci, une machine à la
/// fois, dans les deux ordres. `RUCHE_ANCIEN` : son binaire.
#[test]
#[ignore = "demande le binaire publié : RUCHE_ANCIEN=… cargo test -- --ignored"]
fn released_version_is_updated_one_machine_at_a_time() {
    let ancien = PathBuf::from(std::env::var("RUCHE_ANCIEN").unwrap());
    std::thread::scope(|t| {
        for ordre in [[2, 1, 0], [0, 1, 2]] {
            let ancien = &ancien;
            t.spawn(move || passer(ancien, ordre));
        }
    });
}

fn passer(ancien: &Path, ordre: [usize; 3]) {
    let d = tempfile::tempdir().unwrap();
    let mut m = ["a", "b", "c"].map(|n| Some(Machine::neuve_de(d.path(), n, Some(ancien))));
    let toutes = |m: &[Option<Machine>; 3], f: &dyn Fn(&Machine) -> bool| m.iter().flatten().all(f);
    {
        let [a, b, c] = m.each_ref().map(|m| m.as_ref().unwrap());
        a.appliquer(MAISON);
        relier(&[a, b, c], &["b", "c"]);
    }
    let placer = d.path().join("placer.toml");
    std::fs::write(&placer, service("web", Some("b"), "")).unwrap();
    let envoyer = |m: &Machine| m.ruche(&["apply", "-f", placer.to_str().unwrap()]);
    for (fait, i) in ordre.into_iter().enumerate() {
        m[i] = m[i].take().map(mettre_a_jour);
        jusqua("reliées à nouveau", || {
            toutes(&m, &|x| x.presentes() == 3)
        });
        // Pendant ce temps, la première répond toujours.
        m[0].as_ref()
            .unwrap()
            .appliquer(&espace(&format!("e{fait}")));
        // `node`, que l'ancienne perdrait en silence, attend la dernière.
        if fait == 0 && ancien.to_string_lossy().ends_with("0.4.0") {
            jusqua("refus de `node`", || {
                let o = envoyer(m[i].as_ref().unwrap());
                assert!(!o.status.success(), "accepté trop tôt");
                err(&o).contains("R1523")
            });
        }
    }
    jusqua("trois voix", || toutes(&m, &|x| votantes(x) == 3));
    for nom in ["maison", "e0", "e1", "e2"] {
        jusqua("état complet", || toutes(&m, &|x| connait(x, nom)));
    }
    // Chacune dit sa version un instant après son démarrage.
    jusqua("`node` accepté", || {
        envoyer(m[0].as_ref().unwrap()).status.success()
    });
}

fn tuer(m: &mut Machine) {
    m.child.kill().unwrap();
    m.child.wait().unwrap();
}

#[test]
fn an_isolated_machine_keeps_its_services_and_sends_stops_later() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    a.appliquer(&format!("{MAISON}[quota]\nmemory = \"64Mi\"\n"));
    // De la place pour un seul des deux.
    a.appliquer(&SERVICE.replace("\"web\"", "\"zoe\""));
    a.ok(&["stop", "zoe", "-n", "maison"]);
    a.appliquer(SERVICE);
    a.appliquer(&espace("bureau"));
    relier(&[&a, &b, &c], &["b", "c"]);
    jusqua("trois voix", || votantes(&a) == 3);
    assert!(etat(&a)["sauvegarde"].is_null());
    let (mut b, mut c) = (b, c);
    tuer(&mut b);
    tuer(&mut c);
    jusqua("sauvegarde", || !etat(&a)["sauvegarde"].is_null());
    let vu = a.ok(&["status"]);
    assert!(
        vu.contains("en sauvegarde depuis") && vu.contains("ne joint ni b ni c"),
        "{vu}"
    );
    refuse(
        &a.ruche(&["delete", "namespace", "bureau", "-n", "plateforme"]),
        "R1520",
    );
    let zoe = |ordre: &str| a.ruche(&[ordre, "zoe", "-n", "maison"]);
    refuse(&zoe("start"), "R0834");
    let dit = a.ok(&["stop", "web", "-n", "maison"]);
    assert!(dit.contains("à leur retour"), "{dit}");
    // La place rendue ici sert ici, une fois.
    assert!(zoe("start").status.success());
    refuse(&a.ruche(&["start", "web", "-n", "maison"]), "R0834");
    assert!(zoe("stop").status.success());
    let a = a.redemarrer();
    let arrete = |m: &Machine| !etat(m)["services"][0]["arrete"].is_null();
    assert!(arrete(&a), "oublié au redémarrage");
    let b = Machine::demarrer(b.data.clone(), b.port);
    jusqua("b l'apprend", || arrete(&b));
    jusqua("fin de la sauvegarde", || etat(&a)["sauvegarde"].is_null());
    a.ok(&["start", "web", "-n", "maison"]);
    jusqua("relance", || !arrete(&b) && !arrete(&a));
}

#[test]
fn a_lost_cluster_starts_again_from_one_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    a.appliquer(MAISON);
    a.appliquer(SERVICE);
    let base = SERVICE.replace("\"web\"", "\"base\"");
    a.appliquer(&format!("{base}[volumes]\ndonnees = {{ path = \"/d\" }}\n"));
    relier(&[&a, &b, &c], &["b", "c"]);
    toutes_votent(&a, [&b, &c]);
    let sauver = |m: &Machine, entree: &str| {
        let mut c = m.commande();
        c.args(["node", "sauver"]).stdin(Stdio::piped());
        let mut c = c
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Refusée avant d'avoir tout lu, elle ferme le tube.
        let _ = c.stdin.take().unwrap().write_all(entree.as_bytes());
        c.wait_with_output().unwrap()
    };
    let parts = parts(&a);
    let bonne = format!("b\n{}\n{}\n", parts[0], parts[2]);
    refuse(&sauver(&b, &bonne), "R1525");
    let (mut a, mut c) = (a, c);
    tuer(&mut a);
    tuer(&mut c);
    jusqua("sauvegarde", || !etat(&b)["sauvegarde"].is_null());
    let non = sauver(&b, &bonne.replacen('b', "x", 1));
    assert!(!non.status.success() && err(&non).contains("Rien n'a changé"));
    refuse(&sauver(&b, "b\nfausse\npart\n"), "R1401");
    assert_eq!(b.noeuds().len(), 3);

    let fait = sauver(&b, &bonne);
    assert!(fait.status.success(), "{}", err(&fait));
    let dit = String::from_utf8_lossy(&fait.stdout).into_owned();
    assert!(
        dit.contains("maison/base") && !dit.contains("maison/web"),
        "{dit}"
    );
    b.appliquer(&espace("apres"));
    let b = b.redemarrer();
    assert!(connait(&b, "maison") && connait(&b, "apres"));
    assert!(etat(&b)["sauvegarde"].is_null());
    assert_eq!(maitre(&b).as_deref(), Some("b"));

    // Une ancienne ne lui rend rien ; oubliée puis inscrite, elle le rejoint.
    let c = Machine::demarrer(c.data.clone(), c.port);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!((b.noeuds().len(), c.presentes()), (1, 1));
    c.ok(&["node", "evict", "c"]);
    relier(&[&b, &c], &["c"]);
    jusqua("c copie b", || connait(&c, "apres"));

    // La dernière machine garde l'état du cluster, pas celui d'avant.
    b.ok(&["node", "evict", "c"]);
    b.ok(&["node", "evict", "b"]);
    assert!(b.noeuds().is_empty());
    let b = b.redemarrer();
    assert!(connait(&b, "maison") && connait(&b, "apres"));
}

#[test]
fn the_interim_master_replaces_a_lost_founder() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    a.appliquer(MAISON);
    a.appliquer(SERVICE);
    let base = SERVICE.replace("\"web\"", "\"base\"");
    a.appliquer(&format!("{base}[volumes]\ndonnees = {{ path = \"/d\" }}\n"));
    relier(&[&a, &b, &c], &["b", "c"]);
    toutes_votent(&a, [&b, &c]);
    let nom = mon_nom(&a);
    a.ok(&["node", "ordre", "b", &nom, "c"]);
    jusqua("b est maître", || maitre(&b).as_deref() == Some("b"));
    refuse(&b.ruche(&["node", "evict", &nom]), "R1511");
    let mut a = a;
    tuer(&mut a);
    jusqua("a absente", || b.presentes() == 2);
    let dit = b.ok(&["node", "evict", &nom]);
    assert!(
        dit.contains("maison/base") && !dit.contains("maison/web"),
        "{dit}"
    );
    let arrete = |n: &str| {
        let vu = etat(&c)["services"].as_array().unwrap().clone();
        let s = vu.iter().find(|s| s["nom"] == n);
        !s.unwrap()["arrete"].is_null()
    };
    jusqua("c l'apprend", || arrete("base"));
    assert!(!arrete("web"));
    // Le cluster sert encore, et b peut rester la dernière.
    b.ok(&["node", "evict", "c"]);
    b.appliquer(&espace("apres"));
}

/// Attend trois voix, et que `autres` le sachent : coupées avant, elles
/// chercheraient encore l'accord de `a`.
fn toutes_votent(a: &Machine, autres: [&Machine; 2]) {
    jusqua("trois voix", || votantes(a) == 3);
    a.appliquer(&espace("temoin"));
    jusqua("sues partout", || {
        autres
            .iter()
            .all(|m| votantes(m) == 3 && connait(m, "temoin"))
    });
}

#[test]
fn a_stop_kept_in_backup_mode_yields_to_a_newer_order() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = duo(d.path());
    let c = Machine::neuve(d.path(), "c");
    a.appliquer(MAISON);
    a.appliquer(SERVICE);
    relier(&[&a, &b, &c], &["b", "c"]);
    toutes_votent(&a, [&b, &c]);
    let arrete = |m: &Machine| !etat(m)["services"][0]["arrete"].is_null();
    let (mut b, mut c) = (b, c);
    tuer(&mut b);
    tuer(&mut c);
    jusqua("sauvegarde", || !etat(&a)["sauvegarde"].is_null());
    a.ok(&["stop", "web", "-n", "maison"]);
    a.ok(&["start", "web", "-n", "maison"]);
    let mut a = a;
    tuer(&mut a);
    let b = Machine::demarrer(b.data.clone(), b.port);
    let c = Machine::demarrer(c.data.clone(), c.port);
    jusqua("nouveau maître", || maitre(&c).is_some_and(|m| m != "a"));
    jusqua("arrêté par b", || {
        b.ruche(&["stop", "web", "-n", "maison"]).status.success()
    });
    let a = Machine::demarrer(a.data.clone(), a.port);
    jusqua("a l'apprend", || arrete(&a));
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        arrete(&a) && arrete(&b),
        "l'ancien ordre est repassé devant"
    );
}

const VOLUME: &str = "[volumes.data]\npath = \"/data\"\n";

#[test]
fn services_are_placed_on_a_chosen_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio(d.path());
    let nom = mon_nom(&a);
    jusqua("copies", || {
        [&a, &b, &c]
            .iter()
            .all(|m| m.noeuds().iter().all(|n| n["copie"] != "attente"))
    });
    a.appliquer(MAISON);
    for m in ["b", "c"] {
        a.ok(&["node", "auto", m, "non"]);
    }
    a.appliquer(&service("web", None, ""));
    a.appliquer(&service("base", Some("b"), VOLUME));
    // Une machine reliée donne les ordres comme le maître.
    jusqua("maison", || connait(&b, "maison"));
    b.appliquer(&service("api", Some("c"), ""));
    appliquer_refuse(&b, &service("x", Some("pcc"), ""), "R1526");
    appliquer_refuse(&a, &service("base", Some("c"), VOLUME), "R1527");
    for m in [&a, &b, &c] {
        jusqua("placés", || {
            est_sur(m, "web", &nom) && est_sur(m, "base", "b") && est_sur(m, "api", "c")
        });
    }
    // Un autre maître ne déplace rien.
    a.ok(&["node", "ordre", "b", &nom, "c"]);
    jusqua("b maître", || maitre(&a).as_deref() == Some("b"));
    b.ok(&["node", "auto", "b", "oui"]);
    b.ok(&["node", "auto", &nom, "non"]);
    b.appliquer(&service("neuf", None, ""));
    b.appliquer(&service("web", None, ""));
    jusqua("neuf", || est_sur(&a, "neuf", "b"));
    assert!(est_sur(&a, "web", &nom) && est_sur(&b, "web", &nom));
    // Sans volume, il change de machine une fois l'autre prête.
    b.appliquer(&service("web", Some("c"), ""));
    for m in [&a, &b, &c] {
        jusqua("web sur c", || est_sur(m, "web", "c"));
    }
    // Écrit avec le choix de sa machine, il garde ses versions.
    let t = a.ok(&["historique", "web", "-n", "maison"]);
    assert!(t.lines().count() >= 3, "{t}");
    let t = a.ok(&["status"]);
    assert!(t.contains("MACHINE") && !t.contains("ne répond pas"), "{t}");
    // Un témoin ne voit pas ce que font les autres.
    b.ok(&["node", "role", "c", "temoin"]);
    jusqua("témoin", || c.ok(&["status"]).contains("n'a rien dit"));
    // Absente : son dernier état, avec son âge.
    drop(c);
    jusqua("absente", || {
        a.ok(&["status"])
            .contains("c ne répond pas : c'est son état")
    });
}

/// Comme `jusqua`, pour ce qui attend les délais longs d'un déménagement.
fn patiemment(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(
            debut.elapsed() < Duration::from_secs(120),
            "jamais : {quoi}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn aide(m: &Machine, nom: &str, machine: &str, secours: &str) -> bool {
    place(m, nom) == Some((machine.into(), Some(secours.into())))
}

#[test]
fn services_without_data_survive_the_loss_of_their_machine() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    let nom = mon_nom(&a);
    a.appliquer(MAISON);
    a.ok(&["node", "auto", &nom, "non"]);
    a.ok(&["node", "auto", "b", "non"]);
    assert!(a.ok(&["node"]).contains("ne place rien de lui-même"));
    a.appliquer(&service("web", None, ""));
    jusqua("web sur c, seule ouverte", || est_sur(&a, "web", "c"));
    a.appliquer(&service("carte", Some("c"), "").replace("[image]", "ailleurs = true\n[image]"));
    a.appliquer(&service("fixe", Some("c"), ""));
    a.appliquer(&service("base", Some("c"), VOLUME));
    jusqua("placés", || {
        ["carte", "fixe", "base"]
            .iter()
            .all(|s| est_sur(&b, s, "c"))
    });
    a.ok(&["node", "auto", "b", "oui"]);

    // Coupée net : b prend le relais, sans toucher à ce qui a des données ou
    // tient à sa machine.
    let (data, port) = (c.data.clone(), c.port);
    drop(c);
    jusqua("secours", || {
        aide(&a, "web", "c", "b") && aide(&a, "carte", "c", "b")
    });
    assert!(est_sur(&a, "fixe", "c") && est_sur(&a, "base", "c"));
    let c = Machine::demarrer(data.clone(), port);
    jusqua("retour", || {
        est_sur(&a, "web", "c") && est_sur(&a, "carte", "c")
    });

    // Longtemps absente : b les garde ; seul celui qui la nomme y revient.
    drop(c);
    patiemment("définitif", || {
        est_sur(&a, "web", "b") && est_sur(&a, "carte", "b")
    });
    let c = Machine::demarrer(data, port);
    patiemment("carte revient", || est_sur(&a, "carte", "c"));
    assert!(est_sur(&a, "web", "b"));
    assert!(est_sur(&a, "base", "c") && est_sur(&a, "fixe", "c"));
    let journal = std::fs::read_to_string(a.data.join("audit.log")).unwrap();
    for action in [
        "node-auto",
        "service-secours",
        "service-deplace",
        "service-retour",
    ] {
        assert!(journal.contains(action), "{action} absent de l'audit");
    }
    drop(c);
}

#[test]
fn the_same_file_sent_twice_at_once_has_one_place() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    a.appliquer(MAISON);
    jusqua("maison", || connait(&b, "maison") && connait(&c, "maison"));
    std::thread::scope(|s| {
        for m in [&a, &b, &c] {
            s.spawn(move || {
                for n in 0..5 {
                    m.appliquer(&service(&format!("w{n}"), None, ""));
                }
            });
        }
    });
    for n in 0..5 {
        let nom = format!("w{n}");
        jusqua("même place partout", || {
            let p = place(&a, &nom);
            p.as_ref().is_some_and(|p| p.1.is_none())
                && p == place(&b, &nom)
                && p == place(&c, &nom)
        });
    }
}

#[test]
fn an_evicted_machine_leaves_its_services_waiting() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    a.appliquer(MAISON);
    a.appliquer(&service("web", Some("c"), ""));
    a.appliquer(&service("base", Some("c"), VOLUME));
    jusqua("copie", || est_sur(&b, "base", "c"));
    drop(c);
    let t = a.ok(&["node", "evict", "c"]);
    assert!(t.contains("nulle part") && t.contains("maison/web"), "{t}");
    assert!(t.contains("à l'arrêt"), "{t}");
    let base = |m: &Machine| {
        let v = etat(m);
        let s = v["services"].as_array().unwrap().iter();
        s.clone().find(|s| s["nom"] == "base").unwrap()["arrete"].clone()
    };
    assert_eq!(base(&a), "node evict");
    // Le choix est à refaire, puis `ruche start` pour ceux qui ont des données.
    a.appliquer(&service("web", Some("b"), ""));
    a.appliquer(&service("base", Some("b"), VOLUME));
    jusqua("sur b", || {
        est_sur(&b, "web", "b") && est_sur(&b, "base", "b")
    });
    assert_eq!(base(&b), "node evict");
}

#[test]
fn a_machine_alone_has_no_other_place() {
    let d = tempfile::tempdir().unwrap();
    let a = Machine::neuve(d.path(), "a");
    a.appliquer(MAISON);
    appliquer_refuse(&a, &service("web", Some("a"), ""), "R1526");
    a.appliquer(SERVICE);
    assert_eq!(etat(&a)["services"][0]["machine"], Value::Null);
}

/// Un site par machine, chacun avec son secret : `web` sur a, `api` sur c, qui
/// est témoin. Seule a est déverrouillée.
fn avec_secrets(d: &Path) -> (Machine, Machine, Machine, Vec<String>) {
    let (a, b, c) = trio_votant(d);
    let parts = parts(&a);
    assert!(deverrouiller(&a, &parts).status.success());
    a.ok(&["node", "role", "c", "temoin"]);
    a.appliquer(&domaine());
    for (nom, node) in [("web", None), ("api", Some("c"))] {
        a.appliquer(&secret(
            &format!("jeton-{nom}"),
            &format!("valeur-de-{nom}"),
        ));
        let env = format!("[env]\nJETON = {{ secret = \"jeton-{nom}\" }}\n");
        let s = service(nom, node, &format!("{env}{VOLUME}"));
        a.appliquer(&s.replace("[image]", "ports = [80]\n[image]"));
        a.appliquer(&porte(nom));
    }
    (a, b, c, parts)
}

fn remises(m: &Machine) -> Vec<Value> {
    let t = std::fs::read_to_string(m.data.join("audit.log")).unwrap();
    let lignes = t.lines().filter_map(|l| serde_json::from_str(l).ok());
    lignes
        .filter(|v: &Value| v.to_string().contains("secret-remis"))
        .collect()
}

#[test]
fn a_witness_gets_its_secrets_without_shares() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c, parts) = avec_secrets(d.path());
    jusqua("copie", || est_sur(&c, "api", "c"));
    // Juste après la copie, c n'a pas encore compté ce qui lui manque.
    jusqua("remise", || !remises(&a).is_empty() && attend(&c) == 0);
    let vues = remises(&a);
    assert_eq!(vues.len(), 1, "{vues:?}");
    let dit = vues[0].to_string();
    assert!(dit.contains("secret/maison/jeton-api") && dit.contains("volumes/maison"));
    assert!(
        !dit.contains("jeton-web") && !dit.contains("valeur-de"),
        "{dit}"
    );
    // On ne lui demande jamais de parts.
    let v = etat(&c);
    assert_eq!(v["verrouille"], false, "{v}");
    assert!(!deverrouiller(&c, &parts).status.success());

    // Relancé, il les reçoit encore, sans personne.
    let c = c.redemarrer();
    jusqua("remise après redémarrage", || attend(&c) == 0);
    // Un secret changé lui arrive.
    a.appliquer(&secret("jeton-api", "valeur-neuve-de-api"));
    jusqua("nouvelle valeur", || remises(&a).len() == 3);
    jusqua("remise", || attend(&c) == 0);

    // Plus aucune machine déverrouillée : il attend, et le dit.
    let (a, c) = (a.redemarrer(), c.redemarrer());
    jusqua("reliées", || c.presentes() == 3);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(attend(&c), 2);
    assert!(c.ok(&["status"]).contains("attendus d'une autre machine"));
    // La seconde suffit, avec les mêmes parts ; la première reçoit alors aussi
    // les siens, sans être déverrouillée.
    assert!(deverrouiller(&b, &parts).status.success());
    jusqua("servis par b", || attend(&c) == 0 && attend(&a) == 0);
    assert_eq!(etat(&a)["verrouille"], true);

    for m in [&a, &b, &c] {
        for valeur in ["valeur-de-web", "valeur-de-api", "valeur-neuve-de-api"] {
            assert!(!sur_disque(m, valeur), "{valeur} dans {}", m.data.display());
        }
    }
    assert!(sur_disque(&c, "plateforme"), "témoin de la recherche");
    // Exclu, on sait quoi changer.
    let dit = a.ok(&["node", "evict", "c"]);
    assert!(dit.contains("secret/maison/jeton-api"), "{dit}");
    assert!(!dit.contains("jeton-web"), "{dit}");
}

#[test]
fn a_machine_turned_witness_forgets_the_master_key() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, _c) = trio_votant(d.path());
    let parts = parts(&a);
    assert!(deverrouiller(&b, &parts).status.success());
    assert_eq!(etat(&b)["verrouille"], false);
    a.ok(&["node", "role", "b", "temoin"]);
    let dit = || std::fs::read_to_string(b.data.with_extension("log")).unwrap();
    jusqua("oubliée", || dit().contains("clé maître oubliée"));
    a.ok(&["node", "role", "b", "confiance"]);
    jusqua("verrouillée", || etat(&b)["verrouille"] == true);
    assert!(deverrouiller(&b, &parts).status.success());
}

/// Un témoin piraté, avec sa vraie clé.
#[tokio::test(flavor = "multi_thread")]
async fn a_stolen_witness_gets_nothing_more() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c, _) = tokio::task::block_in_place(|| {
        let t = avec_secrets(d.path());
        jusqua("remise", || attend(&t.2) == 0);
        t
    });
    let (l, r, _tx) = pirater(c, Arc::new(Muet)).await;
    let ida = r.fondateur;
    let mut p = l.presences();
    let reliee = p.wait_for(|p| p.get(&ida).is_some_and(|p| p.reliee));
    let ok = tokio::time::timeout(Duration::from_secs(20), reliee).await;
    ok.expect("pirate relié").unwrap();
    let demander = |genre: u8, corps: Vec<u8>| {
        let l = l.clone();
        async move { l.appeler(ida, genre, corps, Duration::from_secs(5)).await }
    };
    // Quoi qu'il demande, il n'a que les siens.
    let lot = demander(6, b"secret/maison/jeton-web".to_vec())
        .await
        .unwrap();
    let lot: Value = serde_json::from_slice(&lot).unwrap();
    let noms: Vec<&String> = lot["valeurs"].as_object().unwrap().keys().collect();
    assert_eq!(noms, ["secret/maison/jeton-api"]);
    // Ce que font les autres, le certificat d'un autre site, leur compte.
    assert!(demander(5, vec![]).await.is_err());
    let depot = |label: &str| {
        let d = serde_json::json!({ "label": label, "clair": [1, 2, 3] });
        demander(7, serde_json::to_vec(&d).unwrap())
    };
    for a_autrui in [
        "acme/cert/web.example.org",
        "acme/cert/inconnu.example.org",
        "acme/compte",
        "nskey/plateforme",
    ] {
        assert!(depot(a_autrui).await.is_err(), "{a_autrui}");
    }
    // Le sien, il peut le confier, et le retrouve.
    depot("acme/cert/api.example.org").await.unwrap();
    depot("acme/compte/c").await.unwrap();
    let lot = demander(6, vec![]).await.unwrap();
    let lot: Value = serde_json::from_slice(&lot).unwrap();
    assert_eq!(lot["valeurs"].as_object().unwrap().len(), 3);
    // Et il ne remplit ni l'audit ni l'état des autres : redites, ou neuves.
    let traces = || std::fs::read_to_string(a.data.join("audit.log")).unwrap();
    let avant = traces().lines().count();
    for _ in 0..20 {
        depot("acme/compte/c").await.unwrap();
    }
    assert_eq!(traces().lines().count(), avant, "déjà rangé");
    let mut refus = 0;
    for i in 0..80u8 {
        demander(6, vec![i]).await.unwrap();
        let d = serde_json::json!({ "label": "acme/compte/c", "clair": [i] });
        let r = demander(7, serde_json::to_vec(&d).unwrap()).await;
        refus += usize::from(r.is_err());
    }
    let neuves = traces().lines().count() - avant;
    assert!(
        refus > 20 && neuves <= 110,
        "{refus} refus, {neuves} lignes"
    );
    drop(b);
}

/// Envoie tout un dossier. Une écriture sans réponse se renvoie : le même
/// dossier ne change rien de plus.
fn envoyer_ensemble(m: &Machine, dossier: &Path) -> String {
    let debut = Instant::now();
    loop {
        let mut c = m.commande();
        c.args(["apply", "--ensemble", "maison", "-f"]).arg(dossier);
        let o = c.output().unwrap();
        if o.status.success() {
            return String::from_utf8(o.stdout).unwrap();
        }
        let encore = err(&o).contains("R1521") && debut.elapsed() < Duration::from_secs(15);
        assert!(encore, "{}", err(&o));
    }
}

/// Deux machines envoient chacune leur version du même dossier, en même temps :
/// l'une passe après l'autre, entière.
#[test]
fn folders_sent_from_two_machines_do_not_mix() {
    let d = tempfile::tempdir().unwrap();
    let (a, _b, c) = trio_votant(d.path());
    // L'ordre des fichiers ne compte pas : l'entrée avant le service, et le
    // service avant son namespace.
    let dossier = |version: &str, memoire: &str| {
        let f = d.path().join(version);
        std::fs::create_dir(&f).unwrap();
        for nom in ["web", "api", "neuf"] {
            let s = service(nom, Some("b"), "[env]\n")
                .replace("64Mi", memoire)
                .replace("[image]", "ports = [80]\n[image]")
                + &format!("VERSION = \"{version}\"\n");
            std::fs::write(f.join(format!("2-{nom}.toml")), s).unwrap();
        }
        std::fs::write(f.join("1-porte.toml"), porte("web")).unwrap();
        std::fs::write(f.join("3-maison.toml"), domaine()).unwrap();
        f
    };
    let (un, deux) = (dossier("un", "64Mi"), dossier("deux", "96Mi"));
    let versions = |m: &Machine| -> BTreeSet<(String, String)> {
        let v: Value = serde_json::from_str(&m.ok(&["get", "service", "--json"])).unwrap();
        let v = v.as_array().unwrap().iter();
        let v = v.map(|s| &s["objet"]["Service"]);
        v.map(|s| (s["env"].to_string(), s["resources"].to_string()))
            .collect()
    };
    for _ in 0..5 {
        std::thread::scope(|s| {
            s.spawn(|| envoyer_ensemble(&a, &un));
            s.spawn(|| envoyer_ensemble(&c, &deux));
        });
        let fin = a.ok(&["get", "service", "--json"]);
        jusqua("même état partout", || {
            c.ok(&["get", "service", "--json"]) == fin
        });
        assert_eq!(versions(&a).len(), 1, "mélangés : {:?}", versions(&a));
    }
    jusqua("placés", || {
        est_sur(&a, "web", "b") && est_sur(&a, "neuf", "b")
    });
    let o = c.ruche(&["delete", "service", "neuf", "-n", "maison"]);
    assert!(o.status.success(), "{}", err(&o));
    jusqua("supprimé partout", || {
        a.ok(&["get", "service"]).lines().count() == 3
    });
    assert!(envoyer_ensemble(&a, &un).contains("+ service/maison/neuf"));
}

/// Un dossier entier se place d'un coup : la machine des données d'abord, le
/// reste du projet avec elles.
#[test]
fn a_whole_folder_is_placed_together() {
    let d = tempfile::tempdir().unwrap();
    let (a, b, c) = trio_votant(d.path());
    let dossier = d.path().join("maison");
    std::fs::create_dir(&dossier).unwrap();
    let base = service("base", Some("c"), VOLUME);
    let fichiers = [
        ("0", MAISON.to_owned()),
        ("1", service("api", None, "")),
        ("2", service("web", None, "")),
        ("3", base),
    ];
    for (n, t) in fichiers {
        std::fs::write(dossier.join(format!("{n}.toml")), t).unwrap();
    }
    // c vient d'entrer : elle n'a pas forcément déjà dit sa mémoire.
    jusqua("c a dit sa mémoire", || {
        let t = a.ruche(&["node", "--json"]);
        t.status.success() && etat(&a)["services"].is_array()
    });
    envoyer_ensemble(&b, &dossier);
    for m in [&a, &b, &c] {
        jusqua("ensemble sur c", || {
            ["base", "api", "web"].iter().all(|s| est_sur(m, s, "c"))
        });
    }
    // Renvoyé tel quel : rien ne bouge.
    let avant = etat(&a)["revision"].clone();
    envoyer_ensemble(&a, &dossier);
    assert_eq!(etat(&a)["revision"], avant);
}

/// Un seul service tient dans le quota, et deux machines en envoient un chacune
/// au même instant : l'une est refusée, quel que soit l'ordre.
#[test]
fn two_machines_send_for_the_last_room() {
    let d = tempfile::tempdir().unwrap();
    let (a, _b, c) = trio_votant(d.path());
    a.appliquer(&format!("{MAISON}[quota]\nmemory = \"64Mi\"\n"));
    jusqua("maison", || connait(&c, "maison"));
    let envoyer = |m: &Machine, nom: &str| {
        let f = m.data.with_extension("toml");
        std::fs::write(&f, service(nom, Some("b"), "")).unwrap();
        m.commande().args(["apply", "-f"]).arg(&f).output().unwrap()
    };
    for tour in 0..5 {
        let (un, deux) = (format!("un{tour}"), format!("deux{tour}"));
        let (x, y) = std::thread::scope(|s| {
            let x = s.spawn(|| envoyer(&a, &un));
            let y = s.spawn(|| envoyer(&c, &deux));
            (x.join().unwrap(), y.join().unwrap())
        });
        let (passe, trop) = match x.status.success() {
            true => (&un, &y),
            false => (&deux, &x),
        };
        refuse(trop, "R0834");
        let seul = |m: &Machine| {
            let liste = m.ok(&["get", "service"]);
            liste.lines().count() == 2 && liste.contains(passe.as_str())
        };
        jusqua("un seul", || seul(&a) && seul(&c));
        a.ok(&["delete", "service", passe, "-n", "maison"]);
        jusqua("supprimé", || {
            c.ok(&["get", "service"]).lines().count() != 2
        });
    }
}
