//! The two regular-expression engines and their limits, shared by `build.rs`
//! (which proves every rule compiles) and the library (which runs them).
//!
//! A pattern the `regex` crate can express runs there, in linear time. One
//! that needs lookaround runs on `fancy-regex`, whose backtracking is capped:
//! a match that hits the cap is an error, and the rule is skipped for that
//! cue.

use std::fmt;

/// Longest pattern accepted, in bytes.
pub const MAX_PATTERN_BYTES: usize = 2048;
/// Compiled program size cap for either engine, in bytes.
pub const MAX_PROGRAM_BYTES: usize = 1 << 20;
/// Backtracking steps `fancy-regex` may take for one search.
pub const BACKTRACK_LIMIT: usize = 100_000;

pub enum Compiled {
    Plain(regex::Regex),
    Fancy(fancy_regex::Regex),
}

#[derive(Debug)]
pub enum CompileError {
    TooLong(usize),
    Invalid(String),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong(len) => write!(f, "pattern is {len} bytes, over {MAX_PATTERN_BYTES}"),
            Self::Invalid(e) => f.write_str(e),
        }
    }
}

/// Compile on the `regex` crate, else on `fancy-regex`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn compile(pattern: &str) -> Result<Compiled, CompileError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(CompileError::TooLong(pattern.len()));
    }
    if let Ok(plain) = plain(pattern) {
        return Ok(Compiled::Plain(plain));
    }
    fancy(pattern).map(Compiled::Fancy)
}

pub fn plain(pattern: &str) -> Result<regex::Regex, CompileError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(CompileError::TooLong(pattern.len()));
    }
    regex::RegexBuilder::new(pattern)
        .size_limit(MAX_PROGRAM_BYTES)
        .build()
        .map_err(|e| CompileError::Invalid(e.to_string()))
}

pub fn fancy(pattern: &str) -> Result<fancy_regex::Regex, CompileError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(CompileError::TooLong(pattern.len()));
    }
    fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(BACKTRACK_LIMIT)
        .delegate_size_limit(MAX_PROGRAM_BYTES)
        .build()
        .map_err(|e| CompileError::Invalid(e.to_string()))
}
