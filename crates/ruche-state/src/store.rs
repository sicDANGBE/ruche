use std::collections::{BTreeMap, VecDeque};

use ruche_config::{Kind, NamespaceSpec, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use serde::{Deserialize, Serialize};

use crate::bus::{Bus, Event};
use crate::depot;
use crate::ensemble;
use crate::niveau;
use crate::noeud;
use crate::placement;
use crate::signe::{self, Controle, Refus};

/// Volume d'un service avec état, pour le jeton d'isolement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VolumeKey {
    /// Namespace du service.
    pub namespace: NamespacePath,
    /// Service.
    pub service: Name,
    /// Nom du volume.
    pub volume: Name,
}

/// Écriture dans l'état (une entrée du journal Raft).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Crée ou remplace un objet.
    Put(#[serde(with = "json")] Box<Object>),
    /// Supprime un objet.
    Delete(ObjectKey),
    /// Incrémente le jeton d'isolement d'un volume.
    BumpFence {
        /// Volume.
        volume: VolumeKey,
    },
    /// Écrit une donnée opaque (déjà chiffrée par l'appelant : clés de
    /// namespace enveloppées, certificats scellés). Pas d'événement sur le bus.
    PutBlob {
        /// Clé (`nskey/<namespace>`, `acme/…`).
        key: String,
        /// Octets.
        value: Vec<u8>,
    },
    /// Inscrit un point de contrôle du journal d'audit.
    AuditHead {
        /// Numéro de l'entrée.
        seq: u64,
        /// Hachage de l'entrée.
        hash: [u8; 32],
    },
    /// Écrit plusieurs données opaques en une fois : toutes ou aucune.
    PutBlobs(
        /// Clés et octets, comme [`Command::PutBlob`].
        Vec<(String, Vec<u8>)>,
    ),
    /// Ordre signé par une machine de confiance du cluster.
    Signee {
        /// Machine qui l'a accepté.
        par: u64,
        /// Numéro croissant, propre à cette machine.
        suite: u64,
        /// Commande, en postcard.
        corps: Vec<u8>,
        /// Signature Ed25519.
        sig: Vec<u8>,
    },
    /// Fait calculer à chaque machine l'empreinte de son état, à ce point du
    /// journal.
    Controle {
        /// Propre à ce contrôle.
        numero: u64,
    },
    /// Écrit et supprime plusieurs objets d'un coup, ou ne fait rien si l'état
    /// a changé depuis qu'ils ont été contrôlés.
    Lot {
        /// Révision sur laquelle ils ont été contrôlés.
        attendu: u64,
        /// Objets créés ou remplacés.
        #[serde(with = "json")]
        objets: Vec<Object>,
        /// Objets supprimés.
        retires: Vec<ObjectKey>,
        /// Données opaques, écrites après eux.
        blobs: Vec<(String, Vec<u8>)>,
    },
}

/// Données que le cluster écrit de lui-même : têtes d'audit, attentes, derniers
/// ordres signés.
const SEULS: [&str; 3] = [noeud::AUDIT, noeud::BARRIERE, signe::SUITE];

/// Contrôles gardés en mémoire.
const CONTROLES: usize = 4;

/// Préfixe des arrêts demandés : `arret/<namespace>/<service>`, valeur vide
/// une fois le service relancé.
const STOPPED: &str = "arret/";

fn stopped_blob(ns: &NamespacePath, service: &Name) -> String {
    format!("{STOPPED}{ns}/{service}")
}

impl Command {
    /// Arrête un service jusqu'à [`Command::start`], à la demande de `by`.
    /// Rangé à part de sa déclaration : `apply` ne le relance pas.
    pub fn stop(ns: &NamespacePath, service: &Name, by: &str) -> Command {
        Command::PutBlob {
            key: stopped_blob(ns, service),
            value: by.into(),
        }
    }

    /// Lève l'arrêt d'un service.
    pub fn start(ns: &NamespacePath, service: &Name) -> Command {
        Command::PutBlob {
            key: stopped_blob(ns, service),
            value: vec![],
        }
    }
}

/// Résultat d'une écriture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Applied {
    /// Objet écrit à cette révision.
    Put {
        /// Révision.
        revision: u64,
    },
    /// Objet supprimé à cette révision.
    Deleted {
        /// Révision.
        revision: u64,
    },
    /// Rien à supprimer.
    NotFound,
    /// Nouvelle époque du volume.
    Fence {
        /// Époque.
        epoch: u64,
    },
    /// Hachage d'audit inscrit.
    AuditHead,
    /// Donnée opaque écrite.
    Blob,
    /// Ordre ignoré par toutes les machines du cluster.
    Refusee(Refus),
    /// Lot écrit ; tous ses objets ont cette révision.
    Lot {
        /// Révision.
        revision: u64,
    },
    /// Lot sans effet : l'état n'est plus celui attendu.
    Perime {
        /// Révision actuelle.
        revision: u64,
    },
}

/// Valeur accompagnée de la révision qui l'a écrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Versioned<T> {
    /// Révision d'écriture.
    pub revision: u64,
    /// Valeur.
    pub value: T,
}

/// Les objets changent de forme d'une version à l'autre (champ ajouté avec
/// une valeur par défaut) : dans le journal et les instantanés, ils sont
/// rangés en JSON, qui se relit malgré un champ manquant, et non en postcard,
/// qui dépend de l'ordre exact des champs.
mod json {
    use serde::de::{DeserializeOwned, Error as _};
    use serde::ser::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(v: &T, s: S) -> Result<S::Ok, S::Error> {
        serde_json::to_vec(v)
            .map_err(S::Error::custom)?
            .serialize(s)
    }

    pub fn deserialize<'de, T: DeserializeOwned, D: Deserializer<'de>>(
        d: D,
    ) -> Result<T, D::Error> {
        let bytes = Vec::<u8>::deserialize(d)?;
        serde_json::from_slice(&bytes).map_err(D::Error::custom)
    }
}

/// Comme `json`, pour une table dont la clé n'est pas une chaîne (JSON
/// n'accepte que des clés texte) : rangée en liste de paires.
mod json_entries {
    use std::collections::BTreeMap;

    use serde::de::{DeserializeOwned, Error as _};
    use serde::ser::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        m: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let pairs: Vec<(&K, &V)> = m.iter().collect();
        serde_json::to_vec(&pairs)
            .map_err(S::Error::custom)?
            .serialize(s)
    }

    pub fn deserialize<'de, K, V, D>(d: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: DeserializeOwned + Ord,
        V: DeserializeOwned,
        D: Deserializer<'de>,
    {
        let bytes = Vec::<u8>::deserialize(d)?;
        let pairs: Vec<(K, V)> = serde_json::from_slice(&bytes).map_err(D::Error::custom)?;
        Ok(pairs.into_iter().collect())
    }
}

/// Magasin en mémoire. Il ne fait aucune entrée/sortie : Raft lui applique les
/// commandes validées, dans l'ordre.
#[derive(Debug)]
pub struct Store {
    data: Snapshot,
    /// Derniers contrôles, du plus ancien au plus récent.
    empreintes: VecDeque<(u64, [u8; 32])>,
    /// Arrêts et relances décidés ici, que les autres machines ignorent encore :
    /// voir [`Store::arrets_ici`].
    ici: BTreeMap<String, String>,
    bus: Bus,
}

/// Contenu sérialisable du magasin (pour les instantanés).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub(crate) revision: u64,
    #[serde(with = "json_entries")]
    pub(crate) objects: BTreeMap<ObjectKey, Versioned<Object>>,
    pub(crate) fences: BTreeMap<VolumeKey, u64>,
    pub(crate) audit_head: Option<(u64, [u8; 32])>,
    pub(crate) blobs: BTreeMap<String, Vec<u8>>,
}

impl Snapshot {
    /// La même sur toutes les machines qui ont le même contenu, quelle que soit
    /// leur version : un champ inutilisé ne s'écrit pas.
    pub(crate) fn empreinte(&self) -> [u8; 32] {
        self.hacher(true, |_| true)
    }

    /// `audit` : avec la tête du journal d'audit. `garder` : données opaques qui
    /// comptent, d'après leur clé.
    fn hacher(&self, audit: bool, garder: impl Fn(&str) -> bool) -> [u8; 32] {
        let mut h = Hache(blake3::Hasher::new());
        // Écrire dans un hachage n'échoue pas.
        let _ = serde_json::to_writer(&mut h, &self.revision);
        for (k, v) in &self.objects {
            let _ = serde_json::to_writer(&mut h, &(k, v));
        }
        for (k, n) in &self.fences {
            let _ = serde_json::to_writer(&mut h, &(k, n));
        }
        if audit {
            let _ = serde_json::to_writer(&mut h, &self.audit_head);
        }
        for (k, v) in self.blobs.iter().filter(|(k, _)| garder(k)) {
            // Longueurs d'abord : deux contenus différents ne se confondent pas.
            for part in [k.as_bytes(), v] {
                h.0.update(&(part.len() as u64).to_be_bytes());
                h.0.update(part);
            }
        }
        *h.0.finalize().as_bytes()
    }
}

struct Hache(blake3::Hasher);

impl std::io::Write for Hache {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Store {
    /// Magasin vide relié à `bus`.
    pub fn new(bus: Bus) -> Self {
        Store {
            data: Snapshot::default(),
            empreintes: VecDeque::new(),
            ici: BTreeMap::new(),
            bus,
        }
    }

    /// Applique une commande validée et prévient les abonnés.
    ///
    /// Dans un cluster, seuls comptent les ordres signés. Même décision sur
    /// toutes les machines : elle ne dépend que du contenu du magasin.
    pub fn apply(&mut self, cmd: Command) -> Applied {
        let Command::Signee {
            par,
            suite,
            corps,
            sig,
        } = cmd
        else {
            if signe::actif(self) {
                return Applied::Refusee(Refus::NonSigne);
            }
            return self.appliquer(cmd);
        };
        let r = match signe::controler(self, par, suite, &corps, &sig) {
            Ok(Controle::Neuf(cmd)) => self.appliquer(*cmd),
            Ok(Controle::Deja(r)) => return r,
            Err(r) => return Applied::Refusee(r),
        };
        let (cle, valeur) = signe::noter(par, suite, sig, r.clone());
        self.data.blobs.insert(cle, valeur);
        r
    }

    pub(crate) fn appliquer(&mut self, cmd: Command) -> Applied {
        match cmd {
            Command::Signee { .. } => Applied::Refusee(Refus::Signature),
            Command::Put(o) => {
                let revision = self.bump();
                self.poser(*o, revision);
                Applied::Put { revision }
            }
            Command::Delete(key) => {
                if !self.data.objects.contains_key(&key) {
                    return Applied::NotFound;
                }
                let revision = self.bump();
                self.retirer(key, revision);
                Applied::Deleted { revision }
            }
            Command::Lot {
                attendu,
                objets,
                retires,
                blobs,
            } => {
                if attendu != self.data.revision {
                    return Applied::Perime {
                        revision: self.data.revision,
                    };
                }
                let revision = self.bump();
                for k in retires {
                    self.retirer(k, revision);
                }
                for o in objets {
                    self.poser(o, revision);
                }
                self.data.blobs.extend(blobs);
                Applied::Lot { revision }
            }
            Command::BumpFence { volume } => {
                let e = self.data.fences.entry(volume).or_insert(0);
                *e += 1;
                Applied::Fence { epoch: *e }
            }
            Command::AuditHead { seq, hash } => {
                self.data.audit_head = Some((seq, hash));
                Applied::AuditHead
            }
            Command::PutBlob { key, value } => {
                let value = match key == niveau::BLOB {
                    // Deux machines l'ont demandé ensemble : le plus haut reste.
                    true => niveau::plus_haut(self.blob(&key), value),
                    false => value,
                };
                self.data.blobs.insert(key, value);
                Applied::Blob
            }
            Command::Controle { numero } => {
                if self.empreintes.len() == CONTROLES {
                    self.empreintes.pop_front();
                }
                self.empreintes.push_back((numero, self.data.empreinte()));
                Applied::Blob
            }
            Command::PutBlobs(all) => {
                self.data.blobs.extend(all);
                Applied::Blob
            }
        }
    }

    fn poser(&mut self, value: Object, revision: u64) {
        let key = value.key();
        let v = Versioned { revision, value };
        let old = self.data.objects.insert(key.clone(), v);
        // Un service recréé démarre, même si l'ancien était arrêté.
        if old.is_none() && matches!(key.kind, Kind::Service | Kind::Tache) {
            let blob = stopped_blob(&key.namespace, &key.name);
            self.data.blobs.remove(&blob);
        }
        self.bus.publish(Event::Changed { key, revision });
    }

    fn retirer(&mut self, key: ObjectKey, revision: u64) {
        if self.data.objects.remove(&key).is_some() {
            self.data.blobs.remove(&ensemble::blob(&key));
            if key.kind == Kind::Depot {
                let siens = depot::prefixe(&key.name);
                self.data.blobs.retain(|k, _| !k.starts_with(&siens));
            }
            if key.kind == Kind::Service {
                let choix = placement::choix(&key.namespace, &key.name);
                self.data.blobs.remove(&choix);
            }
            self.bus.publish(Event::Deleted { key, revision });
        }
    }

    /// Copie sans abonnés, pour voir ce que donnerait une écriture.
    pub fn copie(&self) -> Store {
        Store {
            data: self.data.clone(),
            empreintes: VecDeque::new(),
            ici: self.ici.clone(),
            bus: Bus::new(1),
        }
    }

    /// Copie où les arrêts et relances propres à cette machine valent pour tous.
    pub fn avec_arrets_ici(&self) -> Store {
        let mut s = self.copie();
        for (cle, par) in std::mem::take(&mut s.ici) {
            s.essayer(Command::PutBlob {
                key: cle,
                value: par.into(),
            });
        }
        s
    }

    /// Applique sur une [copie](Store::copie) une commande qui ne sera pas signée.
    pub fn essayer(&mut self, cmd: Command) -> Applied {
        self.appliquer(cmd)
    }

    /// Empreinte du contenu actuel.
    pub fn empreinte(&self) -> [u8; 32] {
        self.data.empreinte()
    }

    /// Change dès que l'état change, hors ce qui bouge tout seul : suivi de
    /// l'audit et des ordres, et les données que `ignorer` désigne par leur clé.
    pub fn marque(&self, ignorer: impl Fn(&str) -> bool) -> [u8; 32] {
        let seul = |k: &str| SEULS.iter().any(|p| k.starts_with(p));
        self.data.hacher(false, |k| !seul(k) && !ignorer(k))
    }

    /// Empreintes des derniers contrôles : numéro et valeur.
    pub fn empreintes(&self) -> impl DoubleEndedIterator<Item = (u64, [u8; 32])> {
        self.empreintes.iter().copied()
    }

    /// Niveau en service : ce que l'état peut contenir.
    pub fn niveau(&self) -> u32 {
        niveau::lire(self.blob(niveau::BLOB))
    }

    fn bump(&mut self) -> u64 {
        self.data.revision += 1;
        self.data.revision
    }

    /// Révision courante (nombre d'écritures d'objets).
    pub fn revision(&self) -> u64 {
        self.data.revision
    }

    /// Lit un objet.
    pub fn get(&self, key: &ObjectKey) -> Option<&Versioned<Object>> {
        self.data.objects.get(key)
    }

    /// Namespaces déclarés de `ns` à lui-même, depuis le niveau 2.
    pub fn chain(&self, ns: &NamespacePath) -> Vec<NamespaceSpec> {
        let mut chain: Vec<NamespaceSpec> = self
            .list(Kind::Namespace, None)
            .into_iter()
            .filter_map(|v| match &v.value {
                Object::Namespace(n) if ns.is_within(&n.path) => Some(n.clone()),
                _ => None,
            })
            .collect();
        chain.sort_by_key(|n| n.path.segments().len());
        chain
    }

    /// Liste les objets d'un type, éventuellement dans un namespace et ses descendants.
    pub fn list(&self, kind: Kind, namespace: Option<&NamespacePath>) -> Vec<&Versioned<Object>> {
        self.data
            .objects
            .iter()
            .filter(|(k, _)| k.kind == kind && namespace.is_none_or(|ns| k.namespace.is_within(ns)))
            .map(|(_, v)| v)
            .collect()
    }

    /// Ce que font tourner les services puis les tâches, éventuellement dans un
    /// namespace et ses descendants.
    pub fn programmes(
        &self,
        namespace: Option<&NamespacePath>,
    ) -> impl Iterator<Item = &ServiceSpec> + use<'_> {
        let services = self.list(Kind::Service, namespace);
        let taches = self.list(Kind::Tache, namespace);
        let tous = services.into_iter().chain(taches);
        tous.filter_map(|v| v.value.programme())
    }

    /// Clé du service ou de la tâche de ce nom : un seul des deux existe.
    pub fn cle_programme(&self, namespace: &NamespacePath, name: &Name) -> Option<ObjectKey> {
        let cle = |kind| ObjectKey {
            kind,
            namespace: namespace.clone(),
            name: name.clone(),
        };
        let mut deux = [Kind::Service, Kind::Tache].into_iter().map(cle);
        deux.find(|k| self.get(k).is_some())
    }

    /// Époque courante d'un volume (0 si jamais monté).
    pub fn fence(&self, v: &VolumeKey) -> u64 {
        self.data.fences.get(v).copied().unwrap_or(0)
    }

    /// Époques de tous les volumes.
    pub(crate) fn fences(&self) -> impl Iterator<Item = (&VolumeKey, u64)> {
        self.data.fences.iter().map(|(v, n)| (v, *n))
    }

    /// Dernier point de contrôle d'audit inscrit (numéro, hachage).
    pub fn audit_head(&self) -> Option<(u64, [u8; 32])> {
        self.data.audit_head
    }

    /// Donnée opaque.
    pub fn blob(&self, key: &str) -> Option<&[u8]> {
        self.data.blobs.get(key).map(Vec::as_slice)
    }

    /// Qui a arrêté ce service ; `None` s'il doit tourner.
    pub fn stopped(&self, ns: &NamespacePath, service: &Name) -> Option<&str> {
        let cle = stopped_blob(ns, service);
        if let Some(by) = self.ici.get(&cle) {
            return (!by.is_empty()).then_some(by);
        }
        let by = self.blob(&cle)?;
        (!by.is_empty()).then(|| std::str::from_utf8(by).unwrap_or("?"))
    }

    /// Vrai si l'état partagé arrête ce service, sans regarder les arrêts
    /// propres à cette machine.
    pub(crate) fn arrete_partout(&self, ns: &NamespacePath, service: &Name) -> bool {
        self.blob(&stopped_blob(ns, service))
            .is_some_and(|by| !by.is_empty())
    }

    /// Remplace les arrêts et relances propres à cette machine : la clé et la
    /// valeur de [`Command::stop`] ou [`Command::start`]. Ils passent devant
    /// ceux du cluster, sans entrer dans l'état copié.
    pub fn arrets_ici(&mut self, arrets: BTreeMap<String, String>) {
        self.ici = arrets;
    }

    /// Clés des données opaques commençant par `prefix`.
    pub fn blob_keys<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.data
            .blobs
            .range(prefix.to_string()..)
            .map(|(k, _)| k.as_str())
            .take_while(move |k| k.starts_with(prefix))
    }

    /// Copie complète pour un instantané.
    pub fn snapshot(&self) -> Snapshot {
        self.data.clone()
    }

    /// Remplace tout le contenu par un instantané, et demande aux abonnés de relire.
    pub fn restore(&mut self, snap: Snapshot) {
        // Elles décrivaient l'état remplacé.
        self.empreintes.clear();
        self.data = snap;
        self.bus.publish(Event::Resync);
    }

    /// Le bus des abonnés.
    pub fn bus(&self) -> &Bus {
        &self.bus
    }
}
