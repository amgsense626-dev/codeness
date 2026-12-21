use super::{JobHandle, get_process_memory, identity};
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn assigned_suspended_helper_resumes_and_exits() {
    let job = JobHandle::create().expect("create job");
    let mut command = Command::new("cmd.exe");
    command.args(["/c", "exit", "23"]);

    let mut child = job
        .spawn_helper(&mut command)
        .expect("assign and resume suspended helper");
    let status = child.wait().expect("wait for helper");

    assert_eq!(status.code(), Some(23));
}

#[test]
fn suspended_helper_timeout_can_be_reaped_by_its_job() {
    let job = JobHandle::create().expect("create job");
    let mut command = Command::new("cmd.exe");
    command.args(["/c", "ping -n 30 127.0.0.1 >nul"]);

    let mut child = job
        .spawn_helper(&mut command)
        .expect("assign and resume suspended helper");
    let deadline = Instant::now() + Duration::from_millis(50);
    while child.try_wait().expect("poll helper").is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        child
            .try_wait()
            .expect("confirm helper remains active")
            .is_none()
    );

    job.terminate(1).expect("terminate helper job");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().expect("poll terminated helper").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "job termination did not stop helper"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn identity_is_stable_for_current_process_and_none_for_invalid_or_exited_pid() {
    let pid = std::process::id();
    let first = identity(pid)
        .expect("query current process identity")
        .expect("current process should have an identity");
    assert!(!first.is_empty());
    assert!(
        first
            .parse::<u64>()
            .expect("identity should be FILETIME ticks")
            > 0
    );

    let second = identity(pid)
        .expect("re-query current process identity")
        .expect("current process identity should remain available");
    assert_eq!(first, second);

    assert_eq!(identity(0).expect("pid 0 should not fail"), None);
    assert_eq!(
        identity(u32::MAX).expect("out-of-range pid should not fail"),
        None
    );

    let job = JobHandle::create().expect("create job");
    let mut command = Command::new("cmd.exe");
    command.args(["/c", "exit", "0"]);
    let mut child = job
        .spawn_helper(&mut command)
        .expect("spawn short-lived helper");
    let status = child.wait().expect("wait for helper");
    assert!(status.success());

    // Keep `child` alive so Windows retains its process object and cannot
    // reuse the PID before we verify that a terminated process returns None.
    assert_eq!(
        identity(child.id()).expect("query terminated helper identity"),
        None
    );
    drop(child);
}

#[test]
fn get_process_memory_reports_positive_working_set() {
    let bytes = get_process_memory().expect("query current process working set");
    assert!(bytes > 0, "live process working set should be non-zero");
}
