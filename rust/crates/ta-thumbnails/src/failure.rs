//! Why a thumbnail was not made, and the line 9.16.0 logs for it.
use std::io;

/// A reason never holds the path of the file: a media path names its chat.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The image file is larger than the byte limit.
    Bytes(u64),
    /// The image declares more pixels than the decode limit.
    Pixels(u64),
    /// 9.16.0 logs no warning here: ffmpeg is not installed, or it found no
    /// frame. Without ffmpeg a warning would come once for every video.
    Quiet,
    Other(String),
}

impl Failure {
    /// The viewer's line for an image (9.x web/thumbnails.py:276-296).
    pub fn log_image(&self) {
        match self {
            Self::Bytes(n) => ta_say::say!(
                Warn,
                "web.thumbnails",
                "Source too large for thumbnail ({n} bytes)"
            ),
            Self::Pixels(n) => ta_say::say!(
                Warn,
                "web.thumbnails",
                "Source too large for thumbnail ({n} pixels)"
            ),
            Self::Quiet => {}
            Self::Other(reason) => ta_say::say!(
                Warn,
                "web.thumbnails",
                "Thumbnail generation failed: {reason}"
            ),
        }
    }

    /// The line for a video, in the viewer, an export, the backup and the
    /// listener (9.x web/thumbnails.py:226).
    pub fn log_video(&self) {
        let reason = match self {
            Self::Quiet => return,
            Self::Bytes(_) | Self::Pixels(_) => "the frame is too large",
            Self::Other(reason) => reason,
        };
        ta_say::say!(
            Warn,
            "web.thumbnails",
            "Video thumbnail generation failed: {reason}"
        );
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Other(format!("I/O error ({:?})", error.kind()))
    }
}

impl From<image::ImageError> for Failure {
    fn from(error: image::ImageError) -> Self {
        use image::ImageError::*;
        match error {
            IoError(error) => error.into(),
            Unsupported(_) => Self::Other("the image format is not supported".into()),
            Limits(_) => Self::Other("the image needs too much memory".into()),
            _ => Self::Other("the image data is damaged".into()),
        }
    }
}
