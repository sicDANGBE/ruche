//! Journal d'audit du démon : local, plus une copie des traces hors du nœud
//! pour les namespaces qui ont une section `[trace]`.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{FileTrail, Kept, Trail, TrailError, scope};
use ruche_audit::copie::{Destination, Lock, S3};
use ruche_audit::{AuditEntry, AuditError, LoggedEntry, Outcome, VerifyReport};
use ruche_config::TraceCopy;
use ruche_core::NamespacePath;
use ruche_reconcile::{SecretError, Secrets};
use ruche_state::StateNode;
use rustls::ClientConfig;

use crate::keyring::SecretReader;

/// Destination d'un namespace, avec celui qui la déclare.
type Declared = (NamespacePath, TraceCopy);

/// Vrai pour les entrées qui racontent un traçage : les seules envoyées.
fn traced(action: &str) -> bool {
    action.starts_with("trace-") || action == "debug-cle"
}

/// Journal local, doublé pour les traces.
pub struct CopiedTrail {
    file: Arc<FileTrail>,
    state: Arc<StateNode>,
    secrets: SecretReader,
    allowed: fn(IpAddr) -> bool,
    /// Autorités du système, lues à la première copie.
    tls: OnceLock<Arc<ClientConfig>>,
    /// Protection obtenue au dernier envoi, par destination.
    seen: Mutex<BTreeMap<NamespacePath, (TraceCopy, Lock)>>,
}

impl CopiedTrail {
    /// Copie vers des adresses publiques seulement.
    pub fn new(file: Arc<FileTrail>, state: Arc<StateNode>, secrets: SecretReader) -> Self {
        CopiedTrail {
            file,
            state,
            secrets,
            allowed: ruche_proxy::egress::is_public,
            tls: OnceLock::new(),
            seen: Mutex::default(),
        }
    }

    /// Section `[trace]` du namespace le plus proche qui en a une.
    fn declared(&self, ns: &NamespacePath) -> Option<Declared> {
        self.state
            .read()
            .chain(ns)
            .into_iter()
            .rev()
            .find_map(|n| Some((n.path, n.trace?)))
    }

    fn tls(&self) -> Result<Arc<ClientConfig>, String> {
        if let Some(t) = self.tls.get() {
            return Ok(t.clone());
        }
        let t = Arc::new(ruche_proxy::certs::client_tls(&[])?);
        Ok(self.tls.get_or_init(|| t).clone())
    }

    fn storage(&self, (ns, t): &Declared) -> Result<S3, String> {
        let secret = self.secrets.resolve(ns, &t.secret).map_err(|e| {
            let why = match e {
                SecretError::Missing => "absent",
                SecretError::Awaited => "réservé aux machines de confiance",
                SecretError::Locked => "illisible tant que Ruche est verrouillé",
            };
            format!("secret `{}` de `{ns}` {why}", t.secret)
        })?;
        let dest = Destination {
            url: t.url.clone(),
            region: t.region.clone(),
            key_id: t.key_id.clone(),
            secret: secret.into(),
            retention: Duration::from_secs(u64::from(t.retention_days) * 86_400),
        };
        S3::new(dest, self.tls()?, self.allowed).map_err(|e| e.to_string())
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, BTreeMap<NamespacePath, (TraceCopy, Lock)>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn copy(
        &self,
        to: Declared,
        ns: &NamespacePath,
        opening: bool,
        seq: u64,
        line: &str,
    ) -> Result<(), String> {
        let s3 = self.storage(&to)?;
        let sent = s3.put_locked(ns, seq, line.as_bytes()).await;
        let mut lock = sent.map_err(|e| e.to_string())?;
        // Une relecture par session suffit à démasquer un verrou ignoré.
        if opening && lock != Lock::Aucun && !s3.confirmed(ns, seq).await {
            lock = Lock::Aucun;
        }
        self.seen().insert(to.0, (to.1, lock));
        Ok(())
    }
}

impl Trail for CopiedTrail {
    fn record(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        self.file.record(e)
    }

    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async move {
            let ns = scope(&e.target);
            // Un compte sans fiche ne peut rien tracer : ses refus restent ici.
            let stranger = e.outcome == Outcome::Refus && e.actor.starts_with("uid:");
            let copied = traced(&e.action) && !stranger;
            let to = copied.then(|| self.declared(&ns)).flatten();
            let Some(to) = to else {
                return self.file.commit(e).await;
            };
            let opening = e.action == "trace-ouverture";
            let (seq, line) = self.file.commit_line(e).await?;
            let sent = self.copy(to, &ns, opening, seq, &line).await;
            sent.map_err(TrailError::Copy)?;
            Ok(seq)
        })
    }

    fn kept(&self, ns: &NamespacePath) -> Kept {
        let Some((from, t)) = self.declared(ns) else {
            return Kept::Locale;
        };
        match self.seen().get(&from) {
            Some((of, Lock::Aucun)) if *of == t => Kept::SansVerrou,
            Some((of, Lock::Conformite { .. })) if *of == t => Kept::Verrouillee {
                jours: t.retention_days,
            },
            _ => Kept::Configuree,
        }
    }

    fn fichier(&self) -> Option<(std::path::PathBuf, u64)> {
        self.file.fichier()
    }

    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError> {
        self.file.visit(f)
    }
}

#[cfg(test)]
#[path = "../tests/common/s3.rs"]
mod s3;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyring::{Keyring, init_keys};
    use ruche_api::Sealer;
    use ruche_config::{Object, SecretSource};
    use ruche_state::{Command, Options};

    use super::s3::{FakeS3, LockMode};

    struct Env {
        dir: tempfile::TempDir,
        trail: CopiedTrail,
        s3: FakeS3,
    }

    impl Env {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (raft, log) = (dir.path().join("state"), dir.path().join("audit.log"));
            let state = StateNode::open(&raft, 1, Options::default());
            let state = Arc::new(state.await.unwrap());
            let (shares, check) = init_keys(&state).await.unwrap();
            let path = dir.path().join("master.check");
            check.save(&path).unwrap();
            let ring = Keyring::new(state.clone(), path, ruche_reprise::Reserve::aucune());
            ring.unlock(&[shares[0].to_text(), shares[1].to_text()])
                .unwrap();
            let s3 = FakeS3::start().await;
            let local = ruche_state::Local::ouvrir(dir.path(), &state.read()).unwrap();
            let file = FileTrail::open(&log, state.clone(), Arc::new(local));
            let file = file.await.unwrap();
            let mut trail = CopiedTrail::new(file, state.clone(), SecretReader(ring.clone()));
            trail.allowed = |_| true;
            let _ = trail.tls.set(s3.tls());
            let me = Env { dir, trail, s3 };
            me.put(&format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"a\"\nnamespace = \"plateforme\"\n[trace]\nurl = \"{}\"\nregion = \"r\"\nidentifiant = \"k\"\nsecret = \"s3-trace\"\n",
                me.s3.url("seau")
            ))
            .await;
            me.put("api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"x\"\nnamespace = \"a\"\n")
                .await;
            // Chiffré comme le fait l'API.
            let toml = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"s3-trace\"\nnamespace = \"a\"\nvaleur = \"cle\"\n";
            let mut o = ruche_config::load(std::path::Path::new("t"), toml)
                .unwrap()
                .object;
            let key = o.key();
            ring.prepare(&key.namespace).await.unwrap();
            if let Object::Secret(s) = &mut o {
                s.source = ring.seal(&key, b"cle").unwrap();
                assert!(matches!(s.source, SecretSource::Sealed { .. }));
            }
            state.write(Command::Put(Box::new(o))).await.unwrap();
            me
        }

        async fn put(&self, toml: &str) {
            let o = ruche_config::load(std::path::Path::new("t"), toml).unwrap();
            let c = Command::Put(Box::new(o.object));
            self.trail.state.write(c).await.unwrap();
        }

        async fn say(&self, action: &str, target: &str) -> Result<u64, TrailError> {
            let e = AuditEntry {
                at: std::time::SystemTime::now(),
                actor: "alice".into(),
                action: action.into(),
                target: target.into(),
                outcome: Outcome::Ok,
                details: None,
            };
            self.trail.commit(e).await
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("audit.log")).unwrap()
        }
    }

    const WEB: &str = "service/a/x/web";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn entry_sent_before_session_opens() {
        let e = Env::new().await;
        let ns = "a/x".parse().unwrap();
        assert_eq!(e.trail.kept(&ns), Kept::Configuree);
        // Le namespace `a/x` hérite de la destination de `a`.
        let seq = e.say("trace-ouverture", WEB).await.unwrap();
        let sent = &e.s3.objects()[&format!("/seau/a/x/{seq:020}.json")];
        let sent = String::from_utf8(sent.clone()).unwrap();
        assert!(e.log().ends_with(&sent), "la même ligne, chaînage compris");
        assert!(sent.contains("\"hash\""), "{sent}");
        assert_eq!(e.trail.kept(&ns), Kept::Verrouillee { jours: 365 });
        assert_eq!(e.trail.kept(&"b/x".parse().unwrap()), Kept::Locale);
        // Une destination propre au projet passe avant celle du dessus.
        e.put(&format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"y\"\nnamespace = \"a\"\n[trace]\nurl = \"{}\"\nregion = \"r\"\nidentifiant = \"k\"\nsecret = \"s3-trace\"\n",
            e.s3.url("projet")
        ))
        .await;
        let own = e.say("trace-ligne", "service/a/y/web").await.unwrap_err();
        assert!(own.to_string().contains("de `a/y` absent"), "{own}");
        // Un verrou ignoré en silence se voit dès l'ouverture suivante.
        e.s3.set(|m| m.lock = LockMode::Ignore);
        e.say("trace-ouverture", WEB).await.unwrap();
        assert_eq!(e.trail.kept(&ns), Kept::SansVerrou);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_tracing_entries_sent() {
        let e = Env::new().await;
        for a in ["debug-ouverture", "debug-revocation", "apply"] {
            e.say(a, WEB).await.unwrap();
        }
        e.say("trace-ligne", "service/b/x/web").await.unwrap();
        assert!(e.s3.seen().is_empty());
        for a in ["debug-cle", "trace-ligne", "trace-programme", "trace-fin"] {
            e.say(a, WEB).await.unwrap();
        }
        assert_eq!(e.s3.objects().len(), 4);
    }

    /// Un compte local inconnu ne fait rien envoyer hors du nœud.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refusal_of_a_stranger_stays_here() {
        let e = Env::new().await;
        let say = |actor: &str| AuditEntry {
            at: std::time::SystemTime::now(),
            actor: actor.into(),
            action: "debug-cle".into(),
            target: WEB.into(),
            outcome: Outcome::Refus,
            details: None,
        };
        e.trail.commit(say("uid:1000")).await.unwrap();
        assert!(e.s3.seen().is_empty());
        assert!(e.log().contains("uid:1000"));
        e.trail.commit(say("alice")).await.unwrap();
        assert_eq!(e.s3.objects().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lost_destination_closes_session() {
        let e = Env::new().await;
        e.say("trace-ouverture", WEB).await.unwrap();
        e.s3.set(|m| m.status = 500);
        // La session se ferme sur toute erreur du journal.
        let r = e.say("trace-ligne", WEB).await;
        assert!(matches!(r, Err(TrailError::Copy(_))), "{r:?}");
        assert!(e.log().contains("trace-ligne"), "inscrite ici quand même");
        // Le reste de Ruche n'en dépend pas.
        e.say("apply", WEB).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn internal_destination_and_missing_secret_refused() {
        let mut e = Env::new().await;
        e.trail.allowed = ruche_proxy::egress::is_public;
        let r = e.say("trace-ouverture", WEB).await.unwrap_err();
        assert!(r.to_string().contains("adresse interne"), "{r}");
        let key = "s3-trace".parse().unwrap();
        let key = ruche_config::ObjectKey {
            kind: ruche_config::Kind::Secret,
            namespace: "a".parse().unwrap(),
            name: key,
        };
        e.trail.state.write(Command::Delete(key)).await.unwrap();
        let r = e.say("trace-ouverture", WEB).await.unwrap_err();
        assert!(r.to_string().contains("s3-trace"), "{r}");
    }
}
