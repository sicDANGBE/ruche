//! Images faites ici, dans une sauvegarde : un tar.
//!
//! ```text
//! blobs/<hex>         manifeste, configuration, couches
//! images/<hex>.json   projets qui peuvent s'en servir, couches, ce qui manque
//! ```
//!
//! Ruche ne garde l'archive des couches qu'il tire d'un registre que pour les images
//! faites ici ([`crate::garder_archives`]), et ne peut pas la refaire : le dossier
//! décompressé a perdu dates, droits spéciaux et compression, son empreinte serait
//! autre. S'il en manque, la fiche nomme ces couches et l'image d'origine ;
//! [`completer`] les tire de nouveau.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use ruche_config::ImageRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::pull::tirer_archives;
use crate::store::{ImageRecord, tempfile_in};
use crate::{ImageError, ImageStore, LABEL_SOURCE, LOCAL, Puller, digest_hex};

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

/// Ce qu'une sauvegarde a rendu, par empreinte d'image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reprises {
    /// Prêtes à servir.
    pub rendues: BTreeSet<String>,
    /// En magasin, mais des couches manquent : voir [`completer`].
    pub incompletes: BTreeMap<String, Incomplete>,
    /// Pas reprises, et pourquoi.
    pub refusees: BTreeMap<String, String>,
}

/// Image dont l'archive de certaines couches n'était pas sur la machine copiée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incomplete {
    /// Empreintes de ces couches.
    pub manquantes: Vec<String>,
    /// Celles d'entre elles que `ruche harden` avait faites : aucun registre ne les
    /// redonnera, l'image est à refaire.
    pub perdues: Vec<String>,
    /// Image d'origine, dont le registre peut les redonner.
    pub origine: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fiche {
    namespaces: BTreeSet<String>,
    /// Toutes celles du manifeste, dans son ordre.
    couches: Vec<String>,
    /// Celles qui ne sont pas jointes : l'image n'est pas rendable telle quelle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    manquantes: Vec<String>,
    /// Celles que `ruche harden` a faites.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    faites: Vec<String>,
    /// Image d'origine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origine: Option<String>,
    /// Image abîmée sur la machine copiée : pourquoi elle est écartée.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ecartee: Option<String>,
}

impl Fiche {
    /// Couches qui ne sont pas jointes : faites ici et perdues, puis d'un registre.
    fn absentes(&self) -> (Vec<String>, Vec<String>) {
        let toutes = self.manquantes.iter().cloned();
        toutes.partition(|c| self.faites.contains(c))
    }
}

/// Début d'une empreinte, assez long pour la reconnaître.
fn court(digest: &str) -> &str {
    digest.get(..19).unwrap_or(digest)
}

fn empreinte(somme: Sha256) -> String {
    format!("sha256:{}", hex::encode(somme.finalize()))
}

/// Un fichier du magasin en route vers la sauvegarde, dont l'empreinte se calcule
/// au passage. L'archive annonce sa taille d'avance : ce qu'il ne donne pas est
/// remplacé par des zéros, pour que la suite reste lisible.
struct Passage {
    f: File,
    reste: u64,
    somme: Sha256,
    erreur: Option<io::Error>,
}

impl Read for Passage {
    fn read(&mut self, tampon: &mut [u8]) -> io::Result<usize> {
        let max = usize::try_from(self.reste).map_or(tampon.len(), |r| r.min(tampon.len()));
        let tampon = &mut tampon[..max];
        let mut n = 0;
        if self.erreur.is_none() && max > 0 {
            n = match self.f.read(tampon) {
                Ok(0) => {
                    self.erreur = Some(io::ErrorKind::UnexpectedEof.into());
                    0
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                Err(e) => {
                    self.erreur = Some(e);
                    0
                }
            };
            self.somme.update(&tampon[..n]);
        }
        if n == 0 {
            tampon.fill(0);
            n = max;
        }
        self.reste -= n as u64;
        Ok(n)
    }
}

/// La sauvegarde en cours d'écriture.
struct Envoi<W: Write> {
    tar: tar::Builder<W>,
    /// Contenus déjà écrits ; faux s'ils étaient abîmés.
    faits: BTreeMap<String, bool>,
}

impl<W: Write> Envoi<W> {
    fn entree(&mut self, nom: String, taille: u64, contenu: impl Read) -> Result<(), ImageError> {
        let mut h = tar::Header::new_gnu();
        h.set_size(taille);
        h.set_mode(0o600);
        h.set_mtime(0);
        self.tar.append_data(&mut h, nom, contenu).map_err(sortie)
    }

    fn blob(&mut self, digest: &str, taille: u64, contenu: impl Read) -> Result<(), ImageError> {
        let hex = digest_hex(digest).unwrap_or_default();
        self.entree(format!("{BLOBS}{hex}"), taille, contenu)
    }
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

/// Contenu reçu, dans un fichier provisoire.
struct Recu {
    fichier: PathBuf,
    /// Son empreinte est la bonne.
    bon: bool,
}

/// Contenus en attente, effacés s'ils n'ont pas trouvé leur place, et empreintes
/// de ceux qui l'ont trouvée.
#[derive(Default)]
struct Attente(BTreeMap<String, Recu>, BTreeSet<String>);

impl Drop for Attente {
    fn drop(&mut self) {
        for r in self.0.values() {
            let _ = fs::remove_file(&r.fichier);
        }
    }
}

/// Image dont celle-ci est tirée, d'après sa configuration.
fn origine(config: &[u8]) -> Option<String> {
    let config: Value = serde_json::from_slice(config).ok()?;
    let origine = config["config"]["Labels"][LABEL_SOURCE].as_str();
    origine.map(str::to_owned)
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
            let gardees = versions.get(service).into_iter().flatten();
            l.presentes.extend(gardees.filter(|d| ici(d)).cloned());
        }
        Ok(l)
    }

    /// Écrit ces images faites ici dans `vers`, et rend ce qui n'allait pas. Une
    /// image abîmée est écartée, sans toucher aux autres. Le même contenu donne
    /// toujours les mêmes octets.
    pub fn exporter(
        &self,
        images: &BTreeSet<String>,
        vers: impl Write,
    ) -> Result<Vec<String>, ImageError> {
        let _busy = self.busy();
        let mut envoi = Envoi {
            tar: tar::Builder::new(vers),
            faits: BTreeMap::new(),
        };
        let mut alertes = Vec::new();
        for digest in images {
            let fiche = self.joindre(digest, &mut envoi)?;
            let nom = court(digest);
            if let Some(raison) = &fiche.ecartee {
                alertes.push(format!("image `{nom}` abîmée, pas copiée : {raison}"));
            }
            let (perdues, tirees) = fiche.absentes();
            let liste = |l: &[String]| l.iter().map(|c| court(c)).collect::<Vec<_>>().join(", ");
            if !perdues.is_empty() {
                alertes.push(format!(
                    "image `{nom}` incomplète : couche faite ici et perdue, qu'aucun registre n'a : {} ; relancez le même `ruche harden`",
                    liste(&perdues)
                ));
            }
            if !tirees.is_empty() {
                let ou = match &fiche.origine {
                    Some(o) => format!("sans le registre de `{o}`"),
                    None => "de cette copie".into(),
                };
                alertes.push(format!(
                    "image `{nom}` non rendable {ou} : l'archive de ces couches n'est pas sur cette machine : {} ; relancez le même `ruche harden` pour les garder",
                    liste(&tirees)
                ));
            }
            let fiche = serde_json::to_vec(&fiche).expect("sérialisable");
            let hex = digest_hex(digest).unwrap_or_default();
            envoi.entree(
                format!("{IMAGES}{hex}.json"),
                fiche.len() as u64,
                &fiche[..],
            )?;
        }
        let fini = envoi.tar.into_inner().and_then(|mut v| v.flush());
        fini.map_err(sortie)?;
        Ok(alertes)
    }

    /// Envoie ce qu'une image a dans le magasin. L'erreur : la sauvegarde ne
    /// s'écrit plus.
    fn joindre<W: Write>(&self, digest: &str, envoi: &mut Envoi<W>) -> Result<Fiche, ImageError> {
        let ecartee = |raison: String| Fiche {
            ecartee: Some(raison),
            ..Fiche::default()
        };
        let rec = self.load_record(digest).unwrap_or_default();
        let Some(namespaces) = rec.local.clone() else {
            return Ok(ecartee("elle n'est plus dans le magasin".into()));
        };
        let lus = self.texte(digest).and_then(|manifeste| {
            let illisible = || format!("{} : manifeste illisible", court(digest));
            let (couches, config) = lire_manifeste(&manifeste).ok_or_else(illisible)?;
            let contenu = self.texte(&config)?;
            Ok((manifeste, couches, config, contenu))
        });
        let (manifeste, couches, config, contenu) = match lus {
            Ok(l) => l,
            Err(e) => return Ok(ecartee(e)),
        };
        let mut manquantes: Vec<String> = Vec::new();
        for c in &couches {
            match self.couche(c, envoi)? {
                Ok(true) => {}
                Ok(false) if manquantes.contains(c) => {}
                Ok(false) => manquantes.push(c.clone()),
                Err(e) => return Ok(ecartee(e)),
            }
        }
        let origine = origine(&contenu);
        let lue = serde_json::from_slice(&contenu).unwrap_or_default();
        let faites = rec.faites_ici(&lue);
        for (d, octets) in [(digest, manifeste), (&config, contenu)] {
            if envoi.faits.insert(d.to_owned(), true).is_none() {
                envoi.blob(d, octets.len() as u64, &octets[..])?;
            }
        }
        Ok(Fiche {
            namespaces,
            couches,
            manquantes,
            faites,
            origine,
            ecartee: None,
        })
    }

    /// Manifeste ou configuration, vérifié.
    fn texte(&self, digest: &str) -> Result<Vec<u8>, String> {
        let rate = |e: &dyn std::fmt::Display| format!("{} : {e}", court(digest));
        let p = self.blob_path(digest).ok_or_else(|| rate(&"empreinte"))?;
        let mut octets = Vec::new();
        File::open(p)
            .and_then(|f| f.take(MAX_TEXTE + 1).read_to_end(&mut octets))
            .map_err(|e| rate(&e))?;
        if octets.len() as u64 > MAX_TEXTE {
            return Err(rate(&"trop gros"));
        }
        match empreinte(Sha256::new_with_prefix(&octets)) == digest {
            true => Ok(octets),
            false => Err(rate(&"contenu changé")),
        }
    }

    /// Envoie l'archive d'une couche ; faux si elle n'est pas ici. L'erreur du
    /// dedans : elle est abîmée.
    fn couche<W: Write>(
        &self,
        digest: &str,
        envoi: &mut Envoi<W>,
    ) -> Result<Result<bool, String>, ImageError> {
        let rate = |e: &dyn std::fmt::Display| Ok(Err(format!("couche {} : {e}", court(digest))));
        match envoi.faits.get(digest) {
            Some(true) => return Ok(Ok(true)),
            Some(false) => return rate(&"contenu changé"),
            None => {}
        }
        let Some(p) = self.blob_path(digest) else {
            return rate(&"empreinte");
        };
        let ouvert = File::open(p).and_then(|f| Ok((f.metadata()?.len(), f)));
        let (taille, f) = match ouvert {
            Ok(o) => o,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Ok(false)),
            Err(e) => return rate(&e),
        };
        let mut passage = Passage {
            f,
            reste: taille,
            somme: Sha256::new(),
            erreur: None,
        };
        envoi.blob(digest, taille, &mut passage)?;
        let bonne = passage.erreur.is_none() && empreinte(passage.somme) == digest;
        envoi.faits.insert(digest.to_owned(), bonne);
        match (bonne, passage.erreur) {
            (true, _) => Ok(Ok(true)),
            (_, Some(e)) => rate(&e),
            _ => rate(&"contenu changé"),
        }
    }

    /// Remet en magasin les images d'une sauvegarde, qui annonce celles-ci et pas
    /// d'autres. Une image abîmée est refusée, les autres sont reprises. L'erreur :
    /// l'archive elle-même ne se lit pas, et rien n'est écrit.
    pub fn importer(
        &self,
        de: impl Read,
        attendues: &BTreeSet<String>,
    ) -> Result<Reprises, ImageError> {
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
                let fiche = serde_json::from_slice::<Fiche>(&texte);
                let fiche = fiche.map_err(|e| format!("fiche illisible : {e}"));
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
        if !fiches.keys().all(|d| attendues.contains(d)) {
            return Err(refus("ce ne sont pas celles que la copie annonce"));
        }
        let mut r = Reprises::default();
        for digest in attendues {
            let fiche = fiches.remove(digest);
            let fiche = fiche.unwrap_or_else(|| Err("annoncée, mais absente".into()));
            let posee = fiche.and_then(|f| self.reprendre(digest, f, &mut blobs));
            match posee {
                Err(e) => drop(r.refusees.insert(digest.clone(), e)),
                Ok(_) if self.cached(digest).is_some() => {
                    r.rendues.insert(digest.clone());
                }
                Ok(i) => drop(r.incompletes.insert(digest.clone(), i)),
            }
        }
        Ok(r)
    }

    /// Range un contenu en attente, et note si ce n'est pas celui de `digest`.
    fn recevoir(
        &self,
        de: &mut impl Read,
        digest: String,
        blobs: &mut Attente,
    ) -> Result<(), ImageError> {
        let tmp = tempfile_in(&self.tmp_dir());
        let recu = blobs.0.entry(digest.clone()).or_insert(Recu {
            fichier: tmp.clone(),
            bon: false,
        });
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
        recu.bon = empreinte(somme) == digest;
        Ok(())
    }

    /// Vérifie une image de la sauvegarde, puis la pose.
    fn reprendre(
        &self,
        digest: &str,
        fiche: Fiche,
        blobs: &mut Attente,
    ) -> Result<Incomplete, String> {
        if let Some(raison) = fiche.ecartee {
            return Err(format!("déjà abîmée sur la machine copiée : {raison}"));
        }
        let manifeste = lire_manifeste(&self.attendu(digest, blobs)?);
        let (couches, config) = manifeste.ok_or("manifeste illisible")?;
        self.attendu(&config, blobs)?;
        if fiche.couches != couches {
            return Err("ses couches ne sont pas celles du manifeste".into());
        }
        let jointes = || couches.iter().filter(|c| !fiche.manquantes.contains(c));
        for c in jointes() {
            self.lieu(c, blobs)?;
        }
        for c in jointes() {
            let pose = self.install_layer(&self.lieu(c, blobs)?, c);
            pose.map_err(|e| e.pour(digest).to_string())?;
        }
        for d in [digest, &config]
            .into_iter()
            .chain(jointes().map(String::as_str))
        {
            if let Some(recu) = blobs.0.get(d) {
                let place = self.blob_path(d).ok_or("empreinte")?;
                fs::rename(&recu.fichier, &place)
                    .map_err(|e| ImageError::io(&place, e).to_string())?;
                blobs.0.remove(d);
                blobs.1.insert(d.to_owned());
            }
        }
        let (perdues, _) = fiche.absentes();
        // L'enregistrement en dernier : sans lui, le reste ne sert à rien.
        let note = self.update_record(digest, |avant| {
            let mut rec = avant.unwrap_or(ImageRecord {
                manifest: digest.to_owned(),
                config,
                layers: couches,
                sbom: None,
                local: None,
                faites: fiche.faites,
            });
            let droits = rec.local.get_or_insert_default();
            droits.extend(fiche.namespaces);
            rec
        });
        note.map_err(|e| e.to_string())?;
        Ok(Incomplete {
            manquantes: fiche.manquantes,
            perdues,
            origine: fiche.origine,
        })
    }

    /// Où est ce contenu : en attente, ou déjà posé avec une image précédente.
    fn lieu(&self, digest: &str, blobs: &Attente) -> Result<PathBuf, String> {
        match blobs.0.get(digest) {
            Some(r) if r.bon => Ok(r.fichier.clone()),
            Some(_) => Err(format!("{} est abîmé", court(digest))),
            None if blobs.1.contains(digest) => {
                self.blob_path(digest).ok_or_else(|| "empreinte".into())
            }
            None => Err(format!("{} n'y est pas", court(digest))),
        }
    }

    /// Texte de la sauvegarde : manifeste ou configuration.
    fn attendu(&self, digest: &str, blobs: &Attente) -> Result<Vec<u8>, String> {
        let p = self.lieu(digest, blobs)?;
        let mut octets = Vec::new();
        File::open(&p)
            .and_then(|f| f.take(MAX_TEXTE + 1).read_to_end(&mut octets))
            .map_err(|e| ImageError::io(&p, e).to_string())?;
        match octets.len() as u64 > MAX_TEXTE {
            true => Err(format!("{} est trop gros", court(digest))),
            false => Ok(octets),
        }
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
    let origine = origine(&config).and_then(|o| o.parse().ok());
    let origine: ImageRef = origine.ok_or_else(absente)?;
    // Gardées : l'image se copiera entière à son tour.
    tirer_archives(&rec, &origine, store, puller).await?;
    for couche in rec.layers {
        let archive = store.blob_path(&couche).filter(|p| p.is_file());
        let archive = archive.ok_or_else(absente)?;
        let magasin = store.clone();
        let pose = tokio::task::spawn_blocking(move || magasin.install_layer(&archive, &couche));
        pose.await
            .map_err(|e| ImageError::io(digest, io::Error::other(e)))?
            .map_err(|e| e.pour(digest))?;
    }
    store.cached(digest).map(drop).ok_or_else(absente)
}
