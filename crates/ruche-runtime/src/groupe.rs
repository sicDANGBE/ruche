//! Groupes d'instances : ce qu'une équipe ou un projet se partage, imposé par
//! le noyau.
//!
//! `<racine>/eq.<équipe>/<instance>`, et `<racine>/eq.<équipe>/pr.<projet>/…`
//! pour un projet qui a sa propre part. Le point n'existe pas dans un
//! identifiant d'instance : les deux ne se confondent jamais.
//!
//! Une instance reste où elle est née. La mémoire déjà comptée ne suivrait pas
//! un processus déplacé.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ruche_core::{Cpu, Name, NamespacePath};

use crate::RuntimeError;
use crate::cgroup::Cgroup;
use crate::instance::{Runtime, write_private};

/// Groupe d'une instance, dans son dossier. Absent : elle est à la racine.
const FICHIER: &str = "groupe";
const EQUIPE: &str = "eq.";
const PROJET: &str = "pr.";
/// Poids d'un cœur, et d'un conteneur sans groupe.
const POIDS: u64 = 100;

/// Groupe d'une équipe ou d'un projet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Groupe(NamespacePath);

impl Groupe {
    /// Celui de ce namespace.
    pub fn de(ns: &NamespacePath) -> Self {
        Groupe(ns.clone())
    }

    /// Celui qui le contient.
    pub fn parent(&self) -> Option<Self> {
        self.0.parent().map(Groupe)
    }

    fn sous(&self, racine: &Path) -> PathBuf {
        racine.join(self.to_string())
    }
}

impl fmt::Display for Groupe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut noms = self.0.segments().iter();
        for (i, (nom, prefixe)) in noms.by_ref().zip([EQUIPE, PROJET]).enumerate() {
            let sep = if i > 0 { "/" } else { "" };
            write!(f, "{sep}{prefixe}{nom}")?;
        }
        Ok(())
    }
}

/// Un nom de dossier `<préfixe><nom>`.
fn nom(dossier: &str, prefixe: &str) -> Option<Name> {
    Name::from_str(dossier.strip_prefix(prefixe)?).ok()
}

impl FromStr for Groupe {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let (equipe, projet) = match s.split_once('/') {
            Some((e, p)) => (e, Some(nom(p, PROJET).ok_or(())?)),
            None => (s, None),
        };
        let equipe = nom(equipe, EQUIPE).ok_or(())?;
        let chemin = match projet {
            Some(p) => format!("{equipe}/{p}"),
            None => equipe.to_string(),
        };
        chemin.parse().map(Groupe).map_err(drop)
    }
}

/// Ce qu'un groupe se partage. Un champ absent ne limite rien.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limites {
    /// Cœurs.
    pub cpu: Option<Cpu>,
    /// Octets lus, et octets écrits, par seconde.
    pub debit: Option<u64>,
}

/// Numéro d'un périphérique, tel que le noyau l'écrit : `7:0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peripherique(String);

fn plafond(p: &Peripherique, octets: Option<u64>) -> String {
    let n = octets.map_or("max".to_owned(), |n| n.to_string());
    format!("{} rbps={n} wbps={n}", p.0)
}

/// Le périphérique qui porte ce dossier : `/dev/loop…`, un volume LVM ou un
/// disque entier. Il change d'un démarrage à l'autre.
pub fn peripherique(data: &Path) -> Result<Peripherique, String> {
    let dev = fs::metadata(data)
        .map_err(|e| format!("{} : {e}", data.display()))?
        .dev();
    let numero = format!("{}:{}", libc::major(dev), libc::minor(dev));
    disque_entier(Path::new("/sys"), &numero)
}

/// Le noyau ne plafonne qu'un disque, pas une partition.
fn disque_entier(sys: &Path, numero: &str) -> Result<Peripherique, String> {
    let lien = sys.join("dev/block").join(numero);
    let dir = fs::canonicalize(&lien)
        .map_err(|_| "les données de Ruche ne sont pas sur un disque simple".to_owned())?;
    if !dir.join("partition").exists() {
        return Ok(Peripherique(numero.to_owned()));
    }
    let disque = dir.parent().unwrap_or(&dir).join("dev");
    let numero = fs::read_to_string(&disque).map_err(|e| format!("{} : {e}", disque.display()))?;
    Ok(Peripherique(numero.trim().to_owned()))
}

impl Runtime {
    /// Cgroup d'une instance, là où elle est née.
    pub(crate) fn cgroup(&self, id: &str) -> Cgroup {
        let groupe = fs::read_to_string(self.instance_dir(id).join(FICHIER)).ok();
        let groupe = groupe.and_then(|g| g.parse::<Groupe>().ok());
        let racine = groupe.map_or(self.cgroup_root.clone(), |g| g.sous(&self.cgroup_root));
        Cgroup::new(racine.join(id))
    }

    /// Choisit où naîtra cette instance, préparée et pas encore lancée.
    pub fn placer(&self, id: &str, groupe: Option<&Groupe>) -> Result<(), RuntimeError> {
        // Relancée ailleurs : l'ancien cgroup, vide, ne doit pas rester.
        self.cgroup(id).remove()?;
        let f = self.instance_dir(id).join(FICHIER);
        let fait = match groupe {
            Some(g) => write_private(&f, g.to_string().as_bytes()),
            None => match fs::remove_file(&f) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                r => r,
            },
        };
        fait.map_err(|e| RuntimeError::io(f, e))
    }

    /// Groupes présents, une équipe avant ses projets.
    pub fn groupes(&self) -> Vec<Groupe> {
        let dossiers = |d: &Path| {
            let tous = fs::read_dir(d).into_iter().flatten().flatten();
            tous.filter_map(|e| e.file_name().into_string().ok())
                .collect::<Vec<_>>()
        };
        let mut out = vec![];
        for e in dossiers(&self.cgroup_root) {
            let Ok(equipe) = e.parse::<Groupe>() else {
                continue;
            };
            let projets = dossiers(&equipe.sous(&self.cgroup_root)).into_iter();
            out.extend(projets.filter_map(|p| format!("{e}/{p}").parse().ok()));
            out.push(equipe);
        }
        out.sort();
        out
    }

    /// Crée ce groupe au besoin et y applique sa part de processeur. Celui de
    /// l'équipe doit exister avant celui d'un projet.
    pub fn regler_groupe(&self, g: &Groupe, cpu: Option<Cpu>) -> Result<(), RuntimeError> {
        let cg = Cgroup::new(g.sous(&self.cgroup_root));
        cg.create()?;
        cg.write("cgroup.subtree_control", "+cpu +memory +pids")?;
        cg.set_cpu(cpu.map_or(0, |c| c.0))?;
        let poids = match cpu {
            Some(c) => u64::from(c.0) * POIDS / 1000,
            // Sans part fixée, il pèse autant que ses instances hors du groupe.
            None => fs::read_dir(cg.dir())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| fs::read_to_string(e.path().join("cpu.weight")).ok())
                .filter_map(|p| p.trim().parse::<u64>().ok())
                .sum(),
        };
        let poids = match poids {
            0 if cpu.is_none() => POIDS,
            n => n.clamp(1, 10_000),
        };
        cg.write("cpu.weight", &poids.to_string())
    }

    /// Permet de plafonner le débit des groupes. Le contrôleur `io` n'est pas
    /// exigé à l'installation : l'erreur dit pourquoi il manque.
    pub fn preparer_debit(&self) -> Result<(), String> {
        let racine = &self.cgroup_root;
        let actif = |d: &Path, f: &str| {
            let t = fs::read_to_string(d.join(f)).unwrap_or_default();
            t.split_whitespace().any(|c| c == "io")
        };
        let activer = |d: &Path| {
            let f = d.join("cgroup.subtree_control");
            fs::write(&f, "+io").map_err(|e| format!("{} : {e}", f.display()))
        };
        if actif(racine, "cgroup.subtree_control") {
            return Ok(());
        }
        if !actif(racine, "cgroup.controllers") {
            let Some(parent) = racine.parent().filter(|p| actif(p, "cgroup.controllers")) else {
                return Err("ce noyau n'a pas le contrôleur `io` des cgroups".into());
            };
            activer(parent)?;
        }
        activer(racine)
    }

    /// Plafonne ce qu'un groupe lit et écrit sur ce disque, ou lève le plafond.
    pub fn plafonner(
        &self,
        g: &Groupe,
        disque: &Peripherique,
        debit: Option<u64>,
    ) -> Result<(), String> {
        let f = g.sous(&self.cgroup_root).join("io.max");
        let e = |e: std::io::Error| format!("{} : {e}", f.display());
        let poses = match fs::read_to_string(&f) {
            Ok(t) => t,
            // Sans contrôleur, rien n'a pu être plafonné.
            Err(e) if e.kind() == ErrorKind::NotFound && debit.is_none() => return Ok(()),
            Err(x) => return Err(e(x)),
        };
        // Les données ont pu changer de disque.
        for ancien in poses.lines().filter_map(|l| l.split_whitespace().next()) {
            if ancien != disque.0 {
                fs::write(&f, plafond(&Peripherique(ancien.to_owned()), None)).map_err(e)?;
            }
        }
        fs::write(&f, plafond(disque, debit)).map_err(e)
    }

    /// Ce groupe passe après les autres sur les disques. Selon le noyau et l'ordonnanceur du
    /// disque, l'un, l'autre ou aucun de ces réglages existe.
    pub(crate) fn ceder_le_disque(&self, g: &Groupe) {
        let dir = g.sous(&self.cgroup_root);
        for (f, v) in [("io.prio.class", "idle"), ("io.weight", "1")] {
            let f = dir.join(f);
            if f.exists() {
                let _ = fs::write(f, v);
            }
        }
    }

    /// Retire ce groupe s'il est vide. Faux s'il sert encore.
    pub fn retirer_groupe(&self, g: &Groupe) -> bool {
        Cgroup::new(g.sous(&self.cgroup_root)).remove().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::DebugRuntime;
    use std::os::unix::fs::symlink;

    fn runtime(d: &Path) -> Runtime {
        let racine = d.join("cgroup/ruche");
        fs::create_dir_all(&racine).unwrap();
        Runtime::new(d.join("etat"), racine, "/bin/true").unwrap()
    }

    fn groupe(ns: &str) -> Groupe {
        Groupe::de(&ns.parse().unwrap())
    }

    #[test]
    fn a_group_is_named_after_its_team_and_project() {
        for (ns, dossier) in [
            ("boutique", "eq.boutique"),
            ("boutique/site", "eq.boutique/pr.site"),
        ] {
            assert_eq!(groupe(ns).to_string(), dossier);
            assert_eq!(dossier.parse(), Ok(groupe(ns)));
        }
        for faux in ["boutique", "eq.", "eq.a/b", "eq.../pr.x", "eq.a/pr.b/c", ""] {
            assert_eq!(faux.parse::<Groupe>(), Err(()), "{faux}");
        }
    }

    #[test]
    fn an_instance_is_found_where_it_was_born() {
        let d = tempfile::tempdir().unwrap();
        let rt = runtime(d.path());
        let racine = d.path().join("cgroup/ruche");
        // D'avant les groupes : rien n'est écrit dans son dossier.
        fs::create_dir_all(rt.instance_dir("web-1")).unwrap();
        assert_eq!(rt.cgroup("web-1").dir(), racine.join("web-1"));
        rt.placer("web-1", Some(&groupe("a/b"))).unwrap();
        assert_eq!(rt.cgroup("web-1").dir(), racine.join("eq.a/pr.b/web-1"));
        // `ruche monitor` la suit là où elle est.
        fs::create_dir_all(racine.join("eq.a/pr.b/web-1")).unwrap();
        for (f, v) in [("cpu.stat", "usage_usec 7\n"), ("memory.current", "9\n")] {
            fs::write(racine.join("eq.a/pr.b/web-1").join(f), v).unwrap();
        }
        assert_eq!(rt.consomme("web-1"), Some((7, 9)));
        fs::remove_dir_all(racine.join("eq.a/pr.b/web-1")).unwrap();
        rt.placer("web-1", None).unwrap();
        assert_eq!(rt.cgroup("web-1").dir(), racine.join("web-1"));
        // Un fichier abîmé ne mène pas hors de la racine.
        fs::write(rt.instance_dir("web-1").join(FICHIER), "eq.a/../..").unwrap();
        assert_eq!(rt.cgroup("web-1").dir(), racine.join("web-1"));
    }

    #[test]
    fn a_group_weighs_its_cores_or_its_instances() {
        let d = tempfile::tempdir().unwrap();
        let rt = runtime(d.path());
        let (g, dir) = (groupe("a"), d.path().join("cgroup/ruche/eq.a"));
        let lire = |f: &str| fs::read_to_string(dir.join(f)).unwrap();
        for (cpu, max, poids) in [
            (4000, "400000 100000", "400"),
            (10, "1000 100000", "1"),
            (2_000_000, "200000000 100000", "10000"),
        ] {
            rt.regler_groupe(&g, Some(Cpu(cpu))).unwrap();
            assert_eq!(
                (lire("cpu.max"), lire("cpu.weight")),
                (max.into(), poids.into())
            );
        }
        rt.regler_groupe(&g, None).unwrap();
        assert_eq!(
            (lire("cpu.max"), lire("cpu.weight")),
            ("max 100000".into(), "100".into())
        );
        for i in ["web-1", "web-2", "web-3"] {
            fs::create_dir(dir.join(i)).unwrap();
            fs::write(dir.join(i).join("cpu.weight"), "100\n").unwrap();
        }
        rt.regler_groupe(&g, None).unwrap();
        assert_eq!(lire("cpu.weight"), "300");
        rt.regler_groupe(&groupe("a/b"), Some(Cpu(500))).unwrap();
        fs::create_dir(d.path().join("cgroup/ruche/seule-1")).unwrap();
        assert_eq!(rt.groupes(), [g.clone(), groupe("a/b")]);
        assert!(!rt.retirer_groupe(&g), "il sert encore");
    }

    /// Freinées ou non, les copies d'un essai sont dans un groupe à elles, que le balayage ne
    /// prend pas pour l'une d'elles.
    #[tokio::test]
    async fn trial_copies_have_their_own_group() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("cgroup/ruche-reprise");
        fs::create_dir_all(&racine).unwrap();
        fs::write(racine.join("cgroup.controllers"), "cpu memory pids").unwrap();
        let rt = DebugRuntime::new(d.path().join("etat"), &racine, "/bin/true").unwrap();
        fs::create_dir_all(rt.dir("reprise-1")).unwrap();
        let e = rt.freiner("reprise-1", d.path(), 1).unwrap_err();
        assert!(e.contains("`io`"), "{e}");
        let groupe = racine.join("eq.essais");
        assert!(groupe.is_dir());
        let ou = fs::read_to_string(rt.dir("reprise-1").join(FICHIER)).unwrap();
        assert_eq!(ou, "eq.essais");
        // Le noyau retire un cgroup avec ses fichiers.
        for f in fs::read_dir(&groupe).unwrap().flatten() {
            fs::remove_file(f.path()).unwrap();
        }
        assert_eq!(rt.prepare().await.unwrap(), ["reprise-1"]);
        assert!(!groupe.exists() && !rt.dir("reprise-1").exists());
    }

    #[test]
    fn partition_resolves_to_its_disk() {
        let d = tempfile::tempdir().unwrap();
        let sys = d.path();
        fs::create_dir_all(sys.join("dev/block")).unwrap();
        let bloc = |chemin: &str, numero: &str| {
            let dir = sys.join("devices").join(chemin);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("dev"), format!("{numero}\n")).unwrap();
            symlink(&dir, sys.join("dev/block").join(numero)).unwrap();
            dir
        };
        bloc("nvme0n1", "259:0");
        let part = bloc("nvme0n1/nvme0n1p2", "259:2");
        fs::write(part.join("partition"), "2\n").unwrap();
        // Un volume LVM et `/dev/loop…` se plafonnent tels quels.
        bloc("virtual/dm-1", "253:1");
        bloc("virtual/loop0", "7:0");
        for (de, vers) in [
            ("259:2", "259:0"),
            ("259:0", "259:0"),
            ("253:1", "253:1"),
            ("7:0", "7:0"),
        ] {
            assert_eq!(disque_entier(sys, de), Ok(Peripherique(vers.into())));
        }
        // btrfs, NFS : aucun disque ne porte ce numéro.
        assert!(disque_entier(sys, "0:42").is_err());
    }

    #[test]
    fn missing_io_controller_is_said_not_fatal() {
        let d = tempfile::tempdir().unwrap();
        let rt = runtime(d.path());
        let (haut, bas) = (d.path().join("cgroup"), d.path().join("cgroup/ruche"));
        fs::write(haut.join("cgroup.controllers"), "cpu memory pids").unwrap();
        fs::write(bas.join("cgroup.controllers"), "cpu memory pids").unwrap();
        assert!(rt.preparer_debit().unwrap_err().contains("`io`"));
        // Présent, mais pas donné à Ruche : le demander plus haut d'abord.
        fs::write(haut.join("cgroup.controllers"), "cpu io memory pids").unwrap();
        rt.preparer_debit().unwrap();
        for dir in [&haut, &bas] {
            let t = fs::read_to_string(dir.join("cgroup.subtree_control")).unwrap();
            assert_eq!(t, "+io");
        }
        let (g, disque) = (groupe("a"), Peripherique("7:0".into()));
        rt.regler_groupe(&g, None).unwrap();
        rt.plafonner(&g, &disque, None).unwrap();
        assert!(rt.plafonner(&g, &disque, Some(1)).is_err());
        let max = bas.join("eq.a/io.max");
        fs::write(&max, "").unwrap();
        rt.plafonner(&g, &disque, Some(5)).unwrap();
        assert_eq!(fs::read_to_string(&max).unwrap(), "7:0 rbps=5 wbps=5");
        rt.plafonner(&g, &disque, None).unwrap();
        assert_eq!(fs::read_to_string(&max).unwrap(), "7:0 rbps=max wbps=max");
    }
}
