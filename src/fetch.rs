//! Downloads code a card refers to, to be read and never run.
//!
//! Every file is kept under its address, so later runs read the same version,
//! and `index.tsv` records what was fetched with its hash.

use std::{cell::RefCell, collections::BTreeMap, io::Write, net::IpAddr, path::PathBuf, time::Duration};

use sha2::{Digest, Sha256};

const LARGEST: u64 = 8 * 1024 * 1024;

pub struct Store {
    folder: PathBuf,
    agent: ureq::Agent,
    had: RefCell<BTreeMap<String, Option<String>>>,
}

impl Store {
    pub fn open(folder: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&folder)?;
        // A redirect could lead to an address that was not checked.
        let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).max_redirects(0).https_only(true).user_agent("sillytavern-turing").build().into();
        Ok(Self { folder, agent, had: RefCell::default() })
    }

    pub fn get(&self, address: &str) -> Option<String> {
        if let Some(had) = self.had.borrow().get(address) {
            return had.clone();
        }
        let code = self.load(address);
        self.had.borrow_mut().insert(address.into(), code.clone());
        code
    }

    fn load(&self, address: &str) -> Option<String> {
        let whole = url::Url::parse(address).ok().filter(public)?;
        let file = self.folder.join(hex(whole.as_str().as_bytes()));
        if let Ok(code) = std::fs::read_to_string(&file) {
            return Some(code);
        }
        let mut answer = self.agent.get(whole.as_str()).call().ok()?;
        if answer.status() != 200 {
            return None;
        }
        let code = answer.body_mut().with_config().limit(LARGEST).read_to_string().ok()?;
        std::fs::write(&file, &code).ok()?;
        let mut index = std::fs::OpenOptions::new().create(true).append(true).open(self.folder.join("index.tsv")).ok()?;
        writeln!(index, "{}\t{}\t{}", hex(whole.as_str().as_bytes()), hex(code.as_bytes()), whole).ok()?;
        Some(code)
    }
}

/// Only named hosts on the public web: a card must not be able to make this
/// computer ask its own network for something.
fn public(address: &url::Url) -> bool {
    let Some(host) = address.host_str() else { return false };
    address.scheme() == "https"
        && address.port().is_none()
        && address.username().is_empty()
        && host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".internal")
        && !host.ends_with(".localhost")
        && host.trim_matches(['[', ']']).parse::<IpAddr>().is_err()
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_named_public_hosts_are_asked() {
        let ask = |address: &str| super::public(&url::Url::parse(address).unwrap());
        assert!(ask("https://cdn.jsdelivr.net/gh/a/b/c.js"));
        for address in ["http://cdn.jsdelivr.net/a.js", "https://127.0.0.1/a.js", "https://[::1]/a.js", "https://2130706433/a.js", "https://localhost/a.js", "https://nas.local/a.js", "https://a:b@host.com/a.js", "https://host.com:8443/a.js", "file:///etc/hosts"] {
            assert!(!ask(address), "{address}");
        }
    }
}
