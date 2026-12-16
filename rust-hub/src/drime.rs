//! Magasin "drime" : stockage en ligne Drime par son API REST, portage de
//! `cotransfert.DrimeRelayStore`. Uniquement du HTTPS sortant, jeton personnel
//! en `Authorization: Bearer`, envoye a la SEULE origine de l'API (jamais a
//! l'hote d'une URL signee ou d'une redirection) et jamais journalise.
//!
//! L'API adresse les fichiers par identifiant : les dossiers sont resolus niveau
//! par niveau (identifiants memorises) et chaque dossier liste est garde un court
//! instant. Deux entrees de meme nom : en lecture la plus recente (plus grand
//! identifiant) ; avant d'ecrire on supprime definitivement les entrees de ce nom.
//! Deux dossiers de meme nom (creation simultanee) : le plus ancien fait foi.
//! Ecriture : depot sous "nom.part" puis renommage ; moins de 5 Mio en un envoi,
//! au-dela en parts de 5 Mio par URL signees. Toute suppression est definitive.

use crate::store::{Entry, RelayStore};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

pub const DEFAULT_API: &str = "https://app.drime.cloud/api/v1";
pub const DEFAULT_FOLDER: &str = "CoTransfertRelais";
const MULTIPART_MIN: u64 = 5 << 20;
const PART: u64 = 5 << 20;
const PER_PAGE: usize = 50;
const MAX_PAGES: usize = 2000;
const MAX_REDIRECTS: usize = 5;
const JSON_MAX: u64 = 16 << 20;
const FOLDER_TTL_MS: u64 = 600_000;
const BLOCK_MS: u64 = 600_000;
const BACKOFF_MIN: u64 = 2000;
const BACKOFF_MAX: u64 = 300_000;
const BUSY: &str = "serveur occupe";
const QUOTA: &str = "quota plein";
const NO_RIGHT: &str = "jeton sans le droit necessaire";
const BAD_TOKEN: &str = "jeton refuse";

#[derive(Debug, Clone)]
struct Ent {
    id: i64,
    name: String,
    hash: Option<String>,
    size: u64,
    folder: bool,
    parent: Option<i64>,
    deleted: bool,
}

#[derive(Clone)]
struct Dir {
    folder_id: i64,
    at: u64,
    files: Vec<Ent>,
}

/// Erreur de l'API ; `status` sert aux reprises (404 = identifiant perime).
#[derive(Debug)]
struct ApiErr {
    status: u16,
    msg: String,
}

impl From<ApiErr> for io::Error {
    fn from(e: ApiErr) -> io::Error {
        io::Error::other(e.msg)
    }
}

enum Fail {
    Api(ApiErr),
    Io(io::Error),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Io(e)
    }
}
impl From<ApiErr> for Fail {
    fn from(e: ApiErr) -> Fail {
        Fail::Api(e)
    }
}
impl From<Fail> for io::Error {
    fn from(f: Fail) -> io::Error {
        match f {
            Fail::Api(a) => a.into(),
            Fail::Io(e) => e,
        }
    }
}

type R<T> = Result<T, Fail>;

struct Health {
    probe_ok: bool,
    probe_at: Option<u64>,
    busy_until: u64,
    block_until: u64,
    backoff: u64,
    err: String,
    block_why: String,
    rename_ok: bool,
}

struct Cache {
    dirs: HashMap<String, Dir>,
    folders: HashMap<String, (i64, u64)>,
    epoch: u64,
}

pub struct DrimeRelayStore {
    api: String,
    scheme: String,
    host: String,
    port: u16,
    token: String,
    folder: String,
    workspace: i64,
    cfg_error: Option<String>,
    http_api: ureq::Agent,
    http_long: ureq::Agent,
    health: Mutex<Health>,
    cache: Mutex<Cache>,
    folder_lock: Mutex<()>,
    probe_lock: Mutex<()>,
    pub probe_ttl_ms: u64,
    pub cache_ttl_ms: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> u64 {
    crate::util::mono_millis()
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// (schema, hote, port) d'une URL http(s) ; None si elle est invalide.
fn origin(u: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = u.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let auth = rest.split(['/', '?', '#']).next()?;
    if auth.is_empty() || auth.contains('@') {
        return None;
    }
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h.to_string(), p.parse().ok()?),
        _ => (auth.to_string(), if scheme == "https" { 443 } else { 80 }),
    };
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// https partout ; http seulement vers la boucle locale (essais).
fn safe_url(u: &str) -> bool {
    match origin(u) {
        Some((s, _, _)) if s == "https" => true,
        Some((s, h, _)) if s == "http" => h == "localhost" || h == "127.0.0.1",
        _ => false,
    }
}

fn encode_path(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn resolve_location(base: &str, loc: &str) -> Option<String> {
    if loc.contains("://") {
        return Some(loc.to_string());
    }
    let (s, h, p) = origin(base)?;
    let def = if s == "https" { 443 } else { 80 };
    let o = if p == def {
        format!("{s}://{h}")
    } else {
        format!("{s}://{h}:{p}")
    };
    if loc.starts_with('/') {
        Some(format!("{o}{loc}"))
    } else {
        let path = base
            .split_once("://")
            .map(|(_, r)| r)
            .and_then(|r| r.find('/').map(|i| &r[i..]))
            .unwrap_or("/");
        let dir = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(1)];
        Some(format!("{o}{dir}{loc}"))
    }
}

fn lng(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) if !s.is_empty() && s.len() <= 18 => s.parse().ok(),
        _ => None,
    }
}

fn ent(m: &Value) -> Option<Ent> {
    let id = lng(m.get("id")?)?;
    let name = m.get("name")?.as_str()?;
    Some(Ent {
        id,
        name: nfc(name),
        hash: m.get("hash").and_then(|h| h.as_str()).map(str::to_string),
        size: m.get("file_size").and_then(lng).unwrap_or(0).max(0) as u64,
        folder: m.get("type").and_then(|t| t.as_str()) == Some("folder"),
        parent: m.get("parent_id").and_then(lng),
        deleted: m.get("deleted_at").map(|d| d.is_string()).unwrap_or(false),
    })
}

fn quota_like(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "quota",
        "exhausted",
        "allowed space",
        "storage space",
        "not enough space",
        "insufficient space",
        "espace de stockage",
    ]
    .iter()
    .any(|k| m.contains(k))
}

fn norm(dir: &str) -> String {
    dir.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(nfc)
        .collect::<Vec<_>>()
        .join("/")
}

fn split(path: &str) -> io::Result<(String, String)> {
    let p = norm(path);
    if p.is_empty() {
        return Err(io::Error::other("drime : chemin vide"));
    }
    Ok(match p.rfind('/') {
        None => (String::new(), p),
        Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
    })
}

// "ring" : pas d'algorithme post-quantique, mais compile partout sans cmake ni NASM.
#[allow(deprecated)]
fn agent(proxy: &str, timeout_s: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build();
    let mut b = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(timeout_s)))
        .timeout_connect(Some(Duration::from_secs(20)))
        .accept_encoding("")
        .user_agent("CoTransfert-hub");
    let p = proxy.trim();
    if p.eq_ignore_ascii_case("none") {
        b = b.proxy(None);
    } else if !p.is_empty() && !p.eq_ignore_ascii_case("system") {
        let spec = if p.contains("://") {
            p.to_string()
        } else {
            format!("http://{p}")
        };
        match ureq::Proxy::new(&spec) {
            Ok(px) => b = b.proxy(Some(px)),
            Err(_) => crate::log!("drime: proxy {p:?} illisible, reglages du systeme utilises"),
        }
    }
    b.build().into()
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: ureq::Body,
}

impl Resp {
    fn header(&self, k: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(a, _)| a.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.clone())
    }
    fn bytes(&mut self, max: u64) -> io::Result<Vec<u8>> {
        self.body
            .with_config()
            .limit(max)
            .read_to_vec()
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

impl DrimeRelayStore {
    pub fn new(
        api_url: &str,
        token: &str,
        folder: &str,
        workspace: i64,
        proxy: &str,
    ) -> DrimeRelayStore {
        let mut a = if api_url.trim().is_empty() {
            DEFAULT_API.to_string()
        } else {
            api_url.trim().to_string()
        };
        while a.ends_with('/') {
            a.pop();
        }
        let f = folder
            .trim()
            .replace('\\', "/")
            .trim_matches('/')
            .to_string();
        let token = token.trim().to_string();
        let mut bad = None;
        let (mut scheme, mut host, mut port) = (String::new(), "?".to_string(), 0);
        match origin(&a) {
            Some((s, h, p)) if !a.contains('?') => {
                scheme = s;
                host = h;
                port = p;
                if !safe_url(&a) {
                    bad = Some("URL de l'API refusee (https obligatoire)".to_string());
                }
            }
            _ => bad = Some("URL de l'API invalide".to_string()),
        }
        if bad.is_none() && token.is_empty() {
            bad = Some("jeton manquant".into());
        }
        if bad.is_none() && token.chars().any(|c| c <= ' ' || c > '~') {
            bad = Some("jeton invalide".into());
        }
        crate::log::add_secret(&token);
        DrimeRelayStore {
            api: a,
            scheme,
            host,
            port,
            token,
            folder: if f.is_empty() {
                DEFAULT_FOLDER.into()
            } else {
                f
            },
            workspace,
            cfg_error: bad,
            http_api: agent(proxy, 60),
            http_long: agent(proxy, 300),
            health: Mutex::new(Health {
                probe_ok: false,
                probe_at: None,
                busy_until: 0,
                block_until: 0,
                backoff: BACKOFF_MIN,
                err: String::new(),
                block_why: String::new(),
                rename_ok: true,
            }),
            cache: Mutex::new(Cache {
                dirs: HashMap::new(),
                folders: HashMap::new(),
                epoch: 0,
            }),
            folder_lock: Mutex::new(()),
            probe_lock: Mutex::new(()),
            probe_ttl_ms: 10_000,
            cache_ttl_ms: 4_000,
        }
    }

    fn clean(&self, s: &str) -> String {
        if self.token.is_empty() {
            s.to_string()
        } else {
            s.replace(&self.token, "***")
        }
    }

    fn down(&self, why: &str) {
        let mut h = lock(&self.health);
        h.err = why.to_string();
        h.probe_ok = false;
        h.probe_at = Some(now());
    }

    fn block(&self, why: &str) {
        let mut h = lock(&self.health);
        h.block_why = why.to_string();
        h.err = why.to_string();
        h.block_until = now() + BLOCK_MS;
    }

    fn same_origin(&self, u: &str) -> bool {
        origin(u)
            .map(|(s, h, p)| s == self.scheme && h == self.host && p == self.port)
            .unwrap_or(false)
    }

    // --- HTTP -----------------------------------------------------------------

    /// Envoie la requete ; `auth` : jeton joint, uniquement vers l'origine de l'API.
    /// Les redirections d'un GET sont suivies ici, sans le jeton vers une autre origine.
    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        method: &str,
        url: &str,
        body: Option<Vec<u8>>,
        ctype: Option<&str>,
        range: Option<&str>,
        auth: bool,
        long: bool,
    ) -> io::Result<Resp> {
        if let Some(e) = &self.cfg_error {
            return Err(io::Error::other(format!("drime : {e}")));
        }
        if now() < lock(&self.health).busy_until {
            return Err(io::Error::other(format!("drime : {BUSY}")));
        }
        let mut cur = url.to_string();
        let agent = if long {
            &self.http_long
        } else {
            &self.http_api
        };
        for hop in 0.. {
            if !safe_url(&cur) {
                return Err(io::Error::other(
                    "drime : adresse refusee (https obligatoire)",
                ));
            }
            let to_api = self.same_origin(&cur);
            let mut b = ureq::http::Request::builder().method(method).uri(&cur);
            if auth && to_api {
                b = b.header("Authorization", format!("Bearer {}", self.token));
            }
            if to_api {
                b = b.header("Accept", "application/json");
            }
            if let Some(c) = ctype {
                b = b.header("Content-Type", c);
            }
            if let Some(r) = range {
                b = b.header("Range", r);
            }
            let res = match &body {
                Some(data) => {
                    let req = b
                        .body(data.clone())
                        .map_err(|_| io::Error::other("drime : adresse invalide"))?;
                    agent.run(req)
                }
                None => {
                    let req = b
                        .body(())
                        .map_err(|_| io::Error::other("drime : adresse invalide"))?;
                    agent.run(req)
                }
            };
            let resp = match res {
                Ok(r) => r,
                Err(e) => {
                    let why = self.clean(&explain(&e));
                    self.down(&why);
                    return Err(io::Error::other(format!("drime : {why}")));
                }
            };
            let status = resp.status().as_u16();
            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            let (_, body_r) = resp.into_parts();
            let r = Resp {
                status,
                headers,
                body: body_r,
            };
            if method != "GET" || ![301, 302, 303, 307, 308].contains(&status) {
                return Ok(r);
            }
            let Some(loc) = r.header("Location") else {
                self.down("redirection invalide");
                return Err(io::Error::other("drime : redirection invalide"));
            };
            if hop >= MAX_REDIRECTS {
                self.down("redirection invalide");
                return Err(io::Error::other("drime : redirection invalide"));
            }
            cur = resolve_location(&cur, &loc)
                .ok_or_else(|| io::Error::other("drime : redirection invalide"))?;
        }
        unreachable!()
    }

    /// Laisse passer un 2xx ; sinon classe l'erreur. `storage` : reponse de l'hote de stockage.
    fn ok(&self, r: &mut Resp, storage: bool) -> R<()> {
        let s = r.status;
        if (200..300).contains(&s) {
            let mut h = lock(&self.health);
            h.backoff = BACKOFF_MIN;
            h.err.clear();
            if !storage {
                h.probe_ok = true;
                h.probe_at = Some(now());
            }
            return Ok(());
        }
        let msg = r
            .bytes(65536)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| {
                v.get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let api = |m: &str| ApiErr {
            status: s,
            msg: format!("drime : {m}"),
        };
        if s == 429 || s == 503 {
            let mut h = lock(&self.health);
            let wait = r
                .header("Retry-After")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|x| (x * 1000).min(BACKOFF_MAX))
                .unwrap_or(h.backoff);
            h.backoff = (h.backoff * 2).min(BACKOFF_MAX);
            h.busy_until = now() + wait;
            h.err = BUSY.into();
            return Err(api(BUSY).into());
        }
        if storage {
            let e = format!("depot refuse par le stockage ({s})");
            lock(&self.health).err = e.clone();
            return Err(api(&e).into());
        }
        if s == 401 {
            self.down(BAD_TOKEN);
            return Err(api(BAD_TOKEN).into());
        }
        if s == 402 || s == 507 || ((400..500).contains(&s) && quota_like(&msg)) {
            self.block(QUOTA);
            return Err(api(QUOTA).into());
        }
        if s == 403 {
            self.block(NO_RIGHT);
            return Err(api(NO_RIGHT).into());
        }
        if s == 404 {
            return Err(api("introuvable sur le serveur").into());
        }
        if s >= 500 {
            let e = format!("erreur du serveur ({s})");
            self.down(&e);
            return Err(api(&e).into());
        }
        let m: String = self.clean(&msg).chars().take(120).collect();
        let e = format!("refus du serveur ({s})");
        lock(&self.health).err = e.clone();
        Err(api(&if m.trim().is_empty() {
            e
        } else {
            format!("{e} : {m}")
        })
        .into())
    }

    fn json(&self, r: &mut Resp) -> R<Value> {
        let b = r
            .bytes(JSON_MAX)
            .inspect_err(|e| self.down(&self.clean(&e.to_string())))?;
        let s = String::from_utf8_lossy(&b);
        let s = s.trim_start_matches('\u{feff}');
        match serde_json::from_str::<Value>(s) {
            Ok(v) if v.is_object() => Ok(v),
            _ => {
                // typiquement une page HTML d'un proxy ou d'un portail a la place de l'API
                self.down("reponse illisible du serveur");
                Err(io::Error::other("drime : reponse illisible du serveur").into())
            }
        }
    }

    fn api(&self, method: &str, path_query: &str, body: Option<Value>) -> R<Value> {
        let url = format!("{}{path_query}", self.api);
        let data = body.map(|v| v.to_string().into_bytes());
        let ct = data.as_ref().map(|_| "application/json");
        let mut r = self.send(method, &url, data, ct, None, true, false)?;
        self.ok(&mut r, false)?;
        self.json(&mut r)
    }

    // --- dossiers et listes ------------------------------------------------------

    fn invalidate(&self, dir: &str) {
        let mut c = lock(&self.cache);
        c.dirs.remove(dir);
        c.epoch += 1;
    }

    fn forget_folders(&self) {
        let mut c = lock(&self.cache);
        c.folders.clear();
        c.dirs.clear();
        c.epoch += 1;
    }

    /// Liste du dossier (doublons et .part compris), ou None s'il n'existe pas.
    fn dir(&self, dir_path: &str, create: bool, max_age: u64) -> R<Option<Dir>> {
        for attempt in 0.. {
            let ep = {
                let c = lock(&self.cache);
                if let Some(d) = c.dirs.get(dir_path) {
                    if max_age > 0 && now() - d.at < max_age {
                        return Ok(Some(d.clone()));
                    }
                }
                c.epoch
            };
            let Some(fid) = self.folder(dir_path, create)? else {
                self.invalidate(dir_path);
                return Ok(None);
            };
            match self.list_all(Some(fid), false) {
                Ok(files) => {
                    let d = Dir {
                        folder_id: fid,
                        at: now(),
                        files,
                    };
                    let mut c = lock(&self.cache);
                    if c.epoch == ep {
                        c.dirs.insert(dir_path.to_string(), d.clone());
                    }
                    return Ok(Some(d));
                }
                Err(Fail::Api(e)) if e.status == 404 => {
                    self.forget_folders();
                    if attempt > 0 {
                        return Ok(None);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    /// Identifiant du dossier "transit/dir_path", resolu (et cree si demande) niveau par niveau.
    fn folder(&self, dir_path: &str, create: bool) -> R<Option<i64>> {
        let segs: Vec<String> = format!("{}/{dir_path}", self.folder)
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let _g = lock(&self.folder_lock);
        let mut parent: Option<i64> = None;
        let mut key = String::new();
        for seg in segs {
            key.push('/');
            key.push_str(&seg);
            let cached = lock(&self.cache)
                .folders
                .get(&key)
                .filter(|c| now() - c.1 < FOLDER_TTL_MS)
                .map(|c| c.0);
            let id = match cached {
                Some(id) => id,
                None => {
                    let id = match self.find_folder(parent, &seg)? {
                        Some(id) => id,
                        None if !create => return Ok(None),
                        None => self.create_folder(parent, &seg)?,
                    };
                    lock(&self.cache).folders.insert(key.clone(), (id, now()));
                    id
                }
            };
            parent = Some(id);
        }
        Ok(parent)
    }

    /// Plus ancien dossier de ce nom sous parent : le meme choix des deux cotes.
    fn find_folder(&self, parent: Option<i64>, name: &str) -> R<Option<i64>> {
        let n = nfc(name);
        Ok(self
            .list_all(parent, true)?
            .into_iter()
            .filter(|e| e.folder && e.name == n)
            .map(|e| e.id)
            .min())
    }

    fn create_folder(&self, parent: Option<i64>, name: &str) -> R<i64> {
        let mut mine = None;
        let mut refused = None;
        match self.api(
            "POST",
            &format!("/folders?workspaceId={}", self.workspace),
            Some(json!({"name": name, "parentId": parent})),
        ) {
            Ok(m) => mine = m.get("folder").and_then(ent).map(|e| e.id),
            Err(Fail::Api(e)) if e.status == 409 || e.status == 422 => refused = Some(e),
            Err(e) => return Err(e),
        }
        match self.find_folder(parent, name)? {
            None => match mine {
                Some(id) => Ok(id),
                None => Err(refused.map(Fail::Api).unwrap_or_else(|| {
                    io::Error::other("drime : creation du dossier non confirmee par le serveur")
                        .into()
                })),
            },
            Some(best) => {
                if let Some(m) = mine.filter(|m| *m != best) {
                    let _ = self.delete_ids(&[m]);
                }
                Ok(best)
            }
        }
    }

    /// Toutes les pages d'un dossier ; folders_only : sous-dossiers, sinon fichiers.
    fn list_all(&self, parent: Option<i64>, folders_only: bool) -> R<Vec<Ent>> {
        let mut out: BTreeMap<i64, Ent> = BTreeMap::new();
        for page in 1..=MAX_PAGES {
            let mut q = format!(
                "/drive/file-entries?perPage={PER_PAGE}&page={page}&workspaceId={}&orderBy=name&orderDir=asc",
                self.workspace
            );
            if let Some(p) = parent {
                q.push_str(&format!("&parentIds={p}"));
            }
            if folders_only {
                q.push_str("&type=folder");
            }
            let mut m = self.api("GET", &q, None)?;
            if !m.get("data").map(|d| d.is_array()).unwrap_or(false) {
                if let Some(p) = m.get("pagination").filter(|p| p.is_object()).cloned() {
                    m = p;
                }
            }
            let Some(data) = m.get("data").and_then(|d| d.as_array()) else {
                return Err(
                    io::Error::other("drime : reponse inattendue du serveur (liste)").into(),
                );
            };
            for o in data {
                let Some(e) = ent(o) else { continue };
                if e.deleted || e.folder != folders_only {
                    continue;
                }
                let direct = match parent {
                    None => e.parent.is_none() || e.parent == Some(0),
                    Some(p) => e.parent.is_none() || e.parent == Some(p),
                };
                if direct {
                    out.insert(e.id, e);
                }
            }
            let last = m.get("last_page").and_then(lng);
            let per = m
                .get("per_page")
                .and_then(lng)
                .filter(|p| *p > 0)
                .unwrap_or(PER_PAGE as i64);
            if data.is_empty() {
                break;
            }
            let done = match last {
                Some(l) => page as i64 >= l,
                None => (data.len() as i64) < per,
            };
            if done {
                break;
            }
        }
        Ok(out.into_values().collect())
    }

    // --- ecriture ------------------------------------------------------------------

    fn put(
        &self,
        path: &str,
        size: u64,
        read: &dyn Fn(u64, usize) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        let (dir, name) = split(path)?;
        let r = (|| {
            for attempt in 0.. {
                match self.put0(&dir, &name, size, read) {
                    Ok(()) => return Ok(()),
                    Err(Fail::Api(e))
                        if (e.status == 404 || e.status == 422)
                            && !e.msg.ends_with(QUOTA)
                            && attempt == 0 =>
                    {
                        self.forget_folders(); // dossier supprime par ailleurs : on resout a nouveau une fois
                    }
                    Err(e) => return Err(io::Error::from(e)),
                }
            }
            unreachable!()
        })();
        self.invalidate(&dir);
        r
    }

    fn put0(
        &self,
        dir: &str,
        name: &str,
        size: u64,
        read: &dyn Fn(u64, usize) -> io::Result<Vec<u8>>,
    ) -> R<()> {
        let fid = self
            .folder(dir, true)?
            .ok_or_else(|| io::Error::other("drime : dossier introuvable"))?;
        let cur = self.list_all(Some(fid), false)?;
        let tmp = format!("{name}.part");
        let stale: Vec<i64> = cur.iter().filter(|e| e.name == tmp).map(|e| e.id).collect();
        let old: Vec<i64> = cur
            .iter()
            .filter(|e| e.name == name)
            .map(|e| e.id)
            .collect();
        if !stale.is_empty() {
            self.delete_ids(&stale)?;
        }
        if lock(&self.health).rename_ok {
            let up = self.upload(fid, &tmp, size, read)?;
            if !old.is_empty() {
                self.delete_ids(&old)?;
            }
            match self.rename(up.id, name) {
                Ok(()) => return Ok(()),
                Err(Fail::Api(e)) if [400, 404, 405, 422, 501].contains(&e.status) => {
                    lock(&self.health).rename_ok = false; // renommage indisponible : depot direct desormais
                    self.delete_ids(&[up.id])?;
                }
                Err(e) => return Err(e),
            }
        } else if !old.is_empty() {
            self.delete_ids(&old)?;
        }
        let up = self.upload(fid, name, size, read)?;
        if up.name != name && self.rename(up.id, name).is_err() {
            let _ = self.delete_ids(&[up.id]);
            return Err(io::Error::other("drime : nom de fichier modifie par le serveur").into());
        }
        Ok(())
    }

    fn upload(
        &self,
        fid: i64,
        name: &str,
        size: u64,
        read: &dyn Fn(u64, usize) -> io::Result<Vec<u8>>,
    ) -> R<Ent> {
        let m = if size < MULTIPART_MIN {
            self.upload_simple(fid, name, size, read)?
        } else {
            self.upload_parts(fid, name, size, read)?
        };
        let fe = m.get("fileEntry");
        let mut e = fe.and_then(ent);
        if e.is_none() {
            // reponse sans entree exploitable : on la retrouve par son nom
            e = self
                .list_all(Some(fid), false)?
                .into_iter()
                .filter(|x| x.name == name)
                .max_by_key(|x| x.id);
        }
        let Some(e) = e else {
            return Err(io::Error::other("drime : depot non confirme par le serveur").into());
        };
        if let Some(sz) = fe.and_then(|f| f.get("file_size")).and_then(lng) {
            if sz as u64 != size {
                let _ = self.delete_ids(&[e.id]);
                return Err(io::Error::other(
                    "drime : depot incomplet (taille differente sur le serveur)",
                )
                .into());
            }
        }
        Ok(e)
    }

    /// POST /uploads en multipart/form-data (parentId, workspaceId, file).
    fn upload_simple(
        &self,
        fid: i64,
        name: &str,
        size: u64,
        read: &dyn Fn(u64, usize) -> io::Result<Vec<u8>>,
    ) -> R<Value> {
        let bnd = format!(
            "----cotransfert{:016x}{:016x}",
            crate::util::random_u64(),
            crate::util::random_u64()
        );
        let fname = name
            .replace('%', "%25")
            .replace('"', "%22")
            .replace('\r', "%0D")
            .replace('\n', "%0A");
        let mut b = Vec::with_capacity(size as usize + 600);
        b.extend_from_slice(
            format!(
                "--{bnd}\r\nContent-Disposition: form-data; name=\"parentId\"\r\n\r\n{fid}\r\n\
                 --{bnd}\r\nContent-Disposition: form-data; name=\"workspaceId\"\r\n\r\n{}\r\n\
                 --{bnd}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{fname}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                self.workspace
            )
            .as_bytes(),
        );
        b.extend_from_slice(&read(0, size as usize)?);
        b.extend_from_slice(format!("\r\n--{bnd}--\r\n").as_bytes());
        let ct = format!("multipart/form-data; boundary={bnd}");
        let mut r = self.send(
            "POST",
            &format!("{}/uploads", self.api),
            Some(b),
            Some(&ct),
            None,
            true,
            true,
        )?;
        self.ok(&mut r, false)?;
        self.json(&mut r)
    }

    /// Depot en parts : create -> URL signees -> PUT des parts -> complete -> entree.
    fn upload_parts(
        &self,
        fid: i64,
        name: &str,
        size: u64,
        read: &dyn Fn(u64, usize) -> io::Result<Vec<u8>>,
    ) -> R<Value> {
        let ext = match name.rfind('.') {
            Some(d) if d < name.len() - 1 => name[d + 1..].to_string(),
            _ => "bin".to_string(),
        };
        let mime = "application/octet-stream";
        let c = self.api(
            "POST",
            "/s3/multipart/create",
            Some(json!({"filename": name, "mime": mime, "size": size, "extension": ext, "relativePath": "",
                        "workspaceId": self.workspace, "parentId": fid})),
        )?;
        let (Some(key), Some(upload_id)) = (
            c.get("key").and_then(|v| v.as_str()).map(str::to_string),
            c.get("uploadId")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        ) else {
            return Err(
                io::Error::other("drime : reponse inattendue du serveur (depot en parts)").into(),
            );
        };
        let signed = |v: &Value| -> HashMap<i64, String> {
            v.get("urls")
                .and_then(|u| u.as_array())
                .map(|l| {
                    l.iter()
                        .filter_map(|u| {
                            Some((
                                u.get("partNumber").and_then(lng)?,
                                u.get("url")?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let res: R<()> = (|| {
            let n = size.div_ceil(PART) as i64;
            let nums: Vec<i64> = (1..=n).collect();
            let urls = signed(&self.api(
                "POST",
                "/s3/multipart/batch-sign-part-urls",
                Some(json!({"key": key, "uploadId": upload_id, "partNumbers": nums})),
            )?);
            let mut parts = Vec::new();
            for i in 1..=n {
                let url = match urls.get(&i) {
                    Some(u) => u.clone(),
                    None => signed(&self.api(
                        "POST",
                        "/s3/multipart/batch-sign-part-urls",
                        Some(json!({"key": key, "uploadId": upload_id, "partNumbers": [i]})),
                    )?)
                    .get(&i)
                    .cloned()
                    .ok_or_else(|| {
                        io::Error::other("drime : URL de depot manquante pour une part")
                    })?,
                };
                let off = (i as u64 - 1) * PART;
                let chunk = read(off, PART.min(size - off) as usize)?;
                let mut r = self.send("PUT", &url, Some(chunk), None, None, false, true)?;
                self.ok(&mut r, true)?;
                let etag = r
                    .header("ETag")
                    .filter(|e| !e.trim().is_empty())
                    .ok_or_else(|| io::Error::other("drime : part deposee sans ETag"))?;
                let mut etag = etag.trim().to_string();
                if !etag.starts_with('"') && !etag.starts_with("W/") {
                    etag = format!("\"{etag}\"");
                }
                parts.push(json!({"PartNumber": i, "ETag": etag}));
            }
            self.api(
                "POST",
                "/s3/multipart/complete",
                Some(json!({"key": key, "uploadId": upload_id, "parts": parts})),
            )?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = self.api(
                "POST",
                "/s3/multipart/abort",
                Some(json!({"key": key, "uploadId": upload_id})),
            );
            return Err(e);
        }
        let file_key = key.rsplit('/').next().unwrap_or(&key).to_string();
        self.api(
            "POST",
            "/s3/entries",
            Some(json!({"workspaceId": self.workspace, "parentId": fid, "clientMime": mime, "clientName": name,
                        "filename": file_key, "size": size, "clientExtension": ext, "relativePath": ""})),
        )
    }

    fn rename(&self, id: i64, name: &str) -> R<()> {
        self.api(
            "PUT",
            &format!("/file-entries/{id}?workspaceId={}", self.workspace),
            Some(json!({"name": name})),
        )
        .map(|_| ())
    }

    /// Suppression definitive (jamais la corbeille) ; identifiants deja absents : sans effet.
    fn delete_ids(&self, ids: &[i64]) -> R<()> {
        if ids.is_empty() {
            return Ok(());
        }
        match self.api(
            "POST",
            "/file-entries/delete",
            Some(json!({"entryIds": ids, "deleteForever": true})),
        ) {
            Ok(_) => Ok(()),
            Err(Fail::Api(e)) if e.status == 404 || e.status == 422 => Ok(()),
            Err(e) => Err(e),
        }
    }

    // --- lecture ---------------------------------------------------------------------

    /// Contenu (prefixe si max > 0), ou None si le serveur ne connait plus l'entree.
    fn download(&self, e: &Ent, max: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(h) = e.hash.as_deref().filter(|h| !h.is_empty()) else {
            return Err(io::Error::other(
                "drime : entree sans identifiant de telechargement",
            ));
        };
        let range = (max > 0).then(|| format!("bytes=0-{}", max - 1));
        let url = format!("{}/file-entries/download/{}", self.api, encode_path(h));
        let mut r = self.send("GET", &url, None, None, range.as_deref(), true, true)?;
        match r.status {
            404 => return Ok(None),
            416 => return Ok(Some(Vec::new())),
            _ => {}
        }
        self.ok(&mut r, false)?;
        let cap = if max > 0 {
            max as u64
        } else {
            self.max_lot_bytes() + (1 << 20)
        };
        let mut reader = r.body.as_reader();
        let mut buf = Vec::new();
        let n = (&mut reader).take(cap).read_to_end(&mut buf).map_err(|x| {
            let why = self.clean(&x.to_string());
            self.down(&why);
            io::Error::other(format!("drime : {why}"))
        })?;
        if max > 0 || (n as u64) < cap {
            buf.truncate(if max > 0 {
                max.min(buf.len())
            } else {
                buf.len()
            });
            return Ok(Some(buf));
        }
        let mut one = [0u8; 1];
        if reader.read(&mut one).unwrap_or(0) == 0 {
            Ok(Some(buf))
        } else {
            Err(io::Error::other("drime : fichier trop gros pour un lot"))
        }
    }
}

fn explain(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "delai depasse".into(),
        ureq::Error::HostNotFound => "serveur introuvable (DNS)".into(),
        ureq::Error::ConnectionFailed => "connexion impossible".into(),
        ureq::Error::Io(i) => format!("erreur reseau ({})", i.kind()),
        other => format!("erreur reseau ({other})"),
    }
}

impl RelayStore for DrimeRelayStore {
    fn id(&self) -> &'static str {
        "drime"
    }

    fn describe(&self) -> String {
        format!(
            "Drime {}, dossier {}{}",
            self.host,
            self.folder,
            if self.workspace != 0 {
                format!(", espace {}", self.workspace)
            } else {
                String::new()
            }
        )
    }

    fn poll_ms(&self) -> u64 {
        10_000
    }

    fn max_lot_bytes(&self) -> u64 {
        16 << 20
    }

    fn last_error(&self) -> String {
        if let Some(e) = &self.cfg_error {
            return e.clone();
        }
        let h = lock(&self.health);
        let n = now();
        if n < h.block_until {
            h.block_why.clone()
        } else if n < h.busy_until {
            BUSY.into()
        } else {
            h.err.clone()
        }
    }

    fn available(&self) -> bool {
        if self.cfg_error.is_some() {
            return false;
        }
        let _g = lock(&self.probe_lock);
        {
            let h = lock(&self.health);
            let n = now();
            if n < h.busy_until || n < h.block_until {
                return false;
            }
            if let Some(at) = h.probe_at {
                if n - at < self.probe_ttl_ms {
                    return h.probe_ok;
                }
            }
        }
        match self.api("GET", "/users/me", None) {
            Ok(m) => {
                if !m.get("user").map(|u| u.is_object()).unwrap_or(false) {
                    self.down("reponse inattendue du serveur");
                }
            }
            Err(e) => {
                let m = io::Error::from(e).to_string();
                let mut h = lock(&self.health);
                if h.err.is_empty() {
                    h.err = m
                        .strip_prefix("drime : ")
                        .map(str::to_string)
                        .unwrap_or_else(|| "erreur reseau".into());
                }
                h.probe_ok = false;
            }
        }
        let mut h = lock(&self.health);
        h.probe_at = Some(now());
        let n = now();
        h.probe_ok && n >= h.busy_until && n >= h.block_until
    }

    fn list(&self, dir: &str) -> io::Result<Vec<Entry>> {
        let Some(d) = self.dir(&norm(dir), false, 0)? else {
            return Ok(Vec::new());
        };
        let mut best: BTreeMap<String, Ent> = BTreeMap::new();
        for e in d.files {
            if e.name.ends_with(".part") {
                continue;
            }
            if best.get(&e.name).map(|o| e.id > o.id).unwrap_or(true) {
                best.insert(e.name.clone(), e);
            }
        }
        Ok(best
            .into_values()
            .map(|e| Entry {
                name: e.name,
                size: e.size,
            })
            .collect())
    }

    fn read(&self, path: &str, max: usize) -> io::Result<Option<Vec<u8>>> {
        let (dir, name) = split(path)?;
        let newest = |d: &Dir| {
            d.files
                .iter()
                .filter(|e| e.name == name)
                .max_by_key(|e| e.id)
                .cloned()
        };
        let Some(e) = self
            .dir(&dir, false, self.cache_ttl_ms)?
            .and_then(|d| newest(&d))
        else {
            return Ok(None);
        };
        if let Some(b) = self.download(&e, max)? {
            return Ok(Some(b));
        }
        // 404 : entree remplacee depuis la derniere liste ; on relit le dossier une fois
        self.invalidate(&dir);
        match self.dir(&dir, false, 0)?.and_then(|d| newest(&d)) {
            Some(e2) if e2.id != e.id => self.download(&e2, max),
            _ => Ok(None),
        }
    }

    fn write_file(&self, path: &str, src: &Path) -> io::Result<()> {
        let f = Mutex::new(File::open(src)?);
        let size = lock(&f).metadata()?.len();
        self.put(path, size, &|off, len| {
            let mut g = lock(&f);
            g.seek(SeekFrom::Start(off))?;
            let mut b = vec![0u8; len];
            g.read_exact(&mut b).map_err(|_| {
                io::Error::other("drime : fichier source raccourci pendant le depot")
            })?;
            Ok(b)
        })
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.put(path, data.len() as u64, &|off, len| {
            Ok(data[off as usize..off as usize + len].to_vec())
        })
    }

    fn delete(&self, path: &str) -> io::Result<()> {
        let (dir, name) = split(path)?;
        let mut d = match self.dir(&dir, false, self.cache_ttl_ms)? {
            Some(d) => d,
            None => return Ok(()),
        };
        let mut ids: Vec<i64> = d
            .files
            .iter()
            .filter(|e| e.name == name)
            .map(|e| e.id)
            .collect();
        if ids.is_empty() {
            d = match self.dir(&dir, false, 0)? {
                Some(d) => d,
                None => return Ok(()),
            };
            ids = d
                .files
                .iter()
                .filter(|e| e.name == name)
                .map(|e| e.id)
                .collect();
            if ids.is_empty() {
                return Ok(());
            }
        }
        if let Err(e) = self.delete_ids(&ids) {
            self.invalidate(&dir);
            return Err(e.into());
        }
        let mut c = lock(&self.cache);
        if let Some(cur) = c.dirs.get_mut(&dir) {
            cur.files.retain(|e| !ids.contains(&e.id));
        }
        c.epoch += 1;
        let _ = d.folder_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_origins() {
        assert!(safe_url("https://app.drime.cloud/api/v1"));
        assert!(safe_url("http://127.0.0.1:8080/api"));
        assert!(!safe_url("http://exemple.org/api"));
        assert_eq!(
            origin("https://h.example:8443/x").unwrap(),
            ("https".into(), "h.example".into(), 8443)
        );
        assert_eq!(
            resolve_location("https://a.b/c/d?x=1", "/e").unwrap(),
            "https://a.b/e"
        );
        assert_eq!(
            resolve_location("http://127.0.0.1:9/c/d", "f").unwrap(),
            "http://127.0.0.1:9/c/f"
        );
        assert_eq!(encode_path("a b/é"), "a%20b%2F%C3%A9");
        assert_eq!(
            split("x/y/000001.lot").unwrap(),
            ("x/y".into(), "000001.lot".into())
        );
    }

    #[test]
    fn bad_config_is_reported_without_token() {
        let s = DrimeRelayStore::new("http://exemple.org", "jeton-secret", "", 0, "none");
        assert!(!s.available());
        assert!(!s.last_error().contains("jeton-secret"));
        let s = DrimeRelayStore::new("", "", "", 0, "none");
        assert_eq!(s.last_error(), "jeton manquant");
    }
}
