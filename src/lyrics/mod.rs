//! Finding the lyrics of a track across providers in default priority order.
//!
//! Everything runs inside [`crate::runtime::io`].

mod canonical;
mod kugou;
pub mod language;
mod limusic;
pub mod lrc;
pub mod lrclib;
mod lrcred;
mod lyricsfile;
mod lyricsplus;
pub mod matching;
mod netease;
mod qq;
pub mod ttml;
mod unison;

use std::{future::Future, time::Duration};

use futures::stream::{FuturesOrdered, StreamExt as _};

use crate::{
    innertube::{
        self, Error, Result,
        catalog::{SearchFilter, search_raw},
    },
    models::{Lyrics, SearchResult, Track},
    runtime,
};
use matching::{Speed, Wanted};

/// Stagger between provider launches so top-priority hits avoid unnecessary requests below them.
const STAGGER: Duration = Duration::from_millis(300);
/// Per-provider time budget so one slow API never blocks lower-priority providers.
const PROVIDER_BUDGET: Duration = Duration::from_secs(10);
pub(super) const USER_AGENT: &str = concat!("Resonance/", env!("CARGO_PKG_VERSION"), " (lyrics)");
pub(super) const MAX_BODY: usize = 4 << 20;
pub(super) const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Limusic,
    Unison,
    LyricsPlus,
    LrcRed,
    Lrclib,
    YouTube,
    NetEase,
    Qq,
    Kugou,
}

impl Provider {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Limusic => "Limusic",
            Self::Unison => "Unison",
            Self::LyricsPlus => "LyricsPlus",
            Self::LrcRed => "Lrc.Red",
            Self::Lrclib => "LRCLIB",
            Self::YouTube => "YouTube Music",
            Self::NetEase => "NetEase",
            Self::Qq => "QQ Music",
            Self::Kugou => "Kugou",
        }
    }

    /// Top-tier providers that primarily serve word-by-word lyrics.
    const fn is_word_tier(self) -> bool {
        matches!(
            self,
            Self::Limusic | Self::Unison | Self::LyricsPlus | Self::LrcRed
        )
    }
}

/// Default provider priority order (matching Limusic's default list).
pub const DEFAULT_PROVIDERS: [Provider; 9] = [
    Provider::Limusic,
    Provider::Unison,
    Provider::LyricsPlus,
    Provider::LrcRed,
    Provider::Lrclib,
    Provider::YouTube,
    Provider::NetEase,
    Provider::Qq,
    Provider::Kugou,
];

type Found = Result<Option<Lyrics>>;

async fn within(limit: Duration, search: impl Future<Output = Found>) -> Found {
    tokio::time::timeout(limit, search)
        .await
        .unwrap_or_else(|_| Err(Error::Network("the lyrics search took too long".into())))
}

/// Incremental selector that reads provider answers in priority order and stops as soon as
/// no remaining provider can improve on what was already found.
#[derive(Default)]
struct Picker {
    synced: Option<Lyrics>,
    plain: Option<Lyrics>,
    failure: Option<Error>,
}

impl Picker {
    /// Records one provider's answer in priority order. Returns `Some(lyrics)` when settled.
    fn push(&mut self, provider: Provider, found: Found) -> Option<Lyrics> {
        let lyrics = match found {
            Ok(Some(lyrics)) => Some(lrc::unsync_flat(lyrics)),
            Ok(None) => None,
            Err(error) => {
                log::info!("lyrics from {}: {error}", provider.name());
                self.failure = Some(error);
                None
            }
        };
        if let Some(lyrics) = lyrics {
            if lyrics.has_words() {
                return Some(lyrics);
            }
            if lyrics.synced {
                if self.synced.is_none() {
                    self.synced = Some(lyrics);
                }
            } else if self.plain.is_none() {
                self.plain = Some(lyrics);
            }
        }
        // Once past the word-by-word tier, the first line-synced hit settles immediately.
        if !provider.is_word_tier()
            && let Some(synced) = self.synced.take()
        {
            return Some(synced);
        }
        None
    }

    fn finish(self) -> Result<Lyrics> {
        match (self.synced.or(self.plain), self.failure) {
            (Some(lyrics), _) => Ok(lyrics),
            (None, Some(error)) => Err(error),
            (None, None) => Err(Error::NotFound),
        }
    }
}

/// Stagger slots for `DEFAULT_PROVIDERS`: Limusic shares slot 0 with Unison so a Limusic miss
/// adds no delay to Unison.
fn start_slots() -> [(Provider, u32); DEFAULT_PROVIDERS.len()] {
    let mut slot = 0u32;
    DEFAULT_PROVIDERS.map(|provider| {
        let at = slot;
        if provider != Provider::Limusic {
            slot += 1;
        }
        (provider, at)
    })
}

async fn ask(provider: Provider, track: &Track, wanted: &Wanted) -> Found {
    match provider {
        Provider::Limusic => limusic::find(track).await,
        Provider::Unison => unison::find(track).await,
        Provider::LyricsPlus => {
            let album = track.album.as_ref().map(|a| a.title.as_str());
            lyricsplus::find(wanted, album).await
        }
        Provider::LrcRed => lrcred::find(wanted).await,
        Provider::Lrclib => from_lrclib(track).await,
        Provider::YouTube => from_youtube(track).await,
        Provider::NetEase => netease::find(wanted).await,
        Provider::Qq => qq::find(wanted).await,
        Provider::Kugou => kugou::find(wanted).await,
    }
}

/// One lyrics choice shown in the manual lyrics picker dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchCandidate {
    pub provider: String,
    pub provider_rank: usize,
    pub title: String,
    pub subtitle: String,
    pub duration_ms: u64,
    pub lyrics: Lyrics,
}

/// Timeout for each provider in manual search (matches `PROVIDER_BUDGET` so multi-hop
/// providers like NetEase/QQ/Kugou do not silently time out while faster ones stream in).
const SEARCH_TIMEOUT: Duration = PROVIDER_BUDGET;
/// Maximum allowed difference between a candidate's length and the playing track's length.
const MAX_LENGTH_DIFF_MS: u64 = 10_000;

/// Whether `candidate` matches the playing track's duration within ±10s.
pub fn within_length(candidate: &SearchCandidate, playing_ms: u64) -> bool {
    if playing_ms == 0 {
        return true;
    }
    if candidate.duration_ms > 0 {
        return candidate.duration_ms.abs_diff(playing_ms) <= MAX_LENGTH_DIFF_MS;
    }
    if candidate.lyrics.synced
        && let Some(last_end) = candidate
            .lyrics
            .lines
            .iter()
            .map(|line| line.end_ms.max(line.start_ms))
            .max()
        && last_end > playing_ms + MAX_LENGTH_DIFF_MS
    {
        return false;
    }
    true
}

/// Picks the single best LRCLIB manual search candidate within ±10s:
/// word-synced > line-synced > plain, then closest duration to `playing_ms`, then response order.
pub(super) fn best_lrclib_candidate(
    candidates: Vec<SearchCandidate>,
    playing_ms: u64,
) -> Option<SearchCandidate> {
    candidates
        .into_iter()
        .enumerate()
        .filter(|(_, c)| within_length(c, playing_ms))
        .min_by_key(|(index, c)| {
            let tier = if c.lyrics.has_words() {
                0u8
            } else if c.lyrics.synced {
                1
            } else {
                2
            };
            let diff = if playing_ms > 0 {
                c.duration_ms.abs_diff(playing_ms)
            } else {
                0
            };
            (tier, diff, *index)
        })
        .map(|(_, c)| c)
}

/// Keeps provider tasks alive while results stream in; dropping it aborts remaining requests.
pub struct SearchStream {
    rx: tokio::sync::mpsc::UnboundedReceiver<Result<Vec<SearchCandidate>>>,
    _tasks: Vec<runtime::Io<()>>,
}

impl SearchStream {
    pub async fn recv(&mut self) -> Option<Result<Vec<SearchCandidate>>> {
        self.rx.recv().await
    }
}

/// Streams lyrics candidates from all providers in parallel as each finishes, filtered to
/// within ±10s of the playing track's duration.
pub fn search_stream(
    track: Option<Track>,
    query: String,
    use_track_meta: bool,
) -> SearchStream {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let query = query.trim().to_owned();
    if query.is_empty() {
        return SearchStream {
            rx,
            _tasks: Vec::new(),
        };
    }
    let playing_ms = track.as_ref().map_or(0, |t| t.duration_ms);
    let search_track = match track {
        Some(track) if use_track_meta => track,
        _ => {
            let (artist, title) = match query.split_once(" - ") {
                Some((a, t)) if !a.trim().is_empty() && !t.trim().is_empty() => {
                    (a.trim().to_owned(), t.trim().to_owned())
                }
                _ => (String::new(), query.clone()),
            };
            Track {
                id: "local:search".into(),
                title,
                artists: if artist.is_empty() {
                    Vec::new()
                } else {
                    vec![crate::models::TrackArtist {
                        id: None,
                        name: artist,
                    }]
                },
                duration_ms: playing_ms,
                ..Track::default()
            }
        }
    };
    let wanted = Wanted::of(&search_track);
    let default_title = search_track.title.clone();
    let default_subtitle = search_track.artists_line();

    let mut tasks = Vec::with_capacity(DEFAULT_PROVIDERS.len());
    for (rank, provider) in DEFAULT_PROVIDERS.into_iter().enumerate() {
        let tx = tx.clone();
        let track = search_track.clone();
        let wanted = wanted.clone();
        let query = query.clone();
        let title = default_title.clone();
        let subtitle = default_subtitle.clone();
        tasks.push(runtime::io(async move {
            let result = if provider == Provider::Lrclib {
                let res = tokio::time::timeout(SEARCH_TIMEOUT, lrclib::search_by_hand(&query))
                    .await
                    .unwrap_or_else(|_| Err(Error::Network("timed out".into())));
                res.map(|records| {
                    let candidates = records
                        .into_iter()
                        .filter_map(|record| {
                            let lyrics = lrc::unsync_flat(record.lyrics()?);
                            let sub = [record.artist_name.as_str(), record.album_name.as_str()]
                                .into_iter()
                                .filter(|part| !part.is_empty())
                                .collect::<Vec<_>>()
                                .join(" · ");
                            let duration_ms = record.duration_ms();
                            Some(SearchCandidate {
                                provider: Provider::Lrclib.name().to_owned(),
                                provider_rank: rank,
                                title: record.track_name,
                                subtitle: sub,
                                duration_ms,
                                lyrics,
                            })
                        })
                        .collect();
                    best_lrclib_candidate(candidates, playing_ms)
                        .into_iter()
                        .collect::<Vec<_>>()
                })
            } else {
                let found = within(SEARCH_TIMEOUT, ask(provider, &track, &wanted)).await;
                found.map(|maybe| {
                    maybe
                        .map(lrc::unsync_flat)
                        .map(|lyrics| SearchCandidate {
                            provider: provider.name().to_owned(),
                            provider_rank: rank,
                            title,
                            subtitle,
                            duration_ms: 0,
                            lyrics,
                        })
                        .filter(|candidate| within_length(candidate, playing_ms))
                        .into_iter()
                        .collect::<Vec<_>>()
                })
            };
            let _ = tx.send(result);
        }));
    }
    SearchStream { rx, _tasks: tasks }
}

/// The best lyrics of `track`, or `NotFound` when every source answered that it has none.
pub async fn find(track: &Track) -> Result<Lyrics> {
    if track.title.trim().is_empty() {
        return Err(Error::NotFound);
    }
    let wanted = Wanted::of(track);
    let mut answers: FuturesOrdered<_> = start_slots()
        .into_iter()
        .map(|(provider, slot)| {
            let track = track.clone();
            let wanted = wanted.clone();
            runtime::io(async move {
                if slot > 0 {
                    tokio::time::sleep(STAGGER * slot).await;
                }
                let found = within(PROVIDER_BUDGET, ask(provider, &track, &wanted)).await;
                (provider, found)
            })
        })
        .collect();

    let mut picker = Picker::default();
    while let Some(joined) = answers.next().await {
        let (provider, found) = match joined {
            Ok(pair) => pair,
            Err(error) => {
                picker.failure = Some(Error::from(error));
                continue;
            }
        };
        if let Some(settled) = picker.push(provider, found) {
            return Ok(settled);
        }
    }
    picker.finish()
}

async fn from_lrclib(track: &Track) -> Found {
    let wanted = Wanted::of(track);
    // re-uploads are named freely, so a catalogue names the song first
    if track.is_soundcloud()
        && let Some(lyrics) = canonical::find(&wanted).await?
    {
        return Ok(Some(lyrics));
    }
    lrclib::find(&wanted).await
}

fn worth_showing(lyrics: Lyrics) -> Option<Lyrics> {
    (innertube::lyrics::written_lines(&lyrics) >= innertube::lyrics::FEWEST_WRITTEN_LINES)
        .then_some(lyrics)
}

async fn of_video(id: &str) -> Found {
    match innertube::lyrics::fetch(id).await {
        Ok(lyrics) => Ok(worth_showing(lyrics)),
        Err(Error::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// YouTube's own lyrics: of the video itself, else of the same song in the YouTube Music
/// catalogue, stretched when the track is a slowed or sped-up copy.
async fn from_youtube(track: &Track) -> Found {
    let wanted = Wanted::of(track);
    let own = (!track.is_soundcloud() && !track.is_local()).then_some(track.id.as_str());
    if let Some(id) = own
        && wanted.speed == Speed::Normal
        && let Some(lyrics) = of_video(id).await?
    {
        return Ok(Some(lyrics));
    }
    let names = wanted.names();
    let search = |index: usize| {
        let query = names
            .get(index)
            .map(|name| format!("{} {}", name.artist, name.title));
        async move {
            match query {
                Some(query) => search_raw(&query, Some(SearchFilter::Track)).await,
                None => Ok(Vec::new()),
            }
        }
    };
    let (first, second) = tokio::join!(search(0), search(1));
    let results = match (first, second) {
        (Err(error), Err(_)) => return Err(error),
        (first, second) => [first.unwrap_or_default(), second.unwrap_or_default()].concat(),
    };
    let tracks: Vec<Track> = results
        .into_iter()
        .filter_map(|result| match result {
            SearchResult::Track(track) => Some(track),
            _ => None,
        })
        .collect();
    let Some((found, scale)) = matching::pick(&names, &tracks, &wanted) else {
        return Ok(None);
    };
    if own == Some(found.id.as_str()) {
        return Ok(None);
    }
    Ok(of_video(&found.id)
        .await?
        .map(|lyrics| lyrics.scaled(scale)))
}

#[cfg(test)]
mod tests;
