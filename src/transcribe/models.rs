//! The recognition models: which there are, which are on disk, and downloading them.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::io::AsyncWriteExt as _;

use crate::{
    innertube::{self, Error, Result},
    storage,
    util::sha256::Sha256,
};

const BASE_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/";
const VOCALS_URL: &str =
    "https://huggingface.co/aaatmy/uvr-mdx-net-onnx/resolve/1d1cf7c799e578a6ba1167c6ecbb010fe4c92649/UVR-MDX-NET-Inst_HQ_4.onnx";
const VOCALS_FILE: &str = "uvr-mdx-net-inst-hq-4.onnx";
const VOCALS_SHA256: &str = "3c4b5b9b05090fdf238f38ba5046813982d50e2a652e9cb3324ea79720c3c9c8";
pub const VOCALS_MEGABYTES: u32 = 56;
const VAD_URL: &str =
    "https://raw.githubusercontent.com/snakers4/silero-vad/be95df9152c0d7618fa1edfeb296fc3dae32376f/src/silero_vad/data/silero_vad.onnx";
const VAD_FILE: &str = "silero-vad-v6.2.onnx";
const VAD_SHA256: &str = "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3";
/// Anything smaller is a broken download (Whisper and vocal models).
const SMALLEST_BYTES: u64 = 10 << 20;
/// Silero VAD is ~2.3 MB.
const SMALLEST_VAD_BYTES: u64 = 1 << 20;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

/// A downloadable recognition asset: a Whisper model, vocal separator, or Silero VAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asset {
    Whisper(Model),
    Vocals,
    Vad,
}

impl Asset {
    pub fn path(self) -> PathBuf {
        match self {
            Self::Whisper(model) => model.path(),
            Self::Vocals => storage::data_dir().join("whisper-models").join(VOCALS_FILE),
            Self::Vad => storage::data_dir().join("whisper-models").join(VAD_FILE),
        }
    }

    fn smallest_bytes(self) -> u64 {
        match self {
            Self::Vad => SMALLEST_VAD_BYTES,
            Self::Whisper(_) | Self::Vocals => SMALLEST_BYTES,
        }
    }

    pub fn is_installed(self) -> bool {
        self.path()
            .metadata()
            .is_ok_and(|file| file.len() > self.smallest_bytes())
    }

    pub fn delete(self) -> std::io::Result<()> {
        match std::fs::remove_file(self.path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn url(self) -> String {
        match self {
            Self::Whisper(model) => format!("{BASE_URL}{}", model.file()),
            Self::Vocals => VOCALS_URL.to_owned(),
            Self::Vad => VAD_URL.to_owned(),
        }
    }

    fn host(self) -> &'static str {
        match self {
            Self::Vad => "raw.githubusercontent.com",
            Self::Whisper(_) | Self::Vocals => "huggingface.co",
        }
    }

    fn sha256(self) -> &'static str {
        match self {
            Self::Whisper(model) => model.sha256(),
            Self::Vocals => VOCALS_SHA256,
            Self::Vad => VAD_SHA256,
        }
    }
}

/// Quantized models: much smaller, nearly the same accuracy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Model {
    Base,
    #[default]
    Small,
    Medium,
    Turbo,
}

impl Model {
    pub const ALL: [Self; 4] = [Self::Base, Self::Small, Self::Medium, Self::Turbo];

    /// Best accuracy tier for this host: `Turbo` on macOS Metal GPU, `Medium` on CPU-only hosts.
    pub const fn best_for_host() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Turbo
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Medium
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "Base",
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Turbo => "Turbo",
        }
    }

    /// The approximate size of the download.
    pub fn megabytes(self) -> u32 {
        match self {
            Self::Base => 60,
            Self::Small => 190,
            Self::Medium => 539,
            Self::Turbo => 574,
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Base => "ggml-base-q5_1.bin",
            Self::Small => "ggml-small-q5_1.bin",
            Self::Medium => "ggml-medium-q5_0.bin",
            Self::Turbo => "ggml-large-v3-turbo-q5_0.bin",
        }
    }

    fn sha256(self) -> &'static str {
        match self {
            Self::Base => "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
            Self::Small => "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
            Self::Medium => "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f",
            Self::Turbo => "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        }
    }

    pub fn path(self) -> PathBuf {
        storage::data_dir().join("whisper-models").join(self.file())
    }

    pub fn is_installed(self) -> bool {
        self.path()
            .metadata()
            .is_ok_and(|file| file.len() > SMALLEST_BYTES)
    }

    pub fn delete(self) -> std::io::Result<()> {
        match std::fs::remove_file(self.path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// Bytes of a running download.
#[derive(Debug, Default)]
pub struct Received {
    bytes: AtomicU64,
    total: AtomicU64,
}

impl Received {
    /// `None` until the size is known.
    pub fn percent(&self) -> Option<u64> {
        let total = self.total.load(Ordering::Relaxed);
        (self.bytes.load(Ordering::Relaxed) * 100).checked_div(total)
    }
}

/// Leaves no half of a model behind; after the move there is nothing to remove.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Downloads an asset beside its place and moves it there once it is whole. Dropping the future
/// stops it. Runs inside [`crate::runtime::io`].
pub async fn download(asset: Asset, received: Arc<Received>) -> Result<()> {
    let disk =
        |error: std::io::Error| Error::Unplayable(format!("the model is not saved: {error}"));
    let target = asset.path();
    let part = Part(storage::unique_temp(&target));
    if let Some(folder) = target.parent() {
        tokio::fs::create_dir_all(folder).await.map_err(disk)?;
    }
    let mut response = innertube::http().get(asset.url()).send().await?;
    if !response.status().is_success() {
        return Err(Error::http(asset.host(), response.status().as_u16()));
    }
    let total = response.content_length().unwrap_or(0);
    received.total.store(total, Ordering::Relaxed);
    let mut file = tokio::fs::File::create(&part.0).await.map_err(disk)?;
    let mut hasher = Sha256::new();
    let mut bytes = 0;
    while let Some(chunk) = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk())
        .await
        .map_err(|_| Error::Network("the model download stalled".into()))??
    {
        file.write_all(&chunk).await.map_err(disk)?;
        hasher.update(&chunk);
        bytes += chunk.len() as u64;
        received.bytes.store(bytes, Ordering::Relaxed);
    }
    file.flush().await.map_err(disk)?;
    drop(file);
    if bytes < asset.smallest_bytes() || (total > 0 && bytes != total) {
        return Err(Error::Network("the download is incomplete".into()));
    }
    if hasher.finalize_hex() != asset.sha256() {
        return Err(Error::Unplayable("the model checksum does not match".into()));
    }
    tokio::fs::rename(&part.0, &target).await.map_err(disk)
}
