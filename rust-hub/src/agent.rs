//! Orchestration du hub. Son seul role est de RELAYER entre deux clients :
//!   - les fichiers, de session a session (`relay`), sans rien ecrire sur le disque ;
//!   - le clavier et la souris (`km`).
//!
//! S'y ajoutent l'API locale (etat, journal) et les routes `/maj` : la mise a jour
//! scellee du `cotransfert.jar`, seul contenu que le hub garde (deux fichiers, a
//! cote de sa configuration).

use crate::config::Config;
use crate::crypto::Key;
use crate::discovery::Discovery;
use crate::frame::{OP_HELLO, OP_KM, PROTO_VERSION};
use crate::http::{self, Request, Response};
use crate::km;
use crate::maj::MajRoutes;
use crate::relay::Pair;
use crate::session::TcpSession;
use crate::status;
use crate::util;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

pub struct Agent {
    cfg: Config,
    conf_path: PathBuf,
    key: Option<Key>,
    port: u16,
    pairs: Vec<Pair>,
    /// Relais clavier-souris entre deux clients.
    km: km::Relay,
}

impl Agent {
    pub fn new(
        cfg: Config,
        pairs: &[(String, String)],
        conf_path: PathBuf,
        key: Option<Key>,
        port: u16,
    ) -> Arc<Agent> {
        let names: Vec<String> = cfg.roots.iter().map(|(n, _)| n.clone()).collect();
        status::set_roots(&names);
        Arc::new(Agent {
            km: km::Relay::new(cfg.km_enabled, cfg.km_clipboard),
            pairs: pairs.iter().map(|(a, b)| Pair::new(a, b)).collect(),
            cfg,
            conf_path,
            key,
            port,
        })
    }

    /// Bloque indefiniment (ou rend une erreur de demarrage).
    pub fn run(self: &Arc<Self>, pairs: &[(String, String)]) -> io::Result<()> {
        let secret = self.key.is_some();
        crate::log!(
            "hub {} : relais seul (aucun fichier garde ici), secret={}",
            util::hostname(),
            if secret { "oui" } else { "non" }
        );
        for (a, b) in pairs {
            crate::log!("hub: {a} (maitre) <-> {b}");
        }
        if self.cfg.km_enabled {
            crate::log!(
                "km: relais clavier-souris entre deux clients {}",
                if secret {
                    "actif"
                } else {
                    "indisponible : secret partage requis"
                }
            );
        }
        let memory = self
            .conf_path
            .parent()
            .map(|p| p.join("cotransfert-hub.voisins"));
        Discovery::new(&util::hostname(), self.cfg.discovery == "lan", memory).start();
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
        let name = &hello.rel_path;
        let Some((pair, side)) = self
            .pairs
            .iter()
            .find_map(|p| p.side(name).map(|side| (p, side)))
        else {
            crate::log!("hub: dossier inconnu demande par le client: {name} (ajoute root.{name}= a cotransfert.conf)");
            s.close();
            return;
        };
        pair.serve(side, s);
    }

    // =========================================================================
    //  API locale et routes /maj
    // =========================================================================

    pub fn start_web(self: &Arc<Self>, port: u16) {
        let maj = self
            .key
            .as_ref()
            .map(|k| Arc::new(MajRoutes::new(&self.conf_path, k)));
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
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/api/status") => Response::json(200, status::json()),
            // les conflits se reglent sur les clients : le hub n'a pas de fichiers
            ("GET", "/api/conflicts") => {
                Response::json(200, "{\"count\":0,\"conflicts\":[]}".into())
            }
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
            .map(|(n, p)| format!("{{\"name\":{},\"pair\":{}}}", util::jq(n), util::jq(p)))
            .collect();
        format!(
            "{{\"role\":\"hub\",\"mode\":\"relais\",\"roots\":[{}],\"channel\":\"direct\",\"discovery\":{},\"hasSecret\":{},\"implementation\":\"rust\"}}",
            roots.join(","),
            util::jq(&self.cfg.discovery),
            self.key.is_some()
        )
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
