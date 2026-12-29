//! Dépôt rangé chez quelqu'un d'autre : ce que la source demande, et ce qu'on lui répond.
//!
//! Une demande à la fois : une taille sur 4 octets, un en-tête en JSON, puis le contenu
//! s'il y en a un. Une réponse pareil, mais son contenu vient en morceaux de
//! [`MORCEAU`] octets au plus, chacun après sa taille. Qui porte ces octets entre les deux
//! peut répondre [`Reponse::Coupe`] à la place de l'autre bout, ou finir un contenu par un
//! morceau vide : la demande est alors refaite. Toutes se refont sans risque. Avant une
//! réponse longue à préparer, des [`Reponse::Attends`] disent que le disque avance.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::support::Avance;
use crate::{Empreinte, Support};

/// Plus gros fichier d'un dépôt : un paquet qui porte le plus gros arbre tient dedans.
pub const MAX_FICHIER: u64 = 128 << 20;
/// Plus gros morceau d'une réponse.
pub const MORCEAU: usize = 64 << 10;
/// Plus long en-tête.
const MAX_ENTETE: usize = 64 << 10;
/// Plus longue liste de fichiers acceptée, en octets.
const MAX_LISTE: u64 = 64 << 20;
/// Ce qui part d'un coup entre deux signes que cela avance.
const TRANCHE: usize = 256 << 10;
/// Avant de refaire une demande coupée ; doublé à chaque fois.
const REPRISE: Duration = Duration::from_millis(500);
const REPRISE_MAX: Duration = Duration::from_secs(30);

/// Ce que la source demande.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Requete {
    /// Ranger un fichier ; ses `octets` suivent.
    Deposer {
        /// Son nom dans le dépôt.
        nom: String,
        /// Sa taille.
        octets: u64,
    },
    /// Lire une partie d'un fichier.
    Lire {
        /// Son nom.
        nom: String,
        /// Premier octet.
        debut: u64,
        /// Nombre d'octets.
        octets: u64,
    },
    /// Lire un fichier entier, s'il ne dépasse pas `max`.
    LireTout {
        /// Son nom.
        nom: String,
        /// Taille acceptée.
        max: u64,
    },
    /// Noms et tailles des fichiers d'un dossier.
    Lister(String),
    /// Quand ce fichier est arrivé.
    Date(String),
    /// Ce fichier ne sert plus. Il n'est pas effacé : il va à la corbeille.
    Jeter(String),
    /// Reprendre ce fichier dans la corbeille.
    Reprendre(String),
    /// Place encore permise.
    Place,
}

/// Ce qu'on lui répond.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reponse {
    /// C'est fait, et durable.
    Fait,
    /// Un contenu de cette taille suit.
    Octets(u64),
    /// Temps depuis 1970.
    Date(Duration),
    /// Octets encore permis, et taille du disque.
    Place {
        /// Encore permis.
        libre: u64,
        /// Taille du disque.
        total: u64,
    },
    /// Non.
    Refus(Motif, String),
    /// Pas encore : le disque travaille. La vraie réponse suit.
    Attends,
    /// Celui qui porte les octets a perdu l'autre bout : on ne sait pas si c'est fait.
    Coupe(String),
}

/// Pourquoi c'est non.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Motif {
    /// Aucun fichier de ce nom.
    Absent,
    /// Il y en a déjà un, et il ne se remplace pas.
    DejaLa,
    /// Ce n'est pas permis.
    Interdit,
    /// Plus de place, sur le disque ou pour cette machine.
    Plein,
    /// Fichier plus court que ce qui est demandé.
    Court,
    /// Contenu qui ne va pas avec son nom, ou pas un vrai fichier.
    Invalide,
    /// Plus gros que la taille acceptée.
    TropGros,
    /// Le disque a refusé.
    Autre,
}

const MOTIFS: [(Motif, ErrorKind); 7] = [
    (Motif::Absent, ErrorKind::NotFound),
    (Motif::DejaLa, ErrorKind::AlreadyExists),
    (Motif::Interdit, ErrorKind::PermissionDenied),
    (Motif::Plein, ErrorKind::StorageFull),
    (Motif::Court, ErrorKind::UnexpectedEof),
    (Motif::Invalide, ErrorKind::InvalidData),
    (Motif::TropGros, ErrorKind::FileTooLarge),
];

impl Requete {
    /// Octets de contenu qui suivent l'en-tête.
    pub fn suite(&self) -> u64 {
        match self {
            Requete::Deposer { octets, .. } => *octets,
            _ => 0,
        }
    }
}

impl Reponse {
    /// Octets de contenu qui suivent l'en-tête.
    pub fn suite(&self) -> u64 {
        match self {
            Reponse::Octets(n) => *n,
            _ => 0,
        }
    }

    pub(crate) fn refus(e: &io::Error) -> Reponse {
        let kind = match e.kind() {
            ErrorKind::QuotaExceeded => ErrorKind::StorageFull,
            k => k,
        };
        let motif = MOTIFS.iter().find(|(_, k)| *k == kind);
        Reponse::Refus(motif.map_or(Motif::Autre, |(m, _)| *m), e.to_string())
    }
}

/// En-tête prêt à envoyer.
pub fn entete<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(v)?;
    if json.len() > MAX_ENTETE {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut trame = (json.len() as u32).to_be_bytes().to_vec();
    trame.extend(json);
    Ok(trame)
}

/// Taille annoncée d'un en-tête, vérifiée.
pub fn taille_entete(t: [u8; 4]) -> io::Result<usize> {
    let n = u32::from_be_bytes(t) as usize;
    match n <= MAX_ENTETE {
        true => Ok(n),
        false => Err(faux("en-tête trop long")),
    }
}

/// Contenu d'un en-tête.
pub fn comprendre<T: DeserializeOwned>(json: &[u8]) -> io::Result<T> {
    serde_json::from_slice(json).map_err(|_| faux("en-tête incompris"))
}

/// Lit un en-tête. Rien si l'autre a fini avant d'en commencer un.
pub(crate) fn lire_entete<T: DeserializeOwned>(canal: &mut impl Read) -> io::Result<Option<T>> {
    let mut t = [0; 4];
    match canal.read_exact(&mut t) {
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        r => r?,
    }
    let mut json = vec![0; taille_entete(t)?];
    canal.read_exact(&mut json)?;
    comprendre(&json).map(Some)
}

pub(crate) fn faux(quoi: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, quoi.to_owned())
}

/// Dépôt tenu par une autre machine, au bout de `C`.
#[derive(Debug)]
pub struct Distant<C> {
    /// Vide après une réponse qui ne se comprend pas : la suite n'aurait plus de sens.
    canal: Mutex<Option<C>>,
    avance: Avance,
    /// Temps laissé à une demande coupée pour finir par passer.
    patience: Duration,
    /// Le dépôt tel qu'il était : rien ne s'y écrit, et nos verrous restent ici.
    fige: Option<Mutex<BTreeMap<String, Vec<u8>>>>,
}

/// Vrai si ce fichier porte l'empreinte de son contenu : arrivé, il est entier.
fn nomme(nom: &str) -> bool {
    Empreinte::lire(nom.rsplit('/').next().unwrap_or(nom)).is_some()
}

impl<C: Read + Write + Send> Distant<C> {
    /// `fige` : le dépôt tel qu'il était à une date passée, à lire seulement.
    pub fn new(canal: C, avance: Avance, patience: Duration, fige: bool) -> Self {
        Distant {
            canal: Mutex::new(Some(canal)),
            avance,
            patience,
            fige: fige.then(Mutex::default),
        }
    }

    /// Octets encore permis sur ce disque, et sa taille.
    pub fn place(&self) -> io::Result<(u64, u64)> {
        match self.demander(&Requete::Place, &[], 0)?.0 {
            Reponse::Place { libre, total } => Ok((libre, total)),
            r => Err(echec(r)),
        }
    }

    /// Demande, et recommence tant que le lien est coupé, `patience` au plus.
    fn demander(&self, q: &Requete, contenu: &[u8], max: u64) -> io::Result<(Reponse, Vec<u8>)> {
        let (mut debut, mut attente) = (None, REPRISE);
        loop {
            let raison = match self.echanger(q, contenu, max)? {
                (Reponse::Coupe(raison), _) => raison,
                // Fait la première fois, avant la coupure.
                (Reponse::Refus(Motif::Absent, _), _)
                    if debut.is_some() && matches!(q, Requete::Jeter(_)) =>
                {
                    return Ok((Reponse::Fait, vec![]));
                }
                r => return Ok(r),
            };
            let debut = debut.get_or_insert_with(Instant::now);
            if debut.elapsed() + attente > self.patience {
                return Err(io::Error::new(ErrorKind::NotConnected, raison));
            }
            std::thread::sleep(attente);
            attente = (attente * 2).min(REPRISE_MAX);
            // Il est peut-être arrivé, et seule la réponse s'est perdue.
            if let Requete::Deposer { nom, .. } = q
                && nomme(nom)
                && let (Reponse::Date(_), _) = self.echanger(&Requete::Date(nom.clone()), &[], 0)?
            {
                return Ok((Reponse::Fait, vec![]));
            }
        }
    }

    fn echanger(&self, q: &Requete, contenu: &[u8], max: u64) -> io::Result<(Reponse, Vec<u8>)> {
        let mut garde = self.canal.lock().unwrap_or_else(PoisonError::into_inner);
        let mut canal = garde
            .take()
            .ok_or_else(|| io::Error::from(ErrorKind::BrokenPipe))?;
        canal.write_all(&entete(q)?)?;
        for t in contenu.chunks(TRANCHE) {
            canal.write_all(t)?;
            self.avance.pas();
        }
        canal.flush()?;
        let r = loop {
            let r: Reponse =
                lire_entete(&mut canal)?.ok_or_else(|| io::Error::from(ErrorKind::BrokenPipe))?;
            self.avance.pas();
            if r != Reponse::Attends {
                break r;
            }
        };
        if r.suite() > max {
            return Err(faux("réponse plus longue que demandé"));
        }
        let mut reste = r.suite();
        // La mémoire suit ce qui arrive, pas ce qui est annoncé.
        let mut lu = Vec::with_capacity(reste.min(TRANCHE as u64) as usize);
        let mut coupe = false;
        while reste > 0 && !coupe {
            let mut t = [0; 4];
            canal.read_exact(&mut t)?;
            let n = u64::from(u32::from_be_bytes(t));
            if n > reste.min(MORCEAU as u64) {
                return Err(faux("morceau trop long"));
            }
            if (&mut canal).take(n).read_to_end(&mut lu)? as u64 != n {
                return Err(ErrorKind::BrokenPipe.into());
            }
            self.avance.pas();
            coupe = n == 0;
            reste -= n;
        }
        *garde = Some(canal);
        Ok(match coupe {
            true => (Reponse::Coupe("lien coupé".into()), vec![]),
            false => (r, lu),
        })
    }

    fn faire(&self, q: &Requete, contenu: &[u8]) -> io::Result<()> {
        match self.demander(q, contenu, 0)?.0 {
            Reponse::Fait => Ok(()),
            r => Err(echec(r)),
        }
    }

    fn octets(&self, q: &Requete, max: u64) -> io::Result<Vec<u8>> {
        match self.demander(q, &[], max)? {
            (Reponse::Octets(_), lu) => Ok(lu),
            (r, _) => Err(echec(r)),
        }
    }

    /// Nos verrous, si ce fichier en est un et que le dépôt est figé.
    fn verrous(&self, nom: &str) -> Option<MutexGuard<'_, BTreeMap<String, Vec<u8>>>> {
        let la = nom == "locks" || nom.starts_with("locks/");
        let v = self.fige.as_ref().filter(|_| la)?;
        Some(v.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn echec(r: Reponse) -> io::Error {
    match r {
        Reponse::Refus(motif, texte) => {
            let kind = MOTIFS.iter().find(|(m, _)| *m == motif);
            io::Error::new(kind.map_or(ErrorKind::Other, |(_, k)| *k), texte)
        }
        _ => faux("réponse inattendue"),
    }
}

fn absent() -> io::Error {
    ErrorKind::NotFound.into()
}

/// Dossiers de la corbeille, par date : celui qui reçoit la tient, et ne la montre pas.
fn a_lui(nom: &str) -> bool {
    nom.starts_with("corbeille/") && !nom.starts_with("corbeille/.")
}

impl<C: Read + Write + Send> Support for Distant<C> {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        if let Some(mut v) = self.verrous(nom) {
            v.insert(nom.to_owned(), octets.to_owned());
            return Ok(());
        }
        let q = Requete::Deposer {
            nom: nom.to_owned(),
            octets: octets.len() as u64,
        };
        self.faire(&q, octets)
    }

    /// Le même geste : là-bas, rien ne se remplace. Un fichier identique est le nôtre,
    /// arrivé avant une coupure.
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.ecrire(nom, octets)
    }

    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        if a_lui(nom) {
            return Err(absent());
        }
        let q = Requete::Lire {
            nom: nom.to_owned(),
            debut,
            octets: taille as u64,
        };
        let lu = self.octets(&q, taille as u64)?;
        match lu.len() == taille {
            true => Ok(lu),
            false => Err(faux("réponse plus courte que demandé")),
        }
    }

    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        if let Some(v) = self.verrous(nom) {
            return v.get(nom).cloned().ok_or_else(absent);
        }
        if a_lui(nom) {
            return Err(absent());
        }
        let q = Requete::LireTout {
            nom: nom.to_owned(),
            max: max as u64,
        };
        self.octets(&q, max as u64)
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        if let Some(v) = self.verrous(dossier) {
            let court = |n: &String| n.strip_prefix("locks/").map(str::to_owned);
            return Ok(v
                .iter()
                .filter_map(|(n, o)| Some((court(n)?, o.len() as u64)))
                .collect());
        }
        if dossier == "corbeille" || a_lui(dossier) {
            return Ok(vec![]);
        }
        let lu = self.octets(&Requete::Lister(dossier.to_owned()), MAX_LISTE)?;
        comprendre(&lu)
    }

    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        if let Some(v) = self.verrous(nom) {
            return v.contains_key(nom).then(SystemTime::now).ok_or_else(absent);
        }
        match self.demander(&Requete::Date(nom.to_owned()), &[], 0)?.0 {
            Reponse::Date(d) => UNIX_EPOCH.checked_add(d).ok_or_else(|| faux("date")),
            r => Err(echec(r)),
        }
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        if let Some(mut v) = self.verrous(nom) {
            return v.remove(nom).map(drop).ok_or_else(absent);
        }
        if a_lui(nom) {
            return Err(absent());
        }
        self.faire(&Requete::Jeter(nom.to_owned()), &[])
    }

    fn garde(&self) -> bool {
        true
    }

    /// Seulement vers la corbeille, ou depuis elle.
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        match (a_lui(de), a_lui(vers)) {
            (false, true) => self.faire(&Requete::Jeter(de.to_owned()), &[]),
            (true, false) => self.faire(&Requete::Reprendre(vers.to_owned()), &[]),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
}
