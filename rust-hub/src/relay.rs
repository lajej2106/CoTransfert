//! Relais de fichiers entre DEUX clients : le hub ne fait que transmettre.
//!
//! Chaque client ouvre sa session vers le hub comme vers n'importe quel hub ; ce
//! que l'un envoie est recopie a l'autre, cadre par cadre, dans l'ordre. Rien
//! n'est ecrit sur le disque du hub : manifestes, contenus et suppressions ne font
//! que passer par sa memoire. La comparaison des dossiers, les index et les
//! conflits sont l'affaire des deux clients.
//!
//! Regles :
//!   - les deux clients d'une paire ont chacun leur nom (`root.<Nom>=<paire>`, la
//!     meme valeur pour les deux) ;
//!   - un client seul attend : rien n'est lu de lui au-dela d'un en-tete, donc rien
//!     n'est accepte qui ne pourrait pas etre transmis ;
//!   - quand les deux sont la, chacun recoit le cadre "pret" (`READY_PATH`) ; un
//!     client recent ne parcourt son dossier qu'a ce moment, un client plus ancien
//!     ignore ce cadre ;
//!   - des que l'un part, la session de l'autre est fermee : il se reconnecte et
//!     attend. Une session ne melange jamais deux connexions du meme client ;
//!   - un client qui annoncait son etat et se tait (`SILENCE`) est considere parti.

use crate::frame::{Header, OP_PING, OP_STATUS, READY_MASTER, READY_PATH, READY_SLAVE};
use crate::session::TcpSession;
use crate::status::{self, Link};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Au-dela, un cadre d'etat est transmis sans etre lu par le hub.
const STATUS_MAX: u64 = 64 << 10;
/// Un client annonce son etat toutes les 1,5 s : plus un octet pendant ce delai,
/// il a disparu sans fermer sa connexion (veille, reseau, tunnel).
const SILENCE: Duration = Duration::from_secs(60);

struct Slot {
    id: u64,
    session: Arc<TcpSession>,
    paired: bool,
}

/// Deux noms de dossier relies entre eux. Le premier de la configuration est le maitre.
pub struct Pair {
    names: [String; 2],
    slots: Mutex<[Option<Slot>; 2]>,
    changed: Condvar,
    next_id: AtomicU64,
    silence: Duration,
}

impl Pair {
    pub fn new(first: &str, second: &str) -> Pair {
        Pair {
            names: [first.to_string(), second.to_string()],
            slots: Mutex::new([None, None]),
            changed: Condvar::new(),
            next_id: AtomicU64::new(1),
            silence: SILENCE,
        }
    }

    pub fn side(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n == name)
    }

    fn slots(&self) -> MutexGuard<'_, [Option<Slot>; 2]> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fait vivre la session d'un client (HELLO deja lu) jusqu'a sa fin.
    pub fn serve(&self, side: usize, session: Arc<TcpSession>) {
        let name = &self.names[side];
        let id = self.arrive(side, Arc::clone(&session));
        let why = match self.forward_all(side, id, &session) {
            Ok(()) => "session remplacee ou fermee".to_string(),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => "client parti".into(),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                format!("client muet depuis {} s", self.silence.as_secs())
            }
            Err(e) => e.to_string(),
        };
        self.leave(side, id);
        session.close();
        crate::log!("hub[{name}]: session terminee ({why})");
    }

    fn arrive(&self, side: usize, session: Arc<TcpSession>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (me, other) = (&self.names[side], &self.names[1 - side]);
        let mut g = self.slots();
        if let Some(old) = g[side].take() {
            crate::log!("hub[{me}]: nouvelle connexion du client, l'ancienne session est fermee (deux postes sous le meme nom ? donner un nom a chacun)");
            old.session.close();
            if old.paired {
                self.release(&mut g, 1 - side);
            }
        }
        g[side] = Some(Slot {
            id,
            session,
            paired: false,
        });
        if g[1 - side].is_none() {
            crate::log!("hub[{me}]: client connecte, en attente de {other}");
            status::set_link(me, Link::Waiting);
        } else {
            let mut ready = true;
            for (i, slot) in g.iter_mut().enumerate() {
                let s = slot.as_mut().expect("les deux clients sont la");
                s.paired = true;
                let h = Header {
                    hash: if i == 0 { READY_MASTER } else { READY_SLAVE },
                    ..Header::control(OP_PING, READY_PATH)
                };
                // un envoi rate ferme la session : son lecteur le verra et liberera la paire
                ready &= s.session.send(&h, &mut io::empty()).is_ok();
            }
            if ready {
                crate::log!("hub: {me} et {other} sont relies, les cadres sont transmis");
            }
            status::set_link(me, Link::Paired);
            status::set_link(other, Link::Paired);
        }
        self.changed.notify_all();
        id
    }

    fn leave(&self, side: usize, id: u64) {
        let mut g = self.slots();
        if g[side].as_ref().map(|s| s.id) != Some(id) {
            return; // deja remplace ou libere
        }
        let paired = g[side].take().is_some_and(|s| s.paired);
        status::set_link(&self.names[side], Link::Absent);
        if paired {
            self.release(&mut g, 1 - side);
        }
        self.changed.notify_all();
    }

    /// Le partenaire est parti ou a recommence : ce client doit repartir de zero.
    fn release(&self, g: &mut MutexGuard<'_, [Option<Slot>; 2]>, side: usize) {
        if let Some(s) = g[side].take() {
            s.session.close();
            status::set_link(&self.names[side], Link::Absent);
        }
    }

    /// Session de l'autre client, en l'attendant s'il le faut. None : la notre est finie.
    fn partner(&self, side: usize, id: u64) -> Option<Arc<TcpSession>> {
        let mut g = self.slots();
        loop {
            let mine = g[side].as_ref().filter(|s| s.id == id)?;
            if mine.paired {
                return g[1 - side].as_ref().map(|s| Arc::clone(&s.session));
            }
            g = self.changed.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn forward_all(&self, side: usize, id: u64, from: &TcpSession) -> io::Result<()> {
        // lu avant d'attendre : le depart d'un client qui attend est vu tout de suite
        let mut h = from.recv_header()?;
        let Some(to) = self.partner(side, id) else {
            return Ok(());
        };
        let mut reporting = false;
        loop {
            if h.op == OP_STATUS {
                // seulement apres son premier etat : un client ancien se tait pendant
                // tout le parcours de son dossier. Compte en octets recus : un long
                // envoi n'est pas un silence.
                if !reporting {
                    reporting = true;
                    from.set_read_timeout(self.silence)?;
                }
                // chaque client ne connait ce dossier que sous son propre nom
                h.rel_path = self.names[1 - side].clone();
                if h.content_len() <= STATUS_MAX {
                    let mut buf = Vec::new();
                    from.copy_content(&h, Some(&mut buf))?;
                    status::report(&self.names[side], &String::from_utf8_lossy(&buf));
                    to.send(&h, &mut &buf[..])?;
                    h = from.recv_header()?;
                    continue;
                }
            }
            from.forward(&h, &to)?;
            status::count(&self.names[side], h.content_len());
            h = from.recv_header()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{BASE_ABSENT, OP_DELETE, OP_FILE};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    fn link(pair: &Arc<Pair>, side: usize) -> TcpSession {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let hub = TcpSession::establish(l.accept().unwrap().0, None, true).unwrap();
        let p = Arc::clone(pair);
        thread::spawn(move || p.serve(side, Arc::new(hub)));
        TcpSession::establish(c, None, false).unwrap()
    }

    fn ready(s: &TcpSession, role: i64) {
        let h = s.recv_header().unwrap();
        assert_eq!(
            (h.op, h.rel_path.as_str(), h.hash),
            (OP_PING, READY_PATH, role)
        );
    }

    fn frame(op: u8, rel: &str, body: &[u8]) -> Header {
        Header {
            op,
            rel_path: rel.into(),
            size: body.len() as i64,
            mod_time: 5,
            hash: 7,
            base: BASE_ABSENT,
        }
    }

    #[test]
    fn frames_cross_and_a_departure_restarts_the_other() {
        let pair = Arc::new(Pair::new("A", "A2"));
        let a = link(&pair, 0);
        // envoye avant l'arrivee de l'autre (client ancien) : garde dans l'ordre
        a.send(&frame(OP_DELETE, "vieux", b""), &mut io::empty())
            .unwrap();
        a.send(&frame(OP_FILE, "x", b"contenu"), &mut &b"contenu"[..])
            .unwrap();
        let b = link(&pair, 1);
        ready(&a, READY_MASTER);
        ready(&b, READY_SLAVE);
        assert_eq!(b.recv_header().unwrap().rel_path, "vieux");
        let h = b.recv_header().unwrap();
        assert_eq!(
            (h.rel_path.as_str(), h.mod_time, h.hash, h.base),
            ("x", 5, 7, BASE_ABSENT)
        );
        let mut got = Vec::new();
        b.copy_content(&h, Some(&mut got)).unwrap();
        assert_eq!(got, b"contenu");

        // l'etat porte le nom que le destinataire connait
        let st = b"poste2\tUP_TO_DATE\t0\t0\t";
        b.send(&frame(OP_STATUS, "A2", st), &mut &st[..]).unwrap();
        assert_eq!(a.recv_header().unwrap().rel_path, "A");

        // un client part : l'autre est coupe, puis la paire se reforme
        b.close();
        assert!(a.recv_header().is_err());
        let b = link(&pair, 1);
        let a = link(&pair, 0);
        ready(&b, READY_SLAVE);
        ready(&a, READY_MASTER);

        // meme nom reconnecte : l'ancienne session et le partenaire repartent
        let a2 = link(&pair, 0);
        assert!(a.recv_header().is_err() && b.recv_header().is_err());
        let _b = link(&pair, 1);
        ready(&a2, READY_MASTER);
    }

    #[test]
    fn a_client_that_stops_reporting_is_dropped() {
        let mut pair = Pair::new("A", "A2");
        pair.silence = Duration::from_millis(400);
        let pair = Arc::new(pair);
        let (a, b) = (link(&pair, 0), link(&pair, 1));
        ready(&a, READY_MASTER);
        ready(&b, READY_SLAVE);
        // muet avant son premier etat : il parcourt son dossier, on attend
        thread::sleep(Duration::from_millis(900));
        let st = b"poste\tUP_TO_DATE\t0\t0\t";
        let t0 = std::time::Instant::now();
        a.send(&frame(OP_STATUS, "A", st), &mut &st[..]).unwrap();
        assert_eq!(b.recv_header().unwrap().op, OP_STATUS);
        // muet apres : l'autre est libere et se remettra en attente
        assert!(b.recv_header().is_err());
        assert!(t0.elapsed() >= Duration::from_millis(350));
    }
}
