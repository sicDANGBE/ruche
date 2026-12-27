//! Messages échangés sur le lien.

use std::io::{Error, ErrorKind, Result};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Taille maximale du corps d'un appel ou d'une réponse.
pub const MAX_CORPS: usize = 8 << 20;
/// Taille maximale d'une ouverture : l'autre côté n'a encore rien prouvé
/// d'autre que sa clé.
pub(crate) const MAX_OUVERTURE: usize = 64 << 10;
/// Version du protocole ; l'ALPN `ruche-noeud/1` couvre les ruptures.
pub(crate) const PROTOCOLE: u16 = 1;

/// Premier message de celui qui appelle : à quoi sert cette connexion.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Ouverture {
    /// Connexion de contrôle, gardée ouverte.
    Controle { protocole: u16, version: String },
    /// Flux de données.
    Flux { corps: Vec<u8> },
    /// Flux demandé par l'autre côté, qui ne pouvait pas appeler.
    Rappel { jeton: [u8; 32] },
    /// Machine pas encore au registre, qui présente une invitation.
    Rejoindre { corps: Vec<u8> },
}

/// Réponse à une ouverture `Controle` ou `Rejoindre`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Accueil {
    Bienvenue { version: String, corps: Vec<u8> },
    Refus { raison: String },
}

/// Nature d'une trame de contrôle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Genre {
    Appel = 0,
    Reponse = 1,
    Echec = 2,
    Battement = 3,
    Echo = 4,
    /// « Rappelle-moi pour ce flux » : jeton puis ouverture.
    DemandeFlux = 5,
}

impl Genre {
    fn lire(b: u8) -> Option<Self> {
        Some(match b {
            0 => Genre::Appel,
            1 => Genre::Reponse,
            2 => Genre::Echec,
            3 => Genre::Battement,
            4 => Genre::Echo,
            5 => Genre::DemandeFlux,
            _ => return None,
        })
    }
}

/// Trame de contrôle : longueur du corps (4 octets), numéro (8), nature (1),
/// genre d'appel (1), corps.
#[derive(Debug)]
pub(crate) struct Trame {
    pub(crate) numero: u64,
    pub(crate) genre: Genre,
    pub(crate) appel: u8,
    pub(crate) corps: Vec<u8>,
}

impl Trame {
    pub(crate) fn vide(numero: u64, genre: Genre) -> Self {
        Trame {
            numero,
            genre,
            appel: 0,
            corps: Vec::new(),
        }
    }

    pub(crate) async fn ecrire<W: AsyncWrite + Unpin>(&self, w: &mut W) -> Result<()> {
        let mut tete = [0u8; 14];
        tete[..4].copy_from_slice(&(self.corps.len() as u32).to_be_bytes());
        tete[4..12].copy_from_slice(&self.numero.to_be_bytes());
        tete[12] = self.genre as u8;
        tete[13] = self.appel;
        w.write_all(&tete).await?;
        w.write_all(&self.corps).await
    }

    /// Lit une trame ; `vu` est appelé à chaque arrivée d'octets, pour qu'un
    /// long message ne passe pas pour un silence.
    pub(crate) async fn lire<R: AsyncRead + Unpin>(r: &mut R, vu: impl Fn()) -> Result<Trame> {
        let mut tete = [0u8; 14];
        r.read_exact(&mut tete).await?;
        vu();
        let mut quatre = [0u8; 4];
        quatre.copy_from_slice(&tete[..4]);
        let long = u32::from_be_bytes(quatre) as usize;
        if long > MAX_CORPS {
            return Err(Error::new(ErrorKind::InvalidData, "trame de plus de 8 Mio"));
        }
        let mut huit = [0u8; 8];
        huit.copy_from_slice(&tete[4..12]);
        let genre = Genre::lire(tete[12])
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "trame inconnue"))?;
        // La mémoire suit ce qui arrive, pas ce qui est annoncé.
        let mut corps = Vec::with_capacity(long.min(64 << 10));
        while corps.len() < long {
            let reste = (long - corps.len()) as u64;
            if (&mut *r).take(reste).read_buf(&mut corps).await? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            vu();
        }
        Ok(Trame {
            numero: u64::from_be_bytes(huit),
            genre,
            appel: tete[13],
            corps,
        })
    }
}

/// Écrit un message seul, précédé de sa longueur.
pub(crate) async fn envoyer<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, m: &T) -> Result<()> {
    let b = postcard::to_stdvec(m).map_err(Error::other)?;
    w.write_all(&(b.len() as u32).to_be_bytes()).await?;
    w.write_all(&b).await?;
    w.flush().await
}

/// Lit un message seul de `max` octets au plus.
pub(crate) async fn recevoir<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
    max: usize,
) -> Result<T> {
    let long = r.read_u32().await? as usize;
    if long > max {
        return Err(Error::new(ErrorKind::InvalidData, "message trop long"));
    }
    let mut b = Vec::new();
    if r.take(long as u64).read_to_end(&mut b).await? < long {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    postcard::from_bytes(&b).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}
