//! Polynôme qui sert à découper les fichiers. Chaque dépôt a le sien, tiré au
//! hasard : sans lui, la taille des morceaux trahirait un fichier connu.
//!
//! restic demande un polynôme de degré 53 sur GF(2), irréductible. Le bit `i`
//! est le coefficient de `x^i`.

use crate::CoffreError;
use crate::chiffre::hasard;

pub(crate) const DEGRE: u32 = 53;

/// Reste de `a × b` par `f`. `a` et `b` sont de degré inférieur à celui de `f`.
fn produit(mut a: u64, mut b: u64, f: u64) -> u64 {
    let mut somme = 0;
    while b != 0 {
        if b & 1 == 1 {
            somme ^= a;
        }
        b >>= 1;
        a <<= 1;
        if a >> DEGRE == 1 {
            a ^= f;
        }
    }
    somme
}

/// Reste de `a` par `f`, quel que soit le degré de `a`.
pub(crate) fn reste(a: u64, f: u64) -> u64 {
    (DEGRE..u64::BITS).rev().fold(a, |a, i| match a >> i & 1 {
        1 => a ^ f << (i - DEGRE),
        _ => a,
    })
}

fn pgcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        while a != 0 && a.ilog2() >= b.ilog2() {
            a ^= b << (a.ilog2() - b.ilog2());
        }
        (a, b) = (b, a);
    }
    a
}

/// Test de Ben-Or : `f` n'a aucun facteur de degré `i` ou moins si
/// `x^(2^i) - x` est premier avec lui, jusqu'à la moitié de son degré.
pub(crate) fn irreductible(f: u64) -> bool {
    const X: u64 = 2;
    if f == 0 || f.ilog2() != DEGRE {
        return false;
    }
    let mut puissance = X;
    (1..=DEGRE / 2).all(|_| {
        puissance = produit(puissance, puissance, f);
        pgcd(f, puissance ^ X) == 1
    })
}

/// Tire un polynôme. Environ un essai sur 27 aboutit.
pub(crate) fn tirer() -> Result<u64, CoffreError> {
    loop {
        let f = u64::from_le_bytes(hasard()?);
        let f = f & ((1 << DEGRE) - 1) | 1 << DEGRE | 1;
        if irreductible(f) {
            return Ok(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_polynomials_are_judged_like_restic() {
        // Celui des essais de restic, et celui de sa page « Design ».
        assert!(irreductible(0x3D_A335_8B4D_C173));
        assert!(irreductible(0x25_b468_838d_cb75));
        // Pair (divisible par x), nombre pair de termes (par x + 1), autre degré.
        assert!(!irreductible(0x3D_A335_8B4D_C172));
        assert!(!irreductible(0x3D_A335_8B4D_C171));
        assert!(!irreductible(0b111));
        assert!(!irreductible(0));
        assert_ne!(tirer().unwrap(), tirer().unwrap());
    }
}
