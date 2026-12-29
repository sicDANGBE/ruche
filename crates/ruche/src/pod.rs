//! Conteneurs ajoutés d'une instance : lancés avant le principal, relancés
//! seuls, arrêtés après lui.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ruche_reconcile::Added;
use ruche_reconcile::plan::restart_delay;
use ruche_runtime::InstanceStatus;

use super::*;

/// Noms des conteneurs ajoutés, dans le dossier de l'instance.
const NAMES: &str = "conteneurs.json";
/// Entre deux essais, au lancement.
const ASK: Duration = Duration::from_millis(200);
/// En marche depuis ce temps, ses chutes passées sont oubliées.
const STEADY: Duration = Duration::from_secs(60);
/// Laissé aux conteneurs ajoutés quand le principal est déjà tombé.
pub(super) const LEFTOVER: Duration = Duration::from_secs(2);

/// Ce que le démon retient d'une instance à plusieurs conteneurs.
#[derive(Debug, Default)]
pub(super) struct Pod {
    /// Conteneur que le principal attend pour partir.
    waits: Option<String>,
    /// Arrêt demandé.
    stopping: bool,
    /// Chutes, par conteneur.
    falls: BTreeMap<String, Fall>,
}

#[derive(Debug)]
struct Fall {
    count: u32,
    /// Moment de la chute, ou de la relance.
    at: Instant,
    down: bool,
    why: String,
}

/// Identifiant d'un conteneur ajouté. Tiré de celui de l'instance, qui prend
/// déjà toute la longueur permise.
pub(super) fn added_id(instance: &str, name: &str) -> String {
    let h = blake3::hash(instance.as_bytes()).to_hex();
    format!("{}-{name}", &h[..12])
}

/// Un port répond-il à l'intérieur de ce réseau ? Un conteneur ajouté peut
/// n'écouter que sur `localhost`, et c'est mieux ainsi.
async fn answers(netns: PathBuf, addr: Ipv4Addr, port: u16) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Un fil à part : il change de réseau et ne doit plus servir ensuite.
    let run = move || {
        let inside = std::fs::File::open(netns)
            .is_ok_and(|ns| nix::sched::setns(ns, nix::sched::CloneFlags::CLONE_NEWNET).is_ok());
        let open = |ip: Ipv4Addr| {
            let to = SocketAddr::from((ip, port));
            std::net::TcpStream::connect_timeout(&to, Duration::from_secs(1)).is_ok()
        };
        let _ = tx.send(inside && (open(Ipv4Addr::LOCALHOST) || open(addr)));
    };
    let spawned = std::thread::Builder::new()
        .name("attente".into())
        .spawn(run);
    spawned.is_ok() && rx.await.unwrap_or(false)
}

impl RuntimeDriver {
    fn pods(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Pod>> {
        self.0.pods.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Conteneurs ajoutés d'une instance présente.
    pub(super) fn added(&self, id: &str) -> Vec<String> {
        let f = self.0.paths.instances.join(id).join(NAMES);
        let read = std::fs::read(f).ok();
        read.and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Conteneur que le principal de cette instance attend encore.
    pub(super) fn waits(&self, id: &str) -> Option<String> {
        self.pods().get(id)?.waits.clone()
    }

    /// Vrai tant qu'il reste quelque chose à lancer ou à arrêter dans cette
    /// instance : elle n'est pas finie, même si le principal l'est.
    pub(super) fn busy(&self, id: &str) -> bool {
        let pods = self.pods();
        pods.get(id)
            .is_some_and(|p| p.stopping || p.waits.is_some())
    }

    /// Prépare et lance un conteneur ajouté, ou le relance.
    async fn launch_added(&self, id: &str, a: &Added) -> Result<(), String> {
        let spec = &a.spec;
        let ns = &spec.namespace;
        let layers = self.layers(spec).await?;
        let (net, addr, range) = self.adresser(ns, id).await?;
        let owner = format!("{ns}/{}", spec.name);
        let root = self.0.paths.volumes.clone();
        let volumes = self.volumes(spec, root, owner, range, None).await?;
        let own = added_id(id, a.name.as_str());
        let rt = &self.0.annexes;
        // Relancé : son cgroup est vide, son journal reste.
        rt.stop(&own, Duration::ZERO).await.map_err(runtime_err)?;
        let dir = rt.prepare_instance(&own).map_err(runtime_err)?;
        rootfs::unmount_rootfs(&dir).map_err(runtime_err)?;
        let netns = link::netns_path(&self.0.paths.netns, id);
        let (cs, secret) = self
            .assemble(Build {
                id: &own,
                dir: &dir,
                spec,
                layers,
                range,
                volumes,
                owns: false,
                netns: &netns,
                addr,
                gateway: net.gateway,
                env: &a.env,
                files: &a.files,
            })
            .await?;
        self.placer(rt, &own, ns)?;
        rt.create(&cs, secret).await.map_err(runtime_err)?;
        let service = format!("{}/{}", service_prefix(ns, &spec.name), a.name);
        if let Err(e) = self.0.images.store.started(&service, &spec.image.digest) {
            ruche_journal::warn!("version de {own} non notée : {e}");
        }
        Ok(())
    }

    /// Lance les conteneurs ajoutés, puis le principal dès qu'ils sont prêts :
    /// à part, pour ne pas retenir les autres services.
    pub(super) async fn launch_pod(
        &self,
        id: &str,
        ns: &NamespacePath,
        dir: &Path,
        added: &[Added],
        main: (ContainerSpec, Confidentiel),
    ) -> Result<(), String> {
        let names: Vec<&str> = added.iter().map(|a| a.name.as_str()).collect();
        write_file(
            &dir.join(NAMES),
            &serde_json::to_string(&names).expect("sérialisable"),
        )?;
        let first = Pod {
            waits: names.first().map(|n| (*n).to_owned()),
            ..Pod::default()
        };
        self.pods().insert(id.to_owned(), first);
        for a in added {
            self.launch_added(id, a)
                .await
                .map_err(|e| format!("conteneur `{}` : {e}", a.name))?;
        }
        let (this, id, added) = (self.clone(), id.to_owned(), added.to_vec());
        let ns = ns.clone();
        tokio::spawn(async move {
            if this.ready(&id, &added).await {
                // Le quota a pu changer pendant l'attente, et son groupe partir.
                let done = match this.placer(&this.0.rt, &id, &ns) {
                    Ok(()) => this.0.rt.create(&main.0, main.1).await.map_err(runtime_err),
                    Err(e) => Err(e),
                };
                if let Err(e) = done {
                    ruche_journal::error!("instance {id} : {e}");
                    this.stopped().insert(id.clone());
                }
            }
            if let Some(p) = this.pods().get_mut(&id) {
                p.waits = None;
            }
        });
        Ok(())
    }

    /// Attend que chaque conteneur ajouté réponde, en relançant ceux qui
    /// tombent. Faux si l'instance doit s'arrêter avant.
    async fn ready(&self, id: &str, added: &[Added]) -> bool {
        let netns = link::netns_path(&self.0.paths.netns, id);
        let Some(addr) = self.addr(id) else {
            return false;
        };
        for a in added {
            loop {
                {
                    let mut pods = self.pods();
                    let Some(p) = pods.get_mut(id).filter(|p| !p.stopping) else {
                        return false;
                    };
                    p.waits = Some(a.name.to_string());
                }
                let up = self.watch(id, added).await.is_ok();
                let answered = match a.spec.ports.first() {
                    Some(port) => answers(netns.clone(), addr, *port).await,
                    None => true,
                };
                if up && answered {
                    break;
                }
                tokio::time::sleep(ASK).await;
            }
        }
        true
    }

    /// Relance ceux qui sont tombés, de plus en plus tard.
    pub(super) async fn watch(&self, id: &str, added: &[Added]) -> Result<(), String> {
        let mut out = Ok(());
        for a in added {
            if let Err(e) = self.watch_one(id, a).await {
                out = Err(e);
            }
        }
        out
    }

    async fn watch_one(&self, id: &str, a: &Added) -> Result<(), String> {
        let name = a.name.as_str();
        let own = added_id(id, name);
        let rt = &self.0.annexes;
        let why = match rt.status(&own) {
            InstanceStatus::Running(_) => {
                if let Some(p) = self.pods().get_mut(id) {
                    p.falls.retain(|n, f| n != name || f.at.elapsed() < STEADY);
                }
                return Ok(());
            }
            InstanceStatus::Exited(Some(code)) => format!("code {code}"),
            InstanceStatus::Exited(None) => "tué".to_owned(),
            // Sans cgroup, rien ne peut tourner : il n'est jamais parti.
            InstanceStatus::Unknown if rt.absent(&own) => "jamais lancé".to_owned(),
            InstanceStatus::Unknown => {
                return Err(format!("conteneur `{name}` : état illisible"));
            }
        };
        let (wait, why, new) = {
            let mut pods = self.pods();
            let falls = &mut pods.entry(id.to_owned()).or_default().falls;
            let f = falls.entry(name.to_owned()).or_insert(Fall {
                count: 0,
                at: Instant::now(),
                down: false,
                why: String::new(),
            });
            let new = !f.down;
            if new {
                *f = Fall {
                    count: f.count + 1,
                    at: Instant::now(),
                    down: true,
                    why,
                };
            }
            let wait = restart_delay(f.count).saturating_sub(f.at.elapsed());
            (wait, f.why.clone(), new)
        };
        if new {
            ruche_journal::warn!("conteneur `{name}` de {id} terminé, {why}");
            last_words(&rt.log_path(&own));
        }
        if !wait.is_zero() {
            let s = wait.as_secs_f32().ceil();
            return Err(format!(
                "conteneur `{name}` arrêté ({why}), relancé dans {s} s"
            ));
        }
        let done = self.launch_added(id, a).await;
        let mut pods = self.pods();
        let f = pods.get_mut(id).and_then(|p| p.falls.get_mut(name));
        if let Some(f) = f {
            f.at = Instant::now();
            match &done {
                Ok(()) => f.down = false,
                Err(e) => {
                    f.count += 1;
                    f.why = e.clone();
                }
            }
        }
        match done {
            Ok(()) => {
                ruche_journal::info!("conteneur `{name}` de {id} relancé");
                Ok(())
            }
            Err(e) => Err(format!("conteneur `{name}` : {e}")),
        }
    }

    /// Arrête une instance : le principal, puis les conteneurs ajoutés.
    pub(super) async fn stop_all(&self, id: &str, grace: Duration) -> Result<(), String> {
        let added = self.added(id);
        if !added.is_empty() {
            self.pods().entry(id.to_owned()).or_default().stopping = true;
            // Le principal est peut-être en train de partir.
            while self.waits(id).is_some() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let main = self.0.rt.stop(id, grace).await.map_err(runtime_err);
        self.stop_added(id, grace).await;
        if let Some(p) = self.pods().get_mut(id) {
            p.stopping = false;
        }
        main
    }

    /// Arrête ensemble les conteneurs ajoutés.
    pub(super) async fn stop_added(&self, id: &str, grace: Duration) {
        let mut all = tokio::task::JoinSet::new();
        for name in self.added(id) {
            let (rt, own) = (self.0.annexes.clone(), added_id(id, &name));
            all.spawn(async move { (rt.stop(&own, grace).await, name) });
        }
        while let Some(done) = all.join_next().await {
            if let Ok((Err(e), name)) = done {
                ruche_journal::error!("arrêt du conteneur `{name}` de {id} : {}", runtime_err(e));
            }
        }
    }

    /// Efface ce qui reste des conteneurs ajoutés, arrêtés.
    pub(super) fn clean_added(&self, id: &str) -> Result<(), String> {
        for name in self.added(id) {
            let own = added_id(id, &name);
            rootfs::unmount_rootfs(&self.0.paths.added.join(&own)).map_err(runtime_err)?;
            self.0.annexes.remove(&own).map_err(runtime_err)?;
        }
        self.pods().remove(id);
        Ok(())
    }

    /// Journaux des conteneurs ajoutés d'une instance, `instance/nom`.
    pub(super) fn added_logs(&self, id: &str) -> Vec<LogFile> {
        let one = |name: String| LogFile {
            path: self.0.annexes.log_path(&added_id(id, &name)),
            instance: format!("{id}/{name}"),
        };
        self.added(id).into_iter().map(one).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_added_container_never_passes_for_an_instance() {
        let long = "a".repeat(64);
        let id = added_id(&long, &"b".repeat(32));
        assert!(id.len() <= 64, "{id}");
        assert_ne!(added_id("web-0", "cache"), added_id("web-1", "cache"));
        assert_eq!(added_id("web-0", "cache"), added_id("web-0", "cache"));
    }
}
