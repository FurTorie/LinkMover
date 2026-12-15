//! Opérations disque : statistiques, copie avec progression, jonctions, suppression.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDrives};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

pub const REPARSE: u32 = 0x400;
const NO_WINDOW: u32 = 0x0800_0000;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stats {
    pub files: u64,
    pub bytes: u64,
    pub links: u64,
}

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
    /// Sauter les fichiers qu'un programme garde ouverts en exclusivité, au lieu d'échouer.
    pub skip_locked: AtomicBool,
    /// Fichiers sautés pour cette raison.
    pub skipped: Mutex<Vec<PathBuf>>,
}

impl Progress {
    pub fn reset(&self, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        *self.current.lock().unwrap() = String::new();
        self.skipped.lock().unwrap().clear();
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn human(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024f64.powi(4) {
        format!("{:.2} To", b / 1024f64.powi(4))
    } else if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} Go", b / 1024f64.powi(3))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.0} Mo", b / 1024f64.powi(2))
    } else {
        format!("{:.0} Ko", b / 1024.0)
    }
}

pub fn is_reparse(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_attributes() & REPARSE != 0)
        .unwrap_or(false)
}

/// Retire les préfixes `\\?\` et `\??\` que Windows ajoute aux cibles de liens.
pub fn clean(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().to_string();
    let t = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\??\"))
        .unwrap_or(&s)
        .to_string();
    PathBuf::from(t)
}

/// Cible d'une jonction / d'un lien, ou None si ce n'est pas un lien.
pub fn link_target(p: &Path) -> Option<PathBuf> {
    if !is_reparse(p) {
        return None;
    }
    fs::read_link(p).ok().map(clean)
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    norm_path(a) == norm_path(b)
}

pub fn norm_path(p: &Path) -> String {
    p.to_string_lossy()
        .trim_end_matches('\\')
        .to_lowercase()
}

/// `inner` est-il à l'intérieur de `outer` (ou égal) ?
pub fn is_inside(inner: &Path, outer: &Path) -> bool {
    let i = norm_path(inner) + "\\";
    let o = norm_path(outer) + "\\";
    i.starts_with(&o)
}

pub fn stats(p: &Path) -> Stats {
    let mut s = Stats::default();
    stats_rec(p, &mut s);
    s
}

fn stats_rec(p: &Path, s: &mut Stats) {
    let Ok(rd) = fs::read_dir(p) else { return };
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        if m.file_attributes() & REPARSE != 0 {
            s.links += 1;
        } else if m.is_dir() {
            stats_rec(&e.path(), s);
        } else {
            s.files += 1;
            s.bytes += m.len();
        }
    }
}

/// Octets qu'il reste à écrire pour que `dst` soit une copie de `src` : les fichiers déjà
/// identiques ne comptent pas (copie reprise), un fichier remplacé ne compte que sa différence.
pub fn bytes_to_copy(src: &Path, dst: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(src) else { return 0 };
    let mut n = 0u64;
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        if m.file_attributes() & REPARSE != 0 {
            continue;
        }
        let dp = dst.join(e.file_name());
        if m.is_dir() {
            n += bytes_to_copy(&e.path(), &dp);
        } else {
            match fs::metadata(&dp) {
                Ok(d) if d.len() == m.len() && d.modified().ok() == m.modified().ok() => {}
                Ok(d) => n += m.len().saturating_sub(d.len()),
                Err(_) => n += m.len(),
            }
        }
    }
    n
}

/// Tous les fichiers d'un dossier (sans suivre les liens), au plus `max`.
pub fn list_files(p: &Path, max: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(p) else { return };
    for e in rd.flatten() {
        if out.len() >= max {
            return;
        }
        let Ok(m) = e.metadata() else { continue };
        if m.file_attributes() & REPARSE != 0 {
            continue;
        }
        if m.is_dir() {
            list_files(&e.path(), max, out);
        } else {
            out.push(e.path());
        }
    }
}

/// Copie récursive. Les fichiers identiques (taille + date) sont sautés, ce qui rend
/// la copie reprenable. `mirror` supprime dans `dst` ce qui n'existe plus dans `src`.
pub fn copy_tree(src: &Path, dst: &Path, mirror: bool, prog: &Progress) -> Result<(), String> {
    if prog.cancel.load(Ordering::Relaxed) {
        return Err("Annulé".into());
    }
    fs::create_dir_all(dst).map_err(|e| format!("Création de {} : {e}", dst.display()))?;
    let entries: Vec<_> = fs::read_dir(src)
        .map_err(|e| format!("Lecture de {} : {e}", src.display()))?
        .flatten()
        .collect();
    let mut names: HashSet<OsString> = HashSet::new();
    for e in entries {
        let sp = e.path();
        let dp = dst.join(e.file_name());
        names.insert(e.file_name());
        let m = e
            .metadata()
            .map_err(|er| format!("Lecture de {} : {er}", sp.display()))?;
        if m.file_attributes() & REPARSE != 0 {
            recreate_link(&sp, &dp, m.is_dir())?;
        } else if m.is_dir() {
            copy_tree(&sp, &dp, mirror, prog)?;
        } else {
            let same = fs::metadata(&dp)
                .map(|d| d.len() == m.len() && d.modified().ok() == m.modified().ok())
                .unwrap_or(false);
            if !same {
                *prog.current.lock().unwrap() = sp.display().to_string();
                if let Ok(dm) = fs::metadata(&dp) {
                    let mut perm = dm.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(&dp, perm);
                }
                if let Err(er) = fs::copy(&sp, &dp) {
                    // 32 / 33 : fichier ouvert en exclusivité par un autre programme.
                    let locked = matches!(er.raw_os_error(), Some(32) | Some(33));
                    if locked && prog.skip_locked.load(Ordering::Relaxed) {
                        let _ = fs::remove_file(&dp);
                        prog.skipped.lock().unwrap().push(sp.clone());
                        continue;
                    }
                    return Err(format!("Copie de {} : {er}", sp.display()));
                }
            }
            prog.done.fetch_add(m.len(), Ordering::Relaxed);
        }
    }
    if mirror {
        if let Ok(rd) = fs::read_dir(dst) {
            for e in rd.flatten() {
                if !names.contains(&e.file_name()) {
                    remove_any(&e.path());
                }
            }
        }
    }
    Ok(())
}

fn recreate_link(sp: &Path, dp: &Path, is_dir: bool) -> Result<(), String> {
    if is_reparse(dp) {
        return Ok(());
    }
    let target = fs::read_link(sp).map_err(|e| format!("Lien {} illisible : {e}", sp.display()))?;
    let target = clean(target);
    let ok = if is_dir {
        std::os::windows::fs::symlink_dir(&target, dp).is_ok()
            || (target.is_absolute() && make_junction(dp, &target).is_ok())
    } else {
        std::os::windows::fs::symlink_file(&target, dp).is_ok()
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "Le lien symbolique {} ne peut pas être recréé (il faut lancer l'app en admin ou activer le mode développeur Windows). \
             Astuce : déplace plutôt un sous-dossier qui ne contient pas de liens.",
            sp.display()
        ))
    }
}

pub fn make_junction(link: &Path, target: &Path) -> Result<(), String> {
    let out = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if link_target(link).is_some() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Supprime un fichier, un lien (sans toucher sa cible) ou un dossier entier.
pub fn remove_any(p: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(p) else { return true };
    if m.file_attributes() & REPARSE != 0 {
        return if m.is_dir() { fs::remove_dir(p).is_ok() } else { fs::remove_file(p).is_ok() };
    }
    if m.is_dir() {
        let _ = Command::new("cmd")
            .args(["/c", "rd", "/s", "/q"])
            .arg(p)
            .creation_flags(NO_WINDOW)
            .status();
        if p.exists() {
            let _ = fs::remove_dir_all(p);
        }
        !p.exists()
    } else {
        let mut perm = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = fs::set_permissions(p, perm);
        fs::remove_file(p).is_ok()
    }
}

pub fn free_space(p: &Path) -> Option<u64> {
    let s = p.to_string_lossy();
    if s.len() < 2 || s.as_bytes()[1] != b':' {
        return None;
    }
    let root = wide(&format!("{}\\", &s[..2]));
    let mut free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(root.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

/// Disques présents : ("C:", libre, total).
pub fn drives() -> Vec<(String, u64, u64)> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u8 {
        if mask >> i & 1 == 0 {
            continue;
        }
        let d = format!("{}:", (b'A' + i) as char);
        let root = wide(&format!("{d}\\"));
        let (mut free, mut total) = (0u64, 0u64);
        let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
        if ok != 0 && total > 0 {
            out.push((d, free, total));
        }
    }
    out
}

pub fn drive_of(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.chars().take(2).collect::<String>().to_uppercase()
}

fn local_time() -> SYSTEMTIME {
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        st
    }
}

/// "2026-11-14 00:04"
pub fn now_display() -> String {
    let t = local_time();
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
}

/// "2026-11-14_0004"
pub fn now_stamp() -> String {
    let t = local_time();
    format!("{:04}-{:02}-{:02}_{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Dossiers qu'on refuse de déplacer.
pub fn forbidden(p: &Path) -> Option<&'static str> {
    let n = norm_path(p);
    if n.len() <= 3 {
        return Some("on ne déplace pas la racine d'un disque");
    }
    for bad in [
        r"c:\windows",
        r"c:\program files",
        r"c:\program files (x86)",
        r"c:\programdata",
        r"c:\users",
        r"c:\$recycle.bin",
        r"c:\system volume information",
    ] {
        if n == bad {
            return Some("dossier système");
        }
    }
    if n.starts_with(r"c:\windows\") {
        return Some("dossier de Windows");
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let pr = profile.to_lowercase();
        let appdata = format!(r"{pr}\appdata");
        if n == pr || n == appdata || n == format!(r"{appdata}\local") || n == format!(r"{appdata}\roaming") {
            return Some("dossier racine du profil utilisateur");
        }
    }
    None
}

pub fn run_hidden(cmd: &str, args: &[&str]) -> (bool, String) {
    match Command::new(cmd).args(args).creation_flags(NO_WINDOW).output() {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
        ),
        Err(e) => (false, e.to_string()),
    }
}

/// Vrai si les écritures dans AppData sont virtualisées (process lancé depuis une app MSIX
/// comme Claude). Test direct : on crée un dossier témoin dans %LOCALAPPDATA% et on regarde
/// s'il atterrit dans un `Packages\*\LocalCache\Local`. Plus un contrôle des process parents.
pub fn is_packaged() -> bool {
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
    let mut len: u32 = 0;
    if unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) } != 15700 {
        return true;
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let name = format!(".linkmover-probe-{}", std::process::id());
        let probe = Path::new(&local).join(&name);
        if fs::create_dir(&probe).is_ok() {
            let mut hit = false;
            if let Ok(rd) = fs::read_dir(Path::new(&local).join("Packages")) {
                for e in rd.flatten() {
                    if e.path().join("LocalCache").join("Local").join(&name).exists() {
                        hit = true;
                        break;
                    }
                }
            }
            let _ = fs::remove_dir(&probe);
            if hit {
                return true;
            }
        }
    }
    crate::procs::ancestor_in_windowsapps()
}

#[cfg(test)]
mod tests {
    #[test]
    fn human_units() {
        assert_eq!(super::human(500 << 10), "500 Ko");
        assert_eq!(super::human(300 << 20), "300 Mo");
        assert_eq!(super::human(22 << 30), "22.00 Go");
        assert_eq!(super::human(1023 << 30), "1023.00 Go");
        assert_eq!(super::human(1260 << 30), "1.23 To", "1260 Go = 1,23 To");
    }

    #[test]
    #[ignore]
    fn packaged_detection() {
        println!("PACKAGED={}", super::is_packaged());
    }
}
