//! `GET /v1/mesures` : ce que consomment la machine et ses services.
//!
//! Des compteurs bruts : le poste en tire les débits entre deux lectures.

use std::collections::BTreeMap;
use std::time::Duration;

use hyper::{Response, StatusCode};
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Kind, Object, ServiceSpec};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::server::{ApiContext, Body, coded, error, json_body, platform, verb_check};
use crate::services::cpu_promised_to;

/// Un disque en panne ne retient pas l'appelant plus longtemps.
const PATIENCE: Duration = Duration::from_secs(2);

/// La machine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MesureMachine {
    /// Nom.
    pub nom: String,
    /// Processeurs.
    pub coeurs: u32,
    /// Temps de processeur occupé, puis total, tous cœurs confondus.
    pub cpu: [u64; 2],
    /// Octets occupés, puis total.
    pub memoire: [u64; 2],
    /// Disque de Ruche : octets occupés, puis total.
    pub disque: Option<[u64; 2]>,
    /// Charge sur une minute.
    pub charge: f64,
    /// Problèmes vus par les contrôles réguliers : code et titre.
    pub soucis: Vec<(String, String)>,
}

/// Une instance, depuis son lancement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MesureInstance {
    /// Microsecondes de processeur.
    pub cpu_us: u64,
    /// Octets, cache relisible non compté.
    pub memoire: u64,
    /// Octets reçus.
    pub recu: u64,
    /// Octets envoyés.
    pub envoye: u64,
}

/// Un service sur ce nœud.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MesureService {
    /// Par instance.
    pub instances: BTreeMap<String, MesureInstance>,
    /// Volumes : octets occupés, puis taille promise. Absent : non mesurés.
    pub disque: Option<[u64; 2]>,
    /// Échecs suivis d'une relance, depuis 24 h.
    pub relances: u32,
}

/// Valeur absente d'une courbe : le service ne tournait pas.
pub const TROU: u32 = u32::MAX;

/// Un point par minute, du plus vieux au plus récent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Historique {
    /// Millièmes de cœur, mémoire en Kio, octets reçus puis envoyés par
    /// seconde ; [`TROU`] sans mesure.
    pub points: Vec<[u32; 4]>,
    /// Secondes entre deux points.
    pub pas: u32,
}

/// Services que l'appelant peut lire.
fn lisibles(ctx: &ApiContext, id: &Identity) -> Vec<ServiceSpec> {
    let state = ctx.state.read();
    let tous = state.list(Kind::Service, None).into_iter();
    tous.filter(|v| verb_check(id, Verb::Read, &v.value.key()).is_ok())
        .filter_map(|v| match &v.value {
            Object::Service(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) async fn read(ctx: &ApiContext, id: &Identity, query: &str) -> Response<Body> {
    let admin = authorize(id, Verb::Read, Kind::Policy, &platform()) == Decision::Allow;
    let specs = lisibles(ctx, id);
    let voulu = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("historique="));
    if let Some(cle) = voulu {
        let permis = match cle {
            "" => admin,
            c => specs
                .iter()
                .any(|s| format!("{}/{}", s.namespace, s.name) == c),
        };
        if !permis {
            return coded(
                StatusCode::NOT_FOUND,
                "R1301",
                "ce service n'existe pas, ou vous n'y avez pas droit",
                Some("services déclarés : `ruche get service`"),
            );
        }
        return json_body(
            StatusCode::OK,
            json!(ctx.operator.historique(cle).unwrap_or_default()),
        );
    }
    let vues = ctx.operator.services().unwrap_or_default();
    let limite = |s| (cpu_promised_to(s), ruche_state::quota::memoire(s));
    let limites: Vec<_> = specs.iter().map(limite).collect();
    let noms: Vec<_> = specs
        .iter()
        .map(|s| (s.namespace.clone(), s.name.clone()))
        .collect();
    let op = ctx.operator.clone();
    let lecture = tokio::task::spawn_blocking(move || {
        let services: Vec<_> = specs.iter().map(|s| op.mesures(s)).collect();
        (admin.then(|| op.machine()).flatten(), services)
    });
    let Ok(Ok((machine, mesures))) = tokio::time::timeout(PATIENCE, lecture).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "les mesures ne se lisent pas : un disque ne répond peut-être plus",
            Some("`sudo ruche doctor`"),
        );
    };
    // Le coffre lit l'état : l'interroger avant de tenir la lecture.
    let verrouille = ctx.sealer.is_locked();
    let state = ctx.state.read();
    let services: Vec<_> = noms
        .iter()
        .zip(limites)
        .zip(mesures)
        .map(|(((ns, nom), (cpu, memoire)), m)| {
            let vue = vues.get(&format!("{ns}/{nom}"));
            json!({
                "namespace": ns,
                "nom": nom,
                "pretes": vue.map_or(0, |v| v.ready),
                "attend": vue.is_some_and(|v| v.message.is_some()),
                "arrete": state.stopped(ns, nom).is_some(),
                "cpu_max": cpu,
                "memoire_max": memoire,
                "mesure": m,
            })
        })
        .collect();
    let a = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    json_body(
        StatusCode::OK,
        json!({
            "a_ms": a.as_millis() as u64,
            "verrouille": verrouille,
            "machine": machine,
            "services": services,
        }),
    )
}
