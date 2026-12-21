//! Etat des dossiers relayes, pour l'API locale `/api/status` (meme forme JSON que
//! l'agent Java). Le hub n'a pas de fichiers : pour chaque client il connait le
//! lien (absent, en attente, relie) et le dernier etat que ce client a annonce.

use crate::util::jq;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const DIRECT_FRESH_MS: i64 = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Absent,
    Waiting,
    Paired,
}

struct Report {
    host: String,
    state: String,
    remaining: i64,
    conflicts: i64,
    last: String,
    updated: i64,
}

struct Root {
    name: String,
    link: Link,
    frames: u64,
    bytes: u64,
}

struct Inner {
    host: String,
    roots: Vec<Root>,
    reports: BTreeMap<String, Report>,
    /// Objet JSON du relais clavier-souris, fourni par `km`.
    km: String,
}

fn with<T>(f: impl FnOnce(&mut Inner) -> T) -> T {
    static S: OnceLock<Mutex<Inner>> = OnceLock::new();
    let m = S.get_or_init(|| {
        Mutex::new(Inner {
            host: crate::util::hostname(),
            roots: Vec::new(),
            reports: BTreeMap::new(),
            km: "{\"enabled\":false,\"available\":false,\"problem\":\"\",\"linked\":false,\"peerReady\":false,\"state\":\"idle\"}".into(),
        })
    });
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

fn with_root(name: &str, f: impl FnOnce(&mut Root)) {
    with(|i| {
        if let Some(r) = i.roots.iter_mut().find(|r| r.name == name) {
            f(r);
        }
    })
}

pub fn set_roots(names: &[String]) {
    with(|i| {
        i.roots = names
            .iter()
            .map(|n| Root {
                name: n.clone(),
                link: Link::Absent,
                frames: 0,
                bytes: 0,
            })
            .collect()
    })
}

pub fn set_km(json: String) {
    with(|i| i.km = json)
}

pub fn set_link(name: &str, link: Link) {
    with_root(name, |r| r.link = link);
}

/// Un cadre de ce client a ete transmis a l'autre.
pub fn count(name: &str, bytes: u64) {
    with_root(name, |r| {
        r.frames += 1;
        r.bytes += bytes;
    });
}

/// Cadre OP_STATUS d'un client : host TAB etat TAB restants TAB conflits TAB derniere ligne.
pub fn report(name: &str, payload: &str) {
    let f: Vec<&str> = payload.splitn(5, '\t').collect();
    if f.len() < 4 {
        return;
    }
    let r = Report {
        host: f[0].to_string(),
        state: f[1].to_string(),
        remaining: f[2].parse().unwrap_or(0),
        conflicts: f[3].parse().unwrap_or(0),
        last: f.get(4).map(|s| s.to_string()).unwrap_or_default(),
        updated: crate::util::now_millis(),
    };
    with(|i| i.reports.insert(name.to_string(), r));
}

/// Corps de GET /api/status.
pub fn json() -> String {
    with(|i| {
        let now = crate::util::now_millis();
        let rank = |s: &str| match s {
            "SYNCING" => 4,
            "CONFLICT" => 3,
            "UP_TO_DATE" => 2,
            "WAITING" => 1,
            _ => 0,
        };
        let mut global = "OFFLINE";
        let mut roots = Vec::new();
        for r in &i.roots {
            let live = i
                .reports
                .get(&r.name)
                .filter(|p| r.link == Link::Paired && now - p.updated < DIRECT_FRESH_MS);
            let (state, chan, detail) = match r.link {
                Link::Absent => ("OFFLINE", "waiting", "client non connecte"),
                Link::Waiting => ("WAITING", "waiting", "en attente de l'autre client"),
                // relie mais encore muet : il parcourt son dossier
                Link::Paired => (live.map_or("SYNCING", |p| p.state.as_str()), "active", ""),
            };
            if rank(state) > rank(global) {
                global = state;
            }
            roots.push(format!(
                "{{\"name\":{},\"path\":\"\",\"state\":{},\"remaining\":{},\"conflicts\":{},\"last\":{},\"channel\":\"direct\",\"channelInfo\":{},\
                 \"channels\":[{{\"id\":\"direct\",\"label\":\"direct\",\"selected\":true,\"state\":{},\"detail\":{}}}]}}",
                jq(&r.name),
                jq(state),
                live.map_or(0, |p| p.remaining),
                live.map_or(0, |p| p.conflicts),
                jq(live.map_or("", |p| p.last.as_str())),
                jq(&format!("{} cadre(s), {} octet(s) transmis", r.frames, r.bytes)),
                jq(chan),
                jq(detail)
            ));
        }
        let peers: Vec<String> = i
            .reports
            .iter()
            .map(|(name, p)| {
                let age = (now - p.updated).max(0);
                format!(
                    "{{\"name\":{},\"host\":{},\"state\":{},\"remaining\":{},\"conflicts\":{},\"last\":{},\"channel\":\"direct\",\"age\":{age},\"live\":{}}}",
                    jq(name),
                    jq(&p.host),
                    jq(&p.state),
                    p.remaining,
                    p.conflicts,
                    jq(&p.last),
                    age < DIRECT_FRESH_MS
                )
            })
            .collect();
        let newest = i.reports.values().max_by_key(|p| p.updated);
        let age = newest.map_or(-1, |p| (now - p.updated).max(0));
        format!(
            "{{\"updated\":{now},\"self\":{{\"host\":{},\"role\":\"hub\",\"mode\":\"relais\",\"global\":{},\"roots\":[{}],\
             \"configured\":true,\"channel\":\"direct\",\"boot\":0,\"update\":{{}},\"km\":{}}},\
             \"peer\":{{\"host\":{},\"connected\":{},\"seen\":{},\"age\":{age},\"roots\":[{}]}}}}",
            jq(&i.host),
            jq(global),
            roots.join(","),
            i.km,
            jq(newest.map_or("", |p| p.host.as_str())),
            (0..DIRECT_FRESH_MS).contains(&age),
            newest.is_some(),
            peers.join(",")
        )
    })
}
