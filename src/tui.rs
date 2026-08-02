use crate::agent::{Agent, AgentEvent, AgentOutput};
use anyhow::{Context, Result};
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy)]
enum MessageKind {
    User,
    Assistant,
    Info,
    ToolCall,
    ToolResult { success: bool },
    Error,
}

struct UiMessage {
    kind: MessageKind,
    text: String,
    tool_id: Option<String>,
}

struct Suggestion {
    insertion: String,
    label: String,
    detail: String,
}

struct PendingApproval {
    name: String,
    arguments: String,
    response: oneshot::Sender<bool>,
}

struct App {
    workspace: PathBuf,
    messages: Vec<UiMessage>,
    assistant_buffer: String,
    input: String,
    suggestions: Vec<Suggestion>,
    suggestion_index: usize,
    status: String,
    running: bool,
    pending: Option<PendingApproval>,
    follow_output: bool,
    scroll_offset: usize,
    max_scroll: usize,
    visible_height: usize,
    debug: bool,
    fps: u16,
    sample_frames: u32,
    fps_started: Instant,
    last_event_batch: usize,
}

enum WorkerCommand {
    Prompt(String),
    Reset,
    Cancel,
    Shutdown,
}

enum WorkerDone {
    Finished(Result<AgentOutput, String>),
    Cancelled,
}

enum LoopEvent {
    Agent(Option<AgentEvent>),
    Terminal(Option<Event>),
    Done(Option<WorkerDone>),
}

enum KeyAction {
    None,
    Submit(String),
    Local(String),
    Cancel,
    Quit,
}

pub async fn run(agent: &Agent, initial_prompt: Option<&str>, debug: bool) -> Result<()> {
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
        let _ = disable_raw_mode();
        return Err(error).context("failed to enter the alternate screen");
    }

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("failed to initialize TUI terminal")?;
    let result = run_loop(&mut terminal, agent, initial_prompt, debug).await;

    disable_raw_mode().context("failed to disable terminal raw mode")?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )
    .context("failed to leave the alternate screen")?;
    terminal
        .show_cursor()
        .context("failed to show terminal cursor")?;
    result
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    agent: &Agent,
    initial_prompt: Option<&str>,
    debug: bool,
) -> Result<()> {
    let mut app = App::new(agent.workspace(), debug);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let worker = tokio::spawn(agent_worker(agent.session(), command_rx, event_tx, done_tx));
    let mut terminal_events = EventStream::new();
    let mut render_tick = tokio::time::interval(Duration::from_millis(33));
    render_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut running = false;

    if let Some(prompt) = initial_prompt.filter(|prompt| !prompt.trim().is_empty()) {
        app.push_user(prompt);
        app.status = "正在运行".to_string();
        app.running = true;
        command_tx
            .send(WorkerCommand::Prompt(prompt.to_string()))
            .map_err(|_| anyhow::anyhow!("agent worker stopped before the initial prompt"))?;
        running = true;
    }

    terminal.draw(|frame| draw(frame, &mut app))?;
    let mut needs_draw = false;

    loop {
        let loop_event = tokio::select! {
            _ = render_tick.tick() => {
                if needs_draw {
                    terminal.draw(|frame| draw(frame, &mut app))?;
                    needs_draw = false;
                }
                continue;
            }
            event = event_rx.recv() => LoopEvent::Agent(event),
            result = done_rx.recv() => LoopEvent::Done(result),
            event = terminal_events.next() => LoopEvent::Terminal(event.transpose().context("failed to read terminal event")?),
        };

        match loop_event {
            LoopEvent::Agent(Some(event)) => {
                app.handle_agent_event(event);
                let mut event_batch = 1;
                while let Ok(event) = event_rx.try_recv() {
                    app.handle_agent_event(event);
                    event_batch += 1;
                }
                app.last_event_batch = event_batch;
                needs_draw = true;
            }
            LoopEvent::Agent(None) => {
                if !running {
                    break;
                }
            }
            LoopEvent::Terminal(Some(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                match app.handle_key(key, running) {
                    KeyAction::None => {}
                    KeyAction::Submit(prompt) => {
                        app.push_user(&prompt);
                        app.status = "正在运行".to_string();
                        app.running = true;
                        command_tx
                            .send(WorkerCommand::Prompt(prompt))
                            .map_err(|_| anyhow::anyhow!("agent worker stopped"))?;
                        running = true;
                    }
                    KeyAction::Local(command) => match command.split_whitespace().next() {
                        Some("/help") => app.push_message(MessageKind::Assistant, help_text()),
                        Some("/clear") => {
                            command_tx
                                .send(WorkerCommand::Reset)
                                .map_err(|_| anyhow::anyhow!("agent worker stopped"))?;
                            app.clear_conversation();
                        }
                        Some("/status") => app.push_message(
                            MessageKind::Info,
                            format!(
                                "状态: {}\n工作区: {}\n消息数: {}",
                                app.status,
                                app.workspace.display(),
                                app.messages.len()
                            ),
                        ),
                        Some("/quit") | Some("/exit") => break,
                        Some(unknown) => app.push_message(
                            MessageKind::Error,
                            format!("未知命令 `{unknown}`，输入 /help 查看可用命令。"),
                        ),
                        None => {}
                    },
                    KeyAction::Cancel => {
                        let _ = command_tx.send(WorkerCommand::Cancel);
                        app.pending = None;
                        app.status = "正在取消".to_string();
                    }
                    KeyAction::Quit => {
                        break;
                    }
                }
                needs_draw = true;
            }
            LoopEvent::Terminal(Some(Event::Mouse(mouse))) => {
                needs_draw |= app.handle_mouse(mouse);
            }
            LoopEvent::Terminal(Some(Event::Resize(_, _))) => needs_draw = true,
            LoopEvent::Terminal(Some(_)) => {}
            LoopEvent::Terminal(None) => break,
            LoopEvent::Done(Some(done)) => {
                running = false;
                app.running = false;
                while let Ok(event) = event_rx.try_recv() {
                    app.handle_agent_event(event);
                }
                app.pending = None;
                match done {
                    WorkerDone::Finished(Ok(answer)) => {
                        app.finish_answer(answer);
                        app.status = "就绪".to_string();
                    }
                    WorkerDone::Finished(Err(error)) => {
                        app.assistant_buffer.clear();
                        app.push_message(MessageKind::Error, error);
                        app.status = "发生错误".to_string();
                    }
                    WorkerDone::Cancelled => {
                        app.assistant_buffer.clear();
                        app.status = "已取消".to_string();
                    }
                }
                needs_draw = true;
            }
            LoopEvent::Done(None) => break,
        }
    }

    let _ = command_tx.send(WorkerCommand::Shutdown);
    worker.abort();
    Ok(())
}

async fn agent_worker(
    session: crate::agent::AgentSession,
    mut commands: mpsc::UnboundedReceiver<WorkerCommand>,
    events: mpsc::UnboundedSender<AgentEvent>,
    done: mpsc::UnboundedSender<WorkerDone>,
) {
    let session = Arc::new(Mutex::new(session));
    let mut task: Option<JoinHandle<Result<AgentOutput>>> = None;
    let mut checkpoint = None;
    loop {
        if let Some(mut handle) = task.take() {
            tokio::select! {
                result = &mut handle => {
                    let result = result
                        .map_err(|error| format!("agent task failed: {error}"))
                        .and_then(|result| result.map_err(|error| format!("{error:#}")));
                    checkpoint = None;
                    let _ = done.send(WorkerDone::Finished(result));
                }
                command = commands.recv() => match command {
                    Some(WorkerCommand::Cancel) => {
                        handle.abort();
                        let _ = handle.await;
                        if let Some(checkpoint) = checkpoint.take() {
                            session.lock().await.rollback_to(checkpoint);
                        }
                        let _ = done.send(WorkerDone::Cancelled);
                    }
                    Some(WorkerCommand::Shutdown) | None => {
                        handle.abort();
                        let _ = handle.await;
                        return;
                    }
                    Some(WorkerCommand::Prompt(_)) | Some(WorkerCommand::Reset) => {
                        task = Some(handle);
                    }
                }
            }
        } else {
            match commands.recv().await {
                Some(WorkerCommand::Prompt(prompt)) => {
                    checkpoint = Some(session.lock().await.checkpoint());
                    let session = Arc::clone(&session);
                    let events = events.clone();
                    task = Some(tokio::spawn(async move {
                        let mut session = session.lock().await;
                        let prompt = session.expand_mentions(&prompt).await;
                        session.run_prompt_with_events(&prompt, events).await
                    }));
                }
                Some(WorkerCommand::Reset) => session.lock().await.reset(),
                Some(WorkerCommand::Shutdown) | None => return,
                Some(WorkerCommand::Cancel) => {}
            }
        }
    }
}

impl App {
    fn new(workspace: &Path, debug: bool) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            messages: Vec::new(),
            assistant_buffer: String::new(),
            input: String::new(),
            suggestions: Vec::new(),
            suggestion_index: 0,
            status: "就绪".to_string(),
            running: false,
            pending: None,
            follow_output: true,
            scroll_offset: 0,
            max_scroll: 0,
            visible_height: 0,
            debug,
            fps: 0,
            sample_frames: 0,
            fps_started: Instant::now(),
            last_event_batch: 0,
        }
    }

    fn record_frame(&mut self) {
        if !self.debug {
            return;
        }
        self.sample_frames += 1;
        let elapsed = self.fps_started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            self.fps = (f64::from(self.sample_frames) / elapsed.as_secs_f64()).round() as u16;
            self.sample_frames = 0;
            self.fps_started = Instant::now();
        }
    }

    fn push_user(&mut self, prompt: &str) {
        self.follow_output = true;
        self.push_message(MessageKind::User, prompt.to_string());
    }

    fn push_message(&mut self, kind: MessageKind, text: String) {
        self.messages.push(UiMessage {
            kind,
            text,
            tool_id: None,
        });
    }

    fn push_tool_call(&mut self, id: &str, name: &str, arguments: &str, action: &str) {
        self.messages.push(UiMessage {
            kind: MessageKind::ToolCall,
            text: format!("> {name} ({action})\n参数: {}", compact(arguments, 1200)),
            tool_id: Some(id.to_string()),
        });
    }

    fn finish_tool(&mut self, id: &str, name: &str, output: &str, success: bool) {
        let marker = if success { "✓" } else { "x" };
        let kind = MessageKind::ToolResult { success };
        if let Some(message) = self
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.tool_id.as_deref() == Some(id))
        {
            let arguments = message
                .text
                .lines()
                .find(|line| line.starts_with("参数:"))
                .unwrap_or("参数: 未知")
                .to_string();
            message.kind = kind;
            message.text = format!("{marker} {name}\n{arguments}\n{}", compact(output, 5000));
        } else {
            self.messages.push(UiMessage {
                kind,
                text: format!("{marker} {name}\n{}", compact(output, 5000)),
                tool_id: Some(id.to_string()),
            });
        }
    }

    fn clear_conversation(&mut self) {
        self.messages.clear();
        self.assistant_buffer.clear();
        self.input.clear();
        self.pending = None;
        self.status = "已清空会话".to_string();
        self.follow_output = true;
        self.refresh_suggestions();
    }

    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::StepStarted { step } => {
                self.status = format!("模型步骤 {step}");
            }
            AgentEvent::TextDelta(delta) => {
                self.assistant_buffer.push_str(&delta);
                self.status = "生成中".to_string();
            }
            AgentEvent::AssistantTurnDone { has_tool_calls } => {
                self.commit_assistant();
                self.status = if has_tool_calls {
                    "准备执行工具".to_string()
                } else {
                    "整理结果".to_string()
                };
            }
            AgentEvent::ToolCallStarted {
                id,
                name,
                arguments,
                mutating,
            } => {
                let action = if mutating { "写入" } else { "读取" };
                self.push_tool_call(&id, &name, &arguments, action);
                self.status = format!("执行 {name}");
            }
            AgentEvent::ApprovalRequested {
                id: _id,
                name,
                arguments,
                response,
            } => {
                self.pending = Some(PendingApproval {
                    name,
                    arguments,
                    response,
                });
                self.status = "等待审批".to_string();
            }
            AgentEvent::ToolResult {
                id,
                name,
                output,
                success,
            } => {
                let marker = if success { "完成" } else { "失败" };
                self.finish_tool(&id, &name, &output, success);
                self.status = format!("工具 {marker}");
            }
        }
    }

    fn finish_answer(&mut self, answer: AgentOutput) {
        if !answer.streamed && !answer.text.is_empty() && self.assistant_buffer.is_empty() {
            self.push_message(MessageKind::Assistant, answer.text);
        } else {
            self.commit_assistant();
        }
    }

    fn commit_assistant(&mut self) {
        if !self.assistant_buffer.is_empty() {
            let text = std::mem::take(&mut self.assistant_buffer);
            self.push_message(MessageKind::Assistant, text);
        }
    }

    fn handle_key(&mut self, key: KeyEvent, running: bool) -> KeyAction {
        if self.pending.is_some() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.respond_approval(true);
                    KeyAction::None
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('c')
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        || matches!(
                            key.code,
                            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc
                        ) =>
                {
                    self.respond_approval(false);
                    KeyAction::None
                }
                _ => KeyAction::None,
            };
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') => {
                    if running {
                        KeyAction::Cancel
                    } else {
                        KeyAction::Quit
                    }
                }
                KeyCode::Char('d') if !running => KeyAction::Quit,
                KeyCode::Char('u') if !running => {
                    self.input.clear();
                    KeyAction::None
                }
                _ => KeyAction::None,
            };
        }

        if key.code == KeyCode::Esc {
            return if running {
                KeyAction::Cancel
            } else {
                self.input.clear();
                KeyAction::None
            };
        }

        match key.code {
            KeyCode::PageUp => {
                self.scroll_page_up();
                return KeyAction::None;
            }
            KeyCode::PageDown => {
                self.scroll_page_down();
                return KeyAction::None;
            }
            KeyCode::Home => {
                self.scroll_home();
                return KeyAction::None;
            }
            KeyCode::End => {
                self.scroll_end();
                return KeyAction::None;
            }
            KeyCode::Up if self.suggestions.is_empty() => {
                self.scroll_up(1);
                return KeyAction::None;
            }
            KeyCode::Down if self.suggestions.is_empty() => {
                self.scroll_down(1);
                return KeyAction::None;
            }
            _ => {}
        }

        if running {
            return KeyAction::None;
        }

        match key.code {
            KeyCode::Up => {
                if !self.suggestions.is_empty() {
                    self.suggestion_index = self.suggestion_index.saturating_sub(1);
                }
                KeyAction::None
            }
            KeyCode::Down => {
                if !self.suggestions.is_empty() {
                    self.suggestion_index =
                        (self.suggestion_index + 1).min(self.suggestions.len().saturating_sub(1));
                }
                KeyAction::None
            }
            KeyCode::Tab => {
                self.accept_suggestion();
                KeyAction::None
            }
            KeyCode::Enter => {
                if self.should_accept_suggestion_on_enter() {
                    self.accept_suggestion();
                    return KeyAction::None;
                }
                let prompt = std::mem::take(&mut self.input);
                self.refresh_suggestions();
                if prompt.trim().is_empty() {
                    KeyAction::None
                } else if matches!(prompt.trim(), ":q" | ":quit" | ":exit") {
                    KeyAction::Quit
                } else if prompt.trim_start().starts_with('/') {
                    KeyAction::Local(prompt.trim().to_string())
                } else {
                    KeyAction::Submit(prompt)
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
                self.refresh_suggestions();
                KeyAction::None
            }
            KeyCode::Char(character) => {
                self.input.push(character);
                self.refresh_suggestions();
                KeyAction::None
            }
            _ => KeyAction::None,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match event.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_up(3);
                true
            }
            MouseEventKind::ScrollDown => {
                self.scroll_down(3);
                true
            }
            _ => false,
        }
    }

    fn scroll_up(&mut self, amount: usize) {
        if self.max_scroll == 0 {
            return;
        }
        self.follow_output = false;
        self.scroll_offset = self
            .scroll_offset
            .min(self.max_scroll)
            .saturating_sub(amount);
    }

    fn scroll_down(&mut self, amount: usize) {
        if self.max_scroll == 0 {
            return;
        }
        let next = self
            .scroll_offset
            .min(self.max_scroll)
            .saturating_add(amount)
            .min(self.max_scroll);
        if next == self.max_scroll {
            self.scroll_end();
        } else {
            self.follow_output = false;
            self.scroll_offset = next;
        }
    }

    fn scroll_page_up(&mut self) {
        self.scroll_up(self.visible_height.saturating_sub(1).max(1));
    }

    fn scroll_page_down(&mut self) {
        self.scroll_down(self.visible_height.saturating_sub(1).max(1));
    }

    fn scroll_home(&mut self) {
        if self.max_scroll > 0 {
            self.follow_output = false;
        }
        self.scroll_offset = 0;
    }

    fn scroll_end(&mut self) {
        self.follow_output = true;
        self.scroll_offset = self.max_scroll;
    }

    fn current_token_start(&self) -> usize {
        self.input
            .char_indices()
            .rev()
            .find(|(_, character)| character.is_whitespace())
            .map_or(0, |(index, character)| index + character.len_utf8())
    }

    fn current_token(&self) -> &str {
        &self.input[self.current_token_start()..]
    }

    fn refresh_suggestions(&mut self) {
        self.suggestions.clear();
        self.suggestion_index = 0;
        let token = self.current_token().to_string();
        if token.starts_with('/') && !token[1..].contains('/') {
            for (command, detail) in [
                ("/help", "显示帮助"),
                ("/clear", "清空并重置会话"),
                ("/status", "显示当前状态"),
                ("/quit", "退出 TUI"),
            ] {
                if command.starts_with(&token) {
                    self.suggestions.push(Suggestion {
                        insertion: format!("{command} "),
                        label: command.to_string(),
                        detail: detail.to_string(),
                    });
                }
            }
            return;
        }
        if !token.starts_with('@') {
            return;
        }

        let fragment = &token[1..];
        if fragment.contains('@') {
            return;
        }
        let (directory, prefix) = fragment
            .rsplit_once('/')
            .map_or(("", fragment), |(directory, prefix)| (directory, prefix));
        let directory_path = if directory.is_empty() {
            self.workspace.clone()
        } else {
            self.workspace.join(directory)
        };
        let Ok(entries) = fs::read_dir(directory_path) else {
            return;
        };
        let mut suggestions = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with(prefix) {
                    return None;
                }
                let is_directory = entry.file_type().ok()?.is_dir();
                let relative = if directory.is_empty() {
                    name
                } else {
                    format!("{directory}/{name}")
                };
                let label = format!("@{relative}");
                Some(Suggestion {
                    insertion: if is_directory {
                        format!("{label}/")
                    } else {
                        format!("{label} ")
                    },
                    label,
                    detail: if is_directory {
                        "目录".to_string()
                    } else {
                        "文件".to_string()
                    },
                })
            })
            .collect::<Vec<_>>();
        suggestions.sort_by(|left, right| left.label.cmp(&right.label));
        suggestions.truncate(8);
        self.suggestions = suggestions;
    }

    fn should_accept_suggestion_on_enter(&self) -> bool {
        let Some(suggestion) = self.suggestions.get(self.suggestion_index) else {
            return false;
        };
        let token = self.current_token();
        if token.starts_with('/') {
            !["/help", "/clear", "/status", "/quit"].contains(&token)
        } else {
            suggestion.label != token
        }
    }

    fn accept_suggestion(&mut self) {
        let Some(suggestion) = self.suggestions.get(self.suggestion_index) else {
            return;
        };
        let insertion = suggestion.insertion.clone();
        let token_start = self.current_token_start();
        self.input.replace_range(token_start.., &insertion);
        self.refresh_suggestions();
    }

    fn respond_approval(&mut self, approved: bool) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.response.send(approved);
            self.status = if approved {
                "已批准，继续执行".to_string()
            } else {
                "已拒绝工具调用".to_string()
            };
        }
    }

    fn lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for message in &self.messages {
            let (label, style) = match message.kind {
                MessageKind::User => (
                    "YOU",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                MessageKind::Assistant => (
                    "APEX",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                MessageKind::Info => ("INFO", muted_style()),
                MessageKind::ToolCall => (
                    "TOOL",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                MessageKind::ToolResult { success: true } => (
                    "TOOL",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                MessageKind::ToolResult { success: false } => (
                    "TOOL",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                MessageKind::Error => (
                    "ERR",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{label} "), style),
                Span::styled("·", Style::default().fg(Color::DarkGray)),
            ]));
            for line in message.text.lines() {
                lines.push(Line::from(Span::styled(
                    format!("  {line}"),
                    Style::default().fg(Color::Gray),
                )));
            }
            lines.push(Line::from(""));
        }
        if !self.assistant_buffer.is_empty() {
            lines.push(Line::from(Span::styled(
                "APEX ·",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )));
            for line in self.assistant_buffer.lines() {
                lines.push(Line::from(Span::styled(
                    format!("  {line}"),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "Ready  ·  Enter 发送任务  ·  /help 查看命令",
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines
    }
}

fn canvas_style() -> Style {
    Style::default()
}

fn muted_style() -> Style {
    Style::default().fg(Color::Rgb(120, 130, 142))
}

fn body_style() -> Style {
    Style::default().fg(Color::Rgb(215, 220, 228))
}

fn draw(frame: &mut Frame<'_>, app: &mut App) {
    app.record_frame();
    frame.render_widget(Block::default().style(canvas_style()), frame.area());
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "ApexCode",
            Style::default()
                .fg(Color::Rgb(245, 190, 70))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ·  ", muted_style()),
        Span::styled(compact_path(&app.workspace), muted_style()),
    ]))
    .style(canvas_style());
    frame.render_widget(header, layout[0]);

    let lines = app.lines();
    let content_height = wrapped_line_count(&lines, layout[1].width);
    let log = Paragraph::new(Text::from(lines))
        .style(body_style())
        .wrap(Wrap { trim: false });
    app.visible_height = layout[1].height as usize;
    app.max_scroll = content_height.saturating_sub(app.visible_height);
    if app.follow_output {
        app.scroll_offset = app.max_scroll;
    }
    let scroll = app.scroll_offset.min(app.max_scroll).min(u16::MAX as usize) as u16;
    let log = log.scroll((scroll, 0));
    frame.render_widget(log, layout[1]);

    let input_title = if app.pending.is_some() {
        " Approval · Y/N "
    } else if app.status == "正在运行" || !app.assistant_buffer.is_empty() {
        " Working "
    } else {
        " Prompt "
    };
    let input_text = if let Some(pending) = &app.pending {
        format!("{}\n{}", pending.name, compact(&pending.arguments, 180))
    } else {
        app.input.clone()
    };
    let input = Paragraph::new(input_text)
        .style(body_style())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Rgb(75, 85, 98)))
                .title(Span::styled(input_title, muted_style())),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(input, layout[2]);

    if !app.suggestions.is_empty() {
        draw_suggestions(frame, app, layout[2]);
    }

    if !app.running && app.pending.is_none() {
        let max_x = layout[2].x + layout[2].width.saturating_sub(2);
        let cursor_x = (layout[2].x + 1 + app.input.chars().count() as u16).min(max_x);
        frame.set_cursor_position((cursor_x, layout[2].y + 1));
    }

    let footer_hint = if app.debug {
        format!("  ·  DEBUG FPS {}  批次 {}", app.fps, app.last_event_batch)
    } else {
        "  ·  Enter 发送  ·  ↑↓ 滚动/选择  ·  PgUp/PgDn 翻页  ·  End 回底".to_string()
    };
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(&app.status, Style::default().fg(Color::Rgb(120, 205, 145))),
        Span::styled(footer_hint, muted_style()),
    ]))
    .style(canvas_style());
    frame.render_widget(footer, layout[3]);

    if let Some(pending) = &app.pending {
        draw_approval(frame, pending);
    }
}

fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    let width = usize::from(width.max(1));
    lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(width))
        .sum()
}

fn compact_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    let max_chars = 64;
    if value.chars().count() <= max_chars {
        value.into_owned()
    } else {
        let tail = value.chars().rev().take(max_chars - 4).collect::<Vec<_>>();
        format!("...{}", tail.into_iter().rev().collect::<String>())
    }
}

fn draw_suggestions(frame: &mut Frame<'_>, app: &App, input_area: Rect) {
    let visible = app.suggestions.len().min(8);
    let height = (visible + 2) as u16;
    let width = input_area.width.saturating_sub(2).min(64);
    let area = Rect::new(
        input_area.x.saturating_add(1),
        input_area.y.saturating_sub(height),
        width,
        height,
    );
    let lines = app
        .suggestions
        .iter()
        .take(visible)
        .enumerate()
        .map(|(index, suggestion)| {
            let marker = if index == app.suggestion_index {
                "> "
            } else {
                "  "
            };
            let style = if index == app.suggestion_index {
                Style::default()
                    .fg(Color::Rgb(92, 190, 210))
                    .add_modifier(Modifier::BOLD)
            } else {
                body_style()
            };
            Line::from(Span::styled(
                format!("{marker}{:<36} {}", suggestion.label, suggestion.detail),
                style,
            ))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .style(body_style())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Rgb(75, 85, 98)))
                    .title(Span::styled(" Suggestions ", muted_style())),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_approval(frame: &mut Frame<'_>, pending: &PendingApproval) {
    let area = centered_rect(76, 40, frame.area());
    frame.render_widget(Clear, area);
    let text = format!(
        "工具 `{}` 请求修改工作区文件或执行命令。\n\n参数:\n{}\n\n按 Y 允许，N 拒绝",
        pending.name,
        compact(&pending.arguments, 1800)
    );
    let popup = Paragraph::new(text)
        .style(body_style())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Rgb(245, 190, 70)))
                .title(Span::styled(
                    " Tool approval ",
                    Style::default().fg(Color::Rgb(245, 190, 70)),
                )),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(popup, area);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn help_text() -> String {
    "可用命令:\n  /help    显示帮助\n  /clear   清空当前会话\n  /status  显示当前状态\n  /quit    退出 TUI\n\n文件引用:\n  输入 @path 并按 Tab 补全，发送时会把文件内容附加到当前任务。"
        .to_string()
}

fn compact(text: &str, max_chars: usize) -> String {
    let mut result = text.chars().take(max_chars).collect::<String>();
    if text.chars().count() > max_chars {
        result.push_str("...");
    }
    result
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{App, MessageKind};
    use crate::agent::AgentEvent;
    use crate::agent::AgentOutput;
    use std::path::Path;

    #[test]
    fn slash_input_opens_local_command_candidates() {
        let mut app = App::new(Path::new("."), false);
        app.input = "/".to_string();
        app.refresh_suggestions();

        assert_eq!(app.suggestions[0].label, "/help");
        assert_eq!(app.suggestions.len(), 4);
    }

    #[test]
    fn at_input_finds_workspace_file_candidates() {
        let mut app = App::new(Path::new(env!("CARGO_MANIFEST_DIR")), false);
        app.input = "@README".to_string();
        app.refresh_suggestions();

        assert!(
            app.suggestions
                .iter()
                .any(|item| item.label == "@README.md")
        );
    }

    #[test]
    fn page_scroll_pauses_and_resumes_output_following() {
        let mut app = App::new(Path::new("."), false);
        app.follow_output = true;
        app.scroll_offset = 40;
        app.max_scroll = 40;
        app.visible_height = 10;

        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), true);
        assert!(!app.follow_output);
        assert_eq!(app.scroll_offset, 31);

        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), true);
        assert!(app.follow_output);
        assert_eq!(app.scroll_offset, 40);
    }

    #[test]
    fn tool_result_updates_the_matching_tool_call() {
        let mut app = App::new(Path::new("."), false);
        app.handle_agent_event(AgentEvent::ToolCallStarted {
            id: "call-1".to_string(),
            name: "list_dir".to_string(),
            arguments: r#"{"path":"."}"#.to_string(),
            mutating: false,
        });
        app.handle_agent_event(AgentEvent::ToolCallStarted {
            id: "call-2".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"README.md"}"#.to_string(),
            mutating: false,
        });
        app.handle_agent_event(AgentEvent::ToolResult {
            id: "call-1".to_string(),
            name: "list_dir".to_string(),
            output: "src/".to_string(),
            success: true,
        });

        assert_eq!(app.messages.len(), 2);
        assert!(matches!(
            app.messages[0].kind,
            MessageKind::ToolResult { success: true }
        ));
        assert!(matches!(app.messages[1].kind, MessageKind::ToolCall));
        assert!(app.messages[0].text.contains("✓ list_dir"));
        assert!(app.messages[0].text.contains("参数:"));
    }

    #[test]
    fn streamed_answer_is_not_added_twice_when_task_finishes() {
        let mut app = App::new(Path::new("."), false);
        app.assistant_buffer = "你好".to_string();
        app.handle_agent_event(AgentEvent::AssistantTurnDone {
            has_tool_calls: false,
        });
        app.finish_answer(AgentOutput {
            text: "你好".to_string(),
            streamed: true,
        });

        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].text, "你好");
    }
}
