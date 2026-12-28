//! Restauration d'un service, côté démon.
//!
//! 1. Préparer : la copie est rendue dans des volumes neufs, à côté de ceux du
//!    service, qui continue. Un export est rechargé par `[load]` dans une instance
//!    à part ([`super::banc`]), puis exporté à nouveau et comparé.
//! 2. Demander l'accord, en disant ce qui sera perdu et ce qui manque.
//! 3. Échanger : le service s'arrête, ses volumes sont échangés d'un coup
//!    ([`super::reprise`]), il repart. S'il ne redevient pas prêt, l'ancien volume
//!    revient.
//!
//! Avant l'accord, tout s'arrête sur demande, au départ du client et à l'arrêt du
//! démon, sans rien changer au service. Après, l'échange va au bout.
//!
//! Restaurer passe avant le reste : un disque plein, en lecture seule, ou qu'une
//! copie occupe, se lit quand même.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{Live, Restauration, sans_copie};
use ruche_coffre::{Instantane, NonCopie};
use ruche_config::{DisqueSpec, Genre, Kind, Lieu, Object, ObjectKey, ServiceSpec};
use ruche_core::human;
use ruche_debug::trame::Trame;
use ruche_state::Store;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

use super::etat::{Compte, Essai, Suivi, interrompue, secondes};
use super::processus::{Disque, Mission, Nouvelle, Ordre, Ouvrir, Revenu, Usage};
use super::reprise::{self, Echange, Lieux, Phase, Reprise, jeter, nom};
use super::serveur::Source;
use super::service::{
    BATTEMENT, Coffre, Enfant, Fiche, destinations, disques, est_une_base, interne, nom_depot,
    nom_machine, refus, refusee, rien, tube,
};
use super::{Echec, cle};

/// Retard d'un disque au-delà duquel il passe après les autres.
const RETARD: u64 = 6 * 3600;
/// Attente d'un accord : une nuit, puis tout est rendu.
const ACCORD: Duration = Duration::from_secs(24 * 3600);
/// Attente du verrou du dépôt rendu, après une demande d'arrêt.
const FIN: Duration = Duration::from_secs(5);
/// Place laissée libre, en plus de la copie : 5 %, et ceci.
const MARGE: u64 = 64 << 20;
/// Entre deux avis de ce qui avance.
const AVIS: Duration = Duration::from_secs(10);
/// Instances différentes au bout desquelles le service est dit cassé.
const RELANCES: usize = 3;
/// Rythme auquel on regarde si le service est prêt.
const REGARD: Duration = Duration::from_millis(500);
/// Noms montrés dans une proposition, et leur longueur.
const NOMS: usize = 40;
const LONGUEUR: usize = 300;
/// Une trame en porte 64 Kio.
const TRAME: usize = 60 << 10;

/// Arrêtée par quelqu'un.
pub(super) fn arretee() -> Echec {
    Echec::new("R1730", "restauration arrêtée à la demande")
}

/// Restaurations en cours, par service.
#[derive(Debug, Default, Clone)]
pub struct EnCours(Arc<Mutex<BTreeMap<String, Inscrite>>>);

#[derive(Debug)]
struct Inscrite {
    annule: watch::Sender<bool>,
    /// L'accord est donné : elle va au bout.
    lancee: bool,
}

/// Place d'une restauration, rendue à sa destruction.
pub(super) struct Place {
    en_cours: EnCours,
    service: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.en_cours.table().remove(&self.service);
    }
}

impl EnCours {
    fn table(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Inscrite>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn inscrire(&self, service: &str) -> Result<(Place, watch::Receiver<bool>), Echec> {
        let mut t = self.table();
        if t.contains_key(service) {
            return Err(Echec::new(
                "R1731",
                format!(
                    "une restauration de `{service}` est déjà en cours ; `--annuler` l'arrête tant qu'elle attend l'accord"
                ),
            ));
        }
        let (annule, vu) = watch::channel(false);
        let lancee = false;
        t.insert(service.to_owned(), Inscrite { annule, lancee });
        let place = Place {
            en_cours: self.clone(),
            service: service.to_owned(),
        };
        Ok((place, vu))
    }

    /// Vrai si ce service est en cours de restauration.
    pub fn contient(&self, service: &str) -> bool {
        self.table().contains_key(service)
    }

    /// Arrête celle d'un service. `None` : il n'y en a pas.
    fn annuler(&self, service: &str) -> Option<Result<(), Echec>> {
        let t = self.table();
        let i = t.get(service)?;
        Some(match i.lancee {
            true => Err(Echec::new(
                "R1731",
                format!(
                    "les volumes de `{service}` sont en train d'être échangés : attendez la fin, puis relancez"
                ),
            )),
            false => {
                i.annule.send_replace(true);
                Ok(())
            }
        })
    }
}

impl Place {
    pub(super) fn lancer(&self) {
        if let Some(i) = self.en_cours.table().get_mut(&self.service) {
            i.lancee = true;
        }
    }
}

/// Ce qui est dit au client. Parti, il ne gêne personne.
pub(super) struct Poste(pub(super) mpsc::Sender<Trame>);

impl Poste {
    pub(super) async fn avis(&self, texte: impl Into<String>) {
        let _ = self.0.send(Trame::Avis(texte.into())).await;
    }

    pub(super) async fn donner(&self, v: &Value) {
        let _ = self.0.send(Trame::Donnees(v.to_string().into())).await;
    }
}

/// Ce qui arrête une restauration avant l'accord.
pub(super) struct Coupure {
    pub(super) arret: watch::Receiver<bool>,
    pub(super) annule: watch::Receiver<bool>,
    pub(super) recu: mpsc::Receiver<Trame>,
}

impl Coupure {
    /// Attend une raison d'arrêter. `accord` : ou l'accord, rendu par `None`.
    async fn ecouter(&mut self, accord: bool) -> Option<Echec> {
        let client = async {
            loop {
                match self.recu.recv().await {
                    None | Some(Trame::Interruption) => return Some(arretee()),
                    Some(Trame::Ligne(l)) if accord && l == "oui" => return None,
                    Some(_) => {}
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.arret.wait_for(|a| *a) => Some(interrompue()),
            _ = self.annule.wait_for(|a| *a) => Some(arretee()),
            r = client => r,
        }
    }

    pub(super) async fn attendre(&mut self) -> Echec {
        self.ecouter(false).await.unwrap_or_else(arretee)
    }

    /// Mène `f` au bout, sauf arrêt.
    pub(super) async fn sous<T>(
        &mut self,
        f: impl Future<Output = Result<T, Echec>>,
    ) -> Result<T, Echec> {
        tokio::select! {
            r = f => r,
            e = self.attendre() => Err(e),
        }
    }
}

/// Un dépôt où chercher une copie.
#[derive(Debug, Clone)]
pub(super) struct Depuis {
    /// Son disque.
    pub(super) disque: DisqueSpec,
    /// Le dépôt d'où un serveur entier revient ; sinon, celui de cette machine.
    pub(super) source: Option<Source>,
}

/// Une copie choisie.
struct Choisie {
    depuis: Depuis,
    copie: Instantane,
    /// Date de la dernière complète, si celle-ci ne l'est pas.
    complete: Option<Instantane>,
}

/// Volumes neufs prêts, et ce qu'il faut en dire.
pub(super) struct Prete {
    choisie: Choisie,
    revenu: Revenu,
    /// Volumes à échanger.
    pub(super) volumes: Vec<String>,
    pub(super) alertes: Vec<String>,
}

impl Prete {
    /// Ce qui manque, s'il manque quelque chose : ce serait à accepter.
    pub(super) fn manque(&self) -> Option<String> {
        let i = &self.choisie.copie;
        let total = self.revenu.manquants_total + i.non_copies_total;
        (!i.complet || abimee(&self.revenu)).then(|| {
            format!(
                "copie incomplète, il y manque {total} fichier(s) ou dossier(s) ; `ruche sauvegarde lister` donne les autres"
            )
        })
    }
}

/// Vrai si l'erreur vient de l'arrêt, et non de la copie ou du disque.
pub(super) fn coupee(e: &Echec) -> bool {
    matches!(e.code.as_str(), "R1725" | "R1730")
}

/// Vrai si une autre copie ne ferait pas mieux.
fn definitive(e: &Echec) -> bool {
    coupee(e) || matches!(e.code.as_str(), "R1400" | "R1727" | "R1729")
}

/// Ce qui est revenu, mais sans un attribut, n'est pas perdu.
fn perdu(n: &NonCopie) -> bool {
    !n.raison.starts_with("rendu, mais")
}

fn abimee(r: &Revenu) -> bool {
    r.manquants.iter().any(perdu) || r.manquants_total > r.manquants.len() as u64
}

/// Dernière copie écrite, d'après le suivi.
fn derniere(s: &Suivi) -> Option<&Compte> {
    match &s.essai {
        Essai::Faite(c) => Some(c),
        _ => s.bonne.as_ref(),
    }
}

/// Dans l'ordre voulu, sauf les disques en retard sur le plus à jour, qui passent
/// après, du plus récent au plus ancien.
pub(super) fn ranger<T>(disques: Vec<(T, Option<u64>)>) -> Vec<T> {
    let limite = disques.iter().filter_map(|(_, d)| *d).max().unwrap_or(0);
    let a_jour = |d: &Option<u64>| d.is_some_and(|d| d + RETARD >= limite);
    let (premiers, mut reste): (Vec<_>, Vec<_>) = disques.into_iter().partition(|(_, d)| a_jour(d));
    reste.sort_by_key(|(_, d)| std::cmp::Reverse(*d));
    premiers.into_iter().chain(reste).map(|(t, _)| t).collect()
}

/// La copie dont le numéro commence ainsi, ou la dernière.
pub(super) fn choisir(copies: Vec<Instantane>, voulue: Option<&str>) -> Result<Trouvee, Echec> {
    let Some(debut) = voulue else {
        let complete = copies.iter().rfind(|i| i.complet).cloned();
        let copie = copies.into_iter().next_back();
        let copie = copie.ok_or_else(|| Echec::new("R1726", "aucune copie de ce service"))?;
        let complete = complete.filter(|_| !copie.complet);
        return Ok((copie, complete));
    };
    let mut trouvees = copies
        .into_iter()
        .filter(|i| i.id.to_string().starts_with(debut));
    match (trouvees.next(), trouvees.next()) {
        (Some(i), None) => Ok((i, None)),
        (None, _) => Err(Echec::new("R1726", format!("aucune copie `{debut}`"))),
        _ => Err(Echec::new(
            "R1726",
            format!("plusieurs copies commencent par `{debut}` : donnez plus de lettres"),
        )),
    }
}

/// Une copie, et la dernière complète si elle ne l'est pas.
pub(super) type Trouvee = (Instantane, Option<Instantane>);

/// Vrai si la copie est un export, et non des volumes.
fn est_un_export(i: &Instantane, s: &ServiceSpec) -> bool {
    i.chemins == ["/export"] && !s.volumes.keys().any(|v| v.as_str() == "export")
}

/// Premier dossier d'un chemin de copie : le volume.
fn volume_de(chemin: &str) -> &str {
    let c = chemin.trim_start_matches('/');
    c.split('/').next().unwrap_or(c)
}

/// Empreinte d'un export, sans les lignes qui changent à chaque fois.
struct Controle {
    somme: ring::digest::Context,
    /// Début de la ligne en cours, tant qu'on ne sait pas s'il faut la compter.
    debut: Vec<u8>,
    etat: Ligne,
}

enum Ligne {
    Debut,
    Comptee,
    Passee,
}

/// `pg_dump` y met un mot au hasard, `mysqldump` la date.
const CHANGENT: [&[u8]; 3] = [b"\\restrict ", b"\\unrestrict ", b"-- Dump completed on "];

impl Controle {
    fn new() -> Self {
        Controle {
            somme: ring::digest::Context::new(&ring::digest::SHA256),
            debut: vec![],
            etat: Ligne::Debut,
        }
    }

    fn lire(&mut self, mut octets: &[u8]) {
        while !octets.is_empty() {
            if let Ligne::Debut = self.etat {
                let Some((o, suite)) = octets.split_first() else {
                    return;
                };
                octets = suite;
                self.debut.push(*o);
                if CHANGENT.contains(&&self.debut[..]) {
                    self.debut.clear();
                    self.etat = Ligne::Passee;
                } else if !CHANGENT.iter().any(|c| c.starts_with(&self.debut)) {
                    self.somme.update(&self.debut);
                    self.debut.clear();
                    if *o != b'\n' {
                        self.etat = Ligne::Comptee;
                    }
                }
                continue;
            }
            let fin = octets.iter().position(|o| *o == b'\n');
            let (ligne, suite) = octets.split_at(fin.map_or(octets.len(), |f| f + 1));
            if let Ligne::Comptee = self.etat {
                self.somme.update(ligne);
            }
            if fin.is_some() {
                self.etat = Ligne::Debut;
            }
            octets = suite;
        }
    }

    fn finir(mut self) -> Vec<u8> {
        self.somme.update(&self.debut);
        self.somme.finish().as_ref().to_vec()
    }
}

/// Une liste bornée, et le nombre de ce qui n'y est pas.
fn borner(l: impl IntoIterator<Item = Value>, max: usize) -> Vec<Value> {
    l.into_iter().take(max).collect()
}

fn court(s: &str) -> String {
    s.chars().take(LONGUEUR).collect()
}

fn manquants(l: &[NonCopie]) -> impl Iterator<Item = Value> {
    l.iter()
        .map(|n| json!({ "chemin": court(&n.chemin), "raison": court(&n.raison) }))
}

/// Pour `lister` et l'accord.
fn montrer(i: &Instantane, max: usize) -> Value {
    json!({
        "copie": i.id.to_string(),
        "date": secondes(i.date),
        "octets": i.octets,
        "nouveaux": i.nouveaux,
        "complet": i.complet,
        "non_copies_total": i.non_copies_total,
        "non_copies": borner(manquants(&i.non_copies), max),
        "changes": i.changes,
        "changes_pendant": borner(i.changes_pendant.iter().map(|c| json!(court(c))), max),
        "alertes": borner(i.alertes.iter().map(|a| json!(court(a))), max),
    })
}

/// Ce que la copie, telle que le service la règle, laisse de côté.
fn laisses(s: &ServiceSpec, volumes: &[String]) -> Vec<String> {
    let mut dit = vec![];
    for (n, _) in s.volumes.iter().filter(|(_, v)| !v.ephemere) {
        if !volumes.iter().any(|v| v == n.as_str()) {
            dit.push(format!(
                "volume `{n}` : il n'est pas dans la copie, il reste comme il est"
            ));
        }
    }
    let regle = s.sauvegarde.as_ref();
    let partiels = regle.map_or(&[][..], |r| &r.dossiers);
    if partiels.iter().any(|d| d.contains('/')) {
        dit.push(format!(
            "seuls ces dossiers sont copiés, le reste de leurs volumes ne reviendra pas : {}",
            partiels.join(", ")
        ));
    }
    let exclus = regle.map_or(&[][..], |r| &r.exclure);
    if !exclus.is_empty() {
        dit.push(format!(
            "`exclure` les tient hors des copies, ils ne reviendront pas : {}",
            exclus.join(", ")
        ));
    }
    dit
}

impl Coffre {
    /// Lance une restauration, dans sa propre tâche.
    pub fn restaurer(self: Arc<Self>, r: Restauration) -> Live {
        let (input, recu) = mpsc::channel(8);
        let (dire, output) = mpsc::channel(64);
        tokio::spawn(async move {
            let poste = Poste(dire);
            let service = nom(&r.service);
            let fait = match self.mener_restauration(&r, &poste, recu).await {
                Ok(v) => {
                    ruche_journal::info!("{service} : {}", v["fait"].as_str().unwrap_or("fait"));
                    poste.donner(&v).await;
                    ("terminé".to_owned(), 0)
                }
                Err(e) => {
                    ruche_journal::warn!("{service} : pas restauré : {e}");
                    poste.donner(&refusee(&e)).await;
                    (e.to_string(), 1)
                }
            };
            let (raison, code) = fait;
            let _ = poste.0.send(Trame::Cloture { raison, code }).await;
        });
        Live { input, output }
    }

    async fn mener_restauration(
        &self,
        r: &Restauration,
        poste: &Poste,
        recu: mpsc::Receiver<Trame>,
    ) -> Result<Value, Echec> {
        let _en_cours = self.entrer().await?;
        let service = nom(&r.service);
        if r.annuler
            && let Some(fait) = self.reprises.annuler(&service)
        {
            return fait.map(|()| {
                json!({ "fait": "restauration en cours arrêtée, rien n'a changé pour le service" })
            });
        }
        let (place, annule) = self.reprises.inscrire(&service)?;
        let mut coupure = Coupure {
            arret: self.arret.subscribe(),
            annule,
            recu,
        };
        let s = self.service(&r.service)?;
        let ici = self.ici_id()?;
        if r.annuler {
            return self.revenir(&s, ici, poste, &mut coupure, &place).await;
        }
        let candidats = self.candidats(&s, r)?.into_iter();
        let ici_meme = |disque| Depuis {
            disque,
            source: None,
        };
        let candidats = candidats.map(ici_meme).collect();
        let fait = self.preparer(&s, r, candidats, None, poste, &mut coupure);
        let fait = fait.await;
        let fait = match fait {
            Ok(prete) => {
                self.accorder(&s, ici, prete, poste, &mut coupure, &place)
                    .await
            }
            Err(e) => Err(e),
        };
        // Ce qui y reste n'a pas servi, ou ne sert plus.
        self.jeter_neufs(&service);
        fait
    }

    pub(super) fn ici_id(&self) -> Result<u64, Echec> {
        Ok(self.state.vue().map_err(|e| interne(e.to_string()))?.id)
    }

    pub(super) fn jeter_neufs(&self, service: &str) {
        let racine = self.hote.racine();
        if let Err(e) = jeter(&racine, &Lieux::new(&racine, service).neuf()) {
            ruche_journal::warn!("{service} : volume neuf non effacé : {e}");
        }
    }

    pub(super) fn service(&self, k: &ObjectKey) -> Result<ServiceSpec, Echec> {
        if !self.state.sert() {
            return Err(rien("les services ne tournent pas sur cette machine"));
        }
        match self.state.read().get(k).map(|v| &v.value) {
            Some(Object::Service(s)) => Ok(s.clone()),
            _ => Err(Echec::new(
                "R1726",
                format!(
                    "aucun service `{}` : `ruche apply` d'abord, puis relancez",
                    nom(k)
                ),
            )),
        }
    }

    /// Disques où chercher : ceux du service dans l'ordre de `vers`, puis les
    /// autres de cette machine ; un disque en retard passe après.
    fn candidats(&self, s: &ServiceSpec, r: &Restauration) -> Result<Vec<DisqueSpec>, Echec> {
        let state = self.state.read();
        let tous: Vec<DisqueSpec> = disques(&state).cloned().collect();
        if let Some(voulu) = &r.depuis {
            let trouve: Vec<_> = tous.into_iter().filter(|d| d.name == *voulu).collect();
            return match trouve.is_empty() {
                true => Err(Echec::new(
                    "R1726",
                    format!("aucun disque de sauvegarde « {voulu} » : `ruche disque` les montre"),
                )),
                false => Ok(trouve),
            };
        }
        let siens = destinations(&state, s).unwrap_or_default();
        let siens: Vec<DisqueSpec> = siens.into_iter().filter_map(|(_, d)| d).collect();
        let autres = tous
            .into_iter()
            .filter(|d| !siens.iter().any(|m| m.name == d.name));
        let voulus: Vec<DisqueSpec> = siens.iter().cloned().chain(autres).collect();
        let suivi = self.suivis.lire();
        let suivi = suivi.get(&nom(&r.service));
        let dates = voulus.into_iter().map(|d| {
            let c = suivi.and_then(|s| s.get(d.name.as_str()));
            let date = c.and_then(derniere).map(|c| c.date);
            (d, date)
        });
        let ranges = ranger(dates.collect());
        match ranges.is_empty() {
            true => Err(Echec::new(
                "R1726",
                "aucun disque de sauvegarde n'est déclaré sur cette machine",
            )),
            false => Ok(ranges),
        }
    }

    /// Le dépôt de cette machine sur ce disque, d'après sa fiche.
    fn depot_d_ici(&self, d: &DisqueSpec, ici: u64) -> Result<Source, Echec> {
        let Lieu::Vm { machine, dossier } = &d.lieu;
        let state = self.state.read();
        if self.state.en_cluster() && machine.as_str() != nom_machine(&state, ici) {
            return Err(Echec::new(
                "R1720",
                format!(
                    "le disque « {} » est sur la machine « {machine} » : lire celui d'une autre machine n'est pas encore possible",
                    d.name
                ),
            ));
        }
        let fiche = Fiche::lire(&state, &d.name);
        match fiche.id {
            Some(id) if fiche.machine == ici => Ok(Source {
                dossier: dossier.into(),
                machine: ici,
                numero: fiche.numero,
                id,
            }),
            _ => Err(Echec::new(
                "R1726",
                format!(
                    "cette machine n'a encore rien copié sur le disque « {} »",
                    d.name
                ),
            )),
        }
    }

    /// Ouvre un dépôt pour le relire, sans attendre la fin d'une copie.
    async fn relire(
        &self,
        depuis: &Depuis,
        usage: Usage,
        volumes: Vec<(String, PathBuf)>,
        tube: Option<std::os::fd::OwnedFd>,
    ) -> Result<Enfant, Echec> {
        let ici = self.ici_id()?;
        let d = &depuis.disque;
        let source = match &depuis.source {
            Some(s) => s.clone(),
            None => self.depot_d_ici(d, ici)?,
        };
        let tour = self.file(&format!("lecture {}", d.name)).lock_owned().await;
        let mission = Mission {
            usage,
            cgroup: None,
            disque: Disque {
                nom: d.name.to_string(),
                dossier: source.dossier.clone(),
                depot: nom_depot(source.machine, source.numero),
                connu: true,
                precedent: None,
                accepte: true,
            },
            volumes,
            donnees: vec![],
            battement: BATTEMENT.min(self.delais.muet / 5),
        };
        let reponse = self.delais.reponse;
        let mut e = self.lanceur.lancer(mission, tube, tour, reponse).await?;
        match e.lire().await {
            Ok(Nouvelle::Disque) => e.muet = self.delais.muet,
            r => return Err(refus(r)),
        }
        let sur_disque = match e.lire().await {
            Ok(Nouvelle::Cle(c)) => c,
            r => return Err(refus(r)),
        };
        let verrou = |_| Echec::new("R1400", "Ruche est verrouillé");
        let c = self.keyring.copie(ici).await.map_err(verrou)?;
        // Clé renouvelée, sans copie depuis : ce dépôt garde la sienne.
        let courante = source.machine == ici && c.numero == source.numero;
        let enveloppe = match courante && depuis.source.is_none() {
            true => Ok(c.cle),
            false => cle::lire(&sur_disque).map(|(_, cle)| cle).map_err(|_| ()),
        };
        let mot = enveloppe.and_then(|k| cle::deriver(&c.maitre, &k).map_err(|_| ()));
        let mot = mot.map_err(|()| {
            Echec::new(
                "R1728",
                format!(
                    "disque « {} » : la clé de ce dépôt ne s'ouvre pas avec les parts d'aujourd'hui",
                    d.name
                ),
            )
        })?;
        let ouvrir = Ordre::Ouvrir(Ouvrir {
            mot_de_passe: mot.to_string(),
            cle: vec![],
            generation: 0,
            attendu: Some(source.id),
        });
        e.dire(&ouvrir).await?;
        drop(ouvrir);
        match e.lire().await {
            Ok(Nouvelle::Pret(_)) => Ok(e),
            r => Err(refus(r)),
        }
    }

    async fn copies(&self, d: &Depuis, service: &str) -> Result<(Vec<Instantane>, u64), Echec> {
        let mut e = self.relire(d, Usage::Lire, vec![], None).await?;
        lister(&mut e, service).await
    }

    /// Les copies de ces services dans ce dépôt, ouvert une seule fois.
    pub(super) async fn copies_de(
        &self,
        d: &Depuis,
        services: &[String],
    ) -> Result<BTreeMap<String, Vec<Instantane>>, Echec> {
        let mut e = self.relire(d, Usage::Lire, vec![], None).await?;
        let mut tout = BTreeMap::new();
        for s in services {
            tout.insert(s.clone(), lister(&mut e, s).await?.0);
        }
        Ok(tout)
    }

    /// Attend la réponse à un ordre en disant ce qui avance. Arrêté, il laisse au
    /// processus le temps de rendre le verrou du dépôt.
    async fn suivre(
        &self,
        e: &mut Enfant,
        quoi: &str,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Nouvelle, Echec> {
        let mut dit = Instant::now();
        loop {
            let lu = tokio::select! {
                r = e.lire() => r,
                pourquoi = coupure.attendre() => {
                    let _ = e.dire(&Ordre::Arreter).await;
                    let _ = tokio::time::timeout(FIN, e.sortir()).await;
                    return Err(pourquoi);
                }
            };
            match lu {
                Ok(Nouvelle::Avancement(fait, total)) => {
                    if dit.elapsed() >= AVIS && total > 0 {
                        dit = Instant::now();
                        let part = (fait.min(total) as u128 * 100 / total as u128) as u64;
                        let (f, t) = (human(fait), human(total));
                        poste.avis(format!("{quoi} : {part} % ({f} sur {t})")).await;
                    }
                }
                Ok(Nouvelle::Echec(e)) | Err(e) => return Err(e),
                Ok(n) => return Ok(n),
            }
        }
    }

    /// Prépare les volumes neufs, depuis la meilleure copie qui se lit. `avant` :
    /// seulement celles commencées avant cette heure.
    pub(super) async fn preparer(
        &self,
        s: &ServiceSpec,
        r: &Restauration,
        candidats: Vec<Depuis>,
        avant: Option<u64>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Prete, Echec> {
        let service = nom(&r.service);
        let mut alertes = vec![];
        // La meilleure à défaut : quelque chose y manque.
        let mut partielle: Option<Prete> = None;
        let mut derniere: Option<Echec> = None;
        for depuis in candidats {
            let d = &depuis.disque;
            poste
                .avis(format!("lecture du disque « {} »", d.name))
                .await;
            let essai = async {
                let (copies, abimees) = coupure.sous(self.copies(&depuis, &service)).await?;
                let copies = jusque(copies, avant);
                let (copie, complete) = choisir(copies, r.copie.as_deref())?;
                let choisie = Choisie {
                    depuis: depuis.clone(),
                    copie,
                    complete,
                };
                if let Some(p) = &partielle {
                    // Ce qui est prêt ne se refait que pour mieux.
                    if !choisie.copie.complet && p.choisie.copie.complet {
                        return Err(Echec::new("R1728", "la copie est incomplète"));
                    }
                    self.verifier(&choisie, poste, coupure).await?;
                }
                let mut p = self.remplir(s, choisie, poste, coupure).await?;
                if abimees > 0 {
                    p.alertes.push(format!(
                        "disque « {} » : {abimees} copie(s) illisible(s), d'un service ou d'un autre",
                        d.name
                    ));
                }
                Ok(p)
            };
            match essai.await {
                Ok(p) if abimee(&p.revenu) => {
                    let texte = format!(
                        "la copie du disque « {} » est abîmée : il y manque {} fichier(s) ou dossier(s)",
                        d.name, p.revenu.manquants_total
                    );
                    poste.avis(&texte).await;
                    alertes.push(texte);
                    partielle = Some(p);
                    if r.copie.is_some() {
                        break;
                    }
                }
                Ok(mut p) => {
                    p.alertes.splice(0..0, alertes);
                    self.retard(&mut p, &service);
                    return Ok(p);
                }
                Err(e) if definitive(&e) => return Err(e),
                Err(e) => {
                    let texte = format!("disque « {} » : {}", d.name, e.texte);
                    poste.avis(&texte).await;
                    alertes.push(texte);
                    // « Aucune copie ici » ne cache pas une vraie panne.
                    if derniere.as_ref().is_none_or(|a| a.code == "R1726") {
                        derniere = Some(e);
                    }
                }
            }
        }
        match partielle {
            Some(mut p) => {
                p.alertes.splice(0..0, alertes);
                self.retard(&mut p, &service);
                Ok(p)
            }
            None => {
                let e = derniere.unwrap_or_else(|| Echec::new("R1726", "aucune copie"));
                match alertes.len() {
                    0 | 1 => Err(e),
                    _ => Err(Echec::new(&e.code, alertes.join(" ; "))),
                }
            }
        }
    }

    /// Dit si une copie plus récente est ailleurs.
    fn retard(&self, p: &mut Prete, service: &str) {
        let suivi = self.suivis.lire();
        let prise = secondes(p.choisie.copie.date);
        for (d, s) in suivi.get(service).into_iter().flatten() {
            let plus = derniere(s).is_some_and(|c| c.date > prise + RETARD);
            if plus && *d != p.choisie.depuis.disque.name.to_string() {
                p.alertes
                    .push(format!("le disque « {d} » a une copie plus récente"));
            }
        }
    }

    async fn verifier(
        &self,
        c: &Choisie,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<(), Echec> {
        let mut e = coupure
            .sous(self.relire(&c.depuis, Usage::Lire, vec![], None))
            .await?;
        e.dire(&Ordre::Verifier(c.copie.id.to_string())).await?;
        let quoi = format!(
            "contrôle de la copie du disque « {} »",
            c.depuis.disque.name
        );
        match self.suivre(&mut e, &quoi, poste, coupure).await? {
            Nouvelle::Verifiee => Ok(()),
            n => Err(refus(Ok(n))),
        }
    }

    /// Remplit des volumes neufs avec cette copie.
    async fn remplir(
        &self,
        s: &ServiceSpec,
        choisie: Choisie,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Prete, Echec> {
        let service = format!("{}/{}", s.namespace, s.name);
        let export = est_un_export(&choisie.copie, s);
        let mut alertes = vec![];
        let mut volumes: Vec<String> = vec![];
        if export {
            if s.load.is_none() {
                return Err(Echec::new(
                    "R1729",
                    "cette copie est un export, et le service n'a pas de `[load]` pour le recharger",
                ));
            }
            let gardes = s.volumes.iter().filter(|(_, v)| !v.ephemere);
            volumes = gardes.map(|(n, _)| n.to_string()).collect();
            if volumes.is_empty() {
                return Err(Echec::new(
                    "R1729",
                    "ce service n'a aucun volume à garder où recharger l'export",
                ));
            }
        } else {
            for c in &choisie.copie.chemins {
                let v = volume_de(c);
                if volumes.iter().any(|n| n == v) {
                    continue;
                }
                match s.volumes.keys().any(|n| n.as_str() == v) {
                    true => volumes.push(v.to_owned()),
                    false => {
                        let a = format!(
                            "volume `{v}` de la copie : le service ne l'a plus, il est laissé de côté"
                        );
                        if !alertes.contains(&a) {
                            alertes.push(a);
                        }
                    }
                }
            }
            if volumes.is_empty() {
                return Err(Echec::new(
                    "R1726",
                    "aucun volume de cette copie n'est encore dans le service",
                ));
            }
        }
        self.jeter_neufs(&service);
        self.assez_de_place(s, &choisie.copie, export, &volumes)
            .await?;
        let revenu = match export {
            true => Revenu {
                sans_verrou: self
                    .recharger(s, &choisie, &mut alertes, poste, coupure)
                    .await?,
                ..Revenu::default()
            },
            false => {
                alertes.extend(laisses(s, &volumes));
                self.rendre(s, &choisie, &volumes, poste, coupure).await?
            }
        };
        if revenu.sans_verrou {
            alertes.push(format!(
                "disque « {} » plein ou en lecture seule : la copie a été lue sans verrou",
                choisie.depuis.disque.name
            ));
        }
        if !export && est_une_base(s) {
            alertes.push(
                "base de données copiée par ses fichiers : contrôlez-la une fois relancée".into(),
            );
        }
        Ok(Prete {
            choisie,
            revenu,
            volumes,
            alertes,
        })
    }

    /// Dit avant de commencer s'il n'y aura pas assez de place.
    async fn assez_de_place(
        &self,
        s: &ServiceSpec,
        copie: &Instantane,
        export: bool,
        volumes: &[String],
    ) -> Result<(), Echec> {
        // La taille d'un export ne dit pas celle de la base : elle prendra à peu
        // près ce qu'elle prend aujourd'hui.
        let mut taille = copie.octets;
        if export {
            taille = taille.max(self.hote.occupe(s, volumes.to_vec()).await);
        }
        let voulu = taille.saturating_add(taille / 20).saturating_add(MARGE);
        let libre = self.hote.libre()?;
        if voulu > libre {
            return Err(Echec::new(
                "R1727",
                format!(
                    "pas assez de place pour un volume neuf à côté de l'ancien : il faut {}, il reste {}",
                    human(voulu),
                    human(libre)
                ),
            ));
        }
        if let [seul] = volumes
            && !export
        {
            let v = s.volumes.iter().find(|(n, _)| n.as_str() == seul);
            let max = v.and_then(|(_, v)| v.size).map(|m| m.0);
            if let Some(max) = max.filter(|m| copie.octets > *m) {
                return Err(Echec::new(
                    "R1727",
                    format!(
                        "la copie fait {}, et le volume `{seul}` est limité à {}",
                        human(copie.octets),
                        human(max)
                    ),
                ));
            }
        }
        Ok(())
    }

    async fn rendre(
        &self,
        s: &ServiceSpec,
        c: &Choisie,
        volumes: &[String],
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Revenu, Echec> {
        let neufs = coupure.sous(self.hote.neufs(s, volumes.to_vec())).await?;
        let base_uid = neufs.base_uid;
        let ouvert = self.relire(&c.depuis, Usage::Rendre, neufs.dossiers, None);
        let mut e = coupure.sous(ouvert).await?;
        let ordre = Ordre::Rendre {
            id: c.copie.id.to_string(),
            base_uid,
        };
        e.dire(&ordre).await?;
        match self.suivre(&mut e, "restauration", poste, coupure).await? {
            Nouvelle::Rendue(r) => Ok(*r),
            n => Err(refus(Ok(n))),
        }
    }

    /// Recharge un export dans une instance à part, puis l'exporte à nouveau pour
    /// comparer. Vrai s'il a été lu sans verrou.
    async fn recharger(
        &self,
        s: &ServiceSpec,
        c: &Choisie,
        alertes: &mut Vec<String>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<bool, Echec> {
        let load = s.load.as_deref().unwrap_or_default();
        // Tous, même éphémères : l'instance à part les attend.
        let noms = s.volumes.keys().map(ToString::to_string).collect();
        let neufs = coupure.sous(self.hote.neufs(s, noms)).await?;
        poste.avis("démarrage de la base à part, sans réseau").await;
        let banc = coupure.sous(self.hote.a_part(s, neufs)).await?;

        let (lecture, ecriture) = tube()?;
        let ouvert = self.relire(&c.depuis, Usage::Lire, vec![], Some(ecriture));
        let mut enfant = coupure.sous(ouvert).await?;
        let rate = |e: String| Echec::new("R1729", format!("`[load]` : {e}"));
        let (mut entree, mut fin) = banc.charger(load).map_err(rate)?;
        enfant
            .dire(&Ordre::Extraire(c.copie.id.to_string()))
            .await?;
        let mut avant = Controle::new();
        let mut sans_verrou = false;
        let verser = async {
            let mut lecture = tokio::net::unix::pipe::Receiver::from_owned_fd(lecture)?;
            let mut buf = vec![0u8; 64 << 10];
            loop {
                let n = lecture.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                avant.lire(&buf[..n]);
                if entree.ecrire(&buf[..n]).await.is_err() {
                    // La commande est sortie : son code le dira.
                    std::future::pending::<()>().await;
                }
            }
        };
        let copie = async {
            let suivi = self.suivre(&mut enfant, "recharge", poste, coupure);
            let verse = async { verser.await.map_err(|e: io::Error| interne(e)) };
            let (n, ()) = tokio::try_join!(suivi, verse)?;
            match n {
                Nouvelle::Extrait { sans_verrou: sans } => {
                    sans_verrou = sans;
                    Ok(())
                }
                n => Err(refus(Ok(n))),
            }
        };
        let tot = tokio::select! {
            biased;
            r = copie => { r?; None }
            r = &mut fin => Some(r),
        };
        let r = match tot {
            Some(Ok((0, _))) => {
                return Err(rate("la commande a fini sans lire tout l'export".into()));
            }
            Some(r) => r,
            None => {
                // Tout l'export est passé, et c'est bien lui : la commande peut
                // conclure.
                let _ = entree.fermer().await;
                coupure.sous(async { Ok(fin.await) }).await?
            }
        };
        drop(entree);
        match r {
            Ok((0, _)) => {}
            Ok((code, dit)) => {
                return Err(rate(format!("la commande a échoué, code {code}")).avec(dit));
            }
            Err(e) => return Err(rate(e)),
        }
        drop(enfant);

        match s.sauvegarde.as_ref().and_then(|r| r.export.as_ref()) {
            None => alertes.push(
                "base rechargée, mais pas contrôlée : le service n'a plus d'`export` à comparer"
                    .into(),
            ),
            Some(export) => {
                poste
                    .avis("contrôle : nouvel export, comparé à la copie")
                    .await;
                match coupure.sous(exporter(&*banc, export)).await {
                    Ok(apres) if apres == avant.finir() => {
                        poste.avis("contrôle : contenu identique à la copie").await;
                    }
                    Ok(_) => alertes.push(
                        "base rechargée, mais son nouvel export n'est pas identique à la copie : contrôlez-la une fois relancée".into(),
                    ),
                    Err(e) if coupee(&e) => return Err(e),
                    Err(e) => alertes.push(format!(
                        "base rechargée, mais pas contrôlée : {}",
                        e.texte
                    )),
                }
            }
        }
        poste.avis("arrêt de la base à part").await;
        coupure.sous(banc.arreter()).await?;
        Ok(sans_verrou)
    }

    /// Montre ce qui va changer, attend l'accord, puis échange.
    async fn accorder(
        &self,
        s: &ServiceSpec,
        ici: u64,
        p: Prete,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<Value, Echec> {
        let copie = &p.choisie.copie;
        let mut max = NOMS;
        let v = loop {
            let mut v = montrer(copie, max);
            v["proposition"] = json!("restaurer");
            v["service"] = json!(place.service);
            v["disque"] = json!(p.choisie.depuis.disque.name);
            v["complet"] = json!(copie.complet && !abimee(&p.revenu));
            v["fichiers"] = json!(p.revenu.fichiers);
            v["manquants_total"] = json!(p.revenu.manquants_total);
            v["manquants"] = json!(borner(manquants(&p.revenu.manquants), max));
            let miennes = p.alertes.iter().map(|a| json!(court(a)));
            v["avertissements"] = json!(borner(miennes, max));
            if let Some(c) = &p.choisie.complete {
                v["derniere_complete"] =
                    json!({ "copie": c.id.to_string(), "date": secondes(c.date) });
            }
            if v.to_string().len() <= TRAME || max == 0 {
                break v;
            }
            max /= 2;
        };
        self.demander(&v, poste, coupure, place).await?;
        let garde = self
            .echanger(s, ici, &p.volumes, None, poste, coupure)
            .await?;
        Ok(json!({
            "fait": format!("restauré depuis le disque « {} »", p.choisie.depuis.disque.name),
            "arrete": garde.arrete,
            "garde_jours": reprise::GARDE.as_secs() / 86_400,
            "avant": garde.ancien,
        }))
    }

    async fn demander(
        &self,
        v: &Value,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<(), Echec> {
        poste.donner(v).await;
        match tokio::time::timeout(ACCORD, coupure.ecouter(true)).await {
            Ok(None) => {
                place.lancer();
                Ok(())
            }
            Ok(Some(e)) => Err(e),
            Err(_) => Err(Echec::new("R1730", "aucun accord en 24 h")),
        }
    }

    /// `--annuler` : remet les volumes d'avant la dernière restauration.
    async fn revenir(
        &self,
        s: &ServiceSpec,
        ici: u64,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<Value, Echec> {
        let r = Reprise::lire(&self.state.read(), &place.service, ici)?;
        let Some(g) = r.gardes.last() else {
            return Err(Echec::new(
                "R1731",
                "rien à annuler : aucune restauration de ce service depuis 7 jours",
            ));
        };
        let v = json!({
            "proposition": "annuler",
            "service": place.service,
            "date": g.numero,
        });
        self.demander(&v, poste, coupure, place).await?;
        let garde = self
            .echanger(s, ici, &g.volumes, Some(g.numero), poste, coupure)
            .await?;
        Ok(json!({
            "fait": "volume d'avant la restauration remis",
            "arrete": garde.arrete,
            "garde_jours": reprise::GARDE.as_secs() / 86_400,
            "avant": garde.ancien,
        }))
    }

    /// Arrête le service, échange ses volumes, le relance. `depuis` : une garde,
    /// ou les volumes neufs ; dans ce second cas, un service qui ne repart pas
    /// retrouve son volume d'avant.
    pub(super) async fn echanger(
        &self,
        s: &ServiceSpec,
        ici: u64,
        volumes: &[String],
        depuis: Option<u64>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Echangee, Echec> {
        let service = format!("{}/{}", s.namespace, s.name);
        let file = self.file(&format!("service {service}"));
        let _tour = match file.clone().try_lock_owned() {
            Ok(t) => t,
            Err(_) => {
                poste
                    .avis("une copie de ce service est en cours : attente de sa fin")
                    .await;
                let mut arret = coupure.arret.clone();
                tokio::select! {
                    t = file.lock_owned() => t,
                    _ = arret.wait_for(|a| *a) => return Err(interrompue()),
                }
            }
        };
        let mut note = Reprise::lire(&self.state.read(), &service, ici)?;
        let racine = self.hote.racine();
        let lieux = Lieux::new(&racine, &service);
        let mut numero = secondes(SystemTime::now());
        while note.gardes.iter().any(|g| g.numero >= numero) || lieux.garde(numero).exists() {
            numero += 1;
        }
        let rate = |e: String| Echec::new("R1728", format!("échange des volumes : {e}"));
        let prevu = lieux.prevoir(volumes, depuis, numero);
        let mut e = prevu.map_err(|e| rate(e.to_string()))?;

        poste.avis("arrêt du service").await;
        let pause = self.hote.arreter(s).await?;
        self.hote.epoque(s, volumes)?;
        note.echange = Some(e.clone());
        note.ecrire(&self.state, &service).await?;
        if let Err(x) = deplacer(&lieux, &e, true).await {
            self.remettre(&lieux, &e, &mut note, &service).await?;
            return Err(rate(x));
        }
        poste.avis("volumes échangés, le service redémarre").await;
        e.phase = Phase::Essai;
        note.echange = Some(e.clone());
        // Manquée, une coupure ici remettrait l'ancien volume : aussi entier.
        if let Err(x) = note.ecrire(&self.state, &service).await {
            ruche_journal::warn!("{service} : {x}");
        }
        drop(pause);
        let ancien = lieux.garde(numero).exists();
        let mut arret = coupure.arret.clone();
        let etat = tokio::select! {
            r = self.repart(s) => r,
            // Le démarrage suivant finira, avec le volume restauré.
            _ = arret.wait_for(|a| *a) => return Ok(Echangee { arrete: false, ancien }),
        };
        let arrete = match etat {
            Ok(tourne) => !tourne,
            Err(pourquoi) if depuis.is_some() => {
                poste
                    .avis(format!("attention, le service n'est pas prêt : {pourquoi}"))
                    .await;
                false
            }
            Err(pourquoi) => {
                poste
                    .avis(format!("{pourquoi} : l'ancien volume revient"))
                    .await;
                let _pause = self.hote.arreter(s).await.map_err(|x| {
                    // Les deux volumes sont entiers : rien n'est perdu.
                    Echec::new(
                        "R1732",
                        format!("le service ne repart pas ({pourquoi}), et ne s'arrête pas non plus ({}) : le volume restauré reste, `--annuler` remet l'ancien", x.texte),
                    )
                });
                let _pause = match _pause {
                    Ok(p) => p,
                    Err(x) => {
                        note.finir(&e);
                        note.ecrire(&self.state, &service).await?;
                        return Err(x);
                    }
                };
                e.phase = Phase::Echange;
                note.echange = Some(e.clone());
                note.ecrire(&self.state, &service).await?;
                if let Err(x) = self.hote.epoque(s, volumes) {
                    ruche_journal::warn!("{service} : {x}");
                }
                self.remettre(&lieux, &e, &mut note, &service).await?;
                return Err(Echec::new(
                    "R1732",
                    format!("avec le volume restauré, le service ne repart pas : {pourquoi}"),
                ));
            }
        };
        note.finir(&e);
        if let Err(x) = note.ecrire(&self.state, &service).await {
            ruche_journal::warn!("{service} : {x}");
        }
        Ok(Echangee { arrete, ancien })
    }

    /// Remet les volumes d'avant l'échange.
    async fn remettre(
        &self,
        lieux: &Lieux,
        e: &Echange,
        note: &mut Reprise,
        service: &str,
    ) -> Result<(), Echec> {
        deplacer(lieux, e, false).await.map_err(|x| {
            Echec::new(
                "R1728",
                format!(
                    "l'ancien volume n'a pas pu être remis : {x} ; relancez Ruche, il réessaiera"
                ),
            )
        })?;
        note.echange = None;
        note.ecrire(&self.state, service).await
    }

    /// Attend que le service soit prêt. Faux s'il ne doit pas tourner.
    pub(super) async fn repart(&self, s: &ServiceSpec) -> Result<bool, String> {
        let arrete = self.state.read().stopped(&s.namespace, &s.name).is_some();
        if arrete || !self.hote.lance() {
            return Ok(false);
        }
        let max = self.delais.reprise + s.probe_timing.start_period;
        let debut = Instant::now();
        let mut vues = std::collections::BTreeSet::new();
        let mut suite = 0;
        loop {
            match self.hote.prete(&s.namespace, &s.name) {
                Some(_) => suite += 1,
                None => suite = 0,
            }
            // Deux fois de suite : pas seulement au passage.
            if suite >= 2 {
                return Ok(true);
            }
            vues.extend(self.hote.instances(&s.namespace, &s.name));
            if vues.len() >= RELANCES {
                return Err(format!(
                    "il a redémarré {} fois sans être prêt",
                    RELANCES - 1
                ));
            }
            if debut.elapsed() >= max {
                return Err(format!(
                    "il n'est pas prêt après {}",
                    super::service::duree(max)
                ));
            }
            tokio::time::sleep(REGARD).await;
        }
    }

    /// Efface les volumes gardés depuis plus de 7 jours, à cette heure.
    pub async fn balayer_gardes(&self, maintenant: SystemTime) {
        let Ok(_en_cours) = self.entrer().await else {
            return;
        };
        if let Ok(ici) = self.ici_id() {
            let occupes = |n: &str| self.reprises.contient(n);
            reprise::balayer(&self.state, &self.hote.racine(), ici, maintenant, occupes).await;
        }
    }

    /// Où en sont les copies de chaque service qui en a, ou devrait en avoir.
    pub fn tableau(&self) -> Vec<Value> {
        let suivi = self.suivis.lire();
        let state = self.state.read();
        let ici = self.ici_id().map(|i| nom_machine(&state, i));
        let seule = !self.state.en_cluster();
        let local = |d: &str| {
            let d = disques(&state).find(|x| x.name.as_str() == d);
            d.is_none_or(|d| {
                let Lieu::Vm { machine, .. } = &d.lieu;
                seule || ici.as_ref().is_ok_and(|i| machine.as_str() == i)
            })
        };
        let mut lignes = vec![];
        if let Some(copies) = suivi.get(super::machine::MACHINE) {
            let voulus = copies.keys().cloned().collect();
            lignes.push(ligne(super::machine::MACHINE, voulus, copies, &local));
        }
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            let nom = format!("{}/{}", s.namespace, s.name);
            let vide = BTreeMap::new();
            let copies = suivi.get(&nom).unwrap_or(&vide);
            let voulus: Vec<String> = match destinations(&state, s) {
                Ok(d) => d.into_iter().map(|(n, _)| n.to_string()).collect(),
                Err(_) => vec![],
            };
            if voulus.is_empty() && copies.is_empty() && s.genre() == Genre::Stateless {
                continue;
            }
            let mut l = ligne(&nom, voulus, copies, &local);
            l["sans_copie"] = json!(sans_copie(&state, s));
            l["restaurable"] = json!(gardee(&state, &nom, self.ici_id().ok()));
            lignes.push(l);
        }
        lignes
    }

    /// Les copies d'un service, disque par disque.
    pub async fn lister(&self, k: &ObjectKey) -> Vec<Value> {
        let service = nom(k);
        let r = Restauration {
            service: k.clone(),
            copie: None,
            depuis: None,
            annuler: false,
        };
        let disques = self.service(k).and_then(|s| self.candidats(&s, &r));
        let disques = match disques {
            Ok(d) => d,
            Err(e) => return vec![refusee(&e)],
        };
        let mut lus = vec![];
        for d in disques {
            let depuis = Depuis {
                disque: d.clone(),
                source: None,
            };
            let mut v = match self.copies(&depuis, &service).await {
                Ok((copies, abimees)) => json!({
                    "copies": copies.iter().rev().map(|i| montrer(i, 0)).collect::<Vec<_>>(),
                    "abimees": abimees,
                }),
                Err(e) => refusee(&e),
            };
            v["disque"] = json!(d.name);
            lus.push(v);
        }
        lus
    }
}

/// Les copies d'un service, de la plus ancienne à la plus récente, et combien ne se
/// lisent pas, tous services confondus.
pub(super) async fn lister(e: &mut Enfant, service: &str) -> Result<(Vec<Instantane>, u64), Echec> {
    e.dire(&Ordre::Lister(service.to_owned())).await?;
    let mut copies = vec![];
    loop {
        match e.lire().await {
            Ok(Nouvelle::Copie(i)) => copies.push(*i),
            Ok(Nouvelle::Liste(abimees)) => return Ok((copies, abimees)),
            r => return Err(refus(r)),
        }
    }
}

/// Les copies commencées avant cette heure ; toutes sans elle.
pub(super) fn jusque(mut copies: Vec<Instantane>, avant: Option<u64>) -> Vec<Instantane> {
    copies.retain(|i| avant.is_none_or(|a| secondes(i.date) < a));
    copies
}

/// Ce qu'un échange a donné.
pub(super) struct Echangee {
    /// Le service ne tourne pas : quelqu'un l'a arrêté.
    arrete: bool,
    /// Il y avait un volume avant, et il est gardé.
    ancien: bool,
}

async fn deplacer(lieux: &Lieux, e: &Echange, avant: bool) -> Result<(), String> {
    let (l, e) = (lieux.clone(), e.clone());
    let fait = tokio::task::spawn_blocking(move || match avant {
        true => l.echanger(&e),
        false => l.defaire(&e),
    });
    let fait = fait.await.map_err(|x| x.to_string())?;
    fait.map_err(|x| x.to_string())
}

/// Exporte la base à part, et rend l'empreinte de ce qu'elle écrit.
async fn exporter(banc: &dyn super::banc::Banc, commande: &[String]) -> Result<Vec<u8>, Echec> {
    let rate = |e: String| Echec::new("R1729", format!("nouvel export : {e}"));
    let (lecture, ecriture) = tube()?;
    let fin = banc.exporter(commande, ecriture).map_err(rate)?;
    let lire = async {
        let mut c = Controle::new();
        let mut lecture = tokio::net::unix::pipe::Receiver::from_owned_fd(lecture)?;
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match lecture.read(&mut buf).await? {
                0 => return Ok::<_, io::Error>(c.finir()),
                n => c.lire(&buf[..n]),
            }
        }
    };
    let (lu, fin) = tokio::join!(lire, fin);
    match fin.map_err(rate)? {
        (0, _) => lu.map_err(|e| rate(e.to_string())),
        (code, _) => Err(rate(format!("code {code}"))),
    }
}

/// Heure de la dernière restauration qui s'annule encore.
fn gardee(state: &Store, service: &str, ici: Option<u64>) -> Option<u64> {
    let r = Reprise::lire(state, service, ici?).ok()?;
    r.gardes.last().map(|g| g.numero)
}

fn ligne(
    service: &str,
    mut voulus: Vec<String>,
    copies: &BTreeMap<String, Suivi>,
    local: &impl Fn(&str) -> bool,
) -> Value {
    for d in copies.keys() {
        if !voulus.contains(d) {
            voulus.push(d.clone());
        }
    }
    let copies: Vec<Value> = voulus
        .iter()
        .map(|d| {
            let mut v = json!({ "disque": d, "local": local(d) });
            let Some(s) = copies.get(d) else {
                v["etat"] = json!("jamais");
                return v;
            };
            let (etat, raison) = match &s.essai {
                Essai::EnCours(_) => ("en-cours", None),
                Essai::Faite(c) if s.bonne.as_ref() == Some(c) => ("bonne", None),
                Essai::Faite(_) => ("incomplete", None),
                Essai::Manquee(_, e) => ("manquee", Some(e.to_string())),
            };
            v["etat"] = json!(etat);
            v["raison"] = json!(raison);
            let c = derniere(s);
            v["date"] = json!(c.map(|c| c.date));
            v["octets"] = json!(c.map(|c| c.octets));
            v["bonne"] = json!(s.bonne.as_ref().map(|c| c.date));
            v
        })
        .collect();
    json!({ "service": service, "copies": copies })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_disks_come_last() {
        let h = 3600;
        let r = |v: Vec<(&'static str, Option<u64>)>| ranger(v);
        assert_eq!(
            r(vec![("a", Some(100 * h)), ("b", Some(101 * h))]),
            ["a", "b"]
        );
        let v = vec![
            ("a", Some(50 * h)),
            ("b", None),
            ("c", Some(101 * h)),
            ("d", Some(60 * h)),
        ];
        assert_eq!(r(v), ["c", "d", "a", "b"]);
        assert_eq!(r(vec![("a", None), ("b", None)]), ["a", "b"]);
    }

    /// `pg_dump` change ces mots à chaque fois : la même base serait dite
    /// différente. Découpé n'importe où, le résultat est le même.
    #[test]
    fn dumps_are_compared_without_their_random_lines() {
        let de = |t: &str, pas: usize| {
            let mut c = Controle::new();
            t.as_bytes().chunks(pas).for_each(|b| c.lire(b));
            c.finir()
        };
        let a = "\\restrict abc\nSET x;\n\nCOPY t;\n1\t\\N\n\\.\n\\unrestrict abc\n-- Dump completed on 1\nfin";
        let b = a.replace("abc", "zyx").replace("on 1", "on 22");
        let voulu = de("SET x;\n\nCOPY t;\n1\t\\N\n\\.\nfin", 1);
        for pas in [1, 3, 7, 1000] {
            assert_eq!(de(a, pas), voulu, "{pas}");
            assert_eq!(de(&b, pas), voulu, "{pas}");
        }
        assert_ne!(de(&a.replace("1\t", "2\t"), 5), voulu);
        assert_ne!(de("a\\restrict b\n", 5), de("a\n", 5));
        assert_ne!(de("fin\\", 5), de("fin", 5));
        assert_ne!(de("\\restr", 5), de("", 5));
    }
}
