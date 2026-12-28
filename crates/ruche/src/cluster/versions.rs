//! Machines de versions différentes : qui reçoit une copie de l'état, et si les
//! copies se ressemblent toujours.

use std::collections::BTreeMap;

use ruche_config::matrice::{Accord, Matrice, version};
use ruche_lien::Role;
use ruche_state::{Annonce, Registre};
use serde::{Deserialize, Serialize};

/// Le maître propose sa place à une copie.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Offre {
    /// Numéro de la machine.
    pub id: u64,
    /// Version du maître.
    pub version: String,
    /// Niveau de l'état en service.
    pub niveau: u32,
    /// Sa copie est fausse : l'effacer et la refaire.
    #[serde(default)]
    pub refaire: bool,
    /// Ses services sont déjà dans l'état du cluster.
    #[serde(default)]
    pub rattachee: bool,
    /// Registre que suit le maître.
    pub registre: Registre,
    /// Dernière entrée du journal du maître : la copie est entière une fois
    /// qu'elle l'a. Absente d'un maître en 0.4.
    #[serde(default)]
    pub derniere: Option<u64>,
}

/// Réponse de la copie.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Prise {
    /// Change à chaque démarrage : sa copie est alors à comparer aussitôt.
    pub demarrage: u64,
    /// Ce qu'elle sait lire.
    pub annonce: Annonce,
    /// Ses derniers contrôles.
    pub empreintes: Vec<Empreinte>,
    /// Elle ne comprend pas ce que le maître écrit.
    pub incompris: bool,
    /// Elle suit un registre plus récent que celui du maître, ou autre.
    pub devance: bool,
}

/// Numéro d'un contrôle, et empreinte de l'état à ce moment.
pub(super) type Empreinte = (u64, [u8; 32]);

/// Pourquoi ces deux versions ne tiennent pas le même état.
pub(super) fn separees(a: &str, b: &str) -> Option<String> {
    let (va, vb) = (version(a)?, version(b)?);
    if Matrice::ici().accord(va, vb) != Accord::Non {
        return None;
    }
    let (vieille, neuve) = if va < vb { (va, vb) } else { (vb, va) };
    let chemin = Matrice::ici().chemin(vieille, neuve).unwrap_or_default();
    let etape = match &chemin[..] {
        [etape, _, ..] => format!("passez d'abord par la {etape}"),
        _ => "mettez à jour la plus ancienne".into(),
    };
    Some(format!(
        "les versions {a} et {b} ne vont pas ensemble : {etape}"
    ))
}

/// Ce que disent les empreintes d'une autre machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Même état que le maître.
    Pareille,
    /// Copie à refaire.
    Fausse,
    /// Deux autres machines s'accordent contre le maître : à romeo de choisir.
    MaitreSeul,
}

/// Compare au maître la dernière empreinte que chaque machine a en commun avec
/// lui. Celles qui n'en ont pas sont absentes du résultat.
///
/// Un témoin ne suffit pas à accuser le maître : il a pu être piraté.
pub(super) fn juger(
    maitre: &[Empreinte],
    autres: &BTreeMap<u64, (Role, Vec<Empreinte>)>,
) -> BTreeMap<u64, Verdict> {
    let mut out = BTreeMap::new();
    let mut contre: BTreeMap<Empreinte, Vec<(u64, Role)>> = BTreeMap::new();
    for (id, (role, siennes)) in autres {
        let commune = maitre.iter().rev().find_map(|m| {
            let sienne = siennes.iter().find(|s| s.0 == m.0)?;
            Some((*m, *sienne))
        });
        let Some((m, sienne)) = commune else { continue };
        let pareille = m == sienne;
        if !pareille {
            contre.entry(sienne).or_default().push((*id, *role));
        }
        let verdict = if pareille {
            Verdict::Pareille
        } else {
            Verdict::Fausse
        };
        out.insert(*id, verdict);
    }
    for liguees in contre.values() {
        if liguees.len() >= 2 && liguees.iter().any(|(_, r)| *r == Role::Confiance) {
            out.extend(liguees.iter().map(|(id, _)| (*id, Verdict::MaitreSeul)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(numero: u64, valeur: u8) -> Empreinte {
        (numero, [valeur; 32])
    }

    #[test]
    fn copies_are_compared_at_the_last_common_point() {
        use Verdict::{Fausse, MaitreSeul, Pareille};
        let maitre = [e(1, 1), e(2, 2), e(3, 3)];
        let vu = |pc: &[Empreinte], ionos: &[Empreinte]| {
            let autres = BTreeMap::from([
                (2, (Role::Confiance, pc.to_vec())),
                (3, (Role::Temoin, ionos.to_vec())),
            ]);
            let v = juger(&maitre, &autres);
            [v.get(&2).copied(), v.get(&3).copied()]
        };
        let bons = [e(1, 1), e(2, 2)];
        assert_eq!(vu(&bons, &maitre), [Some(Pareille); 2]);
        // Un écart ancien, réparé depuis, ne compte plus.
        assert_eq!(vu(&[e(1, 9), e(2, 2)], &[]), [Some(Pareille), None]);
        assert_eq!(vu(&[e(4, 4)], &[]), [None, None]);
        assert_eq!(vu(&[e(3, 9)], &maitre), [Some(Fausse), Some(Pareille)]);
        assert_eq!(vu(&[e(3, 9)], &[e(3, 8)]), [Some(Fausse); 2]);
        assert_eq!(vu(&[e(3, 9)], &[e(3, 9)]), [Some(MaitreSeul); 2]);
        assert_eq!(vu(&[], &[e(3, 9)]), [None, Some(Fausse)]);
    }

    /// Une 0.4 encore maître donne sa place à une machine déjà à jour.
    #[test]
    fn an_offer_from_0_4_is_understood() {
        let k = ruche_lien::ClePublique::depuis([1; 32]);
        let offre = Offre {
            id: 2,
            version: "0.4.0".into(),
            niveau: 1,
            refaire: false,
            rattachee: false,
            registre: Registre::nouveau("dsm01".parse().unwrap(), k, vec![]),
            derniere: Some(7),
        };
        let mut v = serde_json::to_value(&offre).unwrap();
        assert_eq!(v["derniere"], 7);
        v.as_object_mut().unwrap().remove("derniere");
        let lue: Offre = serde_json::from_value(v).unwrap();
        assert_eq!(lue.derniere, None);
    }

    #[test]
    fn versions_that_do_not_mix_say_what_to_do() {
        assert_eq!(separees("0.4.0", "0.4.9"), None);
        assert_eq!(separees("0.3.0", "0.4.0"), None);
        assert_eq!(separees("0.4.0", "0.99.0"), None);
        assert_eq!(separees("essai", "0.4.0"), None);
        let dit = separees("0.4.0", "0.2.0").unwrap();
        assert!(dit.contains("mettez à jour la plus ancienne"), "{dit}");
    }

    /// La dernière ligne de la matrice est celle de ce code.
    #[test]
    fn the_matrix_tells_what_this_code_reads() {
        let l = Matrice::ici().derniere().unwrap();
        let (a, m) = (Annonce::ici(), ruche_state::MESSAGES);
        assert_eq!(l.niveaux, Some((a.plancher, a.niveau)));
        assert_eq!(l.messages, Some((m, m)));
    }
}
