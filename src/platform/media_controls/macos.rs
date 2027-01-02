//! Native macOS Now Playing and remote media controls via the MediaPlayer framework.

use std::ptr::NonNull;

use block2::RcBlock;
use futures::channel::mpsc::UnboundedSender;
use objc2::{AnyThread, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSImage;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSData, NSMutableDictionary, NSNumber, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle,
    MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration,
    MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingInfoMediaType,
    MPNowPlayingInfoPropertyDefaultPlaybackRate, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyMediaType, MPNowPlayingInfoPropertyPlaybackRate,
    MPNowPlayingPlaybackState, MPRemoteCommand, MPRemoteCommandCenter, MPRemoteCommandEvent,
    MPRemoteCommandHandlerStatus,
};

use super::{MediaCommand, NowPlayingSnapshot};
use crate::player::PlayerStatus;

pub(super) struct MacMediaControls {
    targets: Vec<(Retained<MPRemoteCommand>, Retained<AnyObject>)>,
    cached_artwork: Option<(String, Retained<MPMediaItemArtwork>)>,
    cleared: bool,
}

impl MacMediaControls {
    pub(super) fn new(tx: UnboundedSender<MediaCommand>) -> Self {
        let mut targets = Vec::new();
        let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

        let register = |targets: &mut Vec<(Retained<MPRemoteCommand>, Retained<AnyObject>)>,
                        command: Retained<MPRemoteCommand>,
                        cmd: MediaCommand| {
            let tx = tx.clone();
            let block = RcBlock::new(move |_event: NonNull<MPRemoteCommandEvent>| {
                if tx.unbounded_send(cmd).is_ok() {
                    MPRemoteCommandHandlerStatus::Success
                } else {
                    MPRemoteCommandHandlerStatus::CommandFailed
                }
            });
            unsafe {
                command.setEnabled(true);
                let token = command.addTargetWithHandler(&block);
                targets.push((command, token));
            }
        };

        unsafe {
            register(&mut targets, center.playCommand(), MediaCommand::Play);
            register(&mut targets, center.pauseCommand(), MediaCommand::Pause);
            register(
                &mut targets,
                center.togglePlayPauseCommand(),
                MediaCommand::TogglePlayPause,
            );
            register(&mut targets, center.stopCommand(), MediaCommand::Stop);
            register(&mut targets, center.nextTrackCommand(), MediaCommand::Next);
            register(
                &mut targets,
                center.previousTrackCommand(),
                MediaCommand::Previous,
            );

            let seek_cmd = center.changePlaybackPositionCommand();
            let seek_tx = tx;
            let seek_block = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
                let Some(pos_event) = event
                    .as_ref()
                    .downcast_ref::<MPChangePlaybackPositionCommandEvent>()
                else {
                    return MPRemoteCommandHandlerStatus::CommandFailed;
                };
                let secs = pos_event.positionTime();
                if !secs.is_finite() {
                    return MPRemoteCommandHandlerStatus::CommandFailed;
                }
                let ms = (secs.max(0.0) * 1000.0).round() as u64;
                if seek_tx.unbounded_send(MediaCommand::Seek(ms)).is_ok() {
                    MPRemoteCommandHandlerStatus::Success
                } else {
                    MPRemoteCommandHandlerStatus::CommandFailed
                }
            });
            seek_cmd.setEnabled(false);
            let token = seek_cmd.addTargetWithHandler(&seek_block);
            targets.push((Retained::into_super(seek_cmd), token));
        }

        Self {
            targets,
            cached_artwork: None,
            cleared: false,
        }
    }

    pub(super) fn update(
        &mut self,
        snapshot: Option<&NowPlayingSnapshot>,
        artwork: Option<(&str, &[u8])>,
    ) {
        let center = unsafe { MPNowPlayingInfoCenter::defaultCenter() };
        let command_center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

        let Some(snap) = snapshot else {
            unsafe {
                center.setNowPlayingInfo(None);
                center.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
                command_center
                    .changePlaybackPositionCommand()
                    .setEnabled(false);
            }
            self.cached_artwork = None;
            return;
        };

        let dict: Retained<NSMutableDictionary<NSString, AnyObject>> = NSMutableDictionary::new();

        unsafe {
            let title = NSString::from_str(&snap.title);
            dict.insert(MPMediaItemPropertyTitle, title.as_ref());

            if !snap.artist.is_empty() {
                let artist = NSString::from_str(&snap.artist);
                dict.insert(MPMediaItemPropertyArtist, artist.as_ref());
            }

            if let Some(album) = snap.album.as_deref()
                && !album.is_empty()
            {
                let album = NSString::from_str(album);
                dict.insert(MPMediaItemPropertyAlbumTitle, album.as_ref());
            }

            if snap.duration_ms > 0 {
                let duration = NSNumber::new_f64(snap.duration_ms as f64 / 1000.0);
                dict.insert(MPMediaItemPropertyPlaybackDuration, duration.as_ref());
            }

            let elapsed = NSNumber::new_f64(snap.position_ms as f64 / 1000.0);
            dict.insert(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                elapsed.as_ref(),
            );

            let default_rate = NSNumber::new_f64(1.0);
            dict.insert(
                MPNowPlayingInfoPropertyDefaultPlaybackRate,
                default_rate.as_ref(),
            );

            let rate_val = if snap.status == PlayerStatus::Playing {
                f64::from(snap.playback_rate)
            } else {
                0.0
            };
            let rate = NSNumber::new_f64(rate_val);
            dict.insert(MPNowPlayingInfoPropertyPlaybackRate, rate.as_ref());

            let media_type = NSNumber::new_usize(MPNowPlayingInfoMediaType::Audio.0);
            dict.insert(MPNowPlayingInfoPropertyMediaType, media_type.as_ref());

            if let Some(mp_artwork) = self.artwork_for(&snap.cover_url, artwork) {
                dict.insert(MPMediaItemPropertyArtwork, mp_artwork.as_ref());
            }

            center.setNowPlayingInfo(Some(&dict));

            let playback_state = match snap.status {
                PlayerStatus::Playing | PlayerStatus::Loading => MPNowPlayingPlaybackState::Playing,
                PlayerStatus::Paused => MPNowPlayingPlaybackState::Paused,
                PlayerStatus::Idle | PlayerStatus::Error => MPNowPlayingPlaybackState::Stopped,
            };
            center.setPlaybackState(playback_state);

            command_center
                .changePlaybackPositionCommand()
                .setEnabled(snap.duration_ms > 0);
        }
    }

    fn artwork_for(
        &mut self,
        cover_url: &str,
        artwork: Option<(&str, &[u8])>,
    ) -> Option<Retained<MPMediaItemArtwork>> {
        if cover_url.is_empty() {
            self.cached_artwork = None;
            return None;
        }
        if let Some((cached_url, cached)) = &self.cached_artwork
            && cached_url == cover_url
        {
            return Some(cached.clone());
        }
        if let Some((url, bytes)) = artwork
            && url == cover_url
            && !bytes.is_empty()
            && let Some(built) = build_artwork(bytes)
        {
            self.cached_artwork = Some((url.to_owned(), built.clone()));
            return Some(built);
        }
        if self
            .cached_artwork
            .as_ref()
            .is_some_and(|(cached_url, _)| cached_url != cover_url)
        {
            self.cached_artwork = None;
        }
        None
    }

    pub(super) fn clear(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        unsafe {
            let center = MPNowPlayingInfoCenter::defaultCenter();
            center.setNowPlayingInfo(None);
            center.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
        }
        self.cached_artwork = None;
        for (command, token) in self.targets.drain(..) {
            unsafe {
                command.removeTarget(Some(&*token));
            }
        }
    }
}

impl Drop for MacMediaControls {
    fn drop(&mut self) {
        self.clear();
    }
}

fn build_artwork(bytes: &[u8]) -> Option<Retained<MPMediaItemArtwork>> {
    let data = NSData::with_bytes(bytes);
    let image = NSImage::initWithData(NSImage::alloc(), &data)?;
    let bounds: CGSize = image.size();
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return None;
    }
    let handler = RcBlock::new(move |_size: CGSize| {
        NonNull::new(Retained::autorelease_ptr(image.clone()))
            .expect("retained NSImage is non-null")
    });
    let artwork = unsafe {
        MPMediaItemArtwork::initWithBoundsSize_requestHandler(
            MPMediaItemArtwork::alloc(),
            bounds,
            &handler,
        )
    };
    Some(artwork)
}
