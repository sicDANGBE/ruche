//! Images faites ici, dans une sauvegarde : un tar qui ne contient que ce
//! qu'aucun registre ne redonnerait.
//!
//! ```text
//! images/<hex>.json   projets qui peuvent s'en servir, et couches jointes
//! blobs/<hex>         manifeste, configuration, couches ajoutées ici
//! ```
//!
//! Les couches de l'image d'origine n'y sont pas : [`completer`] les tire de
//! nouveau, sous la même empreinte.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use ruche_config::ImageRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::store::{ImageRecord, tempfile_in};
use crate::{ImageError, ImageStore, LABEL_SOURCE, LOCAL, Puller, digest_hex, ensure};

const IMAGES: &str = "images/";
const BLOBS: &str = "blobs/";
/// Plus gros texte lu : fiche, manifeste ou configuration.
const MAX_TEXTE: u64 = 16 << 20;

/// Images faites ici que des services emploient.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Locales {
    /// Empreintes de celles qui sont en magasin.
    pub presentes: BTreeSet<String>,
    /// Références déclarées que ce magasin n'a pas.
    pub absentes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fiche {
    namespaces: BTreeSet<String>,
    /// Couches jointes : les autres viennent du registre.
    couches: Vec<String>,
}

fn refus(quoi: impl std::fmt::Display) -> ImageError {
    ImageError::Sauvegarde(quoi.to_string())
}

/// Erreur du tube ou du fichier où la sauvegarde s'écrit.
fn sortie(e: io::Error) -> ImageError {
    ImageError::io("sauvegarde", e)
}

/// Couches et configuration d'un manifeste.
fn lire_manifeste(octets: &[u8]) -> Option<(Vec<String>, String)> {
    let m: Value = serde_json::from_slice(octets).ok()?;
    let nom = |v: &Value| {
        let d = v["digest"].as_str().filter(|d| digest_hex(d).is_some());
        d.map(str::to_owned)
    };
    let couches = m["layers"].as_array()?.iter().map(nom);
    Some((couches.collect::<Option<_>>()?, nom(&m["config"])?))
}

/// Fichiers en attente, effacés s'ils n'ont pas trouvé leur place.
#[derive(Default)]
struct Attente(BTreeMap<String, PathBuf>);

impl Drop for Attente {
    fn drop(&mut self) {
        for p in self.0.values() {
            let _ = fs::remove_file(p);
        }
    }
}

impl Attente {
    fn texte(&self, digest: &str) -> Result<Vec<u8>, ImageError> {
        let absent = || refus(format!("{digest} n'y est pas"));
        let p = self.0.get(digest).ok_or_else(absent)?;
        let io = |e| ImageError::io(p, e);
        if fs::metadata(p).map_err(io)?.len() > MAX_TEXTE {
            return Err(refus(format!("{digest} est trop gros")));
        }
        fs::read(p).map_err(io)
    }
}

/// Une image de la sauvegarde, vérifiée.
struct Reprise {
    fiche: Fiche,
    couches: Vec<String>,
    config: String,
}

impl ImageStore {
    /// Images faites ici que ces services déclarent, ou avec lesquelles ils ont
    /// démarré en dernier. Leurs noms sont ceux de [`ImageStore::started`].
    pub fn locales(&self, services: &BTreeMap<String, ImageRef>) -> Result<Locales, ImageError> {
        let versions = self.versions()?.unwrap_or_default();
        let ici = |d: &str| self.load_record(d).is_some_and(|r| r.local.is_some());
        let mut l = Locales::default();
        for (service, image) in services {
            if ici(&image.digest) {
                l.presentes.insert(image.digest.clone());
            } else if image.registry == LOCAL {
                l.absentes.push(image.reference.clone());
            }
            let derniere = versions.get(service).and_then(|v| v.first());
            l.presentes.extend(derniere.filter(|d| ici(d)).cloned());
        }
        Ok(l)
    }

    /// Écrit ces images faites ici dans `vers`. Le même contenu donne toujours
    /// les mêmes octets.
    pub fn exporter(&self, images: &BTreeSet<String>, vers: impl Write) -> Result<(), ImageError> {
        let _busy = self.busy();
        let mut tar = tar::Builder::new(vers);
        let mut entree = |nom: String, taille: u64, contenu: &mut dyn Read| {
            let mut h = tar::Header::new_gnu();
            h.set_size(taille);
            h.set_mode(0o600);
            h.set_mtime(0);
            tar.append_data(&mut h, nom, contenu).map_err(sortie)
        };
        let mut faits = BTreeSet::new();
        for digest in images {
            let absente = || ImageError::LocalMissing(digest.clone());
            let chemin = |d: &str| self.blob_path(d).ok_or_else(absente);
            let rec = self.load_record(digest).ok_or_else(absente)?;
            let namespaces = rec.local.ok_or_else(absente)?;
            let mut couches = Vec::new();
            for c in rec.layers {
                // Seule une couche faite ici garde son archive.
                if chemin(&c)?.is_file() {
                    couches.push(c);
                }
            }
            for d in [&rec.manifest, &rec.config].into_iter().chain(&couches) {
                if !faits.insert(d.clone()) {
                    continue;
                }
                let p = chemin(d)?;
                let io = |e| ImageError::io(&p, e);
                let mut f = File::open(&p).map_err(io)?;
                let taille = f.metadata().map_err(io)?.len();
                let hex = digest_hex(d).ok_or_else(absente)?;
                entree(format!("{BLOBS}{hex}"), taille, &mut f)?;
            }
            let fiche = Fiche {
                namespaces,
                couches,
            };
            let fiche = serde_json::to_vec(&fiche).expect("sérialisable");
            let hex = digest_hex(digest).ok_or_else(absente)?;
            let nom = format!("{IMAGES}{hex}.json");
            entree(nom, fiche.len() as u64, &mut &fiche[..])?;
        }
        tar.into_inner().and_then(|mut v| v.flush()).map_err(sortie)
    }

    /// Remet en magasin les images d'une sauvegarde, qui doit contenir celles-ci
    /// et pas d'autres. Tout est lu et vérifié avant que la première ne soit
    /// posée. Il leur manque encore les couches d'origine : voir [`completer`].
    pub fn importer(&self, de: impl Read, attendues: &BTreeSet<String>) -> Result<(), ImageError> {
        let _busy = self.busy();
        let (mut blobs, mut fiches) = (Attente::default(), BTreeMap::new());
        let mut tar = tar::Archive::new(de);
        for e in tar.entries().map_err(refus)? {
            let mut e = e.map_err(refus)?;
            let nom = e.path().map_err(refus)?.to_string_lossy().into_owned();
            let inattendu = || refus(format!("fichier inattendu `{nom}`"));
            if e.header().entry_type() != tar::EntryType::Regular {
                return Err(inattendu());
            }
            let image = nom.strip_prefix(IMAGES);
            let image = image.and_then(|n| n.strip_suffix(".json"));
            let hex = image.or(nom.strip_prefix(BLOBS)).ok_or_else(inattendu)?;
            let digest = format!("sha256:{hex}");
            if digest_hex(&digest).is_none() {
                return Err(inattendu());
            }
            if image.is_some() {
                let mut texte = Vec::new();
                let lu = (&mut e).take(MAX_TEXTE + 1).read_to_end(&mut texte);
                lu.map_err(refus)?;
                let fiche: Fiche = serde_json::from_slice(&texte).map_err(refus)?;
                if fiches.insert(digest, fiche).is_some() {
                    return Err(inattendu());
                }
            } else {
                if blobs.0.contains_key(&digest) {
                    return Err(inattendu());
                }
                self.recevoir(&mut e, digest, &mut blobs)?;
            }
        }
        // Ce qui l'envoie peut encore échouer après la dernière image.
        io::copy(&mut tar.into_inner(), &mut io::sink()).map_err(refus)?;
        if !fiches.keys().eq(attendues) {
            return Err(refus("ce ne sont pas celles que la copie annonce"));
        }
        let mut images = BTreeMap::new();
        for (digest, fiche) in fiches {
            let bancale = || refus(format!("{digest} : manifeste illisible"));
            let (couches, config) = lire_manifeste(&blobs.texte(&digest)?).ok_or_else(bancale)?;
            blobs.texte(&config)?;
            for c in &fiche.couches {
                if !couches.contains(c) || !blobs.0.contains_key(c) {
                    return Err(refus(format!("{digest} : couche {c} absente")));
                }
            }
            let r = Reprise {
                fiche,
                couches,
                config,
            };
            images.insert(digest, r);
        }
        self.poser(images, blobs)
    }

    /// Range un contenu en attente, si c'est bien celui de `digest`.
    fn recevoir(
        &self,
        de: &mut impl Read,
        digest: String,
        blobs: &mut Attente,
    ) -> Result<(), ImageError> {
        let tmp = tempfile_in(&self.tmp_dir());
        blobs.0.insert(digest.clone(), tmp.clone());
        let io = |e| ImageError::io(&tmp, e);
        let mut f = File::create(&tmp).map_err(io)?;
        let mut somme = Sha256::new();
        let mut tampon = vec![0; 64 << 10];
        loop {
            let n = match de.read(&mut tampon) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(refus(e)),
            };
            somme.update(&tampon[..n]);
            f.write_all(&tampon[..n]).map_err(io)?;
        }
        f.sync_all().map_err(io)?;
        match format!("sha256:{}", hex::encode(somme.finalize())) == digest {
            true => Ok(()),
            false => Err(refus(format!("{digest} est abîmé"))),
        }
    }

    fn poser(
        &self,
        images: BTreeMap<String, Reprise>,
        mut blobs: Attente,
    ) -> Result<(), ImageError> {
        for r in images.values() {
            for c in &r.fiche.couches {
                self.install_layer(&blobs.0[c], c)?;
            }
        }
        while let Some((digest, tmp)) = blobs.0.pop_first() {
            let place = self.blob_path(&digest).expect("vérifiée");
            fs::rename(&tmp, &place).map_err(|e| ImageError::io(&place, e))?;
        }
        // L'enregistrement en dernier : sans lui, le reste ne sert à rien.
        for (digest, r) in &images {
            self.update_record(digest, |avant| {
                let mut rec = avant.unwrap_or(ImageRecord {
                    manifest: digest.clone(),
                    config: r.config.clone(),
                    layers: r.couches.clone(),
                    sbom: None,
                    local: None,
                });
                let droits = rec.local.get_or_insert_default();
                droits.extend(r.fiche.namespaces.iter().cloned());
                rec
            })?;
        }
        Ok(())
    }
}

/// Tire de nouveau les couches d'origine d'une image remise en magasin.
pub async fn completer(
    digest: &str,
    store: &ImageStore,
    puller: &Puller,
) -> Result<(), ImageError> {
    if store.cached(digest).is_some() {
        return Ok(());
    }
    let absente = || ImageError::LocalMissing(digest.to_owned());
    let rec = store.load_record(digest).ok_or_else(absente)?;
    let config = store.blob_path(&rec.config).ok_or_else(absente)?;
    let config = fs::read(&config).map_err(|e| ImageError::io(&config, e))?;
    let config: Value = serde_json::from_slice(&config).unwrap_or_default();
    let origine = config["config"]["Labels"][LABEL_SOURCE].as_str();
    let origine: ImageRef = (origine.and_then(|o| o.parse().ok())).ok_or_else(absente)?;
    ensure(
        &origine,
        std::slice::from_ref(&origine.registry),
        store,
        puller,
    )
    .await?;
    store.cached(digest).map(drop).ok_or_else(absente)
}
