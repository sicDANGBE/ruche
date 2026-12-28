//! Découpe des fichiers aux mêmes endroits que restic, pour qu'un octet ajouté
//! au début ne change pas tous les morceaux qui suivent.
//!
//! Une empreinte de Rabin glisse sur les 64 derniers octets : le contenu, lu
//! comme un polynôme, modulo celui du dépôt. On coupe quand ses 20 bits bas
//! sont nuls, soit tous les Mio en moyenne.

use std::io::{self, Read};

use crate::polynome::{DEGRE, reste};
use crate::{CoffreError, MAX_MORCEAU};

/// Plus petit morceau, sauf le dernier d'un fichier.
const MIN_MORCEAU: usize = 512 << 10;
const FENETRE: usize = 64;
const MASQUE: u64 = (1 << 20) - 1;
/// Octets demandés à chaque lecture.
const LECTURE: usize = 512 << 10;

/// Découpeur d'un dépôt.
pub(crate) struct Decoupe {
    /// Ce que l'octet qui sort de la fenêtre avait ajouté à l'empreinte.
    sortie: [u64; 256],
    /// Efface les 8 bits qui dépassent du degré, et ajoute leur reste.
    retour: [u64; 256],
}

/// Où en est la recherche dans un morceau.
#[derive(Default)]
struct Suivi {
    empreinte: u64,
    vus: usize,
}

impl Decoupe {
    /// Prépare la découpe pour le polynôme d'un dépôt, de degré 53.
    pub(crate) fn new(polynome: u64) -> Self {
        let table = |f: &dyn Fn(u64) -> u64| std::array::from_fn(|b| f(b as u64));
        Decoupe {
            sortie: table(&|b| (1..FENETRE).fold(b, |h, _| reste(h << 8, polynome))),
            retour: table(&|b| reste(b << DEGRE, polynome) | b << DEGRE),
        }
    }

    fn glisser(&self, empreinte: u64, octet: u8) -> u64 {
        let haut = (empreinte >> (DEGRE - 8)) as usize & 0xff;
        (empreinte << 8 | u64::from(octet)) ^ self.retour[haut]
    }

    /// Taille du morceau qui commence `octets`, si on y trouve sa fin. Sinon
    /// `suivi` retient où reprendre, une fois `octets` allongé.
    fn coupe(&self, octets: &[u8], suivi: &mut Suivi) -> Option<usize> {
        let coupe = |e: u64| e & MASQUE == 0;
        if suivi.vus == 0 {
            // Avant la taille minimale rien ne coupe : seule compte la fenêtre
            // qui s'y termine.
            let fenetre = octets.get(MIN_MORCEAU - FENETRE..MIN_MORCEAU)?;
            suivi.empreinte = fenetre.iter().fold(0, |e, b| self.glisser(e, *b));
            suivi.vus = MIN_MORCEAU;
            if coupe(suivi.empreinte) {
                return Some(MIN_MORCEAU);
            }
        }
        let fin = octets.len().min(MAX_MORCEAU);
        let sortants = &octets[suivi.vus - FENETRE..fin - FENETRE];
        let entrants = &octets[suivi.vus..fin];
        let mut empreinte = suivi.empreinte;
        for (n, (sort, entre)) in sortants.iter().zip(entrants).enumerate() {
            empreinte = self.glisser(empreinte ^ self.sortie[usize::from(*sort)], *entre);
            if coupe(empreinte) {
                return Some(suivi.vus + n + 1);
            }
        }
        *suivi = Suivi {
            empreinte,
            vus: fin,
        };
        (fin == MAX_MORCEAU).then_some(fin)
    }

    /// Lit `source` jusqu'au bout et passe ses morceaux à `poser`, dans
    /// l'ordre. `tampon` sert d'un fichier à l'autre : 8,5 Mio.
    pub(crate) fn decouper(
        &self,
        tampon: &mut Vec<u8>,
        source: &mut dyn Read,
        illisible: impl FnOnce(io::Error) -> CoffreError,
        mut poser: impl FnMut(&[u8]) -> Result<(), CoffreError>,
    ) -> Result<(), CoffreError> {
        tampon.resize(MAX_MORCEAU + LECTURE, 0);
        let (mut fin, mut suivi) = (0, Suivi::default());
        loop {
            // Il reste moins d'un morceau : la place ne manque jamais.
            let n = match source.read(&mut tampon[fin..fin + LECTURE]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(illisible(e)),
                Ok(n) => n,
            };
            if n == 0 {
                return if fin == 0 {
                    Ok(())
                } else {
                    poser(&tampon[..fin])
                };
            }
            fin += n;
            let mut debut = 0;
            while let Some(taille) = self.coupe(&tampon[debut..fin], &mut suivi) {
                poser(&tampon[debut..debut + taille])?;
                debut += taille;
                suivi = Suivi::default();
            }
            if debut > 0 {
                tampon.copy_within(debut..fin, 0);
                fin -= debut;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tailles des morceaux de `octets`, lus par bouts de `pas` au plus.
    fn tailles(octets: &[u8], pas: usize) -> Vec<usize> {
        struct Bouts<'a>(&'a [u8], usize);
        impl Read for Bouts<'_> {
            fn read(&mut self, tampon: &mut [u8]) -> io::Result<usize> {
                let n = tampon.len().min(self.1);
                self.0.read(&mut tampon[..n])
            }
        }
        let (mut tailles, mut suite) = (Vec::new(), octets);
        let mut poser = |m: &[u8]| {
            assert!(suite.starts_with(m));
            suite = &suite[m.len()..];
            tailles.push(m.len());
            Ok(())
        };
        Decoupe::new(0x3D_A335_8B4D_C173)
            .decouper(
                &mut Vec::new(),
                &mut Bouts(octets, pas),
                |e| panic!("{e}"),
                &mut poser,
            )
            .unwrap();
        assert!(suite.is_empty());
        tailles
    }

    // Les coupures sont comparées à celles du vrai restic dans
    // `tests/ecrire.rs`.
    #[test]
    fn chunks_keep_their_limits_whatever_the_reads() {
        assert_eq!(tailles(b"", 10), [0; 0]);
        assert_eq!(tailles(b"x", 10), [1]);
        // Comme dans les essais de restic : des zéros coupent au plus tôt.
        assert_eq!(
            tailles(&vec![0; 4 * MIN_MORCEAU], LECTURE),
            [MIN_MORCEAU; 4]
        );
        let lettres = vec![b'a'; MAX_MORCEAU + 1];
        assert_eq!(tailles(&lettres, LECTURE), [MAX_MORCEAU, 1]);
        let (mut x, mut melange) = (1u64, Vec::new());
        while melange.len() < 20 << 20 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            melange.extend_from_slice(&x.to_be_bytes()[..4]);
        }
        let attendu = tailles(&melange, LECTURE);
        assert!(attendu.len() > 5, "{attendu:?}");
        for pas in [997, 65_536, 300_001] {
            assert_eq!(tailles(&melange, pas), attendu, "{pas}");
        }
    }
}
