//! Le vrai programme `restic` relit ce que nous écrivons, et l'inverse. Son
//! absence fait échouer ces tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ruche_coffre::{CoffreError, Depot, Dossier, Empreinte, Sorte};

const MOT_DE_PASSE: &str = "un mot de passe d'essai";

/// Dossier d'essai, effacé à la fin.
struct Essai(PathBuf);

impl Essai {
    fn new() -> Self {
        static SUIVANT: AtomicU32 = AtomicU32::new(0);
        let n = SUIVANT.fetch_add(1, Ordering::Relaxed);
        let dossier = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("coffre-{}-{n}", std::process::id()));
        fs::create_dir_all(dossier.join("depot")).unwrap();
        Essai(dossier)
    }

    fn depot(&self) -> PathBuf {
        self.0.join("depot")
    }

    fn support(&self) -> Arc<Dossier> {
        Arc::new(Dossier::ouvrir(&self.depot()).unwrap())
    }

    fn creer(&self) -> Depot {
        Depot::creer(self.support(), MOT_DE_PASSE).unwrap()
    }

    fn ouvrir(&self) -> Result<Depot, CoffreError> {
        Depot::ouvrir(self.support(), MOT_DE_PASSE)
    }

    fn restic(&self, args: &[&str]) -> Output {
        Command::new("restic")
            .arg("--no-cache")
            .arg("-r")
            .arg(self.depot())
            .args(args)
            .env("RESTIC_PASSWORD", MOT_DE_PASSE)
            .output()
            .expect("le programme `restic` doit être installé (apt install restic)")
    }

    /// Lance restic, qui doit réussir, et rend sa sortie.
    fn restic_ok(&self, args: &[&str]) -> Vec<u8> {
        let s = self.restic(args);
        assert!(
            s.status.success(),
            "restic {args:?} : {}{}",
            String::from_utf8_lossy(&s.stdout),
            String::from_utf8_lossy(&s.stderr)
        );
        s.stdout
    }

    /// Fichiers d'un dossier du dépôt, sous-dossiers compris.
    fn fichiers(&self, dossier: &str) -> Vec<PathBuf> {
        fn suivre(d: &Path, liste: &mut Vec<PathBuf>) {
            for e in fs::read_dir(d).into_iter().flatten() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    suivre(&p, liste);
                } else {
                    liste.push(p);
                }
            }
        }
        let mut liste = Vec::new();
        suivre(&self.depot().join(dossier), &mut liste);
        liste
    }
}

impl Drop for Essai {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Octets sans motif, toujours les mêmes pour une graine.
fn hasard(taille: usize, graine: u64) -> Vec<u8> {
    let mut x = graine.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut octets = Vec::with_capacity(taille + 8);
    while octets.len() < taille {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        octets.extend_from_slice(&x.to_le_bytes());
    }
    octets.truncate(taille);
    octets
}

/// Pose un instantané d'un seul fichier, `fichier`, fait de ces morceaux. Rend
/// son nom.
fn instantane(depot: &mut Depot, contenu: &[Empreinte], taille: usize) -> String {
    let morceaux: Vec<_> = contenu.iter().map(|e| format!("\"{e}\"")).collect();
    let date = "2026-12-27T00:00:00Z";
    let arbre = format!(
        "{{\"nodes\":[{{\"name\":\"fichier\",\"type\":\"file\",\"mode\":420,\"mtime\":\"{date}\",\
         \"atime\":\"{date}\",\"ctime\":\"{date}\",\"uid\":0,\"gid\":0,\"size\":{taille},\
         \"links\":1,\"content\":[{}]}}]}}\n",
        morceaux.join(",")
    );
    let arbre = depot.deposer(Sorte::Arbre, arbre.as_bytes()).unwrap();
    let json = format!(
        "{{\"time\":\"{date}\",\"tree\":\"{arbre}\",\"paths\":[\"/essai\"],\"hostname\":\"essai\"}}"
    );
    depot.poser_instantane(json.as_bytes()).unwrap().to_string()
}

/// Dépôt avec un fichier de `taille` octets, moitié hasard, moitié texte.
fn remplir(essai: &Essai, taille: usize) -> (Vec<u8>, Vec<Empreinte>) {
    let mut contenu = hasard(taille / 2, 1);
    contenu.extend(
        b"du texte qui se compresse bien, "
            .iter()
            .cycle()
            .take(taille - taille / 2),
    );
    let mut depot = essai.creer();
    let ids: Vec<_> = contenu
        .chunks(1 << 20)
        .map(|m| depot.deposer(Sorte::Donnees, m).unwrap())
        .collect();
    instantane(&mut depot, &ids, contenu.len());
    depot.cloturer().unwrap();
    (contenu, ids)
}

#[test]
fn restic_reads_what_we_write() {
    // 10 Mo tiennent dans un paquet, 60 Mo en demandent plusieurs.
    for (taille, paquets) in [(10_000_000, 2), (60_000_000, 3)] {
        let essai = Essai::new();
        let (contenu, _) = remplir(&essai, taille);
        let sortie = essai.restic_ok(&["check", "--read-data"]);
        let sortie = String::from_utf8_lossy(&sortie);
        assert!(sortie.contains("no errors were found"), "{sortie}");
        assert!(essai.restic_ok(&["dump", "latest", "/fichier"]) == contenu);
        assert!(essai.fichiers("data").len() >= paquets);
    }
}

#[test]
fn we_read_what_restic_writes() {
    let essai = Essai::new();
    essai.restic_ok(&["init", "--repository-version", "2"]);
    let source = essai.0.join("source");
    fs::create_dir(&source).unwrap();
    let mut grand = hasard(3_000_000, 2);
    grand.extend(vec![b'a'; 3_000_000]);
    let petit = b"trois petits mots".repeat(20);
    fs::write(source.join("grand"), &grand).unwrap();
    fs::write(source.join("petit"), &petit).unwrap();
    let chemin = source.to_str().unwrap();
    essai.restic_ok(&["backup", chemin]);
    // Sans compression : morceaux et index écrits autrement.
    let brut = b"range sans compression".repeat(20);
    fs::write(source.join("brut"), &brut).unwrap();
    essai.restic_ok(&["backup", "--compression", "off", chemin]);

    let depot = essai.ouvrir().unwrap();
    let config: serde_json::Value =
        serde_json::from_slice(&essai.restic_ok(&["cat", "config"])).unwrap();
    assert_eq!(config["id"], depot.id());
    assert_eq!(depot.prendre(&Empreinte::de(&petit)).unwrap(), petit);
    assert_eq!(depot.prendre(&Empreinte::de(&brut)).unwrap(), brut);

    let liste = String::from_utf8(essai.restic_ok(&["list", "blobs"])).unwrap();
    let mut octets = 0;
    for ligne in liste.lines() {
        let (sorte, id) = ligne.split_once(' ').unwrap();
        let lu = depot.prendre(&Empreinte::lire(id).unwrap()).unwrap();
        assert_eq!(Empreinte::de(&lu).to_string(), id);
        octets += if sorte == "data" { lu.len() } else { 0 };
    }
    assert!(octets >= grand.len() + petit.len() + brut.len());

    // Et nous ajoutons au dépôt de restic, qui l'accepte.
    let mut depot = depot;
    assert_eq!(
        depot.deposer(Sorte::Donnees, &petit).unwrap(),
        Empreinte::de(&petit)
    );
    let ajout = depot.deposer(Sorte::Donnees, b"ajout").unwrap();
    let nom = instantane(&mut depot, &[ajout], 5);
    depot.cloturer().unwrap();
    essai.restic_ok(&["check", "--read-data"]);
    assert_eq!(essai.restic_ok(&["dump", &nom, "/fichier"]), b"ajout");
}

#[test]
fn same_block_is_stored_once() {
    let essai = Essai::new();
    let bloc = hasard(1 << 20, 3);
    let mut depot = essai.creer();
    let id = depot.deposer(Sorte::Donnees, &bloc).unwrap();
    // Encore dans le paquet ouvert, puis écrit, puis après réouverture.
    assert_eq!(depot.deposer(Sorte::Donnees, &bloc).unwrap(), id);
    assert_eq!(depot.prendre(&id).unwrap(), bloc);
    depot.cloturer().unwrap();
    assert_eq!(depot.deposer(Sorte::Donnees, &bloc).unwrap(), id);
    depot.cloturer().unwrap();
    let mut depot = essai.ouvrir().unwrap();
    assert_eq!(depot.deposer(Sorte::Donnees, &bloc).unwrap(), id);
    assert_eq!(depot.prendre(&id).unwrap(), bloc);
    depot.cloturer().unwrap();
    let paquets = essai.fichiers("data");
    assert_eq!(paquets.len(), 1);
    assert!(fs::metadata(&paquets[0]).unwrap().len() < (1 << 20) + 4096);
    assert_eq!(essai.fichiers("index").len(), 1);
    essai.restic_ok(&["check", "--read-data"]);
}

#[test]
fn altered_byte_is_an_error_not_garbage() {
    let essai = Essai::new();
    let (contenu, ids) = remplir(&essai, 4_000_000);
    let paquet = |essai: &Essai| {
        let mut p = essai.fichiers("data");
        p.sort_by_key(|p| fs::metadata(p).unwrap().len());
        p.pop().unwrap()
    };
    let taille = fs::metadata(paquet(&essai)).unwrap().len() as usize;
    let premier = |d: &str| essai.fichiers(d).pop().unwrap();
    let relire = || -> Result<Vec<u8>, CoffreError> {
        let depot = essai.ouvrir()?;
        let mut tout = Vec::new();
        for id in &ids {
            tout.extend(depot.prendre(id)?);
        }
        Ok(tout)
    };
    assert!(relire().unwrap() == contenu);
    for (quoi, fichier, place) in [
        ("tête du paquet", paquet(&essai), 0),
        ("milieu du paquet", paquet(&essai), taille / 4),
        ("index", premier("index"), 40),
        ("clé", premier("keys"), 100),
        ("config", essai.depot().join("config"), 20),
    ] {
        let sain = fs::read(&fichier).unwrap();
        let mut abime = sain.clone();
        abime[place] ^= 1;
        fs::write(&fichier, &abime).unwrap();
        match relire() {
            Err(CoffreError::Altere(_)) => {}
            autre => panic!("{quoi} : {:?}", autre.map(|o| o.len())),
        }
        fs::write(&fichier, &sain[..sain.len() / 8]).unwrap();
        assert!(relire().is_err(), "{quoi} coupé");
        fs::write(&fichier, &sain).unwrap();
    }
    // L'en-tête du paquet, à sa fin, ne sert qu'à refaire un index : nos
    // lectures restent justes, et restic voit la faute.
    let fichier = paquet(&essai);
    let mut abime = fs::read(&fichier).unwrap();
    let n = abime.len();
    abime[n - 30] ^= 1;
    fs::write(&fichier, &abime).unwrap();
    assert!(relire().unwrap() == contenu);
    assert!(!essai.restic(&["check", "--read-data"]).status.success());
}

#[test]
fn wrong_password_is_refused() {
    let essai = Essai::new();
    essai.creer();
    let e = Depot::ouvrir(essai.support(), "un autre").unwrap_err();
    assert!(matches!(e, CoffreError::MotDePasse), "{e}");
    let e = Depot::creer(essai.support(), "un autre").unwrap_err();
    assert!(matches!(e, CoffreError::DejaLa), "{e}");
    let vide = Essai::new();
    let e = vide.ouvrir().unwrap_err();
    assert!(matches!(e, CoffreError::Absent), "{e}");
}

#[test]
fn restic_respects_our_lock() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    assert!(essai.fichiers("locks").is_empty());
    depot.deposer(Sorte::Donnees, b"en cours").unwrap();
    assert_eq!(essai.fichiers("locks").len(), 1);
    // `check` demande le dépôt pour lui seul ; `unlock` n'ôte que les verrous
    // qu'il croit morts.
    essai.restic_ok(&["unlock"]);
    let refus = essai.restic(&["check"]);
    let message = String::from_utf8_lossy(&refus.stderr).into_owned();
    assert!(
        !refus.status.success() && message.contains("locked"),
        "{message}"
    );
    depot.cloturer().unwrap();
    assert!(essai.fichiers("locks").is_empty());
    essai.restic_ok(&["check"]);
    // Abandon sans clôture : le verrou part aussi.
    depot.deposer(Sorte::Donnees, b"abandon").unwrap();
    drop(depot);
    assert!(essai.fichiers("locks").is_empty());
}
