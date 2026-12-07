# Porting caim to another operating system

caim builds on macOS and Linux. Everything that depends on the operating system is in one file per platform, `src/native/macos.rs` and `src/native/linux.rs`: `src/native/mod.rs` selects the one for the platform being built, and any other platform stops at a `compile_error!` that points here. The rest of `src/native/` is built once on what that file provides, and the rest of the crate is POSIX and plain Rust (`libc::access`, `mkdtemp`, `gmtime_r`, `signal`, `kill`, `waitpid`, `tcsetpgrp`, `flock`, and `std`), so a port to another Unix adds one file and touches little else.

## What a platform file provides

A port adds `src/native/<os>.rs` and selects it in `src/native/mod.rs` with `#[cfg(target_os = "...")]` as `os`. It gives the items below, with the same meaning as the existing files; the compiler lists anything missing.

| Item | What it does | macOS | Linux |
|---|---|---|---|
| `Queue::new` | One place to wait on several things at once | a kqueue | an epoll, edge-triggered as kqueue's `EV_CLEAR` |
| `Queue::process(pid)` | Wait for a process to exit; false when it has already gone | `EVFILT_PROC`/`NOTE_EXIT` | a `pidfd_open` descriptor (Linux 5.3 and later) |
| `Queue::readable(fd)` | Wait for a pipe to have bytes or its end | `EVFILT_READ` | the pipe on the epoll |
| `Queue::termination()` | TERM, INT, HUP and QUIT reach caim as events instead of ending it | `SIG_IGN` plus `EVFILT_SIGNAL` | blocked, and read from a `signalfd` |
| `Queue::children()` | A child's change of state (SIGCHLD) is an event; registered before the spawn | `EVFILT_SIGNAL`, SIGCHLD left at its default | SIGCHLD blocked, on the `signalfd` |
| `Queue::suspension()` | SIGTSTP to caim is an event | `SIG_IGN` plus `EVFILT_SIGNAL` | blocked, on the `signalfd` |
| `Queue::watch(path, follow, interest)` | Watch a path for an `Interest` and return a `Watch`; the error is the open's, so a missing path can be told apart | the path opened with `O_EVTONLY` and registered with `EVFILT_VNODE` | `inotify_add_watch` with `IN_MASK_ADD`; the kernel gives one watch per inode, so watches of the same inode share it and each has its own token |
| `Queue::wait(seconds)` | The `Event`s that arrived, or none when the hang guard is up; a termination signal is `Error::Interrupted` | `kevent` | `epoll_wait`; an inotify queue overflow reaches every watch |
| `Watch`, `Watch::token()` | One path watch, ended when dropped, and the `Token` its `Changed` events carry | the descriptor | a counter; the kernel watch goes with its last `Watch` |
| `alive(pid)` | Whether a process is running; a zombie has left | libproc `proc_pidinfo`, not `SZOMB` | `/proc/PID/stat`, not state `Z` or `X` |
| `group_members(group)` | The members of a process group | libproc `proc_listpids` with `PROC_PGRP_ONLY` | the `/proc/*/stat` entries whose `pgrp` matches |
| `stopped(pid)`, `stopped_or_exited(pid)` | Whether a child stopped (`waitid` with `WSTOPPED`, never reaping an exit) | `siginfo_t` fields | the `siginfo_t` fields as glibc lays them out |
| `restore_platform()` | Undo what the queues did to the signal mask | nothing | unblock, after taking any signal still pending |
| `start(plan, program, output, environment)` | Start `program`, the file process.rs resolved for the run's command against its effective PATH, with the plan's command as argv, in a process group it leads, stdin from /dev/null, stdout and stderr to the output file or the pipe, in the plan's directory, with the given environment, every signal at its default and none blocked | `posix_spawn` with `posix_spawn_file_actions_addchdir_np` | the same (glibc 2.29 and later) |

A signal a queue takes blocked must be unblocked for caim to stop itself with it; `process.rs` does that around its own suspension.

What each `Interest` means, so a port can map it to its own events:

| Interest | Reported when | macOS vnode flags | Linux inotify mask |
|---|---|---|---|
| `Written` | a file is written to or extended, or a directory's entries change | `NOTE_WRITE \| NOTE_EXTEND` | `IN_MODIFY` and the entry events |
| `Touched` | `Written`, or the file's times or attributes change | plus `NOTE_ATTRIB` | plus `IN_ATTRIB` |
| `Entries` | a directory's entries change | `NOTE_WRITE` | `IN_CREATE \| IN_DELETE \| IN_MOVED_FROM \| IN_MOVED_TO` |
| `Source` | anything that can change what a declared log or directory reads | `NOTE_WRITE \| NOTE_EXTEND \| NOTE_ATTRIB \| NOTE_DELETE \| NOTE_RENAME \| NOTE_REVOKE` | `IN_MODIFY \| IN_ATTRIB`, the entry events, `IN_DELETE_SELF \| IN_MOVE_SELF` |
| `Ancestor` | the nearest existing ancestor of a declared path that does not exist yet changes | `NOTE_WRITE \| NOTE_DELETE \| NOTE_RENAME \| NOTE_REVOKE` | the entry events, `IN_DELETE_SELF \| IN_MOVE_SELF` |

## What is built on it once

- `events.rs`: `Event`, `Token`, `Interest`, the signal dispositions caim changes and restores, and `monotonic()`.
- `sources.rs`: `PosixFiles` and `Sources` (the declared logs, directories and declaration files, each followed on the path itself or on its nearest existing ancestor while it does not exist).
- `watch.rs`: the stall guard: no progress from any declared source for the stall time ends the run as VOID.
- `process.rs`: spawn, stop, reap and supervise a run, and `Job`, which suspends caim with its task and resumes both, handing the terminal back and forth.

## Bringing a port in

1. Add `src/native/<os>.rs` and its `#[cfg]` lines in `src/native/mod.rs`.
2. Run `./caim check` on that platform. For Linux, `./caim linux --task <task>` runs a task in an Apple container, and `./caim linux --clippy` runs clippy there.
3. Add the platform's runner to the `test` matrix in `.github/workflows/ci.yaml`.
