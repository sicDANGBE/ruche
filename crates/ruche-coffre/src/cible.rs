//! Écriture d'un volume restauré. Les noms et les attributs viennent d'un dépôt
//! qui a pu être fabriqué : chaque nom est contrôlé, et rien ne s'écrit à
//! travers un lien ni hors du dossier.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;

use data_encoding::BASE64;
use rustix::fs::{
    AtFlags, FileType, Gid, Mode, OFlags, ResolveFlags, Timespec, Timestamps, Uid, XattrFlags,
};
use rustix::io::Errno;

use crate::arbre::{Attribut, Genre, MAX_NOMBRE_ATTRIBUTS, Noeud, instant, mode_unix};
use crate::source::{DROITS, PERSONNE, PLAGE, attribut_utile, ouvrir, vers_la_plage};

/// Un passage de zéros de cette taille devient un trou dans le fichier.
const TROU: usize = 64 << 10;
static ZEROS: [u8; TROU] = [0; TROU];

const DEDANS: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

/// Vrai si ce nom désigne bien une entrée du dossier où il est écrit.
pub(crate) fn nom_permis(nom: &[u8]) -> bool {
    !matches!(nom, b"" | b"." | b"..") && !nom.iter().any(|o| matches!(o, b'/' | 0))
}

/// Crée un fichier, qui ne doit pas exister.
pub(crate) fn creer(dossier: impl AsFd, nom: &[u8]) -> io::Result<File> {
    let options =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let droits = Mode::RUSR | Mode::WUSR;
    Ok(rustix::fs::openat2(dossier, nom, options, droits, DEDANS)?.into())
}

/// Crée un dossier, ou prend celui qui est déjà là, et l'ouvre.
pub(crate) fn dossier(parent: impl AsFd, nom: &[u8]) -> io::Result<OwnedFd> {
    match rustix::fs::mkdirat(&parent, nom, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    ouvrir(parent, nom, Genre::Dossier).map_err(|e| match e {
        // Ce qui est là n'est pas un dossier.
        Errno::LOOP | Errno::NOTDIR => Errno::EXIST.into(),
        e => e.into(),
    })
}

/// Écrit `octets` à `place`, sans les longs passages de zéros.
pub(crate) fn poser(fichier: &File, place: u64, octets: &[u8]) -> io::Result<()> {
    // Début de ce qui reste à écrire.
    let (mut debut, mut ici) = (0, 0);
    let ecrire = |de: usize, a: usize| {
        if de == a {
            return Ok(());
        }
        fichier.write_all_at(&octets[de..a], place + de as u64)
    };
    while ici < octets.len() {
        let dans_le_bloc = ((place + ici as u64) % TROU as u64) as usize;
        let fin = (ici + TROU - dans_le_bloc).min(octets.len());
        if octets[ici..fin] == ZEROS[..fin - ici] {
            ecrire(debut, ici)?;
            debut = fin;
        }
        ici = fin;
    }
    ecrire(debut, ici)
}

/// Efface un nom que nous venons de créer.
pub(crate) fn effacer(dossier: impl AsFd, nom: &[u8]) {
    let _ = rustix::fs::unlinkat(dossier, nom, AtFlags::empty());
}

/// Donne un second nom à un fichier déjà rendu, à `source` sous `racine`.
pub(crate) fn relier(
    racine: impl AsFd,
    source: &[u8],
    dossier: impl AsFd,
    nom: &[u8],
) -> io::Result<()> {
    let coupure = source.iter().rposition(|o| *o == b'/');
    let (parent, dernier) = match coupure {
        Some(i) => (&source[..i], &source[i + 1..]),
        None => (&b"."[..], source),
    };
    let parent = ouvrir(racine, parent, Genre::Dossier)?;
    Ok(rustix::fs::linkat(
        parent,
        dernier,
        dossier,
        nom,
        AtFlags::empty(),
    )?)
}

/// Traduit les propriétaires du dépôt.
pub(crate) struct Plage<'a>(pub(crate) &'a dyn Fn(u32) -> u32);

impl Plage<'_> {
    /// Un identifiant hors de la plage n'est jamais traduit : ajouté à la base,
    /// il désignerait une autre instance.
    fn id(&self, id: u32) -> u32 {
        (self.0)(if id < PLAGE { id } else { PERSONNE })
    }

    fn proprietaires(&self, noeud: &Noeud) -> io::Result<(Option<Uid>, Option<Gid>)> {
        let (uid, gid) = (self.id(noeud.uid), self.id(noeud.gid));
        // Pour le noyau, ce nombre veut dire « ne rien changer ».
        if uid == u32::MAX || gid == u32::MAX {
            return Err(Errno::INVAL.into());
        }
        Ok((Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))))
    }

    /// Remet propriétaire, droits, attributs, puis dates. L'ordre compte :
    /// changer le propriétaire retire setuid et les capacités.
    ///
    /// Un attribut, un droit ou une date que le disque refuse ne fait pas
    /// perdre le fichier : ils sont rendus, en clair.
    pub(crate) fn finir(&self, fd: impl AsFd, noeud: &Noeud) -> io::Result<Option<String>> {
        let (uid, gid) = self.proprietaires(noeud)?;
        rustix::fs::fchown(&fd, uid, gid)?;
        let mut pertes = Vec::new();
        // Reçues du dossier où l'on restaure, elles ouvriraient le fichier à
        // d'autres que la copie.
        let listes = [DROITS[0], DROITS[1]].map(|nom| rustix::fs::fremovexattr(&fd, nom));
        if listes.into_iter().any(refusee) {
            pertes.push(LISTE_GARDEE.to_owned());
        }
        let voulus = mode_unix(noeud.mode);
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(voulus))?;
        let refuses = self.attributs(&fd, noeud);
        pertes.extend(droits_perdus(rustix::fs::fstat(&fd)?.st_mode, voulus));
        if refuses.total > 0 {
            pertes.push(refuses.dire());
        }
        if !dates(noeud).is_some_and(|d| rustix::fs::futimens(&fd, &d).is_ok()) {
            pertes.push(SANS_DATE.to_owned());
        }
        Ok(dire(&pertes))
    }

    /// Pose les attributs, et rend ceux qui n'ont pas pu l'être.
    fn attributs(&self, fd: impl AsFd, noeud: &Noeud) -> Refuses {
        let mut refuses = Refuses::default();
        for (i, attribut) in noeud.extended_attributes.iter().enumerate() {
            let nom = attribut.name.as_bytes();
            let pose = valeur(attribut)
                .filter(|_| i < MAX_NOMBRE_ATTRIBUTS)
                .map(|mut valeur| {
                    vers_la_plage(nom, &mut valeur, |id| self.id(id));
                    rustix::fs::fsetxattr(&fd, nom, &valeur, XattrFlags::empty())
                });
            if !matches!(pose, Some(Ok(()))) {
                refuses.ajouter(&attribut.name);
            }
        }
        refuses.trop = noeud.extended_attributes.len() > MAX_NOMBRE_ATTRIBUTS;
        refuses
    }

    /// Crée un lien symbolique, tel quel : il n'est jamais suivi.
    pub(crate) fn lien(
        &self,
        dossier: impl AsFd,
        nom: &[u8],
        noeud: &Noeud,
    ) -> io::Result<Option<String>> {
        let cible = vise(noeud).ok_or(Errno::INVAL)?;
        rustix::fs::symlinkat(cible, &dossier, nom)?;
        let donne = self.proprietaires(noeud).and_then(|(uid, gid)| {
            let ici = AtFlags::SYMLINK_NOFOLLOW;
            Ok(rustix::fs::chownat(&dossier, nom, uid, gid, ici)?)
        });
        if let Err(e) = donne {
            effacer(&dossier, nom);
            return Err(e);
        }
        Ok(dire(dater(dossier, nom, noeud).as_slice()))
    }

    /// Crée un périphérique.
    pub(crate) fn peripherique(
        &self,
        dossier: impl AsFd,
        nom: &[u8],
        noeud: &Noeud,
    ) -> io::Result<Option<String>> {
        let genre = match noeud.genre {
            Genre::Bloc => FileType::BlockDevice,
            _ => FileType::CharacterDevice,
        };
        rustix::fs::mknodat(&dossier, nom, genre, Mode::empty(), noeud.device)?;
        // `chmod` par son nom suivrait un lien mis à sa place.
        let options = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut pertes = Vec::new();
        let fait =
            rustix::fs::openat2(&dossier, nom, options, Mode::empty(), DEDANS).and_then(|fd| {
                let (uid, gid) = self.proprietaires(noeud).map_err(|_| Errno::INVAL)?;
                let ici = AtFlags::EMPTY_PATH;
                rustix::fs::chownat(&fd, "", uid, gid, ici)?;
                let chemin = format!("/proc/self/fd/{}", fd.as_raw_fd());
                if refusee(rustix::fs::removexattr(&chemin, DROITS[0])) {
                    pertes.push(LISTE_GARDEE.to_owned());
                }
                let voulus = mode_unix(noeud.mode);
                rustix::fs::chmod(&chemin, Mode::from_raw_mode(voulus))?;
                pertes.extend(droits_perdus(rustix::fs::fstat(&fd)?.st_mode, voulus));
                Ok(())
            });
        if let Err(e) = fait {
            effacer(&dossier, nom);
            return Err(e.into());
        }
        pertes.extend(dater(&dossier, nom, noeud));
        Ok(dire(&pertes))
    }
}

/// Ce que `rendre` refuserait dans cette entrée, ou ne rendrait pas entier.
/// Ni son nom ni son contenu : l'appelant s'en charge.
pub(crate) fn defaut(noeud: &Noeud) -> Option<&'static str> {
    let attributs = &noeud.extended_attributes;
    if noeud.genre == Genre::Autre {
        Some(AUTRE)
    } else if noeud.genre == Genre::Lien && vise(noeud).is_none() {
        Some("lien dont la cible est illisible")
    } else if attributs.len() > MAX_NOMBRE_ATTRIBUTS {
        Some("plus de 10000 attributs")
    } else if attributs.iter().any(|a| valeur(a).is_none()) {
        Some("attribut illisible ou interdit")
    } else if dates(noeud).is_none() {
        Some("date illisible")
    } else {
        None
    }
}

pub(crate) const AUTRE: &str = "ni fichier, ni dossier, ni lien : laissé de côté";
const SANS_DATE: &str = "sans sa date";
const LISTE_GARDEE: &str = "avec une liste d'accès du dossier où il est rendu";

/// Attributs refusés : leur nombre, et le nom des premiers.
#[derive(Default)]
struct Refuses {
    total: usize,
    noms: Vec<String>,
    trop: bool,
}

impl Refuses {
    fn ajouter(&mut self, nom: &str) {
        self.total += 1;
        if self.noms.len() < 10 {
            self.noms.push(nom.chars().take(255).collect());
        }
    }

    fn dire(&self) -> String {
        let mut dit = format!("sans ces attributs : {}", self.noms.join(", "));
        if self.trop {
            dit += ", et tous ceux après les 10000 attributs permis";
        } else if self.total > self.noms.len() {
            dit += &format!(", et {} autres", self.total - self.noms.len());
        }
        dit
    }
}

fn dire(pertes: &[String]) -> Option<String> {
    (!pertes.is_empty()).then(|| format!("rendu, mais {}", pertes.join(" ; ")))
}

/// Vrai si retirer un attribut a échoué, et non s'il n'y était pas.
fn refusee(retrait: rustix::io::Result<()>) -> bool {
    !matches!(retrait, Ok(()) | Err(Errno::NODATA | Errno::NOTSUP))
}

/// Sans `CAP_FSETID`, le noyau retire setgid sans le dire.
fn droits_perdus(lus: u32, voulus: u32) -> Option<String> {
    let lus = lus & 0o7777;
    (lus != voulus).then(|| format!("sans ses droits {voulus:o} : il a {lus:o}"))
}

/// Valeur d'un attribut qu'on peut poser.
fn valeur(attribut: &Attribut) -> Option<Vec<u8>> {
    let permis = attribut_utile(attribut.name.as_bytes()) && !attribut.name.contains('\0');
    let lue = permis.then(|| BASE64.decode(attribut.value.as_bytes()));
    lue?.ok()
}

/// Cible d'un lien. Rien si le noyau la refuserait.
pub(crate) fn vise(noeud: &Noeud) -> Option<Vec<u8>> {
    let cible = match &noeud.linktarget_raw {
        None => noeud.linktarget.clone().into_bytes(),
        Some(brute) => BASE64.decode(brute.as_bytes()).ok()?,
    };
    // `PATH_MAX`, avec le zéro de la fin.
    ((1..4096).contains(&cible.len()) && !cible.contains(&0)).then_some(cible)
}

fn dater(dossier: impl AsFd, nom: &[u8], noeud: &Noeud) -> Option<String> {
    let ici = AtFlags::SYMLINK_NOFOLLOW;
    let date = dates(noeud).is_some_and(|d| rustix::fs::utimensat(dossier, nom, &d, ici).is_ok());
    (!date).then(|| SANS_DATE.to_owned())
}

fn dates(noeud: &Noeud) -> Option<Timestamps> {
    let lue = |texte: &str| {
        let (tv_sec, tv_nsec) = instant(texte)?;
        Some(Timespec { tv_sec, tv_nsec })
    };
    Some(Timestamps {
        last_access: lue(&noeud.atime)?,
        last_modification: lue(&noeud.mtime)?,
    })
}
