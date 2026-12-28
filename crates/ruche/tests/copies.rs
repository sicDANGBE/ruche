//! Copies, historique et retour avec de vrais conteneurs. Root requis : lancé
//! dans la VM par `scripts/it-vm.sh test -p ruche --test copies`.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

fn visit(host: &str) -> Option<(u16, String)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", 80)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    write!(
        s,
        "GET /env/VERSION HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut b = String::new();
    s.read_to_string(&mut b).ok()?;
    let status = b.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, b.split_once("\r\n\r\n")?.1.to_owned()))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_killed_copy_and_updates_lose_no_visit() {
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

    let web = |version: &str, probe: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\nports = [8080]\ncopies = 2\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[env]\nVERSION = \"{version}\"\n[probe]\nhttp = \"{probe}\"\nport = 8080\ninterval = \"1s\"\nstart_period = \"3s\"\n"
        )
    };
    apply(
        &d.socket,
        &objs,
        &[
            // Pour des visites sans certificat.
            ("p.toml", "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\nhsts = false\nlimite_par_ip = 0\n".into()),
            ("a.toml", format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\ndomaines = [\"web.test\"]\n[images]\nniveau = \"compat\"\n"
            )),
            ("b.toml", web("un", "/")),
            ("c.toml", "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"web\"\nnamespace = \"maison\"\n[ecoute]\ntype = \"https\"\nhote = \"web.test\"\nhttp = \"clair\"\n[vers]\nservice = \"web\"\nport = 8080\n".into()),
        ],
    );
    let run = |args: &[&str]| {
        let o = ruche(&d.socket, args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?} : {err}");
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let wait = |why: &str, what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() {
            let late = start.elapsed() > Duration::from_secs(180);
            assert!(!late, "{why}\n{}\n{}", run(&["status"]), log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let two = |version: &str| {
        let all = instances(&data);
        all.len() == 2
            && all
                .iter()
                .all(|(_, a)| get(*a, "/env/VERSION").is_some_and(|r| r.1 == version))
            && run(&["status"]).matches("(prête)").count() == 2
    };
    wait("deux copies", &|| two("un"));
    wait("site ouvert", &|| {
        visit("web.test") == Some((200, "un".into()))
    });

    let stop = AtomicBool::new(false);
    let (seen, lost) = (AtomicU32::new(0), AtomicU32::new(0));
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                match visit("web.test") {
                    Some((200, _)) => seen.fetch_add(1, Ordering::Relaxed),
                    r => {
                        println!("visite perdue : {r:?}");
                        lost.fetch_add(1, Ordering::Relaxed)
                    }
                };
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        // Les visites s'arrêtent même si la suite échoue.
        struct End<'a>(&'a AtomicBool);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _end = End(&stop);

        let before: BTreeMap<_, _> = instances(&data).into_iter().collect();
        let killed = before.keys().next().unwrap();
        let pid = std::fs::read_to_string(data.join("instances").join(killed).join("pid"));
        let pid = pid.unwrap_or_else(|e| {
            let dir = data.join("instances").join(killed);
            let all: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|f| f.file_name())
                .collect();
            panic!("{e} : {all:?}")
        });
        ok(std::process::Command::new("kill").args(["-9", pid.trim()]));
        wait("copie refaite", &|| {
            two("un") && !instances(&data).iter().any(|(i, _)| i == killed)
        });
        assert!(
            instances(&data).iter().any(|(i, _)| before.contains_key(i)),
            "l'autre copie n'a pas bougé"
        );
        println!(
            "copie tuée : {} vues, {} perdues",
            seen.load(Ordering::Relaxed),
            lost.load(Ordering::Relaxed)
        );

        apply(&d.socket, &objs, &[("b.toml", web("deux", "/"))]);
        wait("mise à jour", &|| two("deux"));
        let h = run(&["historique", "web", "-n", "maison"]);
        assert!(h.lines().nth(1).unwrap().contains("env (déclarée)"), "{h}");
        run(&["revenir", "web", "-n", "maison"]);
        wait("retour", &|| two("un"));
        println!(
            "mises à jour : {} vues, {} perdues",
            seen.load(Ordering::Relaxed),
            lost.load(Ordering::Relaxed)
        );

        // Jamais prête : l'ancienne reste, en deux copies.
        apply(&d.socket, &objs, &[("b.toml", web("trois", "/absent"))]);
        wait("échec dit", &|| {
            run(&["status"]).contains("mise à jour en échec")
        });
        wait("deux anciennes", &|| two("un"));
    });
    println!(
        "{}\n{}",
        run(&["status"]),
        run(&["historique", "web", "-n", "maison"])
    );
    println!("{}", log_of(&data));
    assert!(seen.load(Ordering::Relaxed) > 100);
    assert_eq!(lost.load(Ordering::Relaxed), 0);
}
