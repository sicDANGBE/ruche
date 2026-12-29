//! Rendre les fichiers d'une copie, relire un flux, vérifier une copie.
//!
//! Le dépôt a pu être abîmé, ou fabriqué par quelqu'un qui en a la clé. Ce qui
//! ne peut pas être rendu est nommé et le reste revient ; rien ne s'écrit hors
//! du dossier donné, ni par-dessus un fichier.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::os::fd::OwnedFd;

use rustix::io::Errno;

use crate::arbre::{Genre, Lecture, Noeud, nom_lu};
use crate::cible::{self, Plage, nom_permis};
use crate::ecrire::{Noms, texte, vrai_nom};
use crate::instantane::MAX_CHEMINS;
use crate::lecteur::Lecteur;
use crate::{CoffreError, Depot, Empreinte, Instantane, MAX_ARBRE, NonCopie, Sorte};

mod suite;

pub use suite::{Debut, Progres};
use suite::{Partage, Refus};

/// Dossiers l'un dans l'autre, au plus : chacun garde un fichier ouvert. Nos
/// copies en ont 256, plus ceux qui mènent à un dossier demandé.
const PROFONDEUR: usize = 512;
/// Descriptions de sous-dossiers en attente, du volume au dossier courant. Une
/// de nos copies n'en a jamais plus de 64 Mio, voir `Copie::retenir`.
const MAX_ATTENTE: usize = MAX_ARBRE / 2 * 3;
/// Place pour retrouver les fichiers à plusieurs noms : environ 100 000.
const PLACE_LIENS: usize = 32 << 20;
/// Ce qu'un tel fichier y prend en plus de son chemin.
const PAR_LIEN: usize = 180;

/// Plus long nom de fichier, pour le noyau.
const MAX_NOM: usize = 255;
/// Entrées regardées pour estimer un total, au plus.
const MAX_MESURE: usize = 5_000_000;

/// Ce qu'une restauration a rendu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendu {
    /// Fichiers rendus. Un fichier à plusieurs noms compte pour chacun.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
    /// Ce qui manque, dossiers entiers compris, et ce qui est revenu sans un
    /// de ses attributs : la raison le dit. Les premiers seulement s'il y en a
    /// trop.
    pub manquants: Vec<NonCopie>,
    /// Leur vrai nombre. Zéro : tout est revenu.
    pub manquants_total: u64,
    /// La lecture s'est faite sans verrou, au moins en partie : disque où rien
    /// ne s'écrit, dépôt réservé par un autre, verrou abîmé. À signaler.
    pub sans_verrou: bool,
}

impl Depot {
    /// Rend `chemin` d'une copie dans le dossier `vers`.
    ///
    /// `chemin` s'écrit comme dans `Instantane::chemins`, avec ou sans `/`
    /// devant. Si c'est un dossier, son contenu va directement dans `vers`, qui
    /// prend ses droits, son propriétaire et sa date ; si c'est un fichier, il
    /// y revient sous son nom. `/` rend toute la copie, un dossier par volume.
    /// Les dossiers demandés à la copie reviennent l'un après l'autre, dans le
    /// même ordre.
    ///
    /// `uid` donne le propriétaire à écrire pour chaque identifiant de
    /// l'instance, de 0 à 65535.
    ///
    /// `suivi(fait, total)` compte en octets. Il est appelé pour chaque
    /// morceau et chaque entrée : à espacer avant de l'afficher. S'il rend
    /// `Break`, tout s'arrête avec `Annule` ; ce qui est déjà rendu reste là.
    /// Pour une partie de copie, le total se calcule d'abord et grandit
    /// pendant ce temps ; au-delà de 5 millions d'entrées, il est trop petit.
    ///
    /// Un fichier déjà présent n'est pas touché, et compte parmi les
    /// manquants. Une erreur veut dire que la restauration s'est arrêtée en
    /// route : disque plein, par exemple.
    pub fn rendre(
        &self,
        id: &str,
        chemin: &str,
        vers: OwnedFd,
        uid: &dyn Fn(u32) -> u32,
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<Rendu, CoffreError> {
        let etapes = etapes(chemin)?;
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, arbre) = self.instantane(id)?;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .ok_or_else(|| absent(chemin))?;
        let mut avance = Avance::new(suivi);
        let entiere = demandes(&instantane, &etapes).count() == instantane.chemins.len()
            && instantane.chemins.len() < MAX_CHEMINS
            && instantane.octets > 0;
        if entiere {
            avance.total = instantane.octets;
        } else {
            mesurer(&mut lecteur, &noeud, &mut avance, MAX_MESURE)?;
        }
        let mut r = Restauration {
            lecteur,
            racine: vers,
            // Un fichier seul garde son nom ; un dossier donne le sien à `vers`.
            prefixe: 0,
            plage: Plage(uid),
            avance,
            fichiers: 0,
            octets: 0,
            manquants: Noms::new(),
            liens: Liens::default(),
            attente: 0,
            faits: BTreeMap::new(),
            partage: None,
            refus: None,
        };
        let mut chemin = etapes.join("/").into_bytes();
        if noeud.genre == Genre::Dossier {
            r.prefixe = chemin.len();
            r.volume(&noeud, &etapes, &instantane, &mut chemin)?;
        } else {
            let parent = etapes.split_last().map_or(&[][..], |(_, p)| p);
            chemin = parent.join("/").into_bytes();
            r.prefixe = chemin.len();
            let racine = r.racine.try_clone().map_err(refuse(&chemin))?;
            r.entree(&racine, &noeud, &mut chemin, 1)?;
        }
        // Rendu veut dire sur le disque, même après une coupure de courant.
        rustix::fs::syncfs(&r.racine).map_err(|e| refuse(&chemin)(e.into()))?;
        r.avance.finir()?;
        Ok(Rendu {
            fichiers: r.fichiers,
            octets: r.octets,
            manquants_total: r.manquants.total,
            manquants: r.manquants.noms,
            sans_verrou: r.lecteur.sans_verrou(),
        })
    }

    /// Écrit dans `vers` le contenu du flux ou du fichier `nom` d'une copie, et
    /// rend son empreinte, la même que `Copie::flux`. Après une erreur, ce qui
    /// est déjà écrit n'est qu'un début : ne pas s'en servir.
    pub fn flux(
        &self,
        id: &str,
        nom: &str,
        vers: &mut dyn Write,
    ) -> Result<Empreinte, CoffreError> {
        let etapes = etapes(nom)?;
        let mut lecteur = Lecteur::new(self)?;
        let arbre = self.instantane(id)?.1;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .filter(|n| n.genre == Genre::Fichier)
            .ok_or_else(|| absent(nom))?;
        let mut somme = ring::digest::Context::new(&ring::digest::SHA256);
        let mut taille = 0;
        for morceau in noeud.content.iter().flatten() {
            lecteur.tenir();
            let octets = lecteur.morceau(morceau).map_err(dans(nom.as_bytes()))?;
            somme.update(octets);
            taille += octets.len() as u64;
            vers.write_all(octets).map_err(refuse(nom.as_bytes()))?;
        }
        if taille != noeud.size {
            return Err(CoffreError::Altere(nom.to_owned()));
        }
        vers.flush().map_err(refuse(nom.as_bytes()))?;
        let mut octets = [0; 32];
        octets.copy_from_slice(somme.finish().as_ref());
        Ok(Empreinte(octets))
    }

    /// Relit et contrôle tout ce qu'il faut pour rendre une copie, sans rien
    /// écrire. L'erreur nomme la première entrée qui ne reviendrait pas, ou
    /// pas entière. Un morceau ou un dossier répété n'est relu qu'une fois.
    ///
    /// `suivi` est celui de `rendre`. Un dossier répété ne le fait pas avancer.
    pub fn verifier(
        &self,
        id: &str,
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<(), CoffreError> {
        let lecteur = Lecteur::new(self)?;
        let (instantane, arbre) = self.instantane(id)?;
        let mut avance = Avance::new(suivi);
        avance.total = instantane.octets;
        let mut v = Verification {
            lecteur,
            avance,
            vus: Vus::default(),
            hauteurs: Vec::new(),
            attente: 0,
        };
        v.contenu(Some(arbre), &mut Vec::new(), 1)?;
        v.avance.finir()
    }

    /// Vrai si la dernière lecture s'est faite sans verrou, au moins en partie :
    /// disque où rien ne s'écrit, dépôt réservé par un autre, verrou abîmé.
    pub fn lu_sans_verrou(&self) -> bool {
        self.sans_verrou.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Où en est une longue lecture, et si l'appelant veut l'arrêter.
struct Avance<'a> {
    suivi: &'a mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    /// Octets des fichiers passés, rendus ou non.
    fait: u64,
    total: u64,
}

impl<'a> Avance<'a> {
    fn new(suivi: &'a mut dyn FnMut(u64, u64) -> ControlFlow<()>) -> Self {
        Avance {
            suivi,
            fait: 0,
            total: 0,
        }
    }

    /// Dit où l'on en est, avec `en_cours` octets du fichier courant.
    fn dire(&mut self, en_cours: u64) -> Result<(), CoffreError> {
        let fait = self.fait.saturating_add(en_cours).min(self.total);
        match (self.suivi)(fait, self.total) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => Err(CoffreError::Annule),
        }
    }

    /// Une entrée est passée. Un dossier n'a pas de taille à lui.
    fn passer(&mut self, noeud: &Noeud) -> Result<(), CoffreError> {
        if noeud.genre != Genre::Dossier {
            self.fait = self.fait.saturating_add(noeud.size);
        }
        self.dire(0)
    }

    fn finir(&mut self) -> Result<(), CoffreError> {
        self.fait = self.total;
        self.dire(0)
    }
}

/// Vérification en cours : la même descente que `Restauration`.
struct Verification<'a> {
    lecteur: Lecteur<'a>,
    avance: Avance<'a>,
    vus: Vus,
    /// Pour chaque arbre contrôlé, par son rang : un de plus que le nombre de
    /// dossiers l'un dans l'autre qu'il contient. Zéro : pas encore vu.
    hauteurs: Vec<u16>,
    attente: usize,
}

impl Verification<'_> {
    /// Contrôle ce que contient un dossier, et rend sa hauteur.
    fn contenu(
        &mut self,
        arbre: Option<Empreinte>,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<usize, CoffreError> {
        let rang = arbre.and_then(|a| self.lecteur.rang(&a, Sorte::Arbre));
        let rang = rang.map(|(rang, _)| rang);
        let connue = rang.and_then(|r| self.hauteurs.get(r).copied());
        if let Some(h) = connue.and_then(|h| h.checked_sub(1)) {
            // Contrôlé ailleurs, peut-être moins profond qu'ici.
            if h > 0 && niveau + usize::from(h) > PROFONDEUR {
                return Err(irrecuperable(chemin, TROP_PROFOND));
            }
            return Ok(h.into());
        }
        let attente = self.attente;
        let mut hauteur = 0;
        for json in self.fichiers(arbre, chemin)? {
            let Ok(noeud) = serde_json::from_slice::<Box<Noeud>>(&json) else {
                continue;
            };
            drop(json);
            let avant = chemin.len();
            ajouter(chemin, &nom_lu(&noeud.name).unwrap_or_default());
            if niveau >= PROFONDEUR {
                return Err(irrecuperable(chemin, TROP_PROFOND));
            }
            self.avance.dire(0)?;
            hauteur = hauteur.max(1 + self.contenu(noeud.subtree, chemin, niveau + 1)?);
            chemin.truncate(avant);
        }
        self.attente = attente;
        if let Some(rang) = rang {
            if self.hauteurs.len() <= rang {
                self.hauteurs.resize(rang + 1, 0);
            }
            self.hauteurs[rang] = hauteur as u16 + 1;
        }
        Ok(hauteur)
    }

    /// Contrôle les entrées d'un dossier, et rend ses sous-dossiers.
    #[inline(never)]
    fn fichiers(
        &mut self,
        arbre: Option<Empreinte>,
        chemin: &mut Vec<u8>,
    ) -> Result<Vec<Box<[u8]>>, CoffreError> {
        let mut lecture = self.lecteur.arbre(arbre).map_err(dans(chemin))?;
        let mut sous_dossiers = Vec::new();
        let mut precedent: Option<Vec<u8>> = None;
        while let Some(noeud) = lecture
            .suivant()
            .map_err(|_| irrecuperable(chemin, "description abîmée"))?
        {
            self.lecteur.tenir();
            let nom = nom_lu(&noeud.name).filter(|n| nom_permis(n));
            let avant = chemin.len();
            ajouter(chemin, nom.as_deref().unwrap_or(noeud.name.as_bytes()));
            let nom = nom.ok_or_else(|| irrecuperable(chemin, NOM_INTERDIT))?;
            let ordre = precedent.as_ref().map(|p| p.cmp(&nom));
            let defaut = match ordre {
                Some(Ordering::Equal) => Some("deux entrées de ce nom"),
                // Rien ne prouve plus qu'il n'y a pas de doublon.
                Some(Ordering::Greater) => Some("noms en désordre dans son dossier"),
                _ if nom.len() > MAX_NOM => Some("nom de plus de 255 octets"),
                _ => cible::defaut(&noeud),
            };
            if let Some(defaut) = defaut {
                return Err(irrecuperable(chemin, defaut));
            }
            match noeud.genre {
                Genre::Dossier => {
                    let json = lecture.dernier();
                    self.attente += json.len();
                    if self.attente > MAX_ATTENTE {
                        return Err(irrecuperable(chemin, "trop de sous-dossiers"));
                    }
                    sous_dossiers.push(json.into());
                }
                Genre::Fichier => self.relire(&noeud, chemin)?,
                _ => {}
            }
            self.avance.passer(&noeud)?;
            chemin.truncate(avant);
            precedent = Some(nom);
        }
        Ok(sous_dossiers)
    }

    /// Contrôle le contenu d'un fichier.
    fn relire(&mut self, noeud: &Noeud, chemin: &[u8]) -> Result<(), CoffreError> {
        let mut taille = 0u64;
        for id in noeud.content.iter().flatten() {
            taille += match self.lecteur.rang(id, Sorte::Donnees) {
                Some((rang, clair)) if self.vus.deja(rang) => clair,
                rang => {
                    let lu = self.lecteur.morceau(id).map_err(dans(chemin))?.len();
                    if let Some((rang, _)) = rang {
                        self.vus.noter(rang);
                    }
                    lu as u64
                }
            };
            self.avance.dire(taille)?;
        }
        if taille != noeud.size {
            return Err(irrecuperable(chemin, TAILLE_FAUSSE));
        }
        Ok(())
    }
}

/// Morceaux déjà contrôlés, un bit pour chacun : 190 Kio à 1,5 million.
#[derive(Default)]
pub(crate) struct Vus(Vec<u64>);

impl Vus {
    pub(crate) fn deja(&self, rang: usize) -> bool {
        self.0
            .get(rang / 64)
            .is_some_and(|m| m >> (rang % 64) & 1 == 1)
    }

    pub(crate) fn noter(&mut self, rang: usize) {
        if self.0.len() <= rang / 64 {
            self.0.resize(rang / 64 + 1, 0);
        }
        self.0[rang / 64] |= 1 << (rang % 64);
    }
}

/// Calcule le total de `avance`. Un dossier illisible ne compte pas : il
/// manquera. Après `max` entrées, ou trop de dossiers en attente, le total
/// reste ce qu'il est.
fn mesurer(
    lecteur: &mut Lecteur<'_>,
    noeud: &Noeud,
    avance: &mut Avance<'_>,
    max: usize,
) -> Result<(), CoffreError> {
    if noeud.genre != Genre::Dossier {
        avance.total = noeud.size;
        return Ok(());
    }
    let mut entrees = 0;
    let mut pile = vec![(noeud.subtree, 1)];
    while let Some((arbre, niveau)) = pile.pop() {
        avance.dire(0)?;
        let Ok(mut lecture) = lecteur.arbre(arbre) else {
            continue;
        };
        while let Ok(Some(noeud)) = lecture.suivant() {
            entrees += 1;
            if entrees > max || size_of_val(&pile[..]) > MAX_ATTENTE {
                return Ok(());
            }
            if noeud.genre != Genre::Dossier {
                avance.total = avance.total.saturating_add(noeud.size);
            } else if niveau < PROFONDEUR {
                pile.push((noeud.subtree, niveau + 1));
            }
        }
    }
    Ok(())
}

/// Dossiers et flux demandés à la copie sous `etapes`, ou là, dans leur ordre.
/// Un nom interdit n'est qu'un chemin de moins.
fn demandes<'a>(copie: &'a Instantane, etapes: &[&str]) -> impl Iterator<Item = &'a str> {
    let ici = etapes.join("/");
    copie.chemins.iter().filter_map(move |c| {
        let c = c.strip_prefix('/').unwrap_or(c);
        let sous = match &*ici {
            "" => c,
            ici if c == ici => return Some(""),
            ici => c.strip_prefix(ici)?.strip_prefix('/')?,
        };
        sous.split('/').all(vrai_nom).then_some(sous)
    })
}

/// Ce qui empêche de rendre une entrée.
enum Echec {
    /// Elle seule : la restauration continue.
    Ici(String),
    /// Toutes les suivantes auraient le même sort.
    Partout(CoffreError),
}

impl From<CoffreError> for Echec {
    fn from(e: CoffreError) -> Self {
        match e {
            CoffreError::Interrompu | CoffreError::Annule | CoffreError::Ecriture { .. } => {
                Echec::Partout(e)
            }
            e => Echec::Ici(e.to_string()),
        }
    }
}

/// Range un refus du disque où l'on restaure.
fn echec(chemin: &[u8]) -> impl Fn(io::Error) -> Echec {
    move |cause| match cause.raw_os_error().map(Errno::from_raw_os_error) {
        Some(Errno::EXIST) => Echec::Ici(DEJA_LA.to_owned()),
        Some(
            Errno::NOSPC
            | Errno::DQUOT
            | Errno::IO
            | Errno::ROFS
            | Errno::NOMEM
            | Errno::MFILE
            | Errno::NFILE,
        ) => Echec::Partout(refuse(chemin)(cause)),
        _ => Echec::Ici(format!("écriture impossible : {cause}")),
    }
}

const DEJA_LA: &str = "il y a déjà quelque chose à ce nom : rien n'y a été touché";
const NOM_INTERDIT: &str = "nom interdit : il sortirait de son dossier";
const TROP_PROFOND: &str = "plus de 512 dossiers l'un dans l'autre";
const TAILLE_FAUSSE: &str = "le contenu n'a pas la taille annoncée";

struct Restauration<'a> {
    lecteur: Lecteur<'a>,
    racine: OwnedFd,
    /// Début d'un chemin qui mène à `racine`.
    prefixe: usize,
    plage: Plage<'a>,
    avance: Avance<'a>,
    fichiers: u64,
    octets: u64,
    manquants: Noms<NonCopie>,
    liens: Liens,
    /// Octets des sous-dossiers en attente.
    attente: usize,
    /// Dossiers demandés déjà rendus, avant leur parent. Vrai une fois revus
    /// dans celui-ci : au suivant du même nom, c'est un doublon.
    faits: BTreeMap<Vec<u8>, bool>,
    /// Ne rendre qu'une partie des fichiers, le reste viendra après.
    partage: Option<Partage<'a>>,
    /// Pour qui sait attendre : un support qui ne répond pas arrête tout, au
    /// lieu de faire manquer un fichier.
    refus: Option<Refus>,
}

impl Restauration<'_> {
    /// Rend un dossier de la copie dans `racine`.
    fn volume(
        &mut self,
        noeud: &Noeud,
        etapes: &[&str],
        instantane: &Instantane,
        chemin: &mut Vec<u8>,
    ) -> Result<(), CoffreError> {
        // Le reste, ce sont les dossiers qui y mènent.
        let mut vues = HashSet::new();
        let demandes: Vec<&str> = demandes(instantane, etapes)
            .filter(|d| !d.is_empty() && vues.insert(*d))
            .collect();
        if demandes.len() > 1 {
            for demande in demandes {
                self.demande(noeud, demande, &mut chemin.clone())?;
            }
        }
        let lecture = self.lecteur.arbre(noeud.subtree).map_err(dans(chemin))?;
        let racine = self.racine.try_clone().map_err(refuse(chemin))?;
        self.contenu(&racine, lecture, chemin, 1)?;
        if !etapes.is_empty() {
            let fini = self.plage.finir(&racine, noeud).map_err(echec(chemin));
            self.noter(fini, chemin)?;
        }
        Ok(())
    }

    /// Rend un dossier demandé, en créant ceux qui y mènent. Ces derniers
    /// auront leurs droits à la fin. Ce qui ne va pas en chemin se verra, et
    /// sera nommé, à ce moment-là.
    fn demande(
        &mut self,
        depart: &Noeud,
        demande: &str,
        chemin: &mut Vec<u8>,
    ) -> Result<(), CoffreError> {
        let mut arbre = depart.subtree;
        let mut ici = self.racine.try_clone().map_err(refuse(chemin))?;
        let etapes: Vec<&str> = demande.split('/').collect();
        for (i, nom) in etapes.iter().enumerate() {
            self.avance.dire(0)?;
            let lu = self.lecteur.arbre(arbre).ok();
            let Some(noeud) = lu.and_then(|mut l| l.chercher(nom.as_bytes())) else {
                return Ok(());
            };
            let enfant = joindre(chemin, nom.as_bytes());
            // Demandé deux fois, ou rendu avec un dossier qui le contient.
            if self.faits.contains_key(&enfant) {
                return Ok(());
            }
            if i + 1 == etapes.len() {
                self.entree(&ici, &noeud, chemin, i + 1)?;
                self.faits.insert(enfant, false);
                return Ok(());
            }
            if noeud.genre != Genre::Dossier {
                return Ok(());
            }
            match cible::dossier(&ici, nom.as_bytes()) {
                Ok(fd) => ici = fd,
                Err(_) => return Ok(()),
            }
            (*chemin, arbre) = (enfant, noeud.subtree);
        }
        Ok(())
    }

    /// Rend ce que décrit un arbre dans `dossier`. Les fichiers d'abord : dans
    /// la descente, il ne reste de cet arbre que ses sous-dossiers.
    fn contenu(
        &mut self,
        dossier: &OwnedFd,
        mut lecture: Lecture,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let attente = self.attente;
        let mut sous_dossiers: Vec<Box<[u8]>> = Vec::new();
        loop {
            match lecture.suivant() {
                Ok(None) => break,
                Err(_) => {
                    self.manquer(chemin, "description abîmée : la suite du dossier manque");
                    break;
                }
                Ok(Some(noeud)) if noeud.genre == Genre::Dossier => {
                    let json = lecture.dernier();
                    if self.attente + json.len() > MAX_ATTENTE {
                        self.manquer(chemin, "trop de sous-dossiers : la suite manque");
                        break;
                    }
                    self.attente += json.len();
                    sous_dossiers.push(json.into());
                }
                Ok(Some(noeud)) => self.entree(dossier, &noeud, chemin, niveau)?,
            }
        }
        drop(lecture);
        for json in sous_dossiers {
            if let Ok(noeud) = serde_json::from_slice::<Box<Noeud>>(&json) {
                drop(json);
                self.entree(dossier, &noeud, chemin, niveau)?;
            }
        }
        self.attente = attente;
        Ok(())
    }

    /// Rend une entrée d'un dossier, quelle qu'elle soit, ou la dit manquante.
    fn entree(
        &mut self,
        dossier: &OwnedFd,
        noeud: &Noeud,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let avant = chemin.len();
        let Some(nom) = nom_lu(&noeud.name).filter(|n| nom_permis(n)) else {
            let enfant = joindre(chemin, noeud.name.as_bytes());
            self.manquer(&enfant, NOM_INTERDIT);
            return self.avance.passer(noeud);
        };
        ajouter(chemin, &nom);
        let differe = !self.faits.contains_key(chemin) && self.differe(noeud, chemin);
        match self.faits.get_mut(chemin) {
            Some(revu) if !*revu => *revu = true,
            Some(_) => {
                self.manquer(chemin, DEJA_LA);
                self.avance.passer(noeud)?;
            }
            None if differe => self.avance.dire(0)?,
            None => {
                self.lecteur.tenir();
                let fait = match noeud.genre {
                    Genre::Dossier => self.dossier(dossier, &nom, noeud, chemin, niveau),
                    Genre::Autre => Err(Echec::Ici(cible::AUTRE.to_owned())),
                    _ => self.unique(dossier, &nom, noeud, chemin),
                };
                self.noter(fait, chemin)?;
                self.avance.passer(noeud)?;
            }
        }
        chemin.truncate(avant);
        Ok(())
    }

    /// Nomme ce qui manque. Seul un échec général est une erreur.
    fn noter(
        &mut self,
        fait: Result<Option<String>, Echec>,
        chemin: &[u8],
    ) -> Result<(), CoffreError> {
        match fait {
            Ok(None) => {}
            Ok(Some(raison)) | Err(Echec::Ici(raison)) => self.manquer(chemin, &raison),
            Err(Echec::Partout(e)) => return Err(e),
        }
        Ok(())
    }

    #[inline(never)]
    fn manquer(&mut self, chemin: &[u8], raison: &str) {
        let taille = chemin.len() + raison.len();
        let chemin = montrer(chemin);
        let raison = raison.to_owned();
        self.manquants.ajouter(NonCopie { chemin, raison }, taille);
    }

    fn dossier(
        &mut self,
        parent: &OwnedFd,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<Option<String>, Echec> {
        if niveau >= PROFONDEUR {
            return Err(Echec::Ici(TROP_PROFOND.to_owned()));
        }
        // D'abord ce qu'il contient : illisible, le dossier n'est pas créé.
        let lecture = self.lecteur.arbre(noeud.subtree)?;
        let fd = cible::dossier(parent, nom).map_err(echec(chemin))?;
        if let Some(partage) = &mut self.partage {
            partage.cree(&fd);
        }
        self.contenu(&fd, lecture, chemin, niveau + 1)?;
        // En dernier : y créer un fichier change sa date, et ses listes
        // d'accès par défaut iraient à ce qu'on y crée.
        self.plage.finir(&fd, noeud).map_err(echec(chemin))
    }

    /// Rend une entrée qui n'est pas un dossier. Si un autre de ses noms est
    /// déjà revenu, c'est un second nom, avec les mêmes pertes.
    #[inline(never)]
    fn unique(
        &mut self,
        dossier: &OwnedFd,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &[u8],
    ) -> Result<Option<String>, Echec> {
        let mut separe = None;
        let lien = (noeud.links > 1).then(|| Lien::de(noeud));
        if let Some(premier) = lien.as_ref().and_then(|l| self.liens.premiers.get(l)) {
            match cible::relier(&self.racine, &premier.chemin, dossier, nom) {
                Ok(()) => {
                    let remarque = premier.remarque.as_deref().map(str::to_owned);
                    self.compter(noeud);
                    return Ok(remarque);
                }
                Err(e) => match echec(chemin)(e) {
                    // Trop de noms, ou chemin trop long : une copie à part.
                    Echec::Ici(raison) if raison != DEJA_LA => {
                        separe = Some(format!("rendu, mais à part de ses autres noms : {raison}"));
                    }
                    e => return Err(e),
                },
            }
        }
        let remarque = match noeud.genre {
            Genre::Fichier => self.fichier(dossier, nom, noeud, chemin)?,
            Genre::Lien => {
                let fait = self.plage.lien(dossier, nom, noeud);
                fait.map_err(echec(chemin))?
            }
            _ => {
                let fait = self.plage.peripherique(dossier, nom, noeud);
                fait.map_err(echec(chemin))?
            }
        };
        self.compter(noeud);
        if let (Some(lien), None) = (lien, &separe) {
            let relatif = &chemin[self.prefixe..];
            let relatif = relatif.strip_prefix(b"/").unwrap_or(relatif);
            if let Some(partage) = &self.partage {
                separe = partage.retenir(&self.racine, relatif, &lien);
            }
            if !self.liens.noter(lien, relatif, remarque.as_deref()) {
                separe = Some("rendu, mais à part de ses autres noms : ils sont trop".into());
            }
        }
        Ok(match (remarque, separe) {
            (Some(r), Some(s)) => Some(format!("{r} ; {s}")),
            (r, s) => r.or(s),
        })
    }

    fn fichier(
        &mut self,
        dossier: &OwnedFd,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &[u8],
    ) -> Result<Option<String>, Echec> {
        let contenu = noeud.content.as_deref().unwrap_or_default();
        // Savoir qu'il manque avant d'écrire un téraoctet pour rien.
        if let Some(id) = contenu.iter().find(|id| !self.lecteur.connait(id)) {
            return Err(CoffreError::Inconnu(*id).into());
        }
        let fichier = cible::creer(dossier, nom).map_err(echec(chemin))?;
        self.remplir(&fichier, noeud, contenu, chemin)
            .and_then(|()| self.plage.finir(&fichier, noeud).map_err(echec(chemin)))
            .inspect_err(|_| cible::effacer(dossier, nom))
    }

    fn compter(&mut self, noeud: &Noeud) {
        if noeud.genre == Genre::Fichier {
            self.fichiers += 1;
            self.octets += noeud.size;
        }
    }

    fn remplir(
        &mut self,
        fichier: &std::fs::File,
        noeud: &Noeud,
        contenu: &[Empreinte],
        chemin: &[u8],
    ) -> Result<(), Echec> {
        let mut place = 0;
        for id in contenu {
            self.lecteur.tenir();
            let octets = match self.lecteur.morceau(id) {
                Ok(octets) => octets,
                Err(e) => return Err(Refus::juger(&mut self.refus, id, e)),
            };
            let fin = place + octets.len() as u64;
            if fin > noeud.size {
                return Err(Echec::Ici(TAILLE_FAUSSE.into()));
            }
            cible::poser(fichier, place, octets).map_err(echec(chemin))?;
            place = fin;
            self.avance.dire(place)?;
        }
        if place != noeud.size {
            return Err(Echec::Ici(TAILLE_FAUSSE.into()));
        }
        // Un trou à la fin ne s'écrit pas : la taille le dit.
        fichier.set_len(place).map_err(echec(chemin))
    }
}

/// Entrée à plusieurs noms. Le contenu en fait partie : pendant une copie, un
/// numéro d'inode libéré peut resservir pour un autre fichier.
#[derive(PartialEq, Eq, Hash)]
struct Lien {
    disque: u64,
    inode: u64,
    contenu: Empreinte,
}

impl Lien {
    fn de(noeud: &Noeud) -> Self {
        let mut contenu = vec![noeud.genre as u8];
        contenu.extend(noeud.device.to_le_bytes());
        if noeud.genre == Genre::Lien {
            contenu.extend(cible::vise(noeud).unwrap_or_default());
        }
        for id in noeud.content.iter().flatten() {
            contenu.extend(id.octets());
        }
        Lien {
            disque: noeud.device_id,
            inode: noeud.inode,
            contenu: Empreinte::de(&contenu),
        }
    }
}

/// Premier nom revenu d'une entrée, sous `racine`, et ce qu'elle a perdu.
struct Premier {
    chemin: Box<[u8]>,
    remarque: Option<Box<str>>,
}

struct Liens {
    place: usize,
    premiers: HashMap<Lien, Premier>,
}

impl Default for Liens {
    fn default() -> Self {
        Liens {
            place: PLACE_LIENS,
            premiers: HashMap::new(),
        }
    }
}

impl Liens {
    /// Faux s'il n'y a plus de place.
    fn noter(&mut self, lien: Lien, chemin: &[u8], remarque: Option<&str>) -> bool {
        let taille = chemin.len() + remarque.map_or(0, str::len) + PAR_LIEN;
        let Some(reste) = self.place.checked_sub(taille) else {
            return false;
        };
        self.place = reste;
        let premier = Premier {
            chemin: chemin.into(),
            remarque: remarque.map(Into::into),
        };
        self.premiers.insert(lien, premier);
        true
    }
}

/// Étapes d'un chemin de la copie. `/` n'en a aucune.
fn etapes(chemin: &str) -> Result<Vec<&str>, CoffreError> {
    let sous = chemin.strip_prefix('/').unwrap_or(chemin);
    if sous.is_empty() && !chemin.is_empty() {
        return Ok(Vec::new());
    }
    let etapes: Vec<&str> = sous.split('/').collect();
    if !etapes.iter().all(|e| vrai_nom(e)) {
        return Err(CoffreError::Chemin {
            chemin: chemin.to_owned(),
            raison: "écrire `volume/chemin`, sans `..`",
        });
    }
    Ok(etapes)
}

fn absent(chemin: &str) -> CoffreError {
    CoffreError::Chemin {
        chemin: chemin.to_owned(),
        raison: "absent de cette copie",
    }
}

/// Nomme l'entrée qui ne se relit pas.
fn dans(chemin: &[u8]) -> impl Fn(CoffreError) -> CoffreError {
    move |cause| CoffreError::Contenu {
        fichier: montrer(chemin),
        cause: Box::new(cause),
    }
}

fn irrecuperable(chemin: &[u8], raison: &'static str) -> CoffreError {
    dans(chemin)(CoffreError::Irrecuperable(raison))
}

/// La racine de la copie s'écrit `/`.
fn montrer(chemin: &[u8]) -> String {
    match chemin {
        b"" => "/".into(),
        chemin => texte(chemin),
    }
}

fn refuse(chemin: &[u8]) -> impl Fn(io::Error) -> CoffreError {
    move |cause| CoffreError::Ecriture {
        fichier: texte(chemin),
        cause,
    }
}

fn ajouter(chemin: &mut Vec<u8>, nom: &[u8]) {
    if !chemin.is_empty() {
        chemin.push(b'/');
    }
    chemin.extend_from_slice(nom);
}

fn joindre(chemin: &[u8], nom: &[u8]) -> Vec<u8> {
    let mut enfant = chemin.to_vec();
    ajouter(&mut enfant, nom);
    enfant
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::support::Memoire;

    /// Vingt dossiers qui contiennent chacun deux fois le suivant : un million
    /// de chemins pour vingt arbres.
    #[test]
    fn measuring_stops_at_its_limit_or_when_asked() {
        let mut depot = Depot::creer(Arc::new(Memoire::default()), "secret").unwrap();
        let f = r#"{"name":"f","type":"file","mtime":"","atime":"","ctime":"","uid":0,"gid":0,"content":null,"size":3}"#;
        let mut arbre = format!(r#"{{"nodes":[{f}]}}"#);
        for _ in 0..20 {
            let id = depot.deposer(Sorte::Arbre, arbre.as_bytes()).unwrap();
            let d = |nom: &str| {
                f.replace(r#""f","type":"file""#, &format!(r#""{nom}","type":"dir""#))
                    .replace(r#""size":3"#, &format!(r#""subtree":"{id}""#))
            };
            arbre = format!(r#"{{"nodes":[{f},{},{}]}}"#, d("g"), d("h"));
        }
        let racine = depot.deposer(Sorte::Arbre, arbre.as_bytes()).unwrap();
        depot.cloturer().unwrap();
        let mut lecteur = Lecteur::new(&depot).unwrap();
        let racine = Noeud::dossier(racine);
        let mut lus = 0;
        let mut compter = |_, _| {
            lus += 1;
            ControlFlow::Continue(())
        };
        let mut avance = Avance::new(&mut compter);
        mesurer(&mut lecteur, &racine, &mut avance, 1000).unwrap();
        // 1000 entrées, dossiers et fichiers de 3 octets.
        assert!((300..=3000).contains(&avance.total), "{}", avance.total);
        assert!((300..=1001).contains(&lus), "{lus}");
        let mut arreter = |_, _| ControlFlow::Break(());
        let r = mesurer(&mut lecteur, &racine, &mut Avance::new(&mut arreter), 1000);
        assert!(matches!(r, Err(CoffreError::Annule)), "{r:?}");
    }
}
