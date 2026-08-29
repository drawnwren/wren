use crate::App;
use crate::features::{BoundCommand, BoundEx, command};
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "haskell",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[KeymapGroup { prefix: "h", description: "haskell" }, KeymapGroup { prefix: "r", description: "repl" }],
};

pub const COMMANDS: &[BoundCommand] = &[
    command("hw", "haskell.hoogle", "Hoogle", CommandClass::Task, App::open_hoogle),
    command("hs", "haskell.signature", "signature", CommandClass::Task, App::hoogle_signature),
    command("hl", "haskell.code_lens", "code lens", CommandClass::Task, App::lsp_code_lens),
    command("rr", "haskell.repl_package", "package GHCi", CommandClass::Task, |app| app.open_haskell_repl(true)),
    command("rf", "haskell.repl_file", "file GHCi", CommandClass::Task, |app| app.open_haskell_repl(false)),
    command("rq", "haskell.repl_quit", "quit GHCi", CommandClass::Task, App::quit_repl),
];

pub const EX_COMMANDS: &[BoundEx] = &[];
