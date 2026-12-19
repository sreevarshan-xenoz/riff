use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

#[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
use crate::audio::http_source::Cancel;
use crate::audio::http_source::{HttpMediaSource, HttpSourceConfig};
use crate::source::local::parse_local_target;
use crate::source::StreamSpec;
use crate::CoreError;

/// Track metadata extracted from container/stream tags or filename fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// A decoded chunk of interleaved `f32` PCM samples.
#[derive(Debug, Clone)]
pub struct DecodedChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Audio decoder backed by `symphonia`.
pub struct SymphoniaDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    channels: u16,
    time_base: TimeBase,
    duration_ms: Option<u64>,
    metadata: TrackMetadata,
    seekable: bool,
    seek_mode: SeekMode,
    live_title: Option<super::http_source::LiveTitle>,
}

impl SymphoniaDecoder {
    /// Opens an audio file, probes its format/metadata, and initializes a decoder for the first audio track.
    pub fn open(path: &Path) -> Result<Self, CoreError> {
        let file = File::open(path).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                CoreError::NotFound(path.display().to_string())
            } else {
                CoreError::Io(err)
            }
        })?;

        let seekable = file.is_seekable();
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let fallback_title = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToString::to_string);

        Self::from_media_source(
            Box::new(file),
            hint,
            seekable,
            TrackMetadata {
                title: fallback_title,
                artist: None,
                album: None,
            },
            None,
        )
    }

    /// Opens a resolved [`StreamSpec`] (either `file://` or `http(s)://`) with `symphonia`.
    pub fn open_spec(
        spec: &StreamSpec,
        http_config: HttpSourceConfig,
        fallback_meta: Option<TrackMetadata>,
        fallback_duration_ms: Option<u64>,
    ) -> Result<Self, CoreError> {
        let mut merged_fallback = fallback_meta.unwrap_or_default();
        if let Some(ref spec_meta) = spec.metadata {
            if merged_fallback.title.is_none() {
                merged_fallback.title = spec_meta.title.clone();
            }
            if merged_fallback.artist.is_none() {
                merged_fallback.artist = spec_meta.artist.clone();
            }
            if merged_fallback.album.is_none() {
                merged_fallback.album = spec_meta.album.clone();
            }
        }
        let duration_fallback = fallback_duration_ms.or(spec.duration_ms);

        if spec.url.starts_with("file://") {
            let path = parse_local_target(&spec.url)?;
            let mut decoder = Self::open(&path)?;
            apply_fallback_metadata(&mut decoder.metadata, &merged_fallback);
            if decoder.duration_ms.is_none() {
                decoder.duration_ms = duration_fallback;
            }
            return Ok(decoder);
        }

        #[cfg(any(feature = "source-ytdlp", feature = "source-radio"))]
        if spec.content_type.as_deref() == Some(super::HLS_CONTENT_TYPE) {
            let deadline = std::time::Instant::now() + http_config.open_timeout;
            let cancel = http_config.open_cancel.clone();
            let stop = Cancel::new(move || {
                std::time::Instant::now() >= deadline
                    || cancel.as_ref().is_some_and(Cancel::is_cancelled)
            });
            let hls_source = super::hls_source::HlsMediaSource::open(
                spec,
                http_config.read_timeout,
                &http_config.allow_addrs,
                &stop,
            )?;
            let limit = hls_source.limit_handle();
            let mut hint = Hint::new();
            hint.with_extension("flac");
            let decoded = Self::from_media_source(
                Box::new(hls_source),
                hint,
                false,
                merged_fallback,
                duration_fallback,
            );
            *limit.lock().unwrap_or_else(|err| err.into_inner()) = None;
            return decoded;
        }

        let http_source = if let Some(auth) = &spec.server_auth {
            let mut url = url::Url::parse(&spec.url).map_err(|_| {
                CoreError::InvalidTarget("invalid authenticated stream URL".to_string())
            })?;
            auth.apply(&mut url)?;
            HttpMediaSource::open_authenticated(
                url.as_str(),
                &spec.headers,
                auth.authorization(),
                http_config,
            )?
        } else {
            HttpMediaSource::open(&spec.url, &spec.headers, http_config)?
        };
        let seekable = http_source.is_seekable();
        // An accurate seek in an mp3 reads every frame up to the target, which over a network
        // means a request per chunk for the whole distance. With the length known, jump instead.
        let known_length = http_source.byte_len().is_some();

        let mut hint = Hint::new();
        if let Some(ref ct) = spec.content_type {
            hint.mime_type(ct);
        }
        if let Ok(parsed) = url::Url::parse(&spec.url) {
            if let Some(ext) = Path::new(parsed.path())
                .extension()
                .and_then(|e| e.to_str())
            {
                hint.with_extension(ext);
            }
        }

        let live_title =
            (spec.source == crate::source::RADIO_SOURCE).then(|| http_source.live_title());
        let opened = http_source.open_finished();
        let probed = Self::from_media_source(
            Box::new(http_source),
            hint,
            seekable,
            merged_fallback,
            duration_fallback,
        );
        opened.lift();
        let mut decoder = probed?;
        if known_length {
            decoder.seek_mode = SeekMode::Coarse;
        }
        if let Some(title) = live_title {
            decoder.live_title = Some(title);
            if let Some(metadata) = &spec.metadata {
                decoder.metadata.title.clone_from(&metadata.title);
            }
        }
        Ok(decoder)
    }

    fn from_media_source(
        source: Box<dyn MediaSource>,
        hint: Hint,
        seekable: bool,
        fallback_meta: TrackMetadata,
        fallback_duration_ms: Option<u64>,
    ) -> Result<Self, CoreError> {
        let mss = MediaSourceStream::new(source, Default::default());

        let mut probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .map_err(|err| CoreError::Decode(err.to_string()))?;

        let track = probed
            .format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| CoreError::Decode("no supported audio track found".to_string()))?;

        // Symphonia 0.5 reads the Ogg container of an Opus file but cannot decode it.
        if track.codec_params.codec == CODEC_TYPE_OPUS {
            return Err(CoreError::Decode("this build can't play Opus".to_string()));
        }

        let track_id = track.id;
        let sample_rate = track
            .codec_params
            .sample_rate
            .ok_or_else(|| CoreError::Decode("missing sample rate in stream".to_string()))?;
        let channels = track
            .codec_params
            .channels
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let time_base = track
            .codec_params
            .time_base
            .unwrap_or_else(|| TimeBase::new(1, sample_rate));
        let duration_ms = track
            .codec_params
            .n_frames
            .map(|frames| ((frames as u128 * 1000) / sample_rate.max(1) as u128) as u64)
            .or(fallback_duration_ms);

        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|err| CoreError::Decode(err.to_string()))?;

        let mut metadata = TrackMetadata::default();
        if let Some(rev) = probed.format.metadata().current() {
            apply_metadata_revision(&mut metadata, rev);
        }
        if let Some(meta_log) = probed.metadata.get() {
            if let Some(rev) = meta_log.current() {
                apply_metadata_revision(&mut metadata, rev);
            }
        }
        apply_fallback_metadata(&mut metadata, &fallback_meta);

        Ok(Self {
            format: probed.format,
            decoder,
            track_id,
            sample_rate,
            channels,
            time_base,
            duration_ms,
            metadata,
            seekable,
            seek_mode: SeekMode::Accurate,
            live_title: None,
        })
    }

    pub(super) fn live_title(&self) -> Option<super::http_source::LiveTitle> {
        self.live_title.clone()
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }

    pub fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }

    pub fn is_seekable(&self) -> bool {
        self.seekable
    }

    /// Seeks the stream to `position_ms` and returns the actual seeked position in milliseconds.
    pub fn seek_ms(&mut self, position_ms: u64) -> Result<u64, CoreError> {
        if !self.seekable {
            return Err(CoreError::Unseekable(
                "stream does not support seeking".to_string(),
            ));
        }

        let target_ms = match self.duration_ms {
            Some(dur) if position_ms > dur => dur,
            _ => position_ms,
        };
        let time = Time::from(Duration::from_millis(target_ms));

        let seeked = self
            .format
            .seek(
                self.seek_mode,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|err| match err {
                SymphoniaError::SeekError(
                    SeekErrorKind::Unseekable | SeekErrorKind::ForwardOnly,
                ) => CoreError::Unseekable("stream does not support seeking".to_string()),
                other => CoreError::Decode(format!("seek failed: {other}")),
            })?;

        self.decoder.reset();
        let actual_time = self.time_base.calc_time(seeked.actual_ts);
        let actual_ms = actual_time.seconds * 1000 + (actual_time.frac * 1000.0).round() as u64;
        Ok(actual_ms)
    }

    /// Decodes the next audio packet into interleaved `f32` samples, or `Ok(None)` at EOF.
    pub fn next_chunk(&mut self) -> Result<Option<DecodedChunk>, CoreError> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(CoreError::Decode(err.to_string())),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    let mut sample_buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
                    sample_buf.copy_interleaved_ref(decoded);
                    return Ok(Some(DecodedChunk {
                        samples: sample_buf.samples().to_vec(),
                        sample_rate: spec.rate,
                        channels: spec.channels.count() as u16,
                    }));
                }
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                }
                Err(err) => return Err(CoreError::Decode(err.to_string())),
            }
        }
    }
}

fn apply_fallback_metadata(target: &mut TrackMetadata, fallback: &TrackMetadata) {
    if target.title.as_deref().is_none_or(str::is_empty) {
        target.title = fallback.title.clone();
    }
    if target.artist.as_deref().is_none_or(str::is_empty) {
        target.artist = fallback.artist.clone();
    }
    if target.album.as_deref().is_none_or(str::is_empty) {
        target.album = fallback.album.clone();
    }
}

fn apply_metadata_revision(target: &mut TrackMetadata, rev: &MetadataRevision) {
    for tag in rev.tags() {
        let value = tag.value.to_string();
        let trimmed = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        if trimmed.is_empty() {
            continue;
        }
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) if target.title.is_none() => {
                target.title = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Artist) if target.artist.is_none() => {
                target.artist = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Album) if target.album.is_none() => {
                target.album = Some(trimmed.to_string());
            }
            _ => {}
        }
    }
}
