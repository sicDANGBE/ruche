//! Objets Ruche de la version d'API `ruche/v1`.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime};

use ruche_core::{CleAdmin, CleSsh, Cpu, Memory, Name, NamespacePath};

use crate::horaire::Quand;

/// Type d'objet.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Kind {
    /// `namespace`
    Namespace,
    /// `service`
    Service,
    /// `porte` : trafic entrant vers un service.
    Porte,
    /// `envol` : trafic sortant autorisé.
    Envol,
    /// `secret`
    Secret,
    /// `policy` : règles socles (admin plateforme).
    Policy,
    /// `personne` : un compte Unix du nœud ou des clés (admin plateforme).
    Personne,
    /// `droit` : ce qu'une personne peut faire dans un namespace.
    Droit,
    /// `config` : réglages remis aux services.
    Config,
    /// `tache` : programme lancé à heure dite.
    Tache,
    /// `disque` : où vont les copies (admin plateforme).
    Disque,
    /// `depot` : dépôt Git suivi par Ruche (admin plateforme).
    Depot,
}

impl Kind {
    /// Tous les types, dans l'ordre d'affichage.
    pub const ALL: [Kind; 12] = [
        Kind::Namespace,
        Kind::Service,
        Kind::Porte,
        Kind::Envol,
        Kind::Secret,
        Kind::Policy,
        Kind::Personne,
        Kind::Droit,
        Kind::Config,
        Kind::Tache,
        Kind::Disque,
        Kind::Depot,
    ];

    /// Nom TOML du type.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Namespace => "namespace",
            Kind::Service => "service",
            Kind::Porte => "porte",
            Kind::Envol => "envol",
            Kind::Secret => "secret",
            Kind::Policy => "policy",
            Kind::Personne => "personne",
            Kind::Droit => "droit",
            Kind::Disque => "disque",
            Kind::Config => "config",
            Kind::Tache => "tache",
            Kind::Depot => "depot",
        }
    }

    /// Type correspondant à un nom TOML.
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Identité d'un objet dans l'état.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ObjectKey {
    /// Type.
    pub kind: Kind,
    /// Namespace qui contient l'objet (pour un `namespace` : son parent).
    pub namespace: NamespacePath,
    /// Nom.
    pub name: Name,
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.kind, self.namespace, self.name)
    }
}

/// Un objet validé.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
// Objets lus rarement (application, état) : la taille du service ne pèse pas.
#[allow(clippy::large_enum_variant)]
pub enum Object {
    /// Namespace.
    Namespace(NamespaceSpec),
    /// Service.
    Service(ServiceSpec),
    /// Porte (entrée).
    Porte(PorteSpec),
    /// Envol (sortie).
    Envol(EnvolSpec),
    /// Secret.
    Secret(SecretSpec),
    /// Règles socles.
    Policy(PolicySpec),
    /// Personne.
    Personne(PersonneSpec),
    /// Droit.
    Droit(DroitSpec),
    /// Réglages.
    Config(ConfigSpec),
    /// Tâche planifiée.
    Tache(TacheSpec),
    /// Disque.
    Disque(DisqueSpec),
    /// Dépôt Git suivi.
    Depot(DepotSpec),
}

impl Object {
    /// Clé de l'objet.
    pub fn key(&self) -> ObjectKey {
        let (kind, namespace, name) = match self {
            Object::Namespace(o) => (Kind::Namespace, o.parent.clone(), o.name.clone()),
            Object::Service(o) => (Kind::Service, o.namespace.clone(), o.name.clone()),
            Object::Porte(o) => (Kind::Porte, o.namespace.clone(), o.name.clone()),
            Object::Envol(o) => (Kind::Envol, o.namespace.clone(), o.name.clone()),
            Object::Secret(o) => (Kind::Secret, o.namespace.clone(), o.name.clone()),
            Object::Policy(o) => (Kind::Policy, o.namespace.clone(), o.name.clone()),
            Object::Personne(o) => (Kind::Personne, o.namespace.clone(), o.name.clone()),
            Object::Droit(o) => (Kind::Droit, o.namespace.clone(), o.name.clone()),
            Object::Disque(o) => (Kind::Disque, o.namespace.clone(), o.name.clone()),
            Object::Config(o) => (Kind::Config, o.namespace.clone(), o.name.clone()),
            Object::Tache(o) => {
                let p = &o.programme;
                (Kind::Tache, p.namespace.clone(), p.name.clone())
            }
            Object::Depot(o) => (Kind::Depot, o.namespace.clone(), o.name.clone()),
        };
        ObjectKey {
            kind,
            namespace,
            name,
        }
    }

    /// Ce que cet objet fait tourner, s'il est un service ou une tâche.
    pub fn programme(&self) -> Option<&ServiceSpec> {
        match self {
            Object::Service(s) => Some(s),
            Object::Tache(t) => Some(&t.programme),
            _ => None,
        }
    }

    /// De même, à compléter.
    pub fn programme_mut(&mut self) -> Option<&mut ServiceSpec> {
        match self {
            Object::Service(s) => Some(s),
            Object::Tache(t) => Some(&mut t.programme),
            _ => None,
        }
    }
}

/// Namespace de niveau 2 (`equipe`) ou 3 (`equipe/projet`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceSpec {
    /// Nom court.
    pub name: Name,
    /// Parent (`plateforme` pour un niveau 2).
    pub parent: NamespacePath,
    /// Chemin complet.
    pub path: NamespacePath,
    /// Registres d'images autorisés (vide = hérité du parent).
    pub registries: Vec<String>,
    /// Domaines attribués pour les portes.
    pub domains: Vec<String>,
    /// Nombre de portes TLS sur port dédié permises.
    pub tcp_port_quota: u16,
    /// Copie des traces hors du nœud, pour ce namespace et ses projets.
    #[serde(default)]
    pub trace: Option<TraceCopy>,
    /// Niveau exigé des images. Absent : hérité du parent, et `compat` si
    /// aucun parent n'en a.
    #[serde(default)]
    pub image_level: Option<Level>,
    /// Ce que ce namespace et ses projets peuvent promettre. Absent : sans limite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
}

/// Enveloppe d'un namespace. Un champ absent ne limite rien.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quota {
    /// Cœurs que ses instances se partagent, sur chaque machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Cpu>,
    /// Total de la mémoire déclarée par les programmes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    /// Total des volumes, y compris ceux qu'un service supprimé a laissés.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disque: Option<Memory>,
    /// Octets lus, et octets écrits, par seconde sur chaque machine. Pour une
    /// équipe seulement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debit_disque: Option<Memory>,
    /// Nombre de projets, pour une équipe seulement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projets: Option<u32>,
}

/// Exigence envers les images d'un namespace, de la plus souple à la plus stricte.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Toute image épinglée, d'un registre permis.
    Compat,
    /// L'image respecte les règles bloquantes du profil Ruche.
    Durci,
}

impl Level {
    /// Nom TOML.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Compat => "compat",
            Level::Durci => "durci",
        }
    }
}

/// Stockage objet compatible S3 qui reçoit les entrées de traçage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceCopy {
    /// `https://hôte[:port]/seau[/préfixe]`.
    pub url: String,
    /// Région.
    pub region: String,
    /// Identifiant de la clé d'accès.
    pub key_id: String,
    /// Secret du même namespace qui contient la clé d'accès.
    pub secret: Name,
    /// Jours pendant lesquels rien ne peut être effacé.
    pub retention_days: u16,
}

/// Référence d'image épinglée par empreinte.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRef {
    /// Texte complet tel qu'écrit.
    pub reference: String,
    /// Registre (`docker.io` si absent).
    pub registry: String,
    /// Dépôt (`n8nio/n8n`).
    pub repository: String,
    /// Empreinte `sha256:…`.
    pub digest: String,
}

/// Limites de ressources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// CPU.
    pub cpu: Cpu,
    /// Mémoire.
    pub memory: Memory,
}

/// Sonde de vie.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Probe {
    /// Requête HTTP GET, réussie sur 2xx ou 3xx.
    Http {
        /// Chemin.
        path: String,
        /// Port du conteneur.
        port: u16,
    },
    /// Connexion TCP.
    Tcp {
        /// Port du conteneur.
        port: u16,
    },
    /// Commande exécutée dans le conteneur, réussie sur code 0.
    Exec {
        /// Commande et arguments.
        cmd: Vec<String>,
    },
}

/// Rythme d'une sonde.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeTiming {
    /// Période (10 s par défaut).
    pub interval: Duration,
    /// Délai d'attente (2 s).
    pub timeout: Duration,
    /// Échecs consécutifs avant « malade » (3).
    pub failures: u32,
    /// Grâce au démarrage (60 s), sans sonde de démarrage.
    pub start_period: Duration,
    /// Temps sans réponse, trafic coupé, avant de relancer l'instance.
    #[serde(
        default = "restart_after",
        skip_serializing_if = "is_default_restart_after"
    )]
    pub restart_after: Duration,
}

fn restart_after() -> Duration {
    Duration::from_secs(300)
}

#[allow(clippy::trivially_copy_pass_by_ref)] // imposé par serde
fn is_default_restart_after(d: &Duration) -> bool {
    *d == restart_after()
}

impl Default for ProbeTiming {
    fn default() -> Self {
        ProbeTiming {
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(2),
            failures: 3,
            start_period: Duration::from_secs(60),
            restart_after: restart_after(),
        }
    }
}

/// Sonde de démarrage : quand envoyer les premiers visiteurs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartProbe {
    /// Ce qui est vérifié, chaque seconde.
    pub probe: Probe,
    /// Attente d'une réponse (2 s).
    pub timeout: Duration,
    /// Temps au plus avant de renoncer à cette version (60 s).
    pub max: Duration,
}

/// Valeur d'une variable d'environnement.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EnvValue {
    /// Texte en clair.
    Plain(String),
    /// Référence à un secret du même namespace.
    Secret(Name),
}

/// Volume local chiffré.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    /// Point de montage dans le conteneur.
    pub path: String,
    /// Taille maximale.
    pub size: Option<Memory>,
    /// Espace de travail, sans rien à garder : jamais copié.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemere: bool,
}

/// Un service a-t-il des données à garder ?
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Genre {
    /// Non.
    Stateless,
    /// Oui.
    Stateful,
}

/// Ce qu'il faut copier d'un service, et où.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SauvegardeSpec {
    /// Disques de sauvegarde, au moins un.
    pub vers: Vec<Name>,
    /// Commande dont la sortie est la copie, à la place des fichiers.
    pub export: Option<Vec<String>>,
    /// Dossiers à copier, `volume/chemin`, dans l'ordre où ils sont rendus
    /// (vide = tous les volumes gardés).
    pub dossiers: Vec<String>,
    /// Dossiers laissés de côté, `volume/chemin`.
    pub exclure: Vec<String>,
    /// Arrête le service pendant la copie.
    pub arret: bool,
    /// Quand le copier ; sinon, selon ses disques.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quand: Option<Quand>,
    /// Dossiers, `volume/chemin`, qui suffisent au service pour repartir : le reste
    /// d'une restauration arrive ensuite (vide = il attend tout).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub demarrer_apres: Vec<String>,
}

/// Vrai si `chemin` est `dossier`, ou dedans ; tous deux `volume/chemin`.
pub fn est_dans(chemin: &str, dossier: &str) -> bool {
    let reste = chemin.strip_prefix(dossier);
    reste.is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

impl SauvegardeSpec {
    /// Parmi ces volumes à garder, ceux que les copies n'auront pas en entier : `dossiers`
    /// ne les nomme pas, ou `export` ne prend que la base et il y en a plusieurs.
    pub fn hors_copie<'a>(&self, gardes: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        let gardes: Vec<&str> = gardes.collect();
        let nomme = |v: &str| self.dossiers.iter().any(|d| d.split('/').next() == Some(v));
        match (&self.export, self.dossiers.is_empty()) {
            (Some(_), _) if gardes.len() < 2 => vec![],
            (Some(_), _) => gardes,
            (None, true) => vec![],
            (None, false) => gardes.into_iter().filter(|v| !nomme(v)).collect(),
        }
    }
}

fn one() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // imposé par serde
fn is_one(n: &u32) -> bool {
    *n == 1
}

/// Service : l'unique objet de charge de Ruche.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    /// Nom.
    pub name: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Image.
    pub image: ImageRef,
    /// Ressources.
    pub resources: Resources,
    /// Sonde (obligatoire).
    pub probe: Probe,
    /// Rythme de la sonde.
    pub probe_timing: ProbeTiming,
    /// Environnement.
    pub env: BTreeMap<String, EnvValue>,
    /// Volumes, par nom.
    pub volumes: BTreeMap<Name, VolumeSpec>,
    /// Dossiers inscriptibles éphémères (tmpfs bornés, comptés dans la
    /// mémoire) : la racine reste en lecture seule.
    #[serde(default)]
    pub tmpfs: Vec<String>,
    /// Taille maximale de ceux qui en précisent une (64 Mio sinon).
    #[serde(default)]
    pub tmpfs_sizes: BTreeMap<String, Memory>,
    /// Ports écoutés par le conteneur.
    pub ports: Vec<u16>,
    /// Visible des projets enfants (service de niveau 2).
    pub export: bool,
    /// Secrets montés en fichiers : secret du namespace → chemin sous
    /// `/run/secrets/`.
    #[serde(default)]
    pub secret_files: BTreeMap<Name, String>,
    /// Le traçage de l'instance réelle est permis, sur présentation d'une clé.
    #[serde(default)]
    pub trace: bool,
    /// Manques acceptés au profil d'image, `règle:chemin` exacts.
    #[serde(default)]
    pub image_exceptions: Vec<String>,
    /// Remplace l'`ENTRYPOINT` de l'image ; son `CMD` est alors ignoré.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Remplace le `CMD` de l'image.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Commande qui reçoit les données de `ruche load` sur son entrée.
    #[serde(default)]
    pub load: Option<Vec<String>>,
    /// Type écrit dans le fichier ; [`ServiceSpec::genre`] le déduit sinon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<Genre>,
    /// Copies à faire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sauvegarde: Option<SauvegardeSpec>,
    /// Machine du cluster où il tourne ; `None` : Ruche choisit, ou
    /// celle qui a créé le cluster pour un service avec des volumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Name>,
    /// Peut tourner sur une autre machine que `node` si celle-ci manque.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ailleurs: bool,
    /// Objets `config` dont les fichiers sont posés dans un dossier.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub configs: BTreeMap<Name, String>,
    /// Objets `config` dont les valeurs deviennent des variables. En cas de
    /// doublon, le dernier l'emporte, et `env` sur tous.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_from: Vec<Name>,
    /// Sonde de démarrage ; `None` : la même que `probe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<StartProbe>,
    /// Instances à garder en marche ensemble ; 1 avec un volume.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub copies: u32,
    /// Conteneurs ajoutés à côté du principal, par nom.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub containers: BTreeMap<Name, SideSpec>,
    /// Fichiers des `configs`, chemin complet → contenu. Remplis par
    /// [`ServiceSpec::with_configs`], jamais écrits dans l'état.
    #[serde(skip)]
    pub config_files: BTreeMap<String, String>,
}

/// Conteneur ajouté à un service : même adresse, même machine, le reste à lui.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SideSpec {
    /// Image.
    pub image: ImageRef,
    /// Ressources.
    pub resources: Resources,
    /// Comme [`ServiceSpec::image_exceptions`].
    pub image_exceptions: Vec<String>,
    /// Port qui répond quand il est prêt ; `None` : prêt dès qu'il tourne.
    pub probe_tcp: Option<u16>,
    /// Remplace l'`ENTRYPOINT` de l'image ; son `CMD` est alors ignoré.
    pub command: Option<Vec<String>>,
    /// Remplace le `CMD` de l'image.
    pub args: Option<Vec<String>>,
    /// Dossiers inscriptibles éphémères.
    pub tmpfs: Vec<String>,
    /// Environnement.
    pub env: BTreeMap<String, EnvValue>,
    /// Secrets montés en fichiers : secret du namespace → chemin sous
    /// `/run/secrets/`.
    pub secret_files: BTreeMap<Name, String>,
    /// Volumes du service qu'il voit, et où.
    pub volumes: BTreeMap<Name, String>,
    /// Objets `config` dont les fichiers sont posés dans un dossier.
    pub configs: BTreeMap<Name, String>,
    /// Comme [`ServiceSpec::config_files`].
    #[serde(skip)]
    pub config_files: BTreeMap<String, String>,
}

/// Programme lancé à heure dite, sur une seule machine et jamais deux fois en
/// même temps.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TacheSpec {
    /// Quand le lancer.
    pub horaire: crate::Horaire,
    /// Quoi, sous la forme d'un service sans port ni sonde : réglages, secrets,
    /// montage et durcissement suivent ainsi le même chemin.
    pub programme: ServiceSpec,
}

/// Réglages non secrets, remis à des services du même namespace.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSpec {
    /// Nom.
    pub name: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Fichiers : nom → contenu.
    pub files: BTreeMap<String, String>,
    /// Valeurs : variable → texte.
    pub values: BTreeMap<String, String>,
}

/// Pourquoi les `config` d'un service ne sont pas utilisables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// Cet objet n'existe pas.
    Missing(Name),
    /// Deux objets donnent ce même fichier.
    Twice(String),
    /// Ce fichier est écrit par Ruche dans chaque instance.
    Reserved(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Missing(n) => write!(f, "config « {n} » absente"),
            ConfigError::Twice(p) => write!(f, "deux `config` donnent le fichier {p}"),
            ConfigError::Reserved(p) => write!(f, "{p} est écrit par Ruche"),
        }
    }
}

impl ServiceSpec {
    /// Secrets utilisés par le service et ses conteneurs ajoutés, par
    /// l'environnement ou par un fichier.
    pub fn secrets(&self) -> impl Iterator<Item = &Name> {
        let added = self.containers.values().flat_map(|c| c.env.values());
        let env = self.env.values().chain(added).filter_map(|v| match v {
            EnvValue::Secret(n) => Some(n),
            EnvValue::Plain(_) => None,
        });
        let added = self.containers.values();
        env.chain(self.secret_files.keys())
            .chain(added.flat_map(|c| c.secret_files.keys()))
    }

    /// Objets `config` dont lui et ses conteneurs ajoutés se servent.
    pub fn config_names(&self) -> impl Iterator<Item = &Name> {
        let added = self.containers.values().flat_map(|c| c.configs.keys());
        self.configs.keys().chain(&self.env_from).chain(added)
    }

    /// Ses images : la sienne, puis celles de ses conteneurs ajoutés.
    pub fn images(&self) -> impl Iterator<Item = &ImageRef> {
        std::iter::once(&self.image).chain(self.containers.values().map(|c| &c.image))
    }

    /// Mémoire d'une instance, tous conteneurs compris.
    pub fn pod_memory(&self) -> Memory {
        let added = self.containers.values().map(|c| c.resources.memory.0);
        Memory(added.fold(self.resources.memory.0, u64::saturating_add))
    }

    /// Un conteneur ajouté, sous la forme d'un service : réglages, secrets,
    /// montage et durcissement suivent ainsi le même chemin.
    pub fn container(&self, name: &Name) -> Option<ServiceSpec> {
        let c = self.containers.get(name)?;
        let volumes = c.volumes.iter().filter_map(|(n, path)| {
            let volume = VolumeSpec {
                path: path.clone(),
                ..self.volumes.get(n)?.clone()
            };
            Some((n.clone(), volume))
        });
        Some(ServiceSpec {
            name: self.name.clone(),
            namespace: self.namespace.clone(),
            image: c.image.clone(),
            resources: c.resources,
            probe: Probe::Tcp {
                port: c.probe_tcp.unwrap_or_default(),
            },
            probe_timing: ProbeTiming::default(),
            env: c.env.clone(),
            volumes: volumes.collect(),
            tmpfs: c.tmpfs.clone(),
            tmpfs_sizes: BTreeMap::new(),
            ports: c.probe_tcp.into_iter().collect(),
            export: false,
            secret_files: c.secret_files.clone(),
            trace: false,
            image_exceptions: c.image_exceptions.clone(),
            command: c.command.clone(),
            args: c.args.clone(),
            load: None,
            genre: None,
            sauvegarde: None,
            node: self.node.clone(),
            ailleurs: self.ailleurs,
            configs: c.configs.clone(),
            env_from: Vec::new(),
            start: None,
            copies: 1,
            containers: BTreeMap::new(),
            config_files: c.config_files.clone(),
        })
    }

    /// Ce service avec le contenu de ses `config`, lues par `get`.
    pub fn with_configs(
        &self,
        get: impl Fn(&Name) -> Option<ConfigSpec>,
    ) -> Result<ServiceSpec, ConfigError> {
        let read = |n: &Name| get(n).ok_or_else(|| ConfigError::Missing(n.clone()));
        let files = |configs: &BTreeMap<Name, String>| {
            let mut out = BTreeMap::new();
            for (name, dir) in configs {
                for (file, text) in read(name)?.files {
                    let path = format!("{}/{file}", dir.trim_end_matches('/'));
                    if ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf"].contains(&path.as_str())
                    {
                        return Err(ConfigError::Reserved(path));
                    }
                    if out.insert(path.clone(), text).is_some() {
                        return Err(ConfigError::Twice(path));
                    }
                }
            }
            Ok(out)
        };
        let mut out = self.clone();
        out.config_files = files(&self.configs)?;
        for c in out.containers.values_mut() {
            c.config_files = files(&c.configs)?;
        }
        for name in &self.env_from {
            for (k, v) in read(name)?.values {
                if !self.env.contains_key(&k) {
                    out.env.insert(k, EnvValue::Plain(v));
                }
            }
        }
        Ok(out)
    }

    /// Le type écrit ; sinon, un volume à garder rend le service `stateful`.
    pub fn genre(&self) -> Genre {
        let garde = self.volumes.values().any(|v| !v.ephemere);
        self.genre.unwrap_or(match garde {
            true => Genre::Stateful,
            false => Genre::Stateless,
        })
    }

    /// Volumes à garder que ses copies n'auront pas en entier.
    pub fn hors_copie(&self) -> Vec<&str> {
        let gardes = self.volumes.iter().filter(|(_, v)| !v.ephemere);
        let gardes = gardes.map(|(n, _)| n.as_str());
        let regle = self.sauvegarde.as_ref();
        regle.map_or(vec![], |r| r.hors_copie(gardes))
    }

    /// Vrai avec au moins un volume, même éphémère : deux instances ne
    /// l'ouvrent jamais ensemble. Ce qu'il faut garder : [`ServiceSpec::genre`].
    pub fn is_stateful(&self) -> bool {
        !self.volumes.is_empty()
    }

    /// Vrai s'il tient à sa machine : ses volumes ou ses copies de sauvegarde y
    /// sont, et ne le suivraient pas.
    pub fn attache(&self) -> bool {
        self.is_stateful() || self.sauvegarde.is_some() || self.genre() == Genre::Stateful
    }

    /// Vrai si Ruche peut choisir sa machine : rien ne l'y attache, et `node`
    /// seul est un ordre.
    pub fn se_place(&self) -> bool {
        !self.attache() && (self.node.is_none() || self.ailleurs)
    }
}

/// Que faire du port 80 pour une porte HTTPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum HttpMode {
    /// Port 80 fermé pour cet hôte (défaut).
    Refuse,
    /// Port 80 ouvert, redirection 301 vers HTTPS.
    Redirect,
    /// Port 80 ouvert, trafic servi en clair (à éviter).
    Clear,
}

/// Façon dont une porte écoute. Tout est toujours chiffré côté extérieur.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Listen {
    /// HTTPS sur 443, tri par hôte (SNI) et chemin.
    Https {
        /// Nom d'hôte.
        host: String,
        /// Préfixe de chemin.
        path: String,
        /// Traitement du port 80.
        http: HttpMode,
    },
    /// TLS sur un port dédié attribué dans 30010–30299, relayé en TCP à l'intérieur.
    Tls {
        /// Nom présenté dans le certificat.
        host: String,
        /// Réseaux sources autorisés (vide = sources du socle).
        sources: Vec<String>,
        /// Certificat client exigé (mTLS).
        client_cert: bool,
    },
}

impl Listen {
    /// Nom d'hôte.
    pub fn host(&self) -> &str {
        let (Listen::Https { host, .. } | Listen::Tls { host, .. }) = self;
        host
    }
}

/// Cible d'une porte.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Service.
    pub service: Name,
    /// Port du conteneur.
    pub port: u16,
}

/// Porte : trafic extérieur vers un service, toujours via le proxy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PorteSpec {
    /// Nom.
    pub name: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Écoute.
    pub listen: Listen,
    /// Cible.
    pub target: Target,
}

/// Envol : destinations extérieures autorisées pour un namespace.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvolSpec {
    /// Nom.
    pub name: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Domaines (un `*.` initial couvre les sous-domaines).
    pub domains: Vec<String>,
    /// Ports.
    pub ports: Vec<u16>,
}

/// Origine de la valeur d'un secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SecretSource {
    /// Valeur écrite dans le fichier (déconseillé).
    Value(String),
    /// Valeur aléatoire générée par Ruche, de cette longueur.
    Generate(u16),
    /// Valeur chiffrée par la clé du namespace : seule forme stockée dans l'état.
    Sealed {
        /// Nonce.
        nonce: Vec<u8>,
        /// Chiffré.
        ciphertext: Vec<u8>,
    },
}

/// À qui un secret est destiné.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Usage {
    /// Un service.
    #[default]
    Service,
    /// Les sessions de débogage seulement.
    Debug,
}

/// Secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSpec {
    /// Nom.
    pub name: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Origine de la valeur.
    pub source: SecretSource,
    /// Destinataire.
    #[serde(default)]
    pub usage: Usage,
    /// Secret de service que ce secret de débogage remplace.
    #[serde(default)]
    pub replaces: Option<Name>,
    /// Longueur demandée à la génération (rempli par le serveur).
    #[serde(default)]
    pub generated: Option<u16>,
    /// Date de la dernière écriture (rempli par le serveur).
    #[serde(default)]
    pub modified: Option<SystemTime>,
}

/// Version minimale de TLS.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum TlsVersion {
    /// TLS 1.2
    V1_2,
    /// TLS 1.3
    V1_3,
}

/// Règles socles du proxy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    /// Nom.
    pub name: Name,
    /// Namespace (en pratique `plateforme`).
    pub namespace: NamespacePath,
    /// TLS minimum.
    pub tls_min: TlsVersion,
    /// En-tête HSTS.
    pub hsts: bool,
    /// Requêtes par seconde et par IP.
    pub rate_limit_per_ip: u32,
    /// Sources par défaut des portes TLS sur port dédié.
    pub tcp_sources: Vec<String>,
    /// Débogage.
    #[serde(default)]
    pub debug: DebugPolicy,
}

/// Images et sorties réservées au débogage. Ces images sont permises dans
/// tous les namespaces, quels que soient leurs registres.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebugPolicy {
    /// Image d'outils par défaut.
    pub tools: Option<ImageRef>,
    /// Image d'outils de traçage.
    pub trace_tools: Option<ImageRef>,
    /// Dépôts de paquets joignables par une session en réseau jumeau.
    pub repositories: Vec<String>,
}

/// Personne : reconnue par son compte Unix sur le nœud, par ses clés à
/// distance, ou les deux.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonneSpec {
    /// Nom, inscrit à l'audit.
    pub name: Name,
    /// Toujours `plateforme`.
    pub namespace: NamespacePath,
    /// uid du compte (jamais root) ; sans lui, elle n'entre qu'à distance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Machine du cluster où est ce compte ; `None` : celle qui a créé le
    /// cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Name>,
    /// Clés publiques pour administrer à distance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cles: Vec<CleAdmin>,
    /// Programme : modifie sans code du téléphone, avec `membre` seulement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub robot: bool,
}

/// Droit accordable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "kebab-case")]
pub enum RightName {
    /// Gérer services, portes, envols, secrets et configs.
    Membre,
    /// Administrer un namespace de niveau 2, ou la plateforme.
    Admin,
    /// Ouvrir un conteneur de débogage.
    Debug,
    /// Tracer l'instance réelle, avec une clé.
    DebugTracer,
}

impl RightName {
    /// Tous les droits.
    pub const ALL: [RightName; 4] = [
        RightName::Membre,
        RightName::Admin,
        RightName::Debug,
        RightName::DebugTracer,
    ];

    /// Nom TOML.
    pub fn as_str(self) -> &'static str {
        match self {
            RightName::Membre => "membre",
            RightName::Admin => "admin",
            RightName::Debug => "debug",
            RightName::DebugTracer => "debug-tracer",
        }
    }
}

/// Droits d'une personne sur un namespace et ses projets.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DroitSpec {
    /// Nom.
    pub name: Name,
    /// Namespace couvert, projets compris (`plateforme` : tous).
    pub namespace: NamespacePath,
    /// Bénéficiaire.
    pub person: Name,
    /// Droits accordés.
    pub rights: Vec<RightName>,
    /// Qui l'a accordé (rempli par le serveur).
    pub granted_by: Option<String>,
    /// Quand (rempli par le serveur).
    pub granted_at: Option<SystemTime>,
}

/// À quoi sert un disque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum UsageDisque {
    /// Copies.
    Sauvegarde,
}

/// Où se trouve un disque.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Lieu {
    /// Un dossier d'une machine.
    Vm {
        /// Nom de la machine.
        machine: Name,
        /// Chemin absolu, hors des données de Ruche.
        dossier: String,
    },
    /// Un stockage compatible S3, que chaque machine joint elle-même.
    S3 {
        /// `https://hôte[:port]`, ou `http://` avec `reseau_local`.
        adresse: String,
        /// Région, comme l'attend la signature.
        region: String,
        /// Nom du seau.
        seau: String,
        /// Dossier dans le seau ; vide : sa racine.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        prefixe: String,
        /// Secret de `plateforme` qui contient `identifiant:clé`.
        secret: Name,
        /// Accepte une adresse du réseau local.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reseau_local: bool,
    },
    /// Un export NFS, que chaque machine monte elle-même le temps de copier.
    Nfs {
        /// Nom ou adresse du serveur.
        serveur: String,
        /// Chemin absolu qu'il exporte.
        export: String,
    },
}

impl Lieu {
    /// La machine qui a ce disque ; `None` : toutes le joignent.
    pub fn machine(&self) -> Option<&Name> {
        match self {
            Lieu::Vm { machine, .. } => Some(machine),
            Lieu::S3 { .. } | Lieu::Nfs { .. } => None,
        }
    }

    /// Valeur de `type`.
    pub fn sorte(&self) -> &'static str {
        match self {
            Lieu::Vm { .. } => "vm",
            Lieu::S3 { .. } => "s3",
            Lieu::Nfs { .. } => "nfs",
        }
    }

    /// Vrai si la machine de ce nom y copie sans passer par une autre.
    pub fn joint_de(&self, machine: &str) -> bool {
        self.machine().is_none_or(|m| m.as_str() == machine)
    }
}

/// Disque : un endroit où Ruche range des copies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisqueSpec {
    /// Nom.
    pub name: Name,
    /// Toujours `plateforme`.
    pub namespace: NamespacePath,
    /// Usage.
    pub usage: UsageDisque,
    /// Emplacement.
    pub lieu: Lieu,
    /// Reçoit les copies des services `stateful` sans `[sauvegarde]`.
    pub defaut: bool,
    /// Quand y copier l'état de Ruche, et les services sans horaire à eux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quand: Option<Quand>,
    /// Octets par seconde, au plus, qu'une autre machine envoie ici ; sans lui, la moitié
    /// de ce que le lien sait porter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debit_max: Option<Memory>,
    /// Part du disque qu'une autre machine peut occuper, en centièmes ; sans elle, 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_max: Option<u8>,
}

impl DisqueSpec {
    /// Part laissée à chaque autre machine, en centièmes.
    pub fn part(&self) -> u8 {
        self.part_max.unwrap_or(50)
    }
}

/// Dépôt Git dont Ruche applique le contenu.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepotSpec {
    /// Nom, aussi celui de l'ensemble envoyé.
    pub name: Name,
    /// Toujours `plateforme`.
    pub namespace: NamespacePath,
    /// Adresse HTTPS, sans identifiants.
    pub url: String,
    /// Branche suivie.
    pub branche: String,
    /// Dossier des objets ; vide : tout le dépôt.
    pub dossier: String,
    /// Secret du même namespace qui permet de lire un dépôt privé.
    pub acces: Option<Name>,
    /// Namespaces où il peut écrire, projets compris.
    pub namespaces: Vec<NamespacePath>,
    /// Clés dont les commits passent sans accord.
    pub signatures: Vec<CleSsh>,
    /// Supprimer les objets qui ne sont plus dans le dépôt.
    pub retirer: bool,
}
