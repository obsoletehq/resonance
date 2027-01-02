use crate::{
    innertube::{self, Error, Result, audio::AudioStream, catalog},
    models::{CollectionDetails, Track},
    soundcloud,
};

#[derive(Clone, Debug)]
pub enum Audio {
    Youtube(AudioStream),
    SoundCloud(soundcloud::Stream),
}

impl From<AudioStream> for Audio {
    fn from(stream: AudioStream) -> Self {
        Self::Youtube(stream)
    }
}

impl From<soundcloud::Stream> for Audio {
    fn from(stream: soundcloud::Stream) -> Self {
        Self::SoundCloud(stream)
    }
}

pub async fn resolve(track_id: &str) -> Result<Audio> {
    match soundcloud::native_id(track_id) {
        Some(id) => Ok(soundcloud::resolve_stream(id).await?.into()),
        None => Ok(innertube::audio::resolve(track_id).await?.into()),
    }
}

pub async fn download(track_id: &str) -> Result<Vec<u8>> {
    match resolve(track_id).await? {
        Audio::Youtube(stream) => match download_youtube(&stream).await {
            Err(error) if innertube::audio::is_refusal(&error) => {
                let stream = innertube::audio::replace(track_id, &stream).await?;
                download_youtube(&stream).await
            }
            result => result,
        },
        Audio::SoundCloud(stream) if stream.preview => Err(Error::Unplayable(
            "SoundCloud offers only a preview of this track".into(),
        )),
        Audio::SoundCloud(stream) => soundcloud::media::download(stream).await,
    }
}

async fn download_youtube(stream: &AudioStream) -> Result<Vec<u8>> {
    innertube::audio::download_all(&stream.url, stream.content_length, |_, _| {}).await
}

pub async fn radio(track_id: &str) -> Result<Vec<Track>> {
    match soundcloud::native_id(track_id) {
        Some(id) => soundcloud::related(id).await,
        None => catalog::radio(track_id).await,
    }
}

pub async fn playlist(id: &str) -> Result<CollectionDetails> {
    if soundcloud::account::is_soundcloud_id(id) {
        let native = soundcloud::account::native_playlist_id(id).ok_or(Error::NotFound)?;
        return soundcloud::account::playlist(native).await;
    }
    match catalog::playlist(id).await {
        Err(_) if innertube::auth::is_signed_in() => innertube::account::playlist(id).await,
        answer => answer,
    }
}
