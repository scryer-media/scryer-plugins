// The narrow C surface the Rust side calls. No exceptions cross it (the
// library is built with -fno-exceptions); every call reports failure by its
// return value.

#include <cstddef>
#include <cstdint>

#include <tesseract/baseapi.h>

#include <allheaders.h>

extern "C" {

// Load an in-memory traineddata for `language`. Returns null on failure.
__attribute__((visibility("default"))) void *scryer_tess_new(const uint8_t *data, size_t len,
                                                            const char *language) {
  if (data == nullptr || len == 0 || len > static_cast<size_t>(INT32_MAX)) {
    return nullptr;
  }
  // Leptonica reports to stderr, which reaches the host's log: the codecs
  // it lacks here (TIFF for Tesseract's debug font) are expected to fail.
  setMsgSeverity(L_SEVERITY_NONE);
  auto *api = new tesseract::TessBaseAPI();
  if (api->Init(reinterpret_cast<const char *>(data), static_cast<int>(len), language,
                tesseract::OEM_LSTM_ONLY, nullptr, 0, nullptr, nullptr, false,
                nullptr) != 0) {
    delete api;
    return nullptr;
  }
  // One subtitle line or block per image.
  api->SetPageSegMode(tesseract::PSM_SINGLE_BLOCK);
  // Keep Tesseract's diagnostics off stderr.
  api->SetVariable("debug_file", "/dev/null");
  return api;
}

// Recognise an 8-bit grayscale image (dark text on a light background).
// Returns a UTF-8 string the caller frees with scryer_tess_free_text, or null.
__attribute__((visibility("default"))) char *scryer_tess_recognise(void *handle,
                                                                  const uint8_t *pixels,
                                                                  int width, int height) {
  if (handle == nullptr || pixels == nullptr || width <= 0 || height <= 0) {
    return nullptr;
  }
  auto *api = static_cast<tesseract::TessBaseAPI *>(handle);
  api->SetImage(pixels, width, height, 1, width);
  api->SetSourceResolution(300);
  char *text = api->GetUTF8Text();
  api->Clear();
  return text;
}

__attribute__((visibility("default"))) void scryer_tess_free_text(char *text) {
  delete[] text;
}

__attribute__((visibility("default"))) void scryer_tess_delete(void *handle) {
  if (handle == nullptr) {
    return;
  }
  auto *api = static_cast<tesseract::TessBaseAPI *>(handle);
  api->End();
  delete api;
}
}
