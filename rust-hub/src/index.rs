//! Index de reference et hachage du contenu.
//!
//! Le hash est un CRC-32C (polynome de Castagnoli), exactement comme
//! `java.util.zip.CRC32C` cote client Java : `getValue()` rend la valeur finale
//! sur 32 bits non signes, donc toujours dans [0, 2^32) une fois stockee en i64.
//! Cette compatibilite est INDISPENSABLE : les manifestes echangent ces hash et
//! les deux pairs comparent `mine.hash == their.hash`. Un calcul different ferait
//! diverger chaque fichier a l'infini.

// Quelques methodes de l'index ne servent qu'aux jalons suivants (is_empty,
// save_if_dirty, contains) mais font partie de son API.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// --- CRC-32C ---------------------------------------------------------------

/// Polynome de Castagnoli, forme reflechie (identique a la CRC32C du JDK).
const POLY: u32 = 0x82F6_3B78;

fn table() -> &'static [u32; 256] {
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        let mut i = 0usize;
        while i < 256 {
            let mut crc = i as u32;
            let mut j = 0;
            while j < 8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ POLY
                } else {
                    crc >> 1
                };
                j += 1;
            }
            t[i] = crc;
            i += 1;
        }
        t
    })
}

/// Etat CRC-32C mutable (init 0xFFFFFFFF, XOR final 0xFFFFFFFF).
pub struct Crc32c {
    state: u32,
}

impl Crc32c {
    pub fn new() -> Crc32c {
        Crc32c { state: 0xFFFF_FFFF }
    }
    pub fn update(&mut self, buf: &[u8]) {
        let t = table();
        let mut c = self.state;
        for &b in buf {
            c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
        self.state = c;
    }
    /// Valeur finale, comme `CRC32C.getValue()` (32 bits non signes).
    pub fn value(&self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

impl Default for Crc32c {
    fn default() -> Self {
        Crc32c::new()
    }
}

/// CRC-32C d'un contenu en memoire (valeur finale 32 bits non signee).
pub fn crc32c(b: &[u8]) -> u32 {
    let mut c = Crc32c::new();
    c.update(b);
    c.value()
}

/// CRC-32C de tout le contenu du fichier, rendu en i64 (toujours >= 0).
pub fn hash_file(p: &Path) -> io::Result<i64> {
    hash_prefix(p, i64::MAX)
}

/// CRC-32C des `len` PREMIERS octets (meme calcul que `hash_file`). Borne
/// l'empreinte a la taille reellement envoyee pour un journal qui grossit.
pub fn hash_prefix(p: &Path, len: i64) -> io::Result<i64> {
    let mut crc = Crc32c::new();
    let mut f = File::open(p)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut remaining = if len < 0 { 0 } else { len as u64 };
    while remaining > 0 {
        let want = (buf.len() as u64).min(remaining) as usize;
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            break; // fichier raccourci entre-temps : on hache ce qui existe
        }
        crc.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(crc.value() as i64)
}

// --- Index -----------------------------------------------------------------

/// Etat du contenu "en phase" avec le pair pour un chemin donne.
#[derive(Debug, Clone, Copy)]
pub struct State {
    pub hash: i64,
    pub mtime: i64, // epoch millis
    pub size: i64,
}

impl State {
    pub fn new(hash: i64, mtime: i64, size: i64) -> State {
        State { hash, mtime, size }
    }
}

/// Index de reference, persiste en TSV dans `<dir>/.cotransfert/index.tsv`.
/// La synchronisation entre threads est assuree par l'appelant (verrou "gate").
pub struct Index {
    map: HashMap<String, State>,
    file: PathBuf,
    dirty: bool,
}

impl Index {
    pub fn new(sync_dir: &Path) -> Index {
        Index {
            map: HashMap::new(),
            file: sync_dir.join(".cotransfert").join("index.tsv"),
            dirty: false,
        }
    }

    pub fn get(&self, rel: &str) -> Option<State> {
        self.map.get(rel).copied()
    }
    pub fn put(&mut self, rel: &str, s: State) {
        self.map.insert(rel.to_string(), s);
        self.dirty = true;
    }
    pub fn remove(&mut self, rel: &str) {
        if self.map.remove(rel).is_some() {
            self.dirty = true;
        }
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn contains(&self, rel: &str) -> bool {
        self.map.contains_key(rel)
    }
    pub fn iter(&self) -> impl Iterator<Item = (&String, &State)> {
        self.map.iter()
    }
    pub fn keys(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    pub fn load(&mut self) {
        self.map.clear();
        self.dirty = false;
        if !self.file.exists() {
            return;
        }
        match File::open(&self.file) {
            Ok(f) => {
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if let Some(s) = parse_tsv_line(&line) {
                        self.map.insert(s.0, s.1);
                    }
                }
            }
            Err(e) => crate::log!("index: lecture impossible ({e}), on repart a vide"),
        }
    }

    pub fn save_if_dirty(&mut self) {
        if self.dirty {
            self.save();
        }
    }

    pub fn save(&mut self) {
        self.dirty = false;
        if let Err(e) = self.try_save() {
            crate::log!("index: sauvegarde impossible ({e})");
        }
    }

    fn try_save(&self) -> io::Result<()> {
        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.file.with_extension("tsv.tmp");
        {
            let mut w = io::BufWriter::new(File::create(&tmp)?);
            for (rel, s) in &self.map {
                writeln!(w, "{}\t{}\t{}\t{}", s.hash, s.mtime, s.size, rel)?;
            }
            w.flush()?;
        }
        crate::util::move_atomic(&tmp, &self.file)
    }
}

/// `hash \t mtime \t size \t rel` (rel peut contenir des espaces, jamais de tab).
fn parse_tsv_line(line: &str) -> Option<(String, State)> {
    let mut it = line.splitn(4, '\t');
    let hash = it.next()?.parse().ok()?;
    let mtime = it.next()?.parse().ok()?;
    let size = it.next()?.parse().ok()?;
    let rel = it.next()?;
    if rel.is_empty() {
        return None;
    }
    Some((rel.to_string(), State::new(hash, mtime, size)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vecteur de reference universel du CRC-32C : prouve l'identite avec le JDK.
    #[test]
    fn crc32c_test_vector() {
        let mut c = Crc32c::new();
        c.update(b"123456789");
        assert_eq!(c.value(), 0xE306_9283);
    }

    #[test]
    fn crc32c_incremental_equals_oneshot() {
        let data = b"CoTransfert: ete, cle, valise";
        let mut whole = Crc32c::new();
        whole.update(data);
        let mut split = Crc32c::new();
        split.update(&data[..7]);
        split.update(&data[7..]);
        assert_eq!(whole.value(), split.value());
    }

    #[test]
    fn index_tsv_round_trip() {
        let dir = std::env::temp_dir().join(format!("cot-idx-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".cotransfert")).unwrap();
        let mut a = Index::new(&dir);
        a.put("sous/fichier a espaces.txt", State::new(42, 1000, 7));
        a.put("autre.bin", State::new(0xFFFF_FFFF, 2000, 0));
        a.save();

        let mut b = Index::new(&dir);
        b.load();
        let s = b.get("sous/fichier a espaces.txt").unwrap();
        assert_eq!((s.hash, s.mtime, s.size), (42, 1000, 7));
        assert!(b.contains("autre.bin"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
