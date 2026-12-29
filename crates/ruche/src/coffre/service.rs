//! Copie d'un service, ou de l'état de Ruche, vers ses disques, côté démon.
//!
//! Le démon ne touche jamais au disque de sauvegarde : débranché en pleine
//! écriture, il figerait l'API. Tout passe par `ruche __coffre`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use ruche_api::{Live, Porteur, Restauration, Sauvegardes};
use ruche_coffre::{Instantane, Jeton};
use ruche_config::{DisqueSpec, Genre, Kind, Lieu, Object, ObjectKey, ServiceSpec, UsageDisque};
use ruche_core::{Name, NamespacePath};
use ruche_runtime::coffre::Enclos;
use ruche_state::{Command, Registre, StateNode, Store};
use rustix::event::{PollFd, PollFlags, poll};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::watch;

use super::Echec;
use super::cle::{self, Acces};
use super::etat::{Suivis, interrompue, secondes};
use super::horaire::{Dus, Pourquoi};
use super::hote::{Export, Garde, Hote};
use super::jetons::Jetons;
use super::loin::{Porte, Porteur as PorteurLoin, Route};
use super::machine::{Ici, MACHINE, Moi};
use super::nfs::Distant;
use super::processus::{
    But, Copier, Disque, Mission, Nouvelle, Ordre, Ouvrir, Tenir, Usage, decoder, longueur,
    passer_prise, trame,
};
use super::serveur::BLOB_GENERATION;
use crate::keyring::Keyring;

/// Temps laissé au processus pour sortir après sa réponse.
const SORTIE: Duration = Duration::from_secs(5);
/// Fin de sa sortie d'erreur lue s'il meurt.
const DERNIERS_MOTS: u64 = 8 << 10;
/// Rythme auquel on vérifie qu'un service arrêté pour sa copie le reste.
const REGARD: Duration = Duration::from_secs(1);
const BASE_EN_MARCHE: &str = "base de données copiée pendant qu'elle écrivait : ces fichiers ne se relisent pas toujours ; donnez `export` dans `[sauvegarde]`, ou `arret = true`";
/// Numéro de génération des copies ; absent : 0.
/// Images qui sont des bases de données : leurs fichiers, copiés pendant
/// qu'elles écrivent, ne se relisent pas toujours.
const BASES: [&str; 6] = [
    "postgres",
    "postgresql",
    "postgis",
    "pgvector",
    "mysql",
    "mariadb",
];

/// Combien de temps une copie peut attendre. Une copie bloquée retient son
/// disque, et les services suivants avec.
#[derive(Debug, Clone)]
pub struct Delais {
    /// Première réponse d'un disque, une fois son tour venu.
    pub reponse: Duration,
    /// Tout ce qu'une autre machine peut faire attendre, avant d'ouvrir ou de répondre à
    /// une demande, même si elle dit qu'elle travaille.
    pub accueil: Duration,
    /// Disque qui n'avance plus, de l'ouverture du dépôt à sa clôture.
    pub muet: Duration,
    /// Le même, quand le service est arrêté le temps de sa copie.
    pub muet_arret: Duration,
    /// Tout ce qu'un service reste arrêté pour ses copies, tous disques ensemble, même si le disque avance :
    /// rien d'autre ne borne un volume figé, ou trop gros.
    pub arret: Duration,
    /// Un export, du début à la fin.
    pub export: Duration,
    /// Ce qui tient encore la sortie d'un export après sa commande.
    pub reste: Duration,
    /// Un service qui redémarre sur ses volumes restaurés, en plus de la grâce de
    /// sa sonde.
    pub reprise: Duration,
    /// Entre deux regards, pendant ce temps.
    pub regard: Duration,
    /// Entre deux ménages d'un disque.
    pub menage: Duration,
    /// Calme voulu avant d'en commencer un.
    pub menage_apres: Duration,
    /// Visite d'une autre machine où plus un octet ne passe. Elle revient quand elle veut.
    pub oisive: Duration,
    /// Attente avant de reprendre la suite d'une restauration ; elle double à chaque échec.
    pub suite: Duration,
    /// Attente de sa fin, avant de toucher à ses volumes.
    pub suite_fin: Duration,
    /// Passé ce temps, un ménage ne récrit plus rien ; au triple, il s'arrête.
    pub menage_temps: Duration,
    /// Octets par seconde lus la nuit sur un disque, au plus.
    pub relecture_debit: u64,
    /// Temps passé d'affilée sur un dépôt, avant de regarder les autres.
    pub relecture_temps: Duration,
    /// Octets lus, puis remis, par nuit dans un dépôt à réparer : ici, et ailleurs.
    pub soin: (u64, u64),
    /// Ce qu'une autre machine peut faire attendre par jour à la relecture de ses copies.
    pub visite: Duration,
    /// Un essai de restauration, du début à la fin.
    pub essai: Duration,
}

impl Default for Delais {
    fn default() -> Self {
        Delais {
            reponse: Duration::from_secs(60),
            accueil: Duration::from_secs(30 * 60),
            muet: Duration::from_secs(10 * 60),
            muet_arret: Duration::from_secs(2 * 60),
            arret: Duration::from_secs(3600),
            export: Duration::from_secs(6 * 3600),
            reste: Duration::from_secs(30),
            reprise: Duration::from_secs(5 * 60),
            regard: Duration::from_millis(500),
            // Moins d'un jour : une copie quotidienne n'a pas toujours la même heure.
            menage: Duration::from_secs(20 * 3600),
            menage_apres: Duration::from_secs(30),
            menage_temps: Duration::from_secs(30 * 60),
            relecture_debit: 32 << 20,
            relecture_temps: Duration::from_secs(3 * 3600),
            soin: (4 << 30, 256 << 20),
            visite: Duration::from_secs(3600),
            essai: Duration::from_secs(24 * 3600),
            oisive: Duration::from_secs(30 * 60),
            suite: Duration::from_secs(30),
            suite_fin: Duration::from_secs(60),
        }
    }
}

/// Entre deux signes de vie du processus, au plus.
pub(super) const BATTEMENT: Duration = Duration::from_secs(5);

/// Ce que Ruche sait d'un disque de sauvegarde.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fiche {
    /// Machine et numéro du dernier dépôt écrit.
    pub(super) machine: u64,
    pub(super) numero: u64,
    /// Son identité.
    pub(super) id: Option<String>,
    /// Quelqu'un a confirmé le dossier (`ruche disque accepter`).
    pub(super) accepte: bool,
}

/// Où sont rangées ces fiches.
const FICHES: &str = "coffre/disque/";

fn blob_disque(nom: &Name) -> String {
    format!("{FICHES}{nom}")
}

/// Fiche d'une machine qui n'a pas ce disque : chacune y a son dépôt.
fn blob_loin(nom: &Name, machine: u64) -> String {
    format!("{FICHES}{nom}/{machine}")
}

impl Fiche {
    /// Celle de la machine qui a ce disque ; si toutes l'ont, celle de `de`.
    pub(super) fn lire(state: &Store, d: &DisqueSpec, de: u64) -> Fiche {
        match d.lieu.machine() {
            Some(_) => Fiche::sous(state, &blob_disque(&d.name)),
            None => Fiche::de(state, d, de),
        }
    }

    /// Celle de la machine `de` sur ce disque, où qu'il soit.
    pub(super) fn de(state: &Store, d: &DisqueSpec, de: u64) -> Fiche {
        Fiche::sous(state, &Fiche::cle(state, d, de))
    }

    fn sous(state: &Store, cle: &str) -> Fiche {
        serde_json::from_slice(state.blob(cle).unwrap_or_default()).unwrap_or_default()
    }

    fn cle(state: &Store, d: &DisqueSpec, de: u64) -> String {
        // Toutes les machines y ont leur dépôt, et le cluster peut s'agrandir.
        let Some(machine) = d.lieu.machine() else {
            return blob_loin(&d.name, de);
        };
        let r = Registre::lire(state).filter(|r| r.machines.len() > 1);
        // Seule, une machine a tous les disques.
        match r.and_then(|r| Some(r.numero(de)?.nom.as_str() == machine.as_str())) {
            Some(false) => blob_loin(&d.name, de),
            _ => blob_disque(&d.name),
        }
    }

    fn ecriture(&self, key: String) -> Command {
        Command::PutBlob {
            key,
            value: serde_json::to_vec(self).expect("sérialisation sans échec"),
        }
    }
}

/// Qui fait la copie.
#[derive(Debug)]
pub enum Lanceur {
    /// `ruche __coffre`, enfermé.
    Processus {
        /// Ce programme.
        programme: PathBuf,
        /// Cgroup parent ; `None` : aucun cgroup à elle.
        cgroup: Option<PathBuf>,
    },
    /// Un fil de ce programme : la même copie, sans l'enfermement.
    #[cfg(test)]
    Fil,
}

/// Ce qu'une copie contient.
#[derive(Clone, Copy)]
enum Quoi<'a> {
    Service(&'a ServiceSpec),
    /// L'état de Ruche.
    Etat,
}

/// Copie demandée, vers un disque.
struct Demande<'a> {
    disque: &'a DisqueSpec,
    /// Cette machine : numéro et nom.
    ici: u64,
    machine: String,
    /// Silence toléré de ce disque.
    muet: Duration,
}

/// Résultat d'une copie sur un disque.
#[derive(Debug, Clone)]
pub struct Fait {
    /// `projet/service`, ou [`MACHINE`].
    pub service: String,
    /// Disque.
    pub disque: String,
    /// Copie, ou raison.
    pub resultat: Result<Instantane, Echec>,
    /// Bon à savoir, sans que la copie en vaille moins.
    pub infos: Vec<String>,
}

/// Une copie en cours, tant qu'on la garde.
pub(super) struct Occupe(
    Arc<AtomicUsize>,
    #[allow(dead_code)] Option<super::essai::Appel>,
);

impl Drop for Occupe {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Les copies de cette machine.
pub struct Coffre {
    pub(super) state: Arc<StateNode>,
    pub(super) keyring: Arc<Keyring>,
    pub(super) ici: Arc<Ici>,
    pub(super) hote: Box<dyn Hote>,
    pub(super) lanceur: Lanceur,
    pub(super) delais: Delais,
    /// Une copie à la fois par service et par disque.
    files: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) suivis: Suivis,
    /// Vrai quand Ruche s'arrête.
    pub(super) arret: watch::Sender<bool>,
    /// Prise en lecture par chaque copie.
    en_cours: tokio::sync::RwLock<()>,
    /// Restaurations en cours.
    pub(super) reprises: super::restaurer::EnCours,
    /// Volumes échangés et gardés.
    pub(super) notes: super::reprise::Notes,
    /// Ce qui arrive encore dans des volumes restaurés.
    pub(super) restes: super::reste::Restes,
    /// Passages, et ceux à venir.
    pub(super) horaires: super::horaire::Horaires,
    /// Ménage des vieilles copies.
    pub(super) menages: super::menage::Menages,
    /// Essais de restauration.
    pub(super) essais: super::essai::Essais,
    /// Relecture de nuit.
    pub(super) relectures: super::relecture::Relectures,
    /// Processus lancés, pour reconnaître les verrous des morts.
    pub(super) jetons: Arc<Jetons>,
    /// Ce coffre, pour ce qui continue après la réponse.
    pub(super) moi: Weak<Coffre>,
    /// Chemin vers les autres machines, une fois le démon démarré.
    pub(super) route: OnceLock<Weak<dyn Route>>,
    /// Ce que les autres font sur les disques d'ici.
    pub(super) visites: super::recevoir::Visites,
    /// Copies et passages en cours.
    pub(super) copies: Arc<AtomicUsize>,
    /// Visites d'autres machines. Elles n'arrêtent que la relecture de leurs copies.
    recues: Arc<AtomicUsize>,
    /// Débit vers chaque autre machine.
    debits: Mutex<BTreeMap<u64, Arc<super::debit::Debit>>>,
}

impl std::fmt::Debug for Coffre {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Coffre").finish_non_exhaustive()
    }
}

impl Coffre {
    /// Prêt à copier ; rien ne tourne avant.
    pub fn new(
        state: Arc<StateNode>,
        keyring: Arc<Keyring>,
        ici: Ici,
        hote: Box<dyn Hote>,
        lanceur: Lanceur,
        delais: Delais,
    ) -> Arc<Self> {
        Arc::new_cyclic(|moi| Coffre {
            state,
            keyring,
            suivis: Suivis::ouvrir(ici.local.clone()),
            notes: super::reprise::Notes::new(ici.local.clone()),
            menages: super::menage::Menages::ouvrir(ici.local.clone()),
            essais: super::essai::Essais::ouvrir(ici.local.clone()),
            relectures: super::relecture::Relectures::ouvrir(ici.local.clone()),
            jetons: Jetons::ouvrir(&ici.local),
            moi: moi.clone(),
            ici: Arc::new(ici),
            hote,
            lanceur,
            delais,
            files: Mutex::default(),
            arret: watch::Sender::new(false),
            en_cours: tokio::sync::RwLock::default(),
            reprises: super::restaurer::EnCours::default(),
            restes: super::reste::Restes::default(),
            horaires: super::horaire::Horaires::default(),
            route: OnceLock::new(),
            visites: super::recevoir::Visites::default(),
            copies: Arc::default(),
            recues: Arc::default(),
            debits: Mutex::default(),
        })
    }

    /// Suivi des copies.
    #[cfg(test)]
    pub fn suivis(&self) -> &Suivis {
        &self.suivis
    }

    /// Arrête les copies en cours et attend leur fin.
    pub async fn arreter(&self) {
        self.arret.send_replace(true);
        let _ = self.en_cours.write().await;
    }

    /// Compte une copie de plus, pour ce qui doit en attendre la fin.
    pub(super) fn occuper(&self) -> Occupe {
        self.copies.fetch_add(1, Ordering::SeqCst);
        // Un essai de restauration attendra.
        Occupe(self.copies.clone(), Some(self.essais.appeler()))
    }

    /// Compte une visite d'une autre machine. Un essai continue : elle pourrait rester
    /// des jours.
    pub(super) fn recevoir(&self) -> Occupe {
        self.recues.fetch_add(1, Ordering::SeqCst);
        Occupe(self.recues.clone(), None)
    }

    /// Vrai si cette machine copie ou restaure.
    pub(super) fn occupee(&self) -> bool {
        !self.reprises.aucune() || self.copies.load(Ordering::SeqCst) > 0
    }

    /// Ce qu'un arrêt de Ruche couperait : `copie` ou `restauration`.
    pub fn occupation(&self) -> Option<&'static str> {
        if !self.reprises.aucune() {
            return Some("restauration");
        }
        let copies = [&self.copies, &self.recues];
        let une = copies.iter().any(|c| c.load(Ordering::SeqCst) > 0);
        une.then_some("copie")
    }

    /// Copie un service vers chacun de ses disques. L'échec de l'un n'arrête
    /// pas les autres. L'erreur : rien n'a pu être essayé.
    pub async fn copier(&self, service: &ObjectKey) -> Result<Vec<Fait>, Echec> {
        let r = self.copier_vers(service, |_| true).await;
        // Une copie faite à la main n'est plus à réessayer.
        self.horaires.revoir.notify_one();
        r
    }

    /// De même, vers ceux de ses disques que `garder` retient.
    async fn copier_vers(
        &self,
        service: &ObjectKey,
        garder: impl Fn(&str) -> bool,
    ) -> Result<Vec<Fait>, Echec> {
        let _en_cours = self.entrer().await?;
        let _occupe = self.occuper();
        let nom = format!("{}/{}", service.namespace, service.name);
        if nom == MACHINE {
            return Err(rien(format!(
                "`{nom}` est le nom des copies de l'état de Ruche : renommez ce service pour le copier"
            )));
        }
        let _tour = self.file(&format!("service {nom}")).lock_owned().await;
        let (spec, mut disques) = {
            let state = self.state.read();
            self.suivis.garder(|s| existe(&state, s));
            let Some(Object::Service(s)) = state.get(service).map(|v| &v.value) else {
                return Err(rien(format!("aucun service `{nom}`")));
            };
            self.d_ici(&state, s)?;
            let porteur = Porteur::de(&state, &self.state.placement(&state), s);
            (s.clone(), destinations(&state, &porteur, s)?)
        };
        disques.retain(|(n, _)| garder(n.as_str()));
        self.sans_suspens(&spec).await?;
        Ok(self.essayer(Quoi::Service(&spec), &nom, disques).await)
    }

    /// Copie l'état de Ruche vers chaque disque de sauvegarde de cette machine.
    #[cfg(test)]
    pub async fn copier_etat(&self) -> Result<Vec<Fait>, Echec> {
        self.copier_etat_vers(|_| true).await
    }

    /// De même, vers ceux de ces disques que `garder` retient.
    async fn copier_etat_vers(&self, garder: impl Fn(&str) -> bool) -> Result<Vec<Fait>, Echec> {
        let _en_cours = self.entrer().await?;
        let _occupe = self.occuper();
        let _tour = self.file("etat").lock_owned().await;
        if self.state.est_temoin() {
            return Err(rien(
                "cette machine est témoin, elle n'ouvre aucun secret : l'état se copie depuis une machine de confiance",
            ));
        }
        let mut disques = self.disques_a_nous();
        disques.retain(|(n, _)| garder(n.as_str()));
        if disques.is_empty() {
            return Err(rien("aucun disque de sauvegarde pour cette machine"));
        }
        Ok(self.essayer(Quoi::Etat, MACHINE, disques).await)
    }

    /// Vrai si l'état a un disque où aller, et si cette machine peut l'ouvrir.
    pub fn etat_a_copier(&self) -> bool {
        !self.state.est_temoin() && !self.disques_a_nous().is_empty()
    }

    /// Copie l'état de Ruche, ces services dans cet ordre, puis l'état encore
    /// s'il a changé : remonté, il connaît alors tout ce que les services copiés
    /// connaissaient, et tous les disques où ils sont.
    pub async fn tout(&self, services: &[ObjectKey]) -> Vec<Value> {
        let faits = self.enchainer(services, None, &mut |_| {}).await;
        self.horaires.revoir.notify_one();
        faits
    }

    /// [`Coffre::tout`], ou seulement ce que l'horaire demande : chaque service vers ses
    /// disques dus, et l'état vers tous ceux-là. `fini` reçoit ce qui n'est plus à faire,
    /// après chaque service : un arrêt ne coupe que la suite.
    pub(super) async fn enchainer(
        &self,
        services: &[ObjectKey],
        dus: Option<(&Dus, Pourquoi)>,
        fini: &mut (dyn FnMut(&Dus) + Send),
    ) -> Vec<Value> {
        let _un_seul = self.horaires.passage.lock().await;
        // D'un service à l'autre aussi.
        let _occupe = self.occuper();
        let (dus, pourquoi) = dus.unzip();
        let encore = pourquoi == Some(Pourquoi::Encore);
        let pour_l_etat = dus.map(|d| self.vers_l_etat(d));
        let avec_etat = pour_l_etat.as_ref().is_none_or(|d| !d.is_empty());
        let garder = |d: &str| pour_l_etat.as_ref().is_none_or(|v| v.contains(d));
        let avant = self.marque();
        let mut etat = Ok(vec![]);
        if avec_etat {
            etat = self.copier_etat_vers(garder).await;
        }
        let mut faits = Vec::new();
        for s in services {
            let nom = super::reprise::nom(s);
            let voulus = dus.map(|d| d.get(&nom));
            let garder = |d: &str| {
                voulus.is_none_or(|v| v.is_some_and(|v| v.contains_key(d)))
                    // Quelqu'un a pu la faire entre-temps.
                    && (!encore || self.suivis.ratee(&nom, d).is_some())
            };
            let r = self.copier_vers(s, garder).await;
            if let Some(Some(disques)) = voulus {
                let arret = *self.arret.borrow();
                if let (Err(e), false) = (&r, arret) {
                    ruche_journal::warn!("{nom} : pas copié : {e}");
                    self.manquer(&nom, disques.keys(), e);
                }
                // Pendant un arrêt, un échec peut venir de lui : seul ce qui est copié l'est.
                let copie = |d: &String| {
                    let faits = r.as_deref().unwrap_or_default();
                    faits.iter().any(|f| f.disque == *d && f.resultat.is_ok())
                };
                let mut siens = disques.clone();
                siens.retain(|d, _| !arret || copie(d));
                fini(&Dus::from([(nom.clone(), siens)]));
            }
            faits.extend(en_json(r, &nom));
        }
        if avec_etat && self.marque() != avant {
            etat = self.copier_etat_vers(garder).await;
        }
        let mut tous = en_json(etat, MACHINE);
        tous.append(&mut faits);
        tous
    }

    /// Change avec tout ce qu'une copie de l'état reprendrait : objets, certificats,
    /// seconds facteurs, clés… Avec les fiches des disques aussi : une copie n'en écrit
    /// une qu'à sa première fois dans un dépôt.
    fn marque(&self) -> [u8; 32] {
        let ici = self.state.vue().map_or(0, |v| v.id);
        let state = self.state.read();
        state.marque(|k| crate::keyring::hors_copie(k, ici))
    }

    /// Disques où cette machine copie : ceux qu'elle a, et ceux d'autres machines que ses
    /// services nomment. L'état de Ruche suit ses services.
    pub(super) fn disques_a_nous(&self) -> Vec<(Name, Option<DisqueSpec>)> {
        let mut siens = self.disques_ici();
        let state = self.state.read();
        let placement = self.state.placement(&state);
        let mut loin: BTreeMap<Name, DisqueSpec> = BTreeMap::new();
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            if s.sauvegarde.is_none() || !placement.lance(&state, s) {
                continue;
            }
            let vers = destinations(&state, &Porteur::de(&state, &placement, s), s);
            let vers = vers.unwrap_or_default().into_iter();
            loin.extend(vers.filter_map(|(n, d)| Some((n, d?))));
        }
        loin.retain(|n, _| !siens.iter().any(|(s, _)| s == n));
        siens.extend(loin.into_iter().map(|(n, d)| (n, Some(d))));
        siens
    }

    /// Disques de sauvegarde branchés sur cette machine.
    pub(super) fn disques_ici(&self) -> Vec<(Name, Option<DisqueSpec>)> {
        let Ok(vue) = self.state.vue() else {
            return vec![];
        };
        let seule = !self.state.en_cluster();
        let state = self.state.read();
        let machine = nom_machine(&state, vue.id);
        let ici = disques(&state).filter(|d| seule || d.lieu.joint_de(&machine));
        ici.map(|d| (d.name.clone(), Some(d.clone()))).collect()
    }

    /// Noms des disques où cette machine copie.
    pub(super) fn noms_ici(&self) -> BTreeSet<String> {
        let siens = self.disques_a_nous().into_iter();
        siens.map(|(nom, _)| nom.to_string()).collect()
    }

    /// Compte une copie de plus, sauf si Ruche s'arrête.
    pub(super) async fn entrer(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>, Echec> {
        let garde = self.en_cours.read().await;
        match *self.arret.borrow() {
            true => Err(interrompue()),
            false => Ok(garde),
        }
    }

    async fn essayer(
        &self,
        quoi: Quoi<'_>,
        nom: &str,
        disques: Vec<(Name, Option<DisqueSpec>)>,
    ) -> Vec<Fait> {
        let mut faits = Vec::new();
        // Pour tous ses disques ensemble : un service arrêté le reste cela au plus.
        let mut pause = self.delais.arret;
        for (nom_disque, d) in disques {
            let mut infos = Vec::new();
            let resultat = match d {
                None => Err(Echec::new(
                    "R1720",
                    format!("disque « {nom_disque} » : il n'est plus déclaré"),
                )
                .fixe(true)),
                Some(d) => {
                    self.suivis.commence(nom, nom_disque.as_str());
                    let r = tokio::select! {
                        r = self.vers(quoi, &d, &mut infos, &mut pause) => r,
                        () = self.coupee(quoi) => Err(interrompue()),
                    };
                    match &r {
                        Ok(_) => ruche_journal::info!("{nom} : copié sur « {nom_disque} »"),
                        // Sans son détail, qui peut contenir des données.
                        Err(e) => {
                            ruche_journal::warn!("{nom} : pas copié sur « {nom_disque} » : {e}");
                        }
                    }
                    r
                }
            };
            self.suivis.finit(nom, nom_disque.as_str(), &resultat);
            match &resultat {
                Ok(_) => self.demander_menage(&nom_disque, false),
                Err(e) if e.plein => self.demander_menage(&nom_disque, true),
                Err(_) => {}
            }
            faits.push(Fait {
                service: nom.to_owned(),
                disque: nom_disque.to_string(),
                resultat,
                infos,
            });
        }
        faits
    }

    /// Services à copier, les bases de données d'abord : ce qui en dépend est
    /// alors toujours plus récent que ce qu'elles contiennent. Ceux de cette machine :
    /// chacune copie les siens. `projet` : ceux de ce projet.
    pub fn a_copier(&self, projet: Option<&NamespacePath>) -> Vec<ObjectKey> {
        let state = self.state.read();
        let placement = self.state.placement(&state);
        let copie = |s: &ServiceSpec| {
            placement.lance(&state, s)
                && destinations(&state, &Porteur::de(&state, &placement, s), s).is_ok()
        };
        let mut specs: Vec<&ServiceSpec> = state
            .list(Kind::Service, projet)
            .into_iter()
            .filter_map(|v| match &v.value {
                Object::Service(s) if copie(s) => Some(s),
                _ => None,
            })
            .collect();
        specs.sort_by_key(|s| {
            let base = super::serveur::suite::d_abord(s);
            (s.namespace.to_string(), !base, s.name.to_string())
        });
        specs.into_iter().map(cle_objet).collect()
    }

    /// Reconnaît un disque neuf, ou le dossier où il est monté : la prochaine
    /// copie y créera son dépôt. S'il est sur cette machine, les autres peuvent y copier à
    /// partir de là, dans le dossier et avec la part rendus ; `systeme` : ce dossier est
    /// aujourd'hui sur le disque du système. Rien si ce disque n'est pas déclaré.
    pub async fn accepter(&self, nom: &Name) -> Result<Option<Value>, Echec> {
        let lu = {
            let state = self.state.read();
            disque(&state, nom)
        };
        let Some(d) = lu else {
            return Ok(None);
        };
        let ici = {
            let state = self.state.read();
            matches!(self.voisine(&state, &d), Ok(None))
        };
        let dit = match ici {
            true => self.confirmer(&d).await?,
            false => json!({ "loin": true }),
        };
        // Un témoin n'écrit rien pour les autres.
        if self.state.est_temoin() {
            return Ok(Some(dit));
        }
        let fiche = |accepte| Fiche {
            accepte,
            ..Fiche::default()
        };
        // Chaque machine a sa fiche : le disque est neuf pour toutes.
        let mut fiches: BTreeMap<String, Fiche> = {
            let state = self.state.read();
            let r = Registre::lire(&state);
            let machines = r.iter().flat_map(|r| &r.machines);
            let machines = machines.filter(|m| m.role == ruche_lien::Role::Confiance);
            let cles = machines.map(|m| Fiche::cle(&state, &d, m.id));
            cles.map(|c| (c, fiche(true))).collect()
        };
        // La fiche de la machine du disque ne laisse écrire sur le disque du système que
        // si le dossier y est aujourd'hui, vu d'ici : sinon, débranché, il se remplirait
        // sans que rien ne le dise.
        if ici {
            fiches.insert(blob_disque(nom), fiche(dit["systeme"] != false));
        } else {
            fiches.remove(&blob_disque(nom));
        }
        for (cle, fiche) in fiches {
            self.enregistrer(&fiche, nom, cle).await?;
        }
        Ok(Some(dit))
    }

    /// Change la clé des copies de cette machine : la prochaine ira dans un
    /// dépôt neuf, dont le nom est rendu.
    pub async fn renouveler(&self) -> Result<String, String> {
        let ici = self.state.vue().map_err(|e| e.to_string())?.id;
        let n = self
            .keyring
            .renouveler_copie(ici, self.plus_grand().await)
            .await?;
        Ok(nom_depot(ici, n))
    }

    /// Plus grand numéro des dépôts de cette machine, sur les disques où elle copie ; 0
    /// s'il n'y en a pas.
    pub(super) async fn plus_grand(&self) -> u64 {
        let Ok(ici) = self.ici_id() else {
            return 0;
        };
        let mut max = 0;
        for d in self.disques_a_nous().into_iter().filter_map(|(_, d)| d) {
            let siens = self.presents(&d, ici).await.unwrap_or_default();
            max = max.max(siens.first().copied().unwrap_or(0));
        }
        max
    }

    /// Dépôts de la machine `de` que ce disque porte vraiment, du plus récent au plus
    /// ancien.
    pub(super) async fn presents(&self, d: &DisqueSpec, de: u64) -> Result<Vec<u64>, Echec> {
        let voisine = self.voisine(&self.state.read(), d)?;
        match voisine {
            Some(h) => self.presents_loin(&h, &d.name).await,
            None => self.presents_ici(d, de).await,
        }
    }

    /// De même, sur un disque que cette machine joint seule.
    pub(super) async fn presents_ici(&self, d: &DisqueSpec, de: u64) -> Result<Vec<u64>, Echec> {
        // Demandé à une autre machine, `But` ne sert pas : elle n'a pas ce disque.
        let porte = self.porte(d, 0, But::Lire, self.delais.muet).await?;
        let (dossier, distant) = lieu(d);
        let file = self.file(&format!("cherche {} {de}", d.name));
        let tour = file.lock_owned().await;
        // Il ne lit que des noms de dossiers : un ménage ne le gêne pas.
        let usage = Usage::Chercher(de);
        let mission = Mission::seule(usage, d.name.as_str(), dossier, distant, String::new());
        let mut e = self.lancer_vers(porte, mission, None, tour).await?;
        match e.lire().await {
            Ok(Nouvelle::Depots(n)) => {
                e.sortir().await;
                Ok(n)
            }
            r => Err(refus(r)),
        }
    }

    async fn enregistrer(&self, f: &Fiche, nom: &Name, cle: String) -> Result<(), Echec> {
        let fait = self.state.write(f.ecriture(cle)).await;
        fait.map(drop)
            .map_err(|e| Echec::new("R1723", format!("disque « {nom} » non enregistré : {e}")))
    }

    /// Débit vers cette machine : tous ses disques sont au bout du même lien.
    pub(super) fn debit(&self, machine: u64) -> Arc<super::debit::Debit> {
        let mut d = self.debits.lock().unwrap_or_else(|e| e.into_inner());
        d.entry(machine).or_default().clone()
    }

    pub(super) fn file(&self, nom: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut f = self.files.lock().unwrap_or_else(|e| e.into_inner());
        f.entry(nom.to_owned()).or_default().clone()
    }

    /// Rend la main si la copie n'a plus lieu d'être.
    async fn coupee(&self, quoi: Quoi<'_>) {
        let mut arret = self.arret.subscribe();
        let supprime = async {
            let Quoi::Service(s) = quoi else {
                return std::future::pending().await;
            };
            let service = cle_objet(s);
            while self.state.read().get(&service).is_some() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::select! {
            _ = arret.wait_for(|a| *a) => {}
            () = supprime => {}
        }
    }

    /// Attend son tour sur ce disque, puis copie. Tout abandon, ici ou plus bas,
    /// tue le processus et relance le service arrêté.
    async fn vers(
        &self,
        quoi: Quoi<'_>,
        d: &DisqueSpec,
        infos: &mut Vec<String>,
        pause: &mut Duration,
    ) -> Result<Instantane, Echec> {
        super::serveur::copies_permises(&self.ici.local)?;
        let ici = self.state.vue().map_err(|e| interne(e.to_string()))?.id;
        let machine = nom_machine(&self.state.read(), ici);
        let arret = match quoi {
            Quoi::Service(s) => s.sauvegarde.as_ref().is_some_and(|r| r.arret),
            Quoi::Etat => false,
        };
        let demande = Demande {
            disque: d,
            ici,
            machine,
            muet: match arret {
                true => self.delais.muet_arret,
                false => self.delais.muet,
            },
        };
        let appel = self.menages.appeler(d.name.as_str());
        let tour = self.file(&format!("disque {}", d.name)).lock_owned().await;
        drop(appel);
        if crate::keyring::numero_copie(&self.state, ici).is_none() {
            return Err(Echec::new(
                "R1723",
                "le numéro du dépôt de cette machine est illisible dans l'état : écrire dans un autre mêlerait deux clés",
            ));
        }
        let acces = cle::acces(&self.keyring, ici).await;
        let acces = acces.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
        match quoi {
            Quoi::Service(s) => self.mener(s, &demande, &acces, tour, infos, pause).await,
            Quoi::Etat => self.mener_etat(&demande, &acces, tour, infos).await,
        }
    }

    /// L'état de Ruche passe par le même tube qu'un export : rien n'en est posé en
    /// clair sur un disque.
    async fn mener_etat(
        &self,
        q: &Demande<'_>,
        acces: &Acces,
        tour: Tour,
        infos: &mut Vec<String>,
    ) -> Result<Instantane, Echec> {
        let (tube, sortie) = tube()?;
        let mut enfant = self.ouvrir(q, acces, vec![], Some(tube), tour).await?;
        // Pris une fois le disque prêt : le plus tard possible.
        let mut alertes = Vec::new();
        if let Err(e) = self.state.barriere().await {
            alertes.push(format!("état peut-être ancien : {e}"));
        }
        let moi = Moi {
            machine: q.ici,
            nom: q.machine.clone(),
            forme: self.state.vue().map_err(interne)?.forme,
            autres: self.autres(),
            depot: acces.numero,
        };
        let (ici, ring) = (self.ici.clone(), self.keyring.clone());
        let paquet = tokio::task::spawn_blocking(move || ici.preparer(&ring, moi));
        let mut paquet = paquet.await.map_err(interne)??;
        alertes.append(&mut paquet.alertes);
        infos.append(&mut paquet.infos);
        let copier = Ordre::Copier(Copier {
            machine: q.machine.clone(),
            service: MACHINE.into(),
            export: true,
            dossiers: vec![],
            exclure: vec![],
            base_uid: 0,
            manquants: Default::default(),
            reste: self.delais.reste,
        });
        enfant.dire(&copier).await?;
        let (dire, dites) = std::sync::mpsc::channel();
        let fin: Export = Box::pin(async move {
            let ecrire = ecrire_a_part(sortie, move |vers| paquet.ecrire(vers));
            let _ = dire.send(ecrire.await?);
            Ok((0, String::new()))
        });
        let fait = match enfant.suivre(fin, self.delais.export).await {
            Ok(fini) => {
                alertes.extend(dites.try_iter().flatten());
                self.conclure(q, enfant, fini, &mut alertes).await
            }
            Err(e) => Err(e),
        };
        fait.map_err(|e| match e.code.as_str() {
            // Ce n'est pas la commande de quelqu'un.
            "R1722" => Echec::new("R1723", format!("état de Ruche : {}", e.complet())),
            _ => e,
        })
    }

    /// Refuse un service dont les volumes sont sur une autre machine.
    pub(super) fn d_ici(&self, state: &Store, s: &ServiceSpec) -> Result<(), Echec> {
        match self.state.placement(state).lance(state, s) {
            true => Ok(()),
            false => Err(rien("ce service ne tourne pas sur cette machine")),
        }
    }

    /// Services qui ne tournent pas ici, et leur machine.
    fn autres(&self) -> BTreeMap<ObjectKey, String> {
        let state = self.state.read();
        let placement = self.state.placement(&state);
        let tous = state.list(Kind::Service, None).into_iter();
        let autres = tous.filter_map(|v| match &v.value {
            Object::Service(s) if !placement.lance(&state, s) => {
                let nom = Porteur::de(&state, &placement, s).nom;
                Some((cle_objet(s), nom.unwrap_or_else(|| "?".into())))
            }
            _ => None,
        });
        autres.collect()
    }

    /// Lance le processus et lui fait ouvrir le dépôt, créé au besoin.
    async fn ouvrir(
        &self,
        q: &Demande<'_>,
        acces: &Acces,
        volumes: Vec<(String, PathBuf)>,
        tube: Option<OwnedFd>,
        tour: Tour,
    ) -> Result<Enfant, Echec> {
        let disque = &q.disque.name;
        let (fiche, cle, generation) = {
            let state = self.state.read();
            let cle = Fiche::cle(&state, q.disque, q.ici);
            (Fiche::sous(&state, &cle), cle, generation(&state))
        };
        let connue = fiche.id.is_some() && fiche.machine == q.ici;
        let courante = connue && fiche.numero == acces.numero;
        let porte = self.porte(q.disque, acces.numero, But::Copier, q.muet);
        let porte = porte.await?;
        let (dossier, distant) = lieu(q.disque);
        let depot = nom_depot(q.ici, acces.numero);
        let cache = self.cache_s3(q.disque, &depot);
        let mission = Mission {
            usage: Usage::Copier,
            cgroup: None,
            disque: Disque {
                nom: disque.to_string(),
                dossier,
                distant,
                depot,
                connu: courante,
                precedent: (connue && !courante).then(|| nom_depot(q.ici, fiche.numero)),
                accepte: fiche.accepte,
                generation,
            },
            volumes,
            donnees: vec![
                self.ici.data.clone(),
                crate::driver::Paths::under(&self.ici.data).volumes,
            ],
            battement: BATTEMENT.min(q.muet / 5),
            loin: None,
            tenir: Tenir::default(),
            cache,
        };
        let mut enfant = self.lancer_vers(porte, mission, tube, tour).await?;
        match enfant.lire().await {
            Ok(Nouvelle::Disque) => {}
            r => return Err(refus(r)),
        }
        // Il donne maintenant des signes de vie.
        enfant.muet = q.muet;
        let ouvrir = Ordre::Ouvrir(Ouvrir {
            mot_de_passe: acces.mot_de_passe.to_string(),
            cle: acces.fichier.clone(),
            generation,
            attendu: fiche.id.clone().filter(|_| courante),
            jeton: enfant.tenir(&self.jetons),
        });
        enfant.dire(&ouvrir).await?;
        drop(ouvrir);
        let id = match enfant.lire().await {
            Ok(Nouvelle::Pret(id)) => id,
            r => return Err(refus(r)),
        };
        if !courante {
            let fiche = Fiche {
                machine: q.ici,
                numero: acces.numero,
                id: Some(id),
                accepte: false,
            };
            self.enregistrer(&fiche, disque, cle).await?;
        }
        Ok(enfant)
    }

    /// Lance le processus, relié à l'autre machine ou au stockage si le dépôt y est.
    pub(super) async fn lancer_vers(
        &self,
        porte: Option<Porte>,
        mission: Mission,
        tube: Option<OwnedFd>,
        tour: Tour,
    ) -> Result<Enfant, Echec> {
        let reponse = self.delais.reponse;
        self.lanceur
            .relier(porte, mission, tube, tour, reponse)
            .await
    }

    async fn mener(
        &self,
        s: &ServiceSpec,
        q: &Demande<'_>,
        acces: &Acces,
        tour: Tour,
        infos: &mut Vec<String>,
        pause: &mut Duration,
    ) -> Result<Instantane, Echec> {
        infos.extend(hors_copie(s));
        let regle = s.sauvegarde.as_ref();
        let export = regle.and_then(|r| r.export.as_ref());
        let mut alertes = Vec::new();
        let mut volumes = super::hote::Volumes::default();
        if export.is_some() {
            // Avant de réveiller le disque.
            self.prete(s)?;
        } else {
            let voulus = voulus(s);
            volumes = self.hote.volumes(s, voulus.clone()).await?;
            for n in &voulus {
                if !volumes.dossiers.iter().any(|(v, _)| v == n) {
                    alertes.push(format!("volume `{n}` absent : il n'a jamais été créé"));
                }
            }
            if volumes.dossiers.is_empty() {
                return Err(rien(
                    "aucun volume à copier : le service n'a jamais démarré",
                ));
            }
        }
        let arret = regle.is_some_and(|r| r.arret);

        let (tube, sortie) = match export {
            Some(_) => tube().map(|(r, w)| (Some(r), Some(w)))?,
            None => (None, None),
        };
        let base_uid = volumes.base_uid;
        let enfant = self.ouvrir(q, acces, volumes.dossiers, tube, tour).await?;
        let copie = self.copier_service(s, q, enfant, sortie, base_uid, alertes);
        if !arret {
            return copie.await;
        }
        if pause.is_zero() {
            return Err(Echec::new(
                "R1723",
                format!(
                    "le service a déjà été arrêté {} pour ses copies vers les autres disques : il ne l'est pas une fois de plus",
                    duree(self.delais.arret)
                ),
            ));
        }
        // L'abandonner tue le processus et relance le service.
        let debut = Instant::now();
        let fait = tokio::time::timeout(*pause, copie).await;
        *pause = pause.saturating_sub(debut.elapsed());
        let fait = fait.unwrap_or_else(|_| {
            Err(Echec::new(
                "R1723",
                format!(
                    "le service était arrêté depuis {} pour ses copies, tous disques compris, et celle-ci n'a pas fini : il est relancé, et elle est abandonnée",
                    duree(self.delais.arret)
                ),
            ))
        });
        fait.map_err(|e| Echec { arrete: true, ..e })
    }

    /// Arrête le service si sa règle le veut, le copie, et le relance.
    async fn copier_service(
        &self,
        s: &ServiceSpec,
        q: &Demande<'_>,
        mut enfant: Enfant,
        sortie: Option<OwnedFd>,
        base_uid: u32,
        mut alertes: Vec<String>,
    ) -> Result<Instantane, Echec> {
        let regle = s.sauvegarde.as_ref();
        let export = regle.and_then(|r| r.export.as_ref());
        let arret = regle.is_some_and(|r| r.arret);
        let _pause: Option<Garde> = match arret {
            true => Some(self.hote.arreter(s).await?),
            false => None,
        };
        let en_marche = || self.hote.en_marche(&s.namespace, &s.name);
        let avant = export.is_none() && en_marche();
        let copier = Ordre::Copier(Copier {
            machine: q.machine.clone(),
            service: format!("{}/{}", s.namespace, s.name),
            export: export.is_some(),
            dossiers: regle.map_or(vec![], |r| r.dossiers.clone()),
            exclure: regle.map_or(vec![], |r| r.exclure.clone()),
            base_uid,
            manquants: match export {
                Some(_) => Default::default(),
                None => self.manquants_de(&format!("{}/{}", s.namespace, s.name))?,
            },
            reste: self.delais.reste,
        });
        let fini = match (export, sortie) {
            (Some(commande), Some(sortie)) => {
                // Relue : elle a pu être remplacée entre-temps.
                let id = self.prete(s)?;
                let fin = self.hote.exporter(&id, commande, sortie);
                let fin = fin.map_err(|e| Echec::new("R1722", format!("export : {e}")))?;
                enfant.dire(&copier).await?;
                enfant.suivre(fin, self.delais.export).await?
            }
            _ => {
                enfant.dire(&copier).await?;
                let relance = async {
                    loop {
                        tokio::time::sleep(REGARD).await;
                        if arret && en_marche() {
                            return;
                        }
                    }
                };
                let lu = tokio::select! {
                    biased;
                    n = enfant.lire() => n?,
                    () = relance => return Err(a_tourne()),
                };
                if !matches!(lu, Nouvelle::Lu) {
                    return Err(refus(Ok(lu)));
                }
                // Tout est lu, rien n'est encore gardé.
                let apres = en_marche();
                if arret && apres {
                    let e = a_tourne();
                    let non = Ordre::Verdict(Err(e.texte.clone()));
                    // Laissé finir : il rend le verrou du dépôt.
                    if enfant.dire(&non).await.is_ok() {
                        let _ = enfant.lire().await;
                    }
                    return Err(e);
                }
                if (avant || apres) && est_une_base(s) {
                    alertes.push(BASE_EN_MARCHE.into());
                }
                enfant.dire(&Ordre::Verdict(Ok(()))).await?;
                enfant.lire().await?
            }
        };
        self.conclure(q, enfant, fini, &mut alertes).await
    }

    /// Laisse sortir le processus ; `alertes` passe avant les siennes.
    async fn conclure(
        &self,
        q: &Demande<'_>,
        mut enfant: Enfant,
        fini: Nouvelle,
        alertes: &mut Vec<String>,
    ) -> Result<Instantane, Echec> {
        let Nouvelle::Fini(mut fini, place) = fini else {
            return Err(refus(Ok(fini)));
        };
        enfant.sortir().await;
        if let Some(place) = place {
            let quand = super::etat::secondes(SystemTime::now());
            self.suivis.relever(q.disque.name.as_str(), quand, place);
        }
        alertes.append(&mut fini.alertes);
        fini.alertes = std::mem::take(alertes);
        Ok(*fini)
    }

    fn prete(&self, s: &ServiceSpec) -> Result<String, Echec> {
        self.hote.prete(&s.namespace, &s.name).ok_or_else(|| {
            let suite = match self.hote.en_marche(&s.namespace, &s.name) {
                true => " ; il tourne, mais sa sonde échoue ou n'a pas encore réussi",
                false => "",
            };
            Echec::new(
                "R1722",
                format!("export impossible : aucune instance du service n'est prête{suite}"),
            )
        })
    }
}

impl Fait {
    pub(super) fn json(&self) -> Value {
        let mut v = match &self.resultat {
            Ok(i) => json!({
                "instantane": i.id.to_string(),
                "octets": i.octets,
                "nouveaux": i.nouveaux,
                "complet": i.complet,
                "manquants": i.non_copies_total,
                "non_copies": i.non_copies,
                "changes": i.changes,
                "alertes": i.alertes,
            }),
            Err(e) => refusee(e),
        };
        v["infos"] = json!(self.infos);
        v["service"] = json!(self.service);
        v["disque"] = json!(self.disque);
        v
    }
}

pub(super) fn refusee(e: &Echec) -> Value {
    json!({ "code": e.code, "erreur": e.complet(), "aide": e.aide() })
}

fn en_json(r: Result<Vec<Fait>, Echec>, nom: &str) -> Vec<Value> {
    match r {
        Ok(faits) => faits.iter().map(Fait::json).collect(),
        Err(e) => {
            let mut v = refusee(&e);
            v["service"] = json!(nom);
            vec![v]
        }
    }
}

impl Sauvegardes for Coffre {
    fn a_copier(&self, projet: Option<&NamespacePath>) -> Vec<ObjectKey> {
        Coffre::a_copier(self, projet)
    }

    fn copier<'a>(&'a self, service: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let nom = format!("{}/{}", service.namespace, service.name);
            en_json(Coffre::copier(self, service).await, &nom)
        })
    }

    fn etat_a_copier(&self) -> bool {
        Coffre::etat_a_copier(self)
    }

    fn tout<'a>(&'a self, services: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(Coffre::tout(self, services))
    }

    fn accepter<'a>(&'a self, disque: &'a Name) -> BoxFuture<'a, Result<Option<Value>, Value>> {
        Box::pin(async move {
            Coffre::accepter(self, disque)
                .await
                .map_err(|e| refusee(&e))
        })
    }

    fn accepter_petite(&self, service: &ObjectKey, vues: &[String]) -> Result<(), Value> {
        self.accepter_petite_json(service, vues)
    }

    fn menage(&self) -> Vec<String> {
        self.menages.pannes(&self.noms_ici(), self.delais.menage)
    }

    fn problemes(&self) -> Vec<Value> {
        Coffre::problemes(self)
    }

    fn occupation(&self) -> Option<&'static str> {
        Coffre::occupation(self)
    }

    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(Coffre::renouveler(self))
    }

    fn tableau(&self) -> Vec<Value> {
        Coffre::tableau(self)
    }

    fn lister<'a>(&'a self, service: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(Coffre::lister(self, service))
    }

    fn restaurer(self: Arc<Self>, r: Restauration) -> Live {
        Coffre::restaurer(self, r)
    }

    fn mettre_a_l_essai(
        self: Arc<Self>,
        service: ObjectKey,
        depuis: Option<Name>,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        Box::pin(async move {
            let maintenant = i64::try_from(secondes(SystemTime::now())).unwrap_or(i64::MAX);
            let r = self
                .essayer_service(&service, depuis.as_ref(), maintenant)
                .await;
            r.map_err(|e| refusee(&e))
        })
    }

    fn mettre_un_projet_a_l_essai(
        self: Arc<Self>,
        projet: NamespacePath,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        Box::pin(async move {
            let maintenant = i64::try_from(secondes(SystemTime::now())).unwrap_or(i64::MAX);
            let r = self.essayer_projet(&projet, maintenant).await;
            r.map_err(|e| refusee(&e))
        })
    }

    fn projets(&self) -> Vec<Value> {
        self.projets_essayes()
    }

    fn alertes(&self) -> BTreeMap<String, Vec<String>> {
        Coffre::alertes(self)
    }

    fn remplacee(&self) -> bool {
        Coffre::remplacee(self)
    }

    fn serveur(&self) -> Value {
        Coffre::serveur(self)
    }

    fn remonter(self: Arc<Self>, demande: Value) -> Live {
        Coffre::remonter(self, demande)
    }
}

pub(super) fn interne(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1723", format!("processus de sauvegarde : {e}"))
}

fn parti() -> Echec {
    interne("il est déjà sorti")
}

fn a_tourne() -> Echec {
    Echec::new(
        "R1723",
        "le service a tourné pendant sa copie, alors qu'il devait rester arrêté : rien n'a été gardé",
    )
}

/// « 45 s », « 10 min », « 6 h ».
pub(super) fn duree(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..120 => format!("{s} s"),
        s @ 120..7200 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

pub(super) fn rien(texte: impl Into<String>) -> Echec {
    Echec::new("R1724", texte)
}

pub(super) fn refus(r: Result<Nouvelle, Echec>) -> Echec {
    match r {
        Ok(Nouvelle::Echec(e)) | Err(e) => e,
        Ok(_) => interne("réponse inattendue"),
    }
}

/// Dépôt d'une machine, dans le dossier d'un disque.
pub(super) fn nom_depot(machine: u64, numero: u64) -> String {
    format!("machine-{machine}-{numero}")
}

/// Dossier d'un disque, ou sa place sur le réseau : le dossier est alors vide.
pub(super) fn lieu(d: &DisqueSpec) -> (PathBuf, Option<Distant>) {
    let dossier = match &d.lieu {
        Lieu::Vm { dossier, .. } => dossier.into(),
        _ => PathBuf::new(),
    };
    (dossier, Distant::de(&d.lieu))
}

/// Dernier dépôt que la machine `ici` a écrit sur ce disque.
pub(super) fn depot_ecrit(state: &Store, d: &DisqueSpec, ici: u64) -> Option<String> {
    let f = Fiche::lire(state, d, ici);
    (f.id.is_some() && f.machine == ici).then(|| nom_depot(ici, f.numero))
}

/// Son nom dans le cluster, ou celui du système si elle est seule.
pub(super) fn nom_machine(state: &Store, id: u64) -> String {
    let connue = Registre::lire(state).and_then(|r| r.numero(id).map(|m| m.nom.to_string()));
    connue.unwrap_or_else(|| {
        let nom = nix::unistd::gethostname().unwrap_or_default();
        nom.to_string_lossy().into_owned()
    })
}

pub(super) fn cle_objet(s: &ServiceSpec) -> ObjectKey {
    ObjectKey {
        kind: Kind::Service,
        namespace: s.namespace.clone(),
        name: s.name.clone(),
    }
}

/// Services qui ont des volumes.
pub fn avec_volumes(state: &Store) -> Vec<ObjectKey> {
    let tous = state.list(Kind::Service, None).into_iter();
    let siens = tous.filter_map(|v| match &v.value {
        Object::Service(s) if !s.volumes.is_empty() => Some(cle_objet(s)),
        _ => None,
    });
    siens.collect()
}

/// Lecture et écriture.
pub(super) fn tube() -> Result<(OwnedFd, OwnedFd), Echec> {
    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(interne)
}

/// Entre deux regards d'un fil qui attend la place d'écrire.
const PATIENCE: rustix::event::Timespec = rustix::event::Timespec {
    tv_sec: 0,
    tv_nsec: 200_000_000,
};

/// Entrée d'un tube. Bloquée sur un tube plein, elle échoue si plus personne
/// n'attend la suite.
struct Entree {
    f: std::fs::File,
    abandon: Arc<AtomicBool>,
}

impl io::Write for Entree {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        loop {
            match self.f.write(b) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                r => return r,
            }
            if self.abandon.load(Ordering::Relaxed) {
                return Err(io::Error::other("copie abandonnée"));
            }
            let mut p = [PollFd::new(&self.f, PollFlags::OUT)];
            match poll(&mut p, Some(&PATIENCE)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Fait écrire `f` dans `sortie` par un fil à lui, que l'arrêt du démon n'attend
/// pas : celui qui lit peut être figé avec son disque. Abandonner le futur arrête
/// l'écriture.
async fn ecrire_a_part<T: Send + 'static>(
    sortie: OwnedFd,
    f: impl FnOnce(Entree) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    struct Abandon(Arc<AtomicBool>);
    impl Drop for Abandon {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    rustix::io::ioctl_fionbio(&sortie, true).map_err(|e| e.to_string())?;
    let abandon = Abandon(Arc::default());
    let entree = Entree {
        f: sortie.into(),
        abandon: abandon.0.clone(),
    };
    let (rendre, rendu) = tokio::sync::oneshot::channel();
    let fil = std::thread::Builder::new().name("copie-etat".into());
    fil.spawn(move || drop(rendre.send(f(entree))))
        .map_err(|e| e.to_string())?;
    rendu.await.unwrap_or_else(|e| Err(e.to_string()))
}

/// Vrai si ce suivi sert encore.
pub(super) fn existe(state: &Store, service: &str) -> bool {
    if service == MACHINE {
        return true;
    }
    let parse = || {
        let (ns, nom) = service.rsplit_once('/')?;
        Some(ObjectKey {
            kind: Kind::Service,
            namespace: ns.parse().ok()?,
            name: nom.parse().ok()?,
        })
    };
    parse().is_some_and(|k| state.get(&k).is_some())
}

/// Le numéro de génération de cet état.
pub(super) fn generation(state: &Store) -> u64 {
    let g = state.blob(BLOB_GENERATION).unwrap_or_default();
    let g = std::str::from_utf8(g).ok().and_then(|t| t.parse().ok());
    g.unwrap_or(0)
}

fn disque(state: &Store, nom: &Name) -> Option<DisqueSpec> {
    disques(state).find(|d| d.name == *nom).cloned()
}

pub(super) fn disques(state: &Store) -> impl Iterator<Item = &DisqueSpec> {
    let tous = state.list(Kind::Disque, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Disque(d) if d.usage == UsageDisque::Sauvegarde => Some(d),
        _ => None,
    })
}

/// Disques où va un service : ceux qu'il nomme, ou ceux par défaut de la machine qui
/// a ses volumes, s'il a des données à garder.
pub(super) fn destinations(
    state: &Store,
    porteur: &Porteur,
    s: &ServiceSpec,
) -> Result<Vec<(Name, Option<DisqueSpec>)>, Echec> {
    if porteur.temoin {
        return Err(rien(
            "sa machine est un témoin, sans clé de copie : il n'est pas sauvegardé",
        ));
    }
    let v: Vec<_> = match &s.sauvegarde {
        Some(r) => r
            .vers
            .iter()
            .map(|n| (n.clone(), disque(state, n)))
            .collect(),
        None if s.genre() == Genre::Stateful => disques(state)
            .filter(|d| d.defaut && porteur.a(d))
            .map(|d| (d.name.clone(), Some(d.clone())))
            .collect(),
        None => return Err(rien("ce service n'a rien à garder")),
    };
    match v.is_empty() {
        true => Err(rien(
            "aucun disque de sauvegarde : ni `[sauvegarde]` dans le service, ni disque `defaut = true` sur cette machine",
        )),
        false => Ok(v),
    }
}

/// Volumes à copier : ceux que `dossiers` nomme, dans cet ordre, ou tous ceux à
/// garder.
fn voulus(s: &ServiceSpec) -> Vec<String> {
    let dossiers = s.sauvegarde.as_ref().map(|r| &r.dossiers[..]);
    let mut noms: Vec<String> = Vec::new();
    for d in dossiers.unwrap_or_default() {
        let nom = d.split('/').next().unwrap_or(d);
        if !noms.iter().any(|n| n == nom) {
            noms.push(nom.to_owned());
        }
    }
    if noms.is_empty() {
        let gardes = s.volumes.iter().filter(|(_, v)| !v.ephemere);
        noms = gardes.map(|(n, _)| n.to_string()).collect();
    }
    noms
}

/// Volumes à garder que les copies du service n'ont pas. Bon à savoir à chaque copie :
/// elle est bonne, mais un serveur remonté depuis elle ne les aura pas.
fn hors_copie(s: &ServiceSpec) -> Option<String> {
    let dehors = s.hors_copie();
    let noms: Vec<String> = dehors.iter().map(|n| format!("`{n}`")).collect();
    if noms.is_empty() {
        return None;
    }
    let noms = noms.join(", ");
    let export = s.sauvegarde.as_ref().is_some_and(|r| r.export.is_some());
    Some(match export {
        true => {
            format!("l'export ne garde que la base : le reste des volumes {noms} n'est pas copié")
        }
        false => format!("volume {noms} pas copié : `dossiers` ne le nomme pas"),
    })
}

pub(super) fn est_une_base(s: &ServiceSpec) -> bool {
    // Un conteneur ajouté ne compte que s'il écrit dans un volume.
    let ajoutes = s.containers.values().filter(|c| !c.volumes.is_empty());
    let images = std::iter::once(&s.image).chain(ajoutes.map(|c| &c.image));
    let noms = images.map(|i| i.repository.rsplit('/').next().unwrap_or_default());
    noms.into_iter().any(|n| BASES.contains(&n))
}

impl Lanceur {
    /// Lance le processus, et lui donne de quoi joindre un dépôt qui n'est pas ici.
    pub(super) async fn relier(
        &self,
        porte: Option<Porte>,
        mut mission: Mission,
        tube: Option<OwnedFd>,
        tour: Tour,
        muet: Duration,
    ) -> Result<Enfant, Echec> {
        let (prise, porteur, cle) = match porte {
            Some(p) => {
                mission.loin = p.loin;
                (Some(p.prise), Some(p.porteur), p.cle)
            }
            None => (None, None, None),
        };
        let mut enfant = self.lancer(mission, tube, prise, tour, muet).await?;
        enfant.porteur = porteur;
        if let Some(c) = cle {
            enfant.dire(&c).await?;
        }
        Ok(enfant)
    }

    pub(super) async fn lancer(
        &self,
        mut m: Mission,
        tube: Option<OwnedFd>,
        prise: Option<std::os::unix::net::UnixStream>,
        tour: Tour,
        muet: Duration,
    ) -> Result<Enfant, Echec> {
        let disque = m.disque.nom.clone();
        let (nous, lui) = std::os::unix::net::UnixStream::pair().map_err(interne)?;
        nous.set_nonblocking(true).map_err(interne)?;
        let canal = UnixStream::from_std(nous).map_err(interne)?;
        let (programme, cgroup) = match self {
            Lanceur::Processus { programme, cgroup } => (programme, cgroup),
            #[cfg(test)]
            Lanceur::Fil => {
                let lecteur = lecteur(m.usage);
                super::tests::fil(lui, m, tube, prise);
                return Ok(Enfant {
                    lecteur,
                    canal: Some(canal),
                    disque,
                    muet,
                    processus: None,
                    enclos: None,
                    tour: Some(tour),
                    appel: None,
                    tenu: None,
                    porteur: None,
                });
            }
        };
        // Relire n'attend pas la fin d'une copie : deux cgroups. Aucun disque n'a
        // de point dans son nom.
        let lecteur = lecteur(m.usage);
        let nom = match m.usage {
            // L'un après l'autre : le même.
            Usage::Copier | Usage::Menage | Usage::Soigner => m.disque.nom.clone(),
            Usage::Relire => format!("relecture.{}", m.disque.nom),
            Usage::Lire | Usage::Rendre => format!("lecture.{}", m.disque.nom),
            // Des heures peut-être : à part, pour ne gêner aucune autre lecture.
            Usage::Essayer | Usage::RendreAPart => format!("essai.{}", m.disque.nom),
            Usage::Suivre => format!("suite.{}", m.disque.nom),
            Usage::Chercher(de) => format!("cherche.{}.{de}", m.disque.nom),
            // Une question à la fois.
            Usage::Sonder | Usage::Voir | Usage::Marquer(_) => {
                format!("question.{}", m.disque.nom)
            }
            // Plusieurs machines à la fois.
            Usage::Recevoir(_) => format!("recu.{}.{}", m.disque.nom, m.tenir.numero),
        };
        let enclos = match cgroup {
            Some(racine) => Some(self.enclos(racine, &nom).await?),
            None => None,
        };
        m.cgroup = enclos.as_ref().map(|e| e.dossier().to_owned());
        let sortie = tube.map_or_else(Stdio::null, Stdio::from);
        let processus = tokio::process::Command::new(programme)
            .arg("__coffre")
            .env_clear()
            .current_dir("/")
            .stdin(OwnedFd::from(lui))
            .stdout(sortie)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(interne)?;
        let mut enfant = Enfant {
            lecteur,
            canal: Some(canal),
            disque,
            muet,
            processus: Some(processus),
            enclos,
            tour: Some(tour),
            appel: None,
            tenu: None,
            porteur: None,
        };
        enfant.dire(&m).await?;
        if let Some(p) = prise {
            enfant.passer(&p).await?;
        }
        Ok(enfant)
    }

    async fn enclos(&self, racine: &std::path::Path, disque: &str) -> Result<Enclos, Echec> {
        // Un processus tué qui attend un disque muet ne meurt pas.
        let e = Enclos::creer(racine, disque).map_err(interne)?;
        if !e.fermer().await {
            return Err(Echec::new(
                "R1720",
                format!(
                    "une copie précédente attend encore le disque « {disque} », qui ne répond plus"
                ),
            ));
        }
        Enclos::creer(racine, disque).map_err(interne)
    }
}

/// Vrai s'il faut lui demander de sortir : tué, il laisserait un verrou.
fn lecteur(usage: Usage) -> bool {
    !matches!(usage, Usage::Copier | Usage::Recevoir(_))
}

/// Copie en cours. L'abandonner l'arrête.
pub(super) struct Enfant {
    /// `None` : on n'attend plus rien de lui.
    canal: Option<UnixStream>,
    /// Disque de destination.
    disque: String,
    /// Silence au bout duquel ce disque ne répond plus.
    pub(super) muet: Duration,
    /// `None` dans un fil de test.
    processus: Option<tokio::process::Child>,
    enclos: Option<Enclos>,
    tour: Option<Tour>,
    /// Il relit : à arrêter avant de l'abandonner, pour qu'il rende le verrou.
    lecteur: bool,
    /// Aucun ménage ne commence pendant une lecture.
    pub(super) appel: Option<super::menage::Appel>,
    /// Son numéro, rendu une fois qu'il est sorti.
    tenu: Option<super::jetons::Tenu>,
    /// Porte ce qu'il échange avec une autre machine.
    porteur: Option<PorteurLoin>,
}

/// Le disque est à nous tant qu'on la garde.
pub(super) type Tour = tokio::sync::OwnedMutexGuard<()>;

impl Drop for Enfant {
    fn drop(&mut self) {
        let (enclos, tour) = (
            self.enclos.take(),
            (self.tour.take(), self.appel.take(), self.tenu.take()),
        );
        let canal = self.canal.take().filter(|_| self.lecteur);
        // Une copie abandonnée se tue tout de suite.
        let processus = self.processus.take().filter(|_| self.lecteur);
        // Un lecteur rend son verrou par là.
        let porteur = self.porteur.take().filter(|_| self.lecteur);
        if canal.is_none() && enclos.is_none() {
            return;
        }
        let Ok(ici) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Le disque n'est rendu qu'une fois tout le monde sorti.
        ici.spawn(async move {
            if let Some(mut c) = canal {
                let _ = tokio::time::timeout(SORTIE, renvoyer(&mut c)).await;
            }
            // Tué s'il est encore là.
            drop((processus, porteur));
            if let Some(e) = enclos {
                e.fermer().await;
            }
            drop(tour);
        });
    }
}

/// Demande à un lecteur de sortir, et attend qu'il l'ait fait : il ferme son bout.
async fn renvoyer(canal: &mut UnixStream) {
    if let Ok(t) = trame(&Ordre::Arreter) {
        let _ = canal.write_all(&t).await;
    }
    let mut reste = [0u8; 4 << 10];
    while canal.read(&mut reste).await.is_ok_and(|n| n > 0) {}
}

/// Pourquoi il n'y a pas de réponse.
enum Silence {
    /// Le processus est parti.
    Parti,
    /// Son disque ne répond plus.
    Muet,
}

/// Lit la prochaine réponse ; chaque signe de vie redonne `muet` de patience.
/// Abandonnée en route, le reste de la trame est perdu.
async fn recevoir(
    canal: &mut (impl AsyncReadExt + Unpin),
    muet: Duration,
) -> Result<Nouvelle, Silence> {
    let trame = async |canal: &mut _| -> io::Result<Nouvelle> {
        let mut t = [0u8; 4];
        AsyncReadExt::read_exact(canal, &mut t).await?;
        let mut corps = vec![0u8; longueur(t)?];
        AsyncReadExt::read_exact(canal, &mut corps).await?;
        decoder(&corps)
    };
    loop {
        match tokio::time::timeout(muet, trame(canal)).await {
            Ok(Ok(Nouvelle::Avance)) => {}
            Ok(Ok(n)) => return Ok(n),
            Ok(Err(_)) => return Err(Silence::Parti),
            Err(_) => return Err(Silence::Muet),
        }
    }
}

impl Enfant {
    /// De quoi signer ses verrous.
    pub(super) fn tenir(&mut self, jetons: &Arc<Jetons>) -> Option<Jeton> {
        let (jeton, tenu) = jetons.donner()?;
        self.tenu = Some(tenu);
        Some(jeton)
    }

    /// Lui donne un canal, juste après sa mission.
    async fn passer(&mut self, prise: &std::os::unix::net::UnixStream) -> Result<(), Echec> {
        let canal = self.canal.as_ref().ok_or_else(parti)?;
        let passe = canal.async_io(tokio::io::Interest::WRITABLE, || passer_prise(canal, prise));
        match tokio::time::timeout(self.muet, passe).await {
            Ok(r) => r.map_err(interne),
            Err(_) => Err(self.silence(Silence::Muet).await),
        }
    }

    pub(super) async fn dire<T: Serialize>(&mut self, v: &T) -> Result<(), Echec> {
        let t = trame(v).map_err(interne)?;
        let canal = self.canal.as_mut().ok_or_else(parti)?;
        match tokio::time::timeout(self.muet, canal.write_all(&t)).await {
            Ok(Ok(())) => Ok(()),
            // Il a pu dire pourquoi avant de partir.
            Ok(Err(_)) => Err(refus(self.lire().await)),
            Err(_) => Err(self.silence(Silence::Muet).await),
        }
    }

    pub(super) async fn lire(&mut self) -> Result<Nouvelle, Echec> {
        let canal = self.canal.as_mut().ok_or_else(parti)?;
        match recevoir(canal, self.muet).await {
            Ok(n) => Ok(n),
            Err(s) => Err(self.silence(s).await),
        }
    }

    async fn silence(&mut self, s: Silence) -> Echec {
        match s {
            Silence::Parti => self.mort().await,
            Silence::Muet => Echec::new(
                "R1720",
                format!(
                    "le disque « {} » ne répond plus depuis {}",
                    self.disque,
                    duree(self.muet)
                ),
            ),
        }
    }

    /// Attend la copie et l'export. Le résultat de l'export est transmis avant
    /// que la copie puisse s'écrire ; raté, c'est lui l'erreur à montrer.
    /// `max` : ce que tout cela peut durer.
    async fn suivre(&mut self, fin: super::hote::Export, max: Duration) -> Result<Nouvelle, Echec> {
        match tokio::time::timeout(max, self.suivre_sans_fin(fin)).await {
            Ok(r) => r,
            Err(_) => Err(Echec::new(
                "R1722",
                format!("l'export a échoué : il durait depuis {}", duree(max)),
            )),
        }
    }

    async fn suivre_sans_fin(&mut self, fin: super::hote::Export) -> Result<Nouvelle, Echec> {
        let muet = self.muet;
        let (reponse, rate) = {
            let mut fin = std::pin::pin!(fin);
            let (mut lu, mut ecrit) = self.canal.as_mut().ok_or_else(parti)?.split();
            let mut lecture = std::pin::pin!(recevoir(&mut lu, muet));
            let export = tokio::select! {
                // D'abord : un disque plein ferme le tube, et l'export échoue aussi.
                biased;
                r = &mut lecture => Err(r),
                r = &mut fin => Ok(r),
            };
            match export {
                Err(r) => (r, None),
                Ok(r) => {
                    let rate = match r {
                        Ok((0, _)) => None,
                        Ok((code, dit)) => Some((format!("code {code}"), dit)),
                        Err(e) => Some((e, String::new())),
                    };
                    let verdict = rate
                        .as_ref()
                        .map_or(Ok(()), |_| Err("export raté".to_owned()));
                    let t = trame(&Ordre::Verdict(verdict)).map_err(interne)?;
                    // S'il est déjà parti, sa réponse le dira.
                    let _ = ecrit.write_all(&t).await;
                    (lecture.await, rate)
                }
            }
        };
        if let Some((e, dit)) = rate {
            let e = Echec::new("R1722", format!("l'export a échoué : {e}"));
            return Err(e.avec(dit.trim()));
        }
        match reponse {
            Ok(n) => Ok(n),
            Err(s) => Err(self.silence(s).await),
        }
    }

    /// Pourquoi il s'est arrêté sans répondre.
    async fn mort(&mut self) -> Echec {
        let epuisee = self.enclos.as_ref().is_some_and(Enclos::memoire_epuisee);
        let Some(p) = &mut self.processus else {
            return interne("arrêté sans réponse");
        };
        let mut dit = String::new();
        if let Some(e) = p.stderr.take() {
            let mut e = e.take(DERNIERS_MOTS);
            let _ = tokio::time::timeout(SORTIE, e.read_to_string(&mut dit)).await;
        }
        let fin = tokio::time::timeout(SORTIE, p.wait()).await;
        // Ce que dit Rust quand on lui refuse de la mémoire.
        if epuisee || dit.contains("memory allocation of") {
            return interne("arrêté faute de mémoire, ce dépôt est trop gros pour lui");
        }
        let fin = fin.map_or("ne s'arrête pas".into(), |s| {
            s.map_or_else(|e| e.to_string(), |s| s.to_string())
        });
        // Il a pu y nommer un fichier : jamais gardé.
        interne(format!("arrêté sans réponse ({fin})")).avec(dit.trim())
    }

    /// Lui demande de s'arrêter, et lui laisse ce temps pour rendre le verrou.
    pub(super) async fn congedier(&mut self, temps: Duration) {
        if let Some(c) = &mut self.canal {
            let _ = tokio::time::timeout(temps, renvoyer(c)).await;
        }
    }

    /// Arrête un lecteur, et ne rend la main qu'une fois sorti : il n'écrit plus nulle
    /// part. Tué s'il tarde ; pris dans un disque figé, il se fait attendre.
    pub(super) async fn arreter(&mut self) {
        self.congedier(SORTIE).await;
        if let Some(p) = &mut self.processus {
            let _ = p.start_kill();
        }
        // Son bout du canal se ferme avec lui.
        if let Some(c) = &mut self.canal {
            let mut reste = [0u8; 4 << 10];
            while c.read(&mut reste).await.is_ok_and(|n| n > 0) {}
        }
        if let Some(p) = &mut self.processus {
            let _ = p.wait().await;
        }
        self.sortir().await;
    }

    /// Attend sa sortie : une fois la copie écrite, ou en le renvoyant s'il relit.
    pub(super) async fn sortir(&mut self) {
        let fin = async {
            if self.lecteur
                && let Some(c) = &mut self.canal
            {
                renvoyer(c).await;
            }
            if let Some(p) = &mut self.processus {
                let _ = p.wait().await;
            }
        };
        let _ = tokio::time::timeout(SORTIE, fin).await;
        self.canal = None;
        if let Some(p) = self.porteur.take() {
            p.finir().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::mpsc;

    use super::*;

    /// Le lecteur ne lit plus, comme un `__coffre` pris dans un disque figé :
    /// abandonner la copie libère le fil, et l'arrêt du démon ne l'attend pas.
    #[test]
    fn stuck_reader_does_not_hold_the_daemon() {
        let (lecteur, sortie) = tube().unwrap();
        let (dit, entendu) = mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let fil = dit.clone();
            let ecriture = ecrire_a_part(sortie, move |mut vers| {
                let r = vers.write_all(&vec![0; 1 << 20]);
                fil.send("fil").unwrap();
                r.map_err(|e| e.to_string())
            });
            let court = Duration::from_millis(300);
            let r = rt.block_on(async { tokio::time::timeout(court, ecriture).await });
            assert!(r.is_err(), "le tube est plein");
            drop(rt);
            dit.send("démon").unwrap();
        });
        let mut finis = [(); 2].map(|()| entendu.recv_timeout(Duration::from_secs(5)).unwrap());
        finis.sort_unstable();
        assert_eq!(finis, ["démon", "fil"]);
        drop(lecteur);
    }

    #[test]
    fn slow_reader_gets_everything() {
        let (lecteur, sortie) = tube().unwrap();
        let lire = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let mut lu = Vec::new();
            io::Read::read_to_end(&mut std::fs::File::from(lecteur), &mut lu).unwrap();
            lu
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let voulu: Vec<u8> = (0..1 << 20).map(|i: u32| i as u8).collect();
        let octets = voulu.clone();
        let r = rt.block_on(ecrire_a_part(sortie, move |mut vers| {
            vers.write_all(&octets).map_err(|e| e.to_string())
        }));
        assert_eq!(r, Ok(()));
        assert_eq!(lire.join().unwrap(), voulu);
    }
}
