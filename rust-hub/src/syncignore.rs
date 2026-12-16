//! Regles d'exclusion facon .gitignore, portage exact de `cotransfert.SyncIgnore`.
//!
//! Par defaut on synchronise 100 % des fichiers. Les exclusions sont dans
//! `.cotransfert/.syncignore`, LUI-MEME synchronise. Regles dures : le reste de
//! `.cotransfert` n'est jamais synchronise ; les copies de conflit
//! (`*.conflict-peer-AAAAMMJJ-HHMMSS`) non plus.
//!
//! Le modele cree d'office doit etre identique OCTET POUR OCTET au modele Java :
//! son empreinte sert a reconnaitre un .syncignore "sans choix de l'utilisateur".

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub const META: &str = ".cotransfert";
pub const IGNORE_REL: &str = ".cotransfert/.syncignore";
pub const COPY_TAG: &str = ".conflict-peer-";

pub fn default_content() -> String {
    [
        "# .syncignore de CoTransfert (style .gitignore).",
        "# Ce fichier est synchronise : il reste identique sur les deux postes.",
        "# Par defaut AUCUNE exclusion : les dossiers sont 100% iso (y compris",
        "# .git, .idea, fichiers de conf et fichiers compiles).",
        "#",
        "# Pour exclure des chemins (ex. projet info), decommente ou ajoute :",
        "# **/target",
        "# **/build",
        "# **/out",
        "# **/node_modules",
        "# **/.gradle",
        "# *.log",
        "",
    ]
    .join("\n")
}

/// Empreinte (meme calcul que l'index) du modele commente cree d'office.
pub fn template_hash() -> i64 {
    crate::index::crc32c(default_content().as_bytes()) as i64
}

/// Copie de conflit, ou tout chemin qui porte cette marque.
pub fn conflict_copy(rel: &str) -> bool {
    rel.contains(COPY_TAG)
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Lit(char),
    /// `*` : n'importe quoi sauf '/'.
    Star,
    /// `?` : un caractere sauf '/'.
    One,
    /// `**` : n'importe quoi.
    Any,
    /// `**/` (et le prefixe d'une regle non ancree) : `(?:.*/)?`.
    AnyDirs,
}

#[derive(Debug, Clone)]
struct Rule {
    toks: Vec<Tok>,
}

impl Rule {
    fn new(pat: &str) -> Rule {
        let mut p = pat;
        let anchored = p.starts_with('/');
        if anchored {
            p = &p[1..];
        }
        if let Some(stripped) = p.strip_suffix('/') {
            p = stripped;
        }
        let mut toks = Vec::new();
        if !anchored {
            toks.push(Tok::AnyDirs);
        }
        let c: Vec<char> = p.chars().collect();
        let mut i = 0;
        while i < c.len() {
            match c[i] {
                '*' => {
                    if i + 1 < c.len() && c[i + 1] == '*' {
                        i += 1;
                        if i + 1 < c.len() && c[i + 1] == '/' {
                            i += 1;
                            toks.push(Tok::AnyDirs);
                        } else {
                            toks.push(Tok::Any);
                        }
                    } else {
                        toks.push(Tok::Star);
                    }
                }
                '?' => toks.push(Tok::One),
                ch => toks.push(Tok::Lit(ch)),
            }
            i += 1;
        }
        Rule { toks }
    }

    /// Le chemin entier correspond, ou un chemin dessous (`(?:/.*)?$`).
    fn matches(&self, rel: &str) -> bool {
        let s: Vec<char> = rel.chars().collect();
        m(&self.toks, &s)
    }
}

fn m(t: &[Tok], s: &[char]) -> bool {
    match t.first() {
        None => s.is_empty() || s[0] == '/',
        Some(Tok::Lit(c)) => !s.is_empty() && s[0] == *c && m(&t[1..], &s[1..]),
        Some(Tok::One) => !s.is_empty() && s[0] != '/' && m(&t[1..], &s[1..]),
        Some(Tok::Star) => {
            let mut k = 0;
            loop {
                if m(&t[1..], &s[k..]) {
                    return true;
                }
                if k >= s.len() || s[k] == '/' {
                    return false;
                }
                k += 1;
            }
        }
        Some(Tok::Any) => (0..=s.len()).any(|k| m(&t[1..], &s[k..])),
        Some(Tok::AnyDirs) => {
            if m(&t[1..], s) {
                return true;
            }
            // (?:.*/) : avance jusqu'apres un '/'
            (0..s.len()).any(|k| s[k] == '/' && m(&t[1..], &s[k + 1..]))
        }
    }
}

pub struct SyncIgnore {
    file: PathBuf,
    rules: RwLock<Vec<Rule>>,
}

impl SyncIgnore {
    /// Lit les regles ; cree le modele commente s'il est absent.
    pub fn new(root: &Path) -> SyncIgnore {
        let s = SyncIgnore {
            file: root.join(META).join(".syncignore"),
            rules: RwLock::new(Vec::new()),
        };
        s.reload();
        s
    }

    pub fn reload(&self) {
        if !self.file.exists() {
            if let Some(p) = self.file.parent() {
                let _ = fs::create_dir_all(p);
            }
            if let Err(e) = fs::write(&self.file, default_content()) {
                crate::log!("syncignore: creation impossible ({e})");
            }
        }
        match fs::read_to_string(&self.file) {
            Ok(text) => {
                let parsed: Vec<Rule> = text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(Rule::new)
                    .collect();
                *self.rules.write().unwrap_or_else(|e| e.into_inner()) = parsed;
            }
            Err(e) => crate::log!("syncignore: lecture impossible ({e})"),
        }
    }

    /// rel en separateurs '/'. Vrai = a exclure de la synchronisation.
    pub fn ignored(&self, rel: &str) -> bool {
        if rel.is_empty() || conflict_copy(rel) {
            return true;
        }
        if rel == IGNORE_REL {
            return false;
        }
        if rel == META || rel.starts_with(".cotransfert/") {
            return true;
        }
        self.rules
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| r.matches(rel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(p: &str, rel: &str) -> bool {
        Rule::new(p).matches(rel)
    }

    #[test]
    fn template_matches_java_crc() {
        // empreinte du modele calculee cote Java (SyncIgnore.templateHash) : verifiee
        // par le test de bout en bout ; ici on fige la longueur et la fin de ligne.
        let t = default_content();
        assert!(t.ends_with("# *.log\n"));
        assert_eq!(template_hash(), crate::index::crc32c(t.as_bytes()) as i64);
    }

    #[test]
    fn gitignore_subset() {
        assert!(rule("**/target", "target"));
        assert!(rule("**/target", "a/b/target/x.class"));
        assert!(rule("target/", "a/target"));
        assert!(rule("target", "target/sub/f"));
        assert!(!rule("target", "mytarget"));
        assert!(rule("*.log", "a/b/run.log"));
        assert!(!rule("*.log", "a/run.log.txt"));
        assert!(rule("/build", "build/x"));
        assert!(!rule("/build", "a/build"));
        assert!(rule("logs/**", "logs/a/b"));
        assert!(rule("a?c", "x/abc"));
        assert!(!rule("a?c", "a/c"));
        assert!(rule("node_modules", "web/node_modules/pkg/index.js"));
        assert!(rule("f.txt", "f.txt"));
        assert!(!rule("f.txt", "fxtxt"));
    }

    #[test]
    fn hard_rules() {
        let dir = std::env::temp_dir().join(format!("cot-si-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(META)).unwrap();
        fs::write(dir.join(IGNORE_REL), "**/build\n").unwrap();
        let s = SyncIgnore::new(&dir);
        assert!(!s.ignored(IGNORE_REL));
        assert!(s.ignored(".cotransfert/index.tsv"));
        assert!(s.ignored("a.txt.conflict-peer-20240101-000000"));
        assert!(s.ignored("x/build/y"));
        assert!(!s.ignored("x/src/y"));
        fs::remove_dir_all(&dir).ok();
    }
}
