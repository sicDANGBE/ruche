//! Ce que consomment la machine et les services, et 24 h de mémoire.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use ruche_api::{Historique, MesureInstance, MesureMachine, TROU};

/// Entre deux points de la mémoire.
pub const PAS: Duration = Duration::from_secs(60);
const JOUR: Duration = Duration::from_secs(24 * 3600);
/// 24 h, à 16 octets le point : 23 Kio par service.
const POINTS: usize = 1440;
/// Au-delà, le compte exact n'apprend plus rien.
const RELANCES: usize = 999;

/// Instances d'un service, et ce qu'elles ont consommé.
type Vues = BTreeMap<String, MesureInstance>;

/// La machine en ce moment, sans toucher à un disque de données.
pub fn machine() -> MesureMachine {
    let lire = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let stat = lire("/proc/stat");
    let infos = lire("/proc/meminfo");
    let champ = |n: &str| crate::debug::meminfo(&infos, n).unwrap_or(0);
    let total = champ("MemTotal");
    let hote = nix::unistd::gethostname().unwrap_or_default();
    MesureMachine {
        nom: hote.to_string_lossy().into_owned(),
        cpu: processeur(&stat),
        coeurs: coeurs(&stat),
        memoire: [total.saturating_sub(champ("MemAvailable")), total],
        charge: lire("/proc/loadavg")
            .split(' ')
            .next()
            .and_then(|c| c.parse().ok())
            .unwrap_or(0.0),
        disque: None,
        soucis: vec![],
    }
}

/// `cpu  user nice system idle iowait irq softirq steal guest guest_nice` :
/// occupé, total. Le temps des invités est déjà dans celui de l'utilisateur.
fn processeur(stat: &str) -> [u64; 2] {
    let l = stat.lines().next().unwrap_or("").split_whitespace().skip(1);
    let l: Vec<u64> = l.take(8).filter_map(|n| n.parse().ok()).collect();
    let total: u64 = l.iter().sum();
    let libre: u64 = l.iter().skip(3).take(2).sum();
    [total - libre, total]
}

fn coeurs(stat: &str) -> u32 {
    let un = |l: &&str| {
        l.strip_prefix("cpu")
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    };
    stat.lines().filter(un).count() as u32
}

/// Un point par minute sur 24 h, et les relances. Perdue avec le démon.
#[derive(Debug, Default)]
pub struct Memoire {
    courbes: BTreeMap<String, VecDeque<[u32; 4]>>,
    avant: Option<(Instant, BTreeMap<String, Vues>, MesureMachine)>,
    /// Dernier compte d'échecs du réconciliateur, et l'heure des derniers.
    echecs: BTreeMap<String, (u64, VecDeque<Instant>)>,
}

fn serre(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX).min(TROU - 1)
}

/// Débits d'un service entre deux relevés. Une instance apparue entre les deux
/// compte depuis son lancement ; une disparue, pour rien. `avant` absent : ses
/// instances tournaient peut-être déjà depuis des jours, rien n'est sûr.
fn point(avant: Option<&Vues>, vues: &Vues, ms: u64) -> [u32; 4] {
    let Some(avant) = avant.filter(|_| !vues.is_empty()) else {
        return [TROU; 4];
    };
    let somme = |f: fn(&MesureInstance) -> u64| -> u64 {
        let un = |(id, m): (&String, &MesureInstance)| {
            let vieux = avant.get(id).map_or(0, f);
            f(m).saturating_sub(vieux)
        };
        vues.iter().map(un).sum()
    };
    let ms = ms.max(1);
    [
        // Microsecondes par milliseconde : des millièmes de cœur.
        serre(somme(|m| m.cpu_us) / ms),
        serre(vues.values().map(|m| m.memoire).sum::<u64>() >> 10),
        serre(somme(|m| m.recu) * 1000 / ms),
        serre(somme(|m| m.envoye) * 1000 / ms),
    ]
}

impl Memoire {
    /// Ajoute un point à chaque courbe. Le premier relevé ne donne qu'un départ.
    pub fn retenir(
        &mut self,
        releve: BTreeMap<String, Vues>,
        machine: &MesureMachine,
        maintenant: Instant,
    ) {
        if let Some((quand, avant, m)) = &self.avant {
            let ms = maintenant.duration_since(*quand).as_millis() as u64;
            let mut points: BTreeMap<String, [u32; 4]> = releve
                .iter()
                .map(|(k, v)| (k.clone(), point(avant.get(k), v, ms)))
                .collect();
            let [occupe, total] = [0, 1].map(|i| machine.cpu[i].saturating_sub(m.cpu[i]));
            let cpu = occupe * 1000 * u64::from(machine.coeurs) / total.max(1);
            let memoire = machine.memoire[0] >> 10;
            points.insert(String::new(), [serre(cpu), serre(memoire), TROU, TROU]);
            // Un service supprimé emporte sa courbe.
            self.courbes.retain(|k, _| points.contains_key(k));
            for (k, p) in points {
                let c = self.courbes.entry(k).or_default();
                if c.len() == POINTS {
                    c.pop_front();
                }
                c.push_back(p);
            }
        }
        self.avant = Some((maintenant, releve, machine.clone()));
    }

    /// `n` : tous les échecs du service depuis le démarrage.
    pub fn echecs(&mut self, cle: &str, n: u64, maintenant: Instant) {
        if n == 0 {
            return;
        }
        let (vus, quand) = self.echecs.entry(cle.to_owned()).or_default();
        // Supprimé puis recréé : son compte repart de zéro.
        let nouveaux = if n < *vus { n } else { n - *vus };
        *vus = n;
        for _ in 0..nouveaux.min(RELANCES as u64) {
            if quand.len() == RELANCES {
                quand.pop_front();
            }
            quand.push_back(maintenant);
        }
    }

    pub fn relances(&self, cle: &str, maintenant: Instant) -> u32 {
        let l = self.echecs.get(cle).into_iter().flat_map(|e| &e.1);
        l.filter(|t| maintenant.duration_since(**t) < JOUR).count() as u32
    }

    pub fn historique(&self, cle: &str) -> Option<Historique> {
        let c = self.courbes.get(cle)?;
        Some(Historique {
            points: c.iter().copied().collect(),
            pas: PAS.as_secs() as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 0 50 800 40 5 5 0 30 0\ncpu0 1 2 3\ncpu1 1 2 3\nintr 5\n";

    fn vues(l: &[(&str, u64, u64)]) -> Vues {
        let un = |(id, cpu_us, memoire): &(&str, u64, u64)| {
            let m = MesureInstance {
                cpu_us: *cpu_us,
                memoire: *memoire,
                recu: *cpu_us,
                envoye: 0,
            };
            (id.to_string(), m)
        };
        l.iter().map(un).collect()
    }

    #[test]
    fn processor_time_without_guests_or_waiting() {
        assert_eq!(processeur(STAT), [160, 1000]);
        assert_eq!(coeurs(STAT), 2);
        assert_eq!(processeur(""), [0, 0]);
    }

    #[test]
    fn rates_survive_a_replaced_instance() {
        let avant = vues(&[("a", 1_000_000, 1024)]);
        // 0,5 s de processeur en 1 s : un demi-cœur.
        let p = point(Some(&avant), &vues(&[("a", 1_500_000, 2048)]), 1000);
        assert_eq!(p, [500, 2, 500_000, 0]);
        let p = point(Some(&avant), &vues(&[("b", 200_000, 1024)]), 1000);
        assert_eq!(p[0], 200, "ni négatif, ni pic");
        assert_eq!(point(Some(&avant), &Vues::new(), 1000), [TROU; 4]);
        assert_eq!(point(None, &avant, 1000), [TROU; 4], "reprise au démarrage");
    }

    #[test]
    fn a_day_is_kept_and_no_more() {
        let mut m = Memoire::default();
        let t = Instant::now();
        let mut machine = MesureMachine {
            coeurs: 4,
            memoire: [2048, 4096],
            ..Default::default()
        };
        for n in 0..1500u32 {
            machine.cpu = [u64::from(n) * 25, u64::from(n) * 100];
            let r = [("e/web".to_owned(), vues(&[("a", 0, 1024)]))].into();
            m.retenir(r, &machine, t + PAS * n);
        }
        let h = m.historique("").unwrap();
        assert_eq!((h.points.len(), h.pas), (POINTS, 60));
        assert_eq!(h.points[0], [1000, 2, TROU, TROU], "25 % de 4 cœurs");
        assert_eq!(m.historique("e/web").unwrap().points[0], [0, 1, 0, 0]);
        m.retenir(BTreeMap::new(), &machine, t + PAS * 1501);
        assert_eq!(m.historique("e/web"), None);
    }

    #[test]
    fn restarts_are_counted_for_a_day() {
        let mut m = Memoire::default();
        let t = Instant::now();
        let h = |n: u32| t + Duration::from_secs(3600) * n;
        for (n, quand) in [(0, 0), (2, 1), (2, 2), (3, 20)] {
            m.echecs("e/web", n, h(quand));
        }
        assert_eq!(m.relances("e/web", h(21)), 3);
        assert_eq!(m.relances("e/web", h(26)), 1);
        // Recréé.
        m.echecs("e/web", 1, h(27));
        assert_eq!(m.relances("e/web", h(28)), 2);
        assert_eq!(m.relances("e/autre", h(28)), 0);
    }
}
