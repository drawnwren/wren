use super::*;

impl App {
    pub(crate) fn open(path: Option<&Path>, line: Option<usize>) -> Result<Self> {
        let (document, opened) = open_document(path)?;
        #[cfg(not(test))]
        let wal = document.presentation_path().map(LocalWal::for_document).transpose().context("locate recovery WAL")?;
        #[cfg(test)]
        let wal = None;
        let mut app = Self::from_opened(document, opened, line, wal)?;
        app.schedule_workspace_lsp_start();
        #[cfg(not(test))]
        app.start_agent_protocol();
        Ok(app)
    }

    #[cfg(feature = "benchmarking")]
    pub(crate) fn open_with_benchmark_lsp(path: &Path, server: LanguageServerInvocation, acp_program: &Path) -> Result<Self> {
        let (document, opened) = open_document(Some(path))?;
        let wal = document.presentation_path().map(LocalWal::for_document).transpose().context("locate recovery WAL")?;
        let mut app = Self::from_opened(document, opened, None, wal)?;
        app.workspace_trusted = true;
        app.benchmark_lsp_server = Some(server);
        app.schedule_workspace_lsp_start();
        app.start_agent_protocol_in(acp_program, vec!["--internal-acp-host".into()]);
        Ok(app)
    }

    pub(crate) fn from_opened(document: LocalDocument, opened: OpenedDocument, line: Option<usize>, wal: Option<LocalWal>) -> Result<Self> {
        #[cfg(not(test))]
        wren_scheduling::mark_interactive();
        let buffer_id = BufferId::new(1);
        let document_id = stable_document_id(document.presentation_path());
        let (mut active, opened_message) = BufferState::from_opened(buffer_id, document_id, document, opened, line, wal)?;
        let mut messages = Vec::new();
        push_message(&mut messages, opened_message);
        let (client_state_worker, client_state) = ClientStateWorker::open(ClientId::new(1))?;
        if let Err(error) = apply_client_state(&mut active, &client_state) {
            messages.push(format!("client state: {error}"));
        }
        let jump_history = client_state.jump_list().iter().filter(|entry| entry.path_hint.is_some()).cloned().collect::<Vec<_>>();
        let jump_index = client_state.jump_index().filter(|index| *index < jump_history.len());
        let root_workspace = env::current_dir().map(|path| std::fs::canonicalize(&path).unwrap_or(path)).unwrap_or_else(|_| PathBuf::from("."));
        let mutations = MutationWorker::start(&root_workspace)?;
        mutations.register(document_id, active.editor.frame().text.materialize_for_task().to_string(), !active.editor.is_dirty())?;
        let (theme, theme_message) = load_theme();
        push_message(&mut messages, theme_message);
        let (keymap, keymap_message) = load_keymap();
        push_message(&mut messages, keymap_message);
        let last_search_direction = if client_state.search_backward() { SearchDirection::Backward } else { SearchDirection::Forward };
        let mut app = Self {
            active,
            inactive: Vec::new(),
            views: ClientViewModel::initial(),
            quickfix: Vec::new(),
            jump_history,
            jump_index,
            mutations,
            client_state,
            client_state_worker,
            provider: ProviderWorker::start()?,
            git_worker: GitHunkWorker::start()?,
            pending_git_refreshes: Vec::new(),
            provider_submitted: BTreeMap::new(),
            provider_refresh_due: BTreeMap::new(),
            provider_refresh_ranges: BTreeMap::new(),
            provider_pending_transactions: BTreeMap::new(),
            provider_resync_required: BTreeSet::new(),
            provider_viewport_syntax: BTreeSet::new(),
            decorations: BTreeMap::new(),
            semantic_decorations: BTreeMap::new(),
            prompt: None,
            search_prompt_origin: None,
            last_search_direction,
            search_highlight: false,
            last_substitute: None,
            substitute_confirmation: None,
            save_conflict: None,
            message: messages.join("; "),
            message_deadline: None,
            debug_messages: Vec::new(),
            status_overlays: RefCell::new(Vec::with_capacity(16)),
            search_decoration_cache: RefCell::new(Vec::with_capacity(16)),
            tasks: TaskRunner::new(1, wren_scheduling::RuntimeLimits::default().task_slots.saturating_sub(1))?,
            active_task: None,
            next_task_id: 1,
            terminal: None,
            input_focus: InputFocus::Editor,
            mouse_selection: None,
            picker_candidates: Vec::new(),
            picker_items: Vec::new(),
            picker_index: 0,
            picker_directory: None,
            picker_preview_title: String::new(),
            picker_preview: String::new(),
            picker_preview_scroll: 0,
            picker_preview_highlight_line: None,
            picker_preview_decorations: Vec::new(),
            grep_generation: 0,
            grep_due: None,
            grep_pending: None,
            grep_task: None,
            popup: None,
            popup_deadline: None,
            ace_jump: None,
            completion: None,
            completion_index: 0,
            completion_selected: false,
            completion_documentation_scroll: 0,
            snippet_stops: Vec::new(),
            snippet_stop_index: 0,
            lsp_completion: None,
            lsp_worker: LspWorker::start()?,
            lsps: Vec::new(),
            lsp_job: None,
            #[cfg(feature = "benchmarking")]
            benchmark_lsp_server: None,
            lsp_semantic_dirty: false,
            pending_lsp_request: None,
            leader_keys: None,
            leader_deadline: None,
            keymap,
            normal_prefix: None,
            last_picker_query: String::new(),
            last_picker_source: None,
            recent_files: load_recent_files(),
            diagnostics: Vec::new(),
            format_on_save: true,
            format_disabled: BTreeSet::new(),
            breakpoints: BTreeMap::new(),
            root_workspace: root_workspace.clone(),
            workspace_trusted: false,
            workspace_folders: vec![root_workspace],
            debug_ui_visible: false,
            agent_hub: AgentHub::default(),
            agent_sidebar_visible: false,
            last_staged_patch: None,
            theme,
            viewport_rows: 24,
            viewport_columns: 80,
            realtime_decorations_prepared: Cell::new(false),
            startup_screen: RefCell::new(StartupScreen::default()),
            started_at: Instant::now(),
            foreground_frame_pending: false,
            quit: false,
        };
        app.capture_debug_output();
        app.record_active_file();
        app.prime_active_syntax();
        app.prepare_realtime_paths()?;
        app.active.editor.prepare_realtime_navigation();
        Ok(app)
    }

    pub(crate) fn shows_startup_screen(&self) -> bool {
        !self.input_focus.is_terminal()
            && !self.prompt.as_ref().is_some_and(|prompt| prompt.kind.is_picker())
            && self.active.document.presentation_path().is_none()
            && self.active.display_name.is_none()
            && self.active.editor.text().len_bytes() == 0
            && !self.active.editor.is_dirty()
            && self.inactive.is_empty()
            && self.views.window_count() == 1
            && self.views.tabs.len() == 1
    }

    /// Fault the first local input and edit paths with an independent store.
    /// The scratch editor is intentionally not a clone: `TextStore` clones may
    /// share mutable authority, while startup preparation must never touch the
    /// live document.
    pub(crate) fn prepare_realtime_paths(&mut self) -> Result<()> {
        let source = "pub fn warm() { let value = 1; value }\n";
        let store = DefaultText::from_reader(Cursor::new(source.as_bytes())).context("create realtime preparation text store")?;
        let mut editor = Editor::new(store);
        editor.set_search("value", SearchDirection::Forward)?;
        std::hint::black_box(editor.search_match_ranges(0..source.len(), 16));
        let _ = editor.handle_key(KeyEvent::character('i'))?;
        if editor.handle_key(KeyEvent::character('x'))?.is_empty() {
            bail!("realtime preparation edit produced no transaction");
        }
        let _ = editor.handle_key(KeyEvent::plain(KeyCode::Backspace))?;
        let _ = editor.handle_key(KeyEvent::plain(KeyCode::Escape))?;
        std::hint::black_box(editor.frame());

        // Large path-backed buffers use a different production edit backend
        // from ordinary buffers. Exercise that copy-on-write backend against
        // a detached store so its first allocation and mapping work cannot
        // land on the user's first inserted character.
        if self.active.editor.text().is_mapped_piece_text() {
            let mut mapped_editor = Editor::new(self.active.editor.text().clone());
            mapped_editor.set_cursor(mapped_editor.document_end_byte());
            let _ = mapped_editor.handle_key(KeyEvent::character('i'))?;
            if mapped_editor.handle_key(KeyEvent::character('x'))?.is_empty() {
                bail!("mapped realtime preparation edit produced no transaction");
            }
            let _ = mapped_editor.handle_key(KeyEvent::plain(KeyCode::Backspace))?;
            let _ = mapped_editor.handle_key(KeyEvent::plain(KeyCode::Escape))?;
            std::hint::black_box(mapped_editor.frame());
        }

        // A boundary motion warms App dispatch without changing selections,
        // history, or durable state. Preserve the user-visible message.
        let cursor = self.active.editor.primary_cursor();
        let message = std::mem::take(&mut self.message);
        let foreground_frame_pending = self.foreground_frame_pending;
        self.active.editor.set_cursor(0);
        self.handle_input(TerminalInput::Key(TerminalKey::character('h')))?;
        self.active.editor.set_cursor(cursor);
        self.foreground_frame_pending = foreground_frame_pending;
        self.set_message(message)
    }
}

pub(crate) fn open_document(path: Option<&Path>) -> Result<(LocalDocument, OpenedDocument)> {
    path.map_or_else(|| Ok(LocalDocument::unnamed()), |path| LocalDocument::open_or_new(path).with_context(|| format!("open {}", path.display())))
}

fn push_message(messages: &mut Vec<String>, message: String) {
    if !message.is_empty() {
        messages.push(message);
    }
}
