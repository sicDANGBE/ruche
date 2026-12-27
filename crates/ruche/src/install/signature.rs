//! La fiche signée d'une version : son numéro, ses fichiers, d'où l'on y passe.
//!
//! Signée par `ssh-keygen -Y sign -n ruche-version` (`scripts/signer.sh`).
//! Format de la signature : `PROTOCOL.sshsig` d'OpenSSH.

use data_encoding::BASE64;
use ring::signature::{ED25519, UnparsedPublicKey};
use ruche_config::matrice::{Version, version};
use sha2::{Digest, Sha256, Sha512};

/// Clés qui signent les versions.
pub const CLES: &str = include_str!("../../../../packaging/cles-de-version.pub");
/// Une signature faite pour autre chose (git, un courriel) ne vaut rien ici.
const USAGE: &[u8] = b"ruche-version";
const MAGIE: &[u8] = b"SSHSIG";
const ALGO: &[u8] = b"ssh-ed25519";

/// Fiche d'une version, dont la signature a été vérifiée.
#[derive(Debug, PartialEq, Eq)]
pub struct Fiche {
    version: Version,
    depuis: Vec<(u64, u64)>,
    fichiers: Vec<(String, String)>,
}

/// Lit les champs du format d'échange de SSH : longueur sur 4 octets, contenu.
struct Champs<'a>(&'a [u8]);

impl<'a> Champs<'a> {
    fn prendre(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    fn nombre(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.prendre(4)?.try_into().ok()?))
    }

    fn champ(&mut self) -> Option<&'a [u8]> {
        let n = self.nombre()?;
        self.prendre(usize::try_from(n).ok()?)
    }

    /// Contenu d'un bloc `ssh-ed25519` : une clé ou une signature.
    fn ed25519(bloc: &'a [u8]) -> Option<&'a [u8]> {
        let mut c = Champs(bloc);
        let ok = c.champ()? == ALGO;
        let contenu = c.champ()?;
        (ok && c.0.is_empty()).then_some(contenu)
    }
}

/// Blocs de clé d'un fichier de clés publiques OpenSSH.
fn cles(texte: &str) -> Vec<Vec<u8>> {
    let lignes = texte.lines().filter(|l| !l.starts_with('#'));
    lignes
        .filter_map(|l| l.strip_prefix("ssh-ed25519 ")?.split(' ').next())
        .filter_map(|b| BASE64.decode(b.as_bytes()).ok())
        .collect()
}

/// `None` : signature illisible, faite pour autre chose, par une autre clé, ou fausse.
fn signee(message: &[u8], signature: &str, cles: &[Vec<u8>]) -> Option<()> {
    let corps: String = signature
        .trim()
        .strip_prefix("-----BEGIN SSH SIGNATURE-----")?
        .strip_suffix("-----END SSH SIGNATURE-----")?
        .split_whitespace()
        .collect();
    let brut = BASE64.decode(corps.as_bytes()).ok()?;
    let mut c = Champs(&brut);
    if c.prendre(MAGIE.len())? != MAGIE || c.nombre()? != 1 {
        return None;
    }
    let (cle, usage, reserve, hachage, sig) =
        (c.champ()?, c.champ()?, c.champ()?, c.champ()?, c.champ()?);
    if usage != USAGE || !c.0.is_empty() || !cles.iter().any(|k| k == cle) {
        return None;
    }
    let empreinte = match hachage {
        b"sha512" => Sha512::digest(message).to_vec(),
        b"sha256" => Sha256::digest(message).to_vec(),
        _ => return None,
    };
    let mut signe = MAGIE.to_vec();
    for champ in [usage, reserve, hachage, &empreinte] {
        signe.extend(u32::try_from(champ.len()).ok()?.to_be_bytes());
        signe.extend(champ);
    }
    UnparsedPublicKey::new(&ED25519, Champs::ed25519(cle)?)
        .verify(&signe, Champs::ed25519(sig)?)
        .ok()
}

impl Fiche {
    /// Vérifie la signature, puis lit la fiche.
    pub fn verifier(fiche: &[u8], signature: &str, autorisees: &str) -> Result<Self, String> {
        signee(fiche, signature, &cles(autorisees))
            .ok_or("la signature n'est pas celle de Ruche : rien n'a été modifié")?;
        std::str::from_utf8(fiche)
            .ok()
            .and_then(Self::lire)
            .ok_or_else(|| "la fiche de la version est illisible : rien n'a été modifié".into())
    }

    /// Les lignes inconnues sont pour des versions plus récentes.
    fn lire(texte: &str) -> Option<Self> {
        let (mut numero, mut depuis, mut fichiers) = (None, vec![], vec![]);
        for l in texte.lines() {
            if let Some(v) = l.strip_prefix("version ") {
                if numero.replace(version(v)?).is_some() {
                    return None;
                }
            } else if let Some(d) = l.strip_prefix("depuis ") {
                for m in d.split_whitespace() {
                    let v = version(&format!("{m}.0"))?;
                    depuis.push((v.0, v.1));
                }
            } else if let Some((h, nom)) = l.split_once("  ")
                && h.len() == 64
            {
                fichiers.push((nom.to_owned(), h.to_owned()));
            }
        }
        let version = numero?;
        Some(Self {
            version,
            depuis,
            fichiers,
        })
    }

    /// Empreinte de `nom`, si c'est bien la fiche de `voulue` et qu'on y passe
    /// directement depuis `ici`.
    pub fn empreinte(&self, nom: &str, ici: Version, voulue: Version) -> Result<&str, String> {
        if self.version != voulue {
            return Err("cette fiche est celle d'une autre version : rien n'a été modifié".into());
        }
        let v = self.version;
        if (ici.0, ici.1) != (v.0, v.1) && !self.depuis.contains(&(ici.0, ici.1)) {
            let d: Vec<_> = self
                .depuis
                .iter()
                .map(|(a, b)| format!("{a}.{b}"))
                .collect();
            return Err(format!(
                "on ne passe pas directement de la {}.{} à la {}.{} : passez d'abord par la {}, avec `sudo ruche update <version>`",
                ici.0,
                ici.1,
                v.0,
                v.1,
                d.join(" ou la ")
            ));
        }
        let f = self.fichiers.iter().find(|(n, _)| n == nom);
        f.map(|(_, h)| h.as_str())
            .ok_or_else(|| format!("cette version n'a pas de programme {nom}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Faits par ssh-keygen avec une clé d'essai, jetée depuis.
    const FICHE: &[u8] = include_bytes!("essai-signature/fiche");
    const BONNE: &str = include_str!("essai-signature/bonne.sig");
    const CLE: &str = include_str!("essai-signature/cle.pub");

    #[test]
    fn signature_of_ssh_keygen_accepted() {
        let f = Fiche::verifier(FICHE, BONNE, CLE).unwrap();
        let h = "a".repeat(64);
        assert_eq!(f.empreinte("ruche-x86_64", (0, 4, 2), (0, 5, 0)), Ok(&*h));
        assert_eq!(f.empreinte("ruche-x86_64", (0, 5, 0), (0, 5, 0)), Ok(&*h));
        assert!(f.empreinte("ruche-x86_64", (0, 4, 2), (0, 5, 1)).is_err());
        assert!(f.empreinte("ruche-riscv", (0, 4, 2), (0, 5, 0)).is_err());
        let loin = f.empreinte("ruche-x86_64", (0, 2, 0), (0, 5, 0));
        assert!(loin.unwrap_err().contains("la 0.3 ou la 0.4"));
    }

    #[test]
    fn the_two_keys_of_this_program_are_readable() {
        let c = cles(CLES);
        assert_eq!(c.len(), 2);
        assert!(
            c.iter()
                .all(|k| Champs::ed25519(k).is_some_and(|k| k.len() == 32))
        );
        assert!(Fiche::verifier(FICHE, BONNE, CLES).is_err());
    }

    #[test]
    fn everything_else_refused() {
        let mut autre = FICHE.to_vec();
        autre[8] ^= 1;
        assert!(Fiche::verifier(&autre, BONNE, CLE).is_err());
        for s in [
            include_str!("essai-signature/autre-cle.sig"),
            include_str!("essai-signature/autre-usage.sig"),
            "",
            "-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----",
        ] {
            assert!(Fiche::verifier(FICHE, s, CLE).is_err(), "{s}");
        }
        assert!(Fiche::verifier(FICHE, BONNE, "").is_err());
        assert!(Fiche::verifier(FICHE, BONNE, "# rien\n").is_err());
        // Chaque octet de la signature compte.
        let l: Vec<&str> = BONNE.lines().collect();
        let corps = l[1..l.len() - 1].concat();
        let brut = BASE64.decode(corps.as_bytes()).unwrap();
        for i in 0..brut.len() {
            let mut b = brut.clone();
            b[i] ^= 1;
            let s = format!("{}\n{}\n{}", l[0], BASE64.encode(&b), l[l.len() - 1]);
            assert!(Fiche::verifier(FICHE, &s, CLE).is_err(), "octet {i}");
        }
    }

    #[test]
    fn two_versions_in_a_sheet_refused() {
        assert_eq!(Fiche::lire("version 0.5.0\nversion 0.6.0\n"), None);
        assert_eq!(Fiche::lire("depuis 0.4\n"), None);
    }
}
