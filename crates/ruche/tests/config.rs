//! Objet `config` avec un vrai conteneur : fichiers et variables reçus,
//! remplacement quand ils changent, retour arrière. Root requis : lancé dans
//! la VM par `scripts/it-vm.sh test -p ruche --test config`.

mod common;

use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_service_follows_its_config() {
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let objs = fs.mnt.path().join("objs");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let ns = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
    );
    // En bonne santé si le fichier `vivant` est là.
    let service = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\nports = [8080]\nenv_de = [\"reglages\"]\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/read/etc/app/vivant\"\nport = 8080\ninterval = \"1s\"\nfailures = 2\nstart_period = \"2s\"\n[configs]\nreglages = \"/etc/app\"\n"
    );
    let config = |langue: &str, vivant: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"maison\"\n[fichiers]\n\"app.toml\" = {{ depuis = \"app.toml\" }}\n{vivant} = \"oui\"\n[valeurs]\nLANGUE = \"{langue}\"\n"
        )
    };
    // `app.toml` est un réglage, pas un objet : le dossier entier s'envoie.
    let send = |text: &str, config: String| {
        std::fs::create_dir_all(&objs).unwrap();
        for (name, body) in [
            ("a.toml", ns.as_str()),
            ("app.toml", text),
            ("b.toml", service.as_str()),
            ("c.toml", config.as_str()),
        ] {
            std::fs::write(objs.join(name), body).unwrap();
        }
        let out = ruche(&d.socket, &["apply", "-f", objs.to_str().unwrap()]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        assert!(!err.contains("error"), "{err}");
    };
    let served = |text: &str, langue: &str| {
        instances(&data).iter().any(|(_, a)| {
            let file = get(*a, "/read/etc/app/app.toml");
            let env = get(*a, "/env/LANGUE");
            file == Some((200, text.into())) && env == Some((200, langue.into()))
        })
    };
    let status = || {
        let o = ruche(&d.socket, &["status"]);
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let wait = |what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() {
            let late = start.elapsed() > Duration::from_secs(120);
            assert!(!late, "{}\n{}", status(), log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let alone = || instances(&data).len() == 1;

    send("couleur = \"bleu\"\n", config("fr", "vivant"));
    wait(&|| served("couleur = \"bleu\"\n", "fr") && alone());
    let first = instances(&data);

    send("couleur = \"vert\"\n", config("en", "vivant"));
    wait(&|| served("couleur = \"vert\"\n", "en") && alone());
    let second = instances(&data);
    assert_ne!(first[0].0, second[0].0, "instance non remplacée");

    // Mauvais réglage : la version saine reste, avec ses propres réglages.
    send("couleur = \"rouge\"\n", config("de", "mort"));
    wait(&|| status().contains("la version précédente reste en service"));
    wait(&alone);
    assert_eq!(instances(&data), second);
    assert!(served("couleur = \"vert\"\n", "en"));

    let out = ruche(&d.socket, &["delete", "config", "reglages", "-n", "maison"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success() && err.contains("sert à : web"),
        "{err}"
    );
}
