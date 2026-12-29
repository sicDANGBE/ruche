//! Machines du cluster : carte, inscrire, rejoindre, lister, exclure.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::{AuditError, Outcome};
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use ruche_core::{EtatTache, Name, NamespacePath};
use ruche_state::{Command, StateError, VolumeKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::{Verifie, unavailable};
use crate::client::Tuyau;
use crate::server::{
    ApiContext, Body, coded, commit, error, json_body, note, platform, read_json, shares,
};
use crate::services::{Journal, ServiceView};

/// Refus d'une opération sur le cluster.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("error[{code}]: {message}")]
pub struct NoeudError {
    /// Code `R15xx`.
    pub code: &'static str,
    /// Ce qui s'est passé.
    pub message: String,
    /// Quoi faire.
    pub aide: String,
}

impl NoeudError {
    /// Refus, avec le remède.
    pub fn new(code: &'static str, message: impl Into<String>, aide: impl Into<String>) -> Self {
        NoeudError {
            code,
            message: message.into(),
            aide: aide.into(),
        }
    }
}

/// Version de Ruche ici, et dernière mise à jour lancée d'ailleurs.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Version {
    /// Celle qui tourne.
    pub ici: String,
    /// Celle qui était demandée.
    pub version: Option<String>,
    /// `en_cours`, `faite` ou `echec`.
    pub etat: Option<&'static str>,
    /// Pourquoi elle a échoué ; l'ancienne version est alors remise.
    pub raison: Option<String>,
    /// Ce dont elle attend la fin avant de s'installer : `copie` ou `restauration`.
    pub attend: Option<&'static str>,
}

/// Dernière version publiée.
#[derive(Debug, Clone, Serialize)]
pub struct Publiee {
    /// Celle qui tourne ici.
    pub ici: String,
    /// La dernière.
    pub publiee: String,
    /// Vrai s'il y a de quoi se mettre à jour.
    pub plus_recente: bool,
}

/// Carte d'une machine : publique, sans secret.
#[derive(Debug, Clone, Serialize)]
pub struct CarteVue {
    /// Texte à recopier.
    pub carte: String,
    /// Forme courte de la clé, à comparer à l'œil.
    pub empreinte: String,
    /// Où la machine se dit joignable.
    pub adresses: Vec<String>,
}

/// Une machine à inscrire.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inscription {
    /// Son nom dans le cluster.
    pub nom: String,
    /// Sa carte, donnée par `ruche node carte`.
    pub carte: String,
    /// Ne pourra ni ouvrir les secrets ni donner d'ordres.
    #[serde(default)]
    pub temoin: bool,
    /// Exposée sur Internet ou cachée ; absent : inchangé.
    #[serde(default)]
    pub entree: Option<Exposition>,
    /// Ruche peut y placer des services de lui-même ; absent : inchangé.
    #[serde(default)]
    pub auto: Option<bool>,
}

/// Ce qu'une machine reçoit d'Internet.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exposition {
    /// Faux : cachée, elle ne sert que son réseau privé et les autres machines.
    pub exposee: bool,
    /// Répartiteurs de charge devant elle, qui donnent l'adresse du visiteur
    /// (protocole PROXY, version 2).
    #[serde(default)]
    pub repartiteurs: Vec<IpAddr>,
}

impl Exposition {
    /// Répartiteurs, ou `None` pour une machine cachée ; refuse un répartiteur
    /// devant une machine cachée.
    pub fn entree(&self) -> Result<Option<Vec<IpAddr>>, NoeudError> {
        if !self.exposee && !self.repartiteurs.is_empty() {
            return Err(NoeudError::new(
                "R1530",
                "un répartiteur ne peut pas mener à une machine cachée",
                "exposez-la : `ruche node entree <nom> oui --repartiteur <adresse>`",
            ));
        }
        Ok(self.exposee.then(|| self.repartiteurs.clone()))
    }
}

/// Machines à inscrire, toutes ou aucune.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inscriptions {
    /// Machines.
    pub machines: Vec<Inscription>,
    /// La liste dit tout : une machine inscrite qui n'y est pas est en trop.
    #[serde(default)]
    pub complete: bool,
    /// Retire celles en trop, et remplace celles dont la clé a changé.
    #[serde(default)]
    pub retirer: bool,
    /// Où joindre cette machine-ci ; vide : inchangé ou deviné.
    #[serde(default)]
    pub adresses: Vec<String>,
}

/// Ce qu'une inscription a changé : des noms de machines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Bilan {
    /// Nouvelles.
    pub ajoutees: Vec<String>,
    /// Même nom, nouvelle clé.
    pub remplacees: Vec<String>,
    /// Nouvelles adresses.
    pub changees: Vec<String>,
    /// Exposées ou cachées autrement.
    pub entrees: Vec<String>,
    /// Ouvertes ou fermées au placement.
    pub autos: Vec<String>,
    /// Déjà comme demandé.
    pub inchangees: Vec<String>,
    /// Retirées.
    pub retirees: Vec<String>,
    /// Absentes de la liste, mais gardées.
    pub en_trop: Vec<String>,
    /// Services laissés à l'arrêt : leurs données sont restées sur la machine
    /// retirée ou remplacée.
    pub arretes: Vec<String>,
    /// Services qui ne tournent plus nulle part : leur machine n'est plus là.
    pub absents: Vec<String>,
}

/// Demande d'arrivée acceptée ici.
#[derive(Debug, Clone, Serialize)]
pub struct Arrivee {
    /// Nom de cette machine ; absent tant que l'autre ne l'a pas inscrite.
    pub nom: Option<String>,
    /// Nom de l'autre.
    pub par: Option<String>,
    /// Empreinte de l'autre, seule acceptée.
    pub empreinte: String,
    /// Carte de cette machine, à inscrire sur l'autre.
    pub carte: String,
    /// Ses services ont rejoint le cluster.
    pub rattachee: Option<Rattachee>,
    /// Pourquoi ses services n'y sont pas encore.
    pub souci: Option<String>,
    /// Ce qui empêche ses services d'y entrer : elle continue seule.
    pub conflits: Vec<Conflit>,
}

/// Une raison de ne pas prendre les services d'une machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflit {
    /// Ce qui ne va pas.
    pub quoi: String,
    /// Quoi faire.
    pub remede: String,
}

/// Ce qu'une machine a apporté au cluster.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Rattachee {
    /// Services repris, toujours sur elle.
    pub services: Vec<String>,
    /// Ce qui n'est pas repris : le cluster a les siens.
    pub laisses: Vec<String>,
    /// Où est gardé son état d'avant.
    pub ancien: String,
}

/// Machine retirée du cluster.
#[derive(Debug, Clone, Serialize)]
pub struct Exclusion {
    /// C'est celle qui répond : elle est seule à nouveau.
    pub ici: bool,
    /// L'autre bout l'a su aussitôt.
    pub prevenue: bool,
    /// Services laissés à l'arrêt : leurs données sont restées sur elle.
    pub arretes: Vec<String>,
    /// Services qui ne tournent plus nulle part : leur machine n'est plus là.
    pub absents: Vec<String>,
    /// Secrets et certificats qu'elle a reçus pour ses services.
    pub recus: Vec<String>,
    /// Elle pouvait ouvrir tous les secrets.
    pub confiance: bool,
}

/// Ce qu'une machine fait tourner, dit aux autres.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtatMachine {
    /// État par `namespace/nom` ; `None` : elle ne lance aucun conteneur.
    pub services: Option<BTreeMap<String, ServiceView>>,
    /// Révision de sa copie de l'état.
    #[serde(default)]
    pub revision: Option<u64>,
    /// Ses tâches, par `namespace/nom`.
    #[serde(default)]
    pub taches: BTreeMap<String, EtatTache>,
    /// Sa mémoire, en octets.
    pub memoire: Option<u64>,
    /// Ses processeurs.
    #[serde(default)]
    pub processeurs: Option<u32>,
    /// Leur sorte : `x86_64`, `aarch64`.
    #[serde(default)]
    pub sorte: String,
    /// Taille du disque de ses volumes, en octets.
    #[serde(default)]
    pub disque: Option<u64>,
    /// Volumes de son disque que l'état ignore, `ns/service/volume`, et leur place.
    #[serde(default)]
    pub restes: BTreeMap<String, u64>,
    /// Place prise par chacun de ses volumes, si son disque la compte.
    #[serde(default)]
    pub places: BTreeMap<String, u64>,
    /// Ses sites mal protégés par le DNS.
    #[serde(default)]
    pub caa: BTreeMap<String, CaaVu>,
}

/// Le DNS d'un site laisse une entrée piratée le faire certifier, ou empêche
/// Ruche de le faire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaaVu {
    /// Enregistrement à mettre.
    pub ligne: String,
    /// Il y en a déjà, à remplacer.
    pub remplace: bool,
    /// Ceux qui y sont refusent Ruche : le certificat ne sera pas renouvelé.
    pub bloque: bool,
}

/// État d'une machine, tel qu'il a été reçu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EtatRecu {
    /// Ce qu'elle fait tourner.
    pub etat: EtatMachine,
    /// Secondes depuis la réponse, si elle n'en donne plus.
    pub il_y_a: Option<u64>,
}

/// Cette machine n'a pas de maître : ses services continuent, le reste attend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sauvegarde {
    /// Depuis combien de secondes.
    pub depuis: u64,
    /// Machines qu'elle ne joint pas.
    pub absentes: Vec<String>,
}

/// Cluster refait à partir d'une seule machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sauvetage {
    /// Machines qui n'en font plus partie.
    pub retirees: Vec<String>,
    /// Services laissés à l'arrêt : leurs données sont restées ailleurs.
    pub arretes: Vec<String>,
    /// Services qui ne tournent plus nulle part : leur machine n'est plus là.
    pub absents: Vec<String>,
}

/// Une machine, vue d'ici.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoeudVu {
    /// Nom.
    pub nom: String,
    /// Rôle choisi : `maitre`, `second` ou `temoin`.
    pub role: &'static str,
    /// Maître en ce moment ; un autre que le maître choisi assure l'intérim.
    pub maitre: bool,
    /// Copie de l'état : `vote`, `copie` (sans voix) ou `attente`.
    pub copie: &'static str,
    /// Pourquoi sa copie manque, ou ne va pas.
    pub souci: Option<String>,
    /// Celle qui répond.
    pub ici: bool,
    /// Forme courte de sa clé.
    pub empreinte: String,
    /// Sa carte, pour l'administrer à travers le cluster.
    pub carte: String,
    /// Reliée en ce moment.
    pub presente: bool,
    /// Secondes depuis le dernier signe de vie ; absent : jamais vue depuis
    /// le démarrage.
    pub vue_il_y_a: Option<u64>,
    /// Aller-retour, en millisecondes.
    pub aller_retour_ms: Option<u64>,
    /// Version de Ruche.
    pub version: Option<String>,
    /// Pourquoi elle refuse le lien.
    pub refus: Option<String>,
    /// Ce que le maître prévoit pour la mettre à jour, ou ce qui l'arrête.
    pub maj: Option<String>,
    /// Adresses connues.
    pub adresses: Vec<String>,
    /// Exposée sur Internet.
    pub entree: bool,
    /// Répartiteurs de charge devant elle.
    pub repartiteurs: Vec<IpAddr>,
    /// Ruche peut y placer des services de lui-même.
    pub auto: bool,
}

/// Ce qu'on demande aux autres machines sur leur santé.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DemandeSante {
    /// Le bilan de `ruche doctor`.
    Doctor,
    /// CPU, mémoire et problèmes en cours.
    Mesure,
    /// Joindre ces sites, comme un visiteur.
    Sites(Vec<SiteAttendu>),
}

/// Site à joindre d'ailleurs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteAttendu {
    /// Son nom.
    pub hote: String,
    /// SHA-256 du certificat servi, en hexadécimal ; `None` : aucun encore.
    pub empreinte: Option<String>,
}

/// Réponse d'une autre machine. Son contenu n'a pas été vérifié.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SanteRecue {
    /// La machine.
    pub nom: String,
    /// Elle a une adresse publique : elle voit les sites comme un visiteur.
    pub dehors: bool,
    /// Ce qu'elle a dit.
    pub reponse: Option<Value>,
    /// Pourquoi elle n'a rien dit.
    pub erreur: Option<String>,
}

/// Le cluster, vu par l'API.
pub trait Noeuds: Send + Sync {
    /// Carte de cette machine ; des adresses données sont retenues.
    fn carte(&self, adresses: Vec<String>) -> BoxFuture<'_, Result<CarteVue, NoeudError>>;
    /// Inscrit des machines.
    fn inscrire(&self, d: Inscriptions) -> BoxFuture<'_, Result<Bilan, NoeudError>>;
    /// Attend d'être inscrite par la machine de cette carte.
    fn rejoindre(
        &self,
        carte: String,
        adresses: Vec<String>,
    ) -> BoxFuture<'_, Result<Arrivee, NoeudError>>;
    /// Renonce à une arrivée en attente.
    fn annuler(&self) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Empreinte de la machine attendue, s'il y a une arrivée en attente.
    fn attendue(&self) -> Option<String>;
    /// Retire une machine.
    fn evincer(&self, nom: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>>;
    /// Change le port où une machine reçoit les autres.
    fn port(&self, nom: String, port: u16) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Expose une machine sur Internet, ou la cache.
    fn entree(&self, nom: String, e: Exposition) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Laisse Ruche placer des services sur une machine, ou non.
    fn auto(&self, nom: String, oui: bool) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Change l'ordre de reprise : le premier nom est le maître.
    fn ordre(&self, noms: Vec<String>) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Change le rôle d'une machine.
    fn role(&self, nom: String, temoin: bool) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Machines, dans l'ordre de reprise ; vide si celle-ci est seule.
    fn lister(&self) -> Vec<NoeudVu>;
    /// Demande à une autre machine des instances neuves d'un de ses services.
    fn relancer<'a>(
        &'a self,
        machine: &'a str,
        ns: &'a NamespacePath,
        name: &'a Name,
        par: &'a str,
    ) -> BoxFuture<'a, Result<(), NoeudError>>;
    /// Demande à une autre machine le journal d'un de ses services.
    fn journal<'a>(
        &'a self,
        machine: &'a str,
        ns: &'a NamespacePath,
        name: &'a Name,
        requete: &'a str,
    ) -> BoxFuture<'a, Result<Journal, NoeudError>>;
    /// Vérifie ici le journal d'audit d'une autre machine.
    fn auditer<'a>(
        &'a self,
        machine: &'a str,
    ) -> BoxFuture<'a, Result<Result<Verifie, AuditError>, NoeudError>>;
    /// Sites mal protégés par le DNS, sur les machines dont l'état est connu.
    fn caa(&self) -> BTreeMap<String, CaaVu>;
    /// Mode sauvegarde ; `None` : tout va bien, ou cette machine est seule.
    fn sauvegarde(&self) -> Option<Sauvegarde>;
    /// En sauvegarde : retient ici un ordre de [`Command::stop`] ou
    /// [`Command::start`], à donner aux autres à leur retour.
    fn retenir(&self, ordre: &Command) -> Result<(), String>;
    /// Suspend ou reprend les mises à jour ordonnées par le maître.
    fn maj(&self, suspendre: bool) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Où en est la mise à jour de cette machine.
    fn version(&self) -> Version;
    /// Dernière version publiée.
    fn publiee(&self) -> BoxFuture<'_, Result<Publiee, NoeudError>>;
    /// Met cette machine à jour, une fois la signature vérifiée. Rend la main
    /// avant le téléchargement : le démon va redémarrer.
    fn mettre_a_jour(&self, vers: String) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Refait le cluster à partir de cette seule machine.
    fn sauver(&self) -> BoxFuture<'_, Result<Sauvetage, NoeudError>>;
    /// Ouvre un tuyau vers le port d'administration d'une autre machine.
    fn passage<'a>(&'a self, machine: &'a str)
    -> BoxFuture<'a, Result<Box<dyn Tuyau>, NoeudError>>;
    /// Nom de cette machine, et ce message signé avec sa clé.
    fn signer(&self, message: &[u8]) -> Result<(String, Vec<u8>), NoeudError>;
    /// Vrai si la machine de confiance `par` a signé ce message.
    fn signe(&self, par: &str, message: &[u8], signature: &[u8]) -> bool;
    /// Nom de cette machine dans le cluster ; `None` si elle est seule.
    fn nom(&self) -> Option<String>;
    /// Ce que fait tourner chaque machine connue, par nom. Un témoin n'y voit
    /// que lui ; vide hors d'un cluster.
    fn etats(&self) -> BoxFuture<'_, BTreeMap<String, EtatRecu>> {
        Box::pin(async { BTreeMap::new() })
    }
    /// Demande leur santé à toutes les autres machines, en même temps.
    fn sante(&self, _d: DemandeSante) -> BoxFuture<'_, Vec<SanteRecue>> {
        Box::pin(async { Vec::new() })
    }
    /// Mémoire d'une machine, si elle l'a déjà dite.
    fn memoire(&self, _nom: &str) -> Option<u64> {
        None
    }
    /// Ce que chaque machine peut recevoir ; vide hors d'un cluster.
    fn offres(&self) -> Vec<crate::Offre> {
        vec![]
    }
    /// Taille du disque des volumes d'une machine, si elle l'a déjà dite.
    fn disque(&self, _nom: &str) -> Option<u64> {
        None
    }
    /// Place des volumes d'une machine, d'après son dernier état.
    fn places(&self, _nom: &str) -> BTreeMap<String, u64> {
        BTreeMap::new()
    }
    /// Demande à une autre machine d'effacer un volume laissé sur son disque,
    /// une fois qu'elle a reçu l'état jusqu'à `revision`.
    fn effacer<'a>(
        &'a self,
        _machine: &'a str,
        _volume: &'a VolumeKey,
        _revision: u64,
        _par: &'a str,
    ) -> BoxFuture<'a, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
}

/// Serveur sans cluster (tests).
#[derive(Debug, Clone, Copy)]
pub struct SansNoeuds;

impl Noeuds for SansNoeuds {
    fn carte(&self, _: Vec<String>) -> BoxFuture<'_, Result<CarteVue, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn inscrire(&self, _: Inscriptions) -> BoxFuture<'_, Result<Bilan, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn rejoindre(&self, _: String, _: Vec<String>) -> BoxFuture<'_, Result<Arrivee, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn annuler(&self) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn attendue(&self) -> Option<String> {
        None
    }
    fn evincer(&self, _: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn port(&self, _: String, _: u16) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn entree(&self, _: String, _: Exposition) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn auto(&self, _: String, _: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn ordre(&self, _: Vec<String>) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn role(&self, _: String, _: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn lister(&self) -> Vec<NoeudVu> {
        Vec::new()
    }
    fn relancer<'a>(
        &'a self,
        _: &'a str,
        _: &'a NamespacePath,
        _: &'a Name,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn journal<'a>(
        &'a self,
        _: &'a str,
        _: &'a NamespacePath,
        _: &'a Name,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Journal, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn auditer<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Result<Verifie, AuditError>, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn caa(&self) -> BTreeMap<String, CaaVu> {
        BTreeMap::new()
    }
    fn sauvegarde(&self) -> Option<Sauvegarde> {
        None
    }
    fn retenir(&self, _: &Command) -> Result<(), String> {
        Err(absent().to_string())
    }
    fn maj(&self, _: bool) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn version(&self) -> Version {
        Version::default()
    }
    fn publiee(&self) -> BoxFuture<'_, Result<Publiee, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn mettre_a_jour(&self, _: String) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn sauver(&self) -> BoxFuture<'_, Result<Sauvetage, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn passage<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Box<dyn Tuyau>, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn signer(&self, _: &[u8]) -> Result<(String, Vec<u8>), NoeudError> {
        Err(absent())
    }
    fn signe(&self, _: &str, _: &[u8], _: &[u8]) -> bool {
        false
    }
    fn nom(&self) -> Option<String> {
        None
    }
}

fn absent() -> NoeudError {
    NoeudError::new("R1500", "ce serveur ne gère pas de cluster", "")
}

pub(crate) fn refus(e: &NoeudError) -> Response<Body> {
    coded(StatusCode::CONFLICT, e.code, &*e.message, Some(&e.aide))
}

/// L'état n'a pas pris une écriture.
pub(crate) fn ecriture_refusee(e: &StateError) -> Response<Body> {
    use StatusCode as S;
    let (status, code, aide) = match e {
        StateError::SansMajorite => (
            S::SERVICE_UNAVAILABLE,
            "R1520",
            "les services continuent ; réessayez quand une autre machine est revenue : `ruche node`",
        ),
        StateError::ResultatInconnu => (
            S::SERVICE_UNAVAILABLE,
            "R1521",
            "regardez si le changement est là avant de le refaire : `ruche get`",
        ),
        StateError::Temoin => (
            S::CONFLICT,
            "R1522",
            "lancez cette commande sur une autre machine : `ruche node`",
        ),
        StateError::TropTot(_) => (
            S::CONFLICT,
            "R1523",
            "rien n'a été changé ; mettez ces machines à jour (`ruche node plan`), ou retirez-les : `ruche node evict <nom>`",
        ),
        StateError::Gelee => (
            S::SERVICE_UNAVAILABLE,
            "R1533",
            "réessayez dans une minute ; si `ruche node` montre toujours la même raison, `ruche node evict <son nom>` sur elle la rend seule",
        ),
        _ => return error(S::SERVICE_UNAVAILABLE, e.to_string(), None),
    };
    coded(status, code, e.to_string(), Some(aide))
}

/// Seuls les administrateurs de la plateforme touchent au cluster.
async fn admin(ctx: &ApiContext, id: &Identity, action: &str) -> Result<(), Response<Body>> {
    match authorize(id, Verb::Write, Kind::Policy, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => {
            note(ctx, id, action, "plateforme", Outcome::Refus).await;
            Err(error(StatusCode::FORBIDDEN, r, None))
        }
    }
}

#[derive(Deserialize)]
struct Adresses {
    #[serde(default)]
    adresses: Vec<String>,
}

#[derive(Deserialize)]
struct Rejoindre {
    carte: String,
    #[serde(default)]
    adresses: Vec<String>,
}

async fn lire<T: serde::de::DeserializeOwned>(req: Request<Incoming>) -> Result<T, Response<Body>> {
    serde_json::from_value(read_json(req).await?)
        .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string(), None))
}

/// Fait `f` dans sa propre tâche, puis trace l'issue et répond : un client qui
/// coupe n'arrête pas un changement commencé.
async fn mener<T, F>(
    ctx: &ApiContext,
    id: &Identity,
    action: &'static str,
    cible: String,
    f: impl FnOnce(Arc<dyn Noeuds>) -> F + Send + 'static,
) -> Response<Body>
where
    T: Serialize + Send,
    F: Future<Output = Result<T, NoeudError>> + Send,
{
    let (ctx, id) = (ctx.clone(), id.clone());
    let fait = tokio::spawn(async move {
        let r = f(ctx.noeuds.clone()).await;
        rendre(&ctx, &id, action, &cible, r).await
    });
    fait.await
        .unwrap_or_else(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string(), None))
}

/// Trace l'issue, puis répond.
async fn rendre<T: Serialize>(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    cible: &str,
    r: Result<T, NoeudError>,
) -> Response<Body> {
    let issue = if r.is_ok() {
        Outcome::Ok
    } else {
        Outcome::Refus
    };
    note(ctx, id, action, cible, issue).await;
    match r {
        Ok(v) => json_body(StatusCode::OK, json!(v)),
        Err(e) => refus(&e),
    }
}

/// `POST /v1/noeuds/carte`
pub(crate) async fn card(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-card";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let a: Adresses = match lire(req).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    // Donner une adresse la retient, et corrige le registre : cela se trace.
    if !a.adresses.is_empty() {
        if let Err(r) = crate::acces::garde_grave(ctx, id, ACTION).await {
            return r;
        }
        return mener(ctx, id, ACTION, "plateforme".into(), |n| async move {
            n.carte(a.adresses).await
        })
        .await;
    }
    match ctx.noeuds.carte(a.adresses).await {
        Ok(c) => json_body(StatusCode::OK, json!(c)),
        Err(e) => refus(&e),
    }
}

/// `POST /v1/noeuds`
pub(crate) async fn add(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    const ACTION: &str = "node-declare";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Inscriptions = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let noms: Vec<&str> = d.machines.iter().map(|m| m.nom.as_str()).collect();
    let cible = format!("noeud/{}", noms.join(","));
    mener(
        ctx,
        id,
        ACTION,
        cible,
        |n| async move { n.inscrire(d).await },
    )
    .await
}

/// `POST /v1/rejoindre`
pub(crate) async fn join(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-wait";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Rejoindre = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    mener(ctx, id, ACTION, "plateforme".into(), |n| async move {
        n.rejoindre(d.carte, d.adresses).await
    })
    .await
}

/// `DELETE /v1/rejoindre`
pub(crate) async fn cancel(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    const ACTION: &str = "node-cancel";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    mener(ctx, id, ACTION, "plateforme".into(), |n| async move {
        n.annuler().await
    })
    .await
}

/// `POST /v1/noeuds/sauver` : 2 parts de la clé maître, une par ligne. Une
/// machine volée ne peut donc pas le faire seule.
pub(crate) async fn rescue(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-sauver";
    let parts = match shares(ctx, id, ACTION, req).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(e) = ctx.sealer.unlock(&parts) {
        note(ctx, id, ACTION, "plateforme", Outcome::Refus).await;
        return coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "R1401",
            e,
            Some("rien n'a changé ; donnez 2 parts différentes, une par ligne"),
        );
    }
    mener(ctx, id, ACTION, "plateforme".into(), |n| async move {
        n.sauver().await
    })
    .await
}

/// `DELETE /v1/noeuds/<nom>`
pub(crate) async fn evict(ctx: &ApiContext, id: &Identity, nom: &str) -> Response<Body> {
    const ACTION: &str = "node-evict";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let (cible, nom) = (format!("noeud/{nom}"), nom.to_owned());
    mener(
        ctx,
        id,
        ACTION,
        cible,
        |n| async move { n.evincer(nom).await },
    )
    .await
}

/// `PUT /v1/noeuds/<nom>/port`
pub(crate) async fn port(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-port";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v: Value = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(port) = v["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
        return error(StatusCode::BAD_REQUEST, "port illisible", None);
    };
    let (cible, nom) = (format!("noeud/{nom}"), nom.to_owned());
    mener(ctx, id, ACTION, cible, move |n| async move {
        n.port(nom, port).await
    })
    .await
}

/// `POST /v1/noeuds/sante` : ne change rien, mais fait travailler les autres.
pub(crate) async fn health(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Policy, &platform()) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let d = match read_json(req).await {
        Ok(v) => serde_json::from_value::<DemandeSante>(v),
        Err(r) => return r,
    };
    let Ok(d) = d else {
        return error(StatusCode::BAD_REQUEST, "demande illisible", None);
    };
    json_body(
        StatusCode::OK,
        json!({ "machines": ctx.noeuds.sante(d).await }),
    )
}

/// `PUT /v1/noeuds/<nom>/entree`
pub(crate) async fn entrance(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-entree";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let e: Exposition = match lire(req).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let (cible, nom) = (format!("noeud/{nom}"), nom.to_owned());
    mener(ctx, id, ACTION, cible, move |n| async move {
        n.entree(nom, e).await
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ordre {
    ordre: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeRole {
    temoin: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Auto {
    auto: bool,
}

/// `PUT /v1/noeuds/<nom>/auto`
pub(crate) async fn auto(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-auto";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Auto = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let (cible, nom) = (format!("noeud/{nom}"), nom.to_owned());
    mener(ctx, id, ACTION, cible, move |n| async move {
        n.auto(nom, d.auto).await
    })
    .await
}

/// `PUT /v1/noeuds/ordre`
pub(crate) async fn order(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-order";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Ordre = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let cible = format!("noeud/{}", d.ordre.join(","));
    mener(
        ctx,
        id,
        ACTION,
        cible,
        |n| async move { n.ordre(d.ordre).await },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suspendre {
    suspendre: bool,
}

/// `PUT /v1/noeuds/maj`
pub(crate) async fn updates(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-maj";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Suspendre = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let cible = if d.suspendre {
        "suspendre"
    } else {
        "reprendre"
    };
    mener(ctx, id, ACTION, cible.into(), move |n| async move {
        n.maj(d.suspendre).await
    })
    .await
}

/// `GET /v1/maj` et `/v1/maj/publiee`
pub(crate) async fn versions(ctx: &ApiContext, id: &Identity, publiee: bool) -> Response<Body> {
    if let Err(r) = admin(ctx, id, "update").await {
        return r;
    }
    if !publiee {
        return json_body(StatusCode::OK, json!(ctx.noeuds.version()));
    }
    match ctx.noeuds.publiee().await {
        Ok(p) => json_body(StatusCode::OK, json!(p)),
        Err(e) => refus(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vers {
    version: String,
}

/// `POST /v1/maj`
pub(crate) async fn update(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "update";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: Vers = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    // Écrit avant d'agir : la suite se passe hors de ce démon.
    let cible = format!("ruche/{}", d.version.chars().take(40).collect::<String>());
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    match ctx.noeuds.mettre_a_jour(d.version).await {
        Ok(()) => json_body(StatusCode::OK, json!({})),
        Err(e) => {
            note(ctx, id, ACTION, &cible, Outcome::Refus).await;
            refus(&e)
        }
    }
}

/// `PUT /v1/noeuds/<nom>/role`
pub(crate) async fn role(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-role";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d: ChangeRole = match lire(req).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let (cible, nom) = (format!("noeud/{nom}"), nom.to_owned());
    mener(ctx, id, ACTION, cible, move |n| async move {
        n.role(nom, d.temoin).await
    })
    .await
}

/// `GET /v1/noeuds`
pub(crate) async fn list(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    if let Decision::Deny(r) = authorize(id, Verb::Read, Kind::Policy, &platform()) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    json_body(
        StatusCode::OK,
        json!({
            "noeuds": ctx.noeuds.lister(),
            "attend": ctx.noeuds.attendue(),
            "caa": ctx.noeuds.caa(),
        }),
    )
}
