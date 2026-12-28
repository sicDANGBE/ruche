//! Chaque programme lancé dans un traçage attend l'accord du démon.
//!
//! Un filtre seccomp suspend `execve` et `execveat` et prévient le démon
//! (« user notification »). Il lit le chemin et les arguments, les fait
//! inscrire à l'audit, puis laisse l'appel continuer. Si le démon disparaît,
//! le noyau fait échouer ces appels : rien ne part sans trace.
//!
//! Limite : le noyau relit les arguments après l'accord. Un programme conçu
//! pour cela peut les changer entre-temps.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;

use ruche_debug::programme::{ARGS_MAX, BYTES_MAX, Programme, Temoin};
use rustix::event::{PollFd, PollFlags};
use tokio::io::unix::AsyncFd;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
/// Appels « x32 » : mêmes numéros, avec ce bit.
pub(crate) const X32_BIT: u32 = 0x4000_0000;
/// Un signal ne fait pas recommencer un appel déjà vu (Linux 5.19).
const WAIT_KILLABLE_RECV: libc::c_ulong = 1 << 5;

pub(crate) const RET_ERRNO_EPERM: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

/// Filtre : autre architecture, processus tué ; appel x32, `EPERM` ;
/// `execve` et `execveat`, notification ; le reste passe.
pub fn exec_filter() -> Vec<libc::sock_filter> {
    let stmt = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |op: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: (libc::BPF_JMP | op | libc::BPF_K) as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let ret = libc::BPF_RET | libc::BPF_K;
    vec![
        stmt(load, 4), // seccomp_data.arch
        jump(libc::BPF_JEQ, AUDIT_ARCH, 1, 0),
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(load, 0), // seccomp_data.nr
        jump(libc::BPF_JGE, X32_BIT, 0, 1),
        stmt(ret, RET_ERRNO_EPERM),
        jump(libc::BPF_JEQ, libc::SYS_execve as u32, 2, 0),
        jump(libc::BPF_JEQ, libc::SYS_execveat as u32, 1, 0),
        stmt(ret, libc::SECCOMP_RET_ALLOW),
        stmt(ret, libc::SECCOMP_RET_USER_NOTIF),
    ]
}

/// Pose le filtre sur le processus courant ; renvoie de quoi le surveiller.
#[allow(unsafe_code)]
pub(crate) fn install() -> std::io::Result<OwnedFd> {
    let mut filter = exec_filter();
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: `prog` décrit `filter`, vivant pendant l'appel ; le noyau ne
    // fait que le lire. En cas de succès, il rend un descripteur neuf.
    unsafe {
        let r = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | WAIT_KILLABLE_RECV,
            &prog as *const libc::sock_fprog,
        );
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(r as i32))
    }
}

/// Appel suspendu.
#[derive(Debug)]
struct Pending {
    id: u64,
    pid: u32,
    nr: i32,
    args: [u64; 6],
}

/// Côté démon : reçoit les programmes sur le point de partir.
#[derive(Debug)]
pub(crate) struct ExecWatch(AsyncFd<OwnedFd>);

impl ExecWatch {
    #[allow(unsafe_code)]
    pub(crate) fn new(fd: OwnedFd) -> std::io::Result<Self> {
        // SAFETY: `fd` est un `OwnedFd` : ouvert, et le même, tant que
        // l'`AsyncFd` le possède ; `ExecWatch` ne le rend jamais.
        let fd = unsafe { AsyncFd::register(fd) }.map_err(std::io::Error::from)?;
        Ok(ExecWatch(fd))
    }

    /// Soumet chaque programme à `temoin` jusqu'à la fin de la session.
    pub(crate) async fn serve(self, temoin: Temoin) {
        while let Some(p) = self.next().await {
            let programme = read_programme(&p);
            // Le pid a-t-il pu être réutilisé pendant la lecture ?
            if !self.valid(p.id) {
                continue;
            }
            let ok = temoin.voit(programme).await;
            self.answer(p.id, ok);
        }
    }

    /// `None` : plus aucun processus sous ce filtre.
    async fn next(&self) -> Option<Pending> {
        let r = self.0.async_io(tokio::io::Interest::READABLE, recv).await;
        r.ok().flatten()
    }

    #[allow(unsafe_code)]
    fn valid(&self, id: u64) -> bool {
        // SAFETY: requête qui lit un `u64` vivant pendant l'appel.
        unsafe {
            libc::ioctl(
                self.0.get_ref().as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_ID_VALID,
                &id as *const u64,
            ) == 0
        }
    }

    #[allow(unsafe_code)]
    fn answer(&self, id: u64, ok: bool) {
        let mut r = libc::seccomp_notif_resp {
            id,
            val: 0,
            error: if ok { 0 } else { -libc::EPERM },
            flags: if ok {
                libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32
            } else {
                0
            },
        };
        // SAFETY: requête qui lit une `seccomp_notif_resp` vivante pendant
        // l'appel. Un échec veut dire que le processus n'existe plus.
        unsafe {
            libc::ioctl(
                self.0.get_ref().as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                &mut r as *mut libc::seccomp_notif_resp,
            );
        }
    }
}

/// Prend une notification sans attendre : l'ioctl bloque s'il n'y en a pas.
#[allow(unsafe_code)]
fn recv(fd: &OwnedFd) -> std::io::Result<Option<Pending>> {
    loop {
        let mut p = [PollFd::new(fd, PollFlags::IN)];
        rustix::event::poll(&mut p, Some(&rustix::event::Timespec::default()))?;
        let got = p[0].revents();
        if !got.contains(PollFlags::IN) {
            return if got.contains(PollFlags::HUP) {
                Ok(None)
            } else {
                Err(std::io::ErrorKind::WouldBlock.into())
            };
        }
        // SAFETY: la structure n'a que des entiers, et le noyau demande
        // qu'elle soit à zéro ; il la remplit pendant l'appel.
        let (r, n) = unsafe {
            let mut n: libc::seccomp_notif = std::mem::zeroed();
            let r = libc::ioctl(
                fd.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_RECV,
                &mut n as *mut libc::seccomp_notif,
            );
            (r, n)
        };
        if r == 0 {
            return Ok(Some(Pending {
                id: n.id,
                pid: n.pid,
                nr: n.data.nr,
                args: n.data.args,
            }));
        }
        let e = std::io::Error::last_os_error();
        // Le processus est mort entre-temps : au suivant.
        if !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EINTR)) {
            return Err(e);
        }
    }
}

fn read_programme(p: &Pending) -> Programme {
    let (path, argv) = if i64::from(p.nr) == libc::SYS_execveat {
        (p.args[1], p.args[2])
    } else {
        (p.args[0], p.args[1])
    };
    let Ok(mem) = File::open(format!("/proc/{}/mem", p.pid)) else {
        return Programme {
            path: "(illisible)".into(),
            ..Programme::default()
        };
    };
    let mut out = programme(&|at, buf| mem.read_at(buf, at), path, argv);
    // `fexecve` : le programme est désigné par un descripteur.
    if out.path.is_empty() && i64::from(p.nr) == libc::SYS_execveat {
        let link = format!("/proc/{}/fd/{}", p.pid, p.args[0] as i32);
        if let Ok(t) = std::fs::read_link(link) {
            out.path = t.display().to_string();
        }
    }
    out
}

type Read<'a> = &'a dyn Fn(u64, &mut [u8]) -> std::io::Result<usize>;

/// Lit une chaîne d'au plus `max` octets ; `true` si elle a été coupée.
fn string(read: Read<'_>, mut at: u64, max: usize) -> Option<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    loop {
        // Sans franchir une page : la suivante peut être absente.
        let left = 4096 - (at % 4096) as usize;
        let mut buf = vec![0u8; left.min(256)];
        let n = read(at, &mut buf).ok().filter(|n| *n > 0)?;
        if let Some(end) = buf[..n].iter().position(|b| *b == 0) {
            out.extend_from_slice(&buf[..end]);
            let cut = out.len() > max;
            out.truncate(max);
            return Some((out, cut));
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max {
            out.truncate(max);
            return Some((out, true));
        }
        at += n as u64;
    }
}

fn programme(read: Read<'_>, path: u64, argv: u64) -> Programme {
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    let Some((p, mut truncated)) = string(read, path, BYTES_MAX) else {
        return Programme {
            path: "(illisible)".into(),
            ..Programme::default()
        };
    };
    let mut left = BYTES_MAX - p.len();
    let mut args = Vec::new();
    for i in 0.. {
        let mut ptr = [0u8; 8];
        if argv == 0 || !matches!(read(argv + i * 8, &mut ptr), Ok(8)) {
            break;
        }
        let ptr = u64::from_ne_bytes(ptr);
        if ptr == 0 {
            break;
        }
        if args.len() == ARGS_MAX || left == 0 {
            truncated = true;
            break;
        }
        let Some((a, cut)) = string(read, ptr, left) else {
            break;
        };
        left -= a.len();
        truncated |= cut;
        args.push(text(a));
    }
    Programme {
        path: text(p),
        args,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exécute le filtre comme le noyau.
    fn verdict(arch: u32, nr: u32) -> u32 {
        let f = exec_filter();
        let (mut pc, mut acc) = (0usize, 0u32);
        loop {
            let i = &f[pc];
            pc += 1;
            let code = u32::from(i.code);
            match code & 0x07 {
                libc::BPF_LD => acc = if i.k == 4 { arch } else { nr },
                libc::BPF_RET => return i.k,
                _ => {
                    let yes = match code & 0xf0 {
                        libc::BPF_JEQ => acc == i.k,
                        _ => acc >= i.k,
                    };
                    pc += usize::from(if yes { i.jt } else { i.jf });
                }
            }
        }
    }

    #[test]
    fn filter_stops_every_exec_and_foreign_arch() {
        for nr in [libc::SYS_execve, libc::SYS_execveat] {
            assert_eq!(verdict(AUDIT_ARCH, nr as u32), libc::SECCOMP_RET_USER_NOTIF);
            assert_eq!(verdict(AUDIT_ARCH, nr as u32 | X32_BIT), RET_ERRNO_EPERM);
            // i386 : tué, quel que soit le numéro.
            assert_eq!(
                verdict(0x4000_0003, nr as u32),
                libc::SECCOMP_RET_KILL_PROCESS
            );
        }
        assert_eq!(
            verdict(AUDIT_ARCH, libc::SYS_read as u32),
            libc::SECCOMP_RET_ALLOW
        );
    }

    /// Mémoire : chemin à 4090, table des arguments à 8192, chaînes après.
    fn memory(args: &[&str]) -> Vec<u8> {
        let mut m = vec![0u8; 64 * 1024];
        m[4090..4098].copy_from_slice(b"/bin/sh\0");
        let mut at = 16 * 1024;
        for (i, a) in args.iter().enumerate() {
            m[8192 + i * 8..8200 + i * 8].copy_from_slice(&(at as u64).to_ne_bytes());
            m[at..at + a.len()].copy_from_slice(a.as_bytes());
            at += a.len() + 1;
        }
        m
    }

    fn seen(args: &[&str]) -> Programme {
        let m = memory(args);
        let read = |at: u64, buf: &mut [u8]| {
            let at = at as usize;
            // Comme `/proc/<pid>/mem` : une lecture peut être courte.
            let n = buf.len().min(m.len() - at);
            buf[..n].copy_from_slice(&m[at..at + n]);
            Ok(n)
        };
        programme(&read, 4090, 8192)
    }

    #[test]
    fn reads_path_across_pages_and_arguments() {
        let p = seen(&["sh", "-c", "", "écho $A"]);
        assert_eq!(p.path, "/bin/sh");
        assert_eq!(p.args, ["sh", "-c", "", "écho $A"]);
        assert!(!p.truncated);
    }

    #[test]
    fn long_command_is_cut_and_says_so() {
        let p = seen(&["x"; 40]);
        assert!(p.truncated && p.args.len() == ARGS_MAX);
        assert!(!seen(&["x"; 32]).truncated);
        let long = "a".repeat(5000);
        let p = seen(&["sh", &long, "fin"]);
        assert!(p.truncated);
        assert_eq!(p.args[1].len(), BYTES_MAX - 7 - 2);
    }

    #[test]
    fn unreadable_memory_is_still_reported() {
        let none = |_: u64, _: &mut [u8]| Err(std::io::ErrorKind::InvalidInput.into());
        assert_eq!(programme(&none, 1, 2).path, "(illisible)");
    }
}
