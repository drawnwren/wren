use wren_grammar::KeyEvent;
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

use crate::App;
use crate::features::{BoundCommand, BoundEx, command};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "editor",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[KeymapGroup { prefix: "j", description: "jump" }, KeymapGroup { prefix: "w", description: "write/workspace" }],
};

pub const COMMANDS: &[BoundCommand] = &[
    command(" ", "selection.line", "select line", CommandClass::Realtime, |app| {
        app.dispatch_key(KeyEvent::character('V'));
        Ok(())
    }),
    command("q", "editor.quit", "quit", CommandClass::Realtime, |app| app.execute_ex("q")),
    command("w", "file.write", "write", CommandClass::Task, |app| app.save(None)),
    command("x", "search.clear", "clear search", CommandClass::Realtime, |app| {
        app.search_highlight = false;
        app.message.clear();
        Ok(())
    }),
    command("jj", "jump.ace", "visible character", CommandClass::Realtime, App::start_ace_jump),
];

pub const EX_COMMANDS: &[BoundEx] = &[];
