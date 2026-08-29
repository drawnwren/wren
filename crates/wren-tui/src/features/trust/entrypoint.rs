use crate::features::{BoundCommand, BoundEx, ex};
use wren_host::Entrypoint;

pub const ENTRYPOINT: Entrypoint = Entrypoint { name: "trust", commands: &[], ex_commands: &[], keymap_groups: &[] };

pub const COMMANDS: &[BoundCommand] = &[];

pub const EX_COMMANDS: &[BoundEx] = &[ex(&["Trust"], |app, _| app.trust_workspace())];
