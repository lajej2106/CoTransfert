//! Serialisation des cadres, compatible bit pour bit avec le client Java
//! (`cotransfert.Transfer`). Toutes les valeurs multi-octets sont en big-endian,
//! comme `java.io.DataOutputStream`.
//!
//! Trame : [op:u8][pathLen:u16][path:UTF-8][size:i64][modTime:i64][hash:i64][base:i64][contenu]
//! Le contenu (size octets) n'est present que si size > 0.
//!
//! Ce module est volontairement sans dependance externe (std uniquement).

// Surface de protocole complete : certaines op/constructeurs ne sont pas encore
// consommes par le hub (jalons suivants), mais font partie du contrat.
#![allow(dead_code)]

use std::io::{self, Read, Write};

// --- Operations (identiques a Transfer.OP_*) --------------------------------
// L'ensemble complet est defini pour fidelite au protocole ; certaines op ne
// sont pas encore traitees par le hub (jalons suivants) mais doivent exister.
pub const OP_FILE: u8 = 1; // contenu de fichier
pub const OP_DELETE: u8 = 2; // suppression (pas de contenu)
pub const OP_PING: u8 = 3; // keep-alive / controle
pub const OP_MANIFEST: u8 = 4; // manifeste initial (reserve ; voir note Transfer)
pub const OP_HELLO: u8 = 5; // 1er cadre : nom du dossier, version dans `hash`
pub const OP_STATUS: u8 = 6; // remontee d'etat
pub const OP_RESOLVED: u8 = 7; // resolution explicite de conflit
pub const OP_RESOLVED_ACK: u8 = 8; // accuse de reception d'une resolution
pub const OP_KM: u8 = 9; // connexion dediee clavier-souris

/// Version du protocole de cadres, annoncee dans le champ `hash` du HELLO.
pub const PROTO_VERSION: i64 = 2;

/// Cadre "pret" du hub : OP_PING portant ce chemin (octet NUL, impossible pour un
/// vrai fichier ; identique a `Transfer.READY_PATH`). `hash` dit qui arbitre.
pub const READY_PATH: &str = "\u{0000}PRET";
pub const READY_MASTER: i64 = 1;
pub const READY_SLAVE: i64 = 2;

/// `base` : l'emetteur ne sait pas ce que le pair possede.
pub const BASE_UNKNOWN: i64 = i64::MIN;
/// `base` : l'emetteur pense que le pair N'A PAS ce fichier.
pub const BASE_ABSENT: i64 = -1;

/// Taille des blocs applicatifs (4 Mio), comme `Transfer.COPY_BUF`.
pub const COPY_BUF: usize = 4 << 20;

/// En-tete d'un cadre (le contenu, s'il existe, se lit/ecrit separement en flux).
#[derive(Debug, Clone)]
pub struct Header {
    pub op: u8,
    pub rel_path: String,
    pub size: i64,
    pub mod_time: i64, // epoch millis
    pub hash: i64,     // signature contenu (anti-boucle) ; PROTO_VERSION pour HELLO
    pub base: i64,     // version supposee chez le pair (BASE_* sinon)
}

impl Header {
    /// Cadre de controle sans contenu (PING, DELETE, HELLO...).
    pub fn control(op: u8, rel_path: impl Into<String>) -> Header {
        Header {
            op,
            rel_path: rel_path.into(),
            size: 0,
            mod_time: 0,
            hash: 0,
            base: BASE_UNKNOWN,
        }
    }

    /// Nombre d'octets de contenu attendus (0 si le cadre n'en a pas).
    pub fn content_len(&self) -> u64 {
        if self.size > 0 {
            self.size as u64
        } else {
            0
        }
    }
}

/// Lit un en-tete depuis `r`. Rend `UnexpectedEof` quand le flux est clos entre
/// deux cadres (fin de session normale).
pub fn read_header<R: Read>(r: &mut R) -> io::Result<Header> {
    let op = read_u8(r)?;
    let path_len = read_u16(r)? as usize;
    let mut path = vec![0u8; path_len];
    r.read_exact(&mut path)?;
    // Meme tolerance que `new String(bytes, "UTF-8")` cote Java.
    let rel_path = String::from_utf8_lossy(&path).into_owned();
    Ok(Header {
        op,
        rel_path,
        size: read_i64(r)?,
        mod_time: read_i64(r)?,
        hash: read_i64(r)?,
        base: read_i64(r)?,
    })
}

/// Ecrit l'en-tete puis, si `size > 0`, streame `size` octets depuis `src`.
/// Ne flushe pas (l'appelant decide quand vider le tampon).
pub fn write_frame<W: Write, R: Read + ?Sized>(
    w: &mut W,
    h: &Header,
    src: &mut R,
) -> io::Result<()> {
    let path = h.rel_path.as_bytes();
    if path.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "chemin trop long (> 65535 octets)",
        ));
    }
    w.write_all(&[h.op])?;
    w.write_all(&(path.len() as u16).to_be_bytes())?;
    w.write_all(path)?;
    w.write_all(&h.size.to_be_bytes())?;
    w.write_all(&h.mod_time.to_be_bytes())?;
    w.write_all(&h.hash.to_be_bytes())?;
    w.write_all(&h.base.to_be_bytes())?;
    let n = h.content_len();
    if n > 0 {
        copy_stream(src, Some(w), n, &h.rel_path)?;
    }
    Ok(())
}

/// Consomme exactement `remaining` octets de `src`. Les ecrit dans `dst` si
/// present, sinon les jette. Utilise pour vider le contenu d'un cadre.
pub fn copy_content<R: Read + ?Sized>(
    src: &mut R,
    dst: Option<&mut dyn Write>,
    remaining: u64,
    what: &str,
) -> io::Result<()> {
    copy_stream(src, dst, remaining, what)
}

fn copy_stream<R: Read + ?Sized>(
    src: &mut R,
    mut dst: Option<&mut dyn Write>,
    mut remaining: u64,
    what: &str,
) -> io::Result<()> {
    if remaining == 0 {
        return Ok(());
    }
    let cap = (COPY_BUF as u64).min(remaining).max(1) as usize;
    let mut buf = vec![0u8; cap];
    while remaining > 0 {
        let want = (buf.len() as u64).min(remaining) as usize;
        let n = src.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("flux coupe pendant: {what}"),
            ));
        }
        if let Some(w) = dst.as_deref_mut() {
            w.write_all(&buf[..n])?;
        }
        remaining -= n as u64;
    }
    Ok(())
}

fn read_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16<R: Read>(r: &mut R) -> io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_i64<R: Read>(r: &mut R) -> io::Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_be_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Un cadre ecrit puis relu doit rendre les memes champs et le meme contenu
    /// (verifie aussi le cadrage big-endian attendu par le client Java).
    #[test]
    fn round_trip_file_frame() {
        let payload = b"des accents: ete, cle, valise".to_vec();
        let h = Header {
            op: OP_FILE,
            rel_path: "MonProjet/sous-dossier/fichier a espaces.txt".to_string(),
            size: payload.len() as i64,
            mod_time: 1_765_000_000_000,
            hash: 0x0123_4567_89ab_cdef,
            base: BASE_ABSENT,
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &h, &mut Cursor::new(payload.clone())).unwrap();

        // Cadrage attendu : 1 + 2 + path + 4*8 + contenu.
        let path_len = h.rel_path.len();
        assert_eq!(wire.len(), 1 + 2 + path_len + 32 + payload.len());

        let mut r = Cursor::new(wire);
        let back = read_header(&mut r).unwrap();
        assert_eq!(back.op, h.op);
        assert_eq!(back.rel_path, h.rel_path);
        assert_eq!(back.size, h.size);
        assert_eq!(back.mod_time, h.mod_time);
        assert_eq!(back.hash, h.hash);
        assert_eq!(back.base, h.base);

        let mut got = Vec::new();
        copy_content(&mut r, Some(&mut got), back.content_len(), &back.rel_path).unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn hello_carries_proto_version_in_hash() {
        let h = Header::control(OP_HELLO, "MonProjet");
        let h = Header {
            hash: PROTO_VERSION,
            ..h
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &h, &mut Cursor::new(Vec::new())).unwrap();
        let back = read_header(&mut Cursor::new(wire)).unwrap();
        assert_eq!(back.op, OP_HELLO);
        assert_eq!(back.hash, PROTO_VERSION);
        assert_eq!(back.content_len(), 0);
    }
}
