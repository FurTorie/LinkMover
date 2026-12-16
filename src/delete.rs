//! Suppression d'un fichier ou d'un dossier depuis l'arbre de l'onglet Analyser.
//!
//! Si Windows refuse l'accès, l'équivalent de `sudo` : LinkMover se relance lui-même en admin
//! (fenêtre UAC) juste pour cette suppression, et attend le résultat. En admin, un fichier
//! encore refusé (propriétaire TrustedInstaller, droits retirés…) est d'abord repris
//! (`takeown` + `icacls`) puis supprimé.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use crate::jobs::{Level, Worker};
use crate::ops;

/// Argument de la relance en admin : `--supprimer-en-admin <0|1> "<chemin>"`.
pub const ELEVATED_ARG: &str = "--supprimer-en-admin";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;
const ERROR_CANCELLED: u32 = 1223;
/// Code de SHFileOperation pour « accès refusé à la source ».
const DE_ACCESSDENIEDSRC: i32 = 0x78;

pub enum Fail {
    Denied,
    InUse,
    Other(String),
}

impl Fail {
    fn code(&self) -> i32 {
        match self {
            Fail::Denied => ERROR_ACCESS_DENIED,
            Fail::InUse => ERROR_SHARING_VIOLATION,
            Fail::Other(_) => 1,
        }
    }

    fn from_code(c: i32) -> Fail {
        match c {
            ERROR_ACCESS_DENIED | DE_ACCESSDENIEDSRC => Fail::Denied,
            ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION => Fail::InUse,
            _ => Fail::Other(format!("code {c}")),
        }
    }
}

/// Fichier système de Windows ou d'un programme installé : on prévient avant.
pub fn is_system(p: &Path) -> bool {
    let n = p.display().to_string().to_lowercase();
    [r"c:\windows\", r"c:\program files\", r"c:\program files (x86)\", r"c:\programdata\"]
        .iter()
        .any(|b| n.starts_with(b))
}

/// Existe, même si c'est une jonction dont la cible a disparu.
fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Jonction ou lien symbolique : seul le lien est retiré, jamais ce vers quoi il pointe.
fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_attributes() & 0x400 != 0)
}

fn map_io(e: std::io::Error) -> Fail {
    match e.raw_os_error() {
        Some(c @ (ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)) => Fail::from_code(c),
        _ => Fail::Other(e.to_string()),
    }
}

/// Une tentative, avec les droits actuels.
fn try_delete(p: &Path, permanent: bool) -> Result<(), Fail> {
    if !exists(p) {
        return Err(Fail::Other("il n'existe plus".into()));
    }
    if is_link(p) {
        let dir = std::fs::symlink_metadata(p).is_ok_and(|m| m.file_attributes() & 0x10 != 0);
        return if dir { std::fs::remove_dir(p) } else { std::fs::remove_file(p) }.map_err(map_io);
    }
    // Dossier : tout son contenu part d'un coup, par l'Explorateur (gère la lecture seule).
    if p.is_dir() {
        return shell_delete(p, !permanent);
    }
    // Lecture seule : Windows refuse de le supprimer tant que l'attribut est là.
    if let Ok(m) = std::fs::metadata(p) {
        let mut perm = m.permissions();
        if perm.readonly() {
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(p, perm);
        }
    }
    if permanent {
        std::fs::remove_file(p).map_err(map_io)
    } else {
        shell_delete(p, true)
    }
}

/// Suppression par l'Explorateur : vers la corbeille si `undo`, sinon définitive.
fn shell_delete(p: &Path, undo: bool) -> Result<(), Fail> {
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    // pFrom est une liste terminée par deux zéros.
    let mut from: Vec<u16> = p.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    let undo = if undo { FOF_ALLOWUNDO } else { 0 };
    op.fFlags = (undo | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 {
        return Err(Fail::from_code(r));
    }
    if op.fAnyOperationsAborted != 0 || exists(p) {
        return Err(Fail::Other("Windows n'a pas tout supprimé".into()));
    }
    Ok(())
}

fn system32(exe: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    Path::new(&root).join("System32").join(exe)
}

fn run_quiet(exe: &str, args: &[&str]) {
    let _ = std::process::Command::new(system32(exe))
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// En admin : si Windows refuse encore, on prend possession (dossier : tout son contenu)
/// puis on réessaie.
fn force_delete(p: &Path, permanent: bool) -> Result<(), Fail> {
    match try_delete(p, permanent) {
        Err(Fail::Denied | Fail::Other(_)) if exists(p) && !is_link(p) => {
            let s = p.display().to_string();
            // *S-1-5-32-544 = groupe Administrateurs, quelle que soit la langue de Windows.
            if p.is_dir() {
                run_quiet("takeown.exe", &["/f", &s, "/a", "/r"]);
                run_quiet("icacls.exe", &[&s, "/grant", "*S-1-5-32-544:F", "/t", "/c", "/q"]);
            } else {
                run_quiet("takeown.exe", &["/f", &s, "/a"]);
                run_quiet("icacls.exe", &[&s, "/grant", "*S-1-5-32-544:F"]);
            }
            try_delete(p, permanent)
        }
        r => r,
    }
}

/// Point d'entrée de la copie relancée en admin : supprime puis rend un code de sortie.
pub fn elevated_main(args: &[String]) -> i32 {
    let (Some(perm), Some(path)) = (args.first(), args.get(1)) else { return 1 };
    match force_delete(Path::new(path), perm == "1") {
        Ok(()) => 0,
        Err(e) => e.code(),
    }
}

/// Relance LinkMover en admin pour cette seule suppression et attend la fin (fenêtre UAC).
fn delete_as_admin(hwnd: isize, p: &Path, permanent: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let verb = ops::wide("runas");
    let file = ops::wide(&exe.display().to_string());
    let params = ops::wide(&format!("{ELEVATED_ARG} {} \"{}\"", if permanent { 1 } else { 0 }, p.display()));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.hwnd = hwnd as _;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let e = unsafe { GetLastError() };
        return Err(if e == ERROR_CANCELLED {
            "Droits admin refusés : rien n'a été supprimé.".into()
        } else {
            format!("Impossible de demander les droits admin (code {e}).")
        });
    }
    if info.hProcess.is_null() {
        return Err("Le passage en admin n'a pas renvoyé de résultat.".into());
    }
    let mut code = 1u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    match code as i32 {
        0 => Ok(()),
        c => Err(explain(&Fail::from_code(c), true)),
    }
}

fn explain(f: &Fail, admin: bool) -> String {
    match f {
        Fail::Denied if admin => "Accès refusé même en admin : protégé par Windows.".into(),
        Fail::Denied => "Accès refusé.".into(),
        Fail::InUse => "Un fichier est ouvert par un programme : ferme-le puis réessaie.".into(),
        Fail::Other(e) => format!("Suppression impossible : {e}."),
    }
}

/// Tâche lancée depuis la confirmation : tente avec les droits actuels, puis en admin si refusé.
pub fn do_delete(w: &Worker, p: &Path, permanent: bool, is_admin: bool, hwnd: isize) -> Result<String, String> {
    let what = if is_link(p) {
        "retiré (lien seulement, le contenu pointé n'est pas touché)"
    } else if permanent {
        "supprimé définitivement"
    } else {
        "mis à la corbeille"
    };
    w.log(Level::Info, format!("Suppression de {}", p.display()));
    let r = if is_admin { force_delete(p, permanent) } else { try_delete(p, permanent) };
    match r {
        Ok(()) => Ok(format!("{} {what}", p.display())),
        // Un dossier refusé renvoie parfois un code inattendu : on tente aussi l'admin.
        Err(Fail::Denied) if !is_admin => elevate(w, p, permanent, hwnd, what),
        Err(Fail::Other(_)) if !is_admin && p.is_dir() && exists(p) && !is_link(p) => elevate(w, p, permanent, hwnd, what),
        Err(e) => Err(explain(&e, is_admin)),
    }
}

fn elevate(w: &Worker, p: &Path, permanent: bool, hwnd: isize, what: &str) -> Result<String, String> {
    w.log(Level::Warn, "Accès refusé : demande des droits admin (fenêtre UAC)…");
    delete_as_admin(hwnd, p, permanent)?;
    Ok(format!("{} {what} (en admin)", p.display()))
}
