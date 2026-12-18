//! Streaming decoders for image subtitle streams and the pieces an OCR
//! subtitle generator builds on.
//!
//! Each decoder reads its stream through [`std::io::Read`] one display set at a
//! time and hands every shown subtitle to a callback as an [`Event`]: an 8-bit
//! grayscale [`Bitmap`] (dark text on a white background) with its start and
//! end time. The decoder keeps at most the one event whose end it does not know
//! yet, so memory stays bounded by one display set however long the stream is.
//!
//! * [`pgs`]: Blu-ray presentation graphics, the `.sup` stream.
//! * [`vobsub`]: DVD subpictures in the packet-record framing the Scryer host
//!   stages, with the `.idx` header text beside them.
//!
//! Every length, dimension and count read from the input is checked against
//! [`Limits`]. Truncated or inconsistent input yields an error or a skipped
//! display set, never a panic.

use std::fmt;
use std::io;

pub mod cues;
pub mod pgs;
mod reader;
pub mod srt;
pub mod vobsub;

/// Bounds on what one stream may make a decoder read, allocate or produce.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Most bytes read from one stream.
    pub max_input_bytes: u64,
    /// Largest object, area or frame dimension, in pixels.
    pub max_dimension: u16,
    /// Largest decoded or composited bitmap, in pixels.
    pub max_canvas_pixels: usize,
    /// Most objects one PGS epoch may hold.
    pub max_objects_per_epoch: usize,
    /// Most run-length bytes one PGS object may hold.
    pub max_object_bytes: usize,
    /// Most run-length bytes all objects of one PGS epoch may hold together.
    pub max_epoch_bytes: usize,
    /// Most events one stream may produce.
    pub max_events: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_bytes: 512 * 1024 * 1024,
            max_dimension: 8192,
            max_canvas_pixels: 16 * 1024 * 1024,
            max_objects_per_epoch: 64,
            max_object_bytes: 8 * 1024 * 1024,
            max_epoch_bytes: 32 * 1024 * 1024,
            max_events: 200_000,
        }
    }
}

/// Why a stream could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Reading the stream failed.
    Io(io::ErrorKind),
    /// The stream is longer than [`Limits::max_input_bytes`].
    InputTooLarge { max: u64 },
    /// A PGS segment does not start with the `PG` magic.
    BadMagic { offset: u64 },
    /// A VobSub record is malformed.
    BadRecord { offset: u64 },
    /// The VobSub header has no usable palette or frame size.
    BadHeader(&'static str),
    /// The stream produced more than [`Limits::max_events`] events.
    TooManyEvents { max: usize },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "reading the subtitle stream failed: {kind}"),
            Self::InputTooLarge { max } => write!(f, "the subtitle stream is over {max} bytes"),
            Self::BadMagic { offset } => write!(f, "no PGS segment magic at byte {offset}"),
            Self::BadRecord { offset } => write!(f, "malformed subpicture record at byte {offset}"),
            Self::BadHeader(what) => write!(f, "the VobSub header has no usable {what}"),
            Self::TooManyEvents { max } => {
                write!(f, "the subtitle stream has more than {max} subtitles")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// A decode failure or an error the event callback returned.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamError<E> {
    Decode(DecodeError),
    Sink(E),
}

impl<E> From<DecodeError> for StreamError<E> {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

/// A grayscale bitmap: `0` is ink, `255` is background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Bitmap {
    /// Number of pixels darker than mid-gray, a cheap "how much text" measure.
    pub fn ink(&self) -> usize {
        self.pixels.iter().filter(|&&p| p < 128).count()
    }

    /// A copy with `pad` background pixels on every side.
    pub fn padded(&self, pad: usize) -> Bitmap {
        let width = self.width + 2 * pad;
        let height = self.height + 2 * pad;
        let mut pixels = vec![255u8; width * height];
        for row in 0..self.height {
            let src = &self.pixels[row * self.width..(row + 1) * self.width];
            let start = (row + pad) * width + pad;
            pixels[start..start + self.width].copy_from_slice(src);
        }
        Bitmap {
            width,
            height,
            pixels,
        }
    }
}

/// One shown subtitle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub start_ms: u64,
    /// `None` when the stream ends without clearing the screen.
    pub end_ms: Option<u64>,
    /// Position of the bitmap's top-left corner in the video frame.
    pub x: u16,
    pub y: u16,
    /// Shown even when the player hides ordinary subtitles.
    pub forced: bool,
    pub bitmap: Bitmap,
}

/// What a decoder saw, for logs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub bytes: u64,
    pub display_sets: usize,
    pub events: usize,
    pub skipped_display_sets: usize,
    pub merged_display_sets: usize,
    pub malformed: usize,
}

/// Holds the one event whose end time is not known yet and enforces the event
/// count bound. Shared by both decoders.
struct Pending<'l> {
    limits: &'l Limits,
    shown: Option<Event>,
    emitted: usize,
}

impl<'l> Pending<'l> {
    fn new(limits: &'l Limits) -> Self {
        Self {
            limits,
            shown: None,
            emitted: 0,
        }
    }

    /// End the shown event at `at_ms` and pass it on.
    fn close<E>(
        &mut self,
        at_ms: u64,
        sink: &mut impl FnMut(Event) -> Result<(), E>,
    ) -> Result<(), StreamError<E>> {
        if let Some(mut event) = self.shown.take() {
            let end = event.end_ms.unwrap_or(at_ms).min(at_ms);
            event.end_ms = Some(end.max(event.start_ms));
            sink(event).map_err(StreamError::Sink)?;
        }
        Ok(())
    }

    fn show(&mut self, event: Event) -> Result<(), DecodeError> {
        if self.emitted >= self.limits.max_events {
            return Err(DecodeError::TooManyEvents {
                max: self.limits.max_events,
            });
        }
        self.emitted += 1;
        self.shown = Some(event);
        Ok(())
    }

    /// Pass on the last event, with whatever end it has.
    fn finish<E>(
        &mut self,
        sink: &mut impl FnMut(Event) -> Result<(), E>,
    ) -> Result<(), StreamError<E>> {
        if let Some(event) = self.shown.take() {
            sink(event).map_err(StreamError::Sink)?;
        }
        Ok(())
    }
}
