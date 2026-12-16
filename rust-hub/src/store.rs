//! Magasin d'un canal par lots (`RelayStore` cote Java) : l'endroit ou la
//! session "boite aux lettres" depose ses lots et lit ceux du pair.
//!
//! Chemins relatifs a la racine du magasin, separes par '/', sans '/' initial :
//! "MonProjet/hub-vers-client/000042.lot". Implementations : dossier local ou
//! support amovible ("disque", ici) et API REST Drime ("drime", voir `drime.rs`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub size: u64,
}

pub trait RelayStore: Send + Sync {
    /// "disque" ou "drime".
    fn id(&self) -> &'static str;
    /// Pour les journaux ; ne contient JAMAIS de secret.
    fn describe(&self) -> String;
    /// Joignable maintenant (resultat mis en cache par l'implementation).
    fn available(&self) -> bool;
    /// Derniere cause d'indisponibilite, courte, en francais ; "" si aucune.
    fn last_error(&self) -> String;
    /// Fichiers directs du dossier ; dossier absent : liste vide.
    fn list(&self, dir: &str) -> io::Result<Vec<Entry>>;
    /// Contenu (au plus `max` octets si `max` > 0), ou None s'il est absent.
    fn read(&self, path: &str, max: usize) -> io::Result<Option<Vec<u8>>>;
    /// Ecrit le fichier (parents crees, existant remplace), via un nom ".part" quand c'est possible.
    fn write_file(&self, path: &str, src: &Path) -> io::Result<()>;
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()>;
    /// Absent : sans effet.
    fn delete(&self, path: &str) -> io::Result<()>;
    fn poll_ms(&self) -> u64 {
        2000
    }
    fn max_lot_bytes(&self) -> u64 {
        64 << 20
    }
}

// =============================================================================
//  Disque : dossier local, partage ou support amovible
// =============================================================================

/// `spec` est un chemin de dossier, ou "*:\Dossier" (cherche a la racine de chaque
/// lecteur sous Windows ; sous `/media`, `/run/media`, `/mnt` ailleurs). Le dossier
/// est re-resolu a chaque operation ; le magasin ne cree JAMAIS le dossier relais
/// lui-meme, seulement ses sous-dossiers.
pub struct DirRelayStore {
    spec: String,
    last_error: Mutex<String>,
}

impl DirRelayStore {
    pub fn new(spec: &str) -> DirRelayStore {
        DirRelayStore {
            spec: spec.trim().to_string(),
            last_error: Mutex::new(String::new()),
        }
    }

    pub fn root(&self) -> Option<PathBuf> {
        resolve_relay(&self.spec)
    }

    fn resolve(&self, path: &str) -> io::Result<PathBuf> {
        let mut p = self
            .root()
            .ok_or_else(|| io::Error::other("relais absent"))?;
        for seg in path.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
                return Err(io::Error::other(format!("chemin refuse: {path}")));
            }
            p.push(seg);
        }
        Ok(p)
    }

    fn mkdirs_below_root(&self, dir: &Path) -> io::Result<()> {
        let r = self
            .root()
            .ok_or_else(|| io::Error::other("relais absent"))?;
        let rel = dir
            .strip_prefix(&r)
            .map_err(|_| io::Error::other("chemin refuse"))?;
        let mut p = r.clone();
        for seg in rel.components() {
            p.push(seg);
            if p.is_dir() {
                continue;
            }
            match fs::create_dir(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && p.is_dir() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::other("relais absent"))
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn put(&self, path: &str, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
        let dst = self.resolve(path)?;
        if let Some(parent) = dst.parent() {
            self.mkdirs_below_root(parent)?;
        }
        let mut name = dst
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_default();
        name.push(".part");
        let tmp = dst.with_file_name(name);
        write(&tmp)?;
        crate::util::move_atomic(&tmp, &dst)
    }
}

/// Dossier relais designe par `spec`, ou None s'il n'est pas joignable maintenant.
pub fn resolve_relay(spec: &str) -> Option<PathBuf> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("*:") {
        let rest = rest.trim_start_matches(['\\', '/']);
        if rest.is_empty() {
            return None; // jamais la racine entiere d'un lecteur
        }
        let rest = rest.replace('\\', "/");
        return wildcard_roots()
            .into_iter()
            .map(|r| r.join(&rest))
            .find(|c| c.is_dir());
    }
    let p = PathBuf::from(s);
    p.is_dir().then_some(p)
}

fn wildcard_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(windows) {
        for l in b'A'..=b'Z' {
            out.push(PathBuf::from(format!("{}:\\", l as char)));
        }
    } else {
        for base in ["/media", "/run/media", "/mnt", "/Volumes"] {
            let Ok(rd) = fs::read_dir(base) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                out.push(p.clone());
                // /media/<utilisateur>/<support>
                if let Ok(sub) = fs::read_dir(&p) {
                    out.extend(sub.flatten().map(|s| s.path()));
                }
            }
        }
    }
    out
}

impl RelayStore for DirRelayStore {
    fn id(&self) -> &'static str {
        "disque"
    }
    fn describe(&self) -> String {
        self.spec.clone()
    }
    fn available(&self) -> bool {
        let up = self.root().is_some();
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = if up {
            String::new()
        } else {
            "support absent".into()
        };
        up
    }
    fn last_error(&self) -> String {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Entry>> {
        let d = self.resolve(dir)?;
        let rd = match fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    out.push(Entry {
                        name: e.file_name().to_string_lossy().into_owned(),
                        size: m.len(),
                    });
                }
            }
        }
        Ok(out)
    }
    fn read(&self, path: &str, max: usize) -> io::Result<Option<Vec<u8>>> {
        use std::io::Read;
        let f = self.resolve(path)?;
        let file = match fs::File::open(&f) {
            Ok(x) => x,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut v = Vec::new();
        if max > 0 {
            file.take(max as u64).read_to_end(&mut v)?;
        } else {
            let mut file = file;
            file.read_to_end(&mut v)?;
        }
        Ok(Some(v))
    }
    fn write_file(&self, path: &str, src: &Path) -> io::Result<()> {
        self.put(path, |tmp| fs::copy(src, tmp).map(|_| ()))
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.put(path, |tmp| fs::write(tmp, data))
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        match fs::remove_file(self.resolve(path)?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Magasin toujours absent : rien n'y est lu, ecrit ni supprime (abandon du spool).
pub struct NoStore;

impl RelayStore for NoStore {
    fn id(&self) -> &'static str {
        "spool"
    }
    fn describe(&self) -> String {
        "changement de canal, aucun magasin".into()
    }
    fn available(&self) -> bool {
        false
    }
    fn last_error(&self) -> String {
        "changement de canal".into()
    }
    fn list(&self, _: &str) -> io::Result<Vec<Entry>> {
        Err(io::Error::other("aucun magasin"))
    }
    fn read(&self, _: &str, _: usize) -> io::Result<Option<Vec<u8>>> {
        Err(io::Error::other("aucun magasin"))
    }
    fn write_file(&self, _: &str, _: &Path) -> io::Result<()> {
        Err(io::Error::other("aucun magasin"))
    }
    fn write(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Err(io::Error::other("aucun magasin"))
    }
    fn delete(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("aucun magasin"))
    }
}
