//! CoTransfert, cote HUB, en Rust : un RELAIS entre deux clients Java, sans aucun
//! fichier garde sur le hub (voir `relay`).
//!
//! Usage :
//!   cotransfert-hub [--config <cotransfert.conf>] [--port <n>] [--web-port <n>]
//!   cotransfert-hub --new-secret
//!
//! Le processus lance un "travailleur" (`--worker`) et le relance s'il s'arrete
//! (incident) ; `--no-supervise` l'evite.

mod agent;
mod config;
mod crypto;
mod discovery;
mod frame;
mod http;
mod km;
#[macro_use]
mod log;
mod maj;
mod relay;
mod session;
mod status;
mod util;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

pub const DEFAULT_PORT: u16 = 47777;
pub const DEFAULT_WEB_PORT: u16 = 47790;

struct Opts {
    config: Option<PathBuf>,
    port: u16,
    web_port: u16,
    no_web: bool,
    worker: bool,
    supervise: bool,
}

fn usage() {
    eprintln!(
        "usage: cotransfert-hub [--config <cotransfert.conf>] [--port <n>] [--web-port <n>] [--no-web]\n\
         \x20      cotransfert-hub --new-secret"
    );
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        config: None,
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
            x => return Err(format!("argument inconnu: {x}")),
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
/// erreur de configuration (code 2).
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
    let conf_path = o.config.clone().unwrap_or_else(default_config);
    let cfg = match config::Config::load(&conf_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cotransfert-hub: {e}\n(indiquer --config <cotransfert.conf>)");
            return ExitCode::from(2);
        }
    };
    if !cfg.role.is_empty() && cfg.role != "hub" {
        eprintln!("cotransfert-hub: role={} : ce programme ne fait que le hub (le client reste l'agent Java)", cfg.role);
        return ExitCode::from(2);
    }
    // un secret court se casse hors ligne : meme regle que l'agent Java
    if !cfg.secret.trim().is_empty() && cfg.secret.trim().chars().count() < 16 {
        eprintln!("cotransfert-hub: secret partage trop court (16 caracteres minimum). Genere-en un : --new-secret");
        return ExitCode::from(2);
    }
    if !matches!(cfg.channel.as_str(), "" | "direct") {
        eprintln!(
            "cotransfert-hub: channel={} : ce hub ne fait que relayer entre deux clients connectes (channel=direct)",
            cfg.channel
        );
        return ExitCode::from(2);
    }
    if cfg.roots.is_empty() {
        eprintln!(
            "cotransfert-hub: aucun dossier (root.<Nom>=<paire>) dans {}",
            conf_path.display()
        );
        return ExitCode::from(2);
    }
    let pairs = match cfg.pairs() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cotransfert-hub: {e}");
            return ExitCode::from(2);
        }
    };

    log::init(&conf_path.with_file_name("cotransfert-hub.log"));
    log::add_secret(cfg.secret.trim());
    log!(
        "cotransfert-hub {} demarre (config {})",
        env!("CARGO_PKG_VERSION"),
        conf_path.display()
    );

    let key = crypto::derive(&cfg.secret);
    let a = agent::Agent::new(cfg, &pairs, conf_path, key, o.port);
    if !o.no_web {
        a.start_web(o.web_port);
    }
    match a.run(&pairs) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log!("cotransfert-hub: {e}");
            ExitCode::FAILURE
        }
    }
}
