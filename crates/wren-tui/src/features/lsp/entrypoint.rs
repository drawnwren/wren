use crate::App;
use crate::PendingLspRequest;
use crate::features::{BoundCommand, BoundEx, command, ex};
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "lsp",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[
        KeymapGroup { prefix: "c", description: "code" },
        KeymapGroup { prefix: "e", description: "evaluate/diagnostic" },
    ],
};

pub const COMMANDS: &[BoundCommand] = &[
    command("e", "diagnostic.show", "diagnostic float", CommandClass::Realtime, App::show_cursor_diagnostic),
    command("rn", "lsp.rename", "rename", CommandClass::Task, App::open_rename_prompt),
    command("ca", "lsp.code_action", "code action", CommandClass::Task, App::lsp_code_action),
    command("D", "lsp.type_definition", "type definition", CommandClass::Task, |app| {
        app.dispatch_lsp_cursor_request(PendingLspRequest::TYPE_DEFINITION)
    }),
    command("Wa", "workspace.add_folder", "add workspace folder", CommandClass::Realtime, |app| {
        app.lsp_workspace_folder("workspace/didChangeWorkspaceFolders", true)
    }),
    command("Wr", "workspace.remove_folder", "remove workspace folder", CommandClass::Realtime, |app| {
        app.lsp_workspace_folder("workspace/didChangeWorkspaceFolders", false)
    }),
    command("Wl", "workspace.list_folders", "list workspace folders", CommandClass::Realtime, App::list_workspace_folders),
];

pub const EX_COMMANDS: &[BoundEx] = &[ex(&["RustLsp"], App::run_rust_lsp_command)];

impl App {
    pub(crate) fn run_rust_lsp_command(&mut self, mut words: std::str::SplitWhitespace<'_>) -> anyhow::Result<()> {
        match words.next() {
            Some("testables" | "test") => self.open_terminal(Some("cargo"), &["test".into()]),
            Some("debuggables" | "debug") => self.open_debug_repl(),
            _ => self.open_terminal(Some("cargo"), &["run".into()]),
        }
    }
}
