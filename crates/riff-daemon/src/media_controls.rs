use std::sync::Arc;
use std::time::Duration;

use riff_core::audio::{NowPlaying, PlaybackState};
use riff_daemon::api::{handle_request, Request};
use riff_daemon::DaemonState;
use souvlaki::{
    MediaControlEvent as Event, MediaControls, MediaMetadata, MediaPlayback, MediaPosition,
    PlatformConfig, SeekDirection,
};
use tokio::sync::{mpsc, watch};

pub(crate) async fn run(
    state: Arc<DaemonState>,
    shutdown: watch::Sender<bool>,
) -> Result<(), souvlaki::Error> {
    let mut subscription = shutdown.subscribe();
    let mut controls = MediaControls::new(PlatformConfig {
        dbus_name: "riff",
        display_name: "Riff",
        hwnd: None,
    })?;
    let (send, mut events) = mpsc::channel(32);
    controls.attach(move |event| {
        let _ = send.try_send(event);
    })?;

    let mut previous: Option<NowPlaying> = None;
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !*subscription.borrow() {
        tokio::select! {
            changed = subscription.changed() => {
                if changed.is_err() { break; }
            }
            event = events.recv() => match event {
                Some(Event::Quit) => { let _ = shutdown.send(true); }
                Some(event) => {
                    if let Some(request) = request(event, &state.player.now_playing()) {
                        handle_request(&state, request).await;
                    }
                }
                None => break,
            },
            _ = poll.tick() => {
                let snapshot = state.player.now_playing();
                if previous.as_ref().is_none_or(|before| metadata(before) != metadata(&snapshot)) {
                    controls.set_metadata(metadata(&snapshot))?;
                }
                if previous.as_ref().is_none_or(|before| playback(before) != playback(&snapshot)) {
                    controls.set_playback(playback(&snapshot))?;
                }
                previous = Some(snapshot);
            }
        }
    }
    controls.detach()
}

fn request(event: Event, snapshot: &NowPlaying) -> Option<Request> {
    let play = if snapshot.state == PlaybackState::Stopped {
        "next"
    } else {
        "play"
    };
    let mut request = Request::default();
    let command = match event {
        Event::Play => play,
        Event::Pause => "pause",
        Event::Toggle if snapshot.state == PlaybackState::Playing => "pause",
        Event::Toggle => play,
        Event::Stop => "stop",
        Event::Next => "next",
        Event::OpenUri(uri) => {
            request.uri = Some(uri);
            "play"
        }
        Event::Previous => {
            request.position_ms = Some(0);
            "seek"
        }
        Event::Seek(direction) => {
            request.position_ms = Some(relative_position(snapshot.position_ms, direction, 5_000));
            "seek"
        }
        Event::SeekBy(direction, elapsed) => {
            let millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            request.position_ms = Some(relative_position(snapshot.position_ms, direction, millis));
            "seek"
        }
        Event::SetPosition(MediaPosition(elapsed)) => {
            request.position_ms = u64::try_from(elapsed.as_millis()).ok();
            "seek"
        }
        _ => return None,
    };
    request.cmd = command.into();
    Some(request)
}

fn relative_position(position: u64, direction: SeekDirection, delta: u64) -> u64 {
    match direction {
        SeekDirection::Forward => position.saturating_add(delta),
        SeekDirection::Backward => position.saturating_sub(delta),
    }
}

fn metadata(snapshot: &NowPlaying) -> MediaMetadata<'_> {
    MediaMetadata {
        title: snapshot
            .stream_title
            .as_deref()
            .or(snapshot.title.as_deref()),
        artist: snapshot.artist.as_deref(),
        album: snapshot.album.as_deref(),
        duration: snapshot
            .duration_ms
            .map(|duration| Duration::from_millis(duration.min(i64::MAX as u64 / 1_000))),
        ..Default::default()
    }
}

fn playback(snapshot: &NowPlaying) -> MediaPlayback {
    let progress = Some(MediaPosition(Duration::from_millis(
        snapshot.position_ms.min(i64::MAX as u64 / 1_000),
    )));
    match snapshot.state {
        PlaybackState::Stopped => MediaPlayback::Stopped,
        PlaybackState::Paused => MediaPlayback::Paused { progress },
        PlaybackState::Playing => MediaPlayback::Playing { progress },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_commands_use_the_same_transport_requests() {
        let mut snapshot =
            riff_core::audio::Player::new(Arc::new(riff_core::audio::NullSink::new()))
                .now_playing();
        assert_eq!(request(Event::Play, &snapshot).unwrap().cmd, "next");
        snapshot.state = PlaybackState::Playing;
        snapshot.position_ms = 200;
        assert_eq!(request(Event::Toggle, &snapshot).unwrap().cmd, "pause");
        assert_eq!(request(Event::Next, &snapshot).unwrap().cmd, "next");
        let seek = request(
            Event::SeekBy(SeekDirection::Backward, Duration::from_secs(1)),
            &snapshot,
        )
        .unwrap();
        assert_eq!(seek.position_ms, Some(0));
        assert_eq!(
            playback(&snapshot),
            MediaPlayback::Playing {
                progress: Some(MediaPosition(Duration::from_millis(200)))
            }
        );
    }
}
