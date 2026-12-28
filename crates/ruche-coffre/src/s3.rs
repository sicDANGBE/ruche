//! Dépôt rangé dans un stockage compatible S3.
//!
//! Un objet par fichier du dépôt. Tout est déjà chiffré : le stockage ne voit que des
//! tailles et des dates. Effacer pour de bon n'est possible à personne qui n'a que
//! notre clé si le seau garde ses anciennes versions et si cette clé n'a pas le droit
//! de les effacer : [`S3::versions`] dit le premier point, pas le second.

mod cache;
mod echange;

use std::fmt;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use data_encoding::{BASE64, HEXLOWER};
use http::{HeaderValue, Method, Request};
use ring::digest::{SHA256, digest};
use ruche_sigv4::{sign_v4, stamp};
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;
use zeroize::Zeroizing;

use crate::chiffre::hasard;
use crate::{Avance, Support};
use cache::Cache;
use echange::{Echange, Reponse, Serveur};
pub use echange::{Hote, Reseau};

/// Envois d'une même requête, au plus. La pause double de l'un à l'autre.
const ESSAIS: u32 = 6;
/// Plus grosse page de liste : mille clés d'un Kio, et ce qui les entoure.
const PAGE_MAX: usize = 8 << 20;
/// Plus grosse réponse aux autres questions.
const PETITE: usize = 64 << 10;
/// Objet vide et permanent, qui sert à voir si le serveur sait refuser de remplacer.
/// restic ne lit rien dans `tmp`.
const TEMOIN: &str = "tmp/ecriture-exclusive";
/// Marque de l'écriture exclusive qui a posé un objet.
const MARQUE: &str = "x-amz-meta-ruche";

/// Où ranger le dépôt, et avec quelle clé.
#[derive(Clone)]
pub struct Seau {
    /// `https://hôte[:port]`.
    pub adresse: String,
    /// Région, comme l'attend la signature.
    pub region: String,
    /// Nom du seau.
    pub nom: String,
    /// Dossier du dépôt dans le seau. Vide : la racine.
    pub prefixe: String,
    /// Identifiant de la clé d'accès.
    pub cle: String,
    /// Clé d'accès.
    pub secret: Zeroizing<String>,
}

impl fmt::Debug for Seau {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Pas l'adresse : une clé a pu y être collée par erreur.
        f.debug_struct("Seau")
            .field("nom", &self.nom)
            .field("prefixe", &self.prefixe)
            .finish_non_exhaustive()
    }
}

/// Comment joindre le stockage.
#[derive(Debug, Clone)]
pub struct Acces {
    /// Autorités de certification acceptées.
    pub tls: Arc<ClientConfig>,
    /// Qui ouvre les connexions.
    pub reseau: Reseau,
    /// Accepte `http://`, et seulement vers une adresse locale. Les données restent
    /// chiffrées et la clé d'accès ne passe pas, mais rien n'empêche plus une machine du
    /// réseau de se faire passer pour le stockage.
    pub en_clair: bool,
    /// Délais.
    pub delais: Delais,
}

/// Délais d'un échange.
#[derive(Debug, Clone, Copy)]
pub struct Delais {
    /// Sans un octet reçu ni envoyé pendant ce temps, la requête est abandonnée.
    pub silence: Duration,
    /// Avant le deuxième envoi d'une requête. Double ensuite à chaque fois.
    pub pause: Duration,
}

impl Default for Delais {
    fn default() -> Self {
        Delais {
            silence: Duration::from_secs(60),
            pause: Duration::from_secs(1),
        }
    }
}

/// Ce que le seau fait d'un objet effacé ou remplacé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Versions {
    /// Il garde l'ancienne version.
    Gardees,
    /// Il ne la garde pas, ou pas pour tous les objets : qui a la clé peut tout effacer.
    Absentes,
    /// La clé n'a pas le droit de le demander, ou le serveur ne connaît pas la question.
    Inconnues,
}

/// Dépôt rangé dans un seau S3.
///
/// Ses appels attendent leur réponse : à ne pas faire depuis une tâche asynchrone.
pub struct S3 {
    seau: Seau,
    /// Valeur de l'en-tête `host`.
    hote: String,
    echange: Arc<Echange>,
    pause: Duration,
    /// Le serveur a prouvé qu'il sait refuser de remplacer.
    exclusif: AtomicBool,
    cache: Option<Cache>,
}

impl fmt::Debug for S3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3")
            .field("hote", &self.hote)
            .field("seau", &self.seau)
            .finish_non_exhaustive()
    }
}

/// Une requête, avant sa signature.
struct Demande {
    methode: Method,
    /// Clé de l'objet, préfixe compris. Vide : le seau lui-même.
    cle: String,
    /// Triée et écrite comme elle part.
    recherche: String,
    entetes: Vec<(&'static str, String)>,
}

impl Demande {
    fn new(methode: Method, cle: String) -> Self {
        Demande {
            methode,
            cle,
            recherche: String::new(),
            entetes: Vec::new(),
        }
    }

    fn avec(mut self, nom: &'static str, valeur: String) -> Self {
        self.entetes.push((nom, valeur));
        self
    }
}

/// Réponse, et ce qu'on sait des envois d'avant.
struct Recu {
    reponse: Reponse,
    /// Un envoi précédent est resté sans réponse claire : il a pu être fait.
    doute: bool,
}

fn invalide(quoi: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, format!("S3 : {quoi}"))
}

fn inattendue(quoi: &str) -> io::Error {
    io::Error::other(format!("S3 : réponse inattendue, {quoi}"))
}

impl S3 {
    /// Prépare l'accès, sans rien demander encore au stockage.
    pub fn ouvrir(seau: Seau, acces: Acces, avance: Avance) -> io::Result<S3> {
        let hote = Hote::lire(&seau.adresse)?;
        if hote.en_clair && !acces.en_clair {
            return Err(invalide("http:// refusé, la connexion serait en clair"));
        }
        let simple = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic());
        if !simple(&seau.cle) || !simple(&seau.region) || seau.secret.is_empty() {
            return Err(invalide("clé d'accès ou région impossible"));
        }
        if !simple(&seau.nom) || seau.nom.contains('/') || !nom_simple(&seau.nom) {
            return Err(invalide("nom de seau impossible"));
        }
        let prefixe = seau.prefixe.trim_matches('/').to_owned();
        if !prefixe.is_empty() && !nom_simple(&prefixe) {
            return Err(invalide("préfixe impossible"));
        }
        let tls = match hote.en_clair {
            true => None,
            false => {
                let nom = ServerName::try_from(hote.nom.clone());
                let nom = nom.map_err(|_| invalide("nom de serveur impossible"))?;
                Some((acces.tls.into(), nom))
            }
        };
        let entete = hote.entete.clone();
        let serveur = Serveur {
            hote,
            tls,
            reseau: acces.reseau,
            silence: acces.delais.silence,
        };
        Ok(S3 {
            hote: entete,
            seau: Seau { prefixe, ..seau },
            echange: Arc::new(Echange::new(serveur, avance)?),
            pause: acces.delais.pause,
            exclusif: AtomicBool::new(false),
            cache: None,
        })
    }

    /// Le même stockage, vu depuis un de ses dossiers. Les connexions sont partagées, le
    /// cache non.
    pub fn sous(&self, dossier: &str) -> io::Result<S3> {
        let prefixe = self.cle(dossier)?;
        Ok(S3 {
            hote: self.hote.clone(),
            seau: Seau {
                prefixe,
                ..self.seau.clone()
            },
            echange: self.echange.clone(),
            pause: self.pause,
            exclusif: AtomicBool::new(false),
            cache: None,
        })
    }

    /// Garde dans ce dossier, qui existe, les index, les instantanés et les paquets
    /// d'arbres déjà lus, encore chiffrés. Sans lui, chaque copie les redemande tous, un
    /// par un.
    pub fn avec_cache(mut self, dossier: &Path) -> io::Result<S3> {
        self.cache = Some(Cache::ouvrir(dossier)?);
        Ok(self)
    }

    /// Demande si le seau garde les anciennes versions. Sans elles, une machine piratée
    /// peut effacer ses copies : à signaler, pas à refuser.
    pub fn versions(&self) -> io::Result<Versions> {
        let mut d = Demande::new(Method::GET, String::new());
        d.recherche = "versioning=".into();
        let r = self.demander(&d, b"", PETITE)?.reponse;
        if matches!(r.statut.as_u16(), 403 | 501) {
            return Ok(Versions::Inconnues);
        }
        let texte = texte(reussie(r)?)?;
        if !texte.contains("<VersioningConfiguration") {
            return Err(inattendue("rien sur les versions du seau"));
        }
        // MinIO sait laisser des dossiers sans versions : le nôtre en est peut-être.
        let partiel = texte.contains("<ExcludedPrefixes>")
            || balise(&texte, "ExcludeFolders").is_some_and(|v| v == "true");
        Ok(match balise(&texte, "Status") {
            Some("Enabled") if !partiel => Versions::Gardees,
            _ => Versions::Absentes,
        })
    }

    /// Vrai si la clé d'accès peut effacer une ancienne version pour de bon. Un essai sur
    /// un objet qui n'existe pas : rien n'est effacé, et seul le droit décide de la réponse.
    pub fn efface_les_versions(&self) -> io::Result<bool> {
        let nom = format!("tmp/droits-{}", HEXLOWER.encode(&tirer::<16>()?));
        let mut d = Demande::new(Method::DELETE, self.cle(&nom)?);
        d.recherche = "versionId=null".into();
        let r = self.demander(&d, b"", PETITE)?.reponse;
        match r.statut.as_u16() {
            401 | 403 if code(&r) == "AccessDenied" => Ok(false),
            // L'objet manque, et c'est tout ce qui gêne.
            404 => Ok(true),
            _ => reussie(r).map(|_| true),
        }
    }

    /// Dossiers dont le nom commence par `debut`, sans ce qu'ils contiennent.
    pub fn dossiers(&self, debut: &str) -> io::Result<Vec<String>> {
        let racine = match self.seau.prefixe.as_str() {
            "" => String::new(),
            p => format!("{p}/"),
        };
        let prefixe = format!("{racine}{debut}");
        let mut noms = Vec::new();
        self.pages(&prefixe, true, &mut |page| {
            for d in page.split("<CommonPrefixes>").skip(1) {
                let nom = balise(d, "Prefix").and_then(clair);
                let nom = nom.ok_or_else(|| inattendue("liste illisible"))?;
                let nom = nom.strip_prefix(&racine).and_then(|n| n.strip_suffix('/'));
                noms.extend(nom.filter(|n| nom_simple(n)).map(str::to_owned));
            }
            Ok(())
        })?;
        Ok(noms)
    }

    /// Clé d'un fichier du dépôt.
    fn cle(&self, nom: &str) -> io::Result<String> {
        if !nom_simple(nom) {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(match self.seau.prefixe.as_str() {
            "" => nom.to_owned(),
            p => format!("{p}/{nom}"),
        })
    }

    /// Chemin d'une clé dans une requête, ou source d'une copie.
    fn chemin(&self, cle: &str) -> String {
        format!("/{}/{}", self.seau.nom, encoder(cle, b"/"))
    }

    fn signer(&self, d: &Demande, empreinte: &[u8]) -> io::Result<Request<()>> {
        let maintenant = SystemTime::now();
        let mut chemin = self.chemin(&d.cle);
        if !d.recherche.is_empty() {
            chemin = format!("{chemin}?{}", d.recherche);
        }
        let mut r = Request::builder()
            .method(&d.methode)
            .uri(chemin)
            .header("host", &self.hote)
            .header("x-amz-content-sha256", HEXLOWER.encode(empreinte))
            .header("x-amz-date", stamp(maintenant, false));
        for (nom, valeur) in &d.entetes {
            r = r.header(*nom, valeur);
        }
        let mut r = r.body(()).map_err(|_| invalide("requête impossible"))?;
        let s = &self.seau;
        let signature = sign_v4(&r, &s.cle, &s.secret, &s.region, maintenant);
        let mut signature =
            HeaderValue::from_str(&signature).map_err(|_| invalide("clé d'accès impossible"))?;
        signature.set_sensitive(true);
        r.headers_mut().insert("authorization", signature);
        Ok(r)
    }

    /// Envoie une requête, et recommence après une panne passagère. Rend toute autre
    /// réponse, refus compris.
    fn demander(&self, d: &Demande, octets: &[u8], max: usize) -> io::Result<Recu> {
        let empreinte = digest(&SHA256, octets);
        let (mut pause, mut doute) = (self.pause, false);
        let mut essai = 1;
        loop {
            // Signée à chaque fois : une signature ne vaut que quelques minutes.
            let requete = self.signer(d, empreinte.as_ref())?;
            let r = self.echange.envoyer(requete, octets, max);
            let encore = match &r {
                Ok(r) => passagere(d, r),
                Err(e) => e.passager,
            };
            if !encore || essai == ESSAIS {
                let reponse = r.map_err(|e| e.cause)?;
                return Ok(Recu { reponse, doute });
            }
            // Un conflit, lui, dit que rien n'a été fait.
            doute |= !matches!(r, Ok(r) if r.statut == 409);
            // Une part au hasard : deux machines refusées ensemble ne reviennent pas
            // ensemble.
            let part = u32::from(u16::from_le_bytes(tirer()?));
            std::thread::sleep(pause / 2 + pause / 2 * part / u32::from(u16::MAX));
            pause *= 2;
            essai += 1;
        }
    }

    /// Une requête sur un objet, qui doit réussir.
    fn objet(&self, methode: Method, nom: &str, max: usize) -> io::Result<Reponse> {
        let d = Demande::new(methode, self.cle(nom)?);
        reussie(self.demander(&d, b"", max)?.reponse)
    }

    /// Demande d'écriture. Le sceau d'intégrité est exigé par les seaux verrouillés.
    fn ecriture(&self, nom: &str, octets: &[u8]) -> io::Result<Demande> {
        let somme = BASE64.encode(digest(&SHA256, octets).as_ref());
        Ok(Demande::new(Method::PUT, self.cle(nom)?).avec("x-amz-checksum-sha256", somme))
    }

    /// Vérifie que le serveur sait refuser de remplacer. S'il ignore la condition en
    /// silence, deux machines pourraient créer le même dépôt, chacune avec sa clé.
    fn verifier_exclusif(&self) -> io::Result<()> {
        if self.exclusif.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Seul un refus prouve quelque chose. Le témoin reste : l'effacer ferait croire à
        // une autre machine, au même moment, que la condition est ignorée.
        for _ in 0..2 {
            let d = self
                .ecriture(TEMOIN, b"")?
                .avec("if-none-match", "*".into());
            let r = self.demander(&d, b"", PETITE)?.reponse;
            match r.statut.as_u16() {
                412 => {
                    self.exclusif.store(true, Ordering::Relaxed);
                    return Ok(());
                }
                501 => break,
                _ => reussie(r)?,
            };
        }
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "S3 : ce stockage ne sait pas refuser de remplacer un objet (`If-None-Match: *`) ; \
             deux machines pourraient y créer le même dépôt à la fois",
        ))
    }

    /// Vrai si l'objet actuel porte cette marque.
    fn porte(&self, nom: &str, marque: &str) -> io::Result<bool> {
        let r = self.objet(Method::HEAD, nom, PETITE)?;
        Ok(r.entetes.get(MARQUE).is_some_and(|m| m == marque))
    }

    /// Une page de liste. `dossiers` : ce qui est plus bas n'y est que par son dossier.
    fn page(&self, prefixe: &str, dossiers: bool, jeton: Option<&str>) -> io::Result<String> {
        let mut d = Demande::new(Method::GET, String::new());
        if let Some(j) = jeton {
            d.recherche = format!("continuation-token={}&", encoder(j, b""));
        }
        if dossiers {
            d.recherche += "delimiter=%2F&";
        }
        d.recherche += &format!("list-type=2&prefix={}", encoder(prefixe, b""));
        let texte = texte(reussie(self.demander(&d, b"", PAGE_MAX)?.reponse)?)?;
        // Prise pour une liste vide, une page d'autre chose ferait croire à un dépôt vide.
        match texte.contains("<ListBucketResult") {
            true => Ok(texte),
            false => Err(inattendue("pas une liste")),
        }
    }

    /// Montre à `vu` chaque page d'une liste.
    fn pages(
        &self,
        prefixe: &str,
        dossiers: bool,
        vu: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut jeton: Option<String> = None;
        loop {
            let page = self.page(prefixe, dossiers, jeton.as_deref())?;
            vu(&page)?;
            if balise(&page, "IsTruncated") != Some("true") {
                return Ok(());
            }
            let suite = balise(&page, "NextContinuationToken").and_then(clair);
            // Une liste incomplète ferait croire des paquets perdus.
            if suite.is_none() || suite == jeton {
                return Err(inattendue("liste sans suite"));
            }
            jeton = suite;
        }
    }
}

impl Support for S3 {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        let d = self.ecriture(nom, octets)?;
        reussie(self.demander(&d, octets, PETITE)?.reponse)?;
        if let Some(c) = &self.cache {
            c.ecrit(nom, octets);
        }
        Ok(())
    }

    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        let d = self.ecriture(nom, octets)?;
        self.verifier_exclusif()?;
        let marque = HEXLOWER.encode(&tirer::<16>()?);
        let d = d
            .avec("if-none-match", "*".into())
            .avec(MARQUE, marque.clone());
        let r = self.demander(&d, octets, PETITE)?;
        if r.reponse.statut != 412 {
            return reussie(r.reponse).map(drop);
        }
        // Une réponse s'est perdue : c'est peut-être notre propre objet qui nous refuse.
        if r.doute && self.porte(nom, &marque)? {
            return Ok(());
        }
        Err(ErrorKind::AlreadyExists.into())
    }

    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        let court = || io::Error::from(ErrorKind::UnexpectedEof);
        let mut d = Demande::new(Method::GET, self.cle(nom)?);
        // Aucun objet n'est aussi gros.
        let fin = debut
            .checked_add(taille as u64)
            .filter(|f| i64::try_from(*f).is_ok())
            .ok_or_else(court)?;
        if taille == 0 {
            let r = self.objet(Method::HEAD, nom, PETITE)?;
            let total = r.entetes.get("content-length");
            let total = total.and_then(|t| t.to_str().ok()?.parse::<u64>().ok());
            return match total {
                Some(t) if t >= debut => Ok(Vec::new()),
                Some(_) => Err(court()),
                None => Err(inattendue("objet sans taille")),
            };
        }
        d = d.avec("range", format!("bytes={debut}-{}", fin - 1));
        let entier = |max| {
            let r = self.objet(Method::GET, nom, max).ok()?;
            (!r.trop_long).then_some(r.corps)
        };
        let garde = self.cache.as_ref();
        if let Some(octets) = garde.and_then(|c| c.plage(nom, debut, taille, entier)) {
            return Ok(octets);
        }
        let r = self.demander(&d, b"", taille)?.reponse;
        if r.statut == 416 {
            return Err(court());
        }
        let r = reussie(r)?;
        // Un serveur qui ne connaît pas les plages rend tout l'objet.
        let ici = r.entetes.get("content-range").map_or(debut == 0, |p| {
            p.to_str()
                .is_ok_and(|p| p.starts_with(&format!("bytes {debut}-")))
        });
        if r.trop_long || !ici {
            return Err(inattendue("pas la plage demandée"));
        }
        if r.corps.len() < taille {
            return Err(court());
        }
        Ok(r.corps)
    }

    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        if let Some(octets) = self.cache.as_ref().and_then(|c| c.lire(nom, max)) {
            return Ok(octets);
        }
        let r = self.objet(Method::GET, nom, max)?;
        if r.trop_long {
            return Err(ErrorKind::FileTooLarge.into());
        }
        if let Some(c) = &self.cache {
            c.poser(nom, &r.corps);
        }
        Ok(r.corps)
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        let prefixe = self.cle(dossier)? + "/";
        let mut liste = Vec::new();
        self.pages(&prefixe, false, &mut |page| {
            for objet in page.split("<Contents>").skip(1) {
                let cle = balise(objet, "Key").and_then(clair);
                let taille = balise(objet, "Size").and_then(|t| t.parse().ok());
                let (Some(cle), Some(taille)) = (cle, taille) else {
                    return Err(inattendue("liste illisible"));
                };
                // Le dépôt n'a que des noms simples : le reste n'est pas à lui.
                if let Some(nom) = cle.strip_prefix(&prefixe).filter(|n| nom_simple(n)) {
                    liste.push((nom.to_owned(), taille));
                }
            }
            Ok(())
        })?;
        if let Some(c) = &self.cache {
            c.lister(dossier, &liste);
        }
        Ok(liste)
    }

    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        let r = self.objet(Method::HEAD, nom, PETITE)?;
        let date = r.entetes.get("last-modified");
        date.and_then(|d| jiff::fmt::rfc2822::parse(d.to_str().ok()?).ok())
            .map(|d| d.timestamp().into())
            .ok_or_else(|| inattendue("objet sans date"))
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        if let Some(c) = &self.cache {
            c.oublier(nom);
        }
        self.objet(Method::DELETE, nom, PETITE).map(drop)
    }

    /// S3 ne sait pas renommer : une copie, faite par le stockage, puis un effacement.
    /// Coupé entre les deux, le fichier a deux noms, pas zéro ; recommencer finit.
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        let (source, cible) = (self.cle(de)?, self.cle(vers)?);
        if source == cible {
            // Copier puis effacer le perdrait.
            return self.objet(Method::HEAD, de, PETITE).map(drop);
        }
        let d = Demande::new(Method::PUT, cible).avec("x-amz-copy-source", self.chemin(&source));
        let r = reussie(self.demander(&d, b"", PETITE)?.reponse)?;
        if !copiee(&r) {
            return Err(inattendue("copie non confirmée"));
        }
        self.effacer(de)
    }
}

fn tirer<const N: usize>() -> io::Result<[u8; N]> {
    hasard().map_err(io::Error::other)
}

/// Vrai si `nom` ne peut pas sortir de son dossier.
fn nom_simple(nom: &str) -> bool {
    let simple = |c: &str| !matches!(c, "" | "." | "..") && !c.contains(char::is_control);
    nom.split('/').all(simple)
}

/// Écrit `texte` comme la signature l'exige : tout en `%XX`, sauf `-._~`, les lettres,
/// les chiffres et `aussi`.
fn encoder(texte: &str, aussi: &[u8]) -> String {
    let mut ecrit = String::with_capacity(texte.len());
    for b in texte.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || aussi.contains(&b) {
            ecrit.push(b.into());
        } else {
            ecrit += &format!("%{b:02X}");
        }
    }
    ecrit
}

/// Contenu de la première balise `nom`, tel qu'écrit. Ces réponses n'ont ni attribut sur
/// ces balises, ni `<` dans leurs valeurs.
fn balise<'t>(texte: &'t str, nom: &str) -> Option<&'t str> {
    let (_, reste) = texte.split_once(&format!("<{nom}>"))?;
    reste.split_once(&format!("</{nom}>")).map(|(v, _)| v)
}

/// Remplace les `&…;` du XML.
fn clair(texte: &str) -> Option<String> {
    let mut morceaux = texte.split('&');
    let mut lu = morceaux.next()?.to_owned();
    for m in morceaux {
        let (nom, reste) = m.split_once(';')?;
        lu.push(match nom {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let n = nom.strip_prefix('#')?;
                let n = match n.strip_prefix('x') {
                    Some(h) => u32::from_str_radix(h, 16),
                    None => n.parse(),
                };
                char::from_u32(n.ok()?)?
            }
        });
        lu += reste;
    }
    Some(lu)
}

fn texte(r: Reponse) -> io::Result<String> {
    if r.trop_long {
        return Err(inattendue("trop longue"));
    }
    String::from_utf8(r.corps).map_err(|_| inattendue("illisible"))
}

/// Vrai si le stockage confirme une copie. Il peut répondre 200 avant d'échouer.
fn copiee(r: &Reponse) -> bool {
    String::from_utf8_lossy(&r.corps).contains("<CopyObjectResult")
}

/// Code d'une erreur, s'il est présentable. Le reste ne sort pas d'ici : S3 y répète
/// l'identifiant de la clé et ce qui a été signé.
fn code(r: &Reponse) -> String {
    let texte = String::from_utf8_lossy(&r.corps);
    let code = balise(&texte, "Code").unwrap_or_default();
    let bon = code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric());
    if bon { code.to_owned() } else { String::new() }
}

/// Vrai si la même requête peut réussir plus tard. Jamais un refus.
fn passagere(d: &Demande, r: &Reponse) -> bool {
    match r.statut.as_u16() {
        408 | 429 | 500 | 502..=504 => true,
        400 => code(r) == "RequestTimeout",
        409 => matches!(&*code(r), "ConditionalRequestConflict" | "OperationAborted"),
        200 => d.entetes.iter().any(|(n, _)| *n == "x-amz-copy-source") && !copiee(r),
        _ => false,
    }
}

/// La réponse, ou l'erreur qu'elle dit.
fn reussie(r: Reponse) -> io::Result<Reponse> {
    if r.statut.is_success() {
        return Ok(r);
    }
    let (statut, code) = (r.statut.as_u16(), code(&r));
    let genre = match (statut, &*code) {
        // Seul l'objet manque. Un seau absent n'est pas un dépôt vide. Sans corps, à une
        // question sur un objet, on ne peut pas le savoir.
        (404, "NoSuchKey") => ErrorKind::NotFound,
        (404, "") if r.corps.is_empty() => ErrorKind::NotFound,
        (507, _) => ErrorKind::StorageFull,
        (_, c) if c.contains("QuotaExceeded") => ErrorKind::QuotaExceeded,
        (401 | 403, _) => ErrorKind::PermissionDenied,
        _ => ErrorKind::Other,
    };
    let aide = match &*code {
        "RequestTimeTooSkewed" => " : l'heure de cette machine est fausse",
        "NoSuchBucket" => " : ce seau n'existe pas",
        "SignatureDoesNotMatch" | "InvalidAccessKeyId" => " : clé d'accès refusée",
        "AuthorizationHeaderMalformed" | "PermanentRedirect" => " : région fausse",
        _ => "",
    };
    Err(io::Error::new(
        genre,
        format!("S3 : réponse {statut} {code}{aide}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_text_is_read_back() {
        assert_eq!(clair("a&amp;b&lt;&#233;&#xe9;").unwrap(), "a&b<éé");
        for faux in ["&", "&amp", "&autre;", "&#x110000;"] {
            assert_eq!(clair(faux), None, "{faux}");
        }
        assert_eq!(balise("<Key>a</Key><Key>b</Key>", "Key"), Some("a"));
        assert_eq!(balise("<Key/>", "Key"), None);
    }
}
