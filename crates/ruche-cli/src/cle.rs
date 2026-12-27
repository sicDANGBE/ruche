//! `ruche cle` : la clé qui prouve qui l'on est à une machine distante.
//!
//! Sur le disque, elle est chiffrée par une phrase de passe. Une fois ouverte,
//! elle reste 8 heures dans le dossier de session, en mémoire et lisible par
//! ce seul compte.

use std::io::{ErrorKind, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use data_encoding::BASE64URL_NOPAD;
use ruche_core::CleAdmin;
use ruche_lien::Identite;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::mfa::{read_hidden, saisir};

/// Durée pendant laquelle une clé ouverte ne redemande pas sa phrase.
const OUVERTE: u64 = 8 * 3600;
/// Phrase de passe : longueur minimale, en caractères.
const LONGUEUR: usize = 12;
/// Argon2id : 64 Mio et 3 passes par essai de phrase.
const MEMOIRE: u32 = 64 * 1024;
const PASSES: u32 = 3;

/// Actions sur la clé.
#[derive(Debug, clap::Subcommand)]
pub enum CleAction {
    /// Crée votre clé, protégée par une phrase de passe.
    ///
    /// Affiche sa partie publique, à déclarer dans `cles` de votre `personne`.
    /// Créez-en une seconde, de secours, sur une clé USB à ranger ailleurs :
    /// `ruche --cle /media/usb/ruche.cle cle creer`.
    Creer,
    /// Ouvre la clé pour 8 heures, par exemple avant un script.
    Ouvrir,
    /// Referme la clé tout de suite.
    Fermer,
}

/// Erreur avec son code et quoi faire.
#[derive(Debug)]
pub(crate) struct Refus {
    code: &'static str,
    msg: String,
    aide: String,
}

impl Refus {
    pub(crate) fn new(code: &'static str, msg: impl Into<String>, aide: impl Into<String>) -> Self {
        Refus {
            code,
            msg: msg.into(),
            aide: aide.into(),
        }
    }

    pub(crate) fn dire(&self) -> ExitCode {
        eprintln!("{self}");
        ExitCode::FAILURE
    }
}

impl std::fmt::Display for Refus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "error[{}]: {}\n   = aide : {}",
            self.code, self.msg, self.aide
        )
    }
}

/// `~/.config/ruche`.
pub(crate) fn dossier() -> Result<PathBuf, Refus> {
    let var = |n: &str| {
        std::env::var_os(n)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    var("XDG_CONFIG_HOME")
        .or_else(|| Some(var("HOME")?.join(".config")))
        .map(|d| d.join("ruche"))
        .ok_or_else(|| {
            Refus::new(
                "R1610",
                "dossier personnel inconnu",
                "définissez la variable HOME",
            )
        })
}

/// Fichier de clé choisi, ou celui par défaut.
pub(crate) fn fichier(choisi: Option<&Path>) -> Result<PathBuf, Refus> {
    match choisi {
        Some(f) => Ok(f.to_owned()),
        None => Ok(dossier()?.join("cle.json")),
    }
}

/// Crée un fichier à nous seuls, qui ne doit pas exister.
fn ecrire_neuf(f: &Path, texte: &[u8]) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    let mut o = o.write(true).create_new(true).mode(0o600).open(f)?;
    o.write_all(texte)?;
    o.sync_all()
}

fn hasard<const N: usize>() -> Result<[u8; N], Refus> {
    let mut b = [0; N];
    getrandom::fill(&mut b)
        .map_err(|e| Refus::new("R1610", format!("tirage impossible : {e}"), "réessayez"))?;
    Ok(b)
}

fn chiffre(phrase: &str, sel: &[u8]) -> Option<XChaCha20Poly1305> {
    let p = Params::new(MEMOIRE, PASSES, 1, Some(32)).ok()?;
    let mut k = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, p)
        .hash_password_into(phrase.as_bytes(), sel, &mut *k)
        .ok()?;
    XChaCha20Poly1305::new_from_slice(&*k).ok()
}

fn publique(moi: &Identite) -> CleAdmin {
    CleAdmin::depuis(*moi.cle().octets())
}

fn sceller(moi: &Identite, phrase: &str) -> Result<Value, Refus> {
    let (sel, nonce) = (hasard::<16>()?, hasard::<24>()?);
    let cle = publique(moi).to_string();
    let msg = Payload {
        msg: moi.pkcs8(),
        aad: cle.as_bytes(),
    };
    let scelle = chiffre(phrase, &sel).and_then(|c| c.encrypt(&XNonce::from(nonce), msg).ok());
    let scelle = scelle.ok_or_else(|| {
        Refus::new(
            "R1610",
            "chiffrement de la clé impossible",
            "il faut 64 Mio de mémoire libre",
        )
    })?;
    let b64 = |b: &[u8]| BASE64URL_NOPAD.encode(b);
    Ok(json!({
        "ruche": "cle/1", "publique": cle,
        "sel": b64(&sel), "nonce": b64(&nonce), "scelle": b64(&scelle),
    }))
}

/// Clé sur le disque : sa partie publique se lit sans phrase de passe.
struct Coffre {
    publique: CleAdmin,
    sel: Vec<u8>,
    nonce: [u8; 24],
    scelle: Vec<u8>,
}

fn lire(f: &Path) -> Result<Coffre, Refus> {
    let texte = std::fs::read(f).map_err(|e| match e.kind() {
        ErrorKind::NotFound => Refus::new(
            "R1611",
            format!("aucune clé dans {}", f.display()),
            "créez la vôtre : `ruche cle creer` (autre fichier : `--cle`)",
        ),
        _ => Refus::new(
            "R1611",
            format!("{} : {e}", f.display()),
            "vérifiez ses droits",
        ),
    })?;
    let v: Value = serde_json::from_slice(&texte).unwrap_or_default();
    let b64 = |k: &str| BASE64URL_NOPAD.decode(v[k].as_str()?.as_bytes()).ok();
    let coffre = || {
        (v["ruche"] == "cle/1").then_some(())?;
        Some(Coffre {
            publique: v["publique"].as_str()?.parse().ok()?,
            sel: b64("sel")?,
            nonce: b64("nonce")?.try_into().ok()?,
            scelle: b64("scelle")?,
        })
    };
    coffre().ok_or_else(|| {
        Refus::new(
            "R1611",
            format!(
                "{} n'est pas une clé Ruche, ou elle est abîmée",
                f.display()
            ),
            "servez-vous de la clé de secours : `--cle <fichier>`",
        )
    })
}

impl Coffre {
    fn ouvrir(&self, phrase: &str) -> Option<Identite> {
        let aad = self.publique.to_string();
        let msg = Payload {
            msg: &self.scelle,
            aad: aad.as_bytes(),
        };
        let b = chiffre(phrase, &self.sel)?
            .decrypt(&XNonce::from(self.nonce), msg)
            .ok()?;
        Identite::depuis_pkcs8(b).filter(|i| publique(i) == self.publique)
    }
}

/// Dossier de session, en mémoire, à nous seuls ; `None` s'il n'y en a pas ou
/// si un autre compte peut y entrer.
fn session() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !base.is_absolute() {
        return None;
    }
    let d = base.join("ruche");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
    let m = std::fs::symlink_metadata(&d).ok()?;
    let moi = rustix::process::geteuid().as_raw();
    (m.is_dir() && m.uid() == moi && m.mode() & 0o077 == 0).then_some(d)
}

fn maintenant() -> u64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH);
    d.map_or(0, |d| d.as_secs())
}

fn trace(cle: &CleAdmin) -> Option<PathBuf> {
    Some(session()?.join(format!("{}.ouverte", cle.empreinte())))
}

/// Clé déjà ouverte et encore valable.
fn ouverte(cle: &CleAdmin) -> Option<Identite> {
    let f = trace(cle)?;
    let texte = Zeroizing::new(std::fs::read(&f).ok()?);
    let lue = || {
        let (depuis, pkcs8) = texte.split_at_checked(8)?;
        let age = maintenant().checked_sub(u64::from_be_bytes(depuis.try_into().ok()?))?;
        let moi = Identite::depuis_pkcs8(pkcs8.to_vec())?;
        (age < OUVERTE && publique(&moi) == *cle).then_some(moi)
    };
    let r = lue();
    if r.is_none() {
        let _ = std::fs::remove_file(&f);
    }
    r
}

fn garder(moi: &Identite) -> bool {
    let Some(f) = trace(&publique(moi)) else {
        return false;
    };
    let _ = std::fs::remove_file(&f);
    let mut b = Zeroizing::new(maintenant().to_be_bytes().to_vec());
    b.extend_from_slice(moi.pkcs8());
    ecrire_neuf(&f, &b).is_ok()
}

/// Clé prête à servir. `muet` : ne demande jamais rien, pour l'autocomplétion.
pub(crate) async fn prete(choisi: Option<&Path>, muet: bool) -> Result<Identite, Refus> {
    let f = fichier(choisi)?;
    let coffre = lire(&f)?;
    if let Some(moi) = ouverte(&coffre.publique) {
        return Ok(moi);
    }
    let ferme = || {
        Refus::new(
            "R1612",
            "la clé est fermée",
            "ouvrez-la d'abord : `ruche cle ouvrir` (phrase de passe sur l'entrée standard)",
        )
    };
    if muet {
        return Err(ferme());
    }
    for _ in 0..3 {
        let phrase = saisir(&format!("Phrase de passe de {} : ", f.display())).await;
        let phrase = Zeroizing::new(phrase.ok_or_else(ferme)?);
        if let Some(moi) = coffre.ouvrir(&phrase) {
            garder(&moi);
            return Ok(moi);
        }
        eprintln!("Ce n'est pas la bonne phrase.");
    }
    Err(ferme())
}

pub(crate) async fn run(choisi: Option<&Path>, action: Option<&CleAction>) -> ExitCode {
    let r = match action {
        None => montrer(choisi),
        Some(CleAction::Creer) => creer(choisi).await,
        Some(CleAction::Ouvrir) => ouvrir(choisi).await,
        Some(CleAction::Fermer) => fermer(choisi),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => e.dire(),
    }
}

fn montrer(choisi: Option<&Path>) -> Result<(), Refus> {
    let c = lire(&fichier(choisi)?)?;
    println!("{}", c.publique);
    let etat = match ouverte(&c.publique) {
        Some(_) => "ouverte",
        None => "fermée",
    };
    eprintln!(
        "Clé {etat}. Empreinte dans l'audit : {}",
        c.publique.empreinte()
    );
    Ok(())
}

async fn creer(choisi: Option<&Path>) -> Result<(), Refus> {
    let f = fichier(choisi)?;
    let existe = || {
        Refus::new(
            "R1611",
            format!("{} existe déjà : rien n'a été modifié", f.display()),
            "pour une clé de plus, choisissez un autre fichier avec `--cle`",
        )
    };
    if f.exists() {
        return Err(existe());
    }
    let terminal = std::io::stdin().is_terminal();
    let demande = format!("Phrase de passe ({LONGUEUR} caractères au moins) : ");
    let phrase = Zeroizing::new(read_hidden(&demande).await);
    if phrase.chars().count() < LONGUEUR {
        return Err(Refus::new(
            "R1612",
            "phrase de passe trop courte",
            format!("{LONGUEUR} caractères au moins, par exemple quatre mots sans rapport"),
        ));
    }
    if terminal && *phrase != read_hidden("La même, pour vérifier : ").await {
        return Err(Refus::new(
            "R1612",
            "les deux phrases diffèrent",
            "relancez la commande",
        ));
    }
    let moi = Identite::neuve().ok_or_else(|| {
        Refus::new(
            "R1610",
            "tirage de la clé impossible",
            "relancez la commande",
        )
    })?;
    let coffre = sceller(&moi, &phrase)?;
    if choisi.is_none() {
        let d = dossier()?;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700).create(&d).map_err(|e| {
            Refus::new(
                "R1610",
                format!("{} : {e}", d.display()),
                "vérifiez ses droits",
            )
        })?;
    }
    ecrire_neuf(&f, format!("{coffre:#}\n").as_bytes()).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => existe(),
        _ => Refus::new(
            "R1610",
            format!("{} : {e}", f.display()),
            "vérifiez le dossier",
        ),
    })?;
    eprintln!("✓ clé créée dans {}", f.display());
    eprintln!("Sa partie publique, à déclarer dans `cles` de votre `personne` :\n");
    println!("{}", publique(&moi));
    eprintln!("\nPhrase oubliée = clé perdue : gardez une seconde clé, de secours, ailleurs.");
    Ok(())
}

async fn ouvrir(choisi: Option<&Path>) -> Result<(), Refus> {
    let f = fichier(choisi)?;
    let coffre = lire(&f)?;
    let phrase = read_hidden(&format!("Phrase de passe de {} : ", f.display())).await;
    let phrase = Zeroizing::new(phrase);
    let moi = coffre.ouvrir(&phrase).ok_or_else(|| {
        Refus::new(
            "R1612",
            "ce n'est pas la bonne phrase",
            "relancez la commande",
        )
    })?;
    if !garder(&moi) {
        return Err(Refus::new(
            "R1612",
            "aucun dossier de session où garder la clé ouverte",
            "XDG_RUNTIME_DIR manque ou n'est pas à vous seul ; la phrase sera demandée à chaque commande",
        ));
    }
    println!("✓ clé ouverte pour 8 heures ; `ruche cle fermer` pour la refermer avant");
    Ok(())
}

fn fermer(choisi: Option<&Path>) -> Result<(), Refus> {
    let c = lire(&fichier(choisi)?)?;
    let r = trace(&c.publique).map(std::fs::remove_file);
    if let Some(Err(e)) = r
        && e.kind() != ErrorKind::NotFound
    {
        return Err(Refus::new(
            "R1612",
            format!("clé encore ouverte : {e}"),
            "réessayez",
        ));
    }
    println!("✓ clé fermée");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_passphrase_opens_the_file_and_it_hides_the_key() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("cle");
        let moi = Identite::neuve().unwrap();
        let v = sceller(&moi, "quatre mots sans rapport").unwrap();
        ecrire_neuf(&f, v.to_string().as_bytes()).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o600);
        assert!(ecrire_neuf(&f, b"").is_err(), "jamais écrasée");
        let c = lire(&f).unwrap();
        assert!(c.ouvrir("quatre mots sans rappor").is_none());
        assert_eq!(
            c.ouvrir("quatre mots sans rapport").unwrap().cle(),
            moi.cle()
        );
        // Une autre clé publique collée dans le fichier ne passe pas.
        let mut faux = v.clone();
        faux["publique"] = json!(CleAdmin::depuis([1; 32]).to_string());
        std::fs::write(&f, faux.to_string()).unwrap();
        assert!(
            lire(&f)
                .unwrap()
                .ouvrir("quatre mots sans rapport")
                .is_none()
        );
        for t in ["", "{}", "[]"] {
            std::fs::write(&f, t).unwrap();
            assert!(lire(&f).is_err());
        }
    }
}
