//! Enfermement du processus de sauvegarde (`ruche __coffre`).
//!
//! Il lit des données que n'importe quel service a pu écrire, et écrit sur un
//! disque venu de l'extérieur. Une fois enfermé, il ne voit que le dépôt, en
//! écriture, et les volumes à copier, en lecture seule : ni réseau, ni autres
//! processus, ni état de Ruche. Des connexions ouvertes peuvent lui être données ; il ne
//! peut ni en ouvrir, ni les mener ailleurs. Il garde une seule capacité,
//! `CAP_DAC_READ_SEARCH`, pour lire des fichiers qui ne sont pas à lui. Pour rendre
//! une copie, les volumes sont neufs et en écriture, et il garde de quoi remettre
//! propriétaires et droits ([`Vue::rendre`]).
//!
//! ```text
//! P0 (root hôte)    [`preparer`] : cgroup, priorités ; ouvre le disque et les
//!  │                volumes ; attend P1 et rend son code
//!  └ P1 (pid 1)     [`enfermer`] : montages, pivot_root, droits réduits, seccomp
//! ```
//!
//! Tous deux meurent avec le démon : l'unité systemd (`KillMode=process`) les
//! laisserait sinon vivre après lui.

use std::net::IpAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sched::CloneFlags;
use nix::sys::wait::WaitStatus;
use rustix::fs::StatVfsMountFlags;
use rustix::mount::{
    MountFlags, MountPropagationFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags,
};
use rustix::process::{Gid, Resource, Rlimit, Signal, Uid};
use rustix::thread::{CapabilitySet, CapabilitySets};

use crate::RuntimeError;
use crate::cgroup::Cgroup;
use crate::container::{Forked, Res, ctx, fork, mkdir, mount_fs, remount};
use crate::seccomp::{Profile, build_filter};

/// Où l'enfermé trouve le dépôt.
pub const DEPOT: &str = "/depot";
/// Où l'enfermé trouve les volumes, chacun dans le dossier de son nom.
pub const VOLUMES: &str = "/volumes";
/// Où l'enfermé garde ce qu'il relit d'un stockage distant.
pub const CACHE: &str = "/cache";

/// Mémoire d'une copie. La table des morceaux d'un gros dépôt en prend
/// l'essentiel ; au-delà, le noyau l'arrête plutôt que les services. La même pour
/// relire, et sans cgroup (un serveur qui se remonte n'en a pas encore) : ce qui s'est
/// copié doit se relire.
const MEMOIRE: u64 = 384 << 20;
/// P0, P1 et ses quelques fils.
const FILS: u64 = 32;
/// Début du nom de ces cgroups : un projet ne peut pas s'appeler ainsi.
const PREFIXE: &str = "_coffre-";

/// Cgroup d'une copie ; [`Enclos::fermer`] tue ce qui y reste.
#[derive(Debug)]
pub struct Enclos(Cgroup);

impl Enclos {
    /// Le crée, sous le cgroup des conteneurs.
    pub fn creer(racine: &Path, nom: &str) -> Result<Self, RuntimeError> {
        let cg = Cgroup::new(racine.join(format!("{PREFIXE}{nom}")));
        cg.create()?;
        cg.set_limits(0, MEMOIRE, FILS)?;
        cg.set_last();
        Ok(Enclos(cg))
    }

    /// Son dossier.
    pub fn dossier(&self) -> &Path {
        self.0.dir()
    }

    /// Vrai si la copie a été arrêtée faute de mémoire.
    pub fn memoire_epuisee(&self) -> bool {
        self.0.oom()
    }

    /// Tue ce qui y tourne et le supprime. Faux si un processus ne meurt pas :
    /// il attend un disque qui ne répond plus.
    pub async fn fermer(&self) -> bool {
        for _ in 0..40 {
            let _ = self.0.kill();
            if self.0.remove().is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Ferme ceux qu'un démon tué a laissés.
    pub async fn balayer(racine: &Path) {
        for e in std::fs::read_dir(racine).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(PREFIXE) {
                Enclos(Cgroup::new(e.path())).fermer().await;
            }
        }
    }
}

/// Première étape, avant de toucher à un disque : meurt avec le démon, ne
/// laisse aucun vidage mémoire, rejoint `cgroup`, ou borne sa mémoire sans lui, et passe après tout le monde.
pub fn preparer(cgroup: Option<&Path>) -> Result<(), String> {
    lier_au_parent()?;
    limiter(Resource::Core, |_| Some(0))?;
    limiter(Resource::Nofile, |max| max)?;
    match cgroup {
        // 0 : le processus qui écrit.
        Some(dir) => Cgroup::new(dir.to_owned())
            .add_process(0)
            .map_err(|e| e.to_string())?,
        None => limiter(Resource::Data, |max| {
            // Ce que le processus demande compte ici, et pas seulement ce dont il se sert.
            Some(max.unwrap_or(MEMOIRE).min(MEMOIRE))
        })?,
    }
    ctx(rustix::process::nice(19).map(drop), || "priorité".into())?;
    ctx(disque_en_dernier(), || "priorité du disque".into())
}

/// Meurt avec son parent, et ne se laisse ni tracer ni vider en mémoire. À
/// refaire après un changement d'identité, qui l'efface.
fn lier_au_parent() -> Res<()> {
    let r = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .and_then(|()| rustix::process::set_parent_process_death_signal(Some(Signal::KILL)));
    ctx(r, || "lien avec le démon".into())
}

fn limiter(quoi: Resource, a: impl FnOnce(Option<u64>) -> Option<u64>) -> Res<()> {
    let voulu = a(rustix::process::getrlimit(quoi).maximum);
    let l = Rlimit {
        current: voulu,
        maximum: voulu,
    };
    ctx(rustix::process::setrlimit(quoi, l), || "limites".into())
}

/// Classe « idle » : le disque sert d'abord les autres (si son ordonnanceur
/// tient compte des priorités).
fn disque_en_dernier() -> std::io::Result<()> {
    const IOPRIO_WHO_PROCESS: libc::c_int = 1;
    const IDLE: libc::c_int = 3 << 13;
    // SAFETY: trois entiers, aucun pointeur ; 0 désigne ce processus.
    #[allow(unsafe_code)]
    let r = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IDLE) };
    match r {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Ce que l'enfermé verra.
#[derive(Debug)]
pub struct Vue {
    /// Dossier du dépôt, déjà ouvert : c'est lui qui a été vérifié, et pas ce
    /// qu'un lien mettrait à sa place. Rien s'il n'est pas dans un dossier d'ici.
    pub depot: Option<OwnedFd>,
    /// Son serveur décide de qui peut quoi : ce processus reste root, comme il l'était en
    /// créant le dépôt, et le serveur en fait qui il veut.
    pub distant: bool,
    /// Dossier de Ruche monté sur [`CACHE`], en écriture.
    pub cache: Option<PathBuf>,
    /// Nom et dossier des volumes.
    pub volumes: Vec<(String, PathBuf)>,
    /// Les volumes sont neufs, et à remplir : il y écrit, et garde de quoi
    /// remettre propriétaires, droits et attributs.
    pub rendre: bool,
}

/// Versions de NFS essayées, la meilleure d'abord. Jamais 4.0 : sans sessions, une requête
/// répétée peut y être faite deux fois.
const VERSIONS: [&str; 2] = ["4.2", "4.1"];

/// Monte un export NFS 4.2, ou 4.1 si le serveur ne sait pas mieux, dans un espace à part,
/// que ce processus et ses enfants sont seuls à voir, et rend le dossier où il est. À faire
/// avec un seul fil. Rien n'est à démonter : il part avec le dernier d'entre eux.
///
/// Un serveur muet rend une erreur après une demi-minute environ (`softerr`), au lieu
/// de bloquer sans fin.
pub fn monter_nfs(serveur: IpAddr, export: &str) -> std::io::Result<PathBuf> {
    let source = match serveur {
        IpAddr::V4(ip) => format!("{ip}:{export}"),
        IpAddr::V6(ip) => format!("[{ip}]:{export}"),
    };
    nix::sched::unshare(CloneFlags::CLONE_NEWNS)?;
    let prive = MountPropagationFlags::PRIVATE | MountPropagationFlags::REC;
    rustix::mount::mount_change("/", prive)?;
    // Il existe partout, et l'enfermement le recouvre.
    let ici = PathBuf::from("/proc");
    let sobre = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    let mut fait = Err(rustix::io::Errno::PROTONOSUPPORT);
    for v in VERSIONS {
        // Un serveur muet, ou qui refuse, ne sera pas plus aimable avec une autre version.
        if fait != Err(rustix::io::Errno::PROTONOSUPPORT) {
            break;
        }
        let options =
            format!("vers={v},proto=tcp,sec=sys,softerr,timeo=50,retrans=2,addr={serveur}");
        let options = std::ffi::CString::new(options)?;
        fait = rustix::mount::mount(&source, &ici, "nfs4", sobre, Some(options.as_c_str()));
    }
    fait?;
    Ok(ici)
}

/// Enferme ce processus, qui doit n'avoir qu'un fil. Ne rend la main que dans
/// l'enfermé ; en cas d'erreur, dans l'un ou l'autre : l'appelant la dit et sort.
pub fn enfermer(vue: Vue) -> Result<(), String> {
    let (mut uid, mut gid) = (0, 0);
    let mut arbres = vec![];
    if let Some(depot) = &vue.depot {
        if !vue.distant {
            let proprio = ctx(rustix::fs::fstat(depot), || "dépôt".into())?;
            (uid, gid) = (proprio.st_uid, proprio.st_gid);
        }
        arbres.push((PathBuf::from(DEPOT), cloner(depot)?));
    }
    for (nom, chemin) in &vue.volumes {
        let bon = !nom.is_empty() && nom != ".." && nom != "." && !nom.contains('/');
        if !bon {
            return Err("nom de volume refusé".into());
        }
        let fd = ouvrir(chemin, || format!("volume `{nom}`"))?;
        arbres.push((Path::new(VOLUMES).join(nom), cloner(&fd)?));
    }
    if let Some(cache) = &vue.cache {
        arbres.push((CACHE.into(), cloner(&ouvrir(cache, || "cache".into())?)?));
    }
    // Avant de rien changer.
    let filtres = build_filter(Profile::Coffre)?;

    ctx(
        nix::sched::unshare(
            CloneFlags::CLONE_NEWNS
                | CloneFlags::CLONE_NEWNET
                | CloneFlags::CLONE_NEWIPC
                | CloneFlags::CLONE_NEWUTS
                | CloneFlags::CLONE_NEWCGROUP
                | CloneFlags::CLONE_NEWPID,
        ),
        || "espaces de noms".into(),
    )?;
    if let Forked::Parent(p1) = fork()? {
        drop(arbres);
        attendre(p1);
    }
    lier_au_parent()?;
    changer_de_racine(&arbres, vue.rendre)?;
    drop(arbres);
    reduire(uid, gid, droits(vue.rendre))?;
    lier_au_parent()?;
    poser(&filtres)
}

/// Interdit à ce processus, qui doit n'avoir qu'un fil, les appels système que
/// `ruche __coffre` n'a pas : ni programme, ni réseau, ni montage.
pub fn filtrer() -> Result<(), String> {
    poser(&build_filter(Profile::Coffre)?)
}

fn poser(filtres: &[seccompiler::BpfProgram]) -> Result<(), String> {
    ctx(rustix::thread::set_no_new_privs(true), || {
        "no_new_privs".into()
    })?;
    for f in filtres {
        ctx(seccompiler::apply_filter(f), || "seccomp".into())?;
    }
    Ok(())
}

fn ouvrir(dossier: &Path, quoi: impl Fn() -> String) -> Res<OwnedFd> {
    let flags = rustix::fs::OFlags::PATH
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    ctx(
        rustix::fs::open(dossier, flags, rustix::fs::Mode::empty()),
        quoi,
    )
}

/// Copie détachée d'un montage, limitée à ce dossier et sans ce qui est monté
/// dessous.
fn cloner(dossier: &OwnedFd) -> Res<OwnedFd> {
    let flags = OpenTreeFlags::OPEN_TREE_CLONE
        | OpenTreeFlags::OPEN_TREE_CLOEXEC
        | OpenTreeFlags::AT_EMPTY_PATH;
    ctx(rustix::mount::open_tree(dossier, c"", flags), || {
        "montage à part".into()
    })
}

/// P0 : ne garde aucun bout des tubes (leur fin doit se voir), et rend le code
/// de l'enfermé.
fn attendre(p1: nix::unistd::Pid) -> ! {
    if let Ok(vide) = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        let _ = rustix::stdio::dup2_stdin(&vide);
        let _ = rustix::stdio::dup2_stdout(&vide);
    }
    loop {
        match nix::sys::wait::waitpid(p1, None) {
            Ok(WaitStatus::Exited(_, code)) => std::process::exit(code),
            Ok(WaitStatus::Signaled(_, s, _)) => std::process::exit(128 + s as i32),
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(_) => std::process::exit(1),
        }
    }
}

fn changer_de_racine(arbres: &[(PathBuf, OwnedFd)], rendre: bool) -> Res<()> {
    let prive = MountPropagationFlags::PRIVATE | MountPropagationFlags::REC;
    ctx(rustix::mount::mount_change("/", prive), || {
        "propagation privée".into()
    })?;
    // Posée sur /proc, qui existe partout ; elle devient la racine.
    let racine = Path::new("/proc");
    let sobre = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    mount_fs("tmpfs", racine, "tmpfs", sobre, Some("mode=755,size=64k"))?;
    mkdir(&racine.join(&VOLUMES[1..]))?;
    for (cible, arbre) in arbres {
        let cible = racine.join(cible.strip_prefix("/").unwrap_or(cible));
        mkdir(&cible)?;
        let quoi = || format!("montage de {}", cible.display());
        ctx(
            rustix::mount::move_mount(
                arbre,
                c"",
                rustix::fs::CWD,
                &cible,
                MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
            ),
            quoi,
        )?;
        let en_plus = if cible.ends_with(&DEPOT[1..]) {
            // Un disque monté en lecture seule le reste.
            let etat = ctx(rustix::fs::statvfs(&cible), quoi)?.f_flag;
            match etat.contains(StatVfsMountFlags::RDONLY) {
                true => MountFlags::RDONLY,
                false => MountFlags::empty(),
            }
        } else if rendre || cible.ends_with(&CACHE[1..]) {
            MountFlags::empty()
        } else {
            // Lire ne doit rien écrire, pas même une date d'accès.
            MountFlags::RDONLY | MountFlags::NOATIME
        };
        remount(&cible, sobre | en_plus)?;
    }
    if rendre {
        // Changer les droits d'un périphérique passe par `/proc/self/fd` : il n'y
        // voit que lui-même.
        let proc = racine.join("proc");
        mkdir(&proc)?;
        let flags = sobre | MountFlags::RDONLY;
        mount_fs("proc", &proc, "proc", flags, Some("subset=pid"))?;
    }
    let quoi = || "nouvelle racine".to_string();
    ctx(rustix::process::chdir(racine), quoi)?;
    ctx(rustix::process::pivot_root(".", "."), quoi)?;
    ctx(rustix::mount::unmount(".", UnmountFlags::DETACH), quoi)?;
    ctx(rustix::process::chdir("/"), quoi)?;
    remount(Path::new("/"), sobre | MountFlags::RDONLY)
}

/// Ce que l'enfermé garde. Pour rendre des fichiers : pas `CAP_SYS_ADMIN`, un
/// attribut `trusted.*` ne revient pas, et la restauration le dit.
fn droits(rendre: bool) -> CapabilitySet {
    let lire = CapabilitySet::DAC_READ_SEARCH;
    match rendre {
        false => lire,
        true => {
            lire | CapabilitySet::CHOWN
                | CapabilitySet::DAC_OVERRIDE
                | CapabilitySet::FOWNER
                | CapabilitySet::FSETID
                | CapabilitySet::SETFCAP
                | CapabilitySet::MKNOD
        }
    }
}

/// Ne garde que ces capacités. Sur un disque sans droits Unix (exFAT,
/// NTFS), tout est à un utilisateur fixe : il faut alors devenir lui.
fn reduire(uid: u32, gid: u32, gardees: CapabilitySet) -> Res<()> {
    for cap in CapabilitySet::all()
        .iter()
        .filter(|c| !gardees.contains(*c))
    {
        match rustix::thread::remove_capability_from_bounding_set(cap) {
            Ok(()) | Err(rustix::io::Errno::INVAL) => {}
            Err(e) => return Err(format!("ensemble bornant : {e}")),
        }
    }
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    let sets = CapabilitySets {
        effective: gardees,
        permitted: gardees,
        inheritable: CapabilitySet::empty(),
    };
    let r = rustix::thread::set_keep_capabilities(true)
        .and_then(|()| rustix::thread::set_thread_groups(&[]))
        .and_then(|()| rustix::thread::set_thread_res_gid(gid, gid, gid))
        .and_then(|()| rustix::thread::set_thread_res_uid(uid, uid, uid))
        .and_then(|()| rustix::thread::set_capabilities(None, sets))
        .and_then(|()| rustix::thread::clear_ambient_capability_set());
    ctx(r, || "droits réduits".into())
}

/// Tube d'un export, à lire ou à remplir : la sortie standard de ce processus, que
/// le démon a remplacée par lui.
pub fn tube() -> std::io::Result<OwnedFd> {
    std::io::stdout().as_fd().try_clone_to_owned()
}
