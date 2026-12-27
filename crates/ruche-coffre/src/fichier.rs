//! Fichiers hors paquets : index, verrous et instantanés. Leur contenu est
//! compressé, chiffré d'un bloc, et rangé sous son empreinte.

use std::io::Read;

use crate::chiffre::Cles;
use crate::{CoffreError, Empreinte, Support};

/// Niveau de compression de zstd.
pub(crate) const NIVEAU: i32 = 3;
/// Premier octet d'un contenu compressé ; un JSON brut commence par `{` ou `[`.
const COMPRESSE: u8 = 2;
/// Un index de 50 000 morceaux fait 9 Mio.
const MAX_CLAIR: u64 = 256 << 20;

/// Range une erreur du support avec le nom du fichier.
pub(crate) fn sur(fichier: &str) -> impl FnOnce(std::io::Error) -> CoffreError {
    move |cause| CoffreError::Support {
        fichier: fichier.to_owned(),
        cause,
    }
}

/// Écrit `json` dans `dossier` et rend son nom.
pub(crate) fn ranger(
    support: &dyn Support,
    cles: &Cles,
    dossier: &str,
    json: &[u8],
) -> Result<Empreinte, CoffreError> {
    let mut clair = vec![COMPRESSE];
    zstd::stream::copy_encode(json, &mut clair, NIVEAU)
        .map_err(|_| CoffreError::Interne("compression impossible"))?;
    let mut bloc = Vec::new();
    cles.chiffrer(&clair, &mut bloc)?;
    let nom = Empreinte::de(&bloc);
    let chemin = format!("{dossier}/{nom}");
    support.ecrire(&chemin, &bloc).map_err(sur(&chemin))?;
    Ok(nom)
}

/// Relit un fichier de `dossier`, après l'avoir comparé à son nom puis à son
/// sceau.
pub(crate) fn relire(
    support: &dyn Support,
    cles: &Cles,
    dossier: &str,
    nom: &Empreinte,
) -> Result<Vec<u8>, CoffreError> {
    let chemin = format!("{dossier}/{nom}");
    let bloc = support.lire(&chemin, 0, None).map_err(sur(&chemin))?;
    let clair = (Empreinte::de(&bloc) == *nom)
        .then(|| cles.dechiffrer(&bloc))
        .flatten();
    drop(bloc);
    clair
        .and_then(decompresser)
        .ok_or(CoffreError::Altere(chemin))
}

fn decompresser(clair: Vec<u8>) -> Option<Vec<u8>> {
    match clair.first()? {
        b'{' | b'[' => Some(clair),
        &COMPRESSE => {
            let mut json = Vec::new();
            let lecteur = zstd::stream::read::Decoder::new(&clair[1..]).ok()?;
            lecteur.take(MAX_CLAIR + 1).read_to_end(&mut json).ok()?;
            (json.len() as u64 <= MAX_CLAIR).then_some(json)
        }
        _ => None,
    }
}

/// Fichiers de `dossier` qui portent un nom du format ; le reste est ignoré.
pub(crate) fn noms(support: &dyn Support, dossier: &str) -> Result<Vec<Empreinte>, CoffreError> {
    let liste = support.lister(dossier).map_err(sur(dossier))?;
    Ok(liste
        .iter()
        .filter_map(|(nom, _)| Empreinte::lire(nom))
        .collect())
}
