//! Les contrôles de `doctor`, refaits par le démon toutes les 5 minutes.
//!
//! Seul ce qui change va dans le journal : un disque se dégrade sans que
//! personne ne lance de commande. Ni le démon, ni les services, ni les
//! certificats n'y sont : leurs pannes sont déjà au journal.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::disque::{self, JOUR, Noyau};
use super::machine::{MEMOIRE, Machine, borne};
use super::{Bilan, reseau, systeme};

/// Le temps que la machine finisse de démarrer.
const ATTENTE: Duration = Duration::from_secs(60);
const RYTHME: Duration = Duration::from_secs(5 * 60);
/// SMART une fois sur douze : interroger un disque le réveille.
const SMART: u32 = 12;
/// Chaque lecture a déjà son délai, bien plus court.
const DELAI: Duration = Duration::from_secs(60);
/// Annonces d'un même problème qui va et vient, par jour.
const REDITES: usize = 3;

/// Ce qu'il faut d'un bilan pour suivre un problème.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Releve {
    /// Le code et le titre.
    constats: Vec<(String, String)>,
    /// Ce qui n'a pas pu être lu.
    non_vus: Vec<String>,
    /// SMART a été lu.
    smart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Changement {
    Apparu { code: String, titre: String },
    Parti { code: String, titre: String },
}

#[derive(Debug, Default)]
struct Suivi {
    present: bool,
    /// Tours de suite sans lui.
    absences: u32,
    /// La dernière apparition a été dite.
    dit: bool,
    /// Quand elles l'ont été.
    dites: Vec<u64>,
    /// Ce qui manquait déjà quand il a été vu.
    non_vus: Vec<String>,
}

/// Le même problème, plus ou moins grave : `R1605` et `W1605`.
fn famille(code: &str) -> &str {
    code.get(1..).unwrap_or(code)
}

/// Problèmes en cours, pour `ruche monitor`.
static SOUCIS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Code et titre de chaque problème que les contrôles réguliers voient encore.
pub fn soucis() -> Vec<(String, String)> {
    SOUCIS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Debug, Default)]
struct Ronde(BTreeMap<(String, String), Suivi>);

impl Ronde {
    fn en_cours(&self) -> Vec<(String, String)> {
        let l = self.0.iter().filter(|(_, s)| s.present);
        l.map(|(k, _)| k.clone()).collect()
    }

    fn comparer(&mut self, r: Releve, maintenant: u64) -> Vec<Changement> {
        let mut out = Vec::new();
        for (cle, s) in &mut self.0 {
            if !s.present || r.constats.contains(cle) {
                continue;
            }
            // Ne plus pouvoir lire n'est pas une guérison.
            let aveugle = r.non_vus.iter().any(|n| !s.non_vus.contains(n));
            if aveugle || (!r.smart && ["1602", "1606"].contains(&famille(&cle.0))) {
                continue;
            }
            s.absences += 1;
            if s.absences < 2 {
                continue;
            }
            s.present = false;
            // Aggravé ou calmé : l'autre annonce suffit.
            let change = r.constats.iter().any(|c| famille(&c.0) == famille(&cle.0));
            if s.dit && !change {
                out.push(Changement::Parti {
                    code: cle.0.clone(),
                    titre: cle.1.clone(),
                });
            }
        }
        for cle in r.constats {
            let s = self.0.entry(cle.clone()).or_default();
            s.absences = 0;
            s.non_vus.clone_from(&r.non_vus);
            if s.present {
                continue;
            }
            s.present = true;
            s.dites.retain(|t| maintenant.saturating_sub(*t) < JOUR);
            s.dit = s.dites.len() < REDITES;
            if s.dit {
                s.dites.push(maintenant);
                out.push(Changement::Apparu {
                    code: cle.0,
                    titre: cle.1,
                });
            }
        }
        // Sans quoi un titre qui change à chaque fois remplirait la mémoire.
        self.0.retain(|_, s| {
            s.present || s.dites.iter().any(|t| maintenant.saturating_sub(*t) < JOUR)
        });
        out
    }
}

fn dire(c: &Changement) {
    match c {
        Changement::Apparu { code, titre } if code.starts_with('R') => {
            ruche_journal::error!("santé : {titre} ({code}) ; que faire : `sudo ruche doctor`")
        }
        Changement::Apparu { code, titre } => {
            ruche_journal::warn!("santé : {titre} ({code}) ; que faire : `sudo ruche doctor`")
        }
        Changement::Parti { code, titre } => {
            ruche_journal::info!("santé : réglé, « {titre} » ({code}) n'est plus vu");
        }
    }
}

/// Fait la ronde tant que le démon vit. Chaque tour se passe dans un processus
/// à part : un disque mort ou une erreur de ce code n'arrête pas Ruche, et la
/// mémoire prise est rendue.
pub fn lancer(data: &Path) {
    let data = data.to_owned();
    let boucle = move || {
        let mut ronde = Ronde::default();
        std::thread::sleep(ATTENTE);
        for tour in 0u32.. {
            let mut c = Command::new("/proc/self/exe");
            let quoi = if tour.is_multiple_of(SMART) {
                "ronde-smart"
            } else {
                "ronde"
            };
            c.args(["__sante", quoi]).arg(&data);
            let r = borne(c, DELAI).and_then(|s| {
                serde_json::from_str(&s.texte).map_err(|_| format!("sortie {}", s.code))
            });
            match r {
                Ok(r) => {
                    let maintenant = UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
                    ronde.comparer(r, maintenant).iter().for_each(dire);
                    *SOUCIS.lock().unwrap_or_else(|e| e.into_inner()) = ronde.en_cours();
                }
                Err(e) => ruche_journal::detail!("santé : contrôle manqué : {e}"),
            }
            std::thread::sleep(RYTHME);
        }
    };
    let fil = std::thread::Builder::new().name("sante".into());
    if let Err(e) = fil.spawn(boucle) {
        ruche_journal::warn!("santé : pas de contrôles réguliers : {e}");
    }
}

/// Un tour : `ruche __sante ronde|ronde-smart <données>`
pub fn tour_main(data: &Path, smart: bool) -> ExitCode {
    let mut m = Machine::ici();
    m.smart = smart;
    let noyau = Noyau::lire(&m);
    let mut b = Bilan::default();
    disque::examiner(&m, data, &noyau, &mut b);
    systeme::examiner(&m, noyau.as_ref().ok(), &mut b);
    // Ruche surveille lui-même ses règles, et les remet.
    reseau::examiner(&m, true, Some(true), &mut b);
    if !b.crc.is_empty() {
        let _ = retenir(data, &b);
    }
    let r = Releve {
        constats: b
            .constats
            .into_iter()
            .map(|c| (c.code.to_owned(), c.titre))
            .collect(),
        non_vus: b.non_vus.into_iter().map(|(_, n)| n).collect(),
        smart,
    };
    println!("{}", serde_json::to_string(&r).unwrap_or_default());
    ExitCode::SUCCESS
}

/// Garde les compteurs des câbles d'un tour à l'autre, et d'un démarrage à
/// l'autre.
fn retenir(data: &Path, b: &Bilan) -> std::io::Result<()> {
    let p = data.join(MEMOIRE);
    let vieux = std::fs::read(&p).unwrap_or_default();
    let mut tous: BTreeMap<String, disque::Crc> =
        serde_json::from_slice(&vieux).unwrap_or_default();
    tous.extend(b.crc.clone());
    let neuf = serde_json::to_vec(&tous)?;
    if neuf == vieux {
        return Ok(());
    }
    let tmp = data.join(".sante.json.tmp");
    std::fs::write(&tmp, neuf)?;
    std::fs::rename(tmp, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vu(codes: &[&str]) -> Releve {
        Releve {
            constats: codes
                .iter()
                .map(|c| (c.to_string(), format!("titre {}", famille(c))))
                .collect(),
            smart: true,
            ..Default::default()
        }
    }

    /// `+R1601`, `-R1601`
    fn dits(l: Vec<Changement>) -> Vec<String> {
        let un = |c| match c {
            Changement::Apparu { code, .. } => format!("+{code}"),
            Changement::Parti { code, .. } => format!("-{code}"),
        };
        l.into_iter().map(un).collect()
    }

    #[test]
    fn only_changes_are_said() {
        let mut r = Ronde::default();
        let mut t = |l: &[&str]| dits(r.comparer(vu(l), 0));
        assert_eq!(t(&["R1601", "W1605"]), ["+R1601", "+W1605"]);
        assert!(t(&["R1601", "W1605"]).is_empty());
        assert!(t(&["W1605"]).is_empty(), "un tour sans lui ne suffit pas");
        assert_eq!(t(&["W1605"]), ["-R1601"]);
        assert!(t(&["W1605"]).is_empty());
        // Aggravé : dit une fois, sans dire l'ancien réglé.
        assert_eq!(t(&["R1605"]), ["+R1605"]);
        assert!(t(&["R1605"]).is_empty());
    }

    #[test]
    fn a_flapping_problem_is_said_three_times_a_day() {
        let mut r = Ronde::default();
        let mut n = Vec::new();
        for h in 0..10 {
            for l in [&["W1650"][..], &[], &[]] {
                n.extend(dits(r.comparer(vu(l), h * 3600)));
            }
        }
        assert_eq!(n, ["+W1650", "-W1650"].repeat(3));
        assert_eq!(dits(r.comparer(vu(&["W1650"]), 30 * 3600)), ["+W1650"]);
        assert_eq!(r.0.len(), 1);
    }

    #[test]
    fn not_seeing_is_not_being_fixed() {
        let mut r = Ronde::default();
        let mut depart = vu(&["R1601", "W1606"]);
        depart.non_vus = vec!["SMART de sdb : installez".into()];
        r.comparer(depart.clone(), 0);
        let mut aveugle = depart.clone();
        aveugle.constats.clear();
        aveugle.non_vus.push("journal du noyau illisible".into());
        for _ in 0..3 {
            assert!(r.comparer(aveugle.clone(), 0).is_empty());
        }
        // Entre deux lectures de SMART, sa plainte tient toujours.
        aveugle.non_vus.pop();
        aveugle.smart = false;
        r.comparer(aveugle.clone(), 0);
        assert_eq!(dits(r.comparer(aveugle.clone(), 0)), ["-R1601"]);
        assert!(r.comparer(aveugle.clone(), 0).is_empty());
        aveugle.smart = true;
        r.comparer(aveugle.clone(), 0);
        assert_eq!(dits(r.comparer(aveugle, 0)), ["-W1606"]);
    }

    #[test]
    fn counters_are_kept_for_every_disk() {
        let d = tempfile::tempdir().unwrap();
        for (serie, n) in [("A", 20), ("B", 1), ("A", 24)] {
            let mut b = Bilan::default();
            b.crc.insert(serie.into(), disque::Crc::suivre(None, n, 5));
            retenir(d.path(), &b).unwrap();
        }
        let s = std::fs::read(d.path().join(MEMOIRE)).unwrap();
        let l: BTreeMap<String, disque::Crc> = serde_json::from_slice(&s).unwrap();
        assert_eq!((l["A"].valeur, l["B"].valeur), (24, 1));
    }
}
