//! Soigner un dépôt : retrouver ce qui ne s'y lit plus, et le reprendre d'une autre copie.
//!
//! Rien n'est jamais retiré ici. Un bon morceau s'ajoute dans un paquet neuf, l'index le
//! dit, puis ce paquet est relu. C'est le ménage qui, plus tard, passera l'ancien à la
//! corbeille, après avoir relu lui aussi ce qui le remplace. Coupé n'importe où, il reste
//! donc au pire un paquet de trop.
//!
//! L'autre dépôt a sa clé, et surtout sa découpe : le même gros fichier n'y a pas les mêmes
//! morceaux. Un morceau s'y cherche donc par son nom, puis par sa place dans un fichier. Il
//! n'est pris que si son contenu a la bonne empreinte : l'autre peut mentir sans rien gâter.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::arbre::{Genre, nom_lu};
use crate::carte::{Carte, Suivi, Touches};
use crate::corbeille::{ecrire_mauvais, lire_mauvais};
use crate::depot::INSTANTANES;
use crate::index::Place;
use crate::instantane::Vue;
use crate::lecteur::Lecteur;
use crate::menage::{Abime, est_abime};
use crate::paquet::chemin;
use crate::relecture::empreinte;
use crate::{CoffreError, Depot, Empreinte, MAX_MORCEAU, Sorte};

/// Places données pour un morceau, au plus.
const LIEUX: usize = 3;
/// Copies de l'autre dépôt où chacune est regardée, au plus.
const COPIES: usize = 8;

/// Où un morceau se trouve dans les fichiers copiés.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lieu {
    /// Machine copiée.
    pub machine: String,
    /// Service copié.
    pub service: String,
    /// Première et dernière copies qui l'ont.
    pub dates: (SystemTime, SystemTime),
    /// Chemin du fichier, étape par étape.
    pub chemin: Vec<Vec<u8>>,
    /// Début du morceau dans ce fichier.
    pub debut: u64,
}

/// Un morceau à retrouver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manque {
    /// Son empreinte.
    pub id: Empreinte,
    /// Contenu d'un fichier, ou description d'un dossier.
    pub sorte: Sorte,
    /// Sa taille en clair.
    pub taille: u64,
    /// Où il était. Vide pour un dossier : il ne se retrouve que par son empreinte.
    pub lieux: Vec<Lieu>,
}

/// Ce qu'un soin a donné.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Soin {
    /// Paquets abîmés, coupés ou absents.
    pub paquets: u64,
    /// Morceaux remis, d'une autre copie ou de ce qui se lisait encore ici.
    pub repris: u64,
    /// Leur taille.
    pub octets: u64,
    /// Ce qui ne se retrouve nulle part, par service.
    pub restent: Vec<Abime>,
    /// Copies dont le fichier ne se lit pas.
    pub copies: Vec<Empreinte>,
    /// Vrai si tout n'a pas pu être regardé cette fois.
    pub reste: bool,
}

/// Rend un morceau trouvé ailleurs, ou rien.
type Chercher<'a> = &'a mut dyn FnMut(&Manque) -> Result<Option<Vec<u8>>, CoffreError>;

/// Un morceau d'un paquet abîmé.
type Mal = (Empreinte, Sorte, Place);

impl Depot {
    /// Regarde de près ces paquets, ceux qui manquent, et ceux que l'on savait abîmés. Ce qui
    /// s'y lit encore est remis ailleurs si le paquet est perdu ; ce qui ne se lit plus est
    /// demandé à `chercher`. Ce que rien ne rend est noté : la prochaine copie qui l'a encore
    /// le renverra.
    ///
    /// `max` : octets regardés, puis octets remis, au plus.
    pub fn soigner(
        &mut self,
        suspects: &BTreeSet<Empreinte>,
        max: u64,
        chercher: Chercher<'_>,
        suivi: Suivi<'_>,
    ) -> Result<Soin, CoffreError> {
        self.support.sans_cache();
        self.verrouiller()?;
        let fait = self.soigner_tenu(suspects, max, chercher, suivi);
        // Même arrêté, ce qui est repris sert ; et le verrou est rendu.
        let neufs = self.index.paquets().len();
        let clos = self.cloturer();
        let (fait, avant) = fait?;
        clos?;
        for n in avant..neufs {
            if let Some(nom) = self.index.paquet(n as u32).copied() {
                self.relire_paquet(&nom)?
                    .then_some(())
                    .ok_or_else(|| CoffreError::Altere(chemin(&nom)))?;
            }
        }
        Ok(fait)
    }

    /// Vrai si ce paquet a l'empreinte de son nom.
    fn relire_paquet(&self, nom: &Empreinte) -> Result<bool, CoffreError> {
        let fichier = chemin(nom);
        let mut tout = |_: &[u8]| ControlFlow::Continue(());
        match empreinte(&*self.support, &fichier, &mut tout).map_err(crate::fichier::lu(&fichier)) {
            Ok(lue) => Ok(lue == *nom),
            Err(e) if est_abime(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Rend aussi le nombre de paquets d'avant.
    fn soigner_tenu(
        &mut self,
        suspects: &BTreeSet<Empreinte>,
        max: u64,
        chercher: Chercher<'_>,
        suivi: Suivi<'_>,
    ) -> Result<(Soin, usize), CoffreError> {
        let avant = self.index.paquets().len();
        let mut soin = Soin::default();
        let (connus, fichiers) = lire_mauvais(&*self.support, &self.cles)?;
        self.index.controler(&*self.support)?;
        self.index.reprendre_casses(&connus);
        let (perdus, a_sauver) = self.regarder(suspects, &connus, max, &mut soin, suivi)?;
        let mauvais = self.index.mauvais();
        // Une nuit écourtée n'oublie pas ce qu'elle n'a pas regardé.
        let mauvais: BTreeSet<_> = match soin.reste {
            true => mauvais.union(&connus).copied().collect(),
            false => mauvais,
        };
        if mauvais != connus {
            ecrire_mauvais(&*self.support, &self.cles, &mauvais, &fichiers)?;
        }
        let (vues, illisibles, _) = self.vues_lisibles()?;
        soin.copies = illisibles;
        if perdus.is_empty() && a_sauver.is_empty() {
            return Ok((soin, avant));
        }

        let vues: Vec<&Vue> = vues.iter().collect();
        let voulus: HashSet<(Empreinte, Sorte)> =
            perdus.iter().chain(&a_sauver).map(|m| (m.0, m.1)).collect();
        let cherche = |id: &_, sorte| voulus.contains(&(*id, sorte));
        let carte = Carte::dresser(self, suivi, &vues, true, cherche)?;
        // Avant d'écrire : les rangs vont changer.
        let copies = |m: &Mal| carte.copies(&self.index, &m.0, m.1);
        let a_sauver: Vec<Mal> = (a_sauver.into_iter())
            .filter(|m| !copies(m).is_empty())
            .collect();
        let mut manques = Vec::new();
        for m in &perdus {
            let siennes = copies(m);
            if !siennes.is_empty() {
                manques.push((self.manque(&carte, m)?, siennes));
            }
        }
        // Les arbres d'abord : un seul rend tout un dossier.
        manques.sort_by_key(|(m, _)| Reverse(m.sorte));

        for (id, sorte, place) in a_sauver {
            if suivi().is_break() {
                return Err(CoffreError::Annule);
            }
            let clair = self.a_sa_place(&id, (sorte, place))?;
            soin.octets += clair.len() as u64;
            soin.repris += 1;
            self.deposer(sorte, &clair)?;
        }
        let mut touches = Touches::default();
        for (m, copies) in manques {
            if suivi().is_break() {
                return Err(CoffreError::Annule);
            }
            if soin.octets + m.taille > max {
                soin.reste = true;
                continue;
            }
            let trouve = chercher(&m)?.filter(|c| Empreinte::de(c) == m.id);
            match trouve {
                Some(clair) => {
                    self.deposer(m.sorte, &clair)?;
                    soin.octets += clair.len() as u64;
                    soin.repris += 1;
                }
                None => {
                    for v in copies {
                        let service = if v.a_nous { &v.service[..] } else { "" };
                        touches.noter(service, m.id, v);
                    }
                }
            }
        }
        soin.restent = touches.finir();
        Ok((soin, avant))
    }

    fn a_sa_place(&self, id: &Empreinte, ici: (Sorte, Place)) -> Result<Vec<u8>, CoffreError> {
        self.lire(&self.index, id, ici, &mut |nom, p| {
            self.support.lire(nom, p.debut.into(), p.taille as usize)
        })
    }

    /// Lit les paquets douteux morceau par morceau. Rend ce qui ne se lit nulle part, puis ce
    /// qui ne se lit plus que dans un paquet perdu.
    fn regarder(
        &mut self,
        suspects: &BTreeSet<Empreinte>,
        connus: &BTreeSet<(Empreinte, Sorte, Empreinte)>,
        max: u64,
        soin: &mut Soin,
        suivi: Suivi<'_>,
    ) -> Result<(Vec<Mal>, Vec<Mal>), CoffreError> {
        let connus: HashSet<&Empreinte> = connus.iter().map(|c| &c.2).collect();
        let tailles = self.index.tailles();
        let mut contenus: BTreeMap<u32, Vec<Mal>> = BTreeMap::new();
        let mut total = 0;
        for (n, nom) in (0u32..).zip(self.index.paquets()) {
            let vise = nom.is_some_and(|nom| suspects.contains(&nom) || connus.contains(&nom));
            if tailles[n as usize] == 0 || !(vise || self.index.est_douteux(n)) {
                continue;
            }
            total += tailles[n as usize];
            if total > max && !contenus.is_empty() {
                soin.reste = true;
                break;
            }
            contenus.insert(n, vec![]);
        }
        if contenus.is_empty() {
            return Ok((vec![], vec![]));
        }
        for rang in 0..self.index.nombre() {
            let (id, sorte, place) = self.index.entree(rang);
            if let Some(c) = contenus.get_mut(&place.paquet) {
                c.push((id, sorte, place));
            }
        }
        let (mut perdus, mut a_sauver) = (Vec::new(), Vec::new());
        for (n, mut morceaux) in contenus {
            let douteux = self.index.est_douteux(n);
            morceaux.sort_unstable_by_key(|m| m.2.debut);
            let mut bon = true;
            for m in morceaux {
                if suivi().is_break() {
                    return Err(CoffreError::Annule);
                }
                let (id, sorte, place) = m;
                match self.a_sa_place(&id, (sorte, place)) {
                    Ok(_) if !douteux => continue,
                    Ok(_) => a_sauver.push(m),
                    Err(e) if parti(&e) || est_abime(&e) => {
                        bon = false;
                        self.index.noter_mauvais(id, sorte, n);
                        perdus.push(m);
                    }
                    Err(e) => return Err(e),
                }
            }
            if !douteux && bon {
                let nom = self.index.paquet(n).copied();
                bon = match nom {
                    Some(nom) => self.relire_paquet(&nom)?,
                    None => true,
                };
                if !bon {
                    self.index.noter_casse(n);
                }
            }
            soin.paquets += u64::from(douteux || !bon);
        }
        // Rangés deux fois, ils se lisent peut-être ailleurs.
        let mut seuls = |liste: Vec<Mal>| -> Result<Vec<Mal>, CoffreError> {
            let mut vus = HashSet::new();
            let mut restent = Vec::new();
            for m in liste {
                if vus.insert((m.0, m.1)) && !self.ailleurs(&m)? {
                    restent.push(m);
                }
            }
            Ok(restent)
        };
        let (perdus, a_sauver) = (seuls(perdus)?, seuls(a_sauver)?);
        // Un même morceau peut manquer ici, et se lire là : le second suffit.
        let sauves: HashSet<_> = a_sauver.iter().map(|m| (m.0, m.1)).collect();
        let perdus = perdus.into_iter().filter(|m| !sauves.contains(&(m.0, m.1)));
        Ok((perdus.collect(), a_sauver))
    }

    /// Vrai si ce morceau se lit dans un autre paquet, entier. Ceux où il ne se lit pas sont
    /// notés.
    fn ailleurs(&mut self, m: &Mal) -> Result<bool, CoffreError> {
        let (id, sorte, _) = *m;
        let places: Vec<Place> = (self.index.places(&id))
            .filter(|(s, _)| *s == sorte)
            .map(|(_, p)| p)
            .collect();
        for place in places {
            if self.index.est_douteux(place.paquet)
                || self.index.est_mauvais(&id, sorte, place.paquet)
            {
                continue;
            }
            match self.a_sa_place(&id, (sorte, place)) {
                Ok(_) => return Ok(true),
                Err(e) if parti(&e) || est_abime(&e) => {
                    self.index.noter_mauvais(id, sorte, place.paquet);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Dit où ce morceau était, dans les copies que montre la carte.
    fn manque(&self, carte: &Carte<'_>, m: &Mal) -> Result<Manque, CoffreError> {
        let (id, sorte, _) = *m;
        let taille = self.index.rang(&id, sorte).map_or(0, |(_, clair)| clair);
        let mut lieux = Vec::new();
        if sorte == Sorte::Donnees {
            let mut lecteur = Lecteur::new(self)?;
            for rangs in carte.chemins(&self.index, &id, LIEUX) {
                lieux.extend(self.lieu(&mut lecteur, carte, &rangs, &id));
            }
        }
        Ok(Manque {
            id,
            sorte,
            taille,
            lieux,
        })
    }

    /// Rien si un dossier du chemin ne se lit plus.
    fn lieu(
        &self,
        lecteur: &mut Lecteur<'_>,
        carte: &Carte<'_>,
        rangs: &[usize],
        id: &Empreinte,
    ) -> Option<Lieu> {
        let mut chemin = Vec::new();
        for deux in rangs.windows(2) {
            let enfant = self.index.entree(deux[1]).0;
            let mut arbre = lecteur.arbre(Some(self.index.entree(deux[0]).0)).ok()?;
            let noeud = loop {
                let n = arbre.suivant().ok()??;
                if n.subtree == Some(enfant) {
                    break n;
                }
            };
            chemin.push(nom_lu(&noeud.name)?);
        }
        let dossier = self.index.entree(*rangs.last()?).0;
        let mut arbre = lecteur.arbre(Some(dossier)).ok()?;
        loop {
            let noeud = arbre.suivant().ok()??;
            let mut debut = 0;
            for ici in noeud.content.iter().flatten() {
                if ici == id {
                    chemin.push(nom_lu(&noeud.name)?);
                    let racine = self.index.entree(*rangs.first()?).0;
                    let copies = carte.copies(&self.index, &racine, Sorte::Arbre);
                    let derniere = copies.iter().max_by_key(|v| v.date)?;
                    let siennes = copies.iter().filter(|v| v.service == derniere.service);
                    return Some(Lieu {
                        machine: derniere.machine.clone(),
                        service: derniere.service.clone(),
                        dates: (siennes.map(|v| v.date).min()?, derniere.date),
                        chemin,
                        debut,
                    });
                }
                debut += self.index.rang(ici, Sorte::Donnees)?.1;
            }
        }
    }

    /// Prépare ce dépôt à rendre des morceaux à un autre.
    pub fn chercheur(&self) -> Result<Chercheur<'_>, CoffreError> {
        Ok(Chercheur {
            lecteur: Lecteur::new(self)?,
            vues: self.vues_lisibles()?.0,
        })
    }
}

/// Le paquet n'est plus là.
fn parti(e: &CoffreError) -> bool {
    let absent = std::io::ErrorKind::NotFound;
    matches!(e, CoffreError::Support { cause, .. } if cause.kind() == absent)
}

/// Cherche dans un dépôt les morceaux d'un autre, sans rien y changer.
pub struct Chercheur<'d> {
    lecteur: Lecteur<'d>,
    vues: Vec<Vue>,
}

impl std::fmt::Debug for Chercheur<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chercheur").finish_non_exhaustive()
    }
}

impl Chercheur<'_> {
    /// Le contenu de ce morceau, si une copie d'ici l'a. Son empreinte est contrôlée. Une
    /// erreur : ce dépôt ne répond plus.
    pub fn trouver(&mut self, m: &Manque) -> Result<Option<Vec<u8>>, CoffreError> {
        match self.lecteur.morceau(&m.id) {
            Ok(clair) => return Ok(Some(clair.to_vec())),
            Err(e) => passer(e)?,
        }
        if m.sorte != Sorte::Donnees || m.taille > MAX_MORCEAU as u64 {
            return Ok(None);
        }
        for lieu in &m.lieux {
            let mut proches: Vec<&Vue> = (self.vues.iter())
                .filter(|v| v.service == lieu.service && v.machine == lieu.machine)
                .collect();
            // La plus proche des copies qui l'avaient a le plus de chances de l'avoir aussi.
            proches.sort_by_key(|v| {
                let apres = v.date.duration_since(lieu.dates.1).unwrap_or_default();
                let avant = lieu.dates.0.duration_since(v.date).unwrap_or_default();
                (apres.max(avant), Reverse(v.date))
            });
            let racines: Vec<Empreinte> = proches.iter().take(COPIES).map(|v| v.arbre).collect();
            let mut vus = HashSet::new();
            for racine in racines {
                match self.dans(racine, lieu, m, &mut vus) {
                    Ok(Some(clair)) => return Ok(Some(clair)),
                    Ok(None) => {}
                    Err(e) => passer(e)?,
                }
            }
        }
        Ok(None)
    }

    /// Lit le même endroit du même fichier dans cette copie. `vus` : contenus déjà essayés.
    fn dans(
        &mut self,
        racine: Empreinte,
        lieu: &Lieu,
        m: &Manque,
        vus: &mut HashSet<Vec<Empreinte>>,
    ) -> Result<Option<Vec<u8>>, CoffreError> {
        let mut arbre = Some(racine);
        let mut noeud = None;
        for nom in &lieu.chemin {
            noeud = self.lecteur.arbre(arbre)?.chercher(nom);
            arbre = noeud.as_ref().and_then(|n| n.subtree);
            if noeud.is_none() {
                return Ok(None);
            }
        }
        let Some(noeud) = noeud.filter(|n| n.genre == Genre::Fichier) else {
            return Ok(None);
        };
        let fin = lieu.debut.saturating_add(m.taille);
        let (mut ici, mut morceaux) = (0u64, Vec::new());
        for id in noeud.content.iter().flatten() {
            let Some((_, taille)) = self.lecteur.rang(id, Sorte::Donnees) else {
                return Ok(None);
            };
            if ici < fin && ici + taille > lieu.debut {
                morceaux.push((*id, ici));
            }
            ici += taille;
        }
        if ici < fin || !vus.insert(morceaux.iter().map(|x| x.0).collect()) {
            return Ok(None);
        }
        let mut clair = Vec::with_capacity(m.taille as usize);
        for (id, ici) in morceaux {
            let octets = self.lecteur.morceau(&id)?;
            let de = lieu.debut.saturating_sub(ici) as usize;
            let a = (fin - ici).min(octets.len() as u64) as usize;
            clair.extend_from_slice(octets.get(de..a).unwrap_or_default());
        }
        Ok((Empreinte::de(&clair) == m.id).then_some(clair))
    }
}

/// Ce morceau-là ne se lit pas ici ; d'autres, peut-être.
fn passer(e: CoffreError) -> Result<(), CoffreError> {
    match e {
        CoffreError::Inconnu(_) => Ok(()),
        e if parti(&e) || est_abime(&e) => Ok(()),
        e => Err(e),
    }
}

/// Paquets que ces noms de fichiers désignent, puis ce qui n'en est pas.
pub fn paquets(noms: &BTreeSet<String>) -> (BTreeSet<Empreinte>, Vec<String>) {
    let (mut paquets, mut autres) = (BTreeSet::new(), Vec::new());
    for nom in noms {
        let id = nom.strip_prefix("data/").and_then(|n| n.split_once('/'));
        match id.and_then(|(_, id)| Empreinte::lire(id)) {
            Some(id) => drop(paquets.insert(id)),
            // Une copie se dit par son service, ou à part.
            None if nom.starts_with(INSTANTANES) => {}
            None => autres.push(nom.clone()),
        }
    }
    (paquets, autres)
}
