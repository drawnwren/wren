pub mod entrypoint;

use crate::*;

impl App {
    pub(crate) fn toggle_breakpoint(&mut self, condition: Option<String>) -> Result<()> {
        let Some(path) = self.active.document.presentation_path().map(Path::to_path_buf) else {
            return self.set_message("breakpoints need a named buffer");
        };
        let line = self.active.editor.cursor_line_column().0 + 1;
        let file = self.breakpoints.entry(path.clone()).or_default();
        if file.remove(&line).is_some() {
            self.message = format!("removed breakpoint at {}:{line}", path.display());
        } else {
            let label = condition.as_deref().filter(|value| !value.is_empty()).map_or_else(String::new, |value| format!(" if {value}"));
            file.insert(line, condition.filter(|value| !value.is_empty()));
            self.message = format!("breakpoint at {}:{line}{label}", path.display());
        }
        Ok(())
    }

    pub(crate) fn debug_overlay(&self) -> DebugOverlay {
        let breakpoints = self
            .breakpoints
            .iter()
            .flat_map(|(path, lines)| {
                lines.iter().map(move |(line, condition)| {
                    format!("● {}:{line}{}", path.display(), condition.as_deref().map_or_else(String::new, |condition| format!(" if {condition}")))
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (line, column) = self.active.editor.cursor_line_column();
        let stacks = format!("▾ current thread\n  {}:{}:{}", self.active.name(), line + 1, column + 1);
        let repl = self
            .terminal
            .as_ref()
            .map(|_| self.terminal_frame().text.materialize_for_task().to_string())
            .unwrap_or_else(|| "Press <Space>dl to start the debugger REPL".to_owned());
        let limits = wren_scheduling::RuntimeLimits::for_terminal(self.viewport_columns, self.viewport_rows);
        let runtime_limits = format!(
            "frames={} mutations={} provider-revisions={} provider-demands={} tasks={}\ncontrol={} KiB bulk={} KiB snapshots={} MiB row-cache={} KiB",
            limits.frame_slots,
            limits.pending_mutations,
            limits.provider_revision_slots,
            limits.provider_demand_documents,
            limits.task_slots,
            limits.control_frame_bytes / 1024,
            limits.bulk_chunk_bytes / 1024,
            limits.provider_snapshot_bytes / (1024 * 1024),
            limits.retained_row_bytes / 1024,
        );
        DebugOverlay {
            panels: [
                DebugPanel { title: "Scopes", text: "▸ Locals\n▸ Arguments\n▸ Registers".into() },
                DebugPanel { title: "Breakpoints", text: if breakpoints.is_empty() { "No breakpoints".into() } else { breakpoints.into() } },
                DebugPanel { title: "Stacks", text: stacks.into() },
                DebugPanel { title: "Limits", text: runtime_limits.into() },
                DebugPanel { title: "REPL", text: repl.into() },
                DebugPanel { title: "Console", text: if self.message.is_empty() { "Debugger console".into() } else { self.message.clone().into() } },
            ],
        }
    }

    pub(crate) fn open_debug_repl(&mut self) -> Result<()> {
        let path = self.active.document.presentation_path().map(|path| path.to_string_lossy().into_owned());
        let language = language_bundle(self.active.document.presentation_path()).language_id;
        let (program, arguments): (&str, Vec<Box<str>>) = match language.as_ref() {
            "python" if executable_exists("python3") => {
                ("python3", path.map_or_else(|| vec!["-m".into(), "pdb".into()], |path| vec!["-m".into(), "pdb".into(), path.into_boxed_str()]))
            }
            "go" if executable_exists("dlv") => ("dlv", vec!["debug".into()]),
            "rust" | "c" | "cpp" if executable_exists("lldb") => ("lldb", path.map_or_else(Vec::new, |path| vec![path.into_boxed_str()])),
            _ => {
                return self.set_message(format!("no installed debugger for {language}"));
            }
        };
        self.open_terminal(Some(program), &arguments)
    }

    pub(crate) fn run_debug_action(&mut self, action: &str) -> Result<()> {
        if self.terminal.is_none() {
            self.open_debug_repl()?;
        }
        let command = match action {
            "dc" => "continue\n",
            "ds" => "step\n",
            "dn" => "next\n",
            "do" => "finish\n",
            "dr" => "run\n",
            _ => return Ok(()),
        };
        if let Some(terminal) = &mut self.terminal {
            terminal.send_input(command.as_bytes())?;
            self.input_focus = InputFocus::Terminal { escape_pending: false };
            self.message = format!("debug {action}");
        }
        Ok(())
    }

}
