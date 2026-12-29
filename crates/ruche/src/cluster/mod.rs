//! Cette machine dans le cluster : registre, inscriptions, lien.

mod audit;
pub mod carte;
mod copies;
mod etats;
mod exploiter;
mod maj;
mod pairs;
mod passage;
mod passages;
mod rattacher;
mod remise;
mod sante;
mod secours;
mod veille;
mod versions;
mod visites;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime};

use crate::install::ordre::Suivi;
use futures::future::BoxFuture;
use ruche_api::{
    Arrivee, Bilan, CaaVu, CarteVue, DemandeSante, EtatRecu, Exclusion, Exposition, Inscriptions,
    Journal, NoeudError, NoeudVu, Noeuds, Operator, SanteRecue, Sauvegarde, Sauvetage, Sealer,
    Trail, Tuyau, Verifie,
};
use ruche_audit::{AuditEntry, AuditError, Outcome};
use ruche_config::ServiceSpec;
use ruche_core::{Name, NamespacePath};
use ruche_lien::{
    Annuaire, Attente, Carte, ClePublique, Flux, Identite, Lien, LienError, Machine, Role, Service,
    completer, tls,
};
use ruche_proxy::{Entree, EntreeNoeuds};
use ruche_state::{
    Annonce, Command, Forme, Local, Options, Registre, StateError, StateNode, VolumeKey, Vue,
};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::coffre::loin::Receveur;
use crate::keyring::Keyring;
use carte::{cartes, devinees};
use pairs::{ParLien, RAFT};
pub use passage::Guichet;
use veille::{Delais, Geste, Regard};
use versions::{Offre, Prise, Verdict, juger, separees};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Appel : une machine de confiance envoie le registre à jour.
const REGISTRE: u8 = 1;
/// Réponse à un registre plus ancien que celui de la machine qui le reçoit.
const PERIME: &[u8] = b"perime";
/// Appel : celle qui appelle quitte le cluster.
const DEPART: u8 = 2;
/// Appel du maître : prends ta place de copie de l'état.
const PLACE: u8 = 4;
/// Appel : que fais-tu tourner ?
const ETATS: u8 = 5;
/// Appel : donne-moi les secrets de mes services.
const REMISE: u8 = 6;
/// Appel d'un témoin : range ce certificat dans l'état.
const DEPOT: u8 = 7;
/// Flux : visiteur arrivé par une machine, servi par une autre.
const VISITE: u8 = 8;
/// Relance d'un service de l'autre machine.
const RELANCE: u8 = 9;
/// Flux : journal d'un service de l'autre machine.
const JOURNAL: u8 = 10;
/// Flux : journal d'audit de l'autre machine, précédé de sa taille.
const AUDIT: u8 = 11;
/// Flux : connexion d'administration, portée jusqu'ici par l'autre machine.
const ADMIN: u8 = 12;
/// Appel : une machine apporte ses services au cluster.
const RATTACHER: u8 = 15;
/// Appel : comment vas-tu ?
const SANTE: u8 = 16;
/// Flux : un service en appelle un autre, sur une autre machine.
const PASSAGE: u8 = 20;
/// Flux : une machine vient dans son dépôt, sur un disque d'ici.
const DEPOT_COPIES: u8 = 21;
/// Appel : lesquels de mes dépôts sont sur ce disque ?
const PRESENTS: u8 = 22;
/// Appel : efface ce volume laissé sur ton disque.
const EFFACE: u8 = 30;
/// Registre du moment, en JSON dans l'état local ; vide : aucun.
const RETENU: &str = "registre";
/// Entrées de retard au-delà desquelles une copie n'est pas à jour.
const RETARD: u64 = 64;
/// Arrêts et relances décidés en sauvegarde, en JSON dans l'état local.
const ARRETS: &str = "arrets";
/// Attente d'un appel ordinaire.
const APPEL: Duration = Duration::from_secs(10);
/// Adresses données à la main pour cette machine, en JSON dans l'état local.
const ADRESSES: &str = "adresses";
/// Attente de la réponse d'une machine qu'on vient de retirer.
const ADIEU: Duration = Duration::from_secs(2);
/// Au plus une reprise de main par minute : voir [`Cluster::reprendre`].
const REPRISE: Duration = Duration::from_secs(60);
/// Temps laissé à une réponse pour partir avant de couper son lien.
const REPONSE: Duration = Duration::from_millis(200);
/// Raison d'une copie qui n'avance plus.
const INCOMPRIS: &str = "sa copie ne suit plus : version de Ruche trop ancienne, mettez-la à jour";
/// Raison d'une copie refaite sans effet.
const ENCORE: &str =
    "sa copie diffère de celle du maître même refaite : disque ou mémoire à vérifier";
/// Raison donnée quand deux copies s'accordent contre le maître.
const MAITRE_SEUL: &str = "sa copie et une autre s'accordent contre celle du maître : \
     vérifiez le disque du maître, ou choisissez-en un autre avec `ruche node ordre`";
/// Plus qu'aucune version n'envoie d'empreintes à la fois.
const EMPREINTES: usize = 64;
/// Attente du remplaçant, à l'arrêt du maître.
const RELEVE: Duration = Duration::from_secs(3);
const COPIES: &str = "elle a déjà ses propres sauvegardes";
/// Attente de la marraine par `ruche join`, avant de rendre la main.
const PATIENCE: Duration = Duration::from_secs(3);
/// Attente du passage des services d'une machine au cluster.
const RATTACHEMENT: Duration = Duration::from_secs(20);

/// Registre du moment, relu par le lien à chaque connexion.
#[derive(Debug, Default)]
struct Vivant(RwLock<Option<Registre>>);

impl Vivant {
    fn lire(&self) -> Option<Registre> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn poser(&self, r: Option<Registre>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = r;
    }
}

impl Annuaire for Vivant {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.lire()?.par_cle(cle)
    }
    fn toutes(&self) -> Vec<Machine> {
        self.lire().map(|r| r.machines).unwrap_or_default()
    }
}

/// Arrêt ou relance décidé en sauvegarde. Vide : le service est relancé.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Retenu {
    par: String,
    /// Valeur dans l'état du cluster à ce moment-là : si elle a changé depuis,
    /// un ordre plus récent est passé.
    avant: String,
    /// Marque écrite avec l'ordre : sa réponse perdue, elle dit s'il est passé.
    #[serde(default)]
    marque: u128,
}

/// Que faire d'un ordre donné en sauvegarde, au retour du maître.
#[derive(Debug, PartialEq, Eq)]
enum Rendre {
    Ecrire,
    /// Déjà passé : ce qui a changé depuis est plus récent.
    Fait,
    /// Un autre ordre est passé depuis.
    Oublier,
}

impl Retenu {
    /// `ecrit` : l'ordre dans l'état ; `rendu` : la dernière marque de cette
    /// machine.
    fn rendre(&self, ecrit: &str, rendu: &str) -> Rendre {
        if rendu == self.marque.to_string() {
            Rendre::Fait
        } else if ecrit == self.avant || ecrit == self.par {
            Rendre::Ecrire
        } else {
            Rendre::Oublier
        }
    }
}

/// Dernier ordre de sauvegarde que chaque machine a rendu au cluster.
fn cle_rendu(id: u64) -> String {
    format!("cluster/rendu/{id}")
}

fn valeurs(retenus: &BTreeMap<String, Retenu>) -> BTreeMap<String, String> {
    let paire = |(k, r): (&String, &Retenu)| (k.clone(), r.par.clone());
    retenus.iter().map(paire).collect()
}

/// Lien en marche.
#[derive(Debug, Clone)]
struct Marche {
    lien: Arc<Lien>,
    cle: ClePublique,
    tx: mpsc::Sender<ruche_lien::Arrivee>,
}

/// Cette machine dans le cluster ; ne fait rien tant qu'elle est seule.
pub struct Cluster {
    data: PathBuf,
    ecoute: SocketAddr,
    state: Arc<StateNode>,
    local: Arc<Local>,
    audit: Arc<dyn Trail>,
    registre: Arc<Vivant>,
    marche: Mutex<Option<Marche>>,
    entree: watch::Sender<Option<EntreeNoeuds>>,
    /// Port réservé aux machines, en plus du 443.
    port: watch::Sender<Option<u16>>,
    delais: Delais,
    /// Tenu pendant un changement de votants.
    voix: Arc<tokio::sync::Mutex<()>>,
    /// Maître que cette machine entend, dans un cluster copié.
    maitre_vu: Mutex<Option<u64>>,
    /// Chez le maître : machines dont la copie manque ou ne va pas, et pourquoi.
    soucis: Mutex<BTreeMap<u64, String>>,
    /// Depuis quand cette machine n'a plus de maître.
    sans_maitre: Mutex<Option<Instant>>,
    /// Machines reliées, et depuis quand sans coupure.
    presentes: Mutex<BTreeMap<u64, Instant>>,
    /// Déplacements inscrits à l'audit, pas encore écrits dans l'état.
    gestes: Mutex<BTreeSet<(String, &'static str, String)>>,
    /// Démarrage de cette machine.
    ne: Instant,
    /// Arrêts et relances décidés en sauvegarde, sous leur forme dans l'état.
    retenus: Mutex<BTreeMap<String, Retenu>>,
    /// Dernière reprise de main sur des machines plus à jour.
    reprise: Mutex<Option<Instant>>,
    /// Dernier ordre d'un témoin inscrit à l'audit comme refusé.
    refus: Mutex<Option<std::time::Instant>>,
    /// Ce que cette machine fait tourner ; donné une fois le nœud démarré.
    operateur: OnceLock<Arc<dyn Operator>>,
    /// Clés de cette machine ; donné avec l'opérateur.
    coffre: OnceLock<Arc<Keyring>>,
    /// API de cette machine, pour s'examiner comme le ferait `ruche doctor`.
    api: OnceLock<PathBuf>,
    /// Dernière remise de secrets inscrite à l'audit, par machine.
    remises: Mutex<BTreeMap<u64, remise::Remis>>,
    /// Ce que chaque témoin peut encore déposer.
    depots: Mutex<BTreeMap<u64, remise::Credit>>,
    /// Où passer les visiteurs que les autres machines transmettent.
    accueil: watch::Sender<Option<mpsc::Sender<crate::entree::moteur::Relayee>>>,
    /// Ce que cette machine accepte de l'extérieur.
    exposition: watch::Sender<Entree>,
    /// Places des visiteurs transmis aux autres.
    visiteurs: Arc<tokio::sync::Semaphore>,
    /// Places des connexions entre services de deux machines.
    passages: Arc<tokio::sync::Semaphore>,
    /// Services dont il a été dit qu'ils ne se joignent pas.
    injoignables: Mutex<BTreeMap<(crate::passages::Cible, u16), std::time::Instant>>,
    /// Dernier état connu de chaque autre machine.
    releves: Mutex<BTreeMap<u64, etats::Releve>>,
    /// Sites de cette machine que le DNS protège mal.
    caa: Mutex<BTreeMap<String, CaaVu>>,
    /// Dernière entrée du maître quand il a donné sa place à cette copie, s'il
    /// la dit, et l'édition de son registre.
    a_copier: Mutex<Option<(Option<u64>, Edition)>>,
    /// Où en est le passage de ses services au cluster.
    issue: Mutex<Option<rattacher::Issue>>,
    /// Dernier inventaire refusé.
    refusee: Mutex<Option<rattacher::Refusee>>,
    /// Ce que chaque machine peut encore proposer.
    demandes: Mutex<BTreeMap<u64, remise::Credit>>,
    /// Une modification du registre à la fois.
    tour: tokio::sync::Mutex<()>,
    /// Mises à jour des autres machines, ou de celle-ci sur ordre.
    conduite: Mutex<maj::Conduite>,
    /// Un seul envoi du programme à la fois.
    envoi: tokio::sync::Semaphore,
    demarre: Instant,
    /// Qui sert les passages d'administration menés ici.
    guichet: Mutex<Option<Weak<dyn Guichet>>>,
    /// Qui tient les copies des autres machines sur les disques d'ici.
    receveur: OnceLock<Weak<dyn Receveur>>,
    /// Moment du démarrage, en nanosecondes : le distingue des précédents.
    demarrage: u64,
    moi: Weak<Cluster>,
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cluster").finish_non_exhaustive()
    }
}

fn verrou<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn interne(e: impl std::fmt::Display) -> NoeudError {
    NoeudError::new(
        "R1510",
        e.to_string(),
        "vérifiez avec `ruche node` avant de recommencer ; détails : `ruche logs`",
    )
}

fn abimee(quoi: &str) -> NoeudError {
    NoeudError::new(
        "R1502",
        format!("carte {quoi} abîmée ou incomplète"),
        "recopiez-la en entier : `ruche node carte` la donne, elle commence par `ruche1.`",
    )
}

/// Nom de cette machine dans le cluster, tiré de son nom d'hôte.
pub fn mon_nom(hote: &str) -> Option<Name> {
    let court = hote.split('.').next()?.to_ascii_lowercase();
    let sain: String = court
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    sain.trim_matches('-').parse().ok()
}

impl Cluster {
    /// Ouvre le cluster de `state`, et relie cette machine si elle en a un.
    /// `ecoute` : adresse du 443.
    pub async fn ouvrir(
        data: PathBuf,
        ecoute: SocketAddr,
        state: Arc<StateNode>,
        local: Arc<Local>,
        audit: Arc<dyn Trail>,
    ) -> Result<Arc<Self>, String> {
        Suivi::demarrer();
        let registre = au_demarrage(&state, &local).map_err(|e| e.to_string())?;
        let retenus = local.lire(ARRETS).map_err(|e| e.to_string())?;
        let retenus = retenus.and_then(|b| serde_json::from_slice(&b).ok());
        let retenus: BTreeMap<String, Retenu> = retenus.unwrap_or_default();
        state.arrets_ici(valeurs(&retenus));
        let c = Arc::new_cyclic(|moi| Cluster {
            data,
            ecoute,
            state,
            local,
            audit,
            registre: Arc::new(Vivant::default()),
            marche: Mutex::default(),
            entree: watch::Sender::new(None),
            port: watch::Sender::new(None),
            delais: Delais::selon(options().election),
            soucis: Mutex::default(),
            voix: Arc::default(),
            maitre_vu: Mutex::default(),
            sans_maitre: Mutex::default(),
            presentes: Mutex::default(),
            gestes: Mutex::default(),
            ne: Instant::now(),
            retenus: Mutex::new(retenus),
            reprise: Mutex::default(),
            refus: Mutex::default(),
            operateur: OnceLock::new(),
            coffre: OnceLock::new(),
            api: OnceLock::new(),
            remises: Mutex::default(),
            depots: Mutex::default(),
            releves: Mutex::default(),
            caa: Mutex::default(),
            accueil: watch::Sender::new(None),
            exposition: watch::Sender::default(),
            visiteurs: Arc::new(tokio::sync::Semaphore::new(visites::VISITEURS)),
            passages: Arc::new(tokio::sync::Semaphore::new(passages::PASSAGES)),
            injoignables: Mutex::default(),
            a_copier: Mutex::default(),
            issue: Mutex::default(),
            refusee: Mutex::default(),
            demandes: Mutex::default(),
            tour: tokio::sync::Mutex::default(),
            conduite: Mutex::default(),
            envoi: tokio::sync::Semaphore::new(1),
            demarre: Instant::now(),
            guichet: Mutex::default(),
            receveur: OnceLock::new(),
            demarrage: (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH))
                .map_or(0, |d| d.as_nanos() as u64),
            moi: moi.clone(),
        });
        c.retrouver().await?;
        if registre.is_some() {
            c.registre.poser(registre);
            // Les services de cette machine ne dépendent pas de son lien.
            match c.demarrer() {
                Err(e) => ruche_journal::error!("lien entre machines arrêté : {e}"),
                Ok(m) if c.registre.par_cle(&m.cle).is_none() => ruche_journal::error!(
                    "la clé de cette machine a changé (noeud.cle perdu ?) : le cluster la refuse. \
                     Inscrivez-la à nouveau : `ruche node add <nom> <carte> --remplacer`"
                ),
                Ok(_) => {}
            }
            c.noter_entree();
        }
        tokio::spawn(veiller(c.moi.clone()));
        tokio::spawn(etats::suivre(c.moi.clone()));
        tokio::spawn(remise::tenir(c.moi.clone()));
        Ok(c)
    }

    /// Donne de quoi savoir ce que cette machine fait tourner.
    pub fn exploiter(&self, o: Arc<dyn Operator>, coffre: Arc<Keyring>, api: PathBuf) {
        let _ = self.api.set(api);
        let _ = self.coffre.set(coffre);
        let _ = self.operateur.set(o);
    }

    /// Le cluster, sans le garder en vie.
    pub fn faible(&self) -> Weak<Cluster> {
        self.moi.clone()
    }

    /// Entrée des autres machines sur le 443 ; `None` tant qu'on est seul.
    pub fn entree(&self) -> watch::Receiver<Option<EntreeNoeuds>> {
        self.entree.subscribe()
    }

    /// Port réservé aux machines, s'il y en a un.
    pub fn port(&self) -> watch::Receiver<Option<u16>> {
        self.port.subscribe()
    }

    /// Ce que cette machine accepte de l'extérieur.
    pub fn exposition(&self) -> watch::Receiver<Entree> {
        self.exposition.subscribe()
    }

    /// Port réservé et exposition, d'après le registre.
    fn noter_entree(&self) {
        let marche = verrou(&self.marche);
        let port = self.registre.lire().and_then(|r| {
            let moi = r.par_cle(&marche.as_ref()?.cle)?;
            r.ports.get(&moi.id).copied()
        });
        self.port
            .send_if_modified(|p| std::mem::replace(p, port) != port);
        drop(marche);
        let e = self.entree_ici();
        self.exposition.send_if_modified(|a| {
            let change = *a != e;
            *a = e;
            change
        });
    }

    /// Arrête le lien. Les autres machines voient celle-ci partir aussitôt.
    pub fn arreter(&self) {
        self.entree.send_replace(None);
        self.state.relier(None);
        if let Some(m) = verrou(&self.marche).take() {
            m.lien.arreter();
        }
    }

    /// Avant un arrêt voulu, le maître nomme son remplaçant : les autres n'ont
    /// pas à constater son absence.
    pub async fn passer_la_main(&self) {
        let (Some(r), Ok(v)) = (self.registre.lire(), self.state.vue()) else {
            return;
        };
        let reliees = self.reliees();
        let suivante = r.ordre.iter().copied().find(|id| {
            let confiance = r.numero(*id).is_some_and(|m| m.role == Role::Confiance);
            *id != v.id
                && confiance
                && v.votants.contains(id)
                && reliees.contains(id)
                && suit(&v, *id)
        });
        let Some(suivante) = suivante.filter(|_| v.chef == Some(v.id)) else {
            return;
        };
        let debut = Instant::now();
        if self.state.ceder(suivante).await.is_err() {
            return;
        }
        while debut.elapsed() < RELEVE && self.state.vue().is_ok_and(|n| n.chef != Some(suivante)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn demarrer(&self) -> Result<Marche, LienError> {
        let mut marche = verrou(&self.marche);
        if let Some(m) = &*marche {
            return Ok(m.clone());
        }
        let identite = Identite::ouvrir(&self.data)?;
        let cle = identite.cle();
        let (tx, rx) = mpsc::channel(64);
        let lien = Lien::demarrer(
            identite,
            self.registre.clone(),
            rx,
            Arc::new(Portier(self.moi.clone())),
            VERSION,
        )?;
        self.state
            .signer_avec(Arc::new(Identite::ouvrir(&self.data)?));
        self.state
            .relier(Some(Arc::new(ParLien(Arc::downgrade(&lien)))));
        tokio::spawn(diffuser(self.moi.clone(), lien.presences()));
        let m = Marche { lien, cle, tx };
        *marche = Some(m.clone());
        self.entree.send_replace(Some(EntreeNoeuds {
            alpn: vec![tls::ALPN.to_vec()],
            tx: m.tx.clone(),
        }));
        Ok(m)
    }

    /// Vrai si cette machine tient une copie de l'état du cluster.
    fn copie(&self) -> bool {
        (self.state.vue()).is_ok_and(|v| matches!(v.forme, Forme::Cluster { .. }))
    }

    /// Écrit le registre dans l'état du cluster si cette machine le tient, puis
    /// l'applique ici.
    async fn adopter(&self, r: Registre) -> Result<(), String> {
        self.adopter_avec(r, Vec::new()).await
    }

    /// Comme [`Cluster::adopter`], avec des arrêts écrits du même geste.
    async fn adopter_avec(&self, r: Registre, arrets: Vec<Command>) -> Result<(), String> {
        let tenu = self.copie() || self.numero(&r) == Some(r.fondateur) && !r.attend();
        if tenu && Registre::lire(&self.state.read()).as_ref() != Some(&r) {
            let ordre = match arrets.is_empty() {
                true => r.ecriture(),
                false => {
                    let tous = std::iter::once(r.ecriture()).chain(arrets);
                    let blobs = tous.filter_map(|c| match c {
                        Command::PutBlob { key, value } => Some((key, value)),
                        _ => None,
                    });
                    Command::PutBlobs(blobs.collect())
                }
            };
            self.state.write(ordre).await.map_err(|e| e.to_string())?;
        }
        self.installer(r)
    }

    /// Mon numéro dans ce registre.
    fn numero(&self, r: &Registre) -> Option<u64> {
        let cle = Identite::ouvrir(&self.data).ok()?.cle();
        r.par_cle(&cle).map(|m| m.id)
    }

    /// Applique un registre ici, et le retient pour le prochain démarrage.
    fn installer(&self, r: Registre) -> Result<(), String> {
        let texte = serde_json::to_vec(&r).map_err(|e| e.to_string())?;
        self.local
            .ecrire(RETENU, &texte)
            .map_err(|e| e.to_string())?;
        self.registre.poser(Some(r));
        if let Some(m) = &*verrou(&self.marche) {
            m.lien.revoir();
        }
        self.noter_entree();
        Ok(())
    }

    fn adresses(&self, cle: &ClePublique) -> Vec<String> {
        let ip = self.ecoute.ip();
        let locales = match ip {
            IpAddr::V4(a) if !a.is_unspecified() => vec![a],
            _ => cartes(),
        };
        let connue = self.registre.par_cle(cle).map(|m| m.adresses);
        let etat = self.state.read();
        devinees(&etat, connue.as_deref(), &locales, self.ecoute.port())
    }

    /// Où joindre cette machine : adresses données, et alors retenues, sinon
    /// celles retenues, sinon devinées.
    async fn joignable(
        &self,
        cle: &ClePublique,
        donnees: &[String],
    ) -> Result<Vec<String>, NoeudError> {
        let mut out = Vec::new();
        for a in donnees {
            out.push(completer(a).map_err(|e| {
                NoeudError::new("R1508", e, "exemple : --adresse maison.example.org:443")
            })?);
        }
        if !out.is_empty() {
            let texte = serde_json::to_vec(&out).map_err(interne)?;
            self.local.ecrire(ADRESSES, &texte).map_err(interne)?;
            return Ok(out);
        }
        let retenues = self.local.lire(ADRESSES).map_err(interne)?;
        let retenues: Option<Vec<String>> = retenues.and_then(|b| serde_json::from_slice(&b).ok());
        Ok(retenues.unwrap_or_else(|| self.adresses(cle)))
    }

    /// Carte de cette machine.
    async fn ma_carte(&self, donnees: &[String]) -> Result<CarteVue, NoeudError> {
        let cle = Identite::ouvrir(&self.data).map_err(interne)?.cle();
        let adresses = self.joignable(&cle, donnees).await?;
        let c = Carte { cle, adresses };
        if !donnees.is_empty() {
            self.corriger(&c).await?;
        }
        Ok(CarteVue {
            carte: c.texte().map_err(interne)?,
            empreinte: c.cle.empreinte(),
            adresses: c.adresses,
        })
    }

    /// Une adresse donnée après coup vaut aussi pour les machines déjà
    /// reliées, si celle-ci tient le registre.
    async fn corriger(&self, c: &Carte) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let Some(mut r) = self.registre.lire().filter(|r| !r.attend()) else {
            return Ok(());
        };
        match r.par_cle(&c.cle) {
            Some(m) if self.menee_ici(&r).is_ok() && r.adresser(m.id, &c.adresses) => {
                self.adopter(r).await.map_err(interne)
            }
            _ => Ok(()),
        }
    }

    /// Rend cette machine seule, avec l'état qu'elle avait avant d'entrer dans
    /// le cluster ; la dernière machine garde celui du cluster.
    async fn oublier(&self) -> Result<(), String> {
        let texte = |e: &dyn std::fmt::Display| e.to_string();
        self.degeler().await.map_err(|e| texte(&e))?;
        *verrou(&self.issue) = None;
        *verrou(&self.refusee) = None;
        self.rendre_copie().await?;
        self.local.ecrire(RETENU, b"").map_err(|e| texte(&e))?;
        verrou(&self.soucis).clear();
        self.registre.poser(None);
        self.noter_entree();
        self.entree.send_replace(None);
        let moi = self.moi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            let Some(c) = moi.upgrade() else { return };
            let _tour = c.tour.lock().await;
            if c.registre.lire().is_none() {
                c.arreter();
            }
        });
        Ok(())
    }

    /// Reprend l'état d'avant le cluster.
    async fn rendre_copie(&self) -> Result<(), String> {
        let texte = |e: &dyn std::fmt::Display| e.to_string();
        let derniere = (self.registre.lire()).is_some_and(|r| r.machines.len() == 1);
        let revenue =
            self.copie() && !derniere && self.state.revenir_seule().await.map_err(|e| texte(&e))?;
        if Registre::lire(&self.state.read()).is_some() {
            let r = self.state.write(Registre::oubli()).await;
            r.map_err(|e| texte(&e))?;
        }
        if !revenue {
            let r = self.state.changer_forme(Forme::Seule).await;
            r.map_err(|e| texte(&e))?;
        }
        Ok(())
    }

    /// Retire une machine du cluster. Nommer celle-ci la fait partir.
    async fn evincer(&self, nom: &str) -> Result<Exclusion, NoeudError> {
        let tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let (mut r, m) = self.trouver(nom)?;
        if r.attend() {
            return Err(self.en_attente(&r));
        }
        let marche = self.demarrer().map_err(interne)?;
        let ici = m.cle == marche.cle;
        if ici {
            let maitre = self.maitre(&r).unwrap_or(r.fondateur);
            if (r.fondateur == m.id || maitre == m.id) && r.machines.len() > 1 {
                return Err(NoeudError::new(
                    "R1511",
                    "cette machine a créé le cluster ou en est le maître : elle ne peut pas en sortir la première",
                    "retirez d'abord les autres : `ruche node evict <nom>`",
                ));
            }
            let prevenue = maitre == m.id
                || marche
                    .lien
                    .appeler(maitre, DEPART, Vec::new(), APPEL)
                    .await
                    .is_ok();
            self.oublier().await.map_err(interne)?;
            return Ok(Exclusion {
                ici,
                prevenue,
                recus: Vec::new(),
                confiance: false,
                arretes: Vec::new(),
                absents: Vec::new(),
            });
        }
        self.menee_ici(&r)?;
        // Ce qu'elle a eu en mémoire, avant que ses services ne la perdent.
        let recus = crate::remise::besoins_de(&self.state.read(), &r, m.id).noms();
        let (arrets, arretes) = self.relever(&mut r, &m)?;
        r.retirer(m.id);
        let absents = self.absents(&r);
        self.tracer("node-evict", &m).await.map_err(interne)?;
        let _voix = self.voix.lock().await;
        self.retirer_voix(&r, m.id).await.map_err(interne)?;
        // Sa clé d'abord n'ouvre plus rien ; elle l'apprend ensuite.
        let adieu = self.congedier(&r, &m);
        self.adopter_avec(r, arrets).await.map_err(interne)?;
        drop(tour);
        let prevenue = adieu.await;
        Ok(Exclusion {
            ici,
            prevenue,
            arretes,
            absents,
            recus,
            confiance: m.role == Role::Confiance,
        })
    }

    /// Le registre, et la machine de ce nom.
    fn trouver(&self, nom: &str) -> Result<(Registre, Machine), NoeudError> {
        let r = self.registre.lire().ok_or_else(|| {
            NoeudError::new(
                "R1512",
                "cette machine est seule",
                "pour en ajouter une : `ruche node add <nom> <carte>`",
            )
        })?;
        let Some(m) = r.nommee(nom).cloned() else {
            let noms: Vec<&str> = r.machines.iter().map(|m| m.nom.as_str()).collect();
            return Err(NoeudError::new(
                "R1512",
                format!("aucune machine ne s'appelle « {nom} »"),
                format!("machines : {}", noms.join(", ")),
            ));
        };
        Ok((r, m))
    }

    /// Fait passer les liens d'une machine par un port réservé ; 443 : partagé
    /// avec les sites, comme au départ.
    async fn changer_port(&self, nom: &str, port: u16) -> Result<(), NoeudError> {
        // 30000 : administration à distance ; 30010 à 30299 : portes `tls`.
        if [0, 80, 30_000].contains(&port) || (30_010..=30_299).contains(&port) {
            return Err(NoeudError::new(
                "R1513",
                format!("port {port} déjà réservé à un autre usage"),
                "prenez 30001, ou 443 pour revenir au port des sites",
            ));
        }
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let (mut r, m) = self.trouver(nom)?;
        self.menee_ici(&r)?;
        r.reserver(m.id, (port != 443).then_some(port));
        self.adopter(r).await.map_err(interne)
    }

    async fn changer_entree(&self, nom: &str, e: &Exposition) -> Result<(), NoeudError> {
        let entree = e.entree()?;
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let (mut r, m) = self.trouver(nom)?;
        self.menee_ici(&r)?;
        match r.exposer(m.id, entree) {
            true => {
                self.lisible(&r)?;
                self.adopter(r).await.map_err(interne)
            }
            false => Ok(()),
        }
    }

    async fn changer_auto(&self, nom: &str, oui: bool) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let (mut r, m) = self.trouver(nom)?;
        self.menee_ici(&r)?;
        if !r.laisser_placer(m.id, oui) {
            return Ok(());
        }
        self.lisible(&r)?;
        self.adopter(r).await.map_err(interne)
    }

    /// Refuse un registre que des machines plus anciennes ne sauraient pas lire.
    fn lisible(&self, r: &Registre) -> Result<(), NoeudError> {
        self.state.admet(&r.ecriture()).map_err(|e| match e {
            StateError::TropTot(e) => NoeudError::new(
                "R1523",
                e.to_string(),
                "rien n'a été changé ; mettez ces machines à jour (`ruche node plan`)",
            ),
            e => interne(e),
        })
    }

    /// À appeler en tenant `tour`, avant de changer le registre : celui de
    /// l'état peut être plus récent que celui que cette machine suit, juste
    /// après une copie ou une élection.
    async fn aligner_maitre(&self) -> Result<(), NoeudError> {
        if (self.registre.lire()).is_none_or(|r| self.menee_ici(&r).is_err()) {
            return Ok(());
        }
        let sans_maitre = || {
            NoeudError::new(
                "R1507",
                "cette machine rattrape encore le cluster",
                "réessayez dans une minute ; état des machines : `ruche node`",
            )
        };
        let v = self.state.vue().map_err(interne)?;
        if v.forme == Forme::Seule {
            return Ok(());
        }
        let limite = Instant::now() + APPEL / 2;
        while self.state.vue().map_err(interne)?.appliquee < v.derniere {
            if Instant::now() > limite {
                return Err(sans_maitre());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let edition = |r: &Registre| (r.generation, r.revision);
        let ecrit = Registre::lire(&self.state.read()).filter(|e| self.numero(e).is_some());
        let suivi = self.registre.lire();
        match ecrit.filter(|e| suivi.as_ref().is_none_or(|s| edition(s) < edition(e))) {
            Some(e) => self.installer(e).map_err(interne),
            None => Ok(()),
        }
    }

    fn en_attente(&self, r: &Registre) -> NoeudError {
        let marraine = r.numero(r.fondateur).map(|m| m.cle.empreinte());
        NoeudError::new(
            "R1504",
            format!(
                "cette machine attend d'être inscrite par celle d'empreinte {}",
                marraine.unwrap_or_default()
            ),
            "pour y renoncer : `ruche join --annuler`",
        )
    }

    /// Inscrit des machines par leur carte. Tout passe, ou rien ne change ;
    /// refaire la même demande ne change rien.
    async fn inscrire(&self, d: Inscriptions) -> Result<Bilan, NoeudError> {
        let mut voulues = Vec::new();
        for i in &d.machines {
            let nom: Name = i.nom.parse().map_err(|e| {
                NoeudError::new(
                    "R1505",
                    format!("nom de machine refusé : {e}"),
                    "exemple : `ruche node add pc <carte>`",
                )
            })?;
            let carte = Carte::lire(&i.carte).ok_or_else(|| abimee(&format!("de « {nom} »")))?;
            let entree = i.entree.as_ref().map(Exposition::entree).transpose()?;
            voulues.push((nom, carte, i, entree));
        }
        let ici = Identite::ouvrir(&self.data).map_err(interne)?.cle();
        let adresses = self.joignable(&ici, &d.adresses).await?;
        let tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let avant = self.registre.lire();
        if let Some(r) = avant.as_ref().filter(|r| r.attend()) {
            return Err(self.en_attente(r));
        }
        let mut r = match &avant {
            Some(r) => r.clone(),
            None => {
                // Le nom déclaré pour cette machine l'emporte sur son nom d'hôte.
                let declaree = voulues.iter().find(|(_, c, _, _)| c.cle == ici);
                let nom = match declaree {
                    Some((n, _, _, _)) => n.clone(),
                    None => self.nom_d_hote()?,
                };
                Registre::nouveau(nom, ici, adresses.clone())
            }
        };
        if avant.is_some() {
            self.menee_ici(&r)?;
        }
        if let Some(moi) = r.par_cle(&ici)
            && moi.adresses.is_empty() | !d.adresses.is_empty()
        {
            r.adresser(moi.id, &adresses);
        }
        let mut b = Bilan::default();
        let mut sorties: Vec<Machine> = Vec::new();
        let mut arrets = Vec::new();
        for m in r.machines.clone() {
            let citee = voulues.iter().any(|(n, _, _, _)| *n == m.nom);
            if d.complete && !citee && m.cle != ici {
                if d.retirer {
                    let (ordres, noms) = self.relever(&mut r, &m)?;
                    arrets.extend(ordres);
                    b.arretes.extend(noms);
                    b.retirees.push(m.nom.to_string());
                    r.retirer(m.id);
                    sorties.push(m);
                } else {
                    b.en_trop.push(m.nom.to_string());
                }
            }
        }
        let mut entrees = Vec::new();
        let mut autos = Vec::new();
        for (nom, carte, i, entree) in voulues {
            entrees.extend(entree.map(|e| (nom.clone(), e)));
            autos.extend(i.auto.map(|a| (nom.clone(), a)));
            let role = if i.temoin {
                Role::Temoin
            } else {
                Role::Confiance
            };
            if let Some(m) = r.par_cle(&carte.cle)
                && m.nom != nom
            {
                return Err(NoeudError::new(
                    "R1505",
                    format!("la carte de « {nom} » est celle de « {} »", m.nom),
                    "une clé ne sert qu'à une machine : vérifiez les deux cartes",
                ));
            }
            match r.nommee(nom.as_str()).cloned() {
                Some(m) if m.cle == carte.cle => {
                    if m.role != role {
                        return Err(NoeudError::new(
                            "R1514",
                            format!("« {nom} » est déjà inscrite avec l'autre rôle"),
                            format!(
                                "pour en changer : `ruche node role {nom} confiance` ou `temoin`"
                            ),
                        ));
                    }
                    if r.adresser(m.id, &carte.adresses) {
                        b.changees.push(nom.to_string());
                    } else {
                        b.inchangees.push(nom.to_string());
                    }
                }
                Some(m) if !d.retirer || m.cle == ici => {
                    return Err(NoeudError::new(
                        "R1505",
                        format!(
                            "« {nom} » est inscrite avec une autre clé (empreinte {}, carte reçue {})",
                            m.cle.empreinte(),
                            carte.cle.empreinte()
                        ),
                        "machine réinstallée ? Vérifiez sa carte, puis relancez avec `--remplacer` (`node apply` : `--retirer`)",
                    ));
                }
                ancienne => {
                    if let Some(m) = ancienne {
                        let (ordres, noms) = self.relever(&mut r, &m)?;
                        arrets.extend(ordres);
                        b.arretes.extend(noms);
                        r.retirer(m.id);
                        b.remplacees.push(nom.to_string());
                        sorties.push(m);
                    } else {
                        b.ajoutees.push(nom.to_string());
                    }
                    r.ajouter(nom, carte.cle, role, carte.adresses);
                }
            }
        }
        // Après les inscriptions : toute machine déjà là reste exposée quand la
        // première est cachée.
        for (nom, entree) in entrees {
            if let Some(m) = r.nommee(nom.as_str()).map(|m| m.id)
                && r.exposer(m, entree)
            {
                b.inchangees.retain(|n| *n != nom.as_str());
                b.entrees.push(nom.to_string());
            }
        }
        for (nom, auto) in autos {
            if let Some(m) = r.nommee(nom.as_str()).map(|m| m.id)
                && r.laisser_placer(m, auto)
            {
                b.inchangees.retain(|n| *n != nom.as_str());
                b.autos.push(nom.to_string());
            }
        }
        self.lisible(&r)?;
        if !sorties.is_empty() {
            b.absents = self.absents(&r);
        }
        let mut adieux = Vec::new();
        if avant.as_ref() != Some(&r) {
            for nom in b.ajoutees.iter().chain(&b.remplacees) {
                if let Some(m) = r.nommee(nom) {
                    self.tracer("node-add", m).await.map_err(interne)?;
                }
            }
            for m in &sorties {
                self.tracer("node-evict", m).await.map_err(interne)?;
            }
            if avant.is_none() {
                // Un lien d'avant peut finir de s'arrêter.
                self.arreter();
            }
            adieux.extend(sorties.iter().map(|m| self.congedier(&r, m)));
            self.adopter_avec(r, arrets).await.map_err(interne)?;
        }
        self.demarrer().map_err(interne)?;
        drop(tour);
        futures::future::join_all(adieux).await;
        Ok(b)
    }

    /// Envoie à une machine retirée le registre sans elle ; elle redevient
    /// seule. À demander avant [`Cluster::adopter`], à attendre après. Faux si
    /// elle est absente.
    fn congedier(&self, r: &Registre, m: &Machine) -> impl Future<Output = bool> + use<> {
        let marche = verrou(&self.marche).clone();
        let corps = serde_json::to_vec(r).unwrap_or_default();
        let envoi = marche.map(|x| x.lien.congedier(m.id, REGISTRE, corps, ADIEU));
        async move {
            match envoi {
                Some(e) => e.await,
                None => false,
            }
        }
    }

    /// Comme [`Cluster::reprendre`], si le registre est toujours `vu` : sinon
    /// l'autre machine a seulement appris le suivant avant de répondre.
    fn passer_devant(&self, vu: Registre) {
        let moi = self.moi.clone();
        tokio::spawn(async move {
            let Some(c) = moi.upgrade() else { return };
            if c.registre.lire().as_ref() == Some(&vu)
                && let Err(e) = c.reprendre().await
            {
                ruche_journal::error!("registre du cluster : {e}");
            }
        });
    }

    /// Une machine a un registre plus récent que celui-ci, ou autre : le maître
    /// a été rétabli depuis une sauvegarde. Son registre passe devant, puisque
    /// lui seul le change.
    async fn reprendre(&self) -> Result<(), String> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await.map_err(|e| e.message)?;
        let Some(mut r) = self.registre.lire() else {
            return Ok(());
        };
        if self.menee_ici(&r).is_err() {
            return Ok(());
        }
        // Une machine piratée peut le prétendre sans fin.
        let avant = verrou(&self.reprise).replace(Instant::now());
        if let Some(t) = avant.filter(|t| t.elapsed() < REPRISE) {
            verrou(&self.reprise).replace(t);
            return Ok(());
        }
        r.avancer();
        ruche_journal::warn!(
            "une machine a un registre plus récent (sauvegarde rétablie ici ?) : celui-ci l'emporte ; \
             vérifiez `ruche node`"
        );
        self.adopter(r).await
    }

    fn nom_d_hote(&self) -> Result<Name, NoeudError> {
        let hote = nix::unistd::gethostname().unwrap_or_default();
        let hote = hote.to_string_lossy();
        mon_nom(&hote).ok_or_else(|| {
            NoeudError::new(
                "R1505",
                format!("nom d'hôte inutilisable : {hote}"),
                "changez-le : `sudo hostnamectl set-hostname <nom>`",
            )
        })
    }

    /// Refuse une machine déjà en cluster, ou qui a des services.
    fn libre_de_rejoindre(&self) -> Result<(), NoeudError> {
        if (self.registre.lire()).is_some_and(|r| !r.attend() && r.machines.len() > 1) {
            return Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans un autre cluster",
                "voyez lequel : `ruche node`. Pour en sortir : `ruche node evict <son nom>`",
            ));
        }
        let ouvert = self.coffre.get().is_some_and(|c| !c.is_locked());
        if self.a_des_services() && !ouvert {
            return Err(NoeudError::new(
                "R1503",
                "cette machine a déjà des services ou des données, et elle est verrouillée",
                "rien n'a changé ; lancez-y `ruche unlock`, puis recommencez : ses secrets passeront au cluster",
            ));
        }
        if let Some(quoi) = self.a_des_copies() {
            return Err(NoeudError::new(
                "R1503",
                format!(
                    "cette machine a déjà {quoi} : dans un cluster, elle ne saurait plus ouvrir ses copies"
                ),
                "rien n'a changé. Sans copie à garder : `ruche delete disque <nom> -n plateforme` si elle n'a encore aucune clé de copie, sinon réinstallez-la, puis rejoignez et redéclarez ses disques",
            ));
        }
        Ok(())
    }

    /// Le maître, à la connaissance de cette machine.
    fn maitre(&self, r: &Registre) -> Option<u64> {
        match self.state.vue() {
            Ok(v) if matches!(v.forme, Forme::Cluster { .. }) => v.chef,
            _ => r.ordre.first().copied(),
        }
    }

    /// Les changements du registre se font sur le maître, seul : deux machines
    /// qui le changent en même temps s'effaceraient l'une l'autre.
    fn menee_ici(&self, r: &Registre) -> Result<(), NoeudError> {
        let maitre = self.maitre(r);
        if maitre.is_some() && maitre == self.numero(r) {
            return Ok(());
        }
        let nom = maitre.and_then(|id| r.numero(id)).map(|m| &m.nom);
        Err(match nom {
            Some(nom) => NoeudError::new(
                "R1507",
                "cette commande se lance sur le maître du cluster",
                format!("lancez-la sur {nom}"),
            ),
            None => NoeudError::new(
                "R1507",
                "le cluster n'a pas de maître en ce moment",
                "réessayez dans une minute ; état des machines : `ruche node`",
            ),
        })
    }

    /// N'accepte plus que la machine de cette carte, et attend d'elle le
    /// registre. L'ordre avec son `ruche node add` ne compte pas.
    async fn rejoindre(&self, carte: &str, adresses: &[String]) -> Result<Arrivee, NoeudError> {
        let c = Carte::lire(carte).ok_or_else(|| abimee("de l'autre machine"))?;
        let moi = self.ma_carte(adresses).await?;
        {
            let _tour = self.tour.lock().await;
            // Un ancien refus ne compte plus : la suite dira ce qu'il en est.
            *verrou(&self.issue) = None;
            *verrou(&self.refusee) = None;
            let ici = Identite::ouvrir(&self.data).map_err(interne)?.cle();
            if c.cle == ici {
                return Err(NoeudError::new(
                    "R1502",
                    "cette carte est celle de cette machine",
                    "donnez celle de l'autre : lancez-y `ruche node carte`",
                ));
            }
            let deja = self.registre.lire().filter(|r| {
                r.par_cle(&c.cle)
                    .is_some_and(|m| !r.attend() || m.adresses == c.adresses)
            });
            if deja.is_none() {
                self.libre_de_rejoindre()?;
                let nom = self.nom_d_hote()?;
                let marraine = "marraine".parse().map_err(interne)?;
                self.arreter();
                self.adopter(Registre::provisoire(
                    (nom, ici),
                    (marraine, c.cle),
                    c.adresses,
                ))
                .await
                .map_err(interne)?;
            }
            // Rappelle tout de suite, sans attendre le prochain essai.
            self.demarrer().map_err(interne)?.lien.revoir();
        }
        let debut = Instant::now();
        let reliee = loop {
            if let Some(a) = self.marraine_reliee(&c.cle) {
                break Some(a);
            }
            if debut.elapsed() > PATIENCE {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let issue = match reliee {
            Some(_) => self.suivre_rattachement().await,
            None => None,
        };
        let (mut rattachee, mut souci, mut conflits) = (None, None, Vec::new());
        match issue {
            Some(rattacher::Issue::Fait(r)) => rattachee = Some(r),
            Some(rattacher::Issue::Conflits(c)) => conflits = c,
            Some(rattacher::Issue::Attente(e)) => souci = Some(e),
            None => {}
        }
        let (nom, par) = reliee.unzip();
        Ok(Arrivee {
            rattachee,
            souci,
            conflits,
            nom,
            par,
            empreinte: c.cle.empreinte(),
            carte: moi.carte,
        })
    }

    /// Attend que les services de cette machine soient dans le cluster ; `None` :
    /// elle n'en a pas, ou ils y étaient déjà.
    async fn suivre_rattachement(&self) -> Option<rattacher::Issue> {
        use rattacher::Issue;
        let debut = Instant::now();
        loop {
            let issue = verrou(&self.issue).clone();
            let seule = self.state.vue().is_ok_and(|v| v.forme == Forme::Seule);
            match issue {
                Some(Issue::Fait(_)) if !seule => return issue,
                Some(Issue::Conflits(_)) => return issue,
                _ if !seule || self.vierge() => return None,
                _ if debut.elapsed() < RATTACHEMENT => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Some(Issue::Attente(_)) => return issue,
                _ => return Some(Issue::Attente("le maître n'a pas encore répondu".into())),
            }
        }
    }

    /// Mon nom et celui de la marraine, une fois inscrite et reliée.
    fn marraine_reliee(&self, cle: &ClePublique) -> Option<(String, String)> {
        let r = self.registre.lire().filter(|r| !r.attend())?;
        let m = verrou(&self.marche).clone()?;
        let marraine = r.par_cle(cle)?;
        let presences = m.lien.presences();
        let reliee = presences.borrow().get(&marraine.id)?.reliee;
        reliee.then(|| Some((r.par_cle(&m.cle)?.nom.to_string(), marraine.nom.to_string())))?
    }

    /// Renonce à une arrivée en attente.
    async fn annuler(&self) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        match self.registre.lire() {
            Some(r) if r.attend() => self.oublier().await.map_err(interne),
            Some(_) => Err(NoeudError::new(
                "R1504",
                "cette machine est déjà dans le cluster",
                "pour en sortir : `ruche node evict <son nom>`",
            )),
            None => Ok(()),
        }
    }

    /// Inscrit un changement du registre au journal d'audit ; sans trace, pas
    /// de changement.
    async fn tracer(&self, action: &str, m: &Machine) -> Result<(), String> {
        self.audit
            .commit(AuditEntry {
                at: SystemTime::now(),
                actor: format!("noeud:{}", m.nom),
                action: action.into(),
                target: format!("noeud/{}", m.nom),
                outcome: Outcome::Ok,
                details: Some(json!({ "cle": m.cle.empreinte() })),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Registre envoyé par une machine de confiance.
    async fn recevoir_registre(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let neuf: Registre = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        let _tour = self.tour.lock().await;
        let Some(ancien) = self.registre.lire() else {
            // Elle vient de lire son départ dans sa copie de l'état.
            return Ok(Vec::new());
        };
        if de.role != Role::Confiance {
            return Err("le registre ne vient pas d'un témoin".into());
        }
        // Aucun autre membre que le maître ne la fait partir. Sans maître
        // connu, elle s'en tient à celui qui est choisi tant qu'elle le joint.
        let v = self.state.vue().map_err(|e| e.to_string())?;
        let choisi = ancien.ordre.first().copied();
        let choisi = choisi.filter(|c| self.reliees().contains(c));
        let maitre = v.chef.filter(|_| self.copie()).or(choisi);
        if maitre.is_some_and(|m| m != de.id) {
            return Err("le registre ne vient que du maître".into());
        }
        let ici = Identite::ouvrir(&self.data).map_err(|e| e.to_string())?;
        let ancien_id = ancien.par_cle(&ici.cle()).map(|m| m.id);
        let neuve = neuf.par_cle(&ici.cle());
        let auteur = neuf.par_cle(&de.cle);
        if auteur.as_ref().is_none_or(|m| m.role != Role::Confiance) || neuf.attend() {
            return Err("registre où son auteur n'est pas de confiance".into());
        }
        let (n, a) = (
            (neuf.generation, neuf.revision),
            (ancien.generation, ancien.revision),
        );
        if n < a || (n == a && neuf != ancien) {
            return Ok(PERIME.to_vec());
        }
        if n > a {
            // Tant qu'elle copie l'état, elle y lit le registre ; un envoi
            // direct ne sert qu'à apprendre son départ.
            if self.copie() && neuve.as_ref().is_some_and(|m| m.id == v.id) {
                return Ok(Vec::new());
            }
            let Some(moi) = neuve else {
                ruche_journal::warn!("{} a retiré cette machine du cluster", de.nom);
                self.oublier().await?;
                return Ok(Vec::new());
            };
            if ancien.attend() {
                self.tracer("node-join", &moi).await?;
                let par = auteur.map(|m| m.nom.to_string());
                ruche_journal::info!(
                    "cluster de {} rejoint sous le nom {}",
                    par.unwrap_or_default(),
                    moi.nom
                );
            }
            if self.copie() {
                // Retirée pendant son absence, puis inscrite à nouveau.
                self.rendre_copie().await?;
            }
            self.adopter(neuf).await?;
            if ancien_id != Some(moi.id) {
                self.relancer();
            }
        }
        Ok(Vec::new())
    }

    /// Refait les liens sous un nouveau numéro, une fois la réponse partie.
    fn relancer(&self) {
        let moi = self.moi.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            let Some(c) = moi.upgrade() else { return };
            let _tour = c.tour.lock().await;
            if c.registre.lire().is_some() {
                c.arreter();
                if let Err(e) = c.demarrer() {
                    ruche_journal::error!("lien entre machines : {e}");
                }
            }
        });
    }

    /// Une machine annonce qu'elle quitte le cluster.
    async fn depart(&self, de: &Machine) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await.map_err(|e| e.message)?;
        let mut r = self.registre.lire().ok_or("pas de cluster ici")?;
        self.menee_ici(&r).map_err(|e| e.message)?;
        self.tracer("node-leave", de).await?;
        r.retirer(de.id);
        let _voix = self.voix.lock().await;
        self.retirer_voix(&r, de.id).await?;
        // Après la réponse : la retirer coupe le lien.
        let moi = self.moi.clone();
        self.state
            .write(r.ecriture())
            .await
            .map_err(|e| e.to_string())?;
        let texte = serde_json::to_vec(&r).map_err(|e| e.to_string())?;
        self.local
            .ecrire(RETENU, &texte)
            .map_err(|e| e.to_string())?;
        self.registre.poser(Some(r));
        tokio::spawn(async move {
            tokio::time::sleep(REPONSE).await;
            if let Some(c) = moi.upgrade()
                && let Some(m) = &*verrou(&c.marche)
            {
                m.lien.revoir();
            }
        });
        Ok(Vec::new())
    }

    /// Retire la voix d'une machine avant qu'elle parte : après, elle compterait
    /// encore dans la majorité sans plus jamais répondre. `r` : sans elle. À
    /// appeler en tenant `voix`.
    async fn retirer_voix(&self, r: &Registre, id: u64) -> Result<(), String> {
        let limite = Instant::now() + APPEL;
        loop {
            let v = self.state.vue().map_err(|e| e.to_string())?;
            if !v.votants.contains(&id) && !v.copies.contains(&id) {
                return Ok(());
            }
            let pretes = v.votants.union(&v.copies).copied().collect();
            let a_jour = |id| suit(&v, id);
            let (votants, copies) = veille::places(r, v.id, &v.votants, &pretes, &a_jour);
            let change = self.state.membres(&votants, &copies);
            match tokio::time::timeout_at(limite, change).await {
                Ok(Ok(())) => {}
                // Un changement précédent finit peut-être.
                Ok(Err(e)) if Instant::now() > limite => return Err(e.to_string()),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) => return Err("les autres machines ne répondent pas".into()),
            }
        }
    }

    /// Machines qui lisent déjà le registre dans leur copie, si c'est à cette
    /// machine de prévenir les autres.
    fn a_prevenir(&self, r: &Registre) -> Option<BTreeSet<u64>> {
        let moi = r.numero(self.numero(r)?)?;
        if moi.role != Role::Confiance || r.attend() {
            return None;
        }
        match self.state.vue() {
            Ok(v) if matches!(v.forme, Forme::Cluster { .. }) => {
                Some(v.votants.union(&v.copies).copied().collect())
            }
            _ => (moi.id == r.fondateur).then(BTreeSet::new),
        }
    }

    /// Le maître propose à cette machine de tenir une copie de l'état.
    async fn prendre_place(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let _tour = self.tour.lock().await;
        let offre: Offre = serde_json::from_slice(corps).map_err(|e| e.to_string())?;
        let id = offre.id;
        let r = self.registre.lire().filter(|r| !r.attend());
        let r = r.ok_or("registre pas encore reçu")?;
        let moi = r.numero(id).filter(|m| self.numero(&r) == Some(m.id));
        let moi = moi.ok_or("registre pas encore à jour")?;
        if de.role != Role::Confiance {
            return Err("la place ne vient pas d'un témoin".into());
        }
        if let Some(raison) = separees(VERSION, &offre.version) {
            return Err(raison);
        }
        // Celui du maître a reculé : le sien ne passerait plus jamais devant.
        let edition = |r: &Registre| (r.generation, r.revision);
        let (sien, suivi) = (edition(&offre.registre), edition(&r));
        let devance = suivi > sien || suivi == sien && r != offre.registre;
        let annonce = Annonce::ici();
        if !annonce.lit(offre.niveau) {
            return Err(format!(
                "{VERSION} est trop ancien pour lire l'état du cluster"
            ));
        }
        let temoin = moi.role == Role::Temoin;
        let v = self.state.vue().map_err(|e| e.to_string())?;
        let texte = |e: StateError| e.to_string();
        match v.forme {
            Forme::Cluster { .. } if v.id == id && !offre.refaire => {
                self.state
                    .changer_forme(Forme::Cluster { temoin })
                    .await
                    .map_err(texte)?;
            }
            Forme::Seule if r.fondateur == id => {
                return Err("cette machine a créé le cluster".into());
            }
            Forme::Seule if self.a_des_copies().is_some() => return Err(COPIES.into()),
            forme => {
                let apportee = match forme {
                    Forme::Seule => {
                        let r = self.apporter(de, offre.rattachee).await;
                        self.noter_souci(id, r.as_ref().err().cloned(), &[]);
                        Some(r?)
                    }
                    _ => None,
                };
                // Lue seulement une fois la copie en place.
                *verrou(&self.issue) = apportee.map(rattacher::Issue::Fait);
                self.state.copie_neuve(id, temoin).await.map_err(texte)?;
                rattacher::coupure("copie");
                self.copie_prise().await.map_err(|e| e.to_string())?;
                match forme {
                    Forme::Seule => ruche_journal::info!(
                        "cette machine tient maintenant une copie de l'état du cluster ; \
                         ses propres réglages sont gardés à part et reviennent si elle en sort"
                    ),
                    Forme::Cluster { .. } => {
                        ruche_journal::warn!("{} fait refaire la copie de l'état", de.nom);
                    }
                }
            }
        }
        *verrou(&self.a_copier) = Some((offre.derniere, sien));
        let prise = Prise {
            demarrage: self.demarrage,
            annonce,
            empreintes: self.state.read().empreintes().collect(),
            incompris: self.state.incompris(),
            devance,
        };
        serde_json::to_vec(&prise).map_err(|e| e.to_string())
    }

    fn a_des_services(&self) -> bool {
        let etat = self.state.read();
        // Des volumes gardés, dont le service n'est plus déclaré.
        if crate::keyring::a_des_cles(&etat) {
            return true;
        }
        rattacher::sert(&etat, None)
    }

    /// Ce qui serait perdu en prenant l'état du cluster : sa clé de copie reste
    /// dans l'état d'avant, et le cluster lui en donnerait une autre.
    fn a_des_copies(&self) -> Option<&'static str> {
        let etat = self.state.read();
        if !etat.list(ruche_config::Kind::Disque, None).is_empty() {
            return Some("un disque de sauvegarde");
        }
        crate::keyring::a_une_copie(&etat).then_some("une clé de copie")
    }

    async fn changer_ordre(&self, noms: &[String]) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let premier = noms.first().map_or("", String::as_str);
        let (mut r, _) = self.trouver(premier)?;
        self.menee_ici(&r)?;
        let ordre: Vec<u64> = noms
            .iter()
            .map(|n| Ok(self.trouver(n)?.1.id))
            .collect::<Result<_, _>>()?;
        if !r.ordonner(&ordre) {
            return Err(NoeudError::new(
                "R1506",
                "l'ordre doit nommer chaque machine une fois, et commencer par une machine de confiance",
                "machines et rôles : `ruche node`",
            ));
        }
        self.adopter(r).await.map_err(interne)
    }

    async fn changer_role(&self, nom: &str, temoin: bool) -> Result<(), NoeudError> {
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await?;
        let (mut r, m) = self.trouver(nom)?;
        self.menee_ici(&r)?;
        let id = m.id;
        let role = match temoin {
            true => Role::Temoin,
            false => Role::Confiance,
        };
        // Un témoin ne peut pas rester maître, ni garder les services.
        let tenu = self.numero(&r) == Some(id) || r.fondateur == id;
        if temoin && tenu || !r.nommer(id, role) {
            return Err(NoeudError::new(
                "R1506",
                format!("« {nom} » est le maître, ou fait tourner les services"),
                "choisissez d'abord un autre maître : `ruche node ordre`",
            ));
        }
        self.adopter(r).await.map_err(interne)
    }

    fn vues(&self) -> Vec<NoeudVu> {
        let registre = self.registre.lire().filter(|r| !r.attend());
        let (Some(r), Some(m)) = (registre, verrou(&self.marche).clone()) else {
            return Vec::new();
        };
        let presences = m.lien.presences().borrow().clone();
        let etat = self.state.vue().ok();
        let etat = etat.filter(|v| matches!(v.forme, Forme::Cluster { .. }));
        let maitre = verrou(&self.maitre_vu).or_else(|| match etat {
            Some(_) => None,
            None => r.ordre.first().copied(),
        });
        let mut soucis = verrou(&self.soucis).clone();
        if self.state.incompris()
            && let Some(moi) = r.par_cle(&m.cle)
        {
            soucis.insert(moi.id, INCOMPRIS.into());
        }
        let maj = verrou(&self.conduite).dits.clone();
        let annonces = Annonce::toutes(&self.state.read());
        let machines = r.ordre.iter().filter_map(|id| r.numero(*id));
        machines
            .map(|n| {
                let ici = n.cle == m.cle;
                let p = presences.get(&n.id);
                NoeudVu {
                    nom: n.nom.to_string(),
                    role: match n.role {
                        Role::Temoin => "temoin",
                        Role::Confiance if r.ordre.first() == Some(&n.id) => "maitre",
                        Role::Confiance => "second",
                    },
                    maitre: maitre == Some(n.id),
                    copie: match &etat {
                        Some(v) if v.votants.contains(&n.id) => "vote",
                        Some(v) if v.copies.contains(&n.id) => "copie",
                        _ => "attente",
                    },
                    souci: soucis.get(&n.id).cloned(),
                    ici,
                    empreinte: n.cle.empreinte(),
                    carte: passage::carte(n),
                    presente: ici || p.is_some_and(|p| p.reliee),
                    vue_il_y_a: p.and_then(|p| p.vu).map(|v| v.elapsed().as_secs()),
                    aller_retour_ms: p
                        .and_then(|p| p.aller_retour)
                        .and_then(|d| d.as_millis().try_into().ok()),
                    version: match ici {
                        true => Some(VERSION.into()),
                        false => {
                            let vue = p.map(|p| p.version.clone()).filter(|v| !v.is_empty());
                            // Absente depuis le démarrage : celle qu'elle avait.
                            vue.or_else(|| Some(annonces.get(&n.id)?.as_ref()?.version.clone()))
                        }
                    },
                    refus: p.and_then(|p| p.refus.clone()),
                    maj: maj.get(&n.id).cloned(),
                    adresses: n.adresses.clone(),
                    entree: r.entree(n.id).is_some(),
                    auto: !r.sans_auto.contains(&n.id),
                    repartiteurs: r.entree(n.id).unwrap_or_default(),
                }
            })
            .collect()
    }
}

/// Réglages de l'état. `RUCHE_TEST_ELECTION` (millisecondes) raccourcit tous
/// les délais du cluster dans les essais.
pub fn options() -> Options {
    let mut o = Options::default();
    let essai = std::env::var("RUCHE_TEST_ELECTION").ok();
    if let Some(ms) = essai.and_then(|v| v.parse().ok()) {
        o.election = Duration::from_millis(ms);
    }
    o
}

/// Registre à suivre au démarrage : celui de l'état s'il est celui d'un
/// cluster, sinon celui retenu à part. La version 0.3.0 n'avait que l'état.
fn au_demarrage(state: &StateNode, local: &Local) -> std::io::Result<Option<Registre>> {
    let etat = Registre::lire(&state.read());
    let Some(retenu) = local.lire(RETENU)? else {
        return Ok(etat);
    };
    let retenu: Option<Registre> = serde_json::from_slice(&retenu).ok();
    let edition = |r: &Registre| (r.generation, r.revision);
    let copie = (state.vue()).is_ok_and(|v| matches!(v.forme, Forme::Cluster { .. }));
    Ok(match (etat, retenu) {
        (Some(e), Some(r)) if copie && edition(&e) >= edition(&r) => Some(e),
        (Some(e), None) if copie => Some(e),
        (_, r) => r,
    })
}

/// Vrai si la copie de cette machine est à jour, ou presque.
fn suit(v: &Vue, id: u64) -> bool {
    (v.suivis.get(&id)).is_some_and(|i| i + RETARD >= v.derniere)
}

/// Ce dont la boucle de veille se souvient d'une seconde à l'autre.
struct Memoire {
    presentes: BTreeMap<u64, Instant>,
    sans_chef: Instant,
    /// Depuis quand le maître est le même.
    regne: Instant,
    /// Dernière autre machine suivie comme maître, et le début de son lien.
    suivi: Option<(u64, Instant)>,
    /// Maître pour lequel l'ordre ci-dessous a été lu.
    chef: Option<u64>,
    ordre: Vec<u64>,
    placees: BTreeMap<u64, Instant>,
    offres: tokio::task::JoinSet<(Offre, Result<Prise, String>)>,
    en_cours: BTreeSet<u64>,
    controles: Controles,
    membres: Option<tokio::task::JoinHandle<()>>,
}

/// Chez le maître : comparaison des copies.
#[derive(Default)]
struct Controles {
    /// Dernier contrôle, et entrée du journal où il est.
    dernier: Option<(Instant, u64)>,
    ecriture: Option<tokio::task::JoinHandle<()>>,
    empreintes: BTreeMap<u64, Vec<versions::Empreinte>>,
    demarrages: BTreeMap<u64, u64>,
    /// Copies à refaire, une fois sorties des membres.
    a_refaire: BTreeSet<u64>,
    refaites: BTreeMap<u64, Instant>,
}

async fn veiller(cluster: Weak<Cluster>) {
    let mut m = Memoire {
        presentes: BTreeMap::new(),
        sans_chef: Instant::now(),
        regne: Instant::now(),
        suivi: None,
        chef: None,
        ordre: Vec::new(),
        placees: BTreeMap::new(),
        offres: tokio::task::JoinSet::new(),
        en_cours: BTreeSet::new(),
        controles: Controles::default(),
        membres: None,
    };
    let rythme = Duration::from_secs(1).min(options().election / 5);
    let mut horloge = tokio::time::interval(rythme);
    horloge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut dite = None;
    loop {
        horloge.tick().await;
        let Some(c) = cluster.upgrade() else { return };
        let r = c.tour_de_veille(&mut m).await.err();
        if let Some(e) = r.as_ref().filter(|e| dite.as_ref() != Some(*e)) {
            ruche_journal::error!("cluster : {e}");
        }
        dite = r;
    }
}

impl Cluster {
    async fn tour_de_veille(&self, m: &mut Memoire) -> Result<(), String> {
        self.suivre_etat().await?;
        let Some(r) = self.registre.lire().filter(|r| !r.attend()) else {
            // Seule aussi, elle inscrit la fin d'une mise à jour demandée du poste.
            self.suivre_maj(false);
            return Ok(());
        };
        let v = self.state.vue().map_err(|e| e.to_string())?;
        if !matches!(v.forme, Forme::Cluster { .. }) {
            return Ok(());
        }
        let maintenant = Instant::now();
        let reliees = self.reliees();
        m.presentes.retain(|id, _| reliees.contains(id));
        for id in &reliees {
            m.presentes.entry(*id).or_insert(maintenant);
        }
        verrou(&self.presentes).clone_from(&m.presentes);
        // Un maître que la majorité n'entend plus n'en est plus un.
        let seul = v.votants.iter().eq([&v.id]);
        let sourd = v.chef == Some(v.id) && !seul;
        let sourd = sourd && v.accord.is_none_or(|a| a > self.delais.isolement);
        let muet = v.chef.is_some_and(|c| c != v.id)
            && v.silence.is_none_or(|s| s > self.delais.isolement);
        let chef = v.chef.filter(|_| !sourd && !muet);
        *verrou(&self.maitre_vu) = chef;
        if chef.is_some() {
            m.sans_chef = maintenant;
            self.rendre_arrets().await?;
        }
        *verrou(&self.sans_maitre) = chef.is_none().then_some(m.sans_chef);
        if m.chef != chef {
            if let Some(nom) = chef.and_then(|c| r.numero(c)).map(|n| &n.nom) {
                ruche_journal::info!("maître du cluster : {nom}");
            }
            m.chef = chef;
            m.regne = maintenant;
            m.ordre.clone_from(&r.ordre);
        }
        if seul && v.chef.is_none() {
            let _ = self.state.se_presenter().await;
        }
        let a_jour = |id: u64| suit(&v, id);
        let confiance = r.numero(v.id).is_some_and(|m| m.role == Role::Confiance);
        if chef == Some(v.id) && confiance {
            self.comparer(m, &r, &v).await?;
            self.placer(m, &r, &v, &a_jour);
        } else {
            m.controles = Controles::default();
        }
        self.suivre_maj(chef == Some(v.id) && confiance);
        // Une machine relancée se relie plus vite qu'un tour : son lien est neuf.
        let lien = |id: u64| {
            let presences = verrou(&self.marche).as_ref()?.lien.presences();
            let p = presences.borrow();
            p.get(&id).filter(|p| p.reliee)?.depuis
        };
        if let Some((c, debut)) = chef.and_then(|c| Some((c, lien(c)?))) {
            // Refait depuis peu, il peut être celui d'un maître relancé, pas
            // encore remplacé : lui n'a rien cédé.
            let premier = m.suivi.is_none_or(|(id, _)| id != c);
            if premier || debut.elapsed() > self.delais.isolement {
                m.suivi = Some((c, debut));
            }
        }
        let cede = m.suivi.filter(|(id, debut)| lien(*id) == Some(*debut));
        let cede = cede.map(|(id, _)| id);
        let regard = Regard {
            registre: &r,
            moi: v.id,
            chef,
            votants: &v.votants,
            sans_chef: m.sans_chef.elapsed(),
            regne: m.regne.elapsed(),
            cede,
            presentes: &|id| m.presentes.get(&id).map(Instant::elapsed),
            a_jour: &a_jour,
            ordre_neuf: m.ordre != r.ordre,
        };
        match veille::decider(&regard, &self.delais) {
            Some(Geste::Ceder(id)) => self.state.ceder(id).await,
            Some(Geste::Relayer) => {
                m.sans_chef = maintenant;
                self.state.se_presenter().await
            }
            None => Ok(()),
        }
        .map_err(|e| e.to_string())
    }

    /// Sans maître depuis assez longtemps pour que ce ne soit pas une élection.
    fn sauvegarde(&self) -> Option<Sauvegarde> {
        let depuis = verrou(&self.sans_maitre).as_ref()?.elapsed();
        let r = self.registre.lire().filter(|_| self.copie())?;
        if depuis < self.delais.isolement {
            return None;
        }
        let (moi, reliees) = (self.numero(&r), self.reliees());
        let absentes = r
            .ordre
            .iter()
            .filter(|i| Some(**i) != moi && !reliees.contains(i));
        Some(Sauvegarde {
            depuis: depuis.as_secs(),
            absentes: absentes
                .filter_map(|i| Some(r.numero(*i)?.nom.to_string()))
                .collect(),
        })
    }

    fn garder_arrets(&self, m: &BTreeMap<String, Retenu>) -> Result<(), String> {
        let texte = serde_json::to_vec(m).map_err(|e| e.to_string())?;
        self.local
            .ecrire(ARRETS, &texte)
            .map_err(|e| e.to_string())?;
        self.state.arrets_ici(valeurs(m));
        Ok(())
    }

    fn retenir(&self, ordre: &Command) -> Result<(), String> {
        let Command::PutBlob { key, value } = ordre else {
            return Err("seuls un arrêt ou une relance se retiennent".into());
        };
        let par = String::from_utf8(value.clone()).map_err(|e| e.to_string())?;
        let ecrit = self.ecrit(key);
        let mut retenus = verrou(&self.retenus);
        let mut neufs = retenus.clone();
        let avant = neufs.get(key).map_or(ecrit, |r| r.avant.clone());
        let marque = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let marque = marque.map_or(0, |d| d.as_nanos());
        neufs.insert(key.clone(), Retenu { par, avant, marque });
        self.garder_arrets(&neufs)?;
        *retenus = neufs;
        Ok(())
    }

    /// Arrêt inscrit dans l'état du cluster ; vide s'il n'y en a pas.
    fn ecrit(&self, key: &str) -> String {
        let etat = self.state.read();
        let b = etat.blob(key).unwrap_or_default();
        String::from_utf8_lossy(b).into_owned()
    }

    /// Le maître est revenu : lui donne les arrêts décidés sans lui, sauf là où
    /// un ordre plus récent est passé.
    async fn rendre_arrets(&self) -> Result<(), String> {
        let retenus = verrou(&self.retenus).clone();
        if retenus.is_empty() {
            return Ok(());
        }
        // Une écriture lue ici : tout ce qui la précède l'est aussi.
        let v = self.state.vue().map_err(|e| e.to_string())?;
        let rattrape = self.state.write(Annonce::ici().ecriture(v.id)).await;
        let v = self.state.vue().map_err(|e| e.to_string())?;
        if rattrape.is_err() || v.appliquee < v.derniere {
            return Ok(());
        }
        for (key, retenu) in retenus {
            let rendu = cle_rendu(v.id);
            match retenu.rendre(&self.ecrit(&key), &self.ecrit(&rendu)) {
                Rendre::Fait => {}
                Rendre::Oublier => {
                    let service = key.split_once('/').map_or(&*key, |(_, s)| s);
                    ruche_journal::warn!(
                        "{service} : l'ordre donné ici en sauvegarde est oublié, un autre est passé depuis"
                    );
                }
                Rendre::Ecrire => {
                    let ordre = Command::PutBlobs(vec![
                        (key.clone(), retenu.par.clone().into()),
                        (rendu, retenu.marque.to_string().into()),
                    ]);
                    if let Err(e) = self.state.write(ordre).await {
                        ruche_journal::detail!("arrêt décidé en sauvegarde, à renvoyer : {e}");
                        return Ok(());
                    }
                }
            }
            let mut retenus = verrou(&self.retenus);
            // Changé entre-temps : le tour suivant donnera le dernier.
            if retenus.get(&key) == Some(&retenu) {
                let mut reste = retenus.clone();
                reste.remove(&key);
                self.garder_arrets(&reste)?;
                *retenus = reste;
            }
        }
        Ok(())
    }

    /// Arrête les services qui ont un volume, parmi ceux que `perdu` retient :
    /// leurs données sont restées sur la machine qui les faisait tourner, et
    /// une base repartirait vide.
    fn sans_donnees(
        &self,
        par: &str,
        perdu: impl Fn(&ServiceSpec) -> bool,
    ) -> (Vec<Command>, Vec<String>) {
        let etat = self.state.read();
        let mut out = (Vec::new(), Vec::new());
        for s in etat.programmes(None) {
            if s.is_stateful() && perdu(s) {
                out.0.push(Command::stop(&s.namespace, &s.name, par));
                out.1.push(format!("{}/{}", s.namespace, s.name));
            }
        }
        out
    }

    /// Services dont la machine n'est pas dans ce registre.
    fn absents(&self, r: &Registre) -> Vec<String> {
        let etat = self.state.read();
        let tous = etat.programmes(None);
        tous.filter(|s| ruche_state::machine(&etat, r, s).is_none())
            .map(|s| format!("{}/{}", s.namespace, s.name))
            .collect()
    }

    /// Une machine sort du registre. Ses services qui ont un volume s'arrêtent.
    /// Celle qui a créé le cluster laisse à celle-ci ceux qui ne nomment pas de
    /// machine : refusé tant qu'elle est là, elle les ferait tourner aussi.
    fn relever(
        &self,
        r: &mut Registre,
        sortie: &Machine,
    ) -> Result<(Vec<Command>, Vec<String>), NoeudError> {
        let perdus = self.sans_donnees("node evict", |s| {
            r.place(s.node.as_ref()) == Some(sortie.id)
        });
        if sortie.id != r.fondateur {
            return Ok(perdus);
        }
        let (Some(moi), false) = (self.numero(r), self.reliees().contains(&sortie.id)) else {
            return Err(NoeudError::new(
                "R1511",
                format!(
                    "« {} » fait tourner les services, et elle est là",
                    sortie.nom
                ),
                "elle ne sort du cluster qu'éteinte et perdue, ou la dernière",
            ));
        };
        r.fondateur = moi;
        Ok(perdus)
    }

    /// Repart de cette seule machine. Les autres sortent du registre : leur
    /// clé n'ouvre plus rien ici, donc leur journal ne peut pas revenir.
    async fn sauver(&self) -> Result<Sauvetage, NoeudError> {
        let _tour = self.tour.lock().await;
        let _voix = self.voix.lock().await;
        let Some(mut r) = self.registre.lire().filter(|_| self.sauvegarde().is_some()) else {
            return Err(NoeudError::new(
                "R1525",
                "rien à sauver : cette machine est seule, ou le cluster a un maître",
                "`ruche node` montre les machines",
            ));
        };
        let moi = self.numero(&r).and_then(|id| r.numero(id)).cloned();
        let moi = moi.filter(|m| m.role == Role::Confiance).ok_or_else(|| {
            NoeudError::new(
                "R1522",
                "cette machine est témoin : elle ne peut pas refaire le cluster",
                "lancez la commande sur une machine de confiance",
            )
        })?;
        // Des services et des secrets y manqueraient.
        if self.state.partielle() {
            return Err(NoeudError::new(
                "R1525",
                "la copie de cette machine n'est pas finie : il y manquerait des objets",
                "lancez la commande sur une autre machine, ou attendez que l'une d'elles revienne",
            ));
        }
        let sorties: Vec<Machine> = r
            .machines
            .iter()
            .filter(|m| m.id != moi.id)
            .cloned()
            .collect();
        for m in &sorties {
            self.tracer("node-evict", m).await.map_err(interne)?;
        }
        let (arrets, arretes) =
            self.sans_donnees("node sauver", |s| r.place(s.node.as_ref()) != Some(moi.id));
        r.fondateur = moi.id;
        for m in &sorties {
            r.retirer(m.id);
        }
        r.avancer();
        let mut cmds = Vec::new();
        for (key, retenu) in verrou(&self.retenus).clone() {
            cmds.push(Command::PutBlob {
                key,
                value: retenu.par.into(),
            });
        }
        cmds.extend(arrets);
        let absents = self.absents(&r);
        // Avant tout : une machine qui revient à cet instant ne rend plus son
        // journal.
        self.registre.poser(Some(r.clone()));
        self.arreter();
        let fait = self.state.repartir(&r, cmds).await.map_err(interne);
        if fait.is_ok() {
            verrou(&self.retenus).clear();
            self.garder_arrets(&BTreeMap::new()).map_err(interne)?;
            self.installer(r).map_err(interne)?;
        } else {
            self.registre.poser(Registre::lire(&self.state.read()));
        }
        self.demarrer().map_err(interne)?;
        fait?;
        Ok(Sauvetage {
            retirees: sorties.iter().map(|m| m.nom.to_string()).collect(),
            arretes,
            absents,
        })
    }

    /// Le lien suit l'état avec un instant de retard : une machine qui vient de
    /// devenir témoin, ou d'être retirée, ne commande plus rien d'ici là.
    fn selon_etat(&self, mut de: Machine) -> Machine {
        if de.role == Role::Confiance {
            let ecrit = Registre::lire(&self.state.read());
            if dechue(ecrit.as_ref(), self.registre.lire().as_ref(), de.id) {
                de.role = Role::Temoin;
            }
        }
        de
    }

    fn reliees(&self) -> BTreeSet<u64> {
        let Some(m) = verrou(&self.marche).clone() else {
            return BTreeSet::new();
        };
        let p = m.lien.presences();
        let p = p.borrow();
        p.iter()
            .filter_map(|(id, p)| p.reliee.then_some(*id))
            .collect()
    }

    /// Accorde cette machine avec son état : registre écrit par une autre,
    /// copie à refaire, cluster qui commence.
    async fn suivre_etat(&self) -> Result<(), String> {
        let _tour = self.tour.lock().await;
        let texte = |e: StateError| e.to_string();
        let v = self.state.vue().map_err(texte)?;
        let Forme::Cluster { temoin } = v.forme else {
            let r = self.registre.lire().filter(|r| !r.attend());
            if let Some(r) = r.filter(|r| self.numero(r) == Some(r.fondateur)) {
                self.state.write(r.fondation()).await.map_err(texte)?;
                self.state
                    .changer_forme(Forme::Cluster { temoin: false })
                    .await
                    .map_err(texte)?;
            }
            return Ok(());
        };
        if *self.state.perimee().borrow() {
            ruche_journal::warn!(
                "le maître a été rétabli d'une sauvegarde : cette machine refait sa copie"
            );
            return self.state.copie_neuve(v.id, temoin).await.map_err(texte);
        }
        let ecrit = Registre::lire(&self.state.read());
        let suivi = self.registre.lire();
        let edition = |r: &Registre| (r.generation, r.revision);
        let a_copier = *verrou(&self.a_copier);
        if let Some((derniere, registre)) = a_copier {
            // Sous une 0.4, aucun service ne choisit sa machine : l'ordre du
            // registre suffit à les placer.
            let atteint = ecrit.as_ref().is_some_and(|e| edition(e) >= registre);
            if let Some(d) = derniere.or(atteint.then_some(0)) {
                self.state.completer(d).map_err(texte)?;
            }
        }
        self.copie_entiere().await?;
        // Le maître a changé le rôle de cette machine.
        let role = (ecrit.as_ref()).and_then(|e| Some(e.numero(v.id)?.role == Role::Temoin));
        if let Some(neuf) = role.filter(|t| *t != temoin) {
            let forme = Forme::Cluster { temoin: neuf };
            return self.state.changer_forme(forme).await.map_err(texte);
        }
        match ecrit {
            Some(e) if (suivi.as_ref()).is_none_or(|s| edition(s) < edition(&e)) => {
                if self.numero(&e).is_none() {
                    ruche_journal::warn!("cette machine a été retirée du cluster");
                    return self.oublier().await;
                }
                self.installer(e)
            }
            _ => Ok(()),
        }
    }

    /// Remplace le souci de cette machine. Sans nouveau souci, ceux de `gardes`
    /// restent : ils ne passent qu'avec une empreinte juste.
    fn noter_souci(&self, id: u64, neuf: Option<String>, gardes: &[&str]) {
        let mut soucis = verrou(&self.soucis);
        match neuf {
            Some(n) => {
                if soucis.get(&id) != Some(&n) {
                    let nom = self.registre.lire();
                    let nom = nom.and_then(|r| Some(r.numero(id)?.nom.to_string()));
                    ruche_journal::warn!("{} : {n}", nom.unwrap_or_default());
                }
                soucis.insert(id, n);
            }
            None if soucis
                .get(&id)
                .is_some_and(|s| gardes.contains(&s.as_str())) => {}
            None => {
                soucis.remove(&id);
            }
        }
    }

    /// Retient dans l'état ce que cette machine sait lire, pour quand elle sera
    /// absente.
    fn noter_annonce(&self, id: u64, a: Annonce) {
        // Copiée partout : pas un moyen de remplir les disques.
        if a.version.len() > 64 {
            return;
        }
        let connue = Annonce::toutes(&self.state.read()).remove(&id);
        if connue.is_none_or(|c| c.as_ref() == Some(&a)) {
            return;
        }
        let state = self.state.clone();
        tokio::spawn(async move {
            if let Err(e) = state.write(a.ecriture(id)).await {
                ruche_journal::detail!("version de la machine {id} : {e}");
            }
        });
    }

    /// Chez le maître : fait contrôler l'état à toutes les machines au même
    /// point, et refaire les copies qui diffèrent.
    async fn comparer(&self, m: &mut Memoire, r: &Registre, v: &Vue) -> Result<(), String> {
        self.noter_annonce(v.id, Annonce::ici());
        let c = &mut m.controles;
        let siennes: Vec<_> = self.state.read().empreintes().collect();
        let autres = c.empreintes.iter().filter_map(|(id, e)| {
            let role = r.numero(*id)?.role;
            (!c.a_refaire.contains(id)).then(|| (*id, (role, e.clone())))
        });
        for (id, verdict) in juger(&siennes, &autres.collect()) {
            let Some(machine) = r.numero(id) else {
                continue;
            };
            let recente = |t: &Instant| t.elapsed() < self.delais.controle * 6;
            match verdict {
                Verdict::Pareille => {
                    let mut soucis = verrou(&self.soucis);
                    let passe = |s: &String| s == ENCORE || s == MAITRE_SEUL;
                    if soucis.get(&id).is_some_and(passe) {
                        soucis.remove(&id);
                    }
                }
                Verdict::MaitreSeul => self.noter_souci(id, Some(MAITRE_SEUL.into()), &[]),
                Verdict::Fausse if c.refaites.get(&id).is_some_and(recente) => {
                    self.noter_souci(id, Some(ENCORE.into()), &[]);
                }
                Verdict::Fausse => {
                    ruche_journal::warn!(
                        "la copie de {} diffère de celle du maître : elle est refaite",
                        machine.nom
                    );
                    c.empreintes.remove(&id);
                    c.refaites.insert(id, Instant::now());
                    c.a_refaire.insert(id);
                    self.tracer("node-copie-refaite", machine).await?;
                }
            }
        }
        let ecrit = c.ecriture.as_ref().is_some_and(|t| !t.is_finished());
        let du = c
            .dernier
            .is_none_or(|(t, i)| t.elapsed() >= self.delais.controle && v.derniere > i);
        if ecrit || !du || c.empreintes.is_empty() {
            return Ok(());
        }
        c.dernier = Some((Instant::now(), v.derniere + 1));
        let numero = siennes.last().map_or(1, |e| e.0 + 1);
        let state = self.state.clone();
        c.ecriture = Some(tokio::spawn(async move {
            if let Err(e) = state.write(Command::Controle { numero }).await {
                ruche_journal::detail!("contrôle des copies : {e}");
            }
        }));
        Ok(())
    }

    /// Chez le maître : donne une copie de l'état à chaque machine du registre,
    /// puis une voix à celles qui l'ont entière.
    fn placer(&self, m: &mut Memoire, r: &Registre, v: &Vue, a_jour: &dyn Fn(u64) -> bool) {
        while let Some(fait) = m.offres.try_join_next() {
            let Ok((offre, prise)) = fait else {
                continue;
            };
            let (id, refaite) = (offre.id, offre.refaire);
            m.en_cours.remove(&id);
            match prise {
                // Partie avant qu'on sache la copie fausse.
                Ok(_) if !refaite && m.controles.a_refaire.contains(&id) => {}
                Ok(p) if p.empreintes.len() > EMPREINTES => {
                    let nombre = p.empreintes.len();
                    let souci = format!("réponse impossible : {nombre} empreintes");
                    self.noter_souci(id, Some(souci), &[]);
                }
                Ok(p) => {
                    let souci = p.incompris.then(|| INCOMPRIS.to_owned());
                    self.noter_souci(id, souci, &[ENCORE, MAITRE_SEUL]);
                    if refaite {
                        m.controles.a_refaire.remove(&id);
                    }
                    m.controles.empreintes.insert(id, p.empreintes);
                    m.placees.insert(id, Instant::now());
                    if p.devance {
                        self.passer_devant(offre.registre);
                    }
                    let avant = m.controles.demarrages.insert(id, p.demarrage);
                    if refaite || avant != Some(p.demarrage) {
                        // Compare aussitôt sa copie.
                        m.controles.dernier = None;
                    }
                    self.noter_annonce(id, p.annonce);
                    self.sans_suite(id);
                }
                Err(e) => {
                    m.placees.remove(&id);
                    self.noter_souci(id, Some(e), &[]);
                }
            }
        }
        let connu = |id: &u64| r.numero(*id).is_some();
        // Revenue, elle peut avoir changé de version.
        m.placees.retain(|id, _| m.presentes.contains_key(id));
        m.controles.a_refaire.retain(connu);
        verrou(&self.soucis).retain(|id, _| connu(id));
        let marche = verrou(&self.marche).clone();
        let niveau = self.state.read().niveau();
        for id in m.presentes.keys().filter(|i| connu(i) && **i != v.id) {
            let refaire = m.controles.a_refaire.contains(id);
            let recente = m
                .placees
                .get(id)
                .is_some_and(|t| t.elapsed() < self.delais.confirmer);
            let membre = v.votants.contains(id) || v.copies.contains(id);
            let Some(marche) = &marche else { break };
            if recente && !refaire || refaire && membre || m.en_cours.contains(id) {
                continue;
            }
            let version = marche
                .lien
                .presences()
                .borrow()
                .get(id)
                .map(|p| p.version.clone());
            if let Some(raison) = version.and_then(|v| separees(VERSION, &v)) {
                m.placees.remove(id);
                self.noter_souci(*id, Some(raison), &[]);
                continue;
            }
            m.en_cours.insert(*id);
            let (lien, id) = (marche.lien.clone(), *id);
            let offre = Offre {
                id,
                version: VERSION.into(),
                niveau,
                refaire,
                rattachee: rattacher::rattachee(&self.state.read(), id),
                registre: r.clone(),
                derniere: Some(v.derniere),
            };
            let corps = serde_json::to_vec(&offre).unwrap_or_default();
            m.offres.spawn(async move {
                let r = lien.appeler(id, PLACE, corps, APPEL * 3).await;
                let lue = |b: Vec<u8>| serde_json::from_slice(&b).map_err(|e| e.to_string());
                (offre, r.map_err(|e| e.to_string()).and_then(lue))
            });
        }
        // Une copie à refaire sort d'abord des membres : sa voix vaudrait pour
        // un journal qu'elle n'a plus.
        let garde = |id: &u64| !m.controles.a_refaire.contains(id);
        let mut pretes: BTreeSet<u64> = v.votants.union(&v.copies).copied().collect();
        pretes.extend(m.placees.keys());
        pretes.retain(garde);
        let voix = v.votants.iter().copied().filter(garde).collect();
        let (votants, copies) = veille::places(r, v.id, &voix, &pretes, a_jour);
        let en_cours = m.membres.as_ref().is_some_and(|t| !t.is_finished());
        if en_cours || (votants == v.votants && copies == v.copies) {
            return;
        }
        let Ok(voix) = self.voix.clone().try_lock_owned() else {
            return;
        };
        let state = self.state.clone();
        m.membres = Some(tokio::spawn(async move {
            let _voix = voix;
            let change = state.membres(&votants, &copies);
            match tokio::time::timeout(APPEL * 3, change).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => ruche_journal::detail!("membres du cluster : {e}"),
                Err(_) => ruche_journal::detail!("membres du cluster : pas d'accord"),
            }
        }));
    }
}

/// Sans conteneurs, donc sans entrée : ouvre le 443 et le port réservé aux
/// seules machines, dès qu'il y a un cluster, et le 443 à qui administre de
/// l'extérieur.
pub async fn ecouter_seul(
    ecoute: SocketAddr,
    mut noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    port: watch::Receiver<Option<u16>>,
) {
    if noeuds.wait_for(Option::is_some).await.is_ok() {
        let reserve = ecouter_reserve(ecoute.ip(), port, noeuds.clone());
        tokio::join!(servir_machines(ecoute, noeuds), reserve);
    }
}

/// Écoute le port réservé tant que le registre en donne un à cette machine.
async fn ecouter_reserve(
    ip: IpAddr,
    mut port: watch::Receiver<Option<u16>>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
) {
    loop {
        let p = *port.borrow_and_update();
        let ecouter = async {
            match p {
                Some(p) => servir_machines(SocketAddr::new(ip, p), noeuds.clone()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = ecouter => {}
            r = port.changed() => if r.is_err() { return },
        }
    }
}

/// Entrée réservée aux machines : aucun site n'y répond. Port pris : réessaie.
async fn servir_machines(ecoute: SocketAddr, noeuds: watch::Receiver<Option<EntreeNoeuds>>) {
    let mut dit = false;
    loop {
        let servir = async {
            let l = tokio::net::TcpListener::bind(ecoute).await?;
            let (_table, table) = watch::channel(Arc::default());
            let (_arret, arret) = watch::channel(false);
            let certs = Arc::new(ruche_proxy::certs::StaticCerts::default());
            ruche_proxy::https::serve_https(l, table, certs, noeuds.clone(), arret).await
        };
        if let Err(e) = servir.await
            && !std::mem::replace(&mut dit, true)
        {
            ruche_journal::error!("error[R0706]: entrée {ecoute} indisponible : {e}");
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Envoie le registre aux machines qui n'ont pas de copie de l'état.
async fn diffuser(
    cluster: Weak<Cluster>,
    mut presences: watch::Receiver<BTreeMap<u64, ruche_lien::Presence>>,
) {
    let mut envoyes: BTreeMap<u64, Edition> = BTreeMap::new();
    // Chacune à son rythme : une machine muette ne retarde pas les autres.
    let mut envois = tokio::task::JoinSet::new();
    let mut en_cours = BTreeSet::new();
    loop {
        {
            let Some(c) = cluster.upgrade() else { return };
            let marche = verrou(&c.marche).clone();
            if let (Some(r), Some(m)) = (c.registre.lire(), marche)
                && let Some(copies) = c.a_prevenir(&r)
            {
                let reliees: Vec<u64> = presences
                    .borrow_and_update()
                    .iter()
                    .filter(|(id, p)| p.reliee && !copies.contains(id))
                    .map(|(id, _)| *id)
                    .collect();
                envoyes.retain(|id, _| reliees.contains(id));
                let edition = (r.generation, r.revision);
                for id in reliees {
                    if envoyes.get(&id) == Some(&edition) || !en_cours.insert(id) {
                        continue;
                    }
                    let corps = serde_json::to_vec(&r).unwrap_or_default();
                    let lien = m.lien.clone();
                    envois.spawn(async move {
                        let r = lien.appeler(id, REGISTRE, corps, APPEL).await;
                        if r.is_err() {
                            // Un refus est immédiat : le prochain essai, non.
                            tokio::time::sleep(REPONSE).await;
                        }
                        (id, edition, r)
                    });
                }
            }
        }
        // La présence change chaque seconde : un envoi manqué est repris là.
        tokio::select! {
            r = presences.changed() => if r.is_err() { return },
            Some(Ok((id, edition, r))) = envois.join_next() => {
                en_cours.remove(&id);
                match r {
                    Ok(r) if r == PERIME => {
                        let Some(c) = cluster.upgrade() else { return };
                        if let Err(e) = c.reprendre().await {
                            ruche_journal::error!("registre du cluster : {e}");
                        }
                    }
                    Ok(_) => {
                        envoyes.insert(id, edition);
                    }
                    Err(e) => ruche_journal::detail!("registre vers la machine {id} : {e}"),
                }
            }
        }
    }
}

/// Génération et révision d'un registre.
type Edition = (u64, u64);

/// Vrai si le registre de l'état, plus récent que celui que suit le lien, ne
/// fait plus confiance à cette machine.
fn dechue(ecrit: Option<&Registre>, suivi: Option<&Registre>, id: u64) -> bool {
    let edition = |r: &Registre| (r.generation, r.revision);
    ecrit.is_some_and(|e| {
        suivi.is_none_or(|s| edition(s) < edition(e))
            && e.numero(id).is_none_or(|m| m.role != Role::Confiance)
    })
}

/// Ce que cette machine répond aux autres.
#[derive(Debug)]
struct Portier(Weak<Cluster>);

impl Service for Portier {
    fn appel(
        &self,
        de: Machine,
        genre: u8,
        corps: Vec<u8>,
    ) -> Attente<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let c = self.0.upgrade().ok_or("arrêt en cours")?;
            if genre == RAFT {
                return c.state.recevoir(&de, &corps).await;
            }
            let de = c.selon_etat(de);
            match genre {
                REGISTRE => c.recevoir_registre(&de, &corps).await,
                DEPART => c.depart(&de).await,
                PLACE => c.prendre_place(&de, &corps).await,
                ETATS => c.dire_etat(&de),
                REMISE => c.remettre(&de, &corps).await,
                DEPOT => c.ranger(&de, &corps).await,
                maj::ETAT => c.dire_maj(&de, &corps).await,
                maj::ORDRE => c.obeir(&de, &corps).await,
                RELANCE => c.relancer_ici(&de, &corps).await,
                RATTACHER => c.rattacher(&de, corps).await,
                SANTE => c.dire_sante(&de, &corps).await,
                PRESENTS => c.copies_presentes(de, corps).await,
                EFFACE => c.effacer_ici(&de, &corps).await,
                _ => Err(format!("demande inconnue de {VERSION} : {genre}")),
            }
        })
    }

    fn flux(&self, de: Machine, ouverture: Vec<u8>, flux: Flux) -> Attente<'_, ()> {
        Box::pin(async move {
            let Some(c) = self.0.upgrade() else { return };
            if ouverture == [RAFT] {
                let repondre = async |corps: Vec<u8>| c.state.recevoir(&de, &corps).await;
                pairs::servir(&de, flux, repondre).await;
                return;
            }
            let de = c.selon_etat(de);
            if let [maj::PROGRAMME, nom @ ..] = &ouverture[..]
                && let nom @ ("ruche-x86_64" | "ruche-aarch64") =
                    std::str::from_utf8(nom).unwrap_or_default()
            {
                c.envoyer_programme(nom, flux).await;
            } else if let Some((&VISITE, tete)) = ouverture.split_first() {
                c.visiteur(&de, tete, flux).await;
            } else if let Some((&JOURNAL, demande)) = ouverture.split_first() {
                c.journal_ici(&de, demande, flux).await;
            } else if let Some((&PASSAGE, demande)) = ouverture.split_first() {
                c.service_ici(&de, demande, flux).await;
            } else if let Some((&DEPOT_COPIES, demande)) = ouverture.split_first() {
                c.copies_ici(de, demande.to_vec(), flux).await;
            } else if ouverture == [AUDIT] {
                c.audit_ici(&de, flux).await;
            } else if ouverture == [ADMIN] {
                c.passage_ici(&de, flux).await;
            }
        })
    }
}

impl Noeuds for Cluster {
    fn carte(&self, adresses: Vec<String>) -> BoxFuture<'_, Result<CarteVue, NoeudError>> {
        Box::pin(async move { self.ma_carte(&adresses).await })
    }
    fn inscrire(&self, d: Inscriptions) -> BoxFuture<'_, Result<Bilan, NoeudError>> {
        Box::pin(self.inscrire(d))
    }
    fn rejoindre(
        &self,
        carte: String,
        adresses: Vec<String>,
    ) -> BoxFuture<'_, Result<Arrivee, NoeudError>> {
        Box::pin(async move { self.rejoindre(&carte, &adresses).await })
    }
    fn annuler(&self) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(self.annuler())
    }
    fn attendue(&self) -> Option<String> {
        let r = self.registre.lire().filter(Registre::attend)?;
        Some(r.numero(r.fondateur)?.cle.empreinte())
    }
    fn evincer(&self, nom: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>> {
        Box::pin(async move { self.evincer(&nom).await })
    }
    fn port(&self, nom: String, port: u16) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_port(&nom, port).await })
    }
    fn entree(&self, nom: String, e: Exposition) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_entree(&nom, &e).await })
    }
    fn auto(&self, nom: String, oui: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_auto(&nom, oui).await })
    }
    fn ordre(&self, noms: Vec<String>) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_ordre(&noms).await })
    }
    fn role(&self, nom: String, temoin: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async move { self.changer_role(&nom, temoin).await })
    }
    fn lister(&self) -> Vec<NoeudVu> {
        self.vues()
    }
    fn relancer<'a>(
        &'a self,
        machine: &'a str,
        ns: &'a NamespacePath,
        name: &'a Name,
        par: &'a str,
    ) -> BoxFuture<'a, Result<(), NoeudError>> {
        Box::pin(self.relancer_la_bas(machine, ns, name, par))
    }
    fn journal<'a>(
        &'a self,
        machine: &'a str,
        ns: &'a NamespacePath,
        name: &'a Name,
        requete: &'a str,
    ) -> BoxFuture<'a, Result<Journal, NoeudError>> {
        Box::pin(self.journal_la_bas(machine, ns, name, requete))
    }
    fn auditer<'a>(
        &'a self,
        machine: &'a str,
    ) -> BoxFuture<'a, Result<Result<Verifie, AuditError>, NoeudError>> {
        Box::pin(self.auditer_la_bas(machine))
    }
    fn caa(&self) -> BTreeMap<String, CaaVu> {
        self.caa_connus()
    }
    fn sauvegarde(&self) -> Option<Sauvegarde> {
        self.sauvegarde()
    }
    fn retenir(&self, ordre: &Command) -> Result<(), String> {
        self.retenir(ordre)
    }
    fn maj(&self, suspendre: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(self.regler_maj(suspendre))
    }
    fn version(&self) -> ruche_api::Version {
        self.dire_version()
    }
    fn publiee(&self) -> BoxFuture<'_, Result<ruche_api::Publiee, NoeudError>> {
        Box::pin(maj::publiee())
    }
    fn mettre_a_jour(&self, vers: String) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(self.demander_maj(vers))
    }
    fn sauver(&self) -> BoxFuture<'_, Result<Sauvetage, NoeudError>> {
        Box::pin(self.sauver())
    }
    fn passage<'a>(
        &'a self,
        machine: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn Tuyau>, NoeudError>> {
        Box::pin(self.passage_vers(machine))
    }
    fn signer(&self, message: &[u8]) -> Result<(String, Vec<u8>), NoeudError> {
        self.signer(message)
    }
    fn signe(&self, par: &str, message: &[u8], signature: &[u8]) -> bool {
        self.signe(par, message, signature)
    }
    fn nom(&self) -> Option<String> {
        self.nom()
    }
    fn etats(&self) -> BoxFuture<'_, BTreeMap<String, EtatRecu>> {
        Box::pin(self.etats_connus())
    }
    fn sante(&self, d: DemandeSante) -> BoxFuture<'_, Vec<SanteRecue>> {
        Box::pin(self.santes(d))
    }
    fn memoire(&self, nom: &str) -> Option<u64> {
        self.memoire_de(nom)
    }
    fn offres(&self) -> Vec<ruche_api::Offre> {
        self.offres()
    }
    fn disque(&self, nom: &str) -> Option<u64> {
        self.disque_de(nom)
    }
    fn places(&self, nom: &str) -> BTreeMap<String, u64> {
        self.places_de(nom)
    }
    fn effacer<'a>(
        &'a self,
        machine: &'a str,
        volume: &'a VolumeKey,
        revision: u64,
        par: &'a str,
    ) -> BoxFuture<'a, Result<(), NoeudError>> {
        Box::pin(self.effacer_la_bas(machine, volume, revision, par))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_state_takes_trust_away_at_once() {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut suivi = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let pc = suivi.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        let mut temoin = suivi.clone();
        temoin
            .machines
            .iter_mut()
            .find(|m| m.id == pc)
            .unwrap()
            .role = Role::Temoin;
        temoin.revision += 1;
        assert!(dechue(Some(&temoin), Some(&suivi), pc));
        assert!(!dechue(Some(&temoin), Some(&suivi), suivi.fondateur));
        assert!(dechue(Some(&temoin), Some(&suivi), 99), "retirée");
        // Un état en retard ne reprend rien, et rien ne rend la confiance ici.
        assert!(!dechue(Some(&suivi), Some(&temoin), pc));
        assert!(!dechue(None, Some(&suivi), pc));
    }

    #[test]
    fn machine_name_comes_from_the_host() {
        let nom = |h| mon_nom(h).map(|n| n.to_string());
        assert_eq!(nom("DSM01.maison.lan").as_deref(), Some("dsm01"));
        assert_eq!(nom("mon_pc").as_deref(), Some("mon-pc"));
        assert_eq!(nom("---"), None);
    }

    /// Un arrêt décidé en sauvegarde passe, sa réponse se perd, et quelqu'un
    /// relance le service : l'arrêt ne doit pas revenir.
    #[test]
    fn a_stop_already_given_back_is_never_replayed() {
        let r = Retenu {
            par: "alice".into(),
            avant: String::new(),
            marque: 7,
        };
        assert_eq!(r.rendre("", ""), Rendre::Ecrire);
        assert_eq!(r.rendre("", "6"), Rendre::Ecrire);
        assert_eq!(r.rendre("alice", "7"), Rendre::Fait);
        assert_eq!(r.rendre("", "7"), Rendre::Fait, "relancé depuis");
        assert_eq!(r.rendre("bruno", ""), Rendre::Oublier);
    }
}
