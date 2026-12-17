//! Conflits en attente et memoire des choix, portage de `cotransfert.Conflicts`.
//!
//! Avec keep-both, un fichier modifie des deux cotes n'est jamais ecrase : le
//! poste garde sa version et depose celle de l'autre a cote, sous
//! `fichier.conflict-peer-AAAAMMJJ-HHMMSS`, avec une ligne dans
//! `.cotransfert/conflicts.log` ("date TAB chemin TAB -> copie"). Un conflit est
//! "en attente" tant que sa copie existe.
//!
//! La resolution passe par le moteur du dossier s'il tourne (jamais d'ecriture
//! concurrente), sinon directement sur le disque et l'index, sous le verrou du
//! dossier. Quand plusieurs clients partagent un dossier du hub, chacun a son
//! journal et sa memoire (voir `state`) : un conflit appartient au client dont la
//! version a ete mise de cote, et le choix lui est envoye. La memoire des choix (`.cotransfert/resolutions.tsv`, meme format
//! que le Java) fait partir le choix a la prochaine session s'il n'a pas pu partir.

use crate::engine::Engine;
use crate::frame::BASE_ABSENT;
use crate::index::{self, Index, State};
use crate::state;
use crate::syncignore::{COPY_TAG, META};
use crate::util;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const MSG_UNKNOWN_ROOT: &str = "dossier inconnu";
pub const MSG_UNKNOWN_CONFLICT: &str = "conflit inconnu";
pub const MSG_UNKNOWN_COPY: &str = "copie inconnue";
pub const MSG_LOCKED: &str = "fichier verrouille";

/// Vrai pour "x.conflict-peer-AAAAMMJJ-HHMMSS" (nom de fichier).
pub fn is_copy(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let Some(i) = name.rfind(COPY_TAG) else {
        return false;
    };
    if i == 0 {
        return false;
    }
    let tail = &name[i + COPY_TAG.len()..];
    let b = tail.as_bytes();
    b.len() == 15
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(k, c)| k == 8 || c.is_ascii_digit())
}

/// Chemin relatif sur : ni absolu, ni "..", ni lecteur, ni dossier interne.
pub fn safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 4096 || rel.starts_with('/') || rel.contains(['\\', ':', '\0'])
    {
        return false;
    }
    if rel
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return false;
    }
    rel != META && !rel.starts_with(".cotransfert/")
}

// =============================================================================
//  Memoire des choix
// =============================================================================

pub const MEMO_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

#[derive(Debug, Clone)]
pub struct Mine {
    pub kept: i64,
    pub discarded: i64,
    pub base: i64,
    pub time: i64,
    pub sent: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Peer {
    pub kept: i64,
    pub discarded: i64,
}

pub struct Memo {
    file: PathBuf,
    mine: BTreeMap<String, Mine>,
    peer: BTreeMap<String, Peer>,
    dirty: bool,
}

impl Memo {
    pub fn new(state_dir: &Path) -> Memo {
        Memo {
            file: state_dir.join("resolutions.tsv"),
            mine: BTreeMap::new(),
            peer: BTreeMap::new(),
            dirty: false,
        }
    }

    pub fn load(&mut self) {
        self.mine.clear();
        self.peer.clear();
        self.dirty = false;
        let Ok(text) = fs::read_to_string(&self.file) else {
            return;
        };
        let now = util::now_millis();
        for line in text.lines() {
            let f: Vec<&str> = line.splitn(7, '\t').collect();
            if f.len() < 7 {
                continue;
            }
            let (Ok(kept), Ok(disc), Ok(base), Ok(time)) = (
                f[1].parse::<i64>(),
                f[2].parse::<i64>(),
                f[3].parse::<i64>(),
                f[4].parse::<i64>(),
            ) else {
                continue;
            };
            if now - time > MEMO_TTL_MS {
                self.dirty = true;
                continue;
            }
            match f[0] {
                "M" => {
                    self.mine.insert(
                        f[6].to_string(),
                        Mine {
                            kept,
                            discarded: disc,
                            base,
                            time,
                            sent: f[5] == "1",
                        },
                    );
                }
                "P" => {
                    self.peer.insert(
                        f[6].to_string(),
                        Peer {
                            kept,
                            discarded: disc,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let r = if self.mine.is_empty() && self.peer.is_empty() {
            match fs::remove_file(&self.file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            let now = util::now_millis();
            let mut s = String::new();
            for (rel, m) in &self.mine {
                s.push_str(&format!(
                    "M\t{}\t{}\t{}\t{}\t{}\t{rel}\n",
                    m.kept,
                    m.discarded,
                    m.base,
                    m.time,
                    if m.sent { "1" } else { "0" }
                ));
            }
            for (rel, p) in &self.peer {
                s.push_str(&format!(
                    "P\t{}\t{}\t0\t{now}\t0\t{rel}\n",
                    p.kept, p.discarded
                ));
            }
            util::write_atomic(&self.file, s.as_bytes())
        };
        if let Err(e) = r {
            self.dirty = true;
            crate::log!("conflits: memoire des choix non enregistree ({e})");
        }
    }

    pub fn mine(&self, rel: &str) -> Option<Mine> {
        self.mine.get(rel).cloned()
    }
    pub fn mine_paths(&self) -> Vec<String> {
        self.mine.keys().cloned().collect()
    }
    pub fn put_mine(&mut self, rel: &str, kept: i64, discarded: i64, base: i64) {
        self.mine.insert(
            rel.to_string(),
            Mine {
                kept,
                discarded,
                base,
                time: util::now_millis(),
                sent: false,
            },
        );
        self.dirty = true;
    }
    pub fn drop_mine(&mut self, rel: &str) {
        if self.mine.remove(rel).is_some() {
            self.dirty = true;
        }
    }
    pub fn sent(&mut self, rel: &str) {
        if let Some(m) = self.mine.get_mut(rel) {
            if !m.sent {
                m.sent = true;
                self.dirty = true;
            }
        }
    }
    /// Accuse de reception du pair pour le choix "contenu garde = kept".
    pub fn ack(&mut self, rel: &str, kept: i64) {
        if self.mine.get(rel).map(|m| m.kept == kept).unwrap_or(false) {
            self.mine.remove(rel);
            self.dirty = true;
        }
    }
    pub fn put_peer(&mut self, rel: &str, kept: i64, discarded: i64) {
        self.peer.insert(rel.to_string(), Peer { kept, discarded });
        self.dirty = true;
    }
    pub fn take_peer(&mut self, rel: &str) -> Option<Peer> {
        let p = self.peer.remove(rel);
        if p.is_some() {
            self.dirty = true;
        }
        p
    }
}

// =============================================================================
//  Liste des conflits en attente
// =============================================================================

#[derive(Debug, Clone)]
pub struct Entry {
    pub root: String,
    pub path: String,
    pub copy: String,
    pub when: String,
    pub mine_exists: bool,
    pub mine_size: i64,
    pub mine_time: i64,
    pub theirs_size: i64,
    pub theirs_time: i64,
}

/// Lignes "date TAB chemin TAB -> copie" ; toute autre forme est ignoree.
fn parse_log(state_dir: &Path) -> Vec<(String, String, String)> {
    let Ok(text) = fs::read_to_string(state_dir.join("conflicts.log")) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 || !f[2].starts_with("-> ") {
            continue;
        }
        let d = f[0];
        let db = d.as_bytes();
        if db.len() != 15
            || db[8] != b'-'
            || !db
                .iter()
                .enumerate()
                .all(|(k, c)| k == 8 || c.is_ascii_digit())
        {
            continue;
        }
        let rel = f[1];
        let copy = &f[2][3..];
        if !safe_rel(rel)
            || !safe_rel(copy)
            || !is_copy(copy)
            || !copy.starts_with(&format!("{rel}{COPY_TAG}"))
        {
            continue;
        }
        if copy.len() != rel.len() + COPY_TAG.len() + 15 || !seen.insert(copy.to_string()) {
            continue;
        }
        let when = format!(
            "{}-{}-{} {}:{}:{}",
            &d[0..4],
            &d[4..6],
            &d[6..8],
            &d[9..11],
            &d[11..13],
            &d[13..15]
        );
        out.push((when, rel.to_string(), copy.to_string()));
    }
    out
}

fn snapshot(name: &str, dir: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    for (when, rel, copy) in parse_log(&state::state_dir(name, dir)) {
        let Ok(cm) = fs::symlink_metadata(dir.join(&copy)) else {
            continue;
        };
        if !cm.is_file() {
            continue;
        }
        let (mut mine, mut ms, mut mt) = (false, 0, 0);
        if let Ok(m) = fs::metadata(dir.join(&rel)) {
            if m.is_file() {
                mine = true;
                ms = m.len() as i64;
                mt = util::system_millis(m.modified().ok());
            }
        }
        out.push(Entry {
            root: name.to_string(),
            path: rel,
            copy,
            when,
            mine_exists: mine,
            mine_size: ms,
            mine_time: mt,
            theirs_size: cm.len() as i64,
            theirs_time: util::system_millis(cm.modified().ok()),
        });
    }
    out
}

// =============================================================================
//  Dossiers connus et moteurs en cours
// =============================================================================

pub struct Root {
    pub name: String,
    pub dir: PathBuf,
    /// Exclut l'un de l'autre le demarrage d'un moteur et une resolution sans moteur.
    lock: Mutex<Option<Arc<Engine>>>,
}

fn roots() -> &'static Mutex<Vec<Arc<Root>>> {
    static R: OnceLock<Mutex<Vec<Arc<Root>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn register(name: &str, dir: &Path) {
    let mut g = roots().lock().unwrap_or_else(|e| e.into_inner());
    if g.iter().any(|r| r.name == name) {
        return;
    }
    g.push(Arc::new(Root {
        name: name.to_string(),
        dir: dir.to_path_buf(),
        lock: Mutex::new(None),
    }));
}

fn root(name: &str) -> Option<Arc<Root>> {
    roots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|r| r.name == name)
        .cloned()
}

/// Un moteur demarre : `load` (index + memoire) s'execute sous le verrou du dossier.
pub fn attach(name: &str, dir: &Path, engine: &Arc<Engine>, load: impl FnOnce()) {
    register(name, dir);
    let r = root(name).expect("dossier enregistre");
    let mut g = r.lock.lock().unwrap_or_else(|e| e.into_inner());
    load();
    *g = Some(Arc::clone(engine));
}

pub fn detach(name: &str, engine: &Arc<Engine>) {
    if let Some(r) = root(name) {
        let mut g = r.lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().map(|e| Arc::ptr_eq(e, engine)).unwrap_or(false) {
            *g = None;
        }
    }
}

pub fn list(name: &str) -> Vec<Entry> {
    root(name)
        .map(|r| snapshot(&r.name, &r.dir))
        .unwrap_or_default()
}

pub fn count(name: &str) -> usize {
    list(name).len()
}

/// Copies en attente pour ce fichier, dans l'ordre du journal.
pub fn copies_of(name: &str, rel: &str) -> Vec<String> {
    list(name)
        .into_iter()
        .filter(|e| e.path == rel)
        .map(|e| e.copy)
        .collect()
}

pub fn pending_paths(name: &str) -> HashSet<String> {
    list(name).into_iter().map(|e| e.path).collect()
}

/// Corps de GET /api/conflicts.
pub fn json() -> String {
    let all: Vec<Entry> = {
        let rs = roots().lock().unwrap_or_else(|e| e.into_inner()).clone();
        rs.iter().flat_map(|r| snapshot(&r.name, &r.dir)).collect()
    };
    let mut sb = format!("{{\"count\":{},\"conflicts\":[", all.len());
    for (i, e) in all.iter().enumerate() {
        if i > 0 {
            sb.push(',');
        }
        sb.push_str(&format!(
            "{{\"root\":{},\"path\":{},\"copy\":{},\"when\":{},\"mineExists\":{},\"mineSize\":{},\"mineTime\":{},\"theirsSize\":{},\"theirsTime\":{}}}",
            util::jq(&e.root),
            util::jq(&e.path),
            util::jq(&e.copy),
            util::jq(&e.when),
            e.mine_exists,
            e.mine_size,
            e.mine_time,
            e.theirs_size,
            e.theirs_time
        ));
    }
    sb.push_str("]}");
    sb
}

// =============================================================================
//  Resolution
// =============================================================================

#[derive(Debug, Clone)]
pub struct Item {
    pub path: String,
    pub copy: String,
}

pub struct Outcome {
    pub resolved: usize,
    /// (dossier, copie, raison)
    pub failed: Vec<(String, String, String)>,
}

impl Outcome {
    pub fn json(&self) -> String {
        let mut sb = format!(
            "{{\"ok\":{},\"resolved\":{},\"failed\":[",
            self.failed.is_empty(),
            self.resolved
        );
        for (i, (r, c, m)) in self.failed.iter().enumerate() {
            if i > 0 {
                sb.push(',');
            }
            sb.push_str(&format!(
                "{{\"root\":{},\"copy\":{},\"message\":{}}}",
                util::jq(r),
                util::jq(c),
                util::jq(m)
            ));
        }
        sb.push_str("]}");
        sb
    }
}

pub fn resolve(root_name: &str, copy: &str, mine: bool) -> Outcome {
    let Some(r) = root(root_name) else {
        return Outcome {
            resolved: 0,
            failed: vec![(root_name.into(), copy.into(), MSG_UNKNOWN_ROOT.into())],
        };
    };
    if !safe_rel(copy) || !is_copy(copy) {
        return Outcome {
            resolved: 0,
            failed: vec![(r.name.clone(), copy.into(), MSG_UNKNOWN_COPY.into())],
        };
    }
    let Some(found) = snapshot(&r.name, &r.dir)
        .into_iter()
        .find(|e| e.copy == copy)
    else {
        return Outcome {
            resolved: 0,
            failed: vec![(r.name.clone(), copy.into(), MSG_UNKNOWN_CONFLICT.into())],
        };
    };
    let mut failed = Vec::new();
    let ok = run(
        &r,
        vec![Item {
            path: found.path,
            copy: found.copy,
        }],
        mine,
        &mut failed,
    );
    Outcome {
        resolved: ok,
        failed,
    }
}

pub fn resolve_all(root_name: Option<&str>, mine: bool) -> Outcome {
    let list: Vec<Arc<Root>> = match root_name {
        Some(n) => match root(n) {
            Some(r) => vec![r],
            None => {
                return Outcome {
                    resolved: 0,
                    failed: vec![(n.into(), String::new(), MSG_UNKNOWN_ROOT.into())],
                }
            }
        },
        None => roots().lock().unwrap_or_else(|e| e.into_inner()).clone(),
    };
    let mut failed = Vec::new();
    let mut ok = 0;
    for r in list {
        let items: Vec<Item> = snapshot(&r.name, &r.dir)
            .into_iter()
            .map(|e| Item {
                path: e.path,
                copy: e.copy,
            })
            .collect();
        if !items.is_empty() {
            ok += run(&r, items, mine, &mut failed);
        }
    }
    Outcome {
        resolved: ok,
        failed,
    }
}

/// Plusieurs copies d'un meme fichier : une par passe, dans l'ordre du journal.
fn run(
    r: &Root,
    items: Vec<Item>,
    mine: bool,
    failed: &mut Vec<(String, String, String)>,
) -> usize {
    let mut ok = 0;
    let mut left = items;
    while !left.is_empty() {
        let mut round = Vec::new();
        let mut later = Vec::new();
        let mut paths = HashSet::new();
        for it in left {
            if paths.insert(it.path.clone()) {
                round.push(it)
            } else {
                later.push(it)
            }
        }
        let ko = pass(r, &round, mine);
        for it in &round {
            match ko.get(&it.copy) {
                None => ok += 1,
                Some(why) => failed.push((r.name.clone(), it.copy.clone(), why.clone())),
            }
        }
        left = later;
    }
    ok
}

fn pass(r: &Root, round: &[Item], mine: bool) -> BTreeMap<String, String> {
    for _ in 0..400 {
        let engine = r.lock.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(e) = engine {
            match e.resolve(round, mine) {
                Some(ko) => return ko,
                None => {
                    util::sleep_ms(25); // moteur en cours d'arret : il se detache dans un instant
                    continue;
                }
            }
        }
        let g = r.lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            continue;
        }
        // un autre client de ce dossier peut avoir son moteur en route
        let dir_lock = state::dir_lock(&r.dir);
        let _w = dir_lock.lock().unwrap_or_else(|e| e.into_inner());
        let st = state::state_dir(&r.name, &r.dir);
        let mut idx = Index::new(&st);
        idx.load();
        let mut memo = Memo::new(&st);
        memo.load();
        let ko = choose(&r.dir, &mut idx, &mut memo, round, mine, &mut |_, _| {});
        crate::log!(
            "conflits[{}]: {} choix applique(s) hors session ({}) ; l'envoi au pair partira a la prochaine session",
            r.name,
            round.len() - ko.len(),
            if mine { "ma version" } else { "version de l'autre poste" }
        );
        drop(g);
        return ko;
    }
    round
        .iter()
        .map(|it| (it.copy.clone(), "dossier occupe, reessayer".to_string()))
        .collect()
}

/// Coeur de la resolution, commun au moteur et au mode sans moteur. Rien n'est
/// envoye ici : la memoire porte ce qui reste a envoyer (`sent` faux).
/// `before_replace(chemin, empreinte)` est prevenu juste avant qu'un fichier soit remplace.
pub fn choose(
    dir: &Path,
    index: &mut Index,
    memo: &mut Memo,
    items: &[Item],
    mine: bool,
    before_replace: &mut dyn FnMut(&str, i64),
) -> BTreeMap<String, String> {
    struct Plan {
        it: Item,
        copy: PathBuf,
        target: PathBuf,
        h_copy: i64,
        t_copy: i64,
        s_copy: i64,
        has: bool,
        h_mine: i64,
        prev: Option<State>,
    }
    let mut ko = BTreeMap::new();
    let mut plans = Vec::new();
    for it in items {
        if !safe_rel(&it.path) || !safe_rel(&it.copy) || !is_copy(&it.copy) {
            ko.insert(it.copy.clone(), MSG_UNKNOWN_COPY.to_string());
            continue;
        }
        let copy = dir.join(&it.copy);
        let target = dir.join(&it.path);
        if copy.parent() != target.parent() {
            ko.insert(it.copy.clone(), MSG_UNKNOWN_COPY.to_string());
            continue;
        }
        let cm = match fs::symlink_metadata(&copy) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                ko.insert(it.copy.clone(), MSG_UNKNOWN_COPY.to_string());
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ko.insert(it.copy.clone(), MSG_UNKNOWN_COPY.to_string());
                continue;
            }
            Err(_) => {
                ko.insert(it.copy.clone(), MSG_LOCKED.to_string());
                continue;
            }
        };
        if target.is_dir() {
            ko.insert(
                it.copy.clone(),
                "un dossier porte le nom du fichier".to_string(),
            );
            continue;
        }
        let has = target.is_file();
        let h_copy = match index::hash_file(&copy) {
            Ok(h) => h,
            Err(_) => {
                ko.insert(it.copy.clone(), MSG_LOCKED.to_string());
                continue;
            }
        };
        let h_mine = if has {
            match index::hash_file(&target) {
                Ok(h) => h,
                Err(_) => {
                    ko.insert(it.copy.clone(), MSG_LOCKED.to_string());
                    continue;
                }
            }
        } else {
            BASE_ABSENT
        };
        plans.push(Plan {
            it: it.clone(),
            copy,
            target,
            h_copy,
            t_copy: util::system_millis(cm.modified().ok()),
            s_copy: cm.len() as i64,
            has,
            h_mine,
            prev: index.get(&it.path),
        });
    }
    if plans.is_empty() {
        return ko;
    }
    if mine {
        for p in &plans {
            // reference = la version que le pair possede : mon fichier partira avec cette base
            memo.put_mine(&p.it.path, p.h_mine, p.h_copy, p.h_copy);
            if p.has {
                index.put(&p.it.path, State::new(p.h_copy, p.t_copy, p.s_copy));
            } else {
                index.remove(&p.it.path);
            }
        }
        memo.save();
        index.save();
        let mut undone = false;
        for p in &plans {
            if fs::remove_file(&p.copy).is_err() {
                if fs::symlink_metadata(&p.copy).is_err() {
                    continue; // deja partie : choix applique
                }
                memo.drop_mine(&p.it.path);
                match p.prev {
                    Some(s) => index.put(&p.it.path, s),
                    None => index.remove(&p.it.path),
                }
                ko.insert(p.it.copy.clone(), MSG_LOCKED.to_string());
                undone = true;
            }
        }
        if undone {
            memo.save();
            index.save();
        }
    } else {
        for p in &plans {
            memo.put_mine(&p.it.path, p.h_copy, p.h_mine, p.h_mine);
        }
        memo.save();
        for p in &plans {
            before_replace(&p.it.path, p.h_copy);
            match util::move_atomic(&p.copy, &p.target) {
                Ok(()) => {
                    util::set_mtime(&p.target, p.t_copy);
                    index.put(&p.it.path, State::new(p.h_copy, p.t_copy, p.s_copy));
                }
                Err(_) => {
                    memo.drop_mine(&p.it.path);
                    let why = if p.copy.exists() {
                        MSG_LOCKED
                    } else {
                        MSG_UNKNOWN_COPY
                    };
                    ko.insert(p.it.copy.clone(), why.to_string());
                }
            }
        }
        index.save();
        memo.save();
    }
    ko
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_names() {
        assert!(is_copy("a/b.txt.conflict-peer-20240101-123456"));
        assert!(!is_copy("a/b.txt.conflict-peer-2024010-123456"));
        assert!(!is_copy(".conflict-peer-20240101-123456"));
        assert!(safe_rel("a/b"));
        assert!(!safe_rel("../a"));
        assert!(!safe_rel(".cotransfert/x"));
        assert!(!safe_rel("c:/x"));
    }

    #[test]
    fn memo_round_trip_java_format() {
        let dir = std::env::temp_dir().join(format!("cot-memo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut m = Memo::new(&dir);
        m.put_mine("a b.txt", 1, 2, 3);
        m.put_peer("c.txt", 4, -1);
        m.save();
        let text = fs::read_to_string(dir.join("resolutions.tsv")).unwrap();
        assert!(text.starts_with("M\t1\t2\t3\t"));
        assert!(text.contains("\t0\ta b.txt\n"));
        let mut n = Memo::new(&dir);
        n.load();
        assert_eq!(n.mine("a b.txt").unwrap().base, 3);
        assert_eq!(n.take_peer("c.txt").unwrap().discarded, -1);
        fs::remove_dir_all(&dir).ok();
    }
}
