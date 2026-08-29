pub mod entrypoint;

use crate::*;

impl App {
    pub(crate) fn quit_repl(&mut self) -> Result<()> {
        if let Some(terminal) = &mut self.terminal {
            terminal.send_input(b":quit\n")?;
            self.message = "REPL quit requested".to_owned();
        } else {
            self.message = "no active REPL".to_owned();
        }
        Ok(())
    }

    pub(crate) fn evaluate_in_repl(&mut self) -> Result<()> {
        let text = self.active.editor.contents();
        let expression = if matches!(self.active.editor.mode(), Mode::Visual | Mode::VisualLine) {
            text.get(self.active.editor.selection_byte_range()).unwrap_or_default().to_owned()
        } else {
            let line = self.active.editor.cursor_line_column().0;
            let start = self.active.editor.text().byte_of_line(line);
            let end = self.active.editor.text().byte_of_line(line + 1);
            text[start..end].trim_end().to_owned()
        };
        if self.terminal.is_none() {
            self.open_haskell_repl(false)?;
        }
        if let Some(terminal) = &mut self.terminal {
            terminal.send_input(expression.as_bytes())?;
            terminal.send_input(b"\n")?;
            self.input_focus = InputFocus::Terminal { escape_pending: false };
        }
        Ok(())
    }
}
