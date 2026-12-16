//! Moteur de synchronisation full-duplex, cote hub, en Rust.
//!
//! Portage du coeur de `cotransfert.SyncEngine` : scan initial -> echange des
//! manifestes -> reconciliation (dernier modifie gagne, suppressions) ->
//! application des cadres entrants avec gestion des conflits (keep-both par
//! defaut, master-wins, newer-wins), sans jamais de perte silencieuse.
//!
//! PORTE DANS CE MODULE :
//!   - scan de l'arbre local, exclusions de base (.cotransfert, copies de conflit) ;
//!   - manifeste (format TSV identique au Java) : envoi, reception, reconciliation ;
//!   - boucle recepteur ; application fichier/suppression ; conflits keep-both ;
//!   - ecriture atomique (fichier temporaire puis renommage).
//!
//! PAS ENCORE PORTE (jalons suivants, cf. TODO) :
//!   - Watcher live + anti-echo (suppressUpsert/suppressDelete) ;
//!   - .syncignore synchronise et sa logique de modele (ici : .cotransfert exclu
//!     en entier, donc .syncignore n'est ni synchronise ni honore) ;
//!   - resolution interactive des conflits (OP_RESOLVED/ACK a l'emission : pilotee
//!     par l'IHM web, hors perimetre). Les cadres OP_RESOLVED/ACK recus sont
//!     draines sans effet ;
//!   - fichiers en attente sur cible verrouillee (Pending/TargetBusy), remontee
//!     d'etat OP_STATUS, changements hors session.

use crate::frame::{
    self, Header, BASE_ABSENT, BASE_UNKNOWN, MANIFEST_PATH, OP_DELETE, OP_FILE,
};
use crate::index::{self, Index, State};
use crate::relpath;
use crate::session::{self, SharedWriter};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Politique de resolution des conflits (identique a `SyncEngine.ConflictPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    KeepBoth,
    MasterWins,
    NewerWins,
}

/// Suffixe des copies de conflit ; 15 caracteres d'horodatage suivent.
const COPY_TAG: &str = ".conflict-peer-";

/// Etat partage entre le recepteur et les threads d'envoi (le verrou "gate").
struct Shared {
    index: Index,
    /// Etat local courant (rel -> etat), alimente par le scan puis les applications.
    local: HashMap<String, State>,
}

/// Contexte immuable d'une session de sync.
struct Engine {
    dir: PathBuf,
    tmp_dir: PathBuf,
    is_master: bool,
    policy: ConflictPolicy,
    root_name: String,
    shared: Arc<Mutex<Shared>>,
    writer: SharedWriter,
}

/// Lance la synchronisation sur une connexion acceptee, apres le HELLO.
/// Bloque jusqu'a la fin du flux (EOF ou erreur).
pub fn run_hub(
    reader: BufReader<TcpStream>,
    writer: SharedWriter,
    dir: &Path,
    is_master: bool,
    policy: ConflictPolicy,
    root_name: &str,
) -> io::Result<()> {
    let dir = dir
        .canonicalize()
        .unwrap_or_else(|_| dir.to_path_buf());
    let tmp_dir = dir.join(".cotransfert").join("tmp");
    fs::create_dir_all(&tmp_dir)?;

    let mut idx = Index::new(&dir);
    idx.load();
    let local = scan_local(&dir);
    log(format_args!(
        "hub: scan initial = {} fichier(s) sous {}",
        local.len(),
        dir.display()
    ));

    let eng = Engine {
        dir,
        tmp_dir,
        is_master,
        policy,
        root_name: root_name.to_string(),
        shared: Arc::new(Mutex::new(Shared { index: idx, local })),
        writer,
    };

    // Notre manifeste part en premier (le recepteur du pair le reconciliera).
    eng.send_manifest()?;

    // Boucle recepteur : ce thread est le SEUL lecteur du flux.
    let result = eng.receiver_loop(reader);

    // Persistance finale de l'index.
    if let Ok(mut g) = eng.shared.lock() {
        g.index.save();
    }
    result
}

impl Engine {
    // --- exclusions --------------------------------------------------------

    /// Exclusions de base (cf. TODO : .syncignore non gere ici).
    fn excluded(&self, rel: &str) -> bool {
        rel.is_empty()
            || rel.contains(COPY_TAG)
            || rel == ".cotransfert"
            || rel.starts_with(".cotransfert/")
    }

    // --- manifeste ---------------------------------------------------------

    fn send_manifest(&self) -> io::Result<()> {
        let payload = {
            let g = self.shared.lock().unwrap();
            let mut s = String::new();
            for (rel, st) in &g.local {
                s.push_str(&format!("{}\t{}\t{}\t{}\n", st.hash, st.mtime, st.size, rel));
            }
            s.into_bytes()
        };
        let h = Header {
            op: OP_FILE,
            rel_path: MANIFEST_PATH.to_string(),
            size: payload.len() as i64,
            mod_time: 0,
            hash: 0,
            base: BASE_UNKNOWN,
        };
        session::send_frame(&self.writer, &h, &mut &payload[..])?;
        log(format_args!("hub: manifeste envoye ({} octets)", payload.len()));
        Ok(())
    }

    // --- boucle recepteur --------------------------------------------------

    fn receiver_loop(&self, mut reader: BufReader<TcpStream>) -> io::Result<()> {
        loop {
            let h = match frame::read_header(&mut reader) {
                Ok(h) => h,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    log(format_args!("hub: flux termine (fin de session)"));
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            match h.op {
                OP_FILE if h.rel_path == MANIFEST_PATH => {
                    let mut buf = Vec::new();
                    frame::copy_content(&mut reader, Some(&mut buf), h.content_len(), &h.rel_path)?;
                    self.handle_manifest(&buf);
                }
                OP_FILE => self.handle_incoming_file(&mut reader, &h)?,
                OP_DELETE => {
                    frame::copy_content(&mut reader, None, h.content_len(), &h.rel_path)?;
                    self.handle_incoming_delete(&h);
                }
                other => {
                    // OP_STATUS / OP_PING / OP_RESOLVED / OP_RESOLVED_ACK / inconnu :
                    // draine le contenu pour ne pas desynchroniser le flux.
                    frame::copy_content(&mut reader, None, h.content_len(), &h.rel_path)?;
                    log(format_args!(
                        "hub: cadre op={other} path=\"{}\" draine (non traite)",
                        h.rel_path
                    ));
                }
            }
        }
    }

    // --- reconciliation ----------------------------------------------------

    fn handle_manifest(&self, payload: &[u8]) {
        let peer = parse_manifest(payload);
        log(format_args!(
            "hub: manifeste du pair ({} entrees), reconciliation...",
            peer.len()
        ));

        let (to_push, to_delete) = {
            let g = self.shared.lock().unwrap();
            let mut to_push: Vec<(String, i64)> = Vec::new();
            // a) fichiers a pousser : le pair ne les a pas, ou nous sommes plus recents.
            for (rel, mine) in &g.local {
                if self.excluded(rel) {
                    continue;
                }
                let push = match peer.get(rel) {
                    None => true,
                    Some(their) if their.hash == mine.hash => false,
                    Some(their) if mine.mtime > their.mtime => true,
                    Some(their) if mine.mtime == their.mtime => mine.hash > their.hash,
                    Some(_) => false,
                };
                if push {
                    let base = peer.get(rel).map(|t| t.hash).unwrap_or(BASE_ABSENT);
                    to_push.push((rel.clone(), base));
                }
            }
            // b) suppressions hors-ligne : dans l'index, absent du disque, et le pair
            //    a encore la version de reference (il ne l'a pas modifiee).
            let mut to_delete: Vec<(String, i64)> = Vec::new();
            for (rel, ref_state) in g.index.iter() {
                if g.local.contains_key(rel) || self.excluded(rel) {
                    continue;
                }
                match peer.get(rel) {
                    None => {}
                    Some(their) if their.hash == ref_state.hash => {
                        to_delete.push((rel.clone(), their.hash));
                    }
                    Some(_) => log(format_args!(
                        "hub: [CONFLIT] {rel} supprime ici mais modifie chez le pair -> conserve"
                    )),
                }
            }
            (to_push, to_delete)
        };

        // Les envois partent d'un AUTRE thread : le recepteur doit continuer de lire,
        // sinon deux pairs qui poussent beaucoup remplissent les tampons TCP l'un de
        // l'autre sans plus jamais lire (blocage definitif).
        let eng = self.clone_ctx();
        thread::spawn(move || eng.push_reconciled(to_push, to_delete));
    }

    fn push_reconciled(&self, to_push: Vec<(String, i64)>, to_delete: Vec<(String, i64)>) {
        let mut pushed = 0;
        let mut deleted = 0;
        for (rel, base) in &to_push {
            match self.send_local_file(rel, *base) {
                Ok(true) => pushed += 1,
                Ok(false) => {} // disparu entre-temps
                Err(e) => {
                    log(format_args!("hub: reconciliation interrompue ({e})"));
                    return;
                }
            }
        }
        for (rel, base) in &to_delete {
            {
                let g = self.shared.lock().unwrap();
                if g.local.contains_key(rel) || self.dir.join(rel).exists() {
                    continue; // reapparu ou recu entre-temps : plus une suppression
                }
            }
            if self.send_delete(rel, *base).is_err() {
                return;
            }
            let mut g = self.shared.lock().unwrap();
            g.index.remove(rel);
            deleted += 1;
        }
        {
            let mut g = self.shared.lock().unwrap();
            g.index.save();
        }
        log(format_args!(
            "hub: reconciliation: {pushed} pousse(s), {deleted} suppression(s)"
        ));
    }

    // --- envoi d'un fichier local -----------------------------------------

    /// Envoie `rel` au pair avec la base donnee, met a jour index + local.
    /// Rend `false` si le fichier n'existe plus. Ne tient AUCUN verrou pendant
    /// le streaming (seulement de brefs verrous avant et apres).
    fn send_local_file(&self, rel: &str, base: i64) -> io::Result<bool> {
        let abs = self.dir.join(rel);
        let meta = match fs::metadata(&abs) {
            Ok(m) if m.is_file() => m,
            _ => return Ok(false),
        };
        let size = meta.len() as i64;
        let mtime = system_millis(meta.modified().ok());
        let hash = index::hash_prefix(&abs, size)?;
        let h = Header {
            op: OP_FILE,
            rel_path: rel.to_string(),
            size,
            mod_time: mtime,
            hash,
            base,
        };
        let mut f = File::open(&abs)?;
        session::send_frame(&self.writer, &h, &mut f)?;
        let st = State::new(hash, mtime, size);
        let mut g = self.shared.lock().unwrap();
        g.index.put(rel, st);
        g.local.insert(rel.to_string(), st);
        Ok(true)
    }

    fn send_delete(&self, rel: &str, base: i64) -> io::Result<()> {
        let h = Header {
            op: OP_DELETE,
            rel_path: rel.to_string(),
            size: 0,
            mod_time: now_millis(),
            hash: 0,
            base,
        };
        session::send_control(&self.writer, &h)
    }

    // --- application d'un fichier entrant ----------------------------------

    fn handle_incoming_file(&self, reader: &mut BufReader<TcpStream>, m: &Header) -> io::Result<()> {
        // Toujours consommer le contenu dans un fichier temporaire (le flux reste
        // synchronise meme si on decide ensuite de ne pas l'appliquer).
        let tmp = self.tmp_dir.join(unique_name());
        {
            let mut out = File::create(&tmp)?;
            frame::copy_content(reader, Some(&mut out), m.content_len(), &m.rel_path)?;
            if m.mod_time > 0 {
                let _ = out.set_modified(UNIX_EPOCH + Duration::from_millis(m.mod_time as u64));
            }
            out.flush()?;
        }

        // Chemin local sur : refuse toute sortie de la racine.
        let target = match relpath::resolve_under(&self.dir, &m.rel_path) {
            Ok(p) => p,
            Err(why) => {
                let _ = fs::remove_file(&tmp);
                log(format_args!("hub: cadre refuse ({why})"));
                return Ok(());
            }
        };
        if self.excluded(&m.rel_path) {
            let _ = fs::remove_file(&tmp);
            return Ok(());
        }

        // Decision + ecritures rapides sous le verrou ; repush eventuel hors verrou.
        let post = {
            let mut g = self.shared.lock().unwrap();
            self.apply_incoming(&mut g, m, &tmp, &target)
        };
        if let Post::Repush(rel, base) = post {
            self.send_local_file(&rel, base)?;
        }
        Ok(())
    }

    /// Decide du sort d'un fichier recu (deja ecrit dans `tmp`). Tient le verrou.
    fn apply_incoming(&self, g: &mut Shared, m: &Header, tmp: &Path, target: &Path) -> Post {
        let rel = &m.rel_path;
        let local_hash = if is_regular_file(target) {
            index::hash_file(target).ok()
        } else {
            None
        };

        // Cas convergent / echo : le pair a deja le meme contenu que nous.
        if local_hash == Some(m.hash) {
            let _ = fs::remove_file(tmp);
            g.index.put(rel, State::new(m.hash, m.mod_time, m.size));
            return Post::Nothing;
        }

        let ref_state = g.index.get(rel);
        let base_ok = m.base == BASE_UNKNOWN || local_hash == Some(m.base);
        let local_untouched = local_hash.is_none()
            || ref_state.map(|r| Some(r.hash) == local_hash).unwrap_or(false) && base_ok;

        if local_untouched {
            // Cas normal : le pair a change, nous n'avons pas touche -> on applique.
            if let Err(e) = self.apply_tmp(tmp, target) {
                log(format_args!("hub: {rel} non applique ({e})"));
                let _ = fs::remove_file(tmp);
                return Post::Nothing;
            }
            g.index.put(rel, State::new(m.hash, m.mod_time, m.size));
            g.local.insert(rel.clone(), State::new(m.hash, 0, 0));
            return Post::Nothing;
        }

        // VRAI CONFLIT : divergence des deux cotes.
        match self.policy {
            ConflictPolicy::MasterWins => {
                if self.is_master {
                    let _ = fs::remove_file(tmp);
                    log(format_args!("hub: [CONFLIT] {rel} : maitre, local conserve et repousse"));
                    Post::Repush(rel.clone(), m.hash)
                } else {
                    self.force_apply(g, m, tmp, target);
                    Post::Nothing
                }
            }
            ConflictPolicy::NewerWins => {
                let local_mtime = fs::metadata(target)
                    .and_then(|md| md.modified())
                    .ok()
                    .map(|t| system_millis(Some(t)))
                    .unwrap_or(i64::MIN);
                if m.mod_time > local_mtime {
                    log(format_args!("hub: [CONFLIT] {rel} : entrante plus recente -> appliquee"));
                    self.force_apply(g, m, tmp, target);
                    Post::Nothing
                } else {
                    let _ = fs::remove_file(tmp);
                    log(format_args!("hub: [CONFLIT] {rel} : locale plus recente -> conservee et repoussee"));
                    Post::Repush(rel.clone(), m.hash)
                }
            }
            ConflictPolicy::KeepBoth => {
                if let Err(e) = self.keep_both(g, tmp, target, m) {
                    log(format_args!("hub: conflit {rel} : copie non ecrite ({e})"));
                }
                Post::Nothing
            }
        }
    }

    /// Applique le tmp et met a jour l'index (utilise par master/newer wins).
    fn force_apply(&self, g: &mut Shared, m: &Header, tmp: &Path, target: &Path) {
        if let Err(e) = self.apply_tmp(tmp, target) {
            log(format_args!("hub: {} non applique ({e})", m.rel_path));
            let _ = fs::remove_file(tmp);
            return;
        }
        g.index.put(&m.rel_path, State::new(m.hash, m.mod_time, m.size));
        g.local.insert(m.rel_path.clone(), State::new(m.hash, 0, 0));
    }

    /// Pose le contenu temporaire sur la cible de facon atomique.
    fn apply_tmp(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // fs::rename est atomique sur le meme systeme de fichiers.
        match fs::rename(tmp, target) {
            Ok(()) => Ok(()),
            Err(_) => {
                // Repli : volumes differents -> copie puis suppression du tmp.
                fs::copy(tmp, target)?;
                fs::remove_file(tmp)?;
                Ok(())
            }
        }
    }

    /// KEEP_BOTH : on ne touche pas au local, on depose l'entrant a cote.
    fn keep_both(&self, g: &mut Shared, tmp: &Path, target: &Path, m: &Header) -> io::Result<()> {
        let rel = &m.rel_path;
        // Nom libre : deux conflits sur le meme fichier la meme seconde ne s'ecrasent pas.
        let mut stamp = now_secs();
        let mut conflict_rel = format!("{rel}{COPY_TAG}{}", utc_stamp(stamp));
        let mut conflict = self.dir.join(&conflict_rel);
        let mut tries = 0;
        while conflict.exists() && tries < 3600 {
            stamp += 1;
            conflict_rel = format!("{rel}{COPY_TAG}{}", utc_stamp(stamp));
            conflict = self.dir.join(&conflict_rel);
            tries += 1;
        }
        if let Some(parent) = conflict.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(tmp, &conflict).or_else(|_| {
            fs::copy(tmp, &conflict).and_then(|_| fs::remove_file(tmp))
        })?;
        // On fige l'index sur l'etat local courant pour ne pas re-signaler en boucle.
        if is_regular_file(target) {
            if let Ok(h) = index::hash_file(target) {
                let mtime = fs::metadata(target)
                    .and_then(|md| md.modified())
                    .ok()
                    .map(|t| system_millis(Some(t)))
                    .unwrap_or(0);
                let size = fs::metadata(target).map(|md| md.len() as i64).unwrap_or(0);
                g.index.put(rel, State::new(h, mtime, size));
            }
        }
        log(format_args!(
            "hub: [CONFLIT] {rel} : divergence des deux cotes, entrant conserve sous {conflict_rel}"
        ));
        Ok(())
    }

    // --- suppression entrante ---------------------------------------------

    fn handle_incoming_delete(&self, m: &Header) {
        let rel = &m.rel_path;
        if self.excluded(rel) {
            return;
        }
        let target = match relpath::resolve_under(&self.dir, rel) {
            Ok(p) => p,
            Err(why) => {
                log(format_args!("hub: suppression refusee ({why})"));
                return;
            }
        };
        let mut g = self.shared.lock().unwrap();

        if is_regular_file(&target) {
            let local_hash = index::hash_file(&target).ok();
            let ref_state = g.index.get(rel);
            let base_ok = m.base == BASE_UNKNOWN || local_hash == Some(m.base);
            let local_untouched = ref_state.map(|r| Some(r.hash) == local_hash).unwrap_or(false) && base_ok;
            if self.policy == ConflictPolicy::KeepBoth && !local_untouched {
                // Supprime chez le pair mais modifie ici -> on conserve le local ;
                // on oublie la reference pour qu'il reparte vers le pair.
                log(format_args!(
                    "hub: [CONFLIT] {rel} : supprime chez le pair mais modifie ici -> conserve local"
                ));
                g.index.remove(rel);
                return;
            }
        }
        if let Err(e) = fs::remove_file(&target) {
            if e.kind() != io::ErrorKind::NotFound {
                log(format_args!("hub: suppression {rel} : {e}"));
            }
        }
        g.index.remove(rel);
        g.local.remove(rel);
        if let Some(parent) = target.parent() {
            self.prune_empty_dirs(parent);
        }
    }

    /// Retire les dossiers devenus vides en remontant vers la racine (jamais la
    /// racine ni .cotransfert).
    fn prune_empty_dirs(&self, start: &Path) {
        let root = &self.dir;
        let meta = root.join(".cotransfert");
        let mut d = start.to_path_buf();
        while d.starts_with(root) && d != *root && !d.starts_with(&meta) {
            let empty = match fs::read_dir(&d) {
                Ok(mut it) => it.next().is_none(),
                Err(_) => return, // illisible ou disparu
            };
            if !empty {
                return;
            }
            if fs::remove_dir(&d).is_err() {
                return;
            }
            match d.parent() {
                Some(p) => d = p.to_path_buf(),
                None => return,
            }
        }
    }

    // --- contexte partageable pour un thread d'envoi -----------------------

    fn clone_ctx(&self) -> Engine {
        Engine {
            dir: self.dir.clone(),
            tmp_dir: self.tmp_dir.clone(),
            is_master: self.is_master,
            policy: self.policy,
            root_name: self.root_name.clone(),
            shared: Arc::clone(&self.shared),
            writer: Arc::clone(&self.writer),
        }
    }
}

/// Action a executer APRES avoir relache le verrou (envoi lent).
enum Post {
    Nothing,
    Repush(String, i64),
}

// --- fonctions libres ------------------------------------------------------

fn parse_manifest(payload: &[u8]) -> HashMap<String, State> {
    let mut peer = HashMap::new();
    let text = String::from_utf8_lossy(payload);
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let mut it = line.splitn(4, '\t');
        let hash = it.next().and_then(|s| s.parse().ok());
        let mtime = it.next().and_then(|s| s.parse().ok());
        let size = it.next().and_then(|s| s.parse().ok());
        let rel = it.next();
        if let (Some(hash), Some(mtime), Some(size), Some(rel)) = (hash, mtime, size, rel) {
            if !rel.is_empty() {
                peer.insert(rel.to_string(), State::new(hash, mtime, size));
            }
        }
    }
    peer
}

/// Scanne l'arbre local en '/'-relatif, sans descendre dans les dossiers exclus.
fn scan_local(dir: &Path) -> HashMap<String, State> {
    let mut out = HashMap::new();
    walk(dir, dir, &mut out);
    out
}

fn walk(root: &Path, cur: &Path, out: &mut HashMap<String, State>) {
    let entries = match fs::read_dir(cur) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let rel = match path.strip_prefix(root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        // Exclusions : on ne descend pas dans .cotransfert ni dans les copies de conflit.
        if rel == ".cotransfert" || rel.contains(COPY_TAG) {
            continue;
        }
        if ft.is_dir() {
            walk(root, &path, out);
        } else if ft.is_file() {
            if let Ok(hash) = index::hash_file(&path) {
                let meta = entry.metadata().ok();
                let mtime = meta.as_ref().and_then(|m| m.modified().ok());
                let size = meta.as_ref().map(|m| m.len() as i64).unwrap_or(0);
                out.insert(rel, State::new(hash, system_millis(mtime), size));
            }
        }
        // symlinks et autres : ignores
    }
}

fn is_regular_file(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

fn system_millis(t: Option<SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    system_millis(Some(SystemTime::now()))
}

fn now_secs() -> i64 {
    now_millis() / 1000
}

fn unique_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}", now_millis(), n)
}

/// Horodatage UTC "yyyyMMdd-HHmmss" (15 caracteres) a partir d'un instant epoch.
fn utc_stamp(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs = epoch_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Calendrier civil a partir d'un nombre de jours depuis 1970-01-01 (algo de
/// Howard Hinnant, exact, sans table ni dependance).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn log(args: std::fmt::Arguments<'_>) {
    println!("{args}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trip() {
        let mut m = HashMap::new();
        m.insert("a/b.txt".to_string(), State::new(42, 1000, 7));
        m.insert("c.bin".to_string(), State::new(99, 2000, 0));
        let mut payload = String::new();
        for (rel, s) in &m {
            payload.push_str(&format!("{}\t{}\t{}\t{}\n", s.hash, s.mtime, s.size, rel));
        }
        let back = parse_manifest(payload.as_bytes());
        assert_eq!(back.len(), 2);
        assert_eq!(back["a/b.txt"].hash, 42);
        assert_eq!(back["c.bin"].size, 0);
    }

    #[test]
    fn utc_stamp_is_15_chars_and_known_epoch() {
        // 2021-01-01T00:00:00Z = 1609459200
        assert_eq!(utc_stamp(1_609_459_200), "20210101-000000");
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(1_609_459_200).len(), 15);
    }

    #[test]
    fn civil_from_days_leap_year() {
        // 2020-02-29 is day 18321 since epoch.
        assert_eq!(civil_from_days(18_321), (2020, 2, 29));
    }
}
