//! Remonter un serveur entier depuis ses copies : `ruche restaurer --machine`.
//!
//! 1. Démon arrêté ([`commande`]) : la copie de l'état ([`super::machine`]) est relue
//!    avec 2 parts de l'ancien serveur, montrée, puis posée d'un seul geste
//!    ([`Place::poser`]). Tous les services y sont arrêtés.
//! 2. Dans le démon ([`suite`]) : chaque service retrouve ses volumes, puis repart.
//!    Les bases d'abord, ensuite les autres, du plus petit au plus gros.
//!
//! [`Avancement`] dit où cela en est, dans l'état propre à la machine : relancer la
//! commande reprend là. Il ne contient ni part, ni clé.
//!
//! L'ancien serveur a la même identité. Un numéro les distingue, `coffre/generation`,
//! recopié sur chaque disque de sauvegarde : qui en lit un plus grand que le sien a été
//! remplacé et n'écrit plus (`R1713`).

pub mod commande;
pub(super) mod suite;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_api::{FileTrail, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_coffre::Instantane;
use ruche_config::{Kind, Lieu, Object, ServiceSpec};
use ruche_image::{ImageStore, Reprises};
use ruche_lien::{Identite, Machine};
use ruche_secrets::{MasterCheck, MasterKey, Share, WrappedKey};
use ruche_state::{Command, Forme, Local, Registre, Snapshot, StateNode, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::etat::secondes;
use super::machine::{MACHINE, Relue, relire};
use super::processus::{Disque, GENERATION, Mission, Nouvelle, Ordre, Ouvrir, Usage};
use super::restaurer::{choisir, jusque, lister};
use super::service::{
    BATTEMENT, Delais, Enfant, Lanceur, disques, interne, nom_depot, refus, tube,
};
use super::{Echec, cle};
pub use suite::{Demande, Volumes};

/// Clé de l'avancement dans l'état local.
const CLE: &str = "coffre/serveur";
/// Donnée de l'état posé : le numéro de la restauration qui l'a posé.
const MARQUE: &str = "coffre/restauration";
/// Numéro de génération, dans l'état.
const BLOB_GENERATION: &str = "coffre/generation";
/// Qui a arrêté un service qui attend ses volumes.
pub(super) const PAR: &str = "ruche restaurer --machine";
/// L'ancien serveur a pu ouvrir ses volumes après la copie : les jetons d'isolement
/// repartent aussi loin que cela au-dessus des siens.
const MARGE_EPOQUES: u64 = 1 << 20;

/// Un dépôt précis, sur un disque branché ici.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Dossier du disque.
    pub dossier: PathBuf,
    /// Machine qui y a copié.
    pub machine: u64,
    /// Numéro du dépôt.
    pub numero: u64,
    /// Identité du dépôt.
    pub id: String,
}

/// Où en est la restauration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Etape {
    /// L'état est en train d'être posé.
    Etat,
    /// Il l'est ; restent les images faites sur l'ancien serveur.
    Images,
    /// Au démon : les services.
    Services,
}

/// Ce qu'est devenu un service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Suite {
    /// Il attend.
    Attend,
    /// Ses volumes sont en place ; ce qu'il faut en savoir.
    Rendu(Option<String>),
    /// Rien n'a été remis : il reste arrêté.
    Manque(Echec),
}

/// Un service à remonter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendu {
    /// Le relancer ensuite : faux si quelqu'un l'avait arrêté avant la copie.
    pub relancer: bool,
    /// Où il en est.
    pub suite: Suite,
}

/// Une restauration de serveur commencée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Avancement {
    /// Numéro de génération pris par ce serveur.
    pub generation: u64,
    /// Où elle en est.
    pub etape: Etape,
    /// Le cluster garde son état, et seuls des volumes reviennent.
    pub volumes_seuls: bool,
    /// Nom de l'ancien serveur.
    pub nom: String,
    /// Copie de l'état.
    pub copie: String,
    /// Dépôt d'où elle vient.
    pub source: Source,
    /// Les copies de services commencées après cette heure ne comptent pas.
    pub limite: Option<u64>,
    /// Images à compléter depuis leur registre.
    pub images: BTreeSet<String>,
    /// Services, par `projet/nom`.
    pub services: BTreeMap<String, Attendu>,
}

impl Avancement {
    /// Celui de cette machine, s'il y en a un.
    pub fn lire(local: &Local) -> Result<Option<Self>, Echec> {
        let b = local.lire(CLE).map_err(rate)?.unwrap_or_default();
        match b.is_empty() {
            true => Ok(None),
            false => serde_json::from_slice(&b).map(Some).map_err(rate),
        }
    }

    /// Le garde.
    pub fn ecrire(&self, local: &Local) -> Result<(), Echec> {
        let octets = serde_json::to_vec(self).expect("sérialisation sans échec");
        local.ecrire(CLE, &octets).map_err(rate)
    }

    /// L'oublie : tout est fait.
    pub fn effacer(local: &Local) -> Result<(), Echec> {
        local.ecrire(CLE, &[]).map_err(rate)
    }
}

fn rate(e: impl std::fmt::Display) -> Echec {
    Echec::new(
        "R1734",
        format!("restauration du serveur interrompue : {e}"),
    )
}

fn illisible(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1728", e.to_string())
}

/// Dépôt trouvé dans un dossier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Depot {
    /// Machine qui l'a écrit.
    pub machine: u64,
    /// Son numéro : il augmente quand la clé des copies change.
    pub numero: u64,
    /// Dossier du disque.
    pub dossier: PathBuf,
}

impl Depot {
    /// Son dossier à lui.
    pub fn chemin(&self) -> PathBuf {
        self.dossier.join(nom_depot(self.machine, self.numero))
    }

    fn nomme(dossier: &Path, nom: &str) -> Option<Depot> {
        let (machine, numero) = nom.strip_prefix("machine-")?.split_once('-')?;
        let d = Depot {
            machine: machine.parse().ok()?,
            numero: numero.parse().ok()?,
            dossier: dossier.to_owned(),
        };
        (d.chemin() == dossier.join(nom) && d.chemin().join("config").is_file()).then_some(d)
    }
}

fn depots(dossier: &Path) -> io::Result<Vec<Depot>> {
    let mut tous = vec![];
    for e in std::fs::read_dir(dossier)? {
        tous.extend(
            e?.file_name()
                .to_str()
                .and_then(|n| Depot::nomme(dossier, n)),
        );
    }
    tous.sort();
    Ok(tous)
}

/// Dépôts de l'ancien serveur, le plus récent d'abord. `dossier` : celui du disque, ou
/// celui d'un dépôt.
pub fn trouver(dossier: &Path) -> Result<Vec<Depot>, Echec> {
    let ou = dossier.display();
    let absent = |e: io::Error| {
        Echec::new(
            "R1720",
            format!("{ou} : {e} ; `--depuis` : le dossier où le disque est monté"),
        )
    };
    let dossier = dossier.canonicalize().map_err(absent)?;
    if let (Some(parent), Some(nom)) = (dossier.parent(), dossier.file_name())
        && let Some(d) = nom.to_str().and_then(|n| Depot::nomme(parent, n))
    {
        return Ok(vec![d]);
    }
    let mut tous = depots(&dossier).map_err(absent)?;
    let machines: BTreeSet<u64> = tous.iter().map(|d| d.machine).collect();
    if machines.len() > 1 {
        let noms: Vec<String> = tous
            .iter()
            .map(|d| d.chemin().display().to_string())
            .collect();
        return Err(Echec::new(
            "R1726",
            format!(
                "ce disque a les copies de {} machines : donnez à `--depuis` le dossier de la bonne, parmi {}",
                machines.len(),
                noms.join(", ")
            ),
        ));
    }
    tous.reverse();
    match tous.is_empty() {
        true => Err(Echec::new(
            "R1726",
            format!("{ou} : aucune copie de Ruche ici ; le bon disque est-il monté ?"),
        )),
        false => Ok(tous),
    }
}

/// Pourquoi 2 parts n'ouvrent pas ce dépôt.
fn parts(e: cle::FichierError) -> Echec {
    match e {
        cle::FichierError::Parts(e) => Echec::new(
            "R1401",
            format!(
                "ces parts n'ouvrent pas cette copie : {e} ; il faut celles de l'ancien serveur, pas celles que `ruche install` a données ici"
            ),
        ),
        e => illisible(
            e.json()["erreur"]
                .as_str()
                .unwrap_or("`ruche.cle` illisible"),
        ),
    }
}

/// Un dépôt ouvert pour le relire.
struct Ouvert {
    enfant: Enfant,
    id: String,
    maitre: MasterKey,
    enveloppe: WrappedKey,
}

async fn ouvrir(
    lanceur: &Lanceur,
    depot: &Depot,
    siennes: &[Share],
    tube: Option<OwnedFd>,
) -> Result<Ouvert, Echec> {
    let delais = Delais::default();
    let mission = Mission {
        usage: Usage::Lire,
        cgroup: None,
        disque: Disque {
            nom: depot.dossier.display().to_string(),
            dossier: depot.dossier.clone(),
            depot: nom_depot(depot.machine, depot.numero),
            connu: true,
            precedent: None,
            accepte: true,
        },
        volumes: vec![],
        donnees: vec![],
        battement: BATTEMENT,
    };
    // Seul à le lire, ici.
    let tour = Arc::new(tokio::sync::Mutex::new(())).lock_owned().await;
    let mut e = lanceur.lancer(mission, tube, tour, delais.reponse).await?;
    match e.lire().await {
        Ok(Nouvelle::Disque) => e.muet = delais.muet,
        r => return Err(refus(r)),
    }
    let contenu = match e.lire().await {
        Ok(Nouvelle::Cle(c)) => c,
        r => return Err(refus(r)),
    };
    let (machine, enveloppe) = cle::lire(&contenu).map_err(parts)?;
    if machine != depot.machine {
        return Err(illisible(format!(
            "`ruche.cle` est celui de la machine {machine}, pas celui de ce dépôt"
        )));
    }
    let (maitre, mot) = cle::depuis_parts(siennes, &contenu).map_err(parts)?;
    let ordre = Ordre::Ouvrir(Ouvrir {
        mot_de_passe: mot.to_string(),
        cle: vec![],
        generation: 0,
        attendu: None,
    });
    e.dire(&ordre).await?;
    drop(ordre);
    match e.lire().await {
        Ok(Nouvelle::Pret(id)) => Ok(Ouvert {
            enfant: e,
            id,
            maitre,
            enveloppe,
        }),
        r => Err(refus(r)),
    }
}

/// Fait passer la copie `id` par le tube, jusqu'à `f`, qui peut s'arrêter avant la fin.
async fn verser<T: Send + 'static>(
    mut e: Enfant,
    id: String,
    tube: OwnedFd,
    f: impl FnOnce(std::fs::File) -> Result<T, String> + Send + 'static,
) -> Result<T, Echec> {
    e.dire(&Ordre::Extraire(id)).await?;
    let mut lecture = tokio::task::spawn_blocking(move || f(tube.into()));
    let mut tout_dit = false;
    loop {
        tokio::select! {
            lu = &mut lecture => {
                let texte = match lu.map_err(interne)? {
                    Ok(v) => return Ok(v),
                    Err(t) => t,
                };
                // Un disque muet ou débranché explique mieux un flux coupé.
                let dit = tokio::time::timeout(Duration::from_secs(2), e.lire()).await;
                return Err(match dit {
                    Ok(Ok(Nouvelle::Echec(x)) | Err(x)) if x.code != "R1728" => x,
                    _ => illisible(texte),
                });
            }
            n = e.lire(), if !tout_dit => match n {
                Ok(Nouvelle::Avancement(..)) => {}
                Ok(Nouvelle::Extrait { .. }) => tout_dit = true,
                r => return Err(refus(r)),
            },
        }
    }
}

/// Ce que contient la copie d'un serveur.
#[derive(Debug)]
pub struct Contenu {
    /// D'où elle vient.
    pub source: Source,
    /// La copie de l'état.
    pub copie: Instantane,
    /// Pour une copie ancienne : l'heure de la suivante. Les services reviennent alors à
    /// leur copie d'avant cette heure.
    pub limite: Option<u64>,
    /// La machine et son état.
    pub relue: Relue<()>,
    /// Dernière copie de chaque service dans ce dépôt.
    pub copies: BTreeMap<String, Instantane>,
    maitre: MasterKey,
    enveloppe: WrappedKey,
}

/// `projet/nom`.
pub(super) fn nom(s: &ServiceSpec) -> String {
    format!("{}/{}", s.namespace, s.name)
}

impl Contenu {
    /// Relit la copie `voulue` de l'état, ou la dernière, et liste celles des services.
    pub async fn lire(
        lanceur: &Lanceur,
        depot: &Depot,
        parts: &[Share],
        voulue: Option<&str>,
    ) -> Result<Contenu, Echec> {
        let (lecture, ecriture) = tube()?;
        let mut o = ouvrir(lanceur, depot, parts, Some(ecriture)).await?;
        let (copies, _) = lister(&mut o.enfant, MACHINE).await?;
        if copies.is_empty() {
            return Err(Echec::new(
                "R1726",
                format!(
                    "{} : aucune copie de l'état de Ruche, seulement de services ; `ruche sauvegarde lancer`, sans service nommé, la fait",
                    depot.chemin().display()
                ),
            ));
        }
        let dates: Vec<u64> = copies.iter().map(|i| secondes(i.date)).collect();
        let (copie, _) = choisir(copies, voulue)?;
        let prise = secondes(copie.date);
        let limite = voulue.and_then(|_| dates.into_iter().filter(|d| *d > prise).min());
        let relue = verser(o.enfant, copie.id.to_string(), lecture, |f| {
            let r = relire(f).map_err(|e| e.to_string());
            r.map(Relue::sans_images)
        });
        let relue = relue.await?;
        if relue.entete.machine != depot.machine {
            return Err(illisible("la copie est celle d'une autre machine"));
        }

        // Extraire finit le processus : un autre, pour les services.
        let noms: Vec<String> = services(relue.etat()).map(nom).collect();
        let mut o2 = ouvrir(lanceur, depot, parts, None).await?;
        let mut copies = BTreeMap::new();
        for n in noms {
            let (siennes, _) = lister(&mut o2.enfant, &n).await?;
            if let Some(i) = jusque(siennes, limite).pop() {
                copies.insert(n, i);
            }
        }
        Ok(Contenu {
            source: Source {
                dossier: depot.dossier.clone(),
                machine: depot.machine,
                numero: depot.numero,
                id: o.id,
            },
            copie,
            limite,
            relue,
            copies,
            maitre: o.maitre,
            enveloppe: o.enveloppe,
        })
    }

    /// Heure à partir de laquelle une copie de service ne compte pas : celle de la
    /// copie d'état suivante, ou maintenant. Un service relancé trop tôt, puis copié,
    /// n'y remplace pas ses vraies données.
    pub fn avant(&self) -> u64 {
        // L'heure d'ici peut être en retard sur celle de l'ancien serveur.
        let dates = self.copies.values().map(|i| secondes(i.date) + 1);
        let maintenant = secondes(SystemTime::now());
        let derniere = dates.max().unwrap_or(0).max(maintenant);
        self.limite.unwrap_or(derniere)
    }

    /// Les machines qui ne doivent plus répondre : l'ancien serveur, et tout son
    /// cluster s'il est dit perdu.
    pub fn eteintes(&self, cluster: bool) -> Vec<Machine> {
        let moi = self.relue.entete.machine;
        let mut machines = registre(self.relue.etat()).map_or(vec![], |r| r.machines);
        machines.retain(|m| cluster || m.id == moi);
        machines
    }

    /// Dépôts de l'ancien serveur branchés ici, celui de la copie compris.
    fn ses_depots(&self) -> Vec<PathBuf> {
        let mut dossiers = BTreeSet::from([self.source.dossier.clone()]);
        for o in self.relue.etat().objets() {
            if let Object::Disque(d) = o {
                let Lieu::Vm { dossier, .. } = &d.lieu;
                dossiers.insert(dossier.into());
            }
        }
        let siens = dossiers.iter().flat_map(|d| depots(d).unwrap_or_default());
        let siens = siens.filter(|d| d.machine == self.source.machine);
        siens.map(|d| d.chemin()).collect()
    }

    /// Le numéro à prendre : plus grand que tous ceux qu'on connaît.
    pub fn generation(&self) -> u64 {
        let etat = self.relue.etat().blob(BLOB_GENERATION).unwrap_or_default();
        let sur_disque = self.ses_depots().into_iter().map(|d| lire_generation(&d));
        sur_disque.chain([nombre(etat)]).max().unwrap_or(0) + 1
    }

    /// Écrit ce numéro sur les disques branchés : l'ancien serveur n'y copie plus dès
    /// maintenant. Rend ceux où cela n'a pas pu se faire.
    pub fn poser_generation(&self, n: u64) -> Vec<String> {
        let depots = self.ses_depots().into_iter();
        let rates = depots.filter_map(|d| {
            let e = ecrire_generation(&d, n).err()?;
            Some(format!("{} : {e}", d.display()))
        });
        rates.collect()
    }
}

fn nombre(b: &[u8]) -> u64 {
    let t = std::str::from_utf8(b).unwrap_or_default();
    t.trim().parse().unwrap_or(0)
}

fn lire_generation(depot: &Path) -> u64 {
    let mut b = vec![];
    let lu = std::fs::File::open(depot.join(GENERATION));
    let _ = lu.and_then(|f| f.take(32).read_to_end(&mut b));
    nombre(&b)
}

fn ecrire_generation(depot: &Path, n: u64) -> io::Result<()> {
    let neuf = depot.join(format!("{GENERATION}.neuf"));
    let mut f = std::fs::File::create(&neuf)?;
    writeln!(f, "{n}")?;
    f.sync_all()?;
    std::fs::rename(&neuf, depot.join(GENERATION))?;
    std::fs::File::open(depot)?.sync_all()
}

fn services(etat: &Snapshot) -> impl Iterator<Item = &ServiceSpec> {
    etat.objets().filter_map(|o| match o {
        Object::Service(s) => Some(s),
        _ => None,
    })
}

/// Magasin à part, pour lire un instantané comme l'état.
fn magasin(etat: &Snapshot) -> Store {
    let mut s = Store::new(ruche_state::Bus::new(1));
    s.restore(etat.clone());
    s
}

fn registre(etat: &Snapshot) -> Option<Registre> {
    Registre::lire(&magasin(etat)).filter(|r| !r.attend())
}

/// Parmi ces machines, celles qui répondent encore, avec leur clé à elles.
pub async fn vivantes(machines: &[Machine]) -> Vec<String> {
    let essais = machines.iter().map(|m| async {
        let la = ruche_lien::repond(m.cle, &m.adresses).await;
        la.then(|| m.nom.to_string())
    });
    let essais = futures::future::join_all(essais).await;
    essais.into_iter().flatten().collect()
}

/// L'ancien serveur, ou une machine d'un cluster dit perdu, répond encore.
pub fn encore_la(noms: &[String]) -> Echec {
    Echec::new(
        "R1712",
        format!(
            "« {} » répond encore sur le réseau : rien n'a changé",
            noms.join(" », « ")
        ),
    )
}

/// Ce serveur a déjà des services.
pub fn deja_servi(noms: &[String]) -> Echec {
    Echec::new(
        "R1711",
        format!(
            "ce serveur a déjà {} service(s) ({}) : remonter l'ancien les effacerait",
            noms.len(),
            noms.join(", ")
        ),
    )
}

/// Les données de cette machine, démon arrêté.
pub struct Place {
    data: PathBuf,
    state: Arc<StateNode>,
    local: Arc<Local>,
    audit: Arc<FileTrail>,
}

impl std::fmt::Debug for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Place").field(&self.data).finish()
    }
}

/// Ferme l'état, une fois rendu par ceux qui le tiennent encore.
pub(super) async fn fermer(mut state: Arc<StateNode>) {
    for _ in 0..100 {
        state = match Arc::try_unwrap(state) {
            Ok(s) => return s.shutdown().await,
            Err(s) => s,
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Place {
    /// Les ouvre. L'erreur est à montrer telle quelle.
    pub async fn ouvrir(data: &Path) -> Result<Place, String> {
        let texte = |e: ruche_state::StateError| e.to_string();
        let dossier = data.join("state");
        let state = StateNode::open(&dossier, 1, crate::cluster::options()).await;
        let state = Arc::new(state.map_err(texte)?);
        let pret = state.wait_applied(Duration::from_secs(30)).await;
        pret.map_err(texte)?;
        let local = Arc::new(Local::ouvrir(data, &state.read()).map_err(texte)?);
        let audit = FileTrail::open(&data.join("audit.log"), state.clone(), local.clone()).await?;
        Ok(Place {
            data: data.to_owned(),
            state,
            local,
            audit,
        })
    }

    /// Les ferme, pour que le démon puisse les rouvrir.
    pub async fn fermer(self) {
        self.audit.checkpoint().await;
        drop(self.audit);
        fermer(self.state).await;
    }

    /// La restauration commencée ici.
    pub fn avancement(&self) -> Result<Option<Avancement>, Echec> {
        Avancement::lire(&self.local)
    }

    /// Voir [`suite::vue`].
    pub fn vue(&self) -> Result<serde_json::Value, String> {
        // Illisible, il ne doit pas passer pour absent.
        self.avancement().map_err(|e| e.to_string())?;
        Ok(suite::vue(&self.state, &self.local))
    }

    /// Services déclarés.
    fn services(&self) -> Vec<String> {
        let state = self.state.read();
        let tous = state.list(Kind::Service, None).into_iter();
        tous.map(|v| super::reprise::nom(&v.value.key())).collect()
    }

    /// Vrai si cette machine est dans un cluster.
    fn en_cluster(&self) -> bool {
        self.state.en_cluster()
    }

    fn posee(&self, generation: u64) -> bool {
        let state = self.state.read();
        nombre(state.blob(MARQUE).unwrap_or_default()) == generation
    }

    /// Pose l'état de l'ancien serveur à la place de celui-ci, ses services arrêtés.
    /// Coupée n'importe où, elle se refait. Rend les disques où le numéro de génération
    /// n'a pas pu être écrit.
    pub async fn poser(
        &self,
        c: &Contenu,
        cluster_perdu: bool,
        acteur: &str,
    ) -> Result<Vec<String>, Echec> {
        let entete = &c.relue.entete;
        let avant = self.avancement()?;
        let commencee = avant.filter(|a| a.copie == c.copie.id.to_string());
        let mut a = match commencee {
            Some(a) if a.etape != Etape::Etat => return Ok(vec![]),
            Some(a) => a,
            None => Avancement {
                generation: c.generation(),
                etape: Etape::Etat,
                volumes_seuls: false,
                nom: entete.nom.clone(),
                copie: c.copie.id.to_string(),
                source: c.source.clone(),
                limite: Some(c.avant()),
                images: BTreeSet::new(),
                services: BTreeMap::new(),
            },
        };
        let posee = self.posee(a.generation);
        if !posee {
            match self.services() {
                s if !s.is_empty() => return Err(deja_servi(&s)),
                _ if self.en_cluster() => return Err(rate("cette machine est dans un cluster")),
                _ => {}
            }
        }
        // Inscrit avant d'agir.
        let details = json!({
            "machine": entete.nom,
            "copie": a.copie,
            "generation": a.generation,
            "cluster_perdu": cluster_perdu,
        });
        self.inscrire(acteur, "restaurer-machine", Some(details))
            .await?;
        a.services = attendus(c.relue.etat());
        a.ecrire(&self.local)?;
        let rates = c.poser_generation(a.generation);

        if let Some(i) = &c.relue.identite {
            let i = Identite::remettre(&self.data, i).map_err(rate)?;
            self.state.signer_avec(Arc::new(i));
        }
        let epoques = entete.epoques.iter();
        let epoques = epoques.map(|(k, n)| (k.clone(), n.saturating_add(MARGE_EPOQUES)));
        self.local
            .relever_epoques(&epoques.collect())
            .map_err(rate)?;
        if let Some(alloc) = &c.relue.alloc {
            alloc.save(&self.local).map_err(rate)?;
        }
        if !posee {
            let etat = c
                .relue
                .rouvrir(&c.maitre, &c.enveloppe)
                .map_err(illisible)?;
            let etat = preparer(etat, &a, entete.machine);
            let fait = self.state.installer(entete.machine, entete.forme, etat);
            fait.await.map_err(rate)?;
        }
        // Sinon, `ruche unlock` effacerait encore les traces d'un `rekey`.
        let temoin = self.data.join(crate::daemon::CHECK_FILE);
        MasterCheck::of(&c.maitre).save(&temoin).map_err(rate)?;
        let coupe = self.audit.commit(c.relue.suite_audit()).await;
        coupe.map_err(rate)?;
        a.etape = Etape::Images;
        a.ecrire(&self.local)?;
        Ok(rates)
    }

    async fn inscrire(
        &self,
        acteur: &str,
        action: &str,
        details: Option<serde_json::Value>,
    ) -> Result<(), Echec> {
        let e = AuditEntry {
            at: SystemTime::now(),
            actor: acteur.to_owned(),
            action: action.to_owned(),
            target: "plateforme".into(),
            outcome: Outcome::Ok,
            details,
        };
        self.audit.commit(e).await.map(drop).map_err(rate)
    }

    /// Remet les images faites sur l'ancien serveur. Rend ce qui n'est pas revenu ; le
    /// démon ira chercher les couches qui manquent.
    pub async fn images(
        &self,
        lanceur: &Lanceur,
        parts: &[Share],
        c: &Contenu,
    ) -> Result<BTreeMap<String, String>, Echec> {
        let mut a = self.avancement()?.ok_or_else(|| rate("avancement perdu"))?;
        if a.etape != Etape::Images {
            return Ok(BTreeMap::new());
        }
        let mut faites = Reprises::default();
        if !c.relue.entete.images.is_empty() {
            let depot = Depot {
                machine: c.source.machine,
                numero: c.source.numero,
                dossier: c.source.dossier.clone(),
            };
            let (lecture, ecriture) = tube()?;
            let o = ouvrir(lanceur, &depot, parts, Some(ecriture)).await?;
            let dossier = crate::driver::Paths::under(&self.data).images;
            let magasin = ImageStore::open(dossier).map_err(rate)?;
            let importer = verser(o.enfant, a.copie.clone(), lecture, move |f| {
                let relue = relire(f).map_err(|e| e.to_string())?;
                relue.images(&magasin).map_err(|e| e.to_string())
            });
            faites = importer.await?;
        }
        a.images = faites.incompletes.into_keys().collect();
        a.etape = Etape::Services;
        a.ecrire(&self.local)?;
        Ok(faites.refusees)
    }
}

/// Services à remonter, d'après la copie.
fn attendus(etat: &Snapshot) -> BTreeMap<String, Attendu> {
    let m = magasin(etat);
    let tous = services(etat).map(|s| {
        // Copié pendant qu'un serveur se remontait : il attendait ses volumes.
        let par = m.stopped(&s.namespace, &s.name);
        let a = Attendu {
            relancer: par.is_none_or(|p| p == PAR),
            suite: Suite::Attend,
        };
        (nom(s), a)
    });
    tous.collect()
}

/// L'état tel que le serveur neuf le prend : services arrêtés tant qu'ils n'ont pas leurs
/// volumes, et plus rien de ce que l'ancien avait en cours.
fn preparer(mut etat: Snapshot, a: &Avancement, moi: u64) -> Snapshot {
    let g = a.generation.to_string().into_bytes();
    etat.poser(BLOB_GENERATION, Some(g.clone()));
    etat.poser(MARQUE, Some(g));
    // Des volumes gardés ou à moitié échangés, sur des disques d'avant.
    for k in etat.cles(super::reprise::PREFIXE) {
        etat.poser(&k, None);
    }
    let arrets: Vec<Command> = services(&etat)
        .filter(|s| a.services.get(&nom(s)).is_some_and(|x| x.relancer))
        .map(|s| Command::stop(&s.namespace, &s.name, PAR))
        .collect();
    // Les autres machines sont perdues : leur clé ne doit plus rien ouvrir ici.
    let seul = registre(&etat)
        .filter(|r| r.machines.len() > 1)
        .map(|mut r| {
            let autres: Vec<u64> = r
                .machines
                .iter()
                .map(|m| m.id)
                .filter(|i| *i != moi)
                .collect();
            autres.into_iter().for_each(|i| r.retirer(i));
            r.fondateur = moi;
            r.avancer();
            r.ecriture()
        });
    for c in arrets.into_iter().chain(seul) {
        if let Command::PutBlob { key, value } = c {
            etat.poser(&key, Some(value));
        }
    }
    etat
}

/// Vrai si la copie vient d'un cluster de plusieurs machines.
pub fn d_un_cluster(c: &Contenu) -> bool {
    matches!(c.relue.entete.forme, Forme::Cluster { .. })
        && registre(c.relue.etat()).is_some_and(|r| r.machines.len() > 1)
}

/// Un cluster ne se refait pas sans le dire.
pub fn cluster_refuse(c: &Contenu) -> Echec {
    let e = &c.relue.entete;
    let r = registre(c.relue.etat());
    let autres = r
        .iter()
        .flat_map(|r| &r.machines)
        .filter(|m| m.id != e.machine);
    let autres: Vec<String> = autres.map(|m| m.nom.to_string()).collect();
    Echec::new(
        "R1733",
        format!(
            "« {} » était dans un cluster avec « {} » : l'état de cette copie est peut-être plus vieux que le leur",
            e.nom,
            autres.join(" », « ")
        ),
    )
}

/// Disque déclaré qui porte ce dépôt.
fn declare(state: &Store, s: &Source) -> Option<ruche_config::DisqueSpec> {
    let sien = |d: &&ruche_config::DisqueSpec| {
        let f = super::service::Fiche::lire(state, &d.name);
        f.id.as_ref() == Some(&s.id) && f.machine == s.machine && f.numero == s.numero
    };
    disques(state).find(sien).cloned()
}
