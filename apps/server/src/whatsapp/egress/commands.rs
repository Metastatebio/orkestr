//! Chat commands the WhatsApp adapter answers without a model turn: `/help`,
//! `/status`, `/model`, `/switch`, `/goal`, `/task`, `/tasks`, `/caps` and
//! `/lanes`.
//!
//! A byte-identical port of the Python adapter's intake capture, role gating
//! and reply texts (`switch_command`, `switch_tool`, `goals_command`,
//! `goals_tasks_client`, `caps_command`, `lanes_command`, `adapter_commands`).
//! Everything here is pure: Core responses, switch tool results, the lanes
//! file and the local clock come in as values or through the small traits
//! below. A reply text includes the command's footer and is the export text
//! before the export stage (path scrubbing when [`Kind::scrub_text`], and the
//! goal footer on routine-footer chats). The `egress/commands.json` contract
//! fixture pins every case.
//!
//! A row found `started` after a restart is answered again: goals, tasks,
//! caps, lanes and `/status` simply re-run (goal and task changes keep their
//! Core idempotency key), while every other switch-family command gets
//! [`SWITCH_RECOVERY`] and never re-runs the tool.

use std::fmt::{self, Write as _};

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Value};
use uuid::Uuid;

use super::identity;
use orkestr_v2_contracts::ledger::{valid_date, GoalPace, OPEN_GOALS_MAX};
use orkestr_v2_store_sqlite::whatsapp_ingress::{self, CommandKind};

/// Python exception class name for an input the adapter would fail on.
type PyResult<T> = Result<T, &'static str>;

// ------------------------------------------------------------------ capture

/// The adapter's capture kind; also the reply export's `command` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `/help`, `/status`, `/model` and `/switch`.
    Switch,
    /// `/lanes` in the coordinator's own chat.
    Lanes,
    /// `/caps`.
    Caps,
    /// `/goal`, `/task` and `/tasks`.
    GoalsTasks,
}

impl Kind {
    /// The export's `command` field.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Switch => "switch",
            Kind::Lanes => "lanes",
            Kind::Caps => "caps",
            Kind::GoalsTasks => "goals_tasks",
        }
    }

    /// The UUIDv5 namespace of the reply's export ID.
    pub fn namespace(self) -> Uuid {
        match self {
            Kind::Switch => identity::SWITCH_COMMAND,
            Kind::Lanes => identity::LANES_COMMAND,
            Kind::Caps => identity::CAPS_COMMAND,
            Kind::GoalsTasks => identity::GOALS_COMMAND,
        }
    }

    /// Whether the export stage scrubs the reply (`scrub_text`); goals and
    /// caps replies are exported as rendered.
    pub fn scrub_text(self) -> bool {
        matches!(self, Kind::Switch | Kind::Lanes)
    }
}

/// One captured command: its kind and the stored command text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub kind: Kind,
    pub text: String,
}

/// The verified author of a command input, as the handlers gate it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Author {
    /// The binding's verified WhatsApp owner.
    Owner,
    /// A listed group member.
    Member,
    /// V1-local input (owner, agent or external origin in Orkestr V1).
    V1Local,
    /// No verified author.
    None,
}

impl Author {
    /// The author for the adapter's stored role.
    pub fn from_role(role: Option<&str>) -> Self {
        match role {
            Some("owner") => Author::Owner,
            Some("member") => Author::Member,
            Some(role) if role.starts_with("v1_") => Author::V1Local,
            _ => Author::None,
        }
    }
}

/// The reply's export ID, `uuid5(<kind namespace>, remote_id)`: a retried
/// reply keeps its ID.
pub fn reply_export_id(kind: Kind, remote_id: &str) -> Uuid {
    identity::uuid5(kind.namespace(), remote_id)
}

/// The command in one intake message, or `None` for ordinary text.
///
/// A message with attachments is never a command. The relay's
/// `[WhatsApp: <group>]` header is removed and the body stripped; then the
/// switch family, `/lanes` (only when `lanes_enabled`), `/caps` and goals
/// and tasks are tried in that order. Every verified author is captured: the
/// handlers gate the role. Core ingress applies the same rule
/// ([`whatsapp_ingress::capture_command`]).
pub fn capture(text: &str, has_attachments: bool, lanes_enabled: bool) -> Option<Command> {
    whatsapp_ingress::capture_command(text, has_attachments, lanes_enabled).map(Command::from)
}

impl From<whatsapp_ingress::CapturedCommand> for Command {
    fn from(command: whatsapp_ingress::CapturedCommand) -> Self {
        let kind = match command.kind {
            CommandKind::Switch => Kind::Switch,
            CommandKind::Lanes => Kind::Lanes,
            CommandKind::Caps => Kind::Caps,
            CommandKind::GoalsTasks => Kind::GoalsTasks,
        };
        Command {
            kind,
            text: command.text,
        }
    }
}

/// The rest of `text` after `word` (lowercase ASCII letters), matched like
/// Python's `re.I` on a Unicode pattern.
fn py_ci_prefix<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut chars = text.chars();
    for letter in word.bytes() {
        if !py_ci_eq(chars.next()?, letter) {
            return None;
        }
    }
    Some(chars.as_str())
}

/// Python `re.I` equality with one lowercase ASCII letter, including the
/// non-ASCII case equivalents CPython's `sre` folds onto ASCII letters.
fn py_ci_eq(c: char, letter: u8) -> bool {
    if c.is_ascii() {
        return c.to_ascii_lowercase() as u32 == u32::from(letter);
    }
    matches!(
        (letter, c as u32),
        (b'i', 0x130 | 0x131) | (b'k', 0x212a) | (b's', 0x17f)
    )
}

// ------------------------------------------------------------------ /help, /status, /model, /switch

/// Footer of every switch-family reply.
pub const SWITCH_FOOTER: &str = "\n\n\u{2699}\u{fe0f} WhatsApp command \u{b7} no model turn";
/// The model switch forms (`/switch`, `/switch help`, and after an error).
pub const HELP: &str = "Model switch (owner only, handled without a model turn)\n\
/model \u{b7} show this chat's agent model and effort\n\
/model <name> [effort] \u{b7} set this chat's agent model and optional effort\n\
/switch status \u{b7} this chat's agent model, plus all chats\n\
/switch <model> [effort] \u{b7} set this chat's agent model and optional effort\n\
/switch deep <model> [effort] \u{b7} alias for /switch <model> [effort]\n  \
add `all` for every Codex chat, `from <old>` to change only chats on <old>\n  \
`default` as model clears the model override\n\
/switch claude | /switch codex \u{b7} switch to that provider's default model (asks /switch yes)\n\
/switch <codex model> for claude \u{b7} move the Claude chats to Codex (asks /switch yes)\n\
/switch back \u{b7} undo the latest switch of this chat\n\
/switch back all \u{b7} undo the latest fallback switch\n\
/switch yes \u{b7} confirm a provider switch within 2 minutes\n\
/switch help \u{b7} show these forms\n\
Try /switch gpt-6.1-sol high";
const WHATSAPP_HELP_HEAD: &str = "*Orkestr help*\n\n\
Send an ordinary message to talk to this chat.\n\n\
/status \u{b7} current thread result, wait and next step (owner only)\n\n";
const WHATSAPP_HELP_TAIL: &str = "\n\n*Reply footer*\n\
Agent reply footers show the model and reasoning effort when reported, plus \
provider quotas, reset times, queue length and host load.";
/// The reply to a `/switch` that may have run when the adapter restarted.
pub const SWITCH_RECOVERY: &str = "The adapter restarted while this /switch was running, so it may or may not have applied. Check with /switch status.";
const RETIRED_FAST: &str = "That option is no longer available. Use /switch <model> or /switch codex|claude for this chat.";
const SWITCH_DENIED: &str =
    "Only the verified WhatsApp owner of this chat can use model commands. Nothing was changed.";
const STATUS_DENIED: &str = "Only the verified WhatsApp owner can request this thread's status.";
const STATUS_FAILED: &str = "I couldn't verify this thread\u{2019}s status. No work was started.";
const NO_PENDING: &str = "No provider switch is waiting for confirmation (it expires after 2 minutes). Send the /switch command again.";
const NO_ROW: &str = "This chat has no live settings row.";
const NOTHING_TO_BACK: &str =
    "Nothing to switch back in this chat: no switch of it is still in effect.";
/// Core route (under `/api/v2/conversations/{id}`) whose `text` answers `/status`.
pub const STATUS_ROUTE: &str = "/ledger/whatsapp-status";
const STATUS_MAX_CHARS: usize = 2400;
const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
const KEYWORDS: [&str; 16] = [
    "deep",
    "fast",
    "model",
    "provider",
    "all",
    "for",
    "from",
    "status",
    "back",
    "yes",
    "help",
    "claude",
    "codex",
    "openai",
    "azure",
    "openrouter",
];
const CLAUDE_EFFORTS: [&str; 4] = ["low", "medium", "high", "max"];
const CLAUDE_DEFAULT: &str = "opus";
const CODEX_DEFAULT: &str = "gpt-6.1-sol";
const CONFIRM_S: f64 = 120.0;
const PLAN_LIMIT: usize = 6;
const CATALOG_REFUSED: i32 = 5;

/// The full `/help` text.
pub fn whatsapp_help() -> String {
    format!("{WHATSAPP_HELP_HEAD}{HELP}{WHATSAPP_HELP_TAIL}")
}

/// Whether a stored switch-family text is `/status` (answered from Core).
pub fn is_status(text: &str) -> bool {
    text.to_lowercase() == "/status"
}

/// Where a model command's scope reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// This chat.
    Chat,
    /// Every Codex chat (`all`).
    All,
    /// The Claude chats (`for claude`).
    Claude,
}

/// A parsed `/model` or `/switch` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchOp {
    /// `/model` (chat only) or `/switch status`.
    Status { chat_only: bool },
    /// `/switch` or `/switch help`.
    Help,
    /// `/switch yes`: confirm the waiting provider switch.
    Yes,
    /// `/switch back` or `/switch back all`.
    Back { all: bool },
    /// `/switch claude|codex`: that provider's default model.
    Provider { provider: String },
    /// A model change for the primary agent.
    Set {
        model: String,
        effort: Option<String>,
        scope: Scope,
        from: Option<String>,
    },
}

/// How a switch-family command is answered before any tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchPlan {
    /// `/status`: read [`STATUS_ROUTE`] for the owner, then [`status_reply`].
    ThreadStatus,
    /// Answered without the switch tool (help, denial, usage error, restart
    /// notice); footer included.
    Reply(String),
    /// Needs the root switch tool: answer with [`switch_reply`].
    Tool(SwitchOp),
}

/// The first step for one stored switch-family command.
pub fn switch_plan(text: &str, author: Author, recovering: bool) -> SwitchPlan {
    if is_status(text) {
        return SwitchPlan::ThreadStatus;
    }
    let reply = |text: String| SwitchPlan::Reply(text + SWITCH_FOOTER);
    if recovering {
        // Running a second `/switch back` could undo one more switch.
        return reply(SWITCH_RECOVERY.to_owned());
    }
    if matches!(author, Author::Owner | Author::Member) && text.to_lowercase() == "/help" {
        return reply(whatsapp_help());
    }
    if author != Author::Owner {
        return reply(SWITCH_DENIED.to_owned());
    }
    match parse_switch(text) {
        Err(error) => reply(format!("{error}\n\n{HELP}")),
        Ok(SwitchOp::Help) => reply(HELP.to_owned()),
        Ok(op) => SwitchPlan::Tool(op),
    }
}

/// The `/status` reply from Core's `{"text": ...}` (`None`: the read failed).
pub fn status_reply(author: Author, response: Option<&Value>) -> String {
    let text = if author != Author::Owner {
        STATUS_DENIED
    } else {
        match response
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
        {
            Some(text) if !py_strip(text).is_empty() && char_len(text) <= STATUS_MAX_CHARS => text,
            _ => STATUS_FAILED,
        }
    };
    format!("{text}{SWITCH_FOOTER}")
}

/// Parse one `/model` or `/switch` text; `Err` is the usage error.
pub fn parse_switch(text: &str) -> Result<SwitchOp, String> {
    let parts = py_split(text);
    let mut words: &[&str] = parts.get(1..).unwrap_or(&[]);
    let chat_only = parts.first().is_some_and(|p| p.to_lowercase() == "/model");
    if chat_only && words.is_empty() {
        return Ok(SwitchOp::Status { chat_only: true });
    }
    if words.iter().any(|w| denied(w)) {
        return Err("Fable models are not allowed.".into());
    }
    let mut low: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    if !chat_only {
        if words.is_empty() || low == ["help"] {
            return Ok(SwitchOp::Help);
        }
        if low == ["status"] {
            return Ok(SwitchOp::Status { chat_only: false });
        }
        if low == ["yes"] {
            return Ok(SwitchOp::Yes);
        }
        if low == ["back"] || low == ["back", "all"] {
            return Ok(SwitchOp::Back {
                all: low.len() == 2,
            });
        }
        if low[0] == "fast" {
            return Err(RETIRED_FAST.into());
        }
        // Deep and model are compatibility aliases for the primary agent.
        if matches!(low[0].as_str(), "deep" | "model" | "provider") {
            let provider_form = low[0] == "provider";
            words = &words[1..];
            low.remove(0);
            if provider_form && low != ["codex"] && low != ["claude"] {
                return Err("Use /switch provider codex|claude.".into());
            }
        }
        if low == ["claude"] || low == ["codex"] {
            return Ok(SwitchOp::Provider {
                provider: low[0].clone(),
            });
        }
    }
    if words.is_empty() {
        return Err("Give a model name.".into());
    }
    if EFFORTS.contains(&low[0].as_str()) {
        return Err(format!(
            "Ignored effort {} because a model name is required first. Nothing changed.",
            py_repr_str(words[0])
        ));
    }
    let model = words[0];
    if !model_ok(model) {
        let (name, effort) = model.split_once('/').unwrap_or((model, ""));
        if model_ok(name)
            && !EFFORTS.contains(&name.to_lowercase().as_str())
            && EFFORTS.contains(&effort.to_lowercase().as_str())
        {
            let prefix = parts[..parts.len() - words.len()].join(" ");
            return Err(format!("Did you mean `{prefix} {name} {effort}`?"));
        }
        return Err(format!("Invalid model name {}.", py_repr_str(model)));
    }
    let effort = low
        .get(1)
        .filter(|e| EFFORTS.contains(&e.as_str()) || e.as_str() == "default")
        .cloned();
    let mut i = if effort.is_some() { 2 } else { 1 };
    if chat_only && i < words.len() {
        return Err(format!(
            "I did not understand {} for /model.",
            py_repr_str(words[i])
        ));
    }
    let mut scope = Scope::Chat;
    let mut from = None;
    while i < words.len() {
        let w = low[i].as_str();
        if w == "all" && scope == Scope::Chat {
            scope = Scope::All;
        } else if w == "for"
            && i + 1 < words.len()
            && low[i + 1] == "claude"
            && scope == Scope::Chat
        {
            scope = Scope::Claude;
            i += 1;
        } else if w == "from" && i + 1 < words.len() && from.is_none() && model_ok(words[i + 1]) {
            from = Some(words[i + 1].to_owned());
            i += 1;
        } else {
            return Err(format!("I did not understand {}.", py_repr_str(words[i])));
        }
        i += 1;
    }
    if scope == Scope::Claude && claude_hint(model) {
        return Err(format!(
            "`for claude` moves Claude chats to a Codex model; {model} is a Claude model."
        ));
    }
    Ok(SwitchOp::Set {
        model: model.to_owned(),
        effort,
        scope,
        from,
    })
}

/// Never a Fable model, in any spelling or position (owner policy).
fn denied(value: &str) -> bool {
    value.to_lowercase().contains("fable")
}

/// `switch_command.model_ok`: `default` or a plain model name.
fn model_ok(value: &str) -> bool {
    if value == "default" {
        return true;
    }
    // `^[A-Za-z0-9][A-Za-z0-9._:-]{0,119}$`; `$` also matches before a final newline.
    let shape = value.strip_suffix('\n').unwrap_or(value).as_bytes();
    let shaped = !shape.is_empty()
        && shape.len() <= 120
        && shape[0].is_ascii_alphanumeric()
        && shape[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(b));
    shaped
        && !value.bytes().all(|b| b.is_ascii_digit())
        && !KEYWORDS.contains(&value.to_lowercase().as_str())
}

/// `^(claude|opus|sonnet|haiku)`, case-insensitive.
fn claude_hint(value: &str) -> bool {
    ["claude", "opus", "sonnet", "haiku"]
        .iter()
        .any(|word| py_ci_prefix(value, word).is_some())
}

/// One run of the root switch tool (`orkestr-model-switch`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The root switch tool, as the adapter's `Switcher` uses it.
pub trait SwitchTool {
    /// Run the tool with `args`; `kind` (`status`, `dry`, `apply`) picks its
    /// timeout. An untrusted or missing tool answers code 127.
    fn call(&mut self, args: &[String], kind: &str) -> ToolOutput;
    /// The tool's switch records, newest first.
    fn history(&mut self) -> Vec<PyJson>;
}

/// The single waiting provider-switch confirmation of this binding.
pub trait PendingStore {
    /// Remove and return the waiting confirmation (`None` when absent or unreadable).
    fn pop(&mut self) -> Option<Value>;
    /// Store a new waiting confirmation.
    fn save(&mut self, value: Value);
}

/// The reply (footer included) to one owner `/model` or `/switch` operation.
///
/// Reads `--status --json` (except for `yes`), runs the dry run and, unless a
/// provider switch needs `/switch yes`, the apply; `now` dates and checks the
/// waiting confirmation.
pub fn switch_reply(
    op: &SwitchOp,
    conversation: &str,
    now: f64,
    tool: &mut dyn SwitchTool,
    pending: &mut dyn PendingStore,
) -> String {
    let text = answer(op, conversation, now, tool, pending).unwrap_or_else(|error| {
        format!("\u{274c} /switch failed ({error}). Nothing is retried; check /switch status.")
    });
    text + SWITCH_FOOTER
}

fn answer(
    op: &SwitchOp,
    conversation: &str,
    now: f64,
    tool: &mut dyn SwitchTool,
    pending: &mut dyn PendingStore,
) -> PyResult<String> {
    match op {
        SwitchOp::Help => return Ok(HELP.to_owned()),
        SwitchOp::Yes => return confirm(conversation, now, tool, pending),
        _ => {}
    }
    let status = match tool_status(tool) {
        Ok(status) => status,
        Err(error) => {
            let error = chars_prefix(&error, 300);
            let error = if error.is_empty() {
                "status failed"
            } else {
                error
            };
            return Ok(format!(
                "\u{274c} Could not read the model settings: {error}"
            ));
        }
    };
    let args = match op {
        SwitchOp::Status { chat_only } => return status_text(&status, conversation, *chat_only),
        SwitchOp::Provider { provider } => match provider_args(provider, conversation, &status)? {
            Ok(args) => args,
            Err(note) => return Ok(note),
        },
        SwitchOp::Back { all: true } => {
            let history = tool.history();
            let mut latest = None;
            for record in &history {
                if is_str(record.get("kind")?, "switch") {
                    latest = Some(record);
                    break;
                }
            }
            if let Some(latest) = latest.filter(|r| r.truthy()) {
                if !is_str(latest.get("layer")?, "deep") {
                    return Ok("The latest switch is for a retired role. Use /switch back for this chat's agent.".into());
                }
            }
            strings(&["--revert", "latest"])
        }
        SwitchOp::Back { all: false } => {
            let history = tool.history();
            match back_args(conversation, &status, &history)? {
                Ok(args) => args,
                Err(note) => return Ok(note),
            }
        }
        SwitchOp::Set { .. } => set_args(op, conversation, &status)?,
        SwitchOp::Help | SwitchOp::Yes => unreachable!("answered above"),
    };
    pending.pop(); // A new change replaces any waiting confirmation.
    let (text, waiting) = execute(tool, conversation, &args, false, now)?;
    if let Some(waiting) = waiting {
        pending.save(waiting);
    }
    Ok(text)
}

fn confirm(
    conversation: &str,
    now: f64,
    tool: &mut dyn SwitchTool,
    pending: &mut dyn PendingStore,
) -> PyResult<String> {
    let Some(value) = pending.pop().filter(json_truthy) else {
        return Ok(NO_PENDING.into());
    };
    let Value::Object(map) = &value else {
        return Err("AttributeError");
    };
    if map.get("conversation").and_then(Value::as_str) != Some(conversation) {
        return Ok(NO_PENDING.into());
    }
    let expires = match map.get("expires_at") {
        None => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(_) => return Err("TypeError"),
    };
    if expires < now {
        return Ok(NO_PENDING.into());
    }
    let args = match map.get("args") {
        None => return Err("KeyError"),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned).ok_or("TypeError"))
            .collect::<PyResult<Vec<_>>>()?,
        Some(_) => return Err("TypeError"),
    };
    Ok(execute(tool, conversation, &args, true, now)?.0)
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `Switcher.status`: the tool's `--status --json`, or the error text.
fn tool_status(tool: &mut dyn SwitchTool) -> Result<PyJson, String> {
    let out = tool.call(&strings(&["--status", "--json"]), "status");
    if out.code != 0 {
        let line = first_line(&out.stderr);
        return Err(if line.is_empty() {
            format!("status failed ({})", out.code)
        } else {
            line.to_owned()
        });
    }
    py_json_loads(&out.stdout)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// The value after `flag` in `args`; `IndexError` when `flag` is last.
fn flag_value<'a>(args: &'a [String], flag: &str) -> PyResult<Option<&'a str>> {
    match args.iter().position(|a| a == flag) {
        None => Ok(None),
        Some(i) => args
            .get(i + 1)
            .map(|v| Some(v.as_str()))
            .ok_or("IndexError"),
    }
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// `chats` row of this conversation.
fn chat_row<'a>(status: &'a PyJson, conversation: &str) -> PyResult<Option<&'a PyJson>> {
    match status.get("chats")? {
        Some(PyJson::List(items)) => {
            for chat in items {
                if !matches!(chat, PyJson::Dict(_)) {
                    return Err("AttributeError");
                }
                if is_str(chat.field("conversation"), conversation) {
                    return Ok(Some(chat));
                }
            }
            Ok(None)
        }
        Some(value) if value.truthy() => Err(iteration_error(value)),
        _ => Ok(None),
    }
}

/// The error of iterating a truthy non-list value and calling `.get` on its items.
fn iteration_error(value: &PyJson) -> &'static str {
    match value {
        PyJson::Str(_) | PyJson::Dict(_) => "AttributeError",
        _ => "TypeError",
    }
}

/// `switch_command.status_text`.
fn status_text(status: &PyJson, conversation: &str, chat_only: bool) -> PyResult<String> {
    let row = chat_row(status, conversation)?;
    let codex = status.get("global_codex_default")?;
    let mut lines = Vec::new();
    if let Some(row) = row {
        let provider = or_str(row.field("provider"), "codex");
        let model = if truthy(row.field("model")) {
            row.field("model").map(PyJson::py_str).unwrap_or_default()
        } else if provider == "codex" {
            format!("default ({})", py_str_of(or_get(codex, "model")?))
        } else {
            "default".to_owned()
        };
        lines.push(format!("This chat ({}):", or_str(row.field("name"), "?")));
        lines.push(format!(
            "Agent: {provider} {model}, effort {}",
            or_str(row.field("effort"), "default")
        ));
    } else {
        lines.push(NO_ROW.to_owned());
    }
    if chat_only {
        return Ok(lines.join("\n"));
    }
    let counts = deep_counts(status.get("deep")?)?;
    lines.push(String::new());
    lines.push(format!("All live chats: {counts}"));
    lines.push(format!(
        "Global Codex default: {}/{}",
        or_str(or_get(codex, "model")?, "?"),
        or_str(or_get(codex, "effort")?, "default")
    ));
    Ok(lines.join("\n"))
}

/// `label ×count` by descending count (stable), or `none`.
fn deep_counts(deep: Option<&PyJson>) -> PyResult<String> {
    let items = match deep {
        Some(PyJson::Dict(items)) => items,
        Some(value) if value.truthy() => return Err("AttributeError"),
        _ => return Ok("none".into()),
    };
    let mut keyed = Vec::new();
    for (label, count) in items {
        let key = match count.number() {
            Some(Num::Int(i)) => i as f64,
            Some(Num::Float(f)) => f,
            None => return Err("TypeError"),
        };
        keyed.push((key, label, count));
    }
    keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let joined = keyed
        .iter()
        .map(|(_, label, count)| format!("{label} \u{d7}{}", count.py_str()))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(if joined.is_empty() {
        "none".into()
    } else {
        joined
    })
}

/// `switch_command.set_args`: the primary agent's model change.
fn set_args(op: &SwitchOp, conversation: &str, status: &PyJson) -> PyResult<Vec<String>> {
    let SwitchOp::Set {
        model,
        effort,
        scope,
        from,
    } = op
    else {
        unreachable!("set_args takes a Set");
    };
    let mut args = strings(&["--layer", "deep", "--to", model]);
    if let Some(effort) = effort {
        args.extend(strings(&["--effort", effort]));
    }
    let mut provider = None;
    match scope {
        Scope::All => args.extend(strings(&["--scope", "codex"])),
        Scope::Claude => {
            args.extend(strings(&["--scope", "claude"]));
            provider = Some("codex");
        }
        Scope::Chat => {
            args.extend(strings(&["--scope", conversation]));
            let row = chat_row(status, conversation)?;
            let current = or_str(row.and_then(|r| r.field("provider")), "codex");
            if model != "default" {
                let wanted = if claude_hint(model) {
                    "claude"
                } else {
                    "codex"
                };
                if wanted != current {
                    provider = Some(wanted);
                }
            }
        }
    }
    if let Some(from) = from {
        args.extend(strings(&["--from", from]));
    }
    if let Some(provider) = provider {
        args.extend(strings(&["--provider", provider]));
    }
    Ok(args)
}

/// `/switch claude|codex`: the arguments, or the immediate reply.
fn provider_args(
    provider: &str,
    conversation: &str,
    status: &PyJson,
) -> PyResult<Result<Vec<String>, String>> {
    let Some(row) = chat_row(status, conversation)? else {
        return Ok(Err(NO_ROW.into()));
    };
    let current = or_str(row.field("provider"), "codex");
    if current == provider {
        let codex = or_get(status.get("global_codex_default")?, "model")?;
        let model = if truthy(row.field("model")) {
            row.field("model").map(PyJson::py_str).unwrap_or_default()
        } else if current == "codex" && truthy(codex) {
            format!("default ({})", py_str_of(codex))
        } else {
            "default".to_owned()
        };
        let effort = or_str(row.field("effort"), "default");
        let full = status_text(status, conversation, false)?;
        return Ok(Err(format!(
            "Already on {current} {model}, effort {effort}.\n\n{full}"
        )));
    }
    let (model, effort) = if provider == "claude" {
        let effort = match row.field("effort") {
            Some(PyJson::Str(e)) if CLAUDE_EFFORTS.contains(&e.as_str()) => e.clone(),
            _ => "high".to_owned(),
        };
        (CLAUDE_DEFAULT.to_owned(), effort)
    } else {
        let configured = or_get(status.get("global_codex_default")?, "model")?;
        let model = match configured {
            Some(PyJson::Str(m)) if !m.is_empty() => m.clone(),
            Some(value) if value.truthy() => return Err("TypeError"),
            _ => CODEX_DEFAULT.to_owned(),
        };
        let model = if !model_ok(&model) || denied(&model) || claude_hint(&model) {
            CODEX_DEFAULT.to_owned()
        } else {
            model
        };
        (model, "high".to_owned())
    };
    Ok(Ok(strings(&[
        "--layer",
        "deep",
        "--to",
        &model,
        "--effort",
        &effort,
        "--scope",
        conversation,
        "--provider",
        provider,
    ])))
}

/// `switch_command.back_args`: undo the newest switch of this chat that
/// still holds, or the reply when there is none.
fn back_args(
    conversation: &str,
    status: &PyJson,
    history: &[PyJson],
) -> PyResult<Result<Vec<String>, String>> {
    let Some(row) = chat_row(status, conversation)? else {
        return Ok(Err(NO_ROW.into()));
    };
    let codex = PyJson::Str("codex".into());
    let provider = row
        .field("provider")
        .filter(|v| v.truthy())
        .unwrap_or(&codex);
    let current = [
        ("provider", Some(provider)),
        ("model", row.field("model")),
        ("effort", row.field("effort")),
    ];
    for record in history {
        if !is_str(record.get("kind")?, "switch") || !is_str(record.get("layer")?, "deep") {
            continue;
        }
        let changed: &[PyJson] = match record.get("changed")? {
            Some(PyJson::List(items)) => items,
            Some(value) if value.truthy() => return Err(iteration_error(value)),
            _ => &[],
        };
        let mut mine = Vec::new();
        for change in changed {
            if !matches!(change, PyJson::Dict(_)) {
                return Err("AttributeError");
            }
            if is_str(change.field("conversation"), conversation) {
                mine.push(change);
            }
        }
        let Some(change) = mine.first() else {
            continue;
        };
        let after: Vec<(&str, &PyJson)> = match change.field("after") {
            Some(PyJson::Dict(items)) => items
                .iter()
                .filter(|(k, _)| current.iter().any(|(c, _)| c == k))
                .map(|(k, v)| (k.as_str(), v))
                .collect(),
            Some(value) if value.truthy() => return Err("AttributeError"),
            _ => Vec::new(),
        };
        if after
            .iter()
            .any(|(k, v)| !py_eq(lookup(&current, k).flatten(), Some(v)))
        {
            continue; // Changed again since: not the switch that is in effect here.
        }
        let before = change.field("before");
        let record_id = || record.field("record").map(PyJson::py_str).ok_or("KeyError");
        if changed.len() == 1 {
            or_get(before, "provider")?;
            return Ok(Ok(vec!["--revert".into(), record_id()?]));
        }
        let mut args = vec![
            "--layer".to_owned(),
            "deep".to_owned(),
            "--to".to_owned(),
            or_str(or_get(before, "model")?, "default"),
            "--scope".to_owned(),
            conversation.to_owned(),
        ];
        if truthy(or_get(before, "effort")?) {
            args.push("--effort".into());
            args.push(py_str_of(or_get(before, "effort")?));
        }
        let after_provider = lookup(&after, "provider");
        let before_provider = or_get(before, "provider")?;
        if truthy(before_provider) && !py_eq(before_provider, after_provider) {
            args.push("--provider".into());
            args.push(py_str_of(before_provider));
        }
        record_id()?;
        return Ok(Ok(args));
    }
    Ok(Err(NOTHING_TO_BACK.into()))
}

/// The value of `key` in a list of pairs (`None` when absent).
fn lookup<V: Copy>(pairs: &[(&str, V)], key: &str) -> Option<V> {
    pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn undo_hint(args: &[String]) -> PyResult<&'static str> {
    Ok(match flag_value(args, "--scope")? {
        Some("codex" | "claude" | "all") => {
            "/switch back to undo for this chat, /switch back all for every chat."
        }
        _ => "/switch back to undo.",
    })
}

fn effort_notice(effort: Option<&str>, ignored: &[String]) -> String {
    if effort == Some("default") {
        return "Effort 'default' was ignored because the switch tool treats it as an omitted effort."
            .into();
    }
    bullet(ignored)
}

fn bullet(lines: &[String]) -> String {
    let mut shown: Vec<String> = lines
        .iter()
        .take(PLAN_LIMIT)
        .map(|line| format!("\u{2022} {line}"))
        .collect();
    if lines.len() > PLAN_LIMIT {
        shown.push(format!(
            "\u{2022} \u{2026} and {} more",
            lines.len() - PLAN_LIMIT
        ));
    }
    shown.join("\n")
}

/// Dry run, then apply: the reply text and the confirmation to store.
fn execute(
    tool: &mut dyn SwitchTool,
    conversation: &str,
    args: &[String],
    confirmed: bool,
    now: f64,
) -> PyResult<(String, Option<Value>)> {
    if flag_value(args, "--layer")? == Some("fast") {
        // A pre-migration pending confirmation cannot revive Fast.
        return Ok((RETIRED_FAST.into(), None));
    }
    let mut dry = args.to_vec();
    dry.push("--dry-run".into());
    if confirmed {
        dry.push("--yes".into());
    }
    let out = tool.call(&dry, "dry");
    if out.code != 0 {
        if let Some(refusal) = catalog_refusal(&out.stderr, out.code) {
            return Ok((refusal, None));
        }
        let text = format!(
            "\u{274c} /switch refused: {}. Nothing was applied.",
            reason(&out.stderr, out.code).trim_end_matches('.')
        );
        let text = if out.code == 2 {
            format!("{text}\n\n{HELP}")
        } else {
            text
        };
        return Ok((text, None));
    }
    let effort = flag_value(args, "--effort")?;
    let (header, lines, ignored) = plan_details(&out.stdout, effort);
    if header.is_none() && has(args, "--revert") {
        // "nothing to revert ..." or "... superseded ...": the tool says why.
        let why = first_line(&out.stdout);
        let why = if why.is_empty() {
            "no switch in effect."
        } else {
            why
        };
        return Ok((format!("Nothing to switch back: {why}"), None));
    }
    if planned_count(header.as_deref()) == Some(0) {
        if let Some(effort) = effort {
            let mut text = format!(
                "Nothing changed. The tool planned no update for the requested model and effort {effort}."
            );
            let notice = effort_notice(Some(effort), &ignored);
            if !notice.is_empty() {
                text = format!("{text}\n{notice}");
            }
            return Ok((format!("{text}\n\n{HELP}"), None));
        }
        return Ok(("Nothing to change: already on that setting.".into(), None));
    }
    let provider_switch = has(args, "--provider")
        || header.as_deref().unwrap_or("").contains("PROVIDER SWITCH")
        || out.stdout.contains("WARNING");
    if !confirmed && provider_switch {
        let provider = flag_value(args, "--provider")?.unwrap_or("the previous provider");
        let mut text = format!(
            "\u{26a0}\u{fe0f} Provider switch to {provider}:\n{}\nEach chat finishes its current turn, then continues on {provider} with a one-time handoff. Reply /switch yes within 2 minutes to apply.",
            bullet(&lines)
        );
        let notice = effort_notice(effort, &ignored);
        if !notice.is_empty() {
            text = format!("{text}\n{notice}\n\n{HELP}");
        }
        let waiting =
            json!({"args": args, "expires_at": now + CONFIRM_S, "conversation": conversation});
        return Ok((text, Some(waiting)));
    }
    let mut full = args.to_vec();
    full.push("--reason".into());
    full.push(format!(
        "WhatsApp /switch by the owner in conversation {conversation}"
    ));
    if confirmed {
        full.push("--yes".into());
    }
    let out = tool.call(&full, "apply");
    if out.code != 0 && out.code != 1 {
        if let Some(refusal) = catalog_refusal(&out.stderr, out.code) {
            return Ok((refusal, None));
        }
        return Ok((
            format!(
                "\u{274c} /switch did not apply: {}",
                reason(&out.stderr, out.code)
            ),
            None,
        ));
    }
    Ok((applied_text(args, &out.stdout, effort)?, None))
}

/// `switch_command.applied_text`: the reply composed from the apply output.
fn applied_text(args: &[String], out: &str, effort: Option<&str>) -> PyResult<String> {
    // Apply recomputes the plan, so its rows can differ from the dry run.
    let (header, lines, mut ignored) = plan_details(out, effort);
    if planned_count(header.as_deref()) == Some(0) {
        let text = "Nothing changed. The tool found no changes to apply.";
        let notice = effort_notice(effort, &ignored);
        return Ok(if notice.is_empty() {
            text.to_owned()
        } else {
            format!("{text}\n{notice}\n\n{HELP}")
        });
    }
    let out_lines = py_splitlines(out);
    let summary = out_lines
        .iter()
        .find_map(|l| l.strip_prefix("applied: "))
        .unwrap_or("");
    let counts = applied_counts(summary);
    let skipped: Vec<String> = out_lines
        .iter()
        .filter_map(|l| py_strip(l).strip_prefix("skipped ").map(str::to_owned))
        .collect();
    let (applied, applied_ignored) = applied_details(out, effort);
    if !applied.is_empty() || !skipped.is_empty() {
        ignored = applied_ignored;
    }
    let scope = flag_value(args, "--scope")?;
    let revert = has(args, "--revert");
    let changed_zero = counts.is_some_and(|c| c.0 == "0");
    let changed_nonzero = counts.is_some_and(|c| c.0 != "0");
    let mut text = if revert {
        "\u{2705} Switched back".to_owned()
    } else {
        let place = match scope {
            Some("codex") => "all Codex chats",
            Some("claude") => "the Claude chats",
            _ => "this chat",
        };
        if changed_zero {
            format!("Agent switch for {place}")
        } else {
            format!("\u{2705} Agent switched for {place}")
        }
    };
    if let Some((changed, skipped_count)) = counts {
        let _ = write!(text, " ({changed} changed, {skipped_count} skipped)");
    }
    let shown: &[String] = if !applied.is_empty() {
        &applied
    } else if skipped.is_empty() {
        &lines
    } else {
        &[]
    };
    if shown.is_empty() {
        text.push('.');
    } else {
        text.push_str(":\n");
        text.push_str(&bullet(shown));
    }
    if !skipped.is_empty() {
        if applied.is_empty() && !lines.is_empty() && changed_nonzero {
            text.push_str("\nApply plan\n");
            text.push_str(&bullet(&lines));
        }
        text.push_str("\nSkipped\n");
        text.push_str(&bullet(&skipped));
    }
    if counts.is_none() || changed_nonzero {
        text.push('\n');
        text.push_str(if revert {
            "/switch back to undo."
        } else {
            undo_hint(args)?
        });
    }
    let mut notice = effort_notice(effort, &ignored);
    let missing_applied_rows = changed_nonzero && shown.is_empty();
    let settings_mismatch = skipped.iter().any(|line| line.contains(": server stored "));
    if let Some(effort) = effort.filter(|e| !e.is_empty()) {
        if notice.is_empty() && (missing_applied_rows || settings_mismatch) {
            notice = format!(
                "The tool did not report whether effort {effort} was applied. Check /switch status."
            );
        }
    }
    if !notice.is_empty() {
        text = format!("{text}\n{notice}\n\n{HELP}");
    }
    Ok(text)
}

/// `(\d+) (?:changed|restored), (\d+) skipped`, leftmost match.
fn applied_counts(summary: &str) -> Option<(&str, &str)> {
    let bytes = summary.as_bytes();
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let end = i + digits(i);
        let tail = &summary[end..];
        if let Some(rest) = tail
            .strip_prefix(" changed, ")
            .or_else(|| tail.strip_prefix(" restored, "))
        {
            let start = summary.len() - rest.len();
            let n = digits(start);
            if n > 0 && rest[n..].starts_with(" skipped") {
                return Some((&summary[i..end], &rest[..n]));
            }
        }
        i = end;
    }
    None
}

/// `switch_tool.first_line`: the first non-blank line, stripped, at most 300 chars.
fn first_line(text: &str) -> &str {
    py_splitlines(text)
        .into_iter()
        .map(py_strip)
        .find(|line| !line.is_empty())
        .map_or("", |line| chars_prefix(line, 300))
}

/// `switch_tool.reason`: the tool's refusal without its prefix, or `exit N`.
fn reason(err: &str, code: i32) -> String {
    let line = first_line(err);
    for prefix in ["refused: ", "V2 API error: "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.to_owned();
        }
    }
    if line.is_empty() {
        format!("exit {code}")
    } else {
        line.to_owned()
    }
}

/// The tool's one chat-facing catalog line for exit 5.
fn catalog_refusal(err: &str, code: i32) -> Option<String> {
    if code != CATALOG_REFUSED {
        return None;
    }
    let line = py_strip(err.split('\n').next().unwrap_or(""));
    Some(if line.is_empty() {
        "Cannot verify the model list right now; nothing changed.".to_owned()
    } else {
        line.to_owned()
    })
}

/// `switch_tool.plan_details`: the plan header, its change lines and the
/// ignored-effort notes.
fn plan_details(out: &str, effort: Option<&str>) -> (Option<String>, Vec<String>, Vec<String>) {
    let rows = py_splitlines(out);
    let mut rows = rows.into_iter();
    let header = rows
        .by_ref()
        .find_map(|line| line.strip_prefix("plan:"))
        .map(|rest| py_strip(rest).to_owned());
    let rest: Vec<String> = rows
        .take_while(|line| !line.starts_with("applied: "))
        .map(str::to_owned)
        .collect();
    let (lines, ignored) = change_details(&rest, effort);
    (header, lines, ignored)
}

/// `switch_tool.applied_details`: only changes the settings API acknowledged.
fn applied_details(out: &str, effort: Option<&str>) -> (Vec<String>, Vec<String>) {
    let result = out
        .find("\napplied: ")
        .map_or("", |i| &out[i + "\napplied: ".len()..]);
    let rows: Vec<String> = py_splitlines(result)
        .into_iter()
        .filter_map(|line| line.strip_prefix("  changed "))
        .map(|line| format!("  {line}"))
        .collect();
    change_details(&rows, effort)
}

fn change_details(rows: &[String], effort: Option<&str>) -> (Vec<String>, Vec<String>) {
    let mut lines = Vec::new();
    let mut ignored = Vec::new();
    for row in rows {
        // "  <name padded to 40> <before> -> <after>[  [note]]"; values have no spaces.
        let Some((name, before, after, note)) = plan_row(row) else {
            continue;
        };
        let name = py_strip(name);
        lines.push(format!(
            "{name}: {before} \u{2192} {after}{}",
            py_rstrip(note)
        ));
        let actual = after.rsplit('/').next().unwrap_or(after);
        if let Some(effort) = effort.filter(|e| !e.is_empty() && *e != "default") {
            if actual != effort {
                let why = if py_lstrip(note).starts_with("[effort ") {
                    py_strip(note)
                } else {
                    "(the tool gave no reason)"
                };
                ignored.push(format!(
                    "{name}: effort {effort} was ignored. The tool reported {actual} {why}."
                ));
            }
        }
    }
    (lines, ignored)
}

/// `^  (.+?)\s+(\S+) -> (\S+)(.*)$`: name, before, after, note.
fn plan_row(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = line.strip_prefix("  ")?;
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    let byte = |k: usize| chars.get(k).map_or(rest.len(), |(i, _)| *i);
    for (k, &(_, c)) in chars.iter().enumerate().skip(1) {
        if !py_space(c) {
            continue;
        }
        let mut q = k;
        while q < chars.len() && py_space(chars[q].1) {
            q += 1;
        }
        let mut r = q;
        while r < chars.len() && !py_space(chars[r].1) {
            r += 1;
        }
        if r == q {
            continue;
        }
        let Some(after) = rest[byte(r)..].strip_prefix(" -> ") else {
            continue;
        };
        let end = after.find(py_space).unwrap_or(after.len());
        if end == 0 {
            continue;
        }
        return Some((
            &rest[..byte(k)],
            &rest[byte(q)..byte(r)],
            &after[..end],
            &after[end..],
        ));
    }
    None
}

/// `for (\d+) (?:conversation|thread)` in the plan header.
fn planned_count(header: Option<&str>) -> Option<u128> {
    let header = header.unwrap_or("");
    let bytes = header.as_bytes();
    for i in 0..bytes.len() {
        if !bytes[i..].starts_with(b"for ") {
            continue;
        }
        let start = i + 4;
        let end = start
            + bytes[start..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
        if end == start {
            continue;
        }
        let tail = &header[end..];
        if tail.starts_with(" conversation") || tail.starts_with(" thread") {
            return Some(header[start..end].parse().unwrap_or(u128::MAX));
        }
    }
    None
}

// ------------------------------------------------------------------ /goal, /task, /tasks

const MAX_GOALS_COMMAND_CHARS: usize = 1000;
const MAX_TITLE_CHARS: usize = 240;
const GOAL_TITLE_BYTES: usize = 200;
const GOAL_CONDITION_BYTES: usize = 2000;
const MAX_GOALS_REPLY_CHARS: usize = 4300;
const GOAL_LIMIT: usize = 8;
const TASK_LIMIT: usize = 10;
const GOAL_USAGE: &str =
    "Use /goal, /goal add <title> [| target <text>] [| by <date>] [| done when <text>], or /goal N edit <title>|target <text>|by <date>|pause|resume|done|first. Write \"none\" to clear a target or date.";
const GOAL_DATE_USAGE: &str = "Write the date like 31.01.2027 or 2027-01-31.";
const TASK_USAGE: &str = "Use /tasks or /task N done|drop.";
const GOALS_DENIED: &str =
    "Only the verified WhatsApp owner of this chat can use goals and tasks commands.";
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const TASK_STATES: [&str; 4] = ["planned", "waiting", "stalled", "due"];
/// `goals_tasks_client.NAMESPACE`: the Core idempotency key of a change.
const GOALS_COMMAND_ID: Uuid = Uuid::from_fields(
    0x88cc01a4,
    0x4a73,
    0x4c6a,
    &[0x9b, 0x51, 0x46, 0xab, 0xb1, 0x50, 0x89, 0x9c],
);
const POST_ALLOWED: [u16; 5] = [200, 201, 403, 404, 409];
/// First and last second `datetime.fromtimestamp(..., tz=utc)` accepts.
const DATETIME_SECONDS: (i64, i64) = (-62_135_596_800, 253_402_300_799);

/// A Core ledger resource the goals and tasks commands use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Goals,
    Tasks,
}

impl Resource {
    /// The route under `/api/v2/conversations/{id}`.
    pub fn route(self) -> &'static str {
        match self {
            Resource::Goals => "/ledger/whatsapp/goals",
            Resource::Tasks => "/ledger/whatsapp/tasks",
        }
    }
}

/// How a goals or tasks command is answered.
#[derive(Clone, Debug, PartialEq)]
pub enum GoalsPlan {
    /// Answered without Core: denial or usage error (no footer).
    Reply(String),
    /// `GET` the resource and render the list.
    List(Resource),
    /// One owner change: `POST <route>/sources` with `body`, then
    /// `POST <route>/commands` with `body` plus `source_message_id`.
    Change {
        resource: Resource,
        fields: Value,
        body: Value,
    },
}

/// A Core request failure, as the adapter's client raises it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// `ClientError`: an HTTP status outside `allowed`, or a transport outcome
    /// (`refused` means the request was not sent).
    Client {
        status: Option<u16>,
        outcome: Option<String>,
    },
    /// `OSError`.
    Io,
}

/// The binding's conversation-pinned Core session, as the adapter calls it.
pub trait LedgerTransport {
    /// One request; a status outside `allowed` is a [`TransportError::Client`].
    fn request(
        &mut self,
        method: &str,
        route: &str,
        body: Option<&Value>,
        allowed: &[u16],
    ) -> Result<(u16, Value), TransportError>;
}

/// The owner's goals or tasks command as Core requests.
pub fn goals_tasks_plan(text: &str, author: Author, binding: &str, remote_id: &str) -> GoalsPlan {
    if author != Author::Owner {
        return GoalsPlan::Reply(GOALS_DENIED.into());
    }
    match parse_goals(text) {
        Err(message) => GoalsPlan::Reply(message),
        Ok((resource, None)) => GoalsPlan::List(resource),
        Ok((resource, Some(fields))) => {
            let command = json!([binding, remote_id, [resource.route(), &fields]]);
            let command_id = identity::uuid5(GOALS_COMMAND_ID, &py_dumps(&command)).to_string();
            let mut body = fields.clone();
            body["command_id"] = Value::String(command_id);
            GoalsPlan::Change {
                resource,
                fields,
                body,
            }
        }
    }
}

/// The reply (footer included on success) to one goals or tasks command.
///
/// `binding` is the ledger scope's `remote_thread_id` (else the
/// conversation), `remote_id` the input's adapter ID; `rewrite` is the
/// ledger's text scrub applied to Core titles before rendering.
pub fn goals_tasks_reply(
    text: &str,
    author: Author,
    binding: &str,
    remote_id: &str,
    transport: &mut dyn LedgerTransport,
    rewrite: &dyn Fn(&str) -> String,
) -> String {
    let plan = goals_tasks_plan(text, author, binding, remote_id);
    let (resource, fields, outcome) = match &plan {
        GoalsPlan::Reply(message) => return message.clone(),
        GoalsPlan::List(resource @ Resource::Goals) => (
            *resource,
            None,
            read_goals(transport).map(|rows| goals_list(&rows, rewrite)),
        ),
        GoalsPlan::List(resource @ Resource::Tasks) => (
            *resource,
            None,
            read_tasks(transport).map(|rows| tasks_list(&rows, rewrite)),
        ),
        GoalsPlan::Change {
            resource,
            fields,
            body,
        } => (
            *resource,
            Some(fields),
            change(transport, *resource, fields, body.clone())
                .map(|added| confirmation(*resource, fields, added)),
        ),
    };
    match outcome {
        Ok(reply) => format!(
            "{}{}",
            chars_prefix(&reply, MAX_GOALS_REPLY_CHARS),
            goals_footer(text)
        ),
        Err(code) => goals_error(resource, fields, code),
    }
}

fn goals_footer(text: &str) -> String {
    let verb = py_split(text)
        .first()
        .map(|w| w.to_lowercase())
        .unwrap_or_default();
    format!("\n\n\u{2699}\u{fe0f} {verb} \u{b7} handled by the adapter, no model turn")
}

fn goals_error(resource: Resource, fields: Option<&Value>, code: &str) -> String {
    let goals = resource == Resource::Goals;
    let hint = if goals { "/goal" } else { "/tasks" };
    match code {
        "uncertain" => format!("I couldn't confirm whether this change was applied. Check {hint}."),
        "not_found" if !goals && fields.is_some() => format!(
            "Task T-{} wasn't found in this chat. Check /tasks.",
            fields
                .and_then(|f| f.get("task_n"))
                .map_or(String::new(), Value::to_string)
        ),
        "adapter_required" if goals => {
            "Goals require a verified WhatsApp adapter connection for this chat.".into()
        }
        "ledger_not_enrolled" if goals => "Goals are off for this chat.".into(),
        "goal_open_limit" => format!(
            "This chat already has {OPEN_GOALS_MAX} active goals. Finish or pause one first: /goal N done or /goal N pause."
        ),
        "refused" => format!(
            "Could not change that {}. Check {hint} and try again.",
            if goals { "goal" } else { "task" }
        ),
        _ if goals => "Goals are not available right now.".into(),
        _ => "Tasks are not available right now.".into(),
    }
}

type Parsed = (Resource, Option<Value>);

/// `goals_command.parse`: the resource and the change fields (`None`: list).
fn parse_goals(text: &str) -> Result<Parsed, String> {
    if char_len(text) > MAX_GOALS_COMMAND_CHARS {
        return Err(format!(
            "Goals and tasks commands can be at most {MAX_GOALS_COMMAND_CHARS} characters."
        ));
    }
    let parts = py_split(text);
    let Some((route, words)) = parts.split_first() else {
        return Err(TASK_USAGE.into());
    };
    let route = route.to_lowercase();
    let word = |i: usize| words[i].to_lowercase();
    if route == "/goal" {
        if words.is_empty() {
            return Ok((Resource::Goals, None));
        }
        if word(0) == "add" {
            let fields = add_fields(&words[1..])?;
            return Ok((
                Resource::Goals,
                Some(json!({"kind": "add", "goal_n": null, "fields": fields})),
            ));
        }
        let n = number(words[0], GOAL_USAGE, u64::from(u32::MAX))?;
        if words.len() >= 2 && word(1) == "edit" {
            let title = goal_text(&words[2..].join(" "), "Goal title", GOAL_TITLE_BYTES)?;
            return Ok((
                Resource::Goals,
                Some(json!({"kind": "edit", "goal_n": n, "fields": {"title": title}})),
            ));
        }
        if words.len() >= 3 && matches!(word(1).as_str(), "target" | "by") {
            let (field, value) = goal_aim(&words[1..].join(" ")).ok_or(GOAL_USAGE)??;
            return Ok((
                Resource::Goals,
                Some(json!({"kind": "edit", "goal_n": n, "fields": {field: value}})),
            ));
        }
        if words.len() == 2 && matches!(word(1).as_str(), "pause" | "resume" | "done" | "first") {
            let kind = match word(1).as_str() {
                "first" => "make_main".to_owned(),
                other => other.to_owned(),
            };
            return Ok((
                Resource::Goals,
                Some(json!({"kind": kind, "goal_n": n, "fields": {}})),
            ));
        }
        return Err(GOAL_USAGE.into());
    }
    if route == "/tasks" && words.is_empty() {
        return Ok((Resource::Tasks, None));
    }
    if route == "/task" && words.len() == 2 && matches!(word(1).as_str(), "done" | "drop") {
        let n = number(words[0], TASK_USAGE, i64::MAX as u64)?;
        return Ok((Resource::Tasks, Some(json!({"kind": word(1), "task_n": n}))));
    }
    Err(TASK_USAGE.into())
}

/// `[0-9]{1,19}` in `1..=maximum`, else the usage text.
fn number(word: &str, usage: &str, maximum: u64) -> Result<u64, String> {
    let digits = !word.is_empty() && word.len() <= 19 && word.bytes().all(|b| b.is_ascii_digit());
    match word.parse::<u64>() {
        Ok(value) if digits && (1..=maximum).contains(&value) => Ok(value),
        _ => Err(usage.into()),
    }
}

fn goal_text(text: &str, label: &str, maximum: usize) -> Result<String, String> {
    if text.is_empty() {
        return Err(GOAL_USAGE.into());
    }
    if !text.chars().all(is_printable) {
        return Err(format!("{label} contains an unsupported character."));
    }
    if text.len() > maximum {
        return Err(format!("{label} can be at most {maximum} UTF-8 bytes."));
    }
    Ok(text.to_owned())
}

/// `target <text>` or `by <date>` as the goal field and its value; "none"
/// clears the field. `None` when the text is neither.
fn goal_aim(text: &str) -> Option<Result<(&'static str, String), String>> {
    let (verb, value) = text.split_once(' ')?;
    let clear = value.eq_ignore_ascii_case("none");
    match verb.to_lowercase().as_str() {
        "target" if clear => Some(Ok(("target", String::new()))),
        "target" => Some(goal_text(value, "Target", GOAL_TITLE_BYTES).map(|v| ("target", v))),
        "by" if clear => Some(Ok(("due", String::new()))),
        "by" => Some(
            goal_date(value)
                .map(|v| ("due", v))
                .ok_or_else(|| GOAL_DATE_USAGE.into()),
        ),
        _ => None,
    }
}

/// `2027-01-31` or `31.1.2027` as `2027-01-31`.
fn goal_date(text: &str) -> Option<String> {
    let iso = match text.split('.').collect::<Vec<_>>()[..] {
        [day, month, year] => format!("{year}-{month:0>2}-{day:0>2}"),
        _ => text.to_owned(),
    };
    valid_date(&iso).then_some(iso)
}

/// `31 Jan 2027` for a stored `2027-01-31`.
pub(super) fn goal_day(due: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = due.splitn(3, '-').map(|part| part.parse().unwrap_or(0));
    let mut part = || parts.next().unwrap_or(0_usize);
    let (year, month, day) = (part(), part(), part());
    let month = MONTHS.get(month.wrapping_sub(1)).unwrap_or(&"?");
    format!("{day} {month} {year}")
}

/// `/goal add <title> [| target <text>] [| by <date>] [| done when <text>]`.
/// Target and date can also follow the done condition.
fn add_fields(words: &[&str]) -> Result<Value, String> {
    let joined = words.join(" ");
    let (mut title, mut condition) = split_done_when(&joined);
    let mut aims = serde_json::Map::new();
    for text in [Some(&mut title), condition.as_mut()].into_iter().flatten() {
        while let Some((rest, aim)) = text
            .rsplit_once(" | ")
            .and_then(|(rest, last)| Some((rest, goal_aim(last)?)))
        {
            let (field, value) = aim?;
            aims.insert(field.into(), value.into());
            *text = rest;
        }
    }
    let title = goal_text(title, "Goal title", GOAL_TITLE_BYTES)?;
    let done_when = match condition {
        Some(condition) => condition.to_owned(),
        None => format!("Complete: {title}"),
    };
    let done_when = goal_text(&done_when, "Done condition", GOAL_CONDITION_BYTES)?;
    let mut fields = json!({"title": title, "done_when": done_when});
    fields
        .as_object_mut()
        .into_iter()
        .for_each(|f| f.append(&mut aims));
    Ok(fields)
}

/// `re.split(r"(?:^| )\| (?ai:done when)(?: |$)", text, maxsplit=1)`.
fn split_done_when(text: &str) -> (&str, Option<&str>) {
    let marker = |at: usize| -> Option<usize> {
        let rest = text[at..].strip_prefix("| ")?;
        let start = text.len() - rest.len();
        let bytes = rest.as_bytes();
        if bytes.len() < 9 || !bytes[..9].eq_ignore_ascii_case(b"done when") {
            return None;
        }
        match bytes.get(9) {
            None => Some(start + 9),
            Some(b' ') => Some(start + 10),
            Some(_) => None,
        }
    };
    for (i, c) in text.char_indices() {
        if i == 0 {
            if let Some(end) = marker(0) {
                return (&text[..0], Some(&text[end..]));
            }
        }
        if c == ' ' {
            if let Some(end) = marker(i + 1) {
                return (&text[..i], Some(&text[end..]));
            }
        }
    }
    (text, None)
}

/// Python's `json.dumps(value, sort_keys=True, separators=(",", ":"))`.
fn py_dumps(value: &Value) -> String {
    let mut out = String::new();
    dump(value, &mut out);
    out
}

fn dump(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => dump_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                dump(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                dump_str(key, out);
                out.push(':');
                dump(&map[key], out);
            }
            out.push('}');
        }
    }
}

/// A JSON string with `ensure_ascii`: everything outside `' '..='~'` escaped.
fn dump_str(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `GoalsTasksClient._read`.
fn read_resource(
    transport: &mut dyn LedgerTransport,
    resource: Resource,
) -> Result<Value, &'static str> {
    let allowed: &[u16] = match resource {
        Resource::Goals => &[200, 403, 404, 409],
        Resource::Tasks => &[200],
    };
    match transport.request("GET", resource.route(), None, allowed) {
        Err(TransportError::Client {
            status: Some(status @ (403 | 404 | 409)),
            ..
        }) => Err(failure_code(status, None)),
        Err(_) => Err("unavailable"),
        Ok((200, value)) if value.is_object() => Ok(value),
        Ok((200, _)) => Err("invalid_response"),
        Ok((status, value)) => Err(failure_code(status, Some(&value))),
    }
}

fn read_goals(transport: &mut dyn LedgerTransport) -> Result<Vec<Value>, &'static str> {
    let value = read_resource(transport, Resource::Goals)?;
    let rows = match value.get("goals") {
        Some(Value::Array(rows)) => rows.clone(),
        _ => return Err("invalid_response"),
    };
    let valid = rows.iter().all(|row| {
        row.is_object()
            && integer(row.get("n"), 1, 1 << 53)
            && row.get("title").is_some_and(Value::is_string)
            && matches!(
                row.get("status").and_then(Value::as_str),
                Some("active" | "paused" | "done")
            )
            && row
                .get("next_step")
                .is_none_or(|v| v.is_null() || v.is_string())
    });
    if valid {
        Ok(rows)
    } else {
        Err("invalid_response")
    }
}

fn read_tasks(transport: &mut dyn LedgerTransport) -> Result<Vec<Value>, &'static str> {
    let value = read_resource(transport, Resource::Tasks)?;
    let rows = match value.get("tasks") {
        Some(Value::Array(rows)) => rows.clone(),
        _ => return Err("invalid_response"),
    };
    let i64_max = 1i128 << 63;
    let valid = int_of(value.get("open_count")) == Some(rows.len() as i128)
        && rows.iter().all(|row| {
            row.is_object()
                && integer(row.get("t_number"), 1, i64_max)
                && row.get("title").is_some_and(Value::is_string)
                && null_or(row.get("goal_n"), |v| integer(Some(v), 1, i64_max))
                && row
                    .get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| TASK_STATES.contains(&s))
                && null_or(row.get("due_ms"), |v| integer(Some(v), -i64_max, i64_max))
        });
    if valid {
        Ok(rows)
    } else {
        Err("invalid_response")
    }
}

fn null_or(value: Option<&Value>, check: impl Fn(&Value) -> bool) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(value) => check(value),
    }
}

/// A JSON integer (never a float or bool).
fn int_of(value: Option<&Value>) -> Option<i128> {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// An integer in `minimum..limit`.
fn integer(value: Option<&Value>, minimum: i128, limit: i128) -> bool {
    int_of(value).is_some_and(|i| minimum <= i && i < limit)
}

/// `goals_tasks_client.failure_code`.
fn failure_code(status: u16, value: Option<&Value>) -> &'static str {
    let code = value.and_then(|v| v.get("code")).and_then(Value::as_str);
    match (status, code) {
        (403, Some("adapter_required")) => "adapter_required",
        (409, Some("ledger_not_enrolled")) => "ledger_not_enrolled",
        (409, Some("ledger_goal_open_limit")) => "goal_open_limit",
        (404, Some("ledger_not_found")) => "not_found",
        (404, _) => "route_missing",
        (401 | 403, _) => "unavailable",
        _ => "refused",
    }
}

/// `GoalsTasksClient._post`: one retry with the same body when the receipt
/// is missing or invalid.
fn post<R>(
    transport: &mut dyn LedgerTransport,
    route: &str,
    body: &Value,
    receipt: &dyn Fn(u16, &Value) -> Result<R, &'static str>,
    source: bool,
) -> Result<R, &'static str> {
    let mut uncertain = false;
    let ambiguous = |uncertain: bool, code: &'static str| {
        if uncertain && !source {
            "uncertain"
        } else {
            code
        }
    };
    for _ in 0..2 {
        match transport.request("POST", route, Some(body), &POST_ALLOWED) {
            Ok((status @ (403 | 404 | 409), value)) => {
                return Err(ambiguous(uncertain, failure_code(status, Some(&value))));
            }
            Ok((status @ (200 | 201), value)) if value.is_object() => match receipt(status, &value)
            {
                Ok(result) => return Ok(result),
                Err("invalid_response") => {}
                Err(code) => return Err(code),
            },
            Ok(_) | Err(TransportError::Io) => {}
            Err(TransportError::Client { status, outcome }) => {
                if let Some(status @ (400 | 401 | 403 | 404 | 409 | 422)) = status {
                    return Err(ambiguous(uncertain, failure_code(status, None)));
                }
                if outcome.as_deref() == Some("refused") {
                    continue;
                }
            }
        }
        uncertain = true;
    }
    Err(ambiguous(uncertain, "unavailable"))
}

/// `GoalsTasksClient.change`: the added goal's number for `add`.
fn change(
    transport: &mut dyn LedgerTransport,
    resource: Resource,
    fields: &Value,
    mut body: Value,
) -> Result<Option<i128>, &'static str> {
    let route = resource.route();
    let source = post(
        transport,
        &format!("{route}/sources"),
        &body,
        &|_, value| source_id(value),
        true,
    )?;
    body["source_message_id"] = Value::String(source);
    let command_id = body["command_id"].clone();
    let kind = fields["kind"].as_str().unwrap_or_default().to_owned();
    let commands = format!("{route}/commands");
    if resource == Resource::Tasks {
        let task_n = fields["task_n"].to_string();
        let lifecycle = if kind == "done" {
            "completed"
        } else {
            "cancelled"
        };
        let task_receipt = |status: u16, value: &Value| {
            let task = value.get("task");
            let valid = py_eq_json(value.get("command_id"), Some(&command_id))
                && value.get("kind").and_then(Value::as_str) == Some("task.owner_edit")
                && value.get("applied").is_some_and(Value::is_boolean)
                && value.get("duplicate") == Some(&Value::Bool(status == 200))
                && integer(value.get("event_sequence"), 0, 1 << 63)
                && task.is_some_and(Value::is_object)
                && task
                    .and_then(|t| t.get("short_ref"))
                    .and_then(Value::as_str)
                    == Some(format!("T-{task_n}").as_str())
                && task
                    .and_then(|t| t.get("lifecycle"))
                    .and_then(Value::as_str)
                    == Some(lifecycle);
            if valid {
                Ok(None)
            } else {
                Err("invalid_response")
            }
        };
        return post(transport, &commands, &body, &task_receipt, false);
    }
    let expected = if kind == "make_main" {
        Some(1)
    } else {
        int_of(fields.get("goal_n"))
    };
    let goal_receipt = |status: u16, value: &Value| {
        let number = value.get("n");
        let goal = value.get("goal");
        let n = int_of(number);
        let valid = py_eq_json(value.get("command_id"), Some(&command_id))
            && value.get("kind").and_then(Value::as_str) == Some("goal.set")
            && value.get("applied").is_some_and(Value::is_boolean)
            && value.get("duplicate") == Some(&Value::Bool(status == 200))
            && integer(number, 1, 1 << 53)
            && goal.is_some_and(Value::is_object)
            && py_eq_json(goal.and_then(|g| g.get("n")), number)
            && (expected.is_none() || n == expected);
        if !valid {
            return Err("invalid_response");
        }
        Ok(if kind == "add" { n } else { None })
    };
    post(transport, &commands, &body, &goal_receipt, false)
}

/// `rust_client.identity`: a canonical, non-nil UUID string.
fn source_id(value: &Value) -> Result<String, &'static str> {
    let id = value
        .get("message_id")
        .and_then(Value::as_str)
        .ok_or("invalid_response")?;
    match Uuid::parse_str(id) {
        Ok(parsed) if !parsed.is_nil() && parsed.to_string() == id => Ok(id.to_owned()),
        _ => Err("invalid_response"),
    }
}

/// Python `==` between two JSON values (numbers by value, `True == 1`).
fn py_eq_json(a: Option<&Value>, b: Option<&Value>) -> bool {
    let a = a.unwrap_or(&Value::Null);
    let b = b.unwrap_or(&Value::Null);
    let num = |v: &Value| match v {
        Value::Bool(b) => Some(Num::Int(i128::from(*b))),
        Value::Number(n) => Some(match int_of(Some(v)) {
            Some(i) => Num::Int(i),
            None => Num::Float(n.as_f64().unwrap_or(f64::NAN)),
        }),
        _ => None,
    };
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x.equals(y),
        _ => a == b,
    }
}

fn confirmation(resource: Resource, fields: &Value, added: Option<i128>) -> String {
    let kind = fields["kind"].as_str().unwrap_or_default();
    if kind == "add" {
        let n = added.unwrap_or_default();
        return format!(
            "Added as goal {n}. Also: /goal {n} edit \u{2026}, /goal {n} target \u{2026}, /goal {n} by <date>, /goal {n} pause, /goal {n} done, /goal {n} first"
        );
    }
    if resource == Resource::Tasks {
        let state = if kind == "done" { "done" } else { "dropped" };
        return format!("Task T-{} {state}.", fields["task_n"]);
    }
    let goal_n = &fields["goal_n"];
    match kind {
        "make_main" => format!("Goal {goal_n} is now Goal 1."),
        "edit" => format!("Goal {goal_n} updated."),
        "pause" => format!("Goal {goal_n} paused."),
        "resume" => format!("Goal {goal_n} active."),
        _ => format!("Goal {goal_n} done."),
    }
}

/// `goals_command.compact`: one line, markup neutralised, at most `limit` chars.
pub(super) fn compact(text: &str, limit: usize, rewrite: &dyn Fn(&str) -> String) -> String {
    let rewritten = rewrite(&text.replace('`', "\u{ff40}").replace('~', "\u{ff5e}"));
    let mut flat = String::with_capacity(rewritten.len());
    for c in rewritten.chars() {
        if py_space(c) {
            flat.push(' ');
        } else if !is_other(c) {
            flat.push(wa_markup(c));
        }
    }
    truncate(py_split(&flat).join(" "), limit)
}

fn sentence(text: &str, rewrite: &dyn Fn(&str) -> String) -> String {
    let text = compact(text, MAX_TITLE_CHARS - 1, rewrite);
    if text.ends_with(['.', '!', '?', '\u{2026}']) {
        text
    } else {
        text + "."
    }
}

/// At most three active goals, then the paused and done ones. Rows are whole: if
/// the text is too long, next steps go first, then the last rows, which
/// `+N more` counts.
fn goals_list(rows: &[Value], rewrite: &dyn Fn(&str) -> String) -> String {
    if rows.is_empty() {
        return "Goals (0)\nTo start one: /goal add <title>".into();
    }
    let mut lines = Vec::new();
    let mut open = 0;
    let shown = rows.iter().filter(|row| {
        let active = row["status"] == "active";
        open += usize::from(active);
        !active || open <= OPEN_GOALS_MAX
    });
    for row in shown.take(GOAL_LIMIT) {
        let status = row["status"].as_str().unwrap_or_default();
        let mut status_word = status[..1].to_uppercase();
        status_word.push_str(&status[1..]);
        if status != "done" {
            if let Ok(pace) = GoalPace::deserialize(&row["pace"]) {
                status_word.push_str(", ");
                status_word.push_str(pace.label());
            }
        }
        let mut line = format!(
            "{}. {} {status_word}.",
            int_of(row.get("n")).unwrap_or_default(),
            sentence(row["title"].as_str().unwrap_or_default(), rewrite)
        );
        if let Some(target) = row["target"].as_str() {
            line.push_str(" Target: ");
            line.push_str(&sentence(target, rewrite));
        }
        if let Some(due) = row["due"].as_str() {
            line.push_str(&format!(" By {}.", goal_day(due)));
        }
        let next = row["next_step"].as_str().filter(|next| !next.is_empty());
        let next = next.map(|next| format!(" Next: {}", sentence(next, rewrite)));
        lines.push((line, next.unwrap_or_default()));
    }
    // The heading and `+N more` need less than 40.
    let mut room = MAX_GOALS_REPLY_CHARS - 40;
    let mut fits = |text: &str| {
        let left = room.checked_sub(char_len(text) + 1);
        room = left.unwrap_or(room);
        left.is_some()
    };
    let mut fitting = 0;
    while fitting < lines.len() && fits(&lines[fitting].0) {
        fitting += 1;
    }
    lines.truncate(fitting);
    let mut reply = format!("Goals ({})", rows.len());
    for (line, next) in &lines {
        reply.push('\n');
        reply.push_str(line);
        if fits(next) {
            reply.push_str(next);
        }
    }
    let hidden = rows.len() - lines.len();
    if hidden > 0 {
        reply.push_str(&format!("\n+{hidden} more"));
    }
    reply
}

/// The UTC weekday of `due_ms`, else the task's state.
fn task_due(row: &Value) -> String {
    if let Some(due) = int_of(row.get("due_ms")) {
        let seconds = due.div_euclid(1000);
        if (i128::from(DATETIME_SECONDS.0)..=i128::from(DATETIME_SECONDS.1)).contains(&seconds) {
            let days = seconds.div_euclid(86_400);
            // 1970-01-01 was a Thursday.
            return WEEKDAYS[(days + 3).rem_euclid(7) as usize].to_owned();
        }
    }
    compact(row["state"].as_str().unwrap_or_default(), 24, &|t: &str| {
        t.to_owned()
    })
}

fn tasks_list(rows: &[Value], rewrite: &dyn Fn(&str) -> String) -> String {
    let count = rows.len();
    let mut lines = vec![format!("Open tasks ({count})")];
    let shown = &rows[..count.min(TASK_LIMIT)];
    for row in shown {
        let goal = match int_of(row.get("goal_n")) {
            Some(n) if n != 0 => format!("G{n}"),
            _ => "\u{2013}".to_owned(),
        };
        let title = compact(
            row["title"].as_str().unwrap_or_default(),
            MAX_TITLE_CHARS,
            rewrite,
        );
        lines.push(format!(
            "{goal} \u{b7} T-{} {title} \u{b7} {}",
            int_of(row.get("t_number")).unwrap_or_default(),
            task_due(row)
        ));
    }
    if count > shown.len() {
        lines.push(format!("+{} more", count - shown.len()));
    }
    if let (Some(first), Some(last)) = (shown.first(), shown.last()) {
        let state = |row: &&Value| row.get("state").and_then(Value::as_str).map(str::to_owned);
        let done = shown
            .iter()
            .find(|row| {
                state(row).as_deref() == Some("planned")
                    && row.get("due_ms").is_none_or(Value::is_null)
            })
            .unwrap_or(first);
        let drop = shown
            .iter()
            .find(|row| state(row).as_deref() == Some("stalled"))
            .unwrap_or(last);
        lines.push(format!(
            "Also: /task {} done \u{b7} /task {} drop",
            int_of(done.get("t_number")).unwrap_or_default(),
            int_of(drop.get("t_number")).unwrap_or_default()
        ));
    }
    lines.join("\n")
}

// ------------------------------------------------------------------ /caps

/// Core route (under `/api/v2/conversations/{id}`) whose `text` answers `/caps`.
pub const CAPS_ROUTE: &str = "/capabilities/caps";
const CAPS_DENIED: &str = "Only the verified WhatsApp owner of this chat can use /caps.";
const CAPS_UNAVAILABLE: &str = "Capabilities are unavailable right now.";

/// The `/caps` reply (no footer) from Core's `{"text": ...}` (`None`: the
/// read failed). Core is read only for the owner.
pub fn caps_reply(author: Author, response: Option<&Value>) -> String {
    if author != Author::Owner {
        return CAPS_DENIED.into();
    }
    match response.and_then(|v| v.get("text")).and_then(Value::as_str) {
        Some(text) if !py_strip(text).is_empty() => text.to_owned(),
        _ => CAPS_UNAVAILABLE.into(),
    }
}

// ------------------------------------------------------------------ /lanes

/// The host's lanes export (`ORKESTR_LANES_FILE` overrides it). The caller
/// opens it without following links and passes it on only when it is a
/// regular file owned by root or `orkestr` that group and others cannot write.
pub const LANES_FILE: &str = "/var/lib/orkestr-coordinator/lanes.json";
/// Largest lanes export read.
pub const LANES_MAX_FILE_BYTES: usize = 2_000_000;
const LANES_FOOTER: &str =
    "\n\n\u{2699}\u{fe0f} /lanes \u{b7} handled by the adapter, no model turn";
const LANES_DENIED: &str = "Only the verified WhatsApp owner of this chat can use /lanes.";
const LANES_UNAVAILABLE: &str = "Coordinator lanes are unavailable right now.";
const LANE_ORDER: [&str; 5] = ["Working", "Waiting", "Stalled?", "No output", "Idle"];
const MAX_LANES_REPLY_CHARS: usize = 4000;
const MAX_LANE_NAME_CHARS: usize = 60;
const MAX_LANE_TEXT_CHARS: usize = 120;
/// Seconds glibc `localtime` can express (its year is an `int`).
const LOCALTIME_SECONDS: (i128, i128) = (-67_768_040_609_740_800, 67_768_036_191_676_799);

/// The `/lanes` reply (footer included).
///
/// `file` is the trusted lanes export (`None`: missing, unreadable or
/// untrusted); an expired or malformed export is unavailable, never stale.
/// `utc_offset` gives the local UTC offset in seconds at a UTC second.
pub fn lanes_reply(
    author: Author,
    file: Option<&[u8]>,
    now: f64,
    utc_offset: &dyn Fn(i64) -> i64,
) -> String {
    let text = if author != Author::Owner {
        LANES_DENIED.to_owned()
    } else {
        render_lanes(file, now, utc_offset).unwrap_or_else(|| LANES_UNAVAILABLE.to_owned())
    };
    text + LANES_FOOTER
}

fn load_lanes(file: Option<&[u8]>, now: f64) -> Option<PyJson> {
    let bytes = file?;
    if bytes.len() > LANES_MAX_FILE_BYTES {
        return None;
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let doc: PyJson = serde_json::from_slice(bytes).ok()?;
    let finite = |v: Option<&PyJson>| v.and_then(PyJson::as_f64);
    let valid = matches!(doc, PyJson::Dict(_))
        && py_eq(doc.field("schema"), Some(&PyJson::Int(1)))
        && doc.field("available") == Some(&PyJson::Bool(true))
        && finite(doc.field("expires_at")).is_some_and(|t| t >= now)
        && matches!(doc.field("lanes"), Some(PyJson::List(_)))
        && finite(doc.field("generated_at")).is_some();
    valid.then_some(doc)
}

/// `HH:MM` local time, or `None` where Python's `time.localtime` fails.
fn clock(ts: &PyJson, utc_offset: &dyn Fn(i64) -> i64) -> Option<String> {
    let seconds = match ts {
        PyJson::Int(i) => *i,
        PyJson::Float(f) if f.is_finite() && f.abs() < 1e19 => f.floor() as i128,
        _ => return None,
    };
    if !(LOCALTIME_SECONDS.0..=LOCALTIME_SECONDS.1).contains(&seconds) {
        return None;
    }
    let utc = seconds as i64;
    let day = (utc + utc_offset(utc)).rem_euclid(86_400);
    Some(format!("{:02}:{:02}", day / 3600, day % 3600 / 60))
}

/// `lanes_command.clean`: one line, no controls or bidi marks, markup
/// neutralised, at most `limit` chars.
fn clean(value: &str, limit: usize) -> String {
    let mut flat = String::with_capacity(value.len());
    for c in value.chars() {
        if py_space(c) {
            flat.push(' ');
        } else if !is_bidi(c) && !is_other(c) {
            flat.push(wa_markup(c));
        }
    }
    truncate(py_split(&flat).join(" "), limit)
}

fn is_bidi(c: char) -> bool {
    matches!(
        c as u32,
        0x202a..=0x202e | 0x2066..=0x2069 | 0x200e | 0x200f | 0x061c
    )
}

fn render_lanes(file: Option<&[u8]>, now: f64, utc_offset: &dyn Fn(i64) -> i64) -> Option<String> {
    let doc = load_lanes(file, now)?;
    let mut lines = vec![format!(
        "Coordinator lanes ({})",
        clock(doc.field("generated_at")?, utc_offset)?
    )];
    let Some(PyJson::List(entries)) = doc.field("lanes") else {
        return None;
    };
    let mut lanes: Vec<&PyJson> = entries
        .iter()
        .filter(|lane| matches!(lane.field("name"), Some(PyJson::Str(_))))
        .collect();
    let rank = |lane: &&PyJson| match lane.field("state") {
        Some(PyJson::Str(state)) => LANE_ORDER
            .iter()
            .position(|s| s == state)
            .unwrap_or(LANE_ORDER.len()),
        _ => LANE_ORDER.len(),
    };
    lanes.sort_by_key(rank);
    let mut body: Vec<Vec<String>> = Vec::new();
    for (i, lane) in lanes.iter().enumerate() {
        let raw = lane
            .field("state")
            .map_or("None".to_owned(), PyJson::py_str);
        let mut state = clean(&raw, MAX_LANE_NAME_CHARS);
        let minutes = match lane.field("no_output_minutes") {
            Some(PyJson::Int(m)) => Some(*m),
            Some(PyJson::Bool(b)) => Some(i128::from(*b)),
            _ => None,
        };
        if let (true, Some(minutes)) = (state == "No output", minutes) {
            state = format!("no output {minutes}m");
        } else if let (true, Some(PyJson::Str(waiting))) =
            (state == "Waiting", lane.field("waiting_on"))
        {
            state = format!("waiting ({})", clean(waiting, MAX_LANE_TEXT_CHARS));
        } else {
            state = state.to_lowercase();
        }
        let since = match lane.field("since") {
            Some(ts) if ts.as_f64().is_some() => format!(" since {}", clock(ts, utc_offset)?),
            _ => String::new(),
        };
        let name = lane.field("name").map(PyJson::py_str).unwrap_or_default();
        let mut block = vec![format!(
            "{} {}: {state}{since}",
            i + 1,
            clean(&name, MAX_LANE_NAME_CHARS)
        )];
        if let Some(PyJson::Str(next)) = lane.field("next") {
            block.push(format!("   Next: {}", clean(next, MAX_LANE_TEXT_CHARS)));
        }
        body.push(block);
    }
    if lanes.is_empty() {
        lines.push("No open lanes.".into());
    }
    let extra: Vec<String> = [("shell_jobs", "shell jobs"), ("monitors", "monitors")]
        .iter()
        .filter_map(|(key, label)| match doc.field(key) {
            Some(PyJson::Int(n)) if *n != 0 => Some(format!("{n} {label}")),
            _ => None,
        })
        .collect();
    let tail: Vec<String> = if extra.is_empty() {
        Vec::new()
    } else {
        vec![format!("+{}", extra.join(", "))]
    };
    // Whole lanes only, with an explicit marker for what did not fit.
    let assemble = |index: usize| {
        let mut parts = lines.clone();
        parts.extend(body[..index].iter().flatten().cloned());
        if index < body.len() {
            parts.push(format!("(+{} more)", body.len() - index));
        }
        parts.extend(tail.iter().cloned());
        parts.join("\n")
    };
    let mut kept = 0;
    for index in 0..=body.len() {
        if char_len(&assemble(index)) <= MAX_LANES_REPLY_CHARS {
            kept = index;
        }
    }
    Some(chars_prefix(&assemble(kept), MAX_LANES_REPLY_CHARS).to_owned())
}

// ------------------------------------------------------------------ JSON with Python semantics

/// A JSON value as Python's `json.loads` returns it: objects keep their
/// order (a repeated key keeps its first position and last value).
#[derive(Clone, Debug, PartialEq)]
pub enum PyJson {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    List(Vec<PyJson>),
    Dict(Vec<(String, PyJson)>),
}

#[derive(Clone, Copy, Debug)]
enum Num {
    Int(i128),
    Float(f64),
}

impl Num {
    fn equals(self, other: Num) -> bool {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => a == b,
            (a, b) => a.as_f64() == b.as_f64(),
        }
    }

    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }
}

impl PyJson {
    /// Parse like `json.loads`; `Err` is Python's message where it is known.
    pub fn parse(text: &str) -> Result<Self, String> {
        py_json_loads(text)
    }

    /// `dict.get` on a dict; `AttributeError` on anything else.
    fn get(&self, key: &str) -> PyResult<Option<&PyJson>> {
        match self {
            PyJson::Dict(_) => Ok(self.field(key)),
            _ => Err("AttributeError"),
        }
    }

    /// A dict's value for `key` (`None` for a missing key or a non-dict).
    fn field(&self, key: &str) -> Option<&PyJson> {
        match self {
            PyJson::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn truthy(&self) -> bool {
        match self {
            PyJson::Null => false,
            PyJson::Bool(b) => *b,
            PyJson::Int(i) => *i != 0,
            PyJson::Float(f) => *f != 0.0,
            PyJson::Str(s) => !s.is_empty(),
            PyJson::List(items) => !items.is_empty(),
            PyJson::Dict(items) => !items.is_empty(),
        }
    }

    /// An int or float (never a bool).
    fn as_f64(&self) -> Option<f64> {
        match self {
            PyJson::Int(i) => Some(*i as f64),
            PyJson::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// A number in Python's sense, where `True == 1`.
    fn number(&self) -> Option<Num> {
        match self {
            PyJson::Bool(b) => Some(Num::Int(i128::from(*b))),
            PyJson::Int(i) => Some(Num::Int(*i)),
            PyJson::Float(f) => Some(Num::Float(*f)),
            _ => None,
        }
    }

    /// Python's `str(value)`.
    fn py_str(&self) -> String {
        match self {
            PyJson::Str(s) => s.clone(),
            other => other.py_repr(),
        }
    }

    /// Python's `repr(value)`.
    fn py_repr(&self) -> String {
        match self {
            PyJson::Null => "None".into(),
            PyJson::Bool(true) => "True".into(),
            PyJson::Bool(false) => "False".into(),
            PyJson::Int(i) => i.to_string(),
            PyJson::Float(f) => py_float_repr(*f),
            PyJson::Str(s) => py_repr_str(s),
            PyJson::List(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(PyJson::py_repr)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            PyJson::Dict(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|(k, v)| format!("{}: {}", py_repr_str(k), v.py_repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

impl From<&Value> for PyJson {
    fn from(value: &Value) -> Self {
        match value {
            Value::Null => PyJson::Null,
            Value::Bool(b) => PyJson::Bool(*b),
            Value::Number(n) => match int_of(Some(value)) {
                Some(i) => PyJson::Int(i),
                None => PyJson::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Value::String(s) => PyJson::Str(s.clone()),
            Value::Array(items) => PyJson::List(items.iter().map(PyJson::from).collect()),
            Value::Object(map) => {
                PyJson::Dict(map.iter().map(|(k, v)| (k.clone(), v.into())).collect())
            }
        }
    }
}

impl<'de> Deserialize<'de> for PyJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PyJsonVisitor)
    }
}

struct PyJsonVisitor;

impl<'de> Visitor<'de> for PyJsonVisitor {
    type Value = PyJson;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<PyJson, E> {
        Ok(PyJson::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<PyJson, E> {
        Ok(PyJson::Int(i128::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<PyJson, E> {
        Ok(PyJson::Int(i128::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<PyJson, E> {
        Ok(PyJson::Float(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<PyJson, E> {
        Ok(PyJson::Str(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<PyJson, E> {
        Ok(PyJson::Str(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<PyJson, E> {
        Ok(PyJson::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<PyJson, E> {
        Ok(PyJson::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PyJson, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(PyJson::List(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PyJson, A::Error> {
        let mut items: Vec<(String, PyJson)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, PyJson>()? {
            match items.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => items.push((key, value)),
            }
        }
        Ok(PyJson::Dict(items))
    }
}

/// `json.loads` with Python's error text for a missing value, extra data and
/// a byte order mark.
fn py_json_loads(text: &str) -> Result<PyJson, String> {
    if text.starts_with('\u{feff}') {
        return Err(json_error(
            "Unexpected UTF-8 BOM (decode using utf-8-sig)",
            text,
            0,
        ));
    }
    let json_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    let start = text.len() - text.trim_start_matches(json_space).len();
    let value_text = &text[start..];
    let starts = ["null", "true", "false", "NaN", "Infinity", "-Infinity"];
    let value_start = match value_text.chars().next() {
        Some('"' | '{' | '[') => true,
        Some('-') => {
            value_text[1..].starts_with(|c: char| c.is_ascii_digit())
                || value_text.starts_with("-Infinity")
        }
        Some(c) if c.is_ascii_digit() => true,
        Some(_) => starts.iter().any(|s| value_text.starts_with(s)),
        None => false,
    };
    if !value_start {
        return Err(json_error(
            "Expecting value",
            text,
            char_len(&text[..start]),
        ));
    }
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<PyJson>();
    match stream.next() {
        Some(Ok(value)) => {
            let end = stream.byte_offset();
            let rest = &text[end..];
            let skipped = rest.len() - rest.trim_start_matches(json_space).len();
            if skipped < rest.len() {
                return Err(json_error(
                    "Extra data",
                    text,
                    char_len(&text[..end + skipped]),
                ));
            }
            Ok(value)
        }
        Some(Err(error)) => Err(error.to_string()),
        None => Err(json_error(
            "Expecting value",
            text,
            char_len(&text[..start]),
        )),
    }
}

/// `json.JSONDecodeError` text: `<msg>: line L column C (char P)`.
fn json_error(message: &str, doc: &str, pos: usize) -> String {
    let before: Vec<char> = doc.chars().take(pos).collect();
    let line = before.iter().filter(|c| **c == '\n').count() + 1;
    let column = match before.iter().rposition(|c| *c == '\n') {
        Some(i) => pos - i,
        None => pos + 1,
    };
    format!("{message}: line {line} column {column} (char {pos})")
}

fn truthy(value: Option<&PyJson>) -> bool {
    value.is_some_and(PyJson::truthy)
}

/// Python's `str(value or default)`.
fn or_str(value: Option<&PyJson>, default: &str) -> String {
    match value {
        Some(value) if value.truthy() => value.py_str(),
        _ => default.to_owned(),
    }
}

/// Python's `str(value)`, where a missing value is `None`.
fn py_str_of(value: Option<&PyJson>) -> String {
    value.map_or_else(|| "None".to_owned(), PyJson::py_str)
}

/// `(value or {}).get(key)`.
fn or_get<'a>(value: Option<&'a PyJson>, key: &str) -> PyResult<Option<&'a PyJson>> {
    match value {
        Some(value) if value.truthy() => value.get(key),
        _ => Ok(None),
    }
}

fn is_str(value: Option<&PyJson>, text: &str) -> bool {
    matches!(value, Some(PyJson::Str(s)) if s == text)
}

/// Python `==` (numbers by value, `True == 1`; a missing value is `None`).
fn py_eq(a: Option<&PyJson>, b: Option<&PyJson>) -> bool {
    let a = a.unwrap_or(&PyJson::Null);
    let b = b.unwrap_or(&PyJson::Null);
    match (a.number(), b.number()) {
        (Some(x), Some(y)) => x.equals(y),
        _ => a == b,
    }
}

/// Python's float `repr`: shortest round trip, exponent outside `1e-4..1e16`.
fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.into();
    }
    let sci = format!("{value:e}");
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exponent: i64 = exponent.parse().unwrap_or(0);
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exponent + 1;
    let body = if -4 < point && point <= 16 {
        if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if point as usize >= digits.len() {
            format!("{digits}{}.0", "0".repeat(point as usize - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        }
    } else {
        let fraction = if digits.len() > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        let e = point - 1;
        format!(
            "{}{fraction}e{}{:02}",
            &digits[..1],
            if e < 0 { '-' } else { '+' },
            e.abs()
        )
    };
    if negative {
        format!("-{body}")
    } else {
        body
    }
}

/// Python's `repr(str)`.
fn py_repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        let code = c as u32;
        match c {
            _ if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if code < 0x20 || code == 0x7f => {
                let _ = write!(out, "\\x{code:02x}");
            }
            _ if code < 0x7f || is_printable(c) => out.push(c),
            _ if code <= 0xff => {
                let _ = write!(out, "\\x{code:02x}");
            }
            _ if code <= 0xffff => {
                let _ = write!(out, "\\u{code:04x}");
            }
            _ => {
                let _ = write!(out, "\\U{code:08x}");
            }
        }
    }
    out.push(quote);
    out
}

// ------------------------------------------------------------------ Python text semantics

/// Python's `str.isspace` (Unicode 15.0).
fn py_space(c: char) -> bool {
    matches!(
        c as u32,
        0x09..=0x0d
            | 0x1c..=0x20
            | 0x85
            | 0xa0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
    )
}

fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

fn py_lstrip(text: &str) -> &str {
    text.trim_start_matches(py_space)
}

fn py_rstrip(text: &str) -> &str {
    text.trim_end_matches(py_space)
}

/// Python's `str.split()`.
fn py_split(text: &str) -> Vec<&str> {
    text.split(py_space).filter(|w| !w.is_empty()).collect()
}

/// Python's `str.splitlines()`.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            lines.push(&text[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Python's `text[:n]` on code points.
fn chars_prefix(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// At most `limit` chars, cut with `…`.
fn truncate(text: String, limit: usize) -> String {
    if char_len(&text) <= limit {
        return text;
    }
    format!(
        "{}\u{2026}",
        py_rstrip(chars_prefix(&text, limit.saturating_sub(1)))
    )
}

/// `WA_MARKUP`: WhatsApp markup characters as full-width lookalikes.
fn wa_markup(c: char) -> char {
    match c {
        '*' => '\u{ff0a}',
        '_' => '\u{ff3f}',
        '~' => '\u{ff5e}',
        '`' => '\u{ff40}',
        '[' => '\u{ff3b}',
        ']' => '\u{ff3d}',
        '>' => '\u{ff1e}',
        '@' => '\u{ff20}',
        other => other,
    }
}

/// Python's `str.isprintable` for one char.
fn is_printable(c: char) -> bool {
    // Separators (Zs, Zl, Zp) are the whitespace that is not a control.
    let separator = py_space(c) && !matches!(c as u32, 0x09..=0x0d | 0x1c..=0x1f | 0x85);
    c == ' ' || !(is_other(c) || separator)
}

/// Unicode general category `C*` (Cc, Cf, Cs, Co, Cn) as Python's
/// `unicodedata` 15.0 has it.
fn is_other(c: char) -> bool {
    let code = c as u32;
    let pairs = OTHER_RANGES.len() / 2;
    let (mut lo, mut hi) = (0, pairs);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if OTHER_RANGES[2 * mid] <= code {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo > 0 && code <= OTHER_RANGES[2 * (lo - 1) + 1]
}

/// Inclusive `[first, last]` pairs of category `C*` code points.
#[rustfmt::skip]
const OTHER_RANGES: &[u32] = &[
    0x0, 0x1F, 0x7F, 0x9F, 0xAD, 0xAD, 0x378, 0x379, 0x380, 0x383, 0x38B, 0x38B, 0x38D, 0x38D,
    0x3A2, 0x3A2, 0x530, 0x530, 0x557, 0x558, 0x58B, 0x58C, 0x590, 0x590, 0x5C8, 0x5CF, 0x5EB,
    0x5EE, 0x5F5, 0x605, 0x61C, 0x61C, 0x6DD, 0x6DD, 0x70E, 0x70F, 0x74B, 0x74C, 0x7B2, 0x7BF,
    0x7FB, 0x7FC, 0x82E, 0x82F, 0x83F, 0x83F, 0x85C, 0x85D, 0x85F, 0x85F, 0x86B, 0x86F, 0x88F,
    0x897, 0x8E2, 0x8E2, 0x984, 0x984, 0x98D, 0x98E, 0x991, 0x992, 0x9A9, 0x9A9, 0x9B1, 0x9B1,
    0x9B3, 0x9B5, 0x9BA, 0x9BB, 0x9C5, 0x9C6, 0x9C9, 0x9CA, 0x9CF, 0x9D6, 0x9D8, 0x9DB, 0x9DE,
    0x9DE, 0x9E4, 0x9E5, 0x9FF, 0xA00, 0xA04, 0xA04, 0xA0B, 0xA0E, 0xA11, 0xA12, 0xA29, 0xA29,
    0xA31, 0xA31, 0xA34, 0xA34, 0xA37, 0xA37, 0xA3A, 0xA3B, 0xA3D, 0xA3D, 0xA43, 0xA46, 0xA49,
    0xA4A, 0xA4E, 0xA50, 0xA52, 0xA58, 0xA5D, 0xA5D, 0xA5F, 0xA65, 0xA77, 0xA80, 0xA84, 0xA84,
    0xA8E, 0xA8E, 0xA92, 0xA92, 0xAA9, 0xAA9, 0xAB1, 0xAB1, 0xAB4, 0xAB4, 0xABA, 0xABB, 0xAC6,
    0xAC6, 0xACA, 0xACA, 0xACE, 0xACF, 0xAD1, 0xADF, 0xAE4, 0xAE5, 0xAF2, 0xAF8, 0xB00, 0xB00,
    0xB04, 0xB04, 0xB0D, 0xB0E, 0xB11, 0xB12, 0xB29, 0xB29, 0xB31, 0xB31, 0xB34, 0xB34, 0xB3A,
    0xB3B, 0xB45, 0xB46, 0xB49, 0xB4A, 0xB4E, 0xB54, 0xB58, 0xB5B, 0xB5E, 0xB5E, 0xB64, 0xB65,
    0xB78, 0xB81, 0xB84, 0xB84, 0xB8B, 0xB8D, 0xB91, 0xB91, 0xB96, 0xB98, 0xB9B, 0xB9B, 0xB9D,
    0xB9D, 0xBA0, 0xBA2, 0xBA5, 0xBA7, 0xBAB, 0xBAD, 0xBBA, 0xBBD, 0xBC3, 0xBC5, 0xBC9, 0xBC9,
    0xBCE, 0xBCF, 0xBD1, 0xBD6, 0xBD8, 0xBE5, 0xBFB, 0xBFF, 0xC0D, 0xC0D, 0xC11, 0xC11, 0xC29,
    0xC29, 0xC3A, 0xC3B, 0xC45, 0xC45, 0xC49, 0xC49, 0xC4E, 0xC54, 0xC57, 0xC57, 0xC5B, 0xC5C,
    0xC5E, 0xC5F, 0xC64, 0xC65, 0xC70, 0xC76, 0xC8D, 0xC8D, 0xC91, 0xC91, 0xCA9, 0xCA9, 0xCB4,
    0xCB4, 0xCBA, 0xCBB, 0xCC5, 0xCC5, 0xCC9, 0xCC9, 0xCCE, 0xCD4, 0xCD7, 0xCDC, 0xCDF, 0xCDF,
    0xCE4, 0xCE5, 0xCF0, 0xCF0, 0xCF4, 0xCFF, 0xD0D, 0xD0D, 0xD11, 0xD11, 0xD45, 0xD45, 0xD49,
    0xD49, 0xD50, 0xD53, 0xD64, 0xD65, 0xD80, 0xD80, 0xD84, 0xD84, 0xD97, 0xD99, 0xDB2, 0xDB2,
    0xDBC, 0xDBC, 0xDBE, 0xDBF, 0xDC7, 0xDC9, 0xDCB, 0xDCE, 0xDD5, 0xDD5, 0xDD7, 0xDD7, 0xDE0,
    0xDE5, 0xDF0, 0xDF1, 0xDF5, 0xE00, 0xE3B, 0xE3E, 0xE5C, 0xE80, 0xE83, 0xE83, 0xE85, 0xE85,
    0xE8B, 0xE8B, 0xEA4, 0xEA4, 0xEA6, 0xEA6, 0xEBE, 0xEBF, 0xEC5, 0xEC5, 0xEC7, 0xEC7, 0xECF,
    0xECF, 0xEDA, 0xEDB, 0xEE0, 0xEFF, 0xF48, 0xF48, 0xF6D, 0xF70, 0xF98, 0xF98, 0xFBD, 0xFBD,
    0xFCD, 0xFCD, 0xFDB, 0xFFF, 0x10C6, 0x10C6, 0x10C8, 0x10CC, 0x10CE, 0x10CF, 0x1249, 0x1249,
    0x124E, 0x124F, 0x1257, 0x1257, 0x1259, 0x1259, 0x125E, 0x125F, 0x1289, 0x1289, 0x128E, 0x128F,
    0x12B1, 0x12B1, 0x12B6, 0x12B7, 0x12BF, 0x12BF, 0x12C1, 0x12C1, 0x12C6, 0x12C7, 0x12D7, 0x12D7,
    0x1311, 0x1311, 0x1316, 0x1317, 0x135B, 0x135C, 0x137D, 0x137F, 0x139A, 0x139F, 0x13F6, 0x13F7,
    0x13FE, 0x13FF, 0x169D, 0x169F, 0x16F9, 0x16FF, 0x1716, 0x171E, 0x1737, 0x173F, 0x1754, 0x175F,
    0x176D, 0x176D, 0x1771, 0x1771, 0x1774, 0x177F, 0x17DE, 0x17DF, 0x17EA, 0x17EF, 0x17FA, 0x17FF,
    0x180E, 0x180E, 0x181A, 0x181F, 0x1879, 0x187F, 0x18AB, 0x18AF, 0x18F6, 0x18FF, 0x191F, 0x191F,
    0x192C, 0x192F, 0x193C, 0x193F, 0x1941, 0x1943, 0x196E, 0x196F, 0x1975, 0x197F, 0x19AC, 0x19AF,
    0x19CA, 0x19CF, 0x19DB, 0x19DD, 0x1A1C, 0x1A1D, 0x1A5F, 0x1A5F, 0x1A7D, 0x1A7E, 0x1A8A, 0x1A8F,
    0x1A9A, 0x1A9F, 0x1AAE, 0x1AAF, 0x1ACF, 0x1AFF, 0x1B4D, 0x1B4F, 0x1B7F, 0x1B7F, 0x1BF4, 0x1BFB,
    0x1C38, 0x1C3A, 0x1C4A, 0x1C4C, 0x1C89, 0x1C8F, 0x1CBB, 0x1CBC, 0x1CC8, 0x1CCF, 0x1CFB, 0x1CFF,
    0x1F16, 0x1F17, 0x1F1E, 0x1F1F, 0x1F46, 0x1F47, 0x1F4E, 0x1F4F, 0x1F58, 0x1F58, 0x1F5A, 0x1F5A,
    0x1F5C, 0x1F5C, 0x1F5E, 0x1F5E, 0x1F7E, 0x1F7F, 0x1FB5, 0x1FB5, 0x1FC5, 0x1FC5, 0x1FD4, 0x1FD5,
    0x1FDC, 0x1FDC, 0x1FF0, 0x1FF1, 0x1FF5, 0x1FF5, 0x1FFF, 0x1FFF, 0x200B, 0x200F, 0x202A, 0x202E,
    0x2060, 0x206F, 0x2072, 0x2073, 0x208F, 0x208F, 0x209D, 0x209F, 0x20C1, 0x20CF, 0x20F1, 0x20FF,
    0x218C, 0x218F, 0x2427, 0x243F, 0x244B, 0x245F, 0x2B74, 0x2B75, 0x2B96, 0x2B96, 0x2CF4, 0x2CF8,
    0x2D26, 0x2D26, 0x2D28, 0x2D2C, 0x2D2E, 0x2D2F, 0x2D68, 0x2D6E, 0x2D71, 0x2D7E, 0x2D97, 0x2D9F,
    0x2DA7, 0x2DA7, 0x2DAF, 0x2DAF, 0x2DB7, 0x2DB7, 0x2DBF, 0x2DBF, 0x2DC7, 0x2DC7, 0x2DCF, 0x2DCF,
    0x2DD7, 0x2DD7, 0x2DDF, 0x2DDF, 0x2E5E, 0x2E7F, 0x2E9A, 0x2E9A, 0x2EF4, 0x2EFF, 0x2FD6, 0x2FEF,
    0x2FFC, 0x2FFF, 0x3040, 0x3040, 0x3097, 0x3098, 0x3100, 0x3104, 0x3130, 0x3130, 0x318F, 0x318F,
    0x31E4, 0x31EF, 0x321F, 0x321F, 0xA48D, 0xA48F, 0xA4C7, 0xA4CF, 0xA62C, 0xA63F, 0xA6F8, 0xA6FF,
    0xA7CB, 0xA7CF, 0xA7D2, 0xA7D2, 0xA7D4, 0xA7D4, 0xA7DA, 0xA7F1, 0xA82D, 0xA82F, 0xA83A, 0xA83F,
    0xA878, 0xA87F, 0xA8C6, 0xA8CD, 0xA8DA, 0xA8DF, 0xA954, 0xA95E, 0xA97D, 0xA97F, 0xA9CE, 0xA9CE,
    0xA9DA, 0xA9DD, 0xA9FF, 0xA9FF, 0xAA37, 0xAA3F, 0xAA4E, 0xAA4F, 0xAA5A, 0xAA5B, 0xAAC3, 0xAADA,
    0xAAF7, 0xAB00, 0xAB07, 0xAB08, 0xAB0F, 0xAB10, 0xAB17, 0xAB1F, 0xAB27, 0xAB27, 0xAB2F, 0xAB2F,
    0xAB6C, 0xAB6F, 0xABEE, 0xABEF, 0xABFA, 0xABFF, 0xD7A4, 0xD7AF, 0xD7C7, 0xD7CA, 0xD7FC, 0xF8FF,
    0xFA6E, 0xFA6F, 0xFADA, 0xFAFF, 0xFB07, 0xFB12, 0xFB18, 0xFB1C, 0xFB37, 0xFB37, 0xFB3D, 0xFB3D,
    0xFB3F, 0xFB3F, 0xFB42, 0xFB42, 0xFB45, 0xFB45, 0xFBC3, 0xFBD2, 0xFD90, 0xFD91, 0xFDC8, 0xFDCE,
    0xFDD0, 0xFDEF, 0xFE1A, 0xFE1F, 0xFE53, 0xFE53, 0xFE67, 0xFE67, 0xFE6C, 0xFE6F, 0xFE75, 0xFE75,
    0xFEFD, 0xFF00, 0xFFBF, 0xFFC1, 0xFFC8, 0xFFC9, 0xFFD0, 0xFFD1, 0xFFD8, 0xFFD9, 0xFFDD, 0xFFDF,
    0xFFE7, 0xFFE7, 0xFFEF, 0xFFFB, 0xFFFE, 0xFFFF, 0x1000C, 0x1000C, 0x10027, 0x10027, 0x1003B,
    0x1003B, 0x1003E, 0x1003E, 0x1004E, 0x1004F, 0x1005E, 0x1007F, 0x100FB, 0x100FF, 0x10103,
    0x10106, 0x10134, 0x10136, 0x1018F, 0x1018F, 0x1019D, 0x1019F, 0x101A1, 0x101CF, 0x101FE,
    0x1027F, 0x1029D, 0x1029F, 0x102D1, 0x102DF, 0x102FC, 0x102FF, 0x10324, 0x1032C, 0x1034B,
    0x1034F, 0x1037B, 0x1037F, 0x1039E, 0x1039E, 0x103C4, 0x103C7, 0x103D6, 0x103FF, 0x1049E,
    0x1049F, 0x104AA, 0x104AF, 0x104D4, 0x104D7, 0x104FC, 0x104FF, 0x10528, 0x1052F, 0x10564,
    0x1056E, 0x1057B, 0x1057B, 0x1058B, 0x1058B, 0x10593, 0x10593, 0x10596, 0x10596, 0x105A2,
    0x105A2, 0x105B2, 0x105B2, 0x105BA, 0x105BA, 0x105BD, 0x105FF, 0x10737, 0x1073F, 0x10756,
    0x1075F, 0x10768, 0x1077F, 0x10786, 0x10786, 0x107B1, 0x107B1, 0x107BB, 0x107FF, 0x10806,
    0x10807, 0x10809, 0x10809, 0x10836, 0x10836, 0x10839, 0x1083B, 0x1083D, 0x1083E, 0x10856,
    0x10856, 0x1089F, 0x108A6, 0x108B0, 0x108DF, 0x108F3, 0x108F3, 0x108F6, 0x108FA, 0x1091C,
    0x1091E, 0x1093A, 0x1093E, 0x10940, 0x1097F, 0x109B8, 0x109BB, 0x109D0, 0x109D1, 0x10A04,
    0x10A04, 0x10A07, 0x10A0B, 0x10A14, 0x10A14, 0x10A18, 0x10A18, 0x10A36, 0x10A37, 0x10A3B,
    0x10A3E, 0x10A49, 0x10A4F, 0x10A59, 0x10A5F, 0x10AA0, 0x10ABF, 0x10AE7, 0x10AEA, 0x10AF7,
    0x10AFF, 0x10B36, 0x10B38, 0x10B56, 0x10B57, 0x10B73, 0x10B77, 0x10B92, 0x10B98, 0x10B9D,
    0x10BA8, 0x10BB0, 0x10BFF, 0x10C49, 0x10C7F, 0x10CB3, 0x10CBF, 0x10CF3, 0x10CF9, 0x10D28,
    0x10D2F, 0x10D3A, 0x10E5F, 0x10E7F, 0x10E7F, 0x10EAA, 0x10EAA, 0x10EAE, 0x10EAF, 0x10EB2,
    0x10EFC, 0x10F28, 0x10F2F, 0x10F5A, 0x10F6F, 0x10F8A, 0x10FAF, 0x10FCC, 0x10FDF, 0x10FF7,
    0x10FFF, 0x1104E, 0x11051, 0x11076, 0x1107E, 0x110BD, 0x110BD, 0x110C3, 0x110CF, 0x110E9,
    0x110EF, 0x110FA, 0x110FF, 0x11135, 0x11135, 0x11148, 0x1114F, 0x11177, 0x1117F, 0x111E0,
    0x111E0, 0x111F5, 0x111FF, 0x11212, 0x11212, 0x11242, 0x1127F, 0x11287, 0x11287, 0x11289,
    0x11289, 0x1128E, 0x1128E, 0x1129E, 0x1129E, 0x112AA, 0x112AF, 0x112EB, 0x112EF, 0x112FA,
    0x112FF, 0x11304, 0x11304, 0x1130D, 0x1130E, 0x11311, 0x11312, 0x11329, 0x11329, 0x11331,
    0x11331, 0x11334, 0x11334, 0x1133A, 0x1133A, 0x11345, 0x11346, 0x11349, 0x1134A, 0x1134E,
    0x1134F, 0x11351, 0x11356, 0x11358, 0x1135C, 0x11364, 0x11365, 0x1136D, 0x1136F, 0x11375,
    0x113FF, 0x1145C, 0x1145C, 0x11462, 0x1147F, 0x114C8, 0x114CF, 0x114DA, 0x1157F, 0x115B6,
    0x115B7, 0x115DE, 0x115FF, 0x11645, 0x1164F, 0x1165A, 0x1165F, 0x1166D, 0x1167F, 0x116BA,
    0x116BF, 0x116CA, 0x116FF, 0x1171B, 0x1171C, 0x1172C, 0x1172F, 0x11747, 0x117FF, 0x1183C,
    0x1189F, 0x118F3, 0x118FE, 0x11907, 0x11908, 0x1190A, 0x1190B, 0x11914, 0x11914, 0x11917,
    0x11917, 0x11936, 0x11936, 0x11939, 0x1193A, 0x11947, 0x1194F, 0x1195A, 0x1199F, 0x119A8,
    0x119A9, 0x119D8, 0x119D9, 0x119E5, 0x119FF, 0x11A48, 0x11A4F, 0x11AA3, 0x11AAF, 0x11AF9,
    0x11AFF, 0x11B0A, 0x11BFF, 0x11C09, 0x11C09, 0x11C37, 0x11C37, 0x11C46, 0x11C4F, 0x11C6D,
    0x11C6F, 0x11C90, 0x11C91, 0x11CA8, 0x11CA8, 0x11CB7, 0x11CFF, 0x11D07, 0x11D07, 0x11D0A,
    0x11D0A, 0x11D37, 0x11D39, 0x11D3B, 0x11D3B, 0x11D3E, 0x11D3E, 0x11D48, 0x11D4F, 0x11D5A,
    0x11D5F, 0x11D66, 0x11D66, 0x11D69, 0x11D69, 0x11D8F, 0x11D8F, 0x11D92, 0x11D92, 0x11D99,
    0x11D9F, 0x11DAA, 0x11EDF, 0x11EF9, 0x11EFF, 0x11F11, 0x11F11, 0x11F3B, 0x11F3D, 0x11F5A,
    0x11FAF, 0x11FB1, 0x11FBF, 0x11FF2, 0x11FFE, 0x1239A, 0x123FF, 0x1246F, 0x1246F, 0x12475,
    0x1247F, 0x12544, 0x12F8F, 0x12FF3, 0x12FFF, 0x13430, 0x1343F, 0x13456, 0x143FF, 0x14647,
    0x167FF, 0x16A39, 0x16A3F, 0x16A5F, 0x16A5F, 0x16A6A, 0x16A6D, 0x16ABF, 0x16ABF, 0x16ACA,
    0x16ACF, 0x16AEE, 0x16AEF, 0x16AF6, 0x16AFF, 0x16B46, 0x16B4F, 0x16B5A, 0x16B5A, 0x16B62,
    0x16B62, 0x16B78, 0x16B7C, 0x16B90, 0x16E3F, 0x16E9B, 0x16EFF, 0x16F4B, 0x16F4E, 0x16F88,
    0x16F8E, 0x16FA0, 0x16FDF, 0x16FE5, 0x16FEF, 0x16FF2, 0x16FFF, 0x187F8, 0x187FF, 0x18CD6,
    0x18CFF, 0x18D09, 0x1AFEF, 0x1AFF4, 0x1AFF4, 0x1AFFC, 0x1AFFC, 0x1AFFF, 0x1AFFF, 0x1B123,
    0x1B131, 0x1B133, 0x1B14F, 0x1B153, 0x1B154, 0x1B156, 0x1B163, 0x1B168, 0x1B16F, 0x1B2FC,
    0x1BBFF, 0x1BC6B, 0x1BC6F, 0x1BC7D, 0x1BC7F, 0x1BC89, 0x1BC8F, 0x1BC9A, 0x1BC9B, 0x1BCA0,
    0x1CEFF, 0x1CF2E, 0x1CF2F, 0x1CF47, 0x1CF4F, 0x1CFC4, 0x1CFFF, 0x1D0F6, 0x1D0FF, 0x1D127,
    0x1D128, 0x1D173, 0x1D17A, 0x1D1EB, 0x1D1FF, 0x1D246, 0x1D2BF, 0x1D2D4, 0x1D2DF, 0x1D2F4,
    0x1D2FF, 0x1D357, 0x1D35F, 0x1D379, 0x1D3FF, 0x1D455, 0x1D455, 0x1D49D, 0x1D49D, 0x1D4A0,
    0x1D4A1, 0x1D4A3, 0x1D4A4, 0x1D4A7, 0x1D4A8, 0x1D4AD, 0x1D4AD, 0x1D4BA, 0x1D4BA, 0x1D4BC,
    0x1D4BC, 0x1D4C4, 0x1D4C4, 0x1D506, 0x1D506, 0x1D50B, 0x1D50C, 0x1D515, 0x1D515, 0x1D51D,
    0x1D51D, 0x1D53A, 0x1D53A, 0x1D53F, 0x1D53F, 0x1D545, 0x1D545, 0x1D547, 0x1D549, 0x1D551,
    0x1D551, 0x1D6A6, 0x1D6A7, 0x1D7CC, 0x1D7CD, 0x1DA8C, 0x1DA9A, 0x1DAA0, 0x1DAA0, 0x1DAB0,
    0x1DEFF, 0x1DF1F, 0x1DF24, 0x1DF2B, 0x1DFFF, 0x1E007, 0x1E007, 0x1E019, 0x1E01A, 0x1E022,
    0x1E022, 0x1E025, 0x1E025, 0x1E02B, 0x1E02F, 0x1E06E, 0x1E08E, 0x1E090, 0x1E0FF, 0x1E12D,
    0x1E12F, 0x1E13E, 0x1E13F, 0x1E14A, 0x1E14D, 0x1E150, 0x1E28F, 0x1E2AF, 0x1E2BF, 0x1E2FA,
    0x1E2FE, 0x1E300, 0x1E4CF, 0x1E4FA, 0x1E7DF, 0x1E7E7, 0x1E7E7, 0x1E7EC, 0x1E7EC, 0x1E7EF,
    0x1E7EF, 0x1E7FF, 0x1E7FF, 0x1E8C5, 0x1E8C6, 0x1E8D7, 0x1E8FF, 0x1E94C, 0x1E94F, 0x1E95A,
    0x1E95D, 0x1E960, 0x1EC70, 0x1ECB5, 0x1ED00, 0x1ED3E, 0x1EDFF, 0x1EE04, 0x1EE04, 0x1EE20,
    0x1EE20, 0x1EE23, 0x1EE23, 0x1EE25, 0x1EE26, 0x1EE28, 0x1EE28, 0x1EE33, 0x1EE33, 0x1EE38,
    0x1EE38, 0x1EE3A, 0x1EE3A, 0x1EE3C, 0x1EE41, 0x1EE43, 0x1EE46, 0x1EE48, 0x1EE48, 0x1EE4A,
    0x1EE4A, 0x1EE4C, 0x1EE4C, 0x1EE50, 0x1EE50, 0x1EE53, 0x1EE53, 0x1EE55, 0x1EE56, 0x1EE58,
    0x1EE58, 0x1EE5A, 0x1EE5A, 0x1EE5C, 0x1EE5C, 0x1EE5E, 0x1EE5E, 0x1EE60, 0x1EE60, 0x1EE63,
    0x1EE63, 0x1EE65, 0x1EE66, 0x1EE6B, 0x1EE6B, 0x1EE73, 0x1EE73, 0x1EE78, 0x1EE78, 0x1EE7D,
    0x1EE7D, 0x1EE7F, 0x1EE7F, 0x1EE8A, 0x1EE8A, 0x1EE9C, 0x1EEA0, 0x1EEA4, 0x1EEA4, 0x1EEAA,
    0x1EEAA, 0x1EEBC, 0x1EEEF, 0x1EEF2, 0x1EFFF, 0x1F02C, 0x1F02F, 0x1F094, 0x1F09F, 0x1F0AF,
    0x1F0B0, 0x1F0C0, 0x1F0C0, 0x1F0D0, 0x1F0D0, 0x1F0F6, 0x1F0FF, 0x1F1AE, 0x1F1E5, 0x1F203,
    0x1F20F, 0x1F23C, 0x1F23F, 0x1F249, 0x1F24F, 0x1F252, 0x1F25F, 0x1F266, 0x1F2FF, 0x1F6D8,
    0x1F6DB, 0x1F6ED, 0x1F6EF, 0x1F6FD, 0x1F6FF, 0x1F777, 0x1F77A, 0x1F7DA, 0x1F7DF, 0x1F7EC,
    0x1F7EF, 0x1F7F1, 0x1F7FF, 0x1F80C, 0x1F80F, 0x1F848, 0x1F84F, 0x1F85A, 0x1F85F, 0x1F888,
    0x1F88F, 0x1F8AE, 0x1F8AF, 0x1F8B2, 0x1F8FF, 0x1FA54, 0x1FA5F, 0x1FA6E, 0x1FA6F, 0x1FA7D,
    0x1FA7F, 0x1FA89, 0x1FA8F, 0x1FABE, 0x1FABE, 0x1FAC6, 0x1FACD, 0x1FADC, 0x1FADF, 0x1FAE9,
    0x1FAEF, 0x1FAF9, 0x1FAFF, 0x1FB93, 0x1FB93, 0x1FBCB, 0x1FBEF, 0x1FBFA, 0x1FFFF, 0x2A6E0,
    0x2A6FF, 0x2B73A, 0x2B73F, 0x2B81E, 0x2B81F, 0x2CEA2, 0x2CEAF, 0x2EBE1, 0x2F7FF, 0x2FA1E,
    0x2FFFF, 0x3134B, 0x3134F, 0x323B0, 0xE00FF, 0xE01F0, 0x10FFFF,
];

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::*;

    const FIXTURE: &str =
        include_str!("../../../../../tests/contracts/whatsapp/v1/egress/commands.json");

    /// Scripted Core responses; records every request.
    struct Core {
        responses: VecDeque<Value>,
        calls: Vec<Value>,
    }

    impl LedgerTransport for Core {
        fn request(
            &mut self,
            method: &str,
            route: &str,
            body: Option<&Value>,
            allowed: &[u16],
        ) -> Result<(u16, Value), TransportError> {
            self.calls.push(json!({
                "method": method, "route": route, "body": body.cloned(), "allowed": allowed,
            }));
            let response = self.responses.pop_front().expect("Core script exhausted");
            if response.get("oserror").is_some() {
                return Err(TransportError::Io);
            }
            if let Some(error) = response.get("error") {
                return Err(TransportError::Client {
                    status: error
                        .get("status")
                        .and_then(Value::as_u64)
                        .map(|s| s as u16),
                    outcome: error
                        .get("outcome")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            let status = response["status"].as_u64().expect("status") as u16;
            if !allowed.contains(&status) {
                return Err(TransportError::Client {
                    status: Some(status),
                    outcome: None,
                });
            }
            let mut value = response["value"].clone();
            if value.get("command_id") == Some(&json!("$echo")) {
                if let Some(body) = body {
                    value["command_id"] = body["command_id"].clone();
                }
            }
            Ok((status, value))
        }
    }

    /// Scripted switch tool results; records every argument list.
    struct Tool {
        responses: VecDeque<Value>,
        calls: Vec<Value>,
        history: Vec<PyJson>,
    }

    impl SwitchTool for Tool {
        fn call(&mut self, args: &[String], kind: &str) -> ToolOutput {
            self.calls.push(json!({"args": args, "kind": kind}));
            let r = self.responses.pop_front().expect("tool script exhausted");
            ToolOutput {
                code: r["code"].as_i64().expect("code") as i32,
                stdout: r["out"].as_str().expect("out").to_owned(),
                stderr: r["err"].as_str().expect("err").to_owned(),
            }
        }

        fn history(&mut self) -> Vec<PyJson> {
            self.history.clone()
        }
    }

    /// The `ledger_meta` row holding the waiting confirmation.
    struct Pending(Option<String>);

    impl PendingStore for Pending {
        fn pop(&mut self) -> Option<Value> {
            self.0
                .take()
                .and_then(|raw| serde_json::from_str(&raw).ok())
        }

        fn save(&mut self, value: Value) {
            self.0 = Some(value.to_string());
        }
    }

    fn differ(what: &str, got: &impl fmt::Debug, want: &impl fmt::Debug) -> String {
        format!("{what}:\n  got  {got:?}\n  want {want:?}")
    }

    fn check_case(case: &Value, fixture: &Value) -> Result<(), String> {
        let conversation = fixture["conversation"].as_str().unwrap();
        let binding = fixture["binding"].as_str().unwrap();
        let from = fixture["rewrite"]["from"].as_str().unwrap();
        let to = fixture["rewrite"]["to"].as_str().unwrap();
        let rewrite = |text: &str| text.replace(from, to);
        let message = case["message"].as_str().unwrap();
        let command = capture(
            message,
            case["attachments"].as_bool().unwrap(),
            case["lanes_enabled"].as_bool().unwrap(),
        );
        let got = command
            .as_ref()
            .map(|c| json!({"kind": c.kind.as_str(), "text": c.text}));
        let want = Some(&case["command"]).filter(|v| !v.is_null()).cloned();
        if got != want {
            return Err(differ("capture", &got, &want));
        }
        let Some(export) = case.get("export") else {
            return Ok(());
        };
        let command = command.unwrap();
        let author = Author::from_role(case["role"].as_str());
        let remote_id = case["remote_id"].as_str().unwrap();
        let now = case["now"].as_f64().unwrap();
        let recovering = case["recovering"].as_bool().unwrap();
        let mut core = Core {
            responses: case["core"].as_array().unwrap().iter().cloned().collect(),
            calls: Vec::new(),
        };
        let mut tool = Tool {
            responses: case["tool"].as_array().unwrap().iter().cloned().collect(),
            calls: Vec::new(),
            history: case["history"]
                .as_array()
                .unwrap()
                .iter()
                .map(PyJson::from)
                .collect(),
        };
        let mut pending = Pending(match &case["pending"] {
            Value::Null => None,
            stored => Some(match stored.get("raw") {
                Some(raw) => raw.as_str().unwrap().to_owned(),
                None => stored["json"].to_string(),
            }),
        });
        let mut read = |route: &str| {
            core.request("GET", route, None, &[200])
                .ok()
                .map(|(_, value)| value)
        };
        let text = match command.kind {
            Kind::Switch => match switch_plan(&command.text, author, recovering) {
                SwitchPlan::ThreadStatus => {
                    let response = (author == Author::Owner)
                        .then(|| read(STATUS_ROUTE))
                        .flatten();
                    status_reply(author, response.as_ref())
                }
                SwitchPlan::Reply(text) => text,
                SwitchPlan::Tool(op) => {
                    switch_reply(&op, conversation, now, &mut tool, &mut pending)
                }
            },
            Kind::Caps => {
                let response = (author == Author::Owner)
                    .then(|| read(CAPS_ROUTE))
                    .flatten();
                caps_reply(author, response.as_ref())
            }
            Kind::GoalsTasks => goals_tasks_reply(
                &command.text,
                author,
                binding,
                remote_id,
                &mut core,
                &rewrite,
            ),
            Kind::Lanes => {
                let file = &case["lanes_file"];
                let bytes = (!file.is_null() && file["trusted"].as_bool().unwrap()).then(|| {
                    let mut bytes = Vec::new();
                    if file["bom"].as_bool().unwrap() {
                        bytes.extend_from_slice(b"\xef\xbb\xbf");
                    }
                    bytes.extend_from_slice(file["text"].as_str().unwrap().as_bytes());
                    bytes.resize(bytes.len() + file["pad"].as_u64().unwrap() as usize, b' ');
                    bytes
                });
                let offsets: HashMap<String, i64> = case["offsets"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_i64().unwrap()))
                    .collect();
                let offset = |t: i64| {
                    *offsets
                        .get(&t.to_string())
                        .unwrap_or_else(|| panic!("no offset for {t}"))
                };
                lanes_reply(author, bytes.as_deref(), now, &offset)
            }
        };
        let want_text = export["text"].as_str().unwrap();
        if text != want_text {
            return Err(differ("text", &text, &want_text));
        }
        let id = reply_export_id(command.kind, remote_id).to_string();
        if id != export["id"].as_str().unwrap() {
            return Err(differ("export id", &id, &export["id"]));
        }
        if command.kind.as_str() != export["command"].as_str().unwrap()
            || command.kind.scrub_text() != export["scrub_text"].as_bool().unwrap()
        {
            return Err(differ("export kind", &command.kind, export));
        }
        let calls = Value::Array(core.calls);
        if calls != case["calls"] {
            return Err(differ("Core calls", &calls, &case["calls"]));
        }
        let tool_calls = Value::Array(tool.calls);
        if tool_calls != case["tool_calls"] {
            return Err(differ("tool calls", &tool_calls, &case["tool_calls"]));
        }
        let pending_after = pending
            .0
            .map(|raw| serde_json::from_str::<Value>(&raw).unwrap())
            .unwrap_or(Value::Null);
        if pending_after != case["pending_after"] {
            return Err(differ("pending", &pending_after, &case["pending_after"]));
        }
        Ok(())
    }

    #[test]
    fn goal_targets_and_dates_are_read_from_plain_segments() {
        let fields = |text: &str| parse_goals(text).map(|(_, change)| change.unwrap());
        assert_eq!(
            fields("/goal add Grow | by 31.1.2027 | target 50 per week | done when public"),
            Ok(json!({"kind": "add", "goal_n": null, "fields": {
                "title": "Grow", "done_when": "public", "target": "50 per week", "due": "2027-01-31"}}))
        );
        assert_eq!(
            fields("/goal add Grow | done when public | by 2027-01-31").unwrap()["fields"],
            json!({"title": "Grow", "done_when": "public", "due": "2027-01-31"})
        );
        assert_eq!(
            fields("/goal 2 Target 50 a week").unwrap(),
            json!({"kind": "edit", "goal_n": 2, "fields": {"target": "50 a week"}})
        );
        assert_eq!(
            fields("/goal 2 by None").unwrap(),
            json!({"kind": "edit", "goal_n": 2, "fields": {"due": ""}})
        );
        assert_eq!(fields("/goal 2 resume").unwrap()["kind"], "resume");
        for bad in [
            "/goal 2 by 30.2.2027",
            "/goal 2 by friday",
            "/goal add x | by soon",
        ] {
            assert_eq!(fields(bad), Err(GOAL_DATE_USAGE.into()), "{bad}");
        }
    }

    #[test]
    fn the_goal_list_shows_target_date_and_state_and_at_most_three_active_goals() {
        let row = |n: u32, status: &str| json!({"n": n, "title": "Goal", "status": status});
        let mut late = row(1, "active");
        late["target"] = json!("50 a week");
        late["due"] = json!("2027-01-05");
        late["pace"] = json!("late");
        let mut open = row(2, "active");
        open["pace"] = json!("no_date");
        let rows = [
            late,
            open,
            row(3, "active"),
            row(4, "active"),
            row(5, "done"),
        ];
        assert_eq!(
            goals_list(&rows, &|text| text.to_owned()),
            "Goals (5)\n1. Goal. Active, late. Target: 50 a week. By 5 Jan 2027.\n\
             2. Goal. Active, no date.\n3. Goal. Active.\n5. Goal. Done.\n+1 more"
        );
        // Long texts: rows stay whole and what is hidden is counted.
        let long = "x".repeat(300);
        let rows: Vec<Value> = (1..=9)
            .map(|n| json!({"n": n, "title": long, "target": long, "next_step": long, "status": "done"}))
            .collect();
        let list = goals_list(&rows, &|text| text.to_owned());
        assert!(char_len(&list) <= MAX_GOALS_REPLY_CHARS);
        let shown = list.matches(" Target: ").count();
        assert!(
            shown >= 7 && list.ends_with(&format!("\n+{} more", 9 - shown)),
            "{list}"
        );
        let refused = goals_error(Resource::Goals, None, "goal_open_limit");
        assert!(refused.starts_with("This chat already has 3 active goals."));
    }

    #[test]
    fn fixture_cases_match_the_python_adapter() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 80, "fixture has {} cases", cases.len());
        let failures: Vec<String> = cases
            .iter()
            .filter_map(|case| {
                check_case(case, &fixture)
                    .err()
                    .map(|e| format!("{}: {e}", case["name"].as_str().unwrap()))
            })
            .collect();
        assert!(
            failures.is_empty(),
            "{} of {} cases differ:\n{}",
            failures.len(),
            cases.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn unicode_tables_match_python() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let tables = &fixture["unicode"];
        assert_eq!(tables["unidata_version"], "15.0.0");
        let space: Vec<u32> = tables["space"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as u32)
            .collect();
        let ours: Vec<u32> = (0..=0x10ffff)
            .filter(|&c| char::from_u32(c).is_some_and(py_space))
            .collect();
        assert_eq!(ours, space);
        let other: Vec<u32> = tables["other_ranges"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|pair| pair.as_array().unwrap().iter())
            .map(|v| v.as_u64().unwrap() as u32)
            .collect();
        assert_eq!(OTHER_RANGES, other.as_slice());
    }
}
