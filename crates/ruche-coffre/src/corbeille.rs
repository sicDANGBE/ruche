//! Corbeille d'un dépôt : ce que le ménage a retiré, et ce qu'il doit savoir d'une
//! fois sur l'autre.
//!
//! Vider est le seul geste sans retour. Il ne se fie donc pas à l'heure seule : les
//! jours sont comptés de ménage en ménage, et un bond n'en compte que quelques-uns.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::ErrorKind;
use std::time::SystemTime;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::chiffre::Cles;
use crate::depot::INSTANTANES;
use crate::fichier::{noms, ranger, relire, sur};
use crate::index::{self, Place};
use crate::{CoffreError, Empreinte, Sorte, Support};

/// Où va ce qui est retiré : hors des dossiers que restic lit.
pub(crate) const CORBEILLE: &str = "corbeille";
/// Notre état. Son nom commence par un point : `corbeille/*` ne le prend pas quand
/// on remet tout en place.
const ETAT: &str = "corbeille/.etat";
/// Jours entiers et confirmés qu'une copie retirée y reste.
const JOURS: u32 = 30;
/// Jours comptés au plus entre deux ménages.
const BOND: u32 = 7;
/// Plus de jours que cela entre deux ménages : l'horloge a peut-être sauté. Un ménage
/// par mois n'en fait pas partie.
const SAUT: i32 = 31;
/// Blocs abîmés retenus. Les suivants se retrouvent au ménage d'après.
const ABIMES: usize = 10_000;
/// Plus gros état lu.
const MAX_ETAT: usize = 8 << 20;

/// Un morceau, et le paquet où il ne se lit pas.
pub(crate) type Mauvais = (Empreinte, Sorte, Empreinte);

/// Ce que le ménage note pour le suivant, et pour les copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Etat {
    /// De deux états, le plus grand est le bon : l'autre n'a pas pu être effacé.
    version: u64,
    /// Jour du dernier ménage.
    dernier: Option<String>,
    /// Jour lointain, pas encore confirmé par un second ménage.
    doute: Option<String>,
    /// Jours comptés depuis toujours.
    compte: u32,
    /// Ce compte, quand chaque dossier de la corbeille a été vu ou servi.
    dossiers: BTreeMap<String, u32>,
    /// Morceaux illisibles, à renvoyer par la prochaine copie qui les a.
    pub(crate) mauvais: BTreeSet<Mauvais>,
}

impl Etat {
    /// Le dernier état, et les fichiers qui le portent. Illisible, il repart de zéro :
    /// ce qui est dans la corbeille y reste alors plus longtemps.
    pub(crate) fn lire(
        support: &dyn Support,
        cles: &Cles,
    ) -> Result<(Etat, Vec<Empreinte>), CoffreError> {
        let fichiers = noms(support, ETAT)?;
        let lus = fichiers.iter().filter_map(|nom| {
            let json = relire(support, cles, ETAT, nom, MAX_ETAT).ok()?;
            serde_json::from_slice::<Etat>(&json).ok()
        });
        let etat = lus.max_by_key(|e| e.version).unwrap_or_default();
        Ok((etat, fichiers))
    }

    /// Remplace les fichiers `anciens` par cet état.
    pub(crate) fn ecrire(
        &mut self,
        support: &dyn Support,
        cles: &Cles,
        anciens: &[Empreinte],
    ) -> Result<(), CoffreError> {
        self.version += 1;
        while self.mauvais.len() > ABIMES {
            self.mauvais.pop_last();
        }
        let json = serde_json::to_vec(self)
            .map_err(|_| CoffreError::Interne("état du ménage impossible à écrire"))?;
        ranger(support, cles, ETAT, &json)?;
        for nom in anciens {
            // Au pire il reste, et sa version le fait ignorer.
            let _ = support.effacer(&format!("{ETAT}/{nom}"));
        }
        Ok(())
    }

    /// Compte les jours depuis le dernier ménage. Refuse si l'horloge a sauté, jusqu'à
    /// ce qu'un ménage d'un autre jour confirme la date.
    pub(crate) fn avancer(&mut self, jour: Date) -> Result<(), CoffreError> {
        let lire = |d: &Option<String>| d.as_ref().and_then(|d| d.parse::<Date>().ok());
        let depuis = |d: Date| jour.since(d).map_or(0, |s| s.get_days());
        let ecart = lire(&self.dernier).map_or(0, depuis);
        if ecart > SAUT {
            let confirme = lire(&self.doute).map(depuis);
            if !confirme.is_some_and(|j| (1..=SAUT).contains(&j)) {
                // Le même jour, il attend toujours sa confirmation.
                self.doute = Some(jour.to_string());
                return Err(CoffreError::HorlogeSautee {
                    avant: self.dernier.clone().unwrap_or_default(),
                    apres: jour.to_string(),
                });
            }
        }
        // En arrière, rien n'est compté : le dernier jour est celui d'aujourd'hui.
        self.compte += u32::try_from(ecart).unwrap_or(0).min(BOND);
        self.dernier = Some(jour.to_string());
        self.doute = None;
        Ok(())
    }

    /// Dossiers de la corbeille dont le délai est passé. Celui de `jour` va servir : il
    /// repart de zéro, comme ceux qu'on n'avait jamais vus.
    pub(crate) fn perimes(
        &mut self,
        jour: Date,
        presents: &BTreeSet<String>,
        abime: bool,
    ) -> BTreeSet<String> {
        self.dossiers.retain(|d, _| presents.contains(d));
        for d in presents {
            self.dossiers.entry(d.clone()).or_insert(self.compte);
        }
        self.dossiers.insert(jour.to_string(), self.compte);
        // Des données abîmées : les vieilles copies sont peut-être les dernières
        // bonnes. Deux fois plus de temps, mais pas sans fin.
        let delai = if abime { 2 * JOURS } else { JOURS };
        let vieux = |c: &u32| self.compte.saturating_sub(*c) > delai;
        let vieux = self.dossiers.iter().filter(|(_, c)| vieux(c));
        vieux.map(|(d, _)| d.clone()).collect()
    }
}

/// Jour de cette date, en UTC comme tout le dépôt.
pub(crate) fn jour(date: SystemTime) -> Result<Date, CoffreError> {
    jiff::Timestamp::try_from(date)
        .map(|t| t.to_zoned(TimeZone::UTC).date())
        .map_err(|_| CoffreError::Interne("horloge de la machine hors limites"))
}

/// Lit une place dans un paquet déjà rangé par un ménage, s'il est encore là.
pub(crate) fn dans_la_corbeille(
    support: &dyn Support,
    nom: &str,
    place: &Place,
) -> Option<Vec<u8>> {
    let demain = jour(SystemTime::now()).ok()?.tomorrow().ok()?;
    (0..=i64::from(JOURS) + 2).find_map(|n| {
        let jour = demain.checked_sub(jiff::Span::new().days(n)).ok()?;
        let nom = format!("{CORBEILLE}/{jour}/{nom}");
        let taille = place.taille as usize;
        support.lire(&nom, place.debut.into(), taille).ok()
    })
}

/// Un fichier de la corbeille.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Jete {
    /// Jour où il a été retiré : son dossier.
    pub(crate) date: String,
    /// Ce qui cite part avant ce qui est cité.
    ordre: u8,
    /// Chemin depuis la corbeille.
    nom: String,
    pub(crate) taille: u64,
}

/// Ce que la corbeille contient. Un fichier qui n'a pas un nom du dépôt n'est pas à
/// nous.
pub(crate) fn contenu(support: &dyn Support) -> Result<Vec<Jete>, CoffreError> {
    let liste = support.lister(CORBEILLE).map_err(sur(CORBEILLE))?;
    let jetes = liste.into_iter().filter_map(|(nom, taille)| {
        let (date, reste) = nom.split_once('/')?;
        date.parse::<Date>()
            .ok()
            .filter(|d| d.to_string() == date)?;
        let ordre = match *reste.split('/').collect::<Vec<_>>() {
            [index::DOSSIER, id] if Empreinte::lire(id).is_some() => 0,
            [INSTANTANES, id] if Empreinte::lire(id).is_some() => 1,
            ["data", _, id] if Empreinte::lire(id).is_some() => 2,
            _ => return None,
        };
        Some(Jete {
            date: date.to_owned(),
            ordre,
            taille,
            nom,
        })
    });
    let mut jetes: Vec<_> = jetes.collect();
    jetes.sort_unstable();
    Ok(jetes)
}

/// Efface ces dossiers de la corbeille, et rend leur taille.
pub(crate) fn vider(
    support: &dyn Support,
    contenu: &[Jete],
    dates: &BTreeSet<String>,
    pas: &mut dyn FnMut() -> Result<(), CoffreError>,
) -> Result<u64, CoffreError> {
    let mut vides = 0;
    for jete in contenu.iter().filter(|j| dates.contains(&j.date)) {
        pas()?;
        let nom = format!("{CORBEILLE}/{}", jete.nom);
        match support.effacer(&nom) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            r => r.map_err(sur(&nom))?,
        }
        vides += jete.taille;
    }
    for date in dates {
        let dossier = format!("{CORBEILLE}/{date}");
        support.effacer_vides(&dossier).map_err(sur(&dossier))?;
    }
    Ok(vides)
}

/// Paquets nommés par ces morceaux abîmés.
pub(crate) fn paquets(mauvais: &BTreeSet<Mauvais>) -> HashSet<Empreinte> {
    mauvais.iter().map(|(_, _, paquet)| *paquet).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(jour: &str) -> Date {
        jour.parse().unwrap()
    }

    /// Un bond ne compte que quelques jours, et un retour en arrière aucun.
    #[test]
    fn days_are_counted_run_by_run() {
        let mut e = Etat::default();
        let mut passe = |jour, compte| {
            e.avancer(le(jour)).unwrap();
            assert_eq!(e.compte, compte, "{jour}");
        };
        passe("2026-12-01", 0);
        passe("2026-12-01", 0);
        passe("2026-12-02", 1);
        passe("2026-12-09", 8);
        passe("2027-01-09", 15);
        passe("2026-12-10", 15);
        passe("2026-12-11", 16);
    }

    #[test]
    fn far_date_needs_a_second_day() {
        let mut e = Etat::default();
        e.avancer(le("2026-12-01")).unwrap();
        for _ in 0..2 {
            let r = e.avancer(le("2030-01-01"));
            assert!(matches!(r, Err(CoffreError::HorlogeSautee { .. })));
        }
        // Encore ailleurs : ce n'est pas une confirmation.
        assert!(e.avancer(le("2034-01-01")).is_err());
        assert!(e.avancer(le("2030-01-02")).is_err());
        e.avancer(le("2030-01-03")).unwrap();
        assert_eq!((e.compte, e.doute), (BOND, None));
    }

    #[test]
    fn folder_counts_from_the_day_it_is_seen() {
        let mut e = Etat {
            compte: 100,
            ..Etat::default()
        };
        let la = BTreeSet::from(["2020-01-01".to_owned(), "2099-01-01".to_owned()]);
        assert!(e.perimes(le("2026-12-01"), &la, false).is_empty());
        e.compte += JOURS;
        assert!(e.perimes(le("2026-12-31"), &la, false).is_empty());
        e.compte += 1;
        assert!(e.perimes(le("2027-01-01"), &la, true).is_empty());
        assert_eq!(e.perimes(le("2027-01-01"), &la, false), la);
    }
}
