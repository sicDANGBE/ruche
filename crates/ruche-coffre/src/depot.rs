//! Un dépôt ouvert : déposer des morceaux, les reprendre.

use std::fmt;
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use zstd::zstd_safe::compress_bound;

use crate::chiffre::{Cles, SURPOIDS, hasard};
use crate::corbeille;
use crate::fichier::{MAX_PETIT, NIVEAU, lu, noms, ranger, relire, sur};
use crate::index::{Index, Place};
use crate::paquet::{Paquet, TAILLE, chemin};
use crate::verrou::{Jeton, Rythme, Verrou, date_ecrite, machine};
use crate::{CoffreError, Empreinte, Sorte, Support, polynome};

pub(crate) const CONFIG: &str = "config";
pub(crate) const CLES: &str = "keys";
pub(crate) const INSTANTANES: &str = "snapshots";
/// Plus gros instantané lu. Les nôtres ont une liste de fichiers changés, dont
/// la taille est bornée.
const MAX_INSTANTANE: usize = 4 << 20;
const VERSION: u32 = 2;
/// Fichiers de clé essayés à l'ouverture, au plus : chacun coûte un scrypt.
const MAX_CLES: usize = 32;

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
    pub(crate) support: Arc<dyn Support>,
    pub(crate) cles: Arc<Cles>,
    id: String,
    polynome: u64,
    pub(crate) index: Index,
    /// Paquets ouverts : un pour les données, un pour les arbres.
    ouverts: [Option<Paquet>; 2],
    /// Taille à laquelle un paquet s'écrit. Réduite dans les tests.
    taille_paquet: usize,
    zstd: zstd::bulk::Compressor<'static>,
    pub(crate) verrou: Option<Verrou>,
    /// Délais du verrou. Réduits dans les tests.
    pub(crate) rythme: Rythme,
    pub(crate) jeton: Option<Jeton>,
    /// Octets chiffrés ajoutés par `deposer` depuis l'ouverture.
    ajoutes: u64,
    /// Une écriture a échoué : l'index en mémoire ne dit plus la vérité.
    pub(crate) casse: bool,
    /// La dernière longue lecture a dû se passer de verrou.
    pub(crate) sans_verrou: AtomicBool,
}

/// Lit la place d'un morceau dans un paquet, du disque ou de la mémoire.
pub(crate) type Source<'a> = &'a mut dyn FnMut(&str, &Place) -> io::Result<Vec<u8>>;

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
        if mot_de_passe.is_empty() {
            return Err(CoffreError::MotDePasseVide);
        }
        if config_lue(&*support)?.is_some() {
            return Err(CoffreError::DejaLa);
        }
        // Sans `config` mais avec des données, c'est un dépôt abîmé : y poser
        // de nouvelles clés le rendrait illisible pour de bon.
        for dossier in [INSTANTANES, "index", "data"] {
            if !support.lister(dossier).map_err(sur(dossier))?.is_empty() {
                return Err(CoffreError::DejaLa);
            }
        }
        // Clés d'une création coupée, ou perdue contre une autre : lues avant
        // `config`, elles ne peuvent pas servir au nôtre.
        let restes = noms(&*support, CLES)?;
        let cles = Cles::neuves()?;
        let date = date_ecrite(SystemTime::now())?;
        let cle = cles.emballer(mot_de_passe, &machine(), &date)?;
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
        // `config` décide : de deux créations simultanées, une seule le pose.
        if let Err(e) = support.ecrire_neuf(CONFIG, &bloc) {
            if e.kind() != ErrorKind::AlreadyExists {
                return Err(sur(CONFIG)(e));
            }
            let _ = support.effacer(&nom);
            return Err(CoffreError::DejaLa);
        }
        for reste in restes {
            let _ = support.effacer(&format!("{CLES}/{reste}"));
        }
        // Rouvrir prouve que ce qui est écrit suffit.
        Self::ouvrir(support, mot_de_passe)
    }

    /// Ouvre un dépôt et lit son index.
    pub fn ouvrir(support: Arc<dyn Support>, mot_de_passe: &str) -> Result<Depot, CoffreError> {
        let config = config_lue(&*support)?.ok_or(CoffreError::Absent)?;
        // Un dépôt peut avoir plusieurs mots de passe, un fichier chacun. Une
        // clé abîmée ou étrangère n'empêche pas d'essayer les autres.
        let mut cles = noms(&*support, CLES)?;
        cles.sort_unstable();
        let (mut ouverte, mut refusee) = (false, false);
        let mut echec = CoffreError::Altere(CLES.into());
        for nom in cles.iter().take(MAX_CLES) {
            let nom = format!("{CLES}/{nom}");
            let essai = support
                .lire_tout(&nom, MAX_PETIT)
                .map_err(lu(&nom))
                .and_then(|fichier| Cles::deballer(&fichier, &nom, mot_de_passe));
            match essai {
                Ok(cles) => match cles.dechiffrer(config.clone()) {
                    Some(json) => return Self::avec(support, cles, &json),
                    None => ouverte = true,
                },
                Err(CoffreError::MotDePasse) => refusee = true,
                Err(e) => echec = e,
            }
        }
        Err(match (ouverte, refusee) {
            // Le mot de passe est bon : c'est `config` qui ne va pas.
            (true, _) => CoffreError::Altere(CONFIG.into()),
            (_, true) => CoffreError::MotDePasse,
            _ => echec,
        })
    }

    fn avec(support: Arc<dyn Support>, cles: Cles, json: &[u8]) -> Result<Depot, CoffreError> {
        let altere = || CoffreError::Altere(CONFIG.into());
        let config: Config = serde_json::from_slice(json).map_err(|_| altere())?;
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
            cles: Arc::new(cles),
            id: config.id,
            polynome,
            index,
            ouverts: [None, None],
            taille_paquet: TAILLE,
            zstd,
            verrou: None,
            rythme: Rythme::default(),
            jeton: None,
            ajoutes: 0,
            casse: false,
            sans_verrou: AtomicBool::new(false),
        })
    }

    /// Signe les verrous à venir. Ceux que `jeton` sait morts sont enlevés.
    pub fn signer(&mut self, jeton: Jeton) {
        self.jeton = Some(jeton);
    }

    /// Identité du dépôt, tirée au hasard à sa création.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Polynôme de découpe des fichiers, propre à ce dépôt.
    pub fn polynome(&self) -> u64 {
        self.polynome
    }

    /// Pose le verrou du dépôt, ou vérifie qu'il tient encore. Les écritures le
    /// font d'elles-mêmes. Un fil à part le rafraîchit jusqu'à la clôture.
    pub fn verrouiller(&mut self) -> Result<(), CoffreError> {
        if self.casse {
            return Err(CoffreError::Interrompu);
        }
        if let Some(verrou) = &self.verrou {
            let r = verrou.verifier();
            self.casse = r.is_err();
            return r;
        }
        let verrou = Verrou::poser(
            self.support.clone(),
            self.cles.clone(),
            self.rythme,
            self.jeton.as_ref(),
        )?;
        self.verrou_pose(verrou)
    }

    /// Prend le dépôt pour nous seuls, le temps d'un ménage. `rendre` finit.
    pub(crate) fn reserver(&mut self) -> Result<(), CoffreError> {
        if self.casse {
            return Err(CoffreError::Interrompu);
        }
        if self.verrou.is_some() {
            return Err(CoffreError::Interne("copie à finir avant le ménage"));
        }
        let (support, cles) = (self.support.clone(), self.cles.clone());
        self.verrou_pose(Verrou::poser_exclusif(
            support,
            cles,
            self.rythme,
            self.jeton.as_ref(),
        )?)
    }

    /// Rend le verrou, et relit l'index si le ménage l'a changé.
    pub(crate) fn rendre_reserve(&mut self) -> Result<(), CoffreError> {
        let relu = self.relire_index();
        self.verrou = None;
        relu
    }

    fn verrou_pose(&mut self, verrou: Verrou) -> Result<(), CoffreError> {
        self.relire_index()?;
        self.verrou = Some(verrou);
        // De la place perdue ne vaut pas de refuser une copie.
        let _ = self.support.nettoyer();
        Ok(())
    }

    pub(crate) fn relire_index(&mut self) -> Result<(), CoffreError> {
        // Avant le verrou, un autre programme a pu effacer des morceaux que
        // nous croirions encore là.
        if !self.index.a_jour(&*self.support)? {
            // L'ancien index part d'abord : deux ne tiendraient pas en mémoire.
            self.index = Index::default();
            self.index = self.ecrire(|d| Index::charger(&*d.support, &d.cles))?;
        }
        Ok(())
    }

    /// Range un morceau et rend son nom. S'il est déjà dans le dépôt, rien
    /// n'est écrit. Il n'est durable qu'après `cloturer`.
    pub fn deposer(&mut self, sorte: Sorte, clair: &[u8]) -> Result<Empreinte, CoffreError> {
        if clair.len() > sorte.max() {
            return Err(CoffreError::TropGros(clair.len(), sorte.max()));
        }
        self.verrouiller()?;
        let id = Empreinte::de(clair);
        if !self.index.contient(&id, sorte) {
            self.ecrire(|d| d.ajouter(id, sorte, clair))?;
        }
        Ok(id)
    }

    /// Cherche les paquets disparus ou coupés, et rend leur nombre. Leurs
    /// morceaux seront acceptés de nouveau par `deposer`.
    pub(crate) fn controler_paquets(&mut self) -> Result<usize, CoffreError> {
        self.verrouiller()?;
        // Ce qu'un ménage n'a pas su lire se renvoie aussi.
        if let Ok((connus, _)) = corbeille::lire_mauvais(&*self.support, &self.cles) {
            for (id, sorte, place) in self.index.retrouver(&connus) {
                self.index.noter_mauvais(id, sorte, place.paquet);
            }
        }
        self.index.controler(&*self.support)
    }

    /// Note un arbre illisible, pour que `deposer_arbre` l'écrive de nouveau.
    pub(crate) fn noter_abime(&mut self, id: Empreinte) {
        self.index.noter_abime(id);
    }

    /// Range un arbre, comme `deposer`. S'il est connu mais ne se relit pas, il
    /// est écrit de nouveau, et la réponse est vraie. `sain` vient d'être lu.
    pub(crate) fn deposer_arbre(
        &mut self,
        json: &[u8],
        sain: Option<Empreinte>,
    ) -> Result<(Empreinte, bool), CoffreError> {
        let id = Empreinte::de(json);
        let abime = Some(id) != sain
            && self.index.contient(&id, Sorte::Arbre)
            && self.prendre(&id).is_err();
        if abime {
            self.noter_abime(id);
        }
        Ok((self.deposer(Sorte::Arbre, json)?, abime))
    }

    /// Vrai si ce contenu de fichier est déjà dans le dépôt.
    pub(crate) fn a_donnees(&self, id: &Empreinte) -> bool {
        self.index.contient(id, Sorte::Donnees)
    }

    /// Octets chiffrés ajoutés depuis l'ouverture, sans les index.
    pub(crate) fn ajoutes(&self) -> u64 {
        self.ajoutes
    }

    /// Noms des instantanés, et le contenu de chacun, en JSON.
    pub(crate) fn instantanes_json(
        &self,
    ) -> Result<impl Iterator<Item = (Empreinte, Result<Vec<u8>, CoffreError>)>, CoffreError> {
        let noms = noms(&*self.support, INSTANTANES)?;
        // Il peut avoir été effacé depuis la liste, par `restic forget`.
        Ok(noms.into_iter().filter_map(|nom| {
            let lu = self.instantane_json(&nom).transpose()?;
            Some((nom, lu))
        }))
    }

    /// Contenu d'un instantané, en JSON. Rien s'il n'existe pas.
    pub(crate) fn instantane_json(&self, nom: &Empreinte) -> Result<Option<Vec<u8>>, CoffreError> {
        let max = MAX_INSTANTANE;
        match relire(&*self.support, &self.cles, INSTANTANES, nom, max) {
            Err(CoffreError::Support { cause, .. }) if cause.kind() == ErrorKind::NotFound => {
                Ok(None)
            }
            lu => lu.map(Some),
        }
    }

    /// Écrit un instantané, en JSON. Tout ce qui a été déposé est d'abord
    /// rendu durable : un instantané ne désigne jamais un morceau absent.
    pub fn poser_instantane(&mut self, json: &[u8]) -> Result<Empreinte, CoffreError> {
        self.verrouiller()?;
        self.ecrire(|d| {
            d.vider()?;
            ranger(&*d.support, &d.cles, INSTANTANES, json)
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
    ///
    /// Ne pose pas de verrou : avant une longue lecture, appeler
    /// `verrouiller`, sinon `restic prune` peut effacer des paquets entre deux
    /// morceaux.
    pub fn prendre(&self, id: &Empreinte) -> Result<Vec<u8>, CoffreError> {
        self.prendre_dans(&self.index, id, &mut |nom, place| {
            let taille = place.taille as usize;
            self.support.lire(nom, place.debut.into(), taille)
        })
    }

    /// Comme `prendre`, avec cet index. `source` lit la place d'un morceau dans
    /// le paquet de ce nom.
    pub(crate) fn prendre_dans(
        &self,
        index: &Index,
        id: &Empreinte,
        source: Source<'_>,
    ) -> Result<Vec<u8>, CoffreError> {
        // Après une erreur, l'index en mémoire est incomplet : ne pas en
        // conclure que le morceau manque.
        let mut echec = if self.casse {
            CoffreError::Interrompu
        } else {
            CoffreError::Inconnu(*id)
        };
        // Rangé deux fois, il se lit encore si un des paquets est abîmé. Et un
        // paquet coupé a encore son début.
        for (sorte, place) in index.places(id) {
            match self.lire(index, id, (sorte, place), source) {
                Err(e) => echec = e,
                lu => return lu,
            }
        }
        Err(echec)
    }

    /// Relit un morceau à cette place, et nulle part ailleurs.
    pub(crate) fn lire(
        &self,
        index: &Index,
        id: &Empreinte,
        (sorte, place): (Sorte, Place),
        source: Source<'_>,
    ) -> Result<Vec<u8>, CoffreError> {
        let place = &place;
        let Some(paquet) = index.paquet(place.paquet) else {
            // Encore en mémoire, sauf si son écriture a échoué.
            let mut ouverts = self.ouverts.iter().flatten();
            let bloc = ouverts
                .find(|p| p.numero() == place.paquet)
                .and_then(|p| p.bloc(place))
                .ok_or(CoffreError::Interrompu)?;
            return self
                .ouvrir_bloc(id, bloc.to_vec(), place)
                .ok_or(CoffreError::Interne("morceau en attente illisible"));
        };
        let nom = chemin(paquet);
        let (taille, clair) = (place.taille as usize, place.clair as usize);
        // Un index absurde ne fait pas réserver 4 Gio.
        let max = compress_bound(sorte.max()) + SURPOIDS;
        if !(SURPOIDS..=max).contains(&taille) || clair > sorte.max() {
            return Err(CoffreError::Altere(nom));
        }
        let bloc = match source(&nom, place) {
            // Rangé par un ménage pendant une lecture sans verrou : il est encore
            // là pour 30 jours.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                corbeille::dans_la_corbeille(&*self.support, &nom, place).ok_or(e)
            }
            lu => lu,
        };
        let bloc = bloc.map_err(lu(&nom))?;
        self.ouvrir_bloc(id, bloc, place)
            .ok_or(CoffreError::Altere(nom))
    }

    fn ouvrir_bloc(&self, id: &Empreinte, bloc: Vec<u8>, place: &Place) -> Option<Vec<u8>> {
        let mut clair = self.cles.dechiffrer(bloc)?;
        if place.clair != 0 {
            clair = zstd::bulk::decompress(&clair, place.clair as usize).ok()?;
        }
        (Empreinte::de(&clair) == *id).then_some(clair)
    }

    /// Fait une étape d'écriture. Si elle échoue, plus aucune autre n'est
    /// acceptée : l'index désignerait des morceaux jamais écrits.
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
        if self.ouverts[case]
            .as_ref()
            .is_some_and(|p| p.deborde(clair.len()))
        {
            self.fermer(case)?;
        }
        let paquet =
            self.ouverts[case].get_or_insert_with(|| Paquet::new(self.index.numero(), sorte));
        let place = paquet.ajouter(&self.cles, &mut self.zstd, id, clair)?;
        let plein = paquet.plein(self.taille_paquet);
        self.index.noter(id, sorte, place);
        self.ajoutes += u64::from(place.taille);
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
    match support.lire_tout(CONFIG, MAX_PETIT) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        autre => autre.map(Some).map_err(lu(CONFIG)),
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
                support.lire(&paquet, place.debut.into(), 16).unwrap()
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
        let ici = depot.index.places(&b).next().unwrap();
        let lire = |id| {
            depot.lire(&depot.index, id, ici, &mut |nom, p| {
                let taille = p.taille as usize;
                depot.support.lire(nom, p.debut.into(), taille)
            })
        };
        assert!(matches!(lire(&a), Err(CoffreError::Altere(_))));
        assert_eq!(lire(&b).unwrap(), b"contenu b");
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
    fn failed_reload_says_interrupted_not_absent() {
        let (support, mut depot) = neuf();
        let id = depot.deposer(Sorte::Donnees, b"present").unwrap();
        depot.cloturer().unwrap();
        let mut autre = Depot::ouvrir(support.clone(), "secret").unwrap();
        let faux = format!("index/{}", Empreinte::de(b"faux"));
        support.ecrire(&faux, b"abime").unwrap();
        let r = autre.deposer(Sorte::Donnees, b"neuf");
        assert!(matches!(r, Err(CoffreError::IndexAbime(_))), "{r:?}");
        let r = autre.prendre(&id);
        assert!(matches!(r, Err(CoffreError::Interrompu)), "{r:?}");
        assert!(matches!(autre.cloturer(), Err(CoffreError::Interrompu)));
        assert_eq!(compter(&support, "locks"), 0);
    }

    #[test]
    fn expired_lock_stops_the_writes() {
        let (support, mut depot) = neuf();
        // Personne ne le rafraîchit à temps.
        depot.rythme.perime = Duration::from_millis(500);
        depot.deposer(Sorte::Donnees, b"un").unwrap();
        std::thread::sleep(Duration::from_millis(600));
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
    fn blob_size_limits_are_exact() {
        let (_, mut depot) = neuf();
        for sorte in [Sorte::Donnees, Sorte::Arbre] {
            let r = depot.deposer(sorte, &vec![0; sorte.max() + 1]);
            assert!(matches!(r, Err(CoffreError::TropGros(_, _))), "{sorte:?}");
            // La limite elle-même passe, à l'aller et au retour.
            let clair = vec![7; sorte.max()];
            let id = depot.deposer(sorte, &clair).unwrap();
            depot.cloturer().unwrap();
            assert!(depot.prendre(&id).unwrap() == clair);
        }
    }

    #[test]
    fn cut_first_copy_starts_again_from_the_last_index() {
        let (support, mut depot) = neuf();
        // Un morceau par paquet.
        depot.taille_paquet = 1;
        let ids: Vec<_> = (0..150u32)
            .map(|n| depot.deposer(Sorte::Donnees, &n.to_le_bytes()).unwrap())
            .collect();
        // Coupure : ni clôture, ni dernier index.
        drop(depot);
        assert_eq!(compter(&support, "data"), 150);
        assert_eq!(compter(&support, "index"), 2);
        let mut reprise = Depot::ouvrir(support.clone(), "secret").unwrap();
        let connus = ids.iter().filter(|id| reprise.prendre(id).is_ok());
        assert_eq!(connus.count(), 128);
        for n in 0..150u32 {
            reprise.deposer(Sorte::Donnees, &n.to_le_bytes()).unwrap();
        }
        reprise.cloturer().unwrap();
        // Les 22 morceaux sans index sont renvoyés, dans un seul paquet.
        assert_eq!(compter(&support, "data"), 151);
    }

    #[test]
    fn silent_work_keeps_its_lock() {
        let (support, mut depot) = neuf();
        depot.rythme = Rythme {
            tic: Duration::from_millis(20),
            renouveler: Duration::from_millis(100),
            perime: Duration::from_millis(600),
        };
        depot.deposer(Sorte::Donnees, b"un").unwrap();
        let verrou = |s: &Memoire| s.lister("locks").unwrap().remove(0).0;
        let premier = verrou(&support);
        // Un export muet plus longtemps que la vie d'un verrou.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(compter(&support, "locks"), 1);
        assert_ne!(verrou(&support), premier);
        depot.deposer(Sorte::Donnees, b"deux").unwrap();
        depot.cloturer().unwrap();
        // Le fil s'arrête avec le verrou : rien ne revient.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(compter(&support, "locks"), 0);
        depot.deposer(Sorte::Donnees, b"trois").unwrap();
        drop(depot);
        assert_eq!(compter(&support, "locks"), 0);
        assert_eq!(Arc::strong_count(&support), 1);
    }
}
