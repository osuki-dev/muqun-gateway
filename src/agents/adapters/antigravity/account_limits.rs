//! Read-only Google Antigravity quota reader via the official `agy usage --json` CLI.
//!
//! Combines live ACP session observations (`_meta.antigravity.tier` and
//! quota-reached reset countdowns) with the official non-interactive
//! `agy usage --json` command. Never scrapes private HTTP endpoints or OAuth
//! access tokens, never writes to disk or keyring, and never triggers browser
//! sign-in flows.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use super::driver::account_limits_at;
use crate::agents::adapters::acp::session::ObservedLimitsStore;
use crate::agents::adapters::t3::client::ms_from_iso;
use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

const MAX_TOKEN_FILE_BYTES: usize = 256 * 1024;
const MAX_CLI_OUTPUT_BYTES: usize = 64 * 1024;
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_GROUPS: usize = 16;
const MAX_WINDOWS_PER_GROUP: usize = 16;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub agy_program: Option<PathBuf>,
    pub app_data_dir: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub now_ms: Option<u64>,
    pub file_only: bool,
}

/// An opaque key of the account a stored login names (its
/// `id_token_email`), to compare logins without keeping the address.
fn account_key(root: &serde_json::Map<String, Value>) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};
    let email = root
        .get("id_token_email")
        .or_else(|| root.get("token")?.get("id_token_email"))?
        .as_str()?
        .trim()
        .to_ascii_lowercase();
    if email.is_empty() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    email.hash(&mut hasher);
    Some(hasher.finish())
}

/// The account `agy` signs in as when started now: the login slot's
/// `id_token_email` hash, used to retire warm ACP children after an account
/// switch (`16df8d6`).
pub(crate) async fn signed_in_account(stop: &CancellationToken) -> Option<u64> {
    resolve_signed_in_account(&TestOverrides::default(), stop).await
}

async fn resolve_signed_in_account(
    overrides: &TestOverrides,
    stop: &CancellationToken,
) -> Option<u64> {
    if let Some(token_file) = &overrides.token_file {
        let val = read_regular_json(token_file, MAX_TOKEN_FILE_BYTES)?;
        return val.as_object().and_then(account_key);
    }

    let app_data_dir = resolve_app_data_dir(overrides);
    let mut candidate_files = Vec::new();
    if let Some(dir) = &app_data_dir {
        candidate_files.push(dir.join("keyring").join("antigravity-oauth-token"));
        candidate_files.push(dir.join("antigravity-oauth-token"));
    }
    if !overrides.file_only {
        if let Some(home) = dirs::home_dir() {
            candidate_files.push(home.join(".gemini").join("jetski-standalone-oauth-token"));
        }
    }

    for path in candidate_files {
        if let Some(val) = read_regular_json(&path, MAX_TOKEN_FILE_BYTES) {
            if let Some(key) = val.as_object().and_then(account_key) {
                return Some(key);
            }
        }
    }

    #[cfg(unix)]
    if !overrides.file_only {
        for (service, username) in [
            ("gemini", "antigravity"),
            ("antigravity-oauth-token", "gemini"),
        ] {
            if let Some(val) = read_secret_tool_json(service, username, stop).await {
                if let Some(key) = val.as_object().and_then(account_key) {
                    return Some(key);
                }
            }
        }
    }

    #[cfg(not(unix))]
    let _ = stop;

    None
}

fn bounded_str(v: &Value, max_chars: usize) -> Option<String> {
    let trimmed = v.as_str()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

pub(crate) fn valid_access_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Parse RFC 3339 timestamps (`YYYY-MM-DDTHH:MM:SS[.fffffffff](Z|+HH:MM|-HH:MM)`)
/// into Unix epoch milliseconds.
pub(crate) fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() < 20 || trimmed.len() > 64 {
        return None;
    }
    let (stem, offset_sign, offset_ms): (&str, i8, u64) = if let Some(s) = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))
    {
        (s, 0, 0)
    } else if trimmed.len() > 6 {
        let split_at = trimmed.len() - 6;
        if !trimmed.is_char_boundary(split_at) {
            return None;
        }
        let (s, tz) = trimmed.split_at(split_at);
        let tz_bytes = tz.as_bytes();
        let sign = match tz_bytes[0] {
            b'+' => 1i8,
            b'-' => -1i8,
            _ => return None,
        };
        if tz_bytes[3] != b':' {
            return None;
        }
        let hh: u64 = tz[1..3].parse().ok()?;
        let mm: u64 = tz[4..6].parse().ok()?;
        if hh > 23 || mm > 59 {
            return None;
        }
        (s, sign, (hh * 3600 + mm * 60) * 1000)
    } else {
        return None;
    };

    let (date, time) = stem.split_once('T').or_else(|| stem.split_once('t'))?;
    if let Some((hms, frac)) = time.split_once('.') {
        if hms.is_empty() || frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let normalized = format!("{date}T{hms}.{}Z", &frac[..frac.len().min(3)]);
        let local_ms = ms_from_iso(&normalized)?;
        apply_tz_offset(local_ms, offset_sign, offset_ms)
    } else {
        let normalized = format!("{date}T{time}Z");
        let local_ms = ms_from_iso(&normalized)?;
        apply_tz_offset(local_ms, offset_sign, offset_ms)
    }
}

fn apply_tz_offset(local_ms: u64, sign: i8, offset_ms: u64) -> Option<u64> {
    let utc_ms = match sign {
        0 => local_ms,
        1 => local_ms.checked_sub(offset_ms)?,
        -1 => local_ms.checked_add(offset_ms)?,
        _ => return None,
    };
    (utc_ms <= 8_640_000_000_000_000).then_some(utc_ms)
}

fn read_regular_bytes(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_regular_json(path: &Path, max_bytes: usize) -> Option<Value> {
    let bytes = read_regular_bytes(path, max_bytes)?;
    serde_json::from_slice(&bytes).ok()
}

fn resolve_app_data_dir(overrides: &TestOverrides) -> Option<PathBuf> {
    if let Some(dir) = &overrides.app_data_dir {
        return Some(dir.clone());
    }
    if let Ok(raw) = std::env::var("AGY_APP_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".gemini").join("antigravity-cli"))
}

#[cfg(unix)]
fn verified_user_dbus_env() -> Option<(String, String)> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    // SAFETY: `geteuid` has no preconditions and reads process credentials only.
    let euid = unsafe { libc::geteuid() };
    let runtime_dir = PathBuf::from(format!("/run/user/{euid}"));
    let bus_socket = runtime_dir.join("bus");
    let meta = std::fs::symlink_metadata(&bus_socket).ok()?;
    if !meta.file_type().is_socket() || meta.uid() != euid {
        return None;
    }
    Some((
        format!("unix:path={}", bus_socket.display()),
        runtime_dir.to_string_lossy().into_owned(),
    ))
}

#[cfg(unix)]
fn apply_user_dbus_env_if_missing(cmd: &mut tokio::process::Command) {
    let has_dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    if !has_dbus {
        if let Some((dbus_addr, runtime_dir)) = verified_user_dbus_env() {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", dbus_addr);
            let has_xdg = std::env::var("XDG_RUNTIME_DIR")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            if !has_xdg {
                cmd.env("XDG_RUNTIME_DIR", runtime_dir);
            }
        }
    }
}

#[cfg(unix)]
async fn read_secret_tool_json(
    service: &str,
    username: &str,
    stop: &CancellationToken,
) -> Option<Value> {
    serde_json::from_slice(&read_secret_tool(service, username, stop).await?).ok()
}

/// One secret from the user's keyring (`secret-tool lookup`), bounded.
#[cfg(unix)]
pub(crate) async fn read_secret_tool(
    service: &str,
    username: &str,
    stop: &CancellationToken,
) -> Option<Vec<u8>> {
    read_secret_tool_attr(service, "username", username, stop).await
}

/// One secret from the user's keyring (`secret-tool lookup service <s> <attr_key> <attr_val>`), bounded.
#[cfg(unix)]
pub(crate) async fn read_secret_tool_attr(
    service: &str,
    attr_key: &str,
    attr_val: &str,
    stop: &CancellationToken,
) -> Option<Vec<u8>> {
    let bin = crate::agents::tasks::find_on_path("secret-tool")?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["lookup", "service", service, attr_key, attr_val])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    apply_user_dbus_env_if_missing(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;

    let read_fut = async {
        let mut buf = Vec::new();
        let mut limited = stdout.take(MAX_CLI_OUTPUT_BYTES as u64 + 1);
        limited.read_to_end(&mut buf).await.ok()?;
        if buf.len() > MAX_CLI_OUTPUT_BYTES {
            return None;
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        Some(buf)
    };

    tokio::select! {
        _ = stop.cancelled() => None,
        res = tokio::time::timeout(Duration::from_secs(3), read_fut) => res.ok().flatten(),
    }
}

fn resolve_agy_program(driver_binary: Option<&str>, overrides: &TestOverrides) -> Option<PathBuf> {
    if let Some(program) = &overrides.agy_program {
        return crate::agents::runtime::AntigravityConfig {
            enabled: true,
            binary: Some(program.to_string_lossy().into_owned()),
            ..Default::default()
        }
        .resolve_binary()
        .ok();
    }
    if let Some(bin) = driver_binary.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(bin).is_absolute() {
            return crate::agents::runtime::AntigravityConfig {
                enabled: true,
                binary: Some(bin.to_owned()),
                ..Default::default()
            }
            .resolve_binary()
            .ok();
        }
        if let Some(found) = crate::agents::tasks::find_on_path(bin) {
            return Some(found);
        }
    }
    crate::agents::runtime::AntigravityConfig::default()
        .resolve_binary()
        .ok()
}

enum CliUsageOutcome {
    Json(Value),
    NotAuthenticated,
    TemporarilyUnavailable,
}

fn mentions_unauthenticated(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not_authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("authentication required")
        || lower.contains("not authenticated")
        || lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("login required")
        || lower.contains("sign in")
        || lower.contains("log in")
        || lower.contains("gemini_api_key")
}

fn json_indicates_unauthenticated(value: &Value) -> bool {
    for ptr in [
        "/error/code",
        "/error/message",
        "/error/status",
        "/message",
        "/reason",
        "/command/error/code",
        "/command/error/message",
        "/command/message",
    ] {
        if let Some(text) = value.pointer(ptr).and_then(Value::as_str) {
            if mentions_unauthenticated(text) {
                return true;
            }
        }
    }
    if let Some(err_str) = value.get("error").and_then(Value::as_str) {
        if mentions_unauthenticated(err_str) {
            return true;
        }
    }
    false
}

async fn run_agy_usage_json(
    program: &Path,
    overrides: &TestOverrides,
    stop: &CancellationToken,
) -> CliUsageOutcome {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = &overrides.app_data_dir {
        cmd.env("AGY_APP_DATA_DIR", dir);
    }
    #[cfg(unix)]
    if overrides.agy_program.is_none() {
        apply_user_dbus_env_if_missing(&mut cmd);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return CliUsageOutcome::TemporarilyUnavailable,
    };
    let Some(stdout) = child.stdout.take() else {
        return CliUsageOutcome::TemporarilyUnavailable;
    };
    let Some(stderr) = child.stderr.take() else {
        return CliUsageOutcome::TemporarilyUnavailable;
    };

    let read_fut = async {
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let mut out_limited = stdout.take(MAX_CLI_OUTPUT_BYTES as u64 + 1);
        let mut err_limited = stderr.take(MAX_CLI_OUTPUT_BYTES as u64 + 1);
        let (out_res, err_res) = tokio::join!(
            out_limited.read_to_end(&mut out_buf),
            err_limited.read_to_end(&mut err_buf),
        );
        if out_res.is_err() || err_res.is_err() {
            return None;
        }
        if out_buf.len() > MAX_CLI_OUTPUT_BYTES || err_buf.len() > MAX_CLI_OUTPUT_BYTES {
            return None;
        }
        let status = child.wait().await.ok()?;
        Some((status, out_buf, err_buf))
    };

    let waited = tokio::select! {
        _ = stop.cancelled() => None,
        res = tokio::time::timeout(CLI_TIMEOUT, read_fut) => res.ok().flatten(),
    };

    let Some((status, out_buf, err_buf)) = waited else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return CliUsageOutcome::TemporarilyUnavailable;
    };

    let parsed_json = serde_json::from_slice::<Value>(&out_buf).ok();
    let stderr_text = String::from_utf8_lossy(&err_buf);
    let stdout_text = String::from_utf8_lossy(&out_buf);

    if status.code() == Some(2) {
        return CliUsageOutcome::NotAuthenticated;
    }

    if let Some(val) = parsed_json {
        let envelope_status = val
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if status.success()
            && (envelope_status.eq_ignore_ascii_case("SUCCESS")
                || (envelope_status.is_empty()
                    && val
                        .pointer("/command/data/groups")
                        .or_else(|| val.get("groups"))
                        .is_some()))
        {
            return CliUsageOutcome::Json(val);
        }
        if json_indicates_unauthenticated(&val) || mentions_unauthenticated(&stderr_text) {
            return CliUsageOutcome::NotAuthenticated;
        }
        return CliUsageOutcome::TemporarilyUnavailable;
    }

    if mentions_unauthenticated(&stderr_text) || mentions_unauthenticated(&stdout_text) {
        return CliUsageOutcome::NotAuthenticated;
    }

    CliUsageOutcome::TemporarilyUnavailable
}

fn live_store_state(store: &ObservedLimitsStore, now_ms: u64) -> (Option<String>, Option<u64>) {
    store.read(|state| {
        let Some(root) = state.as_object() else {
            return (None, None);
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
        (tier, active_reset)
    })
}

fn tier_value_str(v: &Value) -> Option<String> {
    if let Some(s) = bounded_str(v, 256) {
        return (s != "Antigravity").then_some(s);
    }
    let obj = v.as_object()?;
    if let Some(name) = obj.get("name").and_then(|n| bounded_str(n, 256)) {
        if name != "Antigravity" {
            return Some(name);
        }
    }
    obj.get("id").and_then(|id| bounded_str(id, 256))
}

fn extract_plan_tier(data: &Value, live_tier: Option<&str>) -> Option<String> {
    for key in [
        "paid_tier",
        "paidTier",
        "plan_type",
        "planType",
        "tier",
        "current_tier",
        "currentTier",
    ] {
        if let Some(tier) = data.get(key).and_then(tier_value_str) {
            return Some(tier);
        }
    }
    live_tier.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn window_order_rank(w: &AccountLimitWindow) -> u8 {
    match w.window_duration_minutes {
        Some(300) => 0,
        Some(10_080) => 1,
        Some(_) => 2,
        None => 3,
    }
}

fn slugify_group_name(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    slug.trim_matches('-').to_owned()
}

fn classify_group_id(group_name: Option<&str>, index: usize) -> String {
    if let Some(name) = group_name.map(str::trim).filter(|s| !s.is_empty()) {
        if name.eq_ignore_ascii_case("Gemini Models") {
            return "antigravity-gemini".into();
        }
        if name.eq_ignore_ascii_case("Claude and GPT models") {
            return "antigravity-3p".into();
        }
        let slug = slugify_group_name(name);
        if !slug.is_empty() {
            return format!("antigravity-{slug}");
        }
    }
    format!("antigravity-group-{}", index + 1)
}

fn map_usage_bucket(bucket: &Value, index: usize) -> Option<AccountLimitWindow> {
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = bucket
        .get("id")
        .and_then(|v| bounded_str(v, 128))
        .unwrap_or_else(|| format!("window-{}", index + 1));

    let raw_win = bucket
        .get("window")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let display_name = bucket.get("name").and_then(|v| bounded_str(v, 256));

    let (window_duration_minutes, label) = if raw_win.eq_ignore_ascii_case("5h") {
        (Some(300), None)
    } else if raw_win.eq_ignore_ascii_case("weekly")
        || raw_win.eq_ignore_ascii_case("7d")
        || raw_win.eq_ignore_ascii_case("1w")
    {
        (Some(10_080), None)
    } else if !raw_win.is_empty() {
        (
            None,
            display_name.or_else(|| Some(raw_win.chars().take(256).collect())),
        )
    } else {
        (None, display_name)
    };

    // `agy usage --json` emits `"1970-01-01T00:00:00Z"` (`ms == 0`) for untouched
    // windows that do not have an active reset timer yet; map `0` to `None`.
    let resets_at_ms = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms)
        .filter(|&ms| ms > 0);

    let frac = bucket
        .get("remaining_fraction")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let remaining = (frac * 100.0).clamp(0.0, 100.0);
    let used = (100.0 - remaining).clamp(0.0, 100.0);

    Some(AccountLimitWindow {
        id,
        label,
        unit: "percent".into(),
        used: Some(used),
        limit: Some(100.0),
        remaining: Some(remaining),
        window_duration_minutes,
        resets_at_ms,
    })
}

fn windows_exhausted(windows: &[AccountLimitWindow]) -> bool {
    !windows.is_empty()
        && windows.iter().any(|w| {
            w.remaining.is_some_and(|r| r <= 0.0)
                || (w.unit == "percent" && w.used.is_some_and(|u| u >= 100.0))
        })
}

pub(crate) fn project_cli_usage(
    payload: &Value,
    store: &ObservedLimitsStore,
    now_ms: u64,
) -> Option<AccountLimits> {
    let data = payload
        .pointer("/command/data")
        .or_else(|| payload.get("data"))
        .unwrap_or(payload);
    let groups = data.get("groups")?.as_array()?;

    let (live_tier, active_reset) = live_store_state(store, now_ms);
    let plan_type = extract_plan_tier(data, live_tier.as_deref());

    let mut limits = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for (gi, group) in groups.iter().take(MAX_GROUPS).enumerate() {
        let Some(raw_buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let mut windows: Vec<AccountLimitWindow> = raw_buckets
            .iter()
            .take(MAX_WINDOWS_PER_GROUP)
            .enumerate()
            .filter_map(|(wi, b)| map_usage_bucket(b, wi))
            .collect();
        if windows.is_empty() {
            continue;
        }
        windows.sort_by_key(window_order_rank);

        let name = group.get("name").and_then(|v| bounded_str(v, 256));
        let base_id = classify_group_id(name.as_deref(), gi);
        let id = if seen_ids.insert(base_id.clone()) {
            base_id
        } else {
            let dedup = format!("{base_id}-{}", gi + 1);
            seen_ids.insert(dedup.clone());
            dedup
        };
        let is_first = limits.is_empty();
        let exhausted = windows_exhausted(&windows);
        limits.push(AccountLimit {
            id,
            name,
            plan_type: if is_first { plan_type.clone() } else { None },
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: exhausted.then(|| "quota_exhausted".into()),
            windows,
        });
    }

    if limits.is_empty() {
        return None;
    }

    let all_buckets_exhausted = limits
        .iter()
        .all(|b| b.limit_reached_reason.is_some() || windows_exhausted(&b.windows));
    let any_window_present = limits.iter().any(|b| !b.windows.is_empty());

    let ordinary_usage_allowed = if all_buckets_exhausted
        || (active_reset.is_some() && limits.len() == 1)
    {
        if limits.len() == 1 && limits[0].limit_reached_reason.is_none() && active_reset.is_some() {
            limits[0].limit_reached_reason = Some("individual_quota_reached".into());
        }
        Some(false)
    } else if any_window_present {
        Some(true)
    } else {
        None
    };

    Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: now_ms,
        ordinary_usage_allowed,
        reset_credits: None,
        limits,
    })
}

fn fallback_or_unavailable(
    store: &ObservedLimitsStore,
    now_ms: u64,
    unavailable_reason: &'static str,
) -> AccountLimits {
    let live = account_limits_at(store, None, now_ms);
    if live.status == "available" {
        live
    } else {
        AccountLimits::unavailable(unavailable_reason)
    }
}

pub(crate) async fn read_account_limits(
    driver_binary: Option<&str>,
    store: &ObservedLimitsStore,
    signin_failure: Option<u64>,
    stop: &CancellationToken,
    overrides: Option<&TestOverrides>,
) -> AccountLimits {
    let default_overrides = TestOverrides::default();
    let ov = overrides.unwrap_or(&default_overrides);
    let now_ms = ov.now_ms.unwrap_or_else(crate::tasks::domain::now_ms);

    if signin_failure.is_some() {
        return AccountLimits::unavailable("not_authenticated");
    }

    let Some(program) = resolve_agy_program(driver_binary, ov) else {
        return fallback_or_unavailable(store, now_ms, "temporarily_unavailable");
    };

    let outcome = run_agy_usage_json(&program, ov, stop).await;

    // Record the slot's current account after `agy usage` (which refreshes the
    // stored login when needed) so warm children from a replaced login retire
    // once idle (`16df8d6`). Skip host keyring lookups in isolated mock tests.
    if overrides.is_none() || ov.token_file.is_some() || ov.app_data_dir.is_some() {
        if let Some(account) = resolve_signed_in_account(ov, stop).await {
            store.record_account(account);
        }
    }

    match outcome {
        CliUsageOutcome::Json(payload) => project_cli_usage(&payload, store, now_ms)
            .unwrap_or_else(|| fallback_or_unavailable(store, now_ms, "temporarily_unavailable")),
        CliUsageOutcome::NotAuthenticated => {
            fallback_or_unavailable(store, now_ms, "not_authenticated")
        }
        CliUsageOutcome::TemporarilyUnavailable => {
            fallback_or_unavailable(store, now_ms, "temporarily_unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::agents::adapters::acp::session::AcpProvider as _;
    #[cfg(unix)]
    use crate::agents::adapters::antigravity::driver::AntigravityProvider;
    use serde_json::json;

    #[cfg(unix)]
    fn write_mock_agy(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn rfc3339_parser_handles_utc_nanos_and_signed_offsets() {
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T15:31:05Z"),
            ms_from_iso("2026-11-28T15:31:05Z")
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T23:31:05.911047729+08:00"),
            ms_from_iso("2026-11-28T15:31:05.911Z")
        );
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T10:31:05.5-05:00"),
            ms_from_iso("2026-11-28T15:31:05.500Z")
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("2026-11-28T15:31:05.abcZ"), None);
        assert_eq!(parse_rfc3339_ms("not-a-timestamp"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parses_official_agy_usage_json_orders_5h_first_and_maps_epoch_zero_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let agy = write_mock_agy(
            dir.path(),
            "mock-agy",
            r#"if [ "$1" != "usage" ] || [ "$2" != "--json" ]; then
  echo "unexpected args: $@" >&2
  exit 64
fi
cat <<'EOF'
{
  "status": "SUCCESS",
  "command": {
    "name": "usage",
    "data": {
      "groups": [
        {
          "name": "Gemini Models",
          "buckets": [
            {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.1213187724351883,"reset_time":"2026-12-08T06:03:52Z"},
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.971470832824707,"reset_time":"2026-12-03T05:31:53Z"}
          ]
        },
        {
          "name": "Claude and GPT models",
          "buckets": [
            {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9497559070587158,"reset_time":"2026-12-09T14:24:39Z"},
            {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}
          ]
        },
        {
          "name": "Experimental Imagen",
          "buckets": [
            {"id":"img-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.5,"reset_time":"2026-12-03T06:00:00Z"}
          ]
        }
      ]
    }
  }
}
EOF"#,
        );

        let store = ObservedLimitsStore::default();
        AntigravityProvider::observe_authenticate(
            &store,
            &json!({ "_meta": { "antigravity": { "tier": "Google AI Ultra" } } }),
        );

        let now_ms = ms_from_iso("2026-12-03T01:00:00Z").unwrap();
        let stop = CancellationToken::new();
        let ov = TestOverrides {
            agy_program: Some(agy),
            now_ms: Some(now_ms),
            file_only: true,
            ..Default::default()
        };

        let limits = read_account_limits(None, &store, None, &stop, Some(&ov)).await;
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(limits.limits.len(), 3);

        let gemini = &limits.limits[0];
        assert_eq!(gemini.id, "antigravity-gemini");
        assert_eq!(gemini.name.as_deref(), Some("Gemini Models"));
        assert_eq!(gemini.plan_type.as_deref(), Some("Google AI Ultra"));
        assert!(gemini.limit_reached_reason.is_none());
        assert_eq!(gemini.windows.len(), 2);
        // Sorted 5h (300m) before weekly (10_080m).
        assert_eq!(gemini.windows[0].id, "gemini-5h");
        assert_eq!(gemini.windows[0].window_duration_minutes, Some(300));
        assert_eq!(gemini.windows[0].unit, "percent");
        assert_eq!(gemini.windows[0].limit, Some(100.0));
        assert!((gemini.windows[0].remaining.unwrap() - 97.1470832824707).abs() < 1e-6);
        assert!((gemini.windows[0].used.unwrap() - 2.8529167175293).abs() < 1e-6);
        assert_eq!(
            gemini.windows[0].resets_at_ms,
            ms_from_iso("2026-12-03T05:31:53Z")
        );

        assert_eq!(gemini.windows[1].id, "gemini-weekly");
        assert_eq!(gemini.windows[1].window_duration_minutes, Some(10_080));
        assert!((gemini.windows[1].remaining.unwrap() - 12.13187724351883).abs() < 1e-6);
        assert_eq!(
            gemini.windows[1].resets_at_ms,
            ms_from_iso("2026-12-08T06:03:52Z")
        );

        let claude = &limits.limits[1];
        assert_eq!(claude.id, "antigravity-3p");
        assert_eq!(claude.name.as_deref(), Some("Claude and GPT models"));
        assert_eq!(claude.plan_type, None);
        assert_eq!(claude.windows.len(), 2);
        assert_eq!(claude.windows[0].id, "3p-5h");
        assert_eq!(claude.windows[0].window_duration_minutes, Some(300));
        assert_eq!(claude.windows[0].remaining, Some(100.0));
        assert_eq!(claude.windows[0].used, Some(0.0));
        // CRITICAL: 1970-01-01T00:00:00Z MUST map to None, never Some(0).
        assert_eq!(claude.windows[0].resets_at_ms, None);
        assert_eq!(claude.windows[1].id, "3p-weekly");
        assert_eq!(claude.windows[1].window_duration_minutes, Some(10_080));
        assert_eq!(
            claude.windows[1].resets_at_ms,
            ms_from_iso("2026-12-09T14:24:39Z")
        );

        let other = &limits.limits[2];
        assert_eq!(other.id, "antigravity-experimental-imagen");
        assert_eq!(other.name.as_deref(), Some("Experimental Imagen"));
        assert_eq!(other.plan_type, None);

        assert!(crate::orchestration::is_account_limits_exhausted(&limits, None).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exhausted_buckets_report_quota_exhausted_and_ordinary_usage_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let partial = write_mock_agy(
            dir.path(),
            "agy-partial-exhausted",
            r#"cat <<'EOF'
{
  "status": "SUCCESS",
  "command": {
    "name": "usage",
    "data": {
      "groups": [
        {
          "name": "Gemini Models",
          "buckets": [
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0,"reset_time":"2026-12-03T05:31:53Z"}
          ]
        },
        {
          "name": "Claude and GPT models",
          "buckets": [
            {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.8,"reset_time":"2026-12-03T05:31:53Z"}
          ]
        }
      ]
    }
  }
}
EOF"#,
        );
        let all_exhausted = write_mock_agy(
            dir.path(),
            "agy-all-exhausted",
            r#"cat <<'EOF'
{
  "status": "SUCCESS",
  "command": {
    "name": "usage",
    "data": {
      "groups": [
        {
          "name": "Gemini Models",
          "buckets": [
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.0,"reset_time":"2026-12-03T05:31:53Z"}
          ]
        },
        {
          "name": "Claude and GPT models",
          "buckets": [
            {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0,"reset_time":"2026-12-09T14:24:39Z"},
            {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.4,"reset_time":"2026-12-03T05:31:53Z"}
          ]
        }
      ]
    }
  }
}
EOF"#,
        );

        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();
        let now_ms = ms_from_iso("2026-12-03T01:00:00Z").unwrap();

        let mixed = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(partial),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(mixed.status, "available");
        assert_eq!(mixed.ordinary_usage_allowed, Some(true));
        assert_eq!(
            mixed.limits[0].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );
        assert!(mixed.limits[1].limit_reached_reason.is_none());

        let none_left = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(all_exhausted),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(none_left.status, "available");
        assert_eq!(none_left.ordinary_usage_allowed, Some(false));
        assert_eq!(
            none_left.limits[0].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );
        assert_eq!(
            none_left.limits[1].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );
        assert!(crate::orchestration::is_account_limits_exhausted(&none_left, None).is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handles_exit_code_2_gemini_api_key_missing_binary_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let exit_two = write_mock_agy(
            dir.path(),
            "agy-exit-2",
            r#"echo '{"status":"ERROR","error":{"message":"Not signed in"}}'
exit 2"#,
        );
        let api_key_err = write_mock_agy(
            dir.path(),
            "agy-api-key",
            r#"echo "Usage quota is unavailable when using GEMINI_API_KEY" >&2
exit 1"#,
        );
        let sleep_agy = write_mock_agy(dir.path(), "agy-sleep", "sleep 30");
        let missing_agy = dir.path().join("does-not-exist");

        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();
        let now_ms = ms_from_iso("2026-12-03T01:00:00Z").unwrap();

        // 1. Exit code 2 -> not_authenticated.
        let unauth = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(exit_two.clone()),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(unauth.status, "unavailable");
        assert_eq!(unauth.reason, Some("not_authenticated"));

        // 2. GEMINI_API_KEY error -> not_authenticated.
        let api_key = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(api_key_err),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(api_key.status, "unavailable");
        assert_eq!(api_key.reason, Some("not_authenticated"));

        // 3. Missing binary -> temporarily_unavailable when store is empty, or live fallback when observed.
        let missing = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(missing_agy.clone()),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(missing.status, "unavailable");
        assert_eq!(missing.reason, Some("temporarily_unavailable"));

        // 4. Cancellation stops the child promptly -> temporarily_unavailable.
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();
        let cancelled = read_account_limits(
            None,
            &store,
            None,
            &cancel_token,
            Some(&TestOverrides {
                agy_program: Some(sleep_agy),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(cancelled.status, "unavailable");
        assert_eq!(cancelled.reason, Some("temporarily_unavailable"));

        // 5. Live session tier in ObservedLimitsStore serves as fallback on missing binary.
        AntigravityProvider::observe_authenticate(
            &store,
            &json!({ "_meta": { "antigravity": { "tier": "Google AI Pro" } } }),
        );
        let fallback = read_account_limits(
            None,
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                agy_program: Some(missing_agy),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(fallback.status, "available");
        assert_eq!(
            fallback.limits[0].plan_type.as_deref(),
            Some("Google AI Pro")
        );
    }

    #[tokio::test]
    async fn signed_in_account_hashes_email_from_token_slot_without_reading_oauth_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let tok_a = dir.path().join("slot-a.json");
        let tok_b = dir.path().join("slot-b.json");
        std::fs::write(
            &tok_a,
            serde_json::to_vec(&json!({ "id_token_email": "Alice@Example.com" })).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &tok_b,
            serde_json::to_vec(&json!({ "token": { "id_token_email": "bob@example.com" } }))
                .unwrap(),
        )
        .unwrap();
        let stop = CancellationToken::new();
        let key_a = resolve_signed_in_account(
            &TestOverrides {
                token_file: Some(tok_a),
                file_only: true,
                ..Default::default()
            },
            &stop,
        )
        .await
        .unwrap();
        let key_b = resolve_signed_in_account(
            &TestOverrides {
                token_file: Some(tok_b),
                file_only: true,
                ..Default::default()
            },
            &stop,
        )
        .await
        .unwrap();
        assert_ne!(key_a, key_b);
    }
}
