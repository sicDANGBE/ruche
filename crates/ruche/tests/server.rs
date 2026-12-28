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
    with_shares(socket, &["unlock"], shares)
}

/// Lance une commande qui lit des parts sur son entrée.
fn with_shares(socket: &Path, args: &[&str], shares: &[&str]) -> std::process::Output {
    let mut c = bin()
        .arg("--socket")
        .arg(socket)
        .args(args)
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

/// Client lancé dans un vrai terminal.
struct Tty {
    child: Child,
    master: std::fs::File,
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Tty {
    fn run(socket: &Path, command: &[&str]) -> Tty {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, vec![]).unwrap();
        let side = std::fs::File::options()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        let child = bin()
            .arg("--socket")
            .arg(socket)
            .args(command)
            .stdin(side.try_clone().unwrap())
            .stdout(side.try_clone().unwrap())
            .stderr(side)
            .spawn()
            .unwrap();
        let master = std::fs::File::from(master);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut from, to) = (master.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = std::io::Read::read(&mut from, &mut b) {
                if n == 0 {
                    break;
                }
                to.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        Tty {
            child,
            master,
            seen,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    /// Attend la `n`-ième apparition de `what`.
    fn wait(&self, what: &str, n: usize) -> String {
        let start = Instant::now();
        loop {
            let t = self.text();
            if t.matches(what).count() >= n {
                return t;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "« {what} » :\n{t}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send(&mut self, lines: &[&str]) {
        let text = format!("{}\n", lines.join("\n"));
        self.master.write_all(text.as_bytes()).unwrap();
    }

    fn end(mut self) -> (bool, String) {
        let ok = self.child.wait().unwrap().success();
        std::thread::sleep(Duration::from_millis(100));
        (ok, self.text())
    }
}

fn parts(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("part ")?.split_once(" : "))
        .map(|(_, p)| p.trim().to_owned())
        .filter(|p| p.starts_with("RUCHE1-"))
        .collect()
}

#[test]
fn rekey_in_a_terminal_hides_what_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let old = init(&data);
    let d = Daemon::start(&data);

    // Les 2 parts collées d'un coup.
    let mut t = Tty::run(&d.socket, &["unlock"]);
    t.wait("part 1 sur 2", 1);
    t.send(&[&old[0], &old[1]]);
    let (ok, text) = t.end();
    assert!(ok, "{text}");
    assert!(text.contains("déverrouillé"));
    assert!(!text.contains("RUCHE1-"), "part affichée :\n{text}");

    let mut t = Tty::run(&d.socket, &["rekey"]);
    t.wait("part 1 sur 2", 1);
    t.send(&[&old[1]]);
    t.wait("part 2 sur 2", 1);
    t.send(&[&old[2]]);
    let shown = t.wait("Ctrl-C pour renoncer", 1);
    let new = parts(&shown);
    assert_eq!(new.len(), 3, "{shown}");
    assert!(shown.contains("\x1b[?1049h"), "second écran");
    t.send(&[""]);
    // D'abord les anciennes, par erreur : on peut recommencer.
    t.wait("part 1 sur 2", 2);
    t.send(&[&old[0], &old[1]]);
    t.wait("ne sont pas les nouvelles", 1);
    t.wait("part 1 sur 2", 3);
    t.send(&[&new[0], &new[2]]);
    let (ok, text) = t.end();
    assert!(ok, "{text}");
    assert!(text.contains("clé maître changée"), "{text}");
    assert!(!old.iter().any(|p| text.contains(p.as_str())), "{text}");
    let (_, after) = text
        .split_once("\x1b[?1049l")
        .expect("premier écran rétabli");
    assert!(!after.contains("RUCHE1-"), "{after}");

    let out = ruche(&d.socket).args(["audit", "list"]).assert().success();
    let audit = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    for action in ["rekey-demande", "rekey  "] {
        assert!(audit.contains(action), "{audit}");
    }
    assert!(audit.contains("refus"), "{audit}");
    assert!(d.stop().success());

    let d = Daemon::start(&data);
    assert!(!unlock(&d.socket, &[&old[0], &old[1]]).status.success());
    assert!(unlock(&d.socket, &[&new[1], &new[2]]).status.success());
}

/// Lance `rekey` par un tube jusqu'aux nouvelles parts affichées.
fn rekey_to_confirmation(socket: &Path, old: &[String]) -> (Child, Vec<String>) {
    use std::io::BufRead;
    let mut c = bin()
        .arg("--socket")
        .arg(socket)
        .arg("rekey")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let text = format!("{}\n{}\n", old[0], old[1]);
    c.stdin
        .as_mut()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let mut out = std::io::BufReader::new(c.stdout.as_mut().unwrap());
    let mut new = Vec::new();
    while new.len() < 3 {
        let mut l = String::new();
        assert!(out.read_line(&mut l).unwrap() > 0, "parts non affichées");
        new.extend(parts(&l));
    }
    (c, new)
}

/// Démon tué à des instants différents du changement : un seul des deux jeux
/// de parts ouvre, et le contenu reste utilisable.
#[test]
fn rekey_survives_a_crash_at_any_moment() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut shares = init(&data);
    let objs = dir.path().join("objs");
    std::fs::create_dir(&objs).unwrap();
    std::fs::write(objs.join("a-ns.toml"), NS).unwrap();
    std::fs::write(objs.join("b-secret.toml"), SECRET).unwrap();
    std::fs::write(objs.join("c-disque.toml"), DISQUE).unwrap();
    let d = Daemon::start(&data);
    assert!(
        unlock(&d.socket, &[&shares[0], &shares[1]])
            .status
            .success()
    );
    let apply = ["apply", "-f"];
    ruche(&d.socket).args(apply).arg(&objs).assert().success();
    let copies = password(&d.socket, &shares[..2]);
    drop(d);

    let mut changed = 0;
    const DELAYS_MS: [u64; 8] = [0, 2, 4, 7, 11, 16, 25, 60];
    for ms in DELAYS_MS {
        let mut d = Daemon::start(&data);
        assert!(
            unlock(&d.socket, &[&shares[0], &shares[1]])
                .status
                .success()
        );
        let (mut client, new) = rekey_to_confirmation(&d.socket, &shares);
        let text = format!("{}\n{}\n", new[0], new[2]);
        client
            .stdin
            .as_mut()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        d.child.kill().unwrap();
        d.child.wait().unwrap();
        client.wait().unwrap();

        let d = Daemon::start(&data);
        let old_opens = unlock(&d.socket, &[&shares[1], &shares[2]])
            .status
            .success();
        let new_opens = unlock(&d.socket, &[&new[0], &new[1]]).status.success();
        assert!(old_opens != new_opens, "{ms} ms : {old_opens} {new_opens}");
        ruche(&d.socket)
            .args(["secret", "set", "pg", "-n", "maison"])
            .write_stdin("autre valeur")
            .assert()
            .success();
        if new_opens {
            changed += 1;
            shares = new;
        }
        assert_eq!(password(&d.socket, &shares[1..]), copies, "{ms} ms");
    }
    eprintln!("{changed} changements aboutis sur {}", DELAYS_MS.len());
}

const DISQUE: &str = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/coffre\"\nusage = \"sauvegarde\"\n";
const CLE: [&str; 2] = ["sauvegarde", "cle"];

fn stderr(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Mot de passe des copies, seul sur la sortie standard.
fn password(socket: &Path, shares: &[String]) -> String {
    let shares: Vec<&str> = shares.iter().map(String::as_str).collect();
    let o = with_shares(socket, &CLE, &shares);
    assert!(o.status.success(), "{}", stderr(&o));
    let text = String::from_utf8(o.stdout).unwrap();
    let mot = text.strip_suffix('\n').unwrap();
    assert_eq!(mot.len(), 88, "{text}");
    mot.to_owned()
}

/// Démon ouvert, avec un disque de sauvegarde déclaré.
fn with_disk(dir: &Path) -> (Daemon, Vec<String>) {
    let data = dir.join("data");
    let shares = init(&data);
    let d = Daemon::start(&data);
    let f = dir.join("disque.toml");
    std::fs::write(&f, DISQUE).unwrap();
    let mut apply = ruche(&d.socket);
    apply.args(["apply", "-f"]).arg(&f).assert().success();
    assert!(
        unlock(&d.socket, &[&shares[0], &shares[1]])
            .status
            .success()
    );
    (d, shares)
}

fn restic(depot: &Path, mot: &str, args: &[&str]) -> std::process::Output {
    Std::new("restic")
        .args(["--no-cache", "-r"])
        .arg(depot)
        .args(args)
        .env("RESTIC_PASSWORD", mot)
        .output()
        .expect("le programme `restic` doit être installé (apt install restic)")
}

/// Un disque pas encore réécrit s'ouvre avec les anciennes parts : ne jamais
/// dire de les détruire.
#[test]
fn rekey_says_to_keep_the_old_shares_while_disks_need_them() {
    for disque in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (d, shares) = with_disk(dir.path());
        if !disque {
            let mut c = ruche(&d.socket);
            c.args(["delete", "disque", "coffre", "-n", "plateforme"]);
            c.assert().success();
        }
        let (mut client, new) = rekey_to_confirmation(&d.socket, &shares);
        let mut stdin = client.stdin.take().unwrap();
        writeln!(stdin, "{}\n{}", new[0], new[1]).unwrap();
        drop(stdin);
        let o = client.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        let dit = String::from_utf8(o.stdout).unwrap();
        assert_eq!(dit.contains("détruisez les deux"), !disque, "{dit}");
        assert_eq!(dit.contains("coffre"), disque, "{dit}");
        assert_eq!(dit.contains("gardez les anciennes parts"), disque, "{dit}");
    }
}

/// Avec le démon, puis sans lui ni ses données : le vrai restic ouvre.
#[test]
fn restic_opens_with_the_printed_password() {
    let dir = tempfile::tempdir().unwrap();
    let (d, shares) = with_disk(dir.path());
    let mot = password(&d.socket, &shares[1..]);
    assert!(d.stop().success());

    let depot = dir.path().join("mon depot");
    std::fs::create_dir(&depot).unwrap();
    let support = ruche_coffre::Dossier::ouvrir(&depot).unwrap();
    drop(ruche_coffre::Depot::creer(std::sync::Arc::new(support), &mot).unwrap());

    // Pas encore de `ruche.cle`.
    let depuis = [&CLE[..], &["--depuis", depot.to_str().unwrap()]].concat();
    let rien = Path::new("/nonexistent");
    let deux = [shares[0].as_str(), shares[2].as_str()];
    let o = with_shares(rien, &depuis, &deux);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("R1715"), "{}", stderr(&o));

    // Le format du fichier, écrit à la main depuis l'état.
    let data = dir.path().join("data");
    let enveloppe = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let options = ruche_state::Options::default();
        let dossier = data.join("state");
        let state = ruche_state::StateNode::open(&dossier, 1, options);
        let state = state.await.unwrap();
        let b = state.read().blob("coffre/cle/1").unwrap().to_vec();
        state.shutdown().await;
        b
    });
    let cle = data_encoding::BASE64.encode(&enveloppe);
    let contenu = format!("{{\"version\":1,\"machine\":1,\"cle\":\"{cle}\"}}\n");
    std::fs::write(depot.join("ruche.cle"), contenu).unwrap();
    std::fs::remove_dir_all(&data).unwrap();

    let o = with_shares(rien, &depuis, &deux);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        String::from_utf8(o.stdout.clone()).unwrap(),
        format!("{mot}\n")
    );
    let dit = stderr(&o);
    let commande = format!("restic -r '{}' snapshots", depot.display());
    assert!(dit.contains(&commande), "{dit}");
    assert!(!dit.contains("RUCHE1-") && !dit.contains(&mot), "{dit}");
    let o = with_shares(rien, &depuis, &deux[..1]);
    assert!(!o.status.success() && o.stdout.is_empty());
    assert!(stderr(&o).contains("R1401"), "{}", stderr(&o));

    for args in [&["snapshots"][..], &["check", "--read-data"]] {
        let o = restic(&depot, &mot, args);
        assert!(o.status.success(), "{args:?} : {}", stderr(&o));
    }
    assert!(!restic(&depot, "autre", &["snapshots"]).status.success());
}

#[test]
fn password_is_in_no_log_nor_audit() {
    let dir = tempfile::tempdir().unwrap();
    let (mut d, shares) = with_disk(dir.path());
    let mot = password(&d.socket, &shares[..2]);
    assert!(!with_shares(&d.socket, &CLE, &[&shares[0]]).status.success());

    // Dans un terminal : les parts tapées restent cachées, et le mot de passe
    // ne se montre que sur le second écran.
    let mut t = Tty::run(&d.socket, &CLE);
    t.wait("part 1 sur 2", 1);
    t.send(&[&shares[0], &shares[2]]);
    let montre = t.wait(&mot, 1);
    let (_, second) = montre.split_once("\x1b[?1049h").expect("second écran");
    assert!(second.contains(&mot), "{montre}");
    t.wait("Entrée quand", 1);
    t.send(&[""]);
    let (ok, text) = t.end();
    assert!(ok, "{text}");
    let (_, apres) = text.split_once("\x1b[?1049l").expect("premier écran");
    assert!(
        !apres.contains(&mot) && apres.contains("restic -r"),
        "{apres}"
    );
    assert_eq!(text.matches(&mot).count(), 1, "{text}");
    assert!(!text.contains("RUCHE1-"), "part affichée :\n{text}");

    let out = ruche(&d.socket).args(["audit", "list"]).assert().success();
    let audit = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let lignes = audit.lines().filter(|l| l.contains("sauvegarde-cle"));
    let refus = lignes.clone().filter(|l| l.contains("refus")).count();
    assert_eq!((lignes.count(), refus), (3, 1), "{audit}");

    let mut erreurs = d.child.stderr.take().unwrap();
    assert!(d.stop().success());
    let mut dit = Vec::new();
    std::io::Read::read_to_end(&mut erreurs, &mut dit).unwrap();
    let mut lus = vec![("sortie du démon".to_owned(), dit)];
    let mut stack = vec![dir.path().join("data")];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).unwrap() {
            let p = e.unwrap().path();
            match p.is_dir() {
                true => stack.push(p),
                false => lus.push((p.display().to_string(), std::fs::read(&p).unwrap())),
            }
        }
    }
    let a = |needle: &str| {
        let ici = |b: &[u8]| b.windows(needle.len()).any(|w| w == needle.as_bytes());
        let noms = lus.iter().filter(|(_, b)| ici(b)).map(|(n, _)| n.as_str());
        noms.collect::<Vec<_>>()
    };
    assert!(
        a("/v1/sauvegarde/cle")
            .iter()
            .any(|n| n.ends_with("ruche-detail.log")),
        "témoin de l'essai"
    );
    assert_eq!(a(&mot), Vec::<&str>::new());
    assert_eq!(a(&shares[0]), Vec::<&str>::new());
}
