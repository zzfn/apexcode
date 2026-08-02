use crate::langfuse;
use crate::langfuse::LangfuseClient;
use crate::model::{
    ChatMessage, FunctionCall, ModelClient, ModelEvent, ModelStream, TokenUsage, ToolCall,
};
use crate::tools::{ToolRegistry, ToolRisk};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc, oneshot};

const SYSTEM_PROMPT: &str = r#"You are ApexCode, a careful terminal coding agent.

Work only inside the provided workspace. Inspect files before editing them. Use
search and read tools for repository facts instead of guessing. Prefer
apply_patch for focused edits; use write_file only when replacing or creating a
complete file is necessary. Keep changes focused, inspect git diff after edits,
and verify changes with tests or targeted commands when appropriate.

Do not claim an action succeeded unless a tool result confirms it. After you
have enough evidence, stop calling tools and provide the final answer. Never
repeat an identical tool call just to continue the loop."#;

const REPEATED_CALL_LIMIT: usize = 3;
const MAX_MENTION_FILES: usize = 8;
const MAX_MENTION_CONTEXT_CHARS: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    Prompt,
    Auto,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOutput {
    pub text: String,
    pub streamed: bool,
}

#[derive(Debug)]
pub enum AgentEvent {
    StepStarted {
        step: usize,
    },
    TextDelta(String),
    AssistantTurnDone {
        has_tool_calls: bool,
    },
    ToolCallStarted {
        id: String,
        name: String,
        arguments: String,
        mutating: bool,
    },
    ApprovalRequested {
        id: String,
        name: String,
        arguments: String,
        response: oneshot::Sender<bool>,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        success: bool,
    },
}

#[derive(Clone)]
pub struct Agent {
    model: ModelClient,
    tools: ToolRegistry,
    approval: ApprovalMode,
    max_steps: Option<usize>,
    file_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    observability: Option<Arc<LangfuseClient>>,
}

pub struct AgentSession {
    agent: Agent,
    messages: Vec<ChatMessage>,
    session_id: String,
}

impl Agent {
    pub fn new(
        model: ModelClient,
        tools: ToolRegistry,
        approval: ApprovalMode,
        max_steps: Option<usize>,
    ) -> Self {
        Self {
            model,
            tools,
            approval,
            max_steps,
            file_locks: Arc::new(Mutex::new(HashMap::new())),
            observability: None,
        }
    }

    /// Attaches an optional Langfuse ingestion client for observability.
    pub fn with_observability(mut self, observability: Option<Arc<LangfuseClient>>) -> Self {
        self.observability = observability;
        self
    }

    pub fn session(&self) -> AgentSession {
        AgentSession {
            agent: self.clone(),
            messages: vec![ChatMessage::system(format!(
                "{SYSTEM_PROMPT}\n\nWorkspace: {}",
                self.tools.workspace().display()
            ))],
            session_id: langfuse::new_id(),
        }
    }

    pub fn workspace(&self) -> &Path {
        self.tools.workspace()
    }

    pub async fn run(&self, prompt: &str) -> Result<AgentOutput> {
        self.session().run_prompt(prompt).await
    }
}

impl AgentSession {
    pub fn checkpoint(&self) -> usize {
        self.messages.len()
    }

    pub fn rollback_to(&mut self, checkpoint: usize) {
        self.messages.truncate(checkpoint);
    }

    pub fn reset(&mut self) {
        self.messages.truncate(1);
    }

    pub async fn expand_mentions(&self, prompt: &str) -> String {
        let mut context = String::new();
        for path in mentioned_paths(prompt).into_iter().take(MAX_MENTION_FILES) {
            let arguments = json!({"path": path}).to_string();
            let Ok(content) = self.agent.tools.execute("read_file", &arguments).await else {
                continue;
            };
            let section = format!("\n\n--- {path} ---\n{content}");
            if context.chars().count() + section.chars().count() > MAX_MENTION_CONTEXT_CHARS {
                let remaining = MAX_MENTION_CONTEXT_CHARS.saturating_sub(context.chars().count());
                context.push_str(&section.chars().take(remaining).collect::<String>());
                context.push_str("\n[mention context truncated]");
                break;
            }
            context.push_str(&section);
        }
        if context.is_empty() {
            prompt.to_string()
        } else {
            format!(
                "{prompt}\n\nThe user explicitly referenced these workspace files. Use this content as context:\n{context}"
            )
        }
    }

    pub async fn run_prompt(&mut self, prompt: &str) -> Result<AgentOutput> {
        self.run_prompt_with_sender(prompt, None).await
    }

    pub async fn run_prompt_with_events(
        &mut self,
        prompt: &str,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<AgentOutput> {
        self.run_prompt_with_sender(prompt, Some(&events)).await
    }

    async fn run_prompt_with_sender(
        &mut self,
        prompt: &str,
        events: Option<&mpsc::UnboundedSender<AgentEvent>>,
    ) -> Result<AgentOutput> {
        if prompt.trim().is_empty() {
            bail!("prompt cannot be empty");
        }
        self.messages.push(ChatMessage::user(prompt));
        let mut tool_call_counts: HashMap<String, usize> = HashMap::new();

        let trace_id = self
            .agent
            .observability
            .as_ref()
            .map(|_| langfuse::new_id());
        let session_id = self.session_id.clone();
        if let Some(trace_id) = &trace_id {
            self.agent
                .observe(vec![langfuse::trace_create(
                    trace_id,
                    "apexcode-run",
                    Some(&session_id),
                    json!(prompt),
                )])
                .await;
        }

        let mut step = 0;
        loop {
            step += 1;
            if let Some(max_steps) = self.agent.max_steps
                && step > max_steps
            {
                bail!("reached maximum agent steps ({max_steps})");
            }
            send_event(events, AgentEvent::StepStarted { step });
            tracing::info!(step, max_steps = ?self.agent.max_steps, "model step");

            let generation_id = self
                .agent
                .observability
                .as_ref()
                .map(|_| langfuse::new_id());
            if let (Some(trace_id), Some(generation_id)) = (&trace_id, &generation_id) {
                let input = serde_json::to_value(&self.messages).unwrap_or(Value::Null);
                self.agent
                    .observe(vec![langfuse::generation_create(
                        trace_id,
                        generation_id,
                        self.agent.model.model_name(),
                        input,
                    )])
                    .await;
            }

            let stream = self
                .agent
                .model
                .complete_stream(self.messages.clone(), self.agent.tools.api_tools())
                .await
                .with_context(|| format!("model step {step} failed"))?;
            let (assistant, streamed, usage) = self
                .agent
                .consume_stream(stream, step, events)
                .await
                .with_context(|| format!("model stream step {step} failed"))?;
            if let (Some(trace_id), Some(generation_id)) = (&trace_id, &generation_id) {
                let output = serde_json::to_value(&assistant).unwrap_or(Value::Null);
                self.agent
                    .observe(vec![langfuse::generation_update(
                        trace_id,
                        generation_id,
                        output,
                        usage.as_ref(),
                    )])
                    .await;
            }
            let tool_calls = assistant.tool_calls.clone();
            let text = assistant.content.clone().unwrap_or_default();
            send_event(
                events,
                AgentEvent::AssistantTurnDone {
                    has_tool_calls: !tool_calls.is_empty(),
                },
            );

            if tool_calls.is_empty() {
                if let Some(trace_id) = &trace_id {
                    self.agent
                        .observe(vec![langfuse::trace_update(trace_id, json!(text))])
                        .await;
                }
                return Ok(AgentOutput { text, streamed });
            }
            if streamed && events.is_none() {
                println!();
            }
            self.messages.push(assistant);

            let mut results: Vec<Option<(String, String)>> =
                (0..tool_calls.len()).map(|_| None).collect();
            let mut runnable = Vec::new();
            for (index, call) in tool_calls.into_iter().enumerate() {
                let signature = format!("{}:{}", call.function.name, call.function.arguments);
                let call_count = tool_call_counts.entry(signature).or_default();
                *call_count += 1;
                if *call_count >= REPEATED_CALL_LIMIT {
                    tracing::warn!(
                        tool = %call.function.name,
                        repeat_count = *call_count,
                        "blocking repeated identical tool call"
                    );
                    let content = "This exact tool call has already been executed repeatedly. Do not call it again; use the existing observations and provide a final answer.".to_string();
                    send_event(
                        events,
                        AgentEvent::ToolCallStarted {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            arguments: call.function.arguments.clone(),
                            mutating: false,
                        },
                    );
                    self.agent
                        .observe_span(&trace_id, &generation_id, &call, &content, false)
                        .await;
                    send_event(
                        events,
                        AgentEvent::ToolResult {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            output: content.clone(),
                            success: false,
                        },
                    );
                    results[index] = Some((call.id, content));
                    continue;
                }
                send_event(
                    events,
                    AgentEvent::ToolCallStarted {
                        id: call.id.clone(),
                        name: call.function.name.clone(),
                        arguments: call.function.arguments.clone(),
                        mutating: self.agent.tools.risk(&call.function.name)
                            == Some(ToolRisk::Mutating),
                    },
                );
                if let Err(error) = self.agent.prepare_tool(&call, events).await {
                    let content = format!("tool error: {error:#}");
                    self.agent
                        .observe_span(&trace_id, &generation_id, &call, &content, false)
                        .await;
                    send_event(
                        events,
                        AgentEvent::ToolResult {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            output: content.clone(),
                            success: false,
                        },
                    );
                    results[index] = Some((call.id, content));
                } else {
                    runnable.push((index, call));
                }
            }

            let agent = &self.agent;
            let trace_id_owned = trace_id.clone();
            let generation_id_owned = generation_id.clone();
            let executed = join_all(runnable.into_iter().map(move |(index, call)| {
                let agent = agent;
                let trace_id = trace_id_owned.clone();
                let generation_id = generation_id_owned.clone();
                async move {
                    let call_id = call.id.clone();
                    let name = call.function.name.clone();
                    let span_id = langfuse::new_id();
                    if let (Some(trace_id), Some(generation_id)) = (&trace_id, &generation_id) {
                        agent
                            .observe(vec![langfuse::span_create(
                                trace_id,
                                &span_id,
                                Some(generation_id),
                                &name,
                                json!(call.function.arguments),
                            )])
                            .await;
                    }
                    let result = agent.run_approved_tool(&call).await;
                    let content = match result {
                        Ok(output) => output,
                        Err(error) => format!("tool error: {error:#}"),
                    };
                    let success = !content.starts_with("tool error:");
                    if let (Some(trace_id), _) = (&trace_id, &generation_id) {
                        let level = if success { "DEFAULT" } else { "ERROR" };
                        agent
                            .observe(vec![langfuse::span_update(
                                trace_id,
                                &span_id,
                                json!(content),
                                level,
                            )])
                            .await;
                    }
                    (index, call_id, name, content, success)
                }
            }))
            .await;
            for (index, call_id, name, content, success) in executed {
                send_event(
                    events,
                    AgentEvent::ToolResult {
                        id: call_id.clone(),
                        name,
                        output: content.clone(),
                        success,
                    },
                );
                results[index] = Some((call_id, content));
            }
            for (call_id, content) in results.into_iter().flatten() {
                self.messages
                    .push(ChatMessage::tool_result(call_id, content));
            }
        }
    }
}

fn mentioned_paths(prompt: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for token in prompt.split_whitespace() {
        let Some(raw_path) = token.strip_prefix('@') else {
            continue;
        };
        let path = raw_path.trim_end_matches(|character: char| ",.;:!?)]}".contains(character));
        if path.is_empty() || path.contains('@') || paths.iter().any(|item| item == path) {
            continue;
        }
        paths.push(path.to_string());
    }
    paths
}

fn send_event(events: Option<&mpsc::UnboundedSender<AgentEvent>>, event: AgentEvent) {
    if let Some(events) = events {
        let _ = events.send(event);
    }
}

impl Agent {
    async fn consume_stream(
        &self,
        mut stream: ModelStream,
        step: usize,
        events: Option<&mpsc::UnboundedSender<AgentEvent>>,
    ) -> Result<(ChatMessage, bool, Option<TokenUsage>)> {
        #[derive(Default)]
        struct PartialToolCall {
            id: String,
            name: String,
            arguments: String,
        }

        let mut content = String::new();
        let mut tool_calls: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
        let mut usage: Option<TokenUsage> = None;
        while let Some(event) = stream.next().await {
            match event.context("model stream failed")? {
                ModelEvent::TextDelta(delta) => {
                    if events.is_some() {
                        send_event(events, AgentEvent::TextDelta(delta.clone()));
                    } else {
                        print!("{delta}");
                        io::stdout().flush()?;
                    }
                    content.push_str(&delta);
                }
                ModelEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    let partial = tool_calls.entry(index).or_default();
                    if let Some(id) = id {
                        partial.id = id;
                    }
                    if let Some(name) = name {
                        partial.name.push_str(&name);
                    }
                    if let Some(arguments) = arguments {
                        partial.arguments.push_str(&arguments);
                    }
                }
                ModelEvent::Usage(received) => usage = Some(received),
                ModelEvent::Done => break,
            }
        }

        let tool_calls = tool_calls
            .into_iter()
            .enumerate()
            .map(|(fallback_index, (_, partial))| {
                let id = if partial.id.is_empty() {
                    format!("stream-call-{step}-{fallback_index}")
                } else {
                    partial.id
                };
                if partial.name.is_empty() {
                    bail!("streamed tool call {id} has no function name");
                }
                Ok(ToolCall {
                    id,
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: partial.name,
                        arguments: if partial.arguments.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            partial.arguments
                        },
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let streamed = !content.is_empty();
        let message_content = streamed.then_some(content);
        Ok((
            ChatMessage {
                role: "assistant".to_string(),
                content: message_content,
                tool_calls,
                tool_call_id: None,
            },
            streamed,
            usage,
        ))
    }

    /// Sends a batch of Langfuse events, swallowing and logging failures.
    async fn observe(&self, events: Vec<Value>) {
        if let Some(observability) = &self.observability
            && let Err(error) = observability.ingest(events).await
        {
            tracing::warn!(%error, "failed to send langfuse events");
        }
    }

    /// Records a rejected or failed tool call as an error span.
    async fn observe_span(
        &self,
        trace_id: &Option<String>,
        generation_id: &Option<String>,
        call: &ToolCall,
        output: &str,
        success: bool,
    ) {
        if let (Some(trace_id), Some(generation_id)) = (trace_id, generation_id) {
            let span_id = langfuse::new_id();
            let level = if success { "DEFAULT" } else { "ERROR" };
            self.observe(vec![
                langfuse::span_create(
                    trace_id,
                    &span_id,
                    Some(generation_id),
                    &call.function.name,
                    json!(call.function.arguments),
                ),
                langfuse::span_update(trace_id, &span_id, json!(output), level),
            ])
            .await;
        }
    }

    async fn prepare_tool(
        &self,
        call: &ToolCall,
        events: Option<&mpsc::UnboundedSender<AgentEvent>>,
    ) -> Result<()> {
        let risk = self
            .tools
            .risk(&call.function.name)
            .with_context(|| format!("unknown tool: {}", call.function.name))?;
        if risk == ToolRisk::Mutating {
            let approved = match events {
                Some(events) => {
                    self.approve_with_events(
                        &call.id,
                        &call.function.name,
                        &call.function.arguments,
                        events,
                    )
                    .await?
                }
                None => self.approve(&call.id, &call.function.name, &call.function.arguments)?,
            };
            if !approved {
                bail!("tool call denied by policy");
            }
        }
        Ok(())
    }

    async fn approve_with_events(
        &self,
        call_id: &str,
        name: &str,
        arguments: &str,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<bool> {
        match self.approval {
            ApprovalMode::Auto => Ok(true),
            ApprovalMode::Deny => Ok(false),
            ApprovalMode::Prompt => {
                let (response, answer) = oneshot::channel();
                events
                    .send(AgentEvent::ApprovalRequested {
                        id: call_id.to_string(),
                        name: name.to_string(),
                        arguments: arguments.to_string(),
                        response,
                    })
                    .map_err(|_| {
                        anyhow::anyhow!("TUI event loop closed while awaiting approval")
                    })?;
                answer.await.context("TUI approval request was cancelled")
            }
        }
    }

    async fn run_approved_tool(&self, call: &ToolCall) -> Result<String> {
        tracing::info!(tool = %call.function.name, call_id = %call.id, "executing tool");
        if let Some(lock) = self.mutation_lock(call).await {
            let _guard = lock.lock().await;
            self.tools
                .execute(&call.function.name, &call.function.arguments)
                .await
        } else {
            self.tools
                .execute(&call.function.name, &call.function.arguments)
                .await
        }
    }

    async fn mutation_lock(&self, call: &ToolCall) -> Option<Arc<Mutex<()>>> {
        if self.tools.risk(&call.function.name) != Some(ToolRisk::Mutating) {
            return None;
        }
        let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
        let path = ["file_path", "path", "target_file"]
            .into_iter()
            .find_map(|key| args.get(key).and_then(Value::as_str))?;
        let key = self
            .tools
            .workspace()
            .join(path)
            .to_string_lossy()
            .into_owned();
        let mut locks = self.file_locks.lock().await;
        Some(
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone(),
        )
    }

    fn approve(&self, call_id: &str, name: &str, arguments: &str) -> Result<bool> {
        match self.approval {
            ApprovalMode::Auto => Ok(true),
            ApprovalMode::Deny => Ok(false),
            ApprovalMode::Prompt => {
                print!(
                    "\nApprove mutating tool `{name}` ({call_id})?\nArguments: {arguments}\n[y/N] "
                );
                io::stdout().flush()?;
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                Ok(matches!(
                    answer.trim().to_ascii_lowercase().as_str(),
                    "y" | "yes"
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mentioned_paths;

    #[test]
    fn extracts_workspace_file_mentions_without_duplicates() {
        assert_eq!(
            mentioned_paths("inspect @src/main.rs, then compare @README.md. and @src/main.rs"),
            vec!["src/main.rs", "README.md"]
        );
    }

    #[test]
    fn ignores_empty_and_nested_at_tokens() {
        assert_eq!(
            mentioned_paths("email @ @user/@name @src/lib.rs"),
            vec!["src/lib.rs"]
        );
    }
}
