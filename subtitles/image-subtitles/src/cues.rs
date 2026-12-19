//! Text-line splitting and cue assembly.

use crate::Bitmap;
use crate::srt::Cue;

/// Split a bitmap into text lines by horizontal ink projection.
///
/// Rows with no ink separate lines; a gap shorter than `min_gap` rows is
/// bridged so a line's accents and descenders stay with it. Returns
/// `(top, bottom)` row ranges, bottom exclusive.
pub fn split_lines(bitmap: &Bitmap, min_gap: usize) -> Vec<(usize, usize)> {
    let inked: Vec<bool> = bitmap
        .pixels
        .chunks_exact(bitmap.width.max(1))
        .map(|row| row.iter().any(|&p| p < 128))
        .collect();
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut row = 0;
    while row < inked.len() {
        if !inked[row] {
            row += 1;
            continue;
        }
        let top = row;
        while row < inked.len() && inked[row] {
            row += 1;
        }
        match lines.last_mut() {
            Some(last) if top - last.1 < min_gap => last.1 = row,
            _ => lines.push((top, row)),
        }
    }
    // Drop specks (a stray dot or a thin rule) that are far shorter than text.
    let tallest = lines.iter().map(|l| l.1 - l.0).max().unwrap_or(0);
    lines.retain(|l| (l.1 - l.0) * 4 >= tallest);
    lines
}

/// A horizontal band of a bitmap, cropped to its inked columns and padded.
pub fn crop_band(bitmap: &Bitmap, top: usize, bottom: usize, pad: usize) -> Bitmap {
    let width = bitmap.width;
    let rows = &bitmap.pixels[top * width..bottom * width];
    let mut left = width;
    let mut right = 0;
    for row in rows.chunks_exact(width.max(1)) {
        if let Some(first) = row.iter().position(|&p| p < 128) {
            left = left.min(first);
            right = right.max(row.iter().rposition(|&p| p < 128).unwrap_or(first) + 1);
        }
    }
    if left >= right {
        left = 0;
        right = width;
    }
    let band_width = right - left;
    let mut pixels = Vec::with_capacity(band_width * (bottom - top));
    for row in rows.chunks_exact(width.max(1)) {
        pixels.extend_from_slice(&row[left..right]);
    }
    Bitmap {
        width: band_width,
        height: bottom - top,
        pixels,
    }
    .padded(pad)
}

/// Collapse runs of whitespace within each line and drop empty lines.
pub fn normalise(text: &str) -> String {
    text.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds cues one recognised event at a time.
///
/// Empty text is dropped. A cue whose text equals the previous one and that
/// starts within 40 ms of its end extends it instead of repeating it.
pub struct CueAssembler {
    default_duration_ms: u64,
    max_text_chars: usize,
    cues: Vec<Cue>,
}

impl CueAssembler {
    /// `default_duration_ms` ends an event the stream never cleared;
    /// `max_text_chars` truncates a cue's text.
    pub fn new(default_duration_ms: u64, max_text_chars: usize) -> Self {
        Self {
            default_duration_ms,
            max_text_chars,
            cues: Vec::new(),
        }
    }

    pub fn push(&mut self, start_ms: u64, end_ms: Option<u64>, text: &str) {
        let mut text = normalise(text);
        if let Some((cut, _)) = text.char_indices().nth(self.max_text_chars) {
            text.truncate(cut);
        }
        if text.is_empty() {
            return;
        }
        let end_ms = end_ms.unwrap_or(start_ms.saturating_add(self.default_duration_ms));
        if let Some(last) = self.cues.last_mut()
            && last.text == text
            && last.end_ms >= start_ms.saturating_sub(40)
        {
            last.end_ms = last.end_ms.max(end_ms);
            return;
        }
        self.cues.push(Cue {
            start_ms,
            end_ms,
            text,
        });
    }

    pub fn len(&self) -> usize {
        self.cues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }

    pub fn finish(self) -> Vec<Cue> {
        self.cues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(rows: &[&str]) -> Bitmap {
        let width = rows[0].len();
        let pixels = rows
            .iter()
            .flat_map(|r| r.bytes().map(|b| if b == b'#' { 0 } else { 255 }))
            .collect();
        Bitmap {
            width,
            height: rows.len(),
            pixels,
        }
    }

    #[test]
    fn splits_two_lines_and_bridges_small_gaps() {
        let b = bitmap(&[
            "....", ".##.", "....", ".##.", ".##.", "....", "....", "....", "#..#", "#..#", "#..#",
        ]);
        assert_eq!(split_lines(&b, 2), vec![(1, 5), (8, 11)]);
    }

    #[test]
    fn crops_to_ink_and_pads() {
        let b = bitmap(&["......", "..##..", "......"]);
        let band = crop_band(&b, 1, 2, 1);
        assert_eq!((band.width, band.height), (4, 3));
        assert_eq!(band.pixels.iter().filter(|&&p| p == 0).count(), 2);
    }

    #[test]
    fn identical_touching_cues_merge_and_empty_text_is_dropped() {
        let mut cues = CueAssembler::new(3000, 100);
        cues.push(0, Some(1000), " Hi  there ");
        cues.push(1000, Some(2000), "Hi there");
        cues.push(2500, None, " \n ");
        cues.push(5000, None, "Hi there");
        let cues = cues.finish();
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (0, 2000));
        assert_eq!(cues[0].text, "Hi there");
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (5000, 8000));
    }

    #[test]
    fn long_text_is_truncated_on_a_character_boundary() {
        let mut cues = CueAssembler::new(1000, 3);
        cues.push(0, None, "éééé");
        assert_eq!(cues.finish()[0].text, "ééé");
    }
}
