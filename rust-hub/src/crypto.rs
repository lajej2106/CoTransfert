//! Secret partage : authentification du pair et chiffrement, compatible bit pour
//! bit avec `cotransfert.Crypto` (Java).
//!
//! - `derive` : secret texte -> cle maitre (PBKDF2-HMAC-SHA256, 600 000 tours,
//!   sel fixe "CoTransfert/secret/v1"), puis cles "seal" et "tcp" par HMAC.
//! - `seal`/`open` : AES-256-GCM par segment autonome (lots des canaux asynchrones,
//!   fichiers de mise a jour). Format [version:1][alea:16][chiffre+tag].
//! - `handshake` : session TCP chiffree (X25519 ephemere + preuves), puis flux
//!   d'enregistrements [longueur:4][chiffre+tag:16].
//!
//! Regle : ni le secret ni aucun materiel de cle ne sont jamais journalises.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::{self, Read, Write};
use std::net::IpAddr;

pub const TAG_LEN: usize = 16;
const KDF_SALT: &[u8] = b"CoTransfert/secret/v1";
pub const KDF_ITERATIONS: u32 = 600_000;

/// Cle opaque derivee du secret partage.
#[derive(Clone)]
pub struct Key {
    seal_key: [u8; 32],
    tcp_key: [u8; 32],
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key[masquee]")
    }
}

pub fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepte toute taille de cle");
    for p in parts {
        mac.update(p);
    }
    let out = mac.finalize().into_bytes();
    let mut r = [0u8; 32];
    r.copy_from_slice(&out);
    r
}

/// Secret vide (apres retrait des espaces de bord) : pas de chiffrement.
pub fn derive(secret: &str) -> Option<Key> {
    let s = secret.trim();
    if s.is_empty() {
        return None;
    }
    let mut master = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(s.as_bytes(), KDF_SALT, KDF_ITERATIONS, &mut master);
    let k = Key {
        seal_key: hmac(&master, &[b"CoTransfert seal v1"]),
        tcp_key: hmac(&master, &[b"CoTransfert tcp v1"]),
    };
    master.fill(0);
    Some(k)
}

/// Nonce GCM : 4 octets nuls puis le compteur big-endian sur 8 octets.
fn nonce(seq: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&seq.to_be_bytes());
    n
}

fn gcm(key: &[u8; 32]) -> Aes256Gcm {
    <Aes256Gcm as KeyInit>::new_from_slice(key).expect("cle AES-256")
}

#[cfg(test)]
fn gcm_seal(key: &[u8; 32], seq: u64, aad: &[u8], plain: &[u8]) -> io::Result<Vec<u8>> {
    let n = nonce(seq);
    gcm(key)
        .encrypt(&n.into(), Payload { msg: plain, aad })
        .map_err(|_| io::Error::other("chiffrement impossible"))
}

fn gcm_open(key: &[u8; 32], seq: u64, aad: &[u8], ct: &[u8]) -> Option<Vec<u8>> {
    let n = nonce(seq);
    gcm(key).decrypt(&n.into(), Payload { msg: ct, aad }).ok()
}

// --- Segments autonomes ------------------------------------------------------

const SEAL_VERSION: u8 = 1;
const SEAL_SALT_LEN: usize = 16;
pub const SEAL_OVERHEAD: usize = 1 + SEAL_SALT_LEN + TAG_LEN;

#[cfg(test)]
pub fn seal(k: &Key, seq: u64, aad: &[u8], plain: &[u8]) -> io::Result<Vec<u8>> {
    let mut head = [0u8; 1 + SEAL_SALT_LEN];
    head[0] = SEAL_VERSION;
    head[1..].copy_from_slice(&crate::util::random_bytes::<SEAL_SALT_LEN>());
    let seg_key = hmac(&k.seal_key, &[&head]);
    let ct = gcm_seal(&seg_key, seq, aad, plain)?;
    let mut out = Vec::with_capacity(head.len() + ct.len());
    out.extend_from_slice(&head);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Erreur si le segment n'est pas authentique (secret, seq, aad ou contenu differents).
pub fn open(k: &Key, seq: u64, aad: &[u8], sealed: &[u8]) -> io::Result<Vec<u8>> {
    if sealed.len() < SEAL_OVERHEAD {
        return Err(io::Error::other("segment chiffre tronque"));
    }
    if sealed[0] != SEAL_VERSION {
        return Err(io::Error::other("segment chiffre de version inconnue"));
    }
    let head = &sealed[..1 + SEAL_SALT_LEN];
    let seg_key = hmac(&k.seal_key, &[head]);
    gcm_open(&seg_key, seq, aad, &sealed[head.len()..]).ok_or_else(|| {
        io::Error::other("segment chiffre invalide (secret partage incorrect ou donnees alterees)")
    })
}

// --- Politique ---------------------------------------------------------------

/// Vrai = interdit de parler a cette adresse sans secret : tout ce qui n'est ni
/// boucle locale ni lien local (169.254/16, fe80::/10).
pub fn requires_secret(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_link_local()),
        IpAddr::V6(v6) => {
            if let Some(m) = v6.to_ipv4_mapped() {
                return !(m.is_loopback() || m.is_link_local());
            }
            !(v6.is_loopback() || (v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

const SECRET_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Secret aleatoire lisible : 4 groupes de 5 caracteres (100 bits).
pub fn generate_secret() -> String {
    let rnd = crate::util::random_bytes::<20>();
    let mut s = String::with_capacity(23);
    for (i, b) in rnd.iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            s.push('-');
        }
        s.push(SECRET_ALPHABET[(*b as usize) % 32] as char);
    }
    s
}

// --- Session TCP chiffree ----------------------------------------------------

pub const HS_MAGIC: &[u8; 4] = b"COTS";
const HS_VERSION: u8 = 1;
const HS_NONCE_LEN: usize = 16;
/// Cle publique X25519 encodee X.509 (SubjectPublicKeyInfo), comme `getEncoded()` du JDK.
const X25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x03, 0x21, 0x00,
];
const X25519_X509_LEN: usize = 44;
const HS_HELLO_LEN: usize = 4 + 1 + HS_NONCE_LEN + X25519_X509_LEN;
const ALERT: u32 = 0xFFFF_FFFF;
/// Clair maximal par enregistrement (64 Kio, comme le Java).
pub const REC_PLAIN: usize = 64 << 10;

pub fn is_handshake_magic(b: &[u8]) -> bool {
    b.len() >= 4 && &b[..4] == HS_MAGIC
}

/// Poignee de main sur des flux bruts (l'appelant pose le delai de lecture).
/// Rend les flux chiffres (lecture, ecriture).
pub fn handshake<R: Read, W: Write>(
    k: &Key,
    hub: bool,
    mut raw_in: R,
    mut raw_out: W,
) -> io::Result<(SealedReader<R>, SealedWriter<W>)> {
    let secret = x25519_dalek::StaticSecret::from(crate::util::random_bytes::<32>());
    let public = x25519_dalek::PublicKey::from(&secret);
    let mut mine = [0u8; HS_HELLO_LEN];
    mine[..4].copy_from_slice(HS_MAGIC);
    mine[4] = HS_VERSION;
    mine[5..5 + HS_NONCE_LEN].copy_from_slice(&crate::util::random_bytes::<HS_NONCE_LEN>());
    mine[5 + HS_NONCE_LEN..5 + HS_NONCE_LEN + 12].copy_from_slice(&X25519_SPKI_PREFIX);
    mine[5 + HS_NONCE_LEN + 12..].copy_from_slice(public.as_bytes());
    raw_out.write_all(&mine)?;
    raw_out.flush()?;

    let mut theirs = [0u8; HS_HELLO_LEN];
    read_hs(
        &mut raw_in,
        &mut theirs[..4],
        "le pair n'attend pas de session chiffree ?",
    )?;
    if !is_handshake_magic(&theirs) {
        return Err(io::Error::other(
            "le pair n'ouvre pas de session chiffree (secret absent de son cotransfert.conf ?)",
        ));
    }
    read_hs(
        &mut raw_in,
        &mut theirs[4..],
        "le pair n'attend pas de session chiffree ?",
    )?;
    if theirs[4] != HS_VERSION {
        return Err(io::Error::other(
            "version de chiffrement differente chez le pair (mettre a jour les deux postes)",
        ));
    }
    let spki = &theirs[5 + HS_NONCE_LEN..];
    if spki[..12] != X25519_SPKI_PREFIX {
        return Err(io::Error::other(
            "poignee de main chiffree invalide (cle publique)",
        ));
    }
    let mut peer_pub = [0u8; 32];
    peer_pub.copy_from_slice(&spki[12..]);
    let dh = secret.diffie_hellman(&x25519_dalek::PublicKey::from(peer_pub));

    let (hello_client, hello_hub) = if hub {
        (&theirs[..], &mine[..])
    } else {
        (&mine[..], &theirs[..])
    };
    let mut prk = hmac(
        &k.tcp_key,
        &[
            b"CoTransfert session v1",
            hello_client,
            hello_hub,
            dh.as_bytes(),
        ],
    );
    let c2h = hmac(&prk, &[b"c2h"]);
    let h2c = hmac(&prk, &[b"h2c"]);
    prk.fill(0);

    let mut sin = SealedReader::new(raw_in, if hub { c2h } else { h2c });
    let mut sout = SealedWriter::new(raw_out, if hub { h2c } else { c2h });
    if hub {
        sout.write_all(b"COTS-OK-HUB")?;
        sout.flush()?;
        expect_proof(&mut sin, b"COTS-OK-CLIENT", &mut sout)?;
    } else {
        expect_proof(&mut sin, b"COTS-OK-HUB", &mut sout)?;
        sout.write_all(b"COTS-OK-CLIENT")?;
        sout.flush()?;
    }
    Ok((sin, sout))
}

fn read_hs<R: Read>(r: &mut R, buf: &mut [u8], hint: &str) -> io::Result<()> {
    r.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => io::Error::other(format!(
            "connexion fermee pendant la poignee de main ({hint})"
        )),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::other(format!(
            "pas de reponse a la poignee de main chiffree ({hint})"
        )),
        _ => e,
    })
}

fn expect_proof<R: Read, W: Write>(
    sin: &mut SealedReader<R>,
    expected: &[u8],
    sout: &mut SealedWriter<W>,
) -> io::Result<()> {
    let mut got = vec![0u8; expected.len()];
    match sin.read_exact(&mut got) {
        Ok(()) if got == expected => Ok(()),
        Ok(()) => {
            // previent le pair en clair : il journalise et ferme sans attendre son delai
            let _ = sout.inner_mut().write_all(&ALERT.to_be_bytes());
            let _ = sout.inner_mut().flush();
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "secret partage incorrect",
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if e.to_string().contains("refuse par le pair") {
                Err(e)
            } else {
                let _ = sout.inner_mut().write_all(&ALERT.to_be_bytes());
                let _ = sout.inner_mut().flush();
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "secret partage incorrect",
                ))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(io::Error::other(
            "connexion fermee pendant la poignee de main (secret partage incorrect ?)",
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Err(io::Error::other("poignee de main chiffree sans reponse"))
        }
        Err(e) => Err(e),
    }
}

/// Emission : decoupe le flux en enregistrements AES-GCM.
pub struct SealedWriter<W: Write> {
    out: W,
    cipher: Aes256Gcm,
    plain: Vec<u8>,
    seq: u64,
    broken: bool,
}

impl<W: Write> SealedWriter<W> {
    fn new(out: W, key: [u8; 32]) -> Self {
        SealedWriter {
            out,
            cipher: gcm(&key),
            plain: Vec::with_capacity(REC_PLAIN),
            seq: 0,
            broken: false,
        }
    }

    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.out
    }

    fn emit(&mut self, data: &[u8]) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other("flux chiffre ferme"));
        }
        let clen = (data.len() + TAG_LEN) as u32;
        let len = clen.to_be_bytes();
        let n = nonce(self.seq);
        self.seq += 1;
        let ct = self
            .cipher
            .encrypt(
                &n.into(),
                Payload {
                    msg: data,
                    aad: &len,
                },
            )
            .map_err(|_| {
                self.broken = true;
                io::Error::other("chiffrement impossible")
            })?;
        let mut rec = Vec::with_capacity(4 + ct.len());
        rec.extend_from_slice(&len);
        rec.extend_from_slice(&ct);
        self.out.write_all(&rec).inspect_err(|_| self.broken = true)
    }

    fn drain(&mut self) -> io::Result<()> {
        if !self.plain.is_empty() {
            let p = std::mem::take(&mut self.plain);
            let r = self.emit(&p);
            self.plain = p;
            self.plain.clear();
            r?;
        }
        Ok(())
    }
}

impl<W: Write> Write for SealedWriter<W> {
    fn write(&mut self, mut b: &[u8]) -> io::Result<usize> {
        let total = b.len();
        while !b.is_empty() {
            if self.plain.is_empty() && b.len() >= REC_PLAIN {
                self.emit(&b[..REC_PLAIN])?;
                b = &b[REC_PLAIN..];
                continue;
            }
            let n = b.len().min(REC_PLAIN - self.plain.len());
            self.plain.extend_from_slice(&b[..n]);
            b = &b[n..];
            if self.plain.len() == REC_PLAIN {
                self.drain()?;
            }
        }
        Ok(total)
    }

    /// Un petit cadre de controle part tout de suite : enregistrement partiel + flush.
    fn flush(&mut self) -> io::Result<()> {
        self.drain()?;
        self.out.flush()
    }
}

/// Reception : verifie et dechiffre les enregistrements. Toute alteration coupe la session.
pub struct SealedReader<R: Read> {
    inp: R,
    cipher: Aes256Gcm,
    plain: Vec<u8>,
    pos: usize,
    seq: u64,
    eof: bool,
    broken: bool,
}

impl<R: Read> SealedReader<R> {
    fn new(inp: R, key: [u8; 32]) -> Self {
        SealedReader {
            inp,
            cipher: gcm(&key),
            plain: Vec::new(),
            pos: 0,
            seq: 0,
            eof: false,
            broken: false,
        }
    }

    fn fill(&mut self) -> io::Result<bool> {
        if self.broken {
            return Err(io::Error::other("flux chiffre invalide"));
        }
        loop {
            if self.eof {
                return Ok(false);
            }
            let mut len = [0u8; 4];
            let n = self.inp.read(&mut len[..1])?;
            if n == 0 {
                self.eof = true;
                return Ok(false);
            }
            self.inp.read_exact(&mut len[1..])?;
            let clen = u32::from_be_bytes(len);
            if clen == ALERT {
                self.broken = true;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "secret partage incorrect (refuse par le pair)",
                ));
            }
            if (clen as usize) < TAG_LEN || clen as usize > REC_PLAIN + TAG_LEN {
                self.broken = true;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "enregistrement chiffre invalide (flux altere ou secret partage incorrect)",
                ));
            }
            let mut ct = vec![0u8; clen as usize];
            self.inp.read_exact(&mut ct)?;
            let n = nonce(self.seq);
            self.seq += 1;
            match self.cipher.decrypt(
                &n.into(),
                Payload {
                    msg: &ct,
                    aad: &len,
                },
            ) {
                Ok(p) => {
                    self.plain = p;
                    self.pos = 0;
                    if !self.plain.is_empty() {
                        return Ok(true);
                    }
                }
                Err(_) => {
                    self.broken = true;
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "enregistrement chiffre invalide (flux altere ou secret partage incorrect)",
                    ));
                }
            }
        }
    }
}

impl<R: Read> Read for SealedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos == self.plain.len() && !self.fill()? {
            return Ok(0);
        }
        let n = buf.len().min(self.plain.len() - self.pos);
        buf[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    fn key() -> Key {
        Key {
            seal_key: [7u8; 32],
            tcp_key: [9u8; 32],
        }
    }

    #[test]
    fn seal_open_round_trip_and_tamper() {
        let k = key();
        let s = seal(&k, 42, b"aad", b"bonjour").unwrap();
        assert_eq!(s.len(), 7 + SEAL_OVERHEAD);
        assert_eq!(open(&k, 42, b"aad", &s).unwrap(), b"bonjour");
        assert!(open(&k, 43, b"aad", &s).is_err());
        assert!(open(&k, 42, b"autre", &s).is_err());
        let mut bad = s.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(open(&k, 42, b"aad", &bad).is_err());
    }

    #[test]
    fn policy_link_local_and_loopback_only() {
        assert!(!requires_secret(IpAddr::V4(Ipv4Addr::new(169, 254, 3, 4))));
        assert!(!requires_secret(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(requires_secret(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))));
        assert!(requires_secret("fd00::1".parse().unwrap()));
        assert!(!requires_secret("fe80::1".parse().unwrap()));
    }

    #[test]
    fn secret_format() {
        let s = generate_secret();
        assert_eq!(s.len(), 23);
        assert_eq!(s.matches('-').count(), 3);
    }

    #[test]
    fn handshake_and_records_both_ways() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let (mut r, mut w) = handshake(&key(), true, s.try_clone().unwrap(), s).unwrap();
            let mut buf = vec![0u8; 200_000];
            r.read_exact(&mut buf).unwrap();
            w.write_all(&buf[..10]).unwrap();
            w.flush().unwrap();
            buf
        });
        let c = TcpStream::connect(addr).unwrap();
        let (mut r, mut w) = handshake(&key(), false, c.try_clone().unwrap(), c).unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        w.write_all(&data).unwrap();
        w.flush().unwrap();
        let mut back = [0u8; 10];
        r.read_exact(&mut back).unwrap();
        assert_eq!(&back, &data[..10]);
        assert_eq!(t.join().unwrap(), data);
    }

    #[test]
    fn wrong_secret_is_refused() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            handshake(&key(), true, s.try_clone().unwrap(), s).map(|_| ())
        });
        let c = TcpStream::connect(addr).unwrap();
        let other = Key {
            seal_key: [1u8; 32],
            tcp_key: [2u8; 32],
        };
        assert!(handshake(&other, false, c.try_clone().unwrap(), c).is_err());
        assert!(t.join().unwrap().is_err());
    }
}
