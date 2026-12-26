//! Trames échangées pendant une session : 1 octet de type, 4 de longueur
//! (gros-boutiste), puis la charge.

/// Charge maximale d'une trame.
pub const CHARGE_MAX: usize = 64 * 1024;

const ENTETE: usize = 5;

/// Un échange entre le poste et la session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trame {
    /// Octets du terminal, dans un sens ou dans l'autre.
    Donnees(Vec<u8>),
    /// Ligne saisie, en traçage : inscrite à l'audit avant d'être transmise.
    Ligne(String),
    /// Ctrl-C, en traçage.
    Interruption,
    /// Fin de la saisie.
    Fin,
    /// Taille du terminal.
    Taille {
        /// Colonnes.
        cols: u16,
        /// Lignes.
        rows: u16,
    },
    /// Message de Ruche à la personne.
    Avis(String),
    /// La session est finie ; dernière trame.
    Cloture {
        /// Pourquoi.
        raison: String,
        /// Code de sortie du programme, ou 1.
        code: i32,
    },
}

/// Trame refusée : le flux n'est plus utilisable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TrameError {
    /// Charge au-delà de [`CHARGE_MAX`].
    #[error("trame de {0} octets, plus de 64 Kio")]
    TropGrande(usize),
    /// Type inconnu ou charge mal formée.
    #[error("trame illisible")]
    Illisible,
}

/// Met une trame en octets. Une charge trop longue est coupée : c'est à
/// l'appelant de découper ses données.
pub fn encode(t: &Trame) -> Vec<u8> {
    let (kind, body): (u8, Vec<u8>) = match t {
        Trame::Donnees(d) => (b'd', d.clone()),
        Trame::Ligne(l) => (b'l', l.clone().into_bytes()),
        Trame::Interruption => (b'i', vec![]),
        Trame::Fin => (b'f', vec![]),
        Trame::Taille { cols, rows } => (b't', [cols.to_be_bytes(), rows.to_be_bytes()].concat()),
        Trame::Avis(a) => (b'a', a.clone().into_bytes()),
        Trame::Cloture { raison, code } => {
            (b'c', [&code.to_be_bytes()[..], raison.as_bytes()].concat())
        }
    };
    let body = &body[..body.len().min(CHARGE_MAX)];
    let mut out = Vec::with_capacity(ENTETE + body.len());
    out.push(kind);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// Reconstitue les trames d'un flux reçu par morceaux.
#[derive(Debug, Default)]
pub struct Decodeur {
    buf: Vec<u8>,
}

impl Decodeur {
    /// Ajoute des octets reçus.
    pub fn push(&mut self, octets: &[u8]) {
        self.buf.extend_from_slice(octets);
    }

    /// Octets en attente.
    pub fn attente(&self) -> usize {
        self.buf.len()
    }

    /// Prochaine trame complète, s'il y en a une.
    pub fn suivante(&mut self) -> Result<Option<Trame>, TrameError> {
        let Some((entete, reste)) = self.buf.split_first_chunk::<ENTETE>() else {
            return Ok(None);
        };
        let [kind, len @ ..] = *entete;
        let len = u32::from_be_bytes(len) as usize;
        if len > CHARGE_MAX {
            return Err(TrameError::TropGrande(len));
        }
        let Some(body) = reste.get(..len) else {
            return Ok(None);
        };
        let texte = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| TrameError::Illisible);
        let t = match (kind, body) {
            (b'd', d) => Trame::Donnees(d.to_vec()),
            (b'l', l) => Trame::Ligne(texte(l)?),
            (b'i', []) => Trame::Interruption,
            (b'f', []) => Trame::Fin,
            (b't', [a, b, c, d]) => Trame::Taille {
                cols: u16::from_be_bytes([*a, *b]),
                rows: u16::from_be_bytes([*c, *d]),
            },
            (b'a', a) => Trame::Avis(texte(a)?),
            (b'c', c) => {
                let (code, raison) = c.split_first_chunk().ok_or(TrameError::Illisible)?;
                Trame::Cloture {
                    raison: texte(raison)?,
                    code: i32::from_be_bytes(*code),
                }
            }
            _ => return Err(TrameError::Illisible),
        };
        self.buf.drain(..ENTETE + len);
        Ok(Some(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let all = [
            Trame::Donnees((0..=255).collect()),
            Trame::Donnees(vec![]),
            Trame::Donnees(vec![7; CHARGE_MAX]),
            Trame::Ligne("strace -p 1 é".into()),
            Trame::Interruption,
            Trame::Fin,
            Trame::Taille {
                cols: 211,
                rows: 52,
            },
            Trame::Avis("il reste 1 minute".into()),
            Trame::Cloture {
                raison: "durée écoulée".into(),
                code: -7,
            },
        ];
        let flux: Vec<u8> = all.iter().flat_map(encode).collect();
        for morceau in [1, 7, 4096, flux.len()] {
            let mut d = Decodeur::default();
            let mut lues = vec![];
            for m in flux.chunks(morceau) {
                d.push(m);
                while let Some(t) = d.suivante().unwrap() {
                    lues.push(t);
                }
            }
            assert_eq!(lues, all, "morceaux de {morceau}");
        }
    }

    #[test]
    fn oversized_frame_refused() {
        let mut d = Decodeur::default();
        // Refusée dès l'en-tête : rien n'est mis de côté pour elle.
        d.push(&[b'd', 0, 1, 0, 1]);
        assert_eq!(d.suivante(), Err(TrameError::TropGrande(65_537)));
    }

    #[test]
    fn malformed_frames_refused() {
        for f in [
            &[b'z', 0, 0, 0, 0][..],
            &[b'i', 0, 0, 0, 1, 0],
            &[b't', 0, 0, 0, 1, 0],
            &[b'c', 0, 0, 0, 1, 0],
            &[b'l', 0, 0, 0, 1, 0xff],
        ] {
            let mut d = Decodeur::default();
            d.push(f);
            assert_eq!(d.suivante(), Err(TrameError::Illisible), "{f:?}");
        }
    }
}
