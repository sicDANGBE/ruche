//! Signatures SSH des commits (`git config gpg.format ssh`), au format SSHSIG.

use data_encoding::BASE64;
use ring::digest::{SHA256, SHA512, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use ruche_core::{CleSsh, champ_ssh};
use serde::{Deserialize, Serialize};

/// Ce que vaut la signature d'un commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Signature {
    /// Signé par cette clé, déclarée.
    Valide(String),
    /// Bien signé, par une clé qui n'est pas déclarée.
    Inconnue(String),
    /// La signature ne correspond pas, ou ne se lit pas.
    Invalide(String),
    /// Pas de signature.
    Absente,
}

/// Forme courte d'une clé, celle de `ssh-keygen -l`.
pub(crate) fn empreinte(cle: &CleSsh) -> String {
    let h = data_encoding::BASE64_NOPAD.encode(digest(&SHA256, &cle.blob()).as_ref());
    format!("SHA256:{h}")
}

const MAGIE: &[u8] = b"SSHSIG";
/// Usage que Git donne à ses signatures : une clé qui signe autre chose ne
/// signe pas un commit.
const USAGE: &[u8] = b"git";
/// Doigt posé sur une clé physique.
const PRESENCE: u8 = 1;

fn champ(out: &mut Vec<u8>, c: &[u8]) {
    out.extend((c.len() as u32).to_be_bytes());
    out.extend(c);
}

/// Contrôle `armure`, la signature de `message`.
pub(crate) fn controler(armure: &str, message: &[u8], admises: &[CleSsh]) -> Signature {
    match lire(armure, message) {
        Ok(cle) if admises.contains(&cle) => Signature::Valide(empreinte(&cle)),
        Ok(cle) => Signature::Inconnue(empreinte(&cle)),
        Err(e) => Signature::Invalide(e.into()),
    }
}

/// La clé qui a signé `message`.
fn lire(armure: &str, message: &[u8]) -> Result<CleSsh, &'static str> {
    const ABIMEE: &str = "signature illisible";
    let texte = armure
        .trim()
        .strip_prefix("-----BEGIN SSH SIGNATURE-----")
        .ok_or("signature d'un autre genre que SSH (GPG ou X.509)")?
        .strip_suffix("-----END SSH SIGNATURE-----")
        .ok_or(ABIMEE)?;
    let texte: String = texte.split_whitespace().collect();
    let octets = BASE64.decode(texte.as_bytes()).map_err(|_| ABIMEE)?;
    let b = &mut octets.strip_prefix(MAGIE).ok_or(ABIMEE)?;
    let (version, reste) = b.split_first_chunk::<4>().ok_or(ABIMEE)?;
    if u32::from_be_bytes(*version) != 1 {
        return Err(ABIMEE);
    }
    *b = reste;
    let mut suivant = || champ_ssh(b).ok_or(ABIMEE);
    let (cle, usage, reserve) = (suivant()?, suivant()?, suivant()?);
    let (hachage, mut signature) = (suivant()?, suivant()?);
    if !b.is_empty() {
        return Err(ABIMEE);
    }
    let cle = CleSsh::du_blob(cle).map_err(|_| "clé d'un autre genre que `ed25519`")?;
    if usage != USAGE {
        return Err("signature faite pour un autre usage que Git");
    }
    let algo = match hachage {
        b"sha512" => &SHA512,
        b"sha256" => &SHA256,
        _ => return Err(ABIMEE),
    };
    let mut signe = MAGIE.to_vec();
    for c in [usage, reserve, hachage, digest(algo, message).as_ref()] {
        champ(&mut signe, c);
    }
    let s = &mut signature;
    let genre = champ_ssh(s).ok_or(ABIMEE)?;
    if champ_ssh(&mut &cle.blob()[..]) != Some(genre) {
        return Err(ABIMEE);
    }
    let valeur = champ_ssh(s).ok_or(ABIMEE)?;
    match (cle.application(), &**s) {
        (None, []) => {}
        (Some(application), suite @ [drapeaux, _, _, _, _]) => {
            if drapeaux & PRESENCE == 0 {
                return Err("clé physique utilisée sans confirmation");
            }
            signe = [
                digest(&SHA256, application.as_bytes()).as_ref(),
                suite,
                digest(&SHA256, &signe).as_ref(),
            ]
            .concat();
        }
        _ => return Err(ABIMEE),
    }
    UnparsedPublicKey::new(&ED25519, cle.octets())
        .verify(&signe, valeur)
        .map_err(|_| "la signature ne correspond pas au commit")?;
    Ok(cle)
}

#[cfg(test)]
mod tests {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    /// Faite par `ssh-keygen -Y sign -n git` (OpenSSH), sur `MESSAGE`.
    const VRAIE: &str = include_str!("../tests/fixtures/message.sig");
    const CLE: &str = include_str!("../tests/fixtures/cle.pub");
    const MESSAGE: &[u8] = b"tree 1234\n\nun commit\n";

    fn cle() -> CleSsh {
        CLE.parse().unwrap()
    }

    #[test]
    fn a_real_signature_is_checked() {
        let e = empreinte(&cle());
        assert_eq!(e, include_str!("../tests/fixtures/cle.empreinte").trim());
        let s = controler(VRAIE, MESSAGE, &[cle()]);
        assert_eq!(s, Signature::Valide(e.clone()));
        assert_eq!(controler(VRAIE, MESSAGE, &[]), Signature::Inconnue(e));
        let autre = controler(VRAIE, b"tree 1235\n\nun commit\n", &[cle()]);
        assert!(matches!(autre, Signature::Invalide(_)));
    }

    #[test]
    fn any_damage_is_refused_without_panic() {
        let corps: String = VRAIE.lines().filter(|l| !l.starts_with("---")).collect();
        let bon = BASE64.decode(corps.as_bytes()).unwrap();
        let armure = |b: &[u8]| {
            format!(
                "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----",
                BASE64.encode(b)
            )
        };
        assert!(matches!(
            controler(&armure(&bon), MESSAGE, &[cle()]),
            Signature::Valide(_)
        ));
        for i in 0..bon.len() {
            let mut b = bon.clone();
            b[i] ^= 1;
            for abimee in [&b[..], &bon[..i]] {
                let s = controler(&armure(abimee), MESSAGE, &[cle()]);
                assert!(!matches!(s, Signature::Valide(_)), "octet {i} : {s:?}");
            }
        }
        let gpg = "-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----";
        let Signature::Invalide(e) = controler(gpg, MESSAGE, &[cle()]) else {
            panic!()
        };
        assert!(e.contains("GPG"));
    }

    /// Signature comme en fait une clé de sécurité, d'après PROTOCOL.u2f.
    fn materielle(drapeaux: u8, usage: &[u8]) -> (CleSsh, String) {
        let p = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let genre = b"sk-ssh-ed25519@openssh.com";
        let mut blob = vec![];
        for c in [&genre[..], p.public_key().as_ref(), b"ssh:"] {
            champ(&mut blob, c);
        }
        let mut signe = MAGIE.to_vec();
        for c in [usage, b"", b"sha512", digest(&SHA512, MESSAGE).as_ref()] {
            champ(&mut signe, c);
        }
        let suite = [drapeaux, 0, 0, 0, 9];
        let app = digest(&SHA256, b"ssh:");
        let h = digest(&SHA256, &signe);
        let s = p.sign(&[app.as_ref(), &suite, h.as_ref()].concat());
        let mut signature = vec![];
        champ(&mut signature, genre);
        champ(&mut signature, s.as_ref());
        signature.extend(suite);
        let mut tout = [MAGIE, &1u32.to_be_bytes()].concat();
        for c in [&blob, usage, b"", b"sha512", &signature] {
            champ(&mut tout, c);
        }
        let a = format!(
            "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----",
            BASE64.encode(&tout)
        );
        (CleSsh::du_blob(&blob).unwrap(), a)
    }

    #[test]
    fn a_security_key_must_have_been_touched() {
        let (cle, a) = materielle(PRESENCE, b"git");
        let cles = [cle];
        assert!(matches!(
            controler(&a, MESSAGE, &cles),
            Signature::Valide(_)
        ));
        let (_, a) = materielle(0, b"git");
        assert!(matches!(
            controler(&a, MESSAGE, &cles),
            Signature::Invalide(_)
        ));
        let (_, a) = materielle(PRESENCE, b"file");
        assert!(matches!(
            controler(&a, MESSAGE, &cles),
            Signature::Invalide(_)
        ));
    }
}
