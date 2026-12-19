//! Limite de débit par adresse IP (seau à jetons, rafale d'une seconde).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

/// Au-delà, les seaux pleins (clients inactifs) sont oubliés.
const MAX_TRACKED: usize = 65_536;

#[derive(Debug, Default)]
pub(crate) struct RateLimiter {
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl RateLimiter {
    /// Vrai si la requête passe ; `per_sec == 0` désactive la limite.
    pub(crate) fn allow(&self, ip: IpAddr, per_sec: u32) -> bool {
        if per_sec == 0 {
            return true;
        }
        let cap = f64::from(per_sec);
        let now = Instant::now();
        let mut m = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= MAX_TRACKED {
            m.retain(|_, (tokens, at)| *tokens + now.duration_since(*at).as_secs_f64() * cap < cap);
        }
        let (tokens, at) = m.entry(ip).or_insert((cap, now));
        *tokens = (*tokens + now.duration_since(*at).as_secs_f64() * cap).min(cap);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}
