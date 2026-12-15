//! Tâches longues exécutées dans un thread : déplacer, annuler, restaurer une sauvegarde.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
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
    pub force: Force,
}

/// « Forcer » : fermer les programmes que Windows signale comme bloquant le dossier.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Force {
    pub on: bool,
    /// Y compris les morceaux de l'interface de Windows qui redémarrent seuls (Explorateur…).
    pub shell: bool,
}

impl Force {
    pub const OFF: Force = Force { on: false, shell: false };
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ON: Force = Force { on: true, shell: false };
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

/// Copie puis compare nombre de fichiers et octets. `strict` : une différence est une erreur ;
/// sinon (dossier encore utilisé, synchro finale prévue plus tard) ce n'est qu'un avertissement.
fn copy_verified(w: &Worker, from: &Path, to: &Path, what: &str, strict: bool, retry: impl Fn()) -> Result<ops::Stats, String> {
    let s = ops::stats(from);
    w.prog.reset(s.bytes);
    w.prog.skip_locked.store(!strict, Ordering::Relaxed);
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
    let skipped = w.prog.skipped.lock().unwrap().len();
    if skipped > 0 {
        w.log(
            Level::Warn,
            format!("{what} : {skipped} fichier(s) ouverts en exclusivité par un programme, sautés pour l'instant"),
        );
    }
    if s2 != d && !strict {
        w.log(
            Level::Warn,
            format!(
                "{what} : le dossier change encore ({} fichiers sur l'original, {} sur la copie). \
                 Les derniers changements seront recopiés juste après le renommage, quand plus rien n'écrit dedans.",
                s2.files, d.files
            ),
        );
        return Ok(d);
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

fn names_of(p: &[procs::Proc]) -> String {
    let mut v: Vec<String> = p.iter().map(|p| format!("{} (pid {})", p.name, p.pid)).collect();
    v.dedup();
    v.join(", ")
}

/// Renomme en réessayant. `force` : à chaque échec, demande à Windows quels programmes ont
/// un fichier du dossier ouvert et les ferme.
fn rename_retry(w: &Worker, from: &Path, to: &Path, force: Force, retry: impl Fn()) -> Result<(), String> {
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
                if force.on {
                    let (ok, keep) = procs::lockers(from, force.shell);
                    if !ok.is_empty() {
                        w.log(Level::Warn, format!("Forcer : fermeture de {}", names_of(&ok)));
                        for p in &ok {
                            procs::kill(p.pid);
                        }
                        // Certains (Explorateur, menu Démarrer…) redémarrent et rouvrent leurs
                        // fichiers en moins d'une seconde : on retente le renommage aussitôt.
                        for _ in 0..150 {
                            if fs::rename(from, to).is_ok() {
                                return Ok(());
                            }
                            sleep(Duration::from_millis(20));
                        }
                    }
                    if !keep.is_empty() && i == 0 {
                        w.log(Level::Warn, format!("Bloqué aussi par des programmes système, non fermés : {}", names_of(&keep)));
                    }
                }
                sleep(Duration::from_millis(700));
            }
        }
    }
    let (ok, keep) = procs::lockers(from, false);
    let who = names_of(&[ok, keep].concat());
    let who = if who.is_empty() {
        "Windows ne voit aucun fichier ouvert : c'est peut-être une fenêtre de l'Explorateur ou une invite de commandes ouverte dans ce dossier.".to_string()
    } else {
        format!("Programmes qui le bloquent : {who}.")
    };
    Err(format!(
        "{} reste verrouillé : {last}. {who} {}",
        from.display(),
        if force.shell {
            ""
        } else if force.on {
            "Si ce sont des programmes de Windows, coche aussi « Forcer aussi Windows »."
        } else {
            "Coche « Forcer » pour les fermer automatiquement, puis relance : la copie déjà faite est reprise."
        }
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

/// Crée la jonction `src` → `dst` sans fenêtre de course : `mklink` crée d'abord un dossier
/// vide puis le transforme en jonction, et un programme qui écrit dedans entre les deux la fait
/// échouer. On la crée donc sous un nom temporaire, puis on la renomme d'un coup.
/// Si un programme a recréé `src` entre-temps (un cache, par exemple), son contenu, plus récent,
/// est versé dans `dst` avant de mettre la jonction à sa place.
fn place_junction(w: &Worker, src: &Path, dst: &Path, force: Force, retry: &impl Fn()) -> Result<(), String> {
    let tmp = with_suffix(src, ".__jonction");
    if ops::is_reparse(&tmp) {
        let _ = fs::remove_dir(&tmp);
    }
    ops::make_junction(&tmp, dst).map_err(|e| format!("Création de la jonction impossible ({e})."))?;
    let mut last = String::new();
    let mut recreated: Vec<PathBuf> = Vec::new();
    let mut placed = false;
    for i in 0..20 {
        if fs::symlink_metadata(src).is_ok() && !ops::is_reparse(src) {
            // Mis de côté, puis jonction posée aussitôt : le contenu est versé après,
            // pour ne pas laisser au programme le temps de recréer le dossier.
            let fresh = with_suffix(src, &format!(".__recree-{}-{i}", ops::now_stamp()));
            if rename_retry(w, src, &fresh, force, retry).is_ok() {
                recreated.push(fresh);
            }
        }
        match fs::rename(&tmp, src) {
            Ok(()) => {
                placed = true;
                break;
            }
            Err(e) => last = e.to_string(),
        }
        sleep(Duration::from_millis(50));
    }
    if !recreated.is_empty() {
        w.log(Level::Warn, format!("Un programme a recréé {} pendant la bascule : son contenu est versé dans la copie", src.display()));
    }
    for fresh in &recreated {
        // Contenu plus récent que la copie : il l'écrase (sans miroir, rien n'est supprimé).
        if ops::copy_tree(fresh, dst, false, &Progress::default()).is_ok() && ops::remove_any(fresh) {
            continue;
        }
        w.log(Level::Warn, format!("{} n'a pas pu être versé entièrement, il est gardé", fresh.display()));
    }
    if placed {
        return Ok(());
    }
    let _ = fs::remove_dir(&tmp);
    Err(format!("Impossible de mettre la jonction à la place de {} ({last}).", src.display()))
}

/// Remet l'original (renommé en `old`) à sa place après un échec, et dit ce qu'il en est vraiment.
fn put_back(w: &Worker, src: &Path, old: &Path) -> String {
    if fs::symlink_metadata(src).is_ok() {
        if ops::is_reparse(src) || fs::remove_dir(src).is_ok() {
            let _ = fs::remove_dir(src);
        } else {
            // Recréé par un programme et pas vide : on le met de côté plutôt que de le perdre.
            let aside = with_suffix(src, &format!(".__recree-{}", ops::now_stamp()));
            if fs::rename(src, &aside).is_ok() {
                w.log(Level::Warn, format!("Dossier recréé par un programme mis de côté : {}", aside.display()));
            }
        }
    }
    match fs::rename(old, src) {
        Ok(()) => "Original remis en place.".into(),
        Err(e) => format!(
            "ATTENTION : l'original est resté dans {} ({e}). Ferme les programmes qui recréent {} puis renomme-le à la main.",
            old.display(),
            src.display()
        ),
    }
}

// ---------------------------------------------------------------- déplacer

pub fn do_move(w: &Worker, o: MoveOpts) -> Result<String, String> {
    let svc_stopped = stop_service(w, &o.blockers.service);
    let r = move_inner(w, &o);
    if svc_stopped {
        start_service(w, &o.blockers.service);
    }
    if o.force.shell && procs::ensure_explorer() {
        w.log(Level::Info, "Explorateur relancé");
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
    // Une copie partielle d'un essai précédent est reprise : seul ce qui manque compte.
    let todo = ops::bytes_to_copy(src, dst);
    if todo < st.bytes {
        w.log(
            Level::Info,
            format!("Copie partielle trouvée dans {} : {} déjà copiés, reprise", dst.display(), ops::human(st.bytes - todo)),
        );
    }
    let needed = todo + if o.backup_root.is_some() { st.bytes } else { 0 };
    check_space(dst, needed)?;

    let retry = || kill_now(w, &o.blockers, src, None);
    retry();

    let mut backup: Option<String> = None;
    if let Some(root) = &o.backup_root {
        let leaf = src.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let bdir = root.join(format!("{leaf}-{}", ops::now_stamp()));
        w.step(format!("Sauvegarde dans {}", bdir.display()));
        copy_verified(w, src, &bdir, "Sauvegarde", false, &retry)?;
        backup = Some(bdir.display().to_string());
    }

    // Copie pendant que le dossier est peut-être encore utilisé (un cache, par exemple) :
    // une différence n'est pas bloquante, la synchro finale la rattrape.
    w.step(format!("Copie vers {}", dst.display()));
    copy_verified(w, src, dst, "Copie", false, &retry)?;

    w.step("Bascule : renommage de l'original");
    retry();
    rename_retry(w, src, &old, o.force, &retry)?;

    // Le renommage a réussi : plus aucun programme n'a le dossier ouvert, il est figé.
    // On recopie les derniers changements, puis la vérification doit être exacte.
    w.step("Synchro finale");
    let mut final_sync = copy_verified(w, &old, dst, "Synchro finale", true, || {});
    if let Err(e) = &final_sync {
        // Un programme garde encore des fichiers ouverts (le renommage l'autorise s'il les a
        // ouverts en partage « suppression », comme le pilote NVIDIA avec son cache).
        let (ok, keep) = procs::lockers(&old, o.force.shell);
        if o.force.on && !ok.is_empty() {
            w.log(Level::Warn, format!("Forcer : fermeture de {}", names_of(&ok)));
            for p in &ok {
                procs::kill(p.pid);
            }
            sleep(Duration::from_millis(1500));
            final_sync = copy_verified(w, &old, dst, "Synchro finale", true, || {});
        } else if !ok.is_empty() || !keep.is_empty() {
            let who = names_of(&[ok, keep].concat());
            let hint = if o.force.on { "" } else { " Coche « Forcer » pour les fermer automatiquement." };
            final_sync = Err(format!("{e} Programmes qui gardent des fichiers ouverts : {who}.{hint}"));
        }
    }
    let d = match final_sync {
        Ok(d) => d,
        Err(e) => return Err(format!("{e} {} Relance pour reprendre.", put_back(w, src, &old))),
    };

    w.step("Bascule : jonction");
    if let Err(e) = place_junction(w, src, dst, o.force, &retry) {
        return Err(format!("{e} {}", put_back(w, src, &old)));
    }
    if fs::read_dir(src).is_err() {
        return Err(format!("La jonction ne fonctionne pas. {}", put_back(w, src, &old)));
    }
    w.log(Level::Ok, format!("Jonction {} → {}", src.display(), dst.display()));

    w.step("Suppression de l'ancien dossier");
    if ops::stats(&old) != d {
        // Un programme écrivait encore dans un fichier déjà ouvert : on ne jette rien.
        w.log(
            Level::Warn,
            format!("{} a encore changé après la synchro : gardé par prudence, compare-le puis supprime-le à la main", old.display()),
        );
    } else if !ops::remove_any(&old) {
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

// ---------------------------------------------------------------- redéplacer

pub struct RelocateOpts {
    pub id: u64,
    /// Nouvel emplacement de la copie (ex. D:\C-Offload\gradle).
    pub new_target: PathBuf,
    pub blockers: Blockers,
    pub force: Force,
}

/// Déplace la copie d'une liaison active vers un autre emplacement (souvent un autre disque) et
/// redirige la jonction ; l'emplacement d'origine sur C: ne change pas.
pub fn do_relocate(w: &Worker, o: RelocateOpts) -> Result<String, String> {
    let svc_stopped = stop_service(w, &o.blockers.service);
    let r = relocate_inner(w, &o);
    if svc_stopped {
        start_service(w, &o.blockers.service);
    }
    if o.force.shell && procs::ensure_explorer() {
        w.log(Level::Info, "Explorateur relancé");
    }
    r
}

fn relocate_inner(w: &Worker, o: &RelocateOpts) -> Result<String, String> {
    let e = w.history.lock().unwrap().iter().find(|e| e.id == o.id).cloned().ok_or("Entrée introuvable dans l'historique")?;
    if e.status() != history::Status::Active {
        return Err("Seule une liaison active peut être redéplacée".into());
    }
    let src = PathBuf::from(&e.source);
    let old_t = PathBuf::from(&e.target);
    let new_t = o.new_target.clone();
    if ops::same_path(&old_t, &new_t) {
        return Err("La nouvelle destination est l'emplacement actuel".into());
    }
    if ops::is_inside(&new_t, &old_t) || ops::is_inside(&old_t, &new_t) {
        return Err("La nouvelle destination ne peut pas être dans l'emplacement actuel (ni l'inverse)".into());
    }
    if ops::is_inside(&new_t, &src) {
        return Err("La nouvelle destination ne peut pas être dans le dossier lié lui-même".into());
    }
    let parked = with_suffix(&old_t, ".__old");
    if parked.exists() {
        return Err(format!("{} existe déjà (ancien essai ?). Vérifie-le à la main.", parked.display()));
    }

    w.step("Analyse");
    let st = ops::stats(&old_t);
    w.log(Level::Info, format!("{} : {} fichiers, {}", old_t.display(), st.files, ops::human(st.bytes)));
    let todo = ops::bytes_to_copy(&old_t, &new_t);
    if todo < st.bytes {
        w.log(Level::Info, format!("Copie partielle trouvée dans {} : {} déjà copiés, reprise", new_t.display(), ops::human(st.bytes - todo)));
    }
    check_space(&new_t, todo)?;

    let retry = || kill_now(w, &o.blockers, &src, Some(&old_t));
    retry();
    w.step(format!("Copie vers {}", new_t.display()));
    copy_verified(w, &old_t, &new_t, "Copie", false, &retry)?;

    // L'ancienne copie est mise de côté : plus rien ne peut écrire dedans (la jonction pointe
    // dans le vide quelques secondes).
    w.step("Bascule : mise de côté de l'ancienne copie");
    retry();
    rename_retry(w, &old_t, &parked, o.force, &retry)?;
    let back = |w: &Worker| match fs::rename(&parked, &old_t) {
        Ok(()) => "Ancienne copie remise en place, la liaison est inchangée.".to_string(),
        Err(er) => {
            w.log(Level::Err, format!("Remise en place impossible : {er}"));
            format!("ATTENTION : l'ancienne copie est restée dans {} ({er}) : renomme-la en {} à la main.", parked.display(), old_t.display())
        }
    };

    w.step("Synchro finale");
    let d = match copy_verified(w, &parked, &new_t, "Synchro finale", true, || {}) {
        Ok(d) => d,
        Err(er) => return Err(format!("{er} {} Relance pour reprendre.", back(w))),
    };

    w.step("Bascule : jonction vers le nouvel emplacement");
    if fs::remove_dir(&src).is_err() && ops::is_reparse(&src) {
        return Err(format!("L'ancienne jonction {} ne peut pas être retirée. {}", src.display(), back(w)));
    }
    if let Err(er) = place_junction(w, &src, &new_t, o.force, &retry) {
        // On remet la jonction d'avant, vers l'ancienne copie.
        let msg = back(w);
        let _ = ops::make_junction(&src, &old_t);
        return Err(format!("{er} {msg}"));
    }
    if fs::read_dir(&src).is_err() {
        let _ = fs::remove_dir(&src);
        let msg = back(w);
        let _ = ops::make_junction(&src, &old_t);
        return Err(format!("La nouvelle jonction ne fonctionne pas. {msg}"));
    }
    w.log(Level::Ok, format!("Jonction {} → {}", src.display(), new_t.display()));

    w.step("Suppression de l'ancienne copie");
    if ops::stats(&parked) != d {
        w.log(Level::Warn, format!("{} a encore changé après la synchro : gardé par prudence, supprime-le à la main", parked.display()));
    } else if !ops::remove_any(&parked) {
        w.log(Level::Warn, format!("{} n'a pas pu être supprimé entièrement, supprime-le à la main", parked.display()));
    }

    {
        let mut h = w.history.lock().unwrap();
        if let Some(x) = h.iter_mut().find(|x| x.id == o.id) {
            x.target = new_t.display().to_string();
            x.bytes = d.bytes;
        }
        history::save(&h);
    }
    Ok(format!("{} est maintenant sur {} ({})", src.display(), new_t.display(), ops::human(d.bytes)))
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
    copy_verified(w, &from, &tmp, "Copie", true, &retry)?;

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
        rename_retry(w, &source, &keep, Force::OFF, &retry)?;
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

/// PowerShell 7, pour garder un fichier ouvert depuis un autre programme. Installé par le
    /// Microsoft Store, il n'est pas dans Program Files : on prend celui du PATH.
    fn pwsh() -> PathBuf {
        let out = std::process::Command::new("where").arg("pwsh").output().expect("where");
        let first = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().trim().to_string();
        assert!(!first.is_empty(), "PowerShell 7 (pwsh) est nécessaire pour ce test");
        PathBuf::from(first)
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
                force: Force::OFF,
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
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: src.join("x"), backup_root: None, blockers: Blockers::default(), force: Force::OFF });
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
            MoveOpts { source: src.clone(), dest: base.join("I").join("Verrou"), backup_root: None, blockers: Blockers::default(), force: Force::OFF },
        );
        print_log(&w);
        let _ = child.kill();
        let _ = child.wait();
        assert!(r.is_err(), "doit échouer proprement");
        assert!(!ops::is_reparse(&src) && src.join("a.txt").exists(), "l'original est intact");
        assert!(w.history.lock().unwrap().is_empty());
        let _ = ops::remove_any(&base);
    }

    /// Une copie partielle d'un essai précédent est reprise et ne compte pas dans la place demandée.
    #[test]
    fn partial_copy_is_resumed() {
        let base = std::env::temp_dir().join(format!("lm-resume-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("Repris");
        let dst = base.join("I").join("Repris");
        make_tree(&src);
        let total = ops::stats(&src).bytes;
        assert_eq!(ops::bytes_to_copy(&src, &dst), total);
        // Essai précédent interrompu : une partie est déjà là, plus un fichier à moitié écrit.
        ops::copy_tree(&src, &dst, true, &Progress::default()).unwrap();
        fs::write(dst.join("sub").join("b.bin"), vec![7u8; 100_000]).unwrap();
        assert_eq!(ops::bytes_to_copy(&src, &dst), 200_000, "seul ce qui manque compte");
        let w = worker();
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: dst.clone(), backup_root: None, blockers: Blockers::default(), force: Force::OFF });
        print_log(&w);
        r.expect("reprise");
        assert!(w.shared.lock().unwrap().log.iter().any(|(_, l)| l.contains("Copie partielle trouvée")));
        assert_eq!(ops::stats(&dst).bytes, total);
        assert!(ops::is_reparse(&src));
        let _ = ops::remove_any(&base);
    }

    /// Un dossier dans lequel un programme écrit sans arrêt (un cache) se déplace quand même :
    /// la différence est rattrapée par la synchro finale, après le renommage.
    #[test]
    fn folder_written_during_copy_is_moved() {
        let base = std::env::temp_dir().join(format!("lm-live-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("Cache");
        let dst = base.join("I").join("Cache");
        make_tree(&src);
        for i in 0..200 {
            fs::write(src.join(format!("f{i}.bin")), vec![1u8; 20_000]).unwrap();
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (stop, dir) = (stop.clone(), src.clone());
            std::thread::spawn(move || {
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    // Comme le pilote NVIDIA avec son cache : recrée le dossier s'il a disparu.
                    let _ = fs::create_dir_all(&dir);
                    let _ = fs::write(dir.join("vivant.txt"), "x".repeat(n));
                    sleep(Duration::from_millis(1));
                }
            })
        };
        let w = worker();
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: dst.clone(), backup_root: None, blockers: Blockers::default(), force: Force::OFF });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        print_log(&w);
        r.expect("déplacement malgré les écritures");
        assert!(ops::is_reparse(&src));
        assert!(dst.join("vivant.txt").exists());
        assert_eq!(fs::read_dir(dst.join("sub")).unwrap().count(), 2, "rien de perdu");
        let left: Vec<String> = fs::read_dir(base.join("C"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "Cache")
            .collect();
        assert!(left.is_empty(), "restes : {left:?}");
        let _ = ops::remove_any(&base);
    }

    /// Redéplacer : la copie passe de I: à un autre endroit, la jonction suit, l'historique aussi.
    #[test]
    fn relocate_moves_target_and_retargets_junction() {
        let base = std::env::temp_dir().join(format!("lm-reloc-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("Jeu");
        make_tree(&src);
        let before = ops::stats(&src);
        let w = worker();
        do_move(&w, MoveOpts { source: src.clone(), dest: base.join("I").join("Jeu"), backup_root: None, blockers: Blockers::default(), force: Force::OFF })
            .expect("déplacement");
        let id = w.history.lock().unwrap()[0].id;
        let new_t = base.join("D").join("Rangement").join("Jeu");
        let r = do_relocate(&w, RelocateOpts { id, new_target: new_t.clone(), blockers: Blockers::default(), force: Force::OFF });
        print_log(&w);
        r.expect("redéplacement");
        assert_eq!(ops::link_target(&src).unwrap(), new_t, "la jonction suit");
        assert_eq!(ops::stats(&src), before, "rien de perdu");
        assert!(!base.join("I").join("Jeu").exists() && !base.join("I").join("Jeu.__old").exists(), "ancienne copie supprimée");
        let e = w.history.lock().unwrap()[0].clone();
        assert_eq!(PathBuf::from(&e.target), new_t);
        assert_eq!(e.status(), history::Status::Active);
        // Refus : même endroit, ou dans l'emplacement actuel.
        assert!(do_relocate(&w, RelocateOpts { id, new_target: new_t.clone(), blockers: Blockers::default(), force: Force::OFF }).is_err());
        assert!(do_relocate(&w, RelocateOpts { id, new_target: new_t.join("x"), blockers: Blockers::default(), force: Force::OFF }).is_err());
        // Et l'annulation remet bien sur C: depuis le nouvel endroit.
        do_restore(&w, RestoreOpts { id, from_backup: false, delete_target: true, blockers: Blockers::default() }).expect("annulation");
        assert!(!ops::is_reparse(&src) && ops::stats(&src) == before);
        let _ = ops::remove_any(&base);
    }

    /// Comme le pilote NVIDIA avec son cache : un fichier ouvert en exclusivité, illisible.
    /// La copie le saute au lieu de s'arrêter ; « Forcer » ferme le programme, puis la synchro
    /// finale le copie.
    #[test]
    fn exclusive_file_is_copied_after_force() {
        let pwsh = pwsh();
        let base = std::env::temp_dir().join(format!("lm-excl-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("DXCache");
        make_tree(&src);
        let f = src.join("sub").join("b.bin");
        let mut child = std::process::Command::new(&pwsh)
            .args(["-NoProfile", "-Command", &format!("$h=[IO.File]::Open('{}','Open','ReadWrite','Delete'); Start-Sleep 60", f.display())])
            .spawn()
            .unwrap();
        let mut seen = false;
        for _ in 0..40 {
            sleep(Duration::from_millis(250));
            if fs::File::open(&f).is_err() {
                seen = true;
                break;
            }
        }
        assert!(seen, "le fichier doit être verrouillé");
        let dst = base.join("I").join("DXCache");
        let w = worker();
        // Sans Forcer : la copie saute le fichier verrouillé au lieu de s'arrêter, puis l'échec
        // est propre (le fichier ouvert empêche aussi de renommer le dossier) et nomme le programme.
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: dst.clone(), backup_root: None, blockers: Blockers::default(), force: Force::OFF });
        print_log(&w);
        let e = r.expect_err("doit échouer sans Forcer");
        assert!(e.contains("pwsh") && e.contains("Forcer"), "{e}");
        assert!(w.shared.lock().unwrap().log.iter().any(|(_, l)| l.contains("sautés pour l'instant")));
        assert!(!ops::is_reparse(&src) && f.exists());
        // Avec Forcer : réussi.
        let w = worker();
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: dst.clone(), backup_root: None, blockers: Blockers::default(), force: Force::ON });
        print_log(&w);
        let _ = child.kill();
        let _ = child.wait();
        r.expect("déplacement forcé");
        assert!(ops::is_reparse(&src));
        assert_eq!(fs::metadata(dst.join("sub").join("b.bin")).unwrap().len(), 300_000);
        let _ = ops::remove_any(&base);
    }

    /// « Forcer » ferme le programme qui garde un fichier ouvert (détecté par Windows).
    #[test]
    fn force_closes_the_locking_program() {
        let pwsh = pwsh();
        let base = std::env::temp_dir().join(format!("lm-force-{}", std::process::id()));
        let _ = ops::remove_any(&base);
        unsafe { std::env::set_var("LINKMOVER_HOME", base.join("home")) };
        let src = base.join("C").join("Bloque");
        make_tree(&src);
        let f = src.join("a.txt");
        let mut child = std::process::Command::new(&pwsh)
            .args(["-NoProfile", "-Command", &format!("$h=[IO.File]::Open('{}','Open','ReadWrite','ReadWrite'); Start-Sleep 60", f.display())])
            .spawn()
            .unwrap();
        let mut seen = false;
        for _ in 0..40 {
            sleep(Duration::from_millis(250));
            if procs::lockers(&src, false).0.iter().any(|p| p.pid == child.id()) {
                seen = true;
                break;
            }
        }
        assert!(seen, "Windows doit signaler pwsh comme bloquant");
        let w = worker();
        let dst = base.join("I").join("Bloque");
        let r = do_move(&w, MoveOpts { source: src.clone(), dest: dst.clone(), backup_root: None, blockers: Blockers::default(), force: Force::ON });
        print_log(&w);
        let killed = child.try_wait().unwrap().is_some();
        let _ = child.kill();
        let _ = child.wait();
        r.expect("déplacement forcé");
        assert!(killed, "pwsh doit avoir été fermé");
        assert!(ops::is_reparse(&src));
        let _ = ops::remove_any(&base);
    }
}

