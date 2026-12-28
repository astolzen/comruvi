//! Opt-in release-mode component baseline; no display server or user images required.
use std::{env, fs, hint::black_box, io::Cursor, path::PathBuf, time::Instant};

use crate::{
    Cancellation, MetaStore, MetadataMode, load_display_image, load_parsers,
    meta_parsers::{png_text_chunks, read_png_text_chunks}, scan_images,
    test_fixtures::{TempDir, encode, exif_payload, jpeg_with_app1, png_with_chunks},
    thumbnail_cache::decode_thumbnail, thumbnail_jobs::write_thumbnail,
};

fn timed<T>(label: &str, run: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = run();
    eprintln!("{label}: {:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
    result
}

#[test]
#[ignore = "opt-in component benchmark; run in release mode"]
fn browsing_baseline() {
    let root = env::var_os("COMRUVI_BENCH_ROOT").map(PathBuf::from).unwrap_or_else(env::temp_dir);
    let count = env::var("COMRUVI_BENCH_IMAGES").map_or(500, |value| value.parse::<usize>().unwrap());
    assert!(count >= 2);
    let mode = env::var("COMRUVI_BENCH_METADATA").map_or(MetadataMode::Db, |value| MetadataMode::parse(&value));
    let dir = TempDir::new(&root);
    let images = dir.path().join("images");
    fs::create_dir(&images).unwrap();
    let mut random = 1u32;
    let pixels = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(640, 480, |_, _| {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let bytes = random.to_be_bytes();
        image::Rgb([bytes[0], bytes[1], bytes[2]])
    }));
    let png = png_with_chunks(&pixels, &[(b"tEXt", b"prompt\0{\"1\":{\"class_type\":\"KSampler\"}}"), (b"tEXt", b"workflow\0{\"name\":\"blue eyes\"}")]);
    let jpg = jpeg_with_app1(encode(&pixels, image::ImageFormat::Jpeg), &exif_payload(None));
    for number in 0..count {
        let (ext, bytes) = if number % 2 == 0 { ("png", &png) } else { ("jpg", &jpg) };
        fs::write(images.join(format!("image-{number:06}.{ext}")), bytes).unwrap();
    }
    eprintln!("Fixture: {count} images of 640×480, {} B PNG / {} B JPEG, {} metadata, {}",
        png.len(), jpg.len(), mode.as_str(), dir.path().display());

    let cancel = Cancellation::default();
    let entries = timed("First folder scan", || scan_images(&images, &cancel).unwrap());
    assert_eq!(entries.len(), count);
    timed("Repeat folder scan", || assert_eq!(scan_images(&images, &cancel).unwrap().len(), count));
    // WAL needs a local filesystem even when images are benchmarked on a share.
    let local_cache = TempDir::new(&env::temp_dir());
    let store = MetaStore::open(mode, local_cache.path().join("metadata.sqlite")).unwrap();
    let thumb = dir.path().join("first.png");
    timed("First thumbnail generate + decode (empty thumbnail cache)", || {
        let source = &entries[0].path;
        write_thumbnail(source, &thumb, store.display_orientation(source)).unwrap();
        black_box(decode_thumbnail(&thumb).unwrap());
    });
    timed("First thumbnail decode (existing thumbnail)", || { black_box(decode_thumbnail(&thumb).unwrap()); });

    let parsers = load_parsers(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("parsers")).unwrap();
    let index_started = Instant::now();
    for entry in &entries {
        store.write_image_cache(&entry.path, &parsers).unwrap();
    }
    let elapsed = index_started.elapsed().as_secs_f64();
    eprintln!("Build empty metadata cache: {:.2} ms, {:.0} images/s", elapsed * 1000.0, count as f64 / elapsed);
    timed("Check existing metadata cache", || {
        assert!(entries.iter().all(|e| !store.is_stale_with_stamp(&e.path, e.mtime, e.size)));
    });
    let mut filters = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let matched = entries.iter().filter(|e| store.matches_filters(&e.path, &e.name, (e.mtime, e.size), "blue eyes", None)).count();
        filters.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(matched, count.div_ceil(2));
    }
    filters.sort_by(f64::total_cmp);
    eprintln!("Filter existing index (median of 5, excludes debounce): {:.2} ms", filters[2]);

    let previews = entries.len().min(20);
    let started = Instant::now();
    for entry in &entries[..previews] {
        black_box(load_display_image(&entry.path, &store, &cancel).unwrap().unwrap());
    }
    eprintln!("Full preview decode + pixel conversion (mean of {previews}): {:.2} ms", started.elapsed().as_secs_f64() * 1000.0 / previews as f64);

    let sample: Vec<_> = entries.iter().filter(|entry| entry.path.extension().unwrap() == "png").take(100).collect();
    let full_read = || {
        for entry in &sample {
            let mut reader = Cursor::new(fs::read(&entry.path).unwrap());
            assert_eq!(black_box(read_png_text_chunks(&mut reader).unwrap()).len(), 2);
        }
    };
    let streaming = || {
        for entry in &sample {
            assert_eq!(black_box(png_text_chunks(&entry.path).unwrap()).len(), 2);
        }
    };
    eprintln!("PNG text-only comparison ({} files, same parser; alternate order):", sample.len());
    timed("  Full-file buffering", full_read);
    timed("  Streaming", streaming);
    timed("  Streaming", streaming);
    timed("  Full-file buffering", full_read);
}
