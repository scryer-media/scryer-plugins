//! DVD subpictures (VobSub).
//!
//! The stream is the framing the Scryer host stages: repeated records of an
//! 8-byte big-endian presentation time in milliseconds, a 4-byte big-endian
//! length and that many bytes of one complete subpicture (SPU) packet. The
//! track's `.idx`-style header text supplies the 16-colour palette and the frame
//! size.
//!
//! An SPU packet holds a 2-bit run-length coded image in two interlaced fields
//! and a chain of display control sequences that set the colours, the
//! transparency, the display area and when the picture is shown and hidden.

use std::io::Read;

use crate::reader::{Counted, Fill};
use crate::{Bitmap, DecodeError, Event, Limits, Pending, PictureRefusal, Stats, StreamError};

const RECORD_HEADER_LEN: usize = 12;
/// An SPU packet's own size field is 16 bits.
const MAX_PACKET_LEN: usize = u16::MAX as usize;
/// Most display control sequences one packet may chain.
const MAX_CONTROL_SEQUENCES: usize = 64;
/// Largest header text accepted.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

/// The parts of an `.idx` header the decoder uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdxHeader {
    pub width: u16,
    pub height: u16,
    /// RGB colours.
    pub palette: [[u8; 3]; 16],
    /// `custom colors: ON`: fixed colours for the four pixel values, in
    /// place of the palette entries a packet selects.
    pub custom: Option<CustomColours>,
}

/// The `custom colors:` line of an `.idx` header when it is `ON`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomColours {
    /// RGB colour for pixel values 0..=3.
    pub colours: [[u8; 3]; 4],
    /// Pixel values the `tridx` digits mark transparent, value 0 first.
    pub transparent: [bool; 4],
}

fn rgb(entry: &str) -> Option<[u8; 3]> {
    let entry = entry.trim();
    if entry.len() != 6 {
        return None;
    }
    let rgb = u32::from_str_radix(entry, 16).ok()?;
    Some([(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8])
}

/// `ON, tridx: 1000, colors: 000000, 444444, 888888, cccccc`. `None` when the
/// line is `OFF`, and when it is `ON` but unreadable: the palette then
/// applies, which is better than refusing the whole track.
fn parse_custom(value: &str) -> Option<CustomColours> {
    let mut parts = value.splitn(2, ',');
    let state = parts.next().unwrap_or("").trim();
    if !state.eq_ignore_ascii_case("on") {
        return None;
    }
    let rest = parts.next()?;
    let mut transparent = [false; 4];
    let mut colours = None;
    let lower = rest.to_ascii_lowercase();
    if let Some(at) = lower.find("tridx:") {
        let digits = lower[at + 6..].trim_start();
        let digits: Vec<char> = digits
            .chars()
            .take_while(|c| *c == '0' || *c == '1')
            .collect();
        if digits.len() != 4 {
            return None;
        }
        for (v, d) in digits.iter().enumerate() {
            transparent[v] = *d == '1';
        }
    }
    if let Some(at) = lower.find("colors:") {
        let list: Vec<&str> = rest[at + 7..].split(',').map(str::trim).collect();
        if list.len() != 4 {
            return None;
        }
        let mut out = [[0u8; 3]; 4];
        for (v, entry) in list.iter().enumerate() {
            out[v] = rgb(entry)?;
        }
        colours = Some(out);
    }
    Some(CustomColours {
        colours: colours?,
        transparent,
    })
}

impl IdxHeader {
    /// Parse the header text. Lines other than `size:`, `palette:` and
    /// `custom colors:` are ignored.
    pub fn parse(text: &str) -> Result<Self, DecodeError> {
        if text.len() > MAX_HEADER_BYTES {
            return Err(DecodeError::BadHeader("size"));
        }
        let mut size = None;
        let mut palette = None;
        let mut custom = None;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "size" => {
                    let (w, h) = value
                        .trim()
                        .split_once('x')
                        .ok_or(DecodeError::BadHeader("frame size"))?;
                    let width: u16 = w
                        .trim()
                        .parse()
                        .map_err(|_| DecodeError::BadHeader("frame size"))?;
                    let height: u16 = h
                        .trim()
                        .parse()
                        .map_err(|_| DecodeError::BadHeader("frame size"))?;
                    size = Some((width, height));
                }
                "palette" => {
                    let mut colours = [[0u8; 3]; 16];
                    let mut count = 0;
                    for entry in value.split(',') {
                        if count == 16 {
                            return Err(DecodeError::BadHeader("palette"));
                        }
                        colours[count] = rgb(entry).ok_or(DecodeError::BadHeader("palette"))?;
                        count += 1;
                    }
                    if count != 16 {
                        return Err(DecodeError::BadHeader("palette"));
                    }
                    palette = Some(colours);
                }
                "custom colors" => custom = parse_custom(value),
                _ => {}
            }
        }
        let (width, height) = size.ok_or(DecodeError::BadHeader("frame size"))?;
        if width == 0 || height == 0 {
            return Err(DecodeError::BadHeader("frame size"));
        }
        Ok(Self {
            width,
            height,
            palette: palette.ok_or(DecodeError::BadHeader("palette"))?,
            custom,
        })
    }
}

/// Decode a staged VobSub packet stream, handing each shown subtitle to `sink`
/// as soon as its end is known.
pub fn decode<R: Read, E>(
    reader: R,
    header: &IdxHeader,
    limits: &Limits,
    mut sink: impl FnMut(Event) -> Result<(), E>,
) -> Result<Stats, StreamError<E>> {
    if header.width > limits.max_dimension || header.height > limits.max_dimension {
        return Err(DecodeError::BadHeader("frame size").into());
    }
    let mut input = Counted::new(reader, limits.max_input_bytes);
    let mut stats = Stats::default();
    let mut shown = Pending::new(limits);
    let mut record = [0u8; RECORD_HEADER_LEN];
    let mut packet = Vec::with_capacity(MAX_PACKET_LEN);
    loop {
        let offset = input.offset;
        match input.fill(&mut record)? {
            Fill::Full => {}
            Fill::Eof => break,
            Fill::Truncated => {
                stats.malformed += 1;
                break;
            }
        }
        let pts_ms = u64::from_be_bytes(record[..8].try_into().expect("8 bytes"));
        let len = u32::from_be_bytes(record[8..].try_into().expect("4 bytes")) as usize;
        if len > MAX_PACKET_LEN {
            return Err(DecodeError::BadRecord { offset }.into());
        }
        packet.resize(len, 0);
        if !matches!(input.fill(&mut packet)?, Fill::Full) && len > 0 {
            stats.malformed += 1;
            break;
        }
        stats.display_sets += 1;
        let Some(spu) = parse_packet(&packet) else {
            stats.malformed += 1;
            continue;
        };
        let Some(start_ms) = spu.start_delay_ms.map(|d| pts_ms.saturating_add(d)) else {
            // A packet that never shows anything: nothing to recognise, but
            // like any other display it hides what is on screen.
            shown.close(pts_ms, &mut sink)?;
            stats.skipped_display_sets += 1;
            continue;
        };
        shown.close(start_ms, &mut sink)?;
        match render(&packet, &spu, header, limits) {
            Ok(bitmap) if bitmap.ink() > 0 => {
                shown.show(Event {
                    start_ms,
                    end_ms: spu.stop_delay_ms.map(|d| pts_ms.saturating_add(d)),
                    x: spu.area.0,
                    y: spu.area.1,
                    forced: spu.forced,
                    bitmap,
                })?;
            }
            Ok(_) => stats.skipped_display_sets += 1,
            Err(refusal) => {
                stats.skipped_display_sets += 1;
                stats.last_refusal = Some(refusal);
            }
        }
    }
    shown.finish(&mut sink)?;
    stats.bytes = input.offset;
    stats.events = shown.emitted;
    Ok(stats)
}

/// What a packet's control sequences set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Spu {
    start_delay_ms: Option<u64>,
    stop_delay_ms: Option<u64>,
    forced: bool,
    /// Palette index for pixel values 0..=3.
    colours: [u8; 4],
    /// Alpha 0..=15 for pixel values 0..=3.
    alpha: [u8; 4],
    /// x1, y1, x2, y2, inclusive.
    area: (u16, u16, u16, u16),
    /// Offsets of the top and bottom field's run-length data.
    fields: (usize, usize),
    have_area: bool,
    have_fields: bool,
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Control sequence delays count in units of 1024 ticks of the 90 kHz clock.
fn delay_to_ms(delay: u16) -> u64 {
    u64::from(delay) * 1024 / 90
}

fn parse_packet(packet: &[u8]) -> Option<Spu> {
    let size = usize::from(be16(packet, 0)?);
    let packet = packet.get(..size)?;
    let mut at = usize::from(be16(packet, 2)?);
    let mut spu = Spu {
        colours: [0, 1, 2, 3],
        alpha: [0, 15, 15, 15],
        ..Spu::default()
    };
    // A later sequence can fade the picture out before it stops it. The
    // picture is read as it is most opaque, with the colours of that moment.
    let mut shown: Option<([u8; 4], [u8; 4])> = None;
    let opacity = |alpha: &[u8; 4]| alpha.iter().map(|&a| u32::from(a)).sum::<u32>();
    for _ in 0..MAX_CONTROL_SEQUENCES {
        let delay = be16(packet, at)?;
        let next = usize::from(be16(packet, at + 2)?);
        let mut i = at + 4;
        loop {
            let command = *packet.get(i)?;
            i += 1;
            match command {
                0x00 => {
                    spu.forced = true;
                    spu.start_delay_ms.get_or_insert(delay_to_ms(delay));
                }
                0x01 => {
                    spu.start_delay_ms.get_or_insert(delay_to_ms(delay));
                }
                0x02 => {
                    spu.stop_delay_ms.get_or_insert(delay_to_ms(delay));
                }
                0x03 | 0x04 => {
                    let bytes = packet.get(i..i + 2)?;
                    i += 2;
                    // Nibbles, highest first: values 3, 2, 1, 0.
                    let nibbles = [
                        bytes[1] & 0x0f,
                        bytes[1] >> 4,
                        bytes[0] & 0x0f,
                        bytes[0] >> 4,
                    ];
                    if command == 0x03 {
                        spu.colours = nibbles;
                    } else {
                        spu.alpha = nibbles;
                    }
                }
                0x05 => {
                    let b = packet.get(i..i + 6)?;
                    i += 6;
                    let x1 = (u16::from(b[0]) << 4) | u16::from(b[1] >> 4);
                    let x2 = (u16::from(b[1] & 0x0f) << 8) | u16::from(b[2]);
                    let y1 = (u16::from(b[3]) << 4) | u16::from(b[4] >> 4);
                    let y2 = (u16::from(b[4] & 0x0f) << 8) | u16::from(b[5]);
                    spu.area = (x1, y1, x2, y2);
                    spu.have_area = true;
                }
                0x06 => {
                    let top = usize::from(be16(packet, i)?);
                    let bottom = usize::from(be16(packet, i + 2)?);
                    i += 4;
                    spu.fields = (top, bottom);
                    spu.have_fields = true;
                }
                0x07 => {
                    // Colour and contrast changes within the picture: skipped,
                    // the whole block is length-prefixed.
                    let len = usize::from(be16(packet, i)?);
                    i = i.checked_add(len)?;
                }
                0xff => break,
                _ => return None,
            }
        }
        if shown.is_none_or(|(_, alpha)| opacity(&spu.alpha) > opacity(&alpha)) {
            shown = Some((spu.colours, spu.alpha));
        }
        if next == at || next >= packet.len() {
            break;
        }
        at = next;
    }
    if let Some((colours, alpha)) = shown {
        spu.colours = colours;
        spu.alpha = alpha;
    }
    Some(spu)
}

/// The picture, as high as the rows its data holds: rows the display area states
/// below the last one that is there are left out, so they cost nothing.
fn render(
    packet: &[u8],
    spu: &Spu,
    header: &IdxHeader,
    limits: &Limits,
) -> Result<Bitmap, PictureRefusal> {
    if !spu.have_area || !spu.have_fields {
        return Err(PictureRefusal::NoArea);
    }
    let (x1, y1, x2, y2) = spu.area;
    // The area is not held to the header's frame size: the picture is only
    // read, never placed, and a header with the wrong size (480 lines for a
    // 576-line disc) must not lose every subtitle below it.
    if x2 < x1 || y2 < y1 || x2 >= limits.max_dimension || y2 >= limits.max_dimension {
        return Err(PictureRefusal::NoArea);
    }
    let width = usize::from(x2 - x1) + 1;
    let stated = usize::from(y2 - y1) + 1;
    crate::check_pixels(width, stated, limits)?;
    let data = be16(packet, 0)
        .and_then(|size| packet.get(..usize::from(size)))
        .ok_or(PictureRefusal::NoArea)?;
    let mut height = 0usize;
    walk_runs(data, spu.fields, width, stated, |row, _, _, _| {
        height = height.max(row + 1);
    });
    if height == 0 {
        return Err(PictureRefusal::NoRows { stated });
    }
    // Per pixel value: the usual ink value, the luma and the alpha.
    let values: [(u8, u8, u8); 4] = std::array::from_fn(|v| {
        let ([r, g, b], alpha) = match &header.custom {
            Some(custom) if custom.transparent[v] => ([0, 0, 0], 0),
            Some(custom) => (custom.colours[v], spu.alpha[v]),
            None => (
                header.palette[usize::from(spu.colours[v] & 0x0f)],
                spu.alpha[v],
            ),
        };
        let luma = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
        let shown = luma * u32::from(alpha) / 15;
        (255 - shown as u8, luma as u8, alpha.min(15) * 17)
    });
    let mut pixels = vec![255u8; width * height];
    let mut lumas = vec![0u8; width * height];
    let mut alphas = vec![0u8; width * height];
    walk_runs(data, spu.fields, width, height, |row, x, run, value| {
        let (ink, luma, alpha) = values[usize::from(value)];
        let at = row * width + x;
        pixels[at..at + run].fill(ink);
        lumas[at..at + run].fill(luma);
        alphas[at..at + run].fill(alpha);
    });
    Ok(Bitmap {
        width,
        height,
        pixels: crate::choose_ink(width, height, &lumas, &alphas, pixels),
    })
}

/// Pass every run of both fields to `put` as its row, its first column, its
/// length and its pixel value, clipped to the row.
fn walk_runs(
    data: &[u8],
    fields: (usize, usize),
    width: usize,
    height: usize,
    mut put: impl FnMut(usize, usize, usize, u8),
) {
    // A field whose run-length data ends early keeps the rows decoded so
    // far; the rest of it stays background.
    for (field, start) in [(0usize, fields.0), (1, fields.1)] {
        let Some(mut bits) = Nibbles::new(data, start) else {
            continue;
        };
        let mut row = field;
        'rows: while row < height {
            let mut x = 0usize;
            while x < width {
                let Some((run, value)) = bits.run() else {
                    break 'rows;
                };
                let run = run.unwrap_or(width - x).min(width - x);
                put(row, x, run, value);
                x += run;
            }
            bits.align();
            row += 2;
        }
    }
}

/// A nibble reader over one field's run-length data.
struct Nibbles<'a> {
    data: &'a [u8],
    /// Position in nibbles.
    at: usize,
}

impl<'a> Nibbles<'a> {
    fn new(data: &'a [u8], start: usize) -> Option<Self> {
        if start >= data.len() {
            return None;
        }
        Some(Self {
            data,
            at: start * 2,
        })
    }

    fn nibble(&mut self) -> Option<u16> {
        let byte = *self.data.get(self.at / 2)?;
        let value = if self.at.is_multiple_of(2) {
            byte >> 4
        } else {
            byte & 0x0f
        };
        self.at += 1;
        Some(u16::from(value))
    }

    /// One run: its length (`None` for "to the end of the line") and its
    /// 2-bit pixel value. A code is one to four nibbles long; a shorter code
    /// is one whose value reaches 4, 16 or 64 after one, two or three nibbles.
    fn run(&mut self) -> Option<(Option<usize>, u8)> {
        let mut value = self.nibble()?;
        for threshold in [0x4u16, 0x10, 0x40] {
            if value >= threshold {
                break;
            }
            value = (value << 4) | self.nibble()?;
        }
        let pixel = (value & 0x3) as u8;
        let length = usize::from(value >> 2);
        Some((if length == 0 { None } else { Some(length) }, pixel))
    }

    /// Lines start on a byte boundary.
    fn align(&mut self) {
        self.at += self.at % 2;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const HEADER: &str = "# VobSub index file, v7\nsize: 720x480\npalette: 000000, ffffff, 808080, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000\n";

    /// Nibble writer for synthetic run-length data.
    struct Writer {
        nibbles: Vec<u8>,
    }

    impl Writer {
        fn run(&mut self, length: usize, pixel: u8) {
            let value = ((length as u16) << 2) | u16::from(pixel);
            let count = if length == 0 {
                4
            } else if value < 0x10 {
                1
            } else if value < 0x40 {
                2
            } else if value < 0x100 {
                3
            } else {
                4
            };
            for k in (0..count).rev() {
                self.nibbles.push(((value >> (4 * k)) & 0xf) as u8);
            }
        }

        fn end_line(&mut self) {
            if self.nibbles.len() % 2 == 1 {
                self.nibbles.push(0);
            }
        }

        fn bytes(&self) -> Vec<u8> {
            self.nibbles
                .chunks(2)
                .map(|c| (c[0] << 4) | c.get(1).copied().unwrap_or(0))
                .collect()
        }
    }

    /// A packet showing a `width`x`height` block of pixel value 1 (white in
    /// [`HEADER`]) at (`x`, `y`), from `start` to `stop` control delay units.
    pub(crate) fn packet(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        start: u16,
        stop: Option<u16>,
    ) -> Vec<u8> {
        let mut fields = Vec::new();
        for field in 0..2u16 {
            let mut w = Writer {
                nibbles: Vec::new(),
            };
            let mut row = field;
            while row < height {
                // Longer runs than 255 need the code for the rest of the line.
                w.run(if width > 255 { 0 } else { usize::from(width) }, 1);
                w.end_line();
                row += 2;
            }
            fields.push(w.bytes());
        }
        let top = 4u16;
        let bottom = top + fields[0].len() as u16;
        let control = 4 + fields[0].len() + fields[1].len();
        let mut body = vec![0, 0, (control >> 8) as u8, control as u8];
        body.extend_from_slice(&fields[0]);
        body.extend_from_slice(&fields[1]);
        let (x2, y2) = (x + width - 1, y + height - 1);
        let mut first = Vec::new();
        first.extend_from_slice(&start.to_be_bytes());
        let second_at = control + 4 + 3 + 3 + 7 + 5 + 1 + 1;
        let next = if stop.is_some() { second_at } else { control };
        first.extend_from_slice(&(next as u16).to_be_bytes());
        first.extend_from_slice(&[0x03, 0x00, 0x10]); // value 1 -> colour 1
        first.extend_from_slice(&[0x04, 0x00, 0xf0]); // value 1 opaque
        first.extend_from_slice(&[
            0x05,
            (x >> 4) as u8,
            ((x & 0xf) << 4) as u8 | (x2 >> 8) as u8,
            x2 as u8,
            (y >> 4) as u8,
            ((y & 0xf) << 4) as u8 | (y2 >> 8) as u8,
            y2 as u8,
        ]);
        first.extend_from_slice(&[
            0x06,
            (top >> 8) as u8,
            top as u8,
            (bottom >> 8) as u8,
            bottom as u8,
        ]);
        first.push(0x01);
        first.push(0xff);
        body.extend_from_slice(&first);
        if let Some(stop) = stop {
            assert_eq!(body.len(), second_at);
            body.extend_from_slice(&stop.to_be_bytes());
            body.extend_from_slice(&(second_at as u16).to_be_bytes());
            body.extend_from_slice(&[0x02, 0xff]);
        }
        let size = body.len() as u16;
        body[0..2].copy_from_slice(&size.to_be_bytes());
        body
    }

    pub(crate) fn record(pts_ms: u64, packet: &[u8]) -> Vec<u8> {
        let mut out = pts_ms.to_be_bytes().to_vec();
        out.extend_from_slice(&(packet.len() as u32).to_be_bytes());
        out.extend_from_slice(packet);
        out
    }

    fn collect(stream: &[u8], limits: &Limits) -> Result<(Vec<Event>, Stats), DecodeError> {
        let header = IdxHeader::parse(HEADER).unwrap();
        let mut events = Vec::new();
        let stats = decode(stream, &header, limits, |event| {
            events.push(event);
            Ok::<_, ()>(())
        })
        .map_err(|error| match error {
            StreamError::Decode(error) => error,
            StreamError::Sink(()) => unreachable!(),
        })?;
        Ok((events, stats))
    }

    #[test]
    fn the_header_gives_frame_size_and_palette() {
        let header = IdxHeader::parse(HEADER).unwrap();
        assert_eq!((header.width, header.height), (720, 480));
        assert_eq!(header.palette[1], [255, 255, 255]);
        assert_eq!(header.palette[2], [128, 128, 128]);
        assert_eq!(
            IdxHeader::parse("size: 720x480\n"),
            Err(DecodeError::BadHeader("palette"))
        );
        assert_eq!(
            IdxHeader::parse("palette: 000000\n"),
            Err(DecodeError::BadHeader("palette"))
        );
        assert_eq!(
            IdxHeader::parse("size: 0x480\n"),
            Err(DecodeError::BadHeader("frame size"))
        );
    }

    #[test]
    fn a_packet_with_start_and_stop_is_one_timed_event() {
        // 90 delay units are 1024 ms.
        let stream = record(10_000, &packet(100, 400, 9, 5, 0, Some(90)));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1, "{stats:?}");
        let event = &events[0];
        assert_eq!(event.start_ms, 10_000);
        assert_eq!(event.end_ms, Some(11_024));
        assert_eq!((event.x, event.y), (100, 400));
        assert_eq!((event.bitmap.width, event.bitmap.height), (9, 5));
        assert!(
            event.bitmap.pixels.iter().all(|&p| p == 0),
            "both fields are ink"
        );
    }

    #[test]
    fn a_fade_out_before_the_stop_keeps_the_picture() {
        let mut faded = packet(100, 400, 9, 5, 0, Some(90));
        // The stop sequence first makes every pixel value transparent.
        let stop = faded.len() - 2;
        faded.splice(stop..stop, [0x04, 0x00, 0x00]);
        let size = faded.len() as u16;
        faded[0..2].copy_from_slice(&size.to_be_bytes());
        let (events, stats) = collect(&record(10_000, &faded), &Limits::default()).unwrap();
        assert_eq!(events.len(), 1, "{stats:?}");
        assert_eq!(events[0].end_ms, Some(11_024));
        assert!(events[0].bitmap.pixels.iter().all(|&p| p == 0));
    }

    #[test]
    fn a_packet_without_stop_ends_at_the_next_packet() {
        let mut stream = record(1_000, &packet(0, 0, 4, 2, 0, None));
        stream.extend(record(3_000, &packet(0, 0, 4, 2, 0, None)));
        let (events, _) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].end_ms, Some(3_000));
        assert_eq!(events[1].end_ms, None);
    }

    #[test]
    fn short_and_long_run_codes_decode() {
        let mut w = Writer {
            nibbles: Vec::new(),
        };
        w.run(1, 2); // one nibble
        w.run(5, 1); // two nibbles
        w.run(20, 3); // three nibbles
        w.run(70, 1); // four nibbles
        w.run(0, 2); // to end of line
        let bytes = w.bytes();
        let mut r = Nibbles::new(&bytes, 0).unwrap();
        assert_eq!(r.run(), Some((Some(1), 2)));
        assert_eq!(r.run(), Some((Some(5), 1)));
        assert_eq!(r.run(), Some((Some(20), 3)));
        assert_eq!(r.run(), Some((Some(70), 1)));
        assert_eq!(r.run(), Some((None, 2)));
    }

    #[test]
    fn dark_pixels_are_text_and_transparent_ones_background() {
        let mut p = packet(0, 0, 4, 2, 0, Some(10));
        // Point value 1 at palette entry 0 (black): the one colour shown.
        let at = p.windows(3).position(|w| w == [0x03, 0x00, 0x10]).unwrap();
        p[at + 2] = 0x00;
        let (events, stats) = collect(&record(0, &p), &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].bitmap.pixels.iter().all(|&p| p == 0));
        assert_eq!(stats.skipped_display_sets, 0);

        // The same block with value 1 transparent shows nothing.
        let at = p.windows(3).position(|w| w == [0x04, 0x00, 0xf0]).unwrap();
        p[at + 2] = 0x00;
        let (events, stats) = collect(&record(0, &p), &Limits::default()).unwrap();
        assert!(events.is_empty());
        assert_eq!(stats.skipped_display_sets, 1);
    }

    /// [`HEADER`] with the palette dark everywhere, so only custom colours can
    /// make value 1 visible.
    const DARK_HEADER: &str = "size: 720x480\npalette: 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000\n";

    fn collect_with(header: &str, stream: &[u8]) -> (Vec<Event>, Stats) {
        let header = IdxHeader::parse(header).unwrap();
        let mut events = Vec::new();
        let stats = decode(stream, &header, &Limits::default(), |event| {
            events.push(event);
            Ok::<_, ()>(())
        })
        .unwrap();
        (events, stats)
    }

    #[test]
    fn custom_colours_replace_the_palette() {
        let on = format!(
            "{DARK_HEADER}custom colors: ON, tridx: 1000, colors: 000000, ffffff, 888888, 000000\n"
        );
        let header = IdxHeader::parse(&on).unwrap();
        assert_eq!(
            header.custom,
            Some(CustomColours {
                colours: [[0, 0, 0], [255, 255, 255], [136, 136, 136], [0, 0, 0]],
                transparent: [true, false, false, false],
            })
        );
        let stream = record(0, &packet(10, 10, 6, 4, 0, Some(90)));
        let (events, _) = collect_with(&on, &stream);
        assert_eq!(events.len(), 1);
        assert!(events[0].bitmap.pixels.iter().all(|&p| p == 0));

        // Off: the dark palette applies, and its one dark colour is the text.
        let off = format!(
            "{DARK_HEADER}custom colors: OFF, tridx: 1000, colors: 000000, ffffff, 888888, 000000\n"
        );
        assert_eq!(IdxHeader::parse(&off).unwrap().custom, None);
        let (events, stats) = collect_with(&off, &stream);
        assert_eq!(events.len(), 1);
        assert_eq!(stats.skipped_display_sets, 0);
    }

    #[test]
    fn custom_colours_tridx_marks_values_transparent() {
        let header = format!(
            "{DARK_HEADER}custom colors: ON, tridx: 0100, colors: 000000, ffffff, 888888, 000000\n"
        );
        let stream = record(0, &packet(10, 10, 6, 4, 0, Some(90)));
        let (events, _) = collect_with(&header, &stream);
        assert!(events.is_empty(), "value 1 is transparent");
    }

    #[test]
    fn an_unreadable_custom_colours_line_leaves_the_palette_in_use() {
        for line in [
            "custom colors: ON",
            "custom colors: ON, tridx: 10, colors: 000000, ffffff, 888888, 000000",
            "custom colors: ON, tridx: 1000, colors: 000000, ffffff",
            "custom colors: ON, tridx: 1000, colors: 000000, ffffff, 888888, zzzzzz",
        ] {
            assert_eq!(
                IdxHeader::parse(&format!("{DARK_HEADER}{line}\n"))
                    .unwrap()
                    .custom,
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn a_field_that_ends_early_keeps_its_decoded_rows() {
        // 8 rows: the top field holds rows 0, 2, 4, 6. Cut the top field's
        // data after its first two rows by pointing the bottom field into the
        // middle of it and shrinking the packet so the top field runs out.
        let width = 6u16;
        let mut w = Writer {
            nibbles: Vec::new(),
        };
        for _ in 0..2 {
            w.run(usize::from(width), 1);
            w.end_line();
        }
        let top = w.bytes();
        let mut p = packet(10, 10, width, 8, 0, Some(90));
        // Rewrite the field offsets so the top field starts at the last two
        // rows' worth of bytes before the bottom field.
        let fields_at = p.windows(3).position(|b| b == [0x06, 0x00, 0x04]).unwrap();
        let bottom = usize::from(be16(&p, fields_at + 3).unwrap());
        let new_top = (bottom - top.len()) as u16;
        p[fields_at + 1..fields_at + 3].copy_from_slice(&new_top.to_be_bytes());
        let spu = parse_packet(&p).unwrap();
        let header = IdxHeader::parse(HEADER).unwrap();
        // The top field now has two rows of data, then the bottom field's
        // bytes, then the control area: decode the top field alone from a
        // buffer that ends where it does.
        let mut short = p.clone();
        short.truncate(bottom);
        let size = short.len() as u16;
        short[0..2].copy_from_slice(&size.to_be_bytes());
        let mut spu_short = spu.clone();
        spu_short.fields = (usize::from(new_top), usize::from(new_top));
        let bitmap = render(&short, &spu_short, &header, &Limits::default()).unwrap();
        // The rows decoded before the data ran out, and none after them.
        assert_eq!((bitmap.width, bitmap.height), (usize::from(width), 4));
        assert_eq!(bitmap.pixels, vec![0; 4 * usize::from(width)]);
    }

    #[test]
    fn a_field_that_ends_before_the_other_leaves_its_rows_blank() {
        let p = packet(10, 10, 6, 4, 0, Some(90));
        // The bottom field starts past the end of the packet: no row at all.
        let mut spu = parse_packet(&p).unwrap();
        spu.fields.1 = p.len();
        let header = IdxHeader::parse(HEADER).unwrap();
        let bitmap = render(&p, &spu, &header, &Limits::default()).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (6, 3));
        let (ink, blank) = ([0u8; 6], [255u8; 6]);
        assert_eq!(bitmap.pixels, [ink, blank, ink].concat());
    }

    /// `packet`, with its display area's last row moved to `y2`.
    fn stating(mut packet: Vec<u8>, y2: u16) -> Vec<u8> {
        let at = packet
            .windows(4)
            .position(|b| b[..3] == [0x04, 0x00, 0xf0] && b[3] == 0x05)
            .unwrap()
            + 3;
        packet[at + 5] = (packet[at + 5] & 0xf0) | (y2 >> 8) as u8;
        packet[at + 6] = y2 as u8;
        packet
    }

    #[test]
    fn a_tiny_packet_gives_only_the_rows_it_has() {
        // Two rows of data under the largest area the format can state.
        let stream = record(0, &stating(packet(0, 0, 4096, 2, 0, Some(90)), 4095));
        let (events, _) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        let bitmap = &events[0].bitmap;
        assert_eq!(bitmap.width, 4096);
        // The bytes after the two rows are read as rows too, as far as they go.
        assert!((2..=stream.len()).contains(&bitmap.height));
        assert!(bitmap.pixels[..2 * 4096].iter().all(|&p| p == 0));
    }

    #[test]
    #[ignore = "reports a measurement"]
    fn measure_a_tiny_packet() {
        let stream = record(0, &stating(packet(0, 0, 4096, 2, 0, Some(90)), 4095));
        let (result, peak, _) =
            scryer_plugin_measure::measure_once(|| collect(&stream, &Limits::default()));
        assert_eq!(result.unwrap().0.len(), 1);
        println!("a tiny packet of {} B: peak_heap={peak} B", stream.len());
    }

    #[test]
    fn a_large_picture_keeps_every_pixel() {
        let stream = record(0, &packet(0, 0, 720, 576, 0, Some(90)));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(stats.last_refusal, None);
        let bitmap = &events[0].bitmap;
        assert_eq!((bitmap.width, bitmap.height), (720, 576));
        assert_eq!(bitmap.pixels, vec![0; 720 * 576]);
    }

    #[test]
    fn a_refused_picture_states_why() {
        let header = IdxHeader::parse(HEADER).unwrap();
        let limits = Limits {
            max_canvas_pixels: 720 * 480,
            ..Limits::default()
        };
        let p = packet(0, 0, 720, 480, 0, Some(90));
        let spu = parse_packet(&p).unwrap();
        assert!(render(&p, &spu, &header, &limits).is_ok());

        let mut empty = spu.clone();
        empty.fields = (p.len(), p.len());
        assert_eq!(
            render(&p, &empty, &header, &limits),
            Err(PictureRefusal::NoRows { stated: 480 })
        );
        let mut large = spu.clone();
        large.area.3 = 480;
        assert_eq!(
            render(&p, &large, &header, &limits),
            Err(PictureRefusal::TooLarge {
                pixels: 720 * 481,
                max: 720 * 480
            })
        );
        let mut nowhere = spu;
        nowhere.have_area = false;
        assert_eq!(
            render(&p, &nowhere, &header, &limits),
            Err(PictureRefusal::NoArea)
        );
    }

    #[test]
    fn an_area_beyond_the_header_frame_is_still_read() {
        // The header says 720x480; a 576-line disc puts subtitles below that.
        let mut stream = record(0, &packet(715, 0, 9, 2, 0, Some(10)));
        stream.extend(record(5_000, &packet(100, 500, 12, 6, 0, Some(10))));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(stats.skipped_display_sets, 0);
        assert_eq!((events[1].bitmap.width, events[1].bitmap.height), (12, 6));
    }

    #[test]
    fn an_oversized_record_is_an_error() {
        let mut stream = 0u64.to_be_bytes().to_vec();
        stream.extend_from_slice(&(70_000u32).to_be_bytes());
        assert_eq!(
            collect(&stream, &Limits::default()),
            Err(DecodeError::BadRecord { offset: 0 })
        );
    }

    #[test]
    fn truncation_and_corruption_never_panic() {
        let mut stream = record(0, &packet(10, 10, 12, 6, 0, Some(90)));
        stream.extend(record(2_000, &packet(10, 10, 12, 6, 0, None)));
        for cut in 0..stream.len() {
            let _ = collect(&stream[..cut], &Limits::default());
        }
        for at in 0..stream.len() {
            for value in [0u8, 0x0f, 0x7f, 0x80, 0xff] {
                let mut copy = stream.clone();
                copy[at] = value;
                let _ = collect(&copy, &Limits::default());
            }
        }
    }

    #[test]
    fn event_count_is_bounded() {
        let mut stream = record(0, &packet(0, 0, 4, 2, 0, None));
        stream.extend(record(1_000, &packet(0, 0, 4, 2, 0, None)));
        let limits = Limits {
            max_events: 1,
            ..Limits::default()
        };
        assert_eq!(
            collect(&stream, &limits),
            Err(DecodeError::TooManyEvents { max: 1 })
        );
    }
}
