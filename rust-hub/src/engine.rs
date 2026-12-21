//! Moteur de synchronisation full-duplex : portage complet de `cotransfert.SyncEngine`.
//!
//! Scan initial -> choix de conflit faits hors session et changements hors
//! session -> echange des manifestes -> reconciliation (dernier modifie gagne,
//! suppressions hors-ligne) -> surveillance live (anti-echo) -> application des
//! cadres entrants, conflits (keep-both par defaut, master-wins, newer-wins),
//! choix explicites croises (OP_RESOLVED / OP_RESOLVED_ACK), `.syncignore`
//! synchronise, fichiers en attente sur cible verrouillee, remontee d'etat
//! (OP_STATUS). Jamais de perte silencieuse.
//!
//! Plusieurs moteurs (un par client) peuvent tourner sur le meme dossier : chacun
//! a son etat (`state`), les ecritures passent par un verrou commun, et ce que
//! l'un ecrit est vu par la surveillance des autres, qui l'envoient a leur client.
//!
//! Le moteur ne parle qu'a une `Session` : lien direct ou canal par lots.

use crate::conflicts::{self, Item, Memo, Peer};
use crate::frame::{
    Header, BASE_ABSENT, BASE_UNKNOWN, MANIFEST_PATH, OP_DELETE, OP_FILE, OP_MANIFEST, OP_PING,
    OP_RESOLVED, OP_RESOLVED_ACK, OP_STATUS,
};
use crate::index::{self, Index, State};
use crate::relpath;
use crate::session::{self, Session};
use crate::state;
use crate::status;
use crate::syncignore::{self, SyncIgnore, IGNORE_REL, META};
use crate::util;
use crate::watcher::{self, Kind, Watcher};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// Politique de resolution des conflits (identique a `SyncEngine.ConflictPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    KeepBoth,
    MasterWins,
    NewerWins,
}

const SUPPRESS_TTL_MS: i64 = 10_000;
/// Sans surveillance du systeme : pause minimale entre deux parcours du dossier.
const POLL_MIN_MS: u64 = 5_000;

/// Fichiers vus au dernier parcours : rel -> (date, taille).
type Seen = HashMap<String, (i64, i64)>;

/// Version recue en attente : la cible etait tenue ouverte par une autre application.
struct Pending {
    m: Header,
    tmp: PathBuf,
    choice: Option<Peer>,
}

struct Gate {
    pending: HashMap<String, Pending>,
    stopped: bool,
}

/// Erreur d'application d'un fichier recu.
enum ApplyErr {
    /// Cible impossible a ecrire maintenant (verrou d'une autre application) : a reessayer.
    Busy(io::Error),
    Io(io::Error),
}

impl From<io::Error> for ApplyErr {
    fn from(e: io::Error) -> Self {
        ApplyErr::Io(e)
    }
}

pub struct Engine {
    dir: PathBuf,
    tmp_dir: PathBuf,
    conflicts_log: PathBuf,
    is_master: bool,
    policy: ConflictPolicy,
    root_name: String,
    role: String,
    session: Arc<dyn Session>,
    ignore: SyncIgnore,
    running: AtomicBool,
    gate: Mutex<Gate>,
    /// Ecritures dans le dossier, commun aux moteurs qui le partagent. Toujours
    /// pris APRES `gate`, jamais garde pendant un envoi.
    dir_lock: Arc<Mutex<()>>,
    /// Evenements recus avant l'envoi du manifeste (None : envoi direct).
    early: Mutex<Option<Vec<watcher::Event>>>,
    /// Le systeme a perdu des evenements : comparer le disque a l'index.
    rescan_asked: Arc<AtomicBool>,
    /// Le systeme refuse de surveiller (tout) le dossier : le parcourir regulierement.
    poll_asked: Arc<AtomicBool>,
    index: Mutex<Index>,
    memo: Mutex<Memo>,
    /// Etat local courant (rel -> etat), alimente par le scan puis les ecritures.
    local: Mutex<HashMap<String, State>>,
    /// Anti-echo : fichiers que NOUS venons d'ecrire (rel -> empreinte, date).
    suppress_upsert: Mutex<HashMap<String, (i64, i64)>>,
    /// Anti-echo : fichiers que NOUS venons de supprimer (rel -> date).
    suppress_delete: Mutex<HashMap<String, i64>>,
    reconciler: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    pub fn new(
        dir: &Path,
        is_master: bool,
        policy: ConflictPolicy,
        session: Arc<dyn Session>,
        root_name: &str,
        role: &str,
    ) -> Arc<Engine> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let state = state::state_dir(root_name, &dir);
        let dir_lock = state::dir_lock(&dir);
        Arc::new(Engine {
            tmp_dir: state.join("tmp"),
            conflicts_log: state.join("conflicts.log"),
            ignore: SyncIgnore::new(&dir),
            index: Mutex::new(Index::new(&state)),
            memo: Mutex::new(Memo::new(&state)),
            dir,
            is_master,
            policy,
            root_name: root_name.to_string(),
            role: role.to_string(),
            session,
            running: AtomicBool::new(true),
            gate: Mutex::new(Gate {
                pending: HashMap::new(),
                stopped: false,
            }),
            dir_lock,
            early: Mutex::new(Some(Vec::new())),
            rescan_asked: Arc::new(AtomicBool::new(false)),
            poll_asked: Arc::new(AtomicBool::new(false)),
            local: Mutex::new(HashMap::new()),
            suppress_upsert: Mutex::new(HashMap::new()),
            suppress_delete: Mutex::new(HashMap::new()),
            reconciler: Mutex::new(None),
        })
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    // =========================================================================
    //  Point d'entree (bloquant jusqu'a la fin de session)
    // =========================================================================

    pub fn run(self: &Arc<Self>) {
        let name = self.root_name.clone();
        status::set_path(&name, &self.dir.to_string_lossy());
        status::set_channel(&name, &self.session.channel());
        status::set_state(&name, status::State::Connecting);
        let mut watcher: Option<Watcher> = None;
        if let Err(e) = self.start(&mut watcher) {
            crate::log!("{}: moteur arrete ({e})", self.role);
        }
        self.running.store(false, Ordering::SeqCst);
        status::set_state(&name, status::State::Offline);
        drop(watcher);
        {
            let mut g = lock(&self.gate);
            let pend: Vec<String> = g.pending.keys().cloned().collect();
            for rel in pend {
                self.drop_pending(&mut g, &rel);
            }
        }
        self.session.close();
        if let Some(t) = lock(&self.reconciler).take() {
            let _ = t.join();
        }
        {
            let mut g = lock(&self.gate);
            g.stopped = true;
            lock(&self.index).save();
            lock(&self.memo).save();
        }
        conflicts::detach(&name, self);
    }

    fn start(self: &Arc<Self>, watcher: &mut Option<Watcher>) -> io::Result<()> {
        fs::create_dir_all(&self.tmp_dir)?;
        clean_tmp(&self.tmp_dir);
        let me = Arc::clone(self);
        conflicts::attach(&self.root_name, &self.dir, self, || {
            lock(&me.index).load();
            lock(&me.memo).load();
        });
        crate::log!(
            "{}: moteur de sync demarre sur {} (maitre={}, conflits={:?}, canal={})",
            self.role,
            self.dir.display(),
            self.is_master,
            self.policy,
            self.session.channel()
        );

        // 0) surveillance d'abord : ce qu'un autre client change pendant le scan ne
        //    doit pas etre manque ; ces evenements attendent l'envoi du manifeste
        let me = Arc::clone(self);
        let excl = Arc::clone(self);
        match Watcher::start(
            &self.dir,
            Arc::clone(&self.rescan_asked),
            Arc::clone(&self.poll_asked),
            move |rel| excl.excluded(rel),
            move |ev| me.on_local_event(ev),
        ) {
            Ok(w) => {
                crate::log!("{}: surveillance live active", self.role);
                *watcher = Some(w);
            }
            Err(e) => {
                crate::log!(
                    "{}: surveillance live indisponible ({e}) -> dossier parcouru regulierement",
                    self.role
                );
                self.poll_asked.store(true, Ordering::SeqCst);
            }
        }

        // 1) scan initial
        let scanned = self.scan_local();
        crate::log!("{}: scan initial = {} fichier(s)", self.role, scanned.len());
        let seen: Option<Seen> = self.poll_asked.load(Ordering::SeqCst).then(|| {
            scanned
                .iter()
                .map(|(rel, st)| (rel.clone(), (st.mtime, st.size)))
                .collect()
        });
        *lock(&self.local) = scanned;

        // 1bis) choix de conflit faits sans session, puis changements hors session
        self.flush_resolutions()?;
        self.push_offline_changes()?;

        // 2) recepteur : ce thread sera le SEUL lecteur du flux
        let me = Arc::clone(self);
        let receiver = thread::Builder::new()
            .name("cotp-receiver".into())
            .spawn(move || me.receiver_loop())?;

        // 3) notre manifeste
        self.send_manifest()?;

        // 4) changements survenus depuis le debut du scan, puis envoi live
        self.replay_early();
        status::recompute(&self.root_name, true);

        // 5) remontee d'etat vers le pair, fichiers en attente, sauvegardes periodiques
        let me = Arc::clone(self);
        thread::Builder::new()
            .name("cotp-status".into())
            .spawn(move || me.status_loop())?;
        let me = Arc::clone(self);
        thread::Builder::new()
            .name("cotp-poll".into())
            .spawn(move || me.poll_loop(seen))?;

        let _ = receiver.join();
        Ok(())
    }

    // =========================================================================
    //  Remontee d'etat (OP_STATUS) et taches periodiques
    // =========================================================================

    fn status_loop(&self) {
        let slow = !self.session.interactive();
        let mut last_payload = String::new();
        let mut last_sent: i64 = 0;
        let mut last_save = util::now_millis();
        while self.running() {
            self.retry_pending();
            if util::now_millis() - last_save > 15_000 {
                lock(&self.index).save_if_dirty();
                lock(&self.memo).save();
                last_save = util::now_millis();
            }
            if self.rescan_asked.swap(false, Ordering::SeqCst) {
                self.rescan();
            }
            status::recompute(&self.root_name, true);
            let payload = status::status_payload(&self.root_name);
            let age = util::now_millis() - last_sent;
            let due = !slow || (payload != last_payload && age >= 10_000) || age >= 300_000;
            if due {
                last_payload = payload.clone();
                last_sent = util::now_millis();
                let b = payload.into_bytes();
                let h = Header {
                    op: OP_STATUS,
                    rel_path: self.root_name.clone(),
                    size: b.len() as i64,
                    mod_time: 0,
                    hash: 0,
                    base: BASE_UNKNOWN,
                };
                if self.session.send(&h, &mut &b[..]).is_err() {
                    return; // flux coupe
                }
            }
            util::sleep_ms(1500);
        }
    }

    // =========================================================================
    //  Exclusions
    // =========================================================================

    pub fn excluded(&self, rel: &str) -> bool {
        self.ignore.ignored(rel)
    }

    // =========================================================================
    //  Scan
    // =========================================================================

    fn scan_local(&self) -> HashMap<String, State> {
        let mut out = HashMap::new();
        self.walk(&self.dir, &mut |rel, path, mtime, size| {
            match index::hash_file(path) {
                Ok(hash) => {
                    out.insert(rel, State::new(hash, mtime, size));
                }
                Err(e) => crate::log!("scan: {rel} illisible ({e})"),
            }
        });
        out
    }

    /// Parcourt les fichiers non exclus (rel, chemin, date, taille). Faux si un
    /// dossier n'a pas pu etre lu : une absence ne prouve alors rien.
    fn walk(&self, cur: &Path, visit: &mut dyn FnMut(String, &Path, i64, i64)) -> bool {
        let Ok(entries) = fs::read_dir(cur) else {
            return false;
        };
        let mut complete = true;
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                complete = false;
                continue;
            };
            let rel = self.rel(&path);
            if ft.is_dir() {
                // on descend dans .cotransfert pour y trouver .syncignore ; pas dans les dossiers exclus
                if rel == META || !self.excluded(&rel) {
                    complete &= self.walk(&path, visit);
                }
            } else if ft.is_file() {
                if self.excluded(&rel) {
                    continue;
                }
                // date lue AVANT le contenu : une ecriture entre les deux se verra au parcours suivant
                let md = entry.metadata().ok();
                let mtime = util::system_millis(md.as_ref().and_then(|m| m.modified().ok()));
                let size = md.map(|m| m.len() as i64).unwrap_or(0);
                visit(rel, &path, mtime, size);
            }
        }
        complete
    }

    fn rel(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.dir)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }

    /// Chemin local d'un chemin relatif ; None s'il tente de sortir de la racine.
    fn target(&self, rel: &str) -> Option<PathBuf> {
        relpath::resolve_under(&self.dir, rel).ok()
    }

    // =========================================================================
    //  Changements hors session (avant l'echange des manifestes)
    // =========================================================================

    /// Suppressions envoyees AVANT notre manifeste (sinon le pair, voyant le
    /// fichier absent, le repousse) ; fichiers modifies seulement en asynchrone.
    /// Garde-fous : rien si l'index est vide ; aucune suppression si le dossier
    /// local est vide alors que l'index ne l'est pas (dossier demonte ?).
    fn push_offline_changes(&self) -> io::Result<()> {
        if lock(&self.index).is_empty() {
            return Ok(());
        }
        let async_mode = !self.session.interactive();
        let (mut files, mut deletes) = (0, 0);
        let local_empty = lock(&self.local).is_empty();
        if local_empty {
            crate::log!(
                "[ATTENTION] {} est vide alors que l'index connait des fichiers : suppressions NON propagees",
                self.dir.display()
            );
        } else {
            let entries: Vec<(String, State)> = lock(&self.index)
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let mut gone = Vec::new();
            for (rel, st) in entries {
                if lock(&self.local).contains_key(&rel) {
                    continue;
                }
                if self.excluded(&rel) {
                    gone.push(rel); // nouvellement ignore : on arrete de suivre, sans supprimer chez le pair
                    continue;
                }
                if self.dir.join(&rel).exists() {
                    continue; // present mais illisible au scan (verrouille)
                }
                self.send_delete(&rel, st.hash)?;
                gone.push(rel);
                deletes += 1;
            }
            let mut idx = lock(&self.index);
            for rel in gone {
                idx.remove(&rel);
            }
        }
        if async_mode {
            let local: Vec<(String, State)> = lock(&self.local)
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            for (rel, st) in local {
                let r = lock(&self.index).get(&rel);
                if r.map(|r| r.hash == st.hash).unwrap_or(false) {
                    continue;
                }
                self.send_counted(&rel, None)?;
                files += 1;
            }
        }
        if files > 0 || deletes > 0 {
            lock(&self.index).save();
            crate::log!(
                "changements hors session: {files} fichier(s), {deletes} suppression(s) envoye(s)"
            );
        }
        Ok(())
    }

    // =========================================================================
    //  Manifeste
    // =========================================================================

    fn send_manifest(&self) -> io::Result<()> {
        let (payload, n) = {
            let l = lock(&self.local);
            let mut s = String::new();
            for (rel, st) in l.iter() {
                s.push_str(&format!(
                    "{}\t{}\t{}\t{}\n",
                    st.hash, st.mtime, st.size, rel
                ));
            }
            (s.into_bytes(), l.len())
        };
        let h = Header {
            op: OP_FILE,
            rel_path: MANIFEST_PATH.to_string(),
            size: payload.len() as i64,
            mod_time: 0,
            hash: 0,
            base: BASE_UNKNOWN,
        };
        self.session.send(&h, &mut &payload[..])?;
        crate::log!("manifeste envoye ({n} entrees, {} octets)", payload.len());
        Ok(())
    }

    fn handle_manifest(self: &Arc<Self>, payload: &[u8]) {
        let peer = parse_manifest(payload);
        crate::log!(
            "manifeste du pair recu ({} entrees), reconciliation...",
            peer.len()
        );
        let async_mode = !self.session.interactive();
        // index lu AVANT l'etat local : un envoi live ecrit dans l'ordre inverse
        let known: HashMap<String, i64> = lock(&self.index)
            .iter()
            .map(|(k, v)| (k.clone(), v.hash))
            .collect();
        let local: HashMap<String, State> = lock(&self.local).clone();

        // Meme contenu des deux cotes : c'est la reference commune, meme si rien n'a
        // ete transfere (dossier copie a la main, index perdu ou en retard). Sans
        // elle, la premiere modification passerait pour une divergence.
        {
            let mut idx = lock(&self.index);
            for (rel, mine) in &local {
                if peer.get(rel).map(|t| t.hash) != Some(mine.hash) {
                    continue;
                }
                let before = known.get(rel).copied();
                // un envoi live a pu avancer l'index entre-temps : il a raison
                if before != Some(mine.hash) && idx.get(rel).map(|s| s.hash) == before {
                    idx.put(rel, *mine);
                }
            }
        }

        // fichiers que le PAIR va nous pousser (compteur "restants")
        let mut incoming: i64 = 0;
        for (rel, their) in &peer {
            if self.excluded(rel) {
                continue;
            }
            match local.get(rel) {
                None => incoming += 1,
                Some(mine) if mine.hash == their.hash => {}
                Some(mine) => {
                    if their.mtime > mine.mtime
                        || (their.mtime == mine.mtime && their.hash > mine.hash)
                    {
                        incoming += 1;
                    }
                }
            }
        }

        // a) nos fichiers a pousser ; base = l'etat EXACT du pair lu dans son manifeste
        let undecided = conflicts::pending_paths(&self.root_name);
        let template = syncignore::template_hash();
        let mut to_push: Vec<(String, i64)> = Vec::new();
        for (rel, mine) in &local {
            if undecided.contains(rel) {
                continue;
            }
            let their = peer.get(rel);
            let mut push = match their {
                None => true,
                Some(t) if t.hash == mine.hash => false,
                Some(t) if mine.mtime > t.mtime => true,
                Some(t) if mine.mtime == t.mtime => mine.hash > t.hash,
                Some(_) => false,
            };
            // asynchrone : ce que l'index dit deja envoye arrivera (flux fiable)
            if push && async_mode && their.is_some() {
                if let Some(r) = lock(&self.index).get(rel) {
                    if r.hash == mine.hash {
                        push = false;
                    }
                }
            }
            // .syncignore : le modele ne l'emporte jamais sur des regles ecrites
            if rel == IGNORE_REL {
                if let Some(t) = their {
                    if t.hash != mine.hash {
                        if mine.hash == template {
                            push = false;
                        } else if t.hash == template {
                            push = true;
                        }
                    }
                }
            }
            if push {
                to_push.push((rel.clone(), their.map(|t| t.hash).unwrap_or(BASE_ABSENT)));
            }
        }
        if async_mode {
            incoming = 0;
        }
        status::set_remaining(&self.root_name, to_push.len() as i64 + incoming);
        status::recompute(&self.root_name, true);

        // b) suppressions hors-ligne
        let mut to_delete: Vec<(String, i64)> = Vec::new();
        {
            let mut idx = lock(&self.index);
            for rel in idx.keys() {
                if local.contains_key(&rel) {
                    continue;
                }
                if self.excluded(&rel) {
                    idx.remove(&rel);
                    continue;
                }
                let Some(their) = peer.get(&rel) else {
                    continue;
                };
                let ref_hash = idx.get(&rel).map(|s| s.hash).unwrap_or(BASE_ABSENT);
                if their.hash == ref_hash {
                    to_delete.push((rel, their.hash));
                } else {
                    crate::log!(
                        "[CONFLIT] {rel} supprime ici mais modifie chez le pair -> conserve"
                    );
                }
            }
        }

        // envois depuis un AUTRE thread : le recepteur doit continuer de lire
        let me = Arc::clone(self);
        let previous = lock(&self.reconciler).take();
        let expected = incoming;
        let t = thread::Builder::new()
            .name("cotp-reconcile".into())
            .spawn(move || {
                if let Some(p) = previous {
                    let _ = p.join();
                }
                me.push_reconciled(to_push, to_delete, expected);
            });
        if let Ok(t) = t {
            *lock(&self.reconciler) = Some(t);
        }
    }

    fn push_reconciled(
        &self,
        to_push: Vec<(String, i64)>,
        to_delete: Vec<(String, i64)>,
        incoming: i64,
    ) {
        let (mut pushed, mut deleted) = (0, 0);
        for (rel, base) in &to_push {
            if !self.running() {
                return;
            }
            match self.send_local_file(rel, *base) {
                Ok(true) => pushed += 1,
                Ok(false) => status::dec_remaining(&self.root_name),
                Err(e) => {
                    if self.running() {
                        crate::log!("reconciliation interrompue apres {pushed} envoi(s) ({e})");
                    }
                    return;
                }
            }
        }
        for (rel, base) in &to_delete {
            if !self.running() {
                return;
            }
            if lock(&self.local).contains_key(rel) || self.dir.join(rel).exists() {
                continue; // reapparu ou recu entre-temps
            }
            if self.send_delete(rel, *base).is_err() {
                return;
            }
            lock(&self.index).remove(rel);
            deleted += 1;
        }
        lock(&self.index).save();
        crate::log!("reconciliation: {pushed} pousse(s), {deleted} suppression(s)");
        status::log(
            &self.root_name,
            &format!("reconcilie: {pushed} envoye(s), {incoming} a recevoir"),
        );
    }

    // =========================================================================
    //  Envoi live (watcher)
    // =========================================================================

    fn purge_suppress(&self) {
        let now = util::now_millis();
        lock(&self.suppress_upsert).retain(|_, v| now - v.1 <= SUPPRESS_TTL_MS);
        lock(&self.suppress_delete).retain(|_, v| now - *v <= SUPPRESS_TTL_MS);
    }

    fn on_local_event(&self, ev: watcher::Event) {
        {
            let mut early = lock(&self.early);
            if let Some(q) = early.as_mut() {
                q.push(ev);
                return;
            }
        }
        self.live_event(ev);
    }

    /// Traite les evenements retenus, sauf ce que le manifeste annonce deja.
    fn replay_early(&self) {
        let mut early = lock(&self.early); // les evenements suivants attendent leur tour
        for ev in early.take().unwrap_or_default() {
            let announced = lock(&self.local).get(&ev.rel).map(|s| s.hash);
            if ev.kind == Kind::Upsert
                && announced.is_some()
                && index::hash_file(&ev.abs).ok() == announced
            {
                continue;
            }
            self.live_event(ev);
        }
    }

    fn live_event(&self, ev: watcher::Event) {
        if !self.running() || self.excluded(&ev.rel) {
            return;
        }
        if let Err(e) = self.local_event(&ev) {
            crate::log!("envoi live {}: {e}", ev.rel);
        }
    }

    fn local_event(&self, ev: &watcher::Event) -> io::Result<()> {
        self.purge_suppress();
        if ev.kind == Kind::Delete {
            if lock(&self.suppress_delete).remove(&ev.rel).is_some() {
                return Ok(()); // notre propre suppression
            }
            let known = lock(&self.index).get(&ev.rel);
            if let Some(k) = known {
                if ev.abs.exists() {
                    return Ok(()); // recree entre-temps : l'evenement de creation suivra
                }
                self.send_delete(&ev.rel, k.hash)?;
                lock(&self.index).remove(&ev.rel);
                lock(&self.local).remove(&ev.rel);
                lock(&self.index).save();
            } else if !ev.abs.exists() {
                // dossier supprime d'un coup : tout ce que l'index connait dessous
                let prefix = format!("{}/", ev.rel);
                let keys = lock(&self.index).keys();
                let mut sent = false;
                for rel in keys {
                    if !rel.starts_with(&prefix)
                        || self.excluded(&rel)
                        || self.dir.join(&rel).exists()
                    {
                        continue;
                    }
                    if lock(&self.suppress_delete).remove(&rel).is_some() {
                        continue;
                    }
                    let Some(st) = lock(&self.index).get(&rel) else {
                        continue;
                    };
                    self.send_delete(&rel, st.hash)?;
                    lock(&self.index).remove(&rel);
                    lock(&self.local).remove(&rel);
                    sent = true;
                }
                if sent {
                    lock(&self.index).save();
                }
            }
            return Ok(());
        }
        // UPSERT
        if !ev.abs.is_file() {
            return Ok(());
        }
        let hash = index::hash_file(&ev.abs)?;
        // le fichier existe : une suppression que nous avions faite est depassee
        lock(&self.suppress_delete).remove(&ev.rel);
        // retire dans tous les cas : un autre contenu signifie que quelqu'un a ecrit depuis
        let own = lock(&self.suppress_upsert).remove(&ev.rel);
        if own.map(|s| s.0 == hash).unwrap_or(false) {
            return Ok(()); // notre propre ecriture
        }
        if ev.rel == IGNORE_REL {
            self.ignore.reload(); // regles modifiees ici ou par un autre client : appliquees tout de suite
            crate::log!("syncignore modifie sur ce poste, regles rechargees");
        }
        if lock(&self.index)
            .get(&ev.rel)
            .map(|r| r.hash == hash)
            .unwrap_or(false)
        {
            return Ok(()); // aucun vrai changement
        }
        self.send_counted(&ev.rel, None)
    }

    // =========================================================================
    //  Rescan de securite (evenements perdus par le systeme)
    // =========================================================================

    /// Compare le disque a l'index et emet ce qui a change.
    fn rescan(&self) {
        crate::log!(
            "{}: rescan apres perte d'evenements de surveillance",
            self.role
        );
        let now = self.scan_local();
        let mut changed = 0;
        for (rel, st) in &now {
            let same = lock(&self.index)
                .get(rel)
                .map(|r| r.hash == st.hash)
                .unwrap_or(false);
            if !same && self.send_counted(rel, None).is_ok() {
                changed += 1;
            }
        }
        if !now.is_empty() {
            for rel in lock(&self.index).keys() {
                if !now.contains_key(&rel) && !self.excluded(&rel) && !self.dir.join(&rel).exists()
                {
                    let base = lock(&self.index)
                        .get(&rel)
                        .map(|s| s.hash)
                        .unwrap_or(BASE_ABSENT);
                    if self.send_delete(&rel, base).is_ok() {
                        lock(&self.index).remove(&rel);
                        lock(&self.local).remove(&rel);
                        changed += 1;
                    }
                }
            }
        }
        if changed > 0 {
            lock(&self.index).save();
            crate::log!("{}: rescan : {changed} changement(s) envoye(s)", self.role);
        }
    }

    // =========================================================================
    //  Parcours regulier (le systeme refuse la surveillance)
    // =========================================================================

    /// Remplace la surveillance quand le systeme la refuse (limite inotify, que
    /// seul un administrateur peut relever) : sans elle, rien ne passerait d'un
    /// client a l'autre avant une reconnexion. Dates et tailles seulement ; un
    /// changement suit ensuite le chemin d'un evenement ordinaire.
    fn poll_loop(&self, mut seen: Option<Seen>) {
        let mut pause = POLL_MIN_MS;
        while self.running() {
            let until = util::now_millis() + pause as i64;
            while self.running() && util::now_millis() < until {
                util::sleep_ms(500);
            }
            if !self.running() || !self.poll_asked.load(Ordering::SeqCst) {
                continue;
            }
            let t0 = util::now_millis();
            match seen.as_mut() {
                Some(s) => self.poll(s),
                None => {
                    // surveillance perdue en cours de session : etat lu avant la comparaison complete
                    seen = Some(self.look().0);
                    self.rescan();
                }
            }
            // jamais plus d'un sixieme du temps a parcourir le disque
            pause = POLL_MIN_MS.max(5 * (util::now_millis() - t0).max(0) as u64);
        }
    }

    fn look(&self) -> (Seen, bool) {
        let mut now = Seen::new();
        let complete = self.walk(&self.dir, &mut |rel, _, mtime, size| {
            now.insert(rel, (mtime, size));
        });
        (now, complete)
    }

    fn poll(&self, seen: &mut Seen) {
        let (mut now, complete) = self.look();
        let event = |rel: &str, kind| {
            self.live_event(watcher::Event {
                kind,
                rel: rel.to_string(),
                abs: self.dir.join(rel),
            })
        };
        for (rel, st) in &now {
            if seen.get(rel) != Some(st) {
                event(rel, Kind::Upsert);
            }
        }
        // dossier illisible ou soudain vide (demonte ?) : aucune suppression a en deduire
        let sure = complete && !now.is_empty();
        for (rel, st) in seen.iter() {
            if now.contains_key(rel) {
                continue;
            }
            if sure {
                event(rel, Kind::Delete);
            } else {
                now.insert(rel.clone(), *st);
            }
        }
        *seen = now;
    }

    // =========================================================================
    //  Envois
    // =========================================================================

    /// Envoi d'un fichier qui n'etait pas compte dans "restants".
    fn send_counted(&self, rel: &str, base: Option<i64>) -> io::Result<()> {
        status::add_remaining(&self.root_name, 1);
        let base = base.unwrap_or_else(|| {
            lock(&self.index)
                .get(rel)
                .map(|r| r.hash)
                .unwrap_or(BASE_ABSENT)
        });
        match self.send_local_file(rel, base) {
            Ok(true) => Ok(()),
            Ok(false) => {
                status::dec_remaining(&self.root_name);
                Ok(())
            }
            Err(e) => {
                status::dec_remaining(&self.root_name);
                Err(e)
            }
        }
    }

    /// Rend vrai si le fichier a ete envoye, faux s'il n'existe plus.
    fn send_local_file(&self, rel: &str, base: i64) -> io::Result<bool> {
        let abs = self.dir.join(rel);
        if !abs.is_file() {
            return Ok(false);
        }
        // un seul descripteur pour l'empreinte ET l'envoi : si un autre client
        // remplace le fichier entre-temps, on envoie l'ancien contenu en entier
        let mut f = match File::open(&abs) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let meta = f.metadata()?;
        let size = meta.len() as i64;
        let mtime = util::system_millis(meta.modified().ok());
        // empreinte bornee a la taille reellement envoyee (journal qui grossit)
        let hash = index::hash_reader(&mut f, size)?;
        f.rewind()?;
        let own = lock(&self.memo).mine(rel);
        let choice = own.as_ref().map(|o| o.kept == hash).unwrap_or(false);
        if own.is_some() && !choice {
            lock(&self.memo).drop_mine(rel);
        }
        if let (true, Some(o)) = (choice, own.as_ref()) {
            self.send_mark(OP_RESOLVED, rel, hash, o.discarded)?;
        }
        let h = Header {
            op: OP_FILE,
            rel_path: rel.to_string(),
            size,
            mod_time: mtime,
            hash,
            base,
        };
        self.session.send(&h, &mut f)?;
        if choice {
            lock(&self.memo).sent(rel);
        }
        let st = State::new(hash, mtime, size);
        lock(&self.local).insert(rel.to_string(), st); // avant l'index (voir handle_manifest)
        lock(&self.index).put(rel, st);
        status::dec_remaining(&self.root_name);
        Ok(true)
    }

    fn send_mark(&self, op: u8, rel: &str, hash: i64, base: i64) -> io::Result<()> {
        let h = Header {
            op,
            rel_path: rel.to_string(),
            size: 0,
            mod_time: 0,
            hash,
            base,
        };
        session::send_control(&*self.session, &h)
    }

    fn send_delete(&self, rel: &str, base: i64) -> io::Result<()> {
        let h = Header {
            op: OP_DELETE,
            rel_path: rel.to_string(),
            size: 0,
            mod_time: util::now_millis(),
            hash: 0,
            base,
        };
        session::send_control(&*self.session, &h)
    }

    // =========================================================================
    //  Resolution d'un conflit (API locale)
    // =========================================================================

    /// Applique le choix de l'utilisateur puis l'envoie au pair. None = moteur arrete.
    pub fn resolve(&self, items: &[Item], mine: bool) -> Option<BTreeMap<String, String>> {
        let ko = {
            let g = lock(&self.gate);
            if g.stopped {
                return None;
            }
            let _w = lock(&self.dir_lock);
            let mut idx = lock(&self.index);
            let mut memo = lock(&self.memo);
            let sup = &self.suppress_upsert;
            conflicts::choose(
                &self.dir,
                &mut idx,
                &mut memo,
                items,
                mine,
                &mut |rel, hash| {
                    lock(sup).insert(rel.to_string(), (hash, util::now_millis()));
                },
            )
        };
        let mut done = 0;
        let mut cut = false;
        for it in items {
            if ko.contains_key(&it.copy) {
                continue;
            }
            done += 1;
            crate::log!(
                "[CONFLIT] {} : resolu, {} (copie {})",
                it.path,
                if mine {
                    "ma version est gardee"
                } else {
                    "la version de l'autre poste est gardee"
                },
                it.copy
            );
            if cut {
                continue;
            }
            if let Err(e) = self.announce(&it.path) {
                cut = true;
                crate::log!("conflits: envoi du choix differe a la prochaine session ({e})");
            }
        }
        if done > 0 {
            status::log(&self.root_name, &format!("{done} conflit(s) resolu(s)"));
        }
        lock(&self.memo).save();
        Some(ko)
    }

    /// Envoie au pair le choix note pour ce fichier : marque + fichier, ou marque + suppression.
    fn announce(&self, rel: &str) -> io::Result<()> {
        let Some(own) = lock(&self.memo).mine(rel) else {
            return Ok(());
        };
        let abs = self.dir.join(rel);
        if own.kept == BASE_ABSENT {
            if abs.exists() {
                lock(&self.memo).drop_mine(rel);
                return Ok(());
            }
            self.send_mark(OP_RESOLVED, rel, BASE_ABSENT, own.discarded)?;
            self.send_delete(rel, own.base)?;
            lock(&self.memo).sent(rel);
            lock(&self.index).remove(rel);
            lock(&self.local).remove(rel);
            return Ok(());
        }
        if !abs.is_file() {
            lock(&self.memo).drop_mine(rel);
            return Ok(());
        }
        self.send_counted(rel, Some(own.base))
    }

    /// Debut de session : envoie les choix faits sans session, ou jamais partis.
    fn flush_resolutions(&self) -> io::Result<()> {
        let mut n = 0;
        let paths = lock(&self.memo).mine_paths();
        for rel in paths {
            let Some(own) = lock(&self.memo).mine(&rel) else {
                continue;
            };
            if own.sent {
                continue;
            }
            let here = lock(&self.local).get(&rel).copied();
            let still = if own.kept == BASE_ABSENT {
                !self.dir.join(&rel).exists()
            } else {
                here.map(|h| h.hash == own.kept).unwrap_or(false)
            };
            if !still || self.excluded(&rel) {
                lock(&self.memo).drop_mine(&rel);
                continue;
            }
            self.announce(&rel)?;
            n += 1;
        }
        lock(&self.memo).save();
        if n > 0 {
            lock(&self.index).save();
            crate::log!("conflits: {n} choix fait(s) hors session envoye(s) au pair");
        }
        Ok(())
    }

    /// Retire les copies en attente devenues sans objet (contenu identique, ou
    /// version que l'utilisateur vient d'ecarter sur l'autre poste).
    fn drop_settled_copies(&self, rel: &str, file_hash: i64, discarded_by_peer: Option<i64>) {
        for c in conflicts::copies_of(&self.root_name, rel) {
            let p = self.dir.join(&c);
            if !p.is_file() {
                continue;
            }
            let Ok(h) = index::hash_file(&p) else {
                continue;
            };
            let same = h == file_hash;
            if !same && discarded_by_peer != Some(h) {
                continue;
            }
            match fs::remove_file(&p) {
                Ok(()) => {
                    crate::log!(
                        "[CONFLIT] {rel} : regle depuis l'autre poste, copie {c} retiree ({})",
                        if same {
                            "contenu identique au fichier"
                        } else {
                            "version ecartee par l'utilisateur sur l'autre poste"
                        }
                    );
                    self.append_conflict_log(&format!(
                        "{}\t{rel}\t(regle depuis l'autre poste, copie retiree) {c}",
                        util::stamp(util::now_millis() / 1000)
                    ));
                }
                Err(e) => crate::log!("conflits: copie {c} non retiree ({e})"),
            }
        }
    }

    fn already_kept(&self, rel: &str, hash: i64) -> bool {
        conflicts::copies_of(&self.root_name, rel).iter().any(|c| {
            let p = self.dir.join(c);
            p.is_file() && index::hash_file(&p).map(|h| h == hash).unwrap_or(false)
        })
    }

    // =========================================================================
    //  Recepteur
    // =========================================================================

    fn receiver_loop(self: Arc<Self>) {
        if let Err(e) = self.receive() {
            if self.running() {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    crate::log!("{}: flux termine (fin de session)", self.role);
                } else {
                    crate::log!("{}: flux termine ({e})", self.role);
                }
            }
        }
        self.running.store(false, Ordering::SeqCst);
    }

    fn receive(self: &Arc<Self>) -> io::Result<()> {
        while self.running() {
            let m = self.session.recv_header()?;
            match m.op {
                OP_FILE if m.rel_path == MANIFEST_PATH => {
                    let mut buf = Vec::new();
                    self.session.copy_content(&m, Some(&mut buf))?;
                    self.handle_manifest(&buf);
                }
                OP_MANIFEST => {
                    let mut buf = Vec::new();
                    self.session.copy_content(&m, Some(&mut buf))?;
                    self.handle_manifest(&buf);
                }
                OP_FILE => self.handle_incoming_file(&m)?,
                OP_DELETE => {
                    self.session.copy_content(&m, None)?;
                    self.handle_incoming_delete(&m);
                }
                OP_STATUS => {
                    let mut buf = Vec::new();
                    self.session.copy_content(&m, Some(&mut buf))?;
                    status::peer_report(
                        &String::from_utf8_lossy(&buf),
                        &m.rel_path,
                        &self.session.channel(),
                    );
                }
                OP_RESOLVED => {
                    self.session.copy_content(&m, None)?;
                    let mut memo = lock(&self.memo);
                    memo.put_peer(&m.rel_path, m.hash, m.base);
                    memo.save();
                }
                OP_RESOLVED_ACK => {
                    self.session.copy_content(&m, None)?;
                    lock(&self.memo).ack(&m.rel_path, m.hash);
                }
                OP_PING => self.session.copy_content(&m, None)?,
                _ => self.session.copy_content(&m, None)?, // op inconnue : on draine
            }
        }
        Ok(())
    }

    // =========================================================================
    //  Application d'un fichier entrant + conflits
    // =========================================================================

    fn handle_incoming_file(&self, m: &Header) -> io::Result<()> {
        let rel = m.rel_path.clone();
        // toujours consommer le contenu dans un fichier temporaire
        let tmp = self.tmp_dir.join(format!(
            "{}-{:016x}",
            util::now_millis(),
            util::random_u64()
        ));
        {
            let mut out = File::create(&tmp)?;
            if let Err(e) = self
                .session
                .copy_content(m, Some(&mut out))
                .and_then(|_| out.flush())
            {
                drop(out);
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
        util::set_mtime(&tmp, m.mod_time);
        status::dec_remaining(&self.root_name);

        if self.excluded(&rel) {
            let _ = fs::remove_file(&tmp);
            return Ok(());
        }
        let Some(target) = self.target(&rel) else {
            let _ = fs::remove_file(&tmp);
            crate::log!("{}: cadre refuse (chemin invalide) : {rel:?}", self.role);
            return Ok(());
        };

        let mut repush: Option<(String, i64)> = None;
        {
            let mut g = lock(&self.gate);
            self.drop_pending(&mut g, &rel);
            let mark = lock(&self.memo).take_peer(&rel);
            let choice = mark.filter(|p| p.kept == m.hash);
            let applied = {
                let _w = lock(&self.dir_lock);
                self.apply_incoming(m, &tmp, &target, &rel, choice, &mut repush)
            };
            match applied {
                Ok(()) => {
                    if choice.is_some() {
                        self.send_mark(OP_RESOLVED_ACK, &rel, m.hash, 0)?;
                    }
                }
                Err(ApplyErr::Busy(e)) => {
                    g.pending.insert(
                        rel.clone(),
                        Pending {
                            m: m.clone(),
                            tmp: tmp.clone(),
                            choice,
                        },
                    );
                    crate::log!("{}: {rel} occupe, mise a jour en attente ({e})", self.role);
                    status::log(
                        &self.root_name,
                        &format!("en attente (fichier occupe): {rel}"),
                    );
                }
                Err(ApplyErr::Io(e)) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
            }
        }
        if let Some((r, base)) = repush {
            self.send_local_file(&r, base)?;
            lock(&self.index).save();
        }
        Ok(())
    }

    fn drop_pending(&self, g: &mut Gate, rel: &str) {
        if let Some(p) = g.pending.remove(rel) {
            let _ = fs::remove_file(&p.tmp);
        }
    }

    /// Repose les fichiers en attente dont la cible s'est liberee.
    fn retry_pending(&self) {
        let keys: Vec<String> = lock(&self.gate).pending.keys().cloned().collect();
        for rel in keys {
            let mut repush = None;
            {
                let mut g = lock(&self.gate);
                let Some(p) = g.pending.get(&rel) else {
                    continue;
                };
                let (m, tmp, choice) = (p.m.clone(), p.tmp.clone(), p.choice);
                let Some(target) = self.target(&rel) else {
                    self.drop_pending(&mut g, &rel);
                    continue;
                };
                let applied = {
                    let _w = lock(&self.dir_lock);
                    self.apply_incoming(&m, &tmp, &target, &rel, choice, &mut repush)
                };
                match applied {
                    Ok(()) => {
                        g.pending.remove(&rel);
                        if choice.is_some() {
                            let _ = self.send_mark(OP_RESOLVED_ACK, &rel, m.hash, 0);
                        }
                        crate::log!("{}: {rel} enfin applique (fichier libere)", self.role);
                        status::log(
                            &self.root_name,
                            &format!("applique apres liberation: {rel}"),
                        );
                    }
                    Err(ApplyErr::Busy(_)) => {}
                    Err(ApplyErr::Io(e)) => {
                        crate::log!("{}: {rel} toujours non applique ({e})", self.role)
                    }
                }
            }
            if let Some((r, base)) = repush {
                let _ = self.send_local_file(&r, base);
            }
        }
    }

    /// Decide du sort d'un fichier recu (deja ecrit dans tmp). Sous le verrou gate
    /// et le verrou du dossier. Un renvoi de notre version (maitre, plus recent, .syncignore) est rendu dans `repush`.
    fn apply_incoming(
        &self,
        m: &Header,
        tmp: &Path,
        target: &Path,
        rel: &str,
        choice: Option<Peer>,
        repush: &mut Option<(String, i64)>,
    ) -> Result<(), ApplyErr> {
        let local_hash = if target.is_file() {
            Some(index::hash_file(target)?)
        } else {
            None
        };

        // cas convergent / echo
        if local_hash == Some(m.hash) {
            let _ = fs::remove_file(tmp);
            lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
            lock(&self.memo).drop_mine(rel);
            self.drop_settled_copies(rel, m.hash, choice.map(|c| c.discarded));
            return Ok(());
        }

        if self.policy == ConflictPolicy::KeepBoth && rel != IGNORE_REL {
            if let Some(lh) = local_hash {
                // le pair renvoie la version ecartee ici par un choix pas encore acquitte
                let own = lock(&self.memo).mine(rel);
                if own.map(|o| o.discarded == m.hash).unwrap_or(false) {
                    lock(&self.memo).drop_mine(rel);
                    crate::log!(
                        "[CONFLIT] {rel} : l'autre poste renvoie la version ecartee ici -> conservee a cote, a trancher de nouveau"
                    );
                    self.keep_both(tmp, target, rel, m)?;
                    lock(&self.index).save();
                    return Ok(());
                }
                // choix explicite du pair et notre fichier est la version qu'il ecarte
                if let Some(c) = choice {
                    if lh == m.base || lh == c.discarded {
                        crate::log!("[CONFLIT] {rel} : choix fait sur l'autre poste, applique ici");
                        self.apply_tmp(tmp, target, rel, m.hash)?;
                        lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
                        lock(&self.memo).drop_mine(rel);
                        self.drop_settled_copies(rel, m.hash, Some(c.discarded));
                        lock(&self.index).save();
                        return Ok(());
                    }
                }
                // une decision est en attente ici pour ce fichier : rien ne l'ecrase
                if !conflicts::copies_of(&self.root_name, rel).is_empty() {
                    if self.already_kept(rel, m.hash) {
                        let _ = fs::remove_file(tmp);
                        return Ok(());
                    }
                    let older = conflicts::copies_of(&self.root_name, rel);
                    self.keep_both(tmp, target, rel, m)?;
                    self.drop_outdated_copies(rel, m.base, &older);
                    lock(&self.index).save();
                    return Ok(());
                }
            }
        }
        lock(&self.memo).drop_mine(rel);

        // .syncignore : le modele ne remplace jamais des regles ecrites
        if rel == IGNORE_REL {
            if let Some(lh) = local_hash {
                let template = syncignore::template_hash();
                if lh == template {
                    self.apply_tmp(tmp, target, rel, m.hash)?;
                    lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
                    lock(&self.index).save();
                    return Ok(());
                }
                if m.hash == template {
                    let _ = fs::remove_file(tmp);
                    crate::log!("syncignore: le pair n'a que le modele par defaut -> nos regles sont conservees et renvoyees");
                    *repush = Some((rel.to_string(), m.hash));
                    return Ok(());
                }
            }
        }

        // ecraser sans conflit : local intact depuis la derniere synchro ET base connue
        let ref_state = lock(&self.index).get(rel);
        let base_ok = m.base == BASE_UNKNOWN || local_hash == Some(m.base);
        let local_untouched = local_hash.is_none()
            || (ref_state
                .map(|r| Some(r.hash) == local_hash)
                .unwrap_or(false)
                && base_ok);

        if local_untouched {
            self.apply_tmp(tmp, target, rel, m.hash)?;
            lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
            self.drop_settled_copies(rel, m.hash, choice.map(|c| c.discarded));
            return Ok(());
        }

        // .syncignore : jamais de copie de conflit, le maitre tranche
        if rel == IGNORE_REL {
            if self.is_master {
                let _ = fs::remove_file(tmp);
                *repush = Some((rel.to_string(), m.hash));
            } else {
                self.apply_tmp(tmp, target, rel, m.hash)?;
                lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
            }
            lock(&self.index).save();
            return Ok(());
        }

        // VRAI CONFLIT
        match self.policy {
            ConflictPolicy::MasterWins => {
                if self.is_master {
                    let _ = fs::remove_file(tmp);
                    crate::log!("[CONFLIT] {rel} : maitre, on conserve le local et on repousse");
                    *repush = Some((rel.to_string(), m.hash));
                } else {
                    crate::log!("[CONFLIT] {rel} : esclave, on applique la version du maitre");
                    self.apply_tmp(tmp, target, rel, m.hash)?;
                    lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
                }
            }
            ConflictPolicy::NewerWins => {
                let local_mtime = if target.is_file() {
                    util::mtime_millis(target)
                } else {
                    i64::MIN
                };
                if m.mod_time > local_mtime {
                    crate::log!("[CONFLIT] {rel} : version entrante plus recente -> appliquee");
                    self.apply_tmp(tmp, target, rel, m.hash)?;
                    lock(&self.index).put(rel, State::new(m.hash, m.mod_time, m.size));
                } else {
                    let _ = fs::remove_file(tmp);
                    crate::log!(
                        "[CONFLIT] {rel} : version locale plus recente -> conservee et repoussee"
                    );
                    *repush = Some((rel.to_string(), m.hash));
                }
            }
            ConflictPolicy::KeepBoth => self.keep_both(tmp, target, rel, m)?,
        }
        lock(&self.index).save();
        Ok(())
    }

    /// KEEP_BOTH : on ne touche pas au local, on depose l'entrant a cote.
    fn keep_both(&self, tmp: &Path, target: &Path, rel: &str, m: &Header) -> Result<(), ApplyErr> {
        let mut secs = util::now_millis() / 1000;
        let mut conflict_rel = format!("{rel}{}{}", syncignore::COPY_TAG, util::stamp(secs));
        let mut conflict = self.dir.join(&conflict_rel);
        let mut i = 0;
        while i < 3600 && fs::symlink_metadata(&conflict).is_ok() {
            secs += 1;
            conflict_rel = format!("{rel}{}{}", syncignore::COPY_TAG, util::stamp(secs));
            conflict = self.dir.join(&conflict_rel);
            i += 1;
        }
        if let Some(p) = conflict.parent() {
            fs::create_dir_all(p)?;
        }
        lock(&self.suppress_upsert).insert(conflict_rel.clone(), (m.hash, util::now_millis()));
        if fs::rename(tmp, &conflict).is_err() {
            fs::copy(tmp, &conflict)?;
            let _ = fs::remove_file(tmp);
        }
        util::set_mtime(&conflict, m.mod_time);
        // on fige l'index sur l'etat local courant pour ne pas re-signaler en boucle
        if target.is_file() {
            let h = index::hash_file(target)?;
            let md = fs::metadata(target)?;
            lock(&self.index).put(
                rel,
                State::new(h, util::system_millis(md.modified().ok()), md.len() as i64),
            );
        }
        crate::log!(
            "[CONFLIT] {rel} : divergence des deux cotes, entrant conserve sous {conflict_rel}"
        );
        self.append_conflict_log(&format!(
            "{}\t{rel}\t-> {conflict_rel}",
            util::stamp(util::now_millis() / 1000)
        ));
        status::log(&self.root_name, &format!("conflit: {rel}"));
        Ok(())
    }

    /// Le pair a modifie la version deja gardee en copie : sa nouvelle version la
    /// remplace. Sinon un fichier reecrit sans cesse ajouterait une copie a chaque fois.
    fn drop_outdated_copies(&self, rel: &str, base: i64, older: &[String]) {
        if base == BASE_UNKNOWN || base == BASE_ABSENT {
            return;
        }
        for c in older {
            let p = self.dir.join(c);
            if index::hash_file(&p).ok() != Some(base) {
                continue;
            }
            match fs::remove_file(&p) {
                Ok(()) => crate::log!(
                    "[CONFLIT] {rel} : copie {c} remplacee par la version suivante de l'autre poste"
                ),
                Err(e) => crate::log!("conflits: copie {c} non retiree ({e})"),
            }
        }
    }

    /// Pose le contenu temporaire sur la cible de facon atomique, avec anti-echo.
    fn apply_tmp(&self, tmp: &Path, target: &Path, rel: &str, hash: i64) -> Result<(), ApplyErr> {
        if let Some(p) = target.parent() {
            fs::create_dir_all(p).map_err(ApplyErr::Busy)?;
        }
        if target.is_dir() {
            return Err(ApplyErr::Busy(io::Error::other(
                "un dossier porte le nom du fichier",
            )));
        }
        lock(&self.suppress_upsert).insert(rel.to_string(), (hash, util::now_millis()));
        if let Err(e) = util::move_atomic(tmp, target) {
            lock(&self.suppress_upsert).remove(rel);
            return Err(ApplyErr::Busy(e));
        }
        lock(&self.suppress_delete).remove(rel);
        lock(&self.local).insert(rel.to_string(), State::new(hash, 0, 0));
        if rel == IGNORE_REL {
            self.ignore.reload();
            crate::log!("syncignore mis a jour depuis le pair, regles rechargees");
        }
        Ok(())
    }

    // =========================================================================
    //  Suppression entrante
    // =========================================================================

    fn handle_incoming_delete(&self, m: &Header) {
        let rel = m.rel_path.clone();
        if self.excluded(&rel) {
            return;
        }
        let mut g = lock(&self.gate);
        self.drop_pending(&mut g, &rel);
        let mark = lock(&self.memo).take_peer(&rel);
        let choice = mark.map(|p| p.kept == BASE_ABSENT).unwrap_or(false);
        {
            let _w = lock(&self.dir_lock);
            self.apply_delete(m, &rel, choice);
        }
        if choice {
            let _ = self.send_mark(OP_RESOLVED_ACK, &rel, BASE_ABSENT, 0);
        }
    }

    fn apply_delete(&self, m: &Header, rel: &str, choice: bool) {
        let Some(target) = self.target(rel) else {
            crate::log!("suppression refusee (chemin invalide) : {rel:?}");
            return;
        };
        if target.is_file() {
            let local_hash = match index::hash_file(&target) {
                Ok(h) => h,
                Err(e) => {
                    crate::log!("suppression {rel}: {e}");
                    return;
                }
            };
            let ref_state = lock(&self.index).get(rel);
            let base_ok = m.base == BASE_UNKNOWN || local_hash == m.base;
            let mut untouched = ref_state.map(|r| r.hash == local_hash).unwrap_or(false) && base_ok;
            let stamp = util::stamp(util::now_millis() / 1000);
            if self.policy == ConflictPolicy::KeepBoth {
                if lock(&self.memo).mine(rel).is_some() {
                    crate::log!(
                        "[CONFLIT] {rel} : supprime sur l'autre poste mais garde ici par un choix explicite -> conserve"
                    );
                    self.append_conflict_log(&format!(
                        "{stamp}\t{rel}\t(suppression pair ignoree)"
                    ));
                    lock(&self.index).remove(rel);
                    lock(&self.memo).drop_mine(rel);
                    return;
                }
                if choice && local_hash == m.base {
                    untouched = true;
                } else if !conflicts::copies_of(&self.root_name, rel).is_empty() {
                    crate::log!("[CONFLIT] {rel} : supprime sur l'autre poste, conflit en attente ici -> conserve");
                    self.append_conflict_log(&format!(
                        "{stamp}\t{rel}\t(suppression pair ignoree)"
                    ));
                    return;
                }
            }
            if !untouched && self.policy == ConflictPolicy::KeepBoth {
                crate::log!(
                    "[CONFLIT] {rel} : supprime chez le pair mais modifie ici -> conserve local"
                );
                self.append_conflict_log(&format!("{stamp}\t{rel}\t(suppression pair ignoree)"));
                lock(&self.index).remove(rel);
                return;
            }
        }
        lock(&self.suppress_delete).insert(rel.to_string(), util::now_millis());
        if let Err(e) = fs::remove_file(&target) {
            if e.kind() != io::ErrorKind::NotFound {
                crate::log!("suppression {rel}: {e}");
                return;
            }
        }
        lock(&self.index).remove(rel);
        lock(&self.local).remove(rel);
        if let Some(p) = target.parent() {
            self.prune_empty_dirs(p);
        }
    }

    /// Retire les dossiers devenus vides en remontant (jamais la racine ni .cotransfert).
    fn prune_empty_dirs(&self, start: &Path) {
        let meta = self.dir.join(META);
        let mut d = start.to_path_buf();
        while d.starts_with(&self.dir) && d != self.dir && !d.starts_with(&meta) {
            match fs::read_dir(&d) {
                Ok(mut it) => {
                    if it.next().is_some() {
                        return;
                    }
                }
                Err(_) => return,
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

    fn append_conflict_log(&self, line: &str) {
        if let Some(p) = self.conflicts_log.parent() {
            let _ = fs::create_dir_all(p);
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.conflicts_log)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Fichiers temporaires d'une session precedente interrompue.
fn clean_tmp(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub fn parse_manifest(payload: &[u8]) -> HashMap<String, State> {
    let mut peer = HashMap::new();
    let text = String::from_utf8_lossy(payload);
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.splitn(4, '\t').collect();
        if f.len() < 4 || f[3].is_empty() {
            continue;
        }
        if let (Ok(h), Ok(t), Ok(s)) = (f[0].parse(), f[1].parse(), f[2].parse()) {
            peer.insert(f[3].to_string(), State::new(h, t, s));
        }
    }
    peer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parse() {
        let m = parse_manifest(b"42\t1000\t7\ta/b c.txt\n99\t2000\t0\tc.bin\nmauvaise ligne\n");
        assert_eq!(m.len(), 2);
        assert_eq!(m["a/b c.txt"].hash, 42);
        assert_eq!(m["c.bin"].size, 0);
    }
}
