//! Magasin d'images adressé par empreinte.
//!
//! ```text
//! <dir>/blobs/sha256/<hex>          manifestes, index, configurations
//! <dir>/images/sha256/<hex>.json    image demandée → manifeste, config, couches
//! <dir>/layers/sha256/<hex>/        couche décompressée (une seule fois)
//! <dir>/layers/sha256/<hex>.faits.json  ce que la couche contenait avant nettoyage
//! <dir>/tmp/                        téléchargements en cours, vidé à l'ouverture
//! ```

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::extract::{OPAQUE_XATTR, extract_layer};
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

/// Un seul enregistrement est modifié à la fois : on relit avant d'écrire.
static RECORDS: Mutex<()> = Mutex::new(());

/// Magasin d'images sur disque.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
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
        Ok(Self { dir })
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

    /// Décompresse une couche à sa place et relève ses faits.
    pub(crate) fn install_layer(&self, blob: &Path, digest: &str) -> Result<(), ImageError> {
        let absent = || ImageError::InvalidReference(digest.into());
        let final_dir = self.layer_path(digest).ok_or_else(absent)?;
        if final_dir.is_dir() {
            return Ok(());
        }
        let work = tempfile_in(&self.tmp_dir());
        let result = fs::create_dir(&work)
            .map_err(|e| ImageError::io(&work, e))
            .and_then(|()| extract_layer(blob, &work, digest))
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
        if work.exists() {
            let _ = fs::remove_dir_all(&work);
        }
        result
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

    /// Supprime les couches, blobs et enregistrements qui ne servent à aucune
    /// des images `keep` (empreintes demandées). Renvoie le nombre de couches retirées.
    pub fn gc(&self, keep: &[String]) -> Result<usize, ImageError> {
        let mut keep_layers = HashSet::new();
        let mut keep_blobs = HashSet::new();
        let mut keep_records = HashSet::new();
        for d in keep {
            let Some(rec) = self.load_record(d) else {
                continue;
            };
            keep_records.insert(format!("{}.json", digest_hex(d).unwrap_or_default()));
            keep_blobs.insert(digest_hex(d).unwrap_or_default().to_string());
            keep_blobs.insert(digest_hex(&rec.manifest).unwrap_or_default().to_string());
            keep_blobs.insert(digest_hex(&rec.config).unwrap_or_default().to_string());
            keep_blobs.extend(
                rec.sbom
                    .iter()
                    .filter_map(|(_, d)| digest_hex(d).map(str::to_string)),
            );
            // Une couche faite ici garde aussi son archive.
            keep_blobs.extend(
                rec.layers
                    .iter()
                    .filter_map(|l| digest_hex(l).map(str::to_string)),
            );
            keep_layers.extend(
                rec.layers
                    .iter()
                    .filter_map(|l| digest_hex(l).map(str::to_string)),
            );
        }
        self.sweep("images/sha256", &keep_records)?;
        self.sweep("blobs/sha256", &keep_blobs)?;
        let facts: Vec<_> = keep_layers
            .iter()
            .map(|h| format!("{h}{FACTS_SUFFIX}"))
            .collect();
        keep_layers.extend(facts);
        self.sweep("layers/sha256", &keep_layers)
    }

    fn sweep(&self, sub: &str, keep: &HashSet<String>) -> Result<usize, ImageError> {
        let dir = self.dir.join(sub);
        let mut removed = 0;
        for e in fs::read_dir(&dir).map_err(|e| ImageError::io(&dir, e))? {
            let e = e.map_err(|e| ImageError::io(&dir, e))?;
            if keep.contains(&*e.file_name().to_string_lossy()) {
                continue;
            }
            let p = e.path();
            let r = if p.is_dir() {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
            r.map_err(|e| ImageError::io(&p, e))?;
            removed += usize::from(!p.to_string_lossy().ends_with(FACTS_SUFFIX));
        }
        Ok(removed)
    }
}

/// Écrit sur le disque tout ce que contient son système de fichiers : un seul
/// appel, là où une couche peut avoir des milliers de fichiers.
fn flush(dir: &Path) -> std::io::Result<()> {
    Ok(rustix::fs::syncfs(fs::File::open(dir)?)?)
}

/// Nom unique dans le dossier temporaire du magasin.
pub(crate) fn tempfile_in(dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{}-{n}", std::process::id()))
}
