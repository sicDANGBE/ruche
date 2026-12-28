//! Les deux sondes avec de vrais conteneurs : une base arrêtée ne fait
//! relancer personne. Root requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test sondes`.

mod common;

use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_stopped_database_restarts_nobody() {
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let service = |name: &str, probes: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"maison\"\nports = [8080]\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n{probes}"
        )
    };
    apply(
        &d.socket,
        &fs.mnt.path().join("objs"),
        &[
            (
                "a.toml",
                format!(
                    "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
                ),
            ),
            (
                "base.toml",
                service("base", "[probe]\nhttp = \"/\"\nport = 8080\n"),
            ),
            // En bonne santé tant qu'il joint la base ; prêt quand le fichier est là.
            (
                "web.toml",
                service(
                    "web",
                    "[demarrage]\nhttp = \"/read/tmp/pret\"\nport = 8080\nmax = \"10m\"\n[probe]\nexec = [\"/probe\", \"__probe\", \"fetch\", \"base\", \"8080\", \"/\"]\ninterval = \"1s\"\ntimeout = \"5s\"\n",
                ),
            ),
        ],
    );
    let status = || {
        let o = ruche(&d.socket, &["status"]);
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let wait = |what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() {
            let late = start.elapsed() > Duration::from_secs(180);
            assert!(!late, "{}\n{}", status(), log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let find = |name: &str| {
        let all = instances(&data);
        all.into_iter().find(|(id, _)| id.starts_with(name))
    };
    let line = |name: &str| {
        let s = status();
        let l = s.lines().find(|l| l.contains(&format!("maison/{name}")));
        l.unwrap_or_default().to_owned()
    };
    let said = |what: &str| log_of(&data).contains(what);

    wait(&|| said("maison/base : 1 instance prête"));
    wait(&|| find("web-").is_some_and(|(_, a)| get(a, "/").is_some()));
    let web = find("web-").unwrap();
    std::thread::sleep(Duration::from_secs(5));
    assert!(!said("maison/web : 1 instance prête"), "prête trop tôt");
    assert_eq!(get(web.1, "/write/tmp/pret").unwrap().0, 200);
    wait(&|| said("maison/web : 1 instance prête"));

    let order = |what: &str| {
        let out = ruche(&d.socket, &[what, "base", "-n", "maison"]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
    };
    order("stop");
    wait(&|| said("ne reçoit plus de visiteurs"));
    wait(&|| line("web").contains("ne répond plus"));
    std::thread::sleep(Duration::from_secs(60));
    assert_eq!(find("web-").as_ref(), Some(&web), "relancée");

    order("start");
    wait(&|| said("répond de nouveau"));
    assert_eq!(find("web-").as_ref(), Some(&web), "relancée");
    println!("{}\n{}", status(), log_of(&data));
}
