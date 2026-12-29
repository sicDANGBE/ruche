//! Processeur et débit d'une équipe : tenir les groupes du noyau au niveau des
//! quotas déclarés.

use std::collections::BTreeMap;
use std::path::Path;

use ruche_config::{Kind, Object, Quota};
use ruche_core::NamespacePath;
use ruche_runtime::Runtime;
use ruche_runtime::groupe::{Groupe, Limites, peripherique};
use ruche_state::Store;

fn limites(q: &Quota) -> Limites {
    Limites {
        cpu: q.cpu,
        debit: q.debit_disque.map(|d| d.0),
    }
}

/// Groupes demandés par les quotas. Celui d'une équipe existe dès qu'un de ses
/// projets en a un.
pub fn voulus(s: &Store) -> BTreeMap<Groupe, Limites> {
    let mut out = BTreeMap::new();
    for v in s.list(Kind::Namespace, None) {
        let Object::Namespace(n) = &v.value else {
            continue;
        };
        let l = n.quota.as_ref().map(limites).unwrap_or_default();
        if l == Limites::default() {
            continue;
        }
        let g = Groupe::de(&n.path);
        if let Some(p) = g.parent() {
            out.entry(p).or_default();
        }
        out.insert(g, l);
    }
    out
}

/// Groupe où naît une instance de ce namespace : le plus proche qui limite
/// quelque chose.
fn groupe(voulus: &BTreeMap<Groupe, Limites>, ns: &NamespacePath) -> Option<Groupe> {
    let g = Groupe::de(ns);
    let limite = |g: &Groupe| voulus.get(g).is_some_and(|l| *l != Limites::default());
    let equipe = g.parent().filter(limite);
    Some(g).filter(limite).or(equipe)
}

/// Ce qui a été demandé au noyau.
#[derive(Debug, Default)]
pub struct Groupes {
    faits: BTreeMap<Groupe, Limites>,
    /// Pourquoi le débit n'est pas imposé.
    debit: Option<String>,
    /// Dernière erreur dite au journal.
    dite: Option<String>,
}

impl Groupes {
    /// Pourquoi le débit de ce namespace n'est pas imposé, s'il devait l'être.
    pub fn debit_manque(&self) -> Option<&str> {
        self.debit.as_deref()
    }

    /// Met les groupes au niveau des quotas : un changement vaut tout de suite,
    /// sans toucher aux instances.
    pub fn tenir(&mut self, rt: &Runtime, data: &Path, voulus: &BTreeMap<Groupe, Limites>) {
        // Un quota retiré lève la limite ; son groupe part avec sa dernière instance.
        let restes = rt.groupes().into_iter().rev();
        let restes: Vec<_> = restes
            .filter(|g| !voulus.contains_key(g) && !rt.retirer_groupe(g))
            .collect();
        let presents = rt.groupes();
        self.faits.retain(|g, _| presents.contains(g));
        // Une équipe avant ses projets.
        let mut tous = voulus.clone();
        tous.extend(restes.into_iter().map(|g| (g, Limites::default())));
        let (mut erreur, mut manque) = (None, None);
        for (g, l) in tous {
            let change = self.faits.get(&g) != Some(&l);
            // Sans part fixée, son poids suit le nombre de ses instances.
            if !change && l.cpu.is_some() {
                continue;
            }
            if let Err(e) = rt.regler_groupe(&g, l.cpu) {
                erreur = Some(format!("processeur de {g} non limité : {e}"));
                self.faits.remove(&g);
                continue;
            }
            if change && let Err(e) = plafonner(rt, data, &g, l.debit) {
                manque = Some(e);
                self.faits.remove(&g);
                continue;
            }
            self.faits.insert(g, l);
        }
        self.debit = manque;
        let debit = self.debit.as_ref();
        let dire = erreur.or(debit.map(|e| format!("débit du disque non imposé : {e}")));
        if let Some(e) = dire.as_ref().filter(|e| self.dite.as_ref() != Some(e)) {
            ruche_journal::warn!("{e}");
        }
        self.dite = dire;
    }

    /// Groupe où naît une instance de ce namespace, prêt à la recevoir.
    pub fn accueillir(
        &mut self,
        rt: &Runtime,
        data: &Path,
        voulus: &BTreeMap<Groupe, Limites>,
        ns: &NamespacePath,
    ) -> Option<Groupe> {
        let g = groupe(voulus, ns)?;
        if !self.faits.contains_key(&g) {
            self.tenir(rt, data, voulus);
        }
        Some(g)
    }
}

/// Lever un plafond n'échoue pas : sans contrôleur, il n'y en avait pas.
fn plafonner(rt: &Runtime, data: &Path, g: &Groupe, debit: Option<u64>) -> Result<(), String> {
    if debit.is_some() {
        rt.preparer_debit()?;
    }
    match peripherique(data).and_then(|d| rt.plafonner(g, &d, debit)) {
        Err(_) if debit.is_none() => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_core::Cpu;

    fn lim(cpu: Option<u32>, debit: Option<u64>) -> Limites {
        Limites {
            cpu: cpu.map(Cpu),
            debit,
        }
    }

    fn g(ns: &str) -> Groupe {
        Groupe::de(&ns.parse().unwrap())
    }

    fn carte(l: &[(&str, Limites)]) -> BTreeMap<Groupe, Limites> {
        l.iter().map(|(n, l)| (g(n), *l)).collect()
    }

    #[test]
    fn an_instance_joins_the_nearest_limited_group() {
        let v = carte(&[
            ("a", lim(Some(4000), None)),
            ("a/site", lim(Some(1000), None)),
            ("b", Limites::default()),
            ("b/site", lim(Some(1000), None)),
            ("c", lim(None, Some(1))),
        ]);
        let de = |ns: &str| groupe(&v, &ns.parse().unwrap());
        assert_eq!(de("a"), Some(g("a")));
        assert_eq!(de("a/site"), Some(g("a/site")));
        assert_eq!(de("a/autre"), Some(g("a")));
        // L'équipe n'a pas de quota : seul ce projet est limité.
        assert_eq!(de("b/site"), Some(g("b/site")));
        assert_eq!((de("b"), de("b/autre"), de("d")), (None, None, None));
        assert_eq!(de("c/x"), Some(g("c")));
    }

    #[test]
    fn groups_follow_the_quotas() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("ruche");
        std::fs::create_dir(&racine).unwrap();
        let rt = Runtime::new(d.path().join("etat"), &racine, "/bin/true").unwrap();
        let mut t = Groupes::default();
        let max = |g: &str| std::fs::read_to_string(racine.join(g).join("cpu.max")).unwrap();

        let v = carte(&[("a", lim(Some(4000), Some(1 << 20)))]);
        t.tenir(&rt, d.path(), &v);
        assert_eq!(max("eq.a"), "400000 100000");
        // Le contrôleur `io` manque ici : le processeur est limité quand même.
        assert!(t.debit_manque().is_some());
        t.tenir(&rt, d.path(), &carte(&[("a", lim(Some(500), None))]));
        assert_eq!(max("eq.a"), "50000 100000");
        assert!(t.debit_manque().is_none());
        // Quota retiré : une instance y tourne encore, sans limite.
        t.tenir(&rt, d.path(), &BTreeMap::new());
        assert_eq!(max("eq.a"), "max 100000");
        assert_eq!(rt.groupes(), [g("a")]);
    }
}
