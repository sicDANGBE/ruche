//! Où se trouve chaque morceau : l'index en mémoire, et ses fichiers.
//!
//! À 2 To, un dépôt compte 1,5 million de morceaux. Ils tiennent dans un
//! tableau trié de 72 Mio ; une table de hachage en prendrait le double. Seuls
//! les morceaux neufs, pas encore dans un fichier d'index, sont dans une table.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::chiffre::{Cles, SURPOIDS};
use crate::fichier::{noms, ranger, relire, sur};
use crate::paquet;
use crate::{CoffreError, Empreinte, Sorte, Support};

/// Morceaux par fichier d'index, au plus.
pub(crate) const PAR_FICHIER: usize = 50_000;
/// Paquets par fichier d'index, au plus : 1 Gio. Une copie coupée reprend au
/// dernier index écrit.
const PAQUETS_PAR_FICHIER: usize = 64;
/// Plus gros fichier d'index lu. Celui de 50 000 morceaux fait 9 Mio en clair.
const MAX_FICHIER: usize = 64 << 20;
const DOSSIER: &str = "index";

/// Place d'un morceau dans un paquet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    /// Numéro du paquet, donné par `Index`.
    pub(crate) paquet: u32,
    pub(crate) debut: u32,
    /// Taille chiffrée.
    pub(crate) taille: u32,
    /// Taille en clair ; 0 si le morceau n'est pas compressé.
    pub(crate) clair: u32,
}

/// Un morceau de l'index, en 48 octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Morceau {
    id: Empreinte,
    /// Sorte dans le bit de poids fort, numéro du paquet dans les autres :
    /// trier range donc par morceau, puis par sorte.
    sorte_paquet: u32,
    debut: u32,
    taille: u32,
    clair: u32,
}

const _: () = assert!(size_of::<Morceau>() == 48);
const ARBRE: u32 = 1 << 31;

impl Morceau {
    fn new(id: Empreinte, sorte: Sorte, place: Place) -> Self {
        let bit = if sorte == Sorte::Arbre { ARBRE } else { 0 };
        Morceau {
            id,
            sorte_paquet: bit | place.paquet,
            debut: place.debut,
            taille: place.taille,
            clair: place.clair,
        }
    }

    fn sorte(&self) -> Sorte {
        if self.sorte_paquet & ARBRE == 0 {
            Sorte::Donnees
        } else {
            Sorte::Arbre
        }
    }

    fn place(&self) -> Place {
        Place {
            paquet: self.sorte_paquet & !ARBRE,
            debut: self.debut,
            taille: self.taille,
            clair: self.clair,
        }
    }
}

/// Morceau d'un paquet, dans l'ordre du paquet.
pub(crate) type Contenu = Vec<(Empreinte, Place)>;

/// Index d'un dépôt ouvert.
#[derive(Debug, Default)]
pub(crate) struct Index {
    /// Nom de chaque paquet, par numéro. Un paquet encore ouvert n'en a pas.
    paquets: Vec<Option<Empreinte>>,
    tries: Vec<Morceau>,
    neufs: HashMap<(Empreinte, Sorte), Place>,
    /// Paquets écrits, absents de tout fichier d'index.
    a_ecrire: Vec<(u32, Sorte, Contenu)>,
    en_attente: usize,
    /// Arbres trouvés abîmés : à réécrire s'ils reviennent.
    abimes: HashSet<Empreinte>,
    /// Paquets absents ou coupés : leurs morceaux sont à renvoyer, mais se
    /// lisent peut-être encore.
    douteux: HashSet<u32>,
    /// Fichiers d'index lus ou écrits.
    fichiers: BTreeSet<Empreinte>,
}

impl Index {
    /// Lit tous les fichiers d'index du dépôt.
    pub(crate) fn charger(support: &dyn Support, cles: &Cles) -> Result<Self, CoffreError> {
        let mut index = Index::default();
        let mut numeros = HashMap::new();
        for nom in noms(support, DOSSIER)? {
            let abime = || CoffreError::IndexAbime(format!("{DOSSIER}/{nom}"));
            let json = relire(support, cles, DOSSIER, &nom, MAX_FICHIER).map_err(|e| match e {
                CoffreError::Altere(_) => abime(),
                autre => autre,
            })?;
            index.ajouter(&json, &mut numeros).ok_or_else(abime)?;
            index.fichiers.insert(nom);
        }
        index.tries.sort_unstable();
        // Deux fichiers peuvent décrire le même paquet.
        index.tries.dedup();
        Ok(index)
    }

    fn ajouter(&mut self, json: &[u8], numeros: &mut HashMap<Empreinte, u32>) -> Option<()> {
        let lu: FichierIndex = serde_json::from_slice(json).ok()?;
        for paquet in lu.packs.unwrap_or_default() {
            let numero = match numeros.get(&paquet.id) {
                Some(n) => *n,
                None => {
                    let n = self.numero();
                    self.paquets[n as usize] = Some(paquet.id);
                    numeros.insert(paquet.id, n);
                    n
                }
            };
            self.tries.extend(paquet.blobs.iter().map(|m| {
                let place = Place {
                    paquet: numero,
                    debut: m.offset,
                    taille: m.length,
                    clair: m.uncompressed_length,
                };
                Morceau::new(m.id, m.sorte, place)
            }));
        }
        Some(())
    }

    /// Vrai si le dépôt a encore exactement les fichiers d'index déjà lus.
    pub(crate) fn a_jour(&self, support: &dyn Support) -> Result<bool, CoffreError> {
        let presents: BTreeSet<_> = noms(support, DOSSIER)?.into_iter().collect();
        Ok(presents == self.fichiers)
    }

    /// Réserve le numéro d'un paquet qui s'ouvre.
    pub(crate) fn numero(&mut self) -> u32 {
        self.paquets.push(None);
        let n = self.paquets.len() - 1;
        // 2^31 paquets de 16 Mio : 32 exaoctets.
        assert!(n < ARBRE as usize, "trop de paquets");
        n as u32
    }

    /// Nom d'un paquet, s'il est écrit.
    pub(crate) fn paquet(&self, numero: u32) -> Option<&Empreinte> {
        self.paquets.get(numero as usize)?.as_ref()
    }

    /// Note un morceau posé dans un paquet ouvert.
    pub(crate) fn noter(&mut self, id: Empreinte, sorte: Sorte, place: Place) {
        self.neufs.insert((id, sorte), place);
        if sorte == Sorte::Arbre {
            self.abimes.remove(&id);
        }
    }

    /// Places connues d'un morceau, la même donnée pouvant être rangée
    /// plusieurs fois. Celles d'un paquet absent ou coupé viennent en dernier.
    pub(crate) fn places(&self, id: &Empreinte) -> impl Iterator<Item = (Sorte, Place)> {
        let (saines, douteuses) = (self.rangees(id), self.rangees(id));
        saines
            .filter(|(_, p)| !self.douteux.contains(&p.paquet))
            .chain(douteuses.filter(|(_, p)| self.douteux.contains(&p.paquet)))
    }

    fn rangees(&self, id: &Empreinte) -> impl Iterator<Item = (Sorte, Place)> {
        let debut = self.tries.partition_point(|m| m.id < *id);
        let ranges = self.tries[debut..]
            .iter()
            .take_while(move |m| m.id == *id)
            .map(|m| (m.sorte(), m.place()));
        let id = *id;
        let neufs = [Sorte::Donnees, Sorte::Arbre]
            .into_iter()
            .filter_map(move |s| Some((s, *self.neufs.get(&(id, s))?)));
        ranges.chain(neufs)
    }

    /// Rang d'un morceau parmi ceux des fichiers d'index, et sa taille en clair.
    pub(crate) fn rang(&self, id: &Empreinte, sorte: Sorte) -> Option<(usize, u64)> {
        let debut = self.tries.partition_point(|m| m.id < *id);
        let suite = self.tries[debut..].iter().take_while(|m| m.id == *id);
        let (i, m) = suite.enumerate().find(|(_, m)| m.sorte() == sorte)?;
        let clair = match m.clair {
            0 => u64::from(m.taille).saturating_sub(SURPOIDS as u64),
            clair => clair.into(),
        };
        Some((debut + i, clair))
    }

    /// Vrai si le dépôt a déjà ce morceau dans un paquet entier. Une même suite d'octets peut être
    /// à la fois un fichier et un dossier : restic les cherche séparément.
    pub(crate) fn contient(&self, id: &Empreinte, sorte: Sorte) -> bool {
        self.rangees(id)
            .any(|(s, p)| s == sorte && !self.douteux.contains(&p.paquet))
            && !(sorte == Sorte::Arbre && self.abimes.contains(id))
    }

    /// Note un arbre illisible : le déposer encore l'écrira de nouveau.
    pub(crate) fn noter_abime(&mut self, id: Empreinte) {
        self.abimes.insert(id);
    }

    /// Taille de chaque paquet d'après les fichiers d'index, par numéro. Zéro :
    /// encore dans aucun.
    pub(crate) fn tailles(&self) -> Vec<u64> {
        let mut tailles = vec![0u64; self.paquets.len()];
        for m in &self.tries {
            let place = m.place();
            tailles[place.paquet as usize] += paquet::part(&place);
        }
        for t in tailles.iter_mut().filter(|t| **t != 0) {
            *t += paquet::FIN;
        }
        tailles
    }

    /// Compare l'index aux paquets présents, par leur nom et leur taille, et
    /// rend le nombre de ceux qui manquent ou sont coupés. Leurs morceaux
    /// seront renvoyés s'ils existent encore dans le service.
    ///
    /// Rien n'est retiré, ni ici ni des fichiers d'index : un paquet coupé a
    /// encore de bons morceaux, peut-être les derniers.
    pub(crate) fn controler(&mut self, support: &dyn Support) -> Result<usize, CoffreError> {
        let tailles = self.tailles();
        let liste = support.lister("data").map_err(sur("data"))?;
        let mut presents: Vec<(Empreinte, u64)> = liste
            .iter()
            .filter_map(|(nom, taille)| {
                let (debut, nom) = nom.split_once('/')?;
                let id = Empreinte::lire(nom)?;
                (nom.get(..2)? == debut).then_some((id, *taille))
            })
            .collect();
        drop(liste);
        presents.sort_unstable();
        self.douteux = (0..self.paquets.len())
            .filter(|n| {
                tailles[*n] != 0
                    && self.paquets[*n]
                        .is_some_and(|nom| presents.binary_search(&(nom, tailles[*n])).is_err())
            })
            .map(|n| n as u32)
            .collect();
        Ok(self.douteux.len())
    }

    /// Note qu'un paquet est écrit, sous ce nom. Écrit un fichier d'index
    /// quand il y a de quoi le remplir.
    pub(crate) fn paquet_ecrit(
        &mut self,
        support: &dyn Support,
        cles: &Cles,
        nom: Empreinte,
        (numero, sorte, contenu): (u32, Sorte, Contenu),
    ) -> Result<(), CoffreError> {
        self.paquets[numero as usize] = Some(nom);
        if self.en_attente + contenu.len() > PAR_FICHIER {
            self.ecrire(support, cles)?;
        }
        self.en_attente += contenu.len();
        self.a_ecrire.push((numero, sorte, contenu));
        if self.a_ecrire.len() >= PAQUETS_PAR_FICHIER {
            self.ecrire(support, cles)?;
        }
        Ok(())
    }

    /// Écrit un fichier d'index avec les paquets en attente, s'il y en a.
    pub(crate) fn ecrire(&mut self, support: &dyn Support, cles: &Cles) -> Result<(), CoffreError> {
        if self.a_ecrire.is_empty() {
            return Ok(());
        }
        let packs = self.a_ecrire.iter().map(|(numero, sorte, contenu)| {
            let blobs = contenu.iter().map(|(id, place)| MorceauEcrit {
                id: *id,
                sorte: *sorte,
                offset: place.debut,
                length: place.taille,
                uncompressed_length: place.clair,
            });
            Ok(PaquetEcrit {
                id: *self
                    .paquet(*numero)
                    .ok_or(CoffreError::Interne("paquet sans nom dans l'index"))?,
                blobs: blobs.collect(),
            })
        });
        let fichier = FichierIndex {
            packs: Some(packs.collect::<Result<_, CoffreError>>()?),
        };
        let json = serde_json::to_vec(&fichier)
            .map_err(|_| CoffreError::Interne("index impossible à écrire"))?;
        drop(fichier);
        self.fichiers.insert(ranger(support, cles, DOSSIER, &json)?);
        self.fondre();
        Ok(())
    }

    /// Passe les morceaux en attente de la table au tableau trié, sur place.
    fn fondre(&mut self) {
        let mut ajouts = Vec::with_capacity(self.en_attente);
        for (_, sorte, contenu) in self.a_ecrire.drain(..) {
            for (id, place) in contenu {
                self.neufs.remove(&(id, sorte));
                ajouts.push(Morceau::new(id, sorte, place));
            }
        }
        self.en_attente = 0;
        ajouts.sort_unstable();
        let Some(bouche_trou) = ajouts.last().copied() else {
            return;
        };
        // Fusion par la fin : chaque morceau déjà rangé bouge une fois.
        let mut ancien = self.tries.len();
        self.tries.resize(ancien + ajouts.len(), bouche_trou);
        let mut place = self.tries.len();
        while let Some(ajout) = ajouts.last() {
            place -= 1;
            if ancien > 0 && self.tries[ancien - 1] > *ajout {
                ancien -= 1;
                self.tries[place] = self.tries[ancien];
            } else {
                self.tries[place] = *ajout;
                ajouts.pop();
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct FichierIndex {
    /// `null` dans un index vide écrit par restic, mais jamais absent : serde
    /// ne l'exige que si la lecture est nommée.
    #[serde(deserialize_with = "Option::deserialize")]
    packs: Option<Vec<PaquetEcrit>>,
}

#[derive(Serialize, Deserialize)]
struct PaquetEcrit {
    id: Empreinte,
    blobs: Vec<MorceauEcrit>,
}

#[derive(Serialize, Deserialize)]
struct MorceauEcrit {
    id: Empreinte,
    #[serde(rename = "type")]
    sorte: Sorte,
    offset: u32,
    length: u32,
    #[serde(default, skip_serializing_if = "est_nul")]
    uncompressed_length: u32,
}

fn est_nul(n: &u32) -> bool {
    *n == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::Memoire;

    #[test]
    fn merged_index_stays_sorted_and_complete() {
        let (support, cles) = (Memoire::default(), Cles::neuves().unwrap());
        let mut index = Index::default();
        let id = |n: u32| Empreinte::de(&n.to_le_bytes());
        for tour in 0..5 {
            let paquet = index.numero();
            let contenu: Contenu = (tour * 100..(tour + 1) * 100)
                .map(|n| {
                    let place = Place {
                        paquet,
                        debut: n,
                        taille: 40,
                        clair: n,
                    };
                    index.noter(id(n), Sorte::Arbre, place);
                    (id(n), place)
                })
                .collect();
            let nom = id(1_000_000 + tour);
            index
                .paquet_ecrit(&support, &cles, nom, (paquet, Sorte::Arbre, contenu))
                .unwrap();
            index.ecrire(&support, &cles).unwrap();
            assert!(index.neufs.is_empty() && index.tries.is_sorted());
        }
        assert_eq!(index.tries.len(), 500);
        let relu = Index::charger(&support, &cles).unwrap();
        assert!(relu.a_jour(&support).unwrap());
        for n in 0..500 {
            for i in [&index, &relu] {
                let (sorte, place) = i.places(&id(n)).next().unwrap();
                assert_eq!((sorte, place.debut, place.clair), (Sorte::Arbre, n, n));
                assert_eq!(i.paquet(place.paquet), Some(&id(1_000_000 + n / 100)));
                assert!(!i.contient(&id(n), Sorte::Donnees));
            }
        }
        assert_eq!(relu.places(&id(500)).count(), 0);
    }

    #[test]
    fn empty_and_repeated_indexes_are_read() {
        let (support, cles) = (Memoire::default(), Cles::neuves().unwrap());
        let (paquet, morceau) = (Empreinte::de(b"p"), Empreinte::de(b"m"));
        let un = format!(
            r#"{{"packs":[{{"id":"{paquet}","blobs":[{{"id":"{morceau}","type":"data","offset":0,"length":38}}]}}]}}"#
        );
        for json in [
            r#"{"packs":null}"#,
            r#"{"supersedes":[],"packs":[]}"#,
            &un,
            &format!("{un}\n"),
        ] {
            ranger(&support, &cles, DOSSIER, json.as_bytes()).unwrap();
        }
        let index = Index::charger(&support, &cles).unwrap();
        assert_eq!(index.places(&morceau).count(), 1);
        // Sans `packs`, ce n'est pas un index vide : c'est autre chose.
        for faux in [r#"{"packs":[{}]}"#, "{}", r#"{"paquets":[]}"#] {
            let nom = ranger(&support, &cles, DOSSIER, faux.as_bytes()).unwrap();
            let r = Index::charger(&support, &cles);
            assert!(matches!(r, Err(CoffreError::IndexAbime(_))), "{faux}");
            support.effacer(&format!("{DOSSIER}/{nom}")).unwrap();
        }
    }
}
