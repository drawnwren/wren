use anyhow::Result;
use wren_host::CommandDecl;
use wren_types::{CommandClass, CommandSchema};

use crate::App;

pub struct BoundCommand {
    pub decl: CommandDecl,
    pub execute: fn(&mut App) -> Result<()>,
}

pub struct BoundEx {
    pub names: &'static [&'static str],
    pub execute: fn(&mut App, std::str::SplitWhitespace<'_>) -> Result<()>,
}

pub const fn command(
    sequence: &'static str,
    name: &'static str,
    description: &'static str,
    class: CommandClass,
    execute: fn(&mut App) -> Result<()>,
) -> BoundCommand {
    BoundCommand { decl: CommandDecl { sequence, name, description, class }, execute }
}

pub const fn ex(names: &'static [&'static str], execute: fn(&mut App, std::str::SplitWhitespace<'_>) -> Result<()>) -> BoundEx {
    BoundEx { names, execute }
}

include!(concat!(env!("OUT_DIR"), "/discovered_features.rs"));

pub fn command_schemas() -> Vec<CommandSchema> {
    discovered_commands()
        .into_iter()
        .map(|command| CommandSchema {
            name: command.decl.name.into(),
            description: command.decl.description.into(),
            class: command.decl.class,
            arguments: Vec::new(),
        })
        .collect()
}

pub fn execute_ex(app: &mut App, name: &str, words: std::str::SplitWhitespace<'_>) -> Result<bool> {
    for command in discovered_ex_commands() {
        if command.names.contains(&name) {
            (command.execute)(app, words)?;
            return Ok(true);
        }
    }
    Ok(false)
}
