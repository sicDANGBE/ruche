//! Transport des messages Raft : un appel, ou un flux s'ils sont gros.

use std::sync::Weak;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_lien::{Flux, Lien, Machine, Role};
use ruche_state::Pairs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

/// Genre d'appel, et premier octet de l'ouverture d'un flux.
pub(super) const RAFT: u8 = 3;
/// Au-delà, un message prend son propre flux : il ne retarde pas les battements.
const GROS: usize = 1 << 20;
/// Taille maximale d'un message par flux ; un état complet en est un.
const MAX: usize = 1 << 30;
/// D'un témoin, seules des entrées de journal sont attendues.
const MAX_TEMOIN: usize = 64 << 20;
/// Gros messages de témoins lus en même temps ; les autres attendent.
static TEMOINS: Semaphore = Semaphore::const_new(2);
/// Silence qui fait abandonner un flux.
const SILENCE: Duration = Duration::from_secs(30);

/// Messages envoyés par le lien de cette machine.
#[derive(Debug)]
pub(super) struct ParLien(pub(super) Weak<Lien>);

impl Pairs for ParLien {
    fn appeler(
        &self,
        id: u64,
        corps: Vec<u8>,
        delai: Duration,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let lien = self.0.upgrade().ok_or("lien arrêté")?;
            if corps.len() <= GROS {
                let r = lien.appeler(id, RAFT, corps, delai).await;
                return r.map_err(|e| e.to_string());
            }
            let mut f = lien.flux(id, vec![RAFT]).await.map_err(|e| e.to_string())?;
            envoyer(&mut f, &corps).await.map_err(|e| e.to_string())?;
            let r = recevoir(&mut f, GROS, delai)
                .await
                .map_err(|e| e.to_string())?;
            match r.split_first() {
                Some((1, r)) => Ok(r.to_vec()),
                Some((_, e)) => Err(String::from_utf8_lossy(e).into_owned()),
                None => Err("réponse vide".into()),
            }
        })
    }
}

async fn envoyer(f: &mut Flux, corps: &[u8]) -> std::io::Result<()> {
    let ecrire = async {
        f.write_u64(corps.len() as u64).await?;
        for morceau in corps.chunks(1 << 20) {
            tokio::time::timeout(SILENCE, f.write_all(morceau)).await??;
        }
        f.flush().await
    };
    ecrire.await
}

/// `delai` : attente du premier octet ; ensuite [`SILENCE`] entre deux.
async fn recevoir(f: &mut Flux, max: usize, delai: Duration) -> std::io::Result<Vec<u8>> {
    let taille = tokio::time::timeout(delai, f.read_u64()).await??;
    let taille = usize::try_from(taille).unwrap_or(usize::MAX);
    if taille > max {
        return Err(std::io::Error::other("message trop gros"));
    }
    // La mémoire suit ce qui arrive vraiment, pas ce qui est annoncé.
    let mut out = Vec::new();
    while out.len() < taille {
        let reste = (taille - out.len()).min(1 << 20);
        let debut = out.len();
        out.resize(debut + reste, 0);
        tokio::time::timeout(SILENCE, f.read_exact(&mut out[debut..])).await??;
    }
    Ok(out)
}

/// Sert un message arrivé par un flux.
pub(super) async fn servir(
    de: &Machine,
    mut f: Flux,
    repondre: impl AsyncFnOnce(Vec<u8>) -> Result<Vec<u8>, String>,
) {
    let max = match de.role {
        Role::Confiance => MAX,
        Role::Temoin => MAX_TEMOIN,
    };
    let _tour = match de.role {
        Role::Confiance => None,
        Role::Temoin => TEMOINS.acquire().await.ok(),
    };
    let echange = async {
        let corps = recevoir(&mut f, max, SILENCE).await?;
        let r = match repondre(corps).await {
            Ok(r) => [&[1][..], &r].concat(),
            Err(e) => [&[0][..], e.as_bytes()].concat(),
        };
        envoyer(&mut f, &r).await?;
        f.shutdown().await
    };
    if let Err(e) = echange.await {
        ruche_journal::detail!("copie de l'état venant de {} : {e}", de.nom);
    }
}
