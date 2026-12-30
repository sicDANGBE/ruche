//! Les contrôles de `doctor`, refaits par le démon toutes les 5 minutes.
//!
//! Seul ce qui change va dans le journal : un disque se dégrade sans que
//! personne ne lance de commande. Ni le démon, ni les services, ni les
//! certificats n'y sont : leurs pannes sont déjà au journal. Les alertes, elles,
//! disent tout, et suivent donc leur propre [`Ronde`].

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::alerte::{self, Annonce};
use super::disque::{self, JOUR, Noyau};
use super::machine::{MEMOIRE, Machine, borne};
use super::{Bilan, demander, demon, reseau, servis, systeme};

/// Secondes entre deux tours, pour les essais ; les autres délais suivent.
pub const ESSAI: &str = "RUCHE_TEST_RONDE";
/// Le temps que la machine finisse de démarrer.
const ATTENTE: Duration = Duration::from_secs(60);
const RYTHME: Duration = Duration::from_secs(5 * 60);
/// Quand un problème attend d'être confirmé avant une alerte.
const VITE: Duration = Duration::from_secs(60);
/// Un avertissement doit durer : un service met parfois du temps à démarrer.
const PATIENCE: u64 = 4 * 60;
/// Lus avec SMART seulement.
const PAR_SMART: [&str; 2] = ["1602", "1606"];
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
    /// Le démon, ses services, ses certificats et les autres machines : lus
    /// pour les alertes, vides sans elles.
    #[serde(default)]
    demon: Vec<(String, String)>,
    #[serde(default)]
    demon_non_vus: Vec<String>,
}

impl Releve {
    /// Tout, pour les alertes. Un titre y perd ses durées, qui changent à
    /// chaque tour.
    fn entier(&self) -> Releve {
        let tous = self.constats.iter().chain(&self.demon);
        let un = |(c, t): &(String, String)| {
            let fin = [" depuis ", ", il reste "].iter().filter_map(|m| t.find(m));
            (c.clone(), t[..fin.min().unwrap_or(t.len())].to_owned())
        };
        Releve {
            constats: tous.map(un).collect(),
            non_vus: [&self.non_vus[..], &self.demon_non_vus].concat(),
            smart: self.smart,
            ..Default::default()
        }
    }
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
    /// Vu, pas encore confirmé, et depuis quand.
    guette: Option<u64>,
}

/// Le même problème, plus ou moins grave : `R1605` et `W1605`.
fn famille(code: &str) -> &str {
    code.get(1..).unwrap_or(code)
}

/// Problèmes en cours, pour `ruche monitor`.
static SOUCIS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Rend le code et le titre de problèmes.
type Dire = Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

/// Ceux des copies : le démon les connaît sans contrôle.
static COPIES: OnceLock<Dire> = OnceLock::new();

/// Ajoute aux problèmes en cours ceux des copies.
pub fn suivre_les_copies(dire: Dire) {
    let _ = COPIES.set(dire);
}

/// Code et titre de chaque problème que les contrôles réguliers voient encore, et de ceux
/// des copies.
pub fn soucis() -> Vec<(String, String)> {
    let mut l = SOUCIS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    l.extend(COPIES.get().into_iter().flat_map(|dire| dire()));
    l
}

/// Vrai pour un code des copies.
pub(super) fn copie(code: &str) -> bool {
    famille(code).starts_with("168") || famille(code).starts_with("169")
}

/// Le même problème, au même endroit. Un seul disque porte Ruche, mais chaque
/// service, site ou machine a le sien : le titre commence par son nom.
fn pareil(a: &(String, String), b: &(String, String)) -> bool {
    let nom = |t: &str| t.split(' ').next().map(str::to_owned);
    if copie(&a.0) {
        // Un service, puis d'autres : la même panne du même disque.
        // Écrite, mais incomplète : ce n'est pas réglé, et l'autre annonce le dit.
        if [&*a.0, &*b.0] == ["W1681", "R1680"] {
            return true;
        }
        let fin = |x: &str, y: &str| x.starts_with("copies ") && y.ends_with(x);
        return a.0 == b.0 && (fin(&a.1, &b.1) || fin(&b.1, &a.1));
    }
    famille(&a.0) == famille(&b.0)
        && (!["1620", "1640", "1660"].contains(&famille(&a.0)) || nom(&a.1) == nom(&b.1))
}

#[derive(Debug, Default)]
struct Ronde {
    suivis: BTreeMap<(String, String), Suivi>,
    /// Attendre de revoir un problème avant de le dire ; un avertissement, ce
    /// nombre de secondes au moins.
    confirmer: Option<u64>,
}

impl Ronde {
    fn en_cours(&self) -> Vec<(String, String)> {
        let l = self.suivis.iter().filter(|(_, s)| s.present);
        l.map(|(k, _)| k.clone()).collect()
    }

    /// Un problème grave attend le tour suivant pour être dit.
    fn presse(&self) -> bool {
        let mut l = self.suivis.iter();
        l.any(|((c, _), s)| s.guette.is_some() && c.starts_with('R'))
    }

    fn comparer(&mut self, r: Releve, maintenant: u64) -> Vec<Changement> {
        let mut out = Vec::new();
        for (cle, s) in &mut self.suivis {
            if r.constats.contains(cle) {
                continue;
            }
            s.guette = None;
            if !s.present {
                continue;
            }
            // Ne plus pouvoir lire n'est pas une guérison.
            let aveugle = r.non_vus.iter().any(|n| !s.non_vus.contains(n));
            if aveugle || (!r.smart && PAR_SMART.contains(&famille(&cle.0))) {
                continue;
            }
            s.absences += 1;
            if s.absences < 2 {
                continue;
            }
            s.present = false;
            // Aggravé ou calmé : l'autre annonce suffit.
            let change = r.constats.iter().any(|c| pareil(c, cle));
            if s.dit && !change {
                out.push(Changement::Parti {
                    code: cle.0.clone(),
                    titre: cle.1.clone(),
                });
            }
        }
        for cle in r.constats {
            let s = self.suivis.entry(cle.clone()).or_default();
            s.absences = 0;
            s.non_vus.clone_from(&r.non_vus);
            if s.present {
                continue;
            }
            // SMART ne sera pas relu avant une heure, et ne se trompe pas.
            let patience = self
                .confirmer
                .filter(|_| !PAR_SMART.contains(&famille(&cle.0)));
            if let Some(patience) = patience {
                let Some(t) = s.guette else {
                    s.guette = Some(maintenant);
                    continue;
                };
                if !cle.0.starts_with('R') && maintenant.saturating_sub(t) < patience {
                    continue;
                }
                s.guette = None;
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
        self.suivis.retain(|_, s| {
            s.present
                || s.guette.is_some()
                || s.dites.iter().any(|t| maintenant.saturating_sub(*t) < JOUR)
        });
        out
    }
}

impl From<Changement> for Annonce {
    fn from(c: Changement) -> Self {
        let (code, titre, regle) = match c {
            Changement::Apparu { code, titre } => (code, titre, false),
            Changement::Parti { code, titre } => (code, titre, true),
        };
        Annonce { code, titre, regle }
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
pub fn lancer(data: &Path, socket: &Path) {
    let (data, socket) = (data.to_owned(), socket.to_owned());
    let boucle = move || {
        let mut ronde = Ronde::default();
        let mut alertes: Option<Ronde> = None;
        let essai = std::env::var(ESSAI)
            .ok()
            .and_then(|s| s.parse::<u64>().ok());
        let vitesse = essai.map_or(1, |s| RYTHME.as_secs() / s.clamp(1, 300));
        let dormir = |d: Duration| std::thread::sleep(d / vitesse as u32);
        dormir(ATTENTE);
        for tour in 0u32.. {
            let mut c = Command::new("/proc/self/exe");
            let quoi = if tour.is_multiple_of(SMART) {
                "ronde-smart"
            } else {
                "ronde"
            };
            c.args(["__sante", quoi]).arg(&data);
            let alerte = alerte::ici().filter(|a| a.active());
            if alerte.is_some() {
                c.arg(&socket);
            } else {
                alertes = None;
            }
            let r = borne(c, DELAI).and_then(|s| {
                serde_json::from_str::<Releve>(&s.texte).map_err(|_| format!("sortie {}", s.code))
            });
            match r {
                Ok(r) => {
                    let maintenant = UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
                    let tout = alerte.is_some().then(|| r.entier());
                    ronde.comparer(r, maintenant).iter().for_each(dire);
                    *SOUCIS.lock().unwrap_or_else(|e| e.into_inner()) = ronde.en_cours();
                    if let (Some(a), Some(tout)) = (alerte, tout) {
                        let suite = alertes.get_or_insert_with(|| Ronde {
                            confirmer: Some(PATIENCE / vitesse),
                            ..Default::default()
                        });
                        let l = suite.comparer(tout, maintenant);
                        a.annoncer(l.into_iter().map(Annonce::from).collect());
                    }
                }
                Err(e) => ruche_journal::detail!("santé : contrôle manqué : {e}"),
            }
            let presse = alertes.as_ref().is_some_and(Ronde::presse);
            dormir(if presse { VITE } else { RYTHME });
        }
    };
    let fil = std::thread::Builder::new().name("sante".into());
    if let Err(e) = fil.spawn(boucle) {
        ruche_journal::warn!("santé : pas de contrôles réguliers : {e}");
    }
}

/// Un tour : `ruche __sante ronde|ronde-smart <données> [<socket>]`
pub fn tour_main(data: &Path, smart: bool, socket: Option<&Path>) -> ExitCode {
    let mut m = Machine::ici();
    m.smart = smart;
    let noyau = Noyau::lire(&m);
    let mut b = Bilan::default();
    let erreurs = disque::examiner(&m, data, &noyau, &mut b);
    systeme::examiner(&m, noyau.as_ref().ok(), &mut b);
    // Ruche surveille lui-même ses règles, et les remet.
    reseau::examiner(&m, true, Some(true), &mut b);
    if !b.crc.is_empty() {
        let _ = retenir(data, &b);
    }
    let (n, u) = (b.constats.len(), b.non_vus.len());
    match socket.map(demander) {
        None => {}
        Some(Err(e)) => b.non_vu(super::Theme::Demon, e),
        Some(Ok(r)) => {
            demon::examiner(&m, &r, &erreurs, &mut b);
            servis(&m, &r, &mut b);
            // Verrouillé ou muet, il ne dit pas tout : rien n'est réglé pour autant.
            let vu = r.statut.as_ref().is_ok_and(|s| s["verrouille"] != true);
            if !vu {
                b.non_vu(super::Theme::Demon, "Ruche verrouillé ou muet");
            }
        }
    }
    let codes = |l: Vec<super::Constat>| -> Vec<_> {
        l.into_iter()
            .map(|c| (c.code.to_owned(), c.titre))
            .collect()
    };
    let noms =
        |l: Vec<(super::Theme, String)>| -> Vec<_> { l.into_iter().map(|(_, n)| n).collect() };
    let r = Releve {
        demon: codes(b.constats.split_off(n)),
        demon_non_vus: noms(b.non_vus.split_off(u)),
        constats: codes(b.constats),
        non_vus: noms(b.non_vus),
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
        assert_eq!(r.suivis.len(), 1);
    }

    #[test]
    fn an_alert_waits_for_a_second_look() {
        let mut r = Ronde {
            confirmer: Some(PATIENCE),
            ..Default::default()
        };
        let mut t = |l: &[&str], s| dits(r.comparer(vu(l), s));
        // Une relance : vue une fois, puis plus.
        assert!(t(&["R1620"], 0).is_empty() && t(&[], 60).is_empty());
        // Grave : au tour suivant. Sinon, il doit durer. SMART : tout de suite.
        assert_eq!(t(&["R1620", "W1605", "W1602"], 100), ["+W1602"]);
        assert_eq!(t(&["R1620", "W1605", "W1602"], 160), ["+R1620"]);
        assert_eq!(t(&["R1620", "W1605", "W1602"], 460), ["+W1605"]);
        assert!(!r.presse());
        r.comparer(vu(&["R1611"]), 500);
        assert!(r.presse());
    }

    #[test]
    fn an_alert_names_each_service_and_forgets_durations() {
        let releve = |l: &[(&str, &str)]| Releve {
            demon: l
                .iter()
                .map(|(c, t)| (c.to_string(), t.to_string()))
                .collect(),
            smart: true,
            ..Default::default()
        };
        let mut r = Ronde::default();
        let deux = releve(&[
            ("R1620", "a/x ne marche pas"),
            ("R1620", "a/y ne marche pas"),
            ("W1660", "pc est absent depuis 3 min"),
        ]);
        assert!(deux.constats.is_empty(), "rien de tout cela au journal");
        assert_eq!(r.comparer(deux.entier(), 0).len(), 3);
        // x est réparé, y ne l'est pas ; pc est absent depuis plus longtemps.
        let un = releve(&[
            ("R1620", "a/y ne marche pas"),
            ("W1660", "pc est absent depuis 2 h"),
        ]);
        assert!(r.comparer(un.entier(), 1).is_empty());
        let parti = Changement::Parti {
            code: "R1620".into(),
            titre: "a/x ne marche pas".into(),
        };
        assert_eq!(r.comparer(un.entier(), 2), [parti]);
    }

    #[test]
    fn one_alert_when_a_disk_misses_more_services() {
        let releve = |l: &[(&str, &str)]| Releve {
            demon: l.iter().map(|(c, t)| ((*c).into(), (*t).into())).collect(),
            smart: true,
            ..Default::default()
        };
        let mut r = Ronde::default();
        let mut t = |l: &[(&str, &str)]| dits(r.comparer(releve(l).entier(), 0));
        let un = ("R1680", "m/a : copies prévues manquées sur « usb »");
        let tous = ("R1680", "copies prévues manquées sur « usb »");
        let nas = ("R1680", "copies prévues manquées sur « nas »");
        assert_eq!(t(&[un, nas]), ["+R1680", "+R1680"]);
        assert_eq!(t(&[tous, nas]), ["+R1680"]);
        assert!(t(&[tous, nas]).is_empty(), "ni réglé, ni redit");
        // Un disque revient, pas l'autre.
        assert!(t(&[tous]).is_empty());
        assert_eq!(t(&[tous]), ["-R1680"]);
    }

    /// Une copie enfin écrite, mais incomplète : l'annonce de la seconde suffit.
    #[test]
    fn incomplete_copy_is_not_a_missed_one_fixed() {
        let mut r = Ronde::default();
        let mut t = |l: &[&str]| dits(r.comparer(vu(l), 0));
        assert_eq!(t(&["R1680"]), ["+R1680"]);
        assert_eq!(t(&["W1681"]), ["+W1681"]);
        assert!(t(&["W1681"]).is_empty());
        // Un autre problème de copies ne le cache pas.
        assert!(t(&["W1683"]).contains(&"+W1683".to_owned()));
        assert_eq!(t(&["W1683"]), ["-W1681"]);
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
