//! Attendre une heure de la machine, sans la regarder sans cesse.

use std::io;

use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Rend la main à cette heure, en secondes depuis 1970, ou tout de suite si elle est
/// passée. Changer l'heure de la machine rend aussi la main, en avant comme en arrière :
/// une durée comptée au départ serait alors fausse.
pub async fn jusqu_a(heure: i64) -> io::Result<()> {
    let quoi = TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC;
    let fd = timerfd_create(TimerfdClockId::Realtime, quoi)?;
    let instant = |tv_sec| Timespec { tv_sec, tv_nsec: 0 };
    let reglage = Itimerspec {
        it_interval: instant(0),
        // Zéro la désarmerait.
        it_value: instant(heure.max(1)),
    };
    let quoi = TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET;
    timerfd_settime(&fd, quoi, &reglage)?;
    // SAFETY: `fd` est un descripteur ouvert dont ce bloc a la propriété, et
    // l'`AsyncFd` le possède jusqu'à la fin de cette fonction.
    #[allow(unsafe_code)]
    let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) };
    let fd = fd.map_err(io::Error::from)?;
    fd.readable().await.map(drop)
}
