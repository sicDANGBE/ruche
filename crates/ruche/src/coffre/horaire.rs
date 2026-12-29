//! Copies à heure fixe.
//!
//! Une minuterie du noyau réveille Ruche au prochain passage, ou si l'heure de la
//! machine est changée. Le reste du temps, rien ne tourne.
//!
//! Pour chaque service et chaque disque, le dernier passage traité est noté dans
//! l'état propre à cette machine. Est dû le dernier passage écoulé depuis : un long
//! arrêt en laisse un seul, et une heure qui recule n'en refait pas.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use ruche_api::{Porteur, Sealer, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Kind, Object, Quand};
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
const RETOUR: Duration = Duration::from_secs(5 * 60);
/// Dans un cluster, rien n'annonce qu'un service change de machine avec le registre :
/// l'horaire se relit au moins à ce rythme, en secondes.
const RELECTURE: i64 = 3600;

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
    /// Il est dû, et attend `ruche unlock`.
    Verrouille,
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
}

impl Horaires {
    fn prevoir(&self, prevues: Par<Prevue>) {
        *self.prevues.lock().unwrap_or_else(|e| e.into_inner()) = prevues;
    }

    /// Le prochain passage de cette copie, s'il est connu.
    pub(super) fn prevue(&self, service: &str, disque: &str) -> Option<Prevue> {
        let prevues = self.prevues.lock().unwrap_or_else(|e| e.into_inner());
        prevues.get(service)?.get(disque).copied()
    }
}

/// Attend un changement de service ou de disque.
async fn change(objets: &mut Subscription) {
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
        while !*arret.borrow_and_update() {
            cle.borrow_and_update();
            placement.borrow_and_update();
            let maintenant = horloge.maintenant();
            let machine = self.state.vue().map_or(1, |v| v.id);
            // Sans placement, rien n'est prévu ni oublié : son annonce réveille.
            let mut regard = Regard::default();
            if let Some(voulus) = self.horaires_voulus() {
                let avant = agenda.clone();
                regard = agenda.regarder(&voulus, maintenant, decalage(machine));
                if agenda != avant {
                    agenda.ecrire(&self.ici.local);
                }
            }
            let Regard { dus, a_venir } = regard;

            ouvert = match self.keyring.is_locked() {
                true => None,
                false => ouvert.or_else(|| Some(horloge.ecoule())),
            };
            let reste = ouvert.map(|o| RETOUR.saturating_sub(horloge.ecoule().saturating_sub(o)));
            let attente = match reste {
                Some(r) => Prevue::A(maintenant + i64::try_from(r.as_secs()).unwrap_or(0)),
                None => Prevue::Verrouille,
            };
            self.horaires.prevoir(prevues(&dus, attente, &a_venir));

            if dus.is_empty() || reste.is_some() {
                dit = false;
            } else if !dit {
                ruche_journal::warn!(
                    "copies automatiques en attente : Ruche est verrouillé, elles partiront après `ruche unlock`"
                );
                dit = true;
            }
            if !dus.is_empty() && reste == Some(Duration::ZERO) {
                self.passer(&dus, &mut agenda, audit).await;
                // Coupé par l'arrêt : ce qui n'est pas fait partira au retour.
                if !*arret.borrow() {
                    agenda.traiter(&dus);
                    agenda.etat.clear();
                    agenda.ecrire(&self.ici.local);
                }
                continue;
            }

            let mut reveil = a_venir.values().flat_map(BTreeMap::values).min().copied();
            if self.state.en_cluster() && self.a_un_disque() {
                let relire = maintenant + RELECTURE;
                reveil = Some(reveil.map_or(relire, |r| r.min(relire)));
            }
            let attendre = async {
                match reste {
                    _ if dus.is_empty() => horloge.jusqu_a(reveil).await,
                    Some(r) => horloge.pendant(r).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = attendre => {}
                () = change(&mut objets) => {}
                _ = placement.changed() => {}
                _ = cle.changed() => {}
                _ = arret.changed() => {}
            }
        }
    }

    fn a_un_disque(&self) -> bool {
        !self.state.read().list(Kind::Disque, None).is_empty()
    }

    /// Un passage : le même chemin que `ruche sauvegarde lancer`, au nom de Ruche.
    async fn passer(&self, dus: &Dus, agenda: &mut Agenda, audit: &dyn Trail) {
        let mut services = self.a_copier(None);
        services.retain(|s| dus.contains_key(&nom(s)));
        let vers = self.vers_l_etat(dus);
        let etat = !vers.is_empty();
        let cible = match &services[..] {
            [seul] if !etat => seul.to_string(),
            _ => "plateforme".to_owned(),
        };
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: "ruche".into(),
            action: "sauvegarde-lancer".into(),
            target: cible,
            outcome: Outcome::Ok,
            details: Some(json!({
                "services": services.len(),
                "etat": etat,
                "horaire": true,
            })),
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
            return;
        }
        // Noté d'abord : coupé après le dernier service, l'état part encore au retour.
        agenda.etat = vers;
        agenda.ecrire(&self.ici.local);
        let mut fini = |faits: &Dus| {
            agenda.traiter(faits);
            agenda.ecrire(&self.ici.local);
        };
        self.enchainer(&services, Some(dus), &mut fini).await;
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
