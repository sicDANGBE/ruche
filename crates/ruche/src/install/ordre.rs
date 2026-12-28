//! Mise à jour ordonnée par le maître : personne n'est là pour la réparer.
//!
//! Le démon prépare tout, puis confie la suite à l'ANCIEN programme, lancé par
//! systemd hors du service de Ruche : il installe le nouveau, attend qu'il soit
//! sain, et sinon remet l'ancien.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::ApiClient;
use ruche_config::matrice::{Version, version};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::unit::{self, BIN, Settings, UNITS};
use super::update::{ecrite, poser};
use super::{DATA, ENTREE, key_kept, put, run, status};

/// Ce qu'il faut pour revenir en arrière, et le nouveau programme.
pub(super) const AVANT: &str = "/usr/local/bin/.ruche-avant";
/// Unité provisoire de l'ancien programme.
const UNITE: &str = "ruche-maj";
/// Temps laissé au nouveau pour être sain.
const SAIN: Duration = Duration::from_secs(300);
/// Temps laissé à `ruche install`.
const INSTALLER: Duration = Duration::from_secs(180);

/// Où en est la dernière mise à jour ordonnée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suivi {
    /// Version demandée.
    pub version: Version,
    pub phase: Phase,
    /// Quand elle a été notée, en millisecondes : distingue deux essais.
    #[serde(default)]
    pub quand: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Par ce démon : s'il s'arrête, elle est à refaire.
    Telechargement,
    /// Confiée à systemd.
    EnCours,
    Faite,
    /// Ancien programme remis, et pourquoi.
    Echec(String),
}

/// Dans les essais : programme lancé à la place de systemd, avec le nouveau
/// programme, sa version et le fichier de suivi, posé à côté de lui.
fn essai() -> Option<PathBuf> {
    std::env::var_os("RUCHE_TEST_MAJ").map(PathBuf::from)
}

fn fichier() -> PathBuf {
    match essai() {
        Some(e) => e.with_extension("json"),
        None => Path::new(DATA).join("maj.json"),
    }
}

impl Suivi {
    fn neuf(version: Version, phase: Phase) -> Self {
        let quand = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        Suivi {
            version,
            phase,
            quand: quand.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    /// Vrai si elle est finie, en bien ou en mal.
    pub fn finie(&self) -> bool {
        matches!(self.phase, Phase::Faite | Phase::Echec(_))
    }

    /// Note qu'une mise à jour commence.
    pub fn commencer(version: Version) -> Result<(), String> {
        Self::neuf(version, Phase::Telechargement).ecrire()
    }

    /// Au démarrage du démon : un téléchargement d'avant ne reprendra pas.
    pub fn demarrer() {
        if let Some(s) = Self::lire().filter(|s| s.phase == Phase::Telechargement) {
            Self::echouer(s.version, "Ruche s'est arrêté pendant le téléchargement");
        }
    }

    /// Celui de cette machine.
    pub fn lire() -> Option<Self> {
        serde_json::from_slice(&std::fs::read(fichier()).ok()?).ok()
    }

    /// Comme [`Suivi::lire`], mais tranche une mise à jour que plus rien ne
    /// surveille : la machine s'est éteinte pendant ce temps.
    pub fn actuel() -> Option<Self> {
        let mut s = Self::lire()?;
        if s.phase == Phase::EnCours && !en_marche() {
            // Écrit juste avant que l'unité ne finisse ?
            s = Self::lire()?;
            if s.phase == Phase::EnCours {
                s.phase = match version(env!("CARGO_PKG_VERSION")) == Some(s.version) {
                    true => Phase::Faite,
                    false => Phase::Echec("interrompue avant la fin".into()),
                };
                let _ = s.ecrire();
            }
        }
        Some(s)
    }

    fn ecrire(&self) -> Result<(), String> {
        let b = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        put(&fichier(), &b, 0o600)
    }

    /// Note un échec avant même l'installation.
    pub fn echouer(version: Version, raison: &str) {
        let s = Self::neuf(version, Phase::Echec(raison.into()));
        if let Err(e) = s.ecrire() {
            ruche_journal::error!("{e}");
        }
    }

    /// Autorise à nouveau une version qui a échoué.
    pub fn oublier() {
        if Self::lire().is_some_and(|s| s.finie()) {
            let _ = std::fs::remove_file(fichier());
        }
    }
}

/// Fichiers à remettre pour revenir en arrière, et leur copie.
fn gardes() -> [(PathBuf, PathBuf, u32); 4] {
    let (avant, units) = (Path::new(AVANT), Path::new(UNITS));
    [
        (BIN.into(), avant.join("ruche"), 0o755),
        (
            units.join("ruche.service"),
            avant.join("ruche.service"),
            0o644,
        ),
        (units.join(ENTREE), avant.join(ENTREE), 0o644),
        (
            units.join(unit::SETTINGS),
            avant.join("reglages.conf"),
            0o644,
        ),
    ]
}

fn neuf() -> PathBuf {
    Path::new(AVANT).join("neuf")
}

/// Pourquoi cette machine ne peut pas se mettre à jour sans personne.
pub async fn prete() -> Result<(), String> {
    if essai().is_some() {
        return Ok(());
    }
    if Settings::read(Path::new(UNITS))?.is_none() {
        return Err("Ruche n'y est pas installé par `ruche install`".into());
    }
    let api = ApiClient::new(Path::new(ruche_cli::DEFAULT_SOCKET));
    match status(&api).await {
        // Il n'a jamais la clé maître : rien à garder en redémarrant.
        Some(s) if s["temoin"] == true => Ok(()),
        Some(s) if s["verrouille"] == false && s["reprise"]["reserve"] == true => Ok(()),
        Some(s) if s["verrouille"] == false => {
            Err("elle ne garde pas sa clé en redémarrant (noyau trop ancien)".into())
        }
        _ => Err("elle est verrouillée".into()),
    }
}

/// Vrai si une mise à jour ordonnée tourne.
fn en_marche() -> bool {
    if essai().is_some() {
        return true;
    }
    run("systemctl", &["is-active", &format!("{UNITE}.service")]).is_ok()
}

/// Installe ce programme, déjà vérifié, puis surveille. Rend la main dès que la
/// suite est confiée à systemd : ce démon va être redémarré.
pub fn lancer(programme: &[u8], v: Version) -> Result<(), String> {
    if let Some(e) = essai() {
        let neuf = e.with_extension("neuf");
        poser(&neuf, programme, v)?;
        Suivi::neuf(v, Phase::EnCours).ecrire()?;
        let lance = Command::new(&e)
            .args([&neuf, &fichier()])
            .stdin(Stdio::null())
            .spawn();
        return lance.map(drop).map_err(|e| e.to_string());
    }
    if en_marche() {
        return Err("une mise à jour est déjà en cours".into());
    }
    let _ = std::fs::remove_dir_all(AVANT);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(AVANT)
        .map_err(|e| format!("{AVANT} : {e}"))?;
    let pret = || {
        for (de, vers, mode) in gardes() {
            let b = std::fs::read(&de).map_err(|e| format!("{} : {e}", de.display()))?;
            put(&vers, &b, mode)?;
        }
        poser(&neuf(), programme, v)?;
        Suivi::neuf(v, Phase::EnCours).ecrire()?;
        let ancien = format!("{AVANT}/ruche");
        let unite = format!("--unit={UNITE}");
        run(
            "systemd-run",
            &[&unite, "--collect", "--quiet", &ancien, "__maj"],
        )
        .map(drop)
    };
    pret().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(AVANT);
        let _ = std::fs::remove_file(fichier());
    })
}

/// Services qui ont une instance prête.
fn prets(statut: &Value) -> Vec<String> {
    let tous = statut["services"].as_array().into_iter().flatten();
    tous.filter(|s| {
        let i = s["instances"].as_array();
        i.is_some_and(|i| i.iter().any(|i| i["etat"] == "prête"))
    })
    .filter_map(|s| {
        Some(format!(
            "{}/{}",
            s["namespace"].as_str()?,
            s["nom"].as_str()?
        ))
    })
    .collect()
}

/// Pourquoi ce Ruche n'est pas aussi sain qu'avant.
fn malade(avant: &Value, apres: Option<&Value>) -> Option<String> {
    let Some(apres) = apres else {
        return Some("Ruche ne répond pas".into());
    };
    if avant["temoin"] != true && apres["verrouille"] != false {
        return Some("Ruche est resté verrouillé".into());
    }
    if avant["sauvegarde"].is_null() && !apres["sauvegarde"].is_null() {
        return Some("elle n'a pas retrouvé les autres machines".into());
    }
    if avant["entree"] == true && apres["entree"] != true {
        return Some("l'entrée des visiteurs ne répond pas".into());
    }
    let la = prets(apres);
    let perdu = prets(avant).into_iter().find(|s| !la.contains(s))?;
    Some(format!("le service {perdu} n'est plus prêt"))
}

fn installer(delai: Duration) -> Result<(), String> {
    let mut p = Command::new(neuf())
        .arg("install")
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("le nouveau programme ne se lance pas : {e}"))?;
    let debut = Instant::now();
    loop {
        match p.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(_)) => return Err("le nouveau Ruche ne s'est pas installé".into()),
            Ok(None) if debut.elapsed() < delai => {
                std::thread::sleep(Duration::from_millis(200));
            }
            r => {
                let _ = p.kill();
                let _ = p.wait();
                return Err(r.err().map_or_else(
                    || "l'installation n'a pas fini à temps".into(),
                    |e| e.to_string(),
                ));
            }
        }
    }
}

async fn essayer(api: &ApiClient) -> Result<(), String> {
    let avant = status(api).await.ok_or("Ruche ne répondait pas")?;
    if avant["temoin"] != true && !key_kept(api).await {
        return Err("Ruche ne garderait pas sa clé en redémarrant".into());
    }
    installer(INSTALLER)?;
    let debut = Instant::now();
    loop {
        let Some(mal) = malade(&avant, status(api).await.as_ref()) else {
            return Ok(());
        };
        if debut.elapsed() > SAIN {
            return Err(mal);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Remet l'ancien programme. Ne passe pas par `ruche install`, qui demanderait
/// des parts si le nouveau Ruche ne répond plus. Une étape manquée n'empêche pas
/// les suivantes : personne n'est là pour les faire.
fn revenir() -> Result<(), String> {
    let mut rates = vec![];
    let mut noter = |r: Result<(), String>| rates.extend(r.err());
    let lire = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
    for service in ["ruche.service", ENTREE] {
        let neuve = lire(Path::new(UNITS).join(service));
        if unit::reserve_baisse(&neuve, &lire(Path::new(AVANT).join(service))) {
            noter(run("systemctl", &["stop", service]).map(drop));
        }
    }
    for (vers, de, mode) in gardes() {
        let b = std::fs::read(&de).map_err(|e| format!("{} : {e}", de.display()));
        noter(b.and_then(|b| put(&vers, &b, mode)));
    }
    noter(run("systemctl", &["daemon-reload"]).map(drop));
    noter(run("systemctl", &["restart", "ruche.service", ENTREE]).map(drop));
    match rates.is_empty() {
        true => Ok(()),
        false => Err(rates.join(" ; ")),
    }
}

/// `ruche __maj` : l'ancien programme, lancé par [`lancer`].
pub fn surveiller() -> ExitCode {
    let Some(mut suivi) = Suivi::lire().filter(|s| s.phase == Phase::EnCours) else {
        eprintln!("erreur : aucune mise à jour à suivre");
        return ExitCode::FAILURE;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let api = ApiClient::new(Path::new(ruche_cli::DEFAULT_SOCKET));
    let r = rt
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(essayer(&api)));
    let vers = ecrite(suivi.version);
    suivi.phase = match r {
        Ok(()) => {
            println!("Ruche {vers} est sain");
            Phase::Faite
        }
        Err(e) => {
            eprintln!("Ruche {vers} : {e}. Retour à la version précédente");
            Phase::Echec(match revenir() {
                Ok(()) => e,
                Err(r) => format!("{e} ; et l'ancien programme n'a pas pu être remis : {r}"),
            })
        }
    };
    let bien = suivi.phase == Phase::Faite;
    if let Err(e) = suivi.ecrire() {
        eprintln!("erreur : {e}");
        return ExitCode::FAILURE;
    }
    // L'ancien reste là tant que la suivante n'arrive pas ; le nouveau, non.
    let _ = std::fs::remove_file(neuf());
    if bien {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn statut(verrouille: bool, etat: &str) -> Value {
        json!({ "verrouille": verrouille, "sauvegarde": null, "services": [
            { "namespace": "a", "nom": "web", "instances": [{ "etat": etat }] },
            { "namespace": "a", "nom": "vieux", "instances": [] },
        ]})
    }

    #[test]
    fn as_healthy_as_before() {
        let avant = statut(false, "prête");
        assert_eq!(malade(&avant, Some(&avant)), None);
        // Déjà en panne avant : la mise à jour n'y est pour rien.
        let panne = statut(false, "arrêtée");
        assert_eq!(malade(&panne, Some(&panne)), None);
        assert_eq!(malade(&panne, Some(&avant)), None);
        assert!(malade(&avant, Some(&panne)).unwrap().contains("web"));
        assert!(malade(&avant, Some(&statut(true, "prête"))).is_some());
        assert!(malade(&avant, None).is_some());
        // Un témoin est verrouillé avant comme après.
        let mut temoin = statut(true, "prête");
        temoin["temoin"] = json!(true);
        assert_eq!(malade(&temoin, Some(&temoin)), None);
        assert!(malade(&temoin, Some(&statut(true, "arrêtée"))).is_some());
        // Les visiteurs arrivaient par un service à part : il doit être revenu.
        let mut entree = avant.clone();
        entree["entree"] = json!(true);
        assert_eq!(malade(&entree, Some(&entree)), None);
        assert!(malade(&entree, Some(&avant)).unwrap().contains("entrée"));
        let mut seule = avant.clone();
        seule["sauvegarde"] = json!({ "depuis": 3 });
        assert!(malade(&avant, Some(&seule)).is_some());
        assert_eq!(malade(&seule, Some(&seule)), None);
    }
}
