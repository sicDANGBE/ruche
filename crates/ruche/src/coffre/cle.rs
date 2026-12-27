//! Clé de copie : le mot de passe des dépôts de sauvegarde d'une machine.
//!
//! Une clé au hasard par machine, enveloppée par la clé maître dans l'état
//! (`coffre/cle/<numéro>`). Le mot de passe en est dérivé et n'est écrit nulle
//! part. L'enveloppe est aussi posée dans chaque dépôt, dans `ruche.cle` : si
//! tout a brûlé sauf le disque, 2 parts suffisent.
//!
//! `ruche rekey` change l'enveloppe, jamais la clé : le mot de passe reste.

use std::io;
use std::path::Path;
use std::process::ExitCode;

use data_encoding::BASE64;
use ruche_api::Locked;
use ruche_coffre::{Dossier, Support};
use ruche_secrets::{MasterKey, SecretError, Share, WrappedKey};
use ruche_state::StateNode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::keyring::{self, Keyring};

/// Nom du fichier, à la racine du dépôt.
pub const FICHIER: &str = "ruche.cle";
/// Plus gros `ruche.cle` lu : le nôtre fait moins de 200 octets.
const MAX: usize = 4 << 10;
/// Version écrite, et seule lue.
const VERSION: u32 = 1;
/// Nonce, clé et étiquette : la taille exacte d'une clé enveloppée.
const ENVELOPPE: usize = 24 + 32 + 16;
/// Ce que la clé de copie sert à dériver.
const ETIQUETTE: &str = "coffre/restic";

/// Pourquoi `ruche.cle` n'a pas donné le mot de passe.
#[derive(Debug)]
pub enum FichierError {
    /// Tronqué, abîmé, ou pas de Ruche.
    Illisible,
    /// Écrit par une version de Ruche plus récente.
    Version(u32),
    /// Parts fausses, ou d'une autre clé maître.
    Parts(SecretError),
}

const ABIME: &str = "essayez l'autre disque de sauvegarde, ou `ruche sauvegarde cle` sur la machine si elle marche encore";

impl FichierError {
    /// Comme une erreur de l'API : code, message et aide.
    fn json(&self) -> Value {
        match self {
            FichierError::Illisible => json!({
                "code": "R1715",
                "erreur": "`ruche.cle` est abîmé, ou n'a pas été écrit par Ruche",
                "aide": ABIME,
            }),
            FichierError::Version(v) => json!({
                "code": "R1716",
                "erreur": format!("`ruche.cle` est au format {v}, plus récent que ce programme"),
                "aide": "prenez la dernière version de Ruche ; il suffit du programme, sans l'installer",
            }),
            FichierError::Parts(e) => parts_refusees(&e.to_string()),
        }
    }
}

/// Contenu de `ruche.cle`, en JSON.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contenu {
    version: u32,
    /// Numéro de la machine dans son cluster ; 1 si elle est seule.
    machine: u64,
    /// Clé enveloppée, en base64.
    cle: String,
}

/// Le mot de passe que cette clé donne.
pub fn deriver(maitre: &MasterKey, cle: &WrappedKey) -> Result<Zeroizing<String>, SecretError> {
    let brut = ruche_secrets::derive_key(maitre, cle, ETIQUETTE)?;
    Ok(Zeroizing::new(BASE64.encode(&*brut)))
}

/// Mot de passe des copies d'une machine ; sa clé est créée au premier appel.
#[allow(dead_code)] // branché avec la copie (tâche 7)
pub async fn mot_de_passe(ring: &Keyring, machine: u64) -> Result<Zeroizing<String>, Locked> {
    let (maitre, cle) = ring.copie(machine).await?;
    deriver(&maitre, &cle).map_err(|_| Locked)
}

/// Contenu de `ruche.cle` pour une machine ; `None` si elle n'a pas de clé de
/// copie. Rien à déverrouiller : l'enveloppe est copiée telle quelle.
#[allow(dead_code)] // branché avec la copie (tâche 7)
pub fn fichier(state: &StateNode, machine: u64) -> Option<Vec<u8>> {
    let cle = keyring::copie_enveloppee(state, machine)?;
    let contenu = Contenu {
        version: VERSION,
        machine,
        cle: BASE64.encode(&cle.to_bytes()),
    };
    let mut octets = serde_json::to_vec(&contenu).ok()?;
    octets.push(b'\n');
    Some(octets)
}

/// Vrai si ce `ruche.cle` est celui que l'état donnerait aujourd'hui. Faux
/// après un `ruche rekey` : les parts actuelles ne l'ouvrent pas.
///
/// Avant de remplacer un fichier périmé, ouvrir le dépôt avec
/// [`mot_de_passe`]. S'il refuse, ce dépôt est à une autre clé, et son
/// `ruche.cle` est peut-être le seul moyen de l'ouvrir : ne pas y toucher.
#[allow(dead_code)] // branché avec la copie (tâche 7)
pub fn a_jour(state: &StateNode, machine: u64, contenu: &[u8]) -> bool {
    let voulue = keyring::copie_enveloppee(state, machine);
    lire(contenu).is_ok_and(|(m, cle)| m == machine && voulue == Some(cle))
}

/// Numéro de la machine et clé enveloppée d'un `ruche.cle`. Le disque a pu
/// être écrit par n'importe qui : tout écart est refusé.
fn lire(octets: &[u8]) -> Result<(u64, WrappedKey), FichierError> {
    /// Lue seule : une version future aura peut-être d'autres champs.
    #[derive(Deserialize)]
    struct Entete {
        version: u32,
    }
    let illisible = |_| FichierError::Illisible;
    if octets.len() > MAX {
        return Err(FichierError::Illisible);
    }
    let entete: Entete = serde_json::from_slice(octets).map_err(illisible)?;
    if entete.version > VERSION {
        return Err(FichierError::Version(entete.version));
    }
    let c: Contenu = serde_json::from_slice(octets).map_err(illisible)?;
    let cle = BASE64.decode(c.cle.as_bytes()).unwrap_or_default();
    if c.version != VERSION || c.machine == 0 || cle.len() != ENVELOPPE {
        return Err(FichierError::Illisible);
    }
    let cle = WrappedKey::from_bytes(&cle).map_err(|_| FichierError::Illisible)?;
    Ok((c.machine, cle))
}

/// Clé maître et mot de passe, à partir de 2 parts et d'un `ruche.cle`.
pub fn depuis_parts(
    parts: &[Share],
    contenu: &[u8],
) -> Result<(MasterKey, Zeroizing<String>), FichierError> {
    let (_, cle) = lire(contenu)?;
    let maitre = ruche_secrets::unlock_wrapped(parts, &cle).map_err(FichierError::Parts)?;
    let mot = deriver(&maitre, &cle).map_err(FichierError::Parts)?;
    Ok((maitre, mot))
}

/// `ruche sauvegarde cle --depuis <dossier>`
pub async fn hors_ligne(depot: &Path) -> ExitCode {
    // Avant de demander les parts : une faute de chemin se voit tout de suite.
    let contenu = match Dossier::ouvrir(depot).and_then(|d| d.lire_tout(FICHIER, MAX)) {
        Ok(c) => c,
        Err(e) => return refuser(absent(depot, &e)),
    };
    let machine = match lire(&contenu) {
        Ok((machine, _)) => machine,
        Err(e) => return refuser(e.json()),
    };
    let quoi = "Collez 2 parts de la clé maître, une par ligne";
    let Some(textes) = ruche_cli::read_shares(quoi, true).await else {
        eprintln!("\nRien n'a été affiché.");
        // Sans attendre le fil qui lit encore l'entrée.
        std::process::exit(130);
    };
    let parts = match keyring::parse(&textes) {
        Ok(p) => p,
        Err(e) => return refuser(parts_refusees(&e)),
    };
    match depuis_parts(&parts, &contenu) {
        Ok((_, mot)) => {
            ruche_cli::montrer_cle_copies(&mot, machine, Some(depot));
            ExitCode::SUCCESS
        }
        Err(e) => refuser(e.json()),
    }
}

fn refuser(v: Value) -> ExitCode {
    ruche_cli::refused(&v)
}

fn absent(depot: &Path, e: &io::Error) -> Value {
    let aide = match e.kind() {
        io::ErrorKind::PermissionDenied => "relancez avec `sudo`",
        io::ErrorKind::FileTooLarge | io::ErrorKind::InvalidData => ABIME,
        _ => {
            "donnez le dossier du dépôt, celui qui contient `config` et `ruche.cle` ; le disque est-il monté ?"
        }
    };
    let ou = depot.join(FICHIER);
    json!({ "code": "R1715", "erreur": format!("{} : {e}", ou.display()), "aide": aide })
}

fn parts_refusees(e: &str) -> Value {
    json!({
        "code": "R1401",
        "erreur": e,
        "aide": "donnez 2 parts différentes ; si ce disque était débranché lors du dernier `ruche rekey`, ce sont les parts d'avant qui l'ouvrent",
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ruche_api::Sealer;
    use ruche_coffre::{Depot, Sorte};

    use super::*;
    use crate::keyring::tests::Env;

    fn parts(textes: &[String]) -> Vec<Share> {
        keyring::parse(textes).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_shares_open_the_copy_without_any_state() {
        let e = Env::new().await;
        assert_eq!(fichier(&e.state, 1), None, "pas encore de clé");
        let mot = mot_de_passe(&e.ring, 1).await.unwrap();
        assert_eq!(mot.len(), 88, "64 octets en base64");
        assert_eq!(mot_de_passe(&e.ring, 1).await.unwrap(), mot);
        assert_ne!(mot_de_passe(&e.ring, 2).await.unwrap(), mot);
        let contenu = fichier(&e.state, 1).unwrap();
        assert!(!String::from_utf8_lossy(&contenu).contains(&*mot));
        let p = parts(&e.shares);
        drop(e);
        for deux in [[0, 1], [1, 2], [2, 0]] {
            let deux = deux.map(|i| p[i].clone());
            assert_eq!(depuis_parts(&deux, &contenu).unwrap().1, mot);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_share_does_not() {
        let (e, autre) = (Env::new().await, Env::new().await);
        mot_de_passe(&e.ring, 1).await.unwrap();
        let contenu = fichier(&e.state, 1).unwrap();
        let (p, q) = (parts(&e.shares), parts(&autre.shares));
        let refus = |p: &[Share]| match depuis_parts(p, &contenu) {
            Err(FichierError::Parts(e)) => e,
            r => panic!("{r:?}"),
        };
        assert!(matches!(refus(&[]), SecretError::NotEnoughShares));
        assert!(matches!(refus(&p[..1]), SecretError::NotEnoughShares));
        for fausses in [
            [p[0].clone(), p[0].clone()],
            [p[0].clone(), q[1].clone()],
            [q[0].clone(), q[1].clone()],
        ] {
            assert!(matches!(refus(&fausses), SecretError::WrongShares));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn password_survives_a_rekey() {
        let e = Env::new().await;
        let mot = mot_de_passe(&e.ring, 1).await.unwrap();
        let avant = fichier(&e.state, 1).unwrap();
        assert!(a_jour(&e.state, 1, &avant));
        assert!(!a_jour(&e.state, 2, &avant), "celui d'une autre machine");
        let ancienne = keyring::copie_enveloppee(&e.state, 1).unwrap().to_bytes();
        assert!(e.on_disk(&ancienne));

        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        assert_eq!(e.ring.rekey_confirm(&new[..2]).await, Ok(true));
        let apres = fichier(&e.state, 1).unwrap();
        assert!(!a_jour(&e.state, 1, &avant));
        assert!(a_jour(&e.state, 1, &apres));
        assert!(!a_jour(&e.state, 1, &apres[..apres.len() / 2]));
        assert!(!e.on_disk(&ancienne), "ancienne enveloppe lisible");
        assert_eq!(mot_de_passe(&e.ring, 1).await.unwrap(), mot);
        let ring = e.restarted();
        ring.unlock(&new[1..]).unwrap();
        assert_eq!(mot_de_passe(&ring, 1).await.unwrap(), mot);
        // Un disque débranché pendant le changement garde ses anciennes parts.
        let ouvre = |p: &[String], c: &[u8]| depuis_parts(&parts(p), c).map(|(_, m)| m);
        assert_eq!(ouvre(&e.shares[..2], &avant).unwrap(), mot);
        ouvre(&new[..2], &avant).unwrap_err();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_from_before_rekey_opens_with_the_new_shares() {
        let e = Env::new().await;
        let d = tempfile::tempdir().unwrap();
        let support = || Arc::new(Dossier::ouvrir(d.path()).unwrap());
        let mot = mot_de_passe(&e.ring, 1).await.unwrap();
        let mut depot = Depot::creer(support(), &mot).unwrap();
        let id = depot.deposer(Sorte::Donnees, b"d'avant").unwrap();
        depot.cloturer().unwrap();
        drop(depot);
        let poser = || {
            let contenu = fichier(&e.state, 1).unwrap();
            support().ecrire(FICHIER, &contenu).unwrap();
        };
        poser();

        let new = e.ring.rekey_begin(&e.shares[..2]).unwrap();
        assert_eq!(e.ring.rekey_confirm(&new[..2]).await, Ok(true));
        poser();
        let contenu = support().lire_tout(FICHIER, MAX).unwrap();
        depuis_parts(&parts(&e.shares), &contenu).unwrap_err();
        let (_, mot) = depuis_parts(&parts(&new[1..]), &contenu).unwrap();
        let depot = Depot::ouvrir(support(), &mot).unwrap();
        assert_eq!(depot.prendre(&id).unwrap(), b"d'avant");
    }

    /// Le disque peut avoir été écrit par n'importe qui.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forged_cut_or_future_key_file_is_refused() {
        let e = Env::new().await;
        mot_de_passe(&e.ring, 1).await.unwrap();
        let bon = fichier(&e.state, 1).unwrap();
        assert!(bon.len() < 200, "{}", bon.len());
        let p = parts(&e.shares[..2]);
        for n in 0..bon.trim_ascii_end().len() {
            let r = depuis_parts(&p, &bon[..n]);
            assert!(matches!(r, Err(FichierError::Illisible)), "{n} : {r:?}");
        }
        let v: serde_json::Value = serde_json::from_slice(&bon).unwrap();
        let avec = |champ: &str, valeur: serde_json::Value| {
            let mut v = v.clone();
            v[champ] = valeur;
            v.to_string().into_bytes()
        };
        let base64 = |n: usize| json!(BASE64.encode(&vec![7; n]));
        let mut long = bon.clone();
        long.resize(MAX + 1, b' ');
        for faux in [
            avec("version", json!(0)),
            avec("version", json!("1")),
            avec("machine", json!(0)),
            avec("machine", json!(-1)),
            avec("autre", json!(1)),
            avec("cle", json!("pas du base64")),
            avec("cle", base64(ENVELOPPE - 1)),
            avec("cle", base64(ENVELOPPE + 1)),
            [&bon[..], b"{}"].concat(),
            long,
            b"[1]".to_vec(),
            vec![0xff; 100],
        ] {
            let r = depuis_parts(&p, &faux);
            let texte = String::from_utf8_lossy(&faux);
            assert!(matches!(r, Err(FichierError::Illisible)), "{texte} : {r:?}");
        }
        // Une version future a le droit d'avoir d'autres champs.
        let futur = depuis_parts(&p, br#"{"version":2,"cles":[]}"#);
        assert!(matches!(futur, Err(FichierError::Version(2))), "{futur:?}");
        let r = depuis_parts(&p, &avec("cle", base64(ENVELOPPE)));
        assert!(matches!(r, Err(FichierError::Parts(_))), "{r:?}");
    }
}
