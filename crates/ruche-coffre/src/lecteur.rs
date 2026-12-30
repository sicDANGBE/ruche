//! Longue lecture d'un dépôt : le verrou, et de quoi ne pas ouvrir un paquet
//! pour chaque petit morceau.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::Ordering;

use crate::arbre::{Lecture, Noeud};
use crate::index::{Index, Place};
use crate::paquet::chemin;
use crate::relecture::repond_encore;
use crate::verrou::Verrou;
use crate::{CoffreError, Depot, Empreinte, Sorte, Support};

/// Ce qu'on lit d'un coup dans un paquet, et combien on en garde : 24 Mio.
const BLOC: u64 = 4 << 20;
const BLOCS: usize = 6;
/// Le moins qu'on lise d'un coup, quand il ne faut presque rien lire.
const SERRE: u64 = 64 << 10;
/// Au-delà, un morceau se lit seul.
const PETIT: usize = 1 << 20;
/// Blocs regardés récemment et pas encore lus en entier.
const VUS: usize = 64;

/// Lecture en cours. Tient un verrou partagé jusqu'à sa destruction.
pub(crate) struct Lecteur<'d> {
    depot: &'d Depot,
    /// Index relu, si celui du dépôt n'est plus à jour.
    neuf: Option<Index>,
    verrou: Option<Verrou>,
    sans_verrou: bool,
    cache: Cache,
    /// Dernier morceau de fichier : un fichier creux répète le même.
    dernier: Option<(Empreinte, Vec<u8>)>,
}

impl<'d> Lecteur<'d> {
    /// Pose un verrou, sauf si le dépôt en a déjà un. Ne pas y arriver n'arrête
    /// jamais une lecture (disque plein ou en lecture seule, dépôt réservé par
    /// un autre, verrou abîmé) : ce jour-là surtout, il faut pouvoir lire.
    pub(crate) fn new(depot: &'d Depot) -> Result<Self, CoffreError> {
        if depot.casse {
            return Err(CoffreError::Interrompu);
        }
        let mut lecteur = Lecteur {
            depot,
            neuf: None,
            verrou: None,
            sans_verrou: false,
            cache: Cache::default(),
            dernier: None,
        };
        depot.sans_verrou.store(false, Ordering::Relaxed);
        // Ce qui se lit ici sert à rendre, à vérifier ou à ranger.
        depot.support.sans_cache();
        if depot.verrou.is_none() {
            match Verrou::poser(
                depot.support.clone(),
                depot.cles.clone(),
                depot.rythme,
                depot.jeton.as_ref(),
            ) {
                Ok(verrou) => lecteur.verrou = Some(verrou),
                Err(_) => lecteur.perdre_verrou(),
            }
            // Un autre programme a pu ranger ou effacer des paquets depuis
            // l'ouverture du dépôt.
            if !depot.index.a_jour(&*depot.support)? {
                lecteur.neuf = Some(Index::charger(&*depot.support, &depot.cles)?);
            }
        } else if depot.index.a_relire(&*depot.support) {
            lecteur.neuf = Some(Index::charger(&*depot.support, &depot.cles)?);
        }
        lecteur.cache.tailles = lecteur.index().tailles();
        Ok(lecteur)
    }

    pub(crate) fn index(&self) -> &Index {
        self.neuf.as_ref().unwrap_or(&self.depot.index)
    }

    /// Regarde si le verrou tient encore. Perdu en route, la lecture continue :
    /// chaque morceau est contrôlé, il peut manquer mais pas être faux.
    pub(crate) fn tenir(&mut self) {
        let verrou = self.verrou.as_ref().or(self.depot.verrou.as_ref());
        if !self.sans_verrou && verrou.is_some_and(|v| v.verifier().is_err()) {
            self.perdre_verrou();
        }
    }

    fn perdre_verrou(&mut self) {
        self.sans_verrou = true;
        self.depot.sans_verrou.store(true, Ordering::Relaxed);
    }

    pub(crate) fn sans_verrou(&self) -> bool {
        self.sans_verrou
    }

    /// Relit et contrôle un morceau.
    fn prendre(&mut self, id: &Empreinte) -> Result<Vec<u8>, CoffreError> {
        let index = self.neuf.as_ref().unwrap_or(&self.depot.index);
        let (support, cache) = (&*self.depot.support, &mut self.cache);
        self.depot
            .prendre_dans(index, id, &mut |nom, place| cache.lire(support, nom, place))
    }

    /// Relit et contrôle un morceau à cette place, et nulle part ailleurs.
    pub(crate) fn a_la_place(
        &mut self,
        id: &Empreinte,
        ici: (Sorte, Place),
    ) -> Result<Vec<u8>, CoffreError> {
        let index = self.neuf.as_ref().unwrap_or(&self.depot.index);
        let (support, cache) = (&*self.depot.support, &mut self.cache);
        self.depot
            .lire(index, id, ici, &mut |nom, p| cache.lire(support, nom, p))
    }

    /// Lit d'un coup un bout de paquet.
    pub(crate) fn tranche(&mut self, paquet: u32, debut: u64, taille: u64) -> io::Result<Vec<u8>> {
        let nom = self.index().paquet(paquet).map(chemin);
        let nom = nom.ok_or(io::ErrorKind::NotFound)?;
        self.cache.lus += taille;
        self.depot.support.lire(&nom, debut, taille as usize)
    }

    /// Contrôle un morceau que `tranche` vient de lire ; elle commence à `debut`.
    pub(crate) fn dans_la_tranche(
        &self,
        id: &Empreinte,
        ici: (Sorte, Place),
        (tranche, debut): (&[u8], u64),
    ) -> Result<Vec<u8>, CoffreError> {
        self.depot.lire(self.index(), id, ici, &mut |_, p| {
            let de = (u64::from(p.debut) - debut) as usize;
            let bloc = tranche.get(de..de + p.taille as usize);
            Ok(bloc.ok_or(io::ErrorKind::UnexpectedEof)?.to_vec())
        })
    }

    /// Vrai si le dépôt répond encore.
    pub(crate) fn repond(&self) -> bool {
        repond_encore(&*self.depot.support)
    }

    /// Octets demandés au dépôt depuis le début, utiles ou non.
    pub(crate) fn lus(&self) -> u64 {
        self.cache.lus
    }

    /// Lit moins d'un coup, pour ne pas dépasser `max` octets avec quelques petits morceaux.
    pub(crate) fn serrer(&mut self, max: u64) {
        self.cache.pas = (max / 16).clamp(SERRE, BLOC);
    }

    /// Un morceau de fichier.
    pub(crate) fn morceau(&mut self, id: &Empreinte) -> Result<&[u8], CoffreError> {
        let octets = match self.dernier.take() {
            Some((connu, octets)) if connu == *id => octets,
            // L'ancien part avant que le suivant n'arrive.
            _ => self.prendre(id)?,
        };
        Ok(&self.dernier.insert((*id, octets)).1)
    }

    /// Un arbre, à lire nœud par nœud.
    pub(crate) fn arbre(&mut self, id: Option<Empreinte>) -> Result<Lecture, CoffreError> {
        let id = id.ok_or(CoffreError::Interne("dossier sans contenu connu"))?;
        self.prendre(&id).map(Lecture::new)
    }

    /// Vrai si l'index connaît ce morceau.
    pub(crate) fn connait(&self, id: &Empreinte) -> bool {
        self.index().places(id).next().is_some()
    }

    /// Nœud à `etapes` sous `racine`. Rien s'il n'y est pas.
    pub(crate) fn trouver(
        &mut self,
        racine: Empreinte,
        etapes: &[&str],
    ) -> Result<Option<Box<Noeud>>, CoffreError> {
        let mut noeud = Box::new(Noeud::dossier(racine));
        for nom in etapes {
            if noeud.subtree.is_none() {
                return Ok(None);
            }
            match self.arbre(noeud.subtree)?.chercher(nom.as_bytes()) {
                Some(suivant) => noeud = suivant,
                None => return Ok(None),
            }
        }
        Ok(Some(noeud))
    }

    /// Rang d'un morceau dans l'index, et sa taille en clair.
    pub(crate) fn rang(&self, id: &Empreinte, sorte: Sorte) -> Option<(usize, u64)> {
        self.index().rang(id, sorte)
    }
}

/// Bouts de paquets gardés en mémoire.
struct Cache {
    /// Taille d'un bloc.
    pas: u64,
    /// Octets demandés.
    lus: u64,
    /// Taille de chaque paquet, d'après l'index.
    tailles: Vec<u64>,
    /// Paquet, numéro du bloc et contenu ; le plus récent à la fin.
    blocs: VecDeque<(u32, u64, Vec<u8>)>,
    /// Un bloc n'est lu en entier qu'à la seconde demande. Sinon, dix octets
    /// ici et là dans mille paquets feraient lire quatre Gio.
    vus: VecDeque<(u32, u64)>,
}

impl Default for Cache {
    fn default() -> Self {
        Cache {
            pas: BLOC,
            lus: 0,
            tailles: Vec::new(),
            blocs: VecDeque::new(),
            vus: VecDeque::new(),
        }
    }
}

impl Cache {
    fn lire(&mut self, support: &dyn Support, nom: &str, place: &Place) -> io::Result<Vec<u8>> {
        let taille = place.taille as usize;
        if taille <= PETIT
            && let Some(octets) = self.assembler(support, nom, place)
        {
            return Ok(octets);
        }
        self.lus += u64::from(place.taille);
        support.lire(nom, place.debut.into(), taille)
    }

    fn assembler(&mut self, support: &dyn Support, nom: &str, place: &Place) -> Option<Vec<u8>> {
        let debut = u64::from(place.debut);
        let fin = debut + u64::from(place.taille);
        let mut octets = Vec::with_capacity(place.taille as usize);
        let pas = self.pas;
        for n in debut / pas..fin.div_ceil(pas) {
            let ici = n * pas;
            let bloc = self.bloc(support, nom, (place.paquet, n))?;
            let (de, a) = (debut.max(ici) - ici, fin.min(ici + pas) - ici);
            octets.extend_from_slice(bloc.get(de as usize..a as usize)?);
        }
        Some(octets)
    }

    /// Un bloc gardé, ou lu maintenant s'il a déjà été demandé.
    fn bloc(&mut self, support: &dyn Support, nom: &str, cle: (u32, u64)) -> Option<&[u8]> {
        let bloc = if let Some(i) = self.blocs.iter().position(|b| (b.0, b.1) == cle) {
            self.blocs.remove(i)?
        } else if let Some(i) = self.vus.iter().position(|v| *v == cle) {
            self.vus.remove(i);
            let debut = cle.1 * self.pas;
            let total = *self.tailles.get(cle.0 as usize)?;
            let taille = total.checked_sub(debut)?.min(self.pas);
            self.lus += taille;
            if self.blocs.len() >= BLOCS {
                self.blocs.pop_front();
            }
            (
                cle.0,
                cle.1,
                support.lire(nom, debut, taille as usize).ok()?,
            )
        } else {
            if self.vus.len() >= VUS {
                self.vus.pop_front();
            }
            self.vus.push_back(cle);
            return None;
        };
        self.blocs.push_back(bloc);
        self.blocs.back().map(|b| &b.2[..])
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::fichier::ranger;
    use crate::support::Memoire;
    use crate::verrou::Rythme;

    /// Une clé USB devenue illisible en écriture ne doit pas arrêter une
    /// restauration à mi-chemin.
    #[test]
    fn lost_lock_is_told_and_reading_goes_on() {
        let support = Arc::new(Memoire::default());
        let mut depot = Depot::creer(support.clone(), "secret").unwrap();
        let id = depot.deposer(Sorte::Donnees, b"x").unwrap();
        depot.cloturer().unwrap();
        depot.rythme = Rythme {
            tic: Duration::from_millis(20),
            renouveler: Duration::from_millis(50),
            perime: Duration::from_millis(500),
        };
        let mut lecteur = Lecteur::new(&depot).unwrap();
        // Le verrou se renouvelle pendant la lecture.
        std::thread::sleep(Duration::from_millis(600));
        lecteur.tenir();
        assert!(!lecteur.sans_verrou());
        *support.reste.lock().unwrap() = Some(0);
        std::thread::sleep(Duration::from_millis(700));
        lecteur.tenir();
        assert!(lecteur.sans_verrou() && depot.lu_sans_verrou());
        assert_eq!(lecteur.morceau(&id).unwrap(), b"x");
    }

    /// Pris par un autre programme, ou avec un verrou qui ne se lit pas : une
    /// restauration passe quand même, et le dit.
    #[test]
    fn no_lock_ever_stops_a_reading() {
        let support = Arc::new(Memoire::default());
        let mut depot = Depot::creer(support.clone(), "secret").unwrap();
        let id = depot.deposer(Sorte::Donnees, b"x").unwrap();
        depot.cloturer().unwrap();
        let lire = |cas: &str| {
            let mut lecteur = Lecteur::new(&depot).expect(cas);
            assert!(lecteur.sans_verrou() && depot.lu_sans_verrou(), "{cas}");
            assert_eq!(lecteur.morceau(&id).unwrap(), b"x", "{cas}");
        };
        let json = r#"{"time":"2999-01-01T00:00:00Z","exclusive":true,"hostname":"pc","pid":1}"#;
        let nom = ranger(&*support, &depot.cles, "locks", json.as_bytes()).unwrap();
        lire("exclusif");
        support.effacer(&format!("locks/{nom}")).unwrap();
        let abime = format!("locks/{}", Empreinte::de(b"y"));
        support.ecrire(&abime, b"y").unwrap();
        lire("abîmé");
        support.effacer(&abime).unwrap();
        assert!(!Lecteur::new(&depot).unwrap().sans_verrou());
    }
}
