//! Un service et son conteneur ajouté, avec de vrais conteneurs. Root requis :
//! lancé dans la VM par `scripts/it-vm.sh test -p ruche --test pod`.

mod common;

use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

fn ask(addr: Ipv4Addr, port: u16, path: &str) -> Option<(u16, String)> {
    let to = (addr, port).into();
    let mut s = std::net::TcpStream::connect_timeout(&to, Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(s, "GET {path} HTTP/1.0\r\n\r\n").ok()?;
    let mut b = String::new();
    s.read_to_string(&mut b).ok()?;
    let status = b.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, b.split_once("\r\n\r\n")?.1.to_owned()))
}

/// Dossier du seul conteneur ajouté présent.
fn added(data: &Path) -> Option<PathBuf> {
    let all = std::fs::read_dir(data.join("annexes")).ok()?;
    let all: Vec<_> = all.flatten().map(|e| e.path()).collect();
    match all.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

fn alive(id: &str) -> bool {
    let f = Path::new(CGROUP).join(id).join("cgroup.procs");
    std::fs::read_to_string(f).is_ok_and(|s| !s.trim().is_empty())
}

fn kill(dir: &Path) {
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
    ok(Command::new("kill").args(["-9", pid.trim()]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_pod_starts_heals_and_stops_in_order() {
    let reg = TestRegistry::start().await;
    let image = probe_image(&reg, "1000");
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

    let web = |cache: &str| {
        format!(
            r#"api = "ruche/v1"
kind = "service"
name = "web"
namespace = "maison"
ports = [8080]
[image]
ref = "{image}"
[resources]
cpu = "500m"
memory = "64Mi"
[env]
PRINCIPAL = "oui"
[volumes.data]
path = "/data"
[containers.cache]
image = "{image}"
cpu = "200m"
memory = "32Mi"
probe_tcp = 9000
args = {cache}
[containers.cache.env]
MODE = "cache"
[containers.cache.secrets]
cle = "/run/secrets/cle"
[containers.cache.volumes]
data = "/partage"
[probe]
exec = ["/probe", "__probe", "get", "9000", "/"]
interval = "1s"
start_period = "120s"
"#
        )
    };
    let mute = r#"["/probe", "__probe", "sleep", "600"]"#;
    let good = r#"["/probe", "__probe", "http", "9000"]"#;
    apply(
        &d.socket,
        &objs,
        &[
            ("a.toml", format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            )),
            ("s.toml", "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle\"\nnamespace = \"maison\"\ngenerer = 20\n".into()),
            ("b.toml", web(mute)),
        ],
    );
    let run_on = |socket: &Path, args: &[&str]| {
        let o = ruche(socket, args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?} : {err}");
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let wait = |why: &str, what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() {
            let late = start.elapsed() > Duration::from_secs(90);
            assert!(!late, "{why}\n{}", log_of(&data));
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Le conteneur ajouté tourne mais ne répond pas : le principal attend.
    wait("conteneur ajouté lancé", &|| {
        added(&data).is_some_and(|p| p.join("pid").exists())
    });
    std::thread::sleep(Duration::from_secs(5));
    let (first, _) = instances(&data).remove(0);
    assert!(!data.join("instances").join(&first).join("pid").exists());
    println!("{}", run_on(&d.socket, &["status"]));

    // Arrêté pendant cette attente, puis remplacé par le bon.
    apply(&d.socket, &objs, &[("b.toml", web(good))]);
    let up = |data: &Path| match instances(data).as_slice() {
        [(id, a)] if *id != first => {
            let both = ask(*a, 8080, "/").is_some() && ask(*a, 9000, "/").is_some();
            both.then(|| (id.clone(), *a))
        }
        _ => None,
    };
    wait("pod prêt", &|| up(&data).is_some());
    let (id, addr) = up(&data).unwrap();
    let side = added(&data).unwrap();

    // Chacun ses variables et ses secrets ; le volume et l'adresse en commun.
    // La sonde du principal passe par `localhost`.
    wait("sonde", &|| {
        run_on(&d.socket, &["status"]).contains("(prête)")
    });
    assert_eq!(ask(addr, 9000, "/env/MODE").unwrap().1, "cache");
    assert_eq!(ask(addr, 9000, "/env/PRINCIPAL").unwrap().0, 404);
    assert_eq!(ask(addr, 8080, "/env/MODE").unwrap().0, 404);
    let key = ask(addr, 9000, "/read/run/secrets/cle").unwrap();
    assert_eq!((key.0, key.1.len()), (200, 20));
    assert_eq!(ask(addr, 8080, "/read/run/secrets/cle").unwrap().0, 404);
    assert_eq!(ask(addr, 8080, "/write/data/x").unwrap().0, 200);
    assert_eq!(ask(addr, 9000, "/read/partage/x").unwrap().1, "x");
    assert_ne!(ask(addr, 9000, "/write/ailleurs").unwrap().0, 200);
    // Chacun ses processus : aucun ne voit ceux de l'autre.
    let own = |port| ask(addr, port, "/read/proc/2/cmdline").unwrap().1;
    assert!(own(9000).contains("9000") && !own(8080).contains("9000"));
    let cg = |id: &str, f: &str| {
        let f = Path::new(CGROUP).join(id).join(f);
        std::fs::read_to_string(f).unwrap().trim().to_owned()
    };
    let side_id = side.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(cg(&side_id, "memory.max"), (32u64 << 20).to_string());
    assert_eq!(cg(&id, "memory.max"), (64u64 << 20).to_string());
    // `ruche monitor` compte les deux.
    let used = |id: &str| -> u64 {
        let stat = cg(id, "memory.stat");
        let cache = stat.lines().find_map(|l| l.strip_prefix("inactive_file "));
        cg(id, "memory.current").parse::<u64>().unwrap() - cache.unwrap().parse::<u64>().unwrap()
    };
    let seen = run_on(&d.socket, &["monitor", "--json"]);
    let seen: serde_json::Value = serde_json::from_str(&seen).unwrap();
    let web = &seen["services"][0];
    let (main, side_use) = (used(&id), used(&side_id));
    let total = web["memoire"].as_u64().unwrap();
    assert!(
        total.abs_diff(main + side_use) < side_use / 2,
        "{web} : {main} + {side_use}"
    );

    // Il tombe : relancé seul, le principal ne bouge pas.
    kill(&side);
    wait("relancé seul", &|| ask(addr, 9000, "/").is_some());
    assert_eq!(up(&data).unwrap().0, id);
    let one = format!("{id}/cache");
    let logs = run_on(
        &d.socket,
        &["logs", "web", "-n", "maison", "--instance", &one],
    );
    // Son journal d'avant la chute est gardé.
    assert_eq!(logs.matches("écoute sur 9000").count(), 2, "{logs}");
    assert!(!logs.contains("8080"), "{logs}");

    // Ruche redémarre : le pod reste, et la surveillance reprend.
    d.stop();
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    kill(&side);
    wait("relancé après un redémarrage de Ruche", &|| {
        ask(addr, 9000, "/").is_some()
    });
    assert_eq!(up(&data).unwrap().0, id);

    // À l'arrêt, jamais le principal sans son conteneur ajouté.
    wait("prêt", &|| {
        run_on(&d.socket, &["status"]).contains("(prête)")
    });
    let (end, wrong, seen) = (AtomicBool::new(false), AtomicU32::new(0), AtomicU32::new(0));
    std::thread::scope(|s| {
        s.spawn(|| {
            while !end.load(Ordering::Relaxed) {
                // Le conteneur ajouté lu d'abord : s'il est déjà mort, le
                // principal doit l'être aussi.
                let (a, m) = (alive(&side_id), alive(&id));
                wrong.fetch_add(u32::from(m && !a), Ordering::Relaxed);
                seen.fetch_add(u32::from(a && !m), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        run_on(&d.socket, &["stop", "web", "-n", "maison"]);
        let start = Instant::now();
        while !instances(&data).is_empty() && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        end.store(true, Ordering::Relaxed);
    });
    println!("{}", log_of(&data));
    assert!(instances(&data).is_empty() && added(&data).is_none());
    assert_eq!(wrong.load(Ordering::Relaxed), 0);
    assert!(seen.load(Ordering::Relaxed) > 0, "ordre jamais observé");
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!mounts.contains("/annexes/"), "montage oublié");
}
