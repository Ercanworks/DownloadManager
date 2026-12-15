//! Connection limits learned per server, kept across downloads (idea from Mister Download
//! Manager's learned host limits; our own code).
//!
//! A server that refuses an extra connection while others to it receive data allows at least
//! those. After two such refusals the most connections seen working at a refusal becomes the
//! server's cap, and later downloads from it start with that many connections instead of
//! hitting the limit again (wasted requests, and a risk of a ban). A cap is forgotten after
//! `DECAY` without a new refusal, so a server that raised its limit is used fully again.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::download::lock;

/// A cap without a new refusal for this long is forgotten.
const DECAY: Duration = Duration::from_secs(60 * 60);
/// Refusals needed before a cap applies (one can be bad luck).
const NEEDED: u32 = 2;

struct Learned {
    /// Most connections seen receiving at a refusal.
    cap: usize,
    refusals: u32,
    last: Instant,
}

#[derive(Default)]
pub(crate) struct HostLimits {
    hosts: Mutex<HashMap<String, Learned>>,
}

/// The server a connection goes to: host and port (each port of a host can be its own server).
pub(crate) fn key(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| Some(format!("{}:{}", u.host_str()?.to_ascii_lowercase(), u.port_or_known_default()?)))
        .unwrap_or_default()
}

impl HostLimits {
    /// The learned cap of the server of `url`, if one applies.
    pub fn cap(&self, url: &str) -> Option<usize> {
        let mut hosts = lock(&self.hosts);
        let k = key(url);
        match hosts.get(&k) {
            Some(l) if l.last.elapsed() >= DECAY => {
                hosts.remove(&k);
                None
            }
            Some(l) if l.refusals >= NEEDED => Some(l.cap),
            _ => None,
        }
    }

    /// The server of `url` refused a connection while `working` others received data.
    pub fn refused(&self, url: &str, working: usize) {
        let k = key(url);
        if k.is_empty() {
            return;
        }
        let mut hosts = lock(&self.hosts);
        let l = hosts.entry(k).or_insert(Learned { cap: 0, refusals: 0, last: Instant::now() });
        if l.last.elapsed() >= DECAY {
            *l = Learned { cap: 0, refusals: 0, last: Instant::now() };
        }
        l.cap = l.cap.max(working.max(1));
        l.refusals += 1;
        l.last = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_applies_after_two_refusals_and_takes_the_most_seen() {
        let h = HostLimits::default();
        h.refused("https://a.example.com/x", 1);
        assert_eq!(h.cap("https://a.example.com/y"), None);
        h.refused("https://a.example.com/z", 2);
        assert_eq!(h.cap("https://a.example.com/"), Some(2));
        // Another host or port is another server.
        assert_eq!(h.cap("https://b.example.com/"), None);
        assert_eq!(h.cap("https://a.example.com:8443/"), None);
    }
}
