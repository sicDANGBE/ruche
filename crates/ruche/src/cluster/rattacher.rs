//! Rattacher une machine qui a déjà des services : ce qu'elle a, ce qui s'y
//! oppose, et son entrée dans l'état du cluster en une seule écriture.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use ruche_api::{Conflit, Rattachee, Sealer};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Kind, NamespaceSpec, Object, ObjectKey};
use ruche_core::{Name, NamespacePath};
use ruche_lien::{LienError, Machine};
use ruche_net::PortRange;
use ruche_state::{Annonce, Applied, Command, Forme, Placement, StateError, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;
use zeroize::{Zeroize, Zeroizing};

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
/// Essais d'écriture quand l'état du cluster change en même temps.
const ESSAIS: usize = 5;

/// Ce qu'une machine apporte. Les secrets y sont en clair : il ne passe que par
/// le lien, vers le maître.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Inventaire {
    /// Ce qu'elle sait lire.
    pub annonce: Option<Annonce>,
    /// Namespaces, services, secrets, portes et envols.
    pub objets: Vec<Object>,
    /// Valeur de chaque secret, par clé d'objet.
    pub valeurs: BTreeMap<String, Vec<u8>>,
    /// Services arrêtés, et par qui.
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
    /// Rien n'est écrit, et rien ne le sera.
    Conflits(Vec<Conflit>),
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
    quand: Instant,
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
const REPRIS: [Kind; 5] = [
    Kind::Namespace,
    Kind::Secret,
    Kind::Service,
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
        if let Object::Service(s) = o {
            let absent = |n: &&Name| {
                let c = cle_secret(&s.namespace, n);
                !apportes.contains_key(&c) && etat.get(&c).is_some()
            };
            if let Some(n) = s.secrets().find(absent) {
                out.push(conflit(
                    format!("le service {quoi} se sert du secret `{n}`, qui est celui du cluster"),
                    "déclarez ce secret ici sous un autre nom, ou retirez-le du service",
                ));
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
                format!("la porte {quoi} a le port {port}, déjà pris dans le cluster"),
                "supprimez l'une des deux portes et déclarez-la à nouveau : elle recevra un autre port",
            ));
        }
    }
    out
}

/// Le même objet, sur la machine qui l'apporte.
fn chez(o: &Object, de: &Machine) -> Object {
    let mut o = o.clone();
    if let Object::Service(s) = &mut o {
        s.node = Some(de.nom.clone());
    }
    o
}

fn article(k: Kind) -> &'static str {
    match k {
        Kind::Service => "le service",
        Kind::Secret => "le secret",
        Kind::Porte => "la porte",
        Kind::Envol => "l'envol",
        _ => "l'objet",
    }
}

/// Vrai si le cluster a un service, un secret, une porte ou un envol dans `ns`
/// ou plus bas.
fn sert(etat: &Store, ns: &NamespacePath) -> bool {
    let dedans = REPRIS.iter().filter(|k| **k != Kind::Namespace);
    dedans
        .into_iter()
        .any(|k| !etat.list(*k, Some(ns)).is_empty())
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
            None => !sert(etat, path),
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
    let siens = siens
        .filter(|(k, o)| sert(etat, &k.namespace) && etat.get(k).is_none_or(|v| v.value != ***o));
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
        let bilan = {
            let (objets, laisses) = trier(&self.state.read());
            let service = |o: &Object| match o {
                Object::Service(s) => Some(format!("{}/{}", s.namespace, s.name)),
                _ => None,
            };
            Rattachee {
                services: objets.iter().filter_map(service).collect(),
                laisses,
                ancien: self.state.ancien().display().to_string(),
            }
        };
        if deja {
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
                    "elle a des services : déverrouillez-la (`ruche unlock`, avec ses propres \
                     parts) pour qu'ils rejoignent le cluster"
                }
            }
            .into());
        }
        let revision = self.state.read().revision();
        if let Some(r) = &*verrou(&self.refusee)
            && r.revision == revision
            && r.quand.elapsed() < REPRISE
        {
            return Err(r.raison.clone());
        }
        // Ce qu'elle envoie ne doit plus changer ici.
        self.state.geler(true).await;
        let fait = self.proposer(de, coffre).await;
        let (raison, tranche) = match fait {
            Ok(Reponse::Fait) => {
                coupure("reponse");
                *verrou(&self.refusee) = None;
                return Ok(());
            }
            Ok(Reponse::Conflits(c)) => {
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
        *verrou(&self.refusee) = Some(Refusee {
            revision,
            quand: Instant::now(),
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

    /// Au démarrage : reprend un rattachement coupé.
    pub(super) async fn retrouver(&self) -> std::io::Result<()> {
        let seule = self.state.vue().is_ok_and(|v| v.forme == Forme::Seule);
        match self.prepare()? && seule {
            true => {
                self.state.geler(true).await;
                Ok(())
            }
            false => self.degeler().await,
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
                if let Object::Service(s) = o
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
            let connue = Annonce::toutes(&etat).remove(&de.id).flatten().is_some();
            let demandee = etat.blob(&demande(de.id)).is_some();
            let placee = v.votants.contains(&de.id) || v.copies.contains(&de.id);
            if !rattachee(&etat, de.id) && (placee || connue && !demandee) {
                return Err(format!("{nom} a déjà sa place dans le cluster"));
            }
        }
        if coffre.is_locked() {
            return Err("cette machine est verrouillée, lancez-y `ruche unlock`".into());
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
                    return Ok(Reponse::Conflits(c));
                }
                (etat.revision(), connus)
            };
            if !trace {
                self.inscrire_rattachement(de, inv).await?;
                trace = true;
            }
            let lot = self.lot(coffre, de, inv, revision, connus).await?;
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
        for (label, clair) in &inv.certificats {
            let label = match label.strip_prefix("acme/cert/") {
                // Le certificat d'un nom qu'elle ne sert pas ne la regarde pas.
                Some(h) if !ici.contains_key(h) => continue,
                Some(_) => label,
                None if label == ruche_proxy::acme::ACCOUNT_KEY => &sien,
                None => continue,
            };
            let cle = format!("{PROXY}{label}");
            if self.state.read().blob(&cle).is_none() {
                blobs.push((cle, coffre.sceller(label, clair)?));
            }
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
            "déjà servi par `web`, sur « dsm01 »",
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
        ports.allocate(&porte("maison").key(), 1).unwrap();
        etat.essayer(Command::PutBlob {
            key: crate::routes::PORTS.into(),
            value: serde_json::to_vec(&ports).unwrap(),
        });
        let mut siens = PortRange::default();
        siens.allocate(&porte("jardin").key(), 1).unwrap();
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

    /// Une machine louée obtiendrait sinon les secrets des autres.
    #[test]
    fn a_machine_only_uses_secrets_it_brings() {
        let env = "[env]\nMDP = { secret = \"mdp\" }\n";
        let maison = ns("maison", "");
        let voleur = service("maison", "voleur", env);
        un(
            &[maison.clone(), secret("maison", "mdp")],
            &[maison.clone(), voleur.clone()],
            "se sert du secret `mdp`, qui est celui du cluster",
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
}
