//! Generated fixtures: no installed parsers, user photos, or machine-specific paths.
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(parent: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = parent.join(format!("comruvi-test-{}-{nonce}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path { &self.0 }

    pub fn write(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn encode(image: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

pub fn png_with_chunks(image: &image::DynamicImage, chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut png = encode(image, image::ImageFormat::Png);
    assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    let iend = png.split_off(png.len() - 12);
    for (kind, data) in chunks {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(*kind);
        png.extend_from_slice(data);
        let mut crc = !0u32;
        for &byte in kind.iter().chain(data.iter()) {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
            }
        }
        png.extend_from_slice(&(!crc).to_be_bytes());
    }
    png.extend(iend);
    png
}

pub fn jpeg_with_app1(pixels: Vec<u8>, app1: &[u8]) -> Vec<u8> {
    assert_eq!(&pixels[..2], &[0xff, 0xd8]);
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe1];
    bytes.extend_from_slice(&u16::try_from(app1.len() + 2).unwrap().to_be_bytes());
    bytes.extend_from_slice(app1);
    bytes.extend_from_slice(&pixels[2..]);
    bytes
}

pub fn exif_payload(thumbnail: Option<&[u8]>) -> Vec<u8> {
    fn entry(tiff: &mut Vec<u8>, tag: u16, ty: u16, count: u32, value: u32) {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&ty.to_le_bytes());
        tiff.extend_from_slice(&count.to_le_bytes());
        tiff.extend_from_slice(&value.to_le_bytes());
    }

    // IFD0: Model, Orientation, Exif pointer. IFD1 (optional): JPEG thumbnail.
    // EXIF IFD: exposure, aperture, ISO, focal length.
    const IFD1: u32 = 8 + 2 + 3 * 12 + 4;
    const EXIF: u32 = IFD1 + 2 + 2 * 12 + 4;
    const DATA: u32 = EXIF + 2 + 4 * 12 + 4;
    const MODEL: &[u8] = b"Fixture Camera\0";
    let ratios = DATA + MODEL.len() as u32;
    let mut tiff = b"II\x2a\0\x08\0\0\0".to_vec();
    tiff.extend_from_slice(&3u16.to_le_bytes());
    entry(&mut tiff, 0x0110, 2, MODEL.len() as u32, DATA);
    entry(&mut tiff, 0x0112, 3, 1, 6);
    entry(&mut tiff, 0x8769, 4, 1, EXIF);
    tiff.extend_from_slice(&if thumbnail.is_some() { IFD1 } else { 0 }.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    entry(&mut tiff, 0x0201, 4, 1, ratios + 24);
    entry(&mut tiff, 0x0202, 4, 1, thumbnail.map_or(0, |bytes| bytes.len() as u32));
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    entry(&mut tiff, 0x829a, 5, 1, ratios);
    entry(&mut tiff, 0x829d, 5, 1, ratios + 8);
    entry(&mut tiff, 0x8827, 3, 1, 200);
    entry(&mut tiff, 0x920a, 5, 1, ratios + 16);
    tiff.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(tiff.len(), DATA as usize);
    tiff.extend_from_slice(MODEL);
    for value in [1u32, 400, 28, 5, 200, 1] {
        tiff.extend_from_slice(&value.to_le_bytes());
    }
    tiff.extend_from_slice(thumbnail.unwrap_or_default());
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend(tiff);
    payload
}
