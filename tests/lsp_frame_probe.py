"""Source-bound FrameReader regression probe; no Cargo, downloads or installation.

Default --phase prepare only snapshots production framing and json_ordered.rs,
and generates a standalone Rust test harness below E:\\claudex\\test\\tmp.
Parent may compile it, or explicitly request --phase verify --anyhow-rlib PATH
using an existing dependency rlib under E:\\claudex\\test. Verification uses
unoptimized rustc, with overflow checks both enabled and disabled (not Release).

No replacement parser/classifier is supplied: FrameReader, encode_frame, Frame,
find_subsequence and the JSON implementation are the current production bytes.
Expected JSON values are explicit test data; u128 arithmetic supplies only the
independent integer-overflow expectation. Large advertised lengths never cause
large allocations. No LSP process, network, permission or timeout policy is tested.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
STORAGE = Path(r"E:\claudex\test")
TEMPORARY = STORAGE / "tmp"
START = 'const CONTENT_LENGTH_PREFIX: &str = "Content-Length: ";'
END = "\nfn to_value(json: &Json) -> Value {"
TESTS = r'''
use std::panic::{catch_unwind, AssertUnwindSafe};

const OVERFLOW: &str = "Content-Length value exceeds addressable frame size.";

fn read(reader: &mut FrameReader) -> Result<Option<Frame>> {
    // A panic is never accepted as an error result, in either compiler mode.
    catch_unwind(AssertUnwindSafe(|| reader.next_frame())).expect("FrameReader panicked")
}

fn header(length: usize, padding: usize) -> Vec<u8> {
    format!("Content-Length: {length}\r\nX-Pad: {}\r\n\r\n", "a".repeat(padding)).into_bytes()
}

fn overflow_expected(length: usize, header_len: usize) -> bool {
    // Wider mathematical addition is independent of the production checked_add.
    length as u128 + header_len as u128 > usize::MAX as u128
}

fn assert_huge(reader: &mut FrameReader, overflow: bool) {
    let before = reader.buffer.clone();
    for _ in 0..2 {
        match read(reader) {
            Err(error) if overflow => assert_eq!(error.to_string(), OVERFLOW),
            Ok(None) if !overflow => {},
            result => panic!("wrong huge-length result: {result:?}; overflow={overflow}"),
        }
        assert_eq!(reader.buffer, before, "error/partial header must not consume bytes");
    }
}

fn cases() -> Vec<(String, Json)> {
    vec![
        ("null".into(), Json::Null),
        ("true".into(), Json::Bool(true)),
        ("123".into(), Json::Number("123".into())),
        (r#""汉🙂é""#.into(), Json::String("汉🙂é".into())),
        (r#"{"id":1,"ok":true}"#.into(), Json::Object(vec![
            ("id".into(), Json::Number("1".into())), ("ok".into(), Json::Bool(true))])),
        (r#"[false,null,"a\r\nb"]"#.into(), Json::Array(vec![
            Json::Bool(false), Json::Null, Json::String("a\r\nb".into())])),
    ]
}

fn wire(body: &str) -> Vec<u8> {
    // Test input construction, not a reader or parser oracle.
    let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn drain(reader: &mut FrameReader, got: &mut Vec<Frame>) {
    while let Some(frame) = read(reader).expect("valid frame rejected") { got.push(frame); }
}

#[test]
fn generated_usize_boundaries_are_errors_or_partial_not_panics() {
    let mut checked = 0;
    for padding in [0, 1, 7, 31, 127, 511, 1024] {
        let width = header(usize::MAX, padding).len();
        let edge = usize::MAX - width;
        let mut lengths = vec![usize::MAX / 2, edge - 1, edge, edge + 1];
        lengths.extend((0..=128).map(|delta| usize::MAX - delta));
        for length in lengths {
            let bytes = header(length, padding);
            let overflow = overflow_expected(length, bytes.len());
            let mut reader = FrameReader::new();
            reader.push(&bytes);
            assert_huge(&mut reader, overflow);
            checked += 1;
        }
    }
    println!("usize_bits={} full_header_cases={checked}", usize::BITS);
}

#[test]
fn generated_huge_headers_at_every_two_way_split() {
    let mut checked = 0;
    for padding in [0, 7, 127] {
        let edge = usize::MAX - header(usize::MAX, padding).len();
        for length in [usize::MAX, edge - 1, edge, edge + 1] {
            let bytes = header(length, padding);
            for split in 0..=bytes.len() {
                let mut reader = FrameReader::new();
                reader.push(&bytes[..split]);
                assert_huge(&mut reader, split == bytes.len() && overflow_expected(length, bytes.len()));
                reader.push(&bytes[split..]);
                assert_huge(&mut reader, overflow_expected(length, bytes.len()));
                checked += 1;
            }
        }
    }
    println!("huge_header_split_cases={checked}");
}

#[test]
fn generated_valid_frames_at_every_two_way_byte_split() {
    let mut checked = 0;
    for (body, expected) in cases() {
        let bytes = wire(&body);
        assert_eq!(encode_frame(&body), bytes, "production writer changed");
        for split in 0..=bytes.len() {
            let mut reader = FrameReader::new();
            let mut got = Vec::new();
            reader.push(&bytes[..split]);
            drain(&mut reader, &mut got);
            assert_eq!(got.len(), usize::from(split == bytes.len()));
            reader.push(&bytes[split..]);
            drain(&mut reader, &mut got);
            assert_eq!(got, vec![Frame::Message(expected.clone())]);
            assert!(reader.buffer.is_empty());
            checked += 1;
        }
    }
    println!("valid_frame_split_cases={checked}");
}

#[test]
fn generated_multiple_frames_at_every_three_way_split() {
    let fixtures = cases();
    let bytes: Vec<u8> = fixtures.iter().flat_map(|(body, _)| wire(body)).collect();
    let expected: Vec<Frame> = fixtures.into_iter().map(|(_, value)| Frame::Message(value)).collect();
    let mut checked = 0;
    for first in 0..=bytes.len() {
        for second in first..=bytes.len() {
            let mut reader = FrameReader::new();
            let mut got = Vec::new();
            for chunk in [&bytes[..first], &bytes[first..second], &bytes[second..]] {
                reader.push(chunk);
                drain(&mut reader, &mut got);
            }
            assert_eq!(got, expected);
            assert!(reader.buffer.is_empty());
            checked += 1;
        }
    }
    println!("multi_frame_three_way_split_cases={checked}");
}

#[test]
fn generated_seeded_fragmentation_and_valid_then_overflow() {
    let fixtures = cases();
    let bytes: Vec<u8> = fixtures.iter().flat_map(|(body, _)| wire(body)).collect();
    let expected: Vec<Frame> = fixtures.into_iter().map(|(_, value)| Frame::Message(value)).collect();
    for seed in 0..128_u64 {
        let mut state = seed + 1;
        let mut at = 0;
        let mut reader = FrameReader::new();
        let mut got = Vec::new();
        while at < bytes.len() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let end = (at + (state % 31 + 1) as usize).min(bytes.len());
            reader.push(&bytes[at..end]);
            drain(&mut reader, &mut got);
            at = end;
        }
        assert_eq!(got, expected);
        let bad = header(usize::MAX, seed as usize);
        reader.push(&bad);
        reader.push(&wire("null"));
        assert_huge(&mut reader, true);
    }
    println!("seeded_fragmentation_cases=128");
}

#[test]
fn existing_header_errors_zero_body_and_last_duplicate_semantics() {
    for (bytes, expected) in [
        (b"X-Other: 1\r\n\r\n{}".to_vec(), "Header must provide a Content-Length property.\n{}".to_string()),
        (b"Content-Length: twelve\r\n\r\n{}".to_vec(), "Content-Length value must be a number. Got twelve".to_string()),
        (format!("Content-Length: {}0\r\n\r\n", usize::MAX).into_bytes(),
            format!("Content-Length value must be a number. Got {}0", usize::MAX)),
        (b"Content-Length: 0\r\n\r\n".to_vec(), "LSP message is not valid JSON".to_string()),
        (b"Content-Length: 1\r\n\r\n!".to_vec(), "LSP message is not valid JSON".to_string()),
    ] {
        let mut reader = FrameReader::new();
        reader.push(&bytes);
        assert_eq!(read(&mut reader).unwrap_err().to_string(), expected);
    }
    let mut reader = FrameReader::new();
    reader.push(format!("Content-Length: {}\r\ncontent-LENGTH: 4\r\n\r\nnull", usize::MAX).as_bytes());
    assert_eq!(read(&mut reader).unwrap(), Some(Frame::Message(Json::Null)));
    assert!(reader.buffer.is_empty());
    let mut reader = FrameReader::new();
    reader.push(format!("Content-Length: 4\r\ncontent-LENGTH: {}\r\n\r\nnull", usize::MAX).as_bytes());
    assert_huge(&mut reader, true);
}
'''


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def regular_path(path: Path) -> Path:
    absolute = path.absolute()
    for part in reversed((absolute, *absolute.parents)):
        info = part.lstat()
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
            raise ValueError("probe paths must not contain links/reparse points")
    if not absolute.is_relative_to(STORAGE):
        raise ValueError("probe outputs/dependency must remain below E:\\claudex\\test")
    return absolute


def prepare() -> tuple[Path, dict, dict[Path, bytes]]:
    temporary = regular_path(TEMPORARY)
    inputs = {ROOT / "rust/tools/lsp_tool.rs": b"", ROOT / "rust/tools/json_ordered.rs": b""}
    inputs = {path: path.read_bytes() for path in inputs}
    source = inputs[ROOT / "rust/tools/lsp_tool.rs"].decode("utf-8")
    if source.count(START) != 1 or source.count(END) != 1:
        raise AssertionError("production framing extraction anchors changed")
    framing = source[source.index(START):source.index(END)].rstrip()
    for anchor in ("pub enum Frame {", "pub struct FrameReader {", "impl FrameReader {",
                   "pub fn next_frame(", "fn find_subsequence("):
        if framing.count(anchor) != 1:
            raise AssertionError("production framing shape changed: " + anchor)
    output = Path(tempfile.mkdtemp(prefix="lsp-frame-probe-", dir=temporary))
    # Snapshot the real complete JSON implementation, not a replacement parser.
    (output / "json_ordered.rs").write_bytes(inputs[ROOT / "rust/tools/json_ordered.rs"])
    harness = ('#![allow(dead_code)]\nuse anyhow::{Context, Result, anyhow};\n'
               '#[path = "json_ordered.rs"]\nmod json_ordered;\nuse json_ordered::Json;\n\n'
               + framing + "\n" + TESTS)
    (output / "probe.rs").write_text(harness, encoding="utf-8")
    metadata = {"scope": "production FrameReader integer-overflow and finite framing regressions only",
                "status": "prepared_not_compiled_or_run", "output": str(output),
                "framing_sha256": digest(framing.encode()),
                "source_sha256": {str(path.relative_to(ROOT)): digest(data) for path, data in inputs.items()},
                "harness_sha256": digest((output / "probe.rs").read_bytes()),
                "probe_sha256": digest(Path(__file__).read_bytes()),
                "release_authorized": False, "profile": "standalone opt-level=0, NOT Cargo/Release"}
    return output, metadata, inputs


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--phase", choices=("prepare", "verify"), default="prepare")
    parser.add_argument("--anyhow-rlib", type=Path, help="explicit existing anyhow rlib under the test root")
    args = parser.parse_args()
    rustc = None
    rlib = None
    if args.phase == "verify":
        if args.anyhow_rlib is None:
            parser.error("verify requires --anyhow-rlib; this probe never builds dependencies")
        rlib = regular_path(args.anyhow_rlib)
        if not rlib.is_file() or rlib.suffix != ".rlib":
            parser.error("dependency must be an existing rlib")
        rustc = shutil.which("rustc")
        if rustc is None:
            parser.error("rustc must already be installed")
    output, metadata, inputs = prepare()
    metadata_path = output / "metadata.json"
    metadata_path.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    print(json.dumps(metadata, indent=2), flush=True)
    if args.phase == "prepare":
        return
    environment = os.environ.copy()
    environment.update({key: str(output) for key in ("TEMP", "TMP", "TMPDIR")})
    environment.update(RUSTUP_AUTO_INSTALL="0", RUSTUP_OFFLINE="1")
    rlib_hash = digest(rlib.read_bytes())
    metadata["dependency_sha256"] = rlib_hash
    metadata["runs"] = []
    try:
        for mode in ("yes", "no"):
            executable = output / ("probe-" + mode + (".exe" if os.name == "nt" else ""))
            command = [rustc, "--edition=2024", "--test", "--crate-name", "lsp_frame_probe",
                       "-C", "opt-level=0", "-C", "debuginfo=0", "-C", "overflow-checks=" + mode,
                       "--extern", "anyhow=" + str(rlib), str(output / "probe.rs"), "-o", str(executable)]
            run = {"overflow_checks": mode, "compile_command": command}
            metadata["runs"].append(run)
            compiled = subprocess.run(command, cwd=output, env=environment, stdout=subprocess.PIPE,
                                      stderr=subprocess.STDOUT, text=True, timeout=120)
            (output / ("compile-" + mode + ".log")).write_text(compiled.stdout, encoding="utf-8")
            print(compiled.stdout, end="", flush=True)
            run["compile_exit_code"] = compiled.returncode
            if compiled.returncode:
                raise RuntimeError("standalone compilation failed; no dependency rebuild attempted")
            tested = subprocess.run([str(executable), "--test-threads=1", "--nocapture"],
                                    cwd=output, env=environment, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, text=True, timeout=120)
            (output / ("results-" + mode + ".log")).write_text(tested.stdout, encoding="utf-8")
            print(tested.stdout, end="", flush=True)
            run["test_exit_code"] = tested.returncode
            if tested.returncode:
                raise RuntimeError("production FrameReader regression failed")
        metadata["status"] = "passed_finite_frame_tests_both_overflow_check_modes"
    finally:
        metadata["source_hashes_unchanged"] = all(path.read_bytes() == data for path, data in inputs.items())
        metadata["dependency_hash_unchanged"] = digest(rlib.read_bytes()) == rlib_hash
        metadata_path.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    if not metadata["source_hashes_unchanged"] or not metadata["dependency_hash_unchanged"]:
        raise RuntimeError("source/dependency changed during verification")
    print("Evidence retained: " + str(output))


if __name__ == "__main__":
    main()
