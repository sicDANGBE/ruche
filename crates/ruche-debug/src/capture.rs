//! Capture réseau réduite aux en-têtes : la longueur à garder est calculée
//! paquet par paquet, aucun octet de contenu n'est écrit.

use std::time::Duration;

const ETHERNET: usize = 14;
const UDP: usize = 8;
const ICMP: usize = 8;
/// ARP pour IPv4 sur Ethernet, sans le bourrage.
const ARP: usize = 28;

/// Plus long en-tête possible (Ethernet, IPv4 et TCP avec options) : rien
/// au-delà n'est même lu.
pub const HEADERS_MAX: usize = ETHERNET + 60 + 60;

/// Octets d'en-têtes au début d'une trame Ethernet. Ce qui n'est pas
/// reconnu avec certitude est compté comme du contenu.
pub fn headers_len(frame: &[u8]) -> usize {
    let Some(kind) = frame.get(12..ETHERNET) else {
        return frame.len();
    };
    let ip = &frame[ETHERNET..];
    let len = match kind {
        [0x08, 0x00] => ipv4(ip),
        [0x86, 0xdd] => ipv6(ip),
        [0x08, 0x06] => ARP,
        _ => 0,
    };
    (ETHERNET + len).min(frame.len())
}

fn ipv4(p: &[u8]) -> usize {
    let Some(&[first, _, _, _, _, _, f1, f2, _, proto]) = p.first_chunk::<10>() else {
        return p.len();
    };
    let ihl = usize::from(first & 0x0f) * 4;
    if first >> 4 != 4 || ihl < 20 {
        return 20;
    }
    // Les fragments suivants commencent par du contenu, pas par un en-tête.
    if u16::from_be_bytes([f1 & 0x1f, f2]) != 0 {
        return ihl;
    }
    ihl + transport(proto, p.get(ihl..).unwrap_or(&[]))
}

fn ipv6(p: &[u8]) -> usize {
    const FIXED: usize = 40;
    // En-têtes d'extension : on s'arrête à l'en-tête fixe.
    match p.get(6) {
        Some(&proto) => FIXED + transport(proto, p.get(FIXED..).unwrap_or(&[])),
        None => p.len(),
    }
}

fn transport(proto: u8, p: &[u8]) -> usize {
    match proto {
        1 | 58 => ICMP,
        17 => UDP,
        6 => match p.get(12).map(|b| usize::from(b >> 4) * 4) {
            Some(n) if n >= 20 => n,
            Some(_) => 0,
            // En-tête coupé avant sa longueur : tout ce qui reste en fait partie.
            None => p.len(),
        },
        _ => 0,
    }
}

/// En-tête d'un fichier pcap (microsecondes, Ethernet).
pub fn pcap_header() -> [u8; 24] {
    let mut h = [0u8; 24];
    h[..4].copy_from_slice(&0xa1b2_c3d4_u32.to_le_bytes());
    h[4..6].copy_from_slice(&2u16.to_le_bytes());
    h[6..8].copy_from_slice(&4u16.to_le_bytes());
    h[16..20].copy_from_slice(&65_535u32.to_le_bytes());
    h[20..24].copy_from_slice(&1u32.to_le_bytes());
    h
}

/// Enregistrement pcap d'une trame reçue à `ts` (depuis 1970), réduite à ses
/// en-têtes. `original` : longueur réelle de la trame sur le réseau.
pub fn pcap_record(ts: Duration, frame: &[u8], original: usize) -> Vec<u8> {
    let kept = &frame[..headers_len(frame)];
    let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX).to_le_bytes();
    let mut r = Vec::with_capacity(16 + kept.len());
    r.extend_from_slice(&(ts.as_secs() as u32).to_le_bytes());
    r.extend_from_slice(&ts.subsec_micros().to_le_bytes());
    r.extend_from_slice(&n(kept.len()));
    r.extend_from_slice(&n(original.max(kept.len())));
    r.extend_from_slice(kept);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTH: &[u8] = b"*2\r\n$4\r\nAUTH\r\n$9\r\nmotdepass\r\n";

    fn eth(kind: [u8; 2], rest: &[&[u8]]) -> Vec<u8> {
        [&[0u8; 12][..], &kind, &rest.concat()].concat()
    }

    fn v4(options: usize, frag: u16, proto: u8) -> Vec<u8> {
        let mut h = vec![0u8; 20 + options];
        h[0] = 0x40 | ((20 + options) / 4) as u8;
        h[6..8].copy_from_slice(&frag.to_be_bytes());
        h[9] = proto;
        h
    }

    fn tcp(options: usize) -> Vec<u8> {
        let mut h = vec![0u8; 20 + options];
        h[12] = (((20 + options) / 4) as u8) << 4;
        h
    }

    fn v6(proto: u8) -> Vec<u8> {
        let mut h = vec![0u8; 40];
        h[0] = 0x60;
        h[6] = proto;
        h
    }

    #[test]
    fn redis_auth_payload_never_captured() {
        let f = eth([8, 0], &[&v4(0, 0, 6), &tcp(0), AUTH]);
        assert_eq!(headers_len(&f), 14 + 20 + 20);
        let r = pcap_record(Duration::ZERO, &f, f.len());
        assert!(!r.windows(4).any(|w| w == b"AUTH"));
        // Même contenu dans tout ce qui n'est pas un en-tête connu.
        for (f, want) in [
            (eth([8, 0], &[&v4(0, 0, 17), &[0; 8], AUTH]), 14 + 20 + 8),
            (eth([8, 0], &[&v4(0, 0, 1), &[0; 8], AUTH]), 14 + 20 + 8),
            (eth([8, 0], &[&v4(0, 0, 47), AUTH]), 14 + 20),
            // Second fragment, puis fragment avec le drapeau « il en reste ».
            (eth([8, 0], &[&v4(0, 185, 6), AUTH, AUTH]), 14 + 20),
            (eth([8, 0], &[&v4(0, 0x2000 | 1, 17), AUTH]), 14 + 20),
            (eth([8, 0], &[&v4(0, 0x2000, 6), &tcp(0), AUTH]), 14 + 40),
            // Longueur TCP impossible.
            (eth([8, 0], &[&v4(0, 0, 6), &[0; 20], AUTH]), 14 + 20),
            (eth([0x86, 0xdd], &[&v6(6), &tcp(12), AUTH]), 14 + 40 + 32),
            (eth([0x86, 0xdd], &[&v6(17), &[0; 8], AUTH]), 14 + 40 + 8),
            // En-tête d'extension IPv6.
            (eth([0x86, 0xdd], &[&v6(0), AUTH]), 14 + 40),
            (eth([8, 6], &[&[0; 28], AUTH]), 14 + 28),
            (eth([0x88, 0xcc], &[AUTH]), 14),
        ] {
            assert_eq!(headers_len(&f), want, "{f:02x?}");
        }
    }

    #[test]
    fn ipv4_and_tcp_options_kept() {
        let f = eth([8, 0], &[&v4(40, 0, 6), &tcp(40), AUTH]);
        assert_eq!(headers_len(&f), HEADERS_MAX);
    }

    #[test]
    fn truncated_frame_does_not_panic() {
        for kind in [[8, 0], [0x86, 0xdd], [8, 6], [1, 1]] {
            for body in [v4(8, 0, 6), v6(6), vec![0xff; 40]] {
                let f = eth(kind, &[&body, &tcp(20), &[0xff; 60]]);
                for n in 0..=120.min(f.len()) {
                    let l = headers_len(&f[..n]);
                    assert!(l <= n);
                    pcap_record(Duration::ZERO, &f[..n], n);
                }
            }
        }
    }

    #[test]
    fn original_length_preserved_in_record() {
        let f = eth([8, 0], &[&v4(0, 0, 6), &tcp(0), AUTH]);
        let r = pcap_record(Duration::new(7, 5_000), &f, 1514);
        let at = |i: usize| u32::from_le_bytes(r[i..i + 4].try_into().unwrap());
        assert_eq!([at(0), at(4), at(8), at(12)], [7, 5, 54, 1514]);
        assert_eq!(r.len(), 16 + 54);
        assert_eq!(&pcap_header()[..8], [0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0]);
    }
}
