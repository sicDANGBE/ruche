//! `ruche test disque` : le disque rend-il bien ce qu'on lui confie ?
//!
//! Contrairement à `doctor`, écrit et relit pour de vrai.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustix::fs::{Advice, OFlags, fadvise};
use sha2::{Digest, Sha256};

use super::Theme::Disque;
use super::disque::{self, Noyau};
use super::machine::{Machine, Quoi};
use super::{Bilan, Constat, GUIDE, duree, nombre, taille};

/// Octets écrits puis relus.
const ESSAI: u64 = 64 << 20;
/// Place à laisser à Ruche.
const RESTE: u64 = 1 << 30;
/// Confirmations mesurées, et le temps qu'on leur laisse.
const CONFIRMATIONS: usize = 200;
const PATIENCE: Duration = Duration::from_secs(10);
/// Au-delà, une base de données le sent.
const LENT: Duration = Duration::from_millis(10);
/// Temps donné à la relecture des images.
const RELECTURE: Duration = Duration::from_secs(20);
/// Sans réponse du disque après ce délai, l'essai est abandonné.
const FIGE: Duration = Duration::from_secs(90);
const BLOC: usize = 1 << 20;
const SECTEUR: usize = 4096;
/// Au-delà, le disque est condamné : inutile de continuer à le fatiguer.
const TROP: usize = 1000;

/// Ce que l'écriture d'essai a montré.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ecriture {
    /// Position des blocs relus autrement qu'écrits.
    differents: Vec<u64>,
    /// Temps d'une confirmation, dépassé une fois sur cent.
    confirmation: Duration,
}

/// Contenu du bloc `n`, propre à ce passage : un vieux bloc ne passe pas pour
/// le nouveau.
fn motif(graine: u64, n: u64, bloc: &mut [u8]) {
    let mut h = blake3::Hasher::new();
    h.update(&graine.to_le_bytes());
    h.update(&n.to_le_bytes());
    h.finalize_xof().fill(bloc);
}

fn centile(mut mesures: Vec<Duration>) -> Duration {
    mesures.sort();
    let rang = (mesures.len() * 99).div_ceil(100).saturating_sub(1);
    mesures.get(rang).copied().unwrap_or_default()
}

/// Le noyau garde ce qu'il vient d'écrire : sans cela, la relecture ne
/// toucherait pas le disque.
fn oublier(f: &File) {
    let _ = fadvise(f, 0, None, Advice::DontNeed);
}

/// Écrit dans un fichier sans nom de `dossier` : interrompu, l'essai ne laisse
/// rien. `support` est le fichier qui sert de disque à Ruche, qui a son propre
/// cache.
fn ecrire(dossier: &Path, support: Option<&Path>, octets: u64) -> std::io::Result<Ecriture> {
    let nom = dossier.join(format!(".ruche-essai-{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&nom)?;
    std::fs::remove_file(&nom)?;
    let graine = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let graine = graine.as_nanos() as u64;
    let blocs = octets / BLOC as u64;
    let mut bloc = vec![0; BLOC];
    for n in 0..blocs {
        motif(graine, n, &mut bloc);
        f.write_all(&bloc)?;
    }
    f.sync_all()?;
    oublier(&f);
    if let Some(s) = support.and_then(|p| File::open(p).ok()) {
        oublier(&s);
    }
    f.seek(SeekFrom::Start(0))?;
    let mut lu = vec![0; BLOC];
    let mut differents = Vec::new();
    for n in 0..blocs {
        motif(graine, n, &mut bloc);
        f.read_exact(&mut lu)?;
        if lu != bloc {
            differents.push(n * BLOC as u64);
        }
    }
    let debut = Instant::now();
    let mut mesures = Vec::new();
    while mesures.len() < CONFIRMATIONS && debut.elapsed() < PATIENCE {
        let t = Instant::now();
        f.write_all_at(&bloc[..2 * SECTEUR], mesures.len() as u64 * 8192)?;
        f.sync_data()?;
        mesures.push(t.elapsed());
    }
    Ok(Ecriture {
        differents,
        confirmation: centile(mesures),
    })
}

/// Ce que la relecture des images a montré.
#[derive(Debug, Default)]
struct Images {
    /// Descriptions dont l'empreinte est juste.
    exactes: usize,
    /// Fichiers des couches relus.
    fichiers: usize,
    abimes: Vec<String>,
    /// Le temps a manqué.
    partiel: bool,
}

/// Compare chaque description d'image et chaque archive de couche à son nom, qui
/// est son empreinte, puis relit les fichiers des couches, dont l'empreinte n'est
/// pas gardée. Les archives ne prennent pas plus de la moitié du temps.
fn images(dir: &Path, temps: Duration) -> std::io::Result<Images> {
    let mut vu = Images::default();
    let debut = Instant::now();
    let fin = debut + temps;
    let mut tampon = vec![0; BLOC];
    let liste = |d: &Path| match std::fs::read_dir(d) {
        Ok(l) => l.collect::<Result<Vec<_>, _>>(),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e),
    };
    // Les plus petits d'abord : les descriptions passent toutes.
    let mut blobs = liste(&dir.join("blobs/sha256"))?;
    blobs.sort_by_key(|e| e.metadata().map_or(0, |m| m.len()));
    for e in blobs {
        let nom = e.file_name().to_string_lossy().into_owned();
        match empreinte(&e.path(), &mut tampon, debut + temps / 2) {
            Ok(None) => {
                vu.partiel = true;
                break;
            }
            Ok(Some(h)) if h == nom => vu.exactes += 1,
            // Effacée entre-temps par le nettoyage.
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => vu.abimes.push(e.path().display().to_string()),
        }
    }
    let mut dossiers = vec![dir.join("layers/sha256")];
    while let Some(d) = dossiers.pop() {
        for e in liste(&d)? {
            if Instant::now() > fin {
                vu.partiel = true;
                return Ok(vu);
            }
            let Ok(genre) = e.file_type() else { continue };
            if genre.is_dir() {
                dossiers.push(e.path());
            } else if genre.is_file() {
                match relire(&e.path(), &mut tampon) {
                    Ok(()) => vu.fichiers += 1,
                    Err(x) if x.kind() == ErrorKind::NotFound => {}
                    Err(_) => vu.abimes.push(e.path().display().to_string()),
                }
            }
        }
    }
    Ok(vu)
}

/// Empreinte d'un fichier, lu bloc par bloc : une archive pèse parfois des
/// gigaoctets. `None` si le temps manque.
fn empreinte(p: &Path, tampon: &mut [u8], fin: Instant) -> std::io::Result<Option<String>> {
    let mut f = File::open(p)?;
    oublier(&f);
    let mut h = Sha256::new();
    loop {
        if Instant::now() > fin {
            return Ok(None);
        }
        match f.read(tampon)? {
            0 => return Ok(Some(data_encoding::HEXLOWER.encode(&h.finalize()))),
            n => h.update(&tampon[..n]),
        }
    }
}

fn relire(p: &Path, tampon: &mut [u8]) -> std::io::Result<()> {
    let mut f = File::open(p)?;
    oublier(&f);
    while f.read(tampon)? > 0 {}
    Ok(())
}

/// Ce que la relecture complète a montré.
#[derive(Debug, Default, PartialEq, Eq)]
struct Complet {
    lus: u64,
    /// Positions illisibles, au secteur près.
    illisibles: Vec<u64>,
}

/// Lit `octets` octets par `lire(position, tampon)`. Autour d'une erreur, relit
/// secteur par secteur. Se repose la moitié du temps : les services passent
/// d'abord.
fn tout_relire(
    octets: u64,
    mut lire: impl FnMut(u64, &mut [u8]) -> std::io::Result<()>,
    mut avance: impl FnMut(u64),
) -> Complet {
    let mut tampon = vec![0; BLOC + SECTEUR];
    // Une lecture sans cache exige une adresse ronde.
    let debut = tampon.as_ptr().align_offset(SECTEUR);
    let tampon = &mut tampon[debut..debut + BLOC];
    let mut vu = Complet::default();
    while vu.lus < octets && vu.illisibles.len() < TROP {
        let n = (octets - vu.lus).min(BLOC as u64) as usize;
        let t = Instant::now();
        if lire(vu.lus, &mut tampon[..n]).is_err() {
            for i in (0..n).step_by(SECTEUR) {
                let ici = SECTEUR.min(n - i);
                if lire(vu.lus + i as u64, &mut tampon[..ici]).is_err() {
                    vu.illisibles.push(vu.lus + i as u64);
                }
            }
        }
        vu.lus += n as u64;
        avance(vu.lus);
        std::thread::sleep(t.elapsed().min(Duration::from_millis(200)));
    }
    vu
}

fn complet(source: &Path, montrer: bool) -> std::io::Result<Complet> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    // Sans cache, sinon c'est la mémoire qui répond. Refusé par tmpfs.
    let sans = (o.clone())
        .custom_flags(OFlags::DIRECT.bits() as i32)
        .open(source);
    let mut f = match sans {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::InvalidInput => o.open(source)?,
        Err(e) => return Err(e),
    };
    let octets = f.seek(SeekFrom::End(0))?;
    let debut = Instant::now();
    let mut dit = Instant::now();
    let vu = tout_relire(
        octets,
        |p, t| f.read_exact_at(t, p),
        |lus| {
            if montrer && dit.elapsed() > Duration::from_secs(1) {
                dit = Instant::now();
                let reste = debut.elapsed().as_secs_f64() * (octets as f64 / lus as f64 - 1.0);
                eprint!(
                    "\r\x1b[K  {} sur {}, encore {} (Ctrl-C pour arrêter)",
                    taille(lus),
                    taille(octets),
                    duree(reste as u64)
                );
            }
        },
    );
    if montrer {
        eprint!("\r\x1b[K");
    }
    Ok(vu)
}

/// Pourquoi ne pas lancer l'essai.
fn refus(b: &Bilan, libre: Option<u64>) -> Option<String> {
    const DANGER: [&str; 5] = ["R1601", "R1604", "R1606", "R1607", "R1614"];
    if let Some(c) = b.constats.iter().find(|c| DANGER.contains(&c.code)) {
        return Some(format!("{} ({})", c.titre, c.code));
    }
    match libre {
        None => Some("la place libre ne se lit pas".into()),
        Some(l) if l < RESTE + ESSAI => Some(format!(
            "il ne reste que {} à Ruche, et l'essai en veut {} de libres",
            taille(l),
            taille(RESTE + ESSAI)
        )),
        _ => None,
    }
}

fn dire_ecriture(r: std::io::Result<Ecriture>, b: &mut Bilan) {
    let e = match r {
        Ok(e) => e,
        Err(e) => {
            b.constats.push(
                Constat::new("R1623", Disque, "l'écriture d'essai a échoué")
                    .detail(e.to_string())
                    .remede("`sudo ruche doctor disque` cherche la cause"),
            );
            return;
        }
    };
    if e.differents.is_empty() {
        b.bien(
            Disque,
            format!("écrire et relire {} : identiques", taille(ESSAI)),
        );
    } else {
        b.constats.push(
            Constat::new("R1623", Disque, "le disque ne rend pas ce qu'on lui a confié")
                .detail(format!(
                    "{} sur {} relus autrement qu'écrits, sans qu'il signale d'erreur.",
                    nombre(e.differents.len(), "bloc", "blocs"),
                    ESSAI / BLOC as u64
                ))
                .remede("sauvegardez vos données ailleurs, sans effacer les sauvegardes plus anciennes")
                .remede(format!("testez la mémoire (memtest86+), puis changez le câble et le disque : {GUIDE}#disque-en-panne")),
        );
    }
    let ms = format!("{:.1} ms", e.confirmation.as_secs_f64() * 1000.0).replace('.', ",");
    if e.confirmation <= LENT {
        b.bien(Disque, format!("confirmer une écriture : {ms}"));
    } else {
        b.constats.push(
            Constat::new("W1623", Disque, format!("confirmer une écriture prend {ms}"))
                .detail("Une écriture sur cent est plus lente encore. Une base de données attend chaque confirmation : elle sera lente. Bon : moins de 10 ms.")
                .remede("refaites l'essai quand la machine est calme ; si rien ne change, mettez les bases sur un SSD interne"),
        );
    }
}

fn dire_images(r: std::io::Result<Images>, b: &mut Bilan) {
    match r {
        Err(e) => b.non_vu(Disque, format!("images : {e}")),
        Ok(i) if i.abimes.is_empty() => {
            let suite = if i.partiel {
                " (le temps a manqué pour le reste)"
            } else {
                ""
            };
            b.bien(
                Disque,
                format!(
                    "images : {}, {}{suite}",
                    nombre(i.exactes, "description exacte", "descriptions exactes"),
                    nombre(i.fichiers, "fichier relu", "fichiers relus")
                ),
            );
        }
        Ok(i) => {
            let mut c = Constat::new(
                "R1624",
                Disque,
                format!(
                    "{} dans les images",
                    nombre(i.abimes.len(), "fichier abîmé", "fichiers abîmés")
                ),
            );
            c.details = i.abimes.into_iter().take(5).collect();
            b.constats.push(
                c.remede("`sudo ruche doctor disque` cherche la cause")
                    .remede(format!("{GUIDE}#images-abîmées")),
            );
        }
    }
}

fn dire_audit(p: &Path, b: &mut Bilan) {
    // Ruche peut être en train d'y écrire : seul ce qui s'y trouve déjà compte.
    let vu = (0..3).find_map(|_| {
        let r = ruche_audit::verify(p, None);
        match &r {
            Err(ruche_audit::AuditError::Tampered { reason, .. })
                if *reason == "ligne inachevée" =>
            {
                std::thread::sleep(Duration::from_millis(50));
                None
            }
            _ => Some(r),
        }
    });
    match vu {
        Some(Ok(r)) => b.bien(
            Disque,
            format!(
                "journal d'audit : chaîne intacte, {}",
                nombre(r.entries as usize, "entrée", "entrées")
            ),
        ),
        Some(Err(ruche_audit::AuditError::Tampered { line, reason, .. })) => b.constats.push(
            Constat::new(
                "R1625",
                Disque,
                "le journal d'audit est abîmé, ou a été modifié",
            )
            .detail(format!("Ligne {line} : {reason}."))
            .remede("gardez-en une copie, puis comparez : `sudo ruche audit verify`"),
        ),
        Some(Err(e)) => b.non_vu(Disque, format!("journal d'audit : {e}")),
        None => b.non_vu(Disque, "journal d'audit : sa dernière ligne est inachevée"),
    }
}

/// Lance `f` à part : un disque figé ne retient pas la commande.
fn limite<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(FIGE).ok()
}

fn fige(b: &mut Bilan) {
    b.constats.push(
        Constat::new("R1607", Disque, "le disque de Ruche ne répond plus")
            .detail(format!(
                "Rien en {} pendant l'essai.",
                duree(FIGE.as_secs())
            ))
            .remede("redémarrez la machine ; si cela revient, remplacez le disque")
            .remede(format!("{GUIDE}#disque-en-panne")),
    );
}

/// Tout l'essai. `Err` : refusé, et pourquoi.
pub fn examiner(
    m: &Machine,
    data: &Path,
    tout: bool,
    quand_meme: bool,
    montrer: bool,
) -> Result<Bilan, String> {
    let mut avant = Bilan::default();
    disque::examiner(m, data, &Noyau::lire(m), &mut avant);
    let libre = m.sonder(Quoi::Dossier, data).ok();
    if libre.as_ref().is_some_and(|s| s.absent) {
        return Err(format!(
            "{} n'existe pas : Ruche n'est pas installé ici",
            data.display()
        ));
    }
    let libre = libre.map(|s| s.libre);
    if let Some(r) = refus(&avant, libre).filter(|_| !quand_meme) {
        return Err(r);
    }
    let support = disque::support(m, data);
    let fichier = support.clone().filter(|p| !p.starts_with("/dev"));
    let mut b = Bilan::default();
    let (d, f) = (data.to_path_buf(), fichier);
    match limite(move || ecrire(&d, f.as_deref(), ESSAI)) {
        Some(r) => dire_ecriture(r, &mut b),
        None => {
            fige(&mut b);
            return Ok(b);
        }
    }
    let d: PathBuf = data.join("images");
    match limite(move || images(&d, RELECTURE)) {
        Some(r) => dire_images(r, &mut b),
        None => {
            fige(&mut b);
            return Ok(b);
        }
    }
    dire_audit(&data.join("audit.log"), &mut b);
    match support.filter(|_| tout) {
        None if tout => b.non_vu(Disque, "relecture complète : disque introuvable"),
        None => {}
        Some(p) => match complet(&p, montrer) {
            Err(e) => b.non_vu(
                Disque,
                format!("relecture complète de {} : {e}", p.display()),
            ),
            Ok(c) if c.illisibles.is_empty() => {
                b.bien(
                    Disque,
                    format!("relecture complète : {} sans erreur", taille(c.lus)),
                );
            }
            Ok(c) => {
                let plus = if c.illisibles.len() >= TROP {
                    ", arrêté là"
                } else {
                    ""
                };
                b.constats.push(
                    Constat::new(
                        "R1601",
                        Disque,
                        format!("{} sur le disque de Ruche{plus}", nombre(c.illisibles.len(), "secteur illisible", "secteurs illisibles")),
                    )
                    .detail(format!("Dans {}, le premier à {}.", p.display(), taille(c.illisibles[0])))
                    .remede("arrêtez tout, services compris, données gardées : `sudo ruche uninstall`")
                    .remede(format!("copiez les données sur un autre disque avant tout essai : {GUIDE}#disque-en-panne")),
                );
            }
        },
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_comes_back_and_nothing_stays() {
        let d = tempfile::tempdir().unwrap();
        let e = ecrire(d.path(), None, 4 << 20).unwrap();
        assert!(e.differents.is_empty() && e.confirmation > Duration::ZERO);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        assert!(ecrire(&d.path().join("absent"), None, 1 << 20).is_err());
    }

    #[test]
    fn slow_one_in_a_hundred() {
        let ms = Duration::from_millis;
        let mut l = vec![ms(1); 198];
        l.extend([ms(38), ms(90)]);
        assert_eq!(centile(l), ms(1));
        assert_eq!(centile((1..=100).map(ms).collect()), ms(99));
        assert_eq!(centile(vec![]), Duration::ZERO);
        let mut b = Bilan::default();
        let e = |t, differents| {
            Ok(Ecriture {
                differents,
                confirmation: ms(t),
            })
        };
        dire_ecriture(e(10, vec![]), &mut b);
        assert!(b.constats.is_empty() && b.bien.len() == 2);
        dire_ecriture(e(38, vec![0]), &mut b);
        dire_ecriture(Err(std::io::Error::from_raw_os_error(28)), &mut b);
        let codes: Vec<_> = b.constats.iter().map(|c| c.code).collect();
        assert_eq!(codes, ["R1623", "W1623", "R1623"]);
    }

    #[test]
    fn a_changed_image_is_named() {
        let d = tempfile::tempdir().unwrap();
        let (blobs, couche) = (
            d.path().join("blobs/sha256"),
            d.path().join("layers/sha256/ab/bin"),
        );
        assert_eq!(
            images(d.path(), RELECTURE).unwrap().exactes,
            0,
            "aucune image"
        );
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(&couche).unwrap();
        std::fs::write(couche.join("sh"), "x").unwrap();
        // Un lien peut mener hors du magasin : il n'est pas suivi.
        std::os::unix::fs::symlink("/dev/zero", couche.join("lien")).unwrap();
        let nom = data_encoding::HEXLOWER.encode(&Sha256::digest(b"abc"));
        std::fs::write(blobs.join(&nom), "abc").unwrap();
        let i = images(d.path(), RELECTURE).unwrap();
        assert_eq!((i.exactes, i.fichiers, i.abimes.len()), (1, 1, 0));
        // Sans le temps de tout lire, rien n'est dit abîmé.
        let i = images(d.path(), Duration::ZERO).unwrap();
        assert!(i.partiel && i.exactes == 0 && i.abimes.is_empty(), "{i:?}");
        std::fs::write(blobs.join(&nom), "abd").unwrap();
        let i = images(d.path(), RELECTURE).unwrap();
        assert!(i.abimes[0].ends_with(&nom));
        let mut b = Bilan::default();
        dire_images(Ok(i), &mut b);
        assert_eq!(b.constats[0].code, "R1624");
    }

    /// Une copie peut durer pendant l'essai, ou vivre dans un dossier voisin.
    #[test]
    fn a_backup_repository_is_neither_read_nor_changed() {
        let d = tempfile::tempdir().unwrap();
        let depot = d.path().join("coffre/machine-1-1");
        std::fs::create_dir_all(depot.join("data")).unwrap();
        // Un nom d'empreinte que son contenu dément : lu, il serait dit abîmé.
        std::fs::write(depot.join("data").join("0".repeat(64)), "paquet").unwrap();
        std::fs::write(depot.join("config"), "c").unwrap();
        let vu = || {
            let l = |p: &Path| {
                let l = std::fs::read_dir(p).unwrap().map(|e| {
                    let e = e.unwrap();
                    (e.path(), e.metadata().unwrap().modified().unwrap())
                });
                let mut l: Vec<_> = l.collect();
                l.sort();
                l
            };
            (l(&depot), l(&depot.join("data")))
        };
        let avant = vu();
        assert!(
            ecrire(d.path(), None, BLOC as u64)
                .unwrap()
                .differents
                .is_empty()
        );
        let i = images(&d.path().join("images"), RELECTURE).unwrap();
        assert_eq!((i.exactes, i.fichiers, i.abimes.len()), (0, 0, 0));
        assert_eq!(vu(), avant);
    }

    #[test]
    fn every_unreadable_sector_is_found_and_the_rest_is_read() {
        let secteur = SECTEUR as u64;
        let morts = [3 * secteur, BLOC as u64 + 5 * secteur];
        let octets = 2 * BLOC as u64 + 700;
        let mut lus = 0;
        let vu = tout_relire(
            octets,
            |p, t| {
                let ici = p..p + t.len() as u64;
                match morts.iter().any(|m| ici.contains(m)) {
                    true => Err(std::io::Error::from_raw_os_error(5)),
                    false => Ok(()),
                }
            },
            |n| lus = n,
        );
        assert_eq!(
            (vu.illisibles, vu.lus, lus),
            (morts.to_vec(), octets, octets)
        );
        // Tout illisible : s'arrête vite.
        let non = |_, _: &mut [u8]| Err(std::io::Error::from_raw_os_error(5));
        let vu = tout_relire(1 << 40, non, |_| ());
        assert!(vu.lus < 8 << 20, "{}", vu.lus);
    }

    #[test]
    fn the_whole_file_is_read_whatever_its_size() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ruche.img");
        std::fs::write(&p, vec![7; BLOC + 512]).unwrap();
        let vu = complet(&p, false).unwrap();
        assert_eq!((vu.lus, vu.illisibles.len()), (BLOC as u64 + 512, 0));
    }

    #[test]
    fn a_dying_or_full_disk_is_left_alone() {
        let mut b = Bilan::default();
        assert_eq!(refus(&b, Some(2 * RESTE)), None);
        assert!(refus(&b, Some(RESTE)).unwrap().contains("Ruche"));
        assert!(refus(&b, None).is_some());
        // Un câble ou un quota n'empêche pas l'essai.
        b.constats.push(Constat::new("W1602", Disque, "câble"));
        assert_eq!(refus(&b, Some(2 * RESTE)), None);
        b.constats.push(Constat::new("R1601", Disque, "sdb"));
        assert!(refus(&b, Some(2 * RESTE)).unwrap().contains("R1601"));
    }

    #[test]
    fn audit_chain() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("audit.log");
        let mut b = Bilan::default();
        std::fs::write(&p, "n'importe quoi\n").unwrap();
        dire_audit(&p, &mut b);
        assert_eq!(b.constats[0].code, "R1625");
    }
}
