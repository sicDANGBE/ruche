//! Serveur d'API de test, sur un état et un journal réels.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use futures::future::BoxFuture;
use ruche_api::{
    Admitted, ApiClient, ApiContext, CleCopieError, CopyPassword, Debugger, FileTrail, Harden,
    Hardened, Images, Live, Locked, LogFile, Mfa, OpenError, Operator, Refusals, Running, Sealer,
    ServiceView, SessionSpec, Sessions, SignalError, TraceKeys, Trail, TrailError, serve,
};
use ruche_audit::{AuditEntry, AuditError, LoggedEntry, VerifyReport};
use ruche_authz::{Identity, Role, RoleBinding};
use ruche_config::{Diagnostic, ImageRef, NamespaceSpec, ObjectKey, SecretSource, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_debug::ps::Proc;
use ruche_debug::trame::Trame;
use ruche_image::{ImageError, Verdict};
use ruche_state::{Options, StateNode};
use serde_json::Value;

/// Heure de départ de l'horloge des tests ([`Env::clock`]).
pub const NOW: u64 = 1_800_000_000;

pub const PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

pub fn service_toml(ns: &str, name: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n[image]\nref = \"docker.io/x/y@sha256:{PIN}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n"
    )
}

/// Mot de passe des copies donné par [`FakeSealer`].
pub const COPIES: &str = "mot-de-passe-des-copies";

/// Machines dont la clé a été demandée, donc créée au besoin.
pub static DONNES: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

pub struct FakeSealer {
    pub locked: bool,
    pub temoin: bool,
    /// Le vrai coffre lit l'état pour répondre : l'interroger pendant une
    /// lecture panique dans les essais, et peut figer Ruche.
    pub state: Option<Arc<StateNode>>,
}

impl FakeSealer {
    fn lire_l_etat(&self) {
        if let Some(s) = &self.state {
            drop(s.read());
        }
    }
}

impl Sealer for FakeSealer {
    fn seal(&self, _key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked> {
        if self.locked {
            return Err(Locked);
        }
        Ok(SecretSource::Sealed {
            nonce: vec![0; 24],
            ciphertext: plaintext.iter().map(|b| b ^ 0xAA).collect(),
        })
    }
    fn is_locked(&self) -> bool {
        self.lire_l_etat();
        self.locked
    }
    /// Accepte les parts `a` et `b`.
    fn copy_machine(&self, shares: &[String], autre: Option<&Name>) -> Result<u64, CleCopieError> {
        match (shares, autre.map(Name::as_str)) {
            _ if self.locked => Err(CleCopieError::Verrouille),
            ([a, b], None) if a == "a" && b == "b" => Ok(3),
            ([a, b], Some("pc")) if a == "a" && b == "b" => Ok(4),
            ([a, b], Some(n)) if a == "a" && b == "b" => Err(CleCopieError::Machine(n.into())),
            _ => Err(CleCopieError::Parts("parts fausses".into())),
        }
    }
    fn copy_password<'a>(&'a self, _: &'a [String], machine: u64) -> CopyPassword<'a> {
        DONNES.lock().unwrap().push(machine);
        Box::pin(async { Ok(COPIES.to_owned().into()) })
    }
    fn temoin(&self) -> bool {
        self.lire_l_etat();
        self.temoin
    }
    fn seal_label(
        &self,
        _ns: &NamespacePath,
        label: &str,
        plain: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        if self.locked {
            return Err(Locked);
        }
        let mut v = label.as_bytes().to_vec();
        v.push(0);
        v.extend(plain.iter().map(|b| b ^ 0xAA));
        Ok(v)
    }
    fn open_label(
        &self,
        _ns: &NamespacePath,
        label: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        if self.locked {
            return Err(Locked);
        }
        let rest = sealed.strip_prefix(label.as_bytes()).ok_or(Locked)?;
        Ok(rest[1..].iter().map(|b| b ^ 0xAA).collect())
    }
}

/// Images vues par le nœud : l'avis à rendre, et ce qui a été demandé.
#[derive(Default)]
pub struct FakeImages {
    pub verdicts: std::sync::Mutex<Vec<Verdict>>,
    pub asked: std::sync::Mutex<Vec<(Option<String>, String)>>,
    /// Réponse à l'admission ; `None` : tout passe.
    pub refusal: std::sync::Mutex<Option<Diagnostic>>,
    pub exceptions: std::sync::Mutex<Vec<String>>,
    /// Services et namespaces soumis.
    pub submitted: std::sync::Mutex<Vec<String>>,
    /// Tenu par le test : l'admission d'un service attend.
    pub gate: Arc<tokio::sync::Mutex<()>>,
}

impl Images for FakeImages {
    fn empreinte<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a ruche_image::Etiquette,
    ) -> BoxFuture<'a, Result<String, ImageError>> {
        Box::pin(async { Ok(format!("docker.io/x/y@sha256:{PIN}")) })
    }

    fn sbom<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<u8>, ImageError>> {
        Box::pin(async { Ok(b"{\"bomFormat\":\"CycloneDX\"}".to_vec()) })
    }

    fn harden<'a>(
        &'a self,
        _: &'a NamespacePath,
        _: &'a ImageRef,
        _: &'a Harden,
    ) -> BoxFuture<'a, Result<Hardened, Box<Diagnostic>>> {
        Box::pin(async { Err(Box::new(Diagnostic::error("R0304", "non simulé"))) })
    }

    fn admit<'a>(
        &'a self,
        s: &'a ServiceSpec,
        _: &'a [NamespaceSpec],
    ) -> BoxFuture<'a, Result<Admitted, Vec<Diagnostic>>> {
        Box::pin(async move {
            self.submitted.lock().unwrap().push(s.name.to_string());
            drop(self.gate.lock().await);
            match &*self.refusal.lock().unwrap() {
                Some(d) => Err(vec![d.clone()]),
                None => Ok(Admitted {
                    exceptions: self.exceptions.lock().unwrap().clone(),
                    warnings: vec![],
                }),
            }
        })
    }

    fn review<'a>(&'a self, n: &'a NamespaceSpec) -> BoxFuture<'a, Vec<Diagnostic>> {
        Box::pin(async move {
            self.submitted.lock().unwrap().push(n.path.to_string());
            vec![Diagnostic::warning("W0821", "web ne passe pas")]
        })
    }

    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        Box::pin(async move {
            let mut asked = self.asked.lock().unwrap();
            asked.push((ns.map(|n| n.to_string()), image.reference.clone()));
            if image.registry != "docker.io" {
                return Err(ImageError::RegistryNotAllowed {
                    registry: image.registry.clone(),
                    allowed: "docker.io".into(),
                });
            }
            Ok(self.verdicts.lock().unwrap().clone())
        })
    }
}

pub struct Env {
    /// Vrai : les prochains contextes sont ceux d'un témoin.
    pub temoin: std::sync::atomic::AtomicBool,
    pub dir: tempfile::TempDir,
    pub socket: PathBuf,
    pub audit: PathBuf,
    pub local: Arc<ruche_state::Local>,
    pub state: Arc<StateNode>,
    pub trail: Arc<dyn Trail>,
    pub clock: Arc<AtomicU64>,
    pub debugger: Arc<FakeDebugger>,
    pub sessions: Arc<Sessions>,
    pub operator: Arc<FakeOperator>,
    pub images: Arc<FakeImages>,
    pub acces: Arc<ruche_api::Acces>,
    pub copies: Arc<FakeCopies>,
}

/// Ce qui a été demandé aux copies, dans l'ordre ; vrai si l'état se copie ; tant
/// que le verrou est tenu, aucune copie ne finit.
#[derive(Default)]
pub struct FakeCopies(
    pub std::sync::Mutex<Vec<String>>,
    pub std::sync::atomic::AtomicBool,
    pub tokio::sync::Mutex<()>,
);

impl FakeCopies {
    fn noter(&self, quoi: String) {
        self.0.lock().unwrap().push(quoi);
    }
}

impl ruche_api::Sauvegardes for FakeCopies {
    fn a_copier(&self, projet: Option<&NamespacePath>) -> Vec<ObjectKey> {
        let cle = |ns: &NamespacePath, nom: &str| ObjectKey {
            kind: ruche_config::Kind::Service,
            namespace: ns.clone(),
            name: nom.parse().unwrap(),
        };
        projet.map_or(vec![], |p| vec![cle(p, "base"), cle(p, "site")])
    }

    fn copier<'a>(&'a self, s: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        self.noter(format!("copier {s}"));
        Box::pin(async move {
            let _ = self.2.lock().await;
            vec![serde_json::json!({ "service": s.name })]
        })
    }

    fn etat_a_copier(&self) -> bool {
        self.1.load(SeqCst)
    }

    fn tout<'a>(&'a self, s: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>> {
        self.noter(format!("tout {}", s.len()));
        Box::pin(async { vec![serde_json::json!({ "service": "ruche/machine" })] })
    }

    fn accepter<'a>(&'a self, d: &'a Name) -> BoxFuture<'a, Result<Option<Value>, Value>> {
        self.noter(format!("accepter {d}"));
        Box::pin(async move {
            match d.as_str() {
                "casse" => Err(serde_json::json!({
                    "code": "R1799", "erreur": "raison", "aide": "quoi faire",
                })),
                d => Ok((d == "coffre").then(|| serde_json::json!({}))),
            }
        })
    }

    fn menage(&self) -> Vec<String> {
        vec!["ménage en panne".into()]
    }

    fn problemes(&self) -> Vec<Value> {
        vec![serde_json::json!({ "code": "R1680", "titre": "copies manquées" })]
    }

    fn occupation(&self) -> Option<&'static str> {
        Some("copie")
    }

    fn accepter_petite(&self, s: &ObjectKey, vues: &[String]) -> Result<(), Value> {
        self.noter(format!("accepter {s} {vues:?}"));
        match s.name.as_str() {
            "site" => Ok(()),
            _ => Err(serde_json::json!({ "code": "R1724", "erreur": "rien", "aide": "a" })),
        }
    }

    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>> {
        self.noter("renouveler".into());
        Box::pin(async { Ok("machine-1-2".into()) })
    }

    fn tableau(&self) -> Vec<Value> {
        ["ruche/machine", "maison/site", "voisin/site"]
            .map(|s| {
                let fichiers = [serde_json::json!({ "chemin": "v/prive", "raison": "abîmé" })];
                serde_json::json!({ "service": s, "manques": { "total": 1, "fichiers": fichiers } })
            })
            .into()
    }

    fn lister<'a>(&'a self, s: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        self.noter(format!("lister {s}"));
        Box::pin(async { vec![serde_json::json!({ "disque": "coffre" })] })
    }

    fn alertes(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        Default::default()
    }

    fn remplacee(&self) -> bool {
        false
    }

    fn serveur(&self) -> Value {
        Value::Null
    }

    /// Finit bien, sans rien demander.
    fn remonter(self: Arc<Self>, demande: Value) -> Live {
        self.noter(format!("remonter {demande}"));
        let (input, _) = tokio::sync::mpsc::channel(1);
        let (tx, output) = tokio::sync::mpsc::channel(1);
        let raison = "fini".into();
        let _ = tx.try_send(Trame::Cloture { raison, code: 0 });
        Live { input, output }
    }

    fn mettre_a_l_essai(
        self: Arc<Self>,
        s: ObjectKey,
        depuis: Option<Name>,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        self.noter(format!(
            "essayer {s} {:?}",
            depuis.as_ref().map(Name::as_str)
        ));
        Box::pin(async move {
            match s.name.as_str() {
                "base" => Ok(serde_json::json!({ "resultat": "identique" })),
                _ => Err(serde_json::json!({ "code": "R1724", "erreur": "rien", "aide": "a" })),
            }
        })
    }

    fn mettre_un_projet_a_l_essai(
        self: Arc<Self>,
        projet: NamespacePath,
    ) -> BoxFuture<'static, Result<Value, Value>> {
        self.noter(format!("essayer le projet {projet}"));
        Box::pin(async { Ok(serde_json::json!({ "resultat": "pret" })) })
    }

    fn projets(&self) -> Vec<Value> {
        let un = |p: &str| serde_json::json!({ "projet": p, "resultat": "pret" });
        vec![un("maison"), un("autre")]
    }

    /// Propose, attend l'accord, puis dit ce qui a été reçu.
    fn restaurer(self: Arc<Self>, r: ruche_api::Restauration) -> Live {
        self.noter(format!(
            "restaurer {} {:?} {:?} {}",
            r.service,
            r.copie.as_deref(),
            r.depuis.as_ref().map(Name::as_str),
            r.annuler
        ));
        let (input, mut rx) = tokio::sync::mpsc::channel(4);
        let (tx, output) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let json = |v: Value| Trame::Donnees(v.to_string().into_bytes());
            let p = serde_json::json!({
                "proposition": "restaurer", "copie": "abcd", "disque": "coffre",
                "complet": false, "manquants_total": 2, "manquants": ["nom-confidentiel"],
            });
            let _ = tx.send(json(p)).await;
            let recu = rx.recv().await;
            self.noter(format!("reçu {recu:?}"));
            let ok = recu == Some(Trame::Ligne("oui".into()));
            let v = match ok {
                true => serde_json::json!({ "fait": "restauré" }),
                false => serde_json::json!({ "code": "R1730", "erreur": "mot-confidentiel" }),
            };
            let _ = tx.send(json(v)).await;
            let fin = Trame::Cloture {
                raison: "fini".into(),
                code: i32::from(!ok),
            };
            let _ = tx.send(fin).await;
        });
        Live { input, output }
    }
}

/// Instances en marche, choisies par le test, sessions demandées et signaux envoyés.
#[derive(Default)]
pub struct FakeDebugger(
    pub std::sync::Mutex<Vec<Running>>,
    pub std::sync::Mutex<Vec<SessionSpec>>,
    pub AtomicU64,
    /// Mémoire libre ; 0 : inconnue.
    pub AtomicU64,
);

/// Journaux présents et précédent, état et relances demandées.
#[derive(Default)]
pub struct FakeOperator {
    pub logs: std::sync::Mutex<Vec<LogFile>>,
    pub previous: std::sync::Mutex<Option<LogFile>>,
    pub views: std::sync::Mutex<std::collections::BTreeMap<String, ServiceView>>,
    pub restarted: std::sync::Mutex<Vec<String>>,
    pub taches: std::sync::Mutex<std::collections::BTreeMap<String, ruche_core::EtatTache>>,
    pub lancees: std::sync::Mutex<Vec<String>>,
    /// Instances prêtes.
    pub ready: std::sync::Mutex<Vec<String>>,
    /// Chargements : instance, commande, données reçues, fin annoncée.
    pub loads: Arc<std::sync::Mutex<Vec<Load>>>,
    /// Mémoire de la machine ; 0 : inconnue.
    pub memory: AtomicU64,
    /// Taille du disque des volumes ; 0 : inconnue.
    pub disque: AtomicU64,
    /// Volumes effacés.
    pub effaces: std::sync::Mutex<Vec<String>>,
    /// Refus du prochain effacement.
    pub refus: std::sync::Mutex<Option<&'static str>>,
    /// Place prise par chaque volume.
    pub places: std::sync::Mutex<std::collections::BTreeMap<String, u64>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Load {
    pub instance: String,
    pub command: Vec<String>,
    pub data: Vec<u8>,
    pub whole: bool,
    pub over: bool,
}

impl Operator for FakeOperator {
    fn services(&self) -> Option<std::collections::BTreeMap<String, ServiceView>> {
        Some(self.views.lock().unwrap().clone())
    }

    fn logs(&self, _: &NamespacePath, _: &Name) -> Vec<LogFile> {
        self.logs.lock().unwrap().clone()
    }

    fn previous_log(&self, _: &NamespacePath, _: &Name) -> Option<LogFile> {
        self.previous.lock().unwrap().clone()
    }

    fn restart(&self, ns: &NamespacePath, name: &Name) {
        self.restarted.lock().unwrap().push(format!("{ns}/{name}"));
    }

    fn taches(&self) -> std::collections::BTreeMap<String, ruche_core::EtatTache> {
        self.taches.lock().unwrap().clone()
    }

    fn lancer(&self, ns: &NamespacePath, name: &Name) {
        self.lancees.lock().unwrap().push(format!("{ns}/{name}"));
    }

    fn memory(&self) -> Option<u64> {
        Some(self.memory.load(SeqCst)).filter(|m| *m > 0)
    }

    fn disque(&self) -> Option<u64> {
        Some(self.disque.load(SeqCst)).filter(|m| *m > 0)
    }

    fn places(&self) -> std::collections::BTreeMap<String, u64> {
        self.places.lock().unwrap().clone()
    }

    fn effacer<'a>(
        &'a self,
        v: &'a ruche_state::VolumeKey,
    ) -> futures::future::BoxFuture<'a, Result<(), ruche_api::NoeudError>> {
        Box::pin(async {
            if let Some(code) = self.refus.lock().unwrap().take() {
                return Err(ruche_api::NoeudError::new(code, "refus", "aide"));
            }
            self.effaces
                .lock()
                .unwrap()
                .push(ruche_state::restes::nom(v));
            Ok(())
        })
    }

    fn ready(&self, _: &NamespacePath, _: &Name) -> Vec<String> {
        self.ready.lock().unwrap().clone()
    }

    /// Reçoit jusqu'à la fin, puis sort avec le code 0. `STOP` dans les
    /// données : sort tout de suite avec le code 3.
    fn load(&self, instance: &str, command: &[String]) -> Result<Live, OpenError> {
        if instance == "cassee" {
            return Err(OpenError("instance partie".into()));
        }
        let (input, mut rx) = tokio::sync::mpsc::channel(4);
        let (tx, output) = tokio::sync::mpsc::channel(4);
        let all = self.loads.clone();
        let me = {
            let mut l = all.lock().unwrap();
            l.push(Load {
                instance: instance.into(),
                command: command.to_vec(),
                ..Load::default()
            });
            l.len() - 1
        };
        tokio::spawn(async move {
            let code = loop {
                let t = rx.recv().await;
                let mut l = all.lock().unwrap();
                match t {
                    Some(Trame::Donnees(d)) => {
                        l[me].data.extend(&d);
                        if d.windows(4).any(|w| w == b"STOP") {
                            break 3;
                        }
                    }
                    Some(Trame::Fin) => {
                        l[me].whole = true;
                        break 0;
                    }
                    Some(t) => panic!("{t:?}"),
                    None => {
                        l[me].over = true;
                        return;
                    }
                }
            };
            let _ = tx
                .send(Trame::Donnees(b"sortie-confidentielle\n".to_vec()))
                .await;
            let raison = "terminé".to_owned();
            let _ = tx.send(Trame::Cloture { raison, code }).await;
        });
        Ok(Live { input, output })
    }
}

impl Debugger for FakeDebugger {
    fn running(&self, _ns: &NamespacePath, _service: &Name) -> Vec<Running> {
        self.0.lock().unwrap().clone()
    }

    fn processes(&self, _instance: &str) -> Vec<Proc> {
        vec![Proc {
            pid: 2,
            name: "node".into(),
            uid: 1000,
            cpu_ms: 10,
            rss: 4096,
        }]
    }

    fn quit(&self, instance: &str) -> Result<(), SignalError> {
        if instance == "sourd" {
            return Err(SignalError::NotCaught);
        }
        self.2.fetch_add(1, SeqCst);
        Ok(())
    }

    fn memory_available(&self) -> Option<u64> {
        Some(self.3.load(SeqCst)).filter(|m| *m > 0)
    }

    /// Envoie un en-tête de fichier, puis attend le départ du poste.
    fn capture(&self, _: &str, ttl: std::time::Duration) -> Result<Live, OpenError> {
        assert_eq!(ttl.as_secs(), 60);
        let (input, mut rx) = tokio::sync::mpsc::channel(8);
        let (tx, output) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            let _ = tx.send(Trame::Donnees(b"pcap".to_vec())).await;
            while rx.recv().await.is_some() {}
            let raison = "fermée".to_owned();
            let _ = tx.send(Trame::Cloture { raison, code: 0 }).await;
        });
        Ok(Live { input, output })
    }

    /// Répète ce qu'on lui envoie ; `exit` finit la session, code 3 ; après
    /// `sourd`, plus rien n'est lu, comme un terminal saturé.
    fn open(&self, s: SessionSpec) -> BoxFuture<'_, Result<Live, OpenError>> {
        self.1.lock().unwrap().push(s);
        Box::pin(async {
            let (input, mut rx) = tokio::sync::mpsc::channel(8);
            let (tx, output) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move {
                let end = loop {
                    match rx.recv().await {
                        Some(Trame::Donnees(d)) if d == b"exit" => break ("terminée", 3),
                        Some(Trame::Donnees(d)) if d == b"sourd" => {
                            while !rx.is_closed() {
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                            break ("fermée", 1);
                        }
                        Some(t) => drop(tx.send(t).await),
                        None => break ("fermée", 1),
                    }
                };
                let (raison, code) = (end.0.to_owned(), end.1);
                let _ = tx.send(Trame::Cloture { raison, code }).await;
            });
            Ok(Live { input, output })
        })
    }
}

impl Env {
    /// Attend qu'il ne reste que `n` sessions. La place d'une session se libère
    /// après l'inscription de sa fin : ni la clôture ni le journal ne suffisent.
    pub async fn wait_sessions(&self, n: usize) {
        let c = ApiClient::new(&self.socket);
        for _ in 0..500 {
            let r = c.request("GET", "/v1/debug/sessions", None, &[]).await;
            let v: serde_json::Value = serde_json::from_slice(&r.unwrap().1).unwrap();
            if v["sessions"].as_array().unwrap().len() == n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("sessions encore ouvertes");
    }

    /// Second serveur sur le même état et le même journal, rouvert.
    pub async fn with_trail(&self, wrap: impl FnOnce(Arc<dyn Trail>) -> Arc<dyn Trail>) -> PathBuf {
        let t = FileTrail::open(&self.audit, self.state.clone(), self.local.clone())
            .await
            .unwrap();
        self.listen("api2", wrap(t), admin(), false)
    }

    pub async fn as_identity(&self, id: Identity) -> PathBuf {
        let name = id.name.clone();
        self.listen(&name, self.trail.clone(), id, false)
    }

    /// Sert l'API à alice, dont la fiche et le droit `alice-x` sont relus dans
    /// l'état à chaque appel, comme le fait le démon.
    pub fn listen_live(&self, name: &str, audit: Arc<dyn Trail>, id: Identity) -> ApiClient {
        let state = self.state.clone();
        let ctx = ApiContext {
            audit,
            resolve: Arc::new(move |_, _| {
                let s = state.read();
                let mut id = id.clone();
                if s.list(ruche_config::Kind::Droit, None).is_empty() {
                    id.grants.clear();
                }
                if s.list(ruche_config::Kind::Personne, None).is_empty() {
                    id.person = None;
                }
                id
            }),
            ..self.context(admin(), false)
        };
        let socket = self.dir.path().join(format!("{name}.sock"));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(serve(listener, ctx));
        ApiClient::new(&socket)
    }

    /// Sert l'API sur un socket de plus.
    pub fn listen(&self, name: &str, audit: Arc<dyn Trail>, id: Identity, locked: bool) -> PathBuf {
        let socket = self.dir.path().join(format!("{name}.sock"));
        let ctx = ApiContext {
            audit,
            ..self.context(id, locked)
        };
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(serve(listener, ctx));
        socket
    }

    /// Sert l'API comme à une personne qui se connecte à distance.
    pub fn listen_remote(&self, name: &str, id: Identity, locked: bool) -> ApiClient {
        let socket = self.dir.path().join(format!("{name}.sock"));
        let ctx = self.context(admin(), locked);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let id = Identity {
            distance: Some(ruche_authz::Distance {
                cle: name.into(),
                adresse: "192.168.1.9".into(),
            }),
            ..id
        };
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                let id = id.clone();
                let who = Arc::new(move || id.clone());
                tokio::spawn(ruche_api::serve_remote(ctx.clone(), s, who));
            }
        });
        ApiClient::new(&socket)
    }

    pub fn context(&self, identity: Identity, locked: bool) -> ApiContext {
        let sealer = Arc::new(FakeSealer {
            state: Some(self.state.clone()),
            locked,
            temoin: self.temoin.load(SeqCst),
        });
        let clock = self.clock.clone();
        let clock: ruche_api::Clock = Arc::new(move || clock.load(SeqCst));
        ApiContext {
            mfa: Mfa::with_clock(self.state.clone(), sealer.clone(), clock.clone()),
            acces: self.acces.clone(),
            keys: TraceKeys::with_clock(self.state.clone(), sealer.clone(), clock),
            debugger: self.debugger.clone(),
            operator: self.operator.clone(),
            noeuds: Arc::new(ruche_api::SansNoeuds),
            sauvegardes: self.copies.clone(),
            copies: Arc::default(),
            disques: Arc::new(ruche_api::SansDisques),
            images: self.images.clone(),
            journal: self.dir.path().to_owned(),
            sessions: self.sessions.clone(),
            refusals: Refusals::new(20, std::time::Duration::from_secs(3)),
            state: self.state.clone(),
            audit: self.trail.clone(),
            sealer,
            resolve: Arc::new(move |_uid, _gid| identity.clone()),
            // Refuse tout service nommé « refuse », en lisant l'état.
            validate: Arc::new(|store, o| match o {
                ruche_config::Object::Service(s) if s.name.as_str() == "refuse" => {
                    let n = store.list(ruche_config::Kind::Service, None).len();
                    let mut d =
                        ruche_config::Diagnostic::error("R0701", format!("refusé ({n} services)"));
                    d.help = Some("aide de test".into());
                    vec![d]
                }
                _ => vec![],
            }),
        }
    }
}

pub async fn start(identity: Identity, locked: bool) -> Env {
    start_with(identity, locked, |t| t).await
}

pub async fn start_with(
    identity: Identity,
    locked: bool,
    wrap: impl FnOnce(Arc<dyn Trail>) -> Arc<dyn Trail>,
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(
        StateNode::open(&dir.path().join("state"), 1, Options::default())
            .await
            .unwrap(),
    );
    let audit = dir.path().join("audit.log");
    let local = Arc::new(ruche_state::Local::ouvrir(dir.path(), &state.read()).unwrap());
    let trail = wrap(
        FileTrail::open(&audit, state.clone(), local.clone())
            .await
            .unwrap(),
    );
    let clock = Arc::new(AtomicU64::new(NOW));
    let mut env = Env {
        temoin: false.into(),
        acces: {
            let c = clock.clone();
            ruche_api::Acces::with_clock(Arc::new(move || c.load(SeqCst)))
        },
        dir,
        socket: PathBuf::new(),
        audit,
        local,
        state,
        trail,
        clock,
        debugger: Arc::default(),
        sessions: Arc::default(),
        operator: Arc::default(),
        images: Arc::default(),
        copies: Arc::default(),
    };
    env.socket = env.listen("api", env.trail.clone(), identity, locked);
    env
}

pub fn admin() -> Identity {
    Identity {
        name: "uid:0".into(),
        roles: vec![RoleBinding {
            role: Role::PlatformAdmin,
            scope: "plateforme".parse().unwrap(),
        }],
        ..Identity::default()
    }
}

pub fn member(scope: &str) -> Identity {
    Identity {
        name: "uid:1000".into(),
        roles: vec![RoleBinding {
            role: Role::Member,
            scope: scope.parse().unwrap(),
        }],
        ..Identity::default()
    }
}

pub async fn apply(c: &ApiClient, file: &str, body: &str) -> (u16, Value) {
    let (status, bytes) = c
        .request(
            "POST",
            "/v1/apply",
            Some(body.as_bytes().to_vec()),
            &[("x-ruche-file", file)],
        )
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

pub fn droit(ns: &str, rights: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"droit\"\nname = \"alice-x\"\nnamespace = \"{ns}\"\npersonne = \"alice\"\ndroits = [{rights}]\n"
    )
}

pub fn alice() -> Identity {
    Identity {
        name: "alice".into(),
        person: Some("alice".parse().unwrap()),
        ..Identity::default()
    }
}

pub async fn call(c: &ApiClient, method: &str, path: &str, body: Value) -> (u16, Value) {
    let (s, b) = c
        .request(method, path, Some(body.to_string().into_bytes()), &[])
        .await
        .unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

pub fn code_of(secret_b32: &str, t: u64) -> String {
    let k = data_encoding::BASE32_NOPAD
        .decode(secret_b32.as_bytes())
        .unwrap();
    format!("{:06}", ruche_debug::totp::totp(&k, t))
}

/// Invite et enrôle alice ; renvoie son secret.
pub async fn enrol(admin: &ApiClient, alice: &ApiClient) -> String {
    let (s, v) = call(admin, "POST", "/v1/mfa/alice/invitation", Value::Null).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = call(
        alice,
        "POST",
        "/v1/mfa/enrolement",
        serde_json::json!({ "invitation": v["code"] }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let secret = v["secret"].as_str().unwrap().to_owned();
    let code = code_of(&secret, NOW);
    let (s, v) = call(
        alice,
        "POST",
        "/v1/mfa/confirmation",
        serde_json::json!({ "code": code }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    secret
}

pub const ALICE: &str = "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n";

/// Audit dont l'écriture échoue toujours (disque plein).
pub struct Broken(pub Arc<dyn Trail>);

impl Trail for Broken {
    fn record(&self, _: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async { Err(TrailError::Write("disque plein".into())) })
    }
    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        self.record(e)
    }
    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError> {
        self.0.visit(f)
    }
}

/// Tâche de `a/x`, tous les quarts d'heure.
pub fn tache_toml(name: &str) -> String {
    let s = service_toml("a/x", name).replace("kind = \"service\"", "kind = \"tache\"");
    let sans_sonde = s.split("[probe]").next().unwrap_or(&s);
    format!("{sans_sonde}[horaire]\ntoutes_les = \"15m\"\n")
}
