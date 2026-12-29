//! Quota d'équipe avec de vrais conteneurs. Root requis : lancé dans la VM
//! par `scripts/it-vm.sh test -p ruche --test quotas`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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

/// Les visites s'arrêtent même si l'essai échoue.
struct End<'a>(&'a AtomicBool);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_full_team_updates_one_service_at_a_time() {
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

    let service = |name: &str, version: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"equipe\"\nports = [8080]\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"200Mi\"\n[env]\nVERSION = \"{version}\"\n[probe]\nhttp = \"/\"\nport = 8080\ninterval = \"1s\"\nstart_period = \"3s\"\n"
        )
    };
    let porte = |name: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{name}\"\nnamespace = \"equipe\"\n[ecoute]\ntype = \"https\"\nhote = \"{name}.test\"\nhttp = \"clair\"\n[vers]\nservice = \"{name}\"\nport = 8080\n"
        )
    };
    apply(
        &d.socket,
        &objs,
        &[
            ("p.toml", "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\nhsts = false\nlimite_par_ip = 0\n".into()),
            ("a.toml", format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"equipe\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\ndomaines = [\"a.test\", \"b.test\"]\n[images]\nniveau = \"compat\"\n[quota]\nmemory = \"512Mi\"\n"
            )),
        ],
    );
    let run = |args: &[&str]| {
        let o = ruche(&d.socket, args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?} : {err}");
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let refused = |args: &[&str]| {
        let o = ruche(&d.socket, args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && err.contains("R0834"), "{err}");
        println!("{err}");
    };
    let wait = |why: &str, what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() {
            let late = start.elapsed() > Duration::from_secs(180);
            assert!(!late, "{why}\n{}\n{}", run(&["status"]), log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };

    // Les trois d'un coup : rien ne passe. Un par un : le troisième est de trop.
    let trio = fs.mnt.path().join("trio");
    std::fs::create_dir(&trio).unwrap();
    for n in ["a", "b", "c"] {
        std::fs::write(trio.join(format!("{n}.toml")), service(n, "un")).unwrap();
    }
    let trio = trio.to_str().unwrap();
    refused(&["apply", "-f", trio, "--ensemble", "trio"]);
    assert!(instances(&data).is_empty());
    let files = [
        ("a.toml", service("a", "un")),
        ("b.toml", service("b", "un")),
        ("pa.toml", porte("a")),
        ("pb.toml", porte("b")),
    ];
    apply(&d.socket, &objs, &files);
    refused(&["apply", "-f", &format!("{trio}/c.toml")]);
    let served = |v: &str| {
        ["a", "b"]
            .iter()
            .all(|n| visit(&format!("{n}.test")) == Some((200, v.into())))
    };
    wait("deux services", &|| {
        served("un") && instances(&data).len() == 2
    });
    println!("{}", run(&["quota"]));
    assert!(run(&["quota", "equipe"]).contains("400 Mio"));

    // Deux mises à jour envoyées ensemble : jamais plus d'une instance de trop.
    let stop = AtomicBool::new(false);
    let (seen, lost) = (AtomicU32::new(0), AtomicU32::new(0));
    let most = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for host in ["a.test", "b.test"] {
            let (stop, seen, lost) = (&stop, &seen, &lost);
            s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match visit(host) {
                        Some((200, _)) => seen.fetch_add(1, Ordering::Relaxed),
                        r => {
                            println!("visite perdue : {host} {r:?}");
                            lost.fetch_add(1, Ordering::Relaxed)
                        }
                    };
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        }
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                most.fetch_max(instances(&data).len(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let _end = End(&stop);
        let files = [
            ("a.toml", service("a", "deux")),
            ("b.toml", service("b", "deux")),
        ];
        apply(&d.socket, &objs, &files);
        wait("mises à jour", &|| {
            served("deux") && instances(&data).len() == 2
        });
    });
    let (seen, lost) = (seen.into_inner(), lost.into_inner());
    println!("{seen} vues, {lost} perdues, {most:?} instances au plus");
    println!("{}", log_of(&data));
    assert!(seen > 100);
    assert_eq!((lost, most.into_inner()), (0, 3));
}
