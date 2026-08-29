use crate::App;
use crate::features::{BoundCommand, BoundEx, command};
use wren_host::{CommandClass, Entrypoint};

pub const ENTRYPOINT: Entrypoint = Entrypoint { name: "repl", commands: &[], ex_commands: &[], keymap_groups: &[] };

pub const COMMANDS: &[BoundCommand] = &[command("ea", "repl.evaluate", "evaluate selection", CommandClass::Task, App::evaluate_in_repl)];

pub const EX_COMMANDS: &[BoundEx] = &[];
