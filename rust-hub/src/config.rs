//! Configuration du hub : le meme fichier `cotransfert.conf` (cle=valeur) que
//! l'agent Java, lu avec les memes regles. Seules les cles utiles au relais sont
//! retenues ; les autres (conflict, master, webdav.*, drime.*...) sont ignorees sans
//! erreur, pour qu'un fichier existant reste lisible tel quel.
//!
//! ```text
//! role=hub
//! root.MonProjet=MonProjet          (deux noms, un par client, avec la MEME valeur :
//! root.MonProjet-poste2=MonProjet    ils sont relies. La valeur n'est jamais ouverte.)
//! channel=direct            (seul canal du relais)
//! secret=...                (obligatoire hors lien direct)
//! discovery=link            (link | lan)
//! km.enabled=false          (relais clavier-souris entre deux clients, secret requis)
//! km.clipboard=true         (le relais laisse passer le texte copie)
//! ```

use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Config {
    pub role: String,
    /// nom logique -> paire, dans l'ordre du fichier.
    pub roots: Vec<(String, String)>,
    pub discovery: String,
    pub secret: String,
    pub channel: String,
    pub km_enabled: bool,
    pub km_clipboard: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            role: String::new(),
            roots: Vec::new(),
            discovery: "link".into(),
            secret: String::new(),
            channel: String::new(),
            km_enabled: false,
            km_clipboard: true,
        }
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
            let Some((k, v)) = s.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            match k.to_ascii_lowercase().as_str() {
                "role" => c.role = v.to_ascii_lowercase(),
                "discovery" => c.discovery = v.to_ascii_lowercase(),
                "secret" => c.secret = v.to_string(),
                "channel" => c.channel = v.to_ascii_lowercase(),
                "km.enabled" => c.km_enabled = v.eq_ignore_ascii_case("true"),
                "km.clipboard" => c.km_clipboard = !v.eq_ignore_ascii_case("false"),
                kl if kl.starts_with("root.") => {
                    let name = k[5..].to_string();
                    c.roots.retain(|(n, _)| *n != name);
                    // un ancien fichier donne un chemin : "/data/x" et "/data/x/" sont la meme paire
                    let pair = v.trim_end_matches(['/', '\\']).to_string();
                    c.roots.push((name, pair));
                }
                _ => {}
            }
        }
        c
    }

    /// Les noms relies deux a deux ; erreur si la configuration ne le permet pas.
    pub fn pairs(&self) -> Result<Vec<(String, String)>, String> {
        let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
        for (name, pair) in &self.roots {
            match groups.iter_mut().find(|(p, _)| p == pair) {
                Some((_, names)) => names.push(name),
                None => groups.push((pair, vec![name])),
            }
        }
        groups
            .into_iter()
            .map(|(pair, names)| match names[..] {
                [a, b] => Ok((a.to_string(), b.to_string())),
                [a] => Err(format!(
                    "root.{a} est seul : le hub relie deux clients, ajouter root.<AutreNom>={pair} (un nom par client, la meme valeur)"
                )),
                _ => Err(format!(
                    "{} ont la meme valeur ({pair}) : le hub relie deux clients, pas plus",
                    names.join(", ")
                )),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_file_still_reads() {
        let c = Config::parse(
            "# commentaire\nrole=hub\nmaster=false\nconflict=newer-wins\nroot.P=/data/projet\n\
             root.P-2 = /data/projet/\nchannel=Direct\ndrime.token=abc\nkm.enabled=true\n",
        );
        assert_eq!((c.role.as_str(), c.channel.as_str()), ("hub", "direct"));
        assert!(c.km_enabled && c.km_clipboard);
        assert_eq!(c.pairs().unwrap(), [("P".to_string(), "P-2".to_string())]);
    }

    #[test]
    fn only_pairs_are_accepted() {
        assert!(Config::parse("root.A=x\n").pairs().is_err());
        assert!(Config::parse("root.A=x\nroot.B=x\nroot.C=x\n")
            .pairs()
            .is_err());
        assert!(Config::parse("root.A=x\nroot.B=y\nroot.C=x\nroot.D=y\n")
            .pairs()
            .is_ok());
    }
}
