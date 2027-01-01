//! Brings files a card refers to, to be read and kept, never run.
//!
//! The addresses come from cards anyone may have written, so nothing on this
//! computer's own network may be reached through them: each host is looked up
//! once, every address it has must be a public one, and the connection goes
//! to exactly what was checked.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ureq::{
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{DefaultConnector, NextTimeout},
    },
};

use crate::Extraction;

const MOST_HOPS: usize = 4;
const AT_ONCE: usize = 6;
const ROUNDS: usize = 6;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest single file, in bytes.
    pub file: usize,
    /// All files of one card together.
    pub card: usize,
    /// For one card, all files together.
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { file: 16 * 1024 * 1024, card: 256 * 1024 * 1024, time: Duration::from_secs(120) }
    }
}

/// Brings what is at a public address. Shared between threads.
pub struct Web {
    agent: ureq::Agent,
    largest: usize,
}

impl Web {
    pub fn new(largest: usize) -> Self {
        let config = Config::builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .https_only(true)
            // Each hop is checked here; a proxy would look hosts up itself.
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .user_agent("sillytavern-turing")
            .build();
        Self { agent: ureq::Agent::with_parts(config, DefaultConnector::default(), PublicOnly::default()), largest }
    }

    pub fn get(&self, address: &str) -> Result<Vec<u8>, String> {
        let mut at = url::Url::parse(address).map_err(|error| error.to_string())?;
        for _ in 0..MOST_HOPS {
            // Pages on an encrypted site cannot use the other kind, and most hosts have both.
            if at.scheme() == "http" && at.port().is_none() {
                at.set_scheme("https").map_err(|()| "not a web address")?;
            }
            if !may_ask(&at) {
                return Err("not a public https address".into());
            }
            let mut answer = self.agent.get(at.as_str()).call().map_err(|error| error.to_string())?;
            let status = answer.status();
            if status.is_redirection() {
                let next = answer.headers().get("location").and_then(|next| next.to_str().ok()).ok_or("redirect to nowhere")?;
                at = at.join(next).map_err(|error| error.to_string())?;
                continue;
            }
            if status != 200 {
                return Err(format!("status {}", status.as_u16()));
            }
            return answer.body_mut().with_config().limit(self.largest as u64).read_to_vec().map_err(|error| error.to_string());
        }
        Err("too many redirects".into())
    }
}

fn may_ask(address: &url::Url) -> bool {
    matches!(address.host(), Some(url::Host::Domain(host)) if host.contains('.')) && address.scheme() == "https" && address.port().is_none() && address.username().is_empty() && address.password().is_none()
}

#[derive(Debug, Default)]
struct PublicOnly(DefaultResolver);

impl Resolver for PublicOnly {
    fn resolve(&self, uri: &Uri, config: &Config, timeout: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        // One private address among public ones is how a host is made to
        // pass a check and be reached elsewhere.
        if found.iter().all(|address| is_public(address.ip())) { Ok(found) } else { Err(ureq::Error::HostNotFound) }
    }
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(matches!(a, 0 | 10 | 127 | 224..=255)
        || a == 100 && (64..128).contains(&b)
        || a == 169 && b == 254
        || a == 172 && (16..32).contains(&b)
        || a == 192 && (b == 168 || b == 0 && matches!(c, 0 | 2) || b == 88 && c == 99)
        || a == 198 && (matches!(b, 18 | 19) || b == 51 && c == 100)
        || a == 203 && b == 0 && c == 113)
}

/// Only the range handed out for the public internet, without the parts of it
/// that carry an IPv4 address or are kept for examples.
fn public_v6(address: Ipv6Addr) -> bool {
    let [a, b, ..] = address.segments();
    a & 0xe000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b < 0x200 || b == 0xdb8)) && !(a == 0x3fff && b < 0x1000)
}

/// A card with everything it refers to: what it comes to, and the files by
/// their address. `get` brings one file and may be called from many threads.
pub fn gather(card: &[u8], limits: Limits, get: &(dyn Fn(&str) -> Option<Vec<u8>> + Sync)) -> Result<(Extraction, BTreeMap<String, Vec<u8>>), String> {
    let until = Instant::now() + limits.time;
    let mut had: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    let mut total = 0;
    for round in 0.. {
        let wanted = RefCell::new(BTreeSet::new());
        let found = crate::extract_with(card, &|address| {
            had.get(address).cloned().unwrap_or_else(|| {
                wanted.borrow_mut().insert(address.to_string());
                None
            })
        })?;
        let wanted = wanted.into_inner();
        if wanted.is_empty() || round >= ROUNDS || Instant::now() >= until {
            return Ok((found, had.into_iter().filter_map(|(address, body)| Some((address, body?))).collect()));
        }
        let queue = Arc::new(Mutex::new(wanted.into_iter()));
        let brought = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..AT_ONCE {
                scope.spawn(|| {
                    loop {
                        let Some(address) = queue.lock().expect("no thread panics holding it").next() else { return };
                        let body = if Instant::now() < until { get(&address) } else { None };
                        brought.lock().expect("no thread panics holding it").push((address, body));
                    }
                });
            }
        });
        let mut brought = brought.into_inner().expect("no thread panics holding it");
        // In the same order every time, so the same files fit.
        brought.sort();
        for (address, body) in brought {
            let body = body.filter(|body| body.len() <= limits.file && total + body.len() <= limits.card);
            total += body.as_ref().map_or(0, Vec::len);
            had.insert(address, body);
        }
    }
    unreachable!("the loop only ends by returning")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_public_hosts_are_asked() {
        let ask = |address: &str| may_ask(&url::Url::parse(address).unwrap());
        assert!(ask("https://cdn.example.com/gh/a/b/c.js"));
        for address in ["http://cdn.example.com/a.js", "https://127.0.0.1/a.js", "https://[::1]/a.js", "https://2130706433/a.js", "https://localhost/a.js", "https://a:b@host.com/a.js", "https://host.com:8443/a.js", "file:///etc/hosts"] {
            assert!(!ask(address), "{address}");
        }
    }

    #[test]
    fn no_address_of_an_own_network_counts_as_public() {
        for address in [
            "0.0.0.0", "10.1.2.3", "100.64.0.1", "127.0.0.1", "169.254.169.254", "172.16.0.1", "172.31.255.255", "192.168.1.151", "192.0.2.1", "198.18.0.1", "224.0.0.1", "255.255.255.255", "::", "::1",
            "::ffff:192.168.1.1", "::ffff:8.8.8.8", "64:ff9b::c0a8:101", "fc00::1", "fd12::1", "fe80::1", "ff02::1", "2002:c0a8:101::", "2001::1", "2001:db8::1", "3fff::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        for address in ["1.1.1.1", "8.8.8.8", "172.15.0.1", "172.32.0.1", "100.128.0.1", "2606:4700:4700::1111", "2001:4860:4860::8888"] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn a_name_that_leads_home_is_not_followed() {
        // A name this computer does know, so only the check can refuse it.
        let plain = ureq::Agent::config_builder().proxy(None).build().new_agent().get("https://localhost:1/").call();
        assert!(!matches!(plain, Err(ureq::Error::HostNotFound)));
        let checked = Web::new(1).agent.get("https://localhost:1/").call();
        assert!(matches!(checked, Err(ureq::Error::HostNotFound)), "{checked:?}");
    }

    #[test]
    fn files_named_by_files_come_in_later_rounds_and_the_limits_hold() {
        let card = serde_json::json!({ "data": { "name": "t", "first_mes": "", "extensions": { "regex_scripts": [
            { "scriptName": "look", "findRegex": "/x/", "replaceString": "<div><script>$('div').load('https://x.example/p.html')</script></div>", "markdownOnly": true }
        ] } } }).to_string();
        let get = |address: &str| match address {
            "https://x.example/p.html" => Some(b"<img src='https://x.example/a.png'><img src='https://x.example/big.png'>".to_vec()),
            "https://x.example/a.png" => Some(b"\x89PNG".to_vec()),
            "https://x.example/big.png" => Some(vec![0; 1000]),
            _ => None,
        };
        let (found, files) = gather(card.as_bytes(), Limits { file: 100, ..Limits::default() }, &get).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["https://x.example/a.png", "https://x.example/p.html"]);
        assert_eq!(found.files.len(), 3);
        assert_eq!(found.residue.iter().map(|one| one.reason.as_str()).collect::<Vec<_>>(), ["file that is not there: https://x.example/big.png"]);
    }
}
