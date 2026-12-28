//! Lecture des dépôts Git suivis : `ruche __depot`, un processus sans droits.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use ruche_api::{ApiContext, LecteurGit, Suiveur};
use ruche_config::DepotSpec;
use ruche_git::{Demande, Lecture};
use ruche_reconcile::SecretError;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::keyring::Keyring;

/// Un accord est pris en compte dans ce délai.
const RYTHME: Duration = Duration::from_secs(5);
/// Une lecture plus longue est arrêtée.
const DELAI: Duration = Duration::from_secs(120);

struct Lecteur {
    travail: PathBuf,
    keyring: Arc<Keyring>,
}

/// Suit les dépôts déclarés, jusqu'à l'arrêt de la tâche rendue.
pub fn lancer(data: &Path, keyring: Arc<Keyring>, ctx: ApiContext) -> JoinHandle<()> {
    let lecteur = Lecteur {
        travail: data.join("depot-lecture"),
        keyring,
    };
    let mut suiveur = Suiveur::new(ctx, Arc::new(lecteur));
    tokio::spawn(async move {
        loop {
            suiveur.tour(Instant::now()).await;
            tokio::time::sleep(RYTHME).await;
        }
    })
}

impl LecteurGit for Lecteur {
    fn lire(
        &self,
        d: DepotSpec,
        connu: Option<String>,
        base: Option<String>,
    ) -> BoxFuture<'_, Result<Lecture, String>> {
        Box::pin(async move {
            let travail = self.travail.join(d.name.as_str());
            let demande = Demande {
                acces: self.acces(&d)?,
                url: d.url,
                branche: d.branche,
                dossier: d.dossier,
                signatures: d.signatures,
                connu,
                base,
                travail: travail.clone(),
            };
            neuf(travail.clone()).await?;
            let r = lecture(&demande).await;
            let _ = vider(travail).await;
            r.map_err(|e| masquer(e, demande.acces.as_deref()))
        })
    }
}

impl Lecteur {
    fn acces(&self, d: &DepotSpec) -> Result<Option<String>, String> {
        let Some(nom) = &d.acces else { return Ok(None) };
        let clair = self.keyring.lire_secret(&d.namespace, nom);
        let clair = clair.map_err(|e| match e {
            SecretError::Missing => {
                format!("le secret `{nom}` n'existe pas : `ruche secret set {nom} -n plateforme`")
            }
            SecretError::Locked | SecretError::Awaited => {
                format!("le secret `{nom}` n'est pas lisible : cette machine attend la clé maître")
            }
        })?;
        let clair = String::from_utf8(clair.to_vec());
        clair
            .map(Some)
            .map_err(|_| format!("le secret `{nom}` n'est pas du texte"))
    }
}

/// Le jeton ne doit jamais se retrouver dans un message.
fn masquer(e: String, acces: Option<&str>) -> String {
    let jeton = acces.map(|a| a.rsplit(':').next().unwrap_or(a).trim());
    match jeton.filter(|j| !j.is_empty()) {
        Some(j) => e.replace(j, "***"),
        None => e,
    }
}

async fn vider(d: PathBuf) -> std::io::Result<()> {
    let r = spawn_blocking(move || std::fs::remove_dir_all(d)).await;
    match r.map_err(std::io::Error::other)? {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Dossier vide : un arrêt brutal a pu en laisser un plein.
async fn neuf(d: PathBuf) -> Result<(), String> {
    let r = match vider(d.clone()).await {
        Ok(()) => std::fs::create_dir_all(&d),
        Err(e) => Err(e),
    };
    r.map_err(|e| format!("{} : {e}", d.display()))
}

async fn lecture(d: &Demande) -> Result<Lecture, String> {
    let mut c = Command::new("/proc/self/exe");
    c.arg("__depot").env_clear();
    for v in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        c.envs(std::env::var_os(v).map(|x| (v, x)));
    }
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let faire = async {
        let mut p = c.spawn()?;
        if let Some(mut entree) = p.stdin.take() {
            entree.write_all(&serde_json::to_vec(d)?).await?;
        }
        p.wait_with_output().await
    };
    let o = match tokio::time::timeout(DELAI, faire).await {
        Ok(r) => r.map_err(|e| format!("lecture non lancée : {e}"))?,
        Err(_) => return Err(format!("lecture arrêtée après {} s", DELAI.as_secs())),
    };
    serde_json::from_slice::<Result<_, _>>(&o.stdout)
        .unwrap_or_else(|_| Err(format!("la lecture s'est arrêtée ({})", o.status)))
}

#[cfg(test)]
mod tests {
    use super::masquer;

    #[test]
    fn the_token_is_never_shown() {
        for a in ["glpat-x", "robot:glpat-x", "glpat-x\n"] {
            assert_eq!(masquer("non : glpat-x".into(), Some(a)), "non : ***");
        }
        assert_eq!(masquer("non".into(), Some("")), "non");
    }
}
