//! Historique des liaisons, sauvegardé en JSON dans %APPDATA%\LinkMover\history.json.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ops;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub date: String,
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub backup: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    /// Date d'annulation, si la liaison a été annulée.
    #[serde(default)]
    pub restored: Option<String>,
    /// Liaison trouvée sur le disque (créée hors de l'app).
    #[serde(default)]
    pub imported: bool,
}

#[derive(PartialEq, Eq, Clone, Copy)]
#[derive(Debug)]
pub enum Status {
    Active,
    Restored,
    Broken,
}

impl Entry {
    pub fn status(&self) -> Status {
        if self.restored.is_some() {
            return Status::Restored;
        }
        match ops::link_target(Path::new(&self.source)) {
            Some(t) if ops::same_path(&t, Path::new(&self.target)) && t.exists() => Status::Active,
            _ => Status::Broken,
        }
    }
}

pub fn file() -> PathBuf {
    if let Ok(dir) = std::env::var("LINKMOVER_HOME") {
        return PathBuf::from(dir).join("history.json");
    }
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("LinkMover").join("history.json")
}

pub fn load() -> Vec<Entry> {
    fs::read_to_string(file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(entries: &[Entry]) {
    let f = file();
    if let Some(d) = f.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string_pretty(entries) {
        let tmp = f.with_extension("json.tmp");
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, &f);
        }
    }
}

pub fn next_id(entries: &[Entry]) -> u64 {
    entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
}

/// Cherche les jonctions qui pointent vers un autre disque (créées à la main ou par des scripts).
pub fn find_junctions(roots: &[(PathBuf, usize)]) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for (root, depth) in roots {
        walk(root, *depth, &mut out);
    }
    out
}

const SKIP: &[&str] = &["packages", "node_modules", ".git", "winsxs", "$recycle.bin", "system volume information"];

fn walk(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if !ft.is_dir() && !ft.is_symlink() {
            continue;
        }
        if let Some(t) = ops::link_target(&p) {
            if ops::drive_of(&t) != ops::drive_of(&p) && t.is_absolute() {
                out.push((p, t));
            }
            continue; // ne jamais suivre un lien
        }
        if depth > 0 {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if !SKIP.contains(&name.as_str()) {
                walk(&p, depth - 1, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn find_real_junctions() {
        let p = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap());
        let found = super::find_junctions(&[(p, 6), (r"C:\ProgramData".into(), 2)]);
        for (l, t) in &found {
            println!("{} -> {}", l.display(), t.display());
        }
        println!("TOTAL {}", found.len());
    }
}
