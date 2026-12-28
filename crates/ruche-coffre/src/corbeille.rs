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
/// Morceaux abîmés connus. Son nom commence par un point : `corbeille/*` ne le prend pas
/// quand on remet tout en place.
pub(crate) const ABIMES: &str = "corbeille/.abimes";
/// Jours entiers et confirmés qu'une copie retirée y reste.
const JOURS: u32 = 30;
/// Jours comptés au plus entre deux ménages.
const BOND: u32 = 7;
/// Plus de jours que cela entre deux ménages : l'horloge a peut-être sauté. Un ménage
/// par mois n'en fait pas partie.
const SAUT: i32 = 31;
/// Blocs abîmés retenus. Les suivants se retrouvent au ménage d'après.
const RETENUS: usize = 10_000;
/// Plus grosse liste lue.
const MAX_LISTE: usize = 8 << 20;

/// Un morceau, et le paquet où il ne se lit pas.
pub(crate) type Mauvais = (Empreinte, Sorte, Empreinte);

/// Morceaux illisibles notés dans le dépôt, à renvoyer par la prochaine copie qui les a,
/// et les fichiers qui les portent.
pub(crate) fn lire_mauvais(
    support: &dyn Support,
    cles: &Cles,
) -> Result<(BTreeSet<Mauvais>, Vec<Empreinte>), CoffreError> {
    let fichiers = noms(support, ABIMES)?;
    let lus = fichiers.iter().filter_map(|nom| {
        let json = relire(support, cles, ABIMES, nom, MAX_LISTE).ok()?;
        serde_json::from_slice::<Vec<Mauvais>>(&json).ok()
    });
    Ok((lus.flatten().collect(), fichiers))
}

/// Remplace les fichiers `anciens` par cette liste.
pub(crate) fn ecrire_mauvais(
    support: &dyn Support,
    cles: &Cles,
    mauvais: &BTreeSet<Mauvais>,
    anciens: &[Empreinte],
) -> Result<(), CoffreError> {
    if !mauvais.is_empty() {
        let liste: Vec<_> = mauvais.iter().take(RETENUS).collect();
        let json = serde_json::to_vec(&liste)
            .map_err(|_| CoffreError::Interne("liste d'abîmés impossible à écrire"))?;
        ranger(support, cles, ABIMES, &json)?;
    }
    for nom in anciens {
        // S'il reste, ses morceaux seront relus une fois de plus.
        let _ = support.effacer(&format!("{ABIMES}/{nom}"));
    }
    Ok(())
}

/// Jours comptés d'un ménage à l'autre. À garder ailleurs que dans le dépôt : un disque
/// plein doit vieillir aussi. Perdu, il repart de zéro, et la corbeille attend plus
/// longtemps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Calendrier {
    /// Jour du dernier ménage.
    dernier: Option<String>,
    /// Jour lointain, pas encore confirmé par un autre jour.
    doute: Option<String>,
    /// Jours comptés depuis toujours.
    compte: u32,
    /// Ce compte, quand chaque dossier de la corbeille a été vu, ou servi.
    dossiers: BTreeMap<String, u32>,
}

impl Calendrier {
    /// Compte les jours depuis le dernier ménage. Refuse si l'horloge a sauté, jusqu'à ce
    /// qu'un jour d'après le confirme, si tard soit-il. `presents` : dossiers de la
    /// corbeille. Rend celui qui va servir.
    pub(crate) fn avancer(
        &mut self,
        jour: Date,
        presents: &BTreeSet<String>,
    ) -> Result<String, CoffreError> {
        let lire = |d: &Option<String>| d.as_ref().and_then(|d| d.parse::<Date>().ok());
        let ecart = lire(&self.dernier)
            .and_then(|d| jour.since(d).ok())
            .map_or(0, |s| s.get_days());
        if ecart > SAUT && lire(&self.doute).is_none_or(|d| jour <= d) {
            self.doute = Some(jour.to_string());
            return Err(CoffreError::HorlogeSautee {
                avant: self.dernier.clone().unwrap_or_default(),
                apres: jour.to_string(),
            });
        }
        // En arrière, rien n'est compté : le dernier jour est celui d'aujourd'hui.
        self.compte += u32::try_from(ecart).unwrap_or(0).min(BOND);
        self.dernier = Some(jour.to_string());
        self.doute = None;

        self.dossiers.retain(|d, _| presents.contains(d));
        for d in presents {
            self.dossiers.entry(d.clone()).or_insert(self.compte);
        }
        // L'horloge a pu reculer : ce qui part aujourd'hui ne va pas dans un dossier plus
        // vieux, qui se viderait trop tôt.
        let mut sert = jour;
        while let Some(vu) = self.dossiers.get(&sert.to_string())
            && *vu != self.compte
            && let Ok(veille) = sert.yesterday()
        {
            sert = veille;
        }
        self.dossiers.insert(sert.to_string(), self.compte);
        Ok(sert.to_string())
    }

    /// Dossier où ranger sans compter de jours : le premier, en reculant, qui ne vieillit
    /// pas déjà.
    pub(crate) fn a_part(&self, jour: Date) -> String {
        let mut sert = jour;
        while self.dossiers.contains_key(&sert.to_string())
            && let Ok(veille) = sert.yesterday()
        {
            sert = veille;
        }
        sert.to_string()
    }

    /// Dossiers de la corbeille dont le délai est passé.
    pub(crate) fn perimes(&self, abime: bool) -> BTreeSet<String> {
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
        let mut c = Calendrier::default();
        let mut passe = |jour, compte| {
            c.avancer(le(jour), &BTreeSet::new()).unwrap();
            assert_eq!(c.compte, compte, "{jour}");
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
    fn far_date_needs_a_later_day() {
        let rien = BTreeSet::new();
        let mut c = Calendrier::default();
        c.avancer(le("2026-12-01"), &rien).unwrap();
        for jour in ["2030-01-01", "2030-01-01", "2028-01-01"] {
            let r = c.avancer(le(jour), &rien);
            assert!(matches!(r, Err(CoffreError::HorlogeSautee { .. })));
        }
        // Un disque rarement branché : n'importe quel jour d'après suffit.
        c.avancer(le("2028-06-01"), &rien).unwrap();
        assert_eq!((c.compte, c.doute), (BOND, None));
    }

    #[test]
    fn folder_counts_from_the_day_it_is_seen() {
        let mut c = Calendrier::default();
        let mut la = BTreeSet::from(["2020-01-01".to_owned(), "2099-01-01".to_owned()]);
        for n in 1..=31 {
            let sert = c.avancer(le(&format!("2026-12-{n:02}")), &la).unwrap();
            assert_eq!(sert, format!("2026-12-{n:02}"));
            assert!(c.perimes(false).is_empty(), "{n}");
        }
        c.avancer(le("2027-01-01"), &la).unwrap();
        assert!(c.perimes(true).is_empty());
        assert_eq!(c.perimes(false), la);
        // L'horloge recule sur un dossier déjà vieux : il ne sert plus.
        la = ["2026-12-19", "2026-12-20"].map(str::to_owned).into();
        c.avancer(le("2027-01-02"), &la).unwrap();
        c.avancer(le("2027-01-03"), &la).unwrap();
        assert_eq!(c.avancer(le("2026-12-20"), &la).unwrap(), "2026-12-18");
        // Le même jour, le même dossier.
        la.insert("2026-12-18".into());
        assert_eq!(c.avancer(le("2026-12-20"), &la).unwrap(), "2026-12-18");
    }
}
