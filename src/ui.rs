//! The window: pick drives and folders, compress them now, and keep them compressed on a schedule.

use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Sense, Stroke, StrokeKind, Vec2, pos2, vec2};

use crate::pass::Progress;
use crate::platform::priority::PassLock;
use crate::platform::schedule;
use crate::scope::{self, Drive, format_size};
use crate::store::{Config, Frequency, LastRun, RootStats};

/// A color scheme. Each one follows the same rules: used space takes the main hue and saved space a
/// lighter neighbor of it, actions (title, checkboxes, button) share the main hue, the schedule takes
/// the opposite hue, and the backgrounds lean toward the main hue.
#[derive(Clone, Copy)]
pub struct Palette {
    bg: Color32,
    card: Color32,
    edge: Color32,
    track: Color32,
    text: Color32,
    weak: Color32,
    accent: Color32,
    accent_dark: Color32,
    /// Drive letters, checkboxes and the Compactinate button.
    mark: Color32,
    mark_dark: Color32,
    used: Color32,
    saved: Color32,
    schedule: Color32,
    schedule_dark: Color32,
    warn: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub const SCHEMES: [(&str, Palette); 4] = [
    ("teal", Palette {
        bg: hex(0x111818), card: hex(0x182322), edge: hex(0x24332f), track: hex(0x1f2c2a),
        text: hex(0xe2eeeb), weak: hex(0x8aa39d),
        accent: hex(0x3ec1ae), accent_dark: hex(0x0c2a26), mark: hex(0x3ec1ae), mark_dark: hex(0x0c2a26), used: hex(0x3ec1ae), saved: hex(0xa6e8c8),
        schedule: hex(0xc39bf0), schedule_dark: hex(0x241a36), warn: hex(0xf0a46a),
    }),
    // Ocean, matched: every accent shares one lightness and saturation (OKLCH L 0.74-0.84, C 0.11-0.14)
    // and only the hue changes per role; the backgrounds are one navy hue at different depths.
    ("ocean", Palette {
        bg: hex(0x0a1018), card: hex(0x111924), edge: hex(0x202938), track: hex(0x1a2330),
        text: hex(0xe6ecf3), weak: hex(0x939fb1),
        accent: hex(0x70adfb), accent_dark: hex(0x0e2440), mark: hex(0x3ed1bd), mark_dark: hex(0x042d28),
        used: hex(0x4780d2), saved: hex(0x68def4),
        schedule: hex(0xb199f4), schedule_dark: hex(0x271b42), warn: hex(0xefb062),
    }),
    ("emerald", Palette {
        bg: hex(0x111712), card: hex(0x19221b), edge: hex(0x26342a), track: hex(0x1f2b22),
        text: hex(0xe6efe8), weak: hex(0x91a596),
        accent: hex(0x45cf8a), accent_dark: hex(0x0d2a1b), mark: hex(0x3ec1ae), mark_dark: hex(0x0c2a26), used: hex(0x3fb57a), saved: hex(0xc8e66a),
        schedule: hex(0xf2b45a), schedule_dark: hex(0x3a2810), warn: hex(0xef8a6a),
    }),
    ("violet", Palette {
        bg: hex(0x14121c), card: hex(0x1d1a29), edge: hex(0x2c2840), track: hex(0x252135),
        text: hex(0xebe8f5), weak: hex(0x9c96b3),
        accent: hex(0x9d8cff), accent_dark: hex(0x221b45), mark: hex(0x3ec1ae), mark_dark: hex(0x0c2a26), used: hex(0x8c7bf0), saved: hex(0xe98ad8),
        schedule: hex(0x5fd0e0), schedule_dark: hex(0x0f2e33), warn: hex(0xf2b05e),
    }),
];

static PALETTE: std::sync::OnceLock<Palette> = std::sync::OnceLock::new();

fn pal() -> &'static Palette {
    PALETTE.get_or_init(|| SCHEMES[1].1)
}

/// `--preview <file> <scheme> <used>,<saved>` renders the drive bars with other colors.
static BAR_COLORS: std::sync::OnceLock<(Color32, Color32)> = std::sync::OnceLock::new();

fn bar_colors() -> (Color32, Color32) {
    *BAR_COLORS.get_or_init(|| (pal().used, pal().saved))
}

pub fn use_bar_colors(spec: &str) {
    let parse = |h: &str| u32::from_str_radix(h.trim().trim_start_matches('#'), 16).ok().map(hex);
    if let Some((u, s)) = spec.split_once(',')
        && let (Some(u), Some(s)) = (parse(u), parse(s))
    {
        let _ = BAR_COLORS.set((u, s));
    }
}
/// `--preview <file> <scheme>` renders with another scheme, to compare them.
pub fn use_scheme(name: &str) {
    if let Some((_, p)) = SCHEMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        let _ = PALETTE.set(*p);
    }
}

/// Screens here are 1920 wide; the preview fills that and is captured in scrolled slices.
const PREVIEW_ZOOM: f32 = 4.8;
/// The drives and controls column, and the progress column next to it during and after a pass.
const LEFT_WIDTH: f32 = 470.0;
const RIGHT_WIDTH: f32 = 470.0;
const COLUMN_GAP: f32 = 16.0;
/// The margin around the content, on each side.
const MARGIN: f32 = 18.0;

/// How many files in work the progress card shows at once; more scroll.
const WORKING_LINES: usize = 6;

/// A preview that hasn't finished by then closes anyway.
const PREVIEW_TIME_LIMIT: f64 = 20.0;

/// `--preview <file.bmp>`: draws the window with sample data, saves it and closes.
pub struct Preview {
    pub out: std::path::PathBuf,
}

pub fn run(preview: Option<Preview>) {
    let scale = if preview.is_some() { PREVIEW_ZOOM } else { 1.0 };
    let size = if preview.is_some() { [1920.0, 1080.0] } else { [600.0, 740.0] };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Compactinator")
            .with_inner_size(size)
            .with_min_inner_size([460.0, 200.0]),
        ..Default::default()
    };
    let r = eframe::run_native(
        "Compactinator",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            if preview.is_some() {
                cc.egui_ctx.set_zoom_factor(scale);
                // The fade at a scroll area's edges would show as seams between the slices.
                cc.egui_ctx.all_styles_mut(|s| s.spacing.scroll.fade.strength = 0.0);
            }
            Ok(Box::new(App::new(preview)))
        }),
    );
    if let Err(e) = r {
        error_box(&format!("Compactinator couldn't open its window: {e}"));
    }
}

#[cfg(not(windows))]
fn error_box(text: &str) {
    eprintln!("{text}");
}

#[cfg(windows)]
fn error_box(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
    let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(None, windows::core::PCWSTR(t.as_ptr()), windows::core::w!("Compactinator"), MB_ICONERROR);
    }
}

/// Segoe UI from Windows when it's there, with the built-in font as the fallback.
fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    #[cfg(windows)]
    let files = {
        let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into()).join("Fonts");
        [("segoe", dir.join("segoeui.ttf")), ("segoe-bold", dir.join("seguisb.ttf"))]
    };
    // The system font, SF Pro; its default instance is the regular weight.
    #[cfg(not(windows))]
    let files = [("segoe", "/System/Library/Fonts/SFNS.ttf".into()), ("segoe-bold", std::path::PathBuf::from("/System/Library/Fonts/SFNS.ttf"))];
    for (name, file) in files {
        if let Ok(bytes) = std::fs::read(file) {
            fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
        }
    }
    if fonts.font_data.contains_key("segoe") {
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let bold = if fonts.font_data.contains_key("segoe-bold") { "segoe-bold" } else { "segoe" };
    if fonts.font_data.contains_key(bold) {
        fonts.families.insert(egui::FontFamily::Name("bold".into()), vec![bold.into()]);
    }
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.panel_fill = pal().bg;
    v.window_fill = pal().bg;
    v.override_text_color = Some(pal().text);
    v.selection.bg_fill = pal().accent;
    v.hyperlink_color = pal().accent;
    v.widgets.inactive.weak_bg_fill = pal().edge;
    // Text fields: card-colored, with the same quiet border as the cards.
    v.extreme_bg_color = pal().card;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, pal().edge);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, pal().weak);
    v.selection.stroke = Stroke::new(1.0, pal().mark);
    v.text_cursor.stroke = Stroke::new(1.5, pal().mark);
    v.widgets.hovered.weak_bg_fill = pal().track;
    ctx.all_styles_mut(|s| {
        s.visuals = v.clone();
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.text_styles.insert(egui::TextStyle::Body, FontId::proportional(15.0));
        s.text_styles.insert(egui::TextStyle::Button, FontId::proportional(15.0));
        s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(12.5));
    });
}

fn bold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("bold".into()))
}

/// Where the update check stands.
#[derive(Default)]
enum Updates {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Failed,
    Available(crate::update::Release),
    Updating,
    InstallFailed(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tick {
    Off,
    Some,
    On,
}

struct App {
    drives: Vec<Drive>,
    config: Config,
    picks: HashSet<String>,
    /// The scheduled task exists.
    scheduled: bool,
    progress: Option<Arc<Progress>>,
    last_run: Option<LastRun>,
    message: Option<String>,
    show_errors: bool,
    /// Per pass root: how much its compressed files take and saved.
    stats: std::collections::HashMap<String, RootStats>,
    preview: Option<Preview>,
    capture: Capture,
    /// The height last asked of the window, so it isn't asked again every frame.
    fitted: Option<Vec2>,
    /// Background checks of how compressed each drive already is.
    surveys: std::collections::HashMap<String, Arc<crate::survey::Survey>>,
    surveys_running: bool,
    /// The finished pass's results have been picked up.
    pass_handled: bool,
    /// When free space was last read, in egui seconds.
    space_read_at: f64,
    /// The skipped file types as typed in the window.
    types_text: String,
    /// Stop was pressed twice: the window no longer waits for the pass to finish its last files.
    let_go: bool,
    updates: Arc<Mutex<Updates>>,
}

/// Preview only: the scroll positions still to capture and the slices taken so far.
#[derive(Default)]
struct Capture {
    plan: Vec<Vec2>,
    offset: Vec2,
    frames: u32,
    tiles: Arc<Mutex<Vec<(Vec2, Arc<egui::ColorImage>)>>>,
    requested: Option<usize>,
    done: bool,
}

impl App {
    fn new(preview: Option<Preview>) -> Self {
        if preview.is_some() {
            return Self::sample(preview);
        }
        let scheduled = schedule::is_installed();
        if scheduled {
            // Keep the task's copy current when a newer download is opened.
            let _ = schedule::copy_exe();
        }
        let config = Config::load();
        let drives = scope::drives();
        let picks = carry_over(&config.picks, &drives);
        let types_text = config.skipped_types().join(" ");
        crate::update::clean_up();
        let check_at_start = config.check_updates.unwrap_or(true);
        let surveys = drives.iter().map(|d| (d.id.clone(), crate::survey::start(d.root.clone(), d.stats_key()))).collect();
        App {
            drives,
            picks,
            config,
            scheduled,
            progress: None,
            last_run: LastRun::load(),
            message: None,
            show_errors: false,
            stats: crate::store::load_stats(),
            preview: None,
            capture: Capture::default(),
            fitted: None,
            surveys,
            surveys_running: true,
            pass_handled: false,
            space_read_at: 0.0,
            types_text,
            updates: Arc::default(),
            let_go: false,
        }
        .checking_updates(check_at_start)
    }

    /// Starts an update check in the background when asked.
    fn checking_updates(self, yes: bool) -> Self {
        if yes {
            self.check_updates();
        }
        self
    }

    fn check_updates(&self) {
        let updates = self.updates.clone();
        *updates.lock().unwrap() = Updates::Checking;
        std::thread::spawn(move || {
            let result = crate::update::check();
            *updates.lock().unwrap() = match result {
                Ok(Some(r)) => Updates::Available(r),
                Ok(None) => Updates::UpToDate,
                Err(_) => Updates::Failed,
            };
        });
    }

    fn install_update(&self) {
        let updates = self.updates.clone();
        let mut state = updates.lock().unwrap();
        let Updates::Available(release) = std::mem::replace(&mut *state, Updates::Updating) else { return };
        drop(state);
        std::thread::spawn(move || {
            // Only returns when it failed: on success the new version starts and this one ends.
            if let Err(e) = crate::update::install(&release) {
                *updates.lock().unwrap() = Updates::InstallFailed(e);
            }
        });
    }

    /// The update controls: a checkbox for checking at start, a button to check now, and the result.
    fn updates_row(&mut self, ui: &mut egui::Ui, running: bool) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            let on = self.config.check_updates.unwrap_or(true);
            if check(ui, if on { Tick::On } else { Tick::Off }, true).clicked() {
                self.config.check_updates = Some(!on);
                changed = true;
            }
            ui.label(RichText::new("Check for updates at start").color(pal().weak).small());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let state = std::mem::take(&mut *self.updates.lock().unwrap());
                let mut put_back = Some(state);
                match put_back.as_ref().unwrap() {
                    Updates::Available(r) => {
                        let label = format!("Update to {}", r.version);
                        if segment(ui, &label, true, true).clicked() && !running {
                            *self.updates.lock().unwrap() = put_back.take().unwrap();
                            self.install_update();
                        }
                    }
                    Updates::Checking => {
                        ui.label(RichText::new("Checking for updates\u{2026}").color(pal().weak).small());
                    }
                    Updates::Updating => {
                        ui.label(RichText::new("Updating\u{2026}").color(pal().weak).small());
                    }
                    other => {
                        if segment(ui, "Check for updates", false, true).clicked() {
                            put_back = None;
                            self.check_updates();
                        } else {
                            let note = match other {
                                Updates::UpToDate => Some(("Up to date".to_string(), pal().weak)),
                                Updates::Failed => Some(("Couldn't check for updates".to_string(), pal().warn)),
                                Updates::InstallFailed(e) => Some((e.clone(), pal().warn)),
                                _ => None,
                            };
                            if let Some((text, color)) = note {
                                ui.label(RichText::new(text).color(color).small());
                            }
                        }
                    }
                }
                if let Some(state) = put_back {
                    let mut cur = self.updates.lock().unwrap();
                    if matches!(*cur, Updates::Idle) {
                        *cur = state;
                    }
                }
            });
        });
        if matches!(*self.updates.lock().unwrap(), Updates::Checking | Updates::Updating) {
            ui.ctx().request_repaint_after(Duration::from_millis(300));
        }
        changed
    }

    /// Made-up drives and a finished pass, for the design previews.
    fn sample(preview: Option<Preview>) -> Self {
        let gb = 1u64 << 30;
        let drives = vec![
            sample_drive('C', "", 930 * gb, 226 * gb, Vec::new()),
            sample_drive('D', "Data", 3726 * gb, 480 * gb, Vec::new()),
            sample_drive('E', "Games", 1863 * gb, 403 * gb, Vec::new()),
        ];
        let picks: HashSet<String> =
            ["C:\\", "D:\\"].map(String::from).into();
        let p = Progress::default();
        p.checked.store(184_233, Relaxed);
        p.compressed.store(61_870, Relaxed);
        p.saved.store(48 * gb + (300 << 20), Relaxed);
        p.error_count.store(12, Relaxed);
        p.done.store(true, Relaxed);
        *p.working.lock().unwrap() = vec![
            Some(("D:\\Emulators\\Playstation 5\\games\\Grand Theft Auto VI\\sce_module\\libc.prx".into(), 2 << 20)),
            Some(("D:\\AI\\vits\\checkpoint_best_legacy_500.pt".into(), 520 << 20)),
            None,
        ];
        App {
            drives,
            config: Config { frequency: Frequency::Weekly, ..Default::default() },
            picks,
            scheduled: true,
            progress: Some(Arc::new(p)),
            last_run: Some(LastRun { ended: "2026-11-22 03:41".into(), saved: 3 * gb, finished: true, ..Default::default() }),
            message: None,
            show_errors: false,
            stats: [
                ("c:\\program files", 120 * gb, 31 * gb),
                ("c:\\program files (x86)", 64 * gb, 15 * gb),
                ("d:\\", 1900 * gb, 410 * gb),
            ]
            .map(|(r, on_disk, saved)| (r.to_string(), RootStats { on_disk, saved }))
            .into(),
            preview,
            capture: Capture::default(),
            fitted: None,
            surveys: Default::default(),
            surveys_running: false,
            pass_handled: false,
            space_read_at: 0.0,
            types_text: crate::pass::VIDEO_EXTENSIONS.join(" "),
            updates: Arc::default(),
            let_go: false,
        }
    }

    /// What compression saves on a drive, and whether that's still being checked. Shows the last
    /// finished check, or the running total when there's none yet.
    fn drive_saved(&self, d: &Drive) -> (u64, bool) {
        let cached = self.stats.get(&d.stats_key()).map(|s| s.saved);
        if self.preview.is_some() {
            let prefix = d.id.to_lowercase();
            return (self.stats.iter().filter(|(r, _)| r.starts_with(&prefix)).map(|(_, s)| s.saved).sum(), false);
        }
        let (base, checking) = match self.surveys.get(&d.id) {
            // With numbers from before, the check refreshes them quietly; "Checking" only shows for a
            // drive there are no numbers for yet.
            Some(s) if s.running.load(Relaxed) => (cached.unwrap_or_else(|| s.saved.load(Relaxed)), cached.is_none()),
            _ => (cached.unwrap_or(0), false),
        };
        (base + self.live_saved(d), checking)
    }

    /// What the running pass has saved on a drive so far. A folder belongs to the drive with the
    /// longest root it's under: on a Mac `/Volumes/X` rather than `/`.
    fn live_saved(&self, d: &Drive) -> u64 {
        let Some(p) = self.progress.as_ref().filter(|p| !p.done.load(Relaxed)) else { return 0 };
        let by_root = p.saved_by_root.lock().unwrap();
        by_root
            .iter()
            .filter(|(root, _)| {
                self.drives.iter().filter(|o| root.starts_with(&o.stats_key())).max_by_key(|o| o.stats_key().len()).is_some_and(|o| o.id == d.id)
            })
            .map(|(_, saved)| *saved)
            .sum()
    }

    /// During a pass, free space is read again every few seconds so the bars follow along.
    fn refresh_space(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        if now - self.space_read_at < 3.0 {
            return;
        }
        self.space_read_at = now;
        for fresh in scope::drives() {
            if let Some(d) = self.drives.iter_mut().find(|d| d.id == fresh.id) {
                d.size = fresh.size;
                d.free = fresh.free;
            }
        }
    }

    /// A pass is on, and the window hasn't let go of it (a second press on Stop).
    fn running(&self) -> bool {
        !self.let_go && self.progress.as_ref().is_some_and(|p| !p.done.load(Relaxed))
    }

    /// The pass the window let go of is still finishing its last files.
    fn finishing(&self) -> bool {
        self.let_go && self.progress.as_ref().is_some_and(|p| !p.done.load(Relaxed))
    }

    fn row_ids(d: &Drive) -> Vec<String> {
        d.row_ids()
    }

    fn tick_of(&self, ids: &[String]) -> Tick {
        let n = ids.iter().filter(|i| self.picks.contains(*i)).count();
        if n == 0 { Tick::Off } else if n == ids.len() { Tick::On } else { Tick::Some }
    }

    fn set_picks(&mut self, ids: &[String], on: bool) {
        for i in ids {
            if on { self.picks.insert(i.clone()); } else { self.picks.remove(i); }
        }
    }

    fn start(&mut self) {
        if PassLock::try_take().is_none() {
            self.message = Some(if self.finishing() {
                "The last pass is still finishing.".into()
            } else {
                "A scheduled pass is running right now.".into()
            });
            return;
        }
        let ids: Vec<String> = self.picks.iter().cloned().collect();
        let progress = Arc::new(Progress::default());
        self.progress = Some(progress.clone());
        self.pass_handled = false;
        self.let_go = false;
        self.message = None;
        self.show_errors = false;
        crate::platform::start_pass(ids, &self.drives, progress);
    }

    /// Saves the picks, which the scheduled pass also uses, and adds, replaces or removes the
    /// task to match. Takes effect at once: the task reads the picks each time it runs.
    fn save(&mut self, task_changed: bool) {
        if self.preview.is_some() {
            return;
        }
        self.config.picks = self.picks.iter().cloned().collect();
        self.config.weekly = if self.scheduled { self.config.picks.clone() } else { Vec::new() };
        if let Err(e) = self.config.save() {
            self.message = Some(format!("Couldn't save the settings: {e}"));
        }
        if task_changed {
            let r = if self.scheduled { schedule::install() } else { schedule::remove() };
            if let Err(e) = r {
                self.message = Some(e);
                self.scheduled = schedule::is_installed();
            }
        }
    }

    fn drive_card(&mut self, ui: &mut egui::Ui, d: &Drive) -> bool {
        let mut changed = false;
        let running = self.running();
        let ids = Self::row_ids(d);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let tick = self.tick_of(&ids);
                if check(ui, tick, !running).clicked() {
                    self.set_picks(&ids, tick != Tick::On);
                    changed = true;
                }
                badge(ui, &d.badge);
                let name = if d.system { "System".to_string() } else if d.label.is_empty() { "Local disk".into() } else { d.label.clone() };
                ui.label(RichText::new(name).font(bold(16.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{} free of {}", format_size(d.free), format_size(d.size))).color(pal().weak));
                });
            });
            let (saved, checking) = self.drive_saved(d);
            let total = d.size.max(1) as f32;
            usage_bar(ui, d.size.saturating_sub(d.free) as f32 / total, saved as f32 / total);
            if saved > 0 || checking {
                ui.horizontal(|ui| {
                    if saved > 0 {
                        ui.label(RichText::new(format!("{} saved", format_size(saved))).color(bar_colors().1).small());
                    }
                    if checking {
                        ui.label(RichText::new("Checking\u{2026}").color(pal().weak).small());
                    }
                });
            }
            if d.system {
                ui.add_space(4.0);
                for (f, id) in d.folders.iter().zip(&ids) {
                    ui.horizontal(|ui| {
                        ui.add_space(28.0);
                        let tick = if self.picks.contains(id) { Tick::On } else { Tick::Off };
                        if check(ui, tick, !running).clicked() {
                            self.set_picks(std::slice::from_ref(id), tick != Tick::On);
                            changed = true;
                        }
                        ui.label(&f.label);
                    });
                }
            }
        });
        changed
    }

    fn progress_card(&mut self, ui: &mut egui::Ui, p: &Progress, running: bool) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                stat(ui, &group(p.checked.load(Relaxed)), "checked", pal().text);
                ui.add_space(18.0);
                stat(ui, &group(p.compressed.load(Relaxed)), "compressed", pal().text);
                ui.add_space(18.0);
                stat(ui, &format_size(p.saved.load(Relaxed)), "saved", pal().saved);
            });
            if running {
                ui.add_space(4.0);
                activity_bar(ui);
                ui.add_space(2.0);
                // One line per file in work, in a list of fixed height, so the window doesn't jump
                // as files come and go; it scrolls when more are in work than fit.
                let working: Vec<(String, u64)> = p.working.lock().unwrap().iter().flatten().cloned().collect();
                let line = ui.text_style_height(&egui::TextStyle::Small) + ui.spacing().item_spacing.y;
                let height = line * WORKING_LINES as f32;
                egui::ScrollArea::vertical().id_salt("working").max_height(height).min_scrolled_height(height).show(ui, |ui| {
                    ui.set_min_height(height);
                    for (path, size) in working {
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new(format_size(size)).color(pal().weak).small());
                                ui.add(egui::Label::new(RichText::new(path).color(pal().weak).small()).truncate());
                            });
                        });
                    }
                });
            }
            let errors = p.error_count.load(Relaxed);
            if errors > 0 {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let noun = if errors == 1 { "file" } else { "files" };
                    ui.label(RichText::new(format!("{} {noun} couldn't be opened", group(errors))).color(pal().warn));
                    if ui.link(if self.show_errors { "Hide" } else { "Show" }).clicked() {
                        self.show_errors = !self.show_errors;
                    }
                });
                if self.show_errors {
                    egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                        for e in p.errors.lock().unwrap().iter() {
                            ui.label(RichText::new(e).color(pal().weak).small());
                        }
                    });
                }
            }
        });
    }

    /// The drives and controls on the left; once a pass has started, its progress in a column on
    /// the right, so the left side keeps its place and size.
    fn content(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(LEFT_WIDTH);
                self.left_column(ui);
            });
            if self.progress.is_some() {
                ui.add_space(COLUMN_GAP);
                // At least its own width, and whatever more the window gets when it's made wider, so
                // long file names fit.
                let width = ui.available_width().max(RIGHT_WIDTH);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    self.progress_column(ui);
                });
            }
        });
    }

    fn progress_column(&mut self, ui: &mut egui::Ui) {
        let running = self.running();
        if let Some(p) = self.progress.clone() {
            self.progress_card(ui, &p, running);
            if running {
                // Every frame, so the moving stripe stays smooth; the numbers update with it.
                ui.ctx().request_repaint();
                if self.preview.is_none() {
                    self.refresh_space(ui.ctx());
                }
            } else if self.finishing() {
                // Let go of with Stop now: look once a second whether its last files are done.
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            } else if p.done.load(Relaxed) && self.preview.is_none() && !self.pass_handled {
                // Once per pass: pick up its results and recheck the drives it went through.
                self.pass_handled = true;
                self.last_run = LastRun::load();
                self.stats = crate::store::load_stats();
                // A pass that went through a whole drive measured exactly what it saves there. Check
                // again only drives it covered in part: a stopped pass, folders only, or the
                // Windows drive, whose own parts a pass leaves out.
                let finished = !p.cancel.load(Relaxed);
                for d in &self.drives {
                    let whole = finished && !d.system && d.folders.is_empty();
                    if self.tick_of(&Self::row_ids(d)) != Tick::Off && !whole {
                        self.surveys.insert(d.id.clone(), crate::survey::start(d.root.clone(), d.stats_key()));
                    }
                }
            }
        }
    }

    fn left_column(&mut self, ui: &mut egui::Ui) {
        let running = self.running();

        let mut changed = false;
        let mut task_changed = false;
        for d in self.drives.clone() {
            changed |= self.drive_card(ui, &d);
            ui.add_space(8.0);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if running {
                // After Stop, each worker still finishes the file it's on, which can take a while
                // for a big file. A second press lets go: the window is free again and those last
                // files finish in the background.
                let stopping = self.progress.as_ref().is_some_and(|p| p.cancel.load(Relaxed));
                let label = if stopping { "Stop now" } else { "Stop" };
                if big_button(ui, label, pal().warn, true).clicked() {
                    if stopping {
                        self.let_go = true;
                    } else if let Some(p) = &self.progress {
                        p.cancel.store(true, Relaxed);
                    }
                }
                if stopping {
                    ui.label(RichText::new("Finishing the files in progress").color(pal().weak).small());
                }
            } else if big_button(ui, "Compactinate", pal().mark, !self.picks.is_empty()).clicked() {
                self.start();
            }
        });

        // Off, or how often the scheduled pass may run: a line of its own under the button.
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Auto-compress").color(pal().schedule));
            ui.add_space(4.0);
            let current = self.scheduled.then_some(self.config.frequency);
            let mut pick = current;
            for (label, value) in [
                ("Off", None),
                ("Daily", Some(Frequency::Daily)),
                ("Weekly", Some(Frequency::Weekly)),
                ("Monthly", Some(Frequency::Monthly)),
            ] {
                if segment(ui, label, current == value, value.is_some()).clicked() {
                    pick = value;
                }
            }
            if pick != current {
                if let Some(f) = pick {
                    self.config.frequency = f;
                }
                task_changed = pick.is_some() != self.scheduled;
                self.scheduled = pick.is_some();
                changed = true;
            }
        });

        ui.add_space(6.0);
        if self.scheduled {
            ui.label(RichText::new(if cfg!(windows) { "Runs when the PC is idle" } else { "Runs when the Mac is idle" }).color(pal().schedule).small());
        }
        ui.add_space(10.0);
        ui.label(RichText::new("Skipped file types").color(pal().weak).small());
        let edit = ui.add(egui::TextEdit::singleline(&mut self.types_text).desired_width(f32::INFINITY).font(egui::TextStyle::Small));
        if edit.lost_focus() {
            let types = crate::store::parse_types(&self.types_text);
            self.types_text = types.join(" ");
            if Some(&types) != self.config.skipped_types.as_ref() && types != self.config.skipped_types() {
                self.config.skipped_types = Some(types);
                changed = true;
            }
        }
        ui.add_space(6.0);
        let last = match &self.last_run {
            _ if running => "Compactinating\u{2026}".to_string(),
            Some(r) => format!("Last compactinated {}, {} saved", r.ended, format_size(r.saved)),
            None => "Not compactinated yet".into(),
        };
        ui.label(RichText::new(last).color(pal().weak).small());

        let any_checking = self.surveys.values().any(|s| s.running.load(Relaxed));
        if any_checking {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        if self.surveys_running && !any_checking {
            self.stats = crate::store::load_stats();
        }
        self.surveys_running = any_checking;

        if let Some(m) = &self.message {
            ui.add_space(6.0);
            ui.colored_label(pal().warn, m);
        }
        ui.add_space(12.0);
        changed |= self.updates_row(ui, running);
        if changed {
            self.save(task_changed);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let mut scroll = egui::ScrollArea::vertical();
        if self.preview.is_some() {
            scroll = egui::ScrollArea::both()
                .scroll_offset(self.capture.offset)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
        }
        let out = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal().bg))
            .show(ui, |ui| {
                scroll.show(ui, |ui| {
                    egui::Frame::new().inner_margin(Margin::same(18)).show(ui, |ui| {
                        self.content(ui)
                    });
                })
            })
            .inner;
        if self.preview.is_some() {
            self.capture(ui.ctx(), out.state.clamped_offset(), out.inner_rect.size(), out.content_size);
        } else {
            self.fit_height(ui.ctx(), out.content_size.y);
        }
    }
}

impl App {
    /// Sizes the window to its content, so there's no empty space below it. Runs every frame, so
    /// the window grows when the progress card appears.
    /// Sizes the window to its content: as tall as it needs, and wide enough for the progress
    /// column once a pass has started.
    fn fit_height(&mut self, ctx: &egui::Context, content: f32) {
        let Some(inner) = ctx.input(|i| i.viewport().inner_rect) else { return };
        let monitor = ctx.input(|i| i.viewport().monitor_size).unwrap_or(vec2(f32::MAX, f32::MAX));
        let want_h = content.min(monitor.y - 80.0).round();
        let mut want_w = LEFT_WIDTH + 2.0 * MARGIN;
        if self.progress.is_some() {
            want_w += COLUMN_GAP + RIGHT_WIDTH;
        }
        // Never narrower than needed, but a window made wider stays as wide as it was made.
        let want = vec2(want_w.min(monitor.x).max(inner.width()).round(), want_h);
        if ((inner.height() - want.y).abs() > 1.0 || (inner.width() - want.x).abs() > 1.0) && self.fitted != Some(want) {
            self.fitted = Some(want);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want));
        }
    }

    /// Preview only: screenshots the window at each scroll position, then stitches the slices.
    /// A screenshot shows a later frame, so the position only moves once the shot has arrived,
    /// and each slice is placed where the scroll area actually was.
    fn capture(&mut self, ctx: &egui::Context, actual: Vec2, view: Vec2, content: Vec2) {
        ctx.request_repaint();
        if ctx.input(|i| i.time) > PREVIEW_TIME_LIMIT {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let c = &mut self.capture;
        if c.done {
            return;
        }
        if c.plan.is_empty() && c.tiles.lock().unwrap().is_empty() && c.requested.is_none() {
            let steps = |view: f32, content: f32| -> Vec<f32> {
                let mut v = vec![0.0f32];
                while v.last().unwrap() + view < content - 0.5 {
                    let next = (v.last().unwrap() + view).min(content - view);
                    v.push(next);
                }
                v
            };
            for y in steps(view.y, content.y) {
                for x in steps(view.x, content.x) {
                    c.plan.push(vec2(x, y));
                }
            }
            c.plan.reverse();
            c.offset = c.plan.pop().unwrap();
            c.frames = 0;
            return;
        }
        let taken = c.tiles.lock().unwrap().len();
        if let Some(before) = c.requested {
            if taken == before {
                return;
            }
            c.requested = None;
            match c.plan.pop() {
                Some(next) => {
                    c.offset = next;
                    c.frames = 0;
                }
                None => {
                    c.done = true;
                    let out = self.preview.as_ref().unwrap().out.clone();
                    let _ = write_bmp(&out, &stitch(&c.tiles.lock().unwrap(), view, content, ctx.pixels_per_point()));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            return;
        }
        c.frames += 1;
        if c.frames < 5 {
            return;
        }
        let tiles = c.tiles.clone();
        c.requested = Some(taken);
        ctx.request_screenshot(move |img| tiles.lock().unwrap().push((actual, img)));
    }
}

/// Joins scrolled slices of the window into one large image.
fn stitch(tiles: &[(Vec2, Arc<egui::ColorImage>)], view: Vec2, content: Vec2, ppp: f32) -> egui::ColorImage {
    let (w, h) = ((content.x * ppp).round() as usize, (content.y * ppp).round() as usize);
    let (vw, vh) = ((view.x * ppp).round() as usize, (view.y * ppp).round() as usize);
    let mut out = egui::ColorImage::filled([w, h], pal().bg);
    for (offset, img) in tiles {
        let (x0, y0) = ((offset.x * ppp).round() as usize, (offset.y * ppp).round() as usize);
        for y in 0..vh.min(img.size[1]) {
            for x in 0..vw.min(img.size[0]) {
                let (tx, ty) = (x0 + x, y0 + y);
                if tx < w && ty < h {
                    out.pixels[ty * w + tx] = img.pixels[y * img.size[0] + x];
                }
            }
        }
    }
    out
}

/// Saved picks as rows of today's drives: an older folder pick on a drive that is now one row
/// becomes that drive's row.
fn carry_over(picks: &[String], drives: &[Drive]) -> HashSet<String> {
    let rows = scope::rows(drives);
    picks.iter().map(|p| rows.iter().find(|r| scope::picks_row(p, r)).map_or_else(|| p.clone(), |r| r.id.clone())).collect()
}

fn sample_drive(letter: char, label: &str, size: u64, free: u64, folders: Vec<scope::Folder>) -> Drive {
    Drive {
        id: format!("{letter}:"),
        badge: format!("{letter}:"),
        label: label.into(),
        root: format!("{letter}:\\").into(),
        size,
        free,
        system: letter == 'C',
        folders,
    }
}

/// One button of the Off / Daily / Weekly / Monthly choice. Off shows neutral when picked.
fn segment(ui: &mut egui::Ui, label: &str, selected: bool, active: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(label.into(), FontId::proportional(13.0), Color32::WHITE);
    let (full, resp) = ui.allocate_exact_size(vec2(galley.size().x + 18.0, 26.0), Sense::click());
    let rect = pressed_rect(ui, &resp, full);
    let color = if active { pal().schedule } else { pal().weak };
    let (fill, text) = if selected {
        (if active { color } else { pal().track }, if active { pal().schedule_dark } else { pal().text })
    } else {
        (pal().card, if resp.hovered() { pal().text } else { pal().weak })
    };
    let edge = if selected || resp.hovered() { color } else { pal().edge };
    ui.painter().rect(rect, 7.0, fill, Stroke::new(1.0, edge), StrokeKind::Inside);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(13.0), text);
    resp
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(pal().card)
        .stroke(Stroke::new(1.0, pal().edge))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A checkbox in the accent color, with a dash when only some folders are ticked.
fn check(ui: &mut egui::Ui, tick: Tick, enabled: bool) -> egui::Response {
    // As tall as a drive letter badge, so a row's checkbox, letter and name share one center line.
    let (rect, resp) = ui.allocate_exact_size(vec2(20.0, 24.0), if enabled { Sense::click() } else { Sense::hover() });
    let r = egui::Rect::from_center_size(rect.center(), Vec2::splat(18.0 * press_scale(ui, &resp)));
    let p = ui.painter();
    let hover = resp.hovered() && enabled;
    if tick == Tick::Off {
        p.rect(r, 5.0, pal().card, Stroke::new(1.5, if hover { pal().mark } else { pal().weak }), StrokeKind::Inside);
    } else {
        let fill = if enabled { pal().mark } else { pal().mark.gamma_multiply(0.5) };
        p.rect_filled(r, 5.0, fill);
        let c = r.center();
        let s = Stroke::new(2.2, pal().mark_dark);
        if tick == Tick::On {
            p.line_segment([pos2(c.x - 5.0, c.y + 0.5), pos2(c.x - 1.5, c.y + 4.0)], s);
            p.line_segment([pos2(c.x - 1.5, c.y + 4.0), pos2(c.x + 5.0, c.y - 3.5)], s);
        } else {
            p.line_segment([pos2(c.x - 5.0, c.y), pos2(c.x + 5.0, c.y)], s);
        }
    }
    resp
}


fn badge(ui: &mut egui::Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(34.0, 24.0), Sense::hover());
    ui.painter().rect_filled(rect, 6.0, pal().mark_dark);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, bold(15.0), pal().mark);
}

/// Used space, then the space compressing freed, on the empty track.
fn usage_bar(ui: &mut egui::Ui, used: f32, saved: f32) {
    ui.add_space(6.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 3.0, pal().track);
    let (used_color, saved_color) = bar_colors();
    let x = |f: f32| rect.left() + rect.width() * f.clamp(0.0, 1.0);
    let seg = |to: f32| egui::Rect::from_min_max(rect.left_top(), pos2(x(to), rect.bottom()));
    if saved > 0.0 {
        p.rect_filled(seg(used + saved), 3.0, saved_color);
    }
    p.rect_filled(seg(used), 3.0, used_color);
}

/// A moving stripe while a pass runs: there's no total to show a percentage of.
fn activity_bar(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
    ui.painter().rect_filled(rect, 2.0, pal().track);
    let t = (ui.input(|i| i.time) * 0.6).fract() as f32;
    let w = rect.width() * 0.25;
    let x0 = rect.left() + (rect.width() + w) * t - w;
    let seg = egui::Rect::from_min_max(pos2(x0.max(rect.left()), rect.top()), pos2((x0 + w).min(rect.right()), rect.bottom()));
    ui.painter().rect_filled(seg, 2.0, pal().accent);
}

fn stat(ui: &mut egui::Ui, value: &str, label: &str, color: Color32) {
    ui.vertical(|ui| {
        ui.label(RichText::new(value).font(bold(20.0)).color(color));
        ui.label(RichText::new(label).color(pal().weak).small());
    });
}

/// How far a control is shrunk while held down: 1 at rest, eased toward `PRESSED` on press.
const PRESSED: f32 = 0.93;

fn press_scale(ui: &egui::Ui, resp: &egui::Response) -> f32 {
    let t = ui.ctx().animate_bool_with_time(resp.id.with("press"), resp.is_pointer_button_down_on(), 0.06);
    egui::lerp(1.0..=PRESSED, t)
}

fn pressed_rect(ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_center_size(rect.center(), rect.size() * press_scale(ui, resp))
}

fn big_button(ui: &mut egui::Ui, text: &str, color: Color32, enabled: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.into(), bold(15.0), Color32::WHITE);
    let size = vec2((galley.size().x + 40.0).max(150.0), 36.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let r = pressed_rect(ui, &resp, rect);
    let fill = if !enabled {
        pal().track
    } else if resp.hovered() {
        color.gamma_multiply(1.08)
    } else {
        color
    };
    let p = ui.painter();
    p.rect_filled(r, 8.0 * (r.height() / rect.height()), fill);
    let font = bold(15.0 * r.height() / rect.height());
    p.text(r.center(), egui::Align2::CENTER_CENTER, text, font, if enabled { pal().accent_dark } else { pal().weak });
    if enabled {
        resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A 24-bit bottom-up BMP, enough for the previews without an image crate.
fn write_bmp(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
    let (w, h) = (img.size[0], img.size[1]);
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend(b"BM");
    out.extend(((54 + row * h) as u32).to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(54u32.to_le_bytes());
    out.extend(40u32.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((h as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend([0u8; 24]);
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let c = img.pixels[y * w + x];
            out.extend([c.b(), c.g(), c.r()]);
        }
        out.resize(start + row, 0);
    }
    std::fs::write(path, out)
}
