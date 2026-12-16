//! Cote hub (serveur) de CoTransfert, en Rust.
//!
//! Le hub ECOUTE : le client Java compose la connexion (lien direct, une seule
//! connexion TCP persistante full-duplex), le hub accepte et synchronise dessus.
//! Ce binaire n'a PAS d'IHM web ; il tourne sur Linux et parle le meme protocole
//! de cadres que le client Java (Linux ou Windows).
//!
//! Usage :
//!   cotransfert-hub <dossier-a-synchroniser> [--slave] [--policy keep-both|master-wins|newer-wins]
//!
//! Par defaut le hub est MAITRE et la politique de conflit est keep-both.

mod engine;
mod frame;
mod index;
mod relpath;
mod session;

use engine::ConflictPolicy;
use frame::{OP_HELLO, PROTO_VERSION};
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

/// Port d'ecoute du lien direct par defaut (identique a `Transfer.PORT`).
const PORT: u16 = 47777;

struct Opts {
    dir: PathBuf,
    is_master: bool,
    policy: ConflictPolicy,
    port: u16,
}

fn parse_args() -> Result<Opts, String> {
    let mut dir: Option<PathBuf> = None;
    let mut is_master = true; // le hub est maitre par defaut
    let mut policy = ConflictPolicy::KeepBoth;
    let mut port = PORT;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--slave" => is_master = false,
            "--master" => is_master = true,
            "--port" => {
                port = match args.next().as_deref().map(|s| s.parse::<u16>()) {
                    Some(Ok(p)) if p != 0 => p,
                    other => return Err(format!("port invalide: {other:?}")),
                };
            }
            "--policy" => {
                policy = match args.next().as_deref() {
                    Some("keep-both") => ConflictPolicy::KeepBoth,
                    Some("master-wins") => ConflictPolicy::MasterWins,
                    Some("newer-wins") => ConflictPolicy::NewerWins,
                    other => return Err(format!("politique inconnue: {other:?}")),
                };
            }
            "-h" | "--help" => return Err("aide".to_string()),
            other if other.starts_with('-') => return Err(format!("option inconnue: {other}")),
            other => {
                if dir.is_some() {
                    return Err("un seul dossier a synchroniser".to_string());
                }
                dir = Some(PathBuf::from(other));
            }
        }
    }
    match dir {
        Some(dir) => Ok(Opts { dir, is_master, policy, port }),
        None => Err("dossier a synchroniser manquant".to_string()),
    }
}

fn usage() {
    eprintln!(
        "usage: cotransfert-hub <dossier-a-synchroniser> [--slave] \
         [--policy keep-both|master-wins|newer-wins] [--port <n>]"
    );
}

fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            if e != "aide" {
                eprintln!("cotransfert-hub: {e}");
            }
            usage();
            return ExitCode::from(2);
        }
    };
    if !opts.dir.is_dir() {
        eprintln!("cotransfert-hub: {} n'est pas un dossier", opts.dir.display());
        return ExitCode::from(2);
    }
    match serve(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cotransfert-hub: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve(opts: Opts) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, opts.port))?;
    log(format_args!(
        "hub: ecoute TCP sur :{} (lien direct, en clair ; maitre={}, conflits={:?})",
        opts.port, opts.is_master, opts.policy
    ));
    let shared = Arc::new(opts);
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let peer = stream
                    .peer_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| "?".to_string());
                log(format_args!("hub: connexion entrante depuis {peer}"));
                let opts = Arc::clone(&shared);
                thread::spawn(move || {
                    if let Err(e) = handle(stream, &opts) {
                        log(format_args!("hub: session {peer} terminee: {e}"));
                    }
                });
            }
            Err(e) => log(format_args!("hub: accept echoue: {e}")),
        }
    }
    Ok(())
}

fn handle(stream: TcpStream, opts: &Opts) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // NOTE : tampons socket 8 Mio (SO_SNDBUF/SO_RCVBUF, window scaling) non
    // reglables via std seul ; a ajouter avec la crate `socket2` au besoin.
    let (mut reader, writer) = session::split(stream)?;

    // 1er cadre impose : HELLO (nom du dossier dans rel_path, version dans hash).
    let hello = frame::read_header(&mut reader)?;
    if hello.op != OP_HELLO {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("premier cadre inattendu op={}", hello.op),
        ));
    }
    frame::copy_content(&mut reader, None, hello.content_len(), &hello.rel_path)?;
    if hello.hash != PROTO_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "version de protocole du pair = {}, attendu {}",
                hello.hash, PROTO_VERSION
            ),
        ));
    }
    log(format_args!(
        "hub: HELLO dossier=\"{}\" proto={}",
        hello.rel_path, hello.hash
    ));

    engine::run_hub(
        reader,
        writer,
        &opts.dir,
        opts.is_master,
        opts.policy,
        &hello.rel_path,
    )
}

fn log(args: std::fmt::Arguments<'_>) {
    println!("{args}");
}
