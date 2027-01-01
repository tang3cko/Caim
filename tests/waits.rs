mod common;
use common::*;
use std::fs;

#[test]
fn exit_and_first_exit() {
    let mut first = Waiting::start();
    let mut second = Waiting::start();
    let waiter =
        spawn(caim().args(["first-exit", "--pid", &first.pid_text(), "--pid", &second.pid_text(), "--guard", "180"]));
    second.stop();
    let (status, output) = finish(waiter);
    assert_eq!((status, output.as_str()), (0, format!("exit {}\n", second.pid()).as_str()));
    assert_eq!(second.reap(), 0);
    assert!(alive(first.pid()), "survivor exited");
    let (status, output) = run(caim().args(["first-exit", "--pid", &first.pid_text(), "--pid", &second.pid_text()]));
    assert_eq!(status, 0);
    assert!(output.contains(&format!("exit {}", second.pid())));
    assert_eq!(run(caim().args(["exit", &second.pid_text()])).0, 0);
    let (status, output) = run(caim().args(["exit", &first.pid_text(), "0"]));
    assert_eq!(status, 124, "a hang guard that runs out is a timeout: {output}");
    let waiter = spawn(caim().args(["exit", &first.pid_text(), "180"]));
    first.stop();
    assert_eq!(finish(waiter).0, 0);
    assert_eq!(first.reap(), 0);
}

#[test]
fn a_zero_guard_checks_the_current_file_before_expiring() {
    let dir = TempDir::new();
    let path = dir.text("log");
    fs::write(&path, "").unwrap();
    let (status, output) = run(caim().args(["written", &path, "0"]));
    assert_eq!(status, 124, "{output}");
    assert!(output.contains("still empty"), "{output}");
    fs::write(&path, "ready").unwrap();
    assert_eq!(run(caim().args(["written", &path, "0"])), (0, String::new()));
}

#[test]
fn written_and_lines() {
    let dir = TempDir::new();
    let log = dir.path("log");
    fs::write(&log, "").unwrap();
    let waiter = spawn(caim().args(["written", &dir.text("log"), "180"]));
    fs::write(&log, "first\n").unwrap();
    assert_eq!(finish(waiter).0, 0);
    assert_eq!(run(caim().args(["written", &dir.text("log")])).0, 0);
    let (status, output) = run(caim().args(["line", "--match", &dir.text("log"), "^first$"]));
    assert_eq!((status, output.as_str()), (0, "match 0\n"));

    let mut producer = Waiting::start();
    fs::write(&log, "wanted\ngate and wanted\n").unwrap();
    fs::write(dir.path("other"), "").unwrap();
    let waiter = spawn(caim().args([
        "line",
        "--guard",
        "180",
        "--pid",
        &producer.pid_text(),
        "--after",
        &dir.text("log"),
        "gate",
        "^wanted$",
        "--match",
        &dir.text("other"),
        "absent",
    ]));
    append(&log, b"wan");
    append(&log, b"ted\n");
    producer.stop();
    assert_eq!(producer.reap(), 0);
    let (status, output) = finish(waiter);
    assert_eq!((status, output.as_str()), (0, "match 1\n"));
    assert_eq!(run(caim().args(["line", "--pid", &producer.pid_text(), "--match", &dir.text("log"), "^wanted$"])).0, 0);
    let (status, output) =
        run(caim().args(["line", "--pid", &producer.pid_text(), "--match", &dir.text("log"), "never present"]));
    assert_eq!(status, 1);
    assert!(output.contains(&format!("exit {}", producer.pid())));
    let args = ["line", "--pid", &producer.pid_text(), "--after", &dir.text("log"), "^wanted$", "^gate and wanted$"];
    assert_eq!(run(caim().args(args)).0, 0);
}

#[test]
fn a_split_gate_and_partial_match_respect_exit_and_guard_order() {
    let dir = TempDir::new();
    let path = dir.text("lines");
    fs::write(&path, format!("{}\nGATE\nREADY", "x".repeat(65533))).unwrap();
    let mut producer = Waiting::start();
    let pid = producer.pid_text();
    let args = ["line", "--after", &path, "^GATE$", "^READY$", "--pid", &pid, "--guard", "0"];
    assert_eq!(run(caim().args(args)).0, 124);
    producer.stop();
    assert_eq!(producer.reap(), 0);
    assert_eq!(run(caim().args(args)), (1, format!("exit {pid}\n")));
    append(&dir.path("lines"), b"\n");
    assert_eq!(run(caim().args(args)), (0, "match 0\n".into()));
}

#[test]
fn line_gate_strict() {
    let dir = TempDir::new();
    let mut producer = Waiting::start();
    fs::write(dir.path("log"), "wanted\ngate wanted\n").unwrap();
    producer.stop();
    assert_eq!(producer.reap(), 0);
    let (status, _) =
        run(caim().args(["line", "--pid", &producer.pid_text(), "--after", &dir.text("log"), "gate", "wanted"]));
    assert_eq!(status, 1);
}

#[test]
fn activity_live_and_gone() {
    let dir = TempDir::new();
    let mut victim = Waiting::start();
    fs::create_dir(dir.path("registry")).unwrap();
    fs::write(dir.path("ready"), "").unwrap();
    let watcher = spawn(caim().args([
        "activity",
        "--pid",
        &victim.pid_text(),
        "--idle",
        "180",
        "--log",
        &dir.text("missing/run.log"),
        "--ready",
        &dir.text("ready"),
        "--register",
        &dir.text("registry"),
    ]));
    written(&dir.path("ready"));
    let registration = dir.path(&format!("registry/{}", watcher.id()));
    assert!(registration.exists(), "registration missing");
    victim.stop();
    assert_eq!(victim.reap(), 0);
    assert_eq!(finish(watcher).0, 0);
    assert!(!registration.exists(), "registration leaked after exit");
    let args = ["activity", "--pid", &victim.pid_text(), "--idle", "180", "--log", &dir.text("run.log")];
    assert_eq!(run(caim().args(args)).0, 0);
}

#[test]
fn activity_registration_cleanup() {
    let dir = TempDir::new();
    let mut victim = Waiting::start();
    fs::create_dir(dir.path("registry")).unwrap();
    fs::write(dir.path("ready"), "").unwrap();
    let watcher = spawn(caim().args([
        "activity",
        "--pid",
        &victim.pid_text(),
        "--idle",
        "180",
        "--log",
        &dir.text("run.log"),
        "--ready",
        &dir.text("ready"),
        "--register",
        &dir.text("registry"),
    ]));
    written(&dir.path("ready"));
    let registration = dir.path(&format!("registry/{}", watcher.id()));
    unsafe { libc::kill(watcher.id() as i32, libc::SIGTERM) };
    assert_eq!(finish(watcher).0, 143);
    assert!(!registration.exists(), "registration leaked after TERM");
    assert!(alive(victim.pid()), "watcher killed victim");
    victim.stop();
    assert_eq!(victim.reap(), 0);
}

#[test]
fn activity_declarations() {
    let dir = TempDir::new();
    let mut victim = Waiting::start();
    fs::write(dir.path("watch"), "").unwrap();
    fs::write(dir.path("ready"), "").unwrap();
    let watcher = spawn(caim().args([
        "activity",
        "--pid",
        &victim.pid_text(),
        "--idle",
        "180",
        "--declared",
        &dir.text("watch"),
        "--ready",
        &dir.text("ready"),
    ]));
    written(&dir.path("ready"));
    append(&dir.path("watch"), format!("tree {}\n", dir.0.display()).as_bytes());
    let (status, output) = finish(watcher);
    assert_eq!(status, 125);
    assert!(output.contains("the watch failed"), "{output}");
    assert!(output.contains("unknown watch declaration"), "{output}");
    assert!(!output.contains("no progress for"), "{output}");
    assert!(alive(victim.pid()), "coverage failure killed victim");
    fs::write(dir.path("watch"), "log relative.log\n").unwrap();
    let args = ["activity", "--pid", &victim.pid_text(), "--idle", "180", "--declared", &dir.text("watch")];
    let (status, output) = run(caim().args(args));
    assert_eq!(status, 125);
    assert!(output.contains("absolute path"), "{output}");
    victim.stop();
    assert_eq!(victim.reap(), 0);
}

#[test]
fn stop_steps() {
    let mut obeys = Waiting::shell("IFS= read -r stop", true);
    let (status, output) =
        run(caim().args(["stop", "--group", &obeys.pid_text(), "--step", "TERM:180", "--step", "KILL:180"]));
    assert_eq!(status, 0, "{output}");
    assert!(output.contains(&format!("[stop] TERM to 1 process(es): {}", obeys.pid())), "{output}");
    assert!(!output.contains("[stop] KILL"), "{output}");
    assert_eq!(obeys.reap(), 143);

    let mut ignores = Waiting::shell("trap '' TERM; echo trapped; IFS= read -r stop", true);
    assert_eq!(stdout_line(ignores.child.stdout.as_mut().unwrap()), "trapped\n");
    let (status, output) =
        run(caim().args(["stop", "--group", &ignores.pid_text(), "--step", "TERM:1", "--step", "KILL:180"]));
    assert_eq!(status, 0, "{output}");
    assert!(output.contains("[stop] TERM to "), "{output}");
    assert!(output.contains("[stop] KILL to "), "{output}");
    assert_eq!(ignores.reap(), 137);
    let (status, output) = run(caim().args(["stop", "--pid", &ignores.pid_text(), "--step", "TERM:180"]));
    assert_eq!(status, 0);
    assert!(!output.contains("[stop]"), "{output}");
}

#[test]
fn stop_reports_a_process_that_outlives_its_last_step() {
    let mut ignores = Waiting::shell("trap '' TERM; echo trapped; read -r stop", true);
    assert_eq!(stdout_line(ignores.child.stdout.as_mut().unwrap()), "trapped\n");
    let (status, output) = run(caim().args(["stop", "--pid", &ignores.pid_text(), "--step", "TERM:0"]));
    assert_eq!(status, 124, "{output}");
    assert!(output.contains("outlived TERM") && output.contains(&ignores.pid_text()), "{output}");
    assert!(alive(ignores.pid()));
    ignores.stop();
    assert_eq!(ignores.reap(), 0);
}

#[test]
fn stop_counts_a_zombie_as_gone() {
    let mut zombie = Waiting::shell("IFS= read -r stop", true);
    zombie.stop();
    assert_eq!(run(caim().args(["exit", &zombie.pid_text(), "180"])).0, 0);
    let (status, output) = run(caim().args(["stop", "--group", &zombie.pid_text(), "--step", "TERM:180"]));
    assert_eq!(status, 0, "{output}");
    assert!(!output.contains("[stop]"), "{output}");
    assert_eq!(zombie.reap(), 0);
}

#[test]
fn guards_allow_zero_but_idle_must_be_positive() {
    let dir = TempDir::new();
    let path = dir.text("ready");
    fs::write(&path, "ready\n").unwrap();
    let mut values = vec!["-1", "NaN", "inf", "2147483648", "wrong", ""];
    for seconds in &values {
        for args in [vec!["written", &path, seconds], vec!["line", "--match", &path, "ready", "--guard", seconds]] {
            let (status, output) = run(caim().args(&args));
            assert_eq!(status, 64, "{args:?} {output}");
            assert!(output.contains("invalid seconds"), "{output}");
        }
    }
    for seconds in ["0", "0.001", "2147483647"] {
        assert_eq!(run(caim().args(["written", &path, seconds])).0, 0);
    }
    values.push("0");
    for seconds in values {
        let (status, output) = run(caim().args(["activity", "--pid", "1", "--log", &path, "--idle", seconds]));
        assert_eq!(status, 64, "{seconds} {output}");
        assert!(output.contains("invalid seconds"), "{output}");
    }
}

#[test]
fn cli_usage() {
    let dir = TempDir::new();
    let log = dir.text("log");
    let result = dir.text("result");
    fs::write(&result, "").unwrap();
    let cases: Vec<Vec<&str>> = vec![
        vec!["activity", "--pid", "1", "--idle", "0", "--log", &log],
        vec!["activity", "--pid", "1", "--idle", "180"],
        vec!["activity", "--pid", "1", "--idle", "180", "--tree", &log],
        vec!["stop", "--step", "TERM:1"],
        vec!["stop", "--group", "1", "--step", "BOGUS:1"],
        vec!["stop", "--group", "1"],
        vec!["first-exit", "--pid", "1", "--pid", "1"],
        vec!["line"],
        vec!["exit", "0"],
        vec!["exit", "2147483648"],
        vec!["exit", "-1"],
        vec!["exit", "bad"],
        vec!["written"],
        vec!["written", &result, "1", "2"],
        vec!["line", "--after", &result, "^start$"],
        vec!["line", "--match", &result, "ok", "--pid"],
        vec!["run", "--output", ""],
        vec!["written", &result, "nan"],
        vec!["run", "--idle", "180", "--output", &log],
        vec!["line", "--match", &result, "("],
    ];
    for case in cases {
        let (status, output) = run(caim().args(&case));
        assert_eq!(status, 64, "{case:?}: {output}");
        assert!(output.starts_with(&format!("caim {}: ", case[0])), "{case:?}: {output}");
    }
}

#[test]
fn run_does_not_start_without_a_writable_outcome() {
    let dir = TempDir::new();
    let (status, output) = run(caim().current_dir(&dir.0).args([
        "run",
        "--idle",
        "5",
        "--output",
        "out",
        "--outcome",
        "missing/result",
        "--step",
        "TERM:1",
        "--",
        "touch",
        "ran",
    ]));
    assert_eq!(status, 125, "{output}");
    assert!(output.contains("missing/result"), "{output}");
    assert!(!dir.path("ran").exists());
}

#[test]
fn run_reports_an_outcome_lost_after_start() {
    let dir = TempDir::new();
    fs::create_dir(dir.path("results")).unwrap();
    let (status, output) = run(caim().current_dir(&dir.0).args([
        "run",
        "--idle",
        "5",
        "--output",
        "out",
        "--outcome",
        "results/log",
        "--step",
        "TERM:1",
        "--",
        "mv",
        "results",
        "moved",
    ]));
    assert_eq!(status, 125, "{output}");
    assert!(output.contains("results/log"), "{output}");
    assert!(dir.path("moved/log").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn run_reports_a_full_device_when_writing_the_outcome() {
    let dir = TempDir::new();
    let (status, output) = run(caim().current_dir(&dir.0).args([
        "run",
        "--idle",
        "5",
        "--output",
        "out",
        "--outcome",
        "/dev/full",
        "--step",
        "TERM:1",
        "--",
        "touch",
        "ran",
    ]));
    assert_eq!(status, 125, "{output}");
    assert!(output.contains("/dev/full") && output.contains(&format!("os error {}", libc::ENOSPC)), "{output}");
    assert!(dir.path("ran").exists());
}

#[test]
fn run_records_the_exit() {
    let dir = TempDir::new();
    let args = [
        "run",
        "--idle",
        "180",
        "--output",
        &dir.text("out.log"),
        "--outcome",
        &dir.text("outcome"),
        "--step",
        "TERM:20",
        "--",
        "/bin/sh",
        "-c",
        "printf '%s ' $$; perl -e 'print getpgrp(), qq{\\n}; exit 7'",
    ];
    let (status, output) = run(caim().args(args));
    assert_eq!(status, 0, "{output}");
    let pid = output.trim().strip_prefix("[run] pid ").unwrap().to_string();
    assert_eq!(fs::read_to_string(dir.path("outcome")).unwrap(), "exit 7\n");
    let logged = fs::read_to_string(dir.path("out.log")).unwrap();
    let words: Vec<&str> = logged.split_whitespace().collect();
    assert_eq!(words, vec![pid.as_str(), pid.as_str()], "the command leads its own group");
}

#[test]
fn run_records_a_command_that_cannot_start() {
    let dir = TempDir::new();
    fs::write(dir.path("outcome"), "exit 0\n").unwrap();
    let args = [
        "run",
        "--idle",
        "5",
        "--output",
        &dir.text("out.log"),
        "--outcome",
        &dir.text("outcome"),
        "--step",
        "TERM:1",
        "--",
        "/nonexistent/cmd",
    ];
    let (status, output) = run(caim().args(args));
    assert_eq!(status, 125, "{output}");
    assert_eq!(
        fs::read_to_string(dir.path("outcome")).unwrap(),
        "unavailable status=125\n",
        "the previous outcome must not survive: {output}"
    );
}

#[test]
fn run_empties_the_outcome_when_it_begins() {
    let dir = TempDir::new();
    fs::write(dir.path("outcome"), "exit 0\n").unwrap();
    let args = [
        "run",
        "--idle",
        "180",
        "--output",
        &dir.text("out.log"),
        "--outcome",
        &dir.text("outcome"),
        "--step",
        "TERM:20",
        "--",
        "/bin/sh",
        "-c",
        "if [ -s \"$0\" ]; then echo stale; else echo empty; fi",
        &dir.text("outcome"),
    ];
    let (status, output) = run(caim().args(args));
    assert_eq!(status, 0, "{output}");
    assert_eq!(fs::read_to_string(dir.path("out.log")).unwrap(), "empty\n");
    assert_eq!(fs::read_to_string(dir.path("outcome")).unwrap(), "exit 0\n");
}

#[test]
fn run_reaps_the_child_and_unregisters_on_interrupt_or_watch_failure() {
    for signal in [Some(libc::SIGTERM), Some(libc::SIGINT), Some(libc::SIGHUP), Some(libc::SIGQUIT), None] {
        let dir = TempDir::new();
        fs::write(dir.path("ready"), "").unwrap();
        let ready = if signal.is_some() { "ready" } else { "missing/ready" };
        let mut watcher = spawn(caim().current_dir(&dir.0).args([
            "run",
            "--idle",
            "30",
            "--output",
            "out",
            "--outcome",
            "outcome",
            "--register",
            "registry",
            "--ready",
            ready,
            "--step",
            "TERM:5",
            "--",
            "tail",
            "-f",
            "/dev/null",
        ]));
        let pid = stdout_line(watcher.stdout.as_mut().unwrap());
        let child = pid.trim().strip_prefix("[run] pid ").unwrap().parse().unwrap();
        let registration = dir.path(&format!("registry/{}", watcher.id()));
        let (expected, reason) = if let Some(signal) = signal {
            written(&dir.path("ready"));
            assert!(registration.exists());
            assert_eq!(unsafe { libc::kill(watcher.id() as i32, signal) }, 0);
            (128 + signal, format!("interrupted {signal}"))
        } else {
            (125, "unavailable".to_string())
        };
        let (status, output) = finish(watcher);
        assert_eq!(status, expected, "{reason} {output}");
        assert!(!alive(child), "{reason} left pid {child}");
        assert!(!registration.exists(), "{reason} left a registration");
        assert_eq!(fs::read_to_string(dir.path("outcome")).unwrap(), format!("{reason} status=143\n"));
        if signal.is_none() {
            assert!(output.contains("missing/ready"), "{output}");
        }
    }
}

#[test]
fn nested_run_reports_a_missing_temporary_directory_before_launch() {
    let dir = TempDir::new();
    let invoke = |extra: &[&str]| {
        run(caim()
            .current_dir(&dir.0)
            .env("TMPDIR", dir.path("missing"))
            .env("CAIM_WATCHERS", dir.path("parent"))
            .args(["run", "--idle", "3", "--output", "out", "--outcome", "result", "--step", "TERM:2"])
            .args(extra)
            .args(["--", "touch", "ran"]))
    };
    let (status, output) = invoke(&[]);
    assert_eq!(status, 125, "{output}");
    assert!(output.contains("temporary directory"), "{output}");
    assert!(!dir.path("parent").exists() && !dir.path("ran").exists());
    assert_eq!(fs::read_to_string(dir.path("result")).unwrap(), "unavailable status=125\n");
    let (status, output) = invoke(&["--defer", &dir.text("children")]);
    assert_eq!(status, 0, "{output}");
    assert!(dir.path("ran").exists());
    assert_eq!(fs::read_to_string(dir.path("result")).unwrap(), "exit 0\n");
    assert_eq!(fs::read_dir(dir.path("parent")).unwrap().count(), 0);
}

#[test]
fn nested_run_respects_explicit_registration_and_defer_directories() {
    let dir = TempDir::new();
    fs::create_dir(dir.path("children")).unwrap();
    fs::write(dir.path("children/keep"), "existing").unwrap();
    fs::write(dir.path("started"), "").unwrap();
    fs::write(dir.path("gate"), "").unwrap();
    let child = spawn(
        caim()
            .current_dir(&dir.0)
            .env("CAIM", env!("CARGO_BIN_EXE_caim"))
            .env("CAIM_WATCHERS", dir.path("inherited"))
            .args([
                "run",
                "--idle",
                "3",
                "--output",
                "out",
                "--outcome",
                "result",
                "--register",
                "parent",
                "--defer",
                "children",
                "--step",
                "TERM:2",
                "--",
                "sh",
                "-c",
                r#"echo "$CAIM_WATCHERS" > started; exec "$CAIM" written gate 5"#,
            ]),
    );
    let (ready, _) = run(caim().args(["written", &dir.text("started"), "5"]));
    let registration = dir.path(&format!("parent/{}", child.id()));
    let registered = registration.exists();
    append(&dir.path("gate"), b"go");
    let (status, output) = finish(child);
    assert_eq!((ready, status), (0, 0), "{output}");
    assert!(registered && !registration.exists());
    assert!(!dir.path("inherited").exists());
    assert_eq!(fs::read_to_string(dir.path("started")).unwrap().trim(), dir.text("children"));
    assert_eq!(fs::read_to_string(dir.path("children/keep")).unwrap(), "existing");
}

#[test]
fn nested_runs_in_one_parent_do_not_mask_each_others_stalls() {
    let dir = TempDir::new();
    fs::write(dir.path("started"), "").unwrap();
    fs::write(dir.path("gate"), "").unwrap();
    let launch = |name: &str, idle: &str, body: &str| {
        spawn(
            caim()
                .current_dir(&dir.0)
                .env("CAIM", env!("CARGO_BIN_EXE_caim"))
                .env("CAIM_WATCHERS", dir.path("parent"))
                .args([
                    "run",
                    "--idle",
                    idle,
                    "--output",
                    &format!("{name}.log"),
                    "--outcome",
                    name,
                    "--step",
                    "TERM:2",
                    "--",
                    "sh",
                    "-c",
                    body,
                ]),
        )
    };
    let first = launch("first", "10", r#"echo "$CAIM_WATCHERS" > started; exec "$CAIM" written gate 8"#);
    let (ready, _) = run(caim().args(["written", &dir.text("started"), "5"]));
    let second = launch("second", "0.45", r#"echo "$CAIM_WATCHERS" > sibling; exec sleep 4"#);
    let (status, output) = finish(second);
    let left = dir.path(&format!("parent/{}", first.id())).exists();
    append(&dir.path("gate"), b"go");
    let (other, log) = finish(first);
    assert_eq!((ready, status, other), (0, 124, 0), "{output}{log}");
    assert!(left);
    assert_eq!(fs::read_dir(dir.path("parent")).unwrap().count(), 0);
    let path = |name| fs::read_to_string(dir.path(name)).unwrap().trim().to_string();
    let (one, two) = (path("started"), path("sibling"));
    assert_ne!(one, two);
    assert!(!std::path::Path::new(&one).exists() && !std::path::Path::new(&two).exists());
    assert_eq!(path("first"), "exit 0");
    assert_eq!(path("second"), "stall status=143");
}

#[test]
fn run_stops_a_silent_command() {
    let dir = TempDir::new();
    let args = [
        "run",
        "--idle",
        "0.05",
        "--output",
        &dir.text("out.log"),
        "--outcome",
        &dir.text("outcome"),
        "--step",
        "TERM:180",
        "--",
        "/bin/sh",
        "-c",
        "echo started; exec tail -f /dev/null",
    ];
    let (status, output) = run(caim().args(args));
    assert_eq!(status, 124, "{output}");
    assert!(output.contains("no progress for 0.05 s"), "{output}");
    assert!(output.contains("[stop] TERM to 1 process(es)"), "{output}");
    assert_eq!(fs::read_to_string(dir.path("outcome")).unwrap(), "stall status=143\n");
}
