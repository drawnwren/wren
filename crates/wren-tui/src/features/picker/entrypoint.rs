use crate::App;
use crate::features::{BoundCommand, BoundEx, command};
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "picker",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[KeymapGroup { prefix: "f", description: "find" }],
};

pub const COMMANDS: &[BoundCommand] = &[
    command("b", "picker.buffers", "buffers", CommandClass::Task, App::start_buffer_picker),
    command("ff", "picker.files", "files", CommandClass::Task, |app| app.start_file_picker("")),
    command("fb", "picker.browser", "file browser", CommandClass::Task, App::start_file_browser),
    command("f.", "picker.resume", "resume picker", CommandClass::Task, App::resume_picker),
    command("fo", "picker.recent", "recent files", CommandClass::Task, App::start_recent_picker),
    command("fr", "picker.grep", "grep Git root", CommandClass::Task, |app| app.start_grep_picker("")),
    command("fw", "picker.grep_word", "grep word", CommandClass::Task, App::start_grep_word_picker),
    command("fj", "picker.jumplist", "jumplist", CommandClass::Task, App::start_jumplist_picker),
    command("fd", "picker.diagnostics", "diagnostics", CommandClass::Task, App::start_diagnostic_picker),
];

pub const EX_COMMANDS: &[BoundEx] = &[];
