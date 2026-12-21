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
//! [`Win32Clipboard`]; pure tests pass a fake and never open the real clipboard.
//! Native clipboard runtime coverage is separate and requires a Windows desktop
//! with an operator-provided clipboard.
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
use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::Duration;

use base64::Engine as _;
use image::codecs::bmp::BmpDecoder;
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageFormat, Luma, Rgb, Rgba};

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
    checked_clipboard_payload_size(dib.len(), MAX_DIB_ALLOCATION_BYTES)
        .ok_or_else(|| "DIB payload exceeds allocation limit".to_owned())?;
    let decoder =
        BmpDecoder::new_without_file_header(Cursor::new(dib)).map_err(|error| error.to_string())?;
    let (width, height) = decoder.dimensions();
    let color_type = decoder.color_type();
    let decoded_size = checked_dib_decoded_size(decoder.total_bytes())
        .ok_or_else(|| "decoded DIB exceeds allocation limit".to_owned())?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(decoded_size)
        .map_err(|error| error.to_string())?;
    pixels.resize(decoded_size, 0);
    decoder
        .read_image(&mut pixels)
        .map_err(|error| error.to_string())?;
    let image = match color_type {
        ColorType::L8 => DynamicImage::ImageLuma8(
            ImageBuffer::<Luma<u8>, Vec<u8>>::from_raw(width, height, pixels)
                .ok_or_else(|| "invalid decoded DIB dimensions".to_owned())?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(width, height, pixels)
                .ok_or_else(|| "invalid decoded DIB dimensions".to_owned())?,
        ),
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, pixels)
                .ok_or_else(|| "invalid decoded DIB dimensions".to_owned())?,
        ),
        _ => return Err("unsupported decoded DIB color type".to_owned()),
    };
    encode_png(&image)
}

struct FallibleVecWriter {
    bytes: Vec<u8>,
    position: usize,
}

impl FallibleVecWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            position: 0,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for FallibleVecWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let end = self.position.checked_add(buffer.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "write position overflow")
        })?;
        if end > self.bytes.len() {
            self.bytes
                .try_reserve(end - self.bytes.len())
                .map_err(io::Error::other)?;
            self.bytes.resize(end, 0);
        }
        self.bytes[self.position..end].copy_from_slice(buffer);
        self.position = end;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for FallibleVecWriter {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => usize::try_from(position).map_err(io::Error::other)?,
            SeekFrom::Current(offset) => seek_position(self.position, offset)?,
            SeekFrom::End(offset) => seek_position(self.bytes.len(), offset)?,
        };
        self.position = position;
        u64::try_from(position).map_err(io::Error::other)
    }
}

fn seek_position(base: usize, offset: i64) -> io::Result<usize> {
    (base as i128)
        .checked_add(i128::from(offset))
        .filter(|position| *position >= 0)
        .and_then(|position| usize::try_from(position).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek position"))
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = FallibleVecWriter::new();
    image
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(out.into_inner())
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

const DIB_BITS_PER_PIXEL: u16 = 32;
const MAX_BITMAP_DIMENSION: i32 = 16_384;
const MAX_DIB_ALLOCATION_BYTES: usize = 256 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;
const MAX_HDROP_FILES: u32 = 1024;
const MAX_HDROP_PATH_UNITS: usize = 32_766;
const MAX_HDROP_TOTAL_PATH_BYTES: usize = 1024 * 1024;

fn checked_clipboard_payload_size(size: usize, maximum: usize) -> Option<usize> {
    (size != 0 && size <= maximum).then_some(size)
}

fn checked_utf16_payload_units(size: usize) -> Option<usize> {
    let size = checked_clipboard_payload_size(size, MAX_CLIPBOARD_TEXT_BYTES)?;
    let unit_size = std::mem::size_of::<u16>();
    (size % unit_size == 0).then_some(size / unit_size)
}

fn checked_utf16_allocation_size(content_units: usize) -> Option<(usize, usize)> {
    let allocation_units = content_units.checked_add(1)?;
    let bytes = allocation_units.checked_mul(std::mem::size_of::<u16>())?;
    (bytes <= MAX_CLIPBOARD_TEXT_BYTES).then_some((allocation_units, bytes))
}

fn prepare_clipboard_text(text: &str) -> Option<(Vec<u16>, usize)> {
    let content_units = text.encode_utf16().count();
    let (allocation_units, bytes) = checked_utf16_allocation_size(content_units)?;
    let mut units = Vec::new();
    units.try_reserve_exact(allocation_units).ok()?;
    units.extend(text.encode_utf16());
    units.push(0);
    Some((units, bytes))
}

fn checked_utf16_string(units: &[u16]) -> Option<String> {
    let mut bytes: usize = 0;
    for decoded in char::decode_utf16(units.iter().copied()) {
        bytes = bytes.checked_add(decoded.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())?;
    }
    let mut text = String::new();
    text.try_reserve_exact(bytes).ok()?;
    for decoded in char::decode_utf16(units.iter().copied()) {
        text.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    Some(text)
}

fn try_path_buf(path: String) -> Option<PathBuf> {
    let mut path_buf = PathBuf::new();
    path_buf.try_reserve(path.len()).ok()?;
    path_buf.push(path);
    Some(path_buf)
}

fn checked_hdrop_file_count(count: u32) -> Option<usize> {
    if count > MAX_HDROP_FILES {
        return None;
    }
    usize::try_from(count).ok()
}

fn checked_hdrop_path_buffer(length: u32, total_path_bytes: usize) -> Option<(usize, usize, u32)> {
    let path_units = usize::try_from(length).ok()?;
    if path_units == 0 || path_units > MAX_HDROP_PATH_UNITS {
        return None;
    }
    let buffer_units = path_units.checked_add(1)?;
    let buffer_bytes = buffer_units.checked_mul(std::mem::size_of::<u16>())?;
    let total_path_bytes = total_path_bytes.checked_add(buffer_bytes)?;
    if total_path_bytes > MAX_HDROP_TOTAL_PATH_BYTES {
        return None;
    }
    let buffer_length = length.checked_add(1)?;
    Some((buffer_units, total_path_bytes, buffer_length))
}

fn checked_dib_decoded_size(size: u64) -> Option<usize> {
    let size = usize::try_from(size).ok()?;
    (size != 0 && size <= MAX_DIB_ALLOCATION_BYTES).then_some(size)
}

fn try_zeroed_bytes(size: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    Some(bytes)
}

#[derive(Debug, PartialEq, Eq)]
struct DibLayout {
    height: u32,
    image_size: u32,
    header_size: usize,
    allocation_size: usize,
}

fn checked_dib_layout(width: i32, height: i32) -> Option<DibLayout> {
    if width <= 0 || height <= 0 || width > MAX_BITMAP_DIMENSION || height > MAX_BITMAP_DIMENSION {
        return None;
    }
    checked_dib_layout_usize(usize::try_from(width).ok()?, usize::try_from(height).ok()?)
}

fn checked_dib_layout_usize(width: usize, height: usize) -> Option<DibLayout> {
    if width == 0 || height == 0 {
        return None;
    }
    let stride = width.checked_mul(usize::from(DIB_BITS_PER_PIXEL / 8))?;
    let image_size = stride.checked_mul(height)?;
    let header_size = std::mem::size_of::<BitmapInfoHeader>();
    let allocation_size = header_size.checked_add(image_size)?;
    if allocation_size > MAX_DIB_ALLOCATION_BYTES {
        return None;
    }
    Some(DibLayout {
        height: u32::try_from(height).ok()?,
        image_size: u32::try_from(image_size).ok()?,
        header_size,
        allocation_size,
    })
}

fn rgb32_bitmap_info_header(width: i32, height: i32) -> BitmapInfoHeader {
    BitmapInfoHeader {
        bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
        bi_width: width,
        bi_height: height,
        bi_planes: 1,
        bi_bit_count: DIB_BITS_PER_PIXEL,
        bi_compression: BI_RGB,
        bi_size_image: 0,
        bi_x_pels_per_meter: 0,
        bi_y_pels_per_meter: 0,
        bi_clr_used: 0,
        bi_clr_important: 0,
    }
}

fn dib_write_is_complete(lines: i32, expected_height: u32) -> bool {
    u32::try_from(lines).ok() == Some(expected_height)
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
            || {
                // SAFETY: A null owner is accepted by `OpenClipboard`.
                unsafe { OpenClipboard(null_mut()) != 0 }
            },
            || {
                // SAFETY: `read_clipboard_text_once` calls this only after a
                // successful open, and calls it exactly once.
                unsafe {
                    CloseClipboard();
                }
            },
            || {
                // SAFETY: Format availability has no pointer preconditions.
                unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 }
            },
            || {
                // SAFETY: The clipboard is open for the duration of this read.
                let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
                if handle.is_null() {
                    None
                } else {
                    // SAFETY: `handle` is the live global-memory handle returned
                    // by `GetClipboardData`; it remains valid until close.
                    unsafe { unicode_text(handle) }
                }
            },
        )
    }

    /// Run `read` with the clipboard open, retrying while another process holds
    /// it. `None` means the clipboard could not be opened at all.
    fn with_open<T>(read: impl FnOnce() -> T) -> Option<T> {
        for attempt in 0..CLIPBOARD_OPEN_ATTEMPTS {
            // SAFETY: A null owner is accepted by `OpenClipboard`.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                let value = read();
                // SAFETY: This branch owns one successful clipboard open, and
                // closes it before returning.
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
        let Some((units, bytes)) = prepare_clipboard_text(text) else {
            return false;
        };
        // SAFETY: `bytes` is the checked requested allocation size; a null
        // result is handled before the handle is used.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: `handle` is a live movable global-memory allocation.
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            // SAFETY: Locking failed, so this thread still owns `handle` and
            // must release it.
            unsafe {
                GlobalFree(handle);
            }
            return false;
        }
        // SAFETY: The locked allocation is `units.len()` UTF-16 units long,
        // the source is valid for that length, and the regions do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
            GlobalUnlock(handle);
        }
        match Self::with_open(|| {
            // SAFETY: `with_open` owns a successful clipboard open here.
            if unsafe { EmptyClipboard() } == 0 {
                // SAFETY: Ownership has not transferred to the clipboard.
                unsafe {
                    GlobalFree(handle);
                }
                return false;
            }
            // SAFETY: Clipboard ownership transfers only on success.
            let stored = unsafe { SetClipboardData(CF_UNICODETEXT, handle) };
            if stored.is_null() {
                // SAFETY: On failure the caller still owns and frees the handle.
                unsafe {
                    GlobalFree(handle);
                }
                return false;
            }
            true
        }) {
            Some(stored) => stored,
            None => {
                // SAFETY: The clipboard was never opened, so ownership remains here.
                unsafe {
                    GlobalFree(handle);
                }
                false
            }
        }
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
            [CF_DIB, CF_DIBV5, CF_BITMAP].iter().any(|format| {
                // SAFETY: Format availability has no pointer preconditions.
                unsafe { IsClipboardFormatAvailable(*format) != 0 }
            })
        })
        .unwrap_or(false)
    }

    fn read_image_dib(&self) -> Option<Vec<u8>> {
        Self::with_open(|| {
            for format in [CF_DIB, CF_DIBV5] {
                // SAFETY: Format availability has no pointer preconditions.
                if unsafe { IsClipboardFormatAvailable(format) } == 0 {
                    continue;
                }
                // SAFETY: The clipboard remains open while the handle is used.
                let handle = unsafe { GetClipboardData(format) };
                if handle.is_null() {
                    continue;
                }
                // SAFETY: `handle` is the live global-memory handle returned by
                // `GetClipboardData`; it is copied before the clipboard closes.
                if let Some(bytes) = unsafe { global_bytes(handle, MAX_DIB_ALLOCATION_BYTES) } {
                    return Some(bytes);
                }
            }
            // SAFETY: Format availability has no pointer preconditions.
            if unsafe { IsClipboardFormatAvailable(CF_BITMAP) } != 0 {
                // SAFETY: The clipboard remains open while the handle is used.
                let bitmap = unsafe { GetClipboardData(CF_BITMAP) };
                if !bitmap.is_null() {
                    // SAFETY: `bitmap` is the `HBITMAP` returned for `CF_BITMAP`
                    // and remains valid until this open clipboard is closed.
                    return unsafe { dib_from_bitmap(bitmap) };
                }
            }
            None
        })
        .flatten()
    }

    fn read_file_paths(&self) -> Vec<PathBuf> {
        Self::with_open(|| {
            // SAFETY: Format availability has no pointer preconditions.
            if unsafe { IsClipboardFormatAvailable(CF_HDROP) } == 0 {
                return Vec::new();
            }
            // SAFETY: The clipboard remains open while the handle is used.
            let drop = unsafe { GetClipboardData(CF_HDROP) };
            if drop.is_null() {
                return Vec::new();
            }
            // SAFETY: `drop` is the live `HDROP` returned for `CF_HDROP` and is
            // queried only before the clipboard closes.
            unsafe { hdrop_paths(drop) }
        })
        .unwrap_or_default()
    }

    fn read_text(&self) -> Option<String> {
        Self::with_open(|| {
            // SAFETY: Format availability has no pointer preconditions.
            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                return None;
            }
            // SAFETY: The clipboard remains open while the handle is used.
            let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: `handle` is the live global-memory handle returned by
            // `GetClipboardData`; it is copied before the clipboard closes.
            unsafe { unicode_text(handle) }
        })
        .flatten()
    }
}

/// Copy a clipboard global-memory payload out while the clipboard is open.
///
/// # Safety
/// `handle` must be a live clipboard global-memory handle. It remains owned by
/// the clipboard and must stay valid until this function returns.
unsafe fn global_bytes(handle: *mut c_void, maximum: usize) -> Option<Vec<u8>> {
    // SAFETY: `handle` is valid by the caller's contract.
    let size = unsafe { GlobalSize(handle) };
    let size = checked_clipboard_payload_size(size, maximum)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    // SAFETY: `handle` is a live movable global-memory allocation.
    let pointer = unsafe { GlobalLock(handle) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: A successful lock exposes exactly `size` readable bytes, and the
    // handle stays locked while the slice is copied. `bytes` reserved `size`
    // bytes before locking, so extending it does not need another allocation.
    let source = unsafe { std::slice::from_raw_parts(pointer as *const u8, size) };
    bytes.extend_from_slice(source);
    // SAFETY: This function locked `handle` above and unlocks it exactly once.
    unsafe {
        GlobalUnlock(handle);
    }
    Some(bytes)
}

/// `CF_UNICODETEXT` → `String`, stopping at the first NUL.
///
/// # Safety
/// `handle` must be a live `CF_UNICODETEXT` global-memory handle that remains
/// valid until this function returns.
unsafe fn unicode_text(handle: *mut c_void) -> Option<String> {
    // SAFETY: `handle` is valid by the caller's contract.
    let size = unsafe { GlobalSize(handle) };
    let unit_count = checked_utf16_payload_units(size)?;
    // SAFETY: `handle` is a live movable global-memory allocation.
    let pointer = unsafe { GlobalLock(handle) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: A successful lock exposes `size` readable bytes. Dividing by the
    // size of u16 yields a unit slice wholly within the locked allocation.
    let units = unsafe { std::slice::from_raw_parts(pointer as *const u16, unit_count) };
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    let text = checked_utf16_string(&units[..end]);
    // SAFETY: This function locked `handle` above and unlocks it exactly once.
    unsafe {
        GlobalUnlock(handle);
    }
    text
}

/// `CF_HDROP` → the dropped paths, in clipboard order.
///
/// # Safety
/// `drop` must be a live `HDROP` obtained from the open clipboard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
unsafe fn hdrop_paths(drop: *mut c_void) -> Vec<PathBuf> {
    // SAFETY: `drop` is valid by the caller's contract; the count query uses a
    // null output pointer and requires no output buffer.
    let count = unsafe { DragQueryFileW(drop, u32::MAX, null_mut(), 0) };
    let Some(path_count) = checked_hdrop_file_count(count) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    if paths.try_reserve_exact(path_count).is_err() {
        return Vec::new();
    }

    let mut total_path_bytes = 0;
    for index in 0..count {
        // SAFETY: `index` is in the reported range and this length query uses a
        // null output pointer.
        let length = unsafe { DragQueryFileW(drop, index, null_mut(), 0) };
        if length == 0 {
            continue;
        }
        let Some((_, total, _)) = checked_hdrop_path_buffer(length, total_path_bytes) else {
            return Vec::new();
        };
        total_path_bytes = total;
    }

    total_path_bytes = 0;
    for index in 0..count {
        // SAFETY: `index` is in the reported range and this length query uses a
        // null output pointer.
        let length = unsafe { DragQueryFileW(drop, index, null_mut(), 0) };
        if length == 0 {
            continue;
        }
        let Some((buffer_units, total, buffer_length)) =
            checked_hdrop_path_buffer(length, total_path_bytes)
        else {
            return Vec::new();
        };
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(buffer_units).is_err() {
            return Vec::new();
        }
        buffer.resize(buffer_units, 0);
        // SAFETY: `buffer` has the checked `length + 1` writable UTF-16 units,
        // matching the capacity passed to `DragQueryFileW`; `drop` and `index`
        // remain valid.
        let written = unsafe { DragQueryFileW(drop, index, buffer.as_mut_ptr(), buffer_length) };
        if written != length {
            return Vec::new();
        }
        let Some(written) = usize::try_from(written).ok() else {
            return Vec::new();
        };
        buffer.truncate(written);
        let Some(path) = checked_utf16_string(&buffer).and_then(try_path_buf) else {
            return Vec::new();
        };
        paths.push(path);
        total_path_bytes = total;
    }
    paths
}

/// `CF_BITMAP` (`HBITMAP`) → a 32bpp `CF_DIB`.
///
/// `GetDIBits` is called twice: once with `bits == NULL` to let Windows fill the
/// header (and `biSizeImage`), then once into the pixel buffer. The header is
/// written to the front of the result so [`dib_to_png`] sees a plain
/// `BITMAPINFOHEADER + pixels` payload.
/// # Safety
/// `bitmap` must be a valid `HBITMAP` obtained from the open clipboard and must
/// not be selected into a device context.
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
    // SAFETY: `bitmap` is valid by the caller's contract, and `source` is a
    // writable `Bitmap` of exactly `object_size` bytes.
    let got = unsafe {
        GetObjectW(
            bitmap,
            object_size,
            &mut source as *mut Bitmap as *mut c_void,
        )
    };
    if got != object_size {
        return None;
    }
    let width = source.bm_width;
    let height = source.bm_height;
    let layout = checked_dib_layout(width, height)?;

    // SAFETY: A null window handle requests a device context for the screen.
    let device_context = unsafe { GetDC(null_mut()) };
    if device_context.is_null() {
        return None;
    }

    let mut header = rgb32_bitmap_info_header(width, height);
    let info = &mut header as *mut BitmapInfoHeader as *mut c_void;

    // SAFETY: The DC and bitmap are valid, `info` points to a writable header,
    // and a null pixel pointer requests the header without writing pixel data.
    let lines = unsafe {
        GetDIBits(
            device_context,
            bitmap,
            0,
            layout.height,
            null_mut(),
            info,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        // SAFETY: `device_context` came from `GetDC(NULL)` above and is released
        // exactly once on this path.
        unsafe {
            ReleaseDC(null_mut(), device_context);
        }
        return None;
    }

    let Some(mut dib) = try_zeroed_bytes(layout.allocation_size) else {
        // SAFETY: `device_context` came from `GetDC(NULL)` above and is released
        // exactly once when the pixel buffer cannot be allocated.
        unsafe {
            ReleaseDC(null_mut(), device_context);
        }
        return None;
    };
    // The metadata query may populate the header; restore the checked 32bpp
    // output format before asking `GetDIBits` to write into the pixel buffer.
    header = rgb32_bitmap_info_header(width, height);
    header.bi_size_image = layout.image_size;
    // SAFETY: The checked layout reserves `header_size` bytes followed by the
    // complete pixel buffer, so this offset is within the allocation.
    let bits = unsafe { dib.as_mut_ptr().add(layout.header_size) as *mut c_void };
    // SAFETY: The DC and bitmap remain valid, `info` is writable, and `bits`
    // points to the allocated `image_size`-byte pixel region described by it.
    let lines = unsafe {
        GetDIBits(
            device_context,
            bitmap,
            0,
            layout.height,
            bits,
            info,
            DIB_RGB_COLORS,
        )
    };
    // SAFETY: `device_context` came from `GetDC(NULL)` above and is released
    // exactly once after the second conversion attempt.
    unsafe {
        ReleaseDC(null_mut(), device_context);
    }
    if !dib_write_is_complete(lines, layout.height) {
        return None;
    }
    // SAFETY: The source is a valid `BitmapInfoHeader`, the destination has at
    // least `header_size` bytes, and the stack header cannot overlap the Vec.
    unsafe {
        std::ptr::copy_nonoverlapping(
            &header as *const BitmapInfoHeader as *const u8,
            dib.as_mut_ptr(),
            layout.header_size,
        );
    }
    Some(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_size_helpers_enforce_payload_and_utf16_limits() {
        assert_eq!(checked_clipboard_payload_size(0, 8), None);
        assert_eq!(checked_clipboard_payload_size(1, 8), Some(1));
        assert_eq!(checked_clipboard_payload_size(8, 8), Some(8));
        assert_eq!(checked_clipboard_payload_size(9, 8), None);
        assert_eq!(checked_utf16_payload_units(0), None);
        assert_eq!(checked_utf16_payload_units(1), None);
        assert_eq!(checked_utf16_payload_units(2), Some(1));
        assert_eq!(
            checked_utf16_payload_units(MAX_CLIPBOARD_TEXT_BYTES),
            Some(MAX_CLIPBOARD_TEXT_BYTES / std::mem::size_of::<u16>())
        );
        assert_eq!(
            checked_utf16_payload_units(MAX_CLIPBOARD_TEXT_BYTES + 1),
            None
        );
        assert_eq!(
            checked_clipboard_payload_size(MAX_DIB_ALLOCATION_BYTES, MAX_DIB_ALLOCATION_BYTES),
            Some(MAX_DIB_ALLOCATION_BYTES)
        );
        assert_eq!(
            checked_clipboard_payload_size(MAX_DIB_ALLOCATION_BYTES + 1, MAX_DIB_ALLOCATION_BYTES),
            None
        );

        let maximum_content_units = MAX_CLIPBOARD_TEXT_BYTES / std::mem::size_of::<u16>() - 1;
        assert_eq!(
            checked_utf16_allocation_size(maximum_content_units),
            Some((maximum_content_units + 1, MAX_CLIPBOARD_TEXT_BYTES))
        );
        assert_eq!(
            checked_utf16_allocation_size(maximum_content_units + 1),
            None
        );
        assert_eq!(checked_utf16_allocation_size(usize::MAX), None);

        let (empty, empty_bytes) = prepare_clipboard_text("").expect("empty text terminator");
        assert_eq!(empty, [0]);
        assert_eq!(empty_bytes, std::mem::size_of::<u16>());
        let (emoji, emoji_bytes) = prepare_clipboard_text("😀").expect("surrogate pair");
        assert_eq!(emoji, [0xd83d, 0xde00, 0]);
        assert_eq!(emoji_bytes, 3 * std::mem::size_of::<u16>());
        assert_eq!(
            checked_utf16_string(&[0xd83d, 0xde00]).as_deref(),
            Some("😀")
        );
        assert_eq!(checked_utf16_string(&[0xd800]).as_deref(), Some("\u{fffd}"));
        assert!(prepare_clipboard_text(&"x".repeat(maximum_content_units)).is_some());
        assert!(prepare_clipboard_text(&"x".repeat(maximum_content_units + 1)).is_none());
    }

    #[test]
    fn dib_decoded_size_is_bounded_before_allocation() {
        assert_eq!(try_zeroed_bytes(0), Some(Vec::new()));
        assert_eq!(checked_dib_decoded_size(0), None);
        assert_eq!(checked_dib_decoded_size(1), Some(1));
        assert_eq!(
            checked_dib_decoded_size(MAX_DIB_ALLOCATION_BYTES as u64),
            Some(MAX_DIB_ALLOCATION_BYTES)
        );
        assert_eq!(
            checked_dib_decoded_size(MAX_DIB_ALLOCATION_BYTES as u64 + 1),
            None
        );
        assert_eq!(checked_dib_decoded_size(u64::MAX), None);

        let header = rgb32_bitmap_info_header(MAX_BITMAP_DIMENSION, MAX_BITMAP_DIMENSION);
        // SAFETY: `header` is initialized, and the slice reads only its bytes.
        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                &header as *const BitmapInfoHeader as *const u8,
                std::mem::size_of::<BitmapInfoHeader>(),
            )
        };
        assert!(dib_to_png(header_bytes).is_err());
    }

    #[test]
    fn fallible_writer_handles_seek_without_unchecked_growth() {
        let mut writer = FallibleVecWriter::new();
        writer.write_all(&[1, 2]).expect("initial write");
        writer.seek(SeekFrom::Start(4)).expect("forward seek");
        writer.write_all(&[3]).expect("sparse write");
        assert_eq!(writer.into_inner(), [1, 2, 0, 0, 3]);
        assert!(seek_position(0, -1).is_err());
    }

    #[test]
    fn hdrop_size_helpers_bound_count_path_length_and_total_bytes() {
        assert_eq!(checked_hdrop_file_count(0), Some(0));
        assert_eq!(
            checked_hdrop_file_count(MAX_HDROP_FILES),
            Some(MAX_HDROP_FILES as usize)
        );
        assert_eq!(checked_hdrop_file_count(MAX_HDROP_FILES + 1), None);
        assert_eq!(checked_hdrop_file_count(u32::MAX), None);

        assert_eq!(checked_hdrop_path_buffer(0, 0), None);
        assert_eq!(checked_hdrop_path_buffer(1, 0), Some((2, 4, 2)));
        let maximum_path_bytes = (MAX_HDROP_PATH_UNITS + 1) * std::mem::size_of::<u16>();
        assert_eq!(
            checked_hdrop_path_buffer(MAX_HDROP_PATH_UNITS as u32, 0),
            Some((
                MAX_HDROP_PATH_UNITS + 1,
                maximum_path_bytes,
                MAX_HDROP_PATH_UNITS as u32 + 1
            ))
        );
        assert_eq!(
            checked_hdrop_path_buffer(MAX_HDROP_PATH_UNITS as u32 + 1, 0),
            None
        );
        assert_eq!(checked_hdrop_path_buffer(1, usize::MAX), None);
        assert_eq!(
            try_path_buf(r"C:\images\shot.png".to_owned()),
            Some(PathBuf::from(r"C:\images\shot.png"))
        );
        assert_eq!(
            checked_hdrop_path_buffer(1, MAX_HDROP_TOTAL_PATH_BYTES),
            None
        );
        assert_eq!(
            checked_hdrop_path_buffer(
                MAX_HDROP_PATH_UNITS as u32,
                MAX_HDROP_TOTAL_PATH_BYTES - maximum_path_bytes
            ),
            Some((
                MAX_HDROP_PATH_UNITS + 1,
                MAX_HDROP_TOTAL_PATH_BYTES,
                MAX_HDROP_PATH_UNITS as u32 + 1
            ))
        );
    }

    #[test]
    fn win32_struct_layout_matches_c_abi() {
        assert_eq!(std::mem::size_of::<BitmapInfoHeader>(), 40);
        let bitmap_size = if cfg!(target_pointer_width = "64") {
            32
        } else {
            24
        };
        assert_eq!(std::mem::size_of::<Bitmap>(), bitmap_size);
    }

    #[test]
    fn rgb32_layout_and_decoder_regression() {
        let layout = checked_dib_layout(2, 1).expect("2x1 RGB32 layout");
        assert_eq!(
            layout,
            DibLayout {
                height: 1,
                image_size: 8,
                header_size: 40,
                allocation_size: 48,
            }
        );

        let mut header = rgb32_bitmap_info_header(2, 1);
        header.bi_size_image = layout.image_size;
        // SAFETY: `header` is a live `BitmapInfoHeader`, and the slice reads
        // exactly its initialized `header_size` bytes without extending its life.
        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                &header as *const BitmapInfoHeader as *const u8,
                layout.header_size,
            )
        };
        let mut dib = header_bytes.to_vec();
        dib.resize(layout.allocation_size, 0);
        dib[layout.header_size..].copy_from_slice(&[
            255, 0, 0, 0, // Blue in BGRX order; the fourth byte is padding.
            0, 255, 0, 255, // Green; nonzero padding must not become alpha.
        ]);

        let png = dib_to_png(&dib).expect("RGB32 DIB decodes to PNG");
        let rgba = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .expect("PNG decodes")
            .to_rgba8();
        assert_eq!(rgba.dimensions(), (2, 1));
        assert_eq!(rgba.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(rgba.get_pixel(1, 0).0, [0, 255, 0, 255]);

        let mut dib_v5 = try_zeroed_bytes(124 + 8).expect("DIBV5 fixture");
        dib_v5[..layout.header_size].copy_from_slice(header_bytes);
        dib_v5[..4].copy_from_slice(&124u32.to_le_bytes());
        dib_v5[124..].copy_from_slice(&[
            255, 0, 0, 0, // Blue in BGRX order.
            0, 255, 0, 255, // Green; nonzero padding must not become alpha.
        ]);
        let png_v5 = dib_to_png(&dib_v5).expect("RGB32 DIBV5 decodes to PNG");
        let rgba_v5 = image::load_from_memory_with_format(&png_v5, ImageFormat::Png)
            .expect("DIBV5 PNG decodes")
            .to_rgba8();
        assert_eq!(rgba_v5.dimensions(), (2, 1));
        assert_eq!(rgba_v5.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(rgba_v5.get_pixel(1, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn dib_layout_rejects_excess_dimensions_and_bytes() {
        for (width, height) in [
            (0, 1),
            (1, 0),
            (-1, 1),
            (1, -1),
            (MAX_BITMAP_DIMENSION + 1, 1),
            (1, MAX_BITMAP_DIMENSION + 1),
            (i32::MAX, i32::MAX),
            (MAX_BITMAP_DIMENSION, MAX_BITMAP_DIMENSION),
        ] {
            assert_eq!(
                checked_dib_layout(width, height),
                None,
                "{width}x{height} must be rejected"
            );
        }

        assert!(checked_dib_layout(MAX_BITMAP_DIMENSION, 1).is_some());
        assert!(checked_dib_layout(MAX_BITMAP_DIMENSION - 1, 4096).is_some());
        assert_eq!(checked_dib_layout(MAX_BITMAP_DIMENSION, 4096), None);
    }

    #[test]
    fn dib_layout_rejects_checked_arithmetic_overflow() {
        assert_eq!(checked_dib_layout_usize(0, 1), None);
        assert_eq!(checked_dib_layout_usize(1, 0), None);
        assert_eq!(checked_dib_layout_usize(usize::MAX, 1), None);
        assert_eq!(checked_dib_layout_usize(usize::MAX / 4, 2), None);
        assert_eq!(checked_dib_layout_usize(usize::MAX / 4, 1), None);
        assert_eq!(checked_dib_layout_usize(1, usize::MAX), None);
    }

    #[test]
    fn second_get_dibits_rejects_short_writes() {
        let height = 4;
        assert!(dib_write_is_complete(4, height));
        for lines in [-1, 0, 1, 3, 5] {
            assert!(
                !dib_write_is_complete(lines, height),
                "reported lines {lines} must not satisfy height {height}"
            );
        }
    }

    #[test]
    fn dib_layout_property_matches_u128_oracle() {
        let dimensions = [
            i32::MIN,
            -1,
            0,
            1,
            2,
            3,
            4095,
            4096,
            MAX_BITMAP_DIMENSION - 1,
            MAX_BITMAP_DIMENSION,
            MAX_BITMAP_DIMENSION + 1,
            i32::MAX,
        ];
        for width in dimensions {
            for height in dimensions {
                let dimensions_valid = width > 0
                    && height > 0
                    && width <= MAX_BITMAP_DIMENSION
                    && height <= MAX_BITMAP_DIMENSION;
                let image_size = if dimensions_valid {
                    width as u128 * u128::from(DIB_BITS_PER_PIXEL / 8) * height as u128
                } else {
                    0
                };
                let allocation_size = image_size + std::mem::size_of::<BitmapInfoHeader>() as u128;
                let should_fit = dimensions_valid
                    && allocation_size <= MAX_DIB_ALLOCATION_BYTES as u128
                    && image_size <= u32::MAX as u128;
                let actual = checked_dib_layout(width, height);
                assert_eq!(actual.is_some(), should_fit, "{width}x{height}");
                if let Some(layout) = actual {
                    assert_eq!(layout.height, height as u32);
                    assert_eq!(u128::from(layout.image_size), image_size);
                    assert_eq!(layout.allocation_size as u128, allocation_size);
                    assert_eq!(layout.header_size, std::mem::size_of::<BitmapInfoHeader>());
                }
            }
        }
    }
}
