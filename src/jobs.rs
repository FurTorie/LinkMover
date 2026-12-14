//! Tâches longues exécutées dans un thread : déplacer, annuler, restaurer une sauvegarde.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

use crate::history::{self, Entry};
use crate::ops::{self, Progress};
use crate::procs;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Err,
}

#[derive(Default)]
pub struct Shared {
    pub running: bool,
    pub title: String,
    pub step: String,
    pub log: Vec<(Level, String)>,
    pub last: Option<Result<String, String>>,
}

#[derive(Clone)]
pub struct Worker {
    pub shared: Arc<Mutex<Shared>>,
    pub prog: Arc<Progress>,
    pub ctx: eframe::egui::Context,
    pub history: Arc<Mutex<Vec<Entry>>>,
}

impl Worker {
    pub fn log(&self, lvl: Level, msg: impl Into<String>) {
        let line = format!("{}  {}", ops::now_display(), msg.into());
        self.shared.lock().unwrap().log.push((lvl, line));
        self.ctx.request_repaint();
    }
    fn step(&self, msg: impl Into<String>) {
        let m = msg.into();
        self.log(Level::Info, format!("▶ {m}"));
        self.shared.lock().unwrap().step = m;
    }
}

/// Options communes : fermer des applis, arrêter un service.
#[derive(Clone, Default)]
pub struct Blockers {
    pub kill: bool,
    /// Noms de process (normalisés, sans .exe) à fermer.
    pub names: Vec<String>,
    pub service: String,
}

pub struct MoveOpts {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub backup_root: Option<PathBuf>,
    pub blockers: Blockers,
}

pub struct RestoreOpts {
    pub id: u64,
    pub from_backup: bool,
    pub delete_target: bool,
    pub blockers: Blockers,
}

// ---------------------------------------------------------------- helpers

fn kill_now(w: &Worker, b: &Blockers, folder: &Path, also: Option<&Path>) {
    if !b.kill {
        return;
    }
    let n = procs::kill_matching(&b.names, folder, also);
    if n > 0 {
        w.log(Level::Warn, format!("{n} process fermé(s)"));
        sleep(Duration::from_millis(1500));
    }
}

fn stop_service(w: &Worker, name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    let (_, q) = ops::run_hidden("sc", &["query", name]);
    if !q.contains("RUNNING") {
        w.log(Level::Info, format!("Service {name} : pas démarré"));
        return false;
    }
    w.step(format!("Arrêt du service {name}"));
    ops::run_hidden("sc", &["stop", name]);
    for _ in 0..30 {
        sleep(Duration::from_millis(500));
        if ops::run_hidden("sc", &["query", name]).1.contains("STOPPED") {
            w.log(Level::Ok, format!("Service {name} arrêté"));
            return true;
        }
    }
    w.log(Level::Warn, format!("Impossible d'arrêter {name} (droits admin nécessaires ?)"));
    false
}

fn start_service(w: &Worker, name: &str) {
    let (ok, _) = ops::run_hidden("sc", &["start", name.trim()]);
    if ok {
        w.log(Level::Ok, format!("Service {} relancé", name.trim()));
    } else {
        w.log(Level::Warn, format!("Le service {} n'a pas pu être relancé", name.trim()));
    }
}

fn copy_verified(w: &Worker, from: &Path, to: &Path, what: &str, retry: impl Fn()) -> Result<ops::Stats, String> {
    let s = ops::stats(from);
    w.prog.reset(s.bytes);
    w.log(Level::Info, format!("{what} : {} fichiers, {}", s.files, ops::human(s.bytes)));
    ops::copy_tree(from, to, true, &w.prog)?;
    let mut d = ops::stats(to);
    let mut s2 = ops::stats(from);
    if s2 != d {
        w.log(Level::Warn, "Des fichiers ont changé pendant la copie, deuxième passe…");
        retry();
        w.prog.reset(s2.bytes);
        ops::copy_tree(from, to, true, &w.prog)?;
        d = ops::stats(to);
        s2 = ops::stats(from);
    }
    if s2 != d {
        return Err(format!(
            "Vérification échouée ({what}) : original {} fichiers / {} octets, copie {} fichiers / {} octets. \
             Une appli écrit sans doute encore dedans.",
            s2.files, s2.bytes, d.files, d.bytes
        ));
    }
    w.log(Level::Ok, format!("{what} vérifiée : {} fichiers, {} octets", d.files, d.bytes));
    Ok(d)
}

fn rename_retry(w: &Worker, from: &Path, to: &Path, retry: impl Fn()) -> Result<(), String> {
    let mut last = String::new();
    for i in 0..12 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e.to_string();
                if i == 0 {
                    w.log(Level::Warn, format!("Dossier verrouillé ({last}), nouvelles tentatives…"));
                }
                retry();
                sleep(Duration::from_millis(700));
            }
        }
    }
    Err(format!(
        "{} reste verrouillé : {last}. Ferme l'appli qui l'utilise (ou coche « Fermer les applis ») et réessaie.",
        from.display()
    ))
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let leaf = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    p.with_file_name(format!("{leaf}{suffix}"))
}

fn check_space(path: &Path, needed: u64) -> Result<(), String> {
    if let Some(free) = ops::free_space(path) {
        let margin = 512 * 1024 * 1024;
        if free < needed + margin {
            return Err(format!(
                "Pas assez de place sur {} : il faut {}, il reste {}",
                ops::drive_of(path),
                ops::human(needed + margin),
                ops::human(free)
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- déplacer

pub fn do_move(w: &Worker, o: MoveOpts) -> Result<String, String> {
    let svc_stopped = stop_service(w, &o.blockers.service);
    let r = move_inner(w, &o);
    if svc_stopped {
        start_service(w, &o.blockers.service);
    }
    r
}

fn move_inner(w: &Worker, o: &MoveOpts) -> Result<String, String> {
    let src = &o.source;
    let dst = &o.dest;
    if !src.is_dir() {
        return Err(format!("{} n'existe pas ou n'est pas un dossier", src.display()));
    }
    if ops::is_reparse(src) {
        return Err(format!("{} est déjà une jonction / un lien", src.display()));
    }
    if let Some(why) = ops::forbidden(src) {
        return Err(format!("Refusé : {why}"));
    }
    if ops::is_inside(dst, src) || ops::is_inside(src, dst) {
        return Err("La destination ne peut pas être dans la source (ni l'inverse)".into());
    }
    let old = with_suffix(src, ".__old");
    if old.exists() {
        return Err(format!("{} existe déjà (ancien essai ?). Vérifie-le à la main.", old.display()));
    }

    w.step("Analyse du dossier");
    let st = ops::stats(src);
    w.log(Level::Info, format!("{} : {} fichiers, {}", src.display(), st.files, ops::human(st.bytes)));
    if st.links > 0 {
        w.log(Level::Warn, format!("{} lien(s) symbolique(s) dedans : ils seront recréés si Windows l'autorise", st.links));
    }
    let needed = st.bytes * if o.backup_root.is_some() { 2 } else { 1 };
    check_space(dst, needed)?;

    let retry = || kill_now(w, &o.blockers, src, None);
    retry();

    let mut backup: Option<String> = None;
    if let Some(root) = &o.backup_root {
        let leaf = src.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let bdir = root.join(format!("{leaf}-{}", ops::now_stamp()));
        w.step(format!("Sauvegarde dans {}", bdir.display()));
        copy_verified(w, src, &bdir, "Sauvegarde", &retry)?;
        backup = Some(bdir.display().to_string());
    }

    w.step(format!("Copie vers {}", dst.display()));
    let d = copy_verified(w, src, dst, "Copie", &retry)?;

    w.step("Bascule : jonction");
    retry();
    rename_retry(w, src, &old, &retry)?;
    if let Err(e) = ops::make_junction(src, dst) {
        let _ = fs::remove_dir(src);
        let _ = fs::rename(&old, src);
        return Err(format!("Création de la jonction impossible ({e}). Original remis en place."));
    }
    if fs::read_dir(src).is_err() {
        let _ = fs::remove_dir(src);
        let _ = fs::rename(&old, src);
        return Err("La jonction ne fonctionne pas. Original remis en place.".into());
    }
    w.log(Level::Ok, format!("Jonction {} → {}", src.display(), dst.display()));

    w.step("Suppression de l'ancien dossier");
    if !ops::remove_any(&old) {
        w.log(Level::Warn, format!("{} n'a pas pu être supprimé entièrement, supprime-le à la main", old.display()));
    }

    {
        let mut h = w.history.lock().unwrap();
        let id = history::next_id(&h);
        h.push(Entry {
            id,
            date: ops::now_display(),
            source: src.display().to_string(),
            target: dst.display().to_string(),
            backup,
            bytes: d.bytes,
            restored: None,
            imported: false,
        });
        history::save(&h);
    }
    Ok(format!("{} déplacé ({})", src.display(), ops::human(d.bytes)))
}

// ---------------------------------------------------------------- annuler / restaurer

pub fn do_restore(w: &Worker, o: RestoreOpts) -> Result<String, String> {
    let svc_stopped = stop_service(w, &o.blockers.service);
    let r = restore_inner(w, &o);
    if svc_stopped {
        start_service(w, &o.blockers.service);
    }
    r
}

fn restore_inner(w: &Worker, o: &RestoreOpts) -> Result<String, String> {
    let e = w
        .history
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.id == o.id)
        .cloned()
        .ok_or("Entrée introuvable dans l'historique")?;
    let source = PathBuf::from(&e.source);
    let target = PathBuf::from(&e.target);
    let from = if o.from_backup {
        PathBuf::from(e.backup.as_deref().ok_or("Pas de sauvegarde pour cette liaison")?)
    } else {
        target.clone()
    };
    if !from.is_dir() {
        return Err(format!("{} est introuvable", from.display()));
    }

    w.step("Analyse");
    let st = ops::stats(&from);
    check_space(&source, st.bytes)?;

    let retry = || kill_now(w, &o.blockers, &source, Some(&target));
    retry();

    let tmp = with_suffix(&source, ".__restauration");
    if tmp.exists() {
        ops::remove_any(&tmp);
    }
    w.step(format!("Copie de {} vers {}", from.display(), source.display()));
    copy_verified(w, &from, &tmp, "Copie", &retry)?;

    w.step("Bascule");
    retry();
    if ops::is_reparse(&source) {
        let mut ok = false;
        for _ in 0..10 {
            if fs::remove_dir(&source).is_ok() {
                ok = true;
                break;
            }
            retry();
            sleep(Duration::from_millis(700));
        }
        if !ok {
            ops::remove_any(&tmp);
            return Err("La jonction est verrouillée, impossible de la retirer. Ferme les applis et réessaie.".into());
        }
        w.log(Level::Ok, "Jonction retirée (les fichiers sur l'autre disque ne sont pas touchés)");
    } else if source.exists() {
        let keep = with_suffix(&source, &format!(".__avant-restauration-{}", ops::now_stamp()));
        rename_retry(w, &source, &keep, &retry)?;
        w.log(Level::Info, format!("Ancien dossier gardé dans {}", keep.display()));
    }
    if let Err(er) = fs::rename(&tmp, &source) {
        return Err(format!("Renommage final impossible ({er}). Les fichiers restaurés sont dans {}", tmp.display()));
    }
    w.log(Level::Ok, format!("{} restauré sur {}", source.display(), ops::drive_of(&source)));

    if o.delete_target && !o.from_backup {
        w.step(format!("Suppression de {}", target.display()));
        if !ops::remove_any(&target) {
            w.log(Level::Warn, format!("{} n'a pas pu être supprimé entièrement", target.display()));
        }
    }

    {
        let mut h = w.history.lock().unwrap();
        if let Some(x) = h.iter_mut().find(|x| x.id == o.id) {
            x.restored = Some(ops::now_display());
        }
        history::save(&h);
    }
    Ok(format!("{} est de nouveau sur {}", source.display(), ops::drive_of(&source)))
}

pub fn do_delete_backup(w: &Worker, id: u64) -> Result<String, String> {
    let b = w
        .history
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.id == id)
        .and_then(|e| e.backup.clone())
        .ok_or("Pas de sauvegarde")?;
    w.step(format!("Suppression de la sauvegarde {b}"));
    if !ops::remove_any(Path::new(&b)) {
        return Err(format!("{b} n'a pas pu être supprimé entièrement"));
    }
    let mut h = w.history.lock().unwrap();
    if let Some(x) = h.iter_mut().find(|x| x.id == id) {
        x.backup = None;
    }
    history::save(&h);
    Ok("Sauvegarde supprimée".into())
}

pub fn do_import(w: &Worker) -> Result<String, String> {
    w.step("Recherche des jonctions existantes");
    let mut roots = vec![(PathBuf::from(r"C:\ProgramData"), 2), (PathBuf::from(r"C:\"), 0)];
    if let Ok(p) = std::env::var("USERPROFILE") {
        roots.insert(0, (PathBuf::from(p), 6));
    }
    let found = history::find_junctions(&roots);
    let mut h = w.history.lock().unwrap();
    let mut added = 0;
    for (link, target) in found {
        let known = h
            .iter()
            .any(|e| e.restored.is_none() && ops::same_path(Path::new(&e.source), &link));
        if known {
            continue;
        }
        let id = history::next_id(&h);
        let bytes = ops::stats(&target).bytes;
        w.log(Level::Info, format!("Trouvée : {} → {}", link.display(), target.display()));
        h.push(Entry {
            id,
            date: "(importée)".into(),
            source: link.display().to_string(),
            target: target.display().to_string(),
            backup: None,
            bytes,
            restored: None,
            imported: true,
        });
        added += 1;
    }
    history::save(&h);
    Ok(format!("{added} liaison(s) importée(s)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> Worker {
        Worker {
            shared: Arc::new(Mutex::new(Shared::default())),
            prog: Arc::new(Progress::default()),
            ctx: eframe::egui::Context::default(),
            history: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn make_tree(root: &Path) {
        fs::create_dir_all(root.join("sub").join("deep")).unwrap();
        fs::write(root.join("a.txt"), "bonjour").unwrap();
        fs::write(root.join("sub").join("b.bin"), vec![7u8; 300_000]).unwrap();
        fs::write(root.join("sub").join("deep").join("c.txt"), "profond").unwrap();
        let ro = root.join("lecture-seule.txt");
        fs::write(&ro, "ro").unwrap();
        let mut p = fs::metadata(&ro).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(&ro, p).unwrap();
    }

    fn print_log(w: &Worker) {
        for (_, l) in &w.shared.lock().unwrap().log {
            println!("{l}");
        }
    }

    #[test]
    fn move_undo_backup_cycle() {
        let base = std::env::temp_dir().join(format!("lm-test-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("MonApp");
        let dest_root = base.join("I");
        make_tree(&src);
        let before = ops::stats(&src);
        let w = worker();

        // 1. Déplacement avec sauvegarde
        let r = do_move(
            &w,
            MoveOpts {
                source: src.clone(),
                dest: dest_root.join("MonApp"),
                backup_root: Some(dest_root.join("Backups")),
                blockers: Blockers::default(),
            },
        );
        print_log(&w);
        r.expect("déplacement");
        assert!(ops::is_reparse(&src), "la source doit être une jonction");
        assert_eq!(ops::link_target(&src).unwrap(), dest_root.join("MonApp"));
        assert_eq!(fs::read_to_string(src.join("sub/deep/c.txt")).unwrap(), "profond");
        assert!(!base.join("C").join("MonApp.__old").exists());
        let e = w.history.lock().unwrap()[0].clone();
        assert_eq!(e.status(), history::Status::Active);
        let bk = PathBuf::from(e.backup.clone().unwrap());
        assert_eq!(ops::stats(&bk), before);
        assert!(history::file().exists(), "historique sauvegardé");

        // 2. Annulation (remettre sur C), avec suppression de la copie
        fs::write(src.join("nouveau.txt"), "ajouté après déplacement").unwrap();
        let r = do_restore(&w, RestoreOpts { id: e.id, from_backup: false, delete_target: true, blockers: Blockers::default() });
        print_log(&w);
        r.expect("annulation");
        assert!(!ops::is_reparse(&src) && src.is_dir(), "la source doit être un vrai dossier");
        assert_eq!(fs::read_to_string(src.join("nouveau.txt")).unwrap(), "ajouté après déplacement");
        assert!(!dest_root.join("MonApp").exists(), "copie supprimée");
        assert_eq!(w.history.lock().unwrap()[0].status(), history::Status::Restored);

        // 3. Restaurer la sauvegarde (état d'avant) sur un vrai dossier
        let r = do_restore(&w, RestoreOpts { id: e.id, from_backup: true, delete_target: false, blockers: Blockers::default() });
        print_log(&w);
        r.expect("restauration sauvegarde");
        assert_eq!(ops::stats(&src), before);
        assert!(!src.join("nouveau.txt").exists());
        let kept = fs::read_dir(base.join("C"))
            .unwrap()
            .flatten()
            .any(|x| x.file_name().to_string_lossy().contains(".__avant-restauration-"));
        assert!(kept, "l'ancien contenu est gardé à côté");

        // 4. Supprimer la sauvegarde
        do_delete_backup(&w, e.id).expect("suppression sauvegarde");
        assert!(!bk.exists());

        // 5. Refus : déjà une jonction / destination dans la source
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: src.join("x"), backup_root: None, blockers: Blockers::default() });
        assert!(r.is_err());

        let _ = ops::remove_any(&base);
    }

    #[test]
    fn locked_folder_is_left_intact() {
        let base = std::env::temp_dir().join(format!("lm-lock-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("Verrou");
        make_tree(&src);
        // Un process externe garde le dossier ouvert (répertoire courant) -> renommage impossible.
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 30 127.0.0.1 >nul"])
            .current_dir(src.join("sub"))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let w = worker();
        let r = do_move(
            &w,
            MoveOpts { source: src.clone(), dest: base.join("I").join("Verrou"), backup_root: None, blockers: Blockers::default() },
        );
        print_log(&w);
        let _ = child.kill();
        let _ = child.wait();
        assert!(r.is_err(), "doit échouer proprement");
        assert!(!ops::is_reparse(&src) && src.join("a.txt").exists(), "l'original est intact");
        assert!(w.history.lock().unwrap().is_empty());
        let _ = ops::remove_any(&base);
    }
}

