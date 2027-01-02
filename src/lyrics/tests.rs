use super::*;
use crate::models::{LyricLine, LyricWord, TrackArtist};

fn lyrics(source: &str, synced: bool, words: bool) -> Lyrics {
    let word = LyricWord {
        start_ms: 1000,
        end_ms: 2000,
        text: "a".into(),
    };
    Lyrics {
        lines: vec![
            LyricLine {
                start_ms: 1000,
                end_ms: 2000,
                text: "a".into(),
                words: if words { vec![word] } else { Vec::new() },
            },
            LyricLine {
                start_ms: 3000,
                end_ms: 4000,
                text: "b".into(),
                words: Vec::new(),
            },
        ],
        synced,
        source: Some(source.into()),
    }
}

fn pick_from(answers: Vec<(Provider, Found)>) -> Result<Lyrics> {
    let mut picker = Picker::default();
    for (provider, found) in answers {
        if let Some(settled) = picker.push(provider, found) {
            return Ok(settled);
        }
    }
    picker.finish()
}

#[test]
fn default_order_matches_limusic_priority() {
    assert_eq!(
        DEFAULT_PROVIDERS,
        [
            Provider::Limusic,
            Provider::Unison,
            Provider::LyricsPlus,
            Provider::LrcRed,
            Provider::Lrclib,
            Provider::YouTube,
            Provider::NetEase,
            Provider::Qq,
            Provider::Kugou,
        ]
    );
}

#[test]
fn word_tier_beats_line_synced_and_lrclib_settles_immediately() {
    let plain = |name| Ok(Some(lyrics(name, false, false)));
    let lines = |name| Ok(Some(lyrics(name, true, false)));
    let words = |name| Ok(Some(lyrics(name, true, true)));

    // Unison word-by-word beats LyricsPlus word-by-word.
    let picked = pick_from(vec![
        (Provider::Limusic, Ok(None)),
        (Provider::Unison, words("Unison")),
        (Provider::LyricsPlus, words("LyricsPlus")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("Unison"));

    // Within the word tier, a later word-by-word beats an earlier line-synced.
    let picked = pick_from(vec![
        (Provider::Limusic, lines("Limusic")),
        (Provider::Unison, lines("Unison")),
        (Provider::LyricsPlus, words("LyricsPlus")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("LyricsPlus"));

    // LRCLIB word-synced beats an earlier line-synced hit from LyricsPlus.
    let picked = pick_from(vec![
        (Provider::Limusic, Ok(None)),
        (Provider::Unison, Ok(None)),
        (Provider::LyricsPlus, lines("LyricsPlus")),
        (Provider::LrcRed, Ok(None)),
        (Provider::Lrclib, words("LRCLIB")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("LRCLIB"));
    assert!(picked.has_words());

    // LRCLIB line-synced settles immediately without waiting for NetEase word-by-word.
    let picked = pick_from(vec![
        (Provider::Limusic, Ok(None)),
        (Provider::Unison, Ok(None)),
        (Provider::LyricsPlus, Ok(None)),
        (Provider::LrcRed, Ok(None)),
        (Provider::Lrclib, lines("LRCLIB")),
        (Provider::NetEase, words("NetEase")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("LRCLIB"));

    // Synced beats plain even when plain came from an earlier provider.
    let picked = pick_from(vec![
        (Provider::Unison, plain("Unison")),
        (Provider::Lrclib, plain("LRCLIB")),
        (Provider::YouTube, lines("YouTube Music")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("YouTube Music"));

    // Flat-synced (all cues identical) downgrades to plain so a real synced provider wins.
    let flat = Lyrics {
        lines: vec![
            LyricLine {
                start_ms: 0,
                end_ms: 0,
                text: "a".into(),
                words: Vec::new(),
            },
            LyricLine {
                start_ms: 0,
                end_ms: 0,
                text: "b".into(),
                words: Vec::new(),
            },
        ],
        synced: true,
        source: Some("LyricsPlus".into()),
    };
    let picked = pick_from(vec![
        (Provider::LyricsPlus, Ok(Some(flat))),
        (Provider::Lrclib, lines("LRCLIB")),
    ])
    .unwrap();
    assert_eq!(picked.source.as_deref(), Some("LRCLIB"));
}

#[test]
fn a_failed_source_is_not_an_absent_text() {
    let failed = || Err(Error::Network("down".into()));
    assert_eq!(
        pick_from(vec![(Provider::Limusic, Ok(None)), (Provider::Unison, Ok(None))]),
        Err(Error::NotFound)
    );
    assert_eq!(
        pick_from(vec![(Provider::Limusic, failed()), (Provider::Unison, Ok(None))]),
        Err(failed().unwrap_err())
    );
    assert!(
        pick_from(vec![
            (Provider::Limusic, failed()),
            (Provider::Lrclib, Ok(Some(lyrics("LRCLIB", true, false)))),
        ])
        .is_ok()
    );
}

#[test]
fn search_candidates_are_filtered_to_ten_seconds_of_playing_length() {
    let make = |duration_ms| SearchCandidate {
        provider: "LRCLIB".into(),
        provider_rank: 4,
        title: "Song".into(),
        subtitle: "Artist".into(),
        duration_ms,
        lyrics: lyrics("LRCLIB", true, false),
    };
    assert!(within_length(&make(180_000), 180_000));
    assert!(within_length(&make(190_000), 180_000));
    assert!(within_length(&make(170_000), 180_000));
    assert!(!within_length(&make(190_001), 180_000));
    assert!(!within_length(&make(169_999), 180_000));
    assert!(within_length(&make(250_000), 0));
}

#[test]
fn best_lrclib_candidate_prefers_word_synced_then_closest_duration() {
    let make = |title: &str, duration_ms, synced, words| SearchCandidate {
        provider: "LRCLIB".into(),
        provider_rank: 4,
        title: title.into(),
        subtitle: "Artist".into(),
        duration_ms,
        lyrics: lyrics("LRCLIB", synced, words),
    };
    let picked = best_lrclib_candidate(
        vec![
            make("too-long-word", 200_000, true, true),
            make("exact-line", 166_000, true, false),
            make("far-word", 174_000, true, true),
            make("close-word", 167_000, true, true),
        ],
        166_000,
    )
    .expect("one winner");
    assert_eq!(picked.title, "close-word");

    let line_winner = best_lrclib_candidate(
        vec![
            make("far-line", 173_000, true, false),
            make("close-line", 165_000, true, false),
        ],
        166_000,
    )
    .expect("one winner");
    assert_eq!(line_winner.title, "close-line");
}

#[tokio::test]
async fn search_stream_keeps_tasks_alive_until_they_send() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let task = runtime::io(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tx.send(Ok(Vec::new()));
    });
    let mut stream = SearchStream {
        rx,
        _tasks: vec![task],
    };
    assert!(stream.recv().await.is_some());
    assert!(stream.recv().await.is_none());
}

fn track(id: &str, title: &str, artist: &str, seconds: u64) -> Track {
    Track {
        id: id.into(),
        title: title.into(),
        artists: vec![TrackArtist {
            id: None,
            name: artist.into(),
        }],
        duration_ms: seconds * 1000,
        ..Track::default()
    }
}

#[tokio::test]
#[ignore = "network"]
async fn finds_lyrics_live() {
    let tracks = [
        track("dQw4w9WgXcQ", "Never Gonna Give You Up", "Rick Astley", 213),
        track("sc:1", "Daft Punk - One More Time", "reuploads", 320),
        track("sc:2", "Кино - Группа крови (slowed)", "someone", 330),
        track("local:1", "Bohemian Rhapsody", "Queen", 354),
    ];
    for track in tracks {
        let started = std::time::Instant::now();
        let found = find(&track).await;
        println!(
            "{}: {:?} in {:?}",
            track.title,
            found.as_ref().map(|l| (&l.source, l.quality(), l.lines.len())),
            started.elapsed()
        );
    }
}
