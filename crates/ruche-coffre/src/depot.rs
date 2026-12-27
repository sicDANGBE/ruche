//! Un dépôt ouvert : déposer des morceaux, les reprendre.

use std::fmt;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::chiffre::{Cles, SURPOIDS, hasard};
use crate::fichier::{NIVEAU, noms, ranger, sur};
use crate::index::{Index, Place};
use crate::paquet::{Paquet, chemin};
use crate::texte::date_ecrite;
use crate::verrou::{Verrou, machine};
use crate::{CoffreError, Empreinte, MAX_MORCEAU, Sorte, Support, polynome};

const CONFIG: &str = "config";
const CLES: &str = "keys";
const VERSION: u32 = 2;

/// Fichier `config` : du JSON chiffré, jamais compressé.
#[derive(Serialize, Deserialize)]
struct Config {
    version: u32,
    id: String,
    chunker_polynomial: String,
}

/// Dépôt ouvert. Les écritures suivent l'ordre du format : paquets, index,
/// puis instantanés. Une coupure laisse au pire des paquets inutiles.
pub struct Depot {
    support: Arc<dyn Support>,
    cles: Cles,
    id: String,
    polynome: u64,
    index: Index,
    /// Paquets ouverts : un pour les données, un pour les arbres.
    ouverts: [Option<Paquet>; 2],
    zstd: zstd::bulk::Compressor<'static>,
    verrou: Option<Verrou>,
    /// Une écriture a échoué : l'index en mémoire ne dit plus la vérité.
    casse: bool,
}

impl fmt::Debug for Depot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Depot")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Depot {
    /// Crée un dépôt neuf et l'ouvre. Refuse un support qui en contient un.
    pub fn creer(support: Arc<dyn Support>, mot_de_passe: &str) -> Result<Depot, CoffreError> {
        // Sans `config` mais avec des données, c'est un dépôt abîmé : y poser
        // de nouvelles clés le rendrait illisible pour de bon.
        if config_lue(&*support)?.is_some() {
            return Err(CoffreError::DejaLa);
        }
        for dossier in ["snapshots", "index", "data"] {
            if !support.lister(dossier).map_err(sur(dossier))?.is_empty() {
                return Err(CoffreError::DejaLa);
            }
        }
        // Création coupée avant `config` : sa clé ne protège rien.
        for nom in noms(&*support, CLES)? {
            let reste = format!("{CLES}/{nom}");
            support.effacer(&reste).map_err(sur(&reste))?;
        }
        let cles = Cles::neuves()?;
        let cle = cles.emballer(mot_de_passe, &machine(), &date_ecrite(SystemTime::now()))?;
        let nom = format!("{CLES}/{}", Empreinte::de(&cle));
        support.ecrire(&nom, &cle).map_err(sur(&nom))?;
        let config = Config {
            version: VERSION,
            id: Empreinte(hasard()?).to_string(),
            chunker_polynomial: format!("{:x}", polynome::tirer()?),
        };
        let json = serde_json::to_vec(&config)
            .map_err(|_| CoffreError::Interne("config impossible à écrire"))?;
        let mut bloc = Vec::new();
        cles.chiffrer(&json, &mut bloc)?;
        support.ecrire(CONFIG, &bloc).map_err(sur(CONFIG))?;
        Self::avec(support, cles, &bloc)
    }

    /// Ouvre un dépôt et lit son index.
    pub fn ouvrir(support: Arc<dyn Support>, mot_de_passe: &str) -> Result<Depot, CoffreError> {
        let config = config_lue(&*support)?.ok_or(CoffreError::Absent)?;
        // Un dépôt peut avoir plusieurs mots de passe, un fichier chacun. Une
        // clé abîmée n'empêche pas d'en essayer une autre.
        let mut echec = CoffreError::MotDePasse;
        for nom in noms(&*support, CLES)? {
            let nom = format!("{CLES}/{nom}");
            let fichier = support.lire(&nom, 0, None).map_err(sur(&nom))?;
            match Cles::deballer(&fichier, &nom, mot_de_passe) {
                Ok(cles) => return Self::avec(support, cles, &config),
                Err(CoffreError::MotDePasse) => {}
                Err(e) => echec = e,
            }
        }
        Err(echec)
    }

    fn avec(support: Arc<dyn Support>, cles: Cles, config: &[u8]) -> Result<Depot, CoffreError> {
        let altere = || CoffreError::Altere(CONFIG.into());
        let json = cles.dechiffrer(config).ok_or_else(altere)?;
        let config: Config = serde_json::from_slice(&json).map_err(|_| altere())?;
        if config.version != VERSION {
            return Err(CoffreError::Version(config.version));
        }
        let polynome = u64::from_str_radix(&config.chunker_polynomial, 16)
            .ok()
            .filter(|p| polynome::irreductible(*p))
            .ok_or_else(altere)?;
        let index = Index::charger(&*support, &cles)?;
        let zstd = zstd::bulk::Compressor::new(NIVEAU)
            .map_err(|_| CoffreError::Interne("compression impossible"))?;
        Ok(Depot {
            support,
            cles,
            id: config.id,
            polynome,
            index,
            ouverts: [None, None],
            zstd,
            verrou: None,
            casse: false,
        })
    }

    /// Identité du dépôt, tirée au hasard à sa création.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Polynôme de découpe des fichiers, propre à ce dépôt.
    pub fn polynome(&self) -> u64 {
        self.polynome
    }

    /// Pose le verrou du dépôt, ou le prolonge. Les écritures le font
    /// d'elles-mêmes ; à appeler aussi pendant un long travail sans dépôt, car
    /// un verrou oublié 30 minutes ne protège plus.
    pub fn verrouiller(&mut self) -> Result<(), CoffreError> {
        if self.casse {
            return Err(CoffreError::Interrompu);
        }
        let maintenant = SystemTime::now();
        if let Some(verrou) = &mut self.verrou {
            let r = verrou.prolonger(&self.cles, maintenant);
            self.casse = matches!(r, Err(CoffreError::VerrouPerdu));
            return r;
        }
        let verrou = Verrou::poser(self.support.clone(), &self.cles, maintenant)?;
        // Avant le verrou, un autre programme a pu effacer des morceaux que
        // nous croirions encore là.
        if !self.index.a_jour(&*self.support)? {
            // L'ancien index part d'abord : deux ne tiendraient pas en mémoire.
            self.index = Index::default();
            self.index = self.ecrire(|d| Index::charger(&*d.support, &d.cles))?;
        }
        self.verrou = Some(verrou);
        Ok(())
    }

    /// Range un morceau et rend son nom. S'il est déjà dans le dépôt, rien
    /// n'est écrit. Il n'est durable qu'après `cloturer`.
    pub fn deposer(&mut self, sorte: Sorte, clair: &[u8]) -> Result<Empreinte, CoffreError> {
        if clair.len() > MAX_MORCEAU {
            return Err(CoffreError::TropGros(clair.len()));
        }
        self.verrouiller()?;
        let id = Empreinte::de(clair);
        if !self.index.contient(&id, sorte) {
            self.ecrire(|d| d.ajouter(id, sorte, clair))?;
        }
        Ok(id)
    }

    /// Écrit un instantané, en JSON. Tout ce qui a été déposé est d'abord
    /// rendu durable : un instantané ne désigne jamais un morceau absent.
    pub fn poser_instantane(&mut self, json: &[u8]) -> Result<Empreinte, CoffreError> {
        self.verrouiller()?;
        self.ecrire(|d| {
            d.vider()?;
            ranger(&*d.support, &d.cles, "snapshots", json)
        })
    }

    /// Écrit les derniers paquets, puis l'index, et rend le verrou. Un
    /// instantané se pose avant : sans verrou, `restic prune` effacerait des
    /// morceaux que rien ne désigne encore.
    pub fn cloturer(&mut self) -> Result<(), CoffreError> {
        if self.casse || self.verrou.is_some() {
            self.verrouiller()?;
            self.ecrire(Self::vider)?;
            self.verrou = None;
        }
        Ok(())
    }

    /// Relit un morceau. Son sceau est vérifié, puis son empreinte.
    pub fn prendre(&self, id: &Empreinte) -> Result<Vec<u8>, CoffreError> {
        let mut echec = CoffreError::Inconnu(*id);
        // Rangé deux fois, il se lit encore si un des paquets est abîmé.
        for (_, place) in self.index.places(id) {
            match self.lire(id, &place) {
                Err(e) => echec = e,
                lu => return lu,
            }
        }
        Err(echec)
    }

    fn lire(&self, id: &Empreinte, place: &Place) -> Result<Vec<u8>, CoffreError> {
        let Some(paquet) = self.index.paquet(place.paquet) else {
            // Encore en mémoire.
            let bloc = self.ouverts.iter().flatten().find_map(|p| {
                (p.numero() == place.paquet)
                    .then(|| p.bloc(place))
                    .flatten()
            });
            return bloc
                .and_then(|b| self.ouvrir_bloc(id, b, place))
                .ok_or(CoffreError::Inconnu(*id));
        };
        let nom = chemin(paquet);
        let taille = place.taille as usize;
        let clair = place.clair as usize;
        // Bornes d'un morceau : un index absurde ne fait pas réserver 4 Gio.
        if !(SURPOIDS..=2 * MAX_MORCEAU).contains(&taille) || clair > 2 * MAX_MORCEAU {
            return Err(CoffreError::Altere(nom));
        }
        let bloc = self
            .support
            .lire(&nom, place.debut.into(), Some(taille))
            .map_err(sur(&nom))?;
        self.ouvrir_bloc(id, &bloc, place)
            .ok_or(CoffreError::Altere(nom))
    }

    fn ouvrir_bloc(&self, id: &Empreinte, bloc: &[u8], place: &Place) -> Option<Vec<u8>> {
        let mut clair = self.cles.dechiffrer(bloc)?;
        if place.clair != 0 {
            clair = zstd::bulk::decompress(&clair, place.clair as usize).ok()?;
        }
        (Empreinte::de(&clair) == *id).then_some(clair)
    }

    /// Fait une étape d'écriture. Si elle échoue, plus aucune autre n'est acceptée :
    /// l'index désignerait des morceaux jamais écrits.
    fn ecrire<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, CoffreError>,
    ) -> Result<T, CoffreError> {
        let r = f(self);
        self.casse |= r.is_err();
        r
    }

    fn ajouter(&mut self, id: Empreinte, sorte: Sorte, clair: &[u8]) -> Result<(), CoffreError> {
        let case = sorte as usize;
        let paquet =
            self.ouverts[case].get_or_insert_with(|| Paquet::new(self.index.numero(), sorte));
        // Le format note 0 pour « pas compressé » : un morceau vide reste brut.
        let place = if clair.is_empty() {
            paquet.ajouter(&self.cles, id, clair, 0)?
        } else {
            let compresse = self
                .zstd
                .compress(clair)
                .map_err(|_| CoffreError::Interne("compression impossible"))?;
            paquet.ajouter(&self.cles, id, &compresse, clair.len() as u32)?
        };
        let plein = paquet.plein();
        self.index.noter(id, sorte, place);
        if plein {
            self.fermer(case)?;
        }
        Ok(())
    }

    /// Écrit un paquet ouvert, s'il y en a un.
    fn fermer(&mut self, case: usize) -> Result<(), CoffreError> {
        let Some(paquet) = self.ouverts[case].take() else {
            return Ok(());
        };
        let (nom, octets, contenu) = paquet.fermer(&self.cles)?;
        let fichier = chemin(&nom);
        self.support
            .ecrire(&fichier, &octets)
            .map_err(sur(&fichier))?;
        drop(octets);
        self.index
            .paquet_ecrit(&*self.support, &self.cles, nom, contenu)
    }

    fn vider(&mut self) -> Result<(), CoffreError> {
        self.fermer(0)?;
        self.fermer(1)?;
        self.index.ecrire(&*self.support, &self.cles)
    }
}

fn config_lue(support: &dyn Support) -> Result<Option<Vec<u8>>, CoffreError> {
    match support.lire(CONFIG, 0, None) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        autre => autre.map(Some).map_err(sur(CONFIG)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::*;
    use crate::support::Memoire;

    fn neuf() -> (Arc<Memoire>, Depot) {
        let support = Arc::new(Memoire::default());
        let depot = Depot::creer(support.clone(), "secret").unwrap();
        (support, depot)
    }

    fn compter(support: &Memoire, dossier: &str) -> usize {
        support.lister(dossier).unwrap().len()
    }

    #[test]
    fn nonces_never_repeat() {
        const MORCEAUX: u32 = 100_000;
        let (support, mut depot) = neuf();
        let ids: Vec<_> = (0..MORCEAUX)
            .map(|n| depot.deposer(Sorte::Donnees, &n.to_le_bytes()).unwrap())
            .collect();
        depot.cloturer().unwrap();
        // Le nonce de chaque morceau, lu à sa place dans les paquets.
        let nonces: HashSet<Vec<u8>> = ids
            .iter()
            .map(|id| {
                let (_, place) = depot.index.places(id).next().unwrap();
                let paquet = chemin(depot.index.paquet(place.paquet).unwrap());
                support.lire(&paquet, place.debut.into(), Some(16)).unwrap()
            })
            .collect();
        assert_eq!(nonces.len(), MORCEAUX as usize);
        // 50 000 morceaux par fichier d'index, et tout se relit.
        assert_eq!(compter(&support, "index"), 2);
        let relu = Depot::ouvrir(support, "secret").unwrap();
        for n in [0, 49_999, 50_000, MORCEAUX - 1] {
            assert_eq!(relu.prendre(&ids[n as usize]).unwrap(), n.to_le_bytes());
        }
    }

    #[test]
    fn same_bytes_as_file_and_folder_are_two_blobs() {
        let (support, mut depot) = neuf();
        let id = depot.deposer(Sorte::Donnees, b"{}").unwrap();
        assert_eq!(depot.deposer(Sorte::Arbre, b"{}").unwrap(), id);
        let vide = depot.deposer(Sorte::Donnees, b"").unwrap();
        assert_eq!(depot.prendre(&vide).unwrap(), b"");
        depot.cloturer().unwrap();
        assert_eq!(compter(&support, "data"), 2);
        assert_eq!(depot.index.places(&id).count(), 2);
        assert_eq!(depot.prendre(&vide).unwrap(), b"");
        let absent = Empreinte::de(b"absent");
        let e = depot.prendre(&absent).unwrap_err();
        assert!(matches!(e, CoffreError::Inconnu(id) if id == absent));
    }

    #[test]
    fn valid_seal_with_the_wrong_name_is_refused() {
        let (_, mut depot) = neuf();
        let a = depot.deposer(Sorte::Donnees, b"contenu a").unwrap();
        let b = depot.deposer(Sorte::Donnees, b"contenu b").unwrap();
        depot.cloturer().unwrap();
        // Index qui échange deux morceaux : les sceaux sont bons, pas les noms.
        let (_, place) = depot.index.places(&b).next().unwrap();
        assert!(matches!(
            depot.lire(&a, &place),
            Err(CoffreError::Altere(_))
        ));
        assert_eq!(depot.lire(&b, &place).unwrap(), b"contenu b");
    }

    #[test]
    fn failed_write_stops_everything_and_keeps_the_past() {
        let (support, mut depot) = neuf();
        let ancien = depot.deposer(Sorte::Donnees, b"ancien").unwrap();
        depot.cloturer().unwrap();
        // Verrou, paquet, puis l'index échoue.
        for permises in 0..3 {
            let mut depot = Depot::ouvrir(support.clone(), "secret").unwrap();
            *support.reste.lock().unwrap() = Some(permises);
            let r = depot
                .deposer(Sorte::Donnees, format!("neuf {permises}").as_bytes())
                .and_then(|_| depot.cloturer());
            let Err(CoffreError::Support { cause, .. }) = r else {
                panic!("{permises} : {r:?}");
            };
            assert_eq!(cause.kind(), ErrorKind::StorageFull);
            *support.reste.lock().unwrap() = None;
            if permises > 0 {
                for r in [depot.cloturer(), depot.poser_instantane(b"{}").map(drop)] {
                    assert!(matches!(r, Err(CoffreError::Interrompu)), "{permises}");
                }
            }
            drop(depot);
            assert_eq!(compter(&support, "locks"), 0);
            let relu = Depot::ouvrir(support.clone(), "secret").unwrap();
            assert_eq!(relu.prendre(&ancien).unwrap(), b"ancien");
            assert_eq!(compter(&support, "index"), 1);
        }
    }

    #[test]
    fn index_changed_before_the_lock_is_read_again() {
        let (support, mut depot) = neuf();
        depot.deposer(Sorte::Donnees, b"commun").unwrap();
        depot.cloturer().unwrap();
        let mut autre = Depot::ouvrir(support.clone(), "secret").unwrap();
        // Un nettoyage efface tout entre l'ouverture et le premier dépôt.
        support
            .fichiers
            .lock()
            .unwrap()
            .retain(|nom, _| !nom.starts_with("index/") && !nom.starts_with("data/"));
        let id = autre.deposer(Sorte::Donnees, b"commun").unwrap();
        autre.cloturer().unwrap();
        let relu = Depot::ouvrir(support, "secret").unwrap();
        assert_eq!(relu.prendre(&id).unwrap(), b"commun");
    }

    #[test]
    fn expired_lock_stops_the_writes() {
        let (support, mut depot) = neuf();
        depot.deposer(Sorte::Donnees, b"un").unwrap();
        depot
            .verrou
            .as_mut()
            .unwrap()
            .vieillir(Duration::from_secs(31 * 60));
        let r = depot.deposer(Sorte::Donnees, b"deux");
        assert!(matches!(r, Err(CoffreError::VerrouPerdu)));
        assert!(matches!(depot.cloturer(), Err(CoffreError::Interrompu)));
        assert_eq!(compter(&support, "index"), 0);
    }

    #[test]
    fn creation_cut_short_can_be_done_again_but_never_over_data() {
        let support = Arc::new(Memoire::default());
        *support.reste.lock().unwrap() = Some(1);
        assert!(Depot::creer(support.clone(), "secret").is_err());
        assert_eq!(compter(&support, "keys"), 1);
        *support.reste.lock().unwrap() = None;
        let mut depot = Depot::creer(support.clone(), "secret").unwrap();
        assert_eq!(compter(&support, "keys"), 1);
        depot.deposer(Sorte::Donnees, b"x").unwrap();
        depot.cloturer().unwrap();
        support.effacer(CONFIG).unwrap();
        let r = Depot::creer(support.clone(), "secret");
        assert!(matches!(r, Err(CoffreError::DejaLa)));
        assert_eq!(compter(&support, "keys"), 1);
    }

    #[test]
    fn oversized_blob_is_refused() {
        let (_, mut depot) = neuf();
        let r = depot.deposer(Sorte::Donnees, &vec![0; MAX_MORCEAU + 1]);
        assert!(matches!(r, Err(CoffreError::TropGros(_))));
    }
}
