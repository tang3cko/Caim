use super::Command;

pub const COMMAND: Command = Command {
    name: "run",
    aliases: &[],
    about: "run a command under a stall guard",
    usage: "usage: caim run --idle SECONDS --output FILE --outcome FILE [--on-stall SHELL_COMMAND] --step SIGNAL:SECONDS [--step SIGNAL:SECONDS ...] -- COMMAND...\n\nOn a stall, run SHELL_COMMAND once with CAIM_PID before stopping the command (15 s limit).\n",
    exec: super::wait,
};
