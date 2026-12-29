//! Rendre une copie en deux fois : quelques dossiers d'abord, le reste pendant
//! que l'application tourne et écrit dans le même volume.
//!
//! Le début fait tous les dossiers, et les fichiers demandés. La suite remplit
//! ses fichiers dans un **atelier**, un dossier à côté du volume, puis les
//! renomme à leur place, sans jamais rien remplacer. Dans l'atelier :
//!
//! - `etat` : jusqu'où la suite est allée, et ce que contient le dernier lot ;
//! - `lot-<n>/<k>` : fichiers entiers qui attendent leur place ;
//! - `liens/<empreinte>` : un nom de plus pour chaque fichier à plusieurs noms,
//!   pour y rattacher les suivants.
//!
//! Un lot n'est livré qu'une fois sur le disque et nommé dans `etat`. Après une
//! coupure, un fichier encore dans son lot reste à livrer ; un fichier qui n'y
//! est plus l'a été, même si l'application l'a effacé depuis.

use std::cell::Cell;
use std::io::Read;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, ResolveFlags, StatxFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::*;
use crate::source::{lister, ouvrir};

/// Ce qu'un lot contient, au plus : au-delà, il est livré. L'application voit
/// donc ses fichiers arriver peu à peu, et une coupure en refait peu.
const MAX_LOT: usize = if cfg!(test) { 3 } else { 512 };
const MAX_OCTETS_LOT: u64 = 64 << 20;
const MAX_DUREE_LOT: Duration = Duration::from_secs(10);
/// Lectures d'un même morceau refusées par le support avant de s'en passer.
const ESSAIS: u32 = 3;
/// Le noyau refuse un chemin plus long d'un seul coup.
const MAX_CHEMIN: usize = 4000;

const ETAT: &str = "etat";
const LIENS: &str = "liens";
const VERSION: u32 = 1;

/// Ce que le début d'une restauration a rendu, et ce qu'il laisse à la suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Debut {
    /// Rendu maintenant. Un fichier laissé à la suite n'y compte pas, mais il
    /// est déjà nommé s'il manque au dépôt.
    pub rendu: Rendu,
    /// Fichiers laissés à la suite. Zéro : tout est là.
    pub reste_fichiers: u64,
    /// Leur taille.
    pub reste_octets: u64,
    /// Pourquoi tout a été rendu d'un coup, si la copie ne permet pas mieux.
    pub entier: Option<String>,
}

/// Où en est la suite d'une restauration, à l'arrêt ou à la fin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progres {
    /// Fichiers passés, livrés ou non.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
    /// Fichiers laissés tels que l'application les a écrits, au même nom.
    pub laisses: u64,
    /// Dossiers qu'elle a effacés, déplacés ou remplacés avant que leurs fichiers
    /// n'arrivent, tels qu'on les montre : les premiers.
    #[serde(default)]
    pub disparus: Vec<String>,
    /// Fichiers qui devaient y arriver, et n'arriveront pas.
    #[serde(default)]
    pub disparus_total: u64,
    /// Ce qui manque, comme dans `Rendu`.
    pub manquants: Vec<NonCopie>,
    /// Leur vrai nombre.
    pub manquants_total: u64,
    /// Vrai : il ne reste rien à faire, l'atelier peut être effacé.
    pub fini: bool,
}

/// Dernière entrée passée, dans l'ordre de la descente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
    /// Rang du dossier demandé à la copie, puis un pour tout le reste.
    passe: usize,
    /// Chemin sous le volume, en base 64 : un nom n'est pas toujours du texte.
    chemin: Octets,
    dossier: bool,
}

/// Octets écrits en base 64.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Octets(Vec<u8>);

impl Serialize for Octets {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&BASE64.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Octets {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let lu = String::deserialize(d)?;
        let octets = BASE64.decode(lu.as_bytes());
        octets.map(Octets).map_err(serde::de::Error::custom)
    }
}

/// Fichier d'un lot, à livrer.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attendu {
    /// Chemin sous le volume.
    chemin: Octets,
    /// Nom à garder dans `liens`, pour une entrée à plusieurs noms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lien: Option<String>,
}

/// Ce que l'atelier sait de la suite, remplacé d'un seul coup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Etat {
    version: u32,
    /// Date de création du dernier dossier fait par le début : un dossier plus
    /// récent est à l'application. Rien : le disque ne la donne pas.
    ne: Option<(i64, u32)>,
    lot: u64,
    attendus: Vec<Attendu>,
    place: Option<Place>,
    /// Morceau que le support a refusé, et combien de fois de suite.
    refus: Option<(Empreinte, u32)>,
    progres: Progres,
}

/// Restauration d'une partie des fichiers : ceux de ces dossiers.
pub(super) struct Partage<'a> {
    tot: &'a [String],
    liens: OwnedFd,
    ne: Option<(i64, u32)>,
    fichiers: u64,
    octets: u64,
}

impl Partage<'_> {
    /// Note qu'un dossier vient de nous.
    pub(super) fn cree(&mut self, dossier: impl AsFd) {
        self.ne = self.ne.max(naissance(dossier));
    }

    /// Garde un nom de plus à une entrée, pour y rattacher ceux de la suite.
    /// Sans lui, ils reviendront à part, et la raison est rendue : c'est moins
    /// grave que d'échouer.
    pub(super) fn retenir(&self, racine: &OwnedFd, chemin: &[u8], lien: &Lien) -> Option<String> {
        let fait = cible::relier(racine, chemin, &self.liens, lien.nom().as_bytes());
        let raison = fait.err()?;
        Some(format!("ses autres noms reviendront à part : {raison}"))
    }
}

/// Morceau refusé par le support : le dernier, et combien de fois de suite.
#[derive(Default)]
pub(super) struct Refus(Option<(Empreinte, u32)>);

impl Refus {
    /// Un disque débranché ne fait manquer aucun fichier : tout s'arrête, et
    /// reprendra ici. Mais un morceau que le support refuse à chaque reprise ne
    /// doit pas arrêter la suite pour toujours.
    pub(super) fn juger(refus: &mut Option<Refus>, id: &Empreinte, e: CoffreError) -> Echec {
        let (Some(Refus(dernier)), CoffreError::Support { .. }) = (refus, &e) else {
            return e.into();
        };
        let fois = match dernier {
            Some((connu, fois)) if connu == id => *fois + 1,
            _ => 1,
        };
        *dernier = Some((*id, fois));
        if fois >= ESSAIS {
            return e.into();
        }
        Echec::Partout(e)
    }
}

impl Lien {
    /// Nom dans `liens`.
    fn nom(&self) -> String {
        let mut tout = self.contenu.octets().to_vec();
        tout.extend(self.disque.to_le_bytes());
        tout.extend(self.inode.to_le_bytes());
        Empreinte::de(&tout).to_string()
    }
}

impl Restauration<'_> {
    /// Vrai si cette entrée est laissée à la suite. Elle est comptée, et nommée
    /// si le dépôt n'a pas tout son contenu : mieux vaut le savoir avant.
    pub(super) fn differe(&mut self, noeud: &Noeud, chemin: &[u8]) -> bool {
        let Some(partage) = &mut self.partage else {
            return false;
        };
        if matches!(noeud.genre, Genre::Dossier | Genre::Autre) || sous(chemin, partage.tot) {
            return false;
        }
        partage.fichiers += 1;
        partage.octets = partage.octets.saturating_add(noeud.size);
        let mut contenu = noeud.content.iter().flatten();
        if let Some(id) = contenu.find(|id| !self.lecteur.connait(id)) {
            self.manquer(chemin, &CoffreError::Inconnu(*id).to_string());
        }
        true
    }
}

impl Depot {
    /// Rend le volume `chemin` d'une copie comme `rendre`, mais seulement tous
    /// ses dossiers, et les fichiers de ceux nommés dans `tot`, écrits comme
    /// `chemin`. Le reste viendra par `rendre_suite`.
    ///
    /// `atelier` est un dossier vide, sur le même disque, que l'application ne
    /// voit pas ; il suit le volume jusqu'à la fin. S'il ne reste rien, ou si la
    /// copie ne s'y prête pas (`entier` dit pourquoi), tout est rendu et
    /// l'atelier ne sert plus.
    pub fn rendre_debut(
        &self,
        id: &str,
        (chemin, tot): (&str, &[String]),
        (vers, atelier): (OwnedFd, OwnedFd),
        uid: &dyn Fn(u32) -> u32,
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<Debut, CoffreError> {
        let etapes = etapes(chemin)?;
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, arbre) = self.instantane(id)?;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .ok_or_else(|| absent(chemin))?;
        let mut avance = Avance::new(suivi);
        if let Some(raison) = empechement(&mut lecteur, (arbre, &noeud), tot, &mut avance)? {
            drop(lecteur);
            return Ok(Debut {
                rendu: self.rendre(id, chemin, vers, uid, suivi)?,
                reste_fichiers: 0,
                reste_octets: 0,
                entier: Some(raison),
            });
        }
        let dans_atelier = refuse(ETAT.as_bytes());
        rustix::fs::mkdirat(&atelier, LIENS, Mode::RWXU).map_err(|e| dans_atelier(e.into()))?;
        let liens = ouvrir(&atelier, LIENS, Genre::Dossier).map_err(|e| dans_atelier(e.into()))?;
        let mut chemin = etapes.join("/").into_bytes();
        let mut r = Restauration {
            lecteur,
            racine: vers,
            prefixe: chemin.len(),
            plage: Plage(uid),
            avance,
            fichiers: 0,
            octets: 0,
            manquants: Noms::new(),
            liens: Liens::default(),
            attente: 0,
            faits: BTreeMap::new(),
            partage: Some(Partage {
                tot,
                liens,
                ne: None,
                fichiers: 0,
                octets: 0,
            }),
            refus: None,
        };
        r.volume(&noeud, &etapes, &instantane, &mut chemin)?;
        let (ne, reste_fichiers, reste_octets) = match &r.partage {
            Some(p) => (p.ne, p.fichiers, p.octets),
            None => (None, 0, 0),
        };
        rustix::fs::syncfs(&r.racine).map_err(|e| refuse(&chemin)(e.into()))?;
        let etat = Etat {
            version: VERSION,
            ne,
            // Ces noms sont déjà dits : la suite n'ajoute que les siens.
            progres: Progres {
                manquants: r.manquants.noms.clone(),
                manquants_total: r.manquants.total,
                ..Progres::default()
            },
            ..Etat::default()
        };
        etat.ecrire(&atelier, &mut |_| Ok(()))?;
        r.avance.finir()?;
        Ok(Debut {
            rendu: Rendu {
                fichiers: r.fichiers,
                octets: r.octets,
                manquants_total: r.manquants.total,
                manquants: r.manquants.noms,
                sans_verrou: r.lecteur.sans_verrou(),
            },
            reste_fichiers,
            reste_octets,
            entier: None,
        })
    }

    /// Continue ce que `rendre_debut` a commencé, avec les mêmes arguments, là
    /// où la dernière fois s'est arrêtée. L'application peut tourner : ce
    /// qu'elle a écrit, remplacé ou effacé l'emporte.
    ///
    /// `suivi(fichiers, octets)` dit ce qui est passé, à comparer au reste donné
    /// par `Debut`. Il est appelé pour chaque morceau et chaque entrée. S'il rend
    /// `Break`, ou après une erreur, tout reprendra plus tard ; seul un atelier
    /// abîmé (`Altere`) ne le permet pas.
    pub fn rendre_suite(
        &self,
        id: &str,
        quoi: (&str, &[String]),
        ou: (OwnedFd, OwnedFd),
        uid: &dyn Fn(u32) -> u32,
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<Progres, CoffreError> {
        self.suivre(id, quoi, ou, uid, suivi, &mut |_| Ok(()))
    }

    /// `rendre_suite`, qui passe par `pas` avant chaque écriture.
    fn suivre(
        &self,
        id: &str,
        (chemin, tot): (&str, &[String]),
        (vers, atelier): (OwnedFd, OwnedFd),
        uid: &dyn Fn(u32) -> u32,
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
        pas: Pas<'_>,
    ) -> Result<Progres, CoffreError> {
        let mut etat = Etat::lire(&atelier)?;
        if etat.progres.fini {
            return Ok(etat.progres);
        }
        let racine = vers.try_clone().map_err(refuse(b""))?;
        let etapes = etapes(chemin)?;
        let mut atelier = Atelier {
            volume: vers,
            racine: atelier,
            nom: etapes.join("/").into_bytes(),
            pas,
        };
        // Avant même d'ouvrir la copie : ce qui est prêt arrive.
        atelier.livrer(&mut etat)?;
        atelier.balayer()?;
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, arbre) = self.instantane(id)?;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .ok_or_else(|| absent(chemin))?;
        let demandes = demandes(&instantane, &etapes)
            .filter(|d| !d.is_empty())
            .map(|d| d.as_bytes().to_vec())
            .collect();
        let mut manquants = Noms::new();
        let mut nommes = HashSet::new();
        for m in std::mem::take(&mut etat.progres.manquants) {
            nommes.insert(m.chemin.clone());
            let taille = m.chemin.len() + m.raison.len();
            manquants.ajouter(m, taille);
        }
        manquants.total = etat.progres.manquants_total;
        let passes = Cell::new(etat.progres.fichiers);
        let mut dire = |octets, _| suivi(passes.get(), octets);
        let mut avance = Avance::new(&mut dire);
        (avance.fait, avance.total) = (etat.progres.octets, u64::MAX);
        let r = Restauration {
            lecteur,
            racine,
            prefixe: 0,
            plage: Plage(uid),
            avance,
            fichiers: 0,
            octets: 0,
            manquants,
            liens: Liens::default(),
            attente: 0,
            faits: BTreeMap::new(),
            partage: None,
            refus: Some(Refus(etat.refus.take())),
        };
        let mut suivante = Suivante {
            tot,
            demandes,
            reprise: etat.place.clone(),
            passe: 0,
            volume: etapes.join("/").into_bytes(),
            nommes,
            passes: &passes,
            lot: Lot::default(),
            en_pose: false,
            r,
            atelier,
            etat,
        };
        match suivante.tout(&noeud) {
            Ok(()) => Ok(suivante.etat.progres),
            Err(e) => {
                // Ce qui est prêt n'a pas à attendre la prochaine fois. Mais coupé
                // pendant qu'il se notait, un lot reste au dernier `etat` écrit : un
                // autre l'oublierait, et ses fichiers seraient effacés.
                if !matches!(e, CoffreError::Annule) && !suivante.en_pose {
                    let _ = suivante.poser(false);
                }
                Err(e)
            }
        }
    }
}

/// Appelé avant chaque écriture : un essai s'y arrête.
type Pas<'a> = &'a mut dyn FnMut(&str) -> Result<(), CoffreError>;

/// Suite en cours de lecture.
struct Suivante<'a, 'p> {
    tot: &'a [String],
    demandes: Vec<Vec<u8>>,
    /// Où la dernière fois s'est arrêtée. Rien : tout est à faire.
    reprise: Option<Place>,
    passe: usize,
    /// Nom du volume dans la copie, devant chaque chemin montré.
    volume: Vec<u8>,
    /// Manquants déjà nommés, par le début ou avant une reprise.
    nommes: HashSet<String>,
    passes: &'a Cell<u64>,
    lot: Lot,
    /// Un lot se note et se livre : après un échec, ne plus toucher à `etat`.
    en_pose: bool,
    r: Restauration<'a>,
    atelier: Atelier<'p>,
    etat: Etat,
}

/// Fichiers prêts, pas encore livrés.
#[derive(Default)]
struct Lot {
    dossier: Option<OwnedFd>,
    attendus: Vec<Attendu>,
    /// Entrées à plusieurs noms de ce lot, et leur rang.
    liens: HashMap<String, usize>,
    octets: u64,
    depuis: Option<Instant>,
}

impl Suivante<'_, '_> {
    /// Passe sur les dossiers demandés à la copie, dans leur ordre, puis sur
    /// tout le reste.
    fn tout(&mut self, volume: &Noeud) -> Result<(), CoffreError> {
        let depart = self.reprise.as_ref().map_or(0, |p| p.passe);
        for passe in depart..=self.demandes.len() {
            self.passe = passe;
            if passe > depart {
                self.reprise = None;
            }
            if passe == self.demandes.len() {
                self.contenu(volume.subtree, &mut Vec::new(), 1)?;
            } else {
                self.demande(volume, passe)?;
            }
        }
        // Le dernier lot, puis la fin, une fois ce lot à sa place.
        self.poser(false)?;
        self.poser(true)
    }

    /// Ce qui ne se lit pas en chemin sera nommé au dernier passage, qui y
    /// passe aussi.
    fn demande(&mut self, volume: &Noeud, passe: usize) -> Result<(), CoffreError> {
        let demande = self.demandes[passe].clone();
        let mut arbre = volume.subtree;
        let mut chemin = Vec::new();
        let mut etapes = demande.split(|o| *o == b'/').peekable();
        let mut niveau = 1;
        while let Some(nom) = etapes.next() {
            let lecture = match self.arbre(arbre) {
                Ok(lecture) => lecture,
                Err(Echec::Partout(e)) => return Err(e),
                Err(Echec::Ici(_)) => return Ok(()),
            };
            let mut lecture = lecture;
            let Some(noeud) = lecture.chercher(nom) else {
                return Ok(());
            };
            drop(lecture);
            if etapes.peek().is_none() {
                return self.entree(nom, &noeud, &mut chemin, niveau);
            }
            ajouter(&mut chemin, nom);
            arbre = noeud.subtree;
            niveau += 1;
        }
        Ok(())
    }

    fn arbre(&mut self, id: Option<Empreinte>) -> Result<Lecture, Echec> {
        self.r.lecteur.arbre(id).map_err(|e| match &id {
            Some(id) => Refus::juger(&mut self.r.refus, id, e),
            None => e.into(),
        })
    }

    /// Même descente que le début : les fichiers d'un dossier, puis ses
    /// sous-dossiers, par nom.
    fn contenu(
        &mut self,
        arbre: Option<Empreinte>,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let mut lecture = match self.arbre(arbre) {
            Ok(lecture) => lecture,
            Err(Echec::Partout(e)) => return Err(e),
            Err(Echec::Ici(raison)) => {
                self.manquer(chemin, &raison);
                self.passer(chemin, true);
                return Ok(());
            }
        };
        let attente = self.r.attente;
        let mut sous_dossiers: Vec<(Vec<u8>, Option<Empreinte>)> = Vec::new();
        loop {
            let noeud = match lecture.suivant() {
                Ok(Some(noeud)) => noeud,
                Ok(None) => break,
                Err(_) => {
                    self.manquer(chemin, ABIMEE);
                    break;
                }
            };
            // Le début a déjà nommé les noms interdits.
            let Some(nom) = nom_lu(&noeud.name).filter(|n| nom_permis(n)) else {
                continue;
            };
            if noeud.genre != Genre::Dossier {
                self.entree(&nom, &noeud, chemin, niveau)?;
                continue;
            }
            self.r.attente += nom.len() + 64;
            if self.r.attente > MAX_ATTENTE {
                self.manquer(chemin, "trop de sous-dossiers : la suite manque");
                break;
            }
            sous_dossiers.push((nom, noeud.subtree));
        }
        drop(lecture);
        for (nom, arbre) in sous_dossiers {
            self.sous_dossier(&nom, arbre, chemin, niveau)?;
        }
        self.r.attente = attente;
        Ok(())
    }

    fn sous_dossier(
        &mut self,
        nom: &[u8],
        arbre: Option<Empreinte>,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let avant = chemin.len();
        ajouter(chemin, nom);
        // Trop profond, le début ne l'a pas fait, et l'a dit.
        if niveau < PROFONDEUR && !self.passe(chemin, true) {
            self.r.avance.dire(0)?;
            self.contenu(arbre, chemin, niveau + 1)?;
        }
        chemin.truncate(avant);
        Ok(())
    }

    fn entree(
        &mut self,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        if noeud.genre == Genre::Dossier {
            return self.sous_dossier(nom, noeud.subtree, chemin, niveau);
        }
        let avant = chemin.len();
        ajouter(chemin, nom);
        // Ni fichier ni lien : le début l'a dit.
        if noeud.genre != Genre::Autre && !self.passe(chemin, false) {
            self.r.lecteur.tenir();
            match self.preparer(noeud, chemin) {
                Ok(None) => {}
                Ok(Some(raison)) | Err(Echec::Ici(raison)) => self.manquer(chemin, &raison),
                Err(Echec::Partout(e)) => return Err(e),
            }
            self.etat.progres.fichiers += 1;
            self.passes.set(self.etat.progres.fichiers);
            self.r.avance.passer(noeud)?;
            self.etat.progres.octets = self.r.avance.fait;
            self.passer(chemin, false);
            let lot = &self.lot;
            if lot.attendus.len() >= MAX_LOT
                || lot.octets >= MAX_OCTETS_LOT
                || lot.depuis.is_some_and(|d| d.elapsed() >= MAX_DUREE_LOT)
            {
                self.poser(false)?;
            }
        }
        chemin.truncate(avant);
        Ok(())
    }

    /// Vrai si cette entrée n'est pas à faire : rendue par le début, par un
    /// passage d'avant, ou avant la dernière coupure.
    fn passe(&self, chemin: &[u8], dossier: bool) -> bool {
        let entier = joindre(&self.volume, chemin);
        if sous(&entier, self.tot)
            || self.demandes[..self.passe]
                .iter()
                .any(|d| dans_le(chemin, d))
        {
            return true;
        }
        self.reprise.as_ref().is_some_and(|p| {
            let place = &p.chemin.0;
            // Un dossier où l'on s'est arrêté n'est pas fini.
            let dedans = dossier && place.len() > chemin.len() && dans_le(place, chemin);
            !dedans && ordre((chemin, dossier), (place, p.dossier)) != Ordering::Greater
        })
    }

    fn passer(&mut self, chemin: &[u8], dossier: bool) {
        self.etat.place = Some(Place {
            passe: self.passe,
            chemin: Octets(chemin.to_vec()),
            dossier,
        });
    }

    fn manquer(&mut self, chemin: &[u8], raison: &str) {
        let entier = joindre(&self.volume, chemin);
        let entier = entier.strip_suffix(b"/").unwrap_or(&entier);
        let montre = montrer(entier);
        if self.nommes.contains(&montre) {
            return;
        }
        let gardes = self.r.manquants.noms.len();
        self.r.manquer(entier, raison);
        if self.r.manquants.noms.len() > gardes {
            self.nommes.insert(montre);
        }
    }

    /// Prépare une entrée dans le lot. Rend ce qu'elle a perdu.
    #[inline(never)]
    fn preparer(&mut self, noeud: &Noeud, chemin: &[u8]) -> Result<Option<String>, Echec> {
        let entier = joindre(&self.volume, chemin);
        let rang = self.lot.attendus.len();
        if self.lot.dossier.is_none() {
            let nom = nom_du_lot(self.etat.lot + 1);
            (self.atelier.pas)("lot")?;
            let fait = rustix::fs::mkdirat(&self.atelier.racine, &nom, Mode::RWXU)
                .and_then(|()| ouvrir(&self.atelier.racine, &nom, Genre::Dossier));
            self.lot.dossier = Some(fait.map_err(|e| echec(&entier)(e.into()))?);
            self.lot.depuis = Some(Instant::now());
        }
        let Some(lot) = &self.lot.dossier else {
            return Err(CoffreError::Interne("lot absent").into());
        };
        (self.atelier.pas)("fichier")?;
        let nom = rang.to_string();
        let lien = (noeud.links > 1).then(|| Lien::de(noeud).nom());
        let mut separe = None;
        let mut relie = false;
        if let Some(lien) = &lien {
            let fait = match self.lot.liens.get(lien) {
                Some(rang) => relier(lot, &rang.to_string(), lot, &nom),
                None => ouvrir(&self.atelier.racine, LIENS, Genre::Dossier)
                    .and_then(|liens| relier(liens, lien, lot, &nom)),
            };
            match fait {
                Ok(()) => relie = true,
                // Le premier à revenir.
                Err(Errno::NOENT) => {}
                Err(e) => match echec(&entier)(e.into()) {
                    Echec::Ici(raison) => {
                        separe = Some(format!("rendu, mais à part de ses autres noms : {raison}"));
                    }
                    e => return Err(e),
                },
            }
        }
        let remarque = match noeud.genre {
            _ if relie => None,
            Genre::Fichier => self.r.fichier(lot, nom.as_bytes(), noeud, &entier)?,
            Genre::Lien => {
                let fait = self.r.plage.lien(lot, nom.as_bytes(), noeud);
                fait.map_err(echec(&entier))?
            }
            _ => {
                let fait = self.r.plage.peripherique(lot, nom.as_bytes(), noeud);
                fait.map_err(echec(&entier))?
            }
        };
        self.r.refus = Some(Refus::default());
        let lien = lien.filter(|_| separe.is_none());
        if let Some(lien) = &lien {
            self.lot.liens.entry(lien.clone()).or_insert(rang);
        }
        self.lot.octets += if relie { 0 } else { noeud.size };
        self.lot.attendus.push(Attendu {
            chemin: Octets(chemin.to_vec()),
            lien,
        });
        Ok(match (remarque, separe) {
            (Some(r), Some(s)) => Some(format!("{r} ; {s}")),
            (r, s) => r.or(s),
        })
    }

    /// Met le lot sur le disque, le note dans `etat`, puis le livre.
    fn poser(&mut self, fini: bool) -> Result<(), CoffreError> {
        (self.atelier.pas)("sync")?;
        // Le lot, et les livraisons du précédent, que `etat` va oublier.
        self.atelier.garder()?;
        self.en_pose = true;
        let lot = std::mem::take(&mut self.lot);
        self.etat.lot += 1;
        self.etat.attendus = lot.attendus;
        self.etat.refus = self.r.refus.as_ref().and_then(|r| r.0);
        self.etat
            .progres
            .manquants
            .clone_from(&self.r.manquants.noms);
        self.etat.progres.manquants_total = self.r.manquants.total;
        self.etat.progres.fini = fini;
        self.etat.ecrire(&self.atelier.racine, self.atelier.pas)?;
        self.atelier.livrer(&mut self.etat)?;
        self.en_pose = false;
        Ok(())
    }
}

const ABIMEE: &str = "description abîmée : la suite du dossier manque";

/// Livraison, de l'atelier au volume.
struct Atelier<'p> {
    volume: OwnedFd,
    racine: OwnedFd,
    /// Nom du volume dans la copie.
    nom: Vec<u8>,
    pas: Pas<'p>,
}

/// Dossiers disparus nommés, au plus.
const MAX_DISPARUS: usize = 100;

#[cfg(test)]
std::thread_local! {
    /// Fois où tout a été mis sur le disque.
    static GARDES: Cell<usize> = const { Cell::new(0) };
}

impl Atelier<'_> {
    /// Met sur le disque tout ce qui est écrit dans l'atelier et le volume.
    fn garder(&self) -> Result<(), CoffreError> {
        rustix::fs::syncfs(&self.racine).map_err(|e| refuse(ETAT.as_bytes())(e.into()))?;
        #[cfg(test)]
        GARDES.with(|n| n.set(n.get() + 1));
        Ok(())
    }

    /// Met à leur place les fichiers du lot noté dans `etat` qui n'y sont pas
    /// encore. Se refait sans dommage. Ceux dont l'application ne veut pas ne
    /// quittent le lot qu'une fois comptés dans `etat`.
    fn livrer(&mut self, etat: &mut Etat) -> Result<(), CoffreError> {
        let attendus = std::mem::take(&mut etat.attendus);
        if attendus.is_empty() {
            return Ok(());
        }
        let nom = nom_du_lot(etat.lot);
        let lot = match ouvrir(&self.racine, &nom, Genre::Dossier) {
            Ok(lot) => lot,
            // Tout était livré.
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(refuse(nom.as_bytes())(e.into())),
        };
        let liens = ouvrir(&self.racine, LIENS, Genre::Dossier)
            .map_err(|e| refuse(LIENS.as_bytes())(e.into()))?;
        let mut refuses = Vec::new();
        for (rang, attendu) in attendus.iter().enumerate() {
            let rang = rang.to_string();
            let chemin = &attendu.chemin.0;
            let refuse = |e: Errno| refuse(chemin)(e.into());
            match rustix::fs::statat(&lot, &rang, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => {}
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(refuse(e)),
            }
            if let Some(lien) = &attendu.lien {
                (self.pas)("lien")?;
                match relier(&lot, &rang, &liens, lien) {
                    // Trop de noms : les suivants reviendront à part.
                    Ok(()) | Err(Errno::EXIST | Errno::MLINK) => {}
                    Err(e) => return Err(refuse(e)),
                }
            }
            (self.pas)("livrer")?;
            let livre = place(&self.volume, chemin, etat.ne).and_then(|(parent, nom)| {
                let sans_remplacer = RenameFlags::NOREPLACE;
                rustix::fs::renameat_with(&lot, &rang, parent, nom, sans_remplacer)
            });
            match livre {
                Ok(()) => {}
                // L'application a mis autre chose à ce nom.
                Err(Errno::EXIST) => {
                    etat.progres.laisses += 1;
                    refuses.push(rang);
                }
                // Elle a ôté son dossier, ou mis un lien ou un fichier à la place.
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => {
                    self.disparaitre(chemin, &mut etat.progres);
                    refuses.push(rang);
                }
                Err(e) => return Err(refuse(e)),
            }
        }
        if !refuses.is_empty() {
            (self.pas)("sync")?;
            self.garder()?;
            etat.ecrire(&self.racine, self.pas)?;
            for rang in refuses {
                (self.pas)("laisser")?;
                rustix::fs::unlinkat(&lot, &rang, AtFlags::empty())
                    .map_err(|e| refuse(nom.as_bytes())(e.into()))?;
            }
        }
        (self.pas)("vider")?;
        let _ = rustix::fs::unlinkat(&self.racine, &nom, AtFlags::REMOVEDIR);
        Ok(())
    }

    fn disparaitre(&self, chemin: &[u8], progres: &mut Progres) {
        progres.disparus_total += 1;
        let coupure = chemin.iter().rposition(|o| *o == b'/').unwrap_or(0);
        let dossier = montrer(&joindre(&self.nom, &chemin[..coupure]));
        let dossier = dossier.trim_end_matches('/');
        let connu = progres.disparus.iter().any(|d| d == dossier);
        if !connu && progres.disparus.len() < MAX_DISPARUS {
            progres.disparus.push(dossier.to_owned());
        }
    }

    /// Efface les lots que rien ne nomme : coupés avant d'être notés.
    fn balayer(&mut self) -> Result<(), CoffreError> {
        let refuse = |e: Errno| refuse(ETAT.as_bytes())(e.into());
        for (nom, _) in lister(&self.racine).map_err(refuse)? {
            if !nom.to_bytes().starts_with(b"lot-") {
                continue;
            }
            let lot = ouvrir(&self.racine, &nom, Genre::Dossier).map_err(refuse)?;
            for (fichier, _) in lister(&lot).map_err(refuse)? {
                (self.pas)("balayer")?;
                rustix::fs::unlinkat(&lot, &fichier, AtFlags::empty()).map_err(refuse)?;
            }
            rustix::fs::unlinkat(&self.racine, &nom, AtFlags::REMOVEDIR).map_err(refuse)?;
        }
        Ok(())
    }
}

impl Etat {
    fn lire(atelier: &OwnedFd) -> Result<Etat, CoffreError> {
        let mut json = Vec::new();
        let lu = ouvrir(atelier, ETAT, Genre::Fichier).map_err(io::Error::from);
        let lu = lu.and_then(|f| std::fs::File::from(f).read_to_end(&mut json));
        let abime = || CoffreError::Altere("atelier de la restauration".to_owned());
        match lu {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(abime()),
            Err(e) => return Err(refuse(ETAT.as_bytes())(e)),
        }
        let lu = serde_json::from_slice::<Etat>(&json).ok();
        lu.filter(|e| e.version == VERSION).ok_or_else(abime)
    }

    /// Remplace l'état d'un seul coup.
    fn ecrire(&self, atelier: &OwnedFd, pas: Pas<'_>) -> Result<(), CoffreError> {
        const NEUF: &str = "etat.neuf";
        let refuse = refuse(ETAT.as_bytes());
        let json = serde_json::to_vec(self)
            .map_err(|_| CoffreError::Interne("suite impossible à noter"))?;
        pas("etat")?;
        let options = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW;
        let droits = Mode::RUSR | Mode::WUSR;
        let neuf = rustix::fs::openat(atelier, NEUF, options | OFlags::CLOEXEC, droits)
            .map_err(|e| refuse(e.into()))?;
        let mut neuf = std::fs::File::from(neuf);
        neuf.write_all(&json)
            .and_then(|()| neuf.sync_all())
            .map_err(&refuse)?;
        pas("noter")?;
        rustix::fs::renameat(atelier, NEUF, atelier, ETAT)
            .and_then(|()| rustix::fs::fsync(atelier))
            .map_err(|e| refuse(e.into()))
    }
}

/// Dossier où livrer `chemin`, et le nom à y donner. `NOENT` si l'application a
/// effacé ce dossier, même si elle en a refait un du même nom.
fn place<'c>(
    volume: &OwnedFd,
    chemin: &'c [u8],
    ne: Option<(i64, u32)>,
) -> rustix::io::Result<(OwnedFd, &'c [u8])> {
    let mut ici = rustix::io::fcntl_dupfd_cloexec(volume, 0)?;
    let Some(coupure) = chemin.iter().rposition(|o| *o == b'/') else {
        return Ok((ici, chemin));
    };
    let mut reste = &chemin[..coupure];
    while !reste.is_empty() {
        let bout = match reste.get(..MAX_CHEMIN) {
            Some(debut) => debut
                .iter()
                .rposition(|o| *o == b'/')
                .ok_or(Errno::NAMETOOLONG)?,
            None => reste.len(),
        };
        // `O_PATH` : rien n'est lu, et un dossier interdit de lecture convient.
        let options = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dedans = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
        ici = rustix::fs::openat2(&ici, &reste[..bout], options, Mode::empty(), dedans)?;
        reste = reste.get(bout + 1..).unwrap_or_default();
    }
    if ne.is_some() && naissance(&ici) > ne {
        return Err(Errno::NOENT);
    }
    Ok((ici, &chemin[coupure + 1..]))
}

/// Date de création, si le disque la garde.
fn naissance(dossier: impl AsFd) -> Option<(i64, u32)> {
    let s = rustix::fs::statx(dossier, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME).ok()?;
    (s.stx_mask & StatxFlags::BTIME.bits() != 0)
        .then_some((s.stx_btime.tv_sec, s.stx_btime.tv_nsec))
}

fn relier(de: impl AsFd, nom: &str, vers: impl AsFd, neuf: &str) -> rustix::io::Result<()> {
    rustix::fs::linkat(de, nom, vers, neuf, AtFlags::empty())
}

fn nom_du_lot(n: u64) -> String {
    format!("lot-{n}")
}

/// Vrai si `chemin` est l'un de ces dossiers, ou dessous.
fn sous(chemin: &[u8], dossiers: &[String]) -> bool {
    dossiers.iter().any(|d| dans_le(chemin, d.as_bytes()))
}

fn dans_le(chemin: &[u8], dossier: &[u8]) -> bool {
    let reste = chemin.strip_prefix(dossier);
    reste.is_some_and(|r| matches!(r, [] | [b'/', ..]))
}

/// Ordre de la descente : dans un dossier, ses fichiers puis ses sous-dossiers.
fn ordre(a: (&[u8], bool), b: (&[u8], bool)) -> Ordering {
    let etapes = |(chemin, dossier): (&[u8], bool)| {
        let noms: Vec<Vec<u8>> = chemin.split(|o| *o == b'/').map(<[u8]>::to_vec).collect();
        let dernier = noms.len() - 1;
        let suite = noms.into_iter().enumerate();
        suite
            .map(|(i, nom)| (i < dernier || dossier, nom))
            .collect::<Vec<_>>()
    };
    etapes(a).cmp(&etapes(b))
}

/// Ce qui empêche de rendre ce volume en deux fois. Sinon, `avance` a le total
/// du début.
fn empechement(
    lecteur: &mut Lecteur<'_>,
    (racine, volume): (Empreinte, &Noeud),
    tot: &[String],
    avance: &mut Avance<'_>,
) -> Result<Option<String>, CoffreError> {
    if volume.genre != Genre::Dossier {
        return Ok(Some("la copie n'a qu'un fichier à ce nom".into()));
    }
    let mut total = 0u64;
    for (i, d) in tot.iter().enumerate() {
        let Some(noeud) = lecteur.trouver(racine, &etapes(d)?)? else {
            return Ok(Some(format!("`{d}` n'est pas dans cette copie")));
        };
        if tot[..i]
            .iter()
            .any(|avant| dans_le(d.as_bytes(), avant.as_bytes()))
        {
            continue;
        }
        mesurer(lecteur, &noeud, avance, MAX_MESURE)?;
        // `mesurer` ajoute pour un dossier, et remplace pour un fichier.
        if noeud.genre == Genre::Dossier {
            total = avance.total;
        } else {
            total = total.saturating_add(noeud.size);
            avance.total = total;
        }
    }
    // Pour reprendre au bon endroit, chaque dossier doit être trié.
    let mut vus = Vus::default();
    let mut pile = vec![(volume.subtree, 1)];
    while let Some((arbre, niveau)) = pile.pop() {
        avance.dire(0)?;
        if let Some((rang, _)) = arbre.and_then(|a| lecteur.rang(&a, Sorte::Arbre)) {
            if vus.deja(rang) {
                continue;
            }
            vus.noter(rang);
        }
        // Illisible, il sera nommé.
        let Ok(mut lecture) = lecteur.arbre(arbre) else {
            continue;
        };
        let mut precedent = Vec::new();
        while let Ok(Some(noeud)) = lecture.suivant() {
            let Some(nom) = nom_lu(&noeud.name) else {
                continue;
            };
            if nom <= precedent {
                return Ok(Some("les noms de cette copie ne sont pas triés".into()));
            }
            if noeud.genre == Genre::Dossier && niveau < PROFONDEUR {
                pile.push((noeud.subtree, niveau + 1));
            }
            precedent = nom;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    use std::time::SystemTime;

    use super::*;
    use crate::support::Memoire;
    use crate::verrou::Verrou;
    use crate::{Choix, Copie, Origine, Support};

    /// Un volume, sa copie, et de quoi la rendre ailleurs.
    struct Essai {
        ici: PathBuf,
        support: Arc<Memoire>,
        id: String,
        tot: Vec<String>,
    }

    impl Drop for Essai {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.ici);
        }
    }

    fn fd(d: &Path) -> OwnedFd {
        fs::File::open(d).unwrap().into()
    }

    impl Essai {
        fn new(tot: &[&str], remplir: impl Fn(&Path)) -> Self {
            static SUIVANT: AtomicU32 = AtomicU32::new(0);
            let n = SUIVANT.fetch_add(1, Relaxed);
            // En mémoire si possible : ces essais écrivent beaucoup.
            let memoire = Path::new("/dev/shm");
            let ici = if memoire.is_dir() {
                memoire.to_owned()
            } else {
                std::env::temp_dir()
            };
            let ici = ici.join(format!("ruche-suite-{}-{n}", std::process::id()));
            let source = ici.join("source");
            fs::create_dir_all(&source).unwrap();
            remplir(&source);
            let support = Arc::new(Memoire::default());
            let mut depot = Depot::creer(support.clone(), "secret").unwrap();
            let mut copie = Copie::commencer(
                &mut depot,
                Origine {
                    machine: "m".into(),
                    service: "essai/web".into(),
                    date: SystemTime::now(),
                },
            )
            .unwrap();
            let choix = Choix {
                dossiers: Vec::new(),
                exclure: Vec::new(),
                base_uid: 0,
            };
            copie.dossier(fd(&source), "data", &choix).unwrap();
            let id = copie.finir().unwrap().id.to_string();
            Essai {
                ici,
                support,
                id,
                tot: tot.iter().map(|t| (*t).to_owned()).collect(),
            }
        }

        fn depot(&self) -> Depot {
            Depot::ouvrir(self.support.clone(), "secret").unwrap()
        }

        /// Avec son verrou : sinon chaque lecture attend pour poser le sien.
        fn tenu(&self) -> Depot {
            let mut d = self.depot();
            let v = Verrou::poser(d.support.clone(), d.cles.clone(), d.rythme, None);
            d.verrou = Some(v.unwrap());
            d
        }

        /// Où un essai peut monter un disque à lui.
        fn disque(&self) -> PathBuf {
            self.ici.join("disque")
        }

        fn sur(&self, nom: &str) -> PathBuf {
            let disque = self.disque();
            let d = if disque.is_dir() { &disque } else { &self.ici };
            d.join(nom)
        }

        fn volume(&self) -> PathBuf {
            self.sur("neuf")
        }

        fn atelier(&self) -> PathBuf {
            self.sur("atelier")
        }

        /// Fait le début dans un volume neuf.
        fn debut(&self, depot: &Depot) -> Debut {
            for d in [self.volume(), self.atelier()] {
                let _ = fs::remove_dir_all(&d);
                fs::create_dir(&d).unwrap();
            }
            depot
                .rendre_debut(
                    &self.id,
                    ("data", &self.tot),
                    (fd(&self.volume()), fd(&self.atelier())),
                    &|id| id,
                    &mut |_, _| ControlFlow::Continue(()),
                )
                .unwrap()
        }

        /// Continue, et s'arrête avant l'écriture `coupe`. Rend aussi le nombre
        /// d'écritures passées.
        fn suite(&self, depot: &Depot, coupe: usize) -> (Result<Progres, CoffreError>, usize) {
            let mut pas = 0;
            let r = self.avancer(depot, &mut |_| {
                if pas >= coupe {
                    return Err(CoffreError::Interrompu);
                }
                pas += 1;
                Ok(())
            });
            (r, pas)
        }

        fn avancer(&self, depot: &Depot, pas: Pas<'_>) -> Result<Progres, CoffreError> {
            depot.suivre(
                &self.id,
                ("data", &self.tot),
                (fd(&self.volume()), fd(&self.atelier())),
                &|id| id,
                &mut |_, _| ControlFlow::Continue(()),
                pas,
            )
        }

        /// Ce qu'une coupure de courant peut faire à ce qui n'est pas noté.
        fn sans_courant(&self) {
            let vider = |f: &Path| {
                if fs::symlink_metadata(f).unwrap().is_file() {
                    fs::File::create(f).unwrap();
                }
            };
            let neuf = self.atelier().join("etat.neuf");
            if neuf.exists() {
                vider(&neuf);
            }
            let etat = Etat::lire(&fd(&self.atelier())).unwrap();
            for lot in fs::read_dir(self.atelier()).unwrap() {
                let lot = lot.unwrap().path();
                let nom = lot.file_name().unwrap().to_str().unwrap();
                if nom.starts_with("lot-") && nom != nom_du_lot(etat.lot) {
                    for f in fs::read_dir(&lot).unwrap() {
                        let f = f.unwrap().path();
                        // Un nom de plus d'un fichier livré : son contenu est
                        // sur le disque depuis longtemps.
                        if fs::symlink_metadata(&f).unwrap().nlink() == 1 {
                            vider(&f);
                        }
                    }
                }
            }
        }
    }

    /// Une ligne par fichier, sans les dates des dossiers : elles changent
    /// quand un fichier y arrive.
    fn etat(d: &Path) -> BTreeMap<String, String> {
        fn suivre(d: &Path, racine: &Path, lignes: &mut BTreeMap<String, String>) {
            for e in fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                let m = fs::symlink_metadata(&p).unwrap();
                let mut ligne = format!("{:o} {} {}", m.mode(), m.uid(), m.gid());
                if m.is_symlink() {
                    ligne += &format!(" {:?} {}", fs::read_link(&p).unwrap(), m.mtime());
                } else if m.is_file() {
                    let contenu = String::from_utf8(fs::read(&p).unwrap()).unwrap();
                    ligne += &format!(" {contenu:?} {}.{}", m.mtime(), m.mtime_nsec());
                }
                let nom = p.strip_prefix(racine).unwrap();
                lignes.insert(nom.to_str().unwrap().to_owned(), ligne);
                if m.is_dir() {
                    suivre(&p, racine, lignes);
                }
            }
        }
        let mut lignes = BTreeMap::new();
        suivre(d, d, &mut lignes);
        lignes
    }

    fn ecrire(p: PathBuf, contenu: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, contenu).unwrap();
    }

    fn peertube(v: &Path) {
        for f in [
            "config/a",
            "config/z/b",
            "videos/1",
            "videos/2",
            "videos/hd/3",
            "videos/hd/4",
        ] {
            ecrire(v.join(f), &format!("contenu de {f}"));
        }
        ecrire(v.join("videos/sub/vtt/5"), "sous-titres");
        ecrire(v.join("journal"), "");
        fs::create_dir(v.join("vide")).unwrap();
        fs::hard_link(v.join("config/a"), v.join("videos/a")).unwrap();
        fs::hard_link(v.join("videos/1"), v.join("videos/hd/un")).unwrap();
        fs::hard_link(v.join("videos/1"), v.join("videos/sub/un")).unwrap();
        fs::hard_link(v.join("videos/hd/3"), v.join("videos/hd/3bis")).unwrap();
        symlink("/etc/passwd", v.join("videos/lien")).unwrap();
        fs::set_permissions(v.join("videos/2"), fs::Permissions::from_mode(0o4751)).unwrap();
        chown(v.join("videos/2"), Some(12), Some(34)).unwrap();
        fs::set_permissions(v.join("videos/2"), fs::Permissions::from_mode(0o4751)).unwrap();
        chown(v.join("videos/hd"), Some(12), Some(34)).unwrap();
    }

    fn inode(p: PathBuf) -> u64 {
        fs::symlink_metadata(p).unwrap().ino()
    }

    #[test]
    fn app_starts_before_the_videos() {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.depot();
        let debut = e.debut(&depot);
        assert_eq!(
            (debut.rendu.fichiers, debut.reste_fichiers),
            (2, 11),
            "{debut:?}"
        );
        assert!(debut.entier.is_none() && debut.rendu.manquants.is_empty());
        let voulu = etat(&e.ici.join("source"));
        let vu = etat(&e.volume());
        // Tous les dossiers, avec leurs droits, et la configuration seulement.
        for (nom, ligne) in &voulu {
            let tot = nom.starts_with("config") || ligne.starts_with('4');
            assert_eq!(vu.get(nom), tot.then_some(ligne), "{nom}");
        }
        let mut vus = Vec::new();
        let fini = depot
            .rendre_suite(
                &e.id,
                ("data", &e.tot),
                (fd(&e.volume()), fd(&e.atelier())),
                &|id| id,
                &mut |f, o| {
                    vus.push((f, o));
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert!(fini.fini && fini.laisses == 0 && fini.manquants_total == 0);
        assert_eq!((fini.fichiers, fini.octets), (11, debut.reste_octets));
        assert_eq!(vus.last(), Some(&(11, debut.reste_octets)));
        assert_eq!(etat(&e.volume()), voulu);
        // Les seconds noms le sont encore, même d'un fichier déjà là au départ.
        let v = e.volume();
        assert_eq!(inode(v.join("config/a")), inode(v.join("videos/a")));
        assert_eq!(inode(v.join("videos/1")), inode(v.join("videos/sub/un")));
        assert_eq!(inode(v.join("videos/1")), inode(v.join("videos/hd/un")));
        assert_eq!(
            inode(v.join("videos/hd/3")),
            inode(v.join("videos/hd/3bis"))
        );
        // Une fois de trop ne fait rien.
        fs::remove_file(v.join("videos/2")).unwrap();
        assert!(e.suite(&depot, 0).0.unwrap().fini);
        assert!(!v.join("videos/2").exists());
    }

    /// L'application agit à chaque coupure possible, puis la suite reprend.
    /// `courant` : la machine s'éteint, au lieu du seul programme.
    fn a_chaque_coupure(courant: bool) {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.tenu();
        let voulu = etat(&e.ici.join("source"));
        e.debut(&depot);
        let (_, pas) = e.suite(&depot, usize::MAX);
        assert!(pas > 40, "{pas}");
        let v = e.volume();
        for coupe in 0..pas {
            e.debut(&depot);
            assert!(e.suite(&depot, coupe).0.is_err(), "{coupe}");
            if courant {
                e.sans_courant();
            }
            // Rien n'est jamais visible à moitié.
            let vu = etat(&v);
            for (nom, ligne) in &vu {
                assert_eq!(Some(ligne), voulu.get(nom), "{coupe} : {nom}");
            }
            // Un nom de plus d'un même fichier change avec lui : ne toucher que
            // des fichiers seuls.
            let mut attendu = voulu.clone();
            let seuls = [
                "videos/2",
                "videos/lien",
                "journal",
                "videos/hd/4",
                "videos/sub/vtt/5",
            ];
            let (arrives, absents): (Vec<&str>, Vec<&str>) =
                seuls.iter().partition(|f| vu.contains_key(**f));
            if let Some(f) = arrives.first() {
                fs::remove_file(v.join(f)).unwrap();
                attendu.remove(*f);
            }
            let mut poser = |f: &str| {
                let _ = fs::remove_file(v.join(f));
                fs::write(v.join(f), "à l'application").unwrap();
                attendu.insert(f.to_owned(), etat(&v)[f].clone());
            };
            if let Some(f) = arrives.get(1) {
                poser(f);
            }
            if let Some(f) = absents.first() {
                poser(f);
            }
            // Un second arrêt, puis jusqu'au bout.
            let _ = e.suite(&depot, coupe % 7);
            if courant {
                e.sans_courant();
            }
            let fini = e.suite(&depot, usize::MAX).0.unwrap();
            assert!(fini.fini && fini.manquants.is_empty(), "{coupe} : {fini:?}");
            assert_eq!(fini.fichiers, 11, "{coupe}");
            assert_eq!(etat(&v), attendu, "{coupe}");
            assert_eq!(inode(v.join("videos/1")), inode(v.join("videos/sub/un")));
            assert_eq!(inode(v.join("config/a")), inode(v.join("videos/a")));
        }
    }

    #[test]
    fn restart_in_the_middle_resumes() {
        a_chaque_coupure(false);
    }

    #[test]
    fn power_cut_anywhere_loses_nothing() {
        a_chaque_coupure(true);
    }

    fn plein() -> CoffreError {
        let cause = std::io::Error::from_raw_os_error(28);
        let fichier = "essai".to_owned();
        CoffreError::Ecriture { fichier, cause }
    }

    /// Le disque refuse une seule écriture, n'importe laquelle, puis répond de nouveau :
    /// tout arrive quand même.
    #[test]
    fn one_refused_write_loses_nothing() {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.tenu();
        let voulu = etat(&e.ici.join("source"));
        e.debut(&depot);
        let (_, pas) = e.suite(&depot, usize::MAX);
        let mut perdus = Vec::new();
        for refuse in 0..pas {
            e.debut(&depot);
            let mut vus = 0;
            let mut ou = String::new();
            let r = e.avancer(&depot, &mut |quoi| {
                vus += 1;
                if vus == refuse + 1 {
                    ou = quoi.to_owned();
                    return Err(plein());
                }
                Ok(())
            });
            assert!(r.is_err(), "{refuse} : {ou}");
            let fini = e.suite(&depot, usize::MAX).0.unwrap();
            assert!(fini.fini, "{refuse}");
            if etat(&e.volume()) != voulu || fini.laisses > 0 {
                perdus.push(format!("{refuse} {ou}"));
            }
        }
        assert!(perdus.is_empty(), "perdus après : {perdus:?}");
    }

    /// Un lot n'est nommé dans `etat` qu'une fois ses fichiers sur le disque.
    #[test]
    fn batch_reaches_the_disk_before_it_is_named() {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.tenu();
        e.debut(&depot);
        let mut ecrit_a = None;
        let mut notes = 0;
        let r = e.avancer(&depot, &mut |quoi| {
            let gardes = GARDES.with(Cell::get);
            match quoi {
                "fichier" | "livrer" => ecrit_a = Some(gardes),
                "etat" => {
                    notes += 1;
                    assert!(ecrit_a.is_none_or(|a| gardes > a), "{notes}");
                }
                _ => {}
            }
            Ok(())
        });
        assert!(r.unwrap().fini && notes > 3);
    }

    /// Ce que l'application a refusé reste compté, même après une coupure.
    #[test]
    fn what_the_app_refused_is_counted_through_any_cut() {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.tenu();
        let v = e.volume();
        let debut = || {
            e.debut(&depot);
            fs::remove_dir_all(v.join("videos/hd")).unwrap();
            fs::write(v.join("videos/2"), "à l'application").unwrap();
        };
        debut();
        let (_, pas) = e.suite(&depot, usize::MAX);
        for coupe in 0..pas {
            debut();
            assert!(e.suite(&depot, coupe).0.is_err(), "{coupe}");
            e.sans_courant();
            let fini = e.suite(&depot, usize::MAX).0.unwrap();
            assert_eq!((fini.laisses, fini.disparus_total), (1, 4), "{coupe}");
            assert_eq!(fini.disparus, ["data/videos/hd"], "{coupe}");
        }
    }

    /// Un vrai disque plein : l'application le remplit pendant qu'un lot se note.
    #[test]
    #[ignore = "root : monte un petit tmpfs"]
    fn full_disk_loses_nothing() {
        let monter = |commande: &str, args: &[&str]| {
            let mut c = std::process::Command::new(commande);
            assert!(c.args(args).status().unwrap().success(), "{commande}");
        };
        // Des noms longs : la liste d'un lot prend deux pages, sans eux une seule.
        let long = vec!["n".repeat(200); 9].join("/");
        let e = Essai::new(&["data/config"], |v| {
            peertube(v);
            for i in 0..5 {
                ecrire(v.join(&long).join(i.to_string()), "au fond");
            }
        });
        fs::create_dir(e.disque()).unwrap();
        let disque = e.disque();
        let disque = disque.to_str().unwrap();
        monter("mount", &["-t", "tmpfs", "-o", "size=1m", "tmpfs", disque]);
        let depot = e.tenu();
        let voulu = etat(&e.ici.join("source"));
        let fait = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut refuses = 0;
            for tour in 1.. {
                e.debut(&depot);
                let gros = e.volume().join("gros");
                let mut notes = 0;
                let r = e.avancer(&depot, &mut |quoi| {
                    notes += usize::from(quoi == "etat");
                    if quoi == "etat" && notes == tour {
                        let mut f = fs::File::create(&gros).unwrap();
                        while f.write_all(&[7; 4096]).is_ok() {}
                        // Il reste une page.
                        let taille = f.metadata().unwrap().len();
                        f.set_len(taille - 4096).unwrap();
                    }
                    Ok(())
                });
                if notes < tour {
                    assert!(refuses > 0 && r.is_ok(), "{tour}");
                    return;
                }
                refuses += usize::from(r.is_err());
                fs::remove_file(&gros).unwrap();
                let fini = e.suite(&depot, usize::MAX).0.unwrap();
                assert!(fini.fini && fini.laisses == 0, "{tour} : {fini:?}");
                assert_eq!(etat(&e.volume()), voulu, "{tour}");
            }
        }));
        monter("umount", &["-l", disque]);
        fait.unwrap();
    }

    /// Un dossier effacé, refait, déplacé ou remplacé par un lien : ce qu'il
    /// contenait ne revient pas, et rien ne sort du volume.
    #[test]
    fn hostile_app_never_redirects_a_file() {
        let e = Essai::new(&["data/config"], |v| {
            for d in ["efface", "refait", "lien", "fichier", "monte/lien"] {
                ecrire(v.join(d).join("f"), d);
            }
            ecrire(v.join("milieu/y/f"), "milieu");
            ecrire(v.join("milieu/y/z/f"), "milieu");
            ecrire(v.join("intact/f"), "intact");
            ecrire(v.join("config/a"), "a");
        });
        let depot = e.depot();
        let (v, dehors) = (e.volume(), e.ici.join("dehors"));
        fs::create_dir_all(dehors.join("y/z")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        e.debut(&depot);
        for d in ["efface", "refait", "lien", "fichier", "monte/lien"] {
            fs::remove_dir(v.join(d)).unwrap();
        }
        // Un lien au milieu du chemin, vers un dossier plus vieux qui a la suite.
        fs::remove_dir_all(v.join("milieu")).unwrap();
        symlink(&dehors, v.join("milieu")).unwrap();
        fs::create_dir(v.join("refait")).unwrap();
        symlink(&dehors, v.join("lien")).unwrap();
        symlink("../../dehors", v.join("monte/lien")).unwrap();
        fs::write(v.join("fichier"), "").unwrap();
        let fini = e.suite(&depot, usize::MAX).0.unwrap();
        assert!(fini.fini && fini.laisses == 0, "{fini:?}");
        // Dit, et pas seulement compté.
        assert_eq!(fini.disparus_total, 7, "{fini:?}");
        let voulus = [
            "data/efface",
            "data/fichier",
            "data/lien",
            "data/milieu/y",
            "data/milieu/y/z",
            "data/monte/lien",
            "data/refait",
        ];
        assert_eq!(fini.disparus, voulus);
        let sortis = etat(&dehors).into_keys().collect::<Vec<_>>();
        assert_eq!(sortis, ["y", "y/z"], "rien n'est écrit hors du volume");
        assert_eq!(fs::read_dir(v.join("refait")).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(v.join("intact/f")).unwrap(), "intact");
    }

    /// Le support ne répond plus : tout attend. Un morceau refusé à chaque
    /// reprise finit par manquer, et lui seul.
    #[test]
    fn unplugged_disk_waits_and_a_bad_block_does_not() {
        let e = Essai::new(&["data/config"], peertube);
        let depot = e.depot();
        e.debut(&depot);
        let cache = std::mem::take(&mut *e.support.fichiers.lock().unwrap());
        for _ in 0..5 {
            assert!(e.suite(&depot, usize::MAX).0.is_err());
        }
        assert_eq!(etat(&e.volume()).len(), 9);
        *e.support.fichiers.lock().unwrap() = cache;
        assert!(e.suite(&depot, usize::MAX).0.unwrap().manquants.is_empty());
        let voulu = etat(&e.ici.join("source"));
        assert_eq!(etat(&e.volume()), voulu);
        let depot = e.tenu();
        let paquets = e.support.lister("data").unwrap();
        let mut passes = 0;
        for (nom, _) in paquets {
            e.debut(&depot);
            let nom = format!("data/{nom}");
            let paquet = e.support.fichiers.lock().unwrap().remove(&nom).unwrap();
            let mut arrets = 0;
            let fini = loop {
                match e.suite(&depot, usize::MAX).0 {
                    Ok(fini) => break Some(fini),
                    // Sans la liste des fichiers, la suite attend toujours.
                    Err(_) if arrets == 40 => break None,
                    Err(_) => arrets += 1,
                }
            };
            e.support.fichiers.lock().unwrap().insert(nom, paquet);
            if let Some(fini) = fini {
                assert!(arrets >= 2 && fini.manquants_total > 0, "{arrets} {fini:?}");
                passes += 1;
            }
            for (f, ligne) in etat(&e.volume()) {
                assert_eq!(Some(&ligne), voulu.get(&f), "{f}");
            }
        }
        assert!(passes > 0);
    }

    #[test]
    fn walk_order_puts_files_before_folders() {
        let o = |a, ad, b, bd| ordre((a, ad), (b, bd));
        assert_eq!(o(b"z", false, b"a", true), Ordering::Less);
        assert_eq!(o(b"a/z", false, b"a", true), Ordering::Greater);
        assert_eq!(o(b"a/z", false, b"a/b/c", false), Ordering::Less);
        assert_eq!(o(b"a-b/c", false, b"a/c", false), Ordering::Greater);
        assert_eq!(o(b"b", false, b"b", false), Ordering::Equal);
    }

    /// Ce que la copie n'a pas ne laisse pas partir l'application sans le dire.
    #[test]
    fn a_folder_missing_from_the_copy_restores_everything_first() {
        let e = Essai::new(&["data/config", "data/absent"], peertube);
        let debut = e.debut(&e.depot());
        assert!(debut.entier.is_some_and(|r| r.contains("data/absent")));
        assert_eq!((debut.reste_fichiers, debut.rendu.fichiers), (0, 12));
        assert_eq!(etat(&e.volume()), etat(&e.ici.join("source")));
    }
}
