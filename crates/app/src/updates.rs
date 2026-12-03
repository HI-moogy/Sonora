//! Sonora updating itself from its GitHub releases, and the Updates window.
//!
//! With automatic updates on (the default), Sonora checks when it starts
//! and every few hours, and installs a new version to start the next time
//! it does; Update now restarts into it right away. With them off, it only
//! checks while the Updates window is open. Only the packages built for a
//! release update (`scripts/package-*` set `SONORA_UPDATES`): a build from
//! source isn't a release, and one would replace it.

mod fetch;
mod install;
mod release;
mod sha256;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::theme;
use fetch::{fetch, Kind};
pub use install::UPDATED_ARG;
use release::{Note, Platform, Release, Version};

/// Whether this build updates itself.
const PACKAGED: bool = option_env!("SONORA_UPDATES").is_some();
/// The GitHub repository releases come from, from Cargo.toml.
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// After starting, a moment for Sonora's own work before the first check.
const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// After a failed automatic check (offline, say).
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// How long a check counts as current: opening the window checks again
/// after that.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);

/// A newer version, and what's new in it since this one.
struct Update {
    release: Release,
    notes: Vec<Note>,
}

#[derive(Clone)]
enum Status {
    /// This build doesn't update itself.
    Off,
    NotChecked,
    Checking,
    UpToDate,
    Available(Arc<Update>),
    /// Downloading, with how much is done (0 to 1).
    Downloading(Arc<Update>, f32),
    /// In place: it starts the next time Sonora does.
    Installed(Arc<Update>),
    /// What went wrong, and the update it was installing, if any.
    Failed(String, Option<Arc<Update>>),
}

impl Status {
    fn update(&self) -> Option<&Arc<Update>> {
        match self {
            Status::Available(update) | Status::Downloading(update, _) | Status::Installed(update) => Some(update),
            Status::Failed(_, update) => update.as_ref(),
            Status::Off | Status::NotChecked | Status::Checking | Status::UpToDate => None,
        }
    }
}

/// The window's main button: its label, and whether it can be clicked.
fn button(status: &Status) -> (&'static str, bool) {
    match status {
        Status::Off => ("Updates off", false),
        Status::NotChecked | Status::Checking => ("Checking…", false),
        Status::UpToDate => ("Up to date", false),
        Status::Available(_) | Status::Installed(_) | Status::Failed(_, Some(_)) => ("Update now", true),
        Status::Downloading(..) => ("Updating…", false),
        Status::Failed(_, None) => ("Try again", true),
    }
}

/// What the worker shares with the window.
struct Shared {
    status: Status,
    checked: Option<Instant>,
    /// Update now finished installing: start it and quit.
    restart: bool,
}

enum Command {
    Check,
    /// Install the update found, then restart into it.
    Install,
    Automatic(bool),
}

/// Checks and installs on a thread of its own; [`Updater::show`] is the
/// Updates window.
pub struct Updater {
    shared: Arc<Mutex<Shared>>,
    commands: Option<Sender<Command>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    exe: Option<PathBuf>,
    automatic: bool,
    window_open: bool,
    /// A problem outside the status: saving the setting, or restarting.
    problem: Option<String>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The repository's `owner/name`, if it's on GitHub.
fn repository_path() -> Option<&'static str> {
    REPOSITORY.strip_prefix("https://github.com/").map(|path| path.trim_end_matches('/')).filter(|path| path.contains('/'))
}

impl Updater {
    pub fn start(ctx: &egui::Context) -> Self {
        let automatic = common::load_presets().updates.automatic;
        let mut updater = Self::with_status(Status::Off, automatic);
        if !PACKAGED || Platform::THIS == Platform::Other || repository_path().is_none() {
            return updater;
        }
        // Read now: once replaced, Linux reports the running program as deleted.
        let Some(exe) = std::env::current_exe().ok().filter(|exe| exe.is_file()) else {
            lock(&updater.shared).status = Status::Failed("Couldn't find Sonora's own program file.".into(), None);
            return updater;
        };
        lock(&updater.shared).status = Status::NotChecked;
        let (commands, received) = mpsc::channel();
        let worker = Worker {
            ctx: ctx.clone(),
            shared: updater.shared.clone(),
            cancelled: updater.cancelled.clone(),
            exe: exe.clone(),
            work: install::work_dir(),
        };
        updater.worker = std::thread::Builder::new().name("updates".into()).spawn(move || worker.run(received, automatic)).ok();
        updater.commands = Some(commands);
        updater.exe = Some(exe);
        updater
    }

    fn with_status(status: Status, automatic: bool) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared { status, checked: None, restart: false })),
            commands: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            worker: None,
            exe: None,
            automatic,
            window_open: false,
            problem: None,
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    pub fn open(&mut self) {
        self.window_open = true;
        let shared = lock(&self.shared);
        let stale = shared.checked.is_none_or(|checked| checked.elapsed() > FRESH_FOR);
        if stale && matches!(shared.status, Status::NotChecked | Status::UpToDate | Status::Failed(_, None)) {
            drop(shared);
            self.send(Command::Check);
        }
    }

    /// Starts the new version once Update now has installed it. Returns
    /// whether this Sonora should now quit.
    pub fn take_restart(&mut self) -> bool {
        if !std::mem::take(&mut lock(&self.shared).restart) {
            return false;
        }
        let Some(exe) = &self.exe else { return false };
        match install::start_new_version(exe) {
            Ok(()) => true,
            Err(error) => {
                self.problem = Some(format!("Couldn't restart Sonora: {error}. The new version starts the next time you open Sonora."));
                false
            }
        }
    }

    /// "Update available" by the version in the header, when there is one.
    pub fn badge(&mut self, ui: &mut egui::Ui) {
        let label = match lock(&self.shared).status {
            Status::Available(_) | Status::Failed(_, Some(_)) => "Update available",
            Status::Downloading(..) => "Updating…",
            Status::Installed(_) => "Update ready",
            _ => return,
        };
        let badge = egui::Button::new(egui::RichText::new(label).small().color(theme::accent())).frame(false);
        if ui.add(badge).on_hover_text("Open Updates").clicked() {
            self.open();
        }
    }

    /// The Updates window: your version, the automatic setting, what's new
    /// in a newer version, and Update now.
    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.window_open {
            return;
        }
        let (status, checked) = {
            let shared = lock(&self.shared);
            (shared.status.clone(), shared.checked)
        };
        let mut open = true;
        let mut automatic = self.automatic;
        let mut pressed = false;
        egui::Window::new("Updates")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .default_pos(ctx.content_rect().center() - egui::vec2(210.0, 200.0))
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(format!("You have Sonora {}", Version::current())).strong());
                ui.add_space(4.0);
                ui.add_enabled(!matches!(status, Status::Off), egui::Checkbox::new(&mut automatic, "Update automatically"));
                let how = if matches!(status, Status::Off) {
                    "Updates are off in this copy of Sonora: it was built from source, not downloaded from GitHub."
                } else if automatic {
                    "Sonora checks GitHub when it starts and every 6 hours, and installs a new version to start the next time you open it."
                } else {
                    "Sonora only checks GitHub while this window is open, and updates when you click Update now."
                };
                ui.label(egui::RichText::new(how).small().color(theme::text_muted()));
                ui.add_space(8.0);
                status_ui(ui, &status, checked);
                if let Some(problem) = &self.problem {
                    ui.colored_label(theme::danger(), problem);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let (label, enabled) = button(&status);
                    let button = if enabled { theme::primary_button(label) } else { egui::Button::new(label) };
                    pressed = ui.add_enabled(enabled, button).clicked();
                    if let Some(update) = status.update() {
                        ui.hyperlink_to("Release page", &update.release.page);
                    }
                });
                if button(&status) == ("Update now", true) {
                    ui.label(egui::RichText::new("Sonora restarts to finish.").small().color(theme::text_muted()));
                }
            });
        self.window_open = open;
        if automatic != self.automatic {
            self.automatic = automatic;
            self.problem = common::update_presets(|presets| presets.updates.automatic = automatic)
                .err()
                .map(|error| format!("Couldn't save this setting: {error}"));
            self.send(Command::Automatic(automatic));
        }
        if pressed {
            self.problem = None;
            match status {
                Status::Installed(_) => {
                    lock(&self.shared).restart = true;
                    ctx.request_repaint();
                }
                Status::Failed(_, None) => self.send(Command::Check),
                _ => self.send(Command::Install),
            }
        }
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        // A download in progress stops within a moment; nothing half-done
        // is left in place of Sonora.
        self.cancelled.store(true, Ordering::Relaxed);
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn status_ui(ui: &mut egui::Ui, status: &Status, checked: Option<Instant>) {
    match status {
        Status::Off => {}
        Status::NotChecked | Status::Checking => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.label("Checking for updates…");
            });
        }
        Status::UpToDate => {
            ui.label("You have the newest version.");
            if let Some(checked) = checked {
                ui.label(egui::RichText::new(format!("Checked {}.", ago(checked.elapsed()))).small().color(theme::text_muted()));
            }
        }
        Status::Available(update) => {
            ui.label(egui::RichText::new(format!("Sonora {} is out.", update.release.version)).strong());
            notes_ui(ui, update);
        }
        Status::Downloading(update, done) => {
            ui.label(format!("Downloading Sonora {}…", update.release.version));
            ui.add(egui::ProgressBar::new(*done).show_percentage());
            notes_ui(ui, update);
        }
        Status::Installed(update) => {
            ui.label(
                egui::RichText::new(format!("Sonora {} is installed: it starts the next time you open Sonora.", update.release.version))
                    .strong(),
            );
            notes_ui(ui, update);
        }
        Status::Failed(problem, update) => {
            ui.colored_label(theme::danger(), problem);
            if let Some(update) = update {
                notes_ui(ui, update);
            }
        }
    }
}

/// What's new, as a list under each heading (New, Fixed…); an item's full
/// description shows on hover.
fn notes_ui(ui: &mut egui::Ui, update: &Update) {
    theme::section(ui, "What's new");
    if update.notes.is_empty() {
        ui.label(egui::RichText::new("See the release page.").color(theme::text_muted()));
        return;
    }
    let mut kinds: Vec<&str> = Vec::new();
    for note in &update.notes {
        if !kinds.contains(&note.kind.as_str()) {
            kinds.push(&note.kind);
        }
    }
    egui::ScrollArea::vertical().max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
        for kind in kinds {
            if !kind.is_empty() {
                ui.label(egui::RichText::new(kind).strong());
            }
            for note in update.notes.iter().filter(|note| note.kind == kind) {
                let item = ui.label(format!("•  {}", note.title));
                if !note.detail.is_empty() {
                    item.on_hover_text(&note.detail);
                }
            }
        }
    });
}

fn ago(elapsed: Duration) -> String {
    match elapsed.as_secs() / 60 {
        0 => "just now".into(),
        1 => "a minute ago".into(),
        minutes @ 2..60 => format!("{minutes} minutes ago"),
        60..120 => "an hour ago".into(),
        minutes => format!("{} hours ago", minutes / 60),
    }
}

/// Checks and installs, off the UI thread.
struct Worker {
    ctx: egui::Context,
    shared: Arc<Mutex<Shared>>,
    cancelled: Arc<AtomicBool>,
    exe: PathBuf,
    work: PathBuf,
}

impl Worker {
    fn status(&self) -> Status {
        lock(&self.shared).status.clone()
    }

    fn set(&self, status: Status) {
        lock(&self.shared).status = status;
        self.ctx.request_repaint();
    }

    fn run(self, commands: Receiver<Command>, mut automatic: bool) {
        let mut next_automatic = Instant::now() + FIRST_CHECK;
        loop {
            let command = if automatic {
                commands.recv_timeout(next_automatic.saturating_duration_since(Instant::now()))
            } else {
                commands.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match command {
                Ok(Command::Check) => self.check(),
                Ok(Command::Install) => self.install(true),
                Ok(Command::Automatic(on)) => {
                    automatic = on;
                    next_automatic = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {
                    let fresh = lock(&self.shared).checked.is_some_and(|checked| checked.elapsed() < FRESH_FOR);
                    if !fresh {
                        self.check();
                    }
                    if matches!(self.status(), Status::Available(_)) {
                        self.install(false);
                    }
                    let failed = matches!(self.status(), Status::Failed(..));
                    next_automatic = Instant::now() + if failed { RETRY_AFTER } else { CHECK_EVERY };
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.cancelled.load(Ordering::Relaxed) {
                return;
            }
        }
    }

    fn check(&self) {
        // Once one is in place, there's nothing more to do until it starts.
        if matches!(self.status(), Status::Installed(_) | Status::Downloading(..)) {
            return;
        }
        self.set(Status::Checking);
        install::clean_up(&self.exe);
        let status = match self.find_update() {
            _ if self.cancelled.load(Ordering::Relaxed) => return,
            Ok(None) => Status::UpToDate,
            Ok(Some(update)) => Status::Available(Arc::new(update)),
            Err(error) => Status::Failed(format!("Couldn't check for updates: {error}."), None),
        };
        let mut shared = lock(&self.shared);
        shared.status = status;
        shared.checked = Some(Instant::now());
        drop(shared);
        self.ctx.request_repaint();
    }

    fn find_update(&self) -> Result<Option<Update>, String> {
        let path = repository_path().ok_or("Sonora doesn't know where its releases are")?;
        let current = Version::current();
        let list = self.fetch_text(&format!("https://api.github.com/repos/{path}/releases?per_page=30"), Kind::Api)?;
        let Some(release) = release::newest(&list, &current, REPOSITORY, Platform::THIS)? else {
            return Ok(None);
        };
        // The changelog at the new version's tag also covers versions that
        // were never published on their own; the release's notes do if it
        // can't be had.
        let notes = self
            .fetch_text(&format!("https://raw.githubusercontent.com/{path}/{}/CHANGELOG.md", release.tag), Kind::File)
            .map(|changelog| release::changelog_notes(&changelog, &current, &release.version))
            .ok()
            .filter(|notes| !notes.is_empty())
            .unwrap_or_else(|| release::release_notes(&release.body));
        Ok(Some(Update { release, notes }))
    }

    fn fetch_text(&self, url: &str, kind: Kind) -> Result<String, String> {
        std::fs::create_dir_all(&self.work).map_err(|error| format!("couldn't make a folder for it ({error})"))?;
        let file = self.work.join("answer.txt");
        let result = fetch(url, &file, kind, &self.cancelled, &mut |_| {})
            .and_then(|()| std::fs::read_to_string(&file).map_err(|error| format!("couldn't read GitHub's answer ({error})")));
        let _ = std::fs::remove_file(&file);
        result
    }

    /// Installs the update found; with `restart`, Sonora then restarts into it.
    fn install(&self, restart: bool) {
        let update = match self.status() {
            Status::Available(update) | Status::Failed(_, Some(update)) => update,
            Status::Installed(_) => {
                lock(&self.shared).restart |= restart;
                self.ctx.request_repaint();
                return;
            }
            _ => return,
        };
        self.set(Status::Downloading(update.clone(), 0.0));
        let mut shown = Instant::now();
        let result = install::install(&update.release, &self.exe, &self.work, &self.cancelled, &mut |done| {
            if shown.elapsed() >= Duration::from_millis(100) {
                shown = Instant::now();
                self.set(Status::Downloading(update.clone(), done.min(1.0)));
            }
        });
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        match result {
            Ok(()) => {
                let mut shared = lock(&self.shared);
                shared.status = Status::Installed(update);
                shared.restart = restart;
                drop(shared);
                self.ctx.request_repaint();
            }
            Err(error) => self.set(Status::Failed(format!("Couldn't update: {error}."), Some(update))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> Arc<Update> {
        let changelog = include_str!("../../../CHANGELOG.md");
        let (after, upto) = (Version::parse("0.1.0-alpha.7").unwrap(), Version::parse("0.1.0-alpha.9").unwrap());
        Arc::new(Update {
            release: Release {
                version: upto.clone(),
                tag: "v0.1.0-alpha.9".into(),
                page: "https://github.com/HI-moogy/Sonora/releases/tag/v0.1.0-alpha.9".into(),
                package: release::Package { name: "Sonora.exe".into(), url: String::new(), size: 1, sha256: None },
                body: String::new(),
            },
            notes: release::changelog_notes(changelog, &after, &upto),
        })
    }

    #[test]
    fn the_button_says_up_to_date_greyed_out_when_there_is_nothing_newer() {
        assert_eq!(button(&Status::UpToDate), ("Up to date", false));
        assert_eq!(button(&Status::Available(update())), ("Update now", true));
        assert_eq!(button(&Status::Installed(update())), ("Update now", true));
        assert_eq!(button(&Status::Downloading(update(), 0.5)), ("Updating…", false));
        assert_eq!(button(&Status::Failed("offline".into(), None)), ("Try again", true));
        assert_eq!(button(&Status::Off), ("Updates off", false));
    }

    #[test]
    fn checked_times_read_naturally() {
        assert_eq!(ago(Duration::from_secs(30)), "just now");
        assert_eq!(ago(Duration::from_secs(5 * 60)), "5 minutes ago");
        assert_eq!(ago(Duration::from_secs(90 * 60)), "an hour ago");
        assert_eq!(ago(Duration::from_secs(7 * 3600)), "7 hours ago");
    }

    #[test]
    fn the_window_draws_every_status() {
        let statuses = [
            Status::Off,
            Status::NotChecked,
            Status::Checking,
            Status::UpToDate,
            Status::Available(update()),
            Status::Downloading(update(), 0.4),
            Status::Installed(update()),
            Status::Failed("Couldn't check for updates: couldn't reach GitHub (are you online?).".into(), None),
            Status::Failed("Couldn't update: the download stopped short.".into(), Some(update())),
        ];
        let ctx = egui::Context::default();
        for status in statuses {
            let mut updater = Updater::with_status(status, true);
            updater.window_open = true;
            for _ in 0..2 {
                // No renderer here to take the font textures.
                ctx.run_ui(egui::RawInput::default(), |ui| updater.show(ui.ctx())).textures_delta.clear();
            }
            assert!(updater.window_open);
        }
    }

    /// The real thing against GitHub: finds a newer version than 0.1.0-alpha.7,
    /// downloads it, checks it and puts it in place of a stand-in program in
    /// a scratch folder. Downloads a whole release (~37 MB on Windows).
    #[test]
    #[ignore = "uses the network and downloads a release"]
    fn updates_a_stand_in_from_github() {
        let scratch = std::env::temp_dir().join(format!("sonora-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let exe = scratch.join(if cfg!(windows) { "Sonora.exe" } else { "sonora" });
        std::fs::write(&exe, "the old version").unwrap();

        let worker = Worker {
            ctx: egui::Context::default(),
            shared: Arc::new(Mutex::new(Shared { status: Status::NotChecked, checked: None, restart: false })),
            cancelled: Arc::new(AtomicBool::new(false)),
            exe: exe.clone(),
            work: scratch.join("work"),
        };
        let path = repository_path().unwrap();
        let list = worker.fetch_text(&format!("https://api.github.com/repos/{path}/releases?per_page=30"), Kind::Api).unwrap();
        let old = Version::parse("0.1.0-alpha.7").unwrap();
        let release = release::newest(&list, &old, REPOSITORY, Platform::THIS).unwrap().expect("a release after 0.1.0-alpha.7");
        assert!(release.package.sha256.is_some(), "GitHub gives a digest");
        let changelog =
            worker.fetch_text(&format!("https://raw.githubusercontent.com/{path}/{}/CHANGELOG.md", release.tag), Kind::File).unwrap();
        let notes = release::changelog_notes(&changelog, &old, &release.version);
        assert!(notes.iter().any(|note| note.title == "A 10-band EQ like SteelSeries Sonar's"), "{notes:?}");

        let mut progress = Vec::new();
        install::install(&release, &exe, &worker.work, &worker.cancelled, &mut |done| progress.push(done)).unwrap();
        assert_eq!(std::fs::metadata(&exe).unwrap().len(), release.package.size);
        assert_eq!(sha256::of_file(&exe).unwrap(), release.package.sha256.unwrap());
        assert!(progress.iter().any(|done| *done > 0.0 && *done < 1.0), "progress was reported: {progress:?}");
        assert!(!worker.work.exists(), "the download folder is cleared");
        if cfg!(windows) {
            let old_copy = scratch.join("Sonora.exe.old");
            assert_eq!(std::fs::read_to_string(&old_copy).unwrap(), "the old version");
            install::clean_up(&exe);
            assert!(!old_copy.exists());
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
