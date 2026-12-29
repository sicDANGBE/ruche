//! Copies à heure fixe.
//!
//! Une minuterie du noyau réveille Ruche au prochain passage, ou si l'heure de la
//! machine est changée. Le reste du temps, rien ne tourne.
//!
//! Pour chaque service et chaque disque, le dernier passage traité est noté dans
//! l'état propre à cette machine. Est dû le dernier passage écoulé depuis : un long
//! arrêt en laisse un seul, et une heure qui recule n'en refait pas.
//!
//! Une copie ratée pour une cause qui peut passer seule est réessayée, de moins en moins
//! souvent, jusqu'au passage suivant ; tout de suite si le noyau annonce son disque.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use ruche_api::{Porteur, Sealer, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Kind, Lieu, Object, Quand};
use ruche_runtime::montages::{self, Montes};
use ruche_state::{Event, Local, NamespaceFilter, Placement, Subscription};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Echec;
use super::etat::secondes;
use super::machine::MACHINE;
use super::reprise::nom;
use super::service::{Coffre, destinations};

/// Clé dans l'état local.
const CLE: &str = "coffre/horaire";
/// Décalage le plus long d'une machine, en secondes.
const DECALAGE: u64 = 600;
/// Temps laissé aux services pour revenir, après un démarrage ou un déverrouillage :
/// un export demande une instance prête.
pub(super) const RETOUR: Duration = Duration::from_secs(5 * 60);
/// Dans un cluster, rien n'annonce qu'un service change de machine avec le registre :
/// l'horaire se relit au moins à ce rythme, en secondes.
const RELECTURE: i64 = 3600;
/// Attente avant chaque nouvel essai, en secondes ; la dernière se répète.
const ESSAIS: [i64; 4] = [15 * 60, 30 * 60, 3600, 2 * 3600];

/// Une restauration n'est pas finie : la copie attend, elle n'est pas manquée.
pub(super) const ATTEND: &str = "R1750";

/// L'heure, et de quoi l'attendre.
pub trait Horloge: Send + Sync {
    /// Heure de la machine, en secondes depuis 1970. Elle peut sauter.
    fn maintenant(&self) -> i64;
    /// Temps passé depuis le départ de Ruche. Il ne saute jamais.
    fn ecoule(&self) -> Duration;
    /// Rend la main à cette heure, ou dès que l'heure est changée ; `None` : jamais.
    fn jusqu_a(&self, heure: Option<i64>) -> BoxFuture<'_, ()>;
    /// Rend la main après ce temps.
    fn pendant(&self, duree: Duration) -> BoxFuture<'_, ()>;
    /// Ce qui est monté sur la machine.
    fn montes(&self) -> Montes;
    /// Rend la main dès que cela change, compté depuis cet appel et non depuis l'attente.
    fn montage(&self) -> BoxFuture<'_, ()>;
}

/// Celle de la machine.
#[derive(Debug)]
pub struct Systeme(Instant);

impl Systeme {
    /// Le départ est maintenant.
    pub fn new() -> Self {
        Systeme(Instant::now())
    }
}

impl Horloge for Systeme {
    fn maintenant(&self) -> i64 {
        i64::try_from(secondes(SystemTime::now())).unwrap_or(i64::MAX)
    }

    fn ecoule(&self) -> Duration {
        self.0.elapsed()
    }

    fn jusqu_a(&self, heure: Option<i64>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Some(heure) = heure else {
                return std::future::pending().await;
            };
            if let Err(e) = ruche_runtime::minuterie::jusqu_a(heure).await {
                ruche_journal::warn!("minuterie des copies indisponible : {e}");
                let reste = u64::try_from(heure - self.maintenant()).unwrap_or(0);
                tokio::time::sleep(Duration::from_secs(reste.max(1))).await;
            }
        })
    }

    fn pendant(&self, duree: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duree))
    }

    fn montes(&self) -> Montes {
        montages::montes().unwrap_or_default()
    }

    fn montage(&self) -> BoxFuture<'_, ()> {
        let veille = montages::Veille::ouvrir();
        Box::pin(async move {
            let change = match &veille {
                Ok(v) => v.change().await,
                Err(e) => Err(std::io::Error::from(e.kind())),
            };
            if let Err(e) = change {
                // Les nouveaux essais suffisent.
                ruche_journal::detail!("disques branchés pas annoncés : {e}");
                std::future::pending::<()>().await;
            }
        })
    }
}

/// Par service (`projet/service`, ou [`MACHINE`]), puis par disque.
type Par<T> = BTreeMap<String, BTreeMap<String, T>>;

/// Passages dus : l'heure prévue de chacun.
pub(super) type Dus = Par<i64>;

/// Ce qu'on sait du prochain passage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Prevue {
    /// Il part à cette heure.
    A(i64),
    /// Le dernier a manqué : il est réessayé à cette heure.
    Encore(i64),
    /// Il est dû, et attend `ruche unlock`.
    Verrouille,
}

/// Pourquoi des copies partent seules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pourquoi {
    /// Leur heure est venue.
    Heure,
    /// Elles ont manqué.
    Encore,
}

/// Une copie ratée, à réessayer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Essai {
    /// Heure du prochain essai.
    a: i64,
    /// Essais prévus depuis le passage, celui-ci compris.
    fois: usize,
}

/// Dernier passage traité, et l'horaire qui le donnait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Repere {
    quand: Quand,
    vu: i64,
    /// Heure à laquelle on a vu que `vu` était loin dans l'avenir : ce qui sonne après
    /// est dû. `vu` reste tel quel : une machine sans pile démarre en 1970, puis se remet
    /// à l'heure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recul: Option<i64>,
}

/// Où en est chaque copie automatique.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Agenda {
    reperes: Par<Repere>,
    /// Disques où l'état doit encore partir avec un passage commencé. Vide hors d'un
    /// passage, sauf si un arrêt l'a coupé.
    etat: BTreeSet<String>,
    /// Copies ratées, à réessayer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    essais: Par<Essai>,
    /// Passage commencé, et ce qu'il n'a pas encore fait. Vide hors d'un passage, sauf si un
    /// arrêt l'a coupé.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    depart: Option<(i64, Dus)>,
    /// Copies dues qui attendent la fin d'une restauration (`R1750`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attend: Dus,
}

/// Ce que donne un regard sur l'agenda.
#[derive(Debug, Default, PartialEq, Eq)]
struct Regard {
    dus: Dus,
    /// Passages à venir, décalage compris.
    a_venir: Par<i64>,
}

impl Agenda {
    fn lire(local: &Local) -> Self {
        let lu = local.lire(CLE).and_then(|b| match b {
            Some(b) => Ok(serde_json::from_slice(&b)?),
            None => Ok(Agenda::default()),
        });
        lu.unwrap_or_else(|e| {
            ruche_journal::error!("horaire des copies illisible, il repart de maintenant : {e}");
            Agenda::default()
        })
    }

    fn ecrire(&self, local: &Local) {
        let octets = serde_json::to_vec(self).expect("sérialisation sans échec");
        if let Err(e) = local.ecrire(CLE, &octets) {
            ruche_journal::error!("horaire des copies non enregistré : {e}");
        }
    }

    /// Oublie ce qui n'a plus d'horaire : remis plus tard, il est neuf.
    fn oublier(&mut self, voulus: &Par<Quand>) {
        self.reperes.retain(|service, disques| {
            let siens = voulus.get(service);
            disques.retain(|d, _| siens.is_some_and(|v| v.contains_key(d)));
            !disques.is_empty()
        });
        self.etat
            .retain(|d| voulus.values().any(|v| v.contains_key(d)));
        garder(&mut self.essais, |s, d, _| {
            !horaires(voulus, s, d).is_empty()
        });
        garder(&mut self.attend, |s, d, _| {
            voulus.get(s).is_some_and(|v| v.contains_key(d))
        });
    }

    /// Ajoute à ce qui est dû les copies qui n'attendent plus la fin d'une restauration,
    /// sauf celles faites à la main depuis.
    fn reprendre(
        &mut self,
        dus: &mut Dus,
        attend: impl Fn(&str) -> bool,
        faite: impl Fn(&str, &str) -> bool,
        ici: i64,
    ) {
        garder(&mut self.attend, |s, d, _| !faite(s, d));
        self.attend.retain(|service, disques| {
            if attend(service) {
                return true;
            }
            let siens = dus.entry(service.clone()).or_default();
            for d in disques.keys() {
                siens.entry(d.clone()).or_insert(ici);
            }
            // Gardé jusqu'à la fin du passage : un arrêt peut le couper.
            true
        });
    }

    /// Ces copies d'un passage sont faites, réussies ou non.
    fn finir(&mut self, faits: &Dus) {
        self.traiter(faits);
        let reste = |s: &str, d: &str| faits.get(s).is_none_or(|v| !v.contains_key(d));
        if let Some((_, partis)) = &mut self.depart {
            garder(partis, |s, d, _| reste(s, d));
        }
        garder(&mut self.attend, |s, d, _| reste(s, d));
    }

    /// Ne garde que les essais encore à faire : ni ceux qu'un passage dû remplace, ni ceux
    /// qui ne sont plus ratés. Rend ceux dont l'heure est venue.
    fn essais_prets(
        &mut self,
        dus: &Dus,
        ratee: impl Fn(&str, &str) -> bool,
        maintenant: i64,
    ) -> Dus {
        garder(&mut self.essais, |s, d, e| {
            // L'heure a reculé : ne pas attendre qu'elle y revienne.
            e.a = e.a.min(maintenant + ESSAIS[ESSAIS.len() - 1]);
            dus.get(s).is_none_or(|v| !v.contains_key(d)) && ratee(s, d)
        });
        let mut prets = Dus::new();
        for (s, disques) in &self.essais {
            let siens = disques.iter().filter(|(_, e)| e.a <= maintenant);
            let siens: BTreeMap<_, _> = siens.map(|(d, e)| (d.clone(), e.a)).collect();
            if !siens.is_empty() {
                prets.insert(s.clone(), siens);
            }
        }
        prets
    }

    /// Prévoit un nouvel essai de ce qui vient de manquer, avant le passage suivant.
    /// `echec` : pourquoi une copie a manqué, si elle a manqué.
    fn reessayer(
        &mut self,
        faits: &Dus,
        pourquoi: Pourquoi,
        voulus: &Par<Quand>,
        echec: impl Fn(&str, &str) -> Option<Echec>,
        (maintenant, decalage): (i64, i64),
    ) {
        for (service, disques) in faits {
            for disque in disques.keys() {
                let siens = self.essais.entry(service.clone()).or_default();
                let fois = match siens.remove(disque) {
                    Some(e) if pourquoi == Pourquoi::Encore => e.fois,
                    _ => 0,
                };
                let Some(e) = echec(service, disque).filter(Echec::passager) else {
                    continue;
                };
                // Un service ne s'arrête qu'une fois de plus en dehors de son heure.
                if e.arrete && pourquoi == Pourquoi::Encore {
                    continue;
                }
                let a = maintenant + ESSAIS[fois.min(ESSAIS.len() - 1)];
                let suivants = horaires(voulus, service, disque).into_iter();
                let suivants = suivants.filter_map(|q| q.prochain(maintenant - decalage));
                if suivants.min().is_some_and(|p| a < p + decalage) {
                    siens.insert(disque.clone(), Essai { a, fois: fois + 1 });
                }
            }
        }
        self.essais.retain(|_, d| !d.is_empty());
    }

    /// Compare les horaires voulus à ce qui a été fait. `voulus` est complet : ce qui n'y
    /// est pas est oublié.
    fn regarder(&mut self, voulus: &Par<Quand>, maintenant: i64, decalage: i64) -> Regard {
        self.oublier(voulus);
        let ici = maintenant - decalage;
        let mut r = Regard::default();
        let couples = voulus
            .iter()
            .flat_map(|(s, disques)| disques.iter().map(move |(d, q)| (s, d, q)));
        for (service, disque, quand) in couples {
            let neuf = || Repere {
                quand: quand.clone(),
                vu: maintenant,
                recul: None,
            };
            let disques = self.reperes.entry(service.clone()).or_default();
            let repere = disques.entry(disque.clone()).or_insert_with(neuf);
            // Neuf ou changé : rien pour les heures déjà passées.
            if repere.quand != *quand {
                *repere = neuf();
            }
            // Traité plus loin que le prochain passage : l'heure a reculé d'un passage
            // entier ou plus. Attendre qu'elle y revienne serait un long silence.
            repere.recul = match quand.prochain(maintenant) {
                Some(p) if p < repere.vu => {
                    Some(repere.recul.map_or(maintenant, |r| r.min(maintenant)))
                }
                _ => None,
            };
            let vu = repere.recul.unwrap_or(repere.vu);
            if let Some(p) = quand.dernier(vu, ici) {
                let dus = r.dus.entry(service.clone()).or_default();
                dus.insert(disque.clone(), p);
            } else if let Some(p) = quand.prochain(ici.max(vu)) {
                let siens = r.a_venir.entry(service.clone()).or_default();
                siens.insert(disque.clone(), p + decalage);
            }
        }
        for disque in &self.etat {
            let siens = r.dus.entry(MACHINE.into()).or_default();
            siens.entry(disque.clone()).or_insert(ici);
        }
        r
    }

    /// Ces passages sont traités, réussis ou non.
    fn traiter(&mut self, dus: &Dus) {
        for (service, disques) in dus {
            for (disque, passage) in disques {
                let repere = self.reperes.get_mut(service);
                if let Some(r) = repere.and_then(|d| d.get_mut(disque))
                    && (r.vu < *passage || r.recul.is_some())
                {
                    r.vu = *passage;
                    r.recul = None;
                }
            }
        }
    }
}

fn garder<T>(par: &mut Par<T>, mut f: impl FnMut(&str, &str, &mut T) -> bool) {
    par.retain(|s, disques| {
        disques.retain(|d, t| f(s, d, t));
        !disques.is_empty()
    });
}

/// Horaires de cette copie. L'état part aussi avec les services qui vont sur ce disque.
fn horaires<'a>(voulus: &'a Par<Quand>, service: &str, disque: &str) -> Vec<&'a Quand> {
    match voulus.get(service).and_then(|d| d.get(disque)) {
        Some(q) => vec![q],
        None if service == MACHINE => voulus.values().filter_map(|d| d.get(disque)).collect(),
        None => vec![],
    }
}

/// Ceux de ces disques, avec leur dossier, qui viennent d'être montés.
fn branches<'a>(avant: &Montes, la: &Montes, disques: &'a [(String, PathBuf)]) -> Vec<&'a str> {
    let neuf = |dossier: &Path| {
        let dessous = la
            .iter()
            .filter(|(_, p)| p.as_path() != Path::new("/") && dossier.starts_with(p));
        let sien = dessous.max_by_key(|(id, p)| (p.components().count(), **id));
        sien.is_some_and(|(id, p)| avant.get(id) != Some(p))
    };
    let neufs = disques.iter().filter(|(_, d)| neuf(d));
    neufs.map(|(n, _)| n.as_str()).collect()
}

/// Décalage de cette machine, en secondes : toujours le même, et deux machines d'un
/// cluster n'ont pas le même. Une machine seule n'en a pas.
fn decalage(machine: u64) -> i64 {
    // 371 est premier avec 601 : les numéros qui se suivent tombent loin l'un de l'autre.
    let n = machine.saturating_sub(1) % (DECALAGE + 1) * 371 % (DECALAGE + 1);
    i64::try_from(n).unwrap_or(0)
}

/// Ce que l'horaire partage avec le reste des copies.
#[derive(Debug, Default)]
pub(super) struct Horaires {
    /// Un seul passage à la fois, demandé ou automatique.
    pub(super) passage: tokio::sync::Mutex<()>,
    prevues: Mutex<Par<Prevue>>,
    /// Une copie a été faite à la main : l'horaire est à relire.
    pub(super) revoir: tokio::sync::Notify,
}

impl Horaires {
    fn prevoir(&self, prevues: Par<Prevue>) {
        *self.prevues.lock().unwrap_or_else(|e| e.into_inner()) = prevues;
    }

    #[cfg(test)]
    pub(super) fn essai_prevoir(&self, service: &str, disque: &str, a: i64) {
        let siens = BTreeMap::from([(disque.to_owned(), Prevue::A(a))]);
        self.prevoir(BTreeMap::from([(service.to_owned(), siens)]));
    }

    /// Heure de la prochaine copie, toutes confondues.
    pub(super) fn prochaine(&self) -> Option<i64> {
        let prevues = self.prevues.lock().unwrap_or_else(|e| e.into_inner());
        let toutes = prevues.values().flat_map(BTreeMap::values);
        let heures = toutes.filter_map(|p| match p {
            Prevue::A(t) | Prevue::Encore(t) => Some(*t),
            Prevue::Verrouille => None,
        });
        heures.min()
    }

    /// Le prochain passage de cette copie, s'il est connu.
    pub(super) fn prevue(&self, service: &str, disque: &str) -> Option<Prevue> {
        let prevues = self.prevues.lock().unwrap_or_else(|e| e.into_inner());
        prevues.get(service)?.get(disque).copied()
    }
}

/// Chaque service et chaque disque.
fn couples<T>(par: &Par<T>) -> impl Iterator<Item = (&str, &str)> {
    par.iter()
        .flat_map(|(s, disques)| disques.keys().map(move |d| (s.as_str(), d.as_str())))
}

/// Attend un changement de service ou de disque.
pub(super) async fn change(objets: &mut Subscription) {
    loop {
        match objets.recv().await {
            Event::Changed { key, .. } | Event::Deleted { key, .. }
                if !matches!(key.kind, Kind::Service | Kind::Disque) => {}
            _ => return,
        }
    }
}

impl Coffre {
    /// Les copies de cette machine qui ont un horaire : celui du service, ou celui du
    /// disque. Celle de l'état de Ruche suit le disque. `None` : cette machine ne sait pas
    /// encore ce qu'elle fait tourner.
    pub(super) fn horaires_voulus(&self) -> Option<Par<Quand>> {
        let mut voulus: Par<Quand> = BTreeMap::new();
        // Lus avant d'ouvrir l'état : ils le lisent eux-mêmes.
        let siens = match self.state.est_temoin() {
            true => vec![],
            false => self.disques_a_nous(),
        };
        for d in siens.into_iter().filter_map(|(_, d)| d) {
            if let Some(q) = d.quand {
                let etat = voulus.entry(MACHINE.into()).or_default();
                etat.insert(d.name.to_string(), q);
            }
        }
        let state = self.state.read();
        let placement = self.state.placement(&state);
        if matches!(placement, Placement::Inconnu) {
            return None;
        }
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            let nom = format!("{}/{}", s.namespace, s.name);
            // `copier` refuse ce nom : il est pris par l'état.
            if nom == MACHINE || !placement.lance(&state, s) {
                continue;
            }
            let Ok(disques) = destinations(&state, &Porteur::de(&state, &placement, s), s) else {
                continue;
            };
            let sien = s.sauvegarde.as_ref().and_then(|r| r.quand.as_ref());
            for (disque, d) in disques {
                if let Some(q) = sien.or(d.as_ref().and_then(|d| d.quand.as_ref())) {
                    let siens = voulus.entry(nom.clone()).or_default();
                    siens.insert(disque.to_string(), q.clone());
                }
            }
        }
        Some(voulus)
    }

    /// Lance les copies à leur heure, jusqu'à l'arrêt de Ruche.
    pub async fn suivre_l_horaire(&self, horloge: &dyn Horloge, audit: &dyn Trail) {
        let mut objets = self.state.bus().subscribe(NamespaceFilter::All);
        let mut placement = self.state.placement_change();
        let mut cle = self.keyring.watch();
        let mut arret = self.arret.subscribe();
        let mut agenda = Agenda::lire(&self.ici.local);
        // Déverrouillé depuis ce moment, compté depuis le départ de Ruche.
        let mut ouvert: Option<Duration> = None;
        let mut dit = false;
        // Ce qui était monté au dernier essai. Au départ, rien : un disque déjà là a pu être
        // branché pendant l'arrêt.
        let mut montes = Montes::new();
        while !*arret.borrow_and_update() {
            cle.borrow_and_update();
            placement.borrow_and_update();
            let maintenant = horloge.maintenant();
            let machine = self.state.vue().map_or(1, |v| v.id);
            let ici = decalage(machine);
            // Sans placement, rien n'est prévu ni oublié : son annonce réveille.
            let mut regard = Regard::default();
            let voulus = self.horaires_voulus();
            if let Some(voulus) = &voulus {
                let avant = agenda.clone();
                regard = agenda.regarder(voulus, maintenant, ici);
                let attend = |s: &str| self.sans_reste(s).is_err();
                let faite = |s: &str, d: &str| self.suivis.faite(s, d);
                agenda.reprendre(&mut regard.dus, attend, faite, maintenant - ici);
                if let Some((quand, partis)) = agenda.depart.take() {
                    let du =
                        |s: &str, d: &str| regard.dus.get(s).is_some_and(|v| v.contains_key(d));
                    for (s, d) in couples(&partis).filter(|(s, d)| du(s, d)) {
                        self.suivis.coupee(s, d, u64::try_from(quand).unwrap_or(0));
                    }
                }
                if agenda != avant {
                    agenda.ecrire(&self.ici.local);
                }
            }
            let Regard { dus, a_venir } = regard;
            let avant = agenda.essais.clone();
            // Une copie en cours, lancée à la main, n'a encore rien donné.
            let ratee = |s: &str, d: &str| !self.suivis.faite(s, d);
            let prets = match voulus {
                Some(_) => agenda.essais_prets(&dus, ratee, maintenant),
                None => Dus::new(),
            };
            if agenda.essais != avant {
                agenda.ecrire(&self.ici.local);
            }

            ouvert = match self.keyring.is_locked() {
                true => None,
                false => ouvert.or_else(|| Some(horloge.ecoule())),
            };
            let reste = ouvert.map(|o| RETOUR.saturating_sub(horloge.ecoule().saturating_sub(o)));
            let attente = match reste {
                Some(r) => Prevue::A(maintenant + i64::try_from(r.as_secs()).unwrap_or(0)),
                None => Prevue::Verrouille,
            };
            let mut dites = prevues(&dus, attente, &a_venir);
            for (s, disques) in &agenda.essais {
                let siens = disques.iter().map(|(d, e)| match e.a <= maintenant {
                    true => (d.clone(), attente),
                    false => (d.clone(), Prevue::Encore(e.a)),
                });
                dites.entry(s.clone()).or_default().extend(siens);
            }
            self.horaires.prevoir(dites);

            let rien = dus.is_empty() && prets.is_empty();
            if rien || reste.is_some() {
                dit = false;
            } else if !dit {
                ruche_journal::warn!(
                    "copies automatiques en attente : Ruche est verrouillé, elles partiront après `ruche unlock`"
                );
                dit = true;
            }
            if !rien && reste == Some(Duration::ZERO) {
                // L'heure d'abord ; les nouveaux essais au tour suivant.
                let (faits, pourquoi) = match dus.is_empty() {
                    false => (&dus, Pourquoi::Heure),
                    true => (&prets, Pourquoi::Encore),
                };
                montes = horloge.montes();
                let mut comptes = self
                    .passer(faits, pourquoi, &mut agenda, horloge, audit)
                    .await;
                // Coupé par l'arrêt : ce qui n'est pas fait partira au retour.
                if !*arret.borrow() {
                    let mut reste = faits.clone();
                    // L'état part avec les services, même quand l'horaire est à eux.
                    for d in self.vers_l_etat(faits) {
                        let etat = reste.entry(MACHINE.into()).or_default();
                        etat.entry(d).or_insert(maintenant - ici);
                    }
                    reste.retain(|s, _| !comptes.contains_key(s));
                    if pourquoi == Pourquoi::Heure {
                        self.compter(&reste, &mut agenda, horloge);
                        agenda.etat.clear();
                        agenda.depart = None;
                    }
                    comptes.extend(reste);
                }
                // Le placement peut être devenu inconnu entre-temps.
                let voulus = self.horaires_voulus().or(voulus).unwrap_or_default();
                let echec = |s: &str, d: &str| self.suivis.ratee(s, d);
                let quand = (horloge.maintenant(), ici);
                agenda.reessayer(&comptes, pourquoi, &voulus, echec, quand);
                agenda.ecrire(&self.ici.local);
                continue;
            }

            // Sans placement, ils attendent son annonce.
            let essais = agenda.essais.values().filter(|_| voulus.is_some());
            let essais = essais.flat_map(BTreeMap::values);
            let passages = a_venir.values().flat_map(BTreeMap::values).copied();
            let mut reveil = passages.chain(essais.map(|e| e.a)).min();
            if self.state.en_cluster() && self.a_un_disque() {
                let relire = maintenant + RELECTURE;
                reveil = Some(reveil.map_or(relire, |r| r.min(relire)));
            }
            let attendre = async {
                match reste {
                    _ if rien => horloge.jusqu_a(reveil).await,
                    Some(r) => horloge.pendant(r).await,
                    None => std::future::pending().await,
                }
            };
            let debranches = self.debranches(&agenda.essais);
            let monte = async {
                // Personne n'attend de disque : rien à surveiller.
                if debranches.is_empty() {
                    std::future::pending::<()>().await;
                }
                loop {
                    let change = horloge.montage();
                    let la = horloge.montes();
                    let neufs = branches(&montes, &la, &debranches);
                    montes = la;
                    if !neufs.is_empty() {
                        return neufs.into_iter().map(str::to_owned).collect::<Vec<_>>();
                    }
                    change.await;
                }
            };
            tokio::select! {
                () = attendre => {}
                neufs = monte => {
                    ruche_journal::info!("disque branché : {}, les copies ratées repartent", neufs.join(", "));
                    garder(&mut agenda.essais, |_, d, e| {
                        if neufs.iter().any(|n| n == d) {
                            e.a = maintenant;
                        }
                        true
                    });
                    agenda.ecrire(&self.ici.local);
                }
                () = change(&mut objets) => {}
                () = self.horaires.revoir.notified() => {}
                _ = placement.changed() => {}
                _ = cle.changed() => {}
                _ = arret.changed() => {}
            }
        }
    }

    /// Disques d'ici qu'un essai attend, et leur dossier : les brancher suffit peut-être.
    fn debranches(&self, essais: &Par<Essai>) -> Vec<(String, PathBuf)> {
        if essais.is_empty() {
            return vec![];
        }
        let absent = |d: &str| {
            let codes = ["R1703", "R1720", "R1721"];
            let siens = couples(essais).filter(|(_, x)| *x == d);
            let mut echecs = siens.filter_map(|(s, d)| self.suivis.ratee(s, d));
            echecs.any(|e| codes.contains(&e.code.as_str()))
        };
        let ici = self.disques_ici().into_iter().filter_map(|(_, d)| d);
        let ici = ici.filter_map(|d| match d.lieu {
            Lieu::Vm { dossier, .. } => Some((d.name.to_string(), PathBuf::from(dossier))),
            _ => None,
        });
        ici.filter(|(d, _)| absent(d)).collect()
    }

    fn a_un_disque(&self) -> bool {
        !self.state.read().list(Kind::Disque, None).is_empty()
    }

    /// Un passage a fait ces copies : chacune compte une fois, sauf si elle attend la fin
    /// d'une restauration.
    fn compter(&self, faits: &Dus, agenda: &mut Agenda, horloge: &dyn Horloge) {
        agenda.finir(faits);
        let maintenant = horloge.maintenant();
        for (s, d) in couples(faits) {
            if self.suivis.ratee(s, d).is_some_and(|e| e.code == ATTEND) {
                let siens = agenda.attend.entry(s.to_owned()).or_default();
                siens.insert(d.to_owned(), maintenant);
            } else {
                let quand = u64::try_from(maintenant).unwrap_or(0);
                self.suivis.passage(s, d, quand);
            }
        }
    }

    /// Un passage : le même chemin que `ruche sauvegarde lancer`, au nom de Ruche. Rend ce
    /// qui est déjà compté.
    async fn passer(
        &self,
        dus: &Dus,
        pourquoi: Pourquoi,
        agenda: &mut Agenda,
        horloge: &dyn Horloge,
        audit: &dyn Trail,
    ) -> Dus {
        let mut comptes = Dus::new();
        let encore = pourquoi == Pourquoi::Encore;
        let mut services = self.a_copier(None);
        services.retain(|s| dus.contains_key(&nom(s)));
        let vers = self.vers_l_etat(dus);
        let etat = !vers.is_empty();
        let cible = match &services[..] {
            [seul] if !etat => seul.to_string(),
            _ => "plateforme".to_owned(),
        };
        let mut details = json!({
            "services": services.len(),
            "etat": etat,
            "horaire": true,
        });
        if encore {
            details["encore"] = json!(true);
        }
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: "ruche".into(),
            action: "sauvegarde-lancer".into(),
            target: cible,
            outcome: Outcome::Ok,
            details: Some(details),
        };
        if let Err(e) = audit.commit(entree).await {
            let e = Echec::new(
                "R1723",
                format!(
                    "copie automatique refusée, elle n'a pas pu être inscrite dans l'audit : {e}"
                ),
            );
            ruche_journal::error!("{e}");
            for (service, disques) in dus {
                self.manquer(service, disques.keys(), &e);
            }
            return comptes;
        }
        if encore {
            // Coupé, il se refait au retour : il reste noté jusqu'à la fin.
            let sans_suite = &mut |_: &Dus| {};
            let dus = Some((dus, pourquoi));
            self.enchainer(&services, dus, sans_suite).await;
            return comptes;
        }
        // Noté d'abord : coupé après le dernier service, l'état part encore au retour.
        let maintenant = horloge.maintenant();
        let mut partis = dus.clone();
        for d in &vers {
            let etat = partis.entry(MACHINE.into()).or_default();
            etat.insert(d.clone(), maintenant);
        }
        agenda.depart = Some((maintenant, partis));
        agenda.etat = vers;
        agenda.ecrire(&self.ici.local);
        let mut fini = |faits: &Dus| {
            // Tout de suite : ce passage peut être coupé plus loin.
            self.compter(faits, agenda, horloge);
            comptes.extend(faits.clone());
            agenda.ecrire(&self.ici.local);
        };
        self.enchainer(&services, Some((dus, pourquoi)), &mut fini)
            .await;
        comptes
    }

    /// Disques où l'état de Ruche part avec ce passage : parmi ceux d'ici et ceux que nos
    /// services nomment, ceux qui reçoivent déjà quelque chose.
    pub(super) fn vers_l_etat(&self, dus: &Dus) -> BTreeSet<String> {
        if self.state.est_temoin() {
            return BTreeSet::new();
        }
        let touches: BTreeSet<&String> = dus.values().flat_map(BTreeMap::keys).collect();
        let siens = self
            .disques_a_nous()
            .into_iter()
            .map(|(n, _)| n.to_string());
        siens.filter(|n| touches.contains(n)).collect()
    }

    /// Note une copie automatique qui n'a pas pu être essayée : personne n'est là pour
    /// lire l'erreur.
    pub(super) fn manquer<'a>(
        &self,
        service: &str,
        disques: impl Iterator<Item = &'a String>,
        e: &Echec,
    ) {
        for d in disques {
            self.suivis.finit(service, d, &Err(e.clone()));
        }
    }
}

/// Ce qu'il faut montrer : `attente` pour ce qui est dû, l'heure pour le reste.
fn prevues(dus: &Dus, attente: Prevue, a_venir: &Par<i64>) -> Par<Prevue> {
    let mut p: Par<Prevue> = BTreeMap::new();
    let mut poser = |par: &Par<i64>, f: &dyn Fn(i64) -> Prevue| {
        for (service, disques) in par {
            let siens = p.entry(service.clone()).or_default();
            siens.extend(disques.iter().map(|(d, t)| (d.clone(), f(*t))));
        }
    };
    poser(a_venir, &Prevue::A);
    // L'état peut être dû avant son heure : la fin d'un passage coupé.
    poser(dus, &|_| attente);
    p
}

#[cfg(test)]
mod tests {
    use ruche_config::Jour;

    use super::*;

    const JOUR: i64 = 24 * 3600;

    /// Secondes depuis 1970, à partir de l'heure UTC.
    fn s(t: &str) -> i64 {
        let t: jiff::Timestamp = t.parse().unwrap();
        t.as_second()
    }

    fn a(heure: u8, minute: u8) -> Quand {
        Quand::Heure {
            heure,
            minute,
            jours: vec![],
            fuseau: "Europe/Paris".into(),
        }
    }

    fn un(quand: Quand) -> Par<Quand> {
        let disque = BTreeMap::from([("coffre".into(), quand)]);
        BTreeMap::from([("m/site".into(), disque)])
    }

    /// Le passage dû, s'il y en a un, aussitôt traité.
    fn passe(g: &mut Agenda, q: &Quand, t: i64) -> Option<i64> {
        let r = g.regarder(&un(q.clone()), t, 0);
        g.traiter(&r.dus);
        r.dus.get("m/site").map(|d| d["coffre"])
    }

    /// Ce qui est noté survit à l'arrêt, et rien d'autre.
    fn redemarre(g: &Agenda) -> Agenda {
        serde_json::from_slice(&serde_json::to_vec(g).unwrap()).unwrap()
    }

    /// Heures des copies entre deux moments, en regardant chaque minute.
    fn copies(q: &Quand, de: &str, fin: &str) -> Vec<String> {
        let mut g = Agenda::default();
        let minutes = (s(de)..=s(fin)).step_by(60);
        let faites = minutes.filter(|t| passe(&mut g, q, *t).is_some());
        faites
            .map(|t| jiff::Timestamp::from_second(t).unwrap().to_string())
            .collect()
    }

    #[test]
    fn spring_forward_runs_once() {
        let faites = copies(&a(2, 30), "2027-03-27T12:00:00Z", "2027-03-29T12:00:00Z");
        assert_eq!(faites, ["2027-03-28T01:30:00Z", "2027-03-29T00:30:00Z"]);
    }

    #[test]
    fn fall_back_runs_once() {
        let faites = copies(&a(2, 30), "2027-10-30T12:00:00Z", "2027-11-01T12:00:00Z");
        assert_eq!(faites, ["2027-10-31T00:30:00Z", "2027-11-01T01:30:00Z"]);
    }

    /// Trois jours éteinte : une copie, pas trois.
    #[test]
    fn missed_run_is_caught_up_once() {
        let mut g = Agenda::default();
        let q = a(3, 0);
        let avant = s("2026-12-28T12:00:00Z");
        assert_eq!(passe(&mut g, &q, avant), None);
        let mut g = redemarre(&g);
        let retour = avant + 3 * JOUR;
        assert_eq!(passe(&mut g, &q, retour), Some(s("2026-12-31T02:00:00Z")));
        assert_eq!(passe(&mut g, &q, retour + 60), None);
        let r = g.regarder(&un(q), retour + 60, 0);
        assert_eq!(r.a_venir["m/site"]["coffre"], s("2027-01-01T02:00:00Z"));
    }

    /// Écrire ou changer un horaire ne lance rien pour une heure déjà passée.
    #[test]
    fn new_schedule_does_not_run_for_the_past() {
        let mut g = Agenda::default();
        let t = s("2026-12-28T14:00:00Z");
        assert_eq!(passe(&mut g, &a(3, 0), t), None);
        assert_eq!(passe(&mut g, &a(13, 0), t + 60), None);
        assert_eq!(passe(&mut g, &a(16, 0), t + 120), None);
        let soir = s("2026-12-28T15:00:00Z");
        assert_eq!(passe(&mut g, &a(16, 0), soir), Some(soir));
    }

    /// Retiré une semaine, puis remis tel quel en plein jour : les nuits sans horaire
    /// ne sont pas dues.
    #[test]
    fn schedule_put_back_does_not_run_for_the_past() {
        let (q, mut g) = (a(3, 0), Agenda::default());
        let t = s("2026-12-28T13:00:00Z");
        assert_eq!(passe(&mut g, &q, t), None);
        g.regarder(&Par::new(), t + 60, 0);
        assert_eq!(passe(&mut g, &q, t + 7 * JOUR), None);
        let nuit = s("2027-01-05T02:00:00Z");
        assert_eq!(passe(&mut g, &q, nuit), Some(nuit));
        // Un seul de ses deux disques : l'autre garde le sien.
        let mut deux = un(q.clone());
        let siens = deux.get_mut("m/site").unwrap();
        siens.insert("autre".into(), q.clone());
        g.regarder(&deux, nuit + 60, 0);
        g.regarder(&un(q), nuit + 120, 0);
        let r = g.regarder(&deux, nuit + JOUR, 0);
        assert_eq!(r.dus["m/site"].keys().collect::<Vec<_>>(), ["coffre"]);
    }

    /// L'horloge part en 2030 le temps d'une copie. Ensuite la machine ne tourne que de
    /// 8 h à 20 h : chaque nuit manquée est rattrapée le matin.
    #[test]
    fn missed_runs_are_caught_up_after_a_wrong_clock() {
        let (q, mut g) = (a(3, 0), Agenda::default());
        let matin = s("2026-12-28T07:00:00Z");
        passe(&mut g, &q, matin);
        assert!(passe(&mut g, &q, s("2030-06-01T12:00:00Z")).is_some());
        let mut faites = vec![];
        for jour in 0..5 {
            g = redemarre(&g);
            let heures = (0..=12).map(|h| matin + jour * JOUR + h * 3600);
            faites.extend(heures.filter_map(|t| passe(&mut g, &q, t)));
        }
        let nuit = s("2026-12-28T02:00:00Z");
        assert_eq!(faites, [1, 2, 3, 4].map(|j| nuit + j * JOUR));
    }

    /// Coupé après le dernier service, avant la dernière copie de l'état : lui seul part
    /// au retour, et son propre horaire ne change pas.
    #[test]
    fn state_still_goes_after_a_cut_run() {
        let nuit = s("2026-12-28T02:00:00Z");
        let mut q = un(a(3, 0));
        q.insert(MACHINE.into(), un(a(5, 0)).remove("m/site").unwrap());
        let mut g = Agenda::default();
        g.regarder(&q, nuit - 60, 0);
        let r = g.regarder(&q, nuit, 0);
        g.etat = BTreeSet::from(["coffre".into()]);
        g.traiter(&r.dus);
        let mut g = redemarre(&g);
        let r = g.regarder(&q, nuit + 60, 0);
        assert_eq!(r.dus.keys().collect::<Vec<_>>(), [MACHINE]);
        g.traiter(&r.dus);
        g.etat.clear();
        assert!(g.regarder(&q, nuit + 120, 0).dus.is_empty());
        let r = g.regarder(&q, nuit + 2 * 3600, 0);
        assert_eq!(r.dus.keys().collect::<Vec<_>>(), [MACHINE]);
        // Sans plus aucun horaire vers ce disque, il n'est plus à faire.
        g.etat = BTreeSet::from(["coffre".into()]);
        assert!(g.regarder(&Par::new(), nuit + 7300, 0).dus.is_empty());
        assert!(g.etat.is_empty());
    }

    #[test]
    fn clock_jump_backwards() {
        let q = a(3, 0);
        let nuit = s("2026-12-28T02:00:00Z");
        let mut g = Agenda::default();
        passe(&mut g, &q, nuit - 60);
        assert_eq!(passe(&mut g, &q, nuit), Some(nuit));
        // Dix minutes, ou une heure de moins : trois heures sonne deux fois, une copie.
        for recul in [600, 3600] {
            assert_eq!(passe(&mut g, &q, nuit - recul), None);
            assert_eq!(passe(&mut g, &q, nuit + 60), None);
        }
        // Quatre ans d'avance, le temps d'une copie, puis la bonne heure : la nuit
        // suivante n'attend pas 2030.
        let loin = s("2030-06-01T12:00:00Z");
        assert!(passe(&mut g, &q, loin).is_some());
        assert_eq!(passe(&mut g, &q, nuit + 3600), None);
        assert_eq!(passe(&mut g, &q, nuit + JOUR), Some(nuit + JOUR));
        assert_eq!(passe(&mut g, &q, nuit + JOUR + 60), None);
    }

    /// Démarrer en 1970 puis se remettre à l'heure ne refait pas la copie de la nuit.
    #[test]
    fn machine_without_a_clock_battery_does_not_copy_again() {
        let q = a(3, 0);
        let nuit = s("2026-12-28T02:00:00Z");
        let mut g = Agenda::default();
        passe(&mut g, &q, nuit - 60);
        assert_eq!(passe(&mut g, &q, nuit), Some(nuit));
        assert_eq!(passe(&mut g, &q, 30), None);
        // Même coupée avant de se remettre à l'heure.
        let mut g = redemarre(&g);
        assert_eq!(passe(&mut g, &q, nuit + 7200), None);
        assert_eq!(passe(&mut g, &q, nuit + JOUR), Some(nuit + JOUR));
    }

    /// Un saut en avant rattrape une copie, comme un arrêt.
    #[test]
    fn clock_jump_forward_runs_once() {
        let q = Quand::ToutesLes(Duration::from_secs(3600));
        let mut g = Agenda::default();
        let t = s("2026-12-28T12:10:00Z");
        assert_eq!(passe(&mut g, &q, t), None);
        assert!(passe(&mut g, &q, t + 10 * 3600).is_some());
        assert_eq!(passe(&mut g, &q, t + 10 * 3600 + 60), None);
    }

    #[test]
    fn machines_do_not_start_together() {
        let tous: BTreeSet<i64> = (1..=100).map(decalage).collect();
        assert_eq!(tous.len(), 100, "un chacune");
        assert!(tous.iter().all(|d| (0..=600).contains(d)), "{tous:?}");
        assert_eq!(decalage(1), 0, "seule, à l'heure dite");
        assert!(decalage(2).abs_diff(decalage(3)) > 60);
        // Le décalage retarde la copie sans en changer le passage.
        let nuit = s("2026-12-28T02:00:00Z");
        let (q, mut g) = (un(a(3, 0)), Agenda::default());
        let r = g.regarder(&q, nuit - 60, 300);
        assert_eq!(r.a_venir["m/site"]["coffre"], nuit + 300);
        assert!(g.regarder(&q, nuit + 299, 300).dus.is_empty());
        let r = g.regarder(&q, nuit + 300, 300);
        assert_eq!(r.dus["m/site"]["coffre"], nuit);
    }

    /// L'horaire d'une seule journée par semaine, plus loin que la nuit suivante.
    #[test]
    fn weekly_run_waits_for_its_day() {
        let q = Quand::Heure {
            heure: 3,
            minute: 0,
            jours: vec![Jour::Lundi],
            fuseau: "UTC".into(),
        };
        let faites = copies(&q, "2026-12-27T00:00:00Z", "2027-01-05T00:00:00Z");
        assert_eq!(faites, ["2026-12-28T03:00:00Z", "2027-01-04T03:00:00Z"]);
    }

    /// La vraie minuterie rend la main à l'heure dite, et tout de suite si elle est passée.
    #[tokio::test]
    async fn real_timer_wakes_at_the_hour() {
        let h = Systeme::new();
        let t = h.maintenant();
        let max = Duration::from_secs(10);
        tokio::time::timeout(max, h.jusqu_a(Some(t - 5)))
            .await
            .unwrap();
        tokio::time::timeout(max, h.jusqu_a(Some(t + 1)))
            .await
            .unwrap();
        assert!(h.maintenant() > t);
        let jamais = Duration::from_millis(50);
        tokio::time::timeout(jamais, h.jusqu_a(None))
            .await
            .unwrap_err();
    }
}
