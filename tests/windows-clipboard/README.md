# Windows native clipboard text round-trip

This development-only Cargo package imports the production
`rust/image_paste.rs` and exercises `Win32Clipboard` through its public
`ClipboardReader` seam. It covers a real `CF_UNICODETEXT` write/read round trip
with Unicode, CRLF, and apostrophe content.

The native test is explicitly opt-in because it replaces the interactive
Windows clipboard temporarily:

```powershell
$env:CODENESS_RUN_NATIVE_CLIPBOARD = '1'
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--manifest-path', 'tests/windows-clipboard/Cargo.toml') -Confirm:$false
Remove-Item Env:CODENESS_RUN_NATIVE_CLIPBOARD
```

Without `CODENESS_RUN_NATIVE_CLIPBOARD=1`, the native test prints a skip message
and returns immediately without opening or modifying the live Windows clipboard.
The default command therefore compiles the harness and runs its pure unit tests
(for `image_paste` and the restoration guard state machine) plus the
non-destructive opt-in skip path safely in automated runs.

Before the opt-in write, the harness captures the clipboard's sequence number,
text, and format list. The restore guard accepts either an empty clipboard or a
plain-text clipboard (including Windows' automatically synthesized `CF_LOCALE`,
`CF_TEXT`, and `CF_OEMTEXT` alongside `CF_UNICODETEXT`), restores the original
text or clears an originally empty clipboard even on panic via `Drop`, skips
when non-text formats are present or the clipboard changes before writing, and
leaves newer clipboard content in place if another process changes the clipboard
during the round trip.

Use `--offline` when the locked dependencies are cached:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/windows-clipboard/Cargo.toml') -Confirm:$false
```

The package is a development-only standalone Cargo suite separate from the root
package and safe to execute in default (non-opt-in) mode from
`tests/run-regressions.ps1`.
