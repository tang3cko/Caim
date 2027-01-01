# Caim

A task runner that stops a hung task by its lack of progress, not by a clock.

Long builds, imports and test runs sometimes hang. A timeout either kills a run that was merely slow or waits far too long for one that is stuck. Caim watches what a task declares as progress, new kinds of lines in its output or logs and new entries in its directories, and stops the run the moment that progress stops. It reports the stop as exit 124, as timeout(1) does, so a hang is never mistaken for a broken build. Otherwise it gets out of the way: the task's output is its output, and its exit status is its exit status.

## Features

- **Tasks in one file.** Declare tasks, their arguments, the tasks they require, their environment and directory in `caim.toml`; `caim list` shows them and `caim <task> --help` explains one.
- **A stall guard, not a timeout.** A run is stopped after `idle` seconds without progress, however long it has been running. A heartbeat that only moves a counter does not count as progress.
- **The command's own exit status.** Caim exits with the task's status and uses the conventional codes of timeout(1), the shell and sysexits(3) for what it does itself.
- **Concurrency groups.** Keep tasks that share an editor, a build directory or a device from running together, across every checkout and worktree of a project, exclusively or shared with a limit.
- **A well-behaved supervisor.** Each run is a process group of its own; TERM, INT, HUP and QUIT stop it in steps; Ctrl-Z suspends the run and `fg` resumes it.
- **Waiting without sleeping.** The scripts a task runs can wait on a process, a file or a log line through the same binary, by events, never a fixed delay, and check freshness stamps by SHA-256.
- **Scripts in Lua.** `caim script FILE` runs a Lua script that waits on several processes and log lines at once, by events, with Lua built into the binary.
- **Hooks.** A `lock` hook can hold a run back, `on_stall` can capture diagnostics before Caim stops a hung command, and `after` hooks can change its status.
- **Bash and zsh completion.**

## Install

Download a release archive for your platform from [Releases](../../releases) (`caim-vX.Y.Z-<os>-<cpu>.tar.gz`, such as `macos-arm64` or `linux-x64`, with `SHA256SUMS` and build provenance attestations), or install it with [mise](https://mise.jdx.dev):

```bash
mise use -g github:tang3cko/Caim
```

To build from source:

```bash
cargo install --locked --git https://github.com/tang3cko/Caim
```

## Quick start

Put a `caim.toml` at the root of your project. `caim init` writes one to start from, named after the directory, with one task and every key a task can take commented out:

```toml
name = "my-game"

[tasks.build]
description = "Build the game"
run = "dotnet build Game.csproj"

[tasks.play]
description = "Build and play"
requires = ["build"]
run = ["godot", "--path", "."]
guard = false

[tasks.package]
description = "The player package"
run = ["scripts/package"]
concurrency = "editor"
[[tasks.package.args]]
name = "platform"
help = "the target platform"
choices = ["Mac", "Win64"]
default = "Mac"
```

Then, from anywhere inside the project:

```console
$ caim list
  build                  Build the game
  package                The player package
  play                   Build and play
$ caim package --platform Win64
...
[package] exit=0
```

## Usage

```
caim init
caim version
caim help [<command> | <task>]
caim list
caim <task> --help
caim <command> --help
caim [--dry-run] <task> [--name value ...] [<task> [--name value ...] ...]
caim script FILE
caim script --check FILE...
caim script --types
caim completions bash|zsh
caim hash < NUL-separated paths
caim hash-check LIST...
```

`--init`, `--version` (`-V`) and `--help` (`-h`) are the same as `init`, `version` and `help`. Every built-in command but `list` works outside a project, and `<command> --help` explains each one; no task can take a built-in command's name or one of these spellings.

Caim finds the project by the nearest `caim.toml` at or above the current directory (`CAIM_ROOT` overrides it) and runs tasks at the project's root. Several tasks on one line run in order, as make runs several targets; the first that does not succeed ends the line. A task runs at most once per line with the same arguments, whether it was named or required; with other arguments, it runs again. Every task's arguments are checked before anything runs. `--dry-run` runs nothing and prints, in the order they would run, each task with its command, directory, arguments, environment names, concurrency groups and hooks. Every command checks the whole of `caim.toml` first, so `caim list` doubles as a check of the file and `--dry-run` as a check of a line.

A run's stdout is the task's stdout and stderr, then one line, `[<task>] exit=N`, with the reason in parentheses when the command did not simply exit. Caim's own messages go to stderr.

Caim sets up no tools: tasks run in the environment caim was started in. With mise, activate it in the shell or run `mise exec -- caim <task>`.

Keep sensitive values out of command lines. `--dry-run` shows command arguments and task argument values. For the task's `env` table it shows only the names. A failed `quiet` requirement replays its output, and a busy group reports the holder's task, PID and checkout path.

## Configuration

A task needs only `run`, or `script` in its place: a string goes through `sh -c`, a list is the command and its arguments with no shell. A command with a `/` in it is a path from the project's root; it may be built by a task this one requires.

| Key | Meaning | Default |
|---|---|---|
| `run` | The command | required, unless `script` |
| `script` | A [Lua script](#lua-scripts), a path inside the project, run in place of `run` | none |
| `description` | One line for `list` and `--help` | none |
| `group` | The heading `list` shows the task under | none |
| `requires` | Tasks run first, each to success: a name runs it with its defaults; `{ task = "build", args = { configuration = "Debug", clean = true } }` gives some arguments, and `{ arg = "configuration" }` as a value passes on this task's own | none |
| `parallel` | Runs the tasks in `requires` at once, each output line prefixed with its task's name; they need the stall guard, and what they require runs first, once | `false` |
| `quiet` | When the task runs because another requires it, its output is held and shown only if it does not succeed; its `[<task>] exit=N` line shows either way, and named on the command line it shows its output as always. It is the task's own: the tasks a quiet task requires show their output unless they are quiet too. It needs the stall guard | `false` |
| `args` | Arguments: `name`, `help`, and `choices`, `default`, `required` or `flag`; the command sees them as `CAIM_ARG_<NAME>` | none |
| `guard` | Whether the stall guard watches the run; `false` gives the command the terminal | `true` |
| `idle` | Seconds without progress before the run is stopped | `CAIM_STALL_SECONDS`, else 180 |
| `stop` | Stop steps, `"SIGNAL:SECONDS"` (INT, TERM, HUP, QUIT or KILL) | `["TERM:20", "KILL:20"]` |
| `watch.logs`, `watch.dirs` | Progress sources besides the output, relative to the project | the output only |
| `env` | Variables for this task's command alone | none |
| `dir` | The directory inside the project the command runs in | the project's root |
| `lock` | A hook that must succeed before the run starts | none |
| `on_stall` | A [diagnostic hook](#stall-diagnostics) that runs once before Caim stops a stalled command. Requires the stall guard | none |
| `after` | Hooks run after the command, each able to change its status | none |
| `concurrency` | The groups the run holds | none |
| `human` | Marks a task a person runs rather than an agent | `false` |
| `hidden` | Leaves the task out of `list` | `false` |

A hook is declared under `[hooks.<name>]` with its own `run`. A lock hook that fails ends the run with its status. An after hook sees `CAIM_STATUS` and exits 0 to leave it unchanged, or with the status the run should end with. Each lock or after hook uses the task's stop steps and, when guarded, its own idle clock based on the task's idle interval and the hook's standard output. Hook diagnostics go to standard error. Interrupting Caim stops the active hook's process group or forwards the signal to all running parallel requirements and waits for them to finish stopping.

A command can declare progress sources while it runs by appending `log /absolute/path` or `dir /absolute/path` to the file named by `CAIM_DECLARED`. If a source disappears, Caim watches the nearest remaining directory and follows the source when it reappears, even if its parent directory was replaced.

When a guarded command exits, Caim forwards the output already in its pipe. A background process can keep the pipe open indefinitely, so Caim closes the read end after forwarding those bytes. Have the command wait for background work whose output you need.

If a reader falls behind, Caim buffers piped output and moves large backlogs to a temporary file. If the temporary file cannot accept more data, Caim keeps the unwritten bytes in memory until it can save them. On interruption, stall or watch failure, Caim gives pending output up to one second to drain. If the reader remains blocked, the last lines, including the exit line, may be lost.

### Stall diagnostics

On macOS, save this example as `caim.toml` and run `caim demo`. After two seconds of silence, the hook takes a five-second stack sample of `sleep` before Caim sends the first stop signal. The hook runs at the project root. `CAIM_PID` identifies the command Caim started. Use an argument list or shell `exec` to target the executable directly.

```toml
name = "example"

[tasks.demo]
run = ["sleep", "30"]
idle = 2
on_stall = "diagnose"

[hooks.diagnose]
run = 'sample "$CAIM_PID" 5 -file "stall-$CAIM_PID.txt"'
```

The hook is optional. It runs only when the command stalls. Caim skips it on an ordinary exit (including 124), an interrupt, a watch error or a stall in a lock or after hook. The hook gets the task arguments and Caim's environment. The command's own `env` entries stay with the command. Caim connects the hook's standard input to `/dev/null` and sends both output streams to standard error. Review any output and sample files before sharing them.

Caim gives diagnostics up to 15 seconds in a separate process group. It kills any processes left in that group when the hook exits or the limit expires. A failed or timed-out hook produces a warning. Caim still follows the command's configured stop steps and reports a stall. Interrupting Caim during diagnostics cancels the hook and stops the command as an interrupted run.

If your command handles `USR1` by writing a report, the hook can send `kill -USR1 "$CAIM_PID"` and wait for the report to finish. Caim starts the stop steps as soon as the hook returns.

For `caim run`, pass a shell command in single quotes so the hook's shell expands `$CAIM_PID`. In Lua, `caim.run` accepts `on_stall` as a shell string or a list of arguments. Both run the diagnostic in the current directory.

When a guarded task calls `caim.run` or `caim run`, the inner run decides whether its command has stalled. Its own progress sources, idle interval and stop steps apply. Put `on_stall` on the inner run to diagnose that command. The outer guard waits through the inner run's diagnostics and shutdown, then resumes with a fresh idle interval. An interrupt still stops the active run. A plain `caim.spawn` leaves the task's guard in charge.

```sh
caim run --idle 2 --output run.log --outcome result --step TERM:5 --step KILL:5 \
  --on-stall 'echo "stalled pid $CAIM_PID"' -- sleep 30
```

```lua
local reason, status = caim.run{
  "sleep", "30", idle = 2, output = "run.log",
  on_stall = {"sh", "-c", 'echo "stalled pid $CAIM_PID"'}
}
```

### Concurrency

```toml
concurrency = "editor"            # the group to itself, waiting while another run holds it

[concurrency]                     # the same, spelled out
group = "binaries"
mode = "shared"                   # "exclusive" (the default) or "shared"
limit = 4                         # shared holders at once
scope = "project"                 # "project" (the default), "checkout" or "machine"
on_busy = "refuse"                # "wait" (the default) or "refuse": exit 75 at once
```

`project` is every checkout whose `caim.toml` gives the same name, worktrees included; `checkout` is one directory; `machine` is every project of the user. A `limit` is the group's: the tasks of a `caim.toml` that hold one group in one scope as shared give the same `limit`, or none, and a `caim.toml` where they differ is invalid. An exclusive holder of the same group takes no limit. A waiting run says who holds the group and waits for its release, never for a time. A run passes its groups to the tasks it requires and to a caim its command starts, so neither waits on it. The locks are flock(2)ed files under `~/Library/Caches/caim/locks` on macOS and `$XDG_CACHE_HOME/caim/locks` elsewhere (`CAIM_LOCK_DIR` overrides it); the kernel frees them when a holder dies.

Once an exclusive run is waiting, new shared runs wait too, even when a shared slot is free. A shared run with `on_busy = "refuse"` exits with 75 instead. Existing holders can finish. Caim gives exclusive waiters priority and makes no guarantee about their order.

### Environment

| Variable | Seen by | Holds |
|---|---|---|
| `CAIM_TASK` | the command, hooks | the task's name |
| `CAIM_ARG_<NAME>` | the command, hooks | each argument, upper-cased with `-` as `_` |
| `CAIM_PID` | stall diagnostics | the PID of the stalled command |
| `CAIM_STATUS`, `CAIM_STARTED` | after hooks | the status so far, and a file whose time marks the start |
| `CAIM_DECLARED` | the command | the file to append progress sources to |
| `CAIM_STALL_SECONDS` | the command | the idle time in effect |
| `CAIM_WATCHERS` | the command | the directory where nested supervisors register until they finish |
| `CAIM_LAUNCH_REGISTRY`, `CAIM_HELD` | the command | for a caim, or a launched app, the command starts |

Caim reads `CAIM_ROOT`, `CAIM_LOCK_DIR`, `CAIM_STALL_SECONDS`, `CAIM_WATCHERS`, `XDG_CACHE_HOME` and `TMPDIR`. Tasks, `caim run` and Lua's `caim.run` use a writable temporary directory for their own watcher registrations. With `caim run --defer DIR`, Caim uses the supplied directory for nested supervisors and leaves that directory in place.

## Exit status

A task that ran exits with its command's status, 128 plus the signal when a signal ended it. Caim's own statuses stay clear of the 1 and 2 most commands use:

| Status | Meaning |
|---|---|
| 64 | the arguments did not match the declaration |
| 73 | `init` found a `caim.toml` already there, or could not write one |
| 75 | a group with `on_busy = "refuse"` was busy or an exclusive waiter had priority |
| 78 | `caim.toml`, a task's `dir` or `CAIM_STALL_SECONDS` is invalid |
| 124 | the run stalled and was stopped |
| 125 | caim itself failed |
| 126 | the command could not be executed |
| 127 | the command was not found |
| 128+N | caim was interrupted by signal N and stopped the run |

A required task or a lock hook that does not succeed ends the run with its status.

## Shell completion

```bash
eval "$(caim completions zsh)"    # or bash; for zsh, after compinit
```

Completes the built-in commands, task names, a task's arguments and their choices, from the project the shell is in.

## Waiting from scripts

The scripts a task runs often have to wait: for a process to exit, a file to be written, a line to appear in a log. Caim gives them the same rule it follows itself, an event and never a fixed sleep, with an optional hang guard in seconds that only stops a wait that is stuck:

```
caim exit PID [GUARD]                         # a process exits
caim first-exit --pid A --pid B [--guard S]   # the first of several exits; prints "exit PID"
caim written FILE [GUARD]                     # a file is no longer empty
caim line --match FILE REGEX [--pid P]        # a line matches; --after FILE GATE REGEX matches after a gate
caim activity --pid P --idle S --log FILE     # watch a process caim did not start, by its progress
caim run --idle S --output FILE --outcome FILE [--on-stall SHELL_COMMAND] --step SIGNAL:SECONDS -- COMMAND
caim stop --group G --step TERM:20 --step KILL:20
```

| Status | Meaning |
|---|---|
| 0 | what was waited for happened |
| 1 | `line`: the process exited before a line matched |
| 64 | the arguments were invalid |
| 124 | the hang guard ran out, or the watched process stalled, or `stop` found processes outliving its last step |
| 125 | the watch itself failed |
| 128+N | caim was interrupted by signal N |

`run` writes how its command ended (`exit N`, `stall status=N`, `interrupted SIG status=N`, `unavailable status=N`) to its `--outcome` file. It exits 0 when the command exits and the result is recorded. If Caim cannot clear the file before starting or write the result afterward, it exits 125.

### Freshness stamps

`caim hash` reads NUL-separated paths on stdin and prints `shasum -a 256` lines for them. `caim hash-check LIST...` hashes the files those lists name and prints `<list>\t<file>` for every one that changed or is missing; it exits 0 when none did, 1 when some did, and 125 when a list cannot be read.

## Lua scripts

When a script has to wait on several things at once, shell gets awkward. `caim script FILE` runs a Lua 5.5 script that has a `caim` table; Lua is built into caim, so nothing else has to be installed. Every wait is a coroutine yield, and one event queue serves all of them: no threads, no polling, no fixed delay.

```lua
local log = "run.log"
local pid = caim.spawn{ "./long-job", output = log }
caim.declare("log", log)
local finished = caim.line(log, "^ALL DONE", pid)   -- false if the process exited first
local code = caim.exit(pid)
return finished and code or 1
```

| Function | Does |
|---|---|
| `caim.args` | The arguments as a table, from `CAIM_ARG_<NAME>` with the names lower-cased |
| `caim.task` | The name of the task running the script, from `CAIM_TASK` |
| `caim.spawn{ cmd, arg, ..., output = FILE, env = {K = V} }` | Starts a process with no stdin and returns its pid; `output` receives its stdout and stderr |
| `caim.exit(pid)` | Waits for a process this script started and returns its status, 128 plus the signal when a signal ended it; nil once it has been waited for |
| `caim.line(FILE, REGEX, pid)` | Waits for a line of the file to match a regular expression and returns `true`, or `false` when `pid`, if given, exited first without one; a file that does not exist yet is waited for |
| `caim.go(function)` | Starts a coroutine and returns its id; it runs when the script waits |
| `caim.join(id)` | Waits for a coroutine and returns what it returned |
| `caim.declare("log" or "dir", PATH)` | Declares a progress source to the caim running the task, as `CAIM_DECLARED` does; returns `false` when there is no such file to append to |
| `caim.usage(MESSAGE)` | Prints the message to stderr and ends the script with 64, from any coroutine |
| `caim.flags(args, { name = "--option", ... })` | The words of a command line: `"--option", value` for each argument of `args` (usually `caim.args`) that is not empty, in the order of the argument names |
| `caim.env(NAME, DEFAULT)` | The argument `NAME`, else the environment variable `NAME` upper-cased with `-` as `_`, else `DEFAULT` (nil without one); an empty value counts as none |
| `caim.root` | The project's root: `CAIM_ROOT`, else the nearest directory at or above the current one with a `caim.toml`, else the current directory |
| `caim.abs(PATH)` | The path made absolute against the current directory, with `.` and `..` resolved as text |
| `caim.first{ pid, pid, ... }` | Waits for the first of several processes this script started to exit and returns its pid; `caim.exit(pid)` then gives its status |
| `caim.stop(pid, { "TERM:20", "KILL:20" })` | Stops a process with `SIGNAL:SECONDS` steps, as `caim stop --pid` does; `true` when it is gone, `false` when it outlived the last step. The steps default to those shown |
| `caim.run{ cmd, arg, ..., output = FILE, logs = {...}, dirs = {...}, idle = S, on_stall = COMMAND, steps = {...}, env = {K = V} }` | Runs a command to its end under a stall guard, as `caim run` does: returns `"exit", status`, `"stall", status` after stopping it, or `"unavailable", status`. A run that TERM, INT, HUP or QUIT ended does not return: the script ends there with 128 plus the signal, after its deferred functions run; only in a deferred function, which cannot wait, does it return `"interrupted", signal`. `output`, required, starts empty, receives its output and is what the guard watches. `logs` and `dirs` are progress sources besides the output, as a task's `watch.logs` and `watch.dirs` are, for a command that writes its progress elsewhere; they may not exist yet, and relative paths are made absolute against the current directory, as `output` is. `idle` is the seconds without progress before it is stopped, by default the task's idle time (`CAIM_STALL_SECONDS`), else 180. See [stall diagnostics](#stall-diagnostics) for the optional command to run before stopping it. Every coroutine of the script waits while it runs |
| `caim.defer(function)` | Runs the function when the script ends, last registered first, whatever ended it: the end of the chunk, a Lua error, `caim.usage`, or TERM, INT, HUP or QUIT, after which the script ends with 128 plus the signal. A deferred function cannot wait, but can use `caim.stop` and `caim.run`, which block rather than wait, so `caim.run{ "rm", "-rf", tmp, output = log, idle = 10 }` cleans up; one that fails is reported and the rest still run |
| `caim.lines(FILE, REGEX)` | Iterates over the lines of the file that match the regular expression, giving the line and then each capture group; a file that does not exist has none |
| `caim.verdict()` | A collector of case verdicts, below |
| `caim.hash{ PATH, ... }` | The `shasum -a 256` lines for the files, as `caim hash` prints them; `nil` and the reason when one cannot be read |
| `caim.fresh{ STAMP, ... }` | Checks files against stamps, lists of those lines as `caim hash-check` reads them: `true` and an empty list when none changed, else `false` and a list of `{ list = STAMP, path = FILE }` for each file that changed or is missing; a stamp that does not exist is stale with no `path`, and one that is not made of such lines is an error |
| `caim.invoke(TASK, { name = value, ... })` | Runs another task of the project, as `caim TASK --name=value` would, waits for it, and returns its status. A value is a string or number, `true` gives a flag, `false` gives nothing; this task's own arguments are not passed on |

`require` finds a module next to the script (`util.lua` or `util/init.lua`) and in the project's `lua/` directory, and nowhere else: not the current directory, and no compiled modules.

A script's integer return value is its exit status, 0 otherwise, and it ends when its chunk does: processes it started and coroutines still waiting are not stopped. A Lua error, or a script that cannot be read, ends it with 125 and the message on stderr; a missing `FILE` is 64. A script in which every coroutine waits on another fails with 125 rather than hang. `script` is not a task name.

An error names the file and line, `tasks/build.lua:12: message`, with a stack traceback. `caim script --check FILE...` compiles each script without running it, reports every one that does not compile, and exits 125 if any does not, 0 otherwise; it checks syntax only, not names or the `caim` functions' arguments.

When a script waits on the wrong thing, `CAIM_SCRIPT_TRACE=1` shows on stderr what each coroutine does, numbered as `caim.go` numbers them and 0 for the chunk itself: when it starts, each wait with its arguments and the line of the script that made it, the values it wakes with, and its end. The lines are for people and may change in any release; tasks the script invokes inherit the variable.

```
caim trace: 0 starts
caim trace: 0 waits line /work/run.log ^READY 4242 at tasks/boot.lua:8
caim trace: 0 wakes with true
caim trace: 0 ends
```

`caim script --types` prints type definitions of the `caim` table for the [Lua language server](https://luals.github.io), so an editor completes the functions and checks their arguments. They describe the caim that printed them; write them again after upgrading. Put the file in a directory the server reads as a library, with a `.luarc.json` at the project's root:

```sh
mkdir -p .luals && caim script --types > .luals/caim.d.lua
```

```json
{
  "runtime.version": "Lua 5.5",
  "workspace.library": [".luals"]
}
```

### Verdicts

A script that judges a run case by case, each PASS, FAIL or VOID (could not be judged), collects them with `caim.verdict()`:

```lua
local v = caim.verdict():expect{ "alpha", "beta", "gamma" }   -- a case never recorded is VOID
for _, verdict, name in caim.lines("run.log", "^VERDICT (\\w+) case=(\\S+)") do
  v:record(verdict, name)                                      -- a verdict other than the three is VOID
end
return v:finish()
```

`v:pass(name)`, `v:fail(name)`, `v:void(name)` and `v:record(verdict, name)` add a case; recording a case again keeps the worse verdict. `v:finish()` prints `VERDICT <verdict> case=<name>` for each case, the expected ones first, then `VERDICT <verdict> cases=N pass=P fail=F void=V`, and returns the worst verdict as 0 for PASS, 1 for FAIL and 2 for VOID; a verdict with no cases is VOID, since nothing was judged. These are the task's own statuses, as any command's are, and distinct from the ones caim keeps for itself, such as 124 for a run that stalled.

### Script tasks

A task can be a script: `script = "tasks/build.lua"` in place of `run`. The task's command is then caim running the script, from the project's root unless `dir` says otherwise, so the stall guard and the progress the script declares, the process group, stop steps, signals, `env`, hooks and the exit status work as they do for `run`. `caim <task> --help` names the script and `--dry-run` prints `script:` where it would print `run:`. A script that does not exist ends the task with 127 before anything starts. Run by hand as `caim script FILE`, outside a task, a script runs alone; when it is the script of a task with `requires`, a line on stderr names the task and the requires that did not run.

## Compatibility

Versions follow [Semantic Versioning](https://semver.org). What scripts and tools read is the public interface: the `caim.toml` keys and what they mean, the commands and options, the exit statuses, the `[<task>] exit=N` line, the `CAIM_` environment variables, the waiting modes' arguments and statuses, and the `hash` and `hash-check` formats. From 1.0, changing or removing any of these takes a major version; adding to them takes a minor one. Messages on stderr and the `--dry-run` listing are for people and may change in any release. Before 1.0, a minor version may break the interface, and its release notes say how.

## Platforms

macOS and Linux. Everything that depends on the operating system is in `src/native/`, one file per platform.

## Development

This repository is a caim project: `./caim` builds caim from these sources when they change, then runs it. [mise](https://mise.jdx.dev) supplies the tools pinned in `mise.toml`; the tests also need `expect`, `zsh`, `perl` and `shasum`, which macOS has and Debian and Ubuntu install with `apt-get install expect zsh`.

```bash
mise install
cargo fetch --locked          # the crates, once: ./caim builds offline
./caim check                  # lint, test, launcher and terminal, as CI does
./caim fmt                    # cargo fmt
./caim test --filter NAME     # one test
```

`./caim --build` only brings the binary up to date, and `./caim --check` exits 1 when it is stale. Local builds report `caim 0.0.0` by default.

To release, push a tag such as `v3.0.0` on a commit on main. The workflow sets `CAIM_VERSION` to the tag without the leading `v` at compile time and checks each binary’s `--version` before packaging it. A tag such as `v3.0.0-rc.1` creates a prerelease. Leave the package version in `Cargo.toml` and `Cargo.lock` at `0.0.0`.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
