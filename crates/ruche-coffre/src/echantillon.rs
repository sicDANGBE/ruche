//! Récupérer une part des fichiers d'une copie, et la comparer à ce que la copie annonce.
//!
//! Jamais au volume : il a changé depuis, et ce n'est pas une erreur.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use serde::{Deserialize, Serialize};

use crate::arbre::{Genre, nom_lu};
use crate::index::Place;
use crate::lecteur::Lecteur;
use crate::menage::est_abime;
use crate::relecture::REPOS;
use crate::{CoffreError, Depot, Empreinte, NonCopie, Sorte};

/// Un fichier ne prend pas plus que cette part de ce qui est lu : il en faut plusieurs.
const PART: u64 = 8;
/// Fichiers tirés, au plus : chacun peut coûter une lecture à part.
const TIRES: usize = 2_000;
/// Deux morceaux aussi proches se lisent d'un coup, et autant au plus.
const ECART: u64 = 16 << 10;
const TRANCHE: u64 = 4 << 20;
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
    /// Fichiers vus dans la copie, et taille de tous.
    pub sur: (u64, u64),
    /// Taille de ceux des dossiers demandés. Rien : la copie a trop de dossiers pour les
    /// parcourir tous.
    pub dedans: Option<u64>,
    /// Octets lus pour cela, dossiers compris.
    pub lus: u64,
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
    /// ses arbres : empreintes et tailles. 3 % de la copie au plus, et jamais plus de `max`
    /// octets lus en tout ; si rien n'est aussi petit, un seul morceau. D'un gros fichier,
    /// une part suffit. Mesure en passant ces `dossiers`, `volume/chemin`. `suivi` : octets
    /// récupérés, sur combien, et lus.
    pub fn prelever(
        &self,
        id: &str,
        graine: u64,
        max: u64,
        dossiers: &[String],
        suivi: &mut dyn FnMut(u64, u64, u64) -> ControlFlow<()>,
    ) -> Result<Preleve, CoffreError> {
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, racine) = self.instantane(id)?;
        lecteur.serrer(max);
        let permis = max;
        let max = max.min(instantane.octets / 100 * 3 + instantane.octets % 100 * 3 / 100);
        let mut p = Preleve::default();
        // Les plus petits tirages gagnent ; le dernier part quand il y en a trop.
        let mut tires: BTreeMap<(u64, Vec<u8>), Tire> = BTreeMap::new();
        let mut total = 0;
        // Plus gros que tout ce qui est permis : il ne sert que s'il n'y a rien d'autre.
        let mut trop_gros: Option<(u64, Tire)> = None;
        let mut pile = vec![(racine, Vec::new(), 1)];
        let (mut tout, mut dedans) = (true, 0);
        // Une pause par paquet qui se lit mal, et une pour tous les dossiers.
        let mut repose = None;
        while let Some((arbre, chemin, niveau)) = pile.pop() {
            if suivi(0, max, lecteur.lus()).is_break() {
                return Err(CoffreError::Annule);
            }
            // Les listes de dossiers prennent la moitié au plus.
            if lecteur.lus() >= permis / 2 && p.sur.0 > 0 {
                tout = false;
                break;
            }
            let lu = lecteur.arbre(Some(arbre)).or_else(|_| {
                if repose.replace(u32::MAX).is_none() {
                    std::thread::sleep(REPOS);
                }
                lecteur.arbre(Some(arbre))
            });
            let mut lecture = match lu {
                Ok(l) => l,
                Err(e) => {
                    p.differe(&lecteur, Some(&chemin), &arbre, Sorte::Arbre, e)?;
                    continue;
                }
            };
            let mut sous_dossiers = Vec::new();
            while let Ok(Some(noeud)) = lecture.suivant() {
                let nom = nom_lu(&noeud.name).unwrap_or_else(|| noeud.name.clone().into_bytes());
                let ici = [&chemin[..], b"/", &nom].concat();
                if let Some(sous) = noeud.subtree
                    && niveau < PROFONDEUR
                {
                    sous_dossiers.push((sous, ici, niveau + 1));
                    continue;
                }
                let contenu = noeud.content.unwrap_or_default();
                if noeud.genre != Genre::Fichier || contenu.is_empty() {
                    continue;
                }
                p.sur.0 += 1;
                p.sur.1 += noeud.size;
                if dossiers.iter().any(|d| dans(&ici, d)) {
                    dedans += noeud.size;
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
            // S'il faut s'arrêter avant la fin, ce ne sera pas toujours aux mêmes.
            if !sous_dossiers.is_empty() {
                let debut = tirer(graine, &chemin) % sous_dossiers.len() as u64;
                sous_dossiers.rotate_left(debut as usize);
            }
            pile.extend(sous_dossiers);
        }
        p.dedans = tout.then_some(dedans);
        if !tout {
            p.sur.1 = instantane.octets;
        }
        let seul = trop_gros.filter(|_| tires.is_empty()).map(|(_, t)| t);
        let mut tires: Vec<Tire> = tires.into_values().chain(seul).collect();
        // Du plus petit tirage au plus grand : les derniers laissent la place.
        let permis = permis.saturating_sub(lecteur.lus());
        let mut lectures = ranger(&lecteur, &tires);
        while tires.len() > 1 && lectures.iter().map(|l| l.fin - l.debut).sum::<u64>() > permis {
            tires.truncate(tires.len() - tires.len().div_ceil(10));
            lectures = ranger(&lecteur, &tires);
        }
        let total = tires.iter().map(|t| t.octets).sum();
        // Pour chaque fichier : ce qui en est lu, et si tout va bien.
        let mut etats = vec![(0, true); tires.len()];
        for l in lectures {
            if suivi(p.octets, total, lecteur.lus()).is_break() {
                return Err(CoffreError::Annule);
            }
            lecteur.tenir();
            let tranche = match l.fin {
                0 => None,
                fin => lecteur.tranche(l.paquet, l.debut, fin - l.debut).ok(),
            };
            for (n, id, place) in l.morceaux {
                let lu = tranche.as_ref().zip(place).and_then(|(t, place)| {
                    let ici = (Sorte::Donnees, place);
                    lecteur.dans_la_tranche(&id, ici, (t, l.debut)).ok()
                });
                let lu = match lu {
                    Some(clair) => Ok(clair.len()),
                    // Une panne passagère ne compte pas, et il est peut-être rangé ailleurs.
                    None => {
                        if place.is_some() && repose.replace(l.paquet) != Some(l.paquet) {
                            std::thread::sleep(REPOS);
                        }
                        lecteur.morceau(&id).map(<[u8]>::len)
                    }
                };
                match lu {
                    Ok(octets) => {
                        etats[n].0 += octets as u64;
                        p.octets += octets as u64;
                    }
                    Err(e) => {
                        let chemin = etats[n].1.then_some(&tires[n].chemin[..]);
                        etats[n].1 = false;
                        p.differe(&lecteur, chemin, &id, Sorte::Donnees, e)?;
                    }
                }
            }
        }
        for (t, (lus, bon)) in tires.iter().zip(etats) {
            if bon && t.entier.is_some_and(|taille| taille != lus) {
                p.dire(&t.chemin, "le contenu n'a pas la taille annoncée".into());
            }
        }
        p.fichiers = tires.len() as u64;
        p.lus = lecteur.lus();
        Ok(p)
    }
}

/// Un bout de paquet à lire d'un coup ; `fin` à zéro : rien, l'index ne connaît pas ses
/// morceaux.
struct Tranche {
    paquet: u32,
    debut: u64,
    fin: u64,
    /// Rang du fichier, puis le morceau et sa place.
    morceaux: Vec<(usize, Empreinte, Option<Place>)>,
}

/// Ce qu'il faut lire pour ces fichiers, dans l'ordre du disque : lus un par un, ils
/// feraient relire cent fois les mêmes paquets.
fn ranger(lecteur: &Lecteur<'_>, tires: &[Tire]) -> Vec<Tranche> {
    let index = lecteur.index();
    let mut voulus = Vec::new();
    for (n, t) in tires.iter().enumerate() {
        for id in &t.morceaux {
            let place = index.places(id).find(|(s, _)| *s == Sorte::Donnees);
            voulus.push((n, *id, place.map(|p| p.1)));
        }
    }
    voulus.sort_by_key(|(_, _, p)| p.map(|p| (p.paquet, p.debut)));
    let mut tranches: Vec<Tranche> = Vec::new();
    for v in voulus {
        let (paquet, debut, fin) = v.2.map_or((u32::MAX, 0, 0), |p| {
            let debut = u64::from(p.debut);
            (p.paquet, debut, debut + u64::from(p.taille))
        });
        match tranches.last_mut() {
            Some(t)
                if t.paquet == paquet
                    && debut <= t.fin + ECART
                    && (fin <= t.fin || fin - t.debut <= TRANCHE) =>
            {
                t.fin = t.fin.max(fin);
                t.morceaux.push(v);
            }
            _ => tranches.push(Tranche {
                paquet,
                debut,
                fin,
                morceaux: vec![v],
            }),
        }
    }
    tranches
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

    /// Un morceau abîmé ou absent. Sans `chemin`, ce fichier est déjà dit. Toute autre erreur vient du disque, et arrête.
    fn differe(
        &mut self,
        lecteur: &Lecteur<'_>,
        chemin: Option<&[u8]>,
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
        // Le refus d'un disque qui ne rend plus rien ne dit rien de ce fichier.
        let refus = matches!(e, CoffreError::Support { .. });
        if (!manque && !est_abime(&e)) || (refus && !lecteur.repond()) {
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
        if let Some(chemin) = chemin {
            self.dire(chemin, e.to_string());
        }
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
