//! Capture des en-têtes d'une instance, sur son lien côté hôte : rien ne
//! change pour l'application, aucune capacité n'est donnée à personne.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruche_debug::capture::{HEADERS_MAX, pcap_header, pcap_record};
use ruche_debug::trame::Trame;
use ruche_net::capture::Sniffer;
use tokio::sync::mpsc;

/// Attente maximale d'une trame, donc retard maximal à l'arrêt.
const WAIT: Duration = Duration::from_millis(200);
/// Un paquet de trames part au plus tard après ce temps ou cette taille.
const FLUSH: Duration = Duration::from_millis(200);
const BATCH: usize = 32 * 1024;

/// Bilan d'une capture.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Count {
    /// Trames envoyées au poste.
    pub sent: u64,
    /// Trames perdues, par le noyau ou parce que le poste lit trop lentement.
    pub lost: u64,
}

/// Ouvre l'écoute.
pub fn open(iface: &str) -> std::io::Result<Sniffer> {
    Sniffer::open(iface, WAIT)
}

/// Lit jusqu'à `stop`, au départ du poste ou à la disparition du lien.
/// Bloquant : à lancer dans son propre fil.
pub fn pump(sniffer: &Sniffer, output: &mpsc::Sender<Trame>, stop: &Arc<AtomicBool>) -> Count {
    let mut count = Count::default();
    let mut batch = pcap_header().to_vec();
    let mut held = 0;
    let mut since = Instant::now();
    let mut buf = [0u8; HEADERS_MAX];
    while !stop.load(Ordering::Relaxed) && !output.is_closed() {
        let r = sniffer.recv(&mut buf);
        if let Ok(Some(original)) = r {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let frame = &buf[..original.min(buf.len())];
            batch.extend(pcap_record(now, frame, original));
            held += 1;
        }
        if !batch.is_empty() && (batch.len() >= BATCH || since.elapsed() >= FLUSH || r.is_err()) {
            // Jamais d'attente ici : un poste lent perd des trames, il ne
            // retient rien sur le nœud. Un paquet refusé l'est en entier, le
            // fichier reste donc lisible.
            match output.try_send(Trame::Donnees(std::mem::take(&mut batch))) {
                Ok(()) => count.sent += held,
                Err(_) => count.lost += held,
            }
            held = 0;
            since = Instant::now();
        }
        if r.is_err() {
            break;
        }
    }
    if held > 0 {
        match output.try_send(Trame::Donnees(batch)) {
            Ok(()) => count.sent += held,
            Err(_) => count.lost += held,
        }
    }
    count.lost += u64::from(sniffer.dropped());
    count
}
