use std::collections::BTreeMap;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use url::Url;

use crate::source::{guess_audio_mime, SourceProvider, StreamSpec, TrackRef};
use crate::CoreError;

/// Source provider for local filesystem paths, `file://` URIs, and `local:` track IDs.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalSource;

impl LocalSource {
    /// Creates a new [`LocalSource`].
    pub fn new() -> Self {
        Self
    }

    /// Synchronously resolves a local path, `file://` URI, or `local:<path>` into a [`StreamSpec`].
    pub fn resolve_local(&self, target: &str) -> Result<StreamSpec, CoreError> {
        let stripped = target.strip_prefix("local:").unwrap_or(target);
        let path = parse_local_target(stripped)?;

        match std::fs::metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(CoreError::InvalidTarget(format!(
                        "path is not a regular file: {}",
                        path.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(CoreError::NotFound(path.display().to_string()));
            }
            Err(err) => return Err(CoreError::Io(err)),
        }

        let abs_path = make_absolute(&path)?;
        let url = Url::from_file_path(&abs_path)
            .map_err(|()| {
                CoreError::InvalidTarget(format!(
                    "cannot convert path to file URL: {}",
                    abs_path.display()
                ))
            })?
            .to_string();

        let content_type = abs_path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(guess_audio_mime)
            .map(ToString::to_string);

        Ok(StreamSpec {
            source: self.name().to_string(),
            url,
            headers: BTreeMap::new(),
            server_auth: None,
            expiry: None,
            content_type,
            metadata: None,
            duration_ms: None,
        })
    }
}

#[async_trait]
impl SourceProvider for LocalSource {
    fn name(&self) -> &str {
        "local"
    }

    fn supports(&self, target: &str) -> bool {
        !target.is_empty()
            && (target.starts_with("local:")
                || target.starts_with("file://")
                || !target.contains("://"))
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<TrackRef>, CoreError> {
        Ok(Vec::new())
    }

    async fn resolve(&self, track_id: &str) -> Result<StreamSpec, CoreError> {
        self.resolve_local(track_id)
    }
}

fn make_absolute(path: &Path) -> Result<PathBuf, CoreError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Parses a local filesystem path or `file://` URI into a [`PathBuf`].
pub fn parse_local_target(target: &str) -> Result<PathBuf, CoreError> {
    if target.is_empty() {
        return Err(CoreError::InvalidTarget("empty target".to_string()));
    }

    if let Some(rest) = target.strip_prefix("file://") {
        let raw_path = if let Some(after_host) = rest.strip_prefix("localhost/") {
            format!("/{after_host}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            return Err(CoreError::InvalidTarget(format!(
                "non-local file URI: {target}"
            )));
        };

        let decoded = percent_decode(&raw_path)?;
        // file:///C:/... has a URI path separator before the native drive letter.
        #[cfg(windows)]
        let decoded = decoded.strip_prefix('/').unwrap_or(&decoded);
        let path = PathBuf::from(decoded);
        #[cfg(windows)]
        if !path.is_absolute()
            || !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        {
            return Err(CoreError::InvalidTarget(format!(
                "file URI must name an absolute path on a local Windows drive: {target}"
            )));
        }
        return Ok(path);
    }

    if target.contains("://") {
        return Err(CoreError::InvalidTarget(format!(
            "unsupported URI scheme: {target}"
        )));
    }

    Ok(PathBuf::from(target))
}

fn percent_decode(input: &str) -> Result<String, CoreError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(CoreError::InvalidTarget(format!(
                    "malformed percent-encoding in URI: {input}"
                )));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                CoreError::InvalidTarget(format!("malformed percent-encoding in URI: {input}"))
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                CoreError::InvalidTarget(format!("malformed percent-encoding in URI: {input}"))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8(out)
        .map_err(|_| CoreError::InvalidTarget(format!("non-UTF-8 path in URI: {input}")))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
