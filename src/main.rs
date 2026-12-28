#![cfg_attr(windows, windows_subsystem = "windows")]

mod atomic_file;
mod file_drag;
mod meta_parsers;
mod meta_store;
mod ui_icons;
mod jpeg_thumb;
mod xmp_jpeg;
mod thumbnail_cache;
mod thumbnail_jobs;
mod thumbnail_selection;
mod latest_worker;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod baseline;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use arboard::Clipboard;
use eframe::egui::{self, ColorImage, Context as EguiContext, Image, ScrollArea, TextureHandle, TextureOptions, Vec2};
use meta_parsers::{default_parser_dir, is_workflow_key, load_parsers, png_text_chunks, read_metadata, source_stamp, Metadata, ParserConfig};
use meta_store::{
    default_metadata_db_path, default_thumbnail_folder, thumbnail_path_for_stamp, MetaStore,
    MetadataMode, ThumbnailMode,
};
use thumbnail_jobs::{RotationThumbnail, RotationThumbnails, ThumbnailWriter};
use thumbnail_selection::ThumbnailSelection;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use latest_worker::{Cancellation, LatestWorker};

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
            Ok(Box::new(App::new(launch, instance, cc.egui_ctx.clone())))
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    name: String,
    /// Full precision for detecting changes, without changing existing cache keys.
    modified: Option<SystemTime>,
    mtime: u64,
    size: u64,
}

fn changed_image_paths(previous: &[Entry], current: &[Entry]) -> BTreeSet<PathBuf> {
    let previous: BTreeMap<_, _> = previous.iter().map(|entry| (&entry.path, entry)).collect();
    current.iter().filter_map(|entry| {
        let old = previous.get(&entry.path)?;
        (old.modified != entry.modified || old.size != entry.size).then(|| entry.path.clone())
    }).collect()
}

struct FolderUpdate {
    entries: Vec<Entry>,
    changed: BTreeSet<PathBuf>,
    removed: BTreeSet<PathBuf>,
}

struct Selection {
    path: PathBuf,
    index: usize,
}

impl Selection {
    fn index_in(&self, entries: &[Entry]) -> Option<usize> {
        entries.iter().position(|entry| entry.path == self.path)
    }
}

// Mirrors Metadata::raw for the currently displayed full-metadata result.
type RawJson = Vec<Option<serde_json::Value>>;

struct App {
    folder: PathBuf, tree_root: PathBuf,
    /// All images in the folder (unfiltered).
    all_entries: Arc<Vec<Entry>>,
    /// Visible images after the active view filter.
    entries: Arc<Vec<Entry>>,
    folder_scan: LatestWorker<Result<Option<FolderUpdate>>>,
    tree_scan: LatestWorker<(PathBuf, Vec<PathBuf>)>,
    filter_worker: LatestWorker<Vec<Entry>>,
    filter_due: Option<Instant>,
    filter_fallback: bool,
    selected: Option<Selection>,
    thumbnail_selection: ThumbnailSelection,
    mode: Mode,
    show_tree: bool, show_info: bool, show_full_meta: bool,
    viewer_open: bool, about_open: bool, config_open: bool,
    thumb_cache: thumbnail_cache::ThumbnailCache,
    thumbnail_writer: ThumbnailWriter,
    rotation_thumbnails: RotationThumbnails,
    /// Replaced sources whose old on-disk thumbnail must not be shown.
    stale_thumbnails: BTreeSet<PathBuf>,
    /// Rebuild replaced sources even if their second-resolution metadata keys match.
    metadata_refresh_paths: BTreeSet<PathBuf>,
    image_texture: Option<TextureHandle>, about_icon: Option<TextureHandle>,
    preview_worker: LatestWorker<Result<Option<ColorImage>>>,
    preview_requested: bool,
    preview_error: Option<String>,
    selection_meta_worker: LatestWorker<(Metadata, RawJson)>,
    metadata: Metadata, raw_json: RawJson, notice: Option<String>, config: Config,
    parsers: Arc<Vec<ParserConfig>>,
    /// Last laid-out thumbnail grid column count (for Up/Down row navigation).
    thumb_columns: usize,
    /// Cached subdirectory listings for the folder tree (path → children).
    folder_children: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Manual expand/collapse overrides for tree nodes (true=open, false=closed).
    folder_open: BTreeMap<PathBuf, bool>,
    thumbnail_job: Option<BackgroundJob>,
    metadata_job: Option<BackgroundJob>,
    /// Background "what is missing?" scan so load_folder does not stat every file on the UI thread.
    cache_check_job: Option<CacheCheckJob>,
    film_view: ViewTransform, viewer_view: ViewTransform,
    /// Start native drag-out after drawing the UI (the OS drag loop blocks).
    pending_file_drag: Vec<PathBuf>,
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
struct ImageJobFailure {
    path: PathBuf,
    error: anyhow::Error,
}

struct BackgroundJob {
    receiver: Receiver<std::result::Result<PathBuf, ImageJobFailure>>,
    completed: usize,
    failed: usize,
    first_failure: Option<ImageJobFailure>,
    total: usize,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

impl BackgroundJob {
    /// Drain available results and report whether the batch has stopped.
    fn poll_finished(&mut self, mut on_success: impl FnMut(PathBuf)) -> bool {
        loop {
            match self.receiver.try_recv() {
                Ok(result) => {
                    self.completed += 1;
                    match result {
                        Ok(path) => on_success(path),
                        Err(failure) => {
                            self.failed += 1;
                            self.first_failure.get_or_insert(failure);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return true,
                Err(mpsc::TryRecvError::Empty) => {
                    return self.completed >= self.total || self.cancel.load(Ordering::Relaxed);
                }
            }
        }
    }

    fn summary(&self, label: &str) -> String {
        let succeeded = self.completed - self.failed;
        let unfinished = self.total.saturating_sub(self.completed);
        if self.failed == 0 && unfinished == 0 {
            return format!("{label} finished ({succeeded} images).");
        }
        let mut summary = format!("{label} stopped: {succeeded} updated, {} failed", self.failed);
        if unfinished != 0 {
            summary.push_str(&format!(", {unfinished} unfinished (worker stopped early)"));
        }
        if let Some(failure) = &self.first_failure {
            summary.push_str(&format!(". First error: {}: {:#}", failure.path.display(), failure.error));
        }
        summary
    }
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

/// User preferences at `~/.config/comruvi/config.toml`.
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
    /// Never overwrite a file we could not read or parse on startup.
    load_error: Option<String>,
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
            load_error: None,
        }
    }
    fn path() -> PathBuf {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
            .join(".config").join("comruvi").join("config.toml")
    }
    fn load(path: &Path) -> Self {
        let result = match fs::read_to_string(path) {
            Ok(contents) => Self::from_toml(&contents),
            Err(error) if error.kind() == ErrorKind::NotFound => return Self::defaults(),
            Err(error) => Err(error.into()),
        };
        result.unwrap_or_else(|error| Self {
            load_error: Some(format!("Could not load {}: {error:#}. Settings will not be overwritten.", path.display())),
            ..Self::defaults()
        })
    }

    fn from_toml(contents: &str) -> Result<Self> {
        let table: toml::Table = toml::from_str(contents)?;
        let text = |key: &str| -> Result<Option<&str>> {
            table.get(key).map(|value| value.as_str().with_context(|| format!("{key} must be a string"))).transpose()
        };
        let path = |key: &str| Ok::<_, anyhow::Error>(text(key)?.filter(|value| !value.is_empty()).map(PathBuf::from));
        let mut config = Self::defaults();
        config.lastfolder = path("lastfolder")?;
        config.thumbnailsize = text("thumbnailsize")?.map(str::to_owned).unwrap_or(config.thumbnailsize);
        config.fonttype = text("fonttype")?.map(str::to_owned).unwrap_or(config.fonttype);
        config.displaymode = text("displaymode")?.map(str::to_owned).unwrap_or(config.displaymode);
        if let Some(size) = table.get("fontsize") {
            config.fontsize = size.as_integer().and_then(|size| u32::try_from(size).ok())
                .context("fontsize must be a non-negative integer within range")?;
        }
        config.parserdir = path("parserdir")?.unwrap_or(config.parserdir);
        config.metadata = text("metadata")?.map(MetadataMode::parse).unwrap_or(config.metadata);
        config.metadata_db = path("metadata_db")?.unwrap_or(config.metadata_db);
        config.thumbnails = text("thumbnails")?.map(ThumbnailMode::parse).unwrap_or(config.thumbnails);
        config.thumbnail_folder = path("thumbnail_folder")?.unwrap_or(config.thumbnail_folder);
        for index in 0..10 {
            if let Some(favorite) = path(&format!("quick{index}"))? {
                config.favorites.push(favorite);
            }
        }
        Ok(config)
    }

    fn to_toml(&self) -> Result<String> {
        let mut table = toml::Table::new();
        for (key, value) in [
            ("thumbnailsize", self.thumbnailsize.as_str().into()),
            ("fonttype", self.fonttype.as_str().into()),
            ("displaymode", self.displaymode.as_str().into()),
            ("parserdir", self.parserdir.to_string_lossy()),
            ("metadata", self.metadata.as_str().into()),
            ("metadata_db", self.metadata_db.to_string_lossy()),
            ("thumbnails", self.thumbnails.as_str().into()),
            ("thumbnail_folder", self.thumbnail_folder.to_string_lossy()),
        ] {
            table.insert(key.into(), toml::Value::String(value.into_owned()));
        }
        table.insert("fontsize".into(), toml::Value::Integer(self.fontsize.into()));
        if let Some(folder) = &self.lastfolder {
            table.insert("lastfolder".into(), folder.to_string_lossy().into_owned().into());
        }
        for (index, favorite) in self.favorites.iter().take(10).enumerate() {
            table.insert(format!("quick{index}"), favorite.to_string_lossy().into_owned().into());
        }
        // Keep the version spelling generated from VERSION, including trailing zeros.
        Ok(format!("version = {CONFIG_VERSION}\n{}", toml::to_string(&table)?))
    }

    fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(error) = &self.load_error { anyhow::bail!("{error}"); }
        let contents = self.to_toml()?;
        atomic_file::replace(path, |file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })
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
    fn new(launch: LaunchRequest, instance: single_instance::SingleInstance, ctx: EguiContext) -> Self {
        let config = Config::load(&Config::path());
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
        let notices: Vec<_> = [config.load_error.clone(), parser_notice, meta_notice].into_iter().flatten().collect();
        let notice = (!notices.is_empty()).then(|| notices.join("; "));
        let thumbnail_writer = ThumbnailWriter::default();
        let mut app = Self {
            tree_root: folder.clone(), folder,
            all_entries: Arc::default(), entries: Arc::default(), selected: None,
            thumbnail_selection: ThumbnailSelection::default(), mode: Mode::Thumbnails,
            folder_scan: LatestWorker::new(ctx.clone()), tree_scan: LatestWorker::new(ctx.clone()),
            filter_worker: LatestWorker::new(ctx.clone()), filter_due: None, filter_fallback: false,
            preview_worker: LatestWorker::new(ctx.clone()), preview_requested: false, preview_error: None,
            selection_meta_worker: LatestWorker::new(ctx.clone()),
            show_tree: true, show_info: true, show_full_meta: false,
            viewer_open: false, about_open: false, config_open: false,
            rotation_thumbnails: RotationThumbnails::new(ctx.clone(), thumbnail_writer.clone()),
            thumbnail_writer,
            thumb_cache: thumbnail_cache::ThumbnailCache::new(ctx),
            stale_thumbnails: BTreeSet::new(), metadata_refresh_paths: BTreeSet::new(),
            image_texture: None, about_icon: None, metadata: Metadata::default(), raw_json: Vec::new(),
            notice, config, parsers: Arc::new(parsers),
            thumb_columns: 1, folder_children: BTreeMap::new(), folder_open: BTreeMap::new(),
            thumbnail_job: None, metadata_job: None, cache_check_job: None,
            film_view: ViewTransform::default(), viewer_view: ViewTransform::default(),
            pending_file_drag: Vec::new(), scroll_selection_into_view: false,
            folder_watcher: None, folder_events: None, watched_folder: None, folder_dirty_since: None,
            _instance: instance,
            pending_external_open: None,
            view_filter: ViewFilter::default(),
            job_generation: Arc::new(AtomicU64::new(0)),
            meta_store,
            config_draft: None,
        };
        app.load_folder();
        app.pending_external_open = pending_external_open;
        // Create/update the config on first launch as well, so every documented
        // placeholder has a stable default value.
        if app.config.load_error.is_none() {
            app.remember_folder();
        }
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
        if self.folder_scan.is_busy() {
            self.pending_external_open = Some(path);
            return;
        }
        // Shell opens should show the image even if a view filter would hide it.
        if self.view_filter.is_active()
            && (self.filter_due.is_some() || self.filter_worker.is_busy() || find_entry(&self.entries, &path).is_none())
            && find_entry(&self.all_entries, &path).is_some()
        {
            self.reset_view_filter(ctx);
        }
        if let Some(index) = find_entry(&self.entries, &path) {
            self.select(index, ctx);
            self.viewer_open = true;
            self.viewer_view.reset();
            self.scroll_selection_into_view = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        } else {
            self.notice = Some(format!("Image not found in folder: {}", path.display()));
        }
    }

    fn poll_open_requests(&mut self, ctx: &EguiContext) {
        if let Some(path) = take_open_request() {
            self.pending_external_open = None;
            self.open_external_path(path, ctx);
        } else if !self.folder_scan.is_busy() {
            if let Some(path) = self.pending_external_open.take() {
                self.open_external_path(path, ctx);
            }
        }
    }

    fn load_folder(&mut self) {
        // Cancel in-flight workers from the previous folder. Dropping the Receiver
        // alone left them writing and spamming the directory watcher.
        self.cancel_background_jobs();
        // Keep ancestor tree listings warm on network shares; only refresh this folder.
        self.folder_children.remove(&self.folder);
        self.all_entries = Arc::default();
        self.entries = Arc::default();
        self.selected = None;
        self.thumbnail_selection.clear();
        self.scroll_selection_into_view = false;
        self.invalidate_preview();
        self.selection_meta_worker.cancel();
        self.metadata = Metadata::default();
        self.raw_json.clear();
        self.thumb_cache.clear();
        self.stale_thumbnails.clear();
        self.metadata_refresh_paths.clear();
        self.pending_external_open = None;
        self.filter_due = None;
        self.filter_fallback = false;
        self.filter_worker.cancel();
        self.tree_scan.cancel();
        self.start_folder_scan();
        self.watched_folder = None; // recreate watcher for the new folder on next frame
        self.folder_dirty_since = None;
        // Drain any pending watch events from the previous folder.
        if let Some(receiver) = &self.folder_events {
            while receiver.try_recv().is_ok() {}
        }
    }

    fn start_folder_scan(&mut self) {
        let folder = self.folder.clone();
        let previous = Arc::clone(&self.all_entries);
        self.folder_scan.submit(move |cancel| {
            let entries = scan_images(&folder, cancel)?;
            if cancel.is_cancelled() || entries == *previous {
                return Ok(None);
            }
            let changed = changed_image_paths(&previous, &entries);
            let removed = if previous.is_empty() {
                BTreeSet::new()
            } else {
                let current: BTreeSet<_> = entries.iter().map(|entry| &entry.path).collect();
                previous.iter().filter(|entry| !current.contains(&entry.path)).map(|entry| entry.path.clone()).collect()
            };
            Ok(Some(FolderUpdate { entries, changed, removed }))
        });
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

    /// Install a rescan without wiping unchanged selections or cached thumbnails.
    fn refresh_entries(&mut self, update: FolderUpdate, ctx: &EguiContext) {
        let FolderUpdate { entries: new_entries, changed, removed } = update;
        let selected_path = self.selected_path();
        self.thumb_cache.retain(|path| !removed.contains(path) && !changed.contains(path));
        self.stale_thumbnails.retain(|path| !removed.contains(path));
        self.metadata_refresh_paths.retain(|path| !removed.contains(path));
        self.stale_thumbnails.extend(changed.iter().cloned());
        self.metadata_refresh_paths.extend(changed.iter().cloned());
        if self.view_filter.is_active() && !self.entries.is_empty() {
            let visible = self.entries.iter().map(|entry| &entry.path).collect::<BTreeSet<_>>();
            let provisional = new_entries.iter().filter(|entry| visible.contains(&entry.path)).cloned().collect();
            self.install_entries(Arc::new(provisional), None);
        }
        self.all_entries = Arc::new(new_entries);
        self.apply_view_filter(None);
        if selected_path.as_ref().is_some_and(|path| changed.contains(path)) && self.selected.is_some() {
            self.refresh_selection_metadata();
            self.invalidate_preview();
        }
        self.start_cache_check(CacheCheckKind::Thumbs);
        ctx.request_repaint();
    }

    fn apply_view_filter(&mut self, ctx: Option<&EguiContext>) {
        self.filter_worker.cancel();
        // Automatic refreshes during typing use the already scheduled filter.
        if ctx.is_none() && self.filter_due.is_some() {
            return;
        }
        self.filter_due = None;
        self.filter_fallback |= ctx.is_some();
        if !self.view_filter.is_active() {
            self.filter_fallback = false;
            self.install_entries(Arc::clone(&self.all_entries), ctx);
            return;
        }
        let needle = self.view_filter.volltext.trim().to_ascii_lowercase();
        let active_lora = self.view_filter.active_lora.clone();
        let store = Arc::clone(&self.meta_store);
        let entries = Arc::clone(&self.all_entries);
        self.filter_worker.submit(move |cancel| {
            let mut matches = Vec::new();
            for entry in entries.iter() {
                if cancel.is_cancelled() {
                    break;
                }
                if store.matches_filters(&entry.path, &entry.name, (entry.mtime, entry.size), &needle, active_lora.as_deref()) {
                    matches.push(entry.clone());
                }
            }
            matches
        });
    }

    fn queue_text_filter(&mut self, ctx: &EguiContext) {
        if !self.view_filter.is_active() {
            self.apply_view_filter(Some(ctx));
            return;
        }
        let delay = Duration::from_millis(180);
        self.filter_worker.cancel();
        self.filter_due = Some(Instant::now() + delay);
        ctx.request_repaint_after(delay);
    }

    fn poll_browse_workers(&mut self, ctx: &EguiContext) {
        if let Some(result) = self.folder_scan.take_result() {
            self.folder_children.remove(&self.folder);
            self.tree_scan.cancel();
            match result {
                Ok(Some(update)) => self.refresh_entries(update, ctx),
                Ok(None) => {},
                Err(error) => self.notice = Some(format!("Could not scan {}: {error:#}", self.folder.display())),
            }
        }
        if let Some((folder, children)) = self.tree_scan.take_result() {
            self.folder_children.insert(folder, children);
        }
        if let Some(due) = self.filter_due {
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.apply_view_filter(Some(ctx));
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        if let Some(entries) = self.filter_worker.take_result() {
            let fallback = std::mem::take(&mut self.filter_fallback);
            self.install_entries(Arc::new(entries), fallback.then_some(ctx));
        }
        if let Some((metadata, raw_json)) = self.selection_meta_worker.take_result() {
            self.metadata = metadata;
            self.raw_json = raw_json;
        }
        if let Some(image) = self.preview_worker.take_result() {
            match image {
                Ok(None) => {}
                Ok(Some(image)) => {
                    let limit = ctx.input(|input| input.max_texture_side);
                    if image.size.iter().any(|&side| side > limit) {
                        self.preview_error = Some(format!("Image exceeds the graphics device's {limit}px texture limit."));
                    } else {
                        self.image_texture = Some(ctx.load_texture("full-image", image, TextureOptions::default()));
                    }
                }
                Err(error) => self.preview_error = Some(format!("Could not load image: {error:#}")),
            }
        }
    }

    fn install_entries(&mut self, entries: Arc<Vec<Entry>>, ctx: Option<&EguiContext>) {
        self.thumbnail_selection.retain_visible(&entries);
        self.entries = entries;
        if let Some(selected) = &mut self.selected {
            if let Some(index) = selected.index_in(&self.entries) {
                selected.index = index;
            } else if let Some(index) = self.thumbnail_selection.first_index(&self.entries) {
                self.focus_selection(Some(index));
            } else if let Some(ctx) = ctx.filter(|_| self.mode == Mode::Filmstrip && !self.entries.is_empty()) {
                self.select(0, ctx);
            } else {
                self.focus_selection(None);
            }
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
        let watched = self.watched_folder.as_deref();
        let mut dirty = false;
        if let Some(receiver) = &self.folder_events {
            while let Ok(message) = receiver.try_recv() {
                if let Ok(event) = message {
                    if folder_event_relevant(&event, watched) {
                        dirty = true;
                    }
                }
            }
        }
        let now = Instant::now();
        if dirty {
            self.folder_dirty_since = Some(now);
        }
        // Keep relevant events pending until the workers finish, rather than
        // letting a rescan race active cache writes or dropping real edits.
        let jobs_running = self.thumbnail_job.is_some()
            || self.metadata_job.is_some()
            || self.cache_check_job.is_some()
            || self.folder_scan.is_busy();
        if take_due_folder_rescan(&mut self.folder_dirty_since, now, jobs_running) {
            self.start_folder_scan();
        } else if self.folder_dirty_since.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
    fn tree_children(&mut self, dir: &Path, expanded: bool) -> Option<Vec<PathBuf>> {
        if let Some(children) = self.folder_children.get(dir) {
            return Some(children.clone());
        }
        if expanded && !self.tree_scan.is_busy() {
            let dir = dir.to_path_buf();
            self.tree_scan.submit(move |cancel| {
                let children = scan_child_folders(&dir, cancel);
                (dir, children)
            });
        }
        None
    }
    fn select(&mut self, index: usize, ctx: &EguiContext) {
        self.thumbnail_selection.select_one(&self.entries[index].path);
        self.focus_selection(Some(index));
        ctx.request_repaint();
    }

    fn focus_selection(&mut self, index: Option<usize>) {
        if let Some(index) = index {
            let path = &self.entries[index].path;
            if let Some(selected) = &mut self.selected && &selected.path == path {
                selected.index = index;
                return;
            }
            self.selected = Some(Selection { path: path.clone(), index });
        } else {
            self.selected = None;
            self.selection_meta_worker.cancel();
            self.metadata = Metadata::default();
            self.raw_json.clear();
            self.viewer_open = false;
        }
        self.invalidate_preview();
        self.film_view.reset();
        self.viewer_view.reset();
        if index.is_some() { self.refresh_selection_metadata(); }
    }

    fn click_thumbnail(&mut self, index: usize, modifiers: egui::Modifiers, ctx: &EguiContext) {
        let primary = self.selected_index();
        let next = self.thumbnail_selection.click(&self.entries, index, primary, modifiers.command, modifiers.shift);
        self.focus_selection(next);
        ctx.request_repaint();
    }

    fn drag_thumbnail(&mut self, index: usize, ctx: &EguiContext) {
        if self.mode == Mode::Filmstrip || !self.thumbnail_selection.contains(&self.entries[index].path) {
            self.select(index, ctx);
        }
        let paths = self.thumbnail_selection.drag_paths(&self.entries, index);
        self.queue_file_drag(paths, ctx);
    }

    fn refresh_selection_metadata(&mut self) {
        let Some(path) = self.selected_path() else { return; };
        let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let full = self.show_full_meta;
        let use_cache = !self.metadata_refresh_paths.contains(&path) && !full;
        let indexing = !full && self.metadata_job.is_some();
        let store = Arc::clone(&self.meta_store);
        let parsers = Arc::clone(&self.parsers);
        self.metadata = metadata_status(&file, "Loading metadata…");
        self.raw_json.clear();
        self.selection_meta_worker.submit(move |cancel| {
            if use_cache && let Some(cached) = store.load_fresh(&path) {
                let metadata = Metadata {
                    fields: cached.fields, raw: Vec::new(), parser: cached.parser,
                    has_workflow: cached.has_workflow,
                };
                return (metadata, Vec::new());
            }
            if indexing || cancel.is_cancelled() {
                return (metadata_status(&file, "Indexing metadata…"), Vec::new());
            }
            let metadata = read_metadata(&path, &parsers).unwrap_or_else(|error| Metadata::error(error.to_string()));
            let raw_json = if full { prepare_raw_json(&metadata, cancel) } else { Vec::new() };
            (metadata, raw_json)
        });
    }

    fn copy_selected_workflow(&mut self) {
        if let Some((_, workflow)) = self.metadata.raw.iter().find(|(key, _)| is_workflow_key(key)) {
            copy(workflow);
            return;
        }
        let Some(path) = self.selected_path() else { return; };
        match png_text_chunks(&path) {
            Ok(chunks) => {
                if let Some((_, workflow)) = chunks.into_iter().find(|(key, _)| is_workflow_key(key)) {
                    copy(&workflow);
                } else {
                    self.notice = Some("This image has no embedded workflow.".into());
                }
            }
            Err(error) => self.notice = Some(format!("Could not read the embedded workflow: {error}")),
        }
    }

    fn invalidate_preview(&mut self) {
        self.preview_worker.cancel();
        self.preview_requested = false;
        self.preview_error = None;
        self.image_texture = None;
    }

    /// Request a full-resolution preview only when Filmstrip/viewer needs it.
    fn ensure_selected_texture(&mut self, ctx: &EguiContext) {
        if self.preview_requested {
            return;
        }
        let Some(path) = self.selected_path() else { return; };
        let store = Arc::clone(&self.meta_store);
        self.preview_requested = true;
        self.preview_worker.submit(move |cancel| load_display_image(&path, &store, cancel));
        ctx.request_repaint();
    }

    fn preview_status(&self) -> &str {
        self.preview_error.as_deref().unwrap_or_else(|| {
            if self.selected.is_some() { "Loading image…" } else { "Select an image" }
        })
    }

    /// Rotate the selected image by `steps_cw` quarter-turns (mod 4). Stores a
    /// display override and regenerates the thumbnail; original file untouched.
    fn rotate_selected(&mut self, steps_cw: u8, ctx: &EguiContext) {
        let Some(path) = self.selected_path() else { return; };
        let saved = (|| -> Result<_> {
            let stamp = source_stamp(&path)?;
            let next = (self.meta_store.display_orientation_with_stamp(&path, stamp) + steps_cw) % 4;
            self.meta_store.set_orientation_with_stamp(&path, next, stamp)?;
            Ok((stamp, next))
        })();
        let (stamp, next) = match saved {
            Ok(saved) => saved,
            Err(error) => {
                self.notice = Some(format!("Could not save orientation: {error:#}"));
                return;
            }
        };
        self.thumb_cache.invalidate(&path);
        let request = RotationThumbnail {
            path, stamp, mode: self.config.thumbnails, root: self.config.thumbnail_folder.clone(),
            store: Arc::clone(&self.meta_store),
        };
        self.notice = Some(match self.rotation_thumbnails.submit(request) {
            Ok(()) => format!("Orientation {next} (0–3, 90° CW steps)"),
            Err(error) => format!("Orientation saved, but thumbnail update failed: {error:#}"),
        });
        self.film_view.reset();
        self.viewer_view.reset();
        self.invalidate_preview();
        self.ensure_selected_texture(ctx);
    }

    fn thumbnail(&mut self, index: usize) -> Option<TextureHandle> {
        let entry = &self.entries[index];
        if self.stale_thumbnails.contains(&entry.path) || self.rotation_thumbnails.contains(&entry.path) { return None; }
        self.thumb_cache.texture(&entry.path, || self.config.thumb_path_for_entry(entry))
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
        let entries = Arc::clone(&self.all_entries);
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
        let force = match kind {
            CacheCheckKind::Thumbs => self.stale_thumbnails.clone(),
            CacheCheckKind::Meta => self.metadata_refresh_paths.clone(),
        };
        std::thread::spawn(move || {
            if cancel_flag.load(Ordering::Relaxed) {
                return;
            }
            match kind {
                CacheCheckKind::Thumbs => {
                    let missing: Vec<PathBuf> = entries
                        .iter()
                        .filter(|entry| {
                            thumbnail_needs_rebuild(entry, thumb_mode, &thumb_root, &force)
                        })
                        .map(|entry| entry.path.clone())
                        .collect();
                    let _ = sender.send(CacheCheckResult::Thumbs(missing));
                }
                CacheCheckKind::Meta => {
                    let mut missing = Vec::new();
                    for entry in entries.iter() {
                        if cancel_flag.load(Ordering::Relaxed) {
                            return;
                        }
                        if force.contains(&entry.path)
                            || store.is_stale_with_stamp(&entry.path, entry.mtime, entry.size)
                        {
                            missing.push(entry.path.clone());
                        }
                    }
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
        let writer = self.thumbnail_writer.clone();
        std::thread::spawn(move || {
            for path in job_paths {
                let result = match writer.build(&path, thumb_mode, &thumb_root, &store, None, &cancel_flag) {
                    Ok(true) => Ok(path),
                    Ok(false) => break,
                    Err(error) => Err(ImageJobFailure { path, error }),
                };
                if sender.send(result).is_err() {
                    break;
                }
            }
        });
        if clear_all_textures {
            self.thumb_cache.clear();
        } else {
            for path in &paths { self.thumb_cache.invalidate(path); }
        }
        self.thumbnail_job = Some(BackgroundJob {
            receiver,
            completed: 0,
            failed: 0,
            first_failure: None,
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
    fn apply_config_draft(&mut self, draft: &ConfigDraft) -> Result<()> {
        let mut config = self.config.clone();
        if let Some(error) = &config.load_error { anyhow::bail!("{error}"); }
        config.metadata = draft.metadata;
        config.metadata_db = PathBuf::from(draft.metadata_db.trim());
        if config.metadata_db.as_os_str().is_empty() {
            config.metadata_db = default_metadata_db_path();
        }
        config.thumbnails = draft.thumbnails;
        config.thumbnail_folder = PathBuf::from(draft.thumbnail_folder.trim());
        if config.thumbnail_folder.as_os_str().is_empty() {
            config.thumbnail_folder = default_thumbnail_folder();
        }
        let meta_changed = config.metadata != self.config.metadata || config.metadata_db != self.config.metadata_db;
        let thumb_changed = config.thumbnails != self.config.thumbnails || config.thumbnail_folder != self.config.thumbnail_folder;
        let store = meta_changed.then(|| MetaStore::open(config.metadata, config.metadata_db.clone()))
            .transpose().context("opening metadata store")?;
        config.save()?;
        self.config = config;

        if meta_changed || thumb_changed {
            for entry in self.all_entries.iter().filter(|entry| self.rotation_thumbnails.contains(&entry.path)) {
                self.stale_thumbnails.insert(entry.path.clone());
            }
            self.rotation_thumbnails.cancel();
            self.cancel_background_jobs();
        }
        if let Some(store) = store {
            self.meta_store = Arc::new(store);
        }
        if thumb_changed {
            self.thumb_cache.clear();
        }
        if meta_changed || thumb_changed {
            self.queue_missing_thumbnails();
        }
        self.notice = Some("Config saved".into());
        Ok(())
    }

    fn start_metadata_job(&mut self, paths: Vec<PathBuf>) {
        let total = paths.len();
        if total == 0 || self.metadata_job.is_some() { return; }
        // A manual rebuild supersedes an in-flight metadata check. Its old
        // list of stale files must not start another batch after this one.
        if self.cache_check_job.as_ref().is_some_and(|job| matches!(job.kind, CacheCheckKind::Meta)) {
            if let Some(job) = self.cache_check_job.take() {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        let (sender, receiver) = mpsc::channel();
        let job_paths = paths;
        let parsers = Arc::clone(&self.parsers);
        let generation = self.job_generation.load(Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancel);
        let store = Arc::clone(&self.meta_store);
        std::thread::spawn(move || {
            for path in job_paths {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let result = match store.write_image_cache(&path, &parsers) {
                    Ok(()) => Ok(path),
                    Err(error) => Err(ImageJobFailure { path, error }),
                };
                if sender.send(result).is_err() {
                    break;
                }
            }
        });
        self.metadata_job = Some(BackgroundJob {
            receiver,
            completed: 0,
            failed: 0,
            first_failure: None,
            total,
            generation,
            cancel,
        });
        self.refresh_job_notice();
    }
    fn navigate(&mut self, direction: isize, ctx: &EguiContext) {
        if self.entries.is_empty() { return; }
        let last = self.entries.len() as isize - 1;
        let target = self.selected_index().map_or(0, |current| {
            (current as isize + direction).clamp(0, last) as usize
        });
        self.jump_to(target, ctx);
    }
    fn jump_to(&mut self, index: usize, ctx: &EguiContext) {
        if index >= self.entries.len() { return; }
        self.select(index, ctx);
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
    fn poll_rotation_thumbnails(&mut self) {
        let entries = &self.all_entries;
        let cache = &mut self.thumb_cache;
        let stale = &mut self.stale_thumbnails;
        let notice = &mut self.notice;
        self.rotation_thumbnails.poll(|path, stamp, result| match result {
            Ok(()) => {
                cache.invalidate(&path);
                if entries.iter().any(|entry| entry.path == path && (entry.mtime, entry.size) == stamp) {
                    stale.remove(&path);
                }
            }
            Err(error) => *notice = Some(format!("Orientation saved, but thumbnail update failed for {}: {error:#}", path.display())),
        });
    }

    fn poll_background_jobs(&mut self) {
        let current_gen = self.job_generation.load(Ordering::Relaxed);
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

        let stale_thumbnails = &mut self.stale_thumbnails;
        let thumb_cache = &mut self.thumb_cache;
        let thumb_done = self.thumbnail_job.as_mut().is_some_and(|job| {
            job.poll_finished(|path| {
                stale_thumbnails.remove(&path);
                thumb_cache.invalidate(&path);
            })
        });
        let metadata_refresh_paths = &mut self.metadata_refresh_paths;
        let meta_done = self.metadata_job.as_mut().is_some_and(|job| {
            job.poll_finished(|path| { metadata_refresh_paths.remove(&path); })
        });

        let cache_result = self.cache_check_job.as_ref().map(|job| job.receiver.try_recv());
        if matches!(cache_result, Some(Err(mpsc::TryRecvError::Disconnected))) {
            self.cache_check_job = None;
            self.notice = Some("Cache check stopped before returning a result.".into());
        }
        if let Some(Ok(result)) = cache_result {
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
                        } else if self.thumbnail_job.is_none() {
                            self.start_thumbnail_job(paths, false);
                        }
                    }
                    CacheCheckResult::Meta(paths) => {
                        if paths.is_empty() {
                            self.notice = None;
                        } else {
                            self.start_metadata_job(paths);
                        }
                    }
                }
            }
        }

        if thumb_done {
            if let Some(job) = self.thumbnail_job.take() {
                if !job.cancel.load(Ordering::Relaxed) {
                    self.notice = Some(job.summary("Thumbnail update"));
                    // Metadata waits for thumbs so both don't thrash disk/DB together.
                    self.start_cache_check(CacheCheckKind::Meta);
                }
            }
        }
        if meta_done {
            if let Some(job) = self.metadata_job.take() {
                if !job.cancel.load(Ordering::Relaxed) {
                    self.notice = Some(job.summary("Metadata cache update"));
                    // New sidecars may change which images match the active filter.
                    self.apply_view_filter(None);
                    if !self.show_full_meta {
                        self.refresh_selection_metadata();
                    }
                    // Do not immediately rescan: persistent failures would otherwise
                    // be retried forever. A later folder scan or manual rebuild can retry.
                }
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
    fn selected_index(&self) -> Option<usize> {
        self.selected.as_ref().map(|selected| selected.index)
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.selected.as_ref().map(|selected| selected.path.clone())
    }
    fn queue_file_drag(&mut self, paths: Vec<PathBuf>, ctx: &EguiContext) {
        if !paths.is_empty() {
            // Native drag-out takes over the pointer, including the release event.
            ctx.stop_dragging();
            self.pending_file_drag = paths;
        }
    }

    fn run_pending_file_drag(&mut self, ctx: &EguiContext) {
        let paths = std::mem::take(&mut self.pending_file_drag);
        if paths.is_empty() { return; }
        match file_drag::drag_files(&paths) {
            Ok(true) => self.start_folder_scan(),
            Ok(false) => {}
            Err(error) => self.notice = Some(format!("{error:#}")),
        }
        ctx.request_repaint();
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Stop bulk work before the rotation worker flushes its saved edits.
        self.cancel_background_jobs();
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &EguiContext, _frame: &mut eframe::Frame) {
        // Stop disk-heavy workers immediately so the window can close while jobs were running.
        if ctx.input(|input| input.viewport().close_requested()) {
            self.cancel_background_jobs();
        }
        self.poll_browse_workers(ctx);
        self.poll_open_requests(ctx);
        self.ensure_folder_watch(ctx);
        self.poll_folder_changes(ctx);
        self.poll_background_jobs();
        self.poll_rotation_thumbnails();
        self.thumb_cache.poll(ctx);
        if self.thumbnail_job.is_some()
            || self.metadata_job.is_some()
            || self.cache_check_job.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Left/Right move the selection in both modes. Up/Down move by grid row
        // in Thumbnails only — Filmstrip keeps those keys for zoom.
        // Home/End jump to first/last. Arrow/Home/End also scroll the selection into view.
        let filter_edit_id = egui::Id::new("view-filter-text");
        if !self.config_open && !ctx.memory(|memory| memory.has_focus(filter_edit_id)) {
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowLeft)) { self.navigate(-1, ctx); }
            if ctx.input(|input| input.key_pressed(egui::Key::ArrowRight)) { self.navigate(1, ctx); }
            if ctx.input(|input| input.key_pressed(egui::Key::Home)) { self.jump_home(ctx); }
            if ctx.input(|input| input.key_pressed(egui::Key::End)) { self.jump_end(ctx); }
            if self.mode == Mode::Thumbnails {
                let step = self.thumb_columns.max(1) as isize;
                if ctx.input(|input| input.key_pressed(egui::Key::ArrowUp)) { self.navigate(-step, ctx); }
                if ctx.input(|input| input.key_pressed(egui::Key::ArrowDown)) { self.navigate(step, ctx); }
                if !self.entries.is_empty()
                    && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::A))
                {
                    let primary = self.selected_index().unwrap_or(0);
                    self.thumbnail_selection.select_all(&self.entries, primary);
                    self.focus_selection(Some(primary));
                }
            }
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
                    let thumbs_busy = self.thumbnail_job.is_some() || self.folder_scan.is_busy();
                    let meta_busy = self.metadata_job.is_some() || self.folder_scan.is_busy();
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
                                .id(filter_edit_id)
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
                        self.queue_text_filter(ctx);
                    }
                }
                ui.separator();
                ui.checkbox(&mut self.show_tree, "Folders");
                ui.checkbox(&mut self.show_info, "Info");
                let full_meta_toggle = ui
                    .checkbox(&mut self.show_full_meta, "Full meta")
                    .on_hover_text("Show raw embedded metadata (EXIF / XMP / PNG) for parser authoring");
                if full_meta_toggle.changed() {
                    self.refresh_selection_metadata();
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
        // A native drag runs its own message loop; do not enter it from a widget callback.
        self.run_pending_file_drag(ctx);
    }
}

/// Folder tree with selection separated from expand/collapse.
/// Clicking the name opens that folder; chevron icons only toggle children.
fn folder_tree(ui: &mut egui::Ui, app: &mut App, dir: &Path, changed: &mut bool) {
    let name = dir.file_name().unwrap_or_else(|| dir.as_os_str()).to_string_lossy().to_string();
    let is_selected = dir == app.folder;
    let on_path = app.folder.starts_with(dir);
    // Ancestors of the active folder stay open so the user can navigate back down.
    let open = if on_path && !is_selected {
        true
    } else if let Some(forced) = app.folder_open.get(dir).copied() {
        forced
    } else {
        on_path
    };
    let children = app.tree_children(dir, open);
    let has_children = children.as_ref().is_none_or(|children| !children.is_empty());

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
        ui.indent(egui::Id::new(("folder-indent", dir.to_path_buf())), |ui| {
            if let Some(children) = children {
                for child in children {
                    folder_tree(ui, app, &child, changed);
                }
            } else {
                ui.weak("Loading folders…");
            }
        });
    }
}

fn thumbnails_ui(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    ui.heading(app.folder.display().to_string());
    if app.folder_scan.is_busy() && app.entries.is_empty() {
        ui.label("Scanning folder…");
    } else if app.filter_due.is_some() || app.filter_worker.is_busy() {
        ui.label("Filtering images…");
    } else if app.view_filter.is_active() {
        ui.label(format!(
            "{} of {} image(s)",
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
        ui.label(format!("{} image(s)", app.entries.len()));
    }
    ui.weak(format!("{} selected · Ctrl/Shift+click to select · drag files out · double-click to open viewer", app.thumbnail_selection.len()));
    const TILE: f32 = 166.0;
    const COLUMN: f32 = 184.0;
    const ROW: f32 = 200.0;
    let columns = (ui.available_width() / COLUMN).max(1.0) as usize;
    app.thumb_columns = columns;
    let count = app.entries.len();
    let rows = count.div_ceil(columns);
    let mut scroll = ScrollArea::vertical().id_salt("thumb-grid");
    if let Some(index) = take_thumb_scroll_target(app) {
        scroll = scroll.vertical_scroll_offset(centered_slot_offset(index / columns, ROW, rows, ui.available_height()));
    }
    scroll.show_viewport(ui, |ui, viewport| {
        let origin = ui.max_rect().min;
        ui.set_min_height(rows as f32 * ROW);
        for row in visible_slots(viewport.min.y, viewport.max.y, ROW, rows) {
            let start = row * columns;
            for index in start..(start + columns).min(count) {
                let pos = origin + egui::vec2(((index - start) as f32) * COLUMN, row as f32 * ROW);
                let rect = egui::Rect::from_min_size(pos, Vec2::splat(TILE));
                let caption = egui::Rect::from_min_size(pos + egui::vec2(0.0, TILE), egui::vec2(TILE, 20.0));
                thumbnail_slot(ui, app, ctx, index, rect, Some(caption));
            }
        }
    });
}

fn filmstrip_ui(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext) {
    if app.selected.is_none() && !app.entries.is_empty() { app.select(0, ctx); }
    app.ensure_selected_texture(ctx);
    let handle_drag = app.selected.is_some() && file_drag_handle(ui);
    let image_height = (ui.available_height() - 195.0).max(100.0);
    let mut image_drag = false;
    if let Some(t) = &app.image_texture {
        image_drag = zoomable_image(ui, t, &mut app.film_view, Vec2::new(ui.available_width(), image_height));
    } else {
        ui.allocate_ui(Vec2::new(ui.available_width(), image_height), |ui| {
            ui.centered_and_justified(|ui| { ui.label(app.preview_status()); });
        });
    }
    if (handle_drag || image_drag) && let Some(path) = app.selected_path() {
        app.queue_file_drag(vec![path], ctx);
    }
    ui.separator();
    const TILE: f32 = 116.0;
    const SLOT: f32 = 124.0;
    let count = app.entries.len();
    let width = ui.available_width();
    let margin = ((width - count as f32 * SLOT) / 2.0).max(0.0);
    let mut scroll = ScrollArea::horizontal().id_salt("filmstrip-scroll");
    if let Some(index) = take_thumb_scroll_target(app) {
        scroll = scroll.horizontal_scroll_offset(centered_slot_offset(index, SLOT, count, width));
    }
    scroll.show_viewport(ui, |ui, viewport| {
        let origin = ui.max_rect().min + egui::vec2(margin, 0.0);
        ui.set_min_size(egui::vec2(count as f32 * SLOT + margin, TILE));
        for index in visible_slots(viewport.min.x - margin, viewport.max.x - margin, SLOT, count) {
            let rect = egui::Rect::from_min_size(origin + egui::vec2(index as f32 * SLOT, 0.0), Vec2::splat(TILE));
            thumbnail_slot(ui, app, ctx, index, rect, None);
        }
    });
}

fn take_thumb_scroll_target(app: &mut App) -> Option<usize> {
    if std::mem::take(&mut app.scroll_selection_into_view) {
        app.selected_index()
    } else {
        None
    }
}

fn centered_slot_offset(index: usize, pitch: f32, count: usize, viewport: f32) -> f32 {
    (((index as f32 + 0.5) * pitch) - viewport / 2.0)
        .clamp(0.0, (count as f32 * pitch - viewport).max(0.0))
}

fn visible_slots(min: f32, max: f32, pitch: f32, count: usize) -> std::ops::Range<usize> {
    let start = ((min / pitch).floor() as usize).min(count);
    let end = ((max / pitch).ceil() as usize).clamp(start, count);
    start..end
}

fn thumbnail_slot(ui: &mut egui::Ui, app: &mut App, ctx: &EguiContext, index: usize, rect: egui::Rect, caption: Option<egui::Rect>) {
    let entry = &app.entries[index];
    let hit_rect = caption.map_or(rect, |caption| rect.union(caption));
    let response = ui.interact(hit_rect, ui.make_persistent_id(("thumbnail", &entry.path)), egui::Sense::click_and_drag());
    let primary = app.selected_index() == Some(index);
    let grid = app.mode == Mode::Thumbnails;
    let selected = if grid { app.thumbnail_selection.contains(&entry.path) } else { primary };
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::ImageButton, true, selected, &entry.name));
    let response = response.on_hover_text(if grid {
        "Drag selected files into Explorer or another app. Ctrl+click toggles; Shift+click selects a range."
    } else {
        "Drag this file into Explorer or another app."
    });
    let visuals = ui.style().interact(&response);
    let (fill, mut stroke) = if selected {
        (ui.visuals().selection.bg_fill, ui.visuals().selection.stroke)
    } else {
        (visuals.weak_bg_fill, visuals.bg_stroke)
    };
    if primary && grid && app.thumbnail_selection.len() > 1 { stroke.width = stroke.width.max(2.0); }
    ui.painter().rect_filled(rect, 3.0, fill);
    if let Some(texture) = app.thumbnail(index) {
        let size = texture.size_vec2();
        let scale = (rect.width() - 6.0) / size.x.max(size.y);
        ui.painter().image(texture.id(), egui::Rect::from_center_size(rect.center(), size * scale),
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
    } else {
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "…",
            egui::TextStyle::Body.resolve(ui.style()), visuals.text_color());
    }
    ui.painter().rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    if let Some(caption) = caption {
        ui.put(caption, egui::Label::new(egui::RichText::new(&app.entries[index].name).small())
            .truncate().sense(egui::Sense::hover()));
    }

    if response.drag_started_by(egui::PointerButton::Primary) {
        app.drag_thumbnail(index, ctx);
    } else if response.clicked() {
        let modifiers = ui.input(|input| input.modifiers);
        if grid { app.click_thumbnail(index, modifiers, ctx); } else { app.select(index, ctx); }
        if response.double_clicked() && !modifiers.command && !modifiers.shift {
            app.viewer_open = true;
        }
    }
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
                start_file_drag = app.selected.is_some() && file_drag_handle(ui);
                if let Some(t) = &texture {
                    start_file_drag |= zoomable_image(ui, t, &mut app.viewer_view, ui.available_size());
                } else {
                    ui.label(app.preview_status());
                }
                if start_file_drag { viewer_ctx.stop_dragging(); }
            });
        },
    );
    // Apply after the viewport callback so we can reload textures on the root ctx.
    if rotate_cw {
        app.rotate_selected(1, ctx);
    } else if rotate_ccw {
        app.rotate_selected(3, ctx);
    }
    if start_file_drag && let Some(path) = app.selected_path() {
        app.queue_file_drag(vec![path], ctx);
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
            if let Some(error) = &app.config.load_error {
                ui.label(error);
                ui.label("Correct the file and restart comruvi to edit settings.");
                return;
            }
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
    if save && let Some(draft) = app.config_draft.take() {
        match app.apply_config_draft(&draft) {
            Ok(()) => open = false,
            Err(error) => {
                app.notice = Some(format!("Could not save config: {error:#}"));
                app.config_draft = Some(draft);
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

fn file_drag_handle(ui: &mut egui::Ui) -> bool {
    ui.add(egui::Button::new("Drag file").sense(egui::Sense::click_and_drag()))
        .on_hover_text("Drag the original image to a folder or into an application such as ComfyUI")
        .drag_started_by(egui::PointerButton::Primary)
}

/// Draw an image into a clipped viewport with independent zoom and pan state.
/// `None` scale means "fit viewport"; `Some(1.0)` means original pixels.
/// Returns true when Shift+drag should start an OS file drag-out (ComfyUI drop).
fn zoomable_image(
    ui: &mut egui::Ui,
    texture: &TextureHandle,
    view: &mut ViewTransform,
    desired_size: Vec2,
) -> bool {
    let response = ui.allocate_response(desired_size, egui::Sense::drag());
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
    let start_file_drag = shift && response.drag_started_by(egui::PointerButton::Primary);
    if response.dragged_by(egui::PointerButton::Primary) && !shift { view.pan += response.drag_delta(); }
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
    let offer_workflow = m.has_workflow.unwrap_or_else(|| {
        // Old cache entries do not have a flag. Offer a lazy lookup for PNGs.
        app.selected.as_ref().and_then(|selected| selected.path.extension())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    });
    let mut filter_changed = false;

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
                                filter_changed = true;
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
        if offer_workflow {
            if ui.button("Copy workflow").clicked() {
                app.copy_selected_workflow();
            }
            ui.label(egui::RichText::new("Drag the thumbnail or the ‘Drag file’ handle into ComfyUI to open the workflow.").small().weak());
            ui.separator();
        }
    });
    if filter_changed {
        app.apply_view_filter(Some(ctx));
    }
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

fn prepare_raw_json(metadata: &Metadata, cancel: &Cancellation) -> RawJson {
    metadata.raw.iter().take_while(|_| !cancel.is_cancelled()).map(|(key, value)| {
        if key.starts_with("exif:") || key.starts_with("xmp:") { return None; }
        serde_json::from_str(value).ok()
    }).collect()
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
                ui.label(if app.selection_meta_worker.is_busy() {
                    "Loading metadata…"
                } else {
                    "No embedded metadata found in this file."
                });
                return;
            }
            for (index, (key, value)) in app.metadata.raw.iter().enumerate() {
                let parsed = app.raw_json.get(index).and_then(Option::as_ref);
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
                        let pretty = parsed.and_then(|parsed| serde_json::to_string_pretty(parsed).ok());
                        copy(pretty.as_deref().unwrap_or(value));
                    }
                });
                if let Some(parsed) = parsed {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(30, 30, 30))
                        .inner_margin(8.0)
                        .corner_radius(4.0)
                        .show(ui, |ui| {
                            ui.set_max_width(panel_w - 16.0);
                            render_json_value(ui, parsed, 0);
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

// The caller resolves the folder first; a different spelling of the parent
// does not require canonicalizing each image on the UI thread.
fn find_entry(entries: &[Entry], path: &Path) -> Option<usize> {
    let name = path.file_name()?;
    entries.iter().position(|entry| entry.path.file_name() == Some(name)).or_else(|| {
        if cfg!(windows) {
            entries.iter().position(|entry| entry.path.file_name().is_some_and(|candidate| candidate.eq_ignore_ascii_case(name)))
        } else {
            None
        }
    })
}

fn metadata_status(file: &str, status: &str) -> Metadata {
    Metadata {
        fields: vec![("File".into(), file.into()), ("Status".into(), status.into())],
        ..Metadata::default()
    }
}

fn scan_child_folders(dir: &Path, cancel: &Cancellation) -> Vec<PathBuf> {
    let mut children: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten()
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|entry| {
            let name = entry.file_name();
            if name == ".thumbnails" || name == ".metadata" { return None; }
            // DirEntry::file_type avoids an extra attribute lookup on many filesystems.
            let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or_else(|_| entry.path().is_dir());
            is_dir.then(|| entry.path())
        })
        .collect();
    children.sort_by_cached_key(|path| path.file_name().unwrap_or_default().to_string_lossy().to_lowercase());
    children
}

fn scan_images(folder: &Path, cancel: &Cancellation) -> Result<Vec<Entry>> {
    let mut files: Vec<_> = fs::read_dir(folder)?
        .flatten()
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|entry| {
            let path = entry.path();
            if !is_image(&path) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta.modified().ok();
            let mtime = modified
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            Some(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path,
                modified,
                mtime,
                size: meta.len(),
            })
        })
        .collect();
    if !cancel.is_cancelled() {
        files.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.path.clone()));
    }
    Ok(files)
}

fn thumbnail_needs_rebuild(
    entry: &Entry,
    mode: ThumbnailMode,
    root: &Path,
    force: &BTreeSet<PathBuf>,
) -> bool {
    force.contains(&entry.path)
        || !thumbnail_path_for_stamp(&entry.path, mode, root, entry.mtime, entry.size).exists()
}

fn take_due_folder_rescan(pending: &mut Option<Instant>, now: Instant, jobs_running: bool) -> bool {
    if jobs_running || !pending.is_some_and(|since| now - since >= Duration::from_millis(400)) {
        return false;
    }
    *pending = None;
    true
}

/// Ignore reads, cache-dir writes and pure "watched root" noise.
fn folder_event_relevant(event: &Event, watched_folder: Option<&Path>) -> bool {
    if event.need_rescan() {
        return true;
    }
    if let notify::EventKind::Access(kind) = event.kind {
        if !matches!(kind, notify::event::AccessKind::Close(notify::event::AccessMode::Write)) {
            return false;
        }
    }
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

fn load_display_image(path: &Path, store: &MetaStore, cancel: &Cancellation) -> Result<Option<ColorImage>> {
    if cancel.is_cancelled() { return Ok(None); }
    let quarters = store.display_orientation(path);
    if cancel.is_cancelled() { return Ok(None); }
    // The image crate's blocking decode cannot be interrupted. Skip the pixel
    // copies that would otherwise follow it when the selection has changed.
    let image = image::open(path)?;
    if cancel.is_cancelled() { return Ok(None); }
    let image = apply_quarter_turns(image, quarters);
    if cancel.is_cancelled() { return Ok(None); }
    let rgba = image.into_rgba8();
    if cancel.is_cancelled() { return Ok(None); }
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())))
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

#[cfg(test)]
mod correction_tests {
    use super::*;
    use crate::test_fixtures::TempDir;

    #[test]
    fn config_roundtrip_keeps_installer_keys_and_toml_paths() {
        let config = Config::from_toml(r#"
            version = 0.16
            parserdir = "C:\\Users\\Jane\\parsers" # installer-style escape
            lastfolder = '\\server\share\folder=one'
            quick1 = 'D:\bilder\eins'
            quick8 = 'D:\bilder\zwei'
            fontsize = 18
            fonttype = "quoted \"font\""
            thumbnails = "distributed"
            metadata = "files"
        "#).unwrap();
        assert_eq!(config.parserdir, Path::new(r"C:\Users\Jane\parsers"));
        assert_eq!(config.lastfolder.as_deref(), Some(Path::new(r"\\server\share\folder=one")));
        assert_eq!(config.favorites, [Path::new(r"D:\bilder\eins"), Path::new(r"D:\bilder\zwei")]);
        let serialized = config.to_toml().unwrap();
        assert!(serialized.contains("quick0"));
        assert!(serialized.contains("quick1"));
        let reloaded = Config::from_toml(&serialized).unwrap();
        assert_eq!(reloaded.parserdir, config.parserdir);
        assert_eq!(reloaded.lastfolder, config.lastfolder);
        assert_eq!(reloaded.favorites, config.favorites);
        assert_eq!(reloaded.fontsize, 18);
        assert_eq!(reloaded.fonttype, "quoted \"font\"");
        assert_eq!(reloaded.thumbnails, ThumbnailMode::Distributed);
        assert_eq!(reloaded.metadata, MetadataMode::Files);
    }

    #[test]
    fn config_does_not_replace_malformed_settings() {
        let dir = TempDir::new(&std::env::temp_dir());
        for malformed in [b"lastfolder = \"unterminated".as_slice(), b"fontsize = false"] {
            let path = dir.write("config.toml", malformed);
            let mut config = Config::load(&path);
            assert!(config.load_error.is_some());
            config.lastfolder = Some(dir.path().into());
            assert!(config.save_to(&path).is_err());
            assert_eq!(fs::read(path).unwrap(), malformed);
        }
        let new_path = dir.path().join("new.toml");
        let config = Config::load(&new_path);
        config.save_to(&new_path).unwrap();
        assert!(Config::load(&new_path).load_error.is_none());
    }

    #[test]
    fn full_metadata_prepares_json_but_keeps_plain_values() {
        let metadata = Metadata {
            raw: vec![
                ("workflow".into(), r#"{"title":"é"}"#.into()),
                ("note".into(), "not JSON".into()),
                ("exif:ISO".into(), "100".into()),
            ],
            ..Metadata::default()
        };
        let parsed = prepare_raw_json(&metadata, &Cancellation::default());
        assert_eq!(parsed, vec![Some(serde_json::json!({"title": "é"})), None, None]);
        assert!(prepare_raw_json(&metadata, &Cancellation::cancelled()).is_empty());
    }

    #[test]
    fn cancelled_preview_does_not_try_to_open_source() {
        let dir = TempDir::new(&std::env::temp_dir());
        let path = dir.path().join("missing.png");
        let store = MetaStore::open(MetadataMode::Files, dir.path().join("unused.sqlite")).unwrap();
        assert!(load_display_image(&path, &store, &Cancellation::cancelled()).unwrap().is_none());
        assert!(load_display_image(&path, &store, &Cancellation::default()).is_err());
    }
}

#[cfg(test)]
mod gallery_layout_tests {
    use super::*;

    #[test]
    fn large_folders_only_visit_visible_slots_even_after_a_keyboard_jump() {
        let count = 100_000usize;
        let columns = 5;
        let rows = count.div_ceil(columns);
        let ctx = EguiContext::default();
        let bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(940.0, 600.0));
        let _ = ctx.run(egui::RawInput { screen_rect: Some(bounds), ..Default::default() }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let height = 240.0;
                let grid_offset = centered_slot_offset(rows - 1, 200.0, rows, height);
                let grid = ScrollArea::vertical().vertical_scroll_offset(grid_offset)
                    .max_height(height).show_viewport(ui, |ui, viewport| {
                        ui.set_min_height(rows as f32 * 200.0);
                        visible_slots(viewport.min.y, viewport.max.y, 200.0, rows)
                    });
                assert!(grid.inner.contains(&(rows - 1)));
                assert!(grid.inner.len() * columns <= 20);

                let width = ui.available_width();
                let strip_offset = centered_slot_offset(count - 1, 124.0, count, width);
                let strip = ScrollArea::horizontal().horizontal_scroll_offset(strip_offset)
                    .show_viewport(ui, |ui, viewport| {
                        ui.set_min_size(egui::vec2(count as f32 * 124.0, 116.0));
                        visible_slots(viewport.min.x, viewport.max.x, 124.0, count)
                    });
                assert!(strip.inner.contains(&(count - 1)));
                assert!(strip.inner.len() <= 9);
            });
        });
    }
}

#[cfg(test)]
mod folder_refresh_tests {
    use super::*;

    fn entry(path: PathBuf, nanos: u32) -> Entry {
        Entry {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path,
            modified: Some(UNIX_EPOCH + Duration::new(1, nanos)),
            mtime: 1,
            size: 10,
        }
    }

    #[test]
    fn detects_same_second_replacements_without_invalidating_other_images() {
        // Windows SystemTime only stores multiples of 100 ns.
        let before = [entry("changed.png".into(), 100), entry("keep.png".into(), 100), entry("old.png".into(), 100)];
        let after = [entry("changed.png".into(), 200), entry("keep.png".into(), 100), entry("new.png".into(), 100)];
        assert_ne!(before, after);
        assert_eq!(changed_image_paths(&before, &after), BTreeSet::from([PathBuf::from("changed.png")]));
    }

    #[test]
    fn filtering_preserves_identity_not_the_old_index() {
        let first = entry("first.png".into(), 0);
        let second = entry("second.png".into(), 0);
        let selected = Selection { path: first.path.clone(), index: 0 };
        assert_eq!(selected.index_in(std::slice::from_ref(&second)), None);
        assert_eq!(selected.index_in(&[second, first]), Some(1));
    }

    #[test]
    fn pending_change_waits_for_jobs_and_debounce() {
        let event_time = Instant::now();
        let mut pending = Some(event_time);
        let early = event_time + Duration::from_millis(100);
        let later = event_time + Duration::from_secs(1);
        assert!(!take_due_folder_rescan(&mut pending, early, false));
        assert!(!take_due_folder_rescan(&mut pending, later, true));
        assert_eq!(pending, Some(event_time));
        assert!(take_due_folder_rescan(&mut pending, later, false));
        assert_eq!(pending, None);
    }

    #[test]
    fn ignores_cache_noise_but_accepts_source_changes() {
        let root = Path::new("pictures");
        let event = |path| Event::new(notify::EventKind::Any).add_path(root.join(path));
        for path in [".thumbnails/image.png.png", ".metadata/image.png.json", ""] {
            assert!(!folder_event_relevant(&event(path), Some(root)));
        }
        assert!(folder_event_relevant(&event("image.png"), Some(root)));
        let rename = event("old.png").add_path(root.join("new.png"));
        assert!(folder_event_relevant(&rename, Some(root)));
    }

    #[test]
    fn changed_sources_rebuild_even_if_thumbnail_exists_in_either_mode() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("comruvi-thumb-test-{}-{nonce}", std::process::id()));
        let entry = entry(root.join("image.png"), 1);
        let force = BTreeSet::from([entry.path.clone()]);
        for mode in [ThumbnailMode::Central, ThumbnailMode::Distributed] {
            let dest = thumbnail_path_for_stamp(&entry.path, mode, &root, entry.mtime, entry.size);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(dest, b"old thumbnail").unwrap();
            assert!(!thumbnail_needs_rebuild(&entry, mode, &root, &BTreeSet::new()));
            assert!(thumbnail_needs_rebuild(&entry, mode, &root, &force));
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod background_job_tests {
    use super::*;

    fn job(total: usize, receiver: Receiver<std::result::Result<PathBuf, ImageJobFailure>>) -> BackgroundJob {
        BackgroundJob {
            receiver,
            completed: 0,
            failed: 0,
            first_failure: None,
            total,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn batch_finishes_with_successes_and_failures() {
        let (sender, receiver) = mpsc::channel();
        let mut job = job(2, receiver);
        assert!(!job.poll_finished(|_| {}));
        sender.send(Ok(PathBuf::from("updated.png"))).unwrap();
        assert!(!job.poll_finished(|path| assert_eq!(path, Path::new("updated.png"))));
        sender.send(Err(ImageJobFailure {
            path: PathBuf::from("unwritable.png"),
            error: anyhow::anyhow!("cannot write cache"),
        })).unwrap();
        assert!(job.poll_finished(|_| {}));
        assert_eq!(job.summary("Metadata cache update"),
            "Metadata cache update stopped: 1 updated, 1 failed. First error: unwritable.png: cannot write cache");
    }

    #[test]
    fn disconnected_worker_finishes_with_unreported_images() {
        let (sender, receiver) = mpsc::channel();
        let mut job = job(3, receiver);
        sender.send(Ok(PathBuf::from("updated.png"))).unwrap();
        drop(sender);
        assert!(job.poll_finished(|_| {}));
        assert_eq!(job.summary("Metadata cache update"),
            "Metadata cache update stopped: 1 updated, 0 failed, 2 unfinished (worker stopped early)");
    }
}
