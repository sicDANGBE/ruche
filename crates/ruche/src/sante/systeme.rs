//! Mémoire, horloge, noyau, et ce qui tourne à côté.

use std::collections::BTreeMap;
use std::path::Path;

use ruche_runtime::prereq::{CheckOptions, RealHost, check};

use super::Theme::{Services, Systeme};
use super::disque::Noyau;
use super::machine::Machine;
use super::{Bilan, Constat, duree, nombre, taille};

/// Champ de `/proc/meminfo`, en octets.
fn memoire(infos: &str, champ: &str) -> Option<u64> {
    let l = infos.lines().find_map(|l| l.strip_prefix(champ))?;
    let kio: u64 = l
        .trim_start_matches(':')
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kio * 1024)
}

pub fn examiner(m: &Machine, noyau: Option<&Noyau>, b: &mut Bilan) {
    let depart = b.constats.len();
    let infos = m.lire("/proc/meminfo").unwrap_or_default();
    if let (Some(libre), Some(total)) =
        (memoire(&infos, "MemAvailable"), memoire(&infos, "MemTotal"))
    {
        // `full avg10=0.00 avg60=0.00 avg300=12.30 total=1`
        let attente = m.lire("/proc/pressure/memory").unwrap_or_default();
        let attente = attente.lines().find(|l| l.starts_with("full "));
        let attente: f64 = attente
            .and_then(|l| l.split("avg300=").nth(1)?.split(' ').next()?.parse().ok())
            .unwrap_or(0.0);
        if libre * 20 < total || attente > 10.0 {
            let mut c = Constat::new("W1650", Systeme, "la mémoire est presque pleine").detail(
                format!("{} disponibles sur {}.", taille(libre), taille(total)),
            );
            if attente > 10.0 {
                c = c.detail(format!(
                    "La machine a passé {attente:.0} % des 5 dernières minutes à en attendre."
                ));
            }
            b.constats.push(c.remede("arrêtez un service (`ruche stop`), réduisez leur `memory`, ou ajoutez de la mémoire"));
        }
    }
    let kube = m.lancer("systemctl", &["is-active", "k3s", "k3s-agent", "kubelet"]);
    let fige = kube.is_err() && m.chemin("/run/systemd/system").exists();
    if fige {
        b.constats.push(
            Constat::new("R1650", Systeme, "systemd ne répond plus")
                .detail("C'est lui qui lance et relance Ruche. Ce qui tourne déjà continue, mais plus rien ne sera relancé, et `systemctl` n'obtient pas de réponse.")
                .remede("redémarrez la machine : `sudo sync && sudo systemctl --force --force reboot`, qui se passe de systemd, puis `sudo ruche unlock`"),
        );
    }
    if kube.is_ok_and(|s| s.texte.lines().any(|l| l == "active")) {
        b.constats.push(
            Constat::new("W0015", Systeme, "Kubernetes tourne à côté de Ruche")
                .detail("Ses règles réseau et ses ports 30000 à 30299 peuvent gêner Ruche.")
                .remede("voir « À côté d'un Kubernetes » dans deploy/ansible/README.md"),
        );
    }
    // `timedatectl` attendrait systemd à son tour.
    let args = ["show", "-p", "NTPSynchronized", "--value"];
    let horloge = match fige {
        true => Err(String::new()),
        false => m.lancer("timedatectl", &args),
    };
    match horloge.map(|s| s.texte.trim().to_owned()).as_deref() {
        Ok("yes") => {}
        Ok("no") => b.constats.push(
            Constat::new("W1651", Systeme, "l'horloge n'est pas synchronisée")
                .detail(
                    "Une heure fausse fait refuser les certificats et rend les journaux trompeurs.",
                )
                .remede("`sudo timedatectl set-ntp true`"),
        ),
        _ => b.non_vu(Systeme, "horloge : `timedatectl` ne répond pas"),
    }
    if let Some(l) = m.lire("/sys/fs/cgroup/cgroup.controllers") {
        let offre = |c: &str| l.split_whitespace().any(|a| a == c);
        for c in ["cpu", "memory", "pids"].into_iter().filter(|c| !offre(c)) {
            b.constats.push(
                Constat::new("R1651", Systeme, format!("le noyau n'offre pas le contrôleur `{c}`"))
                    .detail("Ruche ne peut pas limiter les services, et ne démarre pas.")
                    .remede(format!("retirez `cgroup_disable={c}` de la ligne de commande du noyau (`cat /proc/cmdline`) ; sur un Raspberry Pi, ajoutez `cgroup_enable={c}` à /boot/firmware/cmdline.txt ; puis redémarrez")),
            );
        }
    }
    if let Some(n) = noyau {
        tues(m, n, b);
    }
    if b.constats.len() == depart {
        b.bien(Systeme, "mémoire, horloge et noyau");
    }
}

/// Ce que Ruche exige du noyau ; un changement de noyau peut l'enlever.
pub fn noyau(b: &mut Bilan) {
    let o = CheckOptions {
        allow_unencrypted_disk: true,
    };
    let tous = check(&RealHost, Path::new("/"), &o).into_iter();
    for f in tous.filter(|f| ["R0001", "R0002", "R0003"].contains(&f.code)) {
        let c = Constat::new(f.code, Systeme, f.message).detail(format!("{}.", f.note));
        b.constats.push(c.remede(f.help));
    }
}

/// `web-01234567-89abcdef-3` : le service `web`.
fn service(instance: &str) -> &str {
    instance.rsplitn(4, '-').last().unwrap_or(instance)
}

fn tues(m: &Machine, n: &Noyau, b: &mut Bilan) {
    let mut par: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (at, id) in n.tues() {
        let age = m.maintenant().saturating_sub(at);
        if age < 86_400 {
            par.entry(service(&id).to_owned()).or_default().push(age);
        }
    }
    for (s, ages) in par {
        let dernier = ages.iter().min().copied().unwrap_or(0);
        b.constats.push(
            Constat::new(
                "W1621",
                Services,
                format!("{s} a été tué par manque de mémoire"),
            )
            .detail(format!(
                "{} depuis hier, la dernière il y a {}.",
                nombre(ages.len(), "fois", "fois"),
                duree(dernier)
            ))
            .remede("augmentez `memory` dans son fichier, puis `ruche apply`"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bilan(dispo: u64, attente: &str, ntp: Result<&str, &str>, kube: &str) -> Bilan {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("proc/pressure");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("memory"), format!("some avg10=0 avg300=90 total=1\nfull avg10=0.00 avg60=0.00 avg300={attente} total=1\n")).unwrap();
        std::fs::write(
            d.path().join("proc/meminfo"),
            format!("MemTotal:  8000000 kB\nMemFree: 9 kB\nMemAvailable: {dispo} kB\n"),
        )
        .unwrap();
        let mut m = Machine::fausse(d.path());
        m.repond("timedatectl show -p NTPSynchronized --value", ntp);
        m.repond("systemctl is-active k3s k3s-agent kubelet", Ok(kube));
        let mut b = Bilan::default();
        examiner(&m, None, &mut b);
        b
    }

    #[test]
    fn memory_clock_and_neighbours() {
        let codes = |b: &Bilan| b.constats.iter().map(|c| c.code).collect::<Vec<_>>();
        let b = bilan(
            4_000_000,
            "0.00",
            Ok("yes\n"),
            "inactive\ninactive\ninactive\n",
        );
        assert!(b.constats.is_empty() && b.bien.len() == 1, "{b:?}");
        assert_eq!(codes(&bilan(300_000, "0.00", Ok("yes"), "")), ["W1650"]);
        assert_eq!(codes(&bilan(4_000_000, "31.40", Ok("yes"), "")), ["W1650"]);
        assert_eq!(
            codes(&bilan(4_000_000, "0.00", Ok("no\n"), "active\n")),
            ["W0015", "W1651"]
        );
        assert_eq!(bilan(4_000_000, "0.00", Err("x"), "").non_vus.len(), 1);
    }

    #[test]
    fn frozen_systemd_and_missing_controller() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("run/systemd/system")).unwrap();
        std::fs::create_dir_all(d.path().join("sys/fs/cgroup")).unwrap();
        std::fs::write(
            d.path().join("sys/fs/cgroup/cgroup.controllers"),
            "cpu io pids\n",
        )
        .unwrap();
        let mut m = Machine::fausse(d.path());
        m.repond(
            "systemctl is-active k3s k3s-agent kubelet",
            Err("`systemctl` ne répond pas"),
        );
        let mut b = Bilan::default();
        examiner(&m, None, &mut b);
        let codes: Vec<_> = b.constats.iter().map(|c| c.code).collect();
        assert_eq!(codes, ["R1650", "R1651"]);
        assert!(b.constats[1].titre.contains("`memory`"), "{b:?}");
    }

    #[test]
    fn instance_belongs_to_a_service() {
        assert_eq!(service("mon-site-01234567-89abcdef-3"), "mon-site");
        assert_eq!(service("web"), "web");
    }
}
