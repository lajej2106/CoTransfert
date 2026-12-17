//! CoTransfert, cote HUB, en Rust : compatible sur le fil avec les clients Java
//! (meme protocole de cadres, memes lots, meme chiffrement), canaux `direct`
//! (cable USB-C / Thunderbolt ou tout lien TCP) et `drime` (ou `disque`).
//!
//! Usage :
//!   cotransfert-hub [--config <cotransfert.conf>] [--port <n>] [--web-port <n>]
//!   cotransfert-hub <dossier> [--name <NomLogique>] [--slave] [--policy keep-both|master-wins|newer-wins]
//!                   [--port <n>] [--secret <s>]      (un seul dossier, lien direct, sans fichier de conf)
//!   cotransfert-hub --new-secret
//!
//! Le processus lance un "travailleur" (`--worker`) et le relance s'il s'arrete
//! (redemarrage demande par l'API, ou incident) ; `--no-supervise` l'evite.

mod agent;
mod config;
mod conflicts;
mod crypto;
mod discovery;
mod drime;
mod engine;
mod frame;
mod http;
mod index;
mod km;
#[macro_use]
mod log;
mod mailbox;
mod maj;
mod relpath;
mod session;
mod state;
mod status;
mod store;
mod syncignore;
mod util;
mod watcher;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

pub const DEFAULT_PORT: u16 = 47777;
pub const DEFAULT_WEB_PORT: u16 = 47790;

struct Opts {
    config: Option<PathBuf>,
    dir: Option<PathBuf>,
    name: Option<String>,
    master: Option<bool>,
    policy: Option<String>,
    secret: Option<String>,
    port: u16,
    web_port: u16,
    no_web: bool,
    worker: bool,
    supervise: bool,
}

fn usage() {
    eprintln!(
        "usage: cotransfert-hub [--config <cotransfert.conf>] [--port <n>] [--web-port <n>] [--no-web]\n\
         \x20      cotransfert-hub <dossier> [--name <Nom>] [--slave] [--policy keep-both|master-wins|newer-wins] [--port <n>] [--secret <s>]\n\
         \x20      cotransfert-hub --new-secret"
    );
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        config: None,
        dir: None,
        name: None,
        master: None,
        policy: None,
        secret: None,
        port: DEFAULT_PORT,
        web_port: DEFAULT_WEB_PORT,
        no_web: false,
        worker: false,
        supervise: true,
    };
    let mut it = args.iter();
    fn val(it: &mut std::slice::Iter<'_, String>, k: &str) -> Result<String, String> {
        it.next().cloned().ok_or(format!("{k} : valeur manquante"))
    }
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => o.config = Some(PathBuf::from(val(&mut it, a)?)),
            "--name" => o.name = Some(val(&mut it, a)?),
            "--slave" => o.master = Some(false),
            "--master" => o.master = Some(true),
            "--policy" => {
                let p = val(&mut it, a)?;
                if !["keep-both", "master-wins", "newer-wins"].contains(&p.as_str()) {
                    return Err(format!("politique inconnue: {p}"));
                }
                o.policy = Some(p);
            }
            "--secret" => o.secret = Some(val(&mut it, a)?),
            "--port" => {
                o.port = val(&mut it, a)?
                    .parse()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or("port invalide")?
            }
            "--web-port" => {
                o.web_port = val(&mut it, a)?
                    .parse()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or("port web invalide")?
            }
            "--no-web" => o.no_web = true,
            "--worker" => o.worker = true,
            "--no-supervise" => o.supervise = false,
            "-h" | "--help" => return Err(String::new()),
            x if x.starts_with('-') => return Err(format!("option inconnue: {x}")),
            x => {
                if o.dir.is_some() {
                    return Err("un seul dossier a synchroniser".into());
                }
                o.dir = Some(PathBuf::from(x));
            }
        }
    }
    Ok(o)
}

fn default_config() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("cotransfert.conf")))
        .unwrap_or_else(|| PathBuf::from("cotransfert.conf"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--new-secret") {
        println!("secret={}", crypto::generate_secret());
        println!("(recopier cette ligne dans cotransfert.conf sur les DEUX postes)");
        return ExitCode::SUCCESS;
    }
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("cotransfert-hub: {e}");
            }
            usage();
            return ExitCode::from(2);
        }
    };
    if o.supervise && !o.worker {
        return supervise(&args);
    }
    worker(o)
}

/// Relance le travailleur tant qu'il ne s'arrete pas proprement (code 0) ou sur
/// erreur de configuration (code 2). Code 75 : redemarrage demande, immediat.
fn supervise(args: &[String]) -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let mut pause = 5u64;
    loop {
        let started = util::mono_millis();
        let code = match Command::new(&exe).args(args).arg("--worker").status() {
            Ok(s) => s.code().unwrap_or(-1),
            Err(e) => {
                eprintln!("cotransfert-hub: lancement impossible ({e})");
                return ExitCode::FAILURE;
            }
        };
        match code {
            0 => return ExitCode::SUCCESS,
            2 => return ExitCode::from(2),
            agent::EXIT_RESTART => pause = 5,
            c => {
                if util::mono_millis() - started > 120_000 {
                    pause = 5;
                }
                eprintln!("cotransfert-hub: arret inattendu (code {c}), relance dans {pause} s");
                util::sleep_ms(pause * 1000);
                pause = (pause * 2).min(60);
            }
        }
    }
}

fn worker(o: Opts) -> ExitCode {
    // configuration : fichier, ou mode simple <dossier>
    let (mut cfg, conf_path) = match &o.dir {
        Some(dir) => {
            if !dir.is_dir() {
                eprintln!("cotransfert-hub: {} n'est pas un dossier", dir.display());
                return ExitCode::from(2);
            }
            let name = o.name.clone().unwrap_or_else(|| {
                dir.canonicalize()
                    .ok()
                    .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "Dossier".into())
            });
            let c = config::Config {
                role: "hub".into(),
                channel: "direct".into(),
                roots: vec![(name, dir.clone())],
                ..config::Config::default()
            };
            let p = o
                .config
                .clone()
                .unwrap_or_else(|| dir.join(".cotransfert").join("hub.conf"));
            (c, p)
        }
        None => {
            let p = o.config.clone().unwrap_or_else(default_config);
            match config::Config::load(&p) {
                Ok(c) => (c, p),
                Err(e) => {
                    eprintln!("cotransfert-hub: {e}\n(indiquer --config <cotransfert.conf>, ou un dossier pour le mode simple)");
                    return ExitCode::from(2);
                }
            }
        }
    };
    if let Some(m) = o.master {
        cfg.master = Some(m);
    }
    if let Some(p) = &o.policy {
        cfg.conflict = p.clone();
    }
    if let Some(s) = &o.secret {
        cfg.secret = s.clone();
    }
    if !cfg.role.is_empty() && cfg.role != "hub" {
        eprintln!("cotransfert-hub: role={} : ce programme ne fait que le hub (le client reste l'agent Java)", cfg.role);
        return ExitCode::from(2);
    }
    // un secret court se casse hors ligne : meme regle que l'agent Java
    if !cfg.secret.trim().is_empty() && cfg.secret.trim().chars().count() < 16 {
        eprintln!("cotransfert-hub: secret partage trop court (16 caracteres minimum). Genere-en un : --new-secret");
        return ExitCode::from(2);
    }
    if cfg.roots.is_empty() {
        eprintln!(
            "cotransfert-hub: aucun dossier (root.<Nom>=<chemin>) dans {}",
            conf_path.display()
        );
        return ExitCode::from(2);
    }

    log::init(&conf_path.with_file_name("cotransfert-hub.log"));
    log::add_secret(cfg.secret.trim());
    log::add_secret(cfg.drime_token.trim());
    log!(
        "cotransfert-hub {} demarre (config {})",
        env!("CARGO_PKG_VERSION"),
        conf_path.display()
    );

    let key = crypto::derive(&cfg.secret);
    let a = agent::Agent::new(cfg, conf_path, key, o.port);
    if !o.no_web {
        a.start_web(o.web_port);
    }
    match a.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log!("cotransfert-hub: {e}");
            ExitCode::FAILURE
        }
    }
}
