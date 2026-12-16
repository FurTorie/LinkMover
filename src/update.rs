//! Mises à jour : la version de l'app est celle de Cargo.toml. Chaque version poussée sur main
//! est publiée par GitHub Actions en release `vX.Y.Z` (installeur + empreinte SHA-256).
//! L'app regarde la dernière release au démarrage puis toutes les 6 h ; « Mettre à jour »
//! télécharge l'installeur, vérifie son empreinte, le lance en silencieux et se ferme :
//! l'installeur remplace l'app puis la relance.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "FurTorie/LinkMover";
const EVERY: Duration = Duration::from_secs(6 * 3600);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    installer: String,
    sha256: String,
}

#[derive(Clone, Debug, Default)]
pub enum State {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(String),
    /// Installeur lancé : l'app va se fermer.
    Installing,
    Failed(String),
}

#[derive(Clone)]
pub struct Updater {
    pub state: Arc<Mutex<State>>,
    last_check: Arc<Mutex<Option<Instant>>>,
}

impl Updater {
    pub fn new() -> Self {
        Self { state: Arc::default(), last_check: Arc::default() }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// À appeler à chaque image : lance une vérification si la dernière date de plus de 6 h.
    pub fn tick(&self, ctx: &eframe::egui::Context) {
        let due = {
            let mut l = self.last_check.lock().unwrap();
            let due = l.is_none_or(|t| t.elapsed() > EVERY);
            if due {
                *l = Some(Instant::now());
            }
            due
        };
        if due {
            self.check(ctx);
        }
        // Repasser plus tard même si l'interface ne bouge pas.
        ctx.request_repaint_after(Duration::from_secs(600));
    }

    pub fn check(&self, ctx: &eframe::egui::Context) {
        {
            let mut s = self.state.lock().unwrap();
            if matches!(*s, State::Checking | State::Downloading(_) | State::Installing) {
                return;
            }
            *s = State::Checking;
        }
        *self.last_check.lock().unwrap() = Some(Instant::now());
        let (st, ctx) = (self.state.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match latest() {
                Ok(Some(rel)) => State::Available(rel),
                Ok(None) => State::UpToDate,
                Err(e) => State::Failed(e),
            };
            *st.lock().unwrap() = r;
            ctx.request_repaint();
        });
    }

    /// Télécharge, vérifie et lance l'installeur ; ferme l'app s'il démarre.
    pub fn install(&self, rel: Release, ctx: &eframe::egui::Context) {
        *self.state.lock().unwrap() = State::Downloading(rel.version.clone());
        let (st, ctx) = (self.state.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = download_and_run(&rel);
            *st.lock().unwrap() = match r {
                Ok(()) => State::Installing,
                Err(e) => State::Failed(e),
            };
            if matches!(*st.lock().unwrap(), State::Installing) {
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
            }
            ctx.request_repaint();
        });
    }
}

/// `curl.exe` est livré avec Windows 10 et 11 : pas besoin d'un client HTTPS dans l'app.
/// `follow` : suivre les redirections (téléchargements) ; sinon on lit seulement leur adresse.
fn run_curl(follow: bool, args: &[&str]) -> Result<Vec<u8>, String> {
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let out = std::process::Command::new(Path::new(&sys).join(r"System32\curl.exe"))
        .args(["-fsS", "--retry", "2", "-A", "LinkMover"])
        .args(if follow { &["-L"][..] } else { &[][..] })
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("curl introuvable : {e}"))?;
    if !out.status.success() {
        return Err(explain_curl(out.status.code(), &String::from_utf8_lossy(&out.stderr)));
    }
    Ok(out.stdout)
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    run_curl(true, args)
}

/// Message lisible à partir de l'erreur de curl (son texte brut est en anglais et mal encodé).
fn explain_curl(code: Option<i32>, stderr: &str) -> String {
    match code {
        Some(6) => "pas d'accès à internet (GitHub introuvable)".into(),
        Some(7) => "GitHub ne répond pas (connexion refusée)".into(),
        Some(28) => "GitHub met trop de temps à répondre".into(),
        Some(22) => "fichier introuvable sur GitHub".into(),
        Some(35 | 60) => "le réseau détourne la connexion à GitHub (certificat refusé) : box, DNS, VPN ou antivirus".into(),
        _ => {
            let first = stderr.lines().next().unwrap_or_default().trim();
            if first.is_empty() { "pas de connexion à GitHub".into() } else { first.to_string() }
        }
    }
}

/// "1.2.10" → [1, 2, 10] ; un `v` devant est ignoré.
fn parse(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches('v').split(['.', '-', '+']).map_while(|p| p.parse().ok()).collect()
}

pub fn newer(remote: &str, local: &str) -> bool {
    parse(remote) > parse(local)
}

/// Version de la dernière release, lue dans la redirection de github.com/…/releases/latest.
/// Ne passe pas par api.github.com, que certains réseaux bloquent.
fn latest_tag() -> Result<String, String> {
    let url = format!("https://github.com/{REPO}/releases/latest");
    let out = run_curl(false, &["--max-time", "20", "-o", "NUL", "-w", "%{redirect_url}", &url])?;
    let loc = String::from_utf8_lossy(&out).trim().to_string();
    let tag = loc.rsplit_once("/tag/").map(|(_, t)| t.to_string()).unwrap_or_default();
    if parse(&tag).is_empty() {
        return Err("aucune release publiée trouvée".into());
    }
    Ok(tag.trim_start_matches('v').to_string())
}

/// Repli : l'API GitHub, si github.com n'a pas répondu.
fn latest_tag_api() -> Result<String, String> {
    let body = curl(&["--max-time", "20", "-H", "Accept: application/vnd.github+json", &format!("https://api.github.com/repos/{REPO}/releases/latest")])?;
    let j: serde_json::Value = serde_json::from_slice(&body).map_err(|e| format!("réponse GitHub illisible : {e}"))?;
    Ok(j["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string())
}

/// Dernière release publiée, si elle est plus récente que cette app.
fn latest() -> Result<Option<Release>, String> {
    let version = latest_tag().or_else(|e| latest_tag_api().map_err(|_| e))?;
    if !newer(&version, VERSION) {
        return Ok(None);
    }
    // Noms fixés par le workflow Release.
    let installer = format!("https://github.com/{REPO}/releases/download/v{version}/LinkMover-Setup-{version}.exe");
    let sha = String::from_utf8_lossy(&curl(&["--max-time", "20", &format!("{installer}.sha256")])?).to_string();
    let sha256 = sha.split_whitespace().next().unwrap_or_default().to_lowercase();
    if sha256.len() != 64 {
        return Err("empreinte SHA-256 invalide".into());
    }
    let notes = format!("Nouveautés : https://github.com/{REPO}/releases/tag/v{version}");
    Ok(Some(Release { version, notes, installer, sha256 }))
}

fn sha256_of(p: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(p).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn download_and_run(rel: &Release) -> Result<(), String> {
    let dir = std::env::temp_dir().join("LinkMover-maj");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file: PathBuf = dir.join(format!("LinkMover-Setup-{}.exe", rel.version));
    curl(&["--max-time", "600", "-o", &file.display().to_string(), &rel.installer])?;
    let got = sha256_of(&file)?;
    if got != rel.sha256 {
        let _ = std::fs::remove_file(&file);
        return Err("le fichier téléchargé est abîmé (empreinte différente) : réessaie plus tard".into());
    }
    // L'installeur relance LinkMover à la fin quand il tourne en silencieux.
    std::process::Command::new(&file)
        .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS"])
        .spawn()
        .map_err(|e| format!("impossible de lancer l'installeur : {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::newer;

    #[test]
    fn compare_versions() {
        assert!(newer("0.2.0", "0.1.9"));
        assert!(newer("v1.0.10", "1.0.9"), "numérique, pas alphabétique");
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("", "0.1.0"), "tag illisible : jamais de mise à jour");
    }
}
