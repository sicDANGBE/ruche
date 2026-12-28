//! Chiffrement des dépôts restic : AES-256-CTR, puis Poly1305-AES sur le
//! texte chiffré. Tout bloc s'écrit `nonce (16) || chiffré || sceau (16)`.
//!
//! Rien n'est inventé ici : la page « Design » de restic fixe chaque choix, et
//! les primitives viennent de bibliothèques. Le sceau est toujours vérifié
//! avant de déchiffrer.

use std::fmt;

use aes::cipher::{BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher};
use aes::{Aes128Enc, Aes256Enc};
use data_encoding::BASE64;
use poly1305::Poly1305;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use zeroize::{Zeroize, Zeroizing};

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
/// peut faire dépenser, en mémoire (128 Mio) et en temps (32 fois le réglage
/// ci-dessus), et à la faiblesse qu'il peut imposer. restic prend N = 2^15,
/// r = 8 et p de 1 à 8 selon la machine.
const MIN_N: u64 = 1 << 14;
const MAX_R: u32 = 32;
const MAX_P: u32 = 32;
const MAX_MEMOIRE: u64 = 128 << 20;
const MAX_TRAVAIL: u64 = 1 << 23;
/// Taille du sel.
const SEL: usize = 64;

/// Remplit `octets` avec l'aléa du noyau.
fn tirer(octets: &mut [u8]) -> Result<(), CoffreError> {
    SystemRandom::new()
        .fill(octets)
        .map_err(|_| CoffreError::Alea)
}

/// Octets tirés du noyau. Pas pour un secret : le retour en laisse une copie.
pub(crate) fn hasard<const N: usize>() -> Result<[u8; N], CoffreError> {
    let mut octets = [0; N];
    tirer(&mut octets)?;
    Ok(octets)
}

/// Efface la pile que l'appel précédent vient de rendre : la bibliothèque AES
/// y laisse des morceaux de son calendrier, d'où la clé se retrouve.
#[inline(never)]
fn effacer_pile() {
    let mut pile = [0u64; 512];
    pile.zeroize();
    std::hint::black_box(&pile);
}

/// Poly1305-AES : la clé à usage unique est `r`, puis `s = AES-128(k, nonce)`.
/// `Poly1305` masque lui-même les bits interdits de `r`.
#[inline(never)]
fn sceau(k: &[u8; 16], r: &[u8; 16], nonce: &[u8; NONCE], message: &[u8]) -> [u8; SCEAU] {
    let mut s = (*nonce).into();
    Aes128Enc::new(k.into()).encrypt_block(&mut s);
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

/// Jeu de clés : 32 octets pour chiffrer avec AES-256, puis `k` et `r`, 16
/// chacun, pour sceller. Effacé à la destruction, jamais affiché. Sur le tas :
/// le déplacer ne laisse pas de copie.
pub(crate) struct Cles(Box<Zeroizing<[u8; 64]>>);

impl fmt::Debug for Cles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cles(***)")
    }
}

impl Cles {
    fn vides() -> Self {
        Cles(Box::new(Zeroizing::new([0; 64])))
    }

    /// Clés neuves, pour un nouveau dépôt.
    pub(crate) fn neuves() -> Result<Self, CoffreError> {
        let mut cles = Self::vides();
        tirer(&mut **cles.0)?;
        Ok(cles)
    }

    /// Clé de chiffrement, `k` et `r`.
    fn parts(&self) -> (&[u8; 32], &[u8; 16], &[u8; 16]) {
        let (chiffre, reste) = self.0.split_first_chunk().expect("64 octets");
        let (k, reste) = reste.split_first_chunk().expect("32 octets");
        (chiffre, k, reste.first_chunk().expect("16 octets"))
    }

    /// Clés tirées d'un mot de passe par scrypt.
    fn du_mot_de_passe(mot_de_passe: &str, sel: &[u8], (n, r, p): (u64, u32, u32)) -> Option<Self> {
        let memoire = n.checked_mul(128)?.checked_mul(r.into())?;
        let travail = n.checked_mul(r.into())?.checked_mul(p.into())?;
        if !n.is_power_of_two()
            || n < MIN_N
            || !(1..=MAX_R).contains(&r)
            || !(1..=MAX_P).contains(&p)
            || memoire > MAX_MEMOIRE
            || travail > MAX_TRAVAIL
            || sel.len() != SEL
        {
            return None;
        }
        let reglage = scrypt::Params::new(n.ilog2() as u8, r, p).ok()?;
        let mut cles = Self::vides();
        scrypt::scrypt(mot_de_passe.as_bytes(), sel, &reglage, &mut **cles.0).ok()?;
        Some(cles)
    }

    /// AES-256-CTR sur place : chiffrer et déchiffrer sont la même opération.
    /// Le calendrier d'AES naît et s'efface ici, sans passer par un appelant.
    fn melanger(&self, nonce: &[u8; NONCE], octets: &mut [u8]) {
        self.melanger_ici(nonce, octets);
        effacer_pile();
    }

    #[inline(never)]
    fn melanger_ici(&self, nonce: &[u8; NONCE], octets: &mut [u8]) {
        ctr::Ctr128BE::<Aes256Enc>::new(self.parts().0.into(), nonce.into())
            .apply_keystream(octets);
    }

    fn sceau(&self, nonce: &[u8; NONCE], message: &[u8]) -> [u8; SCEAU] {
        let (_, k, r) = self.parts();
        let sceau = sceau(k, r, nonce, message);
        effacer_pile();
        sceau
    }

    /// Ajoute à `sortie` le bloc chiffré de `clair`, sous un nonce neuf.
    pub(crate) fn chiffrer(&self, clair: &[u8], sortie: &mut Vec<u8>) -> Result<(), CoffreError> {
        sortie.reserve(clair.len() + SURPOIDS);
        self.chiffrer_avec(sortie, |s| {
            s.extend_from_slice(clair);
            Ok(())
        })
    }

    /// Comme `chiffrer`, mais `ajouter` pose lui-même le clair au bout de
    /// `sortie` : il y est chiffré sur place, sans seconde copie.
    pub(crate) fn chiffrer_avec(
        &self,
        sortie: &mut Vec<u8>,
        ajouter: impl FnOnce(&mut Vec<u8>) -> Result<(), CoffreError>,
    ) -> Result<(), CoffreError> {
        let nonce = hasard()?;
        let avant = sortie.len();
        sortie.extend_from_slice(&nonce);
        let debut = sortie.len();
        if let Err(e) = ajouter(sortie) {
            sortie.truncate(avant);
            return Err(e);
        }
        self.melanger(&nonce, &mut sortie[debut..]);
        let sceau = self.sceau(&nonce, &sortie[debut..]);
        sortie.extend_from_slice(&sceau);
        Ok(())
    }

    /// Vérifie le sceau de `bloc`, puis le déchiffre sur place. Rien si le
    /// bloc a été modifié ou vient d'une autre clé.
    pub(crate) fn dechiffrer(&self, mut bloc: Vec<u8>) -> Option<Vec<u8>> {
        let (nonce, reste) = bloc.split_first_chunk_mut::<NONCE>()?;
        let (chiffre, attendu) = reste.split_last_chunk_mut::<SCEAU>()?;
        if !pareils(&self.sceau(nonce, chiffre), attendu) {
            return None;
        }
        self.melanger(nonce, chiffre);
        bloc.truncate(bloc.len() - SCEAU);
        bloc.drain(..NONCE);
        Some(bloc)
    }

    /// Fichier de `keys/` : ces clés, chiffrées par le mot de passe.
    pub(crate) fn emballer(
        &self,
        mot_de_passe: &str,
        machine: &str,
        date: &str,
    ) -> Result<Vec<u8>, CoffreError> {
        let sel = hasard::<SEL>()?;
        let (cle, k, r) = self.parts();
        let enveloppe = Cles::du_mot_de_passe(mot_de_passe, &sel, (1 << LOG_N, R, P))
            .ok_or(CoffreError::Interne("réglage de scrypt refusé"))?;
        // Réservé d'avance : agrandir laisserait une copie en mémoire.
        let mut clair = Zeroizing::new(String::with_capacity(256));
        clair.push_str("{\"mac\":{\"k\":\"");
        BASE64.encode_append(k, &mut clair);
        clair.push_str("\",\"r\":\"");
        BASE64.encode_append(r, &mut clair);
        clair.push_str("\"},\"encrypt\":\"");
        BASE64.encode_append(cle, &mut clair);
        clair.push_str("\"}");
        let mut chiffre = Vec::new();
        enveloppe.chiffrer(clair.as_bytes(), &mut chiffre)?;
        let fichier = serde_json::json!({
            "created": date,
            "username": "ruche-coffre",
            "hostname": machine,
            "kdf": "scrypt",
            "N": 1u64 << LOG_N,
            "r": R,
            "p": P,
            "salt": BASE64.encode(&sel),
            "data": BASE64.encode(&chiffre),
        });
        Ok(fichier.to_string().into_bytes())
    }

    /// Ouvre un fichier de `keys/`. `MotDePasse` si ce n'est pas le bon.
    pub(crate) fn deballer(
        fichier: &[u8],
        nom: &str,
        mot_de_passe: &str,
    ) -> Result<Self, CoffreError> {
        let cles = Self::deballer_ici(fichier, nom, mot_de_passe);
        effacer_pile();
        cles
    }

    /// Décoder déplace les clés lues d'un appel à l'autre, et chaque
    /// déplacement en laisse une copie sur la pile.
    #[inline(never)]
    fn deballer_ici(fichier: &[u8], nom: &str, mot_de_passe: &str) -> Result<Self, CoffreError> {
        let altere = || CoffreError::Altere(nom.to_owned());
        // Le nom d'un fichier de clé est l'empreinte de son contenu.
        if !nom.ends_with(&Empreinte::de(fichier).to_string()) {
            return Err(altere());
        }
        let lu: FichierCle = serde_json::from_slice(fichier).map_err(|_| altere())?;
        if lu.kdf != "scrypt" {
            return Err(CoffreError::Interne("clé de dépôt protégée sans scrypt"));
        }
        let octets = |t: &str| BASE64.decode(t.as_bytes()).map_err(|_| altere());
        let (sel, bloc) = (octets(&lu.salt)?, octets(&lu.data)?);
        let enveloppe = Cles::du_mot_de_passe(mot_de_passe, &sel, (lu.n, lu.r, lu.p))
            .ok_or(CoffreError::Interne("réglage de scrypt refusé"))?;
        let clair = Zeroizing::new(enveloppe.dechiffrer(bloc).ok_or(CoffreError::MotDePasse)?);
        let lues: ClesEcrites = serde_json::from_slice(&clair).map_err(|_| altere())?;
        let mut cles = Self::vides();
        cles.0[..32].copy_from_slice(lues.encrypt.octets());
        cles.0[32..48].copy_from_slice(lues.mac.k.octets());
        cles.0[48..].copy_from_slice(lues.mac.r.octets());
        Ok(cles)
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

/// Secret de `N` octets lu du base64, sans passer par une chaîne qu'il
/// faudrait effacer. Le décodeur veut un peu plus de place que `N`.
struct Secret<const N: usize>(Zeroizing<[u8; 48]>);

impl<const N: usize> Secret<N> {
    fn octets(&self) -> &[u8] {
        &self.0[..N]
    }
}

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
                let faux = || E::custom("clé illisible");
                let mut octets = Zeroizing::new([0; 48]);
                let place = BASE64.decode_len(v.len()).map_err(|_| faux())?;
                let place = octets.get_mut(..place).ok_or_else(faux)?;
                match BASE64.decode_mut(v.as_bytes(), place) {
                    Ok(n) if n == N => Ok(Secret(octets)),
                    _ => Err(faux()),
                }
            }
        }
        d.deserialize_str(Lecteur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_lu<const N: usize>(texte: &str) -> Option<[u8; N]> {
        let octets = data_encoding::HEXLOWER.decode(texte.as_bytes()).ok()?;
        octets.try_into().ok()
    }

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
        let mut cles = Cles::vides();
        **cles.0 = hex_lu(
            "303e8687b1d7db18421bdc6bb8588ccadac4d59ee87b8ff70c44e635790cafef\
             ef4d8824cb80b2bcc5fbff8a9b12a42ccc8d4b948ee0ebfe1d415de921d10353",
        )
        .unwrap();
        let bloc: [u8; 50] = hex_lu(
            "69fb41c62d12def4593bd71757138606338f621aeaeb39da0fe4f99233f8037a54ea63338a813bcf3f75d8c3cc75dddf8750",
        )
        .unwrap();
        assert_eq!(
            cles.dechiffrer(bloc.to_vec()).unwrap(),
            b"Dies ist ein Test!"
        );
        for i in 0..bloc.len() {
            let mut abime = bloc;
            abime[i] ^= 0x10;
            assert_eq!(cles.dechiffrer(abime.to_vec()), None, "octet {i}");
            assert_eq!(cles.dechiffrer(bloc[..i].to_vec()), None, "coupé à {i}");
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
            assert_eq!(cles.dechiffrer(bloc[5..].to_vec()).unwrap(), clair);
            assert_eq!(Cles::neuves().unwrap().dechiffrer(bloc[5..].to_vec()), None);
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
            (1 << 15, 8, 0),
            // Peu de mémoire, mais un temps sans fin.
            (1, 1 << 20, 64),
            (2, 1 << 19, 64),
            (1 << 17, 8, 32),
            // Trop faible : deviner le mot de passe ne coûterait rien.
            (1, 8, 1),
            (2, 1, 1),
            (1 << 13, 8, 1),
        ] {
            let cles = Cles::du_mot_de_passe("x", &[7; 64], reglage);
            assert!(cles.is_none(), "{reglage:?}");
        }
        // Ce que restic choisit selon la machine.
        for p in [1, 7, 8] {
            assert!(Cles::du_mot_de_passe("x", &[7; 64], (1 << 15, 8, p)).is_some());
        }
        for sel in [0, 3, 63, 65] {
            let cles = Cles::du_mot_de_passe("x", &vec![7; sel], (1 << 15, 8, 1));
            assert!(cles.is_none(), "sel de {sel} octets");
        }
    }

    #[test]
    fn keys_are_never_printed() {
        assert_eq!(format!("{:?}", Cles::neuves().unwrap()), "Cles(***)");
    }

    /// Cherche les clés dans la pile que les appels viennent de rendre.
    #[test]
    fn opening_leaves_no_key_on_the_stack() {
        use std::os::unix::fs::FileExt;
        const PROFONDEUR: usize = 256 << 10;
        // Un fil à part : sa pile est à lui seul, et déjà toute réservée.
        let fil = std::thread::Builder::new().stack_size(4 << 20);
        let trouves = fil.spawn(|| {
            let cles = Cles::neuves().unwrap();
            let fichier = cles.emballer("secret", "essai", "").unwrap();
            let nom = Empreinte::de(&fichier).to_string();
            let mut pile = vec![0; PROFONDEUR];
            let memoire = std::fs::File::open("/proc/self/mem").unwrap();
            let ici = 0u8;
            let ici = std::ptr::from_ref(std::hint::black_box(&ici)) as usize;
            let lues = Cles::deballer(&fichier, &nom, "secret").unwrap();
            memoire
                .read_exact_at(&mut pile, (ici - PROFONDEUR) as u64)
                .unwrap();
            assert!(**lues.0 == **cles.0);
            // Par moitiés de clé : un reste incomplet compte aussi.
            let morceaux = cles.0.chunks(16);
            morceaux
                .map(|c| pile.windows(16).filter(|p| p == &c).count())
                .collect::<Vec<_>>()
        });
        assert_eq!(fil_fini(trouves), [0; 4]);
    }

    fn fil_fini<T>(fil: std::io::Result<std::thread::JoinHandle<T>>) -> T {
        fil.unwrap().join().unwrap()
    }
}
