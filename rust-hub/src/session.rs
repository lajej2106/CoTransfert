//! Connexion de session : un flux ORDONNE et FIABLE de cadres dans les deux
//! sens. Seul le lien direct TCP en clair est fourni ici.
//!
//! Le flux est scinde en un LECTEUR possede (la boucle recepteur en est le seul
//! lecteur) et un ECRIVAIN partageable : le recepteur et les threads d'envoi
//! (reconciliation, et plus tard live/status) ecrivent tous via le meme verrou,
//! donc jamais entrelaces au milieu d'un cadre.
//!
//! NOTE : quand un deuxieme canal sera porte (session chiffree, ou transport
//! "boite aux lettres" par lots), on introduira un trait `Session` que le moteur
//! utilisera a la place de ce lecteur/ecrivain concrets. Tant qu'il n'y a que le
//! lien direct, la version concrete suffit et evite une abstraction prematuree.

use crate::frame::{self, Header};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

/// Ecrivain partage entre le recepteur et les threads d'envoi.
pub type SharedWriter = Arc<Mutex<BufWriter<TcpStream>>>;

/// Scinde une socket en un lecteur possede et un ecrivain partageable.
pub fn split(stream: TcpStream) -> io::Result<(BufReader<TcpStream>, SharedWriter)> {
    let write_half = stream.try_clone()?;
    let reader = BufReader::with_capacity(frame::COPY_BUF, stream);
    let writer = Arc::new(Mutex::new(BufWriter::with_capacity(frame::COPY_BUF, write_half)));
    Ok((reader, writer))
}

/// Ecrit un cadre complet (en-tete + contenu streame depuis `src`) et flushe.
/// Le verrou n'est tenu que le temps du cadre.
pub fn send_frame<R: Read + ?Sized>(w: &SharedWriter, h: &Header, src: &mut R) -> io::Result<()> {
    let mut g = w.lock().expect("writer mutex empoisonne");
    frame::write_frame(&mut *g, h, src)?;
    g.flush()
}

/// Cadre de controle sans contenu (PING, DELETE, HELLO, marques de resolution).
pub fn send_control(w: &SharedWriter, h: &Header) -> io::Result<()> {
    send_frame(w, h, &mut io::empty())
}
