use crate::*;

pub mod entrypoint;

const AGENT_SESSION_HEADER_ROWS: usize = 1;
const MAX_LIVE_AGENT_SESSIONS: usize = 32;

impl App {
    /// Attach ACP as soon as the first buffer opens. `AcpClient::start` only
    /// creates a bounded worker; process startup and initialize happen there.
    pub(crate) fn start_agent_protocol(&mut self) {
        if self.agent_hub.client.is_some() {
            return;
        }
        let program = env::var_os("WREN_AGENT_ACP").map_or_else(|| PathBuf::from("omp"), PathBuf::from);
        self.start_agent_protocol_in(program, vec!["acp".into()]);
    }

    pub(crate) fn start_agent_protocol_in(&mut self, program: impl Into<PathBuf>, arguments: Vec<Box<str>>) {
        self.agent_hub.session_list_ready = false;
        match AcpClient::start(program, arguments, self.root_workspace.clone()) {
            Ok(client) => self.agent_hub.client = Some(client),
            Err(error) => self.record_debug_output(Severity::Error, &format!("ACP startup: {error}")),
        }
    }

    pub(crate) fn toggle_agent_sidebar(&mut self) -> Result<()> {
        if self.agent_sidebar_visible {
            self.agent_sidebar_visible = false;
            self.input_focus = InputFocus::Editor;
            return self.set_message("agent hub hidden; all agents remain attached".to_owned());
        }
        self.open_agent_sidebar()
    }

    pub(crate) fn open_agent_sidebar(&mut self) -> Result<()> {
        self.start_agent_protocol();
        self.close_editor_popup();
        self.prompt = None;
        self.agent_sidebar_visible = true;
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        if self.agent_hub.sessions.iter().all(|session| session.state == AgentRunState::Exited) {
            self.new_agent_session()?;
        }
        self.resize_agent_terminal();
        self.set_message("OMP sessions · click strip or Ctrl-W n/p switch · Ctrl-W c new · Ctrl-W r resume · Ctrl-W b/e replay".to_owned())
    }

    #[cfg(test)]
    pub(crate) fn open_agent_sidebar_in(&mut self, program: &str, arguments: &[&str]) -> Result<()> {
        self.close_editor_popup();
        let (rows, columns) = self.agent_terminal_dimensions();
        let terminal = PtySession::spawn_in(program, arguments, rows, columns, &self.root_workspace)?;
        let name = format!("A{}", self.agent_hub.next_name.max(1));
        self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
        self.agent_hub.sessions.push(AgentSessionState::new(name.clone().into(), name, serde_json::Value::Null).with_terminal(terminal));
        self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
        self.agent_sidebar_visible = true;
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        Ok(())
    }

    pub(crate) fn start_ai_task(&mut self, prompt: &str) -> Result<()> {
        self.open_agent_sidebar()?;
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Ok(());
        }
        self.agent_hub.composer = prompt.to_owned();
        self.submit_agent_prompt()
    }

    fn new_agent_session(&mut self) -> Result<()> {
        if self.agent_hub.sessions.len() >= MAX_LIVE_AGENT_SESSIONS {
            return self.set_message(format!("agent session limit reached ({MAX_LIVE_AGENT_SESSIONS})"));
        }
        let program = env::var("WREN_AGENT_TUI").unwrap_or_else(|_| "omp".to_owned());
        let (rows, columns) = self.agent_terminal_dimensions();
        let (terminal, observer) = self.spawn_observed_omp(&program, &[], rows, columns, &self.root_workspace)?;
        let name = format!("A{}", self.agent_hub.next_name.max(1));
        self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
        let mut session =
            AgentSessionState::new(name.clone().into(), name.clone(), serde_json::Value::Null).with_terminal(terminal).with_acp_observer(observer);
        session.state = AgentRunState::Starting;
        self.agent_hub.sessions.push(session);
        self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
        self.set_message(format!("{name} · OMP renderer attached · ACP observer starting"))
    }

    fn resume_recent_agent(&mut self) -> Result<()> {
        if self.agent_hub.sessions.len() >= MAX_LIVE_AGENT_SESSIONS {
            return self.set_message(format!("agent session limit reached ({MAX_LIVE_AGENT_SESSIONS})"));
        }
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
        let program = env::var("WREN_AGENT_TUI").unwrap_or_else(|_| "omp".to_owned());
        let (rows, columns) = self.agent_terminal_dimensions();
        let arguments = ["--resume", session.session_id.as_ref()];
        let directory = session.cwd.as_deref().unwrap_or(&self.root_workspace);
        let (terminal, observer) = self.spawn_observed_omp(&program, &arguments, rows, columns, directory)?;
        let name = format!("A{}", self.agent_hub.next_name.max(1));
        self.agent_hub.next_name = self.agent_hub.next_name.max(1).saturating_add(1);
        let mut live = AgentSessionState::new(session.session_id.clone(), name, serde_json::Value::Null).with_terminal(terminal).with_acp_observer(observer);
        live.title = session.title.as_deref().unwrap_or("OMP session").to_owned();
        live.state = AgentRunState::Starting;
        self.agent_hub.sessions.push(live);
        self.agent_hub.active = self.agent_hub.sessions.len().checked_sub(1);
        self.set_message(format!("resuming {} in OMP…", session.title.as_deref().unwrap_or("OMP session")))
    }

    pub(crate) fn spawn_observed_omp(
        &self,
        program: &str,
        arguments: &[&str],
        rows: u16,
        columns: u16,
        directory: &Path,
    ) -> Result<(PtySession, OmpAcpObserver)> {
        let observer = OmpAcpObserver::start().context("start OMP ACP observer")?;
        let extension_path = observer.extension_path().to_string_lossy().into_owned();
        let socket_path = observer.socket_path().to_string_lossy().into_owned();
        let mut observed_arguments: Vec<&str> = arguments.to_vec();
        observed_arguments.extend(["--extension", extension_path.as_str()]);
        let environment = BTreeMap::from([(<Box<str>>::from("WREN_OMP_ACP_SOCKET"), <Box<str>>::from(socket_path))]);
        let terminal = PtySession::spawn_in_with_environment(program, &observed_arguments, rows, columns, directory, &environment)?;
        Ok((terminal, observer))
    }

    fn submit_agent_prompt(&mut self) -> Result<()> {
        let prompt = self.agent_hub.composer.trim().to_owned();
        if prompt.is_empty() {
            return Ok(());
        }
        let index = self.agent_hub.active.ok_or_else(|| anyhow!("no active agent; press Ctrl-N to create one"))?;
        self.begin_agent_rendered_replay(index);
        let session = &mut self.agent_hub.sessions[index];
        let terminal = session.terminal.as_mut().ok_or_else(|| anyhow!("{} has no OMP terminal", session.name))?;
        terminal.send_input(prompt.as_bytes())?;
        terminal.send_input(b"\r")?;
        session.state = AgentRunState::Working;
        session.unread = false;
        let name = session.name.clone();
        self.agent_hub.composer.clear();
        self.set_message(format!("{name} is working"))
    }

    pub(crate) fn begin_agent_rendered_replay(&mut self, index: usize) {
        let Some(frame) = self.agent_rendered_frame(index) else {
            return;
        };
        let session = &mut self.agent_hub.sessions[index];
        session.pending_replay_metadata.clear();
        session.rendered_replay.begin(frame);
    }

    fn agent_rendered_frame(&self, index: usize) -> Option<AgentRenderedFrame> {
        let terminal = self.agent_hub.sessions.get(index)?.terminal.as_ref()?;
        let column = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)?;
        let columns = self.viewport_columns.saturating_sub(column.saturating_add(1));
        let rows = self.terminal_surface_rows(terminal, self.viewport_rows.saturating_sub(AGENT_SESSION_HEADER_ROWS), columns);
        let (cursor_row, cursor_column) = terminal.surface().cursor_position();
        let bytes = rows
            .iter()
            .flat_map(|row| &row.cells)
            .fold(0_usize, |total, cell| total.saturating_add(std::mem::size_of::<ViewCell>()).saturating_add(cell.grapheme.len()));
        Some(AgentRenderedFrame { rows, cursor: (usize::from(cursor_column), usize::from(cursor_row)), bytes, acp: None })
    }

    fn switch_agent(&mut self, offset: isize) {
        let count = self.agent_hub.sessions.len();
        if count < 2 {
            self.message = if count == 0 { "no agents; press Ctrl-N to create one" } else { "only one agent is attached" }.to_owned();
            return;
        }
        let current = self.agent_hub.active.unwrap_or(0);
        let next = if offset.is_negative() { (current + count - (offset.unsigned_abs() % count)) % count } else { (current + offset.unsigned_abs()) % count };
        self.activate_agent(next);
    }

    fn activate_agent(&mut self, index: usize) {
        let Some(session) = self.agent_hub.sessions.get(index) else {
            return;
        };
        let name = session.name.clone();
        let state = session.state;
        self.agent_hub.active = Some(index);
        self.message = format!("{name} · {}", agent_state_label(state));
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

    pub(crate) fn poll_agent_terminal(&mut self) -> Result<bool> {
        let mut changed = false;
        let mut events = Vec::with_capacity(64);
        let mut exits = Vec::new();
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
        for index in 0..self.agent_hub.sessions.len() {
            changed |= self.poll_omp_acp_observer(index)?;
            let (terminal_changed, exit) = {
                let terminal = &mut self.agent_hub.sessions[index].terminal;
                crate::app_terminal::poll_pty(terminal)?
            };
            changed |= terminal_changed;
            self.capture_pending_agent_replay(index, terminal_changed);
            if self.agent_hub.sessions[index].pending_replay_metadata.is_empty() {
                self.agent_hub.sessions[index].rendered_replay.finish_poll();
            }
            if let Some(code) = exit {
                let session = &mut self.agent_hub.sessions[index];
                session.state = AgentRunState::Exited;
                session.unread = self.agent_hub.active != Some(index);
                session.acp_observer = None;
                session.pending_replay_metadata.clear();
                session.rendered_replay.recording = false;
                session.rendered_replay.finish_pending = false;
                exits.push((index, code));
            }
        }
        if !exits.is_empty() {
            changed = true;
            self.finish_exited_agent_sessions(&exits);
        }
        Ok(changed)
    }

    fn finish_exited_agent_sessions(&mut self, exits: &[(usize, u32)]) {
        let active = self.agent_hub.active;
        let active_exited = active.is_some_and(|active| exits.iter().any(|(index, _)| *index == active));
        let active_exit = active.and_then(|active| exits.iter().find(|(index, _)| *index == active)).cloned();
        let active_name = active_exit.map(|(index, _)| self.agent_hub.sessions[index].name.clone());

        // A normal OMP exit is an explicit close. Abnormal exits retain their
        // final renderer surface and replay so the failure can be inspected.
        let clean: Vec<usize> = exits.iter().filter_map(|(index, code)| (*code == 0).then_some(*index)).collect();
        for index in clean.iter().rev().copied() {
            self.agent_hub.sessions.remove(index);
        }

        let mapped_position = active.map(|index| index.saturating_sub(clean.iter().filter(|removed| **removed < index).count()));
        let mapped_active = active.filter(|index| !clean.contains(index)).and(mapped_position).filter(|index| *index < self.agent_hub.sessions.len());
        self.agent_hub.active = mapped_active;

        if active_exited {
            let count = self.agent_hub.sessions.len();
            let start = mapped_position.unwrap_or(0).min(count.saturating_sub(1));
            self.agent_hub.active =
                (0..count).map(|offset| (start + offset) % count).find(|index| self.agent_hub.sessions[*index].state != AgentRunState::Exited);
        }

        if let Some(index) = self.agent_hub.active {
            let focused = self.agent_hub.sessions[index].name.clone();
            if active_exited {
                self.message = format!("{} exited · {focused} focused", active_name.as_deref().unwrap_or("agent"));
            }
            return;
        }

        self.input_focus = InputFocus::Editor;
        if self.agent_hub.sessions.is_empty() {
            self.agent_sidebar_visible = false;
            self.message = format!("{} exited · agent pane closed", active_name.as_deref().unwrap_or("agent"));
        } else {
            self.agent_hub.active = mapped_active.or_else(|| mapped_position.map(|index| index.min(self.agent_hub.sessions.len() - 1))).or(Some(0));
            self.message = active_exit.map_or_else(
                || "no live agents · editor focused".to_owned(),
                |(_, code)| {
                    if code == 0 {
                        format!("{} exited · no live agents · editor focused", active_name.as_deref().unwrap_or("agent"))
                    } else {
                        format!("{} exited with status {code} · editor focused", active_name.as_deref().unwrap_or("agent"))
                    }
                },
            );
        }
    }

    pub(crate) fn capture_pending_agent_replay(&mut self, index: usize, terminal_changed: bool) {
        let ready = {
            let pending = &mut self.agent_hub.sessions[index].pending_replay_metadata;
            if terminal_changed {
                pending.len()
            } else {
                for event in pending.iter_mut() {
                    event.polls_without_terminal_change = event.polls_without_terminal_change.saturating_add(1);
                }
                pending.iter().take_while(|event| event.polls_without_terminal_change >= 2).count()
            }
        };
        if ready == 0 {
            return;
        }
        let Some(frame) = self.agent_rendered_frame(index) else {
            return;
        };
        let metadata: Vec<_> = self.agent_hub.sessions[index].pending_replay_metadata.drain(..ready).map(|pending| pending.metadata).collect();
        for metadata in metadata {
            let mut anchored = frame.clone();
            anchored.acp = Some(metadata);
            self.agent_hub.sessions[index].rendered_replay.capture(anchored);
        }
    }

    fn poll_omp_acp_observer(&mut self, index: usize) -> Result<bool> {
        let events = match self.agent_hub.sessions[index].acp_observer.as_mut() {
            Some(observer) => match observer.poll() {
                Ok(events) => events,
                Err(error) => {
                    self.agent_hub.sessions[index].acp_observer = None;
                    self.record_debug_output(Severity::Error, &format!("OMP ACP observer: {error}"));
                    return Ok(true);
                }
            },
            None => return Ok(false),
        };
        let changed = !events.is_empty();
        for event in events {
            self.handle_omp_acp_event(index, event)?;
        }
        Ok(changed)
    }

    pub(crate) fn handle_omp_acp_event(&mut self, index: usize, event: OmpAcpBridgeEvent) -> Result<()> {
        let Some(session) = self.agent_hub.sessions.get(index) else {
            return Ok(());
        };
        let name = session.name.clone();
        let active = self.agent_hub.active == Some(index);
        let actor = event.actor.clone();
        let is_main = actor.as_ref() == "main";
        let location_path = event.paths.last().cloned().or_else(|| if event.kind.as_ref() == "session_start" { event.cwd.clone() } else { None });
        let location = location_path.map(|path| AcpLocation { path, line: None });
        let activity = omp_acp_activity(&event, location.as_ref());
        update_omp_acp_session(&mut self.agent_hub.sessions[index], &event, is_main, active, &actor, &activity, location.as_ref());
        if active && self.agent_sidebar_visible && !matches!(event.kind.as_ref(), "message_update" | "tool_update") {
            let actor_label = if actor.as_ref() == "main" { "agent" } else { actor.as_ref() };
            self.message = format!("{name} · ACP {actor_label} · {activity}");
        }
        if active
            && self.agent_hub.follow
            && self.agent_sidebar_visible
            && self.input_focus.is_agent()
            && matches!(event.kind.as_ref(), "tool_start" | "tool_update")
            && let Some(location) = location
        {
            self.follow_agent_location(&location)?;
        }
        Ok(())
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
                    session.rendered_replay.finish_after_poll();
                    let _ = stop_reason;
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
        self.agent_hub.loading_sessions.clear();
        self.record_debug_output(Severity::Error, &format!("ACP: {error}"));
        if self.agent_sidebar_visible && self.agent_hub.sessions.is_empty() {
            self.message = format!("ACP: {error}");
        }
    }

    fn handle_agent_exit(&mut self, code: Option<i32>) {
        self.agent_hub.client = None;
        self.agent_hub.initialized = None;
        self.agent_hub.session_list_ready = false;
        self.agent_hub.creating = false;
        self.agent_hub.loading_sessions.clear();
        if self.agent_sidebar_visible && self.agent_hub.sessions.is_empty() {
            self.message = code.map_or_else(|| "ACP agent exited".to_owned(), |code| format!("ACP agent exited with status {code}"));
        }
    }

    fn handle_agent_session_update(&mut self, session_id: &str, update: AcpSessionUpdate) -> Result<()> {
        let Some(index) = self.agent_hub.sessions.iter().position(|session| session.id.as_ref() == session_id) else {
            return Ok(());
        };
        let active = self.agent_hub.active == Some(index);
        let mut follow_location = None;
        {
            let session = &mut self.agent_hub.sessions[index];
            match update {
                AcpSessionUpdate::AgentMessage { .. } => {
                    session.state = AgentRunState::Working;
                }
                AcpSessionUpdate::ToolCall { status, locations, .. } | AcpSessionUpdate::ToolCallUpdate { status, locations, .. } => {
                    session.state = tool_state(status.as_deref());
                    follow_location = locations.last().cloned();
                }
                AcpSessionUpdate::SessionInfo { title } => {
                    if let Some(title) = title {
                        session.title = title.to_string();
                    }
                }
                AcpSessionUpdate::ConfigOptions(options) => session.config_options = options,
                AcpSessionUpdate::UserMessage { .. }
                | AcpSessionUpdate::Thought { .. }
                | AcpSessionUpdate::CurrentMode { .. }
                | AcpSessionUpdate::Plan(_)
                | AcpSessionUpdate::AvailableCommands(_)
                | AcpSessionUpdate::Usage(_)
                | AcpSessionUpdate::Other(_) => {}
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
                // The interactive OMP process owns permission UI. The ACP
                // sidecar is discovery-only and must never compete with it.
                if let Some(client) = &self.agent_hub.client {
                    client.respond(request.id, serde_json::json!({ "outcome": { "outcome": "cancelled" } }))?;
                }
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

    fn move_agent_replay(&mut self, backwards: bool) -> Result<()> {
        let Some(index) = self.agent_hub.active else {
            return self.set_message("no active agent to replay".to_owned());
        };
        let root_workspace = self.root_workspace.clone();
        let (moved, label) = {
            let session = &mut self.agent_hub.sessions[index];
            let moved = if backwards { session.rendered_replay.back() } else { session.rendered_replay.forward() };
            let label = session.rendered_replay.current().map_or_else(
                || format!("{} live", session.name),
                |(cursor, frame)| {
                    let mut label = format!("{} OMP replay {}/{}", session.name, cursor.saturating_add(1), session.rendered_replay.frames.len());
                    if let Some(acp) = &frame.acp {
                        let actor = if acp.actor.as_ref() == "main" { "agent" } else { acp.actor.as_ref() };
                        label.push_str(&format!(" · ACP {actor} · {}", acp.activity));
                        if let Some(location) = &acp.location {
                            let path = location.path.strip_prefix(&root_workspace).unwrap_or(&location.path);
                            label.push_str(&format!(" · {}", path.display()));
                        }
                    }
                    label
                },
            );
            (moved, label)
        };
        if !moved {
            return self.set_message(if backwards { "no OMP-rendered frames for this agent".to_owned() } else { label });
        }
        self.set_message(label)
    }

    fn open_agent_terminal(&mut self) -> Result<()> {
        if self.agent_hub.sessions.is_empty() {
            self.new_agent_session()?;
        }
        self.agent_sidebar_visible = true;
        self.input_focus = InputFocus::Agent(AgentInputPrefix::None);
        self.resize_agent_terminal();
        self.set_message(
            "OMP sessions · click strip or Ctrl-W n/p switch · Ctrl-W c new · Ctrl-W r resume · Ctrl-W b/e replay · Ctrl-\\ Ctrl-N editor".to_owned(),
        )
    }

    pub(crate) fn apply_agent_sidebar(&self, layout: &mut ViewportLayout, grid: DesiredGrid) -> DesiredGrid {
        if !self.agent_sidebar_visible {
            return grid;
        }
        let Some(session) = self.agent_hub.active.and_then(|index| self.agent_hub.sessions.get(index)) else {
            return grid;
        };
        let session_tabs = self.agent_session_tabs();
        if let Some((_, frame)) = session.rendered_replay.current() {
            return layout.apply_terminal_sidebar(grid, TerminalSidebar { rows: &frame.rows, cursor: frame.cursor, focused: false, sessions: &session_tabs });
        }
        let Some(terminal) = &session.terminal else {
            return grid;
        };
        let Some(column) = layout.terminal_sidebar_column() else {
            return grid;
        };
        let columns = self.viewport_columns.saturating_sub(column.saturating_add(1));
        let rows = self.terminal_surface_rows(terminal, self.viewport_rows.saturating_sub(AGENT_SESSION_HEADER_ROWS), columns);
        let (cursor_row, cursor_column) = terminal.surface().cursor_position();
        layout.apply_terminal_sidebar(
            grid,
            TerminalSidebar {
                rows: &rows,
                cursor: (usize::from(cursor_column), usize::from(cursor_row)),
                focused: self.input_focus.is_agent() && terminal.surface().scrollback() == 0,
                sessions: &session_tabs,
            },
        )
    }

    fn agent_session_tabs(&self) -> SmallVec<[TerminalSessionTab<'_>; 8]> {
        self.agent_hub
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| TerminalSessionTab {
                name: session.name.as_str(),
                status: agent_terminal_session_status(session.state),
                active: self.agent_hub.active == Some(index),
                unread: session.unread,
            })
            .collect()
    }

    pub(crate) fn handle_agent_input(&mut self, input: TerminalInput) -> Result<()> {
        self.handle_agent_terminal_input(input)
    }

    fn handle_agent_terminal_input(&mut self, input: TerminalInput) -> Result<()> {
        match input {
            TerminalInput::Resized(dimensions) => self.resize_terminal_to(dimensions),
            TerminalInput::Paste(text) => {
                self.return_active_agent_to_live();
                self.send_active_agent_input(text.as_bytes())?;
            }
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
            AgentInputPrefix::TerminalEscape => self.send_active_agent_input(&[0x1c])?,
            AgentInputPrefix::None => {}
        }
        if key.control() && key.code == TerminalKeyCode::Char('\\') {
            self.input_focus = InputFocus::Agent(AgentInputPrefix::TerminalEscape);
            return Ok(());
        }
        if key.control() && matches!(key.code, TerminalKeyCode::Char('w' | 'W')) {
            self.input_focus = InputFocus::Agent(AgentInputPrefix::Window);
            return self.set_message("window: h/l editor · q hide · n/p switch · c new · r resume · a acknowledge · b/e replay".to_owned());
        }
        if let Some(index) = self.agent_hub.active
            && self.agent_hub.sessions[index].state == AgentRunState::Exited
        {
            self.message = format!("{} has exited; Ctrl-W c starts a new agent", self.agent_hub.sessions[index].name);
            return Ok(());
        }
        self.return_active_agent_to_live();
        if matches!(key.code, TerminalKeyCode::Enter)
            && !key.shift()
            && let Some(index) = self.agent_hub.active
        {
            self.begin_agent_rendered_replay(index);
            self.agent_hub.sessions[index].state = AgentRunState::Working;
        }
        if let Some(bytes) = terminal_key_bytes(key) {
            self.send_active_agent_input(&bytes)?;
        }
        Ok(())
    }

    fn handle_agent_window_key(&mut self, key: TerminalKey) -> Result<()> {
        match key.code {
            TerminalKeyCode::Char('h' | 'H' | 'l' | 'L' | 'w' | 'W') | TerminalKeyCode::Left | TerminalKeyCode::Right => {
                self.input_focus = InputFocus::Editor;
                self.message = "editor window focused".to_owned();
            }
            TerminalKeyCode::Char('q' | 'Q') => {
                self.agent_sidebar_visible = false;
                self.input_focus = InputFocus::Editor;
                self.message = "agent hub hidden; sessions remain alive".to_owned();
            }
            TerminalKeyCode::Char('c' | 'C') => self.new_agent_session()?,
            TerminalKeyCode::Char('r' | 'R') => self.resume_recent_agent()?,
            TerminalKeyCode::Char('a' | 'A') => self.acknowledge_agent(),
            TerminalKeyCode::Char('b' | 'B') => self.move_agent_replay(true)?,
            TerminalKeyCode::Char('e' | 'E') => self.move_agent_replay(false)?,
            TerminalKeyCode::Char('t' | 'T') => self.open_agent_terminal()?,
            TerminalKeyCode::Char('n' | 'N') => self.switch_agent(1),
            TerminalKeyCode::Char('p' | 'P') => self.switch_agent(-1),
            TerminalKeyCode::Escape => self.message.clear(),
            _ => self.message = "window: h/l editor · q hide · n/p switch · c new · r resume · a acknowledge · b/e replay".to_owned(),
        }
        Ok(())
    }

    pub(crate) fn send_agent_mouse_input(&mut self, event: &TerminalInput) -> Result<()> {
        if let TerminalInput::Mouse { action: MouseAction::Click, column, row: 0 } = event
            && let Some(start) = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)
            && *column > start
        {
            let inner_width = self.viewport_columns.saturating_sub(start.saturating_add(1));
            let selected = {
                let tabs = self.agent_session_tabs();
                terminal_session_tab_at(&tabs, inner_width, column.saturating_sub(start.saturating_add(1)))
            };
            if let Some(index) = selected {
                self.activate_agent(index);
            }
            self.foreground_frame_pending = false;
            return Ok(());
        }
        let Some(local_event) = self.agent_local_mouse_event(event) else {
            return Ok(());
        };
        let Some(index) = self.agent_hub.active else {
            return Ok(());
        };
        if self.agent_hub.sessions[index].state == AgentRunState::Exited && !matches!(&local_event, TerminalInput::Mouse { action: MouseAction::Scroll(_), .. })
        {
            self.message = format!("{} has exited; Ctrl-W c starts a new agent", self.agent_hub.sessions[index].name);
            return Ok(());
        }
        let session = &mut self.agent_hub.sessions[index];
        session.rendered_replay.cursor = None;
        if let TerminalInput::Mouse { action: MouseAction::Scroll(lines), .. } = &local_event
            && let Some(terminal) = &mut session.terminal
            && terminal.surface().mouse_protocol_mode() == vt100::MouseProtocolMode::None
        {
            terminal.scroll_viewport(*lines);
            self.foreground_frame_pending = false;
            return Ok(());
        }
        if !matches!(&local_event, TerminalInput::Mouse { action: MouseAction::Scroll(_), .. })
            && let Some(terminal) = &mut session.terminal
        {
            terminal.return_viewport_to_live();
        }
        crate::app_terminal::send_pty_mouse(&mut session.terminal, &local_event)?;
        self.foreground_frame_pending = false;
        Ok(())
    }

    pub(crate) fn send_active_agent_input(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(index) = self.agent_hub.active else {
            return Ok(());
        };
        if self.agent_hub.sessions[index].state == AgentRunState::Exited {
            self.message = format!("{} has exited; Ctrl-W c starts a new agent", self.agent_hub.sessions[index].name);
            return Ok(());
        }
        crate::app_terminal::send_pty(&mut self.agent_hub.sessions[index].terminal, bytes)?;
        self.foreground_frame_pending = false;
        Ok(())
    }

    fn return_active_agent_to_live(&mut self) {
        if let Some(index) = self.agent_hub.active {
            let session = &mut self.agent_hub.sessions[index];
            session.rendered_replay.cursor = None;
            if let Some(terminal) = &mut session.terminal {
                terminal.return_viewport_to_live();
            }
        }
    }

    pub(crate) fn agent_local_mouse_event(&self, event: &TerminalInput) -> Option<TerminalInput> {
        let start = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)?.saturating_add(1);
        match event {
            TerminalInput::Mouse { action, column, row } if *row >= AGENT_SESSION_HEADER_ROWS => {
                Some(TerminalInput::Mouse { action: *action, column: column.saturating_sub(start), row: row.saturating_sub(AGENT_SESSION_HEADER_ROWS) })
            }
            TerminalInput::Mouse { .. } | TerminalInput::Key(_) | TerminalInput::Paste(_) | TerminalInput::Resized(_) | TerminalInput::Ignored => None,
        }
    }

    pub(crate) fn resize_agent_terminal(&mut self) {
        let (rows, columns) = self.agent_terminal_dimensions();
        let mut errors = Vec::new();
        for session in &mut self.agent_hub.sessions {
            if let Some(error) = session.terminal.as_mut().and_then(|terminal| terminal.resize(rows, columns).err()) {
                errors.push(format!("{}: {error}", session.name));
            }
        }
        if !errors.is_empty() {
            self.show_error(format!("OMP terminal resize: {}", errors.join("; ")));
        }
    }

    pub(crate) fn agent_terminal_dimensions(&self) -> (u16, u16) {
        let inner_columns = ViewportLayout::terminal_sidebar_column_for_size(self.viewport_columns, self.viewport_rows)
            .map_or(1, |column| self.viewport_columns.saturating_sub(column.saturating_add(1)));
        let terminal_rows = self.viewport_rows.saturating_sub(AGENT_SESSION_HEADER_ROWS).max(1);
        (u16::try_from(terminal_rows).unwrap_or(u16::MAX), u16::try_from(inner_columns).unwrap_or(u16::MAX).max(1))
    }
}

fn tool_state(_status: Option<&str>) -> AgentRunState {
    AgentRunState::Working
}

fn omp_acp_activity(event: &OmpAcpBridgeEvent, location: Option<&AcpLocation>) -> String {
    match event.kind.as_ref() {
        "session_start" => "session attached".to_owned(),
        "prompt" => "prompt submitted".to_owned(),
        "agent_start" | "turn_start" => "working".to_owned(),
        "message_update" => "responding".to_owned(),
        "agent_end" | "turn_end" => "turn complete".to_owned(),
        "tool_start" => bridge_tool_activity(event.tool_name.as_deref(), event.intent.as_deref().or(event.summary.as_deref()), location),
        "tool_update" => bridge_tool_activity(event.tool_name.as_deref(), None, location),
        "tool_end" => format!("{} {}", event.tool_name.as_deref().unwrap_or("tool"), if event.is_error { "failed" } else { "complete" }),
        "session_shutdown" => "session stopped".to_owned(),
        other => compact(other, 80),
    }
}

fn update_omp_acp_session(
    session: &mut AgentSessionState,
    event: &OmpAcpBridgeEvent,
    is_main: bool,
    active: bool,
    actor: &str,
    activity: &str,
    location: Option<&AcpLocation>,
) {
    apply_omp_acp_run_state(session, event, is_main, active);
    if let Some(location) = location {
        session.pending_location = Some(location.clone());
    }
    if !active && matches!(event.kind.as_ref(), "message_update" | "tool_start" | "tool_update" | "tool_end") {
        session.unread = true;
    }
    if session.rendered_replay.recording && omp_acp_event_anchors_replay(event.kind.as_ref(), location.is_some()) {
        if session.pending_replay_metadata.len() >= AgentRenderedReplay::MAX_FRAMES {
            session.pending_replay_metadata.pop_front();
        }
        session.pending_replay_metadata.push_back(PendingAgentReplayMetadata {
            metadata: AgentReplayMetadata { actor: actor.into(), activity: activity.into(), location: location.cloned() },
            polls_without_terminal_change: 0,
        });
    }
}

fn apply_omp_acp_run_state(session: &mut AgentSessionState, event: &OmpAcpBridgeEvent, is_main: bool, active: bool) {
    match event.kind.as_ref() {
        "session_start" if is_main => {
            if let Some(session_id) = &event.session_id {
                session.id = session_id.clone();
            } else if let Some(file_name) = event.session_file.as_deref().and_then(Path::file_stem).and_then(std::ffi::OsStr::to_str) {
                session.id = file_name.into();
            }
            session.state = AgentRunState::Idle;
        }
        "agent_end" | "turn_end" if is_main => {
            session.state = AgentRunState::Done;
            session.unread = !active;
            session.rendered_replay.finish_after_poll();
        }
        "prompt" | "agent_start" | "turn_start" | "message_update" | "tool_start" | "tool_update" | "agent_end" | "turn_end" | "session_start" => {
            session.state = AgentRunState::Working;
        }
        "session_shutdown" if is_main => session.state = AgentRunState::Exited,
        _ => {}
    }
}

fn omp_acp_event_anchors_replay(kind: &str, has_location: bool) -> bool {
    matches!(kind, "prompt" | "tool_start" | "tool_end" | "agent_end" | "turn_end" | "session_shutdown") || kind == "tool_update" && has_location
}

fn bridge_tool_activity(tool: Option<&str>, reason: Option<&str>, _location: Option<&AcpLocation>) -> String {
    let tool = compact(tool.unwrap_or("tool"), 40);
    reason.map_or(tool.clone(), |reason| format!("{tool} · {}", compact(reason, 100)))
}

fn agent_state_label(state: AgentRunState) -> &'static str {
    match state {
        AgentRunState::Starting => "starting",
        AgentRunState::Idle => "idle",
        AgentRunState::Working => "working",
        AgentRunState::Done => "done (unread)",
        AgentRunState::Exited => "exited",
    }
}

const fn agent_terminal_session_status(state: AgentRunState) -> TerminalSessionStatus {
    match state {
        AgentRunState::Starting => TerminalSessionStatus::Starting,
        AgentRunState::Idle => TerminalSessionStatus::Idle,
        AgentRunState::Working => TerminalSessionStatus::Working,
        AgentRunState::Done => TerminalSessionStatus::Done,
        AgentRunState::Exited => TerminalSessionStatus::Exited,
    }
}
