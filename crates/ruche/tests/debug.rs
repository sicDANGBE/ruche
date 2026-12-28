//! `ruche debug` de bout en bout, démon et réseau réels. Lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test debug`.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;
use serde_json::Value;

const SECRET: &str = "jeton-de-production-77";

/// Un service `web` en marche dans `maison/site`, avec un secret et un volume.
struct Site {
    // Dans l'ordre de destruction : le démon, puis ses restes, puis le disque.
    d: Daemon,
    _purge: Purge,
    data: std::path::PathBuf,
    id: String,
    _reg: TestRegistry,
    _fs: Ext4,
}

fn toml(kind: &str, ns: &str, name: &str, more: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"{kind}\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n{more}"
    )
}

async fn site() -> Site {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    // Le groupe qui ouvre la socket aux personnes.
    ok(Command::new("groupadd").args(["-f", "ruche"]));
    let reg = TestRegistry::start().await;
    let image = probe_image_cmd(&reg, "1000", "web", &["http-quit", "8080"]);
    let tools = probe_image_cmd(&reg, "", "outils", &["shell"]);
    let registry = reg.registry();
    let fs = ext4();
    Purge::now();
    let purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(
        &data,
        &["--miroir", &format!("{registry}=http://{registry}")],
    );
    unlock(&d.socket, &shares);
    let web = format!(
        "ports = [8080]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\nrelance_apres = \"0s\"\n[env]\nMODE = \"test\"\nTOKEN = {{ secret = \"jeton\" }}\n[secrets]\ndb = \"/run/secrets/db\"\n[volumes.data]\npath = \"/data\"\n"
    );
    let files = [
        (
            "a.toml",
            toml(
                "namespace",
                "plateforme",
                "maison",
                &format!("registres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"),
            ),
        ),
        ("b.toml", toml("namespace", "maison", "site", "")),
        (
            "c.toml",
            toml(
                "policy",
                "plateforme",
                "socle",
                &format!("[debug]\noutils = \"{tools}\"\n"),
            ),
        ),
        (
            "d.toml",
            toml(
                "secret",
                "maison/site",
                "jeton",
                &format!("valeur = \"{SECRET}\"\n"),
            ),
        ),
        (
            "e.toml",
            toml(
                "secret",
                "maison/site",
                "db",
                &format!("valeur = \"{SECRET}\"\n"),
            ),
        ),
        (
            "f.toml",
            toml(
                "secret",
                "maison/site",
                "db-lecture",
                "valeur = \"lecture-seule\"\nusage = \"debug\"\n",
            ),
        ),
        ("g.toml", toml("service", "maison/site", "web", &web)),
    ];
    apply(&d.socket, &fs.mnt.path().join("objs"), &files);
    let (id, _) = wait_ready(&data);
    Site {
        d,
        _purge: purge,
        data,
        id,
        _reg: reg,
        _fs: fs,
    }
}

impl Site {
    fn debug(&self, args: &[&str]) -> Child {
        Command::new(bin())
            .arg("--socket")
            .arg(&self.d.socket)
            .args(["debug", "web", "-n", "maison/site"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Lance des commandes du programme de test, puis finit la saisie.
    fn script(&self, args: &[&str], lines: &str) -> (Option<i32>, String, String) {
        let mut c = self.debug(args);
        c.stdin.take().unwrap().write_all(lines.as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    }

    fn sessions(&self) -> Vec<String> {
        std::fs::read_dir(self.data.join("debug"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn audit(&self, action: &str) -> Vec<Value> {
        std::fs::read_to_string(self.data.join("audit.log"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["action"] == action)
            .collect()
    }

    /// Plus aucune trace de session sur le nœud.
    fn clean(&self) {
        let start = Instant::now();
        while !self.sessions().is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "session restante"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        let cg = format!("{CGROUP}-debug");
        let left = std::fs::read_dir(&cg)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count();
        assert_eq!(left, 0, "cgroup de session restant");
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
        let root = self.data.join("debug");
        assert!(!mounts.contains(root.to_str().unwrap()), "{mounts}");
    }
}

fn pid_of(id: &str) -> String {
    std::fs::read_to_string(Path::new(CGROUP).join(id).join("cgroup.procs")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn shell_echo_end_to_end() {
    let s = site().await;
    let before = pid_of(&s.id);
    let (code, out, err) = s.script(
        &["--env", "NIVEAU=onze", "--secret", "db-lecture"],
        "env NIVEAU\ncat /run/secrets/db-lecture\ncat /run/secrets/db\ncat /cible/run/secrets/db\nget 8080 /\nquit 7\n",
    );
    println!("--- {code:?}\n{out}\n--- {err}");
    assert_eq!(code, Some(7));
    assert!(out.contains("onze"));
    assert!(out.contains("lecture-seule"));
    assert!(!out.contains(SECRET), "aucun secret de l'application");
    assert!(err.contains("session finie : terminée"));
    s.clean();
    assert_eq!(pid_of(&s.id), before, "application intacte");
    let o = &s.audit("debug-ouverture")[0]["details"];
    assert_eq!(o["instance"], s.id.as_str());
    assert_eq!(s.audit("debug-fermeture")[0]["details"]["code"], 7);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn client_disconnect_closes_session() {
    let s = site().await;
    let mut c = s.debug(&[]);
    let start = Instant::now();
    while s.audit("debug-ouverture").is_empty() || s.sessions().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(2));
    c.kill().unwrap();
    c.wait().unwrap();
    s.clean();
    let start = Instant::now();
    while s.audit("debug-fermeture").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(100));
    }
    let f = &s.audit("debug-fermeture")[0]["details"];
    assert_eq!(f["raison"], "poste déconnecté");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn env_ps_and_quit() {
    let s = site().await;
    let before = pid_of(&s.id);
    let run = |args: &[&str]| {
        let out = ruche(
            &s.d.socket,
            &[&["debug"], args, &["-n", "maison/site"]].concat(),
        );
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        println!("--- {args:?} {}\n{text}", out.status);
        assert!(!text.contains(SECRET));
        (out.status.success(), text.into_owned())
    };
    let (ok, env) = run(&["env", "web"]);
    assert!(ok && env.contains("secret jeton, révision ") && env.contains("test"));

    // Seulement l'instance, avec les pid et uid du conteneur.
    let (ok, ps) = run(&["ps", "web"]);
    assert!(ok);
    let procs: Vec<Vec<&str>> = ps
        .lines()
        .skip(2)
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(procs.len(), before.lines().count(), "{procs:?}");
    assert_eq!(procs[0][0], "1");
    assert_eq!(procs[1][1], "1000", "{procs:?}");
    assert!(!ps.contains("8080"), "pas d'arguments");

    let (ok, _) = run(&["signal", "web", "QUIT"]);
    assert!(ok);
    let log = s.data.join("instances").join(&s.id).join("output.log");
    let start = Instant::now();
    while !std::fs::read_to_string(&log).unwrap().contains("quit reçu") {
        assert!(start.elapsed() < Duration::from_secs(5), "signal non reçu");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        pid_of(&s.id),
        before,
        "ni le programme ni l'init ne sont morts"
    );
}

/// Répertoire réseau de l'hôte : interfaces, namespaces et adresses attribuées.
fn network(s: &Site) -> (Vec<String>, Vec<String>) {
    let list = |p: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(p)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    (
        list(Path::new("/sys/class/net")),
        list(&s.data.join("netns")),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn twin_network() {
    let s = site().await;
    // Un autre projet, avec un service en marche.
    let web = std::fs::read_to_string(s._fs.mnt.path().join("objs/g.toml")).unwrap();
    let web = web
        .replace("\"web\"", "\"voisin\"")
        .replace("maison/site", "maison/autre")
        .replace("TOKEN = { secret = \"jeton\" }\n", "")
        .replace("[secrets]\ndb = \"/run/secrets/db\"\n", "");
    let policy = std::fs::read_to_string(s._fs.mnt.path().join("objs/c.toml")).unwrap();
    let files = [
        ("a.toml", toml("namespace", "maison", "autre", "")),
        ("b.toml", web),
        ("c.toml", policy + "depots = [\"depot.invalid\"]\n"),
    ];
    apply(&s.d.socket, &s._fs.mnt.path().join("objs2"), &files);
    let addr = |name: &str| {
        let all = instances(&s.data);
        all.iter()
            .find(|(id, _)| id.contains(name))
            .map(|(_, a)| *a)
    };
    let start = Instant::now();
    let other = loop {
        match addr("voisin") {
            Some(a) if get(a, "/").is_some() => break a,
            _ => assert!(
                start.elapsed() < Duration::from_secs(60),
                "{}",
                log_of(&s.data)
            ),
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    let app = addr("web").unwrap();
    let gw = std::net::Ipv4Addr::from(u32::from(app) & 0xffff_ff00 | 1);
    let before = network(&s);

    let lines = format!(
        "ip {gw}\nenv HTTPS_PROXY\nfetch web 8080 /\nget 8080 /\nfetch {other} 8080 /\nsleep 2\ntunnel {gw}:3128 depot.invalid:443\ntunnel {gw}:3128 ailleurs.invalid:443\nquit\n"
    );
    let (code, out, err) = s.script(&["--net", "jumeau", "--sortie-paquets"], &lines);
    println!("--- {code:?}\n{out}\n--- {err}");
    let ends: Vec<&str> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("[fin "))
        .collect();
    assert_eq!(
        ends[..3],
        ["0]", "0]", "0]"],
        "ip, variable, base du projet"
    );
    assert_ne!(ends[3], "0]", "l'application n'écoute pas sur ce localhost");
    assert_ne!(ends[4], "0]", "autre projet injoignable");
    let ip = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("ip 10.88."))
        .unwrap();
    assert_ne!(format!("10.88.{ip}"), app.to_string());
    assert!(out.contains(&format!("http://{gw}:3128")));
    // Permis (le nom n'existe pas : 502), puis refusé.
    let tunnels: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("tunnel HTTP"))
        .collect();
    assert!(tunnels[0].contains("502"), "{tunnels:?}");
    assert!(tunnels[1].contains("403"), "{tunnels:?}");

    // Rien ne reste, et l'application n'a jamais eu cette sortie.
    s.clean();
    assert_eq!(network(&s), before);
    let (_, out, _) = s.script(&[], &format!("tunnel {gw}:3128 depot.invalid:443\nquit\n"));
    assert!(out.contains("403"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn header_only_capture() {
    let s = site().await;
    let app = instances(&s.data)[0].1;
    let pcap = s._fs.mnt.path().join("x.pcap");
    let mut c = s.debug(&["--capture", "--ttl", "5m", "-o", pcap.to_str().unwrap()]);
    let start = Instant::now();
    while std::fs::metadata(&pcap).map_or(0, |m| m.len()) == 0 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(100));
    }
    // Le secret de l'application passe en clair sur le réseau.
    assert_eq!(get(app, "/env/TOKEN").unwrap().1, SECRET);
    std::thread::sleep(Duration::from_secs(1));
    ok(Command::new("kill").args(["-INT", &c.id().to_string()]));
    assert!(c.wait().unwrap().success());
    let mut err = String::new();
    std::io::Read::read_to_string(&mut c.stderr.take().unwrap(), &mut err).unwrap();
    println!("{err}");
    assert!(err.contains(" 0 perdues"));

    let raw = std::fs::read(&pcap).unwrap();
    for motif in [SECRET.as_bytes(), b"GET /", b"HTTP/1.0"] {
        assert!(
            !raw.windows(motif.len()).any(|w| w == motif),
            "contenu capturé"
        );
    }
    let out = Command::new("tcpdump")
        .args(["-nr"])
        .arg(&pcap)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    println!("{text}");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(&format!("{app}.8080: Flags [S]")));
    let fin = &s.audit("debug-capture-fin")[0]["details"];
    assert_eq!(fin["raison"], "arrêtée depuis le poste");

    // Le poste disparaît sans prévenir : la capture s'arrête.
    let mut c = s.debug(&["--capture", "--ttl", "5m", "-o", pcap.to_str().unwrap()]);
    let start = Instant::now();
    while s.audit("debug-capture").len() < 2 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(100));
    }
    c.kill().unwrap();
    c.wait().unwrap();
    let start = Instant::now();
    while s.audit("debug-capture-fin").len() < 2 {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn debug_secret(real: &str, value: &str) -> String {
    toml(
        "secret",
        "maison/site",
        &format!("{real}-debug"),
        &format!("valeur = \"{value}\"\nusage = \"debug\"\nremplace = \"{real}\"\n"),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn copy_traced_with_debug_secrets() {
    let s = site().await;
    let app = instances(&s.data)[0].1;
    let (code, _, err) = s.script(&["--copie"], "");
    assert_ne!(code, Some(0));
    assert!(
        err.contains("R1010") && err.contains("jeton") && err.contains("db"),
        "{err}"
    );

    // Rien à voir avec le volume de l'application.
    assert_eq!(get(app, "/write/data/x").unwrap().0, 200);
    let tools = tools_image(
        &s._reg,
        "traceurs",
        &["/usr/bin/strace", "/usr/bin/gdb", "/usr/bin/timeout"],
    );
    let policy = std::fs::read_to_string(s._fs.mnt.path().join("objs/c.toml")).unwrap();
    let files = [
        ("a.toml", debug_secret("jeton", "faux-jeton")),
        ("b.toml", debug_secret("db", "fausse-base")),
        ("c.toml", policy + &format!("outils_trace = \"{tools}\"\n")),
    ];
    apply(&s.d.socket, &s._fs.mnt.path().join("objs2"), &files);
    let (before, net) = (pid_of(&s.id), network(&s));

    let lines = "sleep 3\nget 8080 /env/TOKEN\nget 8080 /env/MODE\ncat /proc/2/environ\n\
        read /cible/data/x\nread /cible/data\n\
        exec /usr/bin/timeout --foreground -s INT 6 /usr/bin/strace -f -p 2\n\
        exec /usr/bin/gdb -batch -nx -p 2 -ex x/i$pc -ex detach\n\
        get 8080 /\nfetch web 8080 /resolve/web\nsleep 5\nquit 4\n";
    let mut c = s.debug(&["--copie"]);
    c.stdin.take().unwrap().write_all(lines.as_bytes()).unwrap();
    // Pendant la session, le nom du service ne mène qu'à la vraie instance.
    let copies = s.data.join("volumes/_copies");
    let mut volume = None;
    while c.try_wait().unwrap().is_none() {
        for d in std::fs::read_dir(&copies).into_iter().flatten().flatten() {
            if let Ok(v) = std::fs::read_dir(d.path().join("data")) {
                volume = Some(v.count());
            }
        }
        assert_eq!(get(app, "/resolve/web").unwrap().1, app.to_string());
        std::thread::sleep(Duration::from_millis(500));
    }
    let out = c.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    println!("--- {:?}\n{text}\n--- {err}", out.status);
    assert_eq!(out.status.code(), Some(4));
    assert!(text.contains("faux-jeton"));
    assert!(!text.contains(SECRET), "jamais un vrai secret");
    let ends: Vec<&str> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("[fin "))
        .collect();
    // Le traceur voit tout de la copie, qui n'a aucun vrai secret.
    assert!(text.contains("TOKEN=faux-jeton"));
    assert_eq!(volume, Some(0), "volume de la copie vide");
    assert!(text.contains("Process 2 attached"), "strace");
    assert!(text.contains("accept4("), "strace");
    assert!(text.contains("(process 2) detached"), "gdb");
    assert!(!text.contains("Cannot access memory"), "gdb");
    assert_eq!(ends[7], "0]", "la copie marche encore après gdb");

    s.clean();
    assert_eq!(network(&s), net);
    assert_eq!(std::fs::read_dir(copies).unwrap().count(), 0);
    assert_eq!(pid_of(&s.id), before, "application intacte");
    let o = &s.audit("debug-ouverture")[1]["details"];
    assert_eq!(o["copie"]["db"], "db-debug");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn copy_works_when_service_is_down() {
    let s = site().await;
    let g = std::fs::read_to_string(s._fs.mnt.path().join("objs/g.toml")).unwrap();
    // Son secret n'existe pas : il attend, sans instance.
    let down = g
        .replace("\"web\"", "\"attente\"")
        .replace("\"jeton\"", "\"absent\"");
    let broken = probe_image_cmd(&s._reg, "1000", "casse", &["exec", "/absent"]);
    let image = g.lines().find(|l| l.starts_with("ref = ")).unwrap();
    let crash = down
        .replace("\"attente\"", "\"casse\"")
        .replace(image, &format!("ref = \"{broken}\""));
    let files = [
        ("a.toml", debug_secret("absent", "faux-absent")),
        ("b.toml", debug_secret("db", "fausse-base")),
        ("c.toml", down),
        ("d.toml", crash),
    ];
    apply(&s.d.socket, &s._fs.mnt.path().join("objs2"), &files);
    let run = |service: &str, lines: &str| {
        let mut c = Command::new(bin())
            .arg("--socket")
            .arg(&s.d.socket)
            .args(["debug", service, "-n", "maison/site", "--copie"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(lines.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        let t = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        println!("--- {service} {}\n{t}", o.status);
        (o.status.code(), t.into_owned())
    };
    let (code, out) = run("attente", "sleep 3\nget 8080 /env/TOKEN\nquit\n");
    assert_eq!(code, Some(0));
    assert!(out.contains("faux-absent"));
    let (code, out) = run("casse", "sleep 20\nquit\n");
    assert_ne!(code, Some(0));
    assert!(out.contains("la copie s'est arrêtée (code 2)"), "{out}");
    s.clean();
}

/// Compte Unix 1001, avec le droit de tracer et un second facteur.
struct Alice {
    secret: Vec<u8>,
    last: std::cell::Cell<u64>,
}

fn now() -> u64 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    t.unwrap().as_secs()
}

impl Alice {
    fn command(s: &Site, args: &[&str]) -> Command {
        let mut c = Command::new("setpriv");
        c.args(["--reuid", "1001", "--regid", "ruche", "--clear-groups"])
            .arg(bin())
            .arg("--socket")
            .arg(&s.d.socket)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// Autorise le traçage de `web`, installe les outils et enrôle alice.
    fn enrolled(s: &mut Site) -> Alice {
        Self::enrolled_with(s, &["/usr/bin/strace", "/usr/bin/timeout", "/usr/bin/kill"])
    }

    fn enrolled_with(s: &mut Site, programs: &[&str]) -> Alice {
        use std::io::{BufRead, Read};
        let objs = s._fs.mnt.path().join("objs");
        let read = |f: &str| std::fs::read_to_string(objs.join(f)).unwrap();
        let tools = tools_image(&s._reg, "traceurs", programs);
        let web = read("g.toml").replace("[image]", "trace = \"autorise\"\n[image]");
        let droit = "personne = \"alice\"\ndroits = [\"debug-tracer\"]\n";
        let files = [
            (
                "a.toml",
                toml("personne", "plateforme", "alice", "uid = 1001\n"),
            ),
            ("b.toml", toml("droit", "maison/site", "alice-trace", droit)),
            (
                "c.toml",
                read("c.toml") + &format!("outils_trace = \"{tools}\"\n"),
            ),
            ("g.toml", web),
        ];
        apply(&s.d.socket, &s._fs.mnt.path().join("trace"), &files);
        // Une instance neuve remplace celle lancée sans accord.
        let start = Instant::now();
        s.id = loop {
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "{}",
                log_of(&s.data)
            );
            std::thread::sleep(Duration::from_millis(300));
            if let [(id, addr)] = instances(&s.data).as_slice()
                && *id != s.id
                && get(*addr, "/").is_some()
            {
                break id.clone();
            }
        };
        let out = ruche(&s.d.socket, &["mfa", "inviter", "alice"]);
        let mut c = Self::command(s, &["mfa", "enroler"]).spawn().unwrap();
        let mut stdin = c.stdin.take().unwrap();
        stdin.write_all(&out.stdout).unwrap();
        let mut shown = std::io::BufReader::new(c.stdout.take().unwrap());
        let secret = shown
            .by_ref()
            .lines()
            .find_map(|l| Some(l.ok()?.split_once("secret  : ")?.1.to_owned()))
            .expect("secret affiché");
        let secret = data_encoding::BASE32_NOPAD
            .decode(secret.as_bytes())
            .unwrap();
        let a = Alice {
            secret,
            last: std::cell::Cell::new(0),
        };
        writeln!(stdin, "{}", a.code()).unwrap();
        assert!(c.wait().unwrap().success());
        a
    }

    /// Un code neuf : chaque pas de 30 s ne sert qu'une fois.
    fn code(&self) -> String {
        while now() / 30 < self.last.get() {
            std::thread::sleep(Duration::from_millis(200));
        }
        let step = (now() / 30).max(self.last.get() + 1);
        self.last.set(step);
        format!("{:06}", ruche_debug::totp::totp(&self.secret, step * 30))
    }

    fn trace(&self, s: &Site, lines: &str) -> Child {
        let mut c = Self::command(s, &["debug", "web", "-n", "maison/site", "--tracer"])
            .spawn()
            .unwrap();
        let stdin = c.stdin.as_mut().unwrap();
        write!(stdin, "{}\n{lines}", self.code()).unwrap();
        c
    }
}

fn output(c: Child) -> (Option<i32>, String) {
    let o = c.wait_with_output().unwrap();
    let t = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
    println!("--- {:?}\n{t}", o.status);
    (o.status.code(), t.into_owned())
}

/// État du programme de l'application et pid de son traceur.
fn state_of(id: &str) -> (String, String) {
    let pid = pid_of(id).lines().nth(1).unwrap().to_owned();
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let field = |k: &str| {
        let l = s.lines().find_map(|l| l.strip_prefix(k)).unwrap();
        l.trim().to_owned()
    };
    (field("State:"), field("TracerPid:"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn real_instance_traced_with_key() {
    let mut s = site().await;
    let alice = Alice::enrolled(&mut s);
    let app = instances(&s.data)[0].1;
    let before = pid_of(&s.id);
    let strace = "exec /usr/bin/timeout --foreground -s INT 5 /usr/bin/strace -f -p 2";
    let (code, out) = output(alice.trace(&s, &format!("uid\n{strace}\nquit 3\n")));
    assert_eq!(code, Some(3));
    assert!(out.contains("65534"));
    assert!(out.contains("Process 2 attached") && out.contains("accept4("));
    assert!(out.contains("secrets deviennent visibles"));
    assert_eq!(out.matches(strace).count(), 0, "pas d'écho en double");
    s.clean();

    // Tout est inscrit, dans l'ordre, et jamais ce qui s'affiche.
    let log = std::fs::read_to_string(s.data.join("audit.log")).unwrap();
    assert!(!log.contains("accept4") && !log.contains(SECRET));
    let all: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["action"].as_str().unwrap().starts_with("trace-"))
        .collect();
    let brief: Vec<String> = all
        .iter()
        .map(|e| {
            assert_eq!(e["actor"], "alice");
            let d = &e["details"];
            let what = d["ligne"].as_str().or(d["programme"].as_str());
            format!("{} {}", e["action"].as_str().unwrap(), what.unwrap_or(""))
        })
        .collect();
    println!("{brief:#?}");
    let at = |what: String| {
        brief
            .iter()
            .position(|b| *b == what)
            .unwrap_or_else(|| panic!("{what} absent"))
    };
    assert_eq!(at("trace-ouverture ".into()), 0);
    assert!(at(format!("trace-ligne {strace}")) < at("trace-programme /usr/bin/strace".into()));
    assert!(brief.contains(&"trace-programme /usr/bin/timeout".into()));
    assert_eq!(at("trace-fin ".into()), brief.len() - 1);
    assert_eq!(all[0]["details"]["uid"], 1001);
    assert_eq!(all.last().unwrap()["details"]["code"], 3);

    // Le poste disparaît en plein strace : l'application est lâchée, vivante.
    let mut c = alice.trace(&s, "exec /usr/bin/strace -f -p 2\n");
    let start = Instant::now();
    while state_of(&s.id).1 == "0" {
        assert!(start.elapsed() < Duration::from_secs(40), "jamais attaché");
        std::thread::sleep(Duration::from_millis(100));
    }
    c.kill().unwrap();
    c.wait().unwrap();
    s.clean();
    let (state, tracer) = state_of(&s.id);
    assert!(tracer == "0" && !state.starts_with(['T', 't']), "{state}");
    assert_eq!(pid_of(&s.id), before, "même instance");
    assert_eq!(get(app, "/").unwrap().0, 200);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn long_pause_replaces_instance_and_closes_session() {
    let mut s = site().await;
    let alice = Alice::enrolled(&mut s);
    // Le traceur fige l'application : sa sonde échoue, Ruche la remplace.
    let c = alice.trace(&s, "exec /usr/bin/kill -STOP 2\nsleep 200\n");
    let (code, out) = output(c);
    assert_eq!(code, Some(1));
    assert!(out.contains("l'instance déboguée s'est arrêtée"), "{out}");
    println!("{}", log_of(&s.data));
    s.clean();
    let fin = &s.audit("trace-fin")[0]["details"];
    assert_eq!(fin["raison"], "l'instance déboguée s'est arrêtée");
    let start = Instant::now();
    loop {
        if let [(id, addr)] = instances(&s.data).as_slice()
            && *id != s.id
            && get(*addr, "/").is_some()
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Recette : rien de ce que rend un parcours normal ne contient un secret de
/// l'application, ni le disque du nœud.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn debug_never_reveals_secret() {
    let s = site().await;
    let app = instances(&s.data)[0].1;
    // Le témoin est bien là où l'application le lit.
    assert_eq!(get(app, "/env/TOKEN").unwrap().1, SECRET);
    let mut seen = Vec::new();
    let mut keep = |what: &str, bytes: &[u8]| seen.push((what.to_owned(), bytes.to_vec()));
    let mut session = |what: &str, args: &[&str], lines: &str| {
        let (code, out, err) = s.script(args, lines);
        println!("--- {what} {code:?}\n{out}\n--- {err}");
        keep(what, (out + &err).as_bytes());
    };
    session(
        "session",
        &["--secret", "db-lecture"],
        "env TOKEN\ncat /proc/1/environ\ncat /proc/2/environ\ncat /cible/proc/1/environ\n\
         cat /cible/run/secrets/db\nread /cible/run/secrets\ncat /run/secrets/db\n\
         cat /cible/etc/passwd\nget 8080 /\nquit\n",
    );
    let files = [
        ("a.toml", debug_secret("jeton", "faux-jeton")),
        ("b.toml", debug_secret("db", "fausse-base")),
    ];
    apply(&s.d.socket, &s._fs.mnt.path().join("objs2"), &files);
    session(
        "copie",
        &["--copie"],
        "sleep 3\nget 8080 /env/TOKEN\ncat /proc/2/environ\nread /cible/run/secrets\nquit\n",
    );
    let pcap = s._fs.mnt.path().join("t.pcap");
    let mut c = s.debug(&["--capture", "-o", pcap.to_str().unwrap()]);
    let start = Instant::now();
    while std::fs::metadata(&pcap).map_or(0, |m| m.len()) == 0 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(get(app, "/env/TOKEN").unwrap().1, SECRET);
    std::thread::sleep(Duration::from_secs(1));
    ok(Command::new("kill").args(["-INT", &c.id().to_string()]));
    c.wait().unwrap();
    keep("capture", &std::fs::read(&pcap).unwrap());
    for args in [
        &["debug", "env", "web", "-n", "maison/site"][..],
        &["debug", "ps", "web", "-n", "maison/site"],
        &["debug", "sessions"],
        &["audit", "list"],
        &["get", "secret"],
        &["status"],
    ] {
        let o = ruche(&s.d.socket, args);
        assert!(o.status.success(), "{args:?}");
        keep(&args.join(" "), &[o.stdout, o.stderr].concat());
    }
    keep("journal du démon", log_of(&s.data).as_bytes());
    s.clean();
    for (what, bytes) in &seen {
        assert!(!bytes.is_empty() || what == "journal du démon", "{what}");
        let found = bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes());
        assert!(!found, "secret visible dans : {what}");
    }
    let grep = Command::new("grep")
        .args(["-rla", SECRET])
        .arg(&s.data)
        .output()
        .unwrap();
    let hits = String::from_utf8_lossy(&grep.stdout);
    assert!(hits.is_empty(), "secret sur le disque : {hits}");
}

/// Recette : une personne sans droit, puis le traçage, sa révocation, le
/// changement des secrets vus et la vérification du journal.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn traced_then_revoked_then_secrets_changed() {
    let mut s = site().await;
    let refused = Alice::command(&s, &["debug", "web", "-n", "maison/site"])
        .spawn()
        .unwrap();
    let (code, out) = output(refused);
    assert!(code != Some(0) && out.contains("R1001"));

    let alice = Alice::enrolled(&mut s);
    let run = |args: &[&str]| {
        let o = ruche(&s.d.socket, args);
        let t = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        println!("--- {args:?} {}\n{t}", o.status);
        assert!(o.status.success());
        t.into_owned()
    };
    let c = alice.trace(&s, "exec /usr/bin/strace -f -p 2\n");
    let start = Instant::now();
    while state_of(&s.id).1 == "0" {
        assert!(start.elapsed() < Duration::from_secs(40), "jamais attaché");
        std::thread::sleep(Duration::from_millis(100));
    }
    let list = run(&["debug", "sessions"]);
    assert!(list.contains("trace") && list.contains("alice"));
    assert!(run(&["debug", "revoke", "web", "-n", "maison/site"]).contains("1 session(s)"));
    let (code, out) = output(c);
    assert_eq!(code, Some(1));
    assert!(out.contains("effaçable localement") && out.contains("session révoquée par uid:0"));
    s.clean();
    let (state, tracer) = state_of(&s.id);
    assert!(tracer == "0" && !state.starts_with(['T', 't']), "{state}");

    let status = run(&["status"]);
    assert!(status.contains("ruche secret set jeton -n maison/site"));
    assert!(status.contains("ruche secret set db -n maison/site"));
    let list = run(&["secret", "rotate", "--service", "web", "-n", "maison/site"]);
    assert!(list.contains("ruche secret set jeton"));
    let mut set = Command::new(bin())
        .arg("--socket")
        .arg(&s.d.socket)
        .args(["secret", "set", "jeton", "-n", "maison/site"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    set.stdin.take().unwrap().write_all(b"neuf\n").unwrap();
    assert!(set.wait().unwrap().success());
    let start = Instant::now();
    while !matches!(instances(&s.data).as_slice(),
        [(id, a)] if *id != s.id && get(*a, "/env/TOKEN").is_some_and(|(_, v)| v == "neuf"))
    {
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "{}",
            log_of(&s.data)
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    let status = run(&["status"]);
    assert!(!status.contains("set jeton") && status.contains("set db"));
    assert!(run(&["audit", "verify"]).contains('✓'));
}

fn rss_kib(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let l = s.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
    l.split_whitespace().next().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn twenty_sessions_leave_memory_flat() {
    let s = site().await;
    std::thread::sleep(Duration::from_secs(5));
    let mut all = vec![rss_kib(s.d.pid())];
    for _ in 0..20 {
        assert_eq!(s.script(&[], "quit\n").0, Some(0));
        all.push(rss_kib(s.d.pid()));
    }
    s.clean();
    std::thread::sleep(Duration::from_secs(5));
    all.push(rss_kib(s.d.pid()));
    println!("RSS du démon (Kio) : {all:?}");
    // La première session charge ce qui sert à toutes ; ensuite, plus rien.
    let (warm, last) = (all[2], all[all.len() - 1]);
    assert!(last < warm + 1024, "fuite : {warm} puis {last} Kio");
    // Seuil du produit : 10 Mio pour le binaire publié, optimisé en taille. Celui
    // des tests en prend le double ; `RUCHE_BIN` permet de mesurer l'autre.
    assert!(last <= 20 * 1024, "{last} Kio au repos");
}

/// Mise à jour en place depuis le jalon 1 : mêmes processus, puis le débogage
/// fonctionne. Sans le binaire du jalon 1 (`RUCHE_J1`), rien à vérifier.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn in_place_upgrade_keeps_processes() {
    let Some(old) = std::env::var_os("RUCHE_J1") else {
        println!("RUCHE_J1 absent : mise à jour non testée");
        return;
    };
    let reg = TestRegistry::start().await;
    let image = probe_image_cmd(&reg, "1000", "web", &["http", "8080"]);
    let tools = probe_image_cmd(&reg, "", "outils", &["shell"]);
    let registry = reg.registry();
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let mirror = format!("{registry}=http://{registry}");
    let shares = init(&data);
    let d = Daemon::start_as(Path::new(&old), &data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let maison = format!("registres = [\"{registry}\"]\n");
    let web = format!(
        "ports = [8080]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[env]\nTOKEN = {{ secret = \"jeton\" }}\n[volumes.data]\npath = \"/data\"\n"
    );
    let jeton = format!("valeur = \"{SECRET}\"\n");
    let files = [
        ("a.toml", toml("namespace", "plateforme", "maison", &maison)),
        ("b.toml", toml("namespace", "maison", "site", "")),
        ("d.toml", toml("secret", "maison/site", "jeton", &jeton)),
        ("g.toml", toml("service", "maison/site", "web", &web)),
    ];
    apply(&d.socket, &fs.mnt.path().join("objs"), &files);
    let (id, addr) = wait_ready(&data);
    let before = pid_of(&id);
    d.stop();

    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    // Plusieurs passages du réconciliateur.
    std::thread::sleep(Duration::from_secs(20));
    assert_eq!(instances(&data), [(id.clone(), addr)], "{}", log_of(&data));
    assert_eq!(pid_of(&id), before, "mêmes processus");
    assert_eq!(get(addr, "/env/TOKEN").unwrap().1, SECRET);
    let verify = ruche(&d.socket, &["audit", "verify"]);
    assert!(
        verify.status.success(),
        "journal du jalon 1 toujours valide"
    );

    let socle = format!("[debug]\noutils = \"{tools}\"\n");
    let files = [("c.toml", toml("policy", "plateforme", "socle", &socle))];
    apply(&d.socket, &fs.mnt.path().join("objs2"), &files);
    let mut c = Command::new(bin())
        .arg("--socket")
        .arg(&d.socket)
        .args(["debug", "web", "-n", "maison/site"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = b"get 8080 /\nenv TOKEN\nquit 6\n";
    c.stdin.take().unwrap().write_all(lines).unwrap();
    let (code, out) = output(c);
    assert_eq!(code, Some(6));
    assert!(!out.contains(SECRET));
    assert_eq!(pid_of(&id), before);
}

/// Pose un point d'arrêt dans le processus 2 à l'adresse donnée et l'enlève
/// quand on lui envoie SIGINT, comme un débogueur.
const BREAKER: &str = r#"
import ctypes, os, signal, sys, time
c = ctypes.CDLL(None, use_errno=True)
c.ptrace.restype = ctypes.c_long
c.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
at = int(sys.argv[1], 16)
def check(r):
    if r < 0:
        sys.exit(os.strerror(ctypes.get_errno()))
check(c.ptrace(16, 2, None, None))
os.waitpid(2, 0x40000000)
word = c.ptrace(1, 2, at, None) & (2**64 - 1)
def leave(*_):
    for s in (signal.SIGINT, signal.SIGHUP, signal.SIGTERM):
        signal.signal(s, signal.SIG_IGN)
    # Un vrai débogueur a parfois beaucoup de fils à lâcher.
    time.sleep(0.5)
    check(c.ptrace(4, 2, at, word))
    check(c.ptrace(17, 2, None, None))
    sys.exit(0)
# Le démon mort, son terminal se ferme : SIGHUP, comme gdb et strace.
signal.signal(signal.SIGINT, leave)
signal.signal(signal.SIGHUP, leave)
check(c.ptrace(4, 2, at, word & ~0xff | 0xcc))
while True:
    signal.pause()
"#;

/// Un point d'arrêt est une instruction écrite dans la mémoire de
/// l'application : s'il y reste après le débogueur, elle meurt en passant
/// dessus.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn breakpoints_removed_on_revoke_and_daemon_death() {
    use std::os::unix::fs::FileExt;
    let mut s = site().await;
    let ctypes = "/usr/lib/python3.12/lib-dynload/_ctypes.cpython-312-x86_64-linux-gnu.so";
    let alice = Alice::enrolled_with(&mut s, &["/usr/bin/python3", ctypes]);
    let before = pid_of(&s.id);
    let app = instances(&s.data)[0].1;
    let pid = before.lines().nth(1).unwrap();
    // L'application attend dans `accept4` : dernier champ, l'adresse où elle
    // reprendra.
    let syscall = std::fs::read_to_string(format!("/proc/{pid}/syscall")).unwrap();
    let pc = syscall.split_whitespace().last().unwrap().to_owned();
    let at = u64::from_str_radix(pc.trim_start_matches("0x"), 16).unwrap();
    let mem = std::fs::File::open(format!("/proc/{pid}/mem")).unwrap();
    let byte = || {
        let mut b = [0u8];
        mem.read_exact_at(&mut b, at).ok()?;
        Some(b[0])
    };
    let real = byte();
    // Sans espace : le programme de test coupe ses lignes aux espaces.
    let code = data_encoding::HEXLOWER.encode(BREAKER.as_bytes());
    let line = format!("exec /usr/bin/python3 -c exec(bytes.fromhex('{code}')) {pc}\n");
    let attached = || {
        let mut c = alice.trace(&s, &line);
        let start = Instant::now();
        while byte() == real {
            std::thread::sleep(Duration::from_millis(50));
            if start.elapsed() > Duration::from_secs(60) || byte().is_none() {
                let _ = c.kill();
                panic!("jamais posé : {}\n{}", output(c).1, log_of(&s.data));
            }
        }
        c
    };
    let intact = |when: &str| {
        let start = Instant::now();
        while state_of(&s.id).1 != "0" {
            assert!(start.elapsed() < Duration::from_secs(20), "{when} : tenue");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(byte(), real, "{when} : point d'arrêt resté");
        assert_eq!(get(app, "/").map(|r| r.0), Some(200), "{when}");
        assert_eq!(pid_of(&s.id), before, "{when} : même instance");
    };

    let c = attached();
    let r = ruche(
        &s.d.socket,
        &["debug", "revoke", "web", "-n", "maison/site"],
    );
    assert!(r.status.success());
    output(c);
    intact("révocation");
    s.clean();

    let c = attached();
    ok(Command::new("kill").args(["-KILL", &s.d.pid().to_string()]));
    intact("mort du démon");
    output(c);
}
