//! Which of your Circle machines are close by, so Omarchy can offer Reach only
//! when there's something next to you to reach.
//!
//! Close by means its .local name answers on one of this machine's networks.
//! That's a stand-in for "on the same desk" until Reach can listen for Bluetooth
//! beacons.

use std::collections::HashSet;
use std::net::{ToSocketAddrs, UdpSocket};
use std::process::Command;
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::debug;
use crate::events::{Event, EventTx};
use crate::ring::{self, Ring};

const CHECK_EVERY: Duration = Duration::from_secs(15);
/// Asking Circle who's online is more work, so it's done less often.
const ONLINE_CHECK_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Circle {
    /// This machine is in a Circle with at least one other.
    pub up: bool,
    /// This machine's name in it (which may differ from its hostname).
    pub name: Option<String>,
    pub peers: Vec<Peer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Peer {
    pub name: String,
    pub online: bool,
    pub nearby: bool,
}

fn describe(ring: Option<Ring>, near: &HashSet<String>, online: &HashSet<String>) -> Circle {
    let Some(ring) = ring else { return Circle::default() };
    let mut peers: Vec<Peer> = ring
        .machines
        .into_iter()
        .map(|m| {
            let nearby = near.contains(&m.name);
            Peer { online: nearby || online.contains(&m.name), nearby, name: m.name }
        })
        .collect();
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    Circle { up: true, name: Some(ring.name), peers }
}

/// The machines whose .local name answers here. Asked all at once, since each one
/// that's away takes seconds to give up on.
fn on_this_network(ring: &Ring) -> HashSet<String> {
    let asking: Vec<_> = ring
        .machines
        .iter()
        .filter_map(|m| Some((m.name.clone(), m.lan_host.clone()?)))
        .map(|(name, host)| {
            thread::spawn(move || {
                // A machine that has taken over the name counts, but not when that's this one,
                // which is the only one that can use the address itself.
                let mut found = (host.as_str(), 0).to_socket_addrs().ok()?;
                found.any(|address| UdpSocket::bind(address).is_err()).then_some(name)
            })
        })
        .collect();
    asking.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
}

/// The machines Circle can tell are online.
fn online() -> HashSet<String> {
    let Ok(out) = Command::new("omarchy-circle-status").arg("--json").output() else { return HashSet::new() };
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let peers = status["peers"].as_array().cloned().unwrap_or_default();
    peers
        .iter()
        .filter(|p| matches!(p["state"].as_str(), Some("online" | "reachable")))
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect()
}

/// Ask what's around right now, which can take a few seconds.
pub fn query() -> Circle {
    let ring = ring::load();
    let near = ring.as_ref().map(on_this_network).unwrap_or_default();
    let online = if ring.is_some() { online() } else { HashSet::new() };
    describe(ring, &near, &online)
}

/// Check every little while, and report when the answer changes. Unpark the thread
/// to check now.
pub fn watch(events: EventTx) -> Thread {
    let checking = thread::spawn(move || {
        let mut last: Option<Circle> = None;
        let mut asked: Option<(Instant, HashSet<String>)> = None;
        loop {
            let ring = ring::load();
            let near = ring.as_ref().map(on_this_network).unwrap_or_default();
            if ring.is_none() {
                asked = None;
            } else if asked.as_ref().is_none_or(|(at, _)| at.elapsed() >= ONLINE_CHECK_EVERY) {
                asked = Some((Instant::now(), online()));
            }
            let known = asked.as_ref().map(|(_, names)| names.clone()).unwrap_or_default();
            let circle = describe(ring, &near, &known);
            if last.as_ref() != Some(&circle) {
                debug!("circle: {circle:?}");
                events.send(Event::Circle(circle.clone()));
                last = Some(circle);
            }
            thread::park_timeout(CHECK_EVERY);
        }
    });
    checking.thread().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_circle_with_whats_near_and_online() {
        let ring = ring::parse(r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {
                "laptop": {"host_key": "L"}, "tower": {"host_key": "T"}, "attic": {"host_key": "A"}}}"#);
        let near = HashSet::from(["tower".to_string()]);
        let online = HashSet::from(["attic".to_string()]);
        let c = describe(ring, &near, &online);
        assert!(c.up);
        assert_eq!(c.name.as_deref(), Some("desk"));
        let seen: Vec<_> = c.peers.iter().map(|p| (p.name.as_str(), p.online, p.nearby)).collect();
        assert_eq!(seen, [("attic", true, false), ("laptop", false, false), ("tower", true, true)]);
    }

    #[test]
    fn no_circle_is_down() {
        assert_eq!(describe(None, &HashSet::new(), &HashSet::new()), Circle::default());
    }
}
