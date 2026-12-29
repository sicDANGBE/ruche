//! Fichiers hors paquets : index, verrous et instantanés. Leur contenu est
//! compressé, chiffré d'un bloc, et rangé sous son empreinte.

use std::io::{self, Read};

use crate::chiffre::Cles;
use crate::{CoffreError, Empreinte, Support};

/// Niveau de compression de zstd.
pub(crate) const NIVEAU: i32 = 3;
/// Premier octet d'un contenu compressé ; un JSON brut commence par `{` ou `[`.
const COMPRESSE: u8 = 2;
/// Plus gros fichier `config`, clé ou verrou : ils font moins d'un Kio.
pub(crate) const MAX_PETIT: usize = 64 << 10;

/// Range une erreur du support avec le nom du fichier.
pub(crate) fn sur(fichier: &str) -> impl FnOnce(io::Error) -> CoffreError {
    move |cause| CoffreError::Support {
        fichier: fichier.to_owned(),
        cause,
    }
}

/// Comme `sur`, pour une lecture : un fichier trop court, trop gros ou qui
/// n'est pas un vrai fichier a été abîmé.
pub(crate) fn lu(fichier: &str) -> impl FnOnce(io::Error) -> CoffreError {
    use io::ErrorKind::{FileTooLarge, InvalidData, UnexpectedEof};
    move |cause| match cause.kind() {
        FileTooLarge | InvalidData | UnexpectedEof => CoffreError::Altere(fichier.to_owned()),
        _ => sur(fichier)(cause),
    }
}

/// Vrai si c'est ce fichier que le disque refuse : secteur mort, ou structure abîmée que le
/// système de fichiers ne veut plus suivre.
pub(crate) fn refuse(e: &io::Error) -> bool {
    use rustix::io::Errno;
    let abimes = [Errno::IO, Errno::UCLEAN, Errno::BADMSG];
    e.raw_os_error()
        .is_some_and(|n| abimes.contains(&Errno::from_raw_os_error(n)))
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
/// sceau. Il ne peut dépasser `max` octets, ni chiffré ni en clair.
pub(crate) fn relire(
    support: &dyn Support,
    cles: &Cles,
    dossier: &str,
    nom: &Empreinte,
    max: usize,
) -> Result<Vec<u8>, CoffreError> {
    let chemin = format!("{dossier}/{nom}");
    let bloc = support.lire_tout(&chemin, max).map_err(lu(&chemin))?;
    (Empreinte::de(&bloc) == *nom)
        .then(|| cles.dechiffrer(bloc))
        .flatten()
        .and_then(|clair| decompresser(clair, max))
        .ok_or(CoffreError::Altere(chemin))
}

fn decompresser(clair: Vec<u8>, max: usize) -> Option<Vec<u8>> {
    match clair.first()? {
        b'{' | b'[' => Some(clair),
        &COMPRESSE => {
            let mut json = Vec::new();
            let lecteur = zstd::stream::read::Decoder::new(&clair[1..]).ok()?;
            lecteur.take(max as u64 + 1).read_to_end(&mut json).ok()?;
            (json.len() <= max).then_some(json)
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
