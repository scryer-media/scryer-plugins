//! Bytes as a JSON array of numbers, sized before they are written.

/// Each byte's digits and the comma after them, and how many bytes that is.
const NUMBERS: [([u8; 4], u8); 256] = {
    let mut numbers = [([b','; 4], 0); 256];
    let mut value = 0;
    while value < 256 {
        let mut at = 0;
        if value >= 100 {
            numbers[value].0[at] = b'0' + (value / 100) as u8;
            at += 1;
        }
        if value >= 10 {
            numbers[value].0[at] = b'0' + (value / 10 % 10) as u8;
            at += 1;
        }
        numbers[value].0[at] = b'0' + (value % 10) as u8;
        numbers[value].1 = at as u8 + 2;
        value += 1;
    }
    numbers
};

/// How many bytes [`push_byte_array`] appends, or `None` when that does not
/// fit in memory at all.
pub(crate) fn byte_array_len(bytes: &[u8]) -> Option<usize> {
    let numbers = bytes.iter().try_fold(0usize, |total, byte| {
        total.checked_add(usize::from(NUMBERS[usize::from(*byte)].1))
    })?;
    // The brackets, less the comma the last number does not have.
    numbers.checked_add(if bytes.is_empty() { 2 } else { 1 })
}

/// Append `bytes` as `[1,2,3]`. Room for [`byte_array_len`] is enough.
pub(crate) fn push_byte_array(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'[');
    if let Some((last, rest)) = bytes.split_last() {
        for byte in rest {
            let (text, len) = &NUMBERS[usize::from(*byte)];
            out.extend_from_slice(&text[..usize::from(*len)]);
        }
        let (text, len) = &NUMBERS[usize::from(*last)];
        out.extend_from_slice(&text[..usize::from(*len) - 1]);
    }
    out.push(b']');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(bytes: &[u8]) -> String {
        let mut out = Vec::new();
        push_byte_array(&mut out, bytes);
        assert_eq!(byte_array_len(bytes), Some(out.len()));
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn numbers_of_every_width_are_written() {
        assert_eq!(written(&[]), "[]");
        assert_eq!(written(&[0]), "[0]");
        assert_eq!(written(&[255]), "[255]");
        assert_eq!(
            written(&[0, 9, 10, 99, 100, 101, 199, 200, 255]),
            "[0,9,10,99,100,101,199,200,255]"
        );
    }

    #[test]
    fn every_byte_value_reads_as_its_number() {
        let all: Vec<u8> = (0..=255).collect();
        let expected: Vec<String> = all.iter().map(u8::to_string).collect();
        assert_eq!(written(&all), format!("[{}]", expected.join(",")));
    }
}
