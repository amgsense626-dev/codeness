use super::pty::{PtySession, PtySize, build_env_block, spawn_and_collect};
use std::{
    env, fs, io,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
#[test]
fn spawn_and_collect_cmd_echo_reports_controlled_lifecycle() {
    let size = PtySize::new(80, 24).expect("valid ConPTY size");
    let output = spawn_and_collect(
        r#"cmd.exe /D /S /C "echo pty-lifecycle-probe""#,
        Path::new(""),
        size,
        None,
        Duration::from_secs(10),
    )
    .expect("collect cmd.exe ConPTY output");

    assert_eq!(output.exit_code, 0, "cmd.exe should exit successfully");
    assert!(output.process_id > 0, "ConPTY child should report a PID");
    assert_eq!(output.size, size, "ConPTY should retain the requested size");
    assert!(
        !output.output_truncated,
        "probe output should fit in the capture"
    );
    assert!(
        output
            .bytes
            .windows(b"pty-lifecycle-probe\r\n".len())
            .any(|window| window == b"pty-lifecycle-probe\r\n"),
        "ConPTY output should contain the probe line: {:?}",
        String::from_utf8_lossy(&output.bytes),
    );
}

#[test]
fn dropping_pty_session_terminates_descendant_processes() {
    let temp = tempfile::tempdir().expect("create PTY test directory");
    let descendant_script = temp.path().join("descendant.ps1");
    let launcher_script = temp.path().join("launcher.ps1");
    let launcher_pid_file = temp.path().join("launcher.pid");
    let pid_file = temp.path().join("descendant.pid");
    fs::write(&descendant_script, "Start-Sleep -Seconds 60\n").expect("write descendant script");
    fs::write(
        &launcher_script,
        format!(
            "$ErrorActionPreference = 'Stop'\n\
             $descendant = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') \
                 -ArgumentList @('-NoProfile', '-File', '{}') -PassThru\n\
             [IO.File]::WriteAllText('{}', [string]$descendant.Id)\n\
             [IO.File]::WriteAllText('{}', [string]$PID)\n\
             Start-Sleep -Seconds 60\n",
            powershell_literal_path(&descendant_script),
            powershell_literal_path(&pid_file),
            powershell_literal_path(&launcher_pid_file),
        ),
    )
    .expect("write launcher script");

    let command_line = format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {}",
        crate::windows_process::quote_argument(&launcher_script.to_string_lossy())
    );
    let session = PtySession::spawn(&command_line, Path::new(""), PtySize::default_size())
        .expect("spawn PTY PowerShell launcher");

    let deadline = Instant::now() + Duration::from_secs(10);
    let descendant_pid = loop {
        if let Ok(contents) = fs::read_to_string(&pid_file)
            && let Ok(pid) = contents.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "launcher did not record the descendant PID"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let launcher_pid = loop {
        if let Ok(contents) = fs::read_to_string(&launcher_pid_file)
            && let Ok(pid) = contents.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "launcher did not record its PID");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        crate::windows_process::presence(launcher_pid).expect("query launcher process"),
        "launcher should still be running before the PTY session is dropped"
    );
    assert!(
        crate::windows_process::presence(descendant_pid).expect("query descendant process"),
        "descendant should still be running before the PTY session is dropped"
    );

    drop(session);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let launcher = crate::windows_process::presence(launcher_pid);
        let descendant = crate::windows_process::presence(descendant_pid);
        if matches!(launcher, Ok(false)) && matches!(descendant, Ok(false)) {
            break;
        }
        if Instant::now() >= deadline {
            let _ = Command::new("taskkill")
                .args(["/PID", &launcher_pid.to_string(), "/T", "/F"])
                .status();
            let _ = Command::new("taskkill")
                .args(["/PID", &descendant_pid.to_string(), "/T", "/F"])
                .status();
            panic!(
                "PTY process tree survived PtySession::drop: launcher {launcher:?}, descendant {descendant:?}"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn read_until_exit_timeout_terminates_the_child_process() {
    let command_line =
        "powershell.exe -NoLogo -NoProfile -NonInteractive -Command Start-Sleep -Seconds 30";
    let mut session = PtySession::spawn(command_line, Path::new(""), PtySize::default_size())
        .expect("spawn a child that remains alive beyond the test deadline");
    let process_id = session.process_id();

    let started = Instant::now();
    let error = session
        .read_until_exit(Duration::from_millis(200))
        .expect_err("a sleeping child should exceed the read deadline");
    assert!(error.to_string().contains("pty session timed out"));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "read_until_exit should report the configured deadline promptly"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while crate::windows_process::presence(process_id).unwrap_or(true) {
        assert!(
            Instant::now() < deadline,
            "read_until_exit timeout should terminate the child process"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn spawn_with_env_rejects_malformed_block_and_accepts_valid_block() {
    let invalid: Vec<u16> = "CODENESS_BAD=1\0".encode_utf16().collect();
    let err = match PtySession::spawn_with_env(
        r#"cmd.exe /D /S /C "echo should-not-spawn""#,
        Path::new(""),
        PtySize::default_size(),
        Some(&invalid),
    ) {
        Ok(_) => panic!("malformed UTF-16 env block must fail closed"),
        Err(err) => err,
    };
    let io_err = err
        .root_cause()
        .downcast_ref::<io::Error>()
        .expect("invalid env block should preserve io::Error root cause");
    assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput);

    let system_root = env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let pairs = vec![
        ("SystemRoot".to_string(), system_root.clone()),
        (
            "PATH".to_string(),
            format!(r"{system_root}\System32;{system_root}"),
        ),
        (
            "CODENESS_PTY_ENV_PROBE".to_string(),
            "pty-env-verified".to_string(),
        ),
    ];
    let env_block = build_env_block(&pairs).expect("build valid UTF-16 env block");
    let mut session = PtySession::spawn_with_env(
        r#"cmd.exe /D /S /C "echo %CODENESS_PTY_ENV_PROBE%""#,
        Path::new(""),
        PtySize::new(80, 24).expect("valid ConPTY size"),
        Some(&env_block),
    )
    .expect("spawn cmd.exe with validated UTF-16 env block");
    let (bytes, exit_code) = session
        .read_until_exit(Duration::from_secs(10))
        .expect("collect cmd.exe env probe output");
    assert_eq!(exit_code, 0, "cmd.exe env probe should exit cleanly");
    assert!(
        bytes
            .windows(b"pty-env-verified".len())
            .any(|window| window == b"pty-env-verified"),
        "ConPTY output should contain custom env value: {:?}",
        String::from_utf8_lossy(&bytes),
    );
}

fn powershell_literal_path(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}
