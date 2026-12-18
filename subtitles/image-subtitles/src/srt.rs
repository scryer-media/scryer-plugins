//! SRT writing and lenient reading.

/// One SRT cue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

/// Render cues as SRT, numbering from 1 and skipping empty text.
pub fn write(cues: &[Cue]) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for cue in cues {
        let text = cue.text.trim();
        if text.is_empty() {
            continue;
        }
        index += 1;
        out.push_str(&format!(
            "{index}\n{} --> {}\n{text}\n\n",
            timestamp(cue.start_ms),
            timestamp(cue.end_ms.max(cue.start_ms))
        ));
    }
    out
}

fn parse_timestamp(value: &str) -> Option<u64> {
    let (hms, millis) = value.trim().split_once([',', '.'])?;
    let mut parts = hms.split(':');
    let h: u64 = parts.next()?.trim().parse().ok()?;
    let m: u64 = parts.next()?.trim().parse().ok()?;
    let s: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || m >= 60 || s >= 60 || h > 1_000_000 {
        return None;
    }
    let millis = millis.trim();
    let ms: u64 = millis.get(..3).unwrap_or(millis).parse().ok()?;
    Some(((h * 60 + m) * 60 + s) * 1000 + ms)
}

/// The start and end of an SRT timing line (`00:00:01,000 --> 00:00:02,000`,
/// with anything after the end time ignored).
pub fn parse_timing(line: &str) -> Option<(u64, u64)> {
    let (start, end) = line.split_once("-->")?;
    Some((
        parse_timestamp(start)?,
        parse_timestamp(end.split_whitespace().next().unwrap_or(""))?,
    ))
}

/// Why SRT text could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// More cues than the caller allows.
    TooManyCues { max: usize },
}

/// Parse SRT leniently; blocks without a timing line are skipped. At most
/// `max_cues` cues are read.
pub fn parse(text: &str, max_cues: usize) -> Result<Vec<Cue>, ParseError> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let mut lines = block.lines().filter(|l| !l.trim().is_empty());
        let Some(mut line) = lines.next() else {
            continue;
        };
        if !line.contains("-->") {
            match lines.next() {
                Some(next) => line = next,
                None => continue,
            }
        }
        let Some((start_ms, end_ms)) = parse_timing(line) else {
            continue;
        };
        if cues.len() == max_cues {
            return Err(ParseError::TooManyCues { max: max_cues });
        }
        let body: Vec<&str> = lines.collect();
        cues.push(Cue {
            start_ms,
            end_ms,
            text: body.join("\n"),
        });
    }
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_back() {
        let cues = vec![
            Cue {
                start_ms: 1_001,
                end_ms: 3_723_004,
                text: "Line one\nLine two".into(),
            },
            Cue {
                start_ms: 5_000,
                end_ms: 6_000,
                text: "  ".into(),
            },
        ];
        let srt = write(&cues);
        assert_eq!(
            srt,
            "1\n00:00:01,001 --> 01:02:03,004\nLine one\nLine two\n\n"
        );
        assert_eq!(parse(&srt, 10).unwrap(), vec![cues[0].clone()]);
    }

    #[test]
    fn reads_crlf_bom_and_skips_broken_blocks() {
        let text = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\nA\r\n\r\n2\r\nnot a time\r\nB\r\n\r\n3\r\n00:00:03.000 --> 00:00:04.500 X:1\r\nC\r\n";
        let cues = parse(text, 10).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (3_000, 4_500));
    }

    #[test]
    fn cue_count_is_bounded() {
        let text = "1\n00:00:01,000 --> 00:00:02,000\nA\n\n2\n00:00:03,000 --> 00:00:04,000\nB\n";
        assert_eq!(parse(text, 1), Err(ParseError::TooManyCues { max: 1 }));
    }
}
