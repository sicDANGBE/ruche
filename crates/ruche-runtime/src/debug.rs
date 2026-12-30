//! Conteneurs de débogage : à côté d'une instance, jamais dedans.
//!
//! Une session a sa propre plage d'uid, son espace de processus et son
//! cgroup. Elle partage au plus le réseau de l'instance, dont elle voit la
//! racine en lecture seule sous [`CIBLE`]. Le noyau lui refuse donc
//! l'environnement, la mémoire et les secrets de l'application.

use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ruche_debug::programme::Temoin;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use rustix::termios::Winsize;
use tokio::io::unix::AsyncFd;

use crate::exec::{Export, Input, Program};
use crate::execwatch::ExecWatch;
use crate::garde::Garde;
use crate::groupe::{Groupe, peripherique};
use crate::instance::{InstanceStatus, Runtime};
use crate::spec::{
    BindMount, Confidentiel, ContainerConfig, ContainerSpec, Join, UidRange, VolumeMount,
    build_spec,
};
use crate::{RuntimeError, rootfs};

/// Racine de l'application, vue depuis la session.
pub const CIBLE: &str = "/cible";

/// Attente du terminal après un lancement réussi (il est déjà envoyé).
const TTY_TIMEOUT: Duration = Duration::from_secs(5);

/// Session prête à ouvrir.
#[derive(Debug, Clone)]
pub struct DebugSpec {
    /// Conteneur.
    pub base: ContainerSpec,
    /// Durée de vie.
    pub ttl: Duration,
}

/// uid d'un traceur dans l'espace de sa cible : ni root, ni l'application.
const TRACER_UID: u32 = 65_534;

impl DebugSpec {
    /// Fait de la session un traceur : elle rejoint les espaces
    /// d'utilisateurs et de processus de `target`, qui doit avoir la même
    /// plage d'uid, avec le seul droit d'attacher et d'envoyer des signaux.
    pub fn trace(&mut self, target: Join) {
        let s = &mut self.base;
        (s.uid, s.gid) = (TRACER_UID, TRACER_UID);
        s.groups.clear();
        s.capabilities = vec!["KILL".into(), "SYS_PTRACE".into()];
        s.join = Some(target);
    }

    /// Comme [`DebugSpec::trace`], pour une copie : `gdb` y lit et change la
    /// mémoire (`/proc/<pid>/mem` est à l'uid de l'application). Sur une
    /// instance réelle, ce droit ouvrirait aussi ses volumes en écriture.
    pub fn trace_copy(&mut self, target: Join) {
        self.trace(target);
        self.base.capabilities.push("DAC_OVERRIDE".into());
    }
}

/// Pourquoi une session est finie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Le programme est sorti.
    Exited(i32),
    /// Tuée : échéance, fermeture ou perte du démon.
    Killed,
}

/// Session ouverte. La détruire la tue.
#[derive(Debug)]
pub struct Console {
    /// Terminal, côté démon.
    pub master: OwnedFd,
    /// Pid hôte de l'init de la session.
    pub pid: u32,
    /// Garde.
    pub garde: Garde,
}

impl Console {
    /// Change la taille du terminal.
    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        resize(&self.master, cols, rows)
    }

    /// Le terminal ne répète plus ce qu'on y tape.
    pub fn echo_off(&self) -> std::io::Result<()> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let mut t = tcgetattr(&self.master)?;
        t.local_modes.remove(LocalModes::ECHO);
        Ok(tcsetattr(&self.master, OptionalActions::Now, &t)?)
    }
}

impl AsFd for Console {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }
}

fn resize(tty: impl AsFd, cols: u16, rows: u16) -> std::io::Result<()> {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    Ok(rustix::termios::tcsetwinsize(tty, size)?)
}

/// Terminal d'une session, sans bloquer.
#[derive(Debug)]
pub struct Terminal(AsyncFd<OwnedFd>);

impl Terminal {
    /// Prend une copie du terminal de `console`.
    #[allow(unsafe_code)]
    pub fn new(console: &impl AsFd) -> std::io::Result<Self> {
        let fd = console.as_fd().try_clone_to_owned()?;
        let flags = rustix::fs::fcntl_getfl(&fd)?;
        rustix::fs::fcntl_setfl(&fd, flags | rustix::fs::OFlags::NONBLOCK)?;
        // SAFETY: `fd` est un `OwnedFd` : ouvert, et le même, tant que
        // l'`AsyncFd` le possède ; `Terminal` ne le rend jamais.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(std::io::Error::from)?;
        Ok(Terminal(fd))
    }

    /// Change la taille du terminal.
    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        resize(self.0.as_fd(), cols, rows)
    }

    /// Lit ce que la session affiche ; 0 quand elle est finie.
    pub async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let r = self
            .0
            .async_io(tokio::io::Interest::READABLE, |fd| {
                Ok(rustix::io::read(fd, &mut *buf)?)
            })
            .await;
        match r {
            // Plus aucun programme ne tient ce terminal.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(0),
            r => r,
        }
    }

    /// Tape `bytes` dans la session.
    pub async fn write_all(&self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let n = self
                .0
                .async_io(tokio::io::Interest::WRITABLE, |fd| {
                    Ok(rustix::io::write(fd, bytes)?)
                })
                .await?;
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

/// Sessions de débogage d'un nœud, hors de la vue du réconciliateur.
#[derive(Debug, Clone)]
pub struct DebugRuntime(Runtime);

impl DebugRuntime {
    /// Voir [`Runtime::new`] ; les deux dossiers doivent être propres au débogage.
    pub fn new(
        state_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        helper: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        Runtime::new(state_root, cgroup_root, helper).map(DebugRuntime)
    }

    /// Prépare le cgroup parent. Ce qui y tourne passe après les applications
    /// quand le CPU manque.
    pub fn creer_cgroups(&self) -> Result<(), RuntimeError> {
        self.0.prepare_cgroups()?;
        let weight = self.0.cgroup_root.join("cpu.weight");
        std::fs::write(&weight, "1").map_err(|e| RuntimeError::io(&weight, e))
    }

    /// Prépare le cgroup parent, puis tue et efface les sessions laissées par
    /// un démon précédent. Renvoie leurs identifiants.
    pub async fn prepare(&self) -> Result<Vec<String>, RuntimeError> {
        self.creer_cgroups()?;
        let mut left: Vec<String> = [&self.0.state_root, &self.0.cgroup_root]
            .into_iter()
            .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        // Les copies d'un groupe ont encore leur dossier : elles partent avec lui.
        left.retain(|id| id.parse::<Groupe>().is_err());
        left.sort();
        left.dedup();
        for id in &left {
            self.close(id).await?;
        }
        self.retirer_groupes();
        Ok(left)
    }

    /// Place une copie préparée, et pas encore lancée, dans un groupe qui lit et écrit au plus
    /// `debit` octets par seconde sur le disque de `data`, et y passe après les autres.
    /// L'erreur dit pourquoi le disque n'est pas freiné : la copie peut partir quand même.
    pub fn freiner(&self, id: &str, data: &Path, debit: u64) -> Result<(), String> {
        let g = Groupe::de(&"essais".parse().expect("un namespace"));
        let texte = |e: RuntimeError| e.to_string();
        self.0.regler_groupe(&g, None).map_err(texte)?;
        self.0.placer(id, Some(&g)).map_err(texte)?;
        self.0.preparer_debit()?;
        self.0.ceder_le_disque(&g);
        self.0.plafonner(&g, &peripherique(data)?, Some(debit))
    }

    /// Retire les groupes qui ne servent plus. Une version d'avant eux ne sait pas les
    /// balayer.
    pub fn retirer_groupes(&self) {
        for g in self.0.groupes().iter().rev() {
            self.0.retirer_groupe(g);
        }
    }

    /// Monte la racine d'une session et construit sa spécification. `cible` :
    /// racine montée de l'application et ses volumes, montrés en lecture seule.
    pub fn session(
        &self,
        cfg: &ContainerConfig<'_>,
        lower_dirs: &[PathBuf],
        range: UidRange,
        netns: Option<&Path>,
        cible: Option<(&Path, &[VolumeMount])>,
        ttl: Duration,
    ) -> Result<(DebugSpec, Confidentiel), RuntimeError> {
        let dir = self.0.instance_dir(&cfg.id);
        let r = (|| {
            let io = |e| RuntimeError::io(&dir, e);
            std::fs::create_dir_all(&dir).map_err(io)?;
            // Ce qu'on télécharge ne regarde que la session : ni les autres
            // comptes de l'hôte, ni les autres conteneurs.
            std::os::unix::fs::chown(&dir, Some(range.start), Some(range.start)).map_err(io)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
            let size = cfg.memory.0;
            let root = rootfs::mount_debug_rootfs(&self.0.helper, &dir, lower_dirs, range, size)?;
            // root du conteneur, sans aucune capacité : il installe des outils
            // dans sa propre racine et rien d'autre.
            let mut image = cfg.image.clone();
            image.user = None;
            let cfg = ContainerConfig {
                image: &image,
                ..cfg.clone()
            };
            let (mut spec, secret) = build_spec(&cfg, &root, range, netns)?;
            spec.tty = true;
            spec.readonly_rootfs = false;
            spec.capabilities.clear();
            if let Some((app, volumes)) = cible {
                let ro = |source: PathBuf, target: String| BindMount {
                    source,
                    target,
                    readonly: true,
                    noexec: true,
                };
                spec.mounts.push(ro(app.to_path_buf(), CIBLE.into()));
                for v in volumes {
                    spec.mounts
                        .push(ro(v.host.clone(), format!("{CIBLE}{}", v.target)));
                }
            }
            Ok((DebugSpec { base: spec, ttl }, secret))
        })();
        if r.is_err() {
            let _ = rootfs::unmount_rootfs(&dir);
            let _ = self.0.remove(&cfg.id);
        }
        r
    }

    /// Ouvre la session ; en cas d'échec, il n'en reste rien.
    ///
    /// Avec un témoin, chaque programme de la session, à commencer par le
    /// sien, lui est soumis avant de partir.
    pub async fn open(
        &self,
        spec: DebugSpec,
        secret: Confidentiel,
        temoin: Option<Temoin>,
    ) -> Result<Console, RuntimeError> {
        let id = spec.base.id.clone();
        let r = self.open_inner(spec, secret, temoin).await;
        if r.is_err() {
            let _ = self.close(&id).await;
        }
        r
    }

    async fn open_inner(
        &self,
        mut spec: DebugSpec,
        secret: Confidentiel,
        temoin: Option<Temoin>,
    ) -> Result<Console, RuntimeError> {
        if let Some(j) = &mut spec.base.join {
            j.watch = temoin.is_some();
        }
        let id = &spec.base.id;
        let cgroup = self.0.cgroup(id);
        // La garde d'abord : à aucun moment une session ne tourne sans elle.
        let garde = Garde::arm(&self.0.helper, cgroup.dir(), spec.ttl, temoin.is_some())?;
        let io = |e| RuntimeError::io("canal du terminal", e);
        let (ours, peer) = std::os::unix::net::UnixStream::pair().map_err(io)?;
        ours.set_nonblocking(true).map_err(io)?;
        let reader = ours.try_clone().map_err(io)?;
        let reader = tokio::net::UnixStream::from_std(reader).map_err(io)?;
        let mut channel = tokio::net::UnixStream::from_std(ours).map_err(io)?;
        let create = self
            .0
            .create_session(&spec.base, secret, &mut channel, peer);
        // Le premier programme est déjà soumis au témoin : il faut lui
        // répondre pour que le lancement finisse.
        let receive = async {
            let master = recv_fd(&reader).await?;
            if let Some(t) = temoin {
                let watch = ExecWatch::new(recv_fd(&reader).await?)?;
                tokio::spawn(watch.serve(t));
            }
            std::io::Result::Ok(master)
        };
        tokio::pin!(create, receive);
        let (pid, master) = tokio::select! {
            // Lancé, ou en échec : dans ce cas le canal n'apporte plus rien.
            pid = &mut create => {
                let pid = pid?;
                let master = tokio::time::timeout(TTY_TIMEOUT, receive).await;
                (pid, master.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into())))
            }
            master = &mut receive => (create.await?, master),
        };
        let master = master.map_err(io)?;
        Ok(Console { master, pid, garde })
    }

    /// Envoie un signal à tous les processus d'une session.
    pub fn signal(&self, id: &str, signal: rustix::process::Signal) {
        self.0.signal(id, signal);
    }

    /// Dossier d'un conteneur, où préparer la copie d'un service.
    pub fn dir(&self, id: &str) -> PathBuf {
        self.0.instance_dir(id)
    }

    /// Lance la copie d'un service, avec les protections d'une application.
    /// Elle vit au plus `ttl`, et pas plus longtemps que la garde renvoyée.
    pub async fn copy(
        &self,
        spec: &ContainerSpec,
        secret: Confidentiel,
        ttl: Duration,
    ) -> Result<Garde, RuntimeError> {
        let garde = Garde::arm(&self.0.helper, self.0.cgroup(&spec.id).dir(), ttl, false)?;
        self.0.create(spec, secret).await?;
        Ok(garde)
    }

    /// Lance une commande dans une copie en marche ; voir [`Runtime::exec`].
    pub fn exec(
        &self,
        id: &str,
        args: &[String],
        output: bool,
    ) -> Result<(Input, Program), RuntimeError> {
        self.0.exec(id, args, output)
    }

    /// Lance un export dans une copie en marche ; voir [`Runtime::exec_flux`].
    pub fn exec_flux(
        &self,
        id: &str,
        args: &[String],
        sortie: OwnedFd,
    ) -> Result<Export, RuntimeError> {
        self.0.exec_flux(id, args, sortie)
    }

    /// Demande à une copie de s'arrêter, et la tue au bout de `grace`.
    pub async fn stop(&self, id: &str, grace: Duration) -> Result<(), RuntimeError> {
        self.0.stop(id, grace).await
    }

    /// De quoi rejoindre une copie en marche.
    pub fn join(&self, id: &str) -> Option<Join> {
        self.0.join(id)
    }

    /// Borne le journal de chaque copie. Renvoie les échecs.
    pub fn trim_logs(&self) -> Vec<String> {
        self.0.trim_logs()
    }

    /// Journal d'une copie.
    pub fn log(&self, id: &str) -> PathBuf {
        self.0.log_path(id)
    }

    /// Raison de la fin d'une session ; `None` si elle tourne encore.
    pub fn ended(&self, id: &str) -> Option<EndReason> {
        // Un programme sorti a pu laisser des enfants : son code suffit.
        if let Some(code) = self.0.exit_code(id) {
            return Some(EndReason::Exited(code));
        }
        match self.0.status(id) {
            InstanceStatus::Running(_) => None,
            InstanceStatus::Exited(Some(code)) => Some(EndReason::Exited(code)),
            InstanceStatus::Exited(None) | InstanceStatus::Unknown => Some(EndReason::Killed),
        }
    }

    /// Tue la session et efface tout ce qu'elle contenait.
    pub async fn close(&self, id: &str) -> Result<(), RuntimeError> {
        self.0.stop(id, Duration::ZERO).await?;
        // Ramasse son init s'il nous est revenu.
        let _ = self.0.status(id);
        rootfs::unmount_rootfs(&self.0.instance_dir(id))?;
        self.0.remove(id)
    }
}

/// Envoie un descripteur sur un canal.
pub(crate) fn send_fd(channel: &OwnedFd, fd: BorrowedFd<'_>) -> std::io::Result<()> {
    let fds = [fd];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(
        channel,
        &[IoSlice::new(b"t")],
        &mut control,
        SendFlags::NOSIGNAL,
    )?;
    Ok(())
}

/// Reçoit un descripteur ; une fermeture sans envoi est une erreur.
async fn recv_fd(channel: &tokio::net::UnixStream) -> std::io::Result<OwnedFd> {
    channel
        .async_io(tokio::io::Interest::READABLE, || {
            let mut byte = [0u8; 1];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            rustix::net::recvmsg(
                channel.as_fd(),
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            control
                .drain()
                .find_map(|m| match m {
                    RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
                    _ => None,
                })
                .ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
        })
        .await
}
