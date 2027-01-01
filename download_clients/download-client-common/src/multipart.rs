//! The boundary of a multipart upload whose parts are not ours.

use scryer_plugin_pdk::payload::{Payload, PayloadError};
use sha1::{Digest, Sha1};

/// A boundary that no text and no byte of `file` holds: `base`, or one derived
/// from it where a part holds `base` itself. A part with the boundary in it
/// would end early, and the client would read its rest as further fields.
///
/// The derived one is a digest over all the parts, so a part cannot be written
/// to hold it; it is checked all the same. At most 33 bytes longer than `base`.
pub fn free_boundary(base: &str, texts: &[&str], file: &Payload) -> Result<String, PayloadError> {
    let mut boundary = base.to_string();
    let mut round = 0_u32;
    while is_held(boundary.as_bytes(), texts, file)? {
        boundary = format!("{base}-{}", digest(round, texts, file)?);
        round = round.wrapping_add(1);
    }
    Ok(boundary)
}

fn is_held(needle: &[u8], texts: &[&str], file: &Payload) -> Result<bool, PayloadError> {
    if texts.iter().any(|text| contains(text.as_bytes(), needle)) {
        return Ok(true);
    }
    // The end of one chunk stays in front of the next, for a boundary that
    // lies across the two.
    let mut window = Vec::new();
    for chunk in file.chunks() {
        window.extend_from_slice(&chunk?);
        if contains(&window, needle) {
            return Ok(true);
        }
        let seen = window.len().saturating_sub(needle.len().saturating_sub(1));
        window.drain(..seen);
    }
    Ok(false)
}

/// Horspool's search: an NZB can be large, and this steps over most of it.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((_, start)) = needle.split_last() else {
        return true;
    };
    let mut steps = [needle.len(); 256];
    for (index, byte) in start.iter().enumerate() {
        steps[usize::from(*byte)] = start.len() - index;
    }
    let mut at = 0;
    while let Some(window) = haystack.get(at..at + needle.len()) {
        if window == needle {
            return true;
        }
        at += steps[usize::from(window[start.len()])];
    }
    false
}

fn digest(round: u32, texts: &[&str], file: &Payload) -> Result<String, PayloadError> {
    let mut hasher = Sha1::new();
    hasher.update(round.to_be_bytes());
    for text in texts {
        hasher.update(text.as_bytes());
    }
    for chunk in file.chunks() {
        hasher.update(chunk?);
    }
    Ok(hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "base-boundary";
    /// `\r\n--base-boundary\r\nx` in base64.
    const HOSTILE: &str = "DQotLWJhc2UtYm91bmRhcnkNCng=";

    fn file(base64: String) -> Payload {
        Payload::from_base64(base64).expect("base64")
    }

    #[test]
    fn a_boundary_no_part_holds_is_kept() {
        let boundary = free_boundary(BASE, &["tv", "base-boundar"], &file("YWJj".to_string()));
        assert_eq!(boundary, Ok(BASE.to_string()));
    }

    #[test]
    fn a_file_that_holds_the_boundary_gets_another_one() {
        // At the start, and across the end of the first chunk of 256 KiB.
        for groups in [0, 87_381] {
            let file = file("AAAA".repeat(groups) + HOSTILE);
            let boundary = free_boundary(BASE, &[], &file).expect("a boundary");
            assert_eq!(boundary.len(), BASE.len() + 33);
            assert!(boundary.starts_with("base-boundary-"));
            assert_eq!(is_held(boundary.as_bytes(), &[], &file), Ok(false));
            // Sending the same upload again sends the same body.
            assert_eq!(free_boundary(BASE, &[], &file), Ok(boundary));
        }
    }

    #[test]
    fn a_text_that_holds_the_boundary_gets_another_one() {
        let file = file("YWJj".to_string());
        let first = free_boundary(BASE, &["a\r\n--base-boundary"], &file).expect("a boundary");
        assert_ne!(first, BASE);
        // Writing down the boundary another upload got does not help either.
        let text = format!("a\r\n--{first}");
        let second = free_boundary(BASE, &[&text], &file).expect("a boundary");
        assert!(!text.contains(&second));
    }
}
