//! Liste des process, détection de ceux liés à un dossier, fermeture forcée.

use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub exe: String,
}

pub fn list() -> Vec<Proc> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..end]);
                let pid = pe.th32ProcessID;
                out.push(Proc { pid, exe: exe_path(pid).unwrap_or_default(), name });
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

fn exe_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn kill(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = TerminateProcess(h, 1) != 0;
        CloseHandle(h);
        ok
    }
}

/// Garde seulement lettres et chiffres, en minuscules : "Open Design.exe" -> "opendesignexe".
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn stem(name: &str) -> String {
    let n = name.to_lowercase();
    norm(n.strip_suffix(".exe").unwrap_or(&n))
}

const GENERIC: &[&str] = &[
    "cache", "caches", "data", "userdata", "local", "roaming", "temp", "tmp", "models", "blobs",
    "config", "settings", "files", "logs", "appdata", "programs", "bin", "lib",
];

/// Noms "parlants" d'un dossier : son nom et celui de son parent (si pas trop génériques).
fn folder_keys(folder: &Path) -> Vec<String> {
    let mut keys = Vec::new();
    let mut cur = Some(folder);
    for _ in 0..2 {
        let Some(p) = cur else { break };
        if let Some(leaf) = p.file_name() {
            let k = norm(&leaf.to_string_lossy());
            if k.len() >= 4 && !GENERIC.contains(&k.as_str()) {
                keys.push(k);
            }
        }
        cur = p.parent();
    }
    keys
}

/// Morceaux de l'interface de Windows qui redémarrent tout seuls (ou que LinkMover relance) :
/// les seuls programmes de Windows que « Forcer aussi Windows » a le droit de fermer.
/// Jamais le noyau, les services, la session ou la sécurité (System, csrss, winlogon, lsass,
/// svchost, dwm…).
const SHELL: &[&str] = &[
    "explorer",
    "startmenuexperiencehost",
    "shellexperiencehost",
    "shellhost",
    "searchhost",
    "textinputhost",
    "applicationframehost",
    "crossdeviceresume",
    "systemsettings",
];

pub fn is_restartable_shell(p: &Proc) -> bool {
    let exe = p.exe.to_lowercase();
    p.pid > 4 && SHELL.contains(&stem(&p.name).as_str()) && (exe.is_empty() || exe.starts_with(r"c:\windows\"))
}

/// Relance l'Explorateur s'il ne tourne plus (Windows le fait souvent lui-même : on attend un peu).
pub fn ensure_explorer() -> bool {
    for _ in 0..10 {
        if list().iter().any(|p| stem(&p.name) == "explorer") {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    std::process::Command::new("explorer.exe").spawn().is_ok()
}

fn is_protected(p: &Proc) -> bool {
    let exe = p.exe.to_lowercase();
    p.pid <= 4
        || p.pid == std::process::id()
        || exe.starts_with(r"c:\windows\")
        || matches!(stem(&p.name).as_str(), "explorer" | "svchost" | "csrss" | "winlogon" | "lsass" | "dwm")
}

/// Process qui utilisent probablement `folder` :
/// - leur .exe est dans le dossier (ou dans `also`, ex. la cible d'une jonction) ;
/// - ou leur nom / le nom du dossier de leur .exe correspond au nom du dossier ;
/// - ou leur nom est dans `extra` (liste séparée par des virgules).
pub fn related(folder: &Path, also: Option<&Path>, extra: &str) -> Vec<Proc> {
    let mut prefixes = vec![crate::ops::norm_path(folder) + "\\"];
    if let Some(a) = also {
        prefixes.push(crate::ops::norm_path(a) + "\\");
    }
    let keys = folder_keys(folder);
    let extras: Vec<String> = extra.split(',').map(stem).filter(|s| !s.is_empty()).collect();
    let mut out: Vec<Proc> = list()
        .into_iter()
        .filter(|p| !is_protected(p))
        .filter(|p| {
            let exe = p.exe.to_lowercase();
            if prefixes.iter().any(|pre| exe.starts_with(pre)) {
                return true;
            }
            let n = stem(&p.name);
            let exe_dir = Path::new(&p.exe)
                .parent()
                .and_then(|d| d.file_name())
                .map(|d| norm(&d.to_string_lossy()))
                .unwrap_or_default();
            keys.iter().any(|k| n == *k || n.contains(k.as_str()) || exe_dir == *k)
                || extras.iter().any(|x| n == *x)
        })
        .collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.pid.cmp(&b.pid)));
    out
}

/// Ferme tous les process dont le nom (sans .exe, normalisé) est dans `names`,
/// plus ceux dont l'exe est dans `folder`. Renvoie le nombre de process fermés.
pub fn kill_matching(names: &[String], folder: &Path, also: Option<&Path>) -> usize {
    let mut prefixes = vec![crate::ops::norm_path(folder) + "\\"];
    if let Some(a) = also {
        prefixes.push(crate::ops::norm_path(a) + "\\");
    }
    let mut n = 0;
    for p in list() {
        if is_protected(&p) {
            continue;
        }
        let exe = p.exe.to_lowercase();
        let hit = names.contains(&stem(&p.name)) || prefixes.iter().any(|pre| exe.starts_with(pre));
        if hit && kill(p.pid) {
            n += 1;
        }
    }
    n
}

/// Process qui ont réellement un fichier du dossier ouvert, d'après Windows (Restart Manager).
/// Renvoie (ceux qu'on peut fermer, ceux qu'on ne touche pas : système, LinkMover lui-même).
/// `shell` : les morceaux de l'interface de Windows qui redémarrent seuls passent du côté
/// « peut être fermé ».
pub fn lockers(folder: &Path, shell: bool) -> (Vec<Proc>, Vec<Proc>) {
    use windows_sys::Win32::System::RestartManager::*;
    let mut files = Vec::new();
    crate::ops::list_files(folder, 20_000, &mut files);
    let mut pids: Vec<u32> = Vec::new();
    for chunk in files.chunks(1000) {
        unsafe {
            let mut session = 0u32;
            let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
            if RmStartSession(&mut session, 0, key.as_mut_ptr()) != 0 {
                break;
            }
            let wide: Vec<Vec<u16>> = chunk.iter().map(|f| crate::ops::wide(&f.to_string_lossy())).collect();
            let ptrs: Vec<*const u16> = wide.iter().map(|w| w.as_ptr()).collect();
            if RmRegisterResources(session, ptrs.len() as u32, ptrs.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) == 0 {
                let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();
                let mut needed = 0u32;
                let mut count = 0u32;
                let mut reasons = 0u32;
                // 234 = ERROR_MORE_DATA : on agrandit le tableau et on recommence.
                for _ in 0..3 {
                    infos.resize_with(needed.max(16) as usize, || std::mem::zeroed());
                    count = infos.len() as u32;
                    let r = RmGetList(session, &mut needed, &mut count, infos.as_mut_ptr(), &mut reasons);
                    if r == 0 {
                        break;
                    }
                    count = 0;
                    if r != 234 {
                        break;
                    }
                }
                pids.extend(infos[..count as usize].iter().map(|i| i.Process.dwProcessId));
            }
            RmEndSession(session);
        }
    }
    pids.sort();
    pids.dedup();
    let (mut ok, mut keep) = (Vec::new(), Vec::new());
    for p in list().into_iter().filter(|p| pids.binary_search(&p.pid).is_ok()) {
        if is_protected(&p) && !(shell && is_restartable_shell(&p)) { keep.push(p) } else { ok.push(p) }
    }
    (ok, keep)
}

/// Un des process parents est-il une app MSIX (exe dans C:\Program Files\WindowsApps) ?
pub fn ancestor_in_windowsapps() -> bool {
    let mut parents = std::collections::HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                parents.insert(pe.th32ProcessID, pe.th32ParentProcessID);
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    let mut pid = std::process::id();
    for _ in 0..16 {
        let Some(&pp) = parents.get(&pid) else { return false };
        if pp == 0 || pp == pid {
            return false;
        }
        if exe_path(pp).map(|e| e.to_lowercase().contains(r"\windowsapps\")).unwrap_or(false) {
            return true;
        }
        pid = pp;
    }
    false
}

pub fn stem_of(name: &str) -> String {
    stem(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, name: &str, exe: &str) -> Proc {
        Proc { pid, name: name.into(), exe: exe.into() }
    }

    #[test]
    fn only_restartable_shell_parts_of_windows() {
        assert!(is_restartable_shell(&p(2764, "explorer.exe", r"C:\WINDOWS\Explorer.EXE")));
        assert!(is_restartable_shell(&p(15824, "StartMenuExperienceHost.exe", r"C:\Windows\SystemApps\X\StartMenuExperienceHost.exe")));
        assert!(is_restartable_shell(&p(19628, "TextInputHost.exe", r"C:\WINDOWS\SystemApps\Y\TextInputHost.exe")));
        // Jamais : noyau, session, sécurité, services, compositeur.
        for (pid, n) in [(4, "System"), (900, "csrss.exe"), (901, "winlogon.exe"), (902, "lsass.exe"), (903, "svchost.exe"), (904, "dwm.exe")] {
            assert!(!is_restartable_shell(&p(pid, n, &format!(r"C:\Windows\System32\{n}"))), "{n}");
        }
        // Un faux « explorer.exe » hors de Windows n'est pas l'Explorateur.
        assert!(!is_restartable_shell(&p(5000, "explorer.exe", r"D:\jeux\explorer.exe")));
    }
}
