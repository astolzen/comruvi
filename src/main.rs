#![cfg_attr(windows, windows_subsystem = "windows")]

mod file_drag;
mod meta_parsers;
mod meta_store;
mod ui_icons;
mod jpeg_thumb;
mod xmp_jpeg;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use arboard::Clipboard;
use eframe::egui::{self, ColorImage, Context as EguiContext, Image, ScrollArea, TextureHandle, TextureOptions, Vec2};
use meta_parsers::{default_parser_dir, load_parsers, read_metadata, Metadata, ParserConfig};
use meta_store::{
    default_metadata_db_path, default_thumbnail_folder, thumbnail_path_for,
    thumbnail_path_for_stamp, MetaStore, MetadataMode, ThumbnailMode,
};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

const THUMB_SIZE: u32 = 160;
/// From repo-root `VERSION` via `build.rs` (not `CARGO_PKG_VERSION`).
const APP_VERSION: &str = env!("COMRUVI_VERSION");
const CONFIG_VERSION: &str = env!("COMRUVI_CONFIG_VERSION");
const GITHUB_URL: &str = "https://github.com/astolzen/comruvi";
const INSTANCE_ID: &str = "comruvi-astolzen-single-instance";

/// How the process was started (CLI / file association / cold start).
struct LaunchRequest {
    folder: PathBuf,
    /// Image to select and show in the separate viewer (from "Open with" / double-click).
    open_image: Option<PathBuf>,
    /// When true, CLI/file-association wins over `config.lastfolder`.
    from_cli: bool,
}

fn main() -> eframe::Result<()> {
    let launch = parse_launch_request();

    // One UI process: further "Open with" invocations hand the path to the running app.
    let instance = single_instance::SingleInstance::new(INSTANCE_ID)
        .unwrap_or_else(|error| panic!("single-instance: {error}"));
    if !instance.is_single() {
        let handoff = launch
            .open_image
            .as_ref()
            .or(if launch.from_cli { Some(&launch.folder) } else { None });
        if let Some(path) = handoff {
            if let Err(error) = write_open_request(path) {
                // No console on Windows GUI builds; exit non-zero for diagnostics.
                let _ = error;
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_icon(app_icon_arc()),
        ..Default::default()
    };
    eframe::run_native(
        "comruvi",
        options,
        Box::new(move |cc| {
            start_open_request_watcher(cc.egui_ctx.clone());
            Ok(Box::new(App::new(launch, instance)))
        }),
    )
}

fn parse_launch_request() -> LaunchRequest {
    let fallback = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(raw) = std::env::args().nth(1) else {
        return LaunchRequest { folder: fallback, open_image: None, from_cli: false };
    };
    let path = PathBuf::from(&raw);
    let path = path.canonicalize().unwrap_or(path);
    if path.is_file() {
        let folder = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| fallback.clone());
        let open_image = is_image(&path).then_some(path);
        return LaunchRequest { folder, open_image, from_cli: true };
    }
    if path.is_dir() {
        return LaunchRequest { folder: path, open_image: None, from_cli: true };
    }
    // Path may not exist yet (rare); if it looks like an image, use the parent.
    if is_image(&path) {
        let folder = path.parent().map(Path::to_path_buf).unwrap_or(fallback);
        return LaunchRequest { folder, open_image: Some(path), from_cli: true };
    }
    LaunchRequest { folder: fallback, open_image: None, from_cli: true }
}

fn open_request_path() -> PathBuf {
    Config::path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("open-request")
}

fn write_open_request(path: &Path) -> Result<()> {
    let target = open_request_path();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension("tmp");
    fs::write(&tmp, path.to_string_lossy().as_bytes())?;
    fs::rename(&tmp, &target)?;
    Ok(())
}

fn take_open_request() -> Option<PathBuf> {
    let target = open_request_path();
    let contents = fs::read_to_string(&target).ok()?;
    let _ = fs::remove_file(&target);
    let path = PathBuf::from(contents.trim().trim_matches('"'));
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

fn start_open_request_watcher(ctx: EguiContext) {
    let watch_path = open_request_path();
    let _ = std::thread::Builder::new()
        .name("comruvi-open-request".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            if watch_path.is_file() {
                ctx.request_repaint();
            }
        });
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Rasterize `cv-ivon.svg` for textures and the window / taskbar icon.
fn load_app_icon_image() -> ColorImage {
    egui_extras::image::load_svg_bytes_with_size(
        include_bytes!("../cv-ivon.svg"),
        Some(egui::SizeHint::Size(256, 256)),
    )
    .expect("cv-ivon.svg must rasterize")
}

fn app_icon_arc() -> std::sync::Arc<egui::IconData> {
    use std::sync::OnceLock;
    static ICON: OnceLock<std::sync::Arc<egui::IconData>> = OnceLock::new();
    ICON.get_or_init(|| {
        let image = load_app_icon_image();
        std::sync::Arc::new(egui::IconData {
            rgba: image.as_raw().to_vec(),
            width: image.width() as u32,
            height: image.height() as u32,
        })
    })
    .clone()
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    name: String,
    /// From DirEntry metadata at scan time (avoids re-stat on network shares).
    mtime: u64,
    size: u64,
}

struct App {
    folder: PathBuf, tree_root: PathBuf,
    /// All images in the folder (unfiltered).
    all_entries: Vec<Entry>,
    /// Visible images after the active view filter.
    entries: Vec<Entry>,
    selected: Option<usize>, mode: Mode,
    show_tree: bool, show_info: bool, show_full_meta: bool,
    viewer_open: bool, about_open: bool, config_open: bool,
    thumb_textures: BTreeMap<PathBuf, TextureHandle>,
    image_texture: Option<TextureHandle>, about_icon: Option<TextureHandle>,
    metadata: Metadata, notice: Option<String>, config: Config,
    parsers: Vec<ParserConfig>,
    /// Last laid-out thumbnail grid column count (for Up/Down row navigation).
    thumb_columns: usize,
    /// Cap synchronous thumb→texture loads per frame so the UI stays responsive.
    thumb_loads_left: usize,
    /// Cached subdirectory listings for the folder tree (path → children).
    folder_children: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Manual expand/collapse overrides for tree nodes (true=open, false=closed).
    folder_open: BTreeMap<PathBuf, bool>,
    thumbnail_job: Option<BackgroundJob>,
    metadata_job: Option<BackgroundJob>,
    /// Background "what is missing?" scan so load_folder does not stat every file on the UI thread.
    cache_check_job: Option<CacheCheckJob>,
    film_view: ViewTransform, viewer_view: ViewTransform,
    /// When set, start an OS file drag after the UI pass (needs the eframe window handle).
    pending_file_drag: Option<PathBuf>,
    /// Scroll the selected thumb into view once (arrow / Home / End navigation only).
    scroll_selection_into_view: bool,
    /// Live folder watcher (non-recursive) for the current image folder.
    folder_watcher: Option<RecommendedWatcher>,
    folder_events: Option<Receiver<notify::Result<Event>>>,
    watched_folder: Option<PathBuf>,
    /// Debounce timer after filesystem events before rescanning images.
    folder_dirty_since: Option<Instant>,
    /// Holds the OS single-instance lock for the lifetime of the UI process.
    _instance: single_instance::SingleInstance,
    /// Image/folder to open once egui context is available (CLI / file association).
    pending_external_open: Option<PathBuf>,
    /// Active view filters (volltext phrase, …).
    view_filter: ViewFilter,
    /// Bumped on every folder load so stale background workers are ignored/cancelled.
    job_generation: Arc<AtomicU64>,
    /// File sidecars or SQLite — shared with background metadata/thumbnail jobs.
    meta_store: Arc<MetaStore>,
    /// Draft settings while the Config window is open.
    config_draft: Option<ConfigDraft>,
}

/// Editable copy of storage-related config fields for the Config dialog.
#[derive(Clone)]
struct ConfigDraft {
    metadata: MetadataMode,
    metadata_db: String,
    thumbnails: ThumbnailMode,
    thumbnail_folder: String,
}

#[derive(Default, Clone)]
struct ViewFilter {
    /// Contiguous phrase; empty means no full-text filter. Matching is case-insensitive.
    volltext: String,
    /// When set, only images with this LoRA marked active are shown.
    active_lora: Option<String>,
}

impl ViewFilter {
    fn is_active(&self) -> bool {
        !self.volltext.trim().is_empty() || self.active_lora.is_some()
    }

    fn reset(&mut self) {
        self.volltext.clear();
        self.active_lora = None;
    }
}
struct BackgroundJob {
    receiver: Receiver<bool>,
    completed: usize,
    total: usize,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
enum CacheCheckKind {
    Thumbs,
    Meta,
}

enum CacheCheckResult {
    Thumbs(Vec<PathBuf>),
    Meta(Vec<PathBuf>),
}

struct CacheCheckJob {
    kind: CacheCheckKind,
    receiver: Receiver<CacheCheckResult>,
    generation: u64,
    cancel: Arc<AtomicBool>,
}
#[derive(Default)]
struct ViewTransform { scale: Option<f32>, pan: Vec2 }
impl ViewTransform { fn reset(&mut self) { self.scale = None; self.pan = Vec2::ZERO; } }
#[derive(Clone, Copy, PartialEq)] enum Mode { Thumbnails, Filmstrip }

/// The deliberately small, dependency-free TOML representation keeps preferences
/// portable and readable at `~/.config/comruvi/config.toml`.
#[derive(Clone)]
struct Config {
    favorites: Vec<PathBuf>, lastfolder: Option<PathBuf>,
    thumbnailsize: String, fonttype: String, fontsize: u32, displaymode: String,
    parserdir: PathBuf,
    /// `files` (per-folder `.metadata`) or `db` (central SQLite).
    metadata: MetadataMode,
    /// SQLite path when `metadata = db` (ignored for `files`).
    metadata_db: PathBuf,
    /// `distributed` (per-folder `.thumbnails`) or `central`.
    thumbnails: ThumbnailMode,
    /// Root folder when `thumbnails = central`.
    thumbnail_folder: PathBuf,
}
impl Config {
    fn defaults() -> Self {
        Self {
            favorites: vec![], lastfolder: None, thumbnailsize: "160x160".into(), fonttype: "default".into(),
            fontsize: 14, displaymode: "dark".into(), parserdir: default_parser_dir(),
            metadata: MetadataMode::Db,
            metadata_db: default_metadata_db_path(),
            thumbnails: ThumbnailMode::Central,
            thumbnail_folder: default_thumbnail_folder(),
        }
    }
    fn path() -> PathBuf {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
            .join(".config").join("comruvi").join("config.toml")
    }
    fn load() -> Self {
        let mut config = Self::defaults();
        let Ok(contents) = fs::read_to_string(Self::path()) else { return config; };
        for line in contents.lines() {
            let Some((key, raw_value)) = line.split_once('=') else { continue; };
            let key = key.trim(); let value = raw_value.trim().trim_matches('"').replace("\\\\", "\\").replace("\\\"", "\"");
            match key {
                "lastfolder" => if !value.is_empty() { config.lastfolder = Some(PathBuf::from(value)); },
                "thumbnailsize" => config.thumbnailsize = value,
                "fonttype" => config.fonttype = value,
                "fontsize" => if let Ok(size) = value.parse() { config.fontsize = size; },
                "displaymode" => config.displaymode = value,
                "parserdir" => if !value.is_empty() { config.parserdir = PathBuf::from(value); },
                "metadata" => config.metadata = MetadataMode::parse(&value),
                "metadata_db" => if !value.is_empty() { config.metadata_db = PathBuf::from(value); },
                "thumbnails" => config.thumbnails = ThumbnailMode::parse(&value),
                "thumbnail_folder" => if !value.is_empty() { config.thumbnail_folder = PathBuf::from(value); },
                _ if key.starts_with("quick") && key[5..].parse::<usize>().is_ok_and(|index| index < 10) && !value.is_empty() => config.favorites.push(PathBuf::from(value)),
                _ => {}
            }
        }
        config.favorites.truncate(10);
        config
    }
    fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
        let quote = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
        let mut contents = format!(
            "version = {CONFIG_VERSION}\nthumbnailsize = \"{}\"\nfonttype = \"{}\"\nfontsize = {}\ndisplaymode = \"{}\"\nparserdir = \"{}\"\nmetadata = \"{}\"\nmetadata_db = \"{}\"\nthumbnails = \"{}\"\nthumbnail_folder = \"{}\"\n",
            quote(&self.thumbnailsize),
            quote(&self.fonttype),
            self.fontsize,
            quote(&self.displaymode),
            quote(&self.parserdir.to_string_lossy()),
            self.metadata.as_str(),
            quote(&self.metadata_db.to_string_lossy()),
            self.thumbnails.as_str(),
            quote(&self.thumbnail_folder.to_string_lossy()),
        );
        if let Some(folder) = &self.lastfolder { contents.push_str(&format!("lastfolder = \"{}\"\n", quote(&folder.to_string_lossy()))); }
        for (index, favorite) in self.favorites.iter().take(10).enumerate() { contents.push_str(&format!("quick{index} = \"{}\"\n", quote(&favorite.to_string_lossy()))); }
        fs::write(path, contents)?;
        Ok(())
    }

    fn thumb_path(&self, image: &Path) -> PathBuf {
        thumbnail_path_for(image, self.thumbnails, &self.thumbnail_folder)
    }

    fn thumb_path_for_entry(&self, entry: &Entry) -> PathBuf {
        thumbnail_path_for_stamp(
            &entry.path,
            self.thumbnails,
            &self.thumbnail_folder,
            entry.mtime,
            entry.size,
        )
    }

    fn to_draft(&self) -> ConfigDraft {
        ConfigDraft {
            metadata: self.metadata,
            metadata_db: self.metadata_db.to_string_lossy().into_owned(),
            thumbnails: self.thumbnails,
            thumbnail_folder: self.thumbnail_folder.to_string_lossy().into_owned(),
        }
    }
}

impl App {
    fn new(launch: LaunchRequest, instance: single_instance::SingleInstance) -> Self {
        let config = Config::load();
        // Drop a stale hand-off from a previous crash so we do not reopen it cold.
        let _ = fs::remove_file(open_request_path());
        let folder = if launch.from_cli {
            launch.folder
        } else {
            config
                .lastfolder
                .as_ref()
                .filter(|path| path.is_dir())
                .cloned()
                .unwrap_or(launch.folder)
        };
        let pending_external_open = launch.open_image.or_else(|| {
            // CLI folder-only: still switch into that folder (already applied above).
            None
        });
        let (parsers, parser_notice) = match load_parsers(&config.parserdir) {
            Ok(parsers) => (parsers, None),
            Err(error) => (Vec::new(), Some(format!("Could not load parsers: {error}"))),
        };
        let (meta_store, meta_notice) = match MetaStore::open(config.metadata, config.metadata_db.clone()) {
            Ok(store) => (Arc::new(store), None),
            Err(error) => {
                let fallback = Arc::new(
                    MetaStore::open(MetadataMode::Files, default_metadata_db_path())
                        .expect("files metadata backend cannot fail to open"),
                );
                (
                    fallback,
                    Some(format!("Metadata DB unavailable ({error}); using files backend")),
                )
            }
        };
        let notice = match (parser_notice, meta_notice) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let mut app = Self {
            tree_root: folder.clone(), folder,
            all_entries: vec![], entries: vec![], selected: None, mode: Mode::Thumbnails,
            show_tree: true, show_info: true, show_full_meta: false,
            viewer_open: false, about_open: false, config_open: false,
            thumb_textures: BTreeMap::new(),
            image_texture: None, about_icon: None, metadata: Metadata::default(), notice, config, parsers,
            thumb_columns: 1, thumb_loads_left: 0, folder_children: BTreeMap::new(), folder_open: BTreeMap::new(),
            thumbnail_job: None, metadata_job: None, cache_check_job: None,
            film_view: ViewTransform::default(), viewer_view: ViewTransform::default(),
            pending_file_drag: None, scroll_selection_into_view: false,
            folder_watcher: None, folder_events: None, watched_folder: None, folder_dirty_since: None,
            _instance: instance,
            pending_external_open,
            view_filter: ViewFilter::default(),
            job_generation: Arc::new(AtomicU64::new(0)),
            meta_store,
            config_draft: None,
        };
        app.load_folder();
        // Create/update the config on first launch as well, so every documented
        // placeholder has a stable default value.
        app.remember_folder();
        app
    }

    /// Open a folder or image from the shell / a second-instance hand-off.
    fn open_external_path(&mut self, path: PathBuf, ctx: &EguiContext) {
        let path = path.canonicalize().unwrap_or(path);
        if path.is_dir() {
            self.tree_root = path.clone();
            self.folder = path;
            self.mode = Mode::Thumbnails;
            self.viewer_open = false;
            self.load_folder();
            self.remember_folder();
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            return;
        }
        if !is_image(&path) {
            self.notice = Some(format!("Not a supported image: {}", path.display()));
            return;
        }
        let folder = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.folder.clone());
        let folder = folder.canonicalize().unwrap_or(folder);
        if !paths_equal(&self.folder, &folder) {
            self.tree_root = folder.clone();
            self.folder = folder;
            self.load_folder();
            self.remember_folder();
        }
        self.mode = Mode::Thumbnails;
        // Shell opens should show the image even if a view filter would hide it.
        if self.view_filter.is_active()
            && !self
                .entries
                .iter()
                .any(|entry| paths_equal(&entry.path, &path))
            && self
                .all_entries
                .iter()
                .any(|entry| paths_equal(&entry.path, &path))
        {
            self.reset_view_filter(ctx);
        }
        if let Some(index) = self.entries.iter().position(|entry| paths_equal(&entry.path, &path)) {
            if self.selected != Some(index) {
                self.select(index, ctx);
            } else if self.image_texture.is_none() {
                self.selected = None;
                self.select(index, ctx);
            }
            self.viewer_open = true;
            self.viewer_view.reset();
            self.scroll_selection_into_view = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        } else {
            self.notice = Some(format!("Image not found in folder: {}", path.display()));
        }
    }

    fn poll_open_requests(&mut self, ctx: &EguiContext) {
        if let Some(path) = self.pending_external_open.take() {
            self.open_external_path(path, ctx);
        }
        if let Some(path) = take_open_request() {
            self.open_external_path(path, ctx);
        }
    }

    fn load_folder(&mut self) {
        // Cancel in-flight workers from the previous folder. Dropping the Receiver
        // alone left them writing and spamming the directory watcher.
        self.cancel_background_jobs();
        // Keep ancestor tree listings warm on network shares; only refresh this folder.
        self.folder_children.remove(&self.folder);
        self.all_entries.clear();
        self.entries.clear();
        self.selected = None;
        self.image_texture = None;
        self.thumb_textures.clear();
        self.metadata = Metadata::default();
        self.all_entries = scan_images(&self.folder);
        self.apply_view_filter(None);
        self.watched_folder = None; // recreate watcher for the new folder on next frame
        self.folder_dirty_since = None;
        // Drain any pending watch events from the previous folder.
        if let Some(receiver) = &self.folder_events {
            while receiver.try_recv().is_ok() {}
        }
        // Do not stat every image on the UI thread — background cache check starts jobs.
        self.start_cache_check(CacheCheckKind::Thumbs);
    }

    fn cancel_background_jobs(&mut self) {
        if let Some(job) = &self.thumbnail_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.metadata_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.cache_check_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.thumbnail_job = None;
        self.metadata_job = None;
        self.cache_check_job = None;
        self.job_generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Rescan the current folder without wiping selection or cached thumbnails.
    fn refresh_entries(&mut self, ctx: &EguiContext) {
        let selected_path = self.selected_path();
        let new_entries = scan_images(&self.folder);
        if new_entries.len() == self.all_entries.len()
            && new_entries
                .iter()
                .zip(self.all_entries.iter())
                .all(|(a, b)| a.path == b.path)
        {
            return;
        }
        let keep: std::collections::BTreeSet<_> = new_entries.iter().map(|e| e.path.clone()).collect();
        self.thumb_textures.retain(|path, _| keep.contains(path));
        self.all_entries = new_entries;
        self.apply_view_filter(Some(ctx));
        if let Some(path) = selected_path {
            if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
                self.selected = Some(index);
            } else {
                self.selected = None;
                self.image_texture = None;
                self.metadata = Metadata::default();
            }
        }
        self.folder_children.remove(&self.folder);
        self.start_cache_check(CacheCheckKind::Thumbs);
        ctx.request_repaint();
    }

    fn apply_view_filter(&mut self, ctx: Option<&EguiContext>) {
        let selected_path = self.selected_path();
        let needle = self.view_filter.volltext.trim().to_ascii_lowercase();
        let active_lora = self.view_filter.active_lora.clone();
        let store = Arc::clone(&self.meta_store);
        self.entries = self
            .all_entries
            .iter()
            .filter(|entry| {
                if !needle.is_empty()
                    && !store.matches_volltext(&entry.path, &entry.name, &needle)
                {
                    return false;
                }
                if let Some(lora) = &active_lora {
                    if !store.has_active_lora(&entry.path, lora) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        if let Some(path) = selected_path {
            if let Some(index) = self
                .entries
                .iter()
                .position(|entry| paths_equal(&entry.path, &path))
            {
                self.selected = Some(index);
            } else if let Some(ctx) = ctx {
                if self.entries.is_empty() {
                    self.selected = None;
                    self.image_texture = None;
                    self.metadata = Metadata::default();
                    self.viewer_open = false;
                } else {
                    self.select(0, ctx);
                }
            } else {
                self.selected = None;
                self.image_texture = None;
                self.metadata = Metadata::default();
            }
        } else if self.selected.is_some() && self.selected.map(|i| i >= self.entries.len()).unwrap_or(false) {
            self.selected = None;
        }
    }

    fn reset_view_filter(&mut self, ctx: &EguiContext) {
        self.view_filter.reset();
        self.apply_view_filter(Some(ctx));
    }

    /// Watch the open folder for added/removed/renamed images (ignore cache dirs).
    fn ensure_folder_watch(&mut self, ctx: &EguiContext) {
        if self.watched_folder.as_ref() == Some(&self.folder) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let repaint = ctx.clone();
        let mut watcher = match notify::recommended_watcher(move |event| {
            let _ = sender.send(event);
            repaint.request_repaint();
        }) {
            Ok(watcher) => watcher,
            Err(error) => {
                self.notice = Some(format!("Folder watch unavailable: {error}"));
                self.folder_watcher = None;
                self.folder_events = None;
                self.watched_folder = Some(self.folder.clone());
                return;
            }
        };
        if let Err(error) = watcher.watch(&self.folder, RecursiveMode::NonRecursive) {
            self.notice = Some(format!("Could not watch {}: {error}", self.folder.display()));
            self.folder_watcher = None;
            self.folder_events = None;
            self.watched_folder = Some(self.folder.clone());
            return;
        }
        self.folder_watcher = Some(watcher);
        self.folder_events = Some(receiver);
        self.watched_folder = Some(self.folder.clone());
    }

    fn poll_folder_changes(&mut self, ctx: &EguiContext) {
        // While our own thumbnail/metadata workers run, their creates under
        // `.thumbnails` / `.metadata` (and parent-dir noise on Windows) would
        // otherwise trigger refresh_entries and fight the jobs — sometimes
        // leaving the UI with an empty image list until restart.
        let jobs_running = self.thumbnail_job.is_some()
            || self.metadata_job.is_some()
            || self.cache_check_job.is_some();
        if jobs_running {
            if let Some(receiver) = &self.folder_events {
                while receiver.try_recv().is_ok() {}
            }
            self.folder_dirty_since = None;
            return;
        }

        let watched = self.watched_folder.clone();
        let mut dirty = false;
        if let Some(receiver) = &self.folder_events {
            while let Ok(message) = receiver.try_recv() {
                if let Ok(event) = message {
                    if folder_event_relevant(&event, watched.as_deref()) {
                        dirty = true;
                    }
                }
            }
        }
        if dirty {
            self.folder_dirty_since = Some(Instant::now());
        }
        if let Some(since) = self.folder_dirty_since {
            if since.elapsed() >= Duration::from_millis(400) {
                self.folder_dirty_since = None;
                self.refresh_entries(ctx);
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }
    fn tree_children(&mut self, dir: &Path) -> Vec<PathBuf> {
        if let Some(children) = self.folder_children.get(dir) { return children.clone(); }
        // Prefer DirEntry::file_type() — on Windows this often avoids a second
        // GetFileAttributes per entry (critical on network shares with many JPGs).
        let mut children: Vec<_> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                if name == ".thumbnails" || name == ".metadata" {
                    return None;
                }
                let is_dir = entry
                    .file_type()
                    .map(|ft| ft.is_dir())
                    .unwrap_or_else(|_| entry.path().is_dir());
                is_dir.then(|| entry.path())
            })
            .collect();
        children.sort_by(|a, b| {
            let an = a.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            let bn = b.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            an.cmp(&bn)
        });
        self.folder_children.insert(dir.to_path_buf(), children.clone());
        children
    }
    fn select(&mut self, index: usize, ctx: &EguiContext) {
        if self.selected == Some(index) { return; }
        self.selected = Some(index); self.image_texture = None;
        self.film_view.reset(); self.viewer_view.reset();
        let path = self.entries[index].path.clone();
        self.metadata = self.load_selection_metadata(&path);
        // Full-res decode is expensive — only when Filmstrip/viewer actually need it.
        if self.mode == Mode::Filmstrip || self.viewer_open {
            self.reload_selected_texture(ctx);
        }
    }

    /// Prefer the metadata cache on the UI thread; re-parse only for Full meta or a miss.
    fn load_selection_metadata(&self, path: &Path) -> Metadata {
        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if self.show_full_meta {
            return read_metadata(path, &self.parsers)
                .unwrap_or_else(|e| Metadata::error(e.to_string()));
        }
        if !self.meta_store.is_stale(path) {
            if let Some(cached) = self.meta_store.load(path) {
                let mut fields = vec![("File".into(), file_name)];
                fields.extend(cached.fields);
                return Metadata {
                    fields,
                    raw: Vec::new(),
                    parser: cached.parser,
                };
            }
        }
        // During a background rebuild, do not re-parse on the UI thread (disk lock-up).
        if self.metadata_job.is_some() {
            return Metadata {
                fields: vec![
                    ("File".into(), file_name),
                    ("Status".into(), "Indexing metadata…".into()),
                ],
                raw: Vec::new(),
                parser: None,
            };
        }
        read_metadata(path, &self.parsers).unwrap_or_else(|e| Metadata::error(e.to_string()))
    }

    fn reload_selected_texture(&mut self, ctx: &EguiContext) {
        let Some(path) = self.selected_path() else {
            self.image_texture = None;
            return;
        };
        self.image_texture = load_display_image(&path, &self.meta_store)
            .ok()
            .map(|image| ctx.load_texture("full-image", image, TextureOptions::default()));
    }

    /// Lazily decode the selected full image when Filmstrip/viewer needs it.
    fn ensure_selected_texture(&mut self, ctx: &EguiContext) {
        if self.image_texture.is_some() || self.selected.is_none() {
            return;
        }
        self.reload_selected_texture(ctx);
    }

    /// Rotate the selected image by `steps_cw` quarter-turns (mod 4). Updates
    /// `.metadata` orientation and regenerates the thumbnail; original file untouched.
    fn rotate_selected(&mut self, steps_cw: u8, ctx: &EguiContext) {
        let Some(path) = self.selected_path() else { return; };
        let next = (self.meta_store.display_orientation(&path) + steps_cw) % 4;
        if let Err(error) = self.meta_store.set_orientation(&path, next) {
            self.notice = Some(format!("Could not save orientation: {error}"));
            return;
        }
        let thumb = self.config.thumb_path(&path);
        if let Err(error) = create_thumbnail(&path, &thumb, &self.meta_store) {
            self.notice = Some(format!("Could not update thumbnail: {error}"));
        }
        self.thumb_textures.remove(&path);
        self.film_view.reset();
        self.viewer_view.reset();
        self.reload_selected_texture(ctx);
        self.notice = Some(format!("Orientation {next} (0–3, 90° CW steps)"));
    }

    fn thumbnail(&mut self, entry: &Entry, ctx: &EguiContext) -> Option<TextureHandle> {
        if let Some(t) = self.thumb_textures.get(&entry.path) { return Some(t.clone()); }
        let thumb = self.config.thumb_path_for_entry(entry);
        // Missing thumbnails are generated by the worker, not on the UI thread.
        if !thumb.exists() { return None; }
        // Decode at most a few thumbs per frame; otherwise a large folder freezes
        // the UI even though creation itself runs on a background thread.
        if self.thumb_loads_left == 0 {
            ctx.request_repaint();
            return None;
        }
        self.thumb_loads_left -= 1;
        // Thumbnails are already orientation-baked PNGs — load pixels as-is.
        let image = load_raw_image(&thumb).ok()?;
        let texture = ctx.load_texture(format!("thumb-{}", entry.path.display()), image, TextureOptions::default());
        self.thumb_textures.insert(entry.path.clone(), texture.clone()); Some(texture)
    }
    fn recreate_thumbnails(&mut self) {
        if self.thumbnail_job.is_some() { return; }
        let paths: Vec<_> = self.all_entries.iter().map(|entry| entry.path.clone()).collect();
        self.start_thumbnail_job(paths, true);
    }
    fn recreate_metadata(&mut self) {
        if self.metadata_job.is_some() { return; }
        let paths: Vec<_> = self.all_entries.iter().map(|entry| entry.path.clone()).collect();
        self.start_metadata_job(paths);
    }
    fn queue_missing_thumbnails(&mut self) {
        if self.thumbnail_job.is_some() || self.cache_check_job.is_some() {
            return;
        }
        self.start_cache_check(CacheCheckKind::Thumbs);
    }
    fn queue_missing_metadata(&mut self) {
        if self.metadata_job.is_some()
            || self.thumbnail_job.is_some()
            || self.cache_check_job.is_some()
        {
            return;
        }
        self.start_cache_check(CacheCheckKind::Meta);
    }

    /// Scan for missing thumbs/meta off the UI thread (network stats are expensive).
    fn start_cache_check(&mut self, kind: CacheCheckKind) {
        if self.cache_check_job.is_some() {
            return;
        }
        match kind {
            CacheCheckKind::Thumbs if self.thumbnail_job.is_some() => return,
            CacheCheckKind::Meta
                if self.metadata_job.is_some() || self.thumbnail_job.is_some() =>
            {
                return;
            }
            _ => {}
        }
        let entries = self.all_entries.clone();
        if entries.is_empty() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let generation = self.job_generation.load(Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancel);
        let thumb_mode = self.config.thumbnails;
        let thumb_root = self.config.thumbnail_folder.clone();
        let store = Arc::clone(&self.meta_store);
        std::thread::spawn(move || {
            if cancel_flag.load(Ordering::Relaxed) {
                return;
            }
            match kind {
                CacheCheckKind::Thumbs => {
                    let missing: Vec<PathBuf> = entries
                        .iter()
                        .filter(|entry| {
                            let dest = thumbnail_path_for_stamp(
                                &entry.path,
                                thumb_mode,
                                &thumb_root,
                                entry.mtime,
                                entry.size,
                            );
                            !dest.exists()
                        })
                        .map(|entry| entry.path.clone())
                        .collect();
                    let _ = sender.send(CacheCheckResult::Thumbs(missing));
                }
                CacheCheckKind::Meta => {
                    let missing: Vec<PathBuf> = entries
                        .iter()
                        .filter(|entry| {
                            store.is_stale_with_stamp(&entry.path, entry.mtime, entry.size)
                        })
                        .map(|entry| entry.path.clone())
                        .collect();
                    let _ = sender.send(CacheCheckResult::Meta(missing));
                }
            }
        });
        self.cache_check_job = Some(CacheCheckJob {
            kind,
            receiver,
            generation,
            cancel,
        });
        self.notice = Some(match kind {
            CacheCheckKind::Thumbs => "Checking thumbnails…".into(),
            CacheCheckKind::Meta => "Checking metadata…".into(),
        });
    }
    fn start_thumbnail_job(&mut self, paths: Vec<PathBuf>, clear_all_textures: bool) {
        let total = paths.len();
        if total == 0 { return; }
        let (sender, receiver) = mpsc::channel();
        let job_paths = paths.clone();
        let generation = self.job_generation.load(Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancel);
        let store = Arc::clone(&self.meta_store);
        let thumb_mode = self.config.thumbnails;
        let thumb_root = self.config.thumbnail_folder.clone();
        std::thread::spawn(move || {
            for path in job_paths {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let dest = thumbnail_path_for(&path, thumb_mode, &thumb_root);
                let succeeded = create_thumbnail(&path, &dest, &store).is_ok();
                if sender.send(succeeded).is_err() {
                    break;
                }
            }
        });
        if clear_all_textures {
            self.thumb_textures.clear();
        } else {
            for path in &paths { self.thumb_textures.remove(path); }
        }
        self.thumbnail_job = Some(BackgroundJob {
            receiver,
            completed: 0,
            total,
            generation,
            cancel,
        });
        self.refresh_job_notice();
    }

    fn open_config_dialog(&mut self) {
        self.config_draft = Some(self.config.to_draft());
        self.config_open = true;
    }

    /// Apply Config dialog values: save TOML, reopen metadata store if needed, refresh caches.
    fn apply_config_draft(&mut self, draft: ConfigDraft) -> Result<()> {
        let meta_changed = draft.metadata != self.config.metadata
            || PathBuf::from(draft.metadata_db.trim()) != self.config.metadata_db;
        let thumb_changed = draft.thumbnails != self.config.thumbnails
            || PathBuf::from(draft.thumbnail_folder.trim()) != self.config.thumbnail_folder;

        self.config.metadata = draft.metadata;
        self.config.metadata_db = PathBuf::from(draft.metadata_db.trim());
        if self.config.metadata_db.as_os_str().is_empty() {
            self.config.metadata_db = default_metadata_db_path();
        }
        self.config.thumbnails = draft.thumbnails;
        self.config.thumbnail_folder = PathBuf::from(draft.thumbnail_folder.trim());
        if self.config.thumbnail_folder.as_os_str().is_empty() {
            self.config.thumbnail_folder = default_thumbnail_folder();
        }
        self.config.save()?;

        if meta_changed {
            match MetaStore::open(self.config.metadata, self.config.metadata_db.clone()) {
                Ok(store) => {
                    self.meta_store = Arc::new(store);
                    self.queue_missing_metadata();
                }
                Err(error) => {
                    self.notice = Some(format!("Could not open metadata store: {error}"));
                    return Err(error);
                }
            }
        }
        if thumb_changed {
            if self.config.thumbnails == ThumbnailMode::Central {
                let _ = fs::create_dir_all(&self.config.thumbnail_folder);
            }
            self.thumb_textures.clear();
            self.queue_missing_thumbnails();
        }
        self.notice = Some("Config saved".into());
        Ok(())
    }

    fn start_metadata_job(&mut self, paths: Vec<PathBuf>) {
        let total = paths.len();
        if total == 0 { return; }
        let (sender, receiver) = mpsc::channel();
        let job_paths = paths;
        let parsers = self.parsers.clone();
        let generation = self.job_generation.load(Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancel);
        let store = Arc::clone(&self.meta_store);
        std::thread::spawn(move || {
            for path in job_paths {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let succeeded = store.write_image_cache(&path, &parsers).is_ok();
                if sender.send(succeeded).is_err() {
                    break;
                }
            }
        });
        self.metadata_job = Some(BackgroundJob {
            receiver,
            completed: 0,
            total,
            generation,
            cancel,
        });
        self.refresh_job_notice();
    }
    fn navigate(&mut self, direction: isize, ctx: &EguiContext) {
        if self.entries.is_empty() { return; }
        let current = self.selected.unwrap_or(0) as isize;
        let last = self.entries.len() as isize - 1;
        let target = (current + direction).clamp(0, last) as usize;
        self.jump_to(target, ctx);
    }
    fn jump_to(&mut self, index: usize, ctx: &EguiContext) {
        if index >= self.entries.len() { return; }
        if self.selected != Some(index) { self.select(index, ctx); }
        self.scroll_selection_into_view = true;
    }
    fn jump_home(&mut self, ctx: &EguiContext) { self.jump_to(0, ctx); }
    fn jump_end(&mut self, ctx: &EguiContext) {
        if self.entries.is_empty() { return; }
        self.jump_to(self.entries.len() - 1, ctx);
    }
    fn remember_folder(&mut self) {
        self.config.lastfolder = Some(self.folder.clone());
        if let Err(error) = self.config.save() { self.notice = Some(format!("Could not save config: {error}")); }
    }
    fn add_favorite(&mut self, path: PathBuf) {
        if self.config.favorites.iter().any(|favorite| favorite == &path) { self.notice = Some("That folder is already a favorite.".into()); return; }
        if self.config.favorites.len() == 10 { self.notice = Some("Favorites are limited to 10 folders.".into()); return; }
        self.config.favorites.push(path);
        if let Err(error) = self.config.save() { self.notice = Some(format!("Could not save config: {error}")); }
    }
    fn go_up(&mut self) {
        let Some(parent) = self.folder.parent().map(Path::to_path_buf) else { return; };
        // Keep the parent expanded so its subfolders stay clickable after going up.
        self.folder_open.insert(parent.clone(), true);
        if self.folder == self.tree_root || !parent.starts_with(&self.tree_root) {
            self.tree_root = parent.clone();
        }
        self.folder = parent;
        self.load_folder();
        self.remember_folder();
    }
    fn poll_background_jobs(&mut self) {
        let current_gen = self.job_generation.load(Ordering::Relaxed);
        let mut thumb_done = false;
        let mut meta_done = false;

        // Drop jobs cancelled by a folder switch (generation mismatch).
        if self
            .thumbnail_job
            .as_ref()
            .is_some_and(|job| job.generation != current_gen)
        {
            if let Some(job) = &self.thumbnail_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
            self.thumbnail_job = None;
        }
        if self
            .metadata_job
            .as_ref()
            .is_some_and(|job| job.generation != current_gen)
        {
            if let Some(job) = &self.metadata_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
            self.metadata_job = None;
        }
        if self
            .cache_check_job
            .as_ref()
            .is_some_and(|job| job.generation != current_gen)
        {
            if let Some(job) = &self.cache_check_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
            self.cache_check_job = None;
        }

        if let Some(job) = &mut self.thumbnail_job {
            while job.receiver.try_recv().is_ok() {
                job.completed += 1;
            }
            if job.completed >= job.total || job.cancel.load(Ordering::Relaxed) {
                thumb_done = true;
            }
        }
        if let Some(job) = &mut self.metadata_job {
            while job.receiver.try_recv().is_ok() {
                job.completed += 1;
            }
            if job.completed >= job.total || job.cancel.load(Ordering::Relaxed) {
                meta_done = true;
            }
        }

        let cache_result = self
            .cache_check_job
            .as_ref()
            .and_then(|job| job.receiver.try_recv().ok());
        if let Some(result) = cache_result {
            let cancelled = self
                .cache_check_job
                .as_ref()
                .is_some_and(|job| job.cancel.load(Ordering::Relaxed));
            self.cache_check_job = None;
            if !cancelled {
                match result {
                    CacheCheckResult::Thumbs(paths) => {
                        if paths.is_empty() {
                            self.start_cache_check(CacheCheckKind::Meta);
                        } else {
                            self.start_thumbnail_job(paths, false);
                        }
                    }
                    CacheCheckResult::Meta(paths) => {
                        if paths.is_empty() {
                            if self.notice.as_deref() == Some("Checking metadata…")
                                || self.notice.as_deref() == Some("Checking thumbnails…")
                            {
                                self.notice = None;
                            }
                        } else {
                            self.start_metadata_job(paths);
                        }
                    }
                }
            }
        }

        if thumb_done {
            let cancelled = self
                .thumbnail_job
                .as_ref()
                .is_some_and(|job| job.cancel.load(Ordering::Relaxed));
            let total = self.thumbnail_job.as_ref().map(|j| j.total).unwrap_or(0);
            self.thumbnail_job = None;
            if !cancelled {
                self.notice = Some(format!("Thumbnail update finished ({total} images)."));
                // Metadata waits for thumbs so both don't thrash disk/DB together.
                self.start_cache_check(CacheCheckKind::Meta);
            }
        }
        if meta_done {
            let cancelled = self
                .metadata_job
                .as_ref()
                .is_some_and(|job| job.cancel.load(Ordering::Relaxed));
            let total = self.metadata_job.as_ref().map(|j| j.total).unwrap_or(0);
            self.metadata_job = None;
            if !cancelled {
                self.notice = Some(format!("Metadata cache update finished ({total} images)."));
                // New sidecars may change which images match the active filter.
                self.apply_view_filter(None);
                self.start_cache_check(CacheCheckKind::Meta);
            }
        }
        if self.thumbnail_job.is_some()
            || self.metadata_job.is_some()
            || self.cache_check_job.is_some()
        {
            self.refresh_job_notice();
        }
    }

    fn refresh_job_notice(&mut self) {
        let mut parts = Vec::new();
        if let Some(job) = &self.cache_check_job {
            parts.push(match job.kind {
                CacheCheckKind::Thumbs => "Checking thumbnails".into(),
                CacheCheckKind::Meta => "Checking metadata".into(),
            });
        }
        if let Some(job) = &self.thumbnail_job {
            parts.push(format!("Thumbnails ({}/{})", job.completed, job.total));
        }
        if let Some(job) = &self.metadata_job {
            parts.push(format!("Metadata ({}/{})", job.completed, job.total));
        }
        if !parts.is_empty() {
            self.notice = Some(format!("Creating/updating {}", parts.join(" · ")));
        }
    }
    fn selected_path(&self) -> Option<PathBuf> {
        self.selected.and_then(|index| self.entries.get(index).map(|entry| entry.path.clone()))
    }
    /// Queue an OS file drag (drop into ComfyUI to open a tab with embedded workflow).
    fn queue_file_drag(&mut self, path: PathBuf) {
        self.pending_file_drag = Some(path);
    }

    fn run_pending_file_drag(&mut self, frame: &eframe::Frame) {
        let Some(path) = self.pending_file_drag.take() else { return; };
        match file_drag::drag_file(frame, &path) {
            // start_drag blocks until drop/cancel; success means the OS drag loop ran.
            Ok(()) => self.notice = Some("If you dropped on ComfyUI, a new tab with the workflow should open.".into()),
            Err(error) => self.notice = Some(error),
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &EguiContext, frame: &mut eframe::Frame) {
        // Stop disk-heavy workers immediately so the window can close while jobs were running.
        if ctx.input(|input| input.viewport().close_requested()) {
            self.cancel_background_jobs();
        }
        self.thumb_loads_left = 4;
        self.poll_open_requests(ctx);
        self.ensure_folder_watch(ctx);
        self.poll_folder_changes(ctx);
        self.poll_background_jobs();
        if self.thumbnail_job.is_some()
            || self.metadata_job.is_some()
            || self.cache_check_job.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Left/Right move the selection in both modes. Up/Down move by grid row
        // in Thumbnails only — Filmstrip keeps those keys for zoom.
        // Home/End jump to first/last. Arrow/Home/End also scroll the selection into view.
        if ctx.input(|input| input.key_pressed(egui::Key::ArrowLeft)) { self.navigate(-1, ctx); }
        if ctx.input(|input| input.key_pressed(egui::Key::ArrowRight)) { self.navigate(1, ctx); }
        if ctx.input(|input| input.key_pressed(egui::Key::Home)) { self.jump_home(ctx); }
        if ctx.input(|input| input.key_pressed(egui::Key::End)) { self.jump_end(ctx); }
        if self.mode == Mode::Thumbnails {
            let step = self.thumb_columns.max(1) as isize;
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowUp)) { self.navigate(-step, ctx); }
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowDown)) { self.navigate(step, ctx); }
        }
        // 3 = 90° CW, 2 = 90° CCW — filmstrip main view or separate viewer only.
        // Skip while a text field (e.g. Filter) wants the keyboard.
        if !ctx.wants_keyboard_input() && (self.mode == Mode::Filmstrip || self.viewer_open) {
            if ctx.input(|input| input.key_pressed(egui::Key::Num3)) {
                self.rotate_selected(1, ctx);
            }
            if ctx.input(|input| input.key_pressed(egui::Key::Num2)) {
                self.rotate_selected(3, ctx);
            }
        }
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui_icons::icon_text_button(ui, ui_icons::Icon::FolderOpen, "Open folder").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        self.tree_root = p.clone();
                        self.folder = p;
                        self.load_folder();
                        self.remember_folder();
                    }
                }
                if ui_icons::icon_text_button(ui, ui_icons::Icon::ArrowUp, "Up")
                    .on_hover_text("Go to parent folder")
                    .clicked()
                {
                    self.go_up();
                }
                ui.menu_button("Recreate", |ui| {
                    let thumbs_busy = self.thumbnail_job.is_some();
                    let meta_busy = self.metadata_job.is_some();
                    if ui
                        .add_enabled(!thumbs_busy, egui::Button::new("Thumbnails"))
                        .on_hover_text(match self.config.thumbnails {
                            ThumbnailMode::Distributed => {
                                "Rebuild .thumbnails for every image in this folder".into()
                            }
                            ThumbnailMode::Central => format!(
                                "Rebuild central thumbnails under {}",
                                self.config.thumbnail_folder.display()
                            ),
                        })
                        .clicked()
                    {
                        self.recreate_thumbnails();
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(!meta_busy, egui::Button::new("Metadata"))
                        .on_hover_text(match self.meta_store.mode() {
                            MetadataMode::Files => {
                                "Rebuild .metadata/*.json sidecars for every image in this folder".into()
                            }
                            MetadataMode::Db => format!(
                                "Rebuild metadata rows in {} for every image in this folder",
                                self.meta_store.db_path().display()
                            ),
                        })
                        .clicked()
                    {
                        self.recreate_metadata();
                        ui.close_menu();
                    }
                });
                {
                    let filter_active = self.view_filter.is_active();
                    let mut filter_changed = false;
                    let filter_button = egui::Button::new("Filter").selected(filter_active);
                    egui::menu::menu_custom_button(ui, filter_button, |ui| {
                        if ui
                            .add_enabled(filter_active, egui::Button::new("reset"))
                            .on_hover_text("Clear all view filters")
                            .clicked()
                        {
                            self.view_filter.reset();
                            filter_changed = true;
                            ui.close_menu();
                        }
                        if let Some(lora) = &self.view_filter.active_lora {
                            ui.label(
                                egui::RichText::new(format!("LoRA (active): {lora}")).small(),
                            );
                        }
                        ui.separator();
                        ui.label("full text");
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.view_filter.volltext)
                                .desired_width(220.0)
                                .hint_text("blue eyes"),
                        );
                        if edit.changed() {
                            filter_changed = true;
                        }
                        if filter_active {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} / {} images",
                                    self.entries.len(),
                                    self.all_entries.len()
                                ))
                                .small()
                                .weak(),
                            );
                        }
                    });
                    if filter_changed {
                        self.apply_view_filter(Some(ctx));
                    }
                }
                ui.separator();
                ui.checkbox(&mut self.show_tree, "Folders");
                ui.checkbox(&mut self.show_info, "Info");
                let full_meta_toggle = ui
                    .checkbox(&mut self.show_full_meta, "Full meta")
                    .on_hover_text("Show raw embedded metadata (EXIF / XMP / PNG) for parser authoring");
                if full_meta_toggle.changed() && self.show_full_meta {
                    if let Some(path) = self.selected_path() {
                        self.metadata = read_metadata(&path, &self.parsers)
                            .unwrap_or_else(|e| Metadata::error(e.to_string()));
                    }
                }
                ui.separator();
                let prev_mode = self.mode;
                ui.selectable_value(&mut self.mode, Mode::Thumbnails, "Thumbnails");
                ui.selectable_value(&mut self.mode, Mode::Filmstrip, "Filmstrip");
                if self.mode == Mode::Filmstrip && prev_mode != Mode::Filmstrip {
                    self.ensure_selected_texture(ctx);
                }
                if self.mode == Mode::Filmstrip {
                    let zoom = match self.film_view.scale {
                        Some(scale) => format!("Zoom: {:.0}%", scale * 100.0),
                        None => "Zoom: Fit".into(),
                    };
                    ui.separator();
                    ui.label(zoom);
                }
                if self.thumbnail_job.is_some()
                    || self.metadata_job.is_some()
                    || self.cache_check_job.is_some()
                {
                    ui.add(egui::Spinner::new());
                }
                if let Some(n) = &self.notice { ui.label(n); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("About").clicked() { self.about_open = true; }
                    if ui.button("Config").clicked() { self.open_config_dialog(); }
                });
            });
        });
        if self.show_tree {
            let root = self.tree_root.clone();
            let mut changed = false;
            egui::SidePanel::left("folders")
                .resizable(true)
                .default_width(210.0)
                // Long folder names must not set the panel min width (same idea as Info).
                .width_range(120.0..=480.0)
                .show(ctx, |ui| {
                // Lock layout width so child widgets cannot expand the side panel.
                let panel_w = ui.available_width();
                ui.set_width(panel_w);
                ui.set_max_width(panel_w);
                // Horizontal rows default to Extend; truncate so names never widen the panel.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.heading("Folders");
                // Reserve a fixed favorites block so the tree ScrollArea owns its
                // hover rect (otherwise the unbounded favorites scroller steals the wheel).
                let favorites_block = 150.0_f32;
                let tree_height = (ui.available_height() - favorites_block).max(100.0);
                ScrollArea::vertical()
                    .id_salt("folder_tree_scroll")
                    .max_height(tree_height)
                    .min_scrolled_height(tree_height)
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        folder_tree(ui, self, &root, &mut changed);
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Favorite places").strong());
                    if ui_icons::icon_button(ui, ui_icons::Icon::Plus)
                        .on_hover_text("Add favorite folder")
                        .clicked()
                    {
                        if let Some(path) = rfd::FileDialog::new().pick_folder() {
                            self.add_favorite(path);
                        }
                    }
                });
                let favorites_height = (ui.available_height()).max(60.0);
                ScrollArea::vertical()
                    .id_salt("favorites_scroll")
                    .max_height(favorites_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut remove = None;
                        let favorites = self.config.favorites.clone();
                        for (index, favorite) in favorites.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                let close_w = ui.spacing().interact_size.y.min(22.0);
                                let name_w = (ui.available_width()
                                    - close_w
                                    - ui.spacing().item_spacing.x)
                                    .max(40.0);
                                let name = favorite
                                    .file_name()
                                    .unwrap_or_else(|| favorite.as_os_str())
                                    .to_string_lossy();
                                // Fixed-width slot so Truncate sees a real width; close stays visible.
                                ui.allocate_ui_with_layout(
                                    egui::vec2(name_w, ui.spacing().interact_size.y),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.style_mut().wrap_mode =
                                            Some(egui::TextWrapMode::Truncate);
                                        if ui
                                            .selectable_label(self.folder == *favorite, name)
                                            .clicked()
                                        {
                                            self.tree_root = favorite.clone();
                                            self.folder = favorite.clone();
                                            self.folder_open.insert(favorite.clone(), true);
                                            changed = true;
                                        }
                                    },
                                );
                                if ui_icons::icon_button(ui, ui_icons::Icon::Close)
                                    .on_hover_text("Remove favorite")
                                    .clicked()
                                {
                                    remove = Some(index);
                                }
                            });
                        }
                        if let Some(index) = remove { self.config.favorites.remove(index); if let Err(error) = self.config.save() { self.notice = Some(format!("Could not save config: {error}")); } }
                    });
            });
            if changed { self.load_folder(); self.remember_folder(); }
        }
        if self.show_info || self.show_full_meta {
            let width = if self.show_full_meta { 420.0 } else { 330.0 };
            egui::SidePanel::right("metadata")
                .resizable(true)
                .default_width(width)
                // Content (long JSON) must not widen the panel into the gallery.
                .width_range(240.0..=560.0)
                .show(ctx, |ui| {
                    // Lock layout width so child widgets cannot expand the side panel.
                    let panel_w = ui.available_width();
                    ui.set_width(panel_w);
                    ui.set_max_width(panel_w);
                    if self.show_info && self.show_full_meta {
                        info_full_meta_split(ui, self, ctx);
                    } else if self.show_info {
                        metadata_ui(ui, self, ctx);
                    } else {
                        full_meta_ui(ui, self);
                    }
                });
        }
        egui::CentralPanel::default().show(ctx, |ui| match self.mode { Mode::Thumbnails => thumbnails_ui(ui, self, ctx), Mode::Filmstrip => filmstrip_ui(ui, self, ctx) });
        if self.viewer_open { viewer_ui(ctx, self); }
        if self.about_open { about_ui(ctx, self); }
        if self.config_open { config_ui(ctx, self); }
        // OS drag blocks; run after the egui pass so we still have a valid window handle.
        self.run_pending_file_drag(frame);
    }
}

/// Folder tree with selection separated from expand/collapse.
/// Clicking the name opens that folder; chevron icons only toggle children.
fn folder_tree(ui: &mut egui::Ui, app: &mut App, dir: &Path, changed: &mut bool) {
    let name = dir.file_name().unwrap_or_else(|| dir.as_os_str()).to_string_lossy().to_string();
    let is_selected = dir == app.folder;
    let on_path = app.folder.starts_with(dir);
    let children = app.tree_children(dir);
    let has_children = !children.is_empty();

    // Ancestors of the active folder stay open so the user can navigate back down.
    let open = if on_path && !is_selected {
        true
    } else if let Some(forced) = app.folder_open.get(dir).copied() {
        forced
    } else {
        on_path
    };

    ui.horizontal(|ui| {
        // Keep Truncate even if a parent ScrollArea resets wrap_mode; Extend would
        // make long names dictate the SidePanel width and block shrinking.
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        if has_children {
            let chevron = if open { ui_icons::Icon::ChevronDown } else { ui_icons::Icon::ChevronRight };
            if ui_icons::icon_button(ui, chevron).clicked() {
                app.folder_open.insert(dir.to_path_buf(), !open);
            }
        } else {
            ui.add_space(ui.spacing().interact_size.y.min(22.0));
        }
        let label = if is_selected {
            egui::RichText::new(name).background_color(ui.visuals().selection.bg_fill).color(ui.visuals().selection.stroke.color)
        } else {
            egui::RichText::new(name)
        };
        if ui.selectable_label(is_selected, label).clicked() {
            if dir != app.folder {
                app.folder = dir.to_path_buf();
                app.folder_open.insert(dir.to_path_buf(), true);
                *changed = true;
            }
        }
    });

    if has_children && open {
        let children = children.clone();
        ui.indent(egui::Id::new(("folder-indent", dir.to_path_buf())), |ui| {
            for child in children {
                folder_tree(ui, app, &child, changed);
            }
        });
    }
}

fn thumbnails_ui(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    ui.heading(app.folder.display().to_string());
    if app.view_filter.is_active() {
        ui.label(format!(
            "{} of {} image(s) · double-click to open viewer · Shift+drag into ComfyUI",
            app.entries.len(),
            app.all_entries.len()
        ));
        if app.entries.is_empty() && !app.all_entries.is_empty() {
            ui.colored_label(
                egui::Color32::from_rgb(200, 140, 40),
                "Active filter hides all images in this folder — use Filter → reset to show them.",
            );
        }
    } else {
        ui.label(format!(
            "{} image(s) · double-click to open viewer · Shift+drag into ComfyUI",
            app.entries.len()
        ));
    }
    let width = ui.available_width(); let columns = (width / 184.0).max(1.0) as usize;
    app.thumb_columns = columns;
    let scroll_selected = app.scroll_selection_into_view;
    ScrollArea::vertical().show(ui, |ui| {
        egui::Grid::new("thumb-grid").spacing([18.0, 14.0]).show(ui, |ui| {
            for i in 0..app.entries.len() {
                let entry = app.entries[i].clone();
                let texture = app.thumbnail(&entry, ctx);
                ui.vertical(|ui| {
                    let r = if let Some(t) = texture {
                        ui.add(
                            egui::ImageButton::new(Image::new(&t).fit_to_exact_size(Vec2::splat(160.0)))
                                .selected(app.selected == Some(i))
                                .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text("Shift+drag into ComfyUI to open the embedded workflow")
                    } else {
                        ui.add(egui::Button::new("...").sense(egui::Sense::click_and_drag()))
                    };
                    if r.clicked() { app.select(i, ctx); }
                    if r.double_clicked() { app.viewer_open = true; }
                    let shift = ui.input(|input| input.modifiers.shift);
                    if shift && r.drag_started() {
                        app.select(i, ctx);
                        app.queue_file_drag(entry.path.clone());
                    }
                    if scroll_selected && app.selected == Some(i) {
                        r.scroll_to_me(Some(egui::Align::Center));
                    }
                    ui.label(egui::RichText::new(entry.name).small());
                });
                if (i + 1) % columns == 0 { ui.end_row(); }
            }
        });
    });
    if scroll_selected { app.scroll_selection_into_view = false; }
}

fn filmstrip_ui(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    if app.selected.is_none() && !app.entries.is_empty() { app.select(0, ctx); }
    app.ensure_selected_texture(ctx);
    let image_height = (ui.available_height() - 195.0).max(100.0);
    if let Some(t) = &app.image_texture {
        if zoomable_image(ui, t, &mut app.film_view, Vec2::new(ui.available_width(), image_height), true) {
            if let Some(path) = app.selected_path() { app.queue_file_drag(path); }
        }
    } else {
        ui.allocate_ui(Vec2::new(ui.available_width(), image_height), |ui| {
            ui.centered_and_justified(|ui| { ui.label("Select an image"); });
        });
    }
    ui.separator();
    let scroll_selected = app.scroll_selection_into_view;
    ScrollArea::horizontal().show(ui, |ui| {
        ui.horizontal(|ui| {
            for i in 0..app.entries.len() {
                let entry = app.entries[i].clone();
                if let Some(t) = app.thumbnail(&entry, ctx) {
                    let r = ui.add(
                        egui::ImageButton::new(Image::new(&t).fit_to_exact_size(Vec2::splat(110.0)))
                            .selected(app.selected == Some(i))
                            .sense(egui::Sense::click_and_drag()),
                    )
                    .on_hover_text("Shift+drag into ComfyUI");
                    if r.clicked() { app.select(i, ctx); }
                    if r.double_clicked() { app.viewer_open = true; }
                    let shift = ui.input(|input| input.modifiers.shift);
                    if shift && r.drag_started() {
                        app.select(i, ctx);
                        app.queue_file_drag(entry.path.clone());
                    }
                    if scroll_selected && app.selected == Some(i) {
                        r.scroll_to_me(Some(egui::Align::Center));
                    }
                }
            }
        });
    });
    if scroll_selected { app.scroll_selection_into_view = false; }
}

fn viewer_ui(ctx: &EguiContext, app: &mut App) {
    app.ensure_selected_texture(ctx);
    let mut close_requested = false;
    let mut start_file_drag = false;
    let mut rotate_cw = false;
    let mut rotate_ccw = false;
    let viewer_title = app
        .selected_path()
        .and_then(|path| {
            path.file_name()
                .map(|name| format!("comruvi — {}", name.to_string_lossy()))
        })
        .unwrap_or_else(|| "comruvi — viewer".into());
    ctx.show_viewport_immediate(
        egui::ViewportId::from_hash_of("separate-viewer"),
        egui::ViewportBuilder::default()
            .with_title(viewer_title)
            .with_inner_size([1000.0, 750.0]),
        |viewer_ctx, _| {
            close_requested = viewer_ctx.input(|input| input.viewport().close_requested());
            // Keys land on this viewport when it has focus — not the main window.
            if !viewer_ctx.wants_keyboard_input() {
                rotate_cw = viewer_ctx.input(|input| input.key_pressed(egui::Key::Num3));
                rotate_ccw = viewer_ctx.input(|input| input.key_pressed(egui::Key::Num2));
            }
            let texture = app.image_texture.clone();
            egui::CentralPanel::default().show(viewer_ctx, |ui| {
                if let Some(t) = &texture {
                    if zoomable_image(ui, t, &mut app.viewer_view, ui.available_size(), true) {
                        start_file_drag = true;
                    }
                } else {
                    ui.label("Select an image in the main window.");
                }
            });
        },
    );
    // Apply after the viewport callback so we can reload textures on the root ctx.
    if rotate_cw {
        app.rotate_selected(1, ctx);
    } else if rotate_ccw {
        app.rotate_selected(3, ctx);
    }
    if start_file_drag {
        if let Some(path) = app.selected_path() { app.queue_file_drag(path); }
    }
    if close_requested { app.viewer_open = false; }
}

fn about_ui(ctx: &EguiContext, app: &mut App) {
    if app.about_icon.is_none() {
        let image = load_app_icon_image();
        app.about_icon = Some(ctx.load_texture("about-icon", image, TextureOptions::LINEAR));
    }
    let icon = app.about_icon.clone();
    let mut close_requested = false;
    ctx.show_viewport_immediate(
        egui::ViewportId::from_hash_of("about-window"),
        egui::ViewportBuilder::default()
            .with_title("About comruvi")
            .with_inner_size([360.0, 320.0])
            .with_resizable(false)
            .with_icon(app_icon_arc()),
        |about_ctx, _| {
            close_requested = about_ctx.input(|input| input.viewport().close_requested());
            egui::CentralPanel::default().show(about_ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    if let Some(texture) = &icon {
                        ui.add(Image::new(texture).fit_to_exact_size(Vec2::splat(96.0)));
                    }
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("Comruvi").strong().size(32.0));
                    ui.add_space(6.0);
                    ui.label(format!("Version {APP_VERSION} beta"));
                    ui.add_space(12.0);
                    ui.hyperlink_to("github.com/astolzen/comruvi", GITHUB_URL);
                });
            });
        },
    );
    if close_requested { app.about_open = false; }
}

fn config_ui(ctx: &EguiContext, app: &mut App) {
    if app.config_draft.is_none() {
        app.config_draft = Some(app.config.to_draft());
    }
    let mut save = false;
    let mut cancel = false;
    let mut browse_db = false;
    let mut browse_thumbs = false;
    let mut reset_db = false;
    let mut reset_thumbs = false;
    let mut open = app.config_open;

    egui::Window::new("Config")
        .id(egui::Id::new("comruvi-config-window"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([520.0, 420.0])
        .show(ctx, |ui| {
            let Some(draft) = app.config_draft.as_mut() else { return; };

            ui.heading("Metadata storage");
            ui.label(
                egui::RichText::new(
                    "files = per-folder .metadata JSON · db = central SQLite (path-independent id)",
                )
                .small()
                .weak(),
            );
            ui.horizontal(|ui| {
                ui.selectable_value(&mut draft.metadata, MetadataMode::Files, "files");
                ui.selectable_value(&mut draft.metadata, MetadataMode::Db, "db");
            });
            ui.add_enabled_ui(draft.metadata == MetadataMode::Db, |ui| {
                ui.horizontal(|ui| {
                    ui.label("metadata_db");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.metadata_db)
                            .desired_width(320.0)
                            .hint_text("%LOCALAPPDATA%\\comruvi\\metadata.sqlite"),
                    );
                    if ui.button("Browse…").clicked() {
                        browse_db = true;
                    }
                    if ui.button("Default").clicked() {
                        reset_db = true;
                    }
                });
            });

            ui.add_space(12.0);
            ui.heading("Thumbnail storage");
            ui.label(
                egui::RichText::new(
                    "distributed = .thumbnails next to images · central = aa/bb/<id>.png under thumbnail_folder",
                )
                .small()
                .weak(),
            );
            ui.horizontal(|ui| {
                ui.selectable_value(&mut draft.thumbnails, ThumbnailMode::Distributed, "distributed");
                ui.selectable_value(&mut draft.thumbnails, ThumbnailMode::Central, "central");
            });
            ui.add_enabled_ui(draft.thumbnails == ThumbnailMode::Central, |ui| {
                ui.horizontal(|ui| {
                    ui.label("thumbnail_folder");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.thumbnail_folder)
                            .desired_width(300.0)
                            .hint_text("%LOCALAPPDATA%\\comruvi\\thumbnails"),
                    );
                    if ui.button("Browse…").clicked() {
                        browse_thumbs = true;
                    }
                    if ui.button("Default").clicked() {
                        reset_thumbs = true;
                    }
                });
            });

            ui.add_space(16.0);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    save = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });

    if browse_db {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Metadata SQLite database")
            .add_filter("SQLite", &["sqlite", "db"])
            .set_file_name("metadata.sqlite")
            .save_file()
        {
            if let Some(draft) = app.config_draft.as_mut() {
                draft.metadata_db = path.to_string_lossy().into_owned();
            }
        }
    }
    if browse_thumbs {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Central thumbnail folder")
            .pick_folder()
        {
            if let Some(draft) = app.config_draft.as_mut() {
                draft.thumbnail_folder = path.to_string_lossy().into_owned();
            }
        }
    }
    if reset_db {
        if let Some(draft) = app.config_draft.as_mut() {
            draft.metadata_db = default_metadata_db_path().to_string_lossy().into_owned();
        }
    }
    if reset_thumbs {
        if let Some(draft) = app.config_draft.as_mut() {
            draft.thumbnail_folder = default_thumbnail_folder().to_string_lossy().into_owned();
        }
    }
    if save {
        if let Some(draft) = app.config_draft.take() {
            if app.apply_config_draft(draft).is_ok() {
                open = false;
            } else {
                // Keep dialog open; draft reflects whatever was persisted / current config.
                app.config_draft = Some(app.config.to_draft());
            }
        }
    }
    if cancel {
        open = false;
    }
    app.config_open = open;
    if !open {
        app.config_draft = None;
    }
}

/// Draw an image into a clipped viewport with independent zoom and pan state.
/// `None` scale means "fit viewport"; `Some(1.0)` means original pixels.
/// Returns true when Shift+drag should start an OS file drag-out (ComfyUI drop).
fn zoomable_image(
    ui: &mut egui::Ui,
    texture: &TextureHandle,
    view: &mut ViewTransform,
    desired_size: Vec2,
    allow_file_drag: bool,
) -> bool {
    let response = ui.allocate_response(desired_size, egui::Sense::drag());
    if allow_file_drag {
        response.clone().on_hover_text("Shift+drag to drop this file into ComfyUI");
    }
    let source = texture.size_vec2();
    let fit = (response.rect.width() / source.x).min(response.rect.height() / source.y);
    if ui.input(|input| input.key_pressed(egui::Key::Num0)) { view.reset(); }
    if ui.input(|input| input.key_pressed(egui::Key::Num1)) { view.scale = Some(1.0); view.pan = Vec2::ZERO; }
    let zoom_in = ui.input(|input| input.key_pressed(egui::Key::ArrowUp));
    let zoom_out = ui.input(|input| input.key_pressed(egui::Key::ArrowDown));
    let wheel = if response.hovered() { ui.input(|input| input.raw_scroll_delta.y) } else { 0.0 };
    if zoom_in || wheel > 0.0 { view.scale = Some(view.scale.unwrap_or(fit) * 1.15); }
    if zoom_out || wheel < 0.0 { view.scale = Some(view.scale.unwrap_or(fit) / 1.15); }
    if let Some(scale) = view.scale { view.scale = Some(scale.clamp(0.02, 32.0)); }
    let shift = ui.input(|input| input.modifiers.shift);
    let start_file_drag = allow_file_drag && shift && response.drag_started();
    if response.dragged() && !shift { view.pan += response.drag_delta(); }
    let scale = view.scale.unwrap_or(fit);
    let image_rect = egui::Rect::from_center_size(response.rect.center() + view.pan, source * scale);
    ui.painter().with_clip_rect(response.rect).image(texture.id(), image_rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
    start_file_drag
}

fn metadata_ui(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    let m = &app.metadata;
    ui.heading("Image information");
    if let Some(parser) = &m.parser {
        ui.label(egui::RichText::new(format!("Parser: {parser}")).small().weak());
    }
    let has_workflow = m.raw.iter().any(|(key, _)| key.eq_ignore_ascii_case("workflow"));
    let workflow = m.raw.iter().find(|(key, _)| key.eq_ignore_ascii_case("workflow")).map(|(_, value)| value.clone());

    let scroll_h = ui.available_height();
    ScrollArea::vertical()
        .id_salt("metadata_info_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
        ui.set_max_width(ui.available_width());
        // Render translator fields in config order. LoRA rows stay grouped with
        // inactive entries shown in gray ("; inactive)" marker from extractors).
        let mut index = 0;
        while index < app.metadata.fields.len() {
            let (field, value) = &app.metadata.fields[index];
            if field == "LoRA" || field.eq_ignore_ascii_case("LoRA List") {
                ui.label(egui::RichText::new("LoRA list").strong());
                while index < app.metadata.fields.len()
                    && (app.metadata.fields[index].0 == "LoRA" || app.metadata.fields[index].0.eq_ignore_ascii_case("LoRA List"))
                {
                    let value = app.metadata.fields[index].1.clone();
                    let inactive = value.contains("; inactive)");
                    let lora_name = value
                        .split(" (")
                        .next()
                        .unwrap_or(value.as_str())
                        .trim()
                        .to_string();
                    let lora_filter_on = app
                        .view_filter
                        .active_lora
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&lora_name));
                    ui.horizontal_wrapped(|ui| {
                        if inactive {
                            ui.colored_label(egui::Color32::GRAY, &value);
                        } else {
                            ui.label(&value);
                        }
                        if ui.small_button("Copy").clicked() {
                            copy(&value);
                        }
                        if !inactive && !lora_name.is_empty() {
                            if ui
                                .add(egui::Button::new("Filter").selected(lora_filter_on).small())
                                .on_hover_text("Show only images where this LoRA is active")
                                .clicked()
                            {
                                if lora_filter_on {
                                    app.view_filter.active_lora = None;
                                } else {
                                    app.view_filter.active_lora = Some(lora_name.clone());
                                }
                                app.apply_view_filter(Some(ctx));
                            }
                        }
                    });
                    index += 1;
                }
                ui.separator();
                continue;
            }
            let field = field.clone();
            let value = value.clone();
            metadata_field(ui, &field, &value);
            index += 1;
        }
        if has_workflow {
            if let Some(workflow) = &workflow {
                if ui.button("Copy workflow").clicked() { copy(workflow); }
            }
            ui.label(egui::RichText::new("Shift+drag the thumbnail or image into ComfyUI to open the workflow.").small().weak());
            ui.separator();
        }
    });
}
fn metadata_field(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.label(egui::RichText::new(key).strong());
    ui.horizontal_wrapped(|ui| { ui.label(value); if ui.small_button("Copy").clicked() { copy(value); } });
    ui.separator();
}

/// Vertical split: Info on top, Full meta below. Heights are fixed unless the user drags the handle.
fn info_full_meta_split(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    const SEP: f32 = 6.0;
    const MIN_FRAC: f32 = 0.2;
    const MAX_FRAC: f32 = 0.8;
    let split_id = egui::Id::new("info_full_meta_split_frac");
    let mut fraction = ui.ctx().data_mut(|d| *d.get_temp_mut_or(split_id, 0.5_f32));

    let total_h = ui.available_height();
    let panel_w = ui.available_width();
    let info_h = ((total_h - SEP) * fraction).clamp(80.0, (total_h - SEP - 80.0).max(80.0));
    let meta_h = (total_h - SEP - info_h).max(80.0);

    ui.allocate_ui_with_layout(
        Vec2::new(panel_w, info_h),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_height(info_h);
            ui.set_max_height(info_h);
            ui.set_max_width(panel_w);
            // Clip so Info content cannot paint/expand past the fixed split.
            ui.set_clip_rect(ui.max_rect());
            metadata_ui(ui, app, ctx);
        },
    );

    let (sep_rect, sep_resp) = ui.allocate_exact_size(Vec2::new(panel_w, SEP), egui::Sense::click_and_drag());
    let sep_fill = if sep_resp.hovered() || sep_resp.dragged() {
        egui::Color32::from_gray(120)
    } else {
        egui::Color32::from_gray(70)
    };
    ui.painter().rect_filled(sep_rect, 0.0, sep_fill);
    if sep_resp.dragged() {
        let delta = sep_resp.drag_delta().y;
        fraction = ((info_h + delta) / (total_h - SEP)).clamp(MIN_FRAC, MAX_FRAC);
        ui.ctx().data_mut(|d| d.insert_temp(split_id, fraction));
    }
    sep_resp.on_hover_cursor(egui::CursorIcon::ResizeVertical);

    ui.allocate_ui_with_layout(
        Vec2::new(panel_w, meta_h),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_max_height(meta_h);
            ui.set_min_height(meta_h);
            ui.set_max_width(panel_w);
            full_meta_ui(ui, app);
        },
    );
}

/// Raw embedded metadata for parser authoring: EXIF as key/value, PNG chunks as colored JSON.
fn full_meta_ui(ui: &mut egui::Ui, app: &App) {
    let max_h = ui.available_height();
    let panel_w = ui.available_width();
    ui.set_max_width(panel_w);
    ui.heading("Full metadata");
    ui.label(
        egui::RichText::new("Complete extract — use keys/values when writing translators")
            .small()
            .weak(),
    );
    ui.separator();
    let body_h = ui.available_height().min(max_h).max(40.0);
    ScrollArea::vertical()
        .id_salt("full_meta_scroll")
        .max_height(body_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_max_width(panel_w);
            if app.metadata.raw.is_empty() {
                ui.label("No embedded metadata found in this file.");
                return;
            }
            for (key, value) in &app.metadata.raw {
                let is_exif = key.starts_with("exif:");
                let is_xmp = key.starts_with("xmp:");
                let title = if is_exif {
                    key.trim_start_matches("exif:").to_string()
                } else if is_xmp {
                    key.trim_start_matches("xmp:").to_string()
                } else {
                    key.clone()
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(&title)
                            .strong()
                            .color(egui::Color32::from_rgb(86, 156, 214)),
                    );
                    if is_exif {
                        ui.label(egui::RichText::new("EXIF").small().weak());
                    } else if is_xmp {
                        ui.label(egui::RichText::new("XMP").small().weak());
                    } else {
                        ui.label(egui::RichText::new("PNG text").small().weak());
                    }
                    if ui.small_button("Copy").clicked() {
                        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) {
                            if let Ok(pretty) = serde_json::to_string_pretty(&parsed) {
                                copy(&pretty);
                            } else {
                                copy(value);
                            }
                        } else {
                            copy(value);
                        }
                    }
                });
                if is_exif || is_xmp {
                    ui.label(egui::RichText::new(value).monospace());
                } else if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(30, 30, 30))
                        .inner_margin(8.0)
                        .corner_radius(4.0)
                        .show(ui, |ui| {
                            ui.set_max_width(panel_w - 16.0);
                            render_json_value(ui, &parsed, 0);
                        });
                } else {
                    ui.label(egui::RichText::new(value).monospace());
                }
                ui.add_space(8.0);
                ui.separator();
            }
        });
}

const JSON_KEY: egui::Color32 = egui::Color32::from_rgb(156, 220, 254);
const JSON_STR: egui::Color32 = egui::Color32::from_rgb(206, 145, 120);
const JSON_NUM: egui::Color32 = egui::Color32::from_rgb(181, 206, 168);
const JSON_KW: egui::Color32 = egui::Color32::from_rgb(197, 134, 192);
const JSON_PUNCT: egui::Color32 = egui::Color32::from_rgb(212, 212, 212);

fn render_json_value(ui: &mut egui::Ui, value: &serde_json::Value, indent: usize) {
    let pad = "  ".repeat(indent);
    match value {
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                ui.label(egui::RichText::new(format!("{pad}{{}}")).monospace().color(JSON_PUNCT));
                return;
            }
            ui.label(egui::RichText::new(format!("{pad}{{")).monospace().color(JSON_PUNCT));
            let entries: Vec<_> = map.iter().collect();
            for (i, (key, child)) in entries.iter().enumerate() {
                let comma = if i + 1 < entries.len() { "," } else { "" };
                match child {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(format!("{pad}  ")).monospace());
                            ui.label(
                                egui::RichText::new(format!("\"{key}\""))
                                    .monospace()
                                    .color(JSON_KEY),
                            );
                            ui.label(egui::RichText::new(":").monospace().color(JSON_PUNCT));
                        });
                        render_json_value(ui, child, indent + 1);
                        if !comma.is_empty() {
                            ui.label(egui::RichText::new(format!("{pad}  {comma}")).monospace().color(JSON_PUNCT));
                        }
                    }
                    _ => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(format!("{pad}  ")).monospace());
                            ui.label(
                                egui::RichText::new(format!("\"{key}\""))
                                    .monospace()
                                    .color(JSON_KEY),
                            );
                            ui.label(egui::RichText::new(": ").monospace().color(JSON_PUNCT));
                            render_json_scalar(ui, child);
                            if !comma.is_empty() {
                                ui.label(egui::RichText::new(comma).monospace().color(JSON_PUNCT));
                            }
                        });
                    }
                }
            }
            ui.label(egui::RichText::new(format!("{pad}}}")).monospace().color(JSON_PUNCT));
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                ui.label(egui::RichText::new(format!("{pad}[]")).monospace().color(JSON_PUNCT));
                return;
            }
            ui.label(egui::RichText::new(format!("{pad}[")).monospace().color(JSON_PUNCT));
            for (i, child) in items.iter().enumerate() {
                let comma = if i + 1 < items.len() { "," } else { "" };
                match child {
                    serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                        render_json_value(ui, child, indent + 1);
                        if !comma.is_empty() {
                            ui.label(egui::RichText::new(format!("{pad}  {comma}")).monospace().color(JSON_PUNCT));
                        }
                    }
                    _ => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(format!("{pad}  ")).monospace());
                            render_json_scalar(ui, child);
                            if !comma.is_empty() {
                                ui.label(egui::RichText::new(comma).monospace().color(JSON_PUNCT));
                            }
                        });
                    }
                }
            }
            ui.label(egui::RichText::new(format!("{pad}]")).monospace().color(JSON_PUNCT));
        }
        other => {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(pad).monospace());
                render_json_scalar(ui, other);
            });
        }
    }
}

fn render_json_scalar(ui: &mut egui::Ui, value: &serde_json::Value) {
    match value {
        serde_json::Value::Null => {
            ui.label(egui::RichText::new("null").monospace().color(JSON_KW));
        }
        serde_json::Value::Bool(b) => {
            ui.label(egui::RichText::new(b.to_string()).monospace().color(JSON_KW));
        }
        serde_json::Value::Number(n) => {
            ui.label(egui::RichText::new(n.to_string()).monospace().color(JSON_NUM));
        }
        serde_json::Value::String(s) => {
            let escaped = s
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            // Long ComfyUI strings: show wrapping monospace, not one endless line.
            ui.label(
                egui::RichText::new(format!("\"{escaped}\""))
                    .monospace()
                    .color(JSON_STR),
            );
        }
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            ui.label(egui::RichText::new("…").monospace().color(JSON_PUNCT));
        }
    }
}

fn copy(value: &str) { if let Ok(mut clipboard) = Clipboard::new() { let _ = clipboard.set_text(value); } }

fn scan_images(folder: &Path) -> Vec<Entry> {
    let Ok(read) = fs::read_dir(folder) else { return Vec::new(); };
    let mut files: Vec<_> = read
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_image(&path) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            Some(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path,
                mtime,
                size: meta.len(),
            })
        })
        .collect();
    files.sort_by_key(|entry| entry.name.to_lowercase());
    files
}

/// Ignore cache-dir writes and pure "watched root" noise; other changes may add/remove images.
fn folder_event_relevant(event: &Event, watched_folder: Option<&Path>) -> bool {
    event.paths.iter().any(|path| {
        if let Some(watched) = watched_folder {
            if path == watched {
                // Windows often emits the parent dir when children change; ignore that.
                return false;
            }
        }
        let is_cache = path.components().any(|component| {
            let name = component.as_os_str();
            name == ".thumbnails" || name == ".metadata"
        });
        !is_cache
    })
}

fn is_image(p: &Path) -> bool { matches!(p.extension().and_then(|x| x.to_str()).map(|x| x.to_ascii_lowercase()).as_deref(), Some("png" | "jpg" | "jpeg")) }

/// Build a thumbnail using the display orientation (EXIF-derived or user-adjusted
/// in the metadata store). Large camera JPEGs use the embedded Exif thumb when
/// present — full Lanczos decode of 6000×4000 frames was multi-second in debug.
fn create_thumbnail(source: &Path, destination: &Path, store: &MetaStore) -> Result<()> {
    let quarters = store.display_orientation(source);
    let img = jpeg_thumb::load_preview(source, THUMB_SIZE, quarters)
        .with_context(|| format!("opening {}", source.display()))?;
    if let Some(p) = destination.parent() { fs::create_dir_all(p)?; }
    // Preview is already ≤ THUMB_SIZE; keep a final exact fit without Lanczos.
    let img = if img.width() > THUMB_SIZE || img.height() > THUMB_SIZE {
        img.thumbnail(THUMB_SIZE, THUMB_SIZE)
    } else {
        img
    };
    img.save_with_format(destination, image::ImageFormat::Png)?;
    Ok(())
}

fn load_raw_image(path: &Path) -> Result<ColorImage> {
    let img = image::open(path)?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Ok(ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

fn load_display_image(path: &Path, store: &MetaStore) -> Result<ColorImage> {
    let img = open_with_quarters(path, store.display_orientation(path))?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Ok(ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

fn open_with_quarters(path: &Path, quarters: u8) -> Result<image::DynamicImage> {
    let img = image::open(path)?;
    Ok(apply_quarter_turns(img, quarters % 4))
}

/// Rotate `img` by `quarters` × 90° clockwise.
fn apply_quarter_turns(img: image::DynamicImage, quarters: u8) -> image::DynamicImage {
    use image::imageops;
    match quarters % 4 {
        1 => image::DynamicImage::ImageRgba8(imageops::rotate90(&img)),
        2 => image::DynamicImage::ImageRgba8(imageops::rotate180(&img)),
        3 => image::DynamicImage::ImageRgba8(imageops::rotate270(&img)),
        _ => img,
    }
}
