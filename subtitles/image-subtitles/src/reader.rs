//! A byte-counting reader that refuses to read past the input bound.

use std::io::{self, Read};

use crate::DecodeError;

pub(crate) struct Counted<R> {
    inner: R,
    pub(crate) offset: u64,
    max: u64,
}

/// What a fixed-size read found.
pub(crate) enum Fill {
    /// The buffer is full.
    Full,
    /// The stream ended before the first byte.
    Eof,
    /// The stream ended part-way through.
    Truncated,
}

impl<R: Read> Counted<R> {
    pub(crate) fn new(inner: R, max: u64) -> Self {
        Self {
            inner,
            offset: 0,
            max,
        }
    }

    /// Fill `buf` completely, or report where the stream ended.
    pub(crate) fn fill(&mut self, buf: &mut [u8]) -> Result<Fill, DecodeError> {
        let wanted = buf.len() as u64;
        if self.offset.saturating_add(wanted) > self.max {
            // Only an error if the stream really has more bytes.
            let mut probe = [0u8; 1];
            let remaining = self.max - self.offset;
            let mut read = 0usize;
            while (read as u64) < remaining {
                match self.inner.read(&mut buf[read..remaining as usize]) {
                    Ok(0) => break,
                    Ok(n) => read += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(DecodeError::Io(error.kind())),
                }
            }
            self.offset += read as u64;
            if (read as u64) < remaining {
                return Ok(if read == 0 {
                    Fill::Eof
                } else {
                    Fill::Truncated
                });
            }
            return match self.inner.read(&mut probe) {
                Ok(0) => Ok(if read == 0 {
                    Fill::Eof
                } else {
                    Fill::Truncated
                }),
                Ok(_) => Err(DecodeError::InputTooLarge { max: self.max }),
                Err(error) => Err(DecodeError::Io(error.kind())),
            };
        }
        let mut read = 0usize;
        while read < buf.len() {
            match self.inner.read(&mut buf[read..]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(DecodeError::Io(error.kind())),
            }
        }
        self.offset += read as u64;
        Ok(if read == buf.len() {
            Fill::Full
        } else if read == 0 {
            Fill::Eof
        } else {
            Fill::Truncated
        })
    }
}
