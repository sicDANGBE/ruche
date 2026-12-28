//! Tâches planifiées, avec de vrais conteneurs. Root requis : lancé dans la VM
//! par `scripts/it-vm.sh test -p ruche --test tache`.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;
use serde_json::Value;

fn cgroups() -> Vec<String> {
    let all = std::fs::read_dir(CGROUP).into_iter().flatten().flatten();
    let noms = all.map(|e| e.file_name().to_string_lossy().into_owned());
    noms.filter(|n| n.contains("tache")).collect()
}

fn reste(data: &Path) -> Vec<String> {
    let all = std::fs::read_dir(data.join("instances"));
    let noms = all.into_iter().flatten().flatten();
    noms.map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn tasks_run_on_time_one_at_a_time_and_leave_nothing() {
    let reg = TestRegistry::start().await;
    let outils = [
        "/bin/sh",
        "/bin/sleep",
        "/bin/date",
        "/bin/cat",
        "/usr/bin/getent",
    ];
    let image = tools_image(&reg, "outils", &outils);
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let objs = fs.mnt.path().join("objs");
    let shares = init(&data);
    let mut d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let tache = |nom: &str, script: &str, horaire: &str, plus: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"{nom}\"\nnamespace = \"maison\"\ncommand = [\"/bin/sh\", \"-c\", {script:?}]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[horaire]\n{horaire}\n{plus}"
        )
    };
    let nuit = "heure = \"03:00\"\nfuseau = \"Europe/Paris\"\njours = [\"lundi\"]";
    apply(
        &d.socket,
        &objs,
        &[
            ("a.toml", format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            )),
            ("s.toml", "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle\"\nnamespace = \"maison\"\ngenerer = 24\n".into()),
            ("b.toml", tache(
                "minute",
                "date >> /data/passages; echo passage; cat /data/passages; test -n \"$CLE\" || exit 9",
                "toutes_les = \"1m\"",
                "[env]\nCLE = { secret = \"cle\" }\n[volumes.data]\npath = \"/data\"\n",
            )),
            ("c.toml", tache("echec", "echo casse >&2; exit 3", nuit, "")),
            ("d.toml", tache("longue", "echo debut; sleep 600", &format!("{nuit}\nduree_max = \"10s\""), "")),
            ("e.toml", tache("lente", "echo debut; sleep 25; echo fin", nuit, "")),
        ],
    );
    let run = |d: &Daemon, args: &[&str]| {
        let o = ruche(&d.socket, args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?} : {err}");
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let etat = |d: &Daemon, nom: &str| -> Value {
        let v = run(d, &["tache", nom, "-n", "maison", "--json"]);
        serde_json::from_str::<Value>(&v).unwrap()["etat"].clone()
    };
    let attendre = |d: &Daemon, quoi: &str, f: &dyn Fn(&Value) -> bool, nom: &str| {
        let start = Instant::now();
        loop {
            let e = etat(d, nom);
            if f(&e) {
                return e;
            }
            let tard = start.elapsed() > Duration::from_secs(180);
            assert!(!tard, "{quoi} : {e}\n{}", log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let finie = |e: &Value| !e["resultats"].as_array().unwrap().is_empty();

    // À l'heure dite : à la minute ronde.
    let e = attendre(&d, "premier passage", &finie, "minute");
    let r = &e["resultats"][0];
    assert_eq!(r["issue"], "reussie", "{e}\n{}", log_of(&data));
    let (prevu, debut) = (r["prevu"].as_i64().unwrap(), r["debut"].as_i64().unwrap());
    assert!(prevu % 60 == 0 && debut - prevu <= 5, "{e}");
    println!("départ {} s après l'heure dite", debut - prevu);
    // Son journal reste lisible une fois finie.
    let l = run(&d, &["logs", "minute", "-n", "maison"]);
    assert!(l.contains("passage"), "{l}");

    // À la demande, avec un échec expliqué.
    println!("{}", run(&d, &["tache", "lancer", "echec", "-n", "maison"]));
    let e = attendre(&d, "échec", &finie, "echec");
    assert_eq!(e["resultats"][0]["issue"]["echec"]["code"], 3, "{e}");
    let l = run(&d, &["logs", "echec", "-n", "maison"]);
    assert!(l.contains("casse"), "{l}");

    // Bornée dans le temps.
    run(&d, &["tache", "lancer", "longue", "-n", "maison"]);
    let e = attendre(&d, "trop longue", &finie, "longue");
    let r = &e["resultats"][0];
    assert_eq!(r["issue"], "trop_longue", "{e}");
    let dure = r["fin"].as_i64().unwrap() - r["debut"].as_i64().unwrap();
    assert!((10..=25).contains(&dure), "{e}");

    // Ruche redémarre pendant qu'elle tourne : elle va au bout, une seule fois.
    run(&d, &["tache", "lancer", "lente", "-n", "maison"]);
    let en_cours = |e: &Value| !e["en_cours"].is_null();
    let avant = attendre(&d, "lente en cours", &en_cours, "lente");
    let deux = ruche(&d.socket, &["tache", "lancer", "lente", "-n", "maison"]);
    assert!(!deux.status.success(), "lancée deux fois");
    println!("{}", run(&d, &["status"]));
    d.stop();
    d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let e = attendre(&d, "lente finie", &finie, "lente");
    let r = &e["resultats"][0];
    assert_eq!(r["issue"], "reussie", "{e}\n{}", log_of(&data));
    assert_eq!(r["debut"], avant["en_cours"]["debut"], "{e}");
    assert_eq!(e["resultats"].as_array().unwrap().len(), 1, "{e}");

    // Suspendue pendant qu'elle tourne : arrêtée, puis reprise.
    run(&d, &["tache", "lancer", "lente", "-n", "maison"]);
    attendre(&d, "lente relancée", &en_cours, "lente");
    println!("{}", run(&d, &["stop", "lente", "-n", "maison"]));
    let e = attendre(&d, "lente arrêtée", &|e| e["en_cours"].is_null(), "lente");
    assert_eq!(e["resultats"][0]["issue"], "arretee", "{e}");
    assert!(e["prochain"].is_null(), "{e}");
    println!("{}", run(&d, &["start", "lente", "-n", "maison"]));

    // Le volume garde les passages d'avant, et rien d'autre ne traîne.
    let deux = |e: &Value| e["resultats"].as_array().unwrap().len() >= 2;
    let e = attendre(&d, "deuxième passage", &deux, "minute");
    let bons = e["resultats"].as_array().unwrap().iter();
    let bons = bons.filter(|r| r["issue"] == "reussie").count();
    let l = run(&d, &["logs", "minute", "-n", "maison"]);
    let dates = l.lines().filter(|l| l.contains("UTC")).count();
    assert!(bons >= 2 && dates == bons, "{bons} passages :\n{l}\n{e}");
    let start = Instant::now();
    while !cgroups().is_empty() || !instances(&data).is_empty() {
        let tard = start.elapsed() > Duration::from_secs(30);
        assert!(!tard, "reste : {:?} {:?}", cgroups(), reste(&data));
        std::thread::sleep(Duration::from_millis(300));
    }
    println!("reste des dossiers : {:?}", reste(&data));
    println!("{}", run(&d, &["status"]));
    println!("{}", run(&d, &["tache", "minute", "-n", "maison"]));
    println!("{}", run(&d, &["get", "tache", "minute", "-n", "maison"]));
    for nom in ["minute", "echec", "longue", "lente"] {
        run(&d, &["delete", "tache", nom, "-n", "maison"]);
    }
    assert!(run(&d, &["status"]).contains("Aucun service déclaré"));
    d.stop();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_task_alone_in_its_project_finds_the_team_at_once() {
    let reg = TestRegistry::start().await;
    let outils = ["/bin/sh", "/bin/sleep", "/bin/date", "/usr/bin/getent"];
    let image = tools_image(&reg, "outils", &outils);
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let projet = |nom: &str, dans: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"{dans}\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
        )
    };
    let fin =
        format!("[image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n");
    apply(
        &d.socket,
        &fs.mnt.path().join("objs"),
        &[
            ("a.toml", projet("maison", "plateforme")),
            ("b.toml", projet("web", "maison")),
            (
                "c.toml",
                format!(
                    "api = \"ruche/v1\"\nkind = \"service\"\nname = \"cache\"\nnamespace = \"maison\"\nexport = true\nports = [8080]\ncommand = [\"/bin/sleep\", \"3600\"]\n{fin}[probe]\nexec = [\"/bin/date\"]\n"
                ),
            ),
            // Pas de deuxième chance : une tâche ratée n'est pas relancée.
            (
                "d.toml",
                format!(
                    "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"copie\"\nnamespace = \"maison/web\"\ncommand = [\"/usr/bin/getent\", \"ahostsv4\", \"cache.maison.ruche.internal\"]\n{fin}[horaire]\nheure = \"03:00\"\nfuseau = \"Europe/Paris\"\njours = [\"lundi\"]\n"
                ),
            ),
        ],
    );
    // Entre deux lancements, le projet n'a plus rien sur la machine.
    for n in 1..=4 {
        let lancee = ruche(&d.socket, &["tache", "lancer", "copie", "-n", "maison/web"]);
        assert!(lancee.status.success(), "{lancee:?}");
        let start = Instant::now();
        let e = loop {
            let o = ruche(&d.socket, &["tache", "copie", "-n", "maison/web", "--json"]);
            let v: Value = serde_json::from_slice(&o.stdout).unwrap();
            let finies = v["etat"]["resultats"].as_array().map_or(0, Vec::len);
            if finies == n {
                break v["etat"].clone();
            }
            let tard = start.elapsed() > Duration::from_secs(120);
            assert!(!tard, "{}", log_of(&data));
            std::thread::sleep(Duration::from_millis(300));
        };
        let l = ruche(&d.socket, &["logs", "copie", "-n", "maison/web"]);
        let l = String::from_utf8_lossy(&l.stdout).into_owned();
        let tous = e["resultats"].as_array().unwrap();
        println!("{:?} {l}{e}", start.elapsed());
        let bon = tous.iter().all(|r| r["issue"] == "reussie");
        assert!(bon, "{l}\n{e}\n{}", log_of(&data));
    }
    d.stop();
}
