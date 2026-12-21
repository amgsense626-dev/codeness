"""Development-only, std-only regression/measurement of the real Rust extractor.

Run: python -B tests/resource_mentions_probe.py --phase before-or-after
No Cargo, release profile, packages, network, credentials, or repository outputs.
All generated sources, fixtures, executables and evidence stay under --tmp-root.
The current production function and its pure dependencies are extracted verbatim;
the oracle below is the pre-optimization Rust implementation, not a rewritten port.
Node independently exercises the original JS regex's ASCII word-boundary semantics.
The pre-existing first-colon rejection is pinned, NOT repaired by this optimization.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
BASELINE = r"""
pub fn extract_mcp_resource_mentions(content: &str) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '@' || !mention_start_ok(&chars, index) {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < chars.len() && !is_js_whitespace(chars[end]) {
            end += 1;
        }
        let mut matched: Option<usize> = None;
        let mut candidate = end;
        while candidate > index + 1 {
            if js_word_boundary_at(&chars, candidate)
                && resource_colon_ok(&chars[index + 1..candidate])
            {
                matched = Some(candidate);
                break;
            }
            candidate -= 1;
        }
        match matched {
            Some(end) => {
                out.push(chars[index + 1..end].iter().collect());
                index = end;
            }
            None => index += 1,
        }
    }
    uniq(out)
}

fn resource_colon_ok(body: &[char]) -> bool {
    match body.iter().position(|c| *c == ':') {
        Some(colon) => colon > 0 && colon + 1 < body.len(),
        None => false,
    }
}
"""

NODE_FIXTURES = r"""
const fs = require('node:fs');
const fd = fs.openSync(process.argv[2], 'wx');
let count = 0, pending = '';
function emit(input) {
  const mentions = [...new Set([...input.matchAll(/(^|\s)@([^\s]+:[^\s]+)\b/g)].map(m => m[2]))];
  const hex = value => Buffer.from(value, 'utf8').toString('hex');
  pending += hex(input) + '\t' + mentions.map(hex).join(',') + '\n';
  count++;
  if (pending.length >= 65536) { fs.writeSync(fd, pending); pending = ''; }
}
function exhaustive(alphabet, max) {
  function visit(input, remaining) {
    emit(input);
    if (remaining) for (const ch of alphabet) visit(input + ch, remaining - 1);
  }
  visit('', max);
}
exhaustive(['@', ':', 'a', '_', '-', ' '], 6);
exhaustive(['@', ':', 'a', '汉', '🙂', '\u00a0', '\u200b', '\u0085'], 5);
const spaces = ['\t', '\n', '\v', '\f', '\r', ' ', '\u00a0', '\u1680',
  ...Array.from({length: 11}, (_, i) => String.fromCharCode(0x2000 + i)),
  '\u2028', '\u2029', '\u202f', '\u205f', '\u3000', '\ufeff', '\u0085', '\u200b'];
const words = ['a', '0', '_', 'é', '汉', '🙂', 'e\u0301', 'K', 'ſ', '-', ':', '@', '!', ''];
for (const space of spaces) for (const left of words) for (const right of words) {
  emit(left + space + '@srv:' + right + '!');
  emit('@srv:' + left + space + '@next:' + right);
}
for (const input of ['', '@srv:', '@:uri', '@:a:b', '@::a', '@srv:uri:with:colons',
  '@srv:a @next:b @srv:a', '@srv:a-🙂', '@srv:🙂a🙂', '@srv:a@next:b',
  'x@srv:a', '🙂@srv:a', '@srv:e\u0301', '@srv:\u0301a', '@a:b\r\n@c:d']) emit(input);
let state = 0x6a09e667;
function next() { state ^= state << 13; state ^= state >>> 17; state ^= state << 5; return state >>> 0; }
const atoms = ['@', ':', 'a', '_', '-', ' ', '\n', '汉', '🙂', '\u00a0', '\u200b',
  '\u0085', '\ufeff', 'é', '\u0301', 'K', 'ſ', '@srv:', '@:a:b', '@srv:a'];
for (let i = 0; i < 25000; i++) {
  let input = '';
  const length = next() % 40;
  for (let j = 0; j < length; j++) input += atoms[next() % atoms.length];
  emit(input);
}
if (pending) fs.writeSync(fd, pending);
fs.closeSync(fd);
console.log(JSON.stringify({native_regex_cases: count, node: process.version}));
"""

RUST_PROBE = r"""
use std::collections::HashSet;
use std::hint::black_box;
use std::time::{Duration, Instant};
__DEPENDENCIES__
mod baseline { use super::*; __BASELINE__ }
mod production { use super::*; __PRODUCTION__ }
#[derive(Debug, Default)]
struct Work { outer: u64, run: u64, boundary: u64, colon: u64 }
fn counted_boundary_at(chars: &[char], at: usize, work: &mut Work) -> bool {
    work.boundary += 1;
    js_word_boundary_at(chars, at)
}
fn counted_colon(ch: char, work: &mut Work) -> bool {
    work.colon += 1;
    ch == ':'
}
mod counted_baseline { use super::*; __COUNTED_BASELINE__ }
mod counted_production { use super::*; __COUNTED_PRODUCTION__ }

fn check(input: &str) {
    assert_eq!(production::extract_mcp_resource_mentions(input),
        baseline::extract_mcp_resource_mentions(input), "input={input:?}");
}
fn exhaustive(alphabet: &[char], max: usize) -> u64 {
    fn visit(input: &mut String, alphabet: &[char], remaining: usize, count: &mut u64) {
        check(input);
        *count += 1;
        if remaining > 0 {
            for &ch in alphabet {
                let old_len = input.len();
                input.push(ch);
                visit(input, alphabet, remaining - 1, count);
                input.truncate(old_len);
            }
        }
    }
    let mut count = 0;
    visit(&mut String::new(), alphabet, max, &mut count);
    count
}
fn unhex(value: &str) -> String {
    assert_eq!(value.len() % 2, 0);
    let bytes: Vec<u8> = (0..value.len()).step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).unwrap()).collect();
    String::from_utf8(bytes).unwrap()
}
fn native_regex(path: &str) {
    let data = std::fs::read_to_string(path).unwrap();
    let mut count = 0;
    let mut compatibility_differences = 0;
    for line in data.lines() {
        let (input, expected) = line.split_once('\t').unwrap();
        let input = unhex(input);
        let expected: Vec<String> = if expected.is_empty() { Vec::new() }
            else { expected.split(',').map(unhex).collect() };
        let old = baseline::extract_mcp_resource_mentions(&input);
        let actual = production::extract_mcp_resource_mentions(&input);
        assert_eq!(actual, old, "baseline mismatch: {input:?}");
        // The existing implementation rejects an entire run if its FIRST colon
        // has no left neighbour, even when JS can use a later colon. Preserve it.
        let compatible: Vec<String> = expected.iter()
            .filter(|mention| !mention.starts_with(':')).cloned().collect();
        assert_eq!(actual, compatible, "JS boundary mismatch: {input:?}");
        compatibility_differences += u64::from(old != expected);
        count += 1;
    }
    assert!(count > 100_000);
    assert!(compatibility_differences > 0);
    println!("NATIVE_REGEX cases={count} preserved_first_colon_differences={compatibility_differences}");
}
fn measured(operation: impl FnOnce() -> Vec<String>, expected: &[String]) -> Duration {
    let start = Instant::now();
    let result = black_box(operation());
    let elapsed = start.elapsed();
    assert_eq!(result, expected);
    black_box(result);
    elapsed
}
fn benchmark(name: &str, input: &str, samples: usize) {
    let expected = baseline::extract_mcp_resource_mentions(input);
    check(input);
    black_box(baseline::extract_mcp_resource_mentions(black_box(input)));
    black_box(production::extract_mcp_resource_mentions(black_box(input)));
    let mut old = Vec::new();
    let mut new = Vec::new();
    for index in 0..samples {
        let mut measure_old = || old.push(measured(
            || baseline::extract_mcp_resource_mentions(black_box(input)), &expected));
        let mut measure_new = || new.push(measured(
            || production::extract_mcp_resource_mentions(black_box(input)), &expected));
        if index % 2 == 0 { measure_old(); measure_new(); }
        else { measure_new(); measure_old(); }
    }
    old.sort_unstable(); new.sort_unstable();
    let mut old_work = Work::default();
    let mut new_work = Work::default();
    assert_eq!(counted_baseline::extract_mcp_resource_mentions(input, &mut old_work), expected);
    assert_eq!(counted_production::extract_mcp_resource_mentions(input, &mut new_work), expected);
    println!("BENCH name={name} bytes={} chars={} samples={samples} old_median_ns={} old_min_ns={} old_max_ns={} new_median_ns={} new_min_ns={} new_max_ns={}",
        input.len(), input.chars().count(), old[samples/2].as_nanos(), old[0].as_nanos(), old[samples-1].as_nanos(),
        new[samples/2].as_nanos(), new[0].as_nanos(), new[samples-1].as_nanos());
    println!("WORK name={name} old={old_work:?} new={new_work:?}");
    if name.starts_with("no_colon_") {
        let pairs = (input.len() - 1) as u64 / 2;
        assert_eq!(old_work.colon, pairs * (2 * pairs - 1));
        assert_eq!(old_work.run, pairs * 2);
        assert_eq!(old_work.boundary, pairs * 2);
        if __OPTIMIZED__ {
            assert_eq!(new_work.colon, pairs * 2);
        }
    }
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let samples: usize = args[2].parse().unwrap();
    let max_pairs: usize = args[3].parse().unwrap();
    let ascii = exhaustive(&['@', ':', 'a', '_', '-', ' '], 7);
    let unicode = exhaustive(&['@', ':', 'a', '汉', '🙂', '\u{a0}', '\u{200b}', '\u{85}'], 6);
    println!("EXHAUSTIVE ascii={ascii} unicode={unicode} total={}", ascii + unicode);
    native_regex(&args[1]);
    assert_eq!(production::extract_mcp_resource_mentions("@:a:b"), Vec::<String>::new());
    assert_eq!(production::extract_mcp_resource_mentions("@srv:a @next:b @srv:a"), ["srv:a", "next:b"]);
    // Counters are generated from the same source bodies and checked against the
    // uninstrumented outputs across short inputs, not only on the timed fixture.
    for input in ["", "@", "@srv:a", "@srv:", "@:a:b", "@a:b🙂 @c:汉a-", "x@a:b", "@a:b\u{a0}@c:d"] {
        let old = baseline::extract_mcp_resource_mentions(input);
        assert_eq!(counted_baseline::extract_mcp_resource_mentions(input, &mut Work::default()), old);
        assert_eq!(counted_production::extract_mcp_resource_mentions(input, &mut Work::default()), old);
    }
    let mut pairs = 256;
    while pairs <= max_pairs {
        benchmark(&format!("no_colon_{pairs}"), &format!("@{}", "a-".repeat(pairs)), samples);
        pairs *= 2;
    }
    benchmark("colon_at_tail_1024", &format!("@{}:!", "a-".repeat(1024)), samples);
    benchmark("valid_ascii_4096", &format!("@srv:{}a!", "a-".repeat(4096)), samples);
    benchmark("valid_unicode_1024", &format!("@srv:{}a!", "汉🙂-a".repeat(1024)), samples);
    benchmark("valid_mentions_1000", &"@srv:path ".repeat(1000), samples);
    println!("PASS production/baseline equality; native regex boundaries; deterministic work assertions");
}
"""


def function(source: str, name: str) -> str:
    # These pure top-level functions end at the next unindented closing brace.
    # Fail closed if a later refactor changes their shape or dependencies.
    start = re.search(rf"(?m)^(?:pub )?fn {re.escape(name)}(?:[<(])", source)
    if start is None:
        raise AssertionError(f"production function missing: {name}")
    end = re.search(r"(?m)^}\s*$", source[start.start():])
    if end is None:
        raise AssertionError(f"production function end missing: {name}")
    return source[start.start(): start.start() + end.end()].strip()


def replace_once(source: str, old: str, new: str) -> str:
    if source.count(old) != 1:
        raise AssertionError(f"instrumentation anchor changed: {old!r}")
    return source.replace(old, new, 1)


def instrument(source: str) -> str:
    source = replace_once(source, "content: &str) -> Vec<String>",
                          "content: &str, work: &mut Work) -> Vec<String>")
    source = replace_once(source, "while index < chars.len() {",
                          "while index < chars.len() { work.outer += 1;")
    source = replace_once(source, "while end < chars.len() && !is_js_whitespace(chars[end]) {",
                          "while end < chars.len() && !is_js_whitespace(chars[end]) { work.run += 1;")
    source = replace_once(source, "js_word_boundary_at(&chars, candidate)",
                          "counted_boundary_at(&chars, candidate, work)")
    if "fn resource_colon_ok(" in source:
        source = replace_once(source, "resource_colon_ok(&chars[index + 1..candidate])",
                              "resource_colon_ok(&chars[index + 1..candidate], work)")
        source = replace_once(source, "fn resource_colon_ok(body: &[char])",
                              "fn resource_colon_ok(body: &[char], work: &mut Work)")
        source = replace_once(source, "*c == ':'", "counted_colon(*c, work)")
    else:
        source = replace_once(source, "*c == ':'", "counted_colon(*c, work)")
    return source


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tmp-root", type=Path, default=Path(r"E:\claudex\test\tmp"))
    parser.add_argument("--phase", default="probe")
    parser.add_argument("--samples", type=int, default=7)
    parser.add_argument("--max-pairs", type=int, default=4096)
    args = parser.parse_args()
    if args.samples < 3 or args.samples % 2 == 0 or not 256 <= args.max_pairs <= 4096:
        parser.error("use odd --samples >= 3 and 256 <= --max-pairs <= 4096")
    rustc = shutil.which("rustc")
    node = shutil.which("node")
    if rustc is None or node is None:
        raise SystemExit("rustc and Node must already be installed; nothing is installed by this probe")
    if not args.tmp_root.is_dir():
        raise SystemExit(f"approved temporary directory must already exist: {args.tmp_root}")
    output = Path(tempfile.mkdtemp(prefix="agent6-resource-", dir=args.tmp_root))
    # Keep compiler/linker temporaries here as well, without changing any Cargo
    # target/cache configuration or inspecting authentication environment values.
    for key in ("TEMP", "TMP", "TMPDIR"):
        os.environ[key] = str(output)
    source = (ROOT / "rust/attachments.rs").read_text(encoding="utf-8")
    dependencies = "\n\n".join(function(source, name) for name in (
        "is_js_whitespace", "is_js_word", "uniq", "mention_start_ok", "js_word_boundary_at"))
    production = function(source, "extract_mcp_resource_mentions")
    optimized = "resource_colon_ok(" not in production
    if not optimized:
        production += "\n\n" + function(source, "resource_colon_ok")
    rust = RUST_PROBE
    replacements = {
        "__DEPENDENCIES__": dependencies,
        "__BASELINE__": BASELINE,
        "__PRODUCTION__": production,
        "__COUNTED_BASELINE__": instrument(BASELINE),
        "__COUNTED_PRODUCTION__": instrument(production),
        "__OPTIMIZED__": str(optimized).lower(),
    }
    for anchor, replacement in replacements.items():
        rust = replace_once(rust, anchor, replacement)
    rust_path = output / "probe.rs"
    js_path = output / "native-regex.cjs"
    fixture = output / "native-regex.tsv"
    executable = output / ("probe.exe" if os.name == "nt" else "probe")
    rust_path.write_text(rust, encoding="utf-8")
    js_path.write_text(NODE_FIXTURES, encoding="utf-8")
    compile_command = [rustc, "--edition=2024", "--crate-name", "resource_mentions_probe",
                       "-C", "opt-level=0", "-C", "debuginfo=0", str(rust_path), "-o", str(executable)]
    metadata = {
        "phase": args.phase, "optimized": optimized, "output": str(output),
        "rustc": subprocess.check_output([rustc, "--version"], text=True).strip(),
        "compile_command": compile_command, "profile": "standalone unoptimized; NOT Cargo/Release",
        "production_sha256": hashlib.sha256(production.encode()).hexdigest(),
        "baseline_sha256": hashlib.sha256(BASELINE.encode()).hexdigest(),
        "dependencies_sha256": hashlib.sha256(dependencies.encode()).hexdigest(),
    }
    (output / "metadata.json").write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    print(json.dumps(metadata, indent=2), flush=True)
    subprocess.run(compile_command, cwd=output, check=True)
    native = subprocess.check_output([node, str(js_path), str(fixture)], cwd=output, text=True)
    print(native, end="", flush=True)
    with (output / "results.txt").open("w", encoding="utf-8") as evidence:
        evidence.write(native)
        evidence.flush()
        process = subprocess.Popen([str(executable), str(fixture), str(args.samples), str(args.max_pairs)],
                                   cwd=output, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        assert process.stdout is not None
        for line in process.stdout:
            print(line, end="", flush=True)
            evidence.write(line)
            evidence.flush()
        if process.wait() != 0:
            raise SystemExit(f"probe FAILED; evidence retained in {output}")
    print(f"Evidence retained: {output}")


if __name__ == "__main__":
    main()
