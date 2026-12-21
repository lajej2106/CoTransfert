//! Surveillance du systeme de fichiers (portage de `cotransfert.Watcher`) :
//! inotify sous Linux, ReadDirectoryChangesW sous Windows, FSEvents sous macOS,
//! par la bibliotheque `notify`.
//!
//! Les evenements bruts sont coalesces par chemin sur une fenetre de 250 ms ;
//! au moment de l'emission, le type final est deduit de l'existence du fichier
//! (existe -> Upsert, sinon -> Delete). Un dossier cree d'un coup est parcouru
//! (ses fichiers sont emis). Quand le systeme signale une perte d'evenements,
//! un rescan est demande au moteur (drapeau `rescan`, propre a chaque moteur :
//! plusieurs peuvent surveiller le meme dossier). Quand il refuse de surveiller
//! (limite inotify), le moteur parcourt lui-meme le dossier (drapeau `refused`).

use notify::{EventKind, EventKindMask, RecursiveMode, Watcher as _};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Upsert,
    Delete,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub kind: Kind,
    /// Chemin relatif a la racine, separateurs '/'.
    pub rel: String,
    pub abs: PathBuf,
}

const DEBOUNCE: Duration = Duration::from_millis(250);

pub struct Watcher {
    _inner: notify::RecommendedWatcher,
    stop: Arc<AtomicBool>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

type Excl = Arc<dyn Fn(&str) -> bool + Send + Sync>;

impl Watcher {
    pub fn start(
        root: &Path,
        rescan: Arc<AtomicBool>,
        refused: Arc<AtomicBool>,
        excluded: impl Fn(&str) -> bool + Send + Sync + 'static,
        listener: impl Fn(Event) + Send + Sync + 'static,
    ) -> io::Result<Watcher> {
        let root = root.to_path_buf();
        let excluded: Excl = Arc::new(excluded);
        let pending: Arc<Mutex<HashMap<PathBuf, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let (r2, e2, p2) = (root.clone(), Arc::clone(&excluded), Arc::clone(&pending));
        // sans les ouvertures en lecture (incluses par defaut) : hacher un fichier
        // signale le signalerait de nouveau, sans fin
        let config = notify::Config::default()
            .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
        let on_event = move |res: notify::Result<notify::Event>| match res {
            Ok(ev) => {
                if ev.need_rescan() {
                    rescan.store(true, Ordering::SeqCst);
                }
                let created = matches!(ev.kind, EventKind::Create(_));
                for p in ev.paths {
                    on_raw(&r2, &e2, &p2, &p, created);
                }
            }
            // les dossiers crees ensuite ne seront plus surveilles
            Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                if !refused.swap(true, Ordering::SeqCst) {
                    crate::log!("watcher: {e} -> dossier parcouru regulierement");
                }
            }
            Err(e) => {
                crate::log!("watcher: {e} -> rescan");
                rescan.store(true, Ordering::SeqCst);
            }
        };
        let mut inner =
            notify::RecommendedWatcher::new(on_event, config).map_err(io::Error::other)?;
        inner
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|e| {
                // sans la liste des chemins : un seul message lisible dans le journal
                let limit = matches!(e.kind, notify::ErrorKind::MaxFilesWatch);
                if limit {
                    io::Error::other("limite inotify du systeme atteinte, voir fs.inotify.max_user_watches")
                } else {
                    io::Error::other(e)
                }
            })?;

        let (r3, p3, s3) = (root.clone(), Arc::clone(&pending), Arc::clone(&stop));
        thread::Builder::new()
            .name("cotp-debounce".into())
            .spawn(move || {
                while !s3.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(50));
                    let now = Instant::now();
                    let due: Vec<PathBuf> = {
                        let mut g = p3.lock().unwrap_or_else(|e| e.into_inner());
                        let d: Vec<PathBuf> = g
                            .iter()
                            .filter(|(_, t)| **t <= now)
                            .map(|(p, _)| p.clone())
                            .collect();
                        for p in &d {
                            g.remove(p);
                        }
                        d
                    };
                    for abs in due {
                        if s3.load(Ordering::SeqCst) {
                            return;
                        }
                        let rel = to_rel(&r3, &abs);
                        let kind = match fs::metadata(&abs) {
                            Ok(m) if m.is_dir() => continue, // jamais d'evenement pour un dossier
                            Ok(_) => Kind::Upsert,
                            Err(_) => Kind::Delete,
                        };
                        listener(Event { kind, rel, abs });
                    }
                }
            })?;
        Ok(Watcher {
            _inner: inner,
            stop,
        })
    }
}

fn to_rel(root: &Path, abs: &Path) -> String {
    abs.strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn schedule(pending: &Mutex<HashMap<PathBuf, Instant>>, abs: PathBuf) {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(abs, Instant::now() + DEBOUNCE);
}

fn on_raw(
    root: &Path,
    excluded: &Excl,
    pending: &Mutex<HashMap<PathBuf, Instant>>,
    abs: &Path,
    created: bool,
) {
    let rel = to_rel(root, abs);
    if rel.is_empty() || excluded(&rel) {
        return;
    }
    if abs.is_dir() {
        // un dossier cree peut arriver deja rempli : on emet ses fichiers
        if created {
            emit_existing(root, excluded, pending, abs);
        }
        return;
    }
    schedule(pending, abs.to_path_buf());
}

fn emit_existing(
    root: &Path,
    excluded: &Excl,
    pending: &Mutex<HashMap<PathBuf, Instant>>,
    dir: &Path,
) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let rel = to_rel(root, &p);
        if rel.is_empty() || excluded(&rel) {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => emit_existing(root, excluded, pending, &p),
            Ok(t) if t.is_file() => schedule(pending, p),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_are_seen_and_reads_are_not() {
        let dir = std::env::temp_dir().join(format!("cot-watch-{}", crate::util::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = Arc::clone(&seen);
        let w = Watcher::start(
            &dir,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            |_| false,
            move |ev| {
                // comme le moteur : lire le fichier signale
                let _ = fs::read(&ev.abs);
                s2.lock().unwrap().push(ev.rel);
            },
        )
        .unwrap();
        fs::write(dir.join("a.txt"), "x").unwrap();
        thread::sleep(Duration::from_millis(2500));
        drop(w);
        let n = seen.lock().unwrap().len();
        assert!((1..=2).contains(&n), "{n} evenements pour une ecriture");
        fs::remove_dir_all(&dir).ok();
    }
}
