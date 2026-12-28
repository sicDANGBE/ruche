//! Lancement des tâches : à l'heure dite, jamais deux fois en même temps, et
//! une seule fois après un arrêt.
//!
//! Le suivi est gardé dans l'état local de la machine. Il est écrit avant
//! chaque lancement : un Ruche relancé reprend l'exécution, il ne la double pas.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ruche_config::{Horaire, ServiceSpec, TacheSpec};
use ruche_core::{EnCours, EtatTache, Issue, Name, NamespacePath, Resultat};
use ruche_state::Local;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::reconciler::{
    Driver, Fencer, RuntimeState, STOP_GRACE, Secrets, Unresolved, prepare, service_prefix,
    task_prefix,
};

/// Résultats gardés par tâche.
const GARDES: usize = 10;
/// Retard toujours admis : Ruche peut redémarrer à l'heure dite.
const RETARD: Duration = Duration::from_secs(60);
/// Clé du suivi dans l'état local.
const CLE: &str = "taches";

/// Ce que l'on sait d'une tâche d'un démarrage à l'autre.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Suivi {
    /// Celui qui a donné `vu` : un autre ne rattrape rien.
    horaire: Horaire,
    /// Les passages jusqu'à cet instant sont réglés.
    vu: i64,
    en_cours: Option<Execution>,
    /// Le plus récent d'abord.
    resultats: Vec<Resultat>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Execution {
    id: String,
    /// `None` : demandée à la main.
    prevu: Option<i64>,
    debut: i64,
    /// Pourquoi Ruche l'a arrêtée.
    arret: Option<Issue>,
}

impl Suivi {
    fn noter(&mut self, r: Resultat) {
        let compte = |i: &Issue| matches!(i, Issue::Sautee | Issue::Manquee);
        match self.resultats.first_mut() {
            Some(d) if d.issue == r.issue && compte(&r.issue) => {
                d.fois = d.fois.saturating_add(r.fois);
                (d.prevu, d.fin) = (r.prevu, r.fin);
            }
            _ => self.resultats.insert(0, r),
        }
        self.resultats.truncate(GARDES);
    }

    /// Passages réglés sans exécution.
    fn passer(&mut self, prevu: i64, issue: Issue, fois: u32, t: i64) {
        self.noter(Resultat {
            prevu: Some(prevu),
            debut: t,
            fin: t,
            issue,
            fois,
        });
    }

    fn finir(&mut self, e: &Execution, issue: Issue, t: i64) {
        self.noter(Resultat {
            prevu: e.prevu,
            debut: e.debut,
            fin: t.max(e.debut),
            issue,
            fois: 1,
        });
    }
}

/// Les tâches de cette machine.
pub struct Taches<D, S, F> {
    driver: D,
    secrets: S,
    fencer: F,
    local: Arc<Local>,
    suivis: BTreeMap<String, Suivi>,
    /// Suivi tel qu'il est sur le disque.
    ecrit: BTreeMap<String, Suivi>,
    /// Lancements en cours : tirer une image peut durer.
    lancements: BTreeMap<String, JoinHandle<Result<(), String>>>,
    /// Exécutions dont le lancement n'a pas été vu par ce démarrage de Ruche.
    reprises: BTreeSet<String>,
    /// Instances à retirer dès qu'elles sont arrêtées ; vrai : arrêt demandé.
    restes: BTreeMap<String, bool>,
    messages: BTreeMap<String, String>,
    suspendues: BTreeSet<String>,
    evenements: Vec<(bool, String)>,
    pret: bool,
}

impl<D, S, F> std::fmt::Debug for Taches<D, S, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Taches")
            .field("suivis", &self.suivis)
            .finish_non_exhaustive()
    }
}

impl<D, S, F> Taches<D, S, F>
where
    D: Driver + Clone + Send + Sync + 'static,
    S: Secrets,
    F: Fencer,
{
    /// Reprend le suivi gardé dans `local`.
    pub fn new(driver: D, secrets: S, fencer: F, local: Arc<Local>) -> Self {
        let mut evenements = vec![];
        let lu = local.lire(CLE).map_err(|e| e.to_string());
        let lu = lu.and_then(|b| match b {
            Some(b) => serde_json::from_slice(&b).map_err(|e| e.to_string()),
            None => Ok(BTreeMap::new()),
        });
        let suivis: BTreeMap<String, Suivi> = lu.unwrap_or_else(|e| {
            evenements.push((
                true,
                format!("anciens résultats des tâches illisibles : {e}"),
            ));
            BTreeMap::new()
        });
        let en_cours = suivis.values().filter_map(|s| s.en_cours.as_ref());
        Taches {
            reprises: en_cours.map(|e| e.id.clone()).collect(),
            ecrit: suivis.clone(),
            suivis,
            driver,
            secrets,
            fencer,
            local,
            lancements: BTreeMap::new(),
            restes: BTreeMap::new(),
            messages: BTreeMap::new(),
            suspendues: BTreeSet::new(),
            evenements,
            pret: false,
        }
    }

    /// Phrases à journaliser, depuis le dernier appel ; vrai : un problème.
    pub fn evenements(&mut self) -> Vec<(bool, String)> {
        std::mem::take(&mut self.evenements)
    }

    fn dire(&mut self, probleme: bool, texte: String) {
        self.evenements.push((probleme, texte));
    }

    /// Vrai s'il n'y a rien à suivre : aucune tâche, aucun reste.
    pub fn vide(&self) -> bool {
        self.pret && self.suivis.is_empty() && self.restes.is_empty()
    }

    /// État de chaque tâche, par `namespace/nom`.
    pub fn etats(&self, t: i64) -> BTreeMap<String, EtatTache> {
        let etat = |nom: &String, s: &Suivi| EtatTache {
            en_cours: s.en_cours.as_ref().map(|e| EnCours {
                instance: e.id.clone(),
                debut: e.debut,
            }),
            prochain: match self.suspendues.contains(nom) {
                true => None,
                false => s.horaire.quand.prochain(t.max(s.vu)),
            },
            resultats: s.resultats.clone(),
            message: self.messages.get(nom).cloned(),
        };
        let tous = self.suivis.iter();
        tous.map(|(n, s)| (n.clone(), etat(n, s))).collect()
    }

    /// Un passage de la boucle, à l'instant `t`. `voulues` : les tâches de cette
    /// machine ; `demandes` : celles à lancer tout de suite.
    pub async fn tick(
        &mut self,
        voulues: &[TacheSpec],
        arretees: &BTreeSet<(NamespacePath, Name)>,
        demandes: BTreeSet<(NamespacePath, Name)>,
        t: i64,
    ) {
        if !self.pret {
            match self.driver.list().await {
                Ok(ids) => self.balayer(ids),
                Err(e) => {
                    self.dire(true, format!("tâches : instances illisibles : {e}"));
                    return;
                }
            }
        }
        let mut connues = BTreeSet::new();
        for tache in voulues {
            let p = &tache.programme;
            let nom = format!("{}/{}", p.namespace, p.name);
            let cle = (p.namespace.clone(), p.name.clone());
            let suspendue = arretees.contains(&cle);
            match suspendue {
                true => self.suspendues.insert(nom.clone()),
                false => self.suspendues.remove(&nom),
            };
            self.une(&nom, tache, suspendue, demandes.contains(&cle), t)
                .await;
            connues.insert(nom);
        }
        self.oublier(&connues);
        self.nettoyer().await;
        self.garder();
    }

    /// Au démarrage : ce qui tourne sans être suivi n'a plus d'avenir.
    fn balayer(&mut self, ids: Vec<String>) {
        let suivies: BTreeSet<&String> = self.reprises.iter().collect();
        let restes = ids.into_iter().filter(|i| task_prefix(i).is_some());
        let restes = restes.filter(|i| !suivies.contains(i));
        self.restes = restes.map(|i| (i, false)).collect();
        self.pret = true;
    }

    async fn une(&mut self, nom: &str, tache: &TacheSpec, suspendue: bool, demandee: bool, t: i64) {
        let mut s = match self.suivis.remove(nom) {
            Some(s) => s,
            None => Suivi {
                horaire: tache.horaire.clone(),
                vu: t,
                en_cours: None,
                resultats: vec![],
            },
        };
        if s.horaire.quand != tache.horaire.quand {
            s.vu = t;
        }
        s.horaire = tache.horaire.clone();
        self.suivre(nom, &mut s, suspendue, t).await;

        let quand = &tache.horaire.quand;
        if suspendue {
            s.vu = s.vu.max(t);
            self.messages.remove(nom);
        } else if let Some(prevu) = quand.dernier(s.vu, t) {
            let avant = quand.combien(s.vu, prevu).saturating_sub(1);
            let admis = tache.horaire.rattrapage.max(RETARD).as_secs();
            let tard = u64::try_from(t - prevu).is_ok_and(|r| r > admis);
            if s.en_cours.is_some() {
                s.passer(prevu, Issue::Sautee, avant + 1, t);
                self.dire(
                    true,
                    format!("tâche {nom} : passage sauté, la précédente tourne"),
                );
                s.vu = prevu;
            } else if tard {
                s.passer(prevu, Issue::Manquee, avant + 1, t);
                self.dire(
                    true,
                    format!("tâche {nom} : passage manqué, trop tard pour le rattraper"),
                );
                self.messages.remove(nom);
                s.vu = prevu;
            } else if self.lancer(nom, &mut s, tache, Some(prevu), t).await {
                if let Some(d) = quand.dernier(s.vu, prevu - 1) {
                    s.passer(d, Issue::Manquee, avant, t);
                }
                s.vu = prevu;
            }
        }
        if demandee {
            match s.en_cours {
                Some(_) => self.dire(
                    true,
                    format!("tâche {nom} : déjà en cours, demande ignorée"),
                ),
                None => {
                    self.lancer(nom, &mut s, tache, None, t).await;
                }
            }
        }
        self.suivis.insert(nom.to_owned(), s);
    }

    /// Où en est l'exécution en cours.
    async fn suivre(&mut self, nom: &str, s: &mut Suivi, suspendue: bool, t: i64) {
        let Some(mut e) = s.en_cours.take() else {
            return;
        };
        if let Some(l) = self.lancements.get_mut(nom) {
            if !l.is_finished() {
                s.en_cours = Some(e);
                return;
            }
            let fini = l.await.unwrap_or_else(|e| Err(e.to_string()));
            self.lancements.remove(nom);
            if let Err(raison) = fini {
                self.conclure(nom, s, &e, Issue::NonLancee { raison }, t);
                return;
            }
        }
        let reprise = self.reprises.contains(&e.id);
        match self.driver.status(&e.id).await {
            RuntimeState::Exited => {
                let code = self.driver.exit_code(&e.id);
                let issue = match (e.arret.take(), code) {
                    (Some(i), _) => i,
                    (None, Some(0)) => Issue::Reussie,
                    (None, None) if reprise => Issue::Interrompue,
                    (None, code) => Issue::Echec { code },
                };
                self.conclure(nom, s, &e, issue, t);
                return;
            }
            RuntimeState::Running => {
                let max = i64::try_from(s.horaire.duree_max.as_secs()).unwrap_or(i64::MAX);
                let arret = match suspendue {
                    true => Some(Issue::Arretee),
                    false => (t.saturating_sub(e.debut) >= max).then_some(Issue::TropLongue),
                };
                if let Some(i) = arret.filter(|_| e.arret.is_none()) {
                    match self.driver.stop(&e.id, STOP_GRACE).await {
                        Ok(()) => e.arret = Some(i),
                        Err(x) => self.dire(true, format!("tâche {nom} : arrêt en échec : {x}")),
                    }
                }
            }
            // Ruche est mort pendant qu'il la créait.
            RuntimeState::Unknown if reprise => {
                self.conclure(nom, s, &e, Issue::Interrompue, t);
                return;
            }
            RuntimeState::Unknown => {}
        }
        s.en_cours = Some(e);
    }

    fn conclure(&mut self, nom: &str, s: &mut Suivi, e: &Execution, issue: Issue, t: i64) {
        let dit = match &issue {
            Issue::Reussie => "réussie".to_owned(),
            Issue::Echec { code: Some(c) } => format!("en échec, code {c}"),
            Issue::Echec { code: None } => "tuée".to_owned(),
            Issue::TropLongue => "arrêtée, trop longue".to_owned(),
            Issue::Arretee => "arrêtée par `ruche stop`".to_owned(),
            Issue::NonLancee { raison } => format!("pas lancée : {raison}"),
            _ => "interrompue".to_owned(),
        };
        let probleme = !matches!(issue, Issue::Reussie | Issue::Arretee);
        self.dire(probleme, format!("tâche {nom} : {dit}"));
        s.finir(e, issue, t);
        self.reprises.remove(&e.id);
        self.restes.insert(e.id.clone(), false);
    }

    /// Lance une exécution. Faux : pas encore possible, l'heure reste due.
    async fn lancer(
        &mut self,
        nom: &str,
        s: &mut Suivi,
        tache: &TacheSpec,
        prevu: Option<i64>,
        t: i64,
    ) -> bool {
        let prefix = service_prefix(&tache.programme.namespace, &tache.programme.name);
        let e = Execution {
            id: format!("{prefix}-tache-{t}"),
            prevu,
            debut: t,
            arret: None,
        };
        let pret = match prepare(&self.secrets, &tache.programme) {
            Ok((v, spec)) => self.jeton(&spec).await.map(|epoch| (v, spec, epoch)),
            Err(Unresolved {
                message,
                problem: false,
            }) => {
                self.messages.insert(nom.to_owned(), message);
                return false;
            }
            Err(u) => Err(u.message),
        };
        self.messages.remove(nom);
        let (v, spec, epoch) = match pret {
            Ok(p) => p,
            Err(raison) => {
                self.conclure(nom, s, &e, Issue::NonLancee { raison }, t);
                return true;
            }
        };
        // Sur le disque avant le lancement : reprise, jamais doublée.
        let mut garde = self.suivis.clone();
        s.en_cours = Some(e.clone());
        garde.insert(
            nom.to_owned(),
            Suivi {
                vu: prevu.unwrap_or(s.vu),
                ..s.clone()
            },
        );
        if let Err(raison) = self.ecrire(garde) {
            s.en_cours = None;
            self.conclure(nom, s, &e, Issue::NonLancee { raison }, t);
            return true;
        }
        let (driver, id) = (self.driver.clone(), e.id);
        let l = tokio::spawn(async move {
            driver
                .create(&id, &spec, &v.env, &v.files, &v.added, epoch)
                .await
        });
        self.lancements.insert(nom.to_owned(), l);
        self.dire(false, format!("tâche {nom} : lancée"));
        true
    }

    async fn jeton(&self, spec: &ServiceSpec) -> Result<Option<u64>, String> {
        if !spec.is_stateful() {
            return Ok(None);
        }
        let e = self.fencer.acquire(spec).await;
        e.map(Some)
            .map_err(|e| format!("jeton d'isolement refusé : {e}"))
    }

    /// Supprimées, ou passées sur une autre machine.
    fn oublier(&mut self, connues: &BTreeSet<String>) {
        let parties: Vec<String> = (self.suivis.keys())
            .filter(|n| !connues.contains(*n))
            // Un lancement va à son terme : sinon rien n'arrêterait son instance.
            .filter(|n| self.lancements.get(*n).is_none_or(JoinHandle::is_finished))
            .cloned()
            .collect();
        for n in parties {
            self.lancements.remove(&n);
            self.messages.remove(&n);
            self.suspendues.remove(&n);
            let e = self.suivis.remove(&n).and_then(|s| s.en_cours);
            self.restes.extend(e.map(|e| (e.id, false)));
        }
    }

    /// Arrête et retire les instances qui ne servent plus.
    async fn nettoyer(&mut self) {
        for (id, mut demande) in std::mem::take(&mut self.restes) {
            let fini = match self.driver.status(&id).await {
                RuntimeState::Exited => self.driver.remove(&id).await.is_ok(),
                RuntimeState::Unknown if self.absente(&id).await => true,
                _ if demande => false,
                _ => {
                    demande = self.driver.stop(&id, STOP_GRACE).await.is_ok();
                    false
                }
            };
            if !fini {
                self.restes.insert(id, demande);
            }
        }
    }

    /// Déjà retirée, ou jamais créée.
    async fn absente(&self, id: &str) -> bool {
        let ids = self.driver.list().await;
        ids.is_ok_and(|ids| !ids.iter().any(|i| i == id))
    }

    fn garder(&mut self) {
        if self.ecrit != self.suivis
            && let Err(e) = self.ecrire(self.suivis.clone())
        {
            self.dire(true, e);
        }
    }

    fn ecrire(&mut self, suivis: BTreeMap<String, Suivi>) -> Result<(), String> {
        let texte = serde_json::to_vec(&suivis).map_err(|e| e.to_string())?;
        let r = self.local.ecrire(CLE, &texte);
        r.map_err(|e| format!("suivi des tâches non écrit : {e}"))?;
        self.ecrit = suivis;
        Ok(())
    }
}
