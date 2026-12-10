//! Print-mode (`--print` / `-p`) I/O selection - port of the headless gate
//! (`src/cli/print.ts:774-806`), `getStructuredIO`
//! (`src/cli/print.ts:5202-5232`) and the stdio byte pipe behind
//! [`crate::structured_io::StructuredIo`].
//!
//! # What is ported here
//!
//! * `PrintIoPlan::decide` - the pure decision the headless flow makes after
//!   `main.tsx` has normalized its options:
//!   - `--sdk-url` auto-defaults (`src/main.tsx:1242-1257`): input format,
//!     output format, verbose (only when *unset*) and print mode.
//!   - the sdk-url format requirement (`src/main.tsx:1836-1842`).
//!   - `Error: Input must be provided either through stdin or as a prompt
//!     argument when using --print` (`src/cli/print.ts:779-785`).
//!   - `Error: When using --print, --output-format=stream-json requires
//!     --verbose` (`src/cli/print.ts:787-793`).
//!   - plan selection: `new RemoteIO(options.sdkUrl, ...)` when the sdk url is
//!     truthy, otherwise `new StructuredIO(...)`
//!     (`src/cli/print.ts:5230-5232`).
//! * [`effective_permission_prompt_tool_name`] - `options.sdkUrl ? 'stdio' :
//!   options.permissionPromptToolName` (`src/cli/print.ts:801-806`).
//! * [`StdioIoTransport`] - a synchronous [`IoTransport`] over an arbitrary
//!   `BufRead`/`Write` pair (stdin/stdout by default): one NDJSON line
//!   (terminator included, so `StructuredIo` can reassemble frames) per
//!   `read_line`, CRLF normalized, a final unterminated frame still delivered,
//!   `Ok(None)` at EOF, and closed/broken pipes reported as `io::Error`
//!   instead of panicking.
//! * [`PrintIo`] - the facade that turns a plan plus an environment into the
//!   concrete [`crate::structured_io::StructuredIo`] or
//!   [`crate::structured_io::RemoteIo`].
//!
//! # Deliberate, documented divergences
//!
//! * `getInputPrompt` (`src/main.tsx:863-886`) is a second gate that runs
//!   before `runHeadless`: it decides whether stdin becomes the async input
//!   stream (stream-json) or is merged into the prompt string (text). It reads
//!   `process.stdin`, so [`PrintIoOptions::stdin`] carries the outcome instead
//!   of this module touching the process. The `process.argv.includes('mcp')`
//!   exemption at `src/main.tsx:866` is not modelled; `--print` is not a
//!   subcommand path in legacy either.
//! * `--input-format=stream-json requires output-format=stream-json.`
//!   (`src/main.tsx:1829-1833`) and the `--replay-user-messages` rule
//!   (`:1844-1851`) stay owned by `rust/validation.rs:106-112`; they are not
//!   duplicated here, so a caller that skips `validation` does not get them.
//! * `writeToStdout` silently drops writes after an EPIPE
//!   (`src/utils/process.ts:29-36`, `handleEPIPE` destroys the stream and
//!   `writeOut` returns early). [`StdioIoTransport::write_line`] instead
//!   returns the first error and then keeps reporting a closed pipe, which is
//!   what a synchronous caller can act on; it never panics.
//! * Invalid UTF-8 is decoded with replacement characters, matching Node's
//!   `setEncoding('utf8')` (`src/main.tsx:871`) rather than failing the frame.
//! * [`PrintIo::build`] never constructs a network transport. `RemoteIo` needs
//!   a [`crate::structured_io::RemoteTransportFactory`] for that, and the
//!   factory is supplied by the caller. A concrete factory is also not the
//!   missing piece: `rust/remote_transport.rs::WebSocketTransport` already
//!   implements [`crate::structured_io::RemoteTransport`].
//!
//! # The `--sdk-url` wiring (round 143)
//!
//! The decision and facade layer above are now the production path:
//! `main.rs::run_sdk_remote` calls [`build_remote_io`], which selects the
//! transport through [`crate::structured_io::select_transport`] and builds a
//! [`crate::remote_transport::WebSocketTransport`] in
//! [`WebSocketRemoteTransportFactory`]. The print loop reads prompts from
//! `RemoteIo::next_message` and installs [`RemoteMessageSink`] on
//! `OutputWriter`, so every init/assistant/result frame leaves through
//! `RemoteIo::write` instead of the local stdout.
//!
//! One sub-behavior is deliberately NOT wired and refuses by name rather than
//! falling back: the SSE (`CLAUDE_CODE_USE_CCR_V2`) and Hybrid
//! (`CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2`) transport selections return
//! [`RemoteIoError::Transport`]; only `ws://`/`wss://` is attached.
//!
//! Round 144 closes the other two r143 edges:
//!
//! * The forced `'stdio'` permission-prompt strategy
//!   (`src/cli/print.ts:801-806`) now round-trips `can_use_tool` over the same
//!   socket: `main.rs::run_sdk_remote` hands its [`SharedSdkRemoteIo`] to the
//!   turn loop, which routes a would-ask call through
//!   `tool_loop::dispatch_call_via_sdk_permission`.
//! * On reconnect, [`TransportSelection::refresh_source`] re-reads the
//!   environment, so the WebSocket adapter's refresher sees a rotated session
//!   token instead of replaying the construction-time snapshot.

use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Arc;

use crate::bridge_repl::PollIntervalConfig;
use crate::cli_args::{InputFormat, OutputFormat};
use crate::structured_io::{
    IoTransport, RemoteIo, RemoteIoEnvironment, RemoteIoError, RemoteTransport,
    RemoteTransportFactory, StructuredIo, TransportKind, TransportSelection,
};

// ---------------------------------------------------------------------------
// Refusals
//
// Each is the exact byte string legacy writes to stderr, including the
// trailing newline (`process.stderr.write("…\n")` / `console.error("…")`),
// plus the exit code it then uses (`gracefulShutdownSync(1)` / `exit(1)`).
// ---------------------------------------------------------------------------

/// A headless-mode refusal: the bytes legacy writes to stderr and the status
/// it exits with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintIoRefusal {
    pub stderr: &'static str,
    pub exit_code: i32,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PrintIoRefusal {
    /// `src/cli/print.ts:779-785` - `!inputPrompt && !hasValidResumeSessionId
    /// && !isUsingSdkUrl`.
    pub const MISSING_INPUT: Self = Self {
        stderr: "Error: Input must be provided either through stdin or as a prompt argument when using --print\n",
        exit_code: 1,
    };

    /// `src/cli/print.ts:787-793` - `outputFormat === 'stream-json' &&
    /// !verbose`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const STREAM_JSON_REQUIRES_VERBOSE: Self = Self {
        stderr: "Error: When using --print, --output-format=stream-json requires --verbose\n",
        exit_code: 1,
    };

    /// `src/main.tsx:1836-1842` - `--sdk-url` only accepts stream-json on both
    /// sides. (`console.error` appends the newline.)
    pub const SDK_URL_REQUIRES_STREAM_JSON: Self = Self {
        stderr: "Error: --sdk-url requires both --input-format=stream-json and --output-format=stream-json.\n",
        exit_code: 1,
    };

    /// The refusal's bytes exactly as legacy writes them.
    pub fn stderr_bytes(&self) -> &'static [u8] {
        self.stderr.as_bytes()
    }

    /// The sentence WITHOUT the `Error: ` prefix and WITHOUT the trailing
    /// newline, for a caller that routes the message through
    /// [`crate::validation::ValidationError`] (whose Display `main` prints as
    /// `Error: {text}\n`). This is the exact shape the `main.rs` hunk uses, so
    /// the printed bytes stay identical to [`Self::stderr`].
    pub fn validation_message(&self) -> &'static str {
        self.stderr
            .strip_prefix("Error: ")
            .unwrap_or(self.stderr)
            .strip_suffix('\n')
            .unwrap_or(self.stderr)
    }
}

// ---------------------------------------------------------------------------
// Option model
// ---------------------------------------------------------------------------

/// `options.resume` (`src/cli/print.ts:774-778`): commander yields `true` when
/// `--resume` is passed without a value, so "flag only" is a distinct case.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeValue<'a> {
    #[default]
    Absent,
    /// `--resume` with no value - `typeof options.resume === 'string'` is
    /// false, so it never satisfies `hasValidResumeSessionId`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    FlagOnly,
    /// `--resume <id>`.
    Id(&'a str),
}

impl ResumeValue<'_> {
    /// `hasValidResumeSessionId` (`src/cli/print.ts:774-778`): the resume value
    /// is a string that is either a UUID (`validateUuid`,
    /// `src/utils/sessionStoragePortable.ts:26-29`) or ends in `.jsonl`.
    fn is_valid_resume(&self) -> bool {
        match self {
            ResumeValue::Id(value) => is_uuid(value) || value.ends_with(".jsonl"),
            ResumeValue::Absent | ResumeValue::FlagOnly => false,
        }
    }
}

/// What `getInputPrompt` (`src/main.tsx:863-886`) found on stdin.
///
/// Only three facts matter to the `--print` input gate (`src/cli/print.ts:779`):
/// whether stdin was a TTY, and in text mode whether the pipe produced any
/// bytes (`[prompt, data].filter(Boolean).join('\n')`, `:882`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StdinInput {
    /// `process.stdin.isTTY` - legacy never reads it and uses the argv prompt
    /// verbatim (`src/main.tsx:886`).
    #[default]
    Tty,
    /// A pipe/redirect that produced no bytes (`src/main.tsx:883-886` after the
    /// 3s peek, or an empty read).
    PipeEmpty,
    /// A pipe/redirect that produced at least one byte in text mode.
    PipeData,
}

/// Inputs of the headless I/O decision.
///
/// `input_format`/`output_format`/`verbose` are `Option`s because the
/// `--sdk-url` promotion (`src/main.tsx:1243-1252`) keys off the flag being
/// *absent* (`if (!inputFormat)`, `if (options.verbose === undefined)`).
/// `rust/cli_args::Options` stores concrete defaults, so a caller must pass
/// `None` for a flag that did not appear on the command line and `Some(…)` for
/// one that did. `verbose` is the value after `src/main.tsx:1134`
/// (`options.verbose ?? getGlobalConfig().verbose`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintIoOptions<'a> {
    /// `-p` / `--print` (before the sdk-url promotion).
    pub print: bool,
    /// `--sdk-url <url>`. JavaScript truthiness applies: `Some("")` is falsy
    /// and behaves exactly like `None` (`Boolean(options.sdkUrl)` at
    /// `src/cli/print.ts:774`).
    pub sdk_url: Option<&'a str>,
    /// `--input-format`; `None` when the flag was absent (`src/main.tsx:1132`).
    pub input_format: Option<InputFormat>,
    /// `--output-format`; `None` when the flag was absent (`src/main.tsx:1133`).
    pub output_format: Option<OutputFormat>,
    /// Effective verbosity *before* the sdk-url promotion; `None` means unset
    /// (`src/main.tsx:1134`, `:1251`).
    pub verbose: Option<bool>,
    /// The positional prompt argument, if any (pre-stdin merge). An empty
    /// string is falsy in legacy; whitespace is truthy.
    pub prompt: Option<&'a str>,
    /// `--resume` value (`src/cli/print.ts:774-778`).
    pub resume: ResumeValue<'a>,
    /// Stdin outcome from `getInputPrompt` (`src/main.tsx:863-886`).
    pub stdin: StdinInput,
}

impl Default for PrintIoOptions<'_> {
    fn default() -> Self {
        Self {
            print: false,
            sdk_url: None,
            input_format: None,
            output_format: None,
            verbose: None,
            prompt: None,
            resume: ResumeValue::Absent,
            stdin: StdinInput::Tty,
        }
    }
}

/// The plan the headless flow selects.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PrintIoPlan {
    /// Not the print path. Legacy only calls `getStructuredIO` inside
    /// `runHeadless` (`src/cli/print.ts:587`), so no structured I/O exists.
    Plain,
    /// `new StructuredIO(inputStream, replayUserMessages)`
    /// (`src/cli/print.ts:5230-5232`).
    Structured,
    /// `new RemoteIO(options.sdkUrl, inputStream, replayUserMessages)`
    /// (`src/cli/print.ts:5231`). The raw spelling legacy hands to
    /// `new URL(...)` is preserved; parsing happens at construction.
    Remote { url: String },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PrintIoPlan {
    /// The truthy sdk URL, if this plan is remote. Used by
    /// [`effective_permission_prompt_tool_name`], which keys off the same
    /// option rather than the plan shape.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn sdk_url(&self) -> Option<&str> {
        match self {
            PrintIoPlan::Remote { url } => Some(url),
            PrintIoPlan::Plain | PrintIoPlan::Structured => None,
        }
    }

    /// The pure decision: refusals first, in legacy's order (`main.tsx`'s
    /// option checks run before `runHeadless`, so the sdk-url format rule
    /// precedes both `print.ts` gates), then the plan.
    pub fn decide(options: &PrintIoOptions<'_>) -> PrintIoDecision {
        // `Boolean(options.sdkUrl)` (`src/cli/print.ts:774`): the empty string
        // is falsy, so `--sdk-url ''` takes the non-sdk path everywhere.
        let sdk_url = options.sdk_url.filter(|url| !url.is_empty());

        // `src/main.tsx:1242-1257`: for an sdk url, default the formats and
        // verbose mode, and enable print mode unless it was already on.
        let mut input_format = options.input_format;
        let mut output_format = options.output_format;
        let mut verbose = options.verbose;
        let mut print = options.print;
        if sdk_url.is_some() {
            input_format.get_or_insert(InputFormat::StreamJson);
            output_format.get_or_insert(OutputFormat::StreamJson);
            if verbose.is_none() {
                verbose = Some(true);
            }
            print = true;
        }
        let input_format = input_format.unwrap_or_default();
        let output_format = output_format.unwrap_or_default();
        let verbose = verbose.unwrap_or(false);

        // Only `runHeadless` owns the print gates; a non-print invocation never
        // reaches them (see `rust/validation.rs:181-186`, which documents the
        // same boundary for the stream-json + verbose rule).
        if !print {
            return PrintIoDecision::Ready(PrintIoPlan::Plain);
        }

        // `src/main.tsx:1836-1842` - checked during option normalization, so it
        // fires before anything in `runHeadless`. Unreachable unless the user
        // explicitly chose a non-stream-json format alongside --sdk-url.
        if sdk_url.is_some()
            && (input_format != InputFormat::StreamJson
                || output_format != OutputFormat::StreamJson)
        {
            return PrintIoDecision::Refused(PrintIoRefusal::SDK_URL_REQUIRES_STREAM_JSON);
        }

        // `src/cli/print.ts:779-785`.
        if !input_prompt_present(options, input_format)
            && !has_valid_resume_session_id(options.resume)
            && sdk_url.is_none()
        {
            return PrintIoDecision::Refused(PrintIoRefusal::MISSING_INPUT);
        }

        // `src/cli/print.ts:787-793`.
        if output_format == OutputFormat::StreamJson && !verbose {
            return PrintIoDecision::Refused(PrintIoRefusal::STREAM_JSON_REQUIRES_VERBOSE);
        }

        // `src/cli/print.ts:5230-5232`.
        PrintIoDecision::Ready(match sdk_url {
            Some(url) => PrintIoPlan::Remote {
                url: url.to_string(),
            },
            None => PrintIoPlan::Structured,
        })
    }
}

/// Outcome of [`PrintIoPlan::decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PrintIoDecision {
    Refused(PrintIoRefusal),
    Ready(PrintIoPlan),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PrintIoDecision {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn plan(&self) -> Option<&PrintIoPlan> {
        match self {
            PrintIoDecision::Ready(plan) => Some(plan),
            PrintIoDecision::Refused(_) => None,
        }
    }

    pub fn refusal(&self) -> Option<&PrintIoRefusal> {
        match self {
            PrintIoDecision::Refused(refusal) => Some(refusal),
            PrintIoDecision::Ready(_) => None,
        }
    }

    pub fn into_result(self) -> Result<PrintIoPlan, PrintIoRefusal> {
        match self {
            PrintIoDecision::Ready(plan) => Ok(plan),
            PrintIoDecision::Refused(refusal) => Err(refusal),
        }
    }
}

/// `hasValidResumeSessionId` (`src/cli/print.ts:774-778`): the resume value is
/// a string that is either a UUID (`validateUuid`,
/// `src/utils/sessionStoragePortable.ts:26-29`) or ends in `.jsonl`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn has_valid_resume_session_id(resume: ResumeValue<'_>) -> bool {
    resume.is_valid_resume()
}

/// `validateUuid`'s regex, without pulling a regex engine into the decision:
/// `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$` with the
/// `i` flag (ASCII hex only).
fn is_uuid(value: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    let mut index = 0;
    for (position, length) in GROUPS.iter().enumerate() {
        if position > 0 {
            if bytes[index] != b'-' {
                return false;
            }
            index += 1;
        }
        for _ in 0..*length {
            if !bytes[index].is_ascii_hexdigit() {
                return false;
            }
            index += 1;
        }
    }
    true
}

/// Whether `inputPrompt` is truthy at `src/cli/print.ts:779`, given what
/// `getInputPrompt` (`src/main.tsx:863-886`) produced.
fn input_prompt_present(options: &PrintIoOptions<'_>, input_format: InputFormat) -> bool {
    let prompt_present = options.prompt.is_some_and(|prompt| !prompt.is_empty());
    match (options.stdin, input_format) {
        // `src/main.tsx:886`: a TTY stdin is never read; the prompt is used
        // verbatim.
        (StdinInput::Tty, _) => prompt_present,
        // `src/main.tsx:867-869`: `return process.stdin` - the async iterable
        // object is truthy even when the pipe carries no bytes.
        (_, InputFormat::StreamJson) => true,
        // `src/main.tsx:870-886`: `[prompt, data].filter(Boolean).join('\n')`.
        (StdinInput::PipeEmpty, InputFormat::Text) => prompt_present,
        (StdinInput::PipeData, InputFormat::Text) => true,
    }
}

/// The headless missing-input gate, evaluated from a parsed [`Options`] and the
/// outcome of the stdin peek, on the same inputs [`PrintIoPlan::decide`] uses.
///
/// Legacy refuses a headless run with no input at `src/cli/print.ts:779`
/// (`Error: Input must be provided …`) inside `runHeadless`, which `main.tsx`
/// awaits only after `getInputPrompt` (`:863`) has drained stdin. This port's
/// `main()` otherwise reaches its credential gate (`Settings::load`) first, so
/// the check has to run early — but the early argv layer does not yet know the
/// stdin outcome. This function is therefore split from the argv layer: the
/// caller supplies `prompt` (the argv prompt) and `stdin` (what the peek found),
/// and the decision is the SAME `!input_prompt_present && !hasValidResume` test
/// `decide` uses, so the two cannot disagree.
///
/// It refuses only when `print` is on, no resume is valid, and
/// [`input_prompt_present`] is false:
///
/// * an empty argv prompt + text + [`StdinInput::PipeEmpty`] (the `</dev/null`,
///   no-stdin case) refuses;
/// * any argv prompt, [`StdinInput::PipeData`], or
///   `--input-format=stream-json` never refuses;
/// * a valid `--resume` (a UUID or a `*.jsonl` name) never refuses — only a
///   *valid* resume supplies the session (`hasValidResumeSessionId`,
///   `src/cli/print.ts:774-778`), so `--resume` with a search term or garbage
///   stays a missing-input case.
///
/// `--sdk-url` is excluded by the CALLER (`main.rs` skips this gate when the
/// flag is truthy), matching `src/cli/print.ts:779`'s `!isUsingSdkUrl`: an SDK
/// session receives its prompts from the socket and legitimately starts with
/// no argv/stdin input at all.
pub fn missing_input_gate(
    print: bool,
    prompt: Option<&str>,
    input_format: InputFormat,
    resume: Option<&str>,
    stdin: StdinInput,
) -> Option<PrintIoRefusal> {
    if !print {
        return None;
    }
    let resume = resume.map_or(ResumeValue::Absent, ResumeValue::Id);
    if resume.is_valid_resume() {
        return None;
    }
    let options = PrintIoOptions {
        print: true,
        prompt,
        input_format: Some(input_format),
        resume,
        stdin,
        ..PrintIoOptions::default()
    };
    if input_prompt_present(&options, input_format) {
        return None;
    }
    Some(PrintIoRefusal::MISSING_INPUT)
}

/// Classify stdin for the print-input gate, draining it to EOF on the calling
/// thread, and return any bytes read so the caller can thread them forward
/// instead of re-reading a drained stdin.
///
/// This is the port's stand-in for `getInputPrompt`'s probe
/// (`src/main.tsx:863-886`). A terminal returns [`StdinInput::Tty`] with no read;
/// a `--input-format=stream-json` pipe ALSO reads nothing and returns
/// [`StdinInput::PipeEmpty`], because legacy hands `process.stdin` through as the
/// async input stream (`src/main.tsx:867-869`) rather than merging it into the
/// prompt — the gate only needs to know it is non-TTY, and the stream itself must
/// stay unconsumed for `structured_io`. A text pipe that reaches EOF with no
/// bytes is [`StdinInput::PipeEmpty`]; any bytes make it [`StdinInput::PipeData`].
///
/// The drain happens on the calling thread (not a background thread with a
/// 250 ms `recv_timeout`): a timed-out background reader keeps holding the
/// `StdinLock` and draining stdin into its own buffer, so a later reader
/// observes EOF with zero lines even though data arrived. `timeout` is retained
/// for call-site stability and ignored (documented).
pub fn read_print_stdin(
    input_format: InputFormat,
    timeout: std::time::Duration,
) -> (StdinInput, String) {
    let _ = timeout;
    if io::stdin().is_terminal() {
        return (StdinInput::Tty, String::new());
    }
    if input_format == InputFormat::StreamJson {
        return (StdinInput::PipeEmpty, String::new());
    }
    let stdin = io::stdin();
    let mut lock = stdin.lock();
    let mut buffer = String::new();
    loop {
        let mut line = String::new();
        match io::BufRead::read_line(&mut lock, &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => buffer.push_str(&line),
        }
    }
    drop(lock);
    if buffer.is_empty() {
        (StdinInput::PipeEmpty, buffer)
    } else {
        (StdinInput::PipeData, buffer)
    }
}

/// `const effectivePermissionPromptToolName = options.sdkUrl ? 'stdio' :
/// options.permissionPromptToolName` (`src/cli/print.ts:801-806`).
///
/// The sdk check is `Boolean(options.sdkUrl)` (see `isUsingSdkUrl`, `:774`), so
/// an empty url falls through to the flag.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_permission_prompt_tool_name<'a>(
    sdk_url: Option<&str>,
    flag: Option<&'a str>,
) -> Option<&'a str> {
    match sdk_url.filter(|url| !url.is_empty()) {
        Some(_) => Some("stdio"),
        None => flag,
    }
}

// ---------------------------------------------------------------------------
// Stdio transport
// ---------------------------------------------------------------------------

/// A synchronous [`IoTransport`] over a byte reader/writer - stdin/stdout in
/// production ([`StdioIoTransport::stdio`]), any `BufRead`/`Write` in tests.
///
/// Frame contract:
///
/// * `read_line` delivers exactly one line per call, *including* its `\n`
///   terminator. The terminator must stay: [`crate::structured_io::StructuredIo`]
///   owns frame reassembly and splits on `\n` (`structuredIO.ts:222-247`), so a
///   transport that stripped it would concatenate frames into one unparseable
///   line (this was measured while building this module - see
///   `.loop/r92-print-io/LANE-NOTE.md`). It is still "one line per block": the
///   transport never returns a partial line before EOF.
/// * A CRLF delimiter is normalized: the `\r` immediately before `\n` is
///   dropped. Legacy splits only on `\n`, so the line it parses carries a
///   trailing `\r`, and `JSON.parse` tolerates it as whitespace; dropping it is
///   parse-equivalent.
/// * A final unterminated line at EOF is still returned, once, without a
///   newline (legacy processes the residual frame at EOF,
///   `structuredIO.ts:248-253`); the next call returns `Ok(None)`. Empty lines
///   are returned as frames containing just the delimiter - legacy's reader
///   skips them (`structuredIO.ts:336-339`), which
///   [`crate::structured_io::StructuredIo::next_message`] reproduces.
/// * `write_line` appends the `\n` (`structuredIO.ts:465-467`) and flushes.
///   Legacy's `process.stdout.write` is asynchronous; a synchronous caller has
///   to flush to make the frame observable.
/// * EOF is `Ok(None)`. A closed transport reads as EOF (`Ok(None)`); writes
///   after [`IoTransport::close`] - or after any write error - return
///   `ErrorKind::BrokenPipe` and keep doing so. Nothing panics.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StdioIoTransport<R: BufRead, W: Write> {
    reader: R,
    writer: W,
    closed: bool,
    /// Sticky: a failed write means the pipe is unusable, so later writes
    /// report the closed pipe instead of trying again.
    write_failed: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<R: BufRead, W: Write> StdioIoTransport<R, W> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            closed: false,
            write_failed: false,
        }
    }

    /// The process pipes, held for the life of the transport. The locks are
    /// `'static` (std's `Stdin::lock`/`Stdout::lock`), so the transport can be
    /// stored next to the `StructuredIo` that owns it.
    pub fn stdio() -> StdioIoTransport<io::StdinLock<'static>, io::StdoutLock<'static>> {
        StdioIoTransport::new(io::stdin().lock(), io::stdout().lock())
    }

    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }

    pub fn reader(&self) -> &R {
        &self.reader
    }

    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    pub fn writer(&self) -> &W {
        &self.writer
    }

    pub fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// True once a write failed; every later write reports a closed pipe.
    pub fn write_failed(&self) -> bool {
        self.write_failed
    }
}

impl<R: BufRead, W: Write> IoTransport for StdioIoTransport<R, W> {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        if self.closed {
            return Ok(None);
        }
        let mut buffer = Vec::new();
        // `read_until` returns 0 only at EOF; otherwise it stops after the
        // delimiter, so this is exactly one frame per call.
        let read = self.reader.read_until(b'\n', &mut buffer)?;
        if read == 0 {
            return Ok(None);
        }
        // Keep the `\n`: `StructuredIo` reassembles frames by splitting on it
        // (`structuredIO.ts:222-247`). Normalize CRLF only - legacy's split
        // leaves a trailing `\r` that JSON treats as whitespace.
        if buffer.ends_with(b"\r\n") {
            buffer.remove(buffer.len() - 2);
        }
        // Node decodes stdin as UTF-8 with replacement (`main.tsx:871`
        // `setEncoding('utf8')`), so malformed bytes must not fail the frame.
        Ok(Some(String::from_utf8_lossy(&buffer).into_owned()))
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if self.closed || self.write_failed {
            return Err(closed_pipe_error());
        }
        let result = self
            .writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush());
        if result.is_err() {
            self.write_failed = true;
        }
        result
    }

    fn close(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        // Legacy's EPIPE path destroys the stream and stops flushing
        // (`src/utils/process.ts:29-36`); a failed pipe has nothing to flush.
        if self.write_failed {
            return Ok(());
        }
        self.writer.flush()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn closed_pipe_error() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "print I/O stdout pipe is closed")
}

// ---------------------------------------------------------------------------
// Production transport assembly (`--sdk-url`)
// ---------------------------------------------------------------------------

/// The process environment RemoteIO reads, resolved live on every call so a
/// refreshed token is picked up by [`TransportSelection::refresh_headers`].
///
/// Legacy's `getSessionIngressAuthToken` (`sessionIngressAuth.ts:101-131`)
/// checks `CLAUDE_CODE_SESSION_ACCESS_TOKEN`, then the file named by
/// `CLAUDE_SESSION_INGRESS_TOKEN_FILE`. The file-descriptor leg is Unix-only
/// (`/dev/fd`, `/proc/self/fd`) and is not modelled on Windows; a caller on
/// that path sees the file leg instead.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessRemoteIoEnvironment {
    pub debug_mode: bool,
}

impl ProcessRemoteIoEnvironment {
    pub fn current(debug_mode: bool) -> Self {
        Self { debug_mode }
    }
}

impl RemoteIoEnvironment for ProcessRemoteIoEnvironment {
    fn session_ingress_token(&self) -> Option<String> {
        std::env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
            .or_else(|| {
                let path = std::env::var("CLAUDE_SESSION_INGRESS_TOKEN_FILE").ok()?;
                std::fs::read_to_string(path)
                    .ok()
                    .map(|token| token.trim().to_owned())
                    .filter(|token| !token.is_empty())
            })
    }

    fn environment_runner_version(&self) -> Option<String> {
        std::env::var("CLAUDE_CODE_ENVIRONMENT_RUNNER_VERSION").ok()
    }

    fn environment_kind_is_bridge(&self) -> bool {
        std::env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("bridge")
    }

    fn debug_mode(&self) -> bool {
        self.debug_mode
    }

    fn use_ccr_v2(&self) -> bool {
        crate::config::env_truthy("CLAUDE_CODE_USE_CCR_V2")
    }

    fn post_for_session_ingress_v2(&self) -> bool {
        crate::config::env_truthy("CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2")
    }
}

/// The production [`RemoteTransportFactory`]: `ws://`/`wss://` only.
///
/// `WebSocketTransport` is already a concrete tungstenite-backed
/// [`RemoteTransport`] (`rust/remote_transport.rs`); this adapter supplies the
/// URL, headers and a live header refresher from [`TransportSelection`].
///
/// The SSE (`CLAUDE_CODE_USE_CCR_V2`) and Hybrid
/// (`CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2`) selections are NOT wired here.
/// Returning a named construction error is the narrow refusal: silently
/// falling back to WebSocket would send the wrong protocol to a CCR v2
/// endpoint, and silently accepting would never deliver a frame.
#[derive(Debug, Default)]
pub struct WebSocketRemoteTransportFactory;

impl RemoteTransportFactory for WebSocketRemoteTransportFactory {
    type Transport = crate::remote_transport::WebSocketTransport;

    fn create_transport(
        &mut self,
        selection: &TransportSelection,
    ) -> Result<Self::Transport, RemoteIoError> {
        if selection.kind() != TransportKind::WebSocket {
            return Err(RemoteIoError::Transport(format!(
                "SSE/CCR v2 or POST-ingress transport selection ({:?}) is not wired for --sdk-url; only ws:// and wss:// WebSocket I/O is",
                selection.kind()
            )));
        }
        let headers = selection.headers().to_vec();
        // `refreshHeaders` (`remoteIO.ts:71-85`) re-reads the environment, so
        // the 4003 reconnect retry sees a rotated session token instead of the
        // construction-time snapshot.
        let refresh = selection.refresh_source();
        Ok(crate::remote_transport::WebSocketTransport::new(
            selection.href(),
            headers,
            Some(refresh),
            crate::remote_transport::WsTimings::default(),
            true,
        ))
    }
}

/// The `RemoteIo` the `--sdk-url` print loop owns: one socket for turns,
/// output frames and `can_use_tool` control requests.
pub type SharedSdkRemoteIo =
    Arc<std::sync::Mutex<RemoteIo<crate::remote_transport::WebSocketTransport>>>;

/// Build the `RemoteIo` the `--sdk-url` print loop owns.
pub fn build_remote_io(
    url: &str,
    env: Arc<dyn RemoteIoEnvironment>,
    session_id: Option<String>,
    poll: &PollIntervalConfig,
    initial_prompt: Option<Vec<String>>,
    replay_user_messages: bool,
) -> Result<RemoteIo<crate::remote_transport::WebSocketTransport>, PrintIoBuildError> {
    let mut factory = WebSocketRemoteTransportFactory;
    RemoteIo::new(
        &mut factory,
        url,
        env,
        session_id,
        poll,
        initial_prompt,
        replay_user_messages,
    )
    .map_err(PrintIoBuildError::Remote)
}

/// A [`Write`] that turns the print loop's NDJSON output into
/// `RemoteIo::write` calls.
///
/// Legacy's `RemoteIO.write` (`src/cli/remoteIO.ts:228-242`) serializes the
/// message object onto the socket; the Rust print loop builds the same message
/// as NDJSON (`output.rs::write_ndjson`). Parsing the completed line back into
/// a `Value` and handking it to `RemoteIo::write` lands the same object on the
/// same wire, while keeping every formatter in `output.rs` unchanged.
///
/// Framing is line-based because the writer's contract is NDJSON. A partial
/// line at `flush` is an error, not dropped bytes: the SDK host cannot parse a
/// half frame, and silently discarding it would be the accept-and-ignore this
/// project forbids.
pub struct RemoteMessageSink<T: RemoteTransport> {
    remote: std::sync::Arc<std::sync::Mutex<RemoteIo<T>>>,
    pending: Vec<u8>,
}

/// One NDJSON frame from the print loop is a single SDK message. This ceiling
/// keeps a writer that never emits `\n` from growing the bridge buffer without
/// bound; oversized frames are rejected rather than truncated.
pub const MAX_SDK_OUTPUT_FRAME_BYTES: usize = 8 * 1024 * 1024;

impl<T: RemoteTransport> RemoteMessageSink<T> {
    pub fn new(remote: std::sync::Arc<std::sync::Mutex<RemoteIo<T>>>) -> Self {
        Self {
            remote,
            pending: Vec::new(),
        }
    }
}

impl<T: RemoteTransport> Write for RemoteMessageSink<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buffer);
        while let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
            if position > MAX_SDK_OUTPUT_FRAME_BYTES {
                self.pending.clear();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("--sdk-url output frame exceeds {MAX_SDK_OUTPUT_FRAME_BYTES} bytes"),
                ));
            }
            let line: Vec<u8> = self.pending.drain(..=position).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("--sdk-url output is not one JSON object: {error}"),
                )
            })?;
            self.remote
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .write(&value)?;
        }
        if self.pending.len() > MAX_SDK_OUTPUT_FRAME_BYTES {
            self.pending.clear();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("--sdk-url output frame exceeds {MAX_SDK_OUTPUT_FRAME_BYTES} bytes"),
            ));
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "--sdk-url output ended mid-frame",
        ))
    }
}

// ---------------------------------------------------------------------------
// Facade
// ---------------------------------------------------------------------------

/// Construction failure of [`PrintIo::build`]. Only the remote arm can fail:
/// URL parsing and transport selection happen inside
/// [`RemoteIo::new`] (`remoteIO.ts:52`, `:88-93`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintIoBuildError {
    Remote(RemoteIoError),
}

impl From<RemoteIoError> for PrintIoBuildError {
    fn from(error: RemoteIoError) -> Self {
        PrintIoBuildError::Remote(error)
    }
}

impl std::fmt::Display for PrintIoBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrintIoBuildError::Remote(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for PrintIoBuildError {}

/// The constructed print-mode I/O, one variant per [`PrintIoPlan`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PrintIoBuilt<T: IoTransport, R: RemoteTransport> {
    /// No structured I/O; the stdio transport is handed back untouched.
    Plain { transport: T },
    /// `new StructuredIO(inputStream, replayUserMessages)`
    /// (`src/cli/print.ts:5230`).
    Structured(StructuredIo<T>),
    /// `new RemoteIO(options.sdkUrl, inputStream, replayUserMessages)`
    /// (`src/cli/print.ts:5231`).
    Remote(RemoteIo<R>),
}

/// The facade: a plan plus the stdio pipe it may consume, and the environment
/// facts remote construction needs.
///
/// Only the structured arm reads stdin (`getStructuredIO`'s non-sdk
/// `inputStream`, `src/cli/print.ts:5207-5225`). `RemoteIO` reads from the
/// network transport built by the factory and seeds its input stream with the
/// initial prompt chunks (`remoteIO.ts:210-214`), so the stdio transport is
/// unused on that path - exactly as in legacy, where stdin reaches RemoteIO
/// only as `initialPrompt`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PrintIo<T: IoTransport> {
    transport: T,
    plan: PrintIoPlan,
    replay_user_messages: bool,
    session_id: Option<String>,
    initial_prompt: Option<Vec<String>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T: IoTransport> PrintIo<T> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(transport: T, plan: PrintIoPlan) -> Self {
        Self {
            transport,
            plan,
            replay_user_messages: false,
            session_id: None,
            initial_prompt: None,
        }
    }

    /// Build from [`PrintIoPlan::decide`], propagating a refusal.
    pub fn from_decision(transport: T, decision: PrintIoDecision) -> Result<Self, PrintIoRefusal> {
        decision
            .into_result()
            .map(|plan| Self::new(transport, plan))
    }

    /// `getStructuredIO(..., {replayUserMessages})`
    /// (`src/cli/print.ts:587`, `:5228-5231`).
    pub fn replay_user_messages(mut self, replay: bool) -> Self {
        self.replay_user_messages = replay;
        self
    }

    /// `RemoteIO`'s `sessionId` (`remoteIO.ts:88-93`).
    pub fn session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// The already-materialized prompt chunks. Legacy hands `RemoteIO` the
    /// `AsyncIterable` (`src/cli/print.ts:5231`); a synchronous caller must
    /// collect it first. Each chunk goes through
    /// `String(chunk).replace(/\n$/, '') + '\n'` (`remoteIO.ts:211`).
    pub fn initial_prompt(mut self, chunks: Option<Vec<String>>) -> Self {
        self.initial_prompt = chunks;
        self
    }

    pub fn plan(&self) -> &PrintIoPlan {
        &self.plan
    }

    /// The permission-tool override for this plan, using the same sdk-option
    /// test as [`effective_permission_prompt_tool_name`].
    pub fn permission_prompt_tool_name<'a>(&self, flag: Option<&'a str>) -> Option<&'a str> {
        effective_permission_prompt_tool_name(self.plan.sdk_url(), flag)
    }

    /// Construct the right object for the plan.
    ///
    /// * `Plain` returns the transport without wrapping it.
    /// * `Structured` wraps the transport in
    ///   [`crate::structured_io::StructuredIo`].
    /// * `Remote` delegates to [`RemoteIo::new`] with the caller's factory
    ///   (no network transport is built here) and drops the stdio transport,
    ///   which legacy's `RemoteIO` does not read.
    pub fn build<F>(
        self,
        factory: &mut F,
        env: Arc<dyn RemoteIoEnvironment>,
        poll: &PollIntervalConfig,
    ) -> Result<PrintIoBuilt<T, F::Transport>, PrintIoBuildError>
    where
        F: RemoteTransportFactory,
    {
        match self.plan {
            PrintIoPlan::Plain => Ok(PrintIoBuilt::Plain {
                transport: self.transport,
            }),
            PrintIoPlan::Structured => Ok(PrintIoBuilt::Structured(StructuredIo::new(
                self.transport,
                self.replay_user_messages,
            ))),
            PrintIoPlan::Remote { url } => {
                let remote = RemoteIo::new(
                    factory,
                    &url,
                    env,
                    self.session_id,
                    poll,
                    self.initial_prompt,
                    self.replay_user_messages,
                )?;
                Ok(PrintIoBuilt::Remote(remote))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------









































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 





  
