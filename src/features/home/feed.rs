//! The public rows of the home page from `catalog::home` and `catalog::charts`, kept in memory.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{
    innertube::{self, catalog},
    models::{SearchResult, Shelf, Track, TrackArtist},
    runtime, soundcloud,
    state::MusicService,
    storage,
};

const FRESH: Duration = Duration::from_secs(10 * 60);
const ROW_LIMIT: usize = 20;
const PLAYLIST_LIMIT: usize = 8;

/// An album or public playlist card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    pub title: String,
    /// Album credits; empty for a playlist.
    pub artists: Vec<TrackArtist>,
    /// The playlist's byline.
    pub author: String,
    pub cover_url: String,
}

/// What the shelves hold, by kind.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Feed {
    pub albums: Vec<Card>,
    /// The most played songs on the shelves, the most played first.
    pub tracks: Vec<Track>,
    pub playlists: Vec<Card>,
}

impl Feed {
    pub fn from_shelves(shelves: &[Shelf]) -> Self {
        let mut feed = Self::default();
        let mut seen = HashSet::new();
        for item in shelves.iter().flat_map(|shelf| &shelf.items) {
            match item {
                SearchResult::Track(track) => {
                    if !track.unavailable && seen.insert(track.id.clone()) {
                        feed.tracks.push(track.clone());
                    }
                }
                SearchResult::Album {
                    id,
                    title,
                    artists,
                    cover,
                    ..
                } => {
                    if seen.insert(id.clone()) {
                        feed.albums.push(Card {
                            id: id.clone(),
                            title: title.clone(),
                            artists: artists.clone(),
                            author: String::new(),
                            cover_url: cover.as_ref().map(|c| c.url.clone()).unwrap_or_default(),
                        });
                    }
                }
                SearchResult::Playlist {
                    id,
                    title,
                    author,
                    cover,
                } => {
                    if seen.insert(id.clone()) {
                        feed.playlists.push(Card {
                            id: id.clone(),
                            title: title.clone(),
                            artists: Vec::new(),
                            author: author.clone().unwrap_or_default(),
                            cover_url: cover.as_ref().map(|c| c.url.clone()).unwrap_or_default(),
                        });
                    }
                }
                SearchResult::Artist { .. } => {}
            }
        }
        feed.tracks
            .sort_by_key(|track| std::cmp::Reverse(track.plays.unwrap_or(0)));
        feed.tracks.truncate(ROW_LIMIT);
        feed.albums.truncate(ROW_LIMIT);
        feed.playlists.truncate(PLAYLIST_LIMIT);
        feed
    }

    pub fn is_empty(&self) -> bool {
        self.albums.is_empty() && self.tracks.is_empty() && self.playlists.is_empty()
    }
}

type Kept = HashMap<MusicService, (Instant, Arc<Feed>)>;

static CACHE: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);

fn feed_path(service: MusicService) -> std::path::PathBuf {
    let name = match service {
        MusicService::Youtube => "youtube",
        MusicService::SoundCloud => "soundcloud",
    };
    storage::data_dir().join(format!("home_feed_{name}.json"))
}

fn load_from_disk(service: MusicService) -> Option<Arc<Feed>> {
    let bytes = std::fs::read(feed_path(service)).ok()?;
    let feed: Feed = serde_json::from_slice(&bytes).ok()?;
    (!feed.is_empty()).then(|| Arc::new(feed))
}

fn save_to_disk(service: MusicService, feed: Arc<Feed>) {
    if feed.is_empty() {
        return;
    }
    runtime::detach(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let path = feed_path(service);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_vec(&*feed) {
                use std::sync::atomic::{AtomicU64, Ordering};
                static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
                let moved = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, &path));
                if moved.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        })
        .await;
    });
}

/// The last answer of a service and whether it is still fresh.
/// Falls back to the last persisted feed (marked stale) so cold start renders immediately.
pub fn cached(service: MusicService) -> Option<(Arc<Feed>, bool)> {
    if let Some((at, feed)) = CACHE.lock().get(&service) {
        return Some((feed.clone(), at.elapsed() < FRESH));
    }
    let disk = load_from_disk(service)?;
    let stale_at = Instant::now().checked_sub(FRESH).unwrap_or_else(Instant::now);
    CACHE.lock().insert(service, (stale_at, disk.clone()));
    Some((disk, false))
}

/// Keeps `feed` for the next visit; a partial one is shown but asked for again.
pub fn keep(service: MusicService, feed: Arc<Feed>, complete: bool) {
    let now = Instant::now();
    let at = if complete {
        now
    } else {
        now.checked_sub(FRESH).unwrap_or(now)
    };
    CACHE.lock().insert(service, (at, feed.clone()));
    if complete && !feed.is_empty() {
        save_to_disk(service, feed);
    }
}

/// Both pages at once. One failing keeps the other; the error is for when nothing came.
pub async fn load(service: MusicService) -> Result<(Feed, bool), innertube::Error> {
    let (home, charts) = match service {
        MusicService::Youtube => futures::join!(catalog::home(), catalog::charts()),
        MusicService::SoundCloud => {
            futures::join!(soundcloud::selections(), soundcloud::charts())
        }
    };
    combine(home, charts)
}

fn combine(
    home: Result<Vec<Shelf>, innertube::Error>,
    charts: Result<Vec<Shelf>, innertube::Error>,
) -> Result<(Feed, bool), innertube::Error> {
    let complete = home.is_ok() && charts.is_ok();
    let mut shelves = Vec::new();
    let mut failure = None;
    for answer in [charts, home] {
        match answer {
            Ok(more) => shelves.extend(more),
            Err(error) => {
                log::warn!("home shelves: {error}");
                failure = Some(error);
            }
        }
    }
    let feed = Feed::from_shelves(&shelves);
    match failure {
        Some(error) if feed.is_empty() => Err(error),
        _ => Ok((feed, complete)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, plays: u64) -> SearchResult {
        SearchResult::Track(Track {
            id: id.into(),
            plays: Some(plays),
            ..Track::default()
        })
    }

    #[test]
    fn one_failing_page_keeps_the_other() {
        let shelf = Shelf {
            title: "Songs".into(),
            items: vec![song("a", 1), song("b", 5), song("a", 1)],
        };
        let down = || Err(innertube::Error::NotFound);
        let (feed, complete) = combine(Ok(vec![shelf]), down()).expect("partial");
        assert!(!complete);
        assert_eq!(
            feed.tracks.iter().map(|t| &t.id).collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert!(combine(down(), down()).is_err());
    }

    #[test]
    fn persists_and_restores_feed_from_disk_as_stale() {
        let service = MusicService::SoundCloud;
        let path = feed_path(service);
        let _ = std::fs::remove_file(&path);
        CACHE.lock().remove(&service);

        let feed = Arc::new(Feed {
            albums: vec![Card {
                id: "alb-1".into(),
                title: "Test Album".into(),
                artists: vec![TrackArtist {
                    id: None,
                    name: "Artist".into(),
                }],
                author: String::new(),
                cover_url: "https://example.com/c.jpg".into(),
            }],
            ..Feed::default()
        });
        let data = serde_json::to_vec(&*feed).expect("serialize");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, data).expect("write");

        let (restored, fresh) = cached(service).expect("restored from disk");
        assert!(!fresh);
        assert_eq!(restored, feed);

        CACHE.lock().remove(&service);
        let _ = std::fs::remove_file(&path);
    }
}
