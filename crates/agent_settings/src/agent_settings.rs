mod agent_graph;
mod agent_profile;
mod user_agents_md;

pub use agent_graph::{check_delegation, child_remaining_budget, validate_profiles};
pub use agent_profile::{Delegation, ProfileOrigin, TaskIsolation};

use std::cmp::Ordering::{Equal, Greater, Less};
use std::fmt;
use std::path::{Component, Path};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::Context as _;
use collections::{HashSet, IndexMap};
use fs::Fs;
use futures::channel::oneshot;
use gpui::{App, Pixels, SharedString, px};
use language_model::LanguageModel;
use project::DisableAiSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{
    DockPosition, DockSide, IntoGpui, LanguageModelParameters, LanguageModelSelection,
    NestedSubAgentsSettingsContent, NotifyWhenAgentWaiting, PlaySoundWhenAgentDone,
    RegisterSetting, Settings, SettingsContent, SettingsLocation, SettingsStore,
    SidebarDockPosition, SidebarSide, SpawnStepTimeoutSettingsContent,
    TerminalWatchdogSettingsContent, ThinkingBlockDisplay, ToolPermissionMode, WorktreeId,
    update_settings_file, update_settings_file_with_completion,
};
use util::ResultExt as _;

pub use crate::agent_profile::*;
pub use crate::user_agents_md::{UserAgentsMd, UserAgentsMdState, init as init_user_agents_md};
pub use settings::TaskLifecycleMode;

pub const SUMMARIZE_THREAD_PROMPT: &str = include_str!("prompts/summarize_thread_prompt.txt");
pub const SUMMARIZE_THREAD_DETAILED_PROMPT: &str =
    include_str!("prompts/summarize_thread_detailed_prompt.txt");
pub const COMPACTION_PROMPT: &str = include_str!("prompts/compaction_prompt.txt");

/// Bounds on the width of the threads list. They constrain the configured
/// default as well as the width the user drags to, so that no width the sidebar
/// can hold is able to crowd out the editor or collapse the list.
pub const THREADS_LIST_MIN_WIDTH: Pixels = px(200.0);
pub const THREADS_LIST_MAX_WIDTH: Pixels = px(800.0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelLayout {
    pub(crate) agent_dock: Option<DockPosition>,
    pub(crate) project_panel_dock: Option<DockSide>,
    pub(crate) outline_panel_dock: Option<DockSide>,
    pub(crate) collaboration_panel_dock: Option<DockPosition>,
    pub(crate) git_panel_dock: Option<DockPosition>,
}

impl PanelLayout {
    const AGENT: Self = Self {
        agent_dock: Some(DockPosition::Left),
        project_panel_dock: Some(DockSide::Right),
        outline_panel_dock: Some(DockSide::Right),
        collaboration_panel_dock: Some(DockPosition::Right),
        git_panel_dock: Some(DockPosition::Right),
    };

    const EDITOR: Self = Self {
        agent_dock: Some(DockPosition::Right),
        project_panel_dock: Some(DockSide::Left),
        outline_panel_dock: Some(DockSide::Left),
        collaboration_panel_dock: Some(DockPosition::Left),
        git_panel_dock: Some(DockPosition::Left),
    };

    pub fn is_agent_layout(&self) -> bool {
        *self == Self::AGENT
    }

    pub fn is_editor_layout(&self) -> bool {
        *self == Self::EDITOR
    }

    fn read_from(content: &SettingsContent) -> Self {
        Self {
            agent_dock: content.agent.as_ref().and_then(|a| a.dock),
            project_panel_dock: content.project_panel.as_ref().and_then(|p| p.dock),
            outline_panel_dock: content.outline_panel.as_ref().and_then(|p| p.dock),
            collaboration_panel_dock: content.collaboration_panel.as_ref().and_then(|p| p.dock),
            git_panel_dock: content.git_panel.as_ref().and_then(|p| p.dock),
        }
    }

    fn write_to(&self, settings: &mut SettingsContent) {
        settings.agent.get_or_insert_default().dock = self.agent_dock;
        settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        settings.collaboration_panel.get_or_insert_default().dock = self.collaboration_panel_dock;
        settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
    }

    fn write_diff_to(&self, current_merged: &PanelLayout, settings: &mut SettingsContent) {
        if self.agent_dock != current_merged.agent_dock {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if self.project_panel_dock != current_merged.project_panel_dock {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if self.outline_panel_dock != current_merged.outline_panel_dock {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if self.collaboration_panel_dock != current_merged.collaboration_panel_dock {
            settings.collaboration_panel.get_or_insert_default().dock =
                self.collaboration_panel_dock;
        }
        if self.git_panel_dock != current_merged.git_panel_dock {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }

    fn backfill_to(&self, user_layout: &PanelLayout, settings: &mut SettingsContent) {
        if user_layout.agent_dock.is_none() {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if user_layout.project_panel_dock.is_none() {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if user_layout.outline_panel_dock.is_none() {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if user_layout.collaboration_panel_dock.is_none() {
            settings.collaboration_panel.get_or_insert_default().dock =
                self.collaboration_panel_dock;
        }
        if user_layout.git_panel_dock.is_none() {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowLayout {
    Editor(Option<PanelLayout>),
    Agent(Option<PanelLayout>),
    Custom(PanelLayout),
}

impl WindowLayout {
    pub fn agent() -> Self {
        Self::Agent(None)
    }

    pub fn editor() -> Self {
        Self::Editor(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AutoCompactThreshold {
    /// Compact once the context window is at least this full, as a fraction in
    /// the range `(0.0, 1.0]`.
    Percentage(f64),
    /// Compact once at least this many tokens have been used.
    TokensUsed(u64),
    /// Compact once fewer than this many tokens remain in the context window.
    TokensRemaining(u64),
}

impl AutoCompactThreshold {
    /// The threshold used when none is configured, or when the configured value
    /// is invalid (90% of the context window).
    pub const DEFAULT: Self = Self::Percentage(0.9);
}

impl fmt::Display for AutoCompactThreshold {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Percentage(percent) => write!(formatter, "{}%", percent * 100.0),
            Self::TokensUsed(tokens) => write!(formatter, "{tokens}"),
            Self::TokensRemaining(tokens) => write!(formatter, "-{tokens}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoCompactSettings {
    pub enabled: bool,
    pub threshold: AutoCompactThreshold,
}

/// Compiled `agent.nested_sub_agents` settings, controlling whether and how
/// deeply sub-agents can spawn further sub-agents via `spawn_agent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NestedSubAgentsSettings {
    pub enabled: bool,
    pub max_depth: u8,
    pub max_concurrent: u32,
}

const MIN_NESTED_MAX_DEPTH: u32 = 1;
const MAX_NESTED_MAX_DEPTH: u32 = 5;
const DEFAULT_NESTED_MAX_DEPTH: u32 = 1;
const MIN_NESTED_MAX_CONCURRENT: u32 = 1;
const MAX_NESTED_MAX_CONCURRENT: u32 = 32;
const DEFAULT_NESTED_MAX_CONCURRENT: u32 = 16;

impl Default for NestedSubAgentsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_depth: DEFAULT_NESTED_MAX_DEPTH as u8,
            max_concurrent: DEFAULT_NESTED_MAX_CONCURRENT,
        }
    }
}

impl NestedSubAgentsSettings {
    fn from_content(content: Option<&NestedSubAgentsSettingsContent>) -> Self {
        let Some(content) = content else {
            return Self::default();
        };
        Self {
            enabled: content.enabled.unwrap_or(true),
            max_depth: clamp_nested_setting(
                content.max_depth,
                MIN_NESTED_MAX_DEPTH,
                MAX_NESTED_MAX_DEPTH,
                DEFAULT_NESTED_MAX_DEPTH,
                "agent.nested_sub_agents.max_depth",
            ) as u8,
            max_concurrent: clamp_nested_setting(
                content.max_concurrent,
                MIN_NESTED_MAX_CONCURRENT,
                MAX_NESTED_MAX_CONCURRENT,
                DEFAULT_NESTED_MAX_CONCURRENT,
                "agent.nested_sub_agents.max_concurrent",
            ),
        }
    }

    /// Whether an agent at `depth` (0 = root) may be given the `spawn_agent`
    /// tool. The root agent always keeps it; sub-agents only while nesting is
    /// enabled and the depth limit hasn't been reached.
    pub fn spawn_agent_enabled_for_depth(&self, depth: u8) -> bool {
        depth == 0 || (self.enabled && u32::from(depth) < u32::from(self.max_depth))
    }
}

fn clamp_nested_setting(
    value: Option<u32>,
    min: u32,
    max: u32,
    default: u32,
    setting_name: &str,
) -> u32 {
    let value = value.unwrap_or(default);
    if value < min {
        log::warn!("{setting_name} value {value} is below the minimum; clamping to {min}");
        min
    } else if value > max {
        log::warn!("{setting_name} value {value} is above the maximum; clamping to {max}");
        max
    } else {
        value
    }
}

fn parse_auto_compact_threshold(raw: &str) -> anyhow::Result<AutoCompactThreshold> {
    let trimmed = raw.trim();
    if let Some(percent) = trimmed.strip_suffix('%') {
        let value: f64 = percent
            .trim_end()
            .parse()
            .with_context(|| format!("invalid auto_compact threshold percentage {raw:?}"))?;
        anyhow::ensure!(
            value > 0.0 && value <= 100.0,
            "auto_compact threshold percentage must be between 0% and 100%, got {raw:?}"
        );
        Ok(AutoCompactThreshold::Percentage(value / 100.0))
    } else {
        let tokens: i64 = trimmed.parse().with_context(|| {
            format!(
                "invalid auto_compact threshold {raw:?}; \
                 expected a percentage like \"90%\" or an integer number of tokens"
            )
        })?;
        match tokens.cmp(&0) {
            Greater => Ok(AutoCompactThreshold::TokensUsed(tokens as u64)),
            Less => Ok(AutoCompactThreshold::TokensRemaining(tokens.unsigned_abs())),
            Equal => {
                anyhow::bail!("auto_compact threshold of 0 is not valid")
            }
        }
    }
}

/// Default value of `agent.task_graph_server_id`: the `context_servers` key
/// the agent task panel uses to find the task graph MCP server.
pub const DEFAULT_TASK_GRAPH_SERVER_ID: &str = "tgs";

/// Default limit on concurrently existing task worktrees.
pub const DEFAULT_TASK_WORKTREE_LIMIT: usize = 3;

/// Minimum allowed limit on concurrently existing task worktrees.
pub const MIN_TASK_WORKTREE_LIMIT: usize = 1;

/// Default setting for whether language servers should start in task worktrees.
pub const DEFAULT_TASK_WORKTREE_LANGUAGE_SERVERS: bool = true;

/// Default maximum bytes returned by the fetch tool before output is truncated (100 KB).
pub const DEFAULT_FETCH_MAX_BYTES: usize = 100 * 1024;

/// Default task lifecycle mode: runtime-managed lifecycle actions.
pub const DEFAULT_TASK_LIFECYCLE_MODE: TaskLifecycleMode = TaskLifecycleMode::Runtime;

/// Default setting for whether to auto-commit task worktree at session end.
pub const DEFAULT_COMMIT_ON_SESSION_END: bool = true;

/// Default setting for whether to auto-cleanup task worktrees.
pub const DEFAULT_CLEANUP: bool = true;

/// Default setting for whether to register task metadata with the task graph server.
pub const DEFAULT_REGISTER_METADATA: bool = true;

/// Default setting for whether to publish task ref artifacts upon merge.
pub const DEFAULT_PUBLISH_REF_ARTIFACT: bool = true;

/// Default setting for whether to delete goal branches on goal graduation.
pub const DEFAULT_DELETE_GOAL_BRANCHES_ON_GRADUATION: bool = true;

/// Default setting for whether to delete task branches on goal graduation.
pub const DEFAULT_DELETE_TASK_BRANCHES_ON_GRADUATION: bool = true;

/// Clamps a configured `task_worktree_limit`.
///
/// A value of 0 is invalid and will be clamped to the minimum of 1.
/// Values greater than 0 are preserved.
/// `None` defaults to `DEFAULT_TASK_WORKTREE_LIMIT` (3).
pub fn clamp_task_worktree_limit(limit: Option<usize>) -> usize {
    match limit {
        Some(0) => {
            log::warn!("agent.task_worktree_limit of 0 is invalid; clamping to minimum of 1");
            MIN_TASK_WORKTREE_LIMIT
        }
        Some(limit) => limit.max(MIN_TASK_WORKTREE_LIMIT),
        None => DEFAULT_TASK_WORKTREE_LIMIT,
    }
}

pub const MIN_TIMEOUT_SECONDS: u64 = 5;
pub const DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS: u64 = 120;
pub const DEFAULT_COMMIT_TIMEOUT_SECONDS: u64 = 300;
pub const DEFAULT_CLEANUP_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_DIFF_TIMEOUT_SECONDS: u64 = 30;
pub const DEFAULT_SEND_WATCHDOG_SECONDS: u64 = 30;
pub const DEFAULT_TURN_WATCHDOG_SECONDS: u64 = 120;

pub const DEFAULT_SPAWN_STEP_TASK_GRAPH_TIMEOUT_SECONDS: u64 = DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS;
pub const DEFAULT_SPAWN_STEP_COMMIT_TIMEOUT_SECONDS: u64 = DEFAULT_COMMIT_TIMEOUT_SECONDS;
pub const DEFAULT_SPAWN_STEP_CLEANUP_TIMEOUT_SECONDS: u64 = DEFAULT_CLEANUP_TIMEOUT_SECONDS;
pub const DEFAULT_SPAWN_STEP_DIFF_TIMEOUT_SECONDS: u64 = DEFAULT_DIFF_TIMEOUT_SECONDS;

/// Clamps a configured timeout setting in seconds to a `Duration`.
///
/// A value of 0 disables the timeout (returns `Duration::ZERO`) without warning.
/// Values between 1 and 4 seconds are below `MIN_TIMEOUT_SECONDS` (5) and will be clamped to 5 seconds with a warning.
/// Values 5 seconds and above are preserved.
/// `None` falls back to the provided `default` seconds.
pub fn clamp_timeout_seconds(setting_name: &str, value: Option<u64>, default: u64) -> Duration {
    match value {
        Some(0) => Duration::ZERO,
        Some(val @ 1..=4) => {
            log::warn!(
                "agent.{setting_name} of {val}s is below minimum {MIN_TIMEOUT_SECONDS}s; clamping to {MIN_TIMEOUT_SECONDS}s"
            );
            Duration::from_secs(MIN_TIMEOUT_SECONDS)
        }
        Some(val) => Duration::from_secs(val),
        None => Duration::from_secs(default),
    }
}

/// Settings for timeouts of spawn sub-steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnStepTimeoutSettings {
    pub task_graph: Duration,
    pub commit: Duration,
    pub cleanup: Duration,
    pub diff: Duration,
}

impl Default for SpawnStepTimeoutSettings {
    fn default() -> Self {
        Self {
            task_graph: Duration::from_secs(DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS),
            commit: Duration::from_secs(DEFAULT_COMMIT_TIMEOUT_SECONDS),
            cleanup: Duration::from_secs(DEFAULT_CLEANUP_TIMEOUT_SECONDS),
            diff: Duration::from_secs(DEFAULT_DIFF_TIMEOUT_SECONDS),
        }
    }
}

impl SpawnStepTimeoutSettings {
    pub fn from_content(content: Option<&SpawnStepTimeoutSettingsContent>) -> Self {
        Self {
            task_graph: clamp_timeout_seconds(
                "spawn_step_timeout_seconds.task_graph",
                content.and_then(|c| c.task_graph),
                DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS,
            ),
            commit: clamp_timeout_seconds(
                "spawn_step_timeout_seconds.commit",
                content.and_then(|c| c.commit),
                DEFAULT_COMMIT_TIMEOUT_SECONDS,
            ),
            cleanup: clamp_timeout_seconds(
                "spawn_step_timeout_seconds.cleanup",
                content.and_then(|c| c.cleanup),
                DEFAULT_CLEANUP_TIMEOUT_SECONDS,
            ),
            diff: clamp_timeout_seconds(
                "spawn_step_timeout_seconds.diff",
                content.and_then(|c| c.diff),
                DEFAULT_DIFF_TIMEOUT_SECONDS,
            ),
        }
    }
}

pub const DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS: u64 = 0;
pub const MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS: u64 = 60;

/// Clamps a configured task worktree retention timeout in seconds to a `Duration`.
///
/// A value of 0 disables the retention window (returns `Duration::ZERO`).
/// Values between 1 and 59 seconds are below the minimum of 60 seconds and will be clamped to 60 seconds with a warning.
/// Values 60 seconds and above are preserved.
/// `None` defaults to `DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS` (0 seconds).
pub fn clamp_task_worktree_retention_timeout_seconds(value: Option<u64>) -> Duration {
    match value {
        Some(0) => Duration::ZERO,
        Some(val) if val < MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS => {
            log::warn!(
                "agent.task_worktree_retention_timeout_seconds of {val}s is below minimum {MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS}s; clamping to {MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS}s"
            );
            Duration::from_secs(MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS)
        }
        Some(val) => Duration::from_secs(val),
        None => Duration::from_secs(DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS),
    }
}

pub const DEFAULT_TERMINAL_WATCHDOG_ENABLED: bool = true;
pub const DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_TERMINAL_WATCHDOG_IDLE_CPU_THRESHOLD_PERCENT: f32 = 5.0;
pub const DEFAULT_TERMINAL_WATCHDOG_HARD_TIMEOUT_MS: u64 = 3_600_000;
pub const DEFAULT_TERMINAL_WATCHDOG_POLL_INTERVAL_MS: u64 = 5000;
pub const MIN_TERMINAL_WATCHDOG_POLL_INTERVAL_MS: u64 = 250;
pub const DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_NO_PROBE_MS: u64 = 600_000;

/// Settings for the agent terminal tool watchdog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalWatchdogSettings {
    pub enabled: bool,
    pub idle_timeout_ms: Option<u64>,
    pub idle_cpu_threshold_percent: f32,
    pub hard_timeout_ms: Option<u64>,
    pub poll_interval_ms: u64,
    pub idle_timeout_no_probe_ms: u64,
}

impl Default for TerminalWatchdogSettings {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_TERMINAL_WATCHDOG_ENABLED,
            idle_timeout_ms: Some(DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_MS),
            idle_cpu_threshold_percent: DEFAULT_TERMINAL_WATCHDOG_IDLE_CPU_THRESHOLD_PERCENT,
            hard_timeout_ms: Some(DEFAULT_TERMINAL_WATCHDOG_HARD_TIMEOUT_MS),
            poll_interval_ms: DEFAULT_TERMINAL_WATCHDOG_POLL_INTERVAL_MS,
            idle_timeout_no_probe_ms: DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_NO_PROBE_MS,
        }
    }
}

impl TerminalWatchdogSettings {
    pub fn from_content(content: Option<&TerminalWatchdogSettingsContent>) -> Self {
        let Some(content) = content else {
            return Self::default();
        };

        Self {
            enabled: content.enabled.unwrap_or(DEFAULT_TERMINAL_WATCHDOG_ENABLED),
            idle_timeout_ms: match content.idle_timeout_ms {
                None => Some(DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_MS),
                Some(inner) => inner,
            },
            idle_cpu_threshold_percent: content
                .idle_cpu_threshold_percent
                .unwrap_or(DEFAULT_TERMINAL_WATCHDOG_IDLE_CPU_THRESHOLD_PERCENT),
            hard_timeout_ms: match content.hard_timeout_ms {
                None => Some(DEFAULT_TERMINAL_WATCHDOG_HARD_TIMEOUT_MS),
                Some(inner) => inner,
            },
            poll_interval_ms: content
                .poll_interval_ms
                .map(|interval| interval.max(MIN_TERMINAL_WATCHDOG_POLL_INTERVAL_MS))
                .unwrap_or(DEFAULT_TERMINAL_WATCHDOG_POLL_INTERVAL_MS),
            idle_timeout_no_probe_ms: content
                .idle_timeout_no_probe_ms
                .unwrap_or(DEFAULT_TERMINAL_WATCHDOG_IDLE_TIMEOUT_NO_PROBE_MS),
        }
    }
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct AgentSettings {
    pub enabled: bool,
    pub button: bool,
    pub task_button: bool,
    pub dock: DockPosition,
    pub task_dock: DockPosition,
    pub task_graph_server_id: String,
    pub flexible: bool,
    pub task_flexible: bool,
    pub max_idle_retained_threads: usize,
    pub threads_sidebar: ThreadsSidebarSettings,
    pub default_width: Pixels,
    pub default_height: Pixels,
    pub max_content_width: Option<Pixels>,
    pub default_model: Option<LanguageModelSelection>,
    pub subagent_model: Option<LanguageModelSelection>,
    pub inline_assistant_model: Option<LanguageModelSelection>,
    pub inline_assistant_use_streaming_tools: bool,
    pub commit_message_model: Option<LanguageModelSelection>,
    pub commit_message_include_project_rules: bool,
    pub commit_message_instructions: Option<String>,
    pub thread_title_template: Option<String>,
    pub task_contract_template: Option<String>,
    pub system_prompt_template: Option<String>,
    pub thread_summary_model: Option<LanguageModelSelection>,
    pub compaction_model: Option<LanguageModelSelection>,
    pub inline_alternatives: Vec<LanguageModelSelection>,
    pub favorite_models: Vec<LanguageModelSelection>,
    pub default_profile: AgentProfileId,
    pub profiles: IndexMap<AgentProfileId, AgentProfileSettings>,
    /// Whether agent profiles defined in subdirectory settings files are also
    /// visible at the worktree root.
    ///
    /// Default: false
    pub include_subdirectory_profiles: bool,
    pub nested_sub_agents: NestedSubAgentsSettings,

    pub notify_when_agent_waiting: NotifyWhenAgentWaiting,
    pub play_sound_when_agent_done: PlaySoundWhenAgentDone,
    pub prevent_idle_sleep: bool,
    pub single_file_review: bool,
    pub model_parameters: Vec<LanguageModelParameters>,
    pub auto_compact: AutoCompactSettings,
    pub enable_feedback: bool,
    pub expand_edit_card: bool,
    pub expand_terminal_card: bool,
    pub terminal_init_command: Option<String>,
    pub terminal_wrapper_command: Option<String>,
    pub terminal_watchdog: TerminalWatchdogSettings,
    pub thinking_display: ThinkingBlockDisplay,
    pub cancel_generation_on_terminal_stop: bool,
    pub use_modifier_to_send: bool,
    pub message_editor_min_lines: usize,
    pub show_turn_stats: bool,
    pub show_merge_conflict_indicator: bool,
    pub tool_permissions: ToolPermissions,
    pub sandbox_permissions: SandboxPermissions,
    /// Maximum number of concurrently existing task worktrees in the pool.
    ///
    /// Spawning a new task worktree acquires a slot in this bounded pool.
    /// When full, the runtime first attempts LRU eviction of safe inactive
    /// worktrees (no active sessions, no unrecovered commit error, salvaged dirty edits).
    /// If the pool remains saturated, creation requests wait in a FIFO queue until a slot frees.
    ///
    /// A value of 0 is invalid and will be clamped to the minimum of 1.
    ///
    /// Default: 3
    pub task_worktree_limit: usize,
    /// Timeouts for spawn sub-steps.
    pub spawn_step_timeout_seconds: SpawnStepTimeoutSettings,
    /// Timeout for sending messages to a subagent before watchdog triggers.
    pub send_watchdog_seconds: Duration,
    /// Timeout for a turn before watchdog triggers.
    pub turn_watchdog_seconds: Duration,
    /// Whether language servers should be started for task worktrees by default.
    ///
    /// Individual profiles can override this via `task_worktree_language_servers`.
    ///
    /// Default: true
    pub task_worktree_language_servers: bool,
    /// Maximum bytes returned by the fetch tool before output is truncated.
    ///
    /// Default: 102400 (100 KB)
    pub fetch_max_bytes: usize,
    /// The task lifecycle management mode ("runtime" or "agent").
    ///
    /// Default: "runtime"
    pub task_lifecycle_mode: TaskLifecycleMode,
    /// Whether to automatically commit task worktrees at session end.
    ///
    /// Default: true
    pub commit_on_session_end: bool,
    /// Whether to automatically clean up and evict task worktrees.
    ///
    /// Default: true
    pub cleanup: bool,
    /// Whether to automatically register task metadata in the task graph server.
    ///
    /// Default: true
    pub register_metadata: bool,
    /// Whether to publish task ref artifacts to the task graph server upon merge.
    ///
    /// Default: true
    pub publish_ref_artifact: bool,
    /// Whether to delete the goal branch when cleaning up a graduated goal.
    ///
    /// Default: true
    pub delete_goal_branches_on_graduation: bool,
    /// Whether to delete task branches when cleaning up a graduated goal.
    ///
    /// Default: true
    pub delete_task_branches_on_graduation: bool,
    /// Base branch to target when preparing goal graduation.
    ///
    /// Default: null
    pub goal_graduation_base_branch: Option<String>,
    /// Timeout window in seconds after host task completion before task worktree can be cleaned up or evicted.
    ///
    /// A value of 0 disables the retention window (returns Duration::ZERO).
    /// Values between 1 and 59 seconds are below the minimum of 60 seconds and will be clamped to 60 seconds.
    ///
    /// Default: 0
    pub task_worktree_retention_timeout_seconds: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadsSidebarSettings {
    pub auto_open: bool,
    pub position: SidebarDockPosition,
    pub default_width: Pixels,
}

impl AgentSettings {
    pub fn enabled(&self, cx: &App) -> bool {
        self.enabled && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn temperature_for_model(model: &LanguageModel, cx: &App) -> Option<f32> {
        let settings = Self::get_global(cx);
        for setting in settings.model_parameters.iter().rev() {
            if let Some(provider) = &setting.provider
                && provider.0 != model.provider_id().0
            {
                continue;
            }
            if let Some(setting_model) = &setting.model
                && *setting_model != model.id().0
            {
                continue;
            }
            return setting.temperature;
        }
        return None;
    }

    pub fn system_prompt_template_for_model(model: &LanguageModel, cx: &App) -> Option<String> {
        let settings = Self::get_global(cx);
        for setting in settings.model_parameters.iter().rev() {
            let Some(template) = &setting.system_prompt_template else {
                continue;
            };
            if let Some(provider) = &setting.provider
                && provider.0 != model.provider_id().0
            {
                continue;
            }
            if let Some(setting_model) = &setting.model
                && *setting_model != model.id().0
            {
                continue;
            }
            return Some(template.clone());
        }
        None
    }

    pub fn custom_instructions_for_model(model: &LanguageModel, cx: &App) -> Option<String> {
        let settings = Self::get_global(cx);
        for setting in settings.model_parameters.iter().rev() {
            let Some(custom_instructions) = &setting.custom_instructions else {
                continue;
            };
            if let Some(provider) = &setting.provider
                && provider.0 != model.provider_id().0
            {
                continue;
            }
            if let Some(setting_model) = &setting.model
                && *setting_model != model.id().0
            {
                continue;
            }
            return Some(custom_instructions.clone());
        }
        None
    }

    /// Returns the fully resolved prompt used for thread title generation.
    ///
    /// A custom template (`thread_title_template`) that is successfully read
    /// completely replaces the default prompt. If the template cannot be read,
    /// a warning is logged and the default prompt is used instead.
    pub fn thread_title_prompt(&self, worktree_root: Option<&Path>) -> Option<String> {
        if let Some(template_path) = self
            .thread_title_template
            .as_deref()
            .filter(|path| !path.trim().is_empty())
        {
            match crate::read_prompt_file(template_path, worktree_root) {
                Some(content) if !content.trim().is_empty() => {
                    return Some(content.trim().to_string());
                }
                _ => log::warn!("failed to read custom thread title template from {template_path}"),
            }
        }

        None
    }

    pub fn sidebar_side(&self) -> SidebarSide {
        match self.threads_sidebar.position {
            SidebarDockPosition::Left => SidebarSide::Left,
            SidebarDockPosition::Right => SidebarSide::Right,
        }
    }

    pub fn set_message_editor_max_lines(&self) -> usize {
        self.message_editor_min_lines * 2
    }

    pub fn favorite_model_ids(&self) -> HashSet<SharedString> {
        self.favorite_models
            .iter()
            .map(|sel| SharedString::from(format!("{}/{}", sel.provider.0, sel.model)))
            .collect()
    }
}

pub fn language_model_to_selection(
    model: &LanguageModel,
    override_selection: Option<&LanguageModelSelection>,
) -> LanguageModelSelection {
    let provider = model.provider_id().0.to_string().into();
    let model_name = model.id().0.to_string();
    match override_selection {
        Some(current) => LanguageModelSelection {
            provider,
            model: model_name,
            enable_thinking: current.enable_thinking && model.supports_thinking(),
            effort: current
                .effort
                .clone()
                .filter(|value| {
                    model
                        .supported_effort_levels()
                        .iter()
                        .any(|level| level.value.as_ref() == value.as_str())
                })
                .or_else(|| {
                    model
                        .default_effort_level()
                        .map(|effort| effort.value.to_string())
                }),
            speed: current.speed.filter(|_| model.supports_fast_mode()),
        },
        None => LanguageModelSelection {
            provider,
            model: model_name,
            enable_thinking: model.supports_thinking(),
            effort: model
                .default_effort_level()
                .map(|effort| effort.value.to_string()),
            speed: None,
        },
    }
}

impl AgentSettings {
    pub fn get_layout(cx: &App) -> WindowLayout {
        let store = cx.global::<SettingsStore>();
        let merged = store.merged_settings();
        let user_layout = store
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();
        let merged_layout = PanelLayout::read_from(merged);

        if merged_layout.is_agent_layout() {
            return WindowLayout::Agent(Some(user_layout));
        }

        if merged_layout.is_editor_layout() {
            return WindowLayout::Editor(Some(user_layout));
        }

        WindowLayout::Custom(user_layout)
    }

    /// Returns the agent settings scoped to the project's visible worktrees,
    /// or global settings if the project has no worktrees.
    pub fn get_for_project<'a>(project: &project::Project, cx: &'a gpui::App) -> &'a Self {
        let location = project
            .visible_worktrees(cx)
            .next()
            .map(|w| SettingsLocation {
                worktree_id: w.read(cx).id(),
                path: util::rel_path::RelPath::empty(),
            });
        Self::get(location, cx)
    }

    /// Returns the agent settings for a specific worktree, or global settings if None.
    pub fn get_for_worktree(worktree_id: Option<WorktreeId>, cx: &gpui::App) -> &Self {
        let location = worktree_id.map(|worktree_id| SettingsLocation {
            worktree_id,
            path: util::rel_path::RelPath::empty(),
        });
        Self::get(location, cx)
    }

    pub fn backfill_editor_layout(fs: Arc<dyn Fs>, cx: &App) {
        let user_layout = cx
            .global::<SettingsStore>()
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();

        update_settings_file(fs, cx, move |settings, _cx| {
            PanelLayout::EDITOR.backfill_to(&user_layout, settings);
        });
    }

    pub fn set_layout(
        layout: WindowLayout,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let merged = PanelLayout::read_from(cx.global::<SettingsStore>().merged_settings());

        match layout {
            WindowLayout::Agent(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::AGENT.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Editor(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::EDITOR.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Agent(Some(saved))
            | WindowLayout::Editor(Some(saved))
            | WindowLayout::Custom(saved) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    saved.write_to(settings);
                })
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfileId(pub Arc<str>);

impl AgentProfileId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AgentProfileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Default for AgentProfileId {
    fn default() -> Self {
        Self("write".into())
    }
}

/// Persistent "allow always" sandbox grants for agent-run terminal commands.
///
/// Coverage decisions for these grants are made in
/// `agent::sandboxing::ThreadSandboxGrants::covers_with_persistent`, which
/// combines them with the in-memory per-thread grants. `write_paths` are
/// stored as minimal, lexically-normalized subtrees (see
/// [`compile_sandbox_permissions`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPermissions {
    /// Allow sandboxed commands to reach any host over the network.
    pub allow_all_hosts: bool,
    /// Hosts sandboxed commands may always reach, in canonical form (exact
    /// hostnames or leading-`*.` subdomain wildcards). Parsed/validated where
    /// consumed (`agent::sandboxing`).
    pub network_hosts: Vec<String>,
    pub allow_fs_write_all: bool,
    /// Persistently run agent terminal commands outside the OS sandbox. This is
    /// the model-facing "off switch": when set, the sandboxed terminal tool is
    /// not exposed and the system prompt omits the sandbox section, so the
    /// model uses the plain `terminal` tool (on Windows, WSL sandbox setup is
    /// skipped). Distinct from the model-requested `unsandboxed: true` escape
    /// approved "once" or "for this thread", which keeps the sandboxed
    /// tool/prompt in place — see `agent::sandboxing`.
    pub allow_unsandboxed: bool,
    /// Directory subtree grants, each paired with the canonical
    /// (symlink-resolved) target established when the grant was approved.
    pub write_paths: Vec<settings::GrantedWritePath>,
    /// Whether sandbox escalation prompts warn about domains or write paths
    /// that contain potentially confusable Unicode characters (homoglyphs,
    /// invisible characters, or bidirectional overrides). Enabled by default.
    pub warn_confusable_unicode: bool,
    /// Whether to warn (Windows/WSL only) when a sandbox grant targets a file on
    /// a Windows-hosted (DrvFs) filesystem, whose sandbox-integrity guarantees
    /// are weaker than a distro-native filesystem. Enabled by default.
    pub warn_ntfs_grants: bool,
}

impl Default for SandboxPermissions {
    fn default() -> Self {
        Self {
            allow_all_hosts: false,
            network_hosts: Vec::new(),
            allow_fs_write_all: false,
            allow_unsandboxed: false,
            write_paths: Vec::new(),
            // The confusable-Unicode warning is a safety net, so it defaults on.
            warn_confusable_unicode: true,
            // The weaker-guarantee warning for Windows-hosted grants defaults on.
            warn_ntfs_grants: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolPermissions {
    /// Global default permission when no tool-specific rules or patterns match.
    pub default: ToolPermissionMode,
    pub tools: collections::HashMap<Arc<str>, ToolRules>,
}

impl ToolPermissions {
    /// Converts compiled tool permissions back into content representation.
    pub fn to_content(&self) -> settings::ToolPermissionsContent {
        let tools = self
            .tools
            .iter()
            .map(|(tool_name, rules)| {
                let always_allow = if rules.always_allow.is_empty() {
                    None
                } else {
                    Some(settings::ExtendingVec(
                        rules
                            .always_allow
                            .iter()
                            .map(|r| settings::ToolRegexRule {
                                pattern: r.pattern.clone(),
                                case_sensitive: if r.case_sensitive { Some(true) } else { None },
                            })
                            .collect(),
                    ))
                };
                let always_deny = if rules.always_deny.is_empty() {
                    None
                } else {
                    Some(settings::ExtendingVec(
                        rules
                            .always_deny
                            .iter()
                            .map(|r| settings::ToolRegexRule {
                                pattern: r.pattern.clone(),
                                case_sensitive: if r.case_sensitive { Some(true) } else { None },
                            })
                            .collect(),
                    ))
                };
                let always_confirm = if rules.always_confirm.is_empty() {
                    None
                } else {
                    Some(settings::ExtendingVec(
                        rules
                            .always_confirm
                            .iter()
                            .map(|r| settings::ToolRegexRule {
                                pattern: r.pattern.clone(),
                                case_sensitive: if r.case_sensitive { Some(true) } else { None },
                            })
                            .collect(),
                    ))
                };
                let write_scopes = rules.write_scopes.as_ref().map(|ws| ws.scopes.clone());
                (
                    tool_name.clone(),
                    settings::ToolRulesContent {
                        default: rules.default,
                        always_allow,
                        always_deny,
                        always_confirm,
                        write_scopes,
                    },
                )
            })
            .collect();

        settings::ToolPermissionsContent {
            default: Some(self.default),
            tools,
        }
    }

    /// Returns all invalid regex patterns across all tools.
    pub fn invalid_patterns(&self) -> Vec<&InvalidRegexPattern> {
        self.tools
            .values()
            .flat_map(|rules| rules.invalid_patterns.iter())
            .collect()
    }

    /// Returns true if any tool has invalid regex patterns.
    pub fn has_invalid_patterns(&self) -> bool {
        self.tools
            .values()
            .any(|rules| !rules.invalid_patterns.is_empty())
    }
}

/// Represents a regex pattern that failed to compile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidRegexPattern {
    /// The pattern string that failed to compile.
    pub pattern: String,
    /// Which rule list this pattern was in (e.g., "always_deny", "always_allow",
    /// "always_confirm", "write_scopes").
    pub rule_type: String,
    /// The error message from the regex compiler.
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolRules {
    pub default: Option<ToolPermissionMode>,
    pub always_allow: Vec<CompiledRegex>,
    pub always_deny: Vec<CompiledRegex>,
    pub always_confirm: Vec<CompiledRegex>,
    pub write_scopes: Option<WriteScopes>,
    /// Patterns that failed to compile (regex rules or write-scope globs).
    /// If non-empty, tool calls should be blocked.
    pub invalid_patterns: Vec<InvalidRegexPattern>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WriteScopes {
    pub scopes: Vec<Arc<str>>,
    pub matcher: util::paths::PathMatcher,
}

impl WriteScopes {
    /// Compiles the scope globs. Returns an error describing the first
    /// invalid glob so callers can fail closed instead of silently dropping
    /// write restrictions.
    pub fn new(scopes: Vec<Arc<str>>) -> Result<Self, String> {
        let patterns: Vec<&str> = scopes.iter().map(|s| s.as_ref()).collect();
        let matcher = util::paths::PathMatcher::new(&patterns, util::paths::PathStyle::local())
            .map_err(|error| error.to_string())?;
        Ok(Self { scopes, matcher })
    }

    pub fn is_match(&self, path: &util::rel_path::RelPath) -> bool {
        self.matcher.is_match(path)
    }
}

#[derive(Clone)]
pub struct CompiledRegex {
    pub pattern: String,
    pub case_sensitive: bool,
    pub regex: regex::Regex,
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRegex")
            .field("pattern", &self.pattern)
            .field("case_sensitive", &self.case_sensitive)
            .finish()
    }
}

impl PartialEq for CompiledRegex {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern && self.case_sensitive == other.case_sensitive
    }
}

impl Eq for CompiledRegex {}

impl CompiledRegex {
    pub fn new(pattern: &str, case_sensitive: bool) -> Option<Self> {
        Self::try_new(pattern, case_sensitive).ok()
    }

    pub fn try_new(pattern: &str, case_sensitive: bool) -> Result<Self, regex::Error> {
        let regex = regex::RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()?;
        Ok(Self {
            pattern: pattern.to_string(),
            case_sensitive,
            regex,
        })
    }

    pub fn is_match(&self, input: &str) -> bool {
        self.regex.is_match(input)
    }
}

pub const HARDCODED_SECURITY_DENIAL_MESSAGE: &str = "Blocked by built-in security rule. This operation is considered too \
     harmful to be allowed, and cannot be overridden by settings.";

/// Security rules that are always enforced and cannot be overridden by any setting.
/// These protect against catastrophic operations like wiping filesystems.
pub struct HardcodedSecurityRules {
    pub terminal_deny: Vec<CompiledRegex>,
}

pub static HARDCODED_SECURITY_RULES: LazyLock<HardcodedSecurityRules> = LazyLock::new(|| {
    const FLAGS: &str = r"(--[a-zA-Z0-9][-a-zA-Z0-9_]*(=[^\s]*)?\s+|-[a-zA-Z]+\s+)*";
    const TRAILING_FLAGS: &str = r"(\s+--[a-zA-Z0-9][-a-zA-Z0-9_]*(=[^\s]*)?|\s+-[a-zA-Z]+)*\s*";

    HardcodedSecurityRules {
        terminal_deny: vec![
            // Recursive deletion of root - "rm -rf /", "rm -rf /*"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?/\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("hardcoded regex should compile"),
            // Recursive deletion of home via tilde - "rm -rf ~", "rm -rf ~/"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?~/?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("hardcoded regex should compile"),
            // Recursive deletion of home via env var - "rm -rf $HOME", "rm -rf ${HOME}"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?(\$HOME|\$\{{HOME\}})/?(\*)?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("hardcoded regex should compile"),
            // Recursive deletion of current directory - "rm -rf .", "rm -rf ./"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?\./?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("hardcoded regex should compile"),
            // Recursive deletion of parent directory - "rm -rf ..", "rm -rf ../"
            CompiledRegex::new(
                &format!(r"\brm\s+{FLAGS}(--\s+)?\.\./?\*?{TRAILING_FLAGS}$"),
                false,
            )
            .expect("hardcoded regex should compile"),
        ],
    }
});

/// Checks if input matches any hardcoded security rules that cannot be bypassed.
/// Returns the denial reason string if blocked, None otherwise.
///
/// `terminal_tool_name` should be the tool name used for the terminal tool
/// (e.g. `"terminal"`). `extracted_commands` can optionally provide parsed
/// sub-commands for chained command checking; callers with access to a shell
/// parser should extract sub-commands and pass them here.
pub fn check_hardcoded_security_rules(
    tool_name: &str,
    terminal_tool_name: &str,
    input: &str,
    extracted_commands: Option<&[String]>,
) -> Option<String> {
    if tool_name != terminal_tool_name {
        return None;
    }

    let rules = &*HARDCODED_SECURITY_RULES;
    let terminal_patterns = &rules.terminal_deny;

    if matches_hardcoded_patterns(input, terminal_patterns) {
        return Some(HARDCODED_SECURITY_DENIAL_MESSAGE.into());
    }

    if let Some(commands) = extracted_commands {
        for command in commands {
            if matches_hardcoded_patterns(command, terminal_patterns) {
                return Some(HARDCODED_SECURITY_DENIAL_MESSAGE.into());
            }
        }
    }

    None
}

fn matches_hardcoded_patterns(command: &str, patterns: &[CompiledRegex]) -> bool {
    for pattern in patterns {
        if pattern.is_match(command) {
            return true;
        }
    }

    for expanded in expand_rm_to_single_path_commands(command) {
        for pattern in patterns {
            if pattern.is_match(&expanded) {
                return true;
            }
        }
    }

    false
}

fn expand_rm_to_single_path_commands(command: &str) -> Vec<String> {
    let trimmed = command.trim();

    let first_token = trimmed.split_whitespace().next();
    if !first_token.is_some_and(|t| t.eq_ignore_ascii_case("rm")) {
        return vec![];
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let mut flags = Vec::new();
    let mut paths = Vec::new();
    let mut past_double_dash = false;

    for part in parts.iter().skip(1) {
        if !past_double_dash && *part == "--" {
            past_double_dash = true;
            flags.push(*part);
            continue;
        }
        if !past_double_dash && part.starts_with('-') {
            flags.push(*part);
        } else {
            paths.push(*part);
        }
    }

    let flags_str = if flags.is_empty() {
        String::new()
    } else {
        format!("{} ", flags.join(" "))
    };

    let mut results = Vec::new();
    for path in &paths {
        if path.starts_with('$') {
            let home_prefix = if path.starts_with("${HOME}") {
                Some("${HOME}")
            } else if path.starts_with("$HOME") {
                Some("$HOME")
            } else {
                None
            };

            if let Some(prefix) = home_prefix {
                let suffix = &path[prefix.len()..];
                if suffix.is_empty() {
                    results.push(format!("rm {flags_str}{path}"));
                } else if suffix.starts_with('/') {
                    let normalized_suffix = normalize_path(suffix);
                    let reconstructed = if normalized_suffix == "/" {
                        prefix.to_string()
                    } else {
                        format!("{prefix}{normalized_suffix}")
                    };
                    results.push(format!("rm {flags_str}{reconstructed}"));
                } else {
                    results.push(format!("rm {flags_str}{path}"));
                }
            } else {
                results.push(format!("rm {flags_str}{path}"));
            }
            continue;
        }

        let mut normalized = normalize_path(path);
        if normalized.is_empty() && !Path::new(path).has_root() {
            normalized = ".".to_string();
        }

        results.push(format!("rm {flags_str}{normalized}"));
    }

    results
}

pub fn normalize_path(raw: &str) -> String {
    let is_absolute = Path::new(raw).has_root();
    let mut components: Vec<&str> = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if components.last() == Some(&"..") {
                    components.push("..");
                } else if !components.is_empty() {
                    components.pop();
                } else if !is_absolute {
                    components.push("..");
                }
            }
            Component::Normal(segment) => {
                if let Some(s) = segment.to_str() {
                    components.push(s);
                }
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let joined = components.join("/");
    if is_absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

pub fn expand_model_selection(selection: LanguageModelSelection) -> LanguageModelSelection {
    selection
}

impl Settings for AgentSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let settings = Self::from_settings_without_subtree_locals(content);
        settings.validate_profiles();
        settings
    }

    fn from_settings_with_subtree_locals(
        content: &settings::SettingsContent,
        subtree_locals: &[&settings::SettingsContent],
    ) -> Self {
        let mut settings = Self::from_settings_without_subtree_locals(content);
        if settings.include_subdirectory_profiles {
            for subtree_local in subtree_locals {
                let Some(profiles) = subtree_local
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.profiles.as_ref())
                else {
                    continue;
                };
                for (id, profile) in profiles {
                    settings
                        .profiles
                        .entry(AgentProfileId(id.clone()))
                        .or_insert_with(|| profile.clone().into());
                }
            }
        }
        settings.validate_profiles();
        settings
    }
}

impl AgentSettings {
    fn from_settings_without_subtree_locals(content: &settings::SettingsContent) -> Self {
        let agent = content.agent.clone().unwrap();
        let threads_sidebar = agent.threads_sidebar.unwrap();

        let profiles: IndexMap<AgentProfileId, AgentProfileSettings> = agent
            .profiles
            .clone()
            .unwrap()
            .into_iter()
            .map(|(key, val)| (AgentProfileId(key), val.into()))
            .collect();

        Self {
            enabled: agent.enabled.unwrap(),
            button: agent.button.unwrap(),
            task_button: agent.task_button.unwrap_or(true),
            dock: agent.dock.unwrap(),
            task_dock: agent.task_dock.unwrap_or(DockPosition::Left),
            task_graph_server_id: agent
                .task_graph_server_id
                .filter(|server_id| !server_id.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_TASK_GRAPH_SERVER_ID.to_string()),
            max_idle_retained_threads: agent.max_idle_retained_threads.unwrap(),
            threads_sidebar: ThreadsSidebarSettings {
                auto_open: threads_sidebar.auto_open.unwrap(),
                position: threads_sidebar.position.unwrap(),
                // Clamped once here so that every reader gets a width the sidebar can
                // actually hold, rather than each call site having to remember to.
                default_width: threads_sidebar
                    .default_width
                    .unwrap()
                    .into_gpui()
                    .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH),
            },
            default_width: agent.default_width.unwrap().into_gpui(),
            default_height: agent.default_height.unwrap().into_gpui(),
            max_content_width: if agent.limit_content_width.unwrap() {
                Some(agent.max_content_width.unwrap().into_gpui())
            } else {
                None
            },
            flexible: agent.flexible.unwrap(),
            task_flexible: agent.task_flexible.unwrap_or(false),
            default_model: Some(expand_model_selection(agent.default_model.unwrap())),
            subagent_model: agent.subagent_model.map(expand_model_selection),
            inline_assistant_model: agent.inline_assistant_model.map(expand_model_selection),
            inline_assistant_use_streaming_tools: agent
                .inline_assistant_use_streaming_tools
                .unwrap_or(true),
            commit_message_include_project_rules: agent
                .commit_message_include_project_rules
                .unwrap(),
            commit_message_model: agent.commit_message_model.map(expand_model_selection),
            commit_message_instructions: agent.commit_message_instructions.clone(),
            thread_title_template: agent.thread_title_template.clone(),
            task_contract_template: agent.task_contract_template.clone(),
            system_prompt_template: agent.system_prompt_template.clone(),
            thread_summary_model: agent.thread_summary_model.map(expand_model_selection),
            compaction_model: agent.compaction_model.map(expand_model_selection),
            inline_alternatives: agent
                .inline_alternatives
                .unwrap_or_default()
                .into_iter()
                .map(expand_model_selection)
                .collect(),
            favorite_models: agent
                .favorite_models
                .into_iter()
                .map(expand_model_selection)
                .collect(),
            default_profile: AgentProfileId(agent.default_profile.unwrap()),
            profiles,
            include_subdirectory_profiles: agent.include_subdirectory_profiles.unwrap_or(false),
            nested_sub_agents: NestedSubAgentsSettings::from_content(
                agent.nested_sub_agents.as_ref(),
            ),

            notify_when_agent_waiting: agent.notify_when_agent_waiting.unwrap(),
            play_sound_when_agent_done: agent.play_sound_when_agent_done.unwrap_or_default(),
            prevent_idle_sleep: agent.prevent_idle_sleep.unwrap(),
            single_file_review: agent.single_file_review.unwrap(),
            model_parameters: agent.model_parameters,
            auto_compact: {
                let auto_compact = agent.auto_compact.unwrap();
                let threshold = parse_auto_compact_threshold(&auto_compact.threshold.unwrap().0)
                    .log_err()
                    .unwrap_or(AutoCompactThreshold::DEFAULT);
                AutoCompactSettings {
                    enabled: auto_compact.enabled.unwrap(),
                    threshold,
                }
            },
            enable_feedback: agent.enable_feedback.unwrap(),
            expand_edit_card: agent.expand_edit_card.unwrap(),
            expand_terminal_card: agent.expand_terminal_card.unwrap(),
            terminal_init_command: agent
                .terminal_init_command
                .filter(|command| !command.trim().is_empty()),
            terminal_wrapper_command: agent
                .terminal_wrapper_command
                .filter(|command| !command.trim().is_empty()),
            terminal_watchdog: TerminalWatchdogSettings::from_content(
                agent.terminal_watchdog.as_ref(),
            ),
            thinking_display: agent.thinking_display.unwrap(),
            cancel_generation_on_terminal_stop: agent.cancel_generation_on_terminal_stop.unwrap(),
            use_modifier_to_send: agent.use_modifier_to_send.unwrap(),
            message_editor_min_lines: agent.message_editor_min_lines.unwrap(),
            show_turn_stats: agent.show_turn_stats.unwrap(),
            show_merge_conflict_indicator: agent.show_merge_conflict_indicator.unwrap(),
            tool_permissions: compile_tool_permissions(agent.tool_permissions),
            sandbox_permissions: compile_sandbox_permissions(agent.sandbox_permissions),
            task_worktree_limit: clamp_task_worktree_limit(agent.task_worktree_limit),
            spawn_step_timeout_seconds: SpawnStepTimeoutSettings::from_content(
                agent.spawn_step_timeout_seconds.as_ref(),
            ),
            send_watchdog_seconds: clamp_timeout_seconds(
                "send_watchdog_seconds",
                agent.send_watchdog_seconds,
                DEFAULT_SEND_WATCHDOG_SECONDS,
            ),
            turn_watchdog_seconds: clamp_timeout_seconds(
                "turn_watchdog_seconds",
                agent.turn_watchdog_seconds,
                DEFAULT_TURN_WATCHDOG_SECONDS,
            ),
            task_worktree_language_servers: agent
                .task_worktree_language_servers
                .unwrap_or(DEFAULT_TASK_WORKTREE_LANGUAGE_SERVERS),
            fetch_max_bytes: agent.fetch_max_bytes.unwrap_or(DEFAULT_FETCH_MAX_BYTES),
            task_lifecycle_mode: agent
                .task_lifecycle_mode
                .unwrap_or(DEFAULT_TASK_LIFECYCLE_MODE),
            commit_on_session_end: agent
                .commit_on_session_end
                .unwrap_or(DEFAULT_COMMIT_ON_SESSION_END),
            cleanup: agent.cleanup.unwrap_or(DEFAULT_CLEANUP),
            register_metadata: agent.register_metadata.unwrap_or(DEFAULT_REGISTER_METADATA),
            publish_ref_artifact: agent
                .publish_ref_artifact
                .unwrap_or(DEFAULT_PUBLISH_REF_ARTIFACT),
            delete_goal_branches_on_graduation: agent
                .delete_goal_branches_on_graduation
                .unwrap_or(DEFAULT_DELETE_GOAL_BRANCHES_ON_GRADUATION),
            delete_task_branches_on_graduation: agent
                .delete_task_branches_on_graduation
                .unwrap_or(DEFAULT_DELETE_TASK_BRANCHES_ON_GRADUATION),
            goal_graduation_base_branch: agent
                .goal_graduation_base_branch
                .filter(|branch| !branch.trim().is_empty()),
            task_worktree_retention_timeout_seconds: clamp_task_worktree_retention_timeout_seconds(
                agent.task_worktree_retention_timeout_seconds,
            ),
        }
    }

    fn validate_profiles(&self) {
        for error in agent_graph::validate_profiles(&self.profiles) {
            log::warn!("agent profile configuration error: {error}");
        }
    }
}

fn compile_sandbox_permissions(
    content: Option<settings::SandboxPermissionsContent>,
) -> SandboxPermissions {
    let Some(content) = content else {
        return SandboxPermissions::default();
    };

    let mut write_paths: Vec<settings::GrantedWritePath> = Vec::new();
    for entry in content.write_paths.map(|paths| paths.0).unwrap_or_default() {
        // Normalize away `..`/`.` before storing, since coverage checks are
        // purely lexical; drop entries whose requested (or resolved) path
        // escapes the filesystem root.
        let Ok(requested) = util::paths::normalize_lexically(&entry.requested) else {
            continue;
        };
        let granted = match entry.resolved {
            Some(resolved) => {
                let Ok(resolved) = util::paths::normalize_lexically(&resolved) else {
                    continue;
                };
                settings::GrantedWritePath::resolved_on_fs(requested, resolved, entry.on_windows_fs)
            }
            None => settings::GrantedWritePath::from_requested(requested),
        };
        insert_granted_subtree(&mut write_paths, granted);
    }

    let network_hosts = content
        .network_hosts
        .map(|hosts| hosts.0)
        .unwrap_or_default();

    SandboxPermissions {
        allow_all_hosts: content.allow_all_hosts.unwrap_or(false),
        network_hosts,
        allow_fs_write_all: content.allow_fs_write_all.unwrap_or(false),
        allow_unsandboxed: content.allow_unsandboxed.unwrap_or(false),
        write_paths,
        warn_confusable_unicode: content.warn_confusable_unicode.unwrap_or(true),
        warn_ntfs_grants: content.warn_ntfs_grants.unwrap_or(true),
    }
}

/// Subtree-insert mirroring [`util::paths::insert_subtree`], but over
/// [`settings::GrantedWritePath`] entries compared by their canonical
/// (symlink-resolved) grant path — the path actually enforced at write time.
///
/// Insertion is a no-op when the new grant's canonical path is already covered
/// by an existing entry; otherwise the new grant is added and any existing
/// entries whose canonical path is a descendant of it are pruned. Containment
/// is purely lexical, so callers should normalize paths first.
fn insert_granted_subtree(
    subtrees: &mut Vec<settings::GrantedWritePath>,
    granted: settings::GrantedWritePath,
) {
    if subtrees.iter().any(|existing| {
        granted
            .canonical_or_requested()
            .starts_with(existing.canonical_or_requested())
    }) {
        return;
    }
    subtrees.retain(|existing| {
        !existing
            .canonical_or_requested()
            .starts_with(granted.canonical_or_requested())
    });
    subtrees.push(granted);
}

pub fn compile_tool_permissions(
    content: Option<settings::ToolPermissionsContent>,
) -> ToolPermissions {
    let Some(content) = content else {
        return ToolPermissions::default();
    };

    let tools = content
        .tools
        .into_iter()
        .map(|(tool_name, rules_content)| {
            let mut invalid_patterns = Vec::new();

            let write_scopes = match rules_content.write_scopes {
                Some(scopes) => {
                    // Keep the raw globs for the error message; `scopes` is
                    // moved into `WriteScopes::new` below.
                    let raw_scopes = scopes
                        .iter()
                        .map(|scope| scope.as_ref())
                        .collect::<Vec<_>>()
                        .join(", ");
                    match WriteScopes::new(scopes) {
                        Ok(scopes) => Some(scopes),
                        Err(error) => {
                            // Fail closed: an invalid scope glob must not
                            // silently disable write restrictions for the tool.
                            invalid_patterns.push(InvalidRegexPattern {
                                pattern: raw_scopes,
                                rule_type: "write_scopes".to_string(),
                                error,
                            });
                            None
                        }
                    }
                }
                None => None,
            };

            let (always_allow, allow_errors) = compile_regex_rules(
                rules_content.always_allow.map(|v| v.0).unwrap_or_default(),
                "always_allow",
            );
            invalid_patterns.extend(allow_errors);

            let (always_deny, deny_errors) = compile_regex_rules(
                rules_content.always_deny.map(|v| v.0).unwrap_or_default(),
                "always_deny",
            );
            invalid_patterns.extend(deny_errors);

            let (always_confirm, confirm_errors) = compile_regex_rules(
                rules_content
                    .always_confirm
                    .map(|v| v.0)
                    .unwrap_or_default(),
                "always_confirm",
            );
            invalid_patterns.extend(confirm_errors);

            // Log invalid patterns for debugging. Users will see an error when they
            // attempt to use a tool with invalid patterns in their settings.
            for invalid in &invalid_patterns {
                log::error!(
                    "Invalid pattern in tool_permissions for '{}' tool ({}): '{}' - {}",
                    tool_name,
                    invalid.rule_type,
                    invalid.pattern,
                    invalid.error,
                );
            }

            let rules = ToolRules {
                // Preserve tool-specific default; None means fall back to global default at decision time
                default: rules_content.default,
                always_allow,
                always_deny,
                always_confirm,
                write_scopes,
                invalid_patterns,
            };
            (tool_name, rules)
        })
        .collect();

    ToolPermissions {
        default: content.default.unwrap_or_default(),
        tools,
    }
}

fn compile_regex_rules(
    rules: Vec<settings::ToolRegexRule>,
    rule_type: &str,
) -> (Vec<CompiledRegex>, Vec<InvalidRegexPattern>) {
    let mut compiled = Vec::new();
    let mut errors = Vec::new();

    for rule in rules {
        if rule.pattern.is_empty() {
            errors.push(InvalidRegexPattern {
                pattern: rule.pattern,
                rule_type: rule_type.to_string(),
                error: "empty regex patterns are not allowed".to_string(),
            });
            continue;
        }
        let case_sensitive = rule.case_sensitive.unwrap_or(false);
        match CompiledRegex::try_new(&rule.pattern, case_sensitive) {
            Ok(regex) => compiled.push(regex),
            Err(error) => {
                errors.push(InvalidRegexPattern {
                    pattern: rule.pattern,
                    rule_type: rule_type.to_string(),
                    error: error.to_string(),
                });
            }
        }
    }

    (compiled, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, px};
    use serde_json::json;
    use settings::{ToolPermissionMode, ToolPermissionsContent};
    use std::path::PathBuf;

    fn nested_from_json(value: serde_json::Value) -> NestedSubAgentsSettings {
        let content: NestedSubAgentsSettingsContent = serde_json::from_value(value).unwrap();
        NestedSubAgentsSettings::from_content(Some(&content))
    }

    fn watchdog_from_json(value: serde_json::Value) -> anyhow::Result<TerminalWatchdogSettings> {
        let content: TerminalWatchdogSettingsContent = serde_json::from_value(value)?;
        Ok(TerminalWatchdogSettings::from_content(Some(&content)))
    }

    #[test]
    fn test_clamp_timeout_seconds() {
        assert_eq!(
            clamp_timeout_seconds("test", None, 60),
            Duration::from_secs(60)
        );

        assert_eq!(clamp_timeout_seconds("test", Some(0), 60), Duration::ZERO);

        for val in 1..=4 {
            assert_eq!(
                clamp_timeout_seconds("test", Some(val), 60),
                Duration::from_secs(5)
            );
        }

        assert_eq!(
            clamp_timeout_seconds("test", Some(5), 60),
            Duration::from_secs(5)
        );
        assert_eq!(
            clamp_timeout_seconds("test", Some(10), 60),
            Duration::from_secs(10)
        );
        assert_eq!(
            clamp_timeout_seconds("test", Some(300), 60),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn test_spawn_step_timeout_settings_from_content() -> anyhow::Result<()> {
        let default_settings = SpawnStepTimeoutSettings::from_content(None);
        assert_eq!(
            default_settings.task_graph,
            Duration::from_secs(DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS)
        );
        assert_eq!(
            default_settings.commit,
            Duration::from_secs(DEFAULT_COMMIT_TIMEOUT_SECONDS)
        );
        assert_eq!(
            default_settings.cleanup,
            Duration::from_secs(DEFAULT_CLEANUP_TIMEOUT_SECONDS)
        );
        assert_eq!(
            default_settings.diff,
            Duration::from_secs(DEFAULT_DIFF_TIMEOUT_SECONDS)
        );

        let content: SpawnStepTimeoutSettingsContent = serde_json::from_str(
            r#"{
                "task_graph": 150,
                "commit": 0,
                "cleanup": 3,
                "diff": 45
            }"#,
        )?;
        let custom_settings = SpawnStepTimeoutSettings::from_content(Some(&content));
        assert_eq!(custom_settings.task_graph, Duration::from_secs(150));
        assert_eq!(custom_settings.commit, Duration::ZERO);
        assert_eq!(custom_settings.cleanup, Duration::from_secs(5));
        assert_eq!(custom_settings.diff, Duration::from_secs(45));

        Ok(())
    }

    #[gpui::test]
    fn test_timeout_settings_store_resolution(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let settings = AgentSettings::get_global(cx);
        assert_eq!(
            settings.spawn_step_timeout_seconds.task_graph,
            Duration::from_secs(DEFAULT_TASK_GRAPH_TIMEOUT_SECONDS)
        );
        assert_eq!(
            settings.spawn_step_timeout_seconds.commit,
            Duration::from_secs(DEFAULT_COMMIT_TIMEOUT_SECONDS)
        );
        assert_eq!(
            settings.spawn_step_timeout_seconds.cleanup,
            Duration::from_secs(DEFAULT_CLEANUP_TIMEOUT_SECONDS)
        );
        assert_eq!(
            settings.spawn_step_timeout_seconds.diff,
            Duration::from_secs(DEFAULT_DIFF_TIMEOUT_SECONDS)
        );
        assert_eq!(
            settings.send_watchdog_seconds,
            Duration::from_secs(DEFAULT_SEND_WATCHDOG_SECONDS)
        );
        assert_eq!(
            settings.turn_watchdog_seconds,
            Duration::from_secs(DEFAULT_TURN_WATCHDOG_SECONDS)
        );
        assert_eq!(
            settings.task_worktree_retention_timeout_seconds,
            Duration::from_secs(DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS)
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "spawn_step_timeout_seconds": {
                                "task_graph": 150,
                                "commit": 0,
                                "cleanup": 3,
                                "diff": 45
                            },
                            "send_watchdog_seconds": 0,
                            "turn_watchdog_seconds": 2,
                            "task_worktree_retention_timeout_seconds": 90
                        }
                    }"#,
                    cx,
                )
                .expect("user settings load");
        });

        let settings = AgentSettings::get_global(cx);
        assert_eq!(
            settings.spawn_step_timeout_seconds.task_graph,
            Duration::from_secs(150)
        );
        assert_eq!(settings.spawn_step_timeout_seconds.commit, Duration::ZERO);
        assert_eq!(
            settings.spawn_step_timeout_seconds.cleanup,
            Duration::from_secs(5)
        );
        assert_eq!(
            settings.spawn_step_timeout_seconds.diff,
            Duration::from_secs(45)
        );
        assert_eq!(settings.send_watchdog_seconds, Duration::ZERO);
        assert_eq!(settings.turn_watchdog_seconds, Duration::from_secs(5));
        assert_eq!(
            settings.task_worktree_retention_timeout_seconds,
            Duration::from_secs(90)
        );
    }

    #[test]
    fn test_fetch_max_bytes_default_and_parsing() {
        assert_eq!(DEFAULT_FETCH_MAX_BYTES, 102400);

        let omitted: settings::AgentSettingsContent = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(omitted.fetch_max_bytes, None);

        let custom: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"fetch_max_bytes": 50000}"#).unwrap();
        assert_eq!(custom.fetch_max_bytes, Some(50000));
    }

    #[test]
    fn test_task_worktree_limit_default_and_clamping() {
        assert_eq!(DEFAULT_TASK_WORKTREE_LIMIT, 3);
        assert_eq!(MIN_TASK_WORKTREE_LIMIT, 1);
        assert_eq!(clamp_task_worktree_limit(None), 3);
        assert_eq!(clamp_task_worktree_limit(Some(0)), 1);
        assert_eq!(clamp_task_worktree_limit(Some(1)), 1);
        assert_eq!(clamp_task_worktree_limit(Some(2)), 2);
        assert_eq!(clamp_task_worktree_limit(Some(10)), 10);
    }

    #[test]
    fn test_task_worktree_limit_parse_from_json() {
        let custom: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_worktree_limit": 5}"#).unwrap();
        assert_eq!(clamp_task_worktree_limit(custom.task_worktree_limit), 5);

        let zero: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_worktree_limit": 0}"#).unwrap();
        assert_eq!(clamp_task_worktree_limit(zero.task_worktree_limit), 1);

        let omitted: settings::AgentSettingsContent = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(clamp_task_worktree_limit(omitted.task_worktree_limit), 3);
    }

    #[test]
    fn test_task_isolation_defaults_and_parsing() {
        assert_eq!(TaskIsolation::default(), TaskIsolation::Optional);
        assert_eq!(
            TaskIsolation::from_str_tolerant("required"),
            TaskIsolation::Required
        );
        assert_eq!(
            TaskIsolation::from_str_tolerant("optional"),
            TaskIsolation::Optional
        );
        assert_eq!(
            TaskIsolation::from_str_tolerant("disabled"),
            TaskIsolation::Disabled
        );
        assert_eq!(
            TaskIsolation::from_str_tolerant("unknown_value"),
            TaskIsolation::Optional
        );
        assert_eq!(
            TaskIsolation::from_str_tolerant("   required   "),
            TaskIsolation::Required
        );

        let required: settings::AgentProfileContent =
            serde_json::from_str(r#"{"name": "test", "task_isolation": "required"}"#).unwrap();
        assert_eq!(required.task_isolation, Some(TaskIsolation::Required));
        assert_eq!(required.task_worktree_language_servers, None);

        let disabled: settings::AgentProfileContent = serde_json::from_str(r#"{"name": "test", "task_isolation": "disabled", "task_worktree_language_servers": false}"#).unwrap();
        assert_eq!(disabled.task_isolation, Some(TaskIsolation::Disabled));
        assert_eq!(disabled.task_worktree_language_servers, Some(false));

        let omitted: settings::AgentProfileContent =
            serde_json::from_str(r#"{"name": "test"}"#).unwrap();
        assert_eq!(omitted.task_isolation, None);
        assert_eq!(omitted.task_worktree_language_servers, None);
    }

    #[test]
    fn test_task_settings_parsed_from_content() {
        let json = r#"{
            // comment test
            "task_worktree_limit": 7,
            "task_worktree_language_servers": false,
            "profiles": {
                "researcher": {
                    "name": "Researcher",
                    "task_isolation": "disabled",
                },
                "code_mechanic": {
                    "name": "Code Mechanic",
                    "task_isolation": "required",
                    "task_worktree_language_servers": false,
                },
            },
        }"#;

        let agent_content: settings::AgentSettingsContent =
            settings::parse_json_with_comments(json).unwrap();
        assert_eq!(agent_content.task_worktree_limit, Some(7));
        assert_eq!(agent_content.task_worktree_language_servers, Some(false));

        let profiles = agent_content.profiles.unwrap();
        let researcher_content = profiles.get("researcher").unwrap();
        let researcher = AgentProfileSettings::from(researcher_content.clone());
        assert_eq!(researcher.task_isolation, TaskIsolation::Disabled);
        assert_eq!(researcher.task_worktree_language_servers, None);

        let mechanic_content = profiles.get("code_mechanic").unwrap();
        let mechanic = AgentProfileSettings::from(mechanic_content.clone());
        assert_eq!(mechanic.task_isolation, TaskIsolation::Required);
        assert_eq!(mechanic.task_worktree_language_servers, Some(false));
    }

    #[test]
    fn test_clamp_task_worktree_retention_timeout_seconds() {
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(None),
            Duration::from_secs(DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS)
        );
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(None),
            Duration::ZERO
        );
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(Some(0)),
            Duration::ZERO
        );
        for val in 1..=59 {
            assert_eq!(
                clamp_task_worktree_retention_timeout_seconds(Some(val)),
                Duration::from_secs(MIN_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS)
            );
        }
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(Some(60)),
            Duration::from_secs(60)
        );
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(Some(120)),
            Duration::from_secs(120)
        );
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(Some(3600)),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn test_task_worktree_retention_timeout_seconds_parse_from_json() {
        let custom: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_worktree_retention_timeout_seconds": 120}"#).unwrap();
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(
                custom.task_worktree_retention_timeout_seconds
            ),
            Duration::from_secs(120)
        );

        let zero: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_worktree_retention_timeout_seconds": 0}"#).unwrap();
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(
                zero.task_worktree_retention_timeout_seconds
            ),
            Duration::ZERO
        );

        let clamped: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_worktree_retention_timeout_seconds": 30}"#).unwrap();
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(
                clamped.task_worktree_retention_timeout_seconds
            ),
            Duration::from_secs(60)
        );

        let omitted: settings::AgentSettingsContent = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(
            clamp_task_worktree_retention_timeout_seconds(
                omitted.task_worktree_retention_timeout_seconds
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn test_terminal_watchdog_defaults() -> anyhow::Result<()> {
        let default = TerminalWatchdogSettings::default();
        assert!(default.enabled);
        assert_eq!(default.idle_timeout_ms, Some(300_000));
        assert_eq!(default.idle_cpu_threshold_percent, 5.0);
        assert_eq!(default.hard_timeout_ms, Some(3_600_000));
        assert_eq!(default.poll_interval_ms, 5000);
        assert_eq!(default.idle_timeout_no_probe_ms, 600_000);

        // Absent section -> defaults
        assert_eq!(TerminalWatchdogSettings::from_content(None), default);

        // Empty object -> defaults
        assert_eq!(watchdog_from_json(json!({}))?, default);
        Ok(())
    }

    #[test]
    fn test_terminal_watchdog_null_semantics() -> anyhow::Result<()> {
        // Explicit null disables idle detection
        let idle_disabled = watchdog_from_json(json!({ "idle_timeout_ms": null }))?;
        assert_eq!(idle_disabled.idle_timeout_ms, None);
        assert_eq!(idle_disabled.hard_timeout_ms, Some(3_600_000));
        assert!(idle_disabled.enabled);

        // Explicit null disables hard cap
        let cap_disabled = watchdog_from_json(json!({ "hard_timeout_ms": null }))?;
        assert_eq!(cap_disabled.idle_timeout_ms, Some(300_000));
        assert_eq!(cap_disabled.hard_timeout_ms, None);
        assert!(cap_disabled.enabled);

        // Both disabled
        let both_disabled = watchdog_from_json(json!({
            "idle_timeout_ms": null,
            "hard_timeout_ms": null
        }))?;
        assert_eq!(both_disabled.idle_timeout_ms, None);
        assert_eq!(both_disabled.hard_timeout_ms, None);

        // Explicit values override defaults
        let custom = watchdog_from_json(json!({
            "idle_timeout_ms": 120_000,
            "hard_timeout_ms": 7_200_000,
            "idle_cpu_threshold_percent": 10.0,
            "poll_interval_ms": 2000,
            "idle_timeout_no_probe_ms": 300_000
        }))?;
        assert_eq!(custom.idle_timeout_ms, Some(120_000));
        assert_eq!(custom.hard_timeout_ms, Some(7_200_000));
        assert_eq!(custom.idle_cpu_threshold_percent, 10.0);
        assert_eq!(custom.poll_interval_ms, 2000);
        assert_eq!(custom.idle_timeout_no_probe_ms, 300_000);

        let clamped = watchdog_from_json(json!({ "poll_interval_ms": 0 }))?;
        assert_eq!(
            clamped.poll_interval_ms,
            MIN_TERMINAL_WATCHDOG_POLL_INTERVAL_MS
        );

        Ok(())
    }

    #[test]
    fn test_terminal_watchdog_enabled_master_switch() -> anyhow::Result<()> {
        let disabled = watchdog_from_json(json!({ "enabled": false }))?;
        assert!(!disabled.enabled);
        assert_eq!(disabled.idle_timeout_ms, Some(300_000));

        let enabled = watchdog_from_json(json!({ "enabled": true }))?;
        assert!(enabled.enabled);

        Ok(())
    }

    #[gpui::test]
    fn test_terminal_watchdog_settings_store_resolution(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // Default when absent
        let settings = AgentSettings::get_global(cx);
        assert_eq!(
            settings.terminal_watchdog,
            TerminalWatchdogSettings::default()
        );

        // User settings with explicit nulls and enabled=false
        let parse_result = SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(
                r#"{
                    "agent": {
                        "terminal_watchdog": {
                            "enabled": false,
                            "idle_timeout_ms": null
                        }
                    }
                }"#,
                cx,
            )
        });
        assert!(matches!(
            parse_result.parse_status,
            settings::ParseStatus::Success
        ));

        let settings = AgentSettings::get_global(cx);
        assert!(!settings.terminal_watchdog.enabled);
        assert_eq!(settings.terminal_watchdog.idle_timeout_ms, None);
        assert_eq!(settings.terminal_watchdog.hard_timeout_ms, Some(3_600_000));
    }

    #[test]
    fn test_nested_sub_agents_defaults() {
        let default = NestedSubAgentsSettings::default();
        assert!(default.enabled);
        assert_eq!(default.max_depth, 1);
        assert_eq!(default.max_concurrent, 16);

        assert_eq!(nested_from_json(json!({})), default);
        assert_eq!(NestedSubAgentsSettings::from_content(None), default);
    }

    #[test]
    fn test_nested_sub_agents_clamps_out_of_range_values() {
        // max_depth is clamped to [1, 5].
        assert_eq!(nested_from_json(json!({ "max_depth": 0 })).max_depth, 1);
        assert_eq!(nested_from_json(json!({ "max_depth": 50 })).max_depth, 5);
        assert_eq!(nested_from_json(json!({ "max_depth": 3 })).max_depth, 3);
        assert_eq!(nested_from_json(json!({ "max_depth": 1 })).max_depth, 1);
        assert_eq!(nested_from_json(json!({ "max_depth": 5 })).max_depth, 5);

        // max_concurrent is clamped to [1, 32].
        assert_eq!(
            nested_from_json(json!({ "max_concurrent": 0 })).max_concurrent,
            1
        );
        assert_eq!(
            nested_from_json(json!({ "max_concurrent": 100 })).max_concurrent,
            32
        );
        assert_eq!(
            nested_from_json(json!({ "max_concurrent": 8 })).max_concurrent,
            8
        );
    }

    #[test]
    fn test_spawn_agent_enabled_for_depth() {
        let nested = NestedSubAgentsSettings {
            enabled: true,
            max_depth: 3,
            max_concurrent: 16,
        };
        // The root agent always keeps the tool.
        assert!(nested.spawn_agent_enabled_for_depth(0));
        assert!(nested.spawn_agent_enabled_for_depth(2));
        // At and beyond the limit it is withheld.
        assert!(!nested.spawn_agent_enabled_for_depth(3));
        assert!(!nested.spawn_agent_enabled_for_depth(4));

        let disabled = NestedSubAgentsSettings {
            enabled: false,
            ..nested
        };
        assert!(disabled.spawn_agent_enabled_for_depth(0));
        assert!(!disabled.spawn_agent_enabled_for_depth(1));
    }

    #[test]
    fn test_parse_auto_compact_threshold() {
        use AutoCompactThreshold::*;

        assert_eq!(
            parse_auto_compact_threshold("90%").unwrap(),
            Percentage(0.9)
        );
        assert_eq!(AutoCompactThreshold::DEFAULT, Percentage(0.9));
        assert_eq!(
            parse_auto_compact_threshold("  92.5% ").unwrap(),
            Percentage(0.925)
        );
        assert_eq!(
            parse_auto_compact_threshold("95.5%").unwrap(),
            Percentage(0.955)
        );
        assert_eq!(
            parse_auto_compact_threshold("100%").unwrap(),
            Percentage(1.0)
        );
        // Token counts must be integers; a non-integer token value is invalid.
        assert!(parse_auto_compact_threshold("100.5").is_err());
        assert_eq!(
            parse_auto_compact_threshold("100000").unwrap(),
            TokensUsed(100_000)
        );
        assert_eq!(
            parse_auto_compact_threshold("-20000").unwrap(),
            TokensRemaining(20_000)
        );

        assert_eq!(Percentage(0.9).to_string(), "90%");
        assert_eq!(Percentage(0.925).to_string(), "92.5%");
        assert_eq!(TokensUsed(100_000).to_string(), "100000");
        assert_eq!(TokensRemaining(20_000).to_string(), "-20000");

        // 0 is invalid in every form.
        assert!(parse_auto_compact_threshold("0").is_err());
        assert!(parse_auto_compact_threshold("0%").is_err());
        // Out-of-range percentages and bare decimals are invalid.
        assert!(parse_auto_compact_threshold("150%").is_err());
        assert!(parse_auto_compact_threshold("0.8").is_err());
        assert!(parse_auto_compact_threshold("eighty percent").is_err());
    }

    #[test]
    fn test_compiled_regex_case_insensitive() {
        let regex = CompiledRegex::new("rm\\s+-rf", false).unwrap();
        assert!(regex.is_match("rm -rf /"));
        assert!(regex.is_match("RM -RF /"));
        assert!(regex.is_match("Rm -Rf /"));
    }

    #[test]
    fn test_compiled_regex_case_sensitive() {
        let regex = CompiledRegex::new("DROP\\s+TABLE", true).unwrap();
        assert!(regex.is_match("DROP TABLE users"));
        assert!(!regex.is_match("drop table users"));
    }

    #[test]
    fn test_invalid_regex_returns_none() {
        let result = CompiledRegex::new("[invalid(regex", false);
        assert!(result.is_none());
    }

    #[gpui::test]
    fn test_prevent_idle_sleep_defaults_to_true_and_follows_user_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        assert!(AgentSettings::get_global(cx).prevent_idle_sleep);

        for (content, expected) in [
            (r#"{"agent": {"prevent_idle_sleep": false}}"#, false),
            (r#"{"agent": {"prevent_idle_sleep": true}}"#, true),
            (r#"{"agent": {"prevent_idle_sleep": null}}"#, true),
            (r#"{"agent": {}}"#, true),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).prevent_idle_sleep,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        for (content, expected_position, expected_width) in [
            (r#"{}"#, SidebarDockPosition::Left, px(300.)),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right", "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right" } } }"#,
                SidebarDockPosition::Right,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 360 } } }"#,
                SidebarDockPosition::Left,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": null, "default_width": null } } }"#,
                SidebarDockPosition::Left,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": null } }"#,
                SidebarDockPosition::Left,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5 } } }"#,
                SidebarDockPosition::Left,
                THREADS_LIST_MIN_WIDTH,
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5000 } } }"#,
                SidebarDockPosition::Left,
                THREADS_LIST_MAX_WIDTH,
            ),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings load");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(
                settings.threads_sidebar.position, expected_position,
                "{content}"
            );
            assert_eq!(
                settings.threads_sidebar.default_width, expected_width,
                "{content}"
            );
            assert_eq!(
                settings.sidebar_side(),
                match expected_position {
                    SidebarDockPosition::Left => SidebarSide::Left,
                    SidebarDockPosition::Right => SidebarSide::Right,
                },
                "{content}"
            );
            assert_eq!(settings.default_width, px(640.), "{content}");
            assert!(settings.threads_sidebar.auto_open, "{content}");
        }

        for (value, expected) in [("false", false), ("true", true), ("null", true)] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        &format!(r#"{{"agent":{{"threads_sidebar":{{"auto_open":{value}}}}}}}"#),
                        cx,
                    )
                    .expect("user settings load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).threads_sidebar.auto_open,
                expected
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings_edit_and_reset_clears_legacy_keys(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        #[derive(Clone, Copy)]
        enum Field {
            Position,
            DefaultWidth,
            AutoOpen,
        }

        let cases = [
            (Field::Position, "sidebar_side"),
            (Field::DefaultWidth, "threads_sidebar_default_width"),
            (Field::AutoOpen, "threads_sidebar_auto_open"),
        ];

        let content = r#"
            {
                // This comment and the unrelated setting should survive edits.
                "agent": {
                    "sidebar_side": "right",
                    "threads_sidebar_default_width": 420,
                    "threads_sidebar_auto_open": true,
                    "threads_sidebar": {
                        "position": "left",
                        "default_width": 360,
                        "auto_open": false
                    }
                },
                "unrelated": { "keep": true }
            }
        "#;

        for (field, legacy_key) in cases {
            let mut rewrite = |old_text: String, set_value: bool| {
                SettingsStore::update_global(cx, |store, _| {
                    store
                        .new_text_for_update(old_text, |settings| {
                            let agent = settings.agent.get_or_insert_default();
                            match field {
                                Field::Position => agent.set_threads_sidebar_position(
                                    set_value.then_some(SidebarDockPosition::Right),
                                ),
                                Field::DefaultWidth => agent.set_threads_sidebar_default_width(
                                    set_value.then_some(500.0.into()),
                                ),
                                Field::AutoOpen => {
                                    agent.set_threads_sidebar_auto_open(set_value.then_some(true))
                                }
                            }
                        })
                        .expect("settings update should succeed")
                })
            };
            let assert_legacy_edit = |text: &str| {
                let value: serde_json_lenient::Value =
                    serde_json_lenient::from_str(text).expect("rewritten settings are valid");
                let agent = value
                    .get("agent")
                    .and_then(serde_json_lenient::Value::as_object)
                    .expect("agent settings should remain an object");
                assert!(
                    !agent.contains_key(legacy_key),
                    "{legacy_key} was not removed"
                );
                for sibling in [
                    "sidebar_side",
                    "threads_sidebar_default_width",
                    "threads_sidebar_auto_open",
                ] {
                    if sibling != legacy_key {
                        assert!(agent.contains_key(sibling), "{sibling} was not preserved");
                    }
                }
                assert_eq!(
                    value
                        .get("unrelated")
                        .and_then(serde_json_lenient::Value::as_object)
                        .and_then(|object| object.get("keep"))
                        .and_then(serde_json_lenient::Value::as_bool),
                    Some(true)
                );
                assert!(text.contains("This comment and the unrelated setting"));
            };

            let reset_text = rewrite(content.to_string(), false);
            assert_legacy_edit(&reset_text);
            let set_text = rewrite(content.to_string(), true);
            assert_legacy_edit(&set_text);
            let reset_after_set_text = rewrite(set_text, false);
            assert_legacy_edit(&reset_after_set_text);

            let expected_width = match field {
                Field::DefaultWidth => px(300.),
                Field::Position | Field::AutoOpen => px(360.),
            };
            let expected_auto_open = matches!(field, Field::AutoOpen);
            for rewritten in [reset_text, reset_after_set_text] {
                SettingsStore::update_global(cx, |store, cx| {
                    let result = store.set_user_settings(&rewritten, cx);
                    assert!(result.parse_error().is_none(), "settings should parse");
                });
                let settings = AgentSettings::get_global(cx);
                assert_eq!(settings.threads_sidebar.position, SidebarDockPosition::Left);
                assert_eq!(settings.threads_sidebar.default_width, expected_width);
                assert_eq!(settings.threads_sidebar.auto_open, expected_auto_open);
            }
        }
    }

    #[gpui::test]
    fn test_max_idle_retained_threads_defaults_to_five_and_follows_user_settings(
        cx: &mut gpui::App,
    ) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        assert_eq!(
            AgentSettings::get_global(cx).max_idle_retained_threads,
            5,
            "default.json supplies the retained thread limit"
        );

        for (content, expected) in [
            (r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, 0),
            (r#"{ "agent": { "max_idle_retained_threads": 12 } }"#, 12),
            (r#"{ "agent": { "max_idle_retained_threads": null } }"#, 5),
            (r#"{ "agent": {} }"#, 5),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).max_idle_retained_threads,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_terminal_init_command_filters_empty_without_trimming(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            let new_text = store
                .new_text_for_update("{}".to_string(), |settings| {
                    settings.agent.get_or_insert_default().terminal_init_command =
                        Some(" claude --resume ".to_string());
                })
                .unwrap();
            assert!(
                new_text.contains(r#""terminal_init_command": " claude --resume ""#),
                "updated settings JSON should include terminal_init_command, got {new_text}"
            );
            store.set_user_settings(&new_text, cx).unwrap();
        });
        assert_eq!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .as_deref(),
            Some(" claude --resume ")
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": "   " } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": null } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );
    }

    #[gpui::test]
    fn test_terminal_wrapper_command_filters_empty_without_trimming(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            let new_text = store
                .new_text_for_update("{}".to_string(), |settings| {
                    settings
                        .agent
                        .get_or_insert_default()
                        .terminal_wrapper_command = Some(" rtk --custom ".to_string());
                })
                .unwrap();
            assert!(
                new_text.contains(r#""terminal_wrapper_command": " rtk --custom ""#),
                "updated settings JSON should include terminal_wrapper_command, got {new_text}"
            );
            store.set_user_settings(&new_text, cx).unwrap();
        });
        assert_eq!(
            AgentSettings::get_global(cx)
                .terminal_wrapper_command
                .as_deref(),
            Some(" rtk --custom ")
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_wrapper_command": "" } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_wrapper_command
                .is_none()
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_wrapper_command": "   " } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_wrapper_command
                .is_none()
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_wrapper_command": null } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_wrapper_command
                .is_none()
        );
    }

    #[test]
    fn test_tool_permissions_parsing() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" }
                    ],
                    "always_allow": [
                        { "pattern": "^git\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal_rules = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal_rules.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal_rules.always_deny.len(), 1);
        assert_eq!(terminal_rules.always_allow.len(), 1);
        assert!(terminal_rules.always_deny[0].is_match("rm -rf /"));
        assert!(terminal_rules.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_tool_rules_default() {
        let json = json!({
            "tools": {
                "edit_file": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let rules = permissions.tools.get("edit_file").unwrap();
        assert_eq!(rules.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_empty() {
        let permissions = compile_tool_permissions(None);
        assert!(permissions.tools.is_empty());
        assert_eq!(permissions.default, ToolPermissionMode::Confirm);
    }

    #[test]
    fn test_sandbox_permissions_empty() {
        let permissions = compile_sandbox_permissions(None);
        assert_eq!(permissions, SandboxPermissions::default());
        // The confusable-Unicode warning is a safety net, so it's on by default.
        assert!(permissions.warn_confusable_unicode);
    }

    #[test]
    fn test_sandbox_permissions_warn_confusable_unicode_can_be_disabled() {
        let content: settings::SandboxPermissionsContent =
            serde_json::from_value(json!({ "warn_confusable_unicode": false })).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));
        assert!(!permissions.warn_confusable_unicode);

        // Omitting the key keeps the warning enabled.
        let content: settings::SandboxPermissionsContent =
            serde_json::from_value(json!({})).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));
        assert!(permissions.warn_confusable_unicode);
    }

    #[test]
    fn test_sandbox_permissions_parsing_and_pruning() {
        let json = json!({
            "allow_all_hosts": true,
            "network_hosts": ["github.com", "*.npmjs.org"],
            "allow_unsandboxed": true,
            "write_paths": [
                "/tmp/build/cache",
                "/tmp/build",
                "/var/log"
            ]
        });

        let content: settings::SandboxPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));

        assert!(permissions.allow_all_hosts);
        assert_eq!(
            permissions.network_hosts,
            vec!["github.com".to_string(), "*.npmjs.org".to_string()]
        );
        assert!(!permissions.allow_fs_write_all);
        assert!(permissions.allow_unsandboxed);
        assert_eq!(
            permissions.write_paths,
            vec![
                settings::GrantedWritePath::from_requested(PathBuf::from("/tmp/build")),
                settings::GrantedWritePath::from_requested(PathBuf::from("/var/log")),
            ]
        );
    }

    #[test]
    fn test_sandbox_permissions_normalizes_and_prunes_parent_traversal() {
        let json = json!({
            "write_paths": [
                "/tmp/build/../build/cache",
                "/tmp/build",
            ]
        });

        let content: settings::SandboxPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));

        // `/tmp/build/../build/cache` normalizes to `/tmp/build/cache`, which is
        // then pruned as a redundant child of `/tmp/build`.
        assert_eq!(
            permissions.write_paths,
            vec![settings::GrantedWritePath::from_requested(PathBuf::from(
                "/tmp/build"
            ))]
        );
    }

    #[test]
    fn test_sandbox_permissions_bare_string_has_no_resolved() {
        let json = json!({
            "write_paths": ["/tmp/build"]
        });

        let content: settings::SandboxPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));

        assert_eq!(
            permissions.write_paths,
            vec![settings::GrantedWritePath::from_requested(PathBuf::from(
                "/tmp/build"
            ))]
        );
        assert_eq!(permissions.write_paths[0].resolved, None);
    }

    #[test]
    fn test_sandbox_permissions_object_preserves_resolved() {
        let json = json!({
            "write_paths": [
                { "requested": "/tmp/link", "resolved": "/tmp/real" }
            ]
        });

        let content: settings::SandboxPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));

        assert_eq!(
            permissions.write_paths,
            vec![settings::GrantedWritePath::resolved(
                PathBuf::from("/tmp/link"),
                PathBuf::from("/tmp/real"),
            )]
        );
        assert_eq!(
            permissions.write_paths[0].resolved,
            Some(PathBuf::from("/tmp/real"))
        );
    }

    #[test]
    fn test_sandbox_permissions_dedup_keys_on_resolved_path() {
        // The requested paths are unrelated, but the resolved (canonical)
        // targets form a subtree, so dedup must prune by the resolved path.
        let json = json!({
            "write_paths": [
                { "requested": "/tmp/link/cache", "resolved": "/tmp/real/cache" },
                { "requested": "/tmp/other", "resolved": "/tmp/real" },
            ]
        });

        let content: settings::SandboxPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));

        assert_eq!(
            permissions.write_paths,
            vec![settings::GrantedWritePath::resolved(
                PathBuf::from("/tmp/other"),
                PathBuf::from("/tmp/real"),
            )]
        );
    }

    #[test]
    fn test_tool_rules_default_returns_confirm() {
        let default_rules = ToolRules::default();
        assert_eq!(default_rules.default, None);
        assert!(default_rules.always_allow.is_empty());
        assert!(default_rules.always_deny.is_empty());
        assert!(default_rules.always_confirm.is_empty());
    }

    #[test]
    fn test_tool_permissions_with_multiple_tools() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "rm\\s+-rf" }]
                },
                "edit_file": {
                    "default": "confirm",
                    "always_deny": [{ "pattern": "\\.env$" }]
                },
                "delete_path": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.tools.len(), 3);

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal.always_deny.len(), 1);

        let edit_file = permissions.tools.get("edit_file").unwrap();
        assert_eq!(edit_file.default, Some(ToolPermissionMode::Confirm));
        assert!(edit_file.always_deny[0].is_match("secrets.env"));

        let delete_path = permissions.tools.get("delete_path").unwrap();
        assert_eq!(delete_path.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_with_all_rule_types() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [{ "pattern": "rm\\s+-rf" }],
                    "always_confirm": [{ "pattern": "sudo\\s" }],
                    "always_allow": [{ "pattern": "^git\\s+status" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert_eq!(terminal.always_allow.len(), 1);

        assert!(terminal.always_deny[0].is_match("rm -rf /"));
        assert!(terminal.always_confirm[0].is_match("sudo apt install"));
        assert!(terminal.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_invalid_regex_is_tracked_and_valid_ones_still_compile() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ],
                    "always_allow": [
                        { "pattern": "[another_bad" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Valid patterns should still be compiled
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));

        // Invalid patterns should be tracked (order depends on processing order)
        assert_eq!(terminal.invalid_patterns.len(), 2);

        let deny_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_deny")
            .expect("should have invalid pattern from always_deny");
        assert_eq!(deny_invalid.pattern, "[invalid(regex");
        assert!(!deny_invalid.error.is_empty());

        let allow_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_allow")
            .expect("should have invalid pattern from always_allow");
        assert_eq!(allow_invalid.pattern, "[another_bad");

        // ToolPermissions helper methods should work
        assert!(permissions.has_invalid_patterns());
        assert_eq!(permissions.invalid_patterns().len(), 2);
    }

    #[test]
    fn test_deny_takes_precedence_over_allow_and_confirm() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "dangerous" }],
                    "always_confirm": [{ "pattern": "dangerous" }],
                    "always_allow": [{ "pattern": "dangerous" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("run dangerous command"),
            "Deny rule should match"
        );
        assert!(
            terminal.always_allow[0].is_match("run dangerous command"),
            "Allow rule should also match (but deny takes precedence at evaluation time)"
        );
        assert!(
            terminal.always_confirm[0].is_match("run dangerous command"),
            "Confirm rule should also match (but deny takes precedence at evaluation time)"
        );
    }

    #[test]
    fn test_confirm_takes_precedence_over_allow() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_confirm": [{ "pattern": "risky" }],
                    "always_allow": [{ "pattern": "risky" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_confirm[0].is_match("do risky thing"),
            "Confirm rule should match"
        );
        assert!(
            terminal.always_allow[0].is_match("do risky thing"),
            "Allow rule should also match (but confirm takes precedence at evaluation time)"
        );
    }

    #[test]
    fn test_regex_matches_anywhere_in_string_not_just_anchored() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" },
                        { "pattern": "/etc/passwd" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("echo hello && rm -rf /"),
            "Should match rm -rf in the middle of a command chain"
        );
        assert!(
            terminal.always_deny[0].is_match("cd /tmp; rm -rf *"),
            "Should match rm -rf after semicolon"
        );
        assert!(
            terminal.always_deny[1].is_match("cat /etc/passwd | grep root"),
            "Should match /etc/passwd in a pipeline"
        );
        assert!(
            terminal.always_deny[1].is_match("vim /etc/passwd"),
            "Should match /etc/passwd as argument"
        );
    }

    #[test]
    fn test_fork_bomb_pattern_matches() {
        let fork_bomb_regex = CompiledRegex::new(r":\(\)\{\s*:\|:&\s*\};:", false).unwrap();
        assert!(
            fork_bomb_regex.is_match(":(){ :|:& };:"),
            "Should match the classic fork bomb"
        );
        assert!(
            fork_bomb_regex.is_match(":(){ :|:&};:"),
            "Should match fork bomb without spaces"
        );
    }

    #[test]
    fn test_compiled_regex_stores_case_sensitivity() {
        let case_sensitive = CompiledRegex::new("test", true).unwrap();
        let case_insensitive = CompiledRegex::new("test", false).unwrap();

        assert!(case_sensitive.case_sensitive);
        assert!(!case_insensitive.case_sensitive);
    }

    #[test]
    fn test_invalid_regex_is_skipped_not_fail() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));
    }

    #[test]
    fn test_unconfigured_tool_not_in_permissions() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert!(permissions.tools.contains_key("terminal"));
        assert!(!permissions.tools.contains_key("edit_file"));
        assert!(!permissions.tools.contains_key("fetch"));
    }

    #[test]
    fn test_always_allow_pattern_only_matches_specified_commands() {
        // Reproduces user-reported bug: when always_allow has pattern "^echo\s",
        // only "echo hello" should be allowed, not "git status".
        //
        // User config:
        //   always_allow_tool_actions: false
        //   tool_permissions.tools.terminal.always_allow: [{ pattern: "^echo\\s" }]
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "^echo\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Verify the pattern was compiled
        assert_eq!(
            terminal.always_allow.len(),
            1,
            "Should have one always_allow pattern"
        );

        // Verify the pattern matches "echo hello"
        assert!(
            terminal.always_allow[0].is_match("echo hello"),
            "Pattern ^echo\\s should match 'echo hello'"
        );

        // Verify the pattern does NOT match "git status"
        assert!(
            !terminal.always_allow[0].is_match("git status"),
            "Pattern ^echo\\s should NOT match 'git status'"
        );

        // Verify the pattern does NOT match "echoHello" (no space)
        assert!(
            !terminal.always_allow[0].is_match("echoHello"),
            "Pattern ^echo\\s should NOT match 'echoHello' (requires whitespace)"
        );

        assert_eq!(
            terminal.default, None,
            "default should be None when not specified"
        );
    }

    #[test]
    fn test_empty_regex_pattern_is_invalid() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "" }
                    ],
                    "always_deny": [
                        { "case_sensitive": true }
                    ],
                    "always_confirm": [
                        { "pattern": "" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        assert_eq!(terminal.always_allow.len(), 0);
        assert_eq!(terminal.always_deny.len(), 0);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert!(terminal.always_confirm[0].is_match("valid_pattern"));

        assert_eq!(terminal.invalid_patterns.len(), 3);
        for invalid in &terminal.invalid_patterns {
            assert_eq!(invalid.pattern, "");
            assert!(invalid.error.contains("empty"));
        }
    }

    #[test]
    fn test_default_json_tool_permissions_parse() {
        let default_json = include_str!("../../../assets/settings/default.json");
        let value: serde_json_lenient::Value = serde_json_lenient::from_str(default_json).unwrap();
        let agent = value
            .get("agent")
            .expect("default.json should have 'agent' key");
        let tool_permissions_value = agent
            .get("tool_permissions")
            .expect("agent should have 'tool_permissions' key");

        let content: ToolPermissionsContent =
            serde_json_lenient::from_value(tool_permissions_value.clone()).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.default, ToolPermissionMode::Confirm);

        assert!(
            permissions.tools.is_empty(),
            "default.json should not have any active tool-specific rules, found: {:?}",
            permissions.tools.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_tool_permissions_explicit_global_default() {
        let json_allow = json!({
            "default": "allow"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_allow).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Allow);

        let json_deny = json!({
            "default": "deny"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_deny).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Deny);
    }

    #[gpui::test]
    fn test_get_layout(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // Should be Agent with an empty user layout (user hasn't customized).
        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Agent(Some(user_layout)) = layout else {
            panic!("expected Agent(Some), got {:?}", layout);
        };
        assert_eq!(user_layout, PanelLayout::default());

        // User explicitly sets agent dock to left (matching the default).
        // The merged result is still agent, but the user layout captures
        // only what the user wrote.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "dock": "left" } }"#, cx)
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Agent(Some(user_layout)) = layout else {
            panic!("expected Agent(Some), got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
        assert_eq!(user_layout.project_panel_dock, None);
        assert_eq!(user_layout.outline_panel_dock, None);
        assert_eq!(user_layout.collaboration_panel_dock, None);
        assert_eq!(user_layout.git_panel_dock, None);

        // User sets a combination that doesn't match either preset:
        // agent on the left but project panel also on the left.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "left" },
                        "project_panel": { "dock": "left" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(user_layout) = layout else {
            panic!("expected Custom, got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
        assert_eq!(user_layout.project_panel_dock, Some(DockSide::Left));
    }

    #[gpui::test]
    fn test_set_layout_round_trip(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // User has a custom layout: agent on the right with project panel
        // also on the right. This doesn't match either preset.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "right" },
                        "project_panel": { "dock": "right" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let original = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(ref original_user_layout) = original else {
            panic!("expected Custom, got {:?}", original);
        };
        assert_eq!(original_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            original_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(original_user_layout.outline_panel_dock, None);

        // Switch to the agent layout. This overwrites the user settings.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                PanelLayout::AGENT.write_to(settings);
            });
        });

        let layout = AgentSettings::get_layout(cx);
        assert!(matches!(layout, WindowLayout::Agent(_)));

        // Restore the original custom layout.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                original_user_layout.write_to(settings);
            });
        });

        // Should be back to the same custom layout.
        let restored = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(restored_user_layout) = restored else {
            panic!("expected Custom, got {:?}", restored);
        };
        assert_eq!(restored_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            restored_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(restored_user_layout.outline_panel_dock, None);
    }

    #[gpui::test]
    async fn test_set_layout_minimal_diff(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "agent": { "dock": "left" },
                "project_panel": { "dock": "left" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // User has agent=left (matches preset) and project_panel=left (does not)
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        r#"{
                            "agent": { "dock": "left" },
                            "project_panel": { "dock": "left" }
                        }"#,
                        cx,
                    )
                    .unwrap();
            });

            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Custom(_)));

            AgentSettings::set_layout(WindowLayout::agent(), fs.clone(), cx)
        })
        .await
        .ok();

        cx.run_until_parked();

        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user settings should still have agent=left (preserved)
            // and now project_panel=right (changed to match preset).
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Left));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            // Other fields weren't in user settings and didn't need changing.
            assert_eq!(user_layout.outline_panel_dock, None);

            // And the merged result should now match agent.
            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Agent(_)));
        });
    }

    #[gpui::test]
    async fn test_backfill_editor_layout(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        // User has only customized project_panel to "right".
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "project_panel": { "dock": "right" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // Simulate pre-migration state: editor defaults (the old world).
            SettingsStore::update_global(cx, |store, cx| {
                store.update_default_settings(cx, |defaults| {
                    PanelLayout::EDITOR.write_to(defaults);
                });
            });

            // User has only customized project_panel to "right".
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "project_panel": { "dock": "right" } }"#, cx)
                    .unwrap();
            });

            // Run the one-time backfill while still on old defaults.
            AgentSettings::backfill_editor_layout(fs.clone(), cx);
        });

        cx.run_until_parked();

        // Read back the file and apply it.
        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user's project_panel=right should be preserved (they set it).
            // All other fields should now have the editor preset values
            // written into user settings.
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            assert_eq!(user_layout.outline_panel_dock, Some(DockSide::Left));
            assert_eq!(
                user_layout.collaboration_panel_dock,
                Some(DockPosition::Left)
            );
            assert_eq!(user_layout.git_panel_dock, Some(DockPosition::Left));

            // Even though defaults are now agent, the backfilled user settings
            // keep everything in the editor layout. The user's experience
            // hasn't changed.
            let layout = AgentSettings::get_layout(cx);
            let WindowLayout::Custom(user_layout) = layout else {
                panic!(
                    "expected Custom (editor values override agent defaults), got {:?}",
                    layout
                );
            };
            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
        });
    }

    #[gpui::test]
    fn test_thread_title_prompt_default(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let settings = AgentSettings::get_global(cx);
        assert_eq!(settings.thread_title_template, None);
        assert_eq!(settings.thread_title_prompt(None), None);
    }

    #[gpui::test]
    fn test_thread_title_prompt_template_missing_file(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{ "agent": { "thread_title_template": "nonexistent/path.txt" } }"#,
                    cx,
                )
                .unwrap();
        });

        let settings = AgentSettings::get_global(cx);
        assert_eq!(settings.thread_title_prompt(None), None);
    }

    #[gpui::test]
    fn test_thread_title_prompt_template_takes_precedence(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let template_path = std::env::temp_dir().join(format!(
            "zed-agent-settings-thread-title-prompt-{}.txt",
            std::process::id()
        ));
        std::fs::write(&template_path, "custom title template").unwrap();

        SettingsStore::update_global(cx, |store, cx| {
            let user_settings = json!({
                "agent": {
                    "thread_title_template": template_path.to_string_lossy(),
                }
            });
            store
                .set_user_settings(&user_settings.to_string(), cx)
                .unwrap();
        });

        let settings = AgentSettings::get_global(cx);
        assert_eq!(
            settings.thread_title_prompt(None),
            Some("custom title template".to_string())
        );

        std::fs::remove_file(&template_path).log_err();
    }

    #[gpui::test]
    fn test_thread_title_prompt_relative_path_with_worktree(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let worktree_dir = std::env::temp_dir().join(format!(
            "zed-test-wt-title-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let prompt_dir = worktree_dir.join(".zed").join("prompts");
        std::fs::create_dir_all(&prompt_dir).unwrap();
        let prompt_file = prompt_dir.join("thread_title.txt");
        std::fs::write(&prompt_file, "worktree title prompt").unwrap();

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{ "agent": { "thread_title_template": ".zed/prompts/thread_title.txt" } }"#,
                    cx,
                )
                .unwrap();
        });

        let settings = AgentSettings::get_global(cx);
        // Without worktree root -> fails
        assert_eq!(settings.thread_title_prompt(None), None);
        // With worktree root -> succeeds
        assert_eq!(
            settings.thread_title_prompt(Some(&worktree_dir)),
            Some("worktree title prompt".to_string())
        );

        std::fs::remove_dir_all(&worktree_dir).log_err();
    }

    #[gpui::test]
    fn test_model_parameters_per_model_system_prompt_and_instructions(cx: &mut gpui::App) {
        use language_model::{
            LanguageModelId, LanguageModelName, LanguageModelProviderId, LanguageModelProviderName,
        };

        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let model_for = |provider: &str, id: &str, name: &str| {
            LanguageModel::new(
                LanguageModelId::from(id.to_string()),
                LanguageModelName::from(name.to_string()),
                LanguageModelProviderId::from(provider.to_string()),
                LanguageModelProviderName::from(provider.to_string()),
                format!("{provider}/{id}"),
                1_000_000,
            )
        };
        let sonnet = model_for("anthropic", "claude-3-5-sonnet", "Sonnet");
        let opus = model_for("anthropic", "claude-3-opus", "Opus");
        let gpt4 = model_for("openai", "gpt-4", "GPT-4");

        // 1. Provider-only match: matches all models from that provider, but not other providers.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": [
                                {
                                    "provider": "anthropic",
                                    "system_prompt_template": "anthropic_default.hbs",
                                    "custom_instructions": "anthropic instructions"
                                }
                            ]
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            Some("anthropic_default.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            Some("anthropic instructions".to_string())
        );
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&opus, cx),
            Some("anthropic_default.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&opus, cx),
            Some("anthropic instructions".to_string())
        );
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&gpt4, cx),
            None
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&gpt4, cx),
            None
        );

        // 2. Exact provider+model match: only matches the specific model.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": [
                                {
                                    "provider": "anthropic",
                                    "model": "claude-3-5-sonnet",
                                    "system_prompt_template": "sonnet_exact.hbs",
                                    "custom_instructions": "sonnet instructions"
                                }
                            ]
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            Some("sonnet_exact.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            Some("sonnet instructions".to_string())
        );
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&opus, cx),
            None
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&opus, cx),
            None
        );

        // 3. Exact beats provider-only when later in the list.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": [
                                {
                                    "provider": "anthropic",
                                    "system_prompt_template": "anthropic_generic.hbs",
                                    "custom_instructions": "anthropic generic"
                                },
                                {
                                    "provider": "anthropic",
                                    "model": "claude-3-5-sonnet",
                                    "system_prompt_template": "sonnet_specific.hbs",
                                    "custom_instructions": "sonnet specific"
                                }
                            ]
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            Some("sonnet_specific.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            Some("sonnet specific".to_string())
        );
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&opus, cx),
            Some("anthropic_generic.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&opus, cx),
            Some("anthropic generic".to_string())
        );

        // 4. Last matching entry wins.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": [
                                {
                                    "provider": "anthropic",
                                    "model": "claude-3-5-sonnet",
                                    "system_prompt_template": "first.hbs",
                                    "custom_instructions": "first instructions"
                                },
                                {
                                    "provider": "anthropic",
                                    "model": "claude-3-5-sonnet",
                                    "system_prompt_template": "second.hbs",
                                    "custom_instructions": "second instructions"
                                }
                            ]
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            Some("second.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            Some("second instructions".to_string())
        );

        // 5. Entry without the field is skipped (falls through to earlier matching entry).
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": [
                                {
                                    "provider": "anthropic",
                                    "system_prompt_template": "anthropic_fallback.hbs",
                                    "custom_instructions": "anthropic fallback"
                                },
                                {
                                    "provider": "anthropic",
                                    "model": "claude-3-5-sonnet",
                                    "temperature": 0.5
                                }
                            ]
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            Some("anthropic_fallback.hbs".to_string())
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            Some("anthropic fallback".to_string())
        );

        // 6. No match -> None.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "model_parameters": []
                        }
                    }"#,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(
            AgentSettings::system_prompt_template_for_model(&sonnet, cx),
            None
        );
        assert_eq!(
            AgentSettings::custom_instructions_for_model(&sonnet, cx),
            None
        );
    }

    #[test]
    fn test_task_lifecycle_mode_defaults_and_parsing() {
        assert_eq!(DEFAULT_TASK_LIFECYCLE_MODE, TaskLifecycleMode::Runtime);
        assert!(DEFAULT_COMMIT_ON_SESSION_END);
        assert!(DEFAULT_CLEANUP);
        assert!(DEFAULT_REGISTER_METADATA);
        assert!(DEFAULT_PUBLISH_REF_ARTIFACT);
        assert!(DEFAULT_DELETE_GOAL_BRANCHES_ON_GRADUATION);
        assert!(DEFAULT_DELETE_TASK_BRANCHES_ON_GRADUATION);

        let omitted: settings::AgentSettingsContent = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(omitted.task_lifecycle_mode, None);
        assert_eq!(omitted.commit_on_session_end, None);
        assert_eq!(omitted.cleanup, None);
        assert_eq!(omitted.register_metadata, None);
        assert_eq!(omitted.publish_ref_artifact, None);
        assert_eq!(omitted.delete_goal_branches_on_graduation, None);
        assert_eq!(omitted.delete_task_branches_on_graduation, None);
        assert_eq!(omitted.goal_graduation_base_branch, None);

        let runtime: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_lifecycle_mode": "runtime"}"#).unwrap();
        assert_eq!(
            runtime.task_lifecycle_mode,
            Some(TaskLifecycleMode::Runtime)
        );

        let agent: settings::AgentSettingsContent =
            serde_json::from_str(r#"{"task_lifecycle_mode": "agent"}"#).unwrap();
        assert_eq!(agent.task_lifecycle_mode, Some(TaskLifecycleMode::Agent));

        let invalid: Result<settings::AgentSettingsContent, _> =
            serde_json::from_str(r#"{"task_lifecycle_mode": "invalid"}"#);
        assert!(invalid.is_err());

        let toggles: settings::AgentSettingsContent = serde_json::from_str(
            r#"{
                "commit_on_session_end": false,
                "cleanup": false,
                "register_metadata": false,
                "publish_ref_artifact": false,
                "delete_goal_branches_on_graduation": false,
                "delete_task_branches_on_graduation": false,
                "goal_graduation_base_branch": "develop"
            }"#,
        )
        .unwrap();
        assert_eq!(toggles.commit_on_session_end, Some(false));
        assert_eq!(toggles.cleanup, Some(false));
        assert_eq!(toggles.register_metadata, Some(false));
        assert_eq!(toggles.publish_ref_artifact, Some(false));
        assert_eq!(toggles.delete_goal_branches_on_graduation, Some(false));
        assert_eq!(toggles.delete_task_branches_on_graduation, Some(false));
        assert_eq!(
            toggles.goal_graduation_base_branch.as_deref(),
            Some("develop")
        );
    }

    #[gpui::test]
    fn test_task_lifecycle_settings_store_resolution(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let settings = AgentSettings::get_global(cx);
        assert_eq!(settings.task_lifecycle_mode, TaskLifecycleMode::Runtime);
        assert!(settings.commit_on_session_end);
        assert!(settings.cleanup);
        assert!(settings.register_metadata);
        assert!(settings.publish_ref_artifact);
        assert!(settings.delete_goal_branches_on_graduation);
        assert!(settings.delete_task_branches_on_graduation);
        assert_eq!(settings.goal_graduation_base_branch, None);

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": {
                            "task_lifecycle_mode": "agent",
                            "commit_on_session_end": false,
                            "cleanup": false,
                            "register_metadata": false,
                            "publish_ref_artifact": false,
                            "delete_goal_branches_on_graduation": false,
                            "delete_task_branches_on_graduation": false,
                            "goal_graduation_base_branch": "develop"
                        }
                    }"#,
                    cx,
                )
                .expect("user settings load");
        });

        let settings = AgentSettings::get_global(cx);
        assert_eq!(settings.task_lifecycle_mode, TaskLifecycleMode::Agent);
        assert!(!settings.commit_on_session_end);
        assert!(!settings.cleanup);
        assert!(!settings.register_metadata);
        assert!(!settings.publish_ref_artifact);
        assert!(!settings.delete_goal_branches_on_graduation);
        assert!(!settings.delete_task_branches_on_graduation);
        assert_eq!(
            settings.goal_graduation_base_branch.as_deref(),
            Some("develop")
        );
    }
}
