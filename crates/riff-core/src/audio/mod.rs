pub mod decoder;
#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
mod hls_source;
pub mod http_source;
mod listenbrainz;
mod lyrics;
pub mod player;
pub mod sink;

pub use decoder::{SymphoniaDecoder, TrackMetadata};
pub use http_source::{Cancel, HttpMediaSource, HttpSourceConfig};
pub use listenbrainz::{HistoryListen, ListenBrainz, ListenEvent, ListenMetadata};
pub use lyrics::{Lyrics, LyricsClient};
pub use player::{Clock, NowPlaying, PlaybackState, Player, SystemClock};
pub use sink::{Backlog, NullSink, Sink};

#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
pub(crate) const HLS_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

#[cfg(feature = "device")]
pub use sink::DeviceSink;
