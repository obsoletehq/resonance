//! Port of `engine/radioMode.ts`: a station is endless and refills before it runs out.

use std::{collections::HashSet, future::Future};

use rand::seq::SliceRandom as _;

use super::state::Repeat;
use crate::{innertube, models::Track};

pub const RADIO_CONTEXT_PREFIX: &str = "radio:";
pub const WAVE_CONTEXT_PREFIX: &str = "wave:";
pub const DAILY_MIX_CONTEXT_PREFIX: &str = "playlist:daily-mix-";
/// Refill once this few tracks (or fewer) are left after the current one.
pub const RADIO_REFILL_THRESHOLD: usize = 1;
pub const RADIO_QUEUE_SIZE: usize = 20;
pub const RADIO_REFILL_SIZE: usize = 20;
pub const PLAYLIST_SEED_LIMIT: usize = 5;
pub const STATION_EMPTY_KEY: &str = "playlist.station_empty";

pub fn is_wave_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(WAVE_CONTEXT_PREFIX))
}

pub fn is_radio_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(RADIO_CONTEXT_PREFIX)) || is_wave_context(context)
}

pub fn is_daily_mix_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(DAILY_MIX_CONTEXT_PREFIX))
}

/// What the repeat button switches to: off -> all -> one -> off, radio skips "all".
pub fn next_repeat_mode(current: Repeat, radio: bool) -> Repeat {
    match current {
        Repeat::Off if radio => Repeat::One,
        Repeat::Off => Repeat::All,
        Repeat::All if !radio => Repeat::One,
        _ => Repeat::Off,
    }
}

/// A lone seed fills the queue to 20 in all, later refills add 20.
pub fn similar_batch_size(queue_len: usize) -> usize {
    if queue_len <= 1 {
        RADIO_QUEUE_SIZE - 1
    } else {
        RADIO_REFILL_SIZE
    }
}

pub fn should_refill_radio(queue_len: usize, current: usize) -> bool {
    queue_len.saturating_sub(current + 1) <= RADIO_REFILL_THRESHOLD
}

/// True when `track` can seed a station.
pub fn is_station_seed(track: &Track) -> bool {
    !track.is_local() && !track.unavailable && !track.id.is_empty()
}

/// True when `tracks` contains at least one playable remote track to seed a station.
pub fn has_station_seed(tracks: &[Track]) -> bool {
    tracks.iter().any(is_station_seed)
}

/// Picks up to `limit` distinct random playable remote track ids.
pub fn select_playlist_seeds(tracks: &[Track], limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids: Vec<String> = tracks
        .iter()
        .filter(|t| is_station_seed(t))
        .filter(|t| seen.insert(t.id.clone()))
        .map(|t| t.id.clone())
        .collect();
    ids.shuffle(&mut rand::rng());
    ids.truncate(limit);
    ids
}

/// What to do after trying native `RDAMPL` playlist radio.
#[derive(Debug)]
pub enum NativeOutcome {
    Start(Vec<Track>),
    Fallback(Option<innertube::Error>),
    Abort(innertube::Error),
}

/// Classifies a native `RDAMPL` response: start immediately, fall back, or abort on network error.
pub fn classify_native_station(
    result: innertube::Result<Vec<Track>>,
    hidden: impl Fn(&Track) -> bool,
    limit: usize,
) -> NativeOutcome {
    match result {
        Ok(list) => {
            let queue: Vec<Track> = list
                .into_iter()
                .filter(|t| !t.unavailable && !hidden(t))
                .take(limit)
                .collect();
            if queue.is_empty() {
                NativeOutcome::Fallback(None)
            } else {
                NativeOutcome::Start(queue)
            }
        }
        Err(error @ innertube::Error::Network(_)) => NativeOutcome::Abort(error),
        Err(error) => NativeOutcome::Fallback(Some(error)),
    }
}

/// Toast key when a station resolves with no playable tracks.
pub fn empty_station_title_key(first_error: Option<&innertube::Error>) -> &'static str {
    first_error.map_or(STATION_EMPTY_KEY, innertube::Error::message_key)
}

/// Result of fetching multi-seed fallback radio batches for a playlist station.
#[derive(Debug)]
pub struct FallbackStation {
    pub batches: Vec<Vec<Track>>,
    pub exclude_ids: HashSet<String>,
    pub first_error: Option<innertube::Error>,
}

/// Fetches remote playlist tracks if needed, samples seeds, and runs parallel radio lookups.
/// Keeps `first_error` from an earlier failed native attempt if fallback lookups also fail.
pub async fn collect_fallback_station<FP, FutP, FR, FutR>(
    remote_id: Option<String>,
    mut tracks: Vec<Track>,
    mut first_error: Option<innertube::Error>,
    fetch_playlist: FP,
    fetch_radio: FR,
) -> innertube::Result<FallbackStation>
where
    FP: FnOnce(String) -> FutP,
    FutP: Future<Output = innertube::Result<Vec<Track>>>,
    FR: Fn(String) -> FutR,
    FutR: Future<Output = innertube::Result<Vec<Track>>>,
{
    if !has_station_seed(&tracks)
        && let Some(id) = remote_id
    {
        match fetch_playlist(id).await {
            Ok(list) => tracks = list,
            Err(error) => return Err(first_error.unwrap_or(error)),
        }
    }
    let exclude_ids: HashSet<String> = tracks.iter().map(|t| t.id.clone()).collect();
    let seeds = select_playlist_seeds(&tracks, PLAYLIST_SEED_LIMIT);
    let answers = if seeds.is_empty() {
        Vec::new()
    } else {
        futures::future::join_all(seeds.into_iter().map(fetch_radio)).await
    };
    let mut batches = Vec::with_capacity(answers.len());
    for answer in answers {
        match answer {
            Ok(batch) => batches.push(batch),
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    Ok(FallbackStation {
        batches,
        exclude_ids,
        first_error,
    })
}

/// Round-robin blends radio batches: prefers tracks outside `exclude_ids`, then fills from them.
pub fn blend_radio_batches(
    batches: Vec<Vec<Track>>,
    exclude_ids: &HashSet<String>,
    hidden: impl Fn(&Track) -> bool,
    limit: usize,
) -> Vec<Track> {
    let max_len = batches.iter().map(Vec::len).max().unwrap_or(0);
    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(limit);
    let mut deferred = Vec::new();
    for index in 0..max_len {
        for batch in &batches {
            let Some(track) = batch.get(index) else {
                continue;
            };
            if track.unavailable || hidden(track) || !seen.insert(track.id.clone()) {
                continue;
            }
            if exclude_ids.contains(&track.id) {
                deferred.push(track.clone());
            } else {
                result.push(track.clone());
                if result.len() >= limit {
                    return result;
                }
            }
        }
    }
    for track in deferred {
        result.push(track);
        if result.len() >= limit {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            ..Track::default()
        }
    }

    fn local(id: &str) -> Track {
        Track {
            id: format!("local:{id}"),
            title: id.into(),
            ..Track::default()
        }
    }

    #[test]
    fn has_station_seed_requires_playable_remote_track() {
        assert!(!has_station_seed(&[]));
        assert!(!has_station_seed(&[local("a")]));
        assert!(!has_station_seed(&[Track {
            unavailable: true,
            ..remote("a")
        }]));
        assert!(!has_station_seed(&[remote("")]));
        assert!(has_station_seed(&[local("a"), remote("b")]));
    }

    #[test]
    fn select_playlist_seeds_filters_dedups_and_caps() {
        let tracks = vec![
            local("x"),
            remote("a"),
            remote("a"),
            Track {
                unavailable: true,
                ..remote("u")
            },
            remote("b"),
            remote("c"),
            remote("d"),
            remote("e"),
            remote("f"),
        ];
        let seeds = select_playlist_seeds(&tracks, PLAYLIST_SEED_LIMIT);
        assert_eq!(seeds.len(), PLAYLIST_SEED_LIMIT);
        let unique: HashSet<&String> = seeds.iter().collect();
        assert_eq!(unique.len(), PLAYLIST_SEED_LIMIT);
        assert!(!seeds.iter().any(|id| id == "u" || id.starts_with("local:")));
    }

    #[test]
    fn blend_radio_batches_interleaves_prefers_fresh_and_falls_back() {
        let batch1 = vec![
            remote("in1"),
            remote("a1"),
            remote("dup"),
            remote("hid"),
            remote("a2"),
        ];
        let batch2 = vec![
            remote("b1"),
            remote("dup"),
            Track {
                unavailable: true,
                ..remote("u1")
            },
            remote("in2"),
        ];
        let exclude: HashSet<String> = ["in1", "in2"].into_iter().map(str::to_owned).collect();
        let blended = blend_radio_batches(
            vec![batch1, batch2],
            &exclude,
            |track| track.id == "hid",
            5,
        );
        let ids: Vec<&str> = blended.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["b1", "a1", "dup", "a2", "in1"]);
    }

    #[test]
    fn classify_native_station_starts_falls_back_or_aborts_on_network() {
        let input = vec![
            remote("a"),
            Track {
                unavailable: true,
                ..remote("u")
            },
            remote("hid"),
            remote("b"),
            remote("c"),
        ];
        match classify_native_station(Ok(input), |t| t.id == "hid", 2) {
            NativeOutcome::Start(queue) => {
                let ids: Vec<&str> = queue.iter().map(|t| t.id.as_str()).collect();
                assert_eq!(ids, ["a", "b"]);
            }
            other => panic!("expected Start, got {other:?}"),
        }
        assert!(matches!(
            classify_native_station(Ok(vec![remote("hid")]), |t| t.id == "hid", 5),
            NativeOutcome::Fallback(None)
        ));
        assert!(matches!(
            classify_native_station(Err(innertube::Error::NotFound), |_| false, 5),
            NativeOutcome::Fallback(Some(innertube::Error::NotFound))
        ));
        assert!(matches!(
            classify_native_station(Err(innertube::Error::Network("offline".into())), |_| false, 5),
            NativeOutcome::Abort(innertube::Error::Network(_))
        ));
    }

    #[test]
    fn empty_station_title_key_uses_info_key_without_error() {
        assert_eq!(empty_station_title_key(None), STATION_EMPTY_KEY);
        let err = innertube::Error::http("next", 503);
        assert_eq!(empty_station_title_key(Some(&err)), err.message_key());
    }

    #[test]
    fn collect_fallback_station_preserves_native_error_when_playlist_fetch_fails() {
        let native_err = innertube::Error::http("next", 500);
        let err = futures::executor::block_on(collect_fallback_station(
            Some("PL1".into()),
            Vec::new(),
            Some(native_err.clone()),
            |_| async { Err(innertube::Error::NotFound) },
            |_| async { Ok(Vec::new()) },
        ))
        .unwrap_err();
        assert_eq!(err, native_err);
    }

    #[test]
    fn collect_fallback_station_fetches_remote_tracks_and_keeps_first_radio_error() {
        let fallback = futures::executor::block_on(collect_fallback_station(
            Some("PL1".into()),
            Vec::new(),
            None,
            |id| async move {
                assert_eq!(id, "PL1");
                Ok(vec![remote("s1"), remote("s2")])
            },
            |seed| async move {
                if seed == "s1" {
                    Err(innertube::Error::http("next", 503))
                } else {
                    Ok(vec![remote("r1")])
                }
            },
        ))
        .unwrap();
        assert_eq!(fallback.batches.len(), 1);
        assert_eq!(fallback.batches[0][0].id, "r1");
        assert!(fallback.exclude_ids.contains("s1"));
        assert!(fallback.exclude_ids.contains("s2"));
        assert_eq!(
            fallback.first_error,
            Some(innertube::Error::http("next", 503))
        );
    }
}
