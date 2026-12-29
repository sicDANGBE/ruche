//! Débogage vu du nœud : lance les sessions et relaie leur terminal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use ruche_api::{
    Debugger, Live, Net, OpenError, Running, SESSION_MEMORY, SessionSpec, SignalError,
};
use ruche_config::EnvValue;
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use ruche_debug::ps::Proc;
use ruche_debug::trame::Trame;
use ruche_net::link;
use ruche_reconcile::{SecretError, Secrets};
use ruche_runtime::Garde;
use ruche_runtime::debug::{Console, DebugRuntime, EndReason, Terminal};
use ruche_runtime::spec::{ContainerConfig, SECRETS_DIR, UidRange};
use rustix::process::Signal;
use tokio::sync::mpsc;

use crate::capture;
use crate::driver::{DebugTarget, RuntimeDriver, Twin, proxy_env};
use crate::keyring::SecretReader;

/// Plafonds d'une session.
const CPU: Cpu = Cpu(250);
const MEMORY: Memory = Memory(SESSION_MEMORY);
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
            ruche_journal::info!("session de débogage {s} d'un démon précédent effacée");
        }
        driver.release_old_sessions().await;
        Ok(Arc::new(NodeDebugger {
            driver,
            secrets,
            rt,
        }))
    }

    /// Borne les journaux des applications et de leurs copies.
    pub fn trim_logs(&self) -> Vec<String> {
        let mut failed = self.driver.trim_logs();
        failed.extend(self.rt.trim_logs());
        failed
    }

    fn secret(&self, ns: &NamespacePath, name: &Name) -> Result<String, String> {
        self.secrets.resolve(ns, name).map_err(|e| match e {
            SecretError::Locked => "Ruche est verrouillé, lancez `ruche unlock`".into(),
            SecretError::Awaited => "cette machine n'a pas encore reçu ses secrets".into(),
            SecretError::Missing => format!("secret `{name}` absent"),
        })
    }

    /// Lance la copie du service, chaque secret remplacé. Un secret sans
    /// remplaçant arrête tout : sa vraie valeur n'est jamais lue ici.
    async fn copy(
        &self,
        s: &SessionSpec,
        replaced: &BTreeMap<Name, Name>,
        range: UidRange,
        net: (&Path, &Twin),
    ) -> Result<(DebugTarget, Garde), String> {
        let svc = &s.service;
        let svc = &svc
            .with_configs(|n| self.secrets.config(&svc.namespace, n))
            .map_err(|e| e.to_string())?;
        let value = |real: &Name| {
            let name = replaced
                .get(real)
                .ok_or_else(|| format!("secret `{real}` sans remplaçant"))?;
            self.secret(&svc.namespace, name)
        };
        let env = svc.env.iter().map(|(k, v)| {
            Ok(match v {
                EnvValue::Plain(p) => (k.clone(), p.clone()),
                EnvValue::Secret(n) => (k.clone(), value(n)?),
            })
        });
        let env = env.collect::<Result<Vec<_>, String>>()?;
        let files = svc
            .secret_files
            .iter()
            .map(|(n, path)| Ok((path.clone(), value(n)?)));
        let files = files.collect::<Result<Vec<_>, String>>()?;
        let dir = self.rt.dir(&s.instance);
        let (spec, secret) = self
            .driver
            .copy(&s.id, &s.instance, &dir, svc, range, net, &env, &files)
            .await?;
        let garde = self
            .rt
            .copy(&spec, secret, s.ttl + GUARD)
            .await
            .map_err(text)?;
        let target = self.driver.target_of(spec, &dir, net.0.to_owned());
        Ok((target, garde))
    }

    async fn launch(&self, s: &SessionSpec) -> Result<Opened, String> {
        let ns = &s.service.namespace;
        let mut files = Vec::new();
        for name in &s.secrets {
            files.push((format!("{SECRETS_DIR}/{name}"), self.secret(ns, name)?));
        }
        let mut env = s.env.clone();
        if !env.iter().any(|(k, _)| k == "TERM") {
            env.push(("TERM".into(), "xterm".into()));
        }
        let (image, layers) = self.driver.debug_tools(ns, &s.tools).await?;
        // Le premier téléchargement des outils peut durer plus que la clé.
        let left = s.left(Instant::now()).ok_or(
            "la clé de traçage a expiré pendant la préparation des outils ; relancez, ils sont \
             maintenant sur le nœud",
        )?;
        let range = match s.trace {
            // Le traceur entre dans l'espace d'utilisateurs de l'instance.
            Some(_) => self.driver.range(&s.instance)?,
            None => self.driver.session_range(&s.id).await?,
        };
        let mut copy = None;
        let mut target = match s.copy {
            Some(_) => None,
            None => Some(self.driver.debug_target(&s.instance)?),
        };
        if let Net::Jumeau { packages } = s.net {
            let (netns, twin) = self.driver.twin(ns, &s.id, packages).await?;
            if let Some(replaced) = &s.copy {
                let (t, garde) = self.copy(s, replaced, range, (&netns, &twin)).await?;
                target = Some(t);
                copy = Some(garde);
            }
            if let Some(t) = &mut target {
                t.netns = netns;
            }
            // Les services du projet ne sont pas joignables par leur nom court
            // à travers le proxy : ils sont dans `NO_PROXY`.
            let voisins = self.driver.service_names(ns);
            let declared = env.iter().map(|(k, _)| k.as_str());
            let proxy = proxy_env(twin.gateway, &voisins, declared);
            env.extend(proxy);
        }
        let tracer = s.copy.is_some() || s.trace.is_some();
        // Un traceur n'écrit que dans `/tmp`.
        if tracer && !env.iter().any(|(k, _)| k == "HOME") {
            env.push(("HOME".into(), "/tmp".into()));
        }
        let target = target.ok_or("une copie demande un réseau jumeau")?;
        // La garde ne sert que si le démon n'a pas fermé lui-même.
        let (rt, id, ttl) = (self.rt.clone(), s.id.clone(), left + GUARD);
        let hostname = format!("debug-{}", s.service.name);
        let (mut spec, secret) = tokio::task::spawn_blocking(move || {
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
        if s.copy.is_some() {
            let Some(join) = self.rt.join(&s.instance) else {
                return Err(self.copy_end(&s.instance));
            };
            spec.trace_copy(join);
        }
        if s.trace.is_some() {
            spec.trace(self.driver.join(&s.instance).ok_or(STOPPED)?);
            whole_lines(&mut spec.base.args);
        }
        let console = match self.rt.open(spec, secret, s.trace.clone()).await {
            Ok(c) => c,
            Err(_) if s.copy.is_some() && !self.alive(s) => {
                return Err(self.copy_end(&s.instance));
            }
            Err(e) => return Err(text(e)),
        };
        let term = Terminal::new(&console).map_err(|e| e.to_string())?;
        if s.trace.is_some() {
            // La ligne est déjà à l'écran du poste, qui l'a saisie.
            let _ = console.echo_off();
        }
        Ok(Opened {
            _console: console,
            term,
            _copy: copy,
        })
    }

    /// Pourquoi une copie s'est arrêtée, avec ses dernières lignes.
    fn copy_end(&self, id: &str) -> String {
        let code = match self.rt.ended(id) {
            Some(EndReason::Exited(c)) => format!("code {c}"),
            _ => "tuée".into(),
        };
        let out = ruche_runtime::journal::tail(&self.rt.log(id), crate::driver::LAST_WORDS);
        let out = String::from_utf8_lossy(&out);
        let mut last: Vec<&str> = out.lines().rev().take(5).collect();
        last.reverse();
        let mut end = format!("la copie s'est arrêtée ({code})");
        for l in last {
            end.push_str("\n  | ");
            end.extend(l.chars().filter(|c| !c.is_control()).take(200));
        }
        end
    }

    /// Laisse les outils lâcher l'instance : tués net, ils y laisseraient
    /// leurs points d'arrêt.
    async fn detach(&self, s: &SessionSpec) {
        for signal in [Signal::INT, Signal::TERM] {
            self.rt.signal(&s.id, signal);
            for _ in 0..DETACH_TRIES {
                if !self.driver.traced(&s.instance) {
                    return;
                }
                tokio::time::sleep(DETACH / DETACH_TRIES / 2).await;
            }
        }
    }

    async fn close(&self, s: &SessionSpec) {
        if s.trace.is_some() {
            self.detach(s).await;
        }
        // La session d'abord : elle regarde la racine de la copie.
        for id in [Some(&s.id), s.copy.as_ref().map(|_| &s.instance)] {
            let Some(id) = id else { continue };
            if let Err(e) = self.rt.close(id).await {
                ruche_journal::error!("fermeture de {id} : {}", text(e));
            }
        }
        if s.trace.is_some() {
            self.driver.resume(&s.instance);
        }
        self.driver.release_session(&s.id).await;
    }

    fn alive(&self, s: &SessionSpec) -> bool {
        match s.copy {
            Some(_) => self.rt.join(&s.instance).is_some(),
            None => self.driver.alive(&s.instance),
        }
    }

    /// Relaie le terminal jusqu'à la fin, nettoie, puis annonce la clôture.
    async fn attend(
        self,
        s: SessionSpec,
        opened: Opened,
        input: mpsc::Receiver<Trame>,
        output: mpsc::Sender<Trame>,
    ) {
        let term = &opened.term;
        if s.trace.is_some() {
            let avis = format!(
                "traçage de `{}` : ses secrets deviennent visibles ici. Chaque ligne et chaque \
                 programme sont inscrits à l'audit. En pause, elle ne reçoit plus de \
                 visiteurs, et Ruche la remplace après 5 minutes, ou après le `relance_apres` de \
                 sa sonde.",
                s.instance
            );
            let _ = output.send(Trame::Avis(avis)).await;
        }
        let stopped = async {
            while self.alive(&s) {
                tokio::time::sleep(WATCH).await;
            }
        };
        let raison = tokio::select! {
            // Le programme est sorti : son code est connu juste après.
            () = display(term, &output) => None,
            () = self.exited(&s.id) => None,
            () = typing(term, input) => Some("fermée depuis le poste"),
            () = expiry(s.left(Instant::now()).unwrap_or_default(), &output) => Some("durée écoulée"),
            () = stopped => Some(STOPPED),
        };
        let (raison, code) = match raison {
            Some(r) => (r, 1),
            None => match self.exit(&s.id).await {
                Some(EndReason::Exited(c)) => ("terminée", c),
                // La session vivait dans l'espace de processus de la copie.
                _ if !self.alive(&s) => (STOPPED, 1),
                _ => ("tuée : plus de 128 Mio de mémoire, sans doute", 1),
            },
        };
        let raison = match s.copy {
            Some(_) if raison == STOPPED => self.copy_end(&s.instance),
            _ => raison.to_owned(),
        };
        // La garde tue la session dès qu'on la lâche : après `close` seulement,
        // qui laisse les outils se détacher. Un outil bloqué sur un terminal
        // plein ne le ferait pas : on continue de le vider.
        tokio::select! {
            () = self.close(&s) => {}
            () = drain(term) => {}
        }
        drop(opened);
        let _ = output.send(Trame::Cloture { raison, code }).await;
    }

    async fn gone(&self, instance: &str) {
        while self.driver.alive(instance) {
            tokio::time::sleep(WATCH).await;
        }
    }

    /// Rend la main quand le programme de la session est sorti, même s'il a
    /// laissé derrière lui de quoi tenir le terminal ouvert.
    async fn exited(&self, id: &str) {
        while !matches!(self.rt.ended(id), Some(EndReason::Exited(_))) {
            tokio::time::sleep(WATCH).await;
        }
        // Le temps d'afficher ses derniers mots.
        tokio::time::sleep(WATCH / 2).await;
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

/// Session lancée.
struct Opened {
    /// Avec sa garde : la lâcher tue la session.
    _console: Console,
    term: Terminal,
    /// Garde de la copie.
    _copy: Option<Garde>,
}

const STOPPED: &str = "l'instance déboguée s'est arrêtée";
/// Temps laissé aux outils pour lâcher l'instance.
const DETACH: Duration = Duration::from_secs(5);
const DETACH_TRIES: u32 = 25;

/// Une ligne part entière, déjà inscrite : l'éditeur de ligne de bash la
/// réafficherait et la changerait.
fn whole_lines(args: &mut Vec<String>) {
    let bash = args
        .first()
        .is_some_and(|a| Path::new(a).file_name().is_some_and(|n| n == "bash"));
    if bash {
        args.insert(1, "--noediting".into());
    }
}

/// Une ligne de `/proc/meminfo`, en octets.
pub(crate) fn meminfo(text: &str, name: &str) -> Option<u64> {
    let l = text
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
    let kib: u64 = l.trim().strip_suffix(" kB")?.trim().parse().ok()?;
    Some(kib * 1024)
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

/// Jette ce que la session affiche encore.
async fn drain(term: &Terminal) {
    let mut buf = vec![0u8; 4096];
    while let Ok(1..) = term.read(&mut buf).await {}
    std::future::pending().await
}

/// Saisie du poste vers la session ; rend la main quand le poste part.
async fn typing(term: &Terminal, mut input: mpsc::Receiver<Trame>) {
    while let Some(t) = input.recv().await {
        let bytes = match t {
            Trame::Donnees(d) => d,
            Trame::Interruption => b"\x03".to_vec(),
            // Le premier Ctrl-D vide la ligne en cours, le second finit la saisie.
            Trame::Fin => b"\x04\x04".to_vec(),
            Trame::Taille { cols, rows } => {
                let _ = term.resize(cols, rows);
                continue;
            }
            Trame::Ligne(_) | Trame::Avis(_) | Trame::Cloture { .. } => continue,
        };
        // Un terminal que personne ne lit se remplit : une révocation ou un
        // départ du poste ne doivent pas attendre qu'il se vide.
        let left = async {
            while !input.is_closed() {
                tokio::time::sleep(WATCH / 4).await;
            }
        };
        tokio::select! {
            biased;
            // Une écriture qui échoue annonce la fin de la session, vue par
            // `display`.
            _ = term.write_all(&bytes) => {}
            () = left => return,
        }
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

    fn memory_available(&self) -> Option<u64> {
        meminfo(
            &std::fs::read_to_string("/proc/meminfo").ok()?,
            "MemAvailable",
        )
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
            let opened = match self.launch(&s).await {
                Ok(o) => o,
                Err(e) => {
                    self.close(&s).await;
                    return Err(OpenError(e));
                }
            };
            let (input, rx) = mpsc::channel(QUEUE);
            let (tx, output) = mpsc::channel(QUEUE);
            tokio::spawn(self.clone().attend(s, opened, rx, tx));
            Ok(Live { input, output })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_reads_whole_lines() {
        let run = |a: &[&str]| {
            let mut v: Vec<String> = a.iter().map(|s| (*s).to_owned()).collect();
            whole_lines(&mut v);
            v.join(" ")
        };
        assert_eq!(run(&["/bin/bash", "-l"]), "/bin/bash --noediting -l");
        assert_eq!(run(&["/bin/sh"]), "/bin/sh");
    }

    /// Un programme qui ne lit rien sature le terminal : le départ du poste
    /// doit se voir quand même.
    #[tokio::test]
    async fn full_terminal_does_not_hide_disconnect() {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, vec![]).unwrap();
        let slave = std::fs::File::open(name.to_str().unwrap()).unwrap();
        let mut raw = tcgetattr(&slave).unwrap();
        raw.make_raw();
        tcsetattr(&slave, OptionalActions::Now, &raw).unwrap();
        let term = Terminal::new(&master).unwrap();
        let (tx, rx) = mpsc::channel(QUEUE);
        tx.send(Trame::Donnees(vec![b'x'; 60_000])).await.unwrap();
        let end = typing(&term, rx);
        tokio::pin!(end);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut end).await;
        assert!(early.is_err(), "le terminal devait être saturé");
        drop(tx);
        let seen = tokio::time::timeout(Duration::from_secs(3), end).await;
        assert!(seen.is_ok(), "départ jamais vu");
    }

    #[test]
    fn reads_meminfo() {
        let m = "MemTotal:  2048 kB\nMemFree:  10 kB\nMemAvailable:   1024 kB\n";
        assert_eq!(meminfo(m, "MemAvailable"), Some(1024 * 1024));
        assert_eq!(meminfo(m, "MemTotal"), Some(2048 * 1024));
        assert_eq!(meminfo("MemTotal: 1 kB\n", "MemAvailable"), None);
    }
}
