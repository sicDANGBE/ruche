//! Ce que chaque machine fait tourner, demandé par le lien ; et la fin des
//! changements de machine, écrite par le maître.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Weak;
use std::time::Duration;

use ruche_api::{CaaVu, EtatMachine, EtatRecu, Offre};
use ruche_config::{Object, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_lien::{Machine, Role};
use ruche_state::{Command, Store, restes};
use tokio::time::Instant;

use super::{Cluster, ETATS, options, verrou};

/// Attente de l'état d'une machine.
const REPONSE: Duration = Duration::from_secs(5);
/// Entre deux relevés de toutes les machines : c'est ce que l'on montre d'une
/// machine devenue absente.
const RELEVE: Duration = Duration::from_secs(15);

/// Dernier état reçu d'une machine.
#[derive(Debug, Clone)]
pub(super) struct Releve {
    pub a: Instant,
    pub etat: EtatMachine,
}

/// `RUCHE_TEST_MEMOIRE` : octets proposés par une machine sans conteneurs.
fn memoire_d_essai() -> Option<u64> {
    std::env::var("RUCHE_TEST_MEMOIRE").ok()?.parse().ok()
}

/// Vrai si le service y est prêt, ou si elle ne lance aucun conteneur.
pub(super) fn prete(s: &ServiceSpec, la_bas: &EtatMachine) -> bool {
    pretes(s, la_bas, 1)
}

/// Vrai si ce nombre d'instances y sont prêtes, ou si elle ne lance aucun
/// conteneur.
fn pretes(s: &ServiceSpec, la_bas: &EtatMachine, combien: usize) -> bool {
    let nom = format!("{}/{}", s.namespace, s.name);
    let services = la_bas.services.as_ref();
    services.is_none_or(|l| l.get(&nom).is_some_and(|v| v.ready >= combien))
}

/// Vrai si la nouvelle machine a pris la suite, ou n'a rien à lancer.
fn arrive(etat: &Store, s: &ServiceSpec, la_bas: &EtatMachine) -> bool {
    // Revenue d'une coupure, elle fait peut-être tourner une version d'avant.
    let ecrit = etat
        .get(&Object::Service(s.clone()).key())
        .map(|v| v.revision);
    if la_bas.revision.is_some_and(|r| Some(r) < ecrit) {
        return false;
    }
    pretes(s, la_bas, s.copies.max(1) as usize) || etat.stopped(&s.namespace, &s.name).is_some()
}

impl Cluster {
    /// Ce que cette machine fait tourner.
    pub(super) fn etat_ici(&self) -> Result<EtatMachine, String> {
        let o = self.operateur.get().ok_or("démarrage en cours")?;
        Ok(EtatMachine {
            services: o.services(),
            revision: Some(self.state.read().revision()),
            // Sans conteneurs, une machine n'en a aucune à proposer.
            memoire: (o.memory()).or_else(memoire_d_essai),
            processeurs: std::thread::available_parallelism()
                .ok()
                .and_then(|n| u32::try_from(n.get()).ok()),
            sorte: std::env::consts::ARCH.into(),
            taches: o.taches(),
            disque: o.disque(),
            restes: o.restes(),
            places: o.places(),
            caa: verrou(&self.caa).clone(),
        })
    }

    /// Retient les sites de cette machine que le DNS protège mal.
    pub fn noter_caa(&self, caa: BTreeMap<String, CaaVu>) {
        *verrou(&self.caa) = caa;
    }

    /// Ceux de toutes les machines, d'après leur dernier état.
    pub(super) fn caa_connus(&self) -> BTreeMap<String, CaaVu> {
        let r = self.registre.lire();
        let releves = verrou(&self.releves);
        let inscrite = |id| r.as_ref().is_some_and(|r| r.numero(id).is_some());
        let autres = releves.iter().filter(|(id, _)| inscrite(**id));
        let autres = autres.flat_map(|(_, r)| r.etat.caa.clone());
        autres.chain(verrou(&self.caa).clone()).collect()
    }

    /// Réponse à une autre machine. Un témoin n'a pas à savoir ce que font
    /// les autres.
    pub(super) fn dire_etat(&self, de: &Machine) -> Result<Vec<u8>, String> {
        if de.role != Role::Confiance {
            return Err("un témoin ne voit que ses propres services".into());
        }
        serde_json::to_vec(&self.etat_ici()?).map_err(|e| e.to_string())
    }

    /// État de la machine `id`, demandé maintenant.
    async fn etat_de(&self, id: u64) -> Result<EtatMachine, String> {
        let moi = self.state.vue().map_err(|e| e.to_string())?.id;
        if id == moi {
            return self.etat_ici();
        }
        let marche = verrou(&self.marche).clone().ok_or("lien arrêté")?;
        let r = marche.lien.appeler(id, ETATS, Vec::new(), REPONSE).await;
        let etat: EtatMachine = serde_json::from_slice(&r.map_err(|e| e.to_string())?)
            .map_err(|e| format!("réponse illisible : {e}"))?;
        let releve = Releve {
            a: Instant::now(),
            etat: etat.clone(),
        };
        verrou(&self.releves).insert(id, releve);
        Ok(etat)
    }

    /// Relève toutes les machines reliées, en même temps.
    pub(super) async fn relever_tout(&self) {
        let tous = self.reliees().into_iter().map(|id| self.etat_de(id));
        futures::future::join_all(tous).await;
    }

    /// Ce que fait tourner chaque machine : demandé à celles qui répondent,
    /// sinon leur dernier état connu.
    pub(super) async fn etats_connus(&self) -> BTreeMap<String, EtatRecu> {
        let (Ok(vue), Some(r)) = (self.state.vue(), self.registre.lire()) else {
            return BTreeMap::new();
        };
        let confiance = r.numero(vue.id).map(|m| m.role) == Some(Role::Confiance);
        let demande = Instant::now();
        match confiance {
            true => self.relever_tout().await,
            // Devenue témoin, elle oublie ce qu'elle a su des autres.
            false => verrou(&self.releves).clear(),
        }
        let mut tous = BTreeMap::new();
        for m in &r.machines {
            let recu = match m.id == vue.id {
                true => self.etat_ici().ok().map(|e| (e, None)),
                false => verrou(&self.releves).get(&m.id).map(|r| {
                    let age = (r.a < demande).then(|| r.a.elapsed().as_secs());
                    (r.etat.clone(), age)
                }),
            };
            if let Some((etat, il_y_a)) = recu {
                tous.insert(m.nom.to_string(), EtatRecu { etat, il_y_a });
            }
        }
        tous
    }

    /// Mémoire de cette machine, si elle l'a dite.
    pub(super) fn memoire_de(&self, nom: &str) -> Option<u64> {
        let id = self.registre.lire()?.nommee(nom)?.id;
        verrou(&self.releves).get(&id)?.etat.memoire
    }

    /// Ce que chaque machine peut recevoir.
    pub(super) fn offres(&self) -> Vec<Offre> {
        let (Ok(vue), Some(r)) = (self.state.vue(), self.registre.lire()) else {
            return vec![];
        };
        let reliees = self.reliees();
        let mut offres = Vec::new();
        for m in &r.machines {
            let ici = m.id == vue.id;
            let etat = match ici {
                true => self.etat_ici().ok(),
                false => verrou(&self.releves).get(&m.id).map(|r| r.etat.clone()),
            };
            let etat = etat.unwrap_or_default();
            offres.push(Offre {
                id: m.id,
                presente: ici || reliees.contains(&m.id),
                memoire: etat.memoire,
                processeurs: etat.processeurs,
                sorte: etat.sorte,
            });
        }
        offres
    }

    /// Disque de cette machine, si elle l'a dit.
    pub(super) fn disque_de(&self, nom: &str) -> Option<u64> {
        let id = self.registre.lire()?.nommee(nom)?.id;
        verrou(&self.releves).get(&id)?.etat.disque
    }

    /// Place des volumes de cette machine, si elle l'a dite.
    pub(super) fn places_de(&self, nom: &str) -> BTreeMap<String, u64> {
        let id = self.registre.lire().and_then(|r| Some(r.nommee(nom)?.id));
        let releves = verrou(&self.releves);
        let releve = id.and_then(|id| releves.get(&id));
        releve.map(|r| r.etat.places.clone()).unwrap_or_default()
    }

    /// Chez le maître : range les volumes laissés que disent les témoins, qui
    /// n'écrivent pas eux-mêmes. Un témoin peut mentir : il ne donne que la place
    /// d'un volume déjà noté sans taille.
    async fn ranger_restes(&self) -> Result<(), String> {
        let Some(r) = self.registre.lire().filter(|_| self.mene()) else {
            return Ok(());
        };
        let temoins = r.machines.iter().filter(|m| m.role == Role::Temoin);
        for m in temoins {
            let dits = verrou(&self.releves).get(&m.id).and_then(|r| {
                let disque = r.etat.disque?;
                let dits = r.etat.restes.iter();
                let dits = dits.filter_map(|(n, t)| Some((restes::nomme(n)?, (*t).min(disque))));
                Some(dits.collect::<BTreeMap<_, _>>())
            });
            let neufs = {
                let etat = self.state.read();
                restes::mesurer(&etat, Some(m.id), &dits.unwrap_or_default(), true)
            };
            if !neufs.is_empty() {
                let ordre = Command::PutBlobs(neufs);
                self.state.write(ordre).await.map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Chez le maître : les services déménagés dont la nouvelle machine a pris
    /// la suite quittent l'ancienne.
    async fn finir_trajets(&self) -> Result<(), String> {
        let en_route = {
            let etat = self.state.read();
            self.state.placement(&etat).en_route(&etat)
        };
        if en_route.is_empty() || !self.mene() {
            return Ok(());
        }
        let mut par_machine: BTreeMap<u64, Vec<ServiceSpec>> = BTreeMap::new();
        for (s, vers) in en_route {
            par_machine.entry(vers).or_default().push(s);
        }
        for (id, services) in par_machine {
            // Absente ou en retard : l'ancienne continue.
            let Ok(la_bas) = self.etat_de(id).await else {
                continue;
            };
            let finis: Vec<(NamespacePath, Name)> = {
                let etat = self.state.read();
                let finis = services.iter().filter(|s| arrive(&etat, s, &la_bas));
                finis
                    .map(|s| (s.namespace.clone(), s.name.clone()))
                    .collect()
            };
            for (ns, nom) in finis {
                let fin = Command::arrive(&ns, &nom);
                self.state.write(fin).await.map_err(|e| e.to_string())?;
                ruche_journal::info!("service/{ns}/{nom} : sa nouvelle machine a pris la suite");
            }
        }
        Ok(())
    }

    /// Vrai si cette machine est le maître du moment, et peut donner des ordres.
    pub(super) fn mene(&self) -> bool {
        let Ok(v) = self.state.vue() else {
            return false;
        };
        let r = self.registre.lire();
        let role = r.and_then(|r| Some(r.numero(v.id)?.role));
        *verrou(&self.maitre_vu) == Some(v.id) && role == Some(Role::Confiance)
    }
}

pub(super) async fn suivre(cluster: Weak<Cluster>) {
    let mut horloge = tokio::time::interval(Duration::from_secs(1).min(options().election / 5));
    horloge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut releve: Option<Instant> = None;
    let mut vues = BTreeSet::new();
    let mut dite = None;
    let mut seuls = Vec::new();
    loop {
        horloge.tick().await;
        let Some(c) = cluster.upgrade() else { return };
        let r = match c.finir_trajets().await {
            Ok(()) => c
                .attribuer_ports()
                .await
                .map_err(|e| format!("ports : {e}")),
            Err(e) => Err(format!("changement de machine : {e}")),
        };
        let r = match (r, c.secourir().await) {
            (Ok(()), Ok(sans)) => {
                for s in sans.iter().filter(|s| !seuls.contains(*s)) {
                    ruche_journal::error!("{s}. Il attend le retour de sa machine");
                }
                seuls = sans;
                Ok(())
            }
            (Ok(()), Err(e)) => Err(format!("copies de secours : {e}")),
            (r, _) => r,
        };
        let r = r.err();
        if let Some(e) = r.as_ref().filter(|e| dite.as_ref() != Some(*e)) {
            ruche_journal::error!("{e}");
        }
        dite = r;
        // Une machine qui arrive dit tout de suite ce qu'elle peut recevoir.
        let reliees = c.reliees();
        let nouvelle = !reliees.is_subset(&vues);
        vues = reliees;
        if nouvelle || releve.is_none_or(|t| t.elapsed() >= RELEVE) {
            c.relever_tout().await;
            // Sans majorité, le prochain relevé recommence.
            if let Err(e) = c.ranger_restes().await {
                ruche_journal::detail!("volumes laissés, à ranger : {e}");
            }
            releve = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_api::ServiceView;
    use ruche_state::Bus;

    #[test]
    fn a_service_leaves_once_its_new_machine_is_ready() {
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"a/x\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
            "0".repeat(64)
        );
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        let ruche_config::Object::Service(s) = o.object else {
            unreachable!()
        };
        let mut etat = Store::new(Bus::new(1));
        let la_bas = |pretes: Option<usize>| EtatMachine {
            services: Some(
                pretes
                    .map(|ready| {
                        let v = ServiceView {
                            ready,
                            ..ServiceView::default()
                        };
                        ("a/x/web".to_owned(), v)
                    })
                    .into_iter()
                    .collect(),
            ),
            ..EtatMachine::default()
        };
        assert!(!arrive(&etat, &s, &la_bas(None)), "pas encore vu");
        assert!(!arrive(&etat, &s, &la_bas(Some(0))), "démarre");
        assert!(arrive(&etat, &s, &la_bas(Some(1))));
        let trois = ServiceSpec {
            copies: 3,
            ..s.clone()
        };
        assert!(!arrive(&etat, &trois, &la_bas(Some(2))), "il en manque une");
        assert!(arrive(&etat, &trois, &la_bas(Some(3))));
        etat.apply(Command::stop(&s.namespace, &s.name, "alice"));
        assert!(arrive(&etat, &s, &la_bas(None)), "arrêté : rien à attendre");
    }
}
