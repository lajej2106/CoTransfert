//! Partage clavier-souris : RELAIS entre deux clients (voir `SPEC-km.md`,
//! « Relais entre deux clients »).
//!
//! Le hub n'a ni ecran ni clavier a partager : il met en relation deux clients,
//! et chacun croit parler a « l'autre poste ». Les clients Java ne changent pas :
//! meme cadre d'ouverture (OP_KM), memes evenements (`KmProtocol`, version 1).
//!
//! Le relais n'est pas un simple tuyau, parce que le protocole Java suppose que
//! l'un des deux bouts est le hub :
//!   - prises de controle croisees : la premiere arrivee ici gagne, l'autre client
//!     cede en recevant la prise (deux clients cederaient tous les deux) ;
//!   - seuls les evenements du client qui pilote passent ;
//!   - un client qui part : l'autre est libere tout de suite, rien ne reste enfonce ;
//!   - battement de coeur propre a chaque lien.
//!
//! Paire = les deux plus anciens liens qui acceptent d'etre pilotes ; un client de
//! plus attend qu'une place se libere. Les frappes et le presse-papiers passent en
//! memoire seulement : jamais journalises, jamais sur le disque.

use crate::session::{Session, TcpSession};
use crate::status;
use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// Version du protocole clavier-souris (`KmProtocol.VERSION`).
pub const VERSION: u8 = 1;

const MOVE: u8 = 1;
const BUTTON: u8 = 2;
const WHEEL: u8 = 3;
const KEY: u8 = 4;
const GRAB: u8 = 5;
const RELEASE: u8 = 6;
const RETURN: u8 = 7;
const RELEASE_ALL: u8 = 8;
const HEARTBEAT: u8 = 9;
const HELLO: u8 = 10;
const REFUSE: u8 = 11;
const CLIP_BEGIN: u8 = 12;
const CLIP_DATA: u8 = 13;
const CLIP_END: u8 = 14;

const FLAG_ACCEPTS: u8 = 1;
const FLAG_CLIPBOARD: u8 = 4;
const REFUSE_DISABLED: u8 = 1;
/// RETURN sans position le long d'un bord (`KmProtocol.POS_NONE`).
const POS_NONE: [u8; 2] = [0xFF, 0xFF];

const HEARTBEAT_EVERY: Duration = Duration::from_millis(500);
/// Rien recu pendant ce delai : le lien est ferme.
const SILENCE: Duration = Duration::from_secs(2);
const MAX_QUEUE: usize = 8192;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Un evenement : type et charge utile, retransmis tels quels.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Event {
    kind: u8,
    data: Vec<u8>,
}

impl Event {
    fn new(kind: u8, data: &[u8]) -> Event {
        Event {
            kind,
            data: data.to_vec(),
        }
    }

    /// Deplacement (dx, dy) si c'en est un.
    fn as_move(&self) -> Option<(i32, i32)> {
        match (self.kind, self.data.as_slice()) {
            (MOVE, [a, b, c, d, ..]) => Some((
                i16::from_be_bytes([*a, *b]).into(),
                i16::from_be_bytes([*c, *d]).into(),
            )),
            _ => None,
        }
    }

    /// Les deux deplacements en un seul, s'il tient sur 16 bits.
    fn merged(&self, next: &Event) -> Option<Event> {
        let ((ax, ay), (bx, by)) = (self.as_move()?, next.as_move()?);
        let dx = i16::try_from(ax + bx).ok()?.to_be_bytes();
        let dy = i16::try_from(ay + by).ok()?.to_be_bytes();
        Some(Event::new(MOVE, &[dx[0], dx[1], dy[0], dy[1]]))
    }
}

/// Taille minimale de la charge utile ; None = type inconnu (saute).
fn min_len(kind: u8) -> Option<usize> {
    Some(match kind {
        MOVE | CLIP_BEGIN => 4,
        BUTTON | WHEEL | RETURN | HELLO => 2,
        KEY => 6,
        GRAB => 3,
        REFUSE => 1,
        RELEASE | RELEASE_ALL | HEARTBEAT | CLIP_DATA | CLIP_END => 0,
        _ => return None,
    })
}

fn read_event(r: &mut dyn Read) -> io::Result<Event> {
    loop {
        let mut head = [0u8; 2];
        r.read_exact(&mut head)?;
        let mut data = vec![0u8; head[1] as usize];
        r.read_exact(&mut data)?;
        match min_len(head[0]) {
            None => continue,
            Some(n) if data.len() < n => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("cadre clavier-souris trop court (type {})", head[0]),
                ))
            }
            Some(_) => {
                return Ok(Event {
                    kind: head[0],
                    data,
                })
            }
        }
    }
}

// =============================================================================
//  Un lien : file d'envoi et fil d'emission dedies, pour que la lecture d'un
//  client ne soit jamais bloquee par la lenteur de l'autre.
// =============================================================================

#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    /// Raison de la fermeture (la premiere est gardee) ; None = lien vivant.
    closed: Option<String>,
}

struct Link {
    id: u64,
    peer: String,
    session: Arc<TcpSession>,
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Link {
    /// Met l'evenement en file ; ne bloque jamais.
    fn send(&self, e: Event) {
        {
            let mut q = lock(&self.queue);
            if q.closed.is_some() {
                return;
            }
            if let Some(m) = q.events.back().and_then(|last| last.merged(&e)) {
                *q.events.back_mut().expect("file non vide") = m;
                return;
            }
            if q.events.len() < MAX_QUEUE {
                q.events.push_back(e);
                self.wake.notify_one();
                return;
            }
        }
        self.close("file d'envoi saturee (le client ne lit plus)");
    }

    fn close(&self, why: &str) {
        {
            let mut q = lock(&self.queue);
            if q.closed.is_some() {
                return;
            }
            q.closed = Some(why.to_string());
            q.events.clear();
            self.wake.notify_all();
        }
        self.session.close();
    }

    fn write_loop(&self) {
        loop {
            let batch = {
                let q = lock(&self.queue);
                let (mut q, _) = self
                    .wake
                    .wait_timeout_while(q, HEARTBEAT_EVERY, |q| {
                        q.closed.is_none() && q.events.is_empty()
                    })
                    .unwrap_or_else(|e| e.into_inner());
                if q.closed.is_some() {
                    return;
                }
                std::mem::take(&mut q.events)
            };
            let mut bytes = Vec::new();
            for e in &batch {
                bytes.extend_from_slice(&[e.kind, e.data.len() as u8]);
                bytes.extend_from_slice(&e.data);
            }
            if bytes.is_empty() {
                bytes.extend_from_slice(&[HEARTBEAT, 0]);
            }
            if let Err(e) = self.session.write_raw(&bytes) {
                self.close(&format!("envoi impossible ({e})"));
                return;
            }
        }
    }
}

// =============================================================================
//  Le relais
// =============================================================================

struct Member {
    link: Arc<Link>,
    /// Drapeaux annonces par ce client (0 tant qu'il ne s'est pas presente).
    flags: u8,
    /// Derniers drapeaux du partenaire annonces A ce client.
    announced: Option<u8>,
}

#[derive(Default)]
struct Inner {
    /// Dans l'ordre d'arrivee.
    members: Vec<Member>,
    pair: Option<(u64, u64)>,
    /// Le membre de la paire qui pilote l'autre.
    driver: Option<u64>,
    /// Une prise de controle a eu lieu dans cette paire : le presse-papiers ne
    /// suit que le clavier, jamais un simple changement de partenaire.
    clip_open: bool,
}

pub struct Relay {
    enabled: bool,
    clipboard: bool,
    next_id: AtomicU64,
    inner: Mutex<Inner>,
}

impl Relay {
    /// `enabled`, `clipboard` : `km.enabled` et `km.clipboard` du hub.
    pub fn new(enabled: bool, clipboard: bool) -> Relay {
        let relay = Relay {
            enabled,
            clipboard,
            next_id: AtomicU64::new(1),
            inner: Mutex::new(Inner::default()),
        };
        relay.publish(&lock(&relay.inner));
        relay
    }

    /// Fait vivre le lien d'un client (premier cadre OP_KM deja lu, session
    /// chiffree) jusqu'a sa fermeture. Relais desactive : le lien reste ouvert et
    /// les prises sont refusees, le client n'insiste donc pas en boucle.
    pub fn serve(&self, session: Arc<TcpSession>, peer: &str) {
        let link = Arc::new(Link {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            peer: peer.to_string(),
            session,
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
        });
        let writer = Arc::clone(&link);
        let started = link.session.set_read_timeout(SILENCE).and_then(|_| {
            thread::Builder::new()
                .name("cotp-km-envoi".into())
                .spawn(move || writer.write_loop())
        });
        if let Err(e) = started {
            crate::log!("km: lien clavier-souris de {peer} impossible ({e})");
            link.close("lien impossible");
            return;
        }
        crate::log!(
            "km: lien clavier-souris ouvert par {peer}{}",
            if self.enabled {
                ""
            } else {
                " ; relais desactive sur ce hub (km.enabled=true pour l'activer)"
            }
        );
        {
            let mut g = lock(&self.inner);
            g.members.push(Member {
                link: Arc::clone(&link),
                flags: 0,
                announced: None,
            });
            self.refresh(&mut g);
        }
        let mut input = RawInput(&link.session);
        loop {
            match read_event(&mut input) {
                Ok(e) if e.kind == HEARTBEAT => {}
                Ok(e) if e.kind == HELLO && e.data[0] != VERSION => {
                    link.close(&format!(
                        "protocole clavier-souris v{} chez le client, v{VERSION} ici",
                        e.data[0]
                    ));
                    break;
                }
                Ok(e) => self.on_event(link.id, e),
                Err(e) => {
                    let why = match e.kind() {
                        io::ErrorKind::UnexpectedEof => "connexion fermee par le client".into(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                            format!("battement de coeur absent depuis {} s", SILENCE.as_secs())
                        }
                        _ => format!("lien coupe ({e})"),
                    };
                    link.close(&why);
                    break;
                }
            }
        }
        {
            let mut g = lock(&self.inner);
            g.members.retain(|m| m.link.id != link.id);
            self.refresh(&mut g);
        }
        let why = lock(&link.queue).closed.clone().unwrap_or_default();
        crate::log!("km: lien clavier-souris de {peer} ferme ({why})");
    }

    /// Recalcule la paire apres une arrivee, un depart ou un HELLO, libere les
    /// postes d'une paire rompue, et annonce a chacun l'etat de son partenaire.
    fn refresh(&self, g: &mut Inner) {
        let mut ready = g
            .members
            .iter()
            .filter(|m| self.enabled && m.flags & FLAG_ACCEPTS != 0)
            .map(|m| m.link.id);
        let pair = ready.next().zip(ready.next());
        if pair != g.pair {
            if let (Some(driver), Some((a, b))) = (g.driver.take(), g.pair) {
                for id in [a, b] {
                    g.send(
                        id,
                        if id == driver {
                            Event::new(RETURN, &POS_NONE)
                        } else {
                            Event::new(RELEASE, &[])
                        },
                    );
                }
            }
            g.pair = pair;
            g.clip_open = false;
            if let Some((a, b)) = pair {
                crate::log!(
                    "km: {} et {} peuvent se piloter l'un l'autre",
                    g.peer(a),
                    g.peer(b)
                );
            }
        }
        for i in 0..g.members.len() {
            let mut flags = g
                .partner(g.members[i].link.id)
                .and_then(|p| g.members.iter().find(|m| m.link.id == p))
                .map_or(0, |m| m.flags);
            if !self.clipboard {
                flags &= !FLAG_CLIPBOARD;
            }
            let m = &mut g.members[i];
            if m.announced != Some(flags) {
                m.announced = Some(flags);
                m.link.send(Event::new(HELLO, &[VERSION, flags]));
            }
        }
        self.publish(g);
    }

    fn on_event(&self, from: u64, e: Event) {
        let mut guard = lock(&self.inner);
        let g = &mut *guard;
        if e.kind == HELLO {
            if let Some(m) = g.members.iter_mut().find(|m| m.link.id == from) {
                m.flags = e.data[1];
            }
            self.refresh(g);
            return;
        }
        let Some(to) = g.partner(from) else {
            if e.kind == GRAB {
                g.send(from, Event::new(REFUSE, &[REFUSE_DISABLED]));
            }
            return;
        };
        let driving = g.driver == Some(from);
        let driven = g.driver == Some(to);
        match e.kind {
            // Prises croisees : la premiere gagne. La prise du perdant est jetee ;
            // il cede en recevant celle du gagnant, deja en route vers lui.
            GRAB if !driven => {
                g.driver = Some(from);
                g.clip_open = true;
                g.send(to, e);
                crate::log!("km: {} pilote {}", g.peer(from), g.peer(to));
                self.publish(g);
            }
            MOVE | BUTTON | WHEEL | KEY | RELEASE_ALL if driving => g.send(to, e),
            RELEASE if driving => {
                g.send(to, e);
                self.idle(g);
            }
            // Le poste pilote veut la main : il est libere sans attendre la reponse
            // de l'autre (qui a pu s'arreter entre-temps et ne repondrait pas).
            RETURN if driven => {
                g.send(to, e);
                g.send(from, Event::new(RELEASE, &[]));
                self.idle(g);
            }
            REFUSE if driven => {
                g.send(to, e);
                self.idle(g);
            }
            CLIP_BEGIN | CLIP_DATA | CLIP_END if self.clipboard && g.clip_open => g.send(to, e),
            _ => {}
        }
    }

    fn idle(&self, g: &mut Inner) {
        g.driver = None;
        crate::log!("km: controle rendu");
        self.publish(g);
    }

    /// Etat pour `/api/status` : les champs de l'agent Java (ce poste-ci ne pilote
    /// rien et n'est jamais pilote, d'ou `idle`), plus ceux du relais.
    fn publish(&self, g: &Inner) {
        status::set_km(format!(
            "{{\"enabled\":{},\"available\":false,\"problem\":{},\"linked\":{},\"peerReady\":false,\"state\":\"idle\",\"relay\":{{\"clients\":{},\"paired\":{},\"driving\":{}}}}}",
            self.enabled,
            if self.enabled { "\"ce hub relaie le clavier et la souris entre deux clients\"" } else { "\"\"" },
            !g.members.is_empty(),
            g.members.len(),
            g.pair.is_some(),
            g.driver.is_some()
        ));
    }
}

impl Inner {
    fn partner(&self, id: u64) -> Option<u64> {
        match self.pair {
            Some((a, b)) if a == id => Some(b),
            Some((a, b)) if b == id => Some(a),
            _ => None,
        }
    }

    fn send(&self, to: u64, e: Event) {
        if let Some(m) = self.members.iter().find(|m| m.link.id == to) {
            m.link.send(e);
        }
    }

    fn peer(&self, id: u64) -> &str {
        self.members
            .iter()
            .find(|m| m.link.id == id)
            .map_or("?", |m| m.link.peer.as_str())
    }
}

struct RawInput<'a>(&'a TcpSession);

impl Read for RawInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_raw(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    const READY: u8 = FLAG_ACCEPTS | FLAG_CLIPBOARD;

    /// Un client de l'autre cote d'une vraie socket de boucle locale.
    struct Client(TcpStream);

    impl Client {
        fn join(relay: &Arc<Relay>, name: &'static str) -> Client {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let s = Arc::new(TcpSession::establish(l.accept().unwrap().0, None, true).unwrap());
            let r = Arc::clone(relay);
            thread::spawn(move || r.serve(s, name));
            // battement de coeur du client, jusqu'a la fermeture de la socket
            let mut hb = c.try_clone().unwrap();
            thread::spawn(move || {
                while hb.write_all(&[HEARTBEAT, 0]).is_ok() {
                    thread::sleep(Duration::from_millis(300));
                }
            });
            let mut c = Client(c);
            c.expect(HELLO, &[VERSION, 0]); // personne en face pour l'instant
            c.send(HELLO, &[VERSION, READY]);
            c
        }
        fn send(&mut self, kind: u8, data: &[u8]) {
            let mut b = vec![kind, data.len() as u8];
            b.extend_from_slice(data);
            self.0.write_all(&b).unwrap();
        }
        fn next(&mut self) -> Event {
            loop {
                let e = read_event(&mut self.0).expect("evenement attendu");
                if e.kind != HEARTBEAT {
                    return e;
                }
            }
        }
        fn expect(&mut self, kind: u8, data: &[u8]) {
            assert_eq!(self.next(), Event::new(kind, data));
        }
        fn leave(self) {
            let _ = self.0.shutdown(std::net::Shutdown::Both);
        }
    }

    fn pair() -> (Arc<Relay>, Client, Client) {
        let relay = Arc::new(Relay::new(true, true));
        let mut a = Client::join(&relay, "a");
        let mut b = Client::join(&relay, "b");
        a.expect(HELLO, &[VERSION, READY]);
        b.expect(HELLO, &[VERSION, READY]);
        (relay, a, b)
    }

    const K: [u8; 6] = [0, 0, 0, 65, 1, 1];

    #[test]
    fn driver_events_pass_and_others_do_not() {
        let (_r, mut a, mut b) = pair();
        a.send(KEY, &K); // pas de prise de controle : jete
        a.send(CLIP_BEGIN, &[0, 0, 0, 1]); // idem
        a.send(99, &[1, 2, 3]); // type inconnu : saute
        a.send(GRAB, &[1, 0, 9]);
        a.send(KEY, &K);
        b.expect(GRAB, &[1, 0, 9]);
        b.expect(KEY, &K);
        b.send(KEY, &K); // le poste pilote ne pilote pas
        b.send(CLIP_END, &[]); // mais son presse-papiers passe
        a.expect(CLIP_END, &[]);
        a.send(RELEASE, &[]);
        a.send(KEY, &K);
        b.expect(RELEASE, &[]);
        b.send(GRAB, &[0, 0, 7]); // et dans l'autre sens
        a.expect(GRAB, &[0, 0, 7]);
        b.send(BUTTON, &[1, 1]);
        a.expect(BUTTON, &[1, 1]);
    }

    #[test]
    fn crossed_grabs_leave_one_driver() {
        let (_r, mut a, mut b) = pair();
        a.send(GRAB, &[1, 0, 9]);
        b.expect(GRAB, &[1, 0, 9]);
        b.send(GRAB, &[0, 0, 9]); // partie avant d'avoir vu celle de a
        b.send(KEY, &K);
        b.send(CLIP_END, &[]); // repere : rien d'autre n'est passe avant
        a.expect(CLIP_END, &[]);
        a.send(KEY, &K);
        b.expect(KEY, &K);
    }

    #[test]
    fn return_frees_the_driven_side_at_once() {
        let (_r, mut a, mut b) = pair();
        a.send(GRAB, &[1, 0, 9]);
        b.expect(GRAB, &[1, 0, 9]);
        b.send(RETURN, &[0, 5]);
        b.expect(RELEASE, &[]);
        a.expect(RETURN, &[0, 5]);
        a.send(KEY, &K); // en retard : jete
        a.send(RELEASE, &[]);
        a.send(GRAB, &[1, 0, 8]);
        b.expect(GRAB, &[1, 0, 8]);
    }

    #[test]
    fn leaving_frees_the_other_and_a_third_client_takes_the_place() {
        let (relay, mut a, mut b) = pair();
        let mut c = Client::join(&relay, "c");
        c.send(GRAB, &[1, 0, 9]); // en attente : pas de partenaire
        c.expect(REFUSE, &[REFUSE_DISABLED]);
        a.send(GRAB, &[1, 0, 9]);
        b.expect(GRAB, &[1, 0, 9]);
        a.leave();
        b.expect(RELEASE, &[]); // plus rien d'enfonce, b redevient libre
        c.expect(HELLO, &[VERSION, READY]);
        b.send(CLIP_END, &[]); // le texte de b ne part pas chez c sans prise de controle
        b.send(GRAB, &[0, 0, 3]);
        c.expect(GRAB, &[0, 0, 3]);
        c.leave();
        b.expect(RETURN, &POS_NONE); // b pilotait : il reprend son clavier
        b.expect(HELLO, &[VERSION, 0]);
    }

    #[test]
    fn disabled_relay_refuses_and_clipboard_can_be_cut() {
        let off = Arc::new(Relay::new(false, true));
        let mut a = Client::join(&off, "a");
        let _b = Client::join(&off, "b");
        a.send(GRAB, &[1, 0, 9]);
        a.expect(REFUSE, &[REFUSE_DISABLED]);

        let no_clip = Arc::new(Relay::new(true, false));
        let mut a = Client::join(&no_clip, "a");
        let mut b = Client::join(&no_clip, "b");
        a.expect(HELLO, &[VERSION, FLAG_ACCEPTS]);
        b.expect(HELLO, &[VERSION, FLAG_ACCEPTS]);
        a.send(GRAB, &[1, 0, 9]);
        a.send(CLIP_END, &[]);
        a.send(KEY, &K);
        b.expect(GRAB, &[1, 0, 9]);
        b.expect(KEY, &K);
    }

    #[test]
    fn silent_client_is_dropped() {
        let relay = Arc::new(Relay::new(true, true));
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _mute = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let s = Arc::new(TcpSession::establish(l.accept().unwrap().0, None, true).unwrap());
        relay.serve(s, "muet"); // rend la main apres le delai de silence
        assert!(lock(&relay.inner).members.is_empty());
    }

    #[test]
    fn pending_moves_are_merged() {
        let m = |x: i16, y: i16| {
            let (x, y) = (x.to_be_bytes(), y.to_be_bytes());
            Event::new(MOVE, &[x[0], x[1], y[0], y[1]])
        };
        assert_eq!(m(3, -4).merged(&m(-5, 1)), Some(m(-2, -3)));
        assert_eq!(m(i16::MAX, 0).merged(&m(1, 0)), None);
        assert_eq!(m(1, 1).merged(&Event::new(KEY, &K)), None);
    }
}
