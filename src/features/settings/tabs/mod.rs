mod about;
mod account;
mod appearance;
mod discord;
mod listenbrainz;
mod lyrics;
mod overlay;
mod playback;
mod shortcuts;
mod storage;
mod youtube;

pub use {
    about::AboutTab, account::AccountTab, appearance::AppearanceTab, discord::DiscordTab,
    listenbrainz::ListenBrainzTab, lyrics::LyricsTab, overlay::OverlayTab, playback::PlaybackTab,
    shortcuts::ShortcutsTab, storage::StorageTab, youtube::YoutubeTab,
};
