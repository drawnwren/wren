use super::*;

impl App {
    pub(crate) fn execute_ex(&mut self, input: &str) -> Result<()> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(());
        }
        if self.execute_custom_ex(input)? {
            return Ok(());
        }
        self.execute_ex_command(parse_ex(input)?)
    }

    fn execute_custom_ex(&mut self, input: &str) -> Result<bool> {
        let mut words = input.split_whitespace();
        let Some(name) = words.next() else {
            return Ok(false);
        };
        crate::features::execute_ex(self, name, words)
    }

    pub(crate) fn execute_ex_command(&mut self, command: ExCommand) -> Result<()> {
        match command {
            ExCommand::Goto { address } => {
                let line = self.resolve_address(&address)?;
                self.active.editor.set_cursor(self.active.editor.text().byte_of_line(line));
                if let Some((pattern, direction)) = address_search_pattern(&address) {
                    let persist = !pattern.is_empty();
                    let pattern = self.effective_search_pattern(pattern)?;
                    self.synchronize_search(&pattern, direction, persist)?;
                }
                Ok(())
            }
            ExCommand::Substitute { range, pattern, replacement, flags } => {
                let range = self.resolve_byte_range(range.as_ref())?;
                let substitute = self.resolve_substitute(&pattern, &replacement, flags, vec![range])?;
                self.start_substitution(substitute)
            }
            ExCommand::SubstituteRepeat { range, use_search_pattern, flags } => {
                let range = self.resolve_byte_range(range.as_ref())?;
                let substitute = self.resolve_repeated_substitute(use_search_pattern, flags, vec![range])?;
                self.start_substitution(substitute)
            }
            ExCommand::Global { range, invert, pattern, command } => self.execute_global(range.as_ref(), invert, &pattern, *command),
            ExCommand::Normal { range, keys, .. } => self.execute_normal(range.as_ref(), &keys),
            ExCommand::Write { range: Some(range), path: Some(path), .. } => self.write_range(&range, Path::new(path.as_ref())),
            ExCommand::Write { range: Some(_), path: None, .. } => Err(anyhow!("ranged :write requires a destination path")),
            ExCommand::Write { all: true, .. } => self.save_all(),
            ExCommand::Write { path, .. } => self.save(path.as_deref().map(Path::new)),
            ExCommand::WriteQuit { path, .. } => {
                self.save(path.as_deref().map(Path::new))?;
                self.quit = true;
                Ok(())
            }
            ExCommand::Quit { all, bang } => {
                let dirty = self.active.editor.is_dirty() || all && self.inactive.iter().any(|buffer| buffer.editor.is_dirty());
                if dirty && !bang {
                    self.show_error("E37: unsaved changes; use :q!")
                } else {
                    self.quit = true
                };
                Ok(())
            }
            ExCommand::Edit { bang, path } => match path {
                None => {
                    self.show_error("usage: :e[!] FILE");
                    Ok(())
                }
                Some(_) if self.active.editor.is_dirty() && !bang => {
                    self.show_error("E37: unsaved changes; use :e!");
                    Ok(())
                }
                Some(path) => self.open_buffer(Path::new(path.as_ref())),
            },
            ExCommand::Buffer { action, bang, target } => self.buffer_command(action, bang, target.as_deref()),
            ExCommand::Split { vertical, path } => {
                if let Some(path) = path {
                    self.open_buffer(Path::new(path.as_ref()))?;
                }
                let (axis, message) =
                    if vertical { (SplitAxis::Vertical, "vertical split created") } else { (SplitAxis::Horizontal, "horizontal split created") };
                self.views.split_active(axis)?;
                self.set_message(message.to_owned())
            }
            ExCommand::Close { bang } => {
                if self.active.editor.is_dirty() && !bang {
                    self.show_error("E37: unsaved changes; use :close!");
                    return Ok(());
                }
                self.views.close_active_window()?;
                self.activate_view_buffer()
            }
            ExCommand::Tab { action, path } => self.tab_command(action, path.as_deref()),
            ExCommand::Undo => {
                let transaction = self.active.editor.undo()?;
                self.after_transaction(transaction);
                Ok(())
            }
            ExCommand::Redo => {
                let transaction = self.active.editor.redo()?;
                self.after_transaction(transaction);
                Ok(())
            }
            ExCommand::Echo { expression } => {
                let value = evaluate_expression(&expression, &self.expression_context())?;
                self.set_message(expression_editor_text(&value))
            }
            ExCommand::Registers { names } => {
                let entries = self
                    .active
                    .editor
                    .registers()
                    .filter(|(name, _)| names.is_empty() || names.contains(*name))
                    .map(|(name, value)| format!("\"{name} {}", compact(value.text.as_ref(), 24)))
                    .collect();
                self.set_message(joined_entries(entries, "no registers"))
            }
            ExCommand::Marks { names } => {
                let entries = self
                    .active
                    .editor
                    .marks()
                    .filter(|(name, _)| names.is_empty() || names.contains(*name))
                    .map(|(name, byte)| format!("'{name}={byte}"))
                    .collect();
                self.set_message(joined_entries(entries, "no marks"))
            }
            ExCommand::NoHighlight => {
                self.search_highlight = false;
                self.message.clear();
                Ok(())
            }
            ExCommand::Help { topic } => self.set_message(
                topic.map_or_else(|| "run `wren --help` for the command reference".to_owned(), |topic| format!("help for {topic}: run `wren --help`")),
            ),
            ExCommand::Messages => self.show_debug_output(),
            ExCommand::Grep { pattern, paths } => self.grep(&pattern, &paths),
            ExCommand::Cdo { command } => self.execute_cdo(*command),
            ExCommand::ConvertUtf8 if self.active.document.encoding() == DocumentEncoding::Utf8 => self.set_message("document is already UTF-8".to_owned()),
            ExCommand::ConvertUtf8 => {
                let converted = self.active.document.convert_to_utf8()?;
                self.active.editor.set_read_only(false);
                let transaction = Transaction::new(self.active.editor.revision(), vec![Edit::new(0..self.active.editor.text().len_bytes(), converted)])?;
                self.active.editor.apply_transaction(transaction.clone())?;
                self.after_transaction(Some(transaction));
                self.set_message("converted invalid bytes to explicit UTF-8 \\xNN escapes".to_owned())
            }
            ExCommand::Terminal { program, arguments } => self.open_terminal(program.as_deref(), &arguments),
            ExCommand::Make { program, arguments } => self.start_make_task(&program, &arguments),
            ExCommand::Format { program, arguments } => self.start_format_task(&program, &arguments),
            ExCommand::Find { query } => self.start_file_picker(&query),
        }
    }

    pub(crate) fn effective_search_pattern(&self, pattern: &str) -> Result<String> {
        if pattern.is_empty() {
            self.active.editor.last_search().map(|(pattern, _)| pattern.to_owned()).ok_or_else(|| anyhow!("no previous search pattern"))
        } else {
            Ok(pattern.to_owned())
        }
    }

    pub(crate) fn resolve_address(&self, address: &ExAddress) -> Result<usize> {
        let text = self.active.editor.contents();
        let current = self.active.editor.cursor_line_column().0;
        let last = self.active.editor.text().line_of_byte(text.len());
        let line = match address {
            ExAddress::Current => current,
            ExAddress::Last => last,
            ExAddress::Line(line) => line.saturating_sub(1).min(last),
            ExAddress::Mark(name) => {
                self.active.editor.mark(*name).map(|byte| self.active.editor.text().line_of_byte(byte)).ok_or_else(|| anyhow!("mark '{name} is not set"))?
            }
            ExAddress::SearchForward(pattern) => {
                let cursor = self.active.editor.primary_cursor().min(text.len());
                let pattern = self.effective_search_pattern(pattern)?;
                self.active
                    .editor
                    .preview_search(&pattern, SearchDirection::Forward, cursor)?
                    .map(|byte| self.active.editor.text().line_of_byte(byte))
                    .ok_or_else(|| anyhow!("pattern not found: {pattern}"))?
            }
            ExAddress::SearchBackward(pattern) => {
                let cursor = self.active.editor.primary_cursor().min(text.len());
                let pattern = self.effective_search_pattern(pattern)?;
                self.active
                    .editor
                    .preview_search(&pattern, SearchDirection::Backward, cursor)?
                    .map(|byte| self.active.editor.text().line_of_byte(byte))
                    .ok_or_else(|| anyhow!("pattern not found: {pattern}"))?
            }
            ExAddress::Offset { base, delta } => {
                let base = self.resolve_address(base)?;
                base.saturating_add_signed(*delta as isize).min(last)
            }
        };
        Ok(line)
    }

    pub(crate) fn resolve_line_range(&self, range: Option<&ExRange>) -> Result<Range<usize>> {
        let current = self.active.editor.cursor_line_column().0;
        let last = self.active.editor.text().line_of_byte(self.active.editor.text().len_bytes());
        let (start, end) = if let Some(range) = range {
            let start = self.resolve_address(&range.start)?;
            let end = range.end.as_ref().map_or(Ok(start), |address| self.resolve_address(address))?;
            (start.min(end), start.max(end))
        } else {
            (current, current)
        };
        Ok(start.min(last)..end.min(last).saturating_add(1))
    }

    pub(crate) fn resolve_byte_range(&self, range: Option<&ExRange>) -> Result<Range<usize>> {
        let lines = self.resolve_line_range(range)?;
        Ok(self.active.editor.text().byte_of_line(lines.start)..self.active.editor.text().byte_of_line(lines.end))
    }

    pub(crate) fn execute_normal(&mut self, range: Option<&ExRange>, keys: &str) -> Result<()> {
        let lines: Vec<_> = self.resolve_line_range(range)?.collect();
        for line in lines.into_iter().rev() {
            self.active.editor.set_cursor(self.active.editor.text().byte_of_line(line));
            for key in ex_normal_keys(keys) {
                self.dispatch_key(key);
            }
        }
        Ok(())
    }

    pub(crate) fn execute_global(&mut self, range: Option<&ExRange>, invert: bool, pattern: &str, command: ExCommand) -> Result<()> {
        let lines = if range.is_some() {
            self.resolve_line_range(range)?
        } else {
            0..self.active.editor.text().line_of_byte(self.active.editor.text().len_bytes()).saturating_add(1)
        };
        let persist_pattern = !pattern.is_empty();
        let pattern = self.effective_search_pattern(pattern)?;
        let compiled = self.active.editor.compile_search_pattern(&pattern, CaseOverride::Default)?;
        let text = self.active.editor.contents();
        let selected = lines
            .filter_map(|line| {
                let start = self.active.editor.text().byte_of_line(line);
                let end = self.active.editor.text().byte_of_line(line.saturating_add(1));
                (compiled.is_match(&text[start..end]) != invert).then_some((line, start..end))
            })
            .collect::<Vec<_>>();
        self.synchronize_search(&pattern, SearchDirection::Forward, persist_pattern)?;
        let selected_ranges = || selected.iter().map(|(_, range)| range.clone()).collect();
        match &command {
            ExCommand::Substitute { pattern, replacement, flags, .. } => {
                let substitute = self.resolve_substitute(pattern, replacement, *flags, selected_ranges())?;
                return self.start_substitution(substitute);
            }
            ExCommand::SubstituteRepeat { use_search_pattern, flags, .. } => {
                let substitute = self.resolve_repeated_substitute(*use_search_pattern, *flags, selected_ranges())?;
                return self.start_substitution(substitute);
            }
            _ => {}
        }
        for (line, _) in selected.into_iter().rev() {
            self.active.editor.set_cursor(self.active.editor.text().byte_of_line(line));
            match &command {
                ExCommand::Normal { keys, .. } => {
                    for key in ex_normal_keys(keys) {
                        self.dispatch_key(key);
                    }
                }
                _ => self.execute_ex_command(command.clone())?,
            }
        }
        Ok(())
    }

    pub(crate) fn open_buffer(&mut self, path: &Path) -> Result<()> {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.active.document.presentation_path().is_some_and(|open| same_path(open, &resolved)) {
            self.record_file(&resolved);
            return Ok(());
        }
        if let Some(index) = self.inactive.iter().position(|buffer| buffer.document.presentation_path().is_some_and(|open| same_path(open, &resolved))) {
            self.switch_to_inactive(index)?;
            self.record_file(&resolved);
            return Ok(());
        }
        let document_id = stable_document_id(Some(&resolved));
        let buffer_id = self.views.add_buffer();
        let (mut buffer, message) = BufferState::open(buffer_id, document_id, Some(&resolved), None)?;
        apply_client_state(&mut buffer, &self.client_state)?;
        if let Some(pattern) = self.client_state.search_history().last() {
            buffer.editor.set_search(pattern.clone(), self.last_search_direction)?;
        }
        let replace_stale = !buffer.editor.is_dirty();
        self.mutations.register(document_id, buffer.editor.contents(), replace_stale)?;
        self.autosave_active_if_named()?;
        let previous = std::mem::replace(&mut self.active, buffer);
        self.inactive.push(previous);
        self.views.set_active_buffer(buffer_id);
        self.message = message;
        self.record_active_file();
        self.prime_active_syntax();
        self.begin_lsp_start();
        Ok(())
    }

    pub(crate) fn current_jump_location(&self) -> Option<DurableJumpEntry> {
        self.active.document.presentation_path().map(|path| DurableJumpEntry {
            document_id: self.active.document_id,
            anchor: Anchor { byte: self.active.editor.primary_cursor(), bias: Bias::Right },
            path_hint: Some(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned().into_boxed_str()),
        })
    }

    pub(crate) fn entry_cursor_byte(&self, entry: &QuickfixEntry) -> usize {
        let line = entry.line.saturating_sub(1);
        let start = self.active.editor.text().byte_of_line(line);
        let end = self.active.editor.text().byte_of_line(line.saturating_add(1));
        let text = self.active.editor.contents();
        let line_text = text.get(start..end).unwrap_or_default();
        let column = entry.column.saturating_sub(1);
        if !entry.column_utf16 {
            return start.saturating_add(column.min(line_text.len()));
        }
        start.saturating_add(utf16_column_to_byte(line_text, column).unwrap_or(line_text.len()))
    }

    pub(crate) fn record_navigation(&mut self, origin: DurableJumpEntry, target: DurableJumpEntry) {
        if origin == target {
            return;
        }
        let retained = self.jump_index.map_or(self.jump_history.len(), |index| index.saturating_add(1));
        self.jump_history.truncate(retained);
        if self.jump_history.last() != Some(&origin) {
            self.jump_history.push(origin);
        }
        if self.jump_history.last() != Some(&target) {
            self.jump_history.push(target);
        }
        self.jump_index = self.jump_history.len().checked_sub(1);
        self.persist_jump_list();
    }

    pub(crate) fn navigate_to_entry(&mut self, entry: &QuickfixEntry) -> Result<()> {
        let origin = self.current_jump_location();
        self.open_buffer(&entry.path)?;
        let byte = self.entry_cursor_byte(entry);
        self.active.editor.set_cursor(byte);
        if let (Some(origin), Some(target)) = (origin, self.current_jump_location()) {
            self.record_navigation(origin, target);
        }
        Ok(())
    }

    pub(crate) fn navigate_global_jump(&mut self, backward: bool) -> Result<bool> {
        let Some(index) = self.jump_index else {
            return Ok(false);
        };
        let next = if backward { index.checked_sub(1) } else { index.checked_add(1).filter(|next| *next < self.jump_history.len()) };
        let Some(next) = next else {
            return Ok(false);
        };
        let target = self.jump_history[next].clone();
        self.open_buffer(Path::new(target.path_hint.as_deref().ok_or_else(|| anyhow!("jump has no path"))?))?;
        self.active.editor.set_cursor(target.anchor.byte);
        self.jump_index = Some(next);
        self.persist_jump_list();
        self.message = format!("jump {} of {}", next + 1, self.jump_history.len());
        Ok(true)
    }

    pub(crate) fn persist_jump_list(&mut self) {
        self.after_effect(TransactionBatch::new(), vec![StateDelta::JumpList { entries: self.jump_history.clone(), current: self.jump_index }]);
    }

    pub(crate) fn record_active_file(&mut self) {
        if let Some(path) = self.active.document.presentation_path().map(Path::to_path_buf) {
            self.record_file(&path);
        }
    }

    pub(crate) fn record_file(&mut self, path: &Path) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.recent_files.retain(|recent| !same_path(recent, &path));
        self.recent_files.insert(0, path);
        self.recent_files.truncate(100);
        if let Err(error) = save_recent_files(&self.recent_files) {
            self.show_error(format!("oldfiles: {error}"));
        }
    }

    pub(crate) fn switch_to_inactive(&mut self, index: usize) -> Result<()> {
        self.autosave_active_if_named()?;
        let buffer = self.inactive.get_mut(index).ok_or_else(|| anyhow!("buffer index disappeared"))?;
        std::mem::swap(&mut self.active, buffer);
        self.views.set_active_buffer(self.active.buffer_id);
        self.message = self.active.name();
        self.prime_active_syntax();
        self.begin_lsp_start();
        Ok(())
    }

    pub(crate) fn activate_view_buffer(&mut self) -> Result<()> {
        let wanted = self.views.active_buffer();
        if wanted == self.active.buffer_id {
            return Ok(());
        }
        let index = self.inactive.iter().position(|buffer| buffer.buffer_id == wanted).ok_or_else(|| anyhow!("view references a missing buffer"))?;
        self.switch_to_inactive(index)
    }

    pub(crate) fn buffer_command(&mut self, action: BufferAction, bang: bool, target: Option<&str>) -> Result<()> {
        if action == BufferAction::Delete {
            if self.active.editor.is_dirty() && !bang {
                self.show_error("E89: unsaved changes; use :bdelete!");
                return Ok(());
            }
            let Some(mut replacement) = self.inactive.pop() else {
                return self.set_message("cannot delete the final buffer".to_owned());
            };
            let deleted = self.active.buffer_id;
            std::mem::swap(&mut self.active, &mut replacement);
            self.views.remove_buffer(deleted, self.active.buffer_id);
            self.views.set_active_buffer(self.active.buffer_id);
            return self.set_message("buffer deleted".to_owned());
        }

        let mut ids: Vec<_> = self.inactive.iter().map(|buffer| buffer.buffer_id).chain(std::iter::once(self.active.buffer_id)).collect();
        ids.sort_by_key(|id| id.get());
        let current = ids.iter().position(|id| *id == self.active.buffer_id).unwrap_or(0);
        let wanted = match action {
            BufferAction::Next => ids[(current + 1) % ids.len()],
            BufferAction::Previous => ids[(current + ids.len() - 1) % ids.len()],
            BufferAction::First => ids[0],
            BufferAction::Last => ids[ids.len() - 1],
            BufferAction::Select => {
                let Some(target) = target else {
                    return self.set_message(format!("buffer {}: {}", self.active.buffer_id.get(), self.active.name()));
                };
                let numeric = target.parse::<u64>().ok();
                self.inactive
                    .iter()
                    .chain(std::iter::once(&self.active))
                    .find(|buffer| numeric == Some(buffer.buffer_id.get()) || buffer.name().contains(target))
                    .map(|buffer| buffer.buffer_id)
                    .ok_or_else(|| anyhow!("no matching buffer: {target}"))?
            }
            BufferAction::Delete => unreachable!(),
        };
        if wanted != self.active.buffer_id {
            let index = self.inactive.iter().position(|buffer| buffer.buffer_id == wanted).ok_or_else(|| anyhow!("buffer disappeared"))?;
            self.switch_to_inactive(index)?;
        }
        Ok(())
    }

    pub(crate) fn tab_command(&mut self, action: TabAction, path: Option<&str>) -> Result<()> {
        match action {
            TabAction::New => {
                if let Some(path) = path {
                    self.open_buffer(Path::new(path))?;
                }
                self.views.new_tab(self.active.buffer_id);
            }
            TabAction::Next => self.views.cycle_tab(1),
            TabAction::Previous => self.views.cycle_tab(-1),
            TabAction::First => {
                if let Some(tab) = self.views.tabs.first() {
                    self.views.active_tab = tab.id;
                }
            }
            TabAction::Last => {
                if let Some(tab) = self.views.tabs.last() {
                    self.views.active_tab = tab.id;
                }
            }
            TabAction::Close => self.views.close_active_tab()?,
        }
        self.activate_view_buffer()
    }

    pub(crate) fn save_all(&mut self) -> Result<()> {
        let mut saved = 0;
        if self.active.editor.is_dirty() {
            save_buffer(&mut self.active)?;
            saved += 1;
        }
        for buffer in &mut self.inactive {
            if buffer.editor.is_dirty() {
                save_buffer(buffer)?;
                saved += 1;
            }
        }
        self.set_message(format!("{saved} buffer(s) written"))
    }

    pub(crate) fn autosave_active_if_named(&mut self) -> Result<()> {
        if self.active.editor.is_dirty() && !self.active.editor.is_read_only() && self.active.document.presentation_path().is_some() {
            if self.format_on_save
                && !self.format_disabled.contains(&self.active.document_id)
                && let Err(error) = self.format_active_sync(false)
            {
                self.show_error(format!("format-on-save: {error}"));
            }
            save_buffer(&mut self.active)?;
        }
        Ok(())
    }

    pub(crate) fn write_range(&mut self, range: &ExRange, path: &Path) -> Result<()> {
        let range = self.resolve_byte_range(Some(range))?;
        let contents = self.active.editor.contents();
        let selected = contents.get(range).ok_or_else(|| anyhow!("resolved write range is not on UTF-8 boundaries"))?;
        let (mut target, opened) = LocalDocument::open_or_new(path).with_context(|| format!("open range destination {}", path.display()))?;
        if opened.read_only {
            bail!("range destination {} is not editable UTF-8", path.display());
        }
        let report = target.save(selected)?;
        self.set_message(format!("{} bytes written to {}", report.bytes_written, path.display()))
    }

    pub(crate) fn grep(&mut self, pattern: &str, paths: &[Box<str>]) -> Result<()> {
        let root = self.workspace_root();
        self.populate_grep_results(pattern, paths, &root)?;
        self.set_message(format!("{} grep result(s)", self.quickfix.len()))
    }

    pub(crate) fn populate_grep_results(&mut self, pattern: &str, paths: &[Box<str>], root: &Path) -> Result<()> {
        if pattern.is_empty() {
            self.quickfix.clear();
            return Ok(());
        }
        let mut command = Command::new("rg");
        command.current_dir(root).arg("--vimgrep").arg("--").arg(pattern);
        if paths.is_empty() {
            command.arg(".");
        } else {
            command.args(paths.iter().map(AsRef::<str>::as_ref));
        }
        let output = command.output().context("run native rg search")?;
        if !output.status.success() && output.status.code() != Some(1) {
            bail!("rg failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        self.quickfix = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(parse_vimgrep_line)
            .map(|mut entry| {
                if entry.path.is_relative() {
                    entry.path = root.join(entry.path);
                }
                entry
            })
            .take(10_000)
            .collect();
        Ok(())
    }

    pub(crate) fn workspace_root(&self) -> PathBuf {
        let start = self
            .active
            .document
            .presentation_path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let root = git_root_for(&start).unwrap_or(start);
        std::fs::canonicalize(&root).unwrap_or(root)
    }

    pub(crate) fn lsp_root(&self) -> PathBuf {
        self.root_workspace.clone()
    }

    pub(crate) fn refresh_diagnostics(&mut self) -> Result<()> {
        let Some(path) = self.active.document.presentation_path().map(Path::to_path_buf) else {
            self.diagnostics.clear();
            return Ok(());
        };
        let Some(invocation) = diagnostic_invocation(&path, &self.workspace_root()) else {
            self.diagnostics.clear();
            return Ok(());
        };
        if !executable_exists(&invocation.program) {
            self.diagnostics.clear();
            return self.set_message(format!("diagnostic tool {} is not installed", invocation.program));
        }
        let output = Command::new(&invocation.program)
            .args(&invocation.arguments)
            .current_dir(&invocation.directory)
            .output()
            .with_context(|| format!("run diagnostics with {}", invocation.program))?;
        let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        self.diagnostics = combined.lines().filter_map(|line| parse_diagnostic_line(line, &invocation.directory)).collect();
        if self.diagnostics.is_empty() && !output.status.success() {
            let detail = combined.lines().find(|line| !line.trim().is_empty()).unwrap_or("diagnostic command failed").trim();
            self.diagnostics.push(QuickfixEntry::diagnostic(path, 1, 1, Severity::Error, detail));
        }
        self.diagnostics.sort_by(|left, right| {
            left.severity
                .cmp(&right.severity)
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.line.cmp(&right.line))
                .then_with(|| left.column.cmp(&right.column))
        });
        Ok(())
    }

    pub(crate) fn show_cursor_diagnostic(&mut self) -> Result<()> {
        self.refresh_diagnostics()?;
        let path = self.active.document.presentation_path();
        let cursor_line = self.active.editor.cursor_line_column().0 + 1;
        let diagnostic = self
            .diagnostics
            .iter()
            .filter(|entry| path.is_some_and(|path| same_path(path, &entry.path)))
            .min_by_key(|entry| entry.line.abs_diff(cursor_line))
            .map_or_else(|| "no diagnostics".to_owned(), |entry| format!("{} {}:{}: {}", entry.severity.label(), entry.line, entry.column, entry.text));
        if diagnostic == "no diagnostics" {
            self.close_editor_popup();
            self.message = diagnostic;
        } else {
            self.popup = Some(TextPopup::new("diagnostic", diagnostic));
            self.popup_deadline = None;
            self.message.clear();
        }
        Ok(())
    }

    pub(crate) fn move_diagnostic(&mut self, direction: isize) -> Result<()> {
        self.refresh_diagnostics()?;
        let Some(path) = self.active.document.presentation_path().map(Path::to_path_buf) else {
            return self.set_message("no diagnostics".to_owned());
        };
        let current = self.active.editor.cursor_line_column().0 + 1;
        let entries = self.diagnostics.iter().filter(|entry| same_path(&entry.path, &path)).collect::<Vec<_>>();
        let selected = if direction < 0 {
            entries.iter().rev().find(|entry| entry.line < current).or_else(|| entries.last())
        } else {
            entries.iter().find(|entry| entry.line > current).or_else(|| entries.first())
        };
        let Some(entry) = selected.copied() else {
            return self.set_message("no diagnostics".to_owned());
        };
        let line_start = self.active.editor.text().byte_of_line(entry.line.saturating_sub(1));
        self.active.editor.set_cursor(line_start.saturating_add(entry.column.saturating_sub(1)));
        self.set_message(format!("{}: {}", entry.severity.label(), entry.text))
    }
}

fn joined_entries(entries: Vec<String>, empty: &str) -> String {
    if entries.is_empty() { empty.to_owned() } else { entries.join("  ") }
}
