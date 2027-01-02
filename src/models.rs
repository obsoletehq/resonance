use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Cover {
    pub url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackArtist {
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioVariant {
    MusicVideo,
    PremiumOnly,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlbumRef {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Track {
    pub id: String,
    pub playlist_item_id: Option<String>,
    pub set_video_id: Option<String>,
    pub title: String,
    pub artists: Vec<TrackArtist>,
    pub duration_ms: u64,
    pub album: Option<AlbumRef>,
    pub cover: Option<Cover>,
    pub explicit: bool,
    pub audio_variant: Option<AudioVariant>,
    pub unavailable: bool,
    /// Why `unavailable`: offered to Premium only; otherwise not out yet.
    pub premium_only: bool,
    pub plays: Option<u64>,
    pub release_date: Option<String>,
    pub permalink: Option<String>,
    pub added_at: Option<String>,
}

impl Track {
    pub fn artists_line(&self) -> String {
        let mut out = String::new();
        for artist in &self.artists {
            if artist.name.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(&artist.name);
        }
        out
    }

    pub fn cover_url(&self) -> &str {
        self.cover.as_ref().map_or("", |cover| cover.url.as_str())
    }

    pub fn artist_id(&self) -> Option<&str> {
        self.artists.iter().find_map(|artist| artist.id.as_deref())
    }

    pub fn is_local(&self) -> bool {
        self.id.starts_with("local:")
    }

    pub fn is_soundcloud(&self) -> bool {
        self.id.starts_with(crate::soundcloud::ID_PREFIX)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchType {
    #[default]
    All,
    Track,
    Artist,
    Album,
    Playlist,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SearchResult {
    Track(Track),
    Artist {
        id: String,
        name: String,
        cover: Option<Cover>,
    },
    Album {
        id: String,
        title: String,
        artists: Vec<TrackArtist>,
        year: Option<u32>,
        cover: Option<Cover>,
    },
    Playlist {
        id: String,
        title: String,
        author: Option<String>,
        cover: Option<Cover>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseType {
    #[default]
    Album,
    Single,
    Ep,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub artists: Vec<TrackArtist>,
    pub year: Option<u32>,
    pub cover: Option<Cover>,
    pub explicit: bool,
    pub track_count: Option<u32>,
    pub release_type: ReleaseType,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ArtistDetails {
    pub id: String,
    pub name: String,
    pub cover: Option<Cover>,
    pub monthly_listeners: Option<String>,
    pub followers: Option<u64>,
    pub bio: Option<String>,
    pub verified: bool,
    pub tracks: Vec<Track>,
    pub albums: Vec<Release>,
    pub singles: Vec<Release>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CollectionDetails {
    pub id: String,
    pub title: String,
    pub artists: Vec<TrackArtist>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub year: Option<u32>,
    pub cover: Option<Cover>,
    pub track_count: Option<u32>,
    pub release_type: ReleaseType,
    pub tracks: Vec<Track>,
    pub continuation: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<SearchResult>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LyricWord {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub words: Vec<LyricWord>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
    pub source: Option<String>,
}

impl Lyrics {
    pub fn has_words(&self) -> bool {
        self.synced && self.lines.iter().any(|line| !line.words.is_empty())
    }

    pub fn quality(&self) -> u8 {
        u8::from(self.synced) + u8::from(self.has_words())
    }

    pub fn scaled(mut self, scale: f64) -> Self {
        if (scale - 1.).abs() < 0.005 {
            return self;
        }
        let stretch = |ms: &mut u64| *ms = (*ms as f64 * scale).round() as u64;
        for line in &mut self.lines {
            stretch(&mut line.start_ms);
            stretch(&mut line.end_ms);
            for word in &mut line.words {
                stretch(&mut word.start_ms);
                stretch(&mut word.end_ms);
            }
        }
        self
    }
}
