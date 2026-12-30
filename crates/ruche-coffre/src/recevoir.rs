//! Tenir le dépôt d'une autre machine, sans la croire.
//!
//! Elle a peut-être été piratée. Elle ne peut donc rien perdre de ce qu'elle a déjà
//! déposé, ni gêner celui qui restaurera :
//!
//! - un fichier n'est visible qu'une fois son contenu comparé à son nom ;
//! - rien ne se remplace. Nos deux petits fichiers changent, mais l'ancienne version va
//!   à la corbeille ;
//! - effacer, c'est mettre à la corbeille. Elle se vide après 30 jours comptés ici, avec
//!   la prudence de [`Calendrier`] ;
//! - un verrou s'efface pour de bon : il ne garde rien. Il y en a peu, et ils tombent au
//!   bout d'un jour ;
//! - tout ce qui arrive compte dans sa part du disque, notes et verrous compris ;
//! - [`Vue`] rend le dépôt tel qu'il était à une date, corbeille comprise.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::digest::{Context, SHA256};
use rustix::fs::{FlockOperation, RenameFlags, flock, renameat_with};
use serde::{Deserialize, Serialize};

use crate::corbeille::{ABIMES, CORBEILLE, Calendrier, jour};
use crate::depot::{CLES, CONFIG, INSTANTANES};
use crate::distant::{MAX_FICHIER, MORCEAU, Reponse, Requete, entete, faux, lire_entete};
use crate::fichier::MAX_PETIT;
use crate::support::{ATTENTE, Avance, Dossier};
use crate::{Empreinte, Support, index, relecture, verrou};

/// Ce qui s'écrit entre deux passages au disque.
const TRANCHE: usize = 4 << 20;
/// Un petit fichier occupe plus que sa taille, et un numéro sur le disque. Compté ainsi,
/// une part du disque est aussi une part de ces numéros.
const AU_MOINS: u64 = 16 << 10;
/// Part du disque toujours laissée libre, en centièmes.
const LIBRE: u64 = 5;
/// Verrous, et autres petites notes, gardés par dossier.
const NOTES: usize = 64;
/// Ce que des verrous peuvent prendre au-delà de la part et de la place libre, tous dépôts
/// de la machine ensemble : sans verrou, son ménage ne pourrait plus rien jeter.
const RESERVE: u64 = 1 << 20;
/// Âge auquel ils ne servent plus à personne.
const VIEUX: Duration = Duration::from_secs(24 * 3600);
/// Clés d'un dépôt. Il n'en faut qu'une ; chacune coûte cher à essayer.
const CLES_MAX: usize = 4;
/// Morceaux abîmés notés par le ménage.
const MAX_ABIMES: u64 = 8 << 20;

/// Ce que la source a le droit de faire cette fois.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Droit {
    /// Déposer, lire et jeter.
    Copier,
    /// Lire, et poser un verrou.
    Lire,
    /// Lire le dépôt tel qu'il était à cette date, et rien d'autre.
    Avant(SystemTime),
}

/// Heure de celui qui reçoit.
pub type Horloge = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Règles de celui qui reçoit. Rien n'en vient de la source.
pub struct Regles {
    /// Ce qu'elle a le droit de faire.
    pub droit: Droit,
    /// Fichiers de la racine qui peuvent changer.
    pub remplacables: &'static [&'static str],
    /// Part du disque qu'elle peut occuper, en centièmes.
    pub part: u64,
    /// Ce que ses autres dépôts occupent déjà ici, selon [`occupe`].
    pub autres: u64,
    /// Jours comptés jusqu'ici, et où les garder.
    pub jours: Calendrier,
    /// Reçoit les jours comptés.
    pub garder: Box<dyn FnMut(&Calendrier) + Send>,
    /// Vider la corbeille passée d'âge, à la fin. Faux pendant qu'on lit ce dépôt
    /// ailleurs.
    pub vider: bool,
    /// L'heure d'ici.
    pub horloge: Horloge,
    /// Entre deux signes que le disque avance, pendant ce qui est long.
    pub signe: Duration,
}

impl fmt::Debug for Regles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Regles")
            .field("droit", &self.droit)
            .field("part", &self.part)
            .finish_non_exhaustive()
    }
}

/// Ce qui s'est passé pendant une visite de la source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recu {
    /// Fichiers arrivés, et leur taille.
    pub fichiers: u64,
    /// Octets arrivés.
    pub octets: u64,
    /// Fichiers mis à la corbeille.
    pub jetes: u64,
    /// Octets rendus au disque.
    pub rendus: u64,
}

/// Ce qu'un nom désigne. Tout autre nom est refusé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nom {
    /// `config` : écrit une fois.
    Config,
    /// Une clé : écrite une fois.
    Cle(Empreinte),
    /// Paquet, index ou instantané : porte l'empreinte de son contenu.
    Contenu(Empreinte),
    /// Un de nos fichiers, qui peut changer.
    Version,
    /// Verrou.
    Verrou(Empreinte),
    /// Verrou du futur, vu pour la première fois : un fichier vide.
    Vu,
    /// Liste de morceaux abîmés.
    Abimes(Empreinte),
}

impl Nom {
    fn lire(nom: &str, remplacables: &[&str]) -> Option<Nom> {
        if remplacables.contains(&nom) {
            return Some(Nom::Version);
        }
        let parties: Vec<&str> = nom.split('/').collect();
        let (id, dossier) = parties.split_last()?;
        if dossier.is_empty() {
            return (*id == CONFIG).then_some(Nom::Config);
        }
        let e = Empreinte::lire(id)?;
        match dossier {
            [CLES] => Some(Nom::Cle(e)),
            [index::DOSSIER | INSTANTANES] => Some(Nom::Contenu(e)),
            ["data", d] if id.get(..2) == Some(d) => Some(Nom::Contenu(e)),
            [verrou::DOSSIER] => Some(Nom::Verrou(e)),
            [CORBEILLE, ".verrous"] => Some(Nom::Vu),
            [CORBEILLE, ".abimes"] => Some(Nom::Abimes(e)),
            _ => None,
        }
    }

    /// Ne garde rien qui doive durer.
    fn passager(self) -> bool {
        matches!(self, Nom::Verrou(_) | Nom::Vu | Nom::Abimes(_))
    }

    /// Empreinte que doit avoir le contenu.
    fn empreinte(self) -> Option<Empreinte> {
        match self {
            Nom::Cle(e) | Nom::Contenu(e) | Nom::Verrou(e) | Nom::Abimes(e) => Some(e),
            Nom::Config | Nom::Version | Nom::Vu => None,
        }
    }

    fn max(self) -> u64 {
        match self {
            Nom::Contenu(_) => MAX_FICHIER,
            Nom::Abimes(_) => MAX_ABIMES,
            Nom::Vu => 0,
            _ => MAX_PETIT as u64,
        }
    }
}

/// Dossiers que la source peut lister.
const LISTES: [&str; 8] = [
    CLES,
    "data",
    index::DOSSIER,
    INSTANTANES,
    verrou::DOSSIER,
    "corbeille/.verrous",
    ABIMES,
    relecture::NOTES,
];

fn non(quoi: &str) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, quoi.to_owned())
}

fn cout(taille: u64) -> u64 {
    taille.max(AU_MOINS)
}

/// Appelé à chaque fichier vu. Son erreur arrête tout.
pub type Pas<'a> = dyn FnMut() -> io::Result<()> + 'a;

/// Place que prend un dépôt, corbeille comprise, comme la compte [`Regles::part`]. `pas`
/// est appelé à chaque fichier.
pub fn occupe(dossier: &Dossier, pas: &mut Pas<'_>) -> io::Result<u64> {
    let mut total = 0;
    dossier.parcourir("", &mut |_, m| {
        pas()?;
        total += m.map_or(0, |m| cout(m.len()));
        Ok(())
    })?;
    Ok(total)
}

/// Suit le nom d'un dépôt mis de côté. Une date vient après.
pub const DE_COTE: &str = ".de-cote-";

/// Empêche [`mettre_de_cote`] tant qu'on garde le résultat. [`ErrorKind::WouldBlock`] : il
/// change de nom en ce moment ; [`ErrorKind::NotFound`] : c'est fait.
pub fn retenir(depot: &Path) -> io::Result<File> {
    let tenu = File::open(depot)?;
    flock(&tenu, FlockOperation::NonBlockingLockShared)?;
    // Renommé entre les deux, c'est l'ancien qui serait tenu.
    let (ici, la) = (tenu.metadata()?, fs::metadata(depot)?);
    match (ici.dev(), ici.ino()) == (la.dev(), la.ino()) {
        true => Ok(tenu),
        false => Err(ErrorKind::NotFound.into()),
    }
}

/// Change le nom de ce dépôt, sans rien effacer, pour que sa source reparte dans un neuf.
/// Rend le nouveau. [`ErrorKind::WouldBlock`] : une visite est en cours.
pub fn mettre_de_cote(depot: &Path) -> io::Result<PathBuf> {
    let tenu = File::open(depot)?;
    flock(&tenu, FlockOperation::NonBlockingLockExclusive)?;
    let nom = depot.file_name().ok_or(ErrorKind::InvalidInput)?;
    let nom = nom.to_str().ok_or(ErrorKind::InvalidInput)?;
    let jour = jour(SystemTime::now()).map_err(io::Error::other)?;
    let mut la = depot.with_file_name(format!("{nom}{DE_COTE}{jour}"));
    let mut n = 1;
    while la.symlink_metadata().is_ok() {
        n += 1;
        la.set_file_name(format!("{nom}{DE_COTE}{jour}-{n}"));
    }
    // Un dossier plein ne se fait jamais remplacer par un autre.
    fs::rename(depot, &la)?;
    File::open(la.parent().ok_or(ErrorKind::InvalidInput)?)?.sync_all()?;
    Ok(la)
}

/// Le dépôt tel qu'il était à une date : ce qui était arrivé, même jeté depuis, et rien
/// de ce qui est arrivé après.
#[derive(Debug)]
pub struct Vue {
    /// Nom dans le dépôt ; date de son dossier de corbeille s'il y est ; taille ; arrivée.
    fichiers: BTreeMap<String, Fiche>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fiche {
    /// Où il est vraiment, si ce n'est pas à sa place.
    ou: Option<String>,
    taille: u64,
    arrive: SystemTime,
}

impl Vue {
    /// `date` : `None` pour le dépôt d'aujourd'hui, sans sa corbeille. `pas` : appelé à
    /// chaque fichier vu.
    pub fn new(
        dossier: &Dossier,
        date: Option<SystemTime>,
        remplacables: &[&str],
        pas: &mut Pas<'_>,
    ) -> io::Result<Vue> {
        let mut fichiers: BTreeMap<String, Fiche> = BTreeMap::new();
        dossier.parcourir("", &mut |chemin, m| {
            pas()?;
            let jete = jete(chemin);
            let nom = jete.unwrap_or(chemin);
            let nom = version(nom, remplacables)
                .filter(|_| jete.is_some())
                .unwrap_or(nom);
            let genre = Nom::lire(nom, remplacables).filter(|g| !g.passager());
            let (Some(genre), Some(m)) = (genre, m) else {
                return Ok(());
            };
            let Ok(arrive) = m.modified() else {
                return Ok(());
            };
            let garde = match date {
                Some(d) => arrive < d,
                None => jete.is_none(),
            };
            if !garde {
                return Ok(());
            }
            let f = Fiche {
                ou: jete.map(|_| chemin.to_owned()),
                taille: m.len(),
                arrive,
            };
            match fichiers.get_mut(nom) {
                // Même nom, même contenu, sauf pour nos fichiers : le dernier arrivé alors.
                Some(la) if genre == Nom::Version && la.arrive < f.arrive => *la = f,
                Some(_) => {}
                None => {
                    fichiers.insert(nom.to_owned(), f);
                }
            }
            Ok(())
        })?;
        Ok(Vue { fichiers })
    }

    /// Vrai s'il n'y a pas de dépôt à cette date.
    pub fn vide(&self) -> bool {
        !self.fichiers.contains_key(CONFIG)
    }

    /// Nombre de fichiers, et leur taille.
    pub fn taille(&self) -> (u64, u64) {
        let octets = self.fichiers.values().map(|f| f.taille).sum();
        (self.fichiers.len() as u64, octets)
    }

    /// Recopie ce dépôt dans `vers`, un dossier vide : restic le lit tel quel. `suivi`
    /// reçoit les octets copiés.
    pub fn rendre(
        &self,
        dossier: &Dossier,
        vers: &Path,
        suivi: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        if fs::read_dir(vers)?.next().is_some() {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        let vers = Dossier::ouvrir(vers)?;
        let mut faits = 0;
        // `config` en dernier : une copie coupée ne passe pas pour un dépôt.
        let (config, reste): (Vec<_>, Vec<_>) =
            self.fichiers.iter().partition(|(n, _)| *n == CONFIG);
        for (nom, f) in reste.into_iter().chain(config) {
            let ou = f.ou.as_deref().unwrap_or(nom);
            let (mut source, _) = dossier.ouvrir_fichier(ou)?;
            let cible = vers.chemin(nom)?;
            vers.creer_dossier(cible.parent().ok_or(ErrorKind::InvalidInput)?)?;
            let mut neuf = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&cible)?;
            faits += io::copy(&mut source, &mut neuf)?;
            neuf.set_modified(f.arrive)?;
            neuf.sync_all()?;
            suivi(faits);
        }
        vers.synchroniser(&vers.racine)
    }
}

/// Nom d'origine d'un fichier de la corbeille : ce qui suit la date.
fn jete(chemin: &str) -> Option<&str> {
    let (date, nom) = chemin
        .strip_prefix(CORBEILLE)?
        .strip_prefix('/')?
        .split_once('/')?;
    (!date.starts_with('.')).then_some(nom)
}

/// Fichier dont `nom` est une ancienne version : `ruche.cle@<arrivée>`.
fn version<'a>(nom: &'a str, remplacables: &[&str]) -> Option<&'a str> {
    let (nom, _) = nom.split_once('@')?;
    remplacables.contains(&nom).then_some(nom)
}

/// Un dépôt reçu, ouvert pour une visite de la source.
pub struct Depositaire {
    dossier: Dossier,
    regles: Regles,
    /// Avec [`Droit::Avant`], faite avant la première réponse.
    vue: Option<Vue>,
    /// Personne ne met ce dépôt de côté tant que nous l'avons.
    _tenu: File,
    /// Ce que ce dépôt occupe ; compté avant la première écriture.
    occupe: Option<u64>,
    /// Jour, et dossier de la corbeille qui sert ce jour-là.
    corbeille: Option<(jiff::civil::Date, String)>,
    /// Dossiers de la corbeille.
    dates: BTreeSet<String>,
    recu: Recu,
}

impl fmt::Debug for Depositaire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Depositaire")
            .field("regles", &self.regles)
            .finish_non_exhaustive()
    }
}

impl Depositaire {
    /// `racine` : le dossier de ce dépôt, qui existe déjà.
    pub fn ouvrir(racine: &Path, avance: Avance, regles: Regles) -> io::Result<Self> {
        let dossier = Dossier::suivi(racine, avance)?;
        let tenu = File::open(&dossier.racine)?;
        flock(&tenu, FlockOperation::NonBlockingLockShared)?;
        let mut d = Depositaire {
            dates: BTreeSet::new(),
            dossier,
            regles,
            vue: None,
            _tenu: tenu,
            occupe: None,
            corbeille: None,
            recu: Recu::default(),
        };
        d.dates = d.lire_dates()?;
        if d.regles.droit == Droit::Copier {
            d.balayer()?;
        }
        Ok(d)
    }

    /// Répond à la source jusqu'à ce qu'elle s'en aille, puis vide ce qui a fait son
    /// temps. Une erreur : elle ne parle plus notre langue, ou elle est partie au milieu
    /// d'un envoi ; rien de ce qui est arrivé entier n'est perdu.
    pub fn servir(&mut self, canal: &mut (impl Read + Write)) -> io::Result<Recu> {
        if let Droit::Avant(date) = self.regles.droit {
            let (dossier, noms) = (&self.dossier, self.regles.remplacables);
            let signe = &mut signes(canal, self.regles.signe);
            self.vue = Some(Vue::new(dossier, Some(date), noms, signe)?);
        }
        while let Some(q) = lire_entete::<Requete>(canal)? {
            let ecrit = matches!(q, Requete::Deposer { .. } | Requete::Place);
            if ecrit && self.occupe.is_none() && self.regles.droit == Droit::Copier {
                let signe = &mut signes(canal, self.regles.signe);
                self.occupe = Some(occupe(&self.dossier, signe)?);
            }
            let mut suite = canal.take(q.suite());
            let fait = self.repondre(&q, &mut suite);
            // Refusé, son contenu arrive quand même : le passer.
            let reste = suite.limit();
            if io::copy(&mut suite, &mut io::sink())? != reste {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            let (r, contenu) = fait.unwrap_or_else(|e| (Reponse::refus(&e), vec![]));
            canal.write_all(&entete(&r)?)?;
            for m in contenu.chunks(MORCEAU) {
                canal.write_all(&(m.len() as u32).to_be_bytes())?;
                canal.write_all(m)?;
            }
            canal.flush()?;
        }
        if self.regles.droit == Droit::Copier && self.regles.vider {
            self.vider()?;
        }
        Ok(self.recu)
    }

    fn repondre(&mut self, q: &Requete, suite: &mut impl Read) -> io::Result<(Reponse, Vec<u8>)> {
        let fait = |()| (Reponse::Fait, vec![]);
        match q {
            Requete::Deposer { nom, octets } => self.deposer(nom, *octets, suite).map(fait),
            Requete::Lire { nom, debut, octets } => {
                let taille = usize::try_from(*octets).ok();
                let taille = taille.filter(|_| *octets <= MAX_FICHIER);
                let taille = taille.ok_or(ErrorKind::FileTooLarge)?;
                contenu(self.dossier.lire(&self.ou(nom)?, *debut, taille)?)
            }
            Requete::LireTout { nom, max } => {
                let max = (*max).min(MAX_FICHIER) as usize;
                contenu(self.dossier.lire_tout(&self.ou(nom)?, max)?)
            }
            Requete::Lister(dossier) => contenu(serde_json::to_vec(&self.lister(dossier)?)?),
            Requete::Date(nom) => {
                let date = self.dossier.date(&self.ou(nom)?)?;
                let date = date.duration_since(UNIX_EPOCH).unwrap_or_default();
                Ok((Reponse::Date(date), vec![]))
            }
            Requete::Jeter(nom) => self.jeter(nom).map(fait),
            Requete::Reprendre(nom) => match self.permis(nom, false)? {
                Nom::Contenu(_) if self.la(nom)? => Ok(fait(())),
                Nom::Contenu(_) => match self.reprendre(nom)? {
                    true => Ok(fait(())),
                    false => Err(ErrorKind::NotFound.into()),
                },
                _ => Err(non("ce fichier ne se reprend pas")),
            },
            Requete::Place => {
                let (libre, total) = self.place(0)?;
                Ok((Reponse::Place { libre, total }, vec![]))
            }
        }
    }

    /// Où se lit ce fichier.
    fn ou(&self, nom: &str) -> io::Result<String> {
        let genre = Nom::lire(nom, self.regles.remplacables);
        genre.ok_or_else(|| non("nom inconnu dans un dépôt"))?;
        let Some(vue) = &self.vue else {
            return Ok(nom.to_owned());
        };
        let f = vue.fichiers.get(nom).ok_or(ErrorKind::NotFound)?;
        Ok(f.ou.clone().unwrap_or_else(|| nom.to_owned()))
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        if !LISTES.contains(&dossier) {
            return Err(non("dossier inconnu dans un dépôt"));
        }
        let Some(vue) = &self.vue else {
            return self.dossier.lister(dossier);
        };
        let court = |n: &str| Some(n.strip_prefix(dossier)?.strip_prefix('/')?.to_owned());
        let siens = vue.fichiers.iter();
        Ok(siens
            .filter_map(|(n, f)| Some((court(n)?, f.taille)))
            .collect())
    }

    fn la(&self, nom: &str) -> io::Result<bool> {
        match self.dossier.date(nom) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Ce que désigne ce nom, si la source a le droit d'y toucher.
    fn permis(&self, nom: &str, deposer: bool) -> io::Result<Nom> {
        let genre = Nom::lire(nom, self.regles.remplacables);
        let genre = genre.ok_or_else(|| non("nom inconnu dans un dépôt"))?;
        match (self.regles.droit, genre) {
            (Droit::Copier, Nom::Config | Nom::Cle(_) | Nom::Version) if !deposer => {
                Err(non("ce fichier ne s'efface pas"))
            }
            (Droit::Copier, _) | (Droit::Lire, Nom::Verrou(_) | Nom::Vu) => Ok(genre),
            _ => Err(non("ce dépôt est ouvert en lecture seule")),
        }
    }

    fn deposer(&mut self, nom: &str, octets: u64, suite: &mut impl Read) -> io::Result<()> {
        let genre = self.permis(nom, true)?;
        if octets > genre.max() {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let deja = self.la(nom)?;
        match genre {
            // Le même contenu : il a été comparé à ce nom en arrivant.
            Nom::Contenu(_) | Nom::Cle(_) | Nom::Verrou(_) | Nom::Abimes(_) if deja => {
                return Ok(());
            }
            Nom::Config if deja => {
                let petit = lire_petit(suite, octets)?;
                return match self.dossier.lire_tout(nom, MAX_PETIT)? == petit {
                    true => Ok(()),
                    false => Err(ErrorKind::AlreadyExists.into()),
                };
            }
            Nom::Version => return self.changer(nom, &lire_petit(suite, octets)?),
            Nom::Cle(_) if self.dossier.lister(CLES)?.len() >= CLES_MAX => {
                return Err(non("trop de clés dans ce dépôt"));
            }
            _ => {}
        }
        if genre.passager() {
            let dossier = nom.rsplit_once('/').map_or("", |(d, _)| d);
            if !deja && self.dossier.lister(dossier)?.len() >= NOTES {
                return Err(non("trop de verrous dans ce dépôt"));
            }
            let verrou = matches!(genre, Nom::Verrou(_) | Nom::Vu);
            self.compter(octets, if verrou { RESERVE } else { 0 })?;
        } else {
            // Jeté puis renvoyé : il garde sa date d'arrivée, sans quoi il manquerait à la
            // vue d'avant.
            if matches!(genre, Nom::Contenu(_)) && self.reprendre(nom)? {
                return Ok(());
            }
            self.compter(octets, 0)?;
        }
        if let Err(e) = self.ranger(nom, genre.empreinte(), octets, suite) {
            self.decompter(octets);
            return Err(e);
        }
        self.recu.fichiers += 1;
        self.recu.octets += octets;
        Ok(())
    }

    /// Écrit à l'écart en comparant, puis donne son nom, sans jamais remplacer.
    fn ranger(
        &self,
        nom: &str,
        voulue: Option<Empreinte>,
        octets: u64,
        suite: &mut impl Read,
    ) -> io::Result<()> {
        let cible = self.dossier.chemin(nom)?;
        let parent = cible.parent().ok_or(ErrorKind::InvalidInput)?;
        self.dossier.creer_dossier(parent)?;
        let neuf = self.dossier.a_l_ecart()?;
        let fait = self.ecrire(&neuf, voulue, octets, suite).and_then(|()| {
            match renameat_with(
                rustix::fs::CWD,
                &neuf,
                rustix::fs::CWD,
                &cible,
                RenameFlags::NOREPLACE,
            ) {
                // Disque sans ce geste (exFAT) : nous sommes seuls à écrire ici.
                Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => {
                    match cible.symlink_metadata() {
                        Ok(_) => Err(ErrorKind::AlreadyExists.into()),
                        Err(_) => fs::rename(&neuf, &cible),
                    }
                }
                r => Ok(r?),
            }
        });
        let _ = fs::remove_file(&neuf);
        fait?;
        self.dossier.synchroniser(parent)
    }

    fn ecrire(
        &self,
        neuf: &Path,
        voulue: Option<Empreinte>,
        octets: u64,
        suite: &mut impl Read,
    ) -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(neuf)?;
        let (mut empreinte, mut depuis, mut lus) = (Context::new(&SHA256), 0, 0);
        let mut bloc = vec![0; 256 << 10];
        loop {
            let n = suite.read(&mut bloc)?;
            if n == 0 {
                break;
            }
            empreinte.update(&bloc[..n]);
            f.write_all(&bloc[..n])?;
            depuis += n;
            lus += n as u64;
            if depuis >= TRANCHE {
                f.sync_data()?;
                depuis = 0;
            }
            self.dossier.avance.pas();
        }
        // Certains n'ont pas d'empreinte : une fin de lien passerait pour la fin du fichier.
        if lus != octets {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let lue = empreinte.finish();
        if voulue.is_some_and(|v| lue.as_ref() != v.octets()) {
            return Err(faux("contenu différent de ce que dit son nom"));
        }
        f.set_modified((self.regles.horloge)())?;
        f.sync_all()?;
        self.dossier.avance.pas();
        Ok(())
    }

    /// Une version de plus d'un de nos fichiers. L'ancienne d'abord à la corbeille : coupé
    /// entre les deux, il en reste une à sa place.
    fn changer(&mut self, nom: &str, neuf: &[u8]) -> io::Result<()> {
        if self.la(nom)? {
            let (f, _) = self.dossier.ouvrir_fichier(nom)?;
            let arrive = f.metadata()?.modified()?;
            let mut ancien = Vec::new();
            f.take(MAX_PETIT as u64).read_to_end(&mut ancien)?;
            if ancien == neuf {
                return Ok(());
            }
            self.compter(ancien.len() as u64, 0)?;
            let quand = arrive.duration_since(UNIX_EPOCH).unwrap_or_default();
            let garde = format!("{}/{nom}@{}", self.corbeille()?, quand.as_nanos());
            self.dossier.ecrire(&garde, &ancien)?;
            self.dater(&garde, arrive)?;
            self.recu.jetes += 1;
        } else {
            self.compter(neuf.len() as u64, 0)?;
        }
        self.dossier.ecrire(nom, neuf)?;
        self.dater(nom, (self.regles.horloge)())
    }

    fn dater(&self, nom: &str, date: SystemTime) -> io::Result<()> {
        let f = File::options()
            .write(true)
            .open(self.dossier.chemin(nom)?)?;
        f.set_modified(date)?;
        f.sync_all()
    }

    fn jeter(&mut self, nom: &str) -> io::Result<()> {
        if self.permis(nom, false)?.passager() {
            let taille = self.dossier.ouvrir_fichier(nom).map(|(_, t)| t);
            self.dossier.effacer(nom)?;
            self.decompter(taille.unwrap_or(0));
            return Ok(());
        }
        if !self.la(nom)? {
            return Err(ErrorKind::NotFound.into());
        }
        let vers = format!("{}/{nom}", self.corbeille()?);
        // Le même contenu y est déjà, arrivé plus tôt.
        match self.la(&vers)? {
            true => self.dossier.effacer(nom)?,
            false => self.dossier.deplacer(nom, &vers)?,
        }
        self.recu.jetes += 1;
        Ok(())
    }

    /// Remet à sa place un fichier de la corbeille ; faux s'il n'y est pas.
    fn reprendre(&mut self, nom: &str) -> io::Result<bool> {
        for date in &self.dates {
            let la = format!("{CORBEILLE}/{date}/{nom}");
            if self.la(&la)? {
                self.dossier.deplacer(&la, nom)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Dossier de la corbeille d'aujourd'hui.
    fn corbeille(&mut self) -> io::Result<String> {
        let aujourd_hui = jour((self.regles.horloge)()).map_err(io::Error::other)?;
        let date = match &self.corbeille {
            Some((j, d)) if *j == aujourd_hui => d.clone(),
            _ => {
                let sert = self.avancer(aujourd_hui).unwrap_or_else(|| {
                    // L'heure est douteuse : rien ne vieillit, et rien ne se perd.
                    self.regles.jours.a_part(aujourd_hui)
                });
                self.corbeille = Some((aujourd_hui, sert.clone()));
                sert
            }
        };
        self.dates.insert(date.clone());
        Ok(format!("{CORBEILLE}/{date}"))
    }

    /// Compte les jours passés. Rien si l'horloge a sauté.
    fn avancer(&mut self, aujourd_hui: jiff::civil::Date) -> Option<String> {
        let sert = self.regles.jours.avancer(aujourd_hui, &self.dates);
        (self.regles.garder)(&self.regles.jours);
        sert.ok()
    }

    fn lire_dates(&self) -> io::Result<BTreeSet<String>> {
        let entrees = match fs::read_dir(self.dossier.chemin(CORBEILLE)?) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
            r => r?,
        };
        let mut dates = BTreeSet::new();
        for e in entrees {
            let e = e?;
            let nom = e.file_name().into_string().unwrap_or_default();
            if e.file_type()?.is_dir() && nom.parse::<jiff::civil::Date>().is_ok() {
                dates.insert(nom);
            }
        }
        Ok(dates)
    }

    /// Vide les dossiers de la corbeille qui ont fait leur temps.
    fn vider(&mut self) -> io::Result<()> {
        if self.dates.is_empty() {
            return Ok(());
        }
        let aujourd_hui = jour((self.regles.horloge)()).map_err(io::Error::other)?;
        if self.avancer(aujourd_hui).is_none() {
            return Ok(());
        }
        for date in self.regles.jours.perimes(false) {
            let dossier = format!("{CORBEILLE}/{date}");
            let chemin = self.dossier.chemin(&dossier)?;
            match enlever(&chemin, &self.dossier.avance, &mut self.recu.rendus) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            self.dates.remove(&date);
        }
        self.dossier.synchroniser(&self.dossier.racine)
    }

    /// Enlève ce que des visites coupées ont laissé, et les notes que plus personne ne
    /// tient.
    fn balayer(&self) -> io::Result<()> {
        let maintenant = (self.regles.horloge)();
        let vieux = |nom: &str| -> io::Result<bool> {
            let age = maintenant.duration_since(self.dossier.date(nom)?);
            // Du futur : l'horloge a reculé, il ne dit plus rien.
            Ok(age.map_or(true, |a| a > VIEUX))
        };
        for (nom, taille) in self.dossier.lister(ATTENTE)? {
            let nom = format!("{ATTENTE}/{nom}");
            // Petit et récent : le verrou que pose quelqu'un qui lit ce dépôt.
            if taille > MAX_PETIT as u64 || vieux(&nom)? {
                self.dossier.effacer(&nom)?;
            }
        }
        for dossier in [verrou::DOSSIER, "corbeille/.verrous", ABIMES] {
            let mut notes = vec![];
            for (nom, _) in self.dossier.lister(dossier)? {
                let nom = format!("{dossier}/{nom}");
                notes.push((self.dossier.date(&nom)?, nom));
            }
            // Une seule liste d'abîmés sert : la dernière, si vieille soit-elle.
            if dossier == ABIMES {
                notes.sort();
                notes.pop();
            }
            for (_, nom) in notes {
                if vieux(&nom)? {
                    self.dossier.effacer(&nom)?;
                }
            }
        }
        Ok(())
    }

    /// Octets que la source peut encore déposer, et taille du disque. `marge` : ce qu'elle
    /// peut prendre de plus.
    fn place(&self, marge: u64) -> io::Result<(u64, u64)> {
        let (libre, total) = self.dossier.libre()?;
        let s = rustix::fs::statvfs(&self.dossier.racine)?;
        let mut libre = libre.saturating_sub((total / 100 * LIBRE).saturating_sub(marge));
        // Le disque, puis ses numéros de fichiers : btrfs n'en compte pas.
        if s.f_files > 0 && s.f_favail + marge / AU_MOINS <= s.f_files / 100 * LIBRE {
            libre = 0;
        }
        // Qui vient lire n'a rien compté : ses verrous le seront à sa prochaine copie.
        let reste = self.occupe.map_or(u64::MAX, |o| {
            let part = total / 100 * self.regles.part + marge;
            part.saturating_sub(o + self.regles.autres)
        });
        Ok((libre.min(reste), total))
    }

    /// Refuse ce qui ne tient plus dans la part de cette machine, ou ne laisserait pas
    /// assez de place aux autres.
    fn compter(&mut self, octets: u64, marge: u64) -> io::Result<()> {
        let (libre, total) = self.place(marge)?;
        if cout(octets) > libre {
            let quoi = format!(
                "plus de place pour cette machine : elle occupe {} Mio, et ne peut dépasser {} % d'un disque de {} Mio, dont {LIBRE} % restent libres",
                (self.occupe.unwrap_or(0) + self.regles.autres) >> 20,
                self.regles.part,
                total >> 20
            );
            return Err(io::Error::new(ErrorKind::StorageFull, quoi));
        }
        self.occupe = self.occupe.map(|o| o + cout(octets));
        Ok(())
    }

    /// Ces octets ne sont plus là.
    fn decompter(&mut self, octets: u64) {
        self.occupe = self.occupe.map(|o| o.saturating_sub(cout(octets)));
    }
}

fn contenu(octets: Vec<u8>) -> io::Result<(Reponse, Vec<u8>)> {
    Ok((Reponse::Octets(octets.len() as u64), octets))
}

/// Un contenu dont la taille a déjà été contrôlée.
fn lire_petit(suite: &mut impl Read, octets: u64) -> io::Result<Vec<u8>> {
    let mut lus = Vec::new();
    suite.take(MAX_PETIT as u64).read_to_end(&mut lus)?;
    match lus.len() as u64 == octets {
        true => Ok(lus),
        false => Err(ErrorKind::UnexpectedEof.into()),
    }
}

/// Dit à la source que le disque avance, tous les `rythme` au plus.
fn signes(canal: &mut impl Write, rythme: Duration) -> impl FnMut() -> io::Result<()> {
    let mut dernier = Instant::now();
    move || {
        if dernier.elapsed() >= rythme {
            canal.write_all(&entete(&Reponse::Attends)?)?;
            dernier = Instant::now();
        }
        Ok(())
    }
}

/// Efface un dossier et ce qu'il contient, sans suivre de lien, en disant que cela avance.
fn enlever(dossier: &Path, avance: &Avance, rendus: &mut u64) -> io::Result<()> {
    for e in fs::read_dir(dossier)? {
        let e = e?;
        let m = e.metadata()?;
        if m.is_dir() {
            enlever(&e.path(), avance, rendus)?;
        } else {
            fs::remove_file(e.path())?;
            *rendus += m.len();
        }
        avance.pas();
    }
    fs::remove_dir(dossier)
}
