//! Etat des dossiers (ce poste et le pair), pour l'API locale `/api/status`
//! (meme forme JSON que l'agent Java, lue par le serveur MCP) et pour les cadres
//! OP_STATUS remontes au pair.

use crate::util::jq;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

pub const CH_ACTIVE: &str = "active";
pub const CH_READY: &str = "ready";
pub const CH_WAITING: &str = "waiting";
pub const CH_DOWN: &str = "down";
pub const CH_OFF: &str = "off";
const KNOWN: [&str; 4] = ["direct", "webdav", "drime", "disque"];
const DIRECT_FRESH_MS: i64 = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Offline,
    Connecting,
    Syncing,
    UpToDate,
    Conflict,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Offline => "OFFLINE",
            State::Connecting => "CONNECTING",
            State::Syncing => "SYNCING",
            State::UpToDate => "UP_TO_DATE",
            State::Conflict => "CONFLICT",
        }
    }
}

#[derive(Debug, Clone)]
struct Root {
    path: String,
    state: State,
    remaining: i64,
    conflicts: usize,
    last: String,
    channel: String,
    channel_info: String,
    selected: String,
    planned: bool,
    chan: BTreeMap<String, (String, String)>,
}

impl Root {
    fn new() -> Root {
        Root {
            path: String::new(),
            state: State::Offline,
            remaining: 0,
            conflicts: 0,
            last: String::new(),
            channel: String::new(),
            channel_info: String::new(),
            selected: String::new(),
            planned: false,
            chan: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct PeerRoot {
    /// Poste client de ce dossier (plusieurs clients possibles).
    host: String,
    state: String,
    remaining: i64,
    conflicts: i64,
    last: String,
    channel: String,
    updated: i64,
}

struct Inner {
    host: String,
    order: Vec<String>,
    roots: BTreeMap<String, Root>,
    selected_channel: String,
    configured: bool,
    /// Objet JSON du relais clavier-souris, fourni par `km`.
    km: String,
    peer_host: String,
    peer_seen: i64,
    peer_seen_direct: i64,
    peer_roots: BTreeMap<String, PeerRoot>,
}

fn inner() -> &'static Mutex<Inner> {
    static S: OnceLock<Mutex<Inner>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(Inner {
            host: crate::util::hostname(),
            order: Vec::new(),
            roots: BTreeMap::new(),
            selected_channel: String::new(),
            configured: false,
            km: "{\"enabled\":false,\"available\":false,\"problem\":\"\",\"linked\":false,\"peerReady\":false,\"state\":\"idle\"}".into(),
            peer_host: String::new(),
            peer_seen: 0,
            peer_seen_direct: 0,
            peer_roots: BTreeMap::new(),
        })
    })
}

fn with<T>(f: impl FnOnce(&mut Inner) -> T) -> T {
    let mut g = inner().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

fn with_root<T>(name: &str, f: impl FnOnce(&mut Root) -> T) -> T {
    with(|i| {
        if !i.roots.contains_key(name) {
            i.order.push(name.to_string());
            i.roots.insert(name.to_string(), Root::new());
        }
        f(i.roots.get_mut(name).expect("dossier present"))
    })
}

pub fn host() -> String {
    with(|i| i.host.clone())
}

pub fn set_configured(selected: &str, configured: bool) {
    with(|i| {
        i.selected_channel = selected.to_string();
        i.configured = configured;
    })
}

pub fn set_km(json: String) {
    with(|i| i.km = json)
}

pub fn set_path(name: &str, path: &str) {
    with_root(name, |r| r.path = path.to_string());
}
pub fn set_state(name: &str, s: State) {
    with_root(name, |r| r.state = s);
}
pub fn set_channel(name: &str, ch: &str) {
    with_root(name, |r| r.channel = ch.to_string());
}
pub fn set_channel_info(name: &str, info: &str) {
    with_root(name, |r| r.channel_info = info.to_string());
}
pub fn log(name: &str, line: &str) {
    with_root(name, |r| r.last = line.to_string());
}
pub fn set_remaining(name: &str, n: i64) {
    with_root(name, |r| r.remaining = n.max(0));
}
pub fn add_remaining(name: &str, d: i64) {
    with_root(name, |r| r.remaining = (r.remaining + d).max(0));
}
pub fn dec_remaining(name: &str) {
    add_remaining(name, -1);
}

/// Etat d'apres le travail restant et les conflits en attente.
pub fn recompute(name: &str, connected: bool) {
    let waiting = crate::conflicts::count(name);
    with_root(name, |r| {
        r.conflicts = waiting;
        r.state = if r.remaining > 0 {
            State::Syncing
        } else if waiting > 0 {
            State::Conflict
        } else if connected {
            State::UpToDate
        } else {
            State::Offline
        };
    });
}

/// Payload d'un cadre OP_STATUS : host TAB etat TAB restants TAB conflits TAB derniere ligne.
pub fn status_payload(name: &str) -> String {
    let host = host();
    with_root(name, |r| {
        let safe = r.last.replace(['\t', '\n'], " ");
        format!(
            "{host}\t{}\t{}\t{}\t{safe}",
            r.state.name(),
            r.remaining,
            r.conflicts
        )
    })
}

/// Canaux d'un dossier : choisi, et ceux qui ne sont pas utilisables (id -> raison).
pub fn set_channel_plan(name: &str, selected: &str, off: &BTreeMap<String, String>) {
    with_root(name, |r| {
        for id in KNOWN {
            let why = off.get(id);
            let st = if id == selected {
                match why {
                    Some(w) => (CH_DOWN.to_string(), w.clone()),
                    None if id == "direct" => (CH_WAITING.to_string(), String::new()),
                    None => (CH_DOWN.to_string(), "verification en cours".to_string()),
                }
            } else {
                match why {
                    Some(w) => (CH_OFF.to_string(), w.clone()),
                    None => (CH_READY.to_string(), String::new()),
                }
            };
            r.chan.insert(id.to_string(), st);
        }
        r.selected = selected.to_string();
        r.planned = true;
    });
}

pub fn set_channel_state(name: &str, id: &str, state: &str, detail: &str) {
    with_root(name, |r| {
        if id != r.selected || ![CH_ACTIVE, CH_WAITING, CH_DOWN].contains(&state) {
            return;
        }
        let d: String = detail
            .replace(['\n', '\r'], " ")
            .chars()
            .take(200)
            .collect();
        r.chan.insert(id.to_string(), (state.to_string(), d));
    });
}

/// Rapport d'etat recu du pair par un cadre OP_STATUS.
pub fn peer_report(payload: &str, name: &str, channel: &str) {
    let f: Vec<&str> = payload.splitn(5, '\t').collect();
    if f.len() < 4 {
        return;
    }
    let now = crate::util::now_millis();
    let ch = if channel.trim().is_empty() {
        "direct".to_string()
    } else {
        channel.trim().to_string()
    };
    with(|i| {
        if !f[0].is_empty() {
            i.peer_host = f[0].to_string();
        }
        i.peer_roots.insert(
            name.to_string(),
            PeerRoot {
                host: f[0].to_string(),
                state: f[1].to_string(),
                remaining: f[2].parse().unwrap_or(0),
                conflicts: f[3].parse().unwrap_or(0),
                last: f.get(4).map(|s| s.to_string()).unwrap_or_default(),
                channel: ch.clone(),
                updated: now,
            },
        );
        i.peer_seen = now;
        if ch == "direct" {
            i.peer_seen_direct = now;
        }
    });
}

fn shown(i: &Inner, name: &str, r: &Root) -> String {
    if r.state != State::UpToDate || !r.planned {
        return r.state.name().into();
    }
    let Some(st) = (if r.selected.is_empty() {
        None
    } else {
        r.chan.get(&r.selected)
    }) else {
        return State::Offline.name().into();
    };
    if st.0 != CH_ACTIVE {
        return "WAITING".into();
    }
    if r.selected != "direct" {
        // canal par lots : "a jour" seulement une fois le pair vu sur ce canal
        match i.peer_roots.get(name) {
            Some(p) if p.channel == r.selected => {}
            _ => return "WAITING".into(),
        }
    }
    r.state.name().into()
}

/// Corps de GET /api/status (meme forme que l'agent Java).
pub fn json() -> String {
    with(|i| {
        let now = crate::util::now_millis();
        let mut sb = format!(
            "{{\"updated\":{now},\"self\":{{\"host\":{},\"role\":\"hub\"",
            jq(&i.host)
        );
        let mut global = State::Offline;
        let rank = |s: State| match s {
            State::Syncing => 4,
            State::Conflict => 3,
            State::UpToDate => 2,
            State::Connecting => 1,
            State::Offline => 0,
        };
        for r in i.roots.values() {
            if rank(r.state) > rank(global) {
                global = r.state;
            }
        }
        sb.push_str(&format!(",\"global\":{},\"roots\":[", jq(global.name())));
        let mut first = true;
        for name in &i.order {
            let Some(r) = i.roots.get(name) else { continue };
            if !first {
                sb.push(',');
            }
            first = false;
            sb.push_str(&format!(
                "{{\"name\":{},\"path\":{},\"state\":{},\"remaining\":{},\"conflicts\":{},\"last\":{},\"channel\":{},\"channelInfo\":{},\"channels\":[",
                jq(name),
                jq(&r.path),
                jq(&shown(i, name, r)),
                r.remaining,
                r.conflicts,
                jq(&r.last),
                jq(&r.selected),
                jq(&r.channel_info)
            ));
            let mut fc = true;
            for id in KNOWN {
                let (st, det) = r
                    .chan
                    .get(id)
                    .cloned()
                    .unwrap_or((CH_OFF.into(), "non configure".into()));
                if !fc {
                    sb.push(',');
                }
                fc = false;
                sb.push_str(&format!(
                    "{{\"id\":{},\"label\":{},\"selected\":{},\"state\":{},\"detail\":{}}}",
                    jq(id),
                    jq(id),
                    id == r.selected,
                    jq(&st),
                    jq(&det)
                ));
            }
            sb.push_str("]}");
        }
        sb.push_str(&format!(
            "],\"configured\":{},\"channel\":{},\"boot\":0,\"update\":{{}},\"km\":{}}}",
            i.configured,
            jq(&i.selected_channel),
            i.km
        ));
        let age = if i.peer_seen == 0 {
            -1
        } else {
            (now - i.peer_seen).max(0)
        };
        sb.push_str(&format!(
            ",\"peer\":{{\"host\":{},\"connected\":{},\"seen\":{},\"age\":{},\"roots\":[",
            jq(&i.peer_host),
            now - i.peer_seen_direct < DIRECT_FRESH_MS,
            i.peer_seen > 0,
            age
        ));
        let mut first = true;
        for (name, p) in &i.peer_roots {
            if !first {
                sb.push(',');
            }
            first = false;
            let age = (now - p.updated).max(0);
            let live = p.channel != "direct" || age < DIRECT_FRESH_MS;
            sb.push_str(&format!(
                "{{\"name\":{},\"host\":{},\"state\":{},\"remaining\":{},\"conflicts\":{},\"last\":{},\"channel\":{},\"age\":{},\"live\":{}}}",
                jq(name),
                jq(&p.host),
                jq(&p.state),
                p.remaining,
                p.conflicts,
                jq(&p.last),
                jq(&p.channel),
                age,
                live
            ));
        }
        sb.push_str("]}}");
        sb
    })
}
