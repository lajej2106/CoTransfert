//! Transport "boite aux lettres" : portage de `cotransfert.MailboxSession`,
//! compatible octet pour octet (lots, acquittements, spool).
//!
//! Vu du moteur, c'est un flux ORDONNE et FIABLE de cadres dans chaque sens,
//! avec une forte latence. Le flux sortant est decoupe en lots NNNNNN.lot ; le
//! recepteur relit les lots du pair dans l'ordre comme un seul flux continu.
//!
//! Sur le magasin :
//!   <nom>/hub-vers-client/NNNNNN.lot   <nom>/client-vers-hub/NNNNNN.lot
//!   <nom>/hub.ack   <nom>/client.ack
//! Dans le spool local (<dossier>/.cotransfert/mailbox) :
//!   out/NNNNNN.lot (scelles, gardes jusqu'a l'acquittement), ouvert.flux (lot en
//!   cours), etat.properties (flux sortant + prochain numero), lu.pos (lecture).
//!
//! Lot : [magic:4][version:1][drapeaux:1][flux:8][seq:8][tailleBrute:8][tailleStockee:8]
//!       [charge][CRC-32C de l'entete + charge : 4]
//! Drapeaux : 1 COMPRESSE (zlib), 2 SCELLE (AES-GCM, apres compression), 4 DEBUT.
//! Un lot n'est consomme qu'une fois sa taille et son CRC verifies.

use crate::crypto::{self, Key};
use crate::frame::{self, Header};
use crate::index::crc32c;
use crate::session::Session;
use crate::store::{NoStore, RelayStore};
use crate::util;
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const F_COMPRESSED: u8 = 1;
pub const F_SEALED: u8 = 2;
pub const F_START: u8 = 4;
const MAGIC: u32 = 0x4354_4C54; // "CTLT"
const VERSION: u8 = 1;
pub const HEADER: usize = 38;
pub const TRAILER: usize = 4;
const BIND: usize = 17;
const CODEC_MARGIN: u64 = 160;
const J_MAGIC: u32 = 0x4354_4A4E;
const J_HEADER: u64 = 21;
const P_MAGIC: u32 = 0x4354_5053;
const ACK_TAG: &str = "CTACK1";

/// Chiffrement des lots : la donnee authentifiee lie chaque lot a son dossier et a son sens.
#[derive(Clone)]
pub struct Codec {
    key: Key,
    aad_out: Vec<u8>,
    aad_in: Vec<u8>,
}

impl Codec {
    pub fn new(key: &Key, scope: &str, side: &str) -> Codec {
        Codec {
            key: key.clone(),
            aad_out: format!("{scope}|{side}").into_bytes(),
            aad_in: format!("{scope}|{}", other(side)).into_bytes(),
        }
    }
    fn seal(&self, seq: i64, plain: &[u8]) -> io::Result<Vec<u8>> {
        crypto::seal(&self.key, seq as u64, &self.aad_out, plain)
    }
    fn open(&self, seq: i64, sealed: &[u8]) -> io::Result<Vec<u8>> {
        crypto::open(&self.key, seq as u64, &self.aad_in, sealed)
    }
}

pub type InfoFn = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Options {
    pub max_segment_bytes: u64,
    pub flush_idle_ms: u64,
    pub codec: Option<Codec>,
    pub info: Option<InfoFn>,
    pub compress: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_segment_bytes: 64 << 20,
            flush_idle_ms: 1500,
            codec: None,
            info: None,
            compress: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pos {
    sid: i64,
    seq: i64,
    off: i64,
}

struct RawSeg {
    flags: u8,
    sid: i64,
    seq: i64,
    raw_len: i64,
    stored: Vec<u8>,
}

pub fn other(side: &str) -> &'static str {
    if side == "hub" {
        "client"
    } else {
        "hub"
    }
}

/// Sous-dossier des lots emis par `from`.
pub fn direction(from: &str) -> String {
    format!("{from}-vers-{}", other(from))
}

pub fn lot_name(seq: i64) -> String {
    format!("{seq:06}.lot")
}

/// Numero d'un lot d'apres son nom de fichier, -1 sinon (`\d{6,18}\.lot`).
pub fn lot_seq(name: &str) -> i64 {
    let Some(d) = name.strip_suffix(".lot") else {
        return -1;
    };
    if d.len() < 6 || d.len() > 18 || !d.bytes().all(|c| c.is_ascii_digit()) {
        return -1;
    }
    d.parse().unwrap_or(-1)
}

/// Nom logique rendu utilisable comme nom de dossier (identique des deux cotes).
pub fn safe_name(root: &str) -> String {
    let mut s: String = root
        .trim()
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if s.ends_with('.') || s.ends_with(' ') {
        s.pop();
        s.push('_');
    }
    if s.is_empty() || s == ".." {
        s = "_".into();
    }
    s
}

fn crc_hex(b: &[u8]) -> String {
    format!("{:x}", crc32c(b))
}

fn parse_ack(b: &[u8]) -> Option<Pos> {
    if b.len() > 256 {
        return None;
    }
    let t = std::str::from_utf8(b).ok()?.trim();
    let p: Vec<&str> = t.split(' ').collect();
    if p.len() != 5 || p[0] != ACK_TAG {
        return None;
    }
    let body = format!("{} {} {} {}", p[0], p[1], p[2], p[3]);
    if crc_hex(body.as_bytes()) != p[4] {
        return None;
    }
    Some(Pos {
        sid: u64::from_str_radix(p[1], 16).ok()? as i64,
        seq: p[2].parse().ok()?,
        off: p[3].parse().ok()?,
    })
}

fn ack_line(p: Pos) -> String {
    let body = format!("{ACK_TAG} {:x} {} {}", p.sid as u64, p.seq, p.off);
    format!("{body} {}\n", crc_hex(body.as_bytes()))
}

fn new_stream_id() -> i64 {
    loop {
        let id = util::random_u64() as i64;
        if id != 0 {
            return id;
        }
    }
}

/// Lecture minimale d'un fichier `java.util.Properties` (cle=valeur, commentaires # et !).
pub fn read_properties(p: &Path) -> Option<Vec<(String, String)>> {
    let text = fs::read_to_string(p).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
            .filter_map(|l| {
                let i = l.find(['=', ':'])?;
                Some((l[..i].trim().to_string(), l[i + 1..].trim().to_string()))
            })
            .collect(),
    )
}

pub fn prop(props: &[(String, String)], k: &str) -> Option<String> {
    props.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone())
}

fn be_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 octets"))
}
fn be_i64(b: &[u8], at: usize) -> i64 {
    i64::from_be_bytes(b[at..at + 8].try_into().expect("8 octets"))
}

// =============================================================================

struct Out {
    journal: File,
    next_seq: i64,
    open_len: u64,
    open_flags: u8,
    /// offset de la 1re frontiere de cadre du journal, -1 = pas encore
    first_boundary: i64,
    /// debut du cadre en cours dans le journal, -1 = commence dans un lot precedent
    frame_start: i64,
    last_write: i64,
}

struct Recv {
    pos: Pos,
    adopt_tried: bool,
    cur: Option<Vec<u8>>,
    cur_pos: usize,
    cur_seq: i64,
    cur_sid: i64,
    boundary: bool,
    content_left: u64,
    pos_file: File,
}

struct Pump {
    acked_seq: i64,
    deposited: HashSet<i64>,
    ack_written: Option<Pos>,
    ack_time: i64,
    last_info: String,
    last_error: String,
    relay_up: Option<bool>,
}

pub struct MailboxSession {
    name: String,
    side: String,
    peer: String,
    store: Arc<dyn RelayStore>,
    spool: PathBuf,
    out_dir: PathBuf,
    flush_idle_ms: u64,
    raw_limit: u64,
    max_segment: u64,
    compress: bool,
    codec: Option<Codec>,
    info: Option<InfoFn>,

    out: Mutex<Out>,
    sealed: Mutex<BTreeSet<i64>>,
    stream_id: AtomicI64,
    stop_send: AtomicBool,

    recv: Mutex<Recv>,
    committed: Mutex<Pos>,
    recv_wake: (Mutex<bool>, Condvar),

    pump: Mutex<Pump>,
    pump_wake: (Mutex<bool>, Condvar),
    pump_thread: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    close_once: AtomicBool,
    fatal: Mutex<String>,
    version_warned: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl MailboxSession {
    /// Session sur un magasin. Le magasin appartient a l'appelant.
    pub fn open(
        root_name: &str,
        side: &str,
        spool: &Path,
        store: Arc<dyn RelayStore>,
        o: Options,
    ) -> io::Result<Arc<MailboxSession>> {
        if side != "hub" && side != "client" {
            return Err(io::Error::other("side doit valoir hub ou client"));
        }
        fs::create_dir_all(spool.join("out"))?;
        let cap = (1u64 << 30).min(store.max_lot_bytes());
        let max_segment = 512u64.max(o.max_segment_bytes.min(cap));
        let raw_limit = max_segment
            - HEADER as u64
            - TRAILER as u64
            - if o.codec.is_some() { CODEC_MARGIN } else { 0 };
        let journal = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(spool.join("ouvert.flux"))?;
        let pos_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(spool.join("lu.pos"))?;
        let s = Arc::new(MailboxSession {
            name: safe_name(root_name),
            side: side.to_string(),
            peer: other(side).to_string(),
            store,
            spool: spool.to_path_buf(),
            out_dir: spool.join("out"),
            flush_idle_ms: o.flush_idle_ms,
            raw_limit,
            max_segment,
            compress: o.compress,
            codec: o.codec,
            info: o.info,
            out: Mutex::new(Out {
                journal,
                next_seq: 1,
                open_len: 0,
                open_flags: F_START,
                first_boundary: 0,
                frame_start: 0,
                last_write: util::now_millis(),
            }),
            sealed: Mutex::new(BTreeSet::new()),
            stream_id: AtomicI64::new(0),
            stop_send: AtomicBool::new(false),
            recv: Mutex::new(Recv {
                pos: Pos {
                    sid: 0,
                    seq: 1,
                    off: 0,
                },
                adopt_tried: false,
                cur: None,
                cur_pos: 0,
                cur_seq: 0,
                cur_sid: 0,
                boundary: true,
                content_left: 0,
                pos_file,
            }),
            committed: Mutex::new(Pos {
                sid: 0,
                seq: 1,
                off: 0,
            }),
            recv_wake: (Mutex::new(false), Condvar::new()),
            pump: Mutex::new(Pump {
                acked_seq: 0,
                deposited: HashSet::new(),
                ack_written: None,
                ack_time: 0,
                last_info: String::new(),
                last_error: String::new(),
                relay_up: None,
            }),
            pump_wake: (Mutex::new(false), Condvar::new()),
            pump_thread: Mutex::new(None),
            closed: AtomicBool::new(false),
            close_once: AtomicBool::new(false),
            fatal: Mutex::new(String::new()),
            version_warned: AtomicBool::new(false),
        });
        {
            let mut o = lock(&s.out);
            s.load_state(&mut o)?;
            s.recover_journal(&mut o)?;
            o.open_flags = F_START; // 1er lot de la session : repart d'une frontiere de cadre
            o.first_boundary = 0;
            s.reset_journal(&mut o)?;
            s.save_state(&o)?;
        }
        {
            let mut r = lock(&s.recv);
            let p = load_pos(&mut r.pos_file);
            r.pos = p;
            *lock(&s.committed) = p;
        }
        let me = Arc::clone(&s);
        let t = thread::Builder::new()
            .name(format!("cotp-mailbox-{side}"))
            .spawn(move || me.pump_loop())?;
        *lock(&s.pump_thread) = Some(t);
        Ok(s)
    }

    fn tag(&self) -> String {
        format!("{} {}[{}]", self.store.id(), self.side, self.name)
    }
    fn removable(&self) -> bool {
        self.store.id() == "disque"
    }
    fn poll_ms(&self) -> u64 {
        self.store.poll_ms().max(10)
    }
    fn my_path(&self) -> String {
        format!("{}/{}", self.name, direction(&self.side))
    }
    fn in_path(&self) -> String {
        format!("{}/{}", self.name, direction(&self.peer))
    }

    // =========================================================================
    //  Emission : journal, scellement
    // =========================================================================

    fn write_journal_header(&self, o: &mut Out) -> io::Result<()> {
        let mut h = Vec::with_capacity(J_HEADER as usize);
        h.extend_from_slice(&J_MAGIC.to_be_bytes());
        h.extend_from_slice(&o.next_seq.to_be_bytes());
        h.push(o.open_flags);
        h.extend_from_slice(&o.first_boundary.to_be_bytes());
        o.journal.seek(SeekFrom::Start(0))?;
        o.journal.write_all(&h)
    }

    fn reset_journal(&self, o: &mut Out) -> io::Result<()> {
        o.journal.set_len(0)?;
        o.open_len = 0;
        self.write_journal_header(o)
    }

    fn journal_write(&self, o: &mut Out, mut b: &[u8]) -> io::Result<()> {
        while !b.is_empty() {
            if self.stop_send.load(Ordering::SeqCst) {
                return Err(io::Error::other("session fermee"));
            }
            let room = self.raw_limit.saturating_sub(o.open_len);
            if room == 0 {
                self.seal_open(o, true)?; // cadre plus gros qu'un lot : il s'etale
                continue;
            }
            let n = (b.len() as u64).min(room) as usize;
            o.journal.seek(SeekFrom::Start(J_HEADER + o.open_len))?;
            o.journal.write_all(&b[..n])?;
            o.open_len += n as u64;
            b = &b[n..];
        }
        Ok(())
    }

    fn rollback_frame(&self, o: &mut Out) {
        let r = if o.frame_start >= 0 {
            o.open_len = o.frame_start as u64;
            o.journal.set_len(J_HEADER + o.open_len)
        } else {
            // le debut du cadre est deja parti dans un lot scelle : le prochain lot portera DEBUT
            o.open_flags = F_START;
            o.first_boundary = 0;
            crate::log!(
                "{}: cadre interrompu apres decoupe, le pair le rejettera",
                self.tag()
            );
            self.reset_journal(o)
        };
        if let Err(e) = r {
            crate::log!("{}: annulation du cadre impossible ({e})", self.tag());
        }
    }

    fn seal_open(&self, o: &mut Out, mid_frame: bool) -> io::Result<()> {
        if o.open_len == 0 {
            return Ok(());
        }
        let mut raw = vec![0u8; o.open_len as usize];
        o.journal.seek(SeekFrom::Start(J_HEADER))?;
        o.journal
            .read_exact(&mut raw)
            .map_err(|_| io::Error::other("journal du lot en cours illisible"))?;
        let (seq, flags) = (o.next_seq, o.open_flags);
        self.write_sealed(o, seq, flags, &raw)?;
        o.open_flags = 0;
        o.first_boundary = if mid_frame { -1 } else { 0 };
        o.frame_start = if mid_frame { -1 } else { 0 };
        self.reset_journal(o)?;
        self.wake_pump();
        Ok(())
    }

    fn write_sealed(&self, o: &mut Out, seq: i64, flags: u8, raw: &[u8]) -> io::Result<()> {
        let file = self.build_segment(seq, flags, raw).inspect_err(|e| {
            crate::log!("{}: ERREUR codec, lot {seq} non scelle ({e})", self.tag());
        })?;
        if file.len() as u64 > self.max_segment {
            crate::log!(
                "{}: lot {seq} de {} octets, au-dela de la limite {}",
                self.tag(),
                file.len(),
                self.max_segment
            );
        }
        let dst = self.out_dir.join(lot_name(seq));
        let tmp = self.out_dir.join(format!("{}.part", lot_name(seq)));
        fs::write(&tmp, &file)?;
        util::move_atomic(&tmp, &dst)?;
        lock(&self.sealed).insert(seq);
        o.next_seq = seq + 1;
        self.save_state(o)
    }

    fn build_segment(&self, seq: i64, flags0: u8, raw: &[u8]) -> io::Result<Vec<u8>> {
        let mut flags = flags0;
        let mut stored: Vec<u8> = raw.to_vec();
        if self.compress {
            let z = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
            if z.len() < raw.len() {
                stored = z;
                flags |= F_COMPRESSED;
            }
        }
        let sid = self.stream_id.load(Ordering::SeqCst);
        if let Some(c) = &self.codec {
            // drapeaux, flux et taille lies au contenu scelle
            let mut plain = Vec::with_capacity(BIND + stored.len());
            plain.push(flags);
            plain.extend_from_slice(&sid.to_be_bytes());
            plain.extend_from_slice(&(raw.len() as i64).to_be_bytes());
            plain.extend_from_slice(&stored);
            stored = c.seal(seq, &plain)?;
            flags |= F_SEALED;
        }
        let mut b = Vec::with_capacity(HEADER + stored.len() + TRAILER);
        b.extend_from_slice(&MAGIC.to_be_bytes());
        b.push(VERSION);
        b.push(flags);
        b.extend_from_slice(&sid.to_be_bytes());
        b.extend_from_slice(&seq.to_be_bytes());
        b.extend_from_slice(&(raw.len() as i64).to_be_bytes());
        b.extend_from_slice(&(stored.len() as i64).to_be_bytes());
        b.extend_from_slice(&stored);
        let c = crc32c(&b);
        b.extend_from_slice(&c.to_be_bytes());
        Ok(b)
    }

    /// Apres un arret brutal : scelle les cadres complets restes dans le journal.
    fn recover_journal(&self, o: &mut Out) -> io::Result<()> {
        let size = o.journal.metadata()?.len();
        if size <= J_HEADER {
            return Ok(());
        }
        let mut all = Vec::new();
        o.journal.seek(SeekFrom::Start(0))?;
        o.journal.read_to_end(&mut all)?;
        if be_u32(&all, 0) != J_MAGIC {
            return Ok(());
        }
        let jseq = be_i64(&all, 4);
        let jflags = all[12];
        let first = be_i64(&all, 13);
        let raw = &all[J_HEADER as usize..];
        let len = raw.len() as i64;
        if jseq != o.next_seq || first < 0 || first > len || len > (i32::MAX as i64 - 64) {
            return Ok(());
        }
        let end = last_boundary(raw, first as usize);
        if end > 0 {
            self.write_sealed(o, jseq, jflags & F_START, &raw[..end])?;
            crate::log!(
                "{}: {end} octets recuperes du lot en cours apres un arret brutal (lot {jseq})",
                self.tag()
            );
        }
        Ok(())
    }

    fn load_state(&self, o: &mut Out) -> io::Result<()> {
        let (mut sid, mut next) = (0i64, 1i64);
        let f = self.spool.join("etat.properties");
        if f.is_file() {
            match read_properties(&f).and_then(|p| {
                let s = u64::from_str_radix(&prop(&p, "flux").unwrap_or_else(|| "0".into()), 16)
                    .ok()? as i64;
                let n = prop(&p, "prochain")
                    .unwrap_or_else(|| "1".into())
                    .parse()
                    .ok()?;
                Some((s, n))
            }) {
                Some((s, n)) => {
                    sid = s;
                    next = n;
                }
                None => crate::log!("{}: etat du spool illisible, reconstruction", self.tag()),
            }
        }
        let mut sealed = lock(&self.sealed);
        for e in fs::read_dir(&self.out_dir)?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let s = lot_seq(&n);
            if s > 0 {
                sealed.insert(s);
            } else {
                let _ = fs::remove_file(e.path()); // .part d'un scellement interrompu
            }
        }
        if sid == 0 {
            if let Some(first) = sealed.first() {
                sid = peek_sid_file(&self.out_dir.join(lot_name(*first)));
            }
        }
        if sid == 0 {
            sid = new_stream_id();
        }
        if let Some(last) = sealed.last() {
            next = next.max(last + 1);
        }
        self.stream_id.store(sid, Ordering::SeqCst);
        o.next_seq = next.max(1);
        Ok(())
    }

    fn save_state(&self, o: &Out) -> io::Result<()> {
        let text = format!(
            "#CoTransfert - flux sortant de la boite aux lettres\nflux={:x}\nprochain={}\n",
            self.stream_id.load(Ordering::SeqCst) as u64,
            o.next_seq
        );
        let tmp = self.spool.join("etat.properties.part");
        fs::write(&tmp, text)?;
        util::move_atomic(&tmp, &self.spool.join("etat.properties"))
    }

    /// Abandonne tout ce que le pair n'a pas acquitte ; le flux sortant repart a 1
    /// sous un nouvel identifiant. Apres cet appel la session n'emet plus rien.
    pub fn discard_outbound(&self) {
        self.stop_send.store(true, Ordering::SeqCst);
        {
            let mut o = lock(&self.out);
            let mut sealed = lock(&self.sealed);
            for s in sealed.iter() {
                let _ = fs::remove_file(self.out_dir.join(lot_name(*s)));
            }
            sealed.clear();
            drop(sealed);
            self.stream_id.store(new_stream_id(), Ordering::SeqCst);
            o.next_seq = 1;
            o.open_flags = F_START;
            o.first_boundary = 0;
            if let Err(e) = self.reset_journal(&mut o).and_then(|_| self.save_state(&o)) {
                crate::log!(
                    "{}: abandon des lots, etat non enregistre ({e})",
                    self.tag()
                );
            }
        }
        {
            let mut p = lock(&self.pump);
            p.acked_seq = 0;
            p.deposited.clear();
            if self.store.available() {
                if let Ok(list) = self.store.list(&self.my_path()) {
                    for e in list {
                        if e.name.ends_with(".part") || lot_seq(&e.name) > 0 {
                            let _ = self.store.delete(&format!("{}/{}", self.my_path(), e.name));
                        }
                    }
                }
            }
        }
        crate::log!("{}: lots sortants non acquittes abandonnes", self.tag());
    }

    // =========================================================================
    //  Reception
    // =========================================================================

    fn point(r: &Recv) -> Pos {
        match &r.cur {
            None => r.pos,
            Some(c) if r.cur_pos >= c.len() => Pos {
                sid: r.cur_sid,
                seq: r.cur_seq + 1,
                off: 0,
            },
            Some(_) => Pos {
                sid: r.cur_sid,
                seq: r.cur_seq,
                off: r.cur_pos as i64,
            },
        }
    }

    fn commit(&self, r: &mut Recv, p: Pos) -> io::Result<()> {
        let old = *lock(&self.committed);
        if p == old {
            return Ok(());
        }
        let mut b = Vec::with_capacity(32);
        b.extend_from_slice(&P_MAGIC.to_be_bytes());
        b.extend_from_slice(&p.sid.to_be_bytes());
        b.extend_from_slice(&p.seq.to_be_bytes());
        b.extend_from_slice(&p.off.to_be_bytes());
        let c = crc32c(&b);
        b.extend_from_slice(&c.to_be_bytes());
        r.pos_file.seek(SeekFrom::Start(0))?;
        r.pos_file.write_all(&b)?;
        *lock(&self.committed) = p;
        if old.seq != p.seq || old.sid != p.sid {
            self.wake_pump(); // changement de lot : acquittement sans attendre
        }
        Ok(())
    }

    fn restart_at(&self, r: &mut Recv, p: Pos) -> io::Result<()> {
        r.cur = None;
        r.cur_pos = 0;
        r.pos = p;
        self.commit(r, p)
    }

    /// Lit des octets du flux du pair (bloque tant qu'aucun lot complet n'est la).
    fn seg_read(&self, r: &mut Recv, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(io::Error::other("session fermee"));
            }
            if let Some(c) = &r.cur {
                if r.cur_pos < c.len() {
                    let n = buf.len().min(c.len() - r.cur_pos);
                    buf[..n].copy_from_slice(&c[r.cur_pos..r.cur_pos + n]);
                    r.cur_pos += n;
                    r.boundary = false;
                    return Ok(n);
                }
            }
            self.load_segment(r)?;
        }
    }

    fn load_segment(&self, r: &mut Recv) -> io::Result<()> {
        let (mut want, mut skip, mut sid) = match &r.cur {
            None => (r.pos.seq, r.pos.off.max(0) as usize, r.pos.sid),
            Some(_) => (r.cur_seq + 1, 0usize, r.cur_sid),
        };
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(io::Error::other("session fermee"));
            }
            if self.store.available() {
                let inp = self.in_path();
                if r.cur.is_none() && sid == 0 && !r.adopt_tried {
                    // spool neuf : on reprend la ou notre ancien acquittement s'etait arrete
                    r.adopt_tried = true;
                    if let Some(a) = self.read_ack(&format!("{}/{}.ack", self.name, self.side)) {
                        if a.sid != 0 && a.seq >= 1 && a.off >= 0 {
                            r.pos = a;
                            self.commit(r, a)?;
                            want = a.seq;
                            skip = a.off as usize;
                            sid = a.sid;
                            crate::log!(
                                "{}: position de lecture reprise depuis le relais (lot {want})",
                                self.tag()
                            );
                        }
                    }
                }
                let got = self.read_verified(&format!("{inp}/{}", lot_name(want)));
                if let Some(seg) = got
                    .as_ref()
                    .filter(|s| s.seq == want && (sid == 0 || s.sid == sid))
                {
                    let raw = self.decode(seg)?;
                    if seg.flags & F_START != 0 && !r.boundary {
                        // le pair a redemarre alors qu'un cadre etait en cours : il est abandonne
                        self.restart_at(
                            r,
                            Pos {
                                sid: seg.sid,
                                seq: want,
                                off: 0,
                            },
                        )?;
                        return Err(io::Error::other(format!(
                            "le pair a redemarre au milieu d'un cadre, reprise au lot {want}"
                        )));
                    }
                    if skip > raw.len() {
                        crate::log!(
                            "{}: position de reprise hors du lot {want}, reprise au lot suivant",
                            self.tag()
                        );
                        skip = raw.len();
                    }
                    r.cur_seq = want;
                    r.cur_sid = seg.sid;
                    r.cur = Some(raw);
                    r.cur_pos = skip;
                    return Ok(());
                }
                // le pair a-t-il reinitialise son flux (numerotation repartie a 1) ?
                if sid != 0 {
                    let first_lot = format!("{inp}/{}", lot_name(1));
                    let first_sid = if want == 1 {
                        got.as_ref().map(|s| s.sid).unwrap_or(0)
                    } else {
                        self.peek_sid(&first_lot)
                    };
                    if first_sid != 0 && first_sid != sid {
                        let r1 = if want == 1 {
                            got
                        } else {
                            self.read_verified(&first_lot)
                        };
                        if let Some(r1) = r1.filter(|x| x.seq == 1 && x.sid != sid) {
                            crate::log!(
                                "{}: le pair a reinitialise son flux, reprise a son lot 1",
                                self.tag()
                            );
                            let mid = !r.boundary;
                            self.restart_at(
                                r,
                                Pos {
                                    sid: r1.sid,
                                    seq: 1,
                                    off: 0,
                                },
                            )?;
                            if mid {
                                return Err(io::Error::other(
                                    "le pair a abandonne le cadre en cours, reprise a son lot 1",
                                ));
                            }
                            want = 1;
                            skip = 0;
                            sid = r1.sid;
                            continue;
                        }
                    }
                }
            }
            // attente (reveillee par close)
            let (m, cv) = &self.recv_wake;
            let g = lock(m);
            let _ = cv.wait_timeout(g, Duration::from_millis(self.poll_ms()));
        }
    }

    fn read_ack(&self, path: &str) -> Option<Pos> {
        self.store
            .read(path, 257)
            .ok()
            .flatten()
            .and_then(|b| parse_ack(&b))
    }

    /// Lit un lot et verifie taille + CRC. None = absent ou pas encore complet.
    fn read_verified(&self, path: &str) -> Option<RawSeg> {
        let b = self.store.read(path, 0).ok()??;
        if b.len() < HEADER + TRAILER || be_u32(&b, 0) != MAGIC {
            return None;
        }
        let ver = b[4];
        let flags = b[5];
        let sid = be_i64(&b, 6);
        let seq = be_i64(&b, 14);
        let raw_len = be_i64(&b, 22);
        let stored_len = be_i64(&b, 30);
        if ver != VERSION {
            if !self.version_warned.swap(true, Ordering::SeqCst) {
                crate::log!(
                    "{}: {} est d'une version de format inconnue ({ver}) : mettre les deux postes a jour",
                    self.tag(),
                    path.rsplit('/').next().unwrap_or(path)
                );
            }
            return None;
        }
        if stored_len < 0
            || raw_len < 0
            || raw_len > i32::MAX as i64 - 64
            || b.len() as i64 != HEADER as i64 + stored_len + TRAILER as i64
        {
            return None;
        }
        let end = HEADER + stored_len as usize;
        if be_u32(&b, end) != crc32c(&b[..end]) {
            return None;
        }
        Some(RawSeg {
            flags,
            sid,
            seq,
            raw_len,
            stored: b[HEADER..end].to_vec(),
        })
    }

    fn peek_sid(&self, path: &str) -> i64 {
        match self.store.read(path, HEADER) {
            Ok(Some(b)) if b.len() >= HEADER && be_u32(&b, 0) == MAGIC => be_i64(&b, 6),
            _ => 0,
        }
    }

    fn hard(&self, r: &RawSeg, why: &str) -> io::Error {
        let msg = format!("lot {} du pair inutilisable : {why}", lot_name(r.seq));
        crate::log!("{}: ERREUR {msg}", self.tag());
        let f = if why.starts_with("le codec le rejette") {
            "le secret partage n'est pas le meme sur les deux postes".to_string()
        } else if why.starts_with("il est chiffre") {
            "l'autre poste a un secret partage, pas celui-ci".to_string()
        } else if why.starts_with("il n'est pas chiffre") {
            "ce poste a un secret partage, pas l'autre".to_string()
        } else {
            format!("lot recu inutilisable ({why})")
        };
        *lock(&self.fatal) = f;
        io::Error::other(msg)
    }

    /// Charge utile brute d'un lot verifie. Toute anomalie ici est une erreur dure.
    fn decode(&self, r: &RawSeg) -> io::Result<Vec<u8>> {
        let mut body: Vec<u8> = r.stored.clone();
        if r.flags & F_SEALED != 0 {
            let Some(c) = &self.codec else {
                return Err(self.hard(
                    r,
                    "il est chiffre et aucune cle n'est configuree sur ce poste",
                ));
            };
            let plain = c.open(r.seq, &body).map_err(|e| {
                self.hard(
                    r,
                    &format!("le codec le rejette (cle differente ou contenu altere) : {e}"),
                )
            })?;
            if plain.len() < BIND {
                return Err(self.hard(r, "contenu dechiffre trop court"));
            }
            if plain[0] != (r.flags & !F_SEALED)
                || be_i64(&plain, 1) != r.sid
                || be_i64(&plain, 9) != r.raw_len
            {
                return Err(self.hard(
                    r,
                    "son entete ne correspond pas au contenu scelle (lot altere)",
                ));
            }
            body = plain[BIND..].to_vec();
        } else if self.codec.is_some() {
            return Err(self.hard(
                r,
                "il n'est pas chiffre alors qu'une cle est configuree sur ce poste",
            ));
        }
        let raw_len = r.raw_len as usize;
        if r.flags & F_COMPRESSED == 0 {
            if body.len() != raw_len {
                return Err(self.hard(r, "taille incoherente"));
            }
            return Ok(body);
        }
        match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&body, raw_len) {
            Ok(v) if v.len() == raw_len => Ok(v),
            Ok(_) => Err(self.hard(r, "decompression incoherente")),
            Err(e) => Err(self.hard(r, &format!("decompression impossible ({e:?})"))),
        }
    }

    // =========================================================================
    //  Pompe : scellement sur inactivite, depot, acquittements
    // =========================================================================

    fn wake_pump(&self) {
        let (m, cv) = &self.pump_wake;
        *lock(m) = true;
        cv.notify_all();
    }

    fn pump_loop(self: Arc<Self>) {
        let mut last_pump = 0i64;
        while !self.closed.load(Ordering::SeqCst) {
            let poll = self.poll_ms() as i64;
            let tick = (poll.min(self.flush_idle_ms.max(20) as i64) / 2).max(10);
            let flushed = self.idle_flush();
            let wake = std::mem::take(&mut *lock(&self.pump_wake.0));
            let now = util::now_millis();
            if flushed || wake || now - last_pump >= poll {
                self.pump_once(false);
                last_pump = util::now_millis();
            }
            let (m, cv) = &self.pump_wake;
            let g = lock(m);
            if !*g && !self.closed.load(Ordering::SeqCst) {
                let _ = cv.wait_timeout(g, Duration::from_millis(tick as u64));
            }
        }
    }

    fn idle_flush(&self) -> bool {
        let Ok(mut o) = self.out.try_lock() else {
            return false;
        }; // un envoi est en cours
        if o.open_len == 0 || util::now_millis() - o.last_write < self.flush_idle_ms as i64 {
            return false;
        }
        if self.stop_send.load(Ordering::SeqCst) {
            return false;
        }
        match self.seal_open(&mut o, false) {
            Ok(()) => true,
            Err(e) => {
                self.report(&format!("scellement impossible ({e})"));
                false
            }
        }
    }

    fn pump_once(&self, fin: bool) {
        let mut p = lock(&self.pump);
        if let Err(e) = self.pump_pass(&mut p, fin) {
            let label = self.store.id();
            let msg = format!("{label} inaccessible ({e})");
            if msg != p.last_error {
                p.last_error = msg.clone();
                crate::log!("{}: {msg}", self.tag());
            }
            let n = lock(&self.sealed).len();
            let s = if n == 0 {
                format!("{label} inaccessible")
            } else {
                format!("{label} inaccessible, {} en attente", lots(n))
            };
            self.say(&mut p, &s);
        }
    }

    fn pump_pass(&self, p: &mut Pump, fin: bool) -> io::Result<()> {
        let label = self.store.id();
        let up = self.store.available();
        if !up {
            self.relay_state(p, false);
            let n = lock(&self.sealed).len();
            let err = if self.removable() {
                String::new()
            } else {
                self.store.last_error()
            };
            let s = if self.removable() {
                format!("{label} absent")
            } else {
                format!(
                    "{label} indisponible{}",
                    if err.is_empty() {
                        String::new()
                    } else {
                        format!(" ({err})")
                    }
                )
            };
            self.say(
                p,
                &if n == 0 {
                    s.clone()
                } else {
                    format!("{s}, {} en attente", lots(n))
                },
            );
            return Ok(());
        }
        self.relay_state(p, true);
        let my_dir = self.my_path();
        let top: HashSet<String> = self
            .store
            .list(&self.name)?
            .into_iter()
            .map(|e| e.name)
            .collect();

        // 1) acquittement du pair -> purge du spool
        let sid = self.stream_id.load(Ordering::SeqCst);
        if top.contains(&format!("{}.ack", self.peer)) {
            if let Some(a) = self.read_ack(&format!("{}/{}.ack", self.name, self.peer)) {
                if a.sid == sid && a.seq > p.acked_seq {
                    p.acked_seq = a.seq;
                }
            }
        }
        {
            let mut sealed = lock(&self.sealed);
            let done: Vec<i64> = sealed.range(..p.acked_seq).copied().collect();
            for s in done {
                if sid != self.stream_id.load(Ordering::SeqCst) {
                    break; // flux reinitialise entre-temps
                }
                let _ = fs::remove_file(self.out_dir.join(lot_name(s)));
                sealed.remove(&s);
            }
        }

        // 2) menage de MON sens : lots acquittes ou d'un ancien flux
        let mut present = HashSet::new();
        let mut drop_list = Vec::new();
        let sealed_now: BTreeSet<i64> = lock(&self.sealed).clone();
        for e in self.store.list(&my_dir)? {
            let s = lot_seq(&e.name);
            let local_size = fs::metadata(self.out_dir.join(lot_name(s.max(0))))
                .map(|m| m.len())
                .ok();
            if s > 0
                && sealed_now.contains(&s)
                && Some(e.size) == local_size
                && (p.deposited.contains(&s)
                    || self.peek_sid(&format!("{my_dir}/{}", e.name)) == sid)
            {
                present.insert(s);
                p.deposited.insert(s);
            } else if s > 0 || e.name.ends_with(".part") {
                drop_list.push(e.name);
            }
        }
        for n in drop_list {
            self.store.delete(&format!("{my_dir}/{n}"))?;
        }
        p.deposited.retain(|s| present.contains(s));

        // 3) depot des lots scelles absents du magasin
        for s in sealed_now {
            if present.contains(&s) {
                continue;
            }
            let src = self.out_dir.join(lot_name(s));
            if !src.is_file() {
                continue; // purge ou abandonne entre-temps
            }
            let dst = format!("{my_dir}/{}", lot_name(s));
            self.store.write_file(&dst, &src)?;
            if !lock(&self.sealed).contains(&s) {
                self.store.delete(&dst)?; // abandonne pendant la copie
                continue;
            }
            p.deposited.insert(s);
        }

        // 4) mon acquittement
        let c = *lock(&self.committed);
        let mut dirty = false;
        if c.sid != 0 {
            let missing = !top.contains(&format!("{}.ack", self.side));
            let now = util::now_millis();
            if missing || Some(c) != p.ack_written {
                let aw = p.ack_written;
                if fin
                    || missing
                    || aw.is_none()
                    || aw.map(|a| a.seq != c.seq || a.sid != c.sid).unwrap_or(true)
                    || now - p.ack_time >= 2000.min(self.poll_ms() as i64)
                {
                    self.store.write(
                        &format!("{}/{}.ack", self.name, self.side),
                        ack_line(c).as_bytes(),
                    )?;
                    p.ack_written = Some(c);
                    p.ack_time = now;
                } else {
                    dirty = true;
                }
            }
        }

        // 5) etat pour l'API
        let inbound = self
            .store
            .list(&self.in_path())?
            .iter()
            .filter(|e| lot_seq(&e.name) >= c.seq)
            .count();
        let pending = lock(&self.sealed).len();
        let open = lock_try_open_len(&self.out);
        let tail = if self.removable() {
            " - support retirable"
        } else {
            ""
        };
        let s = if inbound > 0 {
            format!("{} a lire", lots(inbound))
        } else if open > 0 || dirty {
            "ecriture en cours".to_string()
        } else if pending > 0 {
            format!("{} en attente du pair{tail}", lots(pending))
        } else {
            format!("a jour{tail}")
        };
        self.say(p, &s);
        p.last_error.clear();
        Ok(())
    }

    fn relay_state(&self, p: &mut Pump, up: bool) {
        if p.relay_up == Some(up) {
            return;
        }
        p.relay_up = Some(up);
        let what = if up {
            "joignable"
        } else if self.removable() {
            "absent"
        } else {
            "indisponible"
        };
        crate::log!(
            "{}: {} {what} ({})",
            self.tag(),
            self.store.id(),
            self.store.describe()
        );
    }

    fn report(&self, msg: &str) {
        let mut p = lock(&self.pump);
        if p.last_error != msg {
            p.last_error = msg.to_string();
            crate::log!("{}: {msg}", self.tag());
        }
    }

    fn say(&self, p: &mut Pump, s: &str) {
        if p.last_info == s {
            return;
        }
        p.last_info = s.to_string();
        if let Some(f) = &self.info {
            f(s);
        }
    }
}

fn lock_try_open_len(m: &Mutex<Out>) -> u64 {
    match m.try_lock() {
        Ok(o) => o.open_len,
        Err(_) => 1, // un envoi est en cours
    }
}

fn lots(n: usize) -> String {
    format!("{n} {}", if n > 1 { "lots" } else { "lot" })
}

fn load_pos(f: &mut File) -> Pos {
    let mut b = [0u8; 32];
    if f.seek(SeekFrom::Start(0)).is_ok() && f.read_exact(&mut b).is_ok() {
        let c = crc32c(&b[..28]);
        if be_u32(&b, 0) == P_MAGIC && be_u32(&b, 28) == c {
            let p = Pos {
                sid: be_i64(&b, 4),
                seq: be_i64(&b, 12),
                off: be_i64(&b, 20),
            };
            if p.seq >= 1 && p.off >= 0 {
                return p;
            }
        }
    }
    Pos {
        sid: 0,
        seq: 1,
        off: 0,
    } // flux du pair encore inconnu
}

fn peek_sid_file(f: &Path) -> i64 {
    let mut b = [0u8; HEADER];
    match File::open(f).and_then(|mut x| x.read_exact(&mut b)) {
        Ok(()) if be_u32(&b, 0) == MAGIC => be_i64(&b, 6),
        _ => 0,
    }
}

/// Fin du dernier cadre complet de raw, en partant de la frontiere `from`.
fn last_boundary(raw: &[u8], from: usize) -> usize {
    let mut p = from;
    let mut cur = io::Cursor::new(&raw[from..]);
    while let Ok(h) = frame::read_header(&mut cur) {
        let at = from + cur.position() as usize;
        if h.size < 0 || h.size as usize > raw.len() - at {
            break;
        }
        let end = at + h.size as usize;
        cur.set_position((end - from) as u64);
        p = end;
    }
    p
}

/// Vrai si le plus ancien lot scelle d'un spool ne pourra pas etre ouvert par le
/// pair (scelle avec un autre secret, ou sans secret) : il faut l'abandonner.
pub fn outbound_stale(spool: &Path, peer_side: Option<&Codec>) -> bool {
    let Ok(rd) = fs::read_dir(spool.join("out")) else {
        return false;
    };
    let first = rd
        .flatten()
        .map(|e| lot_seq(&e.file_name().to_string_lossy()))
        .filter(|s| *s > 0)
        .min();
    let Some(first) = first else { return false };
    let Ok(b) = fs::read(spool.join("out").join(lot_name(first))) else {
        return false;
    };
    if b.len() < HEADER + TRAILER || be_u32(&b, 0) != MAGIC {
        return false;
    }
    let flags = b[5];
    let seq = be_i64(&b, 14);
    let stored = be_i64(&b, 30);
    let is_sealed = flags & F_SEALED != 0;
    if is_sealed != peer_side.is_some() {
        return true;
    }
    let Some(c) = peer_side else { return false };
    if stored < 0 || b.len() as i64 != HEADER as i64 + stored + TRAILER as i64 {
        return false;
    }
    // le pair lit nos lots avec SA donnee authentifiee d'entree = notre sortie
    crypto::open(
        &c.key,
        seq as u64,
        &c.aad_in,
        &b[HEADER..HEADER + stored as usize],
    )
    .is_err()
}

/// Abandonne les lots sortants d'un spool sans toucher a aucun magasin.
pub fn discard_spool(name: &str, side: &str, spool: &Path) -> io::Result<()> {
    let mb = MailboxSession::open(name, side, spool, Arc::new(NoStore), Options::default())?;
    mb.discard_outbound();
    mb.close();
    Ok(())
}

// =============================================================================
//  Session
// =============================================================================

struct SegReader<'a> {
    s: &'a MailboxSession,
    r: &'a mut Recv,
}

impl Read for SegReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.s.seg_read(self.r, buf)
    }
}

struct Splitter<'a> {
    s: &'a MailboxSession,
    o: &'a mut Out,
}

impl Write for Splitter<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.s.journal_write(self.o, b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Session for MailboxSession {
    fn send(&self, h: &Header, src: &mut dyn Read) -> io::Result<()> {
        let mut o = lock(&self.out);
        if self.stop_send.load(Ordering::SeqCst) {
            return Err(io::Error::other("session fermee"));
        }
        // un cadre qui ne tient plus dans le lot en cours part dans un lot neuf
        let estimate = 64 + 3 * h.rel_path.len() as u64 + h.size.max(0) as u64;
        if o.open_len > 0 && o.open_len + estimate > self.raw_limit {
            self.seal_open(&mut o, false)?;
        }
        o.frame_start = o.open_len as i64;
        let r = {
            let mut w = BufWriter::with_capacity(8192, Splitter { s: self, o: &mut o });
            frame::write_frame(&mut w, h, src).and_then(|_| w.flush())
        };
        if let Err(e) = r {
            self.rollback_frame(&mut o);
            return Err(e);
        }
        if o.first_boundary < 0 {
            o.first_boundary = o.open_len as i64;
            self.write_journal_header(&mut o)?;
        }
        o.last_write = util::now_millis();
        if o.open_len >= self.raw_limit {
            self.seal_open(&mut o, false)?;
        }
        Ok(())
    }

    fn recv_header(&self) -> io::Result<Header> {
        let mut g = lock(&self.recv);
        let r = &mut *g;
        if self.closed.load(Ordering::SeqCst) {
            return Err(io::Error::other("session fermee"));
        }
        // contenu du cadre precedent non lu par l'appelant : on le saute
        while r.content_left > 0 {
            let mut skip = vec![0u8; r.content_left.min(1 << 16) as usize];
            let n = self.seg_read(r, &mut skip)?;
            r.content_left -= n as u64;
        }
        // demander le cadre suivant = le precedent est applique : on acquitte
        let p = Self::point(r);
        self.commit(r, p)?;
        r.boundary = true;
        let h = frame::read_header(&mut SegReader { s: self, r })?;
        r.content_left = h.content_len();
        Ok(h)
    }

    fn copy_content(&self, h: &Header, dst: Option<&mut dyn Write>) -> io::Result<()> {
        let mut g = lock(&self.recv);
        let r = &mut *g;
        let n = r.content_left;
        r.content_left = 0;
        frame::copy_content(&mut SegReader { s: self, r }, dst, n, &h.rel_path)
    }

    /// Scelle le lot en cours, depose ce qui peut l'etre, publie l'acquittement.
    fn close(&self) {
        if self.close_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.closed.store(true, Ordering::SeqCst);
        self.stop_send.store(true, Ordering::SeqCst);
        self.recv_wake.1.notify_all();
        {
            let mut o = lock(&self.out);
            if let Err(e) = self.seal_open(&mut o, false) {
                crate::log!("{}: scellement final impossible ({e})", self.tag());
            }
        }
        self.wake_pump();
        if let Some(t) = lock(&self.pump_thread).take() {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
        self.pump_once(true);
    }

    fn interactive(&self) -> bool {
        false
    }

    fn channel(&self) -> String {
        self.store.id().to_string()
    }

    fn fatal_error(&self) -> String {
        lock(&self.fatal).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{BASE_UNKNOWN, OP_FILE};
    use crate::store::DirRelayStore;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cot-mb-{tag}-{}-{}",
            std::process::id(),
            util::random_u64()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_and_acks() {
        assert_eq!(lot_name(42), "000042.lot");
        assert_eq!(lot_seq("000042.lot"), 42);
        assert_eq!(lot_seq("42.lot"), -1);
        assert_eq!(lot_seq("000042.lot.part"), -1);
        assert_eq!(safe_name("a/b:c. "), "a_b_c_");
        let p = Pos {
            sid: -5,
            seq: 3,
            off: 17,
        };
        assert_eq!(parse_ack(ack_line(p).as_bytes()), Some(p));
        assert_eq!(direction("hub"), "hub-vers-client");
    }

    fn frame(name: &str, data: &[u8]) -> Header {
        Header {
            op: OP_FILE,
            rel_path: name.into(),
            size: data.len() as i64,
            mod_time: 1,
            hash: 2,
            base: BASE_UNKNOWN,
        }
    }

    #[test]
    fn two_sessions_exchange_frames_through_a_folder() {
        let relay = tmpdir("relais");
        let key = crypto::derive("SECRET-DE-TEST").unwrap();
        let store: Arc<dyn RelayStore> = Arc::new(DirRelayStore::new(relay.to_str().unwrap()));
        let mk = |side: &str, spool: &Path| {
            let o = Options {
                codec: Some(Codec::new(&key, "Projet", side)),
                flush_idle_ms: 50,
                ..Options::default()
            };
            MailboxSession::open("Projet", side, spool, Arc::clone(&store), o).unwrap()
        };
        let hub = mk("hub", &tmpdir("hub"));
        let cli = mk("client", &tmpdir("cli"));
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 7) as u8).collect();
        hub.send(&frame("a.txt", b"bonjour"), &mut &b"bonjour"[..])
            .unwrap();
        hub.send(&frame("gros.bin", &big), &mut &big[..]).unwrap();
        let h1 = cli.recv_header().unwrap();
        let mut got = Vec::new();
        cli.copy_content(&h1, Some(&mut got)).unwrap();
        assert_eq!(
            (h1.rel_path.as_str(), got.as_slice()),
            ("a.txt", &b"bonjour"[..])
        );
        let h2 = cli.recv_header().unwrap();
        let mut got2 = Vec::new();
        cli.copy_content(&h2, Some(&mut got2)).unwrap();
        assert_eq!(got2, big);
        hub.close();
        cli.close();
    }
}
