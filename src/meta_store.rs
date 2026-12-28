//! Metadata cache backends: per-folder `.metadata` JSON files, or a central SQLite DB.
//!
//! DB records are keyed by a path-independent id derived from file name + mtime + size,
//! so moving an image between folders keeps its cached metadata.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::meta_parsers::{
    exif_orientation, exif_to_quarter_turns, load_cached_image_meta_file, metadata_cache_path,
    read_metadata, source_stamp, write_cached_image_meta_file, write_image_metadata_cache_file, CachedImageMeta,
    ParserConfig, METADATA_CACHE_VERSION, ORIENTATION_CACHE_VERSION,
};

pub const SCHEMA_VERSION: i32 = 3;

#[derive(Deserialize, Serialize)]
struct OrientationOverride {
    source_mtime: u64,
    source_size: u64,
    orientation: u8,
}

fn orientation_override_path(image: &Path) -> PathBuf {
    metadata_cache_path(image).with_extension("orientation.json")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataMode {
    Files,
    Db,
}

impl MetadataMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "db" | "database" | "sqlite" => Self::Db,
            _ => Self::Files,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Db => "db",
        }
    }
}

/// Default SQLite path: `%LOCALAPPDATA%\comruvi\metadata.sqlite` on Windows,
/// `~/.local/share/comruvi/metadata.sqlite` elsewhere.
pub fn default_metadata_db_path() -> PathBuf {
    local_comruvi_dir().join("metadata.sqlite")
}

/// Default central thumbnail root: `%LOCALAPPDATA%\comruvi\thumbnails\` on Windows.
pub fn default_thumbnail_folder() -> PathBuf {
    local_comruvi_dir().join("thumbnails")
}

fn local_comruvi_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("comruvi");
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("comruvi")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailMode {
    /// Per-folder `.thumbnails/<filename>.png` (Geeqie-compatible).
    Distributed,
    /// Central tree: `<root>/<aa>/<bb>/<id>.png` using the metadata content id.
    Central,
}

impl ThumbnailMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            // Accept the common typo from docs/config experiments.
            "central" | "center" | "shared" => Self::Central,
            "distributed" | "ditributed" | "local" | "folder" => Self::Distributed,
            _ => Self::Distributed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Distributed => "distributed",
            Self::Central => "central",
        }
    }
}

/// Resolve the thumbnail path with a known source stamp (no additional stat).
pub fn thumbnail_path_for_stamp(
    image: &Path,
    mode: ThumbnailMode,
    central_root: &Path,
    mtime: u64,
    size: u64,
) -> PathBuf {
    match mode {
        ThumbnailMode::Distributed => {
            let name = image
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".into());
            image
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".thumbnails")
                .join(format!("{name}.png"))
        }
        ThumbnailMode::Central => {
            let file_name = image
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".into());
            let id = image_record_id(&file_name, mtime, size);
            // Two-level fan-out: ab/cd/<full-id>.png
            let a = id.get(0..2).unwrap_or("00");
            let b = id.get(2..4).unwrap_or("00");
            central_root.join(a).join(b).join(format!("{id}.png"))
        }
    }
}

/// Stable id: SHA-256 hex of `file_name \\0 mtime_le \\0 size_le` (no directory).
pub fn image_record_id(file_name: &str, mtime: u64, size: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file_name.as_bytes());
    hasher.update([0]);
    hasher.update(mtime.to_le_bytes());
    hasher.update([0]);
    hasher.update(size.to_le_bytes());
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn file_name_of(image: &Path) -> String {
    image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".into())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

enum Backend {
    Files,
    Db { conn: Mutex<Connection> },
}

/// Process-wide metadata cache (files or SQLite).
pub struct MetaStore {
    backend: Backend,
    mode: MetadataMode,
    db_path: PathBuf,
}

impl MetaStore {
    pub fn open(mode: MetadataMode, db_path: PathBuf) -> Result<Self> {
        let backend = match mode {
            MetadataMode::Files => Backend::Files,
            MetadataMode::Db => {
                if let Some(parent) = db_path.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                let conn = Connection::open(&db_path)
                    .with_context(|| format!("opening metadata db {}", db_path.display()))?;
                conn.execute_batch(
                    "
                    PRAGMA journal_mode=WAL;
                    PRAGMA foreign_keys=ON;
                    ",
                )?;
                migrate(&conn)?;
                Backend::Db {
                    conn: Mutex::new(conn),
                }
            }
        };
        Ok(Self {
            backend,
            mode,
            db_path,
        })
    }

    pub fn mode(&self) -> MetadataMode {
        self.mode
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    #[cfg(test)]
    pub fn is_stale(&self, image: &Path) -> bool {
        match source_stamp(image) {
            Ok((mtime, size)) => self.is_stale_with_stamp(image, mtime, size),
            Err(_) => true,
        }
    }

    /// Like [`Self::is_stale`], but skips a filesystem stat when mtime/size are known.
    pub fn is_stale_with_stamp(&self, image: &Path, mtime: u64, size: u64) -> bool {
        match &self.backend {
            Backend::Files => {
                crate::meta_parsers::metadata_cache_is_stale_file(image, mtime, size)
            }
            Backend::Db { conn } => {
                let id = image_record_id(&file_name_of(image), mtime, size);
                let Ok(conn) = conn.lock() else {
                    return true;
                };
                match conn
                    .query_row(
                        "SELECT cache_version, source_mtime, source_size FROM images WHERE id = ?1",
                        params![id],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)? as u32,
                                row.get::<_, i64>(1)? as u64,
                                row.get::<_, i64>(2)? as u64,
                            ))
                        },
                    )
                    .optional()
                {
                    Ok(Some((version, cached_mtime, cached_size))) => {
                        version != METADATA_CACHE_VERSION
                            || cached_mtime != mtime
                            || cached_size != size
                    }
                    _ => true,
                }
            }
        }
    }

    #[cfg(test)]
    pub fn load(&self, image: &Path) -> Option<CachedImageMeta> {
        let (mtime, size) = source_stamp(image).ok()?;
        self.load_with_stamp(image, mtime, size)
    }

    pub fn load_fresh(&self, image: &Path) -> Option<CachedImageMeta> {
        let (mtime, size) = source_stamp(image).ok()?;
        self.load_with_stamp(image, mtime, size).filter(|cached| cached.is_current(mtime, size))
    }

    fn load_with_stamp(&self, image: &Path, mtime: u64, size: u64) -> Option<CachedImageMeta> {
        match &self.backend {
            Backend::Files => load_cached_image_meta_file(image),
            Backend::Db { conn } => {
                let id = image_record_id(&file_name_of(image), mtime, size);
                let conn = conn.lock().ok()?;
                load_db_row(&conn, &id)
            }
        }
    }

    pub fn write(&self, image: &Path, cached: &CachedImageMeta) -> Result<()> {
        match &self.backend {
            Backend::Files => {
                write_cached_image_meta_file(image, cached)?;
                Ok(())
            }
            Backend::Db { conn } => {
                let conn = conn.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
                upsert_db_row(&conn, image, cached)
            }
        }
    }

    /// Parse translators and persist cache for `image`.
    pub fn write_image_cache(&self, image: &Path, parsers: &[ParserConfig]) -> Result<()> {
        match &self.backend {
            Backend::Files => {
                write_image_metadata_cache_file(image, parsers)?;
                Ok(())
            }
            Backend::Db { .. } => {
                let (mtime, size) = source_stamp(image)?;
                let orientation = self
                    .load_with_stamp(image, mtime, size)
                    .filter(|cached| {
                        cached.version >= ORIENTATION_CACHE_VERSION
                            && cached.source_mtime == mtime
                            && cached.source_size == size
                    })
                    .map(|cached| cached.orientation % 4)
                    .unwrap_or_else(|| exif_to_quarter_turns(exif_orientation(image)));
                let meta = read_metadata(image, parsers)?;
                let cached = CachedImageMeta {
                    version: METADATA_CACHE_VERSION,
                    source_mtime: mtime,
                    source_size: size,
                    parser: meta.parser.clone(),
                    positive: field_value(&meta.fields, "Positive prompt").map(str::to_string),
                    negative: field_value(&meta.fields, "Negative prompt").map(str::to_string),
                    loras: derive_loras(&meta.fields, false),
                    loras_active: derive_loras(&meta.fields, true),
                    fields: meta.fields,
                    orientation,
                    has_workflow: meta.has_workflow,
                    raw_search: meta
                        .raw
                        .iter()
                        .flat_map(|(k, v)| [k.as_str(), v.as_str()])
                        .collect::<Vec<_>>()
                        .join("\n")
                        .to_ascii_lowercase(),
                };
                self.write(image, &cached)
            }
        }
    }

    pub fn display_orientation(&self, image: &Path) -> u8 {
        match source_stamp(image) {
            Ok(stamp) => self.display_orientation_with_stamp(image, stamp),
            Err(_) => exif_to_quarter_turns(exif_orientation(image)),
        }
    }

    pub fn display_orientation_with_stamp(&self, image: &Path, (mtime, size): (u64, u64)) -> u8 {
        self.stored_orientation(image, mtime, size)
            .map(|orientation| orientation % 4)
            .unwrap_or_else(|| exif_to_quarter_turns(exif_orientation(image)))
    }

    fn stored_orientation(&self, image: &Path, mtime: u64, size: u64) -> Option<u8> {
        match &self.backend {
            Backend::Files => {
                if let Some(saved) = fs::read(orientation_override_path(image))
                    .ok()
                    .and_then(|data| serde_json::from_slice::<OrientationOverride>(&data).ok())
                    .filter(|saved| saved.source_mtime == mtime && saved.source_size == size)
                {
                    return Some(saved.orientation);
                }
                let cached = load_cached_image_meta_file(image)?;
                (cached.version >= ORIENTATION_CACHE_VERSION
                    && cached.source_mtime == mtime
                    && cached.source_size == size)
                    .then_some(cached.orientation)
            }
            Backend::Db { conn } => {
                let id = image_record_id(&file_name_of(image), mtime, size);
                let conn = conn.lock().ok()?;
                // Prefer the override, then fall back to legacy rows without
                // loading metadata fields or LoRAs.
                conn.query_row(
                    "SELECT COALESCE(
                        (SELECT orientation FROM orientation_overrides WHERE image_id = ?1),
                        (SELECT orientation FROM images WHERE id = ?1 AND cache_version >= ?2)
                    )",
                    params![id, ORIENTATION_CACHE_VERSION],
                    |row| row.get::<_, Option<u8>>(0),
                )
                .ok()?
            }
        }
    }

    /// Persist a display rotation without creating or changing any indexed metadata.
    #[cfg(test)]
    pub fn set_orientation(&self, image: &Path, orientation: u8) -> Result<()> {
        self.set_orientation_with_stamp(image, orientation, source_stamp(image)?)
    }

    pub fn set_orientation_with_stamp(&self, image: &Path, orientation: u8, (mtime, size): (u64, u64)) -> Result<()> {
        let orientation = orientation % 4;
        match &self.backend {
            Backend::Files => {
                let dest = orientation_override_path(image);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                let data = serde_json::to_vec(&OrientationOverride {
                    source_mtime: mtime,
                    source_size: size,
                    orientation,
                })?;
                let tmp = dest.with_extension("json.tmp");
                fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
                fs::rename(&tmp, &dest).with_context(|| format!("renaming {}", dest.display()))?;
            }
            Backend::Db { conn } => {
                let id = image_record_id(&file_name_of(image), mtime, size);
                let conn = conn.lock().map_err(|e| anyhow::anyhow!("db lock: {e}"))?;
                conn.execute(
                    "INSERT INTO orientation_overrides (image_id, orientation) VALUES (?1, ?2)
                     ON CONFLICT(image_id) DO UPDATE SET orientation = excluded.orientation",
                    params![id, orientation],
                )?;
            }
        }
        Ok(())
    }

    pub fn matches_filters(
        &self,
        image: &Path,
        file_name: &str,
        (mtime, size): (u64, u64),
        needle: &str,
        lora: Option<&str>,
    ) -> bool {
        // A filename match satisfies only the text clause, not the LoRA clause.
        let needle = if needle.is_empty() || file_name.to_ascii_lowercase().contains(needle) { "" } else { needle };
        if needle.is_empty() && lora.is_none() {
            return true;
        }
        match &self.backend {
            Backend::Files => {
                let Some(cached) = load_cached_image_meta_file(image) else { return false; };
                cached.source_mtime == mtime && cached.source_size == size
                    && lora.is_none_or(|lora| cached.active_lora_names().iter().any(|name| name.eq_ignore_ascii_case(lora)))
                    && (needle.is_empty() || cached.search_blob_lower().contains(needle))
            }
            Backend::Db { conn } => {
                let id = image_record_id(file_name, mtime, size);
                let Ok(conn) = conn.lock() else { return false; };
                conn.prepare_cached(
                    "SELECT 1 FROM images WHERE id = ?1 AND (?2 = '' OR instr(search_blob, ?2) > 0)
                       AND (?3 IS NULL OR EXISTS (SELECT 1 FROM image_loras
                            WHERE image_id = images.id AND active = 1 AND lower(name) = lower(?3)))",
                )
                .and_then(|mut stmt| stmt.query_row(params![id, needle, lora], |_| Ok(())))
                .optional()
                .ok()
                .flatten()
                .is_some()
            }
        }
    }
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS meta_schema (
            version INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS images (
            id TEXT PRIMARY KEY NOT NULL,
            file_name TEXT NOT NULL,
            source_mtime INTEGER NOT NULL,
            source_size INTEGER NOT NULL,
            cache_version INTEGER NOT NULL,
            parser TEXT,
            positive TEXT,
            negative TEXT,
            orientation INTEGER NOT NULL DEFAULT 0,
            fields_json TEXT NOT NULL,
            search_blob TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_images_file_name ON images(file_name);
        CREATE INDEX IF NOT EXISTS idx_images_stamp ON images(file_name, source_mtime, source_size);
        CREATE TABLE IF NOT EXISTS image_loras (
            image_id TEXT NOT NULL REFERENCES images(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (image_id, name)
        );
        CREATE INDEX IF NOT EXISTS idx_loras_active_name ON image_loras(active, name);
        CREATE TABLE IF NOT EXISTS orientation_overrides (
            image_id TEXT PRIMARY KEY NOT NULL,
            orientation INTEGER NOT NULL CHECK (orientation BETWEEN 0 AND 3)
        );
        ",
    )?;
    let version: Option<i32> = conn
        .query_row("SELECT version FROM meta_schema LIMIT 1", [], |row| row.get(0))
        .optional()?;
    if version.is_none_or(|version| version < SCHEMA_VERSION) {
        let tx = conn.unchecked_transaction()?;
        // NULL means a legacy row whose workflow availability has not been indexed.
        tx.execute("ALTER TABLE images ADD COLUMN has_workflow INTEGER", [])?;
        if version.is_some() {
            tx.execute("UPDATE meta_schema SET version = ?1", params![SCHEMA_VERSION])?;
        } else {
            tx.execute("INSERT INTO meta_schema (version) VALUES (?1)", params![SCHEMA_VERSION])?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn load_db_row(conn: &Connection, id: &str) -> Option<CachedImageMeta> {
    let row = conn
        .query_row(
            "SELECT cache_version, source_mtime, source_size, parser, positive, negative,
                    orientation, fields_json, has_workflow
             FROM images WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)? as u32,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)? as u8,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<bool>>(8)?,
                ))
            },
        )
        .optional()
        .ok()??;

    let (version, source_mtime, source_size, parser, positive, negative, orientation, fields_json, has_workflow) =
        row;
    let fields: Vec<(String, String)> = serde_json::from_str(&fields_json).ok()?;

    let mut loras = Vec::new();
    let mut loras_active = Vec::new();
    let mut stmt = conn
        .prepare("SELECT name, active FROM image_loras WHERE image_id = ?1")
        .ok()?;
    let rows = stmt
        .query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .ok()?;
    for item in rows.flatten() {
        let (name, active) = item;
        loras.push(name.clone());
        if active != 0 {
            loras_active.push(name);
        }
    }

    Some(CachedImageMeta {
        version,
        source_mtime,
        source_size,
        parser,
        fields,
        positive,
        negative,
        loras,
        loras_active,
        orientation,
        has_workflow,
        // Search text lives in the DB `search_blob` column; not reloaded here.
        raw_search: String::new(),
    })
}

fn upsert_db_row(conn: &Connection, image: &Path, cached: &CachedImageMeta) -> Result<()> {
    let file_name = file_name_of(image);
    let id = image_record_id(&file_name, cached.source_mtime, cached.source_size);
    let fields_json = serde_json::to_string(&cached.fields).context("serialize fields_json")?;
    let search_blob = cached.search_blob_lower();
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO images (
            id, file_name, source_mtime, source_size, cache_version,
            parser, positive, negative, orientation, fields_json, search_blob, updated_at, has_workflow
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
         ON CONFLICT(id) DO UPDATE SET
            file_name=excluded.file_name,
            source_mtime=excluded.source_mtime,
            source_size=excluded.source_size,
            cache_version=excluded.cache_version,
            parser=excluded.parser,
            positive=excluded.positive,
            negative=excluded.negative,
            orientation=excluded.orientation,
            fields_json=excluded.fields_json,
            search_blob=excluded.search_blob,
            updated_at=excluded.updated_at,
            has_workflow=excluded.has_workflow",
        params![
            id,
            file_name,
            cached.source_mtime as i64,
            cached.source_size as i64,
            cached.version as i64,
            cached.parser,
            cached.positive,
            cached.negative,
            cached.orientation as i64,
            fields_json,
            search_blob,
            now_unix(),
            cached.has_workflow,
        ],
    )?;
    tx.execute("DELETE FROM image_loras WHERE image_id = ?1", params![id])?;
    // Prefer explicit active list; also store inactive-only names from `loras`.
    let mut seen = std::collections::BTreeSet::new();
    for name in &cached.loras_active {
        if seen.insert(name.to_ascii_lowercase()) {
            tx.execute(
                "INSERT INTO image_loras (image_id, name, active) VALUES (?1, ?2, 1)",
                params![id, name],
            )?;
        }
    }
    for name in &cached.loras {
        if seen.insert(name.to_ascii_lowercase()) {
            tx.execute(
                "INSERT INTO image_loras (image_id, name, active) VALUES (?1, ?2, 0)",
                params![id, name],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn field_value<'a>(fields: &'a [(String, String)], label: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(label))
        .map(|(_, value)| value.as_str())
}

fn lora_display_name(value: &str) -> String {
    value
        .split(" (")
        .next()
        .unwrap_or(value)
        .trim()
        .to_string()
}

fn is_inactive_lora_value(value: &str) -> bool {
    value.contains("; inactive)")
}

fn derive_loras(fields: &[(String, String)], active_only: bool) -> Vec<String> {
    fields
        .iter()
        .filter(|(key, _)| key == "LoRA" || key.eq_ignore_ascii_case("LoRA List"))
        .filter(|(_, value)| !active_only || !is_inactive_lora_value(value))
        .map(|(_, value)| lora_display_name(value))
        .filter(|name| !name.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_id_ignores_directory() {
        let a = image_record_id("photo.png", 100, 2000);
        let b = image_record_id("photo.png", 100, 2000);
        let c = image_record_id("photo.png", 101, 2000);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn central_thumbnail_layout_and_mode_parse() {
        let id = image_record_id("photo.png", 100, 2000);
        let root = PathBuf::from("thumbs");
        let expected = root
            .join(&id[0..2])
            .join(&id[2..4])
            .join(format!("{id}.png"));
        assert_eq!(
            expected.file_name().and_then(|n| n.to_str()),
            Some(format!("{id}.png").as_str())
        );
        assert_eq!(
            expected.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
            Some(&id[2..4])
        );
        assert_eq!(ThumbnailMode::parse("ditributed"), ThumbnailMode::Distributed);
        assert_eq!(ThumbnailMode::parse("central"), ThumbnailMode::Central);
    }

    fn with_backends(test_name: &str, test: impl Fn(&MetaStore, &Path)) {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "comruvi-{test_name}-{}-{nonce}",
            std::process::id(),
        ));
        for mode in [MetadataMode::Files, MetadataMode::Db] {
            let dir = root.join(mode.as_str());
            fs::create_dir_all(&dir).unwrap();
            let store = MetaStore::open(mode, dir.join("metadata.sqlite")).unwrap();
            let image = dir.join("image.png");
            image::RgbImage::new(1, 1).save(&image).unwrap();
            test(&store, &image);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotation_before_indexing_does_not_make_metadata_fresh() {
        with_backends("rotation-before-indexing", |store, image| {
            store.set_orientation(image, 5).unwrap();
            assert_eq!(store.display_orientation(image), 1);
            assert!(store.is_stale(image));
            assert!(store.load(image).is_none());

            store.write_image_cache(image, &[]).unwrap();
            assert!(!store.is_stale(image));
            assert_eq!(store.display_orientation(image), 1);

            fs::write(image, b"replacement is a different size").unwrap();
            assert!(store.is_stale(image));
            assert_eq!(store.display_orientation(image), 0);
        });
    }

    #[test]
    fn rotation_preserves_raw_search_and_existing_metadata() {
        with_backends("rotation-preserves-index", |store, image| {
            let (source_mtime, source_size) = source_stamp(image).unwrap();
            store.write(image, &CachedImageMeta {
                version: METADATA_CACHE_VERSION,
                source_mtime,
                source_size,
                parser: Some("fixture".into()),
                fields: vec![("LoRA".into(), "example".into())],
                positive: None,
                negative: None,
                loras: vec!["example".into()],
                loras_active: vec!["example".into()],
                orientation: 2,
                raw_search: "raw-only keyword".into(),
                has_workflow: Some(true),
            }).unwrap();

            assert_eq!(store.display_orientation(image), 2);
            assert!(store.matches_filters(image, "image.png", (source_mtime, source_size), "raw-only keyword", None));
            store.set_orientation(image, 3).unwrap();
            store.set_orientation(image, 0).unwrap();
            assert_eq!(store.display_orientation(image), 0);
            assert!(store.matches_filters(image, "image.png", (source_mtime, source_size), "raw-only keyword", Some("EXAMPLE")));
            assert!(!store.matches_filters(image, "image.png", (source_mtime, source_size), "image", Some("missing")));
            let cached = store.load(image).unwrap();
            assert_eq!(cached.orientation, 2);
            assert_eq!(cached.has_workflow, Some(true));
            assert!(!store.is_stale(image));
        });
    }

    #[test]
    fn reindexing_legacy_metadata_preserves_rotation() {
        with_backends("reindex-legacy", |store, image| {
            store.write_image_cache(image, &[]).unwrap();
            let mut cached = store.load(image).unwrap();
            cached.version = METADATA_CACHE_VERSION - 1;
            cached.orientation = 2;
            store.write(image, &cached).unwrap();

            assert!(store.is_stale(image));
            assert_eq!(store.display_orientation(image), 2);
            store.write_image_cache(image, &[]).unwrap();
            assert_eq!(store.load_fresh(image).unwrap().orientation, 2);
            store.set_orientation(image, 3).unwrap();
            store.write_image_cache(image, &[]).unwrap();
            assert_eq!(store.display_orientation(image), 3);
        });
    }

    #[test]
    fn sqlite_migration_keeps_legacy_indexed_images() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE images DROP COLUMN has_workflow;
             UPDATE meta_schema SET version = 2;
             INSERT INTO images (id, file_name, source_mtime, source_size, cache_version,
                                 fields_json, search_blob, updated_at)
             VALUES ('legacy', 'old.png', 1, 2, 4, '[]', 'old workflow', 0);",
        ).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        assert_eq!(load_db_row(&conn, "legacy").unwrap().has_workflow, None);
        assert_eq!(conn.query_row("SELECT version FROM meta_schema", [], |row| row.get::<_, i32>(0)).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn sqlite_roundtrip_orientation() {
        let dir = std::env::temp_dir().join(format!("comruvi-meta-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("metadata.sqlite");
        let store = MetaStore::open(MetadataMode::Db, db).unwrap();
        let image = dir.join("moved.png");
        fs::write(&image, b"not-a-real-image").unwrap();
        // source_stamp works on any file
        let (mtime, size) = source_stamp(&image).unwrap();
        let cached = CachedImageMeta {
            version: METADATA_CACHE_VERSION,
            source_mtime: mtime,
            source_size: size,
            parser: Some("test".into()),
            fields: vec![("Positive Prompt".into(), "hello world".into())],
            positive: Some("hello world".into()),
            negative: None,
            loras: vec!["Foo".into()],
            loras_active: vec!["Foo".into()],
            orientation: 2,
            raw_search: "xmp:dc:subject\nboots, rope".into(),
            has_workflow: None,
        };
        store.write(&image, &cached).unwrap();
        assert!(!store.is_stale(&image));
        assert_eq!(store.display_orientation(&image), 2);
        assert!(store.matches_filters(&image, "moved.png", (mtime, size), "hello", Some("foo")));

        // Simulate move to another folder with same name/mtime/size.
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        let moved = other.join("moved.png");
        fs::rename(&image, &moved).unwrap();
        // Preserve stamp by copying bytes with same content — rename keeps mtime on Windows usually.
        assert!(!store.is_stale(&moved));
        assert_eq!(store.display_orientation(&moved), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
