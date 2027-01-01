mod common;
use common::*;
use std::fs;
use std::process::Command;

fn supervisor(dir: &TempDir, hook: &str) -> Command {
    with_idle(dir, hook, "0.25")
}

fn with_idle(dir: &TempDir, hook: &str, idle: &str) -> Command {
    let mut command = caim();
    command.current_dir(&dir.0).args([
        "run",
        "--idle",
        idle,
        "--output",
        "out",
        "--outcome",
        "result",
        "--step",
        "TERM:0.5",
        "--step",
        "KILL:5",
        "--on-stall",
        hook,
    ]);
    command
}

fn contents(dir: &TempDir, file: &str) -> String {
    fs::read_to_string(dir.path(file)).unwrap()
}

fn ready(dir: &TempDir, file: &str) {
    let (code, text) = run(caim().args(["written", &dir.text(file), "5"]));
    assert_eq!(code, 0, "{text}");
}

#[test]
fn a_stall_hook_runs_once_with_the_live_sleep_pid_before_term() {
    let dir = TempDir::new();
    let hook = r#"kill -0 "$CAIM_PID" && echo "$CAIM_PID" >> sampled; echo diagnostic"#;
    let output = supervisor(&dir, hook).env("CAIM_PID", "wrong").args(["--", "sleep", "30"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(124), "{stdout}{stderr}");
    let pid = stdout.lines().next().unwrap().strip_prefix("[run] pid ").unwrap();
    assert_eq!(contents(&dir, "sampled"), format!("{pid}\n"));
    assert!(!alive(pid.parse().unwrap()));
    assert!(stdout.contains("[stop] TERM") && !stdout.contains("diagnostic"), "{stdout}");
    assert!(stderr.contains("diagnostic"), "{stderr}");
    assert_eq!(contents(&dir, "out"), "");
    assert_eq!(contents(&dir, "result"), "stall status=143\n");
}

#[test]
fn the_hook_can_wait_for_a_usr1_diagnostic_before_term() {
    let dir = TempDir::new();
    fs::write(dir.path("received"), "").unwrap();
    let target = r#"
        trap 'echo USR1 >> events; echo ready > received' USR1
        trap 'echo TERM >> events; exit 0' TERM
        sleep 30 &
        worker=$!
        while kill -0 "$worker" 2>/dev/null; do wait "$worker"; done
    "#;
    let hook = r#"kill -USR1 "$CAIM_PID" && "$CAIM" written received 5 && echo sampled >> events"#;
    let (status, output) =
        run(supervisor(&dir, hook).env("CAIM", env!("CARGO_BIN_EXE_caim")).args(["--", "sh", "-c", target]));
    assert_eq!(status, 124, "{output}");
    assert_eq!(contents(&dir, "events"), "USR1\nsampled\nTERM\n", "{output}");
    assert_eq!(contents(&dir, "result"), "stall status=0\n");
}

#[test]
fn the_target_exiting_during_diagnostics_does_not_cut_them_short() {
    let dir = TempDir::new();
    let hook = r#"kill -TERM "$CAIM_PID" && "$CAIM" exit "$CAIM_PID" 5 && echo finished > sampled"#;
    let (status, output) =
        run(supervisor(&dir, hook).env("CAIM", env!("CARGO_BIN_EXE_caim")).args(["--", "sleep", "30"]));
    assert_eq!(status, 124, "{output}");
    assert_eq!(contents(&dir, "sampled"), "finished\n");
    assert!(!output.contains("[on_stall]"), "{output}");
    assert_eq!(contents(&dir, "result"), "stall status=143\n");
}

#[test]
fn completed_diagnostics_leave_no_background_workers_or_open_input() {
    let dir = TempDir::new();
    let hook = r#"if read line; then exit 8; fi; sleep 30 & echo $! > worker"#;
    fs::write(dir.path("input"), "for the supervisor\n").unwrap();
    let output = supervisor(&dir, hook)
        .args(["--", "sleep", "30"])
        .stdin(fs::File::open(dir.path("input")).unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(124), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("[on_stall]"), "{output:?}");
    assert_eq!(run(caim().args(["exit", contents(&dir, "worker").trim(), "5"])).0, 0);
    assert_eq!(contents(&dir, "result"), "stall status=143\n");
}

#[test]
fn diagnostic_failure_keeps_the_original_stop_steps_and_verdict() {
    let dir = TempDir::new();
    let (status, output) =
        run(supervisor(&dir, "echo sample >> calls; exit 7").args(["--", "sh", "-c", "trap '' TERM; exec sleep 30"]));
    assert_eq!(status, 124, "{output}");
    assert!(output.contains("on_stall") && output.contains("exit 7"), "{output}");
    assert!(output.contains("[stop] TERM") && output.contains("[stop] KILL"), "{output}");
    assert_eq!(contents(&dir, "calls"), "sample\n");
    assert_eq!(contents(&dir, "result"), "stall status=137\n");
}

#[test]
fn a_command_exit_even_124_or_a_watch_error_does_not_run_diagnostics() {
    let dir = TempDir::new();
    for (extra, code) in [
        (&["--", "true"][..], 0),
        (&["--", "sh", "-c", "exit 124"], 0),
        (&["--ready", "missing/ready", "--", "sleep", "30"], 125),
        (&["--", "/missing/command"], 125),
    ] {
        let (status, output) = run(supervisor(&dir, "touch sampled").args(extra));
        assert_eq!(status, code, "{extra:?} {output}");
        assert!(!dir.path("sampled").exists(), "{extra:?} {output}");
    }
}

#[test]
fn empty_and_duplicate_diagnostics_fail_before_launch() {
    let dir = TempDir::new();
    for (first, more) in [(" ", &[][..]), ("true", &["--on-stall", "true"][..])] {
        let (code, text) = run(supervisor(&dir, first).args(more).args(["--", "touch", "ran"]));
        assert_eq!(code, 64, "{text}");
        assert!(text.contains("on-stall"), "{text}");
        assert!(!dir.path("ran").exists() && !dir.path("result").exists());
    }
}

#[test]
fn repeated_signals_during_stop_preserve_the_first_interrupt_without_sampling() {
    for (first, second) in [(libc::SIGINT, libc::SIGTERM), (libc::SIGTERM, libc::SIGINT)] {
        let dir = TempDir::new();
        fs::write(dir.path("running"), "").unwrap();
        let mut child = spawn(with_idle(&dir, "touch sampled", "30").args([
            "--",
            "sh",
            "-c",
            "trap '' TERM; echo $$ > running; exec sleep 30",
        ]));
        ready(&dir, "running");
        let pid = contents(&dir, "running").trim().parse().unwrap();
        let stdout = child.stdout.as_mut().unwrap();
        assert_eq!(stdout_line(stdout), format!("[run] pid {pid}\n"));
        assert_eq!(unsafe { libc::kill(child.id() as i32, first) }, 0);
        let line = stdout_line(child.stdout.as_mut().unwrap());
        assert!(line.starts_with("[stop] TERM"), "{line}");
        assert_eq!(unsafe { libc::kill(child.id() as i32, second) }, 0);
        let (code, output) = finish(child);
        assert_eq!(code, 128 + first, "{output}");
        assert!(output.contains("[stop] KILL"), "{output}");
        assert_eq!(contents(&dir, "result"), format!("interrupted {first} status=137\n"));
        assert!(!alive(pid) && !dir.path("sampled").exists());
    }
}

#[test]
fn interrupting_diagnostics_reaps_the_hook_and_stops_the_original_command() {
    let dir = TempDir::new();
    fs::write(dir.path("running"), "").unwrap();
    let hook = r#"trap '' TERM INT; sleep 30 & echo "$CAIM_PID $$ $!" > running; wait"#;
    let child = spawn(supervisor(&dir, hook).args(["--register", "registry", "--", "sleep", "30"]));
    let registration = dir.path(&format!("registry/{}", child.id()));
    ready(&dir, "running");
    let pids = contents(&dir, "running");
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let (code, output) = finish(child);
    assert_eq!(code, 130, "{output}");
    assert_eq!(contents(&dir, "result"), "interrupted 2 status=143\n");
    assert!(!registration.exists());
    assert_eq!(pids.split_whitespace().count(), 3);
    for pid in pids.split_whitespace() {
        assert_eq!(run(caim().args(["exit", pid, "5"])).0, 0, "surviving pid {pid}");
    }
}
