//! `ruche update` : télécharge une version publiée et lui passe la main.
//!
//! C'est le nouveau programme qui s'installe (`ruche install`) : lui seul sait
//! ce que sa version change.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ruche_cli::UpdateArgs;
use ruche_config::matrice::version;
use ruche_image::Puller;
use sha2::{Digest, Sha256};

use super::unit::{self, Settings};
use super::{need_root, put};

/// Où les versions sont publiées ; `RUCHE_URL` la remplace, comme pour `install.sh`.
const SOURCE: &str = "https://github.com/sicDANGBE/ruche/releases";
/// À côté du binaire : /tmp est souvent monté sans droit d'exécution.
const DOSSIER: &str = "/usr/local/bin/.ruche-update";
/// Bien plus qu'un binaire, bien moins qu'une mémoire.
const MAX: usize = 256 << 20;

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

/// Empreinte de `nom` dans un fichier `SHA256SUMS`.
fn empreinte<'a>(sommes: &'a str, nom: &str) -> Option<&'a str> {
    sommes.lines().find_map(|l| {
        let (h, n) = l.split_once("  ")?;
        (n == nom && h.len() == 64).then_some(h)
    })
}

/// `ruche update`
pub async fn update(a: &UpdateArgs) -> Result<(), String> {
    if !a.verifier {
        need_root("update")?;
    }
    if Settings::read(Path::new(unit::UNITS))?.is_none() {
        return Err("Ruche n'est pas installé sur cette machine : `sudo ruche install`".into());
    }
    let source = std::env::var("RUCHE_URL").unwrap_or_else(|_| SOURCE.into());
    let web = Puller::new().map_err(|e| e.to_string())?;
    let ici = env!("CARGO_PKG_VERSION");
    let voulue = match &a.version {
        Some(v) => v.trim_start_matches('v').to_owned(),
        None => {
            let to = web.location(&format!("{source}/latest")).await?;
            derniere(&to)
                .ok_or_else(|| format!("version illisible dans {to}"))?
                .to_owned()
        }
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

    let nom = format!("ruche-{}", std::env::consts::ARCH);
    let depuis = format!("{source}/download/v{voulue}");
    let sommes = web.file(&format!("{depuis}/SHA256SUMS"), 1 << 16).await?;
    let sommes = String::from_utf8_lossy(&sommes);
    let attendue = empreinte(&sommes, &nom)
        .ok_or_else(|| format!("la version {voulue} n'a pas d'empreinte pour {nom}"))?;
    let binaire = web.file(&format!("{depuis}/{nom}"), MAX).await?;
    if data_encoding::HEXLOWER.encode(&Sha256::digest(&binaire)) != attendue {
        return Err(
            "l'empreinte du programme téléchargé ne correspond pas : rien n'a été modifié".into(),
        );
    }

    let dossier = Provisoire::ouvrir()?;
    let neuf = dossier.0.join(&nom);
    put(&neuf, &binaire, 0o755)?;
    drop(binaire);
    let dit = Command::new(&neuf)
        .arg("--version")
        .output()
        .map_err(|e| format!("le programme téléchargé ne se lance pas : {e}"))?;
    let dit = String::from_utf8_lossy(&dit.stdout);
    if dit.trim() != format!("ruche {voulue}") {
        return Err(format!(
            "le programme téléchargé n'est pas la version {voulue} (« {} ») : rien n'a été modifié",
            dit.trim()
        ));
    }
    println!("✓ téléchargé, empreinte vérifiée");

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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn digest_of_the_right_file() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let s = format!("{a}  ruche-aarch64\n{b}  ruche-x86_64\n");
        assert_eq!(empreinte(&s, "ruche-x86_64"), Some(b.as_str()));
        assert_eq!(empreinte(&s, "ruche"), None);
        assert_eq!(empreinte("abc  ruche-x86_64", "ruche-x86_64"), None);
    }
}
