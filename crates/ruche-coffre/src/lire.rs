//! Rendre les fichiers d'une copie, relire un flux, vérifier une copie.
//!
//! Le dépôt a pu être abîmé, ou fabriqué par quelqu'un qui en a la clé. Ce qui
//! ne peut pas être rendu est nommé et le reste revient ; rien ne s'écrit hors
//! du dossier donné, ni par-dessus un fichier.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::os::fd::OwnedFd;

use rustix::io::Errno;

use crate::arbre::{Genre, Lecture, Noeud, nom_lu};
use crate::cible::{self, Plage, nom_permis};
use crate::ecrire::{Noms, texte, vrai_nom};
use crate::lecteur::Lecteur;
use crate::{CoffreError, Depot, Empreinte, Instantane, MAX_ARBRE, NonCopie, Sorte};

/// Dossiers l'un dans l'autre, au plus : chacun garde un fichier ouvert. Nos
/// copies en ont 256, plus ceux qui mènent à un dossier demandé.
const PROFONDEUR: usize = 512;
/// Descriptions de sous-dossiers en attente, du volume au dossier courant. Une
/// de nos copies n'en a jamais plus de 64 Mio, voir `Copie::retenir`.
const MAX_ATTENTE: usize = MAX_ARBRE / 2 * 3;
/// Place pour retrouver les fichiers à plusieurs noms : environ 200 000.
const PLACE_LIENS: usize = 32 << 20;
/// Ce qu'un tel fichier y prend en plus de son chemin.
const PAR_LIEN: usize = 100;

/// Ce qu'une restauration a rendu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendu {
    /// Fichiers rendus. Un fichier à plusieurs noms compte pour chacun.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
    /// Ce qui manque, dossiers entiers compris, et ce qui est revenu sans un
    /// de ses attributs : la raison le dit. Les premiers seulement s'il y en a
    /// trop.
    pub manquants: Vec<NonCopie>,
    /// Leur vrai nombre. Zéro : tout est revenu.
    pub manquants_total: u64,
    /// La lecture s'est faite sans verrou, au moins en partie : disque en
    /// lecture seule, ou devenu impossible à écrire. À signaler.
    pub sans_verrou: bool,
}

impl Depot {
    /// Rend `chemin` d'une copie dans le dossier `vers`.
    ///
    /// `chemin` s'écrit comme dans `Instantane::chemins`, avec ou sans `/`
    /// devant. Si c'est un dossier, son contenu va directement dans `vers`, qui
    /// prend ses droits, son propriétaire et sa date ; si c'est un fichier, il
    /// y revient sous son nom. `/` rend toute la copie, un dossier par volume.
    /// Les dossiers demandés à la copie reviennent l'un après l'autre, dans le
    /// même ordre.
    ///
    /// `uid` donne le propriétaire à écrire pour chaque identifiant de
    /// l'instance, de 0 à 65535. `suivi(fait, total)` compte en octets, et est
    /// appelé à chaque morceau.
    ///
    /// Un fichier déjà présent n'est pas touché, et compte parmi les
    /// manquants. Une erreur veut dire que la restauration s'est arrêtée en
    /// route : disque plein, par exemple.
    pub fn rendre(
        &self,
        id: &str,
        chemin: &str,
        vers: OwnedFd,
        uid: &dyn Fn(u32) -> u32,
        suivi: &mut dyn FnMut(u64, u64),
    ) -> Result<Rendu, CoffreError> {
        let etapes = etapes(chemin)?;
        let mut lecteur = Lecteur::new(self)?;
        let (instantane, arbre) = self.instantane(id)?;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .ok_or_else(|| absent(chemin))?;
        let total = mesurer(&mut lecteur, &noeud);
        let mut r = Restauration {
            lecteur,
            racine: vers,
            // Un fichier seul garde son nom ; un dossier donne le sien à `vers`.
            prefixe: 0,
            plage: Plage(uid),
            suivi,
            total,
            fait: 0,
            fichiers: 0,
            octets: 0,
            manquants: Noms::new(),
            liens: Liens::default(),
            attente: 0,
            faits: BTreeSet::new(),
        };
        let mut chemin = etapes.join("/").into_bytes();
        if noeud.genre == Genre::Dossier {
            r.prefixe = chemin.len();
            r.volume(&noeud, &etapes, &instantane, &mut chemin)?;
        } else {
            let parent = etapes.split_last().map_or(&[][..], |(_, p)| p);
            chemin = parent.join("/").into_bytes();
            r.prefixe = chemin.len();
            let racine = r.racine.try_clone().map_err(refuse(&chemin))?;
            r.entree(&racine, &noeud, &mut chemin, 1)?;
        }
        // Rendu veut dire sur le disque, même après une coupure de courant.
        rustix::fs::syncfs(&r.racine).map_err(|e| refuse(&chemin)(e.into()))?;
        (r.suivi)(total, total);
        Ok(Rendu {
            fichiers: r.fichiers,
            octets: r.octets,
            manquants_total: r.manquants.total,
            manquants: r.manquants.noms,
            sans_verrou: r.lecteur.sans_verrou(),
        })
    }

    /// Écrit dans `vers` le contenu du flux ou du fichier `nom` d'une copie, et
    /// rend son empreinte, la même que `Copie::flux`. Après une erreur, ce qui
    /// est déjà écrit n'est qu'un début : ne pas s'en servir.
    pub fn flux(
        &self,
        id: &str,
        nom: &str,
        vers: &mut dyn Write,
    ) -> Result<Empreinte, CoffreError> {
        let etapes = etapes(nom)?;
        let mut lecteur = Lecteur::new(self)?;
        let arbre = self.instantane(id)?.1;
        let noeud = lecteur
            .trouver(arbre, &etapes)?
            .filter(|n| n.genre == Genre::Fichier)
            .ok_or_else(|| absent(nom))?;
        let mut somme = ring::digest::Context::new(&ring::digest::SHA256);
        let mut taille = 0;
        for morceau in noeud.content.iter().flatten() {
            lecteur.tenir();
            let octets = lecteur.morceau(morceau).map_err(dans_fichier(nom))?;
            somme.update(octets);
            taille += octets.len() as u64;
            vers.write_all(octets).map_err(refuse(nom.as_bytes()))?;
        }
        if taille != noeud.size {
            return Err(CoffreError::Altere(nom.to_owned()));
        }
        vers.flush().map_err(refuse(nom.as_bytes()))?;
        let mut octets = [0; 32];
        octets.copy_from_slice(somme.finish().as_ref());
        Ok(Empreinte(octets))
    }

    /// Relit et contrôle tout ce qu'il faut pour rendre une copie, sans rien
    /// écrire. L'erreur nomme le premier fichier qui ne reviendrait pas. Un
    /// morceau commun à plusieurs fichiers n'est relu qu'une fois.
    pub fn verifier(&self, id: &str) -> Result<(), CoffreError> {
        let mut lecteur = Lecteur::new(self)?;
        let arbre = self.instantane(id)?.1;
        let mut vus = Vus::default();
        let mut pile = vec![(Some(arbre), Vec::new())];
        while let Some((arbre, chemin)) = pile.pop() {
            let ici = if chemin.is_empty() {
                "/".into()
            } else {
                texte(&chemin)
            };
            let rang = arbre.and_then(|a| lecteur.rang(&a, Sorte::Arbre));
            if rang.is_some_and(|(rang, _)| vus.deja(rang)) {
                continue;
            }
            let mut lecture = lecteur.arbre(arbre).map_err(dans_fichier(&ici))?;
            if let Some((rang, _)) = rang {
                vus.noter(rang);
            }
            while let Some(noeud) = lecture
                .suivant()
                .map_err(|_| CoffreError::Altere(ici.clone()))?
            {
                lecteur.tenir();
                let Some(nom) = nom_lu(&noeud.name).filter(|n| nom_permis(n)) else {
                    let enfant = joindre(&chemin, noeud.name.as_bytes());
                    return Err(CoffreError::Altere(texte(&enfant)));
                };
                let enfant = joindre(&chemin, &nom);
                match noeud.genre {
                    Genre::Dossier => pile.push((noeud.subtree, enfant)),
                    Genre::Fichier => relire(&mut lecteur, &mut vus, &noeud)
                        .map_err(dans_fichier(&texte(&enfant)))?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Vrai si la dernière lecture s'est faite sans verrou, au moins en partie :
    /// disque en lecture seule, ou devenu impossible à écrire.
    pub fn lu_sans_verrou(&self) -> bool {
        self.sans_verrou.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Contrôle le contenu d'un fichier.
fn relire(lecteur: &mut Lecteur<'_>, vus: &mut Vus, noeud: &Noeud) -> Result<(), CoffreError> {
    let mut taille = 0;
    for id in noeud.content.iter().flatten() {
        taille += match lecteur.rang(id, Sorte::Donnees) {
            Some((rang, clair)) if vus.deja(rang) => clair,
            rang => {
                let lu = lecteur.morceau(id)?.len() as u64;
                if let Some((rang, _)) = rang {
                    vus.noter(rang);
                }
                lu
            }
        };
    }
    if taille != noeud.size {
        return Err(CoffreError::Interne(TAILLE_FAUSSE));
    }
    Ok(())
}

/// Morceaux déjà contrôlés, un bit pour chacun : 190 Kio à 1,5 million.
#[derive(Default)]
struct Vus(Vec<u64>);

impl Vus {
    fn deja(&self, rang: usize) -> bool {
        self.0
            .get(rang / 64)
            .is_some_and(|m| m >> (rang % 64) & 1 == 1)
    }

    fn noter(&mut self, rang: usize) {
        if self.0.len() <= rang / 64 {
            self.0.resize(rang / 64 + 1, 0);
        }
        self.0[rang / 64] |= 1 << (rang % 64);
    }
}

/// Octets à rendre. Un dossier illisible ne compte pas : il manquera.
fn mesurer(lecteur: &mut Lecteur<'_>, noeud: &Noeud) -> u64 {
    if noeud.genre != Genre::Dossier {
        return noeud.size;
    }
    let (mut total, mut pile) = (0u64, vec![noeud.subtree]);
    while let Some(arbre) = pile.pop() {
        let Ok(mut lecture) = lecteur.arbre(arbre) else {
            continue;
        };
        while let Ok(Some(noeud)) = lecture.suivant() {
            match noeud.genre {
                Genre::Dossier => pile.push(noeud.subtree),
                _ => total = total.saturating_add(noeud.size),
            }
        }
    }
    total
}

/// Ce qui empêche de rendre une entrée.
enum Echec {
    /// Elle seule : la restauration continue.
    Ici(String),
    /// Toutes les suivantes auraient le même sort.
    Partout(CoffreError),
}

impl From<CoffreError> for Echec {
    fn from(e: CoffreError) -> Self {
        match e {
            CoffreError::Interrompu | CoffreError::Ecriture { .. } => Echec::Partout(e),
            e => Echec::Ici(e.to_string()),
        }
    }
}

/// Range un refus du disque où l'on restaure.
fn echec(chemin: &[u8]) -> impl Fn(io::Error) -> Echec {
    move |cause| match cause.raw_os_error().map(Errno::from_raw_os_error) {
        Some(Errno::EXIST) => Echec::Ici(DEJA_LA.to_owned()),
        Some(
            Errno::NOSPC
            | Errno::DQUOT
            | Errno::IO
            | Errno::ROFS
            | Errno::NOMEM
            | Errno::MFILE
            | Errno::NFILE,
        ) => Echec::Partout(refuse(chemin)(cause)),
        _ => Echec::Ici(format!("écriture impossible : {cause}")),
    }
}

const DEJA_LA: &str = "il y a déjà quelque chose à ce nom : rien n'y a été touché";
const TAILLE_FAUSSE: &str = "le contenu n'a pas la taille annoncée";

struct Restauration<'a> {
    lecteur: Lecteur<'a>,
    racine: OwnedFd,
    /// Début d'un chemin qui mène à `racine`.
    prefixe: usize,
    plage: Plage<'a>,
    suivi: &'a mut dyn FnMut(u64, u64),
    total: u64,
    /// Octets des fichiers passés, rendus ou non.
    fait: u64,
    fichiers: u64,
    octets: u64,
    manquants: Noms<NonCopie>,
    liens: Liens,
    /// Octets des sous-dossiers en attente.
    attente: usize,
    /// Dossiers demandés déjà rendus, avant leur parent.
    faits: BTreeSet<Vec<u8>>,
}

impl Restauration<'_> {
    /// Rend un dossier de la copie dans `racine`.
    fn volume(
        &mut self,
        noeud: &Noeud,
        etapes: &[&str],
        instantane: &Instantane,
        chemin: &mut Vec<u8>,
    ) -> Result<(), CoffreError> {
        let ici = etapes.join("/");
        // Ceux demandés sous ce dossier, dans leur ordre. Le reste, ce sont
        // les dossiers qui y mènent.
        let demandes = instantane.chemins.iter().filter_map(|c| {
            let c = c.strip_prefix('/').unwrap_or(c);
            let sous = match &*ici {
                "" => c,
                ici => c.strip_prefix(ici)?.strip_prefix('/')?,
            };
            sous.split('/').all(vrai_nom).then_some(sous)
        });
        let demandes: Vec<&str> = demandes.collect();
        if demandes.len() > 1 {
            for demande in demandes {
                self.demande(noeud, demande, &mut chemin.clone())?;
            }
        }
        let lecture = self
            .lecteur
            .arbre(noeud.subtree)
            .map_err(dans_fichier(&format!("/{ici}")))?;
        let racine = self.racine.try_clone().map_err(refuse(chemin))?;
        self.contenu(&racine, lecture, chemin, 1)?;
        if !etapes.is_empty() {
            let fini = self.plage.finir(&racine, noeud).map_err(echec(chemin));
            self.noter(fini, chemin)?;
        }
        Ok(())
    }

    /// Rend un dossier demandé, en créant ceux qui y mènent. Ces derniers
    /// auront leurs droits à la fin. Ce qui ne va pas en chemin se verra, et
    /// sera nommé, à ce moment-là.
    fn demande(
        &mut self,
        depart: &Noeud,
        demande: &str,
        chemin: &mut Vec<u8>,
    ) -> Result<(), CoffreError> {
        let mut arbre = depart.subtree;
        let mut ici = self.racine.try_clone().map_err(refuse(chemin))?;
        let etapes: Vec<&str> = demande.split('/').collect();
        for (i, nom) in etapes.iter().enumerate() {
            let lu = self.lecteur.arbre(arbre).ok();
            let Some(noeud) = lu.and_then(|mut l| l.chercher(nom.as_bytes())) else {
                return Ok(());
            };
            let enfant = joindre(chemin, nom.as_bytes());
            if i + 1 == etapes.len() {
                self.entree(&ici, &noeud, chemin, i + 1)?;
                self.faits.insert(enfant);
                return Ok(());
            }
            // Déjà rendu avec un dossier qui le contient.
            if self.faits.contains(&enfant) || noeud.genre != Genre::Dossier {
                return Ok(());
            }
            match cible::dossier(&ici, nom.as_bytes()) {
                Ok(fd) => ici = fd,
                Err(_) => return Ok(()),
            }
            (*chemin, arbre) = (enfant, noeud.subtree);
        }
        Ok(())
    }

    /// Rend ce que décrit un arbre dans `dossier`. Les fichiers d'abord : dans
    /// la descente, il ne reste de cet arbre que ses sous-dossiers.
    fn contenu(
        &mut self,
        dossier: &OwnedFd,
        mut lecture: Lecture,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let attente = self.attente;
        let mut sous_dossiers: Vec<Box<[u8]>> = Vec::new();
        loop {
            match lecture.suivant() {
                Ok(None) => break,
                Err(_) => {
                    self.manquer(chemin, "description abîmée : la suite du dossier manque");
                    break;
                }
                Ok(Some(noeud)) if noeud.genre == Genre::Dossier => {
                    let json = lecture.dernier();
                    if self.attente + json.len() > MAX_ATTENTE {
                        self.manquer(chemin, "trop de sous-dossiers : la suite manque");
                        break;
                    }
                    self.attente += json.len();
                    sous_dossiers.push(json.into());
                }
                Ok(Some(noeud)) => self.entree(dossier, &noeud, chemin, niveau)?,
            }
        }
        drop(lecture);
        for json in sous_dossiers {
            if let Ok(noeud) = serde_json::from_slice::<Box<Noeud>>(&json) {
                drop(json);
                self.entree(dossier, &noeud, chemin, niveau)?;
            }
        }
        self.attente = attente;
        Ok(())
    }

    /// Rend une entrée d'un dossier, quelle qu'elle soit, ou la dit manquante.
    fn entree(
        &mut self,
        dossier: &OwnedFd,
        noeud: &Noeud,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<(), CoffreError> {
        let avant = chemin.len();
        let Some(nom) = nom_lu(&noeud.name).filter(|n| nom_permis(n)) else {
            let enfant = joindre(chemin, noeud.name.as_bytes());
            self.manquer(&enfant, "nom interdit : il sortirait de son dossier");
            self.passer(noeud);
            return Ok(());
        };
        ajouter(chemin, &nom);
        if !self.faits.contains(chemin) {
            self.lecteur.tenir();
            let fait = match noeud.genre {
                Genre::Dossier => self.dossier(dossier, &nom, noeud, chemin, niveau),
                Genre::Fichier => self.fichier(dossier, &nom, noeud, chemin),
                Genre::Lien => self.plage.lien(dossier, &nom, noeud).map_err(echec(chemin)),
                Genre::Bloc | Genre::Caractere => self
                    .plage
                    .peripherique(dossier, &nom, noeud)
                    .map_err(echec(chemin)),
                Genre::Autre => Err(Echec::Ici(
                    "ni fichier, ni dossier, ni lien : laissé de côté".to_owned(),
                )),
            };
            self.passer(noeud);
            self.noter(fait, chemin)?;
        }
        chemin.truncate(avant);
        Ok(())
    }

    /// Un fichier est passé, rendu ou non.
    fn passer(&mut self, noeud: &Noeud) {
        if noeud.genre != Genre::Dossier {
            self.fait = self.fait.saturating_add(noeud.size);
            (self.suivi)(self.fait.min(self.total), self.total);
        }
    }

    /// Nomme ce qui manque. Seul un échec général est une erreur.
    fn noter(
        &mut self,
        fait: Result<Option<String>, Echec>,
        chemin: &[u8],
    ) -> Result<(), CoffreError> {
        match fait {
            Ok(None) => {}
            Ok(Some(raison)) | Err(Echec::Ici(raison)) => self.manquer(chemin, &raison),
            Err(Echec::Partout(e)) => return Err(e),
        }
        Ok(())
    }

    #[inline(never)]
    fn manquer(&mut self, chemin: &[u8], raison: &str) {
        let taille = chemin.len() + raison.len();
        let chemin = if chemin.is_empty() {
            "/".into()
        } else {
            texte(chemin)
        };
        let raison = raison.to_owned();
        self.manquants.ajouter(NonCopie { chemin, raison }, taille);
    }

    fn dossier(
        &mut self,
        parent: &OwnedFd,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &mut Vec<u8>,
        niveau: usize,
    ) -> Result<Option<String>, Echec> {
        if niveau >= PROFONDEUR {
            return Err(Echec::Ici("plus de 512 dossiers l'un dans l'autre".into()));
        }
        // D'abord ce qu'il contient : illisible, le dossier n'est pas créé.
        let lecture = self.lecteur.arbre(noeud.subtree)?;
        let fd = cible::dossier(parent, nom).map_err(echec(chemin))?;
        self.contenu(&fd, lecture, chemin, niveau + 1)?;
        // En dernier : y créer un fichier change sa date, et ses listes
        // d'accès par défaut iraient à ce qu'on y crée.
        self.plage.finir(&fd, noeud).map_err(echec(chemin))
    }

    #[inline(never)]
    fn fichier(
        &mut self,
        dossier: &OwnedFd,
        nom: &[u8],
        noeud: &Noeud,
        chemin: &[u8],
    ) -> Result<Option<String>, Echec> {
        let contenu = noeud.content.as_deref().unwrap_or_default();
        let mut separe = None;
        let lien = (noeud.links > 1).then(|| Lien::de(noeud, contenu));
        if let Some(source) = lien.as_ref().and_then(|l| self.liens.trouver(l)) {
            match cible::relier(&self.racine, source, dossier, nom) {
                Ok(()) => {
                    self.compter(noeud);
                    return Ok(None);
                }
                Err(e) => match echec(chemin)(e) {
                    // Trop de noms, ou chemin trop long : une copie à part.
                    Echec::Ici(raison) if raison != DEJA_LA => {
                        separe = Some(format!("rendu, mais à part de ses autres noms : {raison}"));
                    }
                    e => return Err(e),
                },
            }
        }
        // Savoir qu'il manque avant d'écrire un téraoctet pour rien.
        if let Some(id) = contenu.iter().find(|id| !self.lecteur.connait(id)) {
            return Err(CoffreError::Inconnu(*id).into());
        }
        let fichier = cible::creer(dossier, nom).map_err(echec(chemin))?;
        let fini = self
            .remplir(&fichier, noeud, contenu, chemin)
            .and_then(|()| self.plage.finir(&fichier, noeud).map_err(echec(chemin)));
        let remarque = fini.inspect_err(|_| cible::effacer(dossier, nom))?;
        self.compter(noeud);
        if let (Some(lien), None) = (lien, &separe) {
            let relatif = &chemin[self.prefixe..];
            let relatif = relatif.strip_prefix(b"/").unwrap_or(relatif);
            if !self.liens.noter(lien, relatif) {
                separe = Some("rendu, mais à part de ses autres noms : ils sont trop".into());
            }
        }
        Ok(remarque.or(separe))
    }

    fn compter(&mut self, noeud: &Noeud) {
        self.fichiers += 1;
        self.octets += noeud.size;
    }

    fn remplir(
        &mut self,
        fichier: &std::fs::File,
        noeud: &Noeud,
        contenu: &[Empreinte],
        chemin: &[u8],
    ) -> Result<(), Echec> {
        let mut place = 0;
        for id in contenu {
            self.lecteur.tenir();
            let octets = self.lecteur.morceau(id)?;
            let fin = place + octets.len() as u64;
            if fin > noeud.size {
                return Err(Echec::Ici(TAILLE_FAUSSE.into()));
            }
            cible::poser(fichier, place, octets).map_err(echec(chemin))?;
            place = fin;
            (self.suivi)(self.fait.saturating_add(place).min(self.total), self.total);
        }
        if place != noeud.size {
            return Err(Echec::Ici(TAILLE_FAUSSE.into()));
        }
        // Un trou à la fin ne s'écrit pas : la taille le dit.
        fichier.set_len(place).map_err(echec(chemin))
    }
}

/// Fichier à plusieurs noms. Le contenu en fait partie : pendant une copie, un
/// numéro d'inode libéré peut resservir pour un autre fichier.
#[derive(PartialEq, Eq, Hash)]
struct Lien {
    disque: u64,
    inode: u64,
    contenu: Empreinte,
}

impl Lien {
    fn de(noeud: &Noeud, contenu: &[Empreinte]) -> Self {
        let ids: Vec<u8> = contenu.iter().flat_map(|id| *id.octets()).collect();
        Lien {
            disque: noeud.device_id,
            inode: noeud.inode,
            contenu: Empreinte::de(&ids),
        }
    }
}

/// Où est revenu le premier nom de chacun, sous `racine`.
struct Liens {
    place: usize,
    premiers: HashMap<Lien, Box<[u8]>>,
}

impl Default for Liens {
    fn default() -> Self {
        Liens {
            place: PLACE_LIENS,
            premiers: HashMap::new(),
        }
    }
}

impl Liens {
    fn trouver(&self, lien: &Lien) -> Option<&[u8]> {
        self.premiers.get(lien).map(|c| &**c)
    }

    /// Faux s'il n'y a plus de place.
    fn noter(&mut self, lien: Lien, chemin: &[u8]) -> bool {
        let Some(reste) = self.place.checked_sub(chemin.len() + PAR_LIEN) else {
            return false;
        };
        self.place = reste;
        self.premiers.insert(lien, chemin.into());
        true
    }
}

/// Étapes d'un chemin de la copie. `/` n'en a aucune.
fn etapes(chemin: &str) -> Result<Vec<&str>, CoffreError> {
    let sous = chemin.strip_prefix('/').unwrap_or(chemin);
    if sous.is_empty() && !chemin.is_empty() {
        return Ok(Vec::new());
    }
    let etapes: Vec<&str> = sous.split('/').collect();
    if !etapes.iter().all(|e| vrai_nom(e)) {
        return Err(CoffreError::Chemin {
            chemin: chemin.to_owned(),
            raison: "écrire `volume/chemin`, sans `..`",
        });
    }
    Ok(etapes)
}

fn absent(chemin: &str) -> CoffreError {
    CoffreError::Chemin {
        chemin: chemin.to_owned(),
        raison: "absent de cette copie",
    }
}

fn dans_fichier(chemin: &str) -> impl Fn(CoffreError) -> CoffreError {
    move |cause| CoffreError::Contenu {
        fichier: chemin.to_owned(),
        cause: Box::new(cause),
    }
}

fn refuse(chemin: &[u8]) -> impl Fn(io::Error) -> CoffreError {
    move |cause| CoffreError::Ecriture {
        fichier: texte(chemin),
        cause,
    }
}

fn ajouter(chemin: &mut Vec<u8>, nom: &[u8]) {
    if !chemin.is_empty() {
        chemin.push(b'/');
    }
    chemin.extend_from_slice(nom);
}

fn joindre(chemin: &[u8], nom: &[u8]) -> Vec<u8> {
    let mut enfant = chemin.to_vec();
    ajouter(&mut enfant, nom);
    enfant
}
