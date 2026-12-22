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

/// Why one picture was left out. The stream goes on without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PictureRefusal {
    /// The packet sets no display area or no image data, or the area is upside
    /// down or outside [`Limits::max_dimension`].
    NoArea,
    /// The palette the picture selects was never sent.
    NoPalette,
    /// An object the picture shows was never sent or is not complete.
    NoObject,
    /// Every object is cropped to nothing.
    NothingPlaced,
    /// The run-length data ends inside a code.
    BrokenRuns,
    /// The run-length data holds no row of the `stated` ones.
    NoRows { stated: usize },
    /// More pixels than [`Limits::max_canvas_pixels`].
    TooLarge { pixels: usize, max: usize },
}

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

/// Refuse a bitmap of more pixels than the limit.
pub(crate) fn check_pixels(
    width: usize,
    height: usize,
    limits: &Limits,
) -> Result<(), PictureRefusal> {
    let pixels = width.saturating_mul(height);
    let max = limits.max_canvas_pixels;
    if pixels > max {
        return Err(PictureRefusal::TooLarge { pixels, max });
    }
    Ok(())
}

/// Alpha from which a pixel counts as shown when the text colour is chosen.
const SHOWN_ALPHA: u8 = 128;

/// Luma difference under which the shown pixels of a picture are one colour.
const ONE_COLOUR_SPAN: u8 = 48;

/// The ink plane of one picture, with the text colour chosen for it.
///
/// `standard` is the usual reading: bright pixels are ink, dark ones and the
/// transparent background are white. It is kept whenever the lighter colour
/// is the text. A picture whose text is the darker colour (dark letters, alone
/// or inside a light outline) is read the other way round, and one whose
/// shown pixels are all one dark colour is ink wherever it is shown.
///
/// Of two colours, the outline is the one that borders the transparent
/// background far more often for its size; the other is the text.
pub(crate) fn choose_ink(
    width: usize,
    height: usize,
    luma: &[u8],
    alpha: &[u8],
    standard: Vec<u8>,
) -> Vec<u8> {
    let shown = |i: usize| alpha[i] >= SHOWN_ALPHA;
    let mut lo = u8::MAX;
    let mut hi = u8::MIN;
    for i in (0..width * height).filter(|&i| shown(i)) {
        lo = lo.min(luma[i]);
        hi = hi.max(luma[i]);
    }
    if lo > hi {
        return standard;
    }
    let standard_has_ink = standard.iter().any(|&p| p < 128);
    let ink_where = |is_ink: &dyn Fn(usize) -> bool| -> Vec<u8> {
        (0..width * height)
            .map(|i| if is_ink(i) { 255 - alpha[i] } else { 255 })
            .collect()
    };
    if hi - lo < ONE_COLOUR_SPAN {
        return if standard_has_ink {
            standard
        } else {
            ink_where(&|i| shown(i))
        };
    }
    let split = lo + (hi - lo) / 2;
    let light = |i: usize| luma[i] > split;
    // Per colour: pixels, and how many of them touch the background.
    let mut count = [0u64; 2];
    let mut border = [0u64; 2];
    for y in 0..height {
        for x in 0..width {
            let i = y * width + x;
            if !shown(i) {
                continue;
            }
            let class = usize::from(light(i));
            count[class] += 1;
            let open = x == 0
                || y == 0
                || x + 1 == width
                || y + 1 == height
                || !shown(i - 1)
                || !shown(i + 1)
                || !shown(i - width)
                || !shown(i + width);
            border[class] += u64::from(open);
        }
    }
    // light_border / light_count > 2 * dark_border / dark_count
    let light_is_outline = border[1] * count[0] > 2 * border[0] * count[1];
    if light_is_outline {
        ink_where(&|i| shown(i) && !light(i))
    } else if standard_has_ink {
        standard
    } else {
        ink_where(&|i| shown(i) && light(i))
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
    /// Why the last picture that could not be read was left out.
    pub last_refusal: Option<PictureRefusal>,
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

#[cfg(test)]
mod ink_tests {
    use super::choose_ink;

    const W: usize = 12;
    const H: usize = 9;

    /// A picture from rows of `.` (transparent), `o` (outline colour) and
    /// `f` (fill colour), with the usual reading of it: bright is ink.
    fn picture(rows: [&str; H], outline: u8, fill: u8) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut luma = Vec::new();
        let mut alpha = Vec::new();
        for row in rows {
            assert_eq!(row.len(), W);
            for cell in row.bytes() {
                let (l, a) = match cell {
                    b'o' => (outline, 255),
                    b'f' => (fill, 255),
                    _ => (0, 0),
                };
                luma.push(l);
                alpha.push(a);
            }
        }
        let standard = luma
            .iter()
            .zip(&alpha)
            .map(|(&l, &a)| 255 - (u32::from(l) * u32::from(a) / 255) as u8)
            .collect();
        (luma, alpha, standard)
    }

    /// A filled block inside a one-pixel outline.
    const OUTLINED: [&str; H] = [
        "............",
        ".oooooooooo.",
        ".offffffffo.",
        ".offffffffo.",
        ".offffffffo.",
        ".offffffffo.",
        ".offffffffo.",
        ".oooooooooo.",
        "............",
    ];

    fn ink_cells(pixels: &[u8]) -> Vec<usize> {
        (0..pixels.len()).filter(|&i| pixels[i] < 128).collect()
    }

    fn cells_of(rows: [&str; H], cell: u8) -> Vec<usize> {
        rows.concat()
            .bytes()
            .enumerate()
            .filter_map(|(i, c)| (c == cell).then_some(i))
            .collect()
    }

    #[test]
    fn light_text_in_a_dark_outline_is_read_as_before() {
        let (luma, alpha, standard) = picture(OUTLINED, 0, 235);
        let chosen = choose_ink(W, H, &luma, &alpha, standard.clone());
        assert_eq!(chosen, standard);
        assert_eq!(ink_cells(&chosen), cells_of(OUTLINED, b'f'));
    }

    #[test]
    fn dark_text_in_a_light_outline_is_the_ink() {
        let (luma, alpha, standard) = picture(OUTLINED, 235, 20);
        let chosen = choose_ink(W, H, &luma, &alpha, standard);
        assert_eq!(ink_cells(&chosen), cells_of(OUTLINED, b'f'));
    }

    #[test]
    fn two_dark_colours_keep_the_enclosed_one() {
        let (luma, alpha, standard) = picture(OUTLINED, 0, 90);
        assert!(ink_cells(&standard).is_empty());
        let chosen = choose_ink(W, H, &luma, &alpha, standard);
        assert_eq!(ink_cells(&chosen), cells_of(OUTLINED, b'f'));
    }

    #[test]
    fn one_dark_colour_is_ink_where_it_is_shown() {
        let (luma, alpha, standard) = picture(OUTLINED, 60, 60);
        let chosen = choose_ink(W, H, &luma, &alpha, standard);
        let mut shown = cells_of(OUTLINED, b'f');
        shown.extend(cells_of(OUTLINED, b'o'));
        shown.sort_unstable();
        assert_eq!(ink_cells(&chosen), shown);
    }

    #[test]
    fn light_text_with_a_drop_shadow_is_read_as_before() {
        // `f` is the text, `o` its shadow, one pixel down and right.
        let rows = [
            "............",
            ".ffffffff...",
            ".ffffffffo..",
            ".ffffffffo..",
            ".ffffffffo..",
            ".ffffffffo..",
            "..oooooooo..",
            "............",
            "............",
        ];
        let (luma, alpha, standard) = picture(rows, 0, 235);
        let chosen = choose_ink(W, H, &luma, &alpha, standard.clone());
        assert_eq!(chosen, standard);
    }

    #[test]
    fn a_picture_that_shows_nothing_has_no_ink() {
        let (luma, _, standard) = picture(OUTLINED, 0, 235);
        let hidden = vec![0u8; W * H];
        let blank = vec![255u8; W * H];
        assert_eq!(choose_ink(W, H, &luma, &hidden, blank.clone()), blank);
        // Too faint to count as shown, and too faint to be ink.
        let faint = vec![60u8; W * H];
        let chosen = choose_ink(W, H, &luma, &faint, standard.iter().map(|_| 255).collect());
        assert!(ink_cells(&chosen).is_empty());
    }
}
