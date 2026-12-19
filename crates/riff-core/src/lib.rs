use thiserror::Error;

pub mod audio;
#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
mod external;
mod netrule;
pub mod source;
pub mod text;

/// Errors returned by `riff-core` playback and source operations.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Target audio file could not be found on disk.
    #[error("audio file not found: {0}")]
    NotFound(String),

    /// Target URI or path is malformed or uses an unsupported source scheme.
    #[error("invalid or unsupported source target: {0}")]
    InvalidTarget(String),

    /// Source provider is disabled at runtime (e.g. missing client id or config toggle).
    #[error("source '{provider}' is disabled: {reason}")]
    SourceDisabled { provider: String, reason: String },

    /// A configured server rejected authentication or denied access to the requested media.
    #[error("source '{provider}' denied access; check its credentials and permissions")]
    SourceAuth { provider: String },

    /// Requested source provider does not exist or is not compiled in.
    #[error("unknown source: {0}")]
    UnknownSource(String),

    /// HTTP/network request failed or upstream returned an error response.
    #[error("network error: {0}")]
    Network(String),

    /// Stream does not support seeking (e.g. HTTP server without Range support).
    #[error("stream is not seekable: {0}")]
    Unseekable(String),

    /// Resume was requested while no track is loaded.
    #[error("no track loaded to resume")]
    NoTrack,

    /// Symphonia failed to probe or decode the audio stream.
    #[error("failed to decode audio: {0}")]
    Decode(String),

    /// Audio output sink failed to initialize or accept samples.
    #[error("audio sink error: {0}")]
    Sink(String),

    /// Underlying filesystem or OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
