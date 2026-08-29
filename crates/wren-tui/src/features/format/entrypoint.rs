use anyhow::Result;

use crate::App;
use crate::features::{BoundCommand, BoundEx, command, ex};
use wren_host::{CommandClass, Entrypoint};

pub const ENTRYPOINT: Entrypoint = Entrypoint { name: "format", commands: &[], ex_commands: &[], keymap_groups: &[] };

pub const COMMANDS: &[BoundCommand] = &[command("f", "format.document", "format", CommandClass::Task, App::format_active_language)];

pub const EX_COMMANDS: &[BoundEx] = &[
    ex(&["FormatToggle"], |app, _| app.toggle_global_format()),
    ex(&["FormatToggle!"], |app, _| app.toggle_buffer_format()),
];

impl App {
    pub(crate) fn toggle_global_format(&mut self) -> Result<()> {
        self.format_on_save = !self.format_on_save;
        self.set_message(format!("format-on-save globally {}", if self.format_on_save { "enabled" } else { "disabled" }))
    }

    pub(crate) fn toggle_buffer_format(&mut self) -> Result<()> {
        let document_id = self.active.document_id;
        let disabled = !self.format_disabled.remove(&document_id);
        self.format_disabled.extend(disabled.then_some(document_id));
        self.set_message(format!("format-on-save for buffer {}", if disabled { "disabled" } else { "enabled" }))
    }
}
