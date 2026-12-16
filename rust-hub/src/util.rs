//! Petits outils partages : horloge, horodatages, ecriture atomique, aleas.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_millis() -> i64 {
    system_millis(Some(SystemTime::now()))
}

pub fn system_millis(t: Option<SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Date de modification d'un fichier en millis epoch (0 si illisible).
pub fn mtime_millis(p: &Path) -> i64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| system_millis(Some(t)))
        .unwrap_or(0)
}

/// Pose la date de modification d'un fichier (sans effet en cas d'echec).
pub fn set_mtime(p: &Path, millis: i64) {
    if millis <= 0 {
        return;
    }
    if let Ok(f) = fs::OpenOptions::new().write(true).open(p) {
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_millis(millis as u64));
    }
}

/// Horloge monotone en millis (delais, caches).
pub fn mono_millis() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// "yyyyMMdd-HHmmss" en UTC (15 caracteres), le format des copies de conflit.
pub fn stamp(epoch_secs: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil(epoch_secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// "yyyy-MM-dd HH:mm:ss" UTC, pour le journal.
pub fn log_stamp(millis: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil(millis.div_euclid(1000));
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}Z")
}

fn civil(epoch_secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = epoch_secs.div_euclid(86_400);
    let secs = epoch_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// Calendrier civil depuis un nombre de jours depuis 1970-01-01 (Howard Hinnant).
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Remplacement atomique (meme volume) ; quelques essais pour Windows, ou la
/// cible peut etre lue un instant par le pair ou un antivirus.
pub fn move_atomic(tmp: &Path, dst: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if attempt >= 5 || !tmp.exists() {
                    return Err(e);
                }
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Ecrit un fichier en entier de facon atomique (voisin `.tmp` puis renommage).
pub fn write_atomic(dst: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    let mut name = dst
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    let tmp = dst.with_file_name(name);
    fs::write(&tmp, data)?;
    let r = move_atomic(&tmp, dst);
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("generateur aleatoire du systeme indisponible");
    b
}

pub fn random_u64() -> u64 {
    u64::from_le_bytes(random_bytes::<8>())
}

pub fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Nom de machine (sans dependance : variables d'environnement, puis /etc/hostname).
pub fn hostname() -> String {
    for k in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
    }
    if let Ok(v) = fs::read_to_string("/etc/hostname") {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    "hub".to_string()
}

/// Chaine JSON echappee (meme regles que `Status.q` cote Java).
pub fn jq(s: &str) -> String {
    let mut b = String::with_capacity(s.len() + 2);
    b.push('"');
    for c in s.chars() {
        match c {
            '"' => b.push_str("\\\""),
            '\\' => b.push_str("\\\\"),
            '\n' => b.push_str("\\n"),
            '\r' => b.push_str("\\r"),
            '\t' => b.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f || c == '\u{2028}' || c == '\u{2029}' => {
                b.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => b.push(c),
        }
    }
    b.push('"');
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_known_epochs() {
        assert_eq!(stamp(1_609_459_200), "20210101-000000");
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(civil_from_days(18_321), (2020, 2, 29));
    }

    #[test]
    fn json_escape() {
        assert_eq!(jq("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\n\\u0001\"");
    }
}
