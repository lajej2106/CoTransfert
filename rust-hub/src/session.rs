//! Session : un flux ORDONNE et FIABLE de cadres dans chaque sens (contrat de
//! `Transfer.Session` cote Java). Le moteur ne connait que ce trait ; deux
//! implementations : `TcpSession` (lien direct, en clair ou chiffre) et
//! `MailboxSession` (canaux par lots : drime, disque).

use crate::crypto::{self, Key};
use crate::frame::{self, Header};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub trait Session: Send + Sync {
    /// Ecrit l'en-tete puis streame `h.size` octets depuis `src`. Sur pour plusieurs threads.
    fn send(&self, h: &Header, src: &mut dyn Read) -> io::Result<()>;
    /// Prochain en-tete (bloquant). Une erreur signifie la fin de session.
    fn recv_header(&self) -> io::Result<Header>;
    /// Consomme exactement le contenu du dernier en-tete vers `dst` (None = jeter).
    fn copy_content(&self, h: &Header, dst: Option<&mut dyn Write>) -> io::Result<()>;
    fn close(&self);
    /// false = transport asynchrone a forte latence (lots).
    fn interactive(&self) -> bool {
        true
    }
    fn channel(&self) -> String {
        "direct".into()
    }
    /// Cause en langage courant de la derniere erreur fatale ("" si aucune).
    fn fatal_error(&self) -> String {
        String::new()
    }
}

/// Cadre de controle sans contenu.
pub fn send_control(s: &dyn Session, h: &Header) -> io::Result<()> {
    s.send(h, &mut io::empty())
}

struct Recv {
    r: Box<dyn Read + Send>,
    /// Octets deja lus pour la verification "COTS" et rendus au flux.
    pushed: Vec<u8>,
    left: u64,
    check_plain: bool,
}

impl Read for Recv {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.pushed.is_empty() {
            let n = buf.len().min(self.pushed.len());
            buf[..n].copy_from_slice(&self.pushed[..n]);
            self.pushed.drain(..n);
            return Ok(n);
        }
        self.r.read(buf)
    }
}

/// Lien direct : une connexion TCP full-duplex, en clair ou chiffree.
pub struct TcpSession {
    sock: TcpStream,
    recv: Mutex<Recv>,
    send: Mutex<Box<dyn Write + Send>>,
    closed: AtomicBool,
}

pub const FIX_SECRET: &str = "definir le meme secret= dans cotransfert.conf sur les deux postes";
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

impl TcpSession {
    /// Ouvre la session sur une socket connectee : en clair sans cle (le pair doit
    /// etre sur la boucle locale ou un lien local), sinon apres la poignee de main.
    pub fn establish(sock: TcpStream, key: Option<&Key>, hub: bool) -> io::Result<TcpSession> {
        tune(&sock);
        let peer = sock.peer_addr()?;
        match key {
            None => {
                if crypto::requires_secret(peer.ip()) {
                    let _ = sock.shutdown(Shutdown::Both);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("session en clair refusee avec {peer} (hors lien direct, chiffrement obligatoire) -> {FIX_SECRET}"),
                    ));
                }
                let r = BufReader::with_capacity(frame::COPY_BUF, sock.try_clone()?);
                let w = BufWriter::with_capacity(frame::COPY_BUF, sock.try_clone()?);
                Ok(TcpSession::new(sock, Box::new(r), Box::new(w), true))
            }
            Some(k) => {
                sock.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
                let r = BufReader::with_capacity(4 * (crypto::REC_PLAIN + 20), sock.try_clone()?);
                let w = BufWriter::with_capacity(crypto::REC_PLAIN + 64, sock.try_clone()?);
                let (sr, sw) = crypto::handshake(k, hub, r, w).map_err(|e| {
                    let _ = sock.shutdown(Shutdown::Both);
                    io::Error::new(
                        e.kind(),
                        format!("session chiffree avec {peer} refusee : {e} -> {FIX_SECRET}"),
                    )
                })?;
                sock.set_read_timeout(None)?;
                Ok(TcpSession::new(sock, Box::new(sr), Box::new(sw), false))
            }
        }
    }

    fn new(
        sock: TcpStream,
        r: Box<dyn Read + Send>,
        w: Box<dyn Write + Send>,
        check_plain: bool,
    ) -> TcpSession {
        TcpSession {
            sock,
            recv: Mutex::new(Recv {
                r,
                pushed: Vec::new(),
                left: 0,
                check_plain,
            }),
            send: Mutex::new(w),
            closed: AtomicBool::new(false),
        }
    }

    // --- Flux brut : le lien clavier-souris, apres son cadre d'ouverture --------

    /// Delai de silence au-dela duquel une lecture echoue.
    pub fn set_read_timeout(&self, d: Duration) -> io::Result<()> {
        self.sock.set_read_timeout(Some(d))
    }

    pub fn read_raw(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut g = self.recv.lock().unwrap_or_else(|e| e.into_inner());
        g.read(buf)
    }

    /// Ecrit et envoie tout de suite.
    pub fn write_raw(&self, bytes: &[u8]) -> io::Result<()> {
        let mut w = self.send.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(bytes)?;
        w.flush()
    }
}

/// Keepalive TCP (detection d'un pair disparu sans fermeture) et tampons larges.
pub fn tune(sock: &TcpStream) {
    let _ = sock.set_nodelay(true);
    let s = socket2::SockRef::from(sock);
    let _ = s.set_send_buffer_size(8 << 20);
    let _ = s.set_recv_buffer_size(8 << 20);
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = s.set_tcp_keepalive(&ka);
}

impl Session for TcpSession {
    fn send(&self, h: &Header, src: &mut dyn Read) -> io::Result<()> {
        let mut w = self.send.lock().unwrap_or_else(|e| e.into_inner());
        let r = frame::write_frame(&mut *w, h, src).and_then(|_| w.flush());
        if r.is_err() {
            // un cadre partiel est peut-etre parti : le flux n'est plus parsable
            drop(w);
            self.close();
        }
        r
    }

    fn recv_header(&self) -> io::Result<Header> {
        let mut g = self.recv.lock().unwrap_or_else(|e| e.into_inner());
        if g.left > 0 {
            let left = g.left;
            frame::copy_content(&mut *g, None, left, "contenu non lu")?;
            g.left = 0;
        }
        if g.check_plain {
            // aucun cadre en clair ne commence par "COTS" (op invalide)
            g.check_plain = false;
            let mut head = [0u8; 4];
            g.r.read_exact(&mut head)?;
            if crypto::is_handshake_magic(&head) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("le pair exige une session chiffree -> {FIX_SECRET}"),
                ));
            }
            g.pushed.extend_from_slice(&head);
        }
        let h = frame::read_header(&mut *g)?;
        g.left = h.content_len();
        Ok(h)
    }

    fn copy_content(&self, h: &Header, dst: Option<&mut dyn Write>) -> io::Result<()> {
        let mut g = self.recv.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.left;
        g.left = 0;
        frame::copy_content(&mut *g, dst, n, &h.rel_path)
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.sock.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for TcpSession {
    fn drop(&mut self) {
        self.close();
    }
}
