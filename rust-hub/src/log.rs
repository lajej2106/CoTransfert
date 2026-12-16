//! Journal de l'agent : sortie standard + fichier `cotransfert-hub.log` (tournant
//! a 5 Mio, une generation `.1` gardee), et les dernieres lignes en memoire pour
//! l'API locale (`/api/log`).
//!
//! Regle : ni secret ni jeton ne sont jamais journalises (l'appelant n'en passe
//! jamais ; `redact` est une ceinture de securite pour les messages d'erreur).

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 5 << 20;
const KEEP_LINES: usize = 1000;

struct Sink {
    file: Option<File>,
    path: Option<PathBuf>,
    written: u64,
    recent: VecDeque<String>,
    secrets: Vec<String>,
}

fn sink() -> &'static Mutex<Sink> {
    static S: OnceLock<Mutex<Sink>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(Sink {
            file: None,
            path: None,
            written: 0,
            recent: VecDeque::new(),
            secrets: Vec::new(),
        })
    })
}

/// Ouvre le fichier journal (en ajout). Sans appel, le journal ne va que sur la sortie standard.
pub fn init(path: &Path) {
    let mut s = sink().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(f) => {
            s.written = f.metadata().map(|m| m.len()).unwrap_or(0);
            s.file = Some(f);
            s.path = Some(path.to_path_buf());
        }
        Err(e) => eprintln!("journal: {} inaccessible ({e})", path.display()),
    }
}

/// Valeurs a masquer si elles apparaissent dans un message (secret, jeton).
pub fn add_secret(s: &str) {
    if s.len() >= 4 {
        let mut g = sink().lock().unwrap_or_else(|e| e.into_inner());
        g.secrets.push(s.to_string());
    }
}

pub fn path() -> Option<PathBuf> {
    sink()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .path
        .clone()
}

/// Dernieres lignes (au plus `n`).
pub fn recent(n: usize) -> Vec<String> {
    let g = sink().lock().unwrap_or_else(|e| e.into_inner());
    let skip = g.recent.len().saturating_sub(n);
    g.recent.iter().skip(skip).cloned().collect()
}

pub fn line(msg: &str) {
    let mut g = sink().lock().unwrap_or_else(|e| e.into_inner());
    let mut text = msg.replace(['\r', '\n'], " ");
    for s in &g.secrets {
        if text.contains(s.as_str()) {
            text = text.replace(s.as_str(), "***");
        }
    }
    let full = format!(
        "{} {}",
        crate::util::log_stamp(crate::util::now_millis()),
        text
    );
    println!("{full}");
    if g.recent.len() >= KEEP_LINES {
        g.recent.pop_front();
    }
    g.recent.push_back(full.clone());
    if g.file.is_some() {
        if g.written > MAX_BYTES {
            rotate(&mut g);
        }
        let n = full.len() as u64 + 1;
        if let Some(f) = g.file.as_mut() {
            if writeln!(f, "{full}").is_ok() {
                g.written += n;
            }
        }
    }
}

fn rotate(g: &mut Sink) {
    let Some(p) = g.path.clone() else { return };
    g.file = None;
    let old = p.with_extension("log.1");
    let _ = fs::remove_file(&old);
    let _ = fs::rename(&p, &old);
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&p) {
        g.file = Some(f);
        g.written = 0;
    }
}

/// `log!("format {}", x)` : une ligne horodatee.
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::log::line(&format!($($t)*)) };
}
