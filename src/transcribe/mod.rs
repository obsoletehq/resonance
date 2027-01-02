mod lines;
pub mod models;
mod preprocess;
mod vad;
mod vocals;
mod worker;

pub use worker::{AudioInput, Job, SamplingMode, run, unload};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Load {
    #[default]
    Low,
    Medium,
    High,
}

impl Load {
    /// Leaves a wide margin, so that playback and the window never starve.
    pub fn threads(self, cores: usize) -> usize {
        let cores = cores.max(1);
        match self {
            Self::Low => cores.min(2),
            Self::Medium => (cores / 4).max(2),
            Self::High => (cores / 2).max(2),
        }
    }
}

pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(4, usize::from)
}
