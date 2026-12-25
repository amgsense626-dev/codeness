//! Image analysis and the resize/re-encode policy for the
//! `src/utils/imageResizer.ts` subsystem.
//!
//! The lower half of this module is codec-free: magic-byte format detection,
//! header-only dimension reading, the resize/clamp arithmetic, the model-facing
//! metadata text, and the error classification/fallback that runs when the
//! native image processor is unavailable. Every behaviour there is pinned to the
//! TypeScript original and verifiable without a native image library.
//!
//! The pixel work itself — `maybeResizeAndDownsampleImageBuffer`,
//! `compressImageBuffer`, `compressImageBufferWithTokenLimit`,
//! `maybeResizeAndDownsampleImageBlock` — is ported as the *policy* around an
//! injected [`ImageCodec`]: which encode is attempted, in what order, at what
//! geometry and quality, and which result is accepted. See that trait's section
//! for why the split is drawn there.
//!
//! [`NativeImageCodec`] is the production implementation, backed by the `image`
//! crate. Sharp parity caveat: legacy runs sharp/libvips and the bytes are not
//! identical. The concrete divergences (resampling kernel, JPEG quality tables
//! and chroma subsampling, PNG palette reduction, lossless WebP, first-frame
//! GIF, dropped metadata) are documented at [`NativeImageCodec`] and pinned by
//! the `native_codec_*` tests rather than assumed.

use std::borrow::Cow;
use std::fs::File;
use std::io::{Cursor, Read};

use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits};

// ---------------------------------------------------------------------------
// limits — `src/constants/apiLimits.ts`
// ---------------------------------------------------------------------------

/// `API_IMAGE_MAX_BASE64_SIZE` — the base64 string length the API rejects above.
pub const API_IMAGE_MAX_BASE64_SIZE: usize = 5 * 1024 * 1024;

/// `IMAGE_TARGET_RAW_SIZE` — raw bytes that stay under the base64 cap (4/3).
pub const IMAGE_TARGET_RAW_SIZE: usize = API_IMAGE_MAX_BASE64_SIZE * 3 / 4;

/// `IMAGE_MAX_WIDTH` — client-side cap, deliberately above the API's 1568px.
pub const IMAGE_MAX_WIDTH: u32 = 2000;

/// `IMAGE_MAX_HEIGHT` — see `IMAGE_MAX_WIDTH`.
pub const IMAGE_MAX_HEIGHT: u32 = 2000;

/// Maximum source file size accepted by the production path-based image reader.
/// This is intentionally larger than the final API image budget so ordinary
/// high-quality images can still be recompressed, while bounding source copies.
pub const MAX_IMAGE_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum decoded source pixel count. Images larger than this are rejected
/// before the codec allocates a full pixel buffer.
pub const MAX_IMAGE_DECODED_PIXELS: u64 = 16 * 1024 * 1024;

/// Decoder allocation budget, including the decoded pixel buffer where the
/// format implementation honors `image::Limits::max_alloc`.
pub const MAX_IMAGE_DECODED_BYTES: u64 = 128 * 1024 * 1024;

/// Per-axis decoder bound in addition to the aggregate pixel budget.
pub const MAX_IMAGE_DECODED_DIMENSION: u32 = 16_384;

/// The four media types legacy's `ImageMediaType` allows.
pub const IMAGE_MEDIA_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Error type constants for analytics, mirroring the numeric codes legacy sends
/// through `logEvent` (which only accepts numbers in these fields).
pub mod error_type {
    pub const MODULE_LOAD: i64 = 1;
    pub const PROCESSING: i64 = 2;
    pub const UNKNOWN: i64 = 3;
    pub const PIXEL_LIMIT: i64 = 4;
    pub const MEMORY: i64 = 5;
    pub const TIMEOUT: i64 = 6;
    pub const VIPS: i64 = 7;
    pub const PERMISSION: i64 = 8;
}

/// `formatFileSize` from `src/utils/format.ts`. Byte-identical to the copies in
/// `rust/mcp.rs` and `rust/tools/web_fetch.rs`; `format_file_size_matches_the_locked_copy`
/// pins it against the same fixtures those two assert on, so the three cannot
/// drift apart unseen. On integration the caller should delete this copy and
/// use `crate::mcp::format_file_size` instead.
pub fn format_file_size(size_in_bytes: usize) -> String {
    let kb = size_in_bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{size_in_bytes} bytes");
    }
    if kb < 1024.0 {
        return format!("{}KB", trim_trailing_zero(kb));
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{}MB", trim_trailing_zero(mb));
    }
    format!("{}GB", trim_trailing_zero(mb / 1024.0))
}

fn trim_trailing_zero(value: f64) -> String {
    let text = format!("{value:.1}");
    text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
}

// ---------------------------------------------------------------------------
// format detection — `detectImageFormatFromBuffer` / `...FromBase64`
// ---------------------------------------------------------------------------

/// `detectImageFormatFromBuffer` from `src/utils/imageResizer.ts`.
///
/// Magic bytes win over any claimed extension — legacy trusts these bytes
/// specifically because callers pass user-controlled file extensions. Anything
/// shorter than 4 bytes, or an unrecognised signature, defaults to
/// `image/png`.
pub fn detect_image_format_from_buffer(buffer: &[u8]) -> &'static str {
    if buffer.len() < 4 {
        return "image/png";
    }
    if buffer[0] == 0x89 && buffer[1] == 0x50 && buffer[2] == 0x4E && buffer[3] == 0x47 {
        return "image/png";
    }
    if buffer[0] == 0xFF && buffer[1] == 0xD8 && buffer[2] == 0xFF {
        return "image/jpeg";
    }
    if buffer[0] == 0x47 && buffer[1] == 0x49 && buffer[2] == 0x46 {
        return "image/gif";
    }
    if buffer[0] == 0x52 && buffer[1] == 0x49 && buffer[2] == 0x46 && buffer[3] == 0x46 {
        if buffer.len() >= 12
            && buffer[8] == 0x57
            && buffer[9] == 0x45
            && buffer[10] == 0x42
            && buffer[11] == 0x50
        {
            return "image/webp";
        }
    }
    "image/png"
}

/// `detectImageFormatFromBase64` — decode, then apply the buffer rules. Any
/// decoding problem falls back to `image/png`.
pub fn detect_image_format_from_base64(base64_data: &str) -> &'static str {
    match decode_base64_lenient(base64_data) {
        Some(bytes) => detect_image_format_from_buffer(&bytes),
        None => "image/png",
    }
}

/// Decode base64 the way Node's `Buffer.from(data, 'base64')` does: characters
/// outside the alphabet are skipped rather than fatal, the first `=` ends the
/// data, a trailing partial group contributes only the whole bytes it holds,
/// and the URL-safe `-`/`_` spellings of 62/63 are accepted. Decoding is total:
/// a string with no alphabet characters at all is `Some(vec![])`, exactly like
/// Node (probe: `Buffer.from('%%%%','base64').length === 0`).
///
/// Shared with the MCP binary-payload path (`rust/mcp.rs`), whose legacy
/// counterpart is `Buffer.from(blob, 'base64')` in
/// `ReadMcpResourceTool.ts:116` / `client.ts:2592` and therefore has the same
/// semantics.
pub(crate) fn decode_base64_lenient(data: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut sextets: Vec<u8> = Vec::new();
    for byte in data.bytes() {
        if byte == b'=' {
            break;
        }
        // Node maps the URL-safe alphabet onto the same sextets as `+` and `/`
        // (`Buffer.from('AA-A','base64')` is `00 0f 80`, `'AA_A'` is `00 0f c0`).
        let index = match byte {
            b'-' => 62,
            b'_' => 63,
            _ => match ALPHABET.iter().position(|&a| a == byte) {
                Some(index) => index as u8,
                None => continue,
            },
        };
        sextets.push(index);
    }
    let mut out = Vec::with_capacity(sextets.len() / 4 * 3);
    let mut i = 0;
    while i + 4 <= sextets.len() {
        let packed = (u32::from(sextets[i]) << 18)
            | (u32::from(sextets[i + 1]) << 12)
            | (u32::from(sextets[i + 2]) << 6)
            | u32::from(sextets[i + 3]);
        out.push((packed >> 16) as u8);
        out.push((packed >> 8) as u8);
        out.push(packed as u8);
        i += 4;
    }
    // A trailing group of 2 or 3 sextets yields 1 or 2 bytes; a lone leftover
    // sextet holds no complete byte and is dropped, as Node does.
    match sextets.len() - i {
        2 => out.push((u32::from(sextets[i]) << 2 | u32::from(sextets[i + 1]) >> 4) as u8),
        3 => {
            let packed = (u32::from(sextets[i]) << 18)
                | (u32::from(sextets[i + 1]) << 12)
                | (u32::from(sextets[i + 2]) << 6);
            out.push((packed >> 16) as u8);
            out.push((packed >> 8) as u8);
        }
        _ => {}
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// header-only dimension reading
// ---------------------------------------------------------------------------

/// Dimensions recovered from an image header without decoding pixels.
///
/// Legacy gets these from `sharp.metadata()`. The signature is kept as an
/// `Option` pair rather than a panic-prone unwrap because sharp itself returns
/// metadata without dimensions in some cases, and legacy branches on exactly
/// that (`if (!metadata.width || !metadata.height)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ImageHeaderDimensions {
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Read width/height from a PNG, JPEG or GIF header.
///
/// WebP deliberately yields `(None, None)`: the lossy/lossless/extended
/// variants pack their dimensions differently, legacy never consults a WebP
/// header (its oversized-image guard is PNG-only), and guessing here would put
/// untested arithmetic on the resize path. Callers fall through to the same
/// "no dimensions" branch legacy takes when metadata lacks them.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_image_header_dimensions(buffer: &[u8]) -> ImageHeaderDimensions {
    let detected = detect_image_format_from_buffer(buffer);
    match detected {
        "image/png" => png_dimensions(buffer),
        "image/jpeg" => jpeg_dimensions(buffer),
        "image/gif" => gif_dimensions(buffer),
        _ => ImageHeaderDimensions {
            width: None,
            height: None,
        },
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn png_dimensions(buffer: &[u8]) -> ImageHeaderDimensions {
    // PNG signature is 8 bytes; IHDR width/height are BE u32 at 16..20/20..24.
    if buffer.len() < 24 {
        return ImageHeaderDimensions {
            width: None,
            height: None,
        };
    }
    ImageHeaderDimensions {
        width: Some(read_u32_be(buffer, 16)),
        height: Some(read_u32_be(buffer, 20)),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn gif_dimensions(buffer: &[u8]) -> ImageHeaderDimensions {
    // Logical Screen Descriptor: two LE u16 at 6..8 and 8..10.
    if buffer.len() < 10 {
        return ImageHeaderDimensions {
            width: None,
            height: None,
        };
    }
    ImageHeaderDimensions {
        width: Some(u16::from_le_bytes([buffer[6], buffer[7]]) as u32),
        height: Some(u16::from_le_bytes([buffer[8], buffer[9]]) as u32),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn jpeg_dimensions(buffer: &[u8]) -> ImageHeaderDimensions {
    let missing = ImageHeaderDimensions {
        width: None,
        height: None,
    };
    // Must start with SOI (FFD8).
    if buffer.len() < 4 || buffer[0] != 0xFF || buffer[1] != 0xD8 {
        return missing;
    }
    let mut pos = 2;
    while pos + 9 < buffer.len() {
        if buffer[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = buffer[pos + 1];
        // SOF0..SOF15, minus DCT (C4), DAC (C8) and DNL (CC).
        if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
            return ImageHeaderDimensions {
                width: Some(u16::from_be_bytes([buffer[pos + 7], buffer[pos + 8]]) as u32),
                height: Some(u16::from_be_bytes([buffer[pos + 5], buffer[pos + 6]]) as u32),
            };
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        let length = u16::from_be_bytes([buffer[pos + 2], buffer[pos + 3]]) as usize;
        if length < 2 {
            return missing;
        }
        pos += 2 + length;
    }
    missing
}

fn read_u32_be(buffer: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        buffer[offset],
        buffer[offset + 1],
        buffer[offset + 2],
        buffer[offset + 3],
    ])
}

// ---------------------------------------------------------------------------
// resize arithmetic — the numeric core of maybeResizeAndDownsampleImageBuffer
// ---------------------------------------------------------------------------

/// Aspect-preserving clamp to the client dimension caps.
///
/// Reproduces legacy's two sequential guards exactly, including the order:
/// width is capped first and height rescaled from it, then a still-oversized
/// height caps itself and rescales the width back down. Doing these the other
/// way round, or as a single combined scale, produces different pixel targets.
pub fn clamp_to_max_dimensions(width: u32, height: u32) -> (u32, u32) {
    let mut width = width;
    let mut height = height;

    if width > IMAGE_MAX_WIDTH {
        height = js_round(height as f64 * IMAGE_MAX_WIDTH as f64 / width as f64);
        width = IMAGE_MAX_WIDTH;
    }
    if height > IMAGE_MAX_HEIGHT {
        width = js_round(width as f64 * IMAGE_MAX_HEIGHT as f64 / height as f64);
        height = IMAGE_MAX_HEIGHT;
    }
    (width, height)
}

/// Whether either dimension exceeds its cap.
pub fn needs_dimension_resize(width: u32, height: u32) -> bool {
    width > IMAGE_MAX_WIDTH || height > IMAGE_MAX_HEIGHT
}

/// The last-resort target after quality reduction failed: legacy caps the width
/// at 1000px and re-derives the height from the *pre-clamp* width.
pub fn aggressive_compression_target(width: u32, height: u32) -> (u32, u32) {
    let smaller_width = width.min(1000);
    let smaller_height = js_round(height as f64 * smaller_width as f64 / (width.max(1) as f64));
    (smaller_width, smaller_height)
}

/// The "original file just works" test — pass the bytes through untouched.
pub fn image_needs_no_processing(original_size: usize, width: u32, height: u32) -> bool {
    original_size <= IMAGE_TARGET_RAW_SIZE && width <= IMAGE_MAX_WIDTH && height <= IMAGE_MAX_HEIGHT
}

/// `Math.round` semantics: half rounds toward positive infinity. Rust's
/// `f64::round` sends halves away from zero, which differs for negatives.
/// Legacy only rounds positive pixel values, so they agree here; this is the
/// one helper that makes that equivalence explicit rather than incidental.
fn js_round(value: f64) -> u32 {
    let shifted = (value + 0.5).floor();
    if shifted <= 0.0 { 0 } else { shifted as u32 }
}

// ---------------------------------------------------------------------------
// headless fallback — the catch block of maybeResizeAndDownsampleImageBuffer
// ---------------------------------------------------------------------------

/// The outcome of legacy's catch-block fallback when no image processor exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackOutcome {
    /// The raw bytes are within the API's base64 cap and not dimension-oversized,
    /// so they go through untouched, re-typed by detected magic bytes.
    PassThrough {
        media_type_ext: String,
        base64_size: usize,
    },
    /// Too large to pass through and impossible to compress headlessly.
    Reject { message: String },
}

/// `ImageResizeError` from legacy — the user-facing failure type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageResizeError(pub String);

impl std::fmt::Display for ImageResizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ImageResizeError {}

/// Base64 length legacy compares against the API cap: `ceil(size * 4 / 3)`.
pub fn base64_size_of(raw_size: usize) -> usize {
    // Integer form of ceil(n*4/3); exact for every usize the API sees, and
    // avoids the f64 round-trip the TypeScript does.
    let numerator = raw_size as u128 * 4;
    ((numerator + 2) / 3) as usize
}

/// Reproduce legacy's empty-input guard, which exists because a zero-byte
/// buffer would otherwise pass the size check below and reach the API as an
/// empty base64 string.
pub fn ensure_not_empty(buffer: &[u8]) -> Result<(), ImageResizeError> {
    if buffer.is_empty() {
        Err(ImageResizeError(
            "Image file is empty (0 bytes)".to_string(),
        ))
    } else {
        Ok(())
    }
}

/// `overDim` in the catch block: a PNG whose IHDR says it exceeds the caps must
/// not be waved through just because its file size is under 5MB. The comment in
/// TypeScript names this precisely — "Size-under-5MB does not imply
/// dimensions-under-cap."
pub fn png_exceeds_dimension_caps(buffer: &[u8]) -> bool {
    buffer.len() >= 24
        && buffer[0] == 0x89
        && buffer[1] == 0x50
        && buffer[2] == 0x4E
        && buffer[3] == 0x47
        && (read_u32_be(buffer, 16) > IMAGE_MAX_WIDTH || read_u32_be(buffer, 20) > IMAGE_MAX_HEIGHT)
}

/// The catch-block decision of `maybeResizeAndDownsampleImageBuffer`, for the
/// case where image processing threw and no retry is possible.
pub fn headless_fallback(image_buffer: &[u8], original_size: usize) -> FallbackOutcome {
    let detected = detect_image_format_from_buffer(image_buffer);
    // Remove the 'image/' prefix, as legacy's `detected.slice(6)` does.
    let normalized_ext = detected
        .strip_prefix("image/")
        .unwrap_or(detected)
        .to_string();
    let base64_size = base64_size_of(original_size);
    let over_dim = png_exceeds_dimension_caps(image_buffer);

    if base64_size <= API_IMAGE_MAX_BASE64_SIZE && !over_dim {
        return FallbackOutcome::PassThrough {
            media_type_ext: normalized_ext,
            base64_size,
        };
    }

    FallbackOutcome::Reject {
        message: if over_dim {
            format!(
                "Unable to resize image — dimensions exceed the {IMAGE_MAX_WIDTH}x{IMAGE_MAX_HEIGHT}px limit and image processing failed. Please resize the image to reduce its pixel dimensions."
            )
        } else {
            format!(
                "Unable to resize image ({raw} raw, {b64} base64). The image exceeds the 5MB API limit and compression failed. Please resize the image manually or use a smaller image.",
                raw = format_file_size(original_size),
                b64 = format_file_size(base64_size),
            )
        },
    }
}

// ---------------------------------------------------------------------------
// error classification + analytics hashing
// ---------------------------------------------------------------------------

/// `classifyImageError`: Node-style error codes win over message matching,
/// because sharp exposes no codes at all and the message tests have to stay
/// behind them rather than competing with them.
pub fn classify_image_error(code: Option<&str>, message: &str) -> i64 {
    match code {
        Some("MODULE_NOT_FOUND") | Some("ERR_MODULE_NOT_FOUND") | Some("ERR_DLOPEN_FAILED") => {
            return error_type::MODULE_LOAD;
        }
        Some("EACCES") | Some("EPERM") => return error_type::PERMISSION,
        Some("ENOMEM") => return error_type::MEMORY,
        _ => {}
    }

    if message.contains("Native image processor module not available") {
        return error_type::MODULE_LOAD;
    }
    if [
        "unsupported image format",
        "Input buffer",
        "Input file is missing",
        "Input file has corrupt header",
        "corrupt header",
        "corrupt image",
        "premature end",
        "zlib: data error",
        "zero width",
        "zero height",
    ]
    .iter()
    .any(|needle| message.contains(needle))
    {
        return error_type::PROCESSING;
    }
    if [
        "pixel limit",
        "too many pixels",
        "exceeds pixel",
        "image dimensions",
    ]
    .iter()
    .any(|needle| message.contains(needle))
    {
        return error_type::PIXEL_LIMIT;
    }
    if ["out of memory", "Cannot allocate", "memory allocation"]
        .iter()
        .any(|needle| message.contains(needle))
    {
        return error_type::MEMORY;
    }
    if message.contains("timeout") || message.contains("timed out") {
        return error_type::TIMEOUT;
    }
    if message.contains("Vips") {
        return error_type::VIPS;
    }
    error_type::UNKNOWN
}

/// `hashString` — djb2 over UTF-16 code units, truncated to i32 then
/// reinterpreted as u32. Iterating code units (not Rust `char`s) is what keeps
/// non-BMP text hashing the same as it does in JavaScript. The shift is
/// `wrapping_shl` because JavaScript's `<<` on a 32-bit int discards overflow
/// silently, while a plain Rust `<<` on `i32` panics on overflow in debug.
pub fn hash_string(value: &str) -> u32 {
    let mut hash: i32 = 5381;
    for unit in value.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_add(hash)
            .wrapping_add(i32::from(unit));
    }
    hash as u32
}

// ---------------------------------------------------------------------------
// model-facing metadata text
// ---------------------------------------------------------------------------

/// `ImageDimensions` from `src/utils/imageResizer.ts`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageDimensions {
    pub original_width: Option<u32>,
    pub original_height: Option<u32>,
    pub display_width: Option<u32>,
    pub display_height: Option<u32>,
}

/// `createImageMetadataText` — the bracketed line the model sees under an image.
///
/// Returns `None` where legacy returns `null`.
pub fn create_image_metadata_text<'a>(
    dims: &ImageDimensions,
    source_path: Option<&'a str>,
) -> Option<Cow<'a, str>> {
    let ImageDimensions {
        original_width,
        original_height,
        display_width,
        display_height,
    } = *dims;

    let (Some(ow), Some(oh), Some(dw), Some(dh)) = (
        original_width,
        original_height,
        display_width,
        display_height,
    ) else {
        // Still report the source when it exists but the dimensions do not.
        return source_path.map(|path| Cow::Owned(format!("[Image source: {path}]")));
    };
    if dw == 0 || dh == 0 {
        return source_path.map(|path| Cow::Owned(format!("[Image source: {path}]")));
    }

    let was_resized = ow != dw || oh != dh;
    if !was_resized && source_path.is_none() {
        return None;
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(path) = source_path {
        parts.push(format!("source: {path}"));
    }
    if was_resized {
        parts.push(format!(
            "original {ow}x{oh}, displayed at {dw}x{dh}. Multiply coordinates by {} to map to original image.",
            to_fixed_two_ratio(ow, dw)
        ));
    }
    Some(Cow::Owned(format!("[Image: {}]", parts.join(", "))))
}

/// `(originalWidth / displayWidth).toFixed(2)` — the division done in IEEE
/// double exactly as JavaScript does it, then formatted to two decimals.
///
/// The subtlety is tie-breaking. Both engines round correctly-to-nearest for
/// every non-midpoint value — so `2675/1000`, whose double is `2.6749999999…`,
/// gives `"2.67"` in both — but when the value is *exactly* a midpoint they
/// part ways: V8's `toFixed` breaks ties away from zero (`0.125` → `"0.13"`),
/// Rust's `{:.2}` breaks ties to even (`0.125` → `"0.12"`). Ratios of integers
/// land exactly on a two-decimal midpoint only at odd multiples of `1/8` (the
/// dyadic rationals of the form `(2k+1)/200`, since the denominator's factor
/// of 25 must cancel) — and those are not hypothetical: a 4250px screenshot
/// displayed at 2000px is exactly 2.125. Detect that case and round up;
/// everything else is Rust's correctly-rounded formatting, which agrees.
pub fn to_fixed_two_ratio(numerator: u32, denominator: u32) -> String {
    let value = f64::from(numerator) / f64::from(denominator);
    let eighths = value * 8.0;
    if eighths.fract() == 0.0 && eighths as i64 % 2 != 0 {
        // |value| <= 2^32, so value*100 and its +0.5 stay exact in a double
        // and the truncated split below cannot drift.
        let scaled = (value * 100.0 + 0.5).floor();
        return format!(
            "{}.{:02}",
            (scaled / 100.0).trunc() as i64,
            scaled as i64 % 100
        );
    }
    format!("{value:.2}")
}

// ---------------------------------------------------------------------------
// the resize / re-encode-to-budget path
// ---------------------------------------------------------------------------
//
// Legacy performs the pixel work through `sharp` (`src/tools/FileReadTool/
// imageProcessor.ts`). What is *not* sharp's job — and therefore what is ported
// here in full — is the policy: which encode is attempted, in what order, at
// what dimensions and quality, which result is accepted, and what happens when
// every attempt fails or throws. That policy is the part legacy gets subtly
// right (fresh instance per attempt, PNG-before-JPEG only when the source
// really is PNG, the width-then-height clamp order, the 80/60/40/20 ladder, the
// 1000px q20 last resort) and the part that was previously absent from the Rust
// tree.
//
// The pixel work itself is injected through [`ImageCodec`]. [`NativeImageCodec`]
// below is the production implementation; it replaces `encode`/`metadata`
// without touching a single branch that follows. The tests drive both it (for
// real pixel round-trips) and a scripted fake (to pin every policy path and its
// emitted operations).

/// Width/height/format as the native processor reports them. `None` fields
/// mirror sharp returning metadata without dimensions, which legacy tests with
/// `if (!metadata.width || !metadata.height)` — so a zero is treated as
/// missing, exactly as `undefined` is there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodecMetadata {
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// `metadata.format`, e.g. `"png"`, `"jpeg"`, `"jpg"`.
    pub format: Option<String>,
}

impl CodecMetadata {
    /// Legacy's truthiness test: zero stands in for "no dimensions".
    fn dimensions(&self) -> Option<(u32, u32)> {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w != 0 && h != 0 => Some((w, h)),
            _ => None,
        }
    }
}

/// Output encoding. `Original` means "whatever the input format is" — the
/// plain `sharp(...).resize(...).toBuffer()` call legacy makes before it decides
/// whether to re-encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeFormat {
    Original,
    Jpeg { quality: u32 },
    Png { palette: bool, colors: Option<u32> },
    WebP { quality: u32 },
}

/// One encode attempt. `resize` is `Some((w, h))` for
/// `.resize(w, h, { fit: 'inside', withoutEnlargement: true })` — the only
/// resize shape legacy ever uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeRequest {
    pub resize: Option<(u32, u32)>,
    pub format: EncodeFormat,
}

impl EncodeRequest {
    fn resized(width: u32, height: u32) -> Self {
        EncodeRequest {
            resize: Some((width, height)),
            format: EncodeFormat::Original,
        }
    }
    fn jpeg(quality: u32) -> Self {
        EncodeRequest {
            resize: None,
            format: EncodeFormat::Jpeg { quality },
        }
    }
    fn resized_jpeg(width: u32, height: u32, quality: u32) -> Self {
        EncodeRequest {
            resize: Some((width, height)),
            format: EncodeFormat::Jpeg { quality },
        }
    }
    fn png(palette: bool) -> Self {
        EncodeRequest {
            resize: None,
            format: EncodeFormat::Png {
                palette,
                colors: None,
            },
        }
    }
    fn resized_png(width: u32, height: u32, colors: Option<u32>) -> Self {
        EncodeRequest {
            resize: Some((width, height)),
            format: EncodeFormat::Png {
                palette: true,
                colors,
            },
        }
    }
    fn resized_webp(width: u32, height: u32, quality: u32) -> Self {
        EncodeRequest {
            resize: Some((width, height)),
            format: EncodeFormat::WebP { quality },
        }
    }
}

/// A codec failure. `code` carries the Node error code (`ERR_MODULE_NOT_FOUND`
/// when no native processor is linked at all) so
/// [`classify_image_error`] keeps its priority ordering; `message` feeds the
/// same classifier and the analytics hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecFailure {
    pub code: Option<String>,
    pub message: String,
}

/// The injected pixel layer. `&mut` because the real implementation caches a
/// decoded image, and because test doubles record the requests they received.
pub trait ImageCodec {
    /// `await sharp(imageBuffer).metadata()`
    fn metadata(&mut self) -> Result<CodecMetadata, CodecFailure>;
    /// A fresh `sharp(imageBuffer)` chain per call — legacy's comment at
    /// `imageResizer.ts:288` records that reusing an instance makes every
    /// format attempt return identical bytes, which is why every site below
    /// builds a new request rather than mutating one.
    fn encode(&mut self, request: &EncodeRequest) -> Result<Vec<u8>, CodecFailure>;
}

// ---------------------------------------------------------------------------
// native codec — the production pixel layer
// ---------------------------------------------------------------------------
//
// Sharp parity caveat, pinned by the `native_codec_*` tests rather than
// assumed. Legacy runs sharp/libvips; this codec runs the `image` crate, and
// the two do not produce identical bytes:
//
// * Resampling is `image`'s Lanczos3 with a fit-inside box and no enlargement,
//   which matches sharp's geometry but not libvips' kernel, so edge pixels
//   differ. Alpha is resampled as an independent channel; sharp/libvips
//   premultiplies before resizing, so partially transparent edges differ too.
// * JPEG `quality` selects `image`'s quantisation tables and always encodes
//   4:4:4 (no chroma subsampling). Sharp's default is 4:2:0, so at equal
//   `quality` our files are larger and pixel-different. Quality is clamped to
//   `1..=100`, the range the encoder actually accepts.
// * PNG `palette` / `colors` hints cannot be honoured: `image` has no colour
//   quantiser, so a palette request is written as a truecolour PNG at maximum
//   compression. Text-heavy screenshots will be larger than sharp's output;
//   pixels stay lossless instead of being quantised.
// * WebP is VP8L lossless, so its `quality` is ignored (sharp defaults to
//   lossy q80). GIF encoding quantises to 256 colours and keeps only the first
//   frame of an animation, as sharp does without `animated: true`.
// * EXIF orientation is not applied — sharp only rotates on `.rotate()`, which
//   legacy never calls — and EXIF/ICC metadata is dropped on re-encode, which
//   matches legacy's lack of `.withMetadata()`.
//
// The policy (branch order, geometry, ladder) is unaffected by any of this and
// remains pinned by the fake-codec tests.

/// Production [`ImageCodec`], backed by the `image` crate.
///
/// One instance corresponds to one `sharp(imageBuffer)` pipeline: every encode
/// reads the same decoded source, which is cheaper and immune to the
/// native-wrapper bug legacy documents at `imageResizer.ts:288` (that bug came
/// from mutating a sharp instance, not from reusing source pixels).
///
/// Supported source formats are the four in legacy's `ImageMediaType`: PNG,
/// JPEG, GIF and WebP. Anything else is an `"unsupported image format"` failure
/// that flows into the existing fallback/classification path.
pub struct NativeImageCodec {
    buffer: Vec<u8>,
    format: Option<ImageFormat>,
    decoded: Option<DynamicImage>,
}

impl NativeImageCodec {
    /// `sharp(imageBuffer)` — the buffer is copied, so the caller keeps its
    /// bytes and the codec owns the source for repeated attempts.
    pub fn new(image_buffer: &[u8]) -> Self {
        NativeImageCodec {
            buffer: image_buffer.to_vec(),
            format: None,
            decoded: None,
        }
    }

    /// Magic-byte format detection, restricted to what this codec can encode.
    fn source_format(&mut self) -> Result<ImageFormat, CodecFailure> {
        if let Some(format) = self.format {
            return Ok(format);
        }
        let format = image::guess_format(&self.buffer).map_err(|_| CodecFailure {
            code: None,
            message: "unsupported image format: the image format could not be determined"
                .to_string(),
        })?;
        match format {
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP => {
                self.format = Some(format);
                Ok(format)
            }
            other => Err(CodecFailure {
                code: None,
                message: format!("unsupported image format: {other:?}"),
            }),
        }
    }

    /// Decode once, on the first `encode`. `metadata()` deliberately does not
    /// trigger this: it reads the header only, as sharp's `metadata()` does.
    fn decoded(&mut self) -> Result<&DynamicImage, CodecFailure> {
        if self.decoded.is_none() {
            let format = self.source_format()?;
            let (width, height) =
                ImageReader::with_format(Cursor::new(self.buffer.as_slice()), format)
                    .into_dimensions()
                    .map_err(corrupt_input)?;
            check_decoded_dimensions(width, height)?;
            let mut reader = ImageReader::with_format(Cursor::new(self.buffer.as_slice()), format);
            let mut limits = Limits::default();
            limits.max_image_width = Some(MAX_IMAGE_DECODED_DIMENSION);
            limits.max_image_height = Some(MAX_IMAGE_DECODED_DIMENSION);
            limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
            reader.limits(limits);
            let image = reader.decode().map_err(corrupt_input)?;
            check_decoded_dimensions(image.width(), image.height())?;
            self.decoded = Some(image);
        }
        match &self.decoded {
            Some(image) => Ok(image),
            // The branch above always stores on a miss.
            None => unreachable!("decoded image was just stored"),
        }
    }
}

impl ImageCodec for NativeImageCodec {
    fn metadata(&mut self) -> Result<CodecMetadata, CodecFailure> {
        let format = self.source_format()?;
        let (width, height) = ImageReader::with_format(Cursor::new(self.buffer.as_slice()), format)
            .into_dimensions()
            .map_err(corrupt_input)?;
        // sharp errors on zero dimensions rather than reporting them; legacy
        // then takes its catch-block fallback, which is the behaviour this
        // message feeds.
        if width == 0 || height == 0 {
            return Err(CodecFailure {
                code: None,
                message: "Input buffer has corrupt header: zero width or zero height".to_string(),
            });
        }
        Ok(CodecMetadata {
            width: Some(width),
            height: Some(height),
            format: Some(sharp_format_name(format).to_string()),
        })
    }

    fn encode(&mut self, request: &EncodeRequest) -> Result<Vec<u8>, CodecFailure> {
        let source_format = self.source_format()?;
        let image = self.decoded()?;
        // `fit: 'inside'` + `withoutEnlargement: true`. `image::resize` also
        // fits inside, but it enlarges when the box is bigger than the source,
        // so the no-enlargement guard has to live here.
        let resized = request
            .resize
            .and_then(|(width, height)| resize_inside(image, width, height));
        let image = resized.as_ref().unwrap_or(image);

        let mut out = Vec::new();
        match request.format {
            EncodeFormat::Original => match source_format {
                // sharp re-encodes to the source format when `toBuffer()` gets
                // no format options; its JPEG default quality is 80.
                ImageFormat::Jpeg => encode_jpeg(image, 80, &mut out)?,
                ImageFormat::Png => {
                    encode_png(image, CompressionType::Default, &mut out)?;
                }
                ImageFormat::Gif => encode_gif(image, &mut out)?,
                ImageFormat::WebP => encode_webp(image, &mut out)?,
                other => {
                    return Err(CodecFailure {
                        code: None,
                        message: format!("unsupported image format: {other:?}"),
                    });
                }
            },
            EncodeFormat::Jpeg { quality } => encode_jpeg(image, quality, &mut out)?,
            // Palette hints are intentionally ignored; see the section comment.
            EncodeFormat::Png { .. } => {
                encode_png(image, CompressionType::Best, &mut out)?;
            }
            EncodeFormat::WebP { .. } => encode_webp(image, &mut out)?,
        }
        Ok(out)
    }
}

/// `sharp(...).resize(w, h, { fit: 'inside', withoutEnlargement: true })`.
/// `None` means the source already fits and no copy is warranted.
fn resize_inside(image: &DynamicImage, max_width: u32, max_height: u32) -> Option<DynamicImage> {
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
        return None;
    }
    let scale =
        (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    if scale >= 1.0 {
        return None;
    }
    let new_width = ((f64::from(width) * scale).round() as u32).max(1);
    let new_height = ((f64::from(height) * scale).round() as u32).max(1);
    if new_width == width && new_height == height {
        return None;
    }
    Some(image.resize_exact(new_width, new_height, image::imageops::FilterType::Lanczos3))
}

fn encode_jpeg(image: &DynamicImage, quality: u32, out: &mut Vec<u8>) -> Result<(), CodecFailure> {
    let quality = quality.clamp(1, 100) as u8;
    image
        .write_with_encoder(JpegEncoder::new_with_quality(out, quality))
        .map_err(|error| CodecFailure {
            code: None,
            message: format!("image encode failed: {error}"),
        })
}

fn encode_png(
    image: &DynamicImage,
    compression: CompressionType,
    out: &mut Vec<u8>,
) -> Result<(), CodecFailure> {
    image
        .write_with_encoder(PngEncoder::new_with_quality(
            out,
            compression,
            FilterType::Adaptive,
        ))
        .map_err(|error| CodecFailure {
            code: None,
            message: format!("image encode failed: {error}"),
        })
}

fn encode_gif(image: &DynamicImage, out: &mut Vec<u8>) -> Result<(), CodecFailure> {
    // The GIF encoder only accepts RGB/RGBA; normalise so a grayscale source
    // does not turn a format-preserving encode into a spurious failure.
    let rgba = image.to_rgba8();
    GifEncoder::new(out)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| CodecFailure {
            code: None,
            message: format!("image encode failed: {error}"),
        })
}

fn encode_webp(image: &DynamicImage, out: &mut Vec<u8>) -> Result<(), CodecFailure> {
    let rgba = image.to_rgba8();
    WebPEncoder::new_lossless(out)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| CodecFailure {
            code: None,
            message: format!("image encode failed: {error}"),
        })
}

fn sharp_format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Gif => "gif",
        ImageFormat::WebP => "webp",
        _ => "unsupported",
    }
}

/// Keep decode failures inside the classifier's PROCESSING bucket: legacy's
/// sharp errors say "Input buffer has corrupt header", and
/// [`classify_image_error`] matches on that prefix.
fn corrupt_input(error: impl std::fmt::Display) -> CodecFailure {
    CodecFailure {
        code: None,
        message: format!("Input buffer has corrupt header: {error}"),
    }
}

// ---------------------------------------------------------------------------
// production entry points
// ---------------------------------------------------------------------------
//
// These build a [`NativeImageCodec`] per call and run the same policy the
// codec-injected functions above expose. Production callers should use them
// instead of constructing a codec themselves; the `ImageCodec` variants remain
// public so tests can inject a scripted double.

/// Production form of [`maybe_resize_and_downsample_image_buffer`].
pub fn maybe_resize_and_downsample_image_buffer_native(
    image_buffer: &[u8],
    original_size: usize,
    ext: &str,
) -> Result<ResizeResult, ResizeFailure> {
    let mut codec = NativeImageCodec::new(image_buffer);
    maybe_resize_and_downsample_image_buffer(&mut codec, image_buffer, original_size, ext)
}

/// Production form of [`maybe_resize_and_downsample_image_block`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn maybe_resize_and_downsample_image_block_native(
    block: &Base64ImageBlock,
) -> Result<ImageBlockWithDimensions, ResizeFailure> {
    let image_buffer = decode_base64_lenient(&block.data).unwrap_or_default();
    let mut codec = NativeImageCodec::new(&image_buffer);
    maybe_resize_and_downsample_image_block(&mut codec, block)
}

/// Production form of [`compress_image_buffer`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn compress_image_buffer_native(
    image_buffer: &[u8],
    max_bytes: usize,
    original_media_type: Option<&str>,
) -> Result<CompressedImageResult, CompressFailure> {
    let mut codec = NativeImageCodec::new(image_buffer);
    compress_image_buffer(&mut codec, image_buffer, max_bytes, original_media_type)
}

/// Production form of [`compress_image_buffer_with_token_limit`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn compress_image_buffer_with_token_limit_native(
    image_buffer: &[u8],
    max_tokens: usize,
    original_media_type: Option<&str>,
) -> Result<CompressedImageResult, CompressFailure> {
    let mut codec = NativeImageCodec::new(image_buffer);
    compress_image_buffer_with_token_limit(
        &mut codec,
        image_buffer,
        max_tokens,
        original_media_type,
    )
}

/// Successful resize output. `media_type` is the extension form legacy uses
/// internally (`"jpeg"`, not `"image/jpeg"`); callers prefix it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeResult {
    pub buffer: Vec<u8>,
    pub media_type: String,
    pub dimensions: Option<ImageDimensions>,
    /// The `logForDebugging` lines legacy would have emitted, in order. Kept in
    /// the result rather than printed because the Rust CLI has no debug-log
    /// seam yet; wiring one is a caller-side decision (see report).
    pub debug_lines: Vec<String>,
}

/// Why resizing failed. `Fallback` reproduces legacy's catch-block return (the
/// raw bytes survive); `Error` is the `ImageResizeError` it throws. Both carry
/// the analytics payload legacy sends, so the `tengu_image_resize_failed` /
/// `tengu_image_resize_fallback` events can be emitted by the caller without
/// re-deriving the classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeFailure {
    pub analytics: ResizeAudit,
    pub kind: ResizeFailureKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResizeFailureKind {
    /// The catch block waved the original bytes through unchanged.
    Fallback {
        buffer: Vec<u8>,
        media_type_ext: String,
    },
    /// `ImageResizeError` — too big and impossible to compress.
    Error(ImageResizeError),
}

/// The numeric fields of `tengu_image_resize_failed` and, when the fallback
/// fires, `tengu_image_resize_fallback`. `base64_size_bytes` is that second
/// event's field; `max_bytes` is `tengu_image_compress_failed`'s. Each path
/// fills the one legacy sends and leaves the other `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeAudit {
    pub original_size_bytes: usize,
    pub error_type: i64,
    pub error_message_hash: u32,
    pub base64_size_bytes: Option<usize>,
    pub max_bytes: Option<usize>,
}

/// `maybeResizeAndDownsampleImageBuffer`. Branch order is the TypeScript's,
/// line for line: empty guard, metadata, no-dimensions branch, "original just
/// works", compression-before-resize, clamp, resize, compress-after-resize,
/// aggressive last resort, and the catch-block fallback.
pub fn maybe_resize_and_downsample_image_buffer(
    codec: &mut dyn ImageCodec,
    image_buffer: &[u8],
    original_size: usize,
    ext: &str,
) -> Result<ResizeResult, ResizeFailure> {
    // Legacy throws this before the try, so it is not classified or hashed.
    if let Err(err) = ensure_not_empty(image_buffer) {
        return Err(ResizeFailure {
            analytics: ResizeAudit {
                original_size_bytes: original_size,
                error_type: error_type::UNKNOWN,
                error_message_hash: hash_string(&err.0),
                base64_size_bytes: None,
                max_bytes: None,
            },
            kind: ResizeFailureKind::Error(err),
        });
    }

    match resize_inner(codec, image_buffer, original_size, ext) {
        Ok(result) => Ok(result),
        Err(failure) => {
            let error_type = classify_image_error(failure.code.as_deref(), &failure.message);
            let outcome = headless_fallback(image_buffer, original_size);
            let analytics = ResizeAudit {
                original_size_bytes: original_size,
                error_type,
                error_message_hash: hash_string(&failure.message),
                base64_size_bytes: match &outcome {
                    FallbackOutcome::PassThrough { base64_size, .. } => Some(*base64_size),
                    FallbackOutcome::Reject { .. } => None,
                },
                max_bytes: None,
            };
            Err(match outcome {
                FallbackOutcome::PassThrough { media_type_ext, .. } => ResizeFailure {
                    analytics,
                    kind: ResizeFailureKind::Fallback {
                        buffer: image_buffer.to_vec(),
                        media_type_ext,
                    },
                },
                FallbackOutcome::Reject { message } => ResizeFailure {
                    analytics,
                    kind: ResizeFailureKind::Error(ImageResizeError(message)),
                },
            })
        }
    }
}

/// The `try` block. Any `CodecFailure` it propagates lands in the caller's
/// catch-equivalent above.
fn resize_inner(
    codec: &mut dyn ImageCodec,
    image_buffer: &[u8],
    original_size: usize,
    ext: &str,
) -> Result<ResizeResult, CodecFailure> {
    let metadata = codec.metadata()?;
    let normalized_media_type = normalize_media_type(metadata.format.as_deref().unwrap_or(ext));

    let Some((original_width, original_height)) = metadata.dimensions() else {
        // No dimensions: only a size problem can force an encode.
        if original_size > IMAGE_TARGET_RAW_SIZE {
            let compressed = codec.encode(&EncodeRequest::jpeg(80))?;
            return Ok(ResizeResult {
                buffer: compressed,
                media_type: "jpeg".to_string(),
                dimensions: None,
                debug_lines: Vec::new(),
            });
        }
        return Ok(ResizeResult {
            buffer: image_buffer.to_vec(),
            media_type: normalized_media_type,
            dimensions: None,
            debug_lines: Vec::new(),
        });
    };

    let passthrough_dimensions = ImageDimensions {
        original_width: Some(original_width),
        original_height: Some(original_height),
        display_width: Some(original_width),
        display_height: Some(original_height),
    };

    if image_needs_no_processing(original_size, original_width, original_height) {
        return Ok(ResizeResult {
            buffer: image_buffer.to_vec(),
            media_type: normalized_media_type.clone(),
            dimensions: Some(passthrough_dimensions),
            debug_lines: Vec::new(),
        });
    }

    let needs_dimension_resize = needs_dimension_resize(original_width, original_height);
    let is_png = normalized_media_type == "png";
    let too_big = original_size > IMAGE_TARGET_RAW_SIZE;

    // In-bounds pixels but too many bytes: try to shrink the bytes while
    // keeping every pixel. PNG first, because transparency is worth a round.
    if !needs_dimension_resize && too_big {
        if is_png {
            let png_compressed = codec.encode(&EncodeRequest::png(true))?;
            if png_compressed.len() <= IMAGE_TARGET_RAW_SIZE {
                return Ok(ResizeResult {
                    buffer: png_compressed,
                    media_type: "png".to_string(),
                    dimensions: Some(ImageDimensions {
                        display_width: Some(original_width),
                        display_height: Some(original_height),
                        ..passthrough_dimensions
                    }),
                    debug_lines: Vec::new(),
                });
            }
        }
        if let Some(buffer) = jpeg_ladder(codec, None)? {
            return Ok(ResizeResult {
                buffer,
                media_type: "jpeg".to_string(),
                dimensions: Some(ImageDimensions {
                    display_width: Some(original_width),
                    display_height: Some(original_height),
                    ..passthrough_dimensions
                }),
                debug_lines: Vec::new(),
            });
        }
        // Quality reduction alone was not enough: fall through to resize.
    }

    let (width, height) = clamp_to_max_dimensions(original_width, original_height);

    let mut debug_lines = vec![format!("Resizing to {width}x{height}")];
    let resized = codec.encode(&EncodeRequest::resized(width, height))?;
    if resized.len() <= IMAGE_TARGET_RAW_SIZE {
        return Ok(ResizeResult {
            buffer: resized,
            media_type: normalized_media_type,
            dimensions: Some(dimensions_after(width, height, &passthrough_dimensions)),
            debug_lines,
        });
    }

    // Still too large after the resize: same ladder, now on the resized
    // geometry.
    debug_lines.push("Still too large, compressing with JPEG".to_string());
    if is_png {
        let png_compressed = codec.encode(&EncodeRequest::resized_png(width, height, None))?;
        if png_compressed.len() <= IMAGE_TARGET_RAW_SIZE {
            return Ok(ResizeResult {
                buffer: png_compressed,
                media_type: "png".to_string(),
                dimensions: Some(dimensions_after(width, height, &passthrough_dimensions)),
                debug_lines,
            });
        }
    }
    if let Some(buffer) = jpeg_ladder(codec, Some((width, height)))? {
        return Ok(ResizeResult {
            buffer,
            media_type: "jpeg".to_string(),
            dimensions: Some(dimensions_after(width, height, &passthrough_dimensions)),
            debug_lines,
        });
    }

    // Last resort: 1000px cap (or unchanged if already smaller) at q20. The
    // height derives from the *pre-clamp* width, which is what
    // `aggressive_compression_target` encodes.
    let (smaller_width, smaller_height) = aggressive_compression_target(width, height);
    let compressed = codec.encode(&EncodeRequest::resized_jpeg(
        smaller_width,
        smaller_height,
        20,
    ))?;
    debug_lines.push(format!("JPEG compressed buffer size: {}", compressed.len()));
    Ok(ResizeResult {
        buffer: compressed,
        media_type: "jpeg".to_string(),
        dimensions: Some(ImageDimensions {
            original_width: Some(original_width),
            original_height: Some(original_height),
            display_width: Some(smaller_width),
            display_height: Some(smaller_height),
        }),
        debug_lines,
    })
}

/// The `[80, 60, 40, 20]` quality ladder, at full size (`resize: None`) or at a
/// fixed geometry. `None` means every attempt stayed over the budget.
fn jpeg_ladder(
    codec: &mut dyn ImageCodec,
    resize: Option<(u32, u32)>,
) -> Result<Option<Vec<u8>>, CodecFailure> {
    for quality in [80u32, 60, 40, 20] {
        let request = match resize {
            Some((w, h)) => EncodeRequest::resized_jpeg(w, h, quality),
            None => EncodeRequest::jpeg(quality),
        };
        let buffer = codec.encode(&request)?;
        if buffer.len() <= IMAGE_TARGET_RAW_SIZE {
            return Ok(Some(buffer));
        }
    }
    Ok(None)
}

fn dimensions_after(width: u32, height: u32, base: &ImageDimensions) -> ImageDimensions {
    ImageDimensions {
        display_width: Some(width),
        display_height: Some(height),
        ..*base
    }
}

/// `mediaType === 'jpg' ? 'jpeg' : mediaType`
fn normalize_media_type(media_type: &str) -> String {
    if media_type == "jpg" {
        "jpeg".to_string()
    } else {
        media_type.to_string()
    }
}

/// `{ base64, mediaType, originalSize }` from `CompressedImageResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedImageResult {
    pub base64: String,
    pub media_type: String,
    pub original_size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressFailure {
    pub analytics: ResizeAudit,
    pub error: ImageResizeError,
}

/// `compressImageBuffer` — fit the bytes under `max_bytes` by working through
/// a fixed escalation: proportional resize at 1.0/0.75/0.5/0.25 keeping the
/// source format, then (PNG) an 800px 64-colour palette encode, then a 600px
/// q50 JPEG, then a 400px q20 JPEG.
pub fn compress_image_buffer(
    codec: &mut dyn ImageCodec,
    image_buffer: &[u8],
    max_bytes: usize,
    original_media_type: Option<&str>,
) -> Result<CompressedImageResult, CompressFailure> {
    let normalized_fallback = match original_media_type.and_then(|m| m.split('/').nth(1)) {
        Some(format) if !format.is_empty() => normalize_media_type(format),
        _ => "jpeg".to_string(),
    };

    match compress_inner(codec, image_buffer, max_bytes, &normalized_fallback) {
        Ok(result) => Ok(result),
        Err(failure) => {
            let error_type = classify_image_error(failure.code.as_deref(), &failure.message);
            if image_buffer.len() <= max_bytes {
                // Legacy's catch still returns here, re-typed by magic bytes.
                return Ok(CompressedImageResult {
                    base64: encode_base64(image_buffer),
                    media_type: detect_image_format_from_buffer(image_buffer).to_string(),
                    original_size: image_buffer.len(),
                });
            }
            Err(CompressFailure {
                analytics: ResizeAudit {
                    original_size_bytes: image_buffer.len(),
                    error_type,
                    error_message_hash: hash_string(&failure.message),
                    base64_size_bytes: None,
                    // tengu_image_compress_failed sends max_bytes, not a base64
                    // size.
                    max_bytes: Some(max_bytes),
                },
                error: ImageResizeError(format!(
                    "Unable to compress image ({}) to fit within {}. Please use a smaller image.",
                    format_file_size(image_buffer.len()),
                    format_file_size(max_bytes),
                )),
            })
        }
    }
}

fn compress_inner(
    codec: &mut dyn ImageCodec,
    image_buffer: &[u8],
    max_bytes: usize,
    fallback_format: &str,
) -> Result<CompressedImageResult, CodecFailure> {
    let metadata = codec.metadata()?;
    let format = match &metadata.format {
        Some(format) if !format.is_empty() => normalize_media_type(format),
        _ => fallback_format.to_string(),
    };
    let original_size = image_buffer.len();

    if original_size <= max_bytes {
        return Ok(create_compressed_image_result(
            image_buffer,
            &format,
            original_size,
        ));
    }

    // Legacy's `(context.metadata.width || 2000)` is per-field, so a metadata
    // that knows only one axis scales that one and defaults the other — a
    // zero counts as missing, as it does in JavaScript.
    let width = falsy_to(metadata.width, 2000);
    let height = falsy_to(metadata.height, 2000);
    for scale in [1.0f64, 0.75, 0.5, 0.25] {
        let new_width = js_round(width as f64 * scale);
        let new_height = js_round(height as f64 * scale);
        let request = match format.as_str() {
            "png" => EncodeRequest::resized_png(new_width, new_height, None),
            "jpeg" => EncodeRequest::resized_jpeg(new_width, new_height, 80),
            "webp" => EncodeRequest::resized_webp(new_width, new_height, 80),
            // `applyFormatOptimizations`' default arm leaves the pipeline
            // unencoded, keeping the source format.
            _ => EncodeRequest::resized(new_width, new_height),
        };
        let resized = codec.encode(&request)?;
        if resized.len() <= max_bytes {
            return Ok(create_compressed_image_result(
                &resized,
                &format,
                original_size,
            ));
        }
    }

    if format == "png" {
        let palette = codec.encode(&EncodeRequest::resized_png(800, 800, Some(64)))?;
        if palette.len() <= max_bytes {
            return Ok(create_compressed_image_result(
                &palette,
                "png",
                original_size,
            ));
        }
    }

    let jpeg = codec.encode(&EncodeRequest::resized_jpeg(600, 600, 50))?;
    if jpeg.len() <= max_bytes {
        return Ok(create_compressed_image_result(&jpeg, "jpeg", original_size));
    }

    let ultra = codec.encode(&EncodeRequest::resized_jpeg(400, 400, 20))?;
    Ok(create_compressed_image_result(
        &ultra,
        "jpeg",
        original_size,
    ))
}

/// JavaScript's `x || fallback` for an optional number: absent *or* zero takes
/// the fallback. Needed because `metadata.width || 2000` is per-field, so a
/// half-known geometry mixes a real axis with a defaulted one.
fn falsy_to(value: Option<u32>, fallback: u32) -> u32 {
    match value {
        Some(value) if value != 0 => value,
        _ => fallback,
    }
}

/// `createCompressedImageResult` — note it reports the *pre-compression* size
/// and prefixes `image/` back onto the media type.
fn create_compressed_image_result(
    buffer: &[u8],
    media_type: &str,
    original_size: usize,
) -> CompressedImageResult {
    CompressedImageResult {
        base64: encode_base64(buffer),
        media_type: format!("image/{}", normalize_media_type(media_type)),
        original_size,
    }
}

/// `maxBytes = floor(floor(maxTokens / 0.125) * 0.75)` — the two floors are
/// both load-bearing: a single multiply would give a different budget for
/// token counts that are not multiples of 8.
pub fn token_limit_to_max_bytes(max_tokens: usize) -> usize {
    let max_base64_chars = max_tokens as f64 / 0.125;
    let max_base64_chars = max_base64_chars.floor();
    (max_base64_chars * 0.75).floor() as usize
}

/// `compressImageBufferWithTokenLimit`.
pub fn compress_image_buffer_with_token_limit(
    codec: &mut dyn ImageCodec,
    image_buffer: &[u8],
    max_tokens: usize,
    original_media_type: Option<&str>,
) -> Result<CompressedImageResult, CompressFailure> {
    compress_image_buffer(
        codec,
        image_buffer,
        token_limit_to_max_bytes(max_tokens),
        original_media_type,
    )
}

/// A base64 image block, the subset of `ImageBlockParam` the resizer reads.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Base64ImageBlock {
    pub media_type: String,
    pub data: String,
}

/// `maybeResizeAndDownsampleImageBlock` — decode the block's base64, run the
/// buffer path, re-encode. A fallback (`ResizeFailureKind::Fallback`) still
/// produces a block, exactly as legacy's catch block returns one; only
/// `ResizeFailureKind::Error` propagates.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn maybe_resize_and_downsample_image_block(
    codec: &mut dyn ImageCodec,
    block: &Base64ImageBlock,
) -> Result<ImageBlockWithDimensions, ResizeFailure> {
    let image_buffer = decode_base64_lenient(&block.data).unwrap_or_default();
    let original_size = image_buffer.len();
    let ext = block.media_type.split('/').nth(1).unwrap_or("png");
    let result = maybe_resize_and_downsample_image_buffer(codec, &image_buffer, original_size, ext);
    let (buffer, media_type, dimensions) = match result {
        Ok(resized) => (resized.buffer, resized.media_type, resized.dimensions),
        Err(failure) => match failure.kind {
            ResizeFailureKind::Fallback {
                buffer,
                media_type_ext,
            } => (buffer, media_type_ext, None),
            ResizeFailureKind::Error(error) => {
                return Err(ResizeFailure {
                    analytics: failure.analytics,
                    kind: ResizeFailureKind::Error(error),
                });
            }
        },
    };
    Ok(ImageBlockWithDimensions {
        block: Base64ImageBlock {
            media_type: format!("image/{media_type}"),
            data: encode_base64(&buffer),
        },
        dimensions,
    })
}

/// `ImageBlockWithDimensions` from the TypeScript.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ImageBlockWithDimensions {
    pub block: Base64ImageBlock,
    pub dimensions: Option<ImageDimensions>,
}

/// Standard-alphabet base64 with `=` padding, matching `Buffer#toString('base64')`.
/// Kept local (rather than using the `base64` crate already in the tree) because
/// the policy tests and the fallback path only need this one encoding shape.
/// `pub(crate)` because the PDF `pages` read arm encodes resized page buffers
/// with it — the same encoder the image `Read` arm's producer already uses.
pub(crate) fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

// ---------------------------------------------------------------------------
// the Read tool's image producer — `readImageWithTokenBudget`
// ---------------------------------------------------------------------------
//
// This is the missing half of `Read`'s advertised image support. Legacy's
// `src/tools/FileReadTool/FileReadTool.ts:866` dispatches every
// `IMAGE_EXTENSIONS` hit (`:188` — png/jpg/jpeg/gif/webp) to
// `readImageWithTokenBudget(resolvedFilePath, maxTokens)` (`:1097-1183`), and
// that function is the only producer of the `type: 'image'` result whose wire
// shape is `mapToolResultToToolResultBlockParam`'s `case 'image'`
// (`FileReadTool.ts:654-668`).
//
// Everything below that producer — format detection, the resize policy, the
// token-budget compression ladder — was already ported and pinned in this
// module. What was missing was the orchestration that calls them, which is
// what this section adds. See `tools::file_tools::read_image_payload` for the
// caller, and `.lane/next-site.md` for why the payload cannot yet become an
// image block on the wire in this increment.

/// `ImageResult['file']` (`FileReadTool.ts:774-782`) — the `file` object of the
/// `type: 'image'` arm of `FileReadTool`'s output union.
///
/// `media_type` is the FULL form (`"image/png"`), because legacy writes
/// `` `image/${mediaType}` `` into it (`createImageResponse`, `:794`) and the
/// mapper copies it straight to `source.media_type` (`:664`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReadFile {
    pub base64: String,
    pub media_type: String,
    pub original_size: usize,
    /// Absent exactly where legacy's `dimensions` is absent: the
    /// over-token-budget arm drops it (`:1146-1153` returns a bare
    /// `{base64, type, originalSize}`), and so does every
    /// `createImageResponse` call that passes no fourth argument.
    pub dimensions: Option<ImageDimensions>,
}

/// `createImageResponse` (`FileReadTool.ts:784-799`).
///
/// `media_type_ext` is the BARE form legacy hands this helper (`"jpeg"`,
/// `"png"`) — this function is what adds the `image/` prefix, so passing
/// `"image/png"` here would produce `"image/image/png"`. The two producers
/// differ and that difference is load-bearing: the resize path yields the bare
/// form (`ResizeResult::media_type`, documented at that struct) while the
/// compression path already yields the full form (`CompressedImageResult::
/// media_type`), so the latter must NOT come through here.
pub fn create_image_response(
    buffer: &[u8],
    media_type_ext: &str,
    original_size: usize,
    dimensions: Option<ImageDimensions>,
) -> ImageReadFile {
    ImageReadFile {
        base64: encode_base64(buffer),
        media_type: format!("image/{}", normalize_media_type(media_type_ext)),
        original_size,
        dimensions,
    }
}

/// `estimatedTokens = Math.ceil(result.file.base64.length * 0.125)`
/// (`FileReadTool.ts:1137`).
///
/// This is the ACTUAL produced base64 length, not a size-derived guess — so it
/// reflects whatever the resize ladder finally emitted, including the
/// catch-branch passthrough of the untouched original bytes.
pub fn estimated_base64_tokens(base64_len: usize) -> usize {
    // Integer form of ceil(n * 0.125) == ceil(n / 8).
    base64_len.div_ceil(8)
}

/// `readImageWithTokenBudget` (`FileReadTool.ts:1097-1183`) over an
/// already-read buffer.
///
/// The caller owns the file read because legacy does it in this function but
/// nothing downstream needs it; `read_image_with_token_budget` is the form that
/// matches legacy's signature exactly.
///
/// Branch order is the TypeScript's, line for line:
/// 1. `originalSize === 0` → `Image file is empty: <path>` (`:1109-1111`), a
///    plain `Error`, thrown before anything else.
/// 2. format detection by MAGIC BYTES, never by the file extension
///    (`:1113-1114`). `detectedFormat` is the bare form.
/// 3. try the standard resize; on `ImageResizeError` RE-THROW, on any other
///    failure fall back to the raw bytes re-typed by magic bytes (`:1118-1134`).
///    In this port the resize function already folds legacy's inner
///    `maybeResizeAndDownsampleImageBuffer` catch into its own
///    `ResizeFailureKind`, so `Error` here *is* that `ImageResizeError`.
/// 4. over the token budget → `compressImageBufferWithTokenLimit` from the SAME
///    buffer, no re-read (`:1138-1153`). That arm drops `dimensions`.
/// 5. compression threw → the hard-coded 400x400 q20 JPEG (`:1157-1174`),
///    which is itself inside a `try`, whose own failure emits the raw bytes.
pub fn image_result_from_bytes(
    image_buffer: &[u8],
    file_path_for_error: &str,
    max_tokens: usize,
    codec: &mut dyn ImageCodec,
) -> Result<ImageReadFile, ImageResizeError> {
    let original_size = image_buffer.len();
    if original_size == 0 {
        return Err(ImageResizeError(format!(
            "Image file is empty: {file_path_for_error}"
        )));
    }

    let detected_media_type = detect_image_format_from_buffer(image_buffer);
    // `detectedMediaType.split('/')[1] || 'png'` — `detect_image_format_from_buffer`
    // only ever returns one of the four `image/<x>` literals, so the `|| 'png'`
    // tail is unreachable in practice; `.unwrap_or("png")` keeps it honest.
    let detected_format = detected_media_type
        .split('/')
        .nth(1)
        .unwrap_or("png")
        .to_string();

    let result = match maybe_resize_and_downsample_image_buffer(
        codec,
        image_buffer,
        original_size,
        &detected_format,
    ) {
        Ok(resized) => create_image_response(
            &resized.buffer,
            &resized.media_type,
            original_size,
            resized.dimensions,
        ),
        Err(failure) => match failure.kind {
            // Legacy: `if (e instanceof ImageResizeError) throw e`.
            ResizeFailureKind::Error(error) => return Err(error),
            // Legacy's own catch would have done
            // `createImageResponse(imageBuffer, detectedFormat, originalSize)`;
            // unreachable through this port because
            // `maybe_resize_and_downsample_image_buffer` already re-types the
            // passthrough itself. Kept so the shape stays total, and pinned by
            // `image_result_uses_the_fallback_media_type_from_the_resize_layer`.
            ResizeFailureKind::Fallback {
                buffer,
                media_type_ext,
            } => create_image_response(&buffer, &media_type_ext, original_size, None),
        },
    };

    if estimated_base64_tokens(result.base64.len()) <= max_tokens {
        return Ok(result);
    }

    // Over budget: aggressive compression from the SAME buffer.
    // `compressImageBufferWithTokenLimit(imageBuffer, maxTokens, detectedMediaType)`.
    let compressed = compress_image_buffer_with_token_limit(
        codec,
        image_buffer,
        max_tokens,
        Some(detected_media_type),
    );
    if let Ok(compressed) = compressed {
        // NOTE the asymmetry being reproduced: this arm assigns
        // `type: compressed.mediaType` DIRECTLY (`:1150`), because
        // `CompressedImageResult.mediaType` is already `image/<x>`. Routing it
        // through `create_image_response` would double the prefix. It also
        // drops `dimensions`, so no `[Image: …]` metadata follows.
        return Ok(ImageReadFile {
            base64: compressed.base64,
            media_type: compressed.media_type,
            original_size,
            dimensions: None,
        });
    }

    // Legacy's inner fallback: `sharp(imageBuffer).resize(400, 400, {fit:
    // 'inside', withoutEnlargement: true}).jpeg({quality: 20})`.
    let last_resort = codec.encode(&EncodeRequest::resized_jpeg(400, 400, 20));
    if let Ok(buffer) = last_resort {
        return Ok(create_image_response(&buffer, "jpeg", original_size, None));
    }

    // Both compression attempts failed: raw bytes, magic-byte re-typed, still
    // over budget. Legacy returns this anyway (`:1177`) — the API gets to
    // reject it, `Read` does not.
    Ok(create_image_response(
        image_buffer,
        &detected_format,
        original_size,
        None,
    ))
}

/// `readImageWithTokenBudget` over a path.
///
/// Legacy's third parameter `maxBytes` (`:1100`, forwarded to
/// `getFsImplementation().readFileBytes(filePath, maxBytes)`) is deliberately
/// The legacy `maxBytes` argument is omitted by both live call sites, but this
/// production path applies its own 64 MiB source ceiling. It opens once, checks
/// that handle, and reads at most the configured cap plus one byte, so a
/// metadata/read race cannot bypass the bound.
///
/// `display_path` is the spelling used in the empty-file error message, which
/// legacy builds from the path it was handed (`:1110`). It is a separate
/// argument because the caller knows which spelling the model should see:
/// `Workspace::resolve_file` canonicalizes to a Windows `\\?\` verbatim path,
/// and legacy's `expandPath` never emits one.
pub fn read_image_with_token_budget(
    file_path: &std::path::Path,
    display_path: &str,
    max_tokens: usize,
) -> Result<ImageReadFile, ImageResizeError> {
    let file = File::open(file_path).map_err(|error| {
        ImageResizeError(format!("could not read {}: {error}", file_path.display()))
    })?;
    read_open_image_with_token_budget(file, file_path, display_path, max_tokens)
}

/// Read from a caller-opened source after workspace path policy checks have
/// been applied to that same handle.
pub(crate) fn read_open_image_with_token_budget(
    file: File,
    file_path: &std::path::Path,
    display_path: &str,
    max_tokens: usize,
) -> Result<ImageReadFile, ImageResizeError> {
    let image_buffer = read_bounded_image_file(file, file_path).map_err(|error| {
        ImageResizeError(format!("could not read {}: {error}", file_path.display()))
    })?;
    let mut codec = NativeImageCodec::new(&image_buffer);
    // Reject a small compressed bomb before the resizer's compatibility
    // fallback can pass its original bytes through to the model. Header-only
    // dimension inspection is bounded by the source-byte cap above.
    if let Ok(metadata) = codec.metadata()
        && let Some((width, height)) = metadata.dimensions()
    {
        check_decoded_dimensions(width, height)
            .map_err(|failure| ImageResizeError(failure.message))?;
    }
    image_result_from_bytes(&image_buffer, display_path, max_tokens, &mut codec)
}

fn check_decoded_dimensions(width: u32, height: u32) -> Result<(), CodecFailure> {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if width > MAX_IMAGE_DECODED_DIMENSION
        || height > MAX_IMAGE_DECODED_DIMENSION
        || pixels > MAX_IMAGE_DECODED_PIXELS
    {
        return Err(CodecFailure {
            code: None,
            message: format!(
                "image dimensions {width}x{height} exceed the decoded image resource limit"
            ),
        });
    }
    Ok(())
}

fn read_bounded_image_file(file: File, file_path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::ErrorKind;

    let file_size = file.metadata()?.len();
    if file_size > MAX_IMAGE_SOURCE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "image source is {} bytes, exceeding the {} byte limit",
                file_size, MAX_IMAGE_SOURCE_BYTES
            ),
        ));
    }

    let capacity = usize::try_from(file_size).map_err(|_| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            "image source size does not fit memory",
        )
    })?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_IMAGE_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IMAGE_SOURCE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "image source grew beyond the {} byte limit while reading {}",
                MAX_IMAGE_SOURCE_BYTES,
                file_path.display()
            ),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod bounded_file_tests {
    use super::*;

    #[test]
    fn path_reader_rejects_sparse_source_over_byte_limit() {
        let file = tempfile::NamedTempFile::new().expect("create sparse image file");
        file.as_file()
            .set_len(MAX_IMAGE_SOURCE_BYTES + 1)
            .expect("make sparse file larger than limit");

        let error = read_image_with_token_budget(file.path(), "large.png", 1_000_000)
            .expect_err("oversized image source must fail before reading");
        assert!(error.0.contains("limit"));
    }

    #[test]
    fn path_reader_keeps_small_png_behavior() {
        let file = tempfile::NamedTempFile::new().expect("create image file");
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                &[0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255],
                2,
                2,
                ExtendedColorType::Rgb8,
            )
            .expect("encode test PNG");
        std::fs::write(file.path(), &png).expect("write test PNG");

        let result = read_image_with_token_budget(file.path(), "small.png", 1_000_000)
            .expect("small PNG remains readable");
        assert_eq!(result.media_type, "image/png");
        assert_eq!(result.original_size, png.len());
        assert_eq!(result.dimensions.unwrap().original_width, Some(2));
    }

    #[test]
    fn path_reader_preserves_small_invalid_input_fallback() {
        let file = tempfile::NamedTempFile::new().expect("create invalid image file");
        std::fs::write(file.path(), b"not an image").expect("write invalid bytes");

        let result = read_image_with_token_budget(file.path(), "invalid.bin", 1_000_000)
            .expect("small invalid input keeps legacy headless pass-through behavior");
        assert_eq!(result.media_type, "image/png");
        assert_eq!(result.original_size, b"not an image".len());
    }

    #[test]
    fn path_reader_rejects_oversized_dimensions_from_header_before_decode() {
        let file = tempfile::NamedTempFile::new().expect("create image file");
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&[0, 0, 0], 1, 1, ExtendedColorType::Rgb8)
            .expect("encode test PNG");
        png[16..20].copy_from_slice(&16_385u32.to_be_bytes());
        let crc = png_crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(file.path(), png).expect("write oversized IHDR");

        let error = read_image_with_token_budget(file.path(), "wide.png", 1_000_000)
            .expect_err("oversized dimensions should fail before pixel decode");
        assert!(error.0.contains("resource limit"));
    }

    #[test]
    fn decoded_dimension_budget_rejects_excess_pixel_count() {
        assert!(check_decoded_dimensions(4_096, 4_096).is_ok());
        let failure = check_decoded_dimensions(4_097, 4_096)
            .expect_err("pixel budget must be enforced before decode");
        assert!(failure.message.contains("resource limit"));
    }

    #[test]
    fn image_reader_limits_remain_in_effect_for_large_resize_inputs() {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&[0; 3 * 128 * 128], 128, 128, ExtendedColorType::Rgb8)
            .expect("encode test PNG");
        let mut codec = NativeImageCodec::new(&png);
        let decoded = codec.decoded().expect("in-budget image decodes");
        assert_eq!((decoded.width(), decoded.height()), (128, 128));
    }

    fn png_crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        !crc
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------
