//! Entre vrais démons reliés : une requête arrive par une machine, le service
//! est sur une autre. Sans conteneurs : un serveur du test répond à leur place.
//!
//! Avec un vrai certificat, demandé à Pebble : `RUCHE_PEBBLE=/chemin/pebble
//! cargo test -p ruche --test visiteurs -- --ignored`.

#[path = "common/noeuds.rs"]
mod noeuds;
#[path = "../../ruche-proxy/tests/support/mod.rs"]
mod proxy;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use noeuds::*;
use proxy::visites::service as serveur;
use proxy::{pebble, request};
use tokio::io::AsyncWriteExt;

/// Site `nom` de `maison` sur la machine `node`, servi au port `port`.
fn site(m: &Machine, nom: &str, node: Option<&str>, port: u16, http: &str) {
    let s = service(nom, node, "").replace("[image]", &format!("ports = [{port}]\n[image]"));
    m.appliquer(&s);
    let p = porte(nom).replace("port = 80", &format!("port = {port}"));
    m.appliquer(&p.replace("[vers]", &format!("http = \"{http}\"\n[vers]")));
}

const CLAIR: &str = "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\nhsts = false\n";

fn entree(noms: &[&str], acme: Option<(&str, &Path)>) -> Entree {
    let amonts: Vec<_> = noms
        .iter()
        .map(|n| format!("maison/{n}=127.0.0.1"))
        .collect();
    Entree {
        amonts: amonts.join(","),
        http: port_libre(),
        // Personne à cette adresse : aucune vraie autorité n'est appelée.
        annuaire: acme.map_or("https://127.0.0.1:9/dir".into(), |a| a.0.into()),
        racine: acme.map(|a| a.1.to_owned()),
        passages: String::new(),
    }
}

async fn en_clair(m: &Machine, hote: &str) -> Option<proxy::Response> {
    let port = m.entree.as_ref().unwrap().http;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    request(&mut s, hote, "/").await.ok()
}

async fn jusqua_async(quoi: &str, mut f: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("jamais : {quoi}");
}

/// Chaque site demandé par chacune des trois entrées, avec l'adresse du
/// visiteur ; puis la machine d'un site s'éteint.
#[tokio::test(flavor = "multi_thread")]
async fn every_entrance_reaches_every_site() {
    let d = tempfile::tempdir().unwrap();
    let noms = ["web", "api", "blog"];
    let e = || Some(Arc::new(entree(&noms, None)));
    let [a, b, c] = ["a", "b", "c"].map(|n| Machine::neuve_avec(d.path(), n, e()));
    relier(&[&a, &b, &c], &["b", "c"]);
    jusqua("trois voix", || votantes(&a) == 3);
    a.ok(&["node", "role", "c", "temoin"]);
    let port = serveur().await.port();
    a.appliquer(CLAIR);
    a.appliquer(&domaine());
    for (nom, node) in noms.iter().zip([None, Some("b"), Some("c")]) {
        site(&a, nom, node, port, "clair");
    }
    for m in [&a, &b, &c] {
        for nom in noms {
            let hote = format!("{nom}.example.org");
            jusqua_async(&hote, async || {
                let r = en_clair(m, &hote).await;
                r.is_some_and(|r| r.body == "x-forwarded-for: 127.0.0.1")
            })
            .await;
        }
    }
    // Un répartiteur devant `a` dit qui est le visiteur ; `b`, cachée, sert
    // toujours son réseau privé.
    let entrees = |m: &Machine| m.noeuds().iter().filter(|n| n["entree"] == true).count();
    assert_eq!(entrees(&a), 3);
    refuse(
        &a.ruche(&["node", "entree", "b", "non", "--repartiteur", "127.0.0.1"]),
        "R1530",
    );
    let dit = a.ok(&["node", "entree", "b", "non"]);
    let vues = a.noeuds();
    let moi = vues.iter().find(|n| n["ici"] == true).unwrap()["nom"].clone();
    let moi = moi.as_str().unwrap();
    assert!(dit.contains(&format!("doit mener à {moi} ou c")), "{dit}");
    a.ok(&["node", "entree", moi, "oui", "--repartiteur", "127.0.0.1"]);
    // Deux changements : le compte des entrées ne dit que l'arrivée du premier.
    jusqua("choix connu de b", || {
        entrees(&b) == 2 && b.ok(&["node"]).contains("répartiteur 127.0.0.1")
    });
    assert_eq!(en_clair(&b, "web.example.org").await.unwrap().status, 200);
    assert!(en_clair(&a, "api.example.org").await.is_none());
    let entree = SocketAddr::from(([127, 0, 0, 1], a.entree.as_ref().unwrap().http));
    let mut s = tokio::net::TcpStream::connect(entree).await.unwrap();
    s.write_all(b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c\xcb\0\x71\x09\x7f\0\0\x01\x9c\x40\0\x50")
        .await
        .unwrap();
    let r = request(&mut s, "api.example.org", "/").await.unwrap();
    assert_eq!(r.body, "x-forwarded-for: 203.0.113.9");
    a.ok(&["node", "entree", moi, "oui"]);
    // Machine qui redémarre : ses visiteurs l'attendent chez les autres.
    let (data, port, e) = (b.data.clone(), b.port, b.entree.clone());
    drop(b);
    let (r, b) = tokio::join!(
        en_clair(&a, "api.example.org"),
        tokio::task::spawn_blocking(move || Machine::demarrer_avec(data, port, None, e)),
    );
    assert_eq!(r.unwrap().status, 200);
    let b = b.unwrap();
    // Machine éteinte : une fois l'attente passée, son site répond une erreur ;
    // les autres continuent.
    drop(b);
    jusqua_async("absence", async || {
        let r = en_clair(&a, "api.example.org").await;
        r.is_some_and(|r| r.status == 502)
    })
    .await;
    for m in [&a, &c] {
        for nom in ["web", "blog"] {
            let r = en_clair(m, &format!("{nom}.example.org")).await.unwrap();
            assert_eq!(r.status, 200);
        }
    }
    // Un nom ne se partage pas entre deux machines.
    let p = porte("api").replace("api.example.org", "web.example.org");
    appliquer_refuse(&a, &p.replace("\"/\"", "\"/api\""), "R1528");
}

/// Le DNS désigne une machine, le site est sur une autre : son certificat
/// s'obtient à travers la première, qui ne le reçoit jamais. Celui d'un témoin
/// survit à son redémarrage sans que personne lui donne de clé.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "demande Pebble : RUCHE_PEBBLE=/chemin/pebble"]
async fn certificates_are_obtained_where_the_site_is() {
    let d = tempfile::tempdir().unwrap();
    let https = port_libre();
    let p = pebble::pebble(https).await.expect("RUCHE_PEBBLE");
    let racine = d.path().join("racine.pem");
    std::fs::write(&racine, p.pki.root_pem()).unwrap();
    let noms = ["web", "api", "blog"];
    let e = || Some(Arc::new(entree(&noms, Some((&p.dir_url, &racine)))));
    // `a` est la seule que le DNS désigne.
    let a = Machine::neuve_au_port(d.path(), "a", https, e());
    let [b, c] = ["b", "c"].map(|n| Machine::neuve_avec(d.path(), n, e()));
    relier(&[&a, &b, &c], &["b", "c"]);
    jusqua("trois voix", || votantes(&a) == 3);
    a.ok(&["node", "role", "c", "temoin"]);
    let parts = parts(&a);
    assert!(deverrouiller(&a, &parts).status.success());
    let port = serveur().await.port();
    a.appliquer(&domaine());
    // `b` reste verrouillée : elle ne demande rien.
    site(&a, "api", Some("c"), port, "refuse");
    site(&a, "web", None, port, "refuse");
    site(&a, "blog", Some("b"), port, "refuse");
    let https_ok = async |m: &Machine, nom: &str| {
        let c = p.visiteur().await;
        let adresse: SocketAddr = m.adresse().parse().unwrap();
        c.get(adresse, &format!("{nom}.example.org"), "/").await
    };
    for m in [&a, &b, &c] {
        for nom in ["web", "api"] {
            jusqua_async(nom, async || https_ok(m, nom).await.is_ok()).await;
        }
    }
    let r = https_ok(&b, "api").await.unwrap();
    assert_eq!(r.body, "x-forwarded-for: 127.0.0.1");
    assert!(https_ok(&a, "blog").await.is_err());
    assert!(deverrouiller(&b, &parts).status.success());
    jusqua_async("blog", async || https_ok(&a, "blog").await.is_ok()).await;

    // Chaque clé n'est que sur sa machine, sauf scellée.
    for m in [&a, &b, &c] {
        assert!(!sur_disque(m, "PRIVATE KEY"));
    }
    // Un certificat par site : aucun n'est redemandé par une autre machine, ni
    // après un redémarrage du témoin, qui le reçoit de `a`.
    let obtenus = |m: &Machine| {
        let t = std::fs::read_to_string(m.data.with_extension("log")).unwrap();
        t.matches("certificat obtenu").count()
    };
    assert_eq!([&a, &b, &c].map(obtenus), [1, 1, 1]);
    jusqua("certificat confié", || attend(&c) == 0);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let c = c.redemarrer();
    jusqua_async("api après redémarrage", async || {
        https_ok(&a, "api").await.is_ok()
    })
    .await;
    assert_eq!(obtenus(&c), 0, "journal neuf, rien redemandé");

    // Témoin seul, personne de déverrouillé : il obtient un certificat neuf et
    // le garde en mémoire jusqu'à pouvoir le confier.
    let (a, b) = (a.redemarrer(), b.redemarrer());
    jusqua("reliées, avec un maître", || {
        [&a, &b, &c]
            .iter()
            .all(|m| m.presentes() == 3 && maitre(m).is_some())
    });
    a.appliquer(
        &porte("neuf")
            .replace("port = 80", &format!("port = {port}"))
            .replace("service = \"neuf\"", "service = \"api\""),
    );
    jusqua_async("nouveau nom", async || https_ok(&b, "neuf").await.is_ok()).await;
    assert!(deverrouiller(&a, &parts).status.success());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let c = c.redemarrer();
    jusqua_async("confié puis rendu", async || {
        https_ok(&a, "neuf").await.is_ok()
    })
    .await;
    assert_eq!(obtenus(&c), 0);
}
