//! Clipboard image paste — the missing exports of `src/utils/imagePaste.ts`.
//!
//! Ported here: `hasImageInClipboard`, `getImageFromClipboard`,
//! `getImagePathFromClipboard` and `tryReadImageFromPath`, plus the two exported
//! path helpers they share (`isImageFilePath` / `asImageFilePath`) and
//! `IMAGE_EXTENSION_REGEX` as [`has_image_extension`]. `PASTE_THRESHOLD` is
//! re-exported so the paste handler has one source for the 800-character rule.
//!
//! ## Windows native clipboard, not `osascript`/PowerShell
//!
//! Legacy reaches the clipboard through platform commands: `osascript` on
//! darwin, `xclip`/`wl-paste` on Linux and three PowerShell cmdlets on win32
//! (`imagePaste.ts:31-85`). This crate is Windows-only, so the reader talks to
//! the Win32 clipboard directly, like [`crate::pty`] talks to ConPTY: raw
//! `extern "system"` bindings against `user32`/`kernel32`/`gdi32`/`shell32`,
//! no new dependency.
//!
//! * images: `CF_DIB` is a headerless BMP (`BITMAPINFOHEADER` + pixels) and is
//!   decoded by [`image::codecs::bmp::BmpDecoder::new_without_file_header`];
//!   `CF_DIBV5` is the same layout with a 124-byte header; `CF_BITMAP` is an
//!   `HBITMAP` and is converted to a 32bpp `CF_DIB` with `GetDIBits` first.
//!   A 32bpp `BI_RGB` DIB's fourth byte is padding, not alpha, and `image`'s
//!   decoder already ignores it (`RGB32`), so a screenshot does not come back
//!   transparent.
//! * paths: `CF_HDROP`, the format Explorer fills when you copy a file; its
//!   first entry is returned. `CF_UNICODETEXT` is the fallback, which is what
//!   legacy's `Get-Clipboard` returned as `stdout`.
//!
//! ## Deliberate deviations (all one-way, none reachable from darwin)
//!
//! * `hasImageInClipboard` returns a real answer on Windows. Legacy hard-returns
//!   `false` off darwin (`imagePaste.ts:97-99`) because `osascript` was its only
//!   reader; with a native reader the check is now meaningful. No darwin build
//!   exists in this tree, so no platform that legacy served changes behaviour.
//! * `CF_DIBV5` is accepted in addition to the `CF_DIB`/`CF_BITMAP` pair; it is
//!   the same payload with a newer header and is what several screenshot tools
//!   publish today.
//! * The BMP→PNG step uses `image` instead of sharp. Legacy's comment
//!   (`imagePaste.ts:209-210`) says BMP exists because WSL2 copies images as
//!   BMP; the conversion is byte-for-byte a PNG re-encode either way, and the
//!   pixel-level differences of this codec are documented at
//!   [`crate::image_resizer::NativeImageCodec`].
//!
//! ## The seam
//!
//! Every OS call lives behind [`ClipboardReader`]. Production passes
//! [`Win32Clipboard`]; tests pass a fake and never open the real clipboard.
//! The one test that does read the operator's clipboard is `#[ignore]`d and
//! named `real_clipboard_*`.
//!
//! ## Reachable callers
//!
//! The live one is the TUI paste handler (`rust/tty.rs`):
//! `InteractiveState::paste_image_from_clipboard` backs `chat:imagePaste`
//! (`alt+v` on Windows). It reads through the seam, stores the
//! [`image_paste_entry`] record in the prompt's `pastedContents` map and
//! inserts the `[Image #N]` chip, which is legacy's `onImagePaste`
//! (`PromptInput.tsx:1148-1172`) end to end.
//!
//! The attachment feed is the remaining seam: [`crate::attachments`] has
//! `PastedContent` and `build_image_content_block`, but the prompt submit path
//! (`rust/tty.rs`'s `submit`) expands only `[Pasted text #N]` and returns a
//! string, so the stored image records are not yet turned into an `image`
//! block on submit. The record this module produces is exactly the shape the
//! attachment bridge expects, so that conversion is the next step, not a
//! revisit of the clipboard read.

use std::borrow::Cow;
use std::ffi::c_void;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::Duration;

use base64::Engine as _;
use image::codecs::bmp::BmpDecoder;
use image::{DynamicImage, ImageFormat};

use crate::image_resizer::{self, ImageCodec, ImageDimensions, NativeImageCodec, ResizeFailure};

/// `PASTE_THRESHOLD` (`imagePaste.ts:30`): the character count above which a
/// paste is treated as a paste rather than typing. JS `String.length` counts
/// UTF-16 code units, so callers measuring Rust `chars()` undercount astral
/// characters; keeping the constant here documents the unit.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PASTE_THRESHOLD: usize = 800;

/// `IMAGE_EXTENSION_REGEX = /\.(png|jpe?g|gif|webp)$/i` (`imagePaste.ts:270`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// `ImageWithDimensions` (`imagePaste.ts:87-91`). `media_type` is the full MIME
/// string (`image/png`), as `detectImageFormatFromBase64` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageWithDimensions {
    pub base64: String,
    pub media_type: String,
    pub dimensions: Option<ImageDimensions>,
}

/// `tryReadImageFromPath`'s `ImageWithDimensions & { path }`
/// (`imagePaste.ts:351-353`). `path` is the CLEANED text the caller pasted, not
/// the resolved clipboard path legacy swaps in for a bare filename.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ImageFromPath {
    pub path: String,
    pub base64: String,
    pub media_type: String,
    pub dimensions: Option<ImageDimensions>,
}

/// Why [`try_read_image_from_path`] rejected.
///
/// Legacy's only `try`/`catch` in that function wraps the file read
/// (`imagePaste.ts:364-379`); the BMP re-encode (`:388-396`) and the resize
/// (`:401-405`) are outside it, so their failures escape as a rejected
/// promise. The Rust port makes that rejection explicit instead of silently
/// returning `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ImagePasteError {
    /// The BMP→PNG re-encode failed (`sharp(buffer).png()` through)
    /// `getImageProcessor`, `imagePaste.ts:388-396`).
    BmpConversion(String),
    /// `maybeResizeAndDownsampleImageBuffer` threw (`imagePaste.ts:401`).
    Resize(ResizeFailure),
}

/// The injectable OS clipboard. One method per legacy command:
///
/// * [`Self::has_image`] — the win32 `checkImage` arm (`imagePaste.ts:72-75`),
///   i.e. "is `CF_DIB`/`CF_BITMAP` present" without reading the payload.
/// * [`Self::read_image_dib`] — the `saveImage` arm: the image as a
///   `BITMAPINFOHEADER`-prefixed buffer, the exact bytes `GetClipboardData`
///   hands over for `CF_DIB`.
/// * [`Self::read_file_paths`] — `CF_HDROP`.
/// * [`Self::read_text`] — `CF_UNICODETEXT`, which stands in for
///   `Get-Clipboard`'s text output.
pub trait ClipboardReader {
    fn has_image(&self) -> bool;
    fn read_image_dib(&self) -> Option<Vec<u8>>;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn read_file_paths(&self) -> Vec<PathBuf>;
    fn read_text(&self) -> Option<String>;
}

// ---------------------------------------------------------------------------
// pure path helpers — imagePaste.ts:263-344
// ---------------------------------------------------------------------------

/// `removeOuterQuotes` (`imagePaste.ts:277-285`): a matching pair of outer
/// single or double quotes is dropped. Legacy's `slice(1, -1)` on a one-character
/// string yields `""`; the length guard keeps the Rust slice in bounds.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn remove_outer_quotes(text: &str) -> &str {
    let quoted = text.len() >= 2
        && ((text.starts_with('"') && text.ends_with('"'))
            || (text.starts_with('\'') && text.ends_with('\'')));
    if quoted {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

/// `stripBackslashEscapes` (`imagePaste.ts:293-317`) on win32: unchanged.
///
/// Backslashes are path separators here, so legacy returns `path` verbatim
/// before the shell-escape rewrite. That rewrite is unreachable in this crate
/// (no POSIX build, `rust/main.rs:1-2`), so it is not copied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn strip_backslash_escapes(path: &str) -> Cow<'_, str> {
    Cow::Borrowed(path)
}

/// `IMAGE_EXTENSION_REGEX.test(path)` — the extension test alone, without the
/// trim/quote/unescape normalisation. `src/tools/BriefTool/attachments.ts:80`
/// applies exactly this to a full path for its `isImage` flag.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_image_extension(path: &str) -> bool {
    match path.rsplit_once('.') {
        Some((_, extension)) => IMAGE_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known)),
        None => false,
    }
}

/// `isImageFilePath` (`imagePaste.ts:324-328`): trim, drop outer quotes, strip
/// shell escapes, then test the extension.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_image_file_path(text: &str) -> bool {
    let cleaned = remove_outer_quotes(text.trim());
    has_image_extension(&strip_backslash_escapes(cleaned))
}

/// `asImageFilePath` (`imagePaste.ts:335-344`): the cleaned path when it ends in
/// a supported image extension, otherwise `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn as_image_file_path(text: &str) -> Option<String> {
    let cleaned = remove_outer_quotes(text.trim());
    let unescaped = strip_backslash_escapes(cleaned);
    has_image_extension(&unescaped).then(|| unescaped.into_owned())
}

// ---------------------------------------------------------------------------
// the four exports
// ---------------------------------------------------------------------------

/// `hasImageInClipboard` (`imagePaste.ts:96-122`): the cheap presence check.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_image_in_clipboard(clipboard: &dyn ClipboardReader) -> bool {
    clipboard.has_image()
}

/// `getImageFromClipboard` (`imagePaste.ts:124-242`), reduced to the
/// `check → save → read → resize → base64` arm. Every failure returns `None`,
/// matching the `try`/`catch { return null }` that wraps legacy's whole body.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_image_from_clipboard(
    clipboard: &dyn ClipboardReader,
    codec: &mut dyn ImageCodec,
) -> Option<ImageWithDimensions> {
    if !clipboard.has_image() {
        return None;
    }
    let dib = clipboard.read_image_dib()?;
    let png = dib_to_png(&dib).ok()?;
    get_image_from_png(&png, codec).ok()
}

/// [`get_image_from_clipboard`] against any [`ClipboardReader`], with the
/// production pixel layer.
///
/// This is the entry point the TUI handler holds: the reader decides where the
/// DIB comes from (the real clipboard in production, a fixture in tests), and
/// the BMP→PNG and resize steps stay exactly the native ones.
pub fn get_image_from_clipboard_with(
    clipboard: &dyn ClipboardReader,
) -> Option<ImageWithDimensions> {
    if !clipboard.has_image() {
        return None;
    }
    let dib = clipboard.read_image_dib()?;
    let png = dib_to_png(&dib).ok()?;
    let mut codec = NativeImageCodec::new(&png);
    get_image_from_png(&png, &mut codec).ok()
}

/// [`get_image_from_clipboard_with`] against the real clipboard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_image_from_clipboard_native() -> Option<ImageWithDimensions> {
    get_image_from_clipboard_with(&Win32Clipboard::new())
}

/// Shared tail of both clipboard entry points: resize, base64, MIME detect.
fn get_image_from_png(
    png: &[u8],
    codec: &mut dyn ImageCodec,
) -> Result<ImageWithDimensions, ResizeFailure> {
    let resized =
        image_resizer::maybe_resize_and_downsample_image_buffer(codec, png, png.len(), "png")?;
    let base64 = base64::engine::general_purpose::STANDARD.encode(&resized.buffer);
    let media_type = image_resizer::detect_image_format_from_base64(&base64).to_owned();
    Ok(ImageWithDimensions {
        base64,
        media_type,
        dimensions: resized.dimensions,
    })
}

/// `getImagePathFromClipboard` (`imagePaste.ts:244-261`): the clipboard path, or
/// `None` when the clipboard has neither a file nor text.
///
/// `CF_HDROP` is preferred over text because it is the authoritative file
/// reference; text is the `Get-Clipboard` fallback. For a multi-file drop only
/// the first entry is returned, which is the single-screenshot case the caller
/// (`tryReadImageFromPath`'s bare-filename branch) is built for.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_image_path_from_clipboard(clipboard: &dyn ClipboardReader) -> Option<String> {
    if let Some(path) = clipboard.read_file_paths().into_iter().next() {
        return Some(path.to_string_lossy().into_owned());
    }
    let text = clipboard.read_text()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// `tryReadImageFromPath` (`imagePaste.ts:351-416`): read an image file named by
/// pasted text, resolving a bare filename through the clipboard path.
///
/// Legacy's `!imageBuffer` and `length === 0` guards both return `null`; the BMP
/// re-encode and the downsampler are outside its `try`/`catch`, so their
/// failures come back as [`ImagePasteError`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn try_read_image_from_path(
    text: &str,
    clipboard: &dyn ClipboardReader,
    codec: &mut dyn ImageCodec,
) -> Result<Option<ImageFromPath>, ImagePasteError> {
    let Some(image_path) = as_image_file_path(text) else {
        return Ok(None);
    };

    let buffer = if Path::new(&image_path).is_absolute() {
        std::fs::read(&image_path).ok()
    } else {
        // VSCode's terminal pastes only the filename of a file copied into the
        // clipboard, so legacy matches it against the clipboard path's basename
        // (`imagePaste.ts:367-374`).
        match get_image_path_from_clipboard(clipboard) {
            Some(clipboard_path)
                if Path::new(&clipboard_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    == Some(image_path.as_str()) =>
            {
                std::fs::read(&clipboard_path).ok()
            }
            _ => None,
        }
    };
    let Some(buffer) = buffer else {
        return Ok(None);
    };
    if buffer.is_empty() {
        // `logForDebugging('Image file is empty: …', { level: 'warn' })`
        // (`imagePaste.ts:383-385`): a warn-level debug line, not an error.
        return Ok(None);
    }

    let buffer = if is_bmp(&buffer) {
        convert_bmp_to_png(&buffer).map_err(ImagePasteError::BmpConversion)?
    } else {
        buffer
    };

    let extension = Path::new(&image_path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "png".to_owned());
    let resized = image_resizer::maybe_resize_and_downsample_image_buffer(
        codec,
        &buffer,
        buffer.len(),
        &extension,
    )
    .map_err(ImagePasteError::Resize)?;
    let base64 = base64::engine::general_purpose::STANDARD.encode(&resized.buffer);
    let media_type = image_resizer::detect_image_format_from_base64(&base64).to_owned();
    Ok(Some(ImageFromPath {
        path: image_path,
        base64,
        media_type,
        dimensions: resized.dimensions,
    }))
}

/// [`try_read_image_from_path`] against the real clipboard and the production
/// pixel layer. A rejection is logged the way legacy's unhandled rejection is
/// surfaced: the caller only gets `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn try_read_image_from_path_native(text: &str) -> Option<ImageFromPath> {
    let clipboard = Win32Clipboard::new();
    let cleaned = as_image_file_path(text)?;
    let buffer = if Path::new(&cleaned).is_absolute() {
        std::fs::read(&cleaned).ok()?
    } else {
        let clipboard_path = get_image_path_from_clipboard(&clipboard)?;
        if Path::new(&clipboard_path)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(cleaned.as_str())
        {
            return None;
        }
        std::fs::read(&clipboard_path).ok()?
    };
    if buffer.is_empty() {
        return None;
    }
    let buffer = if is_bmp(&buffer) {
        convert_bmp_to_png(&buffer).ok()?
    } else {
        buffer
    };
    let extension = Path::new(&cleaned)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "png".to_owned());
    let mut codec = NativeImageCodec::new(&buffer);
    let resized = image_resizer::maybe_resize_and_downsample_image_buffer(
        &mut codec,
        &buffer,
        buffer.len(),
        &extension,
    )
    .ok()?;
    let base64 = base64::engine::general_purpose::STANDARD.encode(&resized.buffer);
    let media_type = image_resizer::detect_image_format_from_base64(&base64).to_owned();
    Some(ImageFromPath {
        path: cleaned,
        base64,
        media_type,
        dimensions: resized.dimensions,
    })
}

// ---------------------------------------------------------------------------
// the pasted-content wire shape
// ---------------------------------------------------------------------------

/// `formatImageRef` (`src/history.ts:59`): the chip legacy inserts at the caret.
pub fn format_image_ref(id: u64) -> String {
    format!("[Image #{id}]")
}

/// `onImagePaste`'s `PastedContent` record (`PromptInput.tsx:1148-1172`), which
/// is what both the prompt's `pastedContents` map and its history entry store.
///
/// `filename` defaults to `'Pasted image'`; `dimensions` and `sourcePath` are
/// keyed only when present, exactly where legacy's `undefined` drops the key on
/// `JSON.stringify`.
pub fn image_paste_entry(
    id: u64,
    image: &ImageWithDimensions,
    filename: Option<&str>,
    source_path: Option<&str>,
) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert("id".to_owned(), serde_json::json!(id));
    entry.insert("type".to_owned(), serde_json::json!("image"));
    entry.insert("content".to_owned(), serde_json::json!(image.base64));
    entry.insert("mediaType".to_owned(), serde_json::json!(image.media_type));
    entry.insert(
        "filename".to_owned(),
        serde_json::json!(filename.unwrap_or("Pasted image")),
    );
    if let Some(dimensions) = image.dimensions {
        entry.insert("dimensions".to_owned(), dimensions_json(dimensions));
    }
    if let Some(source_path) = source_path {
        entry.insert("sourcePath".to_owned(), serde_json::json!(source_path));
    }
    serde_json::Value::Object(entry)
}

/// `ImageDimensions` (`imageResizer.ts:138-143`) as the camelCase record legacy
/// stores on `PastedContent.dimensions`.
fn dimensions_json(dimensions: ImageDimensions) -> serde_json::Value {
    let mut value = serde_json::Map::new();
    let fields = [
        ("originalWidth", dimensions.original_width),
        ("originalHeight", dimensions.original_height),
        ("displayWidth", dimensions.display_width),
        ("displayHeight", dimensions.display_height),
    ];
    for (key, field) in fields {
        if let Some(field) = field {
            value.insert(key.to_owned(), serde_json::json!(field));
        }
    }
    serde_json::Value::Object(value)
}

// ---------------------------------------------------------------------------
// image formats
// ---------------------------------------------------------------------------

/// `imagePaste.ts:211-215`: the BMP magic legacy checks before re-encoding.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_bmp(buffer: &[u8]) -> bool {
    buffer.len() >= 2 && buffer[0] == 0x42 && buffer[1] == 0x4d
}

/// `sharp(buffer).png().toBuffer()` for a `.bmp`-magic buffer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn convert_bmp_to_png(buffer: &[u8]) -> Result<Vec<u8>, String> {
    let image = image::load_from_memory_with_format(buffer, ImageFormat::Bmp)
        .map_err(|error| error.to_string())?;
    encode_png(&image)
}

/// `CF_DIB` → PNG. A DIB is a BMP without its 14-byte `BITMAPFILEHEADER`, which
/// is exactly what `BmpDecoder::new_without_file_header` expects; the decoder
/// ignores the 4th byte of a 32bpp `BI_RGB` pixel.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    let decoder =
        BmpDecoder::new_without_file_header(Cursor::new(dib)).map_err(|error| error.to_string())?;
    let image = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    encode_png(&image)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Win32 clipboard — the production ClipboardReader
// ---------------------------------------------------------------------------

const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
const GMEM_MOVEABLE: u32 = 0x0002;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
/// `OpenClipboard` fails with `ERROR_ACCESS_DENIED` while another process holds
/// the clipboard; Explorer and screenshots often hold it for a few ms.
const CLIPBOARD_OPEN_ATTEMPTS: usize = 5;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(10);

#[repr(C)]
#[derive(Clone, Copy)]
struct Bitmap {
    bm_type: i32,
    bm_width: i32,
    bm_height: i32,
    bm_width_bytes: i32,
    bm_planes: u16,
    bm_bits_pixel: u16,
    bm_bits: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(owner: *mut c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn GetDC(window: *mut c_void) -> *mut c_void;
    fn ReleaseDC(window: *mut c_void, device_context: *mut c_void) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalFree(memory: *mut c_void) -> *mut c_void;
    fn GlobalLock(memory: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(memory: *mut c_void) -> i32;
    fn GlobalSize(memory: *mut c_void) -> usize;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetObjectW(object: *mut c_void, size: i32, out: *mut c_void) -> i32;
    fn GetDIBits(
        device_context: *mut c_void,
        bitmap: *mut c_void,
        start_scan: u32,
        scan_lines: u32,
        bits: *mut c_void,
        info: *mut c_void,
        usage: u32,
    ) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn DragQueryFileW(drop: *mut c_void, index: u32, file: *mut u16, length: u32) -> u32;
}

/// The real Windows clipboard, opened and closed around each read.
///
/// The handle returned by `GetClipboardData` is only valid while the clipboard
/// is open, so every payload is copied out inside [`Self::with_open`] before
/// `CloseClipboard`.
pub struct Win32Clipboard;

/// The composer must distinguish an empty/image-only clipboard from a failed
/// read before deciding whether a native synthetic newline can be a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipboardTextRead {
    Text(String),
    NoText,
    Unavailable,
}

fn read_clipboard_text_once(
    open: impl FnOnce() -> bool,
    close: impl FnOnce(),
    has_text: impl FnOnce() -> bool,
    read: impl FnOnce() -> Option<String>,
) -> ClipboardTextRead {
    if !open() {
        return ClipboardTextRead::Unavailable;
    }
    let result = if has_text() {
        read().map_or(ClipboardTextRead::Unavailable, ClipboardTextRead::Text)
    } else {
        ClipboardTextRead::NoText
    };
    close();
    result
}

impl Win32Clipboard {
    pub fn new() -> Self {
        Self
    }

    /// One nonblocking attempt for the composer broker, which owns its own
    /// bounded retry clock. Other ClipboardReader callers keep with_open's
    /// existing retry behavior.
    pub(crate) fn try_read_text(&self) -> ClipboardTextRead {
        read_clipboard_text_once(
            || unsafe { OpenClipboard(null_mut()) != 0 },
            || unsafe {
                CloseClipboard();
            },
            || unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 },
            || {
                let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
                if handle.is_null() {
                    None
                } else {
                    unsafe { unicode_text(handle) }
                }
            },
        )
    }

    /// Run `read` with the clipboard open, retrying while another process holds
    /// it. `None` means the clipboard could not be opened at all.
    fn with_open<T>(read: impl FnOnce() -> T) -> Option<T> {
        for attempt in 0..CLIPBOARD_OPEN_ATTEMPTS {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                let value = read();
                unsafe {
                    CloseClipboard();
                }
                return Some(value);
            }
            if attempt + 1 < CLIPBOARD_OPEN_ATTEMPTS {
                sleep(CLIPBOARD_RETRY_DELAY);
            }
        }
        None
    }

    /// Write `text` as `CF_UNICODETEXT`, replacing the clipboard contents.
    ///
    /// This is the native replacement for `clip.exe` in
    /// [`crate::tty::clipboard::copy_native`]. Returns whether the system
    /// accepted the handle; a failure leaves the clipboard untouched where
    /// possible. Side-effecting by design — tests must not call it.
    pub fn write_text(&self, text: &str) -> bool {
        Self::with_open(|| {
            if unsafe { EmptyClipboard() } == 0 {
                return false;
            }
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = units.len() * std::mem::size_of::<u16>();
            let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
            if handle.is_null() {
                return false;
            }
            let pointer = unsafe { GlobalLock(handle) };
            if pointer.is_null() {
                unsafe {
                    GlobalFree(handle);
                }
                return false;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
                GlobalUnlock(handle);
                let stored = SetClipboardData(CF_UNICODETEXT, handle);
                if stored.is_null() {
                    GlobalFree(handle);
                    return false;
                }
            }
            true
        })
        .unwrap_or(false)
    }
}

impl Default for Win32Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardReader for Win32Clipboard {
    fn has_image(&self) -> bool {
        Self::with_open(|| {
            [CF_DIB, CF_DIBV5, CF_BITMAP]
                .iter()
                .any(|format| unsafe { IsClipboardFormatAvailable(*format) } != 0)
        })
        .unwrap_or(false)
    }

    fn read_image_dib(&self) -> Option<Vec<u8>> {
        Self::with_open(|| {
            for format in [CF_DIB, CF_DIBV5] {
                if unsafe { IsClipboardFormatAvailable(format) } == 0 {
                    continue;
                }
                let handle = unsafe { GetClipboardData(format) };
                if handle.is_null() {
                    continue;
                }
                if let Some(bytes) = unsafe { global_bytes(handle) } {
                    return Some(bytes);
                }
            }
            if unsafe { IsClipboardFormatAvailable(CF_BITMAP) } != 0 {
                let bitmap = unsafe { GetClipboardData(CF_BITMAP) };
                if !bitmap.is_null() {
                    return unsafe { dib_from_bitmap(bitmap) };
                }
            }
            None
        })
        .flatten()
    }

    fn read_file_paths(&self) -> Vec<PathBuf> {
        Self::with_open(|| {
            if unsafe { IsClipboardFormatAvailable(CF_HDROP) } == 0 {
                return Vec::new();
            }
            let drop = unsafe { GetClipboardData(CF_HDROP) };
            if drop.is_null() {
                return Vec::new();
            }
            unsafe { hdrop_paths(drop) }
        })
        .unwrap_or_default()
    }

    fn read_text(&self) -> Option<String> {
        Self::with_open(|| {
            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                return None;
            }
            let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if handle.is_null() {
                return None;
            }
            unsafe { unicode_text(handle) }
        })
        .flatten()
    }
}

/// Copy a clipboard global-memory payload out while the clipboard is open.
unsafe fn global_bytes(handle: *mut c_void) -> Option<Vec<u8>> {
    let size = unsafe { GlobalSize(handle) };
    if size == 0 {
        return None;
    }
    let pointer = unsafe { GlobalLock(handle) };
    if pointer.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(pointer as *const u8, size) }.to_vec();
    unsafe {
        GlobalUnlock(handle);
    }
    Some(bytes)
}

/// `CF_UNICODETEXT` → `String`, stopping at the first NUL.
unsafe fn unicode_text(handle: *mut c_void) -> Option<String> {
    let size = unsafe { GlobalSize(handle) } / 2;
    if size == 0 {
        return None;
    }
    let pointer = unsafe { GlobalLock(handle) };
    if pointer.is_null() {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(pointer as *const u16, size) };
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]);
    unsafe {
        GlobalUnlock(handle);
    }
    Some(text)
}

/// `CF_HDROP` → the dropped paths, in clipboard order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
unsafe fn hdrop_paths(drop: *mut c_void) -> Vec<PathBuf> {
    let count = unsafe { DragQueryFileW(drop, u32::MAX, null_mut(), 0) };
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let length = unsafe { DragQueryFileW(drop, index, null_mut(), 0) };
        if length == 0 {
            continue;
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let written = unsafe { DragQueryFileW(drop, index, buffer.as_mut_ptr(), length + 1) };
        buffer.truncate(written as usize);
        paths.push(PathBuf::from(String::from_utf16_lossy(&buffer)));
    }
    paths
}

/// `CF_BITMAP` (`HBITMAP`) → a 32bpp `CF_DIB`.
///
/// `GetDIBits` is called twice: once with `bits == NULL` to let Windows fill the
/// header (and `biSizeImage`), then once into the pixel buffer. The header is
/// written to the front of the result so [`dib_to_png`] sees a plain
/// `BITMAPINFOHEADER + pixels` payload.
unsafe fn dib_from_bitmap(bitmap: *mut c_void) -> Option<Vec<u8>> {
    let mut source = Bitmap {
        bm_type: 0,
        bm_width: 0,
        bm_height: 0,
        bm_width_bytes: 0,
        bm_planes: 0,
        bm_bits_pixel: 0,
        bm_bits: null_mut(),
    };
    let object_size = std::mem::size_of::<Bitmap>() as i32;
    let got = unsafe {
        GetObjectW(
            bitmap,
            object_size,
            &mut source as *mut Bitmap as *mut c_void,
        )
    };
    if got == 0 || source.bm_width <= 0 || source.bm_height <= 0 {
        return None;
    }
    let width = source.bm_width;
    let height = source.bm_height;

    let device_context = unsafe { GetDC(null_mut()) };
    if device_context.is_null() {
        return None;
    }

    let mut header = BitmapInfoHeader {
        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
        bi_width: width,
        bi_height: height,
        bi_planes: 1,
        bi_bit_count: 32,
        bi_compression: BI_RGB,
        bi_size_image: 0,
        bi_x_pels_per_meter: 0,
        bi_y_pels_per_meter: 0,
        bi_clr_used: 0,
        bi_clr_important: 0,
    };
    let info = &mut header as *mut BitmapInfoHeader as *mut c_void;

    let lines = unsafe {
        GetDIBits(
            device_context,
            bitmap,
            0,
            height as u32,
            null_mut(),
            info,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        unsafe {
            ReleaseDC(null_mut(), device_context);
        }
        return None;
    }

    let stride = width as usize * 4;
    let image_size = stride * height as usize;
    let header_size = std::mem::size_of::<BitmapInfoHeader>();
    let mut dib = vec![0u8; header_size + image_size];
    header.bi_size_image = image_size as u32;
    let bits = unsafe { dib.as_mut_ptr().add(header_size) as *mut c_void };
    let lines = unsafe {
        GetDIBits(
            device_context,
            bitmap,
            0,
            height as u32,
            bits,
            info,
            DIB_RGB_COLORS,
        )
    };
    unsafe {
        ReleaseDC(null_mut(), device_context);
    }
    if lines == 0 {
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            &header as *const BitmapInfoHeader as *const u8,
            dib.as_mut_ptr(),
            header_size,
        );
    }
    Some(dib)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A [`ClipboardReader`] with settable payloads, shared by this module's
    /// tests and the TUI paste-handler test.
    pub(crate) struct FakeClipboard {
        pub(crate) image: Option<Vec<u8>>,
        pub(crate) files: Vec<PathBuf>,
        pub(crate) text: Option<String>,
    }

    impl ClipboardReader for FakeClipboard {
        fn has_image(&self) -> bool {
            self.image.is_some()
        }
        fn read_image_dib(&self) -> Option<Vec<u8>> {
            self.image.clone()
        }
        fn read_file_paths(&self) -> Vec<PathBuf> {
            self.files.clone()
        }
        fn read_text(&self) -> Option<String> {
            self.text.clone()
        }
    }

    /// A 1×1 24-bpp `BI_RGB` DIB: 40-byte `BITMAPINFOHEADER` plus one padded
    /// pixel row (BGR + pad). `CF_DIB` hands over exactly this shape.
    pub(crate) fn one_pixel_dib() -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&1i32.to_le_bytes()); // biWidth
        dib.extend_from_slice(&1i32.to_le_bytes()); // biHeight
        dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib.extend_from_slice(&4u32.to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&0i32.to_le_bytes()); // x ppm
        dib.extend_from_slice(&0i32.to_le_bytes()); // y ppm
        dib.extend_from_slice(&0u32.to_le_bytes()); // clrUsed
        dib.extend_from_slice(&0u32.to_le_bytes()); // clrImportant
        dib.extend_from_slice(&[0x00, 0x00, 0xff, 0x00]); // red + padding
        dib
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeClipboard, one_pixel_dib};
    use super::*;

    #[test]
    fn clipboard_text_unavailable_does_not_touch_unopened_payload() {
        assert_eq!(
            read_clipboard_text_once(
                || false,
                || panic!("closed an unopened clipboard"),
                || panic!("queried an unopened clipboard"),
                || panic!("read an unopened clipboard"),
            ),
            ClipboardTextRead::Unavailable
        );
    }

    #[test]
    fn clipboard_text_no_format_is_readable_without_retry_or_payload_read() {
        let closes = std::cell::Cell::new(0);
        assert_eq!(
            read_clipboard_text_once(
                || true,
                || closes.set(closes.get() + 1),
                || false,
                || panic!("image-only clipboard tried to read text"),
            ),
            ClipboardTextRead::NoText
        );
        assert_eq!(closes.get(), 1);
    }

    #[test]
    fn clipboard_text_empty_value_and_failed_payload_have_distinct_results() {
        for (text, expected) in [
            (Some(String::new()), ClipboardTextRead::Text(String::new())),
            (
                Some("abc\r\n".to_owned()),
                ClipboardTextRead::Text("abc\r\n".to_owned()),
            ),
            (None, ClipboardTextRead::Unavailable),
        ] {
            let closes = std::cell::Cell::new(0);
            assert_eq!(
                read_clipboard_text_once(
                    || true,
                    || closes.set(closes.get() + 1),
                    || true,
                    || text,
                ),
                expected
            );
            assert_eq!(closes.get(), 1);
        }
    }

    #[test]
    fn image_extensions_match_the_legacy_regex() {
        assert!(has_image_extension("a.png"));
        assert!(has_image_extension("A.JPEG"));
        assert!(has_image_extension("x.webp"));
        assert!(!has_image_extension("x.txt"));
        assert!(!has_image_extension("png"));
        assert!(!has_image_extension("x.png.bak"));
    }

    #[test]
    fn a_quoted_image_path_is_unwrapped() {
        assert_eq!(
            as_image_file_path("\"C:/shots/one.PNG\"").as_deref(),
            Some("C:/shots/one.PNG")
        );
        assert_eq!(
            as_image_file_path(r"C:/shots/one.jpeg").as_deref(),
            Some("C:/shots/one.jpeg")
        );
        assert_eq!(as_image_file_path("plain text"), None);
    }

    #[test]
    fn the_paste_entry_omits_absent_keys() {
        let image = ImageWithDimensions {
            base64: "AAAA".to_owned(),
            media_type: "image/png".to_owned(),
            dimensions: None,
        };
        let entry = image_paste_entry(7, &image, None, None);
        assert_eq!(entry["id"], 7);
        assert_eq!(entry["type"], "image");
        assert_eq!(entry["filename"], "Pasted image");
        assert!(entry.get("dimensions").is_none());
        assert!(entry.get("sourcePath").is_none());
        assert_eq!(format_image_ref(7), "[Image #7]");
    }

    #[test]
    fn a_dib_is_reencoded_as_png() {
        let png = dib_to_png(&one_pixel_dib()).expect("the DIB must decode");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn the_injectable_seam_reaches_the_native_codec() {
        let clipboard = FakeClipboard {
            image: Some(one_pixel_dib()),
            files: Vec::new(),
            text: None,
        };
        let image = get_image_from_clipboard_with(&clipboard)
            .expect("the reader seam must turn the DIB into an image");
        assert_eq!(image.media_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&image.base64)
            .expect("the entry content is base64");
        assert_eq!(&decoded[..8], b"\x89PNG\r\n\x1a\n");

        let empty = FakeClipboard {
            image: None,
            files: Vec::new(),
            text: None,
        };
        assert!(get_image_from_clipboard_with(&empty).is_none());
    }

    #[test]
    fn the_paste_entry_carries_dimensions_and_source_path() {
        let image = ImageWithDimensions {
            base64: "AAAA".to_owned(),
            media_type: "image/png".to_owned(),
            dimensions: Some(ImageDimensions {
                original_width: Some(640),
                original_height: Some(480),
                display_width: Some(320),
                display_height: Some(240),
            }),
        };
        let entry = image_paste_entry(9, &image, Some("shot.png"), Some(r"C:/shots/shot.png"));
        assert_eq!(
            entry,
            serde_json::json!({
                "id": 9,
                "type": "image",
                "content": "AAAA",
                "mediaType": "image/png",
                "filename": "shot.png",
                "dimensions": {
                    "originalWidth": 640,
                    "originalHeight": 480,
                    "displayWidth": 320,
                    "displayHeight": 240,
                },
                "sourcePath": r"C:/shots/shot.png",
            })
        );
    }

    #[test]
    fn the_clipboard_seam_reads_dib_paths_and_text() {
        let with_image = FakeClipboard {
            image: Some(one_pixel_dib()),
            files: Vec::new(),
            text: None,
        };
        assert!(has_image_in_clipboard(&with_image));
        let png = dib_to_png(&one_pixel_dib()).expect("the DIB must decode");
        let mut codec = crate::image_resizer::NativeImageCodec::new(&png);
        let image = get_image_from_clipboard(&with_image, &mut codec)
            .expect("the seam must turn the DIB into an image");
        assert_eq!(image.media_type, "image/png");
        assert!(!image.base64.is_empty());

        let files = FakeClipboard {
            image: None,
            files: vec![PathBuf::from(r"C:/shots/one.png")],
            text: Some("ignored".to_owned()),
        };
        assert!(!has_image_in_clipboard(&files));
        assert_eq!(
            get_image_path_from_clipboard(&files).as_deref(),
            Some(r"C:/shots/one.png")
        );

        let text_only = FakeClipboard {
            image: None,
            files: Vec::new(),
            text: Some("  C:/shots/two.png \n".to_owned()),
        };
        assert_eq!(
            get_image_path_from_clipboard(&text_only).as_deref(),
            Some("C:/shots/two.png")
        );
        assert_eq!(
            get_image_path_from_clipboard(&FakeClipboard {
                image: None,
                files: Vec::new(),
                text: Some("   ".to_owned()),
            }),
            None
        );
    }
}
