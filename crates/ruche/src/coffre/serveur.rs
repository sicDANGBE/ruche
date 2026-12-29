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
//! | Étape | Écrit | Coupée ici, relancée |
//! |---|---|---|
//! | contrôles | rien | recommence |
//! | `Etat`, pas posée | audit, avancement | recommence ; une autre copie est permise |
//! | `Etat`, posée | l'état, d'un geste | même copie ; refait la suite locale |
//! | suite locale | identité, jetons, témoin de la clé, audit | refaite |
//! | `Images` | images ; ce qui manque est noté | refaite |
//! | `Reglages` | options du démon, puis `ruche.generation` sur les disques | refaite, sans part |
//! | `Services` | volumes, un service à la fois | ne reprend que ce qui manque |
//!
//! Tant qu'aucun service n'a ses volumes, [`Place::abandonner`] rend à l'ancien serveur
//! le droit d'écrire.
//!
//! L'ancien serveur a la même identité. Un numéro les distingue, `coffre/generation`,
//! recopié sur chaque disque de sauvegarde ([`super::generation`]) : qui en lit un plus
//! grand que le sien a été remplacé et n'écrit plus (`R1713`).

pub mod choix;
pub mod commande;
pub mod lointain;
pub(super) mod suite;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_api::{FileTrail, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_cli::jour;
use ruche_coffre::Instantane;
use ruche_config::{Kind, Lieu, Object, ServiceSpec};
use ruche_image::{ImageStore, Reprises};
use ruche_lien::{Identite, Machine};
use ruche_secrets::{MasterCheck, MasterKey, Share, WrappedKey};
use ruche_state::{Command, Forme, Local, Registre, Snapshot, StateNode, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::etat::secondes;
use super::generation::{self, Lue};
use super::machine::{MACHINE, Reglages, Relue, relire};
use super::processus::{
    Disque, GENERATION, Illisibles, Mission, Nouvelle, Ordre, Ouvrir, Tenir, Usage,
};
use super::restaurer::{SANS_VERROU, choisir, du_futur, jusque, lister};
use super::service::{
    BATTEMENT, Delais, Enfant, Lanceur, disques, interne, nom_depot, refus, tube,
};
use super::{Echec, cle};
pub use lointain::Endroit;
use lointain::Lointain;
pub use suite::{Demande, Volumes};

/// Clé de l'avancement dans l'état local.
const CLE: &str = "coffre/serveur";
/// Donnée de l'état posé : le numéro de la restauration qui l'a posé.
const MARQUE: &str = "coffre/restauration";
/// Numéro de génération, dans l'état.
pub(super) const BLOB_GENERATION: &str = "coffre/generation";
/// Qui a arrêté un service qui attend ses volumes.
pub(super) const PAR: &str = "ruche restaurer --machine";
/// L'ancien serveur a pu ouvrir ses volumes après la copie : les jetons d'isolement
/// repartent aussi loin que cela au-dessus des siens.
const MARGE_EPOQUES: u64 = 1 << 20;

/// Un dépôt précis, sur un disque branché ici ou dans un stockage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Où est le disque.
    pub dossier: Endroit,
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
    /// L'état se pose. L'est-il ? Lui seul le dit, il le porte.
    Etat,
    /// Restent les images faites sur l'ancien serveur.
    Images,
    /// Restent les options du démon, et le numéro à écrire sur les disques.
    Reglages,
    /// Au démon : les services.
    Services,
    /// Rendue à l'ancien serveur : celui-ci ne copie plus rien, et se réinstalle.
    Abandonnee,
}

/// Ce qu'est devenu un service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Suite {
    /// Il attend.
    Attend,
    /// Ses volumes sont en place ; ce qu'il faut en savoir.
    Rendu(Option<String>),
    /// De même, mais des données manquent : lesquelles.
    Incomplet(String),
    /// Relancé à la main avant d'avoir ses volumes : ils n'ont pas été remis. À réessayer.
    NonRemis(String),
    /// Rien n'a été remis : il reste arrêté.
    Manque(Echec),
}

impl Suite {
    /// Vrai s'il n'y a plus rien à lui remettre.
    pub(super) fn faite(&self) -> bool {
        matches!(self, Suite::Rendu(_) | Suite::Incomplet(_))
    }
}

/// Un service à remonter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendu {
    /// Le relancer ensuite : faux si quelqu'un l'avait arrêté avant la copie.
    pub relancer: bool,
    /// Où il en est.
    pub suite: Suite,
    /// Date de la copie qu'il a retrouvée.
    #[serde(default)]
    pub copie: Option<u64>,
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
    /// Images qui ne reviendront pas, et pourquoi.
    pub perdues: BTreeMap<String, String>,
    /// Options de `ruche server` sur l'ancien serveur.
    pub reglages: Option<Reglages>,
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

/// Plus rien ne se reprend ici.
fn abandonnee(a: &Avancement) -> Echec {
    Echec::new(
        "R1739",
        format!("la restauration de « {} » a été abandonnée ici", a.nom),
    )
}

fn illisible(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1728", e.to_string())
}

/// Dépôt trouvé sur un disque.
#[derive(Debug, Clone)]
pub struct Depot {
    /// Machine qui l'a écrit.
    pub machine: u64,
    /// Son numéro : il augmente quand la clé des copies change.
    pub numero: u64,
    /// Où est le disque.
    pub dossier: Endroit,
    /// Pour un stockage : la clé qui l'ouvre, et ce qui y a été vu.
    pub loin: Option<Lointain>,
}

/// Machine et numéro du dépôt de ce nom.
fn nomme(nom: &str) -> Option<(u64, u64)> {
    let (machine, numero) = nom.strip_prefix("machine-")?.split_once('-')?;
    let (machine, numero) = (machine.parse().ok()?, numero.parse().ok()?);
    (nom_depot(machine, numero) == nom).then_some((machine, numero))
}

impl PartialEq for Depot {
    fn eq(&self, autre: &Self) -> bool {
        self.rang() == autre.rang()
    }
}

impl Depot {
    fn rang(&self) -> (u64, u64, &Endroit) {
        (self.machine, self.numero, &self.dossier)
    }

    /// Son dossier à lui.
    pub fn chemin(&self) -> PathBuf {
        self.dossier.chemin(&self.nom())
    }

    fn nomme(dossier: &Path, nom: &str) -> Option<Depot> {
        let (machine, numero) = nomme(nom)?;
        let d = Depot {
            machine,
            numero,
            dossier: Endroit::Dossier(dossier.to_owned()),
            loin: None,
        };
        d.la().unwrap_or(false).then_some(d)
    }

    fn nom(&self) -> String {
        nom_depot(self.machine, self.numero)
    }

    /// Dossier de son disque.
    fn ici(&self) -> io::Result<&Path> {
        let d = self.dossier.dossier();
        d.ok_or_else(|| io::ErrorKind::Unsupported.into())
    }

    /// Vrai si c'est bien un dépôt, et pas un lien.
    fn la(&self) -> io::Result<bool> {
        let d = generation::depot(self.ici()?, &self.nom())?;
        let s = rustix::fs::statat(&d, "config", rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(rustix::fs::FileType::from_raw_mode(s.st_mode).is_file())
    }

    /// Quand son `ruche.cle` a été écrit : les parts qui l'ouvrent servaient ce jour-là.
    fn servait(&self) -> Option<u64> {
        if let Some(l) = &self.loin {
            return l.servait;
        }
        let d = generation::depot(self.ici().ok()?, &self.nom()).ok()?;
        let s = rustix::fs::statat(&d, cle::FICHIER, rustix::fs::AtFlags::SYMLINK_NOFOLLOW);
        u64::try_from(s.ok()?.st_mtime).ok()
    }

    fn generation(&self) -> io::Result<Lue> {
        match &self.loin {
            Some(l) => Ok(l.generation),
            None => generation::lire_dans(self.ici()?, &self.nom()),
        }
    }

    fn marquer(&self, n: u64) -> io::Result<()> {
        generation::ecrire_dans(self.ici()?, &self.nom(), n)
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
    tous.sort_by(|a, b| a.rang().cmp(&b.rang()));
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
    tous.reverse();
    choisir_machine(&ou.to_string(), tous)
}

/// Les copies d'une seule machine, ou pourquoi il faut choisir. `ou` : le disque.
fn choisir_machine(ou: &str, tous: Vec<Depot>) -> Result<Vec<Depot>, Echec> {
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
    match tous.is_empty() {
        true => Err(Echec::new(
            "R1726",
            format!("{ou} : aucune copie de Ruche ici ; le bon disque est-il monté ?"),
        )),
        false => Ok(tous),
    }
}

/// Celles qu'il faut.
const LESQUELLES: &str =
    "il faut celles de l'ancien serveur, pas celles que `ruche install` a données ici";

/// Pourquoi 2 parts n'ouvrent pas ce dépôt.
fn parts(e: cle::FichierError) -> Echec {
    match e {
        cle::FichierError::Parts(e) => Echec::new(
            "R1401",
            format!("ces parts n'ouvrent pas cette copie : {e} ; {LESQUELLES}"),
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
    let (dossier, distant) = depot.dossier.lieu();
    let porte = lointain::porte(
        &depot.dossier,
        depot.loin.as_ref().and_then(|l| l.cle.as_ref()),
    )?;
    let mission = Mission {
        usage: Usage::Lire,
        cgroup: None,
        disque: Disque {
            nom: depot.dossier.to_string(),
            dossier,
            distant,
            depot: nom_depot(depot.machine, depot.numero),
            connu: true,
            precedent: None,
            accepte: true,
            generation: 0,
        },
        volumes: vec![],
        donnees: vec![],
        battement: BATTEMENT,
        loin: None,
        tenir: Tenir::default(),
        cache: None,
    };
    // Seul à le lire, ici.
    let tour = Arc::new(tokio::sync::Mutex::new(())).lock_owned().await;
    let mut e = lanceur
        .relier(porte, mission, tube, tour, delais.reponse)
        .await?;
    match e.lire().await {
        Ok(Nouvelle::Disque) => e.muet = delais.muet,
        r => return Err(refus(r)),
    }
    let contenu = match e.lire().await {
        Ok(Nouvelle::Cle(c)) => c,
        r => return Err(refus(r)),
    };
    if contenu.is_empty() {
        return Err(illisible(
            "`ruche.cle` n'y est pas : le dépôt n'a jamais été fini, ou ce fichier a été effacé",
        ));
    }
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
        jeton: None,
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
/// Vrai si elle a été lue sans verrou.
async fn verser<T: Send + 'static>(
    e: &mut Enfant,
    id: String,
    tube: OwnedFd,
    f: impl FnOnce(std::fs::File) -> Result<T, String> + Send + 'static,
) -> Result<(T, bool), Echec> {
    e.dire(&Ordre::Extraire(id)).await?;
    let mut lecture = tokio::task::spawn_blocking(move || f(tube.into()));
    let (mut tout_dit, mut sans_verrou) = (false, false);
    loop {
        tokio::select! {
            lu = &mut lecture => {
                let texte = match lu.map_err(interne)? {
                    Ok(v) => {
                        // Dit avant le premier octet, mais peut-être pas encore entendu.
                        let reste = async {
                            if tout_dit {
                                return;
                            }
                            loop {
                                match e.lire().await {
                                    Ok(Nouvelle::SansVerrou) => sans_verrou = true,
                                    Ok(Nouvelle::Avancement(..)) => {}
                                    _ => break,
                                }
                            }
                        };
                        let _ = tokio::time::timeout(Duration::from_secs(2), reste).await;
                        return Ok((v, sans_verrou));
                    }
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
                Ok(Nouvelle::SansVerrou) => sans_verrou = true,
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
    /// Ce qu'il faut en savoir avant de donner l'accord.
    pub alertes: Vec<String>,
    /// Un dépôt plus récent, qui n'a pas de copie de l'état.
    pub plus_recent: Option<PathBuf>,
    /// Le dépôt d'où elle vient.
    depot: Depot,
    /// Tous ceux qui ont été trouvés dans un stockage, celui-là compris.
    loin: Vec<Depot>,
    maitre: MasterKey,
    enveloppe: WrappedKey,
}

/// `projet/nom`.
pub(super) fn nom(s: &ServiceSpec) -> String {
    format!("{}/{}", s.namespace, s.name)
}

/// Une copie de l'état, relue.
struct Etat {
    copie: Instantane,
    /// L'heure de la suivante, si une ancienne a été demandée.
    limite: Option<u64>,
    relue: Relue<()>,
    sans_verrou: bool,
    abimees: Illisibles,
}

/// Une copie de l'état qui ne se relit pas.
type Ecartee = (Instantane, Echec);

/// La copie `voulue` de l'état, ou la dernière qui n'est pas dans `ecartees`. Abîmée, elle
/// y est ajoutée, et `None` est rendu : la précédente reste à essayer.
async fn lire_etat(
    enfant: &mut Enfant,
    depot: &Depot,
    voulue: Option<&str>,
    ecartees: &mut Vec<Ecartee>,
    lecture: OwnedFd,
) -> Result<Option<Etat>, Echec> {
    let (mut copies, abimees) = lister(enfant, MACHINE).await?;
    let dates: Vec<u64> = copies.iter().map(|i| secondes(i.date)).collect();
    copies.retain(|i| ecartees.iter().all(|(e, _)| e.id != i.id));
    if copies.is_empty() {
        return Err(match ecartees.first() {
            Some((_, e)) => e.clone(),
            None if abimees.nombre > 0 => illisible(format!(
                "{} copie(s) illisible(s), et aucune copie de l'état de Ruche parmi les autres",
                abimees.nombre
            )),
            None => Echec::new(
                "R1726",
                format!(
                    "{} : aucune copie de l'état de Ruche, seulement de services ; `ruche sauvegarde lancer`, sans service nommé, la fait",
                    depot.chemin().display()
                ),
            ),
        });
    }
    let (copie, _) = choisir(copies, voulue)?;
    let prise = secondes(copie.date);
    let limite = voulue.and_then(|_| dates.into_iter().filter(|d| *d > prise).min());
    let relue = verser(enfant, copie.id.to_string(), lecture, |f| {
        let r = relire(f).map_err(|e| e.to_string());
        r.map(Relue::sans_images)
    });
    let relue = relue
        .await
        .and_then(|(r, sans_verrou)| match r.entete.machine == depot.machine {
            true => Ok((r, sans_verrou)),
            false => Err(illisible("la copie est celle d'une autre machine")),
        });
    match relue {
        Ok((relue, sans_verrou)) => Ok(Some(Etat {
            copie,
            limite,
            relue,
            sans_verrou,
            abimees,
        })),
        Err(e) if voulue.is_none() && e.code == "R1728" => {
            ecartees.push((copie, e));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Ce qu'il faut savoir d'une copie de l'état avant de la poser.
fn a_dire(e: &Etat, ecartees: &[Ecartee]) -> Vec<String> {
    let prise = jour(secondes(e.copie.date));
    let mut dits: Vec<String> = vec![];
    if let [(derniere, pourquoi), ..] = ecartees {
        dits.push(format!(
            "la dernière copie de l'état, du {}, est abîmée ({}) : c'est celle du {prise} qui sera posée ; ce que Ruche a appris entre les deux manquera",
            jour(secondes(derniere.date)),
            pourquoi.texte
        ));
    }
    if e.abimees.apres(secondes(e.copie.date)) {
        dits.push(format!(
            "{} copie(s) illisible(s) dans ce dépôt, de l'état ou d'un service : une plus récente que celle du {prise} en est peut-être",
            e.abimees.nombre
        ));
    }
    dits.extend(du_futur(e.copie.date, SystemTime::now()));
    if e.sans_verrou {
        dits.push(SANS_VERROU.into());
    }
    dits
}

/// Copies de l'état essayées, de la dernière à la plus ancienne.
const ESSAIS: usize = 10;

impl Contenu {
    /// Relit la copie `voulue` de l'état, ou la dernière qui se lit, et liste celles des
    /// services.
    pub async fn lire(
        lanceur: &Lanceur,
        depot: &Depot,
        parts: &[Share],
        voulue: Option<&str>,
    ) -> Result<Contenu, Echec> {
        let mut ecartees = vec![];
        let (o, etat) = loop {
            // Extraire finit le processus : un autre à chaque essai.
            let (lecture, ecriture) = tube()?;
            let mut o = ouvrir(lanceur, depot, parts, Some(ecriture)).await?;
            let lu = lire_etat(&mut o.enfant, depot, voulue, &mut ecartees, lecture).await;
            o.enfant.sortir().await;
            match lu? {
                Some(etat) => break (o, etat),
                None if ecartees.len() == ESSAIS => {
                    return Err(illisible(format!(
                        "les {ESSAIS} dernières copies de l'état sont abîmées ; `--copie` en choisit une plus ancienne"
                    )));
                }
                None => {}
            }
        };
        let mut c = Contenu {
            source: Source {
                dossier: depot.dossier.clone(),
                machine: depot.machine,
                numero: depot.numero,
                id: o.id,
            },
            alertes: a_dire(&etat, &ecartees),
            copie: etat.copie,
            limite: etat.limite,
            relue: etat.relue,
            copies: BTreeMap::new(),
            plus_recent: None,
            loin: vec![],
            depot: depot.clone(),
            maitre: o.maitre,
            enveloppe: o.enveloppe,
        };
        c.completer(lanceur, depot, parts).await?;
        Ok(c)
    }

    /// Cherche dans ce dépôt les copies des services qui n'en ont pas encore : un disque
    /// garde ceux d'avant un `cle --renouveler`.
    pub async fn completer(
        &mut self,
        lanceur: &Lanceur,
        depot: &Depot,
        parts: &[Share],
    ) -> Result<(), Echec> {
        let noms = services(self.relue.etat()).map(nom);
        let noms: Vec<String> = noms.filter(|n| !self.copies.contains_key(n)).collect();
        if noms.is_empty() {
            return Ok(());
        }
        let mut o = ouvrir(lanceur, depot, parts, None).await?;
        let mut fait = Ok(());
        for n in noms {
            match lister(&mut o.enfant, &n).await {
                Ok((siennes, _)) => {
                    let derniere = jusque(siennes, self.limite).pop();
                    self.copies.extend(derniere.map(|i| (n, i)));
                }
                Err(e) => {
                    fait = Err(e);
                    break;
                }
            }
        }
        o.enfant.sortir().await;
        fait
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

    /// Le numéro à prendre : plus grand que tous ceux qu'on connaît.
    pub fn generation(&self) -> Result<u64, Echec> {
        let etat = magasin(self.relue.etat());
        let sur = nombre(etat.blob(BLOB_GENERATION).unwrap_or_default());
        let mut plus_grand = sur;
        for d in ses_depots(&etat, &self.source).iter().chain(&self.loin) {
            // Le reste est dit par [`Contenu::a_savoir`], et sera refait : un disque
            // hostile n'empêche pas de revenir, et ne choisit pas ce numéro.
            if let Ok(Lue::Numero(n)) = d.generation()
                && generation::plausible(n, sur)
            {
                plus_grand = plus_grand.max(n);
            }
        }
        match plus_grand < generation::MAX {
            true => Ok(plus_grand + 1),
            false => Err(illisible(format!(
                "la copie se dit à la génération {plus_grand} : ce n'est pas un numéro de Ruche"
            ))),
        }
    }

    /// Disques à brancher avant de continuer, s'ils ont servi.
    pub fn a_brancher(&self) -> Vec<String> {
        let etat = magasin(self.relue.etat());
        inconnus(&etat, &self.source, &self.relue.entete.nom)
    }

    /// Ce que les disques branchés ici, ou pas, laissent craindre.
    pub fn a_savoir(&self) -> Vec<String> {
        let etat = magasin(self.relue.etat());
        let mut dits = absents(&etat, &self.source);
        dits.extend(pas_regardes(&etat, &self.source));
        let sur = nombre(etat.blob(BLOB_GENERATION).unwrap_or_default());
        for d in ses_depots(&etat, &self.source).iter().chain(&self.loin) {
            let quoi = match d.generation() {
                Ok(Lue::Numero(n)) if !generation::plausible(n, sur) => {
                    format!("dit {n}, invraisemblable : ignoré, il sera refait")
                }
                Ok(Lue::Absurde) => {
                    "dit un nombre invraisemblable : ignoré, il sera refait".to_owned()
                }
                Ok(Lue::Illisible) => "illisible, il sera refait".to_owned(),
                Err(e) => e.to_string(),
                Ok(_) => continue,
            };
            dits.push(format!("{} : `{GENERATION}` {quoi}", d.chemin().display()));
        }
        dits
    }
}

/// Les autres disques du réseau : cette commande n'a que la clé du sien.
fn pas_regardes(etat: &Store, source: &Source) -> Vec<String> {
    let porte = lointain::disque_de(etat, source).map(|d| d.name);
    let autres = disques(etat).filter(|d| d.lieu.machine().is_none());
    let autres = autres.filter(|d| Some(&d.name) != porte.as_ref());
    let dits = autres.map(|d| {
        format!(
            "disque « {} », {} : pas regardé ici ; s'il a une copie de l'état plus récente, relancez avec `--depuis` et cette adresse",
            d.name,
            Endroit::de(d)
        )
    });
    dits.collect()
}

/// Disques de cette machine où l'état ne connaît aucune copie, et qui n'en montrent pas.
/// Leur fiche a pu être écrite après la copie de l'état.
fn inconnus(etat: &Store, source: &Source, machine: &str) -> Vec<String> {
    let seule = registre_de(etat).is_none_or(|r| r.machines.len() < 2);
    let siens = disques(etat).filter_map(|d| {
        // Un stockage ne se branche pas.
        let Lieu::Vm {
            machine: porteuse,
            dossier,
        } = &d.lieu
        else {
            return None;
        };
        let connue = super::service::Fiche::lire(etat, d, source.machine);
        let connue = connue.id.is_some();
        if connue || !(seule || porteuse.as_str() == machine) {
            return None;
        }
        let la = depots(Path::new(dossier)).unwrap_or_default();
        let la = la.iter().any(|x| x.machine == source.machine) || source.dossier.dossier() == Some(Path::new(dossier));
        (!la).then(|| {
            format!(
                "disque « {} » : aucune copie dans {dossier}, et cette copie de l'état n'en connaît pas ; s'il a servi, branchez-le avant de continuer, il a peut-être les plus récentes",
                d.name
            )
        })
    });
    siens.collect()
}

/// Dépôts de l'ancien serveur branchés ici, celui de la copie compris. Ceux d'un stockage
/// n'y sont pas : il faut sa clé, que le démon aura.
fn ses_depots(etat: &Store, source: &Source) -> Vec<Depot> {
    let mut endroits: BTreeSet<Endroit> = disques(etat).map(Endroit::de).collect();
    endroits.insert(source.dossier.clone());
    let dossiers = endroits.iter().filter_map(Endroit::dossier);
    let siens = dossiers.flat_map(|d| depots(d).unwrap_or_default());
    siens.filter(|d| d.machine == source.machine).collect()
}

/// Disques où l'ancien serveur copiait, et qui ne sont pas là : lui, s'il se rallume avec
/// eux, y écrira encore.
fn absents(etat: &Store, source: &Source) -> Vec<String> {
    let porte = declare(etat, source).map(|d| d.name);
    let copie = |d: &&ruche_config::DisqueSpec| {
        let f = super::service::Fiche::lire(etat, d, source.machine);
        f.id.is_some() && f.machine == source.machine && Some(&d.name) != porte.as_ref()
    };
    let dits = disques(etat).filter(copie).filter_map(|d| {
        let endroit = Endroit::de(d);
        let dossier = endroit.dossier()?;
        let la = depots(dossier).unwrap_or_default();
        let la = la.iter().any(|x| x.machine == source.machine);
        (!la).then(|| {
            format!(
                "disque « {} » : ses copies ne sont pas dans {}, il n'est sans doute pas branché",
                d.name,
                dossier.display()
            )
        })
    });
    dits.collect()
}

fn nombre(b: &[u8]) -> u64 {
    let t = std::str::from_utf8(b).unwrap_or_default();
    t.trim().parse().unwrap_or(0)
}

pub(super) fn services(etat: &Snapshot) -> impl Iterator<Item = &ServiceSpec> {
    etat.objets().filter_map(|o| match o {
        Object::Service(s) => Some(s),
        _ => None,
    })
}

/// Magasin à part, pour lire un instantané comme l'état.
pub(super) fn magasin(etat: &Snapshot) -> Store {
    let mut s = Store::new(ruche_state::Bus::new(1));
    s.restore(etat.clone());
    s
}

fn registre(etat: &Snapshot) -> Option<Registre> {
    registre_de(&magasin(etat))
}

fn registre_de(etat: &Store) -> Option<Registre> {
    Registre::lire(etat).filter(|r| !r.attend())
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
    /// Écriture où tout s'arrête, comme si Ruche était tué ; 0 : aucune.
    #[cfg(test)]
    pub(super) coupure: std::sync::atomic::AtomicUsize,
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
            #[cfg(test)]
            coupure: 0.into(),
        })
    }

    /// À appeler avant chaque écriture.
    fn pas(&self) -> Result<(), Echec> {
        #[cfg(test)]
        if self.coupure.load(std::sync::atomic::Ordering::SeqCst) > 0
            && self
                .coupure
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
                == 1
        {
            return Err(rate("coupure"));
        }
        Ok(())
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

    fn noter(&self, a: &Avancement) -> Result<(), Echec> {
        self.pas()?;
        a.ecrire(&self.local)
    }

    /// Une restauration dont l'état est en place : elle se finit, ou s'abandonne.
    pub fn engagee(&self) -> Result<Option<Avancement>, Echec> {
        let a = self.avancement()?;
        Ok(a.filter(|a| engagee(&self.state.read(), a)))
    }

    /// Après un échec : vrai si rien n'avait changé ici, et tout est alors oublié.
    pub fn renoncer(&self) -> Result<bool, Echec> {
        match (self.engagee()?, self.avancement()?) {
            (Some(_), _) => Ok(false),
            (None, None) => Ok(true),
            (None, Some(_)) => Avancement::effacer(&self.local).map(|()| true),
        }
    }

    /// Pose l'état de l'ancien serveur à la place de celui-ci, ses services arrêtés. Tout
    /// ce qui peut refuser passe d'abord ; aucun disque n'est touché. Coupée n'importe où,
    /// elle se refait.
    pub async fn poser(&self, c: &Contenu, cluster_perdu: bool, acteur: &str) -> Result<(), Echec> {
        let entete = &c.relue.entete;
        let copie = c.copie.id.to_string();
        let mut a = match self.engagee()? {
            Some(a) if a.etape == Etape::Abandonnee => return Err(abandonnee(&a)),
            Some(a) if a.copie != copie => {
                return Err(rate(format!(
                    "l'état en place vient de la copie {}, elle seule peut la finir",
                    court(&a.copie)
                )));
            }
            Some(a) if a.etape != Etape::Etat => return Ok(()),
            Some(a) => return self.finir_pose(c, a).await,
            None => Avancement {
                generation: c.generation()?,
                etape: Etape::Etat,
                volumes_seuls: false,
                nom: entete.nom.clone(),
                copie,
                source: c.source.clone(),
                limite: Some(c.avant()),
                images: BTreeSet::new(),
                perdues: BTreeMap::new(),
                reglages: Some(entete.reglages.clone()),
                services: BTreeMap::new(),
            },
        };
        match self.services() {
            s if !s.is_empty() => return Err(deja_servi(&s)),
            _ if self.en_cluster() => return Err(rate("cette machine est dans un cluster")),
            _ => {}
        }
        a.services = attendus(c.relue.etat(), entete.machine);
        let identite = match &c.relue.identite {
            Some(i) => {
                let i = Identite::relire(i);
                Some(i.ok_or_else(|| illisible("l'identité copiée est abîmée"))?)
            }
            None => None,
        };
        let etat = c.relue.rouvrir(&c.maitre, &c.enveloppe);
        let etat = preparer(etat.map_err(illisible)?, &a, entete.machine, cluster_perdu);

        // Inscrit avant d'agir.
        let details = json!({
            "machine": entete.nom,
            "copie": a.copie,
            "generation": a.generation,
            "cluster_perdu": cluster_perdu,
        });
        self.inscrire(acteur, "restaurer-machine", Some(details))
            .await?;
        self.noter(&a)?;
        // En mémoire seulement : l'état d'un cluster ne s'ouvre qu'avec elle.
        if let Some(i) = identite {
            self.state.signer_avec(Arc::new(i));
        }
        self.pas()?;
        let fait = self.state.installer(entete.machine, entete.forme, etat);
        fait.await.map_err(rate)?;
        self.finir_pose(c, a).await
    }

    /// Ce que l'état ne porte pas. Jusqu'au bout, Ruche refuse de démarrer : voir
    /// [`demarrage`].
    async fn finir_pose(&self, c: &Contenu, mut a: Avancement) -> Result<(), Echec> {
        let entete = &c.relue.entete;
        if let Some(i) = &c.relue.identite {
            self.pas()?;
            let i = Identite::remettre(&self.data, i).map_err(rate)?;
            self.state.signer_avec(Arc::new(i));
        }
        let epoques = entete.epoques.iter();
        let epoques = epoques.map(|(k, n)| (k.clone(), n.saturating_add(MARGE_EPOQUES)));
        self.pas()?;
        self.local
            .relever_epoques(&epoques.collect())
            .map_err(rate)?;
        if let Some(alloc) = &c.relue.alloc {
            self.pas()?;
            alloc.save(&self.local).map_err(rate)?;
        }
        // Sinon, `ruche unlock` effacerait encore les traces d'un `rekey`.
        let temoin = self.data.join(crate::daemon::CHECK_FILE);
        self.pas()?;
        MasterCheck::of(&c.maitre).save(&temoin).map_err(rate)?;
        self.pas()?;
        let coupe = self.audit.commit(c.relue.suite_audit()).await;
        coupe.map_err(rate)?;
        a.etape = Etape::Images;
        self.noter(&a)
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
        self.pas()?;
        self.audit.commit(e).await.map(drop).map_err(rate)
    }

    /// Remet les images faites sur l'ancien serveur. Rend ce qui n'est pas revenu : les
    /// services de ces images le diront, tout le reste continue. Le démon ira chercher les
    /// couches qui manquent.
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
        let voulues = &c.relue.entete.images;
        if !voulues.is_empty() {
            self.pas()?;
            match self.importer(lanceur, parts, c).await {
                Ok(faites) => {
                    a.images = faites.incompletes.into_keys().collect();
                    a.perdues = faites.refusees;
                }
                Err(e) => {
                    let raison = format!("les images de la copie ne se lisent pas : {}", e.texte);
                    let toutes = voulues.iter().map(|i| (i.clone(), raison.clone()));
                    a.perdues = toutes.collect();
                }
            }
        }
        a.etape = Etape::Reglages;
        self.noter(&a)?;
        Ok(a.perdues)
    }

    async fn importer(
        &self,
        lanceur: &Lanceur,
        parts: &[Share],
        c: &Contenu,
    ) -> Result<Reprises, Echec> {
        let (lecture, ecriture) = tube()?;
        let mut o = ouvrir(lanceur, &c.depot, parts, Some(ecriture)).await?;
        let dossier = crate::driver::Paths::under(&self.data).images;
        let magasin = ImageStore::open(dossier).map_err(rate)?;
        let importer = verser(&mut o.enfant, c.copie.id.to_string(), lecture, move |f| {
            let relue = relire(f).map_err(|e| e.to_string())?;
            relue.images(&magasin).map_err(|e| e.to_string())
        });
        let faites = importer.await;
        o.enfant.sortir().await;
        faites.map(|(f, _)| f)
    }

    /// Une fois les options du démon reprises : écrit le numéro sur les disques branchés,
    /// et l'ancien serveur n'y copie plus. Rend ceux où cela n'a pas pu se faire.
    pub fn marquer(&self) -> Result<Vec<String>, Echec> {
        let mut a = self.avancement()?.ok_or_else(|| rate("avancement perdu"))?;
        if a.etape != Etape::Reglages {
            return Ok(vec![]);
        }
        let (siens, mut rates) = {
            let state = self.state.read();
            (ses_depots(&state, &a.source), absents(&state, &a.source))
        };
        for d in siens {
            self.pas()?;
            let fait = match d.generation() {
                Ok(Lue::Numero(n))
                    if n > a.generation && generation::plausible(n, a.generation) =>
                {
                    Err(format!("à la génération {n}, un autre serveur l'a repris"))
                }
                _ => d.marquer(a.generation).map_err(|e| e.to_string()),
            };
            if let Err(e) = fait {
                rates.push(format!("{} : {e}", d.chemin().display()));
            }
        }
        a.etape = Etape::Services;
        self.noter(&a)?;
        Ok(rates)
    }

    /// Ce que l'abandon ferait, ou pourquoi il est trop tard. `None` : rien n'a changé
    /// ici, il n'y a qu'à oublier.
    pub fn abandonnable(&self) -> Result<Option<Avancement>, Echec> {
        let Some(a) = self.engagee()? else {
            return match self.avancement()? {
                Some(_) => Ok(None),
                None => Err(rate("aucune n'est commencée ici")),
            };
        };
        if a.volumes_seuls {
            return Err(rate(
                "seuls des volumes reviennent, dans un cluster qui a son état : il n'y a rien à rendre à l'ancienne machine",
            ));
        }
        let state = self.state.read();
        let mut servis = a.services.iter().filter(|(n, x)| {
            let k = super::reprise::cle(n);
            // Relancé à la main : il a pu écrire.
            let tourne = k.is_some_and(|k| {
                state.get(&k).is_some() && state.stopped(&k.namespace, &k.name).is_none()
            });
            tourne || !matches!(x.suite, Suite::Attend | Suite::Manque(_))
        });
        match servis.next() {
            Some((n, _)) => Err(rate(format!(
                "trop tard pour l'abandonner : `{n}` a déjà repris ici, l'ancien serveur ne doit plus revenir"
            ))),
            None => {
                drop(servis);
                drop(state);
                Ok(Some(a))
            }
        }
    }

    /// Rend à l'ancien serveur le droit d'écrire sur ses disques. Ce Ruche-ci n'a plus
    /// qu'à être réinstallé. Rend les disques qui restent à faire : relancer les réessaie.
    pub fn abandonner(&self) -> Result<Vec<String>, Echec> {
        let Some(mut a) = self.abandonnable()? else {
            Avancement::effacer(&self.local)?;
            return Ok(vec![]);
        };
        // D'abord : deux serveurs ne doivent jamais avoir ce droit ensemble.
        a.etape = Etape::Abandonnee;
        self.noter(&a)?;
        let (siens, mut rates) = {
            let state = self.state.read();
            (ses_depots(&state, &a.source), absents(&state, &a.source))
        };
        for d in siens {
            self.pas()?;
            let fait = match d.generation() {
                // Le numéro pris ici est celui d'avant, plus 1.
                Ok(Lue::Numero(n)) if n == a.generation => {
                    d.marquer(n - 1).map_err(|e| e.to_string())
                }
                Ok(Lue::Numero(n)) if n > a.generation => {
                    Err(format!("à la génération {n}, un autre serveur l'a repris"))
                }
                Ok(Lue::Numero(_) | Lue::Absente) => Ok(()),
                Ok(Lue::Illisible | Lue::Absurde) => Err(format!("`{GENERATION}` illisible")),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = fait {
                rates.push(format!("{} : {e}", d.chemin().display()));
            }
        }
        Ok(rates)
    }
}

/// Vrai si l'état de cette restauration est en place : il porte son numéro.
fn engagee(state: &Store, a: &Avancement) -> bool {
    a.etape != Etape::Etat || nombre(state.blob(MARQUE).unwrap_or_default()) == a.generation
}

/// Une restauration abandonnée a rendu les disques à l'ancien serveur.
pub(super) fn copies_permises(local: &Local) -> Result<(), Echec> {
    match Avancement::lire(local)? {
        Some(a) if a.etape == Etape::Abandonnee => Err(abandonnee(&a)),
        _ => Ok(()),
    }
}

/// Au démarrage du démon : l'état de l'ancien serveur, sans son identité ni ses jetons, ne
/// doit rien faire tourner.
pub fn demarrage(state: &StateNode, local: &Local) -> Result<(), String> {
    let a = Avancement::lire(local).map_err(|e| e.to_string())?;
    match a.filter(|a| a.etape == Etape::Etat && engagee(&state.read(), a)) {
        Some(a) => Err(format!(
            "la restauration de « {} » a été coupée : relancez `sudo ruche restaurer --machine`, ou ajoutez `--abandonner`",
            a.nom
        )),
        None => Ok(()),
    }
}

/// Début d'un numéro de copie.
fn court(copie: &str) -> &str {
    copie.get(..8).unwrap_or(copie)
}

/// Machine à laquelle ce service tient, d'après la copie ; `None` : `moi`, ou
/// aucune, et il vient sur le serveur neuf.
fn ailleurs(registre: Option<&Registre>, s: &ServiceSpec, moi: u64) -> Option<String> {
    let r = registre.filter(|_| !s.se_place())?;
    match r.place(s.node.as_ref()) {
        Some(i) if i == moi => None,
        Some(i) => r.numero(i).map(|m| m.nom.to_string()),
        None => s.node.as_ref().map(ToString::to_string),
    }
}

/// Services à remonter, d'après la copie : ceux de la machine `moi`. Les données des
/// autres sont dans les copies de leur machine.
pub(super) fn attendus(etat: &Snapshot, moi: u64) -> BTreeMap<String, Attendu> {
    let m = magasin(etat);
    let r = registre_de(&m);
    let siens = services(etat).filter(|s| ailleurs(r.as_ref(), s, moi).is_none());
    let tous = siens.map(|s| {
        // Copié pendant qu'un serveur se remontait : il attendait ses volumes.
        let par = m.stopped(&s.namespace, &s.name);
        let a = Attendu {
            relancer: par.is_none_or(|p| p == PAR),
            suite: Suite::Attend,
            copie: None,
        };
        (nom(s), a)
    });
    tous.collect()
}

/// L'état tel que le serveur neuf le prend : services arrêtés tant qu'ils n'ont pas leurs
/// volumes, et plus rien de ce que l'ancien avait en cours. `perdu` : les autres machines
/// du cluster le sont.
fn preparer(mut etat: Snapshot, a: &Avancement, moi: u64, perdu: bool) -> Snapshot {
    let g = a.generation.to_string().into_bytes();
    etat.poser(BLOB_GENERATION, Some(g.clone()));
    etat.poser(MARQUE, Some(g));
    let r = registre(&etat);
    let m = magasin(&etat);
    // Les volumes d'une machine perdue ne sont pas ici : changé de machine, le service
    // démarrerait vide. L'arrêt de quelqu'un reste le sien.
    let vide = |s: &ServiceSpec| {
        perdu
            && suite::a_garder(s)
            && ailleurs(r.as_ref(), s, moi).is_some()
            && m.stopped(&s.namespace, &s.name).is_none()
    };
    let arrets: Vec<Command> = services(&etat)
        .filter(|s| a.services.get(&nom(s)).is_some_and(|x| x.relancer) || vide(s))
        .map(|s| Command::stop(&s.namespace, &s.name, PAR))
        .collect();
    // Ceux d'une autre ne viennent pas ici, sans leurs données, avec sa place.
    if let Some(m) = registre(&etat).and_then(|r| r.numero(r.fondateur).cloned())
        && m.id != moi
    {
        etat.nommer_machine(&m.nom);
    }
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
        let f = super::service::Fiche::lire(state, d, s.machine);
        f.id.as_ref() == Some(&s.id) && f.machine == s.machine && f.numero == s.numero
    };
    disques(state).find(sien).cloned()
}
