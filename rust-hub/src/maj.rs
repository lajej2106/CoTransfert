//! Mise a jour du client par le lien direct, cote HUB (portage de `MajRoutes`).
//!
//! Le hub Rust n'a pas de jar a lui : il range la publication que le CLIENT y
//! depose (PUT) et la sert aux clients (GET). Il ne connait que les deux
//! fichiers scelles avec le secret partage, rien d'autre :
//!
//!   GET /maj/liste                     "CTMAJ-LISTE 1" puis "<taille> <nom>" par fichier
//!   GET /maj/fichier?nom=<nom>[&max=n] le fichier (au plus n octets), 404 s'il manque
//!   PUT /maj/fichier?nom=<nom>         depot ; le jar d'abord (mis de cote), la fiche ensuite
//!
//! Le contenu doit s'ouvrir avec le secret partage (sinon 403) ; la fiche doit
//! decrire le jar recu (taille, SHA-256) et ne pas etre plus ancienne que la
//! publication en place (sinon 409). Sans secret, les routes ne sont pas servies.

use crate::crypto::{self, Key};
use crate::http::{self, Request, Response};
use crate::util;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DIR_NAME: &str = "cotransfert.maj";
const FICHE: &str = "version.scelle";
const JAR: &str = "cotransfert.jar.scelle";
const STAGED: &str = "cotransfert.jar.scelle.recu";
const LIST_MAGIC: &str = "CTMAJ-LISTE 1";
const MAX_JAR_BYTES: usize = 12 << 20;
const FICHE_MAX_BYTES: usize = 4096;
pub const JAR_MAX_SEALED: usize = MAX_JAR_BYTES + crypto::SEAL_OVERHEAD;
const AAD_FICHE: &[u8] = b"maj|fiche";
const AAD_JAR: &[u8] = b"maj|jar";

pub struct MajRoutes {
    dir: PathBuf,
    key: Key,
    writing: Mutex<()>,
}

struct Version {
    date_ms: i64,
    size: usize,
    sha256: String,
}

fn parse_fiche(s: &str) -> Option<Version> {
    let p: Vec<&str> = s.trim().split(' ').collect();
    if p.len() != 4 || p[0] != "CTMAJ1" {
        return None;
    }
    let ok_num = |x: &str, max: usize| {
        !x.is_empty() && x.len() <= max && x.bytes().all(|c| c.is_ascii_digit())
    };
    if !ok_num(p[1], 15)
        || !ok_num(p[2], 10)
        || p[3].len() != 64
        || !p[3]
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return None;
    }
    Some(Version {
        date_ms: p[1].parse().ok()?,
        size: p[2].parse().ok()?,
        sha256: p[3].to_string(),
    })
}

fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

impl MajRoutes {
    /// Dossier de la publication, a cote de la configuration.
    pub fn new(conf: &Path, key: &Key) -> MajRoutes {
        let root = conf
            .parent()
            .unwrap_or(Path::new("."))
            .join(DIR_NAME)
            .join("_maj");
        let _ = fs::create_dir_all(&root);
        MajRoutes {
            dir: root,
            key: key.clone(),
            writing: Mutex::new(()),
        }
    }

    fn open_fiche(&self, sealed: &[u8]) -> Option<Version> {
        let plain = crypto::open(&self.key, 0, AAD_FICHE, sealed).ok()?;
        parse_fiche(std::str::from_utf8(&plain).ok()?)
    }

    fn open_jar(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        crypto::open(&self.key, 0, AAD_JAR, sealed)
            .ok()
            .filter(|j| j.len() <= MAX_JAR_BYTES)
    }

    pub fn handle(&self, req: &Request) -> Response {
        match req.path.as_str() {
            "/maj/liste" => {
                if req.method != "GET" {
                    return Response::text(405, "methode refusee");
                }
                let mut s = format!("{LIST_MAGIC}\n");
                for n in [FICHE, JAR] {
                    if let Ok(m) = fs::metadata(self.dir.join(n)) {
                        if m.is_file() {
                            s.push_str(&format!("{} {n}\n", m.len()));
                        }
                    }
                }
                Response::text(200, &s)
            }
            "/maj/fichier" => {
                let Some(q) = http::query(&req.query) else {
                    return Response::text(400, "nom refuse");
                };
                let name = q.get("nom").map(String::as_str).unwrap_or("");
                let fiche = name == FICHE;
                if !fiche && name != JAR {
                    return Response::text(400, "nom refuse");
                }
                let limit = if fiche {
                    FICHE_MAX_BYTES
                } else {
                    JAR_MAX_SEALED
                };
                match req.method.as_str() {
                    "GET" => {
                        let mut n = limit;
                        if let Some(m) = q.get("max") {
                            match m.parse::<i64>() {
                                Ok(m) if m > 0 => n = n.min(m as usize),
                                Ok(_) => {}
                                Err(_) => return Response::text(400, "max refuse"),
                            }
                        }
                        match fs::read(self.dir.join(name)) {
                            Ok(mut b) => {
                                b.truncate(n);
                                Response::bytes(200, b)
                            }
                            Err(_) => Response::text(404, "absent"),
                        }
                    }
                    "PUT" => {
                        if req.body.len() > limit {
                            return Response::text(413, "trop volumineux");
                        }
                        let _g = self.writing.lock().unwrap_or_else(|e| e.into_inner());
                        if fiche {
                            self.put_fiche(&req.body)
                        } else {
                            self.put_jar(&req.body)
                        }
                    }
                    _ => Response::text(405, "methode refusee"),
                }
            }
            _ => Response::text(404, "route inconnue"),
        }
    }

    fn put_jar(&self, sealed: &[u8]) -> Response {
        if self.open_jar(sealed).is_none() {
            return Response::text(403, "refuse : ne s'ouvre pas avec le secret partage du hub");
        }
        match util::write_atomic(&self.dir.join(STAGED), sealed) {
            Ok(()) => Response::text(200, "recu"),
            Err(_) => Response::text(500, "erreur du hub"),
        }
    }

    fn put_fiche(&self, sealed: &[u8]) -> Response {
        let Some(v) = self.open_fiche(sealed) else {
            return Response::text(403, "refuse : ne s'ouvre pas avec le secret partage du hub");
        };
        let staged = self.dir.join(STAGED);
        let jar_ok = fs::read(&staged)
            .ok()
            .and_then(|b| self.open_jar(&b))
            .map(|j| j.len() == v.size && sha256_hex(&j) == v.sha256)
            .unwrap_or(false);
        if !jar_ok {
            return Response::text(409, "refuse : la fiche ne decrit pas le jar recu");
        }
        if let Some(cur) = fs::read(self.dir.join(FICHE))
            .ok()
            .and_then(|b| self.open_fiche(&b))
        {
            if cur.date_ms > v.date_ms {
                let _ = fs::remove_file(&staged);
                return Response::text(
                    409,
                    "refuse : version plus ancienne que celle deja publiee",
                );
            }
        }
        if util::move_atomic(&staged, &self.dir.join(JAR)).is_err()
            || util::write_atomic(&self.dir.join(FICHE), sealed).is_err()
        {
            return Response::text(500, "erreur du hub");
        }
        crate::log!(
            "maj: version du {} publiee par le client (lien direct)",
            util::log_stamp(v.date_ms)
        );
        Response::text(200, "publie")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr};

    fn req(method: &str, path: &str, query: &str, body: Vec<u8>) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: BTreeMap::new(),
            body,
            peer: IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2)),
        }
    }

    #[test]
    fn publish_then_serve() {
        let base = std::env::temp_dir().join(format!("cot-maj-{}", util::random_u64()));
        fs::create_dir_all(&base).unwrap();
        let key = crypto::derive("MAJ-TEST").unwrap();
        let m = MajRoutes::new(&base.join("cotransfert.conf"), &key);
        let jar = b"PK faux jar".to_vec();
        let fiche = format!("CTMAJ1 1000 {} {}", jar.len(), sha256_hex(&jar));
        let sj = crypto::seal(&key, 0, AAD_JAR, &jar).unwrap();
        let sf = crypto::seal(&key, 0, AAD_FICHE, fiche.as_bytes()).unwrap();
        // fiche seule : refusee (pas de jar recu)
        assert_eq!(
            m.handle(&req(
                "PUT",
                "/maj/fichier",
                "nom=version.scelle",
                sf.clone()
            ))
            .status,
            409
        );
        // contenu non scelle : refuse
        assert_eq!(
            m.handle(&req(
                "PUT",
                "/maj/fichier",
                "nom=cotransfert.jar.scelle",
                jar.clone()
            ))
            .status,
            403
        );
        assert_eq!(
            m.handle(&req(
                "PUT",
                "/maj/fichier",
                "nom=cotransfert.jar.scelle",
                sj.clone()
            ))
            .status,
            200
        );
        assert_eq!(
            m.handle(&req(
                "PUT",
                "/maj/fichier",
                "nom=version.scelle",
                sf.clone()
            ))
            .status,
            200
        );
        let l = m.handle(&req("GET", "/maj/liste", "", vec![]));
        assert!(String::from_utf8(l.body)
            .unwrap()
            .contains("cotransfert.jar.scelle"));
        assert_eq!(
            m.handle(&req(
                "GET",
                "/maj/fichier",
                "nom=version.scelle&max=5",
                vec![]
            ))
            .body,
            sf[..5].to_vec()
        );
        assert_eq!(
            m.handle(&req("GET", "/maj/fichier", "nom=../x", vec![]))
                .status,
            400
        );
        fs::remove_dir_all(&base).ok();
    }
}
