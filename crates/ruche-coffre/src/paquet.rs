//! Paquets : des morceaux chiffrés l'un après l'autre, puis leur liste,
//! chiffrée aussi, puis la taille de cette liste.

use zstd::bulk::Compressor;
use zstd::zstd_safe::compress_bound;

use crate::chiffre::{Cles, SURPOIDS};
use crate::index::{Contenu, PAR_FICHIER, Place};
use crate::{CoffreError, Empreinte, MAX_MORCEAU, Sorte};

/// Un paquet se ferme dès qu'il atteint 16 Mio.
pub(crate) const TAILLE: usize = 16 << 20;

/// Fin d'un paquet : le surpoids de sa liste chiffrée, et la taille de celle-ci.
pub(crate) const FIN: u64 = SURPOIDS as u64 + 4;

/// Octets qu'un morceau prend dans son paquet, avec sa ligne dans la liste.
pub(crate) fn part(place: &Place) -> u64 {
    let ligne = if place.clair == 0 { 37 } else { 41 };
    u64::from(place.taille) + ligne
}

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

    /// Vrai s'il vaut mieux l'écrire avant d'y poser `octets` de plus : un gros
    /// arbre a son paquet, pour ne pas garder les deux en mémoire.
    pub(crate) fn deborde(&self, octets: usize) -> bool {
        !self.contenu.is_empty() && self.octets.len() + octets > TAILLE + MAX_MORCEAU
    }

    /// Compresse, chiffre et ajoute un morceau.
    pub(crate) fn ajouter(
        &mut self,
        cles: &Cles,
        zstd: &mut Compressor<'static>,
        id: Empreinte,
        clair: &[u8],
    ) -> Result<Place, CoffreError> {
        let debut = self.octets.len();
        cles.chiffrer_avec(&mut self.octets, |sortie| {
            // Le format note 0 pour « pas compressé » : un morceau vide reste
            // brut.
            if clair.is_empty() {
                return Ok(());
            }
            let ici = sortie.len();
            sortie.resize(ici + compress_bound(clair.len()), 0);
            let n = zstd
                .compress_to_buffer(clair, &mut sortie[ici..])
                .map_err(|_| CoffreError::Interne("compression impossible"))?;
            sortie.truncate(ici + n);
            Ok(())
        })?;
        // Sans perte : un paquet reste sous 24 + 64 Mio et des poussières.
        let place = Place {
            paquet: self.numero,
            debut: debut as u32,
            taille: (self.octets.len() - debut) as u32,
            clair: clair.len() as u32,
        };
        self.contenu.push((id, place));
        Ok(place)
    }

    /// Vrai s'il faut l'écrire : `taille` atteinte, ou assez de morceaux pour remplir
    /// à lui seul un fichier d'index.
    pub(crate) fn plein(&self, taille: usize) -> bool {
        self.octets.len() >= taille || self.contenu.len() >= PAR_FICHIER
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
        let mut zstd = Compressor::new(3).unwrap();
        p.ajouter(&cles, &mut zstd, a, b"").unwrap();
        let place = p.ajouter(&cles, &mut zstd, b, &[b'b'; 300]).unwrap();
        assert_eq!((place.debut, place.clair), (32, 300));
        let taille = u8::try_from(place.taille).unwrap();
        let fin = 32 + place.taille as usize;
        let (nom, octets, _) = p.fermer(&cles).unwrap();
        assert_eq!(nom, Empreinte::de(&octets));
        let (corps, n) = octets.split_last_chunk::<4>().unwrap();
        let n = u32::from_le_bytes(*n) as usize;
        assert_eq!(corps.len(), fin + n);
        let liste = cles.dechiffrer(corps[fin..].to_vec()).unwrap();
        let attendu = [
            &[1, 32, 0, 0, 0][..],
            a.octets(),
            &[3, taille, 0, 0, 0, 44, 1, 0, 0],
            b.octets(),
        ];
        assert_eq!(liste, attendu.concat());
    }
}
