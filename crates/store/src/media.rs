//! Locally stored post media: the files the app serves and the bytes a
//! publisher uploads.

use std::path::{Path, PathBuf};

use social_bot_domain::config::Config;

use crate::{Paths, StoreError};

/// The URL prefix images are served under.
pub const PREFIX: &str = "/images/";
/// The URL prefix videos are served under.
pub const VIDEO_PREFIX: &str = "/videos/";
/// The longest a single publish can take (a video upload).
pub const UPLOAD_TIMEOUT_SECONDS: f64 = 300.0;
/// A remote image download timeout.
pub const DOWNLOAD_TIMEOUT_SECONDS: f64 = 60.0;
/// The user agent a remote cover download identifies itself with.
pub const USER_AGENT: &str = "social-bot/0.1 (+media store)";

/// A draft image could not be read or downloaded.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// No usable file for the URL.
    #[error("{0}")]
    Unavailable(String),
    /// A read or write on the local store failed.
    #[error("{path}: {source}")]
    Io {
        /// The file involved.
        path: PathBuf,
        /// The operating-system error.
        #[source]
        source: std::io::Error,
    },
}

/// Image bytes ready to upload.
#[derive(Debug, Clone)]
pub struct Media {
    /// The raw bytes.
    pub bytes: Vec<u8>,
    /// The upload filename.
    pub filename: String,
    /// The MIME type.
    pub content_type: String,
}

/// The local image folder (`<review.dir>/images`).
#[must_use]
pub fn images_dir(paths: &Paths, config: &Config) -> PathBuf {
    paths.review_dir(config).join("images")
}

/// The local video folder (`<review.dir>/videos`).
#[must_use]
pub fn videos_dir(paths: &Paths, config: &Config) -> PathBuf {
    paths.review_dir(config).join("videos")
}

/// True for a valid stored image name.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        && [".svg", ".jpg", ".jpeg", ".png", ".webp"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// True for a valid stored video name.
#[must_use]
pub fn valid_video_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        && [".mp4", ".webm", ".mov"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// The content type for an image file name.
#[must_use]
pub fn media_type(name: &str) -> &'static str {
    let Some(extension) = Path::new(name).extension().and_then(|ext| ext.to_str()) else {
        return "application/octet-stream";
    };
    if extension.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if extension.eq_ignore_ascii_case("png") {
        "image/png"
    } else if extension.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

/// The content type for a video file name.
#[must_use]
pub fn video_media_type(name: &str) -> &'static str {
    let Some(extension) = Path::new(name).extension().and_then(|ext| ext.to_str()) else {
        return "application/octet-stream";
    };
    if extension.eq_ignore_ascii_case("mp4") {
        "video/mp4"
    } else if extension.eq_ignore_ascii_case("webm") {
        "video/webm"
    } else if extension.eq_ignore_ascii_case("mov") {
        "video/quicktime"
    } else {
        "application/octet-stream"
    }
}

/// The extension for some image bytes (sniffed from magic bytes).
#[must_use]
pub fn ext_for(data: &[u8]) -> &'static str {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        ".jpg"
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        ".webp"
    } else {
        ".jpg"
    }
}

/// The extension for some video bytes.
#[must_use]
pub fn video_ext_for(data: &[u8]) -> &'static str {
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        if &data[8..12] == b"qt  " {
            ".mov"
        } else {
            ".mp4"
        }
    } else if data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        ".webm"
    } else {
        ".mp4"
    }
}

/// True for an image the app serves itself.
#[must_use]
pub fn is_local(url: &str) -> bool {
    url.starts_with(PREFIX)
}

/// True for a video the app serves itself.
#[must_use]
pub fn is_local_video(url: &str) -> bool {
    url.starts_with(VIDEO_PREFIX)
}

/// The file behind an `/images/<name>` URL.
#[must_use]
pub fn path_for(paths: &Paths, config: &Config, url: &str) -> Option<PathBuf> {
    let name = url.strip_prefix(PREFIX)?;
    valid_name(name).then(|| images_dir(paths, config).join(name))
}

/// The file behind a `/videos/<name>` URL.
#[must_use]
pub fn video_path_for(paths: &Paths, config: &Config, url: &str) -> Option<PathBuf> {
    let name = url.strip_prefix(VIDEO_PREFIX)?;
    valid_video_name(name).then(|| videos_dir(paths, config).join(name))
}

/// A stored media URL versioned by the file's mtime and size.
#[must_use]
pub fn served_url(paths: &Paths, config: &Config, url: &str) -> String {
    if url.is_empty() || url.contains('?') || url.contains('#') {
        return url.to_string();
    }
    let path = if let Some(path) = video_path_for(paths, config, url) {
        Some(path)
    } else {
        path_for(paths, config, url)
    };
    let Some(path) = path else {
        return url.to_string();
    };
    let Ok(stat) = std::fs::metadata(&path) else {
        return url.to_string();
    };
    let modified = stat
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    format!("{url}?v={modified}-{}", stat.len())
}

/// Store image bytes for a draft; return the served URL.
///
/// # Errors
/// Returns [`MediaError`] when the draft id is not a valid file name or the write fails.
pub fn save(
    paths: &Paths,
    config: &Config,
    draft_id: &str,
    data: &[u8],
) -> Result<String, MediaError> {
    let name = format!("{draft_id}{}", ext_for(data));
    if !valid_name(&name) {
        return Err(MediaError::Unavailable(format!(
            "cannot store an image for draft id {draft_id:?}"
        )));
    }
    let directory = images_dir(paths, config);
    std::fs::create_dir_all(&directory).map_err(|source| MediaError::Io {
        path: directory.clone(),
        source,
    })?;
    let path = directory.join(&name);
    std::fs::write(&path, data).map_err(|source| MediaError::Io { path, source })?;
    Ok(format!("{PREFIX}{name}"))
}

/// Load the bytes, filename and content type for a draft image URL.
///
/// A local `/images/<name>` is read from disk; a remote cover is downloaded
/// here, so the publisher never depends on Graph reaching a third party.
///
/// # Errors
/// Returns [`MediaError`] when the file cannot be read or the download fails.
pub async fn load(
    paths: &Paths,
    config: &Config,
    url: &str,
    timeout: std::time::Duration,
) -> Result<Media, MediaError> {
    if let Some(path) = path_for(paths, config, url) {
        let filename = url.strip_prefix(PREFIX).unwrap_or(url).to_string();
        let bytes = std::fs::read(&path).map_err(|source| {
            MediaError::Unavailable(format!("cannot read {filename}: {source}"))
        })?;
        return Ok(Media {
            bytes,
            content_type: media_type(&filename).to_string(),
            filename,
        });
    }
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .build()
        .map_err(|error| MediaError::Unavailable(format!("downloading {url} failed: {error}")))?;
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "image/*")
        .send()
        .await
        .map_err(|error| MediaError::Unavailable(format!("downloading {url} failed: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(MediaError::Unavailable(format!(
            "downloading {url} failed: HTTP {}",
            status.as_u16()
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|raw| raw.split(';').next().unwrap_or_default().trim().to_string())
        .unwrap_or_default();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| MediaError::Unavailable(format!("downloading {url} failed: {error}")))?
        .to_vec();
    if bytes.is_empty() {
        return Err(MediaError::Unavailable(format!(
            "downloading {url} returned nothing"
        )));
    }
    let filename = format!("image{}", ext_for_type(&content_type, &bytes));
    let content_type = if content_type.is_empty() {
        media_type("x.jpg").to_string()
    } else {
        content_type
    };
    Ok(Media {
        bytes,
        filename,
        content_type,
    })
}

/// The extension a downloaded image gets, preferring the served content type.
fn ext_for_type(content_type: &str, data: &[u8]) -> &'static str {
    match content_type {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        _ => ext_for(data),
    }
}

/// Load a locally stored video's bytes and filename.
///
/// Only a locally stored video is accepted: a clip is attached from a file the
/// operator rendered, never fetched from a source article, so there is no
/// remote case to download.
///
/// # Errors
/// Returns [`MediaError`] when the URL is not local or the file cannot be read.
pub fn load_video(
    paths: &Paths,
    config: &Config,
    url: &str,
) -> Result<(Vec<u8>, String), MediaError> {
    let Some(path) = video_path_for(paths, config, url) else {
        return Err(MediaError::Unavailable(format!(
            "not a locally stored video: {url:?}"
        )));
    };
    let filename = url.strip_prefix(VIDEO_PREFIX).unwrap_or(url).to_string();
    let bytes = std::fs::read(&path)
        .map_err(|source| MediaError::Unavailable(format!("cannot read {filename}: {source}")))?;
    Ok((bytes, filename))
}

/// Store video bytes for a draft; return the served URL.
///
/// # Errors
/// Returns [`MediaError`] when the draft id is not a valid file name or the write fails.
pub fn save_video(
    paths: &Paths,
    config: &Config,
    draft_id: &str,
    data: &[u8],
) -> Result<String, MediaError> {
    let name = format!("{draft_id}{}", video_ext_for(data));
    if !valid_video_name(&name) {
        return Err(MediaError::Unavailable(format!(
            "cannot store a video for draft id {draft_id:?}"
        )));
    }
    let directory = videos_dir(paths, config);
    std::fs::create_dir_all(&directory).map_err(|source| MediaError::Io {
        path: directory.clone(),
        source,
    })?;
    let path = directory.join(&name);
    std::fs::write(&path, data).map_err(|source| MediaError::Io { path, source })?;
    Ok(format!("{VIDEO_PREFIX}{name}"))
}

/// The path a served media URL maps to, for the HTTP file route.
#[must_use]
pub fn served_path(paths: &Paths, config: &Config, url: &str) -> Option<PathBuf> {
    video_path_for(paths, config, url).or_else(|| path_for(paths, config, url))
}

/// The store error for a media path (used by callers that only need a message).
#[must_use]
pub fn missing(path: &Path) -> StoreError {
    StoreError::Decode {
        path: path.to_path_buf(),
        message: "no such file".into(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::future::Future;
    use std::path::Path;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    /// The equivalent of the Python `_cfg(tmp_path)` helper: repo-relative
    /// review settings pointed at a temporary directory.
    fn config_at(dir: &Path) -> Config {
        let mut config = Config::default();
        config.review.dir = dir.to_string_lossy().into_owned();
        config
    }

    fn paths() -> Paths {
        // `review.dir` is absolute in these tests, so the root never matters.
        Paths::new(".")
    }

    /// Drive a future that must finish without waiting (the local read path).
    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the local media path must not wait"),
        }
    }

    #[test]
    fn accepts_flat_image_names() {
        assert!(valid_name("post-one.jpg"));
        assert!(valid_name("a_b-c.svg"));
        assert!(valid_name("x.WEBP"));
    }

    #[test]
    fn rejects_traversal_and_other_extensions() {
        assert!(!valid_name("../secret.jpg"));
        assert!(!valid_name("a/b.jpg"));
        assert!(!valid_name("x.txt"));
        assert!(!valid_name(".hidden.jpg"));
        assert!(!valid_name(""));
    }

    #[test]
    fn media_type_by_extension() {
        assert_eq!(media_type("a.jpg"), "image/jpeg");
        assert_eq!(media_type("a.svg"), "image/svg+xml");
        assert_eq!(media_type("a.unknown"), "application/octet-stream");
    }

    #[test]
    fn ext_for_sniffs_the_magic_bytes() {
        assert_eq!(ext_for(b"\xff\xd8\xffzz"), ".jpg");
        assert_eq!(ext_for(b"\x89PNG\r\n\x1a\n"), ".png");
        assert_eq!(ext_for(b"RIFF____WEBP"), ".webp");
    }

    #[test]
    fn save_writes_the_file_and_returns_the_served_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        let url = save(&paths(), &config, "post-one", b"\xff\xd8\xffjpeg").expect("save");
        assert_eq!(url, "/images/post-one.jpg");
        let stored =
            std::fs::read(images_dir(&paths(), &config).join("post-one.jpg")).expect("read");
        assert_eq!(stored, b"\xff\xd8\xffjpeg");
    }

    #[test]
    fn save_refuses_a_name_it_could_not_serve() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(save(&paths(), &config_at(dir.path()), "../escape", b"x").is_err());
    }

    #[test]
    fn load_reads_a_local_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        let url = save(&paths(), &config, "p", b"\xff\xd8\xffjpeg").expect("save");
        let media = ready(load(
            &paths(),
            &config,
            &url,
            Duration::from_secs_f64(DOWNLOAD_TIMEOUT_SECONDS),
        ))
        .expect("load");
        assert_eq!(media.bytes, b"\xff\xd8\xffjpeg");
        assert_eq!(media.filename, "p.jpg");
        assert_eq!(media.content_type, "image/jpeg");
    }

    #[test]
    fn load_reports_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = ready(load(
            &paths(),
            &config_at(dir.path()),
            "/images/nope.jpg",
            Duration::from_secs(1),
        ));
        assert!(loaded.is_err());
    }

    #[test]
    fn path_for_ignores_remote_urls_and_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        assert!(path_for(&paths(), &config, "https://cdn/x.jpg").is_none());
        assert!(path_for(&paths(), &config, "/images/../a.jpg").is_none());
        assert_eq!(
            path_for(&paths(), &config, "/images/a.jpg"),
            Some(images_dir(&paths(), &config).join("a.jpg"))
        );
    }

    #[test]
    fn accepts_flat_video_names() {
        assert!(valid_video_name("post-one.mp4"));
        assert!(valid_video_name("x.MOV"));
        assert!(valid_video_name("a_b-c.webm"));
    }

    #[test]
    fn rejects_traversal_and_other_video_extensions() {
        assert!(!valid_video_name("../secret.mp4"));
        assert!(!valid_video_name("a/b.mp4"));
        assert!(!valid_video_name("x.png"));
        assert!(!valid_video_name(".hidden.mp4"));
        assert!(!valid_video_name(""));
    }

    #[test]
    fn video_media_type_by_extension() {
        assert_eq!(video_media_type("a.mp4"), "video/mp4");
        assert_eq!(video_media_type("a.webm"), "video/webm");
        assert_eq!(video_media_type("a.MOV"), "video/quicktime");
        assert_eq!(video_media_type("a.unknown"), "application/octet-stream");
    }

    #[test]
    fn video_ext_for_sniffs_the_magic_bytes() {
        assert_eq!(video_ext_for(b"\x00\x00\x00\x18ftypisom____"), ".mp4");
        assert_eq!(video_ext_for(b"\x00\x00\x00\x14ftypqt  ____"), ".mov");
        assert_eq!(video_ext_for(b"\x1a\x45\xdf\xa3____"), ".webm");
        // Unknown bytes default to mp4: an attached clip is always video, and
        // the store still needs a servable extension.
        assert_eq!(video_ext_for(b"????"), ".mp4");
    }

    #[test]
    fn save_video_writes_the_file_and_returns_the_served_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        let url =
            save_video(&paths(), &config, "post-one", b"\x00\x00\x00\x18ftypisom").expect("save");
        assert_eq!(url, "/videos/post-one.mp4");
        let stored =
            std::fs::read(videos_dir(&paths(), &config).join("post-one.mp4")).expect("read");
        assert!(stored.starts_with(b"\x00\x00\x00\x18ftyp"));
    }

    #[test]
    fn videos_live_beside_images_not_inside_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        save_video(&paths(), &config, "p", b"\x1a\x45\xdf\xa3").expect("save");
        assert_ne!(videos_dir(&paths(), &config), images_dir(&paths(), &config));
        assert!(videos_dir(&paths(), &config).join("p.webm").is_file());
    }

    #[test]
    fn save_video_refuses_a_name_it_could_not_serve() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(save_video(&paths(), &config_at(dir.path()), "../escape", b"x").is_err());
    }

    #[test]
    fn load_reads_a_local_video() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        let url = save_video(&paths(), &config, "p", b"\x00\x00\x00\x18ftypisom").expect("save");
        let (bytes, filename) = load_video(&paths(), &config, &url).expect("load");
        assert!(bytes.starts_with(b"\x00\x00\x00\x18ftyp"));
        assert_eq!(filename, "p.mp4");
    }

    #[test]
    fn load_video_refuses_a_remote_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = load_video(
            &paths(),
            &config_at(dir.path()),
            "https://cdn.example/x.mp4",
        )
        .expect_err("a remote clip is refused");
        assert!(error.to_string().contains("locally stored"), "got {error}");
    }

    #[test]
    fn load_video_reports_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(load_video(&paths(), &config_at(dir.path()), "/videos/nope.mp4").is_err());
    }

    #[test]
    fn video_path_for_ignores_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        assert!(video_path_for(&paths(), &config, "/videos/../a.mp4").is_none());
        assert!(video_path_for(&paths(), &config, "/images/a.mp4").is_none());
        assert_eq!(
            video_path_for(&paths(), &config, "/videos/a.mp4"),
            Some(videos_dir(&paths(), &config).join("a.mp4"))
        );
    }

    #[test]
    fn served_url_versions_a_local_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        std::fs::create_dir_all(videos_dir(&paths(), &config)).expect("videos dir");
        let clip = videos_dir(&paths(), &config).join("draft-one.mp4");
        std::fs::write(&clip, vec![b'x'; 32]).expect("clip");
        let url = served_url(&paths(), &config, "/videos/draft-one.mp4");
        assert!(url.starts_with("/videos/draft-one.mp4?v="), "got {url}");
        assert!(url.ends_with("-32"), "got {url}");
    }

    #[test]
    fn served_url_leaves_remote_and_missing_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        std::fs::create_dir_all(images_dir(&paths(), &config)).expect("images dir");
        let remote = "https://example.com/cover.png";
        assert_eq!(served_url(&paths(), &config, remote), remote);
        // A stored URL whose file is gone (or never existed) is passed through.
        assert_eq!(
            served_url(&paths(), &config, "/images/nope.png"),
            "/images/nope.png"
        );
    }

    #[test]
    fn served_url_changes_when_the_bytes_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_at(dir.path());
        std::fs::create_dir_all(videos_dir(&paths(), &config)).expect("videos dir");
        let clip = videos_dir(&paths(), &config).join("draft-one.mp4");
        std::fs::write(&clip, vec![b'a'; 10]).expect("clip");
        let first = served_url(&paths(), &config, "/videos/draft-one.mp4");
        // Replacing a clip in place must change the version; the file keeps the
        // same size on purpose, so the mtime alone has to do the work.
        std::fs::write(&clip, vec![b'b'; 10]).expect("clip");
        let stamp = std::time::SystemTime::now() + Duration::from_secs(1);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&clip)
            .expect("open clip")
            .set_times(std::fs::FileTimes::new().set_modified(stamp))
            .expect("stamp mtime");
        let stamped = std::fs::metadata(&clip)
            .expect("metadata")
            .modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
            .as_nanos();
        let second = served_url(&paths(), &config, "/videos/draft-one.mp4");
        assert_eq!(second, format!("/videos/draft-one.mp4?v={stamped}-10"));
        assert_ne!(second, first);
    }
}
