# ApexCode

ApexCode is a terminal coding agent built around a streaming tool-calling loop.
It speaks the OpenAI-compatible Chat Completions API (xAI-compatible endpoints),
runs every tool locally inside a workspace directory, and keeps mutating actions
under your control with configurable approval policies.

## Highlights

- **Streaming by default** — model text renders as it is emitted, and streamed
  tool-call fragments are reassembled into complete, executable calls.
- **Workspace isolation** — tools only accept workspace-relative paths. Absolute
  paths, path traversal outside the workspace, and writes through symlinks are
  rejected.
- **Focused editing** — `apply_patch` requires an exact text match and refuses
  ambiguous replacements unless `replace_all` is set, keeping edits reviewable.
- **Approval policies** — mutating tools default to interactive confirmation,
  with `auto` and `deny` modes for unattended runs.
- **Safe parallelism** — independent tool calls execute concurrently, results
  are returned to the model in the original call order, and writes targeting
  the same file are serialized.
- **Model-agnostic** — works with any compatible endpoint out of the box, and
  can reuse a model already configured in `~/.grok/config.toml`.
- **Persistent sessions** — `--interactive` keeps conversation history across
  multiple prompts and allows Ctrl-C to cancel the current task.
- **Full-screen TUI** — `--tui` provides a `ratatui` + `crossterm` interface
  with streaming output, tool activity, approvals, and task cancellation.

## Tools

| Tool | Purpose | Risk |
| --- | --- | --- |
| `list_dir` | List files and directories under a workspace-relative path | read-only |
| `read_file` | Read a UTF-8 text file under the workspace | read-only |
| `write_file` | Create or replace a UTF-8 text file | mutating |
| `apply_patch` | Apply one exact `old_text` → `new_text` replacement | mutating |
| `search` | Full-text search with local `rg` (ripgrep) | read-only |
| `git_status` | Show the Git branch and short working-tree status | read-only |
| `git_diff` | Show the unstaged diff, optionally limited to one file | read-only |
| `execute` | Run a shell command via `sh -c` (opt-in) | mutating |

Read-only tools run without prompting. Mutating tools — writes, patches, and
shell commands — are gated by the selected approval policy.

## Run

Set an API key first:

```sh
export XAI_API_KEY=your-key
cargo run -- "Inspect the repository and summarize the build instructions"
```

Mutating tools ask for confirmation by default:

```sh
cargo run -- --workspace . "Add a small README section and run the tests"
```

For an explicitly unattended run that also enables shell execution, opt into
both flags:

```sh
cargo run -- --enable-shell --approval auto "Run the test suite and fix the failing test"
```

For read-only automation:

```sh
cargo run -- --approval deny "Inspect the repository and report likely issues"
```

For a persistent coding session:

```sh
cargo run -- --interactive --grok-config ~/.grok/config.toml
```

Use `:q`, `:quit`, or `:exit` to leave the session. Ctrl-C cancels the current
model/tool task; Ctrl-C at the prompt exits the session.

For the full-screen terminal interface:

```sh
cargo run -- --tui --grok-config ~/.grok/config.toml
```

Append `--debug` to show the current TUI render FPS and the number of agent
events batched between redraws.

Type a prompt and press Enter. The TUI renders model text as it arrives, shows
tool calls and results, and opens an approval dialog for mutating tools when
`--approval prompt` is active. Press `Y` to approve, `N` to deny, Ctrl-C to
cancel a running task, and Ctrl-D to exit when idle. A positional prompt can be
passed after `--tui` to start the session with an initial task.

TUI shortcuts and local commands:

- Typing `@` or `/` opens a candidate popup. Use Up/Down to move, Tab to
  accept, and Enter to accept a partial candidate. `@path` references a
  workspace file; referenced files are read and attached to that task as
  context.
- Use the mouse wheel or Up/Down to scroll the conversation, PageUp/PageDown
  to page, Home to go to the top, and End to return to the latest output.
- `/help` shows the local commands.
- `/clear` clears the visible conversation and resets the Agent session.
- `/status` shows the current TUI status and workspace.
- `/quit` or `/exit` leaves the TUI.

### Shell execution

The `execute` tool runs commands through `sh -c` with the workspace as the
current directory. It is **not** an OS-level sandbox, so keep `--enable-shell`
off unless the execution environment is trusted.

### Configuration

| Option | Environment variable | Default |
| --- | --- | --- |
| `--model` | `APEXCODE_MODEL` | `grok-4.5` |
| `--base-url` | `APEXCODE_BASE_URL` | `https://api.x.ai/v1/chat/completions` |
| `--timeout-seconds` | — | `120` |
| API key | `XAI_API_KEY` or `APEXCODE_API_KEY` | — |

Other options: `--workspace` (default `.`), `--approval` (`prompt`, `auto`,
`deny`; default `prompt`), `--enable-shell`, `--interactive`, `--tui`,
`--max-steps N`, and `--grok-config PATH`.

## Reusing a Grok Configuration

ApexCode can reuse a model configured in `~/.grok/config.toml`. This supports
the OpenAI-compatible Chat Completions backend, so an existing DeepSeek model
definition can be used without copying its API key into another file:

```sh
cargo run -- --grok-config ~/.grok/config.toml "Inspect this repository"
```

The selected model is the `[models].default` entry. Use `--model` to choose
another `[model.<name>]` entry, and explicit `--model` / `--base-url` values
take precedence where applicable. Temperature and `max_completion_tokens` are
reused as well. The API key is read from the selected model's `api_key` or
`env_key` field but is never printed.

Image support is read from the model definition too: a model is treated as
accepting image input when it declares `attachment = true` or lists `"image"`
in `modalities.input` (e.g. `[model."grok-4.5"]` with `attachment = true`).
Models with dotted ids must be quoted in the table header, as in
`[model."grok-4.5"]`. The flag is exposed on `ModelClient::supports_images` so
image-aware tooling can gate attachment behavior per model.

## Design

```text
model response
  -> tool_call
  -> policy check
  -> local tool execution
  -> tool_result
  -> next model step
  -> next user prompt (interactive session)
```

The loop runs without a step-count limit by default. Pass `--max-steps N` when
you need an explicit operational budget.

Text is rendered as the model emits it. Independent tool calls are executed
concurrently after all mutating calls have been approved; results are returned
in the original call order, and writes targeting the same file are serialized.
Every tool result is returned under its original `tool_call_id`, and identical
repeated calls are blocked after three attempts.

Interactive and TUI sessions retain the full message history for follow-up
prompts. Each prompt has its own step budget and repeated-call guard. The TUI
keeps rendering separate from the AgentSession through an event channel, so
the agent loop remains usable by the plain CLI as well.

`apply_patch` requires an exact text match and refuses ambiguous replacements by
default, following the same focused-diff model used by larger terminal agents.
`search` shells out to the local `rg` executable; shell execution remains a
separate, opt-in tool. Tool output is truncated to a fixed budget to protect
the model context window.

## Development

```sh
cargo fmt --all
cargo check
cargo test
```

## License

Apache-2.0
