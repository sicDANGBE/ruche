//! Ce qu'il faut pour remonter cette machine ailleurs : son état, ses clés, son
//! identité et les images faites ici.
//!
//! Un seul flux, dans une copie au nom de [`MACHINE`] :
//!
//! ```text
//! une ligne de JSON    Entete : la machine, hors de l'état
//! une ligne de JSON    l'état (`Snapshot::exporter`)
//! un tar               les images (`ImageStore::exporter`)
//! ```
//!
//! Pour la remonter : [`relire`], [`Relue::rouvrir`], `StateNode::installer` (numéro
//! et forme de l'en-tête), `Local::relever_epoques`, `Alloc::save`, [`Relue::images`].
//!
//! Avec restic seul : `dump latest /export | head -n 1`, ou `| tail -n +3 | tar t`.
//!
//! La clé maître n'y est jamais. Pour tout rouvrir : 2 parts et le `ruche.cle` du
//! dépôt la redonnent, elle ouvre la clé de copie, qui ouvre les clés de projet.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use data_encoding::BASE64;
use ruche_api::FileTrail;
use ruche_audit::{AuditEntry, Fin, Outcome};
use ruche_config::{Object, ObjectKey};
use ruche_image::{ImageError, ImageStore, Reprises};
use ruche_lien::Identite;
use ruche_reconcile::service_prefix;
use ruche_secrets::{MasterKey, WrappedKey};
use ruche_state::{Forme, Local, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::Echec;
use crate::alloc::Alloc;
use crate::keyring::{self, Keyring};

/// Nom de ces copies, à la place de `projet/service`.
pub const MACHINE: &str = "ruche/machine";
/// Format de l'en-tête, et le plus récent lu.
const VERSION: u32 = 1;
/// Plus longue ligne, écrite ou lue.
const LIGNE: u64 = 256 << 20;

/// Options de `ruche server` : elles vivent dans l'unité systemd, pas dans l'état.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reglages {
    /// `--https`
    pub https: String,
    /// `--http`
    pub http: String,
    /// `--miroir`
    pub miroirs: Vec<String>,
    /// `--acme-annuaire`
    pub acme_annuaire: String,
    /// `--acme-contact`
    pub acme_contact: Option<String>,
    /// Contenu du fichier de `--acme-racine`.
    pub acme_racine: Option<String>,
    /// `--cgroup`
    pub cgroup: String,
    /// `--admin`
    pub admin: String,
}

/// Première ligne.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entete {
    version: u32,
    /// Version de Ruche.
    pub ruche: String,
    /// Numéro de la machine, celui de son dépôt.
    pub machine: u64,
    /// Seule, ou dans un cluster : l'état contient alors ses autres machines.
    pub forme: Forme,
    /// Son nom.
    pub nom: String,
    /// Son processeur, comme `std::env::consts::ARCH`.
    pub architecture: String,
    /// Clé d'identité (`noeud.cle`), en base64 ; absente si elle n'a jamais servi.
    identite: Option<String>,
    /// Plages d'uid et adresses des projets.
    alloc: Option<Value>,
    /// Jetons d'isolement des volumes : ceux du serveur neuf doivent les dépasser.
    pub epoques: BTreeMap<String, u64>,
    /// Options du démon.
    pub reglages: Reglages,
    /// Fin du journal d'audit ; absente s'il était vide ou altéré.
    pub audit: Option<Fin>,
    /// Images qui suivent l'état.
    pub images: BTreeSet<String>,
}

impl std::fmt::Debug for Entete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entete")
            .field("machine", &self.machine)
            .field("nom", &self.nom)
            .field("forme", &self.forme)
            .finish_non_exhaustive()
    }
}

/// Ce que la machine garde hors de l'état.
#[derive(Debug)]
pub struct Ici {
    /// Dossier de données.
    pub data: PathBuf,
    /// État propre à la machine.
    pub local: Arc<Local>,
    /// Images.
    pub images: ImageStore,
    /// Journal d'audit.
    pub audit: Arc<FileTrail>,
    /// Options du démon ; `acme_racine` y est vide.
    pub reglages: Reglages,
    /// Fichier de `--acme-racine`.
    pub acme_racine: Option<PathBuf>,
}

/// La machine qui se copie, et où.
#[derive(Debug, Clone)]
pub struct Moi {
    /// Son numéro.
    pub machine: u64,
    /// Son nom.
    pub nom: String,
    /// Seule ou en cluster.
    pub forme: Forme,
    /// Services qui tournent sur une autre machine, et laquelle.
    pub autres: BTreeMap<ObjectKey, String>,
    /// Numéro du dépôt.
    pub depot: u64,
}

/// De quoi écrire une copie de la machine.
pub struct Paquet {
    entete: Zeroizing<Vec<u8>>,
    etat: Vec<u8>,
    images: BTreeSet<String>,
    magasin: ImageStore,
    /// Ce qui n'y est pas et devrait y être.
    pub alertes: Vec<String>,
    /// Bon à savoir : la copie n'en vaut pas moins.
    pub infos: Vec<String>,
}

fn rate(e: impl std::fmt::Display) -> Echec {
    Echec::new("R1723", format!("état de Ruche : {e}"))
}

impl Ici {
    /// Rassemble la copie.
    pub fn preparer(&self, ring: &Keyring, moi: Moi) -> Result<Paquet, Echec> {
        let (etat, mut alertes) = ring.pour_copie(moi.machine, moi.depot).map_err(rate)?;
        let octets = etat.exporter();
        // Une copie que rien ne relirait ne vaut pas mieux que pas de copie.
        match Snapshot::importer(&octets) {
            Ok(lu) if lu == etat => {}
            Ok(_) => return Err(rate("il ne se relit pas à l'identique")),
            Err(e) => return Err(rate(e)),
        }
        let mut infos = Vec::new();
        // Par machine ; `None` : celle-ci.
        let mut services: BTreeMap<Option<&String>, BTreeMap<_, _>> = BTreeMap::new();
        for o in etat.objets() {
            if let Object::Service(s) = o {
                let siens = services.entry(moi.autres.get(&o.key())).or_default();
                let service = service_prefix(&s.namespace, &s.name);
                // Mêmes noms que dans les versions gardées : voir `launch_added`.
                for (nom, c) in &s.containers {
                    siens.insert(format!("{service}/{nom}"), c.image.clone());
                }
                siens.insert(service, s.image.clone());
            }
        }
        let mut images = BTreeSet::new();
        for (machine, siens) in services {
            let l = self.images.locales(&siens).map_err(rate)?;
            images.extend(l.presentes);
            match machine {
                None => alertes.extend(l.absentes.into_iter().map(|i| {
                    format!("image `{i}` déclarée mais absente d'ici : elle n'est pas copiée")
                })),
                Some(_) if l.absentes.is_empty() => {}
                Some(m) => infos.push(format!(
                    "images `local/…` pas copiées : leurs services sont sur « {m} » ; copiez aussi l'état depuis cette machine ({})",
                    l.absentes.join(", ")
                )),
            }
        }
        let audit = self.audit.fin().unwrap_or_else(|e| {
            alertes.push(format!("fin de l'audit non copiée : {e}"));
            None
        });
        let mut reglages = self.reglages.clone();
        if let Some(p) = &self.acme_racine {
            match std::fs::read_to_string(p) {
                Ok(pem) => reglages.acme_racine = Some(pem),
                Err(e) => alertes.push(format!("{} non copié : {e}", p.display())),
            }
        }
        let identite = Identite::exporter(&self.data).map_err(rate)?;
        // Abîmées, les attributions ne serviraient pas ailleurs ; le reste, si.
        let alloc = Alloc::load(&self.local).map_err(|e| e.to_string());
        let alloc = alloc.and_then(|a| {
            let v = (a != Alloc::default()).then(|| json!(a));
            match v.as_ref().map(Alloc::relire) {
                Some(Err(e)) => Err(e.to_string()),
                _ => Ok(v),
            }
        });
        let alloc = alloc.unwrap_or_else(|e| {
            alertes.push(format!(
                "attributions d'adresses et d'uid incohérentes, pas copiées : un serveur remonté en refera ({e})"
            ));
            None
        });
        let entete = Entete {
            version: VERSION,
            ruche: env!("CARGO_PKG_VERSION").into(),
            machine: moi.machine,
            forme: moi.forme,
            nom: moi.nom,
            architecture: std::env::consts::ARCH.into(),
            identite: identite.map(|i| BASE64.encode(&i)),
            alloc,
            epoques: self.local.epoques().map_err(rate)?,
            reglages,
            audit,
            images: images.clone(),
        };
        let entete = serde_json::to_vec(&entete).expect("sérialisation sans échec");
        for l in [&entete, &octets] {
            if l.len() as u64 >= LIGNE {
                return Err(rate(format!("{} octets, c'est trop", l.len())));
            }
        }
        Ok(Paquet {
            entete: entete.into(),
            etat: octets,
            images,
            magasin: self.images.clone(),
            alertes,
            infos,
        })
    }
}

impl Paquet {
    /// Écrit la copie, et rend ce qui n'allait pas dans les images. Après une
    /// erreur, ce qui est déjà écrit ne vaut rien.
    pub fn ecrire(self, mut vers: impl Write) -> Result<Vec<String>, String> {
        for l in [&self.entete[..], &self.etat] {
            let r = vers.write_all(l).and_then(|()| vers.write_all(b"\n"));
            r.map_err(|e| e.to_string())?;
        }
        let r = self.magasin.exporter(&self.images, vers);
        r.map_err(|e| e.to_string())
    }
}

/// Copie d'une machine qui ne se relit pas.
#[derive(Debug)]
pub enum CopieError {
    /// Abîmée, incomplète, ou d'autre chose.
    Illisible(String),
    /// Faite par une version plus récente.
    Version(u32),
}

impl std::fmt::Display for CopieError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CopieError::Illisible(e) => {
                write!(
                    f,
                    "copie de la machine illisible : {e} ; rien n'a été repris"
                )
            }
            CopieError::Version(v) => write!(
                f,
                "copie de la machine au format {v}, plus récent que ce Ruche : prenez la dernière version ; rien n'a été repris"
            ),
        }
    }
}

/// Copie d'une machine, relue et vérifiée. L'état est encore sous la clé de
/// copie.
#[derive(Debug)]
pub struct Relue<R> {
    /// La machine, hors de l'état.
    pub entete: Entete,
    /// Clé d'identité.
    pub identite: Option<Zeroizing<Vec<u8>>>,
    /// Plages d'uid et adresses.
    pub alloc: Option<Alloc>,
    etat: Snapshot,
    images: R,
}

fn illisible(e: impl std::fmt::Display) -> CopieError {
    CopieError::Illisible(e.to_string())
}

fn ligne(de: &mut impl BufRead) -> Result<Zeroizing<Vec<u8>>, CopieError> {
    let mut l = Zeroizing::new(Vec::new());
    de.take(LIGNE)
        .read_until(b'\n', &mut l)
        .map_err(illisible)?;
    match l.pop() {
        Some(b'\n') => Ok(l),
        _ => Err(illisible("elle s'arrête trop tôt")),
    }
}

/// Relit une copie jusqu'à ses images, sans rien écrire.
pub fn relire<R: Read>(de: R) -> Result<Relue<BufReader<R>>, CopieError> {
    /// Lue d'abord, seule : le reste d'un format futur a le droit d'être autre.
    #[derive(Deserialize)]
    struct Format {
        version: u32,
    }
    let mut de = BufReader::new(de);
    let premiere = ligne(&mut de)?;
    let f: Format = serde_json::from_slice(&premiere).map_err(illisible)?;
    if f.version > VERSION {
        return Err(CopieError::Version(f.version));
    }
    let entete: Entete = serde_json::from_slice(&premiere).map_err(illisible)?;
    if entete.version != VERSION || entete.machine == 0 {
        return Err(illisible("en-tête impossible"));
    }
    if entete.audit.as_ref().is_some_and(|a| !a.verifier()) {
        return Err(illisible("la fin de l'audit ne se suit pas"));
    }
    let identite = match &entete.identite {
        None => None,
        Some(i) => {
            let i = BASE64.decode(i.as_bytes()).map(Zeroizing::new);
            let i = i.ok().filter(|i| Identite::exportee(i).is_some());
            Some(i.ok_or_else(|| illisible("clé d'identité abîmée"))?)
        }
    };
    let alloc = entete.alloc.as_ref().map(Alloc::relire);
    let alloc = alloc.transpose().map_err(illisible)?;
    let etat = Snapshot::importer(&ligne(&mut de)?).map_err(illisible)?;
    Ok(Relue {
        entete,
        identite,
        alloc,
        etat,
        images: de,
    })
}

impl<R> Relue<R> {
    /// L'état, pour montrer ce que contient la copie.
    pub fn etat(&self) -> &Snapshot {
        &self.etat
    }

    /// L'état à donner au serveur neuf : ses clés sont remises sous `maitre`, et il
    /// ne se croit plus au bout de l'ancien journal d'audit, que
    /// [`Relue::suite_audit`] raconte. `cle` vient du `ruche.cle` du dépôt.
    pub fn rouvrir(&self, maitre: &MasterKey, cle: &WrappedKey) -> Result<Snapshot, CopieError> {
        let n = self.entete.machine;
        let etat = keyring::depuis_copie(self.etat.clone(), n, maitre, cle);
        let mut etat = etat.map_err(illisible)?;
        etat.oublier_audit(n);
        Ok(etat)
    }

    /// Première entrée du nouveau journal d'audit. Il ne continue pas la chaîne
    /// d'avant : il dit où elle s'est arrêtée, d'après la copie.
    pub fn suite_audit(&self) -> AuditEntry {
        let a = self.entete.audit.as_ref();
        AuditEntry {
            at: SystemTime::now(),
            actor: "ruche".into(),
            action: "audit-coupe".into(),
            target: "plateforme".into(),
            outcome: Outcome::Ok,
            details: Some(json!({
                "raison": "serveur remonté d'une copie : le journal d'avant n'a pas suivi",
                "machine": self.entete.nom,
                "derniere": a.map(|a| a.numero),
                "hachage": a.map(|a| &a.hachage),
                "lignes_gardees": a.map_or(0, |a| a.lignes.len()),
            })),
        }
    }

    /// Sans les images : ce qu'il faut pour montrer la copie et rouvrir l'état.
    pub fn sans_images(self) -> Relue<()> {
        Relue {
            entete: self.entete,
            identite: self.identite,
            alloc: self.alloc,
            etat: self.etat,
            images: (),
        }
    }
}

impl<R: Read> Relue<R> {
    /// Remet les images dans `magasin`, et dit lesquelles sont incomplètes ou
    /// refusées. Pour les premières : [`ruche_image::completer`].
    pub fn images(self, magasin: &ImageStore) -> Result<Reprises, ImageError> {
        magasin.importer(self.images, &self.entete.images)
    }
}
