use super::*;

impl App {
    /// Attach ACP as soon as the first buffer opens. `AcpClient::start` only
    /// creates a bounded worker; process startup and initialize happen there.
    pub(super) fn start_agent_protocol(&mut self) {
        if self.agent_hub.client.is_some() {
            return;
        }
        let program = env::var_os("WREN_AGENT_ACP").map_or_else(|| PathBuf::from("omp"), PathBuf::from);
        self.start_agent_protocol_in(program, vec!["acp".into()]);
    }

    pub(super) fn start_agent_protocol_in(&mut self, program: impl Into<PathBuf>, arguments: Vec<Box<str>>) {
        self.agent_hub.session_list_ready = false;
        match AcpClient::start(program, arguments, self.root_workspace.clone()) {
            Ok(client) => self.agent_hub.client = Some(client),
            Err(error) => self.record_debug_output(Severity::Error, &format!("ACP startup: {error}")),
        }
    }

    pub(super) fn toggle_agent_sidebar(&mut self) -> Result<()> {
        if self.agent_sidebar_visible {
            self.agent_sidebar_visible = false;
            self.input_focus = InputFocus::Editor;
            return self.set_message("agent hub hidden; all agents remain attached".to_owned());
        }
        self.open_agent_sidebar()
    }

    pub(super) fn open_agent_sidebar(&mut self) -> Result<()> {
        self.start_agent_protocol();
        self.close_editor_popup();
        self.prompt = None;
        self.agent_sidebar_visible = true;
        self.agent_terminal_mode = false;
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        if self.agent_hub.sessions.is_empty() && !self.agent_hub.creating {
            if self.agent_hub.initialized.is_some() {
                self.new_agent_session()?;
            } else {
                self.agent_hub.create_when_ready = true;
            }
        }
        self.resize_agent_terminal();
        self.set_message("agents · Enter send · Shift-Enter newline · Tab switch · Ctrl-N new · Ctrl-R resume · Ctrl-B/E replay".to_owned())
    }

    #[cfg(test)]
    pub(super) fn open_agent_sidebar_in(&mut self, program: &str, arguments: &[&str]) -> Result<()> {
        self.close_editor_popup();
        let (rows, columns) = self.agent_terminal_dimensions();
        self.agent_terminal = Some(PtySession::spawn_in(program, arguments, rows, columns, &self.root_workspace)?);
        self.agent_sidebar_visible = true;
        self.agent_terminal_mode = true;
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        Ok(())
    }

    pub(super) fn start_ai_task(&mut self, prompt: &str) -> Result<()> {
        self.open_agent_sidebar()?;
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Ok(());
        }
        self.agent_hub.composer = prompt.to_owned();
        self.submit_agent_prompt()
    }

    fn new_agent_session(&mut self) -> Result<()> {
        if self.agent_hub.creating {
            return self.set_message("agent creation is already in progress".to_owned());
        }
        let client = self.agent_hub.client.as_ref().ok_or_else(|| anyhow!("ACP agent is not attached"))?;
        client.new_session(self.root_workspace.clone())?;
        self.agent_hub.creating = true;
        self.agent_hub.create_when_ready = false;
        self.set_message("starting a new OMP agent…".to_owned())
    }

    fn resume_recent_agent(&mut self) -> Result<()> {
        let session = self
            .agent_hub
            .stored_sessions
            .iter()
            .find(|stored| {
                !self.agent_hub.sessions.iter().any(|live| live.id == stored.session_id)
                    && !self.agent_hub.loading_sessions.contains(stored.session_id.as_ref())
            })
            .cloned();
        let Some(session) = session else {
            return self.set_message("no additional OMP history to resume".to_owned());
        };
        let client = self.agent_hub.client.as_ref().ok_or_else(|| anyhow!("ACP agent is not attached"))?;
        client.load_session(session.session_id.clone(), session.cwd.clone().unwrap_or_else(|| self.root_workspace.clone()))?;
        // `session/load` replays history through `session/update` before its
        // response is returned. Install the session first so those updates
        // cannot race ahead of the native tab and disappear.
        let name = format!("A{}", self.agent_hub.next_name.max(1));
        self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
        let mut live = AgentSessionState::new(session.session_id.clone(), name, serde_json::Value::Null);
        live.title = session.title.as_deref().unwrap_or("OMP session").to_owned();
        live.state = AgentRunState::Starting;
        self.agent_hub.sessions.push(live);
        self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
        self.agent_hub.loading_sessions.insert(session.session_id.clone());
        self.set_message(format!("loading {}…", session.title.as_deref().unwrap_or("OMP session")))
    }

    fn submit_agent_prompt(&mut self) -> Result<()> {
        let prompt = self.agent_hub.composer.trim().to_owned();
        if prompt.is_empty() {
            return Ok(());
        }
        let index = self.agent_hub.active.ok_or_else(|| anyhow!("no active agent; press Ctrl-N to create one"))?;
        let session_id = self.agent_hub.sessions[index].id.clone();
        let client = self.agent_hub.client.as_ref().ok_or_else(|| anyhow!("ACP agent is not attached"))?;
        client.prompt(session_id, prompt.clone())?;
        let session = &mut self.agent_hub.sessions[index];
        session.replay.begin(&prompt, None);
        session.append(AgentSidebarLineKind::User, &prompt);
        session.state = AgentRunState::Working;
        session.unread = false;
        let name = session.name.clone();
        self.agent_hub.composer.clear();
        self.agent_hub.scroll_rows = 0;
        self.agent_hub.follow = true;
        self.set_message(format!("{name} is working"))
    }

    fn switch_agent(&mut self, offset: isize) {
        let count = self.agent_hub.sessions.len();
        if count < 2 {
            self.message = if count == 0 { "no agents; press Ctrl-N to create one" } else { "only one agent is attached" }.to_owned();
            return;
        }
        let current = self.agent_hub.active.unwrap_or(0);
        let next = if offset.is_negative() { (current + count - (offset.unsigned_abs() % count)) % count } else { (current + offset.unsigned_abs()) % count };
        self.agent_hub.active = Some(next);
        self.agent_hub.scroll_rows = 0;
        self.message = format!("{} · {}", self.agent_hub.sessions[next].name, agent_state_label(self.agent_hub.sessions[next].state));
    }

    fn acknowledge_agent(&mut self) {
        let Some(index) = self.agent_hub.active else {
            return;
        };
        let session = &mut self.agent_hub.sessions[index];
        session.unread = false;
        if session.state == AgentRunState::Done {
            session.state = AgentRunState::Idle;
        }
        self.message = format!("{} acknowledged", session.name);
    }

    fn cancel_active_agent(&mut self) -> Result<()> {
        let Some(index) = self.agent_hub.active else {
            return Ok(());
        };
        let session_id = self.agent_hub.sessions[index].id.clone();
        let mut cancelled_permissions = Vec::new();
        self.agent_hub.pending_permissions.retain(|permission| {
            if permission.session_id == session_id {
                cancelled_permissions.push(permission.request_id.clone());
                false
            } else {
                true
            }
        });
        if let Some(client) = &self.agent_hub.client {
            for request_id in cancelled_permissions {
                client.respond(request_id, serde_json::json!({ "outcome": { "outcome": "cancelled" } }))?;
            }
        }
        if let Some(client) = &self.agent_hub.client {
            client.cancel(session_id)?;
        }
        self.agent_hub.sessions[index].state = AgentRunState::Idle;
        self.set_message(format!("cancelled {}", self.agent_hub.sessions[index].name))
    }

    fn answer_agent_permission(&mut self, choice: usize) -> Result<bool> {
        let Some(active_id) = self.agent_hub.active.and_then(|index| self.agent_hub.sessions.get(index)).map(|session| session.id.as_ref()) else {
            return Ok(false);
        };
        let Some(permission_index) = self.agent_hub.pending_permissions.iter().position(|permission| permission.session_id.as_ref() == active_id) else {
            return Ok(false);
        };
        let permission = &self.agent_hub.pending_permissions[permission_index];
        let Some(option) = permission.options.get(choice) else {
            return Ok(false);
        };
        let request_id = permission.request_id.clone();
        let session_id = permission.session_id.clone();
        let option_id = option.id.clone();
        let option_name = option.name.clone();
        let Some(client) = &self.agent_hub.client else {
            return Ok(false);
        };
        client.respond(request_id, serde_json::json!({ "outcome": { "outcome": "selected", "optionId": option_id } }))?;
        self.agent_hub.pending_permissions.remove(permission_index);
        if let Some(session) = self.agent_hub.sessions.iter_mut().find(|session| session.id == session_id) {
            session.state = AgentRunState::Working;
            session.append(AgentSidebarLineKind::System, &format!("permission: {option_name}"));
        }
        self.message = format!("permission: {option_name}");
        Ok(true)
    }

    pub(super) fn poll_agent_terminal(&mut self) -> Result<bool> {
        let mut changed = false;
        let mut events = Vec::with_capacity(64);
        if let Some(client) = &self.agent_hub.client {
            for _ in 0..256 {
                match client.try_recv() {
                    Ok(event) => events.push(event),
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        for event in events {
            changed = true;
            self.handle_agent_event(event)?;
        }
        let (terminal_changed, exit) = crate::app_terminal::poll_pty(&mut self.agent_terminal)?;
        changed |= terminal_changed;
        if let Some(code) = exit {
            self.agent_terminal_mode = false;
            self.message = format!("OMP terminal exited with status {code}; ACP agents remain attached");
        }
        Ok(changed)
    }

    fn handle_agent_event(&mut self, event: AcpEvent) -> Result<()> {
        match event {
            AcpEvent::Starting => {}
            AcpEvent::Initialized(initialized) => self.handle_agent_initialized(initialized)?,
            AcpEvent::SessionsListed { sessions, next_cursor } => {
                self.agent_hub.stored_sessions.extend(sessions);
                self.agent_hub.session_list_ready = next_cursor.is_none();
                if let Some(cursor) = next_cursor
                    && let Some(client) = &self.agent_hub.client
                {
                    client.list_sessions(Some(self.root_workspace.clone()), Some(cursor))?;
                }
            }
            AcpEvent::SessionCreated { session_id, config_options } => {
                self.agent_hub.creating = false;
                let name = format!("A{}", self.agent_hub.next_name.max(1));
                self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
                self.agent_hub.sessions.push(AgentSessionState::new(session_id, name.clone(), config_options));
                self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
                self.message = format!("{name} ready");
            }
            AcpEvent::SessionLoaded { session_id, config_options } | AcpEvent::SessionResumed { session_id, config_options } => {
                self.agent_hub.loading_sessions.remove(session_id.as_ref());
                if let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id == session_id) {
                    self.agent_hub.sessions[index].config_options = config_options;
                    self.agent_hub.sessions[index].state = AgentRunState::Idle;
                    self.agent_hub.active = Some(index);
                } else {
                    let name = format!("A{}", self.agent_hub.next_name.max(1));
                    self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
                    self.agent_hub.sessions.push(AgentSessionState::new(session_id, name, config_options));
                    self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
                }
            }
            AcpEvent::SessionClosed { session_id } => {
                if let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id == session_id) {
                    self.agent_hub.sessions[index].state = AgentRunState::Exited;
                }
            }
            AcpEvent::PromptFinished { session_id, stop_reason } => {
                if let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id == session_id) {
                    let session = &mut self.agent_hub.sessions[index];
                    let cancelled = stop_reason.as_deref().is_some_and(|reason| matches!(reason, "cancelled" | "canceled"));
                    session.state = if cancelled { AgentRunState::Idle } else { AgentRunState::Done };
                    // A completion marker is semantic state, not focus state.
                    // It remains until Ctrl-A acknowledges it or a new prompt
                    // starts, matching Herdr's unseen-finished behavior.
                    session.unread = !cancelled;
                    if let Some(reason) = stop_reason.filter(|reason| reason.as_ref() != "end_turn") {
                        session.append(AgentSidebarLineKind::System, &format!("stopped: {reason}"));
                    }
                }
            }
            AcpEvent::SessionUpdate { session_id, update } => self.handle_agent_session_update(&session_id, update)?,
            AcpEvent::ClientRequest(request) => self.handle_agent_client_request(request)?,
            AcpEvent::ProtocolError(error) => self.handle_agent_protocol_error(&error),
            AcpEvent::Exited(code) => self.handle_agent_exit(code),
        }
        Ok(())
    }

    fn handle_agent_initialized(&mut self, initialized: AcpInitialize) -> Result<()> {
        if initialized.protocol_version != 1 {
            if self.agent_sidebar_visible {
                self.message = format!("unsupported ACP protocol version {}", initialized.protocol_version);
            }
            self.agent_hub.client = None;
            return Ok(());
        }
        if self.agent_sidebar_visible {
            self.message = format!("ACP attached to {} {}", initialized.agent_title, initialized.agent_version);
        }
        self.agent_hub.initialized = Some(initialized);
        self.agent_hub.stored_sessions.clear();
        self.agent_hub.session_list_ready = false;
        if let Some(client) = &self.agent_hub.client {
            client.list_sessions(Some(self.root_workspace.clone()), None)?;
        }
        if self.agent_hub.create_when_ready {
            self.new_agent_session()?;
        }
        Ok(())
    }

    fn handle_agent_protocol_error(&mut self, error: &str) {
        self.agent_hub.creating = false;
        for session in &mut self.agent_hub.sessions {
            if self.agent_hub.loading_sessions.contains(session.id.as_ref()) {
                session.state = AgentRunState::Exited;
            }
        }
        self.agent_hub.loading_sessions.clear();
        self.record_debug_output(Severity::Error, &format!("ACP: {error}"));
        if self.agent_sidebar_visible {
            self.message = format!("ACP: {error}");
        }
    }

    fn handle_agent_exit(&mut self, code: Option<i32>) {
        for session in &mut self.agent_hub.sessions {
            session.state = AgentRunState::Exited;
        }
        self.agent_hub.client = None;
        self.agent_hub.initialized = None;
        self.agent_hub.session_list_ready = false;
        self.agent_hub.creating = false;
        self.agent_hub.loading_sessions.clear();
        if self.agent_sidebar_visible {
            self.message = code.map_or_else(|| "ACP agent exited".to_owned(), |code| format!("ACP agent exited with status {code}"));
        }
    }

    fn handle_agent_session_update(&mut self, session_id: &str, update: AcpSessionUpdate) -> Result<()> {
        let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id.as_ref() == session_id) else {
            return Ok(());
        };
        let active = self.agent_hub.active == Some(index);
        let mut follow_location = None;
        let root_workspace = &self.root_workspace;
        {
            let session = &mut self.agent_hub.sessions[index];
            match update {
                AcpSessionUpdate::UserMessage { message_id, text } => {
                    session.replay.observe_user_message(message_id, &text);
                    session.append(AgentSidebarLineKind::User, &text);
                }
                AcpSessionUpdate::AgentMessage { message_id, text } => {
                    session.state = AgentRunState::Working;
                    session.replay.append_message(AgentReplayStepKind::Response, message_id, "Agent response", &text);
                    session.append(AgentSidebarLineKind::Agent, &text);
                }
                AcpSessionUpdate::Thought { message_id, text } => {
                    session.replay.append_message(AgentReplayStepKind::Reasoning, message_id, "Reasoning", &text);
                    session.append(AgentSidebarLineKind::Thought, &text);
                }
                AcpSessionUpdate::ToolCall { id, title, kind, status, evidence, locations } => {
                    session.state = tool_state(status.as_deref());
                    session.append(AgentSidebarLineKind::Tool, &title);
                    follow_location = locations.last().cloned();
                    let detail = agent_tool_evidence_text(root_workspace, &evidence);
                    session.replay.upsert_tool(id, Some(&title), kind.as_deref(), status, &detail, follow_location.clone());
                }
                AcpSessionUpdate::ToolCallUpdate { id, title, kind, status, evidence, locations } => {
                    session.state = tool_state(status.as_deref());
                    if let Some(title) = title.as_deref() {
                        session.append(AgentSidebarLineKind::Tool, title);
                    }
                    follow_location = locations.last().cloned();
                    let detail = agent_tool_evidence_text(root_workspace, &evidence);
                    session.replay.upsert_tool(id, title.as_deref(), kind.as_deref(), status, &detail, follow_location.clone());
                }
                AcpSessionUpdate::SessionInfo { title } => {
                    if let Some(title) = title {
                        session.title = title.to_string();
                    }
                }
                AcpSessionUpdate::CurrentMode { mode_id } => session.append(AgentSidebarLineKind::System, &format!("mode: {mode_id}")),
                AcpSessionUpdate::ConfigOptions(options) => session.config_options = options,
                AcpSessionUpdate::Plan(_) | AcpSessionUpdate::AvailableCommands(_) | AcpSessionUpdate::Usage(_) | AcpSessionUpdate::Other(_) => {}
            }
            if let Some(location) = follow_location.clone() {
                session.pending_location = Some(location);
            }
            if !active {
                session.unread = true;
            }
        }
        if active
            && self.agent_hub.follow
            && self.agent_sidebar_visible
            && self.input_focus.is_agent()
            && let Some(location) = follow_location
        {
            self.follow_agent_location(&location)?;
        }
        Ok(())
    }

    fn handle_agent_client_request(&mut self, request: AcpClientRequest) -> Result<()> {
        match request.method.as_ref() {
            "fs/read_text_file" => {
                let path = request.params.get("path").and_then(serde_json::Value::as_str).ok_or_else(|| anyhow!("ACP read omitted path"))?;
                let line = request.params.get("line").and_then(serde_json::Value::as_u64).and_then(|value| usize::try_from(value).ok());
                let limit = request.params.get("limit").and_then(serde_json::Value::as_u64).and_then(|value| usize::try_from(value).ok());
                match self.agent_file_contents(Path::new(path), line, limit) {
                    Ok(content) => {
                        if let Some(client) = &self.agent_hub.client {
                            client.respond(request.id, serde_json::json!({ "content": content }))?;
                        }
                    }
                    Err(error) => {
                        if let Some(client) = &self.agent_hub.client {
                            client.respond_error(request.id, -32_003, error.to_string())?;
                        }
                    }
                }
            }
            "session/request_permission" => {
                let session_id = request.params.get("sessionId").and_then(serde_json::Value::as_str).unwrap_or_default();
                let title = request.params.get("toolCall").and_then(|tool| tool.get("title")).and_then(serde_json::Value::as_str).unwrap_or("Agent tool");
                let options = request
                    .params
                    .get("options")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        Some(AgentPermissionOption {
                            id: option.get("optionId")?.as_str()?.into(),
                            name: option.get("name").and_then(serde_json::Value::as_str).unwrap_or("Choose").into(),
                        })
                    })
                    .collect::<Vec<_>>();
                if options.is_empty() {
                    if let Some(client) = &self.agent_hub.client {
                        client.respond(request.id, serde_json::json!({ "outcome": { "outcome": "cancelled" } }))?;
                    }
                    return Ok(());
                }
                self.agent_hub.pending_permissions.push(AgentPermission {
                    request_id: request.id,
                    session_id: session_id.into(),
                    title: title.into(),
                    options,
                });
                if let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id.as_ref() == session_id) {
                    self.agent_hub.sessions[index].state = AgentRunState::Blocked;
                    if self.agent_hub.active != Some(index) {
                        self.agent_hub.sessions[index].unread = true;
                    }
                }
                self.message = format!("{title}: choose permission 1-9 in the agent pane");
            }
            _ => {
                if let Some(client) = &self.agent_hub.client {
                    client.respond_error(request.id, -32_601, format!("Wren does not support {}", request.method))?;
                }
            }
        }
        Ok(())
    }

    fn agent_file_contents(&self, path: &Path, line: Option<usize>, limit: Option<usize>) -> Result<String> {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let open_text = std::iter::once(&self.active)
            .chain(self.inactive.iter())
            .find(|buffer| buffer.document.presentation_path().is_some_and(|candidate| same_path(candidate, &resolved)))
            .map(|buffer| buffer.editor.contents());
        let text = open_text.map_or_else(|| std::fs::read_to_string(&resolved), Ok)?;
        let start = line.unwrap_or(1).max(1).saturating_sub(1);
        let content = text.split_inclusive('\n').skip(start).take(limit.unwrap_or(usize::MAX)).collect();
        Ok(content)
    }

    fn follow_agent_location(&mut self, location: &AcpLocation) -> Result<()> {
        let path = if location.path.is_absolute() { location.path.clone() } else { self.root_workspace.join(&location.path) };
        let origin = self.current_jump_location();
        self.open_buffer(&path)?;
        if let Some(line) = location.line {
            let line = usize::try_from(line).unwrap_or(1).max(1);
            self.active.editor.set_cursor(self.active.editor.text().byte_of_line(line - 1));
        }
        if let (Some(origin), Some(target)) = (origin, self.current_jump_location()) {
            self.record_navigation(origin, target);
        }
        self.message = format!("following {}", self.relative_agent_path(&path).display());
        Ok(())
    }

    fn relative_agent_path<'a>(&'a self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.root_workspace).unwrap_or(path)
    }

    fn jump_to_agent_location(&mut self) -> Result<()> {
        let location = self.agent_hub.active.and_then(|index| self.agent_hub.sessions[index].pending_location.clone());
        if let Some(location) = location {
            self.follow_agent_location(&location)
        } else {
            self.set_message("this agent has not published a source location".to_owned())
        }
    }

    fn move_agent_replay(&mut self, backwards: bool) -> Result<()> {
        let Some(index) = self.agent_hub.active else {
            return self.set_message("no active agent to replay".to_owned());
        };
        let (moved, location, label) = {
            let session = &mut self.agent_hub.sessions[index];
            let moved = if backwards { session.replay.back() } else { session.replay.forward() };
            let location = session.replay.current().and_then(|(_, step)| step.location.clone());
            let label = session.replay.current().map_or_else(
                || format!("{} live", session.name),
                |(cursor, _)| format!("{} replay {}/{}", session.name, cursor.saturating_add(1), session.replay.steps.len()),
            );
            (moved, location, label)
        };
        if !moved {
            return self.set_message(if backwards { "no ACP steps for this agent".to_owned() } else { label });
        }
        self.agent_hub.scroll_rows = 0;
        if let Some(location) = location {
            self.follow_agent_location(&location)?;
        }
        self.set_message(label)
    }

    fn open_agent_terminal(&mut self) -> Result<()> {
        let program = env::var("WREN_AGENT_TUI").unwrap_or_else(|_| "omp".to_owned());
        let arguments = self
            .agent_hub
            .initialized
            .as_ref()
            .and_then(|initialized| initialized.auth_methods.iter().find(|method| !method.terminal_arguments.is_empty()))
            .map_or_else(Vec::new, |method| method.terminal_arguments.iter().map(|argument| argument.to_string()).collect::<Vec<_>>());
        if self.agent_terminal.as_ref().is_none_or(|terminal| terminal.exit_code().is_some()) {
            let (rows, columns) = self.agent_terminal_dimensions();
            let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
            self.agent_terminal = Some(PtySession::spawn_in(&program, &arguments, rows, columns, &self.root_workspace)?);
        }
        self.agent_terminal_mode = true;
        self.resize_agent_terminal();
        self.set_message("OMP terminal · Ctrl-W a returns to native agents · Ctrl-\\ Ctrl-N returns to editor".to_owned())
    }

    pub(super) fn apply_agent_sidebar(&self, layout: &mut ViewportLayout, grid: DesiredGrid) -> DesiredGrid {
        if !self.agent_sidebar_visible {
            return grid;
        }
        if self.agent_terminal_mode {
            let Some(terminal) = &self.agent_terminal else {
                return grid;
            };
            let Some(column) = layout.terminal_sidebar_column() else {
                return grid;
            };
            let columns = self.viewport_columns.saturating_sub(column.saturating_add(1));
            let rows = self.terminal_surface_rows(terminal, self.viewport_rows, columns);
            let (cursor_row, cursor_column) = terminal.surface().cursor_position();
            return layout.apply_terminal_sidebar(
                grid,
                TerminalSidebar { rows: &rows, cursor: (usize::from(cursor_column), usize::from(cursor_row)), focused: self.input_focus.is_agent() },
            );
        }
        let tabs = self
            .agent_hub
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| AgentSidebarTab {
                name: &session.name,
                status: session.state.sidebar(),
                active: self.agent_hub.active == Some(index),
                unread: session.unread,
            })
            .collect::<Vec<_>>();
        let active_session = self.agent_hub.active.and_then(|index| self.agent_hub.sessions.get(index));
        let replay_current = active_session.and_then(|session| session.replay.current().map(|(cursor, step)| (session, cursor, step)));
        let replay_position = replay_current.map(|(session, cursor, _)| (cursor.saturating_add(1), session.replay.steps.len()));
        let replay_label = replay_current.map(|(session, cursor, step)| {
            let kind = match step.kind {
                AgentReplayStepKind::Reasoning => "reasoning",
                AgentReplayStepKind::Response => "response",
                AgentReplayStepKind::Change => "change",
                AgentReplayStepKind::Tool => "tool",
            };
            let status = step.status.as_deref().map_or_else(String::new, |status| format!(" · {status}"));
            format!("replay {} of {} · {kind}{status}", cursor.saturating_add(1), session.replay.steps.len())
        });
        let replay_source = replay_current.and_then(|(_, _, step)| {
            step.location.as_ref().map(|location| {
                let path = location.path.strip_prefix(&self.root_workspace).unwrap_or(&location.path);
                let suffix = location.line.map_or_else(String::new, |line| format!(":{line}"));
                format!("source {}{suffix}", path.display())
            })
        });
        let visible_history = self.viewport_rows.saturating_add(self.agent_hub.scroll_rows).saturating_add(1);
        let mut lines = if let Some((session, _, step)) = replay_current {
            let mut replay = Vec::with_capacity(7);
            if !session.replay.prompt.is_empty() {
                replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::User, text: session.replay.prompt.as_str() });
            }
            if let Some(label) = replay_label.as_deref() {
                replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::System, text: label });
            }
            if !matches!(step.kind, AgentReplayStepKind::Reasoning)
                && let Some(reason) = session.replay.current_reason()
                && !reason.is_empty()
            {
                replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::System, text: "why" });
                replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::Thought, text: reason });
            }
            match step.kind {
                AgentReplayStepKind::Reasoning => replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::Thought, text: &step.detail }),
                AgentReplayStepKind::Response => replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::Agent, text: &step.detail }),
                AgentReplayStepKind::Change | AgentReplayStepKind::Tool => {
                    replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::Tool, text: &step.title });
                    if !step.detail.is_empty() {
                        replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::Tool, text: &step.detail });
                    }
                }
            }
            if let Some(source) = replay_source.as_deref() {
                replay.push(AgentSidebarLine { kind: AgentSidebarLineKind::System, text: source });
            }
            replay
        } else {
            active_session
                .into_iter()
                .flat_map(|session| session.transcript[session.transcript.len().saturating_sub(visible_history)..].iter())
                .map(|line| AgentSidebarLine { kind: line.kind, text: line.text.as_str() })
                .collect::<Vec<_>>()
        };
        let permission_line = self.agent_hub.pending_permissions.iter().find_map(|permission| {
            let active_id = self.agent_hub.active.and_then(|index| self.agent_hub.sessions.get(index)).map(|session| session.id.as_ref());
            (active_id == Some(permission.session_id.as_ref())).then(|| {
                let choices =
                    permission.options.iter().enumerate().map(|(index, option)| format!("{} {}", index + 1, option.name)).collect::<Vec<_>>().join(" · ");
                format!("{} · {choices}", permission.title)
            })
        });
        if let Some(permission) = permission_line.as_deref() {
            lines.push(AgentSidebarLine { kind: AgentSidebarLineKind::System, text: permission });
        }
        let title = active_session.map_or("", |session| session.title.as_str());
        layout.apply_agent_sidebar(
            grid,
            AgentSidebar {
                tabs: &tabs,
                title,
                lines: &lines,
                composer: &self.agent_hub.composer,
                scroll_rows: self.agent_hub.scroll_rows,
                follow: self.agent_hub.follow,
                replay_position,
                focused: self.input_focus.is_agent(),
            },
        )
    }

    pub(super) fn handle_agent_input(&mut self, input: TerminalInput) -> Result<()> {
        if self.agent_terminal_mode {
            return self.handle_agent_terminal_input(input);
        }
        match input {
            TerminalInput::Resized(dimensions) => self.resize_terminal_to(dimensions),
            TerminalInput::Paste(text) => self.agent_hub.composer.push_str(&text),
            TerminalInput::Key(key) => self.handle_native_agent_key(key)?,
            TerminalInput::Mouse { action: MouseAction::Scroll(lines), .. } => self.scroll_agent_output(lines),
            TerminalInput::Mouse { action: MouseAction::Click, column, row } => self.select_agent_tab_at(column, row),
            TerminalInput::Mouse { .. } | TerminalInput::Ignored => {}
        }
        Ok(())
    }

    fn handle_native_agent_key(&mut self, key: TerminalKey) -> Result<()> {
        let InputFocus::Agent(prefix) = self.input_focus else { return Ok(()) };
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        if self.handle_native_agent_prefix(prefix, key)? {
            return Ok(());
        }
        if key.alt() {
            match key.code {
                TerminalKeyCode::Left | TerminalKeyCode::Char('h' | 'H') => {
                    self.move_agent_replay(true)?;
                    return Ok(());
                }
                TerminalKeyCode::Right | TerminalKeyCode::Char('l' | 'L') => {
                    self.move_agent_replay(false)?;
                    return Ok(());
                }
                _ => {}
            }
        }
        if key.control()
            && let TerminalKeyCode::Char(character) = key.code
            && self.handle_native_agent_control(character)?
        {
            return Ok(());
        }
        match key.code {
            TerminalKeyCode::Enter if key.shift() => self.agent_hub.composer.push('\n'),
            TerminalKeyCode::Enter => self.submit_agent_prompt()?,
            TerminalKeyCode::Backspace => {
                self.agent_hub.composer.pop();
            }
            TerminalKeyCode::Tab if key.shift() => self.switch_agent(-1),
            TerminalKeyCode::Tab => self.switch_agent(1),
            TerminalKeyCode::PageUp => {
                self.agent_hub.follow = false;
                self.agent_hub.scroll_rows = if self.active_agent_replay_selected() {
                    self.agent_hub.scroll_rows.saturating_sub(10)
                } else {
                    self.agent_hub.scroll_rows.saturating_add(10)
                };
            }
            TerminalKeyCode::PageDown => {
                self.agent_hub.scroll_rows = if self.active_agent_replay_selected() {
                    self.agent_hub.scroll_rows.saturating_add(10)
                } else {
                    self.agent_hub.scroll_rows.saturating_sub(10)
                };
            }
            TerminalKeyCode::End => {
                self.agent_hub.scroll_rows = 0;
                self.agent_hub.follow = true;
            }
            TerminalKeyCode::Escape => self.input_focus = InputFocus::Editor,
            TerminalKeyCode::Char(digit @ '1'..='9') if !self.agent_hub.pending_permissions.is_empty() => {
                let choice = digit.to_digit(10).and_then(|digit| usize::try_from(digit).ok()).unwrap_or(1).saturating_sub(1);
                if !self.answer_agent_permission(choice)? {
                    self.agent_hub.composer.push(digit);
                }
            }
            TerminalKeyCode::Char(character) if !key.control() && !key.super_key() => self.agent_hub.composer.push(character),
            _ => {}
        }
        Ok(())
    }

    fn handle_native_agent_prefix(&mut self, prefix: AgentInputPrefix, key: TerminalKey) -> Result<bool> {
        match prefix {
            AgentInputPrefix::Window => {
                self.handle_agent_window_key(key)?;
                Ok(true)
            }
            AgentInputPrefix::TerminalEscape if key.control() && matches!(key.code, TerminalKeyCode::Char('n' | 'N')) => {
                self.input_focus = InputFocus::Editor;
                self.set_message("agents remain attached; click the pane to return".to_owned())?;
                Ok(true)
            }
            AgentInputPrefix::TerminalEscape | AgentInputPrefix::None => Ok(false),
        }
    }

    fn handle_native_agent_control(&mut self, character: char) -> Result<bool> {
        match character.to_ascii_lowercase() {
            '\\' => self.input_focus = InputFocus::Agent(AgentInputPrefix::TerminalEscape),
            'w' => {
                self.input_focus = InputFocus::Agent(AgentInputPrefix::Window);
                self.message = "window: h editor · q hide · n/p agent · t OMP terminal".to_owned();
            }
            'n' => self.new_agent_session()?,
            'p' => self.switch_agent(-1),
            'r' => self.resume_recent_agent()?,
            'f' => {
                self.agent_hub.follow = !self.agent_hub.follow;
                self.message = format!("agent following {}", if self.agent_hub.follow { "enabled" } else { "paused" });
            }
            'a' => self.acknowledge_agent(),
            'b' => self.move_agent_replay(true)?,
            'e' => self.move_agent_replay(false)?,
            'o' => self.jump_to_agent_location()?,
            't' => self.open_agent_terminal()?,
            'c' => self.cancel_active_agent()?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn handle_agent_terminal_input(&mut self, input: TerminalInput) -> Result<()> {
        match input {
            TerminalInput::Resized(dimensions) => self.resize_terminal_to(dimensions),
            TerminalInput::Paste(text) => crate::app_terminal::send_pty(&mut self.agent_terminal, text.as_bytes())?,
            TerminalInput::Key(key) => self.handle_agent_terminal_key(key)?,
            event @ TerminalInput::Mouse { .. } => self.send_agent_mouse_input(&event)?,
            TerminalInput::Ignored => {}
        }
        Ok(())
    }

    fn handle_agent_terminal_key(&mut self, key: TerminalKey) -> Result<()> {
        let InputFocus::Agent(prefix) = self.input_focus else { return Ok(()) };
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        match prefix {
            AgentInputPrefix::Window => return self.handle_agent_window_key(key),
            AgentInputPrefix::TerminalEscape if key.control() && matches!(key.code, TerminalKeyCode::Char('n' | 'N')) => {
                self.input_focus = InputFocus::Editor;
                self.message = "OMP terminal remains open; ACP agents remain attached".to_owned();
                return Ok(());
            }
            AgentInputPrefix::TerminalEscape => crate::app_terminal::send_pty(&mut self.agent_terminal, &[0x1c])?,
            AgentInputPrefix::None => {}
        }
        if key.control() && key.code == TerminalKeyCode::Char('\\') {
            self.input_focus = InputFocus::Agent(AgentInputPrefix::TerminalEscape);
            return Ok(());
        }
        if key.control() && matches!(key.code, TerminalKeyCode::Char('w' | 'W')) {
            self.input_focus = InputFocus::Agent(AgentInputPrefix::Window);
            return self.set_message("window: a native agents · h editor · q hide".to_owned());
        }
        if let Some(bytes) = terminal_key_bytes(key) {
            crate::app_terminal::send_pty(&mut self.agent_terminal, &bytes)?;
        }
        Ok(())
    }

    fn handle_agent_window_key(&mut self, key: TerminalKey) -> Result<()> {
        match key.code {
            TerminalKeyCode::Char('h' | 'H' | 'w' | 'W') | TerminalKeyCode::Left => {
                self.input_focus = InputFocus::Editor;
                self.message = "editor window focused".to_owned();
            }
            TerminalKeyCode::Char('q' | 'Q' | 'c' | 'C') => {
                self.agent_sidebar_visible = false;
                self.input_focus = InputFocus::Editor;
                self.message = "agent hub hidden; sessions remain alive".to_owned();
            }
            TerminalKeyCode::Char('a' | 'A') => {
                self.agent_terminal_mode = false;
                self.message = "native agent hub".to_owned();
            }
            TerminalKeyCode::Char('t' | 'T') => self.open_agent_terminal()?,
            TerminalKeyCode::Char('n' | 'N' | 'l' | 'L') | TerminalKeyCode::Right => self.switch_agent(1),
            TerminalKeyCode::Char('p' | 'P') => self.switch_agent(-1),
            TerminalKeyCode::Escape => self.message.clear(),
            _ => self.message = "window: h editor · q hide · a agents · t terminal · n/p switch".to_owned(),
        }
        Ok(())
    }

    pub(super) fn send_agent_mouse_input(&mut self, event: &TerminalInput) -> Result<()> {
        if !self.agent_terminal_mode {
            return match event {
                TerminalInput::Mouse { action: MouseAction::Scroll(lines), .. } => {
                    self.scroll_agent_output(*lines);
                    Ok(())
                }
                TerminalInput::Mouse { action: MouseAction::Click, column, row } => {
                    self.select_agent_tab_at(*column, *row);
                    Ok(())
                }
                _ => Ok(()),
            };
        }
        let Some(local_event) = self.agent_local_mouse_event(event) else {
            return Ok(());
        };
        crate::app_terminal::send_pty_mouse(&mut self.agent_terminal, &local_event)
    }

    fn select_agent_tab_at(&mut self, column: usize, row: usize) {
        if row != 0 {
            return;
        }
        let Some(start) = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows) else {
            return;
        };
        let local = column.saturating_sub(start.saturating_add(1));
        let mut offset = 0_usize;
        for (index, session) in self.agent_hub.sessions.iter().enumerate() {
            if index != 0 {
                offset = offset.saturating_add(1);
            }
            let width = session
                .name
                .chars()
                .count()
                .saturating_add(2)
                .saturating_add(usize::from(session.unread))
                .saturating_add(if self.agent_hub.active == Some(index) { 2 } else { 0 });
            if local >= offset && local < offset.saturating_add(width) {
                self.agent_hub.active = Some(index);
                self.agent_hub.scroll_rows = 0;
                self.message = format!("{} · {}", session.name, agent_state_label(session.state));
                break;
            }
            offset = offset.saturating_add(width);
        }
    }

    fn active_agent_replay_selected(&self) -> bool {
        self.agent_hub.active.and_then(|index| self.agent_hub.sessions.get(index)).is_some_and(|session| session.replay.current().is_some())
    }

    fn scroll_agent_output(&mut self, lines: isize) {
        self.agent_hub.follow = false;
        self.agent_hub.scroll_rows = if self.active_agent_replay_selected() {
            if lines.is_negative() {
                self.agent_hub.scroll_rows.saturating_sub(lines.unsigned_abs())
            } else {
                self.agent_hub.scroll_rows.saturating_add(lines.unsigned_abs())
            }
        } else if lines.is_negative() {
            self.agent_hub.scroll_rows.saturating_add(lines.unsigned_abs())
        } else {
            self.agent_hub.scroll_rows.saturating_sub(lines.unsigned_abs())
        };
    }

    pub(super) fn agent_local_mouse_event(&self, event: &TerminalInput) -> Option<TerminalInput> {
        let start = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)?.saturating_add(1);
        match event {
            TerminalInput::Mouse { action, column, row } => Some(TerminalInput::Mouse { action: *action, column: column.saturating_sub(start), row: *row }),
            TerminalInput::Key(_) | TerminalInput::Paste(_) | TerminalInput::Resized(_) | TerminalInput::Ignored => None,
        }
    }

    pub(super) fn resize_agent_terminal(&mut self) {
        let (rows, columns) = self.agent_terminal_dimensions();
        let error = self.agent_terminal.as_mut().and_then(|terminal| terminal.resize(rows, columns).err());
        if let Some(error) = error {
            self.show_error(format!("OMP terminal resize: {error}"));
        }
    }

    fn agent_terminal_dimensions(&self) -> (u16, u16) {
        let inner_columns = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)
            .map_or(1, |column| self.viewport_columns.saturating_sub(column.saturating_add(1)));
        (u16::try_from(self.viewport_rows).unwrap_or(u16::MAX).max(1), u16::try_from(inner_columns).unwrap_or(u16::MAX).max(1))
    }
}

fn tool_state(_status: Option<&str>) -> AgentRunState {
    AgentRunState::Working
}

fn agent_state_label(state: AgentRunState) -> &'static str {
    match state {
        AgentRunState::Starting => "starting",
        AgentRunState::Idle => "idle",
        AgentRunState::Working => "working",
        AgentRunState::Blocked => "needs attention",
        AgentRunState::Done => "done (unread)",
        AgentRunState::Exited => "exited",
    }
}

fn agent_tool_evidence_text(root_workspace: &Path, evidence: &AcpToolEvidence) -> String {
    let mut detail = evidence.summary.to_string();
    for diff in &evidence.diffs {
        if !detail.is_empty() && !detail.ends_with('\n') {
            detail.push('\n');
        }
        let path = diff.path.strip_prefix(root_workspace).unwrap_or(&diff.path);
        detail.push_str("changed ");
        detail.push_str(&path.to_string_lossy());
        if !diff.patch.is_empty() {
            detail.push('\n');
            detail.push_str(&diff.patch);
        }
    }
    detail
}
