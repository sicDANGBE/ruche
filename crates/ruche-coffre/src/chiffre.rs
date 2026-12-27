//! Chiffrement des dépôts restic : AES-256-CTR, puis Poly1305-AES sur le
//! texte chiffré. Tout bloc s'écrit `nonce (16) || chiffré || sceau (16)`.
//!
//! Rien n'est inventé ici : la page « Design » de restic fixe chaque choix, et
//! les primitives viennent de bibliothèques. Le sceau est toujours vérifié
//! avant de déchiffrer.

use std::fmt;

use aes::cipher::{BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher};
use aes::{Aes128, Aes256};
use poly1305::Poly1305;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::texte::{base64_ecrit, base64_lu};
use crate::{CoffreError, Empreinte};

/// Ce que le chiffrement ajoute à chaque bloc.
pub(crate) const SURPOIDS: usize = NONCE + SCEAU;
const NONCE: usize = 16;
const SCEAU: usize = 16;

/// Réglage de scrypt pour les dépôts que nous créons : N = 2^15.
const LOG_N: u8 = 15;
const R: u32 = 8;
const P: u32 = 1;
/// Le fichier de clé n'est pas protégé avant d'être ouvert : bornes à ce qu'il
/// peut faire dépenser (128 Mio de mémoire, et du temps).
const MAX_MEMOIRE: u64 = 128 << 20;
const MAX_P: u32 = 64;

/// Octets tirés du noyau.
pub(crate) fn hasard<const N: usize>() -> Result<[u8; N], CoffreError> {
    let mut octets = [0; N];
    SystemRandom::new()
        .fill(&mut octets)
        .map_err(|_| CoffreError::Alea)?;
    Ok(octets)
}

/// Poly1305-AES : la clé à usage unique est `r`, puis `s = AES-128(k, nonce)`.
/// `Poly1305` masque lui-même les bits interdits de `r`.
fn sceau(k: &[u8; 16], r: &[u8; 16], nonce: &[u8; NONCE], message: &[u8]) -> [u8; SCEAU] {
    let mut s = (*nonce).into();
    Aes128::new(k.into()).encrypt_block(&mut s);
    let mut unique = Zeroizing::new([0; 32]);
    unique[..16].copy_from_slice(r);
    unique[16..].copy_from_slice(&s);
    s.as_mut_slice().zeroize();
    Poly1305::new((&*unique).into())
        .compute_unpadded(message)
        .into()
}

/// Comparaison en temps constant.
fn pareils(a: &[u8; SCEAU], b: &[u8; SCEAU]) -> bool {
    std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (a, b)| acc | (a ^ b))) == 0
}

/// Jeu de clés : une pour chiffrer, deux pour sceller. Effacé à la
/// destruction, jamais affiché.
#[derive(Zeroize, ZeroizeOnDrop)]
pub(crate) struct Cles {
    chiffre: [u8; 32],
    k: [u8; 16],
    r: [u8; 16],
}

impl fmt::Debug for Cles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cles(***)")
    }
}

impl Cles {
    /// Clés neuves, pour un nouveau dépôt.
    pub(crate) fn neuves() -> Result<Self, CoffreError> {
        Ok(Self::de(&Zeroizing::new(hasard()?)))
    }

    /// 32 octets pour AES-256, puis `k` et `r`.
    fn de(octets: &[u8; 64]) -> Self {
        let mut cles = Cles {
            chiffre: [0; 32],
            k: [0; 16],
            r: [0; 16],
        };
        cles.chiffre.copy_from_slice(&octets[..32]);
        cles.k.copy_from_slice(&octets[32..48]);
        cles.r.copy_from_slice(&octets[48..]);
        cles
    }

    /// Clés tirées d'un mot de passe par scrypt.
    fn du_mot_de_passe(mot_de_passe: &str, sel: &[u8], (n, r, p): (u64, u32, u32)) -> Option<Self> {
        let memoire = n.checked_mul(128)?.checked_mul(r.into())?;
        if !n.is_power_of_two() || memoire > MAX_MEMOIRE || p > MAX_P {
            return None;
        }
        let reglage = scrypt::Params::new(n.ilog2() as u8, r, p).ok()?;
        let mut octets = Zeroizing::new([0; 64]);
        scrypt::scrypt(mot_de_passe.as_bytes(), sel, &reglage, &mut *octets).ok()?;
        Some(Self::de(&octets))
    }

    fn flux(&self, nonce: &[u8; NONCE]) -> ctr::Ctr128BE<Aes256> {
        ctr::Ctr128BE::new((&self.chiffre).into(), nonce.into())
    }

    /// Ajoute à `sortie` le bloc chiffré de `clair`, sous un nonce neuf.
    pub(crate) fn chiffrer(&self, clair: &[u8], sortie: &mut Vec<u8>) -> Result<(), CoffreError> {
        let nonce = hasard()?;
        sortie.reserve(clair.len() + SURPOIDS);
        sortie.extend_from_slice(&nonce);
        let debut = sortie.len();
        sortie.extend_from_slice(clair);
        self.flux(&nonce).apply_keystream(&mut sortie[debut..]);
        let sceau = sceau(&self.k, &self.r, &nonce, &sortie[debut..]);
        sortie.extend_from_slice(&sceau);
        Ok(())
    }

    /// Vérifie le sceau de `bloc`, puis le déchiffre. Rien si le bloc a été
    /// modifié ou vient d'une autre clé.
    pub(crate) fn dechiffrer(&self, bloc: &[u8]) -> Option<Vec<u8>> {
        let (nonce, reste) = bloc.split_first_chunk::<NONCE>()?;
        let (chiffre, attendu) = reste.split_last_chunk::<SCEAU>()?;
        if !pareils(&sceau(&self.k, &self.r, nonce, chiffre), attendu) {
            return None;
        }
        let mut clair = chiffre.to_vec();
        self.flux(nonce).apply_keystream(&mut clair);
        Some(clair)
    }

    /// Fichier de `keys/` : ces clés, chiffrées par le mot de passe.
    pub(crate) fn emballer(
        &self,
        mot_de_passe: &str,
        machine: &str,
        date: &str,
    ) -> Result<Vec<u8>, CoffreError> {
        let sel = hasard::<64>()?;
        let enveloppe = Cles::du_mot_de_passe(mot_de_passe, &sel, (1 << LOG_N, R, P))
            .ok_or(CoffreError::Interne("réglage de scrypt refusé"))?;
        // Réservé d'avance : agrandir laisserait une copie en mémoire.
        let mut clair = Zeroizing::new(String::with_capacity(256));
        clair.push_str("{\"mac\":{\"k\":\"");
        base64_ecrit(&self.k, &mut clair);
        clair.push_str("\",\"r\":\"");
        base64_ecrit(&self.r, &mut clair);
        clair.push_str("\"},\"encrypt\":\"");
        base64_ecrit(&self.chiffre, &mut clair);
        clair.push_str("\"}");
        let mut chiffre = Vec::new();
        enveloppe.chiffrer(clair.as_bytes(), &mut chiffre)?;
        let (mut salt, mut data) = (String::new(), String::new());
        base64_ecrit(&sel, &mut salt);
        base64_ecrit(&chiffre, &mut data);
        let fichier = serde_json::json!({
            "created": date,
            "username": "ruche-coffre",
            "hostname": machine,
            "kdf": "scrypt",
            "N": 1u64 << LOG_N,
            "r": R,
            "p": P,
            "salt": salt,
            "data": data,
        });
        Ok(fichier.to_string().into_bytes())
    }

    /// Ouvre un fichier de `keys/`. `MotDePasse` si ce n'est pas le bon.
    pub(crate) fn deballer(
        fichier: &[u8],
        nom: &str,
        mot_de_passe: &str,
    ) -> Result<Self, CoffreError> {
        let altere = || CoffreError::Altere(nom.to_owned());
        // Le nom d'un fichier de clé est l'empreinte de son contenu.
        if !nom.ends_with(&Empreinte::de(fichier).to_string()) {
            return Err(altere());
        }
        let lu: FichierCle = serde_json::from_slice(fichier).map_err(|_| altere())?;
        if lu.kdf != "scrypt" {
            return Err(CoffreError::Interne("clé de dépôt protégée sans scrypt"));
        }
        let (mut sel, mut bloc) = (vec![0; lu.salt.len()], vec![0; lu.data.len()]);
        let n = base64_lu(&lu.salt, &mut sel).ok_or_else(altere)?;
        sel.truncate(n);
        let n = base64_lu(&lu.data, &mut bloc).ok_or_else(altere)?;
        bloc.truncate(n);
        let enveloppe = Cles::du_mot_de_passe(mot_de_passe, &sel, (lu.n, lu.r, lu.p))
            .ok_or(CoffreError::Interne("réglage de scrypt refusé"))?;
        let clair = Zeroizing::new(enveloppe.dechiffrer(&bloc).ok_or(CoffreError::MotDePasse)?);
        let cles: ClesEcrites = serde_json::from_slice(&clair).map_err(|_| altere())?;
        Ok(Cles {
            chiffre: *cles.encrypt.0,
            k: *cles.mac.k.0,
            r: *cles.mac.r.0,
        })
    }
}

/// Fichier de `keys/`. Machine, utilisateur et date n'y sont que pour
/// l'information.
#[derive(Deserialize)]
struct FichierCle {
    kdf: String,
    #[serde(rename = "N")]
    n: u64,
    r: u32,
    p: u32,
    salt: String,
    data: String,
}

#[derive(Deserialize)]
struct ClesEcrites {
    mac: ClesSceau,
    encrypt: Secret<32>,
}

#[derive(Deserialize)]
struct ClesSceau {
    k: Secret<16>,
    r: Secret<16>,
}

/// Secret lu du base64 sans passer par une chaîne qu'il faudrait effacer.
struct Secret<const N: usize>(Zeroizing<[u8; N]>);

impl<'de, const N: usize> Deserialize<'de> for Secret<N> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Lecteur<const N: usize>;
        impl<const N: usize> serde::de::Visitor<'_> for Lecteur<N> {
            type Value = Secret<N>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{N} octets en base64")
            }
            // Le message d'erreur ne reprend pas le texte lu.
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Secret<N>, E> {
                let mut octets = Zeroizing::new([0; N]);
                match base64_lu(v, &mut *octets) {
                    Some(n) if n == N => Ok(Secret(octets)),
                    _ => Err(E::custom("clé illisible")),
                }
            }
        }
        d.deserialize_str(Lecteur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texte::hex_lu;

    /// Vecteurs de l'annexe B de « The Poly1305-AES message-authentication
    /// code » (D. J. Bernstein), avec r, k, nonce et sceau.
    #[test]
    fn poly1305_aes_matches_known_vectors() {
        let message3 =
            hex_lu::<32>("663cea190ffb83d89593f3f476b6bc24d7e679107ea26adb8caf6652d0656136")
                .unwrap();
        let message4 = hex_lu::<63>("ab0812724a7f1e342742cbed374d94d136c6b8795d45b3819830f2c04491faf0990c62e48b8018b2c3e4a0fa3134cb67fa83e158c994d961c4cb21095c1bf9").unwrap();
        let cas: [(&[u8], [&str; 4]); 4] = [
            (
                &[0xf3, 0xf6],
                [
                    "851fc40c3467ac0be05cc20404f3f700",
                    "ec074c835580741701425b623235add6",
                    "fb447350c4e868c52ac3275cf9d4327e",
                    "f4c633c3044fc145f84f335cb81953de",
                ],
            ),
            (
                &[],
                [
                    "a0f3080000f46400d0c7e9076c834403",
                    "75deaa25c09f208e1dc4ce6b5cad3fbf",
                    "61ee09218d29b0aaed7e154a2c5509cc",
                    "dd3fab2251f11ac759f0887129cc2ee7",
                ],
            ),
            (
                &message3,
                [
                    "48443d0bb0d21109c89a100b5ce2c208",
                    "6acb5f61a7176dd320c5c1eb2edcdc74",
                    "ae212a55399729595dea458bc621ff0e",
                    "0ee1c16bb73f0f4fd19881753c01cdbe",
                ],
            ),
            (
                &message4,
                [
                    "12976a08c4426d0ce8a82407c4f48207",
                    "e1a5668a4d5b66a5f68cc5424ed5982d",
                    "9ae831e743978d3a23527c7128149e3a",
                    "5154ad0d2cb26e01274fc51148491f1b",
                ],
            ),
        ];
        for (message, champs) in cas {
            let [r, k, nonce, attendu] = champs.map(|t| hex_lu::<16>(t).unwrap());
            assert_eq!(sceau(&k, &r, &nonce, message), attendu);
            // Les bits de r que Poly1305 ignore ne changent rien : c'est le
            // masquage, fait ici et non par celui qui range la clé.
            let mut sale = r;
            for i in [3, 7, 11, 15] {
                sale[i] |= 0xf0;
            }
            for i in [4, 8, 12] {
                sale[i] |= 0x03;
            }
            assert_eq!(sceau(&k, &sale, &nonce, message), attendu);
        }
    }

    /// Bloc publié dans les essais de restic (`crypto_int_test.go`).
    #[test]
    fn restic_sample_block_decrypts() {
        let cles = Cles {
            chiffre: hex_lu("303e8687b1d7db18421bdc6bb8588ccadac4d59ee87b8ff70c44e635790cafef")
                .unwrap(),
            k: hex_lu("ef4d8824cb80b2bcc5fbff8a9b12a42c").unwrap(),
            r: hex_lu("cc8d4b948ee0ebfe1d415de921d10353").unwrap(),
        };
        let bloc: [u8; 50] = hex_lu(
            "69fb41c62d12def4593bd71757138606338f621aeaeb39da0fe4f99233f8037a54ea63338a813bcf3f75d8c3cc75dddf8750",
        )
        .unwrap();
        assert_eq!(cles.dechiffrer(&bloc).unwrap(), b"Dies ist ein Test!");
        for i in 0..bloc.len() {
            let mut abime = bloc;
            abime[i] ^= 0x10;
            assert_eq!(cles.dechiffrer(&abime), None, "octet {i}");
            assert_eq!(cles.dechiffrer(&bloc[..i]), None, "coupé à {i}");
        }
    }

    #[test]
    fn blocks_of_every_size_come_back() {
        let cles = Cles::neuves().unwrap();
        for taille in [0, 1, 15, 16, 17, 31, 32, 33, 1000, 100_001] {
            let clair: Vec<u8> = (0..taille).map(|i| i as u8).collect();
            let mut bloc = b"avant".to_vec();
            cles.chiffrer(&clair, &mut bloc).unwrap();
            assert_eq!(bloc.len(), 5 + taille + SURPOIDS);
            assert_eq!(cles.dechiffrer(&bloc[5..]).unwrap(), clair);
            assert_eq!(Cles::neuves().unwrap().dechiffrer(&bloc[5..]), None);
        }
    }

    #[test]
    fn hostile_key_file_cannot_ask_for_the_whole_memory() {
        for reglage in [
            (1 << 40, 8, 1),
            (u64::MAX, 8, 1),
            (1 << 15, u32::MAX, 1),
            (1 << 15, 8, u32::MAX),
            (1000, 8, 1),
            (0, 8, 1),
            (1 << 15, 0, 1),
        ] {
            assert!(
                Cles::du_mot_de_passe("x", b"sel", reglage).is_none(),
                "{reglage:?}"
            );
        }
    }

    #[test]
    fn keys_are_never_printed() {
        assert_eq!(format!("{:?}", Cles::neuves().unwrap()), "Cles(***)");
    }
}
