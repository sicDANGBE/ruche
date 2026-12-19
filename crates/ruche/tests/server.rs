//! `ruche init`, `ruche server` (sans conteneurs), `ruche unlock` de bout en bout sur l'hôte.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Std, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use assert_cmd::cargo::CommandCargoExt;

fn bin() -> Std {
    Std::cargo_bin("ruche").unwrap()
}

fn ruche(socket: &Path) -> Command {
    let mut c = Command::cargo_bin("ruche").unwrap();
    c.arg("--socket").arg(socket);
    c
}

fn init(data: &Path) -> Vec<String> {
    let out = bin().args(["init", "--data"]).arg(data).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("part ")
                .map(|p| p.split_once(" : ").unwrap().1.to_string())
        })
        .collect()
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(data: &Path) -> Daemon {
        let socket = data.join("api.sock");
        let child = bin()
            .arg("--socket")
            .arg(&socket)
            .args(["server", "--sans-conteneurs", "--data"])
            .arg(data)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !socket.exists()
            || ruche(&socket)
                .arg("status")
                .output()
                .map(|o| !o.status.success())
                .unwrap_or(true)
        {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "le démon n'a pas démarré"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Daemon { child, socket }
    }

    fn stop(mut self) -> std::process::ExitStatus {
        let pid = self.child.id().to_string();
        Std::new("kill").args(["-TERM", &pid]).status().unwrap();
        let start = Instant::now();
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "pas d'arrêt sur SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unlock(socket: &Path, shares: &[&str]) -> std::process::Output {
    let mut c = bin()
        .arg("--socket")
        .arg(socket)
        .arg("unlock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(format!("{}\n", shares.join("\n")).as_bytes())
        .unwrap();
    c.wait_with_output().unwrap()
}

const NS: &str =
    "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\n";
const SECRET: &str = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"maison\"\nvaleur = \"motdepasse-tres-secret\"\n";

#[test]
fn init_unlock_apply_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let shares = init(&data);
    assert_eq!(shares.len(), 3, "trois parts affichées");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o711, "traversable, pas listable");
        assert_eq!(mode(&data.join("state")), 0o700);
        assert_eq!(mode(&data.join("master.check")), 0o600);
        assert_eq!(mode(&data.join("audit.log")), 0o600);
    }
    let again = bin().args(["init", "--data"]).arg(&data).output().unwrap();
    assert!(!again.status.success(), "deuxième init refusé");
    assert!(String::from_utf8_lossy(&again.stderr).contains("déjà initialisé"));
    for f in std::fs::read_dir(&data).unwrap() {
        let p = f.unwrap().path();
        if p.is_file() {
            let content = std::fs::read(&p).unwrap();
            for s in &shares {
                assert!(
                    !content.windows(s.len()).any(|w| w == s.as_bytes()),
                    "part écrite dans {}",
                    p.display()
                );
            }
        }
    }

    let d = Daemon::start(&data);
    let out = ruche(&d.socket).arg("status").assert().success();
    assert!(String::from_utf8_lossy(&out.get_output().stdout).contains("verrouillé"));
    let objs = dir.path().join("objs");
    std::fs::create_dir(&objs).unwrap();
    std::fs::write(objs.join("a-ns.toml"), NS).unwrap();
    std::fs::write(objs.join("b-secret.toml"), SECRET).unwrap();
    ruche(&d.socket)
        .args(["apply", "-f"])
        .arg(objs.join("a-ns.toml"))
        .assert()
        .success();
    let out = ruche(&d.socket)
        .args(["apply", "-f"])
        .arg(objs.join("b-secret.toml"))
        .assert()
        .failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("verrouillé"));

    let one = unlock(&d.socket, &[&shares[0]]);
    assert!(!one.status.success(), "une seule part ne suffit pas");
    let two = unlock(&d.socket, &[&shares[0], &shares[2]]);
    assert!(
        two.status.success(),
        "{}",
        String::from_utf8_lossy(&two.stderr)
    );
    let out = ruche(&d.socket).arg("status").assert().success();
    assert!(!String::from_utf8_lossy(&out.get_output().stdout).contains("verrouillé"));
    ruche(&d.socket)
        .args(["apply", "-f"])
        .arg(objs.join("b-secret.toml"))
        .assert()
        .success();
    let out = ruche(&d.socket)
        .args(["get", "secret", "pg", "-n", "maison"])
        .assert()
        .success();
    assert!(!String::from_utf8_lossy(&out.get_output().stdout).contains("motdepasse"));
    assert!(d.stop().success(), "arrêt propre sur SIGTERM");

    // Rien en clair sur disque.
    let mut stack = vec![data.clone()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if !p.ends_with("api.sock") {
                let content = std::fs::read(&p).unwrap_or_default();
                assert!(
                    !content.windows(9).any(|w| w == b"tres-secr"),
                    "secret en clair dans {}",
                    p.display()
                );
            }
        }
    }
    ruche(&PathBuf::from("/nonexistent"))
        .args(["audit", "verify", "--file"])
        .arg(data.join("audit.log"))
        .assert()
        .success();

    // Redémarrage : de nouveau verrouillé, l'état est conservé.
    let d = Daemon::start(&data);
    let out = ruche(&d.socket).arg("status").assert().success();
    assert!(
        String::from_utf8_lossy(&out.get_output().stdout).contains("verrouillé"),
        "la clé maître n'est jamais sur disque"
    );
    ruche(&d.socket)
        .args(["get", "secret", "pg", "-n", "maison"])
        .assert()
        .success();
    assert!(
        unlock(&d.socket, &[&shares[1], &shares[2]])
            .status
            .success()
    );
}
