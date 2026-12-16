//! Cartographie d'un chemin relatif recu du pair vers un chemin local, sous la
//! racine du dossier synchronise.
//!
//! Le protocole transporte TOUJOURS des chemins separes par '/' (le pair Java
//! normalise avec `.replace('\\','/')`, meme sous Windows). Le hub tourne sous
//! Linux, mais le pair peut etre Linux OU Windows : le format sur le fil est le
//! meme dans les deux cas.
//!
//! Un pair bogue ou hostile ne doit jamais pouvoir ecrire hors de la racine.
//! On refuse donc, independamment de l'OS : chemin vide, '/' initial, segment
//! '..' ou '.', '\\' (jamais present dans un chemin normalise), caractere de
//! controle, et toute tentative de remontee. La resolution reste purement
//! lexicale : on n'interroge pas le systeme de fichiers.

use std::path::{Path, PathBuf};

/// Resout `rel` (separe par '/') sous `root`. Rend une erreur explicative si le
/// chemin est invalide ou tente de sortir de `root`.
pub fn resolve_under(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("chemin relatif vide".to_string());
    }
    if rel.starts_with('/') {
        return Err(format!("chemin relatif absolu refuse: {rel:?}"));
    }
    let mut out = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() {
            return Err(format!("segment vide (// ou / final) dans {rel:?}"));
        }
        if seg == "." || seg == ".." {
            return Err(format!("segment '.'/'..' refuse dans {rel:?}"));
        }
        if seg.contains('\\') {
            return Err(format!("antislash refuse dans un segment: {rel:?}"));
        }
        if seg.chars().any(|c| c.is_control()) {
            return Err(format!("caractere de controle refuse dans {rel:?}"));
        }
        out.push(seg);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn root() -> &'static Path {
        Path::new("/sync/MonProjet")
    }

    #[test]
    fn accepte_un_chemin_normal() {
        let p = resolve_under(root(), "sous-dossier/fichier a espaces.txt").unwrap();
        assert_eq!(
            p,
            Path::new("/sync/MonProjet/sous-dossier/fichier a espaces.txt")
        );
    }

    #[test]
    fn refuse_la_remontee() {
        assert!(resolve_under(root(), "../secrets").is_err());
        assert!(resolve_under(root(), "a/../../b").is_err());
        assert!(resolve_under(root(), "a/./b").is_err());
    }

    #[test]
    fn refuse_absolu_antislash_controle_et_vide() {
        assert!(resolve_under(root(), "/etc/passwd").is_err());
        assert!(resolve_under(root(), "a\\b").is_err()); // jamais sur le fil, mais on blinde
        assert!(resolve_under(root(), "a//b").is_err());
        assert!(resolve_under(root(), "a/\u{0007}/b").is_err());
        assert!(resolve_under(root(), "").is_err());
    }
}
