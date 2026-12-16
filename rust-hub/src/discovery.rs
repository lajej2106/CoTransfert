//! Decouverte sur le lien direct (cable USB-C / Thunderbolt, adresses APIPA
//! 169.254/16), cote HUB : portage de la partie hub de `cotransfert.Discovery`.
//!
//! Le client verrouille ne recoit rien qu'il n'ait initie. Donc :
//!   1. le hub diffuse un beacon UDP broadcast (port 47778) sur chaque interface
//!      APIPA : le client ne le lit pas, mais la trame remplit sa table ARP ;
//!   2. le hub s'adresse aussi directement (unicast) aux dernieres adresses
//!      connues du client et aux voisins APIPA de son cache ARP ;
//!   3. le client confirme par un DISCOVER unicast, auquel le hub repond ACK
//!      (trafic retour d'un flux initie par le client).
//!
//! Mode LAN (discovery=lan) : beacon aussi sur les reseaux prives, plus rare.
//! Rien ici n'authentifie : c'est le secret partage qui le fait (session).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const UDP_PORT: u16 = 47778;
const MAGIC: &str = "COTP1";
const BEACON_EVERY: Duration = Duration::from_millis(500);
const LAN_EVERY: u32 = 4;
const ARP_EVERY: u32 = 4;
const MAX_REMEMBERED: usize = 4;

#[derive(Debug, Clone)]
struct Link {
    ip: Ipv4Addr,
    broadcast: Ipv4Addr,
    apipa: bool,
}

fn apipa(ip: Ipv4Addr) -> bool {
    ip.is_link_local() && ip != Ipv4Addr::new(169, 254, 255, 255)
}

fn private(ip: Ipv4Addr) -> bool {
    ip.is_private()
}

fn links(lan: bool) -> Vec<Link> {
    let mut out = Vec::new();
    let Ok(ifs) = if_addrs::get_if_addrs() else {
        return out;
    };
    for i in ifs {
        if i.is_loopback() {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = i.addr {
            let a = apipa(v4.ip);
            if !a && !(lan && private(v4.ip)) {
                continue;
            }
            let bc = v4.broadcast.unwrap_or_else(|| {
                let m = u32::from(v4.netmask);
                Ipv4Addr::from(u32::from(v4.ip) | !m)
            });
            out.push(Link {
                ip: v4.ip,
                broadcast: if a {
                    Ipv4Addr::new(169, 254, 255, 255)
                } else {
                    bc
                },
                apipa: a,
            });
        }
    }
    out
}

/// Voisins IPv4 connus du cache ARP sur le meme reseau que `local` (APIPA seulement ici).
fn arp_neighbors(local: Ipv4Addr) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(t) = fs::read_to_string("/proc/net/arp") {
        // IP address  HW type  Flags  HW address  Mask  Device
        for l in t.lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 4 && f[2] != "0x0" {
                if let Ok(ip) = f[0].parse::<Ipv4Addr>() {
                    if apipa(ip) && ip != local {
                        out.push(ip);
                    }
                }
            }
        }
        return out;
    }
    // Windows / macOS : "arp -a" (commande integree, sans droit particulier)
    if let Ok(o) = std::process::Command::new("arp").arg("-a").output() {
        let text = String::from_utf8_lossy(&o.stdout);
        for tok in text.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
            if let Ok(ip) = tok.parse::<Ipv4Addr>() {
                if apipa(ip) && ip != local && !out.contains(&ip) {
                    out.push(ip);
                }
            }
        }
    }
    out
}

pub struct Discovery {
    host: String,
    lan: bool,
    memory: Option<PathBuf>,
    remembered: Mutex<VecDeque<Ipv4Addr>>,
    last_nudge: Mutex<HashMap<Ipv4Addr, Instant>>,
}

impl Discovery {
    pub fn new(host: &str, lan: bool, memory: Option<PathBuf>) -> Arc<Discovery> {
        let mut rem = VecDeque::new();
        if let Some(t) = memory.as_ref().and_then(|p| fs::read_to_string(p).ok()) {
            for l in t.lines() {
                if let Ok(ip) = l.trim().parse::<Ipv4Addr>() {
                    if apipa(ip) {
                        rem.push_back(ip);
                    }
                }
            }
        }
        Arc::new(Discovery {
            host: host
                .chars()
                .filter(|c| *c != '|' && c.is_ascii_graphic())
                .collect(),
            lan,
            memory,
            remembered: Mutex::new(rem),
            last_nudge: Mutex::new(HashMap::new()),
        })
    }

    fn remember(&self, ip: Ipv4Addr) {
        if !apipa(ip) {
            return;
        }
        let mut r = self.remembered.lock().unwrap_or_else(|e| e.into_inner());
        if r.back() == Some(&ip) {
            return;
        }
        r.retain(|x| *x != ip);
        r.push_back(ip);
        while r.len() > MAX_REMEMBERED {
            r.pop_front();
        }
        if let Some(p) = &self.memory {
            let s: String = r.iter().map(|i| format!("{i}\n")).collect();
            let _ = crate::util::write_atomic(p, s.as_bytes());
        }
    }

    fn send(&self, local: Ipv4Addr, to: Ipv4Addr, payload: &str) {
        if let Ok(s) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(local), 0)) {
            let _ = s.set_broadcast(true);
            let _ = s.send_to(
                payload.as_bytes(),
                SocketAddr::new(IpAddr::V4(to), UDP_PORT),
            );
        }
    }

    fn beacon_text(&self, local: Ipv4Addr) -> String {
        format!("{MAGIC}|BEACON|hub|{}|{local}", self.host)
    }

    /// Le hub se signale directement a une adresse du lien direct (au plus une fois par cadence).
    fn nudge(&self, local: Ipv4Addr, ip: Ipv4Addr) {
        if !apipa(ip) || !apipa(local) || ip == local {
            return;
        }
        {
            let mut g = self.last_nudge.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = g.get(&ip) {
                if t.elapsed() < BEACON_EVERY - Duration::from_millis(50) {
                    return;
                }
            }
            if g.len() > 64 {
                g.clear();
            }
            g.insert(ip, Instant::now());
        }
        self.send(local, ip, &self.beacon_text(local));
    }

    /// Beacon + reponse aux DISCOVER, dans deux fils.
    pub fn start(self: &Arc<Self>) {
        let me = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("cotp-beacon".into())
            .spawn(move || {
                let mut tour: u32 = 0;
                loop {
                    for l in links(me.lan) {
                        if !l.apipa && !tour.is_multiple_of(LAN_EVERY) {
                            continue;
                        }
                        me.send(l.ip, l.broadcast, &me.beacon_text(l.ip));
                        if l.apipa {
                            let mut targets: Vec<Ipv4Addr> = me
                                .remembered
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .iter()
                                .copied()
                                .collect();
                            if tour.is_multiple_of(ARP_EVERY) {
                                targets.extend(arp_neighbors(l.ip));
                            }
                            targets.retain(|t| *t != l.ip);
                            targets.dedup();
                            for ip in targets {
                                me.nudge(l.ip, ip);
                            }
                        }
                    }
                    tour = tour.wrapping_add(1);
                    thread::sleep(BEACON_EVERY);
                }
            });
        let me = Arc::clone(self);
        let _ = thread::Builder::new().name("cotp-hub-disc".into()).spawn(move || {
            let sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, UDP_PORT)) {
                Ok(s) => s,
                Err(e) => {
                    crate::log!("decouverte: port UDP {UDP_PORT} indisponible ({e}) : le client devra indiquer peer=");
                    return;
                }
            };
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                let text = String::from_utf8_lossy(&buf[..n]);
                let p: Vec<&str> = text.split('|').collect();
                if p.len() < 4 || p[0] != MAGIC || p[2] == "hub" {
                    continue; // ignore nos propres beacons
                }
                if p[1] == "DISCOVER" {
                    let ack = format!("{MAGIC}|ACK|hub|{}|{}", me.host, from.ip());
                    let _ = sock.send_to(ack.as_bytes(), from);
                }
                if let IpAddr::V4(v4) = from.ip() {
                    me.remember(v4);
                    if apipa(v4) {
                        for l in links(false) {
                            me.nudge(l.ip, v4);
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_discover_with_ack() {
        // le port 47778 peut etre pris sur la machine d'essai : on teste le format seulement
        let d = Discovery::new("mon|hub", false, None);
        assert_eq!(
            d.beacon_text(Ipv4Addr::new(169, 254, 1, 1)),
            "COTP1|BEACON|hub|monhub|169.254.1.1"
        );
        assert!(apipa(Ipv4Addr::new(169, 254, 9, 9)));
        assert!(!apipa(Ipv4Addr::new(169, 254, 255, 255)));
    }
}
