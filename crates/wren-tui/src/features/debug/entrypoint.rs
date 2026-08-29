use crate::App;
use crate::features::{BoundCommand, BoundEx, command};
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "debug",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[KeymapGroup { prefix: "d", description: "debug" }],
};

pub const COMMANDS: &[BoundCommand] = &[
    command("dt", "debug.toggle", "toggle UI", CommandClass::Task, App::toggle_debug_ui),
    command("db", "debug.breakpoint", "breakpoint", CommandClass::Task, |app| app.toggle_breakpoint(None)),
    command("dB", "debug.conditional_breakpoint", "conditional breakpoint", CommandClass::Task, App::open_conditional_breakpoint_prompt),
    command("dl", "debug.repl", "REPL", CommandClass::Task, App::open_debug_repl),
    command("dc", "debug.continue", "continue", CommandClass::Task, |app| app.run_debug_action("dc")),
    command("ds", "debug.step_into", "step into", CommandClass::Task, |app| app.run_debug_action("ds")),
    command("dn", "debug.step_over", "step over", CommandClass::Task, |app| app.run_debug_action("dn")),
    command("do", "debug.step_out", "step out", CommandClass::Task, |app| app.run_debug_action("do")),
    command("dr", "debug.restart", "restart", CommandClass::Task, |app| app.run_debug_action("dr")),
];

pub const EX_COMMANDS: &[BoundEx] = &[];
