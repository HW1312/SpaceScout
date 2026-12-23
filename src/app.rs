use crate::analysis::{Analysis, Category, Safety};
use crate::delete::{self, Left};
use crate::format as fmt;
use crate::power;
use crate::scan::{self, Method, Progress, ScanResult};
use crate::sys;
use crate::tree::{ERROR, HARDLINK, NONE, Tree};
use crate::treemap::{self, ColorMode, Kind};
use crate::update::{self, State as Update, Updater};
use crate::watch::{Batch, Watcher};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Layout, Rect, RichText, Sense, Stroke, Ui, vec2,
};
use egui_extras::{Column, TableBuilder};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const ROW_HEIGHT: f32 = 20.0;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Tree,
    Treemap,
    BigFiles,
    Types,
    Age,
    Cleanup,
}

/// A tree row is a node, or a summary of the children hidden by the size filter.
struct Row {
    id: u32,
    depth: u16,
    hidden: Option<(u64, u64)>,
}

const SIZE_FILTERS: [(u64, &str); 4] = [(0, "alles"), (1 << 20, "1 MB"), (10 << 20, "10 MB"), (100 << 20, "100 MB")];

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Size,
    Name,
    Files,
    Modified,
}

pub struct App {
    drives: Vec<sys::Drive>,
    drives_read: Instant,
    is_admin: bool,
    threads: usize,
    scanning: Option<Scanning>,
    view: Option<View>,
    updater: Updater,
    watcher: Option<Watcher>,
    /// Restored once the refresh is done.
    keep: Option<Keep>,
    ctx: egui::Context,
}

struct Scanning {
    root: PathBuf,
    progress: Arc<Progress>,
    rx: mpsc::Receiver<ScanResult>,
    started: Instant,
    expected: Option<u64>,
    /// Highest fraction shown so far, so the bar never moves backwards.
    shown: std::cell::Cell<f32>,
}

struct View {
    method: Method,
    tree: Tree,
    analysis: Analysis,
    elapsed: Duration,
    errors: u64,
    cancelled: bool,
    /// Used on the drive according to Windows, but not found by the scan.
    uncounted: u64,
    candidate_of: HashMap<u32, usize>,

    tab: Tab,
    selected: u32,
    expanded: Vec<bool>,
    rows: Vec<Row>,
    rows_dirty: bool,
    scroll_to_selected: bool,
    sort: SortBy,
    min_size: u64,

    tm_root: u32,
    tm_mode: ColorMode,
    tm_cache: Option<TreemapCache>,

    /// Node the open context menu belongs to.
    menu_node: Option<u32>,
    confirm_delete: Option<u32>,
    delete_job: Option<DeleteJob>,
    message: Option<String>,

    /// hiberfil.sys in this scan, if the system drive root was scanned.
    hiberfil_node: Option<u32>,
    power_mode: power::Mode,
    power_confirm: Option<power::Mode>,
    power_job: Option<mpsc::Receiver<Result<power::Mode, String>>>,
}

impl View {
    fn new(res: ScanResult, drive_used: Option<u64>) -> Self {
        let root_name = res.tree.get(Tree::ROOT).name.trim_end_matches('\\').to_string();
        let hiberfil_node = if root_name.eq_ignore_ascii_case(&power::system_drive()) {
            res.tree.children(Tree::ROOT).find(|&c| res.tree.get(c).name.eq_ignore_ascii_case("hiberfil.sys"))
        } else {
            None
        };
        let candidate_of = res.analysis.cleanup.iter().enumerate().map(|(i, c)| (c.node, i)).collect();
        let mut expanded = vec![false; res.tree.nodes.len()];
        expanded[Tree::ROOT as usize] = true;
        View {
            method: res.method,
            uncounted: drive_used.map_or(0, |used| used.saturating_sub(res.tree.get(Tree::ROOT).size)),
            tree: res.tree,
            analysis: res.analysis,
            elapsed: res.elapsed,
            errors: res.errors,
            cancelled: res.cancelled,
            candidate_of,
            tab: Tab::Tree,
            selected: Tree::ROOT,
            expanded,
            rows: Vec::new(),
            rows_dirty: true,
            scroll_to_selected: false,
            sort: SortBy::Size,
            min_size: 1 << 20,
            tm_root: Tree::ROOT,
            tm_mode: ColorMode::Type,
            tm_cache: None,
            menu_node: None,
            confirm_delete: None,
            delete_job: None,
            message: None,
            hiberfil_node,
            power_mode: power::current(),
            power_confirm: None,
            power_job: None,
        }
    }
}

impl View {
    /// Removes deleted nodes from every list and total.
    fn forget(&mut self, ids: &[u32]) {
        self.analysis.forget(&self.tree, ids);
        for &id in ids {
            self.tree.mark_deleted(id);
            let parent = self.tree.get(id).parent;
            if self.tree.is_within(self.selected, id) {
                self.selected = parent;
            }
            if self.tree.is_within(self.tm_root, id) {
                self.tm_root = parent;
            }
            if self.confirm_delete.is_some_and(|c| self.tree.is_within(c, id)) {
                self.confirm_delete = None;
            }
        }
        self.rows_dirty = true;
        self.tm_cache = None;
    }

    /// Finds the nodes below `id` that are not listed in `left`.
    fn gone(&self, id: u32, left: &Left, out: &mut Vec<u32>) {
        let Left::Contents(entries) = left else { return };
        let entries: HashMap<&str, &Left> = entries.iter().map(|(name, l)| (name.as_str(), l)).collect();
        for child in self.tree.children(id) {
            match entries.get(&*self.tree.get(child).name) {
                Some(l) => self.gone(child, l, out),
                None => out.push(child),
            }
        }
    }
}

/// Finds nodes by path. Remembers folder contents, as events often come from the same folder.
#[derive(Default)]
struct PathIndex(HashMap<u32, HashMap<String, u32>>);

impl PathIndex {
    fn find(&mut self, tree: &Tree, path: &Path) -> Option<u32> {
        path.components().try_fold(Tree::ROOT, |dir, part| {
            let names = self.0.entry(dir).or_insert_with(|| tree.children(dir).map(|c| (tree.get(c).name.to_lowercase(), c)).collect());
            names.get(&part.as_os_str().to_string_lossy().to_lowercase()).copied()
        })
    }
}

impl View {
    /// Takes over what was deleted or renamed outside of SpaceScout. Returns true if anything changed.
    fn apply_external(&mut self, batch: &Batch) -> bool {
        let mut gone = Vec::new();
        let mut renamed = false;
        for (old, new) in &batch.renamed {
            // Names change along the way, so nothing is remembered between renames.
            let Some(id) = PathIndex::default().find(&self.tree, old).filter(|&id| id != Tree::ROOT) else { continue };
            match PathIndex::default().find(&self.tree, new) {
                Some(other) if other != id => gone.push(id),
                _ => {
                    let name = new.file_name().unwrap_or_default().to_string_lossy();
                    self.tree.nodes[id as usize].name = name.into();
                    renamed = true;
                }
            }
        }
        let mut index = PathIndex::default();
        gone.extend(batch.gone.iter().filter_map(|p| index.find(&self.tree, p)).filter(|&id| id != Tree::ROOT));
        gone.sort_unstable();
        gone.dedup();
        // Parents always have smaller ids; drop everything already covered by one.
        let set: std::collections::HashSet<u32> = gone.iter().copied().collect();
        gone.retain(|&id| {
            let mut p = self.tree.get(id).parent;
            while p != NONE && !set.contains(&p) {
                p = self.tree.get(p).parent;
            }
            p == NONE
        });
        if renamed {
            self.rows_dirty = true;
            self.tm_cache = None;
        }
        if gone.is_empty() {
            return renamed;
        }
        let before = self.tree.get(Tree::ROOT).size;
        let first = self.tree.path(gone[0]);
        self.forget(&gone);
        let freed = before - self.tree.get(Tree::ROOT).size;
        // Programs constantly remove small temporary files; that is not worth a message.
        if freed >= 1 << 20 {
            let what = if gone.len() == 1 { first.display().to_string() } else { format!("{} Einträge", fmt::count(gone.len() as u64)) };
            self.message = Some(format!("✔ Liste aktualisiert: {what} wurde außerhalb von SpaceScout gelöscht ({})", fmt::size(freed)));
        }
        true
    }

    /// Everything the lists currently show, relative to the scanned folder.
    fn paths_to_check(&self) -> Vec<PathBuf> {
        let open = (0..self.expanded.len() as u32).filter(|&i| self.expanded[i as usize] && !self.tree.get(i).is_deleted());
        let shown = open.flat_map(|i| self.tree.children(i));
        let listed = self.analysis.cleanup.iter().map(|c| c.node).chain(self.analysis.top_files.iter().copied());
        let root = self.tree.path(Tree::ROOT);
        shown
            .chain(listed.filter(|&i| !self.tree.get(i).is_deleted()))
            .filter_map(|i| self.tree.path(i).strip_prefix(&root).ok().map(Path::to_path_buf))
            .collect()
    }
}

/// What the user was looking at, by path, because a new scan numbers all nodes differently.
struct Keep {
    tab: Tab,
    sort: SortBy,
    min_size: u64,
    tm_mode: ColorMode,
    tm_root: PathBuf,
    selected: PathBuf,
    expanded: Vec<PathBuf>,
}

impl View {
    fn relative(&self, id: u32) -> PathBuf {
        let path = self.tree.path(id);
        path.strip_prefix(self.tree.path(Tree::ROOT)).map(Path::to_path_buf).unwrap_or_default()
    }

    fn remember(&self) -> Keep {
        let expanded = (0..self.expanded.len() as u32).filter(|&i| self.expanded[i as usize] && !self.tree.get(i).is_deleted());
        Keep {
            tab: self.tab,
            sort: self.sort,
            min_size: self.min_size,
            tm_mode: self.tm_mode,
            tm_root: self.relative(self.tm_root),
            selected: self.relative(self.selected),
            expanded: expanded.map(|i| self.relative(i)).collect(),
        }
    }

    fn restore(&mut self, keep: Keep) {
        let mut index = PathIndex::default();
        (self.tab, self.sort, self.min_size, self.tm_mode) = (keep.tab, keep.sort, keep.min_size, keep.tm_mode);
        self.tm_root = index.find(&self.tree, &keep.tm_root).unwrap_or(Tree::ROOT);
        self.selected = index.find(&self.tree, &keep.selected).unwrap_or(Tree::ROOT);
        self.expanded[Tree::ROOT as usize] = false;
        for id in keep.expanded.iter().filter_map(|p| index.find(&self.tree, p)) {
            self.expanded[id as usize] = true;
        }
        self.rows_dirty = true;
    }
}

struct DeleteJob {
    id: u32,
    path: PathBuf,
    permanent: bool,
    rx: mpsc::Receiver<delete::Outcome>,
    progress: Arc<delete::Progress>,
    started: Instant,
    /// Size and file count of the node before deleting.
    total: (u64, u64),
    /// Part of `total` already taken off the tree, so that all numbers shrink live.
    shown: (u64, u64),
    eta: Eta,
}

impl DeleteJob {
    /// `None` while there is nothing to measure (recycle bin).
    fn fraction(&self) -> Option<f32> {
        (self.permanent && self.total.1 > 0).then(|| fmt::percent(self.shown.1, self.total.1))
    }
}

/// Remaining time from a smoothed speed, so one huge file or a pause does not make it jump.
#[derive(Default)]
struct Eta {
    last: (f32, f32),
    rate: Option<f32>,
}

impl Eta {
    fn update(&mut self, secs: f32, fraction: f32) {
        let dt = secs - self.last.0;
        if dt < 0.5 {
            return;
        }
        let rate = (fraction - self.last.1) / dt;
        self.rate = Some(self.rate.map_or(rate, |r| r + (rate - r) * (dt * 0.2).min(1.0)));
        self.last = (secs, fraction);
    }

    fn remaining(&self, fraction: f32) -> Option<f32> {
        self.rate.filter(|&r| r > 1e-6).map(|r| (1.0 - fraction) / r)
    }
}

struct TreemapCache {
    root: u32,
    rect: Rect,
    mode: ColorMode,
    cells: Vec<treemap::Cell>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = App {
            drives: sys::drives(),
            drives_read: Instant::now(),
            is_admin: sys::is_admin(),
            threads: scan::default_threads(),
            scanning: None,
            view: None,
            updater: Updater::start(cc.egui_ctx.clone()),
            watcher: None,
            keep: None,
            ctx: cc.egui_ctx.clone(),
        };
        if let Some(folder) = sys::start_folder() {
            app.start_scan(folder);
        }
        app
    }

    fn start_scan(&mut self, root: PathBuf) {
        if let Some(old) = self.view.take() {
            // Freeing millions of nodes takes a moment; don't stall the UI for it.
            std::thread::spawn(move || drop(old));
        }
        // Before the scan, so nothing that happens meanwhile is missed.
        self.keep = None;
        self.watcher = None;
        self.watcher = Watcher::start(&root, self.ctx.clone());
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let (p, r, threads) = (progress.clone(), root.clone(), self.threads);
        std::thread::spawn(move || {
            let _ = tx.send(scan::run(r, &p, threads));
        });
        self.scanning = Some(Scanning {
            expected: sys::drive_used(&root),
            root,
            progress,
            rx,
            started: Instant::now(),
            shown: Default::default(),
        });
    }

    fn poll_scan(&mut self) {
        let Some(s) = &self.scanning else { return };
        let Ok(res) = s.rx.try_recv() else { return };
        let drive_used = s.expected;
        self.scanning = None;
        self.drives = sys::drives();

        let mut view = View::new(res, drive_used);
        if let Some(keep) = self.keep.take() {
            view.restore(keep);
        }
        self.view = Some(view);
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let busy = self.scanning.is_some();
        let mut scan_root = None;
        let mut install = false;
        // Closing now would interrupt the job, so the button waits for it.
        let can_install = !busy && self.view.as_ref().is_none_or(|v| v.delete_job.is_none() && v.power_job.is_none());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("SpaceScout").strong().size(18.0));
            ui.separator();
            for d in &self.drives {
                ui.vertical(|ui| {
                    let text = format!("💽 {}  {} frei", &d.root[..2], fmt::size(d.free));
                    let btn = ui.add_enabled(!busy, egui::Button::new(text));
                    if btn
                        .on_hover_text(format!("{} von {} belegt – klicken zum Scannen", fmt::size(d.used()), fmt::size(d.total)))
                        .clicked()
                    {
                        scan_root = Some(PathBuf::from(&d.root));
                    }
                    let fill = fmt::percent(d.used(), d.total);
                    let color = if fill > 0.9 { Color32::from_rgb(220, 80, 70) } else { Color32::from_rgb(80, 145, 230) };
                    bar(ui, fill, ui.min_rect().width(), 4.0, color);
                });
            }
            if ui.add_enabled(!busy, egui::Button::new("📂 Ordner wählen…")).clicked() {
                scan_root = rfd::FileDialog::new().pick_folder();
            }
            ui.separator();
            ui.add_enabled_ui(!busy, |ui| {
                ui.label("Threads:");
                ui.add(egui::DragValue::new(&mut self.threads).range(1..=256).speed(0.2))
                    .on_hover_text(format!(
                        "Anzahl paralleler Scan-Threads. Standard: {} (2 × logische Prozessoren).",
                        scan::default_threads()
                    ));
                if self.threads != scan::default_threads() && ui.small_button("↺").on_hover_text("Auf Standard zurücksetzen").clicked() {
                    self.threads = scan::default_threads();
                }
            });
            if !self.is_admin {
                ui.separator();
                let btn = ui.button("🛡 Als Administrator neu starten").on_hover_text(
                    "Ohne Admin-Rechte fehlen Systemordner (z. B. andere Benutzer, System Volume Information).",
                );
                if btn.clicked() && sys::restart_as_admin() {
                    std::process::exit(0);
                }
            }
            ui.separator();
            install = update_label(ui, &self.updater.state(), can_install);
        });
        if install && self.updater.install(true) {
            std::process::exit(0);
        }
        if let Some(root) = scan_root {
            self.start_scan(root);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_scan();
        // Nothing to lose yet: switch to the new version right away. Otherwise the user decides,
        // or it is installed when the app closes.
        if self.scanning.is_none() && self.view.is_none() && self.updater.install(true) {
            std::process::exit(0);
        }
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(2.0);
        });

        if let Some(s) = &self.scanning {
            egui::CentralPanel::default().show(ctx, |ui| scanning_ui(ui, s));
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }

        let Some(view) = &mut self.view else {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("Wähle oben ein Laufwerk oder einen Ordner zum Scannen.").size(18.0));
                });
            });
            return;
        };

        if poll_power_job(ctx, view) {
            self.drives = sys::drives();
        }
        let was_deleting = view.delete_job.is_some();
        poll_delete_job(ctx, view);
        if was_deleting && (view.delete_job.is_none() || self.drives_read.elapsed() > Duration::from_secs(1)) {
            self.drives = sys::drives();
            self.drives_read = Instant::now();
        }
        // Our own deletes cause events too; they wait until the job has settled its numbers.
        if let Some(w) = self.watcher.as_ref().filter(|_| view.delete_job.is_none()) {
            let mut changed = false;
            while let Some(batch) = w.poll() {
                changed |= view.apply_external(&batch);
                if batch.overflow {
                    w.check(view.paths_to_check());
                }
            }
            if changed {
                self.drives = sys::drives();
                self.drives_read = Instant::now();
            }
        }
        let rescan = egui::TopBottomPanel::top("summary").show(ctx, |ui| summary_bar(ui, view)).inner;
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            if let Some(job) = &view.delete_job {
                delete_status(ui, job);
            } else {
                let msg = view.message.as_deref().unwrap_or("Klick = auswählen · Doppelklick = öffnen/hineinzoomen · Rechtsklick = Menü");
                ui.label(RichText::new(msg).small());
            }
        });
        egui::SidePanel::right("details")
            .default_width(330.0)
            .min_width(260.0)
            .show(ctx, |ui| details_panel(ui, view));
        egui::CentralPanel::default().show(ctx, |ui| match view.tab {
            Tab::Tree => tree_tab(ui, view),
            Tab::Treemap => treemap_tab(ui, view),
            Tab::BigFiles => big_files_tab(ui, view),
            Tab::Types => types_tab(ui, view),
            Tab::Age => age_tab(ui, view),
            Tab::Cleanup => cleanup_tab(ui, view),
        });
        delete_dialog(ctx, view);
        power_dialog(ctx, view, self.is_admin);
        if rescan {
            let root = PathBuf::from(&*view.tree.get(Tree::ROOT).name);
            let keep = view.remember();
            self.start_scan(root);
            self.keep = Some(keep);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.updater.install(false);
    }
}

/// Version and update state. Returns true if the user wants to install the update now.
fn update_label(ui: &mut Ui, state: &Update, can_install: bool) -> bool {
    let current = update::Version::current();
    let version = RichText::new(format!("v{current}")).weak();
    match state {
        Update::Ready(v) => {
            return ui
                .add_enabled(can_install, egui::Button::new(RichText::new(format!("⬆ Update auf v{v}")).color(Color32::from_rgb(90, 200, 110))))
                .on_hover_text("Startet SpaceScout neu. Sonst wird das Update beim Schließen installiert.")
                .on_disabled_hover_text("Möglich, sobald der laufende Vorgang fertig ist.")
                .clicked();
        }
        Update::Downloading(v) => {
            ui.spinner();
            ui.label(format!("Lade Update v{v}…"));
        }
        Update::Failed(e) => {
            ui.label(version);
            ui.colored_label(Color32::from_rgb(240, 140, 60), "⚠ Update fehlgeschlagen").on_hover_text(e);
        }
        Update::Checking => {
            ui.label(version).on_hover_text("Suche nach Updates…");
        }
        Update::UpToDate => match update::updated_to() {
            Some(v) if v == current => {
                ui.label(version);
                ui.colored_label(Color32::from_rgb(90, 200, 110), "✔ aktualisiert");
            }
            Some(v) if v > current => {
                ui.label(version);
                ui.colored_label(Color32::from_rgb(240, 140, 60), format!("⚠ Update auf v{v} nicht installiert"))
                    .on_hover_text(format!("Die Programmdatei konnte nicht ersetzt werden. Manuell laden: {}", update::REPO_URL));
            }
            _ => {
                ui.label(version).on_hover_text("Neueste Version");
            }
        },
        Update::Off => {
            ui.label(version).on_hover_text("Automatische Updates sind aus");
        }
    }
    false
}

// ---------------------------------------------------------------- helpers

fn bar(ui: &mut Ui, fraction: f32, width: f32, height: f32, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let mut fill = rect;
    fill.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    painter.rect_filled(fill, 2.0, color);
    resp
}

fn percent_cell(ui: &mut Ui, fraction: f32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT - 6.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let mut fill = rect;
    fill.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    painter.rect_filled(fill, 2.0, Color32::from_rgb(70, 120, 200));
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("{:.1} %", fraction * 100.0),
        FontId::proportional(11.0),
        ui.visuals().strong_text_color(),
    );
}

fn right_label(ui: &mut Ui, text: impl Into<egui::WidgetText>) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(text));
}

fn icon(tree: &Tree, id: u32) -> &'static str {
    let n = tree.get(id);
    if n.is_dir() { "📁" } else { "📄" }
}

fn reveal(v: &mut View, id: u32) {
    v.selected = id;
    let mut p = v.tree.get(id).parent;
    while p != NONE {
        v.expanded[p as usize] = true;
        p = v.tree.get(p).parent;
    }
    if v.tree.get(id).size < v.min_size {
        v.min_size = 0;
    }
    v.rows_dirty = true;
    v.scroll_to_selected = true;
    v.tab = Tab::Tree;
}

fn open_treemap(v: &mut View, id: u32) {
    let n = v.tree.get(id);
    v.tm_root = if n.is_dir() { id } else if n.parent != NONE { n.parent } else { Tree::ROOT };
    v.selected = id;
    v.tab = Tab::Treemap;
}

// ---------------------------------------------------------------- context menu

/// Menu entries that change the view; the others act right away.
#[derive(Clone, Copy)]
enum MenuAction {
    Toggle,
    Reveal,
    Treemap,
    Terminal,
    Delete,
}

/// The right-click menu shared by all tabs. The clicked node is remembered instead of being
/// taken from the widget below the menu: rows are rebuilt when a delete finishes, and an open
/// menu must not silently switch to whatever moved into that row.
struct NodeMenu {
    target: Option<u32>,
    /// Node that was right-clicked this frame.
    opened: Option<u32>,
    action: Option<(u32, MenuAction)>,
}

impl NodeMenu {
    fn new(v: &View) -> Self {
        NodeMenu { target: v.menu_node, opened: None, action: None }
    }

    /// Attaches the menu to `resp`, which currently shows node `id`.
    fn attach(&mut self, resp: &egui::Response, v: &View, id: u32) {
        if resp.secondary_clicked() {
            self.target = Some(id);
            self.opened = Some(id);
        }
        resp.context_menu(|ui| match self.target.filter(|&t| !v.tree.is_gone(t)) {
            Some(t) => {
                if let Some(a) = node_menu(ui, v, t) {
                    self.action = Some((t, a));
                    ui.close_menu();
                }
            }
            None => ui.close_menu(),
        });
    }

    fn apply(self, v: &mut View) {
        v.menu_node = self.target;
        if let Some(id) = self.opened {
            v.selected = id;
        }
        let Some((id, action)) = self.action else { return };
        match action {
            MenuAction::Toggle => {
                v.expanded[id as usize] = !v.expanded[id as usize];
                v.rows_dirty = true;
            }
            MenuAction::Reveal => reveal(v, id),
            MenuAction::Treemap => open_treemap(v, id),
            MenuAction::Terminal => {
                let dir = if v.tree.get(id).is_dir() { id } else { v.tree.get(id).parent };
                if let Err(e) = sys::open_terminal(&v.tree.path(dir)) {
                    v.message = Some(format!("✖ Terminal konnte nicht geöffnet werden: {e}"));
                }
            }
            MenuAction::Delete => {
                v.selected = id;
                v.confirm_delete = Some(id);
            }
        }
    }
}

fn node_menu(ui: &mut Ui, v: &View, id: u32) -> Option<MenuAction> {
    let n = v.tree.get(id);
    let mut action = None;
    ui.set_min_width(230.0);
    ui.set_max_width(320.0);
    ui.add(egui::Label::new(RichText::new(format!("{} {}", icon(&v.tree, id), n.name)).strong()).truncate());
    ui.label(RichText::new(fmt::size(n.size)).small().weak());
    ui.separator();

    if v.tab == Tab::Tree && n.is_dir() && n.has_children() {
        let label = if v.expanded[id as usize] { "⏷ Zuklappen" } else { "⏵ Aufklappen" };
        if ui.button(label).clicked() {
            action = Some(MenuAction::Toggle);
        }
    }
    if v.tab != Tab::Tree && ui.button("🌳 Im Baum zeigen").clicked() {
        action = Some(MenuAction::Reveal);
    }
    if ui.button("🗺 In Treemap zeigen").clicked() {
        action = Some(MenuAction::Treemap);
    }
    ui.separator();

    if ui.button(if n.is_dir() { "📂 Ordner öffnen" } else { "📄 Datei öffnen" }).clicked() {
        sys::open(&v.tree.path(id));
        ui.close_menu();
    }
    if ui.button("🔍 Im Explorer zeigen").clicked() {
        sys::show_in_explorer(&v.tree.path(id));
        ui.close_menu();
    }
    let terminal = if sys::is_admin() { "💻 Terminal hier öffnen (Admin)" } else { "💻 Terminal hier öffnen" };
    if ui.button(terminal).clicked() {
        action = Some(MenuAction::Terminal);
    }
    ui.separator();

    if ui.button("📋 Pfad kopieren").clicked() {
        ui.output_mut(|o| o.copied_text = v.tree.path(id).display().to_string());
        ui.close_menu();
    }
    if ui.button("📋 Name kopieren").clicked() {
        ui.output_mut(|o| o.copied_text = n.name.to_string());
        ui.close_menu();
    }
    ui.separator();

    let blocked = if id == Tree::ROOT {
        Some("Der gescannte Startordner kann hier nicht gelöscht werden.")
    } else {
        v.candidate_of.get(&id).map(|&i| &v.analysis.cleanup[i]).filter(|c| !c.can_trash).map(|c| c.reason)
    };
    let delete = egui::Button::new(RichText::new("🗑 Löschen…").color(Color32::from_rgb(230, 80, 70)));
    let resp = ui
        .add_enabled(blocked.is_none(), delete)
        .on_hover_text("Papierkorb oder endgültig – wird zuerst noch gefragt")
        .on_disabled_hover_text(blocked.unwrap_or_default());
    if resp.clicked() {
        action = Some(MenuAction::Delete);
    }
    action
}

// ---------------------------------------------------------------- scanning

/// Bytes alone stall near the end (millions of tiny files, space no folder accounts for);
/// finished-vs-discovered directories reaches 100 % exactly when the scan is done.
fn scan_fraction(s: &Scanning) -> f32 {
    let p = &s.progress;
    let found = p.dirs_found.load(Relaxed).max(1);
    let done = p.dirs_done.load(Relaxed).min(found);
    let by_dirs = fmt::percent(done, found);
    let by_bytes = s.expected.map_or(0.0, |t| fmt::percent(p.bytes.load(Relaxed), t).min(1.0) * 0.95);
    let f = s.shown.get().max(by_dirs.max(by_bytes));
    s.shown.set(f);
    f
}

fn scanning_ui(ui: &mut Ui, s: &Scanning) {
    let p = &s.progress;
    let bytes = p.bytes.load(Relaxed);
    let cancelling = p.cancel.load(Relaxed);
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.heading(format!("Scanne {} …", s.root.display()));
        ui.add_space(16.0);
        let f = scan_fraction(s);
        ui.add(
            egui::ProgressBar::new(f)
                .text(format!("{:.0} %  ·  {} gefunden", f * 100.0, fmt::size(bytes)))
                .desired_width(560.0),
        );
        ui.add_space(12.0);
        ui.label(format!(
            "{} Dateien  ·  {} Ordner  ·  {:.1} s  ·  {} ohne Zugriff",
            fmt::count(p.files.load(Relaxed)),
            fmt::count(p.dirs.load(Relaxed)),
            s.started.elapsed().as_secs_f32(),
            fmt::count(p.errors.load(Relaxed)),
        ));
        let current = p.current.lock().map(|c| c.clone()).unwrap_or_default();
        ui.add(egui::Label::new(RichText::new(current).small().weak()).truncate());
        ui.add_space(16.0);
        let label = if cancelling { "Wird abgebrochen …" } else { "Abbrechen" };
        if ui.add_enabled(!cancelling, egui::Button::new(label)).clicked() {
            p.cancel.store(true, Relaxed);
        }
    });
}

// ---------------------------------------------------------------- summary + tabs

/// Returns true if the user wants to scan again.
fn summary_bar(ui: &mut Ui, v: &mut View) -> bool {
    let mut rescan = false;
    let root = v.tree.get(Tree::ROOT);
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        let idle = v.delete_job.is_none() && v.power_job.is_none();
        rescan = ui
            .add_enabled(idle, egui::Button::new(RichText::new("⟳").size(16.0)))
            .on_hover_text("Neu scannen (F5). Gelöschtes verschwindet von selbst, neue und gewachsene Dateien erst damit.")
            .clicked()
            || idle && ui.input(|i| i.key_pressed(egui::Key::F5));
        ui.label(RichText::new(root.name.to_string()).strong());
        ui.label(format!(
            "{} in {} Dateien  ·  gescannt in {:.1} s",
            fmt::size(root.size),
            fmt::count(root.files),
            v.elapsed.as_secs_f32()
        ));
        match v.method {
            Method::Mft => {
                ui.label(RichText::new("⚡ MFT-Schnellscan").color(Color32::from_rgb(90, 200, 110)))
                    .on_hover_text("Die NTFS Master File Table wurde direkt gelesen.");
            }
            Method::Directories => {
                ui.label(RichText::new("Ordner-Scan").weak()).on_hover_text(
                    "Jeder Ordner wurde einzeln gelesen. Für den viel schnelleren MFT-Scan als Administrator                      starten (nur NTFS-Laufwerke).",
                );
            }
        }
        if v.cancelled {
            ui.colored_label(Color32::from_rgb(240, 140, 60), "⚠ abgebrochen – unvollständig");
        }
        if v.uncounted > (root.size + v.uncounted) / 50 {
            ui.colored_label(Color32::from_rgb(240, 140, 60), format!("⚠ {} nicht erfasst", fmt::size(v.uncounted)))
                .on_hover_text(
                    "Belegt laut Windows, aber nicht in den Ordnern gefunden: Systemdateien, \
                     Schattenkopien, Ordner ohne Zugriffsrecht. Als Administrator scannen hilft.",
                );
        }
        if v.errors > 0 {
            ui.label(RichText::new(format!("{} Ordner ohne Zugriff", fmt::count(v.errors))).weak());
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let reclaim: u64 = v
            .analysis
            .cleanup
            .iter()
            .filter(|c| c.safety != Safety::Review && !v.tree.get(c.node).is_deleted())
            .map(|c| v.tree.get(c.node).size)
            .sum();
        for (tab, label) in [
            (Tab::Tree, "🌳 Ordnerbaum".to_string()),
            (Tab::Treemap, "🗺 Treemap".to_string()),
            (Tab::BigFiles, "📦 Größte Dateien".to_string()),
            (Tab::Types, "📊 Dateitypen".to_string()),
            (Tab::Age, "🕓 Alter".to_string()),
            (Tab::Cleanup, format!("♻ Aufräumen ({})", fmt::size(reclaim))),
        ] {
            if ui.selectable_label(v.tab == tab, label).clicked() {
                v.tab = tab;
            }
        }
    });
    ui.add_space(2.0);
    rescan
}

// ---------------------------------------------------------------- tree

fn sort_children(tree: &Tree, kids: &mut [u32], sort: SortBy) {
    match sort {
        SortBy::Size => kids.sort_by_key(|&k| std::cmp::Reverse(tree.get(k).size)),
        SortBy::Files => kids.sort_by_key(|&k| std::cmp::Reverse(tree.get(k).files)),
        SortBy::Modified => kids.sort_by_key(|&k| std::cmp::Reverse(tree.get(k).modified)),
        SortBy::Name => kids.sort_by_cached_key(|&k| {
            let n = tree.get(k);
            (!n.is_dir(), n.name.to_lowercase())
        }),
    }
}

fn rebuild_rows(v: &mut View) {
    v.rows.clear();
    let mut stack = vec![Row { id: Tree::ROOT, depth: 0, hidden: None }];
    while let Some(row) = stack.pop() {
        let (id, depth, is_node) = (row.id, row.depth, row.hidden.is_none());
        v.rows.push(row);
        if is_node && v.expanded[id as usize] {
            let (mut kids, small): (Vec<u32>, Vec<u32>) =
                v.tree.children(id).partition(|&k| v.tree.get(k).size >= v.min_size);
            sort_children(&v.tree, &mut kids, v.sort);
            // Pushed first so it pops last, i.e. appears below the visible children.
            if !small.is_empty() {
                let size = small.iter().map(|&k| v.tree.get(k).size).sum();
                stack.push(Row { id, depth: depth + 1, hidden: Some((small.len() as u64, size)) });
            }
            stack.extend(kids.into_iter().rev().map(|k| Row { id: k, depth: depth + 1, hidden: None }));
        }
    }
    v.rows_dirty = false;
}

fn tree_tab(ui: &mut Ui, v: &mut View) {
    ui.horizontal(|ui| {
        ui.label("Ausblenden kleiner als:");
        for (size, label) in SIZE_FILTERS {
            if ui.selectable_label(v.min_size == size, label).clicked() {
                v.min_size = size;
                v.rows_dirty = true;
            }
        }
    });
    if v.rows_dirty {
        rebuild_rows(v);
    }
    let scroll_row = if v.scroll_to_selected { v.rows.iter().position(|r| r.hidden.is_none() && r.id == v.selected) } else { None };
    v.scroll_to_selected = false;

    let mut new_sort = None;
    let mut clicked = None;
    let mut toggled = None;
    let mut double = None;
    let mut menu = NodeMenu::new(v);
    let view: &View = v;
    let tree = &v.tree;
    // Selectable text would swallow clicks meant for the row.
    ui.style_mut().interaction.selectable_labels = false;
    let rows = &v.rows;
    let expanded = &v.expanded;
    let selected = v.selected;
    let now = v.analysis.now;
    let sort = v.sort;

    let mut table = TableBuilder::new(ui)
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::initial(430.0).at_least(160.0).clip(true))
        .column(Column::initial(90.0).at_least(60.0))
        .column(Column::initial(150.0).at_least(80.0))
        .column(Column::initial(95.0).at_least(60.0))
        .column(Column::remainder().at_least(150.0));
    if let Some(r) = scroll_row {
        table = table.scroll_to_row(r, Some(Align::Center));
    }
    table
        .header(24.0, |mut h| {
            for (label, s) in [
                ("Name", Some(SortBy::Name)),
                ("Größe", Some(SortBy::Size)),
                ("Anteil am Ordner", None),
                ("Dateien", Some(SortBy::Files)),
                ("Zuletzt geändert", Some(SortBy::Modified)),
            ] {
                h.col(|ui| match s {
                    Some(s) => {
                        let text = if sort == s { format!("{label} ⏷") } else { label.to_string() };
                        if ui.selectable_label(sort == s, RichText::new(text).strong()).clicked() {
                            new_sort = Some(s);
                        }
                    }
                    None => {
                        ui.strong(label);
                    }
                });
            }
        })
        .body(|body| {
            body.rows(ROW_HEIGHT, rows.len(), |mut row| {
                let r = &rows[row.index()];
                let (id, depth) = (r.id, r.depth);
                let n = tree.get(id);
                if let Some((count, size)) = r.hidden {
                    row.col(|ui| {
                        ui.add_space(depth as f32 * 16.0 + 18.0);
                        let text = format!("… {} kleinere Elemente", fmt::count(count));
                        ui.label(RichText::new(text).italics().weak())
                            .on_hover_text("Ausgeblendet durch den Größenfilter oben");
                    });
                    row.col(|ui| right_label(ui, RichText::new(fmt::size(size)).monospace().weak()));
                    row.col(|ui| percent_cell(ui, fmt::percent(size, n.size)));
                    row.col(|_| {});
                    row.col(|_| {});
                    return;
                }
                row.set_selected(id == selected);
                row.col(|ui| {
                    ui.add_space(depth as f32 * 16.0);
                    if n.is_dir() && n.has_children() {
                        let arrow = if expanded[id as usize] { "⏷" } else { "⏵" };
                        let resp = ui.add(egui::Button::new(arrow).frame(false).small());
                        if resp.clicked() {
                            toggled = Some(id);
                        }
                        menu.attach(&resp, view, id);
                    } else {
                        ui.add_space(18.0);
                    }
                    ui.label(icon(tree, id));
                    let mut name = RichText::new(&*n.name);
                    if n.flags & ERROR != 0 {
                        name = name.color(Color32::from_rgb(240, 140, 60));
                    }
                    ui.add(egui::Label::new(name).truncate().selectable(false));
                });
                row.col(|ui| right_label(ui, RichText::new(fmt::size(n.size)).monospace()));
                row.col(|ui| {
                    let parent = if n.parent == NONE { n.size } else { tree.get(n.parent).size };
                    percent_cell(ui, if n.parent == NONE { 1.0 } else { fmt::percent(n.size, parent) });
                });
                row.col(|ui| right_label(ui, if n.is_dir() { fmt::count(n.files) } else { String::new() }));
                row.col(|ui| {
                    let color = treemap::age_color(n.modified, now);
                    ui.label(RichText::new("■").color(color));
                    ui.label(format!("{}  ({})", fmt::date(n.modified), fmt::age(n.modified, now)));
                });
                let resp = row.response();
                menu.attach(&resp, view, id);
                if resp.double_clicked() {
                    double = Some(id);
                } else if resp.clicked() {
                    clicked = Some(id);
                }
            });
        });

    if let Some(s) = new_sort {
        v.sort = s;
        v.rows_dirty = true;
    }
    if let Some(id) = clicked {
        v.selected = id;
    }
    if let Some(id) = toggled.or(double.filter(|&d| v.tree.get(d).is_dir())) {
        v.expanded[id as usize] = !v.expanded[id as usize];
        v.selected = id;
        v.rows_dirty = true;
    }
    menu.apply(v);
}

// ---------------------------------------------------------------- treemap

fn treemap_tab(ui: &mut Ui, v: &mut View) {
    ui.horizontal(|ui| {
        let parent = v.tree.get(v.tm_root).parent;
        if ui.add_enabled(parent != NONE, egui::Button::new("⬆ Hoch")).clicked() {
            v.tm_root = parent;
        }
        ui.label(RichText::new(v.tree.path(v.tm_root).display().to_string()).strong());
        ui.label(fmt::size(v.tree.get(v.tm_root).size));
        ui.separator();
        ui.label("Farbe:");
        ui.selectable_value(&mut v.tm_mode, ColorMode::Type, "Dateityp");
        ui.selectable_value(&mut v.tm_mode, ColorMode::Age, "Alter");
    });
    if v.tm_mode == ColorMode::Type {
        ui.horizontal_wrapped(|ui| {
            for c in Category::ALL {
                ui.label(RichText::new("■").color(c.color()));
                ui.label(RichText::new(c.label()).small());
            }
        });
    } else {
        ui.label(RichText::new("■ grün = kürzlich geändert   ■ gelb = ~1 Monat   ■ rot = Jahre nicht angefasst").small());
    }

    let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
    let stale = match &v.tm_cache {
        Some(c) => c.root != v.tm_root || c.rect != rect || c.mode != v.tm_mode,
        None => true,
    };
    if stale {
        v.tm_cache = Some(TreemapCache {
            root: v.tm_root,
            rect,
            mode: v.tm_mode,
            cells: treemap::build(&v.tree, v.tm_root, rect, v.tm_mode, v.analysis.now),
        });
    }
    let cells = &v.tm_cache.as_ref().unwrap().cells;

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, Color32::from_gray(20));
    let border = Stroke::new(1.0_f32, Color32::from_black_alpha(140));
    for cell in cells {
        let r = cell.rect;
        match cell.kind {
            Kind::Frame => {
                painter.rect_filled(r, 0.0, cell.color);
                if r.width() > 70.0 && r.height() > 30.0 {
                    painter.with_clip_rect(r).text(
                        r.left_top() + vec2(3.0, 1.0),
                        Align2::LEFT_TOP,
                        &*v.tree.get(cell.node).name,
                        FontId::proportional(10.0),
                        Color32::from_white_alpha(110),
                    );
                }
            }
            Kind::Leaf | Kind::Rest => {
                painter.rect_filled(r, 0.0, cell.color);
                painter.rect_stroke(r, 0.0, border);
                if r.width() > 60.0 && r.height() > 16.0 {
                    let name = if cell.kind == Kind::Rest { "…" } else { &*v.tree.get(cell.node).name };
                    painter.with_clip_rect(r.shrink(2.0)).text(
                        r.left_top() + vec2(3.0, 2.0),
                        Align2::LEFT_TOP,
                        name,
                        FontId::proportional(11.0),
                        Color32::from_black_alpha(220),
                    );
                }
            }
        }
    }

    let hovered = resp
        .hover_pos()
        .and_then(|pos| cells.iter().rev().find(|c| c.rect.contains(pos)))
        .map(|c| (c.node, c.kind, c.rect));
    let mut menu = NodeMenu::new(v);
    menu.attach(&resp, v, hovered.map_or(v.tm_root, |h| h.0));
    let selected_cell = cells.iter().rev().find(|c| c.node == v.selected && c.kind != Kind::Rest);
    if let Some(c) = selected_cell {
        painter.rect_stroke(c.rect, 0.0, Stroke::new(2.0_f32, Color32::WHITE));
    }
    if let Some((id, kind, r)) = hovered {
        painter.rect_stroke(r, 0.0, Stroke::new(1.5_f32, Color32::from_white_alpha(180)));
        let n = v.tree.get(id);
        let resp = resp.clone().on_hover_ui_at_pointer(|ui| {
            if kind == Kind::Rest {
                ui.label(format!("Viele kleine Elemente in „{}“", n.name));
            } else {
                ui.strong(format!("{} {}", icon(&v.tree, id), n.name));
                ui.label(fmt::size(n.size));
                ui.label(format!("Geändert: {} ({})", fmt::date(n.modified), fmt::age(n.modified, v.analysis.now)));
                ui.label(RichText::new(v.tree.path(id).display().to_string()).small().weak());
            }
        });
        // A "rest" cell carries its parent directory, so zooming into it shows the small items.
        if resp.double_clicked() && (n.is_dir() || kind == Kind::Rest) {
            v.tm_root = id;
        } else if resp.clicked() {
            v.selected = id;
        }
    }
    menu.apply(v);
}

// ---------------------------------------------------------------- lists

fn node_table<'a>(ui: &'a mut Ui, columns: &[Column]) -> TableBuilder<'a> {
    let mut t = TableBuilder::new(ui)
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center));
    for c in columns {
        t = t.column(*c);
    }
    t
}

fn big_files_tab(ui: &mut Ui, v: &mut View) {
    let files: Vec<u32> = v.analysis.top_files.iter().copied().filter(|&f| !v.tree.get(f).is_deleted()).collect();
    let mut menu = NodeMenu::new(v);
    let view: &View = v;
    let (tree, now, selected) = (&v.tree, v.analysis.now, v.selected);
    let mut clicked = None;
    let mut double = None;
    // Selectable text would swallow clicks meant for the row.
    ui.style_mut().interaction.selectable_labels = false;
    node_table(ui, &[
        Column::initial(320.0).clip(true),
        Column::initial(90.0),
        Column::initial(190.0),
        Column::remainder().clip(true),
    ])
    .header(24.0, |mut h| {
        for l in ["Datei", "Größe", "Zuletzt geändert", "Ordner"] {
            h.col(|ui| {
                ui.strong(l);
            });
        }
    })
    .body(|body| {
        body.rows(ROW_HEIGHT, files.len(), |mut row| {
            let id = files[row.index()];
            let n = tree.get(id);
            row.set_selected(id == selected);
            row.col(|ui| {
                ui.label(RichText::new("■").color(Category::of_name(&n.name).color()));
                ui.add(egui::Label::new(&*n.name).truncate().selectable(false));
            });
            row.col(|ui| right_label(ui, RichText::new(fmt::size(n.size)).monospace()));
            row.col(|ui| {
                ui.label(format!("{}  ({})", fmt::date(n.modified), fmt::age(n.modified, now)));
            });
            row.col(|ui| {
                let dir = tree.path(n.parent).display().to_string();
                ui.add(egui::Label::new(RichText::new(dir).weak()).truncate().selectable(false));
            });
            let resp = row.response();
            menu.attach(&resp, view, id);
            if resp.double_clicked() {
                double = Some(id);
            } else if resp.clicked() {
                clicked = Some(id);
            }
        });
    });
    if let Some(id) = clicked {
        v.selected = id;
    }
    if let Some(id) = double {
        reveal(v, id);
    }
    menu.apply(v);
}

fn types_tab(ui: &mut Ui, v: &mut View) {
    let total = v.tree.get(Tree::ROOT).size.max(1);
    ui.heading("Nach Kategorie");
    egui::Grid::new("cats").num_columns(4).spacing([16.0, 6.0]).show(ui, |ui| {
        for &(cat, size, count) in &v.analysis.categories {
            ui.label(RichText::new(format!("■ {}", cat.label())).color(cat.color()));
            bar(ui, fmt::percent(size, total), 260.0, 12.0, cat.color());
            right_label(ui, fmt::size(size));
            ui.label(RichText::new(format!("{} Dateien", fmt::count(count))).weak());
            ui.end_row();
        }
    });
    ui.add_space(12.0);
    ui.heading("Nach Endung");
    let exts = &v.analysis.extensions;
    let n = exts.len().min(1000);
    node_table(ui, &[
        Column::initial(110.0),
        Column::initial(150.0),
        Column::initial(90.0),
        Column::initial(170.0),
        Column::remainder(),
    ])
    .header(24.0, |mut h| {
        for l in ["Endung", "Kategorie", "Größe", "Anteil", "Anzahl"] {
            h.col(|ui| {
                ui.strong(l);
            });
        }
    })
    .body(|body| {
        body.rows(ROW_HEIGHT, n, |mut row| {
            let e = &exts[row.index()];
            row.col(|ui| {
                ui.label(if e.ext.is_empty() { "(ohne)".to_string() } else { format!(".{}", e.ext) });
            });
            row.col(|ui| {
                ui.label(RichText::new(e.category.label()).color(e.category.color()));
            });
            row.col(|ui| right_label(ui, RichText::new(fmt::size(e.size)).monospace()));
            row.col(|ui| percent_cell(ui, fmt::percent(e.size, total)));
            row.col(|ui| right_label(ui, fmt::count(e.count)));
        });
    });
}

fn age_tab(ui: &mut Ui, v: &mut View) {
    let total = v.tree.get(Tree::ROOT).size.max(1);
    let now = v.analysis.now;
    ui.heading("Wann wurden die Dateien zuletzt geändert?");
    ui.label(RichText::new("Große Mengen, die seit Jahren unverändert sind, lohnen sich zum Archivieren oder Löschen.").weak());
    ui.add_space(8.0);
    let days = [15, 90, 270, 540, 1200, 3000];
    egui::Grid::new("age").num_columns(4).spacing([16.0, 8.0]).show(ui, |ui| {
        for (b, d) in v.analysis.age.iter().zip(days) {
            let color = treemap::age_color(now - d * 86_400, now);
            ui.label(b.label);
            bar(ui, fmt::percent(b.size, total), 360.0, 16.0, color);
            right_label(ui, RichText::new(fmt::size(b.size)).strong());
            ui.label(RichText::new(format!("{} Dateien", fmt::count(b.count))).weak());
            ui.end_row();
        }
    });
    ui.add_space(12.0);
    ui.label("Tipp: In der Treemap auf „Farbe: Alter“ umschalten, um alte Bereiche direkt zu sehen.");
    if ui.button("🗺 Treemap nach Alter öffnen").clicked() {
        v.tm_mode = ColorMode::Age;
        v.tab = Tab::Treemap;
    }
}

fn cleanup_tab(ui: &mut Ui, v: &mut View) {
    // Always reachable here, even when hibernation is off and hiberfil.sys isn't in the scan.
    let hiberfil_size = v
        .hiberfil_node
        .filter(|&n| !v.tree.get(n).is_deleted())
        .map(|n| v.tree.get(n).size)
        .or_else(power::hiberfil_size)
        .unwrap_or(0);
    if let Some(mode) = hibernate_box(ui, v.power_mode, hiberfil_size, v.power_job.is_some()) {
        v.power_confirm = Some(mode);
    }
    ui.add_space(8.0);

    let items: Vec<usize> = (0..v.analysis.cleanup.len())
        .filter(|&i| !v.tree.get(v.analysis.cleanup[i].node).is_deleted())
        .collect();

    ui.horizontal(|ui| {
        for s in [Safety::Safe, Safety::Likely, Safety::Review] {
            let size: u64 = items
                .iter()
                .map(|&i| &v.analysis.cleanup[i])
                .filter(|c| c.safety == s)
                .map(|c| v.tree.get(c.node).size)
                .sum();
            ui.label(RichText::new(format!("■ {}: {}", s.label(), fmt::size(size))).color(s.color()).strong());
            ui.add_space(12.0);
        }
    });
    ui.label(RichText::new(
        "Vorschläge anhand bekannter Muster (Caches, Temp, Build-Ordner, alte Downloads …). \
         Gelöscht wird immer erst nach Bestätigung.",
    ).weak());
    ui.add_space(4.0);

    let mut menu = NodeMenu::new(v);
    let view: &View = v;
    let (tree, cleanup, selected) = (&v.tree, &v.analysis.cleanup, v.selected);
    // Selectable text would swallow clicks meant for the row.
    ui.style_mut().interaction.selectable_labels = false;
    let mut clicked = None;
    let mut show = None;
    let mut delete = None;
    node_table(ui, &[
        Column::initial(170.0),
        Column::initial(90.0),
        Column::initial(330.0).clip(true),
        Column::initial(380.0).clip(true),
        Column::remainder().at_least(110.0),
    ])
    .header(24.0, |mut h| {
        for l in ["Einschätzung", "Größe", "Warum", "Pfad", ""] {
            h.col(|ui| {
                ui.strong(l);
            });
        }
    })
    .body(|body| {
        body.rows(ROW_HEIGHT + 4.0, items.len(), |mut row| {
            let c = &cleanup[items[row.index()]];
            let n = tree.get(c.node);
            row.set_selected(c.node == selected);
            row.col(|ui| {
                ui.label(RichText::new(format!("■ {}", c.safety.label())).color(c.safety.color()));
            });
            row.col(|ui| right_label(ui, RichText::new(fmt::size(n.size)).monospace().strong()));
            row.col(|ui| {
                ui.add(egui::Label::new(c.reason).truncate().selectable(false));
            });
            row.col(|ui| {
                let p = tree.path(c.node).display().to_string();
                ui.add(egui::Label::new(RichText::new(p).weak()).truncate().selectable(false));
            });
            row.col(|ui| {
                if ui.small_button("Zeigen").clicked() {
                    show = Some(c.node);
                }
                if let Some(job) = view.delete_job.as_ref().filter(|j| tree.is_within(c.node, j.id)) {
                    ui.spinner();
                    ui.label(job.fraction().map_or("löscht…".into(), |f| format!("löscht… {:.0} %", f * 100.0)));
                } else if c.can_trash && ui.small_button("🗑").on_hover_text("Löschen…").clicked() {
                    delete = Some(c.node);
                }
            });
            let resp = row.response();
            menu.attach(&resp, view, c.node);
            if resp.clicked() {
                clicked = Some(c.node);
            }
        });
    });
    if let Some(id) = clicked {
        v.selected = id;
    }
    if let Some(id) = show {
        reveal(v, id);
    }
    if let Some(id) = delete {
        v.selected = id;
        v.confirm_delete = Some(id);
    }
    menu.apply(v);
}

// ---------------------------------------------------------------- details + delete

fn details_panel(ui: &mut Ui, v: &mut View) {
    let id = v.selected;
    let now = v.analysis.now;
    let n = v.tree.get(id);
    let path = v.tree.path(id);
    let root_size = v.tree.get(Tree::ROOT).size;

    ui.add_space(6.0);
    ui.label(RichText::new(format!("{} {}", icon(&v.tree, id), n.name)).heading().strong());
    ui.label(RichText::new(path.display().to_string()).small().weak());
    ui.add_space(8.0);

    egui::Grid::new("info").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Größe");
        ui.label(RichText::new(fmt::size(n.size)).strong());
        ui.end_row();
        ui.label("Bytes");
        ui.label(fmt::count(n.size));
        ui.end_row();
        ui.label("Anteil am Scan");
        ui.label(format!("{:.2} %", fmt::percent(n.size, root_size) * 100.0));
        ui.end_row();
        if n.is_dir() {
            ui.label("Dateien");
            ui.label(fmt::count(n.files));
            ui.end_row();
        } else {
            let cat = Category::of_name(&n.name);
            ui.label("Typ");
            ui.label(RichText::new(cat.label()).color(cat.color()));
            ui.end_row();
        }
        ui.label(if n.is_dir() { "Neueste Änderung" } else { "Geändert" });
        ui.label(format!("{}  ({})", fmt::date(n.modified), fmt::age(n.modified, now)));
        ui.end_row();
    });

    if let Some(&ci) = v.candidate_of.get(&id) {
        let c = &v.analysis.cleanup[ci];
        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new(format!("■ {}", c.safety.label())).color(c.safety.color()).strong());
            ui.label(c.reason);
        });
    }
    let mut power_request = None;
    if Some(id) == v.hiberfil_node {
        power_request = hibernate_box(ui, v.power_mode, n.size, v.power_job.is_some());
    }
    if n.flags & HARDLINK != 0 {
        ui.label(RichText::new("🔗 Hardlink – der Platz wird bereits an anderer Stelle gezählt").weak());
    }
    if n.flags & ERROR != 0 {
        ui.colored_label(Color32::from_rgb(240, 140, 60), "⚠ Teilweise kein Zugriff – Größe evtl. zu klein");
    }

    ui.add_space(8.0);
    let mut action_tm = false;
    let mut action_tree = false;
    ui.horizontal_wrapped(|ui| {
        if ui.button("📂 Im Explorer zeigen").clicked() {
            sys::show_in_explorer(&path);
        }
        if ui.button("📋 Pfad kopieren").clicked() {
            ui.output_mut(|o| o.copied_text = path.display().to_string());
        }
        if ui.button("🗺 Treemap").clicked() {
            action_tm = true;
        }
        if v.tab != Tab::Tree && ui.button("🌳 Im Baum zeigen").clicked() {
            action_tree = true;
        }
        if id != Tree::ROOT && ui.button("🗑 In Papierkorb…").clicked() {
            v.confirm_delete = Some(id);
        }
    });

    let mut select = None;
    let mut menu = NodeMenu::new(v);
    if n.is_dir() && n.has_children() {
        ui.add_space(10.0);
        ui.separator();
        ui.strong("Größte Inhalte");
        let mut kids: Vec<u32> = v.tree.children(id).filter(|&k| v.tree.get(k).size > 0).collect();
        kids.sort_by_key(|&k| std::cmp::Reverse(v.tree.get(k).size));
        egui::ScrollArea::vertical().show(ui, |ui| {
            for k in kids.into_iter().take(15) {
                let kn = v.tree.get(k);
                let resp = ui.horizontal(|ui| {
                    ui.label(icon(&v.tree, k));
                    ui.add(egui::Label::new(&*kn.name).truncate().selectable(false).sense(Sense::click()))
                });
                bar(ui, fmt::percent(kn.size, n.size), ui.available_width() - 70.0, 6.0, Color32::from_rgb(70, 120, 200));
                ui.label(RichText::new(fmt::size(kn.size)).small());
                menu.attach(&resp.inner, v, k);
                if resp.inner.clicked() {
                    select = Some(k);
                }
            }
        });
    }

    if action_tm {
        open_treemap(v, id);
    }
    if action_tree {
        reveal(v, id);
    }
    if let Some(k) = select {
        if v.tab == Tab::Tree { reveal(v, k) } else { v.selected = k }
    }
    if power_request.is_some() {
        v.power_confirm = power_request;
    }
    menu.apply(v);
}

// ---------------------------------------------------------------- hibernation

fn hibernate_box(ui: &mut Ui, mode: power::Mode, size: u64, busy: bool) -> Option<power::Mode> {
    let mut request = None;
    ui.add_space(8.0);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.label(RichText::new("💤 Ruhezustand (Hibernate)").strong());
        ui.label(
            RichText::new(
                "Windows speichert hier beim Ruhezustand den kompletten Arbeitsspeicher. \
                 Der Platz ist immer reserviert, auch wenn du den Ruhezustand nie nutzt. \
                 „Energie sparen“ braucht diese Datei nicht.",
            )
            .small(),
        );
        ui.add_space(4.0);
        ui.label(format!("Aktuell: {}", mode.label()));
        ui.add_space(4.0);
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Warte auf Windows / Admin-Bestätigung …");
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let off = format!("Ausschalten (−{})", fmt::size(size));
            if mode != power::Mode::Off && ui.button(off).on_hover_text("powercfg /h off").clicked() {
                request = Some(power::Mode::Off);
            }
            if mode != power::Mode::Reduced
                && ui.button("Halbieren").on_hover_text("powercfg /h /type reduced – Schnellstart bleibt").clicked()
            {
                request = Some(power::Mode::Reduced);
            }
            if mode != power::Mode::Full
                && ui.button("Voll einschalten").on_hover_text("powercfg /h /type full").clicked()
            {
                request = Some(power::Mode::Full);
            }
        });
    });
    request
}

fn power_dialog(ctx: &egui::Context, v: &mut View, is_admin: bool) {
    let Some(mode) = v.power_confirm else { return };
    let mut decision = None;
    egui::Window::new("Ruhezustand ändern?")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(RichText::new(format!("Neu: {}", mode.label())).strong());
            ui.add_space(4.0);
            for line in mode.consequences() {
                ui.label(*line);
            }
            ui.add_space(4.0);
            ui.label(RichText::new("Jederzeit hier wieder umstellbar.").weak());
            if !is_admin {
                ui.label(RichText::new("Windows fragt gleich nach Admin-Rechten.").weak());
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Übernehmen").clicked() {
                    decision = Some(true);
                }
                if ui.button("Abbrechen").clicked() {
                    decision = Some(false);
                }
            });
        });
    match decision {
        Some(true) => {
            v.power_confirm = None;
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(power::apply(mode, is_admin));
            });
            v.power_job = Some(rx);
        }
        Some(false) => v.power_confirm = None,
        None => {}
    }
}

/// Returns true when a job finished, so the caller can refresh drive free space.
fn poll_power_job(ctx: &egui::Context, v: &mut View) -> bool {
    let Some(rx) = &v.power_job else { return false };
    let Ok(result) = rx.try_recv() else {
        ctx.request_repaint_after(Duration::from_millis(200));
        return false;
    };
    v.power_job = None;
    v.power_mode = power::current();
    v.message = Some(match result {
        Ok(mode) => {
            let node = v.hiberfil_node.filter(|&n| !v.tree.get(n).is_deleted());
            match (mode, node) {
                (power::Mode::Off, Some(n)) => {
                    let freed = v.tree.get(n).size;
                    v.forget(&[n]);
                    format!("✔ Ruhezustand ausgeschaltet – {} frei", fmt::size(freed))
                }
                (_, Some(n)) => {
                    v.tree.set_size(n, power::hiberfil_size().unwrap_or(0));
                    format!("✔ Ruhezustand: {}", mode.label())
                }
                (_, None) => format!("✔ Ruhezustand: {} – neu scannen, um die Datei wieder zu sehen", mode.label()),
            }
        }
        Err(e) => format!("✖ {e}"),
    });
    v.rows_dirty = true;
    v.tm_cache = None;
    true
}

fn delete_dialog(ctx: &egui::Context, v: &mut View) {
    let Some(id) = v.confirm_delete else { return };
    let path = v.tree.path(id);
    let lower = path.to_string_lossy().to_lowercase();
    let risky = ["\\windows", "\\program files", "\\programdata", "\\appdata\\roaming"]
        .iter()
        .any(|p| lower.contains(p))
        && !v.candidate_of.contains_key(&id);
    let busy = v.delete_job.is_some();
    let mut decision = None;
    egui::Window::new("Löschen?")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(RichText::new(path.display().to_string()).strong());
            ui.label(format!("{} · {} Dateien", fmt::size(v.tree.get(id).size), fmt::count(v.tree.get(id).files)));
            if risky {
                ui.colored_label(
                    Color32::from_rgb(230, 80, 70),
                    "⚠ Liegt in einem System- oder Programmordner. Löschen kann Programme oder Windows beschädigen.",
                );
            }
            if v.tree.get(id).files > 5_000 {
                ui.label(
                    RichText::new(
                        "Viele kleine Dateien: Der Papierkorb braucht dafür lange. \
                         „Endgültig löschen“ ist um ein Vielfaches schneller.",
                    )
                    .weak(),
                );
            }
            if busy {
                ui.label(RichText::new("Es läuft noch ein Löschvorgang – bitte warten.").weak());
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("🗑 In den Papierkorb")).clicked() {
                    decision = Some(Some(false));
                }
                let permanent = ui
                    .add_enabled(!busy, egui::Button::new(RichText::new("⚡ Endgültig löschen").color(Color32::from_rgb(230, 80, 70))))
                    .on_hover_text("Ohne Papierkorb – schnell, aber NICHT wiederherstellbar.");
                if permanent.clicked() {
                    decision = Some(Some(true));
                }
                if ui.button("Abbrechen").clicked() {
                    decision = Some(None);
                }
            });
        });

    match decision {
        Some(Some(permanent)) => {
            v.confirm_delete = None;
            let (tx, rx) = mpsc::channel();
            let progress = Arc::new(delete::Progress::default());
            let (job_path, job_progress) = (path.clone(), progress.clone());
            std::thread::spawn(move || {
                sys::background_priority();
                let _ = tx.send(if permanent {
                    delete::permanently(&job_path, &job_progress)
                } else {
                    delete::to_recycle_bin(&job_path)
                });
            });
            let n = v.tree.get(id);
            v.delete_job = Some(DeleteJob {
                id,
                path,
                permanent,
                rx,
                progress,
                started: Instant::now(),
                total: (n.size, n.files),
                shown: (0, 0),
                eta: Eta::default(),
            });
        }
        Some(None) => v.confirm_delete = None,
        None => {}
    }
}

fn poll_delete_job(ctx: &egui::Context, v: &mut View) {
    let Some(job) = &mut v.delete_job else { return };
    let Ok(outcome) = job.rx.try_recv() else {
        // Files may have been added since the scan, so never count more than the tree knows.
        let done = (job.progress.bytes.load(Relaxed).min(job.total.0), job.progress.files.load(Relaxed).min(job.total.1));
        v.tree.adjust(job.id, done, job.shown);
        job.shown = done;
        if let Some(f) = job.fraction() {
            job.eta.update(job.started.elapsed().as_secs_f32(), f);
        }
        ctx.request_repaint_after(Duration::from_millis(100));
        return;
    };
    let job = v.delete_job.take().unwrap();
    // Undo the estimate, then remove exactly what is gone.
    v.tree.adjust(job.id, (0, 0), job.shown);
    let before = v.tree.get(Tree::ROOT).size;
    let mut gone = Vec::new();
    match &outcome.left {
        None => gone.push(job.id),
        Some(left) => v.gone(job.id, left, &mut gone),
    }
    v.forget(&gone);

    let freed = fmt::size(before - v.tree.get(Tree::ROOT).size);
    let secs = job.started.elapsed().as_secs_f32();
    let path = job.path.display();
    let error = outcome.first_error.unwrap_or_else(|| "unbekannter Fehler".into());
    v.message = Some(match outcome.left {
        None if job.permanent => format!("✔ {path} endgültig gelöscht ({freed}, {secs:.1} s)"),
        None => format!("✔ {path} in den Papierkorb verschoben ({freed}, {secs:.1} s)"),
        Some(_) if job.progress.cancel.load(Relaxed) => format!("⚠ Löschen von {path} abgebrochen – {freed} gelöscht"),
        Some(_) if job.permanent => format!(
            "⚠ {path}: {freed} gelöscht, {} Einträge sind gesperrt oder in Benutzung ({error})",
            fmt::count(outcome.failed)
        ),
        Some(_) => format!("✖ Konnte {path} nicht löschen: {error}"),
    });
}

fn delete_status(ui: &mut Ui, job: &DeleteJob) {
    ui.add_space(4.0);
    let secs = job.started.elapsed().as_secs_f32();
    let cancelling = job.progress.cancel.load(Relaxed);
    ui.horizontal(|ui| {
        ui.spinner();
        ui.strong(if job.permanent { "Lösche endgültig" } else { "Verschiebe in den Papierkorb" });
        ui.add(egui::Label::new(job.path.display().to_string()).truncate());
    });
    ui.horizontal(|ui| {
        let Some(f) = job.fraction() else {
            ui.label(format!(
                "{} · {} Dateien · seit {secs:.0} s (Windows meldet beim Papierkorb keinen Zwischenstand)",
                fmt::size(job.total.0),
                fmt::count(job.total.1)
            ));
            return;
        };
        if ui.add_enabled(!cancelling, egui::Button::new("Abbrechen")).clicked() {
            job.progress.cancel.store(true, Relaxed);
        }
        ui.add(egui::ProgressBar::new(f).desired_width(320.0).text(format!("{:.0} %", f * 100.0)));
        ui.strong(if cancelling {
            "wird abgebrochen…".to_string()
        } else if f >= 1.0 {
            "schließe ab…".to_string()
        } else {
            job.eta.remaining(f).filter(|_| secs > 1.5).map_or("berechne Restzeit…".to_string(), fmt::remaining)
        });
        ui.label(format!(
            "{} von {} Dateien · {} von {} · seit {secs:.0} s",
            fmt::count(job.shown.1),
            fmt::count(job.total.1),
            fmt::size(job.shown.0),
            fmt::size(job.total.0)
        ));
    });
    ui.add_space(4.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, Shape};

    struct Harness {
        ctx: egui::Context,
        view: View,
        base: PathBuf,
    }

    impl Harness {
        /// Scans a temp folder holding `big` (with `inner.bin`) and `small`.
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("spacescout-menu-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            for (dir, size) in [("big", 300_000), ("small", 100_000)] {
                std::fs::create_dir_all(base.join(dir)).unwrap();
                std::fs::write(base.join(dir).join("inner.bin"), vec![1u8; size]).unwrap();
            }
            let mut view = View::new(scan::run(base.clone(), &Progress::default(), 2), None);
            view.min_size = 0;
            let mut h = Harness { ctx: egui::Context::default(), view, base };
            h.frame(vec![]);
            h.frame(vec![]);
            h
        }

        /// Runs one frame and returns every drawn text with its position.
        fn frame(&mut self, events: Vec<Event>) -> Vec<(String, Pos2)> {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1300.0, 800.0))),
                events,
                ..Default::default()
            };
            let view = &mut self.view;
            let out = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| match view.tab {
                    Tab::Tree => tree_tab(ui, view),
                    Tab::Treemap => treemap_tab(ui, view),
                    Tab::BigFiles => big_files_tab(ui, view),
                    _ => cleanup_tab(ui, view),
                });
                delete_dialog(ctx, view);
            });
            fn collect(s: &Shape, out: &mut Vec<(String, Pos2)>) {
                match s {
                    Shape::Text(t) => out.push((t.galley.text().to_string(), t.visual_bounding_rect().center())),
                    Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                    _ => {}
                }
            }
            let mut texts = Vec::new();
            out.shapes.iter().for_each(|s| collect(&s.shape, &mut texts));
            texts
        }

        fn click(&mut self, pos: Pos2, button: PointerButton) -> Vec<(String, Pos2)> {
            let ev = |pressed| Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE };
            self.frame(vec![Event::PointerMoved(pos)]);
            self.frame(vec![ev(true)]);
            self.frame(vec![ev(false)]);
            self.frame(vec![]);
            self.frame(vec![])
        }

        fn node(&self, name: &str) -> u32 {
            self.view.tree.nodes.iter().position(|n| &*n.name == name).unwrap() as u32
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn find(texts: &[(String, Pos2)], what: &str) -> Option<Pos2> {
        texts.iter().find(|(t, _)| t.contains(what)).map(|(_, p)| *p)
    }

    #[test]
    fn right_click_on_tree_row_opens_menu_and_asks_before_deleting() {
        let mut h = Harness::new("tree");
        let texts = h.frame(vec![]);
        let row = find(&texts, "small").unwrap();
        let texts = h.click(row, PointerButton::Secondary);
        assert_eq!(h.view.selected, h.node("small"));
        assert!(find(&texts, "Pfad kopieren").is_some(), "{texts:?}");

        let texts = h.click(find(&texts, "Löschen…").unwrap(), PointerButton::Primary);
        assert_eq!(h.view.confirm_delete, Some(h.node("small")));
        assert!(find(&texts, "Pfad kopieren").is_none(), "menu should close");
        assert!(h.view.delete_job.is_none() && h.base.join("small").exists());
    }

    /// The size column's text must not swallow the click.
    #[test]
    fn right_click_works_on_the_size_text() {
        let mut h = Harness::new("size");
        let texts = h.frame(vec![]);
        let row = find(&texts, "small").unwrap();
        let size = texts.iter().find(|(t, p)| t.ends_with("KB") && (p.y - row.y).abs() < 6.0).unwrap().1;
        let texts = h.click(size, PointerButton::Secondary);
        assert!(find(&texts, "Löschen…").is_some());
        assert_eq!(h.view.selected, h.node("small"));
    }

    /// Rows moving under an open menu must not change which folder gets deleted.
    #[test]
    fn open_menu_keeps_its_folder_when_rows_change() {
        let mut h = Harness::new("pin");
        let texts = h.frame(vec![]);
        let big = h.node("big");
        h.click(find(&texts, "big").unwrap(), PointerButton::Secondary);

        h.view.sort = SortBy::Name;
        let small = h.node("small");
        h.view.tree.nodes[small as usize].name = "a-first".into();
        h.view.rows_dirty = true;
        h.frame(vec![]);
        assert_eq!(h.view.rows[1].id, small, "the other folder now sits in the clicked row");
        let texts = h.frame(vec![]);
        h.click(find(&texts, "Löschen…").unwrap(), PointerButton::Primary);
        assert_eq!(h.view.confirm_delete, Some(big));
    }

    #[test]
    fn menu_closes_when_its_folder_is_gone_and_root_cannot_be_deleted() {
        let mut h = Harness::new("gone");
        let texts = h.frame(vec![]);
        h.click(find(&texts, "small").unwrap(), PointerButton::Secondary);
        let small = h.node("small");
        h.view.tree.mark_deleted(small);
        h.view.selected = Tree::ROOT;
        h.view.sort = SortBy::Name;
        h.frame(vec![]);
        let texts = h.frame(vec![]);
        assert!(find(&texts, "Löschen…").is_none());

        let texts = h.click(find(&texts, "spacescout-menu-gone").unwrap(), PointerButton::Secondary);
        h.click(find(&texts, "Löschen…").unwrap(), PointerButton::Primary);
        assert_eq!(h.view.confirm_delete, None);
    }

    #[test]
    fn right_click_works_in_treemap_and_file_list() {
        let mut h = Harness::new("tabs");
        for tab in [Tab::Treemap, Tab::BigFiles] {
            h.view.tab = tab;
            h.frame(vec![]);
            let texts = h.frame(vec![]);
            let texts = h.click(find(&texts, "inner.bin").unwrap(), PointerButton::Secondary);
            assert!(!h.view.tree.get(h.view.selected).is_dir());
            h.click(find(&texts, "Im Baum zeigen").unwrap(), PointerButton::Primary);
            assert!(h.view.tab == Tab::Tree);
        }
    }

    fn finish_delete(h: &mut Harness) {
        let start = Instant::now();
        while h.view.delete_job.is_some() {
            assert!(start.elapsed() < Duration::from_secs(20), "delete never finished");
            let ctx = h.ctx.clone();
            poll_delete_job(&ctx, &mut h.view);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn delete_permanently(h: &mut Harness, name: &str) {
        h.view.confirm_delete = Some(h.node(name));
        h.frame(vec![]);
        let texts = h.frame(vec![]);
        h.click(find(&texts, "Endgültig löschen").unwrap(), PointerButton::Primary);
        finish_delete(h);
    }

    #[test]
    fn deleting_updates_every_number_without_a_rescan() {
        let mut h = Harness::new("live");
        h.view.selected = h.node("small");
        delete_permanently(&mut h, "small");

        assert!(!h.base.join("small").exists());
        let v = &h.view;
        let root = v.tree.get(Tree::ROOT);
        assert_eq!((root.files, v.selected), (1, Tree::ROOT));
        assert_eq!(root.size, v.tree.get(h.node("big")).size);
        assert_eq!((v.analysis.extensions[0].size, v.analysis.extensions[0].count), (root.size, 1));
        assert_eq!((v.analysis.categories[0].1, v.analysis.age[0].size), (root.size, root.size));
        assert!(v.message.as_ref().unwrap().starts_with('✔'), "{:?}", v.message);
    }

    #[test]
    fn partial_delete_keeps_only_what_is_left() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut h = Harness::new("partial");
        let big = h.base.join("big");
        std::fs::write(big.join("extra.log"), vec![1u8; 200_000]).unwrap();
        h.view = View::new(scan::run(h.base.clone(), &Progress::default(), 2), None);
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(big.join("inner.bin")).unwrap();
        let (root_before, extra) = (h.view.tree.get(Tree::ROOT).size, h.view.tree.get(h.node("extra.log")).size);
        delete_permanently(&mut h, "big");

        let v = &h.view;
        assert!(v.tree.get(h.node("extra.log")).is_deleted() && !v.tree.get(h.node("big")).is_deleted());
        assert_eq!((v.tree.get(Tree::ROOT).size, v.tree.get(Tree::ROOT).files), (root_before - extra, 2));
        assert!(v.message.as_ref().unwrap().contains("1 Einträge"), "{:?}", v.message);
    }

    /// Applies watcher events until `done`.
    fn wait_for_watcher(h: &mut Harness, w: &Watcher, done: impl Fn(&View) -> bool) {
        let start = Instant::now();
        while !done(&h.view) {
            assert!(start.elapsed() < Duration::from_secs(10), "no update from the watcher");
            if let Some(b) = w.poll() {
                h.view.apply_external(&b);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn deleting_and_renaming_elsewhere_updates_the_list() {
        let mut h = Harness::new("watch");
        let w = Watcher::start(&h.base, h.ctx.clone()).unwrap();
        let (big, small) = (h.node("big"), h.node("small"));
        h.view.selected = small;

        std::fs::rename(h.base.join("big"), h.base.join("umbenannt")).unwrap();
        // A file that is replaced while saving still exists and must stay.
        std::fs::remove_file(h.base.join("umbenannt").join("inner.bin")).unwrap();
        std::fs::write(h.base.join("umbenannt").join("inner.bin"), b"new").unwrap();
        std::fs::remove_dir_all(h.base.join("small")).unwrap();
        wait_for_watcher(&mut h, &w, |v| v.tree.get(small).is_deleted());

        let v = &h.view;
        assert_eq!(&*v.tree.get(big).name, "umbenannt");
        assert_eq!((v.tree.get(Tree::ROOT).files, v.selected), (1, Tree::ROOT));
        assert_eq!(v.tree.get(Tree::ROOT).size, v.tree.get(big).size);
        let texts = h.frame(vec![]);
        assert!(find(&texts, "umbenannt").is_some() && find(&texts, "small").is_none());

        // After lost events, everything on screen is checked again.
        drop(w);
        let w = Watcher::start(&h.base, h.ctx.clone()).unwrap();
        w.check(h.view.paths_to_check());
        std::thread::sleep(Duration::from_millis(100));
        assert!(w.poll().unwrap().gone.is_empty());
        let start = Instant::now();
        drop(w);
        assert!(start.elapsed() < Duration::from_millis(90), "the watcher did not stop");
    }

    #[test]
    fn refresh_finds_new_files_and_keeps_the_view() {
        let mut h = Harness::new("refresh");
        let id = h.node("small") as usize;
        h.view.expanded[id] = true;
        (h.view.selected, h.view.tab, h.view.sort) = (h.node("small"), Tab::Treemap, SortBy::Name);
        std::fs::create_dir(h.base.join("aaa")).unwrap();
        std::fs::write(h.base.join("aaa").join("new.bin"), vec![1u8; 900_000]).unwrap();

        let keep = h.view.remember();
        h.view = View::new(scan::run(h.base.clone(), &Progress::default(), 2), None);
        h.view.restore(keep);

        let small = h.node("small");
        assert_eq!(h.view.tree.get(Tree::ROOT).files, 3);
        assert_eq!(h.view.selected, small);
        assert!(h.view.tab == Tab::Treemap && h.view.sort == SortBy::Name);
        let open: Vec<usize> = (0..h.view.expanded.len()).filter(|&i| h.view.expanded[i]).collect();
        assert_eq!(open, [0, small as usize]);
    }

    #[test]
    fn refresh_button_and_f5_ask_for_a_new_scan() {
        let mut h = Harness::new("button");
        let mut frame = |events: Vec<Event>| {
            let mut rescan = false;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1300.0, 800.0))),
                events,
                ..Default::default()
            };
            let out = h.ctx.run(input, |ctx| {
                rescan = egui::TopBottomPanel::top("summary").show(ctx, |ui| summary_bar(ui, &mut h.view)).inner;
            });
            let icon = out.shapes.iter().find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == "⟳" => Some(t.visual_bounding_rect().center()),
                _ => None,
            });
            (rescan, icon)
        };
        frame(vec![]);
        let (rescan, icon) = frame(vec![]);
        assert!(!rescan);
        let pos = icon.expect("no refresh icon");
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        frame(vec![Event::PointerMoved(pos)]);
        assert!(!frame(vec![button(true)]).0);
        assert!(frame(vec![button(false)]).0, "click ignored");
        assert!(!frame(vec![]).0);
        let f5 = Event::Key { key: egui::Key::F5, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        assert!(frame(vec![f5]).0, "F5 ignored");
    }

    #[test]
    fn remaining_time_follows_the_speed() {
        let mut eta = Eta::default();
        assert_eq!(eta.remaining(0.0), None);
        for i in 1..=10 {
            eta.update(i as f32, i as f32 * 0.02);
        }
        assert!((eta.remaining(0.2).unwrap() - 40.0).abs() < 1.0);
    }

    /// egui draws characters missing from its fonts as empty boxes.
    #[test]
    fn fonts_contain_every_character_used_in_the_ui() {
        let sources = [include_str!("app.rs"), include_str!("analysis.rs"), include_str!("format.rs"), include_str!("power.rs"), include_str!("update.rs")];
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let missing: std::collections::BTreeSet<char> = ctx.fonts(|f| {
                let font = FontId::proportional(13.0);
                sources.iter().flat_map(|s| s.chars()).filter(|c| !c.is_ascii() && !f.has_glyph(&font, *c)).collect()
            });
            assert!(missing.is_empty(), "missing: {missing:?}");
        });
    }
}
