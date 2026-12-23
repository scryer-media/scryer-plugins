//! Blu-ray presentation graphics (PGS, the `.sup` stream).
//!
//! The decoder walks the segment stream (PCS, WDS, PDS, ODS, END), keeps the
//! epoch's objects and palettes, run-length decodes each referenced object and
//! composites every display set that shows something into one bitmap. A display
//! set ends the event on screen; one that only changes the palette of the same
//! objects (a fade) is merged into it, keeping the bitmap with the most ink.

use std::collections::HashMap;
use std::io::Read;

use crate::reader::{Counted, Fill};
use crate::{Bitmap, DecodeError, Event, Limits, Pending, PictureRefusal, Stats, StreamError};

const SEGMENT_HEADER_LEN: usize = 13;
const SEG_PDS: u8 = 0x14;
const SEG_ODS: u8 = 0x15;
const SEG_PCS: u8 = 0x16;
const SEG_WDS: u8 = 0x17;
const SEG_END: u8 = 0x80;

#[derive(Clone, Debug)]
struct Object {
    version: u8,
    width: u16,
    height: u16,
    expected_len: usize,
    rle: Vec<u8>,
    complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CompositionObject {
    object_id: u16,
    x: u16,
    y: u16,
    forced: bool,
    crop: Option<(u16, u16, u16, u16)>,
}

#[derive(Clone, Debug)]
struct Composition {
    pts: u32,
    palette_id: u8,
    epoch_start: bool,
    objects: Vec<CompositionObject>,
}

type ShownKey = Vec<(u16, u8, u16, u16, Option<(u16, u16, u16, u16)>)>;

struct State<'l> {
    limits: &'l Limits,
    palettes: HashMap<u8, [(u8, u8); 256]>,
    objects: HashMap<u16, Object>,
    epoch_bytes: usize,
    pending: Option<Composition>,
    shown_key: Option<ShownKey>,
    stats: Stats,
}

/// Decode a `.sup` stream, handing each shown subtitle to `sink` as soon as its
/// end is known.
pub fn decode<R: Read, E>(
    reader: R,
    limits: &Limits,
    mut sink: impl FnMut(Event) -> Result<(), E>,
) -> Result<Stats, StreamError<E>> {
    let mut input = Counted::new(reader, limits.max_input_bytes);
    let mut state = State {
        limits,
        palettes: HashMap::new(),
        objects: HashMap::new(),
        epoch_bytes: 0,
        pending: None,
        shown_key: None,
        stats: Stats::default(),
    };
    let mut shown = Pending::new(limits);
    let mut header = [0u8; SEGMENT_HEADER_LEN];
    let mut body = Vec::with_capacity(usize::from(u16::MAX));
    loop {
        let offset = input.offset;
        match input.fill(&mut header)? {
            Fill::Full => {}
            Fill::Eof => break,
            Fill::Truncated => {
                state.stats.malformed += 1;
                break;
            }
        }
        if header[0] != b'P' || header[1] != b'G' {
            return Err(DecodeError::BadMagic { offset }.into());
        }
        let pts = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
        let kind = header[10];
        let size = usize::from(u16::from_be_bytes([header[11], header[12]]));
        body.resize(size, 0);
        match input.fill(&mut body)? {
            Fill::Full => {}
            Fill::Eof | Fill::Truncated if size > 0 => {
                state.stats.malformed += 1;
                break;
            }
            _ => {}
        }
        let ok = match kind {
            SEG_PCS => state.on_pcs(pts, &body),
            SEG_PDS => state.on_pds(&body),
            SEG_ODS => state.on_ods(&body),
            SEG_WDS => true,
            SEG_END => state.on_end(&mut shown, &mut sink)?,
            _ => false,
        };
        if !ok {
            state.stats.malformed += 1;
        }
    }
    shown.finish(&mut sink)?;
    state.stats.bytes = input.offset;
    state.stats.events = shown.emitted;
    Ok(state.stats)
}

fn be16(body: &[u8], at: usize) -> Option<u16> {
    let bytes = body.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn pts_to_ms(pts: u32) -> u64 {
    u64::from(pts) / 90
}

impl State<'_> {
    fn on_pcs(&mut self, pts: u32, body: &[u8]) -> bool {
        let (Some(width), Some(height), Some(&state), Some(&palette_id), Some(&count)) = (
            be16(body, 0),
            be16(body, 2),
            body.get(7),
            body.get(9),
            body.get(10),
        ) else {
            return false;
        };
        if width > self.limits.max_dimension || height > self.limits.max_dimension {
            return false;
        }
        let mut objects = Vec::with_capacity(usize::from(count));
        let mut at = 11usize;
        for _ in 0..count {
            let (Some(object_id), Some(&flags), Some(x), Some(y)) = (
                be16(body, at),
                body.get(at + 3),
                be16(body, at + 4),
                be16(body, at + 6),
            ) else {
                return false;
            };
            at += 8;
            let crop = if flags & 0x80 != 0 {
                let (Some(cx), Some(cy), Some(cw), Some(ch)) = (
                    be16(body, at),
                    be16(body, at + 2),
                    be16(body, at + 4),
                    be16(body, at + 6),
                ) else {
                    return false;
                };
                at += 8;
                Some((cx, cy, cw, ch))
            } else {
                None
            };
            objects.push(CompositionObject {
                object_id,
                x,
                y,
                forced: flags & 0x40 != 0,
                crop,
            });
        }
        // 0x80 is an epoch start: every object and palette before it is gone.
        let epoch_start = state & 0x80 != 0;
        if epoch_start {
            self.objects.clear();
            self.palettes.clear();
            self.epoch_bytes = 0;
        }
        self.pending = Some(Composition {
            pts,
            palette_id,
            epoch_start,
            objects,
        });
        true
    }

    fn on_pds(&mut self, body: &[u8]) -> bool {
        let Some(&palette_id) = body.first() else {
            return false;
        };
        let palette = self.palettes.entry(palette_id).or_insert([(0, 0); 256]);
        // Entries are (id, Y, Cr, Cb, A) after the id and version bytes.
        for [id, y, _, _, alpha] in body.get(2..).unwrap_or(&[]).as_chunks::<5>().0 {
            palette[usize::from(*id)] = (*y, *alpha);
        }
        true
    }

    fn on_ods(&mut self, body: &[u8]) -> bool {
        let (Some(object_id), Some(&version), Some(&sequence)) =
            (be16(body, 0), body.get(2), body.get(3))
        else {
            return false;
        };
        let first = sequence & 0x80 != 0;
        let last = sequence & 0x40 != 0;
        if first {
            let (Some(len_bytes), Some(width), Some(height)) =
                (body.get(4..7), be16(body, 7), be16(body, 9))
            else {
                return false;
            };
            if width == 0
                || height == 0
                || width > self.limits.max_dimension
                || height > self.limits.max_dimension
            {
                return false;
            }
            if !self.objects.contains_key(&object_id)
                && self.objects.len() >= self.limits.max_objects_per_epoch
            {
                return false;
            }
            // The 24-bit length counts the 4 width/height bytes too.
            let declared = (usize::from(len_bytes[0]) << 16)
                | (usize::from(len_bytes[1]) << 8)
                | usize::from(len_bytes[2]);
            let expected_len = declared.saturating_sub(4);
            if expected_len > self.limits.max_object_bytes {
                return false;
            }
            let data = body.get(11..).unwrap_or(&[]);
            if let Some(old) = self.objects.get(&object_id) {
                self.epoch_bytes = self.epoch_bytes.saturating_sub(old.rle.len());
            }
            if !self.charge(data.len()) {
                self.objects.remove(&object_id);
                return false;
            }
            self.objects.insert(
                object_id,
                Object {
                    version,
                    width,
                    height,
                    expected_len,
                    rle: data.to_vec(),
                    complete: last,
                },
            );
        } else {
            let data = body.get(4..).unwrap_or(&[]);
            let Some(object) = self.objects.get(&object_id) else {
                return false;
            };
            if object.complete || object.version != version {
                return false;
            }
            // A continuation may not grow an object past its declared length
            // (plus one segment's slack for encoders that miscount), nor past
            // the per-object bound.
            let grown = object.rle.len().saturating_add(data.len());
            if grown > object.expected_len.saturating_add(usize::from(u16::MAX))
                || grown > self.limits.max_object_bytes
                || !self.charge(data.len())
            {
                return false;
            }
            let object = self.objects.get_mut(&object_id).expect("checked above");
            object.rle.extend_from_slice(data);
            object.complete = last;
        }
        true
    }

    fn charge(&mut self, bytes: usize) -> bool {
        let total = self.epoch_bytes.saturating_add(bytes);
        if total > self.limits.max_epoch_bytes {
            return false;
        }
        self.epoch_bytes = total;
        true
    }

    fn on_end<E>(
        &mut self,
        shown: &mut Pending<'_>,
        sink: &mut impl FnMut(Event) -> Result<(), E>,
    ) -> Result<bool, StreamError<E>> {
        let Some(composition) = self.pending.take() else {
            return Ok(false);
        };
        self.stats.display_sets += 1;
        let start_ms = pts_to_ms(composition.pts);
        let key: ShownKey = composition
            .objects
            .iter()
            .map(|c| {
                let version = self.objects.get(&c.object_id).map_or(0, |o| o.version);
                (c.object_id, version, c.x, c.y, c.crop)
            })
            .collect();

        if shown.shown.is_some()
            && !composition.epoch_start
            && !key.is_empty()
            && self.shown_key.as_ref() == Some(&key)
        {
            // Same objects, new palette (a fade): one cue, keep the inkiest
            // bitmap. A palette that leaves nothing to see ends the cue.
            self.stats.merged_display_sets += 1;
            match self.composite(&composition) {
                Ok((_, bitmap)) if bitmap.ink() == 0 => shown.close(start_ms, sink)?,
                Ok(((x, y), bitmap)) => {
                    if let Some(event) = shown.shown.as_mut()
                        && bitmap.ink() > event.bitmap.ink()
                    {
                        event.x = x;
                        event.y = y;
                        event.bitmap = bitmap;
                    }
                }
                Err(refusal) => self.stats.last_refusal = Some(refusal),
            }
            return Ok(true);
        }
        // Any other display set ends the one on screen.
        shown.close(start_ms, sink)?;
        self.shown_key = None;
        if composition.objects.is_empty() {
            return Ok(true);
        }
        match self.composite(&composition) {
            Ok(((x, y), bitmap)) if bitmap.ink() > 0 => {
                shown.show(Event {
                    start_ms,
                    end_ms: None,
                    x,
                    y,
                    forced: composition.objects.iter().any(|o| o.forced),
                    bitmap,
                })?;
                self.shown_key = Some(key);
            }
            Ok(_) => self.stats.skipped_display_sets += 1,
            Err(refusal) => {
                self.stats.skipped_display_sets += 1;
                self.stats.last_refusal = Some(refusal);
            }
        }
        Ok(true)
    }

    /// Composite every referenced object onto one canvas covering their union.
    ///
    /// An object is as high as the rows its data holds, not as it states, so
    /// the canvas is only made for rows that are there.
    fn composite(&self, composition: &Composition) -> Result<((u16, u16), Bitmap), PictureRefusal> {
        let palette = self
            .palettes
            .get(&composition.palette_id)
            .ok_or(PictureRefusal::NoPalette)?;
        let mut placed = Vec::new();
        for c in &composition.objects {
            let object = self
                .objects
                .get(&c.object_id)
                .filter(|object| object.complete)
                .ok_or(PictureRefusal::NoObject)?;
            let rows = rle_rows(object, self.limits)?;
            let (cx, cy, cw, ch) = c.crop.unwrap_or((0, 0, object.width, object.height));
            let cx = cx.min(object.width);
            let cy = cy.min(rows);
            let cw = cw.min(object.width - cx);
            let ch = ch.min(rows - cy);
            if cw == 0 || ch == 0 {
                continue;
            }
            placed.push((c.x, c.y, cx, cy, cw, ch, object, rows));
        }
        let nothing = PictureRefusal::NothingPlaced;
        let left = placed.iter().map(|p| p.0).min().ok_or(nothing)?;
        let top = placed.iter().map(|p| p.1).min().ok_or(nothing)?;
        let right = placed
            .iter()
            .map(|p| usize::from(p.0) + usize::from(p.4))
            .max()
            .ok_or(nothing)?;
        let bottom = placed
            .iter()
            .map(|p| usize::from(p.1) + usize::from(p.5))
            .max()
            .ok_or(nothing)?;
        let width = right - usize::from(left);
        let height = bottom - usize::from(top);
        crate::check_pixels(width, height, self.limits)?;
        let mut pixels = vec![255u8; width * height];
        let mut lumas = vec![0u8; width * height];
        let mut alphas = vec![0u8; width * height];
        for (x, y, cx, cy, cw, ch, object, rows) in placed {
            let indices = rle_decode(object, usize::from(rows))?;
            let object_width = usize::from(object.width);
            let dx = usize::from(x - left);
            let dy = usize::from(y - top);
            for row in 0..usize::from(ch) {
                let src_row = (usize::from(cy) + row) * object_width;
                let dst_row = (dy + row) * width + dx;
                for col in 0..usize::from(cw) {
                    let index = indices[src_row + usize::from(cx) + col];
                    let (luma, alpha) = palette[usize::from(index)];
                    let value = ink_value(luma, alpha);
                    let dst = &mut pixels[dst_row + col];
                    *dst = (*dst).min(value);
                    if alpha > alphas[dst_row + col] {
                        alphas[dst_row + col] = alpha;
                        lumas[dst_row + col] = full_luma(luma);
                    }
                }
            }
        }
        Ok((
            (left, top),
            Bitmap {
                width,
                height,
                pixels: crate::choose_ink(width, height, &lumas, &alphas, pixels),
            },
        ))
    }
}

/// Limited-range luma composited over black, then inverted: a bright fill
/// becomes dark ink, a dark outline and the transparent background become
/// white.
fn ink_value(luma: u8, alpha: u8) -> u8 {
    let shown = u32::from(full_luma(luma)) * u32::from(alpha) / 255;
    255 - shown as u8
}

/// Limited-range luma as full range.
fn full_luma(luma: u8) -> u8 {
    ((u32::from(luma.clamp(16, 235)) - 16) * 255 / 219) as u8
}

/// The rows an object's run-length data holds, at most its stated height. A
/// row counts once it is ended or has a pixel.
fn rle_rows(object: &Object, limits: &Limits) -> Result<u16, PictureRefusal> {
    let stated = usize::from(object.height);
    crate::check_pixels(usize::from(object.width), stated, limits)?;
    match walk_runs(object, |_, _, _| {})? {
        0 => Err(PictureRefusal::NoRows { stated }),
        rows => Ok(rows),
    }
}

/// The palette indices of the first `rows` rows, `width * rows` long. `rows`
/// is what [`rle_rows`] found.
fn rle_decode(object: &Object, rows: usize) -> Result<Vec<u8>, PictureRefusal> {
    let width = usize::from(object.width);
    let mut out = vec![0u8; width * rows];
    walk_runs(object, |start, len, color| {
        if let Some(run) = out.get_mut(start..start + len) {
            run.fill(color);
        }
    })?;
    Ok(out)
}

/// Pass every run of an object to `put` as its first pixel, its length and its
/// colour, clipped to the row, and return how many rows the data reached.
fn walk_runs(
    object: &Object,
    mut put: impl FnMut(usize, usize, u8),
) -> Result<u16, PictureRefusal> {
    let width = usize::from(object.width);
    let height = object.height;
    let data = &object.rle;
    let mut i = 0usize;
    let mut next = || {
        let byte = data.get(i).copied();
        i += 1;
        byte
    };
    let broken = PictureRefusal::BrokenRuns;
    let (mut x, mut y) = (0usize, 0u16);
    while y < height
        && let Some(byte) = next()
    {
        let (len, color) = if byte != 0 {
            (1, byte)
        } else {
            let flag = next().ok_or(broken)?;
            if flag == 0 {
                x = 0;
                y += 1;
                continue;
            }
            let mut len = usize::from(flag & 0x3f);
            if flag & 0x40 != 0 {
                len = (len << 8) | usize::from(next().ok_or(broken)?);
            }
            let color = if flag & 0x80 != 0 {
                next().ok_or(broken)?
            } else {
                0
            };
            (len, color)
        };
        let len = len.min(width - x);
        put(usize::from(y) * width + x, len, color);
        x += len;
    }
    Ok(if x > 0 { y + 1 } else { y })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn segment(kind: u8, pts: u32, body: &[u8]) -> Vec<u8> {
        let mut out = vec![b'P', b'G'];
        out.extend_from_slice(&pts.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.push(kind);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn pcs(objects: &[(u16, u16, u16)], epoch_start: bool, palette_id: u8) -> Vec<u8> {
        let mut body = vec![];
        body.extend_from_slice(&1920u16.to_be_bytes());
        body.extend_from_slice(&1080u16.to_be_bytes());
        body.push(0x10);
        body.extend_from_slice(&1u16.to_be_bytes());
        body.push(if epoch_start { 0x80 } else { 0x00 });
        body.push(0);
        body.push(palette_id);
        body.push(objects.len() as u8);
        for &(id, x, y) in objects {
            body.extend_from_slice(&id.to_be_bytes());
            body.push(0);
            body.push(0);
            body.extend_from_slice(&x.to_be_bytes());
            body.extend_from_slice(&y.to_be_bytes());
        }
        body
    }

    fn pds(palette_id: u8, entries: &[(u8, u8, u8)]) -> Vec<u8> {
        let mut body = vec![palette_id, 0];
        for &(id, y, a) in entries {
            body.extend_from_slice(&[id, y, 128, 128, a]);
        }
        body
    }

    /// An object whose every row is `width` pixels of `color`.
    fn ods(id: u16, width: u16, height: u16, color: u8) -> Vec<u8> {
        let mut rle = vec![];
        for _ in 0..height {
            rle.extend_from_slice(&[0, 0xC0 | (width >> 8) as u8, width as u8, color]);
            rle.extend_from_slice(&[0, 0]);
        }
        let mut body = id.to_be_bytes().to_vec();
        body.push(0);
        body.push(0xC0);
        let len = rle.len() + 4;
        body.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        body.extend_from_slice(&width.to_be_bytes());
        body.extend_from_slice(&height.to_be_bytes());
        body.extend_from_slice(&rle);
        body
    }

    pub(crate) fn shown(pts: u32, color: u8, width: u16) -> Vec<u8> {
        let mut out = segment(SEG_PCS, pts, &pcs(&[(0, 100, 900)], true, 0));
        out.extend(segment(SEG_WDS, pts, &[0]));
        out.extend(segment(
            SEG_PDS,
            pts,
            &pds(0, &[(1, 235, 255), (2, 16, 255)]),
        ));
        out.extend(segment(SEG_ODS, pts, &ods(0, width, 4, color)));
        out.extend(segment(SEG_END, pts, &[]));
        out
    }

    pub(crate) fn cleared(pts: u32) -> Vec<u8> {
        let mut out = segment(SEG_PCS, pts, &pcs(&[], false, 0));
        out.extend(segment(SEG_END, pts, &[]));
        out
    }

    fn collect(stream: &[u8], limits: &Limits) -> Result<(Vec<Event>, Stats), DecodeError> {
        let mut events = Vec::new();
        let stats = decode(stream, limits, |event| {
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
    fn a_shown_and_cleared_display_set_is_one_timed_event() {
        let mut stream = shown(90_000, 1, 8);
        stream.extend(cleared(270_000));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_ms, 1000);
        assert_eq!(events[0].end_ms, Some(3000));
        assert_eq!((events[0].x, events[0].y), (100, 900));
        assert_eq!((events[0].bitmap.width, events[0].bitmap.height), (8, 4));
        // White fill is ink.
        assert!(events[0].bitmap.pixels.iter().all(|&p| p == 0));
        assert_eq!(stats.display_sets, 2);
        assert_eq!(stats.bytes, stream.len() as u64);
    }

    #[test]
    fn each_event_reaches_the_sink_before_the_stream_ends() {
        let mut stream = shown(0, 1, 8);
        stream.extend(cleared(90_000));
        let first_len = stream.len();
        stream.extend(shown(180_000, 1, 8));
        stream.extend(cleared(270_000));
        // The reader records how far it had read when each event arrived.
        struct Tracking<'a> {
            data: &'a [u8],
            at: std::rc::Rc<std::cell::Cell<usize>>,
        }
        impl Read for Tracking<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let at = self.at.get();
                let n = buf.len().min(self.data.len() - at).min(7);
                buf[..n].copy_from_slice(&self.data[at..at + n]);
                self.at.set(at + n);
                Ok(n)
            }
        }
        let at = std::rc::Rc::new(std::cell::Cell::new(0));
        let reader = Tracking {
            data: &stream,
            at: at.clone(),
        };
        let mut seen = Vec::new();
        decode(reader, &Limits::default(), |_| {
            seen.push(at.get());
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0] <= first_len, "first event waited for {}", seen[0]);
    }

    #[test]
    fn a_picture_of_one_dark_colour_is_text() {
        let mut stream = shown(0, 2, 8);
        stream.extend(cleared(90_000));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].bitmap.pixels.iter().all(|&p| p == 0));
        assert_eq!(stats.skipped_display_sets, 0);
    }

    #[test]
    fn a_following_composition_ends_the_previous_event() {
        let mut stream = shown(0, 1, 8);
        stream.extend(shown(45_000, 1, 16));
        stream.extend(cleared(90_000));
        let (events, _) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].end_ms, Some(500));
        assert_eq!(events[1].start_ms, 500);
        assert_eq!(events[1].end_ms, Some(1000));
    }

    #[test]
    fn a_palette_only_update_merges_into_the_shown_event() {
        let mut stream = shown(0, 1, 8);
        stream.extend(segment(SEG_PCS, 9_000, &pcs(&[(0, 100, 900)], false, 0)));
        stream.extend(segment(SEG_PDS, 9_000, &pds(0, &[(1, 235, 128)])));
        stream.extend(segment(SEG_END, 9_000, &[]));
        stream.extend(cleared(90_000));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].end_ms, Some(1000));
        assert_eq!(stats.merged_display_sets, 1);
    }

    #[test]
    fn a_palette_that_hides_the_picture_ends_its_event() {
        let mut stream = shown(0, 1, 8);
        stream.extend(segment(SEG_PCS, 9_000, &pcs(&[(0, 100, 900)], false, 0)));
        stream.extend(segment(SEG_PDS, 9_000, &pds(0, &[(1, 235, 0)])));
        stream.extend(segment(SEG_END, 9_000, &[]));
        stream.extend(cleared(90_000));
        let (events, _) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].end_ms, Some(100));
        assert!(events[0].bitmap.ink() > 0);
    }

    #[test]
    fn an_uncleared_last_event_has_no_end() {
        let (events, _) = collect(&shown(0, 1, 8), &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].end_ms, None);
    }

    #[test]
    fn short_runs_and_literal_pixels_decode() {
        let object = Object {
            version: 0,
            width: 8,
            height: 1,
            expected_len: 0,
            rle: vec![1, 1, 0, 3, 0, 0x83, 1, 0, 0],
            complete: true,
        };
        let out = rle_decode(&object, 1).unwrap();
        assert_eq!(rle_rows(&object, &Limits::default()), Ok(1));
        assert_eq!(out, vec![1, 1, 0, 0, 0, 1, 1, 1]);
    }

    #[test]
    fn overlong_runs_are_clipped_to_the_row() {
        let object = Object {
            version: 0,
            width: 4,
            height: 2,
            expected_len: 0,
            rle: vec![0, 0xFF, 0xFF, 7, 0, 0, 0, 0xC0, 0x10, 9],
            complete: true,
        };
        let out = rle_decode(&object, 2).unwrap();
        assert_eq!(rle_rows(&object, &Limits::default()), Ok(2));
        assert_eq!(out, vec![7, 7, 7, 7, 9, 9, 9, 9]);
    }

    /// Where a picture of `width` x `height` with the run-length data `rle` is
    /// shown at the top left.
    fn stated(width: u16, height: u16, rle: &[u8]) -> Vec<u8> {
        let mut body = vec![0, 0, 0, 0xC0];
        let len = rle.len() + 4;
        body.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        body.extend_from_slice(&width.to_be_bytes());
        body.extend_from_slice(&height.to_be_bytes());
        body.extend_from_slice(rle);
        let mut out = segment(SEG_PCS, 0, &pcs(&[(0, 0, 0)], true, 0));
        out.extend(segment(SEG_PDS, 0, &pds(0, &[(1, 235, 255)])));
        out.extend(segment(SEG_ODS, 0, &body));
        out.extend(segment(SEG_END, 0, &[]));
        out
    }

    #[test]
    fn a_tiny_object_gives_only_the_rows_it_has() {
        // Two rows of data under the largest size that is let through.
        let row = [0, 0xDF, 0xFF, 1, 0, 0];
        let stream = stated(8192, 2048, &row.repeat(2));
        let (events, stats) = collect(&stream, &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        let bitmap = &events[0].bitmap;
        assert_eq!((bitmap.width, bitmap.height), (8192, 2));
        assert!(bitmap.pixels[..8191].iter().all(|&p| p == 0));
        assert_eq!(stats.last_refusal, None);
    }

    #[test]
    #[ignore = "reports a measurement"]
    fn measure_a_tiny_object() {
        let stream = stated(8192, 2048, &[0, 0xDF, 0xFF, 1, 0, 0].repeat(2));
        let (result, peak, _) =
            scryer_plugin_measure::measure_once(|| collect(&stream, &Limits::default()));
        assert_eq!(result.unwrap().0.len(), 1);
        println!("a tiny object of {} B: peak_heap={peak} B", stream.len());
    }

    #[test]
    fn a_large_picture_keeps_every_pixel() {
        // Each row: 960 pixels of white, 960 of nothing.
        let row = [0, 0xC3, 0xC0, 1, 0, 0x43, 0xC0, 0, 0];
        let (events, _) =
            collect(&stated(1920, 1080, &row.repeat(1080)), &Limits::default()).unwrap();
        assert_eq!(events.len(), 1);
        let bitmap = &events[0].bitmap;
        assert_eq!((bitmap.width, bitmap.height), (1920, 1080));
        assert_eq!(bitmap.pixels.len(), 1920 * 1080);
        for (at, &pixel) in bitmap.pixels.iter().enumerate() {
            assert_eq!(pixel, if at % 1920 < 960 { 0 } else { 255 }, "pixel {at}");
        }
    }

    #[test]
    fn blank_rows_between_text_are_kept() {
        // Rows: white, blank, white, and a blank last one without its end.
        let rle = [0, 0x84, 1, 0, 0, 0, 0, 0, 0x84, 1, 0, 0, 0, 4];
        let (events, _) = collect(&stated(4, 4, &rle), &Limits::default()).unwrap();
        let (ink, blank) = ([0u8; 4], [255u8; 4]);
        assert_eq!(events[0].bitmap.height, 4);
        assert_eq!(events[0].bitmap.pixels, [ink, blank, ink, blank].concat());
    }

    #[test]
    fn a_refused_picture_states_why() {
        let max = Limits::default().max_canvas_pixels;
        for (stream, refusal) in [
            (
                stated(8192, 2048, &[]),
                PictureRefusal::NoRows { stated: 2048 },
            ),
            (stated(8, 2, &[0, 0xC0]), PictureRefusal::BrokenRuns),
            (
                stated(8192, 2049, &[0, 0]),
                PictureRefusal::TooLarge {
                    pixels: 8192 * 2049,
                    max,
                },
            ),
        ] {
            let (events, stats) = collect(&stream, &Limits::default()).unwrap();
            assert!(events.is_empty());
            assert_eq!(stats.skipped_display_sets, 1);
            assert_eq!(stats.last_refusal, Some(refusal));
        }
    }

    #[test]
    fn truncation_at_every_byte_never_panics() {
        let mut stream = shown(0, 1, 8);
        stream.extend(shown(45_000, 1, 16));
        stream.extend(cleared(90_000));
        for cut in 0..stream.len() {
            let _ = collect(&stream[..cut], &Limits::default());
        }
    }

    #[test]
    fn corrupting_every_byte_never_panics() {
        let mut stream = shown(0, 1, 8);
        stream.extend(cleared(90_000));
        for at in 0..stream.len() {
            for value in [0u8, 0x40, 0x80, 0xC0, 0xFF] {
                let mut copy = stream.clone();
                copy[at] = value;
                let _ = collect(&copy, &Limits::default());
            }
        }
    }

    #[test]
    fn oversized_objects_are_refused() {
        let limits = Limits {
            max_dimension: 4,
            ..Limits::default()
        };
        let mut stream = shown(0, 1, 8);
        stream.extend(cleared(90_000));
        let (events, stats) = collect(&stream, &limits).unwrap();
        assert!(events.is_empty());
        assert!(stats.malformed > 0);
    }

    #[test]
    fn object_bytes_are_bounded() {
        let limits = Limits {
            max_object_bytes: 8,
            ..Limits::default()
        };
        let mut stream = shown(0, 1, 8);
        stream.extend(cleared(90_000));
        let (events, stats) = collect(&stream, &limits).unwrap();
        assert!(events.is_empty());
        assert!(stats.malformed > 0);
    }

    #[test]
    fn bad_magic_is_an_error_and_oversized_input_is_refused() {
        assert_eq!(
            collect(b"XX00000000000", &Limits::default()),
            Err(DecodeError::BadMagic { offset: 0 })
        );
        let limits = Limits {
            max_input_bytes: 20,
            ..Limits::default()
        };
        let stream = shown(0, 1, 8);
        assert!(matches!(
            collect(&stream, &limits),
            Err(DecodeError::InputTooLarge { max: 20 })
        ));
    }

    #[test]
    fn event_count_is_bounded() {
        let limits = Limits {
            max_events: 1,
            ..Limits::default()
        };
        let mut stream = shown(0, 1, 8);
        stream.extend(shown(45_000, 1, 16));
        assert_eq!(
            collect(&stream, &limits),
            Err(DecodeError::TooManyEvents { max: 1 })
        );
    }

    #[test]
    fn a_sink_error_stops_decoding() {
        let mut stream = shown(0, 1, 8);
        stream.extend(cleared(90_000));
        stream.extend(shown(180_000, 1, 8));
        let mut calls = 0;
        let result = decode(&stream[..], &Limits::default(), |_| {
            calls += 1;
            Err("stop")
        });
        assert_eq!(result, Err(StreamError::Sink("stop")));
        assert_eq!(calls, 1);
    }
}
