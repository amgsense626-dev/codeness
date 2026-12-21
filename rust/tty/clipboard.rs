//! Port of the selection clipboard write in
//! `src/ink/termio/osc.ts:62-158` (`getClipboardPath`, `setClipboard`).
//!
//! Windows-only paths, in priority order: a tmux paste buffer
//! (`tmux load-buffer -w`, with a DCS-passthrough wrapped OSC 52 returned
//! for stdout), the native Win32 clipboard, or raw OSC 52 to stdout. Over
//! SSH the native fallback is skipped — it would write to the *remote*
//! clipboard — exactly like legacy's `SSH_CONNECTION` gate.
//!
//! ## Reachability
//!
//! `/copy` is the live consumer (`rust/commands.rs:5322` calls
//! [`set_clipboard`]). Legacy's `/copy`
//! (`src/commands/copy/copy.tsx:76-84`, `copyOrWriteToFile`) runs
//! `const raw = await setClipboard(text); if (raw) process.stdout.write(raw)`,
//! so the Rust path now carries the tmux DCS passthrough (`osc.ts:140`) and
//! the local native fallback (`osc.ts:184-199`, `copyNative`) instead of a
//! hand-rolled OSC 52 write.
//!
//! Legacy's `osc()` terminator ([`osc52_sequence_for_terminal`], `osc.ts:19-
//! 21`) and the GNU screen DCS passthrough ([`screen_passthrough`] /
//! [`wrap_for_multiplexer`], `osc.ts:40-42`) are wired into [`set_clipboard`]
//! through the pure [`clipboard_sequence`] seam, so kitty copies use ST
//! (no beep) and screen copies tunnel to the outer terminal (no drop).

use base64::Engine as _;

const ESC: char = '\u{1b}';
const BEL: char = '\u{07}';
const ST: &str = "\u{1b}\\";

/// `getClipboardPath` (`osc.ts:64-70`), reduced to the Windows paths that
/// can actually apply: Windows has no equivalent of legacy's macOS native
/// branch, and the Win32 clipboard write is a fire-and-forget safety net in
/// `set_clipboard`, not a `getClipboardPath` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ClipboardPath {
    TmuxBuffer,
    Osc52,
}

/// Which Windows clipboard path applies from the two environment signals
/// (`TMUX` and the terminal environment).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clipboard_path(ssh_connection: bool, in_tmux: bool) -> ClipboardPath {
    let _ = ssh_connection;
    if in_tmux {
        return ClipboardPath::TmuxBuffer;
    }
    ClipboardPath::Osc52
}

/// Raw OSC 52 write sequence: `ESC ] 52 ; c ; <base64> BEL`.
pub fn osc52_sequence(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("{ESC}]52;c;{encoded}{BEL}")
}

/// `osc()` (`osc.ts:16-21`): kitty terminals take the ST terminator (a raw
/// BEL makes kitty beep), every other terminal takes BEL. Legacy's
/// `setClipboard` builds its non-tmux raw sequence with `osc()`, so the
/// caller-visible path is terminator-dependent — only the tmux DCS inner
/// sequence hardcodes BEL (`osc.ts:156`).
pub fn osc52_sequence_for_terminal(text: &str, is_kitty: bool) -> String {
    if is_kitty {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        format!("{ESC}]52;c;{encoded}{ST}")
    } else {
        osc52_sequence(text)
    }
}

/// GNU screen DCS passthrough (`wrapForMultiplexer`, `osc.ts:40-42`):
/// `ESC P <sequence> ESC \`. Unlike the tmux arm, there is NO inner-ESC
/// doubling — screen forwards the payload verbatim.
pub fn screen_passthrough(payload: &str) -> String {
    format!("{ESC}P{payload}{ST}")
}

/// `wrapForMultiplexer` (`osc.ts:35-44`): tmux wins over GNU screen when
/// both are set; otherwise the sequence is returned unchanged.
pub fn wrap_for_multiplexer(sequence: &str, in_tmux: bool, in_sty: bool) -> String {
    if in_tmux {
        tmux_passthrough(sequence)
    } else if in_sty {
        screen_passthrough(sequence)
    } else {
        sequence.to_owned()
    }
}

/// Whether `env.terminal === 'kitty'` (`osc.ts:19`), porting the prefix of
/// `detectTerminal()` (`src/utils/env.ts:143-242`) up to and including the
/// kitty arms. Order matters: an earlier returning branch (cursor/windsurf/
/// antigravity/bundle-id/VisualStudio/JetBrains) outranks a kitty `TERM`,
/// and `KITTY_WINDOW_ID` (`env.ts:202-204`) only wins when nothing earlier
/// in the chain claims the terminal (`TERM_PROGRAM`, `TMUX`, `STY`,
/// KONSOLE/GNOME/XTERM/VTE/TERMINATOR). Pure over an env lookup so tests
/// never mutate the process environment.
pub fn terminal_is_kitty(env_get: &dyn Fn(&str) -> Option<String>) -> bool {
    // env.ts:144-178 — terminal names that outrank the TERM kitty check.
    if env_get("CURSOR_TRACE_ID").is_some() {
        return false;
    }
    if let Some(askpass) = env_get("VSCODE_GIT_ASKPASS_MAIN") {
        if askpass.contains("cursor")
            || askpass.contains("windsurf")
            || askpass.contains("antigravity")
        {
            return false;
        }
    }
    if let Some(bundle) = env_get("__CFBundleIdentifier") {
        let bundle = bundle.to_lowercase();
        if bundle.contains("vscodium")
            || bundle.contains("windsurf")
            || bundle.contains("com.google.android.studio")
            || JETBRAINS_IDES.iter().any(|ide| bundle.contains(ide))
        {
            return false;
        }
    }
    if env_get("VisualStudioVersion").is_some() {
        return false;
    }
    if env_get("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return false;
    }
    // env.ts:185-187 — TERM kitty check, before TERM_PROGRAM.
    if env_get("TERM").is_some_and(|term| term.contains("kitty")) {
        return true;
    }
    // env.ts:189-206 — TERM_PROGRAM/TMUX/STY/linux-vars claim the terminal
    // before KITTY_WINDOW_ID is consulted.
    for key in [
        "TERM_PROGRAM",
        "TMUX",
        "STY",
        "KONSOLE_VERSION",
        "GNOME_TERMINAL_SERVICE",
        "XTERM_VERSION",
        "VTE_VERSION",
        "TERMINATOR_UUID",
    ] {
        if env_get(key).is_some() {
            return false;
        }
    }
    env_get("KITTY_WINDOW_ID").is_some()
}

/// `JETBRAINS_IDES` (`env.ts:123-140`); only presence is needed for the
/// bundle-id outrank check above.
const JETBRAINS_IDES: [&str; 16] = [
    "pycharm",
    "intellij",
    "webstorm",
    "phpstorm",
    "rubymine",
    "clion",
    "goland",
    "rider",
    "datagrip",
    "appcode",
    "dataspell",
    "aqua",
    "gateway",
    "fleet",
    "jetbrains",
    "androidstudio",
];

/// `tmuxPassthrough` (`osc.ts:78-80`): wrap a payload in tmux's DCS
/// passthrough, doubling inner ESCs.
pub fn tmux_passthrough(payload: &str) -> String {
    let doubled = payload.replace(ESC, &format!("{ESC}{ESC}"));
    format!("{ESC}Ptmux;{doubled}{ST}")
}

/// Fire-and-forget Windows native clipboard write. A failure is silent — the
/// OSC 52 sequence is the fallback the caller still writes.
///
/// This replaces the legacy `clip.exe` spawn with the Win32 clipboard API, so
/// `/copy` no longer depends on an external executable.
pub fn copy_native(text: &str) {
    let _ = crate::image_paste::Win32Clipboard::new().write_text(text);
}

/// `tmuxLoadBuffer` (`osc.ts:90-102`) on Windows: `tmux load-buffer -w -`,
/// stdin carries the text, 2 s bound. Returns whether the buffer loaded.
pub fn tmux_load_buffer(text: &str) -> bool {
    if std::env::var_os("TMUX").is_none() {
        return false;
    }
    load_buffer_with(
        std::process::Command::new("tmux").args(["load-buffer", "-w", "-"]),
        text,
        std::time::Duration::from_secs(2),
    )
}

fn load_buffer_with(
    command: &mut std::process::Command,
    text: &str,
    timeout: std::time::Duration,
) -> bool {
    use std::io::Write;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let started = Instant::now();
    let Ok(mut child) = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let bytes = text.as_bytes().to_owned();
    let (sent, received) = mpsc::channel();
    let writer = std::thread::Builder::new()
        .name("tmux-buffer".into())
        .spawn(move || {
            let result = stdin.write_all(&bytes);
            drop(stdin);
            let _ = sent.send(result);
        });
    if writer.is_ok()
        && matches!(
            received.recv_timeout(timeout.saturating_sub(started.elapsed())),
            Ok(Ok(()))
        )
    {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if started.elapsed() < timeout => {
                    std::thread::sleep(
                        Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
                    );
                }
                _ => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// `setClipboard` (`osc.ts:138-158`): fire the native fallback first (local
/// only), load the tmux buffer when inside tmux, and return the sequence
/// the caller writes to stdout — DCS-wrapped when the buffer loaded, the
/// terminal-appropriate raw OSC 52 otherwise ([`clipboard_sequence`]).
pub fn set_clipboard(text: &str) -> String {
    let in_tmux = std::env::var_os("TMUX").is_some();
    if std::env::var_os("SSH_CONNECTION").is_none() {
        copy_native(text);
    }
    let tmux_buffer_loaded = in_tmux && tmux_load_buffer(text);
    clipboard_sequence(text, &|key| std::env::var(key).ok(), tmux_buffer_loaded)
}

/// The pure sequence half of [`set_clipboard`], over an env lookup and the
/// tmux load-buffer outcome, so tests pin the emitted bytes per terminal
/// without touching the clipboard device or the process environment.
///
/// * kitty gets the ST terminator (`osc()`, `osc.ts:19-21`) — a raw BEL
///   makes kitty beep.
/// * GNU screen (`STY`, no tmux) gets the DCS passthrough
///   (`wrapForMultiplexer`, `osc.ts:40-42`) so screen forwards the OSC 52
///   to the outer terminal instead of swallowing it.
/// * A loaded tmux buffer returns the DCS-wrapped sequence whose inner OSC
///   hardcodes BEL (`osc.ts:154-156`); a failed load falls through to the
///   raw sequence unwrapped (`osc.ts:157`), exactly like legacy.
pub fn clipboard_sequence(
    text: &str,
    env_get: &dyn Fn(&str) -> Option<String>,
    tmux_buffer_loaded: bool,
) -> String {
    if tmux_buffer_loaded {
        return tmux_passthrough(&osc52_sequence(text));
    }
    let raw = osc52_sequence_for_terminal(text, terminal_is_kitty(env_get));
    if env_get("TMUX").is_some() {
        // Legacy returns raw unwrapped when load-buffer failed (osc.ts:157).
        return raw;
    }
    wrap_for_multiplexer(&raw, false, env_get("STY").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'static {
        let values: HashMap<String, String> = values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| values.get(key).cloned()
    }

    #[test]
    fn osc52_uses_utf8_base64_and_terminal_specific_terminator() {
        let cases = [
            ("Hi", false, "\u{1b}]52;c;SGk=\u{07}"),
            ("Hi", true, "\u{1b}]52;c;SGk=\u{1b}\\"),
            ("提示", false, "\u{1b}]52;c;5o+Q56S6\u{07}"),
            ("", true, "\u{1b}]52;c;\u{1b}\\"),
        ];

        for (text, kitty, expected) in cases {
            assert_eq!(osc52_sequence_for_terminal(text, kitty), expected);
        }
    }

    #[test]
    fn multiplexer_wrapping_prefers_tmux_and_doubles_only_tmux_escapes() {
        let sequence = "\u{1b}]52;c;SGk=\u{07}";
        let cases = [
            (false, false, sequence.to_owned()),
            (false, true, format!("\u{1b}P{sequence}\u{1b}\\")),
            (
                true,
                true,
                format!("\u{1b}Ptmux;\u{1b}\u{1b}]52;c;SGk=\u{07}\u{1b}\\"),
            ),
        ];

        for (in_tmux, in_screen, expected) in cases {
            assert_eq!(wrap_for_multiplexer(sequence, in_tmux, in_screen), expected);
        }
    }

    #[test]
    fn clipboard_sequence_selects_raw_screen_and_tmux_fallbacks() {
        let cases = [
            (
                "plain terminal",
                &[("TERM", "xterm-256color")][..],
                false,
                "\u{1b}]52;c;SGk=\u{07}".to_owned(),
            ),
            (
                "kitty terminal",
                &[("TERM", "xterm-kitty")][..],
                false,
                "\u{1b}]52;c;SGk=\u{1b}\\".to_owned(),
            ),
            (
                "GNU screen",
                &[("TERM", "xterm-256color"), ("STY", "123.screen")][..],
                false,
                "\u{1b}P\u{1b}]52;c;SGk=\u{07}\u{1b}\\".to_owned(),
            ),
            (
                "failed tmux buffer",
                &[("TERM", "xterm-256color"), ("TMUX", "socket,1,0")][..],
                false,
                "\u{1b}]52;c;SGk=\u{07}".to_owned(),
            ),
            (
                "loaded tmux buffer",
                &[("TERM", "xterm-kitty"), ("TMUX", "socket,1,0")][..],
                true,
                "\u{1b}Ptmux;\u{1b}\u{1b}]52;c;SGk=\u{07}\u{1b}\\".to_owned(),
            ),
        ];

        for (case, values, loaded, expected) in cases {
            assert_eq!(
                clipboard_sequence("Hi", &env(values), loaded),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn kitty_detection_respects_higher_priority_terminal_markers() {
        let cases: [(&str, &[(&str, &str)], bool); 6] = [
            ("TERM identifies kitty", &[("TERM", "xterm-kitty")], true),
            (
                "kitty window id is fallback",
                &[("KITTY_WINDOW_ID", "9")],
                true,
            ),
            (
                "terminal program outranks kitty window id",
                &[("TERM_PROGRAM", "WezTerm"), ("KITTY_WINDOW_ID", "9")],
                false,
            ),
            (
                "screen marker outranks kitty window id",
                &[("STY", "1.screen"), ("KITTY_WINDOW_ID", "9")],
                false,
            ),
            (
                "cursor marker outranks kitty TERM",
                &[("CURSOR_TRACE_ID", "trace"), ("TERM", "xterm-kitty")],
                false,
            ),
            (
                "JetBrains bundle outranks kitty TERM",
                &[
                    ("__CFBundleIdentifier", "com.jetbrains.rustrover"),
                    ("TERM", "xterm-kitty"),
                ],
                false,
            ),
        ];

        for (case, values, expected) in cases {
            assert_eq!(terminal_is_kitty(&env(values)), expected, "{case}");
        }
    }
}
