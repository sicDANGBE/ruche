//! De quelles copies un morceau fait partie.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;

use crate::index::Index;
use crate::instantane::Vue;
use crate::lecteur::Lecteur;
use crate::lire::Vus;
use crate::menage::{Abime, impossible};
use crate::{CoffreError, Depot, Empreinte, Sorte};

/// Appelé souvent. `Break` arrête tout.
pub(crate) type Suivi<'a> = &'a mut dyn FnMut() -> ControlFlow<()>;

/// Passe à `noter` chaque morceau de ces arbres, après celui qui le cite, et suit les arbres
/// pour lesquels il répond vrai. `passer` : un arbre illisible est laissé ; sinon, il
/// empêche le ménage.
pub(crate) fn suivre(
    depot: &Depot,
    suivi: Suivi<'_>,
    mut pile: Vec<Empreinte>,
    passer: bool,
    mut noter: impl FnMut(&Index, Option<&Empreinte>, &Empreinte, Sorte) -> bool,
) -> Result<(), CoffreError> {
    let mut lecteur = Lecteur::new(depot)?;
    let mut noter = |de: Option<&_>, id: &_, sorte| noter(&depot.index, de, id, sorte);
    pile.retain(|arbre| noter(None, arbre, Sorte::Arbre));
    while let Some(id) = pile.pop() {
        if suivi().is_break() {
            return Err(CoffreError::Annule);
        }
        let mut arbre = match lecteur.arbre(Some(id)) {
            Err(_) if passer => continue,
            lu => lu.map_err(impossible)?,
        };
        loop {
            let noeud = match arbre.suivant() {
                Ok(Some(n)) => n,
                Ok(None) => break,
                Err(_) if passer => break,
                Err(_) => return Err(impossible(CoffreError::Altere(format!("arbre {id}")))),
            };
            for morceau in noeud.content.iter().flatten() {
                noter(Some(&id), morceau, Sorte::Donnees);
            }
            if let Some(sous) = noeud.subtree
                && noter(Some(&id), &sous, Sorte::Arbre)
            {
                pile.push(sous);
            }
        }
    }
    Ok(())
}

/// Qui cite chaque dossier, et chacun des morceaux cherchés, par leur rang dans l'index.
pub(crate) struct Carte<'v> {
    /// L'enfant, puis celui qui le cite ; triés.
    liens: Vec<(usize, usize)>,
    /// Copies, par le rang de leur racine.
    racines: BTreeMap<usize, Vec<&'v Vue>>,
}

impl<'v> Carte<'v> {
    /// Chaque dossier n'est lu qu'une fois.
    pub(crate) fn dresser(
        depot: &Depot,
        suivi: Suivi<'_>,
        vues: &[&'v Vue],
        passer: bool,
        cherche: impl Fn(&Empreinte, Sorte) -> bool,
    ) -> Result<Self, CoffreError> {
        let mut liens: Vec<(usize, usize)> = Vec::new();
        let mut vus = Vus::default();
        let pile = vues.iter().map(|v| v.arbre).collect();
        suivre(depot, suivi, pile, passer, |index, parent, id, sorte| {
            let arbre = sorte == Sorte::Arbre;
            if !arbre && !cherche(id, sorte) {
                return false;
            }
            let Some((rang, _)) = index.rang(id, sorte) else {
                return false;
            };
            let parent = parent.and_then(|p| index.rang(p, Sorte::Arbre));
            liens.extend(parent.map(|(p, _)| (rang, p)));
            let neuf = arbre && !vus.deja(rang);
            vus.noter(rang);
            neuf
        })?;
        liens.sort_unstable();
        liens.dedup();
        let mut racines: BTreeMap<usize, Vec<&Vue>> = BTreeMap::new();
        for v in vues {
            if let Some((rang, _)) = depot.index.rang(&v.arbre, Sorte::Arbre) {
                racines.entry(rang).or_default().push(v);
            }
        }
        Ok(Carte { liens, racines })
    }

    /// Rangs de ceux qui citent celui-ci.
    fn parents(&self, rang: usize) -> impl Iterator<Item = usize> {
        let debut = self.liens.partition_point(|(enfant, _)| *enfant < rang);
        let siens = self.liens[debut..].iter();
        siens.take_while(move |(e, _)| *e == rang).map(|(_, p)| *p)
    }

    /// Copies dont ce morceau fait partie.
    pub(crate) fn copies(&self, index: &Index, id: &Empreinte, sorte: Sorte) -> Vec<&'v Vue> {
        // Du morceau vers les copies.
        let mut pile: Vec<usize> = index.rang(id, sorte).map(|r| r.0).into_iter().collect();
        let mut montes: HashSet<usize> = HashSet::new();
        let mut copies = Vec::new();
        while let Some(rang) = pile.pop() {
            if montes.insert(rang) {
                pile.extend(self.parents(rang));
                copies.extend(self.racines.get(&rang).into_iter().flatten());
            }
        }
        copies
    }

    /// Quelques chemins d'une copie à un dossier qui cite ce morceau : les rangs, de la
    /// racine au dossier.
    pub(crate) fn chemins(&self, index: &Index, id: &Empreinte, max: usize) -> Vec<Vec<usize>> {
        let Some((rang, _)) = index.rang(id, Sorte::Donnees) else {
            return vec![];
        };
        let monter = |depart: usize| {
            let mut montes = HashSet::from([depart]);
            let mut pile = vec![vec![depart]];
            while let Some(chemin) = pile.pop() {
                let ici = *chemin.last()?;
                if self.racines.contains_key(&ici) {
                    return Some(chemin.into_iter().rev().collect());
                }
                for p in self.parents(ici).filter(|p| montes.insert(*p)) {
                    let mut suite = chemin.clone();
                    suite.push(p);
                    pile.push(suite);
                }
            }
            None
        };
        self.parents(rang).filter_map(monter).take(max).collect()
    }
}

/// Morceaux perdus de chaque service, et ses copies qui s'en servent.
#[derive(Default)]
pub(crate) struct Touches<'v>(BTreeMap<&'v str, Touche>);

type Touche = (
    BTreeSet<Empreinte>,
    BTreeSet<Reverse<(std::time::SystemTime, Empreinte)>>,
);

impl<'v> Touches<'v> {
    /// `service` : vide pour des copies d'une autre origine.
    pub(crate) fn noter(&mut self, service: &'v str, id: Empreinte, copie: &Vue) {
        let (blocs, copies) = self.0.entry(service).or_default();
        blocs.insert(id);
        copies.insert(Reverse((copie.date, copie.id)));
    }

    pub(crate) fn finir(self) -> Vec<Abime> {
        let un = |(service, (blocs, copies)): (&str, Touche)| Abime {
            service: service.to_owned(),
            blocs: blocs.into_iter().collect(),
            copies: copies.into_iter().map(|Reverse((d, id))| (id, d)).collect(),
        };
        self.0.into_iter().map(un).collect()
    }
}
