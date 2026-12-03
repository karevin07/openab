use crate::acp::protocol::{ConfigOption, UsageReport};
use crate::acp::{
    ConfigChoiceOutcome, ContentBlock, SessionPoolEntry, SessionSnapshot, SessionState,
};
use crate::adapter::{
    AdapterRouter, ChannelRef, ChatAdapter, MessageRef, SenderContext, TaskLifecycleEvent,
};
use crate::bot_turns::{BotTurnTracker, TurnAction, TurnSeverity, BOT_TURN_LIMIT_WARNING_PREFIX};
use crate::config::{
    resolve_project_action, AgentPresentationConfig, AllowBots, AllowUsers, CronJobConfig,
    DiscordIncidentTriageConfig, DiscordProjectActionConfig, DiscordProjectCommandConfig,
    DiscordSessionAutoCloseConfig,
    DiscordProjectCommandRunner, SttConfig, PROJECT_COMMAND_RUN_CUSTOM_ID_PREFIX,
};
use crate::control_db::UiSurface;
use crate::incident::{Incident, SkipReason, TriageDecision, TriageState};
use crate::cron::{job_applies_to_project, next_run_unix, sticky_thread_id_for, CronToggleStore};
// Only the client stays here; every admin card, modal and handler now lives in
// `discord_admin_ui`, which owns the wire types it renders.
use crate::discord_admin::{
    knowledge_weekly_marker_present, parse_knowledge_weekly_audit, validate_scheduled_articles,
    validate_scheduled_job_run, DiscordAdminClient, DiscordAdminReporter, KnowledgeWeeklyAudit,
    ScheduledArticle, ScheduledJobRun, SessionInventoryItem,
};
// Help and the session-control card both render the Session Manager; the card
// itself and the handoff-state rule live with the rest of that flow.
use crate::directives::resolve_workspace;
use crate::discord_session_ui::{
    all_sessions_edit, reconciled_handoff_task_state, session_manager_edit,
};
use crate::dispatch::DispatchTarget;
use crate::format;
use crate::git_push_broker::GitPushBrokerClient;
use crate::knowledge_catalog::{
    knowledge_catalog, KnowledgeAction, KnowledgeActionInput, KnowledgeGlobalAction,
    KnowledgeSource,
};
use crate::media;
#[cfg(test)]
use crate::project_command::ProjectCommandOutput;
use crate::project_command::{
    list_workspace_books, project_command_argv_display, project_command_argv_display_with_inputs,
    resolve_project_command_args_with_inputs, run_project_command_with_inputs,
    validate_project_command_input, validate_workspace_book, WorkspaceBook,
    BOOK_SELECT_MAX_OPTIONS,
};
use crate::project_registry::{ProjectAccessTarget, ProjectBinding, ProjectRegistry};
use crate::remind::{self, ReminderStore};
use crate::repository_command_queue::{
    cancelled_result, RepositoryCommandJob, RepositoryCommandQueue, RepositoryCommandResult,
    RepositoryCommandState,
};
use crate::task_registry::{TaskRecord, TaskRegistry, TaskState};
use crate::trust::l3_gate_applies;
use crate::workspace_attachment::prepare_workspace_pngs;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serenity::builder::{
    CreateActionRow, CreateAttachment, CreateAutocompleteResponse, CreateButton, CreateChannel,
    CreateCommand, CreateCommandOption, CreateEmbed, CreateEmbedFooter, CreateInputText,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    CreateMessage, CreateModal, CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption,
    CreateThread, EditChannel, EditInteractionResponse, EditMessage, EditThread, GetMessages,
};
use serenity::http::{Http, LightMethod, Request, Route};
use serenity::model::application::{
    ActionRowComponent, ButtonStyle, Command, CommandOptionType, CommandType,
    ComponentInteractionDataKind, InputTextStyle, Interaction,
};
use serenity::model::channel::{
    AutoArchiveDuration, Channel, ChannelType, Message, MessageType, PermissionOverwrite,
    PermissionOverwriteType, Reaction, ReactionType,
};
use serenity::model::gateway::Ready;
use serenity::model::id::{ChannelId, MessageId, UserId};
use serenity::model::permissions::Permissions;
use serenity::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, OnceLock};
use tracing::{debug, error, info, warn};

/// Hard cap on consecutive bot messages in a channel or thread.
/// Prevents runaway loops between multiple bots in "all" mode.
const MAX_CONSECUTIVE_BOT_TURNS: u32 = 1000;

/// Maximum entries in the participation cache before eviction.
const PARTICIPATION_CACHE_MAX: usize = 1000;

/// Discord StringSelectMenu hard limit on options.
pub(crate) const SELECT_MENU_PAGE_SIZE: usize = 25;

/// Keep two rows available for high-frequency project workflows while leaving
/// room for the ordinary select menu and future controls.
const PROJECT_ACTION_BUTTON_LIMIT: usize = 10;

/// Discord caps select menu option labels and descriptions at 100
/// characters; anything longer makes the entire interaction response fail
/// with "Invalid Form Body", which surfaces to users as "The application
/// did not respond". (Hit in the wild when a backend model description
/// exceeded the cap.)
pub(crate) const SELECT_OPTION_TEXT_MAX: usize = 100;

/// Keep workspace catalogs comfortably below Discord's 2000-character limit.
const WORKSPACE_LIST_LIMIT: usize = 25;

static AGENT_PRESENTATION: OnceLock<AgentPresentationConfig> = OnceLock::new();
static CONTROL_UI_SURFACES: OnceLock<HashMap<String, UiSurface>> = OnceLock::new();

/// Configure the process-wide Discord product identity before the client starts.
/// Each OpenAB process owns exactly one ACP backend.
pub fn configure_agent_presentation(presentation: AgentPresentationConfig) {
    let _ = AGENT_PRESENTATION.set(presentation);
}

fn agent_presentation() -> &'static AgentPresentationConfig {
    AGENT_PRESENTATION.get_or_init(AgentPresentationConfig::default)
}

/// Configure data-driven presentation for core Discord control surfaces.
/// Custom IDs, permission checks, and executable behavior deliberately remain
/// in trusted code; SQLite owns display text and static accent colors only.
pub fn configure_control_ui_surfaces(surfaces: HashMap<String, UiSurface>) {
    let _ = CONTROL_UI_SURFACES.set(surfaces);
}

fn control_ui_surface(surface_id: &str) -> UiSurface {
    CONTROL_UI_SURFACES
        .get()
        .and_then(|surfaces| surfaces.get(surface_id))
        .cloned()
        .unwrap_or_else(|| UiSurface {
            surface_id: surface_id.into(),
            title: surface_id.replace('_', " "),
            accent_color: 0x5865f2,
            empty_text: "No entries.".into(),
            enabled: true,
        })
}

pub(crate) fn first_string_select(kind: &ComponentInteractionDataKind) -> Option<&str> {
    match kind {
        ComponentInteractionDataKind::StringSelect { values } => values.first().map(String::as_str),
        _ => None,
    }
}

pub(crate) fn first_role_select(kind: &ComponentInteractionDataKind) -> Option<u64> {
    match kind {
        ComponentInteractionDataKind::RoleSelect { values } => {
            values.first().map(|role| role.get())
        }
        _ => None,
    }
}

/// Truncate to at most `max` characters (not bytes — Discord counts
/// characters, and slicing on a byte boundary would panic on multi-byte
/// UTF-8). Appends '…' when truncated.
pub(crate) fn truncate_for_discord(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn inline_code(value: &str) -> String {
    format!("`{}`", value.replace('`', "'"))
}

pub(crate) fn suppress_mentions(value: &str) -> String {
    value.replace('@', "@\u{200b}")
}

fn workspace_display(value: &str, aliases: &std::collections::HashMap<String, String>) -> String {
    if let Some(alias) = value.strip_prefix('@') {
        return aliases.get(alias).map_or_else(
            || inline_code(value),
            |path| format!("{} ({})", inline_code(value), inline_code(path)),
        );
    }

    aliases
        .iter()
        .find(|(_, path)| path.as_str() == value)
        .map_or_else(
            || inline_code(value),
            |(alias, _)| {
                format!(
                    "{} ({})",
                    inline_code(&format!("@{alias}")),
                    inline_code(value)
                )
            },
        )
}

fn format_workspace_status(
    snapshot: &SessionSnapshot,
    channel_default: Option<&str>,
    aliases: &std::collections::HashMap<String, String>,
) -> String {
    let current = snapshot
        .working_dir
        .as_deref()
        .map(|path| workspace_display(path, aliases))
        .unwrap_or_else(|| "_No session workspace yet_".to_string());
    let default = channel_default
        .map(|spec| workspace_display(spec, aliases))
        .unwrap_or_else(|| "_Not configured_".to_string());
    let mut names: Vec<_> = aliases.keys().map(|name| format!("@{name}")).collect();
    names.sort();
    let available = if names.is_empty() {
        "_None_".to_string()
    } else {
        names
            .iter()
            .take(10)
            .map(|name| inline_code(name))
            .collect::<Vec<_>>()
            .join(", ")
    };

    truncate_for_discord(
        &format!(
            "📁 **Workspace status**\nCurrent session: {current}\nChannel default: {default}\nAvailable aliases: {available}"
        ),
        1900,
    )
}

fn format_workspace_list(
    aliases: &std::collections::HashMap<String, String>,
    channel_default: Option<&str>,
) -> String {
    let mut entries: Vec<_> = aliases.iter().collect();
    entries.sort_by_key(|(alias, _)| *alias);

    let mut lines = vec!["📚 **Available workspaces**".to_string()];
    if entries.is_empty() {
        lines.push("_No workspace aliases configured._".to_string());
    } else {
        lines.extend(
            entries
                .iter()
                .take(WORKSPACE_LIST_LIMIT)
                .map(|(alias, path)| {
                    format!(
                        "• {} — {}",
                        inline_code(&format!("@{alias}")),
                        inline_code(path)
                    )
                }),
        );
        if entries.len() > WORKSPACE_LIST_LIMIT {
            lines.push(format!(
                "_…and {} more workspace(s)._",
                entries.len() - WORKSPACE_LIST_LIMIT
            ));
        }
    }
    let default = channel_default
        .map(|spec| workspace_display(spec, aliases))
        .unwrap_or_else(|| "_Not configured_".to_string());
    lines.push(format!("Channel default: {default}"));
    truncate_for_discord(&lines.join("\n"), 1900)
}

fn session_state_presentation(
    state: SessionState,
    externally_detached: bool,
) -> (String, u32, String) {
    let presentation = agent_presentation();
    if externally_detached {
        return (
            format!("{} 接手中", presentation.name),
            0x9B59B6,
            format!(
                "主機上的 {} terminal 正在使用這個 session；正常離開後再回 Discord 繼續。",
                presentation.name
            ),
        );
    }
    let (state, colour, guidance) = match state {
        SessionState::Active => (
            "執行中",
            0x2ECC71,
            if presentation.local_handoff_enabled {
                "Agent 正在處理任務；可停止目前工作，但不要同時從 Cursor 操作。".to_string()
            } else {
                format!("{} 正在處理任務；可停止目前工作。", presentation.name)
            },
        ),
        SessionState::Suspended => (
            "可在 Discord 接續",
            0xF1C40F,
            "Session context 已保存；在這個 thread 傳送下一則訊息即可接續。".to_string(),
        ),
        SessionState::Persisted => (
            "可在 Discord 接續",
            0x3498DB,
            "Session context 已保存；在這個 thread 傳送下一則訊息即可載入。".to_string(),
        ),
        SessionState::None => (
            "尚未開始",
            0x95A5A6,
            if presentation.local_publish_enabled {
                "傳送第一個開發需求以建立 Cursor session，或 attach 一個本機 chat。".to_string()
            } else {
                format!("傳送第一個開發需求以建立 {} session。", presentation.name)
            },
        ),
    };
    (state.to_string(), colour, guidance)
}

fn session_close_confirmation() -> String {
    if agent_presentation().local_handoff_enabled || agent_presentation().local_publish_enabled {
        return "⚠️ **Close this session?** This stops current work, drops buffered messages, and removes the OpenAB session mapping. Choose whether to archive the Discord thread too. The repository and Cursor checkpoint are always kept."
            .to_string();
    }
    format!(
        "⚠️ **Close this session?** This stops current work, drops buffered messages, and removes the {} session context. Choose whether to archive the Discord thread too. Notion content is always kept.",
        agent_presentation().name
    )
}

fn session_closed_note(dropped: usize) -> String {
    if !agent_presentation().local_handoff_enabled && !agent_presentation().local_publish_enabled {
        let dropped = if dropped > 0 {
            format!(" {dropped} buffered message(s) were dropped.")
        } else {
            String::new()
        };
        return format!(
            "✅ {} session closed.{dropped} Notion content and the Discord thread were kept; send a new message to start a fresh session context.",
            agent_presentation().name
        );
    }
    if dropped > 0 {
        format!(
            "✅ Session closed and {dropped} buffered message(s) dropped. Cursor checkpoint was kept; send a new message to start a fresh session context."
        )
    } else {
        "✅ Session closed. Cursor checkpoint was kept; send a new message to start a fresh session context."
            .to_string()
    }
}

pub(crate) async fn archive_discord_thread(http: &Http, thread_id: u64) -> Result<(), String> {
    ChannelId::new(thread_id)
        .edit_thread(http, EditThread::new().archived(true))
        .await
        .map(|_| ())
        .map_err(|error| format!("Could not archive Discord thread: {error}"))
}

pub(crate) struct InteractionCard {
    pub(crate) content: String,
    pub(crate) embed: CreateEmbed,
    pub(crate) components: Vec<CreateActionRow>,
}

impl InteractionCard {
    pub(crate) fn into_message(self) -> CreateInteractionResponseMessage {
        CreateInteractionResponseMessage::new()
            .content(self.content)
            .embed(self.embed)
            .components(self.components)
    }

    pub(crate) fn into_edit(self) -> EditInteractionResponse {
        EditInteractionResponse::new()
            .content(self.content)
            .embed(self.embed)
            .components(self.components)
    }
}

fn session_control_card(
    snapshot: &SessionSnapshot,
    aliases: &HashMap<String, String>,
    channel_id: u64,
    task: Option<&TaskRecord>,
    note: Option<String>,
    config: &[ConfigOption],
) -> InteractionCard {
    let (state, colour, guidance) =
        session_state_presentation(snapshot.state, snapshot.externally_detached);
    let workspace = snapshot
        .working_dir
        .as_deref()
        .map(|path| workspace_display(path, aliases))
        .unwrap_or_else(|| "_Not assigned_".to_string());
    let mut embed = CreateEmbed::new()
        .title("🧵 Session 狀態與控制")
        .description(guidance)
        .colour(colour)
        .field("狀態", format!("**{state}**"), true)
        .field("Workspace", workspace, true);
    let model = crate::acp::config_prefs::current_label(config, "model");
    if let Some(model) = &model {
        embed = embed.field("Model", inline_code(model), true);
    }
    if let Some(mode) = crate::acp::config_prefs::current_label(config, "agent") {
        embed = embed.field("模式", inline_code(&mode), true);
    }
    let embed = embed
        .field(
            "Discord thread",
            inline_code(&channel_id.to_string()),
            false,
        )
        .footer(CreateEmbedFooter::new(format!(
            "一個 Discord thread 對應一個 {} session",
            agent_presentation().name
        )));
    let has_session = snapshot.state != SessionState::None;
    let mut buttons = vec![
        CreateButton::new("oab_session:refresh")
            .label("↻ Refresh")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_session:cancel")
            .label("■ Stop")
            .style(ButtonStyle::Secondary)
            .disabled(snapshot.state != SessionState::Active || snapshot.externally_detached),
    ];
    if agent_presentation().local_handoff_enabled {
        buttons.push(
            CreateButton::new("oab_session:detach")
                .label(format!("↗ Prepare for {}", agent_presentation().name))
                .style(ButtonStyle::Primary)
                .disabled(!has_session || snapshot.externally_detached),
        );
    }
    if model.is_some() {
        buttons.push(
            CreateButton::new("oab_cfg:model")
                .label("⚙️ Model")
                .style(ButtonStyle::Secondary),
        );
    }
    buttons.extend([
        CreateButton::new("oab_session:close")
            .label("✕ Close…")
            .style(ButtonStyle::Danger)
            .disabled(!has_session),
        CreateButton::new("oab_help:open")
            .label("❓ Help")
            .style(ButtonStyle::Secondary),
    ]);
    let mut components = vec![CreateActionRow::Buttons(buttons)];
    if let Some(task) = task.filter(|task| {
        task.queued_messages > 0 || matches!(task.state, TaskState::Queued | TaskState::Running)
    }) {
        components.push(CreateActionRow::Buttons(vec![queue_manager_button(task)]));
    }
    InteractionCard {
        content: note
            .map(|value| truncate_for_discord(&value, 1900))
            .unwrap_or_default(),
        embed,
        components,
    }
}

fn session_control_message(
    snapshot: &SessionSnapshot,
    aliases: &HashMap<String, String>,
    channel_id: u64,
    task: Option<&TaskRecord>,
    note: Option<String>,
    config: &[ConfigOption],
) -> CreateInteractionResponseMessage {
    session_control_card(snapshot, aliases, channel_id, task, note, config).into_message()
}

fn session_control_edit(
    snapshot: &SessionSnapshot,
    aliases: &HashMap<String, String>,
    channel_id: u64,
    task: Option<&TaskRecord>,
    note: Option<String>,
    config: &[ConfigOption],
) -> EditInteractionResponse {
    session_control_card(snapshot, aliases, channel_id, task, note, config).into_edit()
}

fn project_access_display(binding: &ProjectBinding) -> String {
    let additional = binding
        .access_user_ids
        .iter()
        .map(|id| format!("<@{id}>"))
        .chain(binding.access_role_ids.iter().map(|id| format!("<@&{id}>")))
        .collect::<Vec<_>>();
    let display = if additional.is_empty() {
        format!("<@{}> (creator)", binding.created_by)
    } else {
        format!(
            "<@{}> (creator), {}",
            binding.created_by,
            additional.join(", ")
        )
    };
    truncate_for_discord(&display, 1000)
}

/// Canonical (icon, label, colour) for a task's lifecycle state.
///
/// The label is Traditional Chinese, matching the rest of this card family's
/// copy and matching [`discord_session_ui::managed_session_presentation`]'s
/// wording for every state the two share (Running/Active, Ready/Suspended,
/// Cursor, Closed): the Session Manager and a task's own Status Card must
/// describe the same underlying session the same way, not drift into two
/// vocabularies for one concept.
fn task_state_presentation(state: TaskState) -> (&'static str, &'static str, u32) {
    match state {
        TaskState::Queued => ("⏳", "排隊中", 0xF1C40F),
        TaskState::Running => ("🟢", "執行中", 0x2ECC71),
        TaskState::Ready => ("🟦", "待你回應", 0x3498DB),
        TaskState::Cursor => ("🖥️", "Cursor 接手中", 0x9B59B6),
        TaskState::Failed => ("🔴", "失敗", 0xE74C3C),
        TaskState::Closed => ("⚫", "已關閉", 0x95A5A6),
    }
}

/// Can a new request be sent into this thread's session right now?
///
/// `Queued` and `Running` accept one: the dispatcher queues it exactly as it
/// queues a message typed by hand, and the Queue Manager can then edit, reorder
/// or drop it. Refusing here while accepting free-form text would make the
/// admin-vetted shortcut the *more* restricted path, which is backwards.
///
/// `Cursor` and `Closed` do not: Discord is not holding the session.
fn accepts_session_request(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Queued | TaskState::Running | TaskState::Ready | TaskState::Failed
    )
}

/// Repository commands run a fixed argv in the bound repository with a cleared
/// environment; they never touch the Cursor session. The only thing they need
/// is a thread that is still bound to a project, so every live state offers
/// them — including `Running`, which is exactly when someone wants to look at
/// `git status` without interrupting the agent.
fn offers_repository_commands(state: TaskState) -> bool {
    state != TaskState::Closed
}

fn task_status_embed(task: &TaskRecord) -> CreateEmbed {
    let surface = control_ui_surface("task_status");
    let (icon, state, colour) = task_state_presentation(task.state);
    let mut embed = CreateEmbed::new()
        .title(format!("{icon} {}", task.title))
        .description(match task.state {
            TaskState::Queued => "需求已排入 queue，OpenAB 會依序處理。",
            TaskState::Running => "Agent 正在處理目前的需求。",
            TaskState::Ready => {
                "本輪已完成。可自由輸入需求、套用 Quick Action，或執行 repository command；都留在目前 thread。"
            }
            TaskState::Cursor => "Session 已交給主機上的 Cursor terminal。",
            TaskState::Failed => "本輪執行失敗；請查看下方訊息後重試或調整需求。",
            TaskState::Closed => "Session 已關閉；新訊息將建立新的 session context。",
        })
        .colour(colour)
        .field("狀態", format!("**{state}**"), true)
        .field(
            "Workspace",
            inline_code(&format!("@{}", task.workspace_alias)),
            true,
        )
        .field("Started by", format!("<@{}>", task.created_by), true);
    if let Some(model) = task.model.as_deref() {
        embed = embed.field("Model", inline_code(model), true);
    }
    embed = embed.field("Task thread", format!("<#{}>", task.thread_id), false);
    if task.queued_messages > 0 {
        embed = embed.field(
            "訊息 Queue",
            format!(
                "{} 則待處理\n使用下方「📋 訊息 Queue」查看或調整。",
                task.queued_messages
            ),
            true,
        );
    }
    if let Some(error) = task.last_error.as_deref() {
        embed = embed.field("Last error", truncate_for_discord(error, 900), false);
    }
    if task.state == TaskState::Cursor {
        embed = embed.field(
            "在電腦執行",
            format!(
                "```bash\nmake session-resume-sync THREAD_ID={}\n```\n本機的新對話會同步到此處；輸入 `/exit` 後可回 Discord 接續。",
                task.thread_id
            ),
            false,
        );
    }
    embed.footer(CreateEmbedFooter::new(format!(
        "{} · Updated {} UTC",
        surface.title,
        task.updated_at.format("%Y-%m-%d %H:%M")
    )))
}

fn task_control_rows(task: &TaskRecord) -> Vec<CreateActionRow> {
    let help = || {
        CreateButton::new("oab_help:open")
            .label("❓ Help")
            .style(ButtonStyle::Secondary)
    };
    let project = || {
        CreateButton::new_link(format!(
            "https://discord.com/channels/{}/{}",
            task.guild_id, task.project_channel_id
        ))
        .label("← Project")
    };
    let quick_actions = || {
        // Secondary, not Success: opening the preset picker is not a confirm
        // action, and Ready already has its own highlighted CTA (Continue).
        CreateButton::new("oab_task:actions")
            .label("⚡ Quick actions")
            .style(ButtonStyle::Secondary)
    };
    let commands = || {
        CreateButton::new("oab_task:commands")
            .label("⌨ Repository commands")
            .style(ButtonStyle::Secondary)
    };

    // Row 1 is "give the session more work / inspect the repository" and is
    // offered in every state that can honour it. Row 2 is lifecycle control.
    // Discord allows five buttons per row, which is why they are split.
    let mut shortcuts = Vec::new();
    if task.state == TaskState::Ready {
        shortcuts.push(
            CreateButton::new("oab_task:continue")
                .label("💬 Continue")
                .style(ButtonStyle::Primary),
        );
    }
    if task.state == TaskState::Failed && task.last_prompt.is_some() {
        shortcuts.push(
            // 🔁, not ↻: ↻ is reserved for "Check status"/"Refresh" elsewhere
            // on this same card family, which only re-reads state. Retry
            // re-sends the failed request, a materially different action —
            // sharing one glyph for both risks a misclick reading as "just
            // refreshing" when it actually resubmits work.
            CreateButton::new("oab_task:retry")
                .label("🔁 Retry")
                .style(ButtonStyle::Primary),
        );
        shortcuts.push(
            CreateButton::new("oab_task:edit")
                .label("✏️ Edit and retry")
                .style(ButtonStyle::Secondary),
        );
    }
    if accepts_session_request(task.state) {
        shortcuts.push(quick_actions());
    }
    if offers_repository_commands(task.state) {
        shortcuts.push(commands());
    }

    let lifecycle = match task.state {
        TaskState::Queued => vec![
            queue_manager_button(task),
            CreateButton::new("oab_session:refresh")
                .label("↻ Check status")
                .style(ButtonStyle::Secondary),
            help(),
        ],
        TaskState::Running => vec![
            CreateButton::new("oab_session:cancel")
                .label("■ Stop")
                .style(ButtonStyle::Danger),
            queue_manager_button(task),
            CreateButton::new("oab_session:refresh")
                .label("↻ Refresh")
                .style(ButtonStyle::Secondary),
            help(),
        ],
        TaskState::Ready => {
            let mut buttons = Vec::new();
            if agent_presentation().local_handoff_enabled {
                buttons.push(
                    CreateButton::new("oab_session:detach")
                        .label("🖥️ Continue on computer")
                        .style(ButtonStyle::Secondary),
                );
            }
            buttons.extend([
                CreateButton::new("oab_session:close")
                    .label("✕ Close…")
                    .style(ButtonStyle::Danger),
                help(),
            ]);
            buttons
        }
        TaskState::Cursor => vec![
            CreateButton::new("oab_session:refresh")
                .label("↻ Check status")
                .style(ButtonStyle::Secondary),
            project(),
            help(),
        ],
        TaskState::Failed => {
            let mut buttons = vec![CreateButton::new("oab_task:error")
                .label("🔍 Error details")
                .style(ButtonStyle::Secondary)];
            if agent_presentation().local_handoff_enabled {
                buttons.push(
                    CreateButton::new("oab_session:detach")
                        .label(format!("🖥️ Use {}", agent_presentation().name))
                        .style(ButtonStyle::Secondary),
                );
            }
            buttons.extend([
                CreateButton::new("oab_session:close")
                    .label("✕ Close…")
                    .style(ButtonStyle::Danger),
                project(),
                help(),
            ]);
            buttons
        }
        TaskState::Closed => vec![project(), help()],
    };

    let mut rows = Vec::new();
    if !shortcuts.is_empty() {
        rows.push(CreateActionRow::Buttons(shortcuts));
    }
    rows.push(CreateActionRow::Buttons(lifecycle));
    rows
}

/// Opens this thread's message dispatch queue — unrelated to the per-project
/// Repository Command Queue behind `oab_repo_queue:open` (see
/// `project_commands_message`). "訊息" keeps the two visually distinct even
/// though both use the 📋 emoji and a trailing count.
fn queue_manager_button(task: &TaskRecord) -> CreateButton {
    CreateButton::new("oab_queue:open")
        .label(format!("📋 訊息 Queue（{}）", task.queued_messages))
        .style(ButtonStyle::Primary)
}

fn should_post_queue_notice(previous: &TaskRecord) -> bool {
    matches!(
        (previous.state, previous.queued_messages),
        (TaskState::Running, 0) | (TaskState::Queued, 1)
    )
}

fn queue_enqueued_notice(task: &TaskRecord) -> CreateMessage {
    CreateMessage::new()
        .embed(
            CreateEmbed::new()
                .title("📥 新需求已加入 Queue")
                .description(format!(
                    "{} 正在處理其他需求。這則需求會依序執行，可從下方開啟 Queue Manager 查看、編輯或移除。",
                    agent_presentation().name
                ))
                .colour(0xF1C40F)
                .field(
                    "等待中",
                    format!("**{}** request(s)", task.queued_messages),
                    true,
                )
                .footer(CreateEmbedFooter::new(
                    "後續排隊需求只會更新 Task Status，避免重複通知",
                )),
        )
        .components(vec![CreateActionRow::Buttons(vec![queue_manager_button(
            task,
        )])])
}

fn task_status_message(task: &TaskRecord) -> CreateMessage {
    CreateMessage::new()
        .embed(task_status_embed(task))
        .components(task_control_rows(task))
}

pub(crate) fn task_status_edit(task: &TaskRecord) -> EditMessage {
    EditMessage::new()
        .content("")
        .embed(task_status_embed(task))
        .components(task_control_rows(task))
}

fn task_status_interaction_edit(
    task: &TaskRecord,
    note: Option<String>,
) -> EditInteractionResponse {
    EditInteractionResponse::new()
        .content(
            note.map(|value| truncate_for_discord(&value, 1900))
                .unwrap_or_default(),
        )
        .embed(task_status_embed(task))
        .components(task_control_rows(task))
}

fn project_recent_tasks(tasks: &[TaskRecord]) -> String {
    if tasks.is_empty() {
        return format!("_{}_", control_ui_surface("project_home").empty_text);
    }
    tasks
        .iter()
        .take(5)
        .map(|task| {
            let (icon, state, _) = task_state_presentation(task.state);
            format!(
                "{icon} <#{}> · {state} · <t:{}:R>",
                task.thread_id,
                task.updated_at.timestamp()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn project_info_embed(binding: &ProjectBinding) -> CreateEmbed {
    let surface = control_ui_surface("project_home");
    CreateEmbed::new()
        .title(format!("📁 @{}", binding.workspace_alias))
        .description(
            format!(
                "This channel is a project home. Each top-level development request creates an isolated Discord thread and {} session.",
                agent_presentation().name
            ),
        )
        .colour(surface.accent_color)
        .field(
            "Workspace",
            inline_code(&format!("@{}", binding.workspace_alias)),
            true,
        )
        .field("Access", project_access_display(binding), false)
        .footer(CreateEmbedFooter::new(format!(
            "{} · Managed by OpenAB",
            surface.title
        )))
}

const KNOWLEDGE_CARDS_PREFIX: &str = "OPENAB_KNOWLEDGE_CARDS_V1";
const KNOWLEDGE_CARDS_INVALID_FALLBACK: &str =
    "⚠️ Knowledge 卡片驗證失敗，無法顯示結構化結果。請再試一次，或改以文字回覆。";
const KNOWLEDGE_CARD_TITLE_MAX: usize = 80;
const KNOWLEDGE_CARD_META_MAX: usize = 120;
const KNOWLEDGE_CARD_SUMMARY_MAX: usize = 160;
const KNOWLEDGE_CARD_NEXT_STEP_MAX: usize = 160;
const KNOWLEDGE_CARD_URL_MAX: usize = 200;
const KNOWLEDGE_EMBED_DESCRIPTION_MAX: usize = 4096;
const KNOWLEDGE_MESSAGE_CONTENT_MAX: usize = 1900;
const KNOWLEDGE_RESULTS_MAX: usize = 25;
const KNOWLEDGE_RESULTS_PAGE_SIZE: usize = 5;
const KNOWLEDGE_PAGINATION_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const KNOWLEDGE_PAGINATION_CACHE_MAX: usize = 256;

/// Channel → Discord user who last submitted a Knowledge prompt in that thread.
/// Used to bind `capture_preview` and pagination controls to the initiator.
static KNOWLEDGE_CAPTURE_OWNERS: LazyLock<Mutex<HashMap<u64, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct KnowledgePaginationEntry {
    envelope: KnowledgeCardEnvelope,
    channel_id: u64,
    owner_id: Option<u64>,
    created_at: std::time::Instant,
}

static KNOWLEDGE_PAGINATION: LazyLock<Mutex<HashMap<u64, KnowledgePaginationEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn remember_knowledge_capture_owner(channel_id: u64, user_id: u64) {
    match KNOWLEDGE_CAPTURE_OWNERS.lock() {
        Ok(mut owners) => {
            owners.insert(channel_id, user_id);
        }
        Err(poisoned) => {
            poisoned.into_inner().insert(channel_id, user_id);
        }
    }
}

fn knowledge_capture_owner(channel_id: u64) -> Option<u64> {
    match KNOWLEDGE_CAPTURE_OWNERS.lock() {
        Ok(owners) => owners.get(&channel_id).copied(),
        Err(poisoned) => poisoned.into_inner().get(&channel_id).copied(),
    }
}

fn clear_knowledge_capture_owner(channel_id: u64) {
    match KNOWLEDGE_CAPTURE_OWNERS.lock() {
        Ok(mut owners) => {
            owners.remove(&channel_id);
        }
        Err(poisoned) => {
            poisoned.into_inner().remove(&channel_id);
        }
    }
}

fn remember_knowledge_pagination(
    message_id: u64,
    channel_id: u64,
    owner_id: Option<u64>,
    envelope: KnowledgeCardEnvelope,
) {
    let now = std::time::Instant::now();
    let mut entries = KNOWLEDGE_PAGINATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries.retain(|_, entry| now.duration_since(entry.created_at) < KNOWLEDGE_PAGINATION_TTL);
    if entries.len() >= KNOWLEDGE_PAGINATION_CACHE_MAX {
        if let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, entry)| entry.created_at)
            .map(|(message_id, _)| *message_id)
        {
            entries.remove(&oldest);
        }
    }
    entries.insert(
        message_id,
        KnowledgePaginationEntry {
            envelope,
            channel_id,
            owner_id,
            created_at: now,
        },
    );
}

fn knowledge_pagination(message_id: u64) -> Option<KnowledgePaginationEntry> {
    let now = std::time::Instant::now();
    let mut entries = KNOWLEDGE_PAGINATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries.retain(|_, entry| now.duration_since(entry.created_at) < KNOWLEDGE_PAGINATION_TTL);
    entries.get(&message_id).cloned()
}

fn knowledge_cards_marker_present(content: &str) -> bool {
    content
        .lines()
        .any(|line| line.trim() == KNOWLEDGE_CARDS_PREFIX)
}

#[derive(Clone, Debug, Deserialize)]
struct KnowledgeCardEnvelope {
    kind: String,
    heading: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    inbox_id: String,
    #[serde(default)]
    item_index: u16,
    #[serde(default)]
    batch_id: String,
    #[serde(default)]
    plan_id: String,
    #[serde(default)]
    total: u16,
    #[serde(default)]
    queued: u16,
    #[serde(default)]
    ready: u16,
    #[serde(default)]
    accepted: u16,
    #[serde(default)]
    skipped: u16,
    #[serde(default)]
    failed: u16,
    #[serde(default)]
    job_run: Option<ScheduledJobRun>,
    /// Bulk article mirror for the retention cron run. Never rendered into
    /// the Discord card; it travels to the Admin Bot telemetry API instead.
    #[serde(default)]
    articles: Vec<ScheduledArticle>,
    items: Vec<KnowledgeCardItem>,
}

#[derive(Clone, Debug, Deserialize)]
struct KnowledgeCardItem {
    title: String,
    url: String,
    #[serde(default)]
    meta: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    source_id: String,
    #[serde(default)]
    target_page_id: String,
    #[serde(default)]
    queue_page_id: String,
    #[serde(default)]
    delete_after: String,
    #[serde(default)]
    next_step: String,
    #[serde(default)]
    intake_id: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    match_state: String,
}

const DISCORD_COMPONENTS_V2_FLAG: u64 = 1 << 15;

#[derive(Debug, Serialize)]
struct ComponentsV2Message {
    flags: u64,
    components: Vec<ComponentsV2Component>,
    allowed_mentions: ComponentsV2AllowedMentions,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_reference: Option<ComponentsV2MessageReference>,
}

#[derive(Debug, Serialize)]
struct ComponentsV2AllowedMentions {
    parse: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ComponentsV2MessageReference {
    message_id: String,
    channel_id: String,
    fail_if_not_exists: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ComponentsV2Component {
    ActionRow(ComponentsV2ActionRow),
    Container(ComponentsV2Container),
    Section(ComponentsV2Section),
    Text(ComponentsV2Text),
    Separator(ComponentsV2Separator),
}

#[derive(Debug, Serialize)]
struct ComponentsV2ActionRow {
    #[serde(rename = "type")]
    component_type: u8,
    components: Vec<ComponentsV2Button>,
}

#[derive(Debug, Serialize)]
struct ComponentsV2Button {
    #[serde(rename = "type")]
    component_type: u8,
    style: u8,
    label: String,
    custom_id: String,
    disabled: bool,
}

#[derive(Debug, Serialize)]
struct ComponentsV2Container {
    #[serde(rename = "type")]
    component_type: u8,
    accent_color: u32,
    components: Vec<ComponentsV2Component>,
}

#[derive(Debug, Serialize)]
struct ComponentsV2Section {
    #[serde(rename = "type")]
    component_type: u8,
    components: Vec<ComponentsV2Component>,
    accessory: ComponentsV2LinkButton,
}

#[derive(Debug, Serialize)]
struct ComponentsV2Text {
    #[serde(rename = "type")]
    component_type: u8,
    content: String,
}

#[derive(Debug, Serialize)]
struct ComponentsV2Separator {
    #[serde(rename = "type")]
    component_type: u8,
    divider: bool,
    spacing: u8,
}

#[derive(Debug, Serialize)]
struct ComponentsV2LinkButton {
    #[serde(rename = "type")]
    component_type: u8,
    style: u8,
    label: String,
    url: String,
}

#[derive(Debug, Deserialize)]
struct ComponentsV2CreatedMessage {
    id: String,
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let shortened = value.chars().take(max - 1).collect::<String>();
    format!("{}…", shortened.trim_end())
}

fn normalize_knowledge_meta(meta: &str) -> String {
    meta.split(['｜', '|'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn escape_markdown_link_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn compact_notion_page_id(value: &str) -> Option<String> {
    let compact = value.replace('-', "");
    (compact.len() == 32 && compact.chars().all(|ch| ch.is_ascii_hexdigit()))
        .then(|| compact.to_ascii_lowercase())
}

fn knowledge_source_is_known(source_id: &str) -> bool {
    knowledge_scheduled_source(source_id).is_some()
}

fn parse_knowledge_card_envelope(content: &str) -> Option<KnowledgeCardEnvelope> {
    let lines = content.lines().collect::<Vec<_>>();
    // Agents occasionally explain or quote the card contract before emitting the
    // actual envelope. Prefer the final marker so a valid final payload is not
    // rejected because an earlier example left trailing content behind it.
    if let Some(marker) = lines
        .iter()
        .rposition(|line| line.trim() == KNOWLEDGE_CARDS_PREFIX)
    {
        if let Some(payload) = lines.get(marker + 1..) {
            if let Some(envelope) = parse_knowledge_card_payload(&payload.join("\n")) {
                return Some(envelope);
            }
        }
    }
    // The marker is still the contract, but models drop it often enough that a
    // whole scheduled run has been lost to one missing line — the payload was
    // correct and simply went unrecognised, with no error anywhere. The envelope
    // schema is strict (a closed `kind` set, plus validation downstream) and
    // this only ever sees the agent's own output, never user input, so a message
    // that is nothing but a valid envelope is safe to accept on its own.
    let envelope = parse_knowledge_card_payload(content)?;
    warn!(
        kind = %envelope.kind,
        "accepted a knowledge card payload that omitted the {KNOWLEDGE_CARDS_PREFIX} marker"
    );
    Some(envelope)
}

fn parse_knowledge_card_payload(payload: &str) -> Option<KnowledgeCardEnvelope> {
    let payload = payload
        .trim_start()
        .trim_start_matches("```json")
        .trim_start();
    let payload = payload.trim_start_matches("```").trim_start();
    let mut stream =
        serde_json::Deserializer::from_str(payload).into_iter::<KnowledgeCardEnvelope>();
    let envelope = stream.next()?.ok()?;
    let trailing = payload.get(stream.byte_offset()..)?.trim();
    if !trailing.is_empty() && trailing != "```" {
        return None;
    }
    Some(envelope)
}

/// True when `content` is a fully validated knowledge-cards payload that should
/// be delivered to Discord unsplit so the marker/JSON are not broken apart.
pub fn knowledge_cards_payload_is_valid(content: &str) -> bool {
    parse_and_validate_knowledge_cards(content).is_ok()
}

/// Validates a knowledge-cards envelope, naming the first failed check so an
/// operator can tell a malformed card apart from a merely unsupported one.
fn parse_and_validate_knowledge_cards(
    content: &str,
) -> Result<(KnowledgeCardEnvelope, Option<&'static KnowledgeSource>), &'static str> {
    let envelope =
        parse_knowledge_card_envelope(content).ok_or("envelope is not parseable JSON")?;
    let max_items = if matches!(
        envelope.kind.as_str(),
        "search" | "synthesis" | "project_notes" | "epub_audit"
    ) {
        KNOWLEDGE_RESULTS_MAX
    } else {
        KNOWLEDGE_RESULTS_PAGE_SIZE
    };
    let empty_retention_run =
        envelope.kind == "retention" && envelope.items.is_empty() && envelope.job_run.is_some();
    if !empty_retention_run && envelope.items.is_empty() {
        return Err("items is empty");
    }
    if envelope.items.len() > max_items {
        return Err("items exceeds the per-card maximum");
    }
    if envelope.kind != "search"
        && envelope.kind != "synthesis"
        && envelope.kind != "retention"
        && envelope.kind != "project_notes"
        && envelope.kind != "project_note_preview"
        && envelope.kind != "capture_preview"
        && envelope.kind != "capture_inbox_preview"
        && envelope.kind != "epub_intake_preview"
        && envelope.kind != "epub_audit"
        && envelope.kind != "reading_expect_review"
        && envelope.kind != "reading_epub_match_review"
    {
        return Err("kind is not a supported card contract");
    }

    let project = if envelope.kind == "project_notes" || envelope.kind == "project_note_preview" {
        Some(knowledge_side_project(&envelope.project_id).ok_or("project_id is unknown")?)
    } else {
        None
    };
    if envelope.kind == "project_note_preview" && envelope.items.len() != 1 {
        return Err("project_note_preview needs exactly one item");
    }
    if envelope.kind == "epub_intake_preview" && envelope.items.len() != 1 {
        return Err("epub_intake_preview needs exactly one item");
    }
    if envelope.kind == "capture_inbox_preview" {
        if envelope.items.len() != 1 {
            return Err("capture_inbox_preview needs exactly one item");
        }
        if uuid::Uuid::parse_str(envelope.inbox_id.trim()).is_err() {
            return Err("capture_inbox_preview is missing a valid inbox_id");
        }
        if !(1..=10).contains(&envelope.item_index) {
            return Err("capture_inbox_preview is missing a valid item_index");
        }
        let progress_total = u32::from(envelope.queued)
            + u32::from(envelope.ready)
            + u32::from(envelope.accepted)
            + u32::from(envelope.skipped)
            + u32::from(envelope.failed);
        if !(2..=10).contains(&envelope.total) || progress_total != u32::from(envelope.total) {
            return Err("capture_inbox_preview has invalid progress counters");
        }
    }
    if envelope.kind == "reading_expect_review" {
        if envelope.items.len() != 1 {
            return Err("reading_expect_review needs exactly one item");
        }
        if uuid::Uuid::parse_str(envelope.batch_id.trim()).is_err() {
            return Err("reading_expect_review is missing a valid batch_id");
        }
        if envelope.item_index == 0 {
            return Err("reading_expect_review is missing a valid item_index");
        }
    }
    if envelope.kind == "reading_epub_match_review" {
        if envelope.items.len() != 1 {
            return Err("reading_epub_match_review needs exactly one item");
        }
        if uuid::Uuid::parse_str(envelope.plan_id.trim()).is_err() {
            return Err("reading_epub_match_review is missing a valid plan_id");
        }
        if envelope.item_index == 0 {
            return Err("reading_epub_match_review is missing a valid item_index");
        }
        if !matches!(
            envelope.items[0].match_state.as_str(),
            "high" | "medium" | "low" | "already_linked" | "not_in_notion"
        ) {
            return Err("reading_epub_match_review has an invalid match_state");
        }
    }
    if matches!(envelope.kind.as_str(), "synthesis" | "epub_audit")
        && envelope.overview.trim().is_empty()
    {
        return Err("overview is required for this kind");
    }
    if envelope.job_run.is_some() && envelope.kind != "retention" {
        return Err("job_run is only valid on a retention card");
    }
    if let Some(run) = &envelope.job_run {
        validate_scheduled_job_run(run).map_err(|_| "job_run failed validation")?;
    }
    if !envelope.articles.is_empty() {
        if envelope.kind != "retention" || envelope.job_run.is_none() {
            return Err("articles are only valid on a retention job run");
        }
        validate_scheduled_articles(&envelope.articles)
            .map_err(|_| "articles failed validation")?;
    }

    for item in &envelope.items {
        let requires_url = envelope.kind != "project_note_preview";
        let notion_only = envelope.kind != "capture_preview"
            && envelope.kind != "capture_inbox_preview"
            && envelope.kind != "epub_audit"
            && envelope.kind != "reading_epub_match_review";
        let url = item.url.trim();
        if requires_url && !knowledge_card_url_is_valid(url, notion_only) {
            return Err("an item url is missing or not an allowed https link");
        }
        if item.title.trim().is_empty() {
            return Err("an item title is empty");
        }
        if envelope.kind == "retention" {
            if item.delete_after.trim().is_empty() || !knowledge_source_is_known(&item.source_id) {
                return Err("a retention item is missing delete_after or a known source_id");
            }
            compact_notion_page_id(&item.target_page_id)
                .ok_or("a retention item has an invalid target_page_id")?;
            compact_notion_page_id(&item.queue_page_id)
                .ok_or("a retention item has an invalid queue_page_id")?;
        }
        if envelope.kind == "epub_intake_preview"
            && (uuid::Uuid::parse_str(item.intake_id.trim()).is_err()
                || item.sha256.len() != 64
                || !item.sha256.chars().all(|ch| ch.is_ascii_hexdigit()))
        {
            return Err("epub_intake_preview needs a valid intake_id and sha256");
        }
    }

    Ok((envelope, project))
}

fn knowledge_card_url_is_valid(url: &str, notion_only: bool) -> bool {
    if url.is_empty() || url.len() > KNOWLEDGE_CARD_URL_MAX || url.contains(')') {
        return false;
    }
    if notion_only {
        url.starts_with("https://app.notion.com/")
    } else {
        url.starts_with("https://")
    }
}

fn knowledge_card_link_label(kind: &str, url: &str) -> &'static str {
    if kind != "epub_audit" || url.starts_with("https://app.notion.com/") {
        "開啟 Notion"
    } else if url.starts_with("https://drive.google.com/") {
        "開啟 Drive"
    } else if url.starts_with("https://discord.com/") {
        "開啟 Discord"
    } else {
        "開啟連結"
    }
}

fn knowledge_item_body(item: &KnowledgeCardItem) -> String {
    let mut body = String::new();
    let meta = normalize_knowledge_meta(item.meta.trim());
    if !meta.is_empty() {
        body.push_str(&truncate_chars(&meta, KNOWLEDGE_CARD_META_MAX));
    }
    if !item.summary.trim().is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&truncate_chars(
            item.summary.trim(),
            KNOWLEDGE_CARD_SUMMARY_MAX,
        ));
    }
    if !item.next_step.trim().is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!(
            "**下一步**：{}",
            truncate_chars(item.next_step.trim(), KNOWLEDGE_CARD_NEXT_STEP_MAX)
        ));
    }
    body
}

fn components_v2_text(content: impl Into<String>) -> ComponentsV2Component {
    ComponentsV2Component::Text(ComponentsV2Text {
        component_type: 10,
        content: content.into(),
    })
}

fn components_v2_separator() -> ComponentsV2Component {
    ComponentsV2Component::Separator(ComponentsV2Separator {
        component_type: 14,
        divider: true,
        spacing: 1,
    })
}

fn knowledge_components_v2_message(
    content: &str,
    channel_id: u64,
    reply_to_message_id: Option<u64>,
) -> Option<ComponentsV2Message> {
    let (envelope, _) = parse_and_validate_knowledge_cards(content).ok()?;
    knowledge_components_v2_page_message(&envelope, channel_id, reply_to_message_id, 0)
}

fn knowledge_components_v2_page_message(
    envelope: &KnowledgeCardEnvelope,
    channel_id: u64,
    reply_to_message_id: Option<u64>,
    page: usize,
) -> Option<ComponentsV2Message> {
    if !matches!(
        envelope.kind.as_str(),
        "search" | "synthesis" | "project_notes" | "epub_audit"
    ) {
        return None;
    }
    let page_count = envelope.items.len().div_ceil(KNOWLEDGE_RESULTS_PAGE_SIZE);
    if page >= page_count {
        return None;
    }
    let page_start = page * KNOWLEDGE_RESULTS_PAGE_SIZE;
    let page_end = (page_start + KNOWLEDGE_RESULTS_PAGE_SIZE).min(envelope.items.len());

    let accent_color = match envelope.kind.as_str() {
        "project_notes" => 0x57F287,
        "synthesis" => 0xF2C94C,
        "epub_audit" => 0x5865F2,
        _ => 0x2F80ED,
    };
    let heading = truncate_chars(envelope.heading.trim(), 240);
    let heading = if heading.is_empty() {
        "Knowledge".to_string()
    } else {
        suppress_mentions(&heading)
    };
    let mut card_components = vec![components_v2_text(format!("## {heading}"))];

    if matches!(envelope.kind.as_str(), "synthesis" | "epub_audit") {
        card_components.push(components_v2_text(suppress_mentions(&truncate_chars(
            envelope.overview.trim(),
            KNOWLEDGE_MESSAGE_CONTENT_MAX,
        ))));
    }
    card_components.push(components_v2_separator());

    for (page_index, item) in envelope.items[page_start..page_end].iter().enumerate() {
        if page_index > 0 {
            card_components.push(components_v2_separator());
        }
        let index = page_start + page_index;
        let title =
            escape_markdown_link_text(&truncate_chars(item.title.trim(), KNOWLEDGE_CARD_TITLE_MAX));
        let mut item_content = format!("### {:02} · {}", index + 1, suppress_mentions(&title));
        let meta = normalize_knowledge_meta(item.meta.trim());
        if !meta.is_empty() {
            item_content.push_str("\n-# ");
            item_content.push_str(&suppress_mentions(&truncate_chars(
                &meta,
                KNOWLEDGE_CARD_META_MAX,
            )));
        }
        if !item.summary.trim().is_empty() {
            item_content.push_str("\n\n");
            item_content.push_str(&suppress_mentions(&truncate_chars(
                item.summary.trim(),
                KNOWLEDGE_CARD_SUMMARY_MAX,
            )));
        }
        if !item.next_step.trim().is_empty() {
            item_content.push_str("\n\n**下一步**　");
            item_content.push_str(&suppress_mentions(&truncate_chars(
                item.next_step.trim(),
                KNOWLEDGE_CARD_NEXT_STEP_MAX,
            )));
        }
        card_components.push(ComponentsV2Component::Section(ComponentsV2Section {
            component_type: 9,
            components: vec![components_v2_text(item_content)],
            accessory: ComponentsV2LinkButton {
                component_type: 2,
                style: 5,
                label: knowledge_card_link_label(&envelope.kind, item.url.trim()).to_string(),
                url: item.url.trim().to_string(),
            },
        }));
    }

    card_components.push(components_v2_separator());
    let footer = if page_count > 1 {
        format!(
            "-# Knowledge · 共 {} 筆 · 第 {} / {} 頁",
            envelope.items.len(),
            page + 1,
            page_count
        )
    } else {
        format!("-# Knowledge · {} 筆", envelope.items.len())
    };
    card_components.push(components_v2_text(footer));
    if page_count > 1 {
        card_components.push(ComponentsV2Component::ActionRow(ComponentsV2ActionRow {
            component_type: 1,
            components: vec![
                ComponentsV2Button {
                    component_type: 2,
                    style: 2,
                    label: "◀ 上一頁".to_string(),
                    custom_id: format!("oab_knowledge_page:{}", page.saturating_sub(1)),
                    disabled: page == 0,
                },
                ComponentsV2Button {
                    component_type: 2,
                    style: 2,
                    label: format!("{} / {}", page + 1, page_count),
                    custom_id: format!("oab_knowledge_page:status:{page}"),
                    disabled: true,
                },
                ComponentsV2Button {
                    component_type: 2,
                    style: 2,
                    label: "下一頁 ▶".to_string(),
                    custom_id: format!("oab_knowledge_page:{}", (page + 1).min(page_count - 1)),
                    disabled: page + 1 == page_count,
                },
            ],
        }));
    }

    Some(ComponentsV2Message {
        flags: DISCORD_COMPONENTS_V2_FLAG,
        components: vec![ComponentsV2Component::Container(ComponentsV2Container {
            component_type: 17,
            accent_color,
            components: card_components,
        })],
        allowed_mentions: ComponentsV2AllowedMentions { parse: Vec::new() },
        message_reference: reply_to_message_id.map(|message_id| ComponentsV2MessageReference {
            message_id: message_id.to_string(),
            channel_id: channel_id.to_string(),
            fail_if_not_exists: false,
        }),
    })
}

fn ranked_knowledge_list_embed(kind: &str, items: &[KnowledgeCardItem]) -> Option<CreateEmbed> {
    let mut description = String::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            description.push_str("\n\n");
        }
        let title =
            escape_markdown_link_text(&truncate_chars(item.title.trim(), KNOWLEDGE_CARD_TITLE_MAX));
        let url = item.url.trim();
        description.push_str(&format!("**{}.** [{}]({})", index + 1, title, url));
        let body = knowledge_item_body(item);
        if !body.is_empty() {
            description.push('\n');
            description.push_str(&body);
        }
    }
    if description.chars().count() > KNOWLEDGE_EMBED_DESCRIPTION_MAX {
        description = truncate_chars(&description, KNOWLEDGE_EMBED_DESCRIPTION_MAX);
    }
    let colour = match kind {
        "project_notes" => 0x57F287,
        "synthesis" => 0xF2C94C,
        _ => 0x2F80ED,
    };
    Some(
        CreateEmbed::new()
            .description(description)
            .colour(colour)
            .footer(CreateEmbedFooter::new(format!(
                "Knowledge · {} 筆",
                items.len()
            ))),
    )
}

#[cfg(test)]
fn knowledge_cards_message(content: &str) -> Option<CreateMessage> {
    knowledge_cards_message_for(content, None)
}

fn knowledge_cards_message_for(content: &str, capture_owner: Option<u64>) -> Option<CreateMessage> {
    let catalog = knowledge_catalog();
    let (envelope, project) = parse_and_validate_knowledge_cards(content).ok()?;

    let heading = truncate_chars(envelope.heading.trim(), 240);
    let message_content = if matches!(envelope.kind.as_str(), "synthesis" | "epub_audit") {
        let overview = truncate_chars(
            envelope.overview.trim(),
            KNOWLEDGE_MESSAGE_CONTENT_MAX.saturating_sub(heading.chars().count() + 2),
        );
        suppress_mentions(&format!("{heading}\n\n{overview}"))
    } else {
        suppress_mentions(&heading)
    };
    let mut message = CreateMessage::new().content(message_content);

    if envelope.kind == "retention" && envelope.items.is_empty() {
        return Some(message);
    }

    if envelope.kind == "search"
        || envelope.kind == "synthesis"
        || envelope.kind == "project_notes"
        || envelope.kind == "epub_audit"
    {
        return Some(message.embeds(vec![ranked_knowledge_list_embed(
            &envelope.kind,
            &envelope.items,
        )?]));
    }

    let mut embeds = Vec::with_capacity(envelope.items.len());
    let mut keep_options = Vec::new();
    for item in &envelope.items {
        let mut description = knowledge_item_body(item);
        if envelope.kind == "retention" {
            let target_page_id = compact_notion_page_id(&item.target_page_id)?;
            let queue_page_id = compact_notion_page_id(&item.queue_page_id)?;
            if !description.is_empty() {
                description.push_str("\n\n");
            }
            description.push_str(&format!(
                "預定清理：`{}`",
                truncate_chars(item.delete_after.trim(), 32)
            ));
            let keep_action = catalog.global_action("retention_keep")?;
            let option_prefix = keep_action.config_string("option_prefix")?;
            let option_description = keep_action.config_string("option_description")?;
            keep_options.push(
                CreateSelectMenuOption::new(
                    truncate_chars(&format!("{option_prefix}{}", item.title.trim()), 100),
                    format!("{}|{}|{}", item.source_id, target_page_id, queue_page_id),
                )
                .description(option_description),
            );
        }
        let colour = match envelope.kind.as_str() {
            "retention" => 0xE67E22,
            "project_note_preview" => 0x57F287,
            "capture_preview" => 0x5865F2,
            "capture_inbox_preview" => 0x3498DB,
            "epub_intake_preview" => 0x9B59B6,
            "reading_expect_review" => 0xF1C40F,
            "reading_epub_match_review" => 0x5865F2,
            _ => 0x2F80ED,
        };
        let mut embed = CreateEmbed::new()
            .title(truncate_chars(item.title.trim(), KNOWLEDGE_CARD_TITLE_MAX))
            .description(description)
            .colour(colour);
        if envelope.kind != "project_note_preview" {
            embed = embed.url(item.url.trim());
        }
        if envelope.kind == "capture_inbox_preview" {
            let processed = envelope.accepted + envelope.skipped + envelope.failed;
            embed = embed.footer(CreateEmbedFooter::new(format!(
                "Inbox {} · 已處理 {processed}/{} · 待確認 {} · 失敗 {}",
                envelope.inbox_id, envelope.total, envelope.ready, envelope.failed
            )));
        }
        embeds.push(embed);
    }

    message = message.embeds(embeds);
    if envelope.kind == "retention" {
        let keep_action = catalog.global_action("retention_keep")?;
        message = message.components(vec![CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                format!("oab_knowledge:{}", keep_action.action_id),
                CreateSelectMenuKind::String {
                    options: keep_options,
                },
            )
            .placeholder(keep_action.config_string("select_placeholder")?),
        )]);
    } else if envelope.kind == "project_note_preview" {
        let project = project.expect("project note kinds validate a project");
        let save_action = catalog.global_action("project_note_save")?;
        let cancel_action = catalog.global_action("project_note_cancel")?;
        message = message.components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(format!(
                "oab_knowledge:{}:{}",
                save_action.action_id, project.source_id
            ))
            .label(save_action.label.clone())
            .style(knowledge_button_style(&save_action.button_style)),
            CreateButton::new(format!(
                "oab_knowledge:{}:{}",
                cancel_action.action_id, project.source_id
            ))
            .label(cancel_action.label.clone())
            .style(knowledge_button_style(&cancel_action.button_style)),
        ])]);
    } else if envelope.kind == "capture_preview" {
        let confirm_action = catalog.global_action("capture_confirm")?;
        let cancel_action = catalog.global_action("capture_cancel")?;
        // Bind buttons to the Knowledge prompt initiator so only they can confirm.
        let Some(owner_id) = capture_owner else {
            warn!("capture_preview card missing owner; posting embeds without confirm buttons");
            return Some(message);
        };
        message = message.components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(format!(
                "oab_knowledge:{}:{}",
                confirm_action.action_id, owner_id
            ))
            .label(confirm_action.label.clone())
            .style(knowledge_button_style(&confirm_action.button_style)),
            CreateButton::new(format!(
                "oab_knowledge:{}:{}",
                cancel_action.action_id, owner_id
            ))
            .label(cancel_action.label.clone())
            .style(knowledge_button_style(&cancel_action.button_style)),
        ])]);
    } else if envelope.kind == "capture_inbox_preview" {
        let accept_action = catalog.global_action("capture_inbox_accept")?;
        let skip_action = catalog.global_action("capture_inbox_skip")?;
        let modify_action = catalog.global_action("capture_inbox_modify")?;
        let Some(owner_id) = capture_owner else {
            warn!("capture_inbox_preview card missing owner; posting embed without controls");
            return Some(message);
        };
        let inbox_id = uuid::Uuid::parse_str(envelope.inbox_id.trim()).ok()?;
        let item_index = envelope.item_index;
        let mut buttons = vec![
            CreateButton::new(format!(
                "oab_knowledge:ci_accept:{owner_id}:{inbox_id}:{item_index}"
            ))
            .label(accept_action.label.clone())
            .style(knowledge_button_style(&accept_action.button_style)),
            CreateButton::new(format!(
                "oab_knowledge:ci_skip:{owner_id}:{inbox_id}:{item_index}"
            ))
            .label(skip_action.label.clone())
            .style(knowledge_button_style(&skip_action.button_style)),
            CreateButton::new(format!(
                "oab_knowledge:ci_modify:{owner_id}:{inbox_id}:{item_index}"
            ))
            .label(modify_action.label.clone())
            .style(knowledge_button_style(&modify_action.button_style)),
        ];
        if envelope.failed > 0 {
            let retry_action = catalog.global_action("capture_inbox_retry")?;
            buttons.push(
                CreateButton::new(format!("oab_knowledge:ci_retry:{owner_id}:{inbox_id}"))
                    .label(retry_action.label.clone())
                    .style(knowledge_button_style(&retry_action.button_style)),
            );
        }
        message = message.components(vec![CreateActionRow::Buttons(buttons)]);
    } else if envelope.kind == "epub_intake_preview" {
        let confirm_action = catalog.global_action("epub_intake_confirm")?;
        let cancel_action = catalog.global_action("epub_intake_cancel")?;
        let Some(owner_id) = capture_owner else {
            warn!("epub_intake_preview card missing owner; posting embed without confirm buttons");
            return Some(message);
        };
        let intake_id = envelope.items.first()?.intake_id.trim();
        message = message.components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(format!(
                "oab_knowledge:{}:{}:{}",
                confirm_action.action_id, owner_id, intake_id
            ))
            .label(confirm_action.label.clone())
            .style(knowledge_button_style(&confirm_action.button_style)),
            CreateButton::new(format!(
                "oab_knowledge:{}:{}:{}",
                cancel_action.action_id, owner_id, intake_id
            ))
            .label(cancel_action.label.clone())
            .style(knowledge_button_style(&cancel_action.button_style)),
        ])]);
    } else if envelope.kind == "reading_expect_review" {
        let Some(owner_id) = capture_owner else {
            warn!("reading_expect_review card missing owner; posting embed without controls");
            return Some(message);
        };
        let batch_id = uuid::Uuid::parse_str(envelope.batch_id.trim()).ok()?;
        let item_index = envelope.item_index;
        let score_options = (0..=20)
            .map(|half| {
                let value = half as f32 / 2.0;
                let label = if half % 2 == 0 {
                    format!("{} 分", half / 2)
                } else {
                    format!("{value:.1} 分")
                };
                CreateSelectMenuOption::new(label, format!("{value:.1}"))
            })
            .collect();
        message = message.components(vec![
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new(
                    format!("oab_knowledge:rl_expect_score:{owner_id}:{batch_id}:{item_index}"),
                    CreateSelectMenuKind::String {
                        options: score_options,
                    },
                )
                .placeholder("選擇 Expect（0–10，每次 0.5）"),
            ),
            CreateActionRow::Buttons(vec![CreateButton::new(format!(
                "oab_knowledge:rl_expect_skip:{owner_id}:{batch_id}:{item_index}"
            ))
            .label("稍後再評")
            .style(ButtonStyle::Secondary)]),
        ]);
    } else if envelope.kind == "reading_epub_match_review" {
        let Some(owner_id) = capture_owner else {
            warn!("reading_epub_match_review card missing owner; posting embed without controls");
            return Some(message);
        };
        let plan_id = uuid::Uuid::parse_str(envelope.plan_id.trim()).ok()?;
        let item_index = envelope.item_index;
        let can_apply = matches!(
            envelope.items.first()?.match_state.as_str(),
            "high" | "medium"
        );
        message = message.components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(format!(
                "oab_knowledge:rl_match_apply:{owner_id}:{plan_id}:{item_index}"
            ))
            .label(if can_apply {
                "套用這筆配對"
            } else {
                "需人工確認"
            })
            .style(ButtonStyle::Success)
            .disabled(!can_apply),
            CreateButton::new(format!(
                "oab_knowledge:rl_match_skip:{owner_id}:{plan_id}:{item_index}"
            ))
            .label("略過")
            .style(ButtonStyle::Secondary),
        ])]);
    }
    Some(message)
}

fn knowledge_delivery_message(content: &str, channel_id: u64) -> CreateMessage {
    let owner = knowledge_capture_owner(channel_id);
    if let Some(builder) = knowledge_cards_message_for(content, owner) {
        return builder;
    }
    if knowledge_cards_marker_present(content) {
        let reason = parse_and_validate_knowledge_cards(content)
            .err()
            .unwrap_or("unknown");
        warn!(
            channel_id,
            reason, "knowledge cards marker present but validation failed; using fallback"
        );
        let mut message = CreateMessage::new().content(KNOWLEDGE_CARDS_INVALID_FALLBACK);
        if let Some(owner_id) = owner {
            message = message.components(vec![CreateActionRow::Buttons(vec![
                CreateButton::new(format!("oab_knowledge:card_retry:{owner_id}"))
                    .label("重試卡片")
                    .style(ButtonStyle::Primary),
                CreateButton::new(format!("oab_knowledge:card_plain:{owner_id}"))
                    .label("改用文字")
                    .style(ButtonStyle::Secondary),
            ])]);
        }
        return message;
    }
    CreateMessage::new().content(content)
}

fn knowledge_source(id: &str, kind: &str) -> Option<&'static KnowledgeSource> {
    knowledge_catalog()
        .source(id)
        .filter(|source| source.source_kind == kind)
}

fn knowledge_side_project(id: &str) -> Option<&'static KnowledgeSource> {
    knowledge_source(id, "side_project")
}

fn knowledge_scheduled_source(id: &str) -> Option<&'static KnowledgeSource> {
    knowledge_source(id, "scheduled")
}

fn knowledge_reading_list() -> Option<&'static KnowledgeSource> {
    knowledge_catalog()
        .sources_by_kind("reading_list")
        .into_iter()
        .next()
}

fn knowledge_button_style(style: &str) -> ButtonStyle {
    match style {
        "primary" => ButtonStyle::Primary,
        "success" => ButtonStyle::Success,
        "danger" => ButtonStyle::Danger,
        _ => ButtonStyle::Secondary,
    }
}

fn knowledge_action_button_rows(
    source: &KnowledgeSource,
    custom_id: impl Fn(&KnowledgeAction) -> String,
) -> Vec<CreateActionRow> {
    source
        .actions
        .chunks(5)
        .map(|actions| {
            CreateActionRow::Buttons(
                actions
                    .iter()
                    .map(|action| {
                        CreateButton::new(custom_id(action))
                            .label(action.label.clone())
                            .style(knowledge_button_style(&action.button_style))
                    })
                    .collect(),
            )
        })
        .collect()
}

fn knowledge_named_action_button_rows(
    source: &KnowledgeSource,
    action_ids: &[&str],
) -> Vec<CreateActionRow> {
    action_ids
        .chunks(5)
        .map(|ids| {
            CreateActionRow::Buttons(
                ids.iter()
                    .filter_map(|action_id| source.action(action_id))
                    .map(|action| {
                        CreateButton::new(format!(
                            "oab_knowledge:reading_list_{}",
                            action.action_id
                        ))
                        .label(action.label.clone())
                        .style(knowledge_button_style(&action.button_style))
                    })
                    .collect(),
            )
        })
        .collect()
}

fn knowledge_global_buttons(actions: &[&KnowledgeGlobalAction]) -> CreateActionRow {
    CreateActionRow::Buttons(
        actions
            .iter()
            .take(5)
            .map(|action| {
                CreateButton::new(format!("oab_knowledge:{}", action.action_id))
                    .label(action.label.clone())
                    .style(knowledge_button_style(&action.button_style))
            })
            .collect(),
    )
}

fn knowledge_hub_button(view: &crate::knowledge_catalog::KnowledgeView) -> Option<CreateButton> {
    let url = view.config_string("hub_url")?;
    if !url.starts_with("https://app.notion.com/") || url.len() > KNOWLEDGE_CARD_URL_MAX {
        warn!("ignoring invalid Knowledge Hub URL from catalog");
        return None;
    }
    let label = view
        .config_string("hub_label")
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| "🏠 開啟 Knowledge Hub".to_string());
    Some(CreateButton::new_link(url).label(truncate_for_discord(&label, 80)))
}

fn knowledge_action_modal(
    source: &KnowledgeSource,
    action_id: &str,
    custom_id: String,
) -> Option<CreateModal> {
    let action = source.action(action_id)?;
    Some(
        CreateModal::new(custom_id, action.title.clone())
            .components(knowledge_input_rows(&action.inputs)?),
    )
}

fn knowledge_input_rows(inputs: &[KnowledgeActionInput]) -> Option<Vec<CreateActionRow>> {
    if inputs.is_empty() || inputs.len() > 5 {
        return None;
    }
    Some(
        inputs
            .iter()
            .map(|input| {
                let style = if input.input_style == "paragraph" {
                    InputTextStyle::Paragraph
                } else {
                    InputTextStyle::Short
                };
                let mut field =
                    CreateInputText::new(style, input.label.clone(), input.input_id.clone())
                        .placeholder(input.placeholder.clone())
                        .max_length(input.max_length)
                        .required(input.required);
                if input.required {
                    field = field.min_length(1);
                }
                CreateActionRow::InputText(field)
            })
            .collect(),
    )
}

fn knowledge_global_modal(action_id: &str) -> Option<CreateModal> {
    let action = knowledge_catalog().global_action(action_id)?;
    Some(
        CreateModal::new(
            format!("oab_knowledge_modal:{action_id}"),
            action.title.clone(),
        )
        .components(knowledge_input_rows(&action.inputs)?),
    )
}

fn parse_capture_inbox_binding(value: &str) -> Option<(u64, uuid::Uuid, u8)> {
    let mut parts = value.split(':');
    let owner_id = parts.next()?.parse::<u64>().ok()?;
    let inbox_id = uuid::Uuid::parse_str(parts.next()?).ok()?;
    let item_index = parts.next()?.parse::<u8>().ok()?;
    (parts.next().is_none() && (1..=10).contains(&item_index))
        .then_some((owner_id, inbox_id, item_index))
}

fn parse_capture_inbox_retry_binding(value: &str) -> Option<(u64, uuid::Uuid)> {
    let mut parts = value.split(':');
    let owner_id = parts.next()?.parse::<u64>().ok()?;
    let inbox_id = uuid::Uuid::parse_str(parts.next()?).ok()?;
    parts.next().is_none().then_some((owner_id, inbox_id))
}

fn parse_reading_expect_binding(value: &str) -> Option<(u64, uuid::Uuid, u16)> {
    let mut parts = value.split(':');
    let owner_id = parts.next()?.parse::<u64>().ok()?;
    let batch_id = uuid::Uuid::parse_str(parts.next()?).ok()?;
    let item_index = parts.next()?.parse::<u16>().ok()?;
    (parts.next().is_none() && item_index > 0).then_some((owner_id, batch_id, item_index))
}

fn parse_reading_match_binding(value: &str) -> Option<(u64, uuid::Uuid, u16)> {
    parse_reading_expect_binding(value)
}

/// Validate a `reading_expect_score` select value: `0.0..=10.0` in 0.5 steps,
/// matching the options the select menu itself offers. Returns the original
/// string so callers forward exactly what was selected.
fn valid_expect_score(value: &str) -> Option<String> {
    let score: f32 = value.parse().ok()?;
    let in_range = (0.0..=10.0).contains(&score);
    let half_step = (score * 2.0).fract() == 0.0;
    (in_range && half_step).then(|| value.to_string())
}

fn knowledge_capture_inbox_modify_modal(
    owner_id: u64,
    inbox_id: uuid::Uuid,
    item_index: u8,
) -> Option<CreateModal> {
    let action = knowledge_catalog().global_action("capture_inbox_modify")?;
    Some(
        CreateModal::new(
            format!("oab_kim:{owner_id}:{inbox_id}:{item_index}"),
            action.title.clone(),
        )
        .components(knowledge_input_rows(&action.inputs)?),
    )
}

/// Short Discord-visible request body for Knowledge UI launches.
///
/// The full agent prompt (adapter context, skill instructions) stays internal;
/// Discord only shows the action title plus optional user-facing modal fields.
fn knowledge_request_preview(title: &str, user_facing: &[(&str, &str)]) -> String {
    if user_facing.is_empty() {
        return title.to_string();
    }
    let conditions = user_facing
        .iter()
        .map(|(name, value)| format!("- {name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{title}\n{conditions}")
}

fn knowledge_global_prompt(
    action_id: &str,
    submitted: &[(&str, &str)],
    source: Option<&KnowledgeSource>,
) -> Option<(String, String)> {
    let action = knowledge_catalog().global_action(action_id)?;
    let submitted = submitted
        .iter()
        .map(|(name, value)| format!("- {name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut prompt = knowledge_catalog().global_prompt(action_id)?;
    if let Some(source) = source {
        prompt.push_str("\n\n");
        prompt.push_str(&source.adapter_context());
    }
    if !submitted.is_empty() {
        prompt.push_str(&format!("\n\n執行上下文：\n{submitted}"));
    }
    Some((action.title.clone(), prompt))
}

fn knowledge_global_modal_prompt(
    action_id: &str,
    modal: &serenity::model::application::ModalInteraction,
) -> Option<(String, String, String)> {
    let action = knowledge_catalog().global_action(action_id)?;
    let submitted = action
        .inputs
        .iter()
        .map(|input| {
            let value = modal_input_value(modal, &input.input_id)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if input.required && value.is_none() {
                return None;
            }
            Some((input.label.clone(), value.unwrap_or("未提供").to_string()))
        })
        .collect::<Option<Vec<_>>>()?;
    let borrowed = submitted
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let (title, prompt) = knowledge_global_prompt(action_id, &borrowed, None)?;
    let user_facing: Vec<(&str, &str)> = borrowed
        .iter()
        .copied()
        .filter(|(_, value)| *value != "未提供")
        .collect();
    let preview = knowledge_request_preview(&title, &user_facing);
    Some((title, prompt, preview))
}

fn knowledge_action_prompt(
    source: &KnowledgeSource,
    action_id: &str,
    submitted: &[(&str, &str)],
) -> Option<(String, String)> {
    let action = source.action(action_id)?;
    let submitted = submitted
        .iter()
        .map(|(name, value)| format!("- {name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    Some((
        action.title.clone(),
        format!(
            "使用 notion-knowledge Skill 執行以下操作。SQLite catalog 注入的 Structured Knowledge Adapter 是本次來源、欄位映射與允許操作的權威設定；先 fetch Notion schema 驗證，若 schema 漂移則停止並回報，不要猜測欄位。\noperation_id: {action_id}\n\n{}\n\n{}{}",
            action.prompt_template,
            source.adapter_context(),
            if submitted.is_empty() {
                String::new()
            } else {
                format!("\n\n使用者條件：\n{submitted}")
            }
        ),
    ))
}

fn knowledge_modal_action_prompt(
    source: &KnowledgeSource,
    action_id: &str,
    modal: &serenity::model::application::ModalInteraction,
) -> Option<(String, String, String)> {
    let action = source.action(action_id)?;
    let submitted = action
        .inputs
        .iter()
        .map(|input| {
            let value = modal_input_value(modal, &input.input_id)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if input.required && value.is_none() {
                return None;
            }
            Some((input.label.clone(), value.unwrap_or("未提供").to_string()))
        })
        .collect::<Option<Vec<_>>>()?;
    let borrowed = submitted
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    let (title, prompt) = knowledge_action_prompt(source, action_id, &borrowed)?;
    let user_facing: Vec<(&str, &str)> = borrowed
        .iter()
        .copied()
        .filter(|(_, value)| *value != "未提供")
        .collect();
    let preview = knowledge_request_preview(&title, &user_facing);
    Some((title, prompt, preview))
}

fn knowledge_scheduled_source_select() -> CreateActionRow {
    let view = knowledge_catalog()
        .view("scheduled_source")
        .expect("seeded scheduled source view");
    let options = knowledge_catalog()
        .sources_by_kind("scheduled")
        .iter()
        .map(|source| {
            CreateSelectMenuOption::new(source.title.clone(), source.source_id.clone())
                .description(source.description.clone())
        })
        .collect();
    CreateActionRow::SelectMenu(
        CreateSelectMenu::new(
            "oab_knowledge:scheduled_source",
            CreateSelectMenuKind::String { options },
        )
        .placeholder(view.select_placeholder.clone()),
    )
}

fn knowledge_scheduled_source_message(
    source: &KnowledgeSource,
) -> CreateInteractionResponseMessage {
    let view = knowledge_catalog()
        .view("scheduled_source")
        .expect("seeded scheduled source view");
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(source.title.clone())
                .description(view.description.clone())
                .colour(view.colour),
        )
        .components({
            let mut rows = knowledge_action_button_rows(source, |action| {
                format!(
                    "oab_knowledge:source_{}:{}",
                    action.action_id, source.source_id
                )
            });
            rows.push(CreateActionRow::Buttons(vec![CreateButton::new(
                "oab_knowledge:home",
            )
            .label("↩ Knowledge Home")
            .style(ButtonStyle::Secondary)]));
            rows
        })
        .ephemeral(true)
}

fn knowledge_scheduled_source_search_modal(source: &KnowledgeSource) -> CreateModal {
    knowledge_action_modal(
        source,
        "search",
        format!("oab_knowledge_modal:source_search:{}", source.source_id),
    )
    .expect("scheduled search action has inputs")
}

fn knowledge_scheduled_source_prompt(
    source: &KnowledgeSource,
    operation: &str,
) -> Option<(String, String)> {
    knowledge_action_prompt(source, operation, &[])
}

/// `personal_reading_list` actions shown on the main Reading List card.
///
/// Kept as a named constant, together with [`READING_LIST_OPERATIONS_ACTIONS`],
/// so `knowledge_reading_list_source_actions_are_fully_covered` below can
/// assert every catalog action enabled for this source lands on one of the
/// two cards it is split across — a migration that enables a new action here
/// without adding it to either list renders nowhere, silently.
const READING_LIST_CARD_ACTIONS: &[&str] = &[
    "recommend",
    "recent_finance",
    "current",
    "search",
    "overview",
    "audit",
    "operations",
];

/// `personal_reading_list` actions shown on the Reading List Operations card.
/// See [`READING_LIST_CARD_ACTIONS`].
const READING_LIST_OPERATIONS_ACTIONS: &[&str] =
    &["expect_review", "taxonomy", "epub_match", "ops_status", "intake"];

fn knowledge_reading_list_message() -> CreateInteractionResponseMessage {
    let source = knowledge_reading_list().expect("seeded Reading List source");
    let view = knowledge_catalog()
        .view("reading_list")
        .expect("seeded Reading List view");
    let mut components =
        knowledge_named_action_button_rows(source, READING_LIST_CARD_ACTIONS);
    components.push(CreateActionRow::Buttons(vec![CreateButton::new(
        "oab_knowledge:home",
    )
    .label("↩ Knowledge Home")
    .style(ButtonStyle::Secondary)]));
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(source.title.clone())
                .description(view.description.clone())
                .colour(view.colour),
        )
        .components(components)
        .ephemeral(true)
}

fn knowledge_reading_list_operations_message() -> CreateInteractionResponseMessage {
    let source = knowledge_reading_list().expect("seeded Reading List source");
    let view = knowledge_catalog()
        .view("reading_list_operations")
        .expect("seeded Reading List operations view");
    let mut components =
        knowledge_named_action_button_rows(source, READING_LIST_OPERATIONS_ACTIONS);
    components.push(CreateActionRow::Buttons(vec![
        CreateButton::new("oab_knowledge:reading_list_home")
            .label("↩ Reading List")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_knowledge:home")
            .label("🏠 Knowledge Home")
            .style(ButtonStyle::Secondary),
    ]));
    let mut embed = CreateEmbed::new()
        .title(view.title.clone())
        .description(view.description.clone())
        .colour(view.colour);
    if !view.footer.is_empty() {
        embed = embed.footer(CreateEmbedFooter::new(view.footer.clone()));
    }
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(components)
        .ephemeral(true)
}

fn knowledge_reading_list_search_modal() -> CreateModal {
    knowledge_action_modal(
        knowledge_reading_list().expect("seeded Reading List source"),
        "search",
        "oab_knowledge_modal:reading_list_search".to_string(),
    )
    .expect("Reading List search action has inputs")
}

fn knowledge_reading_list_epub_match_modal() -> CreateModal {
    knowledge_action_modal(
        knowledge_reading_list().expect("seeded Reading List source"),
        "epub_match",
        "oab_knowledge_modal:reading_list_epub_match".to_string(),
    )
    .expect("Reading List EPUB matcher has a folder input")
}

fn knowledge_reading_list_prompt(operation: &str) -> Option<(String, String)> {
    knowledge_action_prompt(knowledge_reading_list()?, operation, &[])
}

fn knowledge_side_project_select() -> CreateActionRow {
    let view = knowledge_catalog()
        .view("side_projects")
        .expect("seeded Side Projects view");
    let options = knowledge_catalog()
        .sources_by_kind("side_project")
        .iter()
        .map(|project| {
            CreateSelectMenuOption::new(project.title.clone(), project.source_id.clone())
                .description(project.description.clone())
        })
        .collect();
    CreateActionRow::SelectMenu(
        CreateSelectMenu::new(
            "oab_knowledge:side_project",
            CreateSelectMenuKind::String { options },
        )
        .placeholder(view.select_placeholder.clone()),
    )
}

fn knowledge_side_projects_message() -> CreateInteractionResponseMessage {
    let view = knowledge_catalog()
        .view("side_projects")
        .expect("seeded Side Projects view");
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(view.title.clone())
                .description(view.description.clone())
                .colour(view.colour),
        )
        .components(vec![
            knowledge_side_project_select(),
            CreateActionRow::Buttons(vec![CreateButton::new("oab_knowledge:home")
                .label("↩ Knowledge Home")
                .style(ButtonStyle::Secondary)]),
        ])
        .ephemeral(true)
}

fn knowledge_side_project_message(project: &KnowledgeSource) -> CreateInteractionResponseMessage {
    let notion_project = project.config_string("notion_project").unwrap_or_default();
    let view = knowledge_catalog()
        .view("side_project")
        .expect("seeded Side Project view");
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(project.title.clone())
                .description(view.description.clone())
                .field(
                    view.field_label.clone(),
                    inline_code(&notion_project),
                    false,
                )
                .colour(view.colour),
        )
        .components({
            let mut rows = knowledge_action_button_rows(project, |action| {
                format!(
                    "oab_knowledge:project_note_{}:{}",
                    action.action_id, project.source_id
                )
            });
            rows.push(CreateActionRow::Buttons(vec![
                CreateButton::new("oab_knowledge:side_projects_home")
                    .label("↩ Side Projects")
                    .style(ButtonStyle::Secondary),
                CreateButton::new("oab_knowledge:home")
                    .label("🏠 Knowledge Home")
                    .style(ButtonStyle::Secondary),
            ]));
            rows
        })
        .ephemeral(true)
}

fn knowledge_project_note_new_modal(project: &KnowledgeSource) -> CreateModal {
    knowledge_action_modal(
        project,
        "new",
        format!("oab_knowledge_modal:project_note_new:{}", project.source_id),
    )
    .expect("Side Project new action has inputs")
}

fn knowledge_project_note_search_modal(project: &KnowledgeSource) -> CreateModal {
    knowledge_action_modal(
        project,
        "search",
        format!(
            "oab_knowledge_modal:project_note_search:{}",
            project.source_id
        ),
    )
    .expect("Side Project search action has inputs")
}

fn knowledge_side_project_prompt(
    project: &KnowledgeSource,
    operation: &str,
) -> Option<(String, String)> {
    knowledge_action_prompt(project, operation, &[])
}

fn knowledge_slash_command() -> CreateCommand {
    let description = knowledge_catalog()
        .view("home")
        .and_then(|view| view.config_string("command_description"))
        .expect("seeded Knowledge command description");
    CreateCommand::new("knowledge").description(description)
}

fn knowledge_session_slash_command() -> CreateCommand {
    CreateCommand::new("session")
        .description("查看、停止或關閉 OpenCode sessions")
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "manage",
            "管理知識小幫手目前保留的所有 sessions",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "status",
            "查看目前 channel 或 thread 的 session",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "stop",
            "停止目前執行，但保留 session context",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "close",
            "關閉目前 session 並清除排隊訊息",
        ))
}

/// Rebuild the app's existing Primary Entry Point command(s) so a bulk overwrite
/// keeps them. Discord creates one when Activities are enabled on the app and
/// rejects any bulk update that omits it ("You cannot remove this app's Entry
/// Point command"), which would leave every other global command stale.
fn preserved_entry_point_commands(existing: &[Command]) -> Vec<CreateCommand> {
    existing
        .iter()
        .filter(|command| command.kind == CommandType::PrimaryEntryPoint)
        .map(|command| {
            let mut builder = CreateCommand::new(command.name.clone())
                .kind(CommandType::PrimaryEntryPoint)
                .description(command.description.clone())
                .integration_types(command.integration_types.clone());
            if let Some(contexts) = &command.contexts {
                builder = builder.contexts(contexts.clone());
            }
            if let Some(handler) = command.handler {
                builder = builder.handler(handler);
            }
            builder
        })
        .collect()
}

fn development_slash_commands() -> Vec<CreateCommand> {
    let mut session = CreateCommand::new("session")
        .description("管理目前工作階段、模型與執行狀態")
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "status",
            "開啟工作階段狀態與控制卡片",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "model",
            "查看或選擇這個 thread 使用的 AI model",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "model-default",
            "查看或選擇新 session 的預設 AI model",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "agent",
            "選擇目前工作階段使用的 agent mode",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "stop",
            "停止目前執行，保留排隊訊息與 session context",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "stop-all",
            "停止目前執行並清空所有排隊訊息",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "reset",
            "清空排隊訊息並重設目前 session",
        ));
    if agent_presentation().local_publish_enabled {
        session = session.add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "attach",
                "將已退出的本機 chat 接到這個 project 或 thread",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "chat_id",
                    "從這個 project 最近退出的 chats 選擇",
                )
                .required(true)
                .set_autocomplete(true),
            )
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::String,
                "title",
                "在 project channel 執行時使用的新 thread 標題",
            )),
        );
    }
    if agent_presentation().local_handoff_enabled {
        session = session.add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "detach",
            "暫停 Discord 操作，將 session 交給本機 ACP client",
        ));
    }
    session = session.add_option(CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "close",
        "關閉 session 並清除排隊訊息",
    ));

    let workspace = CreateCommand::new("workspace")
        .description("查看目前 channel 的 repository routing")
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "status",
            "查看目前 session workspace 與 channel 預設值",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "list",
            "列出可用的 workspace aliases",
        ));

    let project = CreateCommand::new("project")
        .description("建立與管理 private repository channels")
        .default_member_permissions(Permissions::MANAGE_CHANNELS)
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "create",
                "為 workspace 建立 private project channel",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "workspace",
                    "從 /workspace list 選擇 workspace alias",
                )
                .required(true)
                .set_autocomplete(true),
            )
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::String,
                "name",
                "選填的 Discord channel 名稱",
            ))
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::Role,
                "role",
                "可存取 private channel 的選填 role",
            )),
        )
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "list",
            "列出這個 server 的 project channels",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "status",
            "查看目前 channel 綁定的 project",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "home",
            "建立或更新 Project Home 卡片",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "remove",
            "解除 channel mapping，不刪除 channel 或 repository",
        ))
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommandGroup,
                "access",
                "管理 project channel 的 users 與 roles",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "add",
                    "授予 user 或 role 存取權",
                )
                .add_sub_option(CreateCommandOption::new(
                    CommandOptionType::User,
                    "user",
                    "要授權的 user",
                ))
                .add_sub_option(CreateCommandOption::new(
                    CommandOptionType::Role,
                    "role",
                    "要授權的 role",
                )),
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "remove",
                    "移除 user 或 role 存取權",
                )
                .add_sub_option(CreateCommandOption::new(
                    CommandOptionType::User,
                    "user",
                    "要移除的 user",
                ))
                .add_sub_option(CreateCommandOption::new(
                    CommandOptionType::Role,
                    "role",
                    "要移除的 role",
                )),
            ),
        );

    let account = CreateCommand::new("account")
        .description("查看 backend 帳號用量或進行登入")
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "usage",
            "查看 backend 帳號用量與計費資訊",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "auth",
            "在 Bot DM 啟動 backend device login",
        ));

    let thread = CreateCommand::new("thread")
        .description("匯出目前討論串或設定 channel reminder")
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "export",
                "將目前 thread 下載為文字檔",
            )
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::Integer,
                "limit",
                "只匯出最近 N 則訊息（1–5000）",
            ))
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::String,
                "since",
                "只匯出指定 message ID 之後的訊息",
            ))
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::Integer,
                "days",
                "只匯出最近 N 天訊息（1–365）",
            ))
            .add_sub_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "all",
                "匯出全部訊息（最多 5000；預設最近 100）",
            )),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "remind",
                "延遲後在目前 channel 提醒 users 或 roles",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "targets",
                    "要提醒的 users/roles（例如 @user @role）",
                )
                .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "message", "提醒內容")
                    .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "delay",
                    "多久後提醒（例如 30m、2h、1d）",
                )
                .required(true),
            ),
        );

    vec![
        CreateCommand::new("help").description("開啟 OpenAB 工作中心與操作說明"),
        session,
        workspace,
        project,
        account,
        thread,
    ]
}

fn apply_knowledge_command_profile(
    default_commands: Vec<CreateCommand>,
    knowledge_ui_enabled: bool,
) -> Vec<CreateCommand> {
    if knowledge_ui_enabled {
        vec![knowledge_slash_command(), knowledge_session_slash_command()]
    } else {
        default_commands
    }
}

/// Which choice a config picker edits: this thread's, or the bot-wide default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigScope {
    Thread,
    Default,
}

impl ConfigScope {
    fn select_prefix(self) -> &'static str {
        match self {
            Self::Thread => "acp_config_",
            Self::Default => "acp_cfgdef_",
        }
    }

    fn page_prefix(self) -> &'static str {
        match self {
            Self::Thread => "acp_pg",
            Self::Default => "acp_pgdef",
        }
    }

    fn from_page_prefix(prefix: &str) -> Option<Self> {
        match prefix {
            "acp_pg" => Some(Self::Thread),
            "acp_pgdef" => Some(Self::Default),
            _ => None,
        }
    }
}

fn config_refresh_row(scope: ConfigScope, category: &str) -> CreateActionRow {
    let scope = match scope {
        ConfigScope::Thread => "thread",
        ConfigScope::Default => "default",
    };
    CreateActionRow::Buttons(vec![CreateButton::new(format!(
        "acp_cfgrefresh:{scope}:{category}"
    ))
    .label("🔄 重新整理清單")
    .style(ButtonStyle::Secondary)])
}

fn config_category_label(category: &str) -> &'static str {
    match category {
        "agent" => "模式",
        _ => "model",
    }
}

fn command_feedback_card(
    title: impl Into<String>,
    description: impl Into<String>,
    colour: u32,
) -> CreateInteractionResponseMessage {
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(title)
                .description(description)
                .colour(colour),
        )
        .ephemeral(true)
}

fn knowledge_home_message() -> CreateInteractionResponseMessage {
    let catalog = knowledge_catalog();
    let view = catalog.view("home").expect("seeded Knowledge Home view");
    let actions = catalog.global_actions_for("home");
    let mut rows = actions
        .iter()
        .map(|action| action.row_number)
        .collect::<Vec<_>>();
    rows.sort_unstable();
    rows.dedup();
    let mut components = rows
        .into_iter()
        .map(|row| {
            knowledge_global_buttons(
                &actions
                    .iter()
                    .copied()
                    .filter(|action| action.row_number == row)
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    if let Some(button) = knowledge_hub_button(view) {
        components.push(CreateActionRow::Buttons(vec![button]));
    }
    components.push(knowledge_scheduled_source_select());
    let mut embed = CreateEmbed::new()
        .title(view.title.clone())
        .description(view.description.clone())
        .colour(view.colour);
    if !view.field_label.is_empty() {
        embed = embed.field(view.field_label.clone(), view.field_value.clone(), false);
    }
    if !view.footer.is_empty() {
        embed = embed.footer(CreateEmbedFooter::new(view.footer.clone()));
    }
    // Ephemeral like every drill-down view, so repeated `/knowledge` calls do
    // not leave a trail of public cards with still-live buttons in the channel.
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(components)
        .ephemeral(true)
}

fn discord_thread_id_from_session_key(key: &str) -> Option<u64> {
    key.strip_prefix("discord:")?.parse().ok()
}

fn knowledge_session_presentation(entry: &SessionPoolEntry) -> (&'static str, &'static str, u32) {
    if entry.snapshot.externally_detached {
        return ("🟣", "外部使用中", 0x9B59B6);
    }
    match (entry.snapshot.state, entry.prompt_in_flight) {
        (SessionState::Active, true) => ("🟢", "執行中", 0x2ECC71),
        (SessionState::Active, false) => ("🟢", "已連線", 0x2ECC71),
        (SessionState::Suspended | SessionState::Persisted, _) => ("🟦", "可接續", 0x3498DB),
        (SessionState::None, _) => ("⚪", "已關閉", 0x95A5A6),
    }
}

fn knowledge_sessions_card(
    entries: &[SessionPoolEntry],
    guild_id: Option<u64>,
    selected_thread_id: Option<u64>,
    note: Option<String>,
) -> InteractionCard {
    let selected = selected_thread_id.and_then(|thread_id| {
        entries
            .iter()
            .find(|entry| discord_thread_id_from_session_key(&entry.key) == Some(thread_id))
    });
    let active = entries
        .iter()
        .filter(|entry| entry.prompt_in_flight)
        .count();
    let resumable = entries
        .iter()
        .filter(|entry| entry.snapshot.state != SessionState::None)
        .count();
    let mut embed = CreateEmbed::new()
        .title("🧠 OpenCode Sessions")
        .description(
            "管理知識小幫手保留的 session context。Close 會停止執行、清除該 thread 的排隊訊息並移除 OpenCode session mapping；不會修改 Notion 內容，也不會封存 Discord thread。",
        )
        .colour(0x5865F2)
        .field(
            "總覽",
            format!(
                "**{}** sessions · **{active}** processing · **{resumable}** resumable",
                entries.len()
            ),
            false,
        );

    if let Some(entry) = selected {
        let thread_id = discord_thread_id_from_session_key(&entry.key)
            .expect("knowledge session entries have Discord keys");
        let (icon, state, colour) = knowledge_session_presentation(entry);
        embed = embed
            .title(format!("{icon} OpenCode Session"))
            .colour(colour)
            .field("狀態", format!("**{state}**"), true)
            .field("Discord thread", format!("<#{thread_id}>"), true);
        if let Some(working_dir) = entry.snapshot.working_dir.as_deref() {
            embed = embed.field(
                "Workspace",
                inline_code(&truncate_for_discord(working_dir, 500)),
                false,
            );
        }
    } else if entries.is_empty() {
        embed = embed.field(
            "Sessions",
            "_目前沒有保留中的 OpenCode session。從 `/knowledge` 開始查詢後，對應 thread 會出現在這裡。_",
            false,
        );
    } else {
        let list = entries
            .iter()
            .filter_map(|entry| {
                let thread_id = discord_thread_id_from_session_key(&entry.key)?;
                let (icon, state, _) = knowledge_session_presentation(entry);
                Some(format!("{icon} <#{thread_id}> · {state}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        embed = embed.field("目前 sessions", list, false);
    }
    embed = embed.footer(CreateEmbedFooter::new(
        "一個 Discord thread 對應一個 OpenCode session · 不使用 Cursor checkpoint",
    ));

    let mut rows = Vec::new();
    if !entries.is_empty() {
        let options = entries
            .iter()
            .filter_map(|entry| {
                let thread_id = discord_thread_id_from_session_key(&entry.key)?;
                let (icon, state, _) = knowledge_session_presentation(entry);
                let mut option = CreateSelectMenuOption::new(
                    format!("OpenCode · {thread_id}"),
                    thread_id.to_string(),
                )
                .description(format!("{icon} {state}"));
                if selected_thread_id == Some(thread_id) {
                    option = option.default_selection(true);
                }
                Some(option)
            })
            .take(SELECT_MENU_PAGE_SIZE)
            .collect();
        rows.push(CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                "oab_knowledge_sessions:select",
                CreateSelectMenuKind::String { options },
            )
            .placeholder("選擇 OpenCode session"),
        ));
    }

    let mut buttons = Vec::new();
    if let Some(entry) = selected {
        let thread_id = discord_thread_id_from_session_key(&entry.key)
            .expect("knowledge session entries have Discord keys");
        if let Some(guild_id) = guild_id {
            buttons.push(
                CreateButton::new_link(format!(
                    "https://discord.com/channels/{guild_id}/{thread_id}"
                ))
                .label("Open thread"),
            );
        }
        buttons.push(
            CreateButton::new(format!("oab_knowledge_sessions:refresh:{thread_id}"))
                .label("↻ Refresh")
                .style(ButtonStyle::Secondary),
        );
        buttons.push(
            CreateButton::new(format!("oab_knowledge_sessions:stop:{thread_id}"))
                .label("■ Stop")
                .style(ButtonStyle::Secondary)
                .disabled(!entry.prompt_in_flight),
        );
        buttons.push(
            CreateButton::new(format!("oab_knowledge_sessions:close:{thread_id}"))
                .label("✕ Close…")
                .style(ButtonStyle::Danger),
        );
    } else {
        buttons.push(
            CreateButton::new("oab_knowledge_sessions:refresh")
                .label("↻ Refresh")
                .style(ButtonStyle::Secondary),
        );
    }
    rows.push(CreateActionRow::Buttons(buttons));

    InteractionCard {
        content: note
            .map(|value| truncate_for_discord(&value, 1900))
            .unwrap_or_default(),
        embed,
        components: rows,
    }
}

#[cfg(test)]
fn knowledge_sessions_message(
    entries: &[SessionPoolEntry],
    guild_id: Option<u64>,
    selected_thread_id: Option<u64>,
    note: Option<String>,
) -> CreateInteractionResponseMessage {
    knowledge_sessions_card(entries, guild_id, selected_thread_id, note).into_message()
}

fn knowledge_sessions_edit(
    entries: &[SessionPoolEntry],
    guild_id: Option<u64>,
    selected_thread_id: Option<u64>,
    note: Option<String>,
) -> EditInteractionResponse {
    knowledge_sessions_card(entries, guild_id, selected_thread_id, note).into_edit()
}

fn knowledge_capture_modal() -> CreateModal {
    knowledge_global_modal("capture").expect("seeded capture workflow")
}

fn knowledge_capture_inbox_modal() -> CreateModal {
    knowledge_global_modal("capture_inbox").expect("seeded capture inbox workflow")
}

fn knowledge_capture_inbox_resume_modal() -> CreateModal {
    knowledge_global_modal("capture_inbox_resume").expect("seeded capture inbox resume workflow")
}

fn knowledge_search_modal() -> CreateModal {
    knowledge_global_modal("search").expect("seeded search workflow")
}

/// Maps a Knowledge Home button to the modal it opens. Every visible home
/// action whose behavior is `modal` must resolve here, or pressing its button
/// falls through to the "operation expired" reply.
fn knowledge_home_modal(action: &str) -> Option<CreateModal> {
    match action {
        "capture" => Some(knowledge_capture_modal()),
        "capture_inbox" => Some(knowledge_capture_inbox_modal()),
        "capture_inbox_resume" => Some(knowledge_capture_inbox_resume_modal()),
        "search" => Some(knowledge_search_modal()),
        _ => None,
    }
}

fn project_welcome_components(tasks: &[TaskRecord]) -> Vec<CreateActionRow> {
    let mut primary = vec![CreateButton::new("oab_project:new")
        .label("▶ New task")
        .style(ButtonStyle::Primary)];
    if agent_presentation().local_publish_enabled {
        // Secondary, not Success: this opens a picker, it does not confirm
        // anything. Success/green stays reserved for a real confirm action
        // (e.g. the EPUB and capture-inbox accept buttons elsewhere), so
        // "New task" is the one highlighted choice on this card.
        primary.push(
            CreateButton::new("oab_project:attach")
                .label("📤 Attach local chat")
                .style(ButtonStyle::Secondary),
        );
    }
    primary.extend([
        CreateButton::new("oab_project:actions")
            .label("⚡ Quick actions")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_project:sessions")
            .label("🧠 Sessions")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_help:open")
            .label("❓ Help")
            .style(ButtonStyle::Secondary),
    ]);
    let mut rows = vec![CreateActionRow::Buttons(primary)];
    rows.push(CreateActionRow::Buttons(vec![
        CreateButton::new("oab_project:commands")
            .label("⌨ Repository commands")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_project:schedules")
            .label("📅 Schedules")
            .style(ButtonStyle::Secondary),
    ]));
    if !tasks.is_empty() {
        let options = tasks
            .iter()
            .take(10)
            .map(|task| {
                let (_, state, _) = task_state_presentation(task.state);
                CreateSelectMenuOption::new(
                    truncate_for_discord(&task.title, SELECT_OPTION_TEXT_MAX),
                    task.thread_id.to_string(),
                )
                .description(truncate_for_discord(
                    &format!("{state} · {} UTC", task.updated_at.format("%m-%d %H:%M")),
                    SELECT_OPTION_TEXT_MAX,
                ))
            })
            .collect();
        rows.push(CreateActionRow::SelectMenu(
            CreateSelectMenu::new("oab_recent_task", CreateSelectMenuKind::String { options })
                .placeholder("Recent tasks"),
        ));
    }
    rows
}

#[derive(Debug, Clone)]
struct CronScheduleView {
    id: String,
    label: String,
    enabled: bool,
    summary: String,
    next_unix: Option<i64>,
    thread_id: Option<String>,
}

fn describe_cron_schedule(schedule: &str, timezone: &str) -> String {
    let parts: Vec<_> = schedule.split_whitespace().collect();
    if parts.len() == 5 && parts[2] == "*" && parts[3] == "*" {
        let minute = parts[0];
        let hour = parts[1];
        if minute.chars().all(|c| c.is_ascii_digit()) && hour.chars().all(|c| c.is_ascii_digit()) {
            let when = match parts[4] {
                "*" => "每天",
                "1-5" => "週一至週五",
                "0" | "7" => "每週日",
                _ => {
                    return format!("{schedule} · {timezone}");
                }
            };
            return format!("{when} {hour:0>2}:{minute:0>2}（{timezone}）");
        }
    }
    format!("{schedule} · {timezone}")
}

fn cron_job_label(job: &CronJobConfig, actions: &[DiscordProjectActionConfig]) -> String {
    if let Some(action_id) = job.normalized_action_id() {
        let alias = job.normalized_workspace_alias().unwrap_or("*");
        if let Some(action) = resolve_project_action(actions, alias, action_id) {
            let label = action.label.trim();
            if !label.is_empty() {
                return label.to_string();
            }
        }
    }
    if !job.sender_name.trim().is_empty() {
        return job.sender_name.trim().to_string();
    }
    job.sticky_key().unwrap_or("schedule").to_string()
}

fn cron_schedule_views(
    jobs: &[CronJobConfig],
    toggles: &CronToggleStore,
    actions: &[DiscordProjectActionConfig],
    sticky_path: Option<&std::path::Path>,
    workspace_alias: &str,
    channel_id: &str,
) -> Vec<CronScheduleView> {
    let channel = channel_id.to_string();
    jobs.iter()
        .filter(|job| job_applies_to_project(job, workspace_alias, &channel))
        .filter_map(|job| {
            let id = job.sticky_key()?.to_string();
            Some(CronScheduleView {
                id: id.clone(),
                label: cron_job_label(job, actions),
                enabled: toggles.effective_enabled(job),
                summary: describe_cron_schedule(&job.schedule, &job.timezone),
                next_unix: next_run_unix(&job.schedule, &job.timezone),
                thread_id: sticky_path.and_then(|path| sticky_thread_id_for(path, &id)),
            })
        })
        .collect()
}

fn schedules_message(
    binding: &ProjectBinding,
    views: &[CronScheduleView],
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title(format!("📅 @{} · Schedules", binding.workspace_alias))
        .description(
            "打開後會在排程時間寫入同一個 sticky thread。關掉只跳過之後的執行，不會刪除舊摘要。Run now 可立刻跑一輪，不必先打開排程。",
        )
        .colour(0x1ABC9C)
        .field(
            "Repository",
            inline_code(&format!("@{}", binding.workspace_alias)),
            true,
        );
    if views.is_empty() {
        return CreateInteractionResponseMessage::new()
            .embed(embed.field(
                "尚未設定",
                "這個 repository 沒有可管理的 `[[cron.jobs]]`。請由管理者在設定檔加入帶 `id` 的 job。",
                false,
            ))
            .ephemeral(true);
    }

    let mut rows = Vec::new();
    for view in views.iter().take(5) {
        let status = if view.enabled { "On" } else { "Off" };
        let next = view
            .next_unix
            .map(|ts| format!("<t:{ts}:t> · <t:{ts}:R>"))
            .unwrap_or_else(|| "—".into());
        let thread = view
            .thread_id
            .as_deref()
            .map(|id| format!("<#{}>", id))
            .unwrap_or_else(|| "_尚未建立_".into());
        embed = embed.field(
            format!("{} · {status}", view.label),
            format!("{}\n下次：{next}\nThread：{thread}", view.summary),
            false,
        );
        if format!("oab_cron:toggle:{}", view.id).len() > 100
            || format!("oab_cron:run:{}", view.id).len() > 100
        {
            continue;
        }
        rows.push(CreateActionRow::Buttons(vec![
            CreateButton::new(format!("oab_cron:toggle:{}", view.id))
                .label(truncate_for_discord(
                    &format!(
                        "{} · {}",
                        view.label,
                        if view.enabled { "On" } else { "Off" }
                    ),
                    80,
                ))
                .style(if view.enabled {
                    ButtonStyle::Success
                } else {
                    ButtonStyle::Secondary
                }),
            CreateButton::new(format!("oab_cron:run:{}", view.id))
                .label("Run now")
                .style(ButtonStyle::Primary),
        ]));
    }
    if views.len() > 5 {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "顯示前 5 個，共 {} 個 schedules",
            views.len()
        )));
    }
    let mut message = CreateInteractionResponseMessage::new()
        .embed(embed)
        .ephemeral(true);
    if !rows.is_empty() {
        message = message.components(rows);
    }
    message
}

fn project_action_rows(
    actions: &[&DiscordProjectActionConfig],
    menu_placeholder: &str,
) -> Vec<CreateActionRow> {
    let mut button_actions = Vec::new();
    let mut menu_actions = Vec::new();
    for action in actions.iter().take(SELECT_MENU_PAGE_SIZE) {
        if action.button && button_actions.len() < PROJECT_ACTION_BUTTON_LIMIT {
            button_actions.push(*action);
        } else {
            menu_actions.push(*action);
        }
    }

    let mut rows = button_actions
        .chunks(5)
        .enumerate()
        .map(|(row_index, chunk)| {
            CreateActionRow::Buttons(
                chunk
                    .iter()
                    .enumerate()
                    .map(|(button_index, action)| {
                        CreateButton::new(format!("oab_project_action:{}", action.id))
                            .label(action.label.trim())
                            .style(if row_index == 0 && button_index == 0 {
                                ButtonStyle::Primary
                            } else {
                                ButtonStyle::Secondary
                            })
                    })
                    .collect(),
            )
        })
        .collect::<Vec<_>>();

    if !menu_actions.is_empty() {
        let options = menu_actions
            .iter()
            .map(|action| {
                let mut option = CreateSelectMenuOption::new(action.label.trim(), &action.id);
                if !action.description.trim().is_empty() {
                    option = option.description(action.description.trim());
                }
                option
            })
            .collect();
        rows.push(CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                "oab_project_actions",
                CreateSelectMenuKind::String { options },
            )
            .placeholder(menu_placeholder),
        ));
    }
    rows
}

fn project_action_button_summary(actions: &[&DiscordProjectActionConfig]) -> Option<String> {
    let lines = actions
        .iter()
        .filter(|action| action.button)
        .take(PROJECT_ACTION_BUTTON_LIMIT)
        .map(|action| {
            if action.description.trim().is_empty() {
                format!("**{}**", action.label.trim())
            } else {
                format!(
                    "**{}** — {}",
                    action.label.trim(),
                    action.description.trim()
                )
            }
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| truncate_for_discord(&lines.join("\n"), 1000))
}

fn project_actions_message(
    binding: &ProjectBinding,
    actions: &[&DiscordProjectActionConfig],
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title(format!("⚡ @{} · Quick actions", binding.workspace_alias))
        .description(
            "這裡是 Project Home：選擇範本並確認後會建立新的 task thread/session。若要沿用既有 session，請進入該 task thread，從狀態卡點 Quick actions。",
        )
        .colour(0xF1C40F)
        .field(
            "Repository",
            inline_code(&format!("@{}", binding.workspace_alias)),
            true,
        )
        .field(
            "只是想查狀態？",
            "git status、diff、make help 這類確定性輸出，用 ⌨ Repository commands 更快 —— 直接執行、不經過模型、不佔用對話輪次。",
            false,
        );
    if actions.is_empty() {
        return CreateInteractionResponseMessage::new()
            .embed(embed.field(
                "尚未設定",
                "請由管理者在 `[[discord.project_actions]]` 加入這個 workspace 的常用工作。",
                false,
            ))
            .ephemeral(true);
    }

    if let Some(summary) = project_action_button_summary(actions) {
        embed = embed.field("常用流程", summary, false);
    }
    let placeholder = if actions.len() > SELECT_MENU_PAGE_SIZE {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "顯示前 {SELECT_MENU_PAGE_SIZE} 個，共 {} 個 actions",
            actions.len()
        )));
        format!("選擇常用工作（前 {SELECT_MENU_PAGE_SIZE} 個）")
    } else {
        "選擇常用工作".to_string()
    };
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(project_action_rows(actions, &placeholder))
        .ephemeral(true)
}

fn task_actions_message(
    task: &TaskRecord,
    actions: &[&DiscordProjectActionConfig],
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title(format!("⚡ Quick actions · {}", task.title))
        .description(if matches!(task.state, TaskState::Queued | TaskState::Running) {
            "選擇常用工作後會開啟可編輯的視窗；確認後排入目前 thread 的佇列，等 Agent 跑完就會執行 —— 和直接打字送出完全一樣，不會中斷進行中的工作，也不會建立新 thread。"
        } else {
            "選擇常用工作後會開啟可編輯的 Continue 視窗；確認後送進目前 thread 的 Cursor session，不會建立新 thread。"
        })
        .colour(0xF1C40F)
        .field(
            "Repository",
            inline_code(&format!("@{}", task.workspace_alias)),
            true,
        )
        .field("Current session", format!("<#{}>", task.thread_id), true)
        .field(
            "只是想查狀態？",
            "git status、diff、make help 這類確定性輸出，用 ⌨ Repository commands 更快 —— 直接執行、不經過模型、不佔用對話輪次。",
            false,
        )
        .footer(CreateEmbedFooter::new(
            if matches!(task.state, TaskState::Queued | TaskState::Running) {
                "Queued in this Cursor session · no new thread"
            } else {
                "Runs in this Cursor session · no new thread"
            },
        ));
    if actions.is_empty() {
        return CreateInteractionResponseMessage::new()
            .embed(embed.field(
                "尚未設定",
                "這個 repository 尚未設定 Quick actions。",
                false,
            ))
            .ephemeral(true);
    }
    if let Some(summary) = project_action_button_summary(actions) {
        embed = embed.field("常用流程", summary, false);
    }
    if actions.len() > SELECT_MENU_PAGE_SIZE {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "顯示前 {SELECT_MENU_PAGE_SIZE} 個，共 {} 個 actions",
            actions.len()
        )));
    }
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(project_action_rows(
            actions,
            "選擇要送進目前 session 的其他工作",
        ))
        .ephemeral(true)
}

fn task_commands_message(
    task: &TaskRecord,
    commands: &[&DiscordProjectCommandConfig],
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title(format!("⌨ Repository tools · {}", task.title))
        .description(
            "直接執行管理者允許的固定指令，不經過模型，輸出即為實際結果。不會建立 thread、不會中斷進行中的工作，也不會把輸出加入 Cursor 對話 context。",
        )
        .colour(0x2ECC71)
        .field(
            "Repository",
            inline_code(&format!("@{}", task.workspace_alias)),
            true,
        )
        .field("Current session", format!("<#{}>", task.thread_id), true)
        .footer(CreateEmbedFooter::new(
            "Repository-only operation · Cursor session stays unchanged",
        ));
    if commands.is_empty() {
        return CreateInteractionResponseMessage::new()
            .embed(embed.field("尚未設定", "這個 repository 尚未設定 Commands。", false))
            .ephemeral(true);
    }
    let options = commands
        .iter()
        .take(SELECT_MENU_PAGE_SIZE)
        .map(|command| {
            let mut option = CreateSelectMenuOption::new(command.label.trim(), &command.id);
            if !command.description.trim().is_empty() {
                option = option.description(command.description.trim());
            }
            option
        })
        .collect();
    if commands.len() > SELECT_MENU_PAGE_SIZE {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "顯示前 {SELECT_MENU_PAGE_SIZE} 個，共 {} 個 commands",
            commands.len()
        )));
    }
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(vec![CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                "oab_project_commands",
                CreateSelectMenuKind::String { options },
            )
            .placeholder("選擇 repository command"),
        )])
        .ephemeral(true)
}

fn project_command_display(command: &DiscordProjectCommandConfig) -> String {
    truncate_for_discord(
        &project_command_argv_display(command, None).unwrap_or_else(|_| {
            std::iter::once(command.program.as_str())
                .chain(command.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        }),
        400,
    )
}

const PROJECT_COMMAND_INPUTS_MODAL_PREFIX: &str = "oab_cmd_in:";
const PROJECT_COMMAND_RUN_DRAFT_PREFIX: &str = "oab_project_command:rundraft:";
const PROJECT_COMMAND_OPEN_INPUTS_PREFIX: &str = "oab_project_command:openmodal:";
const PROJECT_COMMAND_DRAFT_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct PendingProjectCommandDraft {
    pub user_id: u64,
    pub channel_id: u64,
    pub workspace_alias: String,
    pub command_id: String,
    pub book_slug: Option<String>,
    pub inputs: BTreeMap<String, String>,
    pub created_at: tokio::time::Instant,
}

fn validate_project_command_draft_access(
    draft: &PendingProjectCommandDraft,
    user_id: u64,
    channel_id: u64,
    workspace_alias: &str,
) -> Result<(), &'static str> {
    if draft.created_at.elapsed() > PROJECT_COMMAND_DRAFT_TTL {
        return Err("⚠️ 這個指令草稿已過期，請重新從 Repository commands 發起。");
    }
    if draft.user_id != user_id {
        return Err("⚠️ 只有發起指令的使用者可以操作這個草稿。");
    }
    if draft.channel_id != channel_id || draft.workspace_alias != workspace_alias {
        return Err("⚠️ 這個指令草稿只能在原本的 Project channel 使用。");
    }
    Ok(())
}

fn project_command_display_with_book(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
) -> String {
    truncate_for_discord(
        &project_command_argv_display(command, book_slug)
            .unwrap_or_else(|_| project_command_display(command)),
        400,
    )
}

fn project_command_display_with_inputs(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
) -> String {
    truncate_for_discord(
        &project_command_argv_display_with_inputs(command, book_slug, inputs)
            .unwrap_or_else(|_| project_command_display(command)),
        400,
    )
}

fn project_command_inputs_modal(
    command: &DiscordProjectCommandConfig,
    draft_token: &str,
    book_slug: Option<&str>,
) -> Option<CreateModal> {
    if command.inputs.is_empty() || command.inputs.len() > 5 {
        return None;
    }
    let title = match book_slug {
        Some(slug) => truncate_for_discord(&format!("{} · {}", command.label.trim(), slug), 45),
        None => truncate_for_discord(command.label.trim(), 45),
    };
    let rows = command
        .inputs
        .iter()
        .map(|spec| {
            let max_len = spec.max_len.unwrap_or(100).min(200) as u16;
            let mut field = CreateInputText::new(
                InputTextStyle::Short,
                truncate_for_discord(spec.label.trim(), 45),
                &spec.id,
            )
            .max_length(max_len)
            .required(spec.required);
            if spec.required {
                field = field.min_length(1);
            }
            if let Some(placeholder) = spec.placeholder.as_deref().filter(|s| !s.trim().is_empty()) {
                field = field.placeholder(truncate_for_discord(placeholder.trim(), 100));
            }
            if let Some(default) = spec.default.as_deref().filter(|s| !s.trim().is_empty()) {
                field = field.value(truncate_for_discord(default.trim(), max_len as usize));
            }
            CreateActionRow::InputText(field)
        })
        .collect::<Vec<_>>();
    Some(CreateModal::new(format!("{PROJECT_COMMAND_INPUTS_MODAL_PREFIX}{draft_token}"), title).components(rows))
}

fn project_command_book_search_exact_inputs_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    book: &WorkspaceBook,
    draft_token: &str,
) -> CreateInteractionResponseMessage {
    let book_display = if book.title.is_empty() {
        inline_code(&book.slug)
    } else {
        format!("**{}** ({})", suppress_mentions(&book.title), inline_code(&book.slug))
    };
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(format!("📝 Enter parameters · {}", command.label))
                .description(format!(
                    "已選擇書籍 {book_display}。請點擊下方按鈕開啟參數表單。"
                ))
                .colour(0x9B59B6)
                .field(
                    "Repository",
                    inline_code(&format!("@{}", binding.workspace_alias)),
                    true,
                )
                .field("Book", inline_code(&book.slug), true),
        )
        .components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(format!("{PROJECT_COMMAND_OPEN_INPUTS_PREFIX}{draft_token}"))
                .label("📝 填寫參數")
                .style(ButtonStyle::Primary),
            CreateButton::new("oab_project_command:cancel")
                .label("Cancel")
                .style(ButtonStyle::Secondary),
        ])])
        .ephemeral(true)
}

fn project_command_book_picker_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    books: &[WorkspaceBook],
    requested_page: usize,
) -> CreateInteractionResponseMessage {
    let total_books = books.len();
    let page_count = total_books.div_ceil(BOOK_SELECT_MAX_OPTIONS).max(1);
    let page = requested_page.min(page_count - 1);
    let start = page * BOOK_SELECT_MAX_OPTIONS;
    let page_books = &books[start..total_books.min(start + BOOK_SELECT_MAX_OPTIONS)];
    let mut description = format!(
        "選擇要套用 **{}** 的書籍（來自 `books/`）。選完後仍會再確認一次才執行。",
        command.label
    );
    if page_count > 1 {
        description.push_str(&format!(
            "\n第 {} / {} 頁，共 {} 本。可翻頁或搜尋書名／slug。",
            page + 1,
            page_count,
            total_books
        ));
    }
    let options = page_books
        .iter()
        .map(project_command_book_option)
        .collect::<Vec<_>>();
    let mut controls = Vec::new();
    if page_count > 1 {
        controls.extend([
            CreateButton::new(format!(
                "oab_project_command:page:{}:{}",
                command.id,
                page.saturating_sub(1)
            ))
            .label("◀ 上一頁")
            .style(ButtonStyle::Secondary)
            .disabled(page == 0),
            CreateButton::new(format!(
                "oab_project_command:page:{}:{}",
                command.id,
                (page + 1).min(page_count - 1)
            ))
            .label("下一頁 ▶")
            .style(ButtonStyle::Secondary)
            .disabled(page + 1 >= page_count),
        ]);
    }
    controls.push(
        CreateButton::new(format!("oab_project_command:search:{}", command.id))
            .label("🔎 搜尋書籍")
            .style(ButtonStyle::Primary),
    );
    controls.push(
        CreateButton::new("oab_project_command:cancel")
            .label("Cancel")
            .style(ButtonStyle::Secondary),
    );
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(format!("📚 Select book · {}", command.label))
                .description(description)
                .colour(0x9B59B6)
                .field(
                    "Repository",
                    inline_code(&format!("@{}", binding.workspace_alias)),
                    true,
                )
                .field(
                    "Command template",
                    inline_code(&project_command_display(command)),
                    false,
                ),
        )
        .components(vec![
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new(
                    format!("oab_project_command:pick:{}", command.id),
                    CreateSelectMenuKind::String { options },
                )
                .placeholder("選擇書籍 slug"),
            ),
            CreateActionRow::Buttons(controls),
        ])
        .ephemeral(true)
}

fn project_command_book_option(book: &WorkspaceBook) -> CreateSelectMenuOption {
    let label = if book.title.is_empty() {
        book.slug.as_str()
    } else {
        book.title.as_str()
    };
    let mut option =
        CreateSelectMenuOption::new(truncate_for_discord(label, 100), book.slug.as_str());
    if !book.title.is_empty() {
        option = option.description(truncate_for_discord(&book.slug, 100));
    }
    option
}

fn project_command_book_search_modal(command: &DiscordProjectCommandConfig) -> CreateModal {
    CreateModal::new(
        format!("oab_project_command_search:{}", command.id),
        "Search repository books",
    )
    .components(vec![CreateActionRow::InputText(
        CreateInputText::new(InputTextStyle::Short, "書名或 slug", "query")
            .placeholder("例如：末日之翼 或 doomsday-wings")
            .min_length(1)
            .max_length(100),
    )])
}

fn project_command_book_search_results_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    books: &[WorkspaceBook],
    query: &str,
) -> CreateInteractionResponseMessage {
    let shown = books.len().min(BOOK_SELECT_MAX_OPTIONS);
    let mut description = format!(
        "搜尋 `{}`，找到 {} 本。",
        suppress_mentions(query),
        books.len()
    );
    if books.len() > shown {
        description.push_str(&format!(
            "目前顯示前 {shown} 本；請用更精確的關鍵字縮小結果。"
        ));
    }
    let options = books[..shown]
        .iter()
        .map(project_command_book_option)
        .collect::<Vec<_>>();
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(format!("🔎 Search book · {}", command.label))
                .description(description)
                .colour(0x9B59B6)
                .field(
                    "Repository",
                    inline_code(&format!("@{}", binding.workspace_alias)),
                    true,
                ),
        )
        .components(vec![
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new(
                    format!("oab_project_command:pick:{}", command.id),
                    CreateSelectMenuKind::String { options },
                )
                .placeholder("選擇搜尋結果"),
            ),
            CreateActionRow::Buttons(vec![
                CreateButton::new(format!("oab_project_command:search:{}", command.id))
                    .label("🔎 重新搜尋")
                    .style(ButtonStyle::Primary),
                CreateButton::new(format!("oab_project_command:page:{}:0", command.id))
                    .label("返回全部書籍")
                    .style(ButtonStyle::Secondary),
                CreateButton::new("oab_project_command:cancel")
                    .label("Cancel")
                    .style(ButtonStyle::Secondary),
            ]),
        ])
        .ephemeral(true)
}

fn filter_project_command_books(books: Vec<WorkspaceBook>, query: &str) -> Vec<WorkspaceBook> {
    let query = query.trim().to_lowercase();
    books
        .into_iter()
        .filter(|book| {
            book.slug.to_lowercase().contains(&query)
                || (!book.title.is_empty() && book.title.to_lowercase().contains(&query))
        })
        .collect()
}

fn project_commands_message(
    binding: &ProjectBinding,
    commands: &[&DiscordProjectCommandConfig],
    queued: usize,
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title(format!(
            "⌨ @{} · Repository commands",
            binding.workspace_alias
        ))
        .description(
            "選擇管理者預先允許的固定指令。直接執行、不經過模型，輸出即為實際結果。一般指令在 repository 內執行；Git push 由隔離的 credential broker 處理。不建立 Cursor session，也不接受任意 shell 輸入。",
        )
        .colour(0x2ECC71)
        .field(
            "Repository",
            inline_code(&format!("@{}", binding.workspace_alias)),
            true,
        );
    if commands.is_empty() {
        return CreateInteractionResponseMessage::new()
            .embed(embed.field(
                "尚未設定",
                "請由管理者在 `[[discord.project_commands]]` 加入這個 workspace 的固定指令。",
                false,
            ))
            .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
                "oab_repo_queue:open",
            )
            .label(format!("📋 Command Queue（{queued}）"))
            .style(ButtonStyle::Secondary)])])
            .ephemeral(true);
    }

    let options = commands
        .iter()
        .take(SELECT_MENU_PAGE_SIZE)
        .map(|command| {
            let mut option = CreateSelectMenuOption::new(command.label.trim(), &command.id);
            if !command.description.trim().is_empty() {
                option = option.description(command.description.trim());
            }
            option
        })
        .collect();
    let placeholder = if commands.len() > SELECT_MENU_PAGE_SIZE {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "顯示前 {SELECT_MENU_PAGE_SIZE} 個，共 {} 個 commands",
            commands.len()
        )));
        format!("選擇固定指令（前 {SELECT_MENU_PAGE_SIZE} 個）")
    } else {
        "選擇固定指令".to_string()
    };
    let select = CreateSelectMenu::new(
        "oab_project_commands",
        CreateSelectMenuKind::String { options },
    )
    .placeholder(placeholder);
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(vec![
            CreateActionRow::SelectMenu(select),
            CreateActionRow::Buttons(vec![CreateButton::new("oab_repo_queue:open")
                .label(format!("📋 Command Queue（{queued}）"))
                .style(ButtonStyle::Secondary)]),
        ])
        .ephemeral(true)
}

fn repository_command_state_label(state: RepositoryCommandState) -> &'static str {
    match state {
        RepositoryCommandState::Pending => "⏳ Waiting",
        RepositoryCommandState::Running => "🔄 Running",
        RepositoryCommandState::Completed => "✅ Completed",
        RepositoryCommandState::Failed => "❌ Failed",
        RepositoryCommandState::Cancelled => "⏹ Cancelled",
    }
}

fn repository_command_label(
    job: &RepositoryCommandJob,
    commands: &[&DiscordProjectCommandConfig],
) -> String {
    commands
        .iter()
        .find(|command| command.id == job.command_id)
        .map(|command| command.label.trim())
        .filter(|label| !label.is_empty())
        .unwrap_or(&job.command_id)
        .to_string()
}

fn repository_command_queue_message(
    binding: &ProjectBinding,
    jobs: &[RepositoryCommandJob],
    commands: &[&DiscordProjectCommandConfig],
    selected_id: Option<u64>,
    note: Option<&str>,
) -> CreateInteractionResponseMessage {
    let surface = control_ui_surface("repository_queue");
    let waiting = jobs
        .iter()
        .filter(|job| job.state == RepositoryCommandState::Pending)
        .count();
    let running = jobs
        .iter()
        .filter(|job| job.state == RepositoryCommandState::Running)
        .count();
    let mut description = format!(
        "Repository: {}\n同一 repository 依序執行；不同 repositories 可並行。只執行管理者 allowlist 內的固定指令。\n\n**Running:** {running} · **Waiting:** {waiting}",
        inline_code(&format!("@{}", binding.workspace_alias))
    );
    if let Some(note) = note.filter(|note| !note.is_empty()) {
        description.push_str("\n\n");
        description.push_str(note);
    }
    let selected = selected_id
        .and_then(|id| jobs.iter().find(|job| job.id == id))
        .or_else(|| {
            jobs.iter()
                .find(|job| job.state == RepositoryCommandState::Running)
        })
        .or_else(|| {
            jobs.iter()
                .find(|job| job.state == RepositoryCommandState::Pending)
        })
        .or_else(|| jobs.last());
    let mut embed = CreateEmbed::new()
        .title(format!("📋 {}", surface.title))
        .description(description)
        .colour(surface.accent_color);
    if let Some(job) = selected {
        let book = job
            .book_slug
            .as_deref()
            .map(|slug| format!(" · book `{slug}`"))
            .unwrap_or_default();
        let params = if job.inputs.is_empty() {
            String::new()
        } else {
            let items = job
                .inputs
                .iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(key, value)| format!("{key}={}", suppress_mentions(value)))
                .collect::<Vec<_>>();
            if items.is_empty() {
                String::new()
            } else {
                format!("\nParams: {}", inline_code(&truncate_for_discord(&items.join(", "), 200)))
            }
        };
        let recovered = if job.recovered_from_active {
            "\nRecovered after restart; command will be revalidated before execution."
        } else {
            ""
        };
        embed = embed.field(
            format!("Selected · #{}", job.id),
            format!(
                "{} · **{}**{}{}\nRequested by <@{}> · <t:{}:R>{}",
                repository_command_state_label(job.state),
                suppress_mentions(&repository_command_label(job, commands)),
                book,
                params,
                job.requested_by,
                job.created_at.timestamp(),
                recovered,
            ),
            false,
        );
    } else {
        embed = embed.field("Queue is empty", surface.empty_text, false);
    }

    let mut components = Vec::new();
    if !jobs.is_empty() {
        let options = jobs
            .iter()
            .rev()
            .take(SELECT_MENU_PAGE_SIZE)
            .map(|job| {
                let label = format!(
                    "{} · #{} · {}",
                    repository_command_state_label(job.state),
                    job.id,
                    repository_command_label(job, commands)
                );
                let description = format!("Requested <t:{}:R>", job.created_at.timestamp());
                CreateSelectMenuOption::new(
                    truncate_for_discord(&label, SELECT_OPTION_TEXT_MAX),
                    job.id.to_string(),
                )
                .description(truncate_for_discord(&description, SELECT_OPTION_TEXT_MAX))
                .default_selection(selected.is_some_and(|selected| selected.id == job.id))
            })
            .collect();
        components.push(CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                "oab_repo_queue:select",
                CreateSelectMenuKind::String { options },
            )
            .placeholder("Select a command"),
        ));
    }
    let mut buttons = vec![CreateButton::new("oab_repo_queue:refresh")
        .label("Refresh")
        .style(ButtonStyle::Secondary)];
    if let Some(job) = selected {
        match job.state {
            RepositoryCommandState::Pending => {
                buttons.push(
                    CreateButton::new(format!("oab_repo_queue:next:{}", job.id))
                        .label("Move next")
                        .style(ButtonStyle::Primary),
                );
                buttons.push(
                    CreateButton::new(format!("oab_repo_queue:remove:{}", job.id))
                        .label("Remove")
                        .style(ButtonStyle::Danger),
                );
            }
            RepositoryCommandState::Running => buttons.push(
                CreateButton::new(format!("oab_repo_queue:cancel:{}", job.id))
                    .label("Stop")
                    .style(ButtonStyle::Danger),
            ),
            RepositoryCommandState::Completed
            | RepositoryCommandState::Failed
            | RepositoryCommandState::Cancelled => buttons.push(
                CreateButton::new(format!("oab_repo_queue:result:{}", job.id))
                    .label("View result")
                    .style(ButtonStyle::Primary),
            ),
        }
    }
    buttons.push(
        CreateButton::new("oab_project:commands")
            .label("Back to Commands")
            .style(ButtonStyle::Secondary),
    );
    components.push(CreateActionRow::Buttons(buttons));
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(components)
        .ephemeral(true)
}

fn build_project_command_confirmation_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
    run_custom_id: String,
) -> CreateInteractionResponseMessage {
    let execution = match command.runner {
        DiscordProjectCommandRunner::Local => "Local allowlisted executable",
        DiscordProjectCommandRunner::GitPushBroker => "Isolated Git credential broker",
    };
    let command_display = if inputs.is_empty() && command.inputs.is_empty() {
        project_command_display_with_book(command, book_slug)
    } else {
        project_command_display_with_inputs(command, book_slug, inputs)
    };
    let mut embed = CreateEmbed::new()
        .title("⚠️ Queue repository command")
        .description(
            "這個固定指令被標記為需要確認。確認後會加入 repository 的 FIFO queue，輪到時才執行。",
        )
        .colour(0xE67E22)
        .field(
            "Repository",
            inline_code(&format!("@{}", binding.workspace_alias)),
            true,
        )
        .field("Command", inline_code(&command_display), false)
        .field("Execution", execution, false)
        .field(
            "Cursor session",
            "Unchanged · completion is posted here; output stays in the ephemeral Queue card",
            false,
        )
        .field(
            "Timeout",
            format!("{} seconds", command.timeout_seconds),
            true,
        );
    if let Some(slug) = book_slug {
        embed = embed.field("Book", inline_code(slug), true);
    }
    if !command.inputs.is_empty() {
        let summary = command
            .inputs
            .iter()
            .map(|spec| {
                let val = inputs.get(&spec.id).map(String::as_str).unwrap_or("");
                if val.is_empty() {
                    format!("`{}` = `(empty)`", spec.id)
                } else {
                    format!("`{}` = {}", spec.id, inline_code(&suppress_mentions(val)))
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        embed = embed.field("Parameters", truncate_for_discord(&summary, 1000), false);
    }
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(vec![CreateActionRow::Buttons(vec![
            CreateButton::new(run_custom_id)
                .label("Add to queue")
                .style(ButtonStyle::Primary),
            CreateButton::new("oab_project_command:cancel")
                .label("Cancel")
                .style(ButtonStyle::Secondary),
        ])])
        .ephemeral(true)
}

fn project_command_confirmation_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
) -> CreateInteractionResponseMessage {
    let run_custom_id = match book_slug {
        Some(slug) => format!(
            "{PROJECT_COMMAND_RUN_CUSTOM_ID_PREFIX}{}:{}",
            command.id, slug
        ),
        None => format!("{PROJECT_COMMAND_RUN_CUSTOM_ID_PREFIX}{}", command.id),
    };
    build_project_command_confirmation_message(
        binding,
        command,
        book_slug,
        &BTreeMap::new(),
        run_custom_id,
    )
}

fn project_command_draft_confirmation_message(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
    draft_token: &str,
) -> CreateInteractionResponseMessage {
    build_project_command_confirmation_message(
        binding,
        command,
        book_slug,
        inputs,
        format!("{PROJECT_COMMAND_RUN_DRAFT_PREFIX}{draft_token}"),
    )
}

#[cfg(test)]
fn project_command_result_content(
    binding: &ProjectBinding,
    command: &DiscordProjectCommandConfig,
    output: &ProjectCommandOutput,
) -> String {
    let state = if output.timed_out {
        format!("⏱️ Timed out after {} seconds", command.timeout_seconds)
    } else if output.exit_code == Some(0) {
        "✅ Completed · exit 0".to_string()
    } else {
        format!(
            "❌ Failed · exit {}",
            output
                .exit_code
                .map_or_else(|| "unknown".to_string(), |code| code.to_string())
        )
    };
    let mut captured = String::new();
    if !output.stdout.trim().is_empty() {
        captured.push_str("[stdout]\n");
        captured.push_str(output.stdout.trim_end());
    }
    if !output.stderr.trim().is_empty() {
        if !captured.is_empty() {
            captured.push('\n');
        }
        captured.push_str("[stderr]\n");
        captured.push_str(output.stderr.trim_end());
    }
    if captured.is_empty() {
        captured.push_str("(no output)");
    }
    if output.truncated {
        captured.push_str("\n… output truncated by OpenAB");
    }
    let captured = suppress_mentions(&strip_ansi_codes(&captured)).replace("```", "''' ");
    let prefix = format!(
        "{state}\nRepository: {}\nCommand: {}\nDuration: {:.2}s\n```text\n",
        inline_code(&format!("@{}", binding.workspace_alias)),
        inline_code(&project_command_display(command)),
        output.elapsed.as_secs_f64(),
    );
    let suffix = "\n```";
    let captured = truncate_for_discord(&captured, 1200);
    format!("{prefix}{captured}{suffix}")
}

fn repository_command_result_content(
    binding: &ProjectBinding,
    job: &RepositoryCommandJob,
    commands: &[&DiscordProjectCommandConfig],
) -> String {
    let result = job.result.as_ref();
    let mut captured = String::new();
    if let Some(result) = result {
        if let Some(error) = result.error.as_deref() {
            captured.push_str("[error]\n");
            captured.push_str(error);
        }
        if !result.stdout.trim().is_empty() {
            if !captured.is_empty() {
                captured.push('\n');
            }
            captured.push_str("[stdout]\n");
            captured.push_str(result.stdout.trim_end());
        }
        if !result.stderr.trim().is_empty() {
            if !captured.is_empty() {
                captured.push('\n');
            }
            captured.push_str("[stderr]\n");
            captured.push_str(result.stderr.trim_end());
        }
        if result.truncated {
            captured.push_str("\n… output truncated by OpenAB");
        }
    }
    if captured.is_empty() {
        captured.push_str("(no output)");
    }
    let captured = suppress_mentions(&strip_ansi_codes(&captured)).replace("```", "''' ");
    let duration = result.map_or(0.0, |result| result.elapsed_ms as f64 / 1000.0);
    format!(
        "{} · job `#{}`\nRepository: {}\nCommand: **{}**\nDuration: {:.2}s\n```text\n{}\n```",
        repository_command_state_label(job.state),
        job.id,
        inline_code(&format!("@{}", binding.workspace_alias)),
        suppress_mentions(&repository_command_label(job, commands)),
        duration,
        truncate_for_discord(&captured, 1200),
    )
}

fn project_task_modal(title: Option<&str>, prompt: Option<&str>) -> CreateModal {
    let mut title_input = CreateInputText::new(InputTextStyle::Short, "Task title", "title")
        .placeholder("Fix login redirect")
        .max_length(100)
        .required(false);
    if let Some(title) = title.filter(|value| !value.trim().is_empty()) {
        title_input = title_input.value(truncate_for_discord(title.trim(), 100));
    }
    let mut prompt_input = CreateInputText::new(
        InputTextStyle::Paragraph,
        "What should Cursor do?",
        "prompt",
    )
    .placeholder("Describe the outcome, constraints, and how to verify it")
    .min_length(1)
    .max_length(4000);
    if let Some(prompt) = prompt.filter(|value| !value.trim().is_empty()) {
        prompt_input = prompt_input.value(truncate_for_discord(prompt.trim(), 4000));
    }
    CreateModal::new("oab_project_new", "Start a new development task").components(vec![
        CreateActionRow::InputText(title_input),
        CreateActionRow::InputText(prompt_input),
    ])
}

fn project_welcome_message(binding: &ProjectBinding, tasks: &[TaskRecord]) -> CreateMessage {
    let embed = project_info_embed(binding)
        .field(
            "1 · Start a task",
            "Tap **New task** for a custom request, or **Quick actions** to start one from a preset. In a task thread, the same **Quick actions** button continues that session instead of creating a new one. **Repository commands** run without a model and never create a session.",
            false,
        );
    let embed = if agent_presentation().local_publish_enabled {
        embed.field(
            "2 · Attach a local chat",
            "Use the button below to select a recent exited Cursor chat from this repository.",
            false,
        )
    } else {
        embed
    };
    let embed = embed
        .field(
            if agent_presentation().local_publish_enabled {
                "3 · Continue and control"
            } else {
                "2 · Continue and control"
            },
            "In a task thread, use **Continue**, **Quick actions**, or **Commands** to keep working without creating another thread.",
            false,
        )
        .field("Recent tasks", project_recent_tasks(tasks), false);
    CreateMessage::new()
        .embed(embed)
        .components(project_welcome_components(tasks))
}

fn project_welcome_edit(binding: &ProjectBinding, tasks: &[TaskRecord]) -> EditMessage {
    let embed = project_info_embed(binding)
        .field(
            "1 · Start a task",
            "Tap **New task** for a custom request, or **Quick actions** to start one from a preset. In a task thread, the same **Quick actions** button continues that session instead of creating a new one. **Repository commands** run without a model and never create a session.",
            false,
        );
    let embed = if agent_presentation().local_publish_enabled {
        embed.field(
            "2 · Attach a local chat",
            "Use the button below to select a recent exited Cursor chat from this repository.",
            false,
        )
    } else {
        embed
    };
    let embed = embed
        .field(
            if agent_presentation().local_publish_enabled {
                "3 · Continue and control"
            } else {
                "2 · Continue and control"
            },
            "In a task thread, use **Continue**, **Quick actions**, or **Commands** to keep working without creating another thread.",
            false,
        )
        .field("Recent tasks", project_recent_tasks(tasks), false);
    EditMessage::new()
        .embed(embed)
        .components(project_welcome_components(tasks))
}

fn project_is_visible_to(
    binding: &ProjectBinding,
    user_id: u64,
    role_ids: &HashSet<u64>,
    permissions: Option<Permissions>,
) -> bool {
    let elevated = permissions.is_some_and(|permissions| {
        permissions.contains(Permissions::ADMINISTRATOR)
            || permissions.contains(Permissions::MANAGE_CHANNELS)
    });
    elevated
        || binding.created_by == user_id
        || binding.access_user_ids.contains(&user_id)
        || binding
            .access_role_ids
            .iter()
            .any(|role_id| role_ids.contains(role_id))
}

fn project_selector_row(projects: &[ProjectBinding]) -> Option<CreateActionRow> {
    if projects.is_empty() {
        return None;
    }
    let options = projects
        .iter()
        .take(SELECT_MENU_PAGE_SIZE)
        .map(|binding| {
            CreateSelectMenuOption::new(
                truncate_for_discord(
                    &format!("📁 @{}", binding.workspace_alias),
                    SELECT_OPTION_TEXT_MAX,
                ),
                binding.channel_id.to_string(),
            )
            .description("Open this repository's Project Home")
        })
        .collect();
    let placeholder = if projects.len() > SELECT_MENU_PAGE_SIZE {
        format!("Choose a repository (first {SELECT_MENU_PAGE_SIZE})")
    } else {
        "Choose a repository project".to_string()
    };
    Some(CreateActionRow::SelectMenu(
        CreateSelectMenu::new("oab_help_project", CreateSelectMenuKind::String { options })
            .placeholder(placeholder),
    ))
}

fn help_action_center(
    image_url: Option<&str>,
    projects: &[ProjectBinding],
    admin_control_enabled: bool,
    all_sessions_enabled: bool,
    task: Option<&TaskRecord>,
) -> CreateInteractionResponseMessage {
    let mut embed = CreateEmbed::new()
        .title("🧭 OpenAB · What do you want to do?")
        .description("不需要記 Slash Commands。選擇現在的情境，OpenAB 只會顯示下一步。")
        .colour(0x5865F2)
        .field(
            "工作方式",
            format!(
                "Project channel = repository\nTask thread = {} session",
                agent_presentation().name
            ),
            false,
        );
    if agent_presentation().local_handoff_enabled {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "Discord 與 {} terminal 不要同時操作同一個 session",
            agent_presentation().name
        )));
    }
    if let Some(url) = image_url {
        embed = embed.thumbnail(url);
    }
    if projects.len() > SELECT_MENU_PAGE_SIZE {
        embed = embed.field(
            "Repository projects",
            format!(
                "顯示前 {SELECT_MENU_PAGE_SIZE} 個可存取 projects；其餘仍可從 Discord channel list 開啟。"
            ),
            false,
        );
    }
    let mut components = Vec::new();
    if let Some(task) = task {
        let (_, state, _) = task_state_presentation(task.state);
        let guidance = match task.state {
            TaskState::Ready if agent_presentation().local_handoff_enabled => {
                "可直接繼續目前 Cursor session，或執行 repository 指令。"
            }
            TaskState::Ready => "可直接繼續目前 session，或執行 repository 指令。",
            TaskState::Queued | TaskState::Running => {
                "Agent 執行中：常用工作會排入佇列依序執行；repository 指令不經過 session，會立刻執行。"
            }
            TaskState::Failed => "可重試、改寫後重試，或先用 repository 指令查看目前狀態。",
            TaskState::Cursor => {
                "Cursor terminal 正持有這個 session；repository 指令仍可使用，其餘請先在電腦端結束。"
            }
            TaskState::Closed => "這個 task 已關閉；請回到 Project Home 開始新的工作。",
        };
        embed = embed.field(
            "Current task",
            format!(
                "**{}** · {state}\n{} · <#{}>",
                suppress_mentions(&task.title),
                guidance,
                task.thread_id
            ),
            false,
        );
        // Same availability rule as the Task Status Card, so the two surfaces
        // never disagree about what is possible right now.
        let mut task_buttons = Vec::new();
        if task.state == TaskState::Ready {
            task_buttons.push(
                CreateButton::new("oab_task:continue")
                    .label("💬 Continue")
                    .style(ButtonStyle::Primary),
            );
        }
        if accepts_session_request(task.state) {
            // Matches the Task Status Card's own Quick actions button: same
            // action, same Secondary style.
            task_buttons.push(
                CreateButton::new("oab_task:actions")
                    .label("⚡ Quick actions")
                    .style(ButtonStyle::Secondary),
            );
        }
        if offers_repository_commands(task.state) {
            task_buttons.push(
                CreateButton::new("oab_task:commands")
                    .label("⌨ Repository commands")
                    .style(ButtonStyle::Secondary),
            );
        }
        if matches!(task.state, TaskState::Queued | TaskState::Running) {
            task_buttons.push(queue_manager_button(task));
        }
        if !task_buttons.is_empty() {
            components.push(CreateActionRow::Buttons(task_buttons));
        }
    }
    let mut help_buttons = vec![CreateButton::new("oab_help:discord")
        .label("📱 Start on Discord")
        .style(ButtonStyle::Primary)];
    if agent_presentation().local_handoff_enabled {
        help_buttons.push(
            CreateButton::new("oab_help:cursor")
                .label("🖥️ Continue on computer")
                .style(ButtonStyle::Secondary),
        );
    }
    if agent_presentation().local_publish_enabled {
        help_buttons.push(
            CreateButton::new("oab_help:attach")
                .label("📤 Publish local chat")
                .style(ButtonStyle::Secondary),
        );
    }
    help_buttons.extend([
        CreateButton::new("oab_help:sessions")
            .label("🧠 Manage sessions")
            .style(ButtonStyle::Secondary),
        CreateButton::new("oab_help:troubleshoot")
            .label("🛠️ Troubleshoot")
            .style(ButtonStyle::Secondary),
    ]);
    components.push(CreateActionRow::Buttons(help_buttons));
    let mut utility_buttons = Vec::new();
    if all_sessions_enabled {
        utility_buttons.push(
            CreateButton::new("oab_help:all_sessions")
                .label("🌐 All sessions")
                .style(ButtonStyle::Secondary),
        );
    }
    if admin_control_enabled {
        utility_buttons.push(
            CreateButton::new("oab_admin:open")
                .label("🛡️ Server management")
                .style(ButtonStyle::Secondary),
        );
    }
    if !utility_buttons.is_empty() {
        components.push(CreateActionRow::Buttons(utility_buttons));
    }
    if let Some(row) = project_selector_row(projects) {
        components.push(row);
    }
    CreateInteractionResponseMessage::new()
        .embed(embed)
        .components(components)
}

fn project_link_button(binding: &ProjectBinding) -> CreateButton {
    CreateButton::new_link(format!(
        "https://discord.com/channels/{}/{}",
        binding.guild_id, binding.channel_id
    ))
    .label("← Open Project")
}

fn help_topic_message(
    topic: &str,
    current_channel_id: u64,
    task: Option<&TaskRecord>,
    binding: Option<&ProjectBinding>,
    projects: &[ProjectBinding],
) -> CreateInteractionResponseMessage {
    let (title, description) = match topic {
        "discord" => (
            "📱 在 Discord 開始開發",
            "1. 在 Project Home 點 **New task** 自訂需求，或點 **Quick actions** 從範本開新 task thread。\n2. 進入既有 task 後，用狀態卡的 **Continue** 打字，或點同一顆 **Quick actions** 從範本送出——都接續同一個 Cursor session，不會開新 thread；Agent 執行中送出的會排入佇列。\n3. **Repository commands** 直接執行固定指令，不經過模型、不建立 session、不加入 Cursor context，任何時候都能用。\n4. 要查看 repository 內的 PNG，直接請 Agent 將相對路徑圖片傳回 Discord。",
        ),
        "cursor" => (
            "🖥️ 回到電腦接續",
            "1. 等目前的 Discord 回覆完成。\n2. 點 **Continue on computer**。\n3. 複製卡片顯示的 `make session-resume-sync ...` 到主機執行。\n4. 輸入 `/exit` 後，再回同一個 thread。",
        ),
        "attach" => (
            "📤 將本機 Cursor chat 發佈到 Discord",
            "1. 先正常離開 Cursor terminal。\n2. 回到相同 repository 的 Project Home。\n3. 點 **Attach local chat**，選擇 chat 並輸入 thread title。",
        ),
        "sessions" => (
            "🧠 管理 Cursor sessions",
            "請在 managed Project channel 或其 task thread 開啟 `/help`，再點 **Manage sessions**。你可以查看該 repository 的 sessions、回到 thread、關閉 context，或移除已關閉的清單紀錄。",
        ),
        _ => (
            "🛠️ 快速排除問題",
            "• 卡片狀態未更新：點 **Refresh**。\n• Cursor handoff 顯示 busy：等待回覆完成或先 **Stop**。\n• Attach 找不到 chat：先正常離開 Cursor UI。\n• Workspace 不符：回到正確的 Project Home。",
        ),
    };
    let mut buttons = Vec::new();
    match topic {
        "discord" => {
            if let Some(binding) = binding {
                if binding.channel_id == current_channel_id {
                    buttons.push(
                        CreateButton::new("oab_project:new")
                            .label("▶ New task")
                            .style(ButtonStyle::Primary),
                    );
                    buttons.push(
                        CreateButton::new("oab_project:actions")
                            .label("⚡ Quick actions")
                            .style(ButtonStyle::Secondary),
                    );
                    buttons.push(
                        CreateButton::new("oab_project:commands")
                            .label("⌨ Repository commands")
                            .style(ButtonStyle::Secondary),
                    );
                } else {
                    buttons.push(project_link_button(binding));
                }
            }
        }
        "cursor" => {
            if task.is_some_and(|task| matches!(task.state, TaskState::Ready | TaskState::Failed)) {
                buttons.push(
                    CreateButton::new("oab_session:detach")
                        .label("🖥️ Continue on computer")
                        .style(ButtonStyle::Primary),
                );
            }
        }
        "attach" => {
            if let Some(binding) = binding {
                if binding.channel_id == current_channel_id {
                    buttons.push(
                        CreateButton::new("oab_project:attach")
                            .label("📤 Attach local chat")
                            .style(ButtonStyle::Primary),
                    );
                } else {
                    buttons.push(project_link_button(binding));
                }
            }
        }
        _ => {
            if task.is_some() {
                buttons.push(
                    CreateButton::new("oab_session:refresh")
                        .label("↻ Refresh status")
                        .style(ButtonStyle::Primary),
                );
            }
        }
    }
    buttons.push(
        CreateButton::new("oab_help:back")
            .label("← Back")
            .style(ButtonStyle::Secondary),
    );
    let mut rows = vec![CreateActionRow::Buttons(buttons)];
    if topic == "discord" {
        if let Some(row) = project_selector_row(projects) {
            rows.push(row);
        }
    }
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(title)
                .description(description)
                .colour(0x5865F2),
        )
        .components(rows)
}

fn help_project_message(
    binding: &ProjectBinding,
    current_channel_id: u64,
) -> CreateInteractionResponseMessage {
    let mut buttons = Vec::new();
    if binding.channel_id == current_channel_id {
        buttons.push(
            CreateButton::new("oab_project:new")
                .label("▶ New task")
                .style(ButtonStyle::Primary),
        );
        if agent_presentation().local_publish_enabled {
            buttons.push(
                CreateButton::new("oab_project:attach")
                    .label("📤 Attach local chat")
                    .style(ButtonStyle::Secondary),
            );
        }
        buttons.push(
            CreateButton::new("oab_project:actions")
                .label("⚡ Quick actions")
                .style(ButtonStyle::Secondary),
        );
        buttons.push(
            CreateButton::new("oab_project:commands")
                .label("⌨ Repository commands")
                .style(ButtonStyle::Secondary),
        );
    } else {
        buttons.push(project_link_button(binding));
    }
    buttons.push(
        CreateButton::new("oab_help:back")
            .label("← Back")
            .style(ButtonStyle::Secondary),
    );
    CreateInteractionResponseMessage::new()
        .embed(
            CreateEmbed::new()
                .title(format!("📁 @{}", binding.workspace_alias))
                .description("已選擇這個 repository project。使用 **New task** 輸入需求、從 **Task templates** 建立範本 task，或用 **Repository commands** 直接執行固定指令。")
                .colour(0x5865F2)
                .field("Project channel", format!("<#{}>", binding.channel_id), true)
                .field(
                    "Workspace",
                    inline_code(&format!("@{}", binding.workspace_alias)),
                    true,
                ),
        )
        .components(vec![CreateActionRow::Buttons(buttons)])
}

fn task_prompt_modal(action: &str, initial_prompt: Option<&str>) -> CreateModal {
    let (title, label, placeholder) = if action == "edit" {
        (
            "Edit and retry",
            "Update the request before retrying",
            "Adjust the outcome, constraints, or verification steps",
        )
    } else {
        (
            "Continue this task",
            "What should Cursor do next?",
            "Describe the next outcome and how to verify it",
        )
    };
    let mut input = CreateInputText::new(InputTextStyle::Paragraph, label, "prompt")
        .placeholder(placeholder)
        .min_length(1)
        .max_length(4000);
    if let Some(prompt) = initial_prompt {
        input = input.value(truncate_for_discord(prompt, 4000));
    }
    CreateModal::new(format!("oab_task_prompt:{action}"), title)
        .components(vec![CreateActionRow::InputText(input)])
}

fn task_action_modal(action: &DiscordProjectActionConfig) -> CreateModal {
    let title = truncate_for_discord(&format!("Quick action · {}", action.label.trim()), 45);
    CreateModal::new("oab_task_prompt:action", title).components(vec![CreateActionRow::InputText(
        CreateInputText::new(
            InputTextStyle::Paragraph,
            "Review before sending to this session",
            "prompt",
        )
        .placeholder("Adjust this repository action before continuing")
        .value(truncate_for_discord(action.prompt.trim(), 4000))
        .min_length(1)
        .max_length(4000),
    )])
}

pub(crate) fn modal_input_value<'a>(
    modal: &'a serenity::model::application::ModalInteraction,
    custom_id: &str,
) -> Option<&'a str> {
    modal
        .data
        .components
        .iter()
        .flat_map(|row| row.components.iter())
        .find_map(|component| match component {
            ActionRowComponent::InputText(input) if input.custom_id == custom_id => {
                input.value.as_deref()
            }
            _ => None,
        })
}

fn cursor_chat_choice_label(chat: &crate::cursor_session::CursorChatSummary) -> String {
    let short_id = chat.session_id.get(..8).unwrap_or(&chat.session_id);
    let updated = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(chat.updated_at_ms as i64)
        .map(|value| value.format("%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "Unknown time".to_string());
    format!("{updated} · {short_id}")
}

fn friendly_attach_error(error: &str) -> String {
    if error.contains("invalid Cursor chat ID") {
        "Chat ID 格式不正確，請從最近 chats 清單重新選擇。".into()
    } else if error.contains("checkpoint was not found") {
        "找不到這個 Cursor chat。請確認它建立於 openab-cursor，並執行 `make session-publish-list` 檢查。".into()
    } else if error.contains("Cursor still owns this chat") {
        "Cursor 仍在使用這個 chat。請先在 terminal UI 輸入 `/exit` 或按 Ctrl-D，再重新操作。".into()
    } else if error.contains("belongs to") {
        "這個 chat 屬於其他 repository，請回到正確的 Project Home。".into()
    } else if error.contains("already attached") || error.contains("already has a session") {
        "這個 chat 或 Discord thread 已經綁定 session，請選擇其他項目。".into()
    } else if error.contains("workspace is unavailable") {
        "Project workspace 目前無法存取，請檢查 repository mount 後重啟 OpenAB。".into()
    } else {
        error.to_string()
    }
}

fn sanitize_project_channel_name(input: &str) -> String {
    let mut name = String::new();
    let mut previous_dash = false;
    for ch in input.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() || ch == '_' {
            name.push(ch);
            previous_dash = false;
        } else if !previous_dash && !name.is_empty() {
            name.push('-');
            previous_dash = true;
        }
    }
    let mut name = name.trim_matches('-').chars().take(100).collect::<String>();
    if name.is_empty() {
        name = "project".into();
    } else if name.chars().count() == 1 {
        name.push_str("-project");
    }
    name
}

fn project_channel_access_permissions() -> Permissions {
    Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY
        | Permissions::ATTACH_FILES
        | Permissions::EMBED_LINKS
        | Permissions::ADD_REACTIONS
        | Permissions::USE_APPLICATION_COMMANDS
        | Permissions::CREATE_PUBLIC_THREADS
        | Permissions::SEND_MESSAGES_IN_THREADS
}

fn project_workspace_choices(
    aliases: &HashMap<String, String>,
    used_aliases: &HashSet<String>,
    query: &str,
) -> Vec<(String, String)> {
    let query = query.trim().trim_start_matches('@').to_lowercase();
    let mut names: Vec<_> = aliases
        .keys()
        .filter(|alias| !used_aliases.contains(*alias))
        .filter(|alias| query.is_empty() || alias.to_lowercase().contains(&query))
        .filter(|alias| alias.chars().count() <= 100)
        .cloned()
        .collect();
    names.sort();
    names.truncate(SELECT_MENU_PAGE_SIZE);
    names
        .into_iter()
        .map(|alias| (format!("@{alias}"), alias))
        .collect()
}

fn is_unknown_discord_channel_error(error: &serenity::Error) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("unknown channel") || message.contains("code: 10003")
}

fn is_unknown_discord_message_error(error: &serenity::Error) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("unknown message") || message.contains("code: 10008")
}

fn session_command_channel_allowed(
    channel_id: u64,
    thread_parent_id: Option<u64>,
    allowed_channels: &HashSet<u64>,
    allow_all_channels: bool,
) -> bool {
    allow_all_channels
        || allowed_channels.contains(&channel_id)
        || thread_parent_id.is_some_and(|id| allowed_channels.contains(&id))
}

/// Avoid unbounded Discord history exports from very large threads.
const THREAD_EXPORT_MESSAGE_LIMIT: usize = 5000;

// --- DiscordAdapter: implements ChatAdapter for Discord via serenity ---

pub struct DiscordAdapter {
    http: Arc<Http>,
    task_registry: Option<TaskRegistry>,
    project_registry: Option<ProjectRegistry>,
    reporter: Option<DiscordAdminReporter>,
    incidents: Option<Arc<crate::incident::IncidentSink>>,
}

impl DiscordAdapter {
    pub fn new(http: Arc<Http>) -> Self {
        Self {
            http,
            task_registry: None,
            project_registry: None,
            reporter: None,
            incidents: None,
        }
    }

    pub fn with_reporter(http: Arc<Http>, reporter: Option<DiscordAdminReporter>) -> Self {
        Self {
            http,
            task_registry: None,
            project_registry: None,
            reporter,
            incidents: None,
        }
    }

    pub fn with_task_ui(
        http: Arc<Http>,
        task_registry: TaskRegistry,
        project_registry: ProjectRegistry,
        reporter: Option<DiscordAdminReporter>,
    ) -> Self {
        Self {
            http,
            task_registry: Some(task_registry),
            project_registry: Some(project_registry),
            reporter,
            incidents: None,
        }
    }

    /// Attach the failure recorder so rejected payloads leave a durable record
    /// instead of only a log line and a Discord reply.
    pub fn with_incidents(
        mut self,
        incidents: Option<Arc<crate::incident::IncidentSink>>,
    ) -> Self {
        self.incidents = incidents;
        self
    }

    /// Record a failure that the model produced, so triage has something to
    /// work from. `channel_id` is the thread the payload arrived in — the same
    /// identity the re-entrancy guard matches on.
    fn record_incident(
        &self,
        kind: crate::incident::IncidentKind,
        summary: &str,
        detail: &str,
        channel_id: u64,
    ) {
        let Some(sink) = &self.incidents else {
            return;
        };
        sink.record(
            crate::incident::Incident::new(kind, summary, detail).with_location(
                "discord",
                None,
                Some(channel_id.to_string()),
            ),
        );
    }

    /// Resolve the effective Discord channel ID from a ChannelRef.
    /// Discord threads are channels, so prefer thread_id when set.
    fn resolve_channel(channel: &ChannelRef) -> &str {
        channel.thread_id.as_deref().unwrap_or(&channel.channel_id)
    }

    fn validate_knowledge_weekly_sources(audit: &KnowledgeWeeklyAudit) -> anyhow::Result<()> {
        let expected = knowledge_catalog()
            .sources_by_kind("scheduled")
            .into_iter()
            .map(|source| source.source_id.as_str())
            .collect::<HashSet<_>>();
        let actual = audit
            .sources
            .iter()
            .map(|source| source.source_id.as_str())
            .collect::<HashSet<_>>();
        anyhow::ensure!(
            actual == expected,
            "knowledge weekly payload must contain every configured scheduled source exactly once"
        );
        Ok(())
    }

    async fn send_knowledge_weekly_audit(
        &self,
        channel_id: u64,
        content: &str,
        reply_to_message_id: Option<u64>,
    ) -> anyhow::Result<Option<String>> {
        if !knowledge_weekly_marker_present(content) {
            return Ok(None);
        }
        let result = match parse_knowledge_weekly_audit(content) {
            Ok(Some(audit)) => {
                if let Err(error) = Self::validate_knowledge_weekly_sources(&audit) {
                    warn!(%error, "knowledge weekly payload source validation failed");
                    self.record_incident(
                        crate::incident::IncidentKind::PayloadRejected,
                        "knowledge weekly payload is missing configured sources",
                        &error.to_string(),
                        channel_id,
                    );
                    "⚠️ 每週知識來源統計格式不完整，未送交 Admin Bot。".to_string()
                } else if let Some(reporter) = &self.reporter {
                    match reporter.report_knowledge_weekly(&audit).await {
                        Ok(()) => "✅ 每週知識來源統計已送交 Admin Bot，將由 Admin Bot 發布公告。"
                            .to_string(),
                        Err(error) => {
                            warn!(%error, "failed to report knowledge weekly audit");
                            self.record_incident(
                                crate::incident::IncidentKind::TelemetryFailed,
                                "reporting the knowledge weekly audit to the Admin Bot failed",
                                &error.to_string(),
                                channel_id,
                            );
                            "⚠️ 每週知識來源統計上報失敗，請檢查 Admin Bot report API。".to_string()
                        }
                    }
                } else {
                    warn!("knowledge weekly payload produced without an Admin Bot reporter");
                    "⚠️ 尚未設定 Admin Bot report API，無法發布每週知識來源公告。".to_string()
                }
            }
            Ok(None) => return Ok(None),
            Err(error) => {
                warn!(%error, "knowledge weekly payload validation failed");
                self.record_incident(
                    crate::incident::IncidentKind::PayloadRejected,
                    "knowledge weekly payload failed schema validation",
                    &error.to_string(),
                    channel_id,
                );
                "⚠️ 每週知識來源統計格式無效，未送交 Admin Bot。".to_string()
            }
        };
        let mut builder = CreateMessage::new().content(result);
        if let Some(message_id) = reply_to_message_id {
            builder =
                builder.reference_message((ChannelId::new(channel_id), MessageId::new(message_id)));
        }
        let message = ChannelId::new(channel_id)
            .send_message(&self.http, builder)
            .await?;
        Ok(Some(message.id.to_string()))
    }

    async fn send_knowledge_components_v2(
        &self,
        channel_id: u64,
        content: &str,
        reply_to_message_id: Option<u64>,
    ) -> anyhow::Result<Option<String>> {
        let validated = parse_and_validate_knowledge_cards(content)
            .map(|(envelope, _)| envelope)
            .ok();
        let Some(payload) =
            knowledge_components_v2_message(content, channel_id, reply_to_message_id)
        else {
            return Ok(None);
        };
        let body = serde_json::to_vec(&payload)?;
        let created = self
            .http
            .fire::<ComponentsV2CreatedMessage>(
                Request::new(
                    Route::ChannelMessages {
                        channel_id: ChannelId::new(channel_id),
                    },
                    LightMethod::Post,
                )
                .body(Some(body)),
            )
            .await?;
        if let Some(envelope) = validated.filter(|envelope| {
            envelope.items.len() > KNOWLEDGE_RESULTS_PAGE_SIZE
                && matches!(
                    envelope.kind.as_str(),
                    "search" | "synthesis" | "project_notes"
                )
        }) {
            if let Ok(message_id) = created.id.parse::<u64>() {
                remember_knowledge_pagination(
                    message_id,
                    channel_id,
                    knowledge_capture_owner(channel_id),
                    envelope,
                );
            }
        }
        Ok(Some(created.id))
    }

    async fn report_scheduled_job_run(&self, content: &str, channel_id: u64) {
        let envelope = match parse_and_validate_knowledge_cards(content) {
            Ok((envelope, _)) => envelope,
            Err(reason) => {
                // A scheduled run whose payload cannot be read produces nothing
                // at all, and used to do so without a single line anywhere. Only
                // say so when the content was trying to be a card, otherwise
                // every ordinary reply would warn.
                if content.contains("\"job_run\"") {
                    warn!(reason, "scheduled job result could not be parsed");
                    self.record_incident(
                        crate::incident::IncidentKind::PayloadRejected,
                        "scheduled job result could not be parsed",
                        reason,
                        channel_id,
                    );
                }
                return;
            }
        };
        let Some(run) = envelope.job_run else {
            return;
        };
        let Some(reporter) = &self.reporter else {
            warn!("scheduled job result produced without an Admin Bot reporter");
            return;
        };
        if let Err(error) = reporter.report_scheduled_job_run(&run).await {
            warn!(%error, job_id = %run.job_id, "failed to report scheduled job result");
            self.record_incident(
                crate::incident::IncidentKind::TelemetryFailed,
                "reporting a scheduled job result to the Admin Bot failed",
                &error.to_string(),
                channel_id,
            );
        }
        if envelope.articles.is_empty() {
            return;
        }
        if let Err(error) = reporter
            .report_scheduled_articles(&run.job_id, &run.run_id, &envelope.articles)
            .await
        {
            warn!(%error, job_id = %run.job_id, "failed to report scheduled articles");
        }
    }

    pub async fn refresh_task_ui(&self, task: &TaskRecord) -> anyhow::Result<()> {
        if let Some(message_id) = task.status_message_id {
            ChannelId::new(task.thread_id)
                .edit_message(
                    &self.http,
                    MessageId::new(message_id),
                    task_status_edit(task),
                )
                .await?;
        }
        let (Some(task_registry), Some(project_registry)) =
            (&self.task_registry, &self.project_registry)
        else {
            return Ok(());
        };
        let Some(binding) = project_registry.binding_for_channel(task.project_channel_id) else {
            return Ok(());
        };
        let Some(home_message_id) = binding.home_message_id else {
            return Ok(());
        };
        let recent = task_registry.recent_for_project(task.project_channel_id, 10);
        ChannelId::new(task.project_channel_id)
            .edit_message(
                &self.http,
                MessageId::new(home_message_id),
                project_welcome_edit(&binding, &recent),
            )
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ChatAdapter for DiscordAdapter {
    fn platform(&self) -> &'static str {
        "discord"
    }

    fn message_limit(&self) -> usize {
        2000
    }

    fn prefers_unsplit_delivery(&self, content: &str) -> bool {
        // Keep marker+JSON together even when validation fails, so we can
        // replace the whole payload with a clear fallback instead of leaking JSON.
        knowledge_cards_marker_present(content) || knowledge_weekly_marker_present(content)
    }

    async fn send_message(
        &self,
        channel: &ChannelRef,
        content: &str,
    ) -> anyhow::Result<MessageRef> {
        let ch_id: u64 = Self::resolve_channel(channel).parse()?;
        if let Some(message_id) = self
            .send_knowledge_weekly_audit(ch_id, content, None)
            .await?
        {
            return Ok(MessageRef {
                channel: channel.clone(),
                message_id,
            });
        }
        self.report_scheduled_job_run(content, ch_id).await;
        match self
            .send_knowledge_components_v2(ch_id, content, None)
            .await
        {
            Ok(Some(message_id)) => {
                return Ok(MessageRef {
                    channel: channel.clone(),
                    message_id,
                });
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    channel_id = ch_id,
                    error = ?error,
                    "components v2 knowledge card failed; falling back to legacy embed"
                );
            }
        }
        let msg = ChannelId::new(ch_id)
            .send_message(&self.http, knowledge_delivery_message(content, ch_id))
            .await?;
        Ok(MessageRef {
            channel: channel.clone(),
            message_id: msg.id.to_string(),
        })
    }

    async fn send_workspace_attachments(
        &self,
        channel: &ChannelRef,
        workspace: &str,
        paths: &[String],
    ) -> anyhow::Result<()> {
        let prepared = prepare_workspace_pngs(workspace, paths)?;
        let files = prepared
            .into_iter()
            .map(|image| CreateAttachment::bytes(image.bytes, image.filename))
            .collect::<Vec<_>>();
        let ch_id: u64 = Self::resolve_channel(channel).parse()?;
        ChannelId::new(ch_id)
            .send_files(
                &self.http,
                files,
                CreateMessage::new().content("🖼️ Workspace image attachment"),
            )
            .await?;
        Ok(())
    }

    async fn send_message_with_reply(
        &self,
        channel: &ChannelRef,
        content: &str,
        reply_to_message_id: &str,
    ) -> anyhow::Result<MessageRef> {
        let ch_id: u64 = Self::resolve_channel(channel).parse()?;
        let msg_id: u64 = reply_to_message_id.parse().unwrap_or(0);
        if msg_id == 0 {
            // Invalid message ID, fall back to plain send
            return self.send_message(channel, content).await;
        }
        if let Some(message_id) = self
            .send_knowledge_weekly_audit(ch_id, content, Some(msg_id))
            .await?
        {
            return Ok(MessageRef {
                channel: channel.clone(),
                message_id,
            });
        }
        self.report_scheduled_job_run(content, ch_id).await;
        match self
            .send_knowledge_components_v2(ch_id, content, Some(msg_id))
            .await
        {
            Ok(Some(message_id)) => {
                return Ok(MessageRef {
                    channel: channel.clone(),
                    message_id,
                });
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    channel_id = ch_id,
                    reply_to = reply_to_message_id,
                    error = ?error,
                    "components v2 knowledge reply failed; falling back to legacy embed"
                );
            }
        }
        let builder = knowledge_delivery_message(content, ch_id)
            .reference_message((ChannelId::new(ch_id), MessageId::new(msg_id)));
        match ChannelId::new(ch_id)
            .send_message(&self.http, builder)
            .await
        {
            Ok(msg) => Ok(MessageRef {
                channel: channel.clone(),
                message_id: msg.id.to_string(),
            }),
            Err(e) => {
                // Fallback to plain send if reply fails (e.g. unknown message, cross-channel)
                tracing::warn!(error = ?e, reply_to = reply_to_message_id, "reply_to failed, falling back to plain send");
                self.send_message(channel, content).await
            }
        }
    }

    async fn delete_message(&self, msg: &MessageRef) -> anyhow::Result<()> {
        let ch_id: u64 = Self::resolve_channel(&msg.channel).parse()?;
        let msg_id: u64 = msg.message_id.parse()?;
        self.http
            .delete_message(ChannelId::new(ch_id), MessageId::new(msg_id), None)
            .await?;
        Ok(())
    }

    async fn delete_channel(&self, channel: &ChannelRef) -> anyhow::Result<()> {
        let channel_id: u64 = Self::resolve_channel(channel).parse()?;
        ChannelId::new(channel_id).delete(&self.http).await?;
        Ok(())
    }

    async fn update_task_lifecycle(
        &self,
        channel: &ChannelRef,
        event: TaskLifecycleEvent,
    ) -> anyhow::Result<()> {
        let thread_id: u64 = Self::resolve_channel(channel).parse()?;
        let task = self
            .task_registry
            .as_ref()
            .and_then(|registry| registry.task_for_thread(thread_id));
        let report_type = match &event {
            TaskLifecycleEvent::SessionOpened => Some("opened"),
            TaskLifecycleEvent::Finished => Some("turn_completed"),
            TaskLifecycleEvent::Failed { .. } => Some("failed"),
            _ => None,
        };
        if let (Some(reporter), Some(event_type)) = (&self.reporter, report_type) {
            let title = task
                .as_ref()
                .map(|value| value.title.as_str())
                .unwrap_or("Discord session");
            let workspace = task
                .as_ref()
                .map(|value| value.workspace_alias.as_str())
                .unwrap_or("");
            if let Err(error) = reporter
                .report(thread_id, event_type, title, workspace)
                .await
            {
                tracing::warn!(%error, thread_id, event_type, "failed to report session event");
            }
        }
        if matches!(event, TaskLifecycleEvent::SessionOpened) {
            return Ok(());
        }
        let Some(registry) = &self.task_registry else {
            return Ok(());
        };
        let Some(previous) = task else {
            return Ok(());
        };
        if let TaskLifecycleEvent::ModelResolved { model } = &event {
            if let Some(task) = registry.set_model(previous.thread_id, model)? {
                self.refresh_task_ui(&task).await?;
            }
            return Ok(());
        }
        let post_queue_notice =
            matches!(&event, TaskLifecycleEvent::Enqueued) && should_post_queue_notice(&previous);
        let task = match event {
            TaskLifecycleEvent::Enqueued => registry.enqueue(thread_id)?,
            TaskLifecycleEvent::Started { batch_size } => {
                registry.start_turn(thread_id, batch_size)?
            }
            TaskLifecycleEvent::SessionOpened | TaskLifecycleEvent::ModelResolved { .. } => {
                unreachable!()
            }
            TaskLifecycleEvent::Finished => registry.finish_turn(thread_id, None)?,
            TaskLifecycleEvent::Failed { message } => {
                registry.finish_turn(thread_id, Some(truncate_for_discord(&message, 900)))?
            }
        };
        self.refresh_task_ui(&task).await?;
        if post_queue_notice {
            if let Err(error) = ChannelId::new(task.thread_id)
                .send_message(&self.http, queue_enqueued_notice(&task))
                .await
            {
                tracing::warn!(%error, thread_id, "failed to post Queue Manager shortcut");
            }
        }
        Ok(())
    }

    async fn edit_message(&self, msg: &MessageRef, content: &str) -> anyhow::Result<()> {
        let ch_id: u64 = Self::resolve_channel(&msg.channel).parse()?;
        let msg_id: u64 = msg.message_id.parse()?;
        ChannelId::new(ch_id)
            .edit_message(
                &self.http,
                MessageId::new(msg_id),
                EditMessage::new().content(content),
            )
            .await?;
        Ok(())
    }

    fn use_streaming(&self, other_bot_present: bool) -> bool {
        !other_bot_present
    }

    async fn create_thread(
        &self,
        channel: &ChannelRef,
        trigger_msg: &MessageRef,
        title: &str,
    ) -> anyhow::Result<ChannelRef> {
        let ch_id: u64 = channel.channel_id.parse()?;
        let msg_id: u64 = trigger_msg.message_id.parse()?;
        let thread = ChannelId::new(ch_id)
            .create_thread_from_message(
                &self.http,
                MessageId::new(msg_id),
                CreateThread::new(title).auto_archive_duration(AutoArchiveDuration::OneDay),
            )
            .await?;
        Ok(ChannelRef {
            platform: "discord".into(),
            channel_id: thread.id.to_string(),
            thread_id: None,
            parent_id: Some(channel.channel_id.clone()),
            origin_event_id: None,
        })
    }

    async fn add_reaction(&self, msg: &MessageRef, emoji: &str) -> anyhow::Result<()> {
        let ch_id: u64 = Self::resolve_channel(&msg.channel).parse()?;
        let msg_id: u64 = msg.message_id.parse()?;
        self.http
            .create_reaction(
                ChannelId::new(ch_id),
                MessageId::new(msg_id),
                &ReactionType::Unicode(emoji.to_string()),
            )
            .await?;
        Ok(())
    }

    async fn remove_reaction(&self, msg: &MessageRef, emoji: &str) -> anyhow::Result<()> {
        let ch_id: u64 = Self::resolve_channel(&msg.channel).parse()?;
        let msg_id: u64 = msg.message_id.parse()?;
        self.http
            .delete_reaction_me(
                ChannelId::new(ch_id),
                MessageId::new(msg_id),
                &ReactionType::Unicode(emoji.to_string()),
            )
            .await?;
        Ok(())
    }

    async fn rename_thread(&self, channel: &ChannelRef, title: &str) -> anyhow::Result<()> {
        let ch_id: u64 = Self::resolve_channel(channel).parse()?;
        // Truncate at char boundary to avoid panic on multi-byte chars (中文/Emoji).
        let truncated: &str = if title.chars().count() > 100 {
            let end = title
                .char_indices()
                .nth(100)
                .map(|(i, _)| i)
                .unwrap_or(title.len());
            &title[..end]
        } else {
            title
        };
        ChannelId::new(ch_id)
            .edit(&self.http, EditChannel::new().name(truncated))
            .await?;
        Ok(())
    }
}

// --- Handler: serenity EventHandler that delegates to AdapterRouter ---

/// Whether a retained session is safe to close unattended.
///
/// Deliberately the same predicate the weekly report uses to list idle
/// candidates, so what gets closed automatically is exactly the set an operator
/// was already being shown — a session that is busy, has work waiting, or has
/// been handed off to a terminal is never eligible no matter how old it looks.
pub(crate) fn idle_session_is_closable(
    session: &SessionInventoryItem,
    now: chrono::DateTime<chrono::Utc>,
    idle_days: u32,
) -> bool {
    let Ok(last_activity) = chrono::DateTime::parse_from_rfc3339(&session.last_activity_at) else {
        // An unreadable timestamp is not evidence of being idle.
        return false;
    };
    let idle_for = now.signed_duration_since(last_activity.with_timezone(&chrono::Utc));
    idle_for >= chrono::Duration::days(idle_days as i64)
        && !matches!(session.state.as_str(), "queued" | "running" | "cursor")
        && session.queued_messages == 0
        && !session.prompt_in_flight
        && !session.externally_detached
}

fn inventory_pool_state(state: SessionState) -> &'static str {
    match state {
        SessionState::Active => "active",
        SessionState::Suspended => "suspended",
        SessionState::Persisted => "persisted",
        SessionState::None => "persisted",
    }
}

fn inventory_task_state(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Ready => "ready",
        TaskState::Cursor => "cursor",
        TaskState::Failed => "failed",
        TaskState::Closed => "persisted",
    }
}

async fn inventory_thread_metadata(
    http: &Http,
    thread_id: u64,
) -> anyhow::Result<(String, String)> {
    let channel = ChannelId::new(thread_id).to_channel(http).await?;
    let Channel::Guild(channel) = channel else {
        anyhow::bail!("session channel is not a guild channel");
    };
    let last_activity = channel
        .last_message_id
        .map(|message_id| message_id.created_at())
        .unwrap_or_else(|| channel.id.created_at())
        .to_string();
    Ok((last_activity, channel.name))
}

/// The diagnostic brief handed to the agent.
///
/// Read-only by construction: the instruction to change nothing is stated
/// before the failure details, because a model that has already read a juicy
/// stack trace is measurably more willing to start "just fixing" it.
fn triage_prompt(incident: &Incident) -> String {
    let location = match (&incident.channel_id, &incident.thread_id) {
        (_, Some(thread)) => format!("thread `{thread}`"),
        (Some(channel), None) => format!("channel `{channel}`"),
        (None, None) => "unknown".to_string(),
    };
    format!(
        "系統剛剛發生一次失敗，請你調查根本原因並回報。\n\n\
         **這是唯讀的診斷任務。** 不要修改任何檔案、不要 commit、不要 push、\
         不要重啟或部署任何服務。只需要找出原因並說明建議的修法，實際要不要動手由人決定。\n\n\
         ## 失敗資訊\n\
         - 類型：`{kind}`\n\
         - 回報來源：`{source}`\n\
         - 發生時間：{detected_at}\n\
         - 位置：{location}\n\
         - 摘要：{summary}\n\n\
         ## 原始錯誤\n\
         ```\n{detail}\n```\n\n\
         ## 請回報\n\
         1. 根本原因（可以讀 repo 程式碼佐證）\n\
         2. 影響範圍：還有什麼會因為同一個原因壞掉\n\
         3. 建議修法，以及風險\n\
         4. 這會不會自己再發生一次",
        kind = incident.kind.as_str(),
        source = incident.source_id,
        detected_at = incident.detected_at.to_rfc3339(),
        location = location,
        summary = incident.summary,
        detail = incident.detail,
    )
}

/// What gets posted when a session is deliberately not opened.
fn triage_notice(incident: &Incident, reason: &SkipReason) -> String {
    let explanation = match reason {
        SkipReason::RuntimeDead => {
            "agent runtime 本身有問題，診斷 session 也會以同樣的原因失敗，所以只通知不開 session。"
        }
        SkipReason::NotifyOnlyMode => "目前設定為只通知不開 session。",
        _ => "未開啟診斷 session。",
    };
    format!(
        "🚨 **偵測到失敗**（`{kind}` / `{source}`）\n{summary}\n\n{explanation}",
        kind = incident.kind.as_str(),
        source = incident.source_id,
        summary = incident.summary,
        explanation = explanation,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_triage_incident(
    incident: &Incident,
    config: &DiscordIncidentTriageConfig,
    adapter: &Arc<dyn ChatAdapter>,
    router: &Arc<AdapterRouter>,
    state: &Arc<tokio::sync::Mutex<TriageState>>,
    state_path: Option<&std::path::Path>,
    spool: &std::path::Path,
    claimer: &str,
) {
    let now = chrono::Utc::now();
    let decision = {
        let guard = state.lock().await;
        crate::incident::decide_triage(config, &guard, incident, now, claimer)
    };
    let channel = ChannelRef {
        platform: "discord".into(),
        channel_id: config.channel_id.clone(),
        thread_id: None,
        parent_id: None,
        origin_event_id: None,
    };

    match decision {
        TriageDecision::Skip(reason) => {
            debug!(
                id = %incident.id,
                kind = incident.kind.as_str(),
                reason = reason.as_str(),
                "incident recorded without triage"
            );
        }
        TriageDecision::NotifyOnly(reason) => {
            if let Err(error) = adapter
                .send_message(&channel, &triage_notice(incident, &reason))
                .await
            {
                warn!(%error, id = %incident.id, "failed to post incident notice");
            }
        }
        TriageDecision::Fire => {
            let thread_name = format::shorten_thread_name(&format!("🚨 {}", incident.summary));
            match crate::thread_session::open_trigger_thread(
                adapter,
                &channel,
                "🚨 [triage] ",
                &incident.summary,
                Some(&thread_name),
            )
            .await
            {
                Ok((reply_channel, trigger_msg)) => {
                    let thread_id = reply_channel
                        .thread_id
                        .clone()
                        .unwrap_or_else(|| reply_channel.channel_id.clone());
                    // Registered *before* the turn is submitted: if the
                    // diagnosis itself fails, that failure is already known to
                    // belong to a triage thread and cannot start another one.
                    {
                        let mut guard = state.lock().await;
                        guard.record_fired(&incident.dedup_key(), Some(&thread_id), now);
                        guard.prune(config.cooldown_secs, now);
                        if let Some(path) = state_path {
                            if let Err(error) = crate::incident::write_json_0600(path, &*guard) {
                                warn!(%error, "failed to persist incident triage state");
                            }
                        }
                    }
                    info!(
                        id = %incident.id,
                        kind = incident.kind.as_str(),
                        thread_id,
                        "opened an incident triage session"
                    );
                    if let Err(error) = crate::thread_session::submit_agent_turn(
                        adapter,
                        router,
                        &reply_channel,
                        trigger_msg,
                        "openab-triage",
                        "Incident triage",
                        "discord",
                        triage_prompt(incident),
                    )
                    .await
                    {
                        warn!(%error, id = %incident.id, "incident triage session failed to start");
                        let _ = adapter
                            .send_message(&reply_channel, &format!("⚠️ 診斷 session 啟動失敗：{error}"))
                            .await;
                    }
                }
                Err(error) => {
                    warn!(%error, id = %incident.id, "failed to open an incident triage thread");
                }
            }
        }
    }

    crate::incident::mark_done(spool, claimer, &incident.id);
}

async fn collect_session_inventory(
    source_id: &str,
    http: &Http,
    router: &Arc<AdapterRouter>,
    task_registry: &TaskRegistry,
    dispatcher: &Arc<crate::dispatch::Dispatcher>,
) -> (Vec<SessionInventoryItem>, bool, String) {
    let entries = router.pool().session_entries("discord:").await;
    let mut sessions = Vec::new();
    let mut unresolved = 0usize;
    for entry in entries {
        let Some(thread_id) = discord_thread_id_from_session_key(&entry.key) else {
            unresolved += 1;
            continue;
        };
        let task = task_registry.task_for_thread(thread_id);
        let needs_discord_metadata = source_id == "knowledge" || task.is_none();
        let discord_metadata = if needs_discord_metadata {
            match inventory_thread_metadata(http, thread_id).await {
                Ok(metadata) => Some(metadata),
                Err(error)
                    if error
                        .downcast_ref::<serenity::Error>()
                        .is_some_and(is_unknown_discord_channel_error) =>
                {
                    // The Discord thread is permanently gone, not a transient lookup
                    // failure — retaining this mapping would mark every future
                    // inventory snapshot incomplete forever (F1). Prune it now so
                    // this pass, and every one after it, can be complete.
                    if let Err(purge_error) = router.pool().reset_session(&entry.key).await {
                        warn!(%purge_error, thread_id, "failed to prune session inventory entry for a deleted Discord channel");
                    } else {
                        info!(
                            thread_id,
                            "pruned session inventory entry for a deleted Discord channel"
                        );
                    }
                    continue;
                }
                Err(error) => {
                    unresolved += 1;
                    warn!(%error, thread_id, "failed to resolve session inventory thread metadata");
                    None
                }
            }
        } else {
            None
        };
        let last_activity_at = task
            .as_ref()
            .filter(|_| source_id == "coding")
            .map(|task| task.updated_at.to_rfc3339())
            .or_else(|| discord_metadata.as_ref().map(|value| value.0.clone()))
            .unwrap_or_else(|| ChannelId::new(thread_id).created_at().to_string());
        let state = task
            .as_ref()
            .filter(|_| source_id == "coding")
            .map(|task| inventory_task_state(task.state))
            .unwrap_or_else(|| inventory_pool_state(entry.snapshot.state))
            .to_string();
        let queued_messages = task
            .as_ref()
            .filter(|_| source_id == "coding")
            .map(|task| task.queued_messages)
            .unwrap_or_else(|| {
                dispatcher
                    .pending_messages("discord", &thread_id.to_string())
                    .len()
            });
        let title = task
            .as_ref()
            .map(|task| task.title.clone())
            .or_else(|| discord_metadata.as_ref().map(|value| value.1.clone()))
            .unwrap_or_default();
        let workspace_alias = task
            .as_ref()
            .map(|task| task.workspace_alias.clone())
            .unwrap_or_default();
        sessions.push(SessionInventoryItem {
            thread_id,
            state,
            last_activity_at,
            queued_messages,
            prompt_in_flight: entry.prompt_in_flight,
            externally_detached: entry.snapshot.externally_detached,
            title,
            workspace_alias,
        });
    }
    sessions.sort_by_key(|session| session.thread_id);
    if sessions.len() > 500 {
        unresolved += sessions.len() - 500;
        sessions.truncate(500);
    }
    let complete = unresolved == 0;
    let error = if complete {
        String::new()
    } else {
        format!("{unresolved} retained session(s) could not be represented completely")
    };
    (sessions, complete, error)
}

pub struct Handler {
    pub router: Arc<AdapterRouter>,
    pub allow_all_channels: bool,
    pub allow_all_users: bool,
    pub allowed_channels: HashSet<u64>,
    pub allowed_users: HashSet<u64>,
    pub stt_config: SttConfig,
    pub adapter: OnceLock<Arc<dyn ChatAdapter>>,
    /// Optional filestore for uploading file attachments.
    #[cfg(feature = "filestore")]
    pub filestore: Option<Arc<crate::filestore::Filestore>>,
    pub allow_bot_messages: AllowBots,
    pub trusted_bot_ids: HashSet<u64>,
    pub allow_user_messages: AllowUsers,
    /// Role IDs that trigger the bot (same as direct @mention).
    pub allowed_role_ids: HashSet<u64>,
    /// Positive-only cache: thread channel_id → cached_at for threads where bot has participated.
    pub participated_threads: tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>,
    /// Positive-only cache: thread channel_id → cached_at for threads where other bots have posted.
    /// Like participation, a thread becoming multi-bot is irreversible (bot messages don't disappear).
    pub multibot_threads: tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>,
    /// Persistent disk cache for multibot thread detection (survives restarts).
    pub multibot_cache: crate::multibot_cache::MultibotCache,
    /// TTL for participation cache entries (from pool.session_ttl_hours).
    pub session_ttl: std::time::Duration,
    /// Configurable soft limit on bot turns per thread (reset by human message).
    pub max_bot_turns: u32,
    /// Per-thread bot turn tracker. Both counters reset on human msg.
    pub bot_turns: tokio::sync::Mutex<BotTurnTracker>,
    /// Allow the bot to respond to Discord DMs.
    pub allow_dm: bool,
    /// Per-thread dispatcher (Message mode uses cap=1 for FIFO; Thread/Lane use configured cap).
    pub dispatcher: Arc<crate::dispatch::Dispatcher>,
    /// Ambient mode dispatcher for passive channel listening.
    pub ambient: Option<Arc<crate::ambient::AmbientDispatcher>>,
    /// Reminder store for `/thread remind`.
    pub reminder_store: ReminderStore,
    /// Track scheduled reminder IDs to prevent duplicate scheduling on reconnect.
    pub scheduled_ids: tokio::sync::Mutex<std::collections::HashSet<String>>,
    /// Whether administrators can create project channels through `/project`.
    pub project_channels_enabled: bool,
    /// Category under which new private project channels are created.
    pub project_category_id: Option<u64>,
    /// The only channel allowed to expose and operate the cross-project Session Center.
    pub all_sessions_channel_id: Option<u64>,
    /// Runtime Discord channel-to-workspace bindings persisted across restarts.
    pub project_registry: ProjectRegistry,
    /// Persistent task metadata used by Project Home and task status cards.
    pub task_registry: TaskRegistry,
    /// Trusted, per-workspace Agent prompt shortcuts rendered in Project Home.
    pub project_actions: Vec<DiscordProjectActionConfig>,
    /// Trusted, per-workspace executable shortcuts rendered in Project Home.
    pub project_commands: Vec<DiscordProjectCommandConfig>,
    /// Durable, typed FIFO queue for allowlisted repository commands.
    pub repository_command_queue: RepositoryCommandQueue,
    /// Short-lived ephemeral draft store for repository command modal inputs.
    pub pending_command_drafts: tokio::sync::Mutex<HashMap<String, PendingProjectCommandDraft>>,
    /// Baseline cron jobs from config.toml (Discord Schedules UI).
    pub cron_jobs: Vec<CronJobConfig>,
    /// Discord overlay for cron `enabled` (persisted outside config.toml).
    pub cron_toggles: Arc<CronToggleStore>,
    /// Request an immediate cron firing from the scheduler.
    pub cron_run_now: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Sticky cron thread map path (`~/.openab/cron-threads.json`).
    pub cron_sticky_path: Option<PathBuf>,
    /// Optional client for the isolated Discord Admin Bot control plane.
    pub admin_control: Option<DiscordAdminClient>,
    /// Write-only structured telemetry client for the Admin Bot report store.
    pub admin_reporter: Option<DiscordAdminReporter>,
    /// Prevent duplicate inventory loops when Discord reconnects and emits ready again.
    pub inventory_reporter_started: AtomicBool,
    /// Optional client for the isolated Git push broker.
    pub git_push_broker: Option<GitPushBrokerClient>,
    /// Automatic failure triage. Absent (or disabled) leaves incidents recorded
    /// but never acted on.
    pub incident_triage: Option<DiscordIncidentTriageConfig>,
    /// Receives incidents recorded in this process, so triage reacts at once
    /// instead of waiting for the next spool sweep.
    pub incident_rx: tokio::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Incident>>>,
    /// Cooldown / daily-cap / re-entrancy bookkeeping, persisted so a restart
    /// storm cannot bypass the caps.
    pub triage_state: Arc<tokio::sync::Mutex<TriageState>>,
    /// Where `triage_state` is persisted.
    pub triage_state_path: Option<PathBuf>,
    /// Prevent duplicate triage loops when Discord reconnects and emits ready again.
    pub triage_watcher_started: AtomicBool,
    /// Automatic closing of long-idle sessions. Absent leaves closing manual.
    pub session_auto_close: Option<DiscordSessionAutoCloseConfig>,
    /// Prevent duplicate closer loops when Discord reconnects and emits ready again.
    pub idle_closer_started: AtomicBool,
}

pub(crate) struct DiscordCommandScope {
    pub(crate) session_key: String,
    pub(crate) channel_ref: ChannelRef,
}

impl Handler {
    fn start_session_inventory_reporter(&self, http: Arc<Http>) {
        let Some(reporter) = self.admin_reporter.clone() else {
            return;
        };
        if !matches!(reporter.source_id(), "coding" | "knowledge") {
            return;
        }
        if self
            .inventory_reporter_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let router = self.router.clone();
        let task_registry = self.task_registry.clone();
        let dispatcher = self.dispatcher.clone();
        tokio::spawn(async move {
            loop {
                let (sessions, complete, error) = collect_session_inventory(
                    reporter.source_id(),
                    &http,
                    &router,
                    &task_registry,
                    &dispatcher,
                )
                .await;
                if let Err(report_error) = reporter
                    .report_session_inventory(sessions, complete, &error)
                    .await
                {
                    warn!(%report_error, "failed to report session inventory");
                }
                tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
            }
        });
    }

    /// Close sessions that have sat idle past the configured threshold.
    ///
    /// Only ever enabled where a stale session has nothing left to lose — see
    /// [`crate::config::DiscordSessionAutoCloseConfig`]. Every close is
    /// announced, because a session disappearing without explanation is worse
    /// than one lingering.
    fn start_idle_session_closer(&self, http: Arc<Http>) {
        let Some(config) = self.session_auto_close.clone() else {
            return;
        };
        if !config.enabled {
            return;
        }
        if self
            .idle_closer_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(source_id) = self
            .admin_reporter
            .as_ref()
            .map(|reporter| reporter.source_id().to_string())
        else {
            warn!("idle session closer needs a report source id; not starting");
            return;
        };
        let router = self.router.clone();
        let task_registry = self.task_registry.clone();
        let dispatcher = self.dispatcher.clone();

        info!(
            idle_days = config.idle_days,
            max_per_run = config.max_per_run,
            "idle session closer started"
        );

        tokio::spawn(async move {
            loop {
                // Offset from the inventory reporter's own cadence so the two
                // are not always contending for the same pool read.
                tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
                let (sessions, complete, _) =
                    collect_session_inventory(&source_id, &http, &router, &task_registry, &dispatcher)
                        .await;
                // An incomplete snapshot means some session could not be
                // described; closing from a partial view risks closing the
                // wrong thing. The weekly report refuses to list candidates for
                // the same reason.
                if !complete {
                    warn!("skipping idle session close: the inventory snapshot is incomplete");
                    continue;
                }
                let now = chrono::Utc::now();
                let closable: Vec<&SessionInventoryItem> = sessions
                    .iter()
                    .filter(|session| idle_session_is_closable(session, now, config.idle_days))
                    .take(config.max_per_run)
                    .collect();
                if closable.is_empty() {
                    continue;
                }
                let mut closed = Vec::new();
                for session in closable {
                    let key = format!("discord:{}", session.thread_id);
                    match router.pool().reset_session(&key).await {
                        Ok(()) => {
                            info!(
                                thread_id = session.thread_id,
                                idle_days = config.idle_days,
                                "closed an idle session"
                            );
                            closed.push(session.thread_id);
                        }
                        Err(error) => {
                            warn!(%error, thread_id = session.thread_id, "failed to close an idle session");
                        }
                    }
                }
                if closed.is_empty() {
                    continue;
                }
                let listed = closed
                    .iter()
                    .map(|thread_id| format!("<#{thread_id}>"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let notice = format!(
                    "🧹 已自動關閉 {} 個閒置超過 {} 天的 session：\n{listed}\n\
                     Discord thread 與訊息都保留；之後在該 thread 發言會開新的 session。",
                    closed.len(),
                    config.idle_days,
                );
                if let Ok(channel_id) = config.channel_id.parse::<u64>() {
                    if let Err(error) = ChannelId::new(channel_id)
                        .send_message(&http, CreateMessage::new().content(notice))
                        .await
                    {
                        warn!(%error, "failed to announce automatically closed sessions");
                    }
                }
            }
        });
    }

    /// Watch for recorded failures and open a diagnose-only agent session for
    /// the ones that earn it.
    ///
    /// Two inputs feed the same handler: an in-process channel, so a failure
    /// here is acted on immediately, and a periodic sweep of the shared spool,
    /// which picks up records written by the knowledge runtime (it has no
    /// repository access, so it records but never triages) and anything left
    /// behind by a restart.
    fn start_incident_triage_watcher(&self, adapter: Arc<dyn ChatAdapter>) {
        let Some(config) = self.incident_triage.clone() else {
            return;
        };
        if !config.enabled {
            return;
        }
        if self
            .triage_watcher_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(rx) = self.incident_rx.try_lock().ok().and_then(|mut slot| slot.take()) else {
            warn!("incident triage watcher has no incident channel; not starting");
            return;
        };

        let router = self.router.clone();
        let state = self.triage_state.clone();
        let state_path = self.triage_state_path.clone();
        let spool = PathBuf::from(&config.spool_dir);
        let claimer = self
            .admin_reporter
            .as_ref()
            .map(|reporter| reporter.source_id().to_string())
            .unwrap_or_else(|| "coding".to_string());

        info!(
            spool = %spool.display(),
            kinds = ?config.kinds,
            max_per_day = config.max_per_day,
            notify_only = config.notify_only,
            "incident triage watcher started"
        );

        tokio::spawn(async move {
            let mut rx = rx;
            // Once every sink is dropped `recv` returns immediately and forever,
            // which would starve the sweep branch — so disable the branch rather
            // than letting it win the select every time.
            let mut channel_open = true;
            let mut sweep = tokio::time::interval(std::time::Duration::from_secs(60));
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let incident = tokio::select! {
                    received = rx.recv(), if channel_open => match received {
                        Some(incident) => Some(incident),
                        None => {
                            channel_open = false;
                            None
                        }
                    },
                    _ = sweep.tick() => crate::incident::claim_next(&spool, &claimer),
                };
                let Some(incident) = incident else {
                    continue;
                };
                handle_triage_incident(
                    &incident,
                    &config,
                    &adapter,
                    &router,
                    &state,
                    state_path.as_deref(),
                    &spool,
                    &claimer,
                )
                .await;
            }
        });
    }

    async fn report_session_event(&self, thread_id: u64, event_type: &str) {
        let Some(reporter) = &self.admin_reporter else {
            return;
        };
        let task = self.task_registry.task_for_thread(thread_id);
        let title = task
            .as_ref()
            .map(|value| value.title.as_str())
            .unwrap_or("Discord session");
        let workspace = task
            .as_ref()
            .map(|value| value.workspace_alias.as_str())
            .unwrap_or("");
        if let Err(error) = reporter
            .report(thread_id, event_type, title, workspace)
            .await
        {
            tracing::warn!(%error, thread_id, event_type, "failed to report explicit session event");
        }
    }

    pub(crate) fn discord_adapter(&self, ctx: &Context) -> Arc<dyn ChatAdapter> {
        self.adapter
            .get_or_init(|| {
                Arc::new(
                    DiscordAdapter::with_task_ui(
                        ctx.http.clone(),
                        self.task_registry.clone(),
                        self.project_registry.clone(),
                        self.admin_reporter.clone(),
                    )
                    .with_incidents(self.router.incidents().cloned()),
                )
            })
            .clone()
    }

    fn effective_allowed_channels(&self) -> HashSet<u64> {
        let mut channels = self.allowed_channels.clone();
        let aliases = self.router.workspace_aliases();
        channels.extend(
            self.project_registry
                .all()
                .into_iter()
                .filter(|binding| aliases.contains_key(&binding.workspace_alias))
                .map(|binding| binding.channel_id),
        );
        channels
    }

    /// Check if the bot has participated in a Discord thread, and whether
    /// other bots have also posted in it.
    /// Returns `(involved, other_bot_present)`.
    /// Fail-closed: returns `(false, false)` on API error.
    /// Caches positive results only (both participation and multi-bot status are irreversible).
    async fn bot_participated_in_thread(
        &self,
        http: &Http,
        channel_id: ChannelId,
        bot_id: UserId,
    ) -> (bool, bool) {
        let key = channel_id.to_string();

        // Check positive caches
        let cached_involved = {
            let cache = self.participated_threads.lock().await;
            cache
                .get(&key)
                .is_some_and(|ts| ts.elapsed() < self.session_ttl)
        };
        let cached_multibot = {
            let cache = self.multibot_threads.lock().await;
            cache
                .get(&key)
                .is_some_and(|ts| ts.elapsed() < self.session_ttl)
        } || self.multibot_cache.is_multibot(&key);

        // Both cached → skip fetch entirely
        // With early detection from msg.author, multibot_threads is populated
        // eagerly — no need to fetch just to check for other bots.
        if cached_involved {
            return (true, cached_multibot);
        }

        // Fetch recent messages
        let messages = match channel_id
            .messages(http, serenity::builder::GetMessages::new().limit(200))
            .await
        {
            Ok(msgs) => msgs,
            Err(e) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    error = %e,
                    "failed to fetch thread messages for participation check, rejecting (fail-closed)"
                );
                return (false, false);
            }
        };

        let involved = cached_involved || messages.iter().any(|m| m.author.id == bot_id);
        // other_bot_present relies solely on early detection + disk cache;
        // no longer scanned from fetched messages (200-msg window was unreliable).
        let other_bot_present = cached_multibot;

        if involved && !cached_involved {
            let mut cache = self.participated_threads.lock().await;
            cache.insert(key.clone(), tokio::time::Instant::now());

            // Evict if over capacity
            if cache.len() > PARTICIPATION_CACHE_MAX {
                cache.retain(|_, ts| ts.elapsed() < self.session_ttl);
                if cache.len() > PARTICIPATION_CACHE_MAX {
                    let mut entries: Vec<_> = cache.iter().map(|(k, v)| (k.clone(), *v)).collect();
                    entries.sort_by_key(|(_, ts)| *ts);
                    let evict_count = entries.len() / 2;
                    for (k, _) in entries.into_iter().take(evict_count) {
                        cache.remove(&k);
                    }
                }
            }
        }

        (involved, other_bot_present)
    }

    /// Buffer one message for ambient observation.
    ///
    /// Both ambient routes — the early one for bot messages that bypasses
    /// Discord-level bot gating, and the later one for humans and bot
    /// @mentions — need exactly this payload, so it is built once here.
    ///
    /// Returns `true` when something was actually buffered. A message with no
    /// text and no attachments has nothing to observe; either way the caller
    /// stops afterwards, since an ambient-routed message is never dispatched.
    async fn submit_ambient(
        &self,
        ambient: &crate::ambient::AmbientDispatcher,
        adapter: &Arc<dyn ChatAdapter>,
        msg: &Message,
        bot_id: UserId,
        channel_id: u64,
    ) -> bool {
        let prompt = resolve_mentions(&msg.content, bot_id, &self.allowed_role_ids);
        if prompt.is_empty() && msg.attachments.is_empty() {
            return false;
        }

        let display_name = msg
            .member
            .as_ref()
            .and_then(|m| m.nick.as_ref())
            .or(msg.author.global_name.as_ref())
            .unwrap_or(&msg.author.name);

        let channel_ref = ChannelRef {
            platform: "discord".into(),
            channel_id: channel_id.to_string(),
            thread_id: None,
            parent_id: None,
            origin_event_id: None,
        };

        let ambient_msg = crate::ambient::AmbientMessage {
            sender_name: display_name.to_owned(),
            sender_id: msg.author.id.to_string(),
            prompt,
            extra_blocks: Vec::new(), // Skip attachments for ambient v1
            arrived_at: std::time::Instant::now(),
        };

        let target = Arc::clone(&self.router) as Arc<dyn DispatchTarget>;
        ambient
            .submit(
                &channel_id.to_string(),
                channel_ref,
                adapter.clone(),
                target,
                ambient_msg,
            )
            .await;
        true
    }

    /// Whether a bot-authored message is admitted to normal dispatch.
    ///
    /// Bot message gating (from upstream #321). Bot messages in ambient
    /// contexts are routed before this and never reach it, unless they
    /// @mention this bot.
    async fn admits_bot_message(
        &self,
        ctx: &Context,
        msg: &Message,
        bot_id: serenity::model::id::UserId,
        is_mentioned: bool,
    ) -> bool {
        if !msg.author.bot {
            return true;
        }

        // Trusted bot admission override: when a bot listed in `trusted_bot_ids`
        // explicitly @mentions this bot, bypass the entire `allow_bot_messages`
        // mode check. This treats the trusted bot's @mention identically to a
        // human @mention — the bot becomes involved in the thread and the message
        // is dispatched regardless of the `allow_bot_messages` setting.
        //
        // Rationale: `trusted_bot_ids` expresses admin-level trust. A trusted bot
        // that @mentions this bot is performing a deliberate handoff/coordination
        // action, equivalent to a human pulling the bot into a conversation.
        //
        // Safety: requires both (1) explicit @mention AND (2) sender in
        // trusted_bot_ids. Messages from trusted bots without @mention still
        // follow normal gating. Empty trusted_bot_ids (default) disables this
        // entirely — no behavioral change for existing deployments.
        let trusted_mention =
            is_trusted_bot_mention(is_mentioned, &self.trusted_bot_ids, msg.author.id.get());

        if !trusted_mention {
            match self.allow_bot_messages {
                AllowBots::Off => return false,
                AllowBots::Mentions => {
                    if !is_mentioned {
                        return false;
                    }
                }
                AllowBots::All => {
                    let cap = MAX_CONSECUTIVE_BOT_TURNS as usize;
                    let limit = std::cmp::min(MAX_CONSECUTIVE_BOT_TURNS, 100) as u8;
                    let history = ctx
                        .cache
                        .channel_messages(msg.channel_id)
                        .map(|msgs| {
                            let mut recent: Vec<_> = msgs
                                .iter()
                                .filter(|(mid, _)| **mid < msg.id)
                                .map(|(_, m)| m.clone())
                                .collect();
                            recent.sort_unstable_by_key(|m| std::cmp::Reverse(m.id));
                            recent.truncate(cap);
                            recent
                        })
                        .filter(|msgs| !msgs.is_empty());

                    let recent = if let Some(cached) = history {
                        cached
                    } else {
                        match msg
                            .channel_id
                            .messages(
                                &ctx.http,
                                serenity::builder::GetMessages::new()
                                    .before(msg.id)
                                    .limit(limit),
                            )
                            .await
                        {
                            Ok(msgs) => msgs,
                            Err(e) => {
                                tracing::warn!(channel_id = %msg.channel_id, error = %e, "failed to fetch history for bot turn cap, rejecting (fail-closed)");
                                return false;
                            }
                        }
                    };

                    let consecutive_bot = recent
                        .iter()
                        .take_while(|m| m.author.bot && m.author.id != bot_id)
                        .count();
                    if consecutive_bot >= cap {
                        tracing::warn!(channel_id = %msg.channel_id, cap, "bot turn cap reached, ignoring");
                        return false;
                    }
                }
            }

            if !self.trusted_bot_ids.is_empty()
                && !self.trusted_bot_ids.contains(&msg.author.id.get())
            {
                tracing::debug!(bot_id = %msg.author.id, "bot not in trusted_bot_ids, ignoring");
                return false;
            }
        }
        true
    }

    /// Where this message sits: thread, DM, or plain channel.
    ///
    /// Resolved from a single `to_channel()` call and computed before bot
    /// gating so an ambient context can be recognised first — bot messages
    /// bound for ambient must bypass discord-level bot gating (#1197).
    async fn message_channel_context(
        &self,
        ctx: &Context,
        msg: &Message,
        bot_id: serenity::model::id::UserId,
        effective_allowed_channels: &HashSet<u64>,
        in_allowed_channel: bool,
    ) -> MessageChannelContext {
        match msg.channel_id.to_channel(&ctx.http).await {
            Ok(serenity::model::channel::Channel::Guild(gc)) => {
                let parent = gc.parent_id.map(|id| id.get().to_string());
                let has_thread_metadata = gc.thread_metadata.is_some();
                let parent_u64 = gc.parent_id.map(|id| id.get());
                let result = detect_thread(
                    has_thread_metadata,
                    parent_u64,
                    gc.owner_id.map(|id| id.get()),
                    bot_id.get(),
                    &effective_allowed_channels,
                    self.allow_all_channels,
                    in_allowed_channel,
                );
                tracing::debug!(
                    channel_id = %msg.channel_id,
                    parent_id = ?gc.parent_id,
                    owner_id = ?gc.owner_id,
                    has_thread_metadata,
                    in_thread = result.0,
                    bot_owns = ?result.1,
                    "thread check"
                );
                MessageChannelContext {
                    in_thread: result.0,
                    bot_owns_thread: result.1.unwrap_or(false),
                    thread_parent_id: if has_thread_metadata { parent } else { None },
                    is_dm: false,
                    is_structural_thread: has_thread_metadata,
                    structural_parent_id: if has_thread_metadata {
                        parent_u64
                    } else {
                        None
                    },
                }
            }
            Ok(serenity::model::channel::Channel::Private(_)) => {
                tracing::debug!(channel_id = %msg.channel_id, "DM channel");
                MessageChannelContext {
                    in_thread: false,
                    bot_owns_thread: false,
                    thread_parent_id: None,
                    is_dm: true,
                    is_structural_thread: false,
                    structural_parent_id: None,
                }
            }
            Ok(other) => {
                tracing::debug!(channel_id = %msg.channel_id, kind = ?other, "not a guild thread");
                MessageChannelContext {
                    in_thread: false,
                    bot_owns_thread: false,
                    thread_parent_id: None,
                    is_dm: false,
                    is_structural_thread: false,
                    structural_parent_id: None,
                }
            }
            Err(e) => {
                tracing::debug!(channel_id = %msg.channel_id, error = %e, "to_channel failed");
                MessageChannelContext {
                    in_thread: false,
                    bot_owns_thread: false,
                    thread_parent_id: None,
                    is_dm: false,
                    is_structural_thread: false,
                    structural_parent_id: None,
                }
            }
        }
    }

    /// Count this message toward the thread's bot-turn limit, warning once
    /// when a limit is crossed.
    ///
    /// Runs before the self-check so *all* bot messages count, including this
    /// bot's own: `soft_limit = 20` means 20 bot messages in the thread, about
    /// ten each in a two-bot ping-pong. (#483)
    async fn count_bot_turn(
        &self,
        ctx: &Context,
        msg: &Message,
        bot_id: serenity::model::id::UserId,
        effective_allowed_channels: &HashSet<u64>,
    ) {
        let thread_key = msg.channel_id.to_string();
        let mut tracker = self.bot_turns.lock().await;
        if msg.author.bot {
            match tracker.classify_bot_message(&thread_key) {
                TurnAction::Continue => {}
                TurnAction::SilentStop => return,
                TurnAction::WarnAndStop {
                    severity,
                    turns,
                    user_message,
                } => {
                    match severity {
                        TurnSeverity::Hard => tracing::warn!(
                            channel_id = %msg.channel_id,
                            turns,
                            "hard bot turn limit reached",
                        ),
                        TurnSeverity::Soft => tracing::info!(
                            channel_id = %msg.channel_id,
                            turns,
                            max = self.max_bot_turns,
                            "soft bot turn limit reached",
                        ),
                    }
                    // Only post the warning if this bot is allowed in the channel/thread.
                    // Bot turn counting intentionally runs before channel gating so ALL
                    // bot messages are counted, but the *warning message* must respect
                    // channel permissions — otherwise bots that never participated in a
                    // thread will spam it with warnings.
                    //
                    // Must match the full thread allowlist semantics: a thread is allowed
                    // if its own channel_id OR its parent_id is in allowed_channels.
                    let ch = msg.channel_id.get();
                    let in_allowed_channel = effective_allowed_channels.contains(&ch);
                    let mut allowed_here = self.allow_all_channels || in_allowed_channel;
                    if !allowed_here {
                        // Reuse detect_thread() for thread allowlist semantics.
                        // Only called on the WarnAndStop path (once per soft/hard
                        // limit hit), not on every bot message.
                        if let Ok(serenity::model::channel::Channel::Guild(gc)) =
                            msg.channel_id.to_channel(&ctx.http).await
                        {
                            let (in_thread, _) = detect_thread(
                                gc.thread_metadata.is_some(),
                                gc.parent_id.map(|id| id.get()),
                                gc.owner_id.map(|id| id.get()),
                                bot_id.get(),
                                &effective_allowed_channels,
                                self.allow_all_channels,
                                in_allowed_channel,
                            );
                            if in_thread {
                                allowed_here = true;
                            }
                        }
                    }
                    if msg.author.id != bot_id && allowed_here {
                        // Only warn if this bot actually participated in the
                        // thread — prevents uninvolved bots from spamming
                        // warnings in shared channels. (#727)
                        // Second value is `is_multibot`; not needed here.
                        let (participated, _) = self
                            .bot_participated_in_thread(&ctx.http, msg.channel_id, bot_id)
                            .await;
                        if participated {
                            // Dedup: skip if another bot already posted the same
                            // warning in this thread. Prevents N duplicate warnings
                            // when N bot processes each hit the soft limit. (#530)
                            let recent = msg
                                .channel_id
                                .messages(
                                    &ctx.http,
                                    serenity::builder::GetMessages::new().limit(10),
                                )
                                .await
                                .unwrap_or_default();
                            let pairs: Vec<(bool, &str)> = recent
                                .iter()
                                .map(|m| (m.author.bot, m.content.as_str()))
                                .collect();
                            let already_warned = turn_limit_warning_present(&pairs);
                            if !already_warned {
                                let _ = msg.channel_id.say(&ctx.http, &user_message).await;
                            }
                        }
                    }
                    return;
                }
            }
        } else if matches!(msg.kind, MessageType::Regular | MessageType::InlineReply)
            && !msg.content.is_empty()
        {
            tracker.on_human_message(&thread_key);
        }
    }

    /// Turn one message's attachments into extra content blocks.
    ///
    /// Audio goes to STT, text is inlined under a size cap, images are encoded
    /// or uploaded to the filestore, and video becomes a URL the agent fetches
    /// itself. Images that could not be read come back named, so the caller can
    /// tell the user which ones were dropped.
    async fn collect_attachment_blocks(
        &self,
        msg: &Message,
        adapter: &Arc<dyn ChatAdapter>,
    ) -> MessageAttachments {
        let mut extra_blocks = Vec::new();
        let mut echo_entries: Vec<crate::stt::EchoEntry> = Vec::new();
        let mut failed_image_files: Vec<String> = Vec::new();
        let mut text_file_bytes: u64 = 0;
        let mut text_file_count: u32 = 0;
        const TEXT_TOTAL_CAP: u64 = 1024 * 1024; // 1 MB total for all text file attachments
        const TEXT_FILE_COUNT_CAP: u32 = 5;

        for attachment in &msg.attachments {
            let mime = attachment.content_type.as_deref().unwrap_or("");
            if media::is_audio_mime(mime) {
                if self.stt_config.enabled {
                    let mime_clean = mime.split(';').next().unwrap_or(mime).trim();
                    match media::download_and_transcribe(
                        &attachment.url,
                        &attachment.filename,
                        mime_clean,
                        u64::from(attachment.size),
                        &self.stt_config,
                        None,
                    )
                    .await
                    {
                        Some(transcript) => {
                            debug!(filename = %attachment.filename, chars = transcript.len(), "voice transcript injected");
                            extra_blocks.insert(
                                0,
                                ContentBlock::Text {
                                    text: format!("[Voice message transcript]: {transcript}"),
                                },
                            );
                            echo_entries.push(crate::stt::EchoEntry::Success(transcript));
                        }
                        None => {
                            warn!(filename = %attachment.filename, "STT failed for voice attachment");
                            echo_entries.push(crate::stt::EchoEntry::Failed);
                        }
                    }
                } else {
                    tracing::warn!(filename = %attachment.filename, "skipping audio attachment (STT disabled)");
                    let msg_ref = discord_msg_ref(&msg);
                    let _ = adapter.add_reaction(&msg_ref, "🎤").await;
                }
            } else if attachment.filename.to_ascii_lowercase().ends_with(".epub") {
                debug!(url = %attachment.url, filename = %attachment.filename, "adding EPUB attachment metadata");
                extra_blocks.push(epub_attachment_block(
                    &attachment.filename,
                    attachment.content_type.as_deref(),
                    u64::from(attachment.size),
                    &attachment.url,
                ));
            } else if media::is_text_file(&attachment.filename, attachment.content_type.as_deref())
            {
                if text_file_count >= TEXT_FILE_COUNT_CAP {
                    tracing::warn!(filename = %attachment.filename, count = text_file_count, "text file count cap reached, skipping");
                    continue;
                }
                // Pre-check with Discord-reported size (fast path, avoids unnecessary download).
                // Running total uses actual downloaded bytes for accurate accounting.
                // When filestore is configured, skip the cap for files > 512KB (they'll
                // be uploaded to S3, not inlined).
                let attachment_size = u64::from(attachment.size);
                #[cfg(feature = "filestore")]
                let skip_cap =
                    self.filestore.is_some() && attachment_size > crate::media::TEXT_INLINE_LIMIT;
                #[cfg(not(feature = "filestore"))]
                let skip_cap = false;
                if !skip_cap && text_file_bytes + attachment_size > TEXT_TOTAL_CAP {
                    tracing::warn!(filename = %attachment.filename, total = text_file_bytes, "text attachments total exceeds 1MB cap, skipping remaining");
                    continue;
                }
                #[cfg(feature = "filestore")]
                let text_file_result = media::download_and_read_text_file(
                    &attachment.url,
                    &attachment.filename,
                    attachment_size,
                    None,
                    self.filestore.as_deref(),
                )
                .await;
                #[cfg(not(feature = "filestore"))]
                let text_file_result = media::download_and_read_text_file(
                    &attachment.url,
                    &attachment.filename,
                    attachment_size,
                    None,
                )
                .await;
                if let Some((block, actual_bytes)) = text_file_result {
                    text_file_bytes += actual_bytes;
                    text_file_count += 1;
                    debug!(filename = %attachment.filename, "adding text file attachment");
                    extra_blocks.push(block);
                }
            } else {
                match media::download_and_encode_image(
                    &attachment.url,
                    attachment.content_type.as_deref(),
                    &attachment.filename,
                    u64::from(attachment.size),
                    None,
                )
                .await
                {
                    Ok(block) => {
                        debug!(url = %attachment.url, filename = %attachment.filename, "adding image attachment");
                        extra_blocks.push(block);
                        extra_blocks.push(ContentBlock::Text {
                            text: format!(
                                "[Image attachment]\nfilename: {}\ncontent_type: {}\nsize_bytes: {}\nurl: {} (expires ~24h)",
                                attachment.filename,
                                attachment.content_type.as_deref().unwrap_or("unknown"),
                                attachment.size,
                                attachment.url,
                            ),
                        });
                    }
                    Err(media::MediaFetchError::NotAnImage) => {
                        if media::is_video_file(
                            &attachment.filename,
                            attachment.content_type.as_deref(),
                        ) {
                            debug!(url = %attachment.url, filename = %attachment.filename, "adding video attachment link");
                            extra_blocks.push(video_attachment_block(
                                &attachment.filename,
                                attachment.content_type.as_deref(),
                                u64::from(attachment.size),
                                &attachment.url,
                            ));
                        }
                        // For all other unsupported formats (PDF, ZIP, binary, etc.):
                        // upload to filestore if available so the agent gets a presigned URL.
                        #[cfg(feature = "filestore")]
                        if !media::is_video_file(
                            &attachment.filename,
                            attachment.content_type.as_deref(),
                        ) {
                            if let Some(ref fs) = self.filestore {
                                if let Some((block, _)) = media::download_and_upload_any_file(
                                    &attachment.url,
                                    &attachment.filename,
                                    u64::from(attachment.size),
                                    attachment.content_type.as_deref(),
                                    None,
                                    fs,
                                )
                                .await
                                {
                                    extra_blocks.push(block);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            url = %attachment.url,
                            filename = %attachment.filename,
                            error = %e,
                            "image attachment failed"
                        );
                        failed_image_files.push(attachment.filename.clone());
                    }
                }
            }
        }

        MessageAttachments {
            extra_blocks,
            echo_entries,
            failed_image_files,
        }
    }
}

/// What [`Handler::collect_attachment_blocks`] pulled out of one message.
struct MessageAttachments {
    extra_blocks: Vec<ContentBlock>,
    echo_entries: Vec<crate::stt::EchoEntry>,
    failed_image_files: Vec<String>,
}

/// The channel-shaped facts about one incoming message.
///
/// Named rather than a six-wide tuple: every field is a `bool` or an
/// `Option<..>`, so positional destructuring silently tolerates a swap.
struct MessageChannelContext {
    in_thread: bool,
    bot_owns_thread: bool,
    thread_parent_id: Option<String>,
    is_dm: bool,
    is_structural_thread: bool,
    structural_parent_id: Option<u64>,
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn message(&self, ctx: Context, msg: Message) {
        let bot_id = ctx.cache.current_user().id;
        let effective_allowed_channels = self.effective_allowed_channels();

        // Early multibot detection: cache that another bot is present.
        // Runs before self-check and bot gating so we always detect other bots. (#481)
        if msg.author.bot && msg.author.id != bot_id {
            let key = msg.channel_id.to_string();
            {
                let mut cache = self.multibot_threads.lock().await;
                cache
                    .entry(key.clone())
                    .or_insert_with(tokio::time::Instant::now);
            }
            // Persist to disk — multibot is irreversible
            self.multibot_cache.mark_multibot(&key).await;
        }

        self.count_bot_turn(&ctx, &msg, bot_id, &effective_allowed_channels)
            .await;

        // Ignore own messages (after counting toward bot turns above)
        if msg.author.id == bot_id {
            return;
        }

        if agent_presentation().knowledge_ui_enabled && !msg.author.bot {
            remember_knowledge_capture_owner(msg.channel_id.get(), msg.author.id.get());
        }

        let adapter = self.discord_adapter(&ctx);

        let channel_id = msg.channel_id.get();
        let in_allowed_channel =
            self.allow_all_channels || effective_allowed_channels.contains(&channel_id);

        let is_mentioned = msg.mentions_user_id(bot_id)
            || msg.content.contains(&format!("<@{}>", bot_id))
            || (!self.allowed_role_ids.is_empty()
                && msg
                    .mention_roles
                    .iter()
                    .any(|r| self.allowed_role_ids.contains(&r.get())));

        // Early-gating optimization for bot messages to avoid unnecessary
        // async/HTTP thread detection calls when ambient mode is inactive and
        // the bot would gate it out anyway. (#1197 regression safety)
        if msg.author.bot && !is_mentioned && self.ambient.is_none() {
            match self.allow_bot_messages {
                AllowBots::Off | AllowBots::Mentions => return,
                AllowBots::All => {} // fall through — still needs thread detection for normal dispatch
            }
        }

        // Thread detection: single to_channel() call for both allowed and
        // non-allowed channels. Moved before bot gating so ambient context
        // can be resolved early — bot messages in ambient contexts must bypass
        // discord-level bot gating (#1197).
        let MessageChannelContext {
            in_thread,
            bot_owns_thread,
            thread_parent_id,
            is_dm,
            is_structural_thread,
            structural_parent_id,
        } = self
            .message_channel_context(
                &ctx,
                &msg,
                bot_id,
                &effective_allowed_channels,
                in_allowed_channel,
            )
            .await;

        // Check if message is in an ambient context (resolved early so bot
        // messages destined for ambient can bypass discord-level bot gating).
        let in_ambient_context = self.ambient.as_ref().is_some_and(|ambient| {
            ambient.should_buffer(
                channel_id,
                is_structural_thread,
                bot_owns_thread,
                structural_parent_id,
            )
        });
        // Managed project channels are dedicated bot entrypoints: a human's
        // top-level message starts a task without requiring an @mention. Once
        // the task moves into a thread, the normal involved-thread rules apply.
        let implicit_project_prompt = !msg.author.bot
            && !is_structural_thread
            && self.project_registry.contains_channel(channel_id);

        // --- Ambient early-route for bot messages ---
        // Bot messages in an ambient context that do NOT @mention this bot are
        // routed directly to the ambient buffer, bypassing discord-level bot
        // gating entirely. Ambient mode is passive observation — the bot gating
        // logic (allow_bot_messages mode, trusted_bot_ids) only applies to
        // messages that would trigger an active response. (#1197)
        //
        // @mention from a bot in ambient context → discard buffer + fall through
        // to normal bot gating + dispatch (same as before).
        if msg.author.bot && in_ambient_context && !is_mentioned {
            if let Some(ambient) = self.ambient.as_ref() {
                if !ambient.allow_bot_messages() {
                    debug!(channel_id = %msg.channel_id, bot_id = %msg.author.id, "ambient early-route: bot msg rejected (allow_bot_messages=false)");
                } else if self
                    .submit_ambient(ambient, &adapter, &msg, bot_id, channel_id)
                    .await
                {
                    debug!(channel_id = %msg.channel_id, bot_id = %msg.author.id, "ambient early-route: bot msg buffered");
                }
            }
            return;
        }

        // Bot messages in ambient contexts are handled above and never reach
        // here unless they @mention this bot.
        if !self
            .admits_bot_message(&ctx, &msg, bot_id, is_mentioned)
            .await
        {
            return;
        }

        // DM gating: allow_dm must be true, otherwise reject
        if is_dm && !self.allow_dm {
            tracing::debug!(channel_id = %msg.channel_id, "DM rejected (allow_dm=false)");
            return;
        }

        if !is_dm && !in_allowed_channel && !in_thread && !in_ambient_context {
            return;
        }

        // --- Ambient Mode routing ---
        // Route to ambient when the message belongs to an ambient context:
        //  - a top-level message directly in an ambient channel, or
        //  - a message in a thread under an ambient channel (including
        //    bot-owned threads — the bot passively observes all threads).
        // @mention in an ambient context → discard buffer + normal dispatch.
        // NOTE: Bot messages without @mention are already handled by the
        // early-route above; this block handles human messages and bot @mentions.
        if in_ambient_context {
            let ambient = self.ambient.as_ref().unwrap();
            if !is_dm {
                if is_mentioned {
                    // Discard ambient buffer — mention takes priority.
                    ambient.discard_buffer(&channel_id.to_string()).await;
                    // Fall through to normal dispatch below.
                } else {
                    // Route to ambient buffer (not normal dispatch).
                    // Bot messages only if allow_bot_messages is true for ambient.
                    if msg.author.bot && !ambient.allow_bot_messages() {
                        return;
                    }
                    self.submit_ambient(ambient, &adapter, &msg, bot_id, channel_id)
                        .await;
                    return;
                }
            }
        }

        // User message gating (mirrors Slack's AllowUsers logic).
        // Mentions: always require @mention, even in bot's own threads.
        // Involved (default): skip @mention if the bot owns the thread
        //   (Option A) OR has previously posted in it (Option B).
        // MultibotMentions: same as Involved, but if other bots are also
        //   in the thread, require @mention to avoid all bots responding.
        // DMs are treated as implicit @mention (mirrors Slack behavior).
        if !is_mentioned && !is_dm && !implicit_project_prompt {
            // Resolving involvement can cost an HTTP fetch, so only pay for it
            // where the answer can change the outcome: `Mentions` never consults
            // it, outside a thread there is nothing to be involved in, and owning
            // the thread already implies involvement. `MultibotMentions` still
            // fetches in the owned case — not for involvement, but because it is
            // the only way to learn whether another bot is present.
            let (involved, other_bot_present) = match self.allow_user_messages {
                AllowUsers::Mentions => (false, false),
                _ if !in_thread => (false, false),
                AllowUsers::Involved if bot_owns_thread => (true, false),
                AllowUsers::MultibotMentions if bot_owns_thread => {
                    let (_, other_bot) = self
                        .bot_participated_in_thread(&ctx.http, msg.channel_id, bot_id)
                        .await;
                    (true, other_bot)
                }
                _ => {
                    self.bot_participated_in_thread(&ctx.http, msg.channel_id, bot_id)
                        .await
                }
            };
            if !should_process_user_message(
                self.allow_user_messages,
                is_mentioned,
                in_thread,
                involved,
                other_bot_present,
            ) {
                tracing::debug!(
                    channel_id = %msg.channel_id,
                    mode = ?self.allow_user_messages,
                    in_thread,
                    involved,
                    other_bot_present,
                    "user message gated out"
                );
                return;
            }
        }

        if is_denied_user(
            msg.author.bot,
            self.allow_all_users,
            &self.allowed_users,
            msg.author.id.get(),
        ) {
            tracing::info!(user_id = %msg.author.id, "denied user, ignoring");
            let msg_ref = discord_msg_ref(&msg);
            let _ = adapter.add_reaction(&msg_ref, "🚫").await;
            return;
        }

        let prompt = resolve_mentions(&msg.content, bot_id, &self.allowed_role_ids);

        // No text and no attachments → skip
        if prompt.is_empty() && msg.attachments.is_empty() {
            return;
        }

        let display_name = msg
            .member
            .as_ref()
            .and_then(|m| m.nick.as_ref())
            .or(msg.author.global_name.as_ref())
            .unwrap_or(&msg.author.name);
        let sender = build_sender_context(
            &msg.author.id.to_string(),
            &msg.author.name,
            display_name,
            &msg.channel_id.to_string(),
            thread_parent_id.as_deref(),
            msg.author.bot,
            &msg.timestamp.to_rfc3339().unwrap_or_default(),
            &msg.id.to_string(),
            &bot_id.to_string(),
        );

        // Build extra content blocks from attachments (audio -> STT, text -> inline,
        // image -> encode, video -> URL for agent-side inspection).
        let MessageAttachments {
            extra_blocks,
            echo_entries,
            failed_image_files,
        } = self.collect_attachment_blocks(&msg, &adapter).await;

        tracing::debug!(
            num_extra_blocks = extra_blocks.len(),
            num_attachments = msg.attachments.len(),
            in_thread,
            "processing"
        );

        let thread_channel = if should_skip_thread_creation(in_thread, is_dm) {
            // DMs use the DM channel directly (no threads in DMs).
            ChannelRef {
                platform: "discord".into(),
                channel_id: msg.channel_id.get().to_string(),
                thread_id: None,
                parent_id: thread_parent_id.clone(),
                origin_event_id: None,
            }
        } else {
            match get_or_create_thread(&ctx, &adapter, &msg, &prompt).await {
                Ok(ch) => ch,
                Err(e) => {
                    error!("failed to create thread: {e}");
                    return;
                }
            }
        };

        if let Some(project_channel_id) = thread_channel
            .parent_id
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
        {
            if let Some(binding) = self
                .project_registry
                .binding_for_channel(project_channel_id)
            {
                let task_title = format::shorten_thread_name(&prompt);
                if let Err(error) = self
                    .ensure_task(
                        &ctx,
                        &binding,
                        thread_channel
                            .channel_id
                            .parse::<u64>()
                            .unwrap_or(msg.channel_id.get()),
                        &task_title,
                        msg.author.id.get(),
                    )
                    .await
                {
                    tracing::warn!(%error, channel_id = %thread_channel.channel_id, "failed to register Discord task");
                }
            }
        }
        if !prompt.trim().is_empty() {
            if let Ok(thread_id) = thread_channel.channel_id.parse::<u64>() {
                if self.task_registry.task_for_thread(thread_id).is_some() {
                    if let Err(error) = self.task_registry.record_prompt(thread_id, &prompt) {
                        tracing::warn!(%error, thread_id, "failed to save retryable Discord prompt");
                    }
                }
            }
        }

        // Notify user if any images couldn't be processed.
        if !failed_image_files.is_empty() {
            let file_list = failed_image_files
                .iter()
                .map(|n| format!("`{}`", n.replace('`', "'")))
                .collect::<Vec<_>>()
                .join(", ");
            let warn_msg = format!(
                ":warning: I couldn't process the image(s) you shared ({}). \
                 The files may be inaccessible or in an unsupported format (PNG/JPEG/GIF/WebP only).",
                file_list
            );
            if let Err(e) = adapter.send_message(&thread_channel, &warn_msg).await {
                tracing::warn!(error = %e, "failed to send image warning to user");
            }
        }

        let trigger_msg = discord_msg_ref(&msg);

        // Per-thread streaming: check if another bot is present in this thread
        let other_bot_present_flag =
            {
                let cache = self.multibot_threads.lock().await;
                cache.contains_key(&msg.channel_id.to_string())
            } || self.multibot_cache.is_multibot(&msg.channel_id.to_string());

        // Backfill thread_id: when OAB just created a new thread, the sender
        // was built before the thread existed. Patch it so the agent sees
        // thread_id on the very first turn.
        let mut sender = sender;
        if sender.thread_id.is_none() && thread_channel.parent_id.is_some() {
            sender.thread_id = Some(thread_channel.channel_id.clone());
        }

        let dispatcher = self.dispatcher.clone();
        let stt_cfg = self.stt_config.clone();
        let gate_router = self.router.clone();

        tokio::spawn(async move {
            // Best-effort echo before the agent reply so the user can verify STT.
            crate::stt::post_echo(
                &adapter,
                &thread_channel,
                &trigger_msg,
                &echo_entries,
                &stt_cfg,
            )
            .await;

            let sender_id = sender.sender_id.clone();
            let sender_name = sender.sender_name.clone();

            // Shared ingress trust gate (L3 identity). Redundant-but-matching with
            // Discord's own user check that already ran pre-dispatch, so it cannot
            // deny anything already admitted (non-regressive). L2 (channel/thread/DM)
            // stays in the adapter for Discord — its registry entry is L2-open.
            //
            // Bots are skipped here: Discord's `is_denied_user` has a `!is_bot`
            // bypass (bot admission is handled separately by allow_bot_messages +
            // trusted_bot_ids), and the shared L3 gate is human-identity only.
            // Running it on bots would wrongly drop trusted bot-to-bot messages
            // when allow_all_users=false (multi-agent). See PR #1270 review F1.
            // Phase 1c makes this authoritative and removes the scattered check.
            if l3_gate_applies(sender.is_bot) {
                let decision = gate_router.gate_incoming(
                    "discord",
                    &thread_channel.channel_id,
                    is_dm,
                    &sender_id,
                );
                if !decision.is_allowed() {
                    tracing::info!(
                        sender = %sender_id,
                        channel = %thread_channel.channel_id,
                        ?decision,
                        "discord message denied by trust gate"
                    );
                    return;
                }
            }
            let sender_json = serde_json::to_string(&sender).unwrap();
            let thread_key = dispatcher.key("discord", &thread_channel.channel_id, &sender_id);
            let estimated_tokens = crate::dispatch::estimate_tokens(&prompt, &extra_blocks);
            let buf_msg = crate::dispatch::BufferedMessage {
                sender_json,
                sender_name,
                prompt,
                extra_blocks,
                trigger_msg,
                arrived_at: std::time::Instant::now(),
                estimated_tokens,
                other_bot_present: other_bot_present_flag,
                recipient: None, // Slack-only (assistant mode); N/A for Discord
            };
            let _ = adapter
                .update_task_lifecycle(&thread_channel, TaskLifecycleEvent::Enqueued)
                .await;
            if let Err(e) = dispatcher
                .submit(thread_key, thread_channel.clone(), adapter.clone(), buf_msg)
                .await
            {
                let _ = adapter
                    .update_task_lifecycle(
                        &thread_channel,
                        TaskLifecycleEvent::Failed {
                            message: e.to_string(),
                        },
                    )
                    .await;
                error!("dispatcher submit error: {e}");
            }
        });
    }

    async fn reaction_add(&self, ctx: Context, reaction: Reaction) {
        let bot_id = ctx.cache.current_user().id;

        // Ignore bot's own reactions to prevent feedback loops.
        if reaction.user_id == Some(bot_id) {
            return;
        }

        // Extract unicode emoji string from the reaction.
        let emoji_str = match &reaction.emoji {
            ReactionType::Unicode(s) => s.clone(),
            _ => {
                tracing::debug!(emoji = ?reaction.emoji, "ignoring non-unicode reaction");
                return;
            }
        };

        // Look up mapping (early exit before any API calls).
        let mapping = &self.router.reactions_config().mapping;
        let prompt = match mapping.get(&emoji_str) {
            Some(text) => text.clone(),
            None => return, // emoji not mapped
        };

        let user_id = match reaction.user_id {
            Some(id) => id,
            None => return,
        };

        // Determine if reactor is a bot (from member hint or user fetch).
        let is_reactor_bot = reaction
            .member
            .as_ref()
            .map(|m| m.user.bot)
            .unwrap_or(false);

        // Bot gating: apply same allow_bot_messages policy as message().
        if is_reactor_bot {
            match self.allow_bot_messages {
                AllowBots::Off => return,
                // For reactions there is no @mention concept — treat as "not mentioned".
                AllowBots::Mentions => return,
                AllowBots::All => {
                    // When trusted_bot_ids is configured, only those bots are allowed.
                    if !self.trusted_bot_ids.is_empty()
                        && !self.trusted_bot_ids.contains(&user_id.get())
                    {
                        return;
                    }
                }
            }
        }

        let adapter = self.discord_adapter(&ctx);

        let channel_id = reaction.channel_id;
        let effective_allowed_channels = self.effective_allowed_channels();

        // AllowUsers::Mentions means reactions cannot trigger (no @mention possible).
        if self.allow_user_messages == AllowUsers::Mentions {
            return;
        }

        // --- Pre-spawn: channel/thread detection + allowlist + participation ---
        // Doing this before spawn so we have &self for bot_participated_in_thread
        // and can reject unallowed channels without any expensive API calls.

        let in_allowed_channel =
            self.allow_all_channels || effective_allowed_channels.contains(&channel_id.get());

        // F3 fix: Use detect_thread helper.
        let (thread_channel, is_thread) = match channel_id.to_channel(&ctx.http).await {
            Ok(serenity::model::channel::Channel::Guild(gc)) => {
                let has_thread_metadata = gc.thread_metadata.is_some();
                let parent = gc.parent_id.map(|p| p.get());
                let (in_allowed_thread, _bot_owns) = detect_thread(
                    has_thread_metadata,
                    parent,
                    gc.owner_id.map(|o| o.get()),
                    bot_id.get(),
                    &effective_allowed_channels,
                    self.allow_all_channels,
                    in_allowed_channel,
                );
                if has_thread_metadata {
                    if !in_allowed_thread {
                        return;
                    }
                    (
                        ChannelRef {
                            platform: "discord".into(),
                            channel_id: channel_id.get().to_string(),
                            thread_id: None,
                            parent_id: parent.map(|p| p.to_string()),
                            origin_event_id: None,
                        },
                        true,
                    )
                } else {
                    if !in_allowed_channel {
                        return;
                    }
                    (
                        ChannelRef {
                            platform: "discord".into(),
                            channel_id: channel_id.get().to_string(),
                            thread_id: None,
                            parent_id: None,
                            origin_event_id: None,
                        },
                        false,
                    )
                }
            }
            _ => return,
        };

        // F1 fix: Only call bot_participated_in_thread when the channel IS a
        // thread AND gating mode requires it. This completely avoids the
        // 200-message API fetch for non-thread channels and unallowed threads.
        let (bot_involved, other_bot_present) = if is_thread
            && matches!(
                self.allow_user_messages,
                AllowUsers::Involved | AllowUsers::MultibotMentions
            ) {
            self.bot_participated_in_thread(&ctx.http, channel_id, bot_id)
                .await
        } else {
            // For non-thread: still check multibot cache for dispatch info.
            let mb = {
                let cache = self.multibot_threads.lock().await;
                cache.contains_key(&channel_id.to_string())
            } || self.multibot_cache.is_multibot(&channel_id.to_string());
            (false, mb)
        };

        // Gating decision based on allow_user_messages mode.
        let message_author_id = reaction.message_author_id;
        let targets_this_bot = message_author_id.is_some_and(|a| a == bot_id);
        if !should_process_reaction(
            self.allow_user_messages,
            is_thread,
            bot_involved,
            other_bot_present,
            targets_this_bot,
        ) {
            return;
        }

        // --- Spawn: user resolution + is_denied_user + dispatch ---
        let message_id = reaction.message_id;
        let allow_all_users = self.allow_all_users;
        let allowed_users = self.allowed_users.clone();
        let allow_bot_messages = self.allow_bot_messages;
        let trusted_bot_ids = self.trusted_bot_ids.clone();
        let dispatcher = self.dispatcher.clone();
        let http = ctx.http.clone();

        tokio::spawn(async move {
            // F2 fix: Fetch user info first, then apply user gating with confirmed bot status.
            let (sender_name, display_name, is_bot_confirmed) = match user_id.to_user(&http).await {
                Ok(user) => {
                    let display = user.global_name.as_ref().unwrap_or(&user.name).clone();
                    (user.name.clone(), display, user.bot)
                }
                Err(_) => {
                    let fallback = user_id.to_string();
                    (fallback.clone(), fallback, is_reactor_bot)
                }
            };

            // Defense-in-depth: if to_user() reveals this is a bot but member was
            // None (rare edge case), re-apply bot gating retroactively.
            if is_bot_confirmed && !is_reactor_bot {
                match allow_bot_messages {
                    AllowBots::Off | AllowBots::Mentions => return,
                    AllowBots::All => {
                        if !trusted_bot_ids.is_empty() && !trusted_bot_ids.contains(&user_id.get())
                        {
                            return;
                        }
                    }
                }
            }

            // F2 fix: User allowlist check AFTER to_user() confirms bot status.
            if is_denied_user(
                is_bot_confirmed,
                allow_all_users,
                &allowed_users,
                user_id.get(),
            ) {
                return;
            }

            let trigger_msg = MessageRef {
                channel: ChannelRef {
                    platform: "discord".into(),
                    channel_id: channel_id.get().to_string(),
                    thread_id: None,
                    parent_id: None,
                    origin_event_id: None,
                },
                message_id: message_id.to_string(),
            };

            // F3 fix: Use build_sender_context helper.
            let sender = build_sender_context(
                &user_id.to_string(),
                &sender_name,
                &display_name,
                &channel_id.get().to_string(),
                thread_channel.parent_id.as_deref(),
                is_bot_confirmed,
                &chrono::Utc::now().to_rfc3339(),
                &message_id.to_string(),
                &bot_id.to_string(),
            );

            let sender_id = sender.sender_id.clone();
            let sender_name_clone = sender.sender_name.clone();
            let sender_json = serde_json::to_string(&sender).unwrap();
            let thread_key = dispatcher.key("discord", &thread_channel.channel_id, &sender_id);
            let estimated_tokens = crate::dispatch::estimate_tokens(&prompt, &[]);
            let buf_msg = crate::dispatch::BufferedMessage {
                sender_json,
                sender_name: sender_name_clone,
                prompt,
                extra_blocks: Vec::new(),
                trigger_msg,
                arrived_at: std::time::Instant::now(),
                estimated_tokens,
                other_bot_present,
                recipient: None,
            };

            let _ = adapter
                .update_task_lifecycle(&thread_channel, TaskLifecycleEvent::Enqueued)
                .await;
            if let Err(e) = dispatcher
                .submit(thread_key, thread_channel.clone(), adapter.clone(), buf_msg)
                .await
            {
                let _ = adapter
                    .update_task_lifecycle(
                        &thread_channel,
                        TaskLifecycleEvent::Failed {
                            message: e.to_string(),
                        },
                    )
                    .await;
                error!("reaction mapping dispatcher submit error: {e}");
            }
        });
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        info!(user = %ready.user.name, "discord bot connected");

        let commands = development_slash_commands();
        let mut commands =
            apply_knowledge_command_profile(commands, agent_presentation().knowledge_ui_enabled);
        match Command::get_global_commands(&ctx.http).await {
            Ok(existing) => commands.extend(preserved_entry_point_commands(&existing)),
            Err(e) => tracing::warn!(
                error = %e,
                "failed to read global commands; an Entry Point command may block registration"
            ),
        }

        // Register global commands only. Registering the same commands per-guild
        // makes Discord show duplicate slash commands in guild command pickers.
        if let Err(e) = Command::set_global_commands(&ctx.http, commands.clone()).await {
            tracing::warn!(error = %e, "failed to register global slash commands");
        } else {
            info!("registered global slash commands");
        }

        // One-time migration cleanup: older versions registered the same
        // slash commands per-guild, and Discord persists those server-side.
        // Keep guild command sets empty so only global commands are shown.
        for guild in &ready.guilds {
            let guild_id = guild.id;
            if let Err(e) = guild_id.set_commands(&ctx.http, Vec::new()).await {
                tracing::warn!(
                    %guild_id,
                    error = %e,
                    "failed to clear stale guild slash commands"
                );
            }
        }

        self.reconcile_project_channels(&ctx).await;
        self.start_session_inventory_reporter(ctx.http.clone());
        self.start_incident_triage_watcher(self.discord_adapter(&ctx));
        self.start_idle_session_closer(ctx.http.clone());

        // Running jobs are restored as Waiting during load. Resume one FIFO
        // worker per repository only after Discord and project routing are ready.
        for workspace_alias in self.repository_command_queue.pending_aliases() {
            self.ensure_repository_command_worker(&ctx, &workspace_alias);
        }

        // Re-schedule any pending reminders that survived a restart.
        let pending = self.reminder_store.pending().await;
        if !pending.is_empty() {
            let mut scheduled = self.scheduled_ids.lock().await;
            let mut count = 0;
            for r in pending {
                if scheduled.insert(r.id.clone()) {
                    remind::schedule_reminder(ctx.http.clone(), self.reminder_store.clone(), r);
                    count += 1;
                }
            }
            if count > 0 {
                info!(count, "re-scheduled pending reminders");
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(cmd)
                if agent_presentation().knowledge_ui_enabled
                    && cmd.data.name != "knowledge"
                    && cmd.data.name != "session" =>
            {
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個小幫手的功能都集中在 `/knowledge`。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
            }
            Interaction::Autocomplete(cmd) if cmd.data.name == "project" => {
                self.handle_project_autocomplete(&ctx, &cmd).await;
            }
            Interaction::Autocomplete(cmd) if cmd.data.name == "session" => {
                self.handle_session_autocomplete(&ctx, &cmd).await;
            }
            Interaction::Command(cmd) if cmd.data.name == "help" => {
                self.handle_help_command(&ctx, &cmd).await;
            }
            Interaction::Command(cmd) if cmd.data.name == "knowledge" => {
                self.handle_knowledge_command(&ctx, &cmd).await;
            }
            Interaction::Command(cmd) if cmd.data.name == "workspace" => {
                self.handle_workspace_command(&ctx, &cmd).await;
            }
            Interaction::Command(cmd) if cmd.data.name == "session" => {
                match cmd.data.options.first().map(|option| option.name.as_str()) {
                    Some("manage") if agent_presentation().knowledge_ui_enabled => {
                        self.handle_knowledge_sessions_command(&ctx, &cmd).await;
                    }
                    Some("model") => {
                        self.handle_config_command(&ctx, &cmd, "model", ConfigScope::Thread)
                            .await;
                    }
                    Some("model-default") => {
                        self.handle_config_command(&ctx, &cmd, "model", ConfigScope::Default)
                            .await;
                    }
                    Some("agent") => {
                        self.handle_config_command(&ctx, &cmd, "agent", ConfigScope::Thread)
                            .await;
                    }
                    Some("stop") => self.handle_cancel_command(&ctx, &cmd).await,
                    Some("stop-all") => self.handle_cancel_all_command(&ctx, &cmd).await,
                    Some("reset") => self.handle_reset_command(&ctx, &cmd).await,
                    _ => self.handle_session_command(&ctx, &cmd).await,
                }
            }
            Interaction::Command(cmd) if cmd.data.name == "project" => {
                self.handle_project_command(&ctx, &cmd).await;
            }
            Interaction::Command(cmd) if cmd.data.name == "account" => {
                match cmd.data.options.first().map(|option| option.name.as_str()) {
                    Some("auth") => self.handle_auth_command(&ctx, &cmd).await,
                    Some("usage") => self.handle_usage_command(&ctx, &cmd).await,
                    _ => {
                        let _ = cmd
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content("⚠️ 請選擇 `/account usage` 或 `/account auth`。")
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                    }
                }
            }
            Interaction::Command(cmd) if cmd.data.name == "thread" => {
                match cmd.data.options.first().map(|option| option.name.as_str()) {
                    Some("export") => self.handle_export_thread_command(&ctx, &cmd).await,
                    Some("remind") => self.handle_remind_command(&ctx, &cmd).await,
                    _ => {
                        let _ = cmd
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content("⚠️ 請選擇 `/thread export` 或 `/thread remind`。")
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                    }
                }
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_session:") => {
                self.handle_session_control(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("oab_knowledge_sessions:") =>
            {
                self.handle_knowledge_sessions_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_queue:") => {
                self.handle_queue_control(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_task:") => {
                self.handle_task_control(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("oab_knowledge_page:") =>
            {
                self.handle_knowledge_page_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_knowledge:") => {
                self.handle_knowledge_component(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("oab_admin:")
                    || comp.data.custom_id.starts_with("oab_admin_") =>
            {
                self.handle_admin_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_help:") => {
                self.handle_help_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id == "oab_help_project" => {
                self.handle_help_project_select(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_sessions:") => {
                self.handle_session_manager_component(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("oab_all_sessions:") =>
            {
                self.handle_all_sessions_component(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id == "oab_project_actions"
                    || comp.data.custom_id.starts_with("oab_project_action:") =>
            {
                self.handle_project_action_select(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id == "oab_project_commands" => {
                self.handle_project_command_select(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_repo_queue:") => {
                self.handle_repository_command_queue_control(&ctx, &comp)
                    .await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("oab_project_command:") =>
            {
                self.handle_project_command_control(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if is_audiobook_activity_component(&comp.data.custom_id) =>
            {
                self.handle_audiobook_activity_launch(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_cron:") => {
                self.handle_cron_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("oab_project:") => {
                self.handle_project_component(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id == "oab_attach_chat" => {
                self.handle_attach_chat_select(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id == "oab_recent_task" => {
                self.handle_recent_task_select(&ctx, &comp).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id == "oab_project_new" => {
                self.handle_project_new_task_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal)
                if modal
                    .data
                    .custom_id
                    .starts_with("oab_project_command_search:") =>
            {
                self.handle_project_command_book_search_modal(&ctx, &modal)
                    .await;
            }
            Interaction::Modal(modal)
                if modal
                    .data
                    .custom_id
                    .starts_with(PROJECT_COMMAND_INPUTS_MODAL_PREFIX) =>
            {
                self.handle_project_command_inputs_modal(&ctx, &modal)
                    .await;
            }
            Interaction::Modal(modal)
                if modal.data.custom_id.starts_with("oab_knowledge_modal:")
                    || modal.data.custom_id.starts_with("oab_kim:") =>
            {
                self.handle_knowledge_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id == "oab_admin_category_create" => {
                self.handle_admin_category_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id.starts_with("oab_admin_rename:") => {
                self.handle_admin_rename_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal)
                if modal
                    .data
                    .custom_id
                    .starts_with("oab_admin_channel_create:") =>
            {
                self.handle_admin_channel_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal)
                if modal.data.custom_id.starts_with("oab_project_attach:") =>
            {
                self.handle_project_attach_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id.starts_with("oab_task_prompt:") => {
                self.handle_task_prompt_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id.starts_with("oab_queue_edit:") => {
                self.handle_queue_edit_modal(&ctx, &modal).await;
            }
            Interaction::Modal(modal) if modal.data.custom_id.starts_with("oab_queue_replace:") => {
                self.handle_queue_replace_modal(&ctx, &modal).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("acp_config_")
                    || comp.data.custom_id.starts_with("acp_cfgdef_") =>
            {
                self.handle_config_select(&ctx, &comp).await;
            }
            Interaction::Component(comp)
                if comp.data.custom_id.starts_with("acp_pg:")
                    || comp.data.custom_id.starts_with("acp_pgdef:") =>
            {
                self.handle_pagination(&ctx, &comp).await;
            }
            Interaction::Component(comp) if comp.data.custom_id == "oab_cfg:model" => {
                self.handle_config_open_button(&ctx, &comp, "model").await;
            }
            Interaction::Component(comp) if comp.data.custom_id.starts_with("acp_cfgrefresh:") => {
                self.handle_config_refresh_button(&ctx, &comp).await;
            }
            _ => {}
        }
    }
}

// --- Slash command & interaction handlers ---

fn project_actions_for_workspace<'a>(
    actions: &'a [DiscordProjectActionConfig],
    workspace_alias: &str,
) -> Vec<&'a DiscordProjectActionConfig> {
    let local_ids = actions
        .iter()
        .filter(|action| action.workspace_alias == workspace_alias)
        .map(|action| action.id.as_str())
        .collect::<HashSet<_>>();
    actions
        .iter()
        .filter(|action| action.workspace_alias == "*" && !local_ids.contains(action.id.as_str()))
        .chain(
            actions
                .iter()
                .filter(|action| action.workspace_alias == workspace_alias),
        )
        .collect()
}

fn project_commands_for_workspace<'a>(
    commands: &'a [DiscordProjectCommandConfig],
    workspace_alias: &str,
) -> Vec<&'a DiscordProjectCommandConfig> {
    let local_ids = commands
        .iter()
        .filter(|command| command.workspace_alias == workspace_alias)
        .map(|command| command.id.as_str())
        .collect::<HashSet<_>>();
    commands
        .iter()
        .filter(|command| {
            command.workspace_alias == "*" && !local_ids.contains(command.id.as_str())
        })
        .chain(
            commands
                .iter()
                .filter(|command| command.workspace_alias == workspace_alias),
        )
        .collect()
}

impl Handler {
    fn project_actions_for(&self, workspace_alias: &str) -> Vec<&DiscordProjectActionConfig> {
        project_actions_for_workspace(&self.project_actions, workspace_alias)
    }

    fn project_action_for(
        &self,
        workspace_alias: &str,
        id: &str,
    ) -> Option<&DiscordProjectActionConfig> {
        self.project_actions
            .iter()
            .find(|action| action.workspace_alias == workspace_alias && action.id == id)
            .or_else(|| {
                self.project_actions
                    .iter()
                    .find(|action| action.workspace_alias == "*" && action.id == id)
            })
    }

    fn project_commands_for(&self, workspace_alias: &str) -> Vec<&DiscordProjectCommandConfig> {
        project_commands_for_workspace(&self.project_commands, workspace_alias)
    }

    fn cron_views_for(&self, binding: &ProjectBinding) -> Vec<CronScheduleView> {
        cron_schedule_views(
            &self.cron_jobs,
            &self.cron_toggles,
            &self.project_actions,
            self.cron_sticky_path.as_deref(),
            &binding.workspace_alias,
            &binding.channel_id.to_string(),
        )
    }

    fn project_command_for(
        &self,
        workspace_alias: &str,
        id: &str,
    ) -> Option<&DiscordProjectCommandConfig> {
        self.project_commands
            .iter()
            .find(|command| command.workspace_alias == workspace_alias && command.id == id)
            .or_else(|| {
                self.project_commands
                    .iter()
                    .find(|command| command.workspace_alias == "*" && command.id == id)
            })
    }

    pub(crate) fn visible_projects(
        &self,
        guild_id: Option<u64>,
        user_id: u64,
        role_ids: &HashSet<u64>,
        permissions: Option<Permissions>,
    ) -> Vec<ProjectBinding> {
        let Some(guild_id) = guild_id else {
            return Vec::new();
        };
        self.project_registry
            .list_guild(guild_id)
            .into_iter()
            .filter(|binding| project_is_visible_to(binding, user_id, role_ids, permissions))
            .collect()
    }

    async fn handle_help_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let _scope = match self.resolve_command_scope(ctx, cmd).await {
            Ok(scope) => scope,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(message)
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
        };
        let avatar_url = ctx.cache.current_user().avatar_url();
        let role_ids = cmd
            .member
            .as_ref()
            .map(|member| member.roles.iter().map(|role_id| role_id.get()).collect())
            .unwrap_or_default();
        let permissions = cmd.member.as_ref().and_then(|member| member.permissions);
        let projects = self.visible_projects(
            cmd.guild_id.map(|guild_id| guild_id.get()),
            cmd.user.id.get(),
            &role_ids,
            permissions,
        );
        let task = self.task_registry.task_for_thread(cmd.channel_id.get());
        let response = CreateInteractionResponse::Message(
            help_action_center(
                avatar_url.as_deref(),
                &projects,
                self.admin_control.is_some(),
                self.all_sessions_channel_id == Some(cmd.channel_id.get()),
                task.as_ref(),
            )
            .ephemeral(true),
        );
        if let Err(error) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(%error, "failed to respond to /help command");
        }
    }

    async fn handle_audiobook_activity_launch(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let token = extract_audiobook_activity_token(&comp.data.custom_id, &comp.data.kind);
        if !token.is_empty() {
            let updated_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let home_dir = std::env::var("HOME")
                .ok()
                .filter(|val| !val.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/home/agent"));
            let openab_dir = home_dir.join(".openab");
            let state_path = openab_dir.join("audiobook-player-active.json");
            let payload = serde_json::json!({
                "token": token,
                "channel_id": comp.channel_id.to_string(),
                "user_id": comp.user.id.to_string(),
                "updated_at": updated_at,
            });
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = std::fs::create_dir_all(&openab_dir);
                if let Err(error) = std::fs::write(&state_path, bytes) {
                    warn!(
                        %error,
                        path = %state_path.display(),
                        "failed to persist audiobook activity launch token"
                    );
                }
            }
        }

        let launch_payload = serde_json::json!({ "type": 12 });
        if let Err(error) = ctx
            .http
            .create_interaction_response(comp.id, &comp.token, &launch_payload, Vec::new())
            .await
        {
            warn!(
                %error,
                channel_id = %comp.channel_id,
                user_id = %comp.user.id,
                "failed to launch audiobook Discord Activity (type 12); sending fallback ephemeral message"
            );
            let fallback = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🎧 若您的 Discord 客戶端未自動彈出內嵌視窗，請點選卡片右側「🎧 瀏覽器鎖屏播放」按鈕，或使用輸入框旁的 🚀 啟動應用程式。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, fallback).await;
        }
    }

    async fn handle_help_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有使用這個 Bot 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let topic = comp
            .data
            .custom_id
            .strip_prefix("oab_help:")
            .unwrap_or("open");
        let role_ids = comp
            .member
            .as_ref()
            .map(|member| member.roles.iter().map(|role_id| role_id.get()).collect())
            .unwrap_or_default();
        let permissions = comp.member.as_ref().and_then(|member| member.permissions);
        let projects = self.visible_projects(
            comp.guild_id.map(|guild_id| guild_id.get()),
            comp.user.id.get(),
            &role_ids,
            permissions,
        );
        let task = self.task_registry.task_for_thread(comp.channel_id.get());
        if (topic == "cursor" && !agent_presentation().local_handoff_enabled)
            || (topic == "attach" && !agent_presentation().local_publish_enabled)
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ {} does not support this local workflow.",
                        agent_presentation().name
                    ))
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        if matches!(topic, "open" | "back") {
            let avatar_url = ctx.cache.current_user().avatar_url();
            let response = if topic == "back" {
                CreateInteractionResponse::UpdateMessage(help_action_center(
                    avatar_url.as_deref(),
                    &projects,
                    self.admin_control.is_some(),
                    self.all_sessions_channel_id == Some(comp.channel_id.get()),
                    task.as_ref(),
                ))
            } else {
                CreateInteractionResponse::Message(
                    help_action_center(
                        avatar_url.as_deref(),
                        &projects,
                        self.admin_control.is_some(),
                        self.all_sessions_channel_id == Some(comp.channel_id.get()),
                        task.as_ref(),
                    )
                    .ephemeral(true),
                )
            };
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, "failed to open help action center");
            }
            return;
        }

        if topic == "all_sessions" {
            if self.all_sessions_channel_id != Some(comp.channel_id.get()) {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("🚫 All sessions 只能在指定的 OpenAB 控制頻道使用。")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            if let Err(error) = comp.defer(&ctx.http).await {
                tracing::error!(%error, "failed to defer All Sessions from help");
                return;
            }
            let entries = self.managed_sessions_for_projects(&projects).await;
            if let Err(error) = comp
                .edit_response(&ctx.http, all_sessions_edit(&entries, None, None))
                .await
            {
                tracing::error!(%error, "failed to open All Sessions from help");
            }
            return;
        }

        let binding = task
            .as_ref()
            .and_then(|task| {
                self.project_registry
                    .binding_for_channel(task.project_channel_id)
            })
            .or_else(|| {
                self.project_registry
                    .binding_for_channel(comp.channel_id.get())
            });
        let binding = match binding {
            Some(binding) => Some(binding),
            None => self
                .project_binding_for_channel(ctx, comp.channel_id)
                .await
                .ok()
                .map(|(binding, _)| binding),
        };
        if topic == "sessions" {
            let Some(binding) = binding else {
                let message = help_topic_message(
                    topic,
                    comp.channel_id.get(),
                    task.as_ref(),
                    None,
                    &projects,
                );
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(message))
                    .await;
                return;
            };
            if let Err(error) = comp.defer(&ctx.http).await {
                tracing::error!(%error, "failed to defer session manager from help");
                return;
            }
            let entries = self.managed_sessions_for_project(binding.channel_id).await;
            if let Err(error) = comp
                .edit_response(
                    &ctx.http,
                    session_manager_edit(&binding, &entries, None, None),
                )
                .await
            {
                tracing::error!(%error, "failed to open session manager from help");
            }
            return;
        }
        let message = help_topic_message(
            topic,
            comp.channel_id.get(),
            task.as_ref(),
            binding.as_ref(),
            &projects,
        );
        if let Err(error) = comp
            .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(message))
            .await
        {
            tracing::error!(%error, topic, "failed to update help action center");
        }
    }

    async fn handle_help_project_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有使用這個 Bot 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let role_ids = comp
            .member
            .as_ref()
            .map(|member| member.roles.iter().map(|role_id| role_id.get()).collect())
            .unwrap_or_default();
        let permissions = comp.member.as_ref().and_then(|member| member.permissions);
        let projects = self.visible_projects(
            comp.guild_id.map(|guild_id| guild_id.get()),
            comp.user.id.get(),
            &role_ids,
            permissions,
        );
        let selected_channel_id = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => {
                values.first().and_then(|value| value.parse::<u64>().ok())
            }
            _ => None,
        };
        let selected = selected_channel_id.and_then(|channel_id| {
            projects
                .iter()
                .find(|binding| binding.channel_id == channel_id)
        });
        let message = selected.map_or_else(
            || {
                let avatar_url = ctx.cache.current_user().avatar_url();
                help_action_center(
                    avatar_url.as_deref(),
                    &projects,
                    self.admin_control.is_some(),
                    self.all_sessions_channel_id == Some(comp.channel_id.get()),
                    self.task_registry
                        .task_for_thread(comp.channel_id.get())
                        .as_ref(),
                )
                .content("⚠️ 這個 project 已移除或你已沒有存取權限，清單已重新整理。")
            },
            |binding| help_project_message(binding, comp.channel_id.get()),
        );
        if let Err(error) = comp
            .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(message))
            .await
        {
            tracing::error!(%error, "failed to open selected project from help");
        }
    }

    async fn handle_project_autocomplete(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let Some(focused) = cmd.data.autocomplete() else {
            return;
        };
        if focused.name != "workspace" {
            return;
        }
        let used_aliases: HashSet<_> = cmd
            .guild_id
            .map(|guild_id| {
                self.project_registry
                    .list_guild(guild_id.get())
                    .into_iter()
                    .map(|binding| binding.workspace_alias)
                    .collect()
            })
            .unwrap_or_default();
        let choices = project_workspace_choices(
            &self.router.workspace_aliases(),
            &used_aliases,
            focused.value,
        );
        let response = choices.into_iter().fold(
            CreateAutocompleteResponse::new(),
            |response, (label, value)| response.add_string_choice(label, value),
        );
        if let Err(error) = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(response))
            .await
        {
            tracing::warn!(%error, "failed to respond to project workspace autocomplete");
        }
    }

    pub(crate) async fn project_binding_for_channel(
        &self,
        ctx: &Context,
        channel_id: ChannelId,
    ) -> Result<(ProjectBinding, bool), String> {
        let channel = channel_id
            .to_channel(&ctx.http)
            .await
            .map_err(|error| format!("Could not inspect this Discord channel: {error}"))?;
        let serenity::model::channel::Channel::Guild(channel) = channel else {
            return Err("請在 managed project channel 或其 task thread 使用這個功能。".into());
        };
        let is_thread = channel.thread_metadata.is_some();
        let project_channel_id = if is_thread {
            channel
                .parent_id
                .map(|id| id.get())
                .ok_or_else(|| "這個 thread 沒有 parent project channel。".to_string())?
        } else {
            channel_id.get()
        };
        let binding = self
            .project_registry
            .binding_for_channel(project_channel_id)
            .ok_or_else(|| {
                "請在 managed project channel 或其 task thread 使用這個功能。".to_string()
            })?;
        Ok((binding, is_thread))
    }

    async fn available_cursor_chats(
        &self,
        binding: &ProjectBinding,
        query: &str,
    ) -> Result<Vec<crate::cursor_session::CursorChatSummary>, String> {
        let workspace = self
            .router
            .workspace_aliases()
            .get(&binding.workspace_alias)
            .cloned()
            .ok_or_else(|| "Project workspace 目前未設定。".to_string())?;
        let query = query.trim().to_lowercase();
        let chats = crate::cursor_session::list_cursor_chats_for_workspace(std::path::Path::new(
            &workspace,
        ))
        .map_err(|error| friendly_attach_error(&error.to_string()))?;
        let mut available = Vec::new();
        for chat in chats {
            let label = cursor_chat_choice_label(&chat).to_lowercase();
            if !query.is_empty()
                && !chat.session_id.to_lowercase().contains(&query)
                && !label.contains(&query)
            {
                continue;
            }
            let checkpoint = crate::cursor_session::CursorChatCheckpoint {
                session_id: chat.session_id.clone(),
                working_dir: chat.working_dir.clone(),
            };
            if crate::cursor_session::cursor_chat_is_running(&checkpoint) {
                continue;
            }
            if self
                .router
                .pool()
                .external_session_is_available(&chat.session_id)
                .await
            {
                available.push(chat);
                if available.len() == SELECT_MENU_PAGE_SIZE {
                    break;
                }
            }
        }
        Ok(available)
    }

    async fn ensure_task_status_card(
        &self,
        ctx: &Context,
        task: &TaskRecord,
    ) -> Result<TaskRecord, String> {
        if let Some(message_id) = task.status_message_id {
            match ChannelId::new(task.thread_id)
                .edit_message(
                    &ctx.http,
                    MessageId::new(message_id),
                    task_status_edit(task),
                )
                .await
            {
                Ok(_) => return Ok(task.clone()),
                Err(error) if is_unknown_discord_message_error(&error) => {}
                Err(error) => return Err(format!("Could not update Task Status: {error}")),
            }
        }
        let message = ChannelId::new(task.thread_id)
            .send_message(&ctx.http, task_status_message(task))
            .await
            .map_err(|error| format!("Could not post Task Status: {error}"))?;
        // The card is edited in place, so it stays where it was first posted and
        // sinks out of reach as the thread grows — which is exactly where its
        // controls live. Pinning keeps it one tap away without re-posting the
        // card on every turn, at the cost of one "pinned a message" system line
        // when the thread starts.
        //
        // Best-effort: a thread where the bot lacks Manage Messages still works,
        // it just needs a scroll or `/help`.
        if let Err(error) = message.pin(&ctx.http).await {
            tracing::warn!(
                %error,
                thread_id = task.thread_id,
                "could not pin Task Status card; controls stay reachable via /help"
            );
        }
        match self
            .task_registry
            .set_status_message(task.thread_id, message.id.get())
        {
            Ok(updated) => Ok(updated),
            Err(error) => {
                let _ = message.delete(&ctx.http).await;
                Err(format!("Could not save Task Status: {error}"))
            }
        }
    }

    async fn ensure_task(
        &self,
        ctx: &Context,
        binding: &ProjectBinding,
        thread_id: u64,
        title: &str,
        created_by: u64,
    ) -> Result<TaskRecord, String> {
        let now = chrono::Utc::now();
        let title = truncate_for_discord(
            if title.trim().is_empty() {
                "Untitled task"
            } else {
                title.trim()
            },
            100,
        );
        let (task, created) = self
            .task_registry
            .ensure(TaskRecord {
                guild_id: binding.guild_id,
                project_channel_id: binding.channel_id,
                workspace_alias: binding.workspace_alias.clone(),
                thread_id,
                title,
                created_by,
                status_message_id: None,
                state: TaskState::Ready,
                queued_messages: 0,
                last_error: None,
                last_prompt: None,
                model: None,
                created_at: now,
                updated_at: now,
            })
            .map_err(|error| format!("Could not save task metadata: {error}"))?;
        let task = if created || task.status_message_id.is_none() {
            self.ensure_task_status_card(ctx, &task).await?
        } else {
            task
        };
        if created {
            if let Err(error) = self.upsert_project_home(ctx, binding).await {
                tracing::warn!(%error, thread_id, "failed to refresh Project Home after task registration");
            }
        }
        Ok(task)
    }

    async fn handle_session_autocomplete(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let query = cmd
            .data
            .autocomplete()
            .filter(|focused| focused.name == "chat_id")
            .map(|focused| focused.value)
            .unwrap_or("");
        let chats = match self.project_binding_for_channel(ctx, cmd.channel_id).await {
            Ok((binding, _)) => self
                .available_cursor_chats(&binding, query)
                .await
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let response =
            chats
                .into_iter()
                .fold(CreateAutocompleteResponse::new(), |response, chat| {
                    response.add_string_choice(cursor_chat_choice_label(&chat), chat.session_id)
                });
        if let Err(error) = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(response))
            .await
        {
            tracing::warn!(%error, "failed to respond to session attach autocomplete");
        }
    }

    pub(crate) async fn upsert_project_home(
        &self,
        ctx: &Context,
        binding: &ProjectBinding,
    ) -> Result<bool, String> {
        let channel_id = ChannelId::new(binding.channel_id);
        let recent_tasks = self
            .task_registry
            .recent_for_project(binding.channel_id, 10);
        let mut home_message_id = binding.home_message_id;
        if home_message_id.is_none() {
            let expected_title = format!("📁 @{}", binding.workspace_alias);
            let messages = channel_id
                .messages(&ctx.http, GetMessages::new().limit(100))
                .await
                .map_err(|error| format!("Could not inspect existing Project Home: {error}"))?;
            home_message_id = messages
                .iter()
                .find(|message| {
                    message.author.id == ctx.cache.current_user().id
                        && message
                            .embeds
                            .iter()
                            .any(|embed| embed.title.as_deref() == Some(expected_title.as_str()))
                })
                .map(|message| message.id.get());
        }
        if let Some(message_id) = home_message_id {
            match channel_id
                .edit_message(
                    &ctx.http,
                    MessageId::new(message_id),
                    project_welcome_edit(binding, &recent_tasks),
                )
                .await
            {
                Ok(_) => {
                    if binding.home_message_id != Some(message_id) {
                        self.project_registry
                            .set_home_message_id(binding.guild_id, binding.channel_id, message_id)
                            .map_err(|error| {
                                format!("Could not save Project Home message: {error}")
                            })?;
                    }
                    return Ok(false);
                }
                Err(error) if is_unknown_discord_message_error(&error) => {}
                Err(error) => return Err(format!("Could not update Project Home: {error}")),
            }
        }

        let message = channel_id
            .send_message(&ctx.http, project_welcome_message(binding, &recent_tasks))
            .await
            .map_err(|error| format!("Could not post Project Home: {error}"))?;
        if let Err(error) = self.project_registry.set_home_message_id(
            binding.guild_id,
            binding.channel_id,
            message.id.get(),
        ) {
            let _ = message.delete(&ctx.http).await;
            return Err(format!("Could not save Project Home message: {error}"));
        }
        Ok(true)
    }

    async fn reconcile_project_channels(&self, ctx: &Context) {
        let aliases = self.router.workspace_aliases();
        let mut active = 0usize;
        let mut stale = 0usize;
        let mut unavailable = 0usize;
        let mut moved = 0usize;

        for binding in self.project_registry.all() {
            if !aliases.contains_key(&binding.workspace_alias) {
                self.router
                    .unbind_workspace_channel("discord", &binding.channel_id.to_string());
                unavailable += 1;
                tracing::warn!(
                    channel_id = binding.channel_id,
                    alias = %binding.workspace_alias,
                    "project reconciliation: workspace alias unavailable; binding retained"
                );
                continue;
            }

            match ChannelId::new(binding.channel_id)
                .to_channel(&ctx.http)
                .await
            {
                Ok(serenity::model::channel::Channel::Guild(channel))
                    if channel.guild_id.get() == binding.guild_id
                        && channel.kind == ChannelType::Text
                        && channel.thread_metadata.is_none() =>
                {
                    self.router.bind_workspace_channel(
                        "discord",
                        &binding.channel_id.to_string(),
                        &format!("@{}", binding.workspace_alias),
                    );
                    if self.project_category_id.is_some()
                        && channel.parent_id.map(|id| id.get()) != self.project_category_id
                    {
                        moved += 1;
                        tracing::warn!(
                            channel_id = binding.channel_id,
                            actual_category_id = ?channel.parent_id.map(|id| id.get()),
                            expected_category_id = ?self.project_category_id,
                            "project reconciliation: channel moved outside configured category"
                        );
                    }
                    if let Err(error) = self.upsert_project_home(ctx, &binding).await {
                        tracing::warn!(
                            %error,
                            channel_id = binding.channel_id,
                            "project reconciliation: Project Home update failed"
                        );
                    }
                    active += 1;
                }
                Ok(_) => {
                    self.router
                        .unbind_workspace_channel("discord", &binding.channel_id.to_string());
                    match self
                        .project_registry
                        .remove(binding.guild_id, binding.channel_id)
                    {
                        Ok(Some(_)) => stale += 1,
                        Ok(None) => {}
                        Err(error) => tracing::error!(
                            %error,
                            channel_id = binding.channel_id,
                            "project reconciliation: failed to prune invalid binding"
                        ),
                    }
                }
                Err(error) if is_unknown_discord_channel_error(&error) => {
                    self.router
                        .unbind_workspace_channel("discord", &binding.channel_id.to_string());
                    match self
                        .project_registry
                        .remove(binding.guild_id, binding.channel_id)
                    {
                        Ok(Some(_)) => stale += 1,
                        Ok(None) => {}
                        Err(remove_error) => tracing::error!(
                            error = %remove_error,
                            channel_id = binding.channel_id,
                            "project reconciliation: failed to prune deleted channel"
                        ),
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        channel_id = binding.channel_id,
                        "project reconciliation: channel check failed; binding retained"
                    );
                }
            }
        }

        info!(
            active,
            stale, unavailable, moved, "project channel reconciliation completed"
        );
    }

    async fn handle_knowledge_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        if !agent_presentation().knowledge_ui_enabled {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ Knowledge UI is disabled for this agent.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if let Err(message) = self.resolve_command_scope(ctx, cmd).await {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(message)
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if let Err(error) = cmd
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(knowledge_home_message()),
            )
            .await
        {
            tracing::error!(%error, "failed to show Knowledge Home");
        }
    }

    async fn knowledge_session_entries(&self) -> Vec<SessionPoolEntry> {
        self.router
            .pool()
            .session_entries("discord:")
            .await
            .into_iter()
            .filter(|entry| discord_thread_id_from_session_key(&entry.key).is_some())
            .collect()
    }

    async fn handle_knowledge_sessions_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        if !agent_presentation().knowledge_ui_enabled {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ OpenCode session manager is disabled for this agent.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if let Err(message) = self.resolve_command_scope(ctx, cmd).await {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(message)
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let entries = self.knowledge_session_entries().await;
        let response = knowledge_sessions_card(
            &entries,
            cmd.guild_id.map(|guild_id| guild_id.get()),
            None,
            None,
        )
        .into_message()
        .ephemeral(true);
        if let Err(error) = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Message(response))
            .await
        {
            tracing::error!(%error, "failed to show OpenCode session manager");
        }
    }

    async fn handle_knowledge_sessions_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if !agent_presentation().knowledge_ui_enabled
            || comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有管理 OpenCode sessions 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let mut parts = comp
            .data
            .custom_id
            .strip_prefix("oab_knowledge_sessions:")
            .unwrap_or("")
            .split(':');
        let action = parts.next().unwrap_or("");
        let button_thread_id = parts.next().and_then(|value| value.parse::<u64>().ok());
        let selected_thread_id = if action == "select" {
            first_string_select(&comp.data.kind).and_then(|value| value.parse::<u64>().ok())
        } else {
            button_thread_id
        };
        let entries = self.knowledge_session_entries().await;
        let selected_is_valid = selected_thread_id.is_some_and(|thread_id| {
            entries
                .iter()
                .any(|entry| discord_thread_id_from_session_key(&entry.key) == Some(thread_id))
        });

        if action == "close" {
            let Some(thread_id) = selected_thread_id.filter(|_| selected_is_valid) else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ 這個 OpenCode session 已不存在，請重新整理清單。")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let confirmation = CreateInteractionResponseMessage::new()
                .content(format!(
                    "⚠️ **關閉 <#{thread_id}> 的 OpenCode session？**\n這會停止目前執行、清除排隊訊息並移除 session context；Notion 內容與 Discord thread 都會保留。"
                ))
                .components(vec![CreateActionRow::Buttons(vec![
                    CreateButton::new(format!(
                        "oab_knowledge_sessions:confirm_close:{thread_id}"
                    ))
                    .label("Close session")
                    .style(ButtonStyle::Danger),
                    CreateButton::new(format!("oab_knowledge_sessions:keep:{thread_id}"))
                        .label("Keep session")
                        .style(ButtonStyle::Secondary),
                ])])
                .ephemeral(true);
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Message(confirmation))
                .await
            {
                tracing::error!(%error, thread_id, "failed to confirm OpenCode session close");
            }
            return;
        }

        if let Err(error) = comp.defer(&ctx.http).await {
            tracing::error!(%error, action, "failed to defer OpenCode session manager action");
            return;
        }

        let mut selected_after = selected_thread_id.filter(|_| selected_is_valid);
        let mut reported_event: Option<(u64, &'static str)> = None;
        let note = match action {
            "select" | "refresh" | "keep" => None,
            "stop" if selected_is_valid => {
                let thread_id = selected_thread_id.expect("validated session has a thread id");
                let key = format!("discord:{thread_id}");
                Some(match self.router.pool().cancel_session(&key).await {
                    Ok(()) => {
                        reported_event = Some((thread_id, "stopped"));
                        "🛑 Stop signal sent. Session context remains available.".to_string()
                    }
                    Err(error) => format!("⚠️ Could not stop this session: {error}"),
                })
            }
            "confirm_close" if selected_is_valid => {
                let thread_id = selected_thread_id.expect("validated session has a thread id");
                let key = format!("discord:{thread_id}");
                let dropped = self
                    .dispatcher
                    .cancel_buffered_thread("discord", &thread_id.to_string());
                clear_knowledge_capture_owner(thread_id);
                selected_after = None;
                Some(match self.router.pool().reset_session(&key).await {
                    Ok(()) if dropped > 0 => {
                        reported_event = Some((thread_id, "closed"));
                        format!("✅ OpenCode session closed; {dropped} buffered message(s) were dropped. The Discord thread and Notion content were kept.")
                    }
                    Ok(()) => {
                        reported_event = Some((thread_id, "closed"));
                        "✅ OpenCode session closed. The Discord thread and Notion content were kept.".to_string()
                    }
                    Err(error) if dropped > 0 => format!(
                        "🧹 Dropped {dropped} buffered message(s), but the session was already unavailable: {error}"
                    ),
                    Err(error) => format!("⚠️ Could not close this session: {error}"),
                })
            }
            "stop" | "confirm_close" => {
                selected_after = None;
                Some("⚠️ 這個 OpenCode session 已不存在，清單已更新。".to_string())
            }
            _ => Some(
                "⚠️ This OpenCode session action is no longer available. Run `/session manage` again."
                    .to_string(),
            ),
        };
        if let Some((thread_id, event_type)) = reported_event {
            self.report_session_event(thread_id, event_type).await;
        }

        let entries = self.knowledge_session_entries().await;
        if let Err(error) = comp
            .edit_response(
                &ctx.http,
                knowledge_sessions_edit(
                    &entries,
                    comp.guild_id.map(|guild_id| guild_id.get()),
                    selected_after,
                    note,
                ),
            )
            .await
        {
            tracing::error!(%error, action, "failed to update OpenCode session manager");
        }
    }

    async fn submit_knowledge_prompt(
        &self,
        ctx: &Context,
        scope: DiscordCommandScope,
        user: &serenity::model::user::User,
        title: &str,
        prompt: String,
        preview: Option<&str>,
        _bind_capture_owner: bool,
    ) -> Result<u64, String> {
        let title = truncate_for_discord(title.trim(), 100);
        let parent_id = scope
            .channel_ref
            .parent_id
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok());
        let (target_id, target_parent_id) = if parent_id.is_some() {
            (
                scope
                    .channel_ref
                    .channel_id
                    .parse::<u64>()
                    .map_err(|_| "The current Discord thread ID is invalid.".to_string())?,
                parent_id,
            )
        } else {
            let channel_id = scope
                .channel_ref
                .channel_id
                .parse::<u64>()
                .map_err(|_| "The current Discord channel ID is invalid.".to_string())?;
            let starter = ChannelId::new(channel_id)
                .send_message(
                    &ctx.http,
                    CreateMessage::new().content(format!(
                        "📚 **{}**\nStarted by <@{}> via Knowledge Home",
                        suppress_mentions(&title.replace(['*', '`'], "")),
                        user.id,
                    )),
                )
                .await
                .map_err(|error| format!("Could not create knowledge request: {error}"))?;
            let thread = match ChannelId::new(channel_id)
                .create_thread_from_message(
                    &ctx.http,
                    starter.id,
                    CreateThread::new(&title).auto_archive_duration(AutoArchiveDuration::OneDay),
                )
                .await
            {
                Ok(thread) => thread,
                Err(error) => {
                    let _ = starter.delete(&ctx.http).await;
                    return Err(format!("Could not create knowledge thread: {error}"));
                }
            };
            (thread.id.get(), Some(channel_id))
        };

        // Keep the agent prompt out of Discord; show only the short action label
        // (plus optional modal fields passed via `preview`).
        // Bind both write-confirmation and read-only pagination controls to the
        // user who launched the Knowledge request.
        remember_knowledge_capture_owner(target_id, user.id.get());
        let ahead = self
            .dispatcher
            .active_messages("discord", &target_id.to_string())
            .len()
            + self
                .dispatcher
                .pending_messages("discord", &target_id.to_string())
                .len();
        let preview = suppress_mentions(&truncate_for_discord(preview.unwrap_or(&title), 1800));
        let mut request_content = format!("👤 **Request from <@{}>**\n{}", user.id, preview,);
        if ahead > 0 {
            request_content.push_str(&format!(
                "\n\n⏳ 已排入 Queue（前方還有 {ahead} 則進行中／等待中）"
            ));
        }
        let trigger = ChannelId::new(target_id)
            .send_message(&ctx.http, CreateMessage::new().content(request_content))
            .await
            .map_err(|error| format!("Could not post knowledge request: {error}"))?;
        let channel_ref = ChannelRef {
            platform: "discord".into(),
            channel_id: target_id.to_string(),
            thread_id: None,
            parent_id: target_parent_id.map(|id| id.to_string()),
            origin_event_id: None,
        };
        let trigger_ref = MessageRef {
            channel: channel_ref.clone(),
            message_id: trigger.id.to_string(),
        };
        let display_name = user.global_name.as_deref().unwrap_or(&user.name);
        let sender = build_sender_context(
            &user.id.to_string(),
            &user.name,
            display_name,
            &target_id.to_string(),
            channel_ref.parent_id.as_deref(),
            false,
            &chrono::Utc::now().to_rfc3339(),
            &trigger.id.to_string(),
            &ctx.cache.current_user().id.to_string(),
        );
        let dispatcher = self.dispatcher.clone();
        let adapter = self.discord_adapter(ctx);
        tokio::spawn(async move {
            let thread_key = dispatcher.key("discord", &channel_ref.channel_id, &sender.sender_id);
            let request = crate::dispatch::BufferedMessage {
                sender_json: serde_json::to_string(&sender).unwrap_or_default(),
                sender_name: sender.sender_name,
                estimated_tokens: crate::dispatch::estimate_tokens(&prompt, &[]),
                prompt,
                extra_blocks: Vec::new(),
                trigger_msg: trigger_ref,
                arrived_at: std::time::Instant::now(),
                other_bot_present: false,
                recipient: None,
            };
            if let Err(error) = dispatcher
                .submit(thread_key, channel_ref.clone(), adapter.clone(), request)
                .await
            {
                tracing::error!(%error, channel_id = %channel_ref.channel_id, "knowledge request dispatch failed");
                let _ = adapter
                    .send_message(
                        &channel_ref,
                        &format!("⚠️ Knowledge request could not be started: {error}"),
                    )
                    .await;
            }
        });
        Ok(target_id)
    }

    async fn handle_knowledge_page_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let page = comp
            .data
            .custom_id
            .strip_prefix("oab_knowledge_page:")
            .and_then(|value| value.parse::<usize>().ok());
        let Some(page) = page else {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這個分頁操作已失效，請重新查詢。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };

        let Some(entry) = knowledge_pagination(comp.message.id.get()) else {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⌛ 這份查詢結果已逾時，請重新查詢以取得最新資料。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        if entry.channel_id != comp.channel_id.get() {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這個分頁操作不屬於目前頻道。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if entry
            .owner_id
            .is_some_and(|owner_id| owner_id != comp.user.id.get())
        {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("🔒 只有這次查詢的發起人可以切換頁面。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let Some(payload) =
            knowledge_components_v2_page_message(&entry.envelope, entry.channel_id, None, page)
        else {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 找不到這一頁，請重新查詢。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };

        if let Err(error) = comp.defer(&ctx.http).await {
            tracing::error!(%error, "failed to acknowledge knowledge pagination");
            return;
        }
        let result = match serde_json::to_vec(&payload) {
            Ok(body) => ctx
                .http
                .fire::<ComponentsV2CreatedMessage>(
                    Request::new(
                        Route::ChannelMessage {
                            channel_id: comp.channel_id,
                            message_id: comp.message.id,
                        },
                        LightMethod::Patch,
                    )
                    .body(Some(body)),
                )
                .await
                .map(|_| ())
                .map_err(anyhow::Error::from),
            Err(error) => Err(anyhow::Error::from(error)),
        };
        if let Err(error) = result {
            tracing::error!(%error, page, message_id = %comp.message.id, "failed to update knowledge result page");
            let _ = comp
                .create_followup(
                    &ctx.http,
                    CreateInteractionResponseFollowup::new()
                        .content("⚠️ 無法切換頁面，請稍後再試。")
                        .ephemeral(true),
                )
                .await;
        }
    }

    async fn handle_knowledge_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if !agent_presentation().knowledge_ui_enabled {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ Knowledge UI is disabled for this agent.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let scope = match self
            .resolve_session_scope(ctx, comp.user.id.get(), comp.user.bot, comp.channel_id)
            .await
        {
            Ok(scope) => scope,
            Err(message) => {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(message)
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        };
        let action = comp
            .data
            .custom_id
            .strip_prefix("oab_knowledge:")
            .unwrap_or("");
        for (prefix, action_id, progress) in [
            (
                "card_retry:",
                "knowledge_card_retry",
                "⏳ 正在依原始結果重新產生 Knowledge 卡片……",
            ),
            (
                "card_plain:",
                "knowledge_card_plain",
                "⏳ 正在把原始結果改寫成文字……",
            ),
        ] {
            if let Some(bound) = action.strip_prefix(prefix) {
                let owner_id = bound.parse::<u64>().ok();
                if owner_id != Some(comp.user.id.get()) {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("🔒 只有原始 Knowledge 請求的發起人可以重試。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(progress)
                                .embeds(Vec::new())
                                .components(Vec::new()),
                        ),
                    )
                    .await
                {
                    tracing::error!(%error, action_id, "failed to acknowledge Knowledge card recovery");
                    return;
                }
                let Some((title, prompt)) = knowledge_global_prompt(action_id, &[], None) else {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content("⚠️ Knowledge 卡片復原工作流設定已失效。"),
                        )
                        .await;
                    return;
                };
                if let Err(error) = self
                    .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                    .await
                {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!("⚠️ 無法重新產生 Knowledge 結果：{error}")),
                        )
                        .await;
                }
                return;
            }
        }
        if let Some(bound) = action.strip_prefix("ci_retry:") {
            let Some((owner_id, inbox_id)) = parse_capture_inbox_retry_binding(bound) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這張 Inbox 卡片已失效，請從首頁重新開啟。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if comp.user.id.get() != owner_id {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🔒 只有這個 Capture Inbox 的發起人可以重試。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content("⏳ 正在重新排入並處理失敗的來源……")
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, %inbox_id, "failed to acknowledge Capture Inbox retry");
                return;
            }
            let inbox_id = inbox_id.to_string();
            let submitted = [("inbox_id", inbox_id.as_str())];
            let Some((title, prompt)) =
                knowledge_global_prompt("capture_inbox_retry", &submitted, None)
            else {
                return;
            };
            if let Err(error) = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                .await
            {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ 無法重試 Inbox 來源：{error}")),
                    )
                    .await;
            }
            return;
        }
        for (prefix, action_id, progress) in [
            (
                "rl_match_apply:",
                "reading_epub_match_apply",
                "⏳ 正在驗證並套用這筆 EPUB 配對……",
            ),
            (
                "rl_match_skip:",
                "reading_epub_match_skip",
                "⏭️ 已略過這筆 EPUB 配對，正在準備下一筆……",
            ),
        ] {
            if let Some(bound) = action.strip_prefix(prefix) {
                let Some((owner_id, plan_id, item_index)) = parse_reading_match_binding(bound)
                else {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("⚠️ 這張 EPUB 配對卡片已失效，請重新執行批次配對。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                if comp.user.id.get() != owner_id {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("🔒 只有這次 EPUB 配對的發起人可以處理項目。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(progress)
                                .embeds(Vec::new())
                                .components(Vec::new()),
                        ),
                    )
                    .await
                {
                    tracing::error!(%error, %plan_id, item_index, "failed to acknowledge EPUB match decision");
                    return;
                }
                let plan_id = plan_id.to_string();
                let item_index = item_index.to_string();
                let submitted = [
                    ("plan_id", plan_id.as_str()),
                    ("item_index", item_index.as_str()),
                ];
                let Some((title, prompt)) =
                    knowledge_global_prompt(action_id, &submitted, knowledge_reading_list())
                else {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content("⚠️ EPUB reconciliation 工作流設定已失效。"),
                        )
                        .await;
                    return;
                };
                if let Err(error) = self
                    .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                    .await
                {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!("⚠️ 無法處理 EPUB 配對：{error}")),
                        )
                        .await;
                }
                return;
            }
        }
        for (prefix, action_id, progress) in [
            (
                "rl_expect_score:",
                "reading_expect_score",
                "⏳ 正在寫入並驗證這本書的 Expect……",
            ),
            (
                "rl_expect_skip:",
                "reading_expect_skip",
                "⏭️ 已略過這本書，正在準備下一本……",
            ),
        ] {
            if let Some(bound) = action.strip_prefix(prefix) {
                let Some((owner_id, batch_id, item_index)) = parse_reading_expect_binding(bound)
                else {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("⚠️ 這張 Expect 卡片已失效，請重新開啟補分流程。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                if comp.user.id.get() != owner_id {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("🔒 只有這次 Expect review 的發起人可以評分。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                let expect = if action_id == "reading_expect_score" {
                    let valid_score =
                        first_string_select(&comp.data.kind).and_then(valid_expect_score);
                    let Some(value) = valid_score else {
                        let _ = comp
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content(
                                            "⚠️ 這張 Expect 卡片已失效，請重新開啟補分流程。",
                                        )
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                        return;
                    };
                    Some(value)
                } else {
                    None
                };
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(progress)
                                .embeds(Vec::new())
                                .components(Vec::new()),
                        ),
                    )
                    .await
                {
                    tracing::error!(%error, %batch_id, item_index, "failed to acknowledge Expect decision");
                    return;
                }
                let batch_id = batch_id.to_string();
                let item_index = item_index.to_string();
                let mut submitted = vec![
                    ("batch_id", batch_id.as_str()),
                    ("item_index", item_index.as_str()),
                ];
                if let Some(expect) = expect.as_deref() {
                    submitted.push(("expect", expect));
                }
                let Some((title, prompt)) =
                    knowledge_global_prompt(action_id, &submitted, knowledge_reading_list())
                else {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content("⚠️ Expect review 工作流設定已失效。"),
                        )
                        .await;
                    return;
                };
                if let Err(error) = self
                    .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                    .await
                {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!("⚠️ 無法處理 Expect：{error}")),
                        )
                        .await;
                }
                return;
            }
        }
        for (prefix, action_id, progress) in [
            (
                "ci_accept:",
                "capture_inbox_accept",
                "⏳ 正在重新核對、寫入並驗證這筆 Knowledge Library 項目……",
            ),
            (
                "ci_skip:",
                "capture_inbox_skip",
                "⏭️ 正在略過這筆並準備下一筆預覽……",
            ),
        ] {
            if let Some(bound) = action.strip_prefix(prefix) {
                let Some((owner_id, inbox_id, item_index)) = parse_capture_inbox_binding(bound)
                else {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("⚠️ 這筆 Inbox 預覽已失效，請重新開啟批次 Inbox。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                if comp.user.id.get() != owner_id {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("🔒 只有這個 Capture Inbox 的發起人可以處理項目。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(progress)
                                .embeds(Vec::new())
                                .components(Vec::new()),
                        ),
                    )
                    .await
                {
                    tracing::error!(%error, %inbox_id, item_index, "failed to acknowledge Capture Inbox decision");
                    return;
                }
                let inbox_id = inbox_id.to_string();
                let item_index = item_index.to_string();
                let preview_message_id = comp.message.id.to_string();
                let user_id = comp.user.id.get().to_string();
                let submitted = [
                    ("inbox_id", inbox_id.as_str()),
                    ("item_index", item_index.as_str()),
                    ("Discord preview message ID", preview_message_id.as_str()),
                    ("Discord user ID", user_id.as_str()),
                ];
                let Some((action_title, prompt)) =
                    knowledge_global_prompt(action_id, &submitted, None)
                else {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content("⚠️ Capture Inbox 工作流設定已失效。"),
                        )
                        .await;
                    return;
                };
                if let Err(error) = self
                    .submit_knowledge_prompt(
                        ctx,
                        scope,
                        &comp.user,
                        &action_title,
                        prompt,
                        None,
                        false,
                    )
                    .await
                {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new()
                                .content(format!("⚠️ 無法處理 Inbox 項目：{error}")),
                        )
                        .await;
                }
                return;
            }
        }
        if let Some(bound) = action.strip_prefix("ci_modify:") {
            let Some((owner_id, inbox_id, item_index)) = parse_capture_inbox_binding(bound) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這筆 Inbox 預覽已失效，請重新開啟批次 Inbox。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if comp.user.id.get() != owner_id {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🔒 只有這個 Capture Inbox 的發起人可以修改預覽。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let Some(modal) = knowledge_capture_inbox_modify_modal(owner_id, inbox_id, item_index)
            else {
                return;
            };
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, %inbox_id, item_index, "failed to open Capture Inbox modify modal");
            }
            return;
        }
        if action == "side_project" {
            let selected = first_string_select(&comp.data.kind).and_then(knowledge_side_project);
            let Some(project) = selected else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個 Side Project 已失效，請重新執行 `/knowledge`。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(knowledge_side_project_message(project)),
                )
                .await
            {
                tracing::error!(%error, project = project.source_id, "failed to show Side Project actions");
            }
            return;
        }
        if action == "scheduled_source" {
            let selected =
                first_string_select(&comp.data.kind).and_then(knowledge_scheduled_source);
            let Some(source) = selected else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個排程資料庫已失效，請重新執行 `/knowledge`。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(knowledge_scheduled_source_message(source)),
                )
                .await
            {
                tracing::error!(%error, source = source.source_id, "failed to show scheduled source actions");
            }
            return;
        }
        if action == "reading_list" {
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(knowledge_reading_list_message()),
                )
                .await
            {
                tracing::error!(%error, "failed to show Reading List actions");
            }
            return;
        }
        if action == "home" {
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(knowledge_home_message()),
                )
                .await
            {
                tracing::error!(%error, "failed to return to Knowledge Home");
            }
            return;
        }
        if action == "reading_list_home" {
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(knowledge_reading_list_message()),
                )
                .await
            {
                tracing::error!(%error, "failed to return to Reading List");
            }
            return;
        }
        if action == "side_projects_home" {
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(knowledge_side_projects_message()),
                )
                .await
            {
                tracing::error!(%error, "failed to return to Side Projects");
            }
            return;
        }
        if action == "retention_keep" {
            let selected = first_string_select(&comp.data.kind).and_then(|value| {
                let mut parts = value.split('|');
                let source_id = parts.next()?;
                let target_page_id = compact_notion_page_id(parts.next()?)?;
                let queue_page_id = compact_notion_page_id(parts.next()?)?;
                if parts.next().is_some() || !knowledge_source_is_known(source_id) {
                    return None;
                }
                Some((source_id.to_string(), target_page_id, queue_page_id))
            });
            let Some((source_id, target_page_id, queue_page_id)) = selected else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這筆待刪除操作已失效，請重新查詢待刪除清單。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, "failed to defer retention keep request");
                return;
            }
            let source = knowledge_scheduled_source(&source_id).expect("validated source");
            let user_id = comp.user.id.get().to_string();
            let submitted = [
                ("source_id", source_id.as_str()),
                ("target_page_id", target_page_id.as_str()),
                ("queue_page_id", queue_page_id.as_str()),
                ("Discord user ID", user_id.as_str()),
            ];
            let Some((action_title, prompt)) =
                knowledge_global_prompt("retention_keep", &submitted, Some(source))
            else {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content("⚠️ 保留工作流設定已失效。"),
                    )
                    .await;
                return;
            };
            let result = self
                .submit_knowledge_prompt(
                    ctx,
                    scope,
                    &comp.user,
                    &format!("{}｜{action_title}", source.title),
                    prompt,
                    None,
                    false,
                )
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法開始保留操作：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 開始核對並保留這筆文章。"),
            );
            let _ = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        if let Some(bound) = action.strip_prefix("epub_intake_confirm:") {
            let mut parts = bound.split(':');
            let owner_id = parts.next().and_then(|value| value.parse::<u64>().ok());
            let intake_id = parts
                .next()
                .filter(|value| uuid::Uuid::parse_str(value).is_ok());
            if parts.next().is_some() || owner_id.is_none() || intake_id.is_none() {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份 EPUB 預覽已失效，請重新附上檔案。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let owner_id = owner_id.expect("validated owner");
            let intake_id = intake_id.expect("validated intake id");
            if comp.user.id.get() != owner_id {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🔒 只有這次 EPUB Intake 的發起人可以確認上傳。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content("⏳ 正在上傳 Drive、同步 Forum 並更新 Reading List……")
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, %intake_id, "failed to acknowledge EPUB intake confirm");
                return;
            }
            clear_knowledge_capture_owner(comp.channel_id.get());
            let preview_message_id = comp.message.id.to_string();
            let user_id = comp.user.id.get().to_string();
            let submitted = [
                ("intake_id", intake_id),
                ("Discord preview message ID", preview_message_id.as_str()),
                ("Discord user ID", user_id.as_str()),
            ];
            let Some((action_title, prompt)) = knowledge_global_prompt(
                "epub_intake_confirm",
                &submitted,
                knowledge_reading_list(),
            ) else {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content("⚠️ EPUB Intake 確認流程設定已失效。"),
                    )
                    .await;
                return;
            };
            if let Err(error) = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &action_title, prompt, None, false)
                .await
            {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ 無法開始 EPUB 上傳：{error}")),
                    )
                    .await;
            }
            return;
        }
        if let Some(bound) = action.strip_prefix("epub_intake_cancel:") {
            let mut parts = bound.split(':');
            let owner_id = parts.next().and_then(|value| value.parse::<u64>().ok());
            let intake_id_valid = parts
                .next()
                .is_some_and(|value| uuid::Uuid::parse_str(value).is_ok());
            if parts.next().is_some() || owner_id.is_none() || !intake_id_valid {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份 EPUB 預覽已失效。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if comp.user.id.get() != owner_id.expect("validated owner") {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🔒 只有這次 EPUB Intake 的發起人可以取消。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            clear_knowledge_capture_owner(comp.channel_id.get());
            let content = knowledge_catalog()
                .global_action("epub_intake_cancel")
                .and_then(|value| value.config_string("message_template"))
                .unwrap_or_else(|| "已取消 EPUB Intake；未執行外部寫入。".to_string());
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content(content)
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    ),
                )
                .await;
            return;
        }
        if let Some(owner_raw) = action.strip_prefix("capture_confirm:") {
            let Ok(owner_id) = owner_raw.parse::<u64>() else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份收錄預覽已失效，請重新產生預覽。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if comp.user.id.get() != owner_id {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 只有發起這次收錄預覽的人可以確認寫入。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content("⏳ 正在核對並寫入 Knowledge Library……")
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, "failed to acknowledge capture confirm");
                return;
            }
            clear_knowledge_capture_owner(comp.channel_id.get());
            let preview_message_id = comp.message.id.to_string();
            let user_id = comp.user.id.get().to_string();
            let submitted = [
                ("Discord preview message ID", preview_message_id.as_str()),
                ("Discord user ID", user_id.as_str()),
            ];
            let Some((action_title, prompt)) =
                knowledge_global_prompt("capture_confirm", &submitted, None)
            else {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content("⚠️ 收錄確認工作流設定已失效。"),
                    )
                    .await;
                return;
            };
            if let Err(error) = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &action_title, prompt, None, false)
                .await
            {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ 無法開始確認收錄：{error}")),
                    )
                    .await;
            }
            return;
        }
        if action == "capture_confirm" {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這份收錄預覽缺少授權綁定，請重新產生預覽後再確認。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if let Some(owner_raw) = action.strip_prefix("capture_cancel:") {
            let Ok(owner_id) = owner_raw.parse::<u64>() else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份收錄預覽已失效。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if comp.user.id.get() != owner_id {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 只有發起這次收錄預覽的人可以取消。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            clear_knowledge_capture_owner(comp.channel_id.get());
            let content = knowledge_catalog()
                .global_action("capture_cancel")
                .and_then(|action| action.config_string("message_template"))
                .unwrap_or_else(|| "已取消收錄預覽，未寫入 Notion。".to_string());
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content(content)
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, "failed to cancel capture preview");
            }
            return;
        }
        if action == "capture_cancel" {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這份收錄預覽缺少授權綁定，請重新產生預覽。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        if let Some(project_id) = action.strip_prefix("project_note_save:") {
            let Some(project) = knowledge_side_project(project_id) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份備忘預覽已失效，請重新建立預覽。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content("⏳ 正在核對並儲存這份 Side Project 備忘……")
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, project = project.source_id, "failed to acknowledge Project Note save");
                return;
            }
            let notion_project = project.config_string("notion_project").unwrap_or_default();
            let preview_message_id = comp.message.id.to_string();
            let user_id = comp.user.id.get().to_string();
            let submitted = [
                ("固定 Side Project", project.title.as_str()),
                ("Notion Project", notion_project.as_str()),
                ("Discord preview message ID", preview_message_id.as_str()),
                ("Discord user ID", user_id.as_str()),
            ];
            let Some((action_title, prompt)) =
                knowledge_global_prompt("project_note_save", &submitted, Some(project))
            else {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content("⚠️ 備忘寫入工作流設定已失效。"),
                    )
                    .await;
                return;
            };
            if let Err(error) = self
                .submit_knowledge_prompt(
                    ctx,
                    scope,
                    &comp.user,
                    &format!("{}｜{action_title}", project.title),
                    prompt,
                    None,
                    false,
                )
                .await
            {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ 無法開始儲存備忘：{error}")),
                    )
                    .await;
            }
            return;
        }
        if let Some(project_id) = action.strip_prefix("project_note_cancel:") {
            let Some(project) = knowledge_side_project(project_id) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這份備忘預覽已失效。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let content = knowledge_catalog()
                .global_action("project_note_cancel")
                .and_then(|action| action.config_string("message_template"))
                .map(|template| template.replace("{source_title}", &project.title))
                .unwrap_or_else(|| project.title.clone());
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content(content)
                            .components(Vec::new()),
                    ),
                )
                .await
            {
                tracing::error!(%error, project = project.source_id, "failed to cancel Project Note preview");
            }
            return;
        }
        if let Some(project_action) = action.strip_prefix("project_note_") {
            let selected = project_action
                .split_once(':')
                .and_then(|(operation, project_id)| {
                    knowledge_side_project(project_id).map(|project| (operation, project))
                });
            let Some((operation, project)) = selected else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(
                                    "⚠️ 這個 Side Project 操作已失效，請重新執行 `/knowledge`。",
                                )
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let modal = match operation {
                "new" => Some(knowledge_project_note_new_modal(project)),
                "search" => Some(knowledge_project_note_search_modal(project)),
                _ => None,
            };
            if let Some(modal) = modal {
                if let Err(error) = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                    .await
                {
                    tracing::error!(%error, operation, project = project.source_id, "failed to open Project Note modal");
                }
                return;
            }
            let Some((title, prompt)) = knowledge_side_project_prompt(project, operation) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 不支援這個 Side Project 操作。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, operation, project = project.source_id, "failed to defer Side Project request");
                return;
            }
            let result = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法開始 Side Project 操作：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 開始處理 {}。", project.title),
            );
            let _ = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        if let Some(source_action) = action.strip_prefix("source_") {
            let selected = source_action
                .split_once(':')
                .and_then(|(operation, source_id)| {
                    knowledge_scheduled_source(source_id).map(|source| (operation, source))
                });
            let Some((operation, source)) = selected else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個排程資料庫操作已失效，請重新執行 `/knowledge`。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if operation == "search" {
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Modal(knowledge_scheduled_source_search_modal(
                            source,
                        )),
                    )
                    .await
                {
                    tracing::error!(%error, source = source.source_id, "failed to open scheduled source search modal");
                }
                return;
            }
            let Some((title, prompt)) = knowledge_scheduled_source_prompt(source, operation) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 不支援這個排程資料庫操作，請重新執行 `/knowledge`。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, operation, source = source.source_id, "failed to defer scheduled source request");
                return;
            }
            let result = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法開始排程資料庫操作：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 開始處理 {}。", source.title),
            );
            let _ = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        if let Some(operation) = action.strip_prefix("reading_list_") {
            if operation == "operations" {
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            knowledge_reading_list_operations_message(),
                        ),
                    )
                    .await
                {
                    tracing::error!(%error, "failed to show Reading List operations");
                }
                return;
            }
            if operation == "search" {
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Modal(knowledge_reading_list_search_modal()),
                    )
                    .await
                {
                    tracing::error!(%error, "failed to open Reading List search modal");
                }
                return;
            }
            if operation == "epub_match" {
                if let Err(error) = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Modal(knowledge_reading_list_epub_match_modal()),
                    )
                    .await
                {
                    tracing::error!(%error, "failed to open Reading List EPUB matcher modal");
                }
                return;
            }
            let Some((title, prompt)) = knowledge_reading_list_prompt(operation) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 不支援這個 Reading List 操作。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, operation, "failed to defer Reading List request");
                return;
            }
            let result = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法開始 Reading List 操作：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 開始處理：{title}。"),
            );
            let _ = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        if let Some(modal) = knowledge_home_modal(action) {
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, action, "failed to open Knowledge Home modal");
            }
            return;
        }
        if action == "project" {
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(knowledge_side_projects_message()),
                )
                .await
            {
                tracing::error!(%error, "failed to show Side Projects");
            }
            return;
        }
        if action == "help" {
            let view = knowledge_catalog().view("help").expect("seeded help view");
            let message = CreateInteractionResponseMessage::new()
                .embed(
                    CreateEmbed::new()
                        .title(view.title.clone())
                        .description(view.description.clone())
                        .colour(view.colour),
                )
                .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
                    "oab_knowledge:home",
                )
                .label("↩ Knowledge Home")
                .style(ButtonStyle::Secondary)])])
                .ephemeral(true);
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Message(message))
                .await;
            return;
        }
        if action == "recent" {
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, "failed to defer recent knowledge request");
                return;
            }
            let Some((title, prompt)) = knowledge_global_prompt("recent", &[], None) else {
                return;
            };
            let result = self
                .submit_knowledge_prompt(ctx, scope, &comp.user, &title, prompt, None, false)
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法開始查詢：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 查詢最近收錄。"),
            );
            let _ = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        let _ = comp
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ 這個知識整理操作已失效，請重新執行 `/knowledge`。")
                        .ephemeral(true),
                ),
            )
            .await;
    }

    async fn handle_knowledge_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if !agent_presentation().knowledge_ui_enabled {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ Knowledge UI is disabled for this agent.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let scope = match self
            .resolve_session_scope(ctx, modal.user.id.get(), modal.user.bot, modal.channel_id)
            .await
        {
            Ok(scope) => scope,
            Err(message) => {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(message)
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        };
        if let Some(bound) = modal.data.custom_id.strip_prefix("oab_kim:") {
            let Some((owner_id, inbox_id, item_index)) = parse_capture_inbox_binding(bound) else {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這筆 Inbox 預覽已失效。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if modal.user.id.get() != owner_id {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🔒 只有這個 Capture Inbox 的發起人可以修改預覽。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let Some(instruction) = modal_input_value(modal, "instruction")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 修改指示不可為空。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = modal.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, %inbox_id, item_index, "failed to defer Capture Inbox modification");
                return;
            }
            let inbox_id = inbox_id.to_string();
            let item_index = item_index.to_string();
            let submitted = [
                ("inbox_id", inbox_id.as_str()),
                ("item_index", item_index.as_str()),
                ("instruction", instruction),
            ];
            let Some((title, prompt)) =
                knowledge_global_prompt("capture_inbox_modify", &submitted, None)
            else {
                return;
            };
            let result = self
                .submit_knowledge_prompt(
                    ctx,
                    scope,
                    &modal.user,
                    &title,
                    prompt,
                    Some("正在依修改指示更新這筆預覽。"),
                    false,
                )
                .await;
            let content = result.map_or_else(
                |error| format!("⚠️ 無法修改 Inbox 預覽：{error}"),
                |thread_id| format!("✅ 已在 <#{thread_id}> 更新這筆預覽。"),
            );
            let _ = modal
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await;
            return;
        }
        let action = modal
            .data
            .custom_id
            .strip_prefix("oab_knowledge_modal:")
            .unwrap_or("");
        let request = if let Some(source_id) = action.strip_prefix("source_search:") {
            knowledge_scheduled_source(source_id)
                .and_then(|source| knowledge_modal_action_prompt(source, "search", modal))
        } else if action == "reading_list_search" {
            knowledge_reading_list()
                .and_then(|source| knowledge_modal_action_prompt(source, "search", modal))
        } else if action == "reading_list_epub_match" {
            knowledge_reading_list()
                .and_then(|source| knowledge_modal_action_prompt(source, "epub_match", modal))
        } else if let Some(project_id) = action.strip_prefix("project_note_new:") {
            knowledge_side_project(project_id)
                .and_then(|project| knowledge_modal_action_prompt(project, "new", modal))
        } else if let Some(project_id) = action.strip_prefix("project_note_search:") {
            knowledge_side_project(project_id)
                .and_then(|project| knowledge_modal_action_prompt(project, "search", modal))
        } else {
            knowledge_global_modal_prompt(action, modal)
        };
        let Some((title, prompt, preview)) = request else {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 必填內容不可為空，請重新操作 Knowledge Home。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        if let Err(error) = modal.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, action, "failed to defer Knowledge Home modal");
            return;
        }
        let result = self
            .submit_knowledge_prompt(
                ctx,
                scope,
                &modal.user,
                &title,
                prompt,
                Some(&preview),
                action == "capture",
            )
            .await;
        let content = result.map_or_else(
            |error| format!("⚠️ 無法開始知識整理：{error}"),
            |thread_id| format!("✅ 已在 <#{thread_id}> 開始處理。"),
        );
        let _ = modal
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await;
    }

    async fn handle_project_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        if let Err(error) = cmd.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, "failed to defer /project response");
            return;
        }

        let content = self
            .handle_project_slash_command(ctx, cmd)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, user_id = %cmd.user.id, "project command rejected");
                format!("⚠️ {error}")
            });
        if let Err(error) = cmd
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await
        {
            tracing::error!(%error, "failed to edit /project response");
        }
    }

    async fn handle_project_slash_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) -> Result<String, String> {
        if !self.project_channels_enabled {
            return Err("Project channel creation is disabled in OpenAB configuration.".into());
        }
        if cmd.user.bot {
            return Err("Bots cannot manage project channels.".into());
        }
        if is_denied_user(
            false,
            self.allow_all_users,
            &self.allowed_users,
            cmd.user.id.get(),
        ) {
            return Err("You are not allowed to use this bot.".into());
        }
        let permissions = cmd
            .member
            .as_ref()
            .and_then(|member| member.permissions)
            .ok_or_else(|| "Run this command inside a Discord server.".to_string())?;
        if !permissions.contains(Permissions::ADMINISTRATOR)
            && !permissions.contains(Permissions::MANAGE_CHANNELS)
        {
            return Err("You need the Manage Channels permission to use this command.".into());
        }
        let guild_id = cmd
            .guild_id
            .ok_or_else(|| "Run this command inside a Discord server.".to_string())?;
        let top = cmd
            .data
            .options
            .first()
            .ok_or_else(|| "Choose a project subcommand.".to_string())?;
        let (action, options) = match &top.value {
            serenity::model::application::CommandDataOptionValue::SubCommand(options) => {
                (top.name.as_str(), options.as_slice())
            }
            serenity::model::application::CommandDataOptionValue::SubCommandGroup(group)
                if top.name == "access" =>
            {
                let command = group
                    .first()
                    .ok_or_else(|| "Choose access add or remove.".to_string())?;
                let options = match &command.value {
                    serenity::model::application::CommandDataOptionValue::SubCommand(options) => {
                        options.as_slice()
                    }
                    _ => return Err("Invalid project access subcommand.".into()),
                };
                let action = match command.name.as_str() {
                    "add" => "access-add",
                    "remove" => "access-remove",
                    _ => return Err("Unknown project access subcommand.".into()),
                };
                (action, options)
            }
            _ => return Err("Invalid project subcommand.".into()),
        };

        match action {
            "create" => {
                let raw_alias = options
                    .iter()
                    .find(|option| option.name == "workspace")
                    .and_then(|option| option.value.as_str())
                    .ok_or_else(|| "A workspace alias is required.".to_string())?;
                let alias = raw_alias.trim().trim_start_matches('@');
                if alias.is_empty() {
                    return Err("Workspace alias cannot be empty.".into());
                }
                let aliases = self.router.workspace_aliases();
                if !aliases.contains_key(alias) {
                    return Err(format!(
                        "Unknown workspace {}. Use `/workspace list` to see available aliases.",
                        inline_code(&format!("@{alias}"))
                    ));
                }
                if let Some(existing) = self
                    .project_registry
                    .binding_for_alias(guild_id.get(), alias)
                {
                    return Err(format!(
                        "Workspace {} already uses <#{}>.",
                        inline_code(&format!("@{alias}")),
                        existing.channel_id
                    ));
                }

                let requested_name = options
                    .iter()
                    .find(|option| option.name == "name")
                    .and_then(|option| option.value.as_str())
                    .unwrap_or(alias);
                let channel_name = sanitize_project_channel_name(requested_name);
                let access_role_id = options
                    .iter()
                    .find(|option| option.name == "role")
                    .and_then(|option| option.value.as_role_id());
                let category_id = self.project_category_id.ok_or_else(|| {
                    "Project category is missing from OpenAB configuration.".to_string()
                })?;

                let access = project_channel_access_permissions();
                let mut overwrites = vec![
                    PermissionOverwrite {
                        allow: Permissions::empty(),
                        deny: Permissions::VIEW_CHANNEL,
                        kind: PermissionOverwriteType::Role(guild_id.everyone_role()),
                    },
                    PermissionOverwrite {
                        allow: access,
                        deny: Permissions::empty(),
                        kind: PermissionOverwriteType::Member(cmd.user.id),
                    },
                    PermissionOverwrite {
                        allow: access,
                        deny: Permissions::empty(),
                        kind: PermissionOverwriteType::Member(ctx.cache.current_user().id),
                    },
                ];
                if let Some(role_id) = access_role_id {
                    overwrites.push(PermissionOverwrite {
                        allow: access,
                        deny: Permissions::empty(),
                        kind: PermissionOverwriteType::Role(role_id),
                    });
                }

                let audit_reason = format!("OpenAB project channel for @{alias}");
                let builder = CreateChannel::new(&channel_name)
                    .category(ChannelId::new(category_id))
                    .topic(format!("OpenAB project: @{alias}"))
                    .permissions(overwrites)
                    .audit_log_reason(&audit_reason);
                let channel = guild_id
                    .create_channel(&ctx.http, builder)
                    .await
                    .map_err(|error| {
                        format!(
                            "Could not create the Discord channel. Check the category ID and the bot's Manage Channels/Manage Roles permissions: {error}"
                        )
                    })?;

                let binding = ProjectBinding {
                    guild_id: guild_id.get(),
                    channel_id: channel.id.get(),
                    workspace_alias: alias.to_string(),
                    created_by: cmd.user.id.get(),
                    access_role_id: None,
                    access_user_ids: Vec::new(),
                    access_role_ids: access_role_id.map(|id| vec![id.get()]).unwrap_or_default(),
                    home_message_id: None,
                    created_at: chrono::Utc::now(),
                };
                if let Err(error) = self.project_registry.add(binding.clone()) {
                    if let Err(delete_error) = channel.id.delete(&ctx.http).await {
                        tracing::error!(%delete_error, channel_id = %channel.id, "failed to roll back unregistered project channel");
                    }
                    return Err(format!(
                        "Could not save the project mapping; the new channel was rolled back: {error}"
                    ));
                }
                self.router.bind_workspace_channel(
                    "discord",
                    &channel.id.to_string(),
                    &format!("@{alias}"),
                );

                if let Err(error) = self.upsert_project_home(ctx, &binding).await {
                    tracing::warn!(%error, channel_id = %channel.id, "failed to upsert Project Home");
                }

                Ok(format!(
                    "✅ Created private project channel <#{}> for {}. Open it and send the first task to start a dedicated thread.",
                    channel.id,
                    inline_code(&format!("@{alias}"))
                ))
            }
            "list" => {
                let entries = self.project_registry.list_guild(guild_id.get());
                if entries.is_empty() {
                    return Ok("📁 No managed project channels in this server.".into());
                }
                let mut lines = vec!["📁 **Managed project channels**".to_string()];
                lines.extend(entries.iter().map(|binding| {
                    format!(
                        "• <#{}> — {}",
                        binding.channel_id,
                        inline_code(&format!("@{}", binding.workspace_alias))
                    )
                }));
                Ok(truncate_for_discord(&lines.join("\n"), 1900))
            }
            "status" | "home" | "remove" | "access-add" | "access-remove" => {
                let channel = cmd
                    .channel_id
                    .to_channel(&ctx.http)
                    .await
                    .map_err(|error| format!("Could not inspect this channel: {error}"))?;
                let project_channel_id = match channel {
                    serenity::model::channel::Channel::Guild(channel)
                        if channel.thread_metadata.is_some() =>
                    {
                        channel.parent_id.map(|id| id.get()).ok_or_else(|| {
                            "This thread does not have a parent project channel.".to_string()
                        })?
                    }
                    serenity::model::channel::Channel::Guild(_) => cmd.channel_id.get(),
                    _ => return Err("Run this command in a server channel or thread.".into()),
                };

                if action == "home" {
                    let binding = self
                        .project_registry
                        .binding_for_channel(project_channel_id)
                        .filter(|binding| binding.guild_id == guild_id.get())
                        .ok_or_else(|| {
                            "This channel is not managed by the project registry.".to_string()
                        })?;
                    let created = self.upsert_project_home(ctx, &binding).await?;
                    return Ok(format!(
                        "✅ {} Project Home in <#{project_channel_id}>.",
                        if created { "Posted" } else { "Updated" }
                    ));
                }

                if action == "status" {
                    let binding = self
                        .project_registry
                        .binding_for_channel(project_channel_id)
                        .ok_or_else(|| {
                            "This channel is not managed by the project registry.".to_string()
                        })?;
                    let users = binding
                        .access_user_ids
                        .iter()
                        .map(|id| format!("<@{id}>"))
                        .collect::<Vec<_>>();
                    let roles = binding
                        .access_role_ids
                        .iter()
                        .map(|id| format!("<@&{id}>"))
                        .collect::<Vec<_>>();
                    let access = users.into_iter().chain(roles).collect::<Vec<_>>();
                    let access = if access.is_empty() {
                        "_Creator only_".to_string()
                    } else {
                        access.join(", ")
                    };
                    return Ok(truncate_for_discord(
                        &format!(
                            "📁 **Project status**\nChannel: <#{}>\nWorkspace: {}\nCreated by: <@{}>\nAdditional access: {access}",
                            binding.channel_id,
                            inline_code(&format!("@{}", binding.workspace_alias)),
                            binding.created_by
                        ),
                        1900,
                    ));
                }

                if action == "access-add" || action == "access-remove" {
                    let binding = self
                        .project_registry
                        .binding_for_channel(project_channel_id)
                        .filter(|binding| binding.guild_id == guild_id.get())
                        .ok_or_else(|| {
                            "This channel is not managed by the project registry.".to_string()
                        })?;
                    let user_id = options
                        .iter()
                        .find(|option| option.name == "user")
                        .and_then(|option| option.value.as_user_id());
                    let role_id = options
                        .iter()
                        .find(|option| option.name == "role")
                        .and_then(|option| option.value.as_role_id());
                    if user_id.is_some() == role_id.is_some() {
                        return Err("Choose exactly one user or one role.".into());
                    }

                    let (target, overwrite_type, mention) = if let Some(user_id) = user_id {
                        if user_id == ctx.cache.current_user().id {
                            return Err("The OpenAB bot access entry cannot be changed.".into());
                        }
                        if action == "access-remove" && user_id.get() == binding.created_by {
                            return Err("The project creator cannot be removed.".into());
                        }
                        (
                            ProjectAccessTarget::User(user_id.get()),
                            PermissionOverwriteType::Member(user_id),
                            format!("<@{}>", user_id.get()),
                        )
                    } else {
                        let role_id = role_id.unwrap();
                        if role_id == guild_id.everyone_role() {
                            return Err("The @everyone role cannot be changed.".into());
                        }
                        (
                            ProjectAccessTarget::Role(role_id.get()),
                            PermissionOverwriteType::Role(role_id),
                            format!("<@&{}>", role_id.get()),
                        )
                    };
                    let registered = match target {
                        ProjectAccessTarget::User(id) => binding.access_user_ids.contains(&id),
                        ProjectAccessTarget::Role(id) => binding.access_role_ids.contains(&id),
                    };
                    if action == "access-add" && registered {
                        return Err(format!("{mention} already has registered project access."));
                    }
                    if action == "access-remove" && !registered {
                        return Err(format!("{mention} is not in the project access list."));
                    }

                    if action == "access-add" {
                        ChannelId::new(project_channel_id)
                            .create_permission(
                                &ctx.http,
                                PermissionOverwrite {
                                    allow: project_channel_access_permissions(),
                                    deny: Permissions::empty(),
                                    kind: overwrite_type,
                                },
                            )
                            .await
                            .map_err(|error| {
                                format!("Could not grant Discord channel access: {error}")
                            })?;
                        let updated = match self.project_registry.add_access(
                            guild_id.get(),
                            project_channel_id,
                            target,
                        ) {
                            Ok(updated) => updated,
                            Err(error) => {
                                let _ = ChannelId::new(project_channel_id)
                                    .delete_permission(&ctx.http, overwrite_type)
                                    .await;
                                return Err(format!("Could not save project access: {error}"));
                            }
                        };
                        if let Err(error) = self.upsert_project_home(ctx, &updated).await {
                            tracing::warn!(%error, project_channel_id, "failed to refresh Project Home access");
                        }
                        return Ok(format!(
                            "✅ Granted {mention} access to <#{project_channel_id}>."
                        ));
                    }

                    ChannelId::new(project_channel_id)
                        .delete_permission(&ctx.http, overwrite_type)
                        .await
                        .map_err(|error| {
                            format!("Could not revoke Discord channel access: {error}")
                        })?;
                    let updated = match self.project_registry.remove_access(
                        guild_id.get(),
                        project_channel_id,
                        target,
                    ) {
                        Ok(updated) => updated,
                        Err(error) => {
                            let _ = ChannelId::new(project_channel_id)
                                .create_permission(
                                    &ctx.http,
                                    PermissionOverwrite {
                                        allow: project_channel_access_permissions(),
                                        deny: Permissions::empty(),
                                        kind: overwrite_type,
                                    },
                                )
                                .await;
                            return Err(format!("Could not save project access: {error}"));
                        }
                    };
                    if let Err(error) = self.upsert_project_home(ctx, &updated).await {
                        tracing::warn!(%error, project_channel_id, "failed to refresh Project Home access");
                    }
                    return Ok(format!(
                        "✅ Revoked {mention} access from <#{project_channel_id}>."
                    ));
                }

                let removed = self
                    .project_registry
                    .remove(guild_id.get(), project_channel_id)
                    .map_err(|error| format!("Could not save the registry update: {error}"))?
                    .ok_or_else(|| {
                        "This channel is not managed by the project registry.".to_string()
                    })?;
                self.router
                    .unbind_workspace_channel("discord", &project_channel_id.to_string());
                if let Err(error) = self.task_registry.remove_project(project_channel_id) {
                    tracing::warn!(%error, project_channel_id, "failed to remove project task metadata");
                }
                Ok(format!(
                    "✅ Unlinked <#{}> from {}. The Discord channel and repository were not deleted.",
                    project_channel_id,
                    inline_code(&format!("@{}", removed.workspace_alias))
                ))
            }
            _ => Err("Unknown project subcommand.".into()),
        }
    }

    async fn resolve_command_scope(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) -> Result<DiscordCommandScope, String> {
        self.resolve_session_scope(ctx, cmd.user.id.get(), cmd.user.bot, cmd.channel_id)
            .await
    }

    pub(crate) async fn resolve_session_scope(
        &self,
        ctx: &Context,
        user_id: u64,
        user_is_bot: bool,
        channel_id: ChannelId,
    ) -> Result<DiscordCommandScope, String> {
        if user_is_bot {
            return Err("🤖 Bots cannot use session management commands.".to_string());
        }
        if is_denied_user(false, self.allow_all_users, &self.allowed_users, user_id) {
            return Err("🚫 You are not allowed to use this bot.".to_string());
        }

        let effective_allowed_channels = self.effective_allowed_channels();
        let parent_id = match channel_id.to_channel(&ctx.http).await {
            Ok(serenity::model::channel::Channel::Guild(channel)) => {
                let parent_id = if channel.thread_metadata.is_some() {
                    channel.parent_id.map(|id| id.get())
                } else {
                    None
                };
                let allowed = session_command_channel_allowed(
                    channel_id.get(),
                    parent_id,
                    &effective_allowed_channels,
                    self.allow_all_channels,
                );
                if !allowed {
                    return Err(
                        "⚠️ Run this command inside an allowed Discord channel or thread."
                            .to_string(),
                    );
                }
                parent_id
            }
            Ok(serenity::model::channel::Channel::Private(_)) if self.allow_dm => None,
            Ok(serenity::model::channel::Channel::Private(_)) => {
                return Err("⚠️ Discord DMs are disabled for this bot.".to_string());
            }
            Ok(_) => {
                return Err(
                    "⚠️ Run this command inside an allowed Discord channel or thread.".to_string(),
                );
            }
            Err(error) => {
                warn!(%channel_id, %error, "failed to resolve slash command channel");
                return Err("⚠️ Could not inspect this Discord channel. Try again.".to_string());
            }
        };

        Ok(DiscordCommandScope {
            session_key: format!("discord:{}", channel_id.get()),
            channel_ref: ChannelRef {
                platform: "discord".into(),
                channel_id: channel_id.to_string(),
                thread_id: None,
                parent_id: parent_id.map(|id| id.to_string()),
                origin_event_id: None,
            },
        })
    }

    async fn handle_workspace_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let scope = match self.resolve_command_scope(ctx, cmd).await {
            Ok(scope) => scope,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(message)
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
        };

        let aliases = self.router.workspace_aliases();
        let channel_default = self.router.channel_workspace_spec(&scope.channel_ref);
        let subcommand = cmd
            .data
            .options
            .first()
            .map(|option| option.name.as_str())
            .unwrap_or("status");
        let content = match subcommand {
            "list" => format_workspace_list(&aliases, channel_default.as_deref()),
            _ => {
                let snapshot = self
                    .router
                    .pool()
                    .session_snapshot(&scope.session_key)
                    .await;
                format_workspace_status(&snapshot, channel_default.as_deref(), &aliases)
            }
        };

        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content(content)
                .ephemeral(true),
        );
        if let Err(error) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(%error, "failed to respond to /workspace command");
        }
    }

    async fn attach_cursor_chat_request(
        &self,
        ctx: &Context,
        channel_id: ChannelId,
        chat_id: &str,
        title: &str,
        created_by: u64,
    ) -> Result<String, String> {
        let (binding, is_thread) = self.project_binding_for_channel(ctx, channel_id).await?;
        let project_channel_id = binding.channel_id;
        let workspace = self
            .router
            .workspace_aliases()
            .get(&binding.workspace_alias)
            .cloned()
            .ok_or_else(|| "Project workspace 目前未設定。".to_string())?;

        if is_thread {
            let checkpoint = crate::cursor_session::attach_cursor_chat(
                self.router.pool().as_ref(),
                chat_id,
                std::path::Path::new(&workspace),
                &channel_id.get().to_string(),
            )
            .await
            .map_err(|error| friendly_attach_error(&error.to_string()))?;
            let adapter = self.discord_adapter(ctx);
            let thread = ChannelRef {
                platform: "discord".into(),
                channel_id: channel_id.get().to_string(),
                thread_id: None,
                parent_id: Some(project_channel_id.to_string()),
                origin_event_id: None,
            };
            if let Err(error) = adapter
                .send_message(
                    &thread,
                    &format!(
                        "✅ Cursor session `{}` is attached to **@{}**. Send the next message here to continue the same chat.",
                        checkpoint.session_id, binding.workspace_alias
                    ),
                )
                .await
            {
                tracing::warn!(%error, %channel_id, "session attached but confirmation failed");
            }
            self.ensure_task(ctx, &binding, channel_id.get(), title, created_by)
                .await?;
            return Ok(format!(
                "✅ Cursor chat `{}` 已綁定到 <#{}>，請在該 thread 傳送下一則訊息繼續。",
                checkpoint
                    .session_id
                    .get(..8)
                    .unwrap_or(&checkpoint.session_id),
                channel_id.get()
            ));
        }

        let adapter = self.discord_adapter(ctx);
        let thread = crate::cursor_session::publish_cursor_chat(
            adapter.as_ref(),
            self.router.pool().as_ref(),
            &binding,
            std::path::Path::new(&workspace),
            chat_id,
            title,
        )
        .await
        .map_err(|error| friendly_attach_error(&error.to_string()))?;
        self.ensure_task(
            ctx,
            &binding,
            thread
                .channel_id
                .parse()
                .map_err(|_| "Invalid Discord thread ID")?,
            title,
            created_by,
        )
        .await?;
        Ok(format!(
            "✅ Cursor chat 已發佈到 <#{}>，請到該 thread 繼續。",
            thread.channel_id
        ))
    }

    async fn handle_session_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let scope = match self.resolve_command_scope(ctx, cmd).await {
            Ok(scope) => scope,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(message)
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
        };

        let top = cmd.data.options.first();
        let subcommand = top.map(|option| option.name.as_str()).unwrap_or("status");
        let options = top
            .and_then(|option| match &option.value {
                serenity::model::application::CommandDataOptionValue::SubCommand(options) => {
                    Some(options.as_slice())
                }
                _ => None,
            })
            .unwrap_or(&[]);
        if subcommand == "attach" {
            if !agent_presentation().local_publish_enabled {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!(
                            "⚠️ {} does not support publishing local chats.",
                            agent_presentation().name
                        ))
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
            let chat_id = options
                .iter()
                .find(|option| option.name == "chat_id")
                .and_then(|option| option.value.as_str())
                .unwrap_or("");
            let title = options
                .iter()
                .find(|option| option.name == "title")
                .and_then(|option| option.value.as_str())
                .unwrap_or("Cursor handoff");
            if let Err(error) = cmd.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, "failed to defer /session attach response");
                return;
            }
            let content = self
                .attach_cursor_chat_request(ctx, cmd.channel_id, chat_id, title, cmd.user.id.get())
                .await
                .unwrap_or_else(|error| format!("⚠️ 無法 attach Cursor chat：{error}"));
            if let Err(error) = cmd
                .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
                .await
            {
                tracing::error!(%error, "failed to edit /session attach response");
            }
            return;
        }
        if subcommand == "status" {
            let snapshot = self
                .router
                .pool()
                .session_snapshot(&scope.session_key)
                .await;
            let task = self.task_registry.task_for_thread(cmd.channel_id.get());
            let config = self.router.pool().config_view(&scope.session_key).await;
            let response = CreateInteractionResponse::Message(
                session_control_message(
                    &snapshot,
                    &self.router.workspace_aliases(),
                    cmd.channel_id.get(),
                    task.as_ref(),
                    None,
                    &config,
                )
                .ephemeral(true),
            );
            if let Err(error) = cmd.create_response(&ctx.http, response).await {
                tracing::error!(%error, "failed to respond to /session status");
            }
            return;
        }

        if let Err(error) = cmd.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, subcommand, "failed to defer /session command");
            return;
        }

        let mut task_state_update = None;
        if subcommand == "detach" && !agent_presentation().local_handoff_enabled {
            let _ = cmd
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new().content(format!(
                        "⚠️ {} does not support local session handoff.",
                        agent_presentation().name
                    )),
                )
                .await;
            return;
        }
        let content = if subcommand == "close" {
            let dropped = self
                .dispatcher
                .cancel_buffered_thread("discord", &cmd.channel_id.get().to_string());
            match self.router.pool().reset_session(&scope.session_key).await {
                Ok(()) if dropped > 0 => {
                    task_state_update = Some(TaskState::Closed);
                    session_closed_note(dropped)
                }
                Ok(()) => {
                    task_state_update = Some(TaskState::Closed);
                    session_closed_note(0)
                }
                Err(_) if dropped > 0 => {
                    format!("🧹 Dropped {dropped} buffered message(s). No session state was open.")
                }
                Err(_) => "⚠️ No session state to close in this channel or thread.".to_string(),
            }
        } else if subcommand == "detach" {
            match self.router.pool().detach_session(&scope.session_key).await {
                Ok(()) => {
                    task_state_update = Some(TaskState::Cursor);
                    concat!(
                        "✅ Session detached and ready for local resume. ",
                        "Do not send another Discord message until the local ACP client exits; ",
                        "the next Discord message will then restore the updated session."
                    )
                    .to_string()
                }
                Err(error) => format!("⚠️ Could not detach session: {error}"),
            }
        } else {
            "⚠️ Unknown session command.".to_string()
        };

        if matches!(&task_state_update, Some(TaskState::Closed)) {
            self.report_session_event(cmd.channel_id.get(), "closed")
                .await;
        }
        if let Some(state) = task_state_update {
            if let Ok(task) = self.task_registry.set_state(cmd.channel_id.get(), state) {
                if let Some(binding) = self
                    .project_registry
                    .binding_for_channel(task.project_channel_id)
                {
                    let _ = self.upsert_project_home(ctx, &binding).await;
                }
            }
        }

        if let Err(error) = cmd
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await
        {
            tracing::error!(%error, "failed to respond to /session command");
        }
    }

    async fn handle_session_control(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let scope = match self
            .resolve_session_scope(ctx, comp.user.id.get(), comp.user.bot, comp.channel_id)
            .await
        {
            Ok(scope) => scope,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(message)
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
        };
        let action = comp
            .data
            .custom_id
            .strip_prefix("oab_session:")
            .unwrap_or("");

        if action == "detach" && !agent_presentation().local_handoff_enabled {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ {} does not support local session handoff.",
                        agent_presentation().name
                    ))
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        if action == "close" {
            let confirmation = CreateInteractionResponseMessage::new()
                .content(session_close_confirmation())
                .components(vec![CreateActionRow::Buttons(vec![
                    CreateButton::new("oab_session:confirm_close_archive")
                        .label("Close & archive")
                        .style(ButtonStyle::Danger),
                    CreateButton::new("oab_session:confirm_close_only")
                        .label("Close session only")
                        .style(ButtonStyle::Secondary),
                    CreateButton::new("oab_session:refresh")
                        .label("Keep session")
                        .style(ButtonStyle::Secondary),
                ])])
                .ephemeral(true);
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Message(confirmation))
                .await
            {
                tracing::error!(%error, "failed to show session close confirmation");
            }
            return;
        }

        if let Err(error) = comp.defer(&ctx.http).await {
            tracing::error!(%error, action, "failed to defer session control");
            return;
        }

        let mut task_state_update = None;
        let mut archive_after_close = false;
        let mut stopped = false;
        let mut note = match action {
            "refresh" => None,
            "cancel" => Some(
                match self.router.pool().cancel_session(&scope.session_key).await {
                    Ok(()) => {
                        stopped = true;
                        "🛑 Stop signal sent. The session remains available.".to_string()
                    }
                    Err(error) => format!("⚠️ Could not stop the current task: {error}"),
                },
            ),
            "detach" => Some(
                match self.router.pool().detach_session(&scope.session_key).await {
                    Ok(()) => {
                        task_state_update = Some(TaskState::Cursor);
                        format!(
                        "✅ Ready for Cursor on the host. Run `make session-resume-sync THREAD_ID={}`. Do not send Discord messages until the synchronized shell exits.",
                        comp.channel_id.get()
                    )
                    }
                    Err(error) => format!("⚠️ Could not detach session: {error}"),
                },
            ),
            "confirm_close_archive" | "confirm_close_only" => {
                let dropped = self
                    .dispatcher
                    .cancel_buffered_thread("discord", &comp.channel_id.get().to_string());
                Some(
                    match self.router.pool().reset_session(&scope.session_key).await {
                        Ok(()) if dropped > 0 => {
                            task_state_update = Some(TaskState::Closed);
                            archive_after_close = action == "confirm_close_archive";
                            session_closed_note(dropped)
                        }
                        Ok(()) => {
                            task_state_update = Some(TaskState::Closed);
                            archive_after_close = action == "confirm_close_archive";
                            session_closed_note(0)
                        }
                        Err(_) if dropped > 0 => format!(
                            "🧹 Dropped {dropped} buffered message(s). No session state was open."
                        ),
                        Err(_) => "⚠️ No session state was open.".to_string(),
                    },
                )
            }
            _ => Some(
                "⚠️ This session control is no longer available. Run `/session status` again."
                    .to_string(),
            ),
        };

        if stopped {
            self.report_session_event(comp.channel_id.get(), "stopped")
                .await;
        }
        if matches!(&task_state_update, Some(TaskState::Closed)) {
            self.report_session_event(comp.channel_id.get(), "closed")
                .await;
        }

        let snapshot = self
            .router
            .pool()
            .session_snapshot(&scope.session_key)
            .await;
        let current_task = self.task_registry.task_for_thread(comp.channel_id.get());
        if task_state_update.is_none() {
            task_state_update = current_task
                .as_ref()
                .and_then(|task| reconciled_handoff_task_state(task.state, &snapshot));
        }
        let task = match task_state_update {
            Some(state) => self
                .task_registry
                .set_state(comp.channel_id.get(), state)
                .ok()
                .or(current_task),
            None => current_task,
        };
        if task_state_update.is_some() {
            if let Some(task) = task.as_ref() {
                if task
                    .status_message_id
                    .is_some_and(|message_id| message_id != comp.message.id.get())
                {
                    if let Some(message_id) = task.status_message_id {
                        let _ = ChannelId::new(task.thread_id)
                            .edit_message(
                                &ctx.http,
                                MessageId::new(message_id),
                                task_status_edit(task),
                            )
                            .await;
                    }
                }
            }
            if let Some(binding) = task.as_ref().and_then(|task| {
                self.project_registry
                    .binding_for_channel(task.project_channel_id)
            }) {
                if let Err(error) = self.upsert_project_home(ctx, &binding).await {
                    tracing::warn!(%error, "failed to refresh Project Home after session control");
                }
            }
        }
        if archive_after_close {
            let archive_note = match archive_discord_thread(&ctx.http, comp.channel_id.get()).await
            {
                Ok(()) => "Discord thread archived.".to_string(),
                Err(error) => {
                    tracing::warn!(%error, thread_id = comp.channel_id.get(), "session closed but thread archive failed");
                    "⚠️ Session was closed, but the Discord thread could not be archived. Check the bot's Manage Threads permission."
                        .to_string()
                }
            };
            note = Some(match note {
                Some(value) => format!("{value}\n{archive_note}"),
                None => archive_note,
            });
        }
        let message = match task {
            Some(task) => task_status_interaction_edit(&task, note),
            None => session_control_edit(
                &snapshot,
                &self.router.workspace_aliases(),
                comp.channel_id.get(),
                None,
                note,
                &self.router.pool().config_view(&scope.session_key).await,
            ),
        };
        if let Err(error) = comp.edit_response(&ctx.http, message).await {
            tracing::error!(%error, action, "failed to update session control");
        }
    }

    /// Post a request into the task thread and hand it to the dispatcher.
    ///
    /// The guard is "can this session still take a request", not "is the state
    /// exactly what the card showed": moving between Queued, Running and Ready
    /// while the modal was open changes only whether the request runs now or
    /// waits in the queue, which is the same thing that happens to a message
    /// typed by hand. Buttons that genuinely require one state (Retry needs
    /// Failed) are gated where they are rendered and handled.
    async fn submit_task_prompt(
        &self,
        ctx: &Context,
        task: &TaskRecord,
        user: &serenity::model::user::User,
        prompt: String,
    ) -> Result<(), String> {
        let current = self
            .task_registry
            .task_for_thread(task.thread_id)
            .ok_or_else(|| "Task metadata is no longer available.".to_string())?;
        if !accepts_session_request(current.state) {
            return Err(
                "This session is no longer accepting requests. Refresh the card and try again."
                    .to_string(),
            );
        }
        self.task_registry
            .record_prompt(task.thread_id, &prompt)
            .map_err(|error| format!("Could not save retry request: {error}"))?;
        let preview = suppress_mentions(&truncate_for_discord(&prompt, 1800));
        let user_id = user.id.get();
        let trigger = ChannelId::new(task.thread_id)
            .send_message(
                &ctx.http,
                CreateMessage::new()
                    .content(format!("👤 **Request from <@{user_id}>**\n{preview}")),
            )
            .await
            .map_err(|error| format!("Could not post request to the task thread: {error}"))?;
        let thread_channel = ChannelRef {
            platform: "discord".into(),
            channel_id: task.thread_id.to_string(),
            thread_id: None,
            parent_id: Some(task.project_channel_id.to_string()),
            origin_event_id: None,
        };
        let trigger_ref = MessageRef {
            channel: thread_channel.clone(),
            message_id: trigger.id.to_string(),
        };
        let sender = build_sender_context(
            &user_id.to_string(),
            &user.name,
            user.global_name.as_deref().unwrap_or(&user.name),
            &task.thread_id.to_string(),
            Some(&task.project_channel_id.to_string()),
            false,
            &chrono::Utc::now().to_rfc3339(),
            &trigger.id.to_string(),
            &ctx.cache.current_user().id.to_string(),
        );
        let dispatcher = self.dispatcher.clone();
        let adapter = self.discord_adapter(ctx);
        tokio::spawn(async move {
            let _ = adapter
                .update_task_lifecycle(&thread_channel, TaskLifecycleEvent::Enqueued)
                .await;
            let thread_key =
                dispatcher.key("discord", &thread_channel.channel_id, &sender.sender_id);
            let buf_msg = crate::dispatch::BufferedMessage {
                sender_json: serde_json::to_string(&sender).unwrap_or_default(),
                sender_name: sender.sender_name,
                estimated_tokens: crate::dispatch::estimate_tokens(&prompt, &[]),
                prompt,
                extra_blocks: Vec::new(),
                trigger_msg: trigger_ref,
                arrived_at: std::time::Instant::now(),
                other_bot_present: false,
                recipient: None,
            };
            if let Err(error) = dispatcher
                .submit(thread_key, thread_channel.clone(), adapter.clone(), buf_msg)
                .await
            {
                let _ = adapter
                    .update_task_lifecycle(
                        &thread_channel,
                        TaskLifecycleEvent::Failed {
                            message: error.to_string(),
                        },
                    )
                    .await;
            }
        });
        Ok(())
    }

    async fn handle_task_control(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有操作這個 task 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let Some(task) = self.task_registry.task_for_thread(comp.channel_id.get()) else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Task metadata is unavailable. Refresh Project Home.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        let action = comp.data.custom_id.strip_prefix("oab_task:").unwrap_or("");
        if action == "actions" || action == "commands" {
            // Mirrors the buttons: a repository command needs nothing from the
            // session, a quick action needs a session that can take a request.
            let allowed = if action == "commands" {
                offers_repository_commands(task.state)
            } else {
                accepts_session_request(task.state)
            };
            if !allowed {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ Task state changed. Refresh the card and try again.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let Some(binding) = self
                .project_registry
                .binding_for_channel(task.project_channel_id)
            else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This task is no longer linked to an OpenAB project.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let message = if action == "actions" {
                let actions = self.project_actions_for(&binding.workspace_alias);
                task_actions_message(&task, &actions)
            } else {
                let commands = self.project_commands_for(&binding.workspace_alias);
                task_commands_message(&task, &commands)
            };
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Message(message))
                .await
            {
                tracing::error!(%error, action, "failed to show current task shortcuts");
            }
            return;
        }
        if action == "continue" || action == "edit" {
            let expected = if action == "edit" {
                TaskState::Failed
            } else {
                TaskState::Ready
            };
            if task.state != expected {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ Task state changed. Refresh the card and try again.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let modal = task_prompt_modal(
                action,
                (action == "edit")
                    .then_some(task.last_prompt.as_deref())
                    .flatten(),
            );
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, action, "failed to open task prompt modal");
            }
            return;
        }
        if action == "error" {
            let error = task
                .last_error
                .as_deref()
                .unwrap_or("No error details were recorded for this task.");
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(
                        CreateEmbed::new()
                            .title("🔍 Error details")
                            .description(truncate_for_discord(error, 3900))
                            .colour(0xE74C3C)
                            .footer(CreateEmbedFooter::new(
                                "Retry, edit the request, or continue in Cursor",
                            )),
                    )
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        if action != "retry" || task.state != TaskState::Failed {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This task control is no longer available.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let Some(prompt) = task.last_prompt.clone() else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ No retryable text request was recorded. Use Edit and retry.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, "failed to defer task retry");
            return;
        }
        let result = self
            .submit_task_prompt(ctx, &task, &comp.user, prompt)
            .await;
        let content = result.map_or_else(
            |error| format!("⚠️ Could not retry: {error}"),
            |()| format!("✅ Retry queued in <#{}>.", task.thread_id),
        );
        let _ = comp
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await;
    }

    async fn handle_task_prompt_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if modal.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                modal.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有操作這個 task 的權限。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        // All three prompt modals (continue, edit and retry, quick action) now
        // submit through the same path, so the custom_id suffix no longer
        // selects behaviour and is not read here.
        let Some(task) = self.task_registry.task_for_thread(modal.channel_id.get()) else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Task metadata is unavailable.")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        };
        let prompt = modal_input_value(modal, "prompt")
            .map(str::trim)
            .unwrap_or("");
        if prompt.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Request cannot be empty.")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        if let Err(error) = modal.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, "failed to defer task prompt modal");
            return;
        }
        let result = self
            .submit_task_prompt(ctx, &task, &modal.user, prompt.to_string())
            .await;
        let content = result.map_or_else(
            |error| format!("⚠️ Could not submit request: {error}"),
            |()| format!("✅ Request queued in <#{}>.", task.thread_id),
        );
        let _ = modal
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await;
    }

    async fn handle_cron_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let content = if comp.user.bot {
            Some("🤖 Bots cannot use schedule controls.".to_string())
        } else if is_denied_user(
            false,
            self.allow_all_users,
            &self.allowed_users,
            comp.user.id.get(),
        ) {
            Some("🚫 You are not allowed to use this bot.".to_string())
        } else {
            None
        };
        if let Some(content) = content {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let Some(binding) = self
            .project_registry
            .binding_for_channel(comp.channel_id.get())
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This channel is no longer linked to an OpenAB project.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };

        let rest = comp.data.custom_id.strip_prefix("oab_cron:").unwrap_or("");
        let (action, job_id) = rest
            .split_once(':')
            .map(|(action, id)| (action, id.trim()))
            .unwrap_or(("", ""));
        if job_id.is_empty()
            || job_id.contains(':')
            || !job_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Unknown schedule control.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let Some(job) = self
            .cron_jobs
            .iter()
            .find(|job| job.sticky_key() == Some(job_id))
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ That schedule no longer exists.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        if !job_applies_to_project(
            job,
            &binding.workspace_alias,
            &binding.channel_id.to_string(),
        ) {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ That schedule belongs to another project.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        match action {
            "toggle" => {
                let next = !self.cron_toggles.effective_enabled(job);
                if let Err(error) = self.cron_toggles.set_enabled(job_id, next) {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⚠️ Could not save schedule toggle: {error}"))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
                info!(
                    id = job_id,
                    enabled = next,
                    user = comp.user.id.get(),
                    "discord cron toggle"
                );
                let views = self.cron_views_for(&binding);
                let response =
                    CreateInteractionResponse::UpdateMessage(schedules_message(&binding, &views));
                if let Err(error) = comp.create_response(&ctx.http, response).await {
                    tracing::error!(%error, "failed to refresh schedules after toggle");
                }
            }
            "run" => {
                let label = cron_job_label(job, &self.project_actions);
                let content = match &self.cron_run_now {
                    Some(tx) => match tx.send(job_id.to_string()) {
                        Ok(()) => {
                            info!(
                                id = job_id,
                                user = comp.user.id.get(),
                                "discord cron run-now"
                            );
                            format!(
                                "✅ 已送出 **{label}**。結果會寫在這個 project 的 sticky thread。"
                            )
                        }
                        Err(_) => "⚠️ 排程器目前無法執行，請查看 openab-cursor logs。".into(),
                    },
                    None => "⚠️ 排程器未啟動。".into(),
                };
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(content)
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
            }
            _ => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ Unknown schedule control.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
            }
        }
    }

    async fn handle_project_component(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let content = if comp.user.bot {
            Some("🤖 Bots cannot use project controls.".to_string())
        } else if is_denied_user(
            false,
            self.allow_all_users,
            &self.allowed_users,
            comp.user.id.get(),
        ) {
            Some("🚫 You are not allowed to use this bot.".to_string())
        } else {
            None
        };
        if let Some(content) = content {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let Some(binding) = self
            .project_registry
            .binding_for_channel(comp.channel_id.get())
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This channel is no longer linked to an OpenAB project.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        let action = comp
            .data
            .custom_id
            .strip_prefix("oab_project:")
            .unwrap_or("");
        if action == "sessions" {
            if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
                tracing::error!(%error, "failed to defer project Session Manager");
                return;
            }
            let entries = self.managed_sessions_for_project(binding.channel_id).await;
            if let Err(error) = comp
                .edit_response(
                    &ctx.http,
                    session_manager_edit(&binding, &entries, None, None),
                )
                .await
            {
                tracing::error!(%error, "failed to open project Session Manager");
            }
            return;
        }
        if action == "new" {
            let modal = project_task_modal(None, None);
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, "failed to open new task modal");
            }
            return;
        }
        if action == "actions" {
            let actions = self.project_actions_for(&binding.workspace_alias);
            let response =
                CreateInteractionResponse::Message(project_actions_message(&binding, &actions));
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, "failed to open repository quick actions");
            }
            return;
        }
        if action == "commands" {
            let commands = self.project_commands_for(&binding.workspace_alias);
            let queued = self
                .repository_command_queue
                .active_count_for_project(&binding.workspace_alias, binding.channel_id);
            let response = CreateInteractionResponse::Message(project_commands_message(
                &binding, &commands, queued,
            ));
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, "failed to open repository commands");
            }
            return;
        }
        if action == "schedules" {
            let views = self.cron_views_for(&binding);
            let response = CreateInteractionResponse::Message(schedules_message(&binding, &views));
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, "failed to open project schedules");
            }
            return;
        }
        if action == "attach" {
            if !agent_presentation().local_publish_enabled {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!(
                            "⚠️ {} does not support publishing local chats.",
                            agent_presentation().name
                        ))
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let chats = match self.available_cursor_chats(&binding, "").await {
                Ok(chats) => chats,
                Err(error) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⚠️ {error}"))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
            };
            if chats.is_empty() {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(
                            "📤 這個 repository 沒有可接續的本機 chat。請先正常離開 Cursor UI；可在主機執行 `make session-publish-list` 檢查。",
                        )
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let options = chats
                .into_iter()
                .map(|chat| {
                    CreateSelectMenuOption::new(
                        cursor_chat_choice_label(&chat),
                        chat.session_id.clone(),
                    )
                    .description(format!("Cursor chat {}", chat.session_id))
                })
                .collect();
            let select =
                CreateSelectMenu::new("oab_attach_chat", CreateSelectMenuKind::String { options })
                    .placeholder("選擇最近的 Cursor chat");
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "📤 **Attach local chat to @{}**\n只顯示這個 repository 尚未綁定 Discord 的 chats。",
                        binding.workspace_alias
                    ))
                    .components(vec![CreateActionRow::SelectMenu(select)])
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let message = match action {
            "status" => CreateInteractionResponseMessage::new()
                .embed(project_info_embed(&binding))
                .ephemeral(true),
            _ => CreateInteractionResponseMessage::new()
                .content("⚠️ This project control is no longer available.")
                .ephemeral(true),
        };
        if let Err(error) = comp
            .create_response(&ctx.http, CreateInteractionResponse::Message(message))
            .await
        {
            tracing::error!(%error, action, "failed to respond to project control");
        }
    }

    async fn handle_project_action_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有使用這個 Bot 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let binding = match self.project_binding_for_channel(ctx, comp.channel_id).await {
            Ok((binding, _)) => binding,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ {message}"))
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
        };
        let selected_id = comp
            .data
            .custom_id
            .strip_prefix("oab_project_action:")
            .or_else(|| match &comp.data.kind {
                ComponentInteractionDataKind::StringSelect { values } => {
                    values.first().map(String::as_str)
                }
                _ => None,
            });
        let selected =
            selected_id.and_then(|id| self.project_action_for(&binding.workspace_alias, id));
        let Some(action) = selected else {
            let actions = self.project_actions_for(&binding.workspace_alias);
            let message = self
                .task_registry
                .task_for_thread(comp.channel_id.get())
                .map_or_else(
                    || project_actions_message(&binding, &actions),
                    |task| task_actions_message(&task, &actions),
                )
                .content("⚠️ 這個 action 已移除，清單已重新整理。");
            let response = CreateInteractionResponse::Message(message);
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        let current_task = self.task_registry.task_for_thread(comp.channel_id.get());
        if let Some(task) = current_task {
            if !accepts_session_request(task.state) {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ Task state changed. Refresh the card and try again.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            if let Err(error) = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Modal(task_action_modal(action)),
                )
                .await
            {
                tracing::error!(%error, action_id = %action.id, "failed to open current session action modal");
            }
            return;
        }
        let title = if action.title.trim().is_empty() {
            action.label.trim()
        } else {
            action.title.trim()
        };
        if let Err(error) = comp
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Modal(project_task_modal(
                    Some(title),
                    Some(&action.prompt),
                )),
            )
            .await
        {
            tracing::error!(%error, action_id = %action.id, "failed to open repository action task modal");
        }
    }

    async fn insert_project_command_draft(&self, draft: PendingProjectCommandDraft) -> String {
        let mut drafts = self.pending_command_drafts.lock().await;
        drafts.retain(|_, entry| entry.created_at.elapsed() <= PROJECT_COMMAND_DRAFT_TTL);
        let token = uuid::Uuid::new_v4().simple().to_string();
        drafts.insert(token.clone(), draft);
        token
    }

    async fn get_project_command_draft(&self, token: &str) -> Option<PendingProjectCommandDraft> {
        let mut drafts = self.pending_command_drafts.lock().await;
        drafts.retain(|_, entry| entry.created_at.elapsed() <= PROJECT_COMMAND_DRAFT_TTL);
        drafts.get(token).cloned()
    }

    async fn take_project_command_draft(&self, token: &str) -> Option<PendingProjectCommandDraft> {
        let mut drafts = self.pending_command_drafts.lock().await;
        drafts.retain(|_, entry| entry.created_at.elapsed() <= PROJECT_COMMAND_DRAFT_TTL);
        drafts.remove(token)
    }

    async fn execute_project_command_interaction(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
        binding: ProjectBinding,
        command: DiscordProjectCommandConfig,
        book_slug: Option<String>,
    ) {
        self.execute_project_command_interaction_with_inputs(
            ctx,
            comp,
            binding,
            command,
            book_slug,
            BTreeMap::new(),
        )
        .await;
    }

    async fn execute_project_command_interaction_with_inputs(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
        binding: ProjectBinding,
        command: DiscordProjectCommandConfig,
        book_slug: Option<String>,
        inputs: BTreeMap<String, String>,
    ) {
        if let Err(error) = comp.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, command_id = %command.id, "failed to defer repository command");
            return;
        }

        let (job, position) = match self.repository_command_queue.enqueue_with_inputs(
            &binding.workspace_alias,
            binding.channel_id,
            comp.user.id.get(),
            &command.id,
            book_slug,
            inputs,
        ) {
            Ok(value) => value,
            Err(error) => {
                let _ = comp
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!(
                                "⚠️ Could not queue repository command: {}",
                                suppress_mentions(&truncate_for_discord(&error.to_string(), 1000))
                            ))
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    )
                    .await;
                return;
            }
        };
        tracing::info!(
            job_id = job.id,
            workspace_alias = %binding.workspace_alias,
            command_id = %command.id,
            user_id = %comp.user.id,
            position,
            "repository command queued"
        );
        self.ensure_repository_command_worker(ctx, &binding.workspace_alias);
        let content = format!(
            "✅ Queued **{}** as `#{}` · position **{}**.\nThe command will be revalidated against the current allowlist before it runs.",
            suppress_mentions(command.label.trim()),
            job.id,
            position,
        );
        if let Err(error) = comp
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .content(content)
                    .embeds(Vec::new())
                    .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
                        "oab_repo_queue:open",
                    )
                    .label("📋 Open Command Queue")
                    .style(ButtonStyle::Primary)])]),
            )
            .await
        {
            tracing::error!(%error, command_id = %command.id, "failed to show repository command result");
        }
    }

    fn ensure_repository_command_worker(&self, ctx: &Context, workspace_alias: &str) {
        if !self.repository_command_queue.start_worker(workspace_alias) {
            return;
        }
        let alias = workspace_alias.to_string();
        let queue = self.repository_command_queue.clone();
        let router = self.router.clone();
        let commands = self.project_commands.clone();
        let git_push_broker = self.git_push_broker.clone();
        let http = ctx.http.clone();
        tokio::spawn(async move {
            loop {
                let job = match queue.claim_next_or_stop(&alias) {
                    Ok(Some(job)) => job,
                    Ok(None) => break,
                    Err(error) => {
                        tracing::error!(%error, workspace_alias = %alias, "failed to claim repository command");
                        break;
                    }
                };
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                queue.register_cancellation(job.id, cancel_tx).await;
                let command = project_commands_for_workspace(&commands, &alias)
                    .into_iter()
                    .find(|command| command.id == job.command_id)
                    .cloned();
                let execution = async {
                    let command = command.ok_or_else(|| {
                        anyhow::anyhow!("command is no longer present in the current allowlist")
                    })?;
                    match command.runner {
                        DiscordProjectCommandRunner::GitPushBroker => match &git_push_broker {
                            Some(client) => client.push(&alias).await,
                            None => Err(anyhow::anyhow!("Git push broker is not configured")),
                        },
                        DiscordProjectCommandRunner::Local => {
                            let aliases = router.workspace_aliases_map();
                            let workspace = resolve_workspace(
                                &format!("@{alias}"),
                                &aliases,
                                &router.bot_home_path(),
                                &router.workspace_root_path(),
                            )
                            .map_err(anyhow::Error::msg)?;
                            run_project_command_with_inputs(&command, &workspace, job.book_slug.as_deref(), &job.inputs)
                                .await
                        }
                    }
                };
                let (state, result) = tokio::select! {
                    _ = cancel_rx => (RepositoryCommandState::Cancelled, cancelled_result()),
                    output = execution => match output {
                        Ok(output) => {
                            let state = if !output.timed_out && output.exit_code == Some(0) {
                                RepositoryCommandState::Completed
                            } else {
                                RepositoryCommandState::Failed
                            };
                            (state, RepositoryCommandResult {
                                exit_code: output.exit_code,
                                timed_out: output.timed_out,
                                stdout: output.stdout,
                                stderr: output.stderr,
                                truncated: output.truncated,
                                elapsed_ms: output.elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
                                error: None,
                            })
                        }
                        Err(error) => (RepositoryCommandState::Failed, RepositoryCommandResult {
                            exit_code: None,
                            timed_out: false,
                            stdout: String::new(),
                            stderr: String::new(),
                            truncated: false,
                            elapsed_ms: 0,
                            error: Some(error.to_string()),
                        }),
                    }
                };
                queue.clear_cancellation(job.id).await;
                match queue.finish(job.id, state, result) {
                    Ok(finished) => {
                        tracing::info!(
                            job_id = finished.id,
                            workspace_alias = %finished.workspace_alias,
                            command_id = %finished.command_id,
                            state = ?finished.state,
                            "repository command finished"
                        );
                        let notification = CreateMessage::new()
                            .content(format!(
                                "<@{}> {} repository command `#{}` · **{}**",
                                finished.requested_by,
                                repository_command_state_label(finished.state),
                                finished.id,
                                suppress_mentions(&finished.command_id),
                            ))
                            .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
                                "oab_repo_queue:open",
                            )
                            .label("View queue / result")
                            .style(ButtonStyle::Secondary)])]);
                        if let Err(error) = ChannelId::new(finished.project_channel_id)
                            .send_message(&http, notification)
                            .await
                        {
                            tracing::warn!(%error, job_id = finished.id, "failed to post repository command completion");
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, job_id = job.id, "failed to persist repository command result")
                    }
                }
            }
        });
    }

    async fn handle_project_command_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有執行 repository commands 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let binding = match self.project_binding_for_channel(ctx, comp.channel_id).await {
            Ok((binding, _)) => binding,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ {message}"))
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
        };
        let selected_id = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => values.first(),
            _ => None,
        };
        let selected =
            selected_id.and_then(|id| self.project_command_for(&binding.workspace_alias, id));
        let Some(command) = selected.cloned() else {
            let commands = self.project_commands_for(&binding.workspace_alias);
            let response = CreateInteractionResponse::Message(
                project_commands_message(
                    &binding,
                    &commands,
                    self.repository_command_queue
                        .active_count_for_project(&binding.workspace_alias, binding.channel_id),
                )
                .content("⚠️ 這個 command 已移除，清單已重新整理。"),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };

        if !command.inputs.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ 此指令需要透過參數表單確認後才能執行。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        if command.book_select {
            let aliases = self.router.workspace_aliases_map();
            let workspace = match resolve_workspace(
                &format!("@{}", binding.workspace_alias),
                &aliases,
                &self.router.bot_home_path(),
                &self.router.workspace_root_path(),
            ) {
                Ok(path) => path,
                Err(message) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⚠️ {message}"))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
            };
            match list_workspace_books(&workspace) {
                Ok(books) if !books.is_empty() => {
                    let response = CreateInteractionResponse::Message(
                        project_command_book_picker_message(&binding, &command, &books, 0),
                    );
                    if let Err(error) = comp.create_response(&ctx.http, response).await {
                        tracing::error!(%error, command_id = %command.id, "failed to open book picker");
                    }
                }
                Ok(_) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這個 repository 的 `books/` 沒有可選書籍。")
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                }
                Err(error) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!(
                                "⚠️ 無法列出書籍：{}",
                                suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                            ))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                }
            }
            return;
        }

        if !command.inputs.is_empty() {
            let draft_token = self
                .insert_project_command_draft(PendingProjectCommandDraft {
                    user_id: comp.user.id.get(),
                    channel_id: comp.channel_id.get(),
                    workspace_alias: binding.workspace_alias.clone(),
                    command_id: command.id.clone(),
                    book_slug: None,
                    inputs: BTreeMap::new(),
                    created_at: tokio::time::Instant::now(),
                })
                .await;
            let Some(modal) = project_command_inputs_modal(&command, &draft_token, None) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 此指令的參數表單設定超出 Discord Modal 限制。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, command_id = %command.id, "failed to open repository command inputs modal");
            }
            return;
        }

        if command.requires_confirmation {
            let response = CreateInteractionResponse::Message(
                project_command_confirmation_message(&binding, &command, None),
            );
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, command_id = %command.id, "failed to confirm repository command");
            }
        } else {
            self.execute_project_command_interaction(ctx, comp, binding, command, None)
                .await;
        }
    }

    async fn handle_project_command_control(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有執行 repository commands 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let action = comp
            .data
            .custom_id
            .strip_prefix("oab_project_command:")
            .unwrap_or("");
        if action == "cancel" {
            let response = CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content("Cancelled. The repository command was not run.")
                    .embeds(Vec::new())
                    .components(Vec::new()),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let binding = match self.project_binding_for_channel(ctx, comp.channel_id).await {
            Ok((binding, _)) => binding,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ {message}"))
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
        };

        if let Some(command_id) = action.strip_prefix("search:") {
            let Some(command) = self
                .project_command_for(&binding.workspace_alias, command_id)
                .cloned()
            else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command was removed before search.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            if !command.book_select {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command no longer asks for a book.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let response =
                CreateInteractionResponse::Modal(project_command_book_search_modal(&command));
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        if let Some(page_tail) = action.strip_prefix("page:") {
            let Some((command_id, page)) = page_tail.rsplit_once(':') else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ Invalid book-picker page.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let Some(command) = self
                .project_command_for(&binding.workspace_alias, command_id)
                .cloned()
            else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command was removed before paging.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            if !command.book_select {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command no longer asks for a book.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let aliases = self.router.workspace_aliases_map();
            let workspace = match resolve_workspace(
                &format!("@{}", binding.workspace_alias),
                &aliases,
                &self.router.bot_home_path(),
                &self.router.workspace_root_path(),
            ) {
                Ok(path) => path,
                Err(message) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⚠️ {message}"))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
            };
            let page = page.parse::<usize>().unwrap_or(0);
            match list_workspace_books(&workspace) {
                Ok(books) if !books.is_empty() => {
                    let response = CreateInteractionResponse::UpdateMessage(
                        project_command_book_picker_message(&binding, &command, &books, page),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                }
                Ok(_) => {
                    let response = CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這個 repository 的 `books/` 沒有可選書籍。")
                            .embeds(Vec::new())
                            .components(Vec::new()),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                }
                Err(error) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!(
                                "⚠️ 無法列出書籍：{}",
                                suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                            ))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                }
            }
            return;
        }

        if let Some(command_id) = action.strip_prefix("pick:") {
            let selected_book = match &comp.data.kind {
                ComponentInteractionDataKind::StringSelect { values } => values.first().cloned(),
                _ => None,
            };
            let Some(book_slug) = selected_book else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ 請選擇一本書籍。")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let Some(command) = self
                .project_command_for(&binding.workspace_alias, command_id)
                .cloned()
            else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command was removed before confirmation.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            if !command.book_select {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ This repository command no longer asks for a book.")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            let aliases = self.router.workspace_aliases_map();
            let workspace = match resolve_workspace(
                &format!("@{}", binding.workspace_alias),
                &aliases,
                &self.router.bot_home_path(),
                &self.router.workspace_root_path(),
            ) {
                Ok(path) => path,
                Err(message) => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⚠️ {message}"))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
            };
            if let Err(error) = validate_workspace_book(&workspace, &book_slug) {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!(
                            "⚠️ 無效的書籍選擇：{}",
                            suppress_mentions(&truncate_for_discord(&error.to_string(), 400))
                        ))
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
            if !command.inputs.is_empty() {
                let draft_token = self
                    .insert_project_command_draft(PendingProjectCommandDraft {
                        user_id: comp.user.id.get(),
                        channel_id: comp.channel_id.get(),
                        workspace_alias: binding.workspace_alias.clone(),
                        command_id: command.id.clone(),
                        book_slug: Some(book_slug.clone()),
                        inputs: BTreeMap::new(),
                        created_at: tokio::time::Instant::now(),
                    })
                    .await;
                let Some(modal) =
                    project_command_inputs_modal(&command, &draft_token, Some(&book_slug))
                else {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("⚠️ 此指令的參數表單設定超出 Discord Modal 限制。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                if let Err(error) = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                    .await
                {
                    tracing::error!(%error, command_id = %command.id, "failed to open inputs modal after book pick");
                }
                return;
            }
            let response = CreateInteractionResponse::UpdateMessage(
                project_command_confirmation_message(&binding, &command, Some(&book_slug)),
            );
            if let Err(error) = comp.create_response(&ctx.http, response).await {
                tracing::error!(%error, command_id = %command.id, "failed to confirm book-scoped command");
            }
            return;
        }

        if let Some(draft_token) = action.strip_prefix("openmodal:") {
            let Some(draft) = self.get_project_command_draft(draft_token).await else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個參數草稿已過期或不存在，請重新發起。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(message) = validate_project_command_draft_access(
                &draft,
                comp.user.id.get(),
                comp.channel_id.get(),
                &binding.workspace_alias,
            ) {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(message)
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let Some(command) = self
                .project_command_for(&binding.workspace_alias, &draft.command_id)
                .cloned()
            else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ This repository command was removed.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let Some(modal) =
                project_command_inputs_modal(&command, draft_token, draft.book_slug.as_deref())
            else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 此指令目前不支援參數表單。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(error) = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await
            {
                tracing::error!(%error, command_id = %command.id, "failed to open repository command inputs modal");
            }
            return;
        }

        if let Some(draft_token) = action.strip_prefix("rundraft:") {
            let Some(draft) = self.take_project_command_draft(draft_token).await else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個確認草稿已過期或已被使用，請重新發起。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if let Err(message) = validate_project_command_draft_access(
                &draft,
                comp.user.id.get(),
                comp.channel_id.get(),
                &binding.workspace_alias,
            ) {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(message)
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let Some(command) = self
                .project_command_for(&binding.workspace_alias, &draft.command_id)
                .cloned()
            else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ This repository command was removed before confirmation.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            if !command.inputs.is_empty()
                && command.runner != DiscordProjectCommandRunner::Local
            {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ Only local commands support modal inputs.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if command.book_select {
                let Some(book_slug) = draft.book_slug.as_deref() else {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("⚠️ 這個指令需要先選擇書籍。")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                };
                let aliases = self.router.workspace_aliases_map();
                let workspace = match resolve_workspace(
                    &format!("@{}", binding.workspace_alias),
                    &aliases,
                    &self.router.bot_home_path(),
                    &self.router.workspace_root_path(),
                ) {
                    Ok(path) => path,
                    Err(message) => {
                        let _ = comp
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content(format!("⚠️ {message}"))
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                        return;
                    }
                };
                if let Err(error) = validate_workspace_book(&workspace, book_slug) {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "⚠️ 無效的書籍選擇：{}",
                                        suppress_mentions(&truncate_for_discord(&error.to_string(), 400))
                                    ))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
            } else if draft.book_slug.is_some() {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ This repository command does not accept a book selection.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }

            let mut validated_inputs = BTreeMap::new();
            for spec in &command.inputs {
                let raw = draft.inputs.get(&spec.id).map(String::as_str).unwrap_or("");
                match validate_project_command_input(spec, raw) {
                    Ok(val) => {
                        validated_inputs.insert(spec.id.clone(), val);
                    }
                    Err(error) => {
                        let _ = comp
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content(format!(
                                            "⚠️ {}",
                                            suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                                        ))
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                        return;
                    }
                }
            }
            if let Err(error) = resolve_project_command_args_with_inputs(
                &command,
                draft.book_slug.as_deref(),
                &validated_inputs,
            ) {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!(
                                    "⚠️ {}",
                                    suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                                ))
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            self.execute_project_command_interaction_with_inputs(
                ctx,
                comp,
                binding,
                command,
                draft.book_slug,
                validated_inputs,
            )
            .await;
            return;
        }

        let Some(run_tail) = action.strip_prefix("run:") else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This repository command control is no longer valid.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        let (command_id, book_slug) = match run_tail.split_once(':') {
            Some((command_id, book_slug)) => (command_id, Some(book_slug.to_string())),
            None => (run_tail, None),
        };
        let Some(command) = self
            .project_command_for(&binding.workspace_alias, command_id)
            .cloned()
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This repository command was removed before confirmation.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        };
        if command.book_select {
            let Some(book_slug) = book_slug.as_deref() else {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ 這個指令需要先選擇書籍。")
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let aliases = self.router.workspace_aliases_map();
            if let Ok(workspace) = resolve_workspace(
                &format!("@{}", binding.workspace_alias),
                &aliases,
                &self.router.bot_home_path(),
                &self.router.workspace_root_path(),
            ) {
                if let Err(error) = validate_workspace_book(&workspace, book_slug) {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!(
                                "⚠️ 無效的書籍選擇：{}",
                                suppress_mentions(&truncate_for_discord(&error.to_string(), 400))
                            ))
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, response).await;
                    return;
                }
            }
        } else if book_slug.is_some() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This repository command does not accept a book selection.")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        self.execute_project_command_interaction(ctx, comp, binding, command, book_slug)
            .await;
    }

    async fn handle_project_command_book_search_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if modal.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                modal.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有執行 repository commands 的權限。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }

        let command_id = modal
            .data
            .custom_id
            .strip_prefix("oab_project_command_search:")
            .unwrap_or("");
        let query = modal_input_value(modal, "query")
            .map(str::trim)
            .unwrap_or("");
        if query.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ 請輸入書名或 slug。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }

        let binding = match self
            .project_binding_for_channel(ctx, modal.channel_id)
            .await
        {
            Ok((binding, _)) => binding,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ {message}"))
                        .ephemeral(true),
                );
                let _ = modal.create_response(&ctx.http, response).await;
                return;
            }
        };
        let Some(command) = self
            .project_command_for(&binding.workspace_alias, command_id)
            .cloned()
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This repository command was removed before search.")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        };
        if !command.book_select {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ This repository command no longer asks for a book.")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }

        let aliases = self.router.workspace_aliases_map();
        let workspace = match resolve_workspace(
            &format!("@{}", binding.workspace_alias),
            &aliases,
            &self.router.bot_home_path(),
            &self.router.workspace_root_path(),
        ) {
            Ok(path) => path,
            Err(message) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ {message}"))
                        .ephemeral(true),
                );
                let _ = modal.create_response(&ctx.http, response).await;
                return;
            }
        };
        let books = match list_workspace_books(&workspace) {
            Ok(books) => books,
            Err(error) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!(
                            "⚠️ 無法搜尋書籍：{}",
                            suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                        ))
                        .ephemeral(true),
                );
                let _ = modal.create_response(&ctx.http, response).await;
                return;
            }
        };
        let matches = filter_project_command_books(books, query);
        if matches.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ 找不到符合 `{}` 的書籍。請回到選書卡片重新搜尋。",
                        suppress_mentions(query)
                    ))
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }

        let normalized_query = query.to_lowercase();
        let exact = matches.iter().find(|book| {
            book.slug.to_lowercase() == normalized_query
                || (!book.title.is_empty() && book.title.to_lowercase() == normalized_query)
        });
        let message = if let Some(book) = exact {
            if let Err(error) = validate_workspace_book(&workspace, &book.slug) {
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ 無效的書籍選擇：{}",
                        suppress_mentions(&truncate_for_discord(&error.to_string(), 400))
                    ))
                    .ephemeral(true)
            } else if !command.inputs.is_empty() {
                let draft_token = self
                    .insert_project_command_draft(PendingProjectCommandDraft {
                        user_id: modal.user.id.get(),
                        channel_id: modal.channel_id.get(),
                        workspace_alias: binding.workspace_alias.clone(),
                        command_id: command.id.clone(),
                        book_slug: Some(book.slug.clone()),
                        inputs: BTreeMap::new(),
                        created_at: tokio::time::Instant::now(),
                    })
                    .await;
                project_command_book_search_exact_inputs_message(
                    &binding,
                    &command,
                    book,
                    &draft_token,
                )
            } else {
                project_command_confirmation_message(&binding, &command, Some(&book.slug))
            }
        } else {
            project_command_book_search_results_message(&binding, &command, &matches, query)
        };
        if let Err(error) = modal
            .create_response(&ctx.http, CreateInteractionResponse::Message(message))
            .await
        {
            tracing::error!(%error, command_id = %command.id, "failed to show repository book search results");
        }
    }

    async fn handle_project_command_inputs_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if modal.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                modal.user.id.get(),
            )
        {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("🚫 你沒有執行 repository commands 的權限。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let draft_token = modal
            .data
            .custom_id
            .strip_prefix(PROJECT_COMMAND_INPUTS_MODAL_PREFIX)
            .unwrap_or("");
        let binding = match self
            .project_binding_for_channel(ctx, modal.channel_id)
            .await
        {
            Ok((binding, _)) => binding,
            Err(message) => {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!("⚠️ {message}"))
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        };
        let Some(draft) = self.get_project_command_draft(draft_token).await else {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ 這個指令草稿已過期或不存在，請重新從 Repository commands 發起。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        if let Err(message) = validate_project_command_draft_access(
            &draft,
            modal.user.id.get(),
            modal.channel_id.get(),
            &binding.workspace_alias,
        ) {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(message)
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let Some(command) = self
            .project_command_for(&binding.workspace_alias, &draft.command_id)
            .cloned()
        else {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ This repository command was removed before submission.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        if command.book_select {
            let Some(book_slug) = draft.book_slug.as_deref() else {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("⚠️ 這個指令需要先選擇書籍。")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let aliases = self.router.workspace_aliases_map();
            let workspace = match resolve_workspace(
                &format!("@{}", binding.workspace_alias),
                &aliases,
                &self.router.bot_home_path(),
                &self.router.workspace_root_path(),
            ) {
                Ok(path) => path,
                Err(message) => {
                    let _ = modal
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("⚠️ {message}"))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
            };
            if let Err(error) = validate_workspace_book(&workspace, book_slug) {
                let _ = modal
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!(
                                    "⚠️ 無效的書籍選擇：{}",
                                    suppress_mentions(&truncate_for_discord(&error.to_string(), 400))
                                ))
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        }

        let mut validated_inputs = BTreeMap::new();
        for spec in &command.inputs {
            let raw = modal_input_value(modal, &spec.id).unwrap_or("");
            match validate_project_command_input(spec, raw) {
                Ok(val) => {
                    validated_inputs.insert(spec.id.clone(), val);
                }
                Err(error) => {
                    let _ = modal
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "⚠️ 參數驗證失敗：{}",
                                        suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                                    ))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
            }
        }
        if let Err(error) = resolve_project_command_args_with_inputs(
            &command,
            draft.book_slug.as_deref(),
            &validated_inputs,
        ) {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!(
                                "⚠️ {}",
                                suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                            ))
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }

        let _ = self.take_project_command_draft(draft_token).await;
        let confirm_token = self
            .insert_project_command_draft(PendingProjectCommandDraft {
                user_id: draft.user_id,
                channel_id: draft.channel_id,
                workspace_alias: draft.workspace_alias,
                command_id: draft.command_id,
                book_slug: draft.book_slug.clone(),
                inputs: validated_inputs.clone(),
                created_at: tokio::time::Instant::now(),
            })
            .await;
        let message = project_command_draft_confirmation_message(
            &binding,
            &command,
            draft.book_slug.as_deref(),
            &validated_inputs,
            &confirm_token,
        );
        if let Err(error) = modal
            .create_response(&ctx.http, CreateInteractionResponse::Message(message))
            .await
        {
            tracing::error!(%error, command_id = %command.id, "failed to show draft confirmation card");
        }
    }

    async fn handle_repository_command_queue_control(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("🚫 你沒有查看 repository command queue 的權限。")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
        let binding = match self.project_binding_for_channel(ctx, comp.channel_id).await {
            Ok((binding, _)) => binding,
            Err(message) => {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!("⚠️ {message}"))
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        };
        let action = comp
            .data
            .custom_id
            .strip_prefix("oab_repo_queue:")
            .unwrap_or("");
        let selected_from_menu = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } if action == "select" => {
                values.first().and_then(|value| value.parse::<u64>().ok())
            }
            _ => None,
        };
        let parsed = action
            .split_once(':')
            .and_then(|(_, id)| id.parse::<u64>().ok());
        let selected_id = selected_from_menu.or(parsed);
        let commands = self.project_commands_for(&binding.workspace_alias);

        if let Some(id) = selected_id {
            let Some(job) = self.repository_command_queue.job(id).filter(|job| {
                job.workspace_alias == binding.workspace_alias
                    && job.project_channel_id == binding.channel_id
            }) else {
                let jobs = self
                    .repository_command_queue
                    .jobs_for(&binding.workspace_alias)
                    .into_iter()
                    .filter(|job| job.project_channel_id == binding.channel_id)
                    .collect::<Vec<_>>();
                let response =
                    CreateInteractionResponse::UpdateMessage(repository_command_queue_message(
                        &binding,
                        &jobs,
                        &commands,
                        None,
                        Some("⚠️ This queue item is no longer available."),
                    ));
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            };
            let permissions = comp.member.as_ref().and_then(|member| member.permissions);
            let elevated = permissions.is_some_and(|permissions| {
                permissions.contains(Permissions::ADMINISTRATOR)
                    || permissions.contains(Permissions::MANAGE_CHANNELS)
            });
            let can_manage = elevated
                || binding.created_by == comp.user.id.get()
                || job.requested_by == comp.user.id.get();
            if matches!(
                action.split_once(':').map(|(name, _)| name),
                Some("next" | "remove" | "cancel")
            ) && !can_manage
            {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("🚫 Only the requester, project owner, or a channel manager can change this queue item.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            if action.starts_with("result:") {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(repository_command_result_content(&binding, &job, &commands))
                        .components(vec![CreateActionRow::Buttons(vec![CreateButton::new(
                            "oab_repo_queue:open",
                        )
                        .label("📋 Back to Command Queue")
                        .style(ButtonStyle::Secondary)])])
                        .ephemeral(true),
                );
                let _ = comp.create_response(&ctx.http, response).await;
                return;
            }
        }

        let mut note = None;
        if let Some(id) = parsed {
            let operation = if action.starts_with("next:") {
                self.repository_command_queue
                    .move_next(id)
                    .map(|_| "↥ Moved the command to the front of the waiting queue.")
            } else if action.starts_with("remove:") {
                self.repository_command_queue
                    .remove_pending(id)
                    .map(|_| "🗑 Removed the waiting command.")
            } else if action.starts_with("cancel:") {
                self.repository_command_queue
                    .cancel(id)
                    .await
                    .map(|_| "⏹ Stop requested. The worker will continue with the next command.")
            } else {
                Ok("")
            };
            note = Some(match operation {
                Ok(message) => message.to_string(),
                Err(error) => format!(
                    "⚠️ {}",
                    suppress_mentions(&truncate_for_discord(&error.to_string(), 500))
                ),
            });
        }
        let jobs = self
            .repository_command_queue
            .jobs_for(&binding.workspace_alias)
            .into_iter()
            .filter(|job| job.project_channel_id == binding.channel_id)
            .collect::<Vec<_>>();
        let selected = if action == "select" {
            selected_from_menu
        } else if action == "open" || action == "refresh" {
            None
        } else {
            parsed.filter(|id| jobs.iter().any(|job| job.id == *id))
        };
        let message =
            repository_command_queue_message(&binding, &jobs, &commands, selected, note.as_deref());
        let response = if action == "open" {
            CreateInteractionResponse::Message(message)
        } else {
            CreateInteractionResponse::UpdateMessage(message)
        };
        if let Err(error) = comp.create_response(&ctx.http, response).await {
            tracing::error!(%error, "failed to update repository command queue");
        }
    }

    async fn handle_project_attach_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if !agent_presentation().local_publish_enabled {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ {} does not support publishing local chats.",
                        agent_presentation().name
                    ))
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        if modal.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                modal.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 You are not allowed to attach Cursor chats.")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        let chat_id = modal
            .data
            .custom_id
            .strip_prefix("oab_project_attach:")
            .unwrap_or("");
        let title = modal_input_value(modal, "title")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("Cursor handoff");
        if let Err(error) = modal.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, "failed to defer Cursor attach modal response");
            return;
        }
        let content = self
            .attach_cursor_chat_request(ctx, modal.channel_id, chat_id, title, modal.user.id.get())
            .await
            .unwrap_or_else(|error| format!("⚠️ 無法 attach Cursor chat：{error}"));
        if let Err(error) = modal
            .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
            .await
        {
            tracing::error!(%error, "failed to edit Cursor attach modal response");
        }
    }

    async fn handle_project_new_task_modal(
        &self,
        ctx: &Context,
        modal: &serenity::model::application::ModalInteraction,
    ) {
        if modal.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                modal.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有建立 task 的權限。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        let Some(binding) = self
            .project_registry
            .binding_for_channel(modal.channel_id.get())
        else {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ 請從 managed Project Home 建立 task。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        };
        let prompt = modal_input_value(modal, "prompt")
            .map(str::trim)
            .unwrap_or("");
        if prompt.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Task request 不可為空。")
                    .ephemeral(true),
            );
            let _ = modal.create_response(&ctx.http, response).await;
            return;
        }
        let title = modal_input_value(modal, "title")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_for_discord(value, 100))
            .unwrap_or_else(|| format::shorten_thread_name(prompt));
        if let Err(error) = modal.defer_ephemeral(&ctx.http).await {
            tracing::error!(%error, "failed to defer new task modal");
            return;
        }

        let parent_id = ChannelId::new(binding.channel_id);
        let trigger = match parent_id
            .send_message(
                &ctx.http,
                CreateMessage::new().content(format!(
                    "🧵 **{}**\nStarted by <@{}> via Project Home",
                    suppress_mentions(&title.replace(['*', '`'], "")),
                    modal.user.id
                )),
            )
            .await
        {
            Ok(message) => message,
            Err(error) => {
                let _ = modal
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ Could not create task: {error}")),
                    )
                    .await;
                return;
            }
        };
        let thread = match parent_id
            .create_thread_from_message(
                &ctx.http,
                trigger.id,
                CreateThread::new(&title).auto_archive_duration(AutoArchiveDuration::OneDay),
            )
            .await
        {
            Ok(thread) => thread,
            Err(error) => {
                let _ = trigger.delete(&ctx.http).await;
                let _ = modal
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new()
                            .content(format!("⚠️ Could not create task thread: {error}")),
                    )
                    .await;
                return;
            }
        };
        let task = match self
            .ensure_task(ctx, &binding, thread.id.get(), &title, modal.user.id.get())
            .await
        {
            Ok(task) => task,
            Err(error) => {
                let _ = thread.id.delete(&ctx.http).await;
                let _ = trigger.delete(&ctx.http).await;
                let _ = modal
                    .edit_response(
                        &ctx.http,
                        EditInteractionResponse::new().content(format!("⚠️ {error}")),
                    )
                    .await;
                return;
            }
        };
        if let Err(error) = self.task_registry.record_prompt(task.thread_id, prompt) {
            tracing::warn!(%error, thread_id = task.thread_id, "failed to save retryable task prompt");
        }
        let request_preview = suppress_mentions(&truncate_for_discord(prompt, 1800));
        if let Err(error) = thread
            .id
            .send_message(
                &ctx.http,
                CreateMessage::new().content(format!(
                    "👤 **Request from <@{}>**\n{}",
                    modal.user.id, request_preview
                )),
            )
            .await
        {
            tracing::warn!(%error, thread_id = %thread.id, "failed to post task request preview");
        }

        let thread_channel = ChannelRef {
            platform: "discord".into(),
            channel_id: thread.id.to_string(),
            thread_id: None,
            parent_id: Some(binding.channel_id.to_string()),
            origin_event_id: None,
        };
        let trigger_ref = MessageRef {
            channel: ChannelRef {
                platform: "discord".into(),
                channel_id: binding.channel_id.to_string(),
                thread_id: None,
                parent_id: None,
                origin_event_id: None,
            },
            message_id: trigger.id.to_string(),
        };
        let display_name = modal
            .user
            .global_name
            .as_deref()
            .unwrap_or(&modal.user.name);
        let sender = build_sender_context(
            &modal.user.id.to_string(),
            &modal.user.name,
            display_name,
            &thread.id.to_string(),
            Some(&binding.channel_id.to_string()),
            false,
            &chrono::Utc::now().to_rfc3339(),
            &trigger.id.to_string(),
            &ctx.cache.current_user().id.to_string(),
        );
        let dispatcher = self.dispatcher.clone();
        let adapter = self.discord_adapter(ctx);
        let prompt = prompt.to_string();
        tokio::spawn(async move {
            let _ = adapter
                .update_task_lifecycle(&thread_channel, TaskLifecycleEvent::Enqueued)
                .await;
            let thread_key =
                dispatcher.key("discord", &thread_channel.channel_id, &sender.sender_id);
            let buf_msg = crate::dispatch::BufferedMessage {
                sender_json: serde_json::to_string(&sender).unwrap_or_default(),
                sender_name: sender.sender_name,
                estimated_tokens: crate::dispatch::estimate_tokens(&prompt, &[]),
                prompt,
                extra_blocks: Vec::new(),
                trigger_msg: trigger_ref,
                arrived_at: std::time::Instant::now(),
                other_bot_present: false,
                recipient: None,
            };
            if let Err(error) = dispatcher
                .submit(thread_key, thread_channel.clone(), adapter.clone(), buf_msg)
                .await
            {
                let _ = adapter
                    .update_task_lifecycle(
                        &thread_channel,
                        TaskLifecycleEvent::Failed {
                            message: error.to_string(),
                        },
                    )
                    .await;
            }
        });
        let _ = modal
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new().content(format!(
                    "✅ Task **{}** started in <#{}>.",
                    task.title, task.thread_id
                )),
            )
            .await;
    }

    async fn handle_recent_task_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有使用這個 Bot 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let selected = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => {
                values.first().and_then(|value| value.parse::<u64>().ok())
            }
            _ => None,
        };
        let project_channel_id = comp.channel_id.get();
        let task = selected
            .and_then(|thread_id| self.task_registry.task_for_thread(thread_id))
            .filter(|task| task.project_channel_id == project_channel_id);
        let content = task.map_or_else(
            || "⚠️ 這個 task 已不可用，請執行 `/project home` 更新清單。".to_string(),
            |task| {
                format!(
                    "🧵 **{}**\nOpen <#{}> to continue.",
                    task.title, task.thread_id
                )
            },
        );
        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content(content)
                .ephemeral(true),
        );
        let _ = comp.create_response(&ctx.http, response).await;
    }

    async fn handle_attach_chat_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        if !agent_presentation().local_publish_enabled {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ {} does not support publishing local chats.",
                        agent_presentation().name
                    ))
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        if comp.user.bot
            || is_denied_user(
                false,
                self.allow_all_users,
                &self.allowed_users,
                comp.user.id.get(),
            )
        {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 你沒有使用這個 Bot 的權限。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }
        let chat_id = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => {
                values.first().map(String::as_str).unwrap_or("")
            }
            _ => "",
        };
        let valid = match self.project_binding_for_channel(ctx, comp.channel_id).await {
            Ok((binding, _)) => self
                .available_cursor_chats(&binding, chat_id)
                .await
                .unwrap_or_default()
                .iter()
                .any(|chat| chat.session_id == chat_id),
            Err(_) => false,
        };
        if !valid {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ 這個 chat 已不可用，請回到 Project Home 重新選擇。")
                    .ephemeral(true),
            );
            let _ = comp.create_response(&ctx.http, response).await;
            return;
        }

        let modal = CreateModal::new(
            format!("oab_project_attach:{chat_id}"),
            "Attach local Cursor chat",
        )
        .components(vec![CreateActionRow::InputText(
            CreateInputText::new(InputTextStyle::Short, "Discord thread title", "title")
                .placeholder("Cursor handoff")
                .max_length(100)
                .required(false),
        )]);
        if let Err(error) = comp
            .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
            .await
        {
            tracing::error!(%error, "failed to open Cursor attach title modal");
        }
    }

    /// Build a Discord select menu from ACP configOptions with the given category.
    /// Paginates options in pages of 25 (Discord limit). The current selection is
    /// always placed first so it appears on page 0.
    fn build_config_select(
        options: &[ConfigOption],
        category: &str,
        page: usize,
        scope: ConfigScope,
    ) -> Option<CreateSelectMenu> {
        let opt = crate::acp::config_prefs::find_category(options, category)?;

        // Put current selection first so it always lands on page 0,
        // then fill remaining slots in original order.
        let sorted: Vec<_> = opt
            .options
            .iter()
            .filter(|o| o.value == opt.current_value)
            .chain(opt.options.iter().filter(|o| o.value != opt.current_value))
            .collect();

        let menu_options: Vec<CreateSelectMenuOption> = sorted
            .iter()
            .skip(page * SELECT_MENU_PAGE_SIZE)
            .take(SELECT_MENU_PAGE_SIZE)
            .map(|o| {
                let mut item = CreateSelectMenuOption::new(
                    truncate_for_discord(&o.name, SELECT_OPTION_TEXT_MAX),
                    &o.value,
                );
                if let Some(desc) = &o.description {
                    item = item.description(truncate_for_discord(desc, SELECT_OPTION_TEXT_MAX));
                }
                if o.value == opt.current_value {
                    item = item.default_selection(true);
                }
                item
            })
            .collect();

        if menu_options.is_empty() {
            return None;
        }

        let current_name = opt
            .options
            .iter()
            .find(|o| o.value == opt.current_value)
            .map(|o| o.name.as_str())
            .unwrap_or(&opt.current_value);
        let total_pages = sorted.len().div_ceil(SELECT_MENU_PAGE_SIZE);
        let placeholder = if total_pages > 1 {
            format!("目前：{} （第 {}/{} 頁）", current_name, page + 1, total_pages)
        } else {
            format!("目前：{}", current_name)
        };

        Some(
            CreateSelectMenu::new(
                format!("{}{}", scope.select_prefix(), opt.id),
                CreateSelectMenuKind::String {
                    options: menu_options,
                },
            )
            .placeholder(truncate_for_discord(&placeholder, SELECT_OPTION_TEXT_MAX)),
        )
    }

    /// Build ◀/▶ pagination buttons. Returns None when only one page exists.
    fn build_pagination_buttons(
        category: &str,
        page: usize,
        total_pages: usize,
        scope: ConfigScope,
    ) -> Option<CreateActionRow> {
        if total_pages <= 1 {
            return None;
        }
        let prefix = scope.page_prefix();
        let prev = CreateButton::new(format!("{prefix}:{category}:{}", page.saturating_sub(1)))
            .label("◀")
            .style(ButtonStyle::Secondary)
            .disabled(page == 0);
        let next = CreateButton::new(format!("{prefix}:{category}:{}", page + 1))
            .label("▶")
            .style(ButtonStyle::Secondary)
            .disabled(page + 1 >= total_pages);
        let indicator = CreateButton::new("acp_pg_noop")
            .label(format!("{}/{}", page + 1, total_pages))
            .style(ButtonStyle::Secondary)
            .disabled(true);
        Some(CreateActionRow::Buttons(vec![prev, indicator, next]))
    }

    /// Build the full component rows (select menu + optional pagination) for a config category.
    /// When `page` is `None`, opens on page 0, which always holds the current value.
    fn build_config_components(
        options: &[ConfigOption],
        category: &str,
        page: Option<usize>,
        scope: ConfigScope,
    ) -> Option<Vec<CreateActionRow>> {
        let opt = crate::acp::config_prefs::find_category(options, category)?;
        let total_pages = opt.options.len().div_ceil(SELECT_MENU_PAGE_SIZE);
        let page = page.unwrap_or(0).min(total_pages.saturating_sub(1));

        let select = Self::build_config_select(options, category, page, scope)?;
        let mut rows = vec![CreateActionRow::SelectMenu(select)];
        if let Some(buttons) = Self::build_pagination_buttons(category, page, total_pages, scope) {
            rows.push(buttons);
        }
        Some(rows)
    }

    async fn config_options_for_scope(&self, channel_id: u64, scope: ConfigScope) -> Vec<ConfigOption> {
        match scope {
            ConfigScope::Thread => {
                self.router
                    .pool()
                    .config_view(&format!("discord:{channel_id}"))
                    .await
            }
            ConfigScope::Default => self.router.pool().config_default_view(),
        }
    }

    /// `/session model`, `/session agent`, `/session model-default`.
    ///
    /// Reads the pool's stored view, never the live connection, so it answers
    /// within Discord's interaction deadline even while a turn is running, and
    /// works before the thread has a session. When the stored model list is
    /// stale (for example right after a provider login) the response is
    /// deferred while a short-lived agent reports the current list.
    async fn handle_config_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
        category: &str,
        scope: ConfigScope,
    ) {
        let channel_id = cmd.channel_id.get();
        if !self.router.pool().config_catalog_stale() {
            let card = self.config_picker_card(channel_id, category, scope, None).await;
            let response = CreateInteractionResponse::Message(card.into_message().ephemeral(true));
            if let Err(e) = cmd.create_response(&ctx.http, response).await {
                tracing::error!(error = %e, category, "failed to respond to slash command");
            }
            return;
        }
        if let Err(e) = cmd.defer_ephemeral(&ctx.http).await {
            tracing::error!(error = %e, category, "failed to defer config picker");
            return;
        }
        let note = self.refresh_config_catalog_note(false).await;
        let card = self.config_picker_card(channel_id, category, scope, note).await;
        if let Err(e) = cmd.edit_response(&ctx.http, card.into_edit()).await {
            tracing::error!(error = %e, category, "failed to show config picker");
        }
    }

    /// Open the picker from a button (`oab_cfg:model` on the session card).
    async fn handle_config_open_button(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
        category: &str,
    ) {
        let channel_id = comp.channel_id.get();
        if !self.router.pool().config_catalog_stale() {
            let card = self
                .config_picker_card(channel_id, category, ConfigScope::Thread, None)
                .await;
            let response = CreateInteractionResponse::Message(card.into_message().ephemeral(true));
            if let Err(e) = comp.create_response(&ctx.http, response).await {
                tracing::error!(error = %e, "failed to open model picker");
            }
            return;
        }
        if let Err(e) = comp.defer_ephemeral(&ctx.http).await {
            tracing::error!(error = %e, "failed to defer model picker");
            return;
        }
        let note = self.refresh_config_catalog_note(false).await;
        let card = self
            .config_picker_card(channel_id, category, ConfigScope::Thread, note)
            .await;
        if let Err(e) = comp.edit_response(&ctx.http, card.into_edit()).await {
            tracing::error!(error = %e, "failed to show model picker");
        }
    }

    /// `🔄 重新整理清單` in an open picker: always asks the agent again.
    async fn handle_config_refresh_button(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        // acp_cfgrefresh:{thread|default}:{category}
        let parts: Vec<&str> = comp.data.custom_id.splitn(3, ':').collect();
        let (scope, category) = match parts.as_slice() {
            [_, "thread", category] => (ConfigScope::Thread, *category),
            [_, "default", category] => (ConfigScope::Default, *category),
            _ => return,
        };
        if !matches!(category, "model" | "agent") {
            return;
        }
        if let Err(e) = comp
            .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
            .await
        {
            tracing::error!(error = %e, "failed to acknowledge config refresh");
            return;
        }
        let note = self
            .refresh_config_catalog_note(true)
            .await
            .or_else(|| Some("🔄 已重新取得最新清單。".to_string()));
        let card = self
            .config_picker_card(comp.channel_id.get(), category, scope, note)
            .await;
        if let Err(e) = comp.edit_response(&ctx.http, card.into_edit()).await {
            tracing::error!(error = %e, "failed to show refreshed config picker");
        }
    }

    /// Refresh the stored model list; returns a note only when it failed, so
    /// the picker can say it is showing the older list.
    async fn refresh_config_catalog_note(&self, force: bool) -> Option<String> {
        match self.router.pool().refresh_config_catalog(force).await {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(%error, "failed to refresh config catalog");
                Some(format!(
                    "⚠️ 無法取得最新清單（{}），以下是先前存下的清單。",
                    truncate_for_discord(&error.to_string(), 200)
                ))
            }
        }
    }

    async fn config_picker_card(
        &self,
        channel_id: u64,
        category: &str,
        scope: ConfigScope,
        note: Option<String>,
    ) -> InteractionCard {
        let options = self.config_options_for_scope(channel_id, scope).await;
        let label = config_category_label(category);
        let current = crate::acp::config_prefs::current_label(&options, category)
            .unwrap_or_else(|| "未知".to_string());
        let refresh = config_refresh_row(scope, category);
        let (title, description, colour, mut components) =
            match Self::build_config_components(&options, category, None, scope) {
                Some(rows) => {
                    let (title, description) = match scope {
                        ConfigScope::Thread => (
                            format!("⚙️ 選擇這個 thread 的 {label}"),
                            format!(
                                "目前：**{current}**\n選擇後套用到這個 thread，之後 reset、重啟或新的 session 都會沿用。"
                            ),
                        ),
                        ConfigScope::Default => (
                            format!("⚙️ 選擇預設 {label}"),
                            format!(
                                "目前預設：**{current}**\n只影響之後建立、且沒有自選 {label} 的 session；進行中的 thread 不受影響。"
                            ),
                        ),
                    };
                    (title, description, 0x5865F2, rows)
                }
                None => (
                    format!("⚠️ 還沒有可選的 {label}"),
                    format!(
                        "Bot 還沒取得 {label} 清單。按下「🔄 重新整理清單」，或在任一 task thread 傳送一則訊息後再試。"
                    ),
                    0xFEE75C,
                    Vec::new(),
                ),
            };
        components.push(refresh);
        InteractionCard {
            content: note.unwrap_or_default(),
            embed: CreateEmbed::new()
                .title(title)
                .description(description)
                .colour(colour),
            components,
        }
    }

    async fn handle_usage_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let thread_key = format!("discord:{}", cmd.channel_id.get());

        if !self.router.pool().has_active_session(&thread_key).await {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(
                        "⚠️ No active session. Start a conversation first by @mentioning the bot.",
                    )
                    .ephemeral(true),
            );
            if let Err(e) = cmd.create_response(&ctx.http, response).await {
                tracing::error!(error = %e, "failed to respond to /usage command");
            }
            return;
        }

        // The ACP round-trip can exceed Discord's 3-second interaction
        // deadline — acknowledge with a deferred ephemeral response first.
        let defer = CreateInteractionResponse::Defer(
            CreateInteractionResponseMessage::new().ephemeral(true),
        );
        if let Err(e) = cmd.create_response(&ctx.http, defer).await {
            tracing::error!(error = %e, "failed to defer /usage response");
            return;
        }

        let followup = match self.router.pool().get_usage(&thread_key).await {
            Ok(report) => {
                let (content, embed) = build_usage_reply(&report);
                CreateInteractionResponseFollowup::new()
                    .content(content)
                    .embed(embed)
                    .ephemeral(true)
            }
            Err(e) => CreateInteractionResponseFollowup::new()
                .content(format!("⚠️ {e}"))
                .ephemeral(true),
        };
        if let Err(e) = cmd.create_followup(&ctx.http, followup).await {
            tracing::error!(error = %e, "failed to send /usage followup");
        }
    }

    async fn handle_cancel_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        let thread_key = format!("discord:{}", cmd.channel_id.get());
        let result = self.router.pool().cancel_session(&thread_key).await;
        let stopped = result.is_ok();
        if stopped {
            self.report_session_event(cmd.channel_id.get(), "stopped")
                .await;
        }

        let msg = match result {
            Ok(()) => "🛑 Cancel signal sent.".to_string(),
            Err(e) => format!("⚠️ {e}"),
        };

        let (title, colour) = if stopped {
            ("🛑 Stop requested", 0x57F287)
        } else {
            ("⚠️ Nothing stopped", 0xFEE75C)
        };
        let response =
            CreateInteractionResponse::Message(command_feedback_card(title, msg, colour));
        if let Err(e) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to respond to /cancel command");
        }
    }

    async fn handle_cancel_all_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        // `/session stop-all` is the escape hatch: stop the in-flight turn AND clear
        // every lane's buffer in this thread, so a human can intervene from a clean slate.
        let session_key = format!("discord:{}", cmd.channel_id.get());
        let dropped = self
            .dispatcher
            .cancel_buffered_thread("discord", &cmd.channel_id.get().to_string());

        let cancel_result = self.router.pool().cancel_session(&session_key).await;
        if cancel_result.is_ok() {
            self.report_session_event(cmd.channel_id.get(), "stopped")
                .await;
        }

        // Buffer count is approximate (sweep races with new arrivals) so we surface
        // a binary "cleared / nothing" signal rather than a misleading exact number.
        let msg = match (cancel_result, dropped) {
            (Ok(()), 0) => "🛑 Cancel signal sent.".to_string(),
            (Ok(()), _) => "🛑 Cancel signal sent. Buffered messages cleared.".to_string(),
            (Err(_), 0) => {
                "⚠️ Nothing to cancel — no active session and no buffered messages.".to_string()
            }
            (Err(_), _) => "🛑 Buffered messages cleared. No active session to cancel.".to_string(),
        };

        let response = CreateInteractionResponse::Message(command_feedback_card(
            "🧹 Stop & clear",
            msg,
            0xED4245,
        ));
        if let Err(e) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to respond to /cancel-all command");
        }
    }

    async fn handle_reset_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        // `/session reset` clears every lane's buffer and tears down the shared
        // ACP session — the next message in the thread starts a fresh conversation.
        let session_key = format!("discord:{}", cmd.channel_id.get());
        let dropped = self
            .dispatcher
            .cancel_buffered_thread("discord", &cmd.channel_id.get().to_string());

        let result = self.router.pool().reset_session(&session_key).await;
        if result.is_ok() {
            self.report_session_event(cmd.channel_id.get(), "closed")
                .await;
        }

        let msg = match result {
            Ok(()) if dropped > 0 => {
                format!("🔄 Session reset. Dropped {dropped} buffered message(s). Start a new conversation!")
            }
            Ok(()) => "🔄 Session reset. Start a new conversation!".to_string(),
            Err(_) if dropped > 0 => {
                format!("🔄 Dropped {dropped} buffered message(s). No active session to reset.")
            }
            Err(_) => {
                "⚠️ No active session to reset. Start a conversation first by @mentioning the bot."
                    .to_string()
            }
        };

        let response = CreateInteractionResponse::Message(command_feedback_card(
            "🔄 Session reset",
            msg,
            0x5865F2,
        ));
        if let Err(e) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to respond to /reset command");
        }
    }

    async fn handle_remind_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        // Only humans can use `/thread remind`.
        if cmd.user.bot {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Only humans can set reminders.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // `/thread remind` stores its fields under the selected subcommand.
        let opts = cmd
            .data
            .options
            .first()
            .and_then(|option| match &option.value {
                serenity::model::application::CommandDataOptionValue::SubCommand(options) => {
                    Some(options.as_slice())
                }
                _ => None,
            })
            .unwrap_or(&cmd.data.options);
        let targets_raw = opts
            .iter()
            .find(|o| o.name == "targets")
            .and_then(|o| o.value.as_str())
            .unwrap_or("");
        let message = opts
            .iter()
            .find(|o| o.name == "message")
            .and_then(|o| o.value.as_str())
            .unwrap_or("");
        let delay_raw = opts
            .iter()
            .find(|o| o.name == "delay")
            .and_then(|o| o.value.as_str())
            .unwrap_or("");

        if targets_raw.is_empty() || message.is_empty() || delay_raw.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ All fields (targets, message, delay) are required.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // Parse delay
        let delay_secs = match remind::parse_delay(delay_raw) {
            Ok(s) => s,
            Err(e) => {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(format!("⚠️ Invalid delay: {e}"))
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
        };

        if let Err(e) = remind::validate_message(message) {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!("⚠️ {e}"))
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // Strip @everyone / @here to prevent unintended mass pings.
        let message = remind::sanitize_message(message);

        // Extract mention strings from targets (keep raw — Discord renders them)
        let targets: Vec<String> = targets_raw
            .split_whitespace()
            .filter(|t| t.starts_with("<@") && t.ends_with('>'))
            .map(|t| t.to_string())
            .collect();

        if targets.is_empty() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ No valid mentions found in targets. Use @user or @role.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        if targets.len() > remind::MAX_TARGETS {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!(
                        "⚠️ Too many targets (max {}). Use a @role instead.",
                        remind::MAX_TARGETS
                    ))
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // F4: Per-user rate limit (max 5 active reminders)
        let user_id = cmd.user.id.get();
        let pending = self.reminder_store.pending().await;
        let user_count = pending.iter().filter(|r| r.sender_id == user_id).count();
        if user_count >= 5 {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ You already have 5 active reminders. Wait for some to fire before adding more.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        let fire_at = chrono::Utc::now() + chrono::Duration::seconds(delay_secs as i64);
        let reminder = remind::Reminder {
            id: uuid::Uuid::new_v4().to_string(),
            channel_id: cmd.channel_id.get(),
            sender_id: cmd.user.id.get(),
            targets: targets.clone(),
            message: message.clone(),
            fire_at,
            created_at: chrono::Utc::now(),
        };

        // Persist and schedule
        self.reminder_store.add(reminder.clone()).await;
        self.scheduled_ids.lock().await.insert(reminder.id.clone());
        remind::schedule_reminder(ctx.http.clone(), self.reminder_store.clone(), reminder);

        let delay_str = remind::format_delay(delay_secs);
        let response = CreateInteractionResponse::Message(command_feedback_card(
            "⏰ Reminder scheduled",
            format!(
                "Will fire in **{delay_str}** and mention {}\n\n{}",
                targets.join(" "),
                message
            ),
            0x57F287,
        ));
        if let Err(e) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to respond to /remind command");
        }
    }

    async fn handle_auth_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        // Reject bot users — consistent with `/thread remind`.
        if cmd.user.bot {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🤖 Bots cannot use `/account auth`.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // Access control — only allowed users can trigger auth.
        if is_denied_user(
            false,
            self.allow_all_users,
            &self.allowed_users,
            cmd.user.id.get(),
        ) {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 You are not allowed to use this bot.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // DM-only — auth codes are sensitive; reject if not in a DM channel.
        if cmd.guild_id.is_some() {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🔒 `/account auth` is only available in DMs. Please DM me and run it there.")
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        // Single-flight guard — prevent concurrent /auth invocations.
        static AUTH_IN_PROGRESS: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if AUTH_IN_PROGRESS.swap(true, std::sync::atomic::Ordering::Acquire) {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(
                        "⚠️ Authentication already in progress. Please wait for it to complete.",
                    )
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        let auth_cmd = ["OPENAB_AGENT_LOGIN_COMMAND", "OPENAB_AGENT_AUTH_COMMAND"]
            .into_iter()
            .find_map(|key| {
                std::env::var(key)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            });
        let auth_cmd = match auth_cmd {
            Some(command) => command,
            None => {
                AUTH_IN_PROGRESS.store(false, std::sync::atomic::Ordering::Release);
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(
                            "⚠️ No login command configured (`OPENAB_AGENT_LOGIN_COMMAND` or legacy `OPENAB_AGENT_AUTH_COMMAND` not set).",
                        )
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
        };

        // Acknowledge with a deferred ephemeral response so we have time to run the command.
        let defer = CreateInteractionResponse::Defer(
            CreateInteractionResponseMessage::new().ephemeral(true),
        );
        if let Err(e) = cmd.create_response(&ctx.http, defer).await {
            AUTH_IN_PROGRESS.store(false, std::sync::atomic::Ordering::Release);
            tracing::error!(error = %e, "failed to defer /auth response");
            return;
        }

        let http = ctx.http.clone();
        let token = cmd.token.clone();
        let user_id = cmd.user.id.get();

        tokio::spawn(async move {
            use std::sync::Arc;
            use tokio::io::AsyncBufReadExt;
            use tokio::process::Command as TokioCommand;

            // Drop guard ensures AUTH_IN_PROGRESS is cleared even on panic.
            struct AuthGuard;
            impl Drop for AuthGuard {
                fn drop(&mut self) {
                    AUTH_IN_PROGRESS.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let _guard = AuthGuard;

            info!(user_id, "/auth: starting auth command");

            let child = TokioCommand::new("sh")
                .arg("-c")
                .arg(&auth_cmd)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn();

            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(error = %e, "/auth: failed to spawn auth command");
                    let _ = http
                        .create_followup_message(
                            &token,
                            &CreateInteractionResponseFollowup::new()
                                .content(format!("❌ Failed to start auth command: {e}"))
                                .ephemeral(true),
                            Vec::new(),
                        )
                        .await;
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let url_found = Arc::new(tokio::sync::Notify::new());

            // Spawn background drain tasks — they run to EOF, keeping pipes open.
            let lines_out = lines.clone();
            let url_found_out = url_found.clone();
            let stdout_task = tokio::spawn(async move {
                if let Some(stdout) = stdout {
                    let mut reader = tokio::io::BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = reader.next_line().await {
                        let has_url = line.contains("http://") || line.contains("https://");
                        lines_out
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(line);
                        if has_url {
                            url_found_out.notify_one();
                        }
                    }
                }
            });

            let lines_err = lines.clone();
            let url_found_err = url_found.clone();
            let stderr_task = tokio::spawn(async move {
                if let Some(stderr) = stderr {
                    let mut reader = tokio::io::BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = reader.next_line().await {
                        let has_url = line.contains("http://") || line.contains("https://");
                        lines_err
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(line);
                        if has_url {
                            url_found_err.notify_one();
                        }
                    }
                }
            });

            // Wait for a URL to appear, the command to exit early, or a 30s timeout.
            let mut early_exit: Option<std::io::Result<std::process::ExitStatus>> = None;
            tokio::select! {
                _ = url_found.notified() => {
                    info!("/auth: URL detected in output");
                    // Brief sleep to let trailing lines (code/instructions) be captured.
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                res = child.wait() => {
                    // The auth command exited before printing a URL — fail fast
                    // instead of waiting out the full collection window.
                    warn!("/auth: auth command exited before a URL was detected");
                    early_exit = Some(res);
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    warn!("/auth: 30s URL-collection window expired without detecting URL");
                }
            }

            // Handle an early exit (the command terminated during the URL window).
            if let Some(res) = early_exit {
                let _ = tokio::join!(stdout_task, stderr_task);
                let collected =
                    strip_ansi_codes(&lines.lock().unwrap_or_else(|e| e.into_inner()).join("\n"));
                let detail = if collected.trim().is_empty() {
                    String::new()
                } else {
                    let snippet: String = collected.chars().take(500).collect();
                    format!("\n```\n{snippet}\n```")
                };
                let content = match res {
                    Ok(status) if status.success() => {
                        format!(
                            "⚠️ Auth command exited (status 0) before a login URL was detected. Run `/account auth` again to retry.{detail}"
                        )
                    }
                    Ok(status) => {
                        format!(
                            "❌ Auth command exited early ({status}) before producing a login URL.{detail}"
                        )
                    }
                    Err(e) => format!("❌ Error waiting for auth command: {e}"),
                };
                let _ = http
                    .create_followup_message(
                        &token,
                        &CreateInteractionResponseFollowup::new()
                            .content(content)
                            .ephemeral(true),
                        Vec::new(),
                    )
                    .await;
                return;
            }

            let collected_lines = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();

            if collected_lines.is_empty() {
                warn!("/auth: no output captured, killing child process");
                let _ = child.kill().await;
                let _ = tokio::join!(stdout_task, stderr_task);
                let _ = http.create_followup_message(
                    &token,
                    &CreateInteractionResponseFollowup::new()
                        .content("⚠️ Login command produced no output within 30 seconds. Verify `OPENAB_AGENT_LOGIN_COMMAND` (or legacy `OPENAB_AGENT_AUTH_COMMAND`) is set and prints a login URL to stdout/stderr.")
                        .ephemeral(true),
                    Vec::new(),
                ).await;
                return;
            }

            // Send the captured output as plain text (no code block) so URLs are
            // clickable in Discord.
            let output = strip_ansi_codes(&collected_lines.join("\n"));
            let output = ensure_url_separation(&output);
            let prefix = "🔐 **Agent Authentication**\n\n";
            let suffix = "\n\nFollow the instructions above. Waiting for authorization...";
            // Discord enforces the 2000-char limit in UTF-16 code units; budget and
            // truncate by UTF-16 units rather than Unicode scalar values. See
            // `truncate_to_utf16_budget` for the testable implementation.
            let truncated = truncate_to_utf16_budget(&output, prefix, suffix, 2000);
            let msg = format!("{prefix}{truncated}{suffix}");
            let _ = http
                .create_followup_message(
                    &token,
                    &CreateInteractionResponseFollowup::new()
                        .content(msg)
                        .ephemeral(true),
                    Vec::new(),
                )
                .await;

            // Wait for the process to complete (user authorizes in browser).
            // Use 14min (not 15) to leave headroom for the Discord interaction token TTL.
            let timeout = std::time::Duration::from_secs(14 * 60);
            match tokio::time::timeout(timeout, child.wait()).await {
                Ok(Ok(status)) if status.success() => {
                    info!("/auth: authentication successful");
                    let _ = http
                        .create_followup_message(
                            &token,
                            &CreateInteractionResponseFollowup::new()
                                .content("✅ Authentication successful!")
                                .ephemeral(true),
                            Vec::new(),
                        )
                        .await;
                }
                Ok(Ok(status)) => {
                    warn!(%status, "/auth: authentication failed");
                    let _ = http
                        .create_followup_message(
                            &token,
                            &CreateInteractionResponseFollowup::new()
                                .content(format!(
                                    "❌ Authentication failed (exit code: {}).",
                                    status
                                ))
                                .ephemeral(true),
                            Vec::new(),
                        )
                        .await;
                }
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "/auth: error waiting for auth process");
                    let _ = http
                        .create_followup_message(
                            &token,
                            &CreateInteractionResponseFollowup::new()
                                .content(format!("❌ Auth process error: {e}"))
                                .ephemeral(true),
                            Vec::new(),
                        )
                        .await;
                }
                Err(_) => {
                    warn!("/auth: timed out waiting for authorization");
                    let _ = child.kill().await;
                    let _ = http
                        .create_followup_message(
                            &token,
                            &CreateInteractionResponseFollowup::new()
                                .content("⏰ Authentication timed out. Run `/account auth` again to retry.")
                                .ephemeral(true),
                            Vec::new(),
                        )
                        .await;
                }
            }

            // Let background drain tasks complete.
            let _ = tokio::join!(stdout_task, stderr_task);
        });
    }

    async fn handle_export_thread_command(
        &self,
        ctx: &Context,
        cmd: &serenity::model::application::CommandInteraction,
    ) {
        if is_denied_user(
            false,
            self.allow_all_users,
            &self.allowed_users,
            cmd.user.id.get(),
        ) {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("🚫 You are not allowed to use this bot.")
                    .ephemeral(true),
            );
            if let Err(e) = cmd.create_response(&ctx.http, response).await {
                tracing::error!(error = %e, "failed to deny /export-thread command");
            }
            return;
        }

        let channel_id = cmd.channel_id;
        let effective_allowed_channels = self.effective_allowed_channels();
        let (export_allowed, export_name) = match channel_id.to_channel(&ctx.http).await {
            Ok(serenity::model::channel::Channel::Guild(gc)) => {
                let in_allowed_channel = self.allow_all_channels
                    || effective_allowed_channels.contains(&channel_id.get());
                let (in_thread, _) = detect_thread(
                    gc.thread_metadata.is_some(),
                    gc.parent_id.map(|id| id.get()),
                    gc.owner_id.map(|id| id.get()),
                    ctx.cache.current_user().id.get(),
                    &effective_allowed_channels,
                    self.allow_all_channels,
                    in_allowed_channel,
                );
                (in_thread, gc.name.clone())
            }
            Ok(serenity::model::channel::Channel::Private(_)) => (self.allow_dm, "dm".to_string()),
            Ok(_) => (false, "channel".to_string()),
            Err(e) => {
                tracing::warn!(channel_id = %channel_id, error = %e, "failed to inspect channel for export");
                (false, "channel".to_string())
            }
        };

        if !export_allowed {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content("⚠️ Run this command inside an allowed Discord thread or DM.")
                    .ephemeral(true),
            );
            if let Err(e) = cmd.create_response(&ctx.http, response).await {
                tracing::error!(error = %e, "failed to respond to /export-thread rejection");
            }
            return;
        }

        // --- Parse and validate filter params (mutual exclusion) ---
        let opts = cmd
            .data
            .options
            .first()
            .and_then(|option| match &option.value {
                serenity::model::application::CommandDataOptionValue::SubCommand(options) => {
                    Some(options.as_slice())
                }
                _ => None,
            })
            .unwrap_or(&cmd.data.options);
        let limit_opt = opts
            .iter()
            .find(|o| o.name == "limit")
            .and_then(|o| o.value.as_i64());
        let since_opt = opts
            .iter()
            .find(|o| o.name == "since")
            .and_then(|o| o.value.as_str());
        let days_opt = opts
            .iter()
            .find(|o| o.name == "days")
            .and_then(|o| o.value.as_i64());
        let all_opt = opts
            .iter()
            .find(|o| o.name == "all")
            .and_then(|o| o.value.as_bool())
            .unwrap_or(false);

        let filter_count = limit_opt.is_some() as u8
            + since_opt.is_some() as u8
            + days_opt.is_some() as u8
            + all_opt as u8;
        if filter_count > 1 {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(
                        "⚠️ Please specify only one filter: `limit`, `since`, `days`, or `all`.",
                    )
                    .ephemeral(true),
            );
            let _ = cmd.create_response(&ctx.http, response).await;
            return;
        }

        let filter = if all_opt {
            ExportFilter::All
        } else if let Some(n) = limit_opt {
            if !(1..=5000).contains(&n) {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ `limit` must be between 1 and 5000.")
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
            ExportFilter::Limit(n as usize)
        } else if let Some(id_str) = since_opt {
            match id_str.parse::<u64>() {
                Ok(id) if id > 0 => ExportFilter::After(MessageId::new(id)),
                _ => {
                    let response = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("⚠️ `since` must be a valid message ID (right-click a message → Copy Message ID).")
                            .ephemeral(true),
                    );
                    let _ = cmd.create_response(&ctx.http, response).await;
                    return;
                }
            }
        } else if let Some(d) = days_opt {
            if !(1..=365).contains(&d) {
                let response = CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("⚠️ `days` must be between 1 and 365.")
                        .ephemeral(true),
                );
                let _ = cmd.create_response(&ctx.http, response).await;
                return;
            }
            let since_ts = chrono::Utc::now() - chrono::Duration::days(d);
            let ts_ms = since_ts.timestamp_millis() as u64;
            ExportFilter::After(timestamp_ms_to_snowflake(ts_ms))
        } else {
            // Default: export last 100 messages (use limit:N or all:true for more)
            ExportFilter::Limit(100)
        };

        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content("Preparing thread export...")
                .ephemeral(true),
        );
        if let Err(e) = cmd.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to acknowledge /export-thread command");
            return;
        }

        match export_channel_messages(
            &ctx.http,
            channel_id,
            &export_name,
            cmd.attachment_size_limit,
            filter,
        )
        .await
        {
            Ok(result) => {
                let mut content = format!("Exported {} messages.", result.written);
                if result.hit_cap {
                    content.push_str(&format!(
                        " Only the most recent {} messages were fetched — older messages were not included.",
                        result.fetched
                    ));
                }
                if result.byte_truncated {
                    content.push_str(&format!(
                        " Transcript truncated to fit Discord's attachment size limit ({} of {} fetched messages included).",
                        result.written, result.fetched
                    ));
                }
                let attachment =
                    CreateAttachment::bytes(result.transcript.into_bytes(), result.filename);
                let followup = CreateInteractionResponseFollowup::new()
                    .content(content)
                    .add_file(attachment)
                    .ephemeral(true);
                if let Err(e) = cmd.create_followup(&ctx.http, followup).await {
                    tracing::error!(error = %e, "failed to send /export-thread attachment");
                }
            }
            Err(e) => {
                tracing::warn!(channel_id = %channel_id, error = %e, "failed to export thread");
                let followup = CreateInteractionResponseFollowup::new()
                    .content(format!("⚠️ Failed to export thread: {e}"))
                    .ephemeral(true);
                if let Err(e) = cmd.create_followup(&ctx.http, followup).await {
                    tracing::error!(error = %e, "failed to send /export-thread error");
                }
            }
        }
    }

    async fn handle_config_select(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        let custom_id = comp.data.custom_id.as_str();
        let (scope, config_id) = if let Some(id) = custom_id.strip_prefix("acp_cfgdef_") {
            (ConfigScope::Default, id.to_string())
        } else if let Some(id) = custom_id.strip_prefix("acp_config_") {
            (ConfigScope::Thread, id.to_string())
        } else {
            return;
        };
        if config_id.is_empty() {
            return;
        }

        let selected_value = match &comp.data.kind {
            ComponentInteractionDataKind::StringSelect { values } => match values.first() {
                Some(v) => v.clone(),
                None => return,
            },
            _ => return,
        };

        let channel_id = comp.channel_id.get();
        let thread_key = format!("discord:{channel_id}");
        let pool = self.router.pool();
        let name_in = |options: &[ConfigOption]| {
            options
                .iter()
                .find(|o| o.id == config_id)
                .and_then(|o| o.options.iter().find(|v| v.value == selected_value))
                .map(|v| v.name.clone())
                .unwrap_or_else(|| selected_value.clone())
        };

        let response_msg = match scope {
            ConfigScope::Thread => match pool
                .choose_config(&thread_key, &config_id, &selected_value)
                .await
            {
                Ok(outcome) => {
                    let options = pool.config_view(&thread_key).await;
                    let name = name_in(&options);
                    if config_id == "model" {
                        self.show_task_model(ctx, channel_id, &name).await;
                    }
                    match outcome {
                        ConfigChoiceOutcome::Applied => format!("✅ 已切換為 **{name}**。"),
                        ConfigChoiceOutcome::NextTurn => format!(
                            "✅ 已改為 **{name}**。目前這一輪不受影響，下一則訊息開始使用。"
                        ),
                        ConfigChoiceOutcome::NextSession => {
                            format!("✅ 已改為 **{name}**，下一個 session 開始時套用。")
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to set config option");
                    format!("❌ 無法切換：{e}")
                }
            },
            ConfigScope::Default => {
                match pool.choose_default_config(&config_id, &selected_value) {
                    Ok(()) => format!(
                        "✅ 預設已改為 **{}**。之後沒有自選的新 session 會使用它；進行中的 thread 不受影響。",
                        name_in(&pool.config_default_view())
                    ),
                    Err(e) => {
                        tracing::error!(error = %e, "failed to set default config option");
                        format!("❌ 無法更新預設：{e}")
                    }
                }
            }
        };

        let response = CreateInteractionResponse::UpdateMessage(
            CreateInteractionResponseMessage::new()
                .content(response_msg)
                .embeds(vec![])
                .components(vec![]),
        );

        if let Err(e) = comp.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, "failed to respond to config select");
        }
    }

    /// Show a newly chosen model on the thread's Task Status Card right away
    /// instead of after the next turn.
    async fn show_task_model(&self, ctx: &Context, thread_id: u64, model: &str) {
        let task = match self.task_registry.set_model(thread_id, model) {
            Ok(Some(task)) => task,
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(%error, thread_id, "no task record to show the chosen model on");
                return;
            }
        };
        let Some(message_id) = task.status_message_id else {
            return;
        };
        if let Err(error) = ChannelId::new(task.thread_id)
            .edit_message(&ctx.http, MessageId::new(message_id), task_status_edit(&task))
            .await
        {
            tracing::warn!(%error, thread_id, "failed to refresh Task Status after model change");
        }
    }

    async fn handle_pagination(
        &self,
        ctx: &Context,
        comp: &serenity::model::application::ComponentInteraction,
    ) {
        // Parse custom_id format: acp_pg:{category}:{page} / acp_pgdef:{category}:{page}
        let parts: Vec<&str> = comp.data.custom_id.splitn(3, ':').collect();
        let (scope, category, page) = match parts.as_slice() {
            [prefix, cat, pg] => match (ConfigScope::from_page_prefix(prefix), pg.parse::<usize>()) {
                (Some(scope), Ok(p)) => (scope, *cat, p),
                _ => return,
            },
            _ => return,
        };

        // Only allow known config categories.
        if !matches!(category, "model" | "agent") {
            return;
        }

        let options = self
            .config_options_for_scope(comp.channel_id.get(), scope)
            .await;
        let label = config_category_label(category);
        let response = match Self::build_config_components(&options, category, Some(page), scope) {
            Some(mut rows) => {
                rows.push(config_refresh_row(scope, category));
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new().components(rows),
                )
            }
            None => CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content(format!("⚠️ 目前沒有可選的 {label}。"))
                    .embeds(vec![])
                    .components(vec![]),
            ),
        };

        if let Err(e) = comp.create_response(&ctx.http, response).await {
            tracing::error!(error = %e, category, "failed to respond to pagination");
        }
    }
}

// --- Discord-specific helpers ---

/// Render the body lines of a usage report (everything except the plan title
/// and billing-cycle footer). Returns the text and whether any breakdown is
/// over its plan limit.
fn format_usage_body(report: &UsageReport) -> (String, bool) {
    let mut lines: Vec<String> = Vec::new();
    let mut over_limit = false;

    for b in &report.breakdowns {
        match b.limit {
            Some(limit) => {
                let pct = b.percentage.unwrap_or_else(|| {
                    if limit > 0.0 {
                        (b.used / limit * 100.0).round() as u64
                    } else {
                        0
                    }
                });
                if pct > 100 {
                    over_limit = true;
                }
                // 10-slot progress bar, clamped at 100%.
                let filled = (pct.min(100) as usize) / 10;
                let bar: String = "█".repeat(filled) + &"░".repeat(10 - filled);
                lines.push(format!(
                    "{}: {:.2} / {:.0} `{}` {}%{}",
                    b.display_name,
                    b.used,
                    limit,
                    bar,
                    pct,
                    if pct > 100 { " ⚠️" } else { "" }
                ));
            }
            // No per-user cap (e.g. pooled enterprise credits).
            None => lines.push(format!("{}: {:.2} used", b.display_name, b.used)),
        }
        if let Some(charges) = b.overage_charges {
            if charges > 0.0 {
                lines.push(format!(
                    "Overage charges: {:.2} {}",
                    charges,
                    b.currency.as_deref().unwrap_or("USD")
                ));
            }
        }
    }

    (lines.join("\n"), over_limit)
}

/// Build the /usage reply as full-size message content plus a minimal
/// color-strip embed. Discord renders embed descriptions at a smaller font
/// than message content, so the report body lives in `content` (normal font)
/// while the embed carries only the at-a-glance color signal (green within
/// the plan limit, red when any breakdown is over) and the billing-cycle
/// footer.
fn build_usage_reply(report: &UsageReport) -> (String, CreateEmbed) {
    let (body, over_limit) = format_usage_body(report);
    let content = format!("📊 **Usage — {}**\n{}", report.plan_name, body);
    let mut embed = CreateEmbed::new().colour(if over_limit { 0xE74C3C } else { 0x2ECC71 });
    if let Some(reset) = &report.billing_cycle_reset {
        embed = embed.footer(CreateEmbedFooter::new(format!(
            "Billing cycle resets {reset}"
        )));
    }
    (content, embed)
}

fn discord_msg_ref(msg: &Message) -> MessageRef {
    MessageRef {
        channel: ChannelRef {
            platform: "discord".into(),
            channel_id: msg.channel_id.get().to_string(),
            thread_id: None,
            parent_id: None,
            origin_event_id: None,
        },
        message_id: msg.id.to_string(),
    }
}

struct ExportResult {
    filename: String,
    transcript: String,
    /// Messages successfully pulled from Discord.
    fetched: usize,
    /// Messages that fit in the transcript (≤ `fetched`; differs when the
    /// attachment-size limit truncates).
    written: usize,
    /// We stopped fetching because we hit the message cap and the thread still
    /// has more messages we did not include.
    hit_cap: bool,
    /// Transcript was cut to keep the attachment under Discord's size limit.
    byte_truncated: bool,
}

/// Filter mode for export_channel_messages.
enum ExportFilter {
    /// Fetch all messages (newest-first via `before`), capped at THREAD_EXPORT_MESSAGE_LIMIT.
    All,
    /// Fetch the most recent N messages (newest-first via `before`).
    Limit(usize),
    /// Fetch messages after a synthetic snowflake (newest-first via `before`, with boundary filtering).
    After(MessageId),
}

/// Discord epoch: 2015-01-01T00:00:00Z in milliseconds.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Convert a UTC timestamp (in milliseconds since Unix epoch) to a synthetic
/// Discord snowflake suitable for use as an `after` cursor.
fn timestamp_ms_to_snowflake(timestamp_ms: u64) -> MessageId {
    let discord_ms = timestamp_ms.saturating_sub(DISCORD_EPOCH_MS);
    // Snowflake IDs use NonZeroU64 in serenity; ensure at least 1.
    MessageId::new((discord_ms << 22).max(1))
}

async fn export_channel_messages(
    http: &Http,
    channel_id: ChannelId,
    channel_name: &str,
    attachment_size_limit: u32,
    filter: ExportFilter,
) -> anyhow::Result<ExportResult> {
    let cap = match &filter {
        ExportFilter::Limit(n) => *n,
        _ => THREAD_EXPORT_MESSAGE_LIMIT,
    };

    let mut messages = Vec::new();
    let mut hit_cap = false;

    match &filter {
        ExportFilter::All | ExportFilter::Limit(_) => {
            // Fetch newest-first using `before` pagination, then reverse.
            let mut before = None;
            loop {
                if messages.len() >= cap {
                    hit_cap = true;
                    break;
                }
                let remaining = cap - messages.len();
                let limit = remaining.min(100) as u8;
                let mut request = GetMessages::new().limit(limit);
                if let Some(before_id) = before {
                    request = request.before(before_id);
                }
                let batch = channel_id.messages(http, request).await?;
                if batch.is_empty() {
                    break;
                }
                before = batch.last().map(|m| m.id);
                let batch_len = batch.len();
                messages.extend(batch);
                if batch_len < limit as usize {
                    break;
                }
            }
            // Probe to confirm we actually left messages behind.
            if hit_cap {
                let probe = GetMessages::new().limit(1);
                let probe = if let Some(before_id) = before {
                    probe.before(before_id)
                } else {
                    probe
                };
                if matches!(channel_id.messages(http, probe).await, Ok(b) if b.is_empty()) {
                    hit_cap = false;
                }
            }
            messages.reverse();
        }
        ExportFilter::After(after_id) => {
            // Fetch newest-first using `before` pagination, stop when we hit
            // messages at or before the filter boundary. This ensures that when
            // the cap is reached, we keep the *newest* messages in the window.
            let mut before = None;
            loop {
                if messages.len() >= cap {
                    hit_cap = true;
                    break;
                }
                let remaining = cap - messages.len();
                let limit = remaining.min(100) as u8;
                let mut request = GetMessages::new().limit(limit);
                if let Some(before_id) = before {
                    request = request.before(before_id);
                }
                let batch = channel_id.messages(http, request).await?;
                if batch.is_empty() {
                    break;
                }
                before = batch.last().map(|m| m.id);
                let batch_len = batch.len();
                // Filter out messages at or before the boundary.
                let filtered: Vec<_> = batch.into_iter().filter(|m| m.id > *after_id).collect();
                let hit_boundary = filtered.len() < batch_len;
                messages.extend(filtered);
                if hit_boundary {
                    // We've reached the time boundary; no need to fetch older.
                    break;
                }
                if batch_len < limit as usize {
                    break;
                }
            }
            // Probe only if we stopped due to cap (not boundary).
            if hit_cap {
                let probe = GetMessages::new().limit(1);
                let probe = if let Some(before_id) = before {
                    probe.before(before_id)
                } else {
                    probe
                };
                if let Ok(batch) = channel_id.messages(http, probe).await {
                    // If the next message is beyond our filter boundary,
                    // we didn't actually leave relevant messages behind.
                    let has_more_in_window = batch.iter().any(|m| m.id > *after_id);
                    if !has_more_in_window {
                        hit_cap = false;
                    }
                }
            }
            messages.reverse();
        }
    }

    let filename = export_filename(channel_id, channel_name);
    if attachment_size_limit < 2048 {
        tracing::warn!(
            attachment_size_limit,
            "attachment_size_limit is very small; export will likely be truncated"
        );
    }
    let max_bytes = usize::try_from(attachment_size_limit)
        .unwrap_or(8 * 1024 * 1024)
        .saturating_sub(1024)
        .max(1024);
    let (transcript, written, byte_truncated) =
        format_thread_export(channel_id, channel_name, &messages, max_bytes);
    let fetched = messages.len();

    Ok(ExportResult {
        filename,
        transcript,
        fetched,
        written,
        hit_cap,
        byte_truncated,
    })
}

fn format_thread_export(
    channel_id: ChannelId,
    channel_name: &str,
    messages: &[Message],
    max_bytes: usize,
) -> (String, usize, bool) {
    let header = format!(
        "Discord thread export\nChannel: {channel_name} ({channel_id})\nMessages: {}\n\n",
        messages.len()
    );
    let entries: Vec<String> = messages.iter().map(format_export_message).collect();
    assemble_export(&header, &entries, max_bytes)
}

/// Build the transcript body from a pre-rendered header and a list of
/// already-formatted message entries, honouring `max_bytes`.
///
/// Returns `(transcript, written, truncated)` where `written` is the number of
/// entries actually included. Split out from `format_thread_export` so the
/// truncation boundary logic can be unit-tested without constructing real
/// `serenity::model::channel::Message` values.
fn assemble_export(header: &str, entries: &[String], max_bytes: usize) -> (String, usize, bool) {
    let mut out = String::from(header);
    let mut written = 0;
    let mut truncated = false;

    for entry in entries {
        if out.len() + entry.len() > max_bytes {
            truncated = true;
            break;
        }
        out.push_str(entry);
        written += 1;
    }

    if truncated {
        let note = "\n[Export truncated to fit Discord attachment size limit]\n";
        let room = max_bytes.saturating_sub(out.len());
        if room >= note.len() {
            out.push_str(note);
        }
    }

    (out, written, truncated)
}

fn format_export_message(msg: &Message) -> String {
    let bot_marker = if msg.author.bot { " [bot]" } else { "" };
    let mut out = format!(
        "[{}] {}{} ({})\n",
        msg.timestamp, msg.author.name, bot_marker, msg.author.id
    );

    if msg.content.is_empty() {
        out.push_str("(no text)\n");
    } else {
        out.push_str(&msg.content);
        out.push('\n');
    }

    for attachment in &msg.attachments {
        let mime = attachment.content_type.as_deref().unwrap_or("unknown");
        out.push_str(&format!(
            "[attachment] {} ({} bytes, {}): {}\n",
            attachment.filename, attachment.size, mime, attachment.url
        ));
    }

    out.push('\n');
    out
}

fn export_filename(channel_id: ChannelId, channel_name: &str) -> String {
    let safe_name = sanitize_filename_component(channel_name);
    format!("discord-thread-{safe_name}-{channel_id}.txt")
}

/// Reduce a free-form Discord channel/thread name to a safe ASCII filename
/// fragment.
///
/// Non-ASCII characters are dropped silently — a purely-Chinese thread name
/// like "扈三娘的房間" yields a date-based fallback (e.g. `"20260512"`).
/// The caller appends the channel ID, which already guarantees uniqueness,
/// and an ASCII fragment plays nicer with downstream tools (mail attachments,
/// S3 keys, browser save-as dialogs). The 64-byte cap leaves room for the
/// `discord-thread-` prefix and the channel-ID suffix within typical
/// filesystem limits.
fn sanitize_filename_component(input: &str) -> String {
    let mut safe = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            safe.push(ch);
        } else if ch.is_whitespace() || matches!(ch, '.' | '/') {
            safe.push('-');
        }
    }
    let safe = safe.trim_matches('-');
    if safe.is_empty() {
        // Use current date as a human-friendly fallback when the thread name
        // is entirely non-ASCII.
        chrono::Utc::now().format("%Y%m%d").to_string()
    } else {
        safe.chars().take(64).collect()
    }
}

async fn get_or_create_thread(
    ctx: &Context,
    adapter: &Arc<dyn ChatAdapter>,
    msg: &Message,
    prompt: &str,
) -> anyhow::Result<ChannelRef> {
    let channel = msg.channel_id.to_channel(&ctx.http).await?;
    if let serenity::model::channel::Channel::Guild(ref gc) = channel {
        // Already in a thread — reuse it. Uses thread_metadata (see detect_thread()).
        if gc.thread_metadata.is_some() {
            return Ok(ChannelRef {
                platform: "discord".into(),
                channel_id: msg.channel_id.get().to_string(),
                thread_id: None,
                parent_id: None,
                origin_event_id: None,
            });
        }
    }

    let thread_name = format::shorten_thread_name(prompt);
    let parent = ChannelRef {
        platform: "discord".into(),
        channel_id: msg.channel_id.get().to_string(),
        thread_id: None,
        parent_id: None,
        origin_event_id: None,
    };
    let trigger_ref = discord_msg_ref(msg);
    match adapter
        .create_thread(&parent, &trigger_ref, &thread_name)
        .await
    {
        Ok(ch) => Ok(ch),
        Err(e) if is_thread_already_exists_error(&e) => {
            // Another bot won the race from the same trigger message. Discord
            // only allows one thread per message, so refetch the message and
            // join the thread our sibling just created.
            let refreshed = msg
                .channel_id
                .message(&ctx.http, msg.id)
                .await
                .map_err(|fe| {
                    anyhow::anyhow!("thread_already_exists (race), but refetch failed: {fe}")
                })?;
            let existing = refreshed.thread.ok_or_else(|| {
                anyhow::anyhow!(
                    "thread_already_exists (race), but message has no thread after refetch"
                )
            })?;
            tracing::info!(
                channel_id = %msg.channel_id,
                thread_id = %existing.id,
                "joining thread created by sibling bot from same trigger message"
            );
            Ok(ChannelRef {
                platform: "discord".into(),
                channel_id: existing.id.to_string(),
                thread_id: None,
                parent_id: Some(msg.channel_id.get().to_string()),
                origin_event_id: None,
            })
        }
        Err(e) => Err(e),
    }
}

/// Detect Discord's "A thread has already been created for this message" error
/// (JSON error code 160004). Triggered when two bots responding to the same
/// @-mention race to create a thread from the same trigger message.
///
/// Uses string matching because serenity surfaces Discord API errors as
/// formatted strings — there is no structured error code we can match on.
/// Unit tests pin the expected patterns so serenity formatting changes are caught.
fn is_thread_already_exists_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("160004") || msg.contains("already been created")
}

static ROLE_MENTION_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"<@&\d+>").unwrap());

fn resolve_mentions(content: &str, bot_id: UserId, allowed_role_ids: &HashSet<u64>) -> String {
    // 1. Strip the bot's own trigger mention
    let out = content
        .replace(&format!("<@{}>", bot_id), "")
        .replace(&format!("<@!{}>", bot_id), "");
    // 2. Strip allowed role mentions (they triggered the bot, not useful in prompt)
    let out = if allowed_role_ids.is_empty() {
        out
    } else {
        allowed_role_ids
            .iter()
            .fold(out, |s, id| s.replace(&format!("<@&{}>", id), ""))
    };
    // 3. Other user mentions: keep <@UID> as-is so the LLM can mention back
    // 4. Fallback: replace remaining role mentions only (user mentions are preserved)
    let out = ROLE_MENTION_RE.replace_all(&out, "@(role)").to_string();
    out.trim().to_string()
}

fn video_attachment_block(
    filename: &str,
    content_type: Option<&str>,
    size: u64,
    url: &str,
) -> ContentBlock {
    ContentBlock::Text {
        text: format!(
            "[Video attachment]\nfilename: {}\ncontent_type: {}\nsize_bytes: {}\nurl: {}",
            filename,
            content_type.unwrap_or("unknown"),
            size,
            url
        ),
    }
}

fn epub_attachment_block(
    filename: &str,
    content_type: Option<&str>,
    size: u64,
    url: &str,
) -> ContentBlock {
    ContentBlock::Text {
        text: format!(
            "[EPUB attachment]\nfilename: {}\ncontent_type: {}\nsize_bytes: {}\nurl: {} (Discord CDN URL expires; call reading_list_epub_preview now)",
            filename,
            content_type.unwrap_or("application/epub+zip"),
            size,
            url,
        ),
    }
}

/// Build a `SenderContext` for Discord messages.
///
/// Pure function extracted from `EventHandler::message` for testability.
/// When `thread_parent_id` is `Some`, the message is inside a thread:
/// - `channel_id` → parent channel (where the thread lives)
/// - `thread_id`  → thread's own channel ID
///
/// This mirrors Slack's model where `channel_id` is always the parent
/// channel and `thread_id` (thread_ts) identifies the thread.
///
/// Note: `ChannelRef.channel_id` uses the *opposite* convention — it holds
/// the thread's channel ID for routing (Discord API sends to thread by its
/// channel ID). See `ChannelRef` doc comments for details.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_sender_context(
    sender_id: &str,
    sender_name: &str,
    display_name: &str,
    msg_channel_id: &str,
    thread_parent_id: Option<&str>,
    is_bot: bool,
    timestamp: &str,
    message_id: &str,
    receiver_id: &str,
) -> SenderContext {
    SenderContext {
        schema: "openab.sender.v1".into(),
        sender_id: sender_id.to_string(),
        sender_name: sender_name.to_string(),
        display_name: display_name.to_string(),
        channel: "discord".into(),
        channel_id: thread_parent_id.unwrap_or(msg_channel_id).to_string(),
        thread_id: thread_parent_id.map(|_| msg_channel_id.to_string()),
        is_bot,
        timestamp: Some(timestamp.to_string()),
        message_id: Some(message_id.to_string()),
        receiver_id: Some(receiver_id.to_string()),
        output_instructions: Some(vec![
            "When the user asks you to display or send an existing PNG from this session workspace, begin the final answer with one [[attach:relative/path.png]] line per image (maximum 4). Use workspace-relative paths only; never use absolute paths."
                .to_string(),
        ]),
    }
}

/// Pure thread detection: determines whether a channel is a Discord thread
/// in an allowed parent, and whether the bot owns it.
///
/// Returns `(in_allowed_thread, bot_owns)`:
/// - `in_allowed_thread`: true only if the channel IS a thread AND its parent
///   is permitted (via allowlist, `allow_all_channels`, or `in_allowed_channel`).
/// - `bot_owns`: `None` if the channel is not a thread (ownership is meaningless);
///   `Some(true/false)` if it IS a thread, indicating whether the bot owns it.
///
/// Uses `thread_metadata.is_some()` — the canonical way to identify threads.
/// `parent_id` is NOT reliable for thread detection: category children also
/// have `parent_id` set. `parent_id` is only used here for the allowlist check.
///
/// Discord API refs:
/// - Channel Object (parent_id / thread_metadata fields):
///   https://docs.discord.com/developers/resources/channel#channel-object
/// - Thread Metadata ("thread-specific fields not needed by other channels"):
///   https://docs.discord.com/developers/resources/channel#thread-metadata-object
fn detect_thread(
    has_thread_metadata: bool,
    parent_id: Option<u64>,
    owner_id: Option<u64>,
    bot_id: u64,
    allowed_channels: &HashSet<u64>,
    allow_all_channels: bool,
    in_allowed_channel: bool,
) -> (bool, Option<bool>) {
    if !has_thread_metadata {
        return (false, None);
    }
    let in_allowed_thread = in_allowed_channel
        || allow_all_channels
        || parent_id.is_some_and(|pid| allowed_channels.contains(&pid));
    let bot_owns = owner_id.is_some_and(|oid| oid == bot_id);
    (in_allowed_thread, Some(bot_owns))
}

/// Returns `true` if the author should be denied by the user allowlist.
/// Bot authors skip this check — they are gated by `allow_bot_messages` + `trusted_bot_ids`.
pub(crate) fn is_denied_user(
    is_bot: bool,
    allow_all_users: bool,
    allowed_users: &HashSet<u64>,
    user_id: u64,
) -> bool {
    !is_bot && !allow_all_users && !allowed_users.contains(&user_id)
}

/// Returns `true` if a bot message should bypass the `allow_bot_messages` mode check.
/// A trusted bot that @mentions this bot is treated the same as a human @mention —
/// it can pull the bot into a thread regardless of the `allow_bot_messages` setting.
fn is_trusted_bot_mention(
    is_mentioned: bool,
    trusted_bot_ids: &HashSet<u64>,
    author_id: u64,
) -> bool {
    is_mentioned && !trusted_bot_ids.is_empty() && trusted_bot_ids.contains(&author_id)
}

/// Pure decision function: should thread creation be skipped?
/// Returns `true` when the message should reuse the current channel
/// directly (existing thread or DM), `false` when a new thread should
/// be created. Pins the invariant that DMs never call
/// `get_or_create_thread()` — Discord DM channels cannot create threads.
fn should_skip_thread_creation(in_thread: bool, is_dm: bool) -> bool {
    in_thread || is_dm
}

/// Should this message be processed or ignored?
///
/// This *is* the user gate `EventHandler::message` applies — the caller resolves
/// `involved` / `other_bot_present` (which may need an HTTP fetch) and this
/// decides. It used to be a `#[cfg(test)]` copy of an inlined `match`, so the
/// tests pinned a second implementation that could drift from the one that ran.
fn should_process_user_message(
    mode: AllowUsers,
    is_mentioned: bool,
    in_thread: bool,
    involved: bool,
    other_bot_present: bool,
) -> bool {
    if is_mentioned {
        return true;
    }
    match mode {
        AllowUsers::Mentions => false,
        AllowUsers::Involved => in_thread && involved,
        AllowUsers::MultibotMentions => {
            if !in_thread || !involved {
                return false;
            }
            !other_bot_present
        }
    }
}

/// Pure decision function: should a reaction event be processed?
/// Returns `true` if the reaction should trigger the mapped prompt.
///
/// Unlike message gating, reactions have no @mention concept. In
/// MultibotMentions mode, targeting is determined by whether the reaction
/// was placed on this bot's message (`targets_this_bot`).
///
/// This function is called AFTER:
/// - channel/thread allowlist has passed
/// - `is_thread` is known from `detect_thread`
/// - `bot_involved` is from `bot_participated_in_thread` (only if is_thread)
fn should_process_reaction(
    mode: AllowUsers,
    is_thread: bool,
    bot_involved: bool,
    other_bot_present: bool,
    targets_this_bot: bool,
) -> bool {
    match mode {
        AllowUsers::Mentions => false,
        AllowUsers::Involved => is_thread && bot_involved,
        AllowUsers::MultibotMentions => {
            if !is_thread || !bot_involved {
                return false;
            }
            if other_bot_present {
                return targets_this_bot;
            }
            true
        }
    }
}

/// Returns true if any bot message in `messages` contains a turn limit warning.
/// Used to dedup `WarnAndStop` across multiple bot processes sharing a thread. (#530)
/// Note: this is best-effort — a narrow race window exists where two bots fetch
/// simultaneously and both see no warning, resulting in a duplicate. For most
/// deployments this is acceptable; strict once-only semantics would require
/// shared state (e.g. gateway-owned emission or distributed lock).
///
/// Accepts `(is_bot, content)` pairs so the logic can be unit-tested without
/// constructing `serenity::model::channel::Message` values (see existing test
/// boundary comment at `format_thread_export`).
fn turn_limit_warning_present(messages: &[(bool, &str)]) -> bool {
    messages
        .iter()
        .any(|(is_bot, content)| *is_bot && content.contains(BOT_TURN_LIMIT_WARNING_PREFIX))
}

/// Strip ANSI escape sequences (color codes, cursor movement, etc.) from text.
/// Auth CLIs like `codex` emit these for terminal styling, but they render as
/// garbage in Discord messages.
fn strip_ansi_codes(s: &str) -> String {
    static ANSI_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\([A-Z]").unwrap());
    ANSI_RE.replace_all(s, "").into_owned()
}

/// Ensure URLs are not glued to preceding text after ANSI stripping.
/// Discord's markdown parser collapses list-continuation whitespace when a Link
/// node is adjacent to a Text node, causing `accounthttps://...` rendering.
/// This inserts a newline before any URL that immediately follows a non-whitespace char.
fn ensure_url_separation(s: &str) -> String {
    static URL_RE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?P<prev>\S)(?P<url>https?://)").unwrap());
    URL_RE.replace_all(s, "${prev}\n${url}").into_owned()
}

/// Truncate `body` so that, prefixed by `prefix` and suffixed by `suffix`, the
/// whole message fits within `limit` measured in **UTF-16 code units** — which
/// is how Discord enforces its 2000-character message cap. Truncation only ever
/// happens on a `char` boundary, so a multi-byte scalar (e.g. an emoji that
/// encodes as a surrogate pair) is never split. Returns the truncated `body`
/// (without prefix/suffix).
///
/// Extracted from `handle_auth_command` so the boundary arithmetic — which is
/// easy to get wrong by conflating Unicode scalar count with UTF-16 code units —
/// can be unit-tested in isolation.
fn truncate_to_utf16_budget(body: &str, prefix: &str, suffix: &str, limit: usize) -> String {
    let budget = limit
        .saturating_sub(prefix.encode_utf16().count())
        .saturating_sub(suffix.encode_utf16().count());
    let mut truncated = String::new();
    let mut used = 0usize;
    for ch in body.chars() {
        let w = ch.len_utf16();
        if used + w > budget {
            break;
        }
        used += w;
        truncated.push(ch);
    }
    truncated
}

fn is_audiobook_activity_component(custom_id: &str) -> bool {
    custom_id.starts_with("oab_audiobook_activity:")
        || custom_id == "oab_audiobook_activity_select"
        || custom_id.starts_with("oab_audiobook_activity_select:")
}

fn extract_audiobook_activity_token<'a>(
    custom_id: &'a str,
    kind: &'a ComponentInteractionDataKind,
) -> &'a str {
    custom_id
        .strip_prefix("oab_audiobook_activity:")
        .or_else(|| first_string_select(kind))
        .unwrap_or("")
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_point_command_survives_bulk_overwrite() {
        let existing: Vec<Command> = serde_json::from_value(serde_json::json!([
            {
                "id": "1", "application_id": "2", "version": "3", "type": 4,
                "name": "launch", "description": "", "default_member_permissions": null,
                "dm_permission": true, "nsfw": false, "integration_types": [0, 1],
                "contexts": [0, 1, 2], "handler": 2
            },
            {
                "id": "4", "application_id": "2", "version": "5", "type": 1,
                "name": "help", "description": "Help", "default_member_permissions": null,
                "dm_permission": true, "nsfw": false, "integration_types": [0]
            }
        ]))
        .unwrap();
        let kept = preserved_entry_point_commands(&existing);
        assert_eq!(kept.len(), 1);
        let json = serde_json::to_value(&kept[0]).unwrap();
        assert_eq!(json["type"], 4);
        assert_eq!(json["name"], "launch");
        assert_eq!(json["handler"], 2);
        assert_eq!(json["integration_types"], serde_json::json!([0, 1]));
        assert_eq!(json["contexts"], serde_json::json!([0, 1, 2]));
    }
    use crate::bot_turns::{TurnResult, BOT_TURN_LIMIT_WARNING_PREFIX, HARD_BOT_TURN_LIMIT};
    use crate::discord_admin::{AdminInventory, CleanupCandidates};
    use crate::discord_admin_ui::{
        admin_channel_category_card, admin_channel_modal, admin_cleanup_card,
        admin_navigation_buttons,
    };
    use crate::discord_queue_ui::{
        queue_clear_confirmation_card, queue_edit_modal, queue_item_allowed,
        queue_manage_all_allowed, queue_manager_card, queue_replace_modal,
    };
    use crate::discord_session_ui::{
        all_sessions_message, reconciled_handoff_task_state, session_manager_message,
        ManagedSessionEntry,
    };
    use crate::dispatch::{ActiveMessage, PendingMessage};

    // --- truncate_for_discord (select menu option 100-char cap) ---

    #[test]
    fn truncate_for_discord_short_string_unchanged() {
        assert_eq!(truncate_for_discord("auto", 100), "auto");
    }

    #[test]
    fn truncate_for_discord_exactly_at_limit_unchanged() {
        let s = "x".repeat(100);
        assert_eq!(truncate_for_discord(&s, 100), s);
    }

    #[test]
    fn truncate_for_discord_over_limit_truncated_with_ellipsis() {
        // Real-world case: the claude-fable-5 model description (~140 chars)
        // broke the /models slash command with Invalid Form Body.
        let desc = "[Internal] DEVELOPMENT USE CASES ONLY, NOT FOR CUSTOMER DATA, ITAR OR PII. \
                    Experimental preview of Claude Fable 5 model with 1M context window";
        let out = truncate_for_discord(desc, 100);
        assert_eq!(out.chars().count(), 100);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_for_discord_counts_chars_not_bytes() {
        // 120 CJK chars = 360 bytes; must not panic on byte boundaries and
        // must come back at exactly 100 chars.
        let s = "測".repeat(120);
        let out = truncate_for_discord(&s, 100);
        assert_eq!(out.chars().count(), 100);
        assert!(out.ends_with('…'));
    }

    // --- Phase 2 workspace/session command formatting and scope ---

    #[test]
    fn session_commands_allow_configured_channel_or_thread_parent() {
        let allowed = HashSet::from([42]);
        assert!(session_command_channel_allowed(42, None, &allowed, false));
        assert!(session_command_channel_allowed(
            100,
            Some(42),
            &allowed,
            false
        ));
        assert!(!session_command_channel_allowed(
            100,
            Some(99),
            &allowed,
            false
        ));
        assert!(session_command_channel_allowed(100, None, &allowed, true));
    }

    #[test]
    fn project_channel_names_are_safe_and_bounded() {
        assert_eq!(sanitize_project_channel_name(" OpenAB API "), "openab-api");
        assert_eq!(sanitize_project_channel_name("///"), "project");
        assert_eq!(sanitize_project_channel_name("x"), "x-project");
        assert!(
            sanitize_project_channel_name(&"a".repeat(150))
                .chars()
                .count()
                <= 100
        );
    }

    #[test]
    fn project_channel_access_supports_thread_workflow() {
        let permissions = project_channel_access_permissions();
        assert!(permissions.contains(Permissions::VIEW_CHANNEL));
        assert!(permissions.contains(Permissions::CREATE_PUBLIC_THREADS));
        assert!(permissions.contains(Permissions::SEND_MESSAGES_IN_THREADS));
    }

    #[test]
    fn project_workspace_autocomplete_filters_used_aliases_and_query() {
        let aliases = HashMap::from([
            ("api".to_string(), "/work/api".to_string()),
            ("frontend".to_string(), "/work/frontend".to_string()),
            (
                "example-library".to_string(),
                "/work/example-library".to_string(),
            ),
        ]);
        let used = HashSet::from(["api".to_string()]);

        assert_eq!(
            project_workspace_choices(&aliases, &used, "library"),
            vec![(
                "@example-library".to_string(),
                "example-library".to_string()
            )]
        );
        assert_eq!(
            project_workspace_choices(&aliases, &used, ""),
            vec![
                (
                    "@example-library".to_string(),
                    "example-library".to_string()
                ),
                ("@frontend".to_string(), "frontend".to_string()),
            ]
        );
    }

    #[test]
    fn workspace_status_shows_session_channel_default_and_aliases() {
        let aliases = HashMap::from([
            ("web".to_string(), "/projects/web".to_string()),
            ("api".to_string(), "/projects/api".to_string()),
        ]);
        let snapshot = SessionSnapshot {
            state: SessionState::Active,
            working_dir: Some("/projects/api".to_string()),
            externally_detached: false,
        };

        let output = format_workspace_status(&snapshot, Some("@web"), &aliases);
        assert!(output.contains("`@api` (`/projects/api`)"));
        assert!(output.contains("`@web` (`/projects/web`)"));
        assert!(output.contains("`@api`, `@web`"));
    }

    #[test]
    fn workspace_list_is_sorted_and_marks_channel_default() {
        let aliases = HashMap::from([
            ("web".to_string(), "/projects/web".to_string()),
            ("api".to_string(), "/projects/api".to_string()),
        ]);

        let output = format_workspace_list(&aliases, Some("@web"));
        assert!(output.find("`@api`").unwrap() < output.find("`@web`").unwrap());
        assert!(output.contains("Channel default: `@web` (`/projects/web`)"));
    }

    #[test]
    fn session_states_have_expected_control_panel_copy() {
        assert_eq!(
            session_state_presentation(SessionState::Active, false).0,
            "執行中"
        );
        assert_eq!(
            session_state_presentation(SessionState::Suspended, false).0,
            "可在 Discord 接續"
        );
        assert_eq!(
            session_state_presentation(SessionState::Persisted, false).0,
            "可在 Discord 接續"
        );
        assert_eq!(
            session_state_presentation(SessionState::None, false).0,
            "尚未開始"
        );
        assert_eq!(
            session_state_presentation(SessionState::Persisted, true).0,
            "Cursor 接手中"
        );
    }

    #[test]
    fn cursor_handoff_state_reconciles_after_terminal_exit() {
        let resumable = SessionSnapshot {
            state: SessionState::Persisted,
            working_dir: Some("/work/api".into()),
            externally_detached: false,
        };
        assert_eq!(
            reconciled_handoff_task_state(TaskState::Cursor, &resumable),
            Some(TaskState::Ready)
        );

        let missing = SessionSnapshot {
            state: SessionState::None,
            working_dir: None,
            externally_detached: false,
        };
        assert_eq!(
            reconciled_handoff_task_state(TaskState::Cursor, &missing),
            Some(TaskState::Closed)
        );

        let detached = SessionSnapshot {
            externally_detached: true,
            ..resumable
        };
        assert_eq!(
            reconciled_handoff_task_state(TaskState::Cursor, &detached),
            None
        );
        assert_eq!(
            reconciled_handoff_task_state(TaskState::Ready, &detached),
            None
        );
    }

    #[test]
    fn close_copy_states_what_is_removed_and_retained() {
        let confirmation = session_close_confirmation();
        assert!(confirmation.contains("OpenAB session mapping"));
        assert!(confirmation.contains("Cursor checkpoint are always kept"));
        assert!(session_closed_note(0).contains("Cursor checkpoint was kept"));
        assert!(session_closed_note(2).contains("2 buffered message(s) dropped"));
    }

    fn ui_task(state: TaskState, last_prompt: Option<&str>) -> TaskRecord {
        let now = chrono::Utc::now();
        TaskRecord {
            guild_id: 1,
            project_channel_id: 2,
            workspace_alias: "api".into(),
            thread_id: 3,
            title: "Fix API".into(),
            created_by: 4,
            status_message_id: Some(5),
            state,
            queued_messages: 0,
            last_error: (state == TaskState::Failed).then(|| "agent exited".into()),
            last_prompt: last_prompt.map(str::to_string),
            model: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn ui_binding() -> ProjectBinding {
        ProjectBinding {
            guild_id: 1,
            channel_id: 2,
            workspace_alias: "api".into(),
            created_by: 4,
            access_role_id: None,
            access_user_ids: Vec::new(),
            access_role_ids: Vec::new(),
            home_message_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn ui_project_action(id: &str) -> DiscordProjectActionConfig {
        DiscordProjectActionConfig {
            workspace_alias: "api".into(),
            id: id.into(),
            label: format!("Action {id}"),
            description: format!("Run {id}"),
            title: format!("Task {id}"),
            button: false,
            prompt: format!("Run the {id} workflow without changing files."),
        }
    }

    fn ui_project_command(id: &str) -> DiscordProjectCommandConfig {
        DiscordProjectCommandConfig {
            workspace_alias: "api".into(),
            id: id.into(),
            label: format!("Command {id}"),
            description: format!("Run {id}"),
            runner: DiscordProjectCommandRunner::Local,
            program: "git".into(),
            args: vec!["status".into(), "--short".into()],
            timeout_seconds: 30,
            requires_confirmation: true,
            env_passthrough: Vec::new(),
            book_select: false,
            inputs: Vec::new(),
        }
    }

    #[test]
    fn knowledge_home_exposes_only_safe_prompt_launchers() {
        let value = serde_json::to_value(knowledge_home_message()).unwrap();
        let rendered = value.to_string();
        assert!(rendered.contains("oab_knowledge:capture"));
        assert!(rendered.contains("oab_knowledge:capture_inbox"));
        assert!(rendered.contains("oab_knowledge:capture_inbox_resume"));
        assert!(rendered.contains("oab_knowledge:search"));
        assert!(rendered.contains("oab_knowledge:project"));
        assert!(rendered.contains("oab_knowledge:reading_list"));
        assert!(rendered.contains("oab_knowledge:recent"));
        assert!(rendered.contains("oab_knowledge:help"));
        assert!(rendered.contains("開啟 Knowledge Hub"));
        assert!(rendered.contains("https://app.notion.com/p/example-knowledge-hub"));
        assert!(rendered.contains("oab_knowledge:scheduled_source"));
        assert!(rendered.contains("github_ai_data_weekly"));
        assert!(rendered.contains("world_stories"));
        assert!(rendered.contains("weekly_reading_digest"));
        assert!(rendered.contains("取得確認後才寫入 Notion"));
        assert!(!rendered.contains("confirm"));
        // Ephemeral (flags = 64), like every drill-down view, so repeated
        // `/knowledge` calls do not pile up public cards with live buttons.
        assert_eq!(
            value.get("flags").and_then(serde_json::Value::as_u64),
            Some(64)
        );
    }

    #[test]
    fn knowledge_profile_keeps_only_knowledge_and_session_management() {
        let defaults = vec![
            CreateCommand::new("help").description("Help"),
            CreateCommand::new("session").description("Session"),
        ];
        let commands = apply_knowledge_command_profile(defaults, true);
        let names = commands
            .iter()
            .map(|command| {
                serde_json::to_value(command)
                    .unwrap()
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["knowledge", "session"]);
        let rendered = serde_json::to_value(commands).unwrap().to_string();
        for available in ["manage", "status", "stop", "close"] {
            assert!(rendered.contains(&format!(r#""name":"{available}""#)));
        }
        for development_only in [
            "model",
            "model-default",
            "agent",
            "reset",
            "attach",
            "detach",
        ] {
            assert!(!rendered.contains(&format!(r#""name":"{development_only}""#)));
        }

        let defaults = vec![CreateCommand::new("help").description("Help")];
        let commands = apply_knowledge_command_profile(defaults, false);
        let rendered = serde_json::to_value(commands).unwrap().to_string();
        assert!(rendered.contains("help"));
        assert!(!rendered.contains("knowledge"));
    }

    #[test]
    fn knowledge_session_manager_lists_and_controls_opencode_sessions() {
        let entries = vec![
            SessionPoolEntry {
                key: "discord:111".into(),
                snapshot: SessionSnapshot {
                    state: SessionState::Active,
                    working_dir: Some("/work/example-project".into()),
                    externally_detached: false,
                },
                prompt_in_flight: true,
            },
            SessionPoolEntry {
                key: "discord:222".into(),
                snapshot: SessionSnapshot {
                    state: SessionState::Persisted,
                    working_dir: None,
                    externally_detached: false,
                },
                prompt_in_flight: false,
            },
        ];
        let overview =
            serde_json::to_value(knowledge_sessions_message(&entries, Some(9), None, None))
                .unwrap()
                .to_string();
        assert!(overview.contains("OpenCode Sessions"));
        assert!(overview.contains("<#111>"));
        assert!(overview.contains("<#222>"));
        assert!(overview.contains("oab_knowledge_sessions:select"));
        assert!(overview.contains("不使用 Cursor checkpoint"));

        let selected = serde_json::to_value(knowledge_sessions_message(
            &entries,
            Some(9),
            Some(111),
            None,
        ))
        .unwrap()
        .to_string();
        assert!(selected.contains("https://discord.com/channels/9/111"));
        assert!(selected.contains("oab_knowledge_sessions:stop:111"));
        assert!(selected.contains("oab_knowledge_sessions:close:111"));
        assert!(selected.contains("執行中"));
        assert_eq!(discord_thread_id_from_session_key("discord:111"), Some(111));
        assert_eq!(discord_thread_id_from_session_key("slack:111"), None);
    }

    #[test]
    fn development_commands_use_grouped_slash_surface() {
        let commands = development_slash_commands();
        let value = serde_json::to_value(commands).unwrap();
        let names = value
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|command| command.get("name").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "help",
                "session",
                "workspace",
                "project",
                "account",
                "thread"
            ]
        );

        let rendered = value.to_string();
        for grouped in [
            "model",
            "model-default",
            "agent",
            "stop",
            "stop-all",
            "reset",
            "usage",
            "auth",
            "export",
            "remind",
        ] {
            assert!(
                rendered.contains(&format!(r#""name":"{grouped}""#)),
                "missing grouped command {grouped}"
            );
        }
        for removed in [
            r#""name":"models""#,
            r#""name":"agents""#,
            r#""name":"cancel""#,
            r#""name":"cancel-all""#,
            r#""name":"export-thread""#,
        ] {
            assert!(
                !rendered.contains(removed),
                "legacy top-level command leaked"
            );
        }
    }

    #[test]
    fn scheduled_source_actions_expose_native_search_and_retention() {
        let source = knowledge_scheduled_source("github_ai_data_weekly").unwrap();
        let rendered = serde_json::to_value(knowledge_scheduled_source_message(source))
            .unwrap()
            .to_string();
        assert!(rendered.contains("oab_knowledge:source_latest:github_ai_data_weekly"));
        assert!(rendered.contains("oab_knowledge:source_search:github_ai_data_weekly"));
        assert!(rendered.contains("oab_knowledge:source_synthesis:github_ai_data_weekly"));
        assert!(rendered.contains("oab_knowledge:source_retention:github_ai_data_weekly"));
        assert!(rendered.contains("oab_knowledge:home"));
        assert!(rendered.contains("永久保留"));

        let (_, retention) = knowledge_scheduled_source_prompt(source, "retention").unwrap();
        assert!(retention.contains("Knowledge Retention Queue"));
        assert!(retention.contains("不要新增 Queue 項目"));
        assert!(retention.contains(&source.title));
        assert!(knowledge_scheduled_source_prompt(source, "delete").is_none());
        assert!(knowledge_scheduled_source("unknown").is_none());
    }

    #[test]
    fn reading_list_actions_use_the_native_schema_adapter() {
        let rendered = serde_json::to_value(knowledge_reading_list_message())
            .unwrap()
            .to_string();
        assert!(rendered.contains("oab_knowledge:reading_list_recommend"));
        assert!(!rendered.contains("oab_knowledge:reading_list_intake"));
        assert!(rendered.contains("oab_knowledge:reading_list_recent_finance"));
        assert!(rendered.contains("oab_knowledge:reading_list_current"));
        assert!(rendered.contains("oab_knowledge:reading_list_search"));
        assert!(rendered.contains("oab_knowledge:reading_list_overview"));
        assert!(rendered.contains("oab_knowledge:reading_list_audit"));
        assert!(rendered.contains("oab_knowledge:reading_list_operations"));
        assert!(rendered.contains("oab_knowledge:home"));
        assert!(rendered.contains("待讀推薦是主要入口"));

        let components = serde_json::to_value(knowledge_reading_list_message()).unwrap();
        assert_eq!(components["components"].as_array().unwrap().len(), 3);

        let operations = serde_json::to_value(knowledge_reading_list_operations_message())
            .unwrap()
            .to_string();
        assert!(operations.contains("oab_knowledge:reading_list_expect_review"));
        assert!(operations.contains("oab_knowledge:reading_list_taxonomy"));
        assert!(operations.contains("oab_knowledge:reading_list_epub_match"));
        assert!(operations.contains("oab_knowledge:reading_list_ops_status"));
        assert!(operations.contains("oab_knowledge:reading_list_intake"));
        assert!(operations.contains("oab_knowledge:reading_list_home"));

        let modal = serde_json::to_value(knowledge_reading_list_search_modal())
            .unwrap()
            .to_string();
        assert!(modal.contains("oab_knowledge_modal:reading_list_search"));
        assert!(modal.contains("author_origin"));
        assert!(modal.contains("rating"));

        let (_, recommend) = knowledge_reading_list_prompt("recommend").unwrap();
        assert!(recommend.contains("Status = To Read"));
        assert!(recommend.contains("Expect"));
        assert!(recommend.contains(&knowledge_reading_list().unwrap().notion_url));
        assert!(recommend.contains("Structured Knowledge Adapter"));
        let (_, finance) = knowledge_reading_list_prompt("recent_finance").unwrap();
        assert!(finance.contains("Tags 包含 Finance"));
        assert!(finance.contains("Recommended At DESC"));
        assert!(finance.contains("EPUB Link"));
        let (_, intake) = knowledge_reading_list_prompt("intake").unwrap();
        assert!(intake.contains("恰好一個 .epub"));
        assert!(intake.contains("reading_list_epub_preview"));
        let (_, audit) = knowledge_reading_list_prompt("audit").unwrap();
        assert!(audit.contains("完整 pagination"));
        assert!(audit.contains("reading_list_epub_audit"));
        assert!(knowledge_reading_list_prompt("delete").is_none());
    }

    #[test]
    fn only_genuinely_idle_and_genuinely_quiet_sessions_are_closable() {
        fn session() -> SessionInventoryItem {
            SessionInventoryItem {
                thread_id: 1,
                state: "suspended".into(),
                last_activity_at: "2026-08-20T00:00:00Z".into(),
                queued_messages: 0,
                prompt_in_flight: false,
                externally_detached: false,
                title: "idle thread".into(),
                workspace_alias: String::new(),
            }
        }
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-22T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        // 33 days idle and quiet.
        assert!(idle_session_is_closable(&session(), now, 20));
        // Same session, threshold not yet reached.
        assert!(!idle_session_is_closable(&session(), now, 40));

        // Every exclusion the weekly report applies has to hold here too —
        // these are sessions that look old but are not actually finished.
        for mutate in [
            (|s: &mut SessionInventoryItem| s.state = "running".into())
                as fn(&mut SessionInventoryItem),
            |s: &mut SessionInventoryItem| s.state = "queued".into(),
            |s: &mut SessionInventoryItem| s.state = "cursor".into(),
            |s: &mut SessionInventoryItem| s.queued_messages = 1,
            |s: &mut SessionInventoryItem| s.prompt_in_flight = true,
            |s: &mut SessionInventoryItem| s.externally_detached = true,
        ] {
            let mut busy = session();
            mutate(&mut busy);
            assert!(
                !idle_session_is_closable(&busy, now, 20),
                "a session with outstanding work must never be closed automatically"
            );
        }

        // An unreadable timestamp is not evidence of being idle.
        let mut undated = session();
        undated.last_activity_at = "whenever".into();
        assert!(!idle_session_is_closable(&undated, now, 20));
    }

    #[test]
    fn a_card_payload_is_still_read_when_the_model_omits_the_marker() {
        // 2026-09-21: the scheduled retention run produced a correct payload but
        // no OPENAB_KNOWLEDGE_CARDS_V1 line, so it was never recognised, never
        // reported, and landed in Discord as raw JSON with nothing logged. The
        // marker stays the contract; this only stops one missing line from
        // discarding an entire run.
        let bare = concat!(
            r#"{"kind":"retention","heading":"Knowledge Retention｜排程掃描","items":[],"#,
            r#""job_run":{"job_id":"opencode-scheduled-source-retention","#,
            r#""run_id":"retention-20260921-051338-7c41f2e9","#,
            r#""started_at":"2026-09-21T05:13:38Z","finished_at":"2026-09-21T05:14:59Z","#,
            r#""status":"success","note":"three sources scanned","#,
            r#""metrics":{"sources_scanned":3,"items_scanned":54,"protected_items":35,"#,
            r#""enqueued_items":0,"pending_items":0,"trash_due_items":0,"#,
            r#""trashed_items":0,"failed_items":0}}}"#,
        );
        let envelope = parse_knowledge_card_envelope(bare).expect("bare envelope is accepted");
        assert_eq!(envelope.kind, "retention");
        assert_eq!(
            envelope.job_run.expect("job_run survives").run_id,
            "retention-20260921-051338-7c41f2e9"
        );

        // With the marker present it must keep taking the marker's payload, so
        // a quoted example earlier in the message cannot win.
        let with_marker = format!("here is an example\n{KNOWLEDGE_CARDS_PREFIX}\n{bare}");
        assert_eq!(
            parse_knowledge_card_envelope(&with_marker)
                .expect("marker payload")
                .kind,
            "retention"
        );

        // Prose that merely mentions a card must still be ignored.
        assert!(parse_knowledge_card_envelope("I will emit a retention card shortly.").is_none());
    }

    #[test]
    fn reading_list_source_actions_are_fully_covered_by_the_two_cards() {
        // The main Reading List card and its Operations sub-card are two
        // hardcoded allowlists over one catalog source, so a migration that
        // enables a new personal_reading_list action without adding it to
        // either list would otherwise render nowhere with nothing to notice.
        let source = knowledge_reading_list().expect("seeded Reading List source");
        let covered: std::collections::HashSet<&str> = READING_LIST_CARD_ACTIONS
            .iter()
            .chain(READING_LIST_OPERATIONS_ACTIONS)
            .copied()
            .collect();
        let missing: Vec<&str> = source
            .actions
            .iter()
            .map(|action| action.action_id.as_str())
            .filter(|action_id| !covered.contains(action_id))
            .collect();
        assert!(
            missing.is_empty(),
            "personal_reading_list actions enabled in the catalog but shown on \
             neither the Reading List card nor its Operations card: {missing:?}"
        );
    }

    #[test]
    fn reading_expect_review_card_binds_score_and_skip_to_one_item() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"reading_expect_review","heading":"Reading List｜Expect 1 / 12","batch_id":"11111111-2222-4333-8444-555555555555","item_index":1,"items":[{"title":"Example Book","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"History · Knowledge","summary":"A compact description.","next_step":"選擇 Expect。"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered = serde_json::to_value(
            knowledge_cards_message_for(payload, Some(42)).expect("Expect review card"),
        )
        .unwrap()
        .to_string();
        assert!(rendered
            .contains("oab_knowledge:rl_expect_score:42:11111111-2222-4333-8444-555555555555:1"));
        assert!(rendered
            .contains("oab_knowledge:rl_expect_skip:42:11111111-2222-4333-8444-555555555555:1"));
        assert!(rendered.contains("4.5 分"));
        assert!(rendered.contains("10 分"));
        assert!(
            parse_reading_expect_binding("42:11111111-2222-4333-8444-555555555555:1").is_some()
        );
        assert_eq!(valid_expect_score("4.5"), Some("4.5".to_string()));
        assert_eq!(valid_expect_score("0"), Some("0".to_string()));
        assert_eq!(valid_expect_score("10"), Some("10".to_string()));
        assert_eq!(valid_expect_score("10.5"), None, "above the 0..=10 range");
        assert_eq!(valid_expect_score("-0.5"), None, "below the 0..=10 range");
        assert_eq!(valid_expect_score("4.25"), None, "not a 0.5 step");
        assert_eq!(valid_expect_score("not-a-number"), None);

        let missing_binding = payload.replace(
            r#","batch_id":"11111111-2222-4333-8444-555555555555","item_index":1"#,
            "",
        );
        assert!(!knowledge_cards_payload_is_valid(&missing_binding));
    }

    #[test]
    fn reading_epub_match_review_only_enables_confirmable_matches() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"reading_epub_match_review","heading":"EPUB 配對｜1 / 20","plan_id":"11111111-2222-4333-8444-555555555555","item_index":1,"items":[{"title":"自由的窄廊.epub → 自由的窄廊","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"high · 100%","summary":"精確相符。","match_state":"high"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered = serde_json::to_value(
            knowledge_cards_message_for(payload, Some(42)).expect("EPUB match card"),
        )
        .unwrap();
        let text = rendered.to_string();
        assert!(
            text.contains("oab_knowledge:rl_match_apply:42:11111111-2222-4333-8444-555555555555:1")
        );
        assert!(
            text.contains("oab_knowledge:rl_match_skip:42:11111111-2222-4333-8444-555555555555:1")
        );
        assert!(text.contains("套用這筆配對"));

        let low = payload.replace(r#""match_state":"high""#, r#""match_state":"low""#);
        let low = serde_json::to_value(knowledge_cards_message_for(&low, Some(42)).unwrap())
            .unwrap()
            .to_string();
        assert!(low.contains("需人工確認"));
        assert!(low.contains(r#""disabled":true"#));
    }

    #[test]
    fn knowledge_request_preview_hides_adapter_and_keeps_user_fields() {
        let source = knowledge_scheduled_source("github_ai_data_weekly").unwrap();
        let (title, prompt) = knowledge_scheduled_source_prompt(source, "synthesis").unwrap();
        assert!(title.contains("跨期整理"));
        assert!(prompt.contains("Structured Knowledge Adapter"));
        assert!(prompt.contains("operation_id: synthesis"));

        let preview = knowledge_request_preview(&title, &[]);
        assert_eq!(preview, title);
        assert!(!preview.contains("Structured Knowledge Adapter"));
        assert!(!preview.contains("operation_id"));
        assert!(!preview.contains("data_source_id"));

        let with_fields = knowledge_request_preview(
            &title,
            &[
                ("標題包含", "Context Database"),
                ("週次或時間範圍", "最近 4 期"),
            ],
        );
        assert!(with_fields.starts_with(&title));
        assert!(with_fields.contains("- 標題包含: Context Database"));
        assert!(with_fields.contains("- 週次或時間範圍: 最近 4 期"));
        assert!(!with_fields.contains("Structured Knowledge Adapter"));

        // Modal call sites omit empty optional fields ("未提供") from Discord preview.
        let filtered: Vec<(&str, &str)> = [("問題", "什麼是 Agent"), ("範圍", "未提供")]
            .into_iter()
            .filter(|(_, value)| *value != "未提供")
            .collect();
        let skips_empty = knowledge_request_preview("查詢知識", &filtered);
        assert_eq!(skips_empty, "查詢知識\n- 問題: 什麼是 Agent");
        assert!(!skips_empty.contains("未提供"));
    }

    #[test]
    fn capture_inbox_preview_without_its_binding_is_named_in_the_rejection() {
        // The shape a model produces when it reuses the single-capture card:
        // right kind, no inbox_id or item_index.
        let unbound = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"capture_inbox_preview","heading":"收錄文章預覽（1/3）","items":[{"title":"Loop Engineering","url":"https://github.com/cobusgreyling/loop-engineering","meta":"Article · Current · create","summary":"pattern library"}]}"#
        );
        assert_eq!(
            parse_and_validate_knowledge_cards(unbound).unwrap_err(),
            "capture_inbox_preview is missing a valid inbox_id"
        );

        let no_index = unbound.replace(
            r#""heading""#,
            r#""inbox_id":"11111111-2222-4333-8444-555555555555","heading""#,
        );
        assert_eq!(
            parse_and_validate_knowledge_cards(&no_index).unwrap_err(),
            "capture_inbox_preview is missing a valid item_index"
        );

        let bound = no_index.replace(
            r#""heading""#,
            r#""item_index":1,"total":2,"queued":1,"ready":1,"accepted":0,"skipped":0,"failed":0,"heading""#,
        );
        assert!(parse_and_validate_knowledge_cards(&bound).is_ok());
    }

    #[test]
    fn every_modal_home_action_opens_a_modal() {
        let catalog = knowledge_catalog();
        let modal_actions: Vec<&str> = catalog
            .global_actions_for("home")
            .iter()
            .filter(|action| action.behavior == "modal")
            .map(|action| action.action_id.as_str())
            .collect();
        assert!(modal_actions.contains(&"capture_inbox"));
        assert!(modal_actions.contains(&"capture_inbox_resume"));
        for action_id in modal_actions {
            assert!(
                knowledge_home_modal(action_id).is_some(),
                "Knowledge Home action {action_id} has no modal; its button would report the operation as expired"
            );
        }
    }

    #[test]
    fn knowledge_modals_collect_the_expected_fields() {
        let capture = serde_json::to_value(knowledge_capture_modal())
            .unwrap()
            .to_string();
        assert!(capture.contains("oab_knowledge_modal:capture"));
        assert!(capture.contains("source"));
        assert!(capture.contains("classification"));
        let inbox = serde_json::to_value(
            knowledge_global_modal("capture_inbox").expect("capture inbox modal"),
        )
        .unwrap()
        .to_string();
        assert!(inbox.contains("oab_knowledge_modal:capture_inbox"));
        assert!(inbox.contains("urls"));
        let resume = serde_json::to_value(knowledge_capture_inbox_resume_modal())
            .unwrap()
            .to_string();
        assert!(resume.contains("oab_knowledge_modal:capture_inbox_resume"));
        assert!(resume.contains("inbox_id"));

        let search = serde_json::to_value(knowledge_search_modal())
            .unwrap()
            .to_string();
        assert!(search.contains("oab_knowledge_modal:search"));
        assert!(search.contains("question"));
        assert!(search.contains("scope"));

        let project = knowledge_side_project("project_notes_alpha").unwrap();
        let project_note = serde_json::to_value(knowledge_project_note_new_modal(project))
            .unwrap()
            .to_string();
        assert!(project_note.contains("oab_knowledge_modal:project_note_new:project_notes_alpha"));
        assert!(project_note.contains("next_step"));
        assert!(project_note.contains("source_url"));

        let project_search = serde_json::to_value(knowledge_project_note_search_modal(project))
            .unwrap()
            .to_string();
        assert!(
            project_search.contains("oab_knowledge_modal:project_note_search:project_notes_alpha")
        );
        assert!(project_search.contains("query"));
        assert!(project_search.contains("state"));

        let source = knowledge_scheduled_source("world_stories").unwrap();
        let source_search = serde_json::to_value(knowledge_scheduled_source_search_modal(source))
            .unwrap()
            .to_string();
        assert!(source_search.contains("oab_knowledge_modal:source_search:world_stories"));
        assert!(source_search.contains("native_filter"));
        assert!(source_search.contains("secondary_filter"));
        assert!(source_search.contains("state"));
        assert!(source_search.contains("range"));
    }

    #[test]
    fn side_project_home_exposes_note_workflows() {
        let picker = serde_json::to_value(knowledge_side_projects_message())
            .unwrap()
            .to_string();
        assert!(picker.contains("oab_knowledge:side_project"));
        assert!(picker.contains("project_notes_alpha"));
        assert!(picker.contains("project_notes_beta"));
        assert!(picker.contains("Example Project Beta"));
        assert!(picker.contains("oab_knowledge:home"));

        let project = knowledge_side_project("project_notes_alpha").unwrap();
        let actions = serde_json::to_value(knowledge_side_project_message(project))
            .unwrap()
            .to_string();
        assert!(actions.contains("oab_knowledge:project_note_new:project_notes_alpha"));
        assert!(actions.contains("oab_knowledge:project_note_recent:project_notes_alpha"));
        assert!(actions.contains("oab_knowledge:project_note_search:project_notes_alpha"));
        assert!(actions.contains("oab_knowledge:project_note_synthesis:project_notes_alpha"));
        assert!(actions.contains("oab_knowledge:side_projects_home"));
        assert!(actions.contains("oab_knowledge:home"));
        assert!(actions.contains("不會自動當成正式規格或決策"));

        let (_, recent) = knowledge_side_project_prompt(project, "recent").unwrap();
        assert!(recent.contains("operation_id: recent"));
        assert!(recent.contains("Structured Knowledge Adapter"));
        assert!(recent.contains("Example Project Alpha"));

        let publishing = knowledge_side_project("project_notes_beta").unwrap();
        let (_, publishing_recent) = knowledge_side_project_prompt(publishing, "recent").unwrap();
        assert!(publishing_recent.contains("Example Project Beta"));
        assert!(publishing_recent.contains("Example Project Beta"));
        assert!(knowledge_side_project_prompt(project, "delete").is_none());
        assert!(knowledge_side_project("unknown").is_none());
    }

    #[test]
    fn knowledge_search_card_contract_renders_notion_embeds() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"找到 1 篇","items":[{"title":"Agent reliability","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"★★★★★ · AI Agent","summary":"Production reliability notes"}]}"#,
        );
        let rendered = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered.contains("找到 1 篇"));
        assert!(rendered.contains(
            "[Agent reliability](https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"
        ));
        assert!(rendered.contains("Production reliability notes"));
        assert!(rendered.contains("Knowledge · 1 筆"));
        assert!(!rendered.contains("retention_keep"));
        assert!(knowledge_cards_payload_is_valid(payload));
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
        assert_eq!(truncate_chars("abc", 4), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn knowledge_search_contract_renders_components_v2_flex_card() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"📕 商業類待讀推薦","items":[{"title":"範例商業書 A","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Example Author｜Business｜Expect 6.5","summary":"用於驗證卡片排版的範例摘要。","next_step":"先讀第一章"}]}"#,
        );
        let rendered =
            serde_json::to_value(knowledge_components_v2_message(payload, 99, Some(42)).unwrap())
                .unwrap();

        assert_eq!(rendered["flags"], DISCORD_COMPONENTS_V2_FLAG);
        assert!(rendered.get("content").is_none());
        assert!(rendered.get("embeds").is_none());
        assert_eq!(rendered["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(rendered["message_reference"]["message_id"], "42");
        assert_eq!(rendered["message_reference"]["channel_id"], "99");
        assert_eq!(rendered["components"][0]["type"], 17);
        assert_eq!(rendered["components"][0]["accent_color"], 0x2F80ED);

        let serialized = rendered.to_string();
        assert!(serialized.contains("商業類待讀推薦"));
        assert!(serialized.contains("01 · 範例商業書 A"));
        assert!(serialized.contains("Example Author · Business · Expect 6.5"));
        assert!(serialized.contains("用於驗證卡片排版的範例摘要"));
        assert!(serialized.contains("先讀第一章"));
        assert!(serialized.contains("開啟 Notion"));
        assert!(serialized.contains("https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(serialized.contains("Knowledge · 1 筆"));
        assert!(serialized.contains("\"style\":5"));
    }

    #[test]
    fn knowledge_result_cards_paginate_five_items_per_page() {
        let items = (1..=12)
            .map(|index| {
                serde_json::json!({
                    "title": format!("Book {index}"),
                    "url": format!("https://app.notion.com/p/{index:032x}"),
                    "meta": "Business｜To Read",
                    "summary": format!("Reason {index}")
                })
            })
            .collect::<Vec<_>>();
        let payload = format!(
            "{KNOWLEDGE_CARDS_PREFIX}\n{}",
            serde_json::json!({
                "kind": "search",
                "heading": "Reading List｜商業類推薦",
                "items": items
            })
        );
        assert!(knowledge_cards_payload_is_valid(&payload));
        let (envelope, _) = parse_and_validate_knowledge_cards(&payload).unwrap();

        let first = serde_json::to_value(
            knowledge_components_v2_page_message(&envelope, 99, None, 0).unwrap(),
        )
        .unwrap()
        .to_string();
        assert!(first.contains("01 · Book 1"));
        assert!(first.contains("05 · Book 5"));
        assert!(!first.contains("06 · Book 6"));
        assert!(first.contains("共 12 筆 · 第 1 / 3 頁"));
        assert!(first.contains("oab_knowledge_page:1"));
        assert!(first.contains("下一頁 ▶"));

        let second = serde_json::to_value(
            knowledge_components_v2_page_message(&envelope, 99, None, 1).unwrap(),
        )
        .unwrap()
        .to_string();
        assert!(second.contains("06 · Book 6"));
        assert!(second.contains("10 · Book 10"));
        assert!(!second.contains("11 · Book 11"));
        assert!(second.contains("共 12 筆 · 第 2 / 3 頁"));
        assert!(second.contains("oab_knowledge_page:0"));
        assert!(second.contains("oab_knowledge_page:2"));

        assert!(knowledge_components_v2_page_message(&envelope, 99, None, 3).is_none());

        let too_many = (1..=26)
            .map(|index| {
                serde_json::json!({
                    "title": format!("Book {index}"),
                    "url": format!("https://app.notion.com/p/{index:032x}")
                })
            })
            .collect::<Vec<_>>();
        let invalid = format!(
            "{KNOWLEDGE_CARDS_PREFIX}\n{}",
            serde_json::json!({"kind": "search", "heading": "Too many", "items": too_many})
        );
        assert!(!knowledge_cards_payload_is_valid(&invalid));
    }

    #[test]
    fn components_v2_is_limited_to_read_only_knowledge_results() {
        let synthesis = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"synthesis","heading":"近期整理","overview":"三篇文章聚焦可靠性。","items":[{"title":"Agent reliability","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","summary":"重試與觀測性。"}]}"#,
        );
        let synthesis =
            serde_json::to_value(knowledge_components_v2_message(synthesis, 7, None).unwrap())
                .unwrap();
        assert_eq!(synthesis["components"][0]["accent_color"], 0xF2C94C);
        assert!(synthesis.to_string().contains("三篇文章聚焦可靠性"));
        assert!(synthesis.get("message_reference").is_none());

        let retention = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"retention","heading":"待確認","items":[{"title":"Old article","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","source_id":"weekly_reading_digest","target_page_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","queue_page_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","delete_after":"2026-09-02"}]}"#,
        );
        assert!(knowledge_components_v2_message(retention, 7, None).is_none());
    }

    #[test]
    fn epub_audit_cards_accept_drive_links_without_repair_controls() {
        let audit = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"epub_audit","heading":"Reading List｜EPUB 健檢","overview":"Partial · Notion 10 · Drive 8 · Errors 1 · Warnings 1","items":[{"title":"Unmapped.epub","url":"https://drive.google.com/file/d/abcdefghijk/view","meta":"⚠️ warning · drive_file_unmapped","summary":"Drive 有 EPUB，但 Notion 未配對。","next_step":"確認書目後再處理。"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(audit));
        let rendered =
            serde_json::to_value(knowledge_components_v2_message(audit, 7, None).unwrap())
                .unwrap()
                .to_string();
        assert!(rendered.contains("開啟 Drive"));
        assert!(rendered.contains("Partial · Notion 10"));
        assert!(!rendered.contains("確認收錄"));
        assert!(!rendered.contains("確認上傳"));
    }

    #[test]
    fn knowledge_search_cards_accept_tool_summary_and_markdown_fence() {
        let payload = concat!(
            "✅ `Loaded skill: notion-knowledge`\n",
            "✅ `notion_notion-fetch`\n\n",
            "Schema 驗證通過，無漂移。\n",
            "```\n",
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"📕 待讀推薦 Top 5","items":[{"title":"範例商業書 A","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Example Author｜Business｜Management｜Expect 7","summary":"用於驗證卡片排版的範例摘要。"}]}"#,
            "\n```",
        );
        let rendered = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered.contains("待讀推薦 Top 5"));
        assert!(rendered.contains("範例商業書 A"));
        assert!(rendered.contains("Example Author · Business · Management · Expect 7"));
        assert!(!rendered.contains("Loaded skill"));
        assert!(!rendered.contains("OPENAB_KNOWLEDGE_CARDS_V1"));
        assert!(knowledge_cards_payload_is_valid(payload));

        assert!(knowledge_cards_message(&format!("{payload}\n多餘未驗證內容")).is_none());
        assert!(!knowledge_cards_payload_is_valid(&format!(
            "{payload}\n多餘未驗證內容"
        )));
    }

    #[test]
    fn knowledge_search_top5_renders_single_ranked_embed() {
        let payload = concat!(
            "✅ `notion_notion-query-data-sources`\n\n",
            "```\n",
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"📕 待讀推薦 Top 5（Expect 7，共 12 本待讀）","items":[{"title":"範例商業書 A","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Example Author A｜Business｜Management｜Global｜Expect 7","summary":"用於驗證第一張推薦卡片的範例摘要。"},{"title":"範例商業書 B","url":"https://app.notion.com/p/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","meta":"Example Author B｜Business｜Finance｜Global｜Expect 7","summary":"用於驗證第二張推薦卡片的範例摘要。"},{"title":"範例商業書 C","url":"https://app.notion.com/p/cccccccccccccccccccccccccccccccc","meta":"Example Author C｜Business｜Strategy｜Global｜Expect 7","summary":"用於驗證第三張推薦卡片的範例摘要。"},{"title":"範例商業書 D","url":"https://app.notion.com/p/dddddddddddddddddddddddddddddddd","meta":"Example Author D｜Business｜Marketing｜Global｜Expect 7","summary":"用於驗證第四張推薦卡片的範例摘要。"},{"title":"範例商業書 E","url":"https://app.notion.com/p/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","meta":"Example Author E｜Business｜Leadership｜Global｜Expect 7","summary":"用於驗證第五張推薦卡片的範例摘要。"}]}"#,
            "\n```",
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let message = knowledge_cards_message(payload).unwrap();
        let rendered = serde_json::to_value(&message).unwrap().to_string();
        assert!(rendered.contains("待讀推薦 Top 5"));
        assert!(rendered.contains("**1.** ["));
        assert!(rendered.contains("**5.** ["));
        assert!(rendered.contains("Knowledge · 5 筆"));
        assert!(rendered.contains("Example Author A · Business · Management · Global · Expect 7"));
        assert!(!rendered.contains("OPENAB_KNOWLEDGE_CARDS_V1"));
        // One ranked embed, not one embed per item.
        let embeds = rendered.matches("\"description\"").count();
        assert_eq!(embeds, 1);
        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"search","heading":"bad","items":[{"title":"x","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)","meta":"","summary":""}]}"#
        )));
        // Unsplit delivery must keep the contract intact even past Discord's text limit.
        let padded = format!("{payload}\n{}", "x".repeat(2500));
        assert!(!knowledge_cards_payload_is_valid(&padded));
        let chunks = crate::format::split_message(payload, 200);
        assert!(chunks.len() > 1);
        assert!(chunks
            .iter()
            .all(|chunk| !knowledge_cards_payload_is_valid(chunk)));
        assert!(knowledge_cards_payload_is_valid(payload));
    }

    #[test]
    fn knowledge_synthesis_renders_overview_and_ranked_embed() {
        let payload = concat!(
            "✅ `notion_notion-fetch`\n\n",
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"synthesis","heading":"🌍 World Stories｜最近 3 期（W32–W34）","overview":"• 日本皇室文化贊助角色持續深化\n• 挪威王室健康與繼承值得追蹤","items":[{"title":"W34｜尤金妮公主女兒取名 Adelaide","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"獨有 · Anecdote｜🇬🇧","summary":"串起英國與葡萄牙王室史"},{"title":"W33｜荷蘭皇家馬車亮相馬術世錦賽","url":"https://app.notion.com/p/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","meta":"獨有 · Culture｜🇳🇱","summary":"1898 年馬車在現代賽事登場"},{"title":"W32｜盧森堡 Joyeux Entrée","url":"https://app.notion.com/p/cccccccccccccccccccccccccccccccc","meta":"獨有 · Tradition｜🇱🇺","summary":"中世紀入城儀式延續至今"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let message = knowledge_cards_message(payload).unwrap();
        let rendered = serde_json::to_value(&message).unwrap().to_string();
        assert!(rendered.contains("World Stories｜最近 3 期"));
        assert!(rendered.contains("日本皇室文化贊助"));
        assert!(rendered.contains("挪威王室健康"));
        assert!(rendered.contains("**1.** ["));
        assert!(rendered.contains("**3.** ["));
        assert!(rendered.contains("尤金妮公主"));
        assert!(rendered.contains("Knowledge · 3 筆"));
        // Amber colour for synthesis embeds (0xF2C94C = 15911244).
        assert!(rendered.contains("15911244"));
        assert!(!rendered.contains("OPENAB_KNOWLEDGE_CARDS_V1"));
        assert!(!rendered.contains("| 期別"));
        assert_eq!(rendered.matches("\"description\"").count(), 1);

        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"synthesis","heading":"bad","overview":"x","items":[{"title":"x","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)","meta":"","summary":""}]}"#
        )));
        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"synthesis","heading":"no overview","items":[{"title":"x","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"","summary":""}]}"#
        )));
    }

    #[test]
    fn knowledge_retention_cards_validate_ids_and_expose_keep_select() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"retention","heading":"待確認","items":[{"title":"Old article","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Example Weekly Reading Digest","summary":"45 days old","source_id":"weekly_reading_digest","target_page_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","queue_page_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","delete_after":"2026-09-02"}]}"#,
        );
        let rendered = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered.contains("oab_knowledge:retention_keep"));
        assert!(rendered.contains(
            "weekly_reading_digest|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        ));
        assert!(rendered.contains("2026-09-02"));

        assert!(knowledge_cards_message(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{\"kind\":\"retention\",\"heading\":\"bad\",\"items\":[{\"title\":\"x\",\"url\":\"https://evil.example/x\",\"source_id\":\"world_stories\",\"target_page_id\":\"bad\",\"queue_page_id\":\"bad\",\"delete_after\":\"2026-09-02\"}]}"
        )
        .is_none());
    }

    #[test]
    fn knowledge_retention_job_run_accepts_empty_items_and_rejects_false_success() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"retention","heading":"本週保留檢查完成","items":[],"job_run":{"job_id":"opencode-scheduled-source-retention","run_id":"retention-2026-08-30","started_at":"2026-08-30T03:00:00+08:00","finished_at":"2026-08-30T03:12:00+08:00","status":"success","metrics":{"sources_scanned":3,"items_scanned":120,"protected_items":4,"enqueued_items":5,"pending_items":8,"trash_due_items":2,"trashed_items":0,"failed_items":0},"note":"Trash API unavailable; due targets were left unchanged."}}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered.contains("本週保留檢查完成"));
        assert!(!rendered.contains("OPENAB_KNOWLEDGE_CARDS_V1"));

        let false_success = payload.replace(r#""failed_items":0"#, r#""failed_items":1"#);
        assert!(!knowledge_cards_payload_is_valid(&false_success));
    }

    #[test]
    fn knowledge_retention_articles_ride_along_without_rendering() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"retention","heading":"本週保留檢查完成","items":[],"job_run":{"job_id":"opencode-scheduled-source-retention","run_id":"retention-2026-08-30","started_at":"2026-08-30T03:00:00+08:00","finished_at":"2026-08-30T03:12:00+08:00","status":"success","metrics":{"sources_scanned":3,"items_scanned":120,"protected_items":4,"enqueued_items":5,"pending_items":8,"trash_due_items":2,"trashed_items":0,"failed_items":0},"note":""},"articles":[{"source_id":"world_stories","page_id":"aaaa-bbbb-cccc","title":"範例文章","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","published_at":"2026-08-20T10:00:00+08:00","summary":"範例摘要"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        // The mirror payload is telemetry, not card content.
        assert!(!rendered.contains("範例文章"));
        assert!(!rendered.contains("範例摘要"));
        assert!(rendered.contains("本週保留檢查完成"));
    }

    #[test]
    fn knowledge_articles_require_a_retention_job_run() {
        let orphan = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"找到 1 篇","items":[{"title":"x","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"","summary":""}],"articles":[{"source_id":"world_stories","page_id":"aaaa-bbbb-cccc","title":"範例文章","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
        );
        assert!(!knowledge_cards_payload_is_valid(orphan));
    }

    #[test]
    fn knowledge_articles_reject_unknown_sources_and_duplicates() {
        let base = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"retention","heading":"完成","items":[],"job_run":{"job_id":"opencode-scheduled-source-retention","run_id":"r-1","started_at":"2026-08-30T03:00:00+08:00","finished_at":"2026-08-30T03:12:00+08:00","status":"success","metrics":{"sources_scanned":3,"items_scanned":1,"protected_items":0,"enqueued_items":0,"pending_items":0,"trash_due_items":0,"trashed_items":0,"failed_items":0},"note":""},"articles":[ARTICLES]}"#,
        );
        let good = r#"{"source_id":"world_stories","page_id":"aaaa-bbbb-cccc","title":"t","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        assert!(knowledge_cards_payload_is_valid(
            &base.replace("ARTICLES", good)
        ));

        let unknown_source = good.replace("world_stories", "personal_reading_list");
        assert!(!knowledge_cards_payload_is_valid(
            &base.replace("ARTICLES", &unknown_source)
        ));

        let duplicated = format!("{good},{good}");
        assert!(!knowledge_cards_payload_is_valid(
            &base.replace("ARTICLES", &duplicated)
        ));

        let insecure = good.replace("https://", "http://");
        assert!(!knowledge_cards_payload_is_valid(
            &base.replace("ARTICLES", &insecure)
        ));
    }

    #[test]
    fn knowledge_project_note_cards_require_known_project_and_confirm_preview() {
        let preview = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"project_note_preview","heading":"備忘預覽","project_id":"project_notes_alpha","items":[{"title":"新的控制方式","url":"","meta":"Idea · Draft · Example Project Alpha","summary":"用手機傾斜角度控制方向","next_step":"測試 Web Bluetooth 延遲"}]}"#,
        );
        let rendered = serde_json::to_value(knowledge_cards_message(preview).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered.contains("oab_knowledge:project_note_save:project_notes_alpha"));
        assert!(rendered.contains("oab_knowledge:project_note_cancel:project_notes_alpha"));
        assert!(rendered.contains("測試 Web Bluetooth 延遲"));

        let notes = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"project_notes","heading":"最近備忘","project_id":"project_notes_alpha","items":[{"title":"新的控制方式","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Idea · Draft","summary":"控制方向"},{"title":"電池量測","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Todo · Draft","summary":"量測電壓"}]}"#,
        );
        let rendered = serde_json::to_value(knowledge_cards_message(notes).unwrap())
            .unwrap()
            .to_string();
        assert!(rendered
            .contains("[新的控制方式](https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"));
        assert!(rendered.contains("**1.** ["));
        assert!(rendered.contains("**2.** ["));
        assert!(rendered.contains("Knowledge · 2 筆"));
        assert_eq!(rendered.matches("\"description\"").count(), 1);
        assert!(!rendered.contains("project_note_save"));

        assert!(knowledge_cards_message(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{\"kind\":\"project_note_preview\",\"heading\":\"bad\",\"project_id\":\"unknown\",\"items\":[{\"title\":\"x\",\"url\":\"\"}]}"
        )
        .is_none());
    }

    #[test]
    fn knowledge_capture_preview_cards_accept_https_urls_and_confirm_buttons() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"capture_preview","heading":"收錄預覽（2 筆）","items":[{"title":"Agent reliability notes","url":"https://example.com/agent-reliability","meta":"Guide · Current · create","summary":"Production reliability patterns"},{"title":"既有 Notion 筆記","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Article · Current · update","summary":"更新摘要與 tags"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered =
            serde_json::to_value(knowledge_cards_message_for(payload, Some(42)).unwrap())
                .unwrap()
                .to_string();
        assert!(rendered.contains("收錄預覽"));
        assert!(rendered.contains("Agent reliability notes"));
        assert!(rendered.contains("oab_knowledge:capture_confirm:42"));
        assert!(rendered.contains("oab_knowledge:capture_cancel:42"));
        assert!(rendered.contains("Guide · Current · create"));
        // Blurple colour for capture previews (0x5865F2 = 5793266).
        assert!(rendered.contains("5793266"));
        assert!(!rendered.contains("OPENAB_KNOWLEDGE_CARDS_V1"));

        // Without an owner, embeds still render but confirm buttons are omitted.
        let unbound = serde_json::to_value(knowledge_cards_message(payload).unwrap())
            .unwrap()
            .to_string();
        assert!(unbound.contains("Agent reliability notes"));
        assert!(!unbound.contains("capture_confirm"));

        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"capture_preview","heading":"bad","items":[{"title":"x","url":"http://insecure.example/x","meta":"","summary":""}]}"#
        )));
        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"capture_preview","heading":"bad","items":[{"title":"x","url":"https://example.com/a)b","meta":"","summary":""}]}"#
        )));
        // Other kinds must still require Notion URLs.
        assert!(!knowledge_cards_payload_is_valid(&format!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n{}",
            r#"{"kind":"search","heading":"bad","items":[{"title":"x","url":"https://example.com/x","meta":"","summary":""}]}"#
        )));
    }

    #[test]
    fn knowledge_capture_inbox_preview_binds_per_item_controls() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"capture_inbox_preview","heading":"Capture Inbox｜1 / 3","inbox_id":"11111111-2222-4333-8444-555555555555","item_index":1,"total":3,"queued":0,"ready":2,"accepted":0,"skipped":0,"failed":1,"items":[{"title":"Agent reliability notes","url":"https://example.com/agent-reliability","meta":"Guide · AI · create","summary":"Production reliability patterns","next_step":"選擇收錄、略過或修改。"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered = serde_json::to_value(
            knowledge_cards_message_for(payload, Some(42)).expect("capture inbox card"),
        )
        .unwrap()
        .to_string();
        assert!(
            rendered.contains("oab_knowledge:ci_accept:42:11111111-2222-4333-8444-555555555555:1")
        );
        assert!(
            rendered.contains("oab_knowledge:ci_skip:42:11111111-2222-4333-8444-555555555555:1")
        );
        assert!(
            rendered.contains("oab_knowledge:ci_modify:42:11111111-2222-4333-8444-555555555555:1")
        );
        assert!(rendered.contains("收錄"));
        assert!(rendered.contains("略過"));
        assert!(rendered.contains("修改"));
        assert!(rendered.contains("oab_knowledge:ci_retry:42:11111111-2222-4333-8444-555555555555"));
        assert!(rendered.contains("已處理 1/3"));

        let missing_binding = payload.replace(
            r#","inbox_id":"11111111-2222-4333-8444-555555555555","item_index":1"#,
            "",
        );
        assert!(!knowledge_cards_payload_is_valid(&missing_binding));
        let oversized_counters = payload.replace(
            r#""total":3,"queued":0,"ready":2,"accepted":0,"skipped":0,"failed":1"#,
            r#""total":65535,"queued":65535,"ready":65535,"accepted":65535,"skipped":65535,"failed":65535"#,
        );
        assert!(!knowledge_cards_payload_is_valid(&oversized_counters));
        assert!(parse_capture_inbox_binding("42:11111111-2222-4333-8444-555555555555:1").is_some());
        assert!(parse_capture_inbox_binding("42:not-a-uuid:1").is_none());
        assert!(
            parse_capture_inbox_retry_binding("42:11111111-2222-4333-8444-555555555555").is_some()
        );
    }

    #[test]
    fn knowledge_epub_intake_preview_is_bound_to_owner_and_intake_id() {
        let payload = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"epub_intake_preview","heading":"EPUB 收件預覽","items":[{"title":"The Psychology of Money","url":"https://app.notion.com/p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","meta":"Morgan Housel · 1.2 MiB","summary":"等待確認上傳","intake_id":"11111111-2222-4333-8444-555555555555","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
        );
        assert!(knowledge_cards_payload_is_valid(payload));
        let rendered =
            serde_json::to_value(knowledge_cards_message_for(payload, Some(42)).unwrap())
                .unwrap()
                .to_string();
        assert!(rendered
            .contains("oab_knowledge:epub_intake_confirm:42:11111111-2222-4333-8444-555555555555"));
        assert!(rendered
            .contains("oab_knowledge:epub_intake_cancel:42:11111111-2222-4333-8444-555555555555"));
        assert!(rendered.contains("The Psychology of Money"));

        let invalid_id =
            payload.replace("11111111-2222-4333-8444-555555555555", "not-an-intake-id");
        assert!(!knowledge_cards_payload_is_valid(&invalid_id));
        let invalid_sha = payload.replace(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "short",
        );
        assert!(!knowledge_cards_payload_is_valid(&invalid_sha));
    }

    fn knowledge_card_fixtures(kind: &str) -> Vec<(std::path::PathBuf, String)> {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/knowledge_cards")
            .join(kind);
        let mut fixtures = std::fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("could not read {}: {error}", directory.display()))
            .map(|entry| {
                let path = entry
                    .expect("fixture directory entry should be readable")
                    .path();
                assert_eq!(
                    path.extension().and_then(|value| value.to_str()),
                    Some("txt"),
                    "knowledge card fixture must be a .txt file: {}",
                    path.display()
                );
                let content = std::fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()));
                (path, content)
            })
            .collect::<Vec<_>>();
        fixtures.sort_by(|left, right| left.0.cmp(&right.0));
        assert!(
            !fixtures.is_empty(),
            "{kind} fixture directory must not be empty"
        );
        fixtures
    }

    fn assert_fixture_is_sanitized(path: &std::path::Path, content: &str) {
        let lower = content.to_ascii_lowercase();
        for forbidden in [
            "access_token",
            "refresh_token",
            "authorization:",
            "client_secret",
            "cookie:",
            "code=",
        ] {
            assert!(
                !lower.contains(forbidden),
                "fixture {} contains forbidden credential-shaped text: {forbidden}",
                path.display()
            );
        }
    }

    #[test]
    fn knowledge_card_fixtures_preserve_valid_incidents() {
        for (path, content) in knowledge_card_fixtures("valid") {
            assert_fixture_is_sanitized(&path, &content);
            assert!(
                knowledge_cards_marker_present(&content),
                "valid fixture has no marker: {}",
                path.display()
            );
            assert!(
                knowledge_cards_payload_is_valid(&content),
                "valid fixture was rejected: {}",
                path.display()
            );
            let rendered = serde_json::to_value(
                knowledge_cards_message(&content)
                    .unwrap_or_else(|| panic!("valid fixture did not render: {}", path.display())),
            )
            .expect("knowledge card message should serialize")
            .to_string();
            assert!(rendered.contains("EXPECT_RENDER"), "{}", path.display());
            assert!(!rendered.contains("DO_NOT_RENDER"), "{}", path.display());
            assert!(
                !rendered.contains(KNOWLEDGE_CARDS_PREFIX),
                "{}",
                path.display()
            );
            assert!(
                !rendered.contains(KNOWLEDGE_CARDS_INVALID_FALLBACK),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn knowledge_card_fixtures_fail_closed_for_invalid_incidents() {
        for (path, content) in knowledge_card_fixtures("invalid") {
            assert_fixture_is_sanitized(&path, &content);
            assert!(
                knowledge_cards_marker_present(&content),
                "invalid fixture has no marker: {}",
                path.display()
            );
            assert!(
                !knowledge_cards_payload_is_valid(&content),
                "invalid fixture was unexpectedly accepted: {}",
                path.display()
            );
            assert!(
                knowledge_cards_message(&content).is_none(),
                "{}",
                path.display()
            );
            let fallback = serde_json::to_value(knowledge_delivery_message(&content, 99))
                .expect("knowledge fallback should serialize")
                .to_string();
            assert!(
                fallback.contains(KNOWLEDGE_CARDS_INVALID_FALLBACK),
                "{}",
                path.display()
            );
            assert!(!fallback.contains("DO_NOT_RENDER"), "{}", path.display());
            assert!(
                !fallback.contains(KNOWLEDGE_CARDS_PREFIX),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn knowledge_invalid_cards_use_clear_fallback_instead_of_raw_json() {
        let invalid = concat!(
            "OPENAB_KNOWLEDGE_CARDS_V1\n",
            r#"{"kind":"search","heading":"broken","items":[{"title":"x","url":"https://example.com/x"}]}"#,
        );
        assert!(knowledge_cards_marker_present(invalid));
        assert!(!knowledge_cards_payload_is_valid(invalid));
        assert!(knowledge_cards_message(invalid).is_none());
        remember_knowledge_capture_owner(99, 42);
        let fallback = serde_json::to_value(knowledge_delivery_message(invalid, 99))
            .unwrap()
            .to_string();
        assert!(fallback.contains("卡片驗證失敗"));
        assert!(fallback.contains("oab_knowledge:card_retry:42"));
        assert!(fallback.contains("oab_knowledge:card_plain:42"));
        assert!(!fallback.contains("OPENAB_KNOWLEDGE_CARDS_V1"));
        assert!(!fallback.contains("https://example.com/x"));
    }

    #[test]
    fn global_project_shortcuts_apply_to_every_workspace_and_local_ids_override() {
        let mut global_action = ui_project_action("commit");
        global_action.workspace_alias = "*".into();
        global_action.label = "Global commit".into();
        let mut local_action = ui_project_action("commit");
        local_action.label = "API commit".into();
        let mut global_review = ui_project_action("review");
        global_review.workspace_alias = "*".into();
        let actions = vec![global_action, local_action, global_review];
        let visible_actions = project_actions_for_workspace(&actions, "api");
        assert_eq!(
            visible_actions
                .iter()
                .map(|action| action.label.as_str())
                .collect::<Vec<_>>(),
            ["Action review", "API commit"]
        );

        let mut global_command = ui_project_command("push");
        global_command.workspace_alias = "*".into();
        global_command.label = "Global push".into();
        let mut local_command = ui_project_command("push");
        local_command.label = "API push".into();
        let mut global_status = ui_project_command("status");
        global_status.workspace_alias = "*".into();
        let commands = vec![global_command, local_command, global_status];
        let visible_commands = project_commands_for_workspace(&commands, "api");
        assert_eq!(
            visible_commands
                .iter()
                .map(|command| command.label.as_str())
                .collect::<Vec<_>>(),
            ["Command status", "API push"]
        );
    }

    fn managed_entry(
        thread_id: u64,
        task_state: TaskState,
        state: SessionState,
    ) -> ManagedSessionEntry {
        let mut task = ui_task(task_state, None);
        task.thread_id = thread_id;
        task.title = format!("Task {thread_id}");
        ManagedSessionEntry {
            task,
            snapshot: SessionSnapshot {
                state,
                working_dir: Some("/work/api".into()),
                externally_detached: false,
            },
        }
    }

    fn component_with_custom_id<'a>(
        value: &'a serde_json::Value,
        custom_id: &str,
    ) -> Option<&'a serde_json::Value> {
        if value.get("custom_id").and_then(serde_json::Value::as_str) == Some(custom_id) {
            return Some(value);
        }
        match value {
            serde_json::Value::Array(values) => values
                .iter()
                .find_map(|value| component_with_custom_id(value, custom_id)),
            serde_json::Value::Object(values) => values
                .values()
                .find_map(|value| component_with_custom_id(value, custom_id)),
            _ => None,
        }
    }

    /// The rule both surfaces read. A repository command runs a fixed argv in
    /// its own process, so only a closed task withholds it; a session request
    /// needs Discord to actually hold the session.
    #[test]
    fn session_request_and_command_availability_by_state() {
        for state in [
            TaskState::Queued,
            TaskState::Running,
            TaskState::Ready,
            TaskState::Failed,
        ] {
            assert!(accepts_session_request(state), "{state:?} should accept");
        }
        assert!(!accepts_session_request(TaskState::Cursor));
        assert!(!accepts_session_request(TaskState::Closed));

        for state in [
            TaskState::Queued,
            TaskState::Running,
            TaskState::Ready,
            TaskState::Cursor,
            TaskState::Failed,
        ] {
            assert!(offers_repository_commands(state), "{state:?} should offer");
        }
        assert!(!offers_repository_commands(TaskState::Closed));
    }

    #[test]
    fn task_controls_are_contextual_instead_of_disabled() {
        let ready =
            serde_json::to_string(&task_control_rows(&ui_task(TaskState::Ready, None))).unwrap();
        assert!(ready.contains("oab_task:continue"));
        assert!(ready.contains("oab_task:actions"));
        assert!(ready.contains("oab_task:commands"));
        assert!(ready.contains("oab_session:detach"));
        assert!(!ready.contains("oab_task:retry"));

        let running =
            serde_json::to_string(&task_control_rows(&ui_task(TaskState::Running, None))).unwrap();
        assert!(running.contains("oab_session:cancel"));
        assert!(running.contains("oab_queue:open"));
        assert!(!running.contains("oab_session:detach"));
        // Mid-run is exactly when someone wants to look at the repository. A
        // command never touches the session, and a quick action queues like a
        // message typed by hand — refusing either would make the vetted
        // shortcut more restricted than free-form text.
        assert!(running.contains("oab_task:actions"));
        assert!(running.contains("oab_task:commands"));

        let queued =
            serde_json::to_string(&task_control_rows(&ui_task(TaskState::Queued, None))).unwrap();
        assert!(queued.contains("oab_task:actions"));
        assert!(queued.contains("oab_task:commands"));
        assert!(queued.contains("oab_queue:open"));

        // An external Cursor terminal holds the session: no new requests, but a
        // repository command runs in its own process and is still fine.
        let handoff =
            serde_json::to_string(&task_control_rows(&ui_task(TaskState::Cursor, None))).unwrap();
        assert!(!handoff.contains("oab_task:actions"));
        assert!(handoff.contains("oab_task:commands"));

        let failed = serde_json::to_string(&task_control_rows(&ui_task(
            TaskState::Failed,
            Some("retry me"),
        )))
        .unwrap();
        assert!(failed.contains("oab_task:retry"));
        assert!(failed.contains("oab_task:edit"));
        assert!(failed.contains("oab_task:error"));
        assert!(failed.contains("oab_task:actions"));
        assert!(failed.contains("oab_task:commands"));

        let closed =
            serde_json::to_string(&task_control_rows(&ui_task(TaskState::Closed, None))).unwrap();
        assert!(!closed.contains("oab_task:actions"));
        assert!(!closed.contains("oab_task:commands"));

        // Rows are composed conditionally now, so pin Discord's five-per-row
        // cap: exceeding it is rejected at send time, not at compile time.
        for state in [
            TaskState::Queued,
            TaskState::Running,
            TaskState::Ready,
            TaskState::Cursor,
            TaskState::Failed,
            TaskState::Closed,
        ] {
            let rows =
                serde_json::to_value(task_control_rows(&ui_task(state, Some("retry me")))).unwrap();
            for row in rows.as_array().unwrap() {
                let count = row["components"].as_array().unwrap().len();
                assert!(count <= 5, "{state:?} row has {count} buttons");
                assert!(count > 0, "{state:?} has an empty row");
            }
        }
    }

    #[test]
    fn queue_shortcuts_are_consistent_and_notices_are_debounced() {
        let mut running = ui_task(TaskState::Running, None);
        let task_controls = serde_json::to_string(&task_control_rows(&running)).unwrap();
        assert!(task_controls.contains("📋 訊息 Queue（0）"));

        let snapshot = SessionSnapshot {
            state: SessionState::Active,
            working_dir: Some("/work/api".into()),
            externally_detached: false,
        };
        let session = serde_json::to_string(
            &session_control_card(
                &snapshot,
                &HashMap::new(),
                running.thread_id,
                Some(&running),
                None,
                &[],
            )
            .into_message(),
        )
        .unwrap();
        assert!(session.contains("oab_queue:open"));
        assert!(session.contains("📋 訊息 Queue（0）"));

        assert!(should_post_queue_notice(&running));
        running.queued_messages = 1;
        let notice = serde_json::to_string(&queue_enqueued_notice(&running)).unwrap();
        assert!(notice.contains("新需求已加入 Queue"));
        assert!(notice.contains("oab_queue:open"));
        assert!(notice.contains("📋 訊息 Queue（1）"));

        assert!(!should_post_queue_notice(&running));
        running.state = TaskState::Queued;
        assert!(should_post_queue_notice(&running));
        running.queued_messages = 2;
        assert!(!should_post_queue_notice(&running));

        let ready = ui_task(TaskState::Ready, None);
        assert!(!should_post_queue_notice(&ready));
    }

    #[test]
    fn queue_manager_exposes_pending_item_controls_and_active_stop() {
        let mut task = ui_task(TaskState::Running, None);
        task.queued_messages = 2;
        let items = vec![
            PendingMessage {
                id: 11,
                sender_id: "4".into(),
                sender_name: "Alice".into(),
                prompt: "Fix the failing API test".into(),
                attachment_count: 0,
                waiting_seconds: 30,
                recovered_from_active: true,
            },
            PendingMessage {
                id: 12,
                sender_id: "5".into(),
                sender_name: "Bob".into(),
                prompt: "Update the README".into(),
                attachment_count: 1,
                waiting_seconds: 90,
                recovered_from_active: false,
            },
        ];
        let active_items = vec![ActiveMessage {
            id: 10,
            sender_id: "4".into(),
            sender_name: "Alice".into(),
            prompt: "Implement queue management".into(),
            attachment_count: 0,
            recovered_from_active: true,
        }];

        let card = serde_json::to_string(
            &queue_manager_card(&task, &active_items, &items, Some(11), None).into_message(),
        )
        .unwrap();
        assert!(card.contains("oab_queue:select"));
        assert!(card.contains("oab_queue:edit:11"));
        assert!(card.contains("oab_queue:remove:11"));
        assert!(card.contains("oab_queue:clear_prompt"));
        assert!(card.contains("oab_queue:stop"));
        assert!(card.contains("oab_queue:replace:10"));
        assert!(card.contains("Fix the failing API test"));
        assert!(card.contains("recovered after restart"));
        assert!(card.contains("Replayed after OpenAB restart"));

        let reordered = serde_json::to_string(
            &queue_manager_card(&task, &active_items, &items, Some(12), None).into_message(),
        )
        .unwrap();
        assert!(reordered.contains("oab_queue:next:12"));

        let modal = serde_json::to_string(&queue_edit_modal(&items[0])).unwrap();
        assert!(modal.contains("oab_queue_edit:11"));
        assert!(modal.contains("Fix the failing API test"));
        let replace_modal = serde_json::to_string(&queue_replace_modal(&active_items[0])).unwrap();
        assert!(replace_modal.contains("oab_queue_replace:10"));
        assert!(replace_modal.contains("Implement queue management"));

        let confirmation =
            serde_json::to_string(&queue_clear_confirmation_card(&task, &items).into_message())
                .unwrap();
        assert!(confirmation.contains("oab_queue:confirm_clear:12"));
        assert!(confirmation.contains("2"));
    }

    #[test]
    fn empty_queue_manager_never_renders_an_empty_action_row() {
        let task = ui_task(TaskState::Ready, None);
        let card =
            serde_json::to_value(queue_manager_card(&task, &[], &[], None, None).into_message())
                .unwrap();
        let rows = card
            .get("components")
            .and_then(serde_json::Value::as_array)
            .expect("queue manager should render action rows");

        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| {
            row.get("components")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|components| !components.is_empty())
        }));
        assert!(serde_json::to_string(&card)
            .unwrap()
            .contains("oab_queue:refresh"));
    }

    #[test]
    fn queue_permissions_scope_item_and_destructive_controls() {
        let task = ui_task(TaskState::Running, None);
        assert!(queue_manage_all_allowed(&task, 4, None));
        assert!(!queue_manage_all_allowed(&task, 5, None));
        assert!(queue_item_allowed(&task, "5", 5, None));
        assert!(!queue_item_allowed(&task, "5", 6, None));
        assert!(queue_manage_all_allowed(
            &task,
            6,
            Some(Permissions::MANAGE_THREADS)
        ));
    }

    #[test]
    fn cursor_task_card_contains_copyable_resume_command() {
        let embed =
            serde_json::to_string(&task_status_embed(&ui_task(TaskState::Cursor, None))).unwrap();
        assert!(embed.contains("make session-resume-sync THREAD_ID=3"));
    }

    #[test]
    fn help_and_project_home_expose_session_manager() {
        let help = serde_json::to_string(&help_action_center(None, &[], true, true, None)).unwrap();
        assert!(help.contains("oab_help:sessions"));
        assert!(help.contains("oab_help:all_sessions"));
        assert!(help.contains("oab_admin:open"));

        let regular_channel_help =
            serde_json::to_string(&help_action_center(None, &[], false, false, None)).unwrap();
        assert!(!regular_channel_help.contains("oab_help:all_sessions"));

        let ready_task = ui_task(TaskState::Ready, None);
        let task_help = serde_json::to_string(&help_action_center(
            None,
            &[],
            false,
            false,
            Some(&ready_task),
        ))
        .unwrap();
        assert!(task_help.contains("Current task"));
        assert!(task_help.contains("oab_task:continue"));
        assert!(task_help.contains("oab_task:actions"));
        assert!(task_help.contains("oab_task:commands"));

        let running_task = ui_task(TaskState::Running, None);
        let running_help = serde_json::to_string(&help_action_center(
            None,
            &[],
            false,
            false,
            Some(&running_task),
        ))
        .unwrap();
        assert!(running_help.contains("排入佇列"));
        assert!(running_help.contains("oab_queue:open"));
        // Help must agree with the Task Status Card about what is possible.
        assert!(running_help.contains("oab_task:actions"));
        assert!(running_help.contains("oab_task:commands"));

        let project = serde_json::to_string(&project_welcome_components(&[])).unwrap();
        assert!(project.contains("oab_project:sessions"));
        assert!(project.contains("oab_project:actions"));
        assert!(project.contains("oab_project:commands"));
        assert!(project.contains("oab_project:schedules"));
        // ⚡ and ⌨ both do the same thing regardless of which surface opens
        // them (only the resulting scope — new task vs. this session —
        // differs, which the card content explains), so their labels stay
        // identical everywhere.
        assert!(project.contains("Quick actions"));
        assert!(project.contains("Repository commands"));
        assert!(project.contains("Schedules"));

        let admin = serde_json::to_string(&admin_navigation_buttons()).unwrap();
        assert!(admin.contains("oab_admin:cleanup"));
        assert!(admin.contains("oab_admin:channel_setup"));
        assert!(admin.contains("oab_admin:rename"));
        assert!(admin.contains("oab_admin:move"));
        assert!(admin.contains("oab_admin:permissions"));
        assert!(admin.contains("oab_admin:structure"));
    }

    #[test]
    fn schedules_card_exposes_toggle_and_run_now() {
        let binding = ui_binding();
        let views = vec![CronScheduleView {
            id: "api-daily".into(),
            label: "Daily summary".into(),
            enabled: false,
            summary: "每天 09:00（Asia/Taipei）".into(),
            next_unix: Some(1_700_000_000),
            thread_id: Some("99".into()),
        }];
        let card = serde_json::to_string(&schedules_message(&binding, &views)).unwrap();
        assert!(card.contains("oab_cron:toggle:api-daily"));
        assert!(card.contains("oab_cron:run:api-daily"));
        assert!(card.contains("Daily summary · Off"));
        assert!(card.contains("Run now"));
        assert!(card.contains("<#99>"));
        assert!(card.contains("<t:1700000000:R>"));
    }

    #[test]
    fn describe_cron_schedule_formats_daily_taipei() {
        assert_eq!(
            describe_cron_schedule("0 9 * * *", "Asia/Taipei"),
            "每天 09:00（Asia/Taipei）"
        );
        assert_eq!(
            describe_cron_schedule("0 9 * * 1-5", "Asia/Taipei"),
            "週一至週五 09:00（Asia/Taipei）"
        );
    }

    #[test]
    fn admin_channel_setup_caps_categories_and_opens_scoped_modal() {
        let categories = (1..=30)
            .map(|index| crate::discord_admin::AdminCategory {
                id: index.to_string(),
                name: format!("Category {index}"),
                position: index,
                channels: Vec::new(),
            })
            .collect();
        let inventory = AdminInventory {
            categories,
            uncategorized: Vec::new(),
        };
        let value =
            serde_json::to_value(admin_channel_category_card(&inventory).into_message()).unwrap();
        let select = component_with_custom_id(&value, "oab_admin_channel_category").unwrap();

        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value.to_string().contains("first 25"));

        let modal = serde_json::to_string(&admin_channel_modal(123)).unwrap();
        assert!(modal.contains("oab_admin_channel_create:123"));
        assert!(modal.contains("Channel name"));
        assert!(modal.contains("Topic (optional)"));
    }

    #[test]
    fn admin_cleanup_card_caps_candidates_and_requires_preview_selection() {
        let candidates = (1..=30)
            .map(|index| crate::discord_admin::CleanupCandidate {
                id: index.to_string(),
                name: format!("unused-{index}"),
                target_type: "text_channel".into(),
                category_name: Some("Archive".into()),
                age_hours: 72,
                created_at: "2026-01-01T00:00:00+00:00".into(),
                reason: "Empty text channel".into(),
            })
            .collect();
        let cleanup = CleanupCandidates {
            minimum_age_hours: 24,
            candidates,
        };
        let value = serde_json::to_value(admin_cleanup_card(&cleanup).into_message()).unwrap();
        let select = component_with_custom_id(&value, "oab_admin_cleanup").unwrap();

        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value.to_string().contains("first 25"));
        assert!(!value.to_string().contains("confirm_delete"));
    }

    #[test]
    fn project_actions_card_caps_options_and_modal_prefills_prompt() {
        let actions = (1..=30)
            .map(|index| ui_project_action(&format!("action-{index}")))
            .collect::<Vec<_>>();
        let action_refs = actions.iter().collect::<Vec<_>>();
        let value = serde_json::to_value(project_actions_message(&ui_binding(), &action_refs))
            .expect("actions card should serialize");
        let select = component_with_custom_id(&value, "oab_project_actions").unwrap();
        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value.to_string().contains("顯示前 25 個，共 30 個 actions"));

        let action = ui_project_action("test");
        let modal = serde_json::to_string(&project_task_modal(
            Some(&action.title),
            Some(&action.prompt),
        ))
        .unwrap();
        assert!(modal.contains("Task test"));
        assert!(modal.contains("Run the test workflow without changing files."));

        let current = serde_json::to_string(&task_actions_message(
            &ui_task(TaskState::Ready, None),
            &[&action],
        ))
        .unwrap();
        assert!(current.contains("Quick actions · Fix API"));
        assert!(current.contains("不會建立新 thread"));
        assert!(current.contains("oab_project_actions"));

        let continue_modal = serde_json::to_string(&task_action_modal(&action)).unwrap();
        assert!(continue_modal.contains("oab_task_prompt:action"));
        assert!(continue_modal.contains("Quick action · Action test"));
        assert!(continue_modal.contains("Run the test workflow without changing files."));
    }

    #[test]
    fn project_actions_card_promotes_high_frequency_actions_to_buttons() {
        let mut actions = (1..=13)
            .map(|index| ui_project_action(&format!("action-{index}")))
            .collect::<Vec<_>>();
        for action in actions.iter_mut().take(12) {
            action.button = true;
        }
        let action_refs = actions.iter().collect::<Vec<_>>();

        let project = serde_json::to_value(project_actions_message(&ui_binding(), &action_refs))
            .expect("button action card should serialize");
        assert!(component_with_custom_id(&project, "oab_project_action:action-1").is_some());
        assert!(component_with_custom_id(&project, "oab_project_action:action-10").is_some());
        assert!(component_with_custom_id(&project, "oab_project_action:action-11").is_none());
        let select = component_with_custom_id(&project, "oab_project_actions").unwrap();
        assert_eq!(select["options"].as_array().unwrap().len(), 3);
        assert_eq!(project["components"].as_array().unwrap().len(), 3);
        assert!(project.to_string().contains("常用流程"));
        assert!(project.to_string().contains("Run action-1"));

        let current = serde_json::to_value(task_actions_message(
            &ui_task(TaskState::Ready, None),
            &action_refs,
        ))
        .expect("current-session button action card should serialize");
        assert!(component_with_custom_id(&current, "oab_project_action:action-1").is_some());
        assert!(current.to_string().contains("目前 session"));
    }

    #[test]
    fn project_commands_card_caps_options_and_requires_confirmation() {
        let commands = (1..=30)
            .map(|index| ui_project_command(&format!("command-{index}")))
            .collect::<Vec<_>>();
        let command_refs = commands.iter().collect::<Vec<_>>();
        let value = serde_json::to_value(project_commands_message(&ui_binding(), &command_refs, 3))
            .expect("commands card should serialize");
        let select = component_with_custom_id(&value, "oab_project_commands").unwrap();
        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value
            .to_string()
            .contains("顯示前 25 個，共 30 個 commands"));
        assert!(value.to_string().contains("📋 Command Queue（3）"));

        let current = serde_json::to_string(&task_commands_message(
            &ui_task(TaskState::Ready, None),
            &[&commands[0]],
        ))
        .unwrap();
        assert!(current.contains("Repository tools · Fix API"));
        assert!(current.contains("Cursor session stays unchanged"));
        assert!(current.contains("oab_project_commands"));

        let confirmation = serde_json::to_string(&project_command_confirmation_message(
            &ui_binding(),
            &ui_project_command("git-status"),
            None,
        ))
        .unwrap();
        assert!(confirmation.contains("oab_project_command:run:git-status"));
        assert!(confirmation.contains("oab_project_command:cancel"));
        assert!(confirmation.contains("git status --short"));

        let mut force = ui_project_command("force-sync");
        force.book_select = true;
        force.program = "python3".into();
        force.args = vec![
            "sync.py".into(),
            "--book".into(),
            "{{book}}".into(),
            "--force".into(),
        ];
        let book_confirm = serde_json::to_string(&project_command_confirmation_message(
            &ui_binding(),
            &force,
            Some("heshi-mentu"),
        ))
        .unwrap();
        assert!(book_confirm.contains("oab_project_command:run:force-sync:heshi-mentu"));
        assert!(book_confirm.contains("heshi-mentu"));
        assert!(book_confirm.contains("--force"));

        let picker = serde_json::to_string(&project_command_book_picker_message(
            &ui_binding(),
            &force,
            &[
                WorkspaceBook {
                    slug: "blood-chalice".into(),
                    title: "血之聖杯".into(),
                },
                WorkspaceBook {
                    slug: "heshi-mentu".into(),
                    title: String::new(),
                },
            ],
            0,
        ))
        .unwrap();
        assert!(picker.contains("oab_project_command:pick:force-sync"));
        assert!(picker.contains("heshi-mentu"));
        assert!(picker.contains("血之聖杯"));
        assert!(picker.contains("oab_project_command:search:force-sync"));
        assert!(picker.contains("選擇書籍 slug"));

        let books = (1..=30)
            .map(|index| WorkspaceBook {
                slug: format!("book-{index:02}"),
                title: format!("第 {index:02} 本書"),
            })
            .collect::<Vec<_>>();
        let first_page = serde_json::to_value(project_command_book_picker_message(
            &ui_binding(),
            &force,
            &books,
            0,
        ))
        .unwrap();
        let first_select =
            component_with_custom_id(&first_page, "oab_project_command:pick:force-sync").unwrap();
        assert_eq!(first_select["options"].as_array().unwrap().len(), 25);
        assert!(first_page.to_string().contains("第 1 / 2 頁，共 30 本"));
        assert!(first_page
            .to_string()
            .contains("oab_project_command:page:force-sync:1"));

        let second_page = serde_json::to_value(project_command_book_picker_message(
            &ui_binding(),
            &force,
            &books,
            1,
        ))
        .unwrap();
        let second_select =
            component_with_custom_id(&second_page, "oab_project_command:pick:force-sync").unwrap();
        assert_eq!(second_select["options"].as_array().unwrap().len(), 5);
        assert!(second_page.to_string().contains("第 2 / 2 頁，共 30 本"));

        let matches = filter_project_command_books(books.clone(), "第 07 本");
        assert_eq!(matches, vec![books[6].clone()]);
        let matches = filter_project_command_books(books, "book-12");
        assert_eq!(matches.len(), 1);

        let modal = serde_json::to_string(&project_command_book_search_modal(&force)).unwrap();
        assert!(modal.contains("oab_project_command_search:force-sync"));
        assert!(modal.contains("書名或 slug"));
    }

    #[test]
    fn project_command_inputs_modal_and_draft_confirmation_render_and_enforce_ownership() {
        let mut story = ui_project_command("build_story_audiobook");
        story.label = "Build story audiobook".into();
        story.program = "make".into();
        story.book_select = true;
        story.args = vec![
            "audiobook".into(),
            "BOOK={{book}}".into(),
            "CHAPTERS={{chapters}}".into(),
            "LONGFORM={{longform}}".into(),
        ];
        story.inputs = vec![
            crate::config::DiscordProjectCommandInputConfig {
                id: "chapters".into(),
                label: "章節範圍".into(),
                kind: crate::config::DiscordProjectCommandInputKind::NumericRange,
                required: false,
                placeholder: Some("119-123".into()),
                default: None,
                max_len: Some(32),
            },
            crate::config::DiscordProjectCommandInputConfig {
                id: "longform".into(),
                label: "長篇分段".into(),
                kind: crate::config::DiscordProjectCommandInputKind::BooleanFlag,
                required: false,
                placeholder: None,
                default: Some("0".into()),
                max_len: None,
            },
        ];

        let modal = project_command_inputs_modal(&story, "abc123token", Some("mahouka-highschool"))
            .expect("modal should build");
        let modal_json = serde_json::to_string(&modal).unwrap();
        assert!(modal_json.contains("oab_cmd_in:abc123token"));
        assert!(modal_json.contains("chapters"));
        assert!(modal_json.contains("longform"));

        let mut inputs = BTreeMap::new();
        inputs.insert("chapters".into(), "119-123".into());
        inputs.insert("longform".into(), "".into());
        let confirm = serde_json::to_string(&project_command_draft_confirmation_message(
            &ui_binding(),
            &story,
            Some("mahouka-highschool"),
            &inputs,
            "confirmtoken123",
        ))
        .unwrap();
        assert!(confirm.contains("oab_project_command:rundraft:confirmtoken123"));
        assert!(confirm.contains("oab_project_command:cancel"));
        assert!(confirm.contains("Parameters"));
        assert!(confirm.contains("CHAPTERS=119-123"));
        assert!(confirm.contains("LONGFORM="));
        assert!(confirm.contains("mahouka-highschool"));
        assert!(confirm.contains("`(empty)`"));

        let draft = PendingProjectCommandDraft {
            user_id: 111,
            channel_id: 222,
            workspace_alias: "api".into(),
            command_id: "build_story_audiobook".into(),
            book_slug: Some("mahouka-highschool".into()),
            inputs,
            created_at: tokio::time::Instant::now(),
        };
        assert!(validate_project_command_draft_access(&draft, 111, 222, "api").is_ok());
        assert!(validate_project_command_draft_access(&draft, 999, 222, "api").is_err());
        assert!(validate_project_command_draft_access(&draft, 111, 333, "api").is_err());
        assert!(validate_project_command_draft_access(&draft, 111, 222, "other").is_err());
    }

    #[test]
    fn repository_command_queue_card_exposes_state_specific_controls() {
        let command = ui_project_command("git-status");
        let commands = vec![&command];
        let now = chrono::Utc::now();
        let waiting = RepositoryCommandJob {
            id: 7,
            workspace_alias: "openab".into(),
            project_channel_id: 2,
            requested_by: 3,
            command_id: "git-status".into(),
            book_slug: None,
            inputs: BTreeMap::new(),
            state: RepositoryCommandState::Pending,
            created_at: now,
            started_at: None,
            finished_at: None,
            recovered_from_active: false,
            result: None,
        };
        let waiting_card = serde_json::to_string(&repository_command_queue_message(
            &ui_binding(),
            &[waiting.clone()],
            &commands,
            Some(7),
            None,
        ))
        .unwrap();
        assert!(waiting_card.contains("oab_repo_queue:next:7"));
        assert!(waiting_card.contains("oab_repo_queue:remove:7"));
        assert!(!waiting_card.contains("oab_repo_queue:cancel:7"));

        let completed = RepositoryCommandJob {
            state: RepositoryCommandState::Completed,
            finished_at: Some(now),
            result: Some(RepositoryCommandResult {
                exit_code: Some(0),
                timed_out: false,
                stdout: "clean".into(),
                stderr: String::new(),
                truncated: false,
                elapsed_ms: 12,
                error: None,
            }),
            ..waiting
        };
        let completed_card = serde_json::to_string(&repository_command_queue_message(
            &ui_binding(),
            &[completed],
            &commands,
            Some(7),
            None,
        ))
        .unwrap();
        assert!(completed_card.contains("oab_repo_queue:result:7"));
        assert!(!completed_card.contains("oab_repo_queue:remove:7"));
    }

    #[test]
    fn project_command_result_is_bounded_and_suppresses_mentions() {
        let output = ProjectCommandOutput {
            exit_code: Some(0),
            timed_out: false,
            stdout: format!("@everyone\n{}", "x".repeat(5000)),
            stderr: String::new(),
            truncated: true,
            elapsed: std::time::Duration::from_millis(125),
        };

        let content = project_command_result_content(
            &ui_binding(),
            &ui_project_command("git-status"),
            &output,
        );

        assert!(content.chars().count() < 2000);
        assert!(!content.contains("@everyone"));
        assert!(content.ends_with("```") || content.ends_with("```\n"));
    }

    #[test]
    fn help_project_selector_caps_options_at_discord_limit() {
        let projects = (1..=30)
            .map(|channel_id| {
                let mut binding = ui_binding();
                binding.channel_id = channel_id;
                binding.workspace_alias = format!("repo-{channel_id}");
                binding
            })
            .collect::<Vec<_>>();
        let value =
            serde_json::to_value(help_action_center(None, &projects, false, false, None)).unwrap();
        let select = component_with_custom_id(&value, "oab_help_project").unwrap();

        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value.to_string().contains("Discord channel list"));
    }

    #[test]
    fn project_selector_visibility_honors_registered_access() {
        let mut binding = ui_binding();
        binding.created_by = 10;
        binding.access_user_ids = vec![20];
        binding.access_role_ids = vec![30];

        assert!(project_is_visible_to(&binding, 10, &HashSet::new(), None));
        assert!(project_is_visible_to(&binding, 20, &HashSet::new(), None));
        assert!(project_is_visible_to(
            &binding,
            40,
            &HashSet::from([30]),
            None
        ));
        assert!(project_is_visible_to(
            &binding,
            40,
            &HashSet::new(),
            Some(Permissions::MANAGE_CHANNELS)
        ));
        assert!(!project_is_visible_to(
            &binding,
            40,
            &HashSet::new(),
            Some(Permissions::empty())
        ));
    }

    #[test]
    fn selected_project_card_uses_contextual_action() {
        let binding = ui_binding();
        let local = serde_json::to_string(&help_project_message(&binding, 2)).unwrap();
        assert!(local.contains("oab_project:new"));
        assert!(local.contains("oab_project:attach"));

        let remote = serde_json::to_string(&help_project_message(&binding, 99)).unwrap();
        assert!(remote.contains("https://discord.com/channels/1/2"));
        assert!(!remote.contains("oab_project:new"));
    }

    #[test]
    fn session_manager_caps_select_options_and_targets_the_project() {
        let binding = ui_binding();
        let entries = (1..=30)
            .map(|thread_id| managed_entry(thread_id, TaskState::Ready, SessionState::Persisted))
            .collect::<Vec<_>>();
        let value =
            serde_json::to_value(session_manager_message(&binding, &entries, None, None)).unwrap();
        let select = component_with_custom_id(&value, "oab_sessions:select:2").unwrap();
        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
    }

    #[test]
    fn all_sessions_caps_options_and_links_to_the_selected_project() {
        let mut entries = (1..=30)
            .map(|thread_id| managed_entry(thread_id, TaskState::Ready, SessionState::Persisted))
            .collect::<Vec<_>>();
        entries[1].task.workspace_alias = "example-library".into();
        entries[1].task.project_channel_id = 42;
        let value = serde_json::to_value(all_sessions_message(&entries, Some(2), None)).unwrap();
        let select = component_with_custom_id(&value, "oab_all_sessions:select").unwrap();
        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MENU_PAGE_SIZE
        );
        assert!(value.to_string().contains("@example-library"));
        assert!(value
            .to_string()
            .contains("https://discord.com/channels/1/42"));
    }

    #[test]
    fn session_manager_only_removes_closed_sessions_and_protects_cursor_handoff() {
        let binding = ui_binding();
        let closed = managed_entry(3, TaskState::Closed, SessionState::None);
        let value = serde_json::to_value(session_manager_message(
            &binding,
            std::slice::from_ref(&closed),
            Some(3),
            None,
        ))
        .unwrap();
        let archive = component_with_custom_id(&value, "oab_sessions:archive:2:3").unwrap();
        let remove = component_with_custom_id(&value, "oab_sessions:remove:2:3").unwrap();
        assert_eq!(archive["disabled"].as_bool(), Some(false));
        assert_eq!(remove["disabled"].as_bool(), Some(false));
        assert_eq!(remove["label"].as_str(), Some("Remove session record"));

        let mut detached = managed_entry(4, TaskState::Cursor, SessionState::Persisted);
        detached.snapshot.externally_detached = true;
        let value = serde_json::to_value(session_manager_message(
            &binding,
            std::slice::from_ref(&detached),
            Some(4),
            None,
        ))
        .unwrap();
        let close = component_with_custom_id(&value, "oab_sessions:close:2:4").unwrap();
        let remove = component_with_custom_id(&value, "oab_sessions:remove:2:4").unwrap();
        assert_eq!(close["disabled"].as_bool(), Some(true));
        assert_eq!(remove["disabled"].as_bool(), Some(true));
    }

    #[test]
    fn project_access_display_includes_creator_users_and_roles() {
        let binding = ProjectBinding {
            guild_id: 1,
            channel_id: 2,
            workspace_alias: "api".to_string(),
            created_by: 3,
            access_role_id: None,
            access_user_ids: vec![4],
            access_role_ids: vec![5],
            home_message_id: None,
            created_at: chrono::Utc::now(),
        };

        assert_eq!(
            project_access_display(&binding),
            "<@3> (creator), <@4>, <@&5>"
        );
    }

    // --- format_usage_report tests (`/account usage`) ---

    fn usage_breakdown() -> crate::acp::protocol::UsageBreakdown {
        crate::acp::protocol::UsageBreakdown {
            display_name: "Credits".into(),
            used: 12781.64,
            limit: Some(10000.0),
            percentage: Some(127),
            overage_charges: Some(111.27),
            currency: Some("USD".into()),
        }
    }

    #[test]
    fn format_usage_over_limit() {
        let report = UsageReport {
            plan_name: "KIRO POWER".into(),
            billing_cycle_reset: Some("2026-08-01".into()),
            breakdowns: vec![usage_breakdown()],
        };
        let (body, over_limit) = format_usage_body(&report);
        assert!(over_limit);
        assert!(body.contains("12781.64 / 10000"));
        assert!(body.contains("127%"));
        assert!(body.contains("⚠️"));
        assert!(body.contains("Overage charges: 111.27 USD"));
    }

    /// The report body must ride in the message content (normal font size),
    /// not the embed description (rendered smaller by Discord clients). The
    /// embed only carries the color strip + billing-cycle footer.
    #[test]
    fn usage_reply_body_in_content_not_embed() {
        let report = UsageReport {
            plan_name: "KIRO POWER".into(),
            billing_cycle_reset: Some("2026-08-01".into()),
            breakdowns: vec![usage_breakdown()],
        };
        let (content, embed) = build_usage_reply(&report);
        assert!(content.starts_with("📊 **Usage — KIRO POWER**"));
        assert!(content.contains("12781.64 / 10000"));
        assert!(content.contains("Overage charges: 111.27 USD"));
        let json = serde_json::to_value(&embed).expect("embed serializes");
        assert!(
            json.get("description").is_none(),
            "body must not be in embed"
        );
        assert!(json.get("title").is_none(), "title must not be in embed");
        assert_eq!(json["color"], 0xE74C3C, "over limit → red strip");
        assert_eq!(json["footer"]["text"], "Billing cycle resets 2026-08-01");
    }

    #[test]
    fn format_usage_no_limit_shows_consumption_only() {
        let report = UsageReport {
            plan_name: "ENTERPRISE".into(),
            billing_cycle_reset: None,
            breakdowns: vec![crate::acp::protocol::UsageBreakdown {
                display_name: "Credits".into(),
                used: 320.0,
                limit: None,
                percentage: None,
                overage_charges: None,
                currency: None,
            }],
        };
        let (body, over_limit) = format_usage_body(&report);
        assert!(!over_limit);
        assert!(body.contains("Credits: 320.00 used"));
        assert!(!body.contains('/'));
        assert!(!body.contains("Overage"));
    }

    #[test]
    fn format_usage_under_limit_no_warning() {
        let report = UsageReport {
            plan_name: "FREE".into(),
            billing_cycle_reset: None,
            breakdowns: vec![crate::acp::protocol::UsageBreakdown {
                display_name: "Credits".into(),
                used: 50.0,
                limit: Some(100.0),
                percentage: Some(50),
                overage_charges: Some(0.0),
                currency: Some("USD".into()),
            }],
        };
        let (body, over_limit) = format_usage_body(&report);
        assert!(!over_limit);
        assert!(body.contains("50%"));
        assert!(!body.contains("⚠️"));
        assert!(!body.contains("Overage"));
        // 50% → 5 of 10 bar slots filled.
        assert!(body.contains("█████░░░░░"));
    }

    // --- truncate_to_utf16_budget tests (#1185 /auth output relay) ---

    /// Body shorter than the budget is returned unchanged.
    #[test]
    fn truncate_utf16_short_body_unchanged() {
        assert_eq!(truncate_to_utf16_budget("hello", "", "", 2000), "hello");
    }

    /// prefix + suffix consume the budget; the body gets the remainder.
    #[test]
    fn truncate_utf16_respects_prefix_suffix_budget() {
        // limit 10, prefix "pre" (3) + suffix "su" (2) = 5 → 5 ASCII units left.
        assert_eq!(
            truncate_to_utf16_budget("abcdefghij", "pre", "su", 10),
            "abcde"
        );
    }

    /// A supplementary-plane scalar counts as TWO UTF-16 code units, not one.
    #[test]
    fn truncate_utf16_counts_surrogate_pairs_as_two_units() {
        // '🔐' (U+1F510) is one scalar but two UTF-16 units.
        // Budget 5 → two emoji (4 units) fit; a third (→6) does not.
        let out = truncate_to_utf16_budget("🔐🔐🔐", "", "", 5);
        assert_eq!(out, "🔐🔐");
        assert_eq!(out.encode_utf16().count(), 4);
    }

    /// A scalar is never split: a 2-unit emoji cannot fit a 1-unit budget.
    #[test]
    fn truncate_utf16_never_splits_a_scalar() {
        assert_eq!(truncate_to_utf16_budget("🔐rest", "", "", 1), "");
    }

    /// When affixes alone exceed the limit, the budget saturates to zero.
    #[test]
    fn truncate_utf16_zero_budget_when_affixes_exceed_limit() {
        assert_eq!(
            truncate_to_utf16_budget("anything", "longprefix", "longsuffix", 4),
            ""
        );
    }

    /// The assembled message (prefix + body + suffix) never exceeds the limit,
    /// even for output dense with multi-unit scalars — this is the regression
    /// guard for the original `chars().count()` (scalar) miscount.
    #[test]
    fn truncate_utf16_assembled_total_within_limit() {
        let prefix = "🔐 **Agent Authentication**\n```\n";
        let suffix = "\n```\nFollow the instructions above. Waiting for authorization...";
        let body = "https://example.com/device AB🔐CD\n".repeat(200);
        let out = truncate_to_utf16_budget(&body, prefix, suffix, 2000);
        let total = prefix.encode_utf16().count()
            + out.encode_utf16().count()
            + suffix.encode_utf16().count();
        assert!(total <= 2000, "assembled total {total} exceeds 2000");
    }

    // --- strip_ansi_codes tests ---

    #[test]
    fn strip_ansi_removes_color_codes() {
        let input = "\x1b[90mOpenAI\x1b[0m \x1b[94mhttps://auth.openai.com\x1b[0m";
        assert_eq!(strip_ansi_codes(input), "OpenAI https://auth.openai.com");
    }

    #[test]
    fn strip_ansi_passthrough_clean_text() {
        assert_eq!(strip_ansi_codes("no codes here"), "no codes here");
    }

    #[test]
    fn strip_ansi_removes_non_sgr_sequences() {
        let input = "\x1b[?25lhello\x1b[?25h \x1b(Bworld";
        assert_eq!(strip_ansi_codes(input), "hello world");
    }

    // --- ensure_url_separation tests ---

    #[test]
    fn url_separation_inserts_newline_when_glued() {
        assert_eq!(
            ensure_url_separation("accounthttps://auth.openai.com/codex/device"),
            "account\nhttps://auth.openai.com/codex/device"
        );
    }

    #[test]
    fn url_separation_preserves_existing_space() {
        assert_eq!(
            ensure_url_separation("account https://auth.openai.com"),
            "account https://auth.openai.com"
        );
    }

    #[test]
    fn url_separation_preserves_existing_newline() {
        assert_eq!(
            ensure_url_separation("account\nhttps://auth.openai.com"),
            "account\nhttps://auth.openai.com"
        );
    }

    #[test]
    fn url_separation_handles_http() {
        assert_eq!(
            ensure_url_separation("clickhttp://example.com"),
            "click\nhttp://example.com"
        );
    }

    // --- resolve_mentions tests ---

    /// Bot's own <@UID> mention is stripped from the prompt.
    #[test]
    fn resolve_mentions_strips_bot_mention() {
        let bot_id = UserId::new(111);
        let result = resolve_mentions("hello <@111> world", bot_id, &HashSet::new());
        assert_eq!(result, "hello  world");
    }

    /// Bot's own legacy <@!UID> mention is also stripped.
    #[test]
    fn resolve_mentions_strips_bot_mention_legacy() {
        let bot_id = UserId::new(111);
        let result = resolve_mentions("hello <@!111> world", bot_id, &HashSet::new());
        assert_eq!(result, "hello  world");
    }

    /// Other users' <@UID> mentions are preserved so the LLM can mention them back.
    #[test]
    fn resolve_mentions_preserves_other_user_mentions() {
        let bot_id = UserId::new(111);
        let result = resolve_mentions("<@111> say hi to <@222>", bot_id, &HashSet::new());
        assert_eq!(result, "say hi to <@222>");
    }

    /// Role mentions <@&UID> are replaced with @(role) placeholder.
    #[test]
    fn resolve_mentions_replaces_role_mentions() {
        let bot_id = UserId::new(111);
        let result = resolve_mentions("hello <@&999>", bot_id, &HashSet::new());
        assert_eq!(result, "hello @(role)");
    }

    /// Message containing only the bot mention results in empty string.
    #[test]
    fn resolve_mentions_empty_after_strip() {
        let bot_id = UserId::new(111);
        let result = resolve_mentions("<@111>", bot_id, &HashSet::new());
        assert_eq!(result, "");
    }

    /// Allowed role mentions are stripped from prompt (not replaced with @(role)).
    #[test]
    fn resolve_mentions_strips_allowed_role() {
        let bot_id = UserId::new(111);
        let roles: HashSet<u64> = [999].into_iter().collect();
        let result = resolve_mentions("hello <@&999> world", bot_id, &roles);
        assert_eq!(result, "hello  world");
    }

    /// Non-allowed role mentions are still replaced with @(role).
    #[test]
    fn resolve_mentions_keeps_other_roles_as_placeholder() {
        let bot_id = UserId::new(111);
        let roles: HashSet<u64> = [999].into_iter().collect();
        let result = resolve_mentions("<@&999> check <@&888>", bot_id, &roles);
        assert_eq!(result, "check @(role)");
    }

    #[test]
    fn video_attachment_block_includes_actionable_metadata() {
        let block = video_attachment_block(
            "demo.mp4",
            Some("video/mp4"),
            12345,
            "https://cdn.discordapp.com/attachments/demo.mp4",
        );

        let ContentBlock::Text { text } = block else {
            panic!("video attachments must be forwarded as text metadata");
        };

        assert!(text.contains("[Video attachment]"));
        assert!(text.contains("filename: demo.mp4"));
        assert!(text.contains("content_type: video/mp4"));
        assert!(text.contains("size_bytes: 12345"));
        assert!(text.contains("url: https://cdn.discordapp.com/attachments/demo.mp4"));
    }

    #[test]
    fn epub_attachment_block_includes_preview_metadata() {
        let block = epub_attachment_block(
            "book.epub",
            Some("application/epub+zip"),
            54321,
            "https://cdn.discordapp.com/attachments/123/456/book.epub",
        );

        let ContentBlock::Text { text } = block else {
            panic!("EPUB attachments must be forwarded as text metadata");
        };

        assert!(text.contains("[EPUB attachment]"));
        assert!(text.contains("filename: book.epub"));
        assert!(text.contains("content_type: application/epub+zip"));
        assert!(text.contains("size_bytes: 54321"));
        assert!(text.contains("reading_list_epub_preview"));
    }

    #[test]
    fn image_attachment_block_includes_url_and_metadata() {
        // Simulates the format string used in the image attachment handler.
        let filename = "screenshot.png";
        let content_type = Some("image/png");
        let size: u32 = 142048;
        let url = "https://cdn.discordapp.com/attachments/123/456/screenshot.png";

        let text = format!(
            "[Image attachment]\nfilename: {}\ncontent_type: {}\nsize_bytes: {}\nurl: {} (expires ~24h)",
            filename,
            content_type.unwrap_or("unknown"),
            size,
            url,
        );

        assert!(text.contains("[Image attachment]"));
        assert!(text.contains("filename: screenshot.png"));
        assert!(text.contains("content_type: image/png"));
        assert!(text.contains("size_bytes: 142048"));
        assert!(text.contains("url: https://cdn.discordapp.com/attachments/123/456/screenshot.png"));
        assert!(text.contains("(expires ~24h)"));
    }

    #[test]
    fn image_attachment_block_missing_content_type_falls_back() {
        let content_type: Option<&str> = None;
        let text = format!(
            "[Image attachment]\nfilename: {}\ncontent_type: {}\nsize_bytes: {}\nurl: {} (expires ~24h)",
            "photo.jpg",
            content_type.unwrap_or("unknown"),
            99999,
            "https://cdn.discordapp.com/attachments/1/2/photo.jpg",
        );

        assert!(text.contains("content_type: unknown"));
    }

    // --- thread-race error detection ---

    /// Detects the Discord error code for "thread already exists" (160004).
    #[test]
    fn is_thread_already_exists_matches_code() {
        let err = anyhow::Error::msg(
            r#"HTTP error: {"code": 160004, "message": "A thread has already been created for this message."}"#,
        );
        assert!(is_thread_already_exists_error(&err));
    }

    /// Detects the human-readable form of the error in case serenity renders
    /// it without the numeric code.
    #[test]
    fn is_thread_already_exists_matches_message() {
        let err = anyhow::anyhow!("A thread has already been created for this message.");
        assert!(is_thread_already_exists_error(&err));
    }

    /// Unrelated errors do not match — we don't want the fallback path
    /// swallowing real failures like permission denied.
    #[test]
    fn is_thread_already_exists_ignores_other_errors() {
        let err = anyhow::anyhow!("Missing Permissions");
        assert!(!is_thread_already_exists_error(&err));
        let err = anyhow::anyhow!("rate limit exceeded");
        assert!(!is_thread_already_exists_error(&err));
    }

    // --- thread export helpers ---

    #[test]
    fn sanitize_filename_component_keeps_safe_ascii() {
        assert_eq!(
            sanitize_filename_component("release notes_v2"),
            "release-notes_v2"
        );
    }

    #[test]
    fn sanitize_filename_component_falls_back_for_empty_result() {
        let result = sanitize_filename_component("///...");
        // Fallback is a YYYYMMDD date string
        assert_eq!(result.len(), 8);
        assert!(result.chars().all(|c| c.is_ascii_digit()));
    }

    // --- assemble_export ---
    // Split out from format_thread_export so we can test the truncation
    // boundary without constructing serenity::model::channel::Message values.

    #[test]
    fn assemble_export_empty_entries_returns_header_only() {
        let (out, written, truncated) = assemble_export("HDR\n", &[], 1024);
        assert_eq!(out, "HDR\n");
        assert_eq!(written, 0);
        assert!(!truncated);
    }

    #[test]
    fn assemble_export_single_oversized_entry_writes_zero_and_marks_truncated() {
        let entries = vec!["x".repeat(200)];
        let (out, written, truncated) = assemble_export("h\n", &entries, 50);
        assert_eq!(written, 0);
        assert!(truncated);
        // Footer needs ~56 bytes; max_bytes 50 leaves ≤48 of room, so it is
        // intentionally omitted (it can't be appended without exceeding the
        // limit). The header is still present.
        assert!(out.starts_with("h\n"));
        assert!(!out.contains("xx"));
    }

    #[test]
    fn assemble_export_entry_at_exact_boundary_is_included() {
        // header(2) + entry(3) == max_bytes(5); the strict-greater check
        // keeps the entry in.
        let (out, written, truncated) = assemble_export("h\n", &["abc".to_string()], 5);
        assert_eq!(written, 1);
        assert!(!truncated);
        assert_eq!(out, "h\nabc");
    }

    #[test]
    fn assemble_export_entry_one_byte_over_boundary_is_excluded() {
        // header(2) + entry(4) == 6 > max_bytes(5); entry is dropped.
        let (out, written, truncated) = assemble_export("h\n", &["abcd".to_string()], 5);
        assert_eq!(written, 0);
        assert!(truncated);
        assert!(out.starts_with("h\n"));
        assert!(!out.contains("abcd"));
    }

    #[test]
    fn assemble_export_appends_footer_when_room_remains() {
        // First two short entries fit; the long third entry would overflow,
        // and the remaining headroom is enough for the truncation footer.
        let entries = vec!["a\n".to_string(), "b\n".to_string(), "c".repeat(500)];
        let (out, written, truncated) = assemble_export("h\n", &entries, 200);
        assert_eq!(written, 2);
        assert!(truncated);
        assert!(out.contains("[Export truncated"));
    }

    // --- snowflake conversion ---

    #[test]
    fn timestamp_ms_to_snowflake_known_value() {
        // 2026-05-10 00:00:00 UTC = 1778572800000 ms since Unix epoch
        // Discord ms = 1778572800000 - 1420070400000 = 358502400000
        // Snowflake = 358502400000 << 22 = 1503238553600000000 (approx)
        let ts_ms: u64 = 1_778_572_800_000;
        let snowflake = timestamp_ms_to_snowflake(ts_ms);
        // Verify round-trip: extract timestamp back from snowflake
        let extracted_ms = (snowflake.get() >> 22) + DISCORD_EPOCH_MS;
        assert_eq!(extracted_ms, ts_ms);
    }

    #[test]
    fn timestamp_ms_to_snowflake_at_discord_epoch_is_one() {
        // At exactly the Discord epoch, discord_ms=0, shifted=0, clamped to 1
        let snowflake = timestamp_ms_to_snowflake(DISCORD_EPOCH_MS);
        assert_eq!(snowflake.get(), 1);
    }

    #[test]
    fn timestamp_ms_to_snowflake_before_epoch_saturates() {
        // Timestamp before Discord epoch should saturate to 1
        let snowflake = timestamp_ms_to_snowflake(1_000_000_000_000);
        assert_eq!(snowflake.get(), 1);
    }

    // --- ExportFilter cap logic ---

    #[test]
    fn export_filter_default_cap_is_100() {
        // Default (no params) uses Limit(100)
        let filter = ExportFilter::Limit(100);
        let cap = match &filter {
            ExportFilter::Limit(n) => *n,
            _ => THREAD_EXPORT_MESSAGE_LIMIT,
        };
        assert_eq!(cap, 100);
    }

    #[test]
    fn export_filter_all_cap_is_5000() {
        let filter = ExportFilter::All;
        let cap = match &filter {
            ExportFilter::Limit(n) => *n,
            _ => THREAD_EXPORT_MESSAGE_LIMIT,
        };
        assert_eq!(cap, THREAD_EXPORT_MESSAGE_LIMIT);
        assert_eq!(cap, 5000);
    }

    #[test]
    fn export_filter_limit_uses_custom_cap() {
        let filter = ExportFilter::Limit(250);
        let cap = match &filter {
            ExportFilter::Limit(n) => *n,
            _ => THREAD_EXPORT_MESSAGE_LIMIT,
        };
        assert_eq!(cap, 250);
    }

    #[test]
    fn export_filter_after_uses_global_cap() {
        let filter = ExportFilter::After(MessageId::new(123456789));
        let cap = match &filter {
            ExportFilter::Limit(n) => *n,
            _ => THREAD_EXPORT_MESSAGE_LIMIT,
        };
        assert_eq!(cap, THREAD_EXPORT_MESSAGE_LIMIT);
    }

    // --- should_process_user_message tests (GIVEN/WHEN/THEN) ---
    // Tests the multibot-mentions gating logic extracted from EventHandler::message.
    // The bug in #481 was that other bots' messages were filtered by bot gating
    // before multibot detection could run, so the bot never learned the thread
    // was multi-bot and responded without @mention.

    /// GIVEN: multibot-mentions mode, single-bot thread, bot is involved
    /// WHEN:  human sends message without @mention
    /// THEN:  bot responds (natural conversation)
    #[test]
    fn multibot_mentions_single_bot_thread_no_mention() {
        assert!(should_process_user_message(
            AllowUsers::MultibotMentions,
            false, // is_mentioned
            true,  // in_thread
            true,  // involved
            false, // other_bot_present
        ));
    }

    /// GIVEN: multibot-mentions mode, multi-bot thread (other bot has posted)
    /// WHEN:  human sends message without @mention
    /// THEN:  bot does NOT respond (requires @mention in multi-bot thread)
    /// This is the exact scenario from bug #481.
    #[test]
    fn multibot_mentions_multi_bot_thread_no_mention() {
        assert!(!should_process_user_message(
            AllowUsers::MultibotMentions,
            false, // is_mentioned
            true,  // in_thread
            true,  // involved
            true,  // other_bot_present ← another bot posted
        ));
    }

    /// GIVEN: multibot-mentions mode, multi-bot thread
    /// WHEN:  human sends message WITH @mention
    /// THEN:  bot responds (explicit @mention always works)
    #[test]
    fn multibot_mentions_multi_bot_thread_with_mention() {
        assert!(should_process_user_message(
            AllowUsers::MultibotMentions,
            true, // is_mentioned
            true, // in_thread
            true, // involved
            true, // other_bot_present
        ));
    }

    /// GIVEN: multibot-mentions mode, not in a thread (main channel)
    /// WHEN:  human sends message without @mention
    /// THEN:  bot does NOT respond (main channel always requires @mention)
    #[test]
    fn multibot_mentions_main_channel_no_mention() {
        assert!(!should_process_user_message(
            AllowUsers::MultibotMentions,
            false, // is_mentioned
            false, // in_thread (main channel)
            false, // involved
            false, // other_bot_present
        ));
    }

    /// GIVEN: multibot-mentions mode, in thread but bot is NOT involved
    /// WHEN:  human sends message without @mention
    /// THEN:  bot does NOT respond (not participating in this thread)
    #[test]
    fn multibot_mentions_not_involved() {
        assert!(!should_process_user_message(
            AllowUsers::MultibotMentions,
            false, // is_mentioned
            true,  // in_thread
            false, // involved ← bot hasn't posted here
            false, // other_bot_present
        ));
    }

    /// GIVEN: involved mode, multi-bot thread
    /// WHEN:  human sends message without @mention
    /// THEN:  bot responds (involved mode ignores multi-bot status)
    #[test]
    fn involved_mode_ignores_multibot() {
        assert!(should_process_user_message(
            AllowUsers::Involved,
            false, // is_mentioned
            true,  // in_thread
            true,  // involved
            true,  // other_bot_present ← ignored in involved mode
        ));
    }

    /// GIVEN: mentions mode
    /// WHEN:  human sends message without @mention (even in own thread)
    /// THEN:  bot does NOT respond (always requires @mention)
    #[test]
    fn mentions_mode_always_requires_mention() {
        assert!(!should_process_user_message(
            AllowUsers::Mentions,
            false, // is_mentioned
            true,  // in_thread
            true,  // involved
            false, // other_bot_present
        ));
    }

    /// After soft limit fires once (n==20), subsequent bot messages still return
    /// SoftLimit but with n>20. The caller warns only when n==max (exact hit),
    /// preventing warning messages from ping-ponging between bots.
    #[test]
    fn soft_limit_warn_once_semantics() {
        let mut t = BotTurnTracker::new(20);
        for _ in 0..19 {
            assert_eq!(t.on_bot_message("t1"), TurnResult::Ok);
        }
        // n==20: exact hit — caller should send warning
        assert_eq!(t.on_bot_message("t1"), TurnResult::SoftLimit(20));
        // n==21: past limit — caller should silently return (no warning)
        assert_eq!(t.on_bot_message("t1"), TurnResult::Throttled);
        // n==22: still past — still silent
        assert_eq!(t.on_bot_message("t1"), TurnResult::Throttled);
    }

    /// Hard limit also carries count for warn-once semantics.
    #[test]
    fn hard_limit_warn_once_semantics() {
        let mut t = BotTurnTracker::new(HARD_BOT_TURN_LIMIT + 1); // soft > hard so hard fires first
        for _ in 0..HARD_BOT_TURN_LIMIT - 1 {
            assert_eq!(t.on_bot_message("t1"), TurnResult::Ok);
        }
        // Exact hit — warn
        assert_eq!(t.on_bot_message("t1"), TurnResult::HardLimit);
        // Past — silent
        assert_eq!(t.on_bot_message("t1"), TurnResult::Stopped);
    }

    /// Regression test for #497: system messages (thread created, pin, etc.)
    /// should NOT reset the bot turn counter. The filtering happens at the
    /// call site (MessageType check); this verifies the counter stays put
    /// when on_human_message is never called.
    #[test]
    fn system_message_does_not_reset_counter() {
        let mut t = BotTurnTracker::new(3);
        assert_eq!(t.on_bot_message("t1"), TurnResult::Ok);
        assert_eq!(t.on_bot_message("t1"), TurnResult::Ok);
        // No on_human_message (system message filtered out at call site)
        assert_eq!(t.on_bot_message("t1"), TurnResult::SoftLimit(3));
    }

    // --- build_sender_context tests (regression for #581 → #584) ---
    // PR #583 fixed SenderContext to use parent channel_id when in a thread.
    // These tests verify the pure function extracted from EventHandler::message.

    /// In-thread message: channel_id = parent, thread_id = thread channel ID.
    #[test]
    fn build_sender_context_in_thread() {
        let ctx = build_sender_context(
            "user1",
            "alice",
            "Alice",
            "thread_ch",
            Some("parent_ch"),
            false,
            "2026-05-01T00:00:00Z",
            "msg123",
            "bot99",
        );
        assert_eq!(ctx.channel_id, "parent_ch");
        assert_eq!(ctx.thread_id, Some("thread_ch".to_string()));
        assert_eq!(ctx.channel, "discord");
        assert_eq!(ctx.sender_id, "user1");
        assert!(!ctx.is_bot);
        assert_eq!(ctx.receiver_id, Some("bot99".to_string()));
        assert!(ctx
            .output_instructions
            .as_ref()
            .is_some_and(|items| items.iter().any(|item| item.contains("[[attach:"))));
    }

    /// Non-thread message: channel_id = message channel, thread_id = None.
    #[test]
    fn build_sender_context_not_in_thread() {
        let ctx = build_sender_context(
            "user1",
            "alice",
            "Alice",
            "main_ch",
            None,
            false,
            "2026-05-01T00:00:00Z",
            "msg456",
            "bot99",
        );
        assert_eq!(ctx.channel_id, "main_ch");
        assert_eq!(ctx.thread_id, None);
    }

    /// Bot sender: is_bot flag propagated correctly.
    #[test]
    fn build_sender_context_bot_sender() {
        let ctx = build_sender_context(
            "bot1",
            "mybot",
            "MyBot",
            "ch",
            Some("parent"),
            true,
            "2026-05-01T00:00:00Z",
            "msg789",
            "bot99",
        );
        assert!(ctx.is_bot);
        assert_eq!(ctx.channel_id, "parent");
        assert_eq!(ctx.thread_id, Some("ch".to_string()));
    }

    // --- detect_thread tests (regression for #506 → #518 → #519) ---
    // PR #506 used parent_id.is_some() to detect threads, but category text
    // channels also have parent_id (pointing to the category). This caused
    // the bot to skip thread creation for normal channels inside categories.
    //
    // detect_thread() uses thread_metadata.is_some() — the canonical check
    // per Discord API docs. Table-driven to cover all channel scenarios.

    const BOT: u64 = 1000;
    const OTHER: u64 = 2000;
    const PARENT_CH: u64 = 100;
    const CATEGORY: u64 = 200;

    /// Helper: build an allowed_channels set from a slice.
    fn allowed(ids: &[u64]) -> HashSet<u64> {
        ids.iter().copied().collect()
    }

    /// Table-driven: each row is a realistic Discord channel scenario.
    #[test]
    fn detect_thread_table() {
        struct Case {
            name: &'static str,
            has_thread_metadata: bool,
            parent_id: Option<u64>,
            owner_id: Option<u64>,
            bot_id: u64,
            allowed_channels: HashSet<u64>,
            allow_all: bool,
            in_allowed: bool,
            expect: (bool, Option<bool>), // (in_thread, bot_owns)
        }

        let cases = vec![
            // --- Non-thread channels: thread_metadata = None ---
            Case {
                name: "text channel under category (regression #506)",
                has_thread_metadata: false,
                parent_id: Some(CATEGORY), // points to category, NOT a thread
                owner_id: None,
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: false,
                in_allowed: true,
                expect: (false, None),
            },
            Case {
                name: "top-level text channel (no category)",
                has_thread_metadata: false,
                parent_id: None,
                owner_id: None,
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: false,
                in_allowed: true,
                expect: (false, None),
            },
            Case {
                name: "voice channel under category",
                has_thread_metadata: false,
                parent_id: Some(CATEGORY),
                owner_id: None,
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: false,
                in_allowed: false,
                expect: (false, None),
            },
            // --- Thread channels: thread_metadata = Some ---
            Case {
                name: "public thread, parent in allowlist, bot owns",
                has_thread_metadata: true,
                parent_id: Some(PARENT_CH),
                owner_id: Some(BOT),
                bot_id: BOT,
                allowed_channels: allowed(&[PARENT_CH]),
                allow_all: false,
                in_allowed: false,
                expect: (true, Some(true)),
            },
            Case {
                name: "public thread, parent in allowlist, other user owns",
                has_thread_metadata: true,
                parent_id: Some(PARENT_CH),
                owner_id: Some(OTHER),
                bot_id: BOT,
                allowed_channels: allowed(&[PARENT_CH]),
                allow_all: false,
                in_allowed: false,
                expect: (true, Some(false)),
            },
            Case {
                name: "thread, parent NOT in allowlist, not allow_all",
                has_thread_metadata: true,
                parent_id: Some(PARENT_CH),
                owner_id: Some(BOT),
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: false,
                in_allowed: false,
                expect: (false, Some(true)),
            },
            Case {
                name: "thread, allow_all_channels = true",
                has_thread_metadata: true,
                parent_id: Some(PARENT_CH),
                owner_id: Some(OTHER),
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: true,
                in_allowed: false,
                expect: (true, Some(false)),
            },
            Case {
                name: "thread, in_allowed_channel = true (parent is the allowed channel)",
                has_thread_metadata: true,
                parent_id: Some(PARENT_CH),
                owner_id: None,
                bot_id: BOT,
                allowed_channels: allowed(&[]),
                allow_all: false,
                in_allowed: true,
                expect: (true, Some(false)),
            },
            // --- Defensive: partial data ---
            Case {
                name: "thread with parent_id = None (defensive, partial API data)",
                has_thread_metadata: true,
                parent_id: None,
                owner_id: Some(BOT),
                bot_id: BOT,
                allowed_channels: allowed(&[PARENT_CH]),
                allow_all: false,
                in_allowed: false,
                expect: (false, Some(true)), // can't verify parent → not allowed, but bot still owns
            },
        ];

        for c in &cases {
            let result = detect_thread(
                c.has_thread_metadata,
                c.parent_id,
                c.owner_id,
                c.bot_id,
                &c.allowed_channels,
                c.allow_all,
                c.in_allowed,
            );
            assert_eq!(result, c.expect, "FAILED: {}", c.name);
        }
    }

    // --- WarnAndStop regression test (#633) ---
    // The WarnAndStop path now delegates to detect_thread(). This test pins
    // the exact scenario from #633: a category child channel whose category
    // ID is in another bot's allowed_channels must NOT be treated as allowed.
    #[test]
    fn detect_thread_rejects_category_child_in_warn_and_stop() {
        let category_id: u64 = 200;
        let allowed = HashSet::from([category_id]);
        // Category child: has parent_id (the category) but NO thread_metadata.
        let (in_thread, _) =
            detect_thread(false, Some(category_id), None, 1000, &allowed, false, false);
        assert!(
            !in_thread,
            "category child must not match allowed_channels via parent_id"
        );
    }

    // --- Per-thread streaming tests (#534) ---
    // Streaming ON by default, OFF when another bot is detected in the thread.

    /// Single bot thread: streaming enabled.
    #[test]
    fn discord_streams_when_no_other_bot() {
        let adapter = super::DiscordAdapter::new(Arc::new(super::Http::new("")));
        assert!(adapter.use_streaming(false));
    }

    /// Multi-bot thread: send-once to avoid edit interference.
    #[test]
    fn discord_no_stream_when_other_bot_present() {
        let adapter = super::DiscordAdapter::new(Arc::new(super::Http::new("")));
        assert!(!adapter.use_streaming(true));
    }

    // --- resolve_channel tests ---

    #[test]
    fn resolve_channel_uses_channel_id_when_no_thread() {
        let ch = ChannelRef {
            platform: "discord".into(),
            channel_id: "111".into(),
            thread_id: None,
            parent_id: None,
            origin_event_id: None,
        };
        assert_eq!(DiscordAdapter::resolve_channel(&ch), "111");
    }

    #[test]
    fn resolve_channel_prefers_thread_id_when_set() {
        let ch = ChannelRef {
            platform: "discord".into(),
            channel_id: "111".into(),
            thread_id: Some("222".into()),
            parent_id: None,
            origin_event_id: None,
        };
        assert_eq!(DiscordAdapter::resolve_channel(&ch), "222");
    }

    // --- is_denied_user tests (regression for #604) ---

    /// Human not in allowlist → denied.
    #[test]
    fn denied_user_human_not_in_allowlist() {
        let allowed = HashSet::from([100]);
        assert!(is_denied_user(false, false, &allowed, 999));
    }

    /// Human in allowlist → allowed.
    #[test]
    fn denied_user_human_in_allowlist() {
        let allowed = HashSet::from([100]);
        assert!(!is_denied_user(false, false, &allowed, 100));
    }

    /// Bot not in allowlist → allowed (bots skip user gate). This is the #604 fix.
    #[test]
    fn denied_user_bot_skips_allowlist() {
        let allowed = HashSet::from([100]);
        assert!(!is_denied_user(true, false, &allowed, 999));
    }

    #[test]
    fn l3_gate_skips_bots_admits_humans() {
        // Regression guard (#1270 F1): the shared L3 identity gate must NOT run
        // for bots — mirrors is_denied_user's !is_bot bypass. Otherwise trusted /
        // mode-admitted bots would be denied when allow_all_users=false.
        assert!(!l3_gate_applies(true)); // bot → gate skipped
        assert!(l3_gate_applies(false)); // human → gate applies
    }

    // --- Trusted bot mention bypass tests ---
    // A trusted bot @mentioning this bot bypasses allow_bot_messages mode,
    // treating the mention the same as a human @mention.

    /// GIVEN: trusted bot @mentions this bot
    /// THEN:  bypass is granted (treated as human mention)
    #[test]
    fn trusted_bot_mention_bypasses_gate() {
        let trusted = HashSet::from([42]);
        assert!(is_trusted_bot_mention(true, &trusted, 42));
    }

    /// GIVEN: untrusted bot @mentions this bot
    /// THEN:  no bypass (normal bot gating applies)
    #[test]
    fn untrusted_bot_mention_no_bypass() {
        let trusted = HashSet::from([42]);
        assert!(!is_trusted_bot_mention(true, &trusted, 99));
    }

    /// GIVEN: trusted bot sends message WITHOUT @mention
    /// THEN:  no bypass (must explicitly @mention)
    #[test]
    fn trusted_bot_no_mention_no_bypass() {
        let trusted = HashSet::from([42]);
        assert!(!is_trusted_bot_mention(false, &trusted, 42));
    }

    /// GIVEN: empty trusted_bot_ids (feature not configured)
    /// THEN:  no bypass regardless of mention
    #[test]
    fn empty_trusted_ids_no_bypass() {
        let trusted: HashSet<u64> = HashSet::new();
        assert!(!is_trusted_bot_mention(true, &trusted, 42));
    }

    // --- Trusted bot admission integration tests ---
    // These test the full bot gating decision path: allow_bot_messages mode +
    // trusted_bot_ids + trusted mention bypass, mirroring the actual logic in
    // EventHandler::message.

    /// Simulates the bot admission decision from EventHandler::message.
    /// Returns `true` if the bot message would be processed (not dropped).
    fn should_admit_bot_message(
        allow_bot_messages: AllowBots,
        is_mentioned: bool,
        trusted_bot_ids: &HashSet<u64>,
        author_id: u64,
    ) -> bool {
        let trusted_mention =
            is_mentioned && !trusted_bot_ids.is_empty() && trusted_bot_ids.contains(&author_id);

        if !trusted_mention {
            match allow_bot_messages {
                AllowBots::Off => return false,
                AllowBots::Mentions => {
                    if !is_mentioned {
                        return false;
                    }
                }
                AllowBots::All => {} // would check consecutive cap, skip for unit test
            }

            if !trusted_bot_ids.is_empty() && !trusted_bot_ids.contains(&author_id) {
                return false;
            }
        }
        true
    }

    /// GIVEN: allow_bot_messages=Off, trusted bot @mentions this bot
    /// THEN:  admitted (trusted mention overrides Off mode)
    #[test]
    fn bot_admission_trusted_mention_overrides_off() {
        let trusted = HashSet::from([42]);
        assert!(should_admit_bot_message(AllowBots::Off, true, &trusted, 42));
    }

    /// GIVEN: allow_bot_messages=Off, untrusted bot @mentions this bot
    /// THEN:  rejected (Off mode blocks)
    #[test]
    fn bot_admission_untrusted_mention_blocked_by_off() {
        let trusted = HashSet::from([42]);
        assert!(!should_admit_bot_message(
            AllowBots::Off,
            true,
            &trusted,
            99
        ));
    }

    /// GIVEN: allow_bot_messages=Off, trusted bot without @mention
    /// THEN:  rejected (no mention = no bypass)
    #[test]
    fn bot_admission_trusted_no_mention_blocked_by_off() {
        let trusted = HashSet::from([42]);
        assert!(!should_admit_bot_message(
            AllowBots::Off,
            false,
            &trusted,
            42
        ));
    }

    /// GIVEN: allow_bot_messages=Off, empty trusted_bot_ids, bot @mentions
    /// THEN:  rejected (feature not configured)
    #[test]
    fn bot_admission_empty_trusted_ids_off_mode() {
        let trusted: HashSet<u64> = HashSet::new();
        assert!(!should_admit_bot_message(
            AllowBots::Off,
            true,
            &trusted,
            42
        ));
    }

    /// GIVEN: allow_bot_messages=Mentions, trusted bot @mentions
    /// THEN:  admitted (would pass anyway, but bypass also works)
    #[test]
    fn bot_admission_mentions_mode_trusted_mention() {
        let trusted = HashSet::from([42]);
        assert!(should_admit_bot_message(
            AllowBots::Mentions,
            true,
            &trusted,
            42
        ));
    }

    /// GIVEN: allow_bot_messages=All, untrusted bot (not in trusted_bot_ids)
    /// THEN:  rejected by trusted_bot_ids filter
    #[test]
    fn bot_admission_all_mode_untrusted_bot_rejected() {
        let trusted = HashSet::from([42]);
        assert!(!should_admit_bot_message(
            AllowBots::All,
            false,
            &trusted,
            99
        ));
    }

    // --- DM gating tests (#656) ---
    // DMs are gated by `allow_dm` config. When allowed, DMs bypass
    // `allowed_channels` and treat the message as implicit @mention.

    /// GIVEN: allow_dm = true, user NOT in allowed_users
    /// WHEN:  user sends a DM
    /// THEN:  user is denied (allowed_users still enforced in DMs)
    #[test]
    fn dm_denied_user_still_enforced() {
        let allowed = HashSet::from([100]);
        // A DM bypasses the channel allowlist, but the user gate still applies.
        assert!(is_denied_user(false, false, &allowed, 999));
    }

    /// GIVEN: allow_dm = true, user in allowed_users
    /// WHEN:  user sends a DM
    /// THEN:  user is allowed
    #[test]
    fn dm_allowed_user_passes() {
        let allowed = HashSet::from([100]);
        assert!(!is_denied_user(false, false, &allowed, 100));
    }

    /// DMs are treated as implicit @mention — should_process_user_message
    /// is never called for DMs (the `!is_dm` guard skips it).
    /// This test verifies the Involved mode would reject a non-thread,
    /// non-mentioned message — confirming DMs MUST bypass this check.
    #[test]
    fn dm_must_bypass_user_message_gating() {
        // Without the `!is_dm` bypass, a DM would be rejected by Involved mode
        // because is_mentioned=false and in_thread=false.
        assert!(!should_process_user_message(
            AllowUsers::Involved,
            false, // is_mentioned (DMs don't have @mention)
            false, // in_thread (DMs are not threads)
            false, // involved
            false, // other_bot_present
        ));
    }

    // --- Thread creation skip tests (regression for #656 DM bug) ---
    // Pins the invariant: DMs must never call get_or_create_thread().
    // Discord DM channels do not support thread creation.

    /// GIVEN: is_dm = true, not in a thread
    /// THEN:  skip thread creation (use DM channel directly)
    #[test]
    fn dm_skips_thread_creation() {
        assert!(should_skip_thread_creation(false, true));
    }

    /// GIVEN: already in a thread, not a DM
    /// THEN:  skip thread creation (reuse existing thread)
    #[test]
    fn existing_thread_skips_thread_creation() {
        assert!(should_skip_thread_creation(true, false));
    }

    /// GIVEN: not in a thread, not a DM (normal channel message)
    /// THEN:  do NOT skip — create a new thread
    #[test]
    fn normal_channel_creates_thread() {
        assert!(!should_skip_thread_creation(false, false));
    }

    // --- WarnAndStop dedup tests (#530) ---

    #[test]
    fn dedup_detects_existing_bot_warning() {
        let msg = format!(
            "{} (20/20). A human must reply.",
            BOT_TURN_LIMIT_WARNING_PREFIX
        );
        assert!(turn_limit_warning_present(&[(true, &msg)]));
    }

    #[test]
    fn dedup_ignores_human_warning_text() {
        let msg = format!(
            "{} (20/20). A human must reply.",
            BOT_TURN_LIMIT_WARNING_PREFIX
        );
        assert!(!turn_limit_warning_present(&[(false, &msg)]));
    }

    #[test]
    fn dedup_returns_false_when_no_warning() {
        assert!(!turn_limit_warning_present(&[
            (true, "hello"),
            (false, "world")
        ]));
    }

    #[test]
    fn dedup_returns_false_for_empty_messages() {
        assert!(!turn_limit_warning_present(&[]));
    }

    // --- should_process_reaction tests ---
    // Pins the reaction gating logic to prevent regressions (F1/F2/F3 review cycle).

    /// GIVEN: Mentions mode (reactions cannot @mention)
    /// THEN:  always rejected
    #[test]
    fn reaction_mentions_mode_always_rejected() {
        assert!(!should_process_reaction(
            AllowUsers::Mentions,
            true,
            true,
            false,
            false,
        ));
    }

    /// GIVEN: Involved mode, non-thread channel
    /// THEN:  rejected (participation check never runs for non-threads)
    #[test]
    fn reaction_involved_non_thread_rejected() {
        assert!(!should_process_reaction(
            AllowUsers::Involved,
            false, // is_thread
            false, // bot_involved (irrelevant for non-thread)
            false,
            false,
        ));
    }

    /// GIVEN: Involved mode, thread, bot NOT involved
    /// THEN:  rejected
    #[test]
    fn reaction_involved_thread_not_participated_rejected() {
        assert!(!should_process_reaction(
            AllowUsers::Involved,
            true,  // is_thread
            false, // bot_involved
            false,
            false,
        ));
    }

    /// GIVEN: Involved mode, thread, bot IS involved
    /// THEN:  accepted
    #[test]
    fn reaction_involved_thread_participated_accepted() {
        assert!(should_process_reaction(
            AllowUsers::Involved,
            true, // is_thread
            true, // bot_involved
            false,
            false,
        ));
    }

    /// GIVEN: MultibotMentions mode, single-bot thread, bot involved
    /// THEN:  accepted (no multibot contention)
    #[test]
    fn reaction_multibot_single_bot_thread_accepted() {
        assert!(should_process_reaction(
            AllowUsers::MultibotMentions,
            true,  // is_thread
            true,  // bot_involved
            false, // other_bot_present
            false, // targets_this_bot (irrelevant when no other bot)
        ));
    }

    /// GIVEN: MultibotMentions mode, multi-bot thread, reaction targets THIS bot's message
    /// THEN:  accepted
    #[test]
    fn reaction_multibot_targets_this_bot_accepted() {
        assert!(should_process_reaction(
            AllowUsers::MultibotMentions,
            true, // is_thread
            true, // bot_involved
            true, // other_bot_present
            true, // targets_this_bot
        ));
    }

    /// GIVEN: MultibotMentions mode, multi-bot thread, reaction targets OTHER bot's message
    /// THEN:  rejected
    #[test]
    fn reaction_multibot_targets_other_bot_rejected() {
        assert!(!should_process_reaction(
            AllowUsers::MultibotMentions,
            true,  // is_thread
            true,  // bot_involved
            true,  // other_bot_present
            false, // targets_this_bot
        ));
    }

    /// GIVEN: MultibotMentions mode, non-thread channel
    /// THEN:  rejected
    #[test]
    fn reaction_multibot_non_thread_rejected() {
        assert!(!should_process_reaction(
            AllowUsers::MultibotMentions,
            false, // is_thread
            false,
            false,
            false,
        ));
    }

    #[test]
    fn audiobook_activity_component_matches_button_and_select() {
        assert!(is_audiobook_activity_component(
            "oab_audiobook_activity:2737e288240f.d34a4f844fe1cdf8d413b235"
        ));
        assert!(is_audiobook_activity_component(
            "oab_audiobook_activity_select"
        ));
        assert!(is_audiobook_activity_component(
            "oab_audiobook_activity_select:mahouka-highschool"
        ));
        assert!(!is_audiobook_activity_component("oab_project:refresh"));
    }

    #[test]
    fn audiobook_activity_token_extracts_from_button_or_string_select() {
        let button_token = extract_audiobook_activity_token(
            "oab_audiobook_activity:2737e288240f.d34a4f844fe1cdf8d413b235",
            &ComponentInteractionDataKind::Button,
        );
        assert_eq!(button_token, "2737e288240f.d34a4f844fe1cdf8d413b235");

        let select_kind = ComponentInteractionDataKind::StringSelect {
            values: vec!["  abc123def456.0123456789abcdef01234567  ".into()],
        };
        let select_token = extract_audiobook_activity_token(
            "oab_audiobook_activity_select:mahouka-highschool",
            &select_kind,
        );
        assert_eq!(select_token, "abc123def456.0123456789abcdef01234567");

        let empty_kind = ComponentInteractionDataKind::StringSelect { values: vec![] };
        let empty_select =
            extract_audiobook_activity_token("oab_audiobook_activity_select", &empty_kind);
        assert_eq!(empty_select, "");
    }
}
