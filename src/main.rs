#![windows_subsystem = "windows"]
//! LinkMover — déplace des dossiers vers un autre disque et laisse une jonction à leur place.

mod delete;
mod history;
mod jobs;
mod ops;
mod procs;
mod tree;
mod update;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde::{Deserialize, Serialize};

use history::Status;
use jobs::{Blockers, Force, Level, MoveOpts, RestoreOpts, Shared, Worker};
use ops::Progress;

const GREEN: Color32 = Color32::from_rgb(110, 200, 120);
const RED: Color32 = Color32::from_rgb(235, 100, 100);
const ORANGE: Color32 = Color32::from_rgb(230, 170, 70);
const GREY: Color32 = Color32::from_rgb(150, 150, 150);

fn main() -> eframe::Result {
    // Copie relancée en admin (UAC) juste pour supprimer un fichier protégé.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(delete::ELEVATED_ARG) {
        std::process::exit(delete::elevated_main(&args[1..]));
    }
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LinkMover")
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([760.0, 480.0])
            .with_icon(egui::IconData { rgba: include_bytes!("../assets/icon-128.rgba").to_vec(), width: 128, height: 128 }),
        ..Default::default()
    };
    eframe::run_native("LinkMover", opts, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}

// ------------------------------------------------------------------ réglages

#[derive(Serialize, Deserialize)]
struct Settings {
    dest_root: String,
    backup: bool,
    kill: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { dest_root: r"I:\C-Offload".into(), backup: true, kill: true }
    }
}

fn settings_file() -> PathBuf {
    history::file().with_file_name("settings.json")
}

fn load_settings() -> Settings {
    std::fs::read_to_string(settings_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ état

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Scan,
    Move,
    History,
    Log,
}

#[derive(PartialEq, Clone, Copy)]
enum HistFilter {
    Actives,
    Cassees,
    Annulees,
    Toutes,
}

impl HistFilter {
    fn keeps(self, st: Status) -> bool {
        match self {
            HistFilter::Actives => st == Status::Active,
            HistFilter::Cassees => st == Status::Broken,
            HistFilter::Annulees => st == Status::Restored,
            HistFilter::Toutes => true,
        }
    }
}

/// Fenêtre « Redéplacer » en cours de remplissage.
struct RelocateDraft {
    id: u64,
    dest_root: String,
    name: String,
    kill: bool,
    force: bool,
    force_shell: bool,
}

enum Confirm {
    Move,
    Restore { id: u64, from_backup: bool, names: Vec<String> },
    DeleteBackup(u64),
    Forget(u64),
    /// `files` : nombre de fichiers dedans si c'est un dossier.
    /// `link` : jonction ou lien, seul le lien est retiré.
    Delete { path: String, size: u64, files: Option<u64>, link: bool },
}

struct App {
    tab: Tab,
    worker: Worker,
    scan: Option<Arc<tree::Scan>>,
    scan_path: String,
    /// Chemins dépliés dans l'arbre (minuscules).
    tree_open: HashSet<String>,
    /// Dossier affiché comme racine de l'arbre, relatif à la racine analysée.
    tree_view: Vec<String>,
    tree_sel: Option<String>,
    drives: Vec<(String, u64, u64)>,
    drives_at: Instant,
    // Déplacer
    src: String,
    last_src: String,
    dest_root: String,
    dest_name: String,
    backup: bool,
    kill: bool,
    force: bool,
    force_shell: bool,
    /// Programmes qui bloquent le dossier, relevés à l'ouverture de la confirmation.
    lockers: String,
    /// Programmes de Windows qui bloquent le dossier : LinkMover ne les ferme jamais.
    lockers_system: String,
    procs: Vec<(procs::Proc, bool)>,
    extra: String,
    service: String,
    // Historique
    r_kill: bool,
    r_delete_target: bool,
    r_service: String,
    hist_drive: Option<String>,
    hist_filter: HistFilter,
    hist_search: String,
    relocate: Option<RelocateDraft>,
    confirm: Option<Confirm>,
    /// Suppression d'un fichier : définitive plutôt que vers la corbeille.
    del_permanent: bool,
    is_admin: bool,
    /// Lancé dans le conteneur d'une app MSIX (ex. Claude) : écritures dans AppData virtualisées.
    packaged: bool,
    free: Vec<(String, u64)>,
    free_at: Instant,
    updater: update::Updater,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        setup_fonts(ctx);
        let s = load_settings();
        let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users".into());
        let worker = Worker {
            shared: Arc::new(Mutex::new(Shared::default())),
            prog: Arc::new(Progress::default()),
            ctx: ctx.clone(),
            history: Arc::new(Mutex::new(history::load())),
        };
        let first_run = !history::file().exists();
        let mut app = Self {
            tab: Tab::Scan,
            worker,
            scan: None,
            scan_path: profile,
            tree_open: HashSet::new(),
            tree_view: Vec::new(),
            tree_sel: None,
            drives: Vec::new(),
            drives_at: Instant::now() - Duration::from_secs(60),
            src: String::new(),
            last_src: String::new(),
            dest_root: s.dest_root,
            dest_name: String::new(),
            backup: s.backup,
            kill: s.kill,
            force: false,
            force_shell: false,
            lockers: String::new(),
            lockers_system: String::new(),
            procs: Vec::new(),
            extra: String::new(),
            service: String::new(),
            r_kill: true,
            r_delete_target: false,
            r_service: String::new(),
            hist_drive: None,
            hist_filter: HistFilter::Actives,
            hist_search: String::new(),
            relocate: None,
            confirm: None,
            del_permanent: false,
            is_admin: unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 },
            packaged: ops::is_packaged(),
            free: Vec::new(),
            free_at: Instant::now() - Duration::from_secs(60),
            updater: update::Updater::new(),
        };
        // Premier lancement : retrouver tout seul les jonctions déjà créées.
        if first_run && !app.packaged {
            app.start("Import des jonctions existantes", jobs::do_import);
        }
        app
    }

    fn save_settings(&self) {
        let s = Settings { dest_root: self.dest_root.clone(), backup: self.backup, kill: self.kill };
        if let Ok(j) = serde_json::to_string_pretty(&s) {
            let f = settings_file();
            let _ = std::fs::create_dir_all(f.parent().unwrap());
            let _ = std::fs::write(f, j);
        }
    }

    fn running(&self) -> bool {
        self.worker.shared.lock().unwrap().running
    }

    fn start(&mut self, title: &str, f: impl FnOnce(&Worker) -> Result<String, String> + Send + 'static) {
        {
            let mut s = self.worker.shared.lock().unwrap();
            if s.running {
                return;
            }
            s.running = true;
            s.title = title.to_string();
            s.step.clear();
            s.last = None;
        }
        self.worker.prog.cancel.store(false, Ordering::Relaxed);
        self.worker.prog.reset(0);
        self.worker.log(Level::Info, format!("===== {title}"));
        let w = self.worker.clone();
        std::thread::spawn(move || {
            let r = f(&w);
            match &r {
                Ok(m) => w.log(Level::Ok, format!("✔ {m}")),
                Err(e) => w.log(Level::Err, format!("✖ {e}")),
            }
            let mut s = w.shared.lock().unwrap();
            s.running = false;
            s.last = Some(r);
            drop(s);
            w.ctx.request_repaint();
        });
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        if let Some(old) = &self.scan {
            old.cancel.store(true, Ordering::Relaxed);
        }
        let root = PathBuf::from(self.scan_path.trim());
        self.tree_open.clear();
        self.tree_view.clear();
        self.tree_sel = None;
        self.scan = Some(tree::Scan::start(root, ctx.clone()));
    }

    fn set_source(&mut self, p: &Path) {
        self.src = p.display().to_string();
        self.tab = Tab::Move;
    }

    fn refresh_procs(&mut self) {
        let src = PathBuf::from(self.src.trim());
        self.procs = procs::related(&src, None, &self.extra).into_iter().map(|p| (p, true)).collect();
    }

    fn checked_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .procs
            .iter()
            .filter(|(_, c)| *c)
            .map(|(p, _)| procs::stem_of(&p.name))
            .chain(self.extra.split(',').map(procs::stem_of).filter(|s| !s.is_empty()))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    fn dest_path(&self) -> PathBuf {
        PathBuf::from(self.dest_root.trim()).join(self.dest_name.trim())
    }

    // -------------------------------------------------------------- en-tête

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        if self.free_at.elapsed() > Duration::from_secs(2) {
            self.free_at = Instant::now();
            let mut drives = vec!["C:".to_string()];
            let d = ops::drive_of(Path::new(&self.dest_root));
            if d.ends_with(':') && !drives.contains(&d) {
                drives.push(d);
            }
            self.free = drives
                .into_iter()
                .filter_map(|d| ops::free_space(Path::new(&format!("{d}\\"))).map(|f| (d, f)))
                .collect();
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading(RichText::new("LinkMover").strong());
            ui.add_space(12.0);
            ui.selectable_value(&mut self.tab, Tab::Scan, "\u{E721} Analyser");
            ui.selectable_value(&mut self.tab, Tab::Move, "\u{E8DE} Déplacer");
            let n = self.worker.history.lock().unwrap().iter().filter(|e| e.status() == Status::Active).count();
            ui.selectable_value(&mut self.tab, Tab::History, format!("\u{E71B} Liaisons ({n})"));
            ui.selectable_value(&mut self.tab, Tab::Log, "\u{E7BC} Journal");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.update_widget(ui);
                if self.is_admin {
                    ui.colored_label(GREEN, "\u{EA18} Admin");
                } else if ui
                    .button("\u{EA18} Relancer en admin")
                    .on_hover_text("Nécessaire pour arrêter un service Windows ou toucher à ProgramData")
                    .clicked()
                {
                    relaunch_admin(self.worker.clone());
                }
                ui.separator();
                // Place libre seulement s'il reste de la place : sinon le texte passerait sur les onglets.
                for (d, f) in self.free.iter().rev() {
                    if ui.available_width() < 160.0 {
                        break;
                    }
                    let c = if *f < 5 * 1024 * 1024 * 1024 { RED } else { GREY };
                    ui.colored_label(c, format!("{d} {} libres", ops::human(*f)));
                }
            });
        });
        if self.packaged {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    RED,
                    "⚠ LinkMover a été lancé depuis une app « conteneur » (ex. Claude). Windows virtualise alors AppData : les jonctions seraient invisibles pour tes autres applis. Les opérations sont bloquées.",
                );
                if ui.button("Relancer hors du conteneur").clicked() && relaunch_outside() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        }
        ui.add_space(4.0);
    }

    /// Version, et bouton de mise à jour quand une nouvelle version est publiée.
    fn update_widget(&mut self, ui: &mut egui::Ui) {
        let busy = self.running();
        match self.updater.state() {
            update::State::Available(rel) => {
                let b = egui::Button::new(RichText::new(format!("\u{E896} Mettre à jour ({})", rel.version)).color(Color32::WHITE).strong())
                    .fill(Color32::from_rgb(30, 110, 60));
                let notes = if rel.notes.trim().is_empty() { String::new() } else { format!("\n\n{}", rel.notes.trim()) };
                let r = ui
                    .add_enabled(!busy, b)
                    .on_hover_text(format!("Version {} disponible (tu as la {}). Télécharge, installe et relance LinkMover.{notes}", rel.version, update::VERSION))
                    .on_disabled_hover_text("Attends la fin de l'opération en cours.");
                if r.clicked() {
                    self.updater.install(rel, ui.ctx());
                }
            }
            update::State::Downloading(v) => {
                ui.label(RichText::new(format!("Téléchargement de la {v}…")).color(GREY));
                ui.spinner();
            }
            update::State::Installing => {
                ui.label(RichText::new("Installation de la mise à jour…").color(GREY));
            }
            st => {
                let (txt, color, tip) = match &st {
                    update::State::Checking => (format!("v{} · vérification…", update::VERSION), GREY, "Recherche d'une mise à jour".to_string()),
                    update::State::UpToDate => (format!("v{} · à jour", update::VERSION), GREY, "C'est la dernière version. Clic : vérifier à nouveau".to_string()),
                    update::State::Failed(e) => (
                        format!("v{} · \u{E7BA} vérification impossible", update::VERSION),
                        ORANGE,
                        format!("Impossible de vérifier les mises à jour : {e}.\nClic : réessayer"),
                    ),
                    _ => (format!("v{}", update::VERSION), GREY, "Clic : vérifier les mises à jour".to_string()),
                };
                if ui.add(egui::Label::new(RichText::new(txt).small().color(color)).sense(egui::Sense::click())).on_hover_text(tip).clicked() {
                    self.updater.check(ui.ctx());
                }
            }
        }
        ui.separator();
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let (running, title, step, last) = {
            let s = self.worker.shared.lock().unwrap();
            (s.running, s.title.clone(), s.step.clone(), s.last.clone())
        };
        ui.add_space(4.0);
        if running {
            let p = &self.worker.prog;
            let done = p.done.load(Ordering::Relaxed);
            let total = p.total.load(Ordering::Relaxed).max(1);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.strong(&title);
                ui.label(RichText::new(&step).color(GREY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Arrêter").on_hover_text("Interrompt la copie. L'original n'est pas touché.").clicked() {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                });
            });
            ui.add(
                egui::ProgressBar::new(done as f32 / total as f32)
                    .text(format!("{} / {}", ops::human(done), ops::human(total))),
            );
            let cur = p.current.lock().unwrap().clone();
            ui.label(RichText::new(cur).small().color(GREY));
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        } else if let Some(r) = last {
            ui.horizontal(|ui| {
                match &r {
                    Ok(m) => ui.colored_label(GREEN, format!("✔ {m}")),
                    Err(e) => ui.colored_label(RED, format!("✖ {e}")),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("OK").clicked() {
                        self.worker.shared.lock().unwrap().last = None;
                    }
                    if ui.small_button("Journal").clicked() {
                        self.tab = Tab::Log;
                    }
                });
            });
        } else {
            ui.label(RichText::new("Prêt.").color(GREY));
        }
        ui.add_space(4.0);
    }

    // -------------------------------------------------------------- Analyser

    fn tab_scan(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.drives_at.elapsed() > Duration::from_secs(5) {
            self.drives_at = Instant::now();
            self.drives = ops::drives();
        }
        let running = self.scan.as_ref().is_some_and(|s| !s.done.load(Ordering::Relaxed));
        ui.horizontal(|ui| {
            ui.label("Dossier :");
            let r = ui.add(egui::TextEdit::singleline(&mut self.scan_path).desired_width(ui.available_width() - 330.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("\u{E8B7}").on_hover_text("Choisir un dossier").clicked() {
                if let Some(p) = rfd::FileDialog::new().set_directory(&self.scan_path).pick_folder() {
                    self.scan_path = p.display().to_string();
                    self.start_scan(&ctx);
                }
            }
            if ui.button("\u{E74A} Parent").clicked() {
                if let Some(p) = Path::new(self.scan_path.trim()).parent() {
                    self.scan_path = p.display().to_string();
                    self.start_scan(&ctx);
                }
            }
            if running {
                if ui.button("\u{E71A} Arrêter").clicked() {
                    if let Some(s) = &self.scan {
                        s.cancel.store(true, Ordering::Relaxed);
                    }
                }
            } else if ui.button("\u{E721} Analyser").clicked() || enter {
                self.start_scan(&ctx);
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (d, free, total) in self.drives.clone() {
                let used = 1.0 - free as f32 / total as f32;
                let c = if free < 5 << 30 { RED } else { Color32::WHITE };
                let b = egui::Button::new(RichText::new(format!("\u{EDA2} {d}  {} libres / {}", ops::human(free), ops::human(total))).color(c));
                if ui.add(b).on_hover_text(format!("Disque {d} rempli à {:.0} %", used * 100.0)).clicked() {
                    self.scan_path = format!("{d}\\");
                    self.start_scan(&ctx);
                }
            }
            ui.separator();
            for (label, path) in quick_paths() {
                if label.ends_with(":\\") {
                    continue;
                }
                if ui.small_button(label).clicked() {
                    self.scan_path = path;
                    self.start_scan(&ctx);
                }
            }
        });
        ui.separator();

        let Some(scan) = self.scan.clone() else {
            ui.add_space(20.0);
            ui.label(RichText::new("Choisis un disque ou un dossier : LinkMover le parcourt en entier une fois, puis tu déplies l'arbre pour voir ce qui prend de la place.").color(GREY));
            return;
        };

        // ---- résumé
        let root = scan.root.lock().unwrap();
        let files = scan.files.load(Ordering::Relaxed);
        let bytes = scan.bytes.load(Ordering::Relaxed);
        ui.horizontal(|ui| {
            if running {
                ui.spinner();
                let left = scan.pending.load(Ordering::Relaxed);
                ui.label(format!(
                    "Analyse… {} dans {} fichiers ({:.0} s). {left} dossier(s) principal(aux) encore en cours : ils apparaissent quand ils sont finis.",
                    ops::human(bytes),
                    fmt_n(files),
                    scan.elapsed_secs()
                ));
            } else {
                let stopped = if scan.cancel.load(Ordering::Relaxed) { " (arrêtée, résultat partiel)" } else { "" };
                ui.strong(ops::human(root.size));
                ui.label(format!(
                    "dans {} fichiers et {} dossiers, analysé en {:.1} s{stopped}",
                    fmt_n(root.files),
                    fmt_n(root.dirs),
                    scan.elapsed_secs()
                ));
            }
        });
        let mut notes = Vec::new();
        if root.denied_below > 0 {
            notes.push(format!(
                "⚠ {} dossier(s) inaccessible(s), non comptés{}",
                fmt_n(root.denied_below),
                if self.is_admin { "" } else { " : relance en admin pour les inclure" }
            ));
        }
        if root.cloud_bytes > 0 {
            notes.push(format!("\u{E753} {} de fichiers en ligne seulement (OneDrive…), pas sur le disque, non comptés", ops::human(root.cloud_bytes)));
        }
        let scanned_drive = ops::drive_of(&scan.path);
        let whole_drive = scan.path.to_string_lossy().trim_end_matches('\\').len() == 2;
        if let Some((_, free, total)) = self.drives.iter().find(|d| d.0.eq_ignore_ascii_case(&scanned_drive)).cloned() {
            let used = total.saturating_sub(free).max(1);
            // Pendant l'analyse, le compteur avance ; après, c'est la taille de l'arbre.
            let seen = if running { bytes } else { root.size };
            let frac = (seen as f64 / used as f64).clamp(0.0, 1.0) as f32;
            let what = if whole_drive {
                format!("Disque {scanned_drive} analysé")
            } else {
                format!("Ce dossier représente, sur {scanned_drive},")
            };
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width().min(700.0))
                    .fill(if whole_drive { Color32::from_rgb(70, 130, 200) } else { ORANGE })
                    .text(format!(
                        "{what} {:.1} % : {} sur {} utilisés  ·  disque de {}, {} libres",
                        frac * 100.0,
                        ops::human(seen),
                        ops::human(used),
                        ops::human(total),
                        ops::human(free)
                    )),
            );
            if whole_drive && !running && used > root.size + (1 << 30) {
                notes.push(format!(
                    "{} utilisés ne sont pas vus par l'analyse (fichiers système comme pagefile/hiberfil, autres comptes, dossiers inaccessibles…)",
                    ops::human(used - root.size)
                ));
            }
        }
        for n in notes {
            ui.label(RichText::new(n).small().color(ORANGE));
        }

        // ---- fil d'Ariane (racine affichée)
        let view_node = root.find(&self.tree_view).unwrap_or(&root);
        let mut view_path = scan.path.display().to_string();
        for p in &self.tree_view {
            view_path = format!("{}\\{p}", view_path.trim_end_matches('\\'));
        }
        let mut go_up: Option<usize> = None;
        ui.horizontal_wrapped(|ui| {
            if ui.link(scan.path.display().to_string()).clicked() {
                go_up = Some(0);
            }
            for (i, p) in self.tree_view.iter().enumerate() {
                ui.label("›");
                if ui.link(p).clicked() {
                    go_up = Some(i + 1);
                }
            }
            ui.label(RichText::new(format!("— {}", ops::human(view_node.size))).color(GREY));
        });

        // ---- lignes
        let mut rows = Vec::new();
        tree::rows(view_node, &view_path, &self.tree_open, &mut rows);
        drop(root);

        const ROW_H: f32 = 22.0;
        const C_SIZE: f32 = 90.0;
        const C_BAR: f32 = 130.0;
        const C_PCT: f32 = 52.0;
        const C_FILES: f32 = 90.0;
        const C_DATE: f32 = 92.0;
        let fixed = C_SIZE + C_BAR + C_PCT + C_FILES + C_DATE + 30.0;
        let font = egui::FontId::proportional(14.0);
        let small = egui::FontId::proportional(12.5);

        // En-tête des colonnes
        {
            let w = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 20.0), egui::Sense::hover());
            let p = ui.painter();
            let name_w = (w - fixed).max(160.0);
            let mut x = rect.left() + name_w;
            let y = rect.center().y;
            p.text(egui::pos2(rect.left() + 6.0, y), egui::Align2::LEFT_CENTER, "Nom", small.clone(), GREY);
            x += C_SIZE;
            p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, "Taille", small.clone(), GREY);
            x += 10.0;
            p.text(egui::pos2(x, y), egui::Align2::LEFT_CENTER, "% du dossier parent", small.clone(), GREY);
            x += C_BAR + C_PCT + C_FILES;
            p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, "Fichiers", small.clone(), GREY);
            x += C_DATE + 10.0;
            p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, "Modifié", small.clone(), GREY);
        }
        ui.separator();

        let mut toggle: Option<String> = None;
        let mut select: Option<String> = None;
        let mut focus: Option<String> = None;
        let mut take: Option<PathBuf> = None;
        let mut explore: Option<PathBuf> = None;
        let mut delete: Option<(String, u64, Option<u64>, bool)> = None;
        let busy = self.running();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for row in &rows[range] {
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, ROW_H), egui::Sense::click());
                let selected = self.tree_sel.as_deref() == Some(row.path.as_str());
                let p = ui.painter();
                if selected {
                    p.rect_filled(rect, 3.0, Color32::from_rgb(40, 70, 110));
                } else if resp.hovered() {
                    p.rect_filled(rect, 3.0, Color32::from_white_alpha(12));
                }
                let name_w = (w - fixed).max(160.0);
                let y = rect.center().y;
                let x0 = rect.left() + 6.0 + row.depth as f32 * 18.0;
                let (arrow, icon, color) = match &row.kind {
                    tree::Kind::Dir { has_kids, open } => (
                        if !has_kids { "" } else if *open { "▼" } else { "▶" },
                        if row.denied { "\u{E72E}" } else { "\u{E8B7}" },
                        if row.denied { GREY } else { Color32::WHITE },
                    ),
                    tree::Kind::Link(_) => ("", "\u{E71B}", GREEN),
                    tree::Kind::File => ("", "\u{E8A5}", Color32::from_rgb(200, 200, 200)),
                    tree::Kind::Others => ("", "…", GREY),
                };
                p.text(egui::pos2(x0, y), egui::Align2::LEFT_CENTER, arrow, small.clone(), GREY);
                let label = match &row.kind {
                    tree::Kind::Link(t) => format!("{icon} {}  →  {}", row.name, t.display()),
                    _ => format!("{icon} {}", row.name),
                };
                let name_rect = egui::Rect::from_min_max(egui::pos2(x0 + 16.0, rect.top()), egui::pos2(rect.left() + name_w - 8.0, rect.bottom()));
                p.with_clip_rect(name_rect).text(egui::pos2(x0 + 16.0, y), egui::Align2::LEFT_CENTER, label, font.clone(), color);

                if !matches!(row.kind, tree::Kind::Link(_)) {
                    let mut x = rect.left() + name_w + C_SIZE;
                    let sc = if row.size >= 10 << 30 { RED } else if row.size >= 1 << 30 { ORANGE } else { Color32::WHITE };
                    p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, ops::human(row.size), font.clone(), sc);
                    x += 10.0;
                    let frac = (row.size as f64 / row.parent_size as f64).clamp(0.0, 1.0) as f32;
                    let bar = egui::Rect::from_min_size(egui::pos2(x, y - 6.0), egui::vec2(C_BAR, 12.0));
                    p.rect_filled(bar, 2.0, Color32::from_gray(45));
                    let bc = if frac >= 0.5 { Color32::from_rgb(220, 90, 70) } else if frac >= 0.2 { ORANGE } else { Color32::from_rgb(90, 140, 220) };
                    p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2(C_BAR * frac, 12.0)), 2.0, bc);
                    x += C_BAR + C_PCT;
                    p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, format!("{:.1} %", frac * 100.0), small.clone(), GREY);
                    x += C_FILES;
                    if matches!(row.kind, tree::Kind::Dir { .. } | tree::Kind::Others) {
                        p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, fmt_n(row.files), small.clone(), GREY);
                    }
                    x += C_DATE + 10.0;
                    p.text(egui::pos2(x, y), egui::Align2::RIGHT_CENTER, tree::date(row.modified), small.clone(), GREY);
                }

                let is_dir = matches!(row.kind, tree::Kind::Dir { .. });
                if resp.clicked() {
                    select = Some(row.path.clone());
                    let on_arrow = resp.interact_pointer_pos().is_some_and(|pos| pos.x < x0 + 16.0);
                    if is_dir && on_arrow {
                        toggle = Some(row.path.clone());
                    }
                }
                if resp.double_clicked() && is_dir {
                    toggle = Some(row.path.clone());
                }
                let path = PathBuf::from(&row.path);
                resp.context_menu(|ui| {
                    if is_dir {
                        if ui.button("\u{E721} N'afficher que ce dossier").clicked() {
                            focus = Some(row.path.clone());
                            ui.close();
                        }
                        let movable = !row.denied && ops::forbidden(&path).is_none();
                        if ui.add_enabled(movable, egui::Button::new("\u{E8DE} Déplacer ce dossier vers un autre disque…")).clicked() {
                            take = Some(path.clone());
                            ui.close();
                        }
                    }
                    if !matches!(row.kind, tree::Kind::Others) && ui.button("\u{E838} Ouvrir dans l'Explorateur").clicked() {
                        explore = Some(path.clone());
                        ui.close();
                    }
                    if ui.button("\u{E8C8} Copier le chemin").clicked() {
                        ui.ctx().copy_text(row.path.trim_end_matches('\\').to_string());
                        ui.close();
                    }
                    let label = match row.kind {
                        tree::Kind::File => Some("\u{E74D} Supprimer ce fichier…"),
                        tree::Kind::Dir { .. } => Some("\u{E74D} Supprimer ce dossier…"),
                        tree::Kind::Link(_) => Some("\u{E74D} Supprimer ce lien (le contenu pointé reste)…"),
                        tree::Kind::Others => None,
                    };
                    if let Some(label) = label {
                        ui.separator();
                        if ui.add_enabled(!busy, egui::Button::new(RichText::new(label).color(RED))).clicked() {
                            let link = matches!(row.kind, tree::Kind::Link(_));
                            delete = Some((row.path.clone(), row.size, is_dir.then_some(row.files), link));
                            ui.close();
                        }
                    }
                });
            }
        });

        if let Some(sel) = &self.tree_sel {
            ui.label(RichText::new(format!("{sel}   —   double-clic : déplier · clic droit : déplacer, ouvrir, supprimer, n'afficher que ce dossier")).small().color(GREY));
        }

        if let Some(i) = go_up {
            self.tree_view.truncate(i);
        }
        if let Some(p) = toggle {
            let k = p.to_lowercase();
            if !self.tree_open.remove(&k) {
                self.tree_open.insert(k);
            }
        }
        if let Some(p) = select {
            self.tree_sel = Some(p);
        }
        if let Some(p) = focus {
            let base = scan.path.display().to_string();
            if let Some(rel) = p.strip_prefix(base.trim_end_matches('\\')) {
                self.tree_view = rel.split('\\').filter(|s| !s.is_empty()).map(String::from).collect();
            }
        }
        if let Some(p) = explore {
            open_in_explorer(&p);
        }
        if let Some(p) = take {
            self.set_source(&p);
        }
        if let Some((path, size, files, link)) = delete {
            self.del_permanent = false;
            self.confirm = Some(Confirm::Delete { path, size, files, link });
        }
        if running {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    // -------------------------------------------------------------- Déplacer

    fn tab_move(&mut self, ui: &mut egui::Ui) {
        if self.src != self.last_src {
            self.last_src = self.src.clone();
            self.dest_name = suggested_name(Path::new(self.src.trim()));
            self.service = if self.src.to_lowercase().contains("claude-data") { "CoworkVMService".into() } else { String::new() };
            self.refresh_procs();
        }
        let running = self.running();
        ui.add_enabled_ui(!running, |ui| {
            egui::Grid::new("move").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                ui.label("Dossier à déplacer");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.src).desired_width(560.0).hint_text(r"C:\Users\…\dossier"));
                    if ui.button("\u{E8B7}").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.src = p.display().to_string();
                        }
                    }
                });
                ui.end_row();

                ui.label("Disque / dossier de destination");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.dest_root).desired_width(560.0));
                    if ui.button("\u{E8B7}").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.dest_root = p.display().to_string();
                        }
                    }
                });
                ui.end_row();

                ui.label("Nom sur la destination");
                ui.add(egui::TextEdit::singleline(&mut self.dest_name).desired_width(300.0));
                ui.end_row();

                ui.label("");
                ui.label(RichText::new(format!("{}  ⇐ jonction ⇐  {}", self.dest_path().display(), self.src.trim())).color(GREY));
                ui.end_row();
            });

            ui.separator();
            ui.checkbox(&mut self.backup, format!("\u{E74E} Faire une sauvegarde avant (dans {}\\Backups)", self.dest_root.trim()));
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.kill, "\u{E711} Fermer les applis qui utilisent ce dossier");
                if ui.small_button("\u{E72C} Détecter").clicked() {
                    self.refresh_procs();
                }
            });
            if self.kill {
                ui.indent("procs", |ui| {
                    if self.procs.is_empty() {
                        ui.label(RichText::new("Aucune appli détectée.").color(GREY));
                    }
                    for (p, c) in &mut self.procs {
                        ui.checkbox(c, format!("{}  (pid {})   {}", p.name, p.pid, p.exe));
                    }
                    ui.horizontal(|ui| {
                        ui.label("Autres process à fermer :");
                        ui.add(egui::TextEdit::singleline(&mut self.extra).desired_width(300.0).hint_text("ex : adb, java"));
                    });
                    ui.label(
                        RichText::new("Pendant l'opération, ces process sont refermés à chaque tentative (utile s'ils se relancent tout seuls, comme adb).")
                            .small()
                            .color(GREY),
                    );
                });
            }
            ui.checkbox(&mut self.force, "\u{E945} Forcer : fermer tout programme qui bloque le dossier")
                .on_hover_text(
                    "Au moment de la bascule, LinkMover demande à Windows quels programmes ont un fichier du dossier ouvert \
                     et les ferme, même s'ils ne sont pas dans la liste ci-dessus. Les programmes système ne sont jamais fermés.",
                );
            if self.force {
                ui.indent("force_shell", |ui| {
                    ui.checkbox(&mut self.force_shell, "\u{E770} Forcer aussi Windows : Explorateur, menu Démarrer, saisie de texte…")
                        .on_hover_text(
                            "Pour les dossiers que l'interface de Windows garde ouverts (comme le cache NVIDIA DXCache). \
                             Seuls des morceaux de l'interface qui redémarrent seuls sont fermés : la barre des tâches \
                             disparaît quelques secondes puis revient. Le noyau, les services et la sécurité ne sont jamais touchés.",
                        );
                });
            }
            ui.horizontal(|ui| {
                ui.label("\u{E713} Service Windows à arrêter pendant l'opération :");
                ui.add(egui::TextEdit::singleline(&mut self.service).desired_width(220.0).hint_text("optionnel"));
                if !self.service.trim().is_empty() && !self.is_admin {
                    ui.colored_label(ORANGE, "nécessite l'admin");
                }
            });
            ui.add_space(10.0);

            let src = PathBuf::from(self.src.trim());
            let problem = if self.packaged {
                Some("Bloqué : relance LinkMover hors du conteneur (bandeau rouge en haut).".to_string())
            } else if self.src.trim().is_empty() {
                Some("Choisis un dossier.".to_string())
            } else if !src.is_dir() {
                Some("Ce dossier n'existe pas.".into())
            } else if ops::is_reparse(&src) {
                Some("Ce dossier est déjà une jonction.".into())
            } else if let Some(w) = ops::forbidden(&src) {
                Some(format!("Refusé : {w}."))
            } else if self.dest_name.trim().is_empty() {
                Some("Donne un nom au dossier de destination.".into())
            } else {
                None
            };
            let dst = self.dest_path();
            if problem.is_none() && dst.is_dir() && std::fs::read_dir(&dst).map(|mut d| d.next().is_some()).unwrap_or(false) {
                ui.colored_label(
                    ORANGE,
                    format!("↻ Une copie existe déjà dans {} : elle sera reprise, seul ce qui manque est copié.", dst.display()),
                );
            }
            ui.horizontal(|ui| {
                let btn = egui::Button::new(RichText::new("\u{E72A} Déplacer et créer la jonction").size(16.0));
                if ui.add_enabled(problem.is_none(), btn).clicked() {
                    let names = |l: &[procs::Proc]| {
                        let mut v: Vec<String> = l.iter().map(|p| p.name.clone()).collect();
                        v.sort();
                        v.dedup();
                        v.join(", ")
                    };
                    let (ok, keep) = procs::lockers(&src, self.force && self.force_shell);
                    self.lockers = names(&ok);
                    self.lockers_system = names(&keep);
                    self.confirm = Some(Confirm::Move);
                }
                if let Some(p) = &problem {
                    ui.colored_label(ORANGE, p);
                }
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Étapes : sauvegarde (option) → copie → l'original est renommé (plus rien ne peut écrire dedans) → \
                     synchro finale et vérification exacte (nombre de fichiers + octets) → jonction → l'original est supprimé. \
                     Si une étape échoue, rien n'est supprimé et l'original est remis en place ; une copie interrompue est reprise au prochain essai.",
                )
                .small()
                .color(GREY),
            );
        });
    }

    fn launch_move(&mut self) {
        self.save_settings();
        let opts = MoveOpts {
            source: PathBuf::from(self.src.trim()),
            dest: self.dest_path(),
            backup_root: self.backup.then(|| PathBuf::from(self.dest_root.trim()).join("Backups")),
            blockers: Blockers { kill: self.kill, names: self.checked_names(), service: self.service.clone() },
            force: Force { on: self.force, shell: self.force && self.force_shell },
        };
        self.start("Déplacement", move |w| jobs::do_move(w, opts));
        self.tab = Tab::History;
    }

    // -------------------------------------------------------------- Liaisons

    fn refresh_drives(&mut self) {
        if self.drives_at.elapsed() > Duration::from_secs(5) {
            self.drives_at = Instant::now();
            self.drives = ops::drives();
        }
    }

    fn tab_history(&mut self, ui: &mut egui::Ui) {
        self.refresh_drives();
        let running = self.running();
        let entries = self.worker.history.lock().unwrap().clone();
        let statuses: Vec<Status> = entries.iter().map(|e| e.status()).collect();

        // ---- barre d'outils
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .button("\u{E896} Importer les jonctions existantes")
                    .on_hover_text("Cherche dans ton profil les jonctions qui pointent vers un autre disque")
                    .clicked()
                {
                    self.start("Import des jonctions", jobs::do_import);
                }
                if ui.button("\u{E838} Fichier d'historique").clicked() {
                    open_in_explorer(&history::file());
                }
                ui.separator();
                ui.label("\u{E721}");
                ui.add(egui::TextEdit::singleline(&mut self.hist_search).desired_width(200.0).hint_text("chercher un nom, un chemin"));
                ui.separator();
                for (f, label) in [
                    (HistFilter::Actives, "Actives"),
                    (HistFilter::Cassees, "Cassées"),
                    (HistFilter::Annulees, "Annulées"),
                    (HistFilter::Toutes, "Toutes"),
                ] {
                    let n = statuses.iter().filter(|s| f.keeps(**s)).count();
                    ui.selectable_value(&mut self.hist_filter, f, format!("{label} ({n})"));
                }
            });
        });
        egui::CollapsingHeader::new(RichText::new("Options pour « Remettre sur C: »").small()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.r_kill, "fermer les applis liées");
                ui.checkbox(&mut self.r_delete_target, "supprimer la copie sur l'autre disque ensuite");
                ui.label("service à arrêter :");
                ui.add(egui::TextEdit::singleline(&mut self.r_service).desired_width(160.0).hint_text("optionnel"));
            });
        });
        ui.add_space(6.0);

        // ---- une carte par disque de destination (liaisons actives)
        let mut per_drive: Vec<(String, usize, u64)> = Vec::new();
        for (e, st) in entries.iter().zip(&statuses) {
            if *st != Status::Active {
                continue;
            }
            let d = ops::drive_of(Path::new(&e.target)).to_uppercase();
            match per_drive.iter_mut().find(|x| x.0 == d) {
                Some(x) => {
                    x.1 += 1;
                    x.2 += e.bytes;
                }
                None => per_drive.push((d, 1, e.bytes)),
            }
        }
        per_drive.sort_by(|a, b| b.2.cmp(&a.2));
        let all_n: usize = per_drive.iter().map(|x| x.1).sum();
        let all_b: u64 = per_drive.iter().map(|x| x.2).sum();
        if self.hist_drive.as_ref().is_some_and(|d| !per_drive.iter().any(|x| &x.0 == d)) {
            self.hist_drive = None;
        }
        let mut pick: Option<Option<String>> = None;
        ui.horizontal_wrapped(|ui| {
            let sel = self.hist_drive.is_none();
            if drive_card(ui, sel, "\u{E71B} Tous les disques", &format!("{all_n} liaisons · {}", ops::human(all_b)), None, "Place libérée sur les disques d'origine").clicked() {
                pick = Some(None);
            }
            for (d, n, b) in &per_drive {
                let disk = self.drives.iter().find(|x| x.0.eq_ignore_ascii_case(d)).map(|x| (x.1, x.2));
                let sub = match disk {
                    Some((free, total)) => format!("{} libres sur {}", ops::human(free), ops::human(total)),
                    None => "disque absent".into(),
                };
                let bar = disk.map(|(free, total)| (*b, total.saturating_sub(free), total));
                let sel = self.hist_drive.as_deref() == Some(d.as_str());
                if drive_card(ui, sel, &format!("\u{EDA2} {d}"), &format!("{n} liaison(s) · {}", ops::human(*b)), bar, &sub).clicked() {
                    pick = Some(Some(d.clone()));
                }
            }
        });
        if let Some(p) = pick {
            self.hist_drive = p;
        }
        ui.add_space(4.0);
        ui.separator();

        // ---- liste
        let q = self.hist_search.trim().to_lowercase();
        let mut list: Vec<(&history::Entry, Status)> = entries
            .iter()
            .zip(statuses.iter().copied())
            .filter(|(_, st)| self.hist_filter.keeps(*st))
            .filter(|(e, _)| {
                self.hist_drive.as_ref().is_none_or(|d| ops::drive_of(Path::new(&e.target)).eq_ignore_ascii_case(d))
            })
            .filter(|(e, _)| q.is_empty() || e.source.to_lowercase().contains(&q) || e.target.to_lowercase().contains(&q))
            .collect();
        list.sort_by(|a, b| b.0.bytes.cmp(&a.0.bytes));
        if entries.is_empty() {
            ui.label(RichText::new("Aucune liaison. Clique « Importer les jonctions existantes » pour retrouver celles déjà créées.").color(GREY));
        } else if list.is_empty() {
            ui.label(RichText::new("Aucune liaison ne correspond.").color(GREY));
        }

        let mut action: Option<Confirm> = None;
        let mut relocate: Option<u64> = None;
        let locked = running || self.packaged;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (e, st) in &list {
                let leaf = Path::new(&e.source).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| e.source.clone());
                let parent = Path::new(&e.source).parent().map(|p| p.display().to_string()).unwrap_or_default();
                egui::Frame::group(ui.style()).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, c) = match st {
                            Status::Active => ("●", GREEN),
                            Status::Restored => ("○", GREY),
                            Status::Broken => ("⚠", RED),
                        };
                        ui.colored_label(c, dot);
                        ui.label(RichText::new(&leaf).strong().size(15.0));
                        ui.label(RichText::new(format!("dans {parent}")).small().color(GREY));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.menu_button("⋯", |ui| {
                                    if ui.button("\u{E838} Ouvrir l'emplacement d'origine").clicked() {
                                        open_in_explorer(Path::new(&e.source).parent().unwrap_or(Path::new(&e.source)));
                                        ui.close();
                                    }
                                    if ui.button("\u{E8C8} Copier les chemins").clicked() {
                                        ui.ctx().copy_text(format!("{}\n{}", e.source, e.target));
                                        ui.close();
                                    }
                                    if e.backup.is_some() {
                                        ui.separator();
                                        if ui.button("\u{E7A7} Restaurer la sauvegarde").clicked() {
                                            action = Some(Confirm::Restore { id: e.id, from_backup: true, names: Vec::new() });
                                            ui.close();
                                        }
                                        if ui.button("\u{E74D} Supprimer la sauvegarde").clicked() {
                                            action = Some(Confirm::DeleteBackup(e.id));
                                            ui.close();
                                        }
                                    }
                                    if *st != Status::Active {
                                        ui.separator();
                                        if ui.button("✖ Retirer de la liste").clicked() {
                                            action = Some(Confirm::Forget(e.id));
                                            ui.close();
                                        }
                                    }
                                });
                                if *st == Status::Active {
                                    if ui.button("↩ Remettre sur C:").on_hover_text("Annule la liaison : recopie le dossier à son emplacement d'origine").clicked() {
                                        action = Some(Confirm::Restore { id: e.id, from_backup: false, names: Vec::new() });
                                    }
                                    if ui.button("↗ Redéplacer…").on_hover_text("Envoie la copie ailleurs (un autre disque) et met la jonction à jour").clicked() {
                                        relocate = Some(e.id);
                                    }
                                }
                                if ui.button("\u{E838} Ouvrir").clicked() {
                                    open_in_explorer(Path::new(&e.target));
                                }
                            });
                            let sc = if e.bytes >= 10 << 30 { RED } else if e.bytes >= 1 << 30 { ORANGE } else { Color32::WHITE };
                            ui.label(RichText::new(ops::human(e.bytes)).strong().color(sc));
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.add_space(18.0);
                        ui.label(RichText::new("→").color(GREY));
                        ui.label(RichText::new(&e.target).monospace().size(12.5));
                        let mut info = e.date.clone();
                        if let Some(r) = &e.restored {
                            info = format!("{info} · annulée le {r}");
                        }
                        if e.backup.is_some() {
                            info = format!("{info} · \u{E74E} sauvegarde");
                        }
                        ui.label(RichText::new(info).small().color(GREY));
                    });
                });
                ui.add_space(3.0);
            }
        });

        if let Some(id) = relocate {
            if let Some(e) = entries.iter().find(|x| x.id == id) {
                let cur = ops::drive_of(Path::new(&e.target));
                // Par défaut : le même dossier de rangement sur le disque le plus libre, autre que l'actuel et C:.
                let best = self
                    .drives
                    .iter()
                    .filter(|d| !d.0.eq_ignore_ascii_case(&cur) && !d.0.eq_ignore_ascii_case("C:"))
                    .max_by_key(|d| d.1)
                    .map(|d| d.0.clone());
                let folder = Path::new(&e.target).parent().and_then(|p| p.strip_prefix(format!("{cur}\\")).ok()).map(|p| p.display().to_string());
                let dest_root = match (best, folder) {
                    (Some(d), Some(f)) if !f.is_empty() => format!("{d}\\{f}"),
                    (Some(d), _) => format!("{d}\\C-Offload"),
                    _ => String::new(),
                };
                let name = Path::new(&e.target).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                self.relocate = Some(RelocateDraft { id, dest_root, name, kill: true, force: false, force_shell: false });
            }
        }
        if let Some(mut a) = action {
            if let Confirm::Restore { id, names, .. } = &mut a {
                if self.r_kill {
                    if let Some(e) = entries.iter().find(|x| x.id == *id) {
                        *names = related_names(e);
                    }
                }
            }
            self.confirm = Some(a);
        }
    }

    fn relocate_window(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.relocate.take() else { return };
        let Some(e) = self.worker.history.lock().unwrap().iter().find(|x| x.id == d.id).cloned() else { return };
        self.refresh_drives();
        let mut keep = true;
        let mut go = false;
        egui::Window::new("↗ Redéplacer une liaison")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_width(620.0);
                ui.label(RichText::new(&e.source).strong());
                ui.label(RichText::new(format!("est actuellement sur {}  ({})", e.target, ops::human(e.bytes))).color(GREY));
                ui.add_space(8.0);
                ui.label("Envoyer vers :");
                ui.horizontal_wrapped(|ui| {
                    let cur = ops::drive_of(Path::new(&e.target));
                    for (drv, free, _) in self.drives.clone() {
                        if drv.eq_ignore_ascii_case(&cur) {
                            continue;
                        }
                        let enough = free > e.bytes + (1 << 30);
                        let txt = RichText::new(format!("\u{EDA2} {drv}  {} libres", ops::human(free))).color(if enough { Color32::WHITE } else { RED });
                        if ui.button(txt).clicked() {
                            let tail = Path::new(&d.dest_root).strip_prefix(format!("{}\\", ops::drive_of(Path::new(&d.dest_root)))).map(|p| p.display().to_string()).unwrap_or_default();
                            d.dest_root = if tail.is_empty() { format!("{drv}\\C-Offload") } else { format!("{drv}\\{tail}") };
                        }
                    }
                });
                egui::Grid::new("reloc").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                    ui.label("Dossier de destination");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut d.dest_root).desired_width(420.0));
                        if ui.button("\u{E8B7}").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                d.dest_root = p.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                    ui.label("Nom");
                    ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(260.0));
                    ui.end_row();
                });
                let new_t = PathBuf::from(d.dest_root.trim()).join(d.name.trim());
                ui.label(RichText::new(format!("{}  ⇐ jonction ⇐  {}", new_t.display(), e.source)).color(GREY));
                ui.add_space(6.0);
                ui.checkbox(&mut d.kill, "\u{E711} Fermer les applis liées à ce dossier");
                ui.checkbox(&mut d.force, "\u{E945} Forcer : fermer tout programme qui bloque le dossier");
                if d.force {
                    ui.indent("rf", |ui| {
                        ui.checkbox(&mut d.force_shell, "\u{E770} Forcer aussi Windows (Explorateur, menu Démarrer…)");
                    });
                }
                let free = ops::free_space(&new_t);
                let problem = if d.dest_root.trim().is_empty() || d.name.trim().is_empty() {
                    Some("Choisis un disque ou un dossier de destination.".to_string())
                } else if ops::drive_of(&new_t).len() != 2 {
                    Some("La destination doit être un chemin complet (ex. D:\\C-Offload).".into())
                } else if ops::same_path(&new_t, Path::new(&e.target)) {
                    Some("C'est l'emplacement actuel.".into())
                } else if free.is_some_and(|f| f < e.bytes + (512 << 20)) {
                    Some(format!("Pas assez de place sur {} ({} libres).", ops::drive_of(&new_t), ops::human(free.unwrap_or(0))))
                } else {
                    None
                };
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Étapes : copie vers le nouvel endroit → l'ancienne copie est mise de côté → synchro finale et vérification → \
                         la jonction pointe vers le nouvel endroit → l'ancienne copie est supprimée. En cas d'échec, tout est remis comme avant.",
                    )
                    .small()
                    .color(GREY),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(problem.is_none(), egui::Button::new(RichText::new("↗ Redéplacer").strong())).clicked() {
                        go = true;
                    }
                    if ui.button("Annuler").clicked() {
                        keep = false;
                    }
                    if let Some(p) = &problem {
                        ui.colored_label(ORANGE, p);
                    }
                });
            });
        if go {
            let names = if d.kill { related_names(&e) } else { Vec::new() };
            let opts = jobs::RelocateOpts {
                id: d.id,
                new_target: PathBuf::from(d.dest_root.trim()).join(d.name.trim()),
                blockers: Blockers { kill: d.kill, names, service: String::new() },
                force: Force { on: d.force, shell: d.force && d.force_shell },
            };
            self.start("Redéplacement", move |w| jobs::do_relocate(w, opts));
        } else if keep {
            self.relocate = Some(d);
        }
    }

    // -------------------------------------------------------------- Journal

    fn tab_log(&mut self, ui: &mut egui::Ui) {
        let log = self.worker.shared.lock().unwrap().log.clone();
        ui.horizontal(|ui| {
            if ui.button("Effacer").clicked() {
                self.worker.shared.lock().unwrap().log.clear();
            }
            if ui.button("Copier").clicked() {
                let txt: Vec<String> = log.iter().map(|(_, l)| l.clone()).collect();
                ui.ctx().copy_text(txt.join("\n"));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            for (lvl, line) in &log {
                let c = match lvl {
                    Level::Info => Color32::LIGHT_GRAY,
                    Level::Ok => GREEN,
                    Level::Warn => ORANGE,
                    Level::Err => RED,
                };
                ui.label(RichText::new(line).monospace().color(c));
            }
        });
    }

    // -------------------------------------------------------------- confirmation

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.confirm else { return };
        let entries = self.worker.history.lock().unwrap().clone();
        let find = |id: u64| entries.iter().find(|e| e.id == id).cloned();
        let mut lines: Vec<(Color32, String)> = Vec::new();
        let title;
        match c {
            Confirm::Move => {
                title = "Déplacer ce dossier ?";
                lines.push((Color32::WHITE, format!("{}\n→ {}", self.src.trim(), self.dest_path().display())));
                lines.push((GREY, format!("Sauvegarde avant : {}", if self.backup { "oui" } else { "non" })));
                let n = self.checked_names();
                if self.kill && !n.is_empty() {
                    lines.push((ORANGE, format!("Ces applis seront fermées de force : {}", n.join(", "))));
                }
                if !self.service.trim().is_empty() {
                    lines.push((GREY, format!("Service arrêté pendant l'opération : {}", self.service.trim())));
                }
                if !self.lockers_system.is_empty() {
                    lines.push((
                        RED,
                        format!(
                            "⚠ Des programmes de Windows gardent des fichiers de ce dossier ouverts : {}. LinkMover ne les ferme pas{} : \
                             le déplacement échouera sans doute (l'original ne sera pas touché).",
                            self.lockers_system,
                            if self.force && self.force_shell { " (ce ne sont pas des morceaux de l'interface)" } else { " sans « Forcer aussi Windows »" }
                        ),
                    ));
                }
                if self.force && self.force_shell {
                    lines.push((ORANGE, "La barre des tâches et l'Explorateur vont disparaître quelques secondes, puis revenir.".into()));
                }
                if self.force {
                    lines.push((
                        ORANGE,
                        if self.lockers.is_empty() {
                            "Forcer : aucun programme ne bloque le dossier pour l'instant.".to_string()
                        } else {
                            format!("Forcer : ces programmes bloquent le dossier en ce moment et seront fermés si besoin : {}", self.lockers)
                        },
                    ));
                }
            }
            Confirm::Restore { id, from_backup, names } => {
                let Some(e) = find(*id) else { self.confirm = None; return };
                if *from_backup {
                    title = "Restaurer la sauvegarde ?";
                    lines.push((Color32::WHITE, format!("{}\n→ {}", e.backup.clone().unwrap_or_default(), e.source)));
                    lines.push((ORANGE, "Le contenu actuel est gardé à côté (.__avant-restauration-…) ou, si c'est une jonction, la jonction est retirée.".into()));
                } else {
                    title = "Annuler cette liaison ?";
                    lines.push((Color32::WHITE, format!("{}\n→ {}", e.target, e.source)));
                    lines.push((GREY, format!("Il faut {} de libre sur {}", ops::human(e.bytes), ops::drive_of(Path::new(&e.source)))));
                    if self.r_delete_target {
                        lines.push((ORANGE, format!("La copie {} sera supprimée ensuite.", e.target)));
                    }
                }
                if self.r_kill && !names.is_empty() {
                    lines.push((ORANGE, format!("Ces applis seront fermées de force : {}", names.join(", "))));
                }
            }
            Confirm::DeleteBackup(id) => {
                let Some(e) = find(*id) else { self.confirm = None; return };
                title = "Supprimer la sauvegarde ?";
                lines.push((RED, format!("{}\nsera supprimée définitivement.", e.backup.unwrap_or_default())));
            }
            Confirm::Forget(id) => {
                let Some(e) = find(*id) else { self.confirm = None; return };
                title = "Retirer de la liste ?";
                lines.push((GREY, format!("{} → {}\n(aucun fichier n'est touché)", e.source, e.target)));
            }
            Confirm::Delete { path, size, files, link } => {
                title = if *link {
                    "Supprimer ce lien ?"
                } else if files.is_some() {
                    "Supprimer ce dossier ?"
                } else {
                    "Supprimer ce fichier ?"
                };
                if *link {
                    lines.push((Color32::WHITE, path.clone()));
                    lines.push((GREY, "Seul le lien est retiré : les fichiers vers lesquels il pointe ne sont pas touchés.".into()));
                    let low = path.trim_end_matches('\\').to_lowercase();
                    if entries.iter().any(|e| e.source.trim_end_matches('\\').to_lowercase() == low && e.restored.is_none()) {
                        lines.push((ORANGE, "C'est une liaison LinkMover : elle sera marquée cassée. Pour la défaire proprement, utilise plutôt l'onglet Liaisons.".into()));
                    }
                } else {
                    lines.push((Color32::WHITE, format!("{path}\n{}", ops::human(*size))));
                }
                if let Some(why) = ops::forbidden(Path::new(path)).filter(|_| !*link) {
                    lines.push((RED, format!("⚠ Attention : {why}. Le supprimer peut empêcher Windows ou des programmes de fonctionner.")));
                }
                if let (Some(n), false) = (files, *link) {
                    lines.push((ORANGE, format!("Le dossier et tout son contenu ({} fichiers) seront supprimés.", fmt_n(*n))));
                }
                if delete::is_system(Path::new(path)) {
                    lines.push((RED, "⚠ Fichier de Windows ou d'un programme installé : le supprimer peut casser ce programme.".into()));
                }
                if !self.is_admin {
                    lines.push((GREY, "\u{EA18} S'il est protégé, LinkMover demandera les droits admin (fenêtre UAC), comme un sudo.".into()));
                }
            }
        }
        let is_delete = matches!(self.confirm, Some(Confirm::Delete { .. }));
        let is_link = matches!(self.confirm, Some(Confirm::Delete { link: true, .. }));
        let mut decision: Option<bool> = None;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                for (c, l) in &lines {
                    ui.colored_label(*c, l);
                    ui.add_space(4.0);
                }
                if is_delete && !is_link {
                    ui.checkbox(&mut self.del_permanent, "Supprimer définitivement (sinon : corbeille)");
                    if self.del_permanent {
                        ui.colored_label(RED, "Irréversible : rien ne pourra pas être récupéré.");
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Confirmer").strong()).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Annuler").clicked() {
                        decision = Some(false);
                    }
                });
            });
        match decision {
            Some(true) => {
                let c = self.confirm.take().unwrap();
                match c {
                    Confirm::Move => self.launch_move(),
                    Confirm::Restore { id, from_backup, names } => {
                        let o = RestoreOpts {
                            id,
                            from_backup,
                            delete_target: self.r_delete_target,
                            blockers: Blockers { kill: self.r_kill, names, service: self.r_service.clone() },
                        };
                        self.start(if from_backup { "Restauration de la sauvegarde" } else { "Annulation de la liaison" }, move |w| {
                            jobs::do_restore(w, o)
                        });
                    }
                    Confirm::DeleteBackup(id) => self.start("Suppression de la sauvegarde", move |w| jobs::do_delete_backup(w, id)),
                    Confirm::Forget(id) => {
                        let mut h = self.worker.history.lock().unwrap();
                        h.retain(|e| e.id != id);
                        history::save(&h);
                    }
                    Confirm::Delete { path, files, link, .. } => {
                        let (permanent, is_admin, hwnd, scan) = (self.del_permanent, self.is_admin, ui_hwnd(), self.scan.clone());
                        let title = if link {
                            "Suppression du lien"
                        } else if files.is_some() {
                            "Suppression du dossier"
                        } else {
                            "Suppression du fichier"
                        };
                        self.start(title, move |w| {
                            let r = delete::do_delete(w, Path::new(&path), permanent, is_admin, hwnd);
                            if r.is_ok()
                                && let Some(s) = scan
                            {
                                s.remove(&path);
                            }
                            r
                        });
                    }
                }
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.updater.tick(&ctx);
        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Scan => self.tab_scan(ui),
            Tab::Move => self.tab_move(ui),
            Tab::History => self.tab_history(ui),
            Tab::Log => self.tab_log(ui),
        });
        self.confirm_window(&ctx);
        self.relocate_window(&ctx);
    }
}

// ------------------------------------------------------------------ utilitaires

const GENERIC: &[&str] = &["cache", "data", "user data", "local", "roaming", "models", "blobs", "config", "temp", "files"];

/// "…\uv\cache" -> "uv-cache", "…\.gradle" -> "gradle", "…\Roaming\Vortex" -> "Vortex"
fn suggested_name(p: &Path) -> String {
    let leaf = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let parent = p.parent().and_then(|x| x.file_name()).map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let base = if GENERIC.contains(&leaf.to_lowercase().as_str()) && !parent.is_empty() {
        format!("{parent}-{leaf}")
    } else {
        leaf
    };
    base.trim_start_matches('.').to_string()
}

/// Carte d'un disque dans l'onglet Liaisons. `bar` : (octets des liaisons, octets utilisés, total).
fn drive_card(ui: &mut egui::Ui, selected: bool, title: &str, line: &str, bar: Option<(u64, u64, u64)>, sub: &str) -> egui::Response {
    let fill = if selected { Color32::from_rgb(40, 70, 110) } else { ui.visuals().faint_bg_color };
    let r = egui::Frame::group(ui.style())
        .fill(fill)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.vertical(|ui| {
            ui.set_width(230.0);
            ui.set_min_height(74.0);
            ui.label(RichText::new(title).strong().size(16.0));
            ui.label(line);
            if let Some((links, used, total)) = bar {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(230.0, 10.0), egui::Sense::hover());
                let p = ui.painter();
                let w = |b: u64| rect.width() * (b as f32 / total.max(1) as f32).clamp(0.0, 1.0);
                p.rect_filled(rect, 2.0, Color32::from_gray(40));
                p.rect_filled(egui::Rect::from_min_size(rect.min, egui::vec2(w(used), rect.height())), 2.0, Color32::from_gray(110));
                p.rect_filled(egui::Rect::from_min_size(rect.min, egui::vec2(w(links), rect.height())), 2.0, Color32::from_rgb(90, 150, 230));
            }
            ui.label(RichText::new(sub).small().color(GREY));
            });
        })
        .response;
    ui.interact(r.rect, ui.scope_id().with(("carte", title)), egui::Sense::click())
        .on_hover_text("Bleu : place prise par les liaisons · gris : le reste utilisé · foncé : libre")
}

/// Process liés à une liaison (pour « fermer les applis liées »).
fn related_names(e: &history::Entry) -> Vec<String> {
    let mut n: Vec<String> =
        procs::related(Path::new(&e.source), Some(Path::new(&e.target)), "").iter().map(|p| procs::stem_of(&p.name)).collect();
    n.sort();
    n.dedup();
    n
}

/// 1234567 -> "1 234 567"
fn fmt_n(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{202f}');
        }
        out.push(c);
    }
    out
}

fn quick_paths() -> Vec<(&'static str, String)> {
    let profile = std::env::var("USERPROFILE").unwrap_or_default();
    vec![
        ("Profil", profile.clone()),
        ("AppData\\Local", format!(r"{profile}\AppData\Local")),
        ("AppData\\Roaming", format!(r"{profile}\AppData\Roaming")),
        ("ProgramData", r"C:\ProgramData".into()),
        ("C:\\", r"C:\".into()),
    ]
}

/// Utilise les polices de Windows : Segoe UI pour le texte, Segoe UI Symbol / Emoji pour les
/// icônes (les polices intégrées d'egui n'ont pas les emojis -> carrés).
fn setup_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into()) + r"\Fonts";
    let mut fonts = FontDefinitions::default();
    let mut load = |name: &str, file: &str| -> bool {
        match std::fs::read(format!(r"{dir}\{file}")) {
            Ok(bytes) => {
                fonts.font_data.insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    let text = load("segoe", "segoeui.ttf");
    // Icônes de Windows (celles de l'Explorateur et des Paramètres), écrites en `\u{E…}` dans
    // les libellés : Windows 11 a Segoe Fluent Icons, Windows 10 Segoe MDL2 Assets (mêmes codes).
    let icons = load("segoe-icons", "SegoeIcons.ttf") || load("segoe-icons", "segmdl2.ttf");
    let sym = load("segoe-symbol", "seguisym.ttf");
    let emoji = load("segoe-emoji", "seguiemj.ttf");
    // Les icônes tombent un peu haut à côté du texte : on les recale sur la ligne.
    if let Some(f) = fonts.font_data.get_mut("segoe-icons").and_then(Arc::get_mut) {
        f.tweak.y_offset_factor = 0.12;
    }
    for (family, front) in [(FontFamily::Proportional, true), (FontFamily::Monospace, false)] {
        let list = fonts.families.entry(family).or_default();
        if front && text {
            list.insert(0, "segoe".into());
        }
        if icons {
            list.push("segoe-icons".into());
        }
        if sym {
            list.push("segoe-symbol".into());
        }
        if emoji {
            list.push("segoe-emoji".into());
        }
    }
    ctx.set_fonts(fonts);
}

fn open_in_explorer(p: &Path) {
    let _ = std::process::Command::new("explorer").arg(p).spawn();
}

/// Relance l'exe via explorer.exe, qui le démarre hors du conteneur MSIX.
fn relaunch_outside() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new("explorer.exe").arg(exe).spawn().is_ok()
}

/// Fenêtre de l'app, à laquelle rattacher une demande UAC (à appeler depuis le thread de l'interface).
fn ui_hwnd() -> isize {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let h = unsafe {
        let h = GetActiveWindow();
        if h.is_null() { GetForegroundWindow() } else { h }
    };
    h as isize
}

/// Relance l'app en admin. La demande UAC est rattachée à notre fenêtre (sinon Windows
/// l'ouvre en arrière-plan et elle ne fait que clignoter dans la barre des tâches).
/// L'appel bloque jusqu'à la réponse : il tourne dans un thread pour ne pas figer l'interface.
fn relaunch_admin(w: Worker) {
    let hwnd = ui_hwnd();
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let Ok(exe) = std::env::current_exe() else { return };
        let dir_s = exe.parent().map(|d| d.display().to_string()).unwrap_or_default();
        let op = ops::wide("runas");
        let file = ops::wide(&exe.display().to_string());
        let dir = ops::wide(&dir_s);
        let r = unsafe {
            ShellExecuteW(hwnd as _, op.as_ptr(), file.as_ptr(), std::ptr::null(), dir.as_ptr(), SW_SHOWNORMAL)
        } as isize;
        if r > 32 {
            w.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if r == 5 {
            // Annulé par l'utilisateur… ou fenêtre UAC (consent.exe) qui a planté.
            w.log(
                Level::Warn,
                "Passage en admin annulé. Si la fenêtre UAC n'est jamais apparue, elle a planté (bug Windows) : \
                 redémarre le PC, ou lance LinkMover via le Gestionnaire des tâches > Fichier > Exécuter une \
                 nouvelle tâche > coche « Créer cette tâche avec des privilèges d'administration ».",
            );
            w.shared.lock().unwrap().last = Some(Err(
                "Admin annulé. Fenêtre UAC jamais affichée ? Voir le Journal pour la solution.".into(),
            ));
            w.ctx.request_repaint();
        } else {
            w.log(Level::Err, format!("Impossible de relancer en admin (code {r})."));
            w.shared.lock().unwrap().last = Some(Err(format!("Relance en admin impossible (code {r}).")));
            w.ctx.request_repaint();
        }
    });
}
