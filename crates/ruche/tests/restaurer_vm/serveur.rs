//! Un serveur entier remonté depuis ses copies, avec de vrais conteneurs.

use super::*;

/// La commande sur ce serveur, avec ces lignes en entrée.
pub(super) fn remonter(e: &Essai, args: &[&str], lignes: &[&str]) -> (bool, String) {
    let mut c = Command::new(bin());
    c.arg("--socket").arg(e.data().join("api.sock"));
    c.args(["restaurer", "--machine", "--data"]).arg(e.data());
    let c = c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut c = c.stderr(Stdio::piped()).spawn().unwrap();
    let _ = writeln!(c.stdin.take().unwrap(), "{}", lignes.join("\n"));
    let o = c.wait_with_output().unwrap();
    let dit = [&o.stdout[..], &o.stderr[..]].concat();
    (
        o.status.success(),
        String::from_utf8_lossy(&dit).into_owned(),
    )
}

/// Le service repart sur son volume, chiffré avec sa clé d'avant ; l'autre, jamais
/// copié, est nommé et reste arrêté.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn new_server_gets_everything_back() {
    use std::os::unix::fs::MetadataExt;
    let reg = TestRegistry::start().await;
    let mut e = Essai::new(&reg).await;
    let (_, addr) = e.service(FICHIERS);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    e.ecrire("y", "a garder");
    let droits = std::fs::metadata(e.volume().join("x")).unwrap();
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"jamais\"\nnamespace = \"maison/site\"\nports = [8080]\n[image]\nref = \"{}\"\n[resources]\ncpu = \"100m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[volumes.data]\npath = \"/data\"\n[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/n-existe-pas\"]\n",
        e.image
    ));
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(!bien && dit.contains("jamais"), "{dit}");

    // L'ancien serveur disparaît, avec ses données.
    e.demon.take().unwrap().stop();
    Purge::now();
    e.donnees = ext4();
    let neuves = init(&e.data());
    let disque = e.disque.mnt.path().display().to_string();
    let nom = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let (a, b) = (e.parts[1].clone(), e.parts[2].clone());
    let depuis = ["--depuis", &*disque];
    let (bien, dit) = remonter(&e, &depuis, &[&neuves[0], &neuves[1], nom.trim()]);
    assert!(!bien && dit.contains("R1401"), "{dit}");
    let (bien, dit) = remonter(&e, &depuis, &[&a, &b, nom.trim()]);
    assert!(bien && dit.contains("maison/site/web"), "{dit}");

    // Démarré, rien ne tourne sur un volume vide.
    e.demarrer();
    std::thread::sleep(Duration::from_secs(5));
    assert!(instances(&e.data()).is_empty(), "{}", log_of(&e.data()));
    let (bien, dit) = remonter(&e, &[], &[]);
    assert!(!bien, "{dit}");
    assert!(dit.contains("maison/site/jamais : aucune copie"), "{dit}");
    assert!(
        dit.contains("1 service(s) sur 2"),
        "{dit}\n{}",
        log_of(&e.data())
    );

    let (_, addr) = e.prete();
    assert_eq!(e.lu("y").as_deref(), Some("a garder"));
    assert_eq!(e.lu("x").as_deref(), Some("x"));
    let m = std::fs::metadata(e.volume().join("x")).unwrap();
    assert_eq!((m.uid(), m.gid()), (droits.uid(), droits.gid()));
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    assert_eq!(instances(&e.data()).len(), 1);
    // Il continue les copies, et redémarre avec les mêmes parts.
    e.copier();
    e.demon.take().unwrap().stop();
    e.demarrer();
    e.prete();
    assert_eq!(e.lu("y").as_deref(), Some("a garder"));
}
