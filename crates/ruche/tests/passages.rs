//! Entre vrais démons reliés : un service en appelle un autre, sur une autre
//! machine. Sans conteneurs : des serveurs du test répondent à leur place.

#[path = "common/noeuds.rs"]
mod noeuds;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use noeuds::*;

/// Répète ce qu'il reçoit, précédé de son nom.
fn echo(nom: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            std::thread::spawn(move || {
                let _ = s.write_all(nom.as_bytes());
                let mut r = s.try_clone().unwrap();
                let _ = std::io::copy(&mut r, &mut s);
                let _ = s.shutdown(Shutdown::Write);
            });
        }
    });
    port
}

fn ouvrir(port: u16) -> TcpStream {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

/// Ce que répond le service à `question` ; vide s'il ne se joint pas.
fn demander(port: u16, question: &[u8]) -> Vec<u8> {
    let mut s = ouvrir(port);
    let mut recu = Vec::new();
    let _ = s.write_all(question);
    let _ = s.shutdown(Shutdown::Write);
    let _ = s.read_to_end(&mut recu);
    recu
}

fn entree(amonts: &str, passages: &[(&str, u16, u16)]) -> Option<Arc<Entree>> {
    let p = passages.iter().map(|(p, a, b)| format!("{p}:{a}={b}"));
    Some(Arc::new(Entree {
        amonts: amonts.into(),
        http: port_libre(),
        annuaire: "https://127.0.0.1:9/dir".into(),
        racine: None,
        passages: p.collect::<Vec<_>>().join(","),
    }))
}

#[test]
fn services_call_each_other_across_machines() {
    let d = tempfile::tempdir().unwrap();
    let (base, site) = (echo("base "), echo("site "));
    let [vers_base, vers_site, ferme, etranger, ici] = [(); 5].map(|()| port_libre());
    let ea = entree(
        "maison/base=127.0.0.1",
        &[
            ("maison>maison/site", site, vers_site),
            ("maison>maison/base", base, ici),
        ],
    );
    let eb = entree(
        "maison/site=127.0.0.1",
        &[
            ("maison>maison/base", base, vers_base),
            ("maison>maison/base", base + 1, ferme),
            ("maison/autre>maison/base", base, etranger),
        ],
    );
    let a = Machine::neuve_avec(d.path(), "a", ea);
    let b = Machine::neuve_avec(d.path(), "b", eb);
    relier(&[&a, &b], &["b"]);
    a.appliquer(MAISON);
    let avec = |nom, node, port: u16| {
        service(nom, node, "").replace("[image]", &format!("ports = [{port}]\n[image]"))
    };
    a.appliquer(&avec("base", None, base));
    // `b` ne fait rien tourner de `maison` : elle n'a rien à y demander.
    jusqua("base connue de b", || {
        b.ok(&["get", "service"]).contains("base")
    });
    assert_eq!(demander(vers_base, b"?"), b"");
    a.appliquer(&avec("site", Some("b"), site));

    // Dans les deux sens, et sur place.
    let gros = vec![7; 3 << 20];
    jusqua("site vers base", || demander(vers_base, b"?") == b"base ?");
    let recu = demander(vers_base, &gros);
    assert!(recu.len() == gros.len() + 5 && recu.ends_with(&gros));
    assert_eq!(demander(vers_site, b"!"), b"site !");
    assert_eq!(demander(ici, b"."), b"base .");

    // Ni un port non déclaré, ni un autre projet.
    assert_eq!(demander(ferme, b"?"), b"");
    assert_eq!(demander(etranger, b"?"), b"");
    let journal = std::fs::read_to_string(b.data.with_extension("log")).unwrap();
    assert!(journal.contains("n'est pas dans ses `ports`"), "{journal}");
    assert!(journal.contains("ce projet n'y a pas droit"), "{journal}");

    // Un port retiré coupe la connexion déjà ouverte.
    let mut s = ouvrir(vers_base);
    let mut nom = [0; 5];
    s.read_exact(&mut nom).unwrap();
    a.appliquer(&avec("base", None, 1));
    assert_eq!(s.read(&mut nom).unwrap(), 0);
    a.appliquer(&avec("base", None, base));

    // Machine du service qui redémarre : la connexion l'attend.
    jusqua("retour", || demander(vers_site, b"!") == b"site !");
    let b = b.redemarrer();
    assert_eq!(demander(vers_site, b"!"), b"site !");
    // Éteinte : la connexion est coupée, sans attendre sans fin.
    let mut s = ouvrir(vers_site);
    s.read_exact(&mut nom).unwrap();
    drop(b);
    assert_eq!(s.read(&mut nom).unwrap(), 0);
}

#[test]
fn a_task_calls_a_service_of_another_machine() {
    let d = tempfile::tempdir().unwrap();
    let (base, vers_base) = (echo("base "), port_libre());
    let ea = entree("maison/base=127.0.0.1", &[]);
    let eb = entree("", &[("maison>maison/base", base, vers_base)]);
    let a = Machine::neuve_avec(d.path(), "a", ea);
    let b = Machine::neuve_avec(d.path(), "b", eb);
    relier(&[&a, &b], &["b"]);
    a.appliquer(MAISON);
    let ports = format!("ports = [{base}]\n[image]");
    a.appliquer(&service("base", None, "").replace("[image]", &ports));
    jusqua("base connue de b", || {
        b.ok(&["get", "service"]).contains("base")
    });
    // `b` ne fait tourner que la tâche.
    let tache = service("copie", Some("b"), "").replace("\"service\"", "\"tache\"");
    let tache = tache.split("[probe]").next().unwrap().to_owned();
    a.appliquer(&(tache + "[horaire]\ntoutes_les = \"1h\"\n"));
    jusqua("copie vers base", || demander(vers_base, b"?") == b"base ?");
}
