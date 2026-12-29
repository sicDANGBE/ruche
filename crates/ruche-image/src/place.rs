//! Place qu'une image peut prendre, quand des volumes en ont une de promise.

use std::cell::Cell;
use std::fmt;
use std::io;
use std::sync::Arc;

use crate::ImageError;

/// Octets qu'une image peut encore prendre sur ce disque ; `None` : rien n'y
/// est promis à des volumes.
pub type Place = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Octets écrits entre deux contrôles.
pub(crate) const PAS: u64 = 32 << 20;
/// Ce que coûte une entrée, même vide.
const ENTREE: u64 = 4096;

/// La limite d'un magasin, s'il en a une.
#[derive(Clone, Default)]
pub(crate) struct Borne(pub Option<Place>);

impl fmt::Debug for Borne {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() { "Borne" } else { "Libre" })
    }
}

impl Borne {
    pub(crate) fn libre(&self) -> Option<u64> {
        self.0.as_ref().and_then(|p| p())
    }
}

/// Suit ce qu'une couche écrit : sa taille dépliée n'est pas connue d'avance.
pub(crate) struct Suivi<'a> {
    borne: &'a Borne,
    ecrit: Cell<u64>,
    depuis: Cell<u64>,
    refus: Cell<bool>,
}

impl<'a> Suivi<'a> {
    pub(crate) fn new(borne: &'a Borne) -> Self {
        Suivi {
            borne,
            ecrit: Cell::new(0),
            depuis: Cell::new(0),
            refus: Cell::new(false),
        }
    }

    /// Une entrée de plus.
    pub(crate) fn entree(&self) -> Result<(), ImageError> {
        self.compter(ENTREE)
    }

    /// La place manque-t-elle, maintenant ?
    pub(crate) fn controler(&self) -> Result<(), ImageError> {
        self.depuis.set(0);
        if self.borne.libre() != Some(0) {
            return Ok(());
        }
        self.refus.set(true);
        Err(self.manque())
    }

    fn manque(&self) -> ImageError {
        ImageError::NoRoom {
            image: String::new(),
            besoin: self.ecrit.get(),
            libre: 0,
        }
    }

    fn compter(&self, n: u64) -> Result<(), ImageError> {
        self.depuis.set(self.depuis.get() + n);
        match self.depuis.get() >= PAS {
            true => self.controler(),
            false => Ok(()),
        }
    }

    /// Le fichier de la couche, dont chaque octet est compté.
    pub(crate) fn suivre<W>(&self, vers: W) -> Suivie<'_, W> {
        Suivie { suivi: self, vers }
    }

    /// Le manque de place derrière une erreur d'écriture, ou cette erreur.
    pub(crate) fn cause(&self, e: ImageError) -> ImageError {
        match self.refus.get() {
            true => self.manque(),
            false => e,
        }
    }
}

pub(crate) struct Suivie<'a, W> {
    suivi: &'a Suivi<'a>,
    vers: W,
}

impl<W: io::Write> io::Write for Suivie<'_, W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.vers.write(b)?;
        let s = self.suivi;
        s.ecrit.set(s.ecrit.get() + n as u64);
        s.compter(n as u64).map_err(io::Error::other)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.vers.flush()
    }
}
