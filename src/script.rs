use crate::error::{Error, FAILED, Result, USAGE, missing};
use crate::native::{self, Ended, Interest, Queue, Report, RunPlan, StopStep, Watch, WatchPlan};
use crate::waits::{LineWatch, absolute, stop_step};
use mlua::thread::ThreadStatus;
use mlua::{Function, Lua, MultiValue, Table, Thread, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;

pub const MODE: &str = "script";

const PRELUDE: &str = r#"
local start_task, mark = ...
local yield = coroutine.yield
local function begin_wait()
  if not coroutine.isyieldable() then error("a deferred function cannot wait", 4) end
  if mark then mark() end
end
local function wait(...)
  begin_wait()
  return yield(...)
end
function caim.exit(pid) return wait("exit", pid) end
function caim.first(pids) return wait("first", pids) end
function caim.line(path, pattern, pid) return wait("line", path, pattern, pid) end
function caim.join(id) return wait("join", id) end
function caim.usage(message) return wait("usage", message) end
function caim.invoke(name, args)
  begin_wait()
  return yield("exit", start_task(name, args))
end

local run = caim.run
function caim.run(spec)
  local ended, status = run(spec)
  if ended == "interrupted" and coroutine.isyieldable() then yield("interrupted") end
  return ended, status
end

local rank = { PASS = 0, FAIL = 1, VOID = 2 }
local names = { [0] = "PASS", "FAIL", "VOID" }
local Verdict = {}
Verdict.__index = Verdict

function caim.verdict()
  return setmetatable({ cases = {}, order = {}, expected = {} }, Verdict)
end

function Verdict:record(verdict, name)
  if type(name) ~= "string" then error("a case is named by a string", 2) end
  verdict = rank[verdict] and verdict or "VOID"
  local seen = self.cases[name]
  if seen == nil then self.order[#self.order + 1] = name end
  if seen == nil or rank[verdict] > rank[seen] then self.cases[name] = verdict end
  return self
end

function Verdict:pass(name) return self:record("PASS", name) end
function Verdict:fail(name) return self:record("FAIL", name) end
function Verdict:void(name) return self:record("VOID", name) end

function Verdict:expect(list)
  for _, name in ipairs(list) do self.expected[#self.expected + 1] = name end
  return self
end

function Verdict:finish()
  local listed, shown = {}, {}
  for _, name in ipairs(self.expected) do
    if not shown[name] then shown[name] = true; listed[#listed + 1] = name end
    if self.cases[name] == nil then self:record("VOID", name) end
  end
  for _, name in ipairs(self.order) do
    if not shown[name] then shown[name] = true; listed[#listed + 1] = name end
  end
  local worst, count = #listed == 0 and rank.VOID or rank.PASS, { PASS = 0, FAIL = 0, VOID = 0 }
  for _, name in ipairs(listed) do
    local verdict = self.cases[name]
    print(("VERDICT %s case=%s"):format(verdict, name))
    count[verdict] = count[verdict] + 1
    worst = math.max(worst, rank[verdict])
  end
  print(("VERDICT %s cases=%d pass=%d fail=%d void=%d"):format(names[worst], #listed, count.PASS, count.FAIL, count.VOID))
  return worst
end
"#;

const STOP_STEPS: [StopStep; 2] =
    [StopStep { signal: libc::SIGTERM, grace: 20.0 }, StopStep { signal: libc::SIGKILL, grace: 20.0 }];

#[derive(Default)]
struct Processes {
    children: BTreeMap<i32, Child>,
    exited: Vec<i32>,
    reaped: Vec<i32>,
}

impl Processes {
    fn adopt(&mut self, child: Child) -> i32 {
        let pid = child.id() as i32;
        self.exited.retain(|&gone| gone != pid);
        self.reaped.retain(|&gone| gone != pid);
        self.children.insert(pid, child);
        pid
    }

    fn mark_exited(&mut self, pid: i32) {
        if !self.exited.contains(&pid) {
            self.exited.push(pid);
        }
    }

    fn reap(&mut self, pid: i32) -> Result<Value> {
        let Some(mut child) = self.children.remove(&pid) else { return Ok(Value::Nil) };
        let status = child.wait().map_err(|error| Error::io("wait", error))?;
        self.reaped.push(pid);
        use std::os::unix::process::ExitStatusExt;
        let code = status.code().map_or_else(|| 128 + i64::from(status.signal().unwrap_or(0)), i64::from);
        Ok(Value::Integer(code))
    }
}

#[derive(Default)]
struct Shared {
    processes: Processes,
    started: Vec<(u64, Function)>,
    next: u64,
    deferred: Vec<Function>,
    interrupted: Option<i32>,
    trace: bool,
    at: Option<String>,
}

fn waiting_line(lua: &Lua) -> Option<String> {
    let frame = |level| {
        lua.inspect_stack(level, |debug| (debug.source().source.map(|name| name.into_owned()), debug.current_line()))
    };
    (1..).map_while(frame).find_map(|(name, line)| {
        let name = name?;
        let file = name.strip_prefix('@').or_else(|| name.strip_prefix('='))?;
        Some(format!("{file}:{}", line?))
    })
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Nil => "nil".to_string(),
        Value::Boolean(flag) => flag.to_string(),
        Value::Integer(number) => number.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.to_string_lossy(),
        other => other.type_name().to_string(),
    }
}

fn show<'a>(values: impl Iterator<Item = &'a Value>) -> String {
    let one = |value: &Value| match value {
        Value::Table(table) if table.raw_len() > 0 => {
            let items: Vec<Value> = table.sequence_values::<Value>().filter_map(|item| item.ok()).collect();
            items.iter().map(scalar).collect::<Vec<_>>().join(",")
        }
        other => scalar(other),
    };
    values.map(one).collect::<Vec<_>>().join(" ")
}

fn default_signals(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            for signal in native::TERMINATION.into_iter().chain([libc::SIGTSTP, libc::SIGCHLD]) {
                libc::signal(signal, libc::SIG_DFL);
            }
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            Ok(())
        });
    }
}

fn stall_hook(value: Value) -> mlua::Result<Option<native::StallHook>> {
    let invalid = || mlua::Error::runtime("run takes on_stall, a nonempty shell command or argument list");
    let text = |value: Value| {
        let Value::String(string) = value else { return Err(invalid()) };
        let text = string.to_str().map_err(|_| invalid())?;
        if text.contains('\0') {
            return Err(invalid());
        }
        Ok(text.to_owned())
    };
    match value {
        Value::Nil => Ok(None),
        Value::String(_) => {
            let command = text(value)?;
            if command.trim().is_empty() {
                return Err(invalid());
            }
            Ok(Some(native::StallHook::shell(command)))
        }
        Value::Table(args) => {
            let command = args.sequence_values::<Value>().map(|v| text(v?)).collect::<mlua::Result<Vec<_>>>()?;
            if command.first().is_none_or(|name| name.trim().is_empty())
                || args.pairs::<Value, Value>().count() != command.len()
            {
                return Err(invalid());
            }
            Ok(Some(native::StallHook { command, ..Default::default() }))
        }
        _ => Err(invalid()),
    }
}

fn run_plan(spec: &Table, inherited_idle: Option<&str>) -> mlua::Result<RunPlan> {
    let command: Vec<String> = spec.sequence_values::<String>().collect::<mlua::Result<_>>()?;
    if command.is_empty() {
        return Err(mlua::Error::runtime("run needs a command"));
    }
    let output = spec
        .get::<Option<String>>("output")?
        .ok_or_else(|| mlua::Error::runtime("run needs output, the file for the command's output"))?;
    let positive = |seconds: &f64| seconds.is_finite() && *seconds > 0.0;
    let idle = match (spec.get::<Option<f64>>("idle")?, inherited_idle) {
        (Some(idle), _) => Some(idle)
            .filter(positive)
            .ok_or_else(|| mlua::Error::runtime("run takes idle, a positive number of seconds"))?,
        (None, Some(text)) => text.parse::<f64>().ok().filter(positive).ok_or_else(|| {
            mlua::Error::runtime(format!("run: CAIM_STALL_SECONDS={text:?} is not a positive number"))
        })?,
        (None, None) => crate::progress::STALL_SECONDS,
    };
    let output = absolute(&output).map_err(|error| mlua::Error::runtime(format!("run: {error}")))?;
    let paths = |key: &str| -> mlua::Result<Vec<String>> {
        let given = spec
            .get::<Option<Vec<String>>>(key)
            .map_err(|_| mlua::Error::runtime(format!("run takes {key}, a list of paths")))?;
        given
            .unwrap_or_default()
            .iter()
            .map(|path| absolute(path).map_err(|error| mlua::Error::runtime(format!("run: {key}: {error}"))))
            .collect()
    };
    let mut logs = vec![output.clone()];
    logs.extend(paths("logs")?);
    let directories = paths("dirs")?;
    let mut environment = Vec::new();
    if let Some(env) = spec.get::<Option<Table>>("env")? {
        for pair in env.pairs::<String, String>() {
            environment.push(pair?);
        }
    }
    Ok(RunPlan {
        command,
        output: output.clone(),
        idle: Some(idle),
        on_stall: stall_hook(spec.get("on_stall")?)?,
        watch: WatchPlan { logs, directories, ..WatchPlan::default() },
        steps: steps(spec.get("steps")?)?,
        environment,
        ..RunPlan::default()
    })
}

fn steps(given: Option<Vec<String>>) -> mlua::Result<Vec<StopStep>> {
    match given {
        None => Ok(STOP_STEPS.to_vec()),
        Some(given) if given.is_empty() => Err(mlua::Error::runtime("stop needs at least one step")),
        Some(given) => given
            .iter()
            .map(|step| stop_step(step))
            .collect::<Result<_>>()
            .map_err(|error| mlua::Error::runtime(error.to_string())),
    }
}

enum Target {
    Open { watch: LineWatch, _registered: Watch },
    Absent { path: String, pattern: String, _registered: Watch },
}

enum Wait {
    Exit(i32),
    First(Vec<i32>),
    Line { target: Target, pid: Option<i32> },
    Join(u64),
}

struct Parked {
    id: u64,
    thread: Thread,
    wait: Wait,
}

fn lua_error(error: mlua::Error) -> Error {
    Error::Unavailable(format!("lua: {error}"))
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        None | Some(0) => "/".to_string(),
        Some(slash) => path[..slash].to_string(),
    }
}

fn nearest_directory(path: &str) -> Result<String> {
    let mut ancestor = parent_of(path);
    loop {
        match std::fs::metadata(&ancestor) {
            Ok(info) if info.is_dir() => return Ok(ancestor),
            Ok(_) => {}
            Err(error) if missing(&error) => {}
            Err(error) => return Err(Error::io(format!("stat {ancestor}"), error)),
        }
        ancestor = parent_of(&ancestor);
    }
}

impl Target {
    fn new(queue: &Queue, path: &str, pattern: &str) -> Result<Target> {
        let path = absolute(path)?;
        if let Some(opened) = Self::open(queue, &path, pattern)? {
            return Ok(opened);
        }
        regex::bytes::Regex::new(pattern)
            .map_err(|error| Error::Usage(format!("invalid regular expression: {error}")))?;
        let anchor = nearest_directory(&path)?;
        Self::watching(queue, path, pattern, anchor)
    }

    fn open(queue: &Queue, path: &str, pattern: &str) -> Result<Option<Target>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(Error::io(format!("open {path}"), error)),
        };
        let watch = LineWatch::from_file(path, file, pattern, None)?;
        let registered = queue
            .watch_file(&watch.file, Interest::Written)
            .map_err(|error| Error::io(format!("watch {path}"), error))?;
        Ok(Some(Target::Open { watch, _registered: registered }))
    }

    fn watching(queue: &Queue, path: String, pattern: &str, mut anchor: String) -> Result<Target> {
        loop {
            let registered = match queue.watch(Path::new(&anchor), true, Interest::Ancestor) {
                Ok(registered) => registered,
                Err(error) if missing(&error) => {
                    anchor = nearest_directory(&path)?;
                    continue;
                }
                Err(error) => return Err(Error::io(format!("watch {anchor}"), error)),
            };
            if let Some(opened) = Self::open(queue, &path, pattern)? {
                return Ok(opened);
            }
            let current = nearest_directory(&path)?;
            if current == anchor {
                return Ok(Target::Absent { path, pattern: pattern.to_string(), _registered: registered });
            }
            anchor = current;
        }
    }

    fn matches(&mut self, queue: &Queue) -> Result<bool> {
        if let Target::Absent { path, pattern, .. } = self {
            *self = Self::new(queue, path, pattern)?;
        }
        match self {
            Target::Open { watch, .. } => watch.matches(),
            Target::Absent { .. } => Ok(false),
        }
    }
}

fn arguments(lua: &Lua) -> mlua::Result<Table> {
    let args = lua.create_table()?;
    for (name, value) in std::env::vars() {
        if let Some(rest) = name.strip_prefix("CAIM_ARG_") {
            args.set(rest.to_ascii_lowercase(), value)?;
        }
    }
    Ok(args)
}

fn install(lua: &Lua, shared: &Rc<RefCell<Shared>>, directory: &str) -> mlua::Result<()> {
    let caim = lua.create_table()?;
    caim.set("args", arguments(lua)?)?;
    caim.set("task", std::env::var("CAIM_TASK").unwrap_or_default())?;

    let spawning = shared.clone();
    caim.set(
        "spawn",
        lua.create_function(move |_, spec: Table| {
            let argv: Vec<String> = spec.sequence_values::<String>().collect::<mlua::Result<_>>()?;
            let Some((program, rest)) = argv.split_first() else {
                return Err(mlua::Error::runtime("spawn needs a command"));
            };
            let mut command = Command::new(program);
            command.args(rest).stdin(Stdio::null());
            default_signals(&mut command);
            if let Some(path) = spec.get::<Option<String>>("output")? {
                let file = File::create(&path).map_err(|error| mlua::Error::runtime(format!("{path}: {error}")))?;
                command.stdout(file.try_clone().map_err(mlua::Error::external)?).stderr(file);
            }
            if let Some(env) = spec.get::<Option<Table>>("env")? {
                for pair in env.pairs::<String, String>() {
                    let (key, value) = pair?;
                    command.env(key, value);
                }
            }
            let child = command.spawn().map_err(|error| mlua::Error::runtime(format!("{program}: {error}")))?;
            Ok(spawning.borrow_mut().processes.adopt(child))
        })?,
    )?;

    let starting = shared.clone();
    caim.set(
        "go",
        lua.create_function(move |_, function: Function| {
            let mut shared = starting.borrow_mut();
            shared.next += 1;
            let id = shared.next;
            shared.started.push((id, function));
            Ok(id)
        })?,
    )?;

    caim.set(
        "declare",
        lua.create_function(|_, (kind, path): (String, String)| {
            if kind != "log" && kind != "dir" {
                return Err(mlua::Error::runtime("declare takes \"log\" or \"dir\""));
            }
            let Ok(declared) = std::env::var("CAIM_DECLARED") else { return Ok(false) };
            let path = absolute(&path).map_err(|error| mlua::Error::runtime(error.to_string()))?;
            let mut file = OpenOptions::new().append(true).open(&declared).map_err(mlua::Error::external)?;
            writeln!(file, "{kind} {path}").map_err(mlua::Error::external)?;
            Ok(true)
        })?,
    )?;

    let deferring = shared.clone();
    caim.set(
        "defer",
        lua.create_function(move |_, function: Function| {
            deferring.borrow_mut().deferred.push(function);
            Ok(())
        })?,
    )?;

    caim.set(
        "stop",
        lua.create_function(|_, (pid, given): (Value, Option<Vec<String>>)| {
            let pid = process_id("stop", Some(pid)).map_err(|error| mlua::Error::runtime(error.to_string()))?;
            let left = native::stop(0, &[pid], &steps(given)?, &mut std::io::stderr())
                .map_err(|error| mlua::Error::runtime(error.to_string()))?;
            Ok(left == 0)
        })?,
    )?;

    let running = shared.clone();
    caim.set(
        "run",
        lua.create_function(move |_, spec: Table| {
            let mut plan = run_plan(&spec, std::env::var("CAIM_STALL_SECONDS").ok().as_deref())?;
            plan.registration = std::env::var("CAIM_WATCHERS").unwrap_or_default();
            let idle = plan.idle.unwrap_or(crate::progress::STALL_SECONDS);
            File::create(&plan.output)
                .map_err(|error| mlua::Error::runtime(format!("run: {}: {error}", plan.output)))?;
            let ended = native::supervise(
                &plan,
                Report {
                    started: &mut |_| {},
                    stalled: &mut |pid| eprintln!("{}", native::stall_message(pid, idle)),
                    unavailable: &mut |error| eprintln!("caim: the watch failed: {error}"),
                    stops: &mut std::io::stderr(),
                    output: &mut |_| {},
                },
            )
            .map_err(|error| mlua::Error::runtime(format!("run: {error}")))?;
            let reaped = |status: Option<i32>| status.map(i64::from);
            Ok(match ended {
                Ended::Exit(status) => ("exit", Some(i64::from(status))),
                Ended::Stall(status) => ("stall", reaped(status)),
                Ended::Interrupted(signal, _) => {
                    running.borrow_mut().interrupted = Some(signal);
                    ("interrupted", Some(i64::from(signal)))
                }
                Ended::Unavailable(_, status) => ("unavailable", reaped(status)),
            })
        })?,
    )?;

    caim.set(
        "lines",
        lua.create_function(|lua, (path, pattern): (String, String)| {
            let pattern = regex::Regex::new(&pattern)
                .map_err(|error| mlua::Error::runtime(format!("invalid regular expression: {error}")))?;
            let text = match std::fs::read(&path) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) if missing(&error) => String::new(),
                Err(error) => return Err(mlua::Error::runtime(format!("{path}: {error}"))),
            };
            let mut rows: VecDeque<Vec<String>> = VecDeque::new();
            for line in text.lines() {
                if let Some(found) = pattern.captures(line) {
                    let mut row = vec![line.to_string()];
                    row.extend(found.iter().skip(1).map(|group| group.map_or_else(String::new, |m| m.as_str().into())));
                    rows.push_back(row);
                }
            }
            lua.create_function_mut(move |_, ()| Ok(mlua::Variadic::from_iter(rows.pop_front().unwrap_or_default())))
        })?,
    )?;

    caim.set(
        "flags",
        lua.create_function(|lua, (args, spec): (Table, Table)| {
            let mut options: Vec<(String, String)> = spec.pairs::<String, String>().collect::<mlua::Result<_>>()?;
            options.sort();
            let words = lua.create_table()?;
            for (name, option) in options {
                if let Some(value) = args.get::<Option<String>>(name)?.filter(|value| !value.is_empty()) {
                    words.push(option)?;
                    words.push(value)?;
                }
            }
            Ok(words)
        })?,
    )?;

    caim.set(
        "env",
        lua.create_function(|_, (name, default): (String, Option<String>)| {
            let variable = name.to_ascii_uppercase().replace('-', "_");
            let found = [format!("CAIM_ARG_{variable}"), variable]
                .iter()
                .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()));
            Ok(found.or(default))
        })?,
    )?;

    let root = match crate::tasks::root() {
        Ok(root) => root,
        Err(_) => std::env::current_dir().map_err(mlua::Error::external)?,
    };
    caim.set("root", root.to_string_lossy().into_owned())?;

    caim.set(
        "abs",
        lua.create_function(|_, path: String| {
            crate::waits::resolved(&path).map_err(|error| mlua::Error::runtime(format!("abs: {error}")))
        })?,
    )?;

    caim.set(
        "hash",
        lua.create_function(|lua, paths: Vec<String>| {
            Ok(match crate::digests::stamp(&paths) {
                Ok(text) => MultiValue::from_vec(vec![Value::String(lua.create_string(text)?)]),
                Err(why) => MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(why)?)]),
            })
        })?,
    )?;

    caim.set(
        "fresh",
        lua.create_function(|lua, stamps: Vec<String>| {
            let stale = lua.create_table()?;
            let entry = |list: &str, path: Option<&str>| -> mlua::Result<Table> {
                let entry = lua.create_table()?;
                entry.set("list", list)?;
                entry.set("path", path)?;
                Ok(entry)
            };
            let (present, absent): (Vec<String>, Vec<String>) =
                stamps.into_iter().partition(|stamp| Path::new(stamp).is_file());
            for stamp in &absent {
                stale.push(entry(stamp, None)?)?;
            }
            let entries =
                crate::digests::stale_entries(&present).map_err(|error| mlua::Error::runtime(error.to_string()))?;
            for (index, path) in entries {
                stale.push(entry(&present[index], Some(&path))?)?;
            }
            Ok((stale.is_empty(), stale))
        })?,
    )?;

    let package: Table = lua.globals().get("package")?;
    let places = [directory.to_string(), format!("{}/lua", root.to_string_lossy())];
    let path: Vec<String> =
        places.iter().flat_map(|place| [format!("{place}/?.lua"), format!("{place}/?/init.lua")]).collect();
    package.set("path", path.join(";"))?;
    package.set("cpath", "")?;

    let starting = shared.clone();
    let start_task = lua.create_function(move |_, (name, args): (String, Option<Table>)| {
        let mut options: Vec<(String, Value)> = match args {
            Some(args) => args.pairs::<String, Value>().collect::<mlua::Result<_>>()?,
            None => Vec::new(),
        };
        options.sort_by(|a, b| a.0.cmp(&b.0));
        let mut command = Command::new(std::env::current_exe().map_err(mlua::Error::external)?);
        command.arg(&name).stdin(Stdio::null());
        for (key, value) in options {
            match value {
                Value::Boolean(true) => command.arg(format!("--{key}")),
                Value::Boolean(false) | Value::Nil => continue,
                Value::String(text) => command.arg(format!("--{key}={}", text.to_str()?)),
                Value::Integer(number) => command.arg(format!("--{key}={number}")),
                Value::Number(number) => command.arg(format!("--{key}={number}")),
                _ => return Err(mlua::Error::runtime(format!("{key}: an argument is a string, number or boolean"))),
            };
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CAIM_ARG_") {
                command.env_remove(key);
            }
        }
        default_signals(&mut command);
        let child = command.spawn().map_err(|error| mlua::Error::runtime(format!("caim {name}: {error}")))?;
        Ok(starting.borrow_mut().processes.adopt(child))
    })?;

    let marking = shared.clone();
    let traced = shared.borrow().trace;
    let mark = if traced {
        Some(lua.create_function(move |lua, ()| {
            marking.borrow_mut().at = waiting_line(lua);
            Ok(())
        })?)
    } else {
        None
    };

    lua.globals().set("caim", caim)?;
    lua.load(PRELUDE).set_name("prelude").call::<()>((start_task, mark))
}

fn chunk_name(path: &str) -> String {
    let under = std::env::current_dir().ok().and_then(|current| {
        let current = std::fs::canonicalize(current).ok()?;
        let file = std::fs::canonicalize(path).ok()?;
        file.strip_prefix(&current).ok().map(|rest| rest.to_string_lossy().into_owned())
    });
    format!("@{}", under.unwrap_or_else(|| path.to_string()))
}

fn compile(lua: &Lua, path: &str) -> Result<Function> {
    let source = std::fs::read_to_string(path).map_err(|error| Error::io(format!("read {path}"), error))?;
    lua.load(source).set_name(chunk_name(path)).into_function().map_err(lua_error)
}

fn check(paths: &[String]) -> Result<i32> {
    if paths.is_empty() {
        return Err(Error::Usage("--check expected FILE...".into()));
    }
    let lua = Lua::new();
    let mut status = 0;
    for path in paths {
        if let Err(error) = compile(&lua, path) {
            eprintln!("caim script: {error}");
            status = FAILED;
        }
    }
    Ok(status)
}

const TYPES: &str = include_str!("caim.d.lua");

pub fn dispatch(args: &[String]) -> Result<i32> {
    match args.get(1).map(String::as_str) {
        Some("--check") => return check(&args[2..]),
        Some("--types") if args.len() == 2 => {
            print!("{TYPES}");
            return Ok(0);
        }
        _ => {}
    }
    let [_, path] = args else { return Err(Error::Usage("expected FILE, --check FILE... or --types".into())) };
    if std::env::var_os("CAIM_TASK").is_none() {
        warn_of_requires(path);
    }
    let lua = Lua::new();
    let main = compile(&lua, path)?;
    let trace = std::env::var_os("CAIM_SCRIPT_TRACE").is_some_and(|value| !value.is_empty());
    let shared = Rc::new(RefCell::new(Shared { trace, ..Shared::default() }));
    let full = absolute(path)?;
    let directory = full.rfind('/').map_or("/".to_string(), |slash| full[..slash.max(1)].to_string());
    install(&lua, &shared, &directory).map_err(lua_error)?;
    let ended = drive(&lua, &shared, main);
    loop {
        let Some(function) = shared.borrow_mut().deferred.pop() else { break };
        if let Err(error) = function.call::<()>(()) {
            eprintln!("caim script: a deferred function failed: {error}");
        }
    }
    ended
}

fn warn_of_requires(path: &str) {
    let (Ok(script), Ok(tasks)) = (std::fs::canonicalize(path), crate::tasks::load()) else { return };
    for task in tasks.values() {
        if task.declaration.script.is_none() || task.declaration.requires.is_empty() {
            continue;
        }
        if task.command.get(2).and_then(|own| std::fs::canonicalize(own).ok()).as_ref() != Some(&script) {
            continue;
        }
        let required: Vec<&str> =
            task.declaration.requires.iter().map(|requirement| requirement.task.as_str()).collect();
        eprintln!(
            "caim script: {path} is the script of {}, which requires {}; those did not run, as `caim {}` would run them",
            task.name,
            required.join(", "),
            task.name
        );
    }
}

fn integer(value: Option<Value>) -> Option<i32> {
    match value {
        Some(Value::Integer(number)) => i32::try_from(number).ok(),
        _ => None,
    }
}

fn process_id(operation: &str, value: Option<Value>) -> Result<i32> {
    integer(value)
        .filter(|pid| *pid > 0)
        .ok_or_else(|| Error::Usage(format!("{operation} needs a positive integer pid")))
}

fn text(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => text.to_str().ok().map(|text| text.to_string()),
        _ => None,
    }
}

fn drive(lua: &Lua, shared: &Rc<RefCell<Shared>>, main: Function) -> Result<i32> {
    let queue = Queue::new()?;
    queue.termination()?;
    let mut ready: VecDeque<(u64, Thread, MultiValue)> =
        VecDeque::from([(0, lua.create_thread(main).map_err(lua_error)?, MultiValue::new())]);
    let mut parked: Vec<Parked> = Vec::new();
    let mut finished: BTreeMap<u64, MultiValue> = BTreeMap::new();
    let trace = shared.borrow().trace;
    let mut begun: Vec<u64> = Vec::new();

    loop {
        while let Some((id, thread, input)) = ready.pop_front() {
            if trace && begun.contains(&id) {
                eprintln!("caim trace: {id} wakes with {}", show(input.iter()));
            } else if trace {
                begun.push(id);
                eprintln!("caim trace: {id} starts");
            }
            let output = match thread.resume::<MultiValue>(input) {
                Ok(output) => output,
                Err(error) => {
                    eprintln!("caim script: {error}");
                    return Ok(FAILED);
                }
            };
            let started = std::mem::take(&mut shared.borrow_mut().started);
            for (id, function) in started {
                ready.push_back((id, lua.create_thread(function).map_err(lua_error)?, MultiValue::new()));
            }
            if let Some(signal) = shared.borrow().interrupted {
                return Ok(128 + signal);
            }
            if thread.status() != ThreadStatus::Resumable {
                if trace && output.is_empty() {
                    eprintln!("caim trace: {id} ends");
                } else if trace {
                    eprintln!("caim trace: {id} ends with {}", show(output.iter()));
                }
                if id == 0 {
                    return Ok(match output.front() {
                        Some(Value::Integer(code)) => *code as i32,
                        _ => 0,
                    });
                }
                let mut index = 0;
                while index < parked.len() {
                    if matches!(parked[index].wait, Wait::Join(target) if target == id) {
                        let waiter = parked.remove(index);
                        ready.push_back((waiter.id, waiter.thread, output.clone()));
                    } else {
                        index += 1;
                    }
                }
                finished.insert(id, output);
                continue;
            }
            if trace {
                let at = shared.borrow_mut().at.take().map_or_else(String::new, |at| format!(" at {at}"));
                eprintln!("caim trace: {id} waits {}{at}", show(output.iter()));
            }
            let mut values = output.into_iter();
            let Some(kind) = text(values.next()) else {
                eprintln!("caim script: a coroutine yielded something other than a caim wait");
                return Ok(FAILED);
            };
            match kind.as_str() {
                "exit" => {
                    let pid = process_id("exit", values.next())?;
                    let gone = shared.borrow().processes.exited.contains(&pid) || !queue.process(pid)?;
                    if gone {
                        let mut shared = shared.borrow_mut();
                        shared.processes.mark_exited(pid);
                        let code = shared.processes.reap(pid)?;
                        ready.push_back((id, thread, MultiValue::from_vec(vec![code])));
                    } else {
                        parked.push(Parked { id, thread, wait: Wait::Exit(pid) });
                    }
                }
                "first" => {
                    let Some(Value::Table(list)) = values.next() else {
                        return Err(Error::Usage("first needs a list of pids".into()));
                    };
                    let pids = list
                        .sequence_values::<Value>()
                        .map(|value| process_id("first", Some(value.map_err(lua_error)?)))
                        .collect::<Result<Vec<_>>>()?;
                    if pids.is_empty() {
                        return Err(Error::Usage("first needs a list of pids".into()));
                    }
                    for &pid in &pids {
                        if !shared.borrow().processes.exited.contains(&pid) && !queue.process(pid)? {
                            shared.borrow_mut().processes.mark_exited(pid);
                        }
                    }
                    parked.push(Parked { id, thread, wait: Wait::First(pids) });
                }
                "line" => {
                    let path = text(values.next()).ok_or_else(|| Error::Usage("line needs a path".into()))?;
                    let pattern = text(values.next()).ok_or_else(|| Error::Usage("line needs a pattern".into()))?;
                    let pid = match values.next() {
                        None | Some(Value::Nil) => None,
                        value => Some(process_id("line", value)?),
                    };
                    if let Some(pid) = pid
                        && !shared.borrow().processes.exited.contains(&pid)
                        && !queue.process(pid)?
                    {
                        shared.borrow_mut().processes.mark_exited(pid);
                    }
                    let target = Target::new(&queue, &path, &pattern)?;
                    parked.push(Parked { id, thread, wait: Wait::Line { target, pid } });
                }
                "join" => {
                    let target = integer(values.next()).ok_or_else(|| Error::Usage("join needs an id".into()))? as u64;
                    match finished.get(&target) {
                        Some(output) => ready.push_back((id, thread, output.clone())),
                        None => parked.push(Parked { id, thread, wait: Wait::Join(target) }),
                    }
                }
                "usage" => {
                    let message = text(values.next()).ok_or_else(|| Error::Usage("usage needs a message".into()))?;
                    eprintln!("{message}");
                    return Ok(USAGE);
                }
                other => return Err(Error::Usage(format!("unknown wait {other}"))),
            }
        }

        let mut index = 0;
        while index < parked.len() {
            let settled = match &mut parked[index].wait {
                Wait::Exit(pid) if shared.borrow().processes.exited.contains(pid) => {
                    Some(shared.borrow_mut().processes.reap(*pid)?)
                }
                Wait::First(pids) => {
                    let processes = &shared.borrow().processes;
                    pids.iter().find(|pid| processes.exited.contains(pid)).map(|&pid| Value::Integer(pid.into()))
                }
                Wait::Line { target, pid } => {
                    if target.matches(&queue)? {
                        Some(Value::Boolean(true))
                    } else if pid.is_some_and(|pid| shared.borrow().processes.exited.contains(&pid)) {
                        Some(Value::Boolean(false))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            match settled {
                Some(value) => {
                    let waiter = parked.remove(index);
                    ready.push_back((waiter.id, waiter.thread, MultiValue::from_vec(vec![value])));
                }
                None => index += 1,
            }
        }
        {
            let mut shared = shared.borrow_mut();
            let processes = &mut shared.processes;
            let waited: Vec<i32> = parked
                .iter()
                .flat_map(|waiter| match &waiter.wait {
                    Wait::Exit(pid) => vec![*pid],
                    Wait::First(pids) => pids.clone(),
                    Wait::Line { pid, .. } => pid.iter().copied().collect(),
                    Wait::Join(_) => Vec::new(),
                })
                .collect();
            let forgotten: Vec<i32> = processes.reaped.iter().copied().filter(|pid| !waited.contains(pid)).collect();
            processes.reaped.retain(|pid| waited.contains(pid));
            processes.exited.retain(|pid| !forgotten.contains(pid));
        }
        if !ready.is_empty() {
            continue;
        }
        if parked.iter().all(|waiter| matches!(waiter.wait, Wait::Join(_))) {
            eprintln!("caim script: every coroutine is waiting on another; nothing can wake them");
            return Ok(FAILED);
        }
        let events = match queue.wait(None) {
            Ok(events) => events,
            Err(Error::Interrupted(signal)) => return Ok(128 + signal),
            Err(error) => return Err(error),
        };
        for event in events {
            if let Some(pid) = native::exited_pid(&event) {
                shared.borrow_mut().processes.mark_exited(pid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_of(source: &str) -> mlua::Result<RunPlan> {
        let lua = Lua::new();
        let spec: Table = lua.load(source).eval()?;
        run_plan(&spec, None)
    }

    struct Scratch(String);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let temporary = std::env::temp_dir().to_string_lossy().trim_end_matches('/').to_string();
            let path = format!("{temporary}/caim-{name}-{}", std::process::id());
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_line_wait_opens_a_file_made_before_its_watch_was_in_place() {
        let scratch = Scratch::new("line-opens");
        let path = format!("{}/a/b/run.log", scratch.0);
        let anchor = nearest_directory(&path).unwrap();
        std::fs::create_dir_all(format!("{}/a/b", scratch.0)).unwrap();
        std::fs::write(&path, "ALL DONE\n").unwrap();
        let queue = Queue::new().unwrap();
        let mut target = Target::watching(&queue, path, "^ALL DONE", anchor).unwrap();
        assert!(matches!(target, Target::Open { .. }), "the file is there, but the wait still watches above it");
        assert!(target.matches(&queue).unwrap());
    }

    #[test]
    fn a_line_wait_follows_directories_made_before_its_watch_was_in_place() {
        let scratch = Scratch::new("line-follows");
        let path = format!("{}/a/b/run.log", scratch.0);
        let anchor = nearest_directory(&path).unwrap();
        std::fs::create_dir_all(format!("{}/a/b", scratch.0)).unwrap();
        let queue = Queue::new().unwrap();
        let mut target = Target::watching(&queue, path.clone(), "^ALL DONE", anchor).unwrap();
        std::fs::write(&path, "ALL DONE\n").unwrap();
        assert!(!queue.wait(Some(0.0)).unwrap().is_empty(), "writing the file woke nothing");
        assert!(target.matches(&queue).unwrap());
    }

    #[test]
    fn a_line_wait_follows_a_replacement_parent_at_the_same_path() {
        let scratch = Scratch::new("line-replaced");
        let parent = format!("{}/work", scratch.0);
        let path = format!("{parent}/run.log");
        std::fs::create_dir(&parent).unwrap();
        let queue = Queue::new().unwrap();
        let mut target = Target::new(&queue, &path, "^READY$").unwrap();
        std::fs::rename(&parent, format!("{}/old", scratch.0)).unwrap();
        std::fs::create_dir(&parent).unwrap();
        assert!(!queue.wait(Some(0.0)).unwrap().is_empty());
        assert!(!target.matches(&queue).unwrap());
        assert!(queue.wait(Some(0.0)).unwrap().is_empty());
        std::fs::write(path, "READY\n").unwrap();
        assert!(!queue.wait(Some(0.0)).unwrap().is_empty(), "the replacement parent woke nothing");
        assert!(target.matches(&queue).unwrap());
    }

    #[test]
    fn a_line_wait_recovers_when_its_parent_disappears_before_registration() {
        let scratch = Scratch::new("line-parent-gone");
        let parent = format!("{}/work", scratch.0);
        let path = format!("{parent}/run.log");
        std::fs::create_dir(&parent).unwrap();
        let anchor = nearest_directory(&path).unwrap();
        std::fs::remove_dir(&parent).unwrap();
        let queue = Queue::new().unwrap();
        let mut target = Target::watching(&queue, path.clone(), "^READY$", anchor).unwrap();
        std::fs::create_dir(&parent).unwrap();
        assert!(!queue.wait(Some(0.0)).unwrap().is_empty());
        assert!(!target.matches(&queue).unwrap());
        std::fs::write(path, "READY\n").unwrap();
        assert!(!queue.wait(Some(0.0)).unwrap().is_empty());
        assert!(target.matches(&queue).unwrap());
    }

    #[test]
    fn a_run_selects_its_idle_from_the_script_then_the_task_then_the_default() {
        let lua = Lua::new();
        let spec: Table = lua.load(r#"return { "true", output = "run.log" }"#).eval().unwrap();
        assert_eq!(run_plan(&spec, None).unwrap().idle, Some(180.0));
        assert_eq!(run_plan(&spec, Some("0.25")).unwrap().idle, Some(0.25));
        spec.set("idle", 2).unwrap();
        assert_eq!(run_plan(&spec, Some("0.25")).unwrap().idle, Some(2.0));
        assert_eq!(run_plan(&spec, Some("bad")).unwrap().idle, Some(2.0));
    }

    #[test]
    fn a_run_watches_its_output_first_then_the_logs_and_dirs_it_names() {
        let plan = plan_of(
            r#"return { "true", output = "/work/run.log", idle = 60,
                        logs = { "/work/editor.log", "/work/import.log" }, dirs = { "/work/out" } }"#,
        )
        .unwrap();
        assert_eq!(plan.watch.logs, vec!["/work/run.log", "/work/editor.log", "/work/import.log"]);
        assert_eq!(plan.watch.directories, vec!["/work/out"]);
    }

    #[test]
    fn relative_logs_and_dirs_are_made_absolute_as_output_is() {
        let plan = plan_of(r#"return { "true", output = "run.log", idle = 60, logs = { "a.log" }, dirs = { "out" } }"#)
            .unwrap();
        let here = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        assert_eq!(plan.watch.logs, vec![format!("{here}/run.log"), format!("{here}/a.log")]);
        assert_eq!(plan.watch.directories, vec![format!("{here}/out")]);
    }

    #[test]
    fn logs_and_dirs_are_lists_of_paths() {
        for source in [
            r#"return { "true", output = "/work/run.log", idle = 60, logs = "/work/a.log" }"#,
            r#"return { "true", output = "/work/run.log", idle = 60, dirs = { {} } }"#,
            r#"return { "true", output = "/work/run.log", idle = 60, logs = { "" } }"#,
        ] {
            assert!(plan_of(source).is_err(), "{source}");
        }
    }
}
