#![cfg(windows)]

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};

fn output_text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn conpty_capture_returns_a_persistent_loader_failure_after_one_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let program = r#"
import sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import pty_run

root = Path(sys.argv[2])
attempts = root / 'attempts'
status = root / 'status'
# Exit explicitly so the fixture exercises the status without a Windows fault.
child = '''import ctypes, sys
with open(sys.argv[1], 'a') as f:
    print(ctypes.windll.kernel32.GetErrorMode(), file=f)
ctypes.windll.kernel32.ExitProcess(0xC0000142)'''
code = pty_run.run([sys.executable, '-I', '-B', '-c', child, str(attempts)],
                   root / 'console', status, timeout_s=10, cwd=str(root), kill_on_timeout=True)
assert code == int(status.read_text()) == pty_run.STATUS_DLL_INIT_FAILED, code
modes = [int(line) for line in attempts.read_text().splitlines()]
assert len(modes) == 2 and all(mode & 3 == 3 for mode in modes), modes
"#;
    let output = Command::new("python.exe")
        .args(["-I", "-B", "-c", program])
        .arg(tests)
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
}

#[test]
fn windows_test_runner_selects_targets_and_returns_cargo_failures() {
    let storage = Path::new(r"E:\claudex\workspace-runner-tests");
    assert!(storage.is_absolute() && storage.starts_with(r"E:\claudex"));
    fs::create_dir_all(&storage).unwrap();
    let tmp = tempfile::tempdir_in(storage).unwrap();
    assert!(tmp.path().is_absolute() && tmp.path().starts_with(storage));
    let root = tmp.path().join("checkout with spaces");
    let outside = tmp.path().join("outside the checkout");
    let scripts = root.join("scripts");
    for dir in [&scripts, &root.join("src"), &root.join("tests"), &outside] {
        fs::create_dir_all(dir).unwrap();
    }
    let script = scripts.join("test.bat");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/test.bat"),
        &script,
    )
    .unwrap();
    // The fixture is a separate checkout. Give its copied wrapper private
    // storage/locks so a test run launched by the outer wrapper can recurse.
    let wrapper =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/workspace.ps1"))
            .unwrap();
    let storage_anchor = "$storageRoot = 'E:\\claudex'";
    assert_eq!(wrapper.matches(storage_anchor).count(), 1);
    let fixture_storage = format!(
        "$storageRoot = '{}'",
        tmp.path().display().to_string().replace('\'', "''")
    );
    fs::write(
        scripts.join("workspace.ps1"),
        wrapper.replace(storage_anchor, &fixture_storage),
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"codeness\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {}
#[test] fn unit_probe() { println!("uncaptured unit output"); }
#[test] fn other_unit() {}"#,
    )
    .unwrap();
    fs::write(
        root.join("tests/first.rs"),
        r#"#[test] fn first_integration() {
    assert!(std::env::var_os("CODENESS_RUNNER_PROBE_FAIL").is_none(), "intentional fixture failure");
}"#,
    )
    .unwrap();
    fs::write(
        root.join("tests/second.rs"),
        "#[test] fn second_integration() {}\n",
    )
    .unwrap();
    let lock = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(lock.status.success(), "{}", output_text(&lock));

    let run = |args: &str, fail: bool| {
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(&outside)
            .args(["/D", "/V:OFF", "/C"])
            .raw_arg(format!(r#"call "%CODENESS_RUNNER_SCRIPT%" {args}"#))
            .env("CODENESS_RUNNER_SCRIPT", &script)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_TARGET_DIR", tmp.path().join("build output"))
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("CODENESS_RUNNER_PROBE_FAIL");
        if fail {
            cmd.env("CODENESS_RUNNER_PROBE_FAIL", "1");
        }
        cmd.output().unwrap()
    };
    let probes = [
        "unit_probe",
        "other_unit",
        "first_integration",
        "second_integration",
    ];
    for (args, wanted) in [
        ("", [true, true, true, true]),
        ("all", [true, true, true, true]),
        ("unit", [true, true, false, false]),
        ("unit unit_probe", [true, false, false, false]),
        ("integration", [false, false, true, true]),
        ("integration second", [false, false, false, true]),
        ("specific first_integration", [false, false, true, false]),
        ("verbose", [true, true, true, true]),
        ("nocapture", [true, true, true, true]),
    ] {
        let output = run(args, false);
        let text = output_text(&output);
        assert!(output.status.success(), "{args:?}: {text}");
        for (name, included) in probes.into_iter().zip(wanted) {
            assert_eq!(
                text.contains(&format!("test {name} ...")),
                included,
                "{args:?}: {text}"
            );
        }
        if matches!(args, "verbose" | "nocapture") {
            assert!(text.contains("uncaptured unit output"), "{args:?}: {text}");
        }
    }
    let failed = run("integration first", true);
    assert_eq!(failed.status.code(), Some(101), "{}", output_text(&failed));
    assert!(output_text(&failed).contains("intentional fixture failure"));
    for args in [
        "specific",
        "unknown",
        "all extra",
        "integration first extra",
    ] {
        let bad = run(args, false);
        assert_eq!(
            bad.status.code(),
            Some(2),
            "{args:?}: {}",
            output_text(&bad)
        );
    }
    let help = run("--help", false);
    assert!(help.status.success() && output_text(&help).contains("integration [target]"));
}
