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

use crate::arbre::{Genre, Noeud, instant, mode_unix};
use crate::source::{PERSONNE, PLAGE, attribut_utile, ouvrir, vers_la_plage};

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
    /// Un attribut ou une date que le disque refuse ne fait pas perdre le
    /// fichier : ils sont rendus, en clair.
    pub(crate) fn finir(&self, fd: impl AsFd, noeud: &Noeud) -> io::Result<Option<String>> {
        let (uid, gid) = self.proprietaires(noeud)?;
        rustix::fs::fchown(&fd, uid, gid)?;
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(mode_unix(noeud.mode)))?;
        let mut refuses = Vec::new();
        for attribut in &noeud.extended_attributes {
            let nom = attribut.name.as_bytes();
            let pose = attribut_utile(nom)
                .then(|| BASE64.decode(attribut.value.as_bytes()).ok())
                .flatten()
                .map(|mut valeur| {
                    vers_la_plage(nom, &mut valeur, |id| self.id(id));
                    rustix::fs::fsetxattr(&fd, nom, &valeur, XattrFlags::empty())
                });
            if !matches!(pose, Some(Ok(()))) {
                refuses.push(attribut.name.as_str());
            }
        }
        let date = dates(noeud).is_some_and(|d| rustix::fs::futimens(&fd, &d).is_ok());
        Ok(match (refuses.is_empty(), date) {
            (true, true) => None,
            (true, false) => Some(SANS_DATE.to_owned()),
            (false, _) => Some(format!(
                "rendu, mais sans ces attributs : {}",
                refuses.join(", ")
            )),
        })
    }

    /// Crée un lien symbolique, tel quel : il n'est jamais suivi.
    pub(crate) fn lien(
        &self,
        dossier: impl AsFd,
        nom: &[u8],
        noeud: &Noeud,
    ) -> io::Result<Option<String>> {
        let brute = noeud.linktarget_raw.as_ref();
        let cible = match brute.map(|b| BASE64.decode(b.as_bytes())) {
            None => noeud.linktarget.clone().into_bytes(),
            Some(lue) => lue.map_err(|_| Errno::INVAL)?,
        };
        rustix::fs::symlinkat(cible, &dossier, nom)?;
        self.nommer(&dossier, nom, noeud)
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
        let droits =
            rustix::fs::openat2(&dossier, nom, options, Mode::empty(), DEDANS).and_then(|fd| {
                let (uid, gid) = self.proprietaires(noeud).map_err(|_| Errno::INVAL)?;
                let ici = AtFlags::EMPTY_PATH;
                rustix::fs::chownat(&fd, "", uid, gid, ici)?;
                let chemin = format!("/proc/self/fd/{}", fd.as_raw_fd());
                rustix::fs::chmod(chemin, Mode::from_raw_mode(mode_unix(noeud.mode)))
            });
        if let Err(e) = droits {
            effacer(&dossier, nom);
            return Err(e.into());
        }
        Ok(self.dater(&dossier, nom, noeud))
    }

    /// Propriétaire et date d'un lien, sans le suivre.
    fn nommer(&self, dossier: impl AsFd, nom: &[u8], noeud: &Noeud) -> io::Result<Option<String>> {
        let donne = self.proprietaires(noeud).and_then(|(uid, gid)| {
            let ici = AtFlags::SYMLINK_NOFOLLOW;
            Ok(rustix::fs::chownat(&dossier, nom, uid, gid, ici)?)
        });
        if let Err(e) = donne {
            effacer(&dossier, nom);
            return Err(e);
        }
        Ok(self.dater(dossier, nom, noeud))
    }

    fn dater(&self, dossier: impl AsFd, nom: &[u8], noeud: &Noeud) -> Option<String> {
        let ici = AtFlags::SYMLINK_NOFOLLOW;
        let date =
            dates(noeud).is_some_and(|d| rustix::fs::utimensat(dossier, nom, &d, ici).is_ok());
        (!date).then(|| SANS_DATE.to_owned())
    }
}

const SANS_DATE: &str = "rendu, mais pas sa date";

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
