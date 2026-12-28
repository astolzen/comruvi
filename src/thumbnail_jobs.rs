use std::{
    collections::BTreeMap,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc},
};

use anyhow::{Context, Result};
use egui::Context as EguiContext;

use crate::{THUMB_SIZE, atomic_file, jpeg_thumb, meta_parsers::source_stamp, meta_store::{MetaStore, ThumbnailMode, thumbnail_path_for_stamp}};

/// Both rotation and batch jobs read the orientation and publish under the same
/// lock. A bulk job already rendering an old angle must publish *before* the
/// rotation can replace it; a later bulk job reads the new angle.
#[derive(Clone, Default)]
pub struct ThumbnailWriter(Arc<Mutex<()>>);

impl ThumbnailWriter {
    pub fn build(&self, path: &Path, mode: ThumbnailMode, root: &Path, store: &MetaStore, expected_stamp: Option<(u64, u64)>, cancel: &AtomicBool) -> Result<bool> {
        let _guard = self.0.lock().unwrap();
        if cancel.load(Ordering::Relaxed) { return Ok(false); }
        let stamp = source_stamp(path)?;
        if expected_stamp.is_some_and(|expected| expected != stamp) {
            anyhow::bail!("image changed before its thumbnail could be updated");
        }
        let dest = thumbnail_path_for_stamp(path, mode, root, stamp.0, stamp.1);
        write_thumbnail(path, &dest, store.display_orientation_with_stamp(path, stamp))?;
        Ok(true)
    }
}

/// Build from a stable orientation without exposing a partially encoded PNG.
pub fn write_thumbnail(source: &Path, destination: &Path, quarters: u8) -> Result<()> {
    let img = jpeg_thumb::load_preview(source, THUMB_SIZE, quarters)
        .with_context(|| format!("opening {}", source.display()))?;
    let img = if img.width() > THUMB_SIZE || img.height() > THUMB_SIZE {
        img.thumbnail(THUMB_SIZE, THUMB_SIZE)
    } else {
        img
    };
    atomic_file::replace(destination, |file| {
        let mut writer = BufWriter::new(file);
        img.write_to(&mut writer, image::ImageFormat::Png)?;
        writer.flush()?;
        Ok(())
    })
}

pub struct RotationThumbnail {
    pub path: PathBuf,
    pub stamp: (u64, u64),
    pub mode: ThumbnailMode,
    pub root: PathBuf,
    pub store: Arc<MetaStore>,
}

type RotationResult = (PathBuf, (u64, u64), Arc<AtomicBool>, Result<bool>);

pub struct RotationThumbnails {
    requests: Option<mpsc::Sender<(RotationThumbnail, Arc<AtomicBool>)>>,
    worker: Option<std::thread::JoinHandle<()>>,
    results: mpsc::Receiver<RotationResult>,
    pending: BTreeMap<PathBuf, Arc<AtomicBool>>,
}

impl RotationThumbnails {
    pub fn new(ctx: EguiContext, writer: ThumbnailWriter) -> Self {
        let (requests, queue) = mpsc::channel::<(RotationThumbnail, Arc<AtomicBool>)>();
        let (finished, results) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            for (request, cancel) in queue {
                if cancel.load(Ordering::Relaxed) { continue; }
                let result = writer.build(&request.path, request.mode, &request.root, &request.store, Some(request.stamp), &cancel);
                if finished.send((request.path, request.stamp, cancel, result)).is_err() { break; }
                ctx.request_repaint();
            }
        });
        Self { requests: Some(requests), worker: Some(worker), results, pending: BTreeMap::new() }
    }

    pub fn submit(&mut self, request: RotationThumbnail) -> Result<()> {
        let path = request.path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.requests.as_ref().unwrap().send((request, Arc::clone(&cancel)))
            .map_err(|_| anyhow::anyhow!("thumbnail worker stopped"))?;
        if let Some(old) = self.pending.insert(path, cancel) {
            old.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.pending.contains_key(path)
    }

    pub fn poll(&mut self, mut on_result: impl FnMut(PathBuf, (u64, u64), Result<()>)) {
        while let Ok((path, stamp, token, result)) = self.results.try_recv() {
            if self.pending.get(&path).is_some_and(|current| Arc::ptr_eq(current, &token)) {
                self.pending.remove(&path);
                match result {
                    Ok(true) => on_result(path, stamp, Ok(())),
                    Err(error) => on_result(path, stamp, Err(error)),
                    Ok(false) => {} // cancelled by a newer request or storage change
                }
            }
        }
    }

    pub fn cancel(&mut self) {
        for token in std::mem::take(&mut self.pending).into_values() {
            token.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for RotationThumbnails {
    fn drop(&mut self) {
        // Unlike bulk work these requests already changed saved display settings.
        // Flush the latest outstanding thumbnails on a normal app shutdown.
        drop(self.requests.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{meta_store::MetadataMode, test_fixtures::TempDir};
    use std::time::{Duration, Instant};

    #[test]
    fn latest_rotation_replaces_an_in_flight_bulk_thumbnail() {
        let dir = TempDir::new(&std::env::temp_dir());
        let path = dir.path().join("source.png");
        let colors = [image::Rgb([255u8, 0, 0]), image::Rgb([0, 255, 0])];
        image::RgbImage::from_fn(2, 1, |x, _| colors[x as usize]).save(&path).unwrap();
        let store = Arc::new(MetaStore::open(MetadataMode::Files, dir.path().join("unused.sqlite")).unwrap());
        let mode = ThumbnailMode::Distributed;
        let stamp = source_stamp(&path).unwrap();
        let dest = thumbnail_path_for_stamp(&path, mode, dir.path(), stamp.0, stamp.1);
        let writer = ThumbnailWriter::default();
        let mut rotations = RotationThumbnails::new(EguiContext::default(), writer.clone());

        // The rotation worker cannot publish while a bulk write still holds the old angle.
        let bulk = writer.0.lock().unwrap();
        let old_angle = store.display_orientation_with_stamp(&path, stamp);
        for angle in [1, 3] {
            store.set_orientation_with_stamp(&path, angle, stamp).unwrap();
            rotations.submit(RotationThumbnail { path: path.clone(), stamp, mode,
                root: dir.path().into(), store: Arc::clone(&store) }).unwrap();
        }
        write_thumbnail(&path, &dest, old_angle).unwrap();
        drop(bulk);
        assert!(rotations.contains(&path));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut completions = 0;
        while rotations.contains(&path) {
            rotations.poll(|completed_path, completed_stamp, result| {
                result.unwrap();
                assert_eq!(completed_path, path);
                assert_eq!(completed_stamp, stamp);
                completions += 1;
            });
            assert!(Instant::now() < deadline, "rotation did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(completions, 1);
        let assert_orientation = || {
            let thumb = image::open(&dest).unwrap().to_rgb8();
            assert!(thumb.height() > thumb.width());
            assert_eq!(thumb.get_pixel(0, 0), &colors[1]);
        };
        assert_orientation();
        // If a bulk rebuild starts after rotation, it must read the persisted angle.
        assert!(writer.build(&path, mode, dir.path(), &store, None, &AtomicBool::new(false)).unwrap());
        assert_orientation();

        store.set_orientation_with_stamp(&path, 0, stamp).unwrap();
        rotations.submit(RotationThumbnail { path: path.clone(), stamp, mode,
            root: dir.path().into(), store }).unwrap();
        drop(rotations);
        let thumb = image::open(dest).unwrap();
        assert!(thumb.width() > thumb.height());
    }
}
