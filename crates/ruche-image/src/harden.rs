//! `ruche harden` : corrige une image déjà construite, sans la reconstruire.
//!
//! Une seule couche s'ajoute au-dessus des couches d'origine, qui restent
//! partagées. Elle ne dépend que du contenu de l'image et des options : la
//! même commande sur une autre machine redonne la même empreinte.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ruche_config::ImageRef;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::profil::{covered, visible};
use crate::store::{ImageRecord, tempfile_in};
use crate::{
    ImageError, ImageStore, LABEL_TMPFS, LABEL_VOLUMES, LOCAL, LayerFacts, RootfsLayers, account,
    declared,
};

/// Étiquette : image d'origine d'une image durcie.
pub const LABEL_SOURCE: &str = "io.ruche.source";
/// Ce que l'historique de l'image dit d'une couche ajoutée ici.
pub(crate) const HISTOIRE: &str = "ruche harden";
/// Utilisateur donné à une image qui tournait en root (celui de distroless).
const UID: u32 = 65532;

/// Choix de l'utilisateur.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardenOptions {
    /// Utilisateur imposé ; sinon celui de l'image. À la place de root : celui à
    /// qui sont ses dossiers de données, ou 65532.
    pub user: Option<u32>,
    /// Dossiers à donner en mémoire.
    pub tmpfs: Vec<String>,
}

/// Correction. Chemins absolus dans l'image.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Fait tourner l'image sous cet utilisateur.
    User {
        /// Utilisateur.
        uid: u32,
        /// Groupe.
        gid: u32,
    },
    /// Retire setuid, setgid et capacités.
    DropPrivileges(String),
    /// Retire l'écriture pour tous.
    Close(String),
    /// Donne un dossier de données à l'utilisateur de l'image.
    Own {
        /// Dossier.
        path: String,
        /// Utilisateur.
        uid: u32,
        /// Groupe.
        gid: u32,
    },
    /// Déclare un dossier à garder dans un volume.
    Volume(String),
    /// Déclare un dossier à donner en mémoire.
    Tmpfs(String),
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::User { uid, gid } => {
                write!(f, "tourne sous l'utilisateur {uid}, groupe {gid}")
            }
            Change::DropPrivileges(p) => write!(f, "{p} : setuid, setgid et capacités retirés"),
            Change::Close(p) => write!(f, "{p} : n'est plus inscriptible par tous"),
            Change::Own { path, uid, .. } => write!(f, "{path} : donné à l'utilisateur {uid}"),
            Change::Volume(p) => write!(f, "{p} : déclaré comme volume"),
            Change::Tmpfs(p) => write!(f, "{p} : déclaré comme dossier en mémoire"),
        }
    }
}

/// Corrections qu'il faut à cette image, triées ; vide si elle est conforme.
///
/// Un secret n'est pas corrigé : il resterait lisible dans la couche du dessous.
pub fn plan(layers: &RootfsLayers, facts: &[LayerFacts], options: &HardenOptions) -> Vec<Change> {
    let mut out = Vec::new();
    let config = &layers.config;
    let ids = |u: &str| account(layers, u).ok().map(|a| (a.uid, a.gid));
    let current = config.user.as_deref().and_then(ids);
    let (uid, gid) = match (options.user, current) {
        (Some(uid), Some(c)) if c.0 == uid => c,
        (None, Some(c)) if c.0 != 0 => c,
        (chosen, _) => {
            let uid = chosen.or_else(|| data_owner(layers)).unwrap_or(UID);
            let (uid, gid) = ids(&uid.to_string()).unwrap_or((uid, uid));
            // Un utilisateur du groupe root n'en garde pas le groupe.
            let gid = if gid == 0 { uid } else { gid };
            out.push(Change::User { uid, gid });
            (uid, gid)
        }
    };
    let paths = |pick: for<'a> fn(&'a LayerFacts) -> [&'a [String]; 2]| {
        // Un nom illisible ne peut pas être corrigé : le contrôle le redira.
        let found = visible(layers, facts, pick).into_iter().map(|d| d.sujet);
        found.filter(|p| !p.contains('\u{FFFD}'))
    };
    out.extend(paths(|f| [&f.setuid, &f.file_caps]).map(Change::DropPrivileges));
    out.extend(paths(|f| [&f.world_writable, &[]]).map(Change::Close));

    let mut tmpfs = declared(config, LABEL_TMPFS);
    for p in &options.tmpfs {
        let p = p.trim_end_matches('/');
        if !tmpfs.iter().any(|t| t == p) {
            tmpfs.push(p.to_owned());
            out.push(Change::Tmpfs(p.to_owned()));
        }
    }
    let known = declared(config, LABEL_VOLUMES);
    let volumes = config.volumes.iter().map(|v| v.trim_end_matches('/'));
    let volumes: Vec<&str> = volumes
        .filter(|v| v.starts_with('/') && !v.contains([',', ' ', '\n']))
        .filter(|v| !covered(v, &tmpfs) && !covered(v, &known))
        .collect();
    out.extend(volumes.iter().map(|v| Change::Volume(v.to_string())));
    for path in volumes.into_iter().chain(known.iter().map(String::as_str)) {
        let meta = layers
            .lookup(place(layers, path))
            .and_then(|p| fs::symlink_metadata(p).ok());
        let writable = meta.is_some_and(|m| {
            (m.uid() == uid && m.mode() & 0o200 != 0) || (m.gid() == gid && m.mode() & 0o020 != 0)
        });
        if !writable {
            let path = path.to_owned();
            out.push(Change::Own { path, uid, gid });
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Propriétaire commun des dossiers de données, si l'image en a un : c'est
/// l'utilisateur que prend l'application après son démarrage en root, et celui
/// des volumes déjà remplis.
fn data_owner(layers: &RootfsLayers) -> Option<u32> {
    let volumes = declared(&layers.config, LABEL_VOLUMES);
    let volumes = volumes.iter().chain(&layers.config.volumes);
    let mut owners = volumes.filter_map(|v| {
        let real = layers.lookup(place(layers, v))?;
        Some(fs::symlink_metadata(real).ok()?.uid())
    });
    let first = owners.next()?;
    (first != 0 && owners.all(|o| o == first)).then_some(first)
}

/// Emplacement d'un chemin, liens suivis, même si sa fin n'existe pas encore.
fn place(layers: &RootfsLayers, path: &str) -> PathBuf {
    let mut at = PathBuf::new();
    for c in Path::new(path).components() {
        if let std::path::Component::Normal(c) = c {
            let next = at.join(c);
            at = layers.resolve(&next).unwrap_or(next);
        }
    }
    at
}

/// Entrée de la couche de correction.
struct Fix {
    uid: u32,
    gid: u32,
    mode: u32,
    /// `None` pour un dossier.
    content: Option<Content>,
}

enum Content {
    /// Fichier d'une couche du dessous, recopié.
    Same(PathBuf),
    New(Vec<u8>),
}

/// Entrées de la couche, par chemin : un dossier passe avant ce qu'il contient.
struct Correction<'a> {
    layers: &'a RootfsLayers,
    entries: BTreeMap<PathBuf, Fix>,
}

impl Correction<'_> {
    /// Entrée d'un chemin tel qu'il est dans l'image, avec les dossiers qui y
    /// mènent : ceux de la couche du dessus l'emportent, droits compris.
    fn entry(&mut self, path: &Path) -> Result<&mut Fix, ImageError> {
        let parent = path.parent().unwrap_or(Path::new(""));
        if !parent.as_os_str().is_empty() && !self.entries.contains_key(parent) {
            self.entry(parent)?;
        }
        if !self.entries.contains_key(path) {
            let fix = match self.layers.lookup(path) {
                Some(real) => {
                    let m = fs::symlink_metadata(&real).map_err(|e| ImageError::io(&real, e))?;
                    Fix {
                        uid: m.uid(),
                        gid: m.gid(),
                        mode: m.permissions().mode() & 0o7777,
                        content: m.is_file().then_some(Content::Same(real)),
                    }
                }
                None => Fix {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                    content: None,
                },
            };
            self.entries.insert(path.to_owned(), fix);
        }
        Ok(self.entries.get_mut(path).expect("insérée"))
    }

    /// Ajoute une ligne à `/etc/passwd` ou `/etc/group`, créés au besoin.
    fn account(&mut self, file: &str, uid: u32, line: &str) -> Result<(), ImageError> {
        let old = self.layers.read(file).unwrap_or_default();
        let mut text = String::from_utf8_lossy(&old).into_owned();
        let id = uid.to_string();
        if text.lines().any(|l| l.split(':').nth(2) == Some(&id)) {
            return Ok(());
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text += line;
        let path = place(self.layers, file);
        let fix = self.entry(&path)?;
        if fix.content.is_none() {
            fix.mode = 0o644;
        }
        fix.content = Some(Content::New(text.into_bytes()));
        Ok(())
    }

    fn apply(&mut self, c: &Change) -> Result<(), ImageError> {
        let plain = |p: &str| PathBuf::from(p.trim_start_matches('/'));
        match c {
            Change::User { uid, gid } => {
                // `/tmp` : le seul dossier personnel sûrement inscriptible.
                let line = format!("ruche:x:{uid}:{gid}:ruche:/tmp:/sbin/nologin\n");
                self.account("etc/passwd", *uid, &line)?;
                self.account("etc/group", *gid, &format!("ruche:x:{gid}:\n"))?;
            }
            // Le magasin ne garde ni setuid ni capacités : recopier suffit.
            Change::DropPrivileges(p) => {
                self.entry(&plain(p))?;
            }
            Change::Close(p) => self.entry(&plain(p))?.mode &= !0o002,
            Change::Own { path, uid, gid } => {
                let at = place(self.layers, path);
                let fix = self.entry(&at)?;
                if fix.content.is_none() {
                    (fix.uid, fix.gid) = (*uid, *gid);
                    fix.mode |= 0o700;
                }
            }
            Change::Volume(_) | Change::Tmpfs(_) => {}
        }
        Ok(())
    }

    /// Octets de contenu, au moins.
    fn taille(&self) -> u64 {
        let une = |f: &Fix| match &f.content {
            None => 0,
            Some(Content::New(b)) => b.len() as u64,
            Some(Content::Same(p)) => fs::metadata(p).map_or(0, |m| m.len()),
        };
        self.entries.values().map(une).sum()
    }

    fn write(&self, dest: &Path) -> Result<(), ImageError> {
        let io = |e| ImageError::io(dest, e);
        let mut tar = tar::Builder::new(File::create(dest).map_err(io)?);
        for (path, fix) in &self.entries {
            let mut h = tar::Header::new_gnu();
            h.set_uid(fix.uid.into());
            h.set_gid(fix.gid.into());
            h.set_mode(fix.mode);
            h.set_mtime(0);
            let (kind, size, data): (_, _, Box<dyn Read>) = match &fix.content {
                None => (tar::EntryType::Directory, 0, Box::new(io::empty())),
                Some(Content::New(b)) => (
                    tar::EntryType::Regular,
                    b.len() as u64,
                    Box::new(Cursor::new(b)),
                ),
                Some(Content::Same(real)) => {
                    let f = File::open(real).map_err(|e| ImageError::io(real, e))?;
                    let n = f.metadata().map_err(|e| ImageError::io(real, e))?.len();
                    (tar::EntryType::Regular, n, Box::new(f))
                }
            };
            h.set_entry_type(kind);
            h.set_size(size);
            tar.append_data(&mut h, path, data).map_err(io)?;
        }
        let f = tar.into_inner().map_err(io)?;
        f.sync_all().map_err(io)
    }
}

/// Fabrique l'image corrigée dans le magasin et rend son empreinte.
///
/// `source` doit déjà être en magasin. Personne n'a encore le droit de s'en
/// servir : voir [`ImageStore::grant`].
pub fn harden(
    store: &ImageStore,
    source: &ImageRef,
    changes: &[Change],
) -> Result<String, ImageError> {
    let absent = || ImageError::InvalidReference(format!("{} : absente", source.reference));
    let _busy = store.busy();
    let layers = store.cached(&source.digest).ok_or_else(absent)?;
    let base = store.load_record(&source.digest).ok_or_else(absent)?;
    let mut correction = Correction {
        layers: &layers,
        entries: BTreeMap::new(),
    };
    for c in changes {
        correction.apply(c)?;
    }
    let read = |digest: &str| -> Result<Value, ImageError> {
        let path = store.blob_path(digest).ok_or_else(absent)?;
        let bytes = fs::read(&path).map_err(|e| ImageError::io(&path, e))?;
        serde_json::from_slice(&bytes).map_err(|e| ImageError::io(&path, e.into()))
    };

    let blob = tempfile_in(&store.tmp_dir());
    // L'archive reste, à côté de la couche.
    let besoin = correction.taille().saturating_mul(2);
    let added = store
        .loger(besoin)
        .and_then(|_| correction.write(&blob))
        .and_then(|()| add_layer(store, &blob));
    let _ = fs::remove_file(&blob);
    let (layer, size) = added.map_err(|e| e.pour(&source.reference))?;

    let mut config = read(&base.config)?;
    let mut faites = base.faites_ici(&config);
    faites.push(layer.clone());
    settings(&mut config, source, &layers, changes);
    push(&mut config["rootfs"]["diff_ids"], json!(layer));
    if config["history"].is_array() {
        push(&mut config["history"], json!({"created_by": HISTOIRE}));
    }
    let config = serde_json::to_vec(&config).expect("sérialisable");

    let mut manifest = read(&base.manifest)?;
    let docker = manifest["mediaType"]
        .as_str()
        .is_some_and(|m| m.contains("docker"));
    let media = match docker {
        true => "application/vnd.docker.image.rootfs.diff.tar",
        false => "application/vnd.oci.image.layer.v1.tar",
    };
    let descriptor = json!({ "mediaType": media, "digest": layer, "size": size });
    push(&mut manifest["layers"], descriptor);
    manifest["config"]["size"] = json!(config.len());
    let config = store.put_blob(&config)?;
    manifest["config"]["digest"] = json!(config);
    let digest = store.put_blob(&serde_json::to_vec(&manifest).expect("sérialisable"))?;

    let mut all = base.layers;
    all.push(layer);
    store.update_record(&digest, |old| {
        // Déjà fabriquée : ses namespaces et sa liste de paquets restent.
        let mut rec = old.unwrap_or(ImageRecord {
            manifest: digest.clone(),
            config,
            layers: all,
            sbom: None,
            local: Some(Default::default()),
            faites: vec![],
        });
        rec.faites = faites;
        rec
    })?;
    Ok(digest)
}

fn push(list: &mut Value, item: Value) {
    match list.as_array_mut() {
        Some(l) => l.push(item),
        None => *list = json!([item]),
    }
}

/// Utilisateur et étiquettes.
fn settings(root: &mut Value, source: &ImageRef, layers: &RootfsLayers, changes: &[Change]) {
    if !root["config"].is_object() {
        root["config"] = json!({});
    }
    let mut lists = [LABEL_TMPFS, LABEL_VOLUMES].map(|l| declared(&layers.config, l));
    for c in changes {
        match c {
            Change::User { uid, gid } => {
                root["config"]["User"] = json!(format!("{uid}:{gid}"));
            }
            Change::Tmpfs(p) => lists[0].push(p.clone()),
            Change::Volume(p) => lists[1].push(p.clone()),
            _ => {}
        }
    }
    let labels = &mut root["config"]["Labels"];
    if !labels.is_object() {
        *labels = json!({});
    }
    for (label, mut list) in [LABEL_TMPFS, LABEL_VOLUMES].into_iter().zip(lists) {
        if !list.is_empty() {
            list.sort();
            labels[label] = json!(list.join(","));
        }
    }
    // Une image déjà durcie garde la mention de la première origine.
    if source.registry != LOCAL {
        labels[LABEL_SOURCE] = json!(source.reference);
    }
}

/// Range l'archive et la décompresse ; rend empreinte et taille.
fn add_layer(store: &ImageStore, blob: &Path) -> Result<(String, u64), ImageError> {
    let io = |e| ImageError::io(blob, e);
    let mut hasher = Sha256::new();
    let mut f = File::open(blob).map_err(io)?;
    let size = io::copy(&mut f, &mut HashWriter(&mut hasher)).map_err(io)?;
    let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
    store.install_layer(blob, &digest)?;
    // Gardée : aucun registre ne pourrait la redonner.
    let kept = store.blob_path(&digest).expect("empreinte bien formée");
    fs::rename(blob, &kept).map_err(|e| ImageError::io(&kept, e))?;
    Ok((digest, size))
}

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
