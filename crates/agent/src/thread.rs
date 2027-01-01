use crate::{
    ApplyCodeActionTool, AskUserTool, CodeActionStore, ContextServerRegistry, CopyPathTool,
    CreateDirectoryTool, CreateThreadTool, DbLanguageModel, DbThread, DeletePathTool,
    DiagnosticsTool, EditFileTool, FetchTool, FindPathTool, FindReferencesTool, GetCodeActionsTool,
    GoToDefinitionTool, GrepTool, ListAgentsAndModelsTool, ListDirectoryTool, MovePathTool,
    ProjectSnapshot, ReadFileTool, RenameTool, SandboxedTerminalTool, SpawnAgentTool,
    SystemPromptTemplate, Template, Templates, TerminalTool, ToolPermissionDecision, WebSearchTool,
    WriteFileTool, decide_permission_for_profile,
};
use acp_thread::{AgentModelId, ClientUserMessageId, MentionUri, ProcessOutput};
use action_log::ActionLog;
use agent_settings::UserAgentsMd;

use crate::sandboxing::{
    SandboxRequest, ThreadSandbox, ThreadSandboxGrants, sandbox_protected_paths,
    sandbox_worktree_writable_paths, sandboxing_available_for_project,
    sandboxing_enabled_for_project,
};
use agent_client_protocol::schema::v2 as acp;
use agent_client_protocol::schema::v2 as acp_v2;
use agent_settings::{
    AgentPermissionMode, AgentProfileId, AgentProfileSettings, AgentSettings, AutoCompactThreshold,
    COMPACTION_PROMPT, SUMMARIZE_THREAD_DETAILED_PROMPT, SUMMARIZE_THREAD_PROMPT, builtin_profiles,
};
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Local, Utc};
use client::UserStore;
use cloud_api_types::Plan;
use collections::{HashMap, HashSet, IndexMap};
use fs::Fs;
use futures::{
    FutureExt,
    channel::{mpsc, oneshot},
    future::Shared,
    stream::FuturesUnordered,
};
use futures::{StreamExt, stream};
use gpui::{
    App, AppContext, AsyncApp, Context, Entity, EventEmitter, ReadGlobal as _, SharedString, Task,
    TaskExt as _, WeakEntity,
};
use heck::ToSnakeCase as _;
use language_model::{
    CompletionIntent, LanguageModel, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelId, LanguageModelImage, LanguageModelProviderId, LanguageModelRegistry,
    LanguageModelRequest, LanguageModelRequestMessage, LanguageModelRequestTool,
    LanguageModelToolResult, LanguageModelToolResultContent, LanguageModelToolUse,
    LanguageModelToolUseId, MessageContent, ProviderErrorCategory, Role, SelectedModel, Speed,
    StopReason, TokenUsage, ZED_CLOUD_PROVIDER_ID, is_upstream_network_failure,
};
use project::{Project, trusted_worktrees::TrustedWorktrees};
use prompt_store::ProjectContext;

use schemars::{JsonSchema, Schema};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use settings::{
    LanguageModelSelection, Settings, SettingsLocation, SettingsStore, ToolPermissionMode,
    update_settings_file,
};
use std::fmt::Write;
use std::{cell::RefCell, ops::ControlFlow};
use std::{
    collections::BTreeMap,
    marker::PhantomData,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use util::{ResultExt, debug_panic, markdown::MarkdownCodeBlock, paths::PathStyle};
use uuid::Uuid;

const TOOL_CANCELED_MESSAGE: &str = "Tool canceled by user";
const TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE: &str =
    "Permission denied: user sent a follow-up message instead of approving the tool call.";
pub(crate) const FOLLOW_UP_PERMISSION_DENIED_OPTION_ID: &str = "follow_up_permission_denied";
pub const MAX_TOOL_NAME_LENGTH: usize = 64;

pub(crate) fn provider_compatible_tool_name(tool_name: &str) -> String {
    let mut sanitized = String::new();
    for character in tool_name.chars() {
        if sanitized.len() >= MAX_TOOL_NAME_LENGTH {
            break;
        }

        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }

    sanitized
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxStatusKey {
    pub settings_sandbox: ThreadSandbox,
    pub thread_sandbox: ThreadSandbox,
    pub baseline_writable_paths: Vec<PathBuf>,
    pub protected_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSandboxStatus {
    pub settings_sandbox: ThreadSandbox,
    pub thread_sandbox: ThreadSandbox,
    pub baseline_writable_paths: Vec<PathBuf>,
}

pub enum SandboxStatusRefresh {
    Ready(VerifiedSandboxStatus),
    Pending(Task<VerifiedSandboxStatus>),
}

/// Auto-compaction is only available for models whose context window is at least
/// this large. For smaller models there isn't enough headroom for a compaction
/// pass to be worthwhile, so we leave the thread uncompacted and let the UI warn
/// the user instead.
pub const MIN_COMPACTION_CONTEXT_WINDOW: u64 = 80_000;

// Using the heuristic that 1 token is about 4 bytes, keep the last 80K bytes of user-message content (~20k tokens).
const COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET: usize = 80_000;

/// Returned when a turn is attempted but no language model has been selected.
#[derive(Debug)]
pub struct NoModelConfiguredError;

impl std::fmt::Display for NoModelConfiguredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no language model configured")
    }
}

impl std::error::Error for NoModelConfiguredError {}

/// Context passed to a subagent thread for lifecycle management
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubagentContext {
    /// ID of the parent thread
    pub parent_thread_id: acp_v2::SessionId,

    /// Current depth level (0 = root agent, 1 = first-level subagent, etc.)
    pub depth: u8,

    /// The profile explicitly requested when this subagent was spawned via
    /// `spawn_agent`. While set, the subagent keeps this profile even when the
    /// parent thread switches profiles, because the profile gates the tools,
    /// context servers and model available to the subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_profile: Option<AgentProfileId>,
}

/// Counts sub-agents that are currently running within one session tree.
/// The pool is created by the root thread and inherited (via `Arc`) by every
/// sub-agent, so the `agent.nested_sub_agents.max_concurrent` limit applies
/// across the whole tree rather than per level.
#[derive(Default)]
pub struct SubagentSlotPool {
    running: AtomicUsize,
}

impl SubagentSlotPool {
    /// Atomically reserves one slot if `limit` allows it, returning whether
    /// the slot was acquired.
    pub fn try_acquire(&self, limit: u32) -> bool {
        let mut current = self.running.load(Ordering::Relaxed);
        loop {
            if current >= limit as usize {
                return false;
            }
            match self.running.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self) {
        self.running.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Releases a sub-agent concurrency slot when dropped. It is held by the
/// sub-agent handle for as long as the spawned agent may still be running, so
/// slots are freed even when the parent's tool call is cancelled mid-flight.
pub struct SubagentSlotGuard(Arc<SubagentSlotPool>);

impl SubagentSlotGuard {
    pub(crate) fn new(pool: Arc<SubagentSlotPool>) -> Self {
        Self(pool)
    }
}

impl Drop for SubagentSlotGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The ID of the user prompt that initiated a request.
///
/// This equates to the user physically submitting a message to the model (e.g., by pressing the Enter key).
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Serialize, Deserialize)]
pub struct PromptId(Arc<str>);

impl PromptId {
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string().into())
    }
}

impl std::fmt::Display for PromptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub(crate) const MAX_RETRY_ATTEMPTS: u8 = 4;
pub(crate) const BASE_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Hard cap on parked retries so the turn's `u8` attempt counter cannot
/// overflow while parking without a total budget.
const MAX_PARK_ATTEMPTS: u8 = 200;

#[derive(Debug, Clone, PartialEq)]
enum RetryStrategy {
    ExponentialBackoff,
    FixedDelay {
        delay: Duration,
        max_attempts: u8,
    },
    /// The provider rate-limited the request or the connection to it was
    /// interrupted: poll adaptively with an exponentially growing delay
    /// until the budget is spent.
    ParkedPolling {
        policy: language_model::RateLimitParkingPolicy,
    },
}

impl RetryStrategy {
    fn delay_after(&self, error: &LanguageModelCompletionError, attempt: u8) -> Option<Duration> {
        if attempt == 0 {
            return None;
        }
        match self {
            RetryStrategy::ExponentialBackoff => (attempt <= MAX_RETRY_ATTEMPTS)
                .then(|| error.retry_delay(attempt as usize))
                .flatten(),
            RetryStrategy::FixedDelay {
                delay,
                max_attempts,
            } => (attempt <= *max_attempts).then_some(*delay),
            RetryStrategy::ParkedPolling { policy } => {
                if attempt > self.max_attempts() {
                    return None;
                }
                // Poll adaptively: initial wait, doubling up to the policy's
                // ceiling, then polling at that ceiling until the budget is
                // spent.
                let mut wait = policy.initial_wait.max(Duration::from_secs(1));
                for _ in 1..attempt {
                    wait = wait.saturating_mul(2).min(policy.max_wait);
                }
                Some(wait)
            }
        }
    }

    fn max_attempts(&self) -> u8 {
        match self {
            RetryStrategy::ExponentialBackoff => MAX_RETRY_ATTEMPTS,
            RetryStrategy::FixedDelay { max_attempts, .. } => *max_attempts,
            RetryStrategy::ParkedPolling { policy } => {
                let Some(total) = policy.max_total_wait else {
                    return MAX_PARK_ATTEMPTS;
                };
                // How many poll attempts the budget affords under the
                // deterministic exponential schedule.
                let mut cumulative = Duration::ZERO;
                let mut wait = policy.initial_wait.max(Duration::from_secs(1));
                let mut attempts = 0_u32;
                while cumulative < total && attempts < u32::from(MAX_PARK_ATTEMPTS) {
                    cumulative = cumulative.saturating_add(wait);
                    wait = wait.saturating_mul(2).min(policy.max_wait);
                    attempts += 1;
                }
                attempts.min(u32::from(u8::MAX)) as u8
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    User(UserMessage),
    Agent(AgentMessage),
    Resume,
    Compaction(CompactionInfo),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CompactionInfo {
    Summary(SharedString),
    ProviderNative {
        provider: LanguageModelProviderId,
        items: Vec<serde_json::Value>,
    },
}

impl CompactionInfo {
    fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        match self {
            Self::Summary(summary) => vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![format!(
                    "The previous conversation was compacted. Use this summary as context:\n\n{}",
                    summary
                )
                .into()],
                cache: false,
                reasoning_details: None,
            }],
            Self::ProviderNative { .. } => Vec::new(),
        }
    }
}

impl Message {
    pub fn as_agent_message(&self) -> Option<&AgentMessage> {
        match self {
            Message::Agent(agent_message) => Some(agent_message),
            _ => None,
        }
    }

    pub fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        match self {
            Message::User(message) => {
                if message.content.is_empty() {
                    vec![]
                } else {
                    vec![message.to_request()]
                }
            }
            Message::Agent(message) => message.to_request(),
            Message::Compaction(info) => info.to_request(),
            Message::Resume => vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec!["Continue where you left off".into()],
                cache: false,
                reasoning_details: None,
            }],
        }
    }

    pub fn to_markdown(&self) -> String {
        match self {
            Message::User(message) => message.to_markdown(),
            Message::Agent(message) => message.to_markdown(),
            Message::Resume => "[resume]\n".into(),
            Message::Compaction(CompactionInfo::Summary(summary)) => {
                format!("## Context Compaction (Completed)\n\n{summary}\n\n")
            }
            Message::Compaction(CompactionInfo::ProviderNative { .. }) => {
                "## Context Compaction (Completed)\n\n".into()
            }
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Message::User(_) | Message::Resume | Message::Compaction(_) => Role::User,
            Message::Agent(_) => Role::Assistant,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMessage {
    pub id: ClientUserMessageId,
    pub content: Arc<[UserMessageContent]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserMessageContent {
    Text(String),
    Mention {
        uri: MentionUri,
        content: SharedString,
    },
    Image(LanguageModelImage),
}

impl UserMessage {
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::new();

        for content in &*self.content {
            match content {
                UserMessageContent::Text(text) => {
                    markdown.push_str(text);
                    markdown.push('\n');
                }
                UserMessageContent::Image(_) => {
                    markdown.push_str("<image />\n");
                }
                UserMessageContent::Mention { uri, content } => {
                    if !content.is_empty() {
                        let _ = writeln!(&mut markdown, "{}\n\n{}", uri.as_link(), content);
                    } else {
                        let _ = writeln!(&mut markdown, "{}", uri.as_link());
                    }
                }
            }
        }

        markdown
    }

    fn to_request(&self) -> LanguageModelRequestMessage {
        let mut message = LanguageModelRequestMessage {
            role: Role::User,
            content: Vec::with_capacity(self.content.len()),
            cache: false,
            reasoning_details: None,
        };

        const OPEN_CONTEXT: &str = "<context>\n\
            The following items were attached by the user. \
            They are up-to-date and don't need to be re-read.\n\n";

        const OPEN_FILES_TAG: &str = "<files>";
        const OPEN_DIRECTORIES_TAG: &str = "<directories>";
        const OPEN_SYMBOLS_TAG: &str = "<symbols>";
        const OPEN_SELECTIONS_TAG: &str = "<selections>";
        const OPEN_THREADS_TAG: &str = "<threads>";
        const OPEN_FETCH_TAG: &str = "<fetched_urls>";
        const OPEN_RULES_TAG: &str =
            "<rules>\nThe user has specified the following rules that should be applied:\n";
        const OPEN_DIAGNOSTICS_TAG: &str = "<diagnostics>";
        const OPEN_DIFFS_TAG: &str = "<diffs>";
        const MERGE_CONFLICT_TAG: &str = "<merge_conflicts>";
        const OPEN_SKILLS_TAG: &str =
            "<skills>\nThe user has attached the following agent skills:\n";

        let mut file_context = OPEN_FILES_TAG.to_string();
        let mut directory_context = OPEN_DIRECTORIES_TAG.to_string();
        let mut symbol_context = OPEN_SYMBOLS_TAG.to_string();
        let mut selection_context = OPEN_SELECTIONS_TAG.to_string();
        let mut thread_context = OPEN_THREADS_TAG.to_string();
        let mut fetch_context = OPEN_FETCH_TAG.to_string();
        let mut rules_context = OPEN_RULES_TAG.to_string();
        let mut diagnostics_context = OPEN_DIAGNOSTICS_TAG.to_string();
        let mut diffs_context = OPEN_DIFFS_TAG.to_string();
        let mut merge_conflict_context = MERGE_CONFLICT_TAG.to_string();
        let mut skills_context = OPEN_SKILLS_TAG.to_string();

        for chunk in &*self.content {
            let chunk = match chunk {
                UserMessageContent::Text(text) => {
                    language_model::MessageContent::Text(text.clone())
                }
                UserMessageContent::Image(value) => {
                    language_model::MessageContent::Image(value.clone())
                }
                UserMessageContent::Mention { uri, content } => {
                    match uri {
                        MentionUri::File { abs_path } => {
                            write!(
                                &mut file_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(abs_path, None),
                                    text: content,
                                }
                            )
                            .ok();
                        }
                        MentionUri::PastedImage { .. } => {
                            debug_panic!("pasted image URI should not be used in mention content")
                        }
                        MentionUri::Directory { .. } => {
                            write!(&mut directory_context, "\n{}\n", content).ok();
                        }
                        MentionUri::Symbol {
                            abs_path: path,
                            line_range,
                            ..
                        } => {
                            write!(
                                &mut symbol_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(path, Some(line_range)),
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Selection {
                            abs_path: path,
                            line_range,
                            ..
                        } => {
                            write!(
                                &mut selection_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: &codeblock_tag(
                                        path.as_deref().unwrap_or("Untitled".as_ref()),
                                        Some(line_range)
                                    ),
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Thread { .. } => {
                            write!(&mut thread_context, "\n{}\n", content).ok();
                        }
                        MentionUri::Rule { .. } => {
                            // Deprecated: keeps legacy rule mentions as context.
                            write!(
                                &mut rules_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: "",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Fetch { url } => {
                            write!(&mut fetch_context, "\nFetch: {}\n\n{}", url, content).ok();
                        }
                        MentionUri::Diagnostics { .. } => {
                            write!(&mut diagnostics_context, "\n{}\n", content).ok();
                        }
                        MentionUri::TerminalSelection { .. } => {
                            write!(
                                &mut selection_context,
                                "\n{}",
                                MarkdownCodeBlock {
                                    tag: "console",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::GitDiff { base_ref } => {
                            write!(
                                &mut diffs_context,
                                "\nBranch diff against {}:\n{}",
                                base_ref,
                                MarkdownCodeBlock {
                                    tag: "diff",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::MergeConflict { file_path } => {
                            write!(
                                &mut merge_conflict_context,
                                "\nMerge conflict in {}:\n{}",
                                file_path,
                                MarkdownCodeBlock {
                                    tag: "diff",
                                    text: content
                                }
                            )
                            .ok();
                        }
                        MentionUri::Skill { name, source, .. } => {
                            let label = format!("{} ({})", name, source);
                            write!(&mut skills_context, "\nSkill: {}\n{}\n", label, content).ok();
                        }
                    }

                    language_model::MessageContent::Text(uri.as_link().to_string())
                }
            };

            message.content.push(chunk);
        }

        let len_before_context = message.content.len();

        if file_context.len() > OPEN_FILES_TAG.len() {
            file_context.push_str("</files>\n");
            message
                .content
                .push(language_model::MessageContent::Text(file_context));
        }

        if directory_context.len() > OPEN_DIRECTORIES_TAG.len() {
            directory_context.push_str("</directories>\n");
            message
                .content
                .push(language_model::MessageContent::Text(directory_context));
        }

        if symbol_context.len() > OPEN_SYMBOLS_TAG.len() {
            symbol_context.push_str("</symbols>\n");
            message
                .content
                .push(language_model::MessageContent::Text(symbol_context));
        }

        if selection_context.len() > OPEN_SELECTIONS_TAG.len() {
            selection_context.push_str("</selections>\n");
            message
                .content
                .push(language_model::MessageContent::Text(selection_context));
        }

        if diffs_context.len() > OPEN_DIFFS_TAG.len() {
            diffs_context.push_str("</diffs>\n");
            message
                .content
                .push(language_model::MessageContent::Text(diffs_context));
        }

        if thread_context.len() > OPEN_THREADS_TAG.len() {
            thread_context.push_str("</threads>\n");
            message
                .content
                .push(language_model::MessageContent::Text(thread_context));
        }

        if fetch_context.len() > OPEN_FETCH_TAG.len() {
            fetch_context.push_str("</fetched_urls>\n");
            message
                .content
                .push(language_model::MessageContent::Text(fetch_context));
        }

        if rules_context.len() > OPEN_RULES_TAG.len() {
            rules_context.push_str("</user_rules>\n");
            message
                .content
                .push(language_model::MessageContent::Text(rules_context));
        }

        if diagnostics_context.len() > OPEN_DIAGNOSTICS_TAG.len() {
            diagnostics_context.push_str("</diagnostics>\n");
            message
                .content
                .push(language_model::MessageContent::Text(diagnostics_context));
        }

        if skills_context.len() > OPEN_SKILLS_TAG.len() {
            skills_context.push_str("</skills>\n");
            message
                .content
                .push(language_model::MessageContent::Text(skills_context));
        }

        if merge_conflict_context.len() > MERGE_CONFLICT_TAG.len() {
            merge_conflict_context.push_str("</merge_conflicts>\n");
            message
                .content
                .push(language_model::MessageContent::Text(merge_conflict_context));
        }

        if message.content.len() > len_before_context {
            message.content.insert(
                len_before_context,
                language_model::MessageContent::Text(OPEN_CONTEXT.into()),
            );
            message
                .content
                .push(language_model::MessageContent::Text("</context>".into()));
        }

        message
    }
}

fn codeblock_tag(full_path: &Path, line_range: Option<&RangeInclusive<u32>>) -> String {
    let mut result = String::new();

    if let Some(extension) = full_path.extension().and_then(|ext| ext.to_str()) {
        let _ = write!(result, "{} ", extension);
    }

    let _ = write!(result, "{}", full_path.display());

    if let Some(range) = line_range {
        if range.start() == range.end() {
            let _ = write!(result, ":{}", range.start() + 1);
        } else {
            let _ = write!(result, ":{}-{}", range.start() + 1, range.end() + 1);
        }
    }

    result
}

impl AgentMessage {
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::new();

        for content in &self.content {
            match content {
                AgentMessageContent::Text(text) => {
                    markdown.push_str(text);
                    markdown.push('\n');
                }
                AgentMessageContent::Thinking { text, .. } => {
                    markdown.push_str("<think>");
                    markdown.push_str(text);
                    markdown.push_str("</think>\n");
                }
                AgentMessageContent::RedactedThinking(_) => {
                    markdown.push_str("<redacted_thinking />\n")
                }
                AgentMessageContent::ToolUse(tool_use) => {
                    markdown.push_str(&format!(
                        "**Tool Use**: {} (ID: {})\n",
                        tool_use.name, tool_use.id
                    ));
                    markdown.push_str(&format!(
                        "{}\n",
                        MarkdownCodeBlock {
                            tag: "json",
                            text: &format!("{:#}", tool_use.input.to_display_json())
                        }
                    ));
                }
            }
        }

        for tool_result in self.tool_results.values() {
            markdown.push_str(&format!(
                "**Tool Result**: {} (ID: {})\n\n",
                tool_result.tool_name, tool_result.tool_use_id
            ));
            if tool_result.is_error {
                markdown.push_str("**ERROR:**\n");
            }

            for part in &tool_result.content {
                match part {
                    LanguageModelToolResultContent::Text(text) => {
                        writeln!(markdown, "{text}\n").ok();
                    }
                    LanguageModelToolResultContent::Image(_) => {
                        writeln!(markdown, "<image />\n").ok();
                    }
                }
            }

            if let Some(output) = tool_result.output.as_ref() {
                writeln!(
                    markdown,
                    "**Debug Output**:\n\n```json\n{}\n```\n",
                    serde_json::to_string_pretty(output).unwrap()
                )
                .unwrap();
            }
        }

        markdown
    }

    pub fn to_request(&self) -> Vec<LanguageModelRequestMessage> {
        let mut assistant_message = LanguageModelRequestMessage {
            role: Role::Assistant,
            content: Vec::with_capacity(self.content.len()),
            cache: false,
            reasoning_details: self.reasoning_details.clone(),
        };
        for chunk in &self.content {
            match chunk {
                AgentMessageContent::Text(text) => {
                    assistant_message
                        .content
                        .push(language_model::MessageContent::Text(text.clone()));
                }
                AgentMessageContent::Thinking { text, signature } => {
                    assistant_message
                        .content
                        .push(language_model::MessageContent::Thinking {
                            text: text.clone(),
                            signature: signature.clone(),
                        });
                }
                AgentMessageContent::RedactedThinking(value) => {
                    assistant_message.content.push(
                        language_model::MessageContent::RedactedThinking(value.clone()),
                    );
                }
                AgentMessageContent::ToolUse(tool_use) => {
                    assistant_message
                        .content
                        .push(language_model::MessageContent::ToolUse(tool_use.clone()));
                }
            };
        }

        let mut user_message = LanguageModelRequestMessage {
            role: Role::User,
            content: Vec::new(),
            cache: false,
            reasoning_details: None,
        };

        let mut tool_results = self.tool_results.clone();
        for chunk in &self.content {
            if let AgentMessageContent::ToolUse(tool_use) = chunk {
                if !tool_results.contains_key(&tool_use.id) {
                    tool_results.insert(
                        tool_use.id.clone(),
                        LanguageModelToolResult {
                            tool_use_id: tool_use.id.clone(),
                            tool_name: tool_use.name.clone(),
                            is_error: true,
                            content: vec![LanguageModelToolResultContent::Text(
                                "Tool execution interrupted by application shutdown".into(),
                            )],
                            output: None,
                        },
                    );
                }
            }
        }

        for tool_result in tool_results.values() {
            let mut tool_result = tool_result.clone();
            // Surprisingly, the API fails if we return an empty string here.
            // It thinks we are sending a tool use without a tool result.
            if tool_result.is_content_empty() {
                tool_result.content = vec!["<Tool returned an empty string>".into()];
            }
            user_message
                .content
                .push(language_model::MessageContent::ToolResult(tool_result));
        }

        let mut messages = Vec::new();
        if !assistant_message.content.is_empty() {
            messages.push(assistant_message);
        }
        if !user_message.content.is_empty() {
            messages.push(user_message);
        }
        messages
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub(crate) content: Vec<AgentMessageContent>,
    pub(crate) tool_results: IndexMap<LanguageModelToolUseId, LanguageModelToolResult>,
    pub(crate) reasoning_details: Option<Arc<serde_json::Value>>,
    #[serde(default)]
    pub(crate) is_continuation_failure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentMessageContent {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking(String),
    ToolUse(LanguageModelToolUse),
}

pub trait TerminalHandle {
    fn id(&self, cx: &AsyncApp) -> Result<acp_v2::TerminalId>;
    fn current_output(&self, cx: &AsyncApp) -> Result<ProcessOutput>;
    fn wait_for_exit(&self, cx: &AsyncApp) -> Result<Shared<Task<acp_v2::TerminalExitStatus>>>;
    fn kill(&self, cx: &AsyncApp) -> Result<()>;
    fn was_stopped_by_user(&self, cx: &AsyncApp) -> Result<bool>;
    fn output_activity_counter(&self, cx: &AsyncApp) -> Result<u64>;
    fn process_tree_root_pid(&self, cx: &AsyncApp) -> Result<Option<u32>>;
}

pub trait SubagentHandle {
    /// The session ID of this subagent thread
    fn id(&self) -> acp_v2::SessionId;
    /// The current number of entries in the thread.
    /// Useful for knowing where the next turn will begin
    fn num_entries(&self, cx: &App) -> usize;
    /// Runs a turn for a given message and returns both the response and the index of that output message.
    fn send(&self, message: String, cx: &AsyncApp) -> Task<Result<String>>;

    fn set_task_id(&self, _task_id: Option<String>, _cx: &mut App) {}

    fn set_goal_id(&self, _goal_id: Option<String>, _cx: &mut App) {}

    fn model_id(&self, _cx: &App) -> Option<String> {
        None
    }

    fn cumulative_token_usage(&self, _cx: &App) -> Option<language_model::TokenUsage> {
        None
    }
}

pub trait ThreadEnvironment {
    fn create_terminal(
        &self,
        command: String,
        extra_env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<u64>,
        sandbox_wrap: Option<acp_thread::SandboxWrap>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn TerminalHandle>>>;

    fn create_subagent(
        &self,
        label: String,
        profile: Option<agent_settings::AgentProfileId>,
        model: Option<AgentModelId>,
        task_worktree: Option<PathBuf>,
        working_dir: Option<PathBuf>,
        repo: Option<PathBuf>,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>>;

    fn resume_subagent(
        &self,
        _session_id: acp_v2::SessionId,
        _profile: Option<agent_settings::AgentProfileId>,
        _task_worktree: Option<PathBuf>,
        _working_dir: Option<PathBuf>,
        _repo: Option<PathBuf>,
        _cx: &mut App,
    ) -> Task<Result<Rc<dyn SubagentHandle>>> {
        Task::ready(Err(anyhow::anyhow!(
            "Resuming subagent sessions is not supported"
        )))
    }

    fn ensure_subagent_worktree(
        &self,
        _task_id: &str,
        _goal_id: Option<String>,
        _base_branch: Option<String>,
        _on_branch: Option<String>,
        _worktree_of: Option<String>,
        _repo_hint: Option<PathBuf>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<PathBuf>> {
        Task::ready(Err(anyhow::anyhow!("not supported")))
    }

    fn subagent_profile_id(
        &self,
        _session_id: &acp_v2::SessionId,
        _cx: &App,
    ) -> Option<AgentProfileId> {
        None
    }

    fn subagent_task_id(&self, _session_id: &acp_v2::SessionId, _cx: &App) -> Option<String> {
        None
    }

    fn ensure_subagent_loaded(
        &self,
        _session_id: &acp_v2::SessionId,
        _cx: &mut AsyncApp,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn commit_subagent_worktree(
        &self,
        _task_id: &str,
        _task_worktree: &Path,
        _is_error: bool,
        _cx: &mut AsyncApp,
    ) -> Task<Result<crate::task_worktree::SubagentIsolationDetails>> {
        Task::ready(Err(anyhow::anyhow!("not supported")))
    }

    fn auto_cleanup_subagent_worktree(
        &self,
        _task_id: &str,
        _cx: &mut AsyncApp,
    ) -> Task<Result<bool>> {
        Task::ready(Ok(false))
    }

    fn flush_diff_stats(&self, _cx: &mut AsyncApp) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn fail_task_registered(
        &self,
        _task_id: &str,
        _reason: &str,
        _cx: &mut AsyncApp,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn update_task_registered(
        &self,
        _task_id: &str,
        _model: Option<&str>,
        _assignee: Option<&str>,
        _session_id: Option<&str>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn set_task_status_registered(
        &self,
        _task_id: &str,
        _status: crate::AgentTaskStatus,
        _cx: &mut AsyncApp,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn get_task_registered(
        &self,
        _task_id: &str,
        _cx: &mut AsyncApp,
    ) -> Task<Result<crate::AgentTaskDetail>> {
        Task::ready(Err(anyhow::anyhow!("get_task_registered not supported")))
    }

    fn record_turn(
        &self,
        _task_id: &str,
        _record: crate::AgentTurnRecord,
        _cx: &mut AsyncApp,
    ) -> Task<Result<u32>> {
        Task::ready(Ok(0))
    }

    fn publish_artifact(
        &self,
        _task_id: &str,
        _kind: &str,
        _content: &str,
        _summary: Option<&str>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<String>> {
        Task::ready(Ok(String::new()))
    }

    /// Creates an independent sibling thread visible in the agent sidebar.
    /// Unlike subagents, sibling threads are first-class threads that persist
    /// and run in parallel without reporting results back to the parent.
    fn create_sibling_thread(
        &self,
        request: SiblingThreadRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<SiblingThreadInfo>> {
        let _ = request;
        let _ = cx;
        Task::ready(Err(anyhow::anyhow!(
            "Creating sibling threads is not supported in this environment"
        )))
    }

    /// Lists the agents and models available for use with `create_sibling_thread`.
    fn list_available_agents(&self, cx: &mut App) -> Result<AvailableAgents> {
        let _ = cx;
        Err(anyhow::anyhow!(
            "Listing available agents is not supported in this environment"
        ))
    }

    fn worktree_root_path(&self, _cx: &App) -> Option<Arc<Path>> {
        None
    }

    fn templates(&self, _cx: &App) -> Option<Arc<Templates>> {
        None
    }
}

/// A request to create a new sibling thread.
#[derive(Debug, Clone)]
pub struct SiblingThreadRequest {
    /// A short title for the new thread, shown in the sidebar.
    pub title: SharedString,
    /// The initial prompt to send to the new thread.
    pub prompt: String,
    /// Optional agent ID to use. Defaults to the native Zed agent.
    pub agent_id: Option<String>,
    /// Optional model override, as `provider/model-id`.
    /// Defaults to the user's configured default model for the agent.
    pub model: Option<String>,
    /// Whether to create the thread in a new git worktree workspace.
    pub use_new_worktree: bool,
    /// Optional worktree directory name. When `None`, the UI generates a
    /// random non-colliding name (matching the manual "Create worktree"
    /// flow). Only relevant when `use_new_worktree` is true.
    pub worktree_name: Option<String>,
    /// Git ref (branch, tag, or commit) to base the new worktree on.
    /// Only relevant when `use_new_worktree` is true.
    pub base_ref: Option<String>,
}

/// Information returned when a sibling thread is successfully created.
#[derive(Debug, Clone)]
pub struct SiblingThreadInfo {
    /// The title assigned to the thread.
    pub title: SharedString,
    /// The agent ID used for the thread.
    pub agent_id: String,
    /// The model ID used for the thread, if known.
    pub model: Option<String>,
    /// An optional, non-fatal heads-up about the created thread that the
    /// caller should relay or take into account (e.g., the project had an
    /// unusual worktree layout that affected how the new worktree was set
    /// up). Empty when nothing noteworthy happened.
    pub warning: Option<String>,
}

/// A list of agents and, for each, the models available for use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableAgents {
    pub agents: Vec<AvailableAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableAgent {
    /// Identifier used when creating a thread.
    pub id: String,
    /// Human-readable name shown in the UI.
    pub name: SharedString,
    /// Whether this is Zed's built-in native agent.
    pub is_native: bool,
    /// Models available for this agent. May be empty if models are not
    /// enumerated up front (e.g., external agents that choose their own).
    pub models: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableModel {
    /// Identifier to pass as the `model` field when creating a thread.
    /// For `spawn_agent`, use a model from the native Zed agent entry.
    pub id: String,
    /// Human-readable name.
    pub name: SharedString,
    /// Whether this is the default model for the agent.
    pub is_default: bool,
}

#[derive(Debug)]
pub enum ThreadEvent {
    UserMessage(UserMessage),
    AgentText(String),
    AgentThinking(String),
    ToolCallUpdate(acp_thread::ToolCallUpdate),
    ToolCallAuthorization(ToolCallAuthorization),
    ToolCallAuthorizationResolved {
        tool_call_id: acp_v2::ToolCallId,
        outcome: acp_thread::SelectedPermissionOutcome,
    },
    Elicitation(ElicitationRequest),
    Retry(acp_thread::RetryStatus),
    ContextCompaction(acp_thread::ContextCompaction),
    ContextCompactionUpdate(acp_thread::ContextCompactionUpdate),
    Stop(acp_v2::StopReason),
}

#[derive(Debug)]
pub struct NewTerminal {
    pub command: String,
    pub output_byte_limit: Option<u64>,
    pub cwd: Option<PathBuf>,
    pub response: oneshot::Sender<Result<Entity<acp_thread::Terminal>>>,
}

#[derive(Debug, Clone)]
pub struct ToolPermissionContext {
    pub tool_name: String,
    pub input_values: Vec<String>,
    pub scope: ToolPermissionScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPermissionScope {
    ToolInput,
    SymlinkTarget,
    AgentSkills,
}

impl ToolPermissionContext {
    pub fn new(tool_name: impl Into<String>, input_values: Vec<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input_values,
            scope: ToolPermissionScope::ToolInput,
        }
    }

    pub fn symlink_target(tool_name: impl Into<String>, target_paths: Vec<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input_values: target_paths,
            scope: ToolPermissionScope::SymlinkTarget,
        }
    }

    pub fn for_agent_skills(mut self) -> Self {
        self.scope = ToolPermissionScope::AgentSkills;
        self
    }

    /// Builds the permission options for this tool context.
    ///
    /// This is the canonical source for permission option generation.
    /// Tests should use this function rather than manually constructing options.
    ///
    /// # Shell Compatibility for Terminal Tool
    ///
    /// For the terminal tool, "Always allow" options are only shown when the user's
    /// shell supports POSIX-like command chaining syntax (`&&`, `||`, `;`, `|`).
    ///
    /// **Why this matters:** When a user sets up an "always allow" pattern like `^cargo`,
    /// we need to parse the command to extract all sub-commands and verify that EVERY
    /// sub-command matches the pattern. Otherwise, an attacker could craft a command like
    /// `cargo build && rm -rf /` that would bypass the security check.
    ///
    /// **Supported shells:** Posix (sh, bash, dash, zsh), Fish 3.0+, PowerShell 7+/Pwsh,
    /// Cmd, Xonsh, Csh, Tcsh
    ///
    /// **Unsupported shells:** Nushell (uses `and`/`or` keywords), Elvish (uses `and`/`or`
    /// keywords), Rc (Plan 9 shell - no `&&`/`||` operators)
    ///
    /// For unsupported shells, we hide the "Always allow" UI options entirely, and if
    /// the user has `always_allow` rules configured in settings, `ToolPermissionDecision::from_input`
    /// will return a `Deny` with an explanatory error message.
    pub fn build_permission_options(&self) -> acp_thread::PermissionOptions {
        use crate::pattern_extraction::*;
        use util::shell::ShellKind;

        let tool_name = &self.tool_name;
        let input_values = &self.input_values;
        if self.scope == ToolPermissionScope::SymlinkTarget {
            return acp_thread::PermissionOptions::Flat(vec![
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    "Yes",
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    "No",
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
            ]);
        }

        // Skills always prompt, so offer only once-only allow/deny.
        if self.scope == ToolPermissionScope::AgentSkills {
            return acp_thread::PermissionOptions::Flat(vec![
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    "Allow",
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    "Deny",
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
            ]);
        }

        // Check if the user's shell supports POSIX-like command chaining.
        // See the doc comment above for the full explanation of why this is needed.
        let shell_supports_always_allow = if tool_name == TerminalTool::NAME {
            ShellKind::system().supports_posix_chaining()
        } else {
            true
        };

        // For terminal commands with multiple pipeline commands, use DropdownWithPatterns
        // to let users individually select which command patterns to always allow.
        if tool_name == TerminalTool::NAME && shell_supports_always_allow {
            if let Some(input) = input_values.first() {
                let all_patterns = extract_all_terminal_patterns(input);
                if all_patterns.len() > 1 {
                    let mut choices = Vec::new();
                    choices.push(acp_thread::PermissionOptionChoice {
                        allow: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new(format!("always_allow:{}", tool_name)),
                            format!("Always for {}", tool_name.replace('_', " ")),
                            acp_v2::PermissionOptionKind::AllowAlways,
                        ),
                        deny: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new(format!("always_deny:{}", tool_name)),
                            format!("Always for {}", tool_name.replace('_', " ")),
                            acp_v2::PermissionOptionKind::RejectAlways,
                        ),
                        sub_patterns: vec![],
                    });
                    choices.push(acp_thread::PermissionOptionChoice {
                        allow: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new("allow"),
                            "Only this time",
                            acp_v2::PermissionOptionKind::AllowOnce,
                        ),
                        deny: acp_v2::PermissionOption::new(
                            acp_v2::PermissionOptionId::new("deny"),
                            "Only this time",
                            acp_v2::PermissionOptionKind::RejectOnce,
                        ),
                        sub_patterns: vec![],
                    });
                    return acp_thread::PermissionOptions::DropdownWithPatterns {
                        choices,
                        patterns: all_patterns,
                        tool_name: tool_name.clone(),
                    };
                }
            }
        }

        let extract_for_value = |value: &str| -> (Option<String>, Option<String>) {
            if tool_name == TerminalTool::NAME {
                (
                    extract_terminal_pattern(value),
                    extract_terminal_pattern_display(value),
                )
            } else if tool_name == CopyPathTool::NAME
                || tool_name == MovePathTool::NAME
                || tool_name == EditFileTool::NAME
                || tool_name == WriteFileTool::NAME
                || tool_name == DeletePathTool::NAME
                || tool_name == CreateDirectoryTool::NAME
            {
                (
                    extract_path_pattern(value),
                    extract_path_pattern_display(value),
                )
            } else if tool_name == FetchTool::NAME {
                (
                    extract_url_pattern(value),
                    extract_url_pattern_display(value),
                )
            } else {
                (None, None)
            }
        };

        // Extract patterns from all input values. Only offer a pattern-specific
        // "always allow/deny" button when every value produces the same pattern.
        let (pattern, pattern_display) = match input_values.as_slice() {
            [single] => extract_for_value(single),
            _ => {
                let mut iter = input_values.iter().map(|v| extract_for_value(v));
                match iter.next() {
                    Some(first) => {
                        if iter.all(|pair| pair.0 == first.0) {
                            first
                        } else {
                            (None, None)
                        }
                    }
                    None => (None, None),
                }
            }
        };

        let mut choices = Vec::new();

        let mut push_choice =
            |label: String, allow_id, deny_id, allow_kind, deny_kind, sub_patterns: Vec<String>| {
                choices.push(acp_thread::PermissionOptionChoice {
                    allow: acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new(allow_id),
                        label.clone(),
                        allow_kind,
                    ),
                    deny: acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new(deny_id),
                        label,
                        deny_kind,
                    ),
                    sub_patterns,
                });
            };

        if shell_supports_always_allow {
            push_choice(
                format!("Always for {}", tool_name.replace('_', " ")),
                format!("always_allow:{}", tool_name),
                format!("always_deny:{}", tool_name),
                acp_v2::PermissionOptionKind::AllowAlways,
                acp_v2::PermissionOptionKind::RejectAlways,
                vec![],
            );

            if let (Some(pattern), Some(display)) = (pattern, pattern_display) {
                let button_text = if tool_name == TerminalTool::NAME {
                    format!("Always for `{}` commands", display)
                } else {
                    format!("Always for `{}`", display)
                };
                push_choice(
                    button_text,
                    format!("always_allow:{}", tool_name),
                    format!("always_deny:{}", tool_name),
                    acp_v2::PermissionOptionKind::AllowAlways,
                    acp_v2::PermissionOptionKind::RejectAlways,
                    vec![pattern],
                );
            }
        }

        push_choice(
            "Only this time".to_string(),
            "allow".to_string(),
            "deny".to_string(),
            acp_v2::PermissionOptionKind::AllowOnce,
            acp_v2::PermissionOptionKind::RejectOnce,
            vec![],
        );

        acp_thread::PermissionOptions::Dropdown(choices)
    }
}

#[derive(Debug)]
pub struct ToolCallAuthorization {
    pub tool_call: acp_v2::ToolCallUpdate,
    pub options: acp_thread::PermissionOptions,
    pub response: oneshot::Sender<acp_thread::SelectedPermissionOutcome>,
    pub context: Option<ToolPermissionContext>,
    pub kind: acp_thread::AuthorizationKind,
}

fn ensure_tool_call_authorization_not_interrupted(
    outcome: &acp_thread::SelectedPermissionOutcome,
    tool_call_id: &acp::ToolCallId,
) -> Result<()> {
    if outcome.option_id.0.as_ref() == FOLLOW_UP_PERMISSION_DENIED_OPTION_ID {
        // [cancel-audit] logs allow reconstructing cancellation causal chains across parent and subagent threads.
        log::info!(
            "[cancel-audit] tool_call={} source=tool_interrupted_by_follow_up",
            tool_call_id
        );
        Err(anyhow!(TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE))
    } else {
        Ok(())
    }
}

/// A request from a tool to elicit structured input from the user via a form.
///
/// The scope (session id) is filled in by the connection layer when the request
/// is handed to the [`AcpThread`], so tools only supply the form schema and the
/// message to display.
#[derive(Debug)]
pub struct ElicitationRequest {
    pub tool_call_id: acp_v2::ToolCallId,
    pub message: String,
    pub schema: acp_v2::ElicitationSchema,
    pub response: oneshot::Sender<acp_v2::CreateElicitationResponse>,
}

fn auto_resolve_permission_outcome(
    options: &acp_thread::PermissionOptions,
    is_allow: bool,
) -> Result<acp_thread::SelectedPermissionOutcome> {
    let kind = if is_allow {
        acp_v2::PermissionOptionKind::AllowOnce
    } else {
        acp_v2::PermissionOptionKind::RejectOnce
    };
    let option = options
        .first_option_of_kind(kind)
        .ok_or_else(|| anyhow!("permission prompt has no auto-resolution option"))?;

    Ok(acp_thread::SelectedPermissionOutcome::new(
        option.option_id.clone(),
        option.kind.clone(),
    ))
}

#[derive(Debug, thiserror::Error)]
enum CompletionError {
    #[error("max tokens")]
    MaxTokens,
    #[error("refusal")]
    Refusal,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub enum ThreadModel {
    Ready(LanguageModel),
    Unresolved(SelectedModel),
    Unset,
}

impl ThreadModel {
    fn as_model(&self) -> Option<&LanguageModel> {
        match self {
            Self::Ready(model) => Some(model),
            Self::Unresolved(_) | Self::Unset => None,
        }
    }
}

impl From<&ThreadModel> for Option<DbLanguageModel> {
    fn from(model: &ThreadModel) -> Self {
        match model {
            ThreadModel::Ready(model) => Some(DbLanguageModel {
                provider: model.provider_id().to_string(),
                model: model.id().0.to_string(),
            }),
            ThreadModel::Unresolved(selection) => Some(DbLanguageModel {
                provider: selection.provider.0.to_string(),
                model: selection.model.0.to_string(),
            }),
            ThreadModel::Unset => None,
        }
    }
}

/// The parts of `to_db` that are worth saving while a message streams. Token
/// usage and scroll position are left out because they can change on every
/// streamed chunk or scroll, and some fields never change after creation.
#[derive(Debug, PartialEq)]
pub(crate) struct StreamingSaveKey {
    message_count: usize,
    retained_history_revision: usize,
    title: Option<SharedString>,
    summary: Option<SharedString>,
    model: Option<DbLanguageModel>,
    profile_id: AgentProfileId,
    speed: Option<Speed>,
    thinking_enabled: bool,
    thinking_effort: Option<String>,
    sandboxed_terminal_temp_dir: Option<PathBuf>,
    sandbox_grants: crate::db::DbSandboxGrants,
    task_id: Option<String>,
    goal_id: Option<String>,
    /// Fingerprint of the in-flight `pending_message`: tool-call count and
    /// tool-result count. It changes when a tool call starts or finishes, so
    /// the thread is saved at those boundaries, but stays constant while
    /// plain text or thinking streams in (keeping per-chunk saves skipped).
    pending_tool_uses: usize,
    pending_tool_results: usize,
}

pub struct Thread {
    id: acp_v2::SessionId,
    prompt_id: PromptId,
    updated_at: DateTime<Utc>,
    title: Option<SharedString>,
    pending_title_generation: Option<Task<()>>,
    title_generation_error: Option<SharedString>,
    pending_summary_generation: Option<Shared<Task<Option<SharedString>>>>,
    summary: Option<SharedString>,
    messages: Vec<Arc<Message>>,
    // Message count cannot detect replacements in frozen history while a successor streams.
    retained_history_revision: usize,
    user_store: Entity<UserStore>,
    /// Holds the task that handles agent interaction until the end of the turn.
    /// Survives across multiple requests as the model performs tool calls and
    /// we run tools, report their results.
    running_turn: Option<RunningTurn>,
    /// When set, the current turn ends at the next message boundary instead of
    /// running to completion. The UI sets this to deliver a "steering" queued
    /// message mid-task; by default queued messages wait for the turn to finish.
    end_turn_at_next_boundary: bool,
    pending_message: Option<AgentMessage>,
    pub(crate) tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
    request_token_usage: HashMap<ClientUserMessageId, language_model::TokenUsage>,
    cumulative_token_usage: TokenUsage,
    /// The per-field maximum usage snapshot already added to
    /// `cumulative_token_usage` for the in-flight completion request. Reset at
    /// the start of each request.
    current_request_token_usage: TokenUsage,
    pending_compaction_telemetry: Option<CompactionTelemetry>,
    #[allow(unused)]
    initial_project_snapshot: Shared<Task<Option<Arc<ProjectSnapshot>>>>,
    pub(crate) context_server_registry: Entity<ContextServerRegistry>,
    profile_id: AgentProfileId,
    /// Whether `profile_id` was downgraded to `minimal` at thread start because
    /// the workspace is restricted. Used purely to surface a warning in the UI.
    profile_downgraded_for_restricted_workspace: bool,
    project_context: Entity<ProjectContext>,
    pub(crate) templates: Arc<Templates>,
    model: ThreadModel,
    summarization_model: Option<LanguageModel>,
    thinking_enabled: bool,
    thinking_effort: Option<String>,
    speed: Option<Speed>,
    prompt_capabilities_tx: watch::Sender<acp_v2::PromptCapabilities>,
    pub(crate) prompt_capabilities_rx: watch::Receiver<acp_v2::PromptCapabilities>,
    pub(crate) project: Entity<Project>,
    pub(crate) action_log: Entity<ActionLog>,
    /// If this is a subagent thread, contains context about the parent
    subagent_context: Option<SubagentContext>,
    /// Concurrency slots shared by this thread's whole sub-agent tree. The
    /// root thread creates the pool; sub-agents inherit it in `new_subagent`.
    subagent_slot_pool: Arc<SubagentSlotPool>,
    /// The user's unsent prompt text, persisted so it can be restored when reloading the thread.
    draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
    ui_scroll_position: Option<gpui::ListOffset>,
    /// Weak references to running subagent threads for cancellation propagation
    running_subagents: Vec<WeakEntity<Thread>>,
    inherits_parent_model_settings: bool,
    sandboxed_terminal_temp_dir: Option<PathBuf>,
    /// Sandbox permissions the user approved "for the rest of the thread".
    /// Shared with each tool call's event stream so repeated requests for
    /// already-granted permissions skip the approval prompt.
    /// Never persisted — lives and dies with this thread.
    sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    /// Remaining delegation depth budget for spawning subagents.
    delegation_budget: u8,
    task_worktree: Option<PathBuf>,
    /// Repository anchor used when creating task worktrees for this thread.
    /// Resolved once when the thread is created and never recomputed.
    effective_repo: Option<PathBuf>,
    /// Directory used as the terminal cwd and prompt context for shared-mode
    /// subagents. Resolved once when the thread is created and never
    /// recomputed.
    working_dir: Option<PathBuf>,
    task_id: Option<String>,
    goal_id: Option<String>,
    is_canceling: bool,
    was_canceled: bool,
    pub(crate) watchdog_timeout: Duration,
}

impl Thread {
    pub fn project_settings_location(
        project: &Entity<Project>,
        cx: &App,
    ) -> Option<SettingsLocation<'static>> {
        let worktree_id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|w| w.read(cx).id())?;
        Some(SettingsLocation {
            worktree_id,
            path: util::rel_path::RelPath::empty(),
        })
    }

    pub fn settings_location(&self, cx: &App) -> Option<SettingsLocation<'static>> {
        Self::project_settings_location(&self.project, cx)
    }

    pub fn agent_settings<'a>(&self, cx: &'a App) -> &'a AgentSettings {
        AgentSettings::get(self.settings_location(cx), cx)
    }

    pub fn task_worktree(&self) -> Option<&Path> {
        self.task_worktree.as_deref()
    }

    pub fn set_task_worktree(&mut self, task_worktree: Option<PathBuf>) {
        self.task_worktree = task_worktree;
    }

    pub fn effective_repo(&self) -> Option<&Path> {
        self.effective_repo.as_deref()
    }

    pub fn set_effective_repo(&mut self, effective_repo: Option<PathBuf>) {
        self.effective_repo = effective_repo;
    }

    pub fn working_dir(&self) -> Option<&Path> {
        self.working_dir.as_deref()
    }

    pub fn set_working_dir(&mut self, working_dir: Option<PathBuf>) {
        self.working_dir = working_dir;
    }

    pub fn task_id(&self) -> Option<&str> {
        self.task_id.as_deref()
    }

    pub fn goal_id(&self) -> Option<&str> {
        self.goal_id.as_deref()
    }

    pub fn watchdog_timeout(&self) -> Duration {
        self.watchdog_timeout
    }

    pub fn set_watchdog_timeout(&mut self, timeout: Duration) {
        self.watchdog_timeout = timeout;
    }

    pub fn is_turn_running(&self) -> bool {
        self.running_turn.is_some()
    }

    /// Clears `running_turn` when it still belongs to `turn_id`.
    ///
    /// A turn that was replaced by a newer one must not clear the newer turn.
    fn finish_turn(&mut self, turn_id: u64) {
        if self
            .running_turn
            .as_ref()
            .is_some_and(|turn| turn.turn_id == turn_id)
        {
            self.running_turn.take();
        }
    }

    /// Returns a sender whose drop clears `running_turn` if it is still the
    /// turn identified by `turn_id`.
    ///
    /// The turn's driving future owns the sender, so the cleanup runs whether
    /// the future completes, fails, returns early on cancellation, or is
    /// dropped mid-flight (for example when a subagent session is torn down).
    /// Without it, a dropped future leaves `running_turn` set, which keeps the
    /// thread id in `RUNNING_TURNS` and pins task worktree pool slots forever.
    fn spawn_turn_cleanup_supervisor(cx: &mut Context<Self>, turn_id: u64) -> oneshot::Sender<()> {
        let (cleanup_tx, cleanup_rx) = oneshot::channel::<()>();
        cx.spawn(async move |this, cx| {
            // An error means the sender was dropped without sending, which is
            // exactly the "turn future is gone" signal we need.
            let _ = cleanup_rx.await;
            this.update(cx, |this, _| this.finish_turn(turn_id)).ok();
        })
        .detach();
        cleanup_tx
    }

    /// Removes the turn's driving task without signalling cancellation.
    ///
    /// Dropping the returned task drops the turn future, mirroring a session
    /// teardown that abandons a turn mid-flight.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_take_running_turn_task(&mut self) -> Option<Task<()>> {
        self.running_turn
            .as_mut()
            .and_then(|turn| turn._task.take())
    }

    pub fn retry_waiting(&self) -> bool {
        if let Some(running_turn) = &self.running_turn {
            running_turn.retry_now_tx.lock().send(()).ok();
            true
        } else {
            false
        }
    }

    pub fn active_turn(&self) -> bool {
        self.running_turn.is_some()
    }

    pub fn set_task_id(&mut self, task_id: Option<String>) {
        self.task_id = task_id;
    }

    pub fn set_goal_id(&mut self, goal_id: Option<String>) {
        self.goal_id = goal_id;
    }

    pub fn is_canceling(&self) -> bool {
        self.is_canceling
    }

    pub fn was_canceled(&self) -> bool {
        self.was_canceled
    }

    pub fn worktree_root_path(&self, cx: &App) -> Option<Arc<Path>> {
        if let Some(task_worktree) = &self.task_worktree {
            return Some(Arc::from(task_worktree.as_path()));
        }
        if let Some(working_dir) = &self.working_dir {
            return Some(Arc::from(working_dir.as_path()));
        }
        let project = self.project.read(cx);
        project
            .visible_worktrees(cx)
            .next()
            .or_else(|| project.worktrees(cx).next())
            .map(|w| w.read(cx).abs_path())
    }

    fn prompt_capabilities(model: Option<&LanguageModel>) -> acp_v2::PromptCapabilities {
        let image = model.map_or(true, |model| model.supports_images());
        acp_v2::PromptCapabilities::new()
            .image(image.then(acp_v2::PromptImageCapabilities::new))
            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new())
    }

    pub fn new_subagent(
        parent_thread: &Entity<Thread>,
        profile: Option<AgentProfileId>,
        model_selection: Option<&LanguageModelSelection>,
        task_worktree: Option<PathBuf>,
        working_dir: Option<PathBuf>,
        effective_repo: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        // A task worktree pins the child's root; `working_dir` applies to
        // shared-mode children only, so never freeze both.
        let working_dir = if task_worktree.is_some() {
            None
        } else {
            working_dir
        };
        let project = parent_thread.read(cx).project.clone();
        let project_context = if let Some(ref worktree_path) = task_worktree {
            let parent_skills = parent_thread
                .read(cx)
                .project_context
                .read(cx)
                .skills()
                .to_vec();
            let (worktree_context, _) =
                crate::initial_task_worktree_context(&project, None, worktree_path, cx);
            cx.new(|_| ProjectContext::new(vec![worktree_context]).with_skills(parent_skills))
        } else if let Some(ref working_dir) = working_dir {
            let parent_skills = parent_thread
                .read(cx)
                .project_context
                .read(cx)
                .skills()
                .to_vec();
            let (worktree_context, _) =
                crate::initial_task_worktree_context(&project, None, working_dir, cx);
            cx.new(|_| ProjectContext::new(vec![worktree_context]).with_skills(parent_skills))
        } else {
            parent_thread.read(cx).project_context.clone()
        };
        let context_server_registry = parent_thread.read(cx).context_server_registry.clone();
        let templates = parent_thread.read(cx).templates.clone();
        let parent_model = parent_thread.read(cx).model().cloned();
        let parent_action_log = parent_thread.read(cx).action_log().clone();
        let action_log =
            cx.new(|_cx| ActionLog::new(project.clone()).with_linked_action_log(parent_action_log));
        let mut thread = Self::new_internal(
            project,
            project_context,
            context_server_registry,
            templates,
            parent_model,
            action_log,
            profile.clone(),
            cx,
        );
        thread.subagent_context = Some(SubagentContext {
            parent_thread_id: parent_thread.read(cx).id().clone(),
            depth: parent_thread.read(cx).depth() + 1,
            explicit_profile: profile,
        });
        thread.task_worktree = task_worktree;
        thread.working_dir = working_dir;
        thread.effective_repo = effective_repo;
        thread.subagent_slot_pool = parent_thread.read(cx).subagent_slot_pool.clone();
        thread.inherit_parent_settings(parent_thread, cx);
        let model_selection = model_selection.cloned().or_else(|| {
            if thread.pinned_profile().is_some()
                && Self::profile_specifies_model(
                    &thread.profile_id,
                    thread.settings_location(cx),
                    cx,
                )
            {
                None
            } else {
                thread.agent_settings(cx).subagent_model.clone()
            }
        });
        if let Some(model_selection) = model_selection {
            thread.inherits_parent_model_settings = false;
            thread.apply_model_selection(&model_selection, cx);
        } else if thread.pinned_profile().is_some()
            && Self::profile_specifies_model(&thread.profile_id, thread.settings_location(cx), cx)
        {
            thread.inherits_parent_model_settings = false;
        }
        let parent_budget = parent_thread.read(cx).delegation_budget();
        let child_profile = thread
            .pinned_profile()
            .as_ref()
            .and_then(|id| thread.agent_settings(cx).profiles.get(id));
        thread.delegation_budget =
            agent_settings::child_remaining_budget(parent_budget, child_profile);
        thread
    }

    pub fn new(
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        model: Option<LanguageModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_internal(
            project.clone(),
            project_context,
            context_server_registry,
            templates,
            model,
            cx.new(|_cx| ActionLog::new(project)),
            None,
            cx,
        )
    }

    fn new_internal(
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        model: Option<LanguageModel>,
        action_log: Entity<ActionLog>,
        profile: Option<AgentProfileId>,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings_location = Self::project_settings_location(&project, cx);
        let settings = AgentSettings::get(settings_location, cx);
        // Honor an explicitly requested profile (e.g. one passed via `spawn_agent`),
        // then apply the restricted-workspace downgrade so a subagent spawned into a
        // partially-trusted project lands on the minimal profile when appropriate.
        let requested_profile = profile.unwrap_or_else(|| settings.default_profile.clone());
        let (profile_id, profile_downgraded_for_restricted_workspace) =
            Self::profile_for_restricted_workspace(requested_profile, &project, cx);
        let default_profile = settings.default_profile.clone();

        // Get profile settings before resolving model (to avoid borrow conflicts)
        let profile_settings = settings.profiles.get(&profile_id).cloned();
        let global_default_model = settings.default_model.clone();
        let turn_watchdog_seconds = settings.turn_watchdog_seconds;

        // Resolve model from the requested profile when it differs from the
        // default, falling back to the model passed in by the caller.
        let model = if profile_id != default_profile {
            // A specific profile was requested, try to use its model
            Self::resolve_profile_model_with_location(&profile_id, settings_location, cx).or(model)
        } else {
            model
        };

        // Get thinking settings from the profile's default model if available
        let enable_thinking = profile_settings
            .as_ref()
            .and_then(|p| p.default_model.as_ref())
            .or(global_default_model.as_ref())
            .is_some_and(|model| model.enable_thinking);
        let thinking_effort = profile_settings
            .as_ref()
            .and_then(|p| p.default_model.as_ref())
            .or(global_default_model.as_ref())
            .and_then(|model| model.effort.clone());
        let speed = profile_settings
            .as_ref()
            .and_then(|p| p.default_model.as_ref())
            .or(global_default_model.as_ref())
            .and_then(|model| model.speed);
        let (prompt_capabilities_tx, prompt_capabilities_rx) =
            watch::channel(Self::prompt_capabilities(model.as_ref()));
        let delegation_budget = profile_settings
            .as_ref()
            .and_then(|p| p.delegation.as_ref())
            .map(|d| d.max_depth)
            .unwrap_or(agent_settings::Delegation::default().max_depth);
        let model = match model {
            Some(model) => ThreadModel::Ready(model),
            None => Self::user_configured_model_selection(cx)
                .map_or(ThreadModel::Unset, ThreadModel::Unresolved),
        };
        Self {
            id: acp_v2::SessionId::new(uuid::Uuid::new_v4().to_string()),
            prompt_id: PromptId::new(),
            updated_at: Utc::now(),
            title: None,
            pending_title_generation: None,
            title_generation_error: None,
            pending_summary_generation: None,
            summary: None,
            messages: Vec::new(),
            retained_history_revision: 0,
            user_store: project.read(cx).user_store(),
            running_turn: None,
            end_turn_at_next_boundary: false,
            pending_message: None,
            tools: BTreeMap::default(),
            request_token_usage: HashMap::default(),
            cumulative_token_usage: TokenUsage::default(),
            current_request_token_usage: TokenUsage::default(),
            pending_compaction_telemetry: None,
            initial_project_snapshot: {
                let project_snapshot = Self::project_snapshot(project.clone(), cx);
                cx.foreground_executor()
                    .spawn(async move { Some(project_snapshot.await) })
                    .shared()
            },
            context_server_registry,
            profile_id,
            profile_downgraded_for_restricted_workspace,
            project_context,
            templates,
            model,
            summarization_model: None,
            thinking_enabled: enable_thinking,
            speed,
            thinking_effort,
            prompt_capabilities_tx,
            prompt_capabilities_rx,
            project,
            action_log,
            subagent_context: None,
            subagent_slot_pool: Arc::new(SubagentSlotPool::default()),
            draft_prompt: None,
            ui_scroll_position: None,
            running_subagents: Vec::new(),
            inherits_parent_model_settings: true,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: Rc::new(RefCell::new(ThreadSandboxGrants::default())),
            delegation_budget,
            task_worktree: None,
            effective_repo: None,
            working_dir: None,
            task_id: None,
            goal_id: None,
            is_canceling: false,
            was_canceled: false,
            watchdog_timeout: turn_watchdog_seconds,
        }
    }

    /// Copies runtime-mutable settings from the parent thread so that
    /// subagents start with the same configuration the user selected.
    /// Every property that `set_*` propagates to `running_subagents`
    /// should be inherited here as well.
    fn inherit_parent_settings(&mut self, parent_thread: &Entity<Thread>, cx: &mut Context<Self>) {
        let parent = parent_thread.read(cx);
        self.watchdog_timeout = parent.watchdog_timeout;
        self.speed = parent.speed;
        self.thinking_enabled = parent.thinking_enabled;
        self.thinking_effort = parent.thinking_effort.clone();
        self.summarization_model = parent.summarization_model.clone();
        // A subagent spawned with an explicit profile keeps it: the profile
        // determines which tools, context servers and model are available to
        // it, so the parent's profile must not take precedence.
        if self.pinned_profile().is_none() {
            self.profile_id = parent.profile_id.clone();
            self.profile_downgraded_for_restricted_workspace =
                parent.profile_downgraded_for_restricted_workspace;
        }
    }

    /// The profile explicitly requested via `spawn_agent` when this subagent
    /// was spawned, if any. While set, the subagent keeps this profile even
    /// when the parent thread's profile changes.
    fn pinned_profile(&self) -> Option<AgentProfileId> {
        self.subagent_context
            .as_ref()
            .and_then(|context| context.explicit_profile.clone())
    }

    /// Whether the given profile configures its own default model, meaning
    /// parent model changes must not propagate to a subagent using it.
    fn profile_specifies_model(
        profile_id: &AgentProfileId,
        location: Option<SettingsLocation>,
        cx: &App,
    ) -> bool {
        AgentSettings::get(location, cx)
            .profiles
            .get(profile_id)
            .is_some_and(|profile| profile.default_model.is_some())
    }

    fn apply_model_selection(
        &mut self,
        selection: &LanguageModelSelection,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = Self::resolve_model_from_selection(selection, cx) else {
            log::warn!(
                "failed to resolve configured subagent model: {}/{}",
                selection.provider.0,
                selection.model
            );
            return;
        };

        self.thinking_enabled = selection.enable_thinking && model.supports_thinking();
        self.thinking_effort = selection.effort.clone();
        self.speed = selection.speed.filter(|_| model.supports_fast_mode());
        self.prompt_capabilities_tx
            .send(Self::prompt_capabilities(Some(&model)))
            .log_err();
        self.model = ThreadModel::Ready(model);
    }

    pub fn id(&self) -> &acp_v2::SessionId {
        &self.id
    }

    // Only used by Seatbelt-style sandboxes (macOS); Linux relies on bwrap's
    // tmpfs `/tmp` and Windows on the WSL bwrap tmpfs, so neither needs a
    // per-thread temp directory.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub(crate) fn sandboxed_terminal_temp_dir(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<PathBuf> {
        if let Some(temp_dir) = &self.sandboxed_terminal_temp_dir {
            std::fs::create_dir_all(temp_dir).with_context(|| {
                format!(
                    "failed to recreate sandboxed terminal temp directory {}",
                    temp_dir.display()
                )
            })?;
            return Ok(temp_dir.clone());
        }

        let temp_dir = tempfile::Builder::new()
            .prefix("zed-agent-terminal-")
            .tempdir()
            .context("failed to create sandboxed terminal temp directory")?;
        let temp_dir = temp_dir.keep();
        self.sandboxed_terminal_temp_dir = Some(temp_dir.clone());
        cx.notify();
        Ok(temp_dir)
    }

    pub fn replay(
        &mut self,
        cx: &mut Context<Self>,
    ) -> mpsc::UnboundedReceiver<Result<ThreadEvent>> {
        let (tx, rx) = mpsc::unbounded();
        let stream = ThreadEventStream::new(tx);
        for (message_ix, message) in self.messages.iter().enumerate() {
            match &**message {
                Message::User(user_message) => stream.send_user_message(user_message),
                Message::Agent(assistant_message) => {
                    for content in &assistant_message.content {
                        match content {
                            AgentMessageContent::Text(text) => stream.send_text(text),
                            AgentMessageContent::Thinking { text, .. } => {
                                stream.send_thinking(text)
                            }
                            AgentMessageContent::RedactedThinking(_) => {}
                            AgentMessageContent::ToolUse(tool_use) => {
                                self.replay_tool_call(
                                    tool_use,
                                    assistant_message.tool_results.get(&tool_use.id),
                                    message_ix,
                                    &stream,
                                    cx,
                                );
                            }
                        }
                    }
                }
                Message::Resume => {}
                Message::Compaction(info) => {
                    let compaction_id = acp_thread::ContextCompactionId(
                        format!("replay-compaction-{message_ix}").into(),
                    );
                    match info {
                        CompactionInfo::Summary(summary) => {
                            stream.send_context_compaction(
                                compaction_id.clone(),
                                acp_thread::ContextCompactionStatus::Completed,
                            );
                            stream.send_context_compaction_update(compaction_id.clone(), summary);
                        }
                        CompactionInfo::ProviderNative { .. } => {
                            stream.send_context_compaction(
                                compaction_id,
                                acp_thread::ContextCompactionStatus::Completed,
                            );
                        }
                    }
                }
            }
        }
        rx
    }

    fn replay_tool_call(
        &self,
        tool_use: &LanguageModelToolUse,
        tool_result: Option<&LanguageModelToolResult>,
        owning_message_ix: usize,
        stream: &ThreadEventStream,
        cx: &mut Context<Self>,
    ) {
        if tool_result.is_some_and(Self::is_canceled_tool_result)
            && tool_use.name.as_ref() != "spawn_agent"
        {
            return;
        }

        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use.id);
        let output = tool_result
            .as_ref()
            .and_then(|result| result.output.clone());
        let replay_content = tool_result.and_then(Self::tool_result_content_for_replay);
        let status = tool_result
            .as_ref()
            .map_or(acp_v2::ToolCallStatus::Failed, |result| {
                if result.is_error {
                    acp_v2::ToolCallStatus::Failed
                } else {
                    acp_v2::ToolCallStatus::Completed
                }
            });

        // Recorded tool calls use the model-facing name, so a terminal call is
        // always keyed as `terminal` and resolves to the non-sandboxed
        // `TerminalTool` here, even if it originally ran under
        // `SandboxedTerminalTool`. That's safe because both variants share the
        // same `replay` behavior; replay only reconstructs UI state and never
        // re-runs the command or re-applies sandbox policy.
        let tool = self.tools.get(tool_use.name.as_ref()).cloned().or_else(|| {
            self.context_server_registry
                .read(cx)
                .servers()
                .find_map(|(_, tools)| {
                    if let Some(tool) = tools.get(tool_use.name.as_ref()) {
                        Some(tool.clone())
                    } else {
                        None
                    }
                })
        });

        let meta = if tool_use.name.as_ref() == "spawn_agent" {
            let session_info = output
                .as_ref()
                .and_then(|out| {
                    serde_json::from_value::<crate::tools::SpawnAgentToolOutput>(out.clone()).ok()
                })
                .and_then(|spawn_out| match spawn_out {
                    crate::tools::SpawnAgentToolOutput::Success { session_info, .. } => {
                        Some(session_info)
                    }
                    crate::tools::SpawnAgentToolOutput::Error { session_info, .. } => session_info,
                })
                .or_else(|| {
                    let json = tool_use.input.clone().into_json().ok()?;
                    let parsed_input =
                        serde_json::from_value::<crate::tools::SpawnAgentToolInput>(json).ok()?;
                    let task_id = parsed_input.task_id.clone();
                    let session_id = parsed_input.session_id.or_else(|| {
                        task_id.as_ref().and_then(|tid| {
                            crate::task_worktree::task_session_id_for_id(&crate::AgentTaskId::from(
                                tid.clone(),
                            ))
                            .map(acp_v2::SessionId::new)
                        })
                    })?;
                    Some(acp_thread::SubagentSessionInfo {
                        session_id,
                        message_start_index: 0,
                        message_end_index: None,
                    })
                });

            session_info.map(|session_info| {
                acp_v2::Meta::from_iter([(
                    acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
                    serde_json::json!(&session_info),
                )])
            })
        } else {
            None
        };

        let Some(tool) = tool else {
            // Tool not found (e.g., MCP server not connected after restart),
            // but still display the saved result if available.
            stream.send_tool_call(
                &tool_call_id,
                &tool_use.name,
                tool_use.name.to_string().into(),
                acp_v2::ToolKind::Other,
                tool_use.input.to_display_json(),
            );
            stream.update_tool_call_fields(&tool_call_id, |update| {
                let mut update = update.status(status);
                if let Some(output) = output {
                    update = update.raw_output(output);
                }
                if let Some(content) = replay_content {
                    update = update.content(content);
                }
                if let Some(meta) = meta.clone() {
                    update = update.meta(meta);
                }
                update
            });
            return;
        };

        let Ok(input) = tool_use.input.clone().into_json() else {
            return;
        };
        let title = tool.initial_title(input.clone(), cx);
        let kind = tool.kind();
        stream.send_tool_call(&tool_call_id, &tool_use.name, title, kind, input.clone());

        if let Some(content) = replay_content {
            stream.update_tool_call_fields(&tool_call_id, |update| update.content(content));
        }

        if let Some(output) = output.clone() {
            // For replay, we use a dummy cancellation receiver since the tool already completed
            let (_cancellation_tx, cancellation_rx) = watch::channel(false);
            let tool_event_stream = ToolCallEventStream::new(
                tool_use.id.clone(),
                tool_call_id.clone(),
                stream.clone(),
                Some(self.project.read(cx).fs().clone()),
                cancellation_rx,
                self.sandbox_grants.clone(),
                Some(cx.weak_entity()),
                Some(self.project.clone()),
                Some(self.profile().clone()),
                self.is_subagent(),
            );
            tool.replay(input, output, tool_event_stream, cx).log_err();
        }

        if tool_use.name.as_ref() == "spawn_agent" && output.is_none() {
            stream.update_tool_call_fields(&tool_call_id, |update| {
                let update = update.content(vec![
                    "spawn_agent canceled: result not delivered"
                        .to_string()
                        .into(),
                ]);
                match meta.clone() {
                    Some(meta) => update.meta(meta),
                    None => update,
                }
            });
        }

        stream.update_tool_call_fields(&tool_call_id, |update| {
            let update = update.status(status);
            let update = if let Some(output) = output {
                update.raw_output(output)
            } else {
                update
            };
            match meta {
                Some(meta) => update.meta(meta),
                None => update,
            }
        });
    }

    /// A canceled tool result carries only the model-facing `TOOL_CANCELED_MESSAGE`
    /// sentinel (inserted exactly when a tool had no real result). It's never
    /// meaningful to the user, so we detect it to skip replaying the tool call.
    fn is_canceled_tool_result(tool_result: &LanguageModelToolResult) -> bool {
        tool_result.is_error
            && matches!(
                tool_result.content.as_slice(),
                [LanguageModelToolResultContent::Text(text)]
                    if text.as_ref() == TOOL_CANCELED_MESSAGE
            )
    }

    fn tool_result_content_for_replay(
        tool_result: &LanguageModelToolResult,
    ) -> Option<Vec<acp_v2::ToolCallContent>> {
        let has_image = tool_result
            .content
            .iter()
            .any(|part| matches!(part, LanguageModelToolResultContent::Image(_)));
        if !has_image && tool_result.output.is_some() {
            return None;
        }

        let content = tool_result
            .content
            .iter()
            .filter_map(|part| match part {
                LanguageModelToolResultContent::Text(text) => {
                    if text.is_empty() {
                        None
                    } else {
                        Some(acp_v2::ToolCallContent::from(text.to_string()))
                    }
                }
                LanguageModelToolResultContent::Image(image) => {
                    Some(acp_v2::ToolCallContent::from(acp_v2::ContentBlock::Image(
                        acp_v2::ImageContent::new(image.source.clone(), "image/png"),
                    )))
                }
            })
            .collect::<Vec<_>>();

        if content.is_empty() {
            None
        } else {
            Some(content)
        }
    }

    pub fn from_db(
        id: acp_v2::SessionId,
        db_thread: DbThread,
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        context_server_registry: Entity<ContextServerRegistry>,
        templates: Arc<Templates>,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings_location = Self::project_settings_location(&project, cx);
        let profile_id = db_thread.profile.unwrap_or_else(|| {
            AgentSettings::get(settings_location, cx)
                .default_profile
                .clone()
        });

        let saved_selection = db_thread.model.map(|model| SelectedModel {
            provider: model.provider.into(),
            model: model.model.into(),
        });

        let resolved_saved_model = LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            saved_selection
                .as_ref()
                .and_then(|selection| registry.select_model(selection, cx))
        });

        let model = match (resolved_saved_model, saved_selection) {
            (Some(model), _) => ThreadModel::Ready(model),
            (None, Some(selection)) => ThreadModel::Unresolved(selection),
            (None, None) => {
                Self::resolve_profile_model_with_location(&profile_id, settings_location, cx)
                    .or_else(|| {
                        LanguageModelRegistry::global(cx)
                            .update(cx, |registry, _cx| registry.default_model())
                    })
                    .map_or(ThreadModel::Unset, ThreadModel::Ready)
            }
        };

        let (prompt_capabilities_tx, prompt_capabilities_rx) =
            watch::channel(Self::prompt_capabilities(model.as_model()));

        let action_log = cx.new(|_| ActionLog::new(project.clone()));

        let delegation_budget = if db_thread.subagent_context.is_some() {
            0
        } else {
            AgentSettings::get(settings_location, cx)
                .profiles
                .get(&profile_id)
                .and_then(|p| p.delegation.as_ref())
                .map(|d| d.max_depth)
                .unwrap_or(agent_settings::Delegation::default().max_depth)
        };

        let mut messages = Vec::with_capacity(db_thread.messages.len());
        for message in db_thread.messages {
            match message.as_ref() {
                Message::Agent(agent_message) => {
                    let mut agent_message = agent_message.clone();
                    let mut changed = false;
                    for content in &agent_message.content {
                        if let AgentMessageContent::ToolUse(tool_use) = content {
                            if !agent_message.tool_results.contains_key(&tool_use.id) {
                                agent_message.tool_results.insert(
                                    tool_use.id.clone(),
                                    LanguageModelToolResult {
                                        tool_use_id: tool_use.id.clone(),
                                        tool_name: tool_use.name.clone(),
                                        is_error: true,
                                        content: vec![LanguageModelToolResultContent::Text(
                                            "Tool execution interrupted by application shutdown"
                                                .into(),
                                        )],
                                        output: None,
                                    },
                                );
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        messages.push(Arc::new(Message::Agent(agent_message)));
                    } else {
                        messages.push(message);
                    }
                }
                _ => messages.push(message),
            }
        }

        Self {
            id,
            prompt_id: PromptId::new(),
            title: if db_thread.title.is_empty() {
                None
            } else {
                Some(db_thread.title.clone())
            },
            pending_title_generation: None,
            title_generation_error: None,
            pending_summary_generation: None,
            summary: db_thread.detailed_summary,
            messages,
            retained_history_revision: 0,
            user_store: project.read(cx).user_store(),
            running_turn: None,
            end_turn_at_next_boundary: false,
            pending_message: None,
            tools: BTreeMap::default(),
            request_token_usage: db_thread.request_token_usage.clone(),
            cumulative_token_usage: db_thread.cumulative_token_usage,
            current_request_token_usage: TokenUsage::default(),
            pending_compaction_telemetry: None,
            initial_project_snapshot: Task::ready(db_thread.initial_project_snapshot).shared(),
            context_server_registry,
            profile_id,
            profile_downgraded_for_restricted_workspace: false,
            project_context,
            templates,
            model,
            summarization_model: None,
            thinking_enabled: db_thread.thinking_enabled,
            thinking_effort: db_thread.thinking_effort,
            speed: db_thread.speed,
            project,
            action_log,
            updated_at: db_thread.updated_at,
            prompt_capabilities_tx,
            prompt_capabilities_rx,
            subagent_context: db_thread.subagent_context,
            subagent_slot_pool: Arc::new(SubagentSlotPool::default()),
            draft_prompt: db_thread.draft_prompt,
            ui_scroll_position: db_thread.ui_scroll_position.map(|sp| gpui::ListOffset {
                item_ix: sp.item_ix,
                offset_in_item: gpui::px(sp.offset_in_item),
            }),
            running_subagents: Vec::new(),
            inherits_parent_model_settings: true,
            sandboxed_terminal_temp_dir: db_thread.sandboxed_terminal_temp_dir,
            sandbox_grants: Rc::new(RefCell::new(ThreadSandboxGrants::from_db(
                &db_thread.sandbox_grants,
            ))),
            delegation_budget,
            task_worktree: None,
            effective_repo: db_thread.effective_repo,
            working_dir: db_thread.working_dir,
            task_id: db_thread.task_id,
            goal_id: db_thread.goal_id,
            is_canceling: false,
            was_canceled: false,
            watchdog_timeout: AgentSettings::get(settings_location, cx).turn_watchdog_seconds,
        }
    }

    pub fn sandbox_status(&self, cx: &App) -> Option<(ThreadSandbox, ThreadSandbox)> {
        if !self.sandboxing_available(cx) {
            return None;
        }
        let persistent = self.agent_settings(cx).sandbox_permissions.clone();
        let protected_paths = sandbox_protected_paths(self.project.read(cx), cx);
        let grants = self.sandbox_grants.borrow();
        let settings = crate::sandboxing::settings_thread_sandbox(&persistent)
            .with_protected_paths(protected_paths.clone());
        let thread = grants
            .thread_sandbox()
            .with_protected_paths(protected_paths);
        Some((settings, thread))
    }

    pub fn refresh_verified_sandbox_status(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<(SandboxStatusKey, SandboxStatusRefresh)> {
        if !self.sandboxing_available(cx) {
            return None;
        }

        let persistent = self.agent_settings(cx).sandbox_permissions.clone();
        let settings_sandbox = crate::sandboxing::settings_thread_sandbox(&persistent);
        let grants = self.sandbox_grants.borrow();
        let thread_sandbox = grants.thread_sandbox();
        drop(grants);

        let project = self.project.read(cx);
        let baseline_writable_paths = sandbox_worktree_writable_paths(project, cx);
        let protected_paths = sandbox_protected_paths(project, cx);

        let key = SandboxStatusKey {
            settings_sandbox: settings_sandbox.clone(),
            thread_sandbox: thread_sandbox.clone(),
            baseline_writable_paths: baseline_writable_paths.clone(),
            protected_paths: protected_paths.clone(),
        };

        Some((
            key,
            SandboxStatusRefresh::Ready(VerifiedSandboxStatus {
                settings_sandbox: settings_sandbox.with_protected_paths(protected_paths.clone()),
                thread_sandbox: thread_sandbox.with_protected_paths(protected_paths),
                baseline_writable_paths,
            }),
        ))
    }

    /// Whether agent terminal commands are sandboxed for this thread's project,
    /// so the UI can decide whether to surface the sandbox status at all.
    pub fn sandboxing_enabled(&self, cx: &App) -> bool {
        sandboxing_enabled_for_project(self.project.read(cx), cx)
    }

    /// Whether sandboxing is *applicable* for this thread's project (feature on,
    /// local project, supported platform), regardless of whether it's been
    /// turned off in settings. The UI shows the sandbox indicator whenever this
    /// is true, drawing it struck-out when sandboxing is disabled.
    pub fn sandboxing_available(&self, cx: &App) -> bool {
        sandboxing_available_for_project(self.project.read(cx), cx)
    }

    /// The directory subtrees the sandbox always grants write access to for this
    /// thread's project (its worktree roots), derived from the same source the
    /// terminal tool uses when it actually builds the sandbox.
    pub fn sandbox_baseline_writable_paths(&self, cx: &App) -> Vec<PathBuf> {
        crate::sandboxing::sandbox_worktree_writable_paths(self.project.read(cx), cx)
    }

    /// A field added here must also go in `StreamingSaveKey`, unless saving it
    /// can wait until the response finishes streaming. The in-flight
    /// `pending_message` is deliberately included: a crash mid-turn (for
    /// example while subagents run) still leaves the tool calls on disk, and
    /// `from_db` finalizes dangling tool uses with synthetic canceled results.
    pub fn to_db(&self, cx: &App) -> Task<DbThread> {
        let initial_project_snapshot = self.initial_project_snapshot.clone();
        let mut messages = self.messages.clone();
        if let Some(pending) = &self.pending_message
            && !pending.content.is_empty()
        {
            messages.push(Arc::new(Message::Agent(pending.clone())));
        }
        let mut thread = DbThread {
            title: self.title().unwrap_or_default(),
            messages,
            updated_at: self.updated_at,
            detailed_summary: self.summary.clone(),
            initial_project_snapshot: None,
            cumulative_token_usage: self.cumulative_token_usage,
            request_token_usage: self.request_token_usage.clone(),
            model: (&self.model).into(),
            profile: Some(self.profile_id.clone()),
            subagent_context: self.subagent_context.clone(),
            speed: self.speed,
            thinking_enabled: self.thinking_enabled,
            thinking_effort: self.thinking_effort.clone(),
            draft_prompt: self.draft_prompt.clone(),
            ui_scroll_position: self.ui_scroll_position.map(|lo| {
                crate::db::SerializedScrollPosition {
                    item_ix: lo.item_ix,
                    offset_in_item: lo.offset_in_item.as_f32(),
                }
            }),
            sandboxed_terminal_temp_dir: self.sandboxed_terminal_temp_dir.clone(),
            sandbox_grants: self.sandbox_grants.borrow().to_db(),
            task_id: self.task_id.clone(),
            goal_id: self.goal_id.clone(),
            working_dir: self.working_dir.clone(),
            effective_repo: self.effective_repo.clone(),
        };

        cx.background_spawn(async move {
            let initial_project_snapshot = initial_project_snapshot.await;
            thread.initial_project_snapshot = initial_project_snapshot;
            thread
        })
    }

    pub(crate) fn is_streaming_message(&self) -> bool {
        self.pending_message.is_some()
    }

    pub(crate) fn streaming_save_key(&self) -> StreamingSaveKey {
        StreamingSaveKey {
            message_count: self.messages.len(),
            retained_history_revision: self.retained_history_revision,
            title: self.title.clone(),
            summary: self.summary.clone(),
            model: (&self.model).into(),
            profile_id: self.profile_id.clone(),
            speed: self.speed,
            thinking_enabled: self.thinking_enabled,
            thinking_effort: self.thinking_effort.clone(),
            sandboxed_terminal_temp_dir: self.sandboxed_terminal_temp_dir.clone(),
            sandbox_grants: self.sandbox_grants.borrow().to_db(),
            task_id: self.task_id.clone(),
            goal_id: self.goal_id.clone(),
            pending_tool_uses: self.pending_message.as_ref().map_or(0, |message| {
                message
                    .content
                    .iter()
                    .filter(|content| matches!(content, AgentMessageContent::ToolUse(_)))
                    .count()
            }),
            pending_tool_results: self
                .pending_message
                .as_ref()
                .map_or(0, |message| message.tool_results.len()),
        }
    }

    /// Create a snapshot of the current project state including git information and unsaved buffers.
    fn project_snapshot(
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Arc<ProjectSnapshot>> {
        let task = project::telemetry_snapshot::TelemetrySnapshot::new(&project, cx);
        cx.spawn(async move |_, _| {
            let snapshot = task.await;

            Arc::new(ProjectSnapshot {
                worktree_snapshots: snapshot.worktree_snapshots,
                timestamp: Utc::now(),
            })
        })
    }

    pub fn project_context(&self) -> &Entity<ProjectContext> {
        &self.project_context
    }

    pub fn set_project_context(&mut self, project_context: Entity<ProjectContext>) {
        self.project_context = project_context;
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn action_log(&self) -> &Entity<ActionLog> {
        &self.action_log
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.title.is_none()
    }

    pub fn draft_prompt(&self) -> Option<&[acp_v2::ContentBlock]> {
        self.draft_prompt.as_deref()
    }

    pub fn set_draft_prompt(&mut self, prompt: Option<Vec<acp_v2::ContentBlock>>) {
        self.draft_prompt = prompt;
    }

    pub fn ui_scroll_position(&self) -> Option<gpui::ListOffset> {
        self.ui_scroll_position
    }

    pub fn set_ui_scroll_position(&mut self, position: Option<gpui::ListOffset>) {
        self.ui_scroll_position = position;
    }

    pub fn model(&self) -> Option<&LanguageModel> {
        self.model.as_model()
    }

    pub fn thread_model(&self) -> &ThreadModel {
        &self.model
    }

    pub(crate) fn ensure_model(
        &mut self,
        default_model: Option<&LanguageModel>,
        cx: &mut Context<Self>,
    ) {
        let resolved = match &self.model {
            ThreadModel::Ready(_) => return,
            ThreadModel::Unresolved(selection) => LanguageModelRegistry::global(cx)
                .update(cx, |registry, cx| registry.select_model(selection, cx)),
            ThreadModel::Unset => default_model.cloned(),
        };

        if let Some(model) = resolved {
            self.set_model(model, cx);
        }
    }

    pub fn set_model(&mut self, model: LanguageModel, cx: &mut Context<Self>) {
        let old_usage = self.latest_token_usage();
        self.model = ThreadModel::Ready(model.clone());
        let new_caps = Self::prompt_capabilities(self.model.as_model());
        let new_usage = self.latest_token_usage();
        if old_usage != new_usage {
            cx.emit(TokenUsageUpdated(new_usage));
        }
        self.prompt_capabilities_tx.send(new_caps).log_err();
        cx.emit(ModelChanged);

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_model(model.clone(), cx);
                    }
                })
                .ok();
        }

        cx.notify()
    }

    /// Re-selects this thread's model from its provider when that provider's
    /// state changes, so names and capabilities that update after a model is
    /// created (e.g. a local model finishing loading) reach the thread.
    pub fn refresh_model(&mut self, provider_id: &LanguageModelProviderId, cx: &mut Context<Self>) {
        let Some(current) = self.model() else {
            return;
        };
        if &current.provider_id != provider_id {
            return;
        }
        let Some(model) = LanguageModelRegistry::read_global(cx)
            .provider(provider_id)
            .into_iter()
            .flat_map(|provider| provider.provided_models(cx))
            .find(|model| model.id == current.id)
        else {
            return;
        };
        if model == *current {
            return;
        }
        self.set_model(model, cx);
    }

    pub fn summarization_model(&self) -> Option<&LanguageModel> {
        self.summarization_model.as_ref()
    }

    pub fn set_summarization_model(
        &mut self,
        model: Option<LanguageModel>,
        cx: &mut Context<Self>,
    ) {
        self.summarization_model = model.clone();

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    thread.set_summarization_model(model.clone(), cx)
                })
                .ok();
        }
        cx.notify()
    }

    pub fn thinking_enabled(&self) -> bool {
        self.thinking_enabled
    }

    pub fn set_thinking_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.thinking_enabled = enabled;

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_thinking_enabled(enabled, cx);
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn thinking_effort(&self) -> Option<&String> {
        self.thinking_effort.as_ref()
    }

    pub fn set_thinking_effort(&mut self, effort: Option<String>, cx: &mut Context<Self>) {
        self.thinking_effort = effort.clone();

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_thinking_effort(effort.clone(), cx)
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn speed(&self) -> Option<Speed> {
        self.speed
    }

    pub fn set_speed(&mut self, speed: Speed, cx: &mut Context<Self>) {
        self.speed = Some(speed);

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    if thread.inherits_parent_model_settings {
                        thread.set_speed(speed, cx);
                    }
                })
                .ok();
        }
        cx.notify();
    }

    pub fn last_message(&self) -> Option<&Message> {
        self.messages.last().map(std::ops::Deref::deref)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn last_received_or_pending_message(&self) -> Option<Arc<Message>> {
        if let Some(message) = self.pending_message.clone() {
            Some(Arc::new(Message::Agent(message)))
        } else {
            self.messages.last().cloned()
        }
    }

    pub fn add_default_tools(
        &mut self,
        environment: Rc<dyn ThreadEnvironment>,
        cx: &mut Context<Self>,
    ) {
        // Only update the agent location for the root thread, not for subagents.
        let update_agent_location = self.parent_thread_id().is_none();

        let language_registry = self.project.read(cx).languages().clone();
        self.add_tool(CopyPathTool::new(self.project.clone()));
        self.add_tool(CreateDirectoryTool::new(self.project.clone()));
        self.add_tool(DeletePathTool::new(
            self.project.clone(),
            self.action_log.clone(),
        ));
        self.add_tool(EditFileTool::new(
            self.project.clone(),
            cx.weak_entity(),
            self.action_log.clone(),
            language_registry.clone(),
        ));
        self.add_tool(WriteFileTool::new(
            self.project.clone(),
            cx.weak_entity(),
            self.action_log.clone(),
            language_registry,
        ));
        self.add_tool(FetchTool::new(self.project.read(cx).client().http_client()));
        self.add_tool(FindPathTool::new(self.project.clone()));
        self.add_tool(GrepTool::new(self.project.clone()));
        self.add_tool(ListDirectoryTool::new(self.project.clone()));
        self.add_tool(MovePathTool::new(self.project.clone()));
        self.add_tool(ReadFileTool::new(
            self.project.clone(),
            self.action_log.clone(),
            update_agent_location,
        ));
        // Register terminal tool variants; `enabled_tools` exposes the one
        // matching the current sandbox state to the model as `terminal`.
        self.add_tool(TerminalTool::new(self.project.clone(), environment.clone()));
        self.add_tool(SandboxedTerminalTool::new(
            self.project.clone(),
            environment.clone(),
        ));
        self.add_tool(WebSearchTool);

        self.add_tool(AskUserTool);

        self.add_tool(DiagnosticsTool::new(self.project.clone()));

        let code_action_store: CodeActionStore = cx.new(|_cx| None);
        self.add_tool(FindReferencesTool::new(self.project.clone()));
        self.add_tool(GetCodeActionsTool::new(
            self.project.clone(),
            code_action_store.clone(),
        ));
        self.add_tool(ApplyCodeActionTool::new(
            self.project.clone(),
            code_action_store,
        ));
        self.add_tool(GoToDefinitionTool::new(self.project.clone()));
        self.add_tool(RenameTool::new(self.project.clone()));

        // `spawn_agent` is registered on every thread; `enabled_tools` hides
        // it from the model when `agent.nested_sub_agents` doesn't allow
        // spawning at this thread's depth. Keeping registration unconditional
        // means the depth limit can respond to settings changes mid-session.
        self.add_tool(
            SpawnAgentTool::new(environment.clone()).with_templates(self.templates.clone()),
        );

        // Sibling-thread tools are exposed at every depth: a subagent should
        // still be able to kick off independent sibling work on behalf of the
        // user, even when it can no longer nest further subagents. Visibility
        // to the model is gated by `CreateThreadToolFeatureFlag` in
        // `Thread::enabled_tools`.
        self.add_tool(CreateThreadTool::new(environment.clone()));
        self.add_tool(ListAgentsAndModelsTool::new(environment));
    }

    pub fn add_tool<T: AgentTool>(&mut self, tool: T) {
        debug_assert!(
            !self.tools.contains_key(T::NAME),
            "Duplicate tool name: {}",
            T::NAME,
        );
        self.tools.insert(T::NAME.into(), tool.erase());
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_tool(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    pub fn enabled_tool_names(&self, cx: &App) -> Vec<SharedString> {
        self.enabled_tools(cx).keys().cloned().collect()
    }

    pub fn profile(&self) -> &AgentProfileId {
        &self.profile_id
    }

    /// Whether this thread's profile was downgraded to `minimal` at thread start
    /// because the workspace is restricted.
    pub fn profile_was_downgraded(&self) -> bool {
        self.profile_downgraded_for_restricted_workspace
    }

    /// Computes the profile a thread should start with, given the user's chosen
    /// profile. In a restricted workspace, the built-in `write`/`ask` profiles
    /// are downgraded to `minimal` — but only when both the chosen profile and
    /// `minimal` are unmodified, shipped defaults, so we never override a user's
    /// custom or customized profiles.
    ///
    /// Returns the (possibly downgraded) profile and whether a downgrade
    /// happened.
    fn profile_for_restricted_workspace(
        profile_id: AgentProfileId,
        project: &Entity<Project>,
        cx: &App,
    ) -> (AgentProfileId, bool) {
        let is_write_or_ask = profile_id.as_str() == builtin_profiles::WRITE
            || profile_id.as_str() == builtin_profiles::ASK;
        let minimal = AgentProfileId(builtin_profiles::MINIMAL.into());
        if is_write_or_ask
            && TrustedWorktrees::has_restricted_worktrees(&project.read(cx).worktree_store(), cx)
            && AgentProfileSettings::is_unmodified_default(&profile_id, cx)
            && AgentProfileSettings::is_unmodified_default(&minimal, cx)
        {
            (minimal, true)
        } else {
            (profile_id, false)
        }
    }

    pub fn set_profile(&mut self, profile_id: AgentProfileId, cx: &mut Context<Self>) {
        // An explicit selection means any earlier automatic downgrade no longer
        // applies, even if the user re-selects the same profile.
        self.profile_downgraded_for_restricted_workspace = false;

        if self.profile_id == profile_id {
            return;
        }

        self.profile_id = profile_id.clone();

        if self.subagent_context.is_none() {
            let profile_settings = self.agent_settings(cx).profiles.get(&self.profile_id);
            self.delegation_budget = profile_settings
                .and_then(|p| p.delegation.as_ref())
                .map(|d| d.max_depth)
                .unwrap_or(agent_settings::Delegation::default().max_depth);
        }

        // Swap to the profile's preferred model when available.
        if let Some(model) = self.resolve_profile_model(&self.profile_id, cx) {
            self.set_model(model, cx);
        }

        for subagent in &self.running_subagents {
            subagent
                .update(cx, |thread, cx| {
                    // Subagents spawned with an explicit profile via
                    // `spawn_agent` keep that profile.
                    if thread.pinned_profile().is_none() {
                        thread.set_profile(profile_id.clone(), cx);
                    }
                })
                .ok();
        }
    }

    /// Activates a profile explicitly requested via `spawn_agent`, e.g. when
    /// resuming an existing subagent session with a profile. Pins the
    /// subagent to the profile so the parent's later profile changes no
    /// longer propagate to it.
    pub fn apply_explicit_profile(&mut self, profile_id: AgentProfileId, cx: &mut Context<Self>) {
        let is_subagent = self.subagent_context.is_some();
        let (profile_id, _) = Self::profile_for_restricted_workspace(profile_id, &self.project, cx);
        if is_subagent {
            if let Some(context) = self.subagent_context.as_mut() {
                context.explicit_profile = Some(profile_id.clone());
            }
            if Self::profile_specifies_model(&profile_id, self.settings_location(cx), cx) {
                self.inherits_parent_model_settings = false;
            }
        }
        self.set_profile(profile_id, cx);
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.was_canceled = true;
        self.is_canceling = true;
        let thread_id = self.id.clone();
        let task_id = self.task_id.as_deref().unwrap_or("-");
        let active_turn = self.running_turn.is_some();
        let subagent_count = self.running_subagents.len();
        log::info!(
            "[cancel-audit] thread={} task_id={} source=thread_cancel active_turn={} subagents={}",
            thread_id,
            task_id,
            active_turn,
            subagent_count
        );

        for subagent in self.running_subagents.drain(..) {
            if let Some(subagent) = subagent.upgrade() {
                let (subagent_id, subagent_task_id) =
                    subagent.read_with(cx, |subagent_thread, _| {
                        (
                            subagent_thread.id.clone(),
                            subagent_thread.task_id().unwrap_or("-").to_string(),
                        )
                    });
                log::info!(
                    "[cancel-audit] thread={} source=cascade_to_subagent subagent={} subagent_task_id={}",
                    thread_id,
                    subagent_id,
                    subagent_task_id
                );
                subagent
                    .update(cx, |thread, cx| thread.request_cancel(cx))
                    .detach();
            }
        }

        crate::task_worktree::sweep_guards_for_thread(&self.id);
        let Some(running_turn) = self.running_turn.take() else {
            self.flush_pending_message(cx);
            self.is_canceling = false;
            return Task::ready(());
        };

        let prompt_id = self.prompt_id.clone();
        let turn_task = running_turn.cancel();

        cx.spawn(async move |this, cx| {
            turn_task.await;
            this.update(cx, |this, cx| {
                this.is_canceling = false;
                log::info!(
                    "[cancel-audit] thread={} source=thread_cancel_complete",
                    thread_id
                );
                if this.prompt_id == prompt_id {
                    this.flush_pending_message(cx);
                }
            })
            .ok();
        })
    }

    pub(crate) fn request_cancel(&mut self, cx: &mut Context<Self>) -> Task<()> {
        // A native session can own work before there is a model turn to cancel.
        cx.emit(CancellationRequested);
        self.cancel(cx)
    }

    pub fn set_end_turn_at_next_boundary(&mut self, end_at_boundary: bool) {
        self.end_turn_at_next_boundary = end_at_boundary;
    }

    pub fn end_turn_at_next_boundary(&self) -> bool {
        self.end_turn_at_next_boundary
    }

    fn accumulate_token_usage(&mut self, update: language_model::TokenUsage) {
        let previous_accounted_usage = self.current_request_token_usage;
        let current_accounted_usage = TokenUsage {
            input_tokens: previous_accounted_usage
                .input_tokens
                .max(update.input_tokens),
            output_tokens: previous_accounted_usage
                .output_tokens
                .max(update.output_tokens),
            cache_creation_input_tokens: previous_accounted_usage
                .cache_creation_input_tokens
                .max(update.cache_creation_input_tokens),
            cache_read_input_tokens: previous_accounted_usage
                .cache_read_input_tokens
                .max(update.cache_read_input_tokens),
        };
        self.current_request_token_usage = current_accounted_usage;
        self.cumulative_token_usage = self.cumulative_token_usage
            + TokenUsage {
                input_tokens: current_accounted_usage
                    .input_tokens
                    .saturating_sub(previous_accounted_usage.input_tokens),
                output_tokens: current_accounted_usage
                    .output_tokens
                    .saturating_sub(previous_accounted_usage.output_tokens),
                cache_creation_input_tokens: current_accounted_usage
                    .cache_creation_input_tokens
                    .saturating_sub(previous_accounted_usage.cache_creation_input_tokens),
                cache_read_input_tokens: current_accounted_usage
                    .cache_read_input_tokens
                    .saturating_sub(previous_accounted_usage.cache_read_input_tokens),
            };
    }

    fn update_token_usage(&mut self, update: language_model::TokenUsage, cx: &mut Context<Self>) {
        self.accumulate_token_usage(update);

        let Some(last_user_message) = self.last_user_message() else {
            return;
        };

        self.request_token_usage
            .insert(last_user_message.id.clone(), update);
        cx.emit(TokenUsageUpdated(self.latest_token_usage()));
        cx.notify();
    }

    /// Records that the last request overflowed the model's context window so
    /// the token usage indicator reports `Exceeded` instead of the stale usage
    /// from the last successful request. Providers don't report usage for
    /// failed requests, so we synthesize one from the reported overflow (when
    /// available) or the model's context size.
    fn mark_token_limit_exceeded(&mut self, tokens: Option<u64>, cx: &mut Context<Self>) {
        let Some(model) = self.model() else {
            return;
        };
        let input_tokens = tokens.unwrap_or(0).max(model.max_token_count());
        let Some(last_user_message) = self.last_user_message() else {
            return;
        };

        self.request_token_usage.insert(
            last_user_message.id.clone(),
            language_model::TokenUsage {
                input_tokens,
                ..Default::default()
            },
        );
        cx.emit(TokenUsageUpdated(self.latest_token_usage()));
        cx.notify();
    }

    pub fn truncate(
        &mut self,
        client_user_message_id: ClientUserMessageId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        log::info!(
            "[cancel-audit] thread={} message_id={:?} source=truncate",
            self.id,
            client_user_message_id
        );
        self.cancel(cx).detach();
        self.advance_prompt_id();
        // Clear pending message since cancel will try to flush it asynchronously,
        // and we don't want that content to be added after we truncate
        self.pending_message.take();
        let Some(position) = self.messages.iter().position(|msg| {
            matches!(&**msg, Message::User(UserMessage { id, .. }) if id == &client_user_message_id)
        }) else {
            return Err(anyhow!("Message not found"));
        };

        for message in self.messages.drain(position..) {
            match &*message {
                Message::User(message) => {
                    self.request_token_usage.remove(&message.id);
                }
                Message::Agent(_) | Message::Resume | Message::Compaction(_) => {}
            }
        }
        self.clear_summary();
        cx.notify();
        Ok(())
    }

    pub fn latest_request_token_usage(&self) -> Option<language_model::TokenUsage> {
        let last_user_message = self.last_user_message()?;
        let tokens = self.request_token_usage.get(&last_user_message.id)?;
        Some(*tokens)
    }

    pub fn cumulative_token_usage(&self) -> language_model::TokenUsage {
        self.cumulative_token_usage
    }

    /// Maximum input after reserving the selected model's output allowance.
    pub fn input_token_capacity(&self) -> Option<u64> {
        let model = self.model()?;
        Some(compaction_input_capacity(
            model.max_input_tokens(),
            model.max_total_tokens(),
            model.max_output_tokens(),
        ))
    }

    pub fn latest_token_usage(&self) -> Option<acp_thread::TokenUsage> {
        let usage = self.latest_request_token_usage()?;
        let model = self.model()?;
        let input_tokens = total_input_tokens(usage);

        Some(acp_thread::TokenUsage {
            max_tokens: model.max_token_count(),
            max_output_tokens: model.max_output_tokens(),
            used_tokens: usage.total_tokens(),
            input_tokens,
            output_tokens: usage.output_tokens,
        })
    }

    /// Get the total input token count as of the message before the given message.
    ///
    /// Returns `None` if:
    /// - `target_id` is the first message (no previous message)
    /// - The previous message hasn't received a response yet (no usage data)
    /// - `target_id` is not found in the messages
    pub fn tokens_before_message(&self, target_id: &ClientUserMessageId) -> Option<u64> {
        let mut previous_user_message_id: Option<&ClientUserMessageId> = None;

        for message in &self.messages {
            if let Message::User(user_msg) = &**message {
                if &user_msg.id == target_id {
                    let prev_id = previous_user_message_id?;
                    let usage = self.request_token_usage.get(prev_id)?;
                    return Some(total_input_tokens(*usage));
                }
                previous_user_message_id = Some(&user_msg.id);
            }
        }
        None
    }

    /// Look up the active profile and resolve its preferred model if one is configured.
    fn resolve_profile_model(
        &self,
        profile_id: &AgentProfileId,
        cx: &mut Context<Self>,
    ) -> Option<LanguageModel> {
        let location = self.settings_location(cx);
        Self::resolve_profile_model_with_location(profile_id, location, cx)
    }

    fn resolve_profile_model_with_location(
        profile_id: &AgentProfileId,
        location: Option<SettingsLocation<'static>>,
        cx: &mut Context<Self>,
    ) -> Option<LanguageModel> {
        let selection = AgentSettings::get(location, cx)
            .profiles
            .get(profile_id)?
            .default_model
            .clone()?;
        Self::resolve_model_from_selection(&selection, cx)
    }

    fn user_configured_model_selection(cx: &App) -> Option<SelectedModel> {
        let selection = SettingsStore::global(cx)
            .raw_user_settings()?
            .content
            .agent
            .as_ref()?
            .default_model
            .as_ref()?;
        Some(SelectedModel {
            provider: LanguageModelProviderId::from(util::expand_env_vars(&selection.provider.0)),
            model: LanguageModelId::from(util::expand_env_vars(&selection.model)),
        })
    }

    /// Translate a stored model selection into the configured model from the registry.
    fn resolve_model_from_selection(
        selection: &LanguageModelSelection,
        cx: &mut Context<Self>,
    ) -> Option<LanguageModel> {
        let selected = SelectedModel {
            provider: LanguageModelProviderId::from(selection.provider.0.clone()),
            model: LanguageModelId::from(selection.model.clone()),
        };
        LanguageModelRegistry::global(cx)
            .update(cx, |registry, cx| registry.select_model(&selected, cx))
    }

    pub fn resume(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        self.advance_prompt_id();
        self.messages.push(Arc::new(Message::Resume));
        cx.notify();

        log::debug!("Total messages in thread: {}", self.messages.len());
        self.run_turn(cx)
    }

    /// Sending a message results in the model streaming a response, which could include tool calls.
    /// After calling tools, the model will stops and waits for any outstanding tool calls to be completed and their results sent.
    /// The returned channel will report all the occurrences in which the model stops before erroring or ending its turn.
    pub fn send<T>(
        &mut self,
        id: ClientUserMessageId,
        content: impl IntoIterator<Item = T>,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>>
    where
        T: Into<UserMessageContent>,
    {
        let content = content.into_iter().map(Into::into).collect::<Arc<_>>();
        log::debug!("Thread::send content: {:?}", content);

        self.upsert_user_message(id, content, cx);

        self.send_existing(cx)
    }

    pub(crate) fn upsert_user_message(
        &mut self,
        id: ClientUserMessageId,
        content: Arc<[UserMessageContent]>,
        cx: &mut Context<Self>,
    ) {
        let message = Arc::new(Message::User(UserMessage {
            id: id.clone(),
            content,
        }));
        if let Some(existing) = self
            .messages
            .iter_mut()
            .find(|message| matches!(message.as_ref(), Message::User(user) if user.id == id))
        {
            *existing = message;
            self.retained_history_revision += 1;
        } else {
            self.messages.push(message);
        }
        cx.notify();
    }

    pub(crate) fn last_user_message_id(&self) -> Option<ClientUserMessageId> {
        self.last_user_message().map(|message| message.id.clone())
    }

    pub(crate) fn has_user_message(&self, id: &ClientUserMessageId) -> bool {
        self.messages
            .iter()
            .any(|message| matches!(message.as_ref(), Message::User(user) if &user.id == id))
    }

    pub fn send_existing(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        let model = self
            .model()
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;

        log::info!("Thread::send called with model: {}", model.name().0);
        self.advance_prompt_id();

        log::debug!("Total messages in thread: {}", self.messages.len());
        self.run_turn(cx)
    }

    /// Force a manual context compaction using the summary strategy,
    /// regardless of the current token usage or context window size.
    pub fn compact(
        &mut self,
        id: ClientUserMessageId,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        let model = self
            .compaction_model(cx)
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;

        let active_turn = self.running_turn.is_some();
        log::info!(
            "[cancel-audit] thread={} source=compact_start active_turn={}",
            self.id,
            active_turn
        );

        // Flush any pending message and cancel an in-flight turn before we
        // start, mirroring `run_turn` so a stray completion can't race with the
        // compaction we're about to perform.
        self.flush_pending_message(cx);
        self.cancel(cx).detach();
        self.was_canceled = false;

        let accepted_marker_index = self.messages.iter().position(
            |message| matches!(message.as_ref(), Message::User(user) if user.id == id && user.content.is_empty()),
        );
        let request_end_index = accepted_marker_index.unwrap_or(self.messages.len());
        let target = if accepted_marker_index.is_some_and(|index| {
            matches!(
                self.messages.get(index + 1).map(|message| message.as_ref()),
                Some(Message::Compaction(_))
            )
        }) {
            None
        } else if accepted_marker_index.is_some() {
            self.forced_compaction_target_ix_before(request_end_index)
        } else {
            self.forced_compaction_target_ix()
        };
        let compaction = target.map(|request_end_ix| {
            self.advance_prompt_id();
            let request = self.build_compaction_request(request_end_ix, &model, cx);
            self.current_request_token_usage = TokenUsage::default();
            (model.clone(), request)
        });

        if compaction.is_some() {
            self.pending_compaction_telemetry =
                self.build_compaction_telemetry("manual", &model, cx);
        }

        self.clear_summary();
        cx.notify();

        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let event_stream = ThreadEventStream::new(events_tx);
        let (cancellation_tx, mut cancellation_rx) = watch::channel(false);
        let cancellation_tx = Arc::new(parking_lot::Mutex::new(cancellation_tx));
        let (retry_now_tx, _) = watch::channel(());
        let retry_now_tx = Arc::new(parking_lot::Mutex::new(retry_now_tx));
        let turn_id = next_turn_id();
        let turn_cleanup_tx = Self::spawn_turn_cleanup_supervisor(cx, turn_id);
        let task = cx.spawn({
            let prompt_id = self.prompt_id.clone();
            let event_stream = event_stream.clone();
            async move |this, cx| {
                // Dropped when this future completes or is dropped mid-flight.
                let _turn_cleanup = turn_cleanup_tx;
                let result = if let Some((model, request)) = compaction {
                    Self::stream_compaction(
                        &this,
                        &event_stream,
                        cancellation_rx.clone(),
                        model,
                        request,
                        CompactionInsertion::Manual { marker_id: id },
                        cx,
                    )
                    .await
                } else {
                    Ok(ControlFlow::Continue(()))
                };

                // If we were cancelled, `cancel()` already took `running_turn`
                // (possibly for a new turn), so leave it alone.
                if *cancellation_rx.borrow() {
                    let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                    if let Some(thread_id) = thread_id {
                        log::info!(
                            "[cancel-audit] thread={} source=compact_task_cancelled",
                            thread_id
                        );
                    }
                    this.update(cx, |this, _| {
                        if this.prompt_id == prompt_id {
                            this.emit_compaction_telemetry_outcome("canceled", None);
                        }
                    })
                    .log_err();
                    return;
                }

                match result {
                    // On success, the telemetry event is deferred until the next
                    // completion reports usage (see `handle_completion_event`),
                    // so we leave `pending_compaction_telemetry` in place here.
                    Ok(_) => event_stream.send_stop(acp_v2::StopReason::EndTurn),
                    Err(error) => {
                        log::error!("Manual compaction failed: {:?}", error);
                        this.update(cx, |this, _| {
                            this.emit_compaction_telemetry_outcome(
                                "failed",
                                Some(error.to_string()),
                            )
                        })
                        .log_err();
                        event_stream.send_error(error);
                    }
                }

                _ = this.update(cx, |this, _| this.finish_turn(turn_id));
            }
        });
        let (watchdog_handle, _activity_rx) = WatchdogHandle::new();
        self.running_turn = Some(RunningTurn::new(
            self.id.clone(),
            turn_id,
            event_stream,
            BTreeMap::default(),
            cancellation_tx,
            retry_now_tx,
            task,
            Task::ready(()),
            watchdog_handle,
        ));

        Ok(events_rx)
    }

    pub(crate) fn prepare_local_turn(&mut self, cx: &mut Context<Self>) {
        // Freeze the old partial before inserting a successor's user message,
        // and fence detached cleanup while its checkpoint or command is prepared.
        self.flush_pending_message(cx);
        self.advance_prompt_id();
    }

    pub fn push_acp_user_block(
        &mut self,
        id: ClientUserMessageId,
        blocks: impl IntoIterator<Item = acp_v2::ContentBlock>,
        path_style: PathStyle,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let content = blocks
            .into_iter()
            .map(|block| UserMessageContent::from_content_block(block, path_style))
            .collect::<Result<Arc<_>>>()?;
        self.upsert_user_message(id, content, cx);
        Ok(())
    }

    pub fn push_acp_agent_block(
        &mut self,
        block: acp_v2::ContentBlock,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let text = match block {
            acp_v2::ContentBlock::Text(text_content) => text_content.text,
            acp_v2::ContentBlock::Image(_) => "[image]".to_string(),
            acp_v2::ContentBlock::Audio(_) => "[audio]".to_string(),
            acp_v2::ContentBlock::ResourceLink(resource_link) => resource_link.uri,
            acp_v2::ContentBlock::Resource(resource) => match resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => resource.uri,
                acp_v2::EmbeddedResourceResource::BlobResourceContents(resource) => resource.uri,
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        };

        self.messages.push(Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(text)],
            ..Default::default()
        })));
        cx.notify();
        Ok(())
    }

    fn synthetic_canceled_tool_result(
        tool_use: &LanguageModelToolUse,
        running_subagents: &[WeakEntity<Thread>],
        failure_reason: Option<&str>,
        cx: Option<&App>,
    ) -> LanguageModelToolResult {
        if tool_use.name.as_ref() == "spawn_agent" {
            let parsed_input = tool_use.input.clone().into_json().ok().and_then(|json| {
                serde_json::from_value::<crate::tools::SpawnAgentToolInput>(json).ok()
            });
            let task_id = parsed_input.as_ref().and_then(|i| i.task_id.clone());
            let session_id = parsed_input
                .as_ref()
                .and_then(|i| i.session_id.clone())
                .or_else(|| {
                    task_id.as_ref().and_then(|tid| {
                        crate::task_worktree::task_session_id_for_id(&crate::AgentTaskId::from(
                            tid.clone(),
                        ))
                        .map(acp::SessionId::new)
                    })
                })
                .or_else(|| {
                    let cx = cx?;
                    running_subagents
                        .iter()
                        .find_map(|sub| sub.upgrade().map(|s| s.read(cx).id.clone()))
                });

            let session_info = session_id.map(|sid| acp_thread::SubagentSessionInfo {
                session_id: sid,
                message_start_index: 0,
                message_end_index: None,
            });

            let error_msg = failure_reason.map_or_else(
                || "spawn_agent canceled: result not delivered".to_string(),
                |reason| format!("Tool call failed: {reason}"),
            );

            let output = serde_json::to_value(crate::tools::SpawnAgentToolOutput::Error {
                session_id: session_info.as_ref().map(|s| s.session_id.clone()),
                error: error_msg.clone(),
                session_info,
                isolation: None,
                isolation_details: None,
            })
            .ok();

            LanguageModelToolResult {
                tool_use_id: tool_use.id.clone(),
                tool_name: tool_use.name.clone(),
                is_error: true,
                content: vec![LanguageModelToolResultContent::Text(error_msg.into())],
                output,
            }
        } else {
            let content_text = failure_reason.map_or_else(
                || TOOL_CANCELED_MESSAGE.to_string(),
                |reason| format!("Tool call failed: {reason}"),
            );
            LanguageModelToolResult {
                tool_use_id: tool_use.id.clone(),
                tool_name: tool_use.name.clone(),
                is_error: true,
                content: vec![LanguageModelToolResultContent::Text(content_text.into())],
                output: None,
            }
        }
    }

    fn spawn_agent_failed_meta(
        tool_name: &str,
        result: &LanguageModelToolResult,
    ) -> Option<acp::Meta> {
        if tool_name != "spawn_agent" {
            return None;
        }
        result.output.as_ref().and_then(|out| {
            let err: crate::tools::SpawnAgentToolOutput =
                serde_json::from_value(out.clone()).ok()?;
            match err {
                crate::tools::SpawnAgentToolOutput::Error {
                    session_info: Some(session_info),
                    ..
                } => Some(acp::Meta::from_iter([(
                    acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
                    serde_json::json!(&session_info),
                )])),
                _ => None,
            }
        })
    }

    fn finalize_in_flight_tool_calls(
        &mut self,
        event_stream: &ThreadEventStream,
        audit_source: &str,
        failure_reason: &str,
        cx: Option<&App>,
    ) {
        let thread_id = self.id.clone();

        if let Some(pending) = self.pending_message.as_mut() {
            let owning_message_ix = self.messages.len();
            for content in &pending.content {
                if let AgentMessageContent::ToolUse(tool_use) = content {
                    if !pending.tool_results.contains_key(&tool_use.id) {
                        crate::task_worktree::sweep_guards_for_tool_use(&thread_id, &tool_use.id);
                        log::info!(
                            "[cancel-audit] thread={} tool_use_id={} tool_name={} source={}",
                            thread_id,
                            tool_use.id,
                            tool_use.name,
                            audit_source
                        );
                        let result = Self::synthetic_canceled_tool_result(
                            tool_use,
                            &self.running_subagents,
                            Some(failure_reason),
                            cx,
                        );
                        let meta = Self::spawn_agent_failed_meta(&tool_use.name, &result);
                        pending.tool_results.insert(tool_use.id.clone(), result);
                        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use.id);
                        event_stream.update_tool_call_fields(&tool_call_id, |update| {
                            let update = update.status(acp::ToolCallStatus::Failed);
                            match meta {
                                Some(meta) => update.meta(meta),
                                None => update,
                            }
                        });
                    }
                }
            }
        }

        for (msg_ix, msg) in self.messages.iter_mut().enumerate() {
            if let Message::Agent(agent_msg) = Arc::make_mut(msg) {
                for content in &agent_msg.content {
                    if let AgentMessageContent::ToolUse(tool_use) = content {
                        if !agent_msg.tool_results.contains_key(&tool_use.id) {
                            crate::task_worktree::sweep_guards_for_tool_use(
                                &thread_id,
                                &tool_use.id,
                            );
                            log::info!(
                                "[cancel-audit] thread={} tool_use_id={} tool_name={} source={}",
                                thread_id,
                                tool_use.id,
                                tool_use.name,
                                audit_source
                            );
                            let result = Self::synthetic_canceled_tool_result(
                                tool_use,
                                &self.running_subagents,
                                Some(failure_reason),
                                cx,
                            );
                            let meta = Self::spawn_agent_failed_meta(&tool_use.name, &result);
                            agent_msg.tool_results.insert(tool_use.id.clone(), result);
                            let tool_call_id = scoped_tool_call_id(msg_ix, &tool_use.id);
                            event_stream.update_tool_call_fields(&tool_call_id, |update| {
                                let update = update.status(acp::ToolCallStatus::Failed);
                                match meta {
                                    Some(meta) => update.meta(meta),
                                    None => update,
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    fn finalize_continuation_failure(
        &mut self,
        event_stream: &ThreadEventStream,
        error: &anyhow::Error,
        cx: &mut Context<Self>,
    ) {
        crate::task_worktree::sweep_guards_for_thread(&self.id);
        let thread_id = self.id.clone();
        log::info!(
            "[cancel-audit] thread={} source=continuation_failure error={}",
            thread_id,
            error
        );

        self.finalize_in_flight_tool_calls(
            event_stream,
            "continuation_failure_tool_finalized",
            &format!("continuation failed: {error}"),
            Some(cx),
        );

        self.flush_pending_message(cx);

        let error_message = format!("Error: {error}");
        self.messages.push(Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(error_message.clone())],
            is_continuation_failure: true,
            ..Default::default()
        })));

        event_stream.send_text(&error_message);
        self.updated_at = Utc::now();
        self.clear_summary();
        cx.notify();
    }

    fn force_finalize_stalled_turn(
        &mut self,
        event_stream: &ThreadEventStream,
        cancellation_tx: &Arc<parking_lot::Mutex<watch::Sender<bool>>>,
        timeout: Duration,
        cx: &mut Context<Self>,
    ) {
        crate::task_worktree::sweep_guards_for_thread(&self.id);
        let thread_id = self.id.clone();
        let timeout_secs = timeout.as_secs();
        log::info!(
            "[cancel-audit] thread={} timeout_secs={} source=watchdog_stalled_turn",
            thread_id,
            timeout_secs
        );

        cancellation_tx.lock().send(true).ok();
        let running_turn = self.running_turn.take();

        self.finalize_in_flight_tool_calls(
            event_stream,
            "watchdog_tool_finalized",
            "turn timed out with no progress",
            Some(cx),
        );

        self.flush_pending_message(cx);

        let error_message = format!("Turn timed out after {}s with no progress", timeout_secs);
        self.messages.push(Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(error_message.clone())],
            is_continuation_failure: true,
            ..Default::default()
        })));

        event_stream.send_text(&error_message);
        event_stream.send_stop(acp::StopReason::EndTurn);

        self.updated_at = Utc::now();
        self.clear_summary();
        cx.notify();

        drop(running_turn);
    }

    fn run_turn(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>> {
        if self.running_turn.is_some() {
            log::info!(
                "[cancel-audit] thread={} source=new_message_while_turn_active",
                self.id
            );
        }
        // Flush the old pending message synchronously before cancelling,
        // to avoid a race where the detached cancel task might flush the NEW
        // turn's pending message instead of the old one.
        self.flush_pending_message(cx);
        self.cancel(cx).detach();
        self.was_canceled = false;

        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let event_stream = ThreadEventStream::new(events_tx);
        self.clear_summary();
        let tools = self.enabled_tools(cx);
        let (cancellation_tx, mut cancellation_rx) = watch::channel(false);
        let cancellation_tx = Arc::new(parking_lot::Mutex::new(cancellation_tx));
        let (retry_now_tx, retry_now_rx) = watch::channel(());
        let retry_now_tx = Arc::new(parking_lot::Mutex::new(retry_now_tx));
        let (watchdog_handle, mut activity_rx) = WatchdogHandle::new();
        event_stream.set_watchdog_handle(watchdog_handle.clone());
        let timeout = self.watchdog_timeout;
        let turn_id = next_turn_id();
        let turn_cleanup_tx = Self::spawn_turn_cleanup_supervisor(cx, turn_id);

        let watchdog_task = cx.spawn({
            let watchdog_handle = watchdog_handle.clone();
            let cancellation_tx = cancellation_tx.clone();
            let mut cancellation_rx = cancellation_rx.clone();
            let event_stream = event_stream.clone();
            async move |this, cx| {
                if timeout.is_zero() {
                    return;
                }

                loop {
                    if *cancellation_rx.borrow() {
                        break;
                    }

                    let timer = cx.background_executor().timer(timeout);
                    futures::select! {
                        _ = timer.fuse() => {
                            if watchdog_handle.is_stalled() {
                                let finalized = this.update(cx, |this, cx| {
                                    if this.running_turn.is_some() {
                                        this.force_finalize_stalled_turn(
                                            &event_stream,
                                            &cancellation_tx,
                                            timeout,
                                            cx,
                                        );
                                        true
                                    } else {
                                        false
                                    }
                                }).unwrap_or(false);
                                if finalized {
                                    break;
                                }
                            }
                        }
                        res = activity_rx.changed().fuse() => {
                            if res.is_err() {
                                break;
                            }
                            continue;
                        }
                        res = cancellation_rx.changed().fuse() => {
                            if res.is_err() || *cancellation_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let task = cx.spawn({
            let prompt_id = self.prompt_id.clone();
            let user_message_id = self.last_user_message_id();
            let event_stream = event_stream.clone();
            async move |this, cx| {
                // Dropped when this future completes or is dropped mid-flight.
                let _turn_cleanup = turn_cleanup_tx;
                log::debug!("Starting agent turn execution");

                let turn_result = Self::run_turn_internal(
                    &this,
                    &event_stream,
                    &prompt_id,
                    user_message_id.as_ref(),
                    cancellation_rx.clone(),
                    retry_now_rx,
                    cx,
                )
                .await;

                // Check if we were cancelled - if so, cancel() already took running_turn
                // and we shouldn't touch it (it might be a NEW turn now)
                let was_cancelled = *cancellation_rx.borrow();
                if was_cancelled {
                    let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                    if let Some(thread_id) = thread_id {
                        log::info!(
                            "[cancel-audit] thread={} source=turn_completed_cancelled",
                            thread_id
                        );
                    }
                    log::debug!("Turn was cancelled, skipping cleanup");
                    return;
                }

                match turn_result {
                    Ok(()) => {
                        log::debug!("Turn execution completed");
                        _ = this.update(cx, |this, cx| {
                            this.flush_pending_message(cx);
                            crate::task_worktree::sweep_guards_for_thread(&this.id);
                        });
                        event_stream.send_stop(acp::StopReason::EndTurn);
                    }
                    Err(error) => {
                        log::error!("Turn execution failed: {:?}", error);
                        let is_refusal = error
                            .downcast_ref::<CompletionError>()
                            .is_some_and(|e| matches!(e, CompletionError::Refusal));
                        if is_refusal {
                            event_stream.send_stop(acp::StopReason::Refusal);
                            _ = this.update(cx, |this, cx| {
                                this.flush_pending_message(cx);
                                crate::task_worktree::sweep_guards_for_thread(&this.id);
                            });
                        } else {
                            _ = this.update(cx, |this, cx| {
                                this.finalize_continuation_failure(&event_stream, &error, cx);
                            });
                            match error.downcast::<CompletionError>() {
                                Ok(CompletionError::MaxTokens) => {
                                    event_stream.send_stop(acp::StopReason::MaxTokens);
                                }
                                Ok(CompletionError::Other(error)) | Err(error) => {
                                    event_stream.send_error(error);
                                }
                                Ok(CompletionError::Refusal) => {
                                    event_stream
                                        .send_error(anyhow::anyhow!(CompletionError::Refusal));
                                }
                            }
                        }
                    }
                }

                _ = this.update(cx, |this, _| this.finish_turn(turn_id));
            }
        });
        self.running_turn = Some(RunningTurn::new(
            self.id.clone(),
            turn_id,
            event_stream,
            tools,
            cancellation_tx,
            retry_now_tx,
            task,
            watchdog_task,
            watchdog_handle,
        ));
        Ok(events_rx)
    }

    async fn run_turn_internal(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        prompt_id: &PromptId,
        user_message_id: Option<&ClientUserMessageId>,
        mut cancellation_rx: watch::Receiver<bool>,
        mut retry_now_rx: watch::Receiver<()>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut attempt = 0;
        let mut intent = CompletionIntent::UserPrompt;
        // Set when a refusal fallback occurs so subsequent iterations use the fallback model.
        let mut refusal_fallback_model: Option<LanguageModel> = None;
        loop {
            if *cancellation_rx.borrow() {
                return Ok(());
            }
            match Self::perform_compaction_if_needed(
                this,
                event_stream,
                cancellation_rx.clone(),
                cx,
            )
            .await
            {
                // On success the telemetry event is deferred until the
                // completion below reports usage, so we can record an
                // accurate post-compaction context size (see
                // `handle_completion_event`).
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => {
                    let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                    if let Some(thread_id) = thread_id {
                        log::info!(
                            "[cancel-audit] thread={} source=turn_aborted_compaction_break",
                            thread_id
                        );
                    }
                    this.update(cx, |this, _| {
                        if &this.prompt_id == prompt_id {
                            this.emit_compaction_telemetry_outcome("canceled", None);
                        }
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    log::error!("Compaction failed: {}", error);
                    let error_message = error.to_string();
                    match error.downcast::<LanguageModelCompletionError>() {
                        Ok(error) => {
                            attempt += 1;
                            match Self::retry_completion_error(
                                this,
                                event_stream,
                                &mut cancellation_rx,
                                &mut retry_now_rx,
                                error,
                                attempt,
                                cx,
                            )
                            .await
                            {
                                Ok(ControlFlow::Break(())) => {
                                    let thread_id =
                                        this.read_with(cx, |this, _| this.id.clone()).ok();
                                    if let Some(thread_id) = thread_id {
                                        log::info!(
                                            "[cancel-audit] thread={} source=turn_aborted_retry_break attempt={}",
                                            thread_id,
                                            attempt
                                        );
                                    }
                                    this.update(cx, |this, _| {
                                        if &this.prompt_id == prompt_id {
                                            this.emit_compaction_telemetry_outcome(
                                                "canceled", None,
                                            );
                                        }
                                    })?;
                                    return Ok(());
                                }
                                Ok(ControlFlow::Continue(())) => {
                                    this.update(cx, |this, _| {
                                        if let Some(telemetry) =
                                            this.pending_compaction_telemetry.as_mut()
                                        {
                                            telemetry.retries += 1;
                                        }
                                    })?;
                                    continue;
                                }
                                Err(retry_error) => {
                                    this.update(cx, |this, _| {
                                        this.emit_compaction_telemetry_outcome(
                                            "failed",
                                            Some(error_message),
                                        )
                                    })?;
                                    return Err(
                                        retry_error.context("Automatic context compaction failed")
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            this.update(cx, |this, _| {
                                this.emit_compaction_telemetry_outcome(
                                    "failed",
                                    Some(error_message),
                                )
                            })?;
                            return Err(error.context("Automatic context compaction failed"));
                        }
                    }
                }
            }

            if *cancellation_rx.borrow() {
                return Ok(());
            }
            // Re-read the model and refresh tools on each iteration so that
            // mid-turn changes (e.g. the user switches model, toggles tools,
            // or changes profile) take effect between tool-call rounds.
            // If a refusal fallback is active, use that model instead.
            let (model, provider, request) = this.update(cx, |this, cx| {
                let model = refusal_fallback_model
                    .clone()
                    .or_else(|| this.model().cloned())
                    .ok_or_else(|| anyhow!(NoModelConfiguredError))?;
                let provider = LanguageModelRegistry::read_global(cx).provider_for_model(&model);
                this.refresh_turn_tools(cx);
                let request = this.build_completion_request(intent, cx)?;
                this.current_request_token_usage = TokenUsage::default();
                anyhow::Ok((model, provider, request))
            })??;

            telemetry::event!(
                "Agent Thread Completion",
                thread_id = this.read_with(cx, |this, _| this.id.to_string())?,
                parent_thread_id = this.read_with(cx, |this, _| this
                    .parent_thread_id()
                    .map(|id| id.to_string()))?,
                prompt_id = this.read_with(cx, |this, _| this.prompt_id.to_string())?,
                model = model.telemetry_id(),
                model_provider = model.provider_id().to_string(),
                attempt
            );

            log::debug!("Calling model.stream_completion, attempt {}", attempt);

            this.update(cx, |this, _| {
                if let Some(turn) = this.running_turn.as_ref() {
                    turn.watchdog_handle.set_streaming(true);
                }
            })?;

            let events = match provider {
                Ok(provider) => provider.stream_completion(&model, request, cx).await,
                Err(error) => Err(error),
            };
            let (mut events, mut error) = match events {
                Ok(events) => (events.fuse(), None),
                Err(err) => (stream::empty().boxed().fuse(), Some(err)),
            };
            let mut tool_results: FuturesUnordered<Task<(usize, LanguageModelToolResult)>> =
                FuturesUnordered::new();
            let mut early_tool_results: Vec<(usize, LanguageModelToolResult)> = Vec::new();
            let mut cancelled = false;
            let mut had_refusal = false;
            loop {
                // Race between getting the first event, tool completion, and cancellation.
                let first_event = futures::select_biased! {
                    _ = cancellation_rx.changed().fuse() => {
                        if *cancellation_rx.borrow() {
                            let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                            if let Some(thread_id) = thread_id {
                                log::info!(
                                    "[cancel-audit] thread={} source=cancellation_rx_turn_internal",
                                    thread_id
                                );
                            }
                            cancelled = true;
                            break;
                        }
                        continue;
                    }
                    event = events.next().fuse() => event,
                    tool_result = futures::StreamExt::select_next_some(&mut tool_results) => {
                        let (owning_message_ix, tool_result) = tool_result;
                        let is_error = tool_result.is_error;
                        let is_still_streaming = this
                            .read_with(cx, |this, _cx| {
                                this.running_turn
                                    .as_ref()
                                    .and_then(|turn| turn.streaming_tool_inputs.get(&tool_result.tool_use_id))
                                    .map_or(false, |inputs| !inputs.has_received_final())
                            })
                            .unwrap_or(false);

                        let tool_use_id = tool_result.tool_use_id.clone();
                        early_tool_results.push((owning_message_ix, tool_result));

                        // Only break if the tool errored and we are still
                        // streaming the input of the tool. If the tool errored
                        // but we are no longer streaming its input (i.e. there
                        // are parallel tool calls) we want to continue
                        // processing those tool inputs.
                        if is_error && is_still_streaming {
                            let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                            if let Some(thread_id) = thread_id {
                                log::info!(
                                    "[cancel-audit] thread={} tool_use_id={} source=tool_error_while_streaming owning_message_ix={}",
                                    thread_id,
                                    tool_use_id,
                                    owning_message_ix
                                );
                            }
                            break;
                        }
                        continue;
                    }
                };
                let Some(first_event) = first_event else {
                    break;
                };

                // Collect all immediately available events to process as a batch
                let mut batch = vec![first_event];
                while let Some(event) = events.next().now_or_never().flatten() {
                    batch.push(event);
                }

                // Process the batch in a single update
                let batch_result = this.update(cx, |this, cx| {
                    let mut batch_tool_results = Vec::new();
                    let mut batch_error = None;

                    for event in batch {
                        log::trace!("Received completion event: {:?}", event);
                        match event {
                            Ok(event) => {
                                match this.handle_completion_event(
                                    event,
                                    event_stream,
                                    cancellation_rx.clone(),
                                    cx,
                                ) {
                                    Ok(Some(task)) => batch_tool_results.push(task),
                                    Ok(None) => {}
                                    Err(err) => {
                                        batch_error = Some(err);
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                batch_error = Some(err.into());
                                break;
                            }
                        }
                    }

                    cx.notify();
                    (batch_tool_results, batch_error)
                })?;

                tool_results.extend(batch_result.0);
                if let Some(err) = batch_result.1 {
                    let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                    if let Some(thread_id) = thread_id {
                        log::info!(
                            "[cancel-audit] thread={} source=turn_completion_batch_error error={}",
                            thread_id,
                            err
                        );
                    }
                    let is_refusal = err
                        .downcast_ref::<CompletionError>()
                        .is_some_and(|e| matches!(e, CompletionError::Refusal));
                    if is_refusal {
                        log::info!("Model refused request; checking for fallback model");
                        had_refusal = true;
                        break;
                    }
                    error = Some(err.downcast()?);
                    break;
                }
            }

            // Drop the stream to release the rate limit permit before tool execution.
            // The stream holds a semaphore guard that limits concurrent requests.
            // Without this, the permit would be held during potentially long-running
            // tool execution, which could cause deadlocks when tools spawn subagents
            // that need their own permits.
            drop(events);
            this.update(cx, |this, _| {
                if let Some(turn) = this.running_turn.as_ref() {
                    turn.watchdog_handle.set_streaming(false);
                }
            })?;

            // Drop streaming tool input senders that never received their final input.
            // This prevents deadlock when the LLM stream ends (e.g. because of an error)
            // before sending a tool use with `is_input_complete: true`.
            this.update(cx, |this, _cx| {
                if &this.prompt_id != prompt_id {
                    return;
                }
                if let Some(running_turn) = this.running_turn.as_mut() {
                    if running_turn.streaming_tool_inputs.is_empty() {
                        return;
                    }
                    for tool_use_id in running_turn.streaming_tool_inputs.keys() {
                        log::info!(
                            "[cancel-audit] thread={} tool_use_id={} source=streaming_tool_input_dropped",
                            this.id,
                            tool_use_id
                        );
                    }
                    log::warn!("Dropping partial tool inputs because the stream ended");
                    running_turn.streaming_tool_inputs.drain();
                }
            })?;

            if had_refusal {
                let maybe_fallback = this.update(cx, |this, cx| -> Option<LanguageModel> {
                    let current_model = refusal_fallback_model
                        .as_ref()
                        .or(this.model())?;
                    let fallback_id = match current_model.refusal_fallback_model_id() {
                        Some(id) => id,
                        None => {
                            log::info!(
                                "Refusal fallback: no fallback configured for model {} (provider {})",
                                current_model.id().0,
                                current_model.provider_id()
                            );
                            return None;
                        }
                    };
                    let provider_id = current_model.provider_id();
                    let found = LanguageModelRegistry::global(cx)
                        .read(cx)
                        .available_models(cx)
                        .find(|m| {
                            m.provider_id() == provider_id && m.id().0.as_ref() == fallback_id
                        });
                    if found.is_none() {
                        log::info!(
                            "Refusal fallback: fallback model {}/{} not found in available models",
                            provider_id,
                            fallback_id
                        );
                    }
                    found
                })?;

                if let Some(fallback) = maybe_fallback {
                    log::info!("Refusal fallback: retrying with {}", fallback.id().0);
                    let fallback_name = fallback.name().0.clone();
                    this.update(cx, |this, cx| {
                        this.pending_message = None;
                        this.set_model(fallback.clone(), cx);
                    })?;
                    event_stream.send_retry(acp_thread::RetryStatus {
                        last_error: "Safety filter triggered".into(),
                        attempt: 1,
                        max_attempts: 1,
                        started_at: Instant::now(),
                        duration: Duration::MAX,
                        meta: Some(acp_thread::meta_with_refusal_fallback(&fallback_name)),
                    });
                    refusal_fallback_model = Some(fallback);
                    continue;
                }
                log::info!("Request refused with no fallback model available");
                return Err(CompletionError::Refusal.into());
            }

            let end_turn = tool_results.is_empty() && early_tool_results.is_empty();

            for (owning_message_ix, tool_result) in early_tool_results {
                Self::process_tool_result(
                    this,
                    event_stream,
                    prompt_id,
                    user_message_id,
                    cx,
                    owning_message_ix,
                    tool_result,
                )?;
            }
            while let Some((owning_message_ix, tool_result)) = tool_results.next().await {
                Self::process_tool_result(
                    this,
                    event_stream,
                    prompt_id,
                    user_message_id,
                    cx,
                    owning_message_ix,
                    tool_result,
                )?;
            }

            this.update(cx, |this, cx| {
                if &this.prompt_id == prompt_id {
                    this.flush_pending_message(cx);
                    if this.title.is_none() {
                        this.generate_title(cx);
                    }
                }
            })?;

            if cancelled || *cancellation_rx.borrow() {
                let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                if let Some(thread_id) = thread_id {
                    log::info!(
                        "[cancel-audit] thread={} source=turn_aborted_by_cancellation",
                        thread_id
                    );
                }
                log::debug!("Turn cancelled by user, exiting");
                return Ok(());
            }

            if let Some(error) = error {
                attempt += 1;
                match Self::retry_completion_error(
                    this,
                    event_stream,
                    &mut cancellation_rx,
                    &mut retry_now_rx,
                    error,
                    attempt,
                    cx,
                )
                .await?
                {
                    ControlFlow::Break(_) => {
                        let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                        if let Some(thread_id) = thread_id {
                            log::info!(
                                "[cancel-audit] thread={} source=turn_aborted_retry_break attempt={}",
                                thread_id,
                                attempt
                            );
                        }
                        return Ok(());
                    }
                    ControlFlow::Continue(_) => {}
                }
                if *cancellation_rx.borrow() {
                    return Ok(());
                }
                this.update(cx, |this, _cx| {
                    if let Some(Message::Agent(message)) = this.last_message() {
                        if message.tool_results.is_empty() {
                            intent = CompletionIntent::UserPrompt;
                            this.messages.push(Arc::new(Message::Resume));
                        }
                    }
                })?;
            } else if end_turn {
                return Ok(());
            } else {
                let end_at_boundary =
                    this.update(cx, |this, _| this.end_turn_at_next_boundary())?;
                if end_at_boundary {
                    log::debug!("Steering message queued, ending turn at message boundary");
                    return Ok(());
                }
                intent = CompletionIntent::ToolResults;
                attempt = 0;
            }
        }
    }

    /// Computes the retry status for a failed completion, notifies listeners,
    /// and waits out the backoff delay (or returns early if the turn is
    /// cancelled while waiting). Returns an error if the completion is not
    /// retryable or retries are exhausted.
    async fn retry_completion_error(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        cancellation_rx: &mut watch::Receiver<bool>,
        retry_now_rx: &mut watch::Receiver<()>,
        error: LanguageModelCompletionError,
        attempt: u8,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        let (retry, _retry_guard) = this.update(cx, |this, cx| -> Result<_> {
            let user_store = this.user_store.read(cx);
            let retry = this.handle_completion_error(error, attempt, user_store.plan(), cx)?;
            let retry_guard = this
                .running_turn
                .as_ref()
                .map(|turn| turn.watchdog_handle.retry_started());
            Ok((retry, retry_guard))
        })??;
        let timer = cx.background_executor().timer(retry.duration);
        event_stream.send_retry(retry);
        let _ = retry_now_rx.borrow();

        let cancellation = async {
            loop {
                if *cancellation_rx.borrow() {
                    return;
                }
                if cancellation_rx.changed().await.is_err() {
                    if *cancellation_rx.borrow() {
                        return;
                    }
                    std::future::pending::<()>().await;
                }
            }
        };

        let retry_now = async {
            if retry_now_rx.changed().await.is_ok() {
                ()
            } else {
                std::future::pending::<()>().await;
            }
        };

        futures::select_biased! {
            _ = cancellation.fuse() => {
                let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                if let Some(thread_id) = thread_id {
                    log::info!(
                        "[cancel-audit] thread={} source=cancellation_rx_retry_delay attempt={}",
                        thread_id,
                        attempt
                    );
                }
                log::debug!("Turn cancelled during retry delay, exiting");
                Ok(ControlFlow::Break(()))
            }
            _ = retry_now.fuse() => {
                Ok(ControlFlow::Continue(()))
            }
            _ = timer.fuse() => {
                Ok(ControlFlow::Continue(()))
            }
        }
    }

    async fn perform_compaction_if_needed(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        let Some((model, request, insertion_ix)) = this.update(cx, |this, cx| {
            let insertion_ix = this.compaction_message_target_ix(cx)?;
            let model = this.compaction_model(cx)?;
            let request = this.build_compaction_request(insertion_ix, &model, cx);
            this.current_request_token_usage = TokenUsage::default();
            // Preserve telemetry across retries so the retry count keeps
            // accumulating rather than resetting on each attempt.
            if this.pending_compaction_telemetry.is_none() {
                this.pending_compaction_telemetry =
                    this.build_compaction_telemetry("auto", &model, cx);
            }
            Some((model, request, insertion_ix))
        })?
        else {
            return Ok(ControlFlow::Continue(()));
        };

        Self::stream_compaction(
            this,
            event_stream,
            cancellation_rx,
            model,
            request,
            CompactionInsertion::Auto { insertion_ix },
            cx,
        )
        .await
    }

    async fn stream_compaction(
        this: &WeakEntity<Self>,
        event_stream: &ThreadEventStream,
        mut cancellation_rx: watch::Receiver<bool>,
        model: LanguageModel,
        request: LanguageModelRequest,
        insertion: CompactionInsertion,
        cx: &mut AsyncApp,
    ) -> Result<ControlFlow<()>> {
        if *cancellation_rx.borrow() {
            let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
            if let Some(thread_id) = thread_id {
                log::info!(
                    "[cancel-audit] thread={} source=compaction_cancelled_at_start",
                    thread_id
                );
            }
            return Ok(ControlFlow::Break(()));
        }

        log::debug!("Running compaction");
        let compaction_id = acp_thread::ContextCompactionId(Uuid::new_v4().to_string().into());
        event_stream.send_context_compaction(
            compaction_id.clone(),
            acp_thread::ContextCompactionStatus::InProgress,
        );
        let result: Result<ControlFlow<()>> = async {
            let provider =
                cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
            let stream = futures::select_biased! {
                _ = cancellation_rx.changed().fuse() => {
                    if *cancellation_rx.borrow() {
                        let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                        if let Some(thread_id) = thread_id {
                            log::info!(
                                "[cancel-audit] thread={} source=compaction_cancelled_before_request",
                                thread_id
                            );
                        }
                        log::debug!("Compaction cancelled before request started");
                        return Ok(ControlFlow::Break(()));
                    }
                    return Ok(ControlFlow::Continue(()));
                }
                result = provider.stream_completion(&model, request, cx).fuse() => result,
            };
            let mut stream = stream?;

            let mut summary = String::new();
            loop {
                let event = futures::select_biased! {
                    _ = cancellation_rx.changed().fuse() => {
                        if *cancellation_rx.borrow() {
                            let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                            if let Some(thread_id) = thread_id {
                                log::info!(
                                    "[cancel-audit] thread={} source=compaction_cancelled_while_summarizing",
                                    thread_id
                                );
                            }
                            log::debug!("Compaction cancelled while summarizing");
                            return Ok(ControlFlow::Break(()));
                        }
                        continue;
                    }
                    event = stream.next().fuse() => event,
                };

                if *cancellation_rx.borrow() {
                    return Ok(ControlFlow::Break(()));
                }
                let Some(event) = event else {
                    break;
                };

                match event? {
                    LanguageModelCompletionEvent::Text(text) => {
                        summary.push_str(&text);
                        event_stream.send_context_compaction_update(compaction_id.clone(), &text);
                    }
                    LanguageModelCompletionEvent::UsageUpdate(usage) => {
                        this.update(cx, |this, _cx| {
                            this.accumulate_token_usage(usage);
                        })?;
                    }
                    LanguageModelCompletionEvent::Stop(_)
                    | LanguageModelCompletionEvent::Started
                    | LanguageModelCompletionEvent::Queued { .. }
                    | LanguageModelCompletionEvent::Thinking { .. }
                    | LanguageModelCompletionEvent::RedactedThinking { .. }
                    | LanguageModelCompletionEvent::ReasoningDetails(_)
                    | LanguageModelCompletionEvent::ToolUse(_)
                    | LanguageModelCompletionEvent::ToolUseJsonParseError { .. }
                    | LanguageModelCompletionEvent::StartMessage { .. }
                    | LanguageModelCompletionEvent::Compaction(_) => {}
                }
            }

            if *cancellation_rx.borrow() {
                let thread_id = this.read_with(cx, |this, _| this.id.clone()).ok();
                if let Some(thread_id) = thread_id {
                    log::info!(
                        "[cancel-audit] thread={} source=compaction_cancelled_after_summarizing",
                        thread_id
                    );
                }
                log::debug!("Compaction cancelled after summarizing");
                return Ok(ControlFlow::Break(()));
            }

            let summary = summary.trim().to_string();
            if summary.is_empty() {
                log::warn!("Compaction produced an empty summary");
                return Err(anyhow::anyhow!("Compaction produced an empty summary"));
            }

            log::debug!("Compaction succeeded:\n{summary}");
            event_stream.update_context_compaction_status(
                compaction_id.clone(),
                acp_thread::ContextCompactionStatus::Completed,
            );

            this.update(cx, |this, cx| {
                let compaction =
                    Arc::new(Message::Compaction(CompactionInfo::Summary(summary.into())));
                match insertion {
                    CompactionInsertion::Auto { insertion_ix } => {
                        if insertion_ix <= this.messages.len() {
                            this.messages.insert(insertion_ix, compaction);
                        } else {
                            this.messages.push(compaction);
                        }
                    }
                    CompactionInsertion::Manual { marker_id } => {
                        this.upsert_user_message(marker_id, Arc::from([]), cx);
                        this.messages.push(compaction);
                    }
                }
                cx.notify();
            })?;

            Ok(ControlFlow::Continue(()))
        }
        .await;

        if result.is_err() {
            event_stream.update_context_compaction_status(
                compaction_id,
                acp_thread::ContextCompactionStatus::Failed,
            );
        }
        result
    }

    fn process_tool_result(
        this: &WeakEntity<Thread>,
        event_stream: &ThreadEventStream,
        prompt_id: &PromptId,
        user_message_id: Option<&ClientUserMessageId>,
        cx: &mut AsyncApp,
        owning_message_ix: usize,
        tool_result: LanguageModelToolResult,
    ) -> Result<(), anyhow::Error> {
        log::debug!("Tool finished {:?}", tool_result);

        event_stream.update_tool_call_fields(
            &scoped_tool_call_id(owning_message_ix, &tool_result.tool_use_id),
            |update| {
                let update = update.status(if tool_result.is_error {
                    acp_v2::ToolCallStatus::Failed
                } else {
                    acp_v2::ToolCallStatus::Completed
                });
                if let Some(output) = tool_result.output.clone() {
                    update.raw_output(output)
                } else {
                    update
                }
            },
        );
        this.update(cx, |this, cx| {
            // A cancelled turn can finish its tools after a successor has started.
            if &this.prompt_id == prompt_id {
                this.pending_message()
                    .tool_results
                    .insert(tool_result.tool_use_id.clone(), tool_result);
                return;
            }
            let Some(user_message_id) = user_message_id else {
                return;
            };
            let owning_user_message = this.messages.iter().take(owning_message_ix).rev().find_map(
                |message| match message.as_ref() {
                    Message::User(user) => Some(&user.id),
                    _ => None,
                },
            );
            if owning_user_message != Some(user_message_id) {
                return;
            }
            let Some(message) = this.messages.get_mut(owning_message_ix) else {
                return;
            };
            let Some(agent_message) = message.as_agent_message() else {
                return;
            };
            if !agent_message.content.iter().any(|content| {
                matches!(content, AgentMessageContent::ToolUse(tool_use)
                    if tool_use.id == tool_result.tool_use_id)
            }) {
                return;
            }
            // Keep late terminal output on its frozen owner, never on a reused
            // message index after rewind or on the successor's pending message.
            let mut agent_message = agent_message.clone();
            agent_message
                .tool_results
                .insert(tool_result.tool_use_id.clone(), tool_result);
            *message = Arc::new(Message::Agent(agent_message));
            this.retained_history_revision += 1;
            this.clear_summary();
            cx.notify();
        })?;
        Ok(())
    }

    fn handle_completion_error(
        &mut self,
        error: LanguageModelCompletionError,
        attempt: u8,
        plan: Option<Plan>,
        cx: &mut Context<Self>,
    ) -> Result<acp_thread::RetryStatus> {
        if let LanguageModelCompletionError::ProviderRejection {
            category: ProviderErrorCategory::PromptTooLarge { tokens },
            ..
        } = &error
        {
            self.mark_token_limit_exceeded(*tokens, cx);
        }

        let Some(model) = self.model() else {
            return Err(anyhow!(error));
        };

        let auto_retry = if model.provider_id() == ZED_CLOUD_PROVIDER_ID {
            plan.is_some()
        } else {
            true
        };

        if !auto_retry {
            return Err(anyhow!(error));
        }

        let rate_limit_policy = LanguageModelRegistry::read_global(cx)
            .provider_for_model(model)
            .ok()
            .map_or_else(
                language_model::RateLimitParkingPolicy::default,
                |provider| provider.rate_limit_parking_policy(cx),
            );
        let Some(strategy) = Self::retry_strategy_for(&error, rate_limit_policy) else {
            return Err(anyhow!(error));
        };

        let Some(delay) = strategy.delay_after(&error, attempt) else {
            return Err(anyhow!(error));
        };
        let delay = crate::jitter_retry_delay(delay);

        log::debug!("Retry attempt {attempt} with delay {delay:?}");

        Ok(acp_thread::RetryStatus {
            last_error: error.to_string().into(),
            attempt: attempt as usize,
            max_attempts: strategy.max_attempts() as usize,
            started_at: Instant::now(),
            duration: delay,
            meta: None,
        })
    }

    /// A helper method that's called on every streamed completion event.
    /// Returns an optional tool result task, which the main agentic loop will
    /// send back to the model when it resolves.
    fn handle_completion_event(
        &mut self,
        event: LanguageModelCompletionEvent,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Result<Option<Task<(usize, LanguageModelToolResult)>>> {
        log::trace!("Handling streamed completion event: {:?}", event);
        if let Some(turn) = self.running_turn.as_ref() {
            turn.watchdog_handle.bump_activity();
        }
        use LanguageModelCompletionEvent::*;

        match event {
            StartMessage { .. } => {
                self.flush_pending_message(cx);
                self.pending_message = Some(AgentMessage::default());
            }
            Text(new_text) => self.handle_text_event(new_text, event_stream),
            Thinking { text, signature } => {
                self.handle_thinking_event(text, signature, event_stream)
            }
            RedactedThinking { data } => self.handle_redacted_thinking_event(data),
            ReasoningDetails(details) => {
                let last_message = self.pending_message();
                // Store the last non-empty reasoning_details (overwrites earlier ones)
                // This ensures we keep the encrypted reasoning with signatures, not the early text reasoning
                if let serde_json::Value::Array(arr) = &details {
                    if !arr.is_empty() {
                        last_message.reasoning_details = Some(Arc::new(details));
                    }
                } else {
                    last_message.reasoning_details = Some(Arc::new(details));
                }
            }
            ToolUse(tool_use) => {
                return Ok(self.handle_tool_use_event(tool_use, event_stream, cancellation_rx, cx));
            }
            ToolUseJsonParseError {
                id,
                tool_name,
                raw_input,
                json_parse_error,
            } => {
                return Ok(self.handle_tool_use_json_parse_error_event(
                    id,
                    tool_name,
                    raw_input,
                    json_parse_error,
                    event_stream,
                    cancellation_rx,
                    cx,
                ));
            }
            UsageUpdate(usage) => {
                telemetry::event!(
                    "Agent Thread Completion Usage Updated",
                    thread_id = self.id.to_string(),
                    parent_thread_id = self.parent_thread_id().map(|id| id.to_string()),
                    prompt_id = self.prompt_id.to_string(),
                    model = self.model().map(|m| m.telemetry_id()),
                    model_provider = self.model().map(|m| m.provider_id().to_string()),
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_creation_input_tokens = usage.cache_creation_input_tokens,
                    cache_read_input_tokens = usage.cache_read_input_tokens,
                );
                // A successful compaction defers its telemetry until the first
                // completion that follows it, so `tokens_after` reflects the
                // real post-compaction context size.
                if let Some(telemetry) = self.pending_compaction_telemetry.take() {
                    telemetry.emit("succeeded", None, Some(total_input_tokens(usage)));
                }
                self.update_token_usage(usage, cx);
            }
            Stop(StopReason::Refusal) => return Err(CompletionError::Refusal.into()),
            Stop(StopReason::MaxTokens) => return Err(CompletionError::MaxTokens.into()),
            Stop(StopReason::ToolUse | StopReason::EndTurn) => {}
            Started | Queued { .. } | Compaction(_) => {}
        }

        Ok(None)
    }

    fn handle_text_event(&mut self, new_text: String, event_stream: &ThreadEventStream) {
        event_stream.send_text(&new_text);

        let last_message = self.pending_message();
        if let Some(AgentMessageContent::Text(text)) = last_message.content.last_mut() {
            text.push_str(&new_text);
        } else {
            last_message
                .content
                .push(AgentMessageContent::Text(new_text));
        }
    }

    fn handle_thinking_event(
        &mut self,
        new_text: String,
        new_signature: Option<String>,
        event_stream: &ThreadEventStream,
    ) {
        event_stream.send_thinking(&new_text);

        let last_message = self.pending_message();
        if let Some(AgentMessageContent::Thinking { text, signature }) =
            last_message.content.last_mut()
        {
            text.push_str(&new_text);
            *signature = new_signature.or(signature.take());
        } else {
            last_message.content.push(AgentMessageContent::Thinking {
                text: new_text,
                signature: new_signature,
            });
        }
    }

    fn handle_redacted_thinking_event(&mut self, data: String) {
        let last_message = self.pending_message();
        last_message
            .content
            .push(AgentMessageContent::RedactedThinking(data));
    }

    pub(crate) fn extract_terminal_task_id(
        tool_name: &str,
        input: &serde_json::Value,
        thread_task_id: Option<&str>,
    ) -> Option<String> {
        let is_terminal = if tool_name.ends_with("task_complete")
            || tool_name.ends_with("task_fail")
            || tool_name.ends_with("task_cancel")
        {
            true
        } else if tool_name.ends_with("task_update") {
            input
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| {
                    s.eq_ignore_ascii_case("completed")
                        || s.eq_ignore_ascii_case("failed")
                        || s.eq_ignore_ascii_case("cancelled")
                })
                .unwrap_or(false)
        } else {
            false
        };

        if is_terminal {
            input
                .get("task_id")
                .or_else(|| input.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| thread_task_id.map(str::to_string))
        } else {
            None
        }
    }

    pub(crate) fn extract_completed_goal_id(
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Option<String> {
        if tool_name.ends_with("goal_update") {
            let is_completed = input
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("completed"))
                .unwrap_or(false);
            if is_completed {
                input
                    .get("goal_id")
                    .or_else(|| input.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            } else {
                None
            }
        } else {
            None
        }
    }

    pub(crate) fn is_mutating_task_or_goal_tool(tool_name: &str) -> bool {
        const MUTATING_TOOLS: &[&str] = &[
            "task_create",
            "task_update",
            "task_complete",
            "task_fail",
            "task_cancel",
            "task_delete",
            "goal_create",
            "goal_update",
            "goal_complete",
            "goal_delete",
        ];

        MUTATING_TOOLS
            .iter()
            .any(|suffix| tool_name.ends_with(suffix))
    }

    pub(crate) fn inject_goal_create_session_id(
        tool_name: &str,
        input: &mut serde_json::Value,
        session_id: &str,
    ) {
        if !tool_name.ends_with("goal_create") {
            return;
        }

        if let serde_json::Value::Object(map) = input {
            let should_inject = match map.get("session_id") {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(s)) => s.trim().is_empty(),
                _ => false,
            };

            if should_inject {
                map.insert(
                    "session_id".to_string(),
                    serde_json::Value::String(session_id.to_string()),
                );
            }
        }
    }

    fn handle_tool_use_event(
        &mut self,
        tool_use: LanguageModelToolUse,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Option<Task<(usize, LanguageModelToolResult)>> {
        cx.notify();

        let owning_message_ix = self.messages.len();
        let tool = self.tool(tool_use.name.as_ref());
        let mut title = SharedString::from(&tool_use.name);
        let mut kind = acp_v2::ToolKind::Other;
        if let Some(tool) = tool.as_ref() {
            if let Ok(input) = tool_use.input.clone().into_json() {
                title = tool.initial_title(input, cx);
            }
            kind = tool.kind();
        }

        self.send_or_update_tool_use(&tool_use, title, kind, owning_message_ix, event_stream);

        let Some(tool) = tool else {
            let content = format!("No tool named {} exists", tool_use.name);
            return Some(Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(content))],
                    tool_use_id: tool_use.id,
                    tool_name: tool_use.name,
                    is_error: true,
                    output: None,
                },
            )));
        };

        // Agent tools are JSON-schema tools. Custom text-tool deltas are rejected
        // before considering partial-vs-complete input for these local tools.
        let mut input = match tool_use.input.clone().into_json() {
            Ok(input) => input,
            Err(error) => {
                return Some(Task::ready((
                    owning_message_ix,
                    LanguageModelToolResult {
                        content: vec![LanguageModelToolResultContent::Text(Arc::from(
                            error.to_string(),
                        ))],
                        tool_use_id: tool_use.id,
                        tool_name: tool_use.name,
                        is_error: true,
                        output: None,
                    },
                )));
            }
        };

        Self::inject_goal_create_session_id(&tool_use.name, &mut input, &self.id.to_string());

        let terminal_task_id =
            Self::extract_terminal_task_id(&tool_use.name, &input, self.task_id.as_deref());
        let completed_goal_id = Self::extract_completed_goal_id(&tool_use.name, &input);

        if !tool_use.is_input_complete {
            if tool.supports_input_streaming() {
                let running_turn = self.running_turn.as_mut()?;
                if let Some(sender) = running_turn.streaming_tool_inputs.get_mut(&tool_use.id) {
                    sender.send_partial(input);
                    return None;
                }

                let (mut sender, tool_input) = ToolInputSender::channel();
                sender.send_partial(input);
                running_turn
                    .streaming_tool_inputs
                    .insert(tool_use.id.clone(), sender);

                let tool = tool.clone();
                log::debug!("Running streaming tool {}", tool_use.name);
                return Some(self.run_tool(
                    tool,
                    tool_input,
                    tool_use.id,
                    tool_use.name,
                    terminal_task_id,
                    completed_goal_id,
                    owning_message_ix,
                    event_stream,
                    cancellation_rx,
                    cx,
                ));
            } else {
                return None;
            }
        }

        if let Some(mut sender) = self
            .running_turn
            .as_mut()?
            .streaming_tool_inputs
            .remove(&tool_use.id)
        {
            sender.send_full(input);
            return None;
        }

        log::debug!("Running tool {}", tool_use.name);
        let tool_input = ToolInput::ready(input);
        Some(self.run_tool(
            tool,
            tool_input,
            tool_use.id,
            tool_use.name,
            terminal_task_id,
            completed_goal_id,
            owning_message_ix,
            event_stream,
            cancellation_rx,
            cx,
        ))
    }

    fn run_tool(
        &self,
        tool: Arc<dyn AnyAgentTool>,
        tool_input: ToolInput<serde_json::Value>,
        tool_use_id: LanguageModelToolUseId,
        tool_name: Arc<str>,
        terminal_task_id: Option<String>,
        completed_goal_id: Option<String>,
        owning_message_ix: usize,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Task<(usize, LanguageModelToolResult)> {
        // A workspace can become restricted after a thread has already started.
        // Tools that aren't allowed in restricted workspaces must never run in
        // that state, even though they were exposed to the model earlier.
        if !tool.allow_in_restricted_mode()
            && TrustedWorktrees::has_restricted_worktrees(
                &self.project.read(cx).worktree_store(),
                cx,
            )
        {
            return Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    tool_use_id,
                    tool_name,
                    is_error: true,
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(
                        "workspace has become restricted",
                    ))],
                    output: None,
                },
            ));
        }

        let fs = self.project.read(cx).fs().clone();
        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use_id);
        let tool_event_stream = ToolCallEventStream::new(
            tool_use_id.clone(),
            tool_call_id,
            event_stream.clone(),
            Some(fs),
            cancellation_rx,
            self.sandbox_grants.clone(),
            Some(cx.weak_entity()),
            Some(self.project.clone()),
            Some(self.profile().clone()),
            self.is_subagent(),
        );
        tool_event_stream.update_fields(|update| update.status(acp_v2::ToolCallStatus::InProgress));
        let supports_images = self.model().is_some_and(|model| model.supports_images());
        let project = self.project.clone();
        let is_task_complete = tool_name.ends_with("task_complete");
        let terminal_task_id_for_merge = terminal_task_id.clone();
        let tool_guard = self
            .running_turn
            .as_ref()
            .map(|turn| turn.watchdog_handle.tool_started());
        cx.spawn(async move |this, cx| {
            let _tool_guard = tool_guard;
            let mut detected_merge_conflicts: Option<Vec<String>> = None;
            let mut detected_commit_error: Option<String> = None;
            let is_agent_mode = project.read_with(cx, |project, cx| {
                agent_settings::AgentSettings::get_for_project(project, cx).task_lifecycle_mode
                    == agent_settings::TaskLifecycleMode::Agent
            });
            if is_task_complete && !is_agent_mode {
                if let Some(task_id_str) = terminal_task_id_for_merge {
                    let task_id = crate::AgentTaskId::from(task_id_str);
                    let project_clone = project.clone();
                    let merge_task = this.update(cx, |_this, cx| {
                        crate::task_worktree::commit_and_merge_task_worktree(
                            project_clone,
                            &task_id,
                            false,
                            cx,
                        )
                    });
                    let mut commit_error_to_record = None;
                    if let Ok(merge_task) = merge_task {
                        match merge_task.await {
                            Ok(details) => {
                                if let Some(err) = details.commit_error {
                                    commit_error_to_record = Some(err);
                                }
                                if let Some(conflicts) = details.merge_conflict {
                                    if !conflicts.is_empty() {
                                        detected_merge_conflicts = Some(conflicts);
                                    }
                                }
                            }
                            Err(e) => {
                                log::warn!(
                                    "Failed to commit and merge task worktree for {task_id}: {e}"
                                );
                                commit_error_to_record = Some(e.to_string());
                            }
                        }
                    }

                    if let Some(err) = commit_error_to_record {
                        crate::task_worktree::record_task_worktree_commit_error(
                            &task_id,
                            err.clone(),
                        );
                        let project_clone = project.clone();
                        let record_task = this.update(cx, |_this, cx| {
                            let context_server_store =
                                project_clone.read(cx).context_server_store();
                            let server_id = context_server::ContextServerId(
                                agent_settings::AgentSettings::get_for_project(
                                    project_clone.read(cx),
                                    cx,
                                )
                                .task_graph_server_id
                                .clone()
                                .into(),
                            );
                            let provider =
                                crate::mcp_agent_task_provider::McpAgentTaskProvider::new(
                                    context_server_store,
                                    server_id,
                                );
                            provider.record_task_error(&task_id, &err, cx)
                        });
                        if let Ok(task) = record_task {
                            if let Err(e) = task.await {
                                log::warn!(
                                    "Failed to publish task commit error to TGS for {task_id}: {e}"
                                );
                            }
                        }
                        detected_commit_error = Some(err);
                    }
                }
            }

            let tool_run_res =
                this.update(cx, |_this, cx| tool.run(tool_input, tool_event_stream, cx));
            let tool_result = match tool_run_res {
                Ok(task) => task,
                Err(e) => {
                    return (
                        owning_message_ix,
                        LanguageModelToolResult {
                            tool_use_id,
                            tool_name,
                            is_error: true,
                            content: vec![LanguageModelToolResultContent::Text(Arc::from(
                                format!("thread dropped: {e}"),
                            ))],
                            output: None,
                        },
                    );
                }
            };

            let (is_error, output) = match tool_result.await {
                Ok(mut output) => {
                    let contains_image = output
                        .llm_output
                        .iter()
                        .any(|part| matches!(part, LanguageModelToolResultContent::Image(_)));
                    if contains_image && !supports_images {
                        // Replace each image part with an inline placeholder so
                        // any accompanying text is still presented to the model.
                        // If there's nothing else in the output, surface an error
                        // to match the pre-multi-part behavior for image-only
                        // tool results.
                        let placeholder = LanguageModelToolResultContent::Text(Arc::from(
                            "[Tool responded with an image, but this model doesn't support images]",
                        ));
                        let has_non_image = output
                            .llm_output
                            .iter()
                            .any(|part| !matches!(part, LanguageModelToolResultContent::Image(_)));
                        if has_non_image {
                            output.llm_output = output
                                .llm_output
                                .into_iter()
                                .map(|part| match part {
                                    LanguageModelToolResultContent::Image(_) => placeholder.clone(),
                                    other => other,
                                })
                                .collect();
                            if let Some(conflicts) = detected_merge_conflicts {
                                output.llm_output.push(LanguageModelToolResultContent::Text(Arc::from(
                                    format!(
                                        "\nMerge conflict detected merging into goal branch: {:?}. Task marked complete, but manual resolution may be required.",
                                        conflicts
                                    ),
                                )));
                            }
                            if let Some(err) = detected_commit_error {
                                output.llm_output.push(LanguageModelToolResultContent::Text(Arc::from(
                                    format!(
                                        "\nCommit error detected for task worktree: {err}. Task marked complete, but worktree was retained for recovery.",
                                    ),
                                )));
                            }
                            (false, output)
                        } else {
                            let output = anyhow::anyhow!(
                                "Attempted to read an image, but this model doesn't support it.",
                            )
                            .into();
                            (true, output)
                        }
                    } else {
                        if let Some(conflicts) = detected_merge_conflicts {
                            output.llm_output.push(LanguageModelToolResultContent::Text(Arc::from(
                                format!(
                                    "\nMerge conflict detected merging into goal branch: {:?}. Task marked complete, but manual resolution may be required.",
                                    conflicts
                                ),
                            )));
                        }
                        if let Some(err) = detected_commit_error {
                            output.llm_output.push(LanguageModelToolResultContent::Text(Arc::from(
                                format!(
                                    "\nCommit error detected for task worktree: {err}. Task marked complete, but worktree was retained for recovery.",
                                ),
                            )));
                        }
                        (false, output)
                    }
                }
                Err(output) => (true, output),
            };

            if !is_error {
                if let Some(task_id) = terminal_task_id {
                    let task_id = crate::AgentTaskId::from(task_id);
                    if !is_agent_mode {
                        crate::task_worktree::mark_task_terminal(&task_id);
                    }
                    let project = project.clone();
                    this.update(cx, |_this, cx| {
                        crate::task_worktree::auto_cleanup_task_worktree(project, &task_id, cx)
                            .detach_and_log_err(cx);
                    })
                    .log_err();
                }

                if let Some(goal_id) = completed_goal_id {
                    if !is_agent_mode {
                        let project = project.clone();
                        let graduation_task = this.update(cx, |_this, cx| {
                            crate::task_worktree::prepare_and_publish_goal_graduation(
                                project, &goal_id, cx,
                            )
                        });
                        if let Ok(task) = graduation_task {
                            if let Err(e) = task.await {
                                log::warn!(
                                    "Failed to prepare and publish goal graduation for {goal_id}: {e}"
                                );
                            }
                        }
                    }
                }

                if Self::is_mutating_task_or_goal_tool(&tool_name) {
                    let project = project.clone();
                    this.update(cx, |_this, cx| {
                        crate::agent_task_store::refresh_task_store_for_project(&project, cx);
                    })
                    .log_err();
                }
            }

            (
                owning_message_ix,
                LanguageModelToolResult {
                    tool_use_id,
                    tool_name,
                    is_error,
                    content: output.llm_output,
                    output: Some(output.raw_output),
                },
            )
        })
    }

    fn handle_tool_use_json_parse_error_event(
        &mut self,
        tool_use_id: LanguageModelToolUseId,
        tool_name: Arc<str>,
        raw_input: Arc<str>,
        json_parse_error: String,
        event_stream: &ThreadEventStream,
        cancellation_rx: watch::Receiver<bool>,
        cx: &mut Context<Self>,
    ) -> Option<Task<(usize, LanguageModelToolResult)>> {
        let owning_message_ix = self.messages.len();
        let tool_use = LanguageModelToolUse {
            id: tool_use_id,
            name: tool_name,
            raw_input: raw_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(serde_json::json!({})),
            is_input_complete: true,
            thought_signature: None,
        };
        self.send_or_update_tool_use(
            &tool_use,
            SharedString::from(&tool_use.name),
            acp_v2::ToolKind::Other,
            owning_message_ix,
            event_stream,
        );

        let tool = self.tool(tool_use.name.as_ref());

        let Some(tool) = tool else {
            let content = format!("No tool named {} exists", tool_use.name);
            return Some(Task::ready((
                owning_message_ix,
                LanguageModelToolResult {
                    content: vec![LanguageModelToolResultContent::Text(Arc::from(content))],
                    tool_use_id: tool_use.id,
                    tool_name: tool_use.name,
                    is_error: true,
                    output: None,
                },
            )));
        };

        let error_message = format!("Error parsing input JSON: {json_parse_error}");

        if tool.supports_input_streaming()
            && let Some(mut sender) = self
                .running_turn
                .as_mut()?
                .streaming_tool_inputs
                .remove(&tool_use.id)
        {
            sender.send_invalid_json(error_message);
            return None;
        }

        log::debug!("Running tool {}. Received invalid JSON", tool_use.name);
        let tool_input = ToolInput::invalid_json(error_message);
        Some(self.run_tool(
            tool,
            tool_input,
            tool_use.id,
            tool_use.name,
            None,
            None,
            owning_message_ix,
            event_stream,
            cancellation_rx,
            cx,
        ))
    }

    fn send_or_update_tool_use(
        &mut self,
        tool_use: &LanguageModelToolUse,
        title: SharedString,
        kind: acp_v2::ToolKind,
        owning_message_ix: usize,
        event_stream: &ThreadEventStream,
    ) {
        let tool_call_id = scoped_tool_call_id(owning_message_ix, &tool_use.id);

        // Ensure the last message ends in the current tool use
        let last_message = self.pending_message();

        let has_tool_use = last_message.content.iter_mut().rev().any(|content| {
            if let AgentMessageContent::ToolUse(last_tool_use) = content {
                if last_tool_use.id == tool_use.id {
                    *last_tool_use = tool_use.clone();
                    return true;
                }
            }
            false
        });

        if !has_tool_use {
            event_stream.send_tool_call(
                &tool_call_id,
                &tool_use.name,
                title,
                kind,
                tool_use.input.to_display_json(),
            );
            last_message
                .content
                .push(AgentMessageContent::ToolUse(tool_use.clone()));
        } else {
            event_stream.update_tool_call_fields(&tool_call_id, |update| {
                update
                    .title(title.as_str())
                    .kind(kind)
                    .raw_input(tool_use.input.to_display_json())
            });
        }
    }

    pub fn title(&self) -> Option<SharedString> {
        self.title.clone()
    }

    pub fn is_generating_summary(&self) -> bool {
        self.pending_summary_generation.is_some()
    }

    pub fn is_generating_title(&self) -> bool {
        self.pending_title_generation.is_some()
    }

    pub fn has_failed_title_generation(&self) -> bool {
        self.title_generation_error.is_some()
    }

    pub fn title_generation_error(&self) -> Option<SharedString> {
        self.title_generation_error.clone()
    }

    pub fn can_generate_title(&self) -> bool {
        self.pending_title_generation.is_none() && self.summarization_model.is_some()
    }

    pub fn summary(&mut self, cx: &mut Context<Self>) -> Shared<Task<Option<SharedString>>> {
        if let Some(summary) = self.summary.as_ref() {
            return Task::ready(Some(summary.clone())).shared();
        }
        if let Some(task) = self.pending_summary_generation.clone() {
            return task;
        }
        let Some(model) = self.summarization_model.clone() else {
            log::error!("No summarization model available");
            return Task::ready(None).shared();
        };
        let mut request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            intent: Some(CompletionIntent::ThreadContextSummarization),
            temperature: AgentSettings::temperature_for_model(&model, cx),
            ..Default::default()
        };

        self.extend_request_history_until(&mut request.messages, self.messages.len());

        request.messages.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![SUMMARIZE_THREAD_DETAILED_PROMPT.into()],
            cache: false,
            reasoning_details: None,
        });

        let task = cx
            .spawn(async move |this, cx| {
                let mut summary = String::new();
                let provider = cx
                    .update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))
                    .log_err()?;
                let mut messages = provider
                    .stream_completion(&model, request, cx)
                    .await
                    .log_err()?;
                while let Some(event) = messages.next().await {
                    let event = event.log_err()?;
                    let text = match event {
                        LanguageModelCompletionEvent::Text(text) => text,
                        _ => continue,
                    };

                    let mut lines = text.lines();
                    summary.extend(lines.next());
                }

                log::debug!("Setting summary: {}", summary);
                let summary = SharedString::from(summary);

                this.update(cx, |this, cx| {
                    this.summary = Some(summary.clone());
                    this.pending_summary_generation = None;
                    cx.notify()
                })
                .ok()?;

                Some(summary)
            })
            .shared();
        self.pending_summary_generation = Some(task.clone());
        task
    }

    pub fn generate_title(&mut self, cx: &mut Context<Self>) {
        if !self.can_generate_title() {
            return;
        }
        let Some(model) = self.summarization_model.clone() else {
            return;
        };
        self.spawn_title_generation(model, None, cx);
    }

    pub fn regenerate_title(&mut self, cx: &mut Context<Self>) -> bool {
        self.regenerate_title_with_callback(cx, |_title, _cx| {})
    }

    pub fn regenerate_title_with_callback(
        &mut self,
        cx: &mut Context<Self>,
        on_generated_title: impl FnOnce(SharedString, &mut Context<Self>) + 'static,
    ) -> bool {
        if self.pending_title_generation.is_some() {
            return false;
        }

        let Some(model) = self.summarization_model.clone() else {
            return false;
        };

        self.spawn_title_generation(model, Some(Box::new(on_generated_title)), cx);

        true
    }

    fn spawn_title_generation(
        &mut self,
        model: LanguageModel,
        on_generated_title: Option<Box<dyn FnOnce(SharedString, &mut Context<Self>)>>,
        cx: &mut Context<Self>,
    ) {
        self.title_generation_error = None;
        log::debug!("Generating title with model: {:?}", model.name());

        let temperature = AgentSettings::temperature_for_model(&model, cx);
        let worktree_root = self.worktree_root_path(cx);
        let request = build_thread_title_request(
            &self.id,
            &self.messages,
            temperature,
            self.agent_settings(cx)
                .thread_title_prompt(worktree_root.as_deref())
                .as_deref(),
        );

        let title_generation = cx.spawn(async move |_this, cx| {
            stream_thread_title(model, request, cx)
                .await
                .context("failed to generate thread title")
                .map(SharedString::from)
        });

        self.pending_title_generation = Some(cx.spawn(async move |this, cx| {
            let title = title_generation.await;
            _ = this.update(cx, |this, cx| {
                this.pending_title_generation = None;
                match title {
                    Ok(title) => {
                        this.set_title(title.clone(), cx);
                        if let Some(on_generated_title) = on_generated_title {
                            on_generated_title(title, cx);
                        }
                    }
                    Err(error) => {
                        let error = format!("{error:#}");
                        log::error!("{error}");
                        this.title_generation_error = Some(error.into());
                        cx.emit(TitleUpdated);
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }

    pub fn set_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        self.pending_title_generation = None;
        self.title_generation_error = None;
        if Some(&title) != self.title.as_ref() {
            self.title = Some(title);
            cx.emit(TitleUpdated);
            cx.notify();
        }
    }

    fn clear_summary(&mut self) {
        self.summary = None;
        self.pending_summary_generation = None;
    }

    fn last_user_message(&self) -> Option<&UserMessage> {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match &**message {
                Message::User(user_message) => Some(user_message),
                Message::Agent(_) | Message::Resume | Message::Compaction(_) => None,
            })
    }

    fn pending_message(&mut self) -> &mut AgentMessage {
        self.pending_message.get_or_insert_default()
    }

    fn flush_pending_message(&mut self, cx: &mut Context<Self>) {
        let Some(mut message) = self.pending_message.take() else {
            return;
        };

        if message.content.is_empty() {
            // Saves are skipped while a message streams, so notify to save
            // anything that changed meanwhile, like token usage.
            cx.notify();
            return;
        }

        for content in &message.content {
            let AgentMessageContent::ToolUse(tool_use) = content else {
                continue;
            };

            if !message.tool_results.contains_key(&tool_use.id) {
                log::info!(
                    "[cancel-audit] thread={} tool_use_id={} tool_name={} source=flush_pending_message_canceled_sentinel",
                    self.id,
                    tool_use.id,
                    tool_use.name
                );
                crate::task_worktree::sweep_guards_for_tool_use(&self.id, &tool_use.id);
                let result = Self::synthetic_canceled_tool_result(
                    tool_use,
                    &self.running_subagents,
                    None,
                    Some(cx),
                );
                message.tool_results.insert(tool_use.id.clone(), result);
            }
        }

        self.messages.push(Arc::new(Message::Agent(message)));
        self.updated_at = Utc::now();
        self.clear_summary();
        cx.notify()
    }

    pub(crate) fn build_completion_request(
        &self,
        completion_intent: CompletionIntent,
        cx: &App,
    ) -> Result<LanguageModelRequest> {
        let completion_intent =
            if self.is_subagent() && completion_intent == CompletionIntent::UserPrompt {
                CompletionIntent::Subagent
            } else {
                completion_intent
            };

        let model = self
            .model()
            .ok_or_else(|| anyhow!(NoModelConfiguredError))?;
        let sandboxing_enabled = crate::sandboxing::sandboxing_enabled(cx);
        let tools = if let Some(turn) = self.running_turn.as_ref() {
            turn.tools
                .iter()
                .map(|(tool_name, tool)| {
                    log::trace!("Including tool: {}", tool_name);
                    let mut description = tool.description().to_string();
                    let mut schema = tool.input_schema();
                    // TEMPORARY (sandboxing feature flag): with the flag off,
                    // the fetch and create_directory descriptions/schemas must
                    // not advertise sandbox-dependent behavior (host grants,
                    // out-of-project creation via the `reason` field), since
                    // the corresponding runtime paths are disabled. Restore
                    // the pre-sandboxing model-facing surface here rather than
                    // forking the tools; delete this when the flag is removed
                    // again.
                    if !sandboxing_enabled {
                        if tool_name.as_ref() == FetchTool::NAME {
                            description =
                                "Fetches a URL and returns the content as Markdown.".to_string();
                        } else if tool_name.as_ref() == CreateDirectoryTool::NAME {
                            description = "Creates a new directory at the specified path within \
                                the project. Returns confirmation that the directory was \
                                created.\n\nThis tool creates a directory and all necessary \
                                parent directories. It should be used whenever you need to \
                                create new directories within the project.\nThe only supported \
                                path outside the project is `~/.agents/skills` or a descendant, \
                                for global agent skills."
                                .to_string();
                            if let Some(properties) = schema
                                .get_mut("properties")
                                .and_then(|value| value.as_object_mut())
                            {
                                properties.remove("reason");
                            }
                        }
                    }
                    LanguageModelRequestTool::function(
                        tool_name.to_string(),
                        description,
                        schema,
                        tool.supports_input_streaming(),
                    )
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        log::debug!("Building completion request");
        log::debug!("Completion intent: {:?}", completion_intent);

        let available_tools: Vec<_> = self
            .running_turn
            .as_ref()
            .map(|turn| turn.tools.keys().cloned().collect())
            .unwrap_or_default();

        log::debug!("Request includes {} tools", available_tools.len());
        let messages = self.build_request_messages(available_tools, cx);
        log::debug!("Request will include {} messages", messages.len());

        let request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            prompt_cache_key: None,
            prompt_id: Some(self.prompt_id.to_string()),
            intent: Some(completion_intent),
            messages,
            tools,
            tool_choice: None,
            stop: Vec::new(),
            temperature: AgentSettings::temperature_for_model(model, cx),
            // Models that can't run with thinking disabled ignore the
            // toggle state, which may be stale from a previously selected
            // model that could.
            thinking_allowed: self.thinking_enabled
                || !model.supports_disabling_thinking_at_effort(self.thinking_effort.as_deref()),
            thinking_effort: self.thinking_effort.clone(),
            speed: self.speed(),
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        log::debug!("Completion request built successfully");
        Ok(request)
    }

    fn enabled_tools(&self, cx: &App) -> BTreeMap<SharedString, Arc<dyn AnyAgentTool>> {
        let Some(model) = self.model() else {
            return BTreeMap::new();
        };
        let settings = self.agent_settings(cx);
        let Some(profile) = settings.profiles.get(&self.profile_id) else {
            return BTreeMap::new();
        };
        // Terminal variants are configured by users under the canonical
        // `terminal` name. Expose the one matching the current sandbox state
        // to the model under that name.
        let use_sandboxed_terminal = sandboxing_enabled_for_project(self.project.read(cx), cx);

        // Tools that aren't allowed in restricted workspaces must never be
        // provided to the model while the workspace is restricted, regardless
        // of what the active profile enables.
        let is_restricted =
            TrustedWorktrees::has_restricted_worktrees(&self.project.read(cx).worktree_store(), cx);

        let mut tools = self
            .tools
            .iter()
            .filter(|(_, tool)| !is_restricted || tool.allow_in_restricted_mode())
            .filter_map(|(tool_name, tool)| {
                let terminal_variant = matches!(
                    tool_name.as_ref(),
                    TerminalTool::NAME | SandboxedTerminalTool::NAME
                );
                let profile_tool_name = if terminal_variant {
                    TerminalTool::NAME
                } else {
                    tool_name.as_ref()
                };

                if tool.supports_provider(&model.provider_id())
                    && profile.is_tool_enabled(profile_tool_name)
                {
                    match (tool_name.as_ref(), use_sandboxed_terminal) {
                        (TerminalTool::NAME, false) | (SandboxedTerminalTool::NAME, true) => {
                            Some((SharedString::from(TerminalTool::NAME), tool.clone()))
                        }
                        (TerminalTool::NAME | SandboxedTerminalTool::NAME, _) => None,
                        _ => Some((
                            provider_compatible_tool_name(tool_name.as_ref()).into(),
                            tool.clone(),
                        )),
                    }
                } else {
                    None
                }
            })
            .filter(|(tool_name, _)| crate::tools::tool_feature_flag_enabled(tool_name, cx))
            .filter(|(tool_name, _)| {
                tool_name.as_ref() != SpawnAgentTool::NAME
                    || settings
                        .nested_sub_agents
                        .spawn_agent_enabled_for_depth(self.depth())
            })
            .collect::<BTreeMap<_, _>>();

        let mut context_server_tools = Vec::new();
        let mut seen_tools = tools.keys().cloned().collect::<HashSet<_>>();
        let mut duplicate_tool_names = HashSet::default();
        for (server_id, server_tools) in self.context_server_registry.read(cx).servers() {
            for (tool_name, tool) in server_tools {
                if profile.is_context_server_tool_enabled(&server_id.0, &tool_name) {
                    let tool_name: SharedString =
                        provider_compatible_tool_name(tool_name.as_ref()).into();
                    if !seen_tools.insert(tool_name.clone()) {
                        duplicate_tool_names.insert(tool_name.clone());
                    }
                    context_server_tools.push((server_id.clone(), tool_name, tool.clone()));
                }
            }
        }

        // When there are duplicate tool names, disambiguate by prefixing them
        // with the server ID (converted to snake_case for API compatibility).
        // In the rare case there isn't enough space for the disambiguated tool
        // name, keep only the last tool with this name.
        for (server_id, tool_name, tool) in context_server_tools {
            if duplicate_tool_names.contains(&tool_name) {
                let available = MAX_TOOL_NAME_LENGTH.saturating_sub(tool_name.len());
                if available >= 2 {
                    let mut disambiguated =
                        provider_compatible_tool_name(&server_id.0.to_snake_case()).to_string();
                    disambiguated.truncate(available - 1);
                    disambiguated.push('_');
                    disambiguated.push_str(&tool_name);
                    tools.insert(disambiguated.into(), tool.clone());
                } else {
                    tools.insert(tool_name, tool.clone());
                }
            } else {
                tools.insert(tool_name, tool.clone());
            }
        }

        tools
    }

    fn refresh_turn_tools(&mut self, cx: &App) {
        let tools = self.enabled_tools(cx);
        if let Some(turn) = self.running_turn.as_mut() {
            turn.tools = tools;
        }
    }

    fn tool(&self, name: &str) -> Option<Arc<dyn AnyAgentTool>> {
        self.running_turn.as_ref()?.tools.get(name).cloned()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.running_turn
            .as_ref()
            .is_some_and(|turn| turn.tools.contains_key(name))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_registered_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub(crate) fn register_running_subagent(&mut self, subagent: WeakEntity<Thread>) {
        self.running_subagents.push(subagent);
    }

    pub(crate) fn unregister_running_subagent(
        &mut self,
        subagent_session_id: &acp_v2::SessionId,
        cx: &App,
    ) {
        self.running_subagents.retain(|s| {
            s.upgrade()
                .map_or(false, |s| s.read(cx).id() != subagent_session_id)
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn running_subagent_ids(&self, cx: &App) -> Vec<acp_v2::SessionId> {
        self.running_subagents
            .iter()
            .filter_map(|s| s.upgrade().map(|s| s.read(cx).id().clone()))
            .collect()
    }

    pub fn is_subagent(&self) -> bool {
        self.subagent_context.is_some()
    }

    pub fn parent_thread_id(&self) -> Option<acp_v2::SessionId> {
        self.subagent_context
            .as_ref()
            .map(|c| c.parent_thread_id.clone())
    }

    pub fn depth(&self) -> u8 {
        self.subagent_context.as_ref().map(|c| c.depth).unwrap_or(0)
    }

    pub fn delegation_budget(&self) -> u8 {
        self.delegation_budget
    }

    pub fn set_delegation_budget(&mut self, budget: u8) {
        self.delegation_budget = budget;
    }

    /// The concurrency pool shared by this thread's whole sub-agent tree.
    pub(crate) fn subagent_slot_pool(&self) -> Arc<SubagentSlotPool> {
        self.subagent_slot_pool.clone()
    }

    /// The set of skill names this thread's profile is restricted to, if any.
    /// `None` means the profile has no `skills` filter and all skills are
    /// visible (applicable only to built-in profiles).
    pub(crate) fn allowed_skill_names(&self, cx: &App) -> Option<HashSet<String>> {
        let profile = self.agent_settings(cx).profiles.get(&self.profile_id)?;
        if let Some(skills) = &profile.skills {
            Some(
                skills
                    .iter()
                    .map(|name| name.to_string())
                    .collect::<HashSet<_>>(),
            )
        } else if !agent_settings::builtin_profiles::is_builtin(&self.profile_id) {
            Some(HashSet::default())
        } else {
            None
        }
    }

    /// A system-prompt note for sub-agents that just hit the nesting depth
    /// limit, telling them to complete the task themselves. Only added when
    /// the `spawn_agent` tool was withheld because of the depth limit: not
    /// when nesting is disabled, not when `max_depth` is left at the default
    /// of 1 (which matches the historical no-nesting behavior, so nothing was
    /// "taken away"), and not when the active profile doesn't enable the tool
    /// anyway.
    pub(crate) fn subagent_delegation_note(&self, cx: &App) -> Option<&'static str> {
        let settings = self.agent_settings(cx);
        let nested = settings.nested_sub_agents;
        if !nested.enabled
            || nested.max_depth <= 1
            || u32::from(self.depth()) < u32::from(nested.max_depth)
        {
            return None;
        }
        let profile = settings.profiles.get(&self.profile_id)?;
        if !profile.is_tool_enabled(SpawnAgentTool::NAME) {
            return None;
        }
        Some(
            "Delegation is unavailable: the maximum sub-agent depth has been \
             reached. Complete the task yourself instead of delegating further.",
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_subagent_context(&mut self, context: SubagentContext) {
        self.subagent_context = Some(context);
    }

    pub fn is_turn_complete(&self) -> bool {
        self.running_turn.is_none()
    }

    pub(crate) fn auto_compaction_enabled(&self, cx: &App) -> bool {
        self.agent_settings(cx).auto_compact.enabled
            && self.input_token_capacity().is_some_and(|max_input_tokens| {
                // Models with a small context window don't leave enough headroom for a
                // compaction pass; the UI warns the user about the token limit instead.
                max_input_tokens >= MIN_COMPACTION_CONTEXT_WINDOW
            })
    }

    pub(crate) fn subagent_partial_output(&self) -> String {
        subagent_partial_output_from_messages(&self.messages, self.pending_message.as_ref())
    }

    pub(crate) fn build_request_messages(
        &self,
        available_tools: Vec<SharedString>,
        cx: &App,
    ) -> Vec<LanguageModelRequestMessage> {
        let mut messages =
            self.build_request_messages_until(available_tools, self.messages.len(), cx);

        if let Some(message) = self.pending_message.as_ref() {
            messages.extend(message.to_request());
        }

        messages
    }

    fn build_request_messages_until(
        &self,
        available_tools: Vec<SharedString>,
        end_ix: usize,
        cx: &App,
    ) -> Vec<LanguageModelRequestMessage> {
        let end_ix = end_ix.min(self.messages.len());
        log::trace!("Building request messages from {} thread messages", end_ix);

        let user_agents_md = UserAgentsMd::global(cx).and_then(|s| s.content().cloned());
        // When the active profile restricts skills, filter the catalog the
        // model sees to just those. The shared `ProjectContext` stays
        // unfiltered (other sessions may have different profiles); a filtered
        // copy is built per request so the prompt cache isn't disturbed for
        // unrestricted threads.
        let shared_project_context = self.project_context.read(cx);
        let filtered_project_context;
        let project_context = match self.allowed_skill_names(cx) {
            Some(filter) => {
                filtered_project_context = shared_project_context.clone().with_skills(
                    shared_project_context
                        .skills()
                        .iter()
                        .filter(|summary| filter.contains(summary.name.as_str()))
                        .cloned()
                        .collect(),
                );
                &filtered_project_context
            }
            None => shared_project_context,
        };
        let settings = self.agent_settings(cx);
        let worktree_root = self.worktree_root_path(cx);
        let worktree_root = worktree_root.as_deref();

        // Catalog of agents this profile may delegate to, rendered into the
        // delegation section of the system prompt.
        let available_agents = settings
            .profiles
            .get(&self.profile_id)
            .and_then(|profile| profile.delegation.as_ref())
            .and_then(|delegation| {
                let agents = delegation
                    .allowed
                    .iter()
                    .filter_map(|id| {
                        let target = settings.profiles.get(id)?;
                        let description = target
                            .description
                            .as_ref()
                            .map(|description| format!(": {description}"))
                            .unwrap_or_default();
                        Some(format!("- {id} — {}{description}", target.name))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if agents.is_empty() {
                    None
                } else {
                    Some(agents)
                }
            });
        let mut system_prompt_data = SystemPromptTemplate {
            project: project_context,
            available_tools,
            model_name: self.model().map(|m| m.name().0.to_string()),
            date: Local::now().format("%Y-%m-%d").to_string(),
            user_agents_md,
            sandboxing: crate::sandboxing::sandboxing_enabled_for_project(
                self.project.read(cx),
                cx,
            ),
            is_linux: cfg!(target_os = "linux"),
            is_windows: cfg!(target_os = "windows"),
            custom_instructions: None,
            subagent_delegation_note: self.subagent_delegation_note(cx),
            available_agents,
        };

        // Custom instructions from the active agent profile and/or model parameters.
        let mut custom_instructions = settings
            .profiles
            .get(&self.profile_id)
            .and_then(|profile| {
                agent_settings::resolve_custom_prompt(
                    Some(&self.profile_id),
                    profile.custom_prompt_path.as_deref(),
                    worktree_root,
                )
            })
            .map(|prompt| {
                match self.templates.render_custom_template(
                    &prompt,
                    &system_prompt_data,
                    worktree_root,
                ) {
                    Ok(rendered) => rendered,
                    Err(err) => {
                        log::warn!(
                            "failed to render custom prompt for profile {:?}: {err}",
                            self.profile_id
                        );
                        prompt.to_string()
                    }
                }
            });
        if let Some(model_instructions) = self
            .model()
            .and_then(|model| AgentSettings::custom_instructions_for_model(model, cx))
        {
            match custom_instructions.as_mut() {
                Some(existing) => {
                    existing.push_str("\n\n");
                    existing.push_str(&model_instructions);
                }
                None => {
                    custom_instructions = Some(model_instructions);
                }
            }
        }
        system_prompt_data.custom_instructions = custom_instructions;
        let model_template_path = self
            .model()
            .and_then(|model| AgentSettings::system_prompt_template_for_model(model, cx));
        let custom_template_path = settings
            .profiles
            .get(&self.profile_id)
            .and_then(|profile| profile.system_prompt_template.as_deref())
            .or(model_template_path.as_deref())
            .or(settings.system_prompt_template.as_deref());
        let render_default = || {
            system_prompt_data
                .render(&self.templates)
                .context("failed to build system prompt")
        };
        let system_prompt = if let Some(path) = custom_template_path {
            match agent_settings::read_prompt_file(path, worktree_root).map(|content| {
                self.templates
                    .render_custom_template(&content, &system_prompt_data, worktree_root)
            }) {
                Some(Ok(rendered)) => rendered,
                Some(Err(err)) => {
                    log::warn!("failed to render custom system prompt template from {path}: {err}");
                    render_default().expect("Invalid template")
                }
                None => {
                    log::warn!("failed to read custom system prompt template file from {path}");
                    render_default().expect("Invalid template")
                }
            }
        } else {
            render_default().expect("Invalid template")
        };
        // Subagents pinned to a repository or working directory state it
        // explicitly, so the model does not have to infer it from the worktree
        // list (which may reflect the parent's context).
        let system_prompt = if self.subagent_context.is_some() {
            let mut prompt = system_prompt;
            if let Some(repo) = self.effective_repo.as_deref() {
                prompt.push_str(&format!("\n\nWorking repository: `{}`", repo.display()));
            }
            if let Some(dir) = self.working_dir.as_deref() {
                prompt.push_str(&format!("\n\nWorking directory: `{}`", dir.display()));
            }
            prompt
        } else {
            system_prompt
        };
        let mut messages = vec![LanguageModelRequestMessage {
            role: Role::System,
            content: vec![system_prompt.into()],
            cache: false,
            reasoning_details: None,
        }];
        self.extend_request_history_until(&mut messages, end_ix);

        if let Some(last_message) = messages.last_mut() {
            last_message.cache = true;
        }

        messages
    }

    fn extend_request_history_until(
        &self,
        request_messages: &mut Vec<LanguageModelRequestMessage>,
        end_ix: usize,
    ) {
        extend_request_history_until(&self.messages, request_messages, end_ix);
    }

    fn build_compaction_telemetry(
        &self,
        trigger: &'static str,
        compaction_model: &LanguageModel,
        cx: &App,
    ) -> Option<CompactionTelemetry> {
        let model = self.model()?;
        let auto_compact = self.agent_settings(cx).auto_compact;
        let max_tokens = model.max_token_count();
        let max_input_tokens = self.input_token_capacity()?;
        let tokens_before = self
            .latest_request_token_usage()
            .map(|usage| total_input_tokens(usage).saturating_add(usage.output_tokens));
        Some(CompactionTelemetry {
            trigger,
            thread_id: self.id.to_string(),
            parent_thread_id: self.parent_thread_id().map(|id| id.to_string()),
            prompt_id: self.prompt_id.to_string(),
            model: model.telemetry_id.to_string(),
            compaction_model: compaction_model.telemetry_id.to_string(),
            thinking_effort: self.thinking_effort.clone(),
            max_tokens,
            tokens_before,
            auto_compact_enabled: auto_compact.enabled,
            auto_compact_threshold: auto_compact.threshold.to_string(),
            auto_compact_threshold_tokens: auto_compact_threshold_token_count(
                auto_compact.threshold,
                max_input_tokens,
            ),
            retries: 0,
        })
    }

    /// Emits a pending compaction telemetry event for a non-success outcome
    /// (`"failed"` or `"canceled"`), with no post-compaction token count. A
    /// no-op if no compaction telemetry is pending.
    fn emit_compaction_telemetry_outcome(&mut self, status: &'static str, error: Option<String>) {
        if let Some(telemetry) = self.pending_compaction_telemetry.take() {
            telemetry.emit(status, error, None);
        }
    }

    fn compaction_message_target_ix(&self, cx: &App) -> Option<usize> {
        if !self.auto_compaction_enabled(cx) {
            return None;
        }

        let auto_compact = AgentSettings::get_global(cx).auto_compact;
        let max_input_tokens = self.input_token_capacity()?;
        let (usage_ix, usage) = {
            let this = &self;
            this.messages
                .iter()
                .enumerate()
                .rev()
                .find_map(|(ix, message)| {
                    let Message::User(user_message) = &**message else {
                        return None;
                    };
                    this.request_token_usage
                        .get(&user_message.id)
                        .copied()
                        .map(|usage| (ix, usage))
                })
        }?;
        if latest_compaction_message_ix_before(&self.messages, self.messages.len())
            .is_some_and(|compaction_ix| compaction_ix > usage_ix)
        {
            return None;
        }

        let active_tokens = total_input_tokens(usage).saturating_add(usage.output_tokens);
        let compaction_threshold =
            auto_compact_threshold_token_count(auto_compact.threshold, max_input_tokens);
        if active_tokens < compaction_threshold {
            return None;
        }

        let insertion_ix = match self.messages.last() {
            Some(message)
                if matches!(
                    &**message,
                    Message::User(UserMessage { id, .. }) if !self.request_token_usage.contains_key(id)
                ) =>
            {
                self.messages.len().saturating_sub(1)
            }
            _ => self.messages.len(),
        };
        Some(insertion_ix)
    }

    /// Insertion point for a manually-triggered compaction.
    /// Returns `None` only when there is nothing to summarize (no messages, or the thread already ends in a compaction).
    fn forced_compaction_target_ix(&self) -> Option<usize> {
        self.forced_compaction_target_ix_before(self.messages.len())
    }

    fn forced_compaction_target_ix_before(&self, mut end_index: usize) -> Option<usize> {
        while end_index > 0
            && matches!(
                self.messages.get(end_index - 1).map(|message| message.as_ref()),
                Some(Message::User(user)) if user.content.is_empty()
            )
        {
            end_index -= 1;
        }
        if matches!(
            end_index
                .checked_sub(1)
                .and_then(|index| self.messages.get(index))
                .map(|message| &**message),
            None | Some(Message::Compaction(_))
        ) {
            return None;
        }
        Some(end_index)
    }

    fn compaction_model(&self, cx: &App) -> Option<LanguageModel> {
        LanguageModelRegistry::read_global(cx)
            .compaction_model()
            .or_else(|| self.model().cloned())
    }

    pub(crate) fn build_compaction_request(
        &self,
        insertion_ix: usize,
        model: &LanguageModel,
        cx: &App,
    ) -> LanguageModelRequest {
        let mut request = LanguageModelRequest {
            thread_id: Some(self.id.to_string()),
            prompt_id: Some(self.prompt_id.to_string()),
            intent: Some(CompletionIntent::ThreadContextSummarization),
            temperature: AgentSettings::temperature_for_model(&model, cx),
            messages: self.build_request_messages_until(Vec::new(), insertion_ix, cx),
            ..Default::default()
        };

        request.messages.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![COMPACTION_PROMPT.into()],
            cache: false,
            reasoning_details: None,
        });

        bound_compaction_request_messages(&mut request.messages, model);

        request
    }

    pub fn to_markdown(&self) -> String {
        let mut markdown = messages_to_markdown(&self.messages);

        if let Some(message) = self.pending_message.as_ref() {
            markdown.push_str("\n## Assistant\n\n");
            markdown.push_str(&message.to_markdown());
        }

        markdown
    }

    fn advance_prompt_id(&mut self) {
        self.prompt_id = PromptId::new();
    }

    fn retry_strategy_for(
        error: &LanguageModelCompletionError,
        rate_limit_policy: language_model::RateLimitParkingPolicy,
    ) -> Option<RetryStrategy> {
        use LanguageModelCompletionError::*;

        match error {
            ProviderRejection {
                category: ProviderErrorCategory::PaymentRequired,
                ..
            } => None,
            // Rate limits park the turn: poll adaptively within the policy's budget.
            ProviderRejection {
                category: ProviderErrorCategory::RateLimit,
                ..
            } => Some(RetryStrategy::ParkedPolling {
                policy: rate_limit_policy,
            }),
            // If the provider returned an explicit retry delay (e.g. Retry-After header),
            // honor the requested delay up to MAX_RETRY_ATTEMPTS.
            ProviderRejection {
                retry_after: Some(delay),
                ..
            } => {
                if !error.is_transient() {
                    return None;
                }
                Some(RetryStrategy::FixedDelay {
                    delay: *delay,
                    max_attempts: MAX_RETRY_ATTEMPTS,
                })
            }
            // Infrastructure, gateway, timeout, overload, and upstream connection failures
            // without explicit provider guidance park adaptively within the policy's budget
            // instead of quickly exhausting fixed retries.
            ProviderRejection {
                category,
                status,
                message,
                ..
            } if matches!(
                category,
                ProviderErrorCategory::Timeout | ProviderErrorCategory::Overloaded
            ) || status
                .is_some_and(|status| matches!(status.as_u16(), 502 | 503 | 504 | 408 | 529))
                || is_upstream_network_failure(message) =>
            {
                Some(RetryStrategy::ParkedPolling {
                    policy: rate_limit_policy,
                })
            }
            // Deterministic server errors (e.g. 500 Internal Server Error without
            // gateway/timeout symptoms) use exponential backoff up to MAX_RETRY_ATTEMPTS.
            ProviderRejection { .. } => {
                if !error.is_transient() {
                    return None;
                }
                Some(RetryStrategy::ExponentialBackoff)
            }
            // Connection and stream failures (network drops, interrupted
            // responses, truncated payloads) point to a transient outage on
            // the provider's side: park the turn and poll adaptively within
            // the same budget used for rate limits, instead of failing the
            // turn after a few quick retries.
            ApiReadResponseError { .. }
            | HttpSend { .. }
            | DeserializeResponse { .. }
            | StreamEndedUnexpectedly { .. } => Some(RetryStrategy::ParkedPolling {
                policy: rate_limit_policy,
            }),
            // Retrying these errors definitely shouldn't help.
            NoApiKey { .. } => None,
            // These errors might be transient, so retry them
            SerializeRequest { .. } | BuildRequestBody { .. } => Some(RetryStrategy::FixedDelay {
                delay: BASE_RETRY_DELAY,
                max_attempts: 1,
            }),
            // Retrying won't help until the user consents to data retention
            // or switches models.
            DataRetentionConsentRequired { .. } => None,
            // Retrying won't help until the thread picks another model.
            ModelUnavailable { .. } => None,
            // Upstream connection/transport errors in `Other` (e.g. "client error (Connect)")
            // park the turn adaptively instead of exhausting fixed retries.
            Other(err) if is_upstream_network_failure(&format!("{err:#}")) => {
                Some(RetryStrategy::ParkedPolling {
                    policy: rate_limit_policy,
                })
            }
            // `Other` includes mid-stream mapping failures that can be caused by
            // a transient malformed or interrupted provider event.
            Other(..) => Some(RetryStrategy::FixedDelay {
                delay: BASE_RETRY_DELAY,
                max_attempts: 2,
            }),
        }
    }
}

fn subagent_partial_output_from_messages(
    messages: &[Arc<Message>],
    pending_message: Option<&AgentMessage>,
) -> String {
    let Some(user_message_ix) = messages
        .iter()
        .rposition(|message| matches!(&**message, Message::User(_)))
    else {
        return String::new();
    };

    let mut text_messages = pending_message
        .into_iter()
        .chain(
            messages
                .iter()
                .skip(user_message_ix + 1)
                .rev()
                .filter_map(|message| message.as_agent_message()),
        )
        .filter(|message| !message.is_continuation_failure)
        .filter_map(|message| {
            let characters = message
                .content
                .iter()
                .rev()
                .filter_map(|content| match content {
                    AgentMessageContent::Text(text) => Some(text),
                    _ => None,
                })
                .flat_map(|text| text.chars().rev())
                .take(4096)
                .collect::<Vec<_>>();
            if characters.is_empty() {
                None
            } else {
                Some(characters.into_iter().rev().collect::<String>())
            }
        })
        .take(3)
        .collect::<Vec<_>>();
    text_messages.reverse();
    text_messages.join("\n\n")
}

fn total_input_tokens(usage: language_model::TokenUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cache_creation_input_tokens)
        .saturating_add(usage.cache_read_input_tokens)
}

/// Reserves output without subtracting it from an independent input ceiling.
fn compaction_input_capacity(
    input_limit: u64,
    combined_limit: Option<u64>,
    output_limit: Option<u64>,
) -> u64 {
    combined_limit.map_or(input_limit, |combined| {
        input_limit.min(combined.saturating_sub(output_limit.unwrap_or(0)))
    })
}

fn auto_compact_threshold_token_count(
    threshold: AutoCompactThreshold,
    max_token_count: u64,
) -> u64 {
    match threshold {
        AutoCompactThreshold::Percentage(percent) => {
            ((max_token_count as f64) * percent).ceil() as u64
        }
        AutoCompactThreshold::TokensUsed(tokens) => tokens,
        AutoCompactThreshold::TokensRemaining(tokens) => {
            max_token_count.saturating_sub(tokens).saturating_add(1)
        }
    }
}

/// Snapshot of the data needed to report an `"Agent Compaction Completed"`
/// telemetry event, captured when a compaction starts.
struct CompactionTelemetry {
    /// `"auto"` for threshold-triggered compaction, `"manual"` for `/compact`.
    trigger: &'static str,
    thread_id: String,
    parent_thread_id: Option<String>,
    prompt_id: String,
    model: String,
    compaction_model: String,
    thinking_effort: Option<String>,
    max_tokens: u64,
    /// Tokens in the context window immediately before compaction.
    tokens_before: Option<u64>,
    auto_compact_enabled: bool,
    auto_compact_threshold: String,
    auto_compact_threshold_tokens: u64,
    /// Number of times the compaction request was retried before the final
    /// outcome.
    retries: u32,
}

impl CompactionTelemetry {
    fn emit(self, status: &'static str, error: Option<String>, tokens_after: Option<u64>) {
        telemetry::event!(
            "Agent Compaction Completed",
            trigger = self.trigger,
            status = status,
            error = error,
            thread_id = self.thread_id,
            parent_thread_id = self.parent_thread_id,
            prompt_id = self.prompt_id,
            model = self.model,
            compaction_model = self.compaction_model,
            thinking_effort = self.thinking_effort,
            max_tokens = self.max_tokens,
            tokens_before = self.tokens_before,
            tokens_after = tokens_after,
            auto_compact_enabled = self.auto_compact_enabled,
            auto_compact_threshold = self.auto_compact_threshold,
            auto_compact_threshold_tokens = self.auto_compact_threshold_tokens,
            retries = self.retries,
        );
    }
}

fn user_message_byte_len(message: &LanguageModelRequestMessage) -> usize {
    message
        .content
        .iter()
        .map(|content| match content {
            MessageContent::Text(text) => text.len(),
            MessageContent::Image(image) => image.len(),
            // These can never occur in a user message
            MessageContent::Thinking { .. }
            | MessageContent::RedactedThinking(_)
            | MessageContent::ToolResult(_)
            | MessageContent::ToolUse(_)
            | MessageContent::Compaction(_) => 0,
        })
        .sum()
}

fn truncate_user_message_to_byte_budget(
    mut message: LanguageModelRequestMessage,
    byte_budget: usize,
) -> Option<LanguageModelRequestMessage> {
    let mut remaining_bytes = byte_budget;
    let mut content = Vec::with_capacity(message.content.len());

    for item in message.content {
        match item {
            MessageContent::Text(text) => {
                let fits = text.len() <= remaining_bytes;
                if let Some(text) = take_text_within_byte_budget(text, &mut remaining_bytes) {
                    content.push(MessageContent::Text(text));
                }
                if !fits {
                    break;
                }
            }
            MessageContent::Image(image) => {
                let byte_len = image.len();
                if let Some(bytes) = remaining_bytes.checked_sub(byte_len) {
                    remaining_bytes = bytes;
                    content.push(MessageContent::Image(image));
                } else {
                    break;
                }
            }
            // These can never occur in a user message
            MessageContent::Thinking { .. }
            | MessageContent::RedactedThinking(_)
            | MessageContent::ToolResult(_)
            | MessageContent::ToolUse(_)
            | MessageContent::Compaction(_) => {}
        }
    }

    if content.is_empty() {
        None
    } else {
        message.content = content;
        Some(message)
    }
}

fn take_text_within_byte_budget(text: String, remaining_bytes: &mut usize) -> Option<String> {
    if text.is_empty() || *remaining_bytes == 0 {
        return None;
    }

    if let Some(bytes) = remaining_bytes.checked_sub(text.len()) {
        *remaining_bytes = bytes;
        return Some(text);
    }

    let end = text.floor_char_boundary((*remaining_bytes).min(text.len()));
    *remaining_bytes = 0;

    let text = text[..end].to_string();

    if text.is_empty() { None } else { Some(text) }
}

/// Describes where a streamed compaction summary should land in the thread
/// once it completes successfully.
enum CompactionInsertion {
    /// Automatic compaction inserts the summary at an index computed up front
    /// (which may be before a trailing not-yet-answered user message).
    Auto { insertion_ix: usize },
    /// Manual `/compact` appends a zero-content user message followed by the summary.
    Manual { marker_id: ClientUserMessageId },
}

#[derive(Clone)]
pub(crate) struct WatchdogHandle {
    pending_tool_count: Arc<AtomicUsize>,
    pending_authorization_count: Arc<AtomicUsize>,
    pending_retry_count: Arc<AtomicUsize>,
    is_streaming: Arc<AtomicBool>,
    activity_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
}

pub(crate) struct ToolActivityGuard {
    pending_tool_count: Arc<AtomicUsize>,
    activity_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
}

impl Drop for ToolActivityGuard {
    fn drop(&mut self) {
        self.pending_tool_count.fetch_sub(1, Ordering::SeqCst);
        self.activity_tx.lock().send(()).ok();
    }
}

pub(crate) struct AuthorizationActivityGuard {
    pending_authorization_count: Arc<AtomicUsize>,
    activity_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
}

impl Drop for AuthorizationActivityGuard {
    fn drop(&mut self) {
        self.pending_authorization_count
            .fetch_sub(1, Ordering::SeqCst);
        self.activity_tx.lock().send(()).ok();
    }
}

pub(crate) struct RetryActivityGuard {
    pending_retry_count: Arc<AtomicUsize>,
    activity_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
}

impl Drop for RetryActivityGuard {
    fn drop(&mut self) {
        self.pending_retry_count.fetch_sub(1, Ordering::SeqCst);
        self.activity_tx.lock().send(()).ok();
    }
}

impl WatchdogHandle {
    fn new() -> (Self, watch::Receiver<()>) {
        let (activity_tx, activity_rx) = watch::channel(());
        let handle = Self {
            pending_tool_count: Arc::new(AtomicUsize::new(0)),
            pending_authorization_count: Arc::new(AtomicUsize::new(0)),
            pending_retry_count: Arc::new(AtomicUsize::new(0)),
            is_streaming: Arc::new(AtomicBool::new(false)),
            activity_tx: Arc::new(parking_lot::Mutex::new(activity_tx)),
        };
        (handle, activity_rx)
    }

    fn bump_activity(&self) {
        self.activity_tx.lock().send(()).ok();
    }

    fn tool_started(&self) -> ToolActivityGuard {
        self.pending_tool_count.fetch_add(1, Ordering::SeqCst);
        self.bump_activity();
        ToolActivityGuard {
            pending_tool_count: self.pending_tool_count.clone(),
            activity_tx: self.activity_tx.clone(),
        }
    }

    fn authorization_started(&self) -> AuthorizationActivityGuard {
        self.pending_authorization_count
            .fetch_add(1, Ordering::SeqCst);
        self.bump_activity();
        AuthorizationActivityGuard {
            pending_authorization_count: self.pending_authorization_count.clone(),
            activity_tx: self.activity_tx.clone(),
        }
    }

    fn retry_started(&self) -> RetryActivityGuard {
        self.pending_retry_count.fetch_add(1, Ordering::SeqCst);
        self.bump_activity();
        RetryActivityGuard {
            pending_retry_count: self.pending_retry_count.clone(),
            activity_tx: self.activity_tx.clone(),
        }
    }

    fn set_streaming(&self, streaming: bool) {
        self.is_streaming.store(streaming, Ordering::SeqCst);
        self.bump_activity();
    }

    fn is_stalled(&self) -> bool {
        let tools = self.pending_tool_count.load(Ordering::SeqCst);
        let auth = self.pending_authorization_count.load(Ordering::SeqCst);
        let retries = self.pending_retry_count.load(Ordering::SeqCst);
        let streaming = self.is_streaming.load(Ordering::SeqCst);
        !streaming && tools == 0 && auth == 0 && retries == 0
    }
}

static RUNNING_TURNS: std::sync::LazyLock<parking_lot::RwLock<HashSet<acp::SessionId>>> =
    std::sync::LazyLock::new(|| parking_lot::RwLock::new(HashSet::default()));

/// Monotonic identifier for turn instances. Late cleanup from a dropped turn
/// future uses it to avoid clearing a newer turn that replaced it.
static NEXT_TURN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_turn_id() -> u64 {
    NEXT_TURN_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn is_thread_turn_running(thread_id: &acp::SessionId) -> bool {
    RUNNING_TURNS.read().contains(thread_id)
}

/// Returns true when any agent session currently has a running turn.
pub fn any_thread_turn_running() -> bool {
    !RUNNING_TURNS.read().is_empty()
}

#[cfg(any(test, feature = "test-support"))]
pub fn register_running_turn_for_tests(thread_id: acp::SessionId) -> impl Drop {
    RUNNING_TURNS.write().insert(thread_id.clone());
    util::defer(move || {
        RUNNING_TURNS.write().remove(&thread_id);
    })
}

struct RunningTurn {
    thread_id: acp::SessionId,
    turn_id: u64,
    /// Holds the task that handles agent interaction until the end of the turn.
    /// Survives across multiple requests as the model performs tool calls and
    /// we run tools, report their results.
    _task: Option<Task<()>>,
    _watchdog_task: Task<()>,
    /// The current event stream for the running turn. Used to report a final
    /// cancellation event if we cancel the turn.
    event_stream: ThreadEventStream,
    /// The tools that are enabled for the current iteration of the turn.
    /// Refreshed at the start of each iteration via `refresh_turn_tools`.
    tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
    /// Sender to signal tool cancellation. When cancel is called, this is
    /// set to true so all tools can detect user-initiated cancellation.
    cancellation_tx: Arc<parking_lot::Mutex<watch::Sender<bool>>>,
    retry_now_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
    /// Senders for tools that support input streaming and have already been
    /// started but are still receiving input from the LLM.
    streaming_tool_inputs: HashMap<LanguageModelToolUseId, ToolInputSender>,
    watchdog_handle: WatchdogHandle,
}

impl RunningTurn {
    fn new(
        thread_id: acp::SessionId,
        turn_id: u64,
        event_stream: ThreadEventStream,
        tools: BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
        cancellation_tx: Arc<parking_lot::Mutex<watch::Sender<bool>>>,
        retry_now_tx: Arc<parking_lot::Mutex<watch::Sender<()>>>,
        task: Task<()>,
        watchdog_task: Task<()>,
        watchdog_handle: WatchdogHandle,
    ) -> Self {
        RUNNING_TURNS.write().insert(thread_id.clone());
        Self {
            thread_id,
            turn_id,
            _task: Some(task),
            _watchdog_task: watchdog_task,
            event_stream,
            tools,
            cancellation_tx,
            retry_now_tx,
            streaming_tool_inputs: HashMap::default(),
            watchdog_handle,
        }
    }

    fn cancel(mut self) -> Task<()> {
        log::debug!("Cancelling in progress turn");
        log::info!(
            "[cancel-audit] thread={} source=cancellation_tx_signaled",
            self.thread_id
        );
        self.cancellation_tx.lock().send(true).ok();
        self.event_stream.send_canceled();
        self._task.take().unwrap_or_else(|| Task::ready(()))
    }
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        RUNNING_TURNS.write().remove(&self.thread_id);
        crate::task_worktree::sweep_guards_for_thread(&self.thread_id);
    }
}

pub(crate) fn messages_to_markdown(messages: &[Arc<Message>]) -> String {
    let mut markdown = String::new();
    for (ix, message) in messages.iter().enumerate() {
        if ix > 0 {
            markdown.push('\n');
        }
        match &**message {
            Message::User(_) => markdown.push_str("## User\n\n"),
            Message::Agent(_) => markdown.push_str("## Assistant\n\n"),
            Message::Resume | Message::Compaction(_) => {}
        }
        markdown.push_str(&message.to_markdown());
    }
    markdown
}

fn extend_request_history_until(
    messages: &[Arc<Message>],
    request_messages: &mut Vec<LanguageModelRequestMessage>,
    end_ix: usize,
) {
    let end_ix = end_ix.min(messages.len());
    let Some(compaction_ix) = latest_compaction_message_ix_before(messages, end_ix) else {
        for message in &messages[..end_ix] {
            request_messages.extend(message.to_request());
        }
        return;
    };

    if matches!(
        &*messages[compaction_ix],
        Message::Compaction(CompactionInfo::Summary(_))
    ) {
        request_messages.extend(retained_user_request_messages_before(
            messages,
            compaction_ix,
        ));
    }

    for message in &messages[compaction_ix..end_ix] {
        request_messages.extend(message.to_request());
    }
}

fn latest_compaction_message_ix_before(messages: &[Arc<Message>], end_ix: usize) -> Option<usize> {
    messages[..end_ix]
        .iter()
        .rposition(|message| matches!(&**message, Message::Compaction(_)))
}

fn retained_user_request_messages_before(
    messages: &[Arc<Message>],
    compaction_ix: usize,
) -> Vec<LanguageModelRequestMessage> {
    let mut remaining_bytes = COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET;
    let mut retained_messages = Vec::new();

    for message in messages[..compaction_ix].iter().rev() {
        let Message::User(user_message) = &**message else {
            continue;
        };
        if user_message.content.is_empty() {
            continue;
        }

        let request_message = user_message.to_request();
        let byte_count = user_message_byte_len(&request_message);
        if let Some(bytes) = remaining_bytes.checked_sub(byte_count) {
            remaining_bytes = bytes;
            retained_messages.push(request_message);
        } else {
            if remaining_bytes > 0
                && let Some(request_message) =
                    truncate_user_message_to_byte_budget(request_message, remaining_bytes)
            {
                retained_messages.push(request_message);
            }
            break;
        }
    }

    retained_messages.reverse();
    retained_messages
}

pub const COMPACTION_TRUNCATION_MARKER: &str = "\n\n[Content truncated for compaction]";

pub(crate) fn request_message_byte_len(message: &LanguageModelRequestMessage) -> usize {
    message
        .content
        .iter()
        .map(|content| match content {
            MessageContent::Text(text) => text.len(),
            MessageContent::Thinking { text, .. } => text.len(),
            MessageContent::RedactedThinking(text) => text.len(),
            MessageContent::Image(image) => image.len(),
            MessageContent::ToolUse(tool_use) => tool_use.name.len() + tool_use.raw_input.len(),
            MessageContent::ToolResult(tool_result) => tool_result
                .content
                .iter()
                .map(|part| match part {
                    LanguageModelToolResultContent::Text(text) => text.len(),
                    LanguageModelToolResultContent::Image(image) => image.len(),
                })
                .sum(),
            MessageContent::Compaction(compacted) => match compacted {
                language_model::CompactedContext::Summary { content, .. } => content.len(),
                language_model::CompactedContext::ProviderState(state) => state.payload().len(),
            },
        })
        .sum()
}

fn truncate_text_with_compaction_marker(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let target = max_bytes.saturating_sub(COMPACTION_TRUNCATION_MARKER.len());
    let cutoff = text.floor_char_boundary(target.min(text.len()));
    *text = format!("{}{}", &text[..cutoff], COMPACTION_TRUNCATION_MARKER);
}

pub(crate) fn bound_compaction_request_messages(
    messages: &mut Vec<LanguageModelRequestMessage>,
    model: &LanguageModel,
) {
    if messages.is_empty() {
        return;
    }

    let max_tokens = model.max_token_count();
    if max_tokens == 0 {
        return;
    }

    let output_headroom = model
        .max_output_tokens()
        .unwrap_or(2048)
        .min(max_tokens / 5);
    let input_token_budget = max_tokens.saturating_sub(output_headroom).max(1);

    // Using the heuristic that 1 token is about 4 bytes:
    let context_byte_budget = (input_token_budget as usize).saturating_mul(4);

    let total_bytes: usize = messages.iter().map(request_message_byte_len).sum();
    if total_bytes <= context_byte_budget {
        return;
    }

    // Phase 1: Truncate oversized individual message contents or tool results exceeding the per-item budget.
    let per_item_budget = (context_byte_budget / 2).max(256);
    for message in messages.iter_mut() {
        for content in &mut message.content {
            match content {
                MessageContent::Text(text) => {
                    if text.len() > per_item_budget {
                        truncate_text_with_compaction_marker(text, per_item_budget);
                    }
                }
                MessageContent::ToolResult(tool_result) => {
                    for part in &mut tool_result.content {
                        if let LanguageModelToolResultContent::Text(text) = part {
                            if text.len() > per_item_budget {
                                let mut truncated = text.to_string();
                                truncate_text_with_compaction_marker(
                                    &mut truncated,
                                    per_item_budget,
                                );
                                *text = Arc::from(truncated);
                            }
                        }
                    }
                    if let Some(serde_json::Value::String(s)) = &tool_result.output {
                        if s.len() > per_item_budget {
                            tool_result.output = None;
                        }
                    }
                }
                MessageContent::Thinking { text, .. } => {
                    if text.len() > per_item_budget {
                        truncate_text_with_compaction_marker(text, per_item_budget);
                    }
                }
                _ => {}
            }
        }
    }

    let total_bytes: usize = messages.iter().map(request_message_byte_len).sum();
    if total_bytes <= context_byte_budget {
        return;
    }

    // Phase 2: Prune middle messages while retaining the earliest prompt/instructions
    // and the most recent turns.
    if messages.len() <= 3 {
        if messages.len() >= 2 {
            let fixed_overhead = request_message_byte_len(&messages[0])
                + messages.last().map(request_message_byte_len).unwrap_or(0);
            let available = context_byte_budget.saturating_sub(fixed_overhead);
            if let Some(first_user) = messages.get_mut(1) {
                for content in &mut first_user.content {
                    if let MessageContent::Text(text) = content {
                        truncate_text_with_compaction_marker(text, available);
                    }
                }
            }
        }
        return;
    }

    let fixed_bytes = request_message_byte_len(&messages[0])
        + request_message_byte_len(&messages[1])
        + request_message_byte_len(messages.last().unwrap());
    let budget_for_recent = context_byte_budget.saturating_sub(fixed_bytes);

    let middle = &messages[2..messages.len() - 1];

    // Find safe turn start boundaries in middle that do not start with a tool result.
    let mut turn_starts = Vec::new();
    for (ix, msg) in middle.iter().enumerate() {
        let has_tool_result = msg
            .content
            .iter()
            .any(|c| matches!(c, MessageContent::ToolResult(_)));
        if !has_tool_result {
            turn_starts.push(ix);
        }
    }

    let mut chosen_start_ix = middle.len();
    for &start_ix in &turn_starts {
        let recent_bytes: usize = middle[start_ix..]
            .iter()
            .map(request_message_byte_len)
            .sum();
        if recent_bytes <= budget_for_recent {
            chosen_start_ix = start_ix;
            break;
        }
    }

    let mut bounded_messages = Vec::with_capacity(3 + (middle.len() - chosen_start_ix));
    bounded_messages.push(messages[0].clone());
    bounded_messages.push(messages[1].clone());
    if chosen_start_ix < middle.len() {
        bounded_messages.extend_from_slice(&middle[chosen_start_ix..]);
    }
    bounded_messages.push(messages.last().cloned().unwrap());
    *messages = bounded_messages;

    // Final safety bound: ensure total size fits context_byte_budget
    let total_bytes: usize = messages.iter().map(request_message_byte_len).sum();
    if total_bytes > context_byte_budget && messages.len() >= 2 {
        let others_len = total_bytes.saturating_sub(request_message_byte_len(&messages[1]));
        let available = context_byte_budget.saturating_sub(others_len);
        if let Some(first_user) = messages.get_mut(1) {
            for content in &mut first_user.content {
                if let MessageContent::Text(text) = content {
                    truncate_text_with_compaction_marker(text, available);
                }
            }
        }
    }
}

pub fn build_thread_title_request(
    thread_id: &acp_v2::SessionId,
    messages: &[Arc<Message>],
    temperature: Option<f32>,
    title_prompt: Option<&str>,
) -> LanguageModelRequest {
    let mut request = LanguageModelRequest {
        thread_id: Some(thread_id.to_string()),
        intent: Some(CompletionIntent::ThreadSummarization),
        temperature,
        ..Default::default()
    };
    extend_request_history_until(messages, &mut request.messages, messages.len());
    let prompt = match title_prompt.filter(|prompt| !prompt.trim().is_empty()) {
        Some(prompt) => prompt.to_string(),
        None => SUMMARIZE_THREAD_PROMPT.to_string(),
    };
    request.messages.push(LanguageModelRequestMessage {
        role: Role::User,
        content: vec![prompt.into()],
        cache: false,
        reasoning_details: None,
    });
    request
}

pub async fn stream_thread_title(
    model: LanguageModel,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> Result<String> {
    let mut title = String::new();
    let provider =
        cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
    let mut events = provider.stream_completion(&model, request, cx).await?;
    while let Some(event) = events.next().await {
        let LanguageModelCompletionEvent::Text(text) = event? else {
            continue;
        };
        if let Some(newline_ix) = text.find(|ch| ch == '\n' || ch == '\r') {
            title.push_str(&text[..newline_ix]);
            break;
        }
        title.push_str(&text);
    }
    Ok(title)
}

pub struct TokenUsageUpdated(pub Option<acp_thread::TokenUsage>);

impl EventEmitter<TokenUsageUpdated> for Thread {}

pub(crate) struct CancellationRequested;

impl EventEmitter<CancellationRequested> for Thread {}

pub struct TitleUpdated;

impl EventEmitter<TitleUpdated> for Thread {}

pub struct ModelChanged;

impl EventEmitter<ModelChanged> for Thread {}

/// A channel-based wrapper that delivers tool input to a running tool.
///
/// For non-streaming tools, created via `ToolInput::ready()` so `.recv()` resolves immediately.
/// For streaming tools, partial JSON snapshots arrive via `.recv_partial()` as the LLM streams
/// them, followed by the final complete input available through `.recv()`.
pub struct ToolInput<T> {
    rx: mpsc::UnboundedReceiver<ToolInputPayload<serde_json::Value>>,
    _phantom: PhantomData<T>,
}

impl<T: DeserializeOwned> ToolInput<T> {
    #[cfg(any(test, feature = "test-support"))]
    pub fn resolved(input: impl Serialize) -> Self {
        let value = serde_json::to_value(input).expect("failed to serialize tool input");
        Self::ready(value)
    }

    pub fn ready(value: serde_json::Value) -> Self {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(ToolInputPayload::Full(value)).ok();
        Self {
            rx,
            _phantom: PhantomData,
        }
    }

    pub fn invalid_json(error_message: String) -> Self {
        let (tx, rx) = mpsc::unbounded();
        tx.unbounded_send(ToolInputPayload::InvalidJson { error_message })
            .ok();
        Self {
            rx,
            _phantom: PhantomData,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test() -> (ToolInputSender, Self) {
        let (sender, input) = ToolInputSender::channel();
        (sender, input.cast())
    }

    /// Wait for the final deserialized input, ignoring all partial updates.
    /// Non-streaming tools can use this to wait until the whole input is available.
    pub async fn recv(mut self) -> Result<T> {
        loop {
            match self.next().await {
                Ok(ToolInputPayload::Full(value)) => return Ok(value),
                Ok(ToolInputPayload::Partial(_)) => {}
                Ok(ToolInputPayload::InvalidJson { error_message }) => {
                    return Err(anyhow!(error_message));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn next(&mut self) -> Result<ToolInputPayload<T>> {
        let value = self
            .rx
            .next()
            .await
            .ok_or_else(|| anyhow!("tool input was not fully received"))?;

        Ok(match value {
            ToolInputPayload::Partial(payload) => ToolInputPayload::Partial(payload),
            ToolInputPayload::Full(payload) => {
                ToolInputPayload::Full(serde_json::from_value(payload)?)
            }
            ToolInputPayload::InvalidJson { error_message } => {
                ToolInputPayload::InvalidJson { error_message }
            }
        })
    }

    fn cast<U: DeserializeOwned>(self) -> ToolInput<U> {
        ToolInput {
            rx: self.rx,
            _phantom: PhantomData,
        }
    }
}

pub enum ToolInputPayload<T> {
    Partial(serde_json::Value),
    Full(T),
    InvalidJson { error_message: String },
}

pub struct ToolInputSender {
    has_received_final: bool,
    tx: mpsc::UnboundedSender<ToolInputPayload<serde_json::Value>>,
}

impl ToolInputSender {
    pub(crate) fn channel() -> (Self, ToolInput<serde_json::Value>) {
        let (tx, rx) = mpsc::unbounded();
        let sender = Self {
            tx,
            has_received_final: false,
        };
        let input = ToolInput {
            rx,
            _phantom: PhantomData,
        };
        (sender, input)
    }

    pub(crate) fn has_received_final(&self) -> bool {
        self.has_received_final
    }

    pub fn send_partial(&mut self, payload: serde_json::Value) {
        self.tx
            .unbounded_send(ToolInputPayload::Partial(payload))
            .ok();
    }

    pub fn send_full(&mut self, payload: serde_json::Value) {
        self.has_received_final = true;
        self.tx.unbounded_send(ToolInputPayload::Full(payload)).ok();
    }

    pub fn send_invalid_json(&mut self, error_message: String) {
        self.has_received_final = true;
        self.tx
            .unbounded_send(ToolInputPayload::InvalidJson { error_message })
            .ok();
    }
}

pub trait AgentTool
where
    Self: 'static + Sized,
{
    type Input: for<'de> Deserialize<'de> + Serialize + JsonSchema;
    type Output: for<'de> Deserialize<'de> + Serialize + Into<LanguageModelToolResultContent>;

    const NAME: &'static str;

    fn description() -> SharedString {
        let schema = schemars::schema_for!(Self::Input);
        SharedString::new(
            schema
                .get("description")
                .and_then(|description| description.as_str())
                .unwrap_or_default(),
        )
    }

    fn kind() -> acp_v2::ToolKind;

    /// The initial tool title to display. Can be updated during the tool run.
    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        cx: &mut App,
    ) -> SharedString;

    /// Returns the JSON schema that describes the tool's input.
    fn input_schema() -> Schema {
        language_model::tool_schema::root_schema_for::<Self::Input>()
    }

    /// Returns whether the tool supports streaming of tool use parameters.
    fn supports_input_streaming() -> bool {
        false
    }

    /// Some tools rely on a provider for the underlying billing or other reasons.
    /// Allow the tool to check if they are compatible, or should be filtered out.
    fn supports_provider(_provider: &LanguageModelProviderId) -> bool {
        true
    }

    /// Whether this tool may be provided to an agent in a restricted workspace.
    ///
    /// Tools that return `false` are never exposed to the model while the
    /// workspace is restricted, and will fail if invoked in that state.
    fn allow_in_restricted_mode() -> bool {
        true
    }

    /// Runs the tool with the provided input.
    ///
    /// Returns `Result<Self::Output, Self::Output>` rather than `Result<Self::Output, anyhow::Error>`
    /// because tool errors are sent back to the model as tool results. This means error output must
    /// be structured and readable by the agent — not an arbitrary `anyhow::Error`. Returning the
    /// same `Output` type for both success and failure lets tools provide structured data while
    /// still signaling whether the invocation succeeded or failed.
    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>>;

    /// Emits events for a previous execution of the tool.
    fn replay(
        &self,
        _input: Self::Input,
        _output: Self::Output,
        _event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        Ok(())
    }

    fn erase(self) -> Arc<dyn AnyAgentTool> {
        Arc::new(Erased(Arc::new(self)))
    }
}

pub struct Erased<T>(T);

pub struct AgentToolOutput {
    pub llm_output: Vec<LanguageModelToolResultContent>,
    pub raw_output: serde_json::Value,
}

impl From<anyhow::Error> for AgentToolOutput {
    fn from(error: anyhow::Error) -> Self {
        let llm_output = vec![error.into()];
        let raw_output = serde_json::to_value(&llm_output).unwrap_or_else(|e| {
            log::error!("Failed to serialize tool output: {e}");
            serde_json::Value::Null
        });
        Self {
            raw_output,
            llm_output,
        }
    }
}

pub trait AnyAgentTool {
    fn name(&self) -> SharedString;
    fn description(&self) -> SharedString;
    fn kind(&self) -> acp_v2::ToolKind;
    fn initial_title(&self, input: serde_json::Value, _cx: &mut App) -> SharedString;
    fn input_schema(&self) -> serde_json::Value;
    fn supports_input_streaming(&self) -> bool {
        false
    }
    fn supports_provider(&self, _provider: &LanguageModelProviderId) -> bool {
        true
    }
    fn allow_in_restricted_mode(&self) -> bool {
        true
    }
    /// See [`AgentTool::run`] for why this returns `Result<AgentToolOutput, AgentToolOutput>`.
    fn run(
        self: Arc<Self>,
        input: ToolInput<serde_json::Value>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<AgentToolOutput, AgentToolOutput>>;
    fn replay(
        &self,
        input: serde_json::Value,
        output: serde_json::Value,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()>;
}

impl<T> AnyAgentTool for Erased<Arc<T>>
where
    T: AgentTool,
{
    fn name(&self) -> SharedString {
        T::NAME.into()
    }

    fn description(&self) -> SharedString {
        T::description()
    }

    fn kind(&self) -> acp_v2::ToolKind {
        T::kind()
    }

    fn supports_input_streaming(&self) -> bool {
        T::supports_input_streaming()
    }

    fn initial_title(&self, input: serde_json::Value, _cx: &mut App) -> SharedString {
        let parsed_input = serde_json::from_value(input.clone()).map_err(|_| input);
        self.0.initial_title(parsed_input, _cx)
    }

    fn input_schema(&self) -> serde_json::Value {
        let mut schema = T::input_schema().to_value();
        language_model::tool_schema::normalize_tool_schema(&mut schema);
        schema
    }

    fn supports_provider(&self, provider: &LanguageModelProviderId) -> bool {
        T::supports_provider(provider)
    }

    fn allow_in_restricted_mode(&self) -> bool {
        T::allow_in_restricted_mode()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<serde_json::Value>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
        let tool_input: ToolInput<T::Input> = input.cast();
        let task = self.0.clone().run(tool_input, event_stream, cx);
        cx.spawn(async move |_cx| match task.await {
            Ok(output) => {
                let raw_output = serde_json::to_value(&output).unwrap_or_else(|e| {
                    log::error!("Failed to serialize tool output: {e}");
                    serde_json::Value::Null
                });
                Ok(AgentToolOutput {
                    raw_output,
                    llm_output: vec![output.into()],
                })
            }
            Err(error_output) => {
                let raw_output = serde_json::to_value(&error_output).unwrap_or_else(|e| {
                    log::error!("Failed to serialize tool error output: {e}");
                    serde_json::Value::Null
                });
                Err(AgentToolOutput {
                    llm_output: vec![error_output.into()],
                    raw_output,
                })
            }
        })
    }

    fn replay(
        &self,
        input: serde_json::Value,
        output: serde_json::Value,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()> {
        let input = serde_json::from_value(input)?;
        let output = serde_json::from_value(output)?;
        self.0.replay(input, output, event_stream, cx)
    }
}

/// Builds the ACP-facing tool call id for a tool use in the message at
/// `message_ix`.
///
/// Provider-issued `tool_use` ids aren't guaranteed unique across separate
/// request/response cycles in the same turn -- some providers reset a
/// per-request counter (e.g. `call_1`, `call_2`, ...), so the same raw id
/// can recur. Scoping by message index keeps the id stable for one tool
/// call's lifetime while preventing it from colliding with an unrelated one.
pub(crate) fn scoped_tool_call_id(
    message_ix: usize,
    tool_use_id: &LanguageModelToolUseId,
) -> acp_v2::ToolCallId {
    // `message_ix` is non-zero-padded decimal, so the `:` delimiter is always
    // unambiguous -- this would break if the index were zero-padded.
    acp_v2::ToolCallId::new(format!("{message_ix}:{tool_use_id}"))
}

#[derive(Clone)]
struct ThreadEventStream {
    sender: mpsc::UnboundedSender<Result<ThreadEvent>>,
    active_compaction: Rc<RefCell<Option<acp_thread::ContextCompactionId>>>,
    watchdog_handle: Rc<RefCell<Option<WatchdogHandle>>>,
}

impl ThreadEventStream {
    fn new(sender: mpsc::UnboundedSender<Result<ThreadEvent>>) -> Self {
        Self {
            sender,
            active_compaction: Rc::default(),
            watchdog_handle: Rc::default(),
        }
    }

    fn set_watchdog_handle(&self, handle: WatchdogHandle) {
        self.watchdog_handle.replace(Some(handle));
    }

    fn bump_watchdog(&self) {
        if let Some(handle) = self.watchdog_handle.borrow().as_ref() {
            handle.bump_activity();
        }
    }

    fn send_user_message(&self, message: &UserMessage) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::UserMessage(message.clone())))
            .ok();
    }

    fn send_text(&self, text: &str) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::AgentText(text.to_string())))
            .ok();
    }

    fn send_thinking(&self, text: &str) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::AgentThinking(text.to_string())))
            .ok();
    }

    fn send_tool_call(
        &self,
        id: &acp_v2::ToolCallId,
        tool_name: &str,
        title: SharedString,
        kind: acp_v2::ToolKind,
        input: serde_json::Value,
    ) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(
                Self::initial_tool_call(id, tool_name, title.to_string(), kind, input).into(),
            )))
            .ok();
    }

    fn initial_tool_call(
        id: &acp_v2::ToolCallId,
        tool_name: &str,
        title: String,
        kind: acp_v2::ToolKind,
        input: serde_json::Value,
    ) -> acp_v2::ToolCallUpdate {
        acp_v2::ToolCallUpdate::new(id.clone())
            .title(title)
            .name(tool_name)
            .kind(kind)
            .status(acp_v2::ToolCallStatus::Pending)
            .raw_input(input)
    }

    fn update_tool_call_fields(
        &self,
        tool_call_id: &acp_v2::ToolCallId,
        update: impl FnOnce(acp_v2::ToolCallUpdate) -> acp_v2::ToolCallUpdate,
    ) {
        self.bump_watchdog();
        let mut update = update(acp_v2::ToolCallUpdate::new(tool_call_id.clone()));
        update.tool_call_id = tool_call_id.clone();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(update.into())))
            .ok();
    }

    fn send_tool_call_authorization(
        &self,
        auth: ToolCallAuthorization,
    ) -> Result<(), anyhow::Error> {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallAuthorization(auth)))
            .map_err(|e| anyhow!("{e}"))
    }

    fn resolve_tool_call_authorization(
        &self,
        tool_call_id: &acp_v2::ToolCallId,
        outcome: acp_thread::SelectedPermissionOutcome,
    ) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ToolCallAuthorizationResolved {
                tool_call_id: tool_call_id.clone(),
                outcome,
            }))
            .ok();
    }

    fn send_retry(&self, status: acp_thread::RetryStatus) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::Retry(status)))
            .ok();
    }

    fn send_context_compaction(
        &self,
        id: acp_thread::ContextCompactionId,
        status: acp_thread::ContextCompactionStatus,
    ) {
        self.bump_watchdog();
        if status == acp_thread::ContextCompactionStatus::InProgress {
            self.active_compaction.replace(Some(id.clone()));
        }
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompaction(
                acp_thread::ContextCompaction {
                    id,
                    status,
                    error: None,
                    summary: acp_thread::MessageContent::default(),
                    meta: None,
                },
            )))
            .ok();
    }

    fn send_context_compaction_update(
        &self,
        id: acp_thread::ContextCompactionId,
        summary_delta: &str,
    ) {
        self.bump_watchdog();
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompactionUpdate(
                acp_thread::ContextCompactionUpdate {
                    id,
                    summary_delta: summary_delta.to_string(),
                    status: None,
                },
            )))
            .ok();
    }

    fn update_context_compaction_status(
        &self,
        id: acp_thread::ContextCompactionId,
        status: acp_thread::ContextCompactionStatus,
    ) {
        self.bump_watchdog();
        if status != acp_thread::ContextCompactionStatus::InProgress
            && self.active_compaction.borrow().as_ref() == Some(&id)
        {
            self.active_compaction.replace(None);
        }
        self.sender
            .unbounded_send(Ok(ThreadEvent::ContextCompactionUpdate(
                acp_thread::ContextCompactionUpdate {
                    id,
                    summary_delta: String::new(),
                    status: Some(status),
                },
            )))
            .ok();
    }

    fn send_stop(&self, reason: acp_v2::StopReason) {
        self.sender
            .unbounded_send(Ok(ThreadEvent::Stop(reason)))
            .ok();
    }

    fn send_canceled(&self) {
        log::info!("[cancel-audit] source=event_stream_send_canceled");
        // The bridge stops consuming at Stop, and its entry cancellation scan
        // may have run before the queued compaction-start event was applied.
        let compaction_id = self.active_compaction.replace(None);
        if let Some(compaction_id) = compaction_id {
            self.update_context_compaction_status(
                compaction_id,
                acp_thread::ContextCompactionStatus::Canceled,
            );
        }
        self.send_stop(acp_v2::StopReason::Cancelled);
    }

    fn send_error(&self, error: impl Into<anyhow::Error>) {
        self.sender.unbounded_send(Err(error.into())).ok();
    }
}

/// The user's choice when the OS sandbox could not be created for a command
/// (see [`ToolCallEventStream::authorize_sandbox_fallback`]). Only the
/// Bubblewrap sandboxes (Linux directly, Windows via WSL) can fail to create a
/// sandbox, so this is gated to those platforms.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxFallbackDecision {
    /// Try creating the sandbox again (e.g. after the user installed `bwrap`).
    Retry,
    /// Run the command without a sandbox.
    RunUnsandboxed,
    /// Don't run the command at all.
    Deny,
}

#[derive(Clone)]
pub struct ToolCallEventStream {
    tool_use_id: LanguageModelToolUseId,
    /// The ACP-facing id for this tool call (see [`scoped_tool_call_id`]).
    /// Distinct from `tool_use_id`, which is the raw, provider-issued id.
    tool_call_id: acp_v2::ToolCallId,
    stream: ThreadEventStream,
    fs: Option<Arc<dyn Fs>>,
    cancellation_rx: watch::Receiver<bool>,
    /// Shared, thread-scoped sandbox grants (see [`Thread::sandbox_grants`]).
    sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    /// The owning thread, used to trigger a save when a "for this thread"
    /// sandbox grant is recorded so it survives reopening. `None` in tests and
    /// for streams not tied to a live thread.
    thread: Option<WeakEntity<Thread>>,
    project: Option<Entity<Project>>,
    profile_id: Option<agent_settings::AgentProfileId>,
    is_subagent: bool,
    #[cfg(any(test, feature = "test-support"))]
    test_task_worktree: Option<PathBuf>,
}

impl ToolCallEventStream {
    #[cfg(any(test, feature = "test-support"))]
    pub fn test() -> (Self, ToolCallEventStreamReceiver) {
        let (stream, receiver, _cancellation_tx) = Self::test_with_cancellation();
        (stream, receiver)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_thread(thread: &Entity<Thread>) -> (Self, ToolCallEventStreamReceiver) {
        let (mut stream, receiver) = Self::test();
        stream.thread = Some(thread.downgrade());
        (stream, receiver)
    }

    /// Attaches a project to a test stream so project-scoped settings lookups
    /// resolve against the project's worktree root, as they do for a real
    /// tool call.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_project(mut self, project: Entity<Project>) -> Self {
        self.project = Some(project);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_task_worktree(task_worktree: PathBuf) -> (Self, ToolCallEventStreamReceiver) {
        let (mut stream, receiver) = Self::test();
        stream.test_task_worktree = Some(task_worktree);
        (stream, receiver)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_profile(
        profile_id: agent_settings::AgentProfileId,
    ) -> (Self, ToolCallEventStreamReceiver) {
        let (mut stream, receiver) = Self::test();
        stream.profile_id = Some(profile_id);
        (stream, receiver)
    }

    /// Creates a test stream that is both isolated to `task_worktree` and
    /// scoped to `profile_id`, mirroring a subagent tool call.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_profile_and_task_worktree(
        profile_id: agent_settings::AgentProfileId,
        task_worktree: PathBuf,
    ) -> (Self, ToolCallEventStreamReceiver) {
        let (mut stream, receiver) = Self::test();
        stream.profile_id = Some(profile_id);
        stream.test_task_worktree = Some(task_worktree);
        (stream, receiver)
    }

    /// Like [`Self::test`], but the returned stream shares the provided
    /// thread-scoped sandbox grants. This mirrors how a real [`Thread`] builds a
    /// distinct event stream per tool call while sharing one set of grants, so
    /// tests can exercise sequences of tool calls within the same conversation.
    #[cfg(test)]
    pub(crate) fn test_with_grants(
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
    ) -> (Self, ToolCallEventStreamReceiver) {
        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let (_cancellation_tx, cancellation_rx) = watch::channel(false);

        // The raw and scoped ids deliberately differ (mirroring
        // `scoped_tool_call_id`) so that conflating them fails tests instead
        // of silently passing.
        let stream = ToolCallEventStream::new(
            "test_id".into(),
            acp_v2::ToolCallId::new("0:test_id"),
            ThreadEventStream::new(events_tx),
            None,
            cancellation_rx,
            sandbox_grants,
            None,
            None,
            None,
            false,
        );

        (stream, ToolCallEventStreamReceiver(events_rx))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_with_cancellation() -> (Self, ToolCallEventStreamReceiver, watch::Sender<bool>) {
        let (events_tx, events_rx) = mpsc::unbounded::<Result<ThreadEvent>>();
        let (cancellation_tx, cancellation_rx) = watch::channel(false);

        // The raw and scoped ids deliberately differ (mirroring
        // `scoped_tool_call_id`) so that conflating them fails tests instead
        // of silently passing.
        let stream = ToolCallEventStream::new(
            "test_id".into(),
            acp_v2::ToolCallId::new("0:test_id"),
            ThreadEventStream::new(events_tx),
            None,
            cancellation_rx,
            Rc::new(RefCell::new(ThreadSandboxGrants::default())),
            None,
            None,
            None,
            false,
        );

        (
            stream,
            ToolCallEventStreamReceiver(events_rx),
            cancellation_tx,
        )
    }

    /// Signal cancellation for this event stream. Only available in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn signal_cancellation_with_sender(cancellation_tx: &mut watch::Sender<bool>) {
        log::info!("[cancel-audit] source=test_signal_cancellation");
        cancellation_tx.send(true).ok();
    }

    fn new(
        tool_use_id: LanguageModelToolUseId,
        tool_call_id: acp_v2::ToolCallId,
        stream: ThreadEventStream,
        fs: Option<Arc<dyn Fs>>,
        cancellation_rx: watch::Receiver<bool>,
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
        thread: Option<WeakEntity<Thread>>,
        project: Option<Entity<Project>>,
        profile_id: Option<agent_settings::AgentProfileId>,
        is_subagent: bool,
    ) -> Self {
        Self {
            tool_use_id,
            tool_call_id,
            stream,
            fs,
            cancellation_rx,
            sandbox_grants,
            thread,
            project,
            profile_id,
            is_subagent,
            #[cfg(any(test, feature = "test-support"))]
            test_task_worktree: None,
        }
    }

    pub fn thread(&self) -> Option<&WeakEntity<Thread>> {
        self.thread.as_ref()
    }

    pub fn session_id(&self, cx: &App) -> Option<acp::SessionId> {
        self.thread
            .as_ref()
            .and_then(|t| t.upgrade())
            .map(|t| t.read(cx).id().clone())
    }

    /// Whether the owning thread is a subagent, so prompts can say "for this
    /// subagent" instead of "for this thread".
    fn is_subagent(&self, _cx: &App) -> bool {
        self.is_subagent
    }

    /// Profile ID for the owning thread.
    pub fn profile_id(&self, _cx: &App) -> Option<agent_settings::AgentProfileId> {
        self.profile_id.clone()
    }

    pub fn project(&self) -> Option<&Entity<Project>> {
        self.project.as_ref()
    }

    pub fn settings_location(&self, cx: &App) -> Option<SettingsLocation<'static>> {
        self.project
            .as_ref()
            .and_then(|project| Thread::project_settings_location(project, cx))
    }

    /// Profile settings for the owning thread.
    pub fn profile_settings(&self, cx: &App) -> Option<agent_settings::AgentProfileSettings> {
        let profile_id = self.profile_id.as_ref()?;
        let location = self.settings_location(cx);
        agent_settings::AgentSettings::get(location, cx)
            .profiles
            .get(profile_id)
            .cloned()
    }

    pub fn task_worktree(&self, cx: &App) -> Option<PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(task_worktree) = &self.test_task_worktree {
            return Some(task_worktree.clone());
        }

        self.thread
            .as_ref()
            .and_then(|t| t.upgrade())
            .and_then(|t| t.read(cx).task_worktree().map(Path::to_path_buf))
    }

    /// Persist the thread so a freshly recorded "for this thread" sandbox grant
    /// survives a reopen. Saving is driven by the agent's `observe` on the
    /// thread entity, so a no-op `notify` is enough to schedule it.
    fn persist_thread_grants(thread: &Option<WeakEntity<Thread>>, cx: &AsyncApp) {
        let Some(thread) = thread else { return };
        cx.update(|cx| {
            thread.update(cx, |_thread, cx| cx.notify()).ok();
        });
    }

    /// Returns a future that resolves when the user cancels the tool call.
    /// Tools should select on this alongside their main work to detect user cancellation.
    pub fn cancelled_by_user(&self) -> impl std::future::Future<Output = ()> + '_ {
        let mut rx = self.cancellation_rx.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        async move {
            loop {
                if *rx.borrow() {
                    log::info!(
                        "[cancel-audit] tool_call={} tool_use_id={} source=tool_cancelled_by_user",
                        tool_call_id,
                        tool_use_id
                    );
                    return;
                }
                if rx.changed().await.is_err() {
                    log::info!(
                        "[cancel-audit] tool_call={} tool_use_id={} source=tool_cancellation_channel_dropped",
                        tool_call_id,
                        tool_use_id
                    );
                    // Sender dropped, will never be cancelled
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    /// Returns true if the user has cancelled this tool call.
    /// This is useful for checking cancellation state after an operation completes,
    /// to determine if the completion was due to user cancellation.
    pub fn was_cancelled_by_user(&self) -> bool {
        *self.cancellation_rx.clone().borrow()
    }

    pub fn tool_use_id(&self) -> &LanguageModelToolUseId {
        &self.tool_use_id
    }

    /// The ACP-facing id for this tool call (see [`scoped_tool_call_id`]).
    pub fn tool_call_id(&self) -> &acp_v2::ToolCallId {
        &self.tool_call_id
    }

    pub fn update_fields(
        &self,
        update: impl FnOnce(acp_v2::ToolCallUpdate) -> acp_v2::ToolCallUpdate,
    ) {
        self.stream
            .update_tool_call_fields(&self.tool_call_id, update);
    }

    pub fn resolve_authorization(&self, outcome: acp_thread::SelectedPermissionOutcome) {
        self.stream
            .resolve_tool_call_authorization(&self.tool_call_id, outcome);
    }

    pub fn update_diff(&self, diff: Entity<acp_thread::Diff>) {
        self.stream
            .sender
            .unbounded_send(Ok(ThreadEvent::ToolCallUpdate(
                acp_thread::ToolCallUpdateDiff {
                    id: self.tool_call_id.clone(),
                    diff,
                }
                .into(),
            )))
            .ok();
    }

    /// Authorize a third-party tool (e.g., MCP tool from a context server).
    ///
    /// Unlike built-in tools, third-party tools don't support pattern-based permissions.
    /// They only support `default` (allow/deny/confirm) per tool.
    ///
    /// Uses the dropdown authorization flow with two granularities:
    /// - "Always for <display_name> MCP tool" → sets `tools.<tool_id>.default = "allow"` or "deny"
    /// - "Only this time" → allow/deny once
    pub fn authorize_third_party_tool(
        &self,
        title: impl Into<String>,
        tool_id: String,
        display_name: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        let options = acp_thread::PermissionOptions::Dropdown(vec![
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(format!("always_allow_mcp:{tool_id}")),
                    format!("Always for {display_name} MCP tool"),
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new(format!("always_deny_mcp:{tool_id}")),
                    format!("Always for {display_name} MCP tool"),
                    acp_v2::PermissionOptionKind::RejectAlways,
                ),
                sub_patterns: vec![],
            },
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    "Only this time",
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    "Only this time",
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
                sub_patterns: vec![],
            },
        ]);

        // MCP tools are gated only by tool id (no per-input pattern
        // matching), so we pass a single empty input value just to satisfy
        // `decide_permission_for_profile`' signature.
        let profile_id = self.profile_id.clone();
        let project = self.project.clone();
        let check_settings: Box<dyn Fn(&App) -> ToolPermissionDecision> =
            Box::new(move |cx: &App| {
                let location = project
                    .as_ref()
                    .and_then(|project| Thread::project_settings_location(project, cx));
                let settings = agent_settings::AgentSettings::get(location, cx);
                let profile = profile_id.as_ref().and_then(|id| settings.profiles.get(id));
                decide_permission_for_profile(
                    &tool_id,
                    &[String::new()],
                    settings,
                    profile,
                    util::shell::ShellKind::system(),
                )
            });

        self.run_authorization_loop(title, options, None, Some(check_settings), cx)
    }

    /// Gate a tool call on user permission, driven by the agent's
    /// tool-permission settings.
    ///
    /// Evaluates the current settings up-front: returns `Ok(())` immediately
    /// if the tool is already allowed, an error if it is denied, and
    /// otherwise prompts the user for a decision. While a prompt is pending,
    /// a subscription to `SettingsStore` watches for changes (for example,
    /// when the user clicks "Always for …" on a sibling tool call and the
    /// new rule becomes globally visible). When settings change, the current
    /// prompt is dismissed and the decision is re-evaluated. This closes the
    /// gap where an "Always for …" decision on one pending tool call would
    /// not propagate to other pending tool calls in the same turn or in
    /// subagent turns.
    ///
    /// For authorizations that must always prompt regardless of settings
    /// (e.g. symlink-escape confirmations, sensitive settings-file edits),
    /// use [`Self::prompt`] instead.
    pub fn authorize(
        &self,
        title: impl Into<String>,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        let options = context.build_permission_options();

        let tool_name = context.tool_name.clone();
        let input_values = context.input_values.clone();
        let profile_id = self.profile_id.clone();
        let project = self.project.clone();
        let check_settings: Box<dyn Fn(&App) -> ToolPermissionDecision> =
            Box::new(move |cx: &App| {
                let location = project
                    .as_ref()
                    .and_then(|project| Thread::project_settings_location(project, cx));
                let settings = agent_settings::AgentSettings::get(location, cx);
                let profile = profile_id.as_ref().and_then(|id| settings.profiles.get(id));
                decide_permission_for_profile(
                    &tool_name,
                    &input_values,
                    settings,
                    profile,
                    util::shell::ShellKind::system(),
                )
            });

        self.run_authorization_loop(title, options, Some(context), Some(check_settings), cx)
    }

    /// Like [`Self::authorize`], but always prompts the user without
    /// consulting settings. Use this for authorizations that must be
    /// confirmed even when the user has configured `always_allow` rules —
    /// for example, symlink-escape confirmations or edits that target
    /// sensitive settings files.
    pub fn authorize_always_prompt(
        &self,
        title: impl Into<String>,
        context: ToolPermissionContext,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let title = title.into();
        let options = context.build_permission_options();
        self.run_authorization_loop(title, options, Some(context), None, cx)
    }

    /// Gate a sandbox *escalation* (network access, per-path writes, or full
    /// filesystem write access) on user approval.
    ///
    /// Offers the user three grant lifetimes — "once", "for the rest of this
    /// thread", and "always". Thread grants live in the shared, in-memory
    /// [`ThreadSandboxGrants`]. Always grants are persisted in agent settings
    /// and are also observed while a prompt is pending, matching the
    /// settings-driven authorization flow for regular tools.
    pub(crate) fn authorize_sandbox(
        &self,
        request: SandboxRequest,
        reason: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let location = self.settings_location(cx);
        if Self::sandbox_request_covered_by_grants(&request, &self.sandbox_grants, location, cx) {
            return Task::ready(Ok(()));
        }

        if let Some(profile) = self.profile_settings(cx) {
            if profile.effective_permission_mode() == AgentPermissionMode::Autonomous {
                return Task::ready(Err(anyhow!(
                    "PolicyDenied: Sandbox escalation is disallowed for profile '{}'",
                    profile.name
                )));
            }
        }

        let (network_hosts, network_all_hosts) = match &request.network {
            crate::sandboxing::NetworkRequest::None => (Vec::new(), false),
            crate::sandboxing::NetworkRequest::AnyHost => (Vec::new(), true),
            crate::sandboxing::NetworkRequest::Hosts(hosts) => {
                (hosts.iter().map(|host| host.to_string()).collect(), false)
            }
        };
        let sandbox_authorization_details = acp_thread::SandboxAuthorizationDetails {
            // The command stays in the tool-call title (set by the terminal
            // tool), so the approval card keeps showing it; the details only
            // describe the requested access and the agent's reason.
            command: None,
            network_hosts,
            network_all_hosts,
            allow_fs_write_all: request.allow_fs_write_all,
            unsandboxed: request.unsandboxed,
            write_paths: request.write_paths.clone(),
            // The Windows-drive warning is a separate pre-prompt
            // (`authorize_windows_fs_warning`), never part of the escalation
            // prompt, so this stays off here.
            warn_windows_fs: false,
            reason,
        };
        let allow_thread_label = if self.is_subagent(cx) {
            "Allow for this subagent"
        } else {
            "Allow for this thread"
        };
        let options = acp_thread::PermissionOptions::Flat(vec![
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                "Allow once",
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowThread.as_id()),
                allow_thread_label,
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowAlways.as_id()),
                "Allow always",
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                "Deny",
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ]);

        let fs = self.fs.clone();
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        let sandbox_grants = self.sandbox_grants.clone();
        let thread = self.thread.clone();
        let project = self.project.clone();
        let auto_allow_outcome = match auto_resolve_permission_outcome(&options, true) {
            Ok(outcome) => outcome,
            Err(error) => return Task::ready(Err(error)),
        };
        let auth_guard = self
            .stream
            .watchdog_handle
            .borrow()
            .as_ref()
            .map(|h| h.authorization_started());
        cx.spawn(async move |cx| {
            let _auth_guard = auth_guard;
            let (response_tx, mut response_rx) = oneshot::channel();
            if let Err(error) =
                stream.send_tool_call_authorization(
                    ToolCallAuthorization {
                        tool_call: acp_v2::ToolCallUpdate::new(tool_call_id.clone()).meta(
                            acp_thread::meta_with_sandbox_authorization(
                                sandbox_authorization_details,
                            ),
                        ),
                        options,
                        response: response_tx,
                        context: None,
                        kind: acp_thread::AuthorizationKind::PermissionGrant,
                    },
                )
            {
                log::error!("Failed to send sandbox authorization: {error}");
                return Err(anyhow!("Failed to send sandbox authorization: {error}"));
            }

            let (mut settings_tx, mut settings_rx) = watch::channel(());
            let _settings_subscription = cx.update(|cx| {
                cx.observe_global::<SettingsStore>(move |_cx| {
                    settings_tx.send(()).ok();
                })
            });

            loop {
                let settings_changed = async {
                    if settings_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                futures::select_biased! {
                    outcome = (&mut response_rx).fuse() => {
                        let outcome = outcome.map_err(|_| {
                            log::info!(
                                "[cancel-audit] tool_call={} tool_use_id={} source=sandbox_authorization_channel_closed",
                                tool_call_id,
                                tool_use_id
                            );
                            anyhow!("authorization channel closed")
                        })?;
                        ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;
                        return Self::handle_sandbox_permission_outcome(
                            &outcome,
                            &request,
                            sandbox_grants.clone(),
                            thread.clone(),
                            fs.clone(),
                            cx,
                        );
                    }
                    _ = settings_changed.fuse() => {
                        if cx.update(|cx| {
                            let location = project
                                .as_ref()
                                .and_then(|project| Thread::project_settings_location(project, cx));
                            Self::sandbox_request_covered_by_grants(
                                &request,
                                &sandbox_grants,
                                location,
                                cx,
                            )
                        }) {
                            drop(response_rx);
                            stream.resolve_tool_call_authorization(
                                &tool_call_id,
                                auto_allow_outcome.clone(),
                            );
                            return Ok(());
                        }
                    }
                }
            }
        })
    }

    /// Confirm, before running a command whose sandbox will contain a Windows
    /// drive (DrvFs) path, that the user accepts the weaker integrity
    /// guarantees. This is a transient gate *in front of* the normal sandbox
    /// flow — it is never persisted or recorded as a grant; the only way to
    /// stop it recurring is to disable `warn_ntfs_grants` in settings (offered
    /// via the banner's gear). Returns `Ok(())` on "Continue" (after which the
    /// caller proceeds to any escalation prompt) and `Err` on "Abort".
    pub(crate) fn authorize_windows_fs_warning(&self, cx: &mut App) -> Task<Result<()>> {
        // If the warning is already disabled, don't prompt.
        let location = self.settings_location(cx);
        if !AgentSettings::get(location, cx)
            .sandbox_permissions
            .warn_ntfs_grants
        {
            return Task::ready(Ok(()));
        }

        let details = acp_thread::SandboxAuthorizationDetails {
            command: None,
            network_hosts: Vec::new(),
            network_all_hosts: false,
            allow_fs_write_all: false,
            unsandboxed: false,
            write_paths: Vec::new(),
            warn_windows_fs: true,
            reason: String::new(),
        };
        let options = acp_thread::PermissionOptions::Flat(vec![
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                "Continue",
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                "Abort",
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ]);

        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        let _auto_allow_outcome = match auto_resolve_permission_outcome(&options, true) {
            Ok(outcome) => outcome,
            Err(error) => return Task::ready(Err(error)),
        };
        let auth_guard = self
            .stream
            .watchdog_handle
            .borrow()
            .as_ref()
            .map(|h| h.authorization_started());
        cx.spawn(async move |_cx| {
            let _auth_guard = auth_guard;
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream.send_tool_call_authorization(ToolCallAuthorization {
                    tool_call: acp_v2::ToolCallUpdate::new(tool_call_id.clone())
                        .meta(acp_thread::meta_with_sandbox_authorization(details)),
                    options,
                    response: response_tx,
                    context: None,
                    kind: acp_thread::AuthorizationKind::PermissionGrant,
                })
            {
                log::error!("Failed to send Windows-drive sandbox warning: {error}");
                return Err(anyhow!(
                    "Failed to send Windows-drive sandbox warning: {error}"
                ));
            }

            let outcome = response_rx
                .await
                .map_err(|_| {
                    log::info!(
                        "[cancel-audit] tool_call={} tool_use_id={} source=windows_fs_warning_authorization_channel_closed",
                        tool_call_id,
                        tool_use_id
                    );
                    anyhow!("authorization channel closed")
                })?;
            ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;
            match acp_thread::SandboxPermission::from_id(outcome.option_id.0.as_ref()) {
                Some(acp_thread::SandboxPermission::AllowOnce) => Ok(()),
                _ => Err(anyhow!("Windows-drive write aborted by user")),
            }
        })
    }

    fn sandbox_request_covered_by_grants(
        request: &SandboxRequest,
        sandbox_grants: &Rc<RefCell<ThreadSandboxGrants>>,
        location: Option<SettingsLocation>,
        cx: &App,
    ) -> bool {
        let settings = AgentSettings::get(location, cx);
        sandbox_grants
            .borrow()
            .covers_with_persistent(request, &settings.sandbox_permissions)
    }

    fn handle_sandbox_permission_outcome(
        outcome: &acp_thread::SelectedPermissionOutcome,
        request: &SandboxRequest,
        sandbox_grants: Rc<RefCell<ThreadSandboxGrants>>,
        thread: Option<WeakEntity<Thread>>,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) -> Result<()> {
        debug_assert!(
            outcome.params.is_none(),
            "unexpected params for sandbox permission"
        );

        match acp_thread::SandboxPermission::from_id(outcome.option_id.0.as_ref()) {
            Some(acp_thread::SandboxPermission::AllowOnce) => Ok(()),
            Some(acp_thread::SandboxPermission::AllowThread) => {
                sandbox_grants.borrow_mut().record(request);
                Self::persist_thread_grants(&thread, cx);
                Ok(())
            }
            Some(acp_thread::SandboxPermission::AllowAlways) => {
                Self::persist_sandbox_always_permission(request, fs, cx);
                Ok(())
            }
            Some(acp_thread::SandboxPermission::Deny) => {
                Err(anyhow!("Permission to run tool denied by user"))
            }
            None => {
                let other = outcome.option_id.0.as_ref();
                debug_assert!(false, "unexpected sandbox permission option_id: {other}");
                Err(anyhow!("Permission to run tool denied by user"))
            }
        }
    }

    fn persist_sandbox_always_permission(
        request: &SandboxRequest,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) {
        let Some(fs) = fs else {
            log::error!(
                "Cannot persist \"allow always\" sandbox permission: no filesystem available"
            );
            return;
        };

        let request = request.clone();
        cx.update(|cx| {
            update_settings_file(fs, cx, move |settings, _| {
                let agent = settings.agent.get_or_insert_default();
                match &request.network {
                    crate::sandboxing::NetworkRequest::None => {}
                    crate::sandboxing::NetworkRequest::AnyHost => {
                        agent.allow_sandbox_all_hosts();
                    }
                    crate::sandboxing::NetworkRequest::Hosts(hosts) => {
                        // Rebuild the persisted list with subsumption pruning
                        // so granting `*.github.com` retires a previously
                        // persisted `api.github.com` instead of accumulating
                        // redundant entries. Unparsable hand-edited entries
                        // are preserved untouched.
                        let mut patterns = Vec::new();
                        let mut unparsable = Vec::new();
                        for raw in agent.sandbox_network_hosts() {
                            match http_proxy::HostPattern::parse(raw) {
                                Ok(pattern) => {
                                    crate::sandboxing::insert_host_pattern(&mut patterns, pattern)
                                }
                                Err(_) => unparsable.push(raw.clone()),
                            }
                        }
                        for host in hosts {
                            crate::sandboxing::insert_host_pattern(&mut patterns, host.clone());
                        }
                        let mut host_strings = unparsable;
                        host_strings.extend(patterns.iter().map(|pattern| pattern.to_string()));
                        agent.set_sandbox_network_hosts(host_strings);
                    }
                }

                if request.allow_fs_write_all {
                    agent.allow_sandbox_fs_write_all();
                }
                if request.unsandboxed {
                    agent.allow_sandbox_unsandboxed();
                }
                for granted in request.write_paths {
                    // Persist the full (requested, resolved-canonical) pair so a
                    // persistent grant is rebuilt from the vetted canonical
                    // across restarts, not re-resolved by path string.
                    agent.add_sandbox_write_path(settings::GrantedWritePathContent {
                        requested: granted.requested,
                        resolved: granted.resolved,
                        on_windows_fs: granted.on_windows_fs,
                    });
                }
            });
        });
    }

    /// The sandbox permissions to actually enforce for a command: the union
    /// of this command's `request`, everything granted "for the rest of the
    /// conversation", and persistent "allow always" sandbox grants.
    ///
    /// Callers must apply this to the enforced sandbox policy (rather than
    /// the raw `request`) so standing grants keep working for later commands
    /// that write to a previously approved path without re-requesting it.
    pub(crate) fn effective_sandbox_request(
        &self,
        request: &SandboxRequest,
        persistent: &agent_settings::SandboxPermissions,
    ) -> SandboxRequest {
        self.sandbox_grants
            .borrow()
            .effective_with_persistent(request, persistent)
    }

    /// Whether the user allowed running commands unsandboxed for the rest of
    /// the thread (distinct from the persistent `allow_unsandboxed` setting).
    pub(crate) fn sandbox_fallback_granted_for_thread(&self) -> bool {
        self.sandbox_grants.borrow().fallback_granted_for_thread()
    }

    /// Whether the user approved a model-requested `unsandboxed: true` escape
    /// for the rest of this thread. Like the fallback grant, this makes every
    /// command in the thread run without a sandbox.
    pub(crate) fn unsandboxed_granted_for_thread(&self) -> bool {
        self.sandbox_grants.borrow().unsandboxed_granted()
    }

    /// Whether unsandboxed access is currently in effect: granted for this
    /// thread (a model-requested `unsandboxed` escape or a sandbox-creation
    /// fallback) or configured persistently via `allow_unsandboxed`. When true,
    /// commands already run without any OS sandbox, so per-host network grants
    /// no longer provide isolation and callers may skip host authorization
    /// entirely.
    pub(crate) fn unsandboxed_access_granted(&self, cx: &App) -> bool {
        let location = self.settings_location(cx);
        self.unsandboxed_granted_for_thread()
            || self.sandbox_fallback_granted_for_thread()
            || AgentSettings::get(location, cx)
                .sandbox_permissions
                .allow_unsandboxed
    }

    /// Ask the user how to proceed when the OS sandbox could not be created
    /// for a command (for example, `bwrap` is missing or user namespaces are
    /// disabled).
    ///
    /// Unlike [`Self::authorize_sandbox`] — which gates a model-requested
    /// *escalation* — this surfaces a *system limitation*: the sandbox failed,
    /// so the prompt explains why (`reason`) and lets the user retry, run the
    /// command unsandboxed (once / for this thread / always), or deny it. The
    /// "for this thread" choice is recorded in the in-memory thread grants and
    /// "always" is persisted as the `allow_unsandboxed` setting. Only the
    /// Bubblewrap sandboxes (Linux directly, Windows via WSL) can fail to
    /// create a sandbox, so this is gated to those platforms.
    ///
    /// `retries` is how many times the user has already pressed Retry for this
    /// command; it's shown on the button so repeated presses visibly advance
    /// ("Retry", then "Retry (attempt 1)", "Retry (attempt 2)", …).
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn authorize_sandbox_fallback(
        &self,
        command: Option<String>,
        reason: String,
        docs_section: Option<String>,
        retries: usize,
        cx: &mut App,
    ) -> Task<Result<SandboxFallbackDecision>> {
        let details = acp_thread::SandboxFallbackAuthorizationDetails {
            command,
            reason,
            docs_section,
        };
        let retry_label = if retries == 0 {
            "Retry".to_string()
        } else {
            format!("Retry (attempt {retries})")
        };
        let allow_thread_label = if self.is_subagent(cx) {
            "Run without sandbox for this subagent"
        } else {
            "Run without sandbox for this thread"
        };
        let options = acp_thread::PermissionOptions::Flat(vec![
            // Retry isn't an allow/deny choice; the UI renders it with its own
            // icon and we dispatch on the option id, so the kind here only
            // governs keybindings. Use `RejectAlways` (which has none) so the
            // "allow once" shortcut maps to "Run without sandbox once" rather
            // than to Retry.
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID),
                retry_label,
                acp_v2::PermissionOptionKind::RejectAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                "Run without sandbox once",
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowThread.as_id()),
                allow_thread_label,
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowAlways.as_id()),
                "Always run without sandbox",
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                "Deny",
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ]);

        let fs = self.fs.clone();
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        let sandbox_grants = self.sandbox_grants.clone();
        let thread = self.thread.clone();
        cx.spawn(async move |cx| {
            let (response_tx, response_rx) = oneshot::channel();
            let _auth_guard = stream
                .watchdog_handle
                .borrow()
                .as_ref()
                .map(|h| h.authorization_started());
            if let Err(error) = stream.send_tool_call_authorization(ToolCallAuthorization {
                // Deliberately leave the tool-call title untouched so
                // the card keeps showing the *command* (not the
                // failure reason): it's critical the user can see what
                // they're approving to run unsandboxed. The reason is
                // surfaced separately by the fallback details / warning.
                tool_call: acp_v2::ToolCallUpdate::new(tool_call_id.clone()).meta(
                    acp_thread::meta_with_sandbox_fallback_authorization(details),
                ),
                options,
                response: response_tx,
                context: None,
                kind: acp_thread::AuthorizationKind::ActionChoice,
            })
            {
                log::error!("Failed to send sandbox fallback authorization: {error}");
                return Err(anyhow!(
                    "Failed to send sandbox fallback authorization: {error}"
                ));
            }

            let outcome = response_rx
                .await
                .map_err(|_| {
                    log::info!(
                        "[cancel-audit] tool_call={} tool_use_id={} source=sandbox_fallback_authorization_channel_closed",
                        tool_call_id,
                        tool_use_id
                    );
                    anyhow!("authorization channel closed")
                })?;
            ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;

            let option_id = outcome.option_id.0.as_ref();
            if option_id == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID {
                return Ok(SandboxFallbackDecision::Retry);
            }
            match acp_thread::SandboxPermission::from_id(option_id) {
                Some(acp_thread::SandboxPermission::AllowOnce) => {
                    Ok(SandboxFallbackDecision::RunUnsandboxed)
                }
                Some(acp_thread::SandboxPermission::AllowThread) => {
                    sandbox_grants.borrow_mut().record_fallback();
                    Self::persist_thread_grants(&thread, cx);
                    Ok(SandboxFallbackDecision::RunUnsandboxed)
                }
                Some(acp_thread::SandboxPermission::AllowAlways) => {
                    sandbox_grants.borrow_mut().record_fallback();
                    Self::persist_thread_grants(&thread, cx);
                    Self::persist_sandbox_unsandboxed_permission(fs, cx);
                    Ok(SandboxFallbackDecision::RunUnsandboxed)
                }
                Some(acp_thread::SandboxPermission::Deny) => Ok(SandboxFallbackDecision::Deny),
                None => {
                    let other = option_id;
                    debug_assert!(false, "unexpected sandbox fallback option_id: {other}");
                    Ok(SandboxFallbackDecision::Deny)
                }
            }
        })
    }

    /// Persist the `allow_unsandboxed` setting. Going forward this turns
    /// sandboxing off for the model-facing surface: later turns expose the
    /// plain `terminal` tool (with no sandbox prompt section) and commands run
    /// without an OS sandbox. On Windows, WSL sandbox setup is skipped.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn persist_sandbox_unsandboxed_permission(fs: Option<Arc<dyn Fs>>, cx: &AsyncApp) {
        let Some(fs) = fs else {
            log::error!(
                "Cannot persist \"allow always\" unsandboxed permission: no filesystem available"
            );
            return;
        };
        cx.update(|cx| {
            update_settings_file(fs, cx, move |settings, _| {
                settings
                    .agent
                    .get_or_insert_default()
                    .allow_sandbox_unsandboxed();
            });
        });
    }

    /// Prompts the user to choose between an explicit set of actions and
    /// returns the chosen `option_id`.
    ///
    /// Unlike [`Self::authorize`] / [`Self::authorize_always_prompt`], this
    /// does not interpret the user's choice as a permission grant — callers
    /// are responsible for handling each `option_id` explicitly. Use this
    /// when a tool needs the user to pick between several side-effecting
    /// actions (for example, "Save" vs "Discard" for a dirty buffer).
    pub fn prompt_for_decision(
        &self,
        title: Option<String>,
        message: Option<String>,
        options: Vec<acp_v2::PermissionOption>,
        cx: &mut App,
    ) -> Task<Result<acp_v2::PermissionOptionId>> {
        let options = acp_thread::PermissionOptions::Flat(options);
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        cx.spawn(async move |_cx| {
            let mut update = acp_v2::ToolCallUpdate::new(tool_call_id.clone());
            if let Some(title) = title {
                update = update.title(title);
            }
            if let Some(message) = message {
                update = update.content(vec![acp_v2::ToolCallContent::from(message)]);
            }

            let (response_tx, response_rx) = oneshot::channel();
            let _auth_guard = stream
                .watchdog_handle
                .borrow()
                .as_ref()
                .map(|h| h.authorization_started());
            if let Err(error) = stream.send_tool_call_authorization(ToolCallAuthorization {
                tool_call: update,
                options,
                response: response_tx,
                context: None,
                kind: acp_thread::AuthorizationKind::ActionChoice,
            })
            {
                log::error!("Failed to send tool call decision prompt: {error}");
                return Err(anyhow!("Failed to send tool call decision prompt: {error}"));
            }

            let outcome = response_rx
                .await
                .map_err(|_| {
                    log::info!(
                        "[cancel-audit] tool_call={} tool_use_id={} source=decision_prompt_authorization_channel_closed",
                        tool_call_id,
                        tool_use_id
                    );
                    anyhow!("authorization channel closed")
                })?;
            ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;
            Ok(outcome.option_id)
        })
    }

    /// Requests structured input from the user via an elicitation form and
    /// returns the raw response (accept with content, decline, or cancel).
    ///
    /// Unlike [`Self::prompt_for_decision`], which presents a fixed set of
    /// buttons, this renders a form from the provided JSON schema — so callers
    /// can offer free-text fields, single-select enums, and typed inputs. The
    /// session scope is attached by the connection layer.
    pub fn request_elicitation(
        &self,
        message: String,
        schema: acp_v2::ElicitationSchema,
        cx: &mut App,
    ) -> Task<Result<acp_v2::CreateElicitationResponse>> {
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        cx.spawn(async move |_cx| {
            let (response_tx, response_rx) = oneshot::channel();
            if let Err(error) =
                stream
                    .sender
                    .unbounded_send(Ok(ThreadEvent::Elicitation(ElicitationRequest {
                        tool_call_id,
                        message,
                        schema,
                        response: response_tx,
                    })))
            {
                log::error!("Failed to send elicitation request: {error}");
                return Err(anyhow!("Failed to send elicitation request: {error}"));
            }

            response_rx
                .await
                .map_err(|_| anyhow!("elicitation channel closed"))
        })
    }

    /// Prompts the user for authorization.
    ///
    /// When `check_settings` is `Some`, this gate is settings-driven: the
    /// settings are evaluated up-front (an Allow or Deny result resolves the
    /// task immediately without prompting), and while a prompt is pending a
    /// `SettingsStore` subscription watches for changes. A subsequent Allow
    /// or Deny dismisses the prompt UI and resolves the task without user
    /// interaction.
    ///
    /// When `check_settings` is `None`, the user is always prompted and
    /// settings changes are ignored. This suits prompts that aren't
    /// settings-driven (e.g. symlink-escape confirmations).
    fn run_authorization_loop(
        &self,
        title: String,
        options: acp_thread::PermissionOptions,
        context: Option<ToolPermissionContext>,
        check_settings: Option<Box<dyn Fn(&App) -> ToolPermissionDecision>>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if check_settings.is_none() {
            if let Some(profile) = self.profile_settings(cx) {
                if profile.effective_permission_mode() == AgentPermissionMode::Autonomous {
                    return Task::ready(Err(anyhow!(
                        "PolicyDenied: Action '{}' requires human confirmation, which is disallowed for autonomous profile '{}'",
                        title,
                        profile.name
                    )));
                }
            }
        }

        // Short-circuit when current settings yield a definitive answer.
        if let Some(check) = check_settings.as_ref() {
            match check(cx) {
                ToolPermissionDecision::Allow => return Task::ready(Ok(())),
                ToolPermissionDecision::Deny(reason) => {
                    return Task::ready(Err(anyhow!(reason)));
                }
                ToolPermissionDecision::Confirm => {}
            }
        }

        let fs = self.fs.clone();
        let stream = self.stream.clone();
        let tool_call_id = self.tool_call_id.clone();
        let tool_use_id = self.tool_use_id.clone();
        let auto_resolution_outcomes = if check_settings.is_some() {
            match (
                auto_resolve_permission_outcome(&options, true),
                auto_resolve_permission_outcome(&options, false),
            ) {
                (Ok(allow), Ok(deny)) => Some((allow, deny)),
                (Err(error), _) | (_, Err(error)) => return Task::ready(Err(error)),
            }
        } else {
            None
        };
        cx.spawn(async move |cx| {
            let (response_tx, mut response_rx) = oneshot::channel();
            let _auth_guard = stream
                .watchdog_handle
                .borrow()
                .as_ref()
                .map(|h| h.authorization_started());
            if let Err(error) = stream.send_tool_call_authorization(ToolCallAuthorization {
                tool_call: acp_v2::ToolCallUpdate::new(tool_call_id.clone()).title(title),
                options,
                response: response_tx,
                context,
                kind: acp_thread::AuthorizationKind::PermissionGrant,
            })
            {
                log::error!("Failed to send tool call authorization: {error}");
                return Err(anyhow!("Failed to send tool call authorization: {error}"));
            }

            let Some(check_settings) = check_settings else {
                let outcome = response_rx
                    .await
                    .map_err(|_| {
                        log::info!(
                            "[cancel-audit] tool_call={} tool_use_id={} source=tool_authorization_channel_closed",
                            tool_call_id,
                            tool_use_id
                        );
                        anyhow!("authorization channel closed")
                    })?;
                ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;

                return Self::persist_permission_outcome(&outcome, fs, cx);
            };
            let Some((auto_allow_outcome, auto_deny_outcome)) = auto_resolution_outcomes else {
                return Err(anyhow!("missing auto-resolution outcomes"));
            };

            let (mut settings_tx, mut settings_rx) = watch::channel(());
            let _settings_subscription = cx.update(|cx| {
                cx.observe_global::<SettingsStore>(move |_cx| {
                    settings_tx.send(()).ok();
                })
            });

            // Race the user's response against settings changes. On each
            // settings change, re-evaluate `check_settings`: if it now
            // yields a definitive Allow or Deny, resolve the prompt
            // without user interaction. Otherwise keep waiting on the
            // same prompt.
            loop {
                let settings_changed = async {
                    if settings_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                futures::select_biased! {
                    outcome = (&mut response_rx).fuse() => {
                        let outcome = outcome.map_err(|_| {
                            log::info!(
                                "[cancel-audit] tool_call={} tool_use_id={} source=tool_authorization_channel_closed",
                                tool_call_id,
                                tool_use_id
                            );
                            anyhow!("authorization channel closed")
                        })?;
                        ensure_tool_call_authorization_not_interrupted(&outcome, &tool_call_id)?;
                        return Self::persist_permission_outcome(&outcome, fs.clone(), cx);
                    }
                    _ = settings_changed.fuse() => {
                        // On auto-resolve, we dismiss the prompt UI by
                        // resolving the tool call's `WaitingForConfirmation`
                        // status with an internal selected outcome. Dropping
                        // `response_rx` prevents the synthetic response from
                        // being delivered back into this loop.
                        match cx.update(|cx| check_settings(cx)) {
                            ToolPermissionDecision::Allow => {
                                drop(response_rx);
                                stream.resolve_tool_call_authorization(
                                    &tool_call_id,
                                    auto_allow_outcome.clone(),
                                );
                                return Ok(());
                            }
                            ToolPermissionDecision::Deny(reason) => {
                                drop(response_rx);
                                stream.resolve_tool_call_authorization(
                                    &tool_call_id,
                                    auto_deny_outcome.clone(),
                                );
                                return Err(anyhow!(reason));
                            }
                            ToolPermissionDecision::Confirm => continue,
                        }
                    }
                }
            }
        })
    }

    /// Interprets a `SelectedPermissionOutcome` and persists any settings changes.
    /// Returns `true` if the tool call should be allowed, `false` if denied.
    fn persist_permission_outcome(
        outcome: &acp_thread::SelectedPermissionOutcome,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) -> Result<()> {
        let option_id = outcome.option_id.0.as_ref();
        let err = || Err(anyhow!("Permission to run tool denied by user"));

        let always_permission = option_id
            .strip_prefix("always_allow:")
            .map(|tool| (tool, ToolPermissionMode::Allow))
            .or_else(|| {
                option_id
                    .strip_prefix("always_deny:")
                    .map(|tool| (tool, ToolPermissionMode::Deny))
            })
            .or_else(|| {
                option_id
                    .strip_prefix("always_allow_mcp:")
                    .map(|tool| (tool, ToolPermissionMode::Allow))
            })
            .or_else(|| {
                option_id
                    .strip_prefix("always_deny_mcp:")
                    .map(|tool| (tool, ToolPermissionMode::Deny))
            });

        if let Some((tool, mode)) = always_permission {
            let params = outcome.params.as_ref();
            Self::persist_always_permission(tool, mode, params, fs, cx);
            return if mode == ToolPermissionMode::Allow {
                Ok(())
            } else {
                err()
            };
        }

        // Handle simple "allow" / "deny" (once, no persistence)
        if option_id == "allow" || option_id == "deny" {
            debug_assert!(
                outcome.params.is_none(),
                "unexpected params for once-only permission"
            );
            return if option_id == "allow" { Ok(()) } else { err() };
        }

        debug_assert!(false, "unexpected permission option_id: {option_id}");

        err()
    }

    /// Persists an "always allow" or "always deny" permission, using sub_patterns
    /// from params when present.
    fn persist_always_permission(
        tool: &str,
        mode: ToolPermissionMode,
        params: Option<&acp_thread::SelectedPermissionParams>,
        fs: Option<Arc<dyn Fs>>,
        cx: &AsyncApp,
    ) {
        let Some(fs) = fs else {
            return;
        };

        match params {
            Some(acp_thread::SelectedPermissionParams::Terminal {
                patterns: sub_patterns,
            }) => {
                debug_assert!(
                    !sub_patterns.is_empty(),
                    "empty sub_patterns for tool {tool} — callers should pass None instead"
                );
                let tool = tool.to_string();
                let sub_patterns = sub_patterns.clone();
                cx.update(|cx| {
                    update_settings_file(fs, cx, move |settings, _| {
                        let agent = settings.agent.get_or_insert_default();
                        for pattern in sub_patterns {
                            match mode {
                                ToolPermissionMode::Allow => {
                                    agent.add_tool_allow_pattern(&tool, pattern);
                                }
                                ToolPermissionMode::Deny => {
                                    agent.add_tool_deny_pattern(&tool, pattern);
                                }
                                // If there's no matching pattern this will
                                // default to confirm, so falling through is
                                // fine here.
                                ToolPermissionMode::Confirm => (),
                            }
                        }
                    });
                });
            }
            None => {
                let tool = tool.to_string();
                cx.update(|cx| {
                    update_settings_file(fs, cx, move |settings, _| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_tool_default_permission(&tool, mode);
                    });
                });
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub struct ToolCallEventStreamReceiver(mpsc::UnboundedReceiver<Result<ThreadEvent>>);

#[cfg(any(test, feature = "test-support"))]
impl ToolCallEventStreamReceiver {
    pub async fn expect_authorization(&mut self) -> ToolCallAuthorization {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallAuthorization(auth))) = event {
            auth
        } else {
            panic!("Expected ToolCallAuthorization but got: {:?}", event);
        }
    }

    pub async fn expect_elicitation(&mut self) -> ElicitationRequest {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::Elicitation(request))) = event {
            request
        } else {
            panic!("Expected Elicitation but got: {:?}", event);
        }
    }

    pub async fn expect_update_fields(&mut self) -> acp_v2::ToolCallUpdate {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))) = event
        {
            update
        } else {
            panic!("Expected update fields but got: {:?}", event);
        }
    }

    pub async fn expect_authorization_resolved(
        &mut self,
    ) -> (acp_v2::ToolCallId, acp_thread::SelectedPermissionOutcome) {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallAuthorizationResolved {
            tool_call_id,
            outcome,
        })) = event
        {
            (tool_call_id, outcome)
        } else {
            panic!("Expected authorization resolved but got: {:?}", event);
        }
    }

    pub async fn expect_diff(&mut self) -> Entity<acp_thread::Diff> {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::UpdateDiff(
            update,
        )))) = event
        {
            update.diff
        } else {
            panic!("Expected diff but got: {:?}", event);
        }
    }

    pub async fn expect_terminal(&mut self) -> Entity<acp_thread::Terminal> {
        let event = self.0.next().await;
        if let Some(Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::UpdateTerminal(
            update,
        )))) = event
        {
            update.terminal
        } else {
            panic!("Expected terminal but got: {:?}", event);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::Deref for ToolCallEventStreamReceiver {
    type Target = mpsc::UnboundedReceiver<Result<ThreadEvent>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::DerefMut for ToolCallEventStreamReceiver {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<&str> for UserMessageContent {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl From<String> for UserMessageContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl UserMessageContent {
    pub fn validate_content_block(value: &acp_v2::ContentBlock) -> Result<()> {
        match value {
            acp_v2::ContentBlock::Text(_)
            | acp_v2::ContentBlock::Image(_)
            | acp_v2::ContentBlock::Audio(_)
            | acp_v2::ContentBlock::ResourceLink(_) => Ok(()),
            acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(_)
                | acp_v2::EmbeddedResourceResource::BlobResourceContents(_) => Ok(()),
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        }
    }

    pub fn from_content_block(value: acp_v2::ContentBlock, path_style: PathStyle) -> Result<Self> {
        Ok(match value {
            acp_v2::ContentBlock::Text(text_content) => Self::Text(text_content.text),
            acp_v2::ContentBlock::Image(image_content) => Self::Image(LanguageModelImage {
                source: image_content.data.into(),
            }),
            acp_v2::ContentBlock::Audio(_) => {
                // TODO
                Self::Text("[audio]".to_string())
            }
            acp_v2::ContentBlock::ResourceLink(resource_link) => {
                match MentionUri::parse(&resource_link.uri, path_style) {
                    Ok(uri) => Self::Mention {
                        uri,
                        content: SharedString::default(),
                    },
                    Err(err) => {
                        log::error!("Failed to parse mention link: {}", err);
                        Self::Text(format!("[{}]({})", resource_link.name, resource_link.uri))
                    }
                }
            }
            acp_v2::ContentBlock::Resource(resource) => match resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => {
                    match MentionUri::parse(&resource.uri, path_style) {
                        Ok(uri) => Self::Mention {
                            uri,
                            content: resource.text.into(),
                        },
                        Err(err) => {
                            log::error!("Failed to parse mention link: {}", err);
                            Self::Text(
                                MarkdownCodeBlock {
                                    tag: &resource.uri,
                                    text: &resource.text,
                                }
                                .to_string(),
                            )
                        }
                    }
                }
                acp_v2::EmbeddedResourceResource::BlobResourceContents(_) => {
                    // TODO
                    Self::Text("[blob]".to_string())
                }
                _ => anyhow::bail!("Native agent does not support this embedded resource variant"),
            },
            _ => anyhow::bail!("Native agent does not support this content block variant"),
        })
    }
}

impl From<UserMessageContent> for acp_v2::ContentBlock {
    fn from(content: UserMessageContent) -> Self {
        match content {
            UserMessageContent::Text(text) => text.into(),
            UserMessageContent::Image(image) => {
                acp_v2::ContentBlock::Image(acp_v2::ImageContent::new(image.source, "image/png"))
            }
            UserMessageContent::Mention { uri, content } => {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(content, uri.to_uri().to_string()),
                    ),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::MaybeUndefined;
    use gpui::TestAppContext;
    use language_model::LanguageModelToolUseId;
    use language_model::fake_provider::FakeLanguageModelProvider;
    use serde_json::json;
    use settings::LanguageModelProviderSetting;
    use std::sync::Arc;

    #[test]
    fn test_any_thread_turn_running_true_while_guard_alive() {
        let session_id =
            acp::SessionId::new(Arc::<str>::from("session-any-thread-turn-running"));
        let _guard = register_running_turn_for_tests(session_id);
        assert!(any_thread_turn_running());
    }

    #[gpui::test]
    async fn test_tool_call_events_preserve_opaque_id_storage(cx: &mut TestAppContext) {
        let storage: Arc<str> = Arc::from("  call/雪:\"quoted\"\\opaque  ");
        let tool_call_id = acp_v2::ToolCallId::new(storage.clone());
        let (sender, mut receiver) = mpsc::unbounded();
        let stream = ThreadEventStream::new(sender);

        stream.send_tool_call(
            &tool_call_id,
            "test_tool",
            "Test tool".into(),
            acp_v2::ToolKind::Unknown("_native".into()),
            json!(null),
        );
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(tool_call)) = receiver
            .next()
            .await
            .expect("tool call event exists")
            .expect("tool call event succeeded")
        else {
            panic!("expected native tool call payload");
        };
        assert_eq!(tool_call.tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&tool_call.tool_call_id.0, &storage));
        assert_eq!(tool_call.title, MaybeUndefined::Value("Test tool".into()));
        assert_eq!(tool_call.name, MaybeUndefined::Value("test_tool".into()));
        assert_eq!(
            tool_call.kind,
            MaybeUndefined::Value(acp_v2::ToolKind::Unknown("_native".into()))
        );
        assert_eq!(
            tool_call.status,
            MaybeUndefined::Value(acp_v2::ToolCallStatus::Pending)
        );
        assert_eq!(tool_call.raw_input, MaybeUndefined::Value(json!(null)));
        assert!(tool_call.raw_output.is_undefined());
        assert!(tool_call.content.is_undefined());
        assert!(tool_call.locations.is_undefined());
        assert!(tool_call.meta.is_undefined());

        stream.update_tool_call_fields(&tool_call_id, |update| update);
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) = receiver
            .next()
            .await
            .expect("update event exists")
            .expect("update event succeeded")
        else {
            panic!("expected native tool call update payload");
        };
        assert_eq!(update.tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&update.tool_call_id.0, &storage));
        assert!(update.title.is_undefined());
        assert!(update.name.is_undefined());
        assert!(update.kind.is_undefined());
        assert!(update.status.is_undefined());
        assert!(update.content.is_undefined());
        assert!(update.locations.is_undefined());
        assert!(update.raw_input.is_undefined());
        assert!(update.raw_output.is_undefined());
        assert!(update.meta.is_undefined());

        let (_cancellation_tx, cancellation_rx) = watch::channel(false);
        let tool_stream = ToolCallEventStream::new(
            "provider_id".into(),
            tool_call_id.clone(),
            stream.clone(),
            None,
            cancellation_rx,
            Rc::default(),
            None,
            None,
            None,
            false,
        );
        let authorize = cx.update(|cx| {
            tool_stream.authorize_always_prompt(
                "Confirm tool",
                ToolPermissionContext::new("test_tool", vec![]),
                cx,
            )
        });
        let ThreadEvent::ToolCallAuthorization(authorization) = receiver
            .next()
            .await
            .expect("authorization exists")
            .expect("authorization succeeded")
        else {
            panic!("expected native authorization payload");
        };
        assert!(Arc::ptr_eq(
            &authorization.tool_call.tool_call_id.0,
            &storage
        ));
        assert_eq!(
            authorization.tool_call.title,
            MaybeUndefined::Value("Confirm tool".into())
        );
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::PermissionGrant
        );
        assert!(
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ))
                .is_ok()
        );
        authorize.await.expect("once-only approval succeeds");

        stream.resolve_tool_call_authorization(
            &tool_call_id,
            acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
        );
        let ThreadEvent::ToolCallAuthorizationResolved { tool_call_id, .. } = receiver
            .next()
            .await
            .expect("authorization resolution exists")
            .expect("authorization resolution succeeded")
        else {
            panic!("expected shared authorization resolution");
        };
        assert_eq!(tool_call_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&tool_call_id.0, &storage));
    }

    #[gpui::test]
    async fn test_native_tool_updates_preserve_source_fields() {
        let (stream, mut receiver) = ToolCallEventStream::test();
        let meta = acp_v2::Meta::from_iter([("extension".into(), json!({"opaque": null}))]);
        let content = vec![acp_v2::ToolCallContent::Content(Box::new(
            acp_v2::Content::new(acp_v2::ContentBlock::Image(
                acp_v2::ImageContent::new("image payload", "image/png").meta(meta.clone()),
            ))
            .meta(meta.clone()),
        ))];
        let locations = vec![
            acp_v2::ToolCallLocation::new(PathBuf::from("/repo/雪.rs"))
                .line(7)
                .meta(meta.clone()),
        ];
        stream.update_fields(|update| {
            update
                .kind(acp_v2::ToolKind::Unknown("_native".into()))
                .status(acp_v2::ToolCallStatus::Other("_paused".into()))
                .content(content.clone())
                .locations(locations.clone())
                .raw_input(json!(null))
                .raw_output(json!(null))
                .meta(meta.clone())
        });
        let ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) = receiver
            .next()
            .await
            .expect("native update exists")
            .expect("native update succeeded")
        else {
            panic!("expected native tool call update");
        };
        assert!(Arc::ptr_eq(
            &update.tool_call_id.0,
            &stream.tool_call_id().0
        ));
        assert_eq!(
            update.kind,
            MaybeUndefined::Value(acp_v2::ToolKind::Unknown("_native".into()))
        );
        assert_eq!(
            update.status,
            MaybeUndefined::Value(acp_v2::ToolCallStatus::Other("_paused".into()))
        );
        assert_eq!(update.content, MaybeUndefined::Value(content));
        assert_eq!(update.locations, MaybeUndefined::Value(locations));
        assert_eq!(update.raw_input, MaybeUndefined::Value(json!(null)));
        assert_eq!(update.raw_output, MaybeUndefined::Value(json!(null)));
        assert_eq!(update.meta, MaybeUndefined::Value(meta));
        assert!(update.title.is_undefined());

        stream.update_fields(|update| update.meta(MaybeUndefined::Null));
        assert!(receiver.expect_update_fields().await.meta.is_null());

        stream.update_fields(|_| acp_v2::ToolCallUpdate::new("another_tool_call"));
        let update = receiver.expect_update_fields().await;
        assert_eq!(update.tool_call_id, *stream.tool_call_id());
        assert!(update.meta.is_undefined());
    }

    #[gpui::test]
    async fn test_native_decision_prompt_preserves_action_choice_and_interruption(
        cx: &mut TestAppContext,
    ) {
        let (stream, mut receiver) = ToolCallEventStream::test();
        for option_id in ["discard", FOLLOW_UP_PERMISSION_DENIED_OPTION_ID] {
            let decision = cx.update(|cx| {
                stream.prompt_for_decision(
                    None,
                    Some("Choose an action".into()),
                    vec![acp_v2::PermissionOption::new(
                        acp_v2::PermissionOptionId::new("discard"),
                        "Discard",
                        acp_v2::PermissionOptionKind::RejectOnce,
                    )],
                    cx,
                )
            });
            let authorization = receiver.expect_authorization().await;
            assert!(Arc::ptr_eq(
                &authorization.tool_call.tool_call_id.0,
                &stream.tool_call_id().0
            ));
            assert!(authorization.tool_call.title.is_undefined());
            assert!(authorization.tool_call.status.is_undefined());
            assert_eq!(
                authorization.tool_call.content,
                MaybeUndefined::Value(vec![acp_v2::ToolCallContent::from("Choose an action")])
            );
            assert_eq!(
                authorization.kind,
                acp_thread::AuthorizationKind::ActionChoice
            );
            assert!(
                authorization
                    .response
                    .send(acp_thread::SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new(option_id),
                        acp_v2::PermissionOptionKind::RejectOnce,
                    ))
                    .is_ok()
            );
            let result = decision.await;
            if option_id == FOLLOW_UP_PERMISSION_DENIED_OPTION_ID {
                assert_eq!(
                    result
                        .expect_err("follow-up interrupts decision")
                        .to_string(),
                    TOOL_CALL_INTERRUPTED_BY_FOLLOW_UP_MESSAGE
                );
            } else {
                assert_eq!(
                    result
                        .expect("action choice is not a permission denial")
                        .0
                        .as_ref(),
                    "discard"
                );
            }
        }
    }

    #[test]
    fn compaction_capacity_respects_prompt_and_combined_limits() {
        assert_eq!(
            compaction_input_capacity(90_000, Some(200_000), Some(16_384)),
            90_000
        );
        assert_eq!(
            compaction_input_capacity(128_000, Some(128_000), Some(64_000)),
            64_000
        );
        assert_eq!(
            compaction_input_capacity(90_000, None, Some(64_000)),
            90_000
        );
        assert_eq!(
            compaction_input_capacity(2_000, Some(2_000), Some(3_000)),
            0
        );
        assert_eq!(
            compaction_input_capacity(128_000, Some(128_000), None),
            128_000
        );
    }

    async fn setup_thread_for_test(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Thread>,
        ThreadEventStream,
        Arc<FakeLanguageModelProvider>,
    ) {
        let fake = cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);

            LanguageModelRegistry::test(cx)
        });

        let fs = fs::FakeFs::new(cx.background_executor.clone());
        let templates = Templates::new();
        let project = Project::test(fs.clone(), [], cx).await;

        cx.update(|cx| {
            let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| ContextServerRegistry::new(context_server_store, cx));

            let thread = cx.new(|cx| {
                Thread::new(
                    project,
                    project_context,
                    context_server_registry,
                    templates,
                    None,
                    cx,
                )
            });

            let (event_tx, _event_rx) = mpsc::unbounded();
            let event_stream = ThreadEventStream::new(event_tx);

            (thread, event_stream, fake)
        })
    }

    /// Finding 5: a task worktree pins the child's root, so a profile-set
    /// `working_dir` must not be frozen alongside it; it would otherwise
    /// misreport the cwd in the system prompt.
    #[gpui::test]
    async fn test_new_subagent_clears_working_dir_when_task_worktree_is_set(
        cx: &mut TestAppContext,
    ) {
        let (parent, _, _) = setup_thread_for_test(cx).await;
        let task_worktree = PathBuf::from("/root/task-worktree");
        let working_dir = PathBuf::from("/root/shared-working-dir");
        let subagent = cx.update(|cx| {
            cx.new(|cx| {
                Thread::new_subagent(
                    &parent,
                    None,
                    None,
                    Some(task_worktree.clone()),
                    Some(working_dir),
                    None,
                    cx,
                )
            })
        });
        subagent.read_with(cx, |thread, _| {
            assert_eq!(thread.task_worktree(), Some(task_worktree.as_path()));
            assert_eq!(
                thread.working_dir(),
                None,
                "working_dir must be cleared when a task worktree pins the root"
            );
        });
    }

    fn set_auto_compact_settings(cx: &mut App, auto_compact: agent_settings::AutoCompactSettings) {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.auto_compact = auto_compact;
        AgentSettings::override_global(settings, cx);
    }

    fn set_registry_compaction_model(cx: &mut App, model: Option<LanguageModel>) {
        LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            registry.set_compaction_model(model, cx);
        });
    }

    #[test]
    fn test_summary_compaction_renders_for_request_and_markdown() {
        let message = Message::Compaction(CompactionInfo::Summary("Older context".into()));

        assert_eq!(message.role(), Role::User);
        assert_eq!(
            message.to_markdown(),
            "## Context Compaction (Completed)\n\nOlder context\n\n"
        );

        let request_messages = message.to_request();
        assert_eq!(request_messages.len(), 1);
        assert_eq!(request_messages[0].role, Role::User);
        assert!(!request_messages[0].cache);
        assert_eq!(request_messages[0].reasoning_details, None);
        assert_eq!(request_messages[0].content.len(), 1);
        let language_model::MessageContent::Text(text) = &request_messages[0].content[0] else {
            panic!("expected text summary context");
        };
        assert_eq!(
            text.as_str(),
            "The previous conversation was compacted. Use this summary as context:\n\nOlder context"
        );
    }

    #[gpui::test]
    async fn test_to_db_includes_pending_message_and_streaming_key_tracks_it(
        cx: &mut TestAppContext,
    ) {
        let (thread, _, _) = setup_thread_for_test(cx).await;

        let key_before = thread.read_with(cx, |thread, _| thread.streaming_save_key());

        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_pending_1"),
            name: "spawn_agent".into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"label": "Worker", "message": "Do work"}),
            ),
            raw_input: "{\"label\":\"Worker\",\"message\":\"Do work\"}".into(),
            is_input_complete: true,
            thought_signature: None,
        };

        let db_task = thread.update(cx, |thread, cx| {
            let mut pending = AgentMessage::default();
            pending
                .content
                .push(AgentMessageContent::ToolUse(tool_use.clone()));
            thread.pending_message = Some(pending);
            thread.to_db(cx)
        });
        let db_thread = db_task.await;

        // The in-flight tool call must be part of the persisted snapshot, so a
        // crash mid-subagent still leaves the launch record on disk.
        let last = db_thread
            .messages
            .last()
            .expect("pending message must be saved");
        let Message::Agent(agent_message) = last.as_ref() else {
            panic!("expected agent message");
        };
        assert!(agent_message.content.iter().any(|content| matches!(
            content,
            AgentMessageContent::ToolUse(tool_use)
                if tool_use.name.as_ref() == "spawn_agent"
        )));

        // The streaming save key must change when the pending message gains
        // a tool call, so mid-tool saves are not skipped.
        let key_after = thread.read_with(cx, |thread, _| thread.streaming_save_key());
        assert_ne!(key_before, key_after);
    }

    #[gpui::test]
    async fn test_from_db_synthesizes_tool_results_and_restores_task_id(cx: &mut TestAppContext) {
        let (existing_thread, _, _) = setup_thread_for_test(cx).await;
        let (project, project_context, context_server_registry, templates) = existing_thread
            .read_with(cx, |t, _| {
                (
                    t.project().clone(),
                    t.project_context().clone(),
                    t.context_server_registry.clone(),
                    t.templates.clone(),
                )
            });

        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_1"),
            name: "spawn_agent".into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"label": "Worker", "message": "Do work"}),
            ),
            raw_input: "{\"label\":\"Worker\",\"message\":\"Do work\"}".into(),
            is_input_complete: true,
            thought_signature: None,
        };

        let agent_message = AgentMessage {
            content: vec![
                AgentMessageContent::Text("Starting subagent...".into()),
                AgentMessageContent::ToolUse(tool_use.clone()),
            ],
            tool_results: IndexMap::default(),
            reasoning_details: None,
            ..Default::default()
        };

        let db_thread = DbThread {
            title: "Test Thread".into(),
            messages: vec![Arc::new(Message::Agent(agent_message))],
            updated_at: Utc::now(),
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: Default::default(),
            model: None,
            profile: None,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            draft_prompt: None,
            ui_scroll_position: None,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: Default::default(),
            task_id: Some("TASK-11".to_string()),
            goal_id: None,
            working_dir: None,
            effective_repo: None,
        };

        let session_id = acp::SessionId::new(Arc::<str>::from("session-test-from-db"));
        let thread = cx.update(|cx| {
            cx.new(|cx| {
                Thread::from_db(
                    session_id,
                    db_thread,
                    project,
                    project_context,
                    context_server_registry,
                    templates,
                    cx,
                )
            })
        });

        thread.read_with(cx, |t, _| {
            assert_eq!(t.task_id(), Some("TASK-11"));
            assert_eq!(t.messages.len(), 1);
            let Message::Agent(msg) = t.messages[0].as_ref() else {
                panic!("expected AgentMessage");
            };
            assert!(msg.tool_results.contains_key(&tool_use.id));
            let result = &msg.tool_results[&tool_use.id];
            assert!(result.is_error);
            assert_eq!(
                result.content,
                vec![LanguageModelToolResultContent::Text(
                    "Tool execution interrupted by application shutdown".into()
                )]
            );

            // Verify to_request preserves ToolUse and includes the tool result
            let requests = msg.to_request();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].role, Role::Assistant);
            assert!(requests[0].content.iter().any(|c| match c {
                language_model::MessageContent::ToolUse(u) => u.id == tool_use.id,
                _ => false,
            }));
            assert_eq!(requests[1].role, Role::User);
            assert!(requests[1].content.iter().any(|c| match c {
                language_model::MessageContent::ToolResult(r) => r.tool_use_id == tool_use.id,
                _ => false,
            }));
        });
    }

    #[gpui::test]
    async fn test_worktree_root_path_prefers_working_dir_without_task_worktree(
        cx: &mut TestAppContext,
    ) {
        let (thread, _, _) = setup_thread_for_test(cx).await;
        let working_dir = PathBuf::from("/repo/sub-project");

        thread.update(cx, |thread, _cx| {
            thread.set_task_worktree(None);
            thread.set_working_dir(Some(working_dir.clone()));
        });

        let root_path = thread.read_with(cx, |thread, cx| thread.worktree_root_path(cx));
        assert_eq!(root_path.as_deref(), Some(working_dir.as_path()));

        // A task worktree still takes precedence over the working dir.
        let task_worktree = PathBuf::from("/repo/worktrees/agent-task-TASK-1");
        thread.update(cx, |thread, _cx| {
            thread.set_task_worktree(Some(task_worktree.clone()));
        });
        let root_path = thread.read_with(cx, |thread, cx| thread.worktree_root_path(cx));
        assert_eq!(root_path.as_deref(), Some(task_worktree.as_path()));
    }

    #[test]
    fn test_agent_message_to_request_defense_in_depth_synthesizes_missing_tool_result() {
        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_orphan"),
            name: "spawn_agent".into(),
            input: language_model::LanguageModelToolUseInput::Json(
                json!({"label": "Worker", "message": "Do work"}),
            ),
            raw_input: "{\"label\":\"Worker\",\"message\":\"Do work\"}".into(),
            is_input_complete: true,
            thought_signature: None,
        };

        let agent_message = AgentMessage {
            content: vec![AgentMessageContent::ToolUse(tool_use.clone())],
            tool_results: IndexMap::default(),
            reasoning_details: None,
            ..Default::default()
        };

        let requests = agent_message.to_request();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].role, Role::Assistant);
        assert!(requests[0].content.iter().any(|c| match c {
            language_model::MessageContent::ToolUse(u) => u.id == tool_use.id,
            _ => false,
        }));
        assert_eq!(requests[1].role, Role::User);
        assert!(requests[1].content.iter().any(|c| match c {
            language_model::MessageContent::ToolResult(r) => {
                r.tool_use_id == tool_use.id
                    && r.is_error
                    && r.content
                        == vec![LanguageModelToolResultContent::Text(
                            "Tool execution interrupted by application shutdown".into(),
                        )]
            }
            _ => false,
        }));
    }

    #[test]
    fn test_thread_tool_interception_for_tasks_and_goals() {
        // 1. Goal update with completed status
        let goal_completed_input = json!({
            "goal_id": "GOAL-100",
            "status": "completed",
        });
        assert_eq!(
            Thread::extract_completed_goal_id("goal_update", &goal_completed_input),
            Some("GOAL-100".to_string())
        );
        assert_eq!(
            Thread::extract_completed_goal_id("mcp__taskgraph__goal_update", &goal_completed_input),
            Some("GOAL-100".to_string())
        );

        // Case insensitivity and "id" alias
        let goal_upper_input = json!({
            "id": "GOAL-200",
            "status": "COMPLETED",
        });
        assert_eq!(
            Thread::extract_completed_goal_id("goal_update", &goal_upper_input),
            Some("GOAL-200".to_string())
        );

        // Non-completed status ignored
        let goal_running_input = json!({
            "goal_id": "GOAL-300",
            "status": "running",
        });
        assert_eq!(
            Thread::extract_completed_goal_id("goal_update", &goal_running_input),
            None
        );

        // Other tool names ignored
        assert_eq!(
            Thread::extract_completed_goal_id("other_tool", &goal_completed_input),
            None
        );

        // 2. Terminal task complete / fail / cancel
        let task_input = json!({
            "task_id": "TASK-100",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_complete", &task_input, None),
            Some("TASK-100".to_string())
        );
        assert_eq!(
            Thread::extract_terminal_task_id("task_fail", &task_input, None),
            Some("TASK-100".to_string())
        );
        assert_eq!(
            Thread::extract_terminal_task_id("task_cancel", &task_input, None),
            Some("TASK-100".to_string())
        );
        // Fallback to thread_task_id
        let empty_input = json!({});
        assert_eq!(
            Thread::extract_terminal_task_id("task_complete", &empty_input, Some("FALLBACK-TASK")),
            Some("FALLBACK-TASK".to_string())
        );
        // Non-terminal tool ignored
        assert_eq!(
            Thread::extract_terminal_task_id("some_other_tool", &task_input, None),
            None
        );

        // 3. Task update with terminal vs non-terminal status
        let task_update_completed = json!({
            "task_id": "TASK-200",
            "status": "completed",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_update", &task_update_completed, None),
            Some("TASK-200".to_string())
        );

        let mcp_task_update_completed = json!({
            "id": "TASK-200",
            "status": "Completed",
        });
        assert_eq!(
            Thread::extract_terminal_task_id(
                "mcp__taskgraph__task_update",
                &mcp_task_update_completed,
                None
            ),
            Some("TASK-200".to_string())
        );

        let task_update_failed = json!({
            "task_id": "TASK-200",
            "status": "failed",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_update", &task_update_failed, None),
            Some("TASK-200".to_string())
        );

        let task_update_cancelled = json!({
            "task_id": "TASK-200",
            "status": "cancelled",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_update", &task_update_cancelled, None),
            Some("TASK-200".to_string())
        );

        let task_update_running = json!({
            "task_id": "TASK-200",
            "status": "running",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_update", &task_update_running, None),
            None
        );

        let task_update_no_status = json!({
            "task_id": "TASK-200",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("task_update", &task_update_no_status, None),
            None
        );

        let other_tool_with_completed = json!({
            "task_id": "TASK-200",
            "status": "completed",
        });
        assert_eq!(
            Thread::extract_terminal_task_id("other_tool", &other_tool_with_completed, None),
            None
        );

        let task_update_fallback = json!({
            "status": "completed",
        });
        assert_eq!(
            Thread::extract_terminal_task_id(
                "task_update",
                &task_update_fallback,
                Some("FALLBACK-TASK")
            ),
            Some("FALLBACK-TASK".to_string())
        );
    }

    #[test]
    fn test_is_mutating_task_or_goal_tool() {
        // Bare mutating tools
        assert!(Thread::is_mutating_task_or_goal_tool("task_create"));
        assert!(Thread::is_mutating_task_or_goal_tool("task_update"));
        assert!(Thread::is_mutating_task_or_goal_tool("task_complete"));
        assert!(Thread::is_mutating_task_or_goal_tool("task_fail"));
        assert!(Thread::is_mutating_task_or_goal_tool("task_cancel"));
        assert!(Thread::is_mutating_task_or_goal_tool("task_delete"));
        assert!(Thread::is_mutating_task_or_goal_tool("goal_create"));
        assert!(Thread::is_mutating_task_or_goal_tool("goal_update"));
        assert!(Thread::is_mutating_task_or_goal_tool("goal_complete"));
        assert!(Thread::is_mutating_task_or_goal_tool("goal_delete"));

        // Prefixed MCP tool names
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_create"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_update"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_complete"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_fail"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_cancel"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_delete"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__custom_server__goal_create"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__custom_server__goal_update"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__custom_server__goal_complete"
        ));
        assert!(Thread::is_mutating_task_or_goal_tool(
            "mcp__custom_server__goal_delete"
        ));

        // Non-mutating or unrelated tools
        assert!(!Thread::is_mutating_task_or_goal_tool("task_read"));
        assert!(!Thread::is_mutating_task_or_goal_tool("task_list"));
        assert!(!Thread::is_mutating_task_or_goal_tool("goal_read"));
        assert!(!Thread::is_mutating_task_or_goal_tool("fetch_graph"));
        assert!(!Thread::is_mutating_task_or_goal_tool("terminal"));
        assert!(!Thread::is_mutating_task_or_goal_tool("read_file"));
        assert!(!Thread::is_mutating_task_or_goal_tool("edit_file"));
        assert!(!Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_list"
        ));
        assert!(!Thread::is_mutating_task_or_goal_tool(
            "mcp__taskgraph__task_query"
        ));
    }

    #[test]
    fn test_inject_goal_create_session_id() {
        // Absent session_id
        let mut input = json!({"title": "Create goal"});
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input["session_id"], "session-123");

        // Null session_id
        let mut input = json!({"title": "Create goal", "session_id": null});
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input["session_id"], "session-123");

        // Empty string session_id
        let mut input = json!({"title": "Create goal", "session_id": ""});
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input["session_id"], "session-123");

        // Whitespace string session_id
        let mut input = json!({"title": "Create goal", "session_id": "   "});
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input["session_id"], "session-123");

        // Explicit session_id preserved
        let mut input = json!({"title": "Create goal", "session_id": "existing-session"});
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input["session_id"], "existing-session");

        // MCP prefix
        let mut input = json!({"title": "Create goal"});
        Thread::inject_goal_create_session_id(
            "mcp__taskgraph__goal_create",
            &mut input,
            "session-123",
        );
        assert_eq!(input["session_id"], "session-123");

        // Non-matching tools
        let mut input = json!({"title": "Create task"});
        Thread::inject_goal_create_session_id("task_create", &mut input, "session-123");
        assert_eq!(input.get("session_id"), None);

        let mut input = json!({"title": "Update goal"});
        Thread::inject_goal_create_session_id("goal_update", &mut input, "session-123");
        assert_eq!(input.get("session_id"), None);

        let mut input = json!({"title": "List goals"});
        Thread::inject_goal_create_session_id(
            "mcp__taskgraph__goal_list",
            &mut input,
            "session-123",
        );
        assert_eq!(input.get("session_id"), None);

        // Non-object input is preserved without panicking
        let mut input = json!("not an object");
        Thread::inject_goal_create_session_id("goal_create", &mut input, "session-123");
        assert_eq!(input, json!("not an object"));
    }

    #[gpui::test]
    async fn test_thread_goal_create_execution_receives_injected_session_id(
        cx: &mut TestAppContext,
    ) {
        crate::task_worktree::reset_registry_for_tests();
        crate::agent_task_store::reset_registry_for_tests();
        let (thread, event_stream, _fake) = setup_thread_for_test(cx).await;
        let thread_session_id = thread.read_with(cx, |t, _| t.id().to_string());

        struct MockGoalCreateTool {
            received_inputs: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
        }

        impl AnyAgentTool for MockGoalCreateTool {
            fn name(&self) -> SharedString {
                "mcp__taskgraph__goal_create".into()
            }
            fn description(&self) -> SharedString {
                "Create goal".into()
            }
            fn kind(&self) -> acp::ToolKind {
                acp::ToolKind::Execute
            }
            fn initial_title(&self, _input: serde_json::Value, _cx: &mut App) -> SharedString {
                "Creating goal".into()
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn run(
                self: Arc<Self>,
                input: ToolInput<serde_json::Value>,
                _event_stream: ToolCallEventStream,
                cx: &mut App,
            ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
                let received = self.received_inputs.clone();
                cx.spawn(async move |_cx| {
                    if let Ok(val) = input.recv().await {
                        received.lock().push(val);
                    }
                    Ok(AgentToolOutput {
                        llm_output: vec![LanguageModelToolResultContent::Text(
                            "Goal created".into(),
                        )],
                        raw_output: json!({"status": "created"}),
                    })
                })
            }
            fn replay(
                &self,
                _input: serde_json::Value,
                _output: serde_json::Value,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Result<()> {
                Ok(())
            }
        }

        let received_inputs = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let tool = Arc::new(MockGoalCreateTool {
            received_inputs: received_inputs.clone(),
        });

        let mut tools = BTreeMap::new();
        tools.insert(
            SharedString::from("mcp__taskgraph__goal_create"),
            tool.clone() as Arc<dyn AnyAgentTool>,
        );

        let (cancellation_tx, cancellation_rx) = watch::channel(false);
        let cancellation_tx = Arc::new(parking_lot::Mutex::new(cancellation_tx));
        let (retry_now_tx, _retry_now_rx) = watch::channel(());
        let retry_now_tx = Arc::new(parking_lot::Mutex::new(retry_now_tx));
        let (watchdog_handle, _activity_rx) = WatchdogHandle::new();

        thread.update(cx, |thread, _cx| {
            thread.running_turn = Some(RunningTurn::new(
                thread.id.clone(),
                next_turn_id(),
                event_stream.clone(),
                tools,
                cancellation_tx,
                retry_now_tx,
                Task::ready(()),
                Task::ready(()),
                watchdog_handle,
            ));
        });

        // 1. Tool call without session_id: receives injected thread session_id
        let tool_use_1 = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_goal_create_1"),
            name: "mcp__taskgraph__goal_create".into(),
            raw_input: "{\"title\":\"Build feature\"}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({
                "title": "Build feature"
            })),
            is_input_complete: true,
            thought_signature: None,
        };

        let task_1 = thread.update(cx, |thread, cx| {
            thread.handle_tool_use_event(tool_use_1, &event_stream, cancellation_rx.clone(), cx)
        });

        let task_1 = task_1.expect("expected task from handle_tool_use_event");
        let (_msg_ix, result_1) = task_1.await;
        assert!(!result_1.is_error);

        // 2. Tool call with explicit session_id: preserves explicit session_id
        let tool_use_2 = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_goal_create_2"),
            name: "mcp__taskgraph__goal_create".into(),
            raw_input: "{\"title\":\"Another goal\",\"session_id\":\"explicit-session\"}".into(),
            input: language_model::LanguageModelToolUseInput::Json(json!({
                "title": "Another goal",
                "session_id": "explicit-session"
            })),
            is_input_complete: true,
            thought_signature: None,
        };

        let task_2 = thread.update(cx, |thread, cx| {
            thread.handle_tool_use_event(tool_use_2, &event_stream, cancellation_rx, cx)
        });

        let task_2 = task_2.expect("expected task from handle_tool_use_event");
        let (_msg_ix, result_2) = task_2.await;
        assert!(!result_2.is_error);

        let inputs = received_inputs.lock().clone();
        assert_eq!(inputs.len(), 2);
        assert_eq!(
            inputs[0].get("session_id").and_then(|v| v.as_str()),
            Some(thread_session_id.as_str())
        );
        assert_eq!(
            inputs[0].get("title").and_then(|v| v.as_str()),
            Some("Build feature")
        );
        assert_eq!(
            inputs[1].get("session_id").and_then(|v| v.as_str()),
            Some("explicit-session")
        );
        assert_eq!(
            inputs[1].get("title").and_then(|v| v.as_str()),
            Some("Another goal")
        );
    }

    #[gpui::test]
    async fn test_run_tool_task_complete_interception_commit_error_and_success(
        cx: &mut TestAppContext,
    ) {
        crate::task_worktree::reset_registry_for_tests();
        let (thread, event_stream, _fake) = setup_thread_for_test(cx).await;

        struct MockTaskCompleteTool {
            run_called: Arc<std::sync::atomic::AtomicBool>,
        }

        impl AnyAgentTool for MockTaskCompleteTool {
            fn name(&self) -> SharedString {
                "mcp__taskgraph__task_complete".into()
            }
            fn description(&self) -> SharedString {
                "Complete task".into()
            }
            fn kind(&self) -> acp::ToolKind {
                acp::ToolKind::Execute
            }
            fn initial_title(&self, _input: serde_json::Value, _cx: &mut App) -> SharedString {
                "Completing task".into()
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn run(
                self: Arc<Self>,
                _input: ToolInput<serde_json::Value>,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
                self.run_called
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Task::ready(Ok(AgentToolOutput {
                    llm_output: vec![LanguageModelToolResultContent::Text(
                        "Task successfully completed in TGS".into(),
                    )],
                    raw_output: json!({"status": "completed"}),
                }))
            }
            fn replay(
                &self,
                _input: serde_json::Value,
                _output: serde_json::Value,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Result<()> {
                Ok(())
            }
        }

        let run_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool = Arc::new(MockTaskCompleteTool {
            run_called: run_called.clone(),
        });

        let task_id = crate::AgentTaskId::from("TASK-INTERCEPT-1");
        crate::task_worktree::register_task_worktree(&task_id, PathBuf::from("/root"));
        crate::task_worktree::record_task_worktree_commit_error(
            &task_id,
            "simulated commit error on merge".to_string(),
        );

        let (_tx1, cancellation_rx1) = watch::channel(false);
        let tool_input_1 = ToolInput::ready(json!({"task_id": "TASK-INTERCEPT-1"}));

        // 1. With commit_error: TGS call is NOT blocked! Tool completes and commit error notice is surfaced.
        let run_task = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input_1,
                LanguageModelToolUseId::from("tool_call_1"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some("TASK-INTERCEPT-1".to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx1,
                cx,
            )
        });

        let (_msg_ix, result) = run_task.await;
        assert!(
            !result.is_error,
            "expected tool result to succeed despite commit error"
        );
        assert!(
            run_called.load(std::sync::atomic::Ordering::SeqCst),
            "tool.run must be called even when commit_error is present"
        );
        let output_text = result
            .content
            .iter()
            .find_map(|c| match c {
                LanguageModelToolResultContent::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .expect("expected text output");
        assert!(
            result.content.iter().any(|c| match c {
                LanguageModelToolResultContent::Text(t) => {
                    t.contains("simulated commit error on merge")
                }
                _ => false,
            }),
            "model output must contain the commit error notice: {output_text}"
        );
        assert_eq!(
            crate::task_worktree::task_worktree_commit_error(&task_id),
            Some("simulated commit error on merge".to_string())
        );
        assert!(crate::task_worktree::task_worktree_path_for_id(&task_id).is_some());

        // 2. Clear commit error / successful merge: TGS call passes!
        crate::task_worktree::reset_registry_for_tests();
        crate::task_worktree::register_task_worktree(&task_id, PathBuf::from("/root"));
        run_called.store(false, std::sync::atomic::Ordering::SeqCst);

        let (_tx2, cancellation_rx2) = watch::channel(false);
        let tool_input_2 = ToolInput::ready(json!({"task_id": "TASK-INTERCEPT-1"}));

        let run_task = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input_2,
                LanguageModelToolUseId::from("tool_call_2"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some("TASK-INTERCEPT-1".to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx2,
                cx,
            )
        });

        let (_msg_ix, result) = run_task.await;
        assert!(!result.is_error, "expected tool result to succeed");
        assert!(
            run_called.load(std::sync::atomic::Ordering::SeqCst),
            "tool.run MUST be called on successful merge"
        );

        // 3. With merge conflict: TGS call passes, BUT conflict warning is visible in tool result output!
        crate::task_worktree::reset_registry_for_tests();
        crate::task_worktree::register_task_worktree(&task_id, PathBuf::from("/root"));
        crate::task_worktree::record_task_worktree_merge_conflict(
            &task_id,
            vec!["conflict.txt".to_string()],
        );
        run_called.store(false, std::sync::atomic::Ordering::SeqCst);

        let (_tx3, cancellation_rx3) = watch::channel(false);
        let tool_input_3 = ToolInput::ready(json!({"task_id": "TASK-INTERCEPT-1"}));

        let run_task = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input_3,
                LanguageModelToolUseId::from("tool_call_3"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some("TASK-INTERCEPT-1".to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx3,
                cx,
            )
        });

        let (_msg_ix, result) = run_task.await;
        assert!(
            !result.is_error,
            "tool result should succeed (TGS call not blocked)"
        );
        assert!(
            run_called.load(std::sync::atomic::Ordering::SeqCst),
            "tool.run must be called even with merge conflict"
        );
        let output_text = result
            .content
            .iter()
            .find_map(|c| match c {
                LanguageModelToolResultContent::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .expect("expected text output");
        assert!(
            result.content.iter().any(|c| match c {
                LanguageModelToolResultContent::Text(t) => t.contains("conflict.txt"),
                _ => false,
            }),
            "model output must contain the merge conflict information: {output_text}"
        );
    }

    #[gpui::test]
    async fn test_run_tool_task_complete_interception_publishes_event_to_tgs_and_respects_agent_mode(
        cx: &mut TestAppContext,
    ) {
        crate::task_worktree::reset_registry_for_tests();
        let (thread, event_stream, _fake) = setup_thread_for_test(cx).await;
        let project = thread.read_with(cx, |t, _| t.project().clone());

        let fs = thread.read_with(cx, |t, cx| t.project().read(cx).fs().clone());
        fs.create_dir(std::path::Path::new("/root")).await.unwrap();
        project
            .update(cx, |project, cx| {
                project.create_worktree(std::path::Path::new("/root"), true, cx)
            })
            .await
            .unwrap();

        let server_id_str = project.read_with(cx, |project, cx| {
            agent_settings::AgentSettings::get_for_project(project, cx)
                .task_graph_server_id
                .clone()
        });

        cx.update(|cx| {
            let mut settings = project::project_settings::ProjectSettings::get_global(cx).clone();
            settings.context_servers.insert(
                server_id_str.clone().into(),
                project::project_settings::ContextServerSettings::Stdio {
                    enabled: true,
                    remote: false,
                    command: context_server::ContextServerCommand {
                        path: "mock".into(),
                        args: Vec::new(),
                        env: None,
                        timeout: None,
                        platforms: Default::default(),
                    },
                },
            );
            project::project_settings::ProjectSettings::override_global(settings, cx);
        });

        let (tool_calls_tx, mut tool_calls_rx) = mpsc::unbounded();
        let server_name = server_id_str.clone();
        let fake_transport =
            context_server::test::create_fake_transport(server_id_str.clone(), cx.executor())
                .on_request::<context_server::types::requests::Initialize, _>(move |_params| {
                    let server_name = server_name.clone();
                    async move {
                        context_server::types::InitializeResponse {
                            protocol_version: context_server::types::ProtocolVersion(
                                context_server::types::LATEST_PROTOCOL_VERSION.to_string(),
                            ),
                            server_info: context_server::types::Implementation {
                                name: server_name,
                                title: None,
                                version: "1.0.0".to_string(),
                                description: None,
                            },
                            capabilities: context_server::types::ServerCapabilities {
                                tools: Some(context_server::types::ToolsCapabilities {
                                    list_changed: Some(true),
                                }),
                                ..Default::default()
                            },
                            meta: None,
                        }
                    }
                })
                .on_request::<context_server::types::requests::CallTool, _>(move |params| {
                    let tool_calls_tx = tool_calls_tx.clone();
                    async move {
                        tool_calls_tx.unbounded_send(params).ok();
                        context_server::types::CallToolResponse {
                            content: vec![context_server::types::ToolResponseContent::Text {
                                text: "ok".into(),
                            }],
                            is_error: None,
                            meta: None,
                            structured_content: None,
                        }
                    }
                });

        let context_server_store = project.read_with(cx, |p, _| p.context_server_store());
        context_server_store.update(cx, |store, cx| {
            store.start_server(
                Arc::new(context_server::ContextServer::new(
                    context_server::ContextServerId(server_id_str.into()),
                    Arc::new(fake_transport),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        struct MockTool {
            run_called: Arc<std::sync::atomic::AtomicBool>,
        }
        impl AnyAgentTool for MockTool {
            fn name(&self) -> SharedString {
                "mcp__taskgraph__task_complete".into()
            }
            fn description(&self) -> SharedString {
                "Complete task".into()
            }
            fn kind(&self) -> acp::ToolKind {
                acp::ToolKind::Execute
            }
            fn initial_title(&self, _input: serde_json::Value, _cx: &mut App) -> SharedString {
                "Completing task".into()
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn run(
                self: Arc<Self>,
                _input: ToolInput<serde_json::Value>,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
                self.run_called
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Task::ready(Ok(AgentToolOutput {
                    llm_output: vec![LanguageModelToolResultContent::Text("Done".into())],
                    raw_output: json!({"status": "completed"}),
                }))
            }
            fn replay(
                &self,
                _input: serde_json::Value,
                _output: serde_json::Value,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Result<()> {
                Ok(())
            }
        }

        let run_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool = Arc::new(MockTool {
            run_called: run_called.clone(),
        });

        // 1. Commit failure publishes error event to TGS and does not block tool completion
        let err_task_id = crate::AgentTaskId::from("TASK-FAIL-COMMIT");
        crate::task_worktree::register_task_worktree(&err_task_id, PathBuf::from("/root"));
        crate::task_worktree::record_task_worktree_commit_error(
            &err_task_id,
            "git commit failed: hook rejected".to_string(),
        );

        let (_tx, cancellation_rx) = watch::channel(false);
        let tool_input = ToolInput::ready(json!({"task_id": "TASK-FAIL-COMMIT"}));

        let run_task = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input,
                LanguageModelToolUseId::from("call_1"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some("TASK-FAIL-COMMIT".to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx,
                cx,
            )
        });

        let (_msg_ix, result) = run_task.await;
        assert!(!result.is_error, "task must complete despite commit error");
        assert!(run_called.load(std::sync::atomic::Ordering::SeqCst));

        // Check that TGS received the error event call
        let tgs_call = tool_calls_rx.next().await.expect("expected call to TGS");
        assert_eq!(tgs_call.name, "task_event");
        let tgs_args = tgs_call.arguments.expect("expected args");
        assert_eq!(
            tgs_args.get("task_id").and_then(|v| v.as_str()),
            Some("TASK-FAIL-COMMIT")
        );
        assert_eq!(tgs_args.get("kind").and_then(|v| v.as_str()), Some("error"));
        assert_eq!(
            tgs_args.get("message").and_then(|v| v.as_str()),
            Some("git commit failed: hook rejected")
        );

        // 2. Clean worktree completes silently (no error event sent to TGS)
        run_called.store(false, std::sync::atomic::Ordering::SeqCst);
        let clean_task_id = crate::AgentTaskId::from("TASK-CLEAN");

        let (_tx2, cancellation_rx2) = watch::channel(false);
        let tool_input2 = ToolInput::ready(json!({"task_id": clean_task_id.to_string()}));

        let run_task2 = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input2,
                LanguageModelToolUseId::from("call_2"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some(clean_task_id.to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx2,
                cx,
            )
        });

        let (_msg_ix, result2) = run_task2.await;
        assert!(!result2.is_error, "clean task must complete");
        assert!(run_called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            tool_calls_rx.try_recv().is_err(),
            "no error event should be sent to TGS for clean task"
        );

        // 3. Agent mode: runtime stays silent, no events sent
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.task_lifecycle_mode = agent_settings::TaskLifecycleMode::Agent;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        run_called.store(false, std::sync::atomic::Ordering::SeqCst);
        let agent_task_id = crate::AgentTaskId::from("TASK-AGENT-MODE");
        crate::task_worktree::register_task_worktree(&agent_task_id, PathBuf::from("/root"));
        crate::task_worktree::record_task_worktree_commit_error(
            &agent_task_id,
            "another commit error".to_string(),
        );

        let (_tx3, cancellation_rx3) = watch::channel(false);
        let tool_input3 = ToolInput::ready(json!({"task_id": "TASK-AGENT-MODE"}));

        let run_task3 = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool.clone(),
                tool_input3,
                LanguageModelToolUseId::from("call_3"),
                Arc::from("mcp__taskgraph__task_complete"),
                Some("TASK-AGENT-MODE".to_string()),
                None,
                0,
                &event_stream,
                cancellation_rx3,
                cx,
            )
        });

        let (_msg_ix, result3) = run_task3.await;
        assert!(!result3.is_error, "agent mode task must complete");
        assert!(run_called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            tool_calls_rx.try_recv().is_err(),
            "in agent mode runtime must stay silent: no TGS calls"
        );
    }

    #[gpui::test]
    async fn test_run_tool_mutating_tool_refreshes_project_task_store(cx: &mut TestAppContext) {
        crate::task_worktree::reset_registry_for_tests();
        crate::agent_task_store::reset_registry_for_tests();
        let (thread, event_stream, _fake) = setup_thread_for_test(cx).await;

        struct MockMutatingTool;
        impl AnyAgentTool for MockMutatingTool {
            fn name(&self) -> SharedString {
                "mcp__taskgraph__task_create".into()
            }
            fn description(&self) -> SharedString {
                "Create task".into()
            }
            fn kind(&self) -> acp::ToolKind {
                acp::ToolKind::Execute
            }
            fn initial_title(&self, _input: serde_json::Value, _cx: &mut App) -> SharedString {
                "Creating task".into()
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({})
            }
            fn run(
                self: Arc<Self>,
                _input: ToolInput<serde_json::Value>,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
                Task::ready(Ok(AgentToolOutput {
                    llm_output: vec![LanguageModelToolResultContent::Text("Task created".into())],
                    raw_output: json!({"status": "created"}),
                }))
            }
            fn replay(
                &self,
                _input: serde_json::Value,
                _output: serde_json::Value,
                _event_stream: ToolCallEventStream,
                _cx: &mut App,
            ) -> Result<()> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct TestProvider {
            fetch_count: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl crate::agent_task::AgentTaskProvider for TestProvider {
            fn server_id(&self) -> context_server::ContextServerId {
                context_server::ContextServerId("test".into())
            }

            fn fetch_graph(
                &self,
                _cx: &mut App,
            ) -> Task<Result<crate::agent_task::AgentTaskGraph>> {
                self.fetch_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Task::ready(Ok(crate::agent_task::AgentTaskGraph::default()))
            }

            fn get_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<crate::agent_task::AgentTaskDetail>> {
                Task::ready(Err(anyhow::anyhow!("not implemented")))
            }

            fn complete_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn fail_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _reason: &str,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn archive_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn unarchive_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn delete_task(
                &self,
                _id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<()>> {
                Task::ready(Ok(()))
            }

            fn list_artifacts(
                &self,
                _task_id: &crate::agent_task::AgentTaskId,
                _cx: &mut App,
            ) -> Task<Result<Vec<crate::agent_task::AgentTaskArtifact>>> {
                Task::ready(Ok(vec![]))
            }

            fn get_artifact(
                &self,
                _artifact_id: &str,
                _cx: &mut App,
            ) -> Task<Result<crate::agent_task::AgentTaskArtifact>> {
                Task::ready(Err(anyhow::anyhow!("not implemented")))
            }
        }

        let fetch_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = Arc::new(TestProvider {
            fetch_count: fetch_count.clone(),
        });

        let project = thread.read_with(cx, |t, _| t.project().clone());
        let _store = cx.update(|cx| {
            cx.new(|cx| {
                crate::agent_task_store::AgentTaskStore::new_with_project(
                    provider,
                    Some(project),
                    cx,
                )
            })
        });
        cx.run_until_parked();

        assert_eq!(fetch_count.load(std::sync::atomic::Ordering::SeqCst), 1);

        let tool = Arc::new(MockMutatingTool);
        let (_tx, cancellation_rx) = watch::channel(false);
        let tool_input = ToolInput::ready(json!({"title": "New Task"}));

        let run_task = thread.update(cx, |thread, cx| {
            thread.run_tool(
                tool,
                tool_input,
                LanguageModelToolUseId::from("tool_call_create"),
                Arc::from("mcp__taskgraph__task_create"),
                None,
                None,
                0,
                &event_stream,
                cancellation_rx,
                cx,
            )
        });

        let (_msg_ix, result) = run_task.await;
        assert!(!result.is_error);
        cx.run_until_parked();

        assert_eq!(fetch_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    fn user_text_message(id: ClientUserMessageId, text: &str) -> Arc<Message> {
        Arc::new(Message::User(UserMessage {
            id,
            content: vec![UserMessageContent::Text(text.to_string())].into(),
        }))
    }

    fn agent_text_message(text: &str) -> Arc<Message> {
        Arc::new(Message::Agent(AgentMessage {
            content: vec![AgentMessageContent::Text(text.to_string())],
            ..Default::default()
        }))
    }

    fn summary_compaction(summary: &str) -> Arc<Message> {
        Arc::new(Message::Compaction(CompactionInfo::Summary(summary.into())))
    }

    fn summary_request_text(summary: &str) -> String {
        format!(
            "The previous conversation was compacted. Use this summary as context:\n\n{summary}"
        )
    }

    fn request_texts_after_system(messages: &[LanguageModelRequestMessage]) -> Vec<String> {
        messages
            .iter()
            .skip(1)
            .map(LanguageModelRequestMessage::string_contents)
            .collect()
    }

    fn request_texts(messages: &[LanguageModelRequestMessage]) -> Vec<String> {
        messages
            .iter()
            .map(LanguageModelRequestMessage::string_contents)
            .collect()
    }

    #[test]
    fn test_subagent_partial_output_filters_non_text() {
        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("tool"),
            name: Arc::from("echo"),
            raw_input: "{}".to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_use.id.clone(),
            tool_name: tool_use.name.clone(),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from(
                "tool result",
            ))],
            output: Some(json!("raw tool result")),
        };
        let messages = [
            user_text_message(ClientUserMessageId::new(), "old task"),
            agent_text_message("old output"),
            user_text_message(ClientUserMessageId::new(), "current task"),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![
                    AgentMessageContent::Text("first".to_string()),
                    AgentMessageContent::Thinking {
                        text: "hidden thinking".to_string(),
                        signature: None,
                    },
                    AgentMessageContent::Text(" part".to_string()),
                    AgentMessageContent::RedactedThinking("redacted thinking".to_string()),
                ],
                ..AgentMessage::default()
            })),
            Arc::new(Message::Resume),
            summary_compaction("compaction summary"),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::ToolUse(tool_use)],
                tool_results: IndexMap::from_iter([(tool_result.tool_use_id.clone(), tool_result)]),
                ..AgentMessage::default()
            })),
            agent_text_message(""),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::Thinking {
                    text: "more thinking".to_string(),
                    signature: None,
                }],
                ..AgentMessage::default()
            })),
            agent_text_message("second part"),
        ];
        let pending_message = AgentMessage {
            content: vec![
                AgentMessageContent::Text("pending".to_string()),
                AgentMessageContent::Thinking {
                    text: "pending thinking".to_string(),
                    signature: None,
                },
                AgentMessageContent::Text(" part".to_string()),
            ],
            ..AgentMessage::default()
        };

        assert_eq!(
            subagent_partial_output_from_messages(&messages, Some(&pending_message)),
            "first part\n\nsecond part\n\npending part"
        );
        assert_eq!(subagent_partial_output_from_messages(&[], None), "");
        assert_eq!(
            subagent_partial_output_from_messages(&[], Some(&pending_message)),
            ""
        );
        let mut messages = messages.to_vec();
        messages.push(user_text_message(ClientUserMessageId::new(), "next task"));
        assert_eq!(subagent_partial_output_from_messages(&messages, None), "");
    }

    #[test]
    fn test_subagent_partial_output_excludes_continuation_failure() {
        let messages = [
            user_text_message(ClientUserMessageId::new(), "task"),
            agent_text_message("partial output"),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![AgentMessageContent::Text(
                    "Error: continuation failed".to_string(),
                )],
                is_continuation_failure: true,
                ..AgentMessage::default()
            })),
        ];

        assert_eq!(
            subagent_partial_output_from_messages(&messages, None),
            "partial output"
        );
    }

    #[test]
    fn test_subagent_partial_output_bounds_messages_and_unicode_characters() {
        let first = "🦀".repeat(4096);
        let second_prefix = "🚀".repeat(2048);
        let second_suffix = "🦀".repeat(2048);
        let third_prefix = "🌍".repeat(4095);
        let messages = [
            user_text_message(ClientUserMessageId::new(), "current task"),
            agent_text_message("discarded message"),
            agent_text_message(&format!("discarded prefix{first}")),
            Arc::new(Message::Agent(AgentMessage {
                content: vec![
                    AgentMessageContent::Text(format!("discarded prefix{second_prefix}")),
                    AgentMessageContent::Thinking {
                        text: "hidden thinking".to_string(),
                        signature: None,
                    },
                    AgentMessageContent::Text(second_suffix.clone()),
                ],
                ..AgentMessage::default()
            })),
        ];
        let pending_message = AgentMessage {
            content: vec![
                AgentMessageContent::Text(format!("discarded prefix{third_prefix}")),
                AgentMessageContent::Thinking {
                    text: "pending thinking".to_string(),
                    signature: None,
                },
                AgentMessageContent::Text("🦀".to_string()),
            ],
            ..AgentMessage::default()
        };

        let output = subagent_partial_output_from_messages(&messages, Some(&pending_message));
        assert_eq!(
            output,
            format!("{first}\n\n{second_prefix}{second_suffix}\n\n{third_prefix}🦀")
        );
        assert_eq!(output.chars().count(), 12_292);
        assert_eq!(output.len(), 49_156);
    }

    #[gpui::test]
    async fn test_thread_summary_request_uses_compacted_history(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_id = thread.read_with(cx, |thread, _| thread.id().to_string());
        let summary_model = fake.model("summary");

        let summary_task = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_summarization_model(Some(summary_model.clone()), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                thread.messages.push(summary_compaction("first summary"));
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "between user",
                ));
                thread
                    .messages
                    .push(agent_text_message("between assistant"));
                thread.messages.push(summary_compaction("latest summary"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "after user"));
                thread.messages.push(agent_text_message("after assistant"));

                thread.summary(cx)
            })
        });
        cx.run_until_parked();

        let summary_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            summary_request.thread_id.as_deref(),
            Some(thread_id.as_str())
        );
        assert_eq!(
            summary_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        assert_eq!(
            request_texts(&summary_request.messages),
            vec![
                "old user".to_string(),
                "between user".to_string(),
                summary_request_text("latest summary"),
                "after user".to_string(),
                "after assistant".to_string(),
                SUMMARIZE_THREAD_DETAILED_PROMPT.to_string(),
            ]
        );

        fake.send_text(&summary_model, &summary_request, "thread summary");
        fake.end_stream(&summary_model, &summary_request);
        assert_eq!(summary_task.await.as_deref(), Some("thread summary"));
    }

    #[test]
    fn test_thread_title_request_uses_compacted_history() {
        let messages = vec![
            user_text_message(ClientUserMessageId::new(), "old user"),
            agent_text_message("old assistant"),
            summary_compaction("first summary"),
            user_text_message(ClientUserMessageId::new(), "between user"),
            agent_text_message("between assistant"),
            summary_compaction("latest summary"),
            user_text_message(ClientUserMessageId::new(), "after user"),
            agent_text_message("after assistant"),
        ];

        let request = build_thread_title_request(
            &acp_v2::SessionId::new("thread-id"),
            &messages,
            Some(0.2),
            None,
        );

        assert_eq!(request.thread_id.as_deref(), Some("thread-id"));
        assert_eq!(request.intent, Some(CompletionIntent::ThreadSummarization));
        assert_eq!(request.temperature, Some(0.2));
        assert_eq!(
            request_texts(&request.messages),
            vec![
                "old user".to_string(),
                "between user".to_string(),
                summary_request_text("latest summary"),
                "after user".to_string(),
                "after assistant".to_string(),
                SUMMARIZE_THREAD_PROMPT.to_string(),
            ]
        );
    }

    #[test]
    fn test_thread_title_request_custom_prompt() {
        let messages = [user_text_message(ClientUserMessageId::new(), "hello")];

        // A resolved custom prompt (from a template file) is used verbatim.
        let with_custom_prompt = build_thread_title_request(
            &acp::SessionId::new("thread-id"),
            &messages,
            None,
            Some("Use French"),
        );
        assert_eq!(
            request_texts(&with_custom_prompt.messages).last(),
            Some(&"Use French".to_string())
        );

        let without_prompt =
            build_thread_title_request(&acp::SessionId::new("thread-id"), &messages, None, None);
        assert_eq!(
            request_texts(&without_prompt.messages).last(),
            Some(&SUMMARIZE_THREAD_PROMPT.to_string())
        );

        // A blank prompt is treated as absent.
        let blank_prompt = build_thread_title_request(
            &acp::SessionId::new("thread-id"),
            &messages,
            None,
            Some("   "),
        );
        assert_eq!(
            request_texts(&blank_prompt.messages).last(),
            Some(&SUMMARIZE_THREAD_PROMPT.to_string())
        );
    }

    #[gpui::test]
    async fn test_compaction_threshold_uses_percentage_setting(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "below limit"));
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 899_999,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 900_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(1));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_accounts_for_max_output_tokens(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| model.max_output_tokens = Some(32_000));
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "near input limit",
                ));
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 871_199,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 871_200,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(1));

                set_auto_compact_settings(
                    cx,
                    agent_settings::AutoCompactSettings {
                        enabled: true,
                        threshold: AutoCompactThreshold::TokensRemaining(20_000),
                    },
                );
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 948_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 948_001,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(1));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_independent_input_limit(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            model.max_token_count = 200_000;
            model.max_input_tokens = 90_000;
            model.max_output_tokens = Some(16_384);
        });
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: AutoCompactThreshold::Percentage(0.9),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "near the independent input limit",
                ));
                for (input_tokens, expected_target) in [(80_999, None), (81_000, Some(1))] {
                    thread.request_token_usage.insert(
                        user_message_id.clone(),
                        language_model::TokenUsage {
                            input_tokens,
                            ..Default::default()
                        },
                    );

                    assert_eq!(thread.compaction_message_target_ix(cx), expected_target);
                    assert_eq!(thread.input_token_capacity(), Some(90_000));
                    assert_eq!(thread.latest_token_usage().unwrap().max_tokens, 200_000);
                }
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_enabled_setting(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: false,
                    threshold: AutoCompactThreshold::Percentage(0.9),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "near limit"));
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 960_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_threshold_respects_token_settings(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: AutoCompactThreshold::TokensUsed(100_000),
                },
            );
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    user_message_id.clone(),
                    "fixed token limit",
                ));
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 99_999,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 100_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(1));

                set_auto_compact_settings(
                    cx,
                    agent_settings::AutoCompactSettings {
                        enabled: true,
                        threshold: AutoCompactThreshold::TokensRemaining(20_000),
                    },
                );
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 980_000,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);

                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 980_001,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), Some(1));
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_unavailable_for_small_context_window(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        // A context window below the minimum disables auto-compaction.
        let model = fake.update_model("fake", |model| {
            model.max_token_count = MIN_COMPACTION_CONTEXT_WINDOW - 1;
            model.max_input_tokens = MIN_COMPACTION_CONTEXT_WINDOW - 1;
        });
        let user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "near limit"));
                thread.request_token_usage.insert(
                    user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: u64::MAX,
                        ..Default::default()
                    },
                );

                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_inserts_before_new_user_and_requests_compacted_window(
        cx: &mut TestAppContext,
    ) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let old_user_message_id = ClientUserMessageId::new();
        let new_user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                thread.request_token_usage.insert(
                    old_user_message_id.clone(),
                    language_model::TokenUsage {
                        input_tokens: 960_000,
                        ..Default::default()
                    },
                );
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(new_user_message_id, vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        let compaction_texts = request_texts_after_system(&compaction_request.messages);
        assert_eq!(compaction_texts.len(), 3);
        assert_eq!(compaction_texts[0], "old user");
        assert_eq!(compaction_texts[1], "old assistant");
        assert_eq!(compaction_texts[2], COMPACTION_PROMPT);

        fake.send_text(&model, &compaction_request, "compacted old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        let final_request = fake.pending_completions().pop().unwrap();
        assert_eq!(final_request.intent, Some(CompletionIntent::UserPrompt));
        assert_eq!(
            request_texts_after_system(&final_request.messages),
            vec![
                "old user".to_string(),
                summary_request_text("compacted old context"),
                "new prompt".to_string(),
            ]
        );

        fake.send_text(&model, &final_request, "answer");
        fake.end_stream(&model, &final_request);
        cx.run_until_parked();

        cx.update(|cx| {
            thread.read_with(cx, |thread, _cx| {
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
                assert!(matches!(
                    &*thread.messages[2],
                    Message::Compaction(CompactionInfo::Summary(summary)) if summary.as_ref() == "compacted old context"
                ));
                assert!(matches!(&*thread.messages[3], Message::User(_)));
            });
        });
    }

    #[gpui::test]
    async fn test_manual_compact_forces_summary(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        // A context window below the minimum and no recorded token usage would
        // both disable *automatic* compaction. Manual compaction forces it anyway.
        let model = fake.update_model("fake", |model| {
            model.max_token_count = MIN_COMPACTION_CONTEXT_WINDOW - 1;
            model.max_input_tokens = MIN_COMPACTION_CONTEXT_WINDOW - 1;
        });
        let user_message_id = ClientUserMessageId::new();
        let compact_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                // Auto-compaction would be a no-op here.
                assert_eq!(thread.compaction_message_target_ix(cx), None);
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(compact_message_id.clone(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        let compaction_texts = request_texts_after_system(&compaction_request.messages);
        assert_eq!(compaction_texts.len(), 3);
        assert_eq!(compaction_texts[0], "old user");
        assert_eq!(compaction_texts[1], "old assistant");
        assert_eq!(compaction_texts[2], COMPACTION_PROMPT);

        fake.send_text(&model, &compaction_request, "summary of old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        // The compaction summary is appended after a zero-content user message
        // marker, and no follow-up model turn is requested — `/compact` only
        // compacts.
        assert!(fake.pending_completions().is_empty());
        cx.update(|cx| {
            thread.read_with(cx, |thread, _cx| {
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
                assert!(matches!(
                    &*thread.messages[2],
                    Message::User(UserMessage { id, content }) if id == &compact_message_id && content.is_empty()
                ));
                assert!(matches!(
                    &*thread.messages[3],
                    Message::Compaction(CompactionInfo::Summary(summary)) if summary.as_ref() == "summary of old context"
                ));
                // Re-running `/compact` with nothing new to summarize is a
                // no-op: the thread already ends in a compaction.
                assert_eq!(thread.forced_compaction_target_ix(), None);
            });

            thread
                .update(cx, |thread, cx| thread.truncate(compact_message_id.clone(), cx))
                .unwrap();

            thread.read_with(cx, |thread, _cx| {
                assert_eq!(thread.messages.len(), 2);
                assert!(matches!(&*thread.messages[0], Message::User(_)));
                assert!(matches!(&*thread.messages[1], Message::Agent(_)));
            });
        });
    }

    /// Cancelling an in-flight manual compaction must not leave the zero-content
    /// rewind marker (or a partial summary) dangling at the end of the thread.
    #[gpui::test]
    async fn test_manual_compact_cancelled_leaves_no_marker(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();
        // The compaction request is in flight but hasn't streamed a summary.
        assert_eq!(fake.pending_completions().len(), 1);

        cx.update(|cx| thread.update(cx, |thread, cx| thread.cancel(cx)))
            .await;
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.messages.len(), 2);
            assert!(matches!(&*thread.messages[0], Message::User(_)));
            assert!(matches!(&*thread.messages[1], Message::Agent(_)));
        });
    }

    /// A failed compaction (here, an empty summary) reports an error and leaves
    /// the thread untouched — no marker, no compaction.
    #[gpui::test]
    async fn test_manual_compact_empty_summary_leaves_no_marker(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
        });

        let mut events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let request = fake.pending_completions().pop().unwrap();
        // End the stream without emitting any summary text.
        fake.end_stream(&model, &request);
        cx.run_until_parked();

        // An error is surfaced, and the thread is left exactly as it was. The
        // compaction task drops the event stream after failing, so the channel
        // closes and this drain terminates.
        let mut saw_error = false;
        while let Some(event) = events.next().await {
            if event.is_err() {
                saw_error = true;
            }
        }
        assert!(saw_error, "expected an error event for the empty summary");
        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.messages.len(), 2);
            assert!(matches!(&*thread.messages[0], Message::User(_)));
            assert!(matches!(&*thread.messages[1], Message::Agent(_)));
        });
    }

    /// `/compact` on an empty thread (nothing to summarize) is a no-op: it
    /// issues no model request and adds no marker.
    #[gpui::test]
    async fn test_manual_compact_noop_on_empty_thread(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        cx.update(|cx| thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx)));

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert!(fake.pending_completions().is_empty());
        thread.read_with(cx, |thread, _cx| {
            assert!(thread.messages.is_empty());
        });
    }

    /// The zero-content marker replays as an empty user message, which the UI
    /// drops (it renders content blocks, of which there are none), so reloading
    /// a compacted thread doesn't surface an empty `/compact` bubble.
    #[gpui::test]
    async fn test_manual_compact_marker_replays_as_empty_user_message(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let marker_id = ClientUserMessageId::new();

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "before"));
                thread.messages.push(agent_text_message("answer"));
                thread.messages.push(Arc::new(Message::User(UserMessage {
                    id: marker_id.clone(),
                    content: Arc::from([]),
                })));
                thread.messages.push(summary_compaction("summary"));
                thread.replay(cx)
            })
        });

        // Skip the leading "before"/"answer" replay events.
        let _ = replay_events.next().await;
        let _ = replay_events.next().await;

        let event = replay_events.next().await;
        match event {
            Some(Ok(ThreadEvent::UserMessage(message))) => {
                assert_eq!(message.id, marker_id);
                assert!(
                    message.content.is_empty(),
                    "marker should replay with no content so the UI renders nothing"
                );
            }
            _ => panic!("expected the marker to replay as a user message, got {event:?}"),
        }

        let event = replay_events.next().await;
        assert!(
            matches!(&event, Some(Ok(ThreadEvent::ContextCompaction(_)))),
            "expected the compaction to replay after the marker, got {event:?}"
        );
    }

    /// When `agent.compaction_model` is configured, manual `/compact` streams
    /// to the configured model rather than the thread's primary model.
    #[gpui::test]
    async fn test_compaction_uses_configured_compaction_model(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");
        let compaction_model = fake.model("compaction");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
            let compaction_model = compaction_model.clone();
            set_registry_compaction_model(cx, Some(compaction_model));
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            fake.pending_completions_for(&thread_model).len(),
            0,
            "thread's primary model should not have been used for compaction"
        );
        let request = fake
            .pending_completions_for(&compaction_model)
            .pop()
            .expect("compaction model should have received the request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        thread.read_with(cx, |thread, _cx| {
            let telemetry = thread
                .pending_compaction_telemetry
                .as_ref()
                .expect("pending telemetry");
            assert_eq!(telemetry.model, compaction_model.telemetry_id());
        });

        fake.send_text(&compaction_model, &request, "summary");
        fake.end_stream(&compaction_model, &request);
        cx.run_until_parked();
    }

    /// When `agent.compaction_model` is configured but doesn't resolve (e.g.
    /// the provider isn't registered), manual `/compact` falls back to the
    /// thread's primary model and the telemetry reflects the actual stream
    /// model — not the one the user tried to configure.
    #[gpui::test]
    async fn test_compaction_falls_back_when_compaction_model_unavailable(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
            });
            // Settings say "configured"; registry says "couldn't resolve".
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.compaction_model = Some(LanguageModelSelection {
                provider: LanguageModelProviderSetting("missing".into()),
                model: "missing-model".into(),
                enable_thinking: false,
                effort: None,
                speed: None,
            });
            AgentSettings::override_global(settings, cx);
            set_registry_compaction_model(cx, None);
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.compact(ClientUserMessageId::new(), cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let request = fake
            .pending_completions_for(&thread_model)
            .pop()
            .expect("thread model should have received the fallback request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        thread.read_with(cx, |thread, _cx| {
            let telemetry = thread
                .pending_compaction_telemetry
                .as_ref()
                .expect("pending telemetry");
            assert_eq!(telemetry.model, thread_model.telemetry_id());
        });

        fake.send_text(&thread_model, &request, "summary");
        fake.end_stream(&thread_model, &request);
        cx.run_until_parked();
    }

    /// Auto-compaction triggered by the threshold also honors
    /// `agent.compaction_model`.
    #[gpui::test]
    async fn test_auto_compaction_uses_compaction_model(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let thread_model = fake.model("fake");
        let compaction_model = fake.model("compaction");
        let old_user_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(thread_model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                thread.request_token_usage.insert(
                    old_user_message_id.clone(),
                    TokenUsage {
                        input_tokens: u64::MAX,
                        ..Default::default()
                    },
                );
            });
            set_auto_compact_settings(
                cx,
                agent_settings::AutoCompactSettings {
                    enabled: true,
                    threshold: agent_settings::AutoCompactThreshold::Percentage(0.5),
                },
            );
            let compaction_model = compaction_model.clone();
            set_registry_compaction_model(cx, Some(compaction_model));
        });

        // The auto-compact gate fires inside `run_turn` when we kick off a
        // new user message. Drive a `send` so `perform_compaction_if_needed`
        // runs.
        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(ClientUserMessageId::new(), vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(fake.pending_completions_for(&thread_model).len(), 0);
        let request = fake
            .pending_completions_for(&compaction_model)
            .pop()
            .expect("compaction model should have received the auto-compaction request");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        fake.send_text(&compaction_model, &request, "summary");
        fake.end_stream(&compaction_model, &request);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_compaction_usage_counts_toward_cumulative_usage(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let old_user_message_id = ClientUserMessageId::new();
        let new_user_message_id = ClientUserMessageId::new();
        let prior_usage = TokenUsage {
            input_tokens: 960_000,
            output_tokens: 25,
            ..Default::default()
        };
        let compaction_usage = TokenUsage {
            input_tokens: 40,
            output_tokens: 9,
            cache_creation_input_tokens: 2,
            cache_read_input_tokens: 3,
        };
        let final_usage = TokenUsage {
            input_tokens: 500,
            output_tokens: 50,
            ..Default::default()
        };

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(old_user_message_id.clone(), "old user"));
                thread.messages.push(agent_text_message("old assistant"));
                thread
                    .request_token_usage
                    .insert(old_user_message_id.clone(), prior_usage);
                thread.cumulative_token_usage = prior_usage;
                thread.current_request_token_usage = prior_usage;
            });
        });

        let _events = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    thread.send(new_user_message_id.clone(), vec!["new prompt"], cx)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let compaction_request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );

        fake.send_event(
            &model,
            &compaction_request,
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 40,
                output_tokens: 4,
                ..Default::default()
            }),
        );
        fake.send_event(
            &model,
            &compaction_request,
            LanguageModelCompletionEvent::UsageUpdate(compaction_usage),
        );
        fake.send_text(&model, &compaction_request, "compacted old context");
        fake.end_stream(&model, &compaction_request);
        cx.run_until_parked();

        let expected_after_compaction = prior_usage + compaction_usage;
        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.cumulative_token_usage(), expected_after_compaction);
            assert!(
                !thread
                    .request_token_usage
                    .contains_key(&new_user_message_id)
            );
        });

        let final_request = fake.pending_completions().pop().unwrap();
        assert_eq!(final_request.intent, Some(CompletionIntent::UserPrompt));

        fake.send_event(
            &model,
            &final_request,
            LanguageModelCompletionEvent::UsageUpdate(final_usage),
        );
        fake.end_stream(&model, &final_request);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(
                thread.cumulative_token_usage(),
                expected_after_compaction + final_usage
            );
            assert_eq!(
                thread.request_token_usage.get(&new_user_message_id),
                Some(&final_usage)
            );
        });
    }

    #[gpui::test]
    async fn test_replay_emits_context_compaction(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let user_message_id = ClientUserMessageId::new();

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .messages
                    .push(user_text_message(user_message_id.clone(), "before"));
                thread.messages.push(summary_compaction("summary"));
                thread.messages.push(agent_text_message("after"));

                thread.replay(cx)
            })
        });

        let event = replay_events.next().await;
        assert!(
            matches!(
                &event,
                Some(Ok(ThreadEvent::UserMessage(UserMessage { id, .. }))) if id == &user_message_id
            ),
            "expected replayed user message, got {event:?}"
        );

        let event = replay_events.next().await;
        let compaction_id = match &event {
            Some(Ok(ThreadEvent::ContextCompaction(compaction))) => compaction.id.clone(),
            _ => panic!("expected context compaction event, got {event:?}"),
        };

        let event = replay_events.next().await;
        assert!(
            matches!(
                &event,
                Some(Ok(ThreadEvent::ContextCompactionUpdate(update)))
                    if update.id == compaction_id && update.summary_delta == "summary"
            ),
            "expected context compaction summary event, got {event:?}"
        );

        let event = replay_events.next().await;
        assert!(
            matches!(&event, Some(Ok(ThreadEvent::AgentText(text))) if text == "after"),
            "expected replayed agent text, got {event:?}"
        );
    }

    #[gpui::test]
    async fn test_native_compaction_boundary(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;

        let request_messages = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "before native",
                ));
                thread.messages.push(Arc::new(Message::Compaction(
                    CompactionInfo::ProviderNative {
                        provider: LanguageModelProviderId::from("openai".to_string()),
                        items: vec![json!({"type": "compaction"})],
                    },
                )));
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "after native",
                ));

                thread.build_request_messages(Vec::new(), cx)
            })
        });

        assert_eq!(
            request_texts_after_system(&request_messages),
            vec!["after native".to_string()]
        );
    }

    #[gpui::test]
    async fn test_retained_users_truncate_oldest(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;
        let mut long_text = "START".to_string();
        long_text.push_str(&"x".repeat(COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET));
        long_text.push_str("END");

        let request_messages = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "dropped older user",
                ));
                thread
                    .messages
                    .push(agent_text_message("dropped assistant"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), &long_text));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "new"));
                thread.messages.push(summary_compaction("summary context"));
                thread.messages.push(agent_text_message("after assistant"));
                thread
                    .messages
                    .push(user_text_message(ClientUserMessageId::new(), "after user"));

                thread.build_request_messages(Vec::new(), cx)
            })
        });

        let request_texts = request_texts_after_system(&request_messages);
        assert_eq!(request_texts.len(), 5);
        assert_eq!(
            request_texts[0],
            format!(
                "START{}",
                "x".repeat(
                    COMPACTION_RETAINED_USER_MESSAGES_BYTE_BUDGET - "START".len() - "new".len()
                )
            )
        );
        assert_eq!(request_texts[1], "new");
        assert_eq!(request_texts[2], summary_request_text("summary context"));
        assert_eq!(request_texts[3], "after assistant");
        assert_eq!(request_texts[4], "after user");
        assert!(request_texts.iter().all(
            |text| !text.contains("dropped older user") && !text.contains("dropped assistant")
        ));
    }

    #[test]
    fn test_truncate_text_utf8_boundary() {
        let message = LanguageModelRequestMessage {
            role: Role::User,
            content: vec![MessageContent::Text("hello 👋 world".to_string())],
            cache: false,
            reasoning_details: None,
        };

        let truncated = truncate_user_message_to_byte_budget(message, 8).unwrap();
        assert_eq!(
            truncated.content,
            vec![MessageContent::Text("hello ".to_string())]
        );
    }

    #[test]
    fn test_truncate_keeps_fitting_images() {
        let image = LanguageModelImage {
            source: "image".into(),
        };
        let message = LanguageModelRequestMessage {
            role: Role::User,
            content: vec![
                MessageContent::Text("abc".to_string()),
                MessageContent::Image(image.clone()),
            ],
            cache: false,
            reasoning_details: None,
        };

        let truncated = truncate_user_message_to_byte_budget(message, 8).unwrap();
        assert_eq!(
            truncated.content,
            vec![
                MessageContent::Text("abc".to_string()),
                MessageContent::Image(image),
            ]
        );
    }

    #[gpui::test]
    async fn test_compaction_request_truncates_oversized_tool_results(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            model.max_token_count = 5000;
            model.max_input_tokens = 5000;
            model.max_output_tokens = Some(200);
        });

        let tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("tool-fetch"),
            name: Arc::from("fetch"),
            raw_input: "{}".to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        };
        let large_tool_result_content = "X".repeat(20_000);
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_use.id.clone(),
            tool_name: tool_use.name.clone(),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from(
                large_tool_result_content,
            ))],
            output: None,
        };
        let mut tool_results = collections::IndexMap::default();
        tool_results.insert(tool_use.id.clone(), tool_result);

        let user_id = ClientUserMessageId::new();
        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .messages
                    .push(user_text_message(user_id, "please fetch page"));
                thread.messages.push(Arc::new(Message::Agent(AgentMessage {
                    content: vec![AgentMessageContent::ToolUse(tool_use)],
                    tool_results,
                    ..Default::default()
                })));

                let req = thread.build_compaction_request(thread.messages.len(), &model, cx);
                let total_bytes: usize = req.messages.iter().map(request_message_byte_len).sum();
                assert!(
                    total_bytes <= (model.max_token_count() as usize) * 4,
                    "compaction request total bytes {total_bytes} exceeds model capacity"
                );

                let has_truncated = req.messages.iter().any(|m| {
                    m.content.iter().any(|c| match c {
                        MessageContent::ToolResult(tr) => tr.content.iter().any(|p| match p {
                            LanguageModelToolResultContent::Text(t) => {
                                t.contains("[Content truncated for compaction]")
                            }
                            _ => false,
                        }),
                        _ => false,
                    })
                });
                assert!(
                    has_truncated,
                    "expected oversized tool result to be truncated"
                );
            });
        });
    }

    #[gpui::test]
    async fn test_compaction_request_prunes_middle_messages(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.update_model("fake", |model| {
            model.max_token_count = 1000;
            model.max_input_tokens = 1000;
            model.max_output_tokens = Some(200);
        });

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "earliest user prompt",
                ));
                thread
                    .messages
                    .push(agent_text_message("earliest assistant reply"));

                for i in 1..=5 {
                    let text = format!("middle user turn {i}: {}", "M".repeat(700));
                    thread
                        .messages
                        .push(user_text_message(ClientUserMessageId::new(), &text));
                    thread
                        .messages
                        .push(agent_text_message(&format!("middle assistant turn {i}")));
                }

                thread.messages.push(user_text_message(
                    ClientUserMessageId::new(),
                    "most recent user turn",
                ));
                thread
                    .messages
                    .push(agent_text_message("most recent assistant reply"));

                let req = thread.build_compaction_request(thread.messages.len(), &model, cx);
                let total_bytes: usize = req.messages.iter().map(request_message_byte_len).sum();
                assert!(
                    total_bytes <= (model.max_token_count() as usize) * 4,
                    "compaction request total bytes {total_bytes} exceeds model capacity"
                );

                let texts = request_texts_after_system(&req.messages);
                assert!(
                    texts.iter().any(|t| t.contains("earliest user prompt")),
                    "earliest prompt must be preserved"
                );
                assert!(
                    texts.iter().any(|t| t.contains("most recent user turn")),
                    "most recent turn must be preserved"
                );
                assert!(
                    texts.last().unwrap() == COMPACTION_PROMPT,
                    "final message must be compaction prompt"
                );

                let has_middle_1 = texts.iter().any(|t| t.contains("middle user turn 1"));
                assert!(!has_middle_1, "middle turns should have been pruned");
            });
        });
    }

    fn setup_parent_with_subagents(
        cx: &mut TestAppContext,
        parent: &Entity<Thread>,
        count: usize,
    ) -> Vec<Entity<Thread>> {
        cx.update(|cx| {
            let mut subagents = Vec::new();
            for _ in 0..count {
                let subagent =
                    cx.new(|cx| Thread::new_subagent(parent, None, None, None, None, None, cx));
                parent.update(cx, |thread, _cx| {
                    thread.register_running_subagent(subagent.downgrade());
                });
                subagents.push(subagent);
            }
            subagents
        })
    }

    #[test]
    fn test_subagent_slot_pool_enforces_limit_and_releases_on_drop() {
        let pool = Arc::new(SubagentSlotPool::default());
        assert!(pool.try_acquire(2));
        assert!(pool.try_acquire(2));
        // At the limit the next acquisition fails.
        assert!(!pool.try_acquire(2));
        assert!(!pool.try_acquire(2));

        // Dropping a guard frees its slot.
        let guard = SubagentSlotGuard::new(pool.clone());
        drop(guard);
        assert!(pool.try_acquire(2));

        // A limit of zero rejects everything.
        let empty_pool = SubagentSlotPool::default();
        assert!(!empty_pool.try_acquire(0));
    }

    #[gpui::test]
    async fn test_cancel_drains_subagent_chain_of_depth_three(cx: &mut TestAppContext) {
        let fake = crate::tests::init_test(cx);

        let fs = fs::FakeFs::new(cx.background_executor.clone());
        let project = Project::test(fs, [], cx).await;
        let model = fake.model("fake");

        let (root, child, grandchild) = cx.update(|cx| {
            let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| ContextServerRegistry::new(context_server_store, cx));
            let root = cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    project_context,
                    context_server_registry,
                    Templates::new(),
                    Some(model),
                    cx,
                )
            });
            let child = cx.new(|cx| Thread::new_subagent(&root, None, None, None, None, None, cx));
            let grandchild =
                cx.new(|cx| Thread::new_subagent(&child, None, None, None, None, None, cx));
            root.update(cx, |thread, _| {
                thread.register_running_subagent(child.downgrade())
            });
            child.update(cx, |thread, _| {
                thread.register_running_subagent(grandchild.downgrade())
            });
            (root, child, grandchild)
        });

        cx.update(|cx| {
            assert_eq!(root.read(cx).depth(), 0);
            assert_eq!(child.read(cx).depth(), 1);
            assert_eq!(grandchild.read(cx).depth(), 2);
        });

        root.update(cx, |thread, cx| thread.cancel(cx)).await;

        // Cancelling the root recursively drains the whole subtree's
        // registration, so no descendant keeps waiting on a cancelled parent.
        cx.update(|cx| {
            assert!(root.read(cx).running_subagent_ids(cx).is_empty());
            assert!(child.read(cx).running_subagent_ids(cx).is_empty());
            assert!(grandchild.read(cx).running_subagent_ids(cx).is_empty());
        });
    }

    struct ReplayImageTool;

    impl AgentTool for ReplayImageTool {
        type Input = ();
        type Output = String;

        const NAME: &'static str = "registered_image_tool";

        fn kind() -> acp_v2::ToolKind {
            acp_v2::ToolKind::Other
        }

        fn initial_title(
            &self,
            _input: Result<Self::Input, serde_json::Value>,
            _cx: &mut App,
        ) -> SharedString {
            "Registered Image Tool".into()
        }

        fn run(
            self: Arc<Self>,
            _input: ToolInput<Self::Input>,
            _event_stream: ToolCallEventStream,
            _cx: &mut App,
        ) -> Task<Result<Self::Output, Self::Output>> {
            Task::ready(Ok(String::new()))
        }
    }

    #[gpui::test]
    async fn test_authorize_sandbox_allow_always_does_not_cache_thread_grant(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let request = SandboxRequest {
            network: crate::sandboxing::NetworkRequest::None,
            allow_fs_write_all: false,
            unsandboxed: false,
            write_paths: vec![
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/build")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/cache")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/logs")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/secret")),
            ],
        };

        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox(
                request.clone(),
                "needs to write build artifacts".to_string(),
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("sandbox authorization should include request details");
        assert!(details.network_hosts.is_empty());
        assert!(!details.network_all_hosts);
        assert_eq!(details.allow_fs_write_all, request.allow_fs_write_all);
        assert_eq!(details.unsandboxed, request.unsandboxed);
        assert_eq!(details.write_paths, request.write_paths);
        assert!(authorization.tool_call.title.is_undefined());
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::PermissionGrant
        );

        let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
            panic!("expected flat sandbox permission options");
        };
        let options = options
            .iter()
            .map(|option| {
                (
                    option.option_id.0.as_ref(),
                    option.name.as_ref(),
                    option.kind.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec![
                (
                    "allow",
                    "Allow once",
                    acp_v2::PermissionOptionKind::AllowOnce
                ),
                (
                    "allow_thread",
                    "Allow for this thread",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                (
                    "allow_always",
                    "Allow always",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                ("deny", "Deny", acp_v2::PermissionOptionKind::RejectOnce),
            ]
        );

        let send_result = authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow_always"),
                acp_v2::PermissionOptionKind::AllowAlways,
            ));
        assert!(send_result.is_ok());
        authorize.await.unwrap();

        // "Allow always" persists to settings only
        let effective = event_stream.effective_sandbox_request(
            &SandboxRequest::default(),
            &agent_settings::SandboxPermissions::default(),
        );
        assert!(
            effective.write_paths.is_empty(),
            "allow always should not record an in-memory thread grant: {:?}",
            effective.write_paths
        );
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn test_authorize_sandbox_fallback_options_and_details(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox_fallback(
                Some("cargo build".to_string()),
                "bwrap not found on PATH".to_string(),
                Some("installing-bubblewrap".to_string()),
                0,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        let details = acp_thread::sandbox_fallback_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("fallback authorization should include details");
        assert_eq!(details.command.as_deref(), Some("cargo build"));
        assert_eq!(details.reason, "bwrap not found on PATH");
        assert_eq!(
            details.docs_section.as_deref(),
            Some("installing-bubblewrap")
        );
        assert!(authorization.tool_call.title.is_undefined());
        assert!(authorization.tool_call.content.is_undefined());
        assert_eq!(
            authorization.kind,
            acp_thread::AuthorizationKind::ActionChoice
        );

        let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
            panic!("expected flat fallback permission options");
        };
        let options = options
            .iter()
            .map(|option| (option.option_id.0.as_ref(), option.name.as_ref()))
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            vec![
                ("retry", "Retry"),
                ("allow", "Run without sandbox once"),
                ("allow_thread", "Run without sandbox for this thread"),
                ("allow_always", "Always run without sandbox"),
                ("deny", "Deny"),
            ]
        );

        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID),
                acp_v2::PermissionOptionKind::RejectAlways,
            ))
            .unwrap();
        assert_eq!(authorize.await.unwrap(), SandboxFallbackDecision::Retry);
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn test_authorize_sandbox_fallback_retry_label_counts_attempts(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        async fn retry_label(cx: &mut TestAppContext, retries: usize) -> String {
            let (event_stream, mut receiver) = ToolCallEventStream::test();
            let authorize = cx.update(|cx| {
                event_stream.authorize_sandbox_fallback(
                    None,
                    "probe failed".to_string(),
                    None,
                    retries,
                    cx,
                )
            });
            let authorization = receiver.expect_authorization().await;
            let acp_thread::PermissionOptions::Flat(options) = &authorization.options else {
                panic!("expected flat fallback permission options");
            };
            let label = options
                .iter()
                .find(|option| {
                    option.option_id.0.as_ref() == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID
                })
                .expect("retry option present")
                .name
                .to_string();
            authorization
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new(acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID),
                    acp_v2::PermissionOptionKind::RejectAlways,
                ))
                .unwrap();
            authorize.await.unwrap();
            label
        }

        assert_eq!(retry_label(cx, 0).await, "Retry");
        assert_eq!(retry_label(cx, 1).await, "Retry (attempt 1)");
        assert_eq!(retry_label(cx, 2).await, "Retry (attempt 2)");
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn test_authorize_sandbox_fallback_allow_thread_records_grant(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        assert!(!event_stream.sandbox_fallback_granted_for_thread());

        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox_fallback(
                Some("cargo build".to_string()),
                "user namespaces are disabled".to_string(),
                None,
                0,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowThread.as_id()),
                acp_v2::PermissionOptionKind::AllowAlways,
            ))
            .unwrap();
        assert_eq!(
            authorize.await.unwrap(),
            SandboxFallbackDecision::RunUnsandboxed
        );

        // The thread-scoped grant now lets later commands skip the sandbox
        // without prompting again.
        assert!(event_stream.sandbox_fallback_granted_for_thread());
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn test_authorize_sandbox_fallback_deny(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| {
            event_stream.authorize_sandbox_fallback(
                None,
                "bwrap probe failed".to_string(),
                None,
                0,
                cx,
            )
        });
        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::Deny.as_id()),
                acp_v2::PermissionOptionKind::RejectOnce,
            ))
            .unwrap();
        assert_eq!(authorize.await.unwrap(), SandboxFallbackDecision::Deny);
        assert!(!event_stream.sandbox_fallback_granted_for_thread());
    }

    /// Regression test: the Windows-drive (DrvFs) warning prompt must target
    /// the ACP-facing *scoped* tool-call id. When it used the raw provider id,
    /// the update matched no existing tool call, the ACP layer rejected the
    /// resulting title-less insert ("title is required for a tool call"), the
    /// event stream was torn down, and every terminal command was auto-declined
    /// without the user ever seeing a prompt.
    #[gpui::test]
    async fn test_windows_fs_warning_targets_scoped_tool_call_id(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);

        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let authorize = cx.update(|cx| event_stream.authorize_windows_fs_warning(cx));

        let authorization = receiver.expect_authorization().await;
        assert_eq!(
            &authorization.tool_call.tool_call_id.0,
            &event_stream.tool_call_id().0,
            "the warning prompt must reference the scoped ACP tool-call id, \
             not the raw provider id"
        );
        assert!(Arc::ptr_eq(
            &authorization.tool_call.tool_call_id.0,
            &event_stream.tool_call_id().0,
        ));
        let details = acp_thread::sandbox_authorization_details_from_meta(
            &authorization.tool_call.meta.value().cloned(),
        )
        .expect("warning authorization should include sandbox details");
        assert!(details.warn_windows_fs);

        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new(acp_thread::SandboxPermission::AllowOnce.as_id()),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();
        authorize.await.unwrap();
    }

    #[test]
    fn test_auto_resolve_permission_outcome_uses_once_only_options() {
        let options = acp_thread::PermissionOptions::Dropdown(vec![
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("always_allow:test_tool"),
                    "Always allow",
                    acp_v2::PermissionOptionKind::AllowAlways,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("always_deny:test_tool"),
                    "Always deny",
                    acp_v2::PermissionOptionKind::RejectAlways,
                ),
                sub_patterns: vec![],
            },
            acp_thread::PermissionOptionChoice {
                allow: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("allow"),
                    "Allow once",
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                deny: acp_v2::PermissionOption::new(
                    acp_v2::PermissionOptionId::new("deny"),
                    "Deny once",
                    acp_v2::PermissionOptionKind::RejectOnce,
                ),
                sub_patterns: vec![],
            },
        ]);

        let allow = auto_resolve_permission_outcome(&options, true)
            .expect("allow auto-resolve should use once-only option");
        assert_eq!(allow.option_id, acp_v2::PermissionOptionId::new("allow"));
        assert_eq!(allow.option_kind, acp_v2::PermissionOptionKind::AllowOnce);

        let deny = auto_resolve_permission_outcome(&options, false)
            .expect("deny auto-resolve should use once-only option");
        assert_eq!(deny.option_id, acp_v2::PermissionOptionId::new("deny"));
        assert_eq!(deny.option_kind, acp_v2::PermissionOptionKind::RejectOnce);
    }

    #[test]
    fn test_retry_strategy_does_not_retry_status_less_provider_rejection() {
        // A rejection like OpenAI's `cyber_policy` content-policy error has
        // no HTTP status of its own (it arrives as a Zed cloud upstream
        // error code); retrying sends the identical request and gets the
        // identical rejection, so it must not retry.
        let error = LanguageModelCompletionError::from_provider_response(
            language_model::OPEN_AI_PROVIDER_NAME,
            None,
            Some("cyber_policy".to_string()),
            "This content was flagged as potentially violating our terms of use.".to_string(),
            None,
            language_model::ProviderErrorCategory::Other,
        );
        let LanguageModelCompletionError::ProviderRejection {
            category,
            code,
            message,
            ..
        } = &error
        else {
            panic!("expected a ProviderRejection, got {error:?}");
        };
        assert_eq!(*category, language_model::ProviderErrorCategory::Other);
        assert_eq!(code.as_deref(), Some("cyber_policy"));
        assert_eq!(
            message,
            "This content was flagged as potentially violating our terms of use."
        );

        assert!(Thread::retry_strategy_for(&error, parking_policy()).is_none());
    }

    #[test]
    fn test_retry_strategy_does_not_retry_non_retryable_status() {
        // 401 Unauthorized is permanent: retrying with the same credentials
        // fails the same way.
        let error = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::UNAUTHORIZED,
            "invalid x-api-key".to_string(),
            None,
        );
        assert!(Thread::retry_strategy_for(&error, parking_policy()).is_none());
    }

    fn parking_policy() -> language_model::RateLimitParkingPolicy {
        language_model::RateLimitParkingPolicy::default()
    }

    #[test]
    fn test_retry_strategy_parks_rate_limit_rejections() {
        let error = LanguageModelCompletionError::from_provider_response(
            language_model::ANTHROPIC_PROVIDER_NAME,
            None,
            Some("rate_limit_error".to_string()),
            "Rate limit exceeded".to_string(),
            None,
            language_model::ProviderErrorCategory::RateLimit,
        );

        assert_eq!(
            Thread::retry_strategy_for(&error, parking_policy()),
            Some(RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            })
        );
    }

    #[test]
    fn test_retry_strategy_parks_model_busy_gateway_error() {
        // A gateway may report overload in the message with an unknown error
        // type and a 500 status. It should park, not fail the turn.
        let error = LanguageModelCompletionError::from_http_status(
            language_model::ANTHROPIC_PROVIDER_NAME,
            http_client::StatusCode::INTERNAL_SERVER_ERROR,
            "The model is busy right now — please try again in a moment. Retry in 47s."
                .to_string(),
            None,
        );

        assert_eq!(
            Thread::retry_strategy_for(&error, parking_policy()),
            Some(RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            })
        );
    }

    #[test]
    fn test_retry_strategy_parks_overloaded_busy_message() {
        let error = LanguageModelCompletionError::from_provider_response(
            language_model::ANTHROPIC_PROVIDER_NAME,
            None,
            Some("gateway_error".to_string()),
            "Модель сейчас занята — повторите запрос чуть позже.".to_string(),
            None,
            language_model::ProviderErrorCategory::Overloaded,
        );

        assert_eq!(
            Thread::retry_strategy_for(&error, parking_policy()),
            Some(RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            })
        );
    }

    #[test]
    fn test_retry_strategy_parks_stream_errors() {
        // Connection and stream failures surface to the user as
        // "The connection to <provider>'s API was interrupted"; they should
        // park the turn adaptively instead of failing after a few retries.
        let provider = language_model::LanguageModelProviderName::new("z.ai");
        let stream_ended = LanguageModelCompletionError::StreamEndedUnexpectedly {
            provider: provider.clone(),
        };
        let http_send = LanguageModelCompletionError::HttpSend {
            provider: provider.clone(),
            host: "api.z.ai".to_string(),
            error: anyhow::anyhow!("connection reset by peer"),
        };
        let read_response = LanguageModelCompletionError::ApiReadResponseError {
            provider: provider.clone(),
            error: std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "aborted"),
        };
        let deserialize = LanguageModelCompletionError::DeserializeResponse {
            provider,
            error: serde_json::from_str::<serde_json::Value>("{")
                .expect_err("truncated JSON should fail to parse"),
        };

        for error in [&stream_ended, &http_send, &read_response, &deserialize] {
            assert_eq!(
                Thread::retry_strategy_for(error, parking_policy()),
                Some(RetryStrategy::ParkedPolling {
                    policy: parking_policy(),
                }),
                "{error:?} should park adaptively like a rate limit"
            );
        }
    }

    #[test]
    fn test_retry_strategy_uses_exponential_backoff_without_retry_after() {
        let status = http_client::StatusCode::INTERNAL_SERVER_ERROR;
        let error = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Anthropic"),
            status,
            "internal server error".to_string(),
            None,
        );
        let strategy = Thread::retry_strategy_for(&error, parking_policy())
            .unwrap_or_else(|| panic!("expected a retry strategy for status {status}"));
        assert_eq!(
            strategy,
            RetryStrategy::ExponentialBackoff,
            "status {status} should use exponential backoff when no retry_after is given"
        );
        assert_eq!(strategy.delay_after(&error, 0), None);
        assert_eq!(
            strategy.delay_after(&error, 1),
            Some(BASE_RETRY_DELAY),
            "first retry should use the base delay"
        );
        assert_eq!(
            strategy.delay_after(&error, 2),
            Some(BASE_RETRY_DELAY * 2),
            "second retry should double the delay"
        );
        assert_eq!(
            strategy.delay_after(&error, MAX_RETRY_ATTEMPTS + 1),
            None,
            "retrying should stop once attempts are exhausted"
        );
    }

    #[test]
    fn test_retry_strategy_parks_gateway_timeout_and_upstream_failures() {
        for status in [
            http_client::StatusCode::BAD_GATEWAY,
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            http_client::StatusCode::GATEWAY_TIMEOUT,
            http_client::StatusCode::REQUEST_TIMEOUT,
            http_client::StatusCode::from_u16(529).unwrap(),
        ] {
            let error = LanguageModelCompletionError::from_http_status(
                language_model::LanguageModelProviderName::new("Anthropic"),
                status,
                "server or gateway error".to_string(),
                None,
            );
            assert_eq!(
                Thread::retry_strategy_for(&error, parking_policy()),
                Some(RetryStrategy::ParkedPolling {
                    policy: parking_policy(),
                }),
                "status {status} should park adaptively with ParkedPolling"
            );
        }

        // Upstream connection failure message on 400 Bad Request or 500 should park
        let upstream_rejection = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Google"),
            http_client::StatusCode::BAD_REQUEST,
            "网关诊断：请求上游接口网络连接失败: client error (Connect)".to_string(),
            None,
        );
        assert_eq!(
            Thread::retry_strategy_for(&upstream_rejection, parking_policy()),
            Some(RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            }),
            "rejections with upstream network failures should park adaptively"
        );

        // Upstream connection failure wrapped in Other(..) should also park
        let other_upstream_error = LanguageModelCompletionError::Other(anyhow::anyhow!(
            "HTTP request failed: error sending request for url: client error (Connect)"
        ));
        assert_eq!(
            Thread::retry_strategy_for(&other_upstream_error, parking_policy()),
            Some(RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            }),
            "Other(..) with upstream network failures should park adaptively"
        );
    }

    #[test]
    fn test_retry_strategy_ignores_retry_after_while_parked() {
        let retry_after = Duration::from_secs(3);
        let error = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("Anthropic"),
            http_client::StatusCode::TOO_MANY_REQUESTS,
            "rate limited".to_string(),
            Some(retry_after),
        );
        let strategy =
            Thread::retry_strategy_for(&error, parking_policy()).expect("429 should retry");
        assert_eq!(
            strategy,
            RetryStrategy::ParkedPolling {
                policy: parking_policy(),
            }
        );
        // Rate-limit parking ignores the provider's retry_after and uses adaptive polling.
        assert_eq!(
            strategy.delay_after(&error, 1),
            Some(parking_policy().initial_wait)
        );
    }

    #[test]
    fn test_chatgpt_usage_limit_parks_and_polls_adaptively() {
        let policy = language_model::RateLimitParkingPolicy {
            initial_wait: Duration::from_secs(10),
            max_wait: Duration::from_secs(30),
            max_total_wait: Some(Duration::from_secs(200)),
        };
        let error = LanguageModelCompletionError::from_provider_response(
            "ChatGPT".to_string().into(),
            None,
            Some("usage_limit_reached".to_string()),
            "The usage limit has been reached".to_string(),
            None,
            language_model::ProviderErrorCategory::RateLimit,
        );
        let strategy = Thread::retry_strategy_for(&error, policy).expect("usage limit should park");
        assert_eq!(strategy, RetryStrategy::ParkedPolling { policy });

        assert_eq!(
            strategy.delay_after(&error, 1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            strategy.delay_after(&error, 2),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            strategy.delay_after(&error, 3),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            strategy.delay_after(&error, 4),
            Some(Duration::from_secs(30))
        );

        // Budget: cumulative waits 10 + 20 + 30*5 = 180 after six
        // attempts; a seventh (180 < 200) is still affordable, the eighth
        // pushes past 200 and is the last one scheduled.
        assert_eq!(strategy.max_attempts(), 8);
        assert_eq!(
            strategy.delay_after(&error, 8),
            Some(Duration::from_secs(30))
        );
        assert_eq!(strategy.delay_after(&error, 9), None);
    }

    #[test]
    fn test_billing_never_retries() {
        use http_client::StatusCode;

        for status in [
            None,
            Some(StatusCode::PAYMENT_REQUIRED),
            Some(StatusCode::SERVICE_UNAVAILABLE),
        ] {
            for retry_after in [None, Some(Duration::from_secs(3))] {
                let error = LanguageModelCompletionError::from_provider_response(
                    "ChatGPT".to_string().into(),
                    status,
                    Some("usage_limit_reached".to_string()),
                    "HTTP request failed: error sending request for url: client error (Connect)"
                        .to_string(),
                    retry_after,
                    ProviderErrorCategory::PaymentRequired,
                );
                assert_eq!(Thread::retry_strategy_for(&error, parking_policy()), None);
            }
        }
    }

    #[test]
    fn test_park_without_budget_keeps_polling() {
        let policy = language_model::RateLimitParkingPolicy {
            max_total_wait: None,
            ..language_model::RateLimitParkingPolicy::default()
        };
        let strategy = RetryStrategy::ParkedPolling { policy };
        assert_eq!(strategy.max_attempts(), MAX_PARK_ATTEMPTS);
        assert!(
            strategy
                .delay_after(&rate_limit_error("Rate limit exceeded"), MAX_PARK_ATTEMPTS)
                .is_some()
        );
        assert_eq!(
            strategy.delay_after(
                &rate_limit_error("Rate limit exceeded"),
                MAX_PARK_ATTEMPTS + 1
            ),
            None
        );
    }

    fn rate_limit_error(message: &str) -> LanguageModelCompletionError {
        LanguageModelCompletionError::from_provider_response(
            language_model::ANTHROPIC_PROVIDER_NAME,
            None,
            Some("rate_limit_error".to_string()),
            message.to_string(),
            None,
            language_model::ProviderErrorCategory::RateLimit,
        )
    }

    #[gpui::test]
    async fn test_replay_tool_call_replays_image_content(cx: &mut TestAppContext) {
        let (thread, _event_stream, _) = setup_thread_for_test(cx).await;

        let registered_tool_use_id = LanguageModelToolUseId::from("registered_tool_id");
        let missing_tool_use_id = LanguageModelToolUseId::from("missing_tool_id");
        let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        let image = LanguageModelImage {
            source: image_data.into(),
        };

        let mut replay_events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.add_tool(ReplayImageTool);

                let registered_tool_use = LanguageModelToolUse {
                    id: registered_tool_use_id.clone(),
                    name: ReplayImageTool::NAME.into(),
                    raw_input: "null".to_string(),
                    input: language_model::LanguageModelToolUseInput::Json(json!(null)),
                    is_input_complete: true,
                    thought_signature: None,
                };
                let missing_tool_use = LanguageModelToolUse {
                    id: missing_tool_use_id.clone(),
                    name: "missing_image_tool".into(),
                    raw_input: "{}".to_string(),
                    input: language_model::LanguageModelToolUseInput::Json(json!({})),
                    is_input_complete: true,
                    thought_signature: None,
                };

                let mut tool_results = IndexMap::default();
                tool_results.insert(
                    registered_tool_use_id.clone(),
                    LanguageModelToolResult {
                        tool_use_id: registered_tool_use_id.clone(),
                        tool_name: ReplayImageTool::NAME.into(),
                        is_error: false,
                        content: vec![
                            LanguageModelToolResultContent::Text("before".into()),
                            LanguageModelToolResultContent::Image(image.clone()),
                            LanguageModelToolResultContent::Text("after".into()),
                        ],
                        output: Some(json!("raw output")),
                    },
                );
                tool_results.insert(
                    missing_tool_use_id.clone(),
                    LanguageModelToolResult {
                        tool_use_id: missing_tool_use_id.clone(),
                        tool_name: "missing_image_tool".into(),
                        is_error: false,
                        content: vec![LanguageModelToolResultContent::Image(image.clone())],
                        output: Some(json!("raw output")),
                    },
                );

                thread.messages.push(Arc::new(Message::Agent(AgentMessage {
                    content: vec![
                        AgentMessageContent::ToolUse(registered_tool_use),
                        AgentMessageContent::ToolUse(missing_tool_use),
                    ],
                    tool_results,
                    reasoning_details: None,
                    ..Default::default()
                })));

                thread.replay(cx)
            })
        });

        let registered_tool_call_id = scoped_tool_call_id(0, &registered_tool_use_id).to_string();
        let missing_tool_call_id = scoped_tool_call_id(0, &missing_tool_use_id).to_string();
        let mut tool_names_by_id = HashMap::default();
        let mut raw_inputs_by_id = HashMap::default();
        let mut content_by_id = HashMap::default();
        let mut statuses_by_id = HashMap::default();
        while let Some(event) = replay_events.next().await {
            let event = event.unwrap();
            match event {
                ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) => {
                    if let MaybeUndefined::Value(name) = update.name {
                        tool_names_by_id.insert(update.tool_call_id.to_string(), name);
                    }
                    if let MaybeUndefined::Value(input) = update.raw_input {
                        raw_inputs_by_id.insert(update.tool_call_id.to_string(), input);
                    }
                    if let MaybeUndefined::Value(content) = update.content {
                        content_by_id.insert(update.tool_call_id.to_string(), content);
                    }
                    if let MaybeUndefined::Value(status) = update.status {
                        statuses_by_id.insert(update.tool_call_id.to_string(), status);
                    }
                }
                _ => {}
            }
        }

        let image_content = acp_v2::ToolCallContent::from(acp_v2::ContentBlock::Image(
            acp_v2::ImageContent::new(image_data, "image/png"),
        ));
        assert_eq!(
            content_by_id.get(&registered_tool_call_id),
            Some(&vec![
                acp_v2::ToolCallContent::from("before"),
                image_content.clone(),
                acp_v2::ToolCallContent::from("after"),
            ])
        );
        assert_eq!(
            content_by_id.get(&missing_tool_call_id),
            Some(&vec![image_content])
        );
        for tool_call_id in [&registered_tool_call_id, &missing_tool_call_id] {
            assert_eq!(
                statuses_by_id.get(tool_call_id),
                Some(&acp_v2::ToolCallStatus::Completed)
            );
        }
        assert_eq!(
            raw_inputs_by_id.get(&registered_tool_call_id),
            Some(&json!(null))
        );
        assert_eq!(
            raw_inputs_by_id.get(&missing_tool_call_id),
            Some(&json!({}))
        );
        assert_eq!(
            tool_names_by_id
                .get(&registered_tool_call_id)
                .map(String::as_str),
            Some(ReplayImageTool::NAME)
        );
        assert_eq!(
            tool_names_by_id
                .get(&missing_tool_call_id)
                .map(String::as_str),
            Some("missing_image_tool")
        );
    }

    #[gpui::test]
    async fn test_refresh_model_picks_up_provider_capability_changes(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");
        let provider_id = model.provider_id.clone();
        let model_changes = Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            thread.update(cx, |thread, cx| thread.set_model(model, cx));
            let model_changes = model_changes.clone();
            cx.subscribe(&thread, move |_, _: &ModelChanged, _| {
                model_changes.set(model_changes.get() + 1)
            })
        });

        thread.update(cx, |thread, cx| thread.refresh_model(&provider_id, cx));
        assert_eq!(model_changes.get(), 0, "an unchanged model is not re-set");

        fake.update_model("fake", |model| model.supports_images = true);
        thread.update(cx, |thread, cx| {
            thread.refresh_model(&LanguageModelProviderId::from("other".to_string()), cx);
            assert!(!thread.model().unwrap().supports_images());

            thread.refresh_model(&provider_id, cx);
            assert!(thread.model().unwrap().supports_images());
        });
        assert_eq!(model_changes.get(), 1);
    }

    #[gpui::test]
    async fn test_set_model_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, fake) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        let new_model = fake.model("new-model");

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_model(new_model.clone(), cx);
            });

            for subagent in &subagents {
                let subagent_model_id = subagent.read(cx).model().unwrap().id();
                assert_eq!(
                    subagent_model_id.0.as_ref(),
                    "new-model",
                    "Subagent model should match parent model after set_model"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_summarization_model_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, fake) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        let summary_model = fake.model("summary-model");

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_summarization_model(Some(summary_model.clone()), cx);
            });

            for subagent in &subagents {
                let subagent_summary_id = subagent.read(cx).summarization_model().unwrap().id();
                assert_eq!(
                    subagent_summary_id.0.as_ref(),
                    "summary-model",
                    "Subagent summarization model should match parent after set_summarization_model"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_thinking_enabled_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(true, cx);
            });

            for subagent in &subagents {
                assert!(
                    subagent.read(cx).thinking_enabled(),
                    "Subagent thinking should be enabled after parent enables it"
                );
            }

            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(false, cx);
            });

            for subagent in &subagents {
                assert!(
                    !subagent.read(cx).thinking_enabled(),
                    "Subagent thinking should be disabled after parent disables it"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_set_thinking_effort_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_effort(Some("high".to_string()), cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).thinking_effort().map(|s| s.as_str()),
                    Some("high"),
                    "Subagent thinking effort should match parent"
                );
            }

            parent.update(cx, |thread, cx| {
                thread.set_thinking_effort(None, cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).thinking_effort(),
                    None,
                    "Subagent thinking effort should be None after parent clears it"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_subagent_inherits_settings_at_creation(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_speed(Speed::Fast, cx);
                thread.set_thinking_enabled(true, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
                thread.set_profile(AgentProfileId("custom-profile".into()), cx);
            });
        });

        let subagents = setup_parent_with_subagents(cx, &parent, 1);

        cx.update(|cx| {
            let sub = subagents[0].read(cx);
            assert_eq!(sub.speed(), Some(Speed::Fast));
            assert!(sub.thinking_enabled());
            assert_eq!(sub.thinking_effort().map(|s| s.as_str()), Some("high"));
            assert_eq!(sub.profile(), &AgentProfileId("custom-profile".into()));
        });
    }

    #[gpui::test]
    async fn test_set_speed_propagates_to_subagents(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 2);

        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_speed(Speed::Fast, cx);
            });

            for subagent in &subagents {
                assert_eq!(
                    subagent.read(cx).speed(),
                    Some(Speed::Fast),
                    "Subagent speed should match parent after set_speed"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_dropped_subagent_does_not_panic(cx: &mut TestAppContext) {
        let (parent, _event_stream, _) = setup_thread_for_test(cx).await;
        let subagents = setup_parent_with_subagents(cx, &parent, 1);

        // Drop the subagent so the WeakEntity can no longer be upgraded
        drop(subagents);

        // Should not panic even though the subagent was dropped
        cx.update(|cx| {
            parent.update(cx, |thread, cx| {
                thread.set_thinking_enabled(true, cx);
                thread.set_speed(Speed::Fast, cx);
                thread.set_thinking_effort(Some("high".to_string()), cx);
            });
        });
    }

    #[gpui::test]
    async fn test_handle_tool_use_json_parse_error_adds_tool_use_to_content(
        cx: &mut TestAppContext,
    ) {
        let (thread, event_stream, _) = setup_thread_for_test(cx).await;

        let tool_use_id = LanguageModelToolUseId::from("test_tool_id");
        let tool_name: Arc<str> = Arc::from("test_tool");
        let raw_input: Arc<str> = Arc::from("{invalid json");
        let json_parse_error = "expected value at line 1 column 1".to_string();

        let (_cancellation_tx, cancellation_rx) = watch::channel(false);

        let (_owning_message_ix, result) = cx
            .update(|cx| {
                thread.update(cx, |thread, cx| {
                    // Call the function under test
                    thread
                        .handle_tool_use_json_parse_error_event(
                            tool_use_id.clone(),
                            tool_name.clone(),
                            raw_input.clone(),
                            json_parse_error,
                            &event_stream,
                            cancellation_rx,
                            cx,
                        )
                        .unwrap()
                })
            })
            .await;

        // Verify the result is an error
        assert!(result.is_error);
        assert_eq!(result.tool_use_id, tool_use_id);
        assert_eq!(result.tool_name, tool_name);
        assert!(matches!(
            result.content.as_slice(),
            [LanguageModelToolResultContent::Text(_)]
        ));

        thread.update(cx, |thread, _cx| {
            // Verify the tool use was added to the message content
            {
                let last_message = thread.pending_message();
                assert_eq!(
                    last_message.content.len(),
                    1,
                    "Should have one tool_use in content"
                );

                match &last_message.content[0] {
                    AgentMessageContent::ToolUse(tool_use) => {
                        assert_eq!(tool_use.id, tool_use_id);
                        assert_eq!(tool_use.name, tool_name);
                        assert_eq!(tool_use.raw_input, raw_input.to_string());
                        assert!(tool_use.is_input_complete);
                        // Should fall back to empty object for invalid JSON
                        assert_eq!(
                            tool_use.input,
                            language_model::LanguageModelToolUseInput::Json(json!({}))
                        );
                    }
                    _ => panic!("Expected ToolUse content"),
                }
            }

            // Insert the tool result (simulating what the caller does)
            thread
                .pending_message()
                .tool_results
                .insert(result.tool_use_id.clone(), result);

            // Verify the tool result was added
            let last_message = thread.pending_message();
            assert_eq!(
                last_message.tool_results.len(),
                1,
                "Should have one tool_result"
            );
            assert!(last_message.tool_results.contains_key(&tool_use_id));
        })
    }

    #[gpui::test]
    async fn test_authorize_third_party_tool_during_thread_update(cx: &mut TestAppContext) {
        let (thread, event_stream, _fake) = setup_thread_for_test(cx).await;

        let (_cancellation_tx, cancellation_rx) = watch::channel(false);
        let weak_thread = thread.downgrade();
        let stream = thread.read_with(cx, |this, _cx| {
            ToolCallEventStream::new(
                "tool_1".into(),
                acp::ToolCallId::new("0:tool_1"),
                event_stream,
                None,
                cancellation_rx,
                this.sandbox_grants.clone(),
                Some(weak_thread),
                Some(this.project.clone()),
                Some(this.profile().clone()),
                this.is_subagent(),
            )
        });

        // Simulates tool execution within thread.update (e.g. MCP context server tools).
        // Before the fix, this panicked with "Cannot read agent::thread::Thread while it is already being updated".
        let authorize_task = thread.update(cx, |_this, cx| {
            stream.authorize_third_party_tool(
                "title",
                "custom_mcp_tool".into(),
                "MCP Tool".into(),
                cx,
            )
        });

        drop(authorize_task);
    }

    struct TestEchoTool;

    impl AgentTool for TestEchoTool {
        type Input = serde_json::Value;
        type Output = String;

        const NAME: &'static str = "test_echo_tool";

        fn kind() -> acp::ToolKind {
            acp::ToolKind::Other
        }

        fn initial_title(
            &self,
            _input: Result<Self::Input, serde_json::Value>,
            _cx: &mut App,
        ) -> SharedString {
            "Test Echo Tool".into()
        }

        fn run(
            self: Arc<Self>,
            input: ToolInput<Self::Input>,
            _event_stream: ToolCallEventStream,
            cx: &mut App,
        ) -> Task<Result<Self::Output, Self::Output>> {
            cx.spawn(async move |_cx| {
                let input = input.recv().await.map_err(|e| e.to_string())?;
                Ok(input.to_string())
            })
        }
    }

    #[gpui::test]
    async fn test_continuation_failure_finalizes_tool_calls_and_ends_turn(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            if let Some(profile) = settings.profiles.get_mut(&settings.default_profile) {
                profile.tools.insert(TestEchoTool::NAME.into(), true);
            }
            AgentSettings::override_global(settings, cx);

            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.add_tool(TestEchoTool);
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Run tool"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();

        let tool_use = LanguageModelToolUse {
            id: "call_echo_1".into(),
            name: TestEchoTool::NAME.into(),
            raw_input: json!({"msg": "hello"}).to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({"msg": "hello"})),
            is_input_complete: true,
            thought_signature: None,
        };
        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::ToolUse(tool_use.clone()),
        );
        fake.end_last(&model);

        cx.run_until_parked();

        fake.send_last_error(
            &model,
            LanguageModelCompletionError::from_provider_response(
                language_model::LanguageModelProviderName::new("fake"),
                Some(http_client::StatusCode::BAD_REQUEST),
                Some("api_error".to_string()),
                "Continuation model call failed".to_string(),
                None,
                language_model::ProviderErrorCategory::Other,
            ),
        );
        fake.end_last(&model);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(!thread.is_turn_running());
            assert!(thread.is_turn_complete());

            let messages = &thread.messages;
            let mut found_tool_result = false;
            let mut found_visible_error = false;
            for msg in messages {
                if let Message::Agent(agent_msg) = &**msg {
                    if let Some(result) = agent_msg.tool_results.get(&tool_use.id) {
                        assert!(
                            !result.is_error,
                            "completed tool should have result status, but got: {:?}",
                            result
                        );
                        found_tool_result = true;
                    }
                    for content in &agent_msg.content {
                        if let AgentMessageContent::Text(text) = content {
                            if text.contains("Continuation model call failed") {
                                found_visible_error = true;
                            }
                        }
                    }
                }
            }
            assert!(found_tool_result, "tool result should be present");
            assert!(
                found_visible_error,
                "visible error entry should be present in thread transcript"
            );
        });
    }

    #[gpui::test]
    async fn test_finalize_in_flight_tool_calls_marks_unfinalized_tools_as_failed(
        cx: &mut TestAppContext,
    ) {
        let (thread, event_stream, _) = setup_thread_for_test(cx).await;
        let tool_use = LanguageModelToolUse {
            id: "call_unfinalized_1".into(),
            name: "some_tool".into(),
            raw_input: "{}".to_string(),
            input: language_model::LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: true,
            thought_signature: None,
        };

        cx.update(|cx| {
            thread.update(cx, |thread, _cx| {
                thread.messages.push(Arc::new(Message::Agent(AgentMessage {
                    content: vec![AgentMessageContent::ToolUse(tool_use.clone())],
                    ..Default::default()
                })));

                thread.finalize_in_flight_tool_calls(
                    &event_stream,
                    "continuation_failure_tool_finalized",
                    "continuation error",
                    Some(_cx),
                );

                let messages = &thread.messages;
                let Message::Agent(agent_msg) = &*messages[0] else {
                    panic!("expected agent message");
                };
                let result = agent_msg
                    .tool_results
                    .get(&tool_use.id)
                    .expect("expected tool result");
                assert!(
                    result.is_error,
                    "unfinalized tool call must be marked as error"
                );
                assert_eq!(result.tool_use_id, tool_use.id);
            });
        });
    }

    #[gpui::test]
    async fn test_flush_preserves_entries_and_subagent_session_references(cx: &mut TestAppContext) {
        crate::task_worktree::reset_registry_for_tests();
        let (thread, _, _) = setup_thread_for_test(cx).await;

        let task_id = crate::AgentTaskId::from("TASK-FLUSH-TEST".to_string());
        crate::task_worktree::register_task_session(&task_id, "child-session-xyz".to_string());

        let tool_use = LanguageModelToolUse {
            id: "call_spawn_flush".into(),
            name: "spawn_agent".into(),
            input: language_model::LanguageModelToolUseInput::Json(serde_json::json!({
                "label": "subagent-task",
                "message": "please run",
                "task_id": "TASK-FLUSH-TEST",
            })),
            raw_input: "{}".to_string(),
            is_input_complete: true,
            thought_signature: None,
        };

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .pending_message()
                    .content
                    .push(AgentMessageContent::ToolUse(tool_use.clone()));
                thread.flush_pending_message(cx);
            });
        });

        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.messages.len(),
                1,
                "flush must preserve the agent message in thread"
            );
            let Message::Agent(agent_msg) = &*thread.messages[0] else {
                panic!("expected agent message");
            };
            assert!(
                agent_msg.tool_results.contains_key(&tool_use.id),
                "tool_results must contain entry for spawn_agent"
            );
            let tool_result = agent_msg.tool_results.get(&tool_use.id).unwrap();
            assert!(
                tool_result.is_error,
                "canceled tool result must be marked error"
            );

            let output = tool_result
                .output
                .as_ref()
                .expect("output must be preserved");
            let spawn_output: crate::tools::SpawnAgentToolOutput =
                serde_json::from_value(output.clone()).expect("valid SpawnAgentToolOutput");
            let crate::tools::SpawnAgentToolOutput::Error {
                session_id,
                session_info,
                error,
                ..
            } = spawn_output
            else {
                panic!("expected Error variant");
            };
            assert_eq!(
                session_id.as_ref().map(|s| s.to_string()),
                Some("child-session-xyz".to_string())
            );
            let session_info = session_info.expect("session_info must be preserved");
            assert_eq!(session_info.session_id.to_string(), "child-session-xyz");
            assert!(
                error.contains("result not delivered"),
                "error should mark result not delivered: {error}"
            );
        });

        let (events_tx, mut events_rx) = futures::channel::mpsc::unbounded::<Result<ThreadEvent>>();
        let stream = ThreadEventStream::new(events_tx);

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                let Message::Agent(agent_msg) = &*thread.messages[0] else {
                    unreachable!()
                };
                thread.replay_tool_call(
                    &tool_use,
                    agent_msg.tool_results.get(&tool_use.id),
                    0,
                    &stream,
                    cx,
                );
            });
        });

        let mut received_tool_call = false;
        let mut received_meta_session_info = false;

        while let Ok(event) = events_rx.try_recv() {
            let event = event.unwrap();
            match event {
                ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)) => {
                    if let agent_client_protocol::schema::MaybeUndefined::Value(name) = &update.name
                    {
                        if name == "spawn_agent" {
                            received_tool_call = true;
                        }
                    }
                    if let agent_client_protocol::schema::MaybeUndefined::Value(meta) = &update.meta
                    {
                        if let Some(info) =
                            acp_thread::subagent_session_info_from_meta(&Some(meta.clone()))
                        {
                            assert_eq!(info.session_id.to_string(), "child-session-xyz");
                            received_meta_session_info = true;
                        }
                    }
                }
                _ => {}
            }
        }

        assert!(
            received_tool_call,
            "replay must not drop the canceled spawn_agent tool call"
        );
        assert!(
            received_meta_session_info,
            "replay must preserve SUBAGENT_SESSION_INFO_META_KEY"
        );
    }

    #[gpui::test]
    async fn test_refusal_preserves_flushed_messages(cx: &mut TestAppContext) {
        let (thread, _, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Hello"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();

        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::Text("I cannot assist with that".to_string()),
        );
        fake.send_last_event(
            &model,
            LanguageModelCompletionEvent::Stop(language_model::StopReason::Refusal),
        );

        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert!(
                thread.messages.iter().any(|msg| match &**msg {
                    Message::Agent(agent_msg) => {
                        agent_msg.content.iter().any(|c| match c {
                            AgentMessageContent::Text(t) => t.contains("I cannot assist with that"),
                            _ => false,
                        })
                    }
                    _ => false,
                }),
                "refusal must preserve the flushed assistant message and not truncate it"
            );
        });
    }

    #[gpui::test]
    async fn test_watchdog_finalizes_stalled_turn(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_watchdog_timeout(Duration::from_millis(100));
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Start turn"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(thread.is_turn_running());
            assert!(!thread.is_turn_complete());
        });

        cx.update(|cx| {
            thread.update(cx, |thread, _cx| {
                if let Some(turn) = thread.running_turn.as_mut() {
                    turn.watchdog_handle.set_streaming(false);
                }
            });
        });

        cx.background_executor
            .timer(Duration::from_millis(200))
            .await;
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(!thread.is_turn_running());
            assert!(thread.is_turn_complete());

            let messages = &thread.messages;
            let last_msg = messages.last().expect("expected at least one message");
            let Message::Agent(agent_msg) = &**last_msg else {
                panic!("expected agent message for error entry");
            };
            let text = agent_msg
                .content
                .iter()
                .find_map(|c| {
                    if let AgentMessageContent::Text(t) = c {
                        Some(t)
                    } else {
                        None
                    }
                })
                .expect("expected text content");
            assert!(
                text.contains("Turn timed out"),
                "expected timeout error entry: {text}"
            );
        });
    }

    #[gpui::test]
    async fn test_watchdog_disabled_when_zero_timeout(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_watchdog_timeout(Duration::ZERO);
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Start turn"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(thread.is_turn_running());
            assert!(!thread.is_turn_complete());
        });

        cx.update(|cx| {
            thread.update(cx, |thread, _cx| {
                if let Some(turn) = thread.running_turn.as_mut() {
                    turn.watchdog_handle.set_streaming(false);
                }
            });
        });

        // Advance clock significantly
        cx.background_executor.timer(Duration::from_secs(5)).await;
        cx.run_until_parked();

        // Turn must still be running because watchdog was disabled with Duration::ZERO
        thread.read_with(cx, |thread, _cx| {
            assert!(thread.is_turn_running());
            assert!(!thread.is_turn_complete());
        });
    }

    #[gpui::test]
    async fn test_thread_initializes_watchdog_timeout_from_settings(cx: &mut TestAppContext) {
        let (thread1, _, _) = setup_thread_for_test(cx).await;
        thread1.read_with(cx, |thread, _| {
            assert_eq!(
                thread.watchdog_timeout(),
                Duration::from_secs(agent_settings::DEFAULT_TURN_WATCHDOG_SECONDS)
            );
        });

        let thread2 = cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.turn_watchdog_seconds = Duration::from_secs(42);
            AgentSettings::override_global(settings, cx);

            let project = thread1.read(cx).project().clone();
            let project_context = thread1.read(cx).project_context().clone();
            let context_server_registry = thread1.read(cx).context_server_registry.clone();
            let templates = thread1.read(cx).templates.clone();

            cx.new(|cx| {
                Thread::new(
                    project,
                    project_context,
                    context_server_registry,
                    templates,
                    None,
                    cx,
                )
            })
        });

        thread2.read_with(cx, |thread, _| {
            assert_eq!(thread.watchdog_timeout(), Duration::from_secs(42));
        });
    }

    #[gpui::test]
    async fn test_watchdog_does_not_fire_on_active_turn(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_watchdog_timeout(Duration::from_millis(150));
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Start turn"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();
        assert!(thread.read_with(cx, |thread, _| thread.is_turn_running()));

        cx.background_executor
            .timer(Duration::from_millis(75))
            .await;
        fake.send_last_text(&model, "Hello");
        cx.run_until_parked();
        assert!(thread.read_with(cx, |thread, _| thread.is_turn_running()));

        cx.background_executor
            .timer(Duration::from_millis(75))
            .await;
        fake.send_last_text(&model, " world");
        cx.run_until_parked();
        assert!(thread.read_with(cx, |thread, _| thread.is_turn_running()));

        fake.end_last(&model);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(!thread.is_turn_running());
            assert!(thread.is_turn_complete());

            let messages = &thread.messages;
            let last_msg = messages.last().expect("expected message");
            let Message::Agent(agent_msg) = &**last_msg else {
                panic!("expected agent message");
            };
            let text = agent_msg
                .content
                .iter()
                .find_map(|c| {
                    if let AgentMessageContent::Text(t) = c {
                        Some(t)
                    } else {
                        None
                    }
                })
                .expect("expected text content");
            assert_eq!(text, "Hello world");
        });
    }

    #[gpui::test]
    async fn test_watchdog_does_not_fire_during_silent_stream(cx: &mut TestAppContext) {
        let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
        let model = fake.model("fake");

        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.set_watchdog_timeout(Duration::from_millis(100));
            });
        });

        let _events = cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .send(ClientUserMessageId::new(), ["Start turn"], cx)
                    .unwrap()
            })
        });

        cx.run_until_parked();
        thread.read_with(cx, |thread, _cx| {
            assert!(thread.is_turn_running());
            assert!(!thread.is_turn_complete());
        });

        // The model stream is active but silent; watchdog must not fire while streaming.
        cx.background_executor
            .timer(Duration::from_millis(200))
            .await;
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(
                thread.is_turn_running(),
                "turn must not be finalized during silent stream"
            );
            assert!(!thread.is_turn_complete());
        });

        fake.send_last_text(&model, "Finished");
        fake.end_last(&model);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert!(!thread.is_turn_running());
            assert!(thread.is_turn_complete());
        });
    }
}
