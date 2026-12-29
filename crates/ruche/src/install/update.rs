//! `ruche update` : télécharge une version publiée et lui passe la main.
//!
//! C'est le nouveau programme qui s'installe (`ruche install`) : lui seul sait
//! ce que sa version change.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ruche_api::ApiClient;
use ruche_cli::UpdateArgs;
use ruche_config::matrice::{Version, version};
use ruche_image::Puller;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::signature::{CLES, Fiche};
use super::unit::{self, Settings};
use super::{need_root, put};

/// Où les versions sont publiées ; `RUCHE_URL` la remplace, comme pour `install.sh`.
const SOURCE: &str = "https://github.com/sicDANGBE/ruche/releases";
/// À côté du binaire : /tmp est souvent monté sans droit d'exécution.
const DOSSIER: &str = "/usr/local/bin/.ruche-update";
/// Bien plus qu'un binaire, bien moins qu'une mémoire.
pub const MAX: usize = 256 << 20;

/// Attente de la fin d'une copie ou d'une restauration.
const COPIE: Duration = Duration::from_secs(3600);

/// Dossier provisoire, effacé quoi qu'il arrive.
struct Provisoire(PathBuf);

impl Provisoire {
    fn ouvrir() -> Result<Self, String> {
        let d = PathBuf::from(DOSSIER);
        // Reste d'une mise à jour interrompue.
        let _ = std::fs::remove_dir_all(&d);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&d)
            .map_err(|e| format!("{DOSSIER} : {e}"))?;
        Ok(Self(d))
    }
}

impl Drop for Provisoire {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Numéro de la version vers laquelle `…/releases/latest` renvoie.
fn derniere(location: &str) -> Option<&str> {
    let v = location.rsplit_once("/tag/v")?.1;
    version(v).map(|_| v)
}

/// Dernière version publiée.
pub async fn publiee(web: &Puller) -> Result<Version, String> {
    let to = web.location(&format!("{}/latest", source())).await?;
    derniere(&to)
        .and_then(version)
        .ok_or_else(|| format!("version illisible dans {to}"))
}

fn source() -> String {
    std::env::var("RUCHE_URL").unwrap_or_else(|_| SOURCE.into())
}

/// `0.5.0`
pub fn ecrite(v: Version) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

/// Une version à installer, telle qu'elle a été signée.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Paquet {
    pub version: Version,
    fiche: String,
    signature: String,
}

impl Paquet {
    /// La fiche publiée de cette version, vérifiée.
    pub async fn trouver(web: &Puller, v: Version) -> Result<Self, String> {
        let voulue = ecrite(v);
        let depuis = format!("{}/download/v{voulue}", source());
        let mut lus = [String::new(), String::new()];
        for (nom, lu) in ["FICHE", "FICHE.sig"].iter().zip(&mut lus) {
            let b = web.file(&format!("{depuis}/{nom}"), 1 << 16).await;
            let b = b.map_err(|e| format!("{e}\nla version {voulue} n'est pas (encore) signée"))?;
            *lu = String::from_utf8_lossy(&b).into_owned();
        }
        let [fiche, signature] = lus;
        let p = Paquet {
            version: v,
            fiche,
            signature,
        };
        p.fiche()?;
        Ok(p)
    }

    fn fiche(&self) -> Result<Fiche, String> {
        // Comme `RUCHE_URL`, pour les essais : sudo ne la laisse pas passer, et root
        // n'a pas besoin d'elle pour installer ce qu'il veut.
        let cles = match std::env::var_os("RUCHE_CLES") {
            Some(f) => std::fs::read_to_string(f).map_err(|e| format!("RUCHE_CLES : {e}"))?,
            None => CLES.to_owned(),
        };
        Fiche::verifier(self.fiche.as_bytes(), &self.signature, &cles)
    }

    /// Nom du programme pour cette machine.
    pub fn nom() -> String {
        format!("ruche-{}", std::env::consts::ARCH)
    }

    /// Vrai si la signature est bonne et qu'on y passe directement d'ici.
    pub fn convient(&self) -> Result<(), String> {
        let ici = version(env!("CARGO_PKG_VERSION")).unwrap_or_default();
        if self.version <= ici {
            return Err(format!(
                "la {} n'est pas plus récente que la {}",
                ecrite(self.version),
                ecrite(ici)
            ));
        }
        self.fiche()?
            .empreinte(&Self::nom(), ici, self.version)
            .map(drop)
    }

    /// Rend ces octets s'ils sont le programme `nom` de cette version. À part :
    /// le démon n'a qu'un fil, et ne doit pas se taire pendant le calcul.
    pub async fn verifier(&self, nom: &str, programme: Vec<u8>) -> Result<Vec<u8>, String> {
        let fiche = self.fiche()?;
        let attendue = fiche.empreinte(nom, self.version, self.version)?.to_owned();
        let calcul = move || {
            let h = data_encoding::HEXLOWER.encode(&Sha256::digest(&programme));
            (h == attendue).then_some(programme)
        };
        let r = tokio::task::spawn_blocking(calcul).await;
        r.map_err(|e| e.to_string())?.ok_or_else(|| {
            "l'empreinte du programme ne correspond pas à celle qui est signée : rien n'a été modifié"
                .into()
        })
    }

    /// Le programme `nom`, tel que publié. Son empreinte n'est pas vérifiée.
    pub async fn publie(&self, web: &Puller, nom: &str) -> Result<Vec<u8>, String> {
        let v = ecrite(self.version);
        web.file(&format!("{}/download/v{v}/{nom}", source()), MAX)
            .await
    }

    /// Le programme de cette machine, vérifié.
    pub async fn telecharger(&self, web: &Puller) -> Result<Vec<u8>, String> {
        self.convient()?;
        let nom = Self::nom();
        let binaire = self.publie(web, &nom).await?;
        self.verifier(&nom, binaire).await
    }
}

/// Écrit un programme vérifié, et s'assure qu'il se lance ici.
pub fn poser(neuf: &Path, binaire: &[u8], v: Version) -> Result<(), String> {
    put(neuf, binaire, 0o755)?;
    let dit = Command::new(neuf)
        .arg("--version")
        .output()
        .map_err(|e| format!("le programme téléchargé ne se lance pas : {e}"))?;
    let dit = String::from_utf8_lossy(&dit.stdout);
    if dit.trim() != format!("ruche {}", ecrite(v)) {
        return Err(format!(
            "le programme téléchargé n'est pas la version {} (« {} ») : rien n'a été modifié",
            ecrite(v),
            dit.trim()
        ));
    }
    Ok(())
}

/// Ce que devient une `copie` ou une `restauration` coupée par la mise à jour.
pub fn apres_coupure(quoi: &str) -> &'static str {
    match quoi {
        "restauration" => "relancez `ruche restaurer` ensuite",
        _ => "une copie prévue repartira seule",
    }
}

/// Laisse finir une copie ou une restauration : installer relance Ruche, et la couperait.
async fn laisser_finir(api: &ApiClient) {
    // Sans réponse, ou d'un Ruche qui n'en dit rien, il n'y a rien à attendre.
    let occupation = async || {
        let r = api.request("GET", "/v1/status", None, &[]).await;
        let (200, b) = r.ok()? else { return None };
        let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
        let quoi = v["occupation"].as_str()?;
        ["copie", "restauration"].into_iter().find(|q| *q == quoi)
    };
    attendre(occupation, |l| println!("{l}")).await;
}

/// Attend que `occupation` ne rende plus rien, [`COPIE`] au plus, et le dit.
async fn attendre(
    occupation: impl AsyncFn() -> Option<&'static str>,
    mut dire: impl FnMut(String),
) {
    let debut = tokio::time::Instant::now();
    let mut dit = false;
    while let Some(quoi) = occupation().await {
        if debut.elapsed() >= COPIE {
            dire(format!(
                "⚠ une {quoi} dure encore : elle est coupée ; {}",
                apres_coupure(quoi)
            ));
            return;
        }
        if !dit {
            dire(format!(
                "  une {quoi} est en cours : attente de sa fin, 1 h au plus (Ctrl-C : rien n'a changé)"
            ));
            dit = true;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Ce que feront les autres machines d'un cluster, si celle-ci en est le maître.
async fn suivantes(api: &ApiClient, v: Version) -> Option<String> {
    let r = api.request("GET", "/v1/noeuds", None, &[]).await;
    let (200, b) = r.ok()? else { return None };
    let v = suivre(&serde_json::from_slice(&b).ok()?, v)?;
    Some(format!(
        "Les autres suivront dans 10 minutes, une par une : {v}.\n  \
         les garder dans leur version : sudo ruche update --suspendre\n  \
         voir l'avancement : sudo ruche node"
    ))
}

fn suivre(noeuds: &serde_json::Value, v: Version) -> Option<String> {
    let tous = noeuds["noeuds"].as_array()?;
    let ici = tous.iter().find(|n| n["ici"] == true)?;
    if ici["role"] != "maitre" {
        return None;
    }
    let vieille = |n: &&serde_json::Value| {
        let sienne = n["version"].as_str().and_then(version);
        n["ici"] != true && sienne.is_none_or(|s| s < v)
    };
    let noms: Vec<_> = tous
        .iter()
        .filter(vieille)
        .filter_map(|n| n["nom"].as_str())
        .collect();
    (!noms.is_empty()).then(|| noms.join(", "))
}

/// `ruche update`
pub async fn update(a: &UpdateArgs, socket: &Path) -> Result<(), String> {
    let api = ApiClient::new(socket);
    if a.suspendre || a.reprendre {
        return ruche_cli::regler_maj(&api, a.suspendre).await;
    }
    if !a.verifier {
        need_root("update")?;
    }
    if Settings::read(Path::new(unit::UNITS))?.is_none() {
        return Err("Ruche n'est pas installé sur cette machine : `sudo ruche install`".into());
    }
    let source = source();
    let web = Puller::new().map_err(|e| e.to_string())?;
    let ici = env!("CARGO_PKG_VERSION");
    let voulue = match &a.version {
        Some(v) => v.trim_start_matches('v').to_owned(),
        None => ecrite(publiee(&web).await?),
    };
    let cible = version(&voulue)
        .ok_or_else(|| format!("`{voulue}` n'est pas un numéro de version, comme 0.4.1"))?;
    let actuelle = version(ici);
    if actuelle == Some(cible) {
        println!("✓ Ruche {ici} est à jour");
        return Ok(());
    }
    if actuelle > Some(cible) {
        if a.version.is_none() {
            println!("✓ Ruche {ici} est plus récent que la dernière version publiée, {voulue}");
            return Ok(());
        }
        return Err(format!(
            "Ruche {ici} est plus récent que la {voulue} : `ruche update` ne revient pas en arrière"
        ));
    }
    println!("Ruche {ici} → {voulue}   notes : {source}/tag/v{voulue}");
    if a.verifier {
        println!("  Rien n'a été modifié. Pour l'installer : sudo ruche update");
        return Ok(());
    }

    let paquet = Paquet::trouver(&web, cible).await?;
    let binaire = paquet.telecharger(&web).await?;

    println!("✓ téléchargé, signature vérifiée");
    // Avant le dossier provisoire : une autre `ruche update` l'effacerait pendant l'attente.
    laisser_finir(&api).await;

    let dossier = Provisoire::ouvrir()?;
    let neuf = dossier.0.join("ruche");
    poser(&neuf, &binaire, cible)?;
    drop(binaire);

    let mut install = Command::new(&neuf);
    install.arg("install");
    if a.rester_verrouille {
        install.arg("--rester-verrouille");
    }
    let fin = install
        .status()
        .map_err(|e| format!("{} : {e}", neuf.display()))?;
    if !fin.success() {
        return Err(format!(
            "la version {voulue} ne s'est pas installée jusqu'au bout, voir ci-dessus"
        ));
    }
    if let Some(suite) = suivantes(&api, cible).await {
        println!("{suite}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fin` : secondes que dure l'occupation. Rend le temps attendu, et ce qui est dit.
    async fn attente(quoi: &'static str, fin: u64) -> (u64, Vec<String>) {
        let debut = tokio::time::Instant::now();
        let occupee = async || (debut.elapsed().as_secs() < fin).then_some(quoi);
        let mut dits = vec![];
        attendre(occupee, |l| dits.push(l)).await;
        (debut.elapsed().as_secs(), dits)
    }

    #[tokio::test(start_paused = true)]
    async fn update_waits_for_a_copy_for_one_hour_at_most() {
        assert_eq!(attente("copie", 0).await, (0, vec![]));
        let (temps, dits) = attente("copie", 60).await;
        assert_eq!((temps, dits.len()), (60, 1), "{dits:?}");
        assert!(dits[0].contains("une copie est en cours"), "{dits:?}");
        let (temps, dits) = attente("copie", u64::MAX).await;
        assert_eq!((temps, dits.len()), (3600, 2), "{dits:?}");
        assert!(dits[1].ends_with("une copie prévue repartira seule"));
        // Une restauration, elle, ne repart pas.
        let (_, dits) = attente("restauration", u64::MAX).await;
        assert!(dits[1].ends_with("relancez `ruche restaurer` ensuite"));
    }

    #[test]
    fn only_the_master_announces_the_others() {
        let mut n = serde_json::json!({ "noeuds": [
            { "nom": "dsm01", "ici": true, "role": "maitre", "version": "0.4.0" },
            { "nom": "pc", "ici": false, "role": "second", "version": "0.4.0" },
            { "nom": "ionos", "ici": false, "role": "temoin", "version": "0.5.0" },
        ]});
        assert_eq!(suivre(&n, (0, 5, 0)).as_deref(), Some("pc"));
        assert_eq!(suivre(&n, (0, 4, 0)), None);
        n["noeuds"][0]["role"] = "second".into();
        assert_eq!(suivre(&n, (0, 5, 0)), None);
        assert_eq!(
            suivre(&serde_json::json!({ "noeuds": [] }), (0, 5, 0)),
            None
        );
    }

    #[test]
    fn latest_version_from_the_redirect() {
        let gh = "https://github.com/sicDANGBE/ruche/releases/tag/v0.4.1";
        assert_eq!(derniere(gh), Some("0.4.1"));
        for bad in [
            "https://github.com/login",
            "https://x/tag/v",
            "https://x/tag/v1.2",
            "https://x/tag/v1.2.3/../../y",
        ] {
            assert_eq!(derniere(bad), None, "{bad}");
        }
    }
}
