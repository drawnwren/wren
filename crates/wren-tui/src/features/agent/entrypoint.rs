use crate::App;
use crate::features::{BoundCommand, BoundEx, command, ex};
use wren_host::{CommandClass, Entrypoint};

pub const ENTRYPOINT: Entrypoint = Entrypoint { name: "agent", commands: &[], ex_commands: &[], keymap_groups: &[] };

pub const COMMANDS: &[BoundCommand] = &[command("a", "ai.chat", "OMP/ACP agent hub", CommandClass::Realtime, App::toggle_agent_sidebar)];

pub const EX_COMMANDS: &[BoundEx] = &[
    ex(&["AvanteToggle"], |app, _| app.toggle_agent_sidebar()),
    ex(&["Codex", "AvanteChat", "AvanteAsk"], App::run_ai_prompt),
];

impl App {
    pub(crate) fn run_ai_prompt(&mut self, words: std::str::SplitWhitespace<'_>) -> anyhow::Result<()> {
        let prompt = words.collect::<Vec<_>>().join(" ");
        if prompt.is_empty() { self.open_agent_sidebar() } else { self.start_ai_task(&prompt) }
    }
}
