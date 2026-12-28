//! Namespaces à trois niveaux et autorisations. Tout est refusé par défaut.
//!
//! Niveaux : `plateforme` (admin plateforme), `equipe` (admin projet),
//! `equipe/projet` (membres du projet).
#![forbid(unsafe_code)]

use std::time::SystemTime;

use ruche_config::{DroitSpec, Kind, Level, NamespaceSpec, RightName, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use serde::{Deserialize, Serialize};

/// Rôle d'une identité.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// Tout le cluster.
    PlatformAdmin,
    /// Un namespace de niveau 2 et ses projets.
    ProjectAdmin,
    /// Un projet, ou un niveau 2 et ses projets.
    Member,
}

/// Rôle accordé sur une portée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleBinding {
    /// Rôle.
    pub role: Role,
    /// Portée (`plateforme`, `equipe` ou `equipe/projet`).
    pub scope: NamespacePath,
}

/// Droit de débogage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Right {
    /// Conteneur de débogage, sans accès aux secrets.
    Debug,
    /// Traçage de l'instance réelle, avec une clé.
    DebugTracer,
}

/// Droit de débogage accordé, avec son origine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// Droit.
    pub right: Right,
    /// Namespace couvert, projets compris (`plateforme` : tous).
    pub scope: NamespacePath,
    /// Qui l'a accordé.
    pub by: String,
    /// Quand.
    pub at: SystemTime,
}

/// Identité humaine ou de service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Nom affiché et inscrit à l'audit.
    pub name: String,
    /// Rôles.
    pub roles: Vec<RoleBinding>,
    /// Personne déclarée, si l'appelant en est une.
    pub person: Option<Name>,
    /// Droits de débogage.
    pub grants: Vec<Grant>,
    /// Compte Unix d'où vient la demande.
    pub uid: Option<u32>,
    /// Programme déclaré `robot = true`.
    #[serde(default)]
    pub robot: bool,
    /// D'où vient une demande à distance ; `None` : depuis la machine même.
    pub distance: Option<Distance>,
}

/// Origine d'une demande à distance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distance {
    /// Empreinte de la clé utilisée.
    pub cle: String,
    /// D'où elle vient : adresse, ou machine du cluster qui l'a portée.
    pub adresse: String,
}

/// Action demandée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// Lire (sans valeur de secret).
    Read,
    /// Créer ou modifier.
    Write,
    /// Supprimer.
    Delete,
    /// Lire la valeur d'un secret : jamais permis par l'API.
    ReadSecretValue,
    /// Rendre un service visible des projets enfants.
    Export,
}

/// Décision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Permis.
    Allow,
    /// Refusé, avec la raison à afficher.
    Deny(String),
}

fn grants(b: &RoleBinding, verb: Verb, kind: Kind, ns: &NamespacePath) -> bool {
    match b.role {
        Role::PlatformAdmin => match verb {
            // Un service exporté doit vivre au niveau 2.
            Verb::Export => ns.depth() == 1 && !ns.is_platform(),
            _ => true,
        },
        Role::ProjectAdmin => {
            if b.scope.depth() != 1 || b.scope.is_platform() || !ns.is_within(&b.scope) {
                return false;
            }
            match (verb, kind) {
                (Verb::Export, Kind::Service) => ns == &b.scope,
                (Verb::Export, _) => false,
                (Verb::Read, _) => true,
                (_, Kind::Policy | Kind::Disque | Kind::Depot) => false,
                // Créer ou supprimer un projet sous son niveau 2.
                (_, Kind::Namespace) => ns == &b.scope,
                _ => true,
            }
        }
        Role::Member => {
            if b.scope.is_platform() || !ns.is_within(&b.scope) {
                return false;
            }
            matches!(
                (verb, kind),
                (Verb::Read, _)
                    | (
                        Verb::Write | Verb::Delete,
                        Kind::Service
                            | Kind::Tache
                            | Kind::Porte
                            | Kind::Envol
                            | Kind::Secret
                            | Kind::Config
                    )
            )
        }
    }
}

/// Décide si `id` peut faire `verb` sur un objet `kind` du namespace `ns`
/// (pour un objet `namespace`, `ns` est son parent).
pub fn authorize(id: &Identity, verb: Verb, kind: Kind, ns: &NamespacePath) -> Decision {
    if verb == Verb::ReadSecretValue {
        return Decision::Deny("les valeurs de secret ne sont jamais lisibles par l'API".into());
    }
    if id.roles.iter().any(|b| grants(b, verb, kind, ns)) {
        Decision::Allow
    } else {
        Decision::Deny(format!(
            "{} n'a pas le droit de {} un objet `{kind}` dans `{ns}`",
            id.name,
            match verb {
                Verb::Read => "lire",
                Verb::Write => "écrire",
                Verb::Delete => "supprimer",
                Verb::ReadSecretValue => "lire la valeur de",
                Verb::Export => "exporter",
            }
        ))
    }
}

/// Vrai si `id` administre `ns` (admin plateforme, ou admin du niveau 2 qui le contient).
pub fn is_admin(id: &Identity, ns: &NamespacePath) -> bool {
    id.roles.iter().any(|b| match b.role {
        Role::PlatformAdmin => true,
        Role::ProjectAdmin => {
            b.scope.depth() == 1 && !b.scope.is_platform() && ns.is_within(&b.scope)
        }
        Role::Member => false,
    })
}

/// Décide si `id` peut déboguer (`right`) dans `ns` ; renvoie le droit utilisé.
/// L'admin plateforme peut ouvrir un conteneur de débogage, mais `debug-tracer`
/// n'est jamais implicite, même pour root : il s'accorde à une personne.
pub fn may_debug<'a>(
    id: &'a Identity,
    right: Right,
    ns: &NamespacePath,
) -> Result<Option<&'a Grant>, String> {
    let grant = id.grants.iter().find(|g| {
        (g.right == right || g.right == Right::DebugTracer)
            && (g.scope.is_platform() || ns.is_within(&g.scope))
    });
    let platform_admin = id.roles.iter().any(|b| b.role == Role::PlatformAdmin);
    if grant.is_some() || (right == Right::Debug && platform_admin) {
        return Ok(grant);
    }
    let name = match right {
        Right::Debug => "debug",
        Right::DebugTracer => "debug-tracer",
    };
    Err(format!("{} n'a pas le droit `{name}` dans `{ns}`", id.name))
}

/// Décide si `id` peut accorder, modifier ou retirer le droit `d`. Le droit
/// `admin` est réservé à l'admin plateforme, les autres à l'admin du namespace.
pub fn may_grant(id: &Identity, d: &DroitSpec) -> Decision {
    let platform_admin = id.roles.iter().any(|b| b.role == Role::PlatformAdmin);
    let ok = if d.rights.contains(&RightName::Admin) {
        platform_admin
    } else {
        is_admin(id, &d.namespace)
    };
    if ok {
        Decision::Allow
    } else {
        Decision::Deny(format!(
            "{} ne peut pas accorder ni retirer ces droits dans `{}`",
            id.name, d.namespace
        ))
    }
}

/// Un service est joignable depuis `from` s'il est dans le même projet, ou
/// s'il est exporté par le parent direct de `from`.
pub fn can_reach(from: &NamespacePath, to: &ServiceSpec) -> bool {
    &to.namespace == from || (to.export && from.parent().as_ref() == Some(&to.namespace))
}

/// Niveau exigé des images : le plus strict de la chaîne. Rien de déclaré :
/// `compat`, comme au jalon 1.
pub fn effective_level(chain: &[&NamespaceSpec]) -> Level {
    let levels = chain.iter().filter_map(|n| n.image_level);
    levels.max().unwrap_or(Level::Compat)
}

/// Registres autorisés, du haut (niveau 2) vers le bas : chaque niveau ne
/// peut que restreindre. Une liste vide hérite du parent. Rien de déclaré :
/// aucun registre.
pub fn effective_registries(chain: &[&NamespaceSpec]) -> Vec<String> {
    let mut current: Option<Vec<String>> = None;
    for n in chain {
        if n.registries.is_empty() {
            continue;
        }
        current = Some(match current {
            None => n.registries.clone(),
            Some(c) => c.into_iter().filter(|r| n.registries.contains(r)).collect(),
        });
    }
    current.unwrap_or_default()
}
