//! Grok Build's own ACP server, `grok agent stdio` (unified Grok Build CLI,
//! replacing the former Cursor CLI). The session lifecycle and reducer are
//! shared; this names its launch, login check, pre-session catalog, usage
//! reader, and native session store.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::acp::mapper;
use crate::agents::adapters::acp::recovery::NativeSnapshot;
use crate::agents::adapters::acp::session::{AcpDriver, AcpProvider, Authenticate, LaunchBypass};
use crate::agents::domain::{AgentCatalog, CommandInfo};
use crate::agents::ports::agent::{AgentError, AgentFuture};

pub(crate) const NOT_SIGNED_IN: &str =
    "Grok Build is not signed in on this computer; run `grok login` in a terminal";
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const STATUS_OUTPUT_LIMIT: u64 = 64 * 1024;
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const CATALOG_LINE_LIMIT: usize = 2 * 1024 * 1024;
/// A confirmed login is trusted this long before `grok whoami` runs again.
const SIGNED_IN_TTL: Duration = Duration::from_secs(600);

pub struct GrokProvider;
impl AcpProvider for GrokProvider {
    const KIND: &'static str = "grok";
    const LABEL: &'static str = "Grok Build";
    const ARGS: &'static [&'static str] = &["agent", "--no-leader", "stdio"];
    // Agent options belong after `agent`. The top-level flag controls the TUI,
    // not ACP. A private child avoids a shared leader resetting its permissions.
    const LAUNCH_BYPASS: Option<LaunchBypass> = Some(LaunchBypass {
        before_index: 1,
        before: &["--always-approve"],
        after: &[],
        env: &[],
    });
    const REQUIRE_MESSAGE_ID: bool = false;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    // Skills are listed among the slash commands; the files on disk tell
    // which they are.
    const SKILL_LAYOUT: Option<&'static crate::agents::adapters::acp::skills::SkillLayout> =
        Some(&crate::agents::adapters::acp::skills::GROK);
    const PROVIDER_CONFIG: bool = false;
    const EFFORT_CONFIG: &'static str = "reasoning_effort";
    // No system prompt in its ACP server, and MCP server instructions do not
    // reach the model.
    const TASK_SENTENCE_IN_PROMPT: bool = true;
    // Grok Build 2.0+ uses `~/.grok/auth.json` (`cached_token`) automatically
    // on `session/new` without an interactive `authenticate` round-trip.
    const AUTHENTICATE: Option<Authenticate> = None;
    const SIGNIN_REFUSAL: Option<&'static str> = Some(NOT_SIGNED_IN);
    fn signed_in<'a>(
        binary: &'a str,
        _stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, bool>> {
        Some(Box::pin(signed_in(binary)))
    }
    fn global_catalog<'a>(
        binary: &'a str,
        directory: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, AgentCatalog> {
        Box::pin(read_global_catalog(binary, directory, stop))
    }
    fn recovery_snapshot<'a>(
        _binary: &'a str,
        _directory: &'a str,
        id: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        Box::pin(super::store::recovery_snapshot(id, stop))
    }
    const STORE_ACTIVITY: bool = true;
    fn transcript_modified(_directory: &str, id: &str) -> Option<std::time::SystemTime> {
        super::store::store_modified(id)
    }
    const LIVE_TIMELINE: bool = true;
    fn live_timeline<'a>(
        _directory: &'a str,
        id: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::TimelineItem>> {
        Box::pin(super::store::live_timeline(id, stop))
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
    fn terminal_sessions<'a>(
        ids: Vec<String>,
        stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, Vec<Value>>> {
        Some(Box::pin(super::store::terminal_sessions(ids, stop)))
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
    fn account_limits<'a>(
        binary: &'a str,
        _directory: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, crate::agents::domain::account_limits::AccountLimits> {
        Box::pin(async move {
            Ok(super::account_limits::read_account_limits(Some(binary), stop, None).await)
        })
    }
}
pub type GrokDriver = AcpDriver<GrokProvider>;

/// Exact Grok Build CLI refusals only; other native text never reaches the App.
pub(crate) fn safe_error_message(error: &Value) -> Option<&'static str> {
    let code = error.get("code").and_then(Value::as_i64);
    let msg = error.get("message").and_then(Value::as_str).unwrap_or("");
    if (code == Some(-32000) && msg == "Authentication required")
        || msg.contains("Not signed in")
        || msg.contains("Not logged in")
    {
        Some(NOT_SIGNED_IN)
    } else {
        None
    }
}

fn confirmed() -> &'static Mutex<HashMap<String, tokio::time::Instant>> {
    static CONFIRMED: std::sync::OnceLock<Mutex<HashMap<String, tokio::time::Instant>>> =
        std::sync::OnceLock::new();
    CONFIRMED.get_or_init(Default::default)
}

/// `grok whoami` reads the stored login and never starts a browser sign-in.
/// Only a positive answer is remembered.
async fn signed_in(binary: &str) -> Result<bool, AgentError> {
    if confirmed()
        .lock()
        .unwrap()
        .get(binary)
        .is_some_and(|at| at.elapsed() < SIGNED_IN_TTL)
    {
        return Ok(true);
    }
    let status = login_status(binary).await.ok_or_else(|| {
        AgentError::NotAvailable(
            "Could not check the Grok Build login; check that `grok whoami` runs on this computer"
                .into(),
        )
    })?;
    if status {
        confirmed()
            .lock()
            .unwrap()
            .insert(binary.to_owned(), tokio::time::Instant::now());
    }
    Ok(status)
}

async fn login_status(binary: &str) -> Option<bool> {
    use tokio::io::AsyncReadExt as _;
    let mut child = tokio::process::Command::new(binary)
        .arg("whoami")
        .env("NO_OPEN_BROWSER", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let read = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut stdout = stdout.take(STATUS_OUTPUT_LIMIT);
        let mut stderr = stderr.take(STATUS_OUTPUT_LIMIT);
        let _ = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        let _ = child.wait().await;
        out.push(b'\n');
        out.extend_from_slice(&err);
        Some(out)
    };
    let bytes = tokio::time::timeout(STATUS_TIMEOUT, read).await.ok()??;
    parse_login_status(&bytes)
}

/// Parses `grok whoami` output (`✓ Logged in as ...` vs `Not logged in` /
/// `Not signed in`), or legacy JSON `{"isAuthenticated": bool}` for test stubs.
pub(crate) fn parse_login_status(output: &[u8]) -> Option<bool> {
    if let Some(start) = output.iter().position(|byte| *byte == b'{') {
        if let Ok(val) = serde_json::from_slice::<Value>(&output[start..]) {
            if let Some(auth) = val.get("isAuthenticated").and_then(Value::as_bool) {
                return Some(auth);
            }
        }
    }
    let text = std::str::from_utf8(output).ok()?;
    let lower = text.to_ascii_lowercase();
    if lower.contains("not logged in") || lower.contains("not signed in") {
        Some(false)
    } else if lower.contains("logged in") {
        Some(true)
    } else {
        None
    }
}

/// Reads Grok Build's pre-session model and command catalog from a single
/// `grok agent stdio` `initialize` handshake, without calling `session/new`
/// (so no empty session folder is created on disk).
async fn read_global_catalog(
    binary: &str,
    directory: &str,
    stop: &CancellationToken,
) -> Result<AgentCatalog, AgentError> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let cwd = if std::path::Path::new(directory).is_dir() {
        directory
    } else {
        "/"
    };
    let mut child = tokio::process::Command::new(binary)
        .args(GrokProvider::ARGS)
        .current_dir(cwd)
        .env("NO_OPEN_BROWSER", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            AgentError::NotAvailable(format!("Could not start `grok agent stdio`: {e}"))
        })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AgentError::NotAvailable("grok agent stdio stdin unavailable".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AgentError::NotAvailable("grok agent stdio stdout unavailable".into()))?;

    let exchange = async {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "muqun-gateway", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let mut line = serde_json::to_vec(&req).ok()?;
        line.push(b'\n');
        stdin.write_all(&line).await.ok()?;
        stdin.flush().await.ok()?;

        let mut reader = BufReader::new(stdout);
        for _ in 0..16 {
            let mut buf = Vec::new();
            let n = (&mut reader)
                .take((CATALOG_LINE_LIMIT + 1) as u64)
                .read_until(b'\n', &mut buf)
                .await
                .ok()?;
            if n == 0 || buf.len() > CATALOG_LINE_LIMIT {
                return None;
            }
            let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_i64) == Some(1) {
                return msg.get("result").cloned();
            }
        }
        None
    };

    let result = tokio::select! {
        _ = stop.cancelled() => None,
        res = tokio::time::timeout(CATALOG_TIMEOUT, exchange) => res.ok().flatten(),
    };
    drop(stdin);
    let _ = child.kill().await;
    let _ = child.wait().await;

    let result = result.ok_or_else(|| {
        AgentError::Unsupported("Grok Build pre-session ACP initialize catalog unavailable".into())
    })?;
    let mut catalog = mapper::catalog_for(&result, GrokProvider::KIND);
    if let Some(cmds) = result
        .pointer("/_meta/availableCommands")
        .and_then(Value::as_array)
    {
        catalog.commands = cmds
            .iter()
            .filter_map(|cmd| {
                let name = cmd.get("name")?.as_str()?.trim();
                (!name.is_empty()).then(|| CommandInfo {
                    name: name.into(),
                    description: cmd
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    mode: None,
                    template: None,
                })
            })
            .collect();
    }
    if catalog.models.is_empty() {
        return Err(AgentError::Unsupported(
            "Grok Build initialize did not include modelState".into(),
        ));
    }
    Ok(catalog)
}
