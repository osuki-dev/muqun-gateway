//! Google Antigravity's own ACP server, `agy acp`. The session lifecycle and
//! reducer are shared; this names its launch, login and native store.
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::acp::mapper::PermissionFields;
use crate::agents::adapters::acp::recovery::NativeSnapshot;
use crate::agents::adapters::acp::session::{
    AcpDriver, AcpProvider, Authenticate, LaunchBypass, ObservedLimitsStore,
};
use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};
use crate::agents::domain::{AgentCatalog, CatalogDefaults, ModelInfo, ModelVariantInfo};
use crate::agents::ports::agent::{AgentError, AgentFuture};

/// `agy models` prints one `<id>  <display name>` row per effort-suffixed
/// model. Group effort suffixes into variants so ACP's model + thought_level
/// options select them.
fn catalog_from_models_text(text: &str) -> AgentCatalog {
    const EFFORTS: &[&str] = &["xhigh", "high", "medium", "low", "none"];
    let mut models: Vec<ModelInfo> = Vec::new();
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with("Fetching ") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(id) = parts.next() else { continue };
        if !id.contains('-')
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        {
            continue;
        }
        let mut name = parts.collect::<Vec<_>>().join(" ");
        let mut effort: Option<&str> = None;
        for candidate in EFFORTS {
            if let Some(prefix) = id.strip_suffix(&format!("-{candidate}")) {
                if !prefix.is_empty() {
                    effort = Some(candidate);
                    let suffix = format!(" ({candidate})");
                    if name.len() >= suffix.len()
                        && name
                            .get(name.len() - suffix.len()..)
                            .is_some_and(|tail| tail.eq_ignore_ascii_case(&suffix))
                    {
                        name.truncate(name.len() - suffix.len());
                    }
                    break;
                }
            }
        }
        let base_id = match effort {
            Some(candidate) => id.strip_suffix(&format!("-{candidate}")).unwrap_or(id),
            None => id,
        };
        if let Some(existing) = models.iter_mut().find(|model| model.id == base_id) {
            if let Some(effort) = effort {
                let variants = existing.variants.get_or_insert_with(Vec::new);
                if !variants.iter().any(|variant| variant.id == effort) {
                    variants.push(ModelVariantInfo {
                        id: effort.into(),
                        reasoning_effort: Some(effort.into()),
                    });
                }
            }
            if existing.name.is_empty() && !name.is_empty() {
                existing.name = name;
            }
        } else {
            let variants = effort.map(|effort| {
                vec![ModelVariantInfo {
                    id: effort.into(),
                    reasoning_effort: Some(effort.into()),
                }]
            });
            models.push(ModelInfo {
                id: base_id.into(),
                name: if name.is_empty() {
                    base_id.into()
                } else {
                    name
                },
                provider_id: "antigravity".into(),
                family: None,
                limit: None,
                variants,
                cost: None,
                enabled: true,
                status: None,
            });
        }
    }
    for model in &mut models {
        if let Some(variants) = model.variants.as_mut() {
            crate::agents::domain::order_efforts(variants, |v| v.reasoning_effort.as_deref());
        }
    }
    AgentCatalog {
        models,
        defaults: CatalogDefaults::default(),
        ..Default::default()
    }
}

pub(crate) const NOT_SIGNED_IN: &str =
    "Antigravity is not signed in on this computer; run `agy` in a terminal and sign in";
pub(crate) const CONVERSATION_UNAVAILABLE: &str =
    "This Antigravity conversation was created in another Antigravity app or is no longer stored on disk; start a new session in Muqun";

pub struct AntigravityProvider;
impl AcpProvider for AntigravityProvider {
    const USES_LIVE_LIMITS_EPOCH: bool = true;
    fn observe_authenticate(store: &ObservedLimitsStore, result: &Value) {
        let Some(tier) = result
            .pointer("/_meta/antigravity/tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned)
        else {
            return;
        };
        let now = crate::tasks::domain::now_ms();
        store.update(|state| {
            if !state.is_object() {
                *state = serde_json::json!({});
            }
            let Some(root) = state.as_object_mut() else {
                return false;
            };
            root.insert("tier".into(), Value::String(tier));
            root.insert("observed_at_ms".into(), serde_json::json!(now));
            true
        });
    }
    fn observe_notice(store: &ObservedLimitsStore, update: &Value) {
        observe_quota_text_from_notice(store, update, crate::tasks::domain::now_ms());
    }
    fn is_poisoned_model_catalog_notice(update: &Value) -> bool {
        extract_missing_placeholder_model_key(update).is_some()
    }
    fn rewrite_notice(update: &Value) -> Option<Value> {
        let key = extract_missing_placeholder_model_key(update)?;
        let mut rewritten = update.clone();
        if let Some(obj) = rewritten.as_object_mut() {
            obj.insert(
                "title".into(),
                Value::String(format!(
                    "Antigravity temporarily lost the active model mapping during a background catalog refresh ({key}). Muqun has reset the Antigravity worker — send your message again to continue."
                )),
            );
        }
        Some(rewritten)
    }
    fn observe_rpc_error(store: &ObservedLimitsStore, error: &Value) {
        if let Some(delta_ms) = quota_reset_of(error) {
            record_exhausted_reset(store, crate::tasks::domain::now_ms(), delta_ms);
        }
    }
    /// Antigravity has no typed out-of-quota field: its refusal's own
    /// message format ("... quota reached / rate limit ..., resets in ...")
    /// is its signal, read only here. A short burst read as out of quota
    /// costs a takeover by another model.
    fn quota_of_rpc_error(
        error: &Value,
    ) -> Option<crate::agents::adapters::acp::session::QuotaSignal> {
        quota_reset_of(error).map(
            |delta_ms| crate::agents::adapters::acp::session::QuotaSignal {
                retry_after_ms: Some(delta_ms),
            },
        )
    }
    const CATALOG_TTL: std::time::Duration = std::time::Duration::from_secs(300);
    const CATALOG_SCOPED_TO_DIRECTORY: bool = false;
    fn global_catalog<'a>(
        binary: &'a str,
        directory: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, AgentCatalog> {
        Box::pin(async move {
            let timeout = std::time::Duration::from_secs(25);
            let bytes = match crate::agents::adapters::acp::session::read_metadata_output_bounded(
                binary,
                &["models"],
                directory,
                stop,
                1024 * 1024,
                timeout,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(AgentError::NotAvailable(msg))
                    if msg.contains("timed out") && !stop.is_cancelled() =>
                {
                    crate::agents::adapters::acp::session::read_metadata_output_bounded(
                        binary,
                        &["models"],
                        directory,
                        stop,
                        1024 * 1024,
                        timeout,
                    )
                    .await?
                }
                Err(err) => return Err(err),
            };
            let text = String::from_utf8(bytes).map_err(|_| {
                AgentError::Protocol("Antigravity models output was not UTF-8".into())
            })?;
            let catalog = catalog_from_models_text(&text);
            if catalog.models.is_empty() {
                return Err(AgentError::NotAvailable(
                    "Antigravity listed no models; check `agy models` in a terminal".into(),
                ));
            }
            Ok(catalog)
        })
    }
    fn observe_turn_end(store: &ObservedLimitsStore) {
        let now = crate::tasks::domain::now_ms();
        store.update(|state| {
            let Some(root) = state.as_object_mut() else {
                return false;
            };
            if root.remove("exhausted_resets_at_ms").is_some() {
                root.insert("observed_at_ms".into(), serde_json::json!(now));
                true
            } else {
                false
            }
        });
    }
    fn account_limits_with_state<'a>(
        binary: &'a str,
        _directory: &'a str,
        store: &'a ObservedLimitsStore,
        signin_failure: Option<u64>,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, AccountLimits> {
        Box::pin(async move {
            Ok(super::account_limits::read_account_limits(
                Some(binary),
                store,
                signin_failure,
                stop,
                None,
            )
            .await)
        })
    }
    fn signed_in_account<'a>(stop: &'a CancellationToken) -> AgentFuture<'a, Option<u64>> {
        Box::pin(async move { Ok(super::account_limits::signed_in_account(stop).await) })
    }
    const KIND: &'static str = "antigravity";
    const LABEL: &'static str = "Antigravity";
    const ARGS: &'static [&'static str] = &["acp"];
    // `agy acp` (>= 1.5) sends `ask_question` via `elicitation/create` (`mode: "form"`).
    const FORM_ELICITATION: bool = true;
    const DELETE_LISTED: bool = true;
    const STORED_DELETE: bool = true;
    fn supports_prompt_steering(capabilities: &Value, version: Option<&str>) -> bool {
        if let Some(version) = version {
            if let Some(supported) = parse_version_supports_prompt_steering(version) {
                return supported;
            }
        }
        // `agy` 1.5.0 introduced concurrent `session/prompt` mid-turn steering
        // alongside `promptCapabilities.image` and `_meta.antigravity.turnUsage`.
        capabilities
            .pointer("/promptCapabilities/image")
            .and_then(Value::as_bool)
            == Some(true)
            || capabilities
                .pointer("/_meta/antigravity/turnUsage")
                .and_then(Value::as_bool)
                == Some(true)
    }
    fn delete_stored_session<'a>(
        binary: &'a str,
        id: &'a str,
        allow_missing: bool,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, ()> {
        Box::pin(delete_conversation_with_cli(
            binary,
            id,
            allow_missing,
            stop,
        ))
    }
    const LAUNCH_BYPASS: Option<LaunchBypass> = Some(LaunchBypass {
        before_index: 0,
        before: &[],
        after: &["--dangerously-skip-permissions"],
        env: &[],
    });
    const REQUIRE_MESSAGE_ID: bool = false;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    const PROVIDER_CONFIG: bool = false;
    const EFFORT_CONFIG: &'static str = "thought_level";
    // agy's `run_command` asks with
    // `rawInput: {CommandLine, WaitMsBeforeAsync, toolSummary}` (agy 1.4);
    // the ACP `command` stays accepted. agy names the tool in the request's
    // `title`, not `name` (`run_command` recorded live); the other tools are
    // the ones its binary's tool schemas name (agy 1.4, read from the
    // binary, not verified live) -- where agy states a `kind` of its own,
    // that kind wins.
    const PERMISSION_FIELDS: PermissionFields = PermissionFields {
        shell_command: &["CommandLine", "command"],
        tool_actions: &[
            ("view_file", "read"),
            ("list_dir", "list"),
            ("find_by_name", "glob"),
            ("grep_search", "grep"),
            ("read_url_content", "webfetch"),
            ("write_to_file", "write"),
            ("replace_file_content", "edit"),
            ("multi_replace_file_content", "edit"),
        ],
    };
    // agy 1.4.12 advertises `_meta.antigravity.systemPrompt.append`, but its
    // wire shape is undocumented and unverified; until it is, the task
    // sentence goes in the prompt.
    const TASK_SENTENCE_IN_PROMPT: bool = true;
    // Every child pays `authenticate` before `session/load`, which agy
    // answers only after two Google API calls (2.0-2.7 s measured): a cold
    // open is ~2.5-3 s, the load itself 0.1-0.4 s. So a released child is
    // kept an hour, not five minutes, at ~350 MB resident each
    // (docs/antigravity-protocol.md, "Idle retirement").
    const IDLE_TIMEOUT: Duration = Duration::from_secs(3600);
    // Without a stored login `agy` opens a browser sign-in and waits for it.
    const AUTHENTICATE: Option<Authenticate> = Some(Authenticate {
        method: "oauth-personal",
        timeout: Duration::from_secs(20),
        refusal: NOT_SIGNED_IN,
    });
    fn recovery_snapshot<'a>(
        _binary: &'a str,
        _directory: &'a str,
        id: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        Box::pin(super::store::recovery_snapshot(id, stop))
    }
    const STORE_ACTIVITY: bool = true;
    const TRANSCRIPT_USAGE: bool = true;
    fn transcript_modified(_directory: &str, id: &str) -> Option<std::time::SystemTime> {
        super::store::store_modified(id)
    }
    fn transcript_usage<'a>(
        _directory: &'a str,
        id: &'a str,
    ) -> AgentFuture<'a, Option<crate::agents::domain::TokensUsage>> {
        Box::pin(super::store::transcript_usage(id))
    }
    const PREVIEW_TIMELINE: bool = true;
    fn preview_timeline<'a>(
        _directory: &'a str,
        id: &'a str,
        limit: usize,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::TimelineItem>> {
        Box::pin(super::store::tail_timeline(id, limit, stop))
    }
    fn offline_sessions<'a>(
        directory: Option<&'a str>,
        _owned: std::collections::HashSet<String>,
        stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, Vec<Value>>> {
        Some(Box::pin(super::store::list(directory, stop)))
    }
    fn safe_error_message(error: &Value) -> Option<&'static str> {
        safe_error_message(error)
    }
}
pub type AntigravityDriver = AcpDriver<AntigravityProvider>;

/// Exact `agy` 1.4+ refusals only; other native text never reaches the App.
pub(crate) fn safe_error_message(error: &Value) -> Option<&'static str> {
    match (
        error.get("code").and_then(Value::as_i64),
        error.get("message").and_then(Value::as_str),
    ) {
        (Some(-32000), Some("Authentication required"))
        | (Some(-32800), Some("Sign-in was cancelled.")) => Some(NOT_SIGNED_IN),
        (Some(-32002), Some(msg))
            if msg == "Session not found" || msg.starts_with("Session not found: ") =>
        {
            Some(CONVERSATION_UNAVAILABLE)
        }
        _ => None,
    }
}

fn valid_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub(crate) fn parse_version_supports_prompt_steering(version: &str) -> Option<bool> {
    for token in version.split_whitespace() {
        let trimmed = token.trim_start_matches('v');
        let mut parts = trimmed.split('.');
        let Some(major) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let Some(minor_raw) = parts.next() else {
            continue;
        };
        let digits: String = minor_raw
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(minor) = digits.parse::<u32>() else {
            continue;
        };
        return Some((major, minor) >= (1, 5));
    }
    None
}

async fn delete_conversation_with_cli(
    binary: &str,
    id: &str,
    allow_missing: bool,
    stop: &CancellationToken,
) -> Result<(), crate::agents::ports::agent::AgentError> {
    use crate::agents::ports::agent::AgentError;
    use std::process::Stdio;

    if !valid_conversation_id(id) {
        return Err(AgentError::InvalidRequest(
            "Invalid Antigravity conversation ID".into(),
        ));
    }
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(["conversations", "clean", "--yes", "--", id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|err| {
        AgentError::NotAvailable(format!(
            "Could not run Antigravity conversation cleanup: {err}"
        ))
    })?;
    let output = tokio::select! {
        _ = stop.cancelled() => {
            return Err(AgentError::NotAvailable("Antigravity is shutting down".into()));
        }
        res = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => {
                    return Err(AgentError::RequestFailed(format!(
                        "Antigravity conversation cleanup failed: {err}"
                    )));
                }
                Err(_) => {
                    return Err(AgentError::RequestFailed(
                        "Timed out deleting Antigravity conversation".into(),
                    ));
                }
            }
        }
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{} {}", stderr.trim(), stdout.trim());
    let lower = combined.to_ascii_lowercase();
    if lower.contains("not found") {
        if allow_missing {
            return Ok(());
        }
        return Err(AgentError::SessionNotFound(id.to_owned()));
    }
    Err(AgentError::RequestFailed(format!(
        "Antigravity could not delete conversation {id}: {}",
        combined.trim()
    )))
}

fn extract_missing_placeholder_model_key(update: &Value) -> Option<String> {
    let title = update.get("title").and_then(Value::as_str)?;
    let lower = title.to_ascii_lowercase();
    if !lower.contains("unknown model key") || !lower.contains("model not found") {
        return None;
    }
    for token in title.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')) {
        if token.starts_with("MODEL_PLACEHOLDER_") && token.len() <= 64 {
            return Some(token.to_owned());
        }
    }
    Some("MODEL_PLACEHOLDER".to_owned())
}

/// The reset of the quota a refusal says Antigravity ran out of, from its
/// message or its data's.
fn quota_reset_of(error: &Value) -> Option<u64> {
    [
        error.get("message").and_then(Value::as_str),
        error.pointer("/data/message").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .find_map(parse_quota_reset_duration_ms)
}

pub(crate) fn parse_quota_reset_duration_ms(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("quota reached")
        || lower.contains("quota exhausted")
        || lower.contains("rate limit"))
    {
        return None;
    }
    let idx = lower.find("resets in ")?;
    let rest = lower[idx + "resets in ".len()..].trim_start();
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut total_secs: u64 = 0;
    let mut parsed_any = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            break;
        }
        let n = rest[num_start..i].parse::<u64>().ok()?;
        let mul = match bytes[i] {
            b'd' => 86_400,
            b'h' => 3_600,
            b'm' => 60,
            b's' => 1,
            _ => break,
        };
        i += 1;
        total_secs = total_secs.checked_add(n.checked_mul(mul)?)?;
        parsed_any = true;
    }
    (parsed_any && total_secs > 0)
        .then(|| total_secs.checked_mul(1000))
        .flatten()
}

fn record_exhausted_reset(store: &ObservedLimitsStore, now_ms: u64, delta_ms: u64) {
    let Some(resets_at_ms) = now_ms.checked_add(delta_ms) else {
        return;
    };
    store.update(|state| {
        if !state.is_object() {
            *state = serde_json::json!({});
        }
        let Some(root) = state.as_object_mut() else {
            return false;
        };
        root.insert(
            "exhausted_resets_at_ms".into(),
            serde_json::json!(resets_at_ms),
        );
        root.insert("observed_at_ms".into(), serde_json::json!(now_ms));
        true
    });
}

fn observe_quota_text_from_notice(store: &ObservedLimitsStore, update: &Value, now_ms: u64) {
    for key in ["message", "title"] {
        if let Some(text) = update.get(key).and_then(Value::as_str) {
            if let Some(delta_ms) = parse_quota_reset_duration_ms(text) {
                record_exhausted_reset(store, now_ms, delta_ms);
                return;
            }
        }
    }
    if let Some(content) = update.get("content") {
        if let Some(text) = content.as_str() {
            if let Some(delta_ms) = parse_quota_reset_duration_ms(text) {
                record_exhausted_reset(store, now_ms, delta_ms);
            }
        } else if let Some(text) = content.get("text").and_then(Value::as_str) {
            if let Some(delta_ms) = parse_quota_reset_duration_ms(text) {
                record_exhausted_reset(store, now_ms, delta_ms);
            }
        } else if let Some(items) = content.as_array() {
            for item in items {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    if let Some(delta_ms) = parse_quota_reset_duration_ms(text) {
                        record_exhausted_reset(store, now_ms, delta_ms);
                        return;
                    }
                }
            }
        }
    }
}

pub(crate) fn account_limits_at(
    store: &ObservedLimitsStore,
    signin_failure: Option<u64>,
    now_ms: u64,
) -> AccountLimits {
    if signin_failure.is_some() {
        return AccountLimits::unavailable("not_authenticated");
    }
    store.read(|state| {
        let Some(root) = state.as_object() else {
            return AccountLimits::unavailable("temporarily_unavailable");
        };
        let tier = root
            .get("tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned);
        let active_reset = root
            .get("exhausted_resets_at_ms")
            .and_then(Value::as_u64)
            .filter(|at| *at > now_ms);
        if tier.is_none() && active_reset.is_none() {
            return AccountLimits::unavailable("temporarily_unavailable");
        }
        let observed_at_ms = root
            .get("observed_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or(now_ms);
        AccountLimits {
            status: "available",
            reason: None,
            observed_at_ms,
            ordinary_usage_allowed: active_reset.map(|_| false),
            reset_credits: None,
            limits: vec![AccountLimit {
                id: "antigravity".into(),
                name: None,
                plan_type: tier,
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: active_reset.map(|_| "individual_quota_reached".into()),
                windows: active_reset
                    .into_iter()
                    .map(|at| AccountLimitWindow {
                        id: "quota".into(),
                        label: None,
                        unit: "percent".into(),
                        used: Some(100.0),
                        limit: Some(100.0),
                        remaining: Some(0.0),
                        window_duration_minutes: None,
                        resets_at_ms: Some(at),
                    })
                    .collect(),
            }],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_prompt_refused_as_out_of_quota_ends_as_quota_with_its_reset() {
        let refused = |error: Value| crate::agents::adapters::acp::client::Rejected {
            text: "Antigravity ACP request rejected (code -32603)".into(),
            error: Some(error),
        };
        let info = crate::agents::adapters::acp::session::prompt_failed::<AntigravityProvider>(
            &refused(json!({
                "code": -32603,
                "message": "Individual quota reached. Resets in 1h.",
            })),
        );
        assert_eq!(info.status, Some(429));
        assert_eq!(info.retry_after_ms, Some(3_600_000));
        assert!(info.message.contains("out of quota"), "{}", info.message);
        assert!(!info.message.contains("Individual"), "{}", info.message);
        let info = crate::agents::adapters::acp::session::prompt_failed::<AntigravityProvider>(
            &refused(json!({"code": -32603, "message": "Internal error"})),
        );
        assert_eq!((info.status, info.retry_after_ms), (None, None));
    }

    #[test]
    fn parses_quota_reset_durations_from_antigravity_messages() {
        let msg = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 122h54m22s.";
        assert_eq!(
            parse_quota_reset_duration_ms(msg),
            Some((122 * 3600 + 54 * 60 + 22) * 1000)
        );
        assert_eq!(
            parse_quota_reset_duration_ms("Quota exhausted; resets in 2d 4h 5s"),
            Some((2 * 86_400 + 4 * 3600 + 5) * 1000)
        );
        assert_eq!(
            parse_quota_reset_duration_ms("Normal status update without quota error"),
            None
        );
        assert_eq!(
            parse_quota_reset_duration_ms("Quota reached but no reset time"),
            None
        );
    }

    #[test]
    fn projects_tier_exhaustion_expiry_and_recovery_cleanly() {
        let store = ObservedLimitsStore::default();
        assert_eq!(
            account_limits_at(&store, Some(10), 1000).reason,
            Some("not_authenticated")
        );
        assert_eq!(
            account_limits_at(&store, None, 1000).reason,
            Some("temporarily_unavailable")
        );

        AntigravityProvider::observe_authenticate(
            &store,
            &json!({ "_meta": { "antigravity": { "tier": "google-ai-pro" } } }),
        );
        let tier_only = account_limits_at(&store, None, 1000);
        assert_eq!(tier_only.status, "available");
        assert_eq!(tier_only.ordinary_usage_allowed, None);
        assert_eq!(
            tier_only.limits[0].plan_type.as_deref(),
            Some("google-ai-pro")
        );
        assert!(tier_only.limits[0].windows.is_empty());
        assert!(crate::orchestration::is_account_limits_exhausted(&tier_only, None).is_none());

        observe_quota_text_from_notice(
            &store,
            &json!({
                "sessionUpdate": "notice",
                "severity": "error",
                "title": "Individual quota reached. Resets in 1h30m."
            }),
            1_000_000,
        );
        let exhausted = account_limits_at(&store, None, 1_500_000);
        assert_eq!(exhausted.ordinary_usage_allowed, Some(false));
        assert_eq!(
            exhausted.limits[0].limit_reached_reason.as_deref(),
            Some("individual_quota_reached")
        );
        assert_eq!(
            exhausted.limits[0].windows[0].resets_at_ms,
            Some(1_000_000 + 5_400_000)
        );
        assert!(crate::orchestration::is_account_limits_exhausted(&exhausted, None).is_some());

        // Past reset time stops reporting active exhaustion while preserving tier.
        let expired = account_limits_at(&store, None, 1_000_000 + 5_400_000);
        assert_eq!(expired.ordinary_usage_allowed, None);
        assert!(expired.limits[0].windows.is_empty());
        assert_eq!(
            expired.limits[0].plan_type.as_deref(),
            Some("google-ai-pro")
        );

        // Normal turn completion clears active exhaustion even before predicted reset.
        observe_quota_text_from_notice(
            &store,
            &json!({ "title": "Quota reached. Resets in 10m." }),
            2_000_000,
        );
        assert_eq!(
            account_limits_at(&store, None, 2_001_000).ordinary_usage_allowed,
            Some(false)
        );
        AntigravityProvider::observe_turn_end(&store);
        let recovered = account_limits_at(&store, None, 2_002_000);
        assert_eq!(recovered.ordinary_usage_allowed, None);
        assert!(recovered.limits[0].windows.is_empty());
    }

    #[test]
    fn recovers_cumulative_session_tokens_from_antigravity_transcript_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let logs_dir = dir
            .path()
            .join("brain")
            .join("42668ded-167c-4ab1-9698-f2b979dfabdf")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(
            logs_dir.join("transcript.jsonl"),
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"hi"}"#,
                "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","input_tokens":24523,"cache_read_tokens":0,"output_tokens":628}"#,
                "\n",
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","content":"tool output"}"#,
                "\n",
                r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","input_tokens":13642,"cache_read_tokens":24524,"output_tokens":249,"thought_tokens":80}"#,
                "\n"
            ),
        )
        .unwrap();

        let usage = super::super::store::transcript_usage_at(
            dir.path(),
            "42668ded-167c-4ab1-9698-f2b979dfabdf",
        )
        .expect("should recover session tokens");
        assert_eq!(usage.input, 24523 + 13642);
        assert_eq!(usage.output, 628 + 249);
        assert_eq!(usage.cache_read, Some(24524));
        assert_eq!(usage.reasoning, Some(80));
        assert_eq!(usage.cache_write, None);
    }

    #[test]
    fn detects_and_rewrites_poisoned_model_placeholder_catalog_notices() {
        let notice = serde_json::json!({
            "sessionUpdate": "notice",
            "severity": "error",
            "title": "agent executor error: generating and executing: unknown model key MODEL_PLACEHOLDER_M427: model not found"
        });
        assert!(AntigravityProvider::is_poisoned_model_catalog_notice(
            &notice
        ));
        let rewritten = AntigravityProvider::rewrite_notice(&notice).expect("rewritten notice");
        let title = rewritten["title"].as_str().unwrap();
        assert!(title.contains("MODEL_PLACEHOLDER_M427"));
        assert!(title.contains("reset the Antigravity worker"));

        let unrelated = serde_json::json!({
            "sessionUpdate": "notice",
            "severity": "error",
            "title": "Quota reached. Resets in 10m."
        });
        assert!(!AntigravityProvider::is_poisoned_model_catalog_notice(
            &unrelated
        ));
        assert!(AntigravityProvider::rewrite_notice(&unrelated).is_none());
    }

    #[test]
    fn parses_agy_models_output_and_groups_effort_variants() {
        let output = "\
\r⠋ Fetching available models...\rgemini-4-neon-xhigh           Gemini Neon (XHigh)
gemini-4-neon-high            Gemini Neon (High)
gemini-4-neon-low             Gemini Neon (Low)
gemini-pro-orchestrator       Orchestrator (Carbon)
claude-opus-5-5-medium        Claude Opus 5.5 (Medium)
claude-opus-5-5-high          Claude Opus 5.5 (High)
";
        let catalog = catalog_from_models_text(output);
        assert_eq!(catalog.models.len(), 3);

        let neon = &catalog.models[0];
        assert_eq!(neon.id, "gemini-4-neon");
        assert_eq!(neon.name, "Gemini Neon");
        let neon_efforts: Vec<&str> = neon
            .variants
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(neon_efforts, vec!["low", "high", "xhigh"]);

        let orch = &catalog.models[1];
        assert_eq!(orch.id, "gemini-pro-orchestrator");
        assert_eq!(orch.name, "Orchestrator (Carbon)");
        assert!(orch.variants.is_none());

        let opus = &catalog.models[2];
        assert_eq!(opus.id, "claude-opus-5-5");
        assert_eq!(opus.name, "Claude Opus 5.5");
        let opus_efforts: Vec<&str> = opus
            .variants
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(opus_efforts, vec!["medium", "high"]);
    }
}
