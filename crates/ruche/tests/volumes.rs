//! Taille des volumes : imposée par le noyau, sans jamais bloquer un volume
//! qui la dépassait déjà. Root, ext4 et module `quota_v2` requis : lancé dans
//! la VM par `scripts/it-vm.sh test -p ruche --test volumes`.

mod common;

use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;
use ruche_runtime::quota::{self, Usage};

const MIB: u64 = 1 << 20;

fn write(p: &Path, mib: u64) {
    std::fs::write(p, vec![7u8; (mib * MIB) as usize]).unwrap();
}

/// `dd` sous un compte ordinaire : root passe outre les quotas.
fn dd(to: &Path, mib: u64) -> Result<(), String> {
    let out = Command::new("dd")
        .args(["if=/dev/zero", "bs=1M", "status=none"])
        .arg(format!("count={mib}"))
        .arg(format!("of={}", to.display()))
        .env("LC_ALL", "C")
        .uid(1500)
        .gid(1500)
        .output()
        .unwrap();
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
    }
}

/// Volume rempli avant l'arrivée des quotas : tout est compté, rien n'est
/// changé, et l'application renomme ses fichiers comme avant.
#[test]
#[ignore = "root, ext4, quota_v2 : lancé dans la VM (RUCHE_IT=1)"]
fn existing_volume_is_counted_then_capped() {
    let fs = ext4();
    let vol = fs.mnt.path().join("vol");
    let (a, b) = (vol.join("a"), vol.join("a/b"));
    std::fs::create_dir_all(&b).unwrap();
    write(&vol.join("un"), 3);
    write(&b.join("deux"), 4);
    std::fs::hard_link(b.join("deux"), a.join("lien")).unwrap();
    // Un lien vers l'extérieur ne doit pas entraîner sa cible.
    let outside = fs.mnt.path().join("dehors");
    write(&outside, 9);
    symlink(&outside, a.join("sortie")).unwrap();
    ok(Command::new("mkfifo").arg(a.join("tube")));
    assert!(quota::enable(&vol).is_err(), "disque sans quotas");
    fs.add_quotas();
    quota::enable(&vol).unwrap();
    quota::enable(&vol).unwrap();
    for p in [&vol, &a, &b] {
        std::os::unix::fs::chown(p, Some(1500), Some(1500)).unwrap();
    }

    // Déjà trop gros : aucun plafond, l'application continue d'écrire.
    assert_eq!(quota::usage(&vol).unwrap(), None);
    let u = quota::prepare(&vol, Some(5 * MIB), false).unwrap();
    assert!((7 * MIB..8 * MIB).contains(&u.used), "{u:?}");
    assert_eq!(u.limit, None);
    dd(&b.join("trois"), 2).unwrap();
    std::fs::rename(b.join("deux"), vol.join("deux")).unwrap();
    std::fs::rename(&b, vol.join("b")).unwrap();

    // Assez de place : plafond, que l'application rencontre.
    let u = quota::prepare(&vol, Some(12 * MIB), false).unwrap();
    assert_eq!(u.limit, Some(12 * MIB));
    let e = dd(&a.join("quatre"), 9).unwrap_err();
    assert!(e.contains("Disk quota exceeded"), "{e}");
    let Usage { used, limit, .. } = quota::usage(&vol).unwrap().unwrap();
    assert!(used <= 12 * MIB && used > 11 * MIB, "{used}");
    assert_eq!(limit, Some(12 * MIB));
    // Les voisins ne sentent rien.
    let neighbour = fs.mnt.path().join("voisin");
    std::fs::create_dir(&neighbour).unwrap();
    std::os::unix::fs::chown(&neighbour, Some(1500), Some(1500)).unwrap();
    dd(&neighbour.join("x"), 20).unwrap();

    // Root d'un conteneur ne sort pas ses fichiers du compte.
    let mine = a.join("quatre");
    let out = Command::new("unshare")
        .args(["-Ur", "chattr", "-p", "0"])
        .arg(&mine)
        .uid(1500)
        .gid(1500)
        .output()
        .unwrap();
    assert!(!out.status.success(), "projet changé depuis un userns");
    assert_eq!(std::fs::metadata(&mine).unwrap().uid(), 1500);

    // Plafond relevé, puis retiré.
    quota::prepare(&vol, Some(30 * MIB), false).unwrap();
    dd(&mine, 9).unwrap();
    assert_eq!(quota::prepare(&vol, None, false).unwrap().limit, None);
    dd(&mine, 40).unwrap();
}

/// Crée des fichiers vides sous un compte ordinaire, jusqu'à `n` ou l'échec ;
/// rend combien, et l'erreur.
fn vides(dans: &Path, prefixe: &str, n: u32) -> (u64, String) {
    let boucle = format!(
        "i=0; while [ $i -lt {n} ]; do : > {prefixe}$i || break; i=$((i+1)); done; echo $i"
    );
    let out = Command::new("bash")
        .args(["-c", &boucle])
        .current_dir(dans)
        .env("LC_ALL", "C")
        .uid(1500)
        .gid(1500)
        .output()
        .unwrap();
    let faits = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    (faits, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Des fichiers vides ne prennent pas de place, mais le disque n'en a qu'un
/// nombre fini : chaque volume a sa part.
#[test]
#[ignore = "root, ext4, quota_v2 : lancé dans la VM (RUCHE_IT=1)"]
fn empty_files_hit_a_limit() {
    let fs = ext4();
    let (vol, voisin) = (fs.mnt.path().join("vol"), fs.mnt.path().join("voisin"));
    fs.add_quotas();
    quota::enable(fs.mnt.path()).unwrap();
    for p in [&vol, &voisin] {
        std::fs::create_dir(p).unwrap();
        std::os::unix::fs::chown(p, Some(1500), Some(1500)).unwrap();
        let u = quota::prepare(p, Some(64 * MIB), false).unwrap();
        assert_eq!(u.file_limit, Some(4096));
    }
    let (faits, e) = vides(&vol, "f", 5000);
    assert!((4000..=4096).contains(&faits), "{faits}");
    assert!(e.contains("Disk quota exceeded"), "{e}");
    assert_eq!(vides(&voisin, "f", 50).0, 50);

    // Une taille plus grande en permet plus.
    let u = quota::prepare(&vol, Some(128 * MIB), false).unwrap();
    assert_eq!(u.file_limit, Some(8192));
    assert_eq!(vides(&vol, "g", 500).0, 500);
    // Déjà plus que permis : l'application en crée toujours.
    let u = quota::prepare(&vol, Some(64 * MIB), false).unwrap();
    assert!(u.file_limit.is_none() && u.limit.is_some(), "{u:?}");
    assert_eq!(vides(&vol, "h", 50).0, 50);

    // Sous un quota d'équipe, baisser la taille ne retire pas le plafond.
    quota::prepare(&vol, Some(128 * MIB), true).unwrap();
    let u = quota::prepare(&vol, Some(64 * MIB), true).unwrap();
    assert_eq!(u.file_limit, Some(u.files));
    assert_eq!(vides(&vol, "i", 5).0, 0);
    assert!(dd(&voisin.join("gros"), 20).is_ok());
    let u = quota::prepare(&voisin, Some(MIB), true).unwrap();
    assert!(u.limit == Some(u.used) && u.used > 19 * MIB, "{u:?}");
    assert!(dd(&voisin.join("autre"), 5).is_err());

    // Une copie revient avec tous ses fichiers ; le lancement suivant les compte.
    let remise = fs.mnt.path().join("remise");
    std::fs::create_dir(&remise).unwrap();
    std::os::unix::fs::chown(&remise, Some(1500), Some(1500)).unwrap();
    let u = quota::prepare_remise(&remise, Some(16 * MIB)).unwrap();
    assert_eq!((u.limit, u.file_limit), (Some(16 * MIB), None));
    assert_eq!(vides(&remise, "f", 1500).0, 1500);
    let u = quota::prepare(&remise, Some(16 * MIB), true).unwrap();
    assert!(u.file_limit.is_none(), "{u:?}");

    // De même quand le reste arrive après le départ du service, qui a remis le plafond.
    let (tot, atelier) = (fs.mnt.path().join("tot"), fs.mnt.path().join("atelier"));
    for d in [&tot, &atelier] {
        std::fs::create_dir(d).unwrap();
        std::os::unix::fs::chown(d, Some(1500), Some(1500)).unwrap();
    }
    let u = quota::prepare(&tot, Some(16 * MIB), true).unwrap();
    assert_eq!(u.file_limit, Some(1024));
    quota::joindre(&tot, &atelier).unwrap();
    assert_eq!(vides(&atelier, "f", 1500).0, 1500);
    std::fs::rename(atelier.join("f0"), tot.join("f0")).unwrap();
    let u = quota::usage(&tot).unwrap().unwrap();
    assert_eq!((u.limit, u.file_limit), (Some(16 * MIB), None));
}

/// Un service qui remplit son volume ne gêne pas son voisin ; un volume déjà
/// trop gros garde ses données et continue de s'écrire.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, quota_v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn services_keep_to_their_size() {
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
    // `RUCHE_J1` : le service naît sous une version précédente.
    let old = std::env::var_os("RUCHE_J1").map_or_else(bin, Into::into);
    let d = Daemon::start_as(&old, &data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let service = |name: &str, size: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"maison\"\nports = [8080]\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 8080\ninterval = \"1s\"\n[volumes.data]\npath = \"/data\"\n{size}[load]\ncommand = [\"/probe\", \"__probe\", \"recevoir\", \"/data/recu\"]\n"
        )
    };
    let ns = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
    );
    let files = [
        ("a.toml", ns),
        ("b.toml", service("db", "size = \"16Mi\"\n")),
        ("c.toml", service("libre", "")),
    ];
    apply(&d.socket, &objs, &files);
    let text = |d: &Daemon| {
        let o = ruche(&d.socket, &["status"]);
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let wait = |d: &Daemon, what: &dyn Fn(&str) -> bool| {
        let start = Instant::now();
        loop {
            let s = text(d);
            if what(&s) {
                return s;
            }
            let late = start.elapsed() > Duration::from_secs(90);
            assert!(!late, "{s}\n{}", log_of(&data));
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let ready = |s: &str| s.matches("(prête)").count() == 2;
    let load = |d: &Daemon, name: &str, mib: u64| {
        let f = fs.mnt.path().join("envoi");
        write(&f, mib);
        let f = f.to_str().unwrap();
        let o = ruche(&d.socket, &["load", name, "-n", "maison", "-f", f]);
        eprint!("{name}, {mib} Mio : {}", String::from_utf8_lossy(&o.stderr));
        o.status.success()
    };

    wait(&d, &ready);
    assert!(load(&d, "db", 30));
    let same = instances(&data);
    d.stop();

    // Mise à jour sur un disque sans quotas : les conteneurs restent, rien
    // n'est imposé, et `ruche status` le dit.
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    wait(&d, &|s| ready(s) && s.contains("taille non imposée"));
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(instances(&data), same, "aucun service relancé");
    let before = std::fs::read(data.join("volumes/maison_db/data/recu")).unwrap();
    d.stop();
    Purge::now();
    fs.add_quotas();

    // Avec quotas, un volume deux fois trop gros : intact, et toujours ouvert.
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    let s = wait(&d, &|s| ready(s) && s.contains("laissé sans plafond"));
    assert!(!s.contains("maison/libre` :"), "{s}");
    let now = std::fs::read(data.join("volumes/maison_db/data/recu")).unwrap();
    assert!(now == before, "contenu changé");
    assert!(load(&d, "db", 32), "un volume trop gros reste ouvert");

    // Place libérée, puis relance : la taille est imposée.
    assert!(load(&d, "db", 5));
    wait(&d, &|s| s.contains("au prochain `ruche restart`"));
    let old = instances(&data);
    assert!(
        ruche(&d.socket, &["restart", "db", "-n", "maison"])
            .status
            .success()
    );
    wait(&d, &|s| {
        // Le seul avertissement qui reste : ces services n'ont pas de copies.
        let autres = |l: &str| l.contains('⚠') && !l.contains("aucune sauvegarde");
        ready(s) && !s.lines().any(autres) && instances(&data) != old
    });
    assert!(!load(&d, "db", 30), "le volume ne dépasse pas sa taille");
    let s = wait(&d, &|s| s.contains("presque plein"));
    assert!(ready(&s), "le service reste en marche : {s}");
    assert!(load(&d, "libre", 40), "le voisin garde sa place");

    // Ruche redémarre sans toucher aux conteneurs ; le plafond tient.
    let same = instances(&data);
    d.stop();
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);
    wait(&d, &|s| ready(s) && s.contains("presque plein"));
    assert_eq!(instances(&data), same);
    assert!(!load(&d, "db", 30));

    // Le service part, ses données restent jusqu'à ce qu'on les efface ; le
    // voisin garde les siennes, et la place revient.
    let vieux = data.join("volumes/maison_libre");
    let libre = || rustix::fs::statvfs(&data).unwrap().f_bavail;
    let o = ruche(&d.socket, &["delete", "service", "libre", "-n", "maison"]);
    let dit = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(dit.contains("ruche volume delete libre/data"), "{dit}");
    let o = ruche(&d.socket, &["volume", "-n", "maison"]);
    let dit = String::from_utf8_lossy(&o.stdout).to_string();
    let ligne = dit.lines().find(|l| l.contains("maison/libre/data"));
    let ligne = ligne.unwrap_or_else(|| panic!("{dit}"));
    assert!(ligne.contains("laissé depuis"), "{dit}");
    assert!(vieux.join("data").exists());
    let avant = libre();
    let debut = Instant::now();
    loop {
        // Refusé tant que l'instance s'arrête.
        let o = ruche(
            &d.socket,
            &["volume", "delete", "libre/data", "-n", "maison", "--oui"],
        );
        if o.status.success() {
            break;
        }
        let e = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(e.contains("encore utilisé"), "{e}");
        assert!(debut.elapsed() < Duration::from_secs(60), "{e}");
        std::thread::sleep(Duration::from_secs(1));
    }
    while std::fs::read_dir(&vieux).unwrap().count() > 1 {
        assert!(
            debut.elapsed() < Duration::from_secs(90),
            "place non rendue"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let rendu = (libre() - avant) * rustix::fs::statvfs(&data).unwrap().f_frsize;
    assert!(rendu > 38 * MIB, "{rendu} octets rendus");
    let o = ruche(
        &d.socket,
        &["volume", "delete", "db/data", "-n", "maison", "--oui"],
    );
    assert!(String::from_utf8_lossy(&o.stderr).contains("R0837"));
    assert!(data.join("volumes/maison_db/data/recu").exists());
    d.stop();
}
