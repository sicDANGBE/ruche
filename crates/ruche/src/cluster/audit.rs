//! Vérifier d'ici le journal d'audit d'une autre machine. Elle ne fait que
//! l'envoyer : la chaîne est refaite ici, et comparée à l'empreinte que le
//! cluster en garde. Piratée, elle ne peut donc pas se dire intacte.

use std::io::Read;

use ruche_api::{NoeudError, Verifie};
use ruche_audit::{AuditError, Checkpoint};
use ruche_lien::{Flux, Machine};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::runtime::Handle;

use super::exploiter::{REPONSE, TETE_MAX, impossible};
use super::{AUDIT, Cluster};

/// Piratée, une machine pourrait en envoyer sans fin.
const TAILLE_MAX: u64 = 4 << 30;

/// Lecture bloquante de ce qu'envoie l'autre machine.
struct Recu {
    flux: BufReader<Flux>,
    reste: u64,
    tokio: Handle,
}

impl Read for Recu {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.reste == 0 {
            return Ok(0);
        }
        let lu = self.flux.read(buf);
        let n = self
            .tokio
            .block_on(async { tokio::time::timeout(REPONSE, lu).await })??;
        // Coupé en route : rien ne dit que ce journal a perdu sa fin.
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let n = n.min(usize::try_from(self.reste).unwrap_or(usize::MAX));
        self.reste -= n as u64;
        Ok(n)
    }
}

impl Cluster {
    pub(super) async fn auditer_la_bas(
        &self,
        machine: &str,
    ) -> Result<Result<Verifie, AuditError>, NoeudError> {
        self.trouver(machine)?;
        let (marche, id) = self.vers(machine)?;
        // Avant de demander : ce qu'on compare est alors déjà écrit là-bas.
        let tete = self.state.tete_audit_de(id);
        let tete = tete.map(|(seq, hash)| Checkpoint { seq, hash });
        let debut = async {
            let flux = marche.lien.flux(id, vec![AUDIT]).await;
            let mut flux = BufReader::new(flux.map_err(|e| e.to_string())?);
            let mut taille = String::new();
            let lu = (&mut flux).take(TETE_MAX * 2).read_line(&mut taille).await;
            lu.map_err(|e| e.to_string())?;
            let reste = taille.trim().parse().map_err(|_| "elle a refusé")?;
            if reste > TAILLE_MAX {
                return Err("journal trop gros".into());
            }
            Ok(Recu {
                flux,
                reste,
                tokio: Handle::current(),
            })
        };
        let r = tokio::time::timeout(REPONSE, debut).await;
        let r: Result<_, String> = r.unwrap_or_else(|_| Err("trop long".into()));
        let recu = r.map_err(|e| impossible(machine, &e))?;
        let nom = machine.to_owned();
        let lu = tokio::task::spawn_blocking(move || {
            Verifie::lire(&mut std::io::BufReader::new(recu), &nom, tete)
        });
        match lu.await {
            Ok(Err(AuditError::Io { source, .. })) => Err(impossible(machine, &source.to_string())),
            Ok(r) => Ok(r),
            Err(e) => Err(impossible(machine, &e.to_string())),
        }
    }

    /// Envoie le journal d'audit d'ici à une machine de confiance.
    pub(super) async fn audit_ici(&self, de: &Machine, mut flux: Flux) {
        let r = self.confiance(de, "audit-verify", "plateforme", de.nom.as_str());
        if r.await.is_err() {
            return;
        }
        let Some((path, taille)) = self.audit.fichier() else {
            return;
        };
        let envoi = async {
            let fichier = tokio::fs::File::open(path).await?;
            // Un fichier raccourci s'annonce tel qu'il est : sa fin manquera.
            let taille = taille.min(fichier.metadata().await?.len());
            flux.write_all(format!("{taille}\n").as_bytes()).await?;
            tokio::io::copy(&mut fichier.take(taille), &mut flux).await?;
            flux.shutdown().await
        };
        if let Err(e) = envoi.await {
            ruche_journal::detail!("journal d'audit vers {} : {e}", de.nom);
        }
    }
}
