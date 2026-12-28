//! Service lancé à part pour recharger une base : même image, mêmes réglages et
//! mêmes secrets, sur des volumes neufs.
//!
//! Il n'a que son propre réseau, vide : il ne joint personne et personne ne le
//! joint. Il est hors de vue du réconciliateur, dans un cgroup à lui, et meurt
//! avec le démon.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use nix::sched::CloneFlags;
use ruche_config::{EnvValue, Probe, ServiceSpec};
use ruche_core::Name;
use ruche_net::link;
use ruche_reconcile::{SecretError, Secrets};
use ruche_runtime::debug::{DebugRuntime, EndReason};
use ruche_runtime::spec::{UidRange, VolumeMount};
use ruche_runtime::{Garde, Input};

use super::Echec;
use super::hote::Export;
use crate::driver::RuntimeDriver;
use crate::keyring::SecretReader;

/// Durée de vie au plus : une base de plusieurs téraoctets se recharge en moins.
const VIE: Duration = Duration::from_secs(3 * 24 * 3600);
/// Attente au plus d'une base neuve, en plus de ce que sa sonde laisse.
const PRETE: Duration = Duration::from_secs(5 * 60);
/// Temps laissé à une base pour se fermer proprement.
const ARRET: Duration = Duration::from_secs(5 * 60);
/// Réussites de suite avant de croire la sonde : l'image de PostgreSQL démarre un
/// premier serveur, le temps de créer la base, puis le relance.
const REUSSITES: u32 = 4;
/// Entre deux essais de la sonde.
const RYTHME: Duration = Duration::from_secs(1);
/// Fin de la sortie d'une commande, gardée pour dire pourquoi elle a échoué.
const DERNIERS_MOTS: usize = 2 << 10;

/// Entrée d'une commande. La détruire avant sa fin tue la commande.
pub trait Entree: Send {
    /// Écrit tout ; attend que la commande lise.
    fn ecrire<'a>(&'a mut self, octets: &'a [u8]) -> BoxFuture<'a, io::Result<()>>;
    /// Dit que tout est là.
    fn fermer(&mut self) -> BoxFuture<'_, io::Result<()>>;
}

/// Une base lancée à part.
pub trait Banc: Send + Sync {
    /// Lance la commande de `[load]`.
    fn charger(&self, commande: &[String]) -> Result<(Box<dyn Entree>, Export), String>;
    /// Lance un export, sa sortie vers `sortie`.
    fn exporter(&self, commande: &[String], sortie: OwnedFd) -> Result<Export, String>;
    /// L'arrête proprement : ses volumes sont alors bons à prendre.
    fn arreter(self: Box<Self>) -> BoxFuture<'static, Result<(), Echec>>;
}

impl Entree for Input {
    fn ecrire<'a>(&'a mut self, octets: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(self.write(octets))
    }

    fn fermer(&mut self) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(self.close())
    }
}

/// De quoi lancer des services à part. Rien n'est créé avant le premier.
#[derive(Debug, Clone)]
pub struct Bancs {
    /// Dossier des instances.
    pub dossier: PathBuf,
    /// cgroup des applications ; le leur est à côté.
    pub cgroup: PathBuf,
    /// Secrets des services.
    pub secrets: SecretReader,
}

fn rate(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1729", format!("instance à part : {e}"))
}

/// Ce que l'instance reçoit : le service avec ses `config`, ses variables, et ses
/// fichiers de secrets.
#[derive(Debug)]
struct Apprete {
    service: ServiceSpec,
    env: Vec<(String, String)>,
    fichiers: Vec<(String, String)>,
}

/// Une base sans ses réglages ne serait pas celle qui tourne : langue, extensions…
fn appreter(s: &ServiceSpec, secrets: &impl Secrets) -> Result<Apprete, Echec> {
    let service = s.with_configs(|n| secrets.config(&s.namespace, n));
    let service = service.map_err(rate)?;
    let secret = |nom: &Name| {
        secrets.resolve(&s.namespace, nom).map_err(|e| match e {
            SecretError::Locked => Echec::new("R1400", "Ruche est verrouillé"),
            SecretError::Awaited => Echec::new(
                "R1400",
                "cette machine attend ses secrets d'une machine déverrouillée",
            ),
            SecretError::Missing => rate(format!("secret `{nom}` absent")),
        })
    };
    let env = service.env.iter().map(|(k, v)| {
        Ok(match v {
            EnvValue::Plain(p) => (k.clone(), p.clone()),
            EnvValue::Secret(n) => (k.clone(), secret(n)?),
        })
    });
    let env = env.collect::<Result<_, Echec>>()?;
    let fichiers = service.secret_files.iter();
    let fichiers = fichiers.map(|(n, chemin)| Ok((chemin.clone(), secret(n)?)));
    let fichiers = fichiers.collect::<Result<_, Echec>>()?;
    Ok(Apprete {
        service,
        env,
        fichiers,
    })
}

impl Bancs {
    fn outil(&self) -> Result<DebugRuntime, Echec> {
        let mut cgroup = self.cgroup.as_os_str().to_owned();
        cgroup.push("-reprise");
        let programme = std::env::current_exe().map_err(rate)?;
        DebugRuntime::new(&self.dossier, cgroup, programme).map_err(rate)
    }

    /// Efface ce qu'un démon tué a laissé.
    pub async fn balayer(&self, driver: &RuntimeDriver) {
        if !self.dossier.exists() {
            return;
        }
        let nettoye = async {
            let ids = self.outil()?.prepare().await.map_err(rate)?;
            for id in ids {
                let _ = link::delete_netns(&driver.netns(&id));
            }
            Ok::<_, Echec>(())
        };
        if let Err(e) = nettoye.await {
            ruche_journal::warn!("instance d'une restauration coupée non effacée : {e}");
        }
    }

    /// Lance `s` sur ces volumes, et attend qu'il soit prêt.
    pub async fn lancer(
        &self,
        driver: &RuntimeDriver,
        s: &ServiceSpec,
        volumes: Vec<(String, PathBuf)>,
        plage: UidRange,
    ) -> Result<Base, Echec> {
        let rt = self.outil()?;
        // Une seconde restauration a peut-être sa propre instance : ne rien balayer.
        rt.creer_cgroups().map_err(rate)?;
        let heure = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let id = format!("reprise-{:x}", heure.map_or(0, |d| d.as_nanos()));
        let mut base = Base {
            netns: driver.netns(&id),
            id,
            rt,
            _garde: None,
            fermee: false,
        };
        let a = appreter(s, &self.secrets)?;
        let montes = s.volumes.iter().filter_map(|(n, v)| {
            let (_, host) = volumes.iter().find(|(m, _)| m == n.as_str())?;
            Some(VolumeMount {
                host: host.clone(),
                target: v.path.clone(),
            })
        });
        let montes: Vec<_> = montes.collect();
        let netns = base.netns.clone();
        tokio::task::spawn_blocking(move || link::create_netns(&netns))
            .await
            .map_err(rate)?
            .map_err(rate)?;
        let dossier = base.rt.dir(&base.id);
        let pret = driver.apart(
            &base.id,
            &dossier,
            &a.service,
            plage,
            montes,
            &base.netns,
            &a.env,
            &a.fichiers,
        );
        let (spec, secret) = pret.await.map_err(rate)?;
        base._garde = Some(base.rt.copy(&spec, secret, VIE).await.map_err(rate)?);
        base.attendre(s).await?;
        Ok(base)
    }
}

/// Une instance à part. L'abandonner la tue et efface son dossier.
#[derive(Debug)]
pub struct Base {
    id: String,
    rt: DebugRuntime,
    netns: PathBuf,
    /// La tue si le démon meurt.
    _garde: Option<Garde>,
    fermee: bool,
}

impl Drop for Base {
    fn drop(&mut self) {
        if !self.fermee {
            let (rt, id, netns) = (self.rt.clone(), self.id.clone(), self.netns.clone());
            tokio::spawn(async move { fermer(&rt, &id, &netns).await });
        }
    }
}

async fn fermer(rt: &DebugRuntime, id: &str, netns: &Path) {
    if let Err(e) = rt.close(id).await {
        ruche_journal::warn!("instance {id} non effacée : {e}");
    }
    if let Err(e) = link::delete_netns(netns) {
        ruche_journal::warn!("réseau de {id} non effacé : {e}");
    }
}

impl Base {
    /// Attend que la sonde du service réussisse plusieurs fois de suite.
    async fn attendre(&self, s: &ServiceSpec) -> Result<(), Echec> {
        let t = &s.probe_timing;
        let max = PRETE + super::restaurer::demarrage(s) + t.interval * t.failures;
        let mut demarrage = s.start.as_ref();
        let debut = Instant::now();
        let mut suite = 0;
        while suite < REUSSITES {
            if let Some(fin) = self.rt.ended(&self.id) {
                let code = match fin {
                    EndReason::Exited(c) => format!("code {c}"),
                    EndReason::Killed => "tuée".into(),
                };
                let e = rate(format!("elle s'est arrêtée au démarrage ({code})"));
                return Err(e.avec(self.derniers_mots()));
            }
            // Celle de `[demarrage]` d'abord, une fois ; puis l'autre.
            let (sonde, delai) = demarrage.map_or((&s.probe, t.timeout), |d| (&d.probe, d.timeout));
            let pourquoi = match self.sonder(sonde, delai).await {
                Ok(()) if demarrage.take().is_some() => continue,
                Ok(()) => {
                    suite += 1;
                    String::new()
                }
                Err(e) => {
                    suite = 0;
                    e
                }
            };
            if debut.elapsed() > max {
                let e = rate(format!(
                    "elle n'est pas prête après {} min ({pourquoi})",
                    max.as_secs() / 60
                ));
                return Err(e.avec(self.derniers_mots()));
            }
            tokio::time::sleep(RYTHME).await;
        }
        Ok(())
    }

    fn derniers_mots(&self) -> String {
        let fin = ruche_runtime::journal::tail(&self.rt.log(&self.id), DERNIERS_MOTS as u64);
        String::from_utf8_lossy(&fin).trim().to_owned()
    }

    /// Sa sonde. Le réseau n'est joignable que de l'intérieur : un fil y entre.
    async fn sonder(&self, sonde: &Probe, delai: Duration) -> Result<(), String> {
        let commande = match sonde {
            Probe::Exec { cmd } => cmd,
            Probe::Tcp { .. } | Probe::Http { .. } => {
                let (netns, sonde) = (self.netns.clone(), sonde.clone());
                let essai = tokio::task::spawn_blocking(move || {
                    std::thread::spawn(move || sonder_dedans(&netns, &sonde, delai))
                        .join()
                        .unwrap_or_else(|_| Err("panique".into()))
                });
                return essai.await.map_err(|e| e.to_string())?;
            }
        };
        let essai = async {
            let (mut entree, programme) = self.rt.exec(&self.id, commande, false)?;
            let _ = entree.close().await;
            programme.wait().await
        };
        match tokio::time::timeout(delai, essai).await {
            Ok(Ok(0)) => Ok(()),
            Ok(Ok(code)) => Err(format!("code {code}")),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("sans réponse".into()),
        }
    }
}

/// À lancer dans un fil à part : il ne ressort pas de ce réseau.
fn sonder_dedans(netns: &Path, sonde: &Probe, delai: Duration) -> Result<(), String> {
    let f = std::fs::File::open(netns).map_err(|e| e.to_string())?;
    nix::sched::setns(f.as_fd(), CloneFlags::CLONE_NEWNET).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let a = |port: u16| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    rt.block_on(async {
        match sonde {
            Probe::Tcp { port } => ruche_reconcile::probe::tcp(a(*port), delai).await,
            Probe::Http { path, port } => ruche_reconcile::probe::http(a(*port), path, delai).await,
            Probe::Exec { .. } => Err("sonde inattendue".into()),
        }
    })
}

impl Banc for Base {
    fn charger(&self, commande: &[String]) -> Result<(Box<dyn Entree>, Export), String> {
        let lance = self.rt.exec(&self.id, commande, true);
        let (entree, mut programme) = lance.map_err(|e| e.to_string())?;
        let fin = Box::pin(async move {
            let mut dit = Vec::new();
            let mut buf = vec![0u8; 16 << 10];
            while let Ok(n @ 1..) = programme.read(&mut buf).await {
                dit.extend_from_slice(&buf[..n]);
                let trop = dit.len().saturating_sub(DERNIERS_MOTS);
                dit.drain(..trop);
            }
            let code = programme.wait().await.map_err(|e| e.to_string())?;
            Ok((code, String::from_utf8_lossy(&dit).trim().to_owned()))
        });
        Ok((Box::new(entree), fin))
    }

    fn exporter(&self, commande: &[String], sortie: OwnedFd) -> Result<Export, String> {
        let export = self.rt.exec_flux(&self.id, commande, sortie);
        let export = export.map_err(|e| e.to_string())?;
        Ok(Box::pin(async move {
            export.fin().await.map_err(|e| e.to_string())
        }))
    }

    fn arreter(mut self: Box<Self>) -> BoxFuture<'static, Result<(), Echec>> {
        Box::pin(async move {
            let debut = Instant::now();
            let arret = self.rt.stop(&self.id, ARRET).await;
            self.fermee = true;
            fermer(&self.rt, &self.id, &self.netns).await;
            arret.map_err(rate)?;
            match debut.elapsed() >= ARRET {
                true => Err(rate(format!(
                    "elle ne s'est pas arrêtée en {} min : ses fichiers ne sont pas sûrs",
                    ARRET.as_secs() / 60
                ))),
                false => Ok(()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use ruche_config::{ConfigSpec, Object};
    use ruche_core::NamespacePath;

    use super::*;

    struct Faux(Option<ConfigSpec>);

    impl Secrets for Faux {
        fn resolve(&self, _: &NamespacePath, nom: &Name) -> Result<String, SecretError> {
            Ok(format!("clair de {nom}"))
        }
        fn config(&self, ns: &NamespacePath, nom: &Name) -> Option<ConfigSpec> {
            let c = self.0.clone();
            c.filter(|c| c.namespace == *ns && c.name == *nom)
        }
    }

    fn lire(toml: &str) -> Object {
        ruche_config::load(Path::new("x.toml"), toml)
            .unwrap()
            .object
    }

    #[test]
    fn a_database_is_reloaded_with_its_configs() {
        let zeros = "0".repeat(64);
        let Object::Service(s) = lire(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"base\"\nnamespace = \"m\"\nenv_de = [\"pg\"]\n[image]\nref = \"exemple.org/pg@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[configs]\npg = \"/etc/pg\"\n[env]\nMDP = {{ secret = \"mdp\" }}\n"
        )) else {
            panic!("pas un service");
        };
        let Object::Config(c) = lire(
            "api = \"ruche/v1\"\nkind = \"config\"\nname = \"pg\"\nnamespace = \"m\"\n[valeurs]\nLANGUE = \"fr\"\n[fichiers]\n\"pg.conf\" = \"jit = off\"\n",
        ) else {
            panic!("pas une config");
        };
        let a = appreter(&s, &Faux(Some(c))).unwrap();
        let fichier = a.service.config_files.get("/etc/pg/pg.conf");
        assert_eq!(fichier.map(String::as_str), Some("jit = off"));
        for (k, v) in [("LANGUE", "fr"), ("MDP", "clair de mdp")] {
            assert!(a.env.contains(&(k.into(), v.into())), "{:?}", a.env);
        }
        // Absente : refusée, jamais lancée sans.
        let e = appreter(&s, &Faux(None)).unwrap_err();
        assert!(e.code == "R1729" && e.texte.contains("pg"), "{e}");
    }
}
