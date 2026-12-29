//! Magasin d'images adressé par empreinte.
//!
//! ```text
//! <dir>/blobs/sha256/<hex>          manifestes, index, configurations ; archives des
//!                                   couches des images faites ici
//! <dir>/images/sha256/<hex>.json    image demandée → manifeste, config, couches
//! <dir>/layers/sha256/<hex>/        couche décompressée (une seule fois)
//! <dir>/layers/sha256/<hex>.faits.json  ce que la couche contenait avant nettoyage
//! <dir>/services.json               images des deux dernières versions de chaque service
//! <dir>/tmp/                        téléchargements en cours, vidé à l'ouverture
//! ```

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::extract::{OPAQUE_XATTR, extract_layer};
use crate::harden::HISTOIRE;
use crate::place::{Borne, Place, Suivi};
use crate::{ImageError, LayerFacts, digest_hex, sbom};

/// Configuration d'exécution tirée de l'image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfig {
    /// Variables d'environnement `CLE=valeur`.
    pub env: Vec<String>,
    /// Point d'entrée.
    pub entrypoint: Vec<String>,
    /// Commande.
    pub cmd: Vec<String>,
    /// Dossier de travail.
    pub working_dir: Option<String>,
    /// Utilisateur (`uid`, `uid:gid` ou nom).
    pub user: Option<String>,
    /// Signal d'arrêt.
    pub stop_signal: Option<String>,
    /// Étiquettes.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Dossiers déclarés par `VOLUME`, triés.
    #[serde(default)]
    pub volumes: Vec<String>,
}

impl ImageConfig {
    /// Lit le JSON de configuration OCI.
    pub(crate) fn from_oci_json(bytes: &[u8]) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Root {
            #[serde(default)]
            config: Option<Inner>,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "PascalCase")]
        struct Inner {
            env: Option<Vec<String>>,
            entrypoint: Option<Vec<String>>,
            cmd: Option<Vec<String>>,
            working_dir: Option<String>,
            user: Option<String>,
            stop_signal: Option<String>,
            labels: Option<BTreeMap<String, String>>,
            volumes: Option<BTreeMap<String, serde_json::Value>>,
        }
        let root: Root = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let c = root.config.unwrap_or_default();
        let non_empty = |s: Option<String>| s.filter(|s| !s.is_empty());
        Ok(Self {
            env: c.env.unwrap_or_default(),
            entrypoint: c.entrypoint.unwrap_or_default(),
            cmd: c.cmd.unwrap_or_default(),
            working_dir: non_empty(c.working_dir),
            user: non_empty(c.user),
            stop_signal: non_empty(c.stop_signal),
            labels: c.labels.unwrap_or_default(),
            volumes: c.volumes.unwrap_or_default().into_keys().collect(),
        })
    }
}

/// Couches prêtes à monter, couche du haut en premier (ordre `lowerdir`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootfsLayers {
    /// Dossiers des couches, du haut vers le bas.
    pub lower_dirs: Vec<PathBuf>,
    /// Configuration de l'image.
    pub config: ImageConfig,
}

impl RootfsLayers {
    /// Résout un chemin comme le ferait overlayfs (marqueurs de suppression
    /// et dossiers opaques compris). Sert aux tests et aux diagnostics.
    pub fn lookup(&self, rel: impl AsRef<Path>) -> Option<PathBuf> {
        let parts: Vec<_> = rel
            .as_ref()
            .components()
            .filter_map(|c| match c {
                Component::Normal(p) => Some(p.to_owned()),
                _ => None,
            })
            .collect();
        if parts.is_empty() {
            return None;
        }
        for layer in &self.lower_dirs {
            let mut cur = layer.clone();
            let mut opaque = false;
            for (i, p) in parts.iter().enumerate() {
                cur.push(p);
                let last = i + 1 == parts.len();
                match fs::symlink_metadata(&cur) {
                    Ok(m) if is_whiteout(&m) => return None,
                    Ok(_) if last => return Some(cur),
                    Ok(m) if !m.is_dir() => return None,
                    Ok(_) => opaque |= is_opaque(&cur),
                    Err(_) => break,
                }
            }
            if opaque {
                return None;
            }
        }
        None
    }
}

/// Liens suivis au plus, comme le noyau.
const MAX_LINKS: usize = 40;
/// Taille d'un fichier de l'image lu en mémoire, au plus.
const MAX_READ: u64 = 64 * 1024 * 1024;

impl RootfsLayers {
    /// Emplacement réel d'un chemin de l'image, liens symboliques suivis sans
    /// jamais en sortir : un lien absolu vise la racine de l'image.
    pub fn resolve(&self, path: impl AsRef<Path>) -> Option<PathBuf> {
        let push = |todo: &mut Vec<OsString>, p: &Path| {
            todo.extend(p.components().rev().filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_owned()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            }));
        };
        let mut todo = Vec::new();
        push(&mut todo, path.as_ref());
        let (mut at, mut links) = (PathBuf::new(), 0);
        while let Some(part) = todo.pop() {
            if part == ".." {
                at.pop();
                continue;
            }
            let next = at.join(&part);
            let real = self.lookup(&next)?;
            let meta = fs::symlink_metadata(&real).ok()?;
            if !meta.file_type().is_symlink() {
                at = next;
                continue;
            }
            links += 1;
            if links > MAX_LINKS {
                return None;
            }
            let target = fs::read_link(&real).ok()?;
            if target.is_absolute() {
                at = PathBuf::new();
            }
            push(&mut todo, &target);
        }
        Some(at)
    }

    /// Contenu d'un fichier de l'image, liens suivis ; `None` s'il est
    /// absent, spécial ou démesuré.
    pub fn read(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        let real = self.lookup(self.resolve(path)?)?;
        let meta = fs::symlink_metadata(&real).ok()?;
        (meta.is_file() && meta.len() <= MAX_READ)
            .then(|| fs::read(&real).ok())
            .flatten()
    }
}

fn is_whiteout(m: &fs::Metadata) -> bool {
    m.file_type().is_char_device() && m.rdev() == 0
}

fn is_opaque(dir: &Path) -> bool {
    let mut buf = [0u8; 4];
    matches!(rustix::fs::lgetxattr(dir, OPAQUE_XATTR, &mut buf), Ok(1) if buf[0] == b'y')
}

/// Fin du nom des faits, rangés à côté du dossier de leur couche.
const FACTS_SUFFIX: &str = ".faits.json";

/// Enregistrement d'une image tirée.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ImageRecord {
    pub manifest: String,
    pub config: String,
    pub layers: Vec<String>,
    /// Liste des paquets, et version de sa lecture.
    #[serde(default)]
    pub sbom: Option<(u32, String)>,
    /// Image faite sur ce nœud : namespaces qui peuvent s'en servir.
    #[serde(default)]
    pub local: Option<BTreeSet<String>>,
    /// Couches faites sur un nœud, qu'aucun registre n'a. Vide aussi pour une image
    /// faite avant que Ruche les note : voir [`ImageRecord::faites_ici`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub faites: Vec<String>,
}

/// Un seul enregistrement est modifié à la fois : on relit avant d'écrire.
static RECORDS: Mutex<()> = Mutex::new(());

/// Images des services, dans le dossier du magasin.
const SERVICES: &str = "services.json";
/// Versions gardées par service : celle en place et la précédente.
const VERSIONS: usize = 2;

/// Ce que le nettoyage doit laisser, en plus des images faites sur ce nœud
/// (aucun registre ne les rendrait).
#[derive(Debug, Clone, Default)]
pub struct Keep {
    /// Images demandées par les services déclarés, par service.
    pub services: BTreeMap<String, String>,
    /// Couches montées en ce moment (hexadécimal de leur empreinte).
    pub layers: BTreeSet<String>,
    /// Une image servie depuis moins longtemps reste.
    pub recent: Duration,
}

/// Ce que le nettoyage a retiré.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// Images.
    pub images: usize,
    /// Couches.
    pub layers: usize,
    /// Place rendue, en octets.
    pub bytes: u64,
}

/// Tirage ou construction en cours : rien n'est nettoyé tant qu'il dure.
pub(crate) struct Busy(Arc<Mutex<usize>>);

impl Drop for Busy {
    fn drop(&mut self) {
        *lock(&self.0) -= 1;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Magasin d'images sur disque.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
    /// Opérations en cours, voir [`Busy`].
    busy: Arc<Mutex<usize>>,
    borne: Borne,
    /// Taille dépliée, au moins, des couches d'images refusées en cours de route :
    /// elles ne sont plus téléchargées en vain.
    besoins: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl ImageStore {
    /// Ouvre (ou crée) le magasin ; vide les téléchargements interrompus.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, ImageError> {
        let dir = dir.as_ref().to_path_buf();
        let tmp = dir.join("tmp");
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(|e| ImageError::io(&tmp, e))?;
        }
        for sub in ["blobs/sha256", "images/sha256", "layers/sha256", "tmp"] {
            let p = dir.join(sub);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&p)
                .map_err(|e| ImageError::io(&p, e))?;
        }
        Ok(Self {
            dir,
            busy: Arc::default(),
            borne: Borne::default(),
            besoins: Arc::default(),
        })
    }

    /// Ce que les images peuvent prendre, demandé avant et pendant leur
    /// installation. Une image déjà en magasin sert toujours.
    pub fn with_place(mut self, place: Place) -> Self {
        self.borne = Borne(Some(place));
        self
    }

    /// Refuse ce qui demande plus que ce qui reste ; rend ce reste.
    pub(crate) fn loger(&self, besoin: u64) -> Result<u64, ImageError> {
        let Some(libre) = self.borne.libre() else {
            return Ok(u64::MAX);
        };
        match besoin < libre || besoin == 0 {
            true => Ok(libre),
            false => Err(ImageError::NoRoom {
                image: String::new(),
                besoin,
                libre,
            }),
        }
    }

    /// Place qu'il faut, au plus fort, pour poser ces couches (empreinte et
    /// taille de l'archive) l'une après l'autre. Une couche jamais dépliée ici
    /// compte pour son archive.
    pub(crate) fn besoin<'a>(&self, couches: impl Iterator<Item = (&'a str, u64)>) -> u64 {
        let connus = lock(&self.besoins);
        let (mut pose, mut pic, mut vues) = (0u64, 0u64, HashSet::new());
        for (d, archive) in couches.filter(|(d, _)| vues.insert(*d)) {
            let connu = connus.get(d).copied();
            let ici = connu.map_or(archive, |n| archive.saturating_add(n));
            pic = pic.max(pose.saturating_add(ici));
            pose = pose.saturating_add(connu.unwrap_or(archive));
        }
        pic.max(pose)
    }

    pub(crate) fn borne(&self) -> &Borne {
        &self.borne
    }

    /// Retire des couches posées pour une image refusée, et retient leur taille,
    /// sauf si une autre s'en sert. Le nettoyage s'en charge si un autre tirage est en cours.
    pub(crate) fn retirer(&self, couches: &[(&str, u64)]) {
        let tailles = couches.iter().map(|(d, n)| ((*d).to_owned(), *n));
        lock(&self.besoins).extend(tailles);
        let busy = lock(&self.busy);
        if *busy > 1 {
            return;
        }
        let _one = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(records) = self.records() else {
            return;
        };
        let servies: HashSet<&String> = records.iter().flat_map(|(_, r)| &r.layers).collect();
        let mut ecartes = Vec::new();
        let couches = couches.iter().map(|(d, _)| d);
        for d in couches.filter(|d| !servies.contains(&d.to_string())) {
            for p in [self.layer_path(d), self.facts_path(d)]
                .into_iter()
                .flatten()
            {
                let to = tempfile_in(&self.tmp_dir());
                if fs::rename(&p, &to).is_ok() {
                    ecartes.push(to);
                }
            }
        }
        drop(busy);
        for p in ecartes {
            // En échec, le dossier temporaire est vidé au prochain démarrage.
            let _ = match p.is_dir() {
                true => fs::remove_dir_all(&p),
                false => fs::remove_file(&p),
            };
        }
    }

    pub(crate) fn busy(&self) -> Busy {
        *lock(&self.busy) += 1;
        Busy(self.busy.clone())
    }

    /// Note qu'une image vient de servir.
    pub(crate) fn touch(&self, digest: &str) {
        // Une image faite ici ou absente n'en a pas besoin ; en échec, elle
        // sera au pire retéléchargée.
        if let Some(p) = self.record_path(digest)
            && let Ok(f) = fs::File::open(p)
        {
            let _ = f.set_modified(SystemTime::now());
        }
    }

    pub(crate) fn tmp_dir(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    pub(crate) fn blob_path(&self, digest: &str) -> Option<PathBuf> {
        digest_hex(digest).map(|h| self.dir.join("blobs/sha256").join(h))
    }

    pub(crate) fn layer_path(&self, digest: &str) -> Option<PathBuf> {
        digest_hex(digest).map(|h| self.dir.join("layers/sha256").join(h))
    }

    fn facts_path(&self, digest: &str) -> Option<PathBuf> {
        digest_hex(digest).map(|h| {
            self.dir
                .join("layers/sha256")
                .join(format!("{h}{FACTS_SUFFIX}"))
        })
    }

    pub(crate) fn save_facts(&self, digest: &str, f: &LayerFacts) -> Result<(), ImageError> {
        let path = self
            .facts_path(digest)
            .ok_or_else(|| ImageError::InvalidReference(digest.into()))?;
        let data = serde_json::to_vec(f).map_err(|e| ImageError::io(&path, e.into()))?;
        self.write_atomic(&path, &data)
    }

    pub(crate) fn load_facts(&self, digest: &str) -> Option<LayerFacts> {
        LayerFacts::from_json(&fs::read(self.facts_path(digest)?).ok()?)
    }

    fn record_path(&self, digest: &str) -> Option<PathBuf> {
        digest_hex(digest).map(|h| self.dir.join("images/sha256").join(format!("{h}.json")))
    }

    /// Écrit un fichier de façon atomique (fichier temporaire puis renommage).
    pub(crate) fn write_atomic(&self, path: &Path, data: &[u8]) -> Result<(), ImageError> {
        let tmp = tempfile_in(&self.tmp_dir());
        fs::write(&tmp, data)
            .and_then(|()| fs::File::open(&tmp)?.sync_all())
            .map_err(|e| ImageError::io(&tmp, e))?;
        fs::rename(&tmp, path).map_err(|e| ImageError::io(path, e))
    }

    pub(crate) fn save_record(&self, digest: &str, rec: &ImageRecord) -> Result<(), ImageError> {
        let path = self
            .record_path(digest)
            .ok_or_else(|| ImageError::InvalidReference(digest.into()))?;
        let data = serde_json::to_vec(rec).map_err(|e| ImageError::io(&path, e.into()))?;
        self.write_atomic(&path, &data)
    }

    pub(crate) fn load_record(&self, digest: &str) -> Option<ImageRecord> {
        let bytes = fs::read(self.record_path(digest)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Liste des paquets d'une image en magasin (CycloneDX), faite à la
    /// première demande puis gardée avec elle.
    pub fn ensure_sbom(&self, digest: &str, layers: &RootfsLayers) -> Result<Vec<u8>, ImageError> {
        let _busy = self.busy();
        let absent = || ImageError::InvalidReference(format!("{digest} absente du magasin"));
        let rec = self.load_record(digest).ok_or_else(absent)?;
        if let Some((sbom::VERSION, d)) = &rec.sbom
            && let Some(b) = self.blob_path(d).and_then(|p| fs::read(p).ok())
        {
            return Ok(b);
        }
        let doc = sbom::generate(layers).to_cyclonedx();
        let blob = self.put_blob(&doc)?;
        self.update_record(digest, |now| {
            let mut rec = now.unwrap_or(rec);
            rec.sbom = Some((sbom::VERSION, blob));
            rec
        })?;
        Ok(doc)
    }

    /// Remplace l'enregistrement d'une image d'après celui en place.
    pub(crate) fn update_record(
        &self,
        digest: &str,
        change: impl FnOnce(Option<ImageRecord>) -> ImageRecord,
    ) -> Result<(), ImageError> {
        let _one = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
        self.save_record(digest, &change(self.load_record(digest)))
    }

    /// Permet à un namespace de se servir d'une image faite sur ce nœud.
    pub fn grant(&self, digest: &str, namespace: &str) -> Result<(), ImageError> {
        let rec = self.load_record(digest).filter(|r| r.local.is_some());
        let rec = rec.ok_or_else(|| ImageError::LocalMissing(digest.into()))?;
        self.update_record(digest, |now| {
            let mut rec = now.unwrap_or(rec);
            let names = rec.local.get_or_insert_default();
            names.insert(namespace.to_owned());
            rec
        })
    }

    /// Décompresse une couche à sa place et relève ses faits ; rend la
    /// place prise, si elle est limitée.
    pub(crate) fn install_layer(&self, blob: &Path, digest: &str) -> Result<u64, ImageError> {
        let absent = || ImageError::InvalidReference(digest.into());
        let final_dir = self.layer_path(digest).ok_or_else(absent)?;
        if final_dir.is_dir() {
            return Ok(0);
        }
        let suivi = Suivi::new(&self.borne);
        let limite = self.borne.libre();
        let work = tempfile_in(&self.tmp_dir());
        let result = fs::create_dir(&work)
            .map_err(|e| ImageError::io(&work, e))
            .and_then(|()| extract_layer(blob, &work, digest, &suivi))
            .and_then(|f| suivi.controler().map(|()| f))
            .and_then(|f| self.save_facts(digest, &f))
            // Une couche en place n'est plus jamais relue : sans cela, une
            // coupure de courant y laisserait des fichiers vides pour toujours.
            .and_then(|()| flush(&work).map_err(|e| ImageError::io(&work, e)))
            .and_then(|()| match fs::rename(&work, &final_dir) {
                Ok(()) => Ok(()),
                // Une autre demande a posé la même couche : la première gagne.
                Err(_) if final_dir.is_dir() => Ok(()),
                Err(e) => Err(ImageError::io(&final_dir, e)),
            });
        let deplie = match (limite, work.exists()) {
            (None, _) => 0,
            (_, true) => size(&work),
            (_, false) => size(&final_dir),
        };
        if work.exists() {
            let _ = fs::remove_dir_all(&work);
        }
        match result {
            Ok(()) => Ok(deplie),
            Err(ImageError::NoRoom { image, .. }) => {
                lock(&self.besoins).insert(digest.to_owned(), deplie);
                Err(ImageError::NoRoom {
                    image,
                    besoin: deplie,
                    libre: limite.unwrap_or(0).min(deplie),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Range un contenu sous son empreinte.
    pub(crate) fn put_blob(&self, data: &[u8]) -> Result<String, ImageError> {
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(data)));
        let path = self.blob_path(&digest).expect("empreinte bien formée");
        self.write_atomic(&path, data)?;
        Ok(digest)
    }

    /// Image déjà complète en magasin : aucune requête réseau nécessaire.
    pub(crate) fn cached(&self, digest: &str) -> Option<RootfsLayers> {
        let rec = self.load_record(digest)?;
        let config = fs::read(self.blob_path(&rec.config)?).ok()?;
        let config = ImageConfig::from_oci_json(&config).ok()?;
        let mut lower_dirs = Vec::with_capacity(rec.layers.len());
        for l in rec.layers.iter().rev() {
            let p = self.layer_path(l)?;
            if !p.is_dir() {
                return None;
            }
            lower_dirs.push(p);
        }
        Some(RootfsLayers { lower_dirs, config })
    }

    /// Images des dernières versions de chaque service ; `None` si rien n'a
    /// jamais été noté.
    pub(crate) fn versions(&self) -> Result<Option<BTreeMap<String, Vec<String>>>, ImageError> {
        let path = self.dir.join(SERVICES);
        match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| ImageError::io(&path, e.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ImageError::io(&path, e)),
        }
    }

    fn save_versions(&self, v: &BTreeMap<String, Vec<String>>) -> Result<(), ImageError> {
        let path = self.dir.join(SERVICES);
        let data = serde_json::to_vec(v).map_err(|e| ImageError::io(&path, e.into()))?;
        self.write_atomic(&path, &data)
    }

    /// Note l'image avec laquelle un service vient de démarrer : la précédente
    /// reste en magasin pour un retour en arrière, même sans registre.
    pub fn started(&self, service: &str, digest: &str) -> Result<(), ImageError> {
        let _one = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
        // Le premier nettoyage crée le fichier, et part de là.
        let Some(mut all) = self.versions()? else {
            return Ok(());
        };
        let known = all.entry(service.to_owned()).or_default();
        if known.first().is_some_and(|d| d == digest) {
            return Ok(());
        }
        known.retain(|d| d != digest);
        known.insert(0, digest.to_owned());
        known.truncate(VERSIONS);
        self.save_versions(&all)
    }

    /// Efface les images qui ne servent plus. `None` si un tirage est en
    /// cours : à refaire plus tard. Le premier appel n'efface rien, il ne fait
    /// que noter ce qui sert : le délai de `keep` part de là.
    ///
    /// Au moindre doute (enregistrement illisible), rien n'est effacé.
    pub fn gc(&self, keep: &Keep) -> Result<Option<Swept>, ImageError> {
        let busy = lock(&self.busy);
        if *busy > 0 {
            return Ok(None);
        }
        let _one = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
        let records = self.records()?;
        let known = self.versions()?;
        let first = known.is_none();
        let mut versions = known.unwrap_or_default();
        let before = versions.clone();
        versions.retain(|s, _| keep.services.contains_key(s));
        for (service, digest) in &keep.services {
            let v = versions.entry(service.clone()).or_default();
            if v.is_empty() {
                v.push(digest.clone());
            }
        }
        if first || versions != before {
            self.save_versions(&versions)?;
        }

        let used: HashSet<&String> = versions.values().flatten().collect();
        let used = |d: &String| used.contains(d) || keep.services.values().any(|k| k == d);
        let mut kept = HashSet::new();
        let mut dropped = HashSet::new();
        let mut gone = Vec::new();
        for (digest, rec) in &records {
            if first || used(digest) {
                // Le délai part du jour où l'image cesse de servir.
                self.touch(digest);
            }
            let path = self.record_path(digest).expect("lu d'un nom bien formé");
            let recent = || age(&path, false).is_none_or(|a| a < keep.recent);
            if first || used(digest) || rec.local.is_some() || recent() {
                kept.extend(rec.names(digest));
            } else {
                dropped.extend(rec.names(digest));
                gone.push(path);
            }
        }
        if first {
            return Ok(Some(Swept::default()));
        }
        kept.extend(keep.layers.iter().cloned());

        let mut out = Swept {
            images: gone.len(),
            ..Swept::default()
        };
        for p in &gone {
            fs::remove_file(p).map_err(|e| ImageError::io(p, e))?;
        }
        // Écartés d'un renommage : une couche à moitié effacée passerait sinon
        // pour complète, et l'image suivante aurait des trous.
        let mut trash = Vec::new();
        for sub in ["blobs/sha256", "layers/sha256"] {
            for (name, path) in self.entries(sub)? {
                let hex = name.strip_suffix(FACTS_SUFFIX).unwrap_or(&name);
                // Sans image : reste d'un tirage interrompu, peut-être repris.
                let orphan = || age(&path, true).is_some_and(|a| a >= keep.recent);
                if kept.contains(hex) || !(dropped.contains(hex) || orphan()) {
                    continue;
                }
                let to = tempfile_in(&self.tmp_dir());
                fs::rename(&path, &to).map_err(|e| ImageError::io(&path, e))?;
                out.layers += usize::from(to.is_dir());
                trash.push(to);
            }
        }
        drop(busy);
        for p in trash {
            out.bytes += size(&p);
            let r = match p.is_dir() {
                true => fs::remove_dir_all(&p),
                false => fs::remove_file(&p),
            };
            r.map_err(|e| ImageError::io(&p, e))?;
        }
        Ok(Some(out))
    }

    /// Enregistrements par empreinte demandée.
    fn records(&self) -> Result<Vec<(String, ImageRecord)>, ImageError> {
        let mut out = Vec::new();
        for (name, path) in self.entries("images/sha256")? {
            let digest = format!("sha256:{}", name.trim_end_matches(".json"));
            let unreadable = |e: std::io::Error| ImageError::io(&path, e);
            let bytes = fs::read(&path).map_err(unreadable)?;
            let rec = serde_json::from_slice(&bytes).map_err(|e| unreadable(e.into()))?;
            if digest_hex(&digest).is_none() {
                return Err(unreadable(std::io::ErrorKind::InvalidFilename.into()));
            }
            out.push((digest, rec));
        }
        Ok(out)
    }

    fn entries(&self, sub: &str) -> Result<Vec<(String, PathBuf)>, ImageError> {
        let dir = self.dir.join(sub);
        let fail = |e| ImageError::io(&dir, e);
        let list = fs::read_dir(&dir).map_err(fail)?;
        list.map(|e| {
            let e = e.map_err(fail)?;
            Ok((e.file_name().to_string_lossy().into_owned(), e.path()))
        })
        .collect()
    }
}

impl ImageRecord {
    /// Couches ajoutées par `ruche harden`. `config` : celle de l'image.
    pub(crate) fn faites_ici(&self, config: &serde_json::Value) -> Vec<String> {
        if !self.faites.is_empty() || self.local.is_none() {
            return self.faites.clone();
        }
        let histoire = config["history"].as_array().into_iter().flatten();
        let ajouts = histoire
            .rev()
            .take_while(|h| h["created_by"] == HISTOIRE)
            .count();
        let avant = self.layers.len().saturating_sub(ajouts);
        self.layers[avant..].to_vec()
    }

    /// Blobs et couches de l'image, en hexadécimal. L'archive d'une couche, si elle
    /// est gardée, a le même nom que son dossier.
    fn names(&self, digest: &str) -> Vec<String> {
        let sbom = self.sbom.iter().map(|(_, d)| d.as_str());
        [digest, &self.manifest, &self.config]
            .into_iter()
            .chain(self.layers.iter().map(String::as_str))
            .chain(sbom)
            .filter_map(|d| digest_hex(d).map(str::to_owned))
            .collect()
    }
}

/// Temps écoulé depuis la dernière écriture, ou depuis que le fichier est à sa
/// place (`placed`). `None` s'il est inconnu ou dans le futur.
fn age(path: &Path, placed: bool) -> Option<Duration> {
    let m = fs::symlink_metadata(path).ok()?;
    let at = match placed {
        true => SystemTime::UNIX_EPOCH + Duration::from_secs(m.ctime().try_into().ok()?),
        false => m.modified().ok()?,
    };
    at.elapsed().ok()
}

/// Place occupée sur le disque.
fn size(path: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(path) else {
        return 0;
    };
    let inside = match m.is_dir() {
        true => fs::read_dir(path).into_iter().flatten().flatten(),
        false => return m.blocks() * 512,
    };
    m.blocks() * 512 + inside.map(|e| size(&e.path())).sum::<u64>()
}

/// Écrit sur le disque tout ce que contient ce dossier, et rien d'autre :
/// `syncfs` attendrait aussi ce qu'une équipe au débit plafonné y écrit encore.
fn flush(dir: &Path) -> std::io::Result<()> {
    // Tout lancer d'abord : les confirmations se font alors ensemble.
    let fait = each(dir, &|f| {
        // Demande l'écriture sans l'attendre ; un refus ne change rien.
        let _ = rustix::fs::fadvise(f, 0, None, rustix::fs::Advice::DontNeed);
        Ok(())
    })
    .and_then(|()| each(dir, &fs::File::sync_all));
    match fait {
        // Sans être root, un fichier d'image peut être illisible.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Ok(rustix::fs::syncfs(fs::File::open(dir)?)?)
        }
        r => r,
    }
}

/// Chaque fichier et dossier, le contenu d'abord. Les liens et les
/// périphériques sont écrits avec leur dossier.
fn each(dir: &Path, f: &impl Fn(&fs::File) -> std::io::Result<()>) -> std::io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let kind = e.file_type()?;
        if kind.is_dir() {
            each(&e.path(), f)?;
        } else if kind.is_file() {
            f(&fs::File::open(e.path())?)?;
        }
    }
    f(&fs::File::open(dir)?)
}

/// Nom unique dans le dossier temporaire du magasin.
pub(crate) fn tempfile_in(dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{}-{n}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Une image durcie avant que Ruche note ses couches : son historique les donne.
    #[test]
    fn layers_made_here_are_known_for_older_images_too() {
        let couches = ["a", "b", "c", "d"].map(String::from);
        let config = serde_json::json!({ "history": [
            { "created_by": "RUN x" },
            { "created_by": "ruche harden" },
            { "created_by": "ruche harden" },
        ] });
        let mut rec: ImageRecord = serde_json::from_value(serde_json::json!({
            "manifest": "m", "config": "c", "layers": couches, "local": ["maison"],
        }))
        .unwrap();
        assert_eq!(rec.faites_ici(&config), couches[2..]);
        assert!(rec.faites_ici(&serde_json::json!({})).is_empty());
        rec.faites = vec!["d".into()];
        assert_eq!(rec.faites_ici(&config), ["d"]);
    }

    /// Un tube nommé bloquerait à l'ouverture, un lien cassé échouerait.
    #[test]
    fn a_layer_is_flushed_whatever_it_holds() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("a/b")).unwrap();
        fs::write(d.path().join("a/b/f"), b"x").unwrap();
        std::os::unix::fs::symlink("/absent", d.path().join("a/lien")).unwrap();
        let tube = std::process::Command::new("mkfifo")
            .arg(d.path().join("a/tube"))
            .status();
        assert!(tube.unwrap().success());
        flush(d.path()).unwrap();
        let vus = std::cell::Cell::new(0);
        let compter = |_: &fs::File| {
            vus.set(vus.get() + 1);
            Ok(())
        };
        each(d.path(), &compter).unwrap();
        assert_eq!(vus.get(), 4, "le fichier et trois dossiers");
    }
}
