//! `ruche __coffre`, le vrai : enfermement, mort du démon, disque muet. En root
//! (la CI l'est) ; les conteneurs sont essayés en VM, dans `coffre_vm.rs`.

#[path = "restaurer_serveur/mod.rs"]
mod serveur;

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

/// `ruche init`, et les parts qu'il donne.
fn initialiser(data: &Path) -> Vec<String> {
    let o = ok(ruche(&["init", "--data"]).arg(data));
    let texte = String::from_utf8(o.stdout).unwrap();
    let parts = texte
        .lines()
        .filter_map(|l| l.trim().strip_prefix("part ")?.split_once(" : "));
    parts.map(|(_, p)| p.to_owned()).collect()
}

fn demon(data: &Path) -> Child {
    let mut c = ruche(&["server", "--sans-conteneurs", "--socket"]);
    c.arg(data.join("api.sock")).arg("--data").arg(data);
    c.stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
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
        let parts = initialiser(&data);
        let socket = data.join("api.sock");
        let demon = demon(&data);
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

/// `ruche restaurer site`, avec cette réponse à la question.
fn restaurer(s: &Serveur, args: &[&str], reponse: &str) -> (bool, String) {
    let mut c = s.client(&["restaurer", "site", "-n", "m"]);
    let c = c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut c = c.stderr(Stdio::piped()).spawn().unwrap();
    writeln!(c.stdin.take().unwrap(), "{reponse}").unwrap();
    let o = c.wait_with_output().unwrap();
    let dit = [&o.stdout[..], &o.stderr[..]].concat();
    (
        o.status.success(),
        String::from_utf8_lossy(&dit).into_owned(),
    )
}

/// Tout ce qui compte d'un dossier : type, droits, propriétaires, dates, liens,
/// attributs et contenu.
fn portrait(d: &Path) -> Vec<String> {
    let format = "%P %y %m %U:%G %n %l %T@ %s\\n";
    let o = ok(Command::new("find").arg(d).args(["-printf", format]));
    let mut l: Vec<String> = String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let o = ok(Command::new("find")
        .arg(d)
        .args(["-type", "f", "-exec", "sha256sum", "{}", "+"]));
    l.extend(
        String::from_utf8(o.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned),
    );
    let tous = ok(Command::new("find").arg(d));
    for f in String::from_utf8(tous.stdout).unwrap().lines() {
        for nom in ["user.note", "security.capability"] {
            let mut lu = [0u8; 256];
            if let Ok(n) = rustix::fs::lgetxattr(f, nom, &mut lu[..]) {
                l.push(format!("{f} {nom} {:?}", &lu[..n]));
            }
        }
    }
    l.sort();
    l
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

/// Une copie tuée laisse son verrou, et rien d'autre : ce que dit le guide l'enlève, et
/// les copies d'avant sont entières.
#[test]
fn killed_copy_leaves_a_sound_repository() {
    if sans_root() {
        return;
    }
    let mut s = Serveur::new();
    ok(&mut s.lancer());
    let mot = s.avec_parts(&["sauvegarde", "cle"]);
    let depot = s.disque.mnt.join("machine-1-1");
    let (mut client, pids) = s.copie_longue();
    let verrous = || std::fs::read_dir(depot.join("locks")).unwrap().count();
    attendre("verrou", || verrous() > 0);
    ok(Command::new("kill").args(["-KILL", &s.demon.id().to_string()]));
    s.demon.wait().unwrap();
    let parti = |p: &u32| statut(*p).get("State").is_none_or(|e| e.starts_with('Z'));
    attendre("fin de la copie", || pids.iter().all(parti));
    let _ = client.wait();
    assert_eq!(verrous(), 1);

    let mut c = Command::new("restic");
    c.args(["--no-cache", "-r"]).arg(&depot).arg("check");
    let o = c.env("RESTIC_PASSWORD", mot.trim()).output().unwrap();
    let dit = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && dit.contains("locked"), "{dit}");
    // Le verrou porte un autre nom de machine : récent, `unlock` seul le respecte.
    restic(&depot, mot.trim(), &["unlock"]);
    assert_eq!(verrous(), 1);
    restic(&depot, mot.trim(), &["unlock", "--remove-all"]);
    assert_eq!(verrous(), 0);
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    let page = restic(&depot, mot.trim(), &["dump", "latest", "/v/page"]);
    assert_eq!(page, b"bonjour");
}

/// Le ménage aussi tourne enfermé : trois copies du même jour, une seule reste.
#[test]
fn cleanup_runs_under_the_same_filter() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    for texte in ["un", "deux", "trois"] {
        std::fs::write(s.volumes().join("m_site/v/page"), texte).unwrap();
        ok(&mut s.lancer());
    }
    let depot = s.disque.mnt.join("machine-1-1");
    let compter = |d: &str| std::fs::read_dir(depot.join(d)).map_or(0, Iterator::count);
    assert_eq!(compter("snapshots"), 3);
    // Il attend un peu de calme, puis rend le verrou une fois fini.
    let debut = Instant::now();
    while compter("snapshots") != 1 || compter("locks") != 0 {
        assert!(debut.elapsed() < Duration::from_secs(120), "pas de ménage");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(compter("corbeille"), 1);
    let mot = s.avec_parts(&["sauvegarde", "cle"]);
    restic(&depot, mot.trim(), &["check", "--read-data"]);
    let lu = restic(&depot, mot.trim(), &["dump", "latest", "/v/page"]);
    assert_eq!(lu, b"trois");
}

/// La relecture de nuit aussi, sans clé : verrouillé, Ruche voit quand même un fichier qui
/// n'est plus celui de son nom.
#[test]
fn night_reread_runs_under_the_same_filter() {
    if sans_root() {
        return;
    }
    let mut s = Serveur::new();
    ok(&mut s.lancer());
    // De la première part : relu dès la première nuit.
    let faux = s.disque.mnt.join("machine-1-1/keys").join("0".repeat(64));
    std::fs::write(&faux, "pas une clé").unwrap();
    ok(Command::new("kill").arg(s.demon.id().to_string()));
    s.demon.wait().unwrap();
    s.demon = demon(&s.donnees.mnt.join("ruche"));
    let mut dit = String::new();
    attendre("relecture", || {
        let o = s.client(&["sauvegarde"]).output().unwrap();
        dit = String::from_utf8(o.stdout).unwrap();
        dit.contains("W1690")
    });
    assert!(dit.contains("dépôt abîmé sur « coffre »"), "{dit}");
}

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

/// Les fichiers reviennent comme ils étaient, l'accord dit ce qui sera perdu, et
/// `--annuler` remet ceux d'avant. Refuser ne change rien.
#[test]
fn files_come_back_with_their_owners() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    let v = s.volumes().join("m_site/v");
    ok(Command::new("sh").arg("-c").current_dir(&v).arg(
        // Une instance n'écrit que sous ses propres numéros, à partir de 165536 ; un
        // tube ne se copie pas.
        "mkdir -p sous/vide && chown -R 165536:165537 . && chown 200000:200000 page && \
         chown 200001:200002 sous && chmod 2750 sous && \
         head -c 3000000 /dev/urandom > sous/gros && ln sous/gros lien && \
         ln -s /etc/passwd dehors && chown -h 200003:200003 dehors && \
         mknod nul c 1 3 && chmod 666 nul && cp /bin/true suid && chown -h 165536:165536 lien nul suid && chmod 4755 suid && \
         setcap -n 165536 cap_net_raw+ep sous/gros && \
         touch -d '2020-01-02 03:04:05.678' sous/vide page",
    ));
    let note = rustix::fs::XattrFlags::empty();
    rustix::fs::lsetxattr(v.join("page"), "user.note", b"oui", note).unwrap();
    let avant = portrait(&v);
    let texte = avant.join("\n");
    assert!(
        texte.contains("user.note") && texte.contains("security.capability"),
        "{texte}"
    );
    ok(&mut s.lancer());
    std::fs::remove_dir_all(v.join("sous")).unwrap();
    std::fs::write(v.join("page"), "ecrasee").unwrap();
    std::fs::write(v.join("neuve"), "apres").unwrap();
    let gate = portrait(&v);
    let ino = || std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&v).unwrap());
    let ancien = ino();

    let (bien, dit) = restaurer(&s, &[], "non");
    assert!(!bien && dit.contains("Rien n'a changé"), "{dit}");
    assert!(
        dit.contains("tout ce qui a été écrit depuis") && dit.contains("disque « coffre »"),
        "{dit}"
    );
    assert_eq!((portrait(&v), ino()), (gate.clone(), ancien));

    let (bien, dit) = restaurer(&s, &[], "restaurer");
    assert!(bien && dit.contains("✓ restauré"), "{dit}");
    assert!(!dit.contains('⚠'), "{dit}");
    assert_eq!(portrait(&v), avant);
    let (bien, dit) = restaurer(&s, &["--annuler"], "annuler");
    assert!(bien, "{dit}");
    assert_eq!((portrait(&v), ino()), (gate, ancien));

    let o = ok(&mut s.client(&["sauvegarde"]));
    let t = String::from_utf8_lossy(&o.stdout);
    assert!(t.contains("m/site") && t.contains("(coffre)"), "{t}");
    let o = ok(&mut s.client(&["sauvegarde", "lister", "site", "-n", "m", "--json"]));
    let l: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let id = l["disques"][0]["copies"][0]["copie"].as_str().unwrap();
    let mot = s.avec_parts(&["sauvegarde", "cle"]);
    let depot = s.disque.mnt.join("machine-1-1");
    let vrais = restic(&depot, mot.trim(), &["snapshots", "--json"]);
    assert!(String::from_utf8(vrais).unwrap().contains(id), "{l}");
    // Aucun verrou laissé.
    restic(&depot, mot.trim(), &["check", "--read-data"]);
}

/// Restaurer passe avant tout : ni disque plein ni lecture seule ne l'empêchent.
#[test]
fn full_or_read_only_disk_still_restores() {
    if sans_root() {
        return;
    }
    let s = Serveur::new();
    ok(&mut s.lancer());
    let page = s.volumes().join("m_site/v/page");
    let remonter = |o: &str| {
        ok(Command::new("mount").args(["-o", o]).arg(&s.disque.mnt));
    };
    let plein = || {
        let bourre = s.disque.mnt.join("bourre");
        let mut c = Command::new("sh");
        c.arg("-c").arg("cat /dev/zero > \"$0\"; sync").arg(bourre);
        c.stderr(Stdio::null()).status().unwrap();
        // Plus un seul bloc, même réservé à root.
        let f = s.disque.mnt.join("reste");
        assert!(std::fs::write(f, [1; 9000]).is_err());
    };
    remonter("remount,ro");
    std::fs::write(&page, "ecrasee").unwrap();
    let (bien, dit) = restaurer(&s, &[], "restaurer");
    assert!(bien && dit.contains("sans verrou"), "{dit}");
    assert_eq!(std::fs::read(&page).unwrap(), b"bonjour");

    remonter("remount,rw");
    plein();
    std::fs::write(&page, "ecrasee").unwrap();
    let (bien, dit) = restaurer(&s, &[], "restaurer");
    assert!(bien && dit.contains("sans verrou"), "{dit}");
    assert_eq!(std::fs::read(&page).unwrap(), b"bonjour");
}

/// Celui qui rend garde de quoi remettre propriétaires et droits, rien de plus, et
/// n'écrit que dans le volume neuf.
#[test]
fn restoring_process_sees_only_the_new_volume() {
    if sans_root() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    for n in ["depot", "volume"] {
        std::fs::create_dir(d.path().join(n)).unwrap();
    }
    std::fs::write(d.path().join("volume/page"), "bonjour").unwrap();
    let mut c = ruche(&["__probe", "coffre"]);
    let c = c.arg(d.path().join("depot")).arg(d.path().join("volume"));
    let o = ok(c.arg("rendre"));
    let dit = String::from_utf8(o.stdout).unwrap();
    for refuse in [
        "ecrire-racine",
        "sortir",
        "remonter",
        "reseau",
        "programme",
        "ioctl",
        "monter",
        "poignee",
    ] {
        let l = dit.lines().find(|l| l.starts_with(&format!("{refuse} ")));
        assert!(l.is_some_and(|l| !l.ends_with(" 0")), "{refuse} : {dit}");
    }
    assert!(
        dit.ends_with("vu /depot /proc /volumes /volumes/v\n"),
        "{dit}"
    );

    let s = Serveur::new();
    let gros = s.volumes().join("m_site/v/gros");
    ok(Command::new("sh")
        .arg("-c")
        .arg("head -c 60M /dev/urandom > \"$0\"")
        .arg(&gros));
    ok(&mut s.lancer());
    let mut client = s.client(&["restaurer", "site", "-n", "m"]);
    let client = client.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut client = client.stderr(Stdio::null()).spawn().unwrap();
    // Figé dès qu'il écrit, le temps de le regarder.
    let mut pids = Vec::new();
    attendre("restauration", || {
        pids = descendants(s.demon.id());
        let Some(p) = pids.get(1) else { return false };
        if statut(*p).get("Seccomp").is_none_or(|s| s != "2") {
            return false;
        }
        let montes = std::fs::read_to_string(format!("/proc/{p}/mountinfo"));
        if !montes.unwrap_or_default().contains(" /volumes/") {
            return false;
        }
        ok(Command::new("kill").args(["-STOP", &p.to_string()]));
        true
    });
    let st = statut(pids[1]);
    // CHOWN, DAC_OVERRIDE, DAC_READ_SEARCH, FOWNER, FSETID, MKNOD, SETFCAP.
    let voulues = [0, 1, 2, 3, 4, 27, 31].iter().fold(0u64, |m, b| m | 1 << b);
    for c in ["CapEff", "CapPrm", "CapBnd"] {
        assert_eq!(st[c], format!("{voulues:016x}"), "{c}");
    }
    for c in ["CapInh", "CapAmb"] {
        assert_eq!(st[c], "0000000000000000", "{c}");
    }
    assert_eq!(st["NoNewPrivs"], "1");
    let proc = PathBuf::from(format!("/proc/{}", pids[1]));
    let montes = std::fs::read_to_string(proc.join("mountinfo")).unwrap();
    let montes: Vec<Vec<&str>> = montes.lines().map(|l| l.split(' ').collect()).collect();
    let points = montes.iter().map(|m| (m[4], m[5].split(',').next(), m[3]));
    let mut points: Vec<_> = points.collect();
    points.sort();
    let (ro, rw) = (Some("ro"), Some("rw"));
    let vus: Vec<_> = points.iter().map(|p| (p.0, p.1)).collect();
    assert_eq!(
        vus,
        [("/", ro), ("/depot", rw), ("/proc", ro), ("/volumes/v", rw)]
    );
    assert!(
        points[3].2.contains("/_neufs/"),
        "le volume neuf : {points:?}"
    );
    let net = std::fs::read_to_string(proc.join("net/dev")).unwrap();
    assert_eq!(net.lines().count(), 3, "seulement `lo` : {net}");

    // Le démon meurt : elle aussi, et rien n'a changé.
    let pid = s.demon.id().to_string();
    ok(Command::new("kill").args(["-KILL", &pid]));
    let parti = |p: &u32| statut(*p).get("State").is_none_or(|e| e.starts_with('Z'));
    attendre("fin", || pids.iter().all(parti));
    let _ = client.wait();
    assert_eq!(std::fs::metadata(&gros).unwrap().len(), 60 << 20);
}

/// La mesure lit un disque qu'on peut avoir branché ici exprès : elle n'a droit qu'à
/// ce que `__coffre` peut demander au noyau.
#[test]
fn disk_measure_runs_under_the_same_filter() {
    let d = tempfile::tempdir().unwrap();
    // Un tube plein : elle reste là au moment de répondre.
    let (_lire, ecrire) = rustix::pipe::pipe().unwrap();
    rustix::io::ioctl_fionbio(&ecrire, true).unwrap();
    while rustix::io::write(&ecrire, &[0; 4096]).is_ok() {}
    while rustix::io::write(&ecrire, &[0]).is_ok() {}
    rustix::io::ioctl_fionbio(&ecrire, false).unwrap();
    let mut c = ruche(&["__mesure"]);
    let mut c = c.arg(d.path()).stdout(ecrire).spawn().unwrap();
    let statut = format!("/proc/{}/status", c.id());
    let debut = Instant::now();
    let mut enferme = false;
    while !enferme && debut.elapsed() < Duration::from_secs(10) {
        let s = std::fs::read_to_string(&statut).unwrap();
        enferme = s.contains("Seccomp:\t2") && s.contains("NoNewPrivs:\t1");
        std::thread::sleep(Duration::from_millis(20));
    }
    c.kill().unwrap();
    c.wait().unwrap();
    assert!(enferme);
}
