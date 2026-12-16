//! Serveur HTTP/1.1 minimal (std seule) pour l'API locale et les routes `/maj`.
//! Une requete par connexion (`Connection: close`), corps borne, en-tetes bornes.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Noms en minuscules.
    pub headers: BTreeMap<String, Vec<String>>,
    pub body: Vec<u8>,
    pub peer: IpAddr,
}

impl Request {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers
            .get(k)
            .and_then(|v| v.first())
            .map(|s| s.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub ctype: &'static str,
    pub body: Vec<u8>,
    pub extra: Vec<(String, String)>,
}

impl Response {
    pub fn json(status: u16, s: String) -> Response {
        Response {
            status,
            ctype: "application/json; charset=utf-8",
            body: s.into_bytes(),
            extra: Vec::new(),
        }
    }
    pub fn text(status: u16, s: &str) -> Response {
        Response {
            status,
            ctype: "text/plain; charset=utf-8",
            body: s.as_bytes().to_vec(),
            extra: Vec::new(),
        }
    }
    pub fn bytes(status: u16, b: Vec<u8>) -> Response {
        Response {
            status,
            ctype: "application/octet-stream",
            body: b,
            extra: Vec::new(),
        }
    }
}

fn reason(s: u16) -> &'static str {
    match s {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        _ => "Error",
    }
}

pub type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

/// Ecoute et sert indefiniment (un thread par connexion). `max_body` borne le corps.
pub fn serve(listener: TcpListener, max_body: usize, h: Handler) {
    for c in listener.incoming() {
        let Ok(stream) = c else { continue };
        let h = Arc::clone(&h);
        let _ = thread::Builder::new()
            .name("cotp-web".into())
            .spawn(move || {
                let _ = one(stream, max_body, &h);
            });
    }
}

fn one(stream: TcpStream, max_body: usize, h: &Handler) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(120)))?;
    let peer: SocketAddr = stream.peer_addr()?;
    let mut r = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    r.by_ref().take(8192).read_line(&mut line)?;
    let mut it = line.split_whitespace();
    let (Some(method), Some(target)) = (it.next(), it.next()) else {
        return Ok(());
    };
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total = 0;
    loop {
        let mut l = String::new();
        let n = r.by_ref().take(8192).read_line(&mut l)?;
        total += n;
        if n == 0 || l == "\r\n" || l == "\n" || total > 64 * 1024 {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers
                .entry(k.trim().to_ascii_lowercase())
                .or_default()
                .push(v.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        // seul un corps de longueur annoncee est accepte (le client Java l'annonce toujours)
        return write(
            &mut stream.try_clone()?,
            &Response::text(411, "longueur requise"),
        );
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.first())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut w = stream;
    if len > max_body {
        return write(&mut w, &Response::text(413, "trop volumineux"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let req = Request {
        method: method.to_string(),
        path,
        query,
        headers,
        body,
        peer: peer.ip(),
    };
    let resp = h(&req);
    write(&mut w, &resp)
}

fn write(w: &mut TcpStream, r: &Response) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        r.status,
        reason(r.status),
        r.ctype,
        r.body.len()
    );
    for (k, v) in &r.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.write_all(&r.body)?;
    w.flush()
}

/// Parametres d'une requete ; None si illisible ou si un parametre est repete.
pub fn query(raw: &str) -> Option<BTreeMap<String, String>> {
    let mut m = BTreeMap::new();
    if raw.is_empty() {
        return Some(m);
    }
    for part in raw.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if m.insert(decode(k)?, decode(v)?).is_some() {
            return None;
        }
    }
    Some(m)
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 2;
            }
            b'%' => return None,
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding() {
        let q = query("nom=version.scelle&max=12").unwrap();
        assert_eq!(q["nom"], "version.scelle");
        assert_eq!(q["max"], "12");
        assert_eq!(query("a=%C3%A9+x").unwrap()["a"], "é x");
        assert!(query("a=1&a=2").is_none());
        assert!(query("a=%2").is_none());
    }
}
