use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
};

use egui::{ColorImage, Context, TextureHandle, TextureOptions};

const MAX_IN_FLIGHT: usize = 32;
const MAX_CACHED: usize = 256;
const RESULTS_PER_FRAME: usize = 4;

struct Request {
    source: PathBuf,
    thumbnail: PathBuf,
    id: u64,
}

struct Loaded {
    source: PathBuf,
    id: u64,
    image: Option<ColorImage>,
}

struct Cached {
    texture: Option<TextureHandle>,
    last_used: u64,
}

pub struct ThumbnailCache {
    requests: mpsc::SyncSender<Request>,
    results: mpsc::Receiver<Loaded>,
    pending: BTreeMap<PathBuf, u64>,
    cached: BTreeMap<PathBuf, Cached>,
    // Includes invalidated requests until their results are drained.
    in_flight: usize,
    clock: u64,
}

impl ThumbnailCache {
    pub fn new(ctx: Context) -> Self {
        let (requests, worker_rx) = mpsc::sync_channel::<Request>(MAX_IN_FLIGHT);
        let (worker_tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            for request in worker_rx {
                let image = decode_thumbnail(&request.thumbnail);
                if worker_tx.send(Loaded { source: request.source, id: request.id, image }).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            requests, results, pending: BTreeMap::new(), cached: BTreeMap::new(),
            in_flight: 0, clock: 0,
        }
    }

    pub fn texture(&mut self, source: &Path, thumbnail: impl FnOnce() -> PathBuf) -> Option<TextureHandle> {
        self.clock += 1;
        if let Some(cached) = self.cached.get_mut(source) {
            cached.last_used = self.clock;
            return cached.texture.clone();
        }
        if self.in_flight < MAX_IN_FLIGHT && !self.pending.contains_key(source) {
            let id = self.clock;
            let request = Request { source: source.to_path_buf(), thumbnail: thumbnail(), id };
            if self.requests.try_send(request).is_ok() {
                self.pending.insert(source.to_path_buf(), id);
                self.in_flight += 1;
            }
        }
        None
    }

    pub fn poll(&mut self, ctx: &Context) {
        for _ in 0..RESULTS_PER_FRAME {
            let Ok(result) = self.results.try_recv() else { return; };
            self.in_flight -= 1;
            if self.pending.get(&result.source) != Some(&result.id) {
                continue;
            }
            self.pending.remove(&result.source);
            let texture = result.image.map(|image| {
                ctx.load_texture(format!("thumb-{}", result.source.display()), image, TextureOptions::default())
            });
            self.remember(result.source, texture);
        }
        ctx.request_repaint();
    }

    fn remember(&mut self, path: PathBuf, texture: Option<TextureHandle>) {
        if self.cached.len() == MAX_CACHED {
            let oldest = self.cached.iter().min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone()).unwrap();
            self.cached.remove(&oldest);
        }
        self.clock += 1;
        self.cached.insert(path, Cached { texture, last_used: self.clock });
    }

    pub fn invalidate(&mut self, path: &Path) {
        self.pending.remove(path);
        self.cached.remove(path);
    }

    pub fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        self.pending.retain(|path, _| keep(path));
        self.cached.retain(|path, _| keep(path));
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.cached.clear();
    }
}

pub(crate) fn decode_thumbnail(path: &Path) -> Option<ColorImage> {
    let mut reader = image::ImageReader::open(path).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let image = if image.width() > crate::THUMB_SIZE || image.height() > crate::THUMB_SIZE {
        image.thumbnail(crate::THUMB_SIZE, crate::THUMB_SIZE)
    } else {
        image
    }.into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, image.as_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_requests_and_discards_invalidated_results() {
        let ctx = Context::default();
        let mut cache = ThumbnailCache::new(ctx.clone());
        let (tx, rx) = mpsc::sync_channel(MAX_IN_FLIGHT);
        let (result_tx, result_rx) = mpsc::channel();
        cache.requests = tx;
        cache.results = result_rx;
        for i in 0..MAX_IN_FLIGHT {
            cache.texture(Path::new(&i.to_string()), PathBuf::new);
        }
        let first = rx.recv().unwrap();
        cache.invalidate(&first.source);
        cache.texture(&first.source, || panic!("queue is full"));
        result_tx.send(Loaded { source: first.source.clone(), id: first.id, image: None }).unwrap();
        cache.poll(&ctx);
        assert!(!cache.cached.contains_key(&first.source));
        cache.texture(&first.source, PathBuf::new);
        assert_ne!(cache.pending.get(&first.source), Some(&first.id));
        assert_eq!(cache.in_flight, MAX_IN_FLIGHT);
    }

    #[test]
    fn evicts_least_recently_used_entry() {
        let mut cache = ThumbnailCache::new(Context::default());
        for i in 0..MAX_CACHED {
            cache.remember(i.to_string().into(), None);
        }
        cache.texture(Path::new("0"), || panic!("cached miss should not be queued again"));
        cache.remember("new".into(), None);
        assert_eq!(cache.cached.len(), MAX_CACHED);
        assert!(cache.cached.contains_key(Path::new("0")));
        assert!(!cache.cached.contains_key(Path::new("1")));
    }
}
