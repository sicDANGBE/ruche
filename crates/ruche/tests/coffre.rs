//! `ruche __coffre`, le vrai : enfermement, mort du démon, disque muet. En root
//! (la CI l'est) ; les conteneurs sont essayés en VM, dans `coffre_vm.rs`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Vrai sans les droits qu'il faut : ces tests n'ont alors rien à vérifier.
fn sans_root() -> bool {
    let non = !rustix::process::geteuid().is_root();
    if non {
        eprintln!("sauté : il faut être root");
    }
    non
}

fn ruche(args: &[&str]) -> Command {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("ruche"));
    c.args(args);
    c
}

fn ok(c: &mut Command) -> Output {
    let o = c.output().unwrap();
    let dit = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{c:?} : {dit}");
    o
}

/// Disque ext4 en boucle, qui sait chiffrer.
struct Disque {
    mnt: PathBuf,
    _dossier: tempfile::TempDir,
}

impl Disque {
    fn new() -> Disque {
        let d = tempfile::tempdir().unwrap();
        let (img, mnt) = (d.path().join("img"), d.path().join("mnt"));
        ok(Command::new("truncate").args(["-s", "256M"]).arg(&img));
        ok(Command::new("mkfs.ext4")
            .args(["-q", "-O", "encrypt"])
            .arg(&img));
        std::fs::create_dir(&mnt).unwrap();
        ok(Command::new("mount")
            .args(["-o", "loop"])
            .arg(&img)
            .arg(&mnt));
        Disque { mnt, _dossier: d }
    }

    fn geler(&self, oui: bool) {
        let f = ["--unfreeze", "--freeze"][usize::from(oui)];
        ok(Command::new("fsfreeze").arg(f).arg(&self.mnt));
    }
}

impl Drop for Disque {
    fn drop(&mut self) {
        let _ = Command::new("fsfreeze").arg("-u").arg(&self.mnt).output();
        for _ in 0..50 {
            let o = Command::new("umount").arg(&self.mnt).output().unwrap();
            if o.status.success() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

struct Serveur {
    donnees: Disque,
    disque: Disque,
    demon: Child,
    socket: PathBuf,
    parts: Vec<String>,
}

const SERVICE: &str = r#"api = "ruche/v1"
kind = "service"
name = "site"
namespace = "m"
[image]
ref = "exemple.org/site@sha256:0000000000000000000000000000000000000000000000000000000000000000"
[resources]
cpu = "1"
memory = "64Mi"
[probe]
tcp = true
port = 80
[volumes.v]
path = "/v"
[sauvegarde]
vers = ["coffre"]
"#;

impl Serveur {
    fn new() -> Serveur {
        let (donnees, disque) = (Disque::new(), Disque::new());
        let data = donnees.mnt.join("ruche");
        let o = ok(ruche(&["init", "--data"]).arg(&data));
        let texte = String::from_utf8(o.stdout).unwrap();
        let parts: Vec<String> = texte
            .lines()
            .filter_map(|l| l.trim().strip_prefix("part ")?.split_once(" : "))
            .map(|(_, p)| p.to_owned())
            .collect();
        let socket = data.join("api.sock");
        let demon = ruche(&["server", "--sans-conteneurs", "--socket"])
            .arg(&socket)
            .arg("--data")
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let s = Serveur {
            donnees,
            disque,
            demon,
            socket,
            parts,
        };
        attendre("démon", || {
            s.client(&["status"]).output().unwrap().status.success()
        });
        s.avec_parts(&["unlock"]);

        let v = s.volumes().join("m_site/v");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(s.volumes().join("m_voisin/v")).unwrap();
        std::fs::write(v.join("page"), "bonjour").unwrap();
        std::os::unix::fs::chown(v.join("page"), Some(200_000), Some(200_000)).unwrap();
        let droits = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        std::fs::set_permissions(v.join("page"), droits).unwrap();
        s.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\n",
            s.disque.mnt.display()
        ));
        s.appliquer("api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"m\"\nnamespace = \"plateforme\"\nregistres = [\"exemple.org\"]\n[images]\nniveau = \"compat\"\n");
        s.appliquer(SERVICE);
        s
    }

    fn volumes(&self) -> PathBuf {
        self.donnees.mnt.join("ruche/volumes")
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut c = ruche(&["--socket"]);
        c.arg(&self.socket).args(args);
        c
    }

    fn avec_parts(&self, args: &[&str]) -> String {
        let mut c = self.client(args);
        let c = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut c = c.spawn().unwrap();
        writeln!(
            c.stdin.take().unwrap(),
            "{}\n{}",
            self.parts[0],
            self.parts[1]
        )
        .unwrap();
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success(), "{args:?}");
        String::from_utf8(o.stdout).unwrap()
    }

    fn appliquer(&self, toml: &str) {
        let f = self.donnees.mnt.join("objet.toml");
        std::fs::write(&f, toml).unwrap();
        ok(self.client(&["apply", "-f"]).arg(&f));
    }

    fn lancer(&self) -> Command {
        self.client(&["sauvegarde", "lancer", "site", "-n", "m"])
    }

    /// Un fichier creux : le copier prend bien plus longtemps que le test.
    fn copie_longue(&self) -> (Child, Vec<u32>) {
        let f = std::fs::File::create(self.volumes().join("m_site/v/gros")).unwrap();
        f.set_len(1 << 40).unwrap();
        let mut c = self.lancer();
        let client = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let mut pids = Vec::new();
        attendre("copie", || {
            pids = descendants(self.demon.id());
            pids.len() == 2 && statut(pids[1]).get("Seccomp").is_some_and(|s| s == "2")
        });
        (client.unwrap(), pids)
    }
}

impl Drop for Serveur {
    fn drop(&mut self) {
        let _ = self.demon.kill();
        let _ = self.demon.wait();
    }
}

fn attendre(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(debut.elapsed() < Duration::from_secs(20), "{quoi} : rien");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Champs de `/proc/<pid>/status` ; vide si le processus est parti.
fn statut(pid: u32) -> BTreeMap<String, String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    s.lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
        .collect()
}

/// Enfant, petit-enfant…
fn descendants(pid: u32) -> Vec<u32> {
    let proc = std::fs::read_dir("/proc").unwrap().flatten();
    let pids = proc.filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok());
    let enfant = { pids }.find(|p| statut(*p).get("PPid") == Some(&pid.to_string()));
    enfant.map_or(vec![], |e| [vec![e], descendants(e)].concat())
}

fn restic(depot: &Path, mot: &str, args: &[&str]) -> Vec<u8> {
    let mut c = Command::new("restic");
    c.args(["--no-cache", "-r"]).arg(depot).args(args);
    ok(c.env("RESTIC_PASSWORD", mot)).stdout
}

#[test]
fn coffre_sees_nothing_else() {
    if sans_root() {
        return;
    }
    // De l'intérieur : tout ce qui sort est refusé.
    let d = tempfile::tempdir().unwrap();
    for n in ["depot", "volume"] {
        std::fs::create_dir(d.path().join(n)).unwrap();
    }
    std::fs::write(d.path().join("volume/page"), "bonjour").unwrap();
    let mut c = ruche(&["__probe", "coffre"]);
    let o = ok(c.arg(d.path().join("depot")).arg(d.path().join("volume")));
    let (perm, absent, seule) = (1, 2, 30);
    let x32 = match cfg!(target_arch = "x86_64") {
        true => format!("x32 {perm}\n"),
        false => String::new(),
    };
    let voulu = format!(
        "lire 0\necrire-volume {seule}\necrire-depot 0\necrire-racine {seule}\nsortir {absent}\nremonter {absent}\nreseau {perm}\nprogramme {perm}\nioctl {perm}\nmonter {perm}\npoignee {perm}\n{x32}fil 0\nvu /depot /volumes /volumes/v\n"
    );
    assert_eq!(String::from_utf8(o.stdout).unwrap(), voulu);
    assert_eq!(
        std::fs::read(d.path().join("volume/page")).unwrap(),
        b"bonjour"
    );

    // De l'extérieur, pendant une vraie copie.
    let s = Serveur::new();
    let (mut client, pids) = s.copie_longue();
    let st = statut(pids[1]);
    let dac_read_search = "0000000000000004";
    for c in ["CapEff", "CapPrm", "CapBnd"] {
        assert_eq!(st[c], dac_read_search, "{c}");
    }
    for c in ["CapInh", "CapAmb"] {
        assert_eq!(st[c], "0000000000000000", "{c}");
    }
    assert_eq!(st["NoNewPrivs"], "1");
    assert!(st["NSpid"].ends_with("\t1"), "{}", st["NSpid"]);
    let proc = PathBuf::from(format!("/proc/{}", pids[1]));
    for ns in ["net", "mnt", "pid", "ipc", "uts"] {
        let lien = |p: &Path| std::fs::read_link(p.join("ns").join(ns)).unwrap();
        assert_ne!(lien(&proc), lien(Path::new("/proc/self")), "{ns}");
    }
    let net = std::fs::read_to_string(proc.join("net/dev")).unwrap();
    assert_eq!(net.lines().count(), 3, "seulement `lo` : {net}");
    let montes = std::fs::read_to_string(proc.join("mountinfo")).unwrap();
    let montes: Vec<Vec<&str>> = montes.lines().map(|l| l.split(' ').collect()).collect();
    let points = montes.iter().map(|m| (m[4], m[5].split(',').next()));
    let mut points: Vec<_> = points.collect();
    points.sort();
    let (ro, rw) = (Some("ro"), Some("rw"));
    assert_eq!(points, [("/", ro), ("/depot", rw), ("/volumes/v", ro)]);
    let stat = std::fs::read_to_string(proc.join("stat")).unwrap();
    let champs: Vec<&str> = stat.rsplit(')').next().unwrap().split(' ').collect();
    assert_eq!(champs[17], "19", "nice");
    for f in std::fs::read_dir(proc.join("fd")).unwrap().flatten() {
        let cible = std::fs::read_link(f.path()).unwrap();
        let cible = cible.to_string_lossy();
        let attendu = ["socket:", "pipe:", "/dev/null", "/depot", "/volumes/v"];
        assert!(attendu.iter().any(|a| cible.starts_with(a)), "{cible}");
    }
    // Rien de secret n'est visible des autres comptes de la machine.
    for p in &pids {
        let ligne = std::fs::read(format!("/proc/{p}/cmdline")).unwrap();
        assert!(ligne.ends_with(b"\0__coffre\0"), "aucun argument");
        assert!(
            std::fs::read(format!("/proc/{p}/environ"))
                .unwrap()
                .is_empty()
        );
    }
    let _ = client.kill();
    let _ = client.wait();
}

#[test]
fn coffre_dies_with_the_daemon() {
    if sans_root() {
        return;
    }
    for signal in ["-KILL", "-TERM"] {
        let mut s = Serveur::new();
        let (mut client, pids) = s.copie_longue();
        ok(Command::new("kill").args([signal, &s.demon.id().to_string()]));
        s.demon.wait().unwrap();
        let parti = |p: &u32| statut(*p).get("State").is_none_or(|e| e.starts_with('Z'));
        attendre("fin de la copie", || pids.iter().all(parti));
        assert!(!client.wait().unwrap().success());
    }
}

/// Un volume réel, lu avec la seule `CAP_DAC_READ_SEARCH`, puis relu par restic.
/// Pendant que le disque ne répond pas, tout le reste répond.
#[test]
fn unreachable_disk_never_blocks_the_api() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    s.disque.geler(true);
    let mut client = s.lancer().stdout(Stdio::piped()).spawn().unwrap();
    attendre("processus", || !descendants(s.demon.id()).is_empty());
    for _ in 0..10 {
        let debut = Instant::now();
        ok(&mut s.client(&["status"]));
        assert!(
            debut.elapsed() < Duration::from_secs(2),
            "{:?}",
            debut.elapsed()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        client.try_wait().unwrap().is_none(),
        "elle attend le disque"
    );
    s.disque.geler(false);
    let o = client.wait_with_output().unwrap();
    let dit = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success() && dit.contains("✓ m/site → coffre"),
        "{dit}"
    );
    let depot = s.disque.mnt.join("machine-1-1");
    assert!(depot.join("ruche.cle").exists() && depot.join("ruche.generation").exists());
    let mot = s.avec_parts(&["sauvegarde", "cle"]);
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    // Le fichier est à l'utilisateur du conteneur, en 0600.
    let lu = restic(&depot, mot.trim(), &["dump", "latest", "/v/page"]);
    assert_eq!(lu, b"bonjour");
}

/// Du premier dépôt au suivant, par la ligne de commande.
#[test]
fn renewed_key_goes_to_a_new_folder() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    ok(&mut s.lancer());
    let renouveler = |mot: &str| {
        let mut c = s.client(&["sauvegarde", "cle", "--renouveler"]);
        let c = c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut c = c.stderr(Stdio::null()).spawn().unwrap();
        writeln!(c.stdin.take().unwrap(), "{mot}").unwrap();
        c.wait_with_output().unwrap()
    };
    assert!(!renouveler("oui").status.success(), "sans confirmation");
    let o = renouveler("renouveler");
    let dit = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && dit.contains("machine-1-2"), "{dit}");
    ok(&mut s.lancer());
    assert!(s.disque.mnt.join("machine-1-2/ruche.cle").exists());

    // Disque remplacé par un vide : refusé, puis accepté.
    for n in ["machine-1-1", "machine-1-2"] {
        std::fs::remove_dir_all(s.disque.mnt.join(n)).unwrap();
    }
    let o = s.lancer().output().unwrap();
    let dit = String::from_utf8_lossy(&o.stdout);
    assert!(!o.status.success(), "{dit}");
    assert!(
        dit.contains("R1703 : ce n'est pas le disque « coffre »"),
        "{dit}"
    );
    ok(&mut s.client(&["disque", "accepter", "coffre"]));
    ok(&mut s.lancer());
}

/// Sans service nommé, l'état de Ruche est copié aussi, par le même processus
/// enfermé.
#[test]
fn whole_copy_starts_with_the_state() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    let o = ok(&mut s.client(&["sauvegarde", "lancer"]));
    let dit = String::from_utf8_lossy(&o.stdout);
    let lignes: Vec<&str> = dit.lines().collect();
    assert_eq!(lignes.len(), 2, "{dit}");
    assert!(lignes[0].starts_with("✓ ruche/machine → coffre"), "{dit}");
    assert!(lignes[1].starts_with("✓ m/site → coffre"), "{dit}");
    let depot = s.disque.mnt.join("machine-1-1");
    let mot = s.avec_parts(&["sauvegarde", "cle"]);
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    let args = [
        "dump",
        "--tag",
        "service=ruche/machine",
        "latest",
        "/export",
    ];
    let lu = restic(&depot, mot.trim(), &args);
    let lignes: Vec<&[u8]> = lu.splitn(3, |b| *b == b'\n').collect();
    let machine: serde_json::Value = serde_json::from_slice(lignes[0]).unwrap();
    assert_eq!(machine["machine"], 1);
    let etat: serde_json::Value = serde_json::from_slice(lignes[1]).unwrap();
    assert!(etat["objets"].to_string().contains("exemple.org/site"));
}

#[test]
fn a_silent_disk_is_abandoned_and_the_rest_is_still_measured() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    let lire = |args: &[&str]| -> serde_json::Value {
        let o = ok(s.client(args).arg("--json"));
        serde_json::from_slice(&o.stdout).unwrap()
    };
    let coffre = || lire(&["disque", "mesurer", "coffre"])["disques"][0].clone();
    assert_eq!(coffre()["etat"], "attente", "aucune copie encore");
    ok(&mut s.lancer());
    let d = coffre();
    assert_eq!(d["etat"], "meme-machine", "{d}");
    assert!(d["ecriture_ms"].is_number(), "{d}");
    let depot = s.disque.mnt.join("machine-1-1");
    let fichiers = || {
        let noms = std::fs::read_dir(&depot).unwrap().flatten();
        let mut noms: Vec<_> = noms.map(|e| e.file_name()).collect();
        noms.sort();
        noms
    };
    let avant = fichiers();

    // Une mesure tuée pendant un gel peut laisser son fichier.
    s.disque.geler(true);
    assert_eq!(coffre()["etat"], "muet");
    s.disque.geler(false);
    attendre("reprise", || coffre()["etat"] == "meme-machine");

    s.disque.geler(true);
    let debut = Instant::now();
    let d = coffre();
    assert_eq!(d["etat"], "muet", "{d}");
    assert!(debut.elapsed() < Duration::from_secs(8));
    // Le processus vit encore : pas d'autre mesure, et pas d'attente.
    let debut = Instant::now();
    assert_eq!(coffre()["etat"], "muet");
    assert!(debut.elapsed() < Duration::from_secs(2));
    let tous = lire(&["disque"]);
    assert_eq!(tous["disques"][0]["etat"], "bon", "{tous}");
    s.disque.geler(false);
    attendre("reprise", || coffre()["etat"] == "meme-machine");
    // Rien ne reste des mesures tuées, et le disque garde la trace de son silence.
    assert_eq!(fichiers(), avant);
    let d = coffre();
    assert!(d["pire_ms"].as_f64().unwrap() >= 5000.0, "{d}");
    assert_eq!(d["signe"], "⚠", "{d}");
}
