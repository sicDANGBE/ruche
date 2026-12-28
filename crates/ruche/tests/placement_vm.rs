//! Deux démons, chacun dans son réseau, avec de vrais conteneurs : la machine
//! d'un service se coupe des autres, il reste joignable.
//! Lancé dans la VM par `scripts/it-vm.sh test -p ruche --test placement_vm`.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::deux::*;
use common::*;

/// Coupe ou rétablit le câble entre les deux machines.
fn cable(etat: &str) {
    ok(Command::new("ip").args(["link", "set", "it-a", etat]));
}

fn tourne(data: &Path, nom: &str) -> bool {
    let i = instances(data);
    i.iter().any(|(id, _)| id.starts_with(&format!("{nom}-")))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_service_outlives_its_machine() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let duo = Duo::neuf().await;
    let (a, da, db) = (&duo.a, &duo.da, &duo.db);
    let objs = duo.fs.mnt.path().join("objs");
    let ns = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{}\"]\n[images]\nniveau = \"compat\"\n",
        duo.registry
    );
    let noms = dit(ruche(&a.socket, &["node", "--json"]));
    let noms: serde_json::Value = serde_json::from_str(&noms).unwrap();
    let noms = noms["noeuds"].as_array().unwrap();
    let ici = noms.iter().find(|n| n["ici"] == true).unwrap()["nom"].clone();
    let ici = ici.as_str().unwrap();

    // `site` sur a, `base` sur b, sans jamais nommer une machine.
    dit(ruche(&a.socket, &["node", "auto", "b", "non"]));
    let site = service(&duo.image, "maison/site", "");
    apply(&a.socket, &objs, &[("a.toml", ns), ("b.toml", site)]);
    dit(ruche(&a.socket, &["node", "auto", "b", "oui"]));
    dit(ruche(&a.socket, &["node", "auto", ici, "non"]));
    let base = service(&duo.image, "maison/base", "");
    apply(&a.socket, &objs, &[("c.toml", base)]);
    dit(ruche(&a.socket, &["node", "auto", ici, "oui"]));
    let site = adresse(da, "site");
    adresse(db, "base");
    let repond = || get(site, "/get/base:8080/env/MODE") == Some((200, "base".into()));
    let journaux = || format!("--- a\n{}\n--- b\n{}", log_of(da), log_of(db));
    let attendre = |quoi: &str, f: &dyn Fn() -> bool| {
        let debut = Instant::now();
        while !f() {
            assert!(
                debut.elapsed() < Duration::from_secs(180),
                "{quoi}\n{}",
                journaux()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        debut.elapsed()
    };
    attendre("site vers base", &repond);

    cable("down");
    let coupure = attendre("secours sur a", &|| tourne(da, "base") && repond());
    println!("machine perdue : base répond de nouveau après {coupure:?}");
    assert!(
        tourne(db, "base"),
        "b n'a rien à arrêter : elle sert les siens"
    );

    // Le câble revient : b reprend `base`, sans une demande ratée.
    cable("up");
    let debut = Instant::now();
    let (mut total, mut rates, mut rendu) = (0, vec![], None);
    while rendu.is_none_or(|t: Instant| t.elapsed() < Duration::from_secs(20)) {
        total += 1;
        if !repond() {
            rates.push(debut.elapsed());
        }
        if rendu.is_none() && !tourne(da, "base") {
            rendu = Some(Instant::now());
        }
        assert!(debut.elapsed() < Duration::from_secs(180), "{}", journaux());
        std::thread::sleep(Duration::from_millis(100));
    }
    println!(
        "retour : {total} demandes, {} ratées, rendu en {:?}",
        rates.len(),
        rendu.unwrap() - debut
    );
    assert!(rates.is_empty(), "{rates:?}\n{}", journaux());
    assert!(tourne(db, "base"));
    let Duo { a, b, .. } = duo;
    a.stop();
    b.stop();
}
