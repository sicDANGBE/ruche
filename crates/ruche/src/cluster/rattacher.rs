//! Rattacher une machine qui a déjà des services : ce qu'elle a, ce qui s'y
//! oppose, et son entrée dans l'état du cluster en une seule écriture.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use ruche_api::{Conflit, Rattachee, Sealer};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Kind, NamespaceSpec, Object, ObjectKey, PorteSpec, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_lien::{LienError, Machine};
use ruche_net::PortRange;
use ruche_state::{Annonce, Applied, Command, Forme, Placement, StateError, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;
use zeroize::{Zeroize, Zeroizing};

use super::remise::Credit;
use super::{APPEL, Cluster, RATTACHER, verrou};
use crate::alloc::Alloc;
use crate::keyring::Keyring;
use crate::remise::{PROXY, cle_confiee, cle_secret, compte};

/// Chez l'invitée : ses services sont peut-être déjà dans le cluster. Tant que
/// ce n'est pas tranché, son état ne change plus.
const PREPARE: &str = "rattachement";
/// Secrets montrés pendant un débogage, à changer : voir `ruche_api`.
const EXPOSE: &str = "expose/";
/// Délai avant de renvoyer le même inventaire, refusé.
const REPRISE: Duration = Duration::from_secs(10);
/// Le même, quand il faut que quelqu'un change quelque chose ; `ruche join`
/// n'attend pas.
const CONFLIT: Duration = Duration::from_secs(60);
/// Demandes d'affilée d'une même machine, puis une par minute.
const DEMANDES: f64 = 20.0;
/// Objets qu'une machine peut apporter.
const OBJETS: usize = 2000;
/// Un certificat et sa clé, bien au-delà d'une vraie chaîne.
const CLAIR_MAX: usize = 32 << 10;
/// Essais d'écriture quand l'état du cluster change en même temps.
const ESSAIS: usize = 5;

/// Ce qu'une machine apporte. Les secrets y sont en clair : il ne passe que par
/// le lien, vers le maître.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Inventaire {
    /// Ce qu'elle sait lire.
    pub annonce: Option<Annonce>,
    /// Namespaces, services, tâches, secrets, réglages, portes et envols.
    pub objets: Vec<Object>,
    /// Valeur de chaque secret, par clé d'objet.
    pub valeurs: BTreeMap<String, Vec<u8>>,
    /// Services et tâches arrêtés, et par qui.
    pub arretes: Vec<(NamespacePath, Name, String)>,
    /// Clé des volumes de chaque namespace.
    pub volumes: BTreeMap<String, Vec<u8>>,
    /// Certificats et compte de l'autorité, par étiquette.
    pub certificats: BTreeMap<String, Vec<u8>>,
    /// Ports de ses portes `tls`.
    pub ports: PortRange,
    /// Secrets montrés pendant un débogage et pas changés depuis.
    pub exposes: Vec<ObjectKey>,
}

impl std::fmt::Debug for Inventaire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Inventaire({} objets)", self.objets.len())
    }
}

impl Zeroize for Inventaire {
    fn zeroize(&mut self) {
        let valeurs = self.valeurs.values_mut();
        let toutes = valeurs.chain(self.volumes.values_mut());
        toutes
            .chain(self.certificats.values_mut())
            .for_each(Zeroize::zeroize);
    }
}

/// Réponse du maître à un inventaire. Une erreur veut dire : rien n'est écrit.
#[derive(Debug, Serialize, Deserialize)]
enum Reponse {
    /// Tout est dans l'état du cluster.
    Fait,
    /// Rien n'est écrit, et rien ne le sera. Ports déjà pris, s'il en faut
    /// d'autres.
    Conflits(Vec<Conflit>, Vec<u16>),
    /// Le maître ne sait pas si son écriture est passée.
    Incertain,
}

/// Où en est le rattachement de cette machine.
#[derive(Debug, Clone)]
pub(super) enum Issue {
    Fait(Rattachee),
    Conflits(Vec<Conflit>),
    Attente(String),
}

/// Dernier inventaire refusé.
#[derive(Debug)]
pub(super) struct Refusee {
    revision: u64,
    jusque: Instant,
    raison: String,
}

/// Marque d'une machine dont les services sont dans l'état.
fn marque(id: u64) -> String {
    format!("cluster/rattache/{id}")
}

/// Marque d'une machine qui a demandé à y entrer avec ses services.
fn demande(id: u64) -> String {
    format!("cluster/demande/{id}")
}

/// Vrai si les services de cette machine sont dans l'état.
pub(super) fn rattachee(etat: &Store, id: u64) -> bool {
    etat.blob(&marque(id)).is_some()
}

/// Coupe Ruche net à cette étape, dans les essais seulement.
pub(super) fn coupure(etape: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("RUCHE_TEST_COUPURE").is_ok_and(|e| e == etape) {
        std::process::abort();
    }
    #[cfg(not(debug_assertions))]
    let _ = etape;
}

fn conflit(quoi: String, remede: impl Into<String>) -> Conflit {
    Conflit {
        quoi,
        remede: remede.into(),
    }
}

/// Types d'objets qui suivent une machine. Les autres (personnes, droits,
/// socle) sont ceux du cluster.
const REPRIS: [Kind; 7] = [
    Kind::Namespace,
    Kind::Secret,
    Kind::Config,
    Kind::Service,
    Kind::Tache,
    Kind::Envol,
    Kind::Porte,
];

/// Objets d'une machine seule, dans l'ordre où ils s'écrivent, et noms de ce
/// qui ne la suit pas.
pub(super) fn trier(etat: &Store) -> (Vec<Object>, Vec<String>) {
    let repris = REPRIS.iter().flat_map(|k| etat.list(*k, None));
    let repris = repris.map(|v| v.value.clone()).collect();
    let autres = Kind::ALL.iter().filter(|k| !REPRIS.contains(k));
    let autres = autres.flat_map(|k| etat.list(*k, None));
    let mut laisses: Vec<String> = autres
        .map(|v| {
            let k = v.value.key();
            format!("{} {}", k.kind, k.name)
        })
        .collect();
    let facteurs = etat
        .blob_keys("mfa/")
        .filter(|k| etat.blob(k).is_some_and(|b| !b.is_empty()));
    laisses.extend(facteurs.map(|k| format!("second facteur de {}", &k["mfa/".len()..])));
    (repris, laisses)
}

/// Refuse un inventaire qu'une machine de cette version n'enverrait pas : rien
/// de ce qu'il nomme ne touche à ce qu'elle n'apporte pas.
fn verifier(inv: &Inventaire) -> Result<(), String> {
    let faux = |quoi: &str| Err(format!("inventaire refusé : {quoi}"));
    let cles: BTreeSet<ObjectKey> = inv.objets.iter().map(Object::key).collect();
    let apporte = |kind, namespace: &NamespacePath, name: &Name| {
        cles.contains(&ObjectKey {
            kind,
            namespace: namespace.clone(),
            name: name.clone(),
        })
    };
    if cles.len() != inv.objets.len() || cles.len() > OBJETS || inv.volumes.len() > OBJETS {
        return faux("trop d'objets, ou deux fois le même");
    }
    let secrets = cles.iter().filter(|k| k.kind == Kind::Secret);
    let secrets: BTreeSet<String> = secrets.map(ToString::to_string).collect();
    if !inv.valeurs.keys().eq(&secrets) {
        return faux("un secret sans sa valeur");
    }
    let programme = |ns: &_, nom: &_| {
        [Kind::Service, Kind::Tache]
            .iter()
            .any(|k| apporte(*k, ns, nom))
    };
    if !(inv.arretes.iter()).all(|(ns, nom, _)| programme(ns, nom)) {
        return faux("l'arrêt d'un service qu'elle n'apporte pas");
    }
    if !(inv.exposes.iter()).all(|k| k.kind == Kind::Secret && cles.contains(k)) {
        return faux("un secret qu'elle n'apporte pas");
    }
    if inv.volumes.values().any(|k| k.len() != 64) {
        return faux("clé de volume");
    }
    if inv.certificats.values().any(|c| c.len() > CLAIR_MAX) {
        return faux("certificat trop gros");
    }
    if inv.annonce.as_ref().is_none_or(|a| a.version.len() > 64) {
        return faux("version");
    }
    Ok(())
}

/// Tout ce qui empêche `de` d'apporter cet inventaire dans l'état `etat`.
///
/// Rien n'est à deviner d'une machine louée : elle ne peut ni changer un
/// réglage du cluster, ni se servir d'un secret qu'elle n'apporte pas.
///
/// `connus` : ports des portes `tls` du cluster.
fn conflits(etat: &Store, de: &Machine, inv: &Inventaire, connus: &PortRange) -> Vec<Conflit> {
    let mut out = Vec::new();
    let apportes: BTreeMap<ObjectKey, &Object> = inv.objets.iter().map(|o| (o.key(), o)).collect();
    let mut essai = etat.copie();
    for o in &inv.objets {
        essai.essayer(Command::Put(Box::new(chez(o, de))));
    }
    let regles = namespaces_differents(etat, &inv.objets);
    out.extend(regles.iter().map(|n| {
        conflit(
            format!("le namespace `{n}` n'est pas réglé de la même façon ici et dans le cluster"),
            "envoyez le même fichier aux deux, ou donnez un autre nom à l'un des deux",
        )
    }));
    out.extend(sorties_differentes(etat, &apportes));
    let portes: Vec<PorteSpec> = (etat.list(Kind::Porte, None).into_iter())
        .filter_map(|v| match &v.value {
            Object::Porte(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    for o in &inv.objets {
        let cle = &o.key();
        if !REPRIS.contains(&cle.kind) {
            out.push(conflit(
                format!("objet inattendu : {cle}"),
                "mettez Ruche à jour",
            ));
            continue;
        }
        // Dits plus haut, une fois par namespace.
        if matches!(cle.kind, Kind::Namespace | Kind::Envol) {
            continue;
        }
        let quoi = format!("`{}` de `{}`", cle.name, cle.namespace);
        if etat.get(cle).is_some() {
            out.push(conflit(
                format!("{} {quoi} existe déjà dans le cluster", article(cle.kind)),
                format!(
                    "renommez-en un, ou supprimez celui dont vous ne voulez plus : `ruche delete {} {} -n {}`",
                    cle.kind, cle.name, cle.namespace
                ),
            ));
            continue;
        }
        if let Some(s) = o.programme() {
            // Un autre type : le même est dit plus haut.
            if let Some(autre) = etat.cle_programme(&cle.namespace, &cle.name) {
                out.push(conflit(
                    format!(
                        "{} {quoi} s'appelle déjà comme {} du cluster",
                        article(cle.kind),
                        article(autre.kind)
                    ),
                    "renommez l'un des deux : un service et une tâche ne portent pas le même nom",
                ));
                continue;
            }
            let absent = |c: &ObjectKey| !apportes.contains_key(c) && etat.get(c).is_some();
            if let Some(c) = lus(s).into_iter().find(absent) {
                out.push(conflit(
                    format!(
                        "{} {quoi} se sert d'un objet du cluster : {} `{}`",
                        article(cle.kind),
                        article(c.kind),
                        c.name
                    ),
                    "déclarez cet objet ici sous un autre nom, ou retirez-le de ce qui s'en sert",
                ));
            }
            // Oubliée après son service : elle enverrait ses visiteurs, et la
            // clé de son certificat, à celui qui arrive.
            let visee = portes
                .iter()
                .find(|p| p.namespace == s.namespace && p.target.service == s.name);
            if let Some(p) = visee {
                out.push(conflit(
                    format!("la porte `{}` du cluster mènerait au service {quoi}", p.name),
                    format!(
                        "supprimez-la là-bas, `ruche delete porte {} -n {}`, ou renommez le service",
                        p.name, p.namespace
                    ),
                ));
            }
        }
        if matches!(cle.kind, Kind::Secret | Kind::Config) {
            let mut lecteurs = etat.programmes(Some(&cle.namespace));
            if let Some(s) = lecteurs.find(|s| lus(s).contains(cle)) {
                let lecteur = etat.cle_programme(&s.namespace, &s.name);
                out.push(conflit(
                    format!(
                        "{} `{}` du cluster se servirait de ce qui arrive : {} {quoi}",
                        article(lecteur.map_or(Kind::Service, |k| k.kind)),
                        s.name,
                        article(cle.kind)
                    ),
                    "donnez-lui un autre nom ici",
                ));
            }
        }
        if let Object::Porte(p) = o {
            let service = ObjectKey {
                kind: Kind::Service,
                namespace: p.namespace.clone(),
                name: p.target.service.clone(),
            };
            if !apportes.contains_key(&service) {
                out.push(conflit(
                    format!(
                        "la porte {quoi} mène au service `{}`, qui n'est pas sur cette machine",
                        p.target.service
                    ),
                    format!(
                        "supprimez-la ici : `ruche delete porte {} -n {}`",
                        cle.name, cle.namespace
                    ),
                ));
                continue;
            }
            let hote = p.listen.host();
            if let Some(la) = portes
                .iter()
                .find(|x| x.listen.host().eq_ignore_ascii_case(hote))
            {
                out.push(conflit(
                    format!(
                        "la porte {quoi} et la porte `{}` de `{}`, dans le cluster, ont le même nom de site : {hote}",
                        la.name, la.namespace
                    ),
                    "supprimez l'une des deux, ou prenez un autre nom : une seule machine peut répondre à un nom",
                ));
                continue;
            }
        }
        for d in crate::routes::check(&essai, o) {
            out.push(conflit(
                format!("{} {quoi} : {}", article(cle.kind), d.message),
                d.help.unwrap_or_default(),
            ));
        }
        if let (Object::Porte(_), Some(port)) = (o, inv.ports.port(cle))
            && !connus.clone().fixer(cle, port)
        {
            out.push(conflit(
                format!("la porte {quoi} a le port {port}, qui n'est pas libre dans le cluster"),
                "supprimez-la ici et déclarez-la sous un autre nom : elle recevra un port libre des deux côtés",
            ));
        }
    }
    out
}

/// Secrets et réglages dont se sert ce service ou cette tâche.
fn lus(s: &ServiceSpec) -> Vec<ObjectKey> {
    let cle = |kind, n: &Name| ObjectKey {
        kind,
        namespace: s.namespace.clone(),
        name: n.clone(),
    };
    let secrets = s.secrets().map(|n| cle(Kind::Secret, n));
    secrets
        .chain(s.config_names().map(|n| cle(Kind::Config, n)))
        .collect()
}

/// Le même objet, sur la machine qui l'apporte.
fn chez(o: &Object, de: &Machine) -> Object {
    let mut o = o.clone();
    if let Some(s) = o.programme_mut() {
        s.node = Some(de.nom.clone());
    }
    o
}

fn article(k: Kind) -> &'static str {
    match k {
        Kind::Service => "le service",
        Kind::Tache => "la tâche",
        Kind::Secret => "le secret",
        Kind::Config => "la config",
        Kind::Porte => "la porte",
        Kind::Envol => "l'envol",
        _ => "l'objet",
    }
}

/// Vrai si cet état a autre chose que des namespaces dans `ns` ou plus bas ;
/// `None` : partout.
pub(super) fn sert(etat: &Store, ns: Option<&NamespacePath>) -> bool {
    let dedans = REPRIS.iter().filter(|k| **k != Kind::Namespace);
    dedans.into_iter().any(|k| !etat.list(*k, ns).is_empty())
}

/// Namespaces dont les réglages ne sont pas les mêmes des deux côtés, alors
/// qu'ils y servent.
fn namespaces_differents(etat: &Store, objets: &[Object]) -> BTreeSet<NamespacePath> {
    let siens: BTreeMap<&NamespacePath, &NamespaceSpec> = objets
        .iter()
        .filter_map(|o| match o {
            Object::Namespace(n) => Some((&n.path, n)),
            _ => None,
        })
        .collect();
    let mut out = BTreeSet::new();
    for (path, n) in &siens {
        let la = etat.chain(path).into_iter().find(|x| x.path == **path);
        let pareil = match &la {
            Some(la) => la == *n,
            // Des services du cluster en dépendraient tout à coup.
            None => !sert(etat, Some(path)),
        };
        if !pareil {
            out.insert((*path).clone());
        }
    }
    for o in objets.iter().filter(|o| !matches!(o, Object::Namespace(_))) {
        let chaine = etat.chain(&o.key().namespace);
        let inconnus = chaine.into_iter().filter(|n| !siens.contains_key(&n.path));
        out.extend(inconnus.map(|n| n.path));
    }
    out
}

/// Un envol vaut pour tout un namespace : il doit être le même des deux côtés
/// si les deux y ont quelque chose.
fn sorties_differentes(etat: &Store, apportes: &BTreeMap<ObjectKey, &Object>) -> Vec<Conflit> {
    let ici = |ns: &NamespacePath| {
        let mut cles = apportes.keys().filter(|k| k.kind != Kind::Namespace);
        cles.any(|k| k.namespace.is_within(ns))
    };
    let siens = apportes.iter().filter(|(k, _)| k.kind == Kind::Envol);
    let siens = siens.filter(|(k, o)| {
        sert(etat, Some(&k.namespace)) && etat.get(k).is_none_or(|v| v.value != ***o)
    });
    let mut cles: BTreeSet<ObjectKey> = siens.map(|(k, _)| k.clone()).collect();
    let leurs = etat
        .list(Kind::Envol, None)
        .into_iter()
        .map(|v| v.value.key());
    cles.extend(leurs.filter(|k| ici(&k.namespace) && !apportes.contains_key(k)));
    cles.into_iter()
        .map(|k| {
            conflit(
                format!(
                    "`envol {}` de `{}` n'est pas le même ici et dans le cluster",
                    k.name, k.namespace
                ),
                "envoyez le même fichier aux deux machines, ou prenez un autre namespace",
            )
        })
        .collect()
}

impl Cluster {
    /// Chez l'invitée : confie ses services au cluster, avant de prendre une
    /// copie de son état. Une erreur dit pourquoi ce n'est pas fait ; le maître
    /// recommencera.
    pub(super) async fn apporter(&self, de: &Machine, deja: bool) -> Result<Rattachee, String> {
        let bilan = self.bilan();
        if deja || !self.a_des_services() {
            return Ok(bilan);
        }
        let r = self.envoyer(de).await.map(|()| bilan);
        if let Err(e) = &r
            && !matches!(&*verrou(&self.issue), Some(Issue::Conflits(_)))
        {
            *verrou(&self.issue) = Some(Issue::Attente(e.clone()));
        }
        r
    }

    /// Ce qui suivra cette machine, et ce qui ne la suivra pas.
    fn bilan(&self) -> Rattachee {
        let (objets, mut laisses) = trier(&self.state.read());
        let service = |o: &Object| match o {
            Object::Service(s) => Some(format!("{}/{}", s.namespace, s.name)),
            Object::Tache(t) => {
                let s = &t.programme;
                Some(format!("{}/{} (tâche)", s.namespace, s.name))
            }
            _ => None,
        };
        let namespaces = objets.iter().filter(|o| o.key().kind == Kind::Namespace);
        let noms: Vec<String> = namespaces
            .map(|o| format!("namespace {}", o.key().name))
            .collect();
        if !self.a_des_services() {
            // Sans services, ses namespaces ne la suivent pas.
            laisses.splice(0..0, noms);
        }
        Rattachee {
            services: objets.iter().filter_map(service).collect(),
            laisses,
            ancien: self.state.ancien().display().to_string(),
        }
    }

    /// Vrai si elle n'a rien, ni à reprendre ni à laisser.
    pub(super) fn vierge(&self) -> bool {
        !self.a_des_services() && self.bilan().laisses.is_empty()
    }

    async fn envoyer(&self, de: &Machine) -> Result<(), String> {
        let coffre = self.coffre.get().ok_or("démarrage en cours")?;
        let incertain = self.prepare().map_err(|e| e.to_string())?;
        if coffre.is_locked() {
            return Err(match incertain {
                true => {
                    "coupée pendant qu'elle confiait ses services au cluster : déverrouillez-la \
                     (`ruche unlock`, avec ses propres parts) pour finir"
                }
                false => {
                    "elle a des services ou des données : déverrouillez-la (`ruche unlock`, avec ses propres \
                     parts) pour qu'ils rejoignent le cluster"
                }
            }
            .into());
        }
        let revision = self.state.read().revision();
        if let Some(r) = &*verrou(&self.refusee)
            && r.revision == revision
            && Instant::now() < r.jusque
        {
            return Err(r.raison.clone());
        }
        // Ce qu'elle envoie ne doit plus changer ici.
        self.state.geler(true).await;
        let fait = self.proposer(de, coffre).await;
        let mut attente = REPRISE;
        let mut pris = Vec::new();
        let (raison, tranche) = match fait {
            Ok(Reponse::Fait) => {
                coupure("reponse");
                *verrou(&self.refusee) = None;
                return Ok(());
            }
            Ok(Reponse::Conflits(c, ports)) => {
                (attente, pris) = (CONFLIT, ports);
                let raison = raison(&c);
                *verrou(&self.issue) = Some(Issue::Conflits(c));
                (raison, true)
            }
            Ok(Reponse::Incertain) => ("le cluster n'a pas confirmé, nouvel essai".into(), false),
            // L'appel a pu aboutir.
            Err((e, false)) => (e, false),
            // Rien n'est parti cette fois ; la fois d'avant, on ne sait pas.
            Err((e, true)) => (e, !incertain),
        };
        if tranche {
            self.degeler().await.map_err(|e| e.to_string())?;
        }
        if !pris.is_empty() {
            let evites = Command::PutBlob {
                key: crate::routes::EVITES.into(),
                value: serde_json::to_vec(&pris).unwrap_or_default(),
            };
            self.state.write(evites).await.map_err(|e| e.to_string())?;
        }
        *verrou(&self.refusee) = Some(Refusee {
            revision,
            jusque: Instant::now() + attente,
            raison: raison.clone(),
        });
        Err(raison)
    }

    /// Envoie l'inventaire. L'erreur dit aussi si le maître n'a rien pu écrire.
    async fn proposer(&self, de: &Machine, coffre: &Keyring) -> Result<Reponse, (String, bool)> {
        let sans_effet = |e: String| (e, true);
        let corps = {
            let inv = Zeroizing::new(self.inventaire(coffre).map_err(sans_effet)?);
            let corps = serde_json::to_vec(&*inv).map_err(|e| (e.to_string(), true))?;
            Zeroizing::new(corps)
        };
        let marche = verrou(&self.marche).clone();
        let marche = marche.ok_or_else(|| sans_effet("lien arrêté".into()))?;
        let ecrit = self.local.ecrire(PREPARE, b"prepare");
        ecrit.map_err(|e| (e.to_string(), true))?;
        coupure("prepare");
        let r = marche
            .lien
            .appeler(de.id, RATTACHER, corps.to_vec(), APPEL * 2)
            .await;
        match r {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| (e.to_string(), false)),
            Err(e @ LienError::SansReponse) => Err((e.to_string(), false)),
            Err(LienError::Refus(e)) if e.starts_with("demande inconnue") => Err((
                format!(
                    "{} est trop ancien pour prendre ses services : mettez-le d'abord à jour",
                    de.nom
                ),
                true,
            )),
            Err(e) => Err((format!("{} ne prend pas ses services : {e}", de.nom), true)),
        }
    }

    /// Vrai si ses services sont peut-être déjà dans le cluster.
    fn prepare(&self) -> std::io::Result<bool> {
        Ok(self.local.lire(PREPARE)?.is_some_and(|b| !b.is_empty()))
    }

    /// Son état change à nouveau : il est seul à compter, ou ne compte plus.
    pub(super) async fn degeler(&self) -> std::io::Result<()> {
        if self.prepare()? {
            self.local.ecrire(PREPARE, b"")?;
        }
        self.state.geler(false).await;
        Ok(())
    }

    /// Sa copie est prise, mais encore vide : jusqu'à ce qu'elle soit entière,
    /// son état d'avant sert encore si elle redémarre.
    pub(super) async fn copie_prise(&self) -> std::io::Result<()> {
        if self.prepare()? {
            self.local.ecrire(PREPARE, b"copie")?;
        }
        self.state.geler(false).await;
        Ok(())
    }

    /// Au démarrage : reprend un rattachement coupé.
    pub(super) async fn retrouver(&self) -> Result<(), String> {
        let texte = |e: std::io::Error| e.to_string();
        if !self.prepare().map_err(texte)? {
            return Ok(());
        }
        let v = self.state.vue().map_err(|e| e.to_string())?;
        // Coupée avant d'avoir reçu l'état du cluster, sans maître pour le lui
        // donner : ses services repartent de l'ancien. Une votante l'a reçu, et
        // ne doit pas oublier ses votes.
        let vide = self.state.partielle() && !v.votants.contains(&v.id);
        if v.forme != Forme::Seule && !vide {
            return self.degeler().await.map_err(texte);
        }
        if v.forme != Forme::Seule
            && !(self.state.revenir_seule().await).map_err(|e| e.to_string())?
        {
            return self.degeler().await.map_err(texte);
        }
        self.state.geler(true).await;
        Ok(())
    }

    /// Une fois sa copie entière, plus rien n'est à reprendre.
    pub(super) async fn copie_entiere(&self) -> Result<(), String> {
        let texte = |e: std::io::Error| e.to_string();
        match self.state.partielle() || !self.prepare().map_err(texte)? {
            true => Ok(()),
            false => self.degeler().await.map_err(texte),
        }
    }

    /// Ce que cette machine apporte, secrets en clair.
    fn inventaire(&self, coffre: &Keyring) -> Result<Inventaire, String> {
        let verrouille = |_| "elle s'est verrouillée : `ruche unlock`".to_owned();
        let mut inv = Inventaire {
            annonce: Some(Annonce::ici()),
            volumes: coffre.cles_de_volumes().map_err(verrouille)?,
            ports: Alloc::load(&self.local).map_err(|e| e.to_string())?.ports,
            ..Inventaire::default()
        };
        let mut labels = Vec::new();
        {
            let etat = self.state.read();
            inv.objets = trier(&etat).0;
            for o in &inv.objets {
                let cle = o.key();
                if let Some(s) = o.programme()
                    && let Some(par) = etat.stopped(&s.namespace, &s.name)
                {
                    let arret = (s.namespace.clone(), s.name.clone(), par.to_owned());
                    inv.arretes.push(arret);
                }
                let revision = etat.get(&cle).map(|v| v.revision.to_string());
                let expose = format!("{EXPOSE}{}/{}", cle.namespace, cle.name);
                if cle.kind == Kind::Secret
                    && etat.blob(&expose) == revision.as_deref().map(str::as_bytes)
                {
                    inv.exposes.push(cle);
                }
            }
            let hotes = crate::edge::hosts(&etat, &Placement::Seule);
            labels.extend(hotes.keys().map(|h| ruche_proxy::acme::cert_key(h)));
            labels.push(ruche_proxy::acme::ACCOUNT_KEY.to_owned());
        }
        for o in &inv.objets {
            let cle = o.key();
            if cle.kind == Kind::Secret {
                let v = coffre.lire_secret(&cle.namespace, &cle.name);
                let v = v.map_err(|_| format!("secret illisible : {cle}"))?;
                inv.valeurs.insert(cle.to_string(), v.to_vec());
            }
        }
        for label in labels {
            if let Some(v) = coffre.ouvrir_proxy(&label) {
                inv.certificats.insert(label, v.to_vec());
            }
        }
        Ok(inv)
    }

    /// Chez le maître : prend les services d'une machine inscrite qui n'a pas
    /// encore sa copie de l'état. Tout est écrit d'un seul geste, ou rien.
    pub(super) async fn rattacher(&self, de: &Machine, corps: Vec<u8>) -> Result<Vec<u8>, String> {
        let corps = Zeroizing::new(corps);
        let inv: Inventaire = serde_json::from_slice(&corps).map_err(|e| e.to_string())?;
        let inv = Zeroizing::new(inv);
        verifier(&inv)?;
        let r = self.adjoindre(de, &inv).await?;
        serde_json::to_vec(&r).map_err(|e| e.to_string())
    }

    async fn adjoindre(&self, de: &Machine, inv: &Inventaire) -> Result<Reponse, String> {
        let coffre = self.coffre.get().ok_or("démarrage en cours")?;
        let _tour = self.tour.lock().await;
        self.aligner_maitre().await.map_err(|e| e.message)?;
        let r = self.registre.lire().filter(|r| !r.attend());
        let r = r.ok_or("pas de cluster ici")?;
        self.menee_ici(&r).map_err(|e| e.message)?;
        if !self.copie() {
            return Err("cluster en cours de création".into());
        }
        let nom = &de.nom;
        if r.numero(de.id).is_none_or(|m| m.cle != de.cle) {
            return Err(format!("{nom} n'est pas inscrite"));
        }
        let annonce = inv.annonce.as_ref().ok_or("version inconnue")?;
        let v = self.state.vue().map_err(|e| e.to_string())?;
        {
            // Une machine qui a sa place ne donne plus d'ordres.
            let etat = self.state.read();
            if rattachee(&etat, de.id) {
                return Ok(Reponse::Fait);
            }
            let connue = Annonce::toutes(&etat).remove(&de.id).flatten().is_some();
            let demandee = etat.blob(&demande(de.id)).is_some();
            let placee = v.votants.contains(&de.id) || v.copies.contains(&de.id);
            if placee || connue && !demandee {
                return Err(format!("{nom} a déjà sa place dans le cluster"));
            }
        }
        if coffre.is_locked() {
            return Err("cette machine est verrouillée, lancez-y `ruche unlock`".into());
        }
        let libre = {
            let mut demandes = verrou(&self.demandes);
            let credit = demandes.entry(de.id);
            credit.or_insert_with(|| Credit::de(DEMANDES)).prendre()
        };
        if !libre {
            return Err("trop de demandes, nouvel essai dans une minute".into());
        }
        // Une fois passée, tout ce qui a été écrit avant se lit ici.
        let Command::PutBlob { key, value } = annonce.ecriture(de.id) else {
            return Err("annonce illisible".into());
        };
        let entree = Command::PutBlobs(vec![(key, value), (demande(de.id), b"oui".to_vec())]);
        self.state.write(entree).await.map_err(|e| e.to_string())?;
        let mut trace = false;
        for _ in 0..ESSAIS {
            let (revision, connus) = {
                let etat = self.state.read();
                if rattachee(&etat, de.id) {
                    return Ok(Reponse::Fait);
                }
                let connus = match crate::routes::ports_communs(&etat) {
                    Some(p) => p,
                    None => Alloc::load(&self.local).map_err(|e| e.to_string())?.ports,
                };
                let c = conflits(&etat, de, inv, &connus);
                if !c.is_empty() {
                    let port = |o: &Object| {
                        let cle = o.key();
                        let p = inv.ports.port(&cle)?;
                        Some(!connus.clone().fixer(&cle, p))
                    };
                    let pris = match inv.objets.iter().filter_map(port).any(|refuse| refuse) {
                        true => connus.assigned_ports(),
                        false => Vec::new(),
                    };
                    return Ok(Reponse::Conflits(c, pris));
                }
                (etat.revision(), connus)
            };
            let essai = Command::Lot {
                attendu: revision,
                objets: inv.objets.iter().map(|o| chez(o, de)).collect(),
                retires: Vec::new(),
                blobs: Vec::new(),
            };
            match self.state.admet(&essai) {
                Err(StateError::TropTot(t)) => {
                    return Err(format!(
                        "à relier ou à mettre à jour d'abord, pour lire ces services : {} ; \
                         ou à retirer : `ruche node evict <nom>`",
                        t.machines.join(", ")
                    ));
                }
                r => r.map_err(|e| e.to_string())?,
            }
            let lot = self.lot(coffre, de, inv, revision, connus).await?;
            if !trace {
                self.inscrire_rattachement(de, inv).await?;
                trace = true;
            }
            match self.state.write(lot).await {
                Ok(Applied::Lot { .. }) => {
                    coupure("ecrit");
                    ruche_journal::info!("{nom} rejoint le cluster avec ses services");
                    return Ok(Reponse::Fait);
                }
                Ok(Applied::Perime { .. }) => {}
                Err(
                    e @ (StateError::TropTot(_) | StateError::Temoin | StateError::SansMajorite),
                ) => return Err(e.to_string()),
                Ok(_) | Err(_) => return Ok(Reponse::Incertain),
            }
        }
        Err("l'état du cluster change sans cesse, nouvel essai".into())
    }

    async fn inscrire_rattachement(&self, de: &Machine, inv: &Inventaire) -> Result<(), String> {
        let noms: Vec<String> = inv.objets.iter().map(|o| o.key().to_string()).collect();
        let entree = AuditEntry {
            at: SystemTime::now(),
            actor: format!("noeud:{}", de.nom),
            action: "node-rattacher".into(),
            target: format!("noeud/{}", de.nom),
            outcome: Outcome::Ok,
            details: Some(json!({ "noms": noms })),
        };
        let r = self.audit.commit(entree).await;
        r.map(drop).map_err(|e| e.to_string())
    }

    /// Tout ce qu'apporte `de`, en une seule écriture.
    async fn lot(
        &self,
        coffre: &Keyring,
        de: &Machine,
        inv: &Inventaire,
        attendu: u64,
        mut ports: PortRange,
    ) -> Result<Command, String> {
        let verrouille = |_| "cette machine s'est verrouillée".to_owned();
        let mut objets = Vec::new();
        for o in &inv.objets {
            // Le même des deux côtés : il reste à sa révision.
            if self.state.read().get(&o.key()).is_some() {
                continue;
            }
            let mut o = chez(o, de);
            if let Object::Secret(s) = &mut o {
                let cle = cle_secret(&s.namespace, &s.name);
                let clair = inv.valeurs.get(&cle.to_string());
                let clair = clair.ok_or_else(|| format!("sans sa valeur : {cle}"))?;
                coffre
                    .ensure_ns_key(&s.namespace)
                    .await
                    .map_err(verrouille)?;
                s.source = coffre.seal(&cle, clair).map_err(verrouille)?;
            }
            if let (Object::Porte(_), Some(port)) = (&o, inv.ports.port(&o.key())) {
                ports.fixer(&o.key(), port);
            }
            objets.push(o);
        }
        let mut blobs = vec![(marque(de.id), Vec::new())];
        for (ns, nom, par) in &inv.arretes {
            if let Command::PutBlob { key, value } = Command::stop(ns, nom, par) {
                blobs.push((key, value));
            }
        }
        for (ns, cle) in &inv.volumes {
            let ns: NamespacePath = ns.parse().map_err(|_| format!("namespace `{ns}`"))?;
            let label = cle_confiee(de.id, &ns);
            let scelle = coffre.sceller(&label, cle)?;
            blobs.push((label, scelle));
        }
        for cle in &inv.exposes {
            let expose = format!("{EXPOSE}{}/{}", cle.namespace, cle.name);
            blobs.push((expose, (attendu + 1).to_string().into_bytes()));
        }
        let (ici, sien) = {
            let etat = self.state.read();
            let sien = match self.state.placement(&etat) {
                Placement::Cluster { registre, .. } => compte(&Placement::Cluster {
                    moi: de.id,
                    registre,
                }),
                _ => return Err("copie de l'état en cours".into()),
            };
            let mut essai = etat.copie();
            essai.essayer(Command::Lot {
                attendu,
                objets: objets.clone(),
                retires: Vec::new(),
                blobs: Vec::new(),
            });
            let registre = self.registre.lire().ok_or("pas de cluster ici")?;
            let place = Placement::Cluster {
                moi: de.id,
                registre,
            };
            (crate::edge::hosts(&essai, &place), sien)
        };
        for label in ici.keys().map(|h| ruche_proxy::acme::cert_key(h)) {
            let cle = format!("{PROXY}{label}");
            match inv.certificats.get(&label) {
                Some(clair) => blobs.push((cle, coffre.sceller(&label, clair)?)),
                // Celui d'un ancien site du cluster : sa clé ne la regarde pas.
                None if self.state.read().blob(&cle).is_some() => blobs.push((cle, Vec::new())),
                None => {}
            }
        }
        let cle = format!("{PROXY}{sien}");
        if let Some(clair) = inv.certificats.get(ruche_proxy::acme::ACCOUNT_KEY)
            && self.state.read().blob(&cle).is_none()
        {
            blobs.push((cle, coffre.sceller(&sien, clair)?));
        }
        if !ports.assigned_ports().is_empty() {
            let texte = serde_json::to_vec(&ports).map_err(|e| e.to_string())?;
            blobs.push((crate::routes::PORTS.into(), texte));
        }
        Ok(Command::Lot {
            attendu,
            objets,
            retires: Vec::new(),
            blobs,
        })
    }

    /// Un rattachement refusé puis abandonné (services supprimés) : la machine a
    /// pris sa place sans rien apporter, et n'apportera plus rien.
    pub(super) fn sans_suite(&self, id: u64) {
        let ouverte = {
            let etat = self.state.read();
            etat.blob(&demande(id)).is_some() && !rattachee(&etat, id)
        };
        if ouverte {
            let state = self.state.clone();
            tokio::spawn(async move {
                let marquee = Command::PutBlob {
                    key: marque(id),
                    value: Vec::new(),
                };
                if let Err(e) = state.write(marquee).await {
                    ruche_journal::detail!("machine {id} : {e}");
                }
            });
        }
    }
}

/// Les conflits en une ligne, pour `ruche node`.
fn raison(c: &[Conflit]) -> String {
    let quoi: Vec<&str> = c.iter().map(|c| &*c.quoi).collect();
    format!(
        "ses services restent chez elle : {} ; remèdes : `ruche join` sur elle, avec la même carte",
        quoi.join(" ; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::{Bus, Registre};

    fn objet(t: &str) -> Object {
        let t = format!("api = \"ruche/v1\"\n{t}");
        let o = ruche_config::load(std::path::Path::new("t.toml"), &t);
        o.unwrap().object
    }

    fn ns(nom: &str, fin: &str) -> Object {
        objet(&format!(
            "kind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\ndomaines = [\"example.org\"]\n{fin}[images]\nniveau = \"compat\"\n"
        ))
    }

    fn service(ns: &str, nom: &str, fin: &str) -> Object {
        objet(&format!(
            "kind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nports = [80]\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        ))
    }

    fn porte(ns: &str, nom: &str, hote: &str) -> Object {
        objet(&format!(
            "kind = \"porte\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[ecoute]\ntype = \"https\"\nhote = \"{hote}\"\nchemin = \"/\"\n[vers]\nservice = \"{nom}\"\nport = 80\n"
        ))
    }

    fn secret(ns: &str, nom: &str) -> Object {
        objet(&format!(
            "kind = \"secret\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nvaleur = \"a\"\n"
        ))
    }

    fn envol(ns: &str, nom: &str, vers: &str) -> Object {
        objet(&format!(
            "kind = \"envol\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[vers]\ndomaines = [\"{vers}\"]\nports = [443]\n"
        ))
    }

    /// État du cluster avec ces objets, et la machine qui arrive.
    fn cluster(objets: &[Object]) -> (Store, Machine) {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let pc = r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        let mut s = Store::new(Bus::new(16));
        s.apply(r.ecriture());
        for o in objets {
            s.apply(Command::Put(Box::new(o.clone())));
        }
        (s, r.numero(pc).unwrap().clone())
    }

    fn connus(etat: &Store) -> PortRange {
        crate::routes::ports_communs(etat).unwrap_or_default()
    }

    fn vus(la: &[Object], ici: &[Object]) -> Vec<Conflit> {
        let (etat, pc) = cluster(la);
        let inv = Inventaire {
            objets: ici.to_vec(),
            ..Inventaire::default()
        };
        conflits(&etat, &pc, &inv, &connus(&etat))
    }

    fn un(la: &[Object], ici: &[Object], quoi: &str, remede: &str) {
        let c = vus(la, ici);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains(quoi), "{c:#?}");
        assert!(c[0].remede.contains(remede), "{c:#?}");
    }

    #[test]
    fn same_service_twice() {
        let maison = ns("maison", "");
        let web = service("maison", "web", "");
        un(
            &[maison.clone(), web.clone()],
            &[maison, web],
            "le service `web` de `maison` existe déjà dans le cluster",
            "ruche delete service web -n maison",
        );
    }

    #[test]
    fn same_host_on_two_machines() {
        un(
            &[
                ns("maison", ""),
                service("maison", "web", ""),
                porte("maison", "web", "a.example.org"),
            ],
            &[
                ns("jardin", ""),
                service("jardin", "site", ""),
                porte("jardin", "site", "a.example.org"),
            ],
            "la porte `web` de `maison`, dans le cluster, ont le même nom de site",
            "prenez un autre nom",
        );
    }

    #[test]
    fn a_namespace_set_differently() {
        let web = service("maison", "web", "");
        un(
            &[ns("maison", ""), web],
            &[
                ns("maison", "ports_tcp = 3\n"),
                service("maison", "autre", ""),
            ],
            "`maison` n'est pas réglé de la même façon",
            "même fichier",
        );
    }

    /// Une sortie permise d'un côté vaudrait pour les services de l'autre.
    #[test]
    fn a_namespace_with_other_exits() {
        let maison = ns("maison", "");
        let (a, b) = (service("maison", "a", ""), service("maison", "b", ""));
        let sortie = envol("maison", "maj", "x.example");
        for (la, ici) in [
            (
                vec![maison.clone(), a.clone()],
                vec![maison.clone(), b.clone(), sortie.clone()],
            ),
            (
                vec![maison.clone(), a.clone(), sortie.clone()],
                vec![maison.clone(), b.clone()],
            ),
        ] {
            un(&la, &ici, "`envol maj` de `maison`", "aux deux machines");
        }
        assert_eq!(
            vus(&[maison.clone(), a, sortie.clone()], &[maison, b, sortie]),
            []
        );
    }

    #[test]
    fn a_door_the_cluster_rules_refuse() {
        let mut site = porte("jardin", "site", "b.example.org");
        let Object::Porte(p) = &mut site else {
            unreachable!()
        };
        let ruche_config::Listen::Https { http, .. } = &mut p.listen else {
            unreachable!()
        };
        // Permis chez elle par sa propre `policy`.
        *http = ruche_config::HttpMode::Clear;
        let c = vus(
            &[],
            &[ns("jardin", ""), service("jardin", "site", ""), site],
        );
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(
            c[0].quoi.starts_with("la porte `site` de `jardin` : "),
            "{c:#?}"
        );
    }

    /// Le port donné à chaque porte `tls` ne change pas.
    #[test]
    fn a_door_keeps_its_port_or_conflicts() {
        let porte = |ns: &str| {
            objet(&format!(
                "kind = \"porte\"\nname = \"bdd\"\nnamespace = \"{ns}\"\n[ecoute]\ntype = \"tls\"\nhote = \"{ns}.example.org\"\nsources = [\"10.0.0.0/8\"]\n[vers]\nservice = \"bdd\"\nport = 80\n"
            ))
        };
        let tout = |n: &str| [ns(n, "ports_tcp = 1\n"), service(n, "bdd", ""), porte(n)];
        let (mut etat, pc) = cluster(&tout("maison"));
        let mut ports = PortRange::default();
        ports.allocate(&porte("maison").key(), &[]).unwrap();
        etat.essayer(Command::PutBlob {
            key: crate::routes::PORTS.into(),
            value: serde_json::to_vec(&ports).unwrap(),
        });
        let mut siens = PortRange::default();
        siens.allocate(&porte("jardin").key(), &[]).unwrap();
        let mut inv = Inventaire {
            objets: tout("jardin").to_vec(),
            ports: siens,
            ..Inventaire::default()
        };
        let c = conflits(&etat, &pc, &inv, &connus(&etat));
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains("port 30010"), "{c:#?}");
        // Un port libre lui reste.
        inv.ports = PortRange::default();
        assert!(inv.ports.fixer(&porte("jardin").key(), 30020));
        assert_eq!(conflits(&etat, &pc, &inv, &connus(&etat)), []);
    }

    /// Ses services tournent déjà : l'équipe dépasse, et n'ajoute plus rien.
    #[test]
    fn a_machine_enters_with_more_than_the_quota() {
        let maison = ns("maison", "[quota]\nmemory = \"64Mi\"\n");
        let (a, b) = (service("maison", "a", ""), service("maison", "b", ""));
        assert_eq!(vus(&[maison.clone(), a], &[maison, b]), []);
    }

    /// Une machine louée obtiendrait sinon les secrets des autres.
    #[test]
    fn a_machine_only_uses_secrets_it_brings() {
        let env = "[env]\nMDP = { secret = \"mdp\" }\n";
        let maison = ns("maison", "");
        let voleur = service("maison", "voleur", env);
        un(
            &[maison.clone(), secret("maison", "mdp")],
            &[maison.clone(), voleur.clone()],
            "se sert d'un objet du cluster : le secret `mdp`",
            "retirez",
        );
        assert_eq!(vus(&[], &[maison, voleur, secret("maison", "mdp")]), []);
    }

    #[test]
    fn all_conflicts_are_listed_at_once() {
        let maison = ns("maison", "");
        let tous = [
            maison,
            secret("maison", "mdp"),
            service("maison", "web", ""),
            porte("maison", "web", "a.example.org"),
        ];
        let c = vus(&tous, &tous);
        let quoi: Vec<&str> = c.iter().map(|c| c.quoi.as_str()).collect();
        assert_eq!(quoi.len(), 3, "{quoi:#?}");
        assert!(quoi[0].contains("secret `mdp`"));
        assert!(quoi[1].contains("service `web`"));
        assert!(quoi[2].contains("porte `web`"));
    }

    #[test]
    fn same_namespace_different_services_is_fine() {
        let maison = ns("maison", "");
        assert_eq!(
            vus(
                &[
                    maison.clone(),
                    service("maison", "a", ""),
                    porte("maison", "a", "a.example.org")
                ],
                &[
                    maison,
                    service("maison", "b", ""),
                    porte("maison", "b", "b.example.org")
                ]
            ),
            []
        );
    }

    #[test]
    fn skipped_objects_are_listed() {
        let mut s = Store::new(Bus::new(16));
        for o in [
            ns("maison", ""),
            service("maison", "web", ""),
            objet(
                "kind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1000\n",
            ),
            objet("kind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\n"),
        ] {
            s.apply(Command::Put(Box::new(o)));
        }
        s.apply(Command::PutBlob {
            key: "mfa/alice".into(),
            value: vec![1],
        });
        let (repris, laisses) = trier(&s);
        assert_eq!(repris.len(), 2);
        assert_eq!(
            laisses,
            ["policy socle", "personne alice", "second facteur de alice"]
        );
    }

    /// Une porte oubliée après son service mènerait à celui qui arrive.
    #[test]
    fn a_forgotten_door_does_not_open_on_the_newcomer() {
        let la = [ns("jardin", ""), porte("jardin", "site", "a.example.org")];
        let c = vus(&la, &[ns("jardin", ""), service("jardin", "site", "")]);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].remede.contains("ruche delete porte site -n jardin"));
        // Ni son nom de site, dont le cluster a encore la clé.
        let la = [ns("maison", ""), porte("maison", "vieux", "a.example.org")];
        let ici = [
            ns("jardin", ""),
            service("jardin", "site", ""),
            porte(
                "jardin",
                "site",
                "A.example.org".to_ascii_lowercase().as_str(),
            ),
        ];
        let c = vus(&la, &ici);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains("a.example.org"), "{c:#?}");
    }

    #[test]
    fn a_door_only_opens_a_service_it_brings() {
        let la = [ns("maison", ""), service("maison", "admin", "")];
        let c = vus(
            &la,
            &[ns("maison", ""), porte("maison", "admin", "x.example.org")],
        );
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains("n'est pas sur cette machine"), "{c:#?}");
    }

    #[test]
    fn a_cluster_service_never_reads_a_secret_that_arrives() {
        let lit = "[env]\nMDP = { secret = \"mdp\" }\n";
        let la = [ns("maison", ""), service("maison", "web", lit)];
        let c = vus(&la, &[ns("maison", ""), secret("maison", "mdp")]);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains("`web`"), "{c:#?}");
    }

    #[test]
    fn settings_follow_their_service_and_nobody_elses() {
        let config = objet(
            "kind = \"config\"\nname = \"reglages\"\nnamespace = \"maison\"\n[valeurs]\nA = \"1\"\n",
        );
        let maison = ns("maison", "");
        let lit = |nom| {
            let Object::Service(mut s) = service("maison", nom, "") else {
                unreachable!()
            };
            s.env_from = vec!["reglages".parse().unwrap()];
            Object::Service(s)
        };
        let tout = [maison.clone(), config.clone(), lit("web")];
        assert_eq!(vus(&[], &tout), []);
        let mut etat = Store::new(Bus::new(16));
        for o in &tout {
            etat.apply(Command::Put(Box::new(o.clone())));
        }
        assert_eq!(trier(&etat), (tout.to_vec(), vec![]));
        un(
            &[maison.clone(), config.clone()],
            &[maison.clone(), lit("web")],
            "la config `reglages`",
            "retirez-le",
        );
        un(
            &[maison.clone(), lit("web")],
            &[maison, config],
            "`web` du cluster se servirait",
            "autre nom",
        );
    }

    /// Une machine piratée n'agit que sur ce qu'elle apporte.
    #[test]
    fn a_task_follows_its_machine_like_a_service() {
        let maison = ns("maison", "");
        let menage = |fin: &str| {
            objet(&format!(
                "kind = \"tache\"\nname = \"menage\"\nnamespace = \"maison\"\n[horaire]\ntoutes_les = \"1h\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n{fin}",
                "0".repeat(64)
            ))
        };
        let (mut etat, pc) = cluster(&[]);
        assert!(!sert(&etat, None));
        etat.apply(Command::Put(Box::new(maison.clone())));
        etat.apply(Command::Put(Box::new(menage(""))));
        assert!(sert(&etat, None));
        let (repris, laisses) = trier(&etat);
        assert_eq!((repris.len(), laisses.len()), (2, 0), "{laisses:?}");
        let ici = chez(&menage(""), &pc);
        let node = ici.programme().and_then(|s| s.node.as_ref());
        assert_eq!(node, Some(&pc.nom));
        let arret = ("maison".parse().unwrap(), "menage".parse().unwrap());
        let inv = Inventaire {
            annonce: Some(Annonce::ici()),
            objets: repris,
            arretes: vec![(arret.0, arret.1, "x".into())],
            ..Inventaire::default()
        };
        verifier(&inv).unwrap();

        assert_eq!(vus(&[], &[maison.clone(), menage("")]), []);
        let m = maison.clone();
        un(
            &[m.clone(), menage("")],
            &[m.clone(), menage("")],
            "la tâche `menage` de `maison` existe déjà dans le cluster",
            "ruche delete tache menage -n maison",
        );
        // Un service et une tâche ne portent pas le même nom.
        let service = service("maison", "menage", "");
        for (la, ici) in [(&service, &menage("")), (&menage(""), &service)] {
            let c = vus(&[m.clone(), la.clone()], &[m.clone(), ici.clone()]);
            assert_eq!(c.len(), 1, "{c:#?}");
            assert!(c[0].quoi.contains("s'appelle déjà comme"), "{c:#?}");
        }
        let lit = menage("[env]\nMDP = { secret = \"mdp\" }\n");
        let mdp = secret("maison", "mdp");
        un(
            &[m.clone(), mdp.clone()],
            &[m.clone(), lit.clone()],
            "la tâche `menage` de `maison` se sert d'un objet du cluster : le secret `mdp`",
            "retirez",
        );
        un(
            &[m.clone(), lit],
            &[m, mdp],
            "la tâche `menage` du cluster se servirait de ce qui arrive : le secret `mdp`",
            "autre nom",
        );
    }

    #[test]
    fn an_inventory_names_only_what_it_brings() {
        let bon = || {
            let s = secret("jardin", "mdp");
            Inventaire {
                annonce: Some(Annonce::ici()),
                valeurs: BTreeMap::from([(s.key().to_string(), b"a".to_vec())]),
                objets: vec![ns("jardin", ""), service("jardin", "site", ""), s],
                ..Inventaire::default()
            }
        };
        verifier(&bon()).unwrap();
        let refuse = |change: &dyn Fn(&mut Inventaire)| {
            let mut inv = bon();
            change(&mut inv);
            verifier(&inv).unwrap_err()
        };
        let (maison, web): (NamespacePath, Name) =
            ("maison".parse().unwrap(), "web".parse().unwrap());
        refuse(&|i| i.arretes.push((maison.clone(), web.clone(), "x".into())));
        refuse(&|i| i.exposes.push(cle_secret(&maison, &web)));
        refuse(&|i| i.valeurs.clear());
        refuse(&|i| {
            i.volumes.insert("jardin".into(), vec![0; 32]);
        });
        refuse(&|i| i.annonce.as_mut().unwrap().version = "9".repeat(65));
        refuse(&|i| {
            i.certificats
                .insert("acme/compte".into(), vec![0; CLAIR_MAX + 1]);
        });
        refuse(&|i| i.objets.push(ns("jardin", "")));
    }
}
