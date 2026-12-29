//! Récupérer une part des fichiers d'une copie, et la comparer à ce que la copie annonce.
//!
//! Jamais au volume : il a changé depuis, et ce n'est pas une erreur.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use serde::{Deserialize, Serialize};

use crate::arbre::{Genre, nom_lu};
use crate::lecteur::Lecteur;
use crate::menage::est_abime;
use crate::{CoffreError, Depot, Empreinte, NonCopie, Sorte};

/// Un fichier ne prend pas plus que cette part de ce qui est lu : il en faut plusieurs.
const PART: u64 = 8;
/// Fichiers tirés, au plus.
const TIRES: usize = 10_000;
/// Ce qui ne va pas, nommé au plus.
const NOMMES: usize = 100;
/// Dossiers l'un dans l'autre, au plus.
const PROFONDEUR: usize = 512;

/// Ce que donne un tirage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preleve {
    /// Fichiers tirés, en entier ou en partie.
    pub fichiers: u64,
    /// Octets récupérés.
    pub octets: u64,
    /// Fichiers de la copie, et leur taille.
    pub sur: (u64, u64),
    /// Taille de ceux des dossiers demandés.
    pub dedans: u64,
    /// Ce qui ne correspond pas à ce que la copie annonce.
    pub differents: Vec<NonCopie>,
    /// Paquets à regarder de près.
    pub paquets: Vec<Empreinte>,
}

/// Part d'un fichier.
struct Tire {
    chemin: Vec<u8>,
    morceaux: Vec<Empreinte>,
    octets: u64,
    /// Taille annoncée, s'il est pris en entier.
    entier: Option<u64>,
}

impl Depot {
    /// Récupère des fichiers de la copie `id` tirés au sort par `graine`, et les compare à
    /// ses arbres : empreintes et tailles. `max` octets ou 3 % de la copie au plus ; si rien
    /// n'est aussi petit, un seul morceau. D'un gros fichier, une part suffit. Mesure en
    /// passant ces `dossiers`, `volume/chemin`.
    pub fn prelever(
        &self,
        id: &str,
        graine: u64,
        max: u64,
        dossiers: &[String],
        suivi: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<Preleve, CoffreError> {
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, racine) = self.instantane(id)?;
        let max = max.min(instantane.octets / 100 * 3 + instantane.octets % 100 * 3 / 100);
        let mut p = Preleve::default();
        // Les plus petits tirages gagnent ; le dernier part quand il y en a trop.
        let mut tires: BTreeMap<(u64, Vec<u8>), Tire> = BTreeMap::new();
        let mut total = 0;
        // Plus gros que tout ce qui est permis : il ne sert que s'il n'y a rien d'autre.
        let mut trop_gros: Option<(u64, Tire)> = None;
        let mut pile = vec![(racine, Vec::new(), 1)];
        while let Some((arbre, chemin, niveau)) = pile.pop() {
            if suivi(0, max).is_break() {
                return Err(CoffreError::Annule);
            }
            let mut lecture = match lecteur.arbre(Some(arbre)) {
                Ok(l) => l,
                Err(e) => {
                    p.differe(&lecteur, &chemin, &arbre, Sorte::Arbre, e)?;
                    continue;
                }
            };
            while let Ok(Some(noeud)) = lecture.suivant() {
                let nom = nom_lu(&noeud.name).unwrap_or_else(|| noeud.name.clone().into_bytes());
                let ici = [&chemin[..], b"/", &nom].concat();
                if let Some(sous) = noeud.subtree
                    && niveau < PROFONDEUR
                {
                    pile.push((sous, ici, niveau + 1));
                    continue;
                }
                let contenu = noeud.content.unwrap_or_default();
                if noeud.genre != Genre::Fichier || contenu.is_empty() {
                    continue;
                }
                p.sur.0 += 1;
                p.sur.1 += noeud.size;
                if dossiers.iter().any(|d| dans(&ici, d)) {
                    p.dedans += noeud.size;
                }
                let tirage = tirer(graine, &ici);
                let trop = |t: &BTreeMap<_, _>, total| t.len() >= TIRES || total >= max;
                let perd = tires.last_key_value().is_some_and(|(k, _)| k.0 <= tirage);
                if trop(&tires, total) && perd {
                    continue;
                }
                let tire = prendre(&lecteur, ici, &contenu, noeud.size, (max / PART, tirage));
                if tire.octets > max {
                    if trop_gros.as_ref().is_none_or(|(t, _)| tirage < *t) {
                        trop_gros = Some((tirage, tire));
                    }
                    continue;
                }
                total += tire.octets;
                tires.insert((tirage, tire.chemin.clone()), tire);
                while total > max || tires.len() > TIRES {
                    total -= tires.pop_last().map_or(0, |(_, t)| t.octets);
                }
            }
        }
        let seul = trop_gros.filter(|_| tires.is_empty()).map(|(_, t)| t);
        total += seul.as_ref().map_or(0, |t| t.octets);
        for t in tires.into_values().chain(seul) {
            let mut lus = 0;
            for m in &t.morceaux {
                if suivi(p.octets, total).is_break() {
                    return Err(CoffreError::Annule);
                }
                lecteur.tenir();
                match lecteur.morceau(m) {
                    Ok(octets) => lus += octets.len() as u64,
                    Err(e) => {
                        p.differe(&lecteur, &t.chemin, m, Sorte::Donnees, e)?;
                        break;
                    }
                }
            }
            p.fichiers += 1;
            p.octets += lus;
            let bon = p
                .differents
                .last()
                .is_none_or(|d| d.chemin != texte(&t.chemin));
            if bon && t.entier.is_some_and(|taille| taille != lus) {
                p.dire(&t.chemin, "le contenu n'a pas la taille annoncée".into());
            }
        }
        Ok(p)
    }
}

fn texte(chemin: &[u8]) -> String {
    let chemin = chemin.strip_prefix(b"/").unwrap_or(chemin);
    String::from_utf8_lossy(chemin).into_owned()
}

impl Preleve {
    fn dire(&mut self, chemin: &[u8], raison: String) {
        if self.differents.len() < NOMMES {
            self.differents.push(NonCopie {
                chemin: texte(chemin),
                raison,
            });
        }
    }

    /// Un morceau abîmé ou absent. Toute autre erreur vient du disque, et arrête.
    fn differe(
        &mut self,
        lecteur: &Lecteur<'_>,
        chemin: &[u8],
        id: &Empreinte,
        sorte: Sorte,
        e: CoffreError,
    ) -> Result<(), CoffreError> {
        let absent = std::io::ErrorKind::NotFound;
        let manque = match &e {
            CoffreError::Inconnu(_) => true,
            CoffreError::Support { cause, .. } => cause.kind() == absent,
            _ => false,
        };
        if !manque && !est_abime(&e) {
            return Err(e);
        }
        let index = lecteur.index();
        let siens = index.places(id).filter(|(s, _)| *s == sorte);
        let siens = siens.filter_map(|(_, p)| index.paquet(p.paquet).copied());
        for p in siens {
            if self.paquets.len() < NOMMES && !self.paquets.contains(&p) {
                self.paquets.push(p);
            }
        }
        self.dire(chemin, e.to_string());
        Ok(())
    }
}

/// Vrai si `/volume/chemin` est `dossier`, ou dedans.
fn dans(chemin: &[u8], dossier: &str) -> bool {
    let reste = chemin.strip_prefix(b"/").unwrap_or(chemin);
    let reste = reste.strip_prefix(dossier.trim_matches('/').as_bytes());
    reste.is_some_and(|r| r.is_empty() || r[0] == b'/')
}

fn tirer(graine: u64, chemin: &[u8]) -> u64 {
    let e = Empreinte::de(&[&graine.to_be_bytes()[..], chemin].concat());
    let mut n = [0; 8];
    n.copy_from_slice(&e.octets()[..8]);
    u64::from_be_bytes(n)
}

/// Tout le fichier s'il est sous `max` octets, sinon des morceaux qui se suivent, d'un
/// endroit que le tirage choisit ; un au moins.
fn prendre(
    lecteur: &Lecteur<'_>,
    chemin: Vec<u8>,
    contenu: &[Empreinte],
    taille: u64,
    (max, tirage): (u64, u64),
) -> Tire {
    if taille <= max {
        return Tire {
            chemin,
            morceaux: contenu.to_vec(),
            octets: taille,
            entier: Some(taille),
        };
    }
    let debut = (tirage % contenu.len() as u64) as usize;
    let (mut morceaux, mut octets) = (Vec::new(), 0);
    for id in &contenu[debut..] {
        let ici = lecteur.rang(id, Sorte::Donnees).map_or(0, |r| r.1);
        if !morceaux.is_empty() && octets + ici > max {
            break;
        }
        octets += ici;
        morceaux.push(*id);
    }
    let entier = (morceaux.len() == contenu.len()).then_some(taille);
    Tire {
        chemin,
        morceaux,
        octets,
        entier,
    }
}
