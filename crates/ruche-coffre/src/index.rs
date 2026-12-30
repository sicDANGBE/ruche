//! Où se trouve chaque morceau : l'index en mémoire, et ses fichiers.
//!
//! À 2 To, un dépôt compte 1,5 million de morceaux. Ils tiennent dans un
//! tableau trié de 72 Mio ; une table de hachage en prendrait le double. Seuls
//! les morceaux neufs, pas encore dans un fichier d'index, sont dans une table.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::chiffre::{Cles, SURPOIDS};
use crate::corbeille::{self, Mauvais};
use crate::fichier::{noms, ranger, relire, sur};
use crate::paquet;
use crate::{CoffreError, Empreinte, Sorte, Support};

/// Morceaux par fichier d'index, au plus.
pub(crate) const PAR_FICHIER: usize = 50_000;
/// Paquets par fichier d'index, au plus : 1 Gio. Une copie coupée reprend au
/// dernier index écrit.
const PAQUETS_PAR_FICHIER: usize = 64;
/// Travail perdu au plus par une copie coupée : sur un lien lent, 1 Gio prend des heures.
const PERTE: Duration = Duration::from_secs(5 * 60);
/// Plus gros fichier d'index lu. Celui de 50 000 morceaux fait 9 Mio en clair.
const MAX_FICHIER: usize = 64 << 20;
pub(crate) const DOSSIER: &str = "index";
/// Lectures de l'index recommencées, si ses fichiers changent pendant ce temps.
const ESSAIS: usize = 5;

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
    /// Arrivée du premier.
    depuis: Option<Instant>,
    /// Arbres trouvés abîmés : à réécrire s'ils reviennent.
    abimes: HashSet<Empreinte>,
    /// Morceaux qui ne se lisent pas dans ce paquet, pourtant entier.
    mauvais: HashSet<(Empreinte, Sorte, u32)>,
    /// Paquets qui n'ont pas l'empreinte de leur nom, alors que leurs morceaux se lisent :
    /// à récrire ailleurs au prochain ménage.
    casses: HashSet<u32>,
    /// Paquets absents ou coupés : leurs morceaux sont à renvoyer, mais se
    /// lisent peut-être encore.
    douteux: HashSet<u32>,
    /// Fichiers d'index lus ou écrits.
    fichiers: BTreeSet<Empreinte>,
    /// Lu à travers le cache d'un support.
    par_cache: bool,
}

impl Index {
    /// Lit tous les fichiers d'index du dépôt. Sans verrou, un ménage peut les
    /// remplacer pendant ce temps : la lecture recommence jusqu'à être stable.
    pub(crate) fn charger(support: &dyn Support, cles: &Cles) -> Result<Self, CoffreError> {
        Self::insister(support, cles, true)
    }

    /// Comme `charger`, sans la dernière liste, qui dit si rien n'a changé : `a_jour` est
    /// à appeler avant de s'en servir, une fois le verrou posé.
    pub(crate) fn a_confirmer(support: &dyn Support, cles: &Cles) -> Result<Self, CoffreError> {
        Self::insister(support, cles, false)
    }

    fn insister(support: &dyn Support, cles: &Cles, sur: bool) -> Result<Self, CoffreError> {
        for _ in 1..ESSAIS {
            match Self::essayer(support, cles) {
                Ok(index) if !sur || index.a_jour(support)? => return Ok(index),
                Ok(_) => {}
                Err(CoffreError::Support { cause, .. }) if cause.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Self::essayer(support, cles)
    }

    fn essayer(support: &dyn Support, cles: &Cles) -> Result<Self, CoffreError> {
        let mut index = Index {
            par_cache: support.cache(),
            ..Index::default()
        };
        let mut numeros = HashMap::new();
        for nom in noms(support, DOSSIER)? {
            index.ajouter(FichierIndex::lire(support, cles, &nom)?, &mut numeros);
            index.fichiers.insert(nom);
        }
        index.tries.sort_unstable();
        // Deux fichiers peuvent décrire le même paquet.
        index.tries.dedup();
        Ok(index)
    }

    fn ajouter(&mut self, lu: FichierIndex, numeros: &mut HashMap<Empreinte, u32>) {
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
    }

    /// Nombre de morceaux des fichiers d'index. Leur rang va de 0 à ce nombre.
    pub(crate) fn nombre(&self) -> usize {
        self.tries.len()
    }

    /// Le morceau de ce rang. Les places d'un même morceau se suivent.
    pub(crate) fn entree(&self, rang: usize) -> (Empreinte, Sorte, Place) {
        let m = &self.tries[rang];
        (m.id, m.sorte(), m.place())
    }

    /// Fichiers d'index lus ou écrits.
    pub(crate) fn fichiers(&self) -> impl Iterator<Item = &Empreinte> {
        self.fichiers.iter()
    }

    /// Nom de chaque paquet, par numéro.
    pub(crate) fn paquets(&self) -> &[Option<Empreinte>] {
        &self.paquets
    }

    /// Vrai si `controler` a trouvé ce paquet absent ou coupé.
    pub(crate) fn est_douteux(&self, paquet: u32) -> bool {
        self.douteux.contains(&paquet)
    }

    /// Vrai si le cache qui a servi à lire l'index n'est plus permis.
    pub(crate) fn a_relire(&self, support: &dyn Support) -> bool {
        self.par_cache && !support.cache()
    }

    /// Vrai si le dépôt a encore exactement les fichiers d'index déjà lus.
    pub(crate) fn a_jour(&self, support: &dyn Support) -> Result<bool, CoffreError> {
        if self.a_relire(support) {
            return Ok(false);
        }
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
        let sain = move |(s, p): &(Sorte, Place)| {
            !self.douteux.contains(&p.paquet) && !self.est_mauvais(id, *s, p.paquet)
        };
        saines
            .filter(sain)
            .chain(douteuses.filter(move |sp| !sain(sp)))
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
        self.rangees(id).any(|(s, p)| {
            s == sorte && !self.douteux.contains(&p.paquet) && !self.est_mauvais(id, s, p.paquet)
        }) && !(sorte == Sorte::Arbre && self.abimes.contains(id))
    }

    /// Vrai si ce morceau ne se lit pas dans ce paquet, d'après `noter_mauvais`.
    pub(crate) fn est_mauvais(&self, id: &Empreinte, sorte: Sorte, paquet: u32) -> bool {
        self.mauvais.contains(&(*id, sorte, paquet))
    }

    /// Note qu'un morceau ne se lit pas dans ce paquet : le déposer encore l'écrira
    /// ailleurs.
    pub(crate) fn noter_mauvais(&mut self, id: Empreinte, sorte: Sorte, paquet: u32) {
        self.mauvais.insert((id, sorte, paquet));
    }

    /// Ceux de `connus` qui sont encore dans l'index, et leur place.
    pub(crate) fn retrouver(&self, connus: &BTreeSet<Mauvais>) -> Vec<(Empreinte, Sorte, Place)> {
        let voulus = corbeille::paquets(connus);
        let numeros: HashMap<u32, Empreinte> = (0..)
            .zip(&self.paquets)
            .filter_map(|(n, nom)| Some((n, (*nom)?)))
            .filter(|(_, nom)| voulus.contains(nom))
            .collect();
        let mut trouves = Vec::new();
        for (id, sorte, paquet) in connus {
            let ici = self.rangees(id);
            let ici = ici.filter(|(s, p)| s == sorte && numeros.get(&p.paquet) == Some(paquet));
            trouves.extend(ici.map(|(s, p)| (*id, s, p)));
        }
        trouves
    }

    /// Morceaux notés illisibles, par paquet nommé. Un paquet cassé y est à la place du
    /// morceau : aucun ne porte ce nom, et un Ruche plus ancien n'en fait rien.
    pub(crate) fn mauvais(&self) -> BTreeSet<Mauvais> {
        let tous = self.mauvais.iter();
        let tous = tous.filter_map(|(id, sorte, n)| Some((*id, *sorte, *self.paquet(*n)?)));
        let casses = self.casses.iter().filter_map(|n| self.paquet(*n));
        tous.chain(casses.map(|p| (*p, Sorte::Donnees, *p)))
            .collect()
    }

    /// Note qu'un paquet n'a pas l'empreinte de son nom.
    pub(crate) fn noter_casse(&mut self, paquet: u32) {
        self.casses.insert(paquet);
    }

    pub(crate) fn est_casse(&self, paquet: u32) -> bool {
        self.casses.contains(&paquet)
    }

    pub(crate) fn casses(&self) -> impl Iterator<Item = u32> {
        self.casses.iter().copied()
    }

    /// Reprend les paquets cassés de `connus` qui sont encore dans l'index.
    pub(crate) fn reprendre_casses(&mut self, connus: &BTreeSet<Mauvais>) {
        let noms = connus.iter().filter(|(id, _, paquet)| id == paquet);
        let noms: HashSet<&Empreinte> = noms.map(|(id, ..)| id).collect();
        if !noms.is_empty() {
            let tous = (0..).zip(&self.paquets);
            let la = tous.filter(|(_, p)| p.as_ref().is_some_and(|p| noms.contains(p)));
            self.casses.extend(la.map(|(n, _)| n));
        }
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
        let presents = presents(support)?;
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
        let depuis = *self.depuis.get_or_insert_with(Instant::now);
        if self.a_ecrire.len() >= PAQUETS_PAR_FICHIER || depuis.elapsed() >= PERTE {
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
            let blobs = contenu.iter();
            let blobs = blobs.map(|(id, place)| MorceauEcrit::new(*id, *sorte, place));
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
        self.fichiers
            .insert(fichier.ecrire(support, cles, DOSSIER)?);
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
        self.depuis = None;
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

/// Paquets présents dans `data/`, triés, et leur taille.
pub(crate) fn presents(support: &dyn Support) -> Result<Vec<(Empreinte, u64)>, CoffreError> {
    let liste = support.lister("data").map_err(sur("data"))?;
    let presents = liste.iter().filter_map(|(nom, taille)| {
        let (debut, nom) = nom.split_once('/')?;
        let id = Empreinte::lire(nom)?;
        (nom.get(..2)? == debut).then_some((id, *taille))
    });
    let mut presents: Vec<_> = presents.collect();
    presents.sort_unstable();
    Ok(presents)
}

/// Un fichier d'index.
#[derive(Serialize, Deserialize)]
pub(crate) struct FichierIndex {
    /// `null` dans un index vide écrit par restic, mais jamais absent : serde
    /// ne l'exige que si la lecture est nommée.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) packs: Option<Vec<PaquetEcrit>>,
}

impl FichierIndex {
    /// Relit celui de ce nom.
    pub(crate) fn lire(
        support: &dyn Support,
        cles: &Cles,
        nom: &Empreinte,
    ) -> Result<Self, CoffreError> {
        Self::lire_dans(support, cles, DOSSIER, nom)
    }

    /// Relit celui de ce nom, rangé dans `dossier`.
    pub(crate) fn lire_dans(
        support: &dyn Support,
        cles: &Cles,
        dossier: &str,
        nom: &Empreinte,
    ) -> Result<Self, CoffreError> {
        let abime = || CoffreError::IndexAbime(format!("{dossier}/{nom}"));
        let json = relire(support, cles, dossier, nom, MAX_FICHIER).map_err(|e| match e {
            CoffreError::Altere(_) => abime(),
            autre => autre,
        })?;
        serde_json::from_slice(&json).map_err(|_| abime())
    }

    /// L'écrit dans `dossier`, et rend son nom.
    pub(crate) fn ecrire(
        self,
        support: &dyn Support,
        cles: &Cles,
        dossier: &str,
    ) -> Result<Empreinte, CoffreError> {
        let json = serde_json::to_vec(&self)
            .map_err(|_| CoffreError::Interne("index impossible à écrire"))?;
        drop(self);
        ranger(support, cles, dossier, &json)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PaquetEcrit {
    pub(crate) id: Empreinte,
    pub(crate) blobs: Vec<MorceauEcrit>,
}

impl PaquetEcrit {
    /// Taille du paquet, d'après ses morceaux.
    pub(crate) fn taille(&self) -> u64 {
        let parts = self.blobs.iter().map(|m| paquet::part(&m.place()));
        parts.sum::<u64>() + paquet::FIN
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MorceauEcrit {
    pub(crate) id: Empreinte,
    #[serde(rename = "type")]
    pub(crate) sorte: Sorte,
    offset: u32,
    length: u32,
    #[serde(default, skip_serializing_if = "est_nul")]
    uncompressed_length: u32,
}

impl MorceauEcrit {
    pub(crate) fn new(id: Empreinte, sorte: Sorte, place: &Place) -> Self {
        MorceauEcrit {
            id,
            sorte,
            offset: place.debut,
            length: place.taille,
            uncompressed_length: place.clair,
        }
    }

    /// Sa place, sans numéro de paquet.
    fn place(&self) -> Place {
        Place {
            paquet: 0,
            debut: self.offset,
            taille: self.length,
            clair: self.uncompressed_length,
        }
    }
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

    /// Sur un lien lent, un index n'attend pas d'être plein.
    #[test]
    fn slow_copy_writes_its_index_in_time() {
        let (support, cles) = (Memoire::default(), Cles::neuves().unwrap());
        let mut index = Index::default();
        let combien = || noms(&support, DOSSIER).unwrap().len();
        for n in 0..3u32 {
            let paquet = index.numero();
            let place = Place {
                paquet,
                debut: 0,
                taille: 40,
                clair: 1,
            };
            let id = Empreinte::de(&n.to_le_bytes());
            index.noter(id, Sorte::Donnees, place);
            if n == 2 {
                index.depuis = index.depuis.map(|d| d.checked_sub(PERTE).unwrap());
            }
            let contenu = vec![(id, place)];
            index
                .paquet_ecrit(&support, &cles, id, (paquet, Sorte::Donnees, contenu))
                .unwrap();
            assert_eq!(combien(), usize::from(n == 2));
        }
        assert!(index.a_ecrire.is_empty() && index.depuis.is_none());
        let relu = Index::charger(&support, &cles).unwrap();
        assert_eq!(relu.tries.len(), 3);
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
