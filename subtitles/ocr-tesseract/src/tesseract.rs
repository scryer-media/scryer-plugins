//! The Tesseract recogniser behind the C++ bridge.
//!
//! Only the `wasm32-wasi*` build links Tesseract. On any other target (native
//! `cargo test` and `cargo clippy`) the recogniser is a stub that fails to
//! initialise.

use image_subtitles::Bitmap;

#[cfg(target_os = "wasi")]
mod ffi {
    use core::ffi::{c_char, c_void};

    unsafe extern "C" {
        pub fn scryer_tess_new(data: *const u8, len: usize, language: *const c_char)
        -> *mut c_void;
        pub fn scryer_tess_recognise(
            handle: *mut c_void,
            pixels: *const u8,
            width: i32,
            height: i32,
        ) -> *mut c_char;
        pub fn scryer_tess_free_text(text: *mut c_char);
        pub fn scryer_tess_delete(handle: *mut c_void);
    }
}

/// One initialised `TessBaseAPI`.
pub struct Tesseract(#[cfg_attr(not(target_os = "wasi"), allow(dead_code))] *mut core::ffi::c_void);

impl Tesseract {
    /// Load a traineddata model held in memory. Tesseract copies what it needs.
    #[cfg(target_os = "wasi")]
    pub fn new(traineddata: &[u8], language: &core::ffi::CStr) -> Result<Self, String> {
        // SAFETY: the pointer and length describe `traineddata`, which
        // outlives the call; `language` is NUL-terminated.
        let handle = unsafe {
            ffi::scryer_tess_new(traineddata.as_ptr(), traineddata.len(), language.as_ptr())
        };
        if handle.is_null() {
            return Err("Tesseract could not load the recognition model".to_string());
        }
        Ok(Self(handle))
    }

    #[cfg(not(target_os = "wasi"))]
    pub fn new(_traineddata: &[u8], _language: &core::ffi::CStr) -> Result<Self, String> {
        Err("Tesseract is only built into the wasm32-wasi component".to_string())
    }

    /// Recognise one grayscale bitmap; empty text when Tesseract finds none.
    pub fn recognise(&self, bitmap: &Bitmap) -> Result<String, String> {
        let width = i32::try_from(bitmap.width).map_err(|_| "bitmap too wide".to_string())?;
        let height = i32::try_from(bitmap.height).map_err(|_| "bitmap too tall".to_string())?;
        if bitmap.pixels.len() != bitmap.width * bitmap.height {
            return Err("bitmap size mismatch".to_string());
        }
        self.recognise_raw(&bitmap.pixels, width, height)
    }

    #[cfg(target_os = "wasi")]
    fn recognise_raw(&self, pixels: &[u8], width: i32, height: i32) -> Result<String, String> {
        // SAFETY: `pixels` holds width*height bytes and outlives the call.
        let text = unsafe { ffi::scryer_tess_recognise(self.0, pixels.as_ptr(), width, height) };
        if text.is_null() {
            return Ok(String::new());
        }
        // SAFETY: a NUL-terminated string Tesseract allocated; freed once.
        let out = unsafe { core::ffi::CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
        unsafe { ffi::scryer_tess_free_text(text) };
        Ok(out)
    }

    #[cfg(not(target_os = "wasi"))]
    fn recognise_raw(&self, _pixels: &[u8], _width: i32, _height: i32) -> Result<String, String> {
        Err("Tesseract is only built into the wasm32-wasi component".to_string())
    }
}

impl Drop for Tesseract {
    fn drop(&mut self) {
        // SAFETY: created by scryer_tess_new and dropped once.
        #[cfg(target_os = "wasi")]
        unsafe {
            ffi::scryer_tess_delete(self.0)
        }
    }
}
