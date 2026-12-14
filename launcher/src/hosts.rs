//! The hosts the window lists: those answering on the network right now,
//! and those connected to before. Also what the window remembers between
//! runs, in a small settings file.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deskbridge_protocol::DEFAULT_PORT;
use deskbridge_protocol::conf::{self, Conf};
use deskbridge_protocol::discovery::{self, Found};

use crate::session::Options;

/// A host that was connected to before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// What was typed or picked to reach it: an IP or a name, maybe with a port.
    pub address: String,
    pub name: String,
}

/// What the window remembers between runs. Never a password: see `secret`.
pub struct Settings {
    path: PathBuf,
    pub hosts: Vec<Saved>,
    /// The address connected to last, to start with.
    pub last: String,
    pub options: Options,
}

impl Settings {
    const MOST_HOSTS: usize = 12;

    pub fn load() -> Self {
        let path = conf::folder().join("window.conf");
        Self::read(&Conf::load(&path), path)
    }

    fn read(conf: &Conf, path: PathBuf) -> Self {
        let hosts = conf.all("host").filter_map(|line| {
            let (address, name) = line.split_once('|').unwrap_or((line, ""));
            let (address, name) = (address.trim(), name.trim());
            (!address.is_empty()).then(|| Saved { address: address.into(), name: name.into() })
        });
        let options = Options {
            all_displays: conf.flag("all_displays", true),
            view_only: conf.flag("view_only", false),
            sound: conf.flag("sound", true),
            clipboard: conf.flag("clipboard", true),
            files: conf.flag("files", true),
        };
        Self { path, hosts: hosts.collect(), last: conf.get("last").unwrap_or_default().to_string(), options }
    }

    fn write(&self) -> Conf {
        let mut conf = Conf::default();
        conf.set_all("host", self.hosts.iter().map(|host| format!("{} | {}", host.address, host.name.replace('|', "/"))));
        conf.set("last", &self.last);
        let Options { all_displays, view_only, sound, clipboard, files } = self.options;
        for (key, on) in [("all_displays", all_displays), ("view_only", view_only), ("sound", sound)] {
            conf.set(key, on);
        }
        conf.set("clipboard", clipboard);
        conf.set("files", files);
        conf
    }

    pub fn save(&self) {
        // Losing these is a nuisance, not a failure: carry on without.
        let _ = self.write().save(&self.path, false);
    }

    /// Put the host that was just connected to at the top of the list.
    pub fn connected_to(&mut self, address: &str, name: &str) {
        self.hosts.retain(|host| !same_address(&host.address, address));
        self.hosts.insert(0, Saved { address: address.to_string(), name: name.to_string() });
        self.hosts.truncate(Self::MOST_HOSTS);
        self.last = address.to_string();
        self.save();
    }

    pub fn forget(&mut self, address: &str) {
        self.hosts.retain(|host| !same_address(&host.address, address));
        if same_address(&self.last, address) {
            self.last.clear();
        }
        self.save();
    }
}

/// An address as the window shows it: without the port everybody uses.
pub fn short_address(addr: SocketAddr) -> String {
    if addr.port() == DEFAULT_PORT { addr.ip().to_string() } else { addr.to_string() }
}

/// The address with its port, if it is an IP address and not a name.
fn as_socket(address: &str) -> Option<SocketAddr> {
    let address = address.trim();
    address.parse().ok().or_else(|| address.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, DEFAULT_PORT)))
}

/// Whether two typed addresses mean the same host.
pub fn same_address(a: &str, b: &str) -> bool {
    match (as_socket(a), as_socket(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a.trim().eq_ignore_ascii_case(b.trim()),
    }
}

/// A line of the window's list of hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// What to connect to.
    pub address: String,
    pub name: String,
    pub state: RowState,
    /// Whether it is among the hosts connected to before.
    pub saved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    /// It answered just now.
    Here,
    /// It answered, but runs another version of DeskBridge.
    OtherVersion,
    /// Connected to before; no answer now. It may still be reachable: some
    /// networks don't pass the question on.
    Silent,
}

/// The list: hosts that answer first, then those only remembered.
pub fn rows(found: &[Found], saved: &[Saved]) -> Vec<Row> {
    let known = |address: &str| saved.iter().any(|host| same_address(&host.address, address));
    let mut rows: Vec<Row> = found
        .iter()
        .map(|host| {
            let address = short_address(host.addr);
            let state = if host.usable() { RowState::Here } else { RowState::OtherVersion };
            Row { saved: known(&address), address, name: host.name.clone(), state }
        })
        .collect();
    for host in saved {
        if !rows.iter().any(|row| same_address(&row.address, &host.address)) {
            let name = if host.name.is_empty() { host.address.clone() } else { host.name.clone() };
            rows.push(Row { address: host.address.clone(), name, state: RowState::Silent, saved: true });
        }
    }
    rows
}

/// Keeps asking the network which hosts are there.
pub struct Finder {
    found: Arc<Mutex<Vec<Found>>>,
    searched: Arc<AtomicBool>,
    also: Arc<Mutex<Vec<IpAddr>>>,
}

impl Finder {
    /// How many rounds a host may miss before it leaves the list: one lost
    /// answer shouldn't make it flicker.
    const MAY_MISS: u32 = 2;

    /// Start searching. `woke` is called when the list may have changed.
    pub fn start(woke: impl Fn() + Send + 'static) -> Self {
        let finder =
            Self { found: Arc::default(), searched: Arc::default(), also: Arc::default() };
        let (found, searched, also) = (finder.found.clone(), finder.searched.clone(), finder.also.clone());
        let search = move || {
            let mut seen: Vec<(Found, u32)> = Vec::new();
            loop {
                let ask = also.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let answered = discovery::find(Duration::from_millis(1200), &ask);
                for (_, missed) in &mut seen {
                    *missed += 1;
                }
                for host in answered {
                    seen.retain(|(known, _)| known.addr != host.addr);
                    seen.push((host, 0));
                }
                seen.retain(|(_, missed)| *missed <= Self::MAY_MISS);
                let mut list: Vec<Found> = seen.iter().map(|(host, _)| host.clone()).collect();
                list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.addr.cmp(&b.addr)));
                let changed = {
                    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
                    let changed = *found != list;
                    *found = list;
                    changed
                };
                let first = !searched.swap(true, Ordering::AcqRel);
                if changed || first {
                    woke();
                }
                std::thread::sleep(Duration::from_millis(1800));
            }
        };
        let _ = std::thread::Builder::new().name("find-hosts".into()).spawn(search);
        finder
    }

    pub fn found(&self) -> Vec<Found> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Whether the network has been asked at least once.
    pub fn searched(&self) -> bool {
        self.searched.load(Ordering::Acquire)
    }

    /// Hosts to ask directly as well: those remembered, which a broadcast
    /// may not reach.
    pub fn also_ask(&self, saved: &[Saved]) {
        let ips = saved.iter().filter_map(|host| as_socket(&host.address)).map(|addr| addr.ip()).collect();
        *self.also.lock().unwrap_or_else(PoisonError::into_inner) = ips;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(addr: &str, name: &str, protocol: u32) -> Found {
        Found { addr: addr.parse().unwrap(), name: name.into(), os: "macos".into(), protocol }
    }

    #[test]
    fn addresses_are_compared_as_hosts_not_as_text() {
        assert!(same_address("192.168.1.23", "192.168.1.23:5960"));
        assert!(!same_address("192.168.1.23", "192.168.1.23:6000"));
        assert!(same_address(" Studio.local ", "studio.local"));
        assert!(!same_address("studio.local", "192.168.1.23"));
        assert_eq!(short_address("192.168.1.23:5960".parse().unwrap()), "192.168.1.23");
        assert_eq!(short_address("192.168.1.23:6000".parse().unwrap()), "192.168.1.23:6000");
    }

    #[test]
    fn hosts_that_answer_come_first_and_remembered_ones_are_not_listed_twice() {
        let current = deskbridge_protocol::PROTOCOL_VERSION;
        let answering = [found("192.168.1.23:5960", "Studio", current), found("192.168.1.40:5960", "Old Mac", current - 1)];
        let saved = [
            Saved { address: "192.168.1.23".into(), name: "Studio".into() },
            Saved { address: "office-mac.local".into(), name: String::new() },
        ];
        let rows = rows(&answering, &saved);
        let summary: Vec<_> = rows.iter().map(|row| (row.address.as_str(), row.name.as_str(), row.state, row.saved)).collect();
        assert_eq!(
            summary,
            [
                ("192.168.1.23", "Studio", RowState::Here, true),
                ("192.168.1.40", "Old Mac", RowState::OtherVersion, false),
                ("office-mac.local", "office-mac.local", RowState::Silent, true),
            ]
        );
    }

    #[test]
    fn what_the_window_remembers_survives_a_restart() {
        let mut settings = Settings::read(&Conf::default(), PathBuf::from("unused"));
        assert!(settings.options.all_displays && settings.options.sound && !settings.options.view_only);
        settings.path = std::env::temp_dir().join(format!("deskbridge-window-test-{}", std::process::id())).join("w.conf");
        settings.options.view_only = true;
        settings.connected_to("192.168.1.23", "Studio | 2");
        settings.connected_to("10.0.0.7:6000", "Laptop");
        settings.connected_to("192.168.1.23:5960", "Studio");

        let again = Settings::read(&Conf::load(&settings.path), settings.path.clone());
        let hosts: Vec<_> = again.hosts.iter().map(|host| (host.address.as_str(), host.name.as_str())).collect();
        assert_eq!(hosts, [("192.168.1.23:5960", "Studio"), ("10.0.0.7:6000", "Laptop")]);
        assert_eq!(again.last, "192.168.1.23:5960");
        assert!(again.options.view_only);
        assert!(!std::fs::read_to_string(&settings.path).unwrap().contains("password"));

        let mut again = again;
        again.forget("192.168.1.23");
        assert_eq!((again.hosts.len(), again.last.as_str()), (1, ""));
        std::fs::remove_dir_all(settings.path.parent().unwrap()).unwrap();
    }
}
