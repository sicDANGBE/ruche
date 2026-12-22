//! Débogage vu du nœud : lance les sessions et relaie leur terminal.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{Debugger, Live, Net, OpenError, Running, SessionSpec, SignalError};
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use ruche_debug::ps::Proc;
use ruche_debug::trame::Trame;
use ruche_net::link;
use ruche_proxy::egress::EGRESS_PORT;
use ruche_reconcile::{SecretError, Secrets};
use ruche_runtime::debug::{Console, DebugRuntime, EndReason, Terminal};
use ruche_runtime::spec::{ContainerConfig, SECRETS_DIR};
use tokio::sync::mpsc;

use crate::capture;
use crate::driver::RuntimeDriver;
use crate::keyring::SecretReader;

/// Plafonds d'une session.
const CPU: Cpu = Cpu(250);
const MEMORY: Memory = Memory(128 * 1024 * 1024);
/// Marge laissée au démon pour fermer avant la garde.
const GUARD: Duration = Duration::from_secs(10);
/// Trames en attente dans chaque sens.
const QUEUE: usize = 64;
/// Rythme de surveillance de l'instance déboguée.
const WATCH: Duration = Duration::from_secs(1);
/// Avis avant la fin d'une session.
const LAST_CALL: Duration = Duration::from_secs(60);

/// Débogage des instances de ce nœud.
#[derive(Debug, Clone)]
pub struct NodeDebugger {
    driver: RuntimeDriver,
    secrets: SecretReader,
    rt: DebugRuntime,
}

fn text(e: ruche_runtime::RuntimeError) -> String {
    format!("error[{}]: {e}", e.code())
}

/// cgroup des sessions, à côté de celui des applications : leur poids
/// minimal se compare à toutes les applications réunies.
fn cgroup(apps: &Path) -> PathBuf {
    let mut p = apps.as_os_str().to_owned();
    p.push("-debug");
    p.into()
}

impl NodeDebugger {
    /// Efface les sessions laissées par un démon précédent.
    pub async fn start(
        driver: RuntimeDriver,
        secrets: SecretReader,
        dir: &Path,
        apps: &Path,
    ) -> Result<Arc<Self>, String> {
        let helper = std::env::current_exe().map_err(|e| e.to_string())?;
        let rt = DebugRuntime::new(dir, cgroup(apps), helper).map_err(text)?;
        for s in rt.prepare().await.map_err(text)? {
            eprintln!("ruche : session de débogage {s} d'un démon précédent effacée");
        }
        driver.release_old_sessions().await;
        Ok(Arc::new(NodeDebugger {
            driver,
            secrets,
            rt,
        }))
    }

    async fn launch(&self, s: &SessionSpec) -> Result<(Console, Terminal), String> {
        let ns = &s.service.namespace;
        let mut files = Vec::new();
        for name in &s.secrets {
            let v = self.secrets.resolve(ns, name).map_err(|e| match e {
                SecretError::Locked => "Ruche est verrouillé, lancez `ruche unlock`".into(),
                SecretError::Missing => format!("secret `{name}` absent"),
            })?;
            files.push((format!("{SECRETS_DIR}/{name}"), v));
        }
        let mut env = s.env.clone();
        if !env.iter().any(|(k, _)| k == "TERM") {
            env.push(("TERM".into(), "xterm".into()));
        }
        let (image, layers) = self.driver.debug_tools(ns, &s.tools).await?;
        let mut target = self.driver.debug_target(&s.instance)?;
        let range = self.driver.session_range(&s.id).await?;
        if let Net::Jumeau { packages } = s.net {
            let (netns, twin) = self.driver.twin(ns, &s.id, packages).await?;
            target.netns = netns;
            // Le proxy ne prend que des tunnels : les adresses `http://` et
            // les services du projet n'y passent pas.
            let proxy = format!("http://{}:{EGRESS_PORT}", twin.gateway);
            let direct = "localhost,127.0.0.1,.internal".to_owned();
            for (k, v) in [
                ("HTTPS_PROXY", &proxy),
                ("https_proxy", &proxy),
                ("NO_PROXY", &direct),
                ("no_proxy", &direct),
            ] {
                if !env.iter().any(|(n, _)| n == k) {
                    env.push((k.into(), v.clone()));
                }
            }
        }
        // La garde ne sert que si le démon n'a pas fermé lui-même.
        let (rt, id, ttl) = (self.rt.clone(), s.id.clone(), s.ttl + GUARD);
        let hostname = format!("debug-{}", s.service.name);
        let (spec, secret) = tokio::task::spawn_blocking(move || {
            let cfg = ContainerConfig {
                id,
                hostname,
                image: &image,
                env,
                files,
                cpu: CPU,
                memory: MEMORY,
                volumes: vec![],
            };
            let cible = Some((target.rootfs.as_path(), target.volumes.as_slice()));
            rt.session(&cfg, &layers, range, Some(&target.netns), cible, ttl)
                .map(|(mut spec, secret)| {
                    spec.base.mounts.extend(target.etc);
                    (spec, secret)
                })
                .map_err(text)
        })
        .await
        .map_err(|e| e.to_string())??;
        let console = self.rt.open(spec, secret).await.map_err(text)?;
        let term = Terminal::new(&console).map_err(|e| e.to_string())?;
        Ok((console, term))
    }

    async fn close(&self, id: &str) {
        if let Err(e) = self.rt.close(id).await {
            eprintln!("ruche : fermeture de {id} : {}", text(e));
        }
        self.driver.release_session(id).await;
    }

    /// Relaie le terminal jusqu'à la fin, nettoie, puis annonce la clôture.
    async fn attend(
        self,
        s: SessionSpec,
        console: Console,
        term: Terminal,
        input: mpsc::Receiver<Trame>,
        output: mpsc::Sender<Trame>,
    ) {
        let raison = tokio::select! {
            // Le programme est sorti : son code est connu juste après.
            () = display(&term, &output) => None,
            () = typing(&console, &term, input) => Some("fermée depuis le poste"),
            () = expiry(s.ttl, &output) => Some("durée écoulée"),
            () = self.gone(&s.instance) => Some("l'instance déboguée s'est arrêtée"),
        };
        let (raison, code) = match raison {
            Some(r) => (r, 1),
            None => match self.exit(&s.id).await {
                Some(EndReason::Exited(c)) => ("terminée", c),
                _ => ("tuée : plus de 128 Mio de mémoire, sans doute", 1),
            },
        };
        drop((console, term));
        self.close(&s.id).await;
        let raison = raison.to_owned();
        let _ = output.send(Trame::Cloture { raison, code }).await;
    }

    async fn gone(&self, instance: &str) {
        while self.driver.alive(instance) {
            tokio::time::sleep(WATCH).await;
        }
    }

    async fn exit(&self, id: &str) -> Option<EndReason> {
        for _ in 0..40 {
            if let Some(e) = self.rt.ended(id) {
                return Some(e);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }
}

/// Affichage de la session vers le poste ; rend la main quand elle finit.
async fn display(term: &Terminal, output: &mpsc::Sender<Trame>) {
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n @ 1..) = term.read(&mut buf).await {
        if output
            .send(Trame::Donnees(buf[..n].to_vec()))
            .await
            .is_err()
        {
            return std::future::pending().await;
        }
    }
}

/// Saisie du poste vers la session ; rend la main quand le poste part.
async fn typing(console: &Console, term: &Terminal, mut input: mpsc::Receiver<Trame>) {
    while let Some(t) = input.recv().await {
        // Une écriture qui échoue annonce la fin de la session, vue par `display`.
        let _ = match t {
            Trame::Donnees(d) => term.write_all(&d).await,
            Trame::Interruption => term.write_all(b"\x03").await,
            // Le premier Ctrl-D vide la ligne en cours, le second finit la saisie.
            Trame::Fin => term.write_all(b"\x04\x04").await,
            Trame::Taille { cols, rows } => console.resize(cols, rows),
            Trame::Ligne(_) | Trame::Avis(_) | Trame::Cloture { .. } => Ok(()),
        };
    }
}

async fn expiry(ttl: Duration, output: &mpsc::Sender<Trame>) {
    let start = tokio::time::Instant::now();
    if ttl > LAST_CALL * 2 {
        tokio::time::sleep_until(start + ttl - LAST_CALL).await;
        let avis = Trame::Avis("la session se ferme dans une minute".into());
        let _ = output.try_send(avis);
    }
    tokio::time::sleep_until(start + ttl).await;
}

impl Debugger for NodeDebugger {
    fn running(&self, ns: &NamespacePath, service: &Name) -> Vec<Running> {
        self.driver.running(ns, service)
    }

    fn processes(&self, instance: &str) -> Vec<Proc> {
        self.driver.processes(instance)
    }

    fn quit(&self, instance: &str) -> Result<(), SignalError> {
        self.driver.quit(instance)
    }

    fn capture(&self, instance: &str, ttl: Duration) -> Result<Live, OpenError> {
        let sniffer = capture::open(&link::host_veth(instance))
            .map_err(|e| OpenError(format!("lien de `{instance}` : {e}")))?;
        let (input, mut rx) = mpsc::channel(QUEUE);
        let (tx, output) = mpsc::channel(QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let mut pump = {
            let (tx, stop) = (tx.clone(), stop.clone());
            tokio::task::spawn_blocking(move || capture::pump(&sniffer, &tx, &stop))
        };
        let (me, instance) = (self.clone(), instance.to_owned());
        tokio::spawn(async move {
            let left = async { while !matches!(rx.recv().await, None | Some(Trame::Fin)) {} };
            let (raison, early) = tokio::select! {
                () = left => ("arrêtée depuis le poste", None),
                () = tokio::time::sleep(ttl) => ("durée écoulée", None),
                () = me.gone(&instance) => ("l'instance s'est arrêtée", None),
                c = &mut pump => ("le lien de l'instance a disparu", Some(c)),
            };
            stop.store(true, Ordering::Relaxed);
            let count = match early {
                Some(c) => c,
                None => pump.await,
            };
            let count = count.unwrap_or_default();
            let avis = format!("{} trames, {} perdues", count.sent, count.lost);
            let _ = tx.send(Trame::Avis(avis)).await;
            let raison = raison.to_owned();
            let _ = tx.send(Trame::Cloture { raison, code: 0 }).await;
        });
        Ok(Live { input, output })
    }

    fn open(&self, s: SessionSpec) -> BoxFuture<'_, Result<Live, OpenError>> {
        Box::pin(async move {
            let (console, term) = match self.launch(&s).await {
                Ok(c) => c,
                Err(e) => {
                    self.close(&s.id).await;
                    return Err(OpenError(e));
                }
            };
            let (input, rx) = mpsc::channel(QUEUE);
            let (tx, output) = mpsc::channel(QUEUE);
            tokio::spawn(self.clone().attend(s, console, term, rx, tx));
            Ok(Live { input, output })
        })
    }
}
