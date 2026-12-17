//! Etat de travail par client, quand plusieurs clients partagent un dossier du hub.
//!
//! Un client est designe par le nom logique de son dossier. Plusieurs noms
//! peuvent viser le MEME chemin sur le hub :
//!
//! ```text
//! root.MonProjet=/srv/sync/MonProjet
//! root.MonProjet-poste2=/srv/sync/MonProjet
//! ```
//!
//! Un moteur tourne alors par nom, chacun avec son index, sa memoire des choix,
//! son journal de conflits et son spool : ce que le hub sait du client 1 ne vaut
//! pas pour le client 2. Le relais entre clients vient de la surveillance : ce
//! qu'un moteur ecrit est vu par les autres comme un changement local, et envoye.
//!
//! Sur disque, le client "principal" garde l'emplacement historique
//! (`.cotransfert/`, compatible avec le hub Java) ; les autres sont dans
//! `.cotransfert/clients/<nom>/`. Le nom du principal est note dans
//! `.cotransfert/principal` : changer l'ordre des lignes de la configuration ou
//! en retirer une n'attribue jamais l'index d'un client a un autre.

use crate::index::crc32c;
use crate::mailbox::safe_name;
use crate::syncignore::META;
use crate::util;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const CLIENTS: &str = "clients";
const OWNER: &str = "principal";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn canonical(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

fn dirs() -> &'static Mutex<HashMap<String, PathBuf>> {
    static D: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Dossier d'etat de ce client (emplacement historique si `prepare` n'a rien dit d'autre).
pub fn state_dir(name: &str, dir: &Path) -> PathBuf {
    lock(dirs())
        .get(name)
        .cloned()
        .unwrap_or_else(|| canonical(dir).join(META))
}

/// Verrou d'ecriture d'un dossier, commun a tous les moteurs qui le partagent :
/// "verifier que le fichier est intact puis le remplacer" doit rester indivisible.
pub fn dir_lock(dir: &Path) -> Arc<Mutex<()>> {
    static L: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let m = L.get_or_init(|| Mutex::new(HashMap::new()));
    Arc::clone(lock(m).entry(canonical(dir)).or_default())
}

/// Au demarrage : attribue a chaque dossier de la configuration son dossier d'etat.
pub fn prepare(roots: &[(String, PathBuf)]) {
    let mut groups: Vec<(PathBuf, Vec<&str>)> = Vec::new();
    for (name, dir) in roots {
        if !dir.is_dir() {
            continue;
        }
        let dir = canonical(dir);
        match groups.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, names)) => names.push(name),
            None => groups.push((dir, vec![name])),
        }
    }
    for (dir, names) in groups {
        let assigned = assign(&dir, &names);
        if names.len() > 1 {
            crate::log!(
                "hub: {} est partage entre {} clients : {}",
                dir.display(),
                names.len(),
                names.join(", ")
            );
        }
        lock(dirs()).extend(assigned);
    }
}

fn client_dir(meta: &Path, name: &str) -> PathBuf {
    // l'empreinte separe deux noms que le systeme de fichiers confondrait (casse, caracteres interdits)
    meta.join(CLIENTS)
        .join(format!("{}-{:08x}", safe_name(name), crc32c(name.as_bytes())))
}

fn assign(dir: &Path, names: &[&str]) -> Vec<(String, PathBuf)> {
    let meta = dir.join(META);
    let file = meta.join(OWNER);
    let noted = match fs::read_to_string(&file) {
        Ok(s) => Some(s.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            crate::log!("hub: {} illisible ({e})", file.display());
            Some(String::new()) // personne : un index vide ne supprime jamais rien
        }
    };
    let was_shared = meta.join(CLIENTS).is_dir();
    let owner = match noted {
        // jamais partage, un seul client : il garde son etat meme s'il est renomme
        Some(_) if names.len() == 1 && !was_shared => names[0].to_string(),
        Some(o) => o,
        None => names[0].to_string(),
    };
    let owner = match util::write_atomic(&file, format!("{owner}\n").as_bytes()) {
        Ok(()) => owner,
        Err(_) if names.len() == 1 && !was_shared => owner,
        Err(e) => {
            crate::log!("hub: {} non enregistre ({e})", file.display());
            String::new()
        }
    };
    names
        .iter()
        .map(|n| {
            let d = if *n == owner {
                meta.clone()
            } else {
                client_dir(&meta, n)
            };
            if d != meta {
                if let Err(e) = fs::create_dir_all(&d) {
                    crate::log!("hub: {} non cree ({e})", d.display());
                }
            }
            (n.to_string(), d)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(v: &[(String, PathBuf)], name: &str) -> PathBuf {
        v.iter().find(|(n, _)| n == name).unwrap().1.clone()
    }

    #[test]
    fn each_client_keeps_its_own_state() {
        let dir = std::env::temp_dir().join(format!("cot-etat-{}", util::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        let meta = dir.join(META);

        // seul, puis renomme : emplacement historique
        assert_eq!(of(&assign(&dir, &["Ancien"]), "Ancien"), meta);
        assert_eq!(of(&assign(&dir, &["A"]), "A"), meta);

        // un client ajoute AVANT le premier dans le fichier ne lui prend pas son index
        let v = assign(&dir, &["B", "A"]);
        assert_eq!(of(&v, "A"), meta);
        let b = of(&v, "B");
        assert!(b.starts_with(meta.join(CLIENTS)));

        // le principal retire : B garde son etat, il n'herite pas de celui de A
        assert_eq!(of(&assign(&dir, &["B"]), "B"), b);
        assert_eq!(of(&assign(&dir, &["A", "B"]), "A"), meta);

        // noms que certains systemes de fichiers confondent
        let v = assign(&dir, &["A", "b", "B"]);
        assert_ne!(
            of(&v, "b").to_string_lossy().to_lowercase(),
            of(&v, "B").to_string_lossy().to_lowercase()
        );
        fs::remove_dir_all(&dir).ok();
    }
}
