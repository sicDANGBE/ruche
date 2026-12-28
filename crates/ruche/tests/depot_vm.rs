//! Un service déployé puis mis à jour en poussant des commits, avec de vrais
//! conteneurs. Root requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test depot_vm`.

mod common;
#[path = "../../ruche-git/tests/support/mod.rs"]
mod git;

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_service_follows_the_commits() {
    let reg = TestRegistry::start().await;
    let image = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);

    let s = git::Serveur::new("sha1");
    // Le démon fait confiance au serveur Git d'essai.
    let lanceur = s.dir.path().join("ruche");
    let texte = format!(
        "#!/bin/sh\nSSL_CERT_FILE={} exec {} \"$@\"\n",
        s.dir.path().join("ca.pem").display(),
        bin().display()
    );
    std::fs::write(&lanceur, texte).unwrap();
    std::fs::set_permissions(&lanceur, PermissionsExt::from_mode(0o755)).unwrap();
    let d = Daemon::start_as(&lanceur, &data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let service = |version: &str, image: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\nports = [8080]\n[env]\nVERSION = \"{version}\"\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/env/VERSION\"\nport = 8080\ninterval = \"1s\"\nfailures = 2\nstart_period = \"2s\"\n[volumes.data]\npath = \"/data\"\n"
        )
    };
    let status = |args: &[&str]| {
        let o = ruche(&d.socket, args);
        String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned()
    };
    let wait = |quoi: &str, f: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !f() {
            let late = start.elapsed() > Duration::from_secs(180);
            let vus = [status(&["status"]), status(&["depot"]), log_of(&data)];
            assert!(!late, "{quoi}\n{}", vus.join("\n"));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let served = |version: &str| {
        let i = instances(&data);
        i.len() == 1 && get(i[0].1, "/env/VERSION") == Some((200, version.into()))
    };

    s.ecrire("web.toml", &service("1", &image));
    s.commit("version 1", Some("alice"));
    let demande = s.demande();
    let ns = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
    );
    // Sans jeton, ce serveur refuse : le secret suit par `secret set`.
    let depot = format!(
        "api = \"ruche/v1\"\nkind = \"depot\"\nname = \"maison\"\nnamespace = \"plateforme\"\nurl = \"{}\"\nacces = \"jeton\"\nnamespaces = [\"maison\"]\nsignatures = [\"{}\"]\n",
        demande.url, demande.signatures[0]
    );
    let jeton = format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"plateforme\"\nvaleur = \"{}\"\n",
        git::JETON
    );
    let objs = fs.mnt.path().join("objs");
    let objets = [("1.toml", ns), ("2.toml", jeton), ("3.toml", depot)];
    apply(&d.socket, &objs, &objets);
    wait("première version", &|| served("1"));

    s.ecrire("web.toml", &service("2", &image));
    s.commit("version 2", Some("alice"));
    wait("deuxième version", &|| served("2"));
    let avant = instances(&data);

    // Une image qui n'existe pas : la version 2 continue de servir, même avec un volume.
    let (nom, _) = image.split_once("@sha256:").unwrap();
    let absente = format!("{nom}@sha256:{}", "0".repeat(64));
    s.ecrire("web.toml", &service("3", &absente));
    s.commit("version 3", Some("alice"));
    wait("échec montré", &|| {
        status(&["status"]).contains("introuvable")
    });
    assert_eq!(instances(&data), avant);
    assert!(served("2"));
    // On revient en arrière par un commit de plus.
    s.git(&["revert", "--no-edit", "--no-commit", "HEAD"]);
    s.commit("retour à la version 2", Some("alice"));
    wait("retour", &|| {
        served("2") && !status(&["status"]).contains("introuvable")
    });
}
