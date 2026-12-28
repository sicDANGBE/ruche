//! Sur quelle machine tourne chaque service.
//!
//! Un service nomme sa machine (`node`) ; sinon Ruche la choisit, et l'écrit à
//! côté de sa déclaration. Sans choix écrit, il est sur la machine qui a créé
//! le cluster. Changer de machine un service sans volume se fait en deux
//! temps : la nouvelle le lance pendant que l'ancienne sert encore, puis le
//! maître écrit que c'est fait.

use ruche_config::{Kind, Object, ServiceSpec, TacheSpec};
use ruche_core::{Name, NamespacePath};
use serde::{Deserialize, Serialize};

use crate::registre::Registre;
use crate::store::{Command, Store};

/// Déménagements en cours : `place/<namespace>/<service>`, vide une fois fini.
const BLOB: &str = "place/";
/// Machines choisies par Ruche : `choix/<namespace>/<service>`, un numéro.
const CHOIX: &str = "choix/";

/// Service qui change de machine, sous sa forme dans l'état.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Trajet {
    /// Machine qui sert encore.
    de: u64,
    /// Machine qui le lance.
    vers: u64,
}

fn blob(ns: &NamespacePath, service: &Name) -> String {
    format!("{BLOB}{ns}/{service}")
}

pub(crate) fn choix(ns: &NamespacePath, service: &Name) -> String {
    format!("{CHOIX}{ns}/{service}")
}

/// Machine que Ruche a choisie pour ce service, si elle est encore là.
pub fn choisie(etat: &Store, r: &Registre, s: &ServiceSpec) -> Option<u64> {
    r.numero(ecrit(etat, s)?).map(|m| m.id)
}

/// Machine où va ce service ; `None` : elle n'est plus dans le cluster.
pub fn machine(etat: &Store, r: &Registre, s: &ServiceSpec) -> Option<u64> {
    if !s.se_place() {
        return r.place(s.node.as_ref());
    }
    // Il allait vers une machine sortie du cluster : il reste sur l'autre.
    if let Some(t) = trajet(etat, s)
        && r.numero(t.vers).is_none()
        && r.numero(t.de).is_some()
    {
        return Some(t.de);
    }
    match ecrit(etat, s) {
        // Le choix d'une machine sortie est à refaire.
        Some(id) if s.node.is_none() => r.numero(id).map(|m| m.id),
        Some(id) => (r.numero(id).map(|m| m.id)).or_else(|| r.place(s.node.as_ref())),
        None => r.place(s.node.as_ref()),
    }
}

fn trajet(etat: &Store, s: &ServiceSpec) -> Option<Trajet> {
    serde_json::from_slice(etat.blob(&blob(&s.namespace, &s.name))?).ok()
}

fn ecrit(etat: &Store, s: &ServiceSpec) -> Option<u64> {
    serde_json::from_slice(etat.blob(&choix(&s.namespace, &s.name))?).ok()
}

/// Où est un service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// Machine choisie ; `None` : elle n'est plus dans le cluster.
    pub machine: Option<u64>,
    /// Ancienne machine, tant que la nouvelle n'a pas pris la suite.
    pub quitte: Option<u64>,
}

impl Place {
    /// Machine qui répond pour ce service.
    pub fn sert(&self) -> Option<u64> {
        self.quitte.or(self.machine)
    }
}

/// Cette machine, et les places que donne le registre.
#[derive(Debug, Clone)]
pub enum Placement {
    /// Une seule machine : tout est ici.
    Seule,
    /// Copie incomplète, ou état en cours de remplacement : ne rien lancer ni
    /// arrêter sur la foi de ce qu'elle dit.
    Inconnu,
    /// Plusieurs machines.
    Cluster {
        /// Numéro de celle-ci.
        moi: u64,
        /// Machines.
        registre: Registre,
    },
}

impl Placement {
    /// Vrai si ce qui nomme cette machine (service ou compte) est ici.
    pub fn ici(&self, node: Option<&Name>) -> bool {
        match self {
            Placement::Seule => true,
            Placement::Inconnu => false,
            Placement::Cluster { moi, registre } => registre.place(node) == Some(*moi),
        }
    }

    /// Où est ce service ; `None` hors d'un cluster.
    pub fn de(&self, etat: &Store, s: &ServiceSpec) -> Option<Place> {
        let Placement::Cluster { registre, .. } = self else {
            return None;
        };
        let machine = machine(etat, registre, s);
        let trajet = trajet(etat, s);
        // Celui d'un choix plus ancien ne compte plus.
        let quitte = trajet.filter(|t| Some(t.vers) == machine && t.de != t.vers);
        // Deux machines n'écrivent jamais les données d'un même service.
        let quitte = quitte.filter(|_| !s.is_stateful());
        Some(Place {
            machine,
            quitte: quitte
                .map(|t| t.de)
                .filter(|i| registre.numero(*i).is_some()),
        })
    }

    /// Vrai si l'état garde un déménagement de ce service, même sans effet.
    pub fn en_trajet(etat: &Store, s: &ServiceSpec) -> bool {
        etat.blob(&blob(&s.namespace, &s.name))
            .is_some_and(|b| !b.is_empty())
    }

    /// Machine qui répond pour ce service, ou pour un service inconnu (`None`) ;
    /// rien hors d'un cluster, ou si elle n'y est plus.
    pub fn sert(&self, etat: &Store, s: Option<&ServiceSpec>) -> Option<u64> {
        let Placement::Cluster { registre, .. } = self else {
            return None;
        };
        match s {
            Some(s) => self.de(etat, s)?.sert(),
            None => registre.place(None),
        }
    }

    /// Vrai si cette machine fait tourner ce service.
    pub fn lance(&self, etat: &Store, s: &ServiceSpec) -> bool {
        self.est_ici(etat, s, |p, moi| {
            p.machine == Some(moi) || p.quitte == Some(moi)
        })
    }

    /// Vrai si c'est cette machine qui répond pour ce service.
    pub fn repond(&self, etat: &Store, s: &ServiceSpec) -> bool {
        self.est_ici(etat, s, |p, moi| p.sert() == Some(moi))
    }

    fn est_ici(&self, etat: &Store, s: &ServiceSpec, f: impl Fn(&Place, u64) -> bool) -> bool {
        match (self, self.de(etat, s)) {
            (Placement::Cluster { moi, .. }, Some(p)) => f(&p, *moi),
            _ => matches!(self, Placement::Seule),
        }
    }

    /// Services que cette machine fait tourner ; `None` : elle ne le sait pas
    /// encore.
    pub fn services(&self, etat: &Store) -> Option<Vec<ServiceSpec>> {
        let miens = services(etat).filter(|s| self.lance(etat, s));
        (!matches!(self, Placement::Inconnu)).then(|| miens.cloned().collect())
    }

    /// Services sans données que d'autres machines font tourner.
    pub fn partis(&self, etat: &Store) -> Vec<ServiceSpec> {
        let autres = services(etat).filter(|s| !self.lance(etat, s) && !s.is_stateful());
        autres.cloned().collect()
    }

    /// Services et tâches de cette machine ; rien si elle ne le sait pas encore.
    pub fn programmes(&self, etat: &Store) -> Vec<ServiceSpec> {
        let tous = etat.programmes(None);
        tous.filter(|s| self.lance(etat, s)).cloned().collect()
    }

    /// Tâches que lance cette machine ; `None` : elle ne le sait pas encore.
    /// Une tâche n'a jamais deux machines : [`Command::quitter`] ne vaut que
    /// pour un service.
    pub fn taches(&self, etat: &Store) -> Option<Vec<TacheSpec>> {
        let toutes = etat.list(Kind::Tache, None).into_iter();
        let miennes = toutes.filter_map(|v| match &v.value {
            Object::Tache(t) if self.repond(etat, &t.programme) => Some(t.clone()),
            _ => None,
        });
        (!matches!(self, Placement::Inconnu)).then(|| miennes.collect())
    }

    /// Services en cours de déménagement, avec leur nouvelle machine.
    pub fn en_route(&self, etat: &Store) -> Vec<(ServiceSpec, u64)> {
        let en_route = |s: &ServiceSpec| {
            let p = self.de(etat, s)?;
            p.quitte?;
            Some((s.clone(), p.machine?))
        };
        services(etat).filter_map(en_route).collect()
    }
}

fn services(etat: &Store) -> impl Iterator<Item = &ServiceSpec> {
    let tous = etat.list(Kind::Service, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Service(s) => Some(s),
        _ => None,
    })
}

impl Command {
    /// Le service passe de la machine `de` à la machine `vers`, qui prendra la
    /// suite une fois prête. À écrire avant sa nouvelle déclaration.
    pub fn quitter(ns: &NamespacePath, service: &Name, de: u64, vers: u64) -> Command {
        Command::PutBlob {
            key: blob(ns, service),
            value: serde_json::to_vec(&Trajet { de, vers }).unwrap_or_default(),
        }
    }

    /// Ruche met ce service sur cette machine ; `None` : retour à `node`.
    pub fn choisir(ns: &NamespacePath, service: &Name, machine: Option<u64>) -> Command {
        Command::PutBlob {
            key: choix(ns, service),
            value: machine.map_or(vec![], |m| m.to_string().into_bytes()),
        }
    }

    /// La nouvelle machine a pris la suite : l'ancienne arrête le service.
    pub fn arrive(ns: &NamespacePath, service: &Name) -> Command {
        Command::PutBlob {
            key: blob(ns, service),
            value: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Bus;
    use ruche_lien::{ClePublique, Role};

    fn n(s: &str) -> Name {
        s.parse().unwrap()
    }

    fn service(node: Option<&str>) -> ServiceSpec {
        lire(node, "")
    }

    fn lire(node: Option<&str>, fin: &str) -> ServiceSpec {
        let node = node.map_or(String::new(), |m| format!("node = \"{m}\"\n"));
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"a/x\"\n{node}[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        );
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        let Object::Service(s) = o.object else {
            unreachable!()
        };
        s
    }

    fn cluster(moi: u64) -> Placement {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut registre = Registre::nouveau(n("dsm01"), k(1), vec![]);
        registre.ajouter(n("pc"), k(2), Role::Confiance, vec![]);
        registre.ajouter(n("ionos"), k(3), Role::Temoin, vec![]);
        Placement::Cluster { moi, registre }
    }

    /// Machines qui lancent ce service, puis celle qui répond.
    fn lu(etat: &Store, s: &ServiceSpec) -> (Vec<u64>, Vec<u64>) {
        let par = |f: fn(&Placement, &Store, &ServiceSpec) -> bool| {
            (1..=3).filter(|m| f(&cluster(*m), etat, s)).collect()
        };
        (par(Placement::lance), par(Placement::repond))
    }

    #[test]
    fn each_service_runs_on_one_machine() {
        let etat = Store::new(Bus::new(4));
        assert_eq!(lu(&etat, &service(None)), (vec![1], vec![1]));
        assert_eq!(lu(&etat, &service(Some("pc"))), (vec![2], vec![2]));
        assert_eq!(lu(&etat, &service(Some("ionos"))), (vec![3], vec![3]));
        // Machine exclue : personne ne le reprend.
        assert_eq!(lu(&etat, &service(Some("vieux"))), (vec![], vec![]));
        assert!(Placement::Seule.lance(&etat, &service(Some("vieux"))));
        assert!(!Placement::Inconnu.lance(&etat, &service(None)));
        assert_eq!(Placement::Inconnu.services(&etat), None);
        assert_eq!(Placement::Seule.services(&etat), Some(vec![]));
    }

    /// Une tâche n'a jamais deux machines, même quand un service du même
    /// namespace en change.
    #[test]
    fn a_task_runs_on_one_machine() {
        let mut etat = Store::new(Bus::new(4));
        let t = TacheSpec {
            horaire: ruche_config::Horaire {
                quand: ruche_config::Quand::ToutesLes(std::time::Duration::from_secs(60)),
                rattrapage: std::time::Duration::ZERO,
                duree_max: std::time::Duration::from_secs(60),
            },
            programme: service(Some("pc")),
        };
        etat.apply(Command::Put(Box::new(Object::Tache(t.clone()))));
        let toutes = [1, 2, 3].map(|m| cluster(m).taches(&etat).unwrap().len());
        assert_eq!(toutes, [0, 1, 0]);
        assert_eq!(
            cluster(2).programmes(&etat),
            std::slice::from_ref(&t.programme)
        );
        assert_eq!(cluster(2).services(&etat), Some(vec![]));
        assert_eq!(Placement::Inconnu.taches(&etat), None);
        let cle = etat.cle_programme(&t.programme.namespace, &t.programme.name);
        assert_eq!(cle.unwrap().kind, Kind::Tache);
    }

    #[test]
    fn a_chosen_machine_holds_until_it_leaves() {
        let mut etat = Store::new(Bus::new(4));
        let (ns, web) = ("a/x".parse().unwrap(), n("web"));
        etat.apply(Command::choisir(&ns, &web, Some(2)));
        assert_eq!(lu(&etat, &service(None)), (vec![2], vec![2]));
        assert_eq!(lu(&etat, &service(Some("ionos"))), (vec![3], vec![3]));
        let mut souple = service(Some("ionos"));
        souple.ailleurs = true;
        assert_eq!(lu(&etat, &souple), (vec![2], vec![2]));
        // Ses données ne le suivraient pas.
        let garde = lire(None, "[volumes.d]\npath = \"/d\"\n");
        assert_eq!(lu(&etat, &garde), (vec![1], vec![1]));
        // Une machine sortie du cluster ne compte plus : le choix est à refaire.
        etat.apply(Command::choisir(&ns, &web, Some(9)));
        assert_eq!(lu(&etat, &service(None)), (vec![], vec![]));
        assert_eq!(lu(&etat, &souple), (vec![3], vec![3]));
        // Supprimé puis recréé : tout est à choisir.
        etat.apply(Command::Put(Box::new(Object::Service(service(None)))));
        etat.apply(Command::choisir(&ns, &web, Some(2)));
        etat.apply(Command::Delete(Object::Service(service(None)).key()));
        assert_eq!(lu(&etat, &service(None)), (vec![1], vec![1]));
    }

    #[test]
    fn choosing_another_master_moves_nothing() {
        let etat = Store::new(Bus::new(4));
        let Placement::Cluster { registre, .. } = cluster(1) else {
            unreachable!()
        };
        let mut r = registre;
        assert!(r.ordonner(&[2, 1, 3]));
        let p = |moi| Placement::Cluster {
            moi,
            registre: r.clone(),
        };
        assert!(p(1).lance(&etat, &service(None)) && !p(2).lance(&etat, &service(None)));
    }

    #[test]
    fn a_moving_service_starts_there_before_it_stops_here() {
        let mut etat = Store::new(Bus::new(4));
        let (ns, web) = ("a/x".parse().unwrap(), n("web"));
        let (avant, apres) = (service(None), service(Some("pc")));
        etat.apply(Command::quitter(&ns, &web, 1, 2));
        assert_eq!(lu(&etat, &avant), (vec![1], vec![1]), "pas encore déclaré");
        etat.apply(Command::Put(Box::new(Object::Service(apres.clone()))));
        assert_eq!(lu(&etat, &apres), (vec![1, 2], vec![1]));
        assert_eq!(cluster(3).en_route(&etat), [(apres.clone(), 2)]);
        // Un volume ajouté en route : une seule machine l'écrit.
        let garde = lire(Some("pc"), "[volumes.d]\npath = \"/d\"\n");
        assert!(garde.is_stateful());
        assert_eq!(lu(&etat, &garde), (vec![2], vec![2]));
        // Un autre choix entre-temps l'annule.
        assert_eq!(lu(&etat, &avant), (vec![1], vec![1]));
        etat.apply(Command::arrive(&ns, &web));
        assert_eq!(lu(&etat, &apres), (vec![2], vec![2]));
        assert!(cluster(3).en_route(&etat).is_empty());
    }
}
