//! Passages : de quoi joindre, depuis un projet, un service qui n'est pas sur
//! son pont. Il tourne sur une autre machine, ou une équipe l'exporte à ses
//! projets.
//!
//! Une adresse par projet et par service, jamais par machine : elle ne change
//! pas quand le service déménage, et la copie qui répond est choisie à chaque
//! connexion.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ruche_config::{Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_net::ProjectNet;
use ruche_state::{Placement, StateNode, Store};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;

use crate::cluster::Cluster;
use crate::driver::RuntimeDriver;

/// Un passage retiré reste ouvert ce temps-là : des conteneurs tiennent encore
/// son adresse du DNS.
const SURSIS: Duration = Duration::from_secs(10);
const _: () = assert!(SURSIS.as_secs() > ruche_dns::TTL as u64);
/// Connexions servies en même temps pour un projet ; les suivantes attendent.
/// Un seul ne prend pas toutes celles qui vont vers les autres machines.
const PAR_PROJET: usize = 250;

/// Service vu d'un projet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cible {
    /// Projet qui demande.
    pub pour: NamespacePath,
    /// Namespace du service.
    pub ns: NamespacePath,
    /// Service.
    pub nom: Name,
}

impl Cible {
    /// Nom du passage dans les attributions du projet qui demande.
    pub fn id(&self) -> String {
        format!("{}/{}", self.ns, self.nom)
    }
}

impl fmt::Display for Cible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{} depuis {}", self.ns, self.nom, self.pour)
    }
}

fn services(etat: &Store) -> impl Iterator<Item = &ServiceSpec> {
    let tous = etat.list(Kind::Service, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Service(s) => Some(s),
        _ => None,
    })
}

/// Passages dont `projets` ont besoin sur cette machine, avec leurs ports ;
/// sans port, le service n'en déclare aucun. `None` : la copie de l'état ne le
/// dit pas encore.
pub fn voulus(
    etat: &Store,
    place: &Placement,
    projets: &[NamespacePath],
) -> Option<BTreeMap<Cible, BTreeSet<u16>>> {
    if matches!(place, Placement::Inconnu) {
        return None;
    }
    let mut tous = BTreeMap::new();
    for s in services(etat) {
        let ici = place.repond(etat, s);
        for pour in projets {
            if ruche_authz::can_reach(pour, s) && !(ici && s.namespace == *pour) {
                let c = Cible {
                    pour: pour.clone(),
                    ns: s.namespace.clone(),
                    nom: s.name.clone(),
                };
                tous.insert(c, s.ports.iter().copied().collect());
            }
        }
    }
    Some(tous)
}

/// Le service, si `c` peut le joindre sur ce port. `de` : la machine qui le
/// demande pour ce projet, dont elle doit faire tourner un service ou une tâche.
pub fn permis<'a>(
    etat: &'a Store,
    place: &Placement,
    de: Option<u64>,
    c: &Cible,
    port: u16,
) -> Result<&'a ServiceSpec, String> {
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: c.ns.clone(),
        name: c.nom.clone(),
    };
    let Some(Object::Service(s)) = etat.get(&cle).map(|v| &v.value) else {
        return Err("ce service n'existe pas".into());
    };
    if !ruche_authz::can_reach(&c.pour, s) {
        return Err("ce projet n'y a pas droit".into());
    }
    if !s.ports.contains(&port) {
        return Err(format!("le port {port} n'est pas dans ses `ports`"));
    }
    if let Some(de) = de {
        let la = |s: &ServiceSpec| {
            let p = place.de(etat, s);
            p.is_some_and(|p| p.machine == Some(de) || p.quitte == Some(de))
        };
        if !etat
            .programmes(Some(&c.pour))
            .any(|s| s.namespace == c.pour && la(s))
        {
            return Err("la machine qui demande ne fait rien tourner de ce projet".into());
        }
    }
    Ok(s)
}

/// Port ouvert ; se ferme quand on le lâche.
#[derive(Debug)]
struct Ecoute(JoinHandle<()>);

impl Drop for Ecoute {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
struct Passage {
    addr: Ipv4Addr,
    /// Un exemplaire par connexion ouverte. Retirer l'adresse avant leur fin
    /// les figerait : plus aucun paquet, pas même la coupure.
    connexions: Arc<()>,
    ecoutes: BTreeMap<u16, Ecoute>,
    /// Depuis quand il ne sert plus.
    retire: Option<Instant>,
}

/// Là où Ruche écoute pour un projet : branché sur son pont comme une instance.
/// Personne d'autre ne s'y joint, et un programme de la machine garde ses ports.
#[derive(Debug)]
struct Projet {
    net: ProjectNet,
    netns: PathBuf,
    places: Arc<Semaphore>,
    ouverts: BTreeMap<Cible, Passage>,
}

/// Passages ouverts sur cette machine.
#[derive(Debug)]
pub struct Passages {
    driver: RuntimeDriver,
    cluster: Weak<Cluster>,
    projets: BTreeMap<NamespacePath, Projet>,
    /// Ce qui n'a pas marché ou manque, déjà dit.
    dits: BTreeSet<String>,
    neuf: bool,
    /// Lâché avec le reste : les connexions ouvertes se ferment.
    fin: watch::Sender<()>,
}

impl Passages {
    /// Aucun encore. Ceux d'un démon précédent sont retirés.
    pub async fn new(driver: RuntimeDriver, cluster: Weak<Cluster>) -> Self {
        driver.debrancher_passages(None).await;
        Passages {
            driver,
            cluster,
            projets: BTreeMap::new(),
            dits: BTreeSet::new(),
            neuf: true,
            fin: watch::Sender::new(()),
        }
    }

    /// Ouvre ce qui manque, ferme ce qui ne sert plus.
    pub async fn regler(&mut self, etat: &StateNode) {
        let nets: BTreeMap<_, _> = self.driver.projects().await.into_iter().collect();
        let noms: Vec<NamespacePath> = nets.keys().cloned().collect();
        let voulus = {
            let s = etat.read();
            voulus(&s, &etat.placement(&s), &noms)
        };
        let Some(voulus) = voulus else { return };
        if std::mem::take(&mut self.neuf) {
            let voulu =
                |ns: &NamespacePath, id: &str| voulus.keys().any(|c| c.pour == *ns && c.id() == id);
            self.driver.garder_passages(voulu).await;
        }
        let mut dits = BTreeSet::new();
        for (c, ports) in &voulus {
            if ports.is_empty() {
                dits.insert(format!(
                    "{c} : injoignable, il ne déclare aucun `ports` ; il en faut pour un service \
                     d'une autre machine ou d'une équipe"
                ));
            } else if let Err(e) = self.ouvrir(&nets[&c.pour], c, ports).await {
                dits.insert(format!("{c} : {e}"));
            }
        }
        for d in dits.difference(&self.dits) {
            ruche_journal::warn!("{d}");
        }
        self.dits = dits;
        self.fermer(&voulus).await;
    }

    async fn ouvrir(
        &mut self,
        net: &ProjectNet,
        c: &Cible,
        ports: &BTreeSet<u16>,
    ) -> Result<(), String> {
        let projet = match self.projets.get_mut(&c.pour) {
            Some(p) => p,
            None => {
                let netns = self.driver.brancher_passages(&c.pour, net).await?;
                let neuf = Projet {
                    net: net.clone(),
                    netns,
                    places: Arc::new(Semaphore::new(PAR_PROJET)),
                    ouverts: BTreeMap::new(),
                };
                self.projets.entry(c.pour.clone()).or_insert(neuf)
            }
        };
        if !projet.ouverts.contains_key(c) {
            let id = c.id();
            let addr = self.driver.ouvrir_passage(&c.pour, &projet.netns, &id);
            let neuf = Passage {
                addr: addr.await?,
                connexions: Arc::new(()),
                ecoutes: BTreeMap::new(),
                retire: None,
            };
            projet.ouverts.insert(c.clone(), neuf);
        }
        let Some(p) = projet.ouverts.get_mut(c) else {
            return Ok(());
        };
        p.retire = None;
        p.ecoutes.retain(|port, _| ports.contains(port));
        for port in ports {
            if !p.ecoutes.contains_key(port) {
                let l = ecouter(&projet.netns, p.addr, *port).await?;
                let servir = Servir {
                    port: *port,
                    cible: c.clone(),
                    connexions: Arc::downgrade(&p.connexions),
                    cluster: self.cluster.clone(),
                    places: projet.places.clone(),
                    fin: self.fin.subscribe(),
                };
                p.ecoutes
                    .insert(*port, Ecoute(tokio::spawn(servir.servir(l))));
            }
        }
        Ok(())
    }

    async fn fermer(&mut self, voulus: &BTreeMap<Cible, BTreeSet<u16>>) {
        for (ns, projet) in &mut self.projets {
            let mut finis = Vec::new();
            for (c, p) in &mut projet.ouverts {
                if voulus.get(c).is_none_or(BTreeSet::is_empty)
                    && p.retire.get_or_insert_with(Instant::now).elapsed() >= SURSIS
                {
                    p.ecoutes.clear();
                    if Arc::strong_count(&p.connexions) == 1 {
                        finis.push(c.clone());
                    }
                }
            }
            for c in finis {
                projet.ouverts.remove(&c);
                self.driver.fermer_passage(ns, &projet.netns, &c.id()).await;
            }
        }
        let vide = |p: &Projet| p.ouverts.is_empty();
        for p in self.projets.values().filter(|p| vide(p)) {
            self.driver.debrancher_passages(Some(&p.net.bridge)).await;
        }
        self.projets.retain(|_, p| !vide(p));
    }

    /// Adresse où ce projet joint ce service, s'il passe par ici.
    pub fn adresse(&self, pour: &NamespacePath, s: &ServiceSpec) -> Option<Ipv4Addr> {
        let c = Cible {
            pour: pour.clone(),
            ns: s.namespace.clone(),
            nom: s.name.clone(),
        };
        let p = self.projets.get(pour)?.ouverts.get(&c)?;
        (p.retire.is_none() && !p.ecoutes.is_empty()).then_some(p.addr)
    }
}

/// Ouvre un port dans l'espace réseau des passages.
async fn ecouter(netns: &Path, addr: Ipv4Addr, port: u16) -> Result<TcpListener, String> {
    let netns = netns.to_owned();
    let l = tokio::task::spawn_blocking(move || {
        ruche_net::link::in_netns(&netns, move || {
            Ok(std::net::TcpListener::bind((addr, port)))
        })
    });
    let l = l.await.map_err(|e| e.to_string())?;
    let l = l.map_err(|e| format!("error[{}]: {e}", e.code()))?;
    let l = l.and_then(|l| {
        l.set_nonblocking(true)?;
        TcpListener::from_std(l)
    });
    l.map_err(|e| format!("port {port} : {e}"))
}

struct Servir {
    port: u16,
    cible: Cible,
    connexions: Weak<()>,
    cluster: Weak<Cluster>,
    places: Arc<Semaphore>,
    fin: watch::Receiver<()>,
}

impl Servir {
    async fn servir(self, l: TcpListener) {
        while let Ok(place) = self.places.clone().acquire_owned().await {
            let Ok((client, _)) = l.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let (Some(cluster), Some(ouverte)) =
                (self.cluster.upgrade(), self.connexions.upgrade())
            else {
                return;
            };
            let (c, port, mut fin) = (self.cible.clone(), self.port, self.fin.clone());
            tokio::spawn(async move {
                let _tient = (place, ouverte);
                tokio::select! {
                    () = cluster.passer(&c, port, client) => {}
                    _ = fin.changed() => {}
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::{Command, Registre};

    fn ns(s: &str) -> NamespacePath {
        s.parse().unwrap()
    }

    fn cible(pour: &str, service: &str) -> Cible {
        let (n, nom) = service.rsplit_once('/').unwrap();
        Cible {
            pour: ns(pour),
            ns: ns(n),
            nom: nom.parse().unwrap(),
        }
    }

    fn service(chemin: &str, plus: &str) -> Object {
        let c = cible("maison/web", chemin);
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{}\"\nnamespace = \"{}\"\n{plus}\n\
             [image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n\
             [probe]\ntcp = true\nport = 80\n",
            c.nom,
            c.ns,
            "0".repeat(64)
        );
        ruche_config::load(std::path::Path::new("t.toml"), &t)
            .unwrap()
            .object
    }

    /// `pc` fait tourner `maison/web/site` et l'équipe exporte `maison/cache`.
    fn etat() -> Store {
        let mut s = Store::new(ruche_state::Bus::new(16));
        for o in [
            service("maison/web/site", "node = \"pc\""),
            service("maison/web/base", "ports = [5432]"),
            service("maison/web/muet", ""),
            service("maison/cache", "export = true\nports = [6379, 6380]"),
            service("maison/prive", "ports = [1]"),
            service("maison/autre/base", "ports = [5432]"),
        ] {
            s.apply(Command::Put(Box::new(o)));
        }
        s
    }

    fn sur(moi: u64) -> Placement {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut registre = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        registre.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        Placement::Cluster { moi, registre }
    }

    #[test]
    fn a_project_gets_a_passage_to_what_is_not_on_its_bridge() {
        let e = etat();
        let vus = |p: &Placement| -> Vec<(String, Vec<u16>)> {
            let v = voulus(&e, p, &[ns("maison/web")]).unwrap().into_iter();
            v.map(|(c, p)| (c.id(), p.into_iter().collect())).collect()
        };
        let cache = ("maison/cache".to_owned(), vec![6379, 6380]);
        // Une seule machine : les ponts des projets ne se joignent pas.
        assert_eq!(vus(&Placement::Seule), std::slice::from_ref(&cache));
        assert_eq!(
            vus(&sur(1)),
            [cache.clone(), ("maison/web/site".into(), vec![])]
        );
        assert_eq!(
            vus(&sur(2)),
            [
                cache,
                ("maison/web/base".into(), vec![5432]),
                ("maison/web/muet".into(), vec![])
            ]
        );
        assert_eq!(voulus(&e, &Placement::Inconnu, &[ns("maison/web")]), None);
        assert!(voulus(&e, &sur(2), &[]).unwrap().is_empty());
    }

    #[test]
    fn the_machine_of_the_service_checks_who_asks() {
        let e = etat();
        let dit = |de, pour, service, port| {
            let r = permis(&e, &sur(1), de, &cible(pour, service), port);
            r.err().unwrap_or_default()
        };
        // `pc` (2) fait tourner `maison/web/site`.
        assert_eq!(dit(Some(2), "maison/web", "maison/web/base", 5432), "");
        assert_eq!(dit(Some(2), "maison/web", "maison/cache", 6380), "");
        for (de, pour, service, port, raison) in [
            (Some(2), "maison/web", "maison/web/base", 22, "`ports`"),
            (Some(2), "maison/web", "maison/web/rien", 22, "n'existe pas"),
            (Some(2), "maison/web", "maison/prive", 1, "pas droit"),
            (
                Some(2),
                "maison/web",
                "maison/autre/base",
                5432,
                "pas droit",
            ),
            // Rien de ce projet sur `pc` : une machine piratée ne se fait pas
            // passer pour lui.
            (
                Some(2),
                "maison/autre",
                "maison/autre/base",
                5432,
                "ne fait rien",
            ),
            (
                Some(3),
                "maison/web",
                "maison/web/base",
                5432,
                "ne fait rien",
            ),
        ] {
            let d = dit(de, pour, service, port);
            assert!(d.contains(raison), "{service} : {d}");
        }
        assert_eq!(dit(None, "maison/autre", "maison/autre/base", 5432), "");
    }
}
