use anyhow::{Context, Result, bail};
use apexcode::agent::{Agent, AgentOutput, AgentSession, ApprovalMode};
use apexcode::config::{ProviderConfig, chat_completions_endpoint, load_grok_config};
use apexcode::langfuse::LangfuseClient;
use apexcode::model::ModelClient;
use apexcode::tools::ToolRegistry;
use apexcode::tui;
use clap::{Parser, ValueEnum};
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Debug, Parser)]
#[command(
    name = "apexcode",
    version,
    about = "A production-minded terminal coding agent"
)]
struct Cli {
    /// Task to execute. Quote the full task as one argument.
    #[arg(required = false)]
    prompt: Vec<String>,

    /// Keep a session open for multiple prompts. A positional prompt runs first when provided.
    #[arg(long, short = 'i')]
    interactive: bool,

    /// Run the full-screen terminal user interface. A positional prompt runs first when provided.
    #[arg(long, conflicts_with = "interactive")]
    tui: bool,

    /// Show TUI render diagnostics such as the current FPS.
    #[arg(long)]
    debug: bool,

    /// Workspace root. Tools cannot access paths outside it.
    #[arg(long, default_value = ".")]
    workspace: String,

    /// xAI-compatible chat completions endpoint.
    #[arg(long, env = "APEXCODE_BASE_URL")]
    base_url: Option<String>,

    /// Model identifier.
    #[arg(long, env = "APEXCODE_MODEL")]
    model: Option<String>,

    /// Reuse a Grok model definition, including its endpoint and API key.
    #[arg(long, env = "APEXCODE_GROK_CONFIG")]
    grok_config: Option<PathBuf>,

    /// Optional maximum model/tool iterations for one task. Unlimited by default.
    #[arg(long)]
    max_steps: Option<usize>,

    /// Expose the shell command tool. Disabled by default because it is not a sandbox.
    #[arg(long)]
    enable_shell: bool,

    /// Policy for tools that write files or execute commands.
    #[arg(long, value_enum, default_value_t = ApprovalArg::Prompt)]
    approval: ApprovalArg,

    /// HTTP timeout for each model request, in seconds.
    #[arg(long, default_value_t = 120)]
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ApprovalArg {
    Prompt,
    Auto,
    Deny,
}

impl From<ApprovalArg> for ApprovalMode {
    fn from(value: ApprovalArg) -> Self {
        match value {
            ApprovalArg::Prompt => Self::Prompt,
            ApprovalArg::Auto => Self::Auto,
            ApprovalArg::Deny => Self::Deny,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("apexcode=info"));
    if cli.tui {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_writer(io::sink)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .init();
    }
    if cli.timeout_seconds == 0 {
        bail!("--timeout-seconds must be greater than zero");
    }
    if matches!(cli.max_steps, Some(0)) {
        bail!("--max-steps must be greater than zero");
    }
    if !cli.interactive && !cli.tui && cli.prompt.is_empty() {
        bail!("provide a prompt, use --interactive, or use --tui");
    }

    let provider = if let Some(path) = cli.grok_config.as_deref() {
        let mut provider = load_grok_config(path, cli.model.as_deref())?;
        if let Some(base_url) = cli.base_url.as_deref() {
            provider.endpoint = chat_completions_endpoint(base_url);
        }
        provider
    } else {
        let api_key = env::var("XAI_API_KEY")
            .or_else(|_| env::var("APEXCODE_API_KEY"))
            .context("set XAI_API_KEY or APEXCODE_API_KEY before running apexcode")?;
        if api_key.trim().is_empty() {
            bail!("API key cannot be empty");
        }
        ProviderConfig {
            endpoint: cli
                .base_url
                .as_deref()
                .map(chat_completions_endpoint)
                .unwrap_or_else(|| "https://api.x.ai/v1/chat/completions".to_string()),
            api_key,
            model: cli.model.unwrap_or_else(|| "grok-4.5".to_string()),
            temperature: 0.1,
            max_completion_tokens: None,
            // 默认走 x.ai 的 grok-4.5,原生支持图片输入。
            supports_images: true,
        }
    };
    let tools = ToolRegistry::new(&cli.workspace, cli.enable_shell)?;
    let model = ModelClient::new(
        provider.endpoint,
        provider.api_key,
        provider.model,
        Duration::from_secs(cli.timeout_seconds),
        provider.temperature,
        provider.max_completion_tokens,
        provider.supports_images,
    )?;
    let observability = LangfuseClient::from_env().map(Arc::new);
    if let Some(observability) = &observability {
        tracing::info!(
            ingestion_url = %observability.ingestion_url(),
            "langfuse observability enabled"
        );
    }
    let agent = Agent::new(model, tools, cli.approval.into(), cli.max_steps)
        .with_observability(observability);
    let prompt = cli.prompt.join(" ");
    if cli.tui {
        let initial_prompt = (!prompt.is_empty()).then_some(prompt.as_str());
        tui::run(&agent, initial_prompt, cli.debug).await?;
    } else if cli.interactive {
        let initial_prompt = (!prompt.is_empty()).then_some(prompt.as_str());
        run_interactive(&agent, initial_prompt).await?;
    } else {
        let mut session = agent.session();
        if let Some(answer) = run_cancellable(&mut session, &prompt).await? {
            print_answer(&answer);
        }
    }
    Ok(())
}

async fn run_cancellable(session: &mut AgentSession, prompt: &str) -> Result<Option<AgentOutput>> {
    let checkpoint = session.checkpoint();
    tokio::select! {
        result = session.run_prompt(prompt) => match result {
            Ok(answer) => Ok(Some(answer)),
            Err(error) => {
                session.rollback_to(checkpoint);
                Err(error)
            }
        },
        _ = tokio::signal::ctrl_c() => {
            session.rollback_to(checkpoint);
            eprintln!("\n[interrupted]");
            Ok(None)
        }
    }
}

fn print_answer(answer: &AgentOutput) {
    if answer.streamed {
        println!();
    } else {
        println!("{}", answer.text);
    }
}

async fn run_interactive(agent: &Agent, initial_prompt: Option<&str>) -> Result<()> {
    let mut session = agent.session();
    if let Some(prompt) = initial_prompt
        && let Some(answer) = run_cancellable(&mut session, prompt).await?
    {
        print_answer(&answer);
    }

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut input = String::new();
    loop {
        eprint!("\napexcode> ");
        io::stderr().flush()?;
        input.clear();
        let bytes = tokio::select! {
            result = reader.read_line(&mut input) => result.context("failed to read prompt")?,
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n[exiting]");
                break;
            }
        };
        if bytes == 0 {
            eprintln!();
            break;
        }

        let prompt = input.trim();
        if prompt.is_empty() {
            continue;
        }
        if matches!(prompt, ":q" | ":quit" | ":exit") {
            break;
        }
        match run_cancellable(&mut session, prompt).await {
            Ok(Some(answer)) => print_answer(&answer),
            Ok(None) => {}
            Err(error) => eprintln!("\n[error] {error:#}"),
        }
    }
    Ok(())
}
