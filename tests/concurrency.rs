mod common;
use common::*;
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn project() -> TempDir {
    let dir = TempDir::new();
    fs::write(
        dir.path("caim.toml"),
        r#"
name = "case"

[tasks.hold]
description = "hold a shared slot until released"
concurrency = { group = "g", mode = "shared", limit = 2 }
guard = false
run = "echo ready; read -r release"

[tasks.reader]
description = "take a shared slot"
concurrency = { group = "g", mode = "shared", limit = 2 }
run = "echo reader >> order"

[tasks.probe]
description = "try a shared slot"
concurrency = { group = "g", mode = "shared", limit = 2, on_busy = "refuse" }
run = "true"

[tasks.writer]
description = "take the group exclusively"
concurrency = "g"
run = "echo writer >> order"
"#,
    )
    .unwrap();
    dir
}

fn task(dir: &TempDir, name: &str) -> Command {
    let mut command = caim();
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"CAIM_") {
            command.env_remove(key);
        }
    }
    command.arg(name).env("CAIM_ROOT", &dir.0).env("CAIM_LOCK_DIR", dir.path("locks"));
    command
}

fn hold(dir: &TempDir) -> Waiting {
    let child = task(dir, "hold").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut holder = Waiting { child };
    assert_eq!(stdout_line(holder.child.stdout.as_mut().unwrap()), "ready\n");
    holder
}

fn waiting(dir: &TempDir, name: &str) -> Waiting {
    let mut run = Waiting { child: spawn(&mut task(dir, name)) };
    let mut line = String::new();
    BufReader::new(run.child.stderr.as_mut().unwrap()).read_line(&mut line).unwrap();
    assert!(line.starts_with(&format!("{name} waits: g is held by ")), "{name} did not wait: {line:?}");
    run
}

fn expect_exit(mut child: Waiting, status: i32) {
    let (result, output) = run(caim().args(["exit", &child.pid_text(), "30"]));
    assert_eq!(result, 0, "{output}");
    assert_eq!(child.reap(), status);
}

fn release(mut holder: Waiting) {
    holder.stop();
    expect_exit(holder, 0);
}

#[test]
fn a_later_reader_yields_to_a_waiting_writer_even_with_a_free_slot() {
    let dir = project();
    let first = hold(&dir);
    let writer = waiting(&dir, "writer");
    let reader = waiting(&dir, "reader");
    release(first);
    expect_exit(writer, 0);
    expect_exit(reader, 0);
    assert_eq!(fs::read_to_string(dir.path("order")).unwrap(), "writer\nreader\n");
}

#[test]
fn a_refusing_reader_stays_out_until_the_last_waiting_writer_leaves() {
    let dir = project();
    let first = hold(&dir);
    assert_eq!(run(&mut task(&dir, "probe")).0, 0);
    let one = waiting(&dir, "writer");
    let two = waiting(&dir, "writer");
    assert_eq!(run(&mut task(&dir, "probe")).0, 75);
    assert_eq!(unsafe { libc::kill(one.pid(), libc::SIGTERM) }, 0);
    expect_exit(one, 143);
    assert_eq!(run(&mut task(&dir, "probe")).0, 75);
    assert_eq!(unsafe { libc::kill(two.pid(), libc::SIGTERM) }, 0);
    expect_exit(two, 143);
    assert_eq!(run(&mut task(&dir, "probe")).0, 0);
    release(first);
}

#[test]
fn a_killed_writer_frees_the_reader_before_the_writer_is_reaped() {
    let dir = project();
    let first = hold(&dir);
    let mut writer = waiting(&dir, "writer");
    let reader = waiting(&dir, "reader");
    writer.child.kill().unwrap();
    expect_exit(reader, 0);
    assert_eq!(writer.reap(), 137);
    release(first);
    assert_eq!(fs::read_to_string(dir.path("order")).unwrap(), "reader\n");
}

#[test]
fn a_reader_rechecks_the_group_when_the_last_writer_withdraws_before_the_retry() {
    let dir = project();
    let first = hold(&dir);
    let writer = waiting(&dir, "writer");
    let reader = waiting(&dir, "reader");
    assert_eq!(unsafe { libc::kill(reader.pid(), libc::SIGSTOP) }, 0);
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(reader.pid(), &mut status, libc::WUNTRACED) }, reader.pid());
    assert!(libc::WIFSTOPPED(status));
    assert_eq!(unsafe { libc::kill(writer.pid(), libc::SIGTERM) }, 0);
    expect_exit(writer, 143);
    assert_eq!(unsafe { libc::kill(reader.pid(), libc::SIGCONT) }, 0);
    expect_exit(reader, 0);
    release(first);
}

#[test]
fn waiting_readers_share_a_slot_as_soon_as_it_is_free() {
    let dir = project();
    let first = hold(&dir);
    let second = hold(&dir);
    let one = waiting(&dir, "reader");
    let two = waiting(&dir, "reader");
    release(first);
    expect_exit(one, 0);
    expect_exit(two, 0);
    release(second);
    assert_eq!(fs::read_to_string(dir.path("order")).unwrap(), "reader\nreader\n");
}
