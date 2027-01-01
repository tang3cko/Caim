mod common;
use common::*;
use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn task(dir: &TempDir) -> Command {
    let mut command = caim();
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"CAIM_") {
            command.env_remove(key);
        }
    }
    command.env("CAIM_ROOT", &dir.0).env("CAIM", env!("CARGO_BIN_EXE_caim"));
    command
}

#[test]
fn prefixed_output_preserves_bytes_on_both_streams() {
    let dir = TempDir::new();
    for (quiet, code) in [(false, 0), (true, 7), (true, 0)] {
        fs::write(
            dir.path("caim.toml"),
            format!(
                r#"
name = "case"
[hooks.diagnostic]
run = 'printf "\376\000" >&2'
[tasks.kid]
lock = "diagnostic"
quiet = {quiet}
run = 'printf "\377\000\n[kid] \200\r\n\375"; exit {code}'
[tasks.top]
requires = ["kid"]
parallel = true
run = "true"
"#
            ),
        )
        .unwrap();
        let output = task(&dir).arg("top").output().unwrap();
        assert_eq!(status_of(output.status), code, "{output:?}");
        let mut expected = Vec::new();
        if !quiet || code != 0 {
            expected.extend_from_slice(b"[kid] \xff\0\n[kid] \x80\r\n[kid] \xfd\n");
        }
        expected.extend_from_slice(format!("[kid] exit={code}\n[top] exit={code}").as_bytes());
        if code != 0 {
            expected.extend_from_slice(b" (required task kid did not pass)");
        }
        expected.push(b'\n');
        assert_eq!(output.stdout, expected, "quiet={quiet} code={code}");
        assert_eq!(output.stderr, b"[kid] \xfe\0\n", "quiet={quiet} code={code}");
    }
}

#[test]
fn nested_requirements_share_only_identical_argument_values() {
    let dir = TempDir::new();
    fs::write(
        dir.path("caim.toml"),
        r#"
name = "case"
[tasks.base]
run = 'printf "%s\000" "$CAIM_ARG_VALUE" >> base'
[[tasks.base.args]]
name = "value"
help = "value"
[tasks.kid]
requires = [{task = "base", args = {value = {arg = "value"}}}]
run = 'printf "%s\000" "$CAIM_ARG_VALUE" >> kid'
[[tasks.kid.args]]
name = "value"
help = "value"
default = "fallback"
[tasks.top]
parallel = true
requires = [
    {task = "kid", args = {value = {arg = "value"}}},
    {task = "kid", args = {value = {arg = "value"}}},
]
run = "true"
[[tasks.top.args]]
name = "value"
help = "value"
"#,
    )
    .unwrap();
    let mut command = task(&dir);
    let mut expected = Vec::new();
    for value in ["", "a\nb", r"a\nb", "a\r\nb", "a\r", "日本語🦀", r#""quoted" '\' --value=x"#] {
        for _ in 0..2 {
            command.arg("top").arg(format!("--value={value}"));
        }
        expected.extend_from_slice(value.as_bytes());
        expected.push(0);
    }
    let (status, output) = run(&mut command);
    assert_eq!(status, 0, "{output}");
    for name in ["base", "kid"] {
        assert_eq!(fs::read(dir.path(name)).unwrap(), expected, "{name}: {output}");
    }
}

fn fanout(count: usize, body: &str) -> TempDir {
    let dir = TempDir::new();
    let names: Vec<_> = (0..count).map(|i| format!("kid{i}")).collect();
    let mut config =
        format!("name = 'case'\n[tasks.top]\nparallel = true\nrequires = {names:?}\nrun = 'echo ran > ran'\n");
    for name in names {
        config += &format!("[tasks.{name}]\nrun = 'echo \"$$ $PPID\" >> pids; {body}'\n");
    }
    fs::write(dir.path("caim.toml"), config).unwrap();
    fs::write(dir.path("gate"), "").unwrap();
    fs::write(dir.path("pids"), "").unwrap();
    dir
}

fn run_fanout(dir: &TempDir, command: &mut Command) -> (i32, String, String) {
    let mut child = command
        .arg("top")
        .process_group(0)
        .stdout(fs::File::create(dir.path("stdout")).unwrap())
        .stderr(fs::File::create(dir.path("stderr")).unwrap())
        .spawn()
        .unwrap();
    let group = child.id() as i32;
    let (watch, message) = run(caim().args(["exit", &group.to_string(), "15"]));
    if watch != 0 {
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let status = status_of(child.wait().unwrap());
    let pids = fs::read_to_string(dir.path("pids")).unwrap();
    let left: Vec<_> = pids.split_whitespace().map(|s| s.parse::<i32>().unwrap()).filter(|&pid| alive(pid)).collect();
    append(&dir.path("gate"), b"go");
    let stdout = fs::read_to_string(dir.path("stdout")).unwrap();
    let stderr = fs::read_to_string(dir.path("stderr")).unwrap();
    assert_eq!(watch, 0, "{message}{stdout}{stderr}");
    assert!(!alive(-group) && left.is_empty(), "survivors {left:?} in group {group}: {stdout}{stderr}");
    (status, stdout, stderr)
}

#[test]
fn descriptor_exhaustion_stops_started_workers_and_their_commands() {
    let dir = fanout(32, r#"exec "$CAIM" written gate 30"#);
    let mut command = task(&dir);
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let (status, stdout, stderr) = run_fanout(&dir, &mut command);
    assert_eq!(status, 125, "{stdout}{stderr}");
    assert!(stderr.contains(&format!("os error {}", libc::EMFILE)), "{stderr}");
    assert!(stdout.ends_with("[top] exit=125 (unavailable)\n"), "{stdout}");
    assert!(!dir.path("ran").exists());
}

#[test]
#[ignore = "needs resources for 200 simultaneous workers"]
fn two_hundred_parallel_requirements_all_finish_once() {
    let dir = fanout(200, "true");
    let (status, stdout, stderr) = run_fanout(&dir, &mut task(&dir));
    assert_eq!(status, 0, "{stdout}{stderr}");
    assert!(dir.path("ran").exists());
    let mut lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.pop(), Some("[top] exit=0"));
    lines.sort();
    let mut expected: Vec<_> = (0..200).map(|i| format!("[kid{i}] exit=0")).collect();
    expected.sort();
    assert_eq!(lines, expected);
}
