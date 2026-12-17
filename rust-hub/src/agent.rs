//! Orchestration du hub (partie hub de `cotransfert.Agent`) :
//!   - UN canal choisi par l'utilisateur (`channel=`) : `direct` (cable USB-C /
//!     Thunderbolt, ou tout lien ou le client joint le hub en TCP), `drime` ou
//!     `disque` ; jamais de bascule automatique ;
//!   - une session et UN SEUL moteur par dossier (verrou par dossier ; une
//!     reconnexion du client remplace la session precedente) ;
//!   - plusieurs clients peuvent partager un dossier du hub : un nom logique par
//!     client, tous sur le meme chemin (voir `state`) ;
//!   - changement de canal sans perte (spool garde, lots redeposes, abandon des
//!     lots seulement quand le lien direct a reconcilie) ;
//!   - API locale (meme routes que l'agent Java pour le serveur MCP) et routes
//!     `/maj` de mise a jour du client par le lien direct.

use crate::config::Config;
use crate::conflicts;
use crate::crypto::Key;
use crate::discovery::Discovery;
use crate::drime::DrimeRelayStore;
use crate::engine::{ConflictPolicy, Engine};
use crate::frame::{Header, MANIFEST_PATH, OP_FILE, OP_HELLO, OP_KM, OP_MANIFEST, PROTO_VERSION};
use crate::http::{self, Request, Response};
use crate::km;
use crate::mailbox::{self, Codec, MailboxSession, Options};
use crate::maj::MajRoutes;
use crate::session::{Session, TcpSession};
use crate::state;
use crate::status::{self, CH_ACTIVE, CH_DOWN, CH_WAITING};
use crate::store::{DirRelayStore, RelayStore};
use crate::util;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

pub const EXIT_RESTART: i32 = 75;
const RETRY_MIN_MS: u64 = 5_000;
const RETRY_MAX_MS: u64 = 300_000;
const RETRY_RESET_MS: i64 = 120_000;
const CHANNEL_FILE: &str = "canal.properties";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Agent {
    cfg: Config,
    conf_path: PathBuf,
    key: Option<Key>,
    channel: String,
    port: u16,
    master: bool,
    policy: ConflictPolicy,
    /// Session directe en cours par dossier (une reconnexion la remplace).
    active: Mutex<HashMap<String, (Arc<dyn Session>, IpAddr)>>,
    /// Un seul moteur par dossier.
    run_locks: HashMap<String, Arc<Mutex<()>>>,
    /// Un seul changement de canal a la fois.
    switch_lock: Mutex<()>,
    /// Relais clavier-souris entre deux clients.
    km: km::Relay,
}

impl Agent {
    pub fn new(cfg: Config, conf_path: PathBuf, key: Option<Key>, port: u16) -> Arc<Agent> {
        state::prepare(&cfg.roots);
        let run_locks = cfg
            .roots
            .iter()
            .map(|(n, _)| (n.clone(), Arc::new(Mutex::new(()))))
            .collect();
        Arc::new(Agent {
            channel: cfg.channel.clone(),
            master: cfg.is_master(),
            km: km::Relay::new(cfg.km_enabled, cfg.km_clipboard),
            policy: cfg.policy(),
            cfg,
            conf_path,
            key,
            port,
            active: Mutex::new(HashMap::new()),
            run_locks,
            switch_lock: Mutex::new(()),
        })
    }

    fn spool_of(name: &str, local: &Path) -> PathBuf {
        state::state_dir(name, local).join("mailbox")
    }

    /// Bloque indefiniment (ou rend une erreur de demarrage).
    pub fn run(self: &Arc<Self>) -> io::Result<()> {
        let configured = !self.cfg.roots.is_empty();
        status::set_configured(&self.channel, configured);
        let has_secret = self.key.is_some();
        for (name, dir) in &self.cfg.roots {
            if !dir.is_dir() {
                crate::log!(
                    "hub[{name}]: {} n'est pas un dossier : il sera ignore",
                    dir.display()
                );
            }
            conflicts::register(name, dir);
            status::set_path(name, &dir.to_string_lossy());
            let mut off = BTreeMap::new();
            for id in ["direct", "webdav", "drime", "disque"] {
                let p = if id == "webdav" {
                    "non pris en charge par ce hub"
                } else {
                    self.cfg.channel_problem(id, name, has_secret)
                };
                if !p.is_empty() {
                    off.insert(id.to_string(), p.to_string());
                }
            }
            status::set_channel_plan(name, &self.channel, &off);
            status::recompute(name, false);
        }
        crate::log!(
            "hub {} : canal={}, maitre={}, conflits={:?}, dossiers={:?}, secret={}",
            util::hostname(),
            if self.channel.is_empty() {
                "aucun"
            } else {
                &self.channel
            },
            self.master,
            self.policy,
            self.cfg
                .roots
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            if has_secret { "oui" } else { "non" }
        );
        match self.channel.as_str() {
            "" => {
                crate::log!("hub : aucun canal choisi (channel=), rien n'est synchronise. Choisir direct, drime ou disque.");
                idle()
            }
            "direct" => {
                if self.cfg.km_enabled {
                    crate::log!(
                        "km: relais clavier-souris entre deux clients {}",
                        if has_secret {
                            "actif"
                        } else {
                            "indisponible : secret partage requis"
                        }
                    );
                }
                self.hub_direct()
            }
            id => {
                let mut started = 0;
                for (name, dir) in self.cfg.roots.clone() {
                    let problem = self.cfg.channel_problem(id, &name, has_secret);
                    if !problem.is_empty() {
                        status::set_channel_state(&name, id, CH_DOWN, problem);
                        crate::log!("hub[{name}]: canal {id} inutilisable ({problem}) : dossier non synchronise");
                        continue;
                    }
                    if !dir.is_dir() {
                        continue;
                    }
                    self.prepare_channel(&name, &dir, id, 30_000);
                    let me = Arc::clone(self);
                    let (n2, d2, id2) = (name.clone(), dir.clone(), id.to_string());
                    thread::Builder::new()
                        .name(format!("cotp-lots-{name}"))
                        .spawn(move || me.batch_loop(&n2, &d2, &id2))?;
                    started += 1;
                }
                if started == 0 {
                    crate::log!(
                        "hub : canal {id} inutilisable pour tous les dossiers (voir ci-dessus)"
                    );
                }
                idle()
            }
        }
    }

    fn make_store(&self, id: &str, root: &str) -> Arc<dyn RelayStore> {
        match id {
            "drime" => Arc::new(DrimeRelayStore::new(
                &self.cfg.drime_url,
                &self.cfg.drime_token,
                &self.cfg.drime_folder,
                self.cfg.drime_workspace,
                &self.cfg.proxy,
            )),
            _ => Arc::new(DirRelayStore::new(&self.cfg.relay_for(root))),
        }
    }

    // =========================================================================
    //  Lien direct
    // =========================================================================

    fn hub_direct(self: &Arc<Self>) -> io::Result<()> {
        let memory = self
            .conf_path
            .parent()
            .map(|p| p.join("cotransfert-hub.voisins"));
        Discovery::new(&util::hostname(), self.cfg.discovery == "lan", memory).start();
        for (n, _) in &self.cfg.roots {
            status::set_channel_state(n, "direct", CH_WAITING, "client non connecte");
        }
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, self.port)).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "ecoute de synchronisation impossible sur le port {} ({e})",
                    self.port
                ),
            )
        })?;
        crate::log!(
            "hub: ecoute TCP sur :{}{}",
            self.port,
            if self.key.is_some() {
                ", sessions chiffrees"
            } else {
                " (en clair : lien direct et boucle locale seulement)"
            }
        );
        for c in listener.incoming() {
            let sock = match c {
                Ok(s) => s,
                Err(e) => {
                    crate::log!("hub: accept echoue ({e})");
                    continue;
                }
            };
            let Ok(peer) = sock.peer_addr() else {
                continue; // deja repartie
            };
            crate::log!("hub: connexion entrante depuis {peer}");
            let me = Arc::clone(self);
            thread::Builder::new()
                .name("cotp-session".into())
                .spawn(move || me.direct_connection(sock, peer))?;
        }
        Ok(())
    }

    fn direct_connection(self: &Arc<Self>, sock: std::net::TcpStream, peer: SocketAddr) {
        let s = match TcpSession::establish(sock, self.key.as_ref(), true) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                crate::log!("hub: {e}");
                return;
            }
        };
        let hello = match s.recv_header() {
            Ok(h) => h,
            Err(e) => {
                crate::log!("hub: session {peer} interrompue avant le HELLO ({e})");
                return;
            }
        };
        if hello.op == OP_KM {
            let refused = if self.key.is_none() {
                "secret partage requis (le clavier ne circule jamais en clair)".to_string()
            } else if hello.size != 0 || hello.hash != i64::from(km::VERSION) {
                format!(
                    "protocole v{} chez le client, v{} ici",
                    hello.hash,
                    km::VERSION
                )
            } else {
                self.km.serve(Arc::clone(&s), &peer.to_string());
                return;
            };
            crate::log!("hub: lien clavier-souris refuse depuis {peer} : {refused}");
            s.close();
            return;
        }
        if hello.op != OP_HELLO {
            crate::log!(
                "hub: handshake invalide (op={}), connexion fermee",
                hello.op
            );
            s.close();
            return;
        }
        let _ = s.copy_content(&hello, None);
        if hello.hash != PROTO_VERSION {
            crate::log!(
                "hub: client en protocole v{}, attendu v{PROTO_VERSION} -> mets a jour le jar du client (connexion fermee)",
                hello.hash
            );
            s.close();
            return;
        }
        let name = hello.rel_path.clone();
        let Some(local) = self.cfg.root(&name).cloned() else {
            crate::log!("hub: dossier inconnu demande par le pair: {name} (ajoute root.{name}= a cotransfert.conf)");
            s.close();
            return;
        };
        if !local.is_dir() {
            crate::log!(
                "hub[{name}]: {} introuvable, connexion fermee",
                local.display()
            );
            s.close();
            return;
        }
        let session: Arc<dyn Session> = s.clone();
        // une reconnexion remplace la session precedente de ce dossier (connexion morte)
        let previous = lock(&self.active).insert(name.clone(), (Arc::clone(&session), peer.ip()));
        if let Some((prev, ip)) = previous {
            crate::log!("hub[{name}]: nouvelle connexion du client, l'ancienne session est fermee");
            if ip != peer.ip() {
                crate::log!(
                    "[ATTENTION] hub[{name}]: {ip} puis {} utilisent le meme nom de dossier. Si ce sont deux postes, donner un nom a chacun (root.<Nom>= distincts, meme chemin sur le hub)",
                    peer.ip()
                );
            }
            prev.close();
        }
        let run_lock = Arc::clone(&self.run_locks[&name]);
        {
            let _g = lock(&run_lock);
            if lock(&self.active)
                .get(&name)
                .map(|(a, _)| Arc::ptr_eq(a, &session))
                .unwrap_or(false)
            {
                status::set_channel_state(&name, "direct", CH_ACTIVE, "");
                let wrapped = self.direct_session(&name, &local, Arc::clone(&session));
                let engine = Engine::new(
                    &local,
                    self.master,
                    self.policy,
                    wrapped,
                    &name,
                    &format!("hub[{name}]"),
                );
                engine.run();
            }
        }
        session.close();
        let mut act = lock(&self.active);
        if act
            .get(&name)
            .map(|(a, _)| Arc::ptr_eq(a, &session))
            .unwrap_or(false)
        {
            act.remove(&name);
            status::set_channel_state(&name, "direct", CH_WAITING, "client non connecte");
            status::recompute(&name, false);
        }
    }

    // =========================================================================
    //  Changement de canal : aucune perte
    // =========================================================================

    fn recorded_channel(spool: &Path) -> String {
        mailbox::read_properties(&spool.join(CHANNEL_FILE))
            .and_then(|p| mailbox::prop(&p, "canal"))
            .map(|c| crate::config::channel_id(&c))
            .unwrap_or_default()
    }

    fn record_channel(spool: &Path, id: &str) -> bool {
        let text = format!("#CoTransfert - dernier canal utilise par ce dossier\ncanal={id}\n");
        match std::fs::create_dir_all(spool)
            .and_then(|_| util::write_atomic(&spool.join(CHANNEL_FILE), text.as_bytes()))
        {
            Ok(()) => true,
            Err(e) => {
                crate::log!("canal: {id} non enregistre dans {} ({e})", spool.display());
                false
            }
        }
    }

    /// Avant une session par lots : si le dernier canal etait un autre canal par
    /// lots, nettoie au mieux nos lots de l'ancien magasin ; note le canal choisi.
    fn prepare_channel(self: &Arc<Self>, name: &str, local: &Path, selected: &str, wait_ms: u64) {
        let _g = lock(&self.switch_lock);
        let spool = Self::spool_of(name, local);
        let prev = Self::recorded_channel(&spool);
        if prev == selected {
            return;
        }
        if is_batch(&prev) {
            crate::log!(
                "hub[{name}]: changement de canal {prev} -> {selected} : les lots non acquittes restent dans le spool et sont redeposes dans le nouveau canal"
            );
            self.clean_own_direction(name, &prev, wait_ms);
        } else if prev == "direct" {
            crate::log!("hub[{name}]: changement de canal direct -> {selected}");
        }
        Self::record_channel(&spool, selected);
    }

    /// Enveloppe une session directe : a l'arrivee du manifeste du pair, abandon
    /// (une seule fois) des lots non acquittes d'un ancien canal par lots.
    fn direct_session(
        self: &Arc<Self>,
        name: &str,
        local: &Path,
        s: Arc<dyn Session>,
    ) -> Arc<dyn Session> {
        let spool = Self::spool_of(name, local);
        if !spool.is_dir() || Self::recorded_channel(&spool) == "direct" {
            return s;
        }
        Arc::new(DirectWrap {
            inner: s,
            done: AtomicBool::new(false),
            name: name.to_string(),
            spool,
            agent: Arc::clone(self),
        })
    }

    fn leave_batch(&self, name: &str, spool: &Path) {
        let _g = lock(&self.switch_lock);
        let prev = Self::recorded_channel(spool);
        if prev == "direct" {
            return;
        }
        crate::log!(
            "hub[{name}]: le lien direct reconcilie ce dossier : abandon des lots non acquittes de l'ancien canal{}",
            if prev.is_empty() { String::new() } else { format!(" ({prev})") }
        );
        if let Err(e) = mailbox::discard_spool(name, "hub", spool) {
            crate::log!("hub[{name}]: spool illisible, lots non abandonnes ({e})");
            return;
        }
        Self::record_channel(spool, "direct");
        if is_batch(&prev) {
            self.clean_own_direction(name, &prev, 0);
        }
    }

    /// Retire au mieux NOS lots (notre sens seulement) de l'ancien magasin.
    fn clean_own_direction(&self, name: &str, old: &str, wait_ms: u64) {
        let problem = self.cfg.channel_problem(old, name, self.key.is_some());
        if !problem.is_empty() {
            crate::log!(
                "hub[{name}]: ancien canal {old} plus regle, son magasin n'est pas nettoye"
            );
            return;
        }
        let store = self.make_store(old, name);
        let (n, o) = (name.to_string(), old.to_string());
        let t = thread::spawn(move || {
            if !store.available() {
                crate::log!(
                    "hub[{n}]: ancien canal {o} injoignable, son magasin n'est pas nettoye"
                );
                return;
            }
            let dir = format!("{}/{}", mailbox::safe_name(&n), mailbox::direction("hub"));
            match store.list(&dir) {
                Ok(list) => {
                    let mut k = 0;
                    for e in list {
                        if (e.name.ends_with(".part") || mailbox::lot_seq(&e.name) > 0)
                            && store.delete(&format!("{dir}/{}", e.name)).is_ok()
                        {
                            k += 1;
                        }
                    }
                    crate::log!(
                        "hub[{n}]: ancien canal {o} nettoye ({k} lot(s) retire(s) de notre sens)"
                    );
                }
                Err(e) => crate::log!("hub[{n}]: nettoyage de l'ancien canal {o} incomplet ({e})"),
            }
        });
        if wait_ms > 0 {
            let start = util::mono_millis();
            while !t.is_finished() && util::mono_millis() - start < wait_ms {
                util::sleep_ms(50);
            }
            if !t.is_finished() {
                crate::log!("hub[{name}]: nettoyage de l'ancien canal {old} toujours en cours, on n'attend pas");
            }
        }
    }

    // =========================================================================
    //  Canal par lots
    // =========================================================================

    fn batch_loop(self: &Arc<Self>, name: &str, local: &Path, id: &str) {
        let mut pause = RETRY_MIN_MS;
        loop {
            let t0 = util::now_millis();
            let mut why = String::new();
            let mut err = String::new();
            match self.open_batch(name, local, id) {
                Ok(session) => {
                    {
                        let run_lock = Arc::clone(&self.run_locks[name]);
                        let _g = lock(&run_lock);
                        let s: Arc<dyn Session> = session.clone();
                        Engine::new(
                            local,
                            self.master,
                            self.policy,
                            s,
                            name,
                            &format!("hub[{name}]"),
                        )
                        .run();
                    }
                    why = session.fatal_error();
                    session.close();
                }
                Err(e) => err = format!(" ({e})"),
            }
            if util::now_millis() - t0 > RETRY_RESET_MS {
                pause = RETRY_MIN_MS;
            }
            let detail = format!(
                "{}, nouvel essai dans {} s",
                if why.trim().is_empty() {
                    "session interrompue (voir le journal)"
                } else {
                    why.as_str()
                },
                pause / 1000
            );
            status::set_channel_state(name, id, CH_DOWN, &detail);
            crate::log!(
                "hub[{name}]: session {id} interrompue{err}, nouvel essai dans {} s",
                pause / 1000
            );
            util::sleep_ms(pause);
            pause = (pause * 2).min(RETRY_MAX_MS);
        }
    }

    fn open_batch(&self, name: &str, local: &Path, id: &str) -> io::Result<Arc<MailboxSession>> {
        let store = self.make_store(id, name);
        let spool = Self::spool_of(name, local);
        let codec = self.key.as_ref().map(|k| Codec::new(k, name, "hub"));
        let peer_codec = self.key.as_ref().map(|k| Codec::new(k, name, "client"));
        let (n2, st2) = (name.to_string(), Arc::clone(&store));
        let info: mailbox::InfoFn = Arc::new(move |line: &str| {
            status::set_channel_info(&n2, line);
            let sid = st2.id();
            let absent = line.starts_with(&format!("{sid} absent"));
            if !absent
                && !line.starts_with(&format!("{sid} indisponible"))
                && !line.starts_with(&format!("{sid} inaccessible"))
            {
                status::set_channel_state(&n2, sid, CH_ACTIVE, "");
            } else {
                let mut why = st2.last_error();
                if why.trim().is_empty() {
                    why = if absent {
                        "support absent".into()
                    } else {
                        "magasin inaccessible".into()
                    };
                }
                if sid == "disque" && why == "support absent" {
                    why = "disque absent".into();
                }
                status::set_channel_state(&n2, sid, CH_DOWN, &why);
            }
        });
        // secret change depuis le scellement des lots en attente : le pair ne pourra
        // jamais les ouvrir ; on les abandonne, l'echange des manifestes resynchronise
        if mailbox::outbound_stale(&spool, peer_codec.as_ref()) {
            crate::log!(
                "hub[{name}]: les lots en attente ont ete scelles avec un autre secret : abandonnes, la synchro reprend du debut"
            );
            let old =
                MailboxSession::open(name, "hub", &spool, Arc::clone(&store), Options::default())?;
            old.discard_outbound();
            old.close();
        }
        MailboxSession::open(
            name,
            "hub",
            &spool,
            store,
            Options {
                codec,
                info: Some(info),
                ..Options::default()
            },
        )
    }

    // =========================================================================
    //  API locale et routes /maj
    // =========================================================================

    pub fn start_web(self: &Arc<Self>, port: u16) {
        let maj = if self.channel == "direct" {
            self.key
                .as_ref()
                .map(|k| Arc::new(MajRoutes::new(&self.conf_path, k)))
        } else {
            None
        };
        let open = maj.is_some();
        let addr = if open {
            Ipv4Addr::UNSPECIFIED
        } else {
            Ipv4Addr::LOCALHOST
        };
        let listener = match TcpListener::bind((addr, port)) {
            Ok(l) => l,
            Err(e) => {
                crate::log!("api: port {port} indisponible ({e}) : API locale et mise a jour par le lien desactivees");
                return;
            }
        };
        crate::log!(
            "api: http://127.0.0.1:{port}/api/status{}",
            if open {
                " ; routes /maj ouvertes au lien direct"
            } else {
                ""
            }
        );
        let me = Arc::clone(self);
        let h: http::Handler = Arc::new(move |r: &Request| me.route(r, maj.as_deref()));
        let _ = thread::Builder::new()
            .name("cotp-web".into())
            .spawn(move || http::serve(listener, crate::maj::JAR_MAX_SEALED + 4096, h));
    }

    fn route(&self, r: &Request, maj: Option<&MajRoutes>) -> Response {
        if r.path.starts_with("/maj/") {
            return match maj {
                Some(m) => m.handle(r),
                None => Response::text(404, "route inconnue"),
            };
        }
        let loopback = r.peer.is_loopback();
        if r.path == "/api/status"
            && r.method == "GET"
            && (loopback || !crate::crypto::requires_secret(r.peer))
        {
            return Response::json(200, status::json());
        }
        if !local_request(r) {
            return Response::json(403, msg("reserve a ce poste"));
        }
        if r.method == "POST"
            && (!r
                .header("content-type")
                .unwrap_or("")
                .to_ascii_lowercase()
                .starts_with("application/json")
                || r.header("x-cotransfert") != Some("1"))
        {
            return Response::json(403, msg("requete refusee (en-tetes)"));
        }
        let body: Value = if r.method == "POST" {
            match serde_json::from_slice(&r.body) {
                Ok(v @ Value::Object(_)) => v,
                _ => return Response::json(400, msg("corps JSON attendu")),
            }
        } else {
            Value::Null
        };
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/api/status") => Response::json(200, status::json()),
            ("GET", "/api/conflicts") => Response::json(200, conflicts::json()),
            ("POST", "/api/conflicts/resolve") => Response::json(200, resolve(&body)),
            ("GET", "/api/log") => {
                let lines = http::query(&r.query)
                    .and_then(|q| q.get("lines").and_then(|v| v.parse::<usize>().ok()))
                    .unwrap_or(200)
                    .clamp(1, 1000);
                let path = crate::log::path()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let l: Vec<String> = crate::log::recent(lines)
                    .iter()
                    .map(|x| util::jq(x))
                    .collect();
                Response::json(
                    200,
                    format!(
                        "{{\"path\":{},\"lines\":[{}]}}",
                        util::jq(&path),
                        l.join(",")
                    ),
                )
            }
            ("GET", "/api/config") => Response::json(200, self.config_json()),
            ("POST", "/api/config") => {
                let Some(p) = body.get("conflict").and_then(|v| v.as_str()) else {
                    return Response::json(
                        200,
                        msg("seule la politique de conflit (conflict) se regle ici"),
                    );
                };
                if !["keep-both", "master-wins", "newer-wins"].contains(&p) {
                    return Response::json(
                        200,
                        msg("conflict attendu : keep-both, master-wins ou newer-wins"),
                    );
                }
                self.save_and_restart("conflict", p)
            }
            ("POST", "/api/channel") => {
                let c = body
                    .get("channel")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let id = crate::config::channel_id(&c);
                if id.is_empty() && c != "aucun" && !c.is_empty() {
                    return Response::json(
                        200,
                        msg("canal attendu : direct, drime, disque ou aucun"),
                    );
                }
                if !id.is_empty() {
                    let p = self
                        .cfg
                        .roots
                        .first()
                        .map(|(n, _)| self.cfg.channel_problem(&id, n, self.key.is_some()))
                        .unwrap_or("");
                    if !p.is_empty() {
                        return Response::json(200, msg(&format!("canal {id} inutilisable : {p}")));
                    }
                }
                self.save_and_restart("channel", &id)
            }
            ("POST", "/api/quit") => {
                thread::spawn(|| {
                    util::sleep_ms(300);
                    std::process::exit(0)
                });
                Response::json(200, "{\"ok\":true}".into())
            }
            _ => Response::json(404, "{\"ok\":false,\"message\":\"route inconnue\"}".into()),
        }
    }

    fn config_json(&self) -> String {
        let roots: Vec<String> = self
            .cfg
            .roots
            .iter()
            .map(|(n, p)| {
                format!(
                    "{{\"name\":{},\"path\":{}}}",
                    util::jq(n),
                    util::jq(&p.to_string_lossy())
                )
            })
            .collect();
        format!(
            "{{\"role\":\"hub\",\"master\":{},\"conflict\":{},\"roots\":[{}],\"channel\":{},\"discovery\":{},\"hasSecret\":{},\
             \"drime\":{{\"configured\":{},\"folder\":{},\"workspace\":{}}},\"relay\":{},\"implementation\":\"rust\"}}",
            self.master,
            util::jq(&self.cfg.conflict),
            roots.join(","),
            util::jq(&self.channel),
            util::jq(&self.cfg.discovery),
            self.key.is_some(),
            self.cfg.drime_configured(),
            util::jq(&self.cfg.drime_folder),
            self.cfg.drime_workspace,
            util::jq(&self.cfg.relay)
        )
    }

    fn save_and_restart(&self, key: &str, value: &str) -> Response {
        match set_conf_key(&self.conf_path, key, value) {
            Ok(()) => {
                crate::log!("config: {key}={value} enregistre, redemarrage");
                thread::spawn(|| {
                    util::sleep_ms(300);
                    std::process::exit(EXIT_RESTART)
                });
                Response::json(200, "{\"ok\":true,\"restart\":true}".into())
            }
            Err(e) => Response::json(
                200,
                msg(&format!("ecriture de la configuration impossible ({e})")),
            ),
        }
    }
}

fn msg(m: &str) -> String {
    format!("{{\"ok\":false,\"message\":{}}}", util::jq(m))
}

/// Requete de ce poste : boucle locale, Host local, Origin coherente.
fn local_request(r: &Request) -> bool {
    if !r.peer.is_loopback() {
        return false;
    }
    let Some(hosts) = r.headers.get("host") else {
        return false;
    };
    if hosts.len() != 1 {
        return false;
    }
    let h = hosts[0].trim().to_ascii_lowercase();
    let host_only = if h.starts_with('[') {
        h.split(']')
            .next()
            .map(|x| format!("{x}]"))
            .unwrap_or_default()
    } else {
        h.split(':').next().unwrap_or("").to_string()
    };
    if !["localhost", "127.0.0.1", "[::1]"].contains(&host_only.as_str()) {
        return false;
    }
    match r.headers.get("origin") {
        None => true,
        Some(o) => o.len() == 1 && o[0].trim().to_ascii_lowercase() == format!("http://{h}"),
    }
}

fn resolve(body: &Value) -> String {
    let keep = body.get("keep").and_then(|v| v.as_str());
    let mine = match keep {
        Some("mine") => true,
        Some("theirs") => false,
        _ => return "{\"ok\":false,\"resolved\":0,\"failed\":[],\"message\":\"keep attendu : mine ou theirs\"}".into(),
    };
    let all = match body.get("all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return "{\"ok\":false,\"resolved\":0,\"failed\":[],\"message\":\"all : vrai ou faux attendu\"}".into(),
    };
    let root = body.get("root").and_then(|v| v.as_str());
    let copy = body.get("copy").and_then(|v| v.as_str());
    let fail = |r: &str, c: &str, m: &str| {
        conflicts::Outcome {
            resolved: 0,
            failed: vec![(r.into(), c.into(), m.into())],
        }
        .json()
    };
    if body
        .get("root")
        .map(|v| !v.is_null() && !v.is_string())
        .unwrap_or(false)
    {
        return fail("", copy.unwrap_or(""), conflicts::MSG_UNKNOWN_ROOT);
    }
    if all {
        return conflicts::resolve_all(root, mine).json();
    }
    let Some(root) = root else {
        return fail("", copy.unwrap_or(""), conflicts::MSG_UNKNOWN_ROOT);
    };
    let Some(copy) = copy else {
        return fail(root, "", conflicts::MSG_UNKNOWN_COPY);
    };
    conflicts::resolve(root, copy, mine).json()
}

/// Remplace (ou ajoute) `cle=valeur` dans cotransfert.conf, de facon atomique,
/// en gardant le reste du fichier tel quel.
pub fn set_conf_key(path: &Path, key: &str, value: &str) -> io::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = Vec::new();
    let mut done = false;
    for line in text.lines() {
        let t = line.trim();
        let body = t.trim_start_matches('#').trim();
        let is_key = body
            .split_once('=')
            .map(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .unwrap_or(false);
        if is_key
            && !done
            && (!t.starts_with('#')
                || !text.lines().any(|l| {
                    let l = l.trim();
                    !l.starts_with('#')
                        && l.split_once('=')
                            .map(|(k, _)| k.trim().eq_ignore_ascii_case(key))
                            .unwrap_or(false)
                }))
        {
            out.push(if value.is_empty() {
                format!("# {key}=")
            } else {
                format!("{key}={value}")
            });
            done = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !done {
        out.push(format!("{key}={value}"));
    }
    let mut s = out.join("\n");
    s.push('\n');
    util::write_atomic(path, s.as_bytes())
}

pub fn is_batch(id: &str) -> bool {
    id == "drime" || id == "disque" || id == "webdav"
}

fn idle() -> io::Result<()> {
    loop {
        thread::park();
    }
}

/// Session directe qui abandonne les lots d'un ancien canal par lots a
/// l'arrivee du manifeste du pair.
struct DirectWrap {
    inner: Arc<dyn Session>,
    done: AtomicBool,
    name: String,
    spool: PathBuf,
    agent: Arc<Agent>,
}

impl Session for DirectWrap {
    fn send(&self, h: &Header, src: &mut dyn Read) -> io::Result<()> {
        self.inner.send(h, src)
    }
    fn recv_header(&self) -> io::Result<Header> {
        let m = self.inner.recv_header()?;
        let manifest = m.op == OP_MANIFEST || (m.op == OP_FILE && m.rel_path == MANIFEST_PATH);
        if manifest && !self.done.swap(true, Ordering::SeqCst) {
            self.agent.leave_batch(&self.name, &self.spool);
        }
        Ok(m)
    }
    fn copy_content(&self, h: &Header, dst: Option<&mut dyn Write>) -> io::Result<()> {
        self.inner.copy_content(h, dst)
    }
    fn close(&self) {
        self.inner.close()
    }
    fn interactive(&self) -> bool {
        self.inner.interactive()
    }
    fn channel(&self) -> String {
        self.inner.channel()
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn f<T: Send + Sync>() {}
    f::<Agent>();
    let _ = IpAddr::V4(Ipv4Addr::LOCALHOST);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_key_rewrite_keeps_the_rest() {
        let p = std::env::temp_dir().join(format!("cot-conf-{}.conf", util::random_u64()));
        std::fs::write(
            &p,
            "# entete\nrole=hub\n# channel=\nroot.A=/x\nconflict=keep-both\n",
        )
        .unwrap();
        set_conf_key(&p, "channel", "drime").unwrap();
        set_conf_key(&p, "conflict", "newer-wins").unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            t,
            "# entete\nrole=hub\nchannel=drime\nroot.A=/x\nconflict=newer-wins\n"
        );
        set_conf_key(&p, "secret", "S").unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().ends_with("secret=S\n"));
        std::fs::remove_file(&p).ok();
    }
}
