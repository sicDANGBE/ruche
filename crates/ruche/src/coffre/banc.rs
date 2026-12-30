//! Service lancé à part pour recharger une base : même image, mêmes réglages et
//! mêmes secrets, sur des volumes neufs.
//!
//! Il n'a que son propre réseau, vide : il ne joint personne et personne ne le
//! joint. Un projet entier en partage un ([`Salle`]), où ses services se trouvent par leurs
//! noms, et que rien ne relie à la machine. Il est hors de vue du réconciliateur, dans un cgroup à lui, et meurt
//! avec le démon.

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use nix::sched::CloneFlags;
use ruche_config::{EnvValue, Probe, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_dns::{DnsServer, Zone};
use ruche_net::{NetError, ProjectNet, link};
use ruche_reconcile::{SecretError, Secrets};
use ruche_reprise::Reserve;
use ruche_runtime::debug::{DebugRuntime, EndReason};
use ruche_runtime::spec::{UidRange, VolumeMount};
use ruche_runtime::{Garde, Input};
use tokio::sync::watch;
use tokio::task::JoinHandle;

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
/// Attente au plus avant de relancer un service qui s'arrête, le temps que ceux dont il a
/// besoin soient là.
const RELANCE: Duration = Duration::from_secs(15);
/// Derniers essais de la sonde, une fois tout le projet prêt.
const DERNIERS: u32 = 5;
/// Début du nom de tout ce qui est à part.
const DEBUT: &str = "reprise-";
/// Ce que les instances d'un essai lisent, et écrivent, par seconde, toutes ensemble : le
/// disque est aussi celui des services.
const DEBIT: u64 = 64 << 20;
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
    /// Dossier de leurs réseaux, à part de ceux des vrais services : un service peut
    /// s'appeler `reprise`.
    pub reseaux: PathBuf,
    /// Secrets des services.
    pub secrets: SecretReader,
    /// Instances d'essai en cours, qui partagent un groupe.
    essais: Arc<Mutex<usize>>,
}

/// Une instance d'essai, tant qu'elle n'est pas effacée. La dernière emporte leur groupe : la
/// 0.5.0 ne saurait pas le balayer. Compté, il ne part pas pendant qu'une autre y entre.
#[derive(Debug)]
struct EnEssai(Arc<Mutex<usize>>, DebugRuntime);

impl EnEssai {
    fn new(essais: &Arc<Mutex<usize>>, rt: &DebugRuntime) -> Self {
        *essais.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        EnEssai(essais.clone(), rt.clone())
    }
}

impl Drop for EnEssai {
    fn drop(&mut self) {
        let mut n = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *n -= 1;
        if *n == 0 {
            self.1.retirer_groupes();
        }
    }
}

fn rate(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1729", format!("instance à part : {e}"))
}

/// Début de ce que dit une image introuvable.
const SANS_IMAGE: &str = "son image ne s'obtient pas";

/// Le registre refuse, ou la place manque : rien n'a été lancé.
pub(super) fn sans_image(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1729", format!("{SANS_IMAGE} : {e}"))
}

/// Vrai si l'instance n'a pas été lancée faute d'image. Une image obtenue, et mauvaise, est
/// une autre erreur.
pub(super) fn est_sans_image(e: &Echec) -> bool {
    e.code == "R1729" && e.texte.starts_with(SANS_IMAGE)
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
    /// Ceux de ce dossier de données ; `cgroup` : celui des applications.
    pub fn new(data: &Path, cgroup: PathBuf, secrets: SecretReader) -> Self {
        Bancs {
            dossier: data.join("reprises"),
            cgroup,
            reseaux: reseaux(data),
            secrets,
            essais: Arc::default(),
        }
    }

    fn outil(&self) -> Result<DebugRuntime, Echec> {
        let mut cgroup = self.cgroup.as_os_str().to_owned();
        cgroup.push("-reprise");
        let programme = std::env::current_exe().map_err(rate)?;
        DebugRuntime::new(&self.dossier, cgroup, programme).map_err(rate)
    }

    /// Efface ce qu'un démon tué a laissé.
    pub async fn balayer(&self, driver: &RuntimeDriver) {
        if self.dossier.exists() {
            let nettoye = async { self.outil()?.prepare().await.map_err(rate) };
            match nettoye.await {
                // Jusqu'à la 0.5.0, leurs réseaux étaient avec ceux des services.
                Ok(ids) => ids.iter().for_each(|id| oublier_reseau(&driver.netns(id))),
                Err(e) => {
                    ruche_journal::warn!("instance d'une restauration coupée non effacée : {e}");
                }
            }
        }
        balayer_reseaux(&self.reseaux);
    }

    /// Lance `s` sur ces volumes, et attend qu'il soit prêt. `essai` : son disque est freiné ;
    /// une vraie restauration va aussi vite qu'elle peut.
    pub async fn lancer(
        &self,
        driver: &RuntimeDriver,
        s: &ServiceSpec,
        volumes: Vec<(String, PathBuf)>,
        plage: UidRange,
        essai: bool,
    ) -> Result<Base, Echec> {
        let ou = if essai { Ou::Essai } else { Ou::Seul };
        driver.obtenir(s).await.map_err(sans_image)?;
        let base = self.demarrer(driver, s, &volumes, plage, ou).await?;
        let max = patience(s);
        match base.attendre(s, Instant::now() + max).await {
            Ok(()) => Ok(base),
            Err(Attente::Arretee(code)) => {
                let e = rate(format!("elle s'est arrêtée au démarrage ({code})"));
                Err(e.avec(base.derniers_mots()))
            }
            Err(Attente::PasPrete(pourquoi)) => {
                let e = rate(format!(
                    "elle n'est pas prête après {} min ({pourquoi})",
                    max.as_secs() / 60
                ));
                Err(e.avec(base.derniers_mots()))
            }
        }
    }

    /// Lance tous ces services, chacun sur ses volumes, dans une [`Salle`] à eux : le relevé
    /// de chacun, une fois tout effacé.
    pub async fn ensemble(
        &self,
        driver: &RuntimeDriver,
        ns: &NamespacePath,
        services: Vec<(ServiceSpec, Vec<(String, PathBuf)>)>,
        plage: UidRange,
    ) -> Result<Vec<Releve>, Echec> {
        for (s, _) in &services {
            let image = driver.obtenir(s).await;
            image.map_err(|e| sans_image(format!("{} : {e}", s.name)))?;
        }
        self.outil()?.creer_cgroups().map_err(rate)?;
        let net = driver.project_net(ns).await.map_err(rate)?;
        let noms = services.iter().map(|(s, _)| s.name.clone()).collect();
        let salle = Salle::ouvrir(&self.reseaux, ns, net, noms).await?;
        let vies = services.iter().enumerate().map(|(i, (s, volumes))| {
            let place = (&salle, i);
            async move {
                let debut = Instant::now();
                let vie = self.vivre(driver, s, volumes, plage, place).await;
                (s, debut.elapsed(), vie)
            }
        });
        // Prêts ou non, tous restent là pour les autres jusqu'à la fin.
        let vies = futures::future::join_all(vies).await;
        let mut releves = vec![];
        for (s, duree, vie) in &vies {
            let pret = match vie {
                Ok(base) => base.encore_la(s).await,
                Err(e) => Err(e.clone()),
            };
            releves.push(Releve {
                service: s.name.clone(),
                pret: pret.map(|()| *duree),
            });
        }
        let bases = vies.into_iter().filter_map(|(_, _, vie)| vie.ok());
        futures::future::join_all(bases.map(Base::finir)).await;
        salle.fermer().await;
        Ok(releves)
    }

    /// Lance un service d'un projet jusqu'à ce qu'il soit prêt, et le relance s'il s'arrête :
    /// une base n'est pas là aussitôt. Seul un service prêt se trouve par son nom.
    async fn vivre(
        &self,
        driver: &RuntimeDriver,
        s: &ServiceSpec,
        volumes: &[(String, PathBuf)],
        plage: UidRange,
        (salle, place): (&Salle, usize),
    ) -> Result<Base, String> {
        let limite = Instant::now() + patience(s);
        let addr = salle.adresse(place)?;
        let mut attente = RYTHME;
        loop {
            let lance = self.demarrer(driver, s, volumes, plage, Ou::Salle(salle, addr));
            let base = lance.await.map_err(|e| e.sans_detail().to_string())?;
            let code = match base.attendre(s, limite).await {
                Ok(()) => {
                    salle.annoncer(&s.name, addr);
                    return Ok(base);
                }
                Err(Attente::PasPrete(pourquoi)) => {
                    base.finir().await;
                    return Err(format!("pas prêt à temps ({pourquoi})"));
                }
                Err(Attente::Arretee(code)) => code,
            };
            base.finir().await;
            if Instant::now() + attente > limite {
                return Err(format!("il s'arrête à chaque démarrage ({code})"));
            }
            tokio::time::sleep(attente).await;
            attente = (attente * 2).min(RELANCE);
        }
    }

    /// Lance `s` sans attendre qu'il soit prêt.
    async fn demarrer(
        &self,
        driver: &RuntimeDriver,
        s: &ServiceSpec,
        volumes: &[(String, PathBuf)],
        plage: UidRange,
        ou: Ou<'_>,
    ) -> Result<Base, Echec> {
        let rt = self.outil()?;
        // Une seconde restauration a peut-être sa propre instance : ne rien balayer.
        rt.creer_cgroups().map_err(rate)?;
        let mut id = nouvel_id();
        if let Ou::Salle(_, addr) = ou {
            // Lancés au même instant, ils n'ont pas le même nom.
            id = format!("{id}-{}", addr.octets()[3]);
        }
        let a = appreter(s, &self.secrets)?;
        let netns = Reseau::creer(link::netns_path(&self.reseaux, &id)).await?;
        let espace = netns.0.clone();
        let essai = (!matches!(ou, Ou::Seul)).then(|| EnEssai::new(&self.essais, &rt));
        let mut base = Base {
            sonde: match ou {
                // Comme en vrai : jointe de dehors, à son adresse.
                Ou::Salle(salle, addr) => (salle.netns.0.clone(), addr),
                Ou::Seul | Ou::Essai => (espace.clone(), Ipv4Addr::LOCALHOST),
            },
            netns: Some(netns),
            essai,
            id,
            rt,
            _garde: None,
        };
        let montes = s.volumes.iter().filter_map(|(n, v)| {
            let (_, host) = volumes.iter().find(|(m, _)| m == n.as_str())?;
            Some(VolumeMount {
                host: host.clone(),
                target: v.path.clone(),
            })
        });
        let montes: Vec<_> = montes.collect();
        let (addr, passerelle) = match ou {
            Ou::Salle(salle, addr) => {
                salle.relier(&base.id, &espace, addr).await?;
                (addr, salle.net.gateway)
            }
            Ou::Seul | Ou::Essai => (Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST),
        };
        let dossier = base.rt.dir(&base.id);
        let pret = driver.apart(
            &base.id,
            &dossier,
            &a.service,
            plage,
            montes,
            (&espace, addr, passerelle),
            &a.env,
            &a.fichiers,
        );
        let (spec, secret) = pret.await.map_err(rate)?;
        if !matches!(ou, Ou::Seul) {
            let freine = base.rt.freiner(&base.id, driver.racine_volumes(), DEBIT);
            if let Err(e) = freine {
                ruche_journal::info!("{} : disque de l'essai non freiné : {e}", s.name);
            }
        }
        base._garde = Some(base.rt.copy(&spec, secret, VIE).await.map_err(rate)?);
        Ok(base)
    }
}

fn reseaux(data: &Path) -> PathBuf {
    data.join("netns-reprises")
}

/// Aucune instance à part ne tourne encore : tout y est à effacer.
fn balayer_reseaux(dossier: &Path) {
    for r in std::fs::read_dir(dossier).into_iter().flatten().flatten() {
        oublier_reseau(&r.path());
    }
}

fn nouvel_id() -> String {
    let heure = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    format!("{DEBUT}{:x}", heure.map_or(0, |d| d.as_nanos()))
}

/// Où lancer une instance à part.
#[derive(Clone, Copy)]
enum Ou<'a> {
    /// Seule, pour une vraie restauration.
    Seul,
    /// Seule, pour un essai.
    Essai,
    /// Avec tout son projet, à cette adresse, pour un essai.
    Salle(&'a Salle, Ipv4Addr),
}

/// Un espace réseau à part, effacé quand il disparaît.
#[derive(Debug)]
struct Reseau(PathBuf);

impl Reseau {
    async fn creer(chemin: PathBuf) -> Result<Reseau, Echec> {
        Reseau::avec(chemin, link::create_netns).await
    }

    /// Le crée par `f`. Coupé pendant ce temps, il est effacé dès que `f` a fini.
    async fn avec(
        chemin: PathBuf,
        f: impl FnOnce(&Path) -> Result<(), NetError> + Send + 'static,
    ) -> Result<Reseau, Echec> {
        let r = Reseau(chemin);
        sur_le_reseau(move || f(&r.0).map(|()| r)).await
    }
}

impl Drop for Reseau {
    fn drop(&mut self) {
        oublier_reseau(&self.0);
    }
}

async fn sur_le_reseau<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, NetError> + Send + 'static,
) -> Result<T, Echec> {
    let fait = tokio::task::spawn_blocking(f).await;
    fait.map_err(rate)?.map_err(rate)
}

/// Temps laissé à un service pour être prêt.
fn patience(s: &ServiceSpec) -> Duration {
    let t = &s.probe_timing;
    PRETE + super::restaurer::demarrage(s) + t.interval * t.failures
}

/// Ce qu'un service d'un projet relancé à part a donné.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Releve {
    /// Son nom.
    pub service: Name,
    /// Temps qu'il a mis à être prêt ; ou pourquoi il ne l'est pas, sans rien de ce qu'il a
    /// écrit.
    pub pret: Result<Duration, String>,
}

/// Le réseau d'un projet relancé à part : un pont et son DNS, dans un espace réseau que rien
/// ne relie à celui de la machine. Ni courriel, ni paiement, ni appel n'en sort, quoi que
/// fassent les services : il n'y a pas de chemin, et non une règle qui le ferme.
#[derive(Debug)]
struct Salle {
    netns: Reseau,
    net: ProjectNet,
    ns: NamespacePath,
    /// Adresses des services, vides tant qu'ils ne sont pas prêts.
    prets: Mutex<BTreeMap<Name, Vec<Ipv4Addr>>>,
    zone: watch::Sender<Arc<Zone>>,
    dns: JoinHandle<()>,
}

impl Salle {
    async fn ouvrir(
        reseaux: &Path,
        ns: &NamespacePath,
        net: ProjectNet,
        noms: Vec<Name>,
    ) -> Result<Salle, Echec> {
        let prets: BTreeMap<_, _> = noms.into_iter().map(|n| (n, vec![])).collect();
        let (zone, vue) = watch::channel(Arc::new(Zone::fermee(ns, &prets)));
        let netns = Reseau::creer(link::netns_path(reseaux, &nouvel_id())).await?;
        let (dedans, pont) = (netns.0.clone(), net.clone());
        let ici = tokio::runtime::Handle::current();
        let dns = sur_le_reseau(move || {
            link::in_netns(&dedans, move || {
                link::ensure_bridge(&pont)?;
                // Ouvert ici, il n'entend et ne répond que dans la salle.
                let ecoute = SocketAddr::from((pont.gateway, 53));
                let personne = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
                let _entre = ici.enter();
                let reserve = Reserve::aucune();
                Ok(ici.block_on(DnsServer::bind(ecoute, vue, personne, &reserve)))
            })
        });
        let dns = dns.await?.map_err(rate)?;
        Ok(Salle {
            netns,
            net,
            ns: ns.clone(),
            prets: Mutex::new(prets),
            zone,
            dns: tokio::spawn(dns.run()),
        })
    }

    /// Adresse du énième service.
    fn adresse(&self, place: usize) -> Result<Ipv4Addr, String> {
        let [a, b, c, _] = self.net.subnet.octets();
        let d = u8::try_from(place + 2).ok().filter(|d| *d < 255);
        d.map(|d| Ipv4Addr::new(a, b, c, d))
            .ok_or_else(|| "trop de services pour un seul réseau".into())
    }

    /// Relie l'espace d'une instance au pont. L'autre bout du câble reste dans la salle.
    async fn relier(&self, id: &str, netns: &Path, addr: Ipv4Addr) -> Result<(), Echec> {
        let (salle, net) = (self.netns.0.clone(), self.net.clone());
        let (id, netns) = (id.to_owned(), netns.to_owned());
        sur_le_reseau(move || link::in_netns(&salle, move || link::attach(&id, &netns, &net, addr)))
            .await
    }

    fn annoncer(&self, service: &Name, addr: Ipv4Addr) {
        let mut prets = self.prets.lock().unwrap_or_else(PoisonError::into_inner);
        prets.insert(service.clone(), vec![addr]);
        let zone = Zone::fermee(&self.ns, &prets);
        self.zone.send_replace(Arc::new(zone));
    }

    async fn fermer(mut self) {
        self.dns.abort();
        let _ = (&mut self.dns).await;
    }
}

impl Drop for Salle {
    fn drop(&mut self) {
        self.dns.abort();
    }
}

fn oublier_reseau(netns: &Path) {
    if let Err(e) = link::delete_netns(netns) {
        ruche_journal::warn!("réseau {} non effacé : {e}", netns.display());
    }
}

/// Une instance à part. L'abandonner la tue et efface son dossier.
#[derive(Debug)]
pub struct Base {
    id: String,
    rt: DebugRuntime,
    /// Vide une fois qu'elle est fermée.
    netns: Option<Reseau>,
    essai: Option<EnEssai>,
    /// D'où la sonder, et à quelle adresse.
    sonde: (PathBuf, Ipv4Addr),
    /// La tue si le démon meurt.
    _garde: Option<Garde>,
}

impl Drop for Base {
    fn drop(&mut self) {
        if let Some(netns) = self.netns.take() {
            let (rt, id, essai) = (self.rt.clone(), self.id.clone(), self.essai.take());
            tokio::spawn(async move {
                fermer(&rt, &id, Some(netns)).await;
                drop(essai);
            });
        }
    }
}

/// Son réseau part après elle.
async fn fermer(rt: &DebugRuntime, id: &str, netns: Option<Reseau>) {
    if let Err(e) = rt.close(id).await {
        ruche_journal::warn!("instance {id} non effacée : {e}");
    }
    drop(netns);
}

/// Pourquoi une instance n'est pas prête.
enum Attente {
    /// Elle s'est arrêtée, avec ce code.
    Arretee(String),
    /// Sa sonde échoue encore, et dit ceci.
    PasPrete(String),
}

impl Base {
    /// Attend que la sonde du service réussisse plusieurs fois de suite.
    async fn attendre(&self, s: &ServiceSpec, limite: Instant) -> Result<(), Attente> {
        let t = &s.probe_timing;
        let mut demarrage = s.start.as_ref();
        let mut suite = 0;
        while suite < REUSSITES {
            if let Some(code) = self.arretee() {
                return Err(Attente::Arretee(code));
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
            if Instant::now() > limite {
                return Err(Attente::PasPrete(pourquoi));
            }
            tokio::time::sleep(RYTHME).await;
        }
        Ok(())
    }

    fn arretee(&self) -> Option<String> {
        Some(match self.rt.ended(&self.id)? {
            EndReason::Exited(c) => format!("code {c}"),
            EndReason::Killed => "tuée".into(),
        })
    }

    /// Une fois tout le projet prêt, sa sonde répond toujours.
    async fn encore_la(&self, s: &ServiceSpec) -> Result<(), String> {
        let mut dit = String::new();
        for _ in 0..DERNIERS {
            if let Some(code) = self.arretee() {
                return Err(format!("prêt, puis arrêté ({code})"));
            }
            match self.sonder(&s.probe, s.probe_timing.timeout).await {
                Ok(()) => return Ok(()),
                Err(e) => dit = e,
            }
            tokio::time::sleep(RYTHME).await;
        }
        Err(format!("prêt, puis sa sonde échoue ({dit})"))
    }

    /// La tue, et n'en laisse rien. Ses volumes ne servent plus.
    async fn finir(mut self) {
        let netns = self.netns.take();
        fermer(&self.rt, &self.id, netns).await;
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
                let ((netns, addr), sonde) = (self.sonde.clone(), sonde.clone());
                let essai = tokio::task::spawn_blocking(move || {
                    std::thread::spawn(move || sonder_dedans(&netns, addr, &sonde, delai))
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
fn sonder_dedans(
    netns: &Path,
    addr: Ipv4Addr,
    sonde: &Probe,
    delai: Duration,
) -> Result<(), String> {
    let f = std::fs::File::open(netns).map_err(|e| e.to_string())?;
    nix::sched::setns(f.as_fd(), CloneFlags::CLONE_NEWNET).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let a = |port: u16| SocketAddr::from((addr, port));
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
            let netns = self.netns.take();
            fermer(&self.rt, &self.id, netns).await;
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

    /// Le groupe des essais part avec le dernier, jamais sous un autre qui commence.
    #[test]
    fn trial_group_leaves_with_the_last_trial() {
        let d = tempfile::tempdir().unwrap();
        let groupe = d.path().join("cgroup/eq.essais");
        std::fs::create_dir_all(&groupe).unwrap();
        let racine = d.path().join("cgroup");
        let rt = DebugRuntime::new(d.path().join("etat"), racine, "/bin/true").unwrap();
        let essais = Arc::default();
        let [un, deux] = [(); 2].map(|()| EnEssai::new(&essais, &rt));
        drop(un);
        assert!(groupe.exists());
        drop(deux);
        assert!(!groupe.exists());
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

    /// Un vrai service a le droit de s'appeler `reprise` : ses réseaux restent.
    #[test]
    fn sweep_spares_a_service_named_reprise() {
        let d = tempfile::tempdir().unwrap();
        let vrai = link::netns_path(&d.path().join("netns"), "reprise-52f08ac6-8da305eb-0");
        let coupes = ["reprise-18c1", "reprise-18c1-2"].map(|n| reseaux(d.path()).join(n));
        for r in coupes.iter().chain([&vrai]) {
            std::fs::create_dir_all(r.parent().unwrap()).unwrap();
            std::fs::write(r, "").unwrap();
        }
        balayer_reseaux(&reseaux(d.path()));
        assert!(vrai.exists(), "le réseau du vrai service est effacé");
        assert!(coupes.iter().all(|r| !r.exists()));
    }

    /// Coupé pendant qu'il se crée, un réseau ne reste pas jusqu'au démarrage suivant.
    #[tokio::test]
    async fn network_cut_while_created_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let chemin = d.path().join("reprise-1");
        let (cree, vu) = std::sync::mpsc::channel();
        let (va, attendre) = std::sync::mpsc::channel::<()>();
        let creer = Reseau::avec(chemin.clone(), move |p| {
            std::fs::write(p, "").unwrap();
            cree.send(()).unwrap();
            let _ = attendre.recv();
            Ok(())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), creer)
                .await
                .is_err()
        );
        vu.recv().unwrap();
        assert!(chemin.exists());
        va.send(()).unwrap();
        let debut = Instant::now();
        while chemin.exists() {
            assert!(debut.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
