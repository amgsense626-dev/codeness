//! Port of `src/utils/computerUse/win32/` and the pure parts of
//! `src/utils/computerUse/platforms/win32.ts`.
//!
//! ## Why this file exists
//!
//! Legacy's Windows backend is a set of PowerShell-generated Win32 scripts
//! (`windowMessage.ts`, `windowEnum.ts`, `windowCapture.ts`, `windowBorder.ts`)
//! driven through `Bun.spawnSync(['powershell', ...])`, plus three pure layers
//! around them:
//!
//! - the virtual-key-code maps (`win32.ts` `VK_MAP`, `windowMessage.ts` `VK_MAP`),
//! - the app-type dispatcher (`appDispatcher.ts` `detectAppType`),
//! - the output parsers (`win32.ts` `parseCaptureOutput`, `windowEnum.ts`
//!   `listWindows` line parsing, `windowMessage.ts` `findEditChild` matching).
//!
//! [`platforms`](super::platforms) ports the trait contract and the executor
//! adapters but has no concrete backend, and `mod.rs`'s module map lists a
//! `win32` module that did not exist. This file ports the pure layer: the maps
//! and parsers verbatim, and the script bodies as pure string builders — the
//! same "build text, assert text" firewall the rest of the lane uses. The
//! scripts are handed to a [`super::seams::Shell`] by whatever backend is
//! built on top of this; nothing here spawns a process, so no test touches a
//! desktop.
//!
//! ## COM and OCR
//!
//! `comExcel.ts` (headless workbook/range COM) and `ocr.ts`
//! (`Windows.Media.Ocr` over a captured region) **are** ported below: each is
//! its legacy PowerShell script as a pure builder, the legacy output parser,
//! and a live function that hands the built script to the [`Shell`] seam. No
//! test spawns PowerShell; the live arm needs a Windows host with Excel
//! installed and registered (COM) or an installed OCR language pack (WinRT),
//! which this crate cannot assume. Legacy's `closeExcel` is a no-op because
//! every Excel call owns and quits its own `Excel.Application`, so there is
//! nothing else to port for it.
//!
//! The read/write half of `comWord.ts`
//! (`openWord`/`readText`/`insertText`/`findReplace`/`insertTable`/`saveWord`/
//! `saveAsPdf`/`createWord`) remains unported. `comWord.appendText` is ported:
//! it is the Word-bound arm of `input.typeText`, and the bound-HWND
//! `key`/`keys`/`scroll` dispatch routes through the message scripts below.

// ---------------------------------------------------------------------------
// Virtual-key-code maps
// ---------------------------------------------------------------------------

/// `platforms/win32.ts` `VK_MAP` — used by the bound-HWND `key()` path
/// (`VK_MAP[lower] ?? (name.length === 1 ? name.charCodeAt(0) : 0)`).
pub fn win32_vk(name: &str) -> Option<i64> {
    Some(match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => 0x0D,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" => 0x2E,
        "escape" | "esc" => 0x1B,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "shift" | "lshift" => 0xA0,
        "rshift" => 0xA1,
        "control" | "ctrl" | "lcontrol" => 0xA2,
        "rcontrol" => 0xA3,
        "alt" | "option" | "lalt" => 0xA4,
        "ralt" => 0xA5,
        "win" | "meta" | "command" | "cmd" | "super" => 0x5B,
        "insert" => 0x2D,
        "printscreen" => 0x2C,
        "pause" => 0x13,
        "numlock" => 0x90,
        "capslock" => 0x14,
        "scrolllock" => 0x91,
        _ => return None,
    })
}

/// `platforms/win32.ts` — the fallback in `input.key()`: a single-character
/// name maps to its own char code; anything else maps to 0 and is dropped.
pub fn win32_vk_or_char(name: &str) -> i64 {
    win32_vk(name).unwrap_or_else(|| {
        let mut chars = name.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => c as i64,
            _ => 0,
        }
    })
}

/// `windowMessage.ts` `VK_MAP` — a *different* map from `win32.ts`'s: it has
/// generic shift/ctrl/alt codes and no win/meta/super, insert/delete differ.
/// `sendKeys` uses this one; `input.key()` uses the other. Both are ported so
/// they cannot be accidentally merged.
pub fn send_keys_vk(name: &str) -> Option<i64> {
    Some(match name.to_ascii_lowercase().as_str() {
        "backspace" => 0x08,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "shift" => 0x10,
        "ctrl" | "control" => 0x11,
        "alt" | "menu" => 0x12,
        "escape" | "esc" => 0x1B,
        "space" => 0x20,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        _ => return None,
    })
}

/// `windowMessage.ts` — the modifier set `sendKeys` holds down.
pub fn is_send_keys_modifier(lower_name: &str) -> bool {
    matches!(lower_name, "shift" | "ctrl" | "control" | "alt" | "menu")
}

/// `platforms/win32.ts` and `platforms/linux.ts` share this modifier set.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_modifier_key(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "shift"
            | "lshift"
            | "rshift"
            | "control"
            | "ctrl"
            | "lcontrol"
            | "rcontrol"
            | "alt"
            | "option"
            | "lalt"
            | "ralt"
            | "win"
            | "meta"
            | "command"
            | "cmd"
            | "super"
    )
}

// ---------------------------------------------------------------------------
// appDispatcher.ts — detectAppType
// ---------------------------------------------------------------------------

/// `appDispatcher.ts` — the app type a file path or app name routes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppType {
    Excel,
    Word,
    Text,
    Browser,
    Generic,
}

impl AppType {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            AppType::Excel => "excel",
            AppType::Word => "word",
            AppType::Text => "text",
            AppType::Browser => "browser",
            AppType::Generic => "generic",
        }
    }
}

/// Node's `path.extname` for the inputs `detectAppType` sees: the extension
/// including the dot, or `""` when there is none. `detectAppType` lowercases
/// before calling it, so this is lowercase-only by contract.
fn extname(lower: &str) -> &str {
    let base = lower.rsplit(['/', '\\']).next().unwrap_or(lower);
    match base.rfind('.') {
        Some(0) | None => "",
        Some(i) => &base[i..],
    }
}

/// `appDispatcher.ts:detectAppType` — extension first, then app name.
pub fn detect_app_type(name_or_path: &str) -> AppType {
    let lower = name_or_path.to_ascii_lowercase();
    match extname(&lower) {
        ".xlsx" | ".xls" | ".csv" | ".xlsm" | ".xlsb" => return AppType::Excel,
        ".docx" | ".doc" | ".rtf" => return AppType::Word,
        ".txt" | ".log" | ".md" | ".json" | ".xml" | ".yaml" | ".yml" | ".ini" | ".cfg"
        | ".conf" => return AppType::Text,
        _ => {}
    }
    let base = lower
        .trim_end_matches(".exe")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    // `detectAppType` strips a trailing `.exe` with `replace(/\.exe$/, '')`
    // before splitting; the trim above is the same for the common shapes.
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if base == "excel" || base.contains("excel") {
        AppType::Excel
    } else if base == "winword" || base == "word" || base.contains("word") {
        AppType::Word
    } else if base == "notepad" || base == "notepad++" || base == "code" {
        AppType::Text
    } else if matches!(base, "chrome" | "msedge" | "firefox" | "brave" | "opera") {
        AppType::Browser
    } else {
        AppType::Generic
    }
}

// ---------------------------------------------------------------------------
// Window enumeration parsing (windowEnum.ts, windowMessage.ts)
// ---------------------------------------------------------------------------

/// `windowEnum.ts` `WindowInfo` — one visible window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: i64,
    pub pid: i64,
    pub title: String,
}

/// `windowEnum.ts:listWindows` — parse the `hwnd|pid|title` lines the
/// PowerShell enumeration prints. Malformed lines are skipped, as in the
/// source's `filter(item => item !== null)`.
pub fn parse_window_enum(raw: &str) -> Vec<WindowInfo> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            // `line.split('|')` in the source is `indexOf`-based: the first
            // two pipes delimit the numbers, and the title may contain pipes.
            let first = line.find('|')?;
            let second = line[first + 1..].find('|').map(|i| i + first + 1)?;
            let hwnd: i64 = line[..first].parse().ok()?;
            let pid: i64 = line[first + 1..second].parse().ok()?;
            let title = &line[second + 1..];
            if title.is_empty() {
                return None;
            }
            Some(WindowInfo {
                hwnd,
                pid,
                title: title.to_owned(),
            })
        })
        .collect()
}

/// Edit-control class names in priority order (`windowMessage.ts`).
pub const EDIT_CLASSES: [&str; 5] = [
    "RichEditD2DPT",
    "RichEdit20W",
    "Edit",
    "Scintilla",
    "Chrome_RenderWidgetHostHWND",
];

/// `windowMessage.ts:findEditChild` — parse the `hwnd|className` lines and
/// return the first child in *priority* order, not enumeration order.
pub fn find_edit_child(raw: &str) -> Option<i64> {
    let children: Vec<(i64, &str)> = raw
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let pipe = line.find('|')?;
            let hwnd: i64 = line[..pipe].parse().ok()?;
            Some((hwnd, &line[pipe + 1..]))
        })
        .collect();
    for class in EDIT_CLASSES {
        if let Some((hwnd, _)) = children.iter().find(|(_, c)| *c == class) {
            return Some(*hwnd);
        }
    }
    None
}

/// `windowMessage.ts:findEditChild`'s script — enumerate the parent's children
/// and print `hwnd|className`; [`find_edit_child`] then picks by class priority.
pub fn find_children_script(parent_hwnd: i64) -> String {
    format!(
        "{WINMSG_TYPE}\n[WinMsg]::FindChildren([IntPtr]{parent_hwnd})\n[WinMsg]::childResults | ForEach-Object {{ $_ }}\n"
    )
}

// ---------------------------------------------------------------------------
// Screenshot capture parsing (platforms/win32.ts)
// ---------------------------------------------------------------------------

/// `ScreenshotResult` (`platforms/types.ts:21-25`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ScreenshotResult {
    pub base64: String,
    pub width: i64,
    pub height: i64,
}

/// `platforms/win32.ts:parseCaptureOutput` — the `width,height,base64` line
/// `windowCapture.ts` prints. `NOT_FOUND` and `INVALID_SIZE` are the two
/// sentinel returns; a missing or empty component is also `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_capture_output(raw: &str) -> Option<ScreenshotResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "NOT_FOUND" || trimmed == "INVALID_SIZE" {
        return None;
    }
    let first = trimmed.find(',')?;
    let second = trimmed[first + 1..].find(',').map(|i| i + first + 1)?;
    let width: i64 = trimmed[..first].parse().ok()?;
    let height: i64 = trimmed[first + 1..second].parse().ok()?;
    let base64 = &trimmed[second + 1..];
    if width == 0 || height == 0 || base64.is_empty() {
        return None;
    }
    Some(ScreenshotResult {
        base64: base64.to_owned(),
        width,
        height,
    })
}

// ---------------------------------------------------------------------------
// PowerShell script builders (windowMessage.ts, windowBorder.ts)
// ---------------------------------------------------------------------------

/// `windowMessage.ts` `WINMSG_TYPE` — the C# block every script in that
/// module prepends.
pub const WINMSG_TYPE: &str = r#"
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public class WinMsg {
    public delegate bool EnumChildProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")]
    public static extern bool EnumChildWindows(IntPtr parent, EnumChildProc proc, IntPtr lParam);

    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);

    [DllImport("user32.dll")]
    public static extern IntPtr SendMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);

    public static IntPtr MakeLParam(int lo, int hi) {
        return (IntPtr)((hi << 16) | (lo & 0xFFFF));
    }

    public const uint WM_CHAR = 0x0102;
    public const uint WM_KEYDOWN = 0x0100;
    public const uint WM_KEYUP = 0x0101;
    public const uint WM_LBUTTONDOWN = 0x0201;
    public const uint WM_LBUTTONUP = 0x0202;
    public const uint WM_RBUTTONDOWN = 0x0204;
    public const uint WM_RBUTTONUP = 0x0205;

    public static List<string> childResults = new List<string>();

    public static void FindChildren(IntPtr parent) {
        childResults.Clear();
        EnumChildWindows(parent, delegate(IntPtr hWnd, IntPtr lParam) {
            StringBuilder sb = new StringBuilder(256);
            GetClassName(hWnd, sb, sb.Capacity);
            childResults.Add(hWnd.ToInt64() + "|" + sb.ToString());
            return true;
        }, IntPtr.Zero);
    }
}
'@
"#;

/// `char.charCodeAt(0)` for one `Array.from(text)` element: a BMP scalar is its
/// own code unit; a non-BMP code point yields only its **high surrogate**,
/// because the source splits by code point and then reads the first UTF-16
/// code unit.
fn js_char_code_at(ch: char) -> i64 {
    let mut units = [0u16; 2];
    let encoded = ch.encode_utf16(&mut units);
    encoded[0] as i64
}

/// `windowMessage.ts:sendChar`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_char_script(hwnd: i64, ch: char) -> String {
    format!(
        "{WINMSG_TYPE}\n[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_CHAR, [IntPtr]{}, [IntPtr]0)\n",
        js_char_code_at(ch)
    )
}

/// `windowMessage.ts:sendText` — every character as its own WM_CHAR line, in
/// the text's own order. The caller supplies the edit-child HWND it found.
pub fn send_text_script(edit_hwnd: i64, text: &str) -> String {
    let mut out = String::from(WINMSG_TYPE);
    for ch in text.chars() {
        out.push_str(&format!(
            "[WinMsg]::SendMessage([IntPtr]{edit_hwnd}, [WinMsg]::WM_CHAR, [IntPtr]{}, [IntPtr]0)\n",
            js_char_code_at(ch)
        ));
    }
    out
}

/// `windowMessage.ts:sendKey`.
pub fn send_key_script(hwnd: i64, vk: i64, down: bool) -> String {
    let msg = if down { "0x0100" } else { "0x0101" };
    format!(
        "{WINMSG_TYPE}\n[WinMsg]::SendMessage([IntPtr]{hwnd}, {msg}, [IntPtr]{vk}, [IntPtr]0)\n"
    )
}

/// `windowMessage.ts:sendKeys` — the planned SendMessage calls, in order:
/// modifiers down, key down, key up, modifiers up in reverse. `None` when
/// legacy would return `false` (empty combo, unknown name, or no main key).
pub fn send_keys_script(hwnd: i64, combo: &[String]) -> Option<String> {
    if combo.is_empty() {
        return None;
    }
    let mut modifiers: Vec<i64> = Vec::new();
    let mut main_key: Option<i64> = None;
    for key in combo {
        let lower = key.to_ascii_lowercase();
        if let Some(vk) = send_keys_vk(&lower) {
            if is_send_keys_modifier(&lower) {
                modifiers.push(vk);
            } else {
                main_key = Some(vk);
            }
        } else if lower.chars().count() == 1 {
            // Single character — its uppercase VK code.
            main_key = lower.to_ascii_uppercase().chars().next().map(|c| c as i64);
        } else {
            return None;
        }
    }
    let main = main_key?;
    let mut lines: Vec<String> = Vec::new();
    for m in &modifiers {
        lines.push(format!(
            "[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_KEYDOWN, [IntPtr]{m}, [IntPtr]0)"
        ));
    }
    lines.push(format!(
        "[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_KEYDOWN, [IntPtr]{main}, [IntPtr]0)"
    ));
    lines.push(format!(
        "[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_KEYUP, [IntPtr]{main}, [IntPtr]0)"
    ));
    for m in modifiers.iter().rev() {
        lines.push(format!(
            "[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_KEYUP, [IntPtr]{m}, [IntPtr]0)"
        ));
    }
    Some(format!("{WINMSG_TYPE}\n{}\n", lines.join("\n")))
}

/// `windowMessage.ts:sendClick`.
pub fn send_click_script(hwnd: i64, x: i64, y: i64, right: bool) -> String {
    let down = if right { "0x0204" } else { "0x0201" };
    let up = if right { "0x0205" } else { "0x0202" };
    format!(
        "{WINMSG_TYPE}\n$lp = [WinMsg]::MakeLParam({x}, {y})\n[WinMsg]::SendMessage([IntPtr]{hwnd}, {down}, [IntPtr]0, $lp)\n[WinMsg]::SendMessage([IntPtr]{hwnd}, {up}, [IntPtr]0, $lp)\n"
    )
}

/// `windowMessage.ts:sendEnter`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_enter_script(hwnd: i64) -> String {
    format!(
        "{WINMSG_TYPE}\n[WinMsg]::SendMessage([IntPtr]{hwnd}, [WinMsg]::WM_CHAR, [IntPtr]13, [IntPtr]0)\n"
    )
}

// ---------------------------------------------------------------------------
// comWord.ts — appendText, the Word-bound arm of `input.typeText`
// ---------------------------------------------------------------------------

/// `comWord.ts:psEscape` — double a single quote inside a PowerShell
/// single-quoted literal.
pub fn ps_escape(value: &str) -> String {
    value.replace('\'', "''")
}

/// `comWord.ts:wrapWordScriptWithSave` — open the document, run the body, save,
/// then print the `{"ok":...}` envelope; the COM instance is always quit.
fn wrap_word_script_with_save(body: &str, open_path: &str) -> String {
    format!(
        r#"
$word = New-Object -ComObject Word.Application
$word.Visible = $false
$word.DisplayAlerts = 0
try {{
    $doc = $word.Documents.Open('{open_path}')
    {body}
    $doc.Save()
    Write-Output '{{"ok":true}}'
}} catch {{
    Write-Output ('{{"ok":false,"error":"' + ($_.Exception.Message -replace '"','\"') + '"}}')
}} finally {{
    if ($doc -ne $null) {{ $doc.Close($false); }}
    if ($word -ne $null) {{ $word.Quit(); }}
    if ($word -ne $null) {{ [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null }}
}}
"#
    )
}

/// `comWord.ts:appendText(filePath, text)` without style options — the exact
/// call `input.typeText` makes when `boundAppType === 'word'`: end of document,
/// then `Selection.TypeText`.
pub fn append_text_script(file_path: &str, text: &str) -> String {
    let body = format!(
        "\n    $sel = $word.Selection\n    $sel.EndKey(6) | Out-Null\n\n    $sel.TypeText('{}')\n",
        ps_escape(text)
    );
    wrap_word_script_with_save(&body, &ps_escape(file_path))
}

/// `comWord.ts:appendText`'s `parseJsonOutput<{ok:boolean}>(raw, {ok:false}).ok`.
/// `input.typeText` ignores the boolean; it is returned here because the
/// PowerShell helper's own contract is a boolean.
pub fn parse_word_ok(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|value| value.get("ok").and_then(|ok| ok.as_bool()))
        .unwrap_or(false)
}

/// `comWord.ts:wrapWordScript` — open a document (or add one when `open_path`
/// is `None`), run the body, and always close/quit/release in `finally`. Unlike
/// [`wrap_word_script_with_save`] the body owns the output and there is no save.
fn wrap_word_script(body: &str, open_path: Option<&str>) -> String {
    let open_cmd = match open_path {
        Some(path) => format!("$doc = $word.Documents.Open('{}')", ps_escape(path)),
        None => "$doc = $word.Documents.Add()".to_owned(),
    };
    format!(
        r#"
$word = New-Object -ComObject Word.Application
$word.Visible = $false
$word.DisplayAlerts = 0
try {{
    {open_cmd}
    {body}
}} finally {{
    if ($doc -ne $null) {{ $doc.Close($false); }}
    if ($word -ne $null) {{ $word.Quit(); }}
    if ($word -ne $null) {{ [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null }}
}}
"#
    )
}

/// The `{"ok":...}` envelope shared by `comWord.ts`'s save-and-report helpers
/// (`saveWord`'s SaveAs arm, `saveAsPdf`, `createWord`). The body saves itself;
/// a failed open or body lands in the `{"ok":false,"error":...}` catch arm.
fn wrap_word_script_with_ok(body: &str, open_path: Option<&str>) -> String {
    let open_cmd = match open_path {
        Some(path) => format!("$doc = $word.Documents.Open('{}')", ps_escape(path)),
        None => "$doc = $word.Documents.Add()".to_owned(),
    };
    format!(
        r#"
$word = New-Object -ComObject Word.Application
$word.Visible = $false
$word.DisplayAlerts = 0
try {{
    {open_cmd}
    {body}
    Write-Output '{{"ok":true}}'
}} catch {{
    Write-Output ('{{"ok":false,"error":"' + ($_.Exception.Message -replace '"','\"') + '"}}')
}} finally {{
    if ($doc -ne $null) {{ $doc.Close($false); }}
    if ($word -ne $null) {{ $word.Quit(); }}
    if ($word -ne $null) {{ [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null }}
}}
"#
    )
}

/// `comWord.ts:WordParagraph`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WordParagraph {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub font_size: f64,
}

/// `comWord.ts:WordTable`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WordTable {
    pub rows: i64,
    pub cols: i64,
    pub data: Vec<Vec<String>>,
}

/// `comWord.ts:WordDocInfo`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WordDocInfo {
    pub text: String,
    pub paragraphs: Vec<WordParagraph>,
    pub tables: Vec<WordTable>,
    pub word_count: i64,
    pub page_count: i64,
}

/// `comWord.ts:openWord` — paragraphs (limit 500), tables, the raw content
/// text, and the word/page statistics, printed as one compressed JSON object.
pub fn open_word_script(file_path: &str) -> String {
    let body = r"
    # Paragraphs (limit 500)
    $paras = @()
    $paraCount = $doc.Paragraphs.Count
    $limit = [Math]::Min($paraCount, 500)
    for ($i = 1; $i -le $limit; $i++) {
        $p = $doc.Paragraphs.Item($i)
        $r = $p.Range
        $paras += @{
            text    = $r.Text -replace '\r$',''
            bold    = [bool]($r.Font.Bold -eq -1)
            italic  = [bool]($r.Font.Italic -eq -1)
            fontSize = $r.Font.Size
        }
    }

    # Tables
    $tables = @()
    foreach ($table in $doc.Tables) {
        $rows = $table.Rows.Count
        $cols = $table.Columns.Count
        $data = @()
        for ($r = 1; $r -le $rows; $r++) {
            $row = @()
            for ($c = 1; $c -le $cols; $c++) {
                try {
                    $cellText = $table.Cell($r, $c).Range.Text
                    # Trim trailing \r\a that Word adds to cell text
                    $cellText = $cellText -replace '[\r\n\a]+$',''
                    $row += $cellText
                } catch {
                    $row += ''
                }
            }
            $data += ,@($row)
        }
        $tables += @{ rows = $rows; cols = $cols; data = $data }
    }

    # Counts: wdStatisticWords=0, wdStatisticPages=2
    $wordCount = $doc.ComputeStatistics(0)
    $pageCount = $doc.ComputeStatistics(2)

    $result = @{
        text       = $doc.Content.Text
        paragraphs = $paras
        tables     = $tables
        wordCount  = $wordCount
        pageCount  = $pageCount
    }
    Write-Output (ConvertTo-Json $result -Depth 5 -Compress)
";
    wrap_word_script(body, Some(file_path))
}

/// `comWord.ts:readText` — `Write-Output $doc.Content.Text`, nothing else.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_text_script(file_path: &str) -> String {
    wrap_word_script("\n    Write-Output $doc.Content.Text\n", Some(file_path))
}

/// `comWord.ts:insertText` — `Paragraphs.Item(index).Range.InsertBefore(text)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn insert_text_script(file_path: &str, para_index: i64, text: &str) -> String {
    let body = format!(
        "\n    $doc.Paragraphs.Item({para_index}).Range.InsertBefore('{}')\n",
        ps_escape(text)
    );
    wrap_word_script_with_save(&body, &ps_escape(file_path))
}

/// `comWord.ts:findReplace` — `wdReplaceAll=2` counts occurrences with a
/// duplicate range first, then replaces every one; `wdReplaceOne=1` reports 1
/// only when `Execute` found something. Both arms print `{"count":N}` and a
/// failure prints `{"count":0}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_replace_script(
    file_path: &str,
    find: &str,
    replace: &str,
    replace_all: bool,
) -> String {
    let find = ps_escape(find);
    let replace = ps_escape(replace);
    let replace_const = if replace_all { 2 } else { 1 };
    let body = format!(
        r"
    $content = $doc.Content
    $findObj = $content.Find
    $findObj.ClearFormatting()
    $findObj.Replacement.ClearFormatting()

    # Count replacements by iterating
    $count = 0
    $findObj.Text = '{find}'
    $findObj.Replacement.Text = '{replace}'
    $findObj.Forward = $true
    $findObj.Wrap = 0
    $findObj.Format = $false
    $findObj.MatchCase = $false
    $findObj.MatchWholeWord = $false
    $findObj.MatchWildcards = $false

    if ({replace_const} -eq 2) {{
        # Count occurrences first using a clone of content
        $range2 = $doc.Content.Duplicate
        while ($range2.Find.Execute('{find}')) {{ $count++ }}
        # Now do the actual replace
        $findObj.Execute('{find}', $false, $false, $false, $false, $false, $true, 0, $false, '{replace}', 2)
    }} else {{
        $found = $findObj.Execute('{find}', $false, $false, $false, $false, $false, $true, 0, $false, '{replace}', 1)
        if ($found) {{ $count = 1 }}
    }}
",
        find = find,
        replace = replace,
        replace_const = replace_const
    );
    format!(
        r#"
$word = New-Object -ComObject Word.Application
$word.Visible = $false
$word.DisplayAlerts = 0
try {{
    $doc = $word.Documents.Open('{open_path}')
    {body}
    $doc.Save()
    Write-Output ('{{"count":' + $count + '}}')
}} catch {{
    Write-Output '{{"count":0}}'
}} finally {{
    if ($doc -ne $null) {{ $doc.Close($false); }}
    if ($word -ne $null) {{ $word.Quit(); }}
    if ($word -ne $null) {{ [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null }}
}}
"#,
        open_path = ps_escape(file_path)
    )
}

/// `comWord.ts:insertTable`'s PowerShell data literal: one `,@(...)` per row,
/// every cell single-quoted and escaped, rows joined with the source's
/// `\n    `.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn word_table_data_literal(data: &[Vec<String>]) -> String {
    data.iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|cell| format!("'{}'", ps_escape(cell)))
                .collect();
            format!(",@({})", cells.join(","))
        })
        .collect::<Vec<String>>()
        .join("\n    ")
}

/// `comWord.ts:insertTable` — a table appended after `EndKey(6)` and filled
/// cell by cell from the data literal.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn insert_table_script(file_path: &str, rows: i64, cols: i64, data: &[Vec<String>]) -> String {
    let body = format!(
        r"
    $sel = $word.Selection
    $sel.EndKey(6) | Out-Null
    $table = $doc.Tables.Add($sel.Range, {rows}, {cols})
    $data = @({ps_data})
    for ($r = 0; $r -lt $data.Count; $r++) {{
        for ($c = 0; $c -lt $data[$r].Count; $c++) {{
            $table.Cell($r + 1, $c + 1).Range.Text = $data[$r][$c]
        }}
    }}
",
        ps_data = word_table_data_literal(data)
    );
    wrap_word_script_with_save(&body, &ps_escape(file_path))
}

/// `comWord.ts:saveWord` — no destination (or the same one) is a plain
/// open/save with the shared envelope; a different destination is
/// `$doc.SaveAs(newPath)` and does not call `$doc.Save()`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_word_script(file_path: &str, save_path: Option<&str>) -> String {
    match save_path {
        Some(path) if path != file_path => wrap_word_script_with_ok(
            &format!("$doc.SaveAs('{}')", ps_escape(path)),
            Some(file_path),
        ),
        _ => wrap_word_script_with_save("", &ps_escape(file_path)),
    }
}

/// `comWord.ts:saveAsPdf` — `wdFormatPDF = 17`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_as_pdf_script(file_path: &str, pdf_path: &str) -> String {
    wrap_word_script_with_ok(
        &format!("$doc.SaveAs2('{}', 17)", ps_escape(pdf_path)),
        Some(file_path),
    )
}

/// `comWord.ts:createWord` — `Documents.Add()` then `SaveAs(savePath)`.
pub fn create_word_script(save_path: &str) -> String {
    wrap_word_script_with_ok(&format!("$doc.SaveAs('{}')", ps_escape(save_path)), None)
}

/// `comWord.ts:openWord`'s `parseJsonOutput<WordDocInfo>(raw, fallback)` — an
/// empty or malformed payload is the all-empty document, and a missing field
/// takes its zero/empty default.
pub fn parse_word_doc_info(raw: &str) -> WordDocInfo {
    let trimmed = raw.trim();
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return WordDocInfo::default();
    };
    let paragraphs = parsed
        .get("paragraphs")
        .and_then(|paragraphs| paragraphs.as_array())
        .map(|items| {
            items
                .iter()
                .map(|paragraph| WordParagraph {
                    text: paragraph
                        .get("text")
                        .and_then(|text| text.as_str())
                        .unwrap_or("")
                        .to_owned(),
                    bold: paragraph.get("bold").and_then(|bold| bold.as_bool()) == Some(true),
                    italic: paragraph.get("italic").and_then(|italic| italic.as_bool())
                        == Some(true),
                    font_size: paragraph
                        .get("fontSize")
                        .and_then(|size| size.as_f64())
                        .unwrap_or(0.0),
                })
                .collect()
        })
        .unwrap_or_default();
    let tables = parsed
        .get("tables")
        .and_then(|tables| tables.as_array())
        .map(|items| {
            items
                .iter()
                .map(|table| WordTable {
                    rows: json_i64(table.get("rows"), 0),
                    cols: json_i64(table.get("cols"), 0),
                    data: table
                        .get("data")
                        .and_then(|data| data.as_array())
                        .map(|rows| {
                            rows.iter()
                                .map(|row| {
                                    row.as_array()
                                        .map(|cells| {
                                            cells
                                                .iter()
                                                .map(|cell| cell.as_str().unwrap_or("").to_owned())
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    WordDocInfo {
        text: parsed
            .get("text")
            .and_then(|text| text.as_str())
            .unwrap_or("")
            .to_owned(),
        paragraphs,
        tables,
        word_count: json_i64(parsed.get("wordCount"), 0),
        page_count: json_i64(parsed.get("pageCount"), 0),
    }
}

/// `comWord.ts:findReplace`'s `parseJsonOutput<{count:number}>(raw,
/// {count:0}).count`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_word_count(raw: &str) -> i64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0;
    }
    serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|value| value.get("count").and_then(|count| count.as_i64()))
        .unwrap_or(0)
}

/// `comWord.ts:openWord`, live over the [`Shell`] seam. The source has no error
/// arm: `runPs` returns stdout and a failed parse is the empty document.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn open_word(shell: &dyn Shell, file_path: &str) -> WordDocInfo {
    parse_word_doc_info(&ps(shell, &open_word_script(file_path)))
}

/// `comWord.ts:openWord` with an error signal, for `apps.open` only.
///
/// The source's `runPs` never looks at the exit code, so `openWord` cannot tell
/// "empty document" from "Word is not registered". `apps.open` returns a
/// `Result`, so reporting the second as success would be a fake open (the same
/// reason `comExcel.ts:ps` already distinguishes a non-zero exit). The script
/// is byte-identical to [`open_word_script`]; only the runner differs.
pub fn open_word_checked(shell: &dyn Shell, file_path: &str) -> Result<WordDocInfo, String> {
    let raw = ps_com(shell, &open_word_script(file_path))?;
    if raw.is_empty() {
        return Err("No output from openWord".to_owned());
    }
    Ok(parse_word_doc_info(&raw))
}

/// `comWord.ts:readText`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_word_text(shell: &dyn Shell, file_path: &str) -> String {
    ps(shell, &read_text_script(file_path))
}

/// `comWord.ts:insertText`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn insert_text(shell: &dyn Shell, file_path: &str, para_index: i64, text: &str) -> bool {
    parse_word_ok(&ps(shell, &insert_text_script(file_path, para_index, text)))
}

/// `comWord.ts:findReplace`, live over the [`Shell`] seam. `replace_all`
/// defaults to `true`, matching `replaceAll !== false ? 2 : 1`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_replace(
    shell: &dyn Shell,
    file_path: &str,
    find: &str,
    replace: &str,
    replace_all: Option<bool>,
) -> i64 {
    parse_word_count(&ps(
        shell,
        &find_replace_script(file_path, find, replace, replace_all.unwrap_or(true)),
    ))
}

/// `comWord.ts:insertTable`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn insert_table(
    shell: &dyn Shell,
    file_path: &str,
    rows: i64,
    cols: i64,
    data: &[Vec<String>],
) -> bool {
    parse_word_ok(&ps(
        shell,
        &insert_table_script(file_path, rows, cols, data),
    ))
}

/// `comWord.ts:saveWord`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_word(shell: &dyn Shell, file_path: &str, save_path: Option<&str>) -> bool {
    parse_word_ok(&ps(shell, &save_word_script(file_path, save_path)))
}

/// `comWord.ts:saveAsPdf`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_as_pdf(shell: &dyn Shell, file_path: &str, pdf_path: &str) -> bool {
    parse_word_ok(&ps(shell, &save_as_pdf_script(file_path, pdf_path)))
}

/// `comWord.ts:createWord`, live over the [`Shell`] seam.
pub fn create_word(shell: &dyn Shell, save_path: &str) -> bool {
    parse_word_ok(&ps(shell, &create_word_script(save_path)))
}

// ---------------------------------------------------------------------------
// comExcel.ts — headless workbook/range COM
// ---------------------------------------------------------------------------
//
// Legacy opens a *fresh* `Excel.Application` per call (`Visible = false`,
// `DisplayAlerts = false`), does the work, saves, and always quits in
// `finally`. The scripts below follow the source line for line, including the
// `__NULL__` sentinel `readRange` needs because `ConvertTo-Json` cannot carry a
// missing cell, and the 1000-cell cap `openExcel` applies per sheet.

/// `comExcel.ts:EXCEL_INIT` — the three lines every script starts with.
pub const EXCEL_INIT: &str = "$excel = New-Object -ComObject Excel.Application\n\
$excel.Visible = $false\n\
$excel.DisplayAlerts = $false";

/// `comExcel.ts:excelCleanup` — close the workbook when the script opened one,
/// quit the instance, release the COM object. Joined with the source's
/// `'\n    '` so it drops into a `finally` block at the same indentation.
pub fn excel_cleanup_script(has_workbook: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if has_workbook {
        parts.push("if ($wb) { $wb.Close($false) }".to_owned());
    }
    parts.push("$excel.Quit()".to_owned());
    parts.push(
        "[System.Runtime.InteropServices.Marshal]::ReleaseComObject($excel) | Out-Null".to_owned(),
    );
    parts.join("\n    ")
}

/// `comExcel.ts:resolveSheet`'s `sheet: string | number` — a 1-based sheet
/// index or an exact sheet name.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ExcelSheet {
    Index(i64),
    Name(String),
}

impl ExcelSheet {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn name(name: impl Into<String>) -> Self {
        Self::Name(name.into())
    }
}

impl From<i64> for ExcelSheet {
    fn from(index: i64) -> Self {
        Self::Index(index)
    }
}

impl From<&str> for ExcelSheet {
    fn from(name: &str) -> Self {
        Self::Name(name.to_owned())
    }
}

impl From<String> for ExcelSheet {
    fn from(name: String) -> Self {
        Self::Name(name)
    }
}

/// `comExcel.ts:resolveSheet` — `$wb.Sheets.Item(<index>)` or
/// `$wb.Sheets.Item('<escaped name>')`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_sheet_script(var_name: &str, sheet: &ExcelSheet) -> String {
    match sheet {
        ExcelSheet::Index(index) => format!("${var_name} = $wb.Sheets.Item({index})"),
        ExcelSheet::Name(name) => {
            format!("${var_name} = $wb.Sheets.Item('{}')", ps_escape(name))
        }
    }
}

/// A `Value2` scalar. `comExcel.ts` declares `string | number | null`; Excel
/// also returns booleans, and the parser keeps them distinct instead of
/// stringifying them. Arrays and objects cannot come out of `Value2` for a
/// single cell; they are kept as their JSON text rather than dropped.
#[derive(Clone, Debug, PartialEq)]
pub enum CellValue {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
}

impl CellValue {
    /// The JSON scalar mapping `comExcel.ts` leaves implicit (it hands the
    /// `JSON.parse` result straight through).
    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(flag) => Self::Bool(*flag),
            serde_json::Value::Number(number) => number
                .as_f64()
                .map(Self::Number)
                .unwrap_or_else(|| Self::Text(number.to_string())),
            serde_json::Value::String(text) => Self::Text(text.clone()),
            other => Self::Text(other.to_string()),
        }
    }
}

/// `comExcel.ts:CellInfo` — one non-empty cell of a sheet's used range.
#[derive(Clone, Debug, PartialEq)]
pub struct CellInfo {
    pub row: i64,
    pub col: i64,
    pub value: CellValue,
    pub formula: Option<String>,
}

/// `comExcel.ts:SheetInfo.usedRange`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsedRange {
    pub rows: i64,
    pub cols: i64,
}

/// `comExcel.ts:SheetInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct SheetInfo {
    pub name: String,
    pub used_range: UsedRange,
    pub cells: Vec<CellInfo>,
}

/// `comExcel.ts:ExcelInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct ExcelInfo {
    pub sheets: Vec<SheetInfo>,
    pub sheet_names: Vec<String>,
}

/// A value `writeCell`/`writeRange` can send. `comExcel.ts` serializes it with
/// `JSON.stringify` and hands the literal to `ConvertFrom-Json`; `None` inside
/// a range row is JSON `null`, which the write loop skips.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ExcelWriteValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl ExcelWriteValue {
    /// `JSON.stringify`'s scalar output. `NaN`/`±Infinity` stringify to `null`
    /// in JS, so they do too here.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> String {
        match self {
            Self::Bool(flag) => flag.to_string(),
            Self::Number(number) => {
                if number.is_finite() {
                    js_number_text(*number)
                } else {
                    "null".to_owned()
                }
            }
            Self::Text(text) => serde_json::Value::String(text.clone()).to_string(),
        }
    }
}

impl From<&str> for ExcelWriteValue {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<String> for ExcelWriteValue {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<i64> for ExcelWriteValue {
    fn from(number: i64) -> Self {
        Self::Number(number as f64)
    }
}

impl From<f64> for ExcelWriteValue {
    fn from(number: f64) -> Self {
        Self::Number(number)
    }
}

impl From<bool> for ExcelWriteValue {
    fn from(flag: bool) -> Self {
        Self::Bool(flag)
    }
}

/// `comExcel.ts:openExcel` — open the workbook, enumerate every sheet's used
/// range, and collect up to 1000 non-empty cells per sheet (the loop's
/// `$count -lt 1000` guard, shared across rows and columns).
pub fn open_excel_script(file_path: &str) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    $result = @{{ sheets = @(); sheetNames = @() }}
    foreach ($sheet in $wb.Sheets) {{
        $result.sheetNames += $sheet.Name
        $ur = $sheet.UsedRange
        $rows = $ur.Rows.Count
        $cols = $ur.Columns.Count
        $cells = @()
        $count = 0
        for ($r = 1; $r -le $rows -and $count -lt 1000; $r++) {{
            for ($c = 1; $c -le $cols -and $count -lt 1000; $c++) {{
                $cell = $sheet.Cells.Item($r, $c)
                $val = $cell.Value2
                if ($null -ne $val) {{
                    $f = $null
                    if ($cell.HasFormula) {{ $f = $cell.Formula }}
                    $entry = @{{ row = $r; col = $c; value = $val }}
                    if ($f) {{ $entry.formula = $f }}
                    $cells += $entry
                    $count++
                }}
            }}
        }}
        $result.sheets += @{{
            name = $sheet.Name
            usedRange = @{{ rows = $rows; cols = $cols }}
            cells = $cells
        }}
    }}
    $result | ConvertTo-Json -Depth 5 -Compress
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:readCell` — `Value2`, printed as `null` when empty, otherwise
/// as one compact JSON scalar.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_cell_script(file_path: &str, sheet: &ExcelSheet, row: i64, col: i64) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {resolve}
    $val = $sheet.Cells.Item({row}, {col}).Value2
    if ($null -eq $val) {{ Write-Output 'null' }} else {{ Write-Output ($val | ConvertTo-Json -Compress) }}
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        resolve = resolve_sheet_script("sheet", sheet),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:readRange` — read a rectangle row by row, using `__NULL__` for
/// an empty cell and `,@($row)` so `ConvertTo-Json` keeps the row boundaries.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_range_script(
    file_path: &str,
    sheet: &ExcelSheet,
    start_row: i64,
    start_col: i64,
    end_row: i64,
    end_col: i64,
) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {resolve}
    $rows = @()
    for ($r = {start_row}; $r -le {end_row}; $r++) {{
        $row = @()
        for ($c = {start_col}; $c -le {end_col}; $c++) {{
            $val = $sheet.Cells.Item($r, $c).Value2
            $row += if ($null -eq $val) {{ '__NULL__' }} else {{ $val }}
        }}
        $rows += ,@($row)
    }}
    $rows | ConvertTo-Json -Depth 3 -Compress
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        resolve = resolve_sheet_script("sheet", sheet),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:writeCell` — one `Value2` assignment from a JSON literal, then
/// `$wb.Save()`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_cell_script(
    file_path: &str,
    sheet: &ExcelSheet,
    row: i64,
    col: i64,
    value: &ExcelWriteValue,
) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {resolve}
    $sheet.Cells.Item({row}, {col}).Value2 = (ConvertFrom-Json '{value}')
    $wb.Save()
    Write-Output 'true'
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        resolve = resolve_sheet_script("sheet", sheet),
        value = ps_escape(&value.to_json()),
        cleanup = excel_cleanup_script(true),
    )
}

/// `JSON.stringify`-shaped `[[...],[...]]` for [`write_range_script`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn json_range_data(data: &[Vec<Option<ExcelWriteValue>>]) -> String {
    let rows: Vec<String> = data
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|cell| {
                    cell.as_ref()
                        .map(ExcelWriteValue::to_json)
                        .unwrap_or_else(|| "null".to_owned())
                })
                .collect();
            format!("[{}]", cells.join(","))
        })
        .collect();
    format!("[{}]", rows.join(","))
}

/// `comExcel.ts:writeRange` — one JSON payload parsed into `$data`, then a
/// double loop that writes numbers as `[double]` and everything else as
/// `[string]`, skipping `null`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_range_script(
    file_path: &str,
    sheet: &ExcelSheet,
    start_row: i64,
    start_col: i64,
    data: &[Vec<Option<ExcelWriteValue>>],
) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {resolve}
    $data = ConvertFrom-Json '{data}'
    for ($r = 0; $r -lt $data.Count; $r++) {{
        $row = $data[$r]
        for ($c = 0; $c -lt $row.Count; $c++) {{
            $val = $row[$c]
            if ($null -ne $val) {{
                if ($val -is [int] -or $val -is [long] -or $val -is [double] -or $val -is [decimal]) {{
                    $sheet.Cells.Item({start_row} + $r, {start_col} + $c).Value2 = [double]$val
                }} else {{
                    $sheet.Cells.Item({start_row} + $r, {start_col} + $c).Value2 = [string]$val
                }}
            }}
        }}
    }}
    $wb.Save()
    Write-Output 'true'
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        resolve = resolve_sheet_script("sheet", sheet),
        data = ps_escape(&json_range_data(data)),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:setFormula` — assign `.Formula`, then save.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_formula_script(
    file_path: &str,
    sheet: &ExcelSheet,
    row: i64,
    col: i64,
    formula: &str,
) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {resolve}
    $sheet.Cells.Item({row}, {col}).Formula = '{formula}'
    $wb.Save()
    Write-Output 'true'
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        resolve = resolve_sheet_script("sheet", sheet),
        formula = ps_escape(formula),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:saveExcel` — `SaveAs` when a destination is given, otherwise
/// `Save` in place.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_excel_script(file_path: &str, save_path: Option<&str>) -> String {
    let save_command = match save_path {
        Some(path) => format!("$wb.SaveAs('{}')", ps_escape(path)),
        None => "$wb.Save()".to_owned(),
    };
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Open('{file_path}')
    {save_command}
    Write-Output 'true'
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        file_path = ps_escape(file_path),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:createExcel` — a new workbook saved at `save_path`.
pub fn create_excel_script(save_path: &str) -> String {
    format!(
        r"
{init}
try {{
    $wb = $excel.Workbooks.Add()
    $wb.SaveAs('{save_path}')
    Write-Output 'true'
}} finally {{
    {cleanup}
}}
",
        init = EXCEL_INIT,
        save_path = ps_escape(save_path),
        cleanup = excel_cleanup_script(true),
    )
}

/// `comExcel.ts:ps` — stdout trimmed; a non-zero exit with stderr becomes
/// `PowerShell error: <stderr>` (the source's exact `Error` message).
fn ps_com(shell: &dyn Shell, script: &str) -> Result<String, String> {
    let output = exec_powershell(shell, script);
    let stderr = output.stderr.trim();
    if output.code != 0 && !stderr.is_empty() {
        return Err(format!("PowerShell error: {stderr}"));
    }
    Ok(output.stdout.trim().to_owned())
}

/// `comExcel.ts:openExcel`'s normalization of PowerShell's single-element
/// arrays (`sheets`/`sheetNames`/`cells` lose their array wrapper when they
/// have one element) plus the `JSON.parse` result mapping.
pub fn parse_excel_info(raw: &str) -> Option<ExcelInfo> {
    let parsed: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let sheet_values: Vec<&serde_json::Value> = match parsed.get("sheets") {
        Some(serde_json::Value::Array(items)) => items.iter().collect(),
        Some(other) if !other.is_null() => vec![other],
        _ => Vec::new(),
    };
    let sheet_names: Vec<String> = match parsed.get("sheetNames") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
        Some(serde_json::Value::String(name)) => vec![name.clone()],
        _ => Vec::new(),
    };
    Some(ExcelInfo {
        sheets: sheet_values
            .iter()
            .map(|sheet| parse_sheet_info(sheet))
            .collect(),
        sheet_names,
    })
}

fn parse_sheet_info(value: &serde_json::Value) -> SheetInfo {
    let used_range = value.get("usedRange");
    let cells = match value.get("cells") {
        Some(serde_json::Value::Array(items)) => items.iter().map(parse_cell_info).collect(),
        Some(other) if !other.is_null() => vec![parse_cell_info(other)],
        _ => Vec::new(),
    };
    SheetInfo {
        name: value
            .get("name")
            .and_then(|name| name.as_str())
            .unwrap_or("")
            .to_owned(),
        used_range: UsedRange {
            rows: json_i64(used_range.and_then(|range| range.get("rows")), 0),
            cols: json_i64(used_range.and_then(|range| range.get("cols")), 0),
        },
        cells,
    }
}

fn parse_cell_info(value: &serde_json::Value) -> CellInfo {
    CellInfo {
        row: json_i64(value.get("row"), 0),
        col: json_i64(value.get("col"), 0),
        value: value
            .get("value")
            .map(CellValue::from_json)
            .unwrap_or(CellValue::Null),
        formula: value
            .get("formula")
            .and_then(|formula| formula.as_str())
            .filter(|formula| !formula.is_empty())
            .map(str::to_owned),
    }
}

fn json_i64(value: Option<&serde_json::Value>, default: i64) -> i64 {
    match value {
        Some(serde_json::Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64))
            .unwrap_or(default),
        _ => default,
    }
}

/// `comExcel.ts:readCell`'s `raw === 'null' || raw === '' ? null :
/// JSON.parse(raw)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_cell_output(raw: &str) -> Result<Option<CellValue>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("Invalid JSON from readCell: {error}"))?;
    Ok(if value.is_null() {
        None
    } else {
        Some(CellValue::from_json(&value))
    })
}

/// `comExcel.ts:readRange`'s parse: an empty stdout is `[]`; a flat array is
/// PowerShell's unrolled single row, so it is wrapped back into a row; the
/// `__NULL__` sentinel becomes `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_range_output(raw: &str) -> Result<Vec<Vec<Option<CellValue>>>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("Invalid JSON from readRange: {error}"))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| "Invalid JSON from readRange: expected an array".to_owned())?;
    let wrap_single_row = !matches!(items.first(), Some(serde_json::Value::Array(_)));
    let rows: Vec<&serde_json::Value> = if wrap_single_row {
        vec![&parsed]
    } else {
        items.iter().collect()
    };
    rows.iter()
        .map(|row| {
            let cells = row
                .as_array()
                .ok_or_else(|| "Invalid JSON from readRange: row is not an array".to_owned())?;
            Ok(cells
                .iter()
                .map(|cell| {
                    if cell.is_null() || cell.as_str() == Some("__NULL__") {
                        None
                    } else {
                        Some(CellValue::from_json(cell))
                    }
                })
                .collect())
        })
        .collect()
}

/// `comExcel.ts`'s write helpers return `ps(script) === 'true'`.
pub fn excel_ok(raw: &str) -> bool {
    raw.trim() == "true"
}

/// `comExcel.ts:openExcel`, live over the [`Shell`] seam. The `'No output from
/// openExcel'` message is the source's exact string.
pub fn open_excel(shell: &dyn Shell, file_path: &str) -> Result<ExcelInfo, String> {
    let raw = ps_com(shell, &open_excel_script(file_path))?;
    if raw.is_empty() {
        return Err("No output from openExcel".to_owned());
    }
    parse_excel_info(&raw).ok_or_else(|| "Invalid JSON from openExcel".to_owned())
}

/// `comExcel.ts:readCell`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_cell(
    shell: &dyn Shell,
    file_path: &str,
    sheet: &ExcelSheet,
    row: i64,
    col: i64,
) -> Result<Option<CellValue>, String> {
    let raw = ps_com(shell, &read_cell_script(file_path, sheet, row, col))?;
    parse_cell_output(&raw)
}

/// `comExcel.ts:readRange`, live over the [`Shell`] seam.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_range(
    shell: &dyn Shell,
    file_path: &str,
    sheet: &ExcelSheet,
    start_row: i64,
    start_col: i64,
    end_row: i64,
    end_col: i64,
) -> Result<Vec<Vec<Option<CellValue>>>, String> {
    let raw = ps_com(
        shell,
        &read_range_script(file_path, sheet, start_row, start_col, end_row, end_col),
    )?;
    parse_range_output(&raw)
}

/// `comExcel.ts:writeCell`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_cell(
    shell: &dyn Shell,
    file_path: &str,
    sheet: &ExcelSheet,
    row: i64,
    col: i64,
    value: &ExcelWriteValue,
) -> Result<bool, String> {
    let raw = ps_com(shell, &write_cell_script(file_path, sheet, row, col, value))?;
    Ok(excel_ok(&raw))
}

/// `comExcel.ts:writeRange`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_range(
    shell: &dyn Shell,
    file_path: &str,
    sheet: &ExcelSheet,
    start_row: i64,
    start_col: i64,
    data: &[Vec<Option<ExcelWriteValue>>],
) -> Result<bool, String> {
    let raw = ps_com(
        shell,
        &write_range_script(file_path, sheet, start_row, start_col, data),
    )?;
    Ok(excel_ok(&raw))
}

/// `comExcel.ts:setFormula`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_formula(
    shell: &dyn Shell,
    file_path: &str,
    sheet: &ExcelSheet,
    row: i64,
    col: i64,
    formula: &str,
) -> Result<bool, String> {
    let raw = ps_com(
        shell,
        &set_formula_script(file_path, sheet, row, col, formula),
    )?;
    Ok(excel_ok(&raw))
}

/// `comExcel.ts:saveExcel`, live over the [`Shell`] seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn save_excel(
    shell: &dyn Shell,
    file_path: &str,
    save_path: Option<&str>,
) -> Result<bool, String> {
    let raw = ps_com(shell, &save_excel_script(file_path, save_path))?;
    Ok(excel_ok(&raw))
}

/// `comExcel.ts:createExcel`, live over the [`Shell`] seam.
pub fn create_excel(shell: &dyn Shell, save_path: &str) -> Result<bool, String> {
    let raw = ps_com(shell, &create_excel_script(save_path))?;
    Ok(excel_ok(&raw))
}

/// The Office/OCR surface the executor installs: one handle holding the same
/// [`Shell`] the platform back-end uses, so every script in this file is
/// reachable from the production `ComputerExecutor` (`create_cli_executor`)
/// without a second seam. Each method is a direct delegation; the free
/// functions above/below stay the test surface.
pub struct Win32Office {
    shell: Arc<dyn Shell>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Win32Office {
    pub fn new(shell: Arc<dyn Shell>) -> Self {
        Self { shell }
    }

    pub fn open_excel(&self, file_path: &str) -> Result<ExcelInfo, String> {
        open_excel(&*self.shell, file_path)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn read_cell(
        &self,
        file_path: &str,
        sheet: &ExcelSheet,
        row: i64,
        col: i64,
    ) -> Result<Option<CellValue>, String> {
        read_cell(&*self.shell, file_path, sheet, row, col)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_range(
        &self,
        file_path: &str,
        sheet: &ExcelSheet,
        start_row: i64,
        start_col: i64,
        end_row: i64,
        end_col: i64,
    ) -> Result<Vec<Vec<Option<CellValue>>>, String> {
        read_range(
            &*self.shell,
            file_path,
            sheet,
            start_row,
            start_col,
            end_row,
            end_col,
        )
    }

    pub fn write_cell(
        &self,
        file_path: &str,
        sheet: &ExcelSheet,
        row: i64,
        col: i64,
        value: &ExcelWriteValue,
    ) -> Result<bool, String> {
        write_cell(&*self.shell, file_path, sheet, row, col, value)
    }

    pub fn write_range(
        &self,
        file_path: &str,
        sheet: &ExcelSheet,
        start_row: i64,
        start_col: i64,
        data: &[Vec<Option<ExcelWriteValue>>],
    ) -> Result<bool, String> {
        write_range(&*self.shell, file_path, sheet, start_row, start_col, data)
    }

    pub fn set_formula(
        &self,
        file_path: &str,
        sheet: &ExcelSheet,
        row: i64,
        col: i64,
        formula: &str,
    ) -> Result<bool, String> {
        set_formula(&*self.shell, file_path, sheet, row, col, formula)
    }

    pub fn save_excel(&self, file_path: &str, save_path: Option<&str>) -> Result<bool, String> {
        save_excel(&*self.shell, file_path, save_path)
    }

    pub fn create_excel(&self, save_path: &str) -> Result<bool, String> {
        create_excel(&*self.shell, save_path)
    }

    pub fn ocr_region(&self, x: f64, y: f64, w: f64, h: f64, lang: Option<&str>) -> OcrResult {
        ocr_region(&*self.shell, x, y, w, h, lang)
    }

    pub fn ocr_window(&self, window_title: &str, lang: Option<&str>) -> OcrResult {
        ocr_window(&*self.shell, window_title, lang)
    }

    pub fn open_word(&self, file_path: &str) -> WordDocInfo {
        open_word(&*self.shell, file_path)
    }

    /// [`open_word_checked`] through the same handle. `apps.open` needs the
    /// error arm; `comWord.ts` itself has none.
    pub fn open_word_checked(&self, file_path: &str) -> Result<WordDocInfo, String> {
        open_word_checked(&*self.shell, file_path)
    }

    pub fn read_word_text(&self, file_path: &str) -> String {
        read_word_text(&*self.shell, file_path)
    }

    pub fn insert_text(&self, file_path: &str, para_index: i64, text: &str) -> bool {
        insert_text(&*self.shell, file_path, para_index, text)
    }

    pub fn find_replace(
        &self,
        file_path: &str,
        find: &str,
        replace: &str,
        replace_all: Option<bool>,
    ) -> i64 {
        find_replace(&*self.shell, file_path, find, replace, replace_all)
    }

    pub fn insert_table(
        &self,
        file_path: &str,
        rows: i64,
        cols: i64,
        data: &[Vec<String>],
    ) -> bool {
        insert_table(&*self.shell, file_path, rows, cols, data)
    }

    pub fn save_word(&self, file_path: &str, save_path: Option<&str>) -> bool {
        save_word(&*self.shell, file_path, save_path)
    }

    pub fn save_as_pdf(&self, file_path: &str, pdf_path: &str) -> bool {
        save_as_pdf(&*self.shell, file_path, pdf_path)
    }

    pub fn create_word(&self, save_path: &str) -> bool {
        create_word(&*self.shell, save_path)
    }
}

// ---------------------------------------------------------------------------
// ocr.ts — Windows.Media.Ocr over a captured region
// ---------------------------------------------------------------------------
//
// Legacy builds one PowerShell script that screenshots the region, saves a PNG,
// decodes it into a `SoftwareBitmap` through WinRT, runs
// `OcrEngine.TryCreateFromLanguage(...).RecognizeAsync`, and prints a compact
// JSON `{text, lines:[{text, bounds:{x,y,w,h}}], language}`. `runPs` never
// inspects the exit code and every failure arm is the same empty result, so the
// port has no error string of its own: the two sentinels belong to the
// window-rect helper (`NOT_FOUND`, `INVALID_SIZE`), as in the source.

/// `ocr.ts:OcrLine.bounds` — the union of the line's word rects, cast to `int`
/// by the script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OcrBounds {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

/// `ocr.ts:OcrLine`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OcrLine {
    pub text: String,
    pub bounds: OcrBounds,
}

/// `ocr.ts:OcrResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OcrResult {
    pub text: String,
    pub lines: Vec<OcrLine>,
    pub language: String,
}

impl OcrResult {
    /// `ocr.ts:emptyResult`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn empty(language: &str) -> Self {
        Self {
            text: String::new(),
            lines: Vec::new(),
            language: language.to_owned(),
        }
    }
}

impl Default for OcrResult {
    fn default() -> Self {
        Self::empty("en-US")
    }
}

/// Default per-operation timeout (in milliseconds) for WinRT async tasks awaited
/// inside the generated PowerShell OCR script (`Await` helper).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OCR_WINRT_WAIT_TIMEOUT_MS: u64 = 15_000;

/// Default wall-clock timeout (in milliseconds) for a bounded PowerShell OCR
/// child process execution on the Rust side.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OCR_PROCESS_TIMEOUT_MS: u64 = 30_000;

/// Maximum bytes retained per stream (stdout / stderr) by the bounded OCR child
/// runner while continuing to drain the pipe so the child never deadlocks.
const OCR_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum grace period spent waiting for pipe reader threads to observe EOF
/// after the child process (and its job object) has exited or been terminated.
const OCR_PIPE_DRAIN_GRACE_MS: u64 = 250;

/// `ocr.ts:buildOcrRegionScript` — the whole CaptureFromScreen -> PNG ->
/// WinRT decode -> `OcrEngine.RecognizeAsync` pipeline. Coordinate formatting
/// matches JS template interpolation (`String(number)`); the language tag is
/// PowerShell-single-quote-escaped, which the source does not do.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ocr_region_script(x: f64, y: f64, w: f64, h: f64, lang: &str) -> String {
    ocr_region_script_with_options(x, y, w, h, lang, OCR_WINRT_WAIT_TIMEOUT_MS, None)
}

/// Same as [`ocr_region_script`], but binds `$tmpFile` to a caller-supplied
/// scratch PNG path so Rust-side cleanup can still unlink the file if the
/// PowerShell child is forcefully terminated before its `finally` block runs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ocr_region_script_with_tmp_file(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    lang: &str,
    tmp_file: &str,
) -> String {
    ocr_region_script_with_options(x, y, w, h, lang, OCR_WINRT_WAIT_TIMEOUT_MS, Some(tmp_file))
}

fn ocr_region_script_with_options(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    lang: &str,
    winrt_timeout_ms: u64,
    tmp_file: Option<&str>,
) -> String {
    let lang = ps_escape(lang);
    let timeout_ms = winrt_timeout_ms.clamp(1, i32::MAX as u64);
    let tmp_file_assignment = match tmp_file {
        Some(path) => format!("$tmpFile = '{}'", ps_escape(path)),
        None => r#"$tmpFile = [System.IO.Path]::Combine([System.IO.Path]::GetTempPath(), "ocrtemp_$([guid]::NewGuid().ToString('N')).png")"#.to_owned(),
    };
    format!(
        r#"
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Runtime.WindowsRuntime

# Load WinRT types
$null = [Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Graphics.Imaging.SoftwareBitmap, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Storage.StorageFile, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Storage.Streams.RandomAccessStream, Windows.Foundation, ContentType = WindowsRuntime]
$null = [Windows.Globalization.Language, Windows.Foundation, ContentType = WindowsRuntime]

# Await helper for WinRT async operations
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and
    $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
}})[0]
Function Await($WinRtTask, $ResultType, [int]$TimeoutMs = {timeout_ms}) {{
    $asTask = $asTaskGeneric.MakeGenericMethod($ResultType)
    $netTask = $asTask.Invoke($null, @($WinRtTask))
    if (-not $netTask.Wait($TimeoutMs)) {{
        try {{
            if ($null -ne $WinRtTask) {{ $WinRtTask.Cancel() }}
        }} catch [System.Exception] {{ }}
        throw (New-Object System.TimeoutException "WinRT OCR operation timed out after $TimeoutMs ms")
    }}
    $netTask.Result
}}

$tmpFile = $null
$stream = $null
try {{
    # Step 1: Screenshot region
    $bmp = New-Object System.Drawing.Bitmap({w}, {h})
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen({x}, {y}, 0, 0, (New-Object System.Drawing.Size({w}, {h})))
    $g.Dispose()

    # Step 2: Save to temp file
    {tmp_file_assignment}
    $bmp.Save($tmpFile, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()

    # Step 3: Open as StorageFile -> BitmapDecoder -> SoftwareBitmap
    $storageFile = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($tmpFile)) ([Windows.Storage.StorageFile])
    $stream = Await ($storageFile.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
    $decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
    $softwareBmp = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])

    # Step 4: Create OCR engine
    $ocrLang = New-Object Windows.Globalization.Language('{lang}')
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($ocrLang)
    if ($engine -eq $null) {{
        # Fallback to en-US
        $ocrLang = New-Object Windows.Globalization.Language('en-US')
        $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($ocrLang)
    }}
    if ($engine -eq $null) {{
        Write-Output '{{"text":"","lines":[],"language":"{lang}"}}'
        return
    }}

    # Step 5: Run OCR
    $ocrResult = Await ($engine.RecognizeAsync($softwareBmp)) ([Windows.Media.Ocr.OcrResult])

    # Step 6: Extract lines with bounding rects
    $lines = @()
    foreach ($line in $ocrResult.Lines) {{
        $minX = [double]::MaxValue; $minY = [double]::MaxValue
        $maxX = 0.0; $maxY = 0.0
        foreach ($word in $line.Words) {{
            $r = $word.BoundingRect
            if ($r.X -lt $minX) {{ $minX = $r.X }}
            if ($r.Y -lt $minY) {{ $minY = $r.Y }}
            if (($r.X + $r.Width) -gt $maxX) {{ $maxX = $r.X + $r.Width }}
            if (($r.Y + $r.Height) -gt $maxY) {{ $maxY = $r.Y + $r.Height }}
        }}
        $lines += @{{
            text = $line.Text
            bounds = @{{
                x = [int]$minX
                y = [int]$minY
                w = [int]($maxX - $minX)
                h = [int]($maxY - $minY)
            }}
        }}
    }}

    $output = @{{
        text = $ocrResult.Text
        lines = $lines
        language = $ocrLang.LanguageTag
    }}
    Write-Output (ConvertTo-Json $output -Depth 4 -Compress)

}} catch {{
    Write-Output '{{"text":"","lines":[],"language":"{lang}"}}'
}} finally {{
    if ($null -ne $stream) {{
        try {{ $stream.Dispose() }} catch {{ }}
    }}
    if ($null -ne $tmpFile) {{
        Remove-Item $tmpFile -ErrorAction SilentlyContinue
    }}
}}
"#,
        x = js_number_text(x),
        y = js_number_text(y),
        w = js_number_text(w),
        h = js_number_text(h),
        lang = lang,
        timeout_ms = timeout_ms,
        tmp_file_assignment = tmp_file_assignment,
    )
}

/// `ocr.ts:buildGetWindowRectScript` — `FindWindow(null, title)` then
/// `GetWindowRect`, printed as `x,y,w,h` or one of the two sentinels.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_window_rect_script(window_title: &str) -> String {
    let escaped = ps_escape(window_title);
    format!(
        r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class WinRect {{
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern IntPtr FindWindow(string c, string t);
    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT {{ public int L, T, R, B; }}
    public static string Get(string title) {{
        IntPtr hwnd = FindWindow(null, title);
        if (hwnd == IntPtr.Zero) return "NOT_FOUND";
        RECT r; GetWindowRect(hwnd, out r);
        int w = r.R - r.L; int h = r.B - r.T;
        if (w <= 0 || h <= 0) return "INVALID_SIZE";
        return r.L + "," + r.T + "," + w + "," + h;
    }}
}}
'@
[WinRect]::Get('{escaped}')
"#
    )
}

/// `ocr.ts:ocrWindow`'s rect parse — `NOT_FOUND`, `INVALID_SIZE`, an empty
/// line, a non-four-part line, or a zero/NaN width or height all mean "no
/// rectangle", exactly as the source's `if (!w || !h)` test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_window_rect(raw: &str) -> Option<(f64, f64, f64, f64)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "NOT_FOUND" || trimmed == "INVALID_SIZE" {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(',').collect();
    if parts.len() != 4 {
        return None;
    }
    let numbers: Vec<f64> = parts.iter().map(|part| js_number(part)).collect();
    let (x, y, w, h) = (numbers[0], numbers[1], numbers[2], numbers[3]);
    if w == 0.0 || h == 0.0 || w.is_nan() || h.is_nan() {
        return None;
    }
    Some((x, y, w, h))
}

/// `ocr.ts:parseOcrOutput` — empty or malformed JSON is the empty result; a
/// missing field takes the source's fallback.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_ocr_output(raw: &str, lang: &str) -> OcrResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return OcrResult::empty(lang);
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return OcrResult::empty(lang);
    };
    let lines = parsed
        .get("lines")
        .and_then(|lines| lines.as_array())
        .map(|items| {
            items
                .iter()
                .map(|line| {
                    let bounds = line.get("bounds");
                    OcrLine {
                        text: line
                            .get("text")
                            .and_then(|text| text.as_str())
                            .unwrap_or("")
                            .to_owned(),
                        bounds: OcrBounds {
                            x: json_i64(bounds.and_then(|bounds| bounds.get("x")), 0),
                            y: json_i64(bounds.and_then(|bounds| bounds.get("y")), 0),
                            w: json_i64(bounds.and_then(|bounds| bounds.get("w")), 0),
                            h: json_i64(bounds.and_then(|bounds| bounds.get("h")), 0),
                        },
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    OcrResult {
        text: parsed
            .get("text")
            .and_then(|text| text.as_str())
            .unwrap_or("")
            .to_owned(),
        lines,
        language: parsed
            .get("language")
            .and_then(|language| language.as_str())
            .unwrap_or(lang)
            .to_owned(),
    }
}

/// `ocr.ts:ocrRegion`, live over the [`Shell`] seam. `lang` defaults to
/// `en-US`; a non-positive width or height returns the empty result without
/// running anything, exactly as the source's `if (w <= 0 || h <= 0) return
/// emptyResult(language)` does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ocr_region(
    shell: &dyn Shell,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    lang: Option<&str>,
) -> OcrResult {
    let language = lang.unwrap_or("en-US");
    if w <= 0.0 || h <= 0.0 {
        return OcrResult::empty(language);
    }
    let raw = ps(shell, &ocr_region_script(x, y, w, h, language));
    parse_ocr_output(&raw, language)
}

/// `ocr.ts:ocrWindow`, live over the [`Shell`] seam: resolve the window rect
/// first, then OCR that region. A missing/invalid window is the empty result
/// with the requested language.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ocr_window(shell: &dyn Shell, window_title: &str, lang: Option<&str>) -> OcrResult {
    let language = lang.unwrap_or("en-US");
    let raw = ps(shell, &get_window_rect_script(window_title));
    let Some((x, y, w, h)) = parse_window_rect(&raw) else {
        return OcrResult::empty(language);
    };
    ocr_region(shell, x, y, w, h, Some(language))
}

/// Failure returned by [`run_command_with_timeout`] and
/// [`run_command_with_timeout_and_cleanup`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BoundedExecError {
    /// Spawning the child process (or assigning it to its kill-on-close job) failed.
    Spawn(String),
    /// Polling the child process failed with an OS error.
    Wait(String),
    /// The child process did not exit before `timeout_ms`; its process tree was
    /// terminated and reaped.
    Timeout {
        timeout_ms: u64,
        stdout: String,
        stderr: String,
    },
}

impl std::fmt::Display for BoundedExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(err) => write!(f, "failed to spawn child process: {err}"),
            Self::Wait(err) => write!(f, "failed waiting for child process: {err}"),
            Self::Timeout { timeout_ms, .. } => {
                write!(f, "child process timed out after {timeout_ms} ms")
            }
        }
    }
}

impl std::error::Error for BoundedExecError {}

/// Removes a scratch file on drop, retrying briefly if Windows is still
/// closing handles immediately after terminating a child process tree.
struct TempFileGuard {
    path: std::path::PathBuf,
}

impl TempFileGuard {
    fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for attempt in 0..20 {
            match std::fs::remove_file(&self.path) {
                Ok(()) => return,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if attempt < 19 => {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(_) => return,
            }
        }
    }
}

fn ocr_tmp_file() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ocrtemp_{}_{}_{}.png",
        std::process::id(),
        crate::computer_use::now_ms(),
        sequence
    ))
}

fn spawn_pipe_drain<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mut reader) = pipe {
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = OCR_MAX_OUTPUT_BYTES.saturating_sub(captured.len());
                        if remaining > 0 {
                            captured.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
            let _ = tx.send(captured);
        });
    } else {
        let _ = tx.send(Vec::new());
    }
    rx
}

fn collect_pipe_lossy(
    rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    grace: std::time::Duration,
) -> String {
    rx.recv_timeout(grace)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn terminate_and_reap(
    child: &mut std::process::Child,
    job: &mut Option<crate::lifecycle::windows_process::JobHandle>,
) {
    if let Some(job) = job.take() {
        let _ = job.terminate(1);
        drop(job);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Spawn `command` inside a kill-on-close Windows job object (when supported by
/// the host), concurrently drain stdout and stderr so pipes can never deadlock,
/// and enforce a wall-clock `timeout`. On timeout or wait failure the child
/// process tree is terminated and reaped before returning.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_command_with_timeout(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Result<crate::computer_use::seams::ExecOutput, BoundedExecError> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (mut child, mut job) = match crate::lifecycle::windows_process::JobHandle::kill_on_close() {
        Ok(job) => {
            let child = job
                .spawn_helper(command, 0)
                .map_err(|err| BoundedExecError::Spawn(err.to_string()))?;
            (child, Some(job))
        }
        Err(_) => {
            let child = command
                .spawn()
                .map_err(|err| BoundedExecError::Spawn(err.to_string()))?;
            (child, None)
        }
    };

    let stdout_rx = spawn_pipe_drain(child.stdout.take());
    let stderr_rx = spawn_pipe_drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(exit_status)) => break Some(exit_status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    break None;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(err) => {
                terminate_and_reap(&mut child, &mut job);
                return Err(BoundedExecError::Wait(err.to_string()));
            }
        }
    };

    if let Some(exit_status) = status {
        // Reap any lingering descendant processes once the primary child exits.
        drop(job);
        let drain_grace = Duration::from_millis(OCR_PIPE_DRAIN_GRACE_MS.max(500));
        let stdout = collect_pipe_lossy(&stdout_rx, drain_grace);
        let stderr = collect_pipe_lossy(&stderr_rx, drain_grace);
        return Ok(crate::computer_use::seams::ExecOutput {
            code: exit_status.code().unwrap_or(-1),
            stdout,
            stderr,
        });
    }

    terminate_and_reap(&mut child, &mut job);
    let drain_grace = Duration::from_millis(OCR_PIPE_DRAIN_GRACE_MS);
    let stdout = collect_pipe_lossy(&stdout_rx, drain_grace);
    let stderr = collect_pipe_lossy(&stderr_rx, drain_grace);
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    Err(BoundedExecError::Timeout {
        timeout_ms,
        stdout,
        stderr,
    })
}

/// Same as [`run_command_with_timeout`], plus guaranteed Rust-side removal of
/// `temp_file` after the child process exits or is terminated and reaped.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_command_with_timeout_and_cleanup(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
    temp_file: Option<&std::path::Path>,
) -> Result<crate::computer_use::seams::ExecOutput, BoundedExecError> {
    let _cleanup = temp_file.map(TempFileGuard::new);
    run_command_with_timeout(command, timeout)
}

/// Execute a PowerShell OCR script directly with a bounded wall-clock timeout
/// and guaranteed Rust-side temp-file cleanup (even when the process is killed
/// before PowerShell's `finally` block can run).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_ocr_powershell_bounded(
    script: &str,
    timeout: std::time::Duration,
    temp_file: Option<&std::path::Path>,
) -> Result<crate::computer_use::seams::ExecOutput, BoundedExecError> {
    let mut cmd = std::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    run_command_with_timeout_and_cleanup(&mut cmd, timeout, temp_file)
}

/// Bounded Rust-side variant of [`ocr_region`] that owns the temporary PNG path,
/// runs PowerShell under [`run_ocr_powershell_bounded`], kills and reaps the
/// process tree on wall-clock timeout, and removes the temp file on every path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ocr_region_bounded(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    lang: Option<&str>,
    timeout: Option<std::time::Duration>,
) -> Result<OcrResult, BoundedExecError> {
    let language = lang.unwrap_or("en-US");
    if w <= 0.0 || h <= 0.0 {
        return Ok(OcrResult::empty(language));
    }
    let tmp_path = ocr_tmp_file();
    let tmp_text = tmp_path.to_string_lossy();
    let script = ocr_region_script_with_tmp_file(x, y, w, h, language, &tmp_text);
    let timeout =
        timeout.unwrap_or_else(|| std::time::Duration::from_millis(OCR_PROCESS_TIMEOUT_MS));
    let output = run_ocr_powershell_bounded(&script, timeout, Some(&tmp_path))?;
    Ok(parse_ocr_output(output.stdout.trim(), language))
}

#[cfg(test)]
mod ocr_cleanup_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct OcrScriptProbe {
        script: Mutex<Option<String>>,
    }

    impl Shell for OcrScriptProbe {
        fn run(
            &self,
            command: &str,
            args: &[String],
            _input: Option<&str>,
        ) -> crate::computer_use::seams::ExecOutput {
            assert_eq!(command, "powershell");
            *self.script.lock().unwrap() = args.last().cloned();
            crate::computer_use::seams::ExecOutput::ok(
                r#"{"text":"recognized","lines":[],"language":"en-US"}"#,
            )
        }
    }

    #[test]
    fn ocr_region_cleanup_is_in_finally_for_success_return_and_catch_paths() {
        let shell = OcrScriptProbe::default();
        let result = ocr_region(&shell, 1.0, 2.0, 3.0, 4.0, None);
        assert_eq!(result.text, "recognized");

        let script = shell.script.lock().unwrap().clone().unwrap();
        let catch = script.find("} catch {").unwrap();
        let finally = script.find("} finally {").unwrap();
        let engine_null = script.find("if ($engine -eq $null)").unwrap();
        let early_return = script[engine_null..].find("return").unwrap() + engine_null;
        let cleanup = &script[finally..];

        assert!(catch < finally);
        assert!(engine_null < early_return && early_return < finally);
        assert!(script.find("$tmpFile = $null").unwrap() < finally);
        assert_eq!(script.matches("$stream.Dispose()").count(), 1);
        assert_eq!(
            script
                .matches("Remove-Item $tmpFile -ErrorAction SilentlyContinue")
                .count(),
            1
        );
        assert!(cleanup.contains("if ($null -ne $stream)"));
    }

    #[test]
    fn ocr_region_script_uses_bounded_winrt_wait_instead_of_infinite_wait() {
        assert!(OCR_WINRT_WAIT_TIMEOUT_MS > 0);
        assert!(OCR_PROCESS_TIMEOUT_MS >= OCR_WINRT_WAIT_TIMEOUT_MS);

        let script = ocr_region_script(10.0, 20.0, 300.0, 120.0, "en-US");
        assert!(
            !script.contains("Wait(-1)"),
            "WinRT Await helper must never wait infinitely with Wait(-1)"
        );
        assert!(script.contains(&format!("[int]$TimeoutMs = {OCR_WINRT_WAIT_TIMEOUT_MS}")));
        assert!(script.contains("if (-not $netTask.Wait($TimeoutMs))"));
        assert!(script.contains("$WinRtTask.Cancel()"));
        assert!(script.contains("System.TimeoutException"));

        let custom_tmp = ocr_region_script_with_tmp_file(
            10.0,
            20.0,
            300.0,
            120.0,
            "en-US",
            r"C:\Temp\o'cr_probe.png",
        );
        assert!(!custom_tmp.contains("Wait(-1)"));
        assert!(custom_tmp.contains(r"$tmpFile = 'C:\Temp\o''cr_probe.png'"));
        assert!(custom_tmp.contains("Remove-Item $tmpFile -ErrorAction SilentlyContinue"));
    }

    #[test]
    fn bounded_child_wait_times_out_kills_process_tree_and_cleans_up_temp_file() {
        use std::os::windows::process::CommandExt as _;

        let tmp_file = ocr_tmp_file();
        std::fs::write(&tmp_file, b"synthetic-ocr-temp").unwrap();
        assert!(tmp_file.exists());

        // Deliberately slow synthetic command (no desktop/OCR access) that also
        // holds an open write handle on `tmp_file` while its descendant `ping`
        // sleeps; cleanup can only succeed once the process tree is killed and
        // reaped.
        let mut cmd = std::process::Command::new("cmd");
        cmd.arg("/C").raw_arg(format!(
            r#"echo busy & ping -n 30 127.0.0.1 >> "{}""#,
            tmp_file.display()
        ));

        let start = Instant::now();
        let err = run_command_with_timeout_and_cleanup(
            &mut cmd,
            Duration::from_millis(150),
            Some(&tmp_file),
        )
        .expect_err("slow synthetic subprocess must time out");
        let elapsed = start.elapsed();

        match err {
            BoundedExecError::Timeout { timeout_ms, .. } => {
                assert_eq!(timeout_ms, 150);
            }
            other => panic!("expected Timeout error, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "bounded wait took too long to terminate hanging child: {elapsed:?}"
        );
        assert!(
            !tmp_file.exists(),
            "temp file must be removed even when the subprocess is killed on timeout"
        );
    }

    #[test]
    fn bounded_child_wait_drains_large_stdout_without_deadlock_and_cleans_temp_file() {
        let tmp_file = ocr_tmp_file();
        std::fs::write(&tmp_file, b"synthetic-ocr-temp-ok").unwrap();
        assert!(tmp_file.exists());

        // Emit >12 KiB (>4 KiB Windows anonymous pipe buffer) to verify
        // concurrent stdout draining prevents pipe deadlock.
        let mut cmd = std::process::Command::new("cmd");
        cmd.args([
            "/C",
            "for /L %i in (1,1,200) do @echo 0123456789012345678901234567890123456789012345678901234567890123",
        ]);

        let output =
            run_command_with_timeout_and_cleanup(&mut cmd, Duration::from_secs(5), Some(&tmp_file))
                .expect("large stdout synthetic command should complete without deadlock");

        assert_eq!(output.code, 0);
        assert!(
            output.stdout.len() >= 12_000,
            "expected >12 KiB drained stdout, got {} bytes",
            output.stdout.len()
        );
        assert!(
            !tmp_file.exists(),
            "temp file must be cleaned up on normal completion"
        );
    }
}

/// JS `String(number)` for the values a script interpolates: `NaN` and
/// infinities keep their JS spelling and `-0` prints as `0`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_number_text(number: f64) -> String {
    if number.is_nan() {
        "NaN".to_owned()
    } else if number == f64::INFINITY {
        "Infinity".to_owned()
    } else if number == f64::NEG_INFINITY {
        "-Infinity".to_owned()
    } else if number == 0.0 {
        "0".to_owned()
    } else {
        format!("{number}")
    }
}

/// JS `Number(text)` for the window-rect fields: empty is `0`, an unparseable
/// field is `NaN` (which the caller treats as "no rectangle" only for w/h).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_number(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        0.0
    } else {
        trimmed.parse::<f64>().unwrap_or(f64::NAN)
    }
}

/// `windowBorder.ts` — the DWM border-color block, and the script for each
/// of its three operations.
pub const DWM_TYPES: &str = r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;

public class CuDwm {
    [DllImport("dwmapi.dll")]
    public static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref uint val, int size);

    // DWMWA_BORDER_COLOR = 34 (Win11 22000+)
    // COLORREF format: 0x00BBGGRR
    public static int SetBorderColor(IntPtr hwnd, byte r, byte g, byte b) {
        uint color = (uint)((b << 16) | (g << 8) | r);
        return DwmSetWindowAttribute(hwnd, 34, ref color, 4);
    }

    public static int ResetBorder(IntPtr hwnd) {
        uint def = 0xFFFFFFFF; // DWMWA_COLOR_DEFAULT
        return DwmSetWindowAttribute(hwnd, 34, ref def, 4);
    }
}
'@
"#;

/// `windowBorder.ts:markBound` — green (0, 200, 0).
pub fn mark_bound_script(hwnd: i64) -> String {
    format!("{DWM_TYPES}; [CuDwm]::SetBorderColor([IntPtr]{hwnd}, 0, 200, 0)")
}

/// `windowBorder.ts:unmarkBound`.
pub fn unmark_bound_script(hwnd: i64) -> String {
    format!("{DWM_TYPES}; [CuDwm]::ResetBorder([IntPtr]{hwnd})")
}

/// `windowBorder.ts:setBorderColor`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_border_color_script(hwnd: i64, r: u8, g: u8, b: u8) -> String {
    format!("{DWM_TYPES}; [CuDwm]::SetBorderColor([IntPtr]{hwnd}, {r}, {g}, {b})")
}

/// `windowBorder.ts` success is the printed `0` (S_OK).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dwm_ok(raw: &str) -> bool {
    raw.trim() == "0"
}

// ---------------------------------------------------------------------------
// linux.ts pure helpers
// ---------------------------------------------------------------------------

/// `platforms/linux.ts` `KEY_MAP` — xdotool key names.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn linux_key_map(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => "Return".to_owned(),
        "tab" => "Tab".to_owned(),
        "space" => "space".to_owned(),
        "backspace" => "BackSpace".to_owned(),
        "delete" => "Delete".to_owned(),
        "escape" | "esc" => "Escape".to_owned(),
        "left" => "Left".to_owned(),
        "up" => "Up".to_owned(),
        "right" => "Right".to_owned(),
        "down" => "Down".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "Prior".to_owned(),
        "pagedown" => "Next".to_owned(),
        "f1" => "F1".to_owned(),
        "f2" => "F2".to_owned(),
        "f3" => "F3".to_owned(),
        "f4" => "F4".to_owned(),
        "f5" => "F5".to_owned(),
        "f6" => "F6".to_owned(),
        "f7" => "F7".to_owned(),
        "f8" => "F8".to_owned(),
        "f9" => "F9".to_owned(),
        "f10" => "F10".to_owned(),
        "f11" => "F11".to_owned(),
        "f12" => "F12".to_owned(),
        "shift" | "lshift" | "rshift" => "shift".to_owned(),
        "control" | "ctrl" | "lcontrol" | "rcontrol" => "ctrl".to_owned(),
        "alt" | "option" | "lalt" | "ralt" => "alt".to_owned(),
        "win" | "meta" | "command" | "cmd" | "super" => "super".to_owned(),
        "insert" => "Insert".to_owned(),
        "printscreen" => "Print".to_owned(),
        "pause" => "Pause".to_owned(),
        "numlock" => "Num_Lock".to_owned(),
        "capslock" => "Caps_Lock".to_owned(),
        "scrolllock" => "Scroll_Lock".to_owned(),
        other => other.to_owned(),
    }
}

/// `platforms/linux.ts` `input.keys()` — the combo string for
/// `xdotool key`, or `None` when there is no final (non-modifier) key, in
/// which case legacy returns early without running anything.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn linux_key_combo(parts: &[String]) -> Option<String> {
    let mut modifiers: Vec<String> = Vec::new();
    let mut final_key: Option<String> = None;
    for part in parts {
        if is_modifier_key(&part.to_ascii_lowercase()) {
            modifiers.push(linux_key_map(part));
        } else {
            final_key = Some(part.clone());
        }
    }
    let final_key = final_key?;
    let mut combo = modifiers;
    combo.push(linux_key_map(&final_key));
    Some(combo.join("+"))
}

/// `platforms/linux.ts` `input.scroll()` — the xdotool button and repeat
/// count, or `None` when the rounded amount is zero (legacy runs nothing).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn linux_scroll(amount: f64, vertical: bool) -> Option<(String, i64)> {
    let btn = if vertical {
        if amount >= 0.0 { "5" } else { "4" }
    } else if amount >= 0.0 {
        "7"
    } else {
        "6"
    };
    let repeats = amount.round().abs() as i64;
    if repeats > 0 {
        Some((btn.to_owned(), repeats))
    } else {
        None
    }
}

/// `platforms/linux.ts` `mouseButtonNum`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn linux_mouse_button(button: &str) -> &'static str {
    match button {
        "left" => "1",
        "right" => "3",
        _ => "2",
    }
}

/// `platforms/linux.ts` `display.listAll()` line format — one
/// `NAME connected [primary] WxH+X+Y` line per display, or `None` for
/// non-display lines. Indexing is the caller's `idx++`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LinuxDisplay {
    pub width: i64,
    pub height: i64,
}

/// Parse one `xrandr --query` line.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_xrandr_line(line: &str) -> Option<LinuxDisplay> {
    let mut parts = line.split_whitespace();
    let _name = parts.next()?;
    if parts.next()? != "connected" {
        return None;
    }
    let mut rest = parts;
    // Optional `primary` token before the geometry.
    let geom = loop {
        let tok = rest.next()?;
        if tok == "primary" {
            continue;
        }
        break tok;
    };
    let (dims, _offset) = geom.split_once('+')?;
    let (w, h) = dims.split_once('x')?;
    Some(LinuxDisplay {
        width: w.parse().ok()?,
        height: h.parse().ok()?,
    })
}

/// `platforms/linux.ts` — the fallback when xrandr parses to nothing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const LINUX_FALLBACK_DISPLAY: LinuxDisplay = LinuxDisplay {
    width: 1920,
    height: 1080,
};

/// `platforms/linux.ts` `display.getSize()` selection: the matching display,
/// else the first; the caller substitutes the fallback when the list is empty.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn linux_display_for<'a>(
    displays: &'a [LinuxDisplay],
    display_id: Option<i64>,
) -> Option<&'a LinuxDisplay> {
    if let Some(id) = display_id {
        if let Some(d) = displays.get(id as usize) {
            return Some(d);
        }
    }
    displays.first()
}

// ---------------------------------------------------------------------------
// Linux .desktop parsing (platforms/linux.ts listInstalled)
// ---------------------------------------------------------------------------

/// One installed app (`.desktop` file).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LinuxInstalledApp {
    pub id: String,
    pub display_name: String,
    pub path: String,
}

/// Parse one `.desktop` file's content. `None` when it is hidden
/// (`NoDisplay=true`) or has no `Name=`. The `Exec=` first token is the path,
/// as in the source's `exec.split(/\s+/)[0]`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_desktop_file(filepath: &str, content: &str) -> Option<LinuxInstalledApp> {
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    for line in content.lines() {
        if line == "NoDisplay=true" {
            return None;
        }
        if let Some(v) = line.strip_prefix("Name=") {
            if name.is_none() {
                name = Some(v.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("Exec=") {
            if exec.is_none() {
                exec = Some(v.to_owned());
            }
        }
    }
    let name = name?;
    if name.is_empty() {
        return None;
    }
    let path = exec
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    let id = filepath
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim_end_matches(".desktop")
        .to_owned();
    Some(LinuxInstalledApp {
        id,
        display_name: name,
        path,
    })
}

// ---------------------------------------------------------------------------
// darwin.ts pure helpers
// ---------------------------------------------------------------------------

/// `platforms/darwin.ts` `apps.listRunning()` mapping — the Swift API has no
/// PID, so the platform shim reports 0.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn darwin_running_handle(
    bundle_id: Option<&str>,
    display_name: Option<&str>,
) -> (String, i64, String) {
    (
        bundle_id.unwrap_or("").to_owned(),
        0,
        display_name.unwrap_or("").to_owned(),
    )
}

/// `platforms/darwin.ts` `findWindowByTitle` — first running window whose
/// title *contains* the needle (the Swift API has no direct search).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_window_by_title<'a>(
    windows: &'a [(String, i64, String)],
    title: &str,
) -> Option<&'a (String, i64, String)> {
    windows.iter().find(|w| w.2.contains(title))
}

// ---------------------------------------------------------------------------
// platforms/win32.ts — the concrete Windows backend
// ---------------------------------------------------------------------------
//
// This is the arm `platforms/index.ts:19-37` `loadPlatform()` selects on
// `process.platform === 'win32'` — i.e. the arm a Windows build takes. Legacy
// `platforms/win32.ts` is the one backend that talks to the OS through
// PowerShell `-NoProfile -NonInteractive -Command <script>`; the scripts are
// handed to a [`Shell`](super::seams::Shell) so nothing here spawns a process
// and no test touches a desktop. The builders below are the missing concrete
// pieces of `platforms/win32.ts`; the pure helpers they lean on
// (`win32_vk`, `parse_window_enum`, `parse_capture_output`, `detect_app_type`)
// are the ones the earlier rounds already landed.
//
// NOT wired through `loadPlatform` here: the crate is Windows-only, so the
// dispatch collapses to a single arm, and the shared `Shell` the executor owns
// is injected by the caller rather than constructed inside the backend (legacy
// reaches a module-global `ps()`; Rust must not). The map below is exposed as
// `windows_platform`, and `platforms::load_platform` returns it.

use crate::computer_use::platforms::{
    AppsPlatform, DisplayPlatform, FrontmostApp, InputPlatform, Platform, PlatformDisplayInfo,
    ScreenshotPlatform, WINDOW_BOUND_UNSUPPORTED, WindowHandle,
};
use crate::computer_use::seams::{
    InstalledApp as SeamInstalledApp, KeyAction, MouseButton, ScrollDirection, Shell,
};
use std::sync::Arc;

/// Run a blocking PowerShell command through the [`Shell`] seam.
fn exec_powershell(shell: &dyn Shell, script: &str) -> crate::computer_use::seams::ExecOutput {
    let args = vec![
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-Command".to_owned(),
        script.to_owned(),
    ];
    shell.run("powershell", &args, None)
}

/// The Rust equivalent of `platforms/win32.ts`'s `ps()` (`Bun.spawnSync`).
/// Trims trailing whitespace the way `stdout.decode(...).trim()` does and, like
/// `ps()`, does not inspect the exit code.
fn ps(shell: &dyn Shell, script: &str) -> String {
    exec_powershell(shell, script).stdout.trim().to_owned()
}

/// `windowMessage.ts:runPs` — the same command, but a non-zero exit is `None`
/// (`runPs` returns `null`; `findEditChild` then reports no child and
/// `sendText` reports `false`).
fn run_ps_checked(shell: &dyn Shell, script: &str) -> Option<String> {
    let output = exec_powershell(shell, script);
    if output.code != 0 {
        return None;
    }
    Some(output.stdout.trim().to_owned())
}

/// `windowMessage.ts:sendText` — find the edit-capable child, then send one
/// WM_CHAR per character to *that* handle. `false` when the enumeration fails,
/// no known edit class matched, or the WM_CHAR script exits non-zero; the
/// source returns the same flag and `input.typeText` ignores it.
pub fn send_text_to_window(shell: &dyn Shell, hwnd: i64, text: &str) -> bool {
    let Some(raw) = run_ps_checked(shell, &find_children_script(hwnd)) else {
        return false;
    };
    let Some(edit_hwnd) = find_edit_child(&raw) else {
        return false;
    };
    run_ps_checked(shell, &send_text_script(edit_hwnd, text)).is_some()
}

/// `platforms/win32.ts:WIN32_TYPES` — the `CuWin32` C# block prepended to every
/// cursor/send-input script. Reproduced verbatim (it is a byte string handed to
/// PowerShell, not logic).
pub const WIN32_TYPES: &str = r#"
Add-Type -Language CSharp @'
using System;
using System.Runtime.InteropServices;
using System.Text;
using System.Diagnostics;

public class CuWin32 {
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
    [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }

    [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT {
        public int dx; public int dy; public int mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Explicit)] public struct INPUT {
        [FieldOffset(0)] public uint type;
        [FieldOffset(4)] public MOUSEINPUT mi;
    }
    [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT {
        public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Explicit)] public struct KINPUT {
        [FieldOffset(0)] public uint type;
        [FieldOffset(4)] public KEYBDINPUT ki;
    }
    [DllImport("user32.dll", SetLastError=true)] public static extern uint SendInput(uint n, INPUT[] i, int cb);
    [DllImport("user32.dll", SetLastError=true)] public static extern uint SendInput(uint n, KINPUT[] i, int cb);

    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
    [DllImport("user32.dll")] public static extern short VkKeyScan(char ch);

    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder sb, int max);

    public const uint INPUT_MOUSE = 0, INPUT_KEYBOARD = 1;
    public const uint MOUSEEVENTF_LEFTDOWN = 0x0002, MOUSEEVENTF_LEFTUP = 0x0004;
    public const uint MOUSEEVENTF_RIGHTDOWN = 0x0008, MOUSEEVENTF_RIGHTUP = 0x0010;
    public const uint MOUSEEVENTF_MIDDLEDOWN = 0x0020, MOUSEEVENTF_MIDDLEUP = 0x0040;
    public const uint MOUSEEVENTF_WHEEL = 0x0800, MOUSEEVENTF_HWHEEL = 0x1000;
    public const uint KEYEVENTF_KEYUP = 0x0002;
}
'@
"#;

/// `windowEnum.ts:ENUM_WINDOWS_PS` — the EnumWindows enumeration, printing
/// `hwnd|pid|title` per visible titled window. Only the script body is ported
/// here (the earlier rounds ported the *parser*); the output is fed to
/// [`parse_window_enum`].
pub const ENUM_WINDOWS_PS: &str = r#"
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public class WinEnum {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern int GetWindowTextLength(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
    public static List<string> results = new List<string>();
    public static void Run() {
        results.Clear();
        EnumWindows(delegate(IntPtr hWnd, IntPtr lParam) {
            if (!IsWindowVisible(hWnd)) return true;
            int len = GetWindowTextLength(hWnd);
            if (len == 0) return true;
            StringBuilder sb = new StringBuilder(len + 1);
            GetWindowText(hWnd, sb, sb.Capacity);
            string title = sb.ToString();
            if (string.IsNullOrWhiteSpace(title)) return true;
            uint pid = 0;
            GetWindowThreadProcessId(hWnd, out pid);
            results.Add(hWnd.ToInt64() + "|" + pid + "|" + title);
            return true;
        }, IntPtr.Zero);
    }
}
'@
[WinEnum]::Run()
[WinEnum]::results | ForEach-Object { $_ }
"#;

/// `platforms/win32.ts:listAll`'s PowerShell — `Screen.AllScreens` as
/// `w,h,idx,primary` joined by `|`.
pub const LIST_DISPLAYS_PS: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$result = @()
$idx = 0
foreach ($s in [System.Windows.Forms.Screen]::AllScreens) {
  $result += "$($s.Bounds.Width),$($s.Bounds.Height),$idx,$($s.Primary)"
  $idx++
}
$result -join "|"
"#;

/// `platforms/win32.ts:listInstalled`'s PowerShell — registry uninstall keys
/// plus Store/MSIX packages as `name|path|id` joined by newlines.
pub const LIST_INSTALLED_PS: &str = r#"
$apps = @()
$paths = @(
  'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
  'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
  'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
)
foreach ($p in $paths) {
  Get-ItemProperty $p -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName } | ForEach-Object {
    $apps += "$($_.DisplayName)|$($_.InstallLocation)|$($_.PSChildName)"
  }
}
Get-AppxPackage -ErrorAction SilentlyContinue | Where-Object { $_.IsFramework -eq $false -and $_.SignatureKind -eq 'Store' } | ForEach-Object {
  $cleanName = $_.Name -replace '^Microsoft\.Windows', '' -replace '^Microsoft\.', ''
  $apps += "$cleanName|$($_.InstallLocation)|$($_.PackageFamilyName)"
}
$apps | Select-Object -Unique | Select-Object -First 300
"#;

/// `platforms/win32.ts:captureScreen`'s CopyFromScreen PowerShell (JPEG to a
/// temp file, then `<w>,<h>` on stdout). `display_id` of `-1` or `None` selects
/// the primary screen, exactly as the source's `${displayId ?? -1}` test does.
pub fn capture_screen_ps(display_id: Option<i64>, tmp_file: &str) -> String {
    let id = display_id.unwrap_or(-1);
    let tmp_file = ps_escape(tmp_file);
    format!(
        r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$screen = if ({id} -ge 0) {{ [System.Windows.Forms.Screen]::AllScreens[{id}] }} else {{ [System.Windows.Forms.Screen]::PrimaryScreen }}
$bounds = $screen.Bounds
$bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
$g.Dispose()
$bmp.Save('{tmp_file}', [System.Drawing.Imaging.ImageFormat]::Jpeg)
$bmp.Dispose()
"$($bounds.Width),$($bounds.Height)"
"#
    )
}

/// `platforms/win32.ts:captureRegion`'s CopyFromScreen PowerShell.
pub fn capture_region_ps(x: f64, y: f64, w: f64, h: f64, tmp_file: &str) -> String {
    let tmp_file = ps_escape(tmp_file);
    format!(
        r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$bmp = New-Object System.Drawing.Bitmap({w}, {h})
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen({x}, {y}, 0, 0, (New-Object System.Drawing.Size({w}, {h})))
$g.Dispose()
$bmp.Save('{tmp_file}', [System.Drawing.Imaging.ImageFormat]::Jpeg)
$bmp.Dispose()
"{w},{h}"
"#
    )
}

/// `platforms/win32.ts:getFrontmostApp`'s PowerShell — `exePath|processName`.
pub const FRONTMOST_APP_PS: &str = r#"
$hwnd = [CuWin32]::GetForegroundWindow()
$procId = [uint32]0
[CuWin32]::GetWindowThreadProcessId($hwnd, [ref]$procId) | Out-Null
$proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
"$($proc.MainModule.FileName)|$($proc.ProcessName)"
"#;

/// `platforms/win32.ts:listAll`'s parse of one screen entry `w,h,id` (the
/// `primary` field is dropped, exactly as the source destructures three fields).
pub fn parse_display_entry(entry: &str) -> Option<PlatformDisplayInfo> {
    let mut parts = entry.split(',');
    let w: f64 = parts.next()?.trim().parse().ok()?;
    let h: f64 = parts.next()?.trim().parse().ok()?;
    let id: i64 = parts.next()?.trim().parse().ok()?;
    Some(PlatformDisplayInfo {
        width: w,
        height: h,
        scale_factor: Some(1.0),
        display_id: Some(id),
    })
}

/// `platforms/win32.ts:listAll` — the whole line `w,h,id,primary|...`, with the
/// `[{1920,1080,1,0}]` fallback on an empty result. Malformed entries are
/// dropped (`filter(Boolean)` on the split).
pub fn parse_list_displays(raw: &str) -> Vec<PlatformDisplayInfo> {
    let parsed: Vec<PlatformDisplayInfo> = raw
        .split('|')
        .filter(|e| !e.is_empty())
        .filter_map(parse_display_entry)
        .collect();
    if parsed.is_empty() {
        vec![PlatformDisplayInfo {
            width: 1920.0,
            height: 1080.0,
            scale_factor: Some(1.0),
            display_id: Some(0),
        }]
    } else {
        parsed
    }
}

/// `platforms/win32.ts:listInstalled`'s parse of a `name|path|id` line.
pub fn parse_installed_line(line: &str) -> SeamInstalledApp {
    let mut parts = line.trim().splitn(3, '|');
    let name = parts.next().unwrap_or("").trim();
    let path = parts.next().unwrap_or("").trim();
    let id = parts.next().unwrap_or("").trim();
    SeamInstalledApp {
        bundle_id: if id.is_empty() { name } else { id }.to_owned(),
        display_name: name.to_owned(),
        path: path.to_owned(),
    }
}

/// The Windows back-end object, holding the injected [`Shell`]. One per
/// process; legacy reaches `ps()` directly, so there is no state to carry here
/// beyond the seam.
///
/// `office` is the one piece of *added* state: `apps.open` must open a workbook or
/// a document through COM, and legacy reaches `require('./comExcel.js')` from
/// module scope. The port takes the same [`Win32Office`] the executor installs on
/// its env (`executor.rs:1034`) so both halves run their COM scripts through one
/// [`Shell`] — see [`Win32Backend::new`] and [`Win32Backend::without_office`].
pub struct Win32Backend {
    shell: Arc<dyn Shell>,
    office: Option<Arc<Win32Office>>,
}

impl Win32Backend {
    /// The production constructor: builds the COM surface over the same [`Shell`]
    /// the rest of the back-end uses (`executor.rs:1034` does the identical thing
    /// for the executor's env). `apps.open` therefore has a controller for
    /// `.xlsx`/`.docx` without a second seam being threaded in.
    pub fn new(shell: Arc<dyn Shell>) -> Self {
        let office = Some(Arc::new(Win32Office::new(Arc::clone(&shell))));
        Self { shell, office }
    }

    /// The same back-end with **no** COM surface — the fail-closed shape a
    /// back-end would have on a machine where Office is not installed. `apps.open`
    /// reports [`OFFICE_UNAVAILABLE`] for Excel/Word instead of binding a file
    /// nothing can read.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn without_office(shell: Arc<dyn Shell>) -> Self {
        Self {
            shell,
            office: None,
        }
    }

    /// `platforms/win32.ts:listWindows()` — the EnumWindows script run through
    /// the seam, then [`parse_window_enum`].
    pub fn list_windows(&self) -> Vec<WindowInfo> {
        let raw = ps(&*self.shell, ENUM_WINDOWS_PS);
        parse_window_enum(&raw)
    }

    /// `platforms/win32.ts:display.listAll()` — the script + `parse_list_displays`.
    pub fn list_displays(&self) -> Vec<PlatformDisplayInfo> {
        let raw = ps(&*self.shell, LIST_DISPLAYS_PS);
        parse_list_displays(&raw)
    }

    /// `platforms/win32.ts:apps.listInstalled()` — the registry/Appx script +
    /// per-line parse.
    pub fn list_installed(&self) -> Result<Vec<SeamInstalledApp>, String> {
        let raw = ps(&*self.shell, LIST_INSTALLED_PS);
        Ok(raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(parse_installed_line)
            .collect())
    }

    /// `platforms/win32.ts:apps.getFrontmostApp()` — `exePath|processName`,
    /// `None` when the output has no pipe.
    pub fn get_frontmost_app(&self) -> Option<FrontmostApp> {
        let raw = ps(&*self.shell, FRONTMOST_APP_PS);
        let (id, name) = raw.split_once('|')?;
        Some(FrontmostApp {
            id: id.to_owned(),
            app_name: name.to_owned(),
        })
    }
}

/// `platforms/win32.ts`'s input object. Global mode is the original
/// `SetCursorPos`/`SendInput` path. When a window is bound, `move_mouse` is a
/// no-op, `click` is a client-coordinate `SendMessage` pair, and `type_text`
/// takes the edit-child `WM_CHAR` or Word-COM `appendText` branch. Bound
/// `key`/`keys`/`scroll` dispatch remains unported.
pub struct Win32Input {
    shell: Arc<dyn Shell>,
    bound_target: fn() -> Option<BoundTarget>,
}

impl Win32Input {
    pub fn new(shell: Arc<dyn Shell>) -> Self {
        Self {
            shell,
            bound_target: get_bound_target,
        }
    }

    /// `platforms/win32.ts:scroll` global branch — the SendInput wheel script.
    fn scroll_script(&self, amount: f64, direction: ScrollDirection) -> String {
        let flag = match direction {
            ScrollDirection::Vertical => "MOUSEEVENTF_WHEEL",
            ScrollDirection::Horizontal => "MOUSEEVENTF_HWHEEL",
        };
        format!(
            "{WIN32_TYPES}; $i = New-Object CuWin32+INPUT; $i.type=[CuWin32]::INPUT_MOUSE; $i.mi.dwFlags=[CuWin32]::{}; $i.mi.mouseData={}; [CuWin32]::SendInput(1, @($i), [Runtime.InteropServices.Marshal]::SizeOf($i)) | Out-Null",
            flag,
            amount * 120.0
        )
    }

    /// The bound-HWND half of `input.keys` — `windowMessage.sendKeys`, whose
    /// `false` return is ignored by the caller like `typeText`'s.
    fn keys_to_bound_window(&self, hwnd: i64, parts: &[String]) {
        if let Some(script) = send_keys_script(hwnd, parts) {
            let _ = ps(&*self.shell, &script);
        }
    }
}

/// `platforms/win32.ts:scroll` bound-HWND branch: `WM_VSCROLL` (0x0115) or
/// `WM_HSCROLL` (0x0114), `SB_LINEUP` for a positive amount and
/// `SB_LINEDOWN` otherwise, repeated `|round(amount)|` times.
pub fn bound_scroll_script(hwnd: i64, amount: f64, direction: ScrollDirection) -> String {
    let msg = match direction {
        ScrollDirection::Vertical => "0x0115",
        ScrollDirection::Horizontal => "0x0114",
    };
    let wparam = if amount > 0.0 { "0" } else { "1" };
    let mut script = String::from(
        "\nAdd-Type @'\nusing System;\nusing System.Runtime.InteropServices;\npublic class WScroll {\n    [DllImport(\"user32.dll\")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);\n}\n'@\n",
    );
    for _ in 0..amount.round().abs() as i64 {
        script.push_str(&format!(
            "[WScroll]::SendMessage([IntPtr]{hwnd}, {msg}, [IntPtr]{wparam}, [IntPtr]::Zero) | Out-Null; "
        ));
    }
    script
}

impl InputPlatform for Win32Input {
    /// `platforms/win32.ts:moveMouse` — bound-window mode is a no-op: mouse
    /// coordinates are meaningless for `SendMessage` input.
    fn move_mouse(&self, x: f64, y: f64) -> Result<(), String> {
        if matches!((self.bound_target)(), Some(BoundTarget::Window { .. })) {
            return Ok(());
        }
        let _ = ps(
            &*self.shell,
            &format!(
                "{WIN32_TYPES}; [CuWin32]::SetCursorPos({}, {}) | Out-Null",
                x.round(),
                y.round()
            ),
        );
        Ok(())
    }

    /// `platforms/win32.ts:click` — bound mode sends the button pair at the
    /// client coordinates; global mode moves then `SendInput` down+up.
    fn click(&self, x: f64, y: f64, button: MouseButton) -> Result<(), String> {
        if let Some(BoundTarget::Window { hwnd }) = (self.bound_target)() {
            // `windowMessage.ts:sendClick` — `button === 'left' ? left : right`,
            // so the middle button takes the right-button message pair.
            let right = !matches!(button, MouseButton::Left);
            let _ = ps(
                &*self.shell,
                &send_click_script(hwnd, x.round() as i64, y.round() as i64, right),
            );
            return Ok(());
        }
        let (down, up) = match button {
            MouseButton::Left => ("MOUSEEVENTF_LEFTDOWN", "MOUSEEVENTF_LEFTUP"),
            MouseButton::Right => ("MOUSEEVENTF_RIGHTDOWN", "MOUSEEVENTF_RIGHTUP"),
            MouseButton::Middle => ("MOUSEEVENTF_MIDDLEDOWN", "MOUSEEVENTF_MIDDLEUP"),
        };
        // `getInput()` calls `platform.click(0, 0, button)` after moving the
        // real cursor; `(0, 0)` is a sentinel there, not a target. Reissuing
        // SetCursorPos(0, 0) would undo every move before the click.
        let position = if x == 0.0 && y == 0.0 {
            String::new()
        } else {
            format!(
                "[CuWin32]::SetCursorPos({}, {}) | Out-Null; ",
                x.round(),
                y.round()
            )
        };
        let _ = ps(
            &*self.shell,
            &format!(
                "{WIN32_TYPES}; {position}$i = New-Object CuWin32+INPUT; $i.type=[CuWin32]::INPUT_MOUSE; $i.mi.dwFlags=[CuWin32]::{}; [CuWin32]::SendInput(1, @($i), [Runtime.InteropServices.Marshal]::SizeOf($i)) | Out-Null; $i.mi.dwFlags=[CuWin32]::{}; [CuWin32]::SendInput(1, @($i), [Runtime.InteropServices.Marshal]::SizeOf($i)) | Out-Null",
                down, up
            ),
        );
        Ok(())
    }

    /// `platforms/win32.ts:typeText` — Word-bound file goes to COM
    /// `appendText`; a bound HWND goes to `sendText` (find edit child, then
    /// WM_CHAR). Anything else keeps the global-mode error.
    fn type_text(&self, text: &str) -> Result<(), String> {
        match (self.bound_target)() {
            Some(BoundTarget::File {
                app_type: AppType::Word,
                file_path,
            }) if !file_path.is_empty() => {
                let raw = ps(&*self.shell, &append_text_script(&file_path, text));
                // `input.typeText` ignores `appendText`'s boolean.
                let _ = parse_word_ok(&raw);
                Ok(())
            }
            Some(BoundTarget::Window { hwnd }) => {
                // `input.typeText` also ignores `sendText`'s boolean: a window
                // with no known edit child is a silent no-op.
                let _ = send_text_to_window(&*self.shell, hwnd, text);
                Ok(())
            }
            _ => Err("typeText requires a bound window or file. Call open() first.".to_owned()),
        }
    }

    /// `platforms/win32.ts:key` — requires a bound HWND in global mode;
    /// `VK_MAP[lower] ?? (length === 1 ? charCodeAt(0) : 0)`, and a zero code
    /// is dropped without an error.
    fn key(&self, name: &str, action: KeyAction) -> Result<(), String> {
        if let Some(BoundTarget::Window { hwnd }) = (self.bound_target)() {
            let vk = win32_vk_or_char(name);
            if vk != 0 {
                let _ = ps(
                    &*self.shell,
                    &send_key_script(hwnd, vk, matches!(action, KeyAction::Press)),
                );
            }
            return Ok(());
        }
        Err("key requires a bound window HWND. Call open() first.".to_owned())
    }

    /// `platforms/win32.ts:keys` — requires a bound HWND in global mode.
    fn keys(&self, parts: &[String]) -> Result<(), String> {
        if let Some(BoundTarget::Window { hwnd }) = (self.bound_target)() {
            self.keys_to_bound_window(hwnd, parts);
            return Ok(());
        }
        Err("keys requires a bound window HWND. Call open() first.".to_owned())
    }

    /// `platforms/win32.ts:scroll` — bound HWND scrolls by messages; anything
    /// else keeps the global SendInput wheel branch.
    fn scroll(&self, amount: f64, direction: ScrollDirection) -> Result<(), String> {
        if let Some(BoundTarget::Window { hwnd }) = (self.bound_target)() {
            let _ = ps(&*self.shell, &bound_scroll_script(hwnd, amount, direction));
            return Ok(());
        }
        let _ = ps(&*self.shell, &self.scroll_script(amount, direction));
        Ok(())
    }

    /// `platforms/win32.ts:mouseLocation` — `GetCursorPos` -> `"x,y"`.
    fn mouse_location(&self) -> Result<(f64, f64), String> {
        let out = ps(
            &*self.shell,
            &format!(
                "{WIN32_TYPES}; $p = New-Object CuWin32+POINT; [CuWin32]::GetCursorPos([ref]$p) | Out-Null; \"$($p.X),$($p.Y)\""
            ),
        );
        let (x, y) = out.split_once(',').ok_or_else(|| out.clone())?;
        Ok((
            x.trim().parse().unwrap_or(0.0),
            y.trim().parse().unwrap_or(0.0),
        ))
    }

    /// `platforms/win32.ts:sendChar` — `windowMessage.sendChar` (bound HWND).
    fn send_char(&self, hwnd: &str, ch: &str) -> Result<(), String> {
        let h: i64 = hwnd.parse().map_err(|_| hwnd.to_owned())?;
        let c = ch.chars().next().unwrap_or('\0');
        let _ = ps(&*self.shell, &send_char_script(h, c));
        Ok(())
    }

    /// `platforms/win32.ts:sendKey` — `windowMessage.sendKey`.
    fn send_key(&self, hwnd: &str, vk: i64, down: bool) -> Result<(), String> {
        let h: i64 = hwnd.parse().map_err(|_| hwnd.to_owned())?;
        let _ = ps(&*self.shell, &send_key_script(h, vk, down));
        Ok(())
    }

    /// `platforms/win32.ts:sendClick` — `windowMessage.sendClick` picks the
    /// right pair for everything that is not the left button
    /// (`button === 'left' ? ... : ...`), so middle is sent as right.
    fn send_click(&self, hwnd: &str, x: f64, y: f64, button: MouseButton) -> Result<(), String> {
        let h: i64 = hwnd.parse().map_err(|_| hwnd.to_owned())?;
        let right = !matches!(button, MouseButton::Left);
        let _ = ps(
            &*self.shell,
            &send_click_script(h, x.round() as i64, y.round() as i64, right),
        );
        Ok(())
    }

    /// `platforms/win32.ts:sendText` — `windowMessage.sendText`, including the
    /// edit-child lookup: the WM_CHARs go to the child, not the parent HWND.
    fn send_text(&self, hwnd: &str, text: &str) -> Result<(), String> {
        let h: i64 = hwnd.parse().map_err(|_| hwnd.to_owned())?;
        let _ = send_text_to_window(&*self.shell, h, text);
        Ok(())
    }
}

/// Scratch path for one capture. `now_ms()` alone collides when two captures
/// start inside the same millisecond, so one read could consume — or be
/// consumed by — the other's JPEG. The name also carries this process's pid
/// and a process-wide atomic sequence, which makes it unique within the
/// process without leaving `temp_dir()` or the `.jpg` extension behind.
fn capture_tmp_file(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}/{prefix}_{}_{}_{}.jpg",
        std::env::temp_dir().display(),
        std::process::id(),
        crate::computer_use::now_ms(),
        sequence
    )
}

/// `platforms/win32.ts` screenshot tail: read the JPEG the PowerShell wrote
/// back as base64, then unlink it. Legacy's `try/catch` returns `None` on a
/// read failure so the caller can supply its own fallback size; the scratch
/// file is removed on the success and the failure arm alike.
fn read_capture_file(tmp: &str) -> Option<String> {
    use base64::Engine as _;
    let read = std::fs::read(tmp);
    let _ = std::fs::remove_file(tmp);
    let bytes = read.ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

impl ScreenshotPlatform for Win32Backend {
    /// `platforms/win32.ts:captureScreen`. The bound-HWND PrintWindow branch is
    /// the executor's; this is the full-screen CopyFromScreen branch.
    fn capture_screen(
        &self,
        display_id: Option<i64>,
    ) -> Result<crate::computer_use::seams::ScreenshotResult, String> {
        if display_id.is_some_and(|id| id < -1) {
            return Err(format!(
                "display id {} is invalid: expected -1 or a non-negative index",
                display_id.unwrap_or_default()
            ));
        }
        let tmp = capture_tmp_file("cu_screen");
        let raw = ps(&*self.shell, &capture_screen_ps(display_id, &tmp));
        let (w, h) = raw.split_once(',').unwrap_or(("0", "0"));
        let width = w.trim().parse().unwrap_or(0.0);
        let height = h.trim().parse().unwrap_or(0.0);
        match read_capture_file(&tmp) {
            Some(base64) => Ok(crate::computer_use::seams::ScreenshotResult {
                base64,
                width,
                height,
                ..Default::default()
            }),
            // `catch { return { base64: '', width: 0, height: 0 } }`
            None => Ok(crate::computer_use::seams::ScreenshotResult {
                base64: String::new(),
                width: 0.0,
                height: 0.0,
                ..Default::default()
            }),
        }
    }

    fn capture_region(
        &self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> Result<crate::computer_use::seams::ScreenshotResult, String> {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            return Err(
                "capture region must have finite coordinates and positive width/height".to_owned(),
            );
        }
        let tmp = capture_tmp_file("cu_region");
        let _ = ps(&*self.shell, &capture_region_ps(x, y, w, h, &tmp));
        match read_capture_file(&tmp) {
            Some(base64) => Ok(crate::computer_use::seams::ScreenshotResult {
                base64,
                width: w,
                height: h,
                ..Default::default()
            }),
            None => Ok(crate::computer_use::seams::ScreenshotResult {
                base64: String::new(),
                width: w,
                height: h,
                ..Default::default()
            }),
        }
    }
}

impl DisplayPlatform for Win32Backend {
    /// `platforms/win32.ts:display.listAll`.
    fn list_all(&self) -> Vec<PlatformDisplayInfo> {
        self.list_displays()
    }

    /// `platforms/win32.ts:display.getSize`.
    fn get_size(&self, display_id: Option<i64>) -> PlatformDisplayInfo {
        let all = self.list_displays();
        if let Some(id) = display_id {
            if let Some(found) = all.iter().find(|d| d.display_id == Some(id)) {
                return *found;
            }
        }
        all.first().copied().unwrap_or(PlatformDisplayInfo {
            width: 1920.0,
            height: 1080.0,
            scale_factor: Some(1.0),
            display_id: Some(0),
        })
    }
}

impl AppsPlatform for Win32Backend {
    /// `platforms/win32.ts:apps.listRunning`.
    fn list_running(&self) -> Vec<WindowHandle> {
        self.list_windows()
            .into_iter()
            .map(|w| WindowHandle {
                id: w.hwnd.to_string(),
                pid: w.pid,
                title: w.title,
                exe_path: None,
            })
            .collect()
    }

    /// `platforms/win32.ts:apps.listInstalled`.
    fn list_installed(&self) -> Result<Vec<SeamInstalledApp>, String> {
        Win32Backend::list_installed(self)
    }

    /// `platforms/win32.ts:apps.open` — the two controllers legacy dispatches to
    /// on `detectAppType(name)`:
    ///
    /// - **Excel/Word** → `openWithController` (`win32/appDispatcher.ts:60-104`),
    ///   i.e. the COM scripts, then `bindFile(result.filePath, result.type)`. No
    ///   process and no HWND: `readCell`/`readWordText` address the file.
    /// - **everything else** → the launch script ([`open_app_script`]) and then
    ///   `bindWindow(hwnd, pid)` on the handle it printed, so the window is moved
    ///   offscreen by the script before any input is sent to it.
    ///
    /// Where legacy returns `void` and swallows every failure, this reports it:
    /// an `Ok(())` that left the session unbound would be a fake open, and every
    /// follow-up call would fail with "Call open() first." instead of naming the
    /// real reason. The trait's `Result` is the only place that reason can live.
    ///
    /// The one arm with no controller is a blank target: legacy's
    /// `Start-Process ''` prints `LAUNCH_FAILED` and `open` returns without
    /// binding, so there is nothing to succeed at. That keeps the pre-existing
    /// [`WINDOW_BOUND_UNSUPPORTED`] text as the genuine fallback — an unknown or
    /// unserviceable target is an error, never a silent `Ok`.
    fn open(&self, name: &str) -> Result<(), String> {
        let office = self.office.as_deref();
        match detect_app_type(name) {
            _app_type @ (AppType::Excel | AppType::Word) => {
                let outcome = open_with_controller(office, name)?;
                // `if (result.filePath) bindFile(result.filePath, result.type)`.
                if let Some(file_path) = outcome.file_path {
                    bind_file(&file_path, outcome.app_type);
                }
                Ok(())
            }
            _ if name.trim().is_empty() => Err(WINDOW_BOUND_UNSUPPORTED.to_owned()),
            _ => {
                let raw = ps(&*self.shell, &open_app_script(name));
                let (hwnd, _pid) = parse_open_output(&raw)?;
                // `bindWindow(hwnd, pid)` — the pid is only carried by legacy's
                // module global, which nothing reads.
                bind_window(&*self.shell, hwnd);
                Ok(())
            }
        }
    }

    /// `platforms/win32.ts:apps.getFrontmostApp`.
    fn get_frontmost_app(&self) -> Option<FrontmostApp> {
        Win32Backend::get_frontmost_app(self)
    }

    /// `platforms/win32.ts:apps.findWindowByTitle` — first window whose title
    /// *contains* the needle.
    fn find_window_by_title(&self, title: &str) -> Option<WindowHandle> {
        self.list_windows()
            .into_iter()
            .find(|w| w.title.contains(title))
            .map(|w| WindowHandle {
                id: w.hwnd.to_string(),
                pid: w.pid,
                title: w.title,
                exe_path: None,
            })
    }
}

/// `platforms/win32.ts:138-141` — what the session is bound to. Legacy keeps
/// `boundHwnd`/`boundAppType`/`boundFilePath` as separate globals with exactly
/// one of the two modes live; this is their composed read view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundTarget {
    /// `bindWindow(hwnd, pid?)` — SendMessage input to the window.
    Window { hwnd: i64 },
    /// `bindFile(filePath, appType)` — COM input to a file (Word).
    File {
        app_type: AppType,
        file_path: String,
    },
}

/// `platforms/win32.ts:getBoundHwnd` — the session-level HWND binding. Legacy
/// keeps it in module globals; the port keeps it in one process-wide `AtomicI64`
/// so the executor's `bound_hwnd` fn pointer can read it without a struct.
static BOUND_HWND: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// `platforms/win32.ts:141-142` — `boundFilePath` + `boundAppType` for the COM
/// mode. `bindWindow` clears them; `bindFile` zeroes the HWND.
static BOUND_FILE: std::sync::Mutex<Option<(AppType, String)>> = std::sync::Mutex::new(None);

/// Reader matching `platforms/win32.ts:144`'s `getBoundHwnd()` — `None` until
/// [`bind_window`] runs, and also `None` in COM-file mode.
pub fn get_bound_hwnd() -> Option<i64> {
    let h = BOUND_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if h == 0 { None } else { Some(h) }
}

fn get_bound_file() -> Option<(AppType, String)> {
    BOUND_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The target the input dispatch reads. `boundHwnd` wins only because the two
/// globals are mutually exclusive in legacy: `bindWindow` nulls the file and
/// `bindFile` nulls the HWND.
pub fn get_bound_target() -> Option<BoundTarget> {
    if let Some((app_type, file_path)) = get_bound_file() {
        return Some(BoundTarget::File {
            app_type,
            file_path,
        });
    }
    get_bound_hwnd().map(|hwnd| BoundTarget::Window { hwnd })
}

/// `platforms/win32.ts:bindWindow` — bind the session HWND and paint the green
/// border. Unbinds the previous window first, exactly as the source does, and
/// clears any COM file binding.
pub fn bind_window(shell: &dyn Shell, hwnd: i64) {
    if let Some(prev) = get_bound_hwnd() {
        let _ = ps(shell, &unmark_bound_script(prev));
    }
    *BOUND_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    BOUND_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
    let _ = ps(shell, &mark_bound_script(hwnd));
}

/// `platforms/win32.ts:bindFile` — bind a COM-controlled file: no HWND, no
/// border, and `boundAppType` decides whether `typeText` can drive it.
pub fn bind_file(file_path: &str, app_type: AppType) {
    BOUND_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
    *BOUND_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((app_type, file_path.to_owned()));
}

/// `platforms/win32.ts:unbindWindow`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unbind_window(shell: &dyn Shell) {
    if let Some(prev) = get_bound_hwnd() {
        let _ = ps(shell, &unmark_bound_script(prev));
    }
    BOUND_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
    *BOUND_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

// ---------------------------------------------------------------------------
// apps.open — `platforms/win32.ts:473-595`
// ---------------------------------------------------------------------------
//
// Legacy splits `open(name)` in two:
//
// - `detectAppType(name)` says excel/word → `openWithController(name)` (COM), then
//   `bindFile(result.filePath, result.type)`. No process, no window, no HWND.
// - everything else → one PowerShell script that launches the app by a five-step
//   priority list, finds the new window with `EnumWindows`, moves it offscreen and
//   prints `hwnd|pid`, which the caller turns into `bindWindow(hwnd, pid)`.
//
// `openWithController` is `win32/appDispatcher.ts:60-104`; its excel/word arms are
// ported below as [`OpenOutcome`] so the two `try/catch`-swallowing arms keep their
// source shape, and the temp-file arm keeps `cu_new_<ms>.xlsx`/`.docx`.

/// `appDispatcher.ts:OpenResult` — what `openWithController` reports back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenOutcome {
    pub app_type: AppType,
    /// `hwnd` for text/browser/generic, `file_path` for the COM arms. This port
    /// only builds the COM half here; the launch half is [`open_app_script`] and
    /// returns its handle through [`parse_open_output`].
    pub file_path: Option<String>,
}

/// `appDispatcher.ts:openWithController` — the excel/word COM arms.
///
/// * An existing workbook/document (`\.(xlsx|xls|csv|xlsm|xlsb)$` /
///   `\.(docx|doc|rtf)$`) is opened through COM and reported as itself **even when
///   the COM call fails**: the source's `try { openExcel(...) } catch { }` is
///   deliberate — the path is bound so the *next* `readCell`/`readWordText`
///   reports the real error.
/// * A bare app name (`excel`, `word`) creates a new file at
///   `${TEMP}\cu_new_${Date.now()}.xlsx`.
///
/// The one arm the source has no analogue for is "there is no COM surface at
/// all": that returns `Err` rather than binding a file nothing can read, because
/// an `Ok(())` there would be a fake open (see [`AppsPlatform::open`]).
///
/// The COM scripts themselves run through the [`Shell`] the [`Win32Office`] handle
/// already holds, so this takes the handle rather than a second seam.
pub fn open_with_controller(
    office: Option<&Win32Office>,
    name_or_path: &str,
) -> Result<OpenOutcome, String> {
    let app_type = detect_app_type(name_or_path);
    match app_type {
        AppType::Excel => {
            let office = office.ok_or_else(|| OFFICE_UNAVAILABLE.to_owned())?;
            if is_existing_excel_path(&name_or_path.to_ascii_lowercase()) {
                // `try { openExcel(path) } catch { }` — the outcome is the path
                // either way; the script is still issued (the test pins that).
                let _ = office.open_excel(name_or_path);
                return Ok(OpenOutcome {
                    app_type: AppType::Excel,
                    file_path: Some(name_or_path.to_owned()),
                });
            }
            let tmp_path = new_scratch_document("xlsx");
            // `createExcel(tmpPath)` — `comExcel.ts` returns `ps(script) ===
            // 'true'` and `appDispatcher.ts:79` drops it. Binding a path that the
            // script did not create would make every later read fail with the
            // same script error one call later, so the false arm is the error.
            if !office.create_excel(&tmp_path)? {
                return Err("createExcel reported failure".to_owned());
            }
            Ok(OpenOutcome {
                app_type: AppType::Excel,
                file_path: Some(tmp_path),
            })
        }
        AppType::Word => {
            let office = office.ok_or_else(|| OFFICE_UNAVAILABLE.to_owned())?;
            if is_existing_word_path(&name_or_path.to_ascii_lowercase()) {
                let _ = office.open_word_checked(name_or_path);
                return Ok(OpenOutcome {
                    app_type: AppType::Word,
                    file_path: Some(name_or_path.to_owned()),
                });
            }
            let tmp_path = new_scratch_document("docx");
            // `createWord(tmpPath)` — legacy ignores the boolean; this port keeps
            // the failure as the error rather than binding a path that was never
            // created.
            if !office.create_word(&tmp_path) {
                return Err("createWord reported failure".to_owned());
            }
            Ok(OpenOutcome {
                app_type: AppType::Word,
                file_path: Some(tmp_path),
            })
        }
        other => Ok(OpenOutcome {
            app_type: other,
            file_path: None,
        }),
    }
}

/// `appDispatcher.ts:67` — `nameOrPath.match(/\.(xlsx|xls|csv|xlsm|xlsb)$/i)`.
fn is_existing_excel_path(lower: &str) -> bool {
    [".xlsx", ".xls", ".csv", ".xlsm", ".xlsb"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// `appDispatcher.ts:86` — `nameOrPath.match(/\.(docx|doc|rtf)$/i)`.
fn is_existing_word_path(lower: &str) -> bool {
    [".docx", ".doc", ".rtf"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// `appDispatcher.ts:78` / `:95` — `${process.env.TEMP || '/tmp'}\cu_new_${Date.now()}.xlsx`.
///
/// `process.env.TEMP` never carries a trailing separator, but
/// `std::env::temp_dir()` does, so the separator is trimmed before the `\` the
/// source interpolates; otherwise the script and the bound path would both carry
/// a `\\`.
fn new_scratch_document(extension: &str) -> String {
    let temp = std::env::temp_dir().display().to_string();
    let temp = temp.trim_end_matches(['\\', '/']);
    format!(
        "{temp}\\cu_new_{}.{extension}",
        crate::computer_use::now_ms()
    )
}

/// The `apps.open` failure when the back-end has no COM surface to hand the file
/// to. `create_cli_executor` always installs one; this is the fail-closed text for
/// a back-end built without it (see `Win32Backend::without_office`).
pub const OFFICE_UNAVAILABLE: &str =
    "apps.open: no Win32 Office/COM surface is installed for Excel/Word";

/// `apps.open`'s launch-failure sentinel, printed by [`open_app_script`]
/// (`platforms/win32.ts:557`).
pub const LAUNCH_FAILED: &str = "LAUNCH_FAILED";
/// `apps.open`'s "no window for the new process" sentinel
/// (`platforms/win32.ts:568`).
pub const HWND_NOT_FOUND: &str = "HWND_NOT_FOUND";

/// `platforms/win32.ts:488-584` — the exe-launch script, verbatim: the same
/// `CuWin32` preamble, the same `CuLaunch` P/Invoke block (`EnumWindows`,
/// `IsWindowVisible`, `GetWindowThreadProcessId`, `GetWindowText`, `ShowWindow`),
/// the same five launch steps (exact path → PATH → registry install location →
/// UWP → raw name), the same 50×200ms wait loop, and the same `CuPos`
/// `SetWindowPos(-32000, -32000)` offscreen move.
///
/// The only textual change is `name.replace(/'/g, "''")`, applied through
/// [`ps_escape`] at both places the source escapes it (`$target`, and the `$hint`
/// derived from it).
pub fn open_app_script(name: &str) -> String {
    let escaped = ps_escape(name);
    format!(
        r#"{WIN32_TYPES}
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public class CuLaunch {{
    public delegate bool EnumProc(IntPtr h, IntPtr lp);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lp);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder sb, int n);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    public const int SW_SHOWMINNOACTIVE = 7;
    public static long FindByPidOrTitle(uint targetPid, string titleHint) {{
        long found = 0;
        EnumWindows((h, _) => {{
            if (!IsWindowVisible(h)) return true;
            uint pid; GetWindowThreadProcessId(h, out pid);
            if (pid == targetPid) {{ found = h.ToInt64(); return false; }}
            if (!string.IsNullOrEmpty(titleHint)) {{
                var sb = new StringBuilder(256);
                GetWindowText(h, sb, 256);
                if (sb.ToString().IndexOf(titleHint, StringComparison.OrdinalIgnoreCase) >= 0) {{
                    found = h.ToInt64(); return false;
                }}
            }}
            return true;
        }}, IntPtr.Zero);
        return found;
    }}
}}
'@
# Priority: 1) exact path  2) exe in PATH  3) registry install location  4) UWP/Store app  5) raw name
$target = '{escaped}'
$proc = $null

# 1. Exact file path
if (Test-Path $target) {{
    $proc = Start-Process $target -PassThru -ErrorAction SilentlyContinue
}}

# 2. exe name in PATH (e.g. "notepad.exe", "code.exe")
if (-not $proc) {{
    $found = Get-Command $target -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($found) {{ $proc = Start-Process $found.Source -PassThru -ErrorAction SilentlyContinue }}
}}

# 3. Search registry for install location by display name
if (-not $proc) {{
    $regPaths = @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*','HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*')
    foreach ($p in $regPaths) {{
        $app = Get-ItemProperty $p -ErrorAction SilentlyContinue | Where-Object {{ $_.DisplayName -and $_.DisplayName -match [regex]::Escape($target) }} | Select-Object -First 1
        if ($app -and $app.InstallLocation) {{
            $exes = Get-ChildItem $app.InstallLocation -Filter '*.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($exes) {{ $proc = Start-Process $exes.FullName -PassThru -ErrorAction SilentlyContinue; break }}
        }}
    }}
}}

# 4. UWP/Store app
if (-not $proc) {{
    $uwp = Get-AppxPackage -ErrorAction SilentlyContinue | Where-Object {{ $_.Name -match [regex]::Escape($target) }} | Select-Object -First 1
    if ($uwp) {{ $proc = Start-Process "shell:AppsFolder\$($uwp.PackageFamilyName)!App" -PassThru -ErrorAction SilentlyContinue }}
}}

# 5. Last resort: try raw name
if (-not $proc) {{ $proc = Start-Process -FilePath $target -PassThru -ErrorAction SilentlyContinue }}

if (-not $proc) {{ Write-Host "{LAUNCH_FAILED}"; exit }}
# Wait for window HWND (UWP apps may have different PID)
# UWP apps (Win11 Notepad, Calculator, etc.) spawn from a different PID.
# Wait longer and search by title more aggressively.
$hint = '{escaped}'.Split('\')[-1].Replace('.exe','')
$hwnd = 0
for ($i = 0; $i -lt 50; $i++) {{
    Start-Sleep -Milliseconds 200
    $hwnd = [CuLaunch]::FindByPidOrTitle([uint32]$proc.Id, $hint)
    if ($hwnd -ne 0) {{ break }}
}}
if ($hwnd -eq 0) {{ Write-Host "{HWND_NOT_FOUND}|$($proc.Id)"; exit }}
# Move offscreen instead of minimizing — keeps window restored so
# PrintWindow and SendMessage work without needing restore/re-minimize.
# User cannot see the window at -32000,-32000.
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class CuPos {{
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int h2, uint f);
    public const uint SWP_NOSIZE = 0x0001;
    public const uint SWP_NOZORDER = 0x0004;
    public const uint SWP_NOACTIVATE = 0x0010;
}}
'@
[CuPos]::SetWindowPos([IntPtr]$hwnd, [IntPtr]::Zero, -32000, -32000, 0, 0, [CuPos]::SWP_NOSIZE -bor [CuPos]::SWP_NOZORDER -bor [CuPos]::SWP_NOACTIVATE) | Out-Null
Write-Host "$hwnd|$($proc.Id)"
"#
    )
}

/// `platforms/win32.ts:585-594` — read the script's `hwnd|pid` line back.
///
/// Legacy returns `void` and silently does nothing on `LAUNCH_FAILED` /
/// `HWND_NOT_FOUND` / `hwnd <= 0`, which leaves the session unbound and every
/// later `typeText` failing with "Call open() first". The trait's `Result` can
/// carry why, so this reports the sentinel instead — same control flow, one
/// message instead of silence.
pub fn parse_open_output(raw: &str) -> Result<(i64, i64), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("apps.open: no output from the launch script".to_owned());
    }
    if trimmed.starts_with(LAUNCH_FAILED) {
        return Err(format!(
            "apps.open: the app could not be launched ({LAUNCH_FAILED})"
        ));
    }
    if trimmed.starts_with(HWND_NOT_FOUND) {
        return Err(format!(
            "apps.open: the launched process has no visible window ({HWND_NOT_FOUND})"
        ));
    }
    // `result.trim().split('|')` — `Number(parts[0])` / `Number(parts[1])`; a
    // non-numeric or non-positive hwnd is the source's `if (hwnd > 0)` guard.
    let mut parts = trimmed.split('|');
    let hwnd: i64 = parts
        .next()
        .and_then(|part| part.trim().parse().ok())
        .unwrap_or(0);
    if hwnd <= 0 {
        return Err("apps.open: the launch script printed no usable HWND".to_owned());
    }
    let pid: i64 = parts
        .next()
        .and_then(|part| part.trim().parse().ok())
        .unwrap_or(0);
    Ok((hwnd, pid))
}

/// The assembled Windows [`Platform`] — `platforms/win32.ts`'s
/// `export const platform` (`{ input, screenshot, display, apps }`). `loadPlatform()`
/// returns this on a Windows build.
pub fn windows_platform(shell: Arc<dyn Shell>) -> Platform {
    let backend = Arc::new(Win32Backend::new(Arc::clone(&shell)));
    Platform {
        input: Arc::new(Win32Input::new(shell)),
        screenshot: Arc::clone(&backend) as Arc<dyn ScreenshotPlatform>,
        display: Arc::clone(&backend) as Arc<dyn DisplayPlatform>,
        apps: Arc::clone(&backend) as Arc<dyn AppsPlatform>,
        bound_hwnd: get_bound_hwnd,
        name: "win32",
    }
}
