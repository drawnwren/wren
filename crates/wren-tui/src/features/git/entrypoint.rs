use crate::App;
use crate::features::{BoundCommand, BoundEx, command, ex};
use wren_host::{CommandClass, Entrypoint, KeymapGroup};

pub const ENTRYPOINT: Entrypoint = Entrypoint {
    name: "git",
    commands: &[],
    ex_commands: &[],
    keymap_groups: &[KeymapGroup { prefix: "g", description: "git" }],
};

pub const COMMANDS: &[BoundCommand] = &[
    command("gs", "git.stage_hunk", "stage hunk", CommandClass::Task, App::git_stage_hunk),
    command("gr", "git.reset_hunk", "reset hunk", CommandClass::Task, App::git_reset_hunk),
    command("gS", "git.stage_buffer", "stage buffer", CommandClass::Task, App::git_stage_buffer),
    command("gu", "git.undo_stage", "undo stage", CommandClass::Task, App::git_undo_stage_hunk),
    command("gp", "git.preview_hunk", "preview hunk", CommandClass::Task, App::git_preview_hunk),
    command("gb", "git.blame_line", "blame line", CommandClass::Task, App::git_blame_line),
    command("gd", "git.diff_index", "diff index", CommandClass::Task, App::git_diff_index),
];

pub const EX_COMMANDS: &[BoundEx] = &[
    ex(&["Git"], App::open_git),
    ex(&["Gwrite"], |app, _| app.git_stage_buffer()),
    ex(&["Gdiffsplit"], |app, _| app.git_diff_index()),
];
