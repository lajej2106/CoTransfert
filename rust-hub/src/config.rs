//! Configuration du hub : le meme fichier `cotransfert.conf` (cle=valeur) que
//! l'agent Java, lu avec les memes regles. Seules les cles utiles au hub sont
//! retenues ; les autres (km.edge, webdav.*, update.auto...) sont ignorees sans
//! erreur, pour qu'un fichier ecrit par la page Java reste lisible tel quel.
//!
//! ```text
//! role=hub
//! master=true
//! conflict=keep-both
//! root.MonProjet=/srv/sync/MonProjet
//! channel=direct            (direct | drime | disque ; vide = aucun canal)
//! secret=...                (obligatoire hors lien direct, et pour drime)
//! discovery=link            (link | lan)
//! drime.token= drime.folder= drime.workspace= drime.url=
//! relay= relay.<Nom>=       (canal disque)
//! proxy=system|none|hote:port
//! km.enabled=false          (relais clavier-souris entre deux clients, canal direct + secret)
//! km.clipboard=true         (le relais laisse passer le texte copie)
//! ```

use crate::engine::ConflictPolicy;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_DRIME_FOLDER: &str = "CoTransfertRelais";
/// Canaux portes par ce hub (sous-ensemble de ceux du Java).
pub const KNOWN_CHANNELS: [&str; 3] = ["direct", "drime", "disque"];

#[derive(Debug, Clone)]
pub struct Config {
    pub role: String,
    pub master: Option<bool>,
    pub conflict: String,
    /// nom logique -> chemin local, dans l'ordre du fichier.
    pub roots: Vec<(String, PathBuf)>,
    pub discovery: String,
    pub secret: String,
    pub channel: String,
    pub drime_token: String,
    pub drime_folder: String,
    pub drime_url: String,
    pub drime_workspace: i64,
    pub relay: String,
    pub relays: BTreeMap<String, String>,
    pub proxy: String,
    pub km_enabled: bool,
    pub km_clipboard: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            role: String::new(),
            master: None,
            conflict: "keep-both".into(),
            roots: Vec::new(),
            discovery: "link".into(),
            secret: String::new(),
            channel: String::new(),
            drime_token: String::new(),
            drime_folder: DEFAULT_DRIME_FOLDER.into(),
            drime_url: String::new(),
            drime_workspace: 0,
            relay: String::new(),
            relays: BTreeMap::new(),
            proxy: "system".into(),
            km_enabled: false,
            km_clipboard: true,
        }
    }
}

/// Canal normalise : un canal connu, ou "" (aucun, ou inconnu).
pub fn channel_id(v: &str) -> String {
    let id = v.trim().to_ascii_lowercase();
    if KNOWN_CHANNELS.contains(&id.as_str()) {
        id
    } else {
        String::new()
    }
}

pub fn parse_policy(v: &str) -> ConflictPolicy {
    match v.trim().to_ascii_lowercase().as_str() {
        "master-wins" => ConflictPolicy::MasterWins,
        "newer-wins" => ConflictPolicy::NewerWins,
        _ => ConflictPolicy::KeepBoth,
    }
}

impl Config {
    pub fn load(file: &Path) -> Result<Config, String> {
        let text =
            fs::read_to_string(file).map_err(|e| format!("{} illisible ({e})", file.display()))?;
        Ok(Config::parse(&text))
    }

    pub fn parse(text: &str) -> Config {
        let mut c = Config::default();
        for line in text.lines() {
            let s = line.trim();
            if s.is_empty() || s.starts_with('#') {
                continue;
            }
            let Some(eq) = s.find('=') else { continue };
            let k = s[..eq].trim();
            let v = s[eq + 1..].trim();
            let kl = k.to_ascii_lowercase();
            match kl.as_str() {
                "role" => c.role = v.to_ascii_lowercase(),
                "master" => c.master = Some(v.eq_ignore_ascii_case("true")),
                "conflict" => c.conflict = v.to_string(),
                "discovery" => c.discovery = v.to_ascii_lowercase(),
                "secret" => c.secret = v.to_string(),
                "relay" => c.relay = v.to_string(),
                "channel" => {
                    c.channel = channel_id(v);
                    if c.channel.is_empty() && !v.is_empty() {
                        crate::log!(
                            "config: canal {v:?} non pris en charge par ce hub (connus : {}) : aucun canal choisi",
                            KNOWN_CHANNELS.join(", ")
                        );
                    }
                }
                "drime.token" => c.drime_token = v.to_string(),
                "drime.folder" => {
                    c.drime_folder = if v.is_empty() {
                        DEFAULT_DRIME_FOLDER.into()
                    } else {
                        v.to_string()
                    }
                }
                "drime.url" => c.drime_url = v.to_string(),
                "drime.workspace" => match v.parse() {
                    Ok(n) => c.drime_workspace = n,
                    Err(_) => crate::log!("config: drime.workspace illisible, 0 utilise"),
                },
                "km.enabled" => c.km_enabled = v.eq_ignore_ascii_case("true"),
                "km.clipboard" => c.km_clipboard = !v.eq_ignore_ascii_case("false"),
                "proxy" => {
                    c.proxy = if v.is_empty() {
                        "system".into()
                    } else {
                        v.to_string()
                    }
                }
                _ => {
                    if kl.starts_with("root.") {
                        let name = k[5..].to_string();
                        c.roots.retain(|(n, _)| *n != name);
                        c.roots.push((name, PathBuf::from(v)));
                    } else if kl.starts_with("relay.") {
                        c.relays.insert(k[6..].to_string(), v.to_string());
                    }
                }
            }
        }
        c
    }

    /// Le hub est maitre par defaut.
    pub fn is_master(&self) -> bool {
        self.master.unwrap_or(true)
    }

    pub fn policy(&self) -> ConflictPolicy {
        parse_policy(&self.conflict)
    }

    pub fn root(&self, name: &str) -> Option<&PathBuf> {
        self.roots.iter().find(|(n, _)| n == name).map(|(_, p)| p)
    }

    pub fn relay_for(&self, root: &str) -> String {
        match self.relays.get(root) {
            Some(r) if !r.is_empty() => r.clone(),
            _ => self.relay.clone(),
        }
    }

    pub fn drime_configured(&self) -> bool {
        !self.drime_token.trim().is_empty()
    }

    /// Pourquoi ce canal n'est pas utilisable pour ce dossier ; "" s'il l'est.
    pub fn channel_problem(&self, id: &str, root: &str, has_secret: bool) -> &'static str {
        match id {
            "direct" => "",
            "drime" if !self.drime_configured() => "non configure",
            "drime" if !has_secret => "secret partage manquant",
            "drime" => "",
            "disque" if self.relay_for(root).trim().is_empty() => "non configure",
            "disque" => "",
            _ => "canal inconnu",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_java_style_file() {
        let c = Config::parse(
            "# commentaire\nrole=hub\nmaster=false\nconflict=newer-wins\nroot.MonProjet=/srv/MonProjet\n\
             root.Autre = /srv/autre dossier\nchannel=Drime\ndrime.token=abc\ndrime.workspace=7\n\
             km.enabled=true\nwebdav.url=https://x\nrelay.Autre=/mnt/relais\n",
        );
        assert_eq!(c.role, "hub");
        assert!(!c.is_master());
        assert_eq!(c.policy(), ConflictPolicy::NewerWins);
        assert_eq!(c.roots.len(), 2);
        assert_eq!(
            c.root("Autre").unwrap(),
            &PathBuf::from("/srv/autre dossier")
        );
        assert!(c.km_enabled && c.km_clipboard);
        assert_eq!(c.channel, "drime");
        assert_eq!(c.drime_workspace, 7);
        assert_eq!(c.drime_folder, DEFAULT_DRIME_FOLDER);
        assert_eq!(c.relay_for("Autre"), "/mnt/relais");
        assert_eq!(
            c.channel_problem("drime", "MonProjet", false),
            "secret partage manquant"
        );
        assert_eq!(c.channel_problem("drime", "MonProjet", true), "");
    }

    #[test]
    fn unknown_channel_means_none() {
        assert_eq!(channel_id("webdav"), "");
        assert_eq!(channel_id(" DIRECT "), "direct");
    }
}
