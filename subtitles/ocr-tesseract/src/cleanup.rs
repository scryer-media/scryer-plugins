//! Cleanup of an SRT file that keeps everything but the changed cue text.
//!
//! Numbering, timing lines (with any position suffix), blank-line layout, the
//! byte-order mark and the line-ending style stay as they were; only the text
//! lines of cues the cleaner changed are replaced. Text that changes nothing
//! comes back byte for byte.

use image_subtitles::srt::{Cue, parse_timing};
use ocr_cleanup::Cleaner;

/// A cleaned file and how many cues changed.
pub struct Cleaned {
    pub text: String,
    pub changes: u64,
}

/// More cues than allowed.
#[derive(Debug, PartialEq, Eq)]
pub struct TooManyCues;

enum Segment<'a> {
    /// Lines that are not one timed cue, kept as they are (blank runs,
    /// blocks without a timing line).
    Raw(Vec<&'a str>),
    /// A timed cue: its lines up to and including the timing line, and the
    /// index of its entry in the cue list.
    Cue { head: Vec<&'a str>, cue: usize },
}

pub fn clean_srt(input: &str, cleaner: &Cleaner, max_cues: usize) -> Result<Cleaned, TooManyCues> {
    let (bom, body) = match input.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", input),
    };
    let newline = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let normalised = body.replace("\r\n", "\n");
    let trailing_newline = normalised.ends_with('\n');
    let lines: Vec<&str> = normalised
        .strip_suffix('\n')
        .unwrap_or(&normalised)
        .split('\n')
        .collect();

    let mut segments: Vec<Segment<'_>> = Vec::new();
    let mut cues: Vec<Cue> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim().is_empty() {
            let start = i;
            while i < lines.len() && lines[i].trim().is_empty() {
                i += 1;
            }
            segments.push(Segment::Raw(lines[start..i].to_vec()));
            continue;
        }
        let start = i;
        while i < lines.len() && !lines[i].trim().is_empty() {
            i += 1;
        }
        let block = &lines[start..i];
        // The timing line is the first or (after a number) the second line.
        let timing = block
            .iter()
            .take(2)
            .position(|line| line.contains("-->") && parse_timing(line).is_some());
        match timing {
            Some(at) => {
                if cues.len() == max_cues {
                    return Err(TooManyCues);
                }
                let (start_ms, end_ms) = parse_timing(block[at]).expect("checked");
                cues.push(Cue {
                    start_ms,
                    end_ms,
                    text: block[at + 1..].join("\n"),
                });
                segments.push(Segment::Cue {
                    head: block[..=at].to_vec(),
                    cue: cues.len() - 1,
                });
            }
            None => segments.push(Segment::Raw(block.to_vec())),
        }
    }

    let originals: Vec<String> = cues.iter().map(|c| c.text.clone()).collect();
    let changes = cleaner.clean_cues(&mut cues);
    if changes == 0 {
        return Ok(Cleaned {
            text: input.to_string(),
            changes: 0,
        });
    }

    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    for segment in &segments {
        match segment {
            Segment::Raw(raw) => out_lines.extend(raw.iter().map(|l| (*l).to_string())),
            Segment::Cue { head, cue } => {
                out_lines.extend(head.iter().map(|l| (*l).to_string()));
                let text = if cues[*cue].text == originals[*cue] {
                    &originals[*cue]
                } else {
                    &cues[*cue].text
                };
                // A blank line would end the cue early; a cue the cleaner
                // emptied keeps no text line.
                out_lines.extend(
                    text.split('\n')
                        .filter(|line| !line.trim().is_empty())
                        .map(str::to_string),
                );
            }
        }
    }
    let mut text = String::with_capacity(input.len() + 64);
    text.push_str(bom);
    text.push_str(&out_lines.join(newline));
    if trailing_newline {
        text.push_str(newline);
    }
    Ok(Cleaned {
        text,
        changes: changes as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eng() -> Cleaner {
        Cleaner::for_language("eng").unwrap()
    }

    #[test]
    fn unchanged_text_comes_back_byte_for_byte() {
        let input = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000 X1:10\r\nHello.\r\n\r\n\r\n";
        let cleaned = clean_srt(input, &eng(), 10).unwrap();
        assert_eq!(cleaned.changes, 0);
        assert_eq!(cleaned.text, input);
    }

    #[test]
    fn only_changed_text_lines_are_replaced() {
        let input = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000 X1:10\r\n| know.\r\n\r\nnote\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nFine.\r\n";
        let cleaned = clean_srt(input, &eng(), 10).unwrap();
        assert_eq!(cleaned.changes, 1);
        assert_eq!(
            cleaned.text,
            "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000 X1:10\r\nI know.\r\n\r\nnote\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nFine.\r\n"
        );
    }

    #[test]
    fn cue_count_is_bounded() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\nA\n\n2\n00:00:03,000 --> 00:00:04,000\nB\n";
        assert_eq!(clean_srt(input, &eng(), 1).err(), Some(TooManyCues));
    }
}
