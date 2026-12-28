//! Chez le maître : un service sans données dont la machine se tait repart
//! ailleurs. La copie de secours est un déménagement à l'envers : elle sert, et
//! la machine perdue reprendra dès qu'elle sera de nouveau prête.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use ruche_api::{Offre, choisir, interdite};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Kind, Object, ServiceSpec};
use ruche_core::NamespacePath;
use ruche_state::{Applied, Command, Placement, Store};
use serde_json::json;
use tokio::time::Instant;

use super::{Cluster, verrou};

/// Délais, selon celui d'une élection.
#[derive(Debug, Clone, Copy)]
pub(super) struct Delais {
    /// Silence d'une machine avant une copie de secours. Une copie en trop ne
    /// risque rien sans données : inutile d'être sûr de la panne.
    pub secours: Duration,
    /// Silence avant que le secours devienne la place du service.
    pub definitif: Duration,
    /// Présence continue avant qu'un service revienne sur la machine qu'il
    /// préfère.
    pub retour: Duration,
}

impl Delais {
    pub(super) fn selon(election: Duration) -> Self {
        Delais {
            secours: election * 2,
            definitif: election * 40,
            retour: election * 40,
        }
    }
}

/// Ce que le maître voit.
pub(super) struct Regard<'a> {
    pub etat: &'a Store,
    pub place: &'a Placement,
    pub offres: &'a [Offre],
    /// Depuis quand une machine se tait ; zéro si elle répond.
    pub silence: &'a (dyn Fn(u64) -> Duration + Sync),
    /// Depuis quand elle répond sans coupure.
    pub presence: &'a (dyn Fn(u64) -> Duration + Sync),
    /// Vrai si cette machine le fait tourner, prêt.
    pub prete: &'a (dyn Fn(u64, &ServiceSpec) -> bool + Sync),
}

/// Un service change de machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Geste {
    pub service: String,
    /// Action, telle que l'audit la garde.
    pub action: &'static str,
    /// Machine qui sert ensuite.
    pub vers: String,
    pub ordres: Vec<Command>,
}

/// Services qui partagent un nom de site avec celui-ci : une seule machine
/// répond pour ce nom.
fn voisins<'a>(etat: &'a Store, s: &ServiceSpec) -> Vec<&'a ServiceSpec> {
    let portes = etat.list(Kind::Porte, None).into_iter();
    let portes: Vec<_> = portes
        .filter_map(|v| match &v.value {
            Object::Porte(p) => Some((
                p.listen.host().to_ascii_lowercase(),
                &p.namespace,
                &p.target.service,
            )),
            _ => None,
        })
        .collect();
    let siens = portes
        .iter()
        .filter(|(_, ns, n)| **ns == s.namespace && **n == s.name);
    let siens: Vec<&String> = siens.map(|(h, ..)| h).collect();
    let services = etat.list(Kind::Service, None).into_iter();
    services
        .filter_map(|v| match &v.value {
            Object::Service(x) if x.namespace != s.namespace || x.name != s.name => Some(x),
            _ => None,
        })
        .filter(|x| {
            let mut p = portes.iter();
            p.any(|(h, ns, n)| siens.contains(&h) && **ns == x.namespace && **n == x.name)
        })
        .collect()
}

/// Ce qu'il faut écrire, et les services que personne ne peut reprendre.
pub(super) fn decider(r: &Regard, d: &Delais) -> (Vec<Geste>, Vec<String>) {
    let Placement::Cluster { registre, .. } = r.place else {
        return Default::default();
    };
    let perdue = |id| (r.silence)(id) >= d.secours;
    let mut gestes = Vec::new();
    let mut seuls: BTreeMap<(&NamespacePath, Option<u64>), Vec<&ServiceSpec>> = BTreeMap::new();
    let nom = |id| {
        registre
            .numero(id)
            .map_or(String::new(), |m| m.nom.to_string())
    };
    // Une image va d'une machine à une autre de la même sorte.
    let sorte = |id| {
        let o = r.offres.iter().find(|o| o.id == id);
        let o = o.map(|o| o.sorte.as_str()).filter(|s| !s.is_empty());
        o.unwrap_or(std::env::consts::ARCH)
    };
    let geste = |s: &ServiceSpec, action, vers, ordres| Geste {
        service: format!("{}/{}", s.namespace, s.name),
        action,
        vers: nom(vers),
        ordres,
    };
    // La machine `la` devient sa place ; rien à retenir si `node` le dit.
    let fixer = |s: &ServiceSpec, la: u64| {
        let voulu = Some(la) != registre.place(s.node.as_ref());
        Command::choisir(&s.namespace, &s.name, voulu.then_some(la))
    };
    for v in r.etat.list(Kind::Service, None) {
        let Object::Service(s) = &v.value else {
            continue;
        };
        if !s.se_place() || r.etat.stopped(&s.namespace, &s.name).is_some() {
            continue;
        }
        let Some(p) = r.place.de(r.etat, s) else {
            continue;
        };
        let (ns, name) = (&s.namespace, &s.name);
        let Some(la) = p.machine else {
            seuls.entry((ns, None)).or_default().push(s);
            continue;
        };
        match p.quitte {
            None if perdue(la) => seuls.entry((ns, Some(la))).or_default().push(s),
            Some(sert) if perdue(sert) && perdue(la) => {
                seuls.entry((ns, Some(la))).or_default().push(s);
            }
            // Celle qui servait est perdue : la nouvelle prend la suite.
            Some(sert) if perdue(sert) => {
                gestes.push(geste(
                    s,
                    "service-secours",
                    la,
                    vec![Command::arrive(ns, name)],
                ));
            }
            // Tant que le secours ne marche pas, ou qu'un service du même site
            // attend cette machine, il y reviendra lui aussi.
            Some(sert) if (r.silence)(la) >= d.definitif => {
                let attendue = |x: &ServiceSpec| {
                    (x.node.is_some() || x.is_stateful())
                        && registre.place(x.node.as_ref()) == Some(la)
                };
                let voisins = voisins(r.etat, s);
                let retenu =
                    !voisins.is_empty() && (attendue(s) || voisins.iter().any(|x| attendue(x)));
                if retenu || !(r.prete)(sert, s) {
                    continue;
                }
                let ordres = vec![fixer(s, sert), Command::arrive(ns, name)];
                gestes.push(geste(s, "service-deplace", sert, ordres));
            }
            Some(_) => {}
            // Un témoin depuis peu : il ne doit plus lire de secret.
            None if interdite(registre, s, la) => {
                if let Ok(vers) = choisir(r.etat, r.place, r.offres, &[s], sorte(la), false) {
                    let ordres = vec![fixer(s, vers), Command::quitter(ns, name, la, vers)];
                    gestes.push(geste(s, "service-deplace", vers, ordres));
                }
            }
            None => {
                let chez = registre.place(s.node.as_ref());
                let chez = chez.filter(|c| s.node.is_some() && *c != la);
                let Some(chez) = chez.filter(|c| (r.presence)(*c) >= d.retour) else {
                    continue;
                };
                let ailleurs =
                    |x: &&ServiceSpec| r.place.de(r.etat, x).and_then(|p| p.machine) != Some(chez);
                if voisins(r.etat, s).iter().any(ailleurs) {
                    continue;
                }
                let seule: Vec<Offre> =
                    (r.offres.iter().filter(|o| o.id == chez).cloned()).collect();
                if choisir(r.etat, r.place, &seule, &[s], sorte(chez), false).is_ok() {
                    let ordres = vec![fixer(s, chez), Command::quitter(ns, name, la, chez)];
                    gestes.push(geste(s, "service-retour", chez, ordres));
                }
            }
        }
    }
    if seuls.is_empty() {
        return (gestes, vec![]);
    }
    // Chaque copie prend la place des suivantes.
    let mut essai = r.etat.copie();
    let mut sans = Vec::new();
    for ((_, perdue), groupe) in seuls {
        let sorte = perdue.map_or(std::env::consts::ARCH, sorte);
        // Un projet reste ensemble ; sinon, chacun où il peut.
        let ensemble = choisir(&essai, r.place, r.offres, &groupe, sorte, true);
        for s in &groupe {
            let vers = match &ensemble {
                Ok(id) => Ok(*id),
                Err(_) => choisir(&essai, r.place, r.offres, &[s], sorte, true),
            };
            let vers = match vers {
                Ok(id) => id,
                Err(refus) => {
                    let pourquoi = refus.join(" ; ");
                    sans.push(format!("service/{}/{} : {pourquoi}", s.namespace, s.name));
                    continue;
                }
            };
            let ordre = match perdue {
                Some(la) => Command::quitter(&s.namespace, &s.name, vers, la),
                None => fixer(s, vers),
            };
            essai.essayer(ordre.clone());
            gestes.push(geste(s, "service-secours", vers, vec![ordre]));
        }
    }
    (gestes, sans)
}

impl Cluster {
    /// Chez le maître : maintient les services sans données. Rend ceux que
    /// personne ne peut reprendre.
    pub(super) async fn secourir(&self) -> Result<Vec<String>, String> {
        if !self.mene() {
            return Ok(vec![]);
        }
        let offres = self.offres();
        let delais = Delais::selon(super::options().election);
        let (revision, gestes, sans) = {
            let etat = self.state.read();
            let place = self.state.placement(&etat);
            let regard = Regard {
                etat: &etat,
                place: &place,
                offres: &offres,
                silence: &|id| self.silence(id),
                presence: &|id| self.presence(id),
                prete: &|id, s| self.prete(id, s),
            };
            let (gestes, sans) = decider(&regard, &delais);
            (etat.revision(), gestes, sans)
        };
        if gestes.is_empty() {
            return Ok(sans);
        }
        let blobs = gestes.iter().flat_map(|g| &g.ordres);
        let blobs = blobs.filter_map(|c| match c {
            Command::PutBlob { key, value } => Some((key.clone(), value.clone())),
            _ => None,
        });
        let lot = Command::Lot {
            attendu: revision,
            objets: vec![],
            retires: vec![],
            blobs: blobs.collect(),
        };
        // Une machine qui ne sait pas lire un choix : rien ne bouge seul.
        if self.state.admet(&lot).is_err() {
            return Ok(vec![]);
        }
        // Un ordre devancé se refait au tour suivant, sans autre ligne à l'audit.
        for g in &gestes {
            let fait = (g.service.clone(), g.action, g.vers.clone());
            if !verrou(&self.gestes).contains(&fait) {
                self.inscrire_geste(g).await?;
                verrou(&self.gestes).insert(fait);
            }
        }
        match self.state.write(lot).await.map_err(|e| e.to_string())? {
            Applied::Lot { .. } => verrou(&self.gestes).clear(),
            // L'état vient de changer : au prochain tour.
            Applied::Perime { .. } => return Ok(sans),
            autre => return Err(format!("réponse inattendue : {autre:?}")),
        }
        for g in &gestes {
            let (s, m) = (&g.service, &g.vers);
            match g.action {
                "service-secours" => ruche_journal::warn!(
                    "service/{s} : sa machine ne répond plus, il repart sur {m}"
                ),
                "service-deplace" => ruche_journal::warn!(
                    "service/{s} : sa machine ne répond plus depuis longtemps, il reste sur {m}"
                ),
                _ => ruche_journal::info!("service/{s} : retour sur {m}, de nouveau là"),
            }
        }
        Ok(sans)
    }

    /// Vrai si cette machine a dit que ce service y est prêt.
    fn prete(&self, id: u64, s: &ServiceSpec) -> bool {
        let etat = match self.state.vue().is_ok_and(|v| v.id == id) {
            true => self.etat_ici().ok(),
            false => verrou(&self.releves).get(&id).map(|r| r.etat.clone()),
        };
        etat.is_some_and(|e| super::etats::prete(s, &e))
    }

    /// Depuis quand cette machine répond sans coupure.
    fn presence(&self, id: u64) -> Duration {
        if self.state.vue().is_ok_and(|v| v.id == id) {
            return self.ne.elapsed();
        }
        let depuis = verrou(&self.presentes).get(&id).map(Instant::elapsed);
        depuis.unwrap_or_default()
    }

    async fn inscrire_geste(&self, g: &Geste) -> Result<(), String> {
        let moi = self.registre.lire().and_then(|r| {
            let id = self.numero(&r)?;
            Some(r.numero(id)?.nom.to_string())
        });
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: format!("noeud:{}", moi.unwrap_or_default()),
            action: g.action.into(),
            target: format!("service/{}", g.service),
            outcome: Outcome::Ok,
            details: Some(json!({ "vers": g.vers })),
        };
        let r = self.audit.commit(entree).await;
        r.map(drop).map_err(|e| e.to_string())
    }

    /// Depuis quand cette machine se tait ; zéro si elle répond.
    fn silence(&self, id: u64) -> Duration {
        let ici = self.state.vue().is_ok_and(|v| v.id == id);
        if ici || self.reliees().contains(&id) {
            return Duration::ZERO;
        }
        let depuis = verrou(&self.marche).clone().and_then(|m| {
            let p = m.lien.presences();
            let vu = p.borrow().get(&id)?.vu;
            vu.map(|t| t.elapsed())
        });
        // Jamais vue depuis le démarrage d'ici.
        depuis.unwrap_or_else(|| self.ne.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::{Bus, Registre};

    const DSM: u64 = 1;
    const PC: u64 = 2;
    const VPS: u64 = 3;

    struct Cas {
        etat: Store,
        registre: Registre,
        /// Secondes de silence, ou de présence.
        muettes: BTreeMap<u64, u64>,
        presentes: u64,
        /// Les copies de secours marchent.
        prets: bool,
    }

    fn service(nom: &str, node: Option<&str>, fin: &str) -> ServiceSpec {
        let node = node.map_or(String::new(), |m| format!("node = \"{m}\"\n"));
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n{node}[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        );
        let t = match fin == "ailleurs" {
            true => t
                .replace("ailleurs", "")
                .replace("[image]", "ailleurs = true\n[image]"),
            false => t,
        };
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        let Object::Service(s) = o.object else {
            unreachable!()
        };
        s
    }

    impl Cas {
        fn neuf() -> Self {
            let k = |b| ClePublique::depuis([b; 32]);
            let mut registre = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
            registre.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
            registre.ajouter("ionos".parse().unwrap(), k(3), Role::Temoin, vec![]);
            Cas {
                etat: Store::new(Bus::new(4)),
                registre,
                muettes: BTreeMap::new(),
                presentes: 0,
                prets: true,
            }
        }

        fn place(&self) -> Placement {
            Placement::Cluster {
                moi: DSM,
                registre: self.registre.clone(),
            }
        }

        fn met(&mut self, s: &ServiceSpec, sur: Option<u64>) {
            self.etat
                .apply(Command::Put(Box::new(Object::Service(s.clone()))));
            self.etat
                .apply(Command::choisir(&s.namespace, &s.name, sur));
        }

        /// Décide, écrit, et rend `action service vers`.
        fn tour(&mut self) -> Vec<String> {
            let offre = |id| Offre {
                id,
                presente: !self.muettes.contains_key(&id),
                memoire: Some(8 << 30),
                processeurs: Some(8),
                sorte: std::env::consts::ARCH.into(),
            };
            let regard = Regard {
                etat: &self.etat,
                place: &self.place(),
                offres: &[DSM, PC, VPS].map(offre),
                prete: &|_, _| self.prets,
                silence: &|id| Duration::from_secs(*self.muettes.get(&id).unwrap_or(&0)),
                presence: &|_| Duration::from_secs(self.presentes),
            };
            let (gestes, sans) = decider(&regard, &Delais::selon(Duration::from_secs(15)));
            let mut out = sans;
            for g in gestes {
                out.push(format!("{} {} {}", g.action, g.service, g.vers));
                g.ordres.into_iter().for_each(|c| {
                    self.etat.apply(c);
                });
            }
            out
        }

        /// Machine choisie, et celle qui sert.
        fn ou(&self, s: &ServiceSpec) -> (Option<u64>, Option<u64>) {
            let p = self.place().de(&self.etat, s).unwrap();
            (p.machine, p.sert())
        }
    }

    #[test]
    fn a_silent_machine_is_relieved_then_replaced() {
        let mut c = Cas::neuf();
        let web = service("web", None, "");
        c.met(&web, Some(PC));
        c.met(&service("fixe", Some("pc"), ""), None);
        let base = service("base", Some("pc"), "[volumes.d]\npath = \"/d\"\n");
        c.met(&base, None);
        c.muettes.insert(PC, 29);
        assert!(c.tour().is_empty());
        c.muettes.insert(PC, 30);
        assert_eq!(c.tour(), ["service-secours a/x/web dsm01"]);
        assert_eq!(c.ou(&web), (Some(PC), Some(DSM)), "pc reprendra");
        assert_eq!(c.ou(&base), (Some(PC), Some(PC)), "ses données sont là-bas");
        assert!(c.tour().is_empty());
        c.muettes.insert(PC, 600);
        assert_eq!(c.tour(), ["service-deplace a/x/web dsm01"]);
        assert_eq!(c.ou(&web), (Some(DSM), Some(DSM)));
        // pc revient : rien ne bouge.
        c.muettes.clear();
        c.presentes = 9999;
        assert!(c.tour().is_empty());
    }

    #[test]
    fn the_relief_may_be_lost_too() {
        let mut c = Cas::neuf();
        let web = service("web", None, "");
        c.met(&web, Some(PC));
        c.muettes.insert(PC, 30);
        c.tour();
        // dsm01 à son tour, et ionos seule reste.
        c.muettes.insert(DSM, 30);
        assert_eq!(c.tour(), ["service-secours a/x/web ionos"]);
        // pc revient avant que ionos soit perdue : il reprend aussitôt.
        c.muettes = BTreeMap::from([(VPS, 30)]);
        assert_eq!(c.tour(), ["service-secours a/x/web pc"]);
        assert_eq!(c.ou(&web), (Some(PC), Some(PC)));
    }

    #[test]
    fn a_service_free_to_leave_comes_home() {
        let mut c = Cas::neuf();
        let calcul = service("calcul", Some("pc"), "ailleurs");
        c.met(&calcul, None);
        c.muettes.insert(PC, 700);
        assert_eq!(c.tour(), ["service-secours a/x/calcul dsm01"]);
        assert_eq!(c.tour(), ["service-deplace a/x/calcul dsm01"]);
        c.muettes.clear();
        c.presentes = 599;
        assert!(c.tour().is_empty());
        c.presentes = 600;
        assert_eq!(c.tour(), ["service-retour a/x/calcul pc"]);
        assert_eq!(
            c.ou(&calcul),
            (Some(PC), Some(DSM)),
            "dsm01 sert en attendant"
        );
        assert!(c.tour().is_empty());
        // Sa machine sort du cluster.
        let (ns, nom) = (calcul.namespace.clone(), calcul.name.clone());
        c.etat.apply(Command::arrive(&ns, &nom));
        c.registre.retirer(PC);
        assert_eq!(c.tour(), ["service-secours a/x/calcul dsm01"]);
        assert_eq!(c.ou(&calcul), (Some(DSM), Some(DSM)));
    }

    #[test]
    fn a_secret_never_goes_to_a_witness_on_its_own() {
        let mut c = Cas::neuf();
        c.met(&service("web", None, ""), Some(PC));
        let jeton = service("jeton", None, "[env]\nA = { secret = \"jeton\" }\n");
        c.met(&jeton, Some(PC));
        let arrete = service("arrete", None, "");
        c.met(&arrete, Some(PC));
        c.etat
            .apply(Command::stop(&arrete.namespace, &arrete.name, "alice"));
        c.muettes = BTreeMap::from([(PC, 30), (DSM, 5)]);
        let dit = c.tour();
        assert!(dit[0].starts_with("service/a/x/jeton : dsm01 : ne répond pas"));
        assert_eq!(dit[1..], ["service-secours a/x/web ionos"]);
    }

    fn porte(nom: &str, service: &str) -> Command {
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"site.fr\"\nchemin = \"/{nom}\"\n[vers]\nservice = \"{service}\"\nport = 80\n"
        );
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        Command::Put(Box::new(o.object))
    }

    /// `site.fr/` et `site.fr/api` ne se séparent pas : une seule machine
    /// répond pour ce nom.
    #[test]
    fn services_of_one_site_come_back_together() {
        let mut c = Cas::neuf();
        let (web, api) = (service("web", None, ""), service("api", Some("pc"), ""));
        c.met(&web, Some(PC));
        c.met(&api, None);
        c.etat.apply(porte("web", "web"));
        c.etat.apply(porte("api", "api"));
        c.muettes.insert(PC, 700);
        assert_eq!(c.tour(), ["service-secours a/x/web dsm01"]);
        assert!(c.tour().is_empty(), "il reviendra avec `api`");
        assert_eq!(c.ou(&web), (Some(PC), Some(DSM)));
        // Placé ailleurs que son voisin, un service ne le quitte pas non plus.
        let mut c = Cas::neuf();
        c.met(&web, Some(DSM));
        c.met(&service("api", Some("pc"), "ailleurs"), Some(DSM));
        c.etat.apply(porte("web", "web"));
        c.etat.apply(porte("api", "api"));
        c.presentes = 9999;
        assert!(c.tour().is_empty());
    }

    #[test]
    fn a_relief_that_does_not_start_is_not_kept() {
        let mut c = Cas::neuf();
        let web = service("web", None, "");
        c.met(&web, Some(PC));
        c.prets = false;
        c.muettes.insert(PC, 700);
        assert_eq!(c.tour(), ["service-secours a/x/web dsm01"]);
        assert!(c.tour().is_empty());
        assert_eq!(c.ou(&web), (Some(PC), Some(DSM)), "pc le reprendra");
    }

    #[test]
    fn a_new_witness_gives_its_secrets_back() {
        let mut c = Cas::neuf();
        let jeton = service("jeton", None, "[env]\nA = { secret = \"jeton\" }\n");
        c.met(&jeton, Some(VPS));
        assert_eq!(c.tour(), ["service-deplace a/x/jeton dsm01"]);
        assert!(c.tour().is_empty());
        // Nommé, il y reste.
        let nomme = service(
            "jeton",
            Some("ionos"),
            "[env]\nA = { secret = \"jeton\" }\n",
        );
        let mut c = Cas::neuf();
        c.met(&nomme, None);
        assert!(c.tour().is_empty());
    }

    /// La machine perdue est retirée pendant le secours : rien ne s'arrête.
    #[test]
    fn evicting_a_lost_machine_keeps_the_relief() {
        let mut c = Cas::neuf();
        let web = service("web", None, "");
        c.met(&web, Some(PC));
        c.muettes.insert(PC, 60);
        c.tour();
        c.registre.retirer(PC);
        assert_eq!(c.ou(&web), (Some(DSM), Some(DSM)));
        // Sans secours en cours, le choix est à refaire.
        let mut c = Cas::neuf();
        c.met(&web, Some(PC));
        c.registre.retirer(PC);
        assert_eq!(c.ou(&web), (None, None));
        assert_eq!(c.tour(), ["service-secours a/x/web dsm01"]);
    }
}
