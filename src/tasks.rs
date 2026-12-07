use crate::concurrency::{self, Concurrency, Holder, Outcome};
use crate::error::{BUSY, CANNOT_EXECUTE, CONFIG, Error, FAILED, NOT_FOUND, OK, Result, STALLED, USAGE, not_started};
use crate::native::{self, Ended, Report, RunPlan, StopStep, WatchPlan};
use regex::Regex;
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const STOP_STEPS: [StopStep; 2] =
    [StopStep { signal: libc::SIGTERM, grace: 20.0 }, StopStep { signal: libc::SIGKILL, grace: 20.0 }];

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    #[serde(default)]
    pub logs: Vec<String>,
    #[serde(default)]
    pub dirs: Vec<String>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Arg {
    pub name: String,
    pub help: String,
    #[serde(default)]
    pub choices: Vec<String>,
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub flag: bool,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub guard: bool,
    pub lock: Option<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub requires: Vec<Requirement>,
    #[serde(default)]
    pub human: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub watch: Watch,
    #[serde(default)]
    pub args: Vec<Arg>,
    #[serde(default, deserialize_with = "concurrency::declared")]
    pub concurrency: Vec<Concurrency>,
    #[serde(default)]
    pub run: Option<Run>,
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub idle: Option<f64>,
    #[serde(default)]
    pub stop: Option<Vec<String>>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub parallel: bool,
    /// Run because another task requires it, the task's output is shown only if it fails.
    #[serde(default)]
    pub quiet: bool,
}

#[derive(Clone, Debug)]
pub struct Requirement {
    pub task: String,
    pub args: BTreeMap<String, Given>,
}

#[derive(Clone, Debug)]
pub enum Given {
    Value(String),
    Flag(bool),
    /// The requiring task's own argument of this name.
    From(String),
}

impl<'de> Deserialize<'de> for Requirement {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Requirement;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a task name, or a table with task and args")
            }
            fn visit_str<E: serde::de::Error>(self, name: &str) -> std::result::Result<Requirement, E> {
                Ok(Requirement { task: name.to_string(), args: BTreeMap::new() })
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> std::result::Result<Requirement, M::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Call {
                    task: String,
                    #[serde(default)]
                    args: BTreeMap<String, Given>,
                }
                let call = Call::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Requirement { task: call.task, args: call.args })
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl<'de> Deserialize<'de> for Given {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Given;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a value, true or false for a flag, or { arg = \"<name>\" }")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Given, E> {
                Ok(Given::Value(value.to_string()))
            }
            fn visit_bool<E: serde::de::Error>(self, on: bool) -> std::result::Result<Given, E> {
                Ok(Given::Flag(on))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> std::result::Result<Given, M::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct From {
                    arg: String,
                }
                let from = From::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Given::From(from.arg))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum Run {
    Shell(String),
    Command(Vec<String>),
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub run: Run,
}

pub type Commands = BTreeMap<String, Vec<String>>;

#[derive(Clone, Debug)]
pub struct Task {
    pub name: String,
    pub declaration: Declaration,
    pub command: Vec<String>,
    pub source: String,
}

fn setup(message: impl Into<String>) -> Error {
    Error::Unavailable(message.into())
}

pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn executable(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_encoded_bytes()) else { return false };
    unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
}

fn check(name: &str, declaration: &Declaration, at: &str, hooks: &Commands) -> Result<()> {
    if !valid_name(name) || crate::commands::reserved(name) {
        return Err(setup(format!(
            "{at}: a task name is lowercase letters, digits and dashes, and not a runner command"
        )));
    }
    if let Some(group) = declaration.group.as_deref().filter(|group| !valid_name(group)) {
        return Err(setup(format!("{at}: group {group:?} is not lowercase letters, digits and dashes")));
    }
    for group in &declaration.concurrency {
        group.check().map_err(|problem| setup(format!("{at}: {problem}")))?;
    }
    for hook in declaration.lock.iter().chain(&declaration.after) {
        if !hooks.contains_key(hook) {
            return Err(setup(format!("{at}: no hook {hook} in [hooks]")));
        }
    }
    if declaration.idle.is_some_and(|idle| !idle.is_finite() || idle <= 0.0) {
        return Err(setup(format!("{at}: idle is a positive number of seconds")));
    }
    if declaration.quiet && !declaration.guard {
        return Err(setup(format!("{at}: quiet holds the output, but guard = false gives the task the terminal")));
    }
    if let Some(stop) = &declaration.stop {
        if stop.is_empty() {
            return Err(setup(format!("{at}: stop needs at least one step")));
        }
        for step in stop {
            if stop_step(step).is_none() {
                return Err(setup(format!(
                    "{at}: stop step {step:?} is not SIGNAL:SECONDS (INT, TERM, HUP, QUIT or KILL)"
                )));
            }
        }
    }
    if let Some(dir) = &declaration.dir {
        let inside = Path::new(dir)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_) | std::path::Component::CurDir));
        if dir.is_empty() || !inside {
            return Err(setup(format!("{at}: dir is a path inside the project, not {dir:?}")));
        }
    }
    if let Some(script) = &declaration.script {
        let inside = Path::new(script).components().all(|part| matches!(part, std::path::Component::Normal(_)));
        if script.is_empty() || !inside {
            return Err(setup(format!("{at}: script is a path inside the project, not {script:?}")));
        }
    }
    for key in declaration.env.keys() {
        if key.is_empty() || key.contains('=') || key.contains('\0') || key.starts_with("CAIM_") {
            return Err(setup(format!("{at}: env cannot set {key:?}; CAIM_ names belong to caim")));
        }
    }
    let mut seen = BTreeSet::new();
    for arg in &declaration.args {
        let problem = if !valid_name(&arg.name) || arg.name == "help" {
            Some("is not a valid argument name")
        } else if !seen.insert(arg.name.clone()) {
            Some("is declared twice")
        } else if arg.flag && (arg.required || arg.default.is_some() || !arg.choices.is_empty()) {
            Some("is a flag, which takes no default, choices or required")
        } else if arg.default.as_ref().is_some_and(|value| !arg.choices.is_empty() && !arg.choices.contains(value)) {
            Some("has a default that is not one of its choices")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(setup(format!("{at}: argument {:?} {problem}", arg.name)));
        }
    }
    Ok(())
}

fn command(root: &Path, run: &Run, at: &str, check: bool) -> Result<Vec<String>> {
    let mut command = match run {
        Run::Shell(line) => return Ok(vec!["/bin/sh".into(), "-c".into(), line.clone()]),
        Run::Command(command) if !command.is_empty() => command.clone(),
        Run::Command(_) => return Err(setup(format!("{at}: run is an empty list"))),
    };
    if command[0].contains('/') {
        let path = root.join(&command[0]);
        if check && !executable(&path) {
            return Err(setup(format!("{at}: {} is missing or not executable", command[0])));
        }
        command[0] = path.to_string_lossy().into_owned();
    }
    Ok(command)
}

/// A script task's command is caim itself running the script, so it is supervised as any command is.
fn task_command(root: &Path, declaration: &Declaration, at: &str) -> Result<Vec<String>> {
    match (&declaration.run, &declaration.script) {
        (Some(run), None) => command(root, run, at, false),
        (None, Some(script)) => {
            let caim = std::env::current_exe().map_err(|error| setup(format!("{at}: caim's own path: {error}")))?;
            Ok(vec![
                caim.to_string_lossy().into_owned(),
                crate::script::MODE.into(),
                root.join(script).to_string_lossy().into_owned(),
            ])
        }
        (Some(_), Some(_)) => Err(setup(format!("{at}: a task has run or script, not both"))),
        (None, None) => Err(setup(format!("{at}: a task needs run or script"))),
    }
}

fn stop_step(text: &str) -> Option<StopStep> {
    let (name, grace) = text.split_once(':')?;
    let grace: f64 = grace.parse().ok()?;
    (grace.is_finite() && grace >= 0.0).then_some(StopStep { signal: native::signal_number(name)?, grace })
}

fn stop_steps(task: &Task) -> Vec<StopStep> {
    match &task.declaration.stop {
        Some(steps) => steps.iter().filter_map(|step| stop_step(step)).collect(),
        None => STOP_STEPS.to_vec(),
    }
}

fn missing_program(task: &Task) -> Option<&str> {
    let Some(Run::Command(declared)) = &task.declaration.run else { return None };
    let first = declared.first()?;
    (first.contains('/') && !executable(Path::new(&task.command[0]))).then_some(first.as_str())
}

fn missing_script(task: &Task) -> Option<&str> {
    let script = task.declaration.script.as_deref()?;
    (!Path::new(&task.command[2]).is_file()).then_some(script)
}

pub fn discover(
    root: &Path,
    hooks: BTreeMap<String, Hook>,
    declared: BTreeMap<String, Declaration>,
) -> Result<(Commands, BTreeMap<String, Task>)> {
    let mut commands = BTreeMap::new();
    for (name, hook) in hooks {
        let at = format!("{PROJECT_FILE} [hooks.{name}]");
        if !valid_name(&name) {
            return Err(setup(format!("{at}: a hook name is lowercase letters, digits and dashes")));
        }
        commands.insert(name, command(root, &hook.run, &at, true)?);
    }
    let mut tasks = BTreeMap::new();
    for (name, declaration) in declared {
        let source = format!("{PROJECT_FILE} [tasks.{name}]");
        check(&name, &declaration, &source, &commands)?;
        let command = task_command(root, &declaration, &source)?;
        tasks.insert(name.clone(), Task { name, declaration, command, source });
    }
    for task in tasks.values() {
        for requirement in &task.declaration.requires {
            let required = &requirement.task;
            let Some(other) = tasks.get(required) else {
                return Err(setup(format!("{}: requires unknown task {required}", task.name)));
            };
            check_requirement(task, requirement, other)
                .map_err(|message| setup(format!("{}: {message}", task.name)))?;
            if task.declaration.parallel && !other.declaration.guard {
                return Err(setup(format!(
                    "{}: runs {required} in parallel, but it has guard = false and needs the terminal",
                    task.name
                )));
            }
        }
    }
    check_shared_limits_agree(&tasks)?;
    fn visit(name: &str, tasks: &BTreeMap<String, Task>, path: &mut Vec<String>) -> Result<()> {
        if path.iter().any(|seen| seen == name) {
            path.push(name.to_string());
            return Err(setup(format!("requirement cycle: {}", path.join(" -> "))));
        }
        path.push(name.to_string());
        for requirement in &tasks[name].declaration.requires {
            visit(&requirement.task, tasks, path)?;
        }
        path.pop();
        Ok(())
    }
    for name in tasks.keys() {
        visit(name, &tasks, &mut Vec::new())?;
    }
    Ok((commands, tasks))
}

fn check_shared_limits_agree(tasks: &BTreeMap<String, Task>) -> Result<()> {
    let mut first: BTreeMap<(String, String), (&str, Option<u32>)> = BTreeMap::new();
    let shown = |limit: Option<u32>| limit.map_or("no limit".to_string(), |limit| format!("limit {limit}"));
    for task in tasks.values() {
        let shared = task.declaration.concurrency.iter().filter(|group| group.mode == concurrency::Mode::Shared);
        for group in shared {
            let key = (format!("{:?}", group.scope), group.group.clone());
            match first.get(&key) {
                None => {
                    first.insert(key, (&task.name, group.limit));
                }
                Some((other, limit)) if *limit != group.limit => {
                    return Err(setup(format!(
                        "{}: concurrency group {} is shared with {}, but with {} in {other}",
                        task.name,
                        group.group,
                        shown(group.limit),
                        shown(*limit)
                    )));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

fn check_requirement(task: &Task, requirement: &Requirement, other: &Task) -> std::result::Result<(), String> {
    let required = &other.name;
    for (name, given) in &requirement.args {
        let Some(arg) = other.declaration.args.iter().find(|arg| &arg.name == name) else {
            return Err(format!("requires {required} with unknown argument --{name}"));
        };
        match given {
            Given::Value(_) if arg.flag => {
                return Err(format!("requires {required} with --{name}, a flag: give true or false"));
            }
            Given::Value(value) if !arg.choices.is_empty() && !arg.choices.contains(value) => {
                return Err(format!(
                    "requires {required} with --{name} {value}, not one of {}",
                    arg.choices.join(", ")
                ));
            }
            Given::Flag(_) if !arg.flag => {
                return Err(format!("requires {required} with --{name}, which takes a value, not true or false"));
            }
            Given::From(source) => {
                let Some(own) = task.declaration.args.iter().find(|arg| &arg.name == source) else {
                    return Err(format!("passes --{source} to {required}, but {} has no such argument", task.name));
                };
                if own.flag != arg.flag {
                    return Err(format!(
                        "passes --{source} to {required}'s --{name}; one is a flag and the other is not"
                    ));
                }
            }
            _ => {}
        }
    }
    for arg in &other.declaration.args {
        if arg.required && !requirement.args.contains_key(&arg.name) {
            return Err(format!("requires {required} without its required --{}", arg.name));
        }
    }
    Ok(())
}

fn required_values(
    requirement: &Requirement,
    other: &Task,
    own: &BTreeMap<String, String>,
) -> std::result::Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    for arg in &other.declaration.args {
        let value = match requirement.args.get(&arg.name) {
            None => arg.default.clone().unwrap_or_default(),
            Some(Given::Value(value)) => value.clone(),
            Some(Given::Flag(on)) => if *on { "1" } else { "" }.to_string(),
            Some(Given::From(source)) => own.get(source).cloned().unwrap_or_default(),
        };
        if requirement.args.contains_key(&arg.name)
            && !arg.flag
            && !arg.choices.is_empty()
            && !arg.choices.contains(&value)
        {
            return Err(format!(
                "{} --{} must be one of {}, not {value:?}",
                other.name,
                arg.name,
                arg.choices.join(", ")
            ));
        }
        values.insert(arg.name.clone(), value);
    }
    Ok(values)
}

/// What makes two runs of a task one run: the task and its arguments. One line, for CAIM_DONE.
fn run_key(task: &str, values: &BTreeMap<String, String>) -> String {
    let mut key = task.to_string();
    for (name, value) in values {
        key += &format!(" --{name}={}", value.replace('\\', "\\\\").replace('\n', "\\n"));
    }
    key
}

fn command_line(task: &Task, values: &BTreeMap<String, String>) -> Vec<String> {
    let mut line = vec![task.name.clone()];
    for arg in &task.declaration.args {
        let value = values.get(&arg.name).map(String::as_str).unwrap_or_default();
        if !arg.flag {
            line.push(format!("--{}={value}", arg.name));
        } else if !value.is_empty() {
            line.push(format!("--{}", arg.name));
        }
    }
    line
}

fn shown_requirement(requirement: &Requirement) -> String {
    let mut text = requirement.task.clone();
    for (name, given) in &requirement.args {
        match given {
            Given::Value(value) => text += &format!(" --{name} {value}"),
            Given::Flag(true) => text += &format!(" --{name}"),
            Given::Flag(false) => {}
            Given::From(source) => text += &format!(" --{name} <{source}>"),
        }
    }
    text
}

fn shown_requirements(requires: &[Requirement]) -> String {
    requires.iter().map(shown_requirement).collect::<Vec<_>>().join(", ")
}

pub fn parse_args(task: &Task, args: &[String]) -> std::result::Result<BTreeMap<String, String>, String> {
    let declared: BTreeMap<&str, &Arg> = task.declaration.args.iter().map(|arg| (arg.name.as_str(), arg)).collect();
    let mut values = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let text = &args[i];
        let Some(option) = text.strip_prefix("--") else {
            return Err(format!("unexpected argument {text:?}; arguments are --name value"));
        };
        let (name, inline) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (option, None),
        };
        let Some(arg) = declared.get(name) else { return Err(format!("unknown option --{name}")) };
        let value = if arg.flag {
            if inline.is_some() {
                return Err(format!("--{name} is a flag and takes no value"));
            }
            "1".to_string()
        } else if let Some(value) = inline {
            value
        } else {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("--{name} needs a value"))?
        };
        if !arg.choices.is_empty() && !arg.choices.contains(&value) {
            return Err(format!("--{name} must be one of {}, not {value:?}", arg.choices.join(", ")));
        }
        if values.insert(name.to_string(), value).is_some() {
            return Err(format!("--{name} given twice"));
        }
        i += 1;
    }
    for arg in &task.declaration.args {
        if values.contains_key(&arg.name) {
            continue;
        }
        if arg.required {
            return Err(format!("--{} is required", arg.name));
        }
        values.insert(arg.name.clone(), arg.default.clone().unwrap_or_default());
    }
    Ok(values)
}

struct Named<'t> {
    tasks: Vec<(&'t Task, Vec<String>)>,
    help: bool,
    dry_run: bool,
}

fn name_tasks<'t>(tasks: &'t BTreeMap<String, Task>, args: &[String]) -> std::result::Result<Named<'t>, String> {
    let mut named = Named { tasks: Vec::new(), help: false, dry_run: false };
    let mut i = 0;
    while i < args.len() {
        let text = &args[i];
        i += 1;
        match text.as_str() {
            "--help" | "-h" => named.help = true,
            // After a task, --dry-run is that task's own option.
            "--dry-run" if named.tasks.is_empty() => named.dry_run = true,
            _ if !text.starts_with('-') => match tasks.get(text) {
                Some(task) => named.tasks.push((task, Vec::new())),
                None => return Err(format!("unknown task {text:?}; caim list shows them")),
            },
            _ => {
                let Some((task, options)) = named.tasks.last_mut() else {
                    return Err(format!("{text} comes before any task; options follow the task they are for"));
                };
                options.push(text.clone());
                let option =
                    text.strip_prefix("--").map(|option| option.split_once('=').map_or(option, |(name, _)| name));
                let declared = option.and_then(|name| task.declaration.args.iter().find(|arg| arg.name == name));
                let Some(declared) = declared else {
                    return Err(format!("{}: unknown option {text}\n\n{}", task.name, usage(task)));
                };
                if !declared.flag && !text.contains('=') && i < args.len() {
                    options.push(args[i].clone());
                    i += 1;
                }
            }
        }
    }
    Ok(named)
}

fn env_name(arg: &str) -> String {
    format!("CAIM_ARG_{}", arg.to_ascii_uppercase().replace('-', "_"))
}

fn arguments(values: &BTreeMap<String, String>) -> Vec<(String, String)> {
    values.iter().map(|(arg, value)| (env_name(arg), value.clone())).collect()
}

pub fn usage(task: &Task) -> String {
    let about = task.declaration.description.as_ref().map(|text| format!(" — {text}")).unwrap_or_default();
    let mut text = format!("{}{about}\n\nusage: caim {}", task.name, task.name);
    for arg in &task.declaration.args {
        let shape = if arg.flag { format!("--{}", arg.name) } else { format!("--{} <value>", arg.name) };
        text += &if arg.required { format!(" {shape}") } else { format!(" [{shape}]") };
    }
    text.push('\n');
    if !task.declaration.args.is_empty() {
        text += "\n";
        for arg in &task.declaration.args {
            let mut notes = Vec::new();
            if !arg.choices.is_empty() {
                notes.push(format!("one of {}", arg.choices.join(", ")));
            }
            if let Some(default) = &arg.default {
                notes.push(format!("default {default}"));
            }
            if arg.required {
                notes.push("required".into());
            }
            let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
            text += &format!("  --{:<18} {}{notes}  [{}]\n", arg.name, arg.help, env_name(&arg.name));
        }
    }
    let mut facts = vec![format!("declared in {}", task.source)];
    if let Some(group) = &task.declaration.group {
        facts.push(format!("group {group}"));
    }
    if let Some(script) = &task.declaration.script {
        facts.push(format!("runs the Lua script {script}"));
    }
    if !task.declaration.requires.is_empty() {
        facts.push(format!("runs {} first", shown_requirements(&task.declaration.requires)));
    }
    if task.declaration.human {
        facts.push("run by a person, not an agent".into());
    }
    if !task.declaration.guard {
        facts.push("no stall guard".into());
    }
    if task.declaration.quiet {
        facts.push("when required, shows its output only if it fails".into());
    }
    for group in &task.declaration.concurrency {
        facts.push(format!("holds {}", holding(group)));
    }
    text + &format!("\n{}\n", facts.join("; "))
}

fn holding(group: &Concurrency) -> String {
    let mode = match group.mode {
        concurrency::Mode::Exclusive => "alone".to_string(),
        concurrency::Mode::Shared => match group.limit {
            Some(limit) => format!("shared, at most {limit} at once"),
            None => "shared".into(),
        },
    };
    format!("{} ({mode}, per {})", group.group, group.scope.name())
}

type Order<'t> = Vec<(&'t Task, BTreeMap<String, String>)>;

fn plan<'t>(
    tasks: &'t BTreeMap<String, Task>,
    runs: &[(&'t Task, BTreeMap<String, String>)],
) -> std::result::Result<Order<'t>, String> {
    fn visit<'t>(
        tasks: &'t BTreeMap<String, Task>,
        task: &'t Task,
        values: BTreeMap<String, String>,
        done: &mut BTreeSet<String>,
        order: &mut Order<'t>,
    ) -> std::result::Result<(), String> {
        let key = run_key(&task.name, &values);
        if done.contains(&key) {
            return Ok(());
        }
        for requirement in &task.declaration.requires {
            let other = &tasks[&requirement.task];
            let required =
                required_values(requirement, other, &values).map_err(|message| format!("{}: {message}", task.name))?;
            visit(tasks, other, required, done, order)?;
        }
        done.insert(key);
        order.push((task, values));
        Ok(())
    }
    let mut done = BTreeSet::new();
    let mut order = Vec::new();
    for (task, values) in runs {
        visit(tasks, task, values.clone(), &mut done, &mut order)?;
    }
    Ok(order)
}

fn shown_command(run: &Run) -> String {
    match run {
        Run::Shell(line) => format!("sh -c {line:?}"),
        Run::Command(words) => {
            words
                .iter()
                .map(|word| {
                    if word.is_empty() || word.contains(char::is_whitespace) {
                        format!("{word:?}")
                    } else {
                        word.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

fn dry_run(order: &[(&Task, BTreeMap<String, String>)]) -> i32 {
    for (task, values) in order {
        let declaration = &task.declaration;
        println!("{}", task.name);
        match (&declaration.run, &declaration.script) {
            (Some(run), _) => println!("  run: {}", shown_command(run)),
            (None, Some(script)) => println!("  script: {script}"),
            (None, None) => {}
        }
        println!("  dir: {}", declaration.dir.as_deref().unwrap_or("."));
        if !values.is_empty() {
            let shown: Vec<String> = values.iter().map(|(arg, value)| format!("{}={value:?}", env_name(arg))).collect();
            println!("  args: {}", shown.join(" "));
        }
        if !declaration.env.is_empty() {
            println!("  env: {}", declaration.env.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        for group in &declaration.concurrency {
            println!("  holds: {}", holding(group));
        }
        if let Some(lock) = &declaration.lock {
            println!("  lock hook: {lock}");
        }
        if !declaration.after.is_empty() {
            println!("  after hooks: {}", declaration.after.join(", "));
        }
        if !declaration.guard {
            println!("  stall guard: off");
        }
        if declaration.quiet {
            println!("  output: held when required, shown only if it fails");
        }
        if declaration.parallel && !declaration.requires.is_empty() {
            println!("  runs its requirements in parallel: {}", shown_requirements(&declaration.requires));
        }
    }
    OK
}

pub fn list(tasks: &BTreeMap<String, Task>) -> i32 {
    let shown: Vec<&Task> = tasks.values().filter(|task| !task.declaration.hidden).collect();
    let mut groups: BTreeMap<Option<&str>, Vec<&Task>> = BTreeMap::new();
    for task in shown {
        groups.entry(task.declaration.group.as_deref()).or_default().push(task);
    }
    for (group, in_group) in groups {
        if let Some(group) = group {
            println!("{group}:");
        }
        for task in in_group {
            let human = if task.declaration.human { " (a person runs it)" } else { "" };
            let description = task.declaration.description.as_deref().unwrap_or_default();
            println!("  {:<22} {description}{human}", task.name);
        }
    }
    OK
}

pub const PROJECT_FILE: &str = "caim.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    name: String,
    #[serde(default)]
    hooks: BTreeMap<String, Hook>,
    #[serde(default)]
    tasks: BTreeMap<String, Declaration>,
}

/// The project's root: CAIM_ROOT, else the nearest directory at or above the current one with a caim.toml.
pub(crate) fn root() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("CAIM_ROOT") {
        return Ok(PathBuf::from(root));
    }
    let mut directory = std::env::current_dir().map_err(|error| Error::io("current directory", error))?;
    loop {
        if directory.join(PROJECT_FILE).is_file() {
            return Ok(directory);
        }
        if !directory.pop() {
            return Err(setup(format!("no {PROJECT_FILE} in the current directory or above it")));
        }
    }
}

fn project() -> Result<(PathBuf, ProjectFile)> {
    let root = root()?;
    let path = root.join(PROJECT_FILE);
    let text = fs::read_to_string(&path).map_err(|error| Error::io(path.display(), error))?;
    let file: ProjectFile = toml::from_str(&text).map_err(|error| setup(format!("{}: {error}", path.display())))?;
    if !valid_name(&file.name) {
        return Err(setup(format!(
            "{}: name {:?} is not lowercase letters, digits and dashes",
            path.display(),
            file.name
        )));
    }
    Ok((root, file))
}

pub fn load() -> Result<BTreeMap<String, Task>> {
    let (root, file) = project()?;
    discover(&root, file.hooks, file.tasks).map(|(_, tasks)| tasks)
}

pub fn main(args: &[String]) -> i32 {
    let found = project().and_then(|(root, file)| {
        discover(&root, file.hooks, file.tasks).map(|(hooks, tasks)| (root, file.name, hooks, tasks))
    });
    let (root, project, hooks, tasks) = match found {
        Ok(found) => found,
        Err(error) => {
            eprintln!("caim: {error}");
            return CONFIG;
        }
    };
    let named = match name_tasks(&tasks, args) {
        Ok(named) if !named.tasks.is_empty() => named,
        Ok(_) => {
            eprint!("{}", crate::commands::general_usage());
            return USAGE;
        }
        Err(message) => {
            eprintln!("{message}");
            return USAGE;
        }
    };
    if named.help {
        let texts: Vec<String> = named.tasks.iter().map(|(task, _)| usage(task)).collect();
        print!("{}", texts.join("\n"));
        return OK;
    }
    let mut runs = Vec::new();
    for (task, options) in &named.tasks {
        match parse_args(task, options) {
            Ok(values) => runs.push((*task, values)),
            Err(message) => {
                eprintln!("{}: {message}\n\n{}", task.name, usage(task));
                return USAGE;
            }
        }
    }
    let order = match plan(&tasks, &runs) {
        Ok(order) => order,
        Err(message) => {
            eprintln!("{message}");
            return USAGE;
        }
    };
    if named.dry_run {
        return dry_run(&order);
    }
    let mut runner = Runner::new(root, project, hooks, &tasks);
    for (task, values) in runs {
        if runner.done.contains(&run_key(&task.name, &values)) {
            continue;
        }
        let status = runner.run(task, &values, false);
        if status != OK {
            return status;
        }
    }
    OK
}

enum Reason {
    Exited,
    Stalled,
    Interrupted,
    Unavailable,
    NotStarted,
    Required(String),
    Lock(String),
    Busy(String),
}

impl Reason {
    fn code(&self) -> &'static str {
        match self {
            Reason::Exited => "exited",
            Reason::Stalled => "stalled",
            Reason::Interrupted => "interrupted",
            Reason::Unavailable => "unavailable",
            Reason::NotStarted => "not-started",
            Reason::Required(_) => "required",
            Reason::Lock(_) => "lock",
            Reason::Busy(..) => "busy",
        }
    }

    fn note(&self) -> String {
        match self {
            Reason::Exited => String::new(),
            Reason::NotStarted => " (did not start)".into(),
            Reason::Required(task) => format!(" (required task {task} did not pass)"),
            Reason::Lock(hook) => format!(" ({hook} hook)"),
            Reason::Busy(group) => format!(" (busy: {group})"),
            other => format!(" ({})", other.code()),
        }
    }
}

/// Writes to stdout never end the run: a reader that went away costs the output, not the
/// supervision.
struct Out {
    ended_line: bool,
    /// The output of a quiet task run as a requirement, kept until its status is known.
    held: Option<Vec<u8>>,
}

impl Out {
    fn write(&self, bytes: &[u8]) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(bytes);
        let _ = stdout.flush();
    }

    /// The task's own output and its hooks' lines, which a quiet requirement holds back.
    fn task_output(&mut self, bytes: &[u8]) {
        match &mut self.held {
            Some(held) => held.extend_from_slice(bytes),
            None => self.write(bytes),
        }
    }

    fn output(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.task_output(bytes);
        self.ended_line = bytes.ends_with(b"\n");
    }

    fn end_output(&mut self) {
        if !self.ended_line {
            self.task_output(b"\n");
        }
        self.ended_line = true;
    }

    fn hold(&mut self) {
        self.held = Some(Vec::new());
    }

    /// Ends holding: what was held is shown when the task did not pass, and dropped when it did.
    fn release(&mut self, show: bool) {
        if let Some(held) = self.held.take()
            && show
        {
            self.write(&held);
        }
    }

    fn message(&self, text: &str) {
        eprintln!("{text}");
    }

    fn messages(&self, bytes: &[u8]) {
        for line in String::from_utf8_lossy(bytes).lines() {
            self.message(line);
        }
    }

    fn waiting(&self, task: &str, group: &Concurrency, holders: &[Holder]) {
        eprintln!("{task} waits: {} is held by {}", group.group, concurrency::describe(holders));
    }

    fn hook(&mut self, line: &str) {
        self.task_output(format!("{line}\n").as_bytes());
    }

    fn ended(&self, task: &str, status: i32, reason: &Reason) {
        self.write(format!("[{task}] exit={status}{}\n", reason.note()).as_bytes());
    }
}

struct Channel {
    directory: PathBuf,
}

impl Channel {
    fn new() -> Result<Self> {
        let template = CString::new(std::env::temp_dir().join("caim.XXXXXX").to_string_lossy().into_owned())
            .map_err(|_| setup("the temporary directory's path holds a NUL byte"))?;
        let mut bytes = template.into_bytes_with_nul();
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr() as *mut libc::c_char) }.is_null() {
            return Err(Error::os("create the run's temporary directory"));
        }
        bytes.pop();
        let directory = PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
        let channel = Channel { directory };
        for file in ["watch", "launches", "started"] {
            fs::write(channel.path(file), "").map_err(|error| Error::io(format!("write {file}"), error))?;
        }
        fs::create_dir(channel.path("watchers")).map_err(|error| Error::io("create watchers", error))?;
        Ok(channel)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// The tasks a parallel run has already run, for the caims it starts for the rest.
const DONE: &str = "CAIM_DONE";

/// Copies a child caim's output line by line with its task's name in front, so the lines of tasks
/// running together stay apart; the child's own "[task] exit=N" line already carries the name.
/// With `held`, the lines go there instead, for a quiet requirement whose status is not known yet.
fn prefixed(
    pipe: impl io::Read + Send + 'static,
    prefix: String,
    to_stderr: bool,
    held: Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = io::BufReader::new(pipe);
        let mut line = Vec::new();
        loop {
            line.clear();
            match io::BufRead::read_until(&mut reader, b'\n', &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches('\n');
            let shown = if text.starts_with(&prefix) { format!("{text}\n") } else { format!("{prefix}{text}\n") };
            if let Some(held) = &held {
                held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend_from_slice(shown.as_bytes());
                continue;
            }
            let _ = if to_stderr {
                io::stderr().lock().write_all(shown.as_bytes())
            } else {
                io::stdout().lock().write_all(shown.as_bytes())
            };
        }
    })
}

fn last_line_of(bytes: &[u8]) -> &[u8] {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    body.iter().rposition(|&byte| byte == b'\n').map_or(bytes, |at| &bytes[at + 1..])
}

fn ps(pid: i32, field: &str) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", &format!("{field}=")])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n').to_string())
}

struct Runner<'a> {
    root: PathBuf,
    project: String,
    hooks: Commands,
    tasks: &'a BTreeMap<String, Task>,
    done: BTreeSet<String>,
    out: RefCell<Out>,
    held: Vec<String>,
}

impl<'a> Runner<'a> {
    fn new(root: PathBuf, project: String, hooks: Commands, tasks: &'a BTreeMap<String, Task>) -> Self {
        let held = std::env::var(concurrency::HELD)
            .map(|text| text.lines().filter(|line| !line.is_empty()).map(String::from).collect())
            .unwrap_or_default();
        let done = std::env::var(DONE)
            .map(|text| text.lines().filter(|line| !line.is_empty()).map(String::from).collect())
            .unwrap_or_default();
        // Only this runner skips them: a caim that one of its tasks starts runs its own line.
        unsafe { std::env::remove_var(DONE) };
        Runner { root, project, hooks, tasks, done, out: RefCell::new(Out { ended_line: true, held: None }), held }
    }

    fn run_parallel(
        &mut self,
        task: &Task,
        values: &BTreeMap<String, String>,
    ) -> std::result::Result<(), (String, i32)> {
        let tasks = self.tasks;
        let mut pending: Vec<(&Task, BTreeMap<String, String>, String)> = Vec::new();
        for requirement in &task.declaration.requires {
            let other = &tasks[&requirement.task];
            let required = self.required(task, requirement, other, values)?;
            let key = run_key(&other.name, &required);
            if !self.done.contains(&key) && !pending.iter().any(|(_, _, seen)| *seen == key) {
                pending.push((other, required, key));
            }
        }
        for (other, other_values, _) in &pending {
            for deeper in &other.declaration.requires {
                let required_task = &tasks[&deeper.task];
                let required = self.required(other, deeper, required_task, other_values)?;
                let key = run_key(&required_task.name, &required);
                if pending.iter().any(|(_, _, direct)| *direct == key) || self.done.contains(&key) {
                    continue;
                }
                let status = self.run(required_task, &required, true);
                if status != OK {
                    return Err((other.name.clone(), status));
                }
            }
        }
        let executable = std::env::current_exe().map_err(|_| (task.name.clone(), FAILED))?;
        let done: Vec<String> = self.done.iter().cloned().collect();
        let mut running = Vec::new();
        for (other, other_values, key) in &pending {
            let child = Command::new(&executable)
                .args(command_line(other, other_values))
                .env("CAIM_ROOT", &self.root)
                .env(DONE, done.join("\n"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(error) => {
                    self.out.borrow().message(&format!("{} did not start; {error}", other.name));
                    return Err((other.name.clone(), FAILED));
                }
            };
            let prefix = format!("[{}] ", other.name);
            // A quiet requirement's output waits for its status; caim's own messages on stderr do not.
            let held = other.declaration.quiet.then(std::sync::Arc::default);
            let stdout = child.stdout.take().map(|pipe| prefixed(pipe, prefix.clone(), false, held.clone()));
            let stderr = child.stderr.take().map(|pipe| prefixed(pipe, prefix, true, None));
            running.push((other.name.clone(), key.clone(), child, stdout, stderr, held));
        }
        let mut failed = None;
        for (name, key, mut child, stdout, stderr, held) in running {
            let status = child.wait().map_or(FAILED, |status| {
                status
                    .code()
                    .unwrap_or_else(|| 128 + std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0))
            });
            for reader in [stdout, stderr].into_iter().flatten() {
                let _ = reader.join();
            }
            if let Some(held) = held {
                let held = std::mem::take(&mut *held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                // The child's last line is its own "[task] exit=N", shown whatever the status.
                let shown = if status == OK { last_line_of(&held) } else { &held[..] };
                self.out.borrow().write(shown);
            }
            self.done.insert(key);
            if status != OK && failed.is_none() {
                failed = Some((name, status));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// The arguments a requirement gets; the line's plan has already checked them.
    fn required(
        &self,
        task: &Task,
        requirement: &Requirement,
        other: &Task,
        values: &BTreeMap<String, String>,
    ) -> std::result::Result<BTreeMap<String, String>, (String, i32)> {
        required_values(requirement, other, values).map_err(|message| {
            self.out.borrow().message(&format!("{}: {message}", task.name));
            (other.name.clone(), USAGE)
        })
    }

    fn set_held(&self) {
        // The runner is single-threaded; what it starts inherits this environment.
        unsafe { std::env::set_var(concurrency::HELD, self.held.join("\n")) };
    }

    fn directory(&self, task: &Task) -> PathBuf {
        task.declaration.dir.as_ref().map_or_else(|| self.root.clone(), |dir| self.root.join(dir))
    }

    fn hook(&self, name: &str) -> Command {
        let command = &self.hooks[name];
        let mut hook = Command::new(&command[0]);
        hook.args(&command[1..]);
        hook
    }

    fn call_hook(&self, hook: &str, command: &mut Command) -> i32 {
        let output = command.current_dir(&self.root).stdin(Stdio::null()).stderr(Stdio::inherit()).output();
        let mut out = self.out.borrow_mut();
        match output {
            Ok(output) => {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    out.hook(line);
                }
                output.status.code().unwrap_or_else(|| {
                    let signal = std::os::unix::process::ExitStatusExt::signal(&output.status).unwrap_or(0);
                    out.message(&format!("the {hook} hook was killed by signal {signal}"));
                    128 + signal
                })
            }
            Err(error) => {
                out.message(&format!("the {hook} hook could not run: {error}"));
                error.raw_os_error().map_or(FAILED, not_started)
            }
        }
    }

    /// Runs a task to its end; `as_requirement` when another task requires it rather than the line
    /// names it.
    fn run(&mut self, task: &Task, values: &BTreeMap<String, String>, as_requirement: bool) -> i32 {
        let name = &task.name;
        if task.declaration.parallel
            && let Err((required, status)) = self.run_parallel(task, values)
        {
            self.out.borrow().ended(name, status, &Reason::Required(required));
            return status;
        }
        let tasks = self.tasks;
        for requirement in &task.declaration.requires {
            let other = &tasks[&requirement.task];
            let status = match self.required(task, requirement, other, values) {
                Ok(required) if self.done.contains(&run_key(&other.name, &required)) => continue,
                Ok(required) => self.run(other, &required, true),
                Err((_, status)) => status,
            };
            if status != OK {
                self.out.borrow().ended(name, status, &Reason::Required(other.name.clone()));
                return status;
            }
        }
        self.done.insert(run_key(name, values));

        let acquired = concurrency::acquire(
            &task.declaration.concurrency,
            name,
            &self.project,
            &self.root,
            &self.held,
            &mut |group, holders| self.out.borrow().waiting(name, group, holders),
        );
        let held = match acquired {
            Ok(Outcome::Held(held)) => held,
            Ok(Outcome::Busy { group, holders }) => {
                let out = self.out.borrow();
                out.message(&format!(
                    "{name} did not start; {} is held by {}",
                    group.group,
                    concurrency::describe(&holders)
                ));
                out.ended(name, BUSY, &Reason::Busy(group.group));
                return BUSY;
            }
            Err(Error::Interrupted(signal)) => {
                let out = self.out.borrow();
                out.message(&format!("{name} was interrupted while it waited for its concurrency groups"));
                out.ended(name, 128 + signal, &Reason::Interrupted);
                return 128 + signal;
            }
            Err(error) => {
                let out = self.out.borrow();
                out.message(&format!("{name} did not start; {error}"));
                out.ended(name, FAILED, &Reason::NotStarted);
                return FAILED;
            }
        };
        let before = self.held.len();
        self.held.extend(held.iter().map(|group| group.key.clone()));
        self.set_held();
        let status = self.run_holding(task, values, as_requirement && task.declaration.quiet);
        drop(held);
        self.held.truncate(before);
        self.set_held();
        status
    }

    /// Runs a task that holds its groups and prints its "[task] exit=N" line. A quiet requirement's
    /// output, its hooks' lines included, is held from its lock hook on and shown only if it fails.
    fn run_holding(&mut self, task: &Task, values: &BTreeMap<String, String>, quiet: bool) -> i32 {
        if quiet {
            self.out.borrow_mut().hold();
        }
        let (status, reason) = self.run_hooked(task, values);
        let mut out = self.out.borrow_mut();
        out.release(status != OK);
        out.ended(&task.name, status, &reason);
        status
    }

    fn run_hooked(&mut self, task: &Task, values: &BTreeMap<String, String>) -> (i32, Reason) {
        let name = &task.name;
        if let Some(lock) = &task.declaration.lock {
            let status = self.call_hook(lock, self.hook(lock).env("CAIM_TASK", name).envs(arguments(values)));
            if status != OK {
                return (status, Reason::Lock(lock.clone()));
            }
        }

        let missing = match (missing_program(task), missing_script(task), &task.declaration.dir) {
            (Some(program), _, _) if Path::new(&task.command[0]).exists() => {
                Some((CANNOT_EXECUTE, format!("{program} is not executable")))
            }
            (Some(program), _, _) => Some((NOT_FOUND, format!("{program} does not exist"))),
            (None, Some(script), _) => Some((NOT_FOUND, format!("{script} does not exist"))),
            (None, None, Some(dir)) if !self.directory(task).is_dir() => {
                Some((CONFIG, format!("its dir {dir} is not a directory")))
            }
            _ => None,
        };
        if let Some((status, missing)) = missing {
            self.out.borrow().message(&format!("{name} did not start; {missing}"));
            return (status, Reason::NotStarted);
        }
        let channel = match Channel::new() {
            Ok(channel) => channel,
            Err(error) => {
                self.out.borrow().message(&format!("{name} did not start; {error}"));
                return (FAILED, Reason::NotStarted);
            }
        };
        let (status, reason) = self.supervised(task, values, &channel);
        (self.after(task, values, &channel, status), reason)
    }

    fn supervised(&self, task: &Task, values: &BTreeMap<String, String>, channel: &Channel) -> (i32, Reason) {
        let name = &task.name;
        let say = |text: &str| self.out.borrow().message(text);
        let idle = match (task.declaration.idle, std::env::var("CAIM_STALL_SECONDS")) {
            (Some(idle), _) => idle,
            (None, Ok(text)) => match text.parse::<f64>() {
                Ok(seconds) if seconds.is_finite() && seconds > 0.0 => seconds,
                _ => {
                    say(&format!("{name} did not start; CAIM_STALL_SECONDS={text:?} is not a positive number"));
                    return (CONFIG, Reason::NotStarted);
                }
            },
            (None, Err(_)) => crate::progress::STALL_SECONDS,
        };
        let declared = channel.text("watch");
        let registry = channel.text("launches");
        let watchers = channel.text("watchers");
        // A runner started under another guard registers with it; the watchers started under this
        // run register here.
        let parent_watchers = std::env::var("CAIM_WATCHERS").unwrap_or_default();
        let mut environment: Vec<(String, String)> = vec![
            ("CAIM_DECLARED".into(), declared.clone()),
            ("CAIM_LAUNCH_REGISTRY".into(), registry.clone()),
            ("CAIM_WATCHERS".into(), watchers.clone()),
            ("CAIM_STALL_SECONDS".into(), idle.to_string()),
            ("CAIM_TASK".into(), name.clone()),
        ];
        environment.extend(arguments(values));
        environment.extend(task.declaration.env.iter().map(|(key, value)| (key.clone(), value.clone())));
        let guarded = task.declaration.guard;
        let at = |path: &String| self.root.join(path).to_string_lossy().into_owned();
        let watch = &task.declaration.watch;
        let plan = RunPlan {
            command: task.command.clone(),
            registration: if guarded { parent_watchers } else { String::new() },
            defer: watchers,
            idle: guarded.then_some(idle),
            watch: if guarded {
                WatchPlan {
                    logs: watch.logs.iter().map(at).collect(),
                    directories: watch.dirs.iter().map(at).collect(),
                    declarations: declared,
                }
            } else {
                WatchPlan::default()
            },
            steps: stop_steps(task),
            directory: Some(self.directory(task).to_string_lossy().into_owned()),
            inherit: !guarded,
            capture: guarded,
            environment,
            ..RunPlan::default()
        };
        let mut stall = String::new();
        let mut broken = String::new();
        let mut stops: Vec<u8> = Vec::new();
        let ended = native::supervise(
            &plan,
            Report {
                started: &mut |_| {},
                stalled: &mut |pid| {
                    stall = format!(
                        "{name} (pid {pid}) made no progress for {idle} s: no new kind of line in its output or declared logs and no new entry in its declared directories"
                    )
                },
                unavailable: &mut |error| broken = error.to_string(),
                stops: &mut stops,
                output: &mut |bytes| self.out.borrow_mut().output(bytes),
            },
        );
        self.out.borrow_mut().end_output();
        native::restore_signals();
        let show_stops = |stops: &[u8]| {
            self.out.borrow().messages(stops);
            let mut launched = Vec::new();
            self.stop_launches(&registry, &plan.steps, &mut launched);
            self.out.borrow().messages(&launched);
        };
        match ended {
            Ok(Ended::Exit(status)) => (status, Reason::Exited),
            Ok(Ended::Stall(_)) => {
                say(&stall);
                show_stops(&stops);
                (STALLED, Reason::Stalled)
            }
            Ok(Ended::Interrupted(signal, _)) => {
                show_stops(&stops);
                say(&format!("{name} was interrupted by signal {signal}"));
                (128 + signal, Reason::Interrupted)
            }
            Ok(Ended::Unavailable(message, _)) => {
                show_stops(&stops);
                say(&format!("{name} was stopped: its progress could not be watched ({message})"));
                (FAILED, Reason::Unavailable)
            }
            Err(error) => {
                say(&format!("{name} did not start: {}{error}", if broken.is_empty() { "" } else { "watch broke: " }));
                let status = match error {
                    Error::Start(errno, _) => not_started(errno),
                    _ => FAILED,
                };
                (status, Reason::NotStarted)
            }
        }
    }

    fn stop_launches(&self, registry: &str, steps: &[StopStep], report: &mut Vec<u8>) {
        let Ok(text) = fs::read_to_string(registry) else { return };
        let mut owned = Vec::new();
        for line in text.lines() {
            let mut fields = line.splitn(3, '\t');
            let (Some(pid), Some(started), Some(pattern)) = (fields.next(), fields.next(), fields.next()) else {
                continue;
            };
            let Ok(pid) = pid.parse::<i32>() else { continue };
            if pid <= 0 || started.is_empty() || pattern.is_empty() {
                continue;
            }
            let Ok(pattern) = Regex::new(pattern) else { continue };
            let current = ps(pid, "lstart");
            if current.as_deref().map(str::trim) != Some(started.trim()) {
                continue;
            }
            if ps(pid, "command").is_some_and(|command| pattern.is_match(&command)) {
                owned.push(pid);
            }
        }
        if !owned.is_empty() {
            let _ = native::stop(0, &owned, steps, report);
        }
    }

    fn after(&self, task: &Task, values: &BTreeMap<String, String>, channel: &Channel, mut status: i32) -> i32 {
        for hook in &task.declaration.after {
            let code = self.call_hook(
                hook,
                self.hook(hook)
                    .env("CAIM_TASK", &task.name)
                    .envs(arguments(values))
                    .env("CAIM_STATUS", status.to_string())
                    .env("CAIM_STARTED", channel.path("started")),
            );
            if code != OK {
                status = code;
            }
        }
        status
    }
}
