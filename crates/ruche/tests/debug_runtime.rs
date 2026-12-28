//! Conteneur de débogage : isolement vis-à-vis de l'application, plafonds,
//! terminal, garde. Lancés dans la VM par
//! `scripts/it-vm.sh test -p ruche --test debug_runtime`.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use ruche_core::{Cpu, Memory};
use ruche_image::ImageConfig;
use ruche_net::link;
use ruche_runtime::debug::{Console, DebugRuntime, DebugSpec, EndReason};
use ruche_runtime::spec::{
    Confidentiel, ContainerConfig, FichierSecret, UidRange, VolumeMount, build_spec,
};
use ruche_runtime::{InstanceStatus, Runtime, rootfs};

const MIB: u64 = 1024 * 1024;
const APPS: &str = "/sys/fs/cgroup/ruche-dbg-app";
const SESSIONS: &str = "/sys/fs/cgroup/ruche-dbg";
const NOBODY_KNOWS: &str = "jeton-de-production";

fn bin() -> PathBuf {
    std::env::var_os("RUCHE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ruche")))
}

fn layer(dir: &Path) -> PathBuf {
    let l = dir.to_path_buf();
    std::fs::create_dir_all(l.join("etc")).unwrap();
    std::fs::set_permissions(&l, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(l.join("etc/passwd"), "root:x:0:0:root:/root:/probe\n").unwrap();
    std::fs::write(l.join("etc/group"), "root:x:0:\n").unwrap();
    std::fs::copy(bin(), l.join("probe")).unwrap();
    std::fs::set_permissions(l.join("probe"), std::fs::Permissions::from_mode(0o755)).unwrap();
    l
}

/// Une application en marche et un runtime de débogage.
struct Env {
    tmp: tempfile::TempDir,
    rt: Runtime,
    dbg: DebugRuntime,
    netns: PathBuf,
    app_pid: u32,
    layer: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        for root in [SESSIONS, APPS] {
            for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
                let _ = std::fs::write(e.path().join("cgroup.kill"), "1");
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        for root in ["debug", "instances"] {
            for e in std::fs::read_dir(self.tmp.path().join(root))
                .into_iter()
                .flatten()
                .flatten()
            {
                let _ = rootfs::unmount_rootfs(&e.path());
            }
        }
        let _ = link::delete_netns(&self.netns);
    }
}

async fn env() -> Env {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let tmp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    let layer = layer(&tmp.path().join("layer"));
    let netns = tmp.path().join("ns/app");
    link::create_netns(&netns).unwrap();

    let rt = Runtime::new(tmp.path().join("instances"), APPS, bin()).unwrap();
    rt.prepare_cgroups().unwrap();
    let range = UidRange::for_slot(1);
    let dir = tmp.path().join("instances/app");
    std::fs::create_dir_all(&dir).unwrap();
    let vol = tmp.path().join("vol");
    std::fs::create_dir(&vol).unwrap();
    std::fs::set_permissions(&vol, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (f, mode) in [("prive", 0o600), ("public", 0o644)] {
        std::fs::write(vol.join(f), f).unwrap();
        std::fs::set_permissions(vol.join(f), std::fs::Permissions::from_mode(mode)).unwrap();
        std::os::unix::fs::chown(vol.join(f), Some(range.start), Some(range.start)).unwrap();
    }
    let root = rootfs::mount_rootfs(
        &bin(),
        &dir,
        std::slice::from_ref(&layer),
        range,
        &["/data".into()],
        &Default::default(),
    )
    .unwrap();
    let image = ImageConfig {
        entrypoint: vec!["/probe".into(), "__probe".into()],
        cmd: vec!["http".into(), "8080".into()],
        ..ImageConfig::default()
    };
    let (spec, mut secret) = build_spec(
        &ContainerConfig {
            id: "app".into(),
            hostname: "app".into(),
            image: &image,
            env: vec![("CLE".into(), NOBODY_KNOWS.into())],
            files: vec![],
            cpu: Cpu(500),
            memory: Memory(64 * MIB),
            volumes: vec![VolumeMount {
                host: vol.clone(),
                target: "/data".into(),
            }],
        },
        &root,
        range,
        Some(&netns),
    )
    .unwrap();
    secret.fichiers.push(FichierSecret {
        chemin: "/run/secrets/db".into(),
        contenu: NOBODY_KNOWS.into(),
    });
    let app_pid = rt.create(&spec, secret).await.unwrap();
    let dbg = DebugRuntime::new(tmp.path().join("debug"), SESSIONS, bin()).unwrap();
    dbg.prepare().await.unwrap();
    Env {
        tmp,
        rt,
        dbg,
        netns,
        app_pid,
        layer,
    }
}

impl Env {
    fn session(&self, id: &str, ttl: Duration) -> (DebugSpec, Confidentiel) {
        self.session_in(id, ttl, UidRange::for_slot(2))
    }

    fn session_in(&self, id: &str, ttl: Duration, range: UidRange) -> (DebugSpec, Confidentiel) {
        let image = ImageConfig {
            cmd: vec!["/probe".into(), "__probe".into(), "shell".into()],
            ..ImageConfig::default()
        };
        let app = self.tmp.path().join("instances/app/rootfs");
        self.dbg
            .session(
                &ContainerConfig {
                    id: id.into(),
                    hostname: "debug".into(),
                    image: &image,
                    env: vec![("MIEN".into(), "oui".into())],
                    files: vec![],
                    cpu: Cpu(250),
                    memory: Memory(48 * MIB),
                    volumes: vec![],
                },
                std::slice::from_ref(&self.layer),
                range,
                Some(&self.netns),
                Some((
                    &app,
                    &[VolumeMount {
                        host: self.tmp.path().join("vol"),
                        target: "/data".into(),
                    }],
                )),
                ttl,
            )
            .unwrap()
    }

    async fn open(&self, id: &str) -> Term {
        let (spec, secret) = self.session(id, Duration::from_secs(120));
        Term::new(self.dbg.open(spec, secret, None).await.unwrap())
    }
}

/// Bout du terminal tenu par le démon.
struct Term {
    console: Console,
    out: Receiver<u8>,
}

impl Term {
    fn new(console: Console) -> Self {
        let (tx, out) = channel();
        let mut f = std::fs::File::from(console.master.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = f.read(&mut b) {
                if n == 0 || b[..n].iter().any(|c| tx.send(*c).is_err()) {
                    break;
                }
            }
        });
        Self { console, out }
    }

    /// Lit jusqu'à `end` ; panique après 20 s ou si le terminal se ferme.
    fn until(&self, end: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut s = Vec::new();
        while !String::from_utf8_lossy(&s).contains(end) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.out.recv_timeout(left) {
                Ok(b) => s.push(b),
                Err(e) => panic!(
                    "« {end} » jamais lu ({e}) : {}",
                    String::from_utf8_lossy(&s)
                ),
            }
        }
        String::from_utf8_lossy(&s).into_owned()
    }

    /// Lance une commande de la sonde ; renvoie sa sortie et son code.
    fn run(&self, cmd: &str) -> (String, i32) {
        let mut f = std::fs::File::from(self.console.master.try_clone().unwrap());
        writeln!(f, "{cmd}").unwrap();
        let out = self.until("[fin ");
        let code = self.until("]");
        let out = out.replace("[fin ", "");
        let out = out.trim_start().strip_prefix(cmd).unwrap_or(&out).trim();
        (out.to_string(), code.trim_end_matches(']').parse().unwrap())
    }
}

fn procs(root: &str, id: &str) -> usize {
    std::fs::read_to_string(Path::new(root).join(id).join("cgroup.procs"))
        .map_or(0, |s| s.lines().count())
}

fn wait_for(what: &str, limit: Duration, mut f: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < limit,
            "{what} : toujours pas après {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    start.elapsed()
}

const EPERM: i32 = 1;
const ESRCH: i32 = 3;
const EACCES: i32 = 13;
const ENOENT: i32 = 2;
const EROFS: i32 = 30;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn sees_app_socket_on_localhost_but_not_its_processes() {
    let e = env().await;
    let t = e.open("s1").await;
    assert_eq!(t.run("get 8080 /").0, "ok");
    // Ni dans /proc, ni par un signal : espace de processus distinct.
    let (pids, _) = t.run("pids");
    let n = pids.split_whitespace().count();
    assert!(n <= 3, "init, sonde et sa commande : {pids}");
    assert_eq!(t.run(&format!("kill {}", e.app_pid)).1, ESRCH);
    assert_eq!(
        t.run(&format!("read /proc/{}/environ", e.app_pid)).1,
        ENOENT
    );
    e.dbg.close("s1").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn cible_is_readonly_and_shows_no_secret() {
    let e = env().await;
    let t = e.open("s2").await;
    assert_eq!(t.run("read /cible/etc/passwd").1, 0);
    assert_eq!(t.run("write /cible/etc/passwd").1, EROFS);
    assert_eq!(t.run("read /cible/data/public").1, 0);
    assert_eq!(t.run("write /cible/data/public").1, EROFS);
    assert_eq!(t.run("write /cible/data/neuf").1, EROFS);
    assert_eq!(t.run("read /cible/data/prive").1, EACCES);
    assert_eq!(t.run("read /cible/run/secrets/db").1, ENOENT);
    assert_eq!(t.run("exec /cible/probe").1, EACCES, "noexec");
    // Les siennes, elles, y sont.
    assert_eq!(t.run("env MIEN").0, "oui");
    assert_eq!(t.run("env CLE").1, ENOENT);
    e.dbg.close("s2").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn no_capabilities_and_ptrace_denied() {
    let e = env().await;
    let t = e.open("s3").await;
    let (caps, _) = t.run("caps");
    assert_eq!(caps, "0000000000000000 0000000000000000 1");
    assert_eq!(t.run("ptrace 1").1, EPERM);
    assert_eq!(t.run("keyctl").1, EPERM);
    e.dbg.close("s3").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn downloads_stay_in_tmpfs_and_vanish() {
    let e = env().await;
    let t = e.open("s4").await;
    assert_eq!(t.run("write /tmp/outil").1, 0);
    assert_eq!(t.run("write /etc/telecharge").1, 0);
    assert_eq!(t.run("read /etc/telecharge").1, 0);
    let dir = e.tmp.path().join("debug/s4");
    assert!(dir.join("rootfs/etc/telecharge").exists());
    assert!(!e.layer.join("etc/telecharge").exists(), "image intacte");
    let m = std::fs::metadata(&dir).unwrap();
    assert_eq!(
        m.mode() & 0o777,
        0o700,
        "fermé aux autres comptes de l'hôte"
    );
    e.dbg.close("s4").await.unwrap();
    assert!(!dir.exists());
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!mounts.contains("/debug/s4"), "{mounts}");
    assert!(!Path::new(SESSIONS).join("s4").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn memory_hog_killed_app_untouched() {
    let e = env().await;
    let events = || std::fs::read_to_string(Path::new(APPS).join("app/memory.events")).unwrap();
    let before = events();
    let t = e.open("s5").await;
    let (_, code) = t.run("alloc 200 5");
    assert_eq!(code, 137, "tué par la limite de la session");
    assert_eq!(events(), before);
    assert_eq!(e.rt.status("app"), InstanceStatus::Running(e.app_pid));
    e.dbg.close("s5").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn tty_works() {
    let e = env().await;
    let t = e.open("s6").await;
    t.console.resize(132, 43).unwrap();
    assert_eq!(t.run("taille").0, "43 132");
    t.console.resize(80, 24).unwrap();
    assert_eq!(t.run("taille").0, "24 80");
    // Ctrl-C interrompt la commande, pas la session.
    let mut f = std::fs::File::from(t.console.master.try_clone().unwrap());
    writeln!(f, "sleep 60").unwrap();
    t.until("sleep 60");
    tokio::time::sleep(Duration::from_millis(500)).await;
    f.write_all(&[3]).unwrap();
    t.until("[fin 130]");
    assert_eq!(t.run("env MIEN").0, "oui");
    // Sortir du programme termine la session.
    writeln!(f, "quit").unwrap();
    wait_for("fin de session", Duration::from_secs(5), || {
        procs(SESSIONS, "s6") == 0
    });
    assert_eq!(e.dbg.ended("s6"), Some(EndReason::Exited(0)));
    e.dbg.close("s6").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn ttl_enforced_by_guard() {
    let e = env().await;
    let (spec, secret) = e.session("s7", Duration::from_secs(3));
    let start = Instant::now();
    let _c = e.dbg.open(spec, secret, None).await.unwrap();
    assert!(procs(SESSIONS, "s7") > 0);
    wait_for("échéance", Duration::from_secs(8), || {
        procs(SESSIONS, "s7") == 0
    });
    assert!(start.elapsed() >= Duration::from_secs(3));
    assert_eq!(e.dbg.ended("s7"), Some(EndReason::Killed));
    assert_eq!(e.rt.status("app"), InstanceStatus::Running(e.app_pid));
    e.dbg.close("s7").await.unwrap();
}

/// Faux démon : ouvre une session puis attend d'être tué.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "lancé par killed_daemon_kills_session"]
async fn faux_demon() {
    if std::env::var_os("RUCHE_FAUX_DEMON").is_none() {
        return;
    }
    let e = env().await;
    let (spec, secret) = e.session("s8", Duration::from_secs(300));
    let _c = e.dbg.open(spec, secret, None).await.unwrap();
    println!("DOSSIER={}", e.tmp.path().display());
    tokio::time::sleep(Duration::from_secs(300)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn killed_daemon_kills_session_and_restart_cleans() {
    use std::io::BufRead;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "faux_demon", "--nocapture"])
        .env("RUCHE_FAUX_DEMON", "1")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let dir = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .find_map(|l| Some(l.ok()?.split_once("DOSSIER=")?.1.to_owned()))
        .unwrap();
    assert!(procs(SESSIONS, "s8") > 0);
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("session tuée", Duration::from_secs(2), || {
        procs(SESSIONS, "s8") == 0
    });
    assert!(procs(APPS, "app") > 0, "application vivante");
    // Au redémarrage, rien ne reste.
    let dbg = DebugRuntime::new(Path::new(&dir).join("debug"), SESSIONS, bin()).unwrap();
    assert_eq!(dbg.prepare().await.unwrap(), ["s8"]);
    assert!(!Path::new(&dir).join("debug/s8").exists());
    assert!(!Path::new(SESSIONS).join("s8").exists());
    // Ménage du faux démon.
    let _ = std::fs::write(Path::new(APPS).join("app/cgroup.kill"), "1");
    wait_for("application tuée", Duration::from_secs(5), || {
        procs(APPS, "app") == 0
    });
    let _ = std::fs::remove_dir(Path::new(APPS).join("app"));
    let _ = rootfs::unmount_rootfs(&Path::new(&dir).join("instances/app"));
    let _ = link::delete_netns(&Path::new(&dir).join("ns/app"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn bad_tool_command_is_reported_and_cleaned() {
    let e = env().await;
    let (mut spec, secret) = e.session("s9", Duration::from_secs(60));
    spec.base.args = vec!["/absent".into()];
    let err = e.dbg.open(spec, secret, None).await.unwrap_err();
    assert!(err.to_string().contains("/absent"), "{err}");
    assert!(!e.tmp.path().join("debug/s9").exists());
    assert!(!Path::new(SESSIONS).join("s9").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn tracer_joins_app_and_nothing_more() {
    let e = env().await;
    // Même plage d'uid que l'application : c'est son espace d'utilisateurs.
    let range = e.rt.spec("app").unwrap().uid_range;
    let (mut spec, secret) = e.session_in("s10", Duration::from_secs(60), range);
    spec.trace(e.rt.join("app").unwrap());
    let t = Term::new(e.dbg.open(spec, secret, None).await.unwrap());

    assert_eq!(t.run("uid").0, "65534");
    // CAP_KILL (5) et CAP_SYS_PTRACE (19), rien d'autre.
    assert_eq!(t.run("caps").0, "0000000000080020 0000000000080020 1");
    assert!(t.run("pids").0.split_whitespace().any(|p| p == "2"));
    assert_eq!(t.run("ptrace 2").1, 0);
    assert_eq!(t.run("landlock ptrace 2").1, EPERM, "traceur sous Landlock");
    assert_eq!(t.run("keyctl").1, EPERM);
    assert_eq!(t.run("write /cible/data/public").1, EROFS);

    // Un programme laissé derrière n'empêche pas la session de finir.
    let mut f = std::fs::File::from(t.console.master.try_clone().unwrap());
    writeln!(f, "quit 7").unwrap();
    wait_for("fin de session", Duration::from_secs(5), || {
        e.dbg.ended("s10") == Some(EndReason::Exited(7))
    });
    e.dbg.close("s10").await.unwrap();
    assert_eq!(e.rt.status("app"), InstanceStatus::Running(e.app_pid));
    let zombies = std::process::Command::new("ps")
        .args(["-o", "stat=", "--ppid", &std::process::id().to_string()])
        .output()
        .unwrap();
    let z = String::from_utf8_lossy(&zombies.stdout);
    assert!(!z.contains('Z'), "{z}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn tracer_refuses_a_reused_pid() {
    let e = env().await;
    let range = e.rt.spec("app").unwrap().uid_range;
    let (mut spec, secret) = e.session_in("s11", Duration::from_secs(60), range);
    let mut join = e.rt.join("app").unwrap();
    join.pid = 1;
    spec.trace(join);
    let err = e.dbg.open(spec, secret, None).await.unwrap_err();
    assert!(err.to_string().contains("n'est plus en marche"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn every_exec_waits_for_the_witness() {
    use ruche_debug::programme::{Programme, Temoin};
    let e = env().await;
    let range = e.rt.spec("app").unwrap().uid_range;
    let (mut spec, secret) = e.session_in("s12", Duration::from_secs(120), range);
    spec.trace(e.rt.join("app").unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Programme, Instant)>::new()));
    let log = seen.clone();
    let temoin = Temoin::new(move |p| {
        let log = log.clone();
        Box::pin(async move {
            // « get » refusé, « pids » lent ; un témoin en panne ne répond plus.
            let action = p.args.get(2).cloned().unwrap_or_default();
            if action == "pids" {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            log.lock().unwrap().push((p, Instant::now()));
            assert_ne!(action, "uid", "panne du témoin");
            action != "get"
        })
    });
    let t = Term::new(e.dbg.open(spec, secret, Some(temoin)).await.unwrap());
    let start = Instant::now();
    assert!(t.run("pids").0.contains('2'));
    assert!(
        start.elapsed() >= Duration::from_secs(2),
        "parti avant l'accord"
    );
    assert_eq!(t.run("get 8080 /").1, EPERM, "refusé : jamais lancé");
    assert_eq!(t.run("ptrace 2").1, 0);
    // Appel d'une autre architecture : processus tué (SIGSYS).
    if cfg!(target_arch = "x86_64") {
        assert_eq!(t.run("int80").1, 128 + 31);
    }
    // Sans démon pour répondre, plus rien ne part (ENOSYS).
    assert_eq!(t.run("uid").1, 38);
    assert_eq!(t.run("env MIEN").1, 38);
    let seen: Vec<Vec<String>> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(p, _)| p.args.clone())
        .collect();
    assert_eq!(seen[0], ["/probe", "__probe", "shell"], "{seen:?}");
    assert_eq!(seen[1][2..], ["pids"]);
    assert_eq!(seen[2][2..], ["get", "8080", "/"]);
    assert_eq!(seen[3][2..], ["ptrace", "2"]);
    e.dbg.close("s12").await.unwrap();
    assert_eq!(e.rt.status("app"), InstanceStatus::Running(e.app_pid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn yama_2_works() {
    const SCOPE: &str = "/proc/sys/kernel/yama/ptrace_scope";
    let Ok(before) = std::fs::read_to_string(SCOPE) else {
        return;
    };
    let e = env().await;
    let range = e.rt.spec("app").unwrap().uid_range;
    let (mut spec, secret) = e.session_in("s13", Duration::from_secs(60), range);
    spec.trace(e.rt.join("app").unwrap());
    let t = Term::new(e.dbg.open(spec, secret, None).await.unwrap());
    std::fs::write(SCOPE, "2").unwrap();
    let code = t.run("ptrace 2").1;
    std::fs::write(SCOPE, before.trim()).unwrap();
    assert_eq!(code, 0);
    e.dbg.close("s13").await.unwrap();
}
