# Browsing performance baseline

## Run the checks

```sh
cargo test --locked
cargo clippy --locked --all-targets
cargo test --release --locked browsing_baseline -- --ignored --nocapture
```

The opt-in release test generates a mixed PNG/JPEG folder under a temporary
subdirectory and removes it afterward. The default is 500 images. Set
`COMRUVI_BENCH_IMAGES=2000` for a larger run, or
`COMRUVI_BENCH_METADATA=files` to benchmark JSON sidecars instead of SQLite.
Use `COMRUVI_BENCH_ROOT` to select an existing writable scratch directory on a
specific drive or share. SQLite and its WAL stay in the local temp directory;
file sidecars go alongside the generated images. A 2,000-image run writes about
1.3 GB of fixtures.

## Reference run

Windows x64, Ryzen 9 7900X, Rust 1.99.1, release profile, local temp directory,
SQLite, 2,000 generated 640×480 images (half PNG, half JPEG). These are headless
component timings; the OS file cache was not cleared. Empty and existing cache
refer to comruvi's caches, not the Windows file cache.

- Folder enumeration: **1.92 ms** first scan, **2.36 ms** repeat scan.
- First thumbnail: **6.72 ms** to generate and decode; **0.19 ms** to decode an
  existing thumbnail. Neither includes GPU upload or presentation.
- Metadata indexing: **2.06 s** from an empty index (**971 images/s**), and
  **8.32 ms** to check the existing index for stale entries.
- Full-text filtering: **5.85 ms** median of five passes, excluding UI debounce.
- Full preview decode and pixel conversion: **3.17 ms/image** mean of 20.
- PNG text extraction across 100 files: **9.66–9.95 ms** buffering the complete
  file versus **3.44–3.79 ms** streaming. Both variants use the same chunk parser;
  this isolates the I/O change rather than comparing two app versions.
- The headless 100,000-image layout regression visits at most **20 grid slots**
  or **9 filmstrip slots** when jumping to the end at the tested viewport sizes.
  This is a work count, not a frame-time measurement.

## Desktop and network follow-up

For an end-to-end before/after comparison, run release builds at both revisions
against the same local dataset and a writable network scratch folder. Use
separate empty app caches for the first run at each revision, then reopen each
folder with the same caches. Use the same window size and display scaling.
Record time until the first thumbnail is visible, time from the final filter
keystroke or image selection to visible results, scrolling frame-time p95, peak
process working set, and indexing throughput. Run each scenario at least three
times and report the median or range. On the share, keep SQLite local unless
using file-sidecar mode. These GUI, peak-memory, and network measurements were
not collected in the reference run.
