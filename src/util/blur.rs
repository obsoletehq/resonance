//! Image bytes from the network, disk or assets, and blurred copies (the stand-in for CSS `blur`).

use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context as _, anyhow};
use bytes::Bytes;
use gpui::RenderImage;
use image::{DynamicImage, RgbaImage, imageops};
use parking_lot::Mutex;

use crate::{
    assets::Assets,
    innertube,
    runtime,
    util::cover,
};

/// Longest side of the thumbnail that gets blurred.
const BLUR_SIDE: u32 = 64;
const CACHE_SIZE: usize = 16;
/// How many decoded source pictures are kept, in bytes.
const DECODED_BYTES: usize = 16 * 1024 * 1024;
/// How many pictures are decoded at the same time.
const DECODERS: usize = 8;
const MAX_DISK_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_DISK_CACHE_BYTES: u64 = 150 * 1024 * 1024;
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);
const STALE_TMP_AGE: Duration = Duration::from_secs(5 * 60);
const MTIME_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Deterministic 64-bit FNV-1a hash so cache filenames stay valid across app restarts.
fn url_hash(url: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn image_cache_path(url: &str) -> std::path::PathBuf {
    let canonical = cover::canonical_cache_url(url);
    crate::storage::data_dir()
        .join("image_cache")
        .join(format!("{:016x}", url_hash(&canonical)))
}

fn unique_tmp_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}.{seq}.tmp", std::process::id()))
}

fn read_cached_image(path: &std::path::Path) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    if data.is_empty() || image::guess_format(&data).is_err() {
        let _ = std::fs::remove_file(path);
        return None;
    }
    let now = std::time::SystemTime::now();
    let should_refresh = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map_or(true, |modified| {
            now.duration_since(modified).unwrap_or_default() >= MTIME_REFRESH_INTERVAL
        });
    if should_refresh
        && let Ok(file) = std::fs::File::options().write(true).open(path)
    {
        let _ = file.set_modified(now);
    }
    Some(data)
}

/// Removes the disk cache entry for a remote image URL immediately on the io runtime.
pub(crate) async fn evict_disk_cache_now(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    let path = image_cache_path(url);
    let _ = runtime::io(async move {
        let _ = tokio::fs::remove_file(path).await;
    })
    .await;
}

fn should_prune(now: std::time::Instant) -> bool {
    static LAST_PRUNE: LazyLock<Mutex<Option<std::time::Instant>>> = LazyLock::new(Default::default);
    let mut last = LAST_PRUNE.lock();
    if last.is_none_or(|prev| now.saturating_duration_since(prev) >= PRUNE_INTERVAL) {
        *last = Some(now);
        true
    } else {
        false
    }
}

/// Deletes the oldest cached image files until the directory sits at or below `limit` bytes,
/// and removes orphaned `.tmp` files older than `STALE_TMP_AGE`.
fn prune_disk_cache(dir: &std::path::Path, limit: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut files = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if path.extension().is_some_and(|ext| ext == "tmp") {
            if now.duration_since(modified).unwrap_or_default() >= STALE_TMP_AGE {
                let _ = std::fs::remove_file(path);
            }
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        files.push((modified, len, path));
    }
    if total <= limit {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// A small least-recently-used map.
pub(crate) struct Lru<K, V> {
    capacity: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + Hash, V: Clone> Lru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<V> {
        let value = self.map.get(key)?.clone();
        self.touch(key);
        Some(value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        if self.map.insert(key.clone(), value).is_some() {
            self.touch(&key);
            return;
        }
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    fn touch(&mut self, key: &K) {
        if let Some(at) = self.order.iter().position(|k| k == key)
            && let Some(key) = self.order.remove(at)
        {
            self.order.push_back(key);
        }
    }
}

/// The server answered with an error status; 4xx is not worth another try.
#[derive(Debug, thiserror::Error)]
#[error("image request failed with status {0}")]
pub(crate) struct Status(pub(crate) u16);

/// Bytes of `url`: http(s), a local file (`file://` or a path) or an embedded `images/…` asset.
pub(crate) async fn load_bytes(url: String) -> anyhow::Result<Bytes> {
    Ok(load_bytes_inner(url, true).await?.0)
}

/// Like `load_bytes`, but also reports whether the bytes came from the disk cache.
pub(crate) async fn load_bytes_tracked(url: String, use_cache: bool) -> anyhow::Result<(Bytes, bool)> {
    load_bytes_inner(url, use_cache).await
}

async fn load_bytes_inner(url: String, use_cache: bool) -> anyhow::Result<(Bytes, bool)> {
    if url.starts_with("images/") || url.starts_with("icons/") {
        return Assets::get(&url)
            .map(|file| (Bytes::copy_from_slice(&file.data), false))
            .ok_or_else(|| anyhow!("no asset {url}"));
    }
    runtime::io(async move {
        if url.starts_with("http://") || url.starts_with("https://") {
            let path = image_cache_path(&url);
            if use_cache {
                let read_path = path.clone();
                if let Ok(Some(bytes)) =
                    tokio::task::spawn_blocking(move || read_cached_image(&read_path)).await
                {
                    return Ok((Bytes::from(bytes), true));
                }
            }
            let response = innertube::http()
                .get(&url)
                .timeout(Duration::from_secs(20))
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(anyhow::Error::new(Status(status.as_u16())));
            }
            let bytes = response.bytes().await?;
            if !bytes.is_empty()
                && bytes.len() <= MAX_DISK_IMAGE_BYTES
                && image::guess_format(&bytes).is_ok()
            {
                let saved = bytes.clone();
                runtime::detach(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let tmp = unique_tmp_path(&path);
                        let moved = std::fs::write(&tmp, &saved)
                            .and_then(|()| std::fs::rename(&tmp, &path));
                        if moved.is_err() {
                            let _ = std::fs::remove_file(&tmp);
                        }
                        if should_prune(std::time::Instant::now())
                            && let Some(dir) = path.parent()
                        {
                            prune_disk_cache(dir, MAX_DISK_CACHE_BYTES);
                        }
                    })
                    .await;
                });
            }
            Ok((bytes, false))
        } else {
            let path = cover::file_path(&url)
                .ok_or_else(|| anyhow!("invalid file path {url}"))?;
            tokio::fs::read(&path)
                .await
                .with_context(|| format!("reading {}", path.display()))
                .map(|b| (Bytes::from(b), false))
        }
    })
    .await?
}

/// Runs cpu work on a blocking thread.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    Ok(runtime::io(async move { tokio::task::spawn_blocking(work).await }).await??)
}

/// Decodes picture bytes, limiting how many decodes run at once so that a burst of covers cannot
/// spike the resident memory and CPU.
pub(crate) async fn decode(bytes: Bytes) -> anyhow::Result<DynamicImage> {
    static SLOTS: LazyLock<tokio::sync::Semaphore> =
        LazyLock::new(|| tokio::sync::Semaphore::new(DECODERS));
    let _slot = SLOTS.acquire().await?;
    blocking(move || image::load_from_memory(&bytes))
        .await?
        .context("decoding the image")
}

/// Decoded source pictures, so the same url is not fetched and decoded again for its blur, crop,
/// colours and brightness. Bounded by the pixels it holds.
struct Decoded {
    entries: HashMap<String, (Arc<DynamicImage>, usize)>,
    order: VecDeque<String>,
    bytes: usize,
}

impl Decoded {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<DynamicImage>> {
        let image = self.entries.get(key)?.0.clone();
        if let Some(at) = self.order.iter().position(|k| k == key)
            && let Some(key) = self.order.remove(at)
        {
            self.order.push_back(key);
        }
        Some(image)
    }

    fn insert(&mut self, key: String, image: Arc<DynamicImage>) {
        let size = image_bytes(&image);
        if let Some((_old, old_size)) = self.entries.insert(key.clone(), (image, size)) {
            self.bytes -= old_size;
            if let Some(at) = self.order.iter().position(|k| k == &key)
                && let Some(key) = self.order.remove(at)
            {
                self.order.push_back(key);
            }
        } else {
            self.order.push_back(key);
        }
        self.bytes += size;
        while self.bytes > DECODED_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, size)) = self.entries.remove(&oldest) {
                self.bytes -= size;
            }
        }
    }
}

fn image_bytes(image: &DynamicImage) -> usize {
    image.width() as usize * image.height() as usize * image.color().bytes_per_pixel() as usize
}

static DECODED: LazyLock<Mutex<Decoded>> = LazyLock::new(|| Mutex::new(Decoded::new()));

/// Downloads and decodes `url`, reusing a decoded copy when there is one.
pub(crate) async fn load_image(url: String) -> anyhow::Result<Arc<DynamicImage>> {
    if let Some(found) = DECODED.lock().get(&url) {
        return Ok(found);
    }
    let (bytes, from_cache) = load_bytes_tracked(url.clone(), true).await?;
    let image = match decode(bytes).await {
        Ok(image) => Arc::new(image),
        Err(_) if from_cache => {
            evict_disk_cache_now(&url).await;
            let (fresh, _) = load_bytes_tracked(url.clone(), false).await?;
            Arc::new(decode(fresh).await?)
        }
        Err(error) => return Err(error),
    };
    DECODED.lock().insert(url, image.clone());
    Ok(image)
}

/// Wraps decoded pixels for `img()`; GPUI wants BGRA.
pub(crate) fn render_image(mut pixels: RgbaImage) -> Arc<RenderImage> {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
}

type BlurKey = (String, u32);

static CACHE: LazyLock<Mutex<Lru<BlurKey, Arc<RenderImage>>>> =
    LazyLock::new(|| Mutex::new(Lru::new(CACHE_SIZE)));

/// The 64px blurred copy of an already decoded picture.
pub(crate) fn blurred_pixels(image: &DynamicImage, sigma: f32) -> RgbaImage {
    let thumbnail = image.thumbnail(BLUR_SIDE, BLUR_SIDE).to_rgba8();
    imageops::fast_blur(&thumbnail, sigma)
}

/// A blurred thumbnail of `url` (at most 64px a side), to be stretched over the surface.
/// `sigma` is measured in thumbnail pixels: a CSS `blur(32px)` over 800px is about 2.5.
pub async fn blurred(url: String, sigma: f32) -> anyhow::Result<Arc<RenderImage>> {
    let url = cover::sized(&url, BLUR_SIDE);
    let key = (url.clone(), sigma.to_bits());
    if let Some(found) = CACHE.lock().get(&key) {
        return Ok(found);
    }
    let image = load_image(url).await?;
    let blurred = blocking(move || blurred_pixels(&image, sigma)).await?;
    let result = render_image(blurred);
    CACHE.lock().insert(key, result.clone());
    Ok(result)
}

/// Drops cached source images and blurred thumbnails to release RAM when idle or hidden.
pub(crate) fn clear_caches() {
    {
        let mut decoded = DECODED.lock();
        decoded.entries.clear();
        decoded.order.clear();
        decoded.bytes = 0;
    }
    let mut blurred = CACHE.lock();
    blurred.map.clear();
    blurred.order.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_drops_the_least_recently_used() {
        let mut lru = Lru::new(2);
        lru.insert(1, "a");
        lru.insert(2, "b");
        assert_eq!(lru.get(&1), Some("a"));
        lru.insert(3, "c");
        assert_eq!(lru.get(&2), None);
        assert_eq!(lru.get(&1), Some("a"));
        assert_eq!(lru.get(&3), Some("c"));
    }

    #[test]
    fn decoded_pictures_fit_the_byte_budget() {
        let mut decoded = Decoded::new();
        let picture = || Arc::new(DynamicImage::ImageRgba8(RgbaImage::new(1024, 1024)));
        for index in 0..(DECODED_BYTES / (1024 * 1024 * 4)) + 2 {
            decoded.insert(format!("picture-{index}"), picture());
        }
        assert!(decoded.bytes <= DECODED_BYTES);
        assert!(decoded.entries.len() < DECODED_BYTES / (1024 * 1024 * 4) + 2);
        // the newest picture is still there, the oldest are gone
        assert!(decoded.get("picture-0").is_none());
    }

    #[test]
    fn url_hash_is_deterministic_and_distinct() {
        assert_eq!(
            url_hash("https://example.com/a.jpg"),
            url_hash("https://example.com/a.jpg")
        );
        assert_ne!(
            url_hash("https://example.com/a.jpg"),
            url_hash("https://example.com/b.jpg")
        );
    }

    #[test]
    fn unique_tmp_path_differs_across_calls() {
        let base = std::path::Path::new("/tmp/abcdef");
        assert_ne!(unique_tmp_path(base), unique_tmp_path(base));
    }

    #[test]
    fn read_cached_image_evicts_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("resonance-img-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let bad = dir.join("bad");
        std::fs::write(&bad, b"<html>error</html>").expect("write bad");
        assert!(read_cached_image(&bad).is_none());
        assert!(!bad.exists(), "corrupt file should be removed");

        let good = dir.join("good");
        let png_sig = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        std::fs::write(&good, png_sig).expect("write good");
        assert_eq!(read_cached_image(&good).as_deref(), Some(png_sig.as_slice()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_disk_cache_evicts_oldest_files_down_to_limit() {
        let dir = std::env::temp_dir().join(format!("resonance-img-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let old = dir.join("old");
        let mid = dir.join("mid");
        let new = dir.join("new");
        let fresh_tmp = dir.join("pending.tmp");
        let stale_tmp = dir.join("orphaned.tmp");
        std::fs::write(&old, vec![0u8; 40]).expect("write old");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&mid, vec![0u8; 40]).expect("write mid");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&new, vec![0u8; 40]).expect("write new");
        std::fs::write(&fresh_tmp, vec![0u8; 40]).expect("write fresh tmp");
        std::fs::write(&stale_tmp, vec![0u8; 40]).expect("write stale tmp");
        let past = std::time::SystemTime::now() - STALE_TMP_AGE - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&stale_tmp)
            .expect("open stale tmp")
            .set_modified(past)
            .expect("backdate stale tmp");

        prune_disk_cache(&dir, 80);
        assert!(!old.exists(), "oldest file should be evicted");
        assert!(mid.exists(), "middle file should remain");
        assert!(new.exists(), "newest file should remain");
        assert!(fresh_tmp.exists(), "in-flight .tmp file should be skipped");
        assert!(!stale_tmp.exists(), "orphaned .tmp file should be removed");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
