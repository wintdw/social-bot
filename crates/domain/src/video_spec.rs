//! Reels limits: the pure part of the video check.
//!
//! `ffprobe` itself runs on the host in `social-bot-pipeline`; this module turns
//! its numbers into the reasons a clip will not publish as a Reel.

/// Meta's Reels limits (video-api/guides/reels-publishing).
pub const REEL_MIN_SECONDS: f64 = 3.0;
/// Maximum Reel duration.
pub const REEL_MAX_SECONDS: f64 = 90.0;
/// 23.976 is the real-world "24".
pub const REEL_MIN_FPS: f64 = 23.9;
/// Maximum frame rate.
pub const REEL_MAX_FPS: f64 = 60.0;
/// Minimum short-side pixels.
pub const REEL_MIN_SHORT_SIDE: u32 = 540;
/// Narrowest accepted aspect ratio (9:16).
pub const REEL_MIN_ASPECT: f64 = 9.0 / 16.0;
/// Widest accepted aspect ratio (16:9).
pub const REEL_MAX_ASPECT: f64 = 16.0 / 9.0;
/// Accepted codecs.
pub const REEL_CODECS: [&str; 4] = ["h264", "hevc", "vp9", "av1"];

/// A video stream's own numbers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoSpec {
    /// Stream width in pixels.
    pub width: u32,
    /// Stream height in pixels.
    pub height: u32,
    /// Duration in seconds.
    pub duration: f64,
    /// Average frame rate.
    pub fps: f64,
    /// Codec name.
    pub codec: String,
}

impl VideoSpec {
    /// A spec with the given numbers.
    #[must_use]
    pub fn new(width: u32, height: u32, duration: f64, fps: f64, codec: &str) -> Self {
        Self {
            width,
            height,
            duration,
            fps,
            codec: codec.to_string(),
        }
    }
}

/// Human-readable reasons this clip will not publish as a Reel; empty = ok.
#[must_use]
pub fn problems(spec: &VideoSpec) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();

    let duration = spec.duration;
    if duration < REEL_MIN_SECONDS || duration > REEL_MAX_SECONDS {
        found.push(format!("duration {duration:.1}s is outside 3–90s"));
    }

    let fps = spec.fps;
    if fps != 0.0 && (fps < REEL_MIN_FPS || fps > REEL_MAX_FPS) {
        found.push(format!("frame rate {fps:.2}fps is outside 24–60fps"));
    }

    if spec.width != 0 && spec.height != 0 {
        if spec.width.min(spec.height) < REEL_MIN_SHORT_SIDE {
            found.push(format!(
                "{}x{} is below the 540px minimum on the short side",
                spec.width, spec.height
            ));
        }
        let aspect = f64::from(spec.width) / f64::from(spec.height);
        if aspect < REEL_MIN_ASPECT || aspect > REEL_MAX_ASPECT {
            found.push(format!(
                "{}x{} is outside the 9:16–16:9 range",
                spec.width, spec.height
            ));
        }
    }

    if !spec.codec.is_empty() && !REEL_CODECS.contains(&spec.codec.as_str()) {
        found.push(format!(
            "codec {} is not one of h264/hevc/vp9/av1",
            python_repr(&spec.codec)
        ));
    }

    found
}

/// One operator line, e.g. `1080x1920, 6.0s, 30.00fps, h264`.
#[must_use]
pub fn summary(spec: &VideoSpec) -> String {
    let codec = if spec.codec.is_empty() {
        "?"
    } else {
        spec.codec.as_str()
    };
    format!(
        "{}x{}, {:.1}s, {:.2}fps, {codec}",
        spec.width, spec.height, spec.duration, spec.fps
    )
}

/// A single-quoted Python-style string, for the codec name in the message.
fn python_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> VideoSpec {
        VideoSpec::new(1080, 1920, 6.0, 30.0, "h264")
    }

    #[test]
    fn a_vertical_six_second_clip_is_clean() {
        assert_eq!(problems(&spec()), Vec::<String>::new());
    }

    #[test]
    fn a_landscape_clip_is_allowed() {
        let spec = VideoSpec {
            width: 1920,
            height: 1080,
            ..spec()
        };
        assert_eq!(problems(&spec), Vec::<String>::new());
    }

    #[test]
    fn short_duration_is_rejected() {
        let spec = VideoSpec {
            duration: 1.5,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("3–90s"));
    }

    #[test]
    fn long_duration_is_rejected() {
        let spec = VideoSpec {
            duration: 120.0,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("3–90s"));
    }

    #[test]
    fn low_frame_rate_is_rejected() {
        let spec = VideoSpec {
            fps: 15.0,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("24–60fps"));
    }

    #[test]
    fn high_frame_rate_is_rejected() {
        let spec = VideoSpec {
            fps: 120.0,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("24–60fps"));
    }

    #[test]
    fn ntsc_24_is_accepted() {
        let spec = VideoSpec {
            fps: 24000.0 / 1001.0,
            ..spec()
        };
        assert_eq!(problems(&spec), Vec::<String>::new());
    }

    #[test]
    fn small_short_side_is_rejected() {
        let spec = VideoSpec {
            width: 480,
            height: 854,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("540"));
    }

    #[test]
    fn extreme_aspect_is_rejected() {
        let spec = VideoSpec {
            width: 1080,
            height: 3000,
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("9:16"));
    }

    #[test]
    fn unknown_codec_is_rejected() {
        let spec = VideoSpec {
            codec: "prores".to_string(),
            ..spec()
        };
        assert!(problems(&spec).join(" ").contains("codec"));
    }

    #[test]
    fn summary_is_one_readable_line() {
        assert_eq!(summary(&spec()), "1080x1920, 6.0s, 30.00fps, h264");
    }
}
