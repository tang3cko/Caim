mod common;
use caim::native::{Event, Interest, PosixFiles, Queue, Sources, judging_elsewhere};
use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;

#[test]
fn a_watch_on_an_opened_file_hears_it_after_its_path_is_replaced() {
    let dir = TempDir::new();
    let path = dir.path("run.log");
    append(&path, b"");
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let opened = fs::File::open(&path).unwrap();
    append(&dir.path("next.log"), b"");
    fs::rename(dir.path("next.log"), &path).unwrap();
    let queue = Queue::new().unwrap();
    let watch = queue.watch_file(&opened, Interest::Written).unwrap();
    let sentinel = dir.path("sentinel");
    append(&sentinel, b"");
    let bell = queue.watch(&sentinel, true, Interest::Written).unwrap();

    writer.write_all(b"line\n").unwrap();
    append(&sentinel, b"rung\n");
    let mut heard = BTreeSet::new();
    while !heard.contains(&bell.token().0) {
        let events = queue.wait(Some(180.0)).unwrap();
        assert!(!events.is_empty(), "no event before the hang guard ran out");
        heard.extend(events.iter().filter_map(|event| match event {
            Event::Changed(token) => Some(token.0),
            _ => None,
        }));
    }
    assert!(heard.contains(&watch.token().0), "the write to the opened file went unheard");
}

fn owners_of_next(queue: &Queue, sources: &Sources) -> BTreeSet<usize> {
    let events = queue.wait(Some(180.0)).unwrap();
    assert!(!events.is_empty(), "no event before the hang guard ran out");
    events.iter().filter_map(|event| sources.owner(event)).collect()
}

fn service(queue: &Queue, sources: &mut Sources, id: usize) -> bool {
    sources.service(queue, id, 1 << 20).unwrap().0
}

fn next_progress(queue: &Queue, sources: &mut Sources) -> bool {
    loop {
        for id in owners_of_next(queue, sources) {
            if service(queue, sources, id) {
                return true;
            }
        }
    }
}

fn scan(queue: &Queue, sources: &mut Sources) -> bool {
    let mut progress = false;
    for id in 0..sources.len() {
        progress |= service(queue, sources, id);
    }
    progress
}

#[test]
fn kqueue_names_the_declared_source_a_write_a_creation_and_a_replacement_belong_to() {
    let dir = TempDir::new();
    let log = dir.text("nested/run.log");
    let jobs = dir.text("jobs");
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &log).unwrap();
    sources.directory(&queue, &jobs).unwrap();
    sources.log(&queue, &log).unwrap();
    assert_eq!(sources.len(), 2);

    fs::create_dir_all(dir.path("nested")).unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(!service(&queue, &mut sources, 0));
    append(&dir.path("nested/run.log"), b"first step\n");
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));

    append(&dir.path("nested/run.log"), b"second step\n");
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));

    append(&dir.path("nested/next.log"), b"rebuilt\n");
    fs::rename(dir.path("nested/next.log"), dir.path("nested/run.log")).unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));

    fs::create_dir(&jobs).unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&1));
    assert!(!service(&queue, &mut sources, 1));
    append(&dir.path("jobs/job"), b"");
    assert!(owners_of_next(&queue, &sources).contains(&1));
    assert!(service(&queue, &mut sources, 1));
}

#[test]
fn a_missing_log_is_watched_in_the_replacement_of_its_parent() {
    let dir = TempDir::new();
    let work = dir.path("work");
    fs::create_dir(&work).unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &dir.text("work/run.log")).unwrap();

    fs::rename(&work, dir.path("old")).unwrap();
    fs::create_dir(&work).unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(!service(&queue, &mut sources, 0));

    append(&work.join("run.log"), b"first step\n");
    let events = queue.wait(Some(0.0)).unwrap();
    assert!(events.iter().any(|event| sources.owner(event) == Some(0)), "the new log went unheard");
    assert!(service(&queue, &mut sources, 0));
}

#[test]
fn a_recreated_parent_wakes_all_logs_that_shared_its_watch() {
    let dir = TempDir::new();
    let work = dir.path("work");
    fs::create_dir(&work).unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &dir.text("work/one.log")).unwrap();
    sources.log(&queue, &dir.text("work/two.log")).unwrap();

    fs::remove_dir(&work).unwrap();
    fs::create_dir(&work).unwrap();
    assert_eq!(owners_of_next(&queue, &sources), BTreeSet::from([0, 1]));
    assert!(!scan(&queue, &mut sources));

    append(&work.join("one.log"), b"first step\n");
    let events = queue.wait(Some(0.0)).unwrap();
    let owners: BTreeSet<_> = events.iter().filter_map(|event| sources.owner(event)).collect();
    assert_eq!(owners, BTreeSet::from([0, 1]));
    assert!(service(&queue, &mut sources, 0));
    assert!(!service(&queue, &mut sources, 1));
    append(&work.join("two.log"), b"second step\n");
    assert!(owners_of_next(&queue, &sources).contains(&1));
    assert!(service(&queue, &mut sources, 1));
}

#[test]
fn a_recreated_log_wakes_its_watcher_on_the_next_write() {
    let dir = TempDir::new();
    let log = dir.path("run.log");
    fs::write(&log, "").unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &dir.text("run.log")).unwrap();

    fs::remove_file(&log).unwrap();
    fs::write(&log, "").unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(!service(&queue, &mut sources, 0));

    append(&log, b"first step\n");
    let events = queue.wait(Some(0.0)).unwrap();
    assert!(events.iter().any(|event| sources.owner(event) == Some(0)), "the write went unheard");
    assert!(service(&queue, &mut sources, 0));
}

#[test]
fn a_recreated_log_of_the_same_size_is_read_again_without_crediting_old_lines() {
    let dir = TempDir::new();
    let log = dir.path("run.log");
    fs::write(&log, "").unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &dir.text("run.log")).unwrap();
    append(&log, b"alpha\n");
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));

    for (line, progress) in [("bravo\n", true), ("alpha\n", false)] {
        fs::remove_file(&log).unwrap();
        fs::write(&log, line).unwrap();
        assert!(owners_of_next(&queue, &sources).contains(&0));
        assert_eq!(service(&queue, &mut sources, 0), progress, "{line}");
    }
}

#[test]
fn a_recreated_declarations_file_of_the_same_size_is_read_from_the_start() {
    let dir = TempDir::new();
    let declared = dir.path("watch");
    fs::write(&declared, format!("log {}\n", dir.text("one.log"))).unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.declarations(&queue, &dir.text("watch")).unwrap();
    assert_eq!(sources.len(), 2);

    fs::remove_file(&declared).unwrap();
    fs::write(&declared, format!("log {}\n", dir.text("two.log"))).unwrap();
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));
    assert_eq!(sources.len(), 3);
}

#[test]
fn declarations_written_to_the_file_add_sources_as_they_arrive() {
    let dir = TempDir::new();
    let declared = dir.path("watch");
    let early = dir.text("early.log");
    let late = dir.text("late.log");
    append(&declared, format!("log {early}\n").as_bytes());
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.declarations(&queue, &declared.to_string_lossy()).unwrap();
    assert_eq!(sources.len(), 2);
    append(&declared, format!("log {late}\nlog {early}\n").as_bytes());
    assert!(owners_of_next(&queue, &sources).contains(&0));
    assert!(service(&queue, &mut sources, 0));
    assert_eq!(sources.len(), 3);
    assert!(!service(&queue, &mut sources, 0));
}

#[test]
fn counted_declared_events() {
    let dir = TempDir::new();
    fs::create_dir_all(dir.path("logs")).unwrap();
    fs::create_dir_all(dir.path("jobs")).unwrap();
    fs::write(dir.path("logs/run.log"), "initial\n").unwrap();
    fs::write(dir.path("jobs/baseline.o"), b"\0\x01\x02").unwrap();
    let queue = Queue::new().unwrap();
    let mut sources = Sources::new();
    sources.log(&queue, &dir.text("logs/run.log")).unwrap();
    sources.directory(&queue, &dir.text("jobs")).unwrap();
    sources.log(&queue, &dir.text("logs/later.log")).unwrap();

    append(&dir.path("logs/run.log"), b"step alpha\n");
    assert!(next_progress(&queue, &mut sources));
    fs::write(dir.path("jobs/object.o"), b"\0\x01\x02").unwrap();
    assert!(next_progress(&queue, &mut sources));
    fs::write(dir.path("logs/later.log"), "step beta\n").unwrap();
    assert!(next_progress(&queue, &mut sources));
    let mut open = fs::OpenOptions::new().append(true).open(dir.path("logs/run.log")).unwrap();
    std::io::Write::write_all(&mut open, b"step gamma\n").unwrap();
    assert!(scan(&queue, &mut sources));
    fs::create_dir_all(dir.path("elsewhere")).unwrap();
    fs::write(dir.path("elsewhere/log"), "step delta\n").unwrap();
    fs::write(dir.path("logs/undeclared.log"), "step epsilon\n").unwrap();
    assert!(!scan(&queue, &mut sources));
    drop(open);
}

#[test]
fn defer_live_and_gone() {
    let dir = TempDir::new();
    let mut live = Waiting::start();
    let mut gone = Waiting::start();
    gone.stop();
    assert_eq!(gone.reap(), 0);
    fs::create_dir(dir.path("registry")).unwrap();
    for name in [gone.pid_text(), "invalid".into(), "0".into()] {
        fs::write(dir.path(&format!("registry/{name}")), "").unwrap();
    }
    let registry = dir.text("registry");
    assert!(!judging_elsewhere(&mut PosixFiles, &registry).unwrap());
    fs::write(dir.path(&format!("registry/{}", live.pid())), "").unwrap();
    assert!(judging_elsewhere(&mut PosixFiles, &registry).unwrap());
    live.stop();
    assert_eq!(live.reap(), 0);
    assert!(!judging_elsewhere(&mut PosixFiles, &registry).unwrap());
    assert!(!judging_elsewhere(&mut PosixFiles, &dir.text("missing")).unwrap());
}

mod clocked {
    use super::*;
    use caim::native::{Clock, WatchPlan, Watched, watch_on};
    use std::sync::mpsc::{Receiver, Sender, channel};

    enum Step {
        Advance(f64),
        Deliver,
    }

    struct TestClock {
        now: f64,
        waiting: Sender<Option<f64>>,
        steps: Receiver<Step>,
    }

    impl Clock for TestClock {
        fn now(&mut self) -> f64 {
            self.now
        }

        fn wait(&mut self, queue: &Queue, timeout: Option<f64>) -> caim::error::Result<Vec<Event>> {
            self.waiting.send(timeout).expect("the test stopped listening");
            match self.steps.recv().expect("the test ended with the watch still waiting") {
                Step::Advance(seconds) => {
                    self.now += seconds;
                    Ok(Vec::new())
                }
                Step::Deliver => {
                    let events = queue.wait(Some(180.0))?;
                    assert!(!events.is_empty(), "no event before the hang guard ran out");
                    Ok(events)
                }
            }
        }
    }

    struct Run {
        waiting: Receiver<Option<f64>>,
        steps: Sender<Step>,
        watch: std::thread::JoinHandle<Watched>,
    }

    impl Run {
        fn start(idle: f64, plan: WatchPlan) -> Run {
            Self::with_watchers(idle, plan, String::new())
        }

        fn with_watchers(idle: f64, plan: WatchPlan, watchers: String) -> Run {
            let (waiting_tx, waiting) = channel();
            let (steps, steps_rx) = channel();
            let watch = std::thread::spawn(move || {
                let mut clock = TestClock { now: 0.0, waiting: waiting_tx, steps: steps_rx };
                let queue = Queue::new().unwrap();
                watch_on(&mut clock, &queue, Some(idle), &plan, "", &watchers).unwrap()
            });
            Run { waiting, steps, watch }
        }

        fn waits(&self) -> Option<Option<f64>> {
            self.waiting.recv().ok()
        }

        fn step(&self, step: Step) {
            self.steps.send(step).unwrap();
        }

        fn ended(self) -> Watched {
            assert_eq!(self.waits(), None, "the watch is still waiting");
            self.watch.join().unwrap()
        }
    }

    fn logs(paths: &[String]) -> WatchPlan {
        WatchPlan { logs: paths.to_vec(), ..WatchPlan::default() }
    }

    #[test]
    fn a_nested_run_returns_a_full_idle_interval_to_the_parent() {
        let dir = TempDir::new();
        let child = Waiting::start();
        let marker = dir.path(&format!("watchers/{}", child.pid()));
        fs::create_dir(dir.path("watchers")).unwrap();
        fs::write(&marker, "").unwrap();
        let run = Run::with_watchers(10.0, WatchPlan::default(), dir.text("watchers"));
        for _ in 0..3 {
            assert_eq!(run.waits(), Some(Some(10.0)));
            run.step(Step::Advance(10.0));
        }
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(9.0));
        assert_eq!(run.waits(), Some(Some(1.0)));
        fs::remove_file(marker).unwrap();
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(9.0));
        assert_eq!(run.waits(), Some(Some(1.0)));
        run.step(Step::Advance(1.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_nested_run_leaving_a_stale_registration_cannot_disable_the_parent_guard() {
        let dir = TempDir::new();
        let mut child = Waiting::start();
        fs::create_dir(dir.path("watchers")).unwrap();
        fs::write(dir.path(&format!("watchers/{}", child.pid())), "").unwrap();
        let run = Run::with_watchers(10.0, WatchPlan::default(), dir.text("watchers"));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(10.0));
        assert_eq!(run.waits(), Some(Some(10.0)));
        child.stop();
        assert_eq!(child.reap(), 0);
        run.step(Step::Advance(10.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_silent_log_stalls_after_the_idle_time() {
        let dir = TempDir::new();
        let log = dir.path("run.log");
        append(&log, b"started\n");
        let run = Run::start(10.0, logs(&[dir.text("run.log")]));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(9.0));
        assert_eq!(run.waits(), Some(Some(1.0)));
        run.step(Step::Advance(1.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_busy_log_returns_to_the_clock_between_read_budgets() {
        let dir = TempDir::new();
        let log = dir.path("run.log");
        fs::write(&log, "").unwrap();
        let run = Run::start(10.0, logs(&[dir.text("run.log")]));
        assert_eq!(run.waits(), Some(Some(10.0)));
        append(&log, &vec![b' '; caim::native::READ_BUDGET as usize]);
        append(&log, b"done\n");
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(0.0)));
        run.step(Step::Advance(4.0));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(10.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_deadline_scan_includes_late_chunks_of_an_existing_log() {
        let dir = TempDir::new();
        let log = dir.path("run.log");
        fs::write(&log, "").unwrap();
        let run = Run::start(10.0, logs(&[dir.text("run.log")]));
        assert_eq!(run.waits(), Some(Some(10.0)));
        append(&log, &vec![b' '; 3 * caim::native::READ_BUDGET as usize]);
        append(&log, b"done\n");
        run.step(Step::Advance(10.0));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(10.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_new_kind_of_line_restarts_the_idle_time() {
        let dir = TempDir::new();
        let log = dir.path("run.log");
        append(&log, b"started\n");
        let run = Run::start(10.0, logs(&[dir.text("run.log")]));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(6.0));
        assert_eq!(run.waits(), Some(Some(4.0)));
        append(&log, b"compiling the core\n");
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(10.0)), "progress at 6 s gives 10 s from there");
        run.step(Step::Advance(10.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_line_of_a_kind_already_seen_is_not_progress() {
        let dir = TempDir::new();
        let log = dir.path("run.log");
        append(&log, b"started\n");
        let run = Run::start(10.0, logs(&[dir.text("run.log")]));
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(6.0));
        assert_eq!(run.waits(), Some(Some(4.0)));
        append(&log, b"tick 1\n");
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(10.0)), "the first heartbeat is a new kind of line");
        run.step(Step::Advance(6.0));
        assert_eq!(run.waits(), Some(Some(4.0)));
        append(&log, b"tick 2\n");
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(4.0)), "the next one leaves the idle time where it was");
        run.step(Step::Advance(4.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }

    #[test]
    fn a_new_entry_in_a_declared_directory_is_progress() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path("jobs")).unwrap();
        let plan = WatchPlan { directories: vec![dir.text("jobs")], ..WatchPlan::default() };
        let run = Run::start(10.0, plan);
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(7.0));
        assert_eq!(run.waits(), Some(Some(3.0)));
        append(&dir.path("jobs/first.o"), b"\0");
        run.step(Step::Deliver);
        assert_eq!(run.waits(), Some(Some(10.0)));
        run.step(Step::Advance(10.0));
        assert_eq!(run.ended(), Watched::Stalled);
    }
}

mod supervised {
    use super::*;
    use caim::native::{Clock, Ended, Report, RunPlan, StopStep, WatchPlan, supervise_on};
    use std::ffi::CString;
    use std::sync::mpsc::{Receiver, Sender, channel};

    enum Step {
        Advance(f64),
        Deliver,
    }

    struct TestClock {
        now: f64,
        waiting: Sender<Option<f64>>,
        steps: Receiver<Step>,
    }

    impl Clock for TestClock {
        fn now(&mut self) -> f64 {
            self.now
        }

        fn wait(&mut self, queue: &Queue, timeout: Option<f64>) -> caim::error::Result<Vec<Event>> {
            self.waiting.send(timeout).expect("the test stopped listening");
            match self.steps.recv().expect("the test ended with the run still waiting") {
                Step::Advance(seconds) => {
                    self.now += seconds;
                    Ok(Vec::new())
                }
                Step::Deliver => {
                    let events = queue.wait(Some(180.0))?;
                    assert!(!events.is_empty(), "no event before the hang guard ran out");
                    Ok(events)
                }
            }
        }
    }

    fn quiet_command(dir: &TempDir, logs: &[&str]) -> RunPlan {
        let finish = CString::new(dir.text("finish.fifo")).unwrap();
        assert_eq!(unsafe { libc::mkfifo(finish.as_ptr(), 0o600) }, 0);
        append(&dir.path("run.log"), b"");
        append(&dir.path("editor.log"), b"");
        RunPlan {
            command: vec!["sh".into(), "-c".into(), format!("read line < '{}'", dir.text("finish.fifo"))],
            output: dir.text("run.log"),
            idle: Some(10.0),
            watch: WatchPlan { logs: logs.iter().map(|name| dir.text(name)).collect(), ..WatchPlan::default() },
            steps: vec![StopStep { signal: libc::SIGTERM, grace: 30.0 }],
            ..RunPlan::default()
        }
    }

    fn start(plan: RunPlan) -> (Receiver<Option<f64>>, Sender<Step>, std::thread::JoinHandle<Ended>) {
        let (waiting_tx, waiting) = channel();
        let (steps, steps_rx) = channel();
        let run = std::thread::spawn(move || {
            let mut clock = TestClock { now: 0.0, waiting: waiting_tx, steps: steps_rx };
            let report = Report {
                started: &mut |_| {},
                stalled: &mut |_| {},
                unavailable: &mut |_| {},
                stops: &mut std::io::sink(),
                output: &mut |_| {},
            };
            supervise_on(&mut clock, &plan, report).unwrap()
        });
        (waiting, steps, run)
    }

    #[test]
    fn a_hung_diagnostic_has_its_own_absolute_deadline() {
        let dir = TempDir::new();
        let mut plan = quiet_command(&dir, &[]);
        let marker = dir.path("running");
        fs::write(&marker, "").unwrap();
        plan.on_stall = Some(caim::native::StallHook {
            directory: Some(dir.text("")),
            ..caim::native::StallHook::shell("trap '' TERM; echo $$ > running; exec sleep 30".into())
        });
        let (waiting, steps, handle) = start(plan);
        assert_eq!(waiting.recv().unwrap(), Some(10.0));
        steps.send(Step::Advance(10.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(15.0));
        written(&marker);
        let pid = fs::read_to_string(marker).unwrap().trim().parse().unwrap();
        assert!(alive(pid));
        steps.send(Step::Advance(14.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(1.0));
        steps.send(Step::Advance(1.0)).unwrap();
        assert_eq!(handle.join().unwrap(), Ended::Stall(Some(143)));
        assert!(!alive(pid));
    }

    #[test]
    fn an_unguarded_run_waits_without_a_deadline_until_its_child_exits() {
        let dir = TempDir::new();
        let mut plan = quiet_command(&dir, &[]);
        plan.idle = None;
        let (waiting, steps, run) = start(plan);
        assert_eq!(waiting.recv().unwrap(), None);
        steps.send(Step::Advance(86400.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), None);
        fs::write(dir.path("finish.fifo"), "done\n").unwrap();
        while steps.send(Step::Deliver).is_ok() && waiting.recv().is_ok() {}
        assert_eq!(run.join().unwrap(), Ended::Exit(0));
    }

    #[test]
    fn a_run_kept_busy_by_a_declared_log_alone_is_not_stalled() {
        let dir = TempDir::new();
        let (waiting, steps, run) = start(quiet_command(&dir, &["run.log", "editor.log"]));
        assert_eq!(waiting.recv().unwrap(), Some(10.0));
        steps.send(Step::Advance(6.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(4.0));
        append(&dir.path("editor.log"), b"compiling the core\n");
        steps.send(Step::Deliver).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(10.0));
        steps.send(Step::Advance(6.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(4.0));
        append(&dir.path("editor.log"), b"linking the game\n");
        steps.send(Step::Deliver).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(10.0), "12 s of silent output and still running");
        fs::write(dir.path("finish.fifo"), "done\n").unwrap();
        steps.send(Step::Deliver).unwrap();
        while waiting.recv().is_ok() {
            steps.send(Step::Deliver).unwrap();
        }
        assert_eq!(run.join().unwrap(), Ended::Exit(0));
    }

    #[test]
    fn a_run_whose_log_is_not_declared_is_stalled() {
        let dir = TempDir::new();
        let (waiting, steps, run) = start(quiet_command(&dir, &["run.log"]));
        assert_eq!(waiting.recv().unwrap(), Some(10.0));
        steps.send(Step::Advance(6.0)).unwrap();
        assert_eq!(waiting.recv().unwrap(), Some(4.0));
        append(&dir.path("editor.log"), b"compiling the core\n");
        steps.send(Step::Advance(4.0)).unwrap();
        assert_eq!(run.join().unwrap(), Ended::Stall(Some(128 + libc::SIGTERM)));
    }
}
