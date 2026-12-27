//! Copier les dossiers d'un service et des flux dans un dépôt.
//!
//! Le service tourne peut-être pendant la copie : un fichier peut grandir,
//! disparaître ou devenir un lien à tout moment. Ce qui change est signalé ; ce
//! qui ne se lit pas arrête la copie. L'instantané s'écrit en dernier : sans
//! lui, il n'y a pas de copie.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::time::SystemTime;

use jiff::Timestamp;
use rustix::fs::{FileType, Stat};
use rustix::io::Errno;

use crate::arbre::{Ecriture, Genre, Lecture, Noeud, citer, date};
use crate::decoupe::Decoupe;
use crate::instantane::Interne;
use crate::source::{attributs, dates, deplace, infos, lister, noeud, ouvrir, type_de};
use crate::{CoffreError, Depot, Empreinte, Instantane, MAX_ARBRE, Sorte};

/// Dossiers l'un dans l'autre, au plus : chacun garde un fichier ouvert et de
/// la pile : moins de 4 Kio par niveau. D'où les nœuds rangés à part (`Box`) et
/// les fonctions que le compilateur ne doit pas fondre dans `arbre`.
const PROFONDEUR: usize = 256;
/// Un fichier remplacé entre deux regards est regardé de nouveau, pas sans fin.
const ESSAIS: usize = 5;
/// Un ancien arbre plus gros que cela n'est pas gardé pendant qu'on descend
/// dans les sous-dossiers : il est relu ensuite.
const LOURD: usize = 1 << 20;
/// Place des noms de fichiers changés dans l'instantané.
const MAX_CHANGES: usize = 256 << 10;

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
    /// Copie précédente : nom, arbre, et heure en secondes.
    parent: Option<(Empreinte, Empreinte, i64)>,
    /// Volumes et flux déjà copiés.
    racine: BTreeMap<String, Box<Noeud>>,
    chemins: Vec<String>,
    exclus: Vec<String>,
    base_uid: u32,
    /// Compteurs de l'instantané, et `ajoutes` du dépôt au départ.
    fichiers: u64,
    flux: u64,
    octets: u64,
    ajoutes: u64,
    sautes: u64,
    changes: u64,
    changes_pendant: Vec<String>,
    place_changes: usize,
    /// Octets gardés par les dossiers ouverts, du volume au dossier courant.
    retenus: usize,
    max_arbre: usize,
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

/// Dossiers demandés dans un volume : copiés en entier, ou seulement traversés.
#[derive(Default)]
struct Choisi {
    entier: Option<Box<Noeud>>,
    enfants: BTreeMap<String, Choisi>,
}

impl<'d> Copie<'d> {
    /// Commence une copie : pose le verrou du dépôt et retrouve la copie
    /// précédente du service.
    pub fn commencer(depot: &'d mut Depot, origine: Origine) -> Result<Copie<'d>, CoffreError> {
        // D'abord le verrou : ce qu'on lit ensuite ne sera pas effacé.
        depot.verrouiller()?;
        let parent = depot
            .precedent(&origine.machine, &origine.service)?
            .map(|(i, arbre)| (i.id, arbre, secondes(i.date)));
        Ok(Copie {
            decoupe: Decoupe::new(depot.polynome()),
            ajoutes: depot.ajoutes(),
            depot,
            origine,
            tampon: Vec::new(),
            parent,
            racine: BTreeMap::new(),
            chemins: Vec::new(),
            exclus: Vec::new(),
            base_uid: 0,
            fichiers: 0,
            flux: 0,
            octets: 0,
            sautes: 0,
            changes: 0,
            changes_pendant: Vec::new(),
            place_changes: MAX_CHANGES,
            retenus: 0,
            max_arbre: MAX_ARBRE,
            ratee: false,
        })
    }

    /// Copie un volume, ouvert à `racine`, sous le nom `nom`. Après une erreur,
    /// la copie entière est perdue.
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
    /// Le verrou du dépôt n'est prolongé qu'entre deux morceaux : un flux muet
    /// pendant 30 minutes fait échouer la copie.
    pub fn flux(&mut self, nom: &str, mut source: impl Read) -> Result<Empreinte, CoffreError> {
        self.etape(|c| {
            c.nom_libre(nom)?;
            let mut somme = ring::digest::Context::new(&ring::digest::SHA256);
            let (contenu, size) = c.contenu(&mut source, nom, |m| somme.update(m))?;
            let heure = Timestamp::try_from(c.origine.date)
                .map(|t| date(t.as_second(), t.subsec_nanosecond()))
                .map_err(|_| CoffreError::Interne("horloge de la machine hors limites"))?;
            c.flux += 1;
            c.octets += size;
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
            if c.fichiers == 0 && c.flux == 0 {
                return Err(CoffreError::Vide);
            }
            let mut arbre = Ecriture::new();
            for noeud in std::mem::take(&mut c.racine).into_values() {
                arbre.ajouter(&noeud.json()?);
            }
            let arbre = c.poser_arbre(arbre, "/")?;
            let instantane = Instantane {
                id: arbre,
                machine: std::mem::take(&mut c.origine.machine),
                service: std::mem::take(&mut c.origine.service),
                date: c.origine.date,
                chemins: std::mem::take(&mut c.chemins),
                octets: c.octets,
                nouveaux: c.depot.ajoutes() - c.ajoutes,
                sautes: c.sautes,
                changes: c.changes,
                changes_pendant: std::mem::take(&mut c.changes_pendant),
            };
            let interne = Interne {
                parent: c.parent.map(|(id, ..)| id),
                arbre,
                exclus: std::mem::take(&mut c.exclus),
                fichiers: c.fichiers + c.flux,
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
        let exclus_avant = self.exclus.len();
        self.exclus.extend(exclus);
        let mut choisi = Choisi::default();
        for demande in &dossiers {
            if self.exclus[exclus_avant..].iter().any(|e| dans(demande, e)) {
                return Err(refus(demande, "ce dossier est à la fois demandé et exclu"));
            }
            let etapes: Vec<&str> = demande.split('/').skip(1).collect();
            let sous = if etapes.is_empty() {
                ".".to_owned()
            } else {
                etapes.join("/")
            };
            let fd = ouvrir(racine, &*sous, Genre::Dossier).map_err(|e| {
                if deplace(e) {
                    CoffreError::DossierAbsent(demande.clone())
                } else {
                    illisible(demande.as_bytes())(e.into())
                }
            })?;
            // Demandé aussi par un dossier qui le contient : copié avec lui.
            if dossiers.iter().any(|d| d != demande && dans(demande, d)) {
                continue;
            }
            let ancien = self.ancien_arbre(demande)?;
            let dernier = demande.rsplit('/').next().unwrap_or(nom);
            let mut chemin = demande.clone().into_bytes();
            let noeud = self.noeud_dossier(&fd, dernier.as_bytes(), &mut chemin, ancien, 1)?;
            choisi.poser(&etapes, noeud);
        }
        let noeud = self.assembler(racine, nom, nom, choisi)?;
        self.racine.insert(nom.to_owned(), noeud);
        self.chemins
            .extend(dossiers.iter().map(|d| format!("/{d}")));
        Ok(())
    }

    /// Arbre du dossier `chemin` dans la copie précédente, s'il y était.
    fn ancien_arbre(&mut self, chemin: &str) -> Result<Option<Empreinte>, CoffreError> {
        let mut arbre = self.parent.map(|(_, arbre, _)| arbre);
        for nom in chemin.split('/') {
            let lu = self.lecture(arbre)?;
            let noeud = lu.and_then(|mut l| l.chercher(nom.as_bytes()));
            arbre = noeud.and_then(|n| n.subtree);
        }
        Ok(arbre)
    }

    /// Ouvre un ancien arbre. S'il n'est plus dans le dépôt, on relit tout :
    /// cela le répare. Abîmé, c'est une erreur : le même arbre, redéposé, ne
    /// serait pas réécrit.
    #[inline(never)]
    fn lecture(&self, arbre: Option<Empreinte>) -> Result<Option<Lecture>, CoffreError> {
        let Some(id) = arbre else { return Ok(None) };
        match self.depot.prendre(&id) {
            Err(CoffreError::Inconnu(_)) => Ok(None),
            lu => Ok(Some(Lecture::new(lu?))),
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
        noeud.subtree = Some(self.poser_arbre(arbre, chemin)?);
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
        noeud.extended_attributes = attributs(fd, self.base_uid).map_err(illisible)?;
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
        let mut noeud = self.description(fd, nom, Genre::Dossier, illisible)?.0;
        noeud.subtree = Some(self.arbre(fd, chemin, ancien, niveau)?);
        Ok(noeud)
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
            return Err(CoffreError::TropProfond(texte(chemin)));
        }
        let retenus = self.retenus;
        let mut noms = lister(dossier).map_err(|e| illisible(chemin)(e.into()))?;
        noms.retain(|(nom, _)| !self.exclu(chemin, nom));
        self.retenir(noms.iter().map(|n| 48 + n.0.count_bytes()).sum(), chemin)?;
        let mut avant = self.lecture(ancien)?;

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
            let json = match faits.next_if(|f| f.0 == i) {
                Some((_, json)) => json,
                None => {
                    let noeud = avant.as_mut().and_then(|a| a.chercher(nom.to_bytes()));
                    self.entree(dossier, nom, chemin, noeud, niveau)?
                }
            };
            if let Some(json) = json {
                arbre.ajouter(&json);
            }
            if arbre.taille() > self.max_arbre {
                return Err(CoffreError::DossierTropGros(texte(chemin)));
            }
        }
        drop((avant, noms));
        self.retenus = retenus;
        self.poser_arbre(arbre, &texte(chemin))
    }

    #[inline(never)]
    fn poser_arbre(&mut self, arbre: Ecriture, chemin: &str) -> Result<Empreinte, CoffreError> {
        if arbre.taille() > self.max_arbre {
            return Err(CoffreError::DossierTropGros(chemin.to_owned()));
        }
        self.depot.deposer(Sorte::Arbre, &arbre.finir())
    }

    /// Compte ce que les dossiers ouverts gardent en mémoire. Ensemble, ils
    /// n'ont pas droit à plus qu'un seul arbre.
    fn retenir(&mut self, octets: usize, chemin: &[u8]) -> Result<(), CoffreError> {
        self.retenus += octets;
        if self.retenus > self.max_arbre {
            return Err(CoffreError::DossierTropGros(texte(chemin)));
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
        // Des heures sans rien de neuf à déposer ne doivent pas périmer le
        // verrou.
        self.depot.verrouiller()?;
        let avant = chemin.len();
        chemin.push(b'/');
        chemin.extend_from_slice(nom.to_bytes());
        let mut noeud = Ok(None);
        for _ in 0..ESSAIS {
            match self.regarder(dossier, nom, chemin, ancien.as_deref(), niveau) {
                Ok(Regard::Deplace) => noeud = Ok(None),
                Ok(Regard::Saute) => {
                    self.sautes += 1;
                    chemin.truncate(avant);
                    return Ok(None);
                }
                Ok(Regard::Copie(n)) => {
                    chemin.truncate(avant);
                    return n.json().map(Some);
                }
                Err(e) => {
                    noeud = Err(e);
                    break;
                }
            }
        }
        if noeud.is_ok() {
            // Effacé, ou remplacé sans arrêt.
            self.changer(chemin);
        }
        chemin.truncate(avant);
        noeud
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
                    Err(e) if deplace(e) => return Ok(Regard::Deplace),
                    Err(e) => return Err(illisible(chemin)(e.into())),
                }
            };
        }
        let stat = suivre!(infos(dossier, nom));
        let octets = nom.to_bytes();
        let genre = match type_de(&stat) {
            FileType::RegularFile => {
                if let Some(noeud) = self.inchange(octets, &stat, ancien) {
                    self.fichiers += 1;
                    self.octets += noeud.size;
                    return Ok(Regard::Copie(noeud));
                }
                let fd = suivre!(ouvrir(dossier, nom, Genre::Fichier));
                // Regardé une seconde fois, une fois ouvert.
                if type_de(&suivre!(rustix::fs::fstat(&fd))) != FileType::RegularFile {
                    return Ok(Regard::Deplace);
                }
                return self.fichier(fd, octets, chemin).map(Regard::Copie);
            }
            FileType::Directory => {
                let fd = suivre!(ouvrir(dossier, nom, Genre::Dossier));
                let ancien = ancien.and_then(|n| n.subtree);
                let noeud = self.noeud_dossier(&fd, octets, chemin, ancien, niveau + 1)?;
                return Ok(Regard::Copie(noeud));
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
                Err(Errno::INVAL) => return Ok(Regard::Deplace),
                autre => suivre!(autre),
            };
            noeud.viser(cible.to_bytes());
        }
        Ok(Regard::Copie(noeud))
    }

    /// Nœud d'un fichier que la copie précédente a déjà, à l'identique : même
    /// taille, mêmes dates, même inode. `ctime` change aussi avec les droits,
    /// le propriétaire et les attributs : ces derniers se reprennent donc.
    #[inline(never)]
    fn inchange(&self, nom: &[u8], stat: &Stat, ancien: Option<&Noeud>) -> Option<Box<Noeud>> {
        let (ancien, (.., copie)) = (ancien?, self.parent?);
        let mut noeud = noeud(nom, Genre::Fichier, stat, self.base_uid);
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
        noeud.content = Some(contenu.clone());
        noeud
            .extended_attributes
            .clone_from(&ancien.extended_attributes);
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
        self.fichiers += 1;
        self.octets += lus;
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
        self.decoupe.decouper(
            &mut self.tampon,
            source,
            illisible(nom.as_bytes()),
            |morceau| {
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
        self.changes += 1;
        if let Some(reste) = self.place_changes.checked_sub(chemin.len()) {
            self.place_changes = reste;
            self.changes_pendant.push(texte(chemin));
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
    /// Effacée ou remplacée pendant qu'on la regardait.
    Deplace,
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

fn vrai_nom(nom: &str) -> bool {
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

fn texte(chemin: &[u8]) -> String {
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

    #[test]
    fn too_many_files_name_the_folder() {
        let v = std::env::temp_dir().join(format!("ruche-coffre-gros-{}", std::process::id()));
        fs::create_dir_all(v.join("spool/file")).unwrap();
        for n in 0..100 {
            fs::write(v.join(format!("spool/file/{n}")), "x").unwrap();
        }
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        // Assez pour tout, puis trop peu pour l'arbre, puis pour les noms.
        for (max, reussit) in [(100_000, true), (20_000, false), (1000, false)] {
            let origine = Origine {
                machine: "m".into(),
                service: "s".into(),
                date: SystemTime::now(),
            };
            let mut copie = Copie::commencer(&mut depot, origine).unwrap();
            copie.max_arbre = max;
            let racine = File::open(&v).unwrap().into();
            match copie.dossier(racine, "data", &Choix::default()) {
                Ok(()) => assert!(reussit, "{max}"),
                Err(CoffreError::DossierTropGros(d)) => {
                    assert!(!reussit && d == "data/spool/file", "{max} : {d}");
                }
                autre => panic!("{max} : {autre:?}"),
            }
        }
        fs::remove_dir_all(&v).unwrap();
    }
}
