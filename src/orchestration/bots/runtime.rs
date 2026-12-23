//! Persistent single-identity runtime for Named Bots:
//! - Ensures each named Bot (`bot_id`) owns one active resident session (`bot_homes`),
//!   reusing it across turns and model changes, and seamlessly migrating its
//!   bounded `<handoff_context>` when the Bot's configured `agent` changes.
//! - Dispatches `@Bot` requests from any session as real Muqun Tasks without
//!   stealing UI focus, recording a navigable trail notice in the calling
//!   session and reporting completion/blocking back via `NoticeTarget::Session`.
//! - Supports arbitrarily many named Bots running concurrently, per-Bot FIFO
//!   queuing across different caller sessions when busy, and same-session
//!   mid-turn steering for follow-ups.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::{http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{role_block, store, Bot, BotsChange, BOT_INSTRUCTION_KEY};
use crate::agents::directories::expand_directory_param;
use crate::agents::domain::{
    AgentDomainEvent, AgentSessionId, AgentSessionInfo, AgentSessionStatus, MessageOrigin, ModelRef,
};
use crate::agents::handoff::{build_handoff_context, SESSION_LINK_PREFIX};
use crate::agents::manager::AgentManager;
use crate::connectivity::authority::DeviceKind;
use crate::orchestration::concise_excerpt;
use crate::orchestration::events::OrchestrationEvent;
use crate::platform::http::Caller;
use crate::tasks::domain::{
    ForwardingContext, NoticeTarget, PrincipalKind, Requested, TaskFilter, TaskId, TaskOrigin,
    TaskPrincipal, REPORTED_STATES,
};
use crate::tasks::events::TaskDomainEvent;
use crate::tasks::service::{
    task_directory, valid_goal, valid_name, BadDirectory, DelegateRequest, Delivery, TaskError,
};
use crate::{api_error, ApiResult, AppState};

const DEFAULT_BOT_PROMPT: &str = "Continue working from the previous session context.";
const BOT_NOTICE_DESCRIPTION: &str = "Bot assignment";
const MAX_BOT_ATTACHMENTS: usize = 16;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenBotBody {
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub auto_approve: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DispatchBotBody {
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub source_asid: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub computer_ids: Vec<String>,
    #[serde(default)]
    pub client_ref: Option<String>,
    #[serde(default)]
    pub auto_approve: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct QueuedBotDispatch {
    clean_goal: String,
    wire_goal: String,
    cwd: Option<String>,
    attachments: Vec<String>,
    computer_ids: Vec<String>,
    mentions: Vec<String>,
    client_ref: Option<String>,
    auto_approve: bool,
    caller_device_id: String,
    caller_name: String,
    notice_target: Option<NoticeTarget>,
}

/// States where a Named Bot's resident session is actively mid-assignment or
/// waiting on an answer. `IdleUnconfirmed` is intentionally excluded because
/// an agent turn that ended naturally in prose without `tasks.complete` has
/// already finished and must not deadlock queued `@Bot` assignments.
const ACTIVE_BOT_TASK_STATES: [crate::tasks::domain::TaskState; 4] = [
    crate::tasks::domain::TaskState::Queued,
    crate::tasks::domain::TaskState::Dispatching,
    crate::tasks::domain::TaskState::Working,
    crate::tasks::domain::TaskState::Waiting,
];

fn active_bot_tasks_filter(asid: String) -> TaskFilter {
    TaskFilter {
        states: Some(ACTIVE_BOT_TASK_STATES.to_vec()),
        asid: Some(asid),
        limit: 1,
        ..Default::default()
    }
}

fn bot_lock(generation: &str, bot_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    guard
        .entry(format!("{generation}:{bot_id}"))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn active_drainers() -> &'static Mutex<HashSet<String>> {
    static DRAINERS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    DRAINERS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn parse_spec_model(
    agent_id: &str,
    model: Option<&str>,
    variant: Option<&str>,
) -> Option<ModelRef> {
    let raw = model.map(str::trim).filter(|m| !m.is_empty())?;
    let variant = variant
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let (provider_id, model_id) = match raw.split_once('/') {
        Some((p, m)) => (p.trim().to_owned(), m.trim().to_owned()),
        None => (agent_id.to_owned(), raw.to_owned()),
    };
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

fn resolve_directory(cwd: Option<&str>, fallback: Option<&str>) -> ApiResult<Option<String>> {
    if let Some(raw) = expand_directory_param(cwd).filter(|d| !d.trim().is_empty()) {
        let canonical = task_directory(raw.trim()).map_err(|bad| match bad {
            BadDirectory::NotAbsolute => api_error(
                StatusCode::BAD_REQUEST,
                "invalid_directory",
                "Working directory must be an absolute path",
            ),
            BadDirectory::Missing => api_error(
                StatusCode::BAD_REQUEST,
                "directory_not_found",
                "Directory does not exist or is inaccessible",
            ),
            BadDirectory::NotADirectory => api_error(
                StatusCode::BAD_REQUEST,
                "not_a_directory",
                "Specified path is not a directory",
            ),
        })?;
        return Ok(Some(canonical.to_string_lossy().into_owned()));
    }
    if let Some(prev) = fallback
        .map(str::trim)
        .filter(|d| !d.is_empty() && std::path::Path::new(d).is_dir())
    {
        return Ok(Some(prev.to_owned()));
    }
    Ok(dirs::home_dir().map(|home| home.to_string_lossy().into_owned()))
}

fn publish_bot(state: &AppState, bot: &Bot) {
    let _ = state
        .orchestration_events
        .send(OrchestrationEvent::Bots(BotsChange::Upsert(Box::new(
            bot.clone(),
        ))));
}

struct ExistingHome {
    bot: Bot,
    manager: Arc<AgentManager>,
    info: AgentSessionInfo,
    pending_role_block: Option<String>,
}

enum HomeLookup {
    Existing(Box<ExistingHome>),
    NeedsCreate {
        manager: Arc<AgentManager>,
        agent_kind: String,
        target_cwd: Option<String>,
        migration_context: Option<String>,
    },
}

async fn read_session_handoff_context(state: &AppState, asid: &str) -> Option<(String, String)> {
    let manager = state.agent_runtime.manager_for_session(asid).await?;
    let agent_id = manager.agent().kind().to_owned();
    let sid = AgentSessionId(asid.to_owned());
    let (info, timeline) = match manager.sessions().get_snapshot(&sid).await {
        Ok(snap) => (snap.info, snap.timeline),
        Err(_) => (manager.sessions().get_session(asid).await.ok()?, Vec::new()),
    };
    let ctx = build_handoff_context(&info, &timeline);
    Some((agent_id, ctx.unwrap_or_default()))
}

/// Inspect whether `bot` already has a live resident session on `bot.spec.agent`.
/// Does not create an empty session yet, so `dispatch_bot` can atomically create
/// and prompt on the first turn via `TaskService::delegate_with(..., None, ...)`.
async fn lookup_home_locked(
    state: &AppState,
    bot: &Bot,
    requested_cwd: Option<&str>,
    explicit_cwd: bool,
) -> ApiResult<HomeLookup> {
    let home = store::bot_home(&state.db, &bot.id)
        .await
        .map_err(super::super::routes::internal)?;
    let target_cwd = resolve_directory(requested_cwd, home.as_ref().map(|h| h.cwd.as_str()))?;
    let Some(manager) = state.agent_runtime.manager_for_agent(&bot.spec.agent).await else {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_unavailable",
            &format!(
                "Agent `{}` is not available on this computer",
                bot.spec.agent
            ),
        ));
    };
    let agent_kind = manager.agent().kind().to_owned();
    let wanted_model = parse_spec_model(
        &agent_kind,
        bot.spec.model.as_deref(),
        bot.spec.variant.as_deref(),
    );
    let block = role_block(&bot.name, &bot.role);

    if let Some(ref existing_home) = home {
        if existing_home.agent_id.eq_ignore_ascii_case(&agent_kind) {
            if let Ok(mut info) = manager.sessions().get_session(&existing_home.asid).await {
                state
                    .agent_runtime
                    .record_session_route(&info.asid.0, &agent_kind)
                    .await;
                state.tasks.mark_task_session(&info.asid.0);
                let mut effective_cwd = existing_home.cwd.clone();
                if info.title.trim() != bot.name
                    && manager
                        .agent()
                        .rename_session(&info.asid.0, &bot.name)
                        .await
                        .is_ok()
                {
                    info.title = bot.name.clone();
                    manager.publish_session_updated(info.clone()).await;
                }
                if info.status == AgentSessionStatus::Idle {
                    if explicit_cwd {
                        if let Some(ref dir) = target_cwd {
                            if info.directory.as_deref() != Some(dir.as_str())
                                && matches!(agent_kind.as_str(), "opencode" | "pi")
                                && manager
                                    .agent()
                                    .move_session(&info.asid.0, dir)
                                    .await
                                    .is_ok()
                            {
                                effective_cwd = dir.clone();
                                if let Ok(refreshed) =
                                    manager.sessions().get_session(&info.asid.0).await
                                {
                                    info = refreshed;
                                    manager.publish_session_updated(info.clone()).await;
                                }
                            }
                        }
                    }
                    if let Some(ref target_m) = wanted_model {
                        let needs_switch = info.model.as_ref().is_none_or(|cur| {
                            !cur.model_id.eq_ignore_ascii_case(&target_m.model_id)
                                || cur.variant != target_m.variant
                        });
                        if needs_switch
                            && manager
                                .sessions()
                                .switch_model(&info.asid, target_m)
                                .await
                                .is_ok()
                        {
                            if let Ok(refreshed) =
                                manager.sessions().get_session(&info.asid.0).await
                            {
                                info = refreshed;
                            }
                        }
                    }
                }
                let mut role_rev = existing_home.role_rev;
                let pending_role_block = if role_rev != bot.rev {
                    if manager.agent().takes_session_instructions()
                        && manager
                            .agent()
                            .set_session_instruction(&info.asid.0, BOT_INSTRUCTION_KEY, &block)
                            .await
                            .unwrap_or(false)
                    {
                        role_rev = bot.rev;
                        None
                    } else {
                        Some(block)
                    }
                } else {
                    None
                };
                let updated_bot = store::set_bot_home(
                    &state.db,
                    &bot.id,
                    &agent_kind,
                    &info.asid.0,
                    &effective_cwd,
                    role_rev,
                )
                .await
                .map_err(super::super::routes::internal)?
                .unwrap_or_else(|| bot.clone());
                return Ok(HomeLookup::Existing(Box::new(ExistingHome {
                    bot: updated_bot,
                    manager,
                    info,
                    pending_role_block,
                })));
            }
        }
    }

    let migration_context = match home {
        Some(ref prev) if !prev.agent_id.eq_ignore_ascii_case(&agent_kind) => {
            read_session_handoff_context(state, &prev.asid)
                .await
                .map(|(_, ctx)| ctx)
                .filter(|ctx| !ctx.is_empty())
        }
        _ => None,
    };

    Ok(HomeLookup::NeedsCreate {
        manager,
        agent_kind,
        target_cwd,
        migration_context,
    })
}

/// Ensure `bot` has a single live resident session on `bot.spec.agent` (used by `/open`).
/// Must be called while holding `bot_lock`.
async fn ensure_home_locked(
    state: &AppState,
    bot: &Bot,
    requested_cwd: Option<&str>,
    explicit_cwd: bool,
    auto_approve: bool,
) -> ApiResult<ExistingHome> {
    match lookup_home_locked(state, bot, requested_cwd, explicit_cwd).await? {
        HomeLookup::Existing(existing) => Ok(*existing),
        HomeLookup::NeedsCreate {
            manager,
            agent_kind,
            target_cwd,
            ..
        } => {
            let wanted_model = parse_spec_model(
                &agent_kind,
                bot.spec.model.as_deref(),
                bot.spec.variant.as_deref(),
            );
            let block = role_block(&bot.name, &bot.role);
            if crate::mcp::inject::enabled(&state.config) && manager.agent().adds_mcp_servers() {
                let _ = crate::mcp::inject::prepare_session_agent(
                    &state.config,
                    state.mcp_tokens.as_ref(),
                    manager.agent().as_ref(),
                    target_cwd.as_deref(),
                )
                .await;
            }
            let mut info = manager
                .sessions()
                .create_session_with_auto_approve(
                    target_cwd.as_deref(),
                    wanted_model.as_ref(),
                    None,
                    auto_approve,
                )
                .await
                .map_err(|e| api_error(StatusCode::BAD_GATEWAY, "agent_error", &e.to_string()))?;
            state
                .agent_runtime
                .record_session_route(&info.asid.0, &agent_kind)
                .await;
            state.tasks.mark_task_session(&info.asid.0);
            crate::agents::session_defaults::after_create(
                &state.db,
                &manager,
                &info.asid.0,
                target_cwd.as_deref(),
                wanted_model.as_ref(),
                None,
            )
            .await;
            if manager
                .agent()
                .rename_session(&info.asid.0, &bot.name)
                .await
                .is_ok()
            {
                info.title = bot.name.clone();
                manager.publish_session_updated(info.clone()).await;
            }
            let (delivered_rev, pending_role_block) =
                if manager.agent().takes_session_instructions()
                    && manager
                        .agent()
                        .set_session_instruction(&info.asid.0, BOT_INSTRUCTION_KEY, &block)
                        .await
                        .unwrap_or(false)
                {
                    (bot.rev, None)
                } else {
                    (0, Some(block))
                };
            let updated_bot = store::set_bot_home(
                &state.db,
                &bot.id,
                &agent_kind,
                &info.asid.0,
                target_cwd.as_deref().unwrap_or(""),
                delivered_rev,
            )
            .await
            .map_err(super::super::routes::internal)?
            .unwrap_or_else(|| bot.clone());
            publish_bot(state, &updated_bot);
            Ok(ExistingHome {
                bot: updated_bot,
                manager,
                info,
                pending_role_block,
            })
        }
    }
}

/// `POST /api/orchestrations/bots/{id}/open`: ensure (or migrate) the Bot's
/// single resident session and return it so Desktop/App can open its view.
pub(crate) async fn open_bot(
    state: &AppState,
    is_local_desktop: bool,
    id_or_name: &str,
    body: OpenBotBody,
) -> ApiResult<Json<Value>> {
    let bot = store::resolve(&state.db, id_or_name)
        .await
        .map_err(super::super::routes::internal)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot"))?;
    let auto_approve = body.auto_approve.unwrap_or(false)
        && (state.config.allow_remote_auto_approve || is_local_desktop);
    let lock = bot_lock(&state.generation, &bot.id);
    let _guard = lock.lock().await;
    let bot = store::get(&state.db, &bot.id)
        .await
        .map_err(super::super::routes::internal)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot"))?;
    let explicit_cwd = body.cwd.as_deref().is_some_and(|c| !c.trim().is_empty());
    let prepared =
        ensure_home_locked(state, &bot, body.cwd.as_deref(), explicit_cwd, auto_approve).await?;
    Ok(Json(json!({
        "bot": prepared.bot,
        "asid": prepared.info.asid.0,
        "agent_id": prepared.info.agent_id,
        "session": prepared.info,
    })))
}

/// Sync a renamed Bot's active resident session title on `PUT /api/orchestrations/bots/{id}`.
pub(crate) async fn sync_renamed_bot(state: &AppState, bot: &Bot) {
    let (Some(agent_id), Some(asid)) = (bot.active_agent.as_deref(), bot.active_asid.as_deref())
    else {
        return;
    };
    let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
        return;
    };
    if manager
        .agent()
        .rename_session(asid, &bot.name)
        .await
        .is_ok()
    {
        if let Ok(mut info) = manager.sessions().get_session(asid).await {
            info.title = bot.name.clone();
            manager.publish_session_updated(info).await;
        }
    }
}

fn format_assignment_notice(
    bot_name: &str,
    bot_asid: &str,
    goal: &str,
    queued_pos: Option<usize>,
) -> String {
    let excerpt = concise_excerpt(goal, 140).replace('\n', " ");
    let head = match queued_pos {
        Some(pos) => format!("Queued for **@{bot_name}** (#{pos})"),
        None => format!("Assigned to **@{bot_name}**"),
    };
    if excerpt.is_empty() {
        format!("{head} · [Open session]({SESSION_LINK_PREFIX}{bot_asid})")
    } else {
        format!("{head}: {excerpt}\n\n[Open session]({SESSION_LINK_PREFIX}{bot_asid})")
    }
}

fn compose_wire_goal(
    clean_goal: &str,
    migration_ctx: Option<&str>,
    source_ctx: Option<&str>,
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(m) = migration_ctx.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(m);
    }
    if let Some(s) = source_ctx.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(s);
    }
    if parts.is_empty() {
        clean_goal.to_owned()
    } else {
        format!("{clean_goal}\n\n{}", parts.join("\n\n"))
    }
}

fn map_task_err(error: TaskError) -> (StatusCode, Json<Value>) {
    match error {
        TaskError::InvalidRequest(why) | TaskError::InvalidAttachment(why) => {
            api_error(StatusCode::BAD_REQUEST, "invalid_request", &why)
        }
        TaskError::FeatureUnsupported(why) => {
            api_error(StatusCode::NOT_IMPLEMENTED, "feature_unsupported", &why)
        }
        other => api_error(
            StatusCode::BAD_GATEWAY,
            "bot_dispatch_failed",
            &other.to_string(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_bot_task_locked(
    state: &AppState,
    bot: &Bot,
    manager: &Arc<AgentManager>,
    agent_kind: &str,
    existing_asid: Option<&str>,
    pending_role_block: Option<&str>,
    clean_goal: &str,
    wire_goal: String,
    cwd: Option<String>,
    attachments: Vec<String>,
    computer_ids: Vec<String>,
    mentions: Vec<String>,
    client_ref: Option<String>,
    auto_approve: bool,
    caller_device_id: String,
    caller_name: String,
    notice_target: Option<NoticeTarget>,
) -> Result<(String, Bot, AgentSessionInfo), TaskError> {
    let label = format!("@{}: {}", bot.name, concise_excerpt(clean_goal, 96));
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: caller_device_id,
        },
        origin: TaskOrigin::Device,
        parent: None,
        name: Some(caller_name),
        server_id: None,
    };
    let request = DelegateRequest {
        delivery: Some(Delivery::Session),
        goal: wire_goal,
        cwd: cwd.clone(),
        agent_id: Some(agent_kind.to_owned()),
        mode: None,
        model: bot.spec.model.clone(),
        variant: bot.spec.variant.clone(),
        machine: None,
        label: Some(label),
        mentions,
        computer_ids,
        client_ref,
        session_id: None,
        attachments,
        spec: None,
    };
    if let Some(asid) = existing_asid {
        state
            .tasks
            .settle_prior_idle_tasks_for_new_caller(state, asid, notice_target.as_ref())
            .await;
    }
    let view = state
        .tasks
        .delegate_with(
            state,
            by,
            request,
            existing_asid,
            Some(clean_goal),
            auto_approve,
            pending_role_block,
            None,
        )
        .await?;
    let bound_asid = match &view.binding {
        crate::tasks::domain::TaskBinding::AgentSession { asid, .. } => asid.clone(),
        _ => existing_asid.unwrap_or_default().to_owned(),
    };
    let mut updated_bot = bot.clone();
    if existing_asid.is_none() && !bound_asid.is_empty() {
        state
            .agent_runtime
            .record_session_route(&bound_asid, agent_kind)
            .await;
        state.tasks.mark_task_session(&bound_asid);
        let _ = manager.agent().rename_session(&bound_asid, &bot.name).await;
        let block = role_block(&bot.name, &bot.role);
        let role_rev = if (manager.agent().takes_session_instructions()
            && manager
                .agent()
                .set_session_instruction(&bound_asid, BOT_INSTRUCTION_KEY, &block)
                .await
                .unwrap_or(false))
            || pending_role_block.is_some()
        {
            bot.rev
        } else {
            0
        };
        if let Ok(Some(saved)) = store::set_bot_home(
            &state.db,
            &bot.id,
            agent_kind,
            &bound_asid,
            cwd.as_deref().unwrap_or(""),
            role_rev,
        )
        .await
        {
            updated_bot = saved;
            publish_bot(state, &updated_bot);
        }
    } else if pending_role_block.is_some() && !bound_asid.is_empty() {
        let _ =
            store::mark_role_delivered(&state.db, &bot.id, agent_kind, &bound_asid, bot.rev).await;
    }
    let task_id = TaskId(view.task_id.clone());
    if let Some(ref target) = notice_target {
        state.tasks.notify(&task_id, target).await;
    }
    let mut session_info = manager
        .sessions()
        .get_session(&bound_asid)
        .await
        .unwrap_or_else(|_| AgentSessionInfo {
            asid: AgentSessionId(bound_asid.clone()),
            agent_id: agent_kind.to_owned(),
            backend_session_id: String::new(),
            title: updated_bot.name.clone(),
            mode: None,
            model: None,
            status: AgentSessionStatus::Busy,
            runtime: None,
            context_usage: None,
            git_info: None,
            agent_name: None,
            agent_role: None,
            directory: cwd,
            cost: None,
            tokens: None,
            limit: None,
            parent_id: None,
            project_id: None,
            outcome: None,
            error: None,
            revert: None,
            fork: None,
            time_idle: None,
            time_viewed: None,
            prompt_suggestion: None,
            deleted: false,
            updated_ms: crate::tasks::domain::now_ms(),
        });
    if session_info.title.trim() != updated_bot.name {
        session_info.title = updated_bot.name.clone();
        manager.publish_session_updated(session_info.clone()).await;
    }
    Ok((view.task_id, updated_bot, session_info))
}

/// `POST /api/orchestrations/bots/{id}/dispatch`: send a task to a named Bot's
/// single resident session, keeping the caller in `source_asid` and wiring
/// `NoticeTarget::Session` so completion/blocking reports back automatically.
pub(crate) async fn dispatch_bot(
    state: &AppState,
    caller: Caller,
    is_local_desktop: bool,
    id_or_name: &str,
    body: DispatchBotBody,
) -> ApiResult<Json<Value>> {
    if caller.kind == DeviceKind::Gateway {
        return Err(crate::platform::http::peer_forbidden());
    }
    let source_asid = body
        .source_asid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if source_asid.as_deref().is_some_and(|s| !valid_name(s)) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid source_asid",
        ));
    }
    if body.client_ref.as_deref().is_some_and(|r| {
        !crate::valid_install_id(r) || crate::orchestration::kernel::store::is_reserved_ref(r)
    }) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid client_ref",
        ));
    }
    if body.attachments.len() > MAX_BOT_ATTACHMENTS
        || body
            .attachments
            .iter()
            .any(|a| a.trim().is_empty() || a.len() > 4096)
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "attachments must be at most 16 non-empty references",
        ));
    }

    let clean_goal = if body.goal.trim().is_empty() {
        if source_asid.is_some() || !body.attachments.is_empty() {
            DEFAULT_BOT_PROMPT.to_owned()
        } else {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Supply a message for the Bot",
            ));
        }
    } else {
        body.goal.trim().to_owned()
    };
    if !valid_goal(&clean_goal) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "goal must be non-empty and at most 32 KiB",
        ));
    }

    let mut mentions = Vec::new();
    if !body.computer_ids.is_empty() {
        if !crate::mcp::inject::enabled(&state.config) {
            return Err(
                crate::agents::computer_context::ComputerContextError::Unavailable
                    .before_dispatch(),
            );
        }
        crate::agents::computer_context::context(state, &body.computer_ids)
            .await
            .map_err(crate::agents::computer_context::ComputerContextError::before_dispatch)?;
        let peers = state.peers.list().await.map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_mentions",
                "Could not read linked computers",
            )
        })?;
        mentions = body
            .computer_ids
            .iter()
            .filter_map(|id| {
                if id == &state.config.server_id {
                    Some("self".to_owned())
                } else {
                    peers
                        .iter()
                        .find(|peer| &peer.server_id == id)
                        .map(|peer| peer.name.clone())
                }
            })
            .collect();
    }

    let auto_approve = body.auto_approve.unwrap_or(false)
        && (state.config.allow_remote_auto_approve || is_local_desktop);

    // Capture source session context & NoticeTarget before locking the Bot.
    let mut source_context: Option<String> = None;
    let mut notice_target: Option<NoticeTarget> = None;
    let mut source_manager: Option<Arc<AgentManager>> = None;
    let mut source_default_cwd: Option<String> = None;
    if let Some(ref src) = source_asid {
        if let Some(mgr) = state.agent_runtime.manager_for_session(src).await {
            let sid = AgentSessionId(src.clone());
            if let Ok(snap) = mgr.sessions().get_snapshot(&sid).await {
                source_default_cwd = snap.info.directory.clone();
                source_context = build_handoff_context(&snap.info, &snap.timeline);
            } else if let Ok(info) = mgr.sessions().get_session(src).await {
                source_default_cwd = info.directory.clone();
                source_context = build_handoff_context(&info, &[]);
            }
            notice_target = Some(NoticeTarget::Session {
                agent_id: mgr.agent().kind().to_owned(),
                asid: src.clone(),
            });
            source_manager = Some(mgr);
        }
    }

    let bot_initial = store::resolve(&state.db, id_or_name)
        .await
        .map_err(super::super::routes::internal)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot"))?;

    let lock = bot_lock(&state.generation, &bot_initial.id);
    let _guard = lock.lock().await;
    let bot = store::get(&state.db, &bot_initial.id)
        .await
        .map_err(super::super::routes::internal)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot"))?;

    if source_asid.as_deref() == bot.active_asid.as_deref() && source_asid.is_some() {
        // The user typed `@ThisSameBot` while already inside the Bot's own room:
        // treat it as a direct message without self-referential NoticeTarget loop.
        notice_target = None;
        source_context = None;
        source_manager = None;
    }

    let requested_cwd = body
        .cwd
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .or(source_default_cwd.as_deref());
    let explicit_cwd = requested_cwd.is_some();

    match lookup_home_locked(state, &bot, requested_cwd, explicit_cwd).await? {
        HomeLookup::NeedsCreate {
            manager,
            agent_kind,
            target_cwd,
            migration_context,
        } => {
            let wire_goal = compose_wire_goal(
                &clean_goal,
                migration_context.as_deref(),
                source_context.as_deref(),
            );
            if !valid_goal(&wire_goal) {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Combined Bot goal exceeds maximum size",
                ));
            }
            let block = role_block(&bot.name, &bot.role);
            let (task_id, updated_bot, refreshed) = launch_bot_task_locked(
                state,
                &bot,
                &manager,
                &agent_kind,
                None,
                Some(block.as_str()),
                &clean_goal,
                wire_goal,
                target_cwd,
                body.attachments,
                body.computer_ids,
                mentions,
                body.client_ref,
                auto_approve,
                caller.device_id,
                caller.name,
                notice_target,
            )
            .await
            .map_err(map_task_err)?;
            let bot_asid = refreshed.asid.0.clone();
            if let (Some(mgr), Some(ref src)) = (&source_manager, &source_asid) {
                let notice =
                    format_assignment_notice(&updated_bot.name, &bot_asid, &clean_goal, None);
                mgr.mirror()
                    .present_system_notice(
                        &AgentSessionId(src.clone()),
                        BOT_NOTICE_DESCRIPTION,
                        &notice,
                    )
                    .await;
            }
            Ok(Json(json!({
                "status": "started",
                "task_id": task_id,
                "bot": updated_bot,
                "asid": bot_asid,
                "agent_id": refreshed.agent_id,
                "session": refreshed,
            })))
        }
        HomeLookup::Existing(prepared) => {
            let bot_asid = prepared.info.asid.0.clone();
            let effective_cwd =
                resolve_directory(requested_cwd, prepared.info.directory.as_deref())?;
            let open_on_bot = state
                .tasks
                .open_tasks(active_bot_tasks_filter(bot_asid.clone()))
                .await
                .unwrap_or_default();
            let is_busy =
                prepared.info.status != AgentSessionStatus::Idle || !open_on_bot.is_empty();
            let wire_goal = compose_wire_goal(&clean_goal, None, source_context.as_deref());
            if !valid_goal(&wire_goal) {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Combined Bot goal exceeds maximum size",
                ));
            }
            if !is_busy {
                let (task_id, updated_bot, refreshed) = launch_bot_task_locked(
                    state,
                    &prepared.bot,
                    &prepared.manager,
                    &prepared.info.agent_id,
                    Some(&bot_asid),
                    prepared.pending_role_block.as_deref(),
                    &clean_goal,
                    wire_goal,
                    effective_cwd,
                    body.attachments,
                    body.computer_ids,
                    mentions,
                    body.client_ref,
                    auto_approve,
                    caller.device_id,
                    caller.name,
                    notice_target,
                )
                .await
                .map_err(map_task_err)?;
                if let (Some(mgr), Some(ref src)) = (&source_manager, &source_asid) {
                    let notice =
                        format_assignment_notice(&updated_bot.name, &bot_asid, &clean_goal, None);
                    mgr.mirror()
                        .present_system_notice(
                            &AgentSessionId(src.clone()),
                            BOT_NOTICE_DESCRIPTION,
                            &notice,
                        )
                        .await;
                }
                return Ok(Json(json!({
                    "status": "started",
                    "task_id": task_id,
                    "bot": updated_bot,
                    "asid": bot_asid,
                    "agent_id": refreshed.agent_id,
                    "session": refreshed,
                })));
            }

            // Busy path 1: Same caller session steering an already-running task on this Bot.
            if let (Some(ref src), Some(active_task)) = (&source_asid, open_on_bot.first()) {
                let same_caller = match state.tasks.notice_of(&active_task.id).await {
                    Some(NoticeTarget::Session { asid, .. }) => &asid == src,
                    _ => false,
                };
                if same_caller {
                    let target_sid = prepared.info.asid.clone();
                    let held_since = prepared
                        .manager
                        .mirror()
                        .held_prompt_boundary(&target_sid, Some("steer"))
                        .await;
                    let native_id = prepared
                        .manager
                        .prompts()
                        .send_with_receipt(
                            &target_sid,
                            &clean_goal,
                            &clean_goal,
                            &body.attachments,
                            Some("steer"),
                        )
                        .await
                        .map_err(|e| {
                            api_error(StatusCode::BAD_GATEWAY, "agent_error", &e.to_string())
                        })?;
                    prepared
                        .manager
                        .mirror()
                        .present_user_prompt(
                            &target_sid,
                            &clean_goal,
                            MessageOrigin {
                                device_id: caller.device_id,
                                name: caller.name,
                            },
                            native_id.as_deref(),
                            held_since,
                        )
                        .await;
                    if let Some(mgr) = &source_manager {
                        let notice = format_assignment_notice(
                            &prepared.bot.name,
                            &bot_asid,
                            &clean_goal,
                            None,
                        );
                        mgr.mirror()
                            .present_system_notice(
                                &AgentSessionId(src.clone()),
                                BOT_NOTICE_DESCRIPTION,
                                &notice,
                            )
                            .await;
                    }
                    return Ok(Json(json!({
                        "status": "steered",
                        "task_id": active_task.id.0,
                        "bot": prepared.bot,
                        "asid": bot_asid,
                        "agent_id": prepared.info.agent_id,
                        "session": prepared.info,
                    })));
                }
            }

            // Busy path 2: Different caller session (or standalone) -> enqueue FIFO for this Bot.
            let queued = QueuedBotDispatch {
                clean_goal: clean_goal.clone(),
                wire_goal,
                cwd: effective_cwd,
                attachments: body.attachments,
                computer_ids: body.computer_ids,
                mentions,
                client_ref: body.client_ref,
                auto_approve,
                caller_device_id: caller.device_id,
                caller_name: caller.name,
                notice_target,
            };
            let payload = serde_json::to_string(&queued).map_err(super::super::routes::internal)?;
            let position = store::enqueue_dispatch(&state.db, &prepared.bot.id, &payload)
                .await
                .map_err(super::super::routes::internal)?;

            if let (Some(mgr), Some(ref src)) = (&source_manager, &source_asid) {
                let notice = format_assignment_notice(
                    &prepared.bot.name,
                    &bot_asid,
                    &clean_goal,
                    Some(position),
                );
                mgr.mirror()
                    .present_system_notice(
                        &AgentSessionId(src.clone()),
                        BOT_NOTICE_DESCRIPTION,
                        &notice,
                    )
                    .await;
            }

            ensure_queue_drainer(state.clone(), prepared.bot.id.clone());

            Ok(Json(json!({
                "status": "queued",
                "queued_position": position,
                "bot": prepared.bot,
                "asid": bot_asid,
                "agent_id": prepared.info.agent_id,
                "session": prepared.info,
            })))
        }
    }
}

/// Resume FIFO dispatch drainers on Gateway startup for any Bots that still
/// have persisted rows in `bot_dispatch_queue` from before a restart.
pub(crate) fn resume_queued_dispatches(state: AppState) {
    tokio::spawn(async move {
        match store::queued_bot_ids(&state.db).await {
            Ok(bot_ids) => {
                for bot_id in bot_ids {
                    ensure_queue_drainer(state.clone(), bot_id);
                }
            }
            Err(err) => {
                tracing::warn!(%err, "failed to enumerate queued Bot dispatches on startup");
            }
        }
    });
}

fn ensure_queue_drainer(state: AppState, bot_id: String) {
    let key = format!("{}:{bot_id}", state.generation);
    {
        let mut set = active_drainers().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(key.clone()) {
            return;
        }
    }
    let mut task_rx = state.task_events.subscribe();
    let mut agent_rx = state.agent_runtime.subscribe_events();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let _ = tick.tick().await;
        loop {
            let done = drain_one(&state, &bot_id).await;
            if done {
                break;
            }
            tokio::select! {
                _ = tick.tick() => {}
                ev = task_rx.recv() => {
                    if let Ok(TaskDomainEvent::Updated { task, .. }) = ev {
                        if !REPORTED_STATES.contains(&task.state) {
                            continue;
                        }
                    }
                }
                ev = agent_rx.recv() => {
                    if !matches!(ev, Ok(AgentDomainEvent::StatusChanged { status: AgentSessionStatus::Idle, .. })) {
                        continue;
                    }
                }
            }
        }
        let mut set = active_drainers().lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&key);
    });
}

fn is_transient_bot_error(status: StatusCode, body: &Value) -> bool {
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return true;
    }
    if status == StatusCode::CONFLICT {
        let code = body
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("");
        return matches!(code, "session_busy" | "agent_starting" | "task_active");
    }
    false
}

fn extract_bot_error_message(body: &Value) -> String {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bot dispatch failed")
        .to_owned()
}

async fn notify_queued_failure(
    state: &AppState,
    bot_name: Option<&str>,
    queued: &QueuedBotDispatch,
    reason: &str,
) {
    let label = bot_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bot");
    tracing::warn!(
        bot = %label,
        reason = %reason,
        "queued Bot assignment failed"
    );
    let Some(NoticeTarget::Session { agent_id, asid }) = queued.notice_target.as_ref() else {
        return;
    };
    let mgr = match state.agent_runtime.manager_for_session(asid).await {
        Some(mgr) => Some(mgr),
        None => state.agent_runtime.manager_for_agent(agent_id).await,
    };
    let Some(mgr) = mgr else {
        return;
    };
    let excerpt = concise_excerpt(&queued.clean_goal, 140).replace('\n', " ");
    let clean_reason = concise_excerpt(reason, 200).replace('\n', " ");
    let notice = if excerpt.is_empty() {
        format!("Queued assignment for **@{label}** failed: {clean_reason}")
    } else {
        format!("Queued assignment for **@{label}** failed: {clean_reason}\n\n> {excerpt}")
    };
    mgr.mirror()
        .present_system_notice(
            &AgentSessionId(asid.clone()),
            BOT_NOTICE_DESCRIPTION,
            &notice,
        )
        .await;
}

/// Returns `true` when the Bot's queue is completely empty.
pub(crate) async fn drain_one(state: &AppState, bot_id: &str) -> bool {
    let lock = bot_lock(&state.generation, bot_id);
    let _guard = lock.lock().await;
    let head = match store::peek_dispatch(&state.db, bot_id).await {
        Ok(Some(head)) => head,
        Ok(None) => return true,
        Err(err) => {
            tracing::warn!(%err, %bot_id, "failed to peek queued Bot assignment");
            return false;
        }
    };
    let (seq, payload) = head;
    let Ok(queued) = serde_json::from_str::<QueuedBotDispatch>(&payload) else {
        tracing::warn!(%bot_id, seq, "dropping corrupt queued Bot assignment payload");
        let _ = store::pop_dispatch(&state.db, seq).await;
        return false;
    };
    let bot = match store::get(&state.db, bot_id).await {
        Ok(Some(bot)) => bot,
        Ok(None) => {
            notify_queued_failure(
                state,
                None,
                &queued,
                "Bot was deleted before the queued assignment could run",
            )
            .await;
            let _ = store::pop_dispatch(&state.db, seq).await;
            return false;
        }
        Err(err) => {
            tracing::warn!(%err, %bot_id, "failed to load Bot for queued assignment");
            return false;
        }
    };
    let explicit_cwd = queued.cwd.as_deref().is_some_and(|c| !c.trim().is_empty());
    let outcome = match lookup_home_locked(state, &bot, queued.cwd.as_deref(), explicit_cwd).await {
        Ok(HomeLookup::Existing(prepared)) => {
            let bot_asid = prepared.info.asid.0.clone();
            let open = state
                .tasks
                .open_tasks(active_bot_tasks_filter(bot_asid.clone()))
                .await
                .unwrap_or_default();
            if prepared.info.status != AgentSessionStatus::Idle || !open.is_empty() {
                return false;
            }
            launch_bot_task_locked(
                state,
                &prepared.bot,
                &prepared.manager,
                &prepared.info.agent_id,
                Some(&bot_asid),
                prepared.pending_role_block.as_deref(),
                &queued.clean_goal,
                queued.wire_goal.clone(),
                queued.cwd.clone(),
                queued.attachments.clone(),
                queued.computer_ids.clone(),
                queued.mentions.clone(),
                queued.client_ref.clone(),
                queued.auto_approve,
                queued.caller_device_id.clone(),
                queued.caller_name.clone(),
                queued.notice_target.clone(),
            )
            .await
            .map(|_| ())
            .map_err(map_task_err)
        }
        Ok(HomeLookup::NeedsCreate {
            manager,
            agent_kind,
            target_cwd,
            migration_context,
        }) => {
            let wire_goal = if let Some(mig) = migration_context.as_deref() {
                format!("{}\n\n{mig}", queued.wire_goal)
            } else {
                queued.wire_goal.clone()
            };
            let block = role_block(&bot.name, &bot.role);
            launch_bot_task_locked(
                state,
                &bot,
                &manager,
                &agent_kind,
                None,
                Some(block.as_str()),
                &queued.clean_goal,
                wire_goal,
                target_cwd,
                queued.attachments.clone(),
                queued.computer_ids.clone(),
                queued.mentions.clone(),
                queued.client_ref.clone(),
                queued.auto_approve,
                queued.caller_device_id.clone(),
                queued.caller_name.clone(),
                queued.notice_target.clone(),
            )
            .await
            .map(|_| ())
            .map_err(map_task_err)
        }
        Err(err) => Err(err),
    };
    match outcome {
        Ok(()) => {
            let _ = store::pop_dispatch(&state.db, seq).await;
        }
        Err((status, body)) if is_transient_bot_error(status, &body.0) => {
            // Keep at the head of the queue so the next idle/tick retries it.
        }
        Err((_, body)) => {
            let reason = extract_bot_error_message(&body.0);
            notify_queued_failure(state, Some(&bot.name), &queued, &reason).await;
            let _ = store::pop_dispatch(&state.db, seq).await;
        }
    }
    false
}

/// Prepare a Named Bot's resident home session for an MCP `tasks.delegate(bot=...)`
/// call when the Bot runs on this computer and its resident session is idle.
pub(crate) async fn prepare_mcp_delegation(
    state: &AppState,
    bot_query: &str,
    cwd: Option<&str>,
    auto_approve: bool,
) -> Result<(Bot, Option<String>, Option<String>), String> {
    let bot = match store::resolve(&state.db, bot_query).await {
        Ok(Some(bot)) => bot,
        Ok(None) => {
            let names: Vec<String> = store::list(&state.db)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|b| b.name)
                .collect();
            if names.is_empty() {
                return Err(format!(
                    "no Bot named `{bot_query}`; no named Bots are configured"
                ));
            }
            return Err(format!(
                "no Bot named `{bot_query}`; named Bots: {}",
                names.join(", ")
            ));
        }
        Err(e) => return Err(format!("could not read named Bots: {e}")),
    };
    let peers = state.peers.selectors();
    let local = crate::fleet::manifest::is_self(
        bot.spec.machine.as_deref(),
        &state.config.server_id,
        &state.config.label,
        &peers,
    );
    if !local {
        return Ok((bot.clone(), None, Some(role_block(&bot.name, &bot.role))));
    }
    let lock = bot_lock(&state.generation, &bot.id);
    let _guard = lock.lock().await;
    let explicit_cwd = cwd.is_some_and(|c| !c.trim().is_empty());
    match ensure_home_locked(state, &bot, cwd, explicit_cwd, auto_approve).await {
        Ok(prepared) => {
            let asid = prepared.info.asid.0.clone();
            let open = state
                .tasks
                .open_tasks(active_bot_tasks_filter(asid.clone()))
                .await
                .unwrap_or_default();
            if prepared.info.status == AgentSessionStatus::Idle && open.is_empty() {
                Ok((prepared.bot, Some(asid), prepared.pending_role_block))
            } else {
                // Busy resident session: allow parallel MCP sub-task on a fresh session
                // with the Bot's spec and role so Lead fan-out never deadlocks.
                Ok((
                    prepared.bot.clone(),
                    None,
                    Some(role_block(&prepared.bot.name, &prepared.bot.role)),
                ))
            }
        }
        Err(_) => Ok((bot.clone(), None, Some(role_block(&bot.name, &bot.role)))),
    }
}
