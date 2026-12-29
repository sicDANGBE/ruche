//! Copier les dossiers d'un service et des flux dans un dépôt.
//!
//! Le service tourne peut-être pendant la copie : un fichier peut grandir,
//! disparaître ou devenir un lien à tout moment. Ce qui change est signalé, et
//! ce qui ne se lit pas aussi : la copie continue, mais elle est dite
//! incomplète. L'instantané s'écrit en dernier : sans lui, il n'y a pas de
//! copie.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use rustix::fs::{FileType, Stat};
use rustix::io::Errno;

use crate::arbre::{Ecriture, Genre, Lecture, Noeud, citer, date};
use crate::decoupe::Decoupe;
use crate::instantane::{Interne, MAX_CHEMINS, Precedent};
use crate::source::{
    MAX_ATTRIBUTS, attributs, dates, depend_de_la_plage, deplace, infos, lister, noeud, ouvrir,
    poser_pages, type_de,
};
use crate::{CoffreError, Depot, Empreinte, Instantane, MAX_ARBRE, MAX_MORCEAU, NonCopie, Sorte};

/// Dossiers l'un dans l'autre, au plus : chacun garde un fichier ouvert et de
/// la pile : moins de 4 Kio par niveau. D'où les nœuds rangés à part (`Box`) et
/// les fonctions que le compilateur ne doit pas fondre dans `arbre`.
const PROFONDEUR: usize = 256;
/// Un fichier remplacé entre deux regards est regardé de nouveau, pas sans fin.
const ESSAIS: usize = 5;
/// Un ancien arbre plus gros que cela n'est pas gardé pendant qu'on descend
/// dans les sous-dossiers : il est relu ensuite.
const LOURD: usize = 1 << 20;
/// Place, dans l'instantané, des noms de fichiers changés, et autant pour ceux
/// des fichiers non copiés.
const PLACE_NOMS: usize = 256 << 10;
/// Place d'un morceau dans l'arbre : 64 chiffres, deux guillemets, une virgule.
const PAR_MORCEAU: u64 = 67;
/// Première attente quand un programme retient un fichier ; elle double.
const ATTENTE: Duration = Duration::from_millis(50);
/// Attente de toute la copie : mille fichiers retenus ne la figent pas.
const PATIENCE: Duration = Duration::from_secs(60);
/// Les dates du noyau avancent par pas de quelques millisecondes : un dossier
/// changé depuis moins que cela peut encore changer sans que sa date bouge.
const PAS_DU_NOYAU: Duration = Duration::from_millis(20);
/// Dossiers d'un volume dont on garde la date, au plus : 50 Mio.
const MAX_DOSSIERS: usize = 1_000_000;

/// D'où vient une copie.
#[derive(Debug, Clone)]
pub struct Origine {
    /// Machine dont on copie les données.
    pub machine: String,
    /// Service copié. La copie précédente du même service sur la même machine
    /// évite de relire les fichiers inchangés.
    pub service: String,
    /// Heure du début, prise **avant** de commencer. Un fichier écrit depuis
    /// sera relu à la copie suivante.
    pub date: SystemTime,
}

/// Ce qu'on copie d'un volume.
#[derive(Debug, Clone, Default)]
pub struct Choix {
    /// Dossiers à copier, `volume/chemin`, dans cet ordre. Vide : tout le
    /// volume. Ceux d'un autre volume sont ignorés.
    pub dossiers: Vec<String>,
    /// Dossiers ou fichiers laissés de côté, `volume/chemin`. L'un d'eux peut
    /// manquer.
    pub exclure: Vec<String>,
    /// Début de la plage d'identifiants de l'instance. Il est retiré de chaque
    /// propriétaire ; ce qui est hors de la plage devient 65534, comme
    /// l'instance le voit.
    pub base_uid: u32,
}

/// Copie en cours. Détruite sans `finir`, elle ne laisse aucun instantané ;
/// ses morceaux déjà envoyés servent à la suivante.
pub struct Copie<'d> {
    depot: &'d mut Depot,
    origine: Origine,
    decoupe: Decoupe,
    tampon: Vec<u8>,
    parent: Option<Precedent>,
    /// Un fichier dont `ctime` précède cette heure, en secondes, peut être
    /// comparé à l'ancien arbre. Rien : tout relire.
    comparable: Option<i64>,
    /// Un volume est en mémoire, voir `Interne`.
    memoire: bool,
    /// Volumes et flux déjà copiés.
    racine: BTreeMap<String, Box<Noeud>>,
    chemins: Vec<String>,
    exclus: Vec<String>,
    base_uid: u32,
    /// Date des dossiers copiés du volume courant, par inode, prise avant de
    /// les lister.
    dossiers: HashMap<u64, Date>,
    compte: Compte,
    flux: u64,
    /// `ajoutes` du dépôt au départ.
    ajoutes: u64,
    changes: Noms<String>,
    non_copies: Noms<NonCopie>,
    patience: Duration,
    /// Pour les alertes : paquets perdus, arbres refaits, instantanés abîmés.
    paquets: usize,
    arbres: u64,
    abimes: Vec<Empreinte>,
    /// Octets gardés par les dossiers ouverts, du volume au dossier courant.
    retenus: usize,
    max_arbre: usize,
    max_dossiers: usize,
    /// Une étape a échoué : finir donnerait une copie incomplète.
    ratee: bool,
}

impl fmt::Debug for Copie<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Copie")
            .field("origine", &self.origine)
            .field("chemins", &self.chemins)
            .finish_non_exhaustive()
    }
}

/// `ctime` : elle change avec la liste d'un dossier, et personne ne la choisit.
type Date = (i64, i32);

/// Compteurs qui reviennent en arrière quand un dossier est abandonné ou relu.
#[derive(Debug, Clone, Copy, Default)]
struct Compte {
    fichiers: u64,
    octets: u64,
    /// Place prise, sans les trous.
    occupe: u64,
    sautes: u64,
    remplaces: u64,
    /// Dossiers de trop pour `dossiers`.
    non_suivis: u64,
}

/// Liste bornée, et son vrai nombre.
pub(crate) struct Noms<T> {
    pub(crate) total: u64,
    place: usize,
    pub(crate) noms: Vec<T>,
}

impl<T> Noms<T> {
    pub(crate) fn new() -> Self {
        Noms {
            total: 0,
            place: PLACE_NOMS,
            noms: Vec::new(),
        }
    }

    pub(crate) fn ajouter(&mut self, nom: T, taille: usize) {
        self.total += 1;
        if let Some(reste) = self.place.checked_sub(taille) {
            self.place = reste;
            self.noms.push(nom);
        }
    }

    fn marque(&self) -> (u64, usize, usize) {
        (self.total, self.place, self.noms.len())
    }

    fn revenir(&mut self, (total, place, taille): (u64, usize, usize)) {
        (self.total, self.place) = (total, place);
        self.noms.truncate(taille);
    }
}

/// Dossiers demandés dans un volume : copiés en entier, ou seulement traversés.
#[derive(Default)]
struct Choisi {
    entier: Option<Box<Noeud>>,
    enfants: BTreeMap<String, Choisi>,
}

impl<'d> Copie<'d> {
    /// Commence une copie : pose le verrou du dépôt, vérifie que ses paquets
    /// sont là, et retrouve la copie précédente du service.
    pub fn commencer(depot: &'d mut Depot, origine: Origine) -> Result<Copie<'d>, CoffreError> {
        // D'abord le verrou : ce qu'on lit ensuite ne sera pas effacé.
        let paquets = depot.controler_paquets()?;
        let (parent, abimes) = depot.precedent(&origine.machine, &origine.service)?;
        Ok(Copie {
            decoupe: Decoupe::new(depot.polynome()),
            ajoutes: depot.ajoutes(),
            depot,
            origine,
            tampon: Vec::new(),
            parent,
            comparable: None,
            memoire: false,
            racine: BTreeMap::new(),
            chemins: Vec::new(),
            exclus: Vec::new(),
            base_uid: 0,
            dossiers: HashMap::new(),
            compte: Compte::default(),
            flux: 0,
            changes: Noms::new(),
            non_copies: Noms::new(),
            patience: PATIENCE,
            paquets,
            arbres: 0,
            abimes,
            retenus: 0,
            max_arbre: MAX_ARBRE,
            max_dossiers: MAX_DOSSIERS,
            ratee: false,
        })
    }

    /// Dit que des fichiers manquaient déjà avant cette copie : les premiers, et
    /// leur vrai nombre. Elle sera incomplète.
    pub fn manquaient(&mut self, connus: &[NonCopie], total: u64) {
        for n in connus {
            let taille = n.chemin.len() + n.raison.len();
            self.non_copies.ajouter(n.clone(), taille);
        }
        let reste = total.saturating_sub(connus.len() as u64);
        self.non_copies.total = self.non_copies.total.saturating_add(reste);
    }

    /// Copie un volume, ouvert à `racine`, sous le nom `nom`. Ce qui ne se lit
    /// pas dedans est noté dans `non_copies`. Après une erreur, la copie
    /// entière est perdue.
    pub fn dossier(
        &mut self,
        racine: OwnedFd,
        nom: &str,
        choix: &Choix,
    ) -> Result<(), CoffreError> {
        self.etape(|c| c.volume(&racine, nom, choix))
    }

    /// Copie un flux, la sortie d'un export par exemple, comme un fichier `nom`
    /// à la racine. Rend l'empreinte de tout son contenu.
    ///
    /// Il peut rester muet aussi longtemps qu'il veut. Au-delà de 500 Go à
    /// 8 To selon son contenu, sa description est trop grosse : c'est une
    /// erreur.
    pub fn flux(&mut self, nom: &str, mut source: impl Read) -> Result<Empreinte, CoffreError> {
        self.etape(|c| {
            c.nom_libre(nom)?;
            c.place_pour(1, nom)?;
            let mut somme = ring::digest::Context::new(&ring::digest::SHA256);
            let (contenu, size) = c.contenu(&mut source, nom, |m| somme.update(m))?;
            let heure = Timestamp::try_from(c.origine.date)
                .map(|t| date(t.as_second(), t.subsec_nanosecond()))
                .map_err(|_| CoffreError::Interne("horloge de la machine hors limites"))?;
            c.flux += 1;
            c.compte.octets += size;
            c.compte.occupe += size;
            c.chemins.push(format!("/{nom}"));
            let noeud = Noeud {
                name: citer(nom.as_bytes()),
                mode: 0o600,
                mtime: heure.clone(),
                atime: heure.clone(),
                ctime: heure,
                size,
                links: 1,
                content: Some(contenu),
                ..Noeud::default()
            };
            c.racine.insert(nom.to_owned(), Box::new(noeud));
            let mut octets = [0; 32];
            octets.copy_from_slice(somme.finish().as_ref());
            Ok(Empreinte(octets))
        })
    }

    /// Écrit l'instantané, puis rend le verrou. Refuse une copie sans aucun
    /// fichier ni flux.
    pub fn finir(mut self) -> Result<Instantane, CoffreError> {
        self.etape(|c| {
            if c.compte.fichiers == 0 && c.flux == 0 {
                return Err(CoffreError::Vide);
            }
            let mut arbre = Ecriture::new();
            for noeud in std::mem::take(&mut c.racine).into_values() {
                arbre.ajouter(&noeud.json()?);
            }
            let arbre = c.poser_arbre(arbre, "/", None)?;
            let alertes = c.alertes();
            let instantane = Instantane {
                id: arbre,
                machine: std::mem::take(&mut c.origine.machine),
                service: std::mem::take(&mut c.origine.service),
                date: c.origine.date,
                chemins: std::mem::take(&mut c.chemins),
                octets: c.compte.octets,
                occupe: Some(c.compte.occupe),
                nouveaux: c.depot.ajoutes() - c.ajoutes,
                sautes: c.compte.sautes,
                changes: c.changes.total,
                changes_pendant: std::mem::take(&mut c.changes.noms),
                complet: c.non_copies.total == 0,
                non_copies_total: c.non_copies.total,
                non_copies: std::mem::take(&mut c.non_copies.noms),
                remplaces: c.compte.remplaces,
                alertes,
            };
            let interne = Interne {
                parent: c.parent.as_ref().map(|p| p.id),
                arbre,
                exclus: std::mem::take(&mut c.exclus),
                fichiers: c.compte.fichiers + c.flux,
                memoire: c.memoire,
            };
            let instantane = instantane.poser(c.depot, interne)?;
            // La copie est faite : au pire, le verrou se périme tout seul.
            let _ = c.depot.cloturer();
            Ok(instantane)
        })
    }

    /// Renonce à la copie et rend le verrou.
    pub fn abandonner(self) {
        drop(self);
    }

    /// Ce qui n'allait pas dans le dépôt, en clair.
    fn alertes(&self) -> Vec<String> {
        let mut alertes = Vec::new();
        if self.paquets > 0 {
            alertes.push(format!(
                "{} paquets perdus ou coupés sur le disque de sauvegarde : ce qui est encore dans \
                 le service a été renvoyé, d'anciennes copies peuvent rester abîmées ; cette \
                 alerte revient tant que le dépôt n'est pas réparé",
                self.paquets
            ));
        }
        if self.arbres > 0 {
            alertes.push(format!(
                "{} arbres abîmés ou absents du dépôt : tout a été relu dessous, puis réécrit",
                self.arbres
            ));
        }
        if self.compte.non_suivis > 0 {
            alertes.push(format!(
                "plus de {} dossiers dans un volume : {} n'ont pas été contrôlés après leur \
                 copie, un fichier déplacé pendant ce temps peut manquer sans être signalé",
                self.max_dossiers, self.compte.non_suivis
            ));
        }
        if let Some(premier) = self.abimes.first() {
            alertes.push(format!(
                "{} instantanés illisibles et ignorés, dont {premier}",
                self.abimes.len()
            ));
        }
        alertes
    }

    fn etape<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, CoffreError>,
    ) -> Result<T, CoffreError> {
        if self.ratee {
            return Err(CoffreError::Interrompu);
        }
        let r = f(self);
        self.ratee = r.is_err();
        r
    }

    fn nom_libre(&self, nom: &str) -> Result<(), CoffreError> {
        let raison = if !vrai_nom(nom) {
            "ce n'est pas un nom de volume ou de flux"
        } else if self.racine.contains_key(nom) {
            "ce nom est déjà dans la copie, en choisir un autre"
        } else {
            return Ok(());
        };
        Err(refus(nom, raison))
    }

    /// Une restauration ne lit pas une liste plus longue.
    fn place_pour(&self, nombre: usize, nom: &str) -> Result<(), CoffreError> {
        if self.chemins.len() + nombre > MAX_CHEMINS {
            return Err(refus(nom, "plus de 4096 dossiers et flux dans une copie"));
        }
        Ok(())
    }

    fn volume(&mut self, racine: &OwnedFd, nom: &str, choix: &Choix) -> Result<(), CoffreError> {
        self.nom_libre(nom)?;
        self.base_uid = choix.base_uid;
        for chemin in choix.dossiers.iter().chain(&choix.exclure) {
            if !chemin.split('/').all(vrai_nom) {
                return Err(refus(chemin, "écrire `volume/chemin`, sans `..`"));
            }
        }
        let d_ici = |liste: &[String]| -> Vec<String> {
            let ici = liste.iter().filter(|c| dans(c, nom));
            ici.cloned().collect()
        };
        let exclus = d_ici(&choix.exclure);
        let mut dossiers = if choix.dossiers.is_empty() {
            vec![nom.to_owned()]
        } else {
            d_ici(&choix.dossiers)
        };
        if dossiers.is_empty() {
            return Ok(());
        }
        let mut vus = BTreeSet::new();
        dossiers.retain(|d| vus.insert(d.clone()));
        self.place_pour(dossiers.len().max(1), nom)?;
        for demande in &dossiers {
            if exclus.iter().any(|e| dans(demande, e)) {
                return Err(refus(demande, "ce dossier est à la fois demandé et exclu"));
            }
        }
        self.exclus.extend(exclus);

        // Après l'heure de la copie, avant toute lecture : une écriture d'ici
        // la fin aura une date plus récente que la copie.
        let sur = poser_pages(racine);
        self.memoire |= !sur;
        let parent = self.parent.as_ref();
        self.comparable = parent
            .filter(|p| sur && !p.memoire)
            .map(|p| secondes(p.date));
        let arbre = parent.map(|p| p.arbre);
        let ancien = self.sous_arbre(arbre, &[nom])?;

        let depart = (self.compte, self.changes.marque(), self.non_copies.marque());
        let mut lu = self.passage(racine, nom, &dossiers, ancien)?;
        let mut bouge = false;
        self.dossiers_bouges(racine, &dossiers, &mut |_, _| bouge = true);
        if bouge {
            // Un fichier a pu passer d'un dossier pas encore lu à un dossier
            // déjà fini. Second passage, comparé au premier : seul ce qui a
            // changé depuis le début est relu.
            self.compte = depart.0;
            self.changes.revenir(depart.1);
            self.non_copies.revenir(depart.2);
            self.comparable = Some(secondes(self.origine.date));
            let ancien = lu.0.and_then(|n| n.subtree);
            lu = self.passage(racine, nom, &dossiers, ancien)?;
            self.dossiers_bouges(racine, &dossiers, &mut |changes, chemin| {
                changes.ajouter(texte(chemin), chemin.len());
            });
        }
        self.dossiers = HashMap::new();
        if let (Some(noeud), chemins) = lu {
            self.racine.insert(nom.to_owned(), noeud);
            self.chemins.extend(chemins.iter().map(|d| format!("/{d}")));
        }
        Ok(())
    }

    /// Copie une fois les dossiers demandés. Rend le nœud du volume, et ceux
    /// qui ont été copiés.
    fn passage(
        &mut self,
        racine: &OwnedFd,
        nom: &str,
        dossiers: &[String],
        ancien: Option<Empreinte>,
    ) -> Result<(Option<Box<Noeud>>, Vec<String>), CoffreError> {
        self.dossiers.clear();
        let mut choisi = Choisi::default();
        let mut refuses: Vec<&String> = Vec::new();
        for demande in dossiers {
            let etapes: Vec<&str> = demande.split('/').skip(1).collect();
            let fd = ouvrir_demande(racine, demande)?;
            if contenu_ailleurs(demande, dossiers) {
                continue;
            }
            let ancien = self.sous_arbre(ancien, &etapes)?;
            let dernier = demande.rsplit('/').next().unwrap_or(nom);
            let mut chemin = demande.clone().into_bytes();
            let (compte, retenus) = (self.compte, self.retenus);
            match self.noeud_dossier(&fd, dernier.as_bytes(), &mut chemin, ancien, 1) {
                Ok(noeud) => {
                    self.compter(&noeud, &chemin);
                    choisi.poser(&etapes, noeud);
                }
                // Refusé par nous, trop gros : la suite de la copie vaut
                // encore. Refusé par le noyau : une erreur.
                Err(CoffreError::Lecture { cause, .. }) if cause.raw_os_error().is_none() => {
                    (self.compte, self.retenus) = (compte, retenus);
                    self.non_copier(demande.as_bytes(), &cause);
                    refuses.push(demande);
                }
                Err(e) => return Err(e),
            }
        }
        let gardes = dossiers
            .iter()
            .filter(|d| !refuses.iter().any(|r| dans(d, r)));
        let gardes: Vec<String> = gardes.cloned().collect();
        if gardes.is_empty() {
            return Ok((None, gardes));
        }
        Ok((Some(self.assembler(racine, nom, nom, choisi)?), gardes))
    }

    /// Passe à `noter` chaque dossier copié dont la liste a bougé depuis.
    fn dossiers_bouges(
        &mut self,
        racine: &OwnedFd,
        dossiers: &[String],
        noter: &mut dyn FnMut(&mut Noms<String>, &[u8]),
    ) {
        for demande in dossiers {
            if contenu_ailleurs(demande, dossiers) {
                continue;
            }
            match ouvrir_demande(racine, demande) {
                Ok(fd) => self.comparer_dossier(&fd, &mut demande.clone().into_bytes(), noter),
                Err(_) => noter(&mut self.changes, demande.as_bytes()),
            }
        }
    }

    /// Un dossier absent de `dossiers` n'a pas été copié : s'il est neuf ou
    /// parti, c'est son parent qui a bougé.
    fn comparer_dossier(
        &mut self,
        fd: &OwnedFd,
        chemin: &mut Vec<u8>,
        noter: &mut dyn FnMut(&mut Noms<String>, &[u8]),
    ) {
        let Ok(stat) = rustix::fs::fstat(fd) else {
            return;
        };
        match self.dossiers.remove(&inode(&stat)) {
            None => return,
            Some(avant) if avant != dates(&stat)[1] => noter(&mut self.changes, chemin),
            Some(_) => {}
        }
        let mut noms = lister(fd).unwrap_or_default();
        noms.retain(|(nom, dossier)| *dossier && !self.exclu(chemin, nom));
        noms.shrink_to_fit();
        for (nom, _) in noms {
            if let Ok(fd) = ouvrir(fd, &*nom, Genre::Dossier) {
                let avant = chemin.len();
                chemin.push(b'/');
                chemin.extend_from_slice(nom.to_bytes());
                self.comparer_dossier(&fd, chemin, noter);
                chemin.truncate(avant);
            }
        }
    }

    /// Arbre du dossier `etapes` sous `arbre`, s'il y était.
    fn sous_arbre(
        &mut self,
        mut arbre: Option<Empreinte>,
        etapes: &[&str],
    ) -> Result<Option<Empreinte>, CoffreError> {
        for nom in etapes {
            let lu = self.lecture(arbre)?;
            let noeud = lu.and_then(|mut l| l.chercher(nom.as_bytes()));
            arbre = noeud.and_then(|n| n.subtree);
        }
        Ok(arbre)
    }

    /// Ouvre un ancien arbre. Absent ou abîmé, c'est noté : tout est relu
    /// dessous, et ce qui y manque est réécrit.
    #[inline(never)]
    fn lecture(&mut self, arbre: Option<Empreinte>) -> Result<Option<Lecture>, CoffreError> {
        let Some(id) = arbre else { return Ok(None) };
        match self.depot.prendre(&id) {
            Ok(json) => Ok(Some(Lecture::new(json))),
            Err(CoffreError::Interrompu) => Err(CoffreError::Interrompu),
            Err(_) => {
                self.depot.noter_abime(id);
                self.arbres += 1;
                Ok(None)
            }
        }
    }

    /// Nœud d'un dossier demandé, ou d'un dossier qui y mène : ce dernier n'a
    /// que ses droits et ce qui est demandé dessous.
    fn assembler(
        &mut self,
        parent: &OwnedFd,
        chemin: &str,
        nom: &str,
        choisi: Choisi,
    ) -> Result<Box<Noeud>, CoffreError> {
        if let Some(noeud) = choisi.entier {
            return Ok(noeud);
        }
        // Le volume lui-même est déjà ouvert.
        let sous = if chemin == nom { "." } else { nom };
        let illisible = |e: Errno| illisible(chemin.as_bytes())(e.into());
        let fd = ouvrir(parent, sous, Genre::Dossier).map_err(illisible)?;
        let mut noeud = self
            .description(&fd, nom.as_bytes(), Genre::Dossier, illisible)?
            .0;
        let mut arbre = Ecriture::new();
        for (nom, choisi) in choisi.enfants {
            let enfant = self.assembler(&fd, &format!("{chemin}/{nom}"), &nom, choisi)?;
            arbre.ajouter(&enfant.json()?);
        }
        noeud.subtree = Some(self.poser_arbre(arbre, chemin, None)?);
        self.compter(&noeud, chemin.as_bytes());
        Ok(noeud)
    }

    /// Nœud d'un fichier ou d'un dossier ouvert, avec ses attributs.
    #[inline(never)]
    fn description(
        &self,
        fd: &OwnedFd,
        nom: &[u8],
        genre: Genre,
        illisible: impl Fn(Errno) -> CoffreError,
    ) -> Result<(Box<Noeud>, Stat), CoffreError> {
        let stat = rustix::fs::fstat(fd).map_err(&illisible)?;
        let mut noeud = noeud(nom, genre, &stat, self.base_uid);
        attributs(fd, self.base_uid, &mut noeud).map_err(illisible)?;
        Ok((noeud, stat))
    }

    fn noeud_dossier(
        &mut self,
        fd: &OwnedFd,
        nom: &[u8],
        chemin: &mut Vec<u8>,
        ancien: Option<Empreinte>,
        niveau: usize,
    ) -> Result<Box<Noeud>, CoffreError> {
        let illisible = |e: Errno| illisible(chemin)(e.into());
        let (mut noeud, stat) = self.description(fd, nom, Genre::Dossier, illisible)?;
        self.suivre_dossier(&stat);
        noeud.subtree = Some(self.arbre(fd, chemin, ancien, niveau)?);
        Ok(noeud)
    }

    /// Garde la date d'un dossier, pour savoir à la fin si sa liste a bougé.
    fn suivre_dossier(&mut self, stat: &Stat) {
        let (cle, date) = (inode(stat), date_sure(stat));
        if self.dossiers.len() < self.max_dossiers || self.dossiers.contains_key(&cle) {
            self.dossiers.insert(cle, date);
        } else {
            self.compte.non_suivis += 1;
        }
    }

    /// Copie le contenu d'un dossier et rend son arbre.
    ///
    /// Les sous-dossiers passent d'abord : pendant qu'on y descend, ce dossier
    /// ne garde que ses noms. Son propre arbre s'écrit au retour.
    fn arbre(
        &mut self,
        dossier: &OwnedFd,
        chemin: &mut Vec<u8>,
        ancien: Option<Empreinte>,
        niveau: usize,
    ) -> Result<Empreinte, CoffreError> {
        if niveau > PROFONDEUR {
            let raison = "plus de 256 dossiers l'un dans l'autre";
            return Err(trop(chemin, raison));
        }
        let retenus = self.retenus;
        let mut noms = lister(dossier).map_err(|e| illisible(chemin)(e.into()))?;
        noms.retain(|(nom, _)| !self.exclu(chemin, nom));
        self.retenir(noms.iter().map(|n| 48 + n.0.count_bytes()).sum(), chemin)?;
        let mut avant = self.lecture(ancien)?;
        // Lu à l'instant : inutile de le relire s'il ressort identique.
        let sain = ancien.filter(|_| avant.is_some());

        let mut sous_dossiers = Vec::new();
        for (i, (nom, _)) in noms.iter().enumerate().filter(|(_, n)| n.1) {
            let noeud = avant.as_mut().and_then(|a| a.chercher(nom.to_bytes()));
            sous_dossiers.push((i, noeud.and_then(|n| n.subtree)));
        }
        let mut faits = Vec::new();
        if !sous_dossiers.is_empty() {
            let lourd = avant.take_if(|a| a.taille() > LOURD).is_some();
            for (i, subtree) in sous_dossiers {
                let ancien = Noeud {
                    genre: Genre::Dossier,
                    subtree,
                    ..Noeud::default()
                };
                let json =
                    self.entree(dossier, &noms[i].0, chemin, Some(Box::new(ancien)), niveau)?;
                self.retenir(json.as_ref().map_or(0, Vec::len), chemin)?;
                faits.push((i, json));
            }
            if lourd {
                avant = self.lecture(ancien)?;
            } else if let Some(a) = &mut avant {
                a.rembobiner();
            }
        }

        let mut arbre = Ecriture::new();
        let mut faits = faits.into_iter().peekable();
        for (i, (nom, _)) in noms.iter().enumerate() {
            let (json, compte) = match faits.next_if(|f| f.0 == i) {
                Some((_, json)) => (json, None),
                None => {
                    let noeud = avant.as_mut().and_then(|a| a.chercher(nom.to_bytes()));
                    let compte = self.compte;
                    let json = self.entree(dossier, nom, chemin, noeud, niveau)?;
                    (json, Some(compte))
                }
            };
            let Some(json) = json else { continue };
            if arbre.taille() + json.len() >= self.max_arbre {
                // Un fichier énorme ne condamne pas ses voisins.
                let Some(compte) = compte.filter(|_| json.len() > self.max_arbre / 4) else {
                    return Err(trop(chemin, DOSSIER_TROP_GROS));
                };
                self.compte = compte;
                let mut enfant = chemin.clone();
                enfant.push(b'/');
                enfant.extend_from_slice(nom.to_bytes());
                self.non_copier(&enfant, &io::Error::other(FICHIER_TROP_GROS));
                continue;
            }
            arbre.ajouter(&json);
        }
        drop((avant, noms));
        self.retenus = retenus;
        self.poser_arbre(arbre, &texte(chemin), sain)
    }

    #[inline(never)]
    fn poser_arbre(
        &mut self,
        arbre: Ecriture,
        chemin: &str,
        sain: Option<Empreinte>,
    ) -> Result<Empreinte, CoffreError> {
        if arbre.taille() > self.max_arbre {
            return Err(trop(chemin.as_bytes(), DOSSIER_TROP_GROS));
        }
        let (id, refait) = self.depot.deposer_arbre(&arbre.finir(), sain)?;
        self.arbres += u64::from(refait);
        Ok(id)
    }

    /// Compte ce que les dossiers ouverts gardent en mémoire. Ensemble, ils
    /// n'ont pas droit à plus qu'un seul arbre.
    fn retenir(&mut self, octets: usize, chemin: &[u8]) -> Result<(), CoffreError> {
        self.retenus += octets;
        if self.retenus > self.max_arbre {
            return Err(trop(chemin, DOSSIER_TROP_GROS));
        }
        Ok(())
    }

    fn exclu(&self, dossier: &[u8], nom: &CStr) -> bool {
        self.exclus.iter().any(|e| {
            let reste = e.as_bytes().strip_prefix(dossier);
            reste.and_then(|r| r.strip_prefix(b"/")) == Some(nom.to_bytes())
        })
    }

    /// Copie une entrée d'un dossier, quelle qu'elle soit, et rend son nœud en
    /// JSON. Rien si elle n'est pas copiée.
    fn entree(
        &mut self,
        dossier: &OwnedFd,
        nom: &CString,
        chemin: &mut Vec<u8>,
        ancien: Option<Box<Noeud>>,
        niveau: usize,
    ) -> Result<Option<Vec<u8>>, CoffreError> {
        // Un verrou perdu arrête la copie, même s'il n'y a rien à déposer.
        self.depot.verrouiller()?;
        let avant = chemin.len();
        chemin.push(b'/');
        chemin.extend_from_slice(nom.to_bytes());
        let noeud = self.insister(dossier, nom, chemin, ancien.as_deref(), niveau);
        if let Ok(Some(noeud)) = &noeud {
            self.compter(noeud, chemin);
        }
        chemin.truncate(avant);
        noeud?.map(|n| n.json()).transpose()
    }

    /// Regarde une entrée jusqu'à ce qu'elle tienne en place.
    fn insister(
        &mut self,
        dossier: &OwnedFd,
        nom: &CStr,
        chemin: &mut Vec<u8>,
        ancien: Option<&Noeud>,
        niveau: usize,
    ) -> Result<Option<Box<Noeud>>, CoffreError> {
        let (compte, retenus) = (self.compte, self.retenus);
        let mut attente = ATTENTE;
        let mut dernier = Errno::NOENT;
        for _ in 0..ESSAIS {
            match self.regarder(dossier, nom, chemin, ancien, niveau) {
                Ok(Regard::Copie(noeud)) => return Ok(Some(noeud)),
                Ok(Regard::Saute) => {
                    self.compte.sautes += 1;
                    return Ok(None);
                }
                Ok(Regard::Efface) => {
                    self.changer(chemin);
                    return Ok(None);
                }
                Ok(Regard::Deplace(e)) => {
                    dernier = e;
                    if e == Errno::AGAIN {
                        // Retenu par un bail : son programme est prévenu.
                        attente = attente.min(self.patience);
                        self.patience -= attente;
                        std::thread::sleep(attente);
                        attente *= 2;
                    }
                }
                Err(CoffreError::Lecture { cause, .. }) => {
                    (self.compte, self.retenus) = (compte, retenus);
                    self.non_copier(chemin, &cause);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        if dernier == Errno::NOENT {
            // Effacé et recréé sans arrêt : il n'y était pas à cet instant.
            self.changer(chemin);
            return Ok(None);
        }
        let cause = if dernier == Errno::AGAIN {
            dernier.into()
        } else {
            io::Error::other("remplacé sans arrêt pendant la copie")
        };
        self.non_copier(chemin, &cause);
        Ok(None)
    }

    fn regarder(
        &mut self,
        dossier: &OwnedFd,
        nom: &CStr,
        chemin: &mut Vec<u8>,
        ancien: Option<&Noeud>,
        niveau: usize,
    ) -> Result<Regard, CoffreError> {
        /// Rend la valeur, ou quitte si le fichier a bougé.
        macro_rules! suivre {
            ($r:expr) => {
                match $r {
                    Ok(v) => v,
                    Err(e) if deplace(e) => return Ok(Regard::Deplace(e)),
                    Err(Errno::XDEV) => return Err(trop(chemin, AUTRE_DISQUE)),
                    Err(e) => return Err(illisible(chemin)(e.into())),
                }
            };
        }
        let stat = match infos(dossier, nom) {
            Err(Errno::NOENT) => return Ok(Regard::Efface),
            autre => suivre!(autre),
        };
        let octets = nom.to_bytes();
        let genre = match type_de(&stat) {
            FileType::RegularFile => {
                if let Some(noeud) = self.inchange(dossier, nom, &stat, ancien) {
                    self.compte.fichiers += 1;
                    self.compte.octets += noeud.size;
                    self.compte.occupe += place(&stat);
                    return Ok(Regard::Copie(noeud));
                }
                let fd = suivre!(ouvrir(dossier, nom, Genre::Fichier));
                // Regardé une seconde fois, une fois ouvert.
                if type_de(&suivre!(rustix::fs::fstat(&fd))) != FileType::RegularFile {
                    return Ok(Regard::Deplace(Errno::NXIO));
                }
                return self.fichier(fd, octets, chemin).map(Regard::Copie);
            }
            FileType::Directory => {
                let fd = suivre!(ouvrir(dossier, nom, Genre::Dossier));
                let ancien = ancien.and_then(|n| n.subtree);
                return match self.noeud_dossier(&fd, octets, chemin, ancien, niveau + 1) {
                    // Effacé une fois ouvert : sa liste n'existe plus. Dessous,
                    // `insister` a déjà tout réglé.
                    Err(CoffreError::Lecture { cause, .. })
                        if cause.kind() == io::ErrorKind::NotFound =>
                    {
                        Ok(Regard::Deplace(Errno::NOENT))
                    }
                    autre => autre.map(Regard::Copie),
                };
            }
            FileType::Symlink => Genre::Lien,
            FileType::BlockDevice => Genre::Bloc,
            FileType::CharacterDevice => Genre::Caractere,
            _ => return Ok(Regard::Saute),
        };
        let mut noeud = noeud(octets, genre, &stat, self.base_uid);
        if genre == Genre::Lien {
            let cible = match rustix::fs::readlinkat(dossier, nom, Vec::new()) {
                // Ce n'est plus un lien.
                Err(Errno::INVAL) => return Ok(Regard::Deplace(Errno::INVAL)),
                autre => suivre!(autre),
            };
            noeud.viser(cible.to_bytes());
        }
        Ok(Regard::Copie(noeud))
    }

    /// Nœud d'un fichier que la copie précédente a déjà, à l'identique : même
    /// taille, mêmes dates, même inode. `ctime` change aussi avec les droits,
    /// le propriétaire et les attributs : ces derniers se reprennent donc, sauf
    /// ceux qui dépendent de la plage de l'instance.
    #[inline(never)]
    fn inchange(
        &self,
        dossier: &OwnedFd,
        nom: &CStr,
        stat: &Stat,
        ancien: Option<&Noeud>,
    ) -> Option<Box<Noeud>> {
        let (ancien, copie) = (ancien?, self.comparable?);
        let mut noeud = noeud(nom.to_bytes(), Genre::Fichier, stat, self.base_uid);
        let pareil = ancien.genre == Genre::Fichier
            && ancien.size == noeud.size
            && ancien.mtime == noeud.mtime
            && ancien.ctime == noeud.ctime
            && ancien.inode == noeud.inode;
        // Deux écritures au même instant ont la même date. Si la copie lisait
        // entre les deux, rien d'autre ne le dirait.
        let ancienne_ecriture = dates(stat)[1].0 + 1 < copie;
        if !pareil || !ancienne_ecriture {
            return None;
        }
        let contenu = ancien.content.as_ref()?;
        if !contenu.iter().all(|id| self.depot.a_donnees(id)) {
            return None;
        }
        let liste = &ancien.extended_attributes;
        // En base64. Une liste si longue a pu être coupée : à redire.
        let place: usize = liste.iter().map(|a| a.value.len()).sum();
        if place > MAX_ATTRIBUTS || liste.iter().any(depend_de_la_plage) {
            let fd = ouvrir(dossier, nom, Genre::Fichier).ok()?;
            let ouvert = rustix::fs::fstat(&fd).ok()?;
            if inode(&ouvert) != inode(stat) || dates(&ouvert) != dates(stat) {
                return None;
            }
            attributs(&fd, self.base_uid, &mut noeud).ok()?;
        } else {
            noeud.extended_attributes.clone_from(liste);
        }
        noeud.content = Some(contenu.clone());
        Some(noeud)
    }

    #[inline(never)]
    fn fichier(
        &mut self,
        fd: OwnedFd,
        nom: &[u8],
        chemin: &[u8],
    ) -> Result<Box<Noeud>, CoffreError> {
        let faux = |e: Errno| illisible(chemin)(e.into());
        let (mut noeud, stat) = self.description(&fd, nom, Genre::Fichier, faux)?;
        // Même en morceaux de la plus grande taille, il en aurait trop : le
        // savoir avant de lire des téraoctets de vide.
        if noeud.size / MAX_MORCEAU as u64 * PAR_MORCEAU > self.max_arbre as u64 {
            return Err(trop(chemin, FICHIER_TROP_GROS));
        }
        // Pas plus que sa taille au départ : un journal qui grandit plus vite
        // que nous ne lisons n'aurait pas de fin.
        let mut source = File::from(fd).take(noeud.size);
        let (contenu, lus) = self.contenu(&mut source, &texte(chemin), |_| ())?;
        let apres = rustix::fs::fstat(source.get_ref()).map_err(faux)?;
        if lus != noeud.size || apres.st_size != stat.st_size || dates(&apres) != dates(&stat) {
            self.changer(chemin);
        }
        noeud.size = lus;
        noeud.content = Some(contenu);
        self.compte.fichiers += 1;
        self.compte.octets += lus;
        self.compte.occupe += place(&stat);
        Ok(noeud)
    }

    /// Découpe et dépose `source`. Rend ses morceaux et sa taille.
    fn contenu(
        &mut self,
        source: &mut dyn Read,
        nom: &str,
        mut suivre: impl FnMut(&[u8]),
    ) -> Result<(Vec<Empreinte>, u64), CoffreError> {
        let (mut morceaux, mut taille) = (Vec::new(), 0);
        let depot = &mut *self.depot;
        let max = self.max_arbre as u64 / PAR_MORCEAU;
        self.decoupe.decouper(
            &mut self.tampon,
            source,
            illisible(nom.as_bytes()),
            |morceau| {
                if morceaux.len() as u64 >= max {
                    return Err(trop(nom.as_bytes(), FICHIER_TROP_GROS));
                }
                suivre(morceau);
                taille += morceau.len() as u64;
                morceaux.push(depot.deposer(Sorte::Donnees, morceau)?);
                Ok(())
            },
        )?;
        Ok((morceaux, taille))
    }

    /// Note un fichier changé ou effacé pendant la copie.
    fn changer(&mut self, chemin: &[u8]) {
        self.changes.ajouter(texte(chemin), chemin.len());
    }

    /// Note un fichier ou un dossier qui ne sera pas dans la copie.
    fn non_copier(&mut self, chemin: &[u8], cause: &io::Error) {
        let raison = match cause.raw_os_error() {
            Some(_) => format!("lecture impossible : {cause}"),
            None => cause.to_string(),
        };
        let taille = chemin.len() + raison.len();
        let chemin = texte(chemin);
        self.non_copies.ajouter(NonCopie { chemin, raison }, taille);
    }

    /// Compte ce qu'un nœud copié a perdu en route.
    fn compter(&mut self, noeud: &Noeud, chemin: &[u8]) {
        self.compte.remplaces += noeud.remplaces;
        if noeud.coupe {
            let raison = "plus de 1 Mio d'attributs étendus : seuls les premiers sont copiés";
            self.non_copier(chemin, &io::Error::other(raison));
        }
    }
}

impl Drop for Copie<'_> {
    fn drop(&mut self) {
        // Rend le verrou, et garde l'index de ce qui est déjà envoyé. Après
        // `finir`, il n'y a plus rien à faire.
        let _ = self.depot.cloturer();
    }
}

/// Résultat d'un regard sur une entrée de dossier.
enum Regard {
    Copie(Box<Noeud>),
    /// Tube ou prise.
    Saute,
    /// Effacée.
    Efface,
    /// Remplacée pendant qu'on la regardait, ou retenue par un programme.
    Deplace(Errno),
}

impl Choisi {
    /// Range un dossier copié en entier.
    fn poser(&mut self, etapes: &[&str], noeud: Box<Noeud>) {
        let mut ici = self;
        for nom in etapes {
            ici = ici.enfants.entry((*nom).to_owned()).or_default();
        }
        ici.entier = Some(noeud);
    }
}

const DOSSIER_TROP_GROS: &str =
    "trop de fichiers dans un même dossier (environ 180 000 au plus) : les répartir ou l'exclure";
const FICHIER_TROP_GROS: &str = "fichier trop gros pour une copie (500 Go à 8 To, selon son contenu) : le découper ou l'exclure";
const AUTRE_DISQUE: &str = "un autre disque est monté ici : il n'est pas copié avec le volume";

/// Refus qui vient de nous et non du noyau : il n'a pas de numéro d'erreur.
fn trop(chemin: &[u8], raison: &'static str) -> CoffreError {
    illisible(chemin)(io::Error::other(raison))
}

/// Ouvre un dossier demandé.
fn ouvrir_demande(racine: &OwnedFd, demande: &str) -> Result<OwnedFd, CoffreError> {
    let sous = demande.split_once('/').map_or(".", |(_, sous)| sous);
    ouvrir(racine, sous, Genre::Dossier).map_err(|e| {
        if deplace(e) {
            CoffreError::DossierAbsent(demande.to_owned())
        } else if e == Errno::XDEV {
            trop(demande.as_bytes(), AUTRE_DISQUE)
        } else {
            illisible(demande.as_bytes())(e.into())
        }
    })
}

/// Vrai si un autre dossier demandé contient celui-ci : il est copié avec lui.
fn contenu_ailleurs(demande: &str, dossiers: &[String]) -> bool {
    dossiers.iter().any(|d| d != demande && dans(demande, d))
}

#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn inode(stat: &Stat) -> u64 {
    stat.st_ino as u64
}

/// Ce qu'un fichier prend sur le disque, réparti entre ses liens durs : ni les trous,
/// ni la place réservée d'avance au-delà de sa fin, que rien ne copie.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn place(stat: &Stat) -> u64 {
    let entiere = (stat.st_size as u64).next_multiple_of(4096);
    (stat.st_blocks as u64 * 512).min(entiere) / (stat.st_nlink as u64).max(1)
}

/// Date d'un dossier, ou une date impossible s'il vient de changer : une autre
/// modification dans le même pas de l'horloge ne se verrait pas.
fn date_sure(stat: &Stat) -> Date {
    let (s, n) = dates(stat)[1];
    let change = Timestamp::new(s, n).map(SystemTime::from);
    let recent = change.is_ok_and(|c| {
        SystemTime::now()
            .duration_since(c)
            .map_or(true, |age| age < PAS_DU_NOYAU)
    });
    if recent { (0, -1) } else { (s, n) }
}

pub(crate) fn vrai_nom(nom: &str) -> bool {
    !matches!(nom, "" | "." | "..") && !nom.contains(['/', '\0'])
}

/// Vrai si `chemin` est `dossier`, ou dessous.
fn dans(chemin: &str, dossier: &str) -> bool {
    let reste = chemin.strip_prefix(dossier);
    reste.is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

fn refus(chemin: &str, raison: &'static str) -> CoffreError {
    CoffreError::Chemin {
        chemin: chemin.to_owned(),
        raison,
    }
}

pub(crate) fn texte(chemin: &[u8]) -> String {
    String::from_utf8_lossy(chemin).into_owned()
}

fn illisible(chemin: &[u8]) -> impl Fn(io::Error) -> CoffreError {
    let fichier = texte(chemin);
    move |cause| CoffreError::Lecture {
        fichier: fichier.clone(),
        cause,
    }
}

/// Heure en secondes ; hors limites, elle ne protège rien : tout est relu.
fn secondes(date: SystemTime) -> i64 {
    Timestamp::try_from(date).map_or(i64::MIN, Timestamp::as_second)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::*;
    use crate::support::Memoire;

    fn origine() -> Origine {
        Origine {
            machine: "m".into(),
            service: "s".into(),
            date: SystemTime::now(),
        }
    }

    /// Effacé une fois ouvert : c'est « effacé », ni vide ni illisible.
    #[test]
    fn folder_erased_once_open_is_not_unreadable() {
        let v = std::env::temp_dir().join(format!("ruche-coffre-efface-{}", std::process::id()));
        fs::create_dir_all(&v).unwrap();
        let fd = File::open(&v).unwrap().into();
        fs::remove_dir(&v).unwrap();
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
        let r = copie.noeud_dossier(&fd, b"d", &mut b"data/d".to_vec(), None, 1);
        assert!(
            matches!(&r, Err(CoffreError::Lecture { cause, .. })
                if cause.kind() == io::ErrorKind::NotFound),
            "{r:?}"
        );
    }

    /// Une lecture n'en garderait que les premiers.
    #[test]
    fn copy_never_lists_more_folders_than_a_reading_keeps() {
        let v = std::env::temp_dir().join(format!("ruche-coffre-liste-{}", std::process::id()));
        fs::create_dir_all(v.join("a")).unwrap();
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        let mut essayer = |noms: &[&str], flux: bool| {
            let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
            copie.chemins = vec!["/x".into(); MAX_CHEMINS - 1];
            let choix = Choix {
                dossiers: noms.iter().map(|n| (*n).to_owned()).collect(),
                ..Choix::default()
            };
            let r = copie.dossier(File::open(&v).unwrap().into(), "v", &choix);
            if flux {
                return r.and_then(|()| copie.flux("f", &b"f"[..]).map(|_| ()));
            }
            r
        };
        essayer(&["v/a"], false).unwrap();
        essayer(&[], false).unwrap();
        for r in [essayer(&["v/a", "v/b"], false), essayer(&[], true)] {
            assert!(matches!(r, Err(CoffreError::Chemin { .. })), "{r:?}");
        }
        fs::remove_dir_all(&v).unwrap();
    }

    #[test]
    fn too_many_folders_to_follow_are_reported() {
        let v = std::env::temp_dir().join(format!("ruche-coffre-table-{}", std::process::id()));
        for n in 0..10 {
            fs::create_dir_all(v.join(n.to_string())).unwrap();
        }
        fs::write(v.join("9/f"), "x").unwrap();
        std::thread::sleep(PAS_DU_NOYAU * 2);
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        // Onze dossiers avec le volume, tous copiés dans les deux cas.
        for (max, alertes) in [(11, 0), (4, 1)] {
            let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
            copie.max_dossiers = max;
            let racine = File::open(&v).unwrap().into();
            copie.dossier(racine, "data", &Choix::default()).unwrap();
            let i = copie.finir().unwrap();
            assert!(i.complet && i.octets == 1, "{i:?}");
            assert_eq!(i.alertes.len(), alertes, "{i:?}");
            if let Some(a) = i.alertes.first() {
                assert!(a.contains("4 dossiers") && a.contains(": 7 n'ont"), "{a}");
            }
        }
        fs::remove_dir_all(&v).unwrap();
    }

    #[test]
    fn too_big_folder_or_file_is_left_out_alone() {
        let v = std::env::temp_dir().join(format!("ruche-coffre-gros-{}", std::process::id()));
        fs::create_dir_all(v.join("spool/file")).unwrap();
        fs::write(v.join("a cote"), "ok").unwrap();
        for n in 0..100 {
            fs::write(v.join(format!("spool/file/{n}")), "x").unwrap();
        }
        // Du vide : un morceau tous les 512 Kio.
        let creux = File::create(v.join("creux")).unwrap();
        creux.set_len(300 << 20).unwrap();
        let geant = File::create(v.join("geant")).unwrap();
        geant.set_len(8 << 40).unwrap();
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        // Assez pour tout sauf `geant`, puis trop peu pour les listes de
        // morceaux et l'arbre, puis pour les noms.
        for (max, oublies) in [
            (200_000, &["data/geant"][..]),
            (20_000, &["data/spool/file", "data/creux", "data/geant"]),
            (3000, &["data/spool/file", "data/creux", "data/geant"]),
        ] {
            let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
            copie.max_arbre = max;
            let racine = File::open(&v).unwrap().into();
            copie.dossier(racine, "data", &Choix::default()).unwrap();
            let i = copie.finir().unwrap();
            let noms: Vec<_> = i.non_copies.iter().map(|n| n.chemin.as_str()).collect();
            assert_eq!(noms, oublies, "{max}");
            let octets = if max == 200_000 { (300 << 20) + 102 } else { 2 };
            assert_eq!(i.octets, octets, "{max}");
        }
        // Le volume lui-même trop gros : il ne reste rien, c'est une erreur.
        let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
        copie.max_arbre = 600;
        let racine = File::open(v.join("spool/file")).unwrap().into();
        copie.dossier(racine, "data", &Choix::default()).unwrap();
        assert!(matches!(copie.finir(), Err(CoffreError::Vide)));
        fs::remove_dir_all(&v).unwrap();
    }
}
