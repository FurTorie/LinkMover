//! Analyse d'un dossier en arbre, façon TreeSize : un seul passage sur le disque, en parallèle,
//! puis l'arbre complet se déplie instantanément.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows_sys::Win32::System::Time::FileTimeToSystemTime;

use crate::ops;

/// Fichiers « en ligne seulement » (OneDrive…) : ils n'occupent pas le disque.
const CLOUD: u32 = 0x0040_0000 | 0x0004_0000 | 0x0000_1000;
/// Plus gros fichiers gardés par dossier ; les autres sont regroupés.
const TOP_FILES: usize = 12;
/// Un fichier plus petit n'est jamais listé à part.
const MIN_FILE: u64 = 1 << 20;

#[derive(Default, Clone, Debug)]
pub struct Node {
    pub name: String,
    /// Octets sur le disque (fichiers en ligne seulement exclus).
    pub size: u64,
    pub files: u64,
    pub dirs: u64,
    /// Dernière modification d'un fichier dedans (FILETIME).
    pub modified: u64,
    /// Jonction / lien : jamais suivi.
    pub link: Option<PathBuf>,
    /// Accès refusé à ce dossier.
    pub denied: bool,
    /// Nombre de dossiers inaccessibles dedans (lui compris).
    pub denied_below: u64,
    /// Fichiers en ligne seulement : taille annoncée, pas sur le disque.
    pub cloud_bytes: u64,
    pub children: Vec<Node>,
    /// (nom, taille, modification) des plus gros fichiers de ce dossier.
    pub top_files: Vec<(String, u64, u64)>,
    pub other_files: u64,
    pub other_bytes: u64,
}

impl Node {
    fn add(&mut self, k: Node) {
        self.size += k.size;
        self.files += k.files;
        self.dirs += 1 + k.dirs;
        self.modified = self.modified.max(k.modified);
        self.denied_below += k.denied_below;
        self.cloud_bytes += k.cloud_bytes;
        self.children.push(k);
    }

    fn sort(&mut self) {
        self.children.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    }

    /// Sous-dossier atteint en suivant `rel` (noms successifs), insensible à la casse.
    pub fn find(&self, rel: &[String]) -> Option<&Node> {
        let mut n = self;
        for part in rel {
            n = n.children.iter().find(|c| c.name.eq_ignore_ascii_case(part))?;
        }
        Some(n)
    }
}

pub struct Scan {
    pub path: PathBuf,
    /// Racine : ses sous-dossiers apparaissent au fur et à mesure qu'ils sont analysés.
    pub root: Mutex<Node>,
    pub done: AtomicBool,
    pub cancel: AtomicBool,
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    /// Sous-dossiers de la racine encore en cours.
    pub pending: AtomicUsize,
    pub started: Instant,
    pub elapsed_ms: AtomicU64,
    active: AtomicUsize,
    max_threads: usize,
}

impl Scan {
    pub fn start(path: PathBuf, ctx: eframe::egui::Context) -> Arc<Scan> {
        let name = path.display().to_string();
        let s = Arc::new(Scan {
            path,
            root: Mutex::new(Node { name, ..Default::default() }),
            done: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            pending: AtomicUsize::new(0),
            started: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            max_threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 12),
        });
        let s2 = s.clone();
        std::thread::spawn(move || {
            run(&s2, &ctx);
            s2.elapsed_ms.store(s2.started.elapsed().as_millis() as u64, Ordering::Relaxed);
            s2.done.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        s
    }

    /// Retire de l'arbre un fichier ou un dossier supprimé (chemin tel qu'affiché) et met les
    /// tailles à jour.
    pub fn remove(&self, path: &str) {
        let base = self.path.display().to_string();
        let Some(rel) = path.strip_prefix(base.trim_end_matches('\\')) else { return };
        let mut parts: Vec<&str> = rel.split('\\').filter(|s| !s.is_empty()).collect();
        let Some(name) = parts.pop() else { return };
        let mut root = self.root.lock().unwrap();
        if let Some(g) = remove_in(&mut root, &parts, name) {
            let sub = |a: &AtomicU64, v: u64| a.store(a.load(Ordering::Relaxed).saturating_sub(v), Ordering::Relaxed);
            sub(&self.bytes, g.size);
            sub(&self.files, g.files);
        }
    }

    pub fn elapsed_secs(&self) -> f32 {
        if self.done.load(Ordering::Relaxed) {
            self.elapsed_ms.load(Ordering::Relaxed) as f32 / 1000.0
        } else {
            self.started.elapsed().as_secs_f32()
        }
    }
}

/// Ce qu'une suppression retire de chaque dossier au-dessus.
struct Gone {
    size: u64,
    files: u64,
    dirs: u64,
    denied: u64,
    cloud: u64,
}

/// Retire `name` (gros fichier ou sous-dossier) du dossier atteint par `dirs`.
fn remove_in(n: &mut Node, dirs: &[&str], name: &str) -> Option<Gone> {
    let g = match dirs.split_first() {
        None => {
            if let Some(i) = n.top_files.iter().position(|f| f.0.eq_ignore_ascii_case(name)) {
                let size = n.top_files.remove(i).1;
                Gone { size, files: 1, dirs: 0, denied: 0, cloud: 0 }
            } else {
                let i = n.children.iter().position(|c| c.name.eq_ignore_ascii_case(name))?;
                let c = n.children.remove(i);
                Gone { size: c.size, files: c.files, dirs: 1 + c.dirs, denied: c.denied_below, cloud: c.cloud_bytes }
            }
        }
        Some((d, rest)) => {
            let c = n.children.iter_mut().find(|c| c.name.eq_ignore_ascii_case(d))?;
            let g = remove_in(c, rest, name)?;
            n.sort();
            g
        }
    };
    n.size = n.size.saturating_sub(g.size);
    n.files = n.files.saturating_sub(g.files);
    n.dirs = n.dirs.saturating_sub(g.dirs);
    n.denied_below = n.denied_below.saturating_sub(g.denied);
    n.cloud_bytes = n.cloud_bytes.saturating_sub(g.cloud);
    Some(g)
}

/// Racine : ses fichiers d'abord, puis ses sous-dossiers par une équipe de threads ; chacun est
/// ajouté à l'arbre visible dès qu'il est fini.
fn run(s: &Arc<Scan>, ctx: &eframe::egui::Context) {
    let (own, subdirs) = read_level(s, &s.path);
    {
        let mut r = s.root.lock().unwrap();
        let name = std::mem::take(&mut r.name);
        *r = own;
        r.name = name;
    }
    s.pending.store(subdirs.len(), Ordering::Relaxed);
    ctx.request_repaint();
    let queue = Mutex::new(VecDeque::from(subdirs));
    let workers = s.max_threads.min(queue.lock().unwrap().len()).max(1);
    s.active.store(workers, Ordering::Relaxed);
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| {
                loop {
                    let Some((p, name)) = queue.lock().unwrap().pop_front() else { break };
                    let node = scan_dir(s, &p, name, 1);
                    let mut r = s.root.lock().unwrap();
                    r.add(node);
                    r.sort();
                    drop(r);
                    s.pending.fetch_sub(1, Ordering::Relaxed);
                    ctx.request_repaint();
                }
                s.active.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
}

/// Lit un dossier : ses fichiers et ses liens dans le nœud, ses sous-dossiers à part.
fn read_level(s: &Scan, path: &Path) -> (Node, Vec<(PathBuf, String)>) {
    let mut n = Node::default();
    let mut subdirs = Vec::new();
    let rd = match fs::read_dir(path) {
        Ok(r) => r,
        Err(_) => {
            n.denied = true;
            n.denied_below = 1;
            return (n, subdirs);
        }
    };
    let mut files: Vec<(String, u64, u64)> = Vec::new();
    for e in rd.flatten() {
        if s.cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(m) = e.metadata() else { continue };
        let a = m.file_attributes();
        let name = e.file_name().to_string_lossy().into_owned();
        if a & ops::REPARSE != 0 {
            // Pour un lien, `is_dir()` répond non : on regarde l'attribut « dossier ».
            if a & 0x10 != 0 {
                let link = fs::read_link(e.path()).ok().map(ops::clean);
                n.children.push(Node { name, link: Some(link.unwrap_or_default()), ..Default::default() });
            }
            continue;
        }
        if m.is_dir() {
            subdirs.push((e.path(), name));
            continue;
        }
        let mt = m.last_write_time();
        n.modified = n.modified.max(mt);
        n.files += 1;
        s.files.fetch_add(1, Ordering::Relaxed);
        if a & CLOUD != 0 {
            n.cloud_bytes += m.len();
            continue;
        }
        n.size += m.len();
        s.bytes.fetch_add(m.len(), Ordering::Relaxed);
        files.push((name, m.len(), mt));
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));
    for f in files {
        if n.top_files.len() < TOP_FILES && f.1 >= MIN_FILE {
            n.top_files.push(f);
        } else {
            n.other_files += 1;
            n.other_bytes += f.1;
        }
    }
    (n, subdirs)
}

/// Analyse complète d'un dossier. Près de la racine, les sous-dossiers partent sur d'autres
/// threads tant qu'il y a des cœurs libres.
fn scan_dir(s: &Scan, path: &Path, name: String, depth: u32) -> Node {
    let (mut n, subdirs) = read_level(s, path);
    n.name = name;
    let kids: Vec<Node> = if depth < 6 && subdirs.len() > 1 {
        std::thread::scope(|sc| {
            let mut handles = Vec::new();
            let mut out = Vec::new();
            for (p, nm) in subdirs {
                if s.active.load(Ordering::Relaxed) < s.max_threads {
                    s.active.fetch_add(1, Ordering::Relaxed);
                    handles.push(sc.spawn(move || {
                        let r = scan_dir(s, &p, nm, depth + 1);
                        s.active.fetch_sub(1, Ordering::Relaxed);
                        r
                    }));
                } else {
                    out.push(scan_dir(s, &p, nm, depth + 1));
                }
            }
            out.extend(handles.into_iter().map(|h| h.join().unwrap_or_default()));
            out
        })
    } else {
        subdirs.into_iter().map(|(p, nm)| scan_dir(s, &p, nm, depth + 1)).collect()
    };
    for k in kids {
        n.add(k);
    }
    n.sort();
    n
}

// ------------------------------------------------------------------ lignes affichées

pub enum Kind {
    /// Dossier : a-t-il quelque chose à déplier, est-il déplié.
    Dir { has_kids: bool, open: bool },
    Link(PathBuf),
    File,
    /// « N autres fichiers » d'un dossier.
    Others,
}

pub struct Row {
    pub depth: usize,
    pub path: String,
    pub name: String,
    pub size: u64,
    /// Taille du dossier parent (pour la barre de pourcentage).
    pub parent_size: u64,
    pub files: u64,
    pub modified: u64,
    pub denied: bool,
    pub kind: Kind,
}

/// Lignes visibles de l'arbre, dans l'ordre : `open` contient les chemins dépliés (en minuscules).
pub fn rows(node: &Node, path: &str, open: &HashSet<String>, out: &mut Vec<Row>) {
    push_children(node, path, 0, open, out);
}

fn push_children(node: &Node, path: &str, depth: usize, open: &HashSet<String>, out: &mut Vec<Row>) {
    let parent = node.size.max(1);
    let join = |name: &str| format!("{}\\{name}", path.trim_end_matches('\\'));
    // Dossiers et gros fichiers mêlés, du plus gros au plus petit.
    let mut files = node.top_files.iter().peekable();
    for c in &node.children {
        while let Some(f) = files.next_if(|f| f.1 > c.size) {
            out.push(file_row(f, &join(&f.0), depth, parent));
        }
        let p = join(&c.name);
        if let Some(t) = &c.link {
            out.push(Row {
                depth,
                path: p,
                name: c.name.clone(),
                size: 0,
                parent_size: parent,
                files: 0,
                modified: 0,
                denied: false,
                kind: Kind::Link(t.clone()),
            });
            continue;
        }
        let has_kids = !c.children.is_empty() || !c.top_files.is_empty() || c.other_files > 0;
        let is_open = open.contains(&p.to_lowercase());
        out.push(Row {
            depth,
            path: p.clone(),
            name: c.name.clone(),
            size: c.size,
            parent_size: parent,
            files: c.files,
            modified: c.modified,
            denied: c.denied,
            kind: Kind::Dir { has_kids, open: is_open },
        });
        if is_open {
            push_children(c, &p, depth + 1, open, out);
        }
    }
    for f in files {
        out.push(file_row(f, &join(&f.0), depth, parent));
    }
    if node.other_files > 0 {
        out.push(Row {
            depth,
            path: format!("{}\\", path.trim_end_matches('\\')),
            name: format!("{} autre(s) fichier(s)", node.other_files),
            size: node.other_bytes,
            parent_size: parent,
            files: node.other_files,
            modified: 0,
            denied: false,
            kind: Kind::Others,
        });
    }
}

fn file_row(f: &(String, u64, u64), path: &str, depth: usize, parent: u64) -> Row {
    Row {
        depth,
        path: path.to_string(),
        name: f.0.clone(),
        size: f.1,
        parent_size: parent,
        files: 1,
        modified: f.2,
        denied: false,
        kind: Kind::File,
    }
}

/// FILETIME -> "15/12/2026", à l'heure locale.
pub fn date(ft: u64) -> String {
    if ft == 0 {
        return String::new();
    }
    unsafe {
        let utc = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let mut local: FILETIME = std::mem::zeroed();
        let mut st: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToLocalFileTime(&utc, &mut local) == 0 || FileTimeToSystemTime(&local, &mut st) == 0 {
            return String::new();
        }
        format!("{:02}/{:02}/{}", st.wDay, st.wMonth, st.wYear)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_sizes_add_up_and_sort() {
        let base = std::env::temp_dir().join(format!("lm-tree-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        fs::create_dir_all(base.join("gros").join("dedans")).unwrap();
        fs::create_dir_all(base.join("petit")).unwrap();
        fs::create_dir_all(base.join("vide")).unwrap();
        fs::write(base.join("gros").join("dedans").join("a.bin"), vec![0u8; 3 << 20]).unwrap();
        fs::write(base.join("gros").join("b.bin"), vec![0u8; 2 << 20]).unwrap();
        for i in 0..5 {
            fs::write(base.join("petit").join(format!("{i}.txt")), "x".repeat(100)).unwrap();
        }
        fs::write(base.join("racine.bin"), vec![0u8; 1 << 20]).unwrap();
        ops::make_junction(&base.join("lien"), &base.join("gros")).unwrap();

        let s = Scan::start(base.clone(), eframe::egui::Context::default());
        while !s.done.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let r = s.root.lock().unwrap().clone();
        assert_eq!(r.size, (3 << 20) + (2 << 20) + 500 + (1 << 20), "la jonction n'est pas suivie");
        assert_eq!(r.files, 8);
        assert_eq!(r.dirs, 4);
        assert_eq!(r.children[0].name, "gros", "trié par taille");
        assert_eq!(r.find(&["GROS".into(), "dedans".into()]).unwrap().size, 3 << 20);
        assert!(r.children.iter().any(|c| c.name == "lien" && c.link.is_some()));
        let petit = r.find(&["petit".into()]).unwrap();
        assert_eq!((petit.other_files, petit.other_bytes, petit.top_files.len()), (5, 500, 0), "petits fichiers regroupés");

        // Lignes : racine.bin (1 Mo) passe entre « gros » (5 Mo) et « petit ».
        let mut open = HashSet::new();
        let root_path = base.display().to_string();
        let mut out = Vec::new();
        rows(&r, &root_path, &open, &mut out);
        let names: Vec<&str> = out.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names[..2], ["gros", "racine.bin"]);
        open.insert(format!("{root_path}\\gros").to_lowercase());
        out.clear();
        rows(&r, &root_path, &open, &mut out);
        assert_eq!(out[1].name, "dedans");
        assert_eq!(out[1].depth, 1);
        assert_eq!(out[2].name, "b.bin");
        assert!(!date(r.modified).is_empty());
        let _ = ops::remove_any(&base);
    }

    /// Mesure sur un vrai dossier : LM_SCAN=C:\ cargo test --release bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_real_folder() {
        let path = PathBuf::from(std::env::var("LM_SCAN").unwrap_or_else(|_| r"C:\".into()));
        let s = Scan::start(path, eframe::egui::Context::default());
        while !s.done.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let r = s.root.lock().unwrap();
        println!("{} en {:.1} s : {} fichiers, {} dossiers, {} inaccessibles, {} en ligne", ops::human(r.size), s.elapsed_secs(), r.files, r.dirs, r.denied_below, ops::human(r.cloud_bytes));
        for c in r.children.iter().take(8) {
            println!("  {:>10}  {}", ops::human(c.size), c.name);
        }
    }
}
