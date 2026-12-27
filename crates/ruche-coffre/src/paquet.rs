//! Paquets : des morceaux chiffrés l'un après l'autre, puis leur liste,
//! chiffrée aussi, puis la taille de cette liste.

use crate::chiffre::{Cles, SURPOIDS};
use crate::index::{Contenu, PAR_FICHIER, Place};
use crate::{CoffreError, Empreinte, Sorte};

/// Un paquet se ferme dès qu'il atteint 16 Mio.
const TAILLE: usize = 16 << 20;

/// Paquet en cours de remplissage, en mémoire.
#[derive(Debug)]
pub(crate) struct Paquet {
    numero: u32,
    sorte: Sorte,
    octets: Vec<u8>,
    contenu: Contenu,
}

impl Paquet {
    pub(crate) fn new(numero: u32, sorte: Sorte) -> Self {
        Paquet {
            numero,
            sorte,
            octets: Vec::new(),
            contenu: Vec::new(),
        }
    }

    pub(crate) fn numero(&self) -> u32 {
        self.numero
    }

    /// Chiffre et ajoute un morceau. `clair` est la taille d'avant
    /// compression, ou 0 si `octets` n'est pas compressé.
    pub(crate) fn ajouter(
        &mut self,
        cles: &Cles,
        id: Empreinte,
        octets: &[u8],
        clair: u32,
    ) -> Result<Place, CoffreError> {
        let debut = self.octets.len();
        cles.chiffrer(octets, &mut self.octets)?;
        // Sans perte : un paquet reste sous 16 + 128 Mio et des poussières.
        let place = Place {
            paquet: self.numero,
            debut: debut as u32,
            taille: (self.octets.len() - debut) as u32,
            clair,
        };
        self.contenu.push((id, place));
        Ok(place)
    }

    /// Vrai s'il faut l'écrire : assez gros, ou assez de morceaux pour remplir
    /// à lui seul un fichier d'index.
    pub(crate) fn plein(&self) -> bool {
        self.octets.len() >= TAILLE || self.contenu.len() >= PAR_FICHIER
    }

    /// Morceau chiffré, tant que le paquet n'est pas écrit.
    pub(crate) fn bloc(&self, place: &Place) -> Option<&[u8]> {
        let debut = place.debut as usize;
        self.octets.get(debut..debut + place.taille as usize)
    }

    /// Ajoute la liste des morceaux. Rend le nom et les octets du fichier, et
    /// ce qu'il faut à l'index.
    #[allow(clippy::type_complexity)]
    pub(crate) fn fermer(
        mut self,
        cles: &Cles,
    ) -> Result<(Empreinte, Vec<u8>, (u32, Sorte, Contenu)), CoffreError> {
        let mut liste = Vec::with_capacity(self.contenu.len() * 41);
        for (id, place) in &self.contenu {
            let compresse = place.clair != 0;
            liste.push(u8::from(self.sorte == Sorte::Arbre) | u8::from(compresse) << 1);
            liste.extend_from_slice(&place.taille.to_le_bytes());
            if compresse {
                liste.extend_from_slice(&place.clair.to_le_bytes());
            }
            liste.extend_from_slice(id.octets());
        }
        cles.chiffrer(&liste, &mut self.octets)?;
        let taille = (liste.len() + SURPOIDS) as u32;
        self.octets.extend_from_slice(&taille.to_le_bytes());
        let nom = Empreinte::de(&self.octets);
        Ok((nom, self.octets, (self.numero, self.sorte, self.contenu)))
    }
}

/// Chemin d'un paquet dans le dépôt.
pub(crate) fn chemin(nom: &Empreinte) -> String {
    let nom = nom.to_string();
    format!("data/{}/{nom}", &nom[..2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_follows_the_documented_layout() {
        let cles = Cles::neuves().unwrap();
        let mut p = Paquet::new(0, Sorte::Arbre);
        let (a, b) = (Empreinte::de(b"a"), Empreinte::de(b"b"));
        p.ajouter(&cles, a, b"brut", 0).unwrap();
        let place = p.ajouter(&cles, b, b"compresse", 300).unwrap();
        assert_eq!((place.debut, place.taille), (36, 41));
        let (nom, octets, _) = p.fermer(&cles).unwrap();
        assert_eq!(nom, Empreinte::de(&octets));
        let (corps, n) = octets.split_last_chunk::<4>().unwrap();
        let n = u32::from_le_bytes(*n) as usize;
        assert_eq!(corps.len(), 77 + n);
        let liste = cles.dechiffrer(&corps[77..]).unwrap();
        let attendu = [
            &[1, 36, 0, 0, 0][..],
            a.octets(),
            &[3, 41, 0, 0, 0, 44, 1, 0, 0],
            b.octets(),
        ];
        assert_eq!(liste, attendu.concat());
    }
}
