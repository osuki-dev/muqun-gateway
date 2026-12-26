//! `muqun-gateway mcp`: host configuration, the token helper hosts run, and
//! token revocation.

use std::path::{Path, PathBuf};

use clap::Subcommand;

use serde_json::{json, Value};

use super::local_api::{admin_request_with_timeouts, GatewayNotRunning};
use crate::mcp::hosts::{self, Host, TOKEN_ENV};
use crate::mcp::tokens::AssistantTokenStore as _;

#[derive(Subcommand)]
pub(crate) enum McpCommand {
    /// Print request headers with a fresh assistant token for the terminal
    /// pane this process runs in. Hosts run this; you rarely do.
    TokenHelper {
        /// Print only the token (for hosts that build the header themselves).
        #[arg(long)]
        bearer: bool,
        /// The gateway's config directory, when it is not the default. Hosts
        /// may run the helper with a stripped environment, so `mcp enable`
        /// writes this flag rather than relying on MUQUN_GATEWAY_CONFIG_DIR.
        #[arg(long, value_name = "DIR")]
        config_dir: Option<PathBuf>,
        /// The `/mcp` address the host was given: checked to be this gateway
        /// before a token is printed.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// The gateway's state directory, when it is not the default: where
        /// its identity file is.
        #[arg(long, value_name = "DIR")]
        state_dir: Option<PathBuf>,
        /// Immutable task authority for a shared Codex thread. Issuance still
        /// requires this gateway's admin credential and an eligible task.
        #[arg(long, value_name = "TASK_ID")]
        task_id: Option<String>,
        /// Service agent authority, independent of terminal process ancestry.
        #[arg(long, conflicts_with = "task_id", value_parser = ["codex"])]
        agent_id: Option<String>,
    },
    /// Revoke assistant tokens. A running gateway sees it on the next call.
    #[command(group(clap::ArgGroup::new("which").required(true).args(["all", "id"])))]
    Revoke {
        #[arg(long)]
        all: bool,
        /// A token id from the devices API.
        #[arg(long)]
        id: Option<String>,
    },
    /// Forget an earlier gateway's record that an agent here once ran work
    /// from another computer without naming the session. Remove those
    /// sessions first: this restores the agent's shared Muqun tools.
    ForgetDelegated {
        #[arg(value_parser = ["opencode", "codex"])]
        agent: String,
    },
    /// Point an MCP host (Claude Code, OpenCode, Codex, Pi) at this gateway.
    Enable {
        #[arg(value_enum)]
        host: Host,
        /// Project directory to write the host's project config into.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Gateway MCP URL. Defaults to the configured listen address (loopback
        /// for a wildcard one) and port.
        #[arg(long)]
        url: Option<String>,
    },
    /// Remove this gateway from a host's project config.
    Disable {
        #[arg(value_enum)]
        host: Host,
        #[arg(long)]
        project: Option<PathBuf>,
    },
}

fn default_url() -> String {
    match crate::load_config(None) {
        // Never an ephemeral fallback port: a config written now outlives
        // this run of the gateway.
        Ok(config) => crate::mcp::configured_url(&config.listen),
        Err(_) => crate::mcp::local_url(""),
    }
}

/// Merge the `muqun` entry into the project file at `path`; what to tell
/// the user.
fn enable_in_project(host: Host, path: &Path, url: &str, helper: &str) -> anyhow::Result<String> {
    let mut doc = crate::read_json_object_at(path)?.unwrap_or_default();
    if hosts::merge_entry(&mut doc, host, url, helper)? {
        crate::write_json_object_at(path, &doc)?;
        Ok(format!(
            "Wrote \"{}\" to {}",
            hosts::SERVER_NAME,
            path.display()
        ))
    } else {
        Ok(format!("{} already points at {url}", path.display()))
    }
}

/// The loopback warning for the configured listen address, if it needs one:
/// not when the running gateway serves `/mcp` on its own loopback listener.
fn listen_warning_for_this_gateway() -> Option<String> {
    let config = crate::load_config(None).ok()?;
    let recorded =
        crate::mcp::recorded_url(&config.listen) != crate::mcp::local_url(&config.listen);
    if recorded {
        return None;
    }
    crate::mcp::loopback_warning(&config.listen)
}

const MAX_ANCESTORS: usize = 12;
const NOT_IN_PANE: &str = "muqun: this process is not inside a terminal pane the gateway manages";
const MCP_DISABLED: &str = "muqun: MCP is disabled on this gateway (mcp.enabled = false)";
const HELPER_FAILED: &str = "muqun: could not get a token from the gateway";

/// The ppid in a `/proc/<pid>/stat` line: `pid (comm) state ppid ...`, where
/// `comm` may contain spaces and parens, so count from the last `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_ppid(stat: &str) -> Option<u32> {
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

/// Parent pid of `pid`, or `None` when it has none or cannot be read.
fn parent_pid(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_stat_ppid(&stat)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "ppid=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
}

/// Parents of `start`, nearest first, at most `limit` of them.
fn ancestor_chain(start: u32, limit: usize, parent_of: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut current = start;
    while chain.len() < limit {
        match parent_of(current) {
            Some(parent) if parent > 0 && !chain.contains(&parent) => {
                chain.push(parent);
                current = parent;
            }
            _ => break,
        }
    }
    chain
}

/// How `token-helper` ends for a given gateway answer: `Ok` carries nothing
/// more to do, `Err((exit_code, message))` is printed to stderr. A 404 that is
/// not `pane_not_found` is the route missing: MCP is switched off.
fn helper_outcome(status: u16, body: &Value) -> Result<(), (i32, String)> {
    match status {
        200 => Ok(()),
        404 if body["error"]["code"] == "pane_not_found" => Err((2, NOT_IN_PANE.into())),
        404 if body["error"]["code"] == "task_not_available" => Err((
            2,
            "muqun: this task cannot obtain an assistant token".into(),
        )),
        404 => Err((1, MCP_DISABLED.into())),
        other => Err((
            1,
            format!("muqun: the gateway refused the request (HTTP {other})"),
        )),
    }
}

fn token_helper(
    bearer: bool,
    config_dir: Option<PathBuf>,
    url: Option<String>,
    state_dir: Option<PathBuf>,
    task_id: Option<String>,
    agent_id: Option<String>,
) -> anyhow::Result<()> {
    let fail = |code: i32, message: String| -> ! {
        eprintln!("{message}");
        std::process::exit(code)
    };
    if let Some(dir) = config_dir {
        crate::platform::store::override_config_dir(dir);
    }
    // One fixed sentence for anything else: the error chain can name files
    // under the config directory, and this output lands in a host's log.
    // `MUQUN_LOG=debug` shows the details.
    let config = crate::load_config(None).unwrap_or_else(|error| {
        tracing::debug!("token-helper: {error:#}");
        fail(1, HELPER_FAILED.into())
    });
    // Identity before credentials: the host sends this token to the address
    // it was given at launch, so that address must be this gateway -- it
    // knows the secret identity this gateway wrote -- not a process that
    // took over a stale port.
    // An entry written before the address was baked in: it cannot be checked.
    let Some(url) = url else {
        fail(
            1,
            String::from(
                "muqun: this MCP entry is from an older gateway; run `muqun-gateway mcp enable` again",
            ),
        );
    };
    let file = match state_dir {
        Some(dir) => Ok(crate::mcp::identity_file_in(&dir)),
        None => crate::mcp::identity_file(),
    };
    let expected = file
        .ok()
        .and_then(|file| std::fs::read_to_string(file).ok())
        .unwrap_or_default();
    if let Err(refused) = crate::mcp::verify_identity(&url, expected.trim()) {
        tracing::warn!("{refused}");
        fail(1, refused);
    }
    let body = match (task_id, agent_id) {
        (Some(task_id), None) => json!({ "task_id": task_id }),
        (None, Some(agent_id)) => json!({ "agent_id": agent_id }),
        (None, None) => {
            json!({ "ancestor_pids": ancestor_chain(std::process::id(), MAX_ANCESTORS, parent_pid) })
        }
        _ => anyhow::bail!("choose task or agent authority, not both"),
    };
    let (status, value) = match admin_request_with_timeouts(
        &config,
        "POST",
        "/api/mcp/tokens",
        Some(&body),
        std::time::Duration::from_secs(2),
        std::time::Duration::from_secs(10),
    ) {
        Ok(reply) => reply,
        Err(error) if error.is::<GatewayNotRunning>() => {
            fail(1, "muqun: the gateway is not running".into())
        }
        Err(error) => {
            tracing::debug!("token-helper: {error:#}");
            fail(1, HELPER_FAILED.into())
        }
    };
    if let Err((code, message)) = helper_outcome(status, &value) {
        fail(code, message);
    }
    let Some(token) = value.get("token").and_then(Value::as_str) else {
        fail(1, "muqun: the gateway sent no token".into())
    };
    if bearer {
        println!("{token}");
    } else {
        // Claude Code `headersHelper` and Codex `http_headers_helper` both
        // read a JSON object of header names to string values.
        println!("{}", json!({ "Authorization": format!("Bearer {token}") }));
    }
    Ok(())
}

pub(crate) fn open_store(
) -> anyhow::Result<std::sync::Arc<crate::platform::store::sqlite::SqliteStore>> {
    let config = crate::load_config(None)?;
    let state = crate::state_dir()?;
    let key = crate::platform::store::db_key::key_for(&config.store, &state)?;
    crate::platform::store::sqlite::SqliteStore::open(
        &crate::store_db_path(&state),
        key,
        crate::platform::store::sqlite::ALL_MIGRATIONS,
    )
}

async fn forget_delegated(agent: String) -> anyhow::Result<()> {
    let db = open_store()?;
    let id = agent.clone();
    let forgot = db
        .call(move |c| crate::tasks::store_sqlite::forget_unrecorded_restriction(c, &id))
        .await?;
    // Sessions deleted in OpenCode itself leave rows the gateway would only
    // drop at its next adoption; ask OpenCode now. Other agents' sessions
    // still clear only when deleted through the gateway.
    let checked = if agent == "opencode" {
        Some(match crate::agents::runtime::running_opencode().await {
            Some(endpoint) => {
                Some(crate::agents::runtime::reconcile_opencode_restrictions(&db, &endpoint).await?)
            }
            None => None,
        })
    } else {
        None
    };
    let id = agent.clone();
    let block = db
        .call(move |c| crate::tasks::store_sqlite::runtime_block(c, &id))
        .await?;
    let has_mcp = match (&block, agent.as_str()) {
        (None, "opencode") => {
            let binary = crate::load_config(None)
                .ok()
                .and_then(|config| config.opencode.binary);
            match crate::agents::runtime::resolve_binary(binary.as_deref()) {
                Ok(binary) => crate::agents::runtime::opencode_service_has_mcp(&binary).await,
                Err(_) => false,
            }
        }
        _ => false,
    };
    print!(
        "{}",
        forget_report(&agent, forgot, checked, block.as_ref(), has_mcp)
    );
    Ok(())
}

/// What `forget-delegated` tells the owner. `checked` is `None` for an agent
/// whose sessions are not looked up, `Some(None)` when OpenCode was not
/// reachable. `has_mcp`: whether OpenCode's service is set up with the tools.
fn forget_report(
    agent: &str,
    forgot: bool,
    checked: Option<Option<crate::agents::runtime::Reconciled>>,
    block: Option<&crate::tasks::store_sqlite::RuntimeBlock>,
    has_mcp: bool,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if forgot {
        let _ = writeln!(
            out,
            "Forgot the unnamed delegated-session record an earlier gateway kept for {agent}."
        );
    }
    match checked {
        Some(Some(done)) if done.cleared > 0 => {
            let _ = writeln!(
                out,
                "Cleared {} retained session(s) OpenCode no longer has.",
                done.cleared
            );
        }
        _ => {}
    }
    match block {
        Some(block) => {
            let _ = writeln!(
                out,
                "{agent}'s Muqun tools stay withheld: {}",
                block.summary()
            );
            let lines = block.session_lines();
            if !lines.is_empty() {
                let _ = writeln!(out, "\nSESSION  TITLE  DIRECTORY  SINCE (UTC)  WHY");
                for line in &lines {
                    let _ = writeln!(out, "{line}");
                }
                let _ = writeln!(out, "\n{}", block.delete_hint());
            }
            match checked {
                Some(None) if !block.sessions.is_empty() => {
                    let _ = writeln!(out, "OpenCode is not running, so these could not be checked; start it (`opencode service start`) and run this again.");
                }
                Some(Some(done)) if done.unanswered > 0 => {
                    let _ = writeln!(out, "OpenCode did not answer for {} of them; they stay withheld until it does. Run this again.", done.unanswered);
                }
                _ => {}
            }
        }
        None if agent == "opencode" => {
            let _ = writeln!(out, "Nothing withholds OpenCode's Muqun tools now.");
            let _ = writeln!(
                out,
                "{}",
                if has_mcp {
                    "The OpenCode service is set up with them; nothing else to do."
                } else {
                    "The OpenCode service was started without them. Run `opencode service stop` (this ends turns running in it); the gateway then starts it again with them."
                }
            );
        }
        None => {
            let _ = writeln!(out, "Nothing withholds {agent}'s Muqun tools now.");
        }
    }
    out
}

async fn revoke(all: bool, id: Option<String>) -> anyhow::Result<()> {
    let store = crate::mcp::tokens_sqlite::SqliteTokenStore::new(open_store()?);
    let count = match (all, id.as_deref()) {
        (true, _) => store.revoke_all().await?,
        (false, Some(id)) => usize::from(store.revoke(id).await?),
        (false, None) => anyhow::bail!("pass --all or --id <token_id>"),
    };
    tracing::info!(all, token_id = ?id, count, source = "cli", "MCP credential revocation requested");
    println!("Revoked {count} assistant token(s). A running gateway sees this on the next call.");
    Ok(())
}

pub(crate) async fn run_mcp_command(command: McpCommand) -> anyhow::Result<()> {
    match command {
        McpCommand::TokenHelper {
            bearer,
            config_dir,
            url,
            state_dir,
            task_id,
            agent_id,
        } => token_helper(bearer, config_dir, url, state_dir, task_id, agent_id)?,
        McpCommand::Revoke { all, id } => revoke(all, id).await?,
        McpCommand::ForgetDelegated { agent } => forget_delegated(agent).await?,
        McpCommand::Enable { host, project, url } => {
            let url = url.unwrap_or_else(default_url);
            let helper = hosts::helper_for_url(&url);
            if let Some(warning) = listen_warning_for_this_gateway() {
                println!("{warning}");
            }
            match (host.project_file(), project) {
                (Some(file), Some(project)) => {
                    let path = project.join(file);
                    println!("{}", enable_in_project(host, &path, &url, &helper)?);
                }
                _ => println!("{}", hosts::manual_steps(host, &url, &helper)),
            }
            match host {
                Host::Opencode => println!(
                    "\nThe gateway sets ${TOKEN_ENV} for the OpenCode service it starts. \
                     For OpenCode run by hand, inside a terminal pane the gateway manages:\n\
                     export {TOKEN_ENV}=$({helper} --bearer)"
                ),
                _ => println!("\nThe host runs `{helper}` for a fresh token."),
            }
        }
        McpCommand::Disable { host, project } => match (host.project_file(), project) {
            (Some(file), Some(project)) => {
                let path = project.join(file);
                let Some(mut doc) = crate::read_json_object_at(&path)? else {
                    println!("{} does not exist; nothing to remove", path.display());
                    return Ok(());
                };
                if hosts::remove_entry(&mut doc, host) {
                    crate::write_json_object_at(&path, &doc)?;
                    println!("Removed \"{}\" from {}", hosts::SERVER_NAME, path.display());
                } else {
                    println!("{} has no \"{}\" entry", path.display(), hosts::SERVER_NAME);
                }
            }
            _ => println!("{}", hosts::manual_removal(host)),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `forget-delegated` agrees with `muqun-gateway agent`: it reports the
    /// rows left after asking OpenCode, and only says nothing withholds the
    /// tools when none are, with whether OpenCode still needs a restart.
    #[test]
    fn forget_delegated_reports_what_still_withholds_the_tools() {
        use crate::agents::runtime::Reconciled;
        use crate::tasks::store_sqlite::{RestrictedSession, Restriction, RuntimeBlock};
        let block = RuntimeBlock {
            agent_id: "opencode".into(),
            sessions: vec!["ses_left".into()],
            details: vec![RestrictedSession {
                asid: "ses_left".into(),
                title: None,
                cwd: None,
                since_ms: None,
                reason: Some(Restriction::Remote),
            }],
            unrecorded: false,
        };
        let done = |cleared, unanswered| Reconciled {
            cleared,
            remaining: 1,
            unanswered,
        };
        let cases: [(_, _, _, &[&str], &[&str]); 5] = [
            (
                Some(Some(done(8, 0))),
                Some(&block),
                false,
                &[
                    "Cleared 8 retained",
                    "stay withheld: 1 retained",
                    "ses_left",
                    "opencode session delete",
                ],
                &["Nothing withholds", "not answer", "not running"],
            ),
            (
                Some(Some(done(0, 1))),
                Some(&block),
                false,
                &["did not answer for 1"],
                &["Cleared"],
            ),
            (
                Some(None),
                Some(&block),
                false,
                &["could not be checked"],
                &["Nothing withholds"],
            ),
            (
                Some(Some(done(9, 0))),
                None,
                false,
                &[
                    "Cleared 9",
                    "Nothing withholds",
                    "Run `opencode service stop`",
                ],
                &["withheld"],
            ),
            (
                Some(Some(done(0, 0))),
                None,
                true,
                &["nothing else to do"],
                &["service stop", "Cleared"],
            ),
        ];
        for (checked, block, has_mcp, present, absent) in cases {
            let out = forget_report("opencode", false, checked, block, has_mcp);
            for p in present {
                assert!(out.contains(p), "{p:?} missing from:\n{out}");
            }
            for a in absent {
                assert!(!out.contains(a), "{a:?} unexpected in:\n{out}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chain_starts_at_our_parent_and_is_bounded() {
        let chain = ancestor_chain(std::process::id(), MAX_ANCESTORS, parent_pid);
        assert!(!chain.is_empty());
        assert!(chain.len() <= MAX_ANCESTORS);
        assert_eq!(Some(chain[0]), parent_pid(std::process::id()));
    }

    #[test]
    fn chain_stops_at_the_limit_a_root_and_a_cycle() {
        assert_eq!(ancestor_chain(10, 2, |p| Some(p - 1)), vec![9, 8]);
        assert_eq!(
            ancestor_chain(3, 12, |p| (p > 1).then(|| p - 1)),
            vec![2, 1]
        );
        assert_eq!(ancestor_chain(5, 12, |_| Some(5)), vec![5]);
        assert!(ancestor_chain(5, 12, |_| None).is_empty());
    }

    #[test]
    fn stat_ppid_survives_parens_and_spaces_in_comm() {
        assert_eq!(parse_stat_ppid("1 (my (prog)) S 42 1 1 0"), Some(42));
        assert_eq!(parse_stat_ppid("7 (bash) S 3 7"), Some(3));
        assert_eq!(parse_stat_ppid("garbage"), None);
        assert_eq!(parse_stat_ppid("1 (x) S"), None);
    }

    #[test]
    fn helper_exit_codes_follow_the_gateway_status() {
        let none = Value::Null;
        let pane = json!({ "error": { "code": "pane_not_found", "message": "-" } });
        assert!(helper_outcome(200, &none).is_ok());
        assert_eq!(
            helper_outcome(404, &pane).unwrap_err(),
            (2, NOT_IN_PANE.into())
        );
        // The route itself is missing: MCP is off.
        assert_eq!(
            helper_outcome(404, &none).unwrap_err(),
            (1, MCP_DISABLED.into())
        );
        let other = json!({ "error": { "code": "not_found" } });
        assert_eq!(helper_outcome(404, &other).unwrap_err().0, 1);
        assert_eq!(helper_outcome(401, &none).unwrap_err().0, 1);
        assert_eq!(helper_outcome(500, &none).unwrap_err().0, 1);
    }

    /// `mcp enable claude --project`: the helper carries `--config-dir`
    /// exactly when the resolved config dir is not the default one.
    #[test]
    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    fn enable_bakes_a_non_default_config_dir_into_the_project_file() {
        let default = Path::new("/home/user/.config/muqun-gateway");
        let project = crate::test_state_dir().join(format!("proj-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&project).unwrap();
        let url = "http://127.0.0.1:23999/mcp";
        let written = |resolved: PathBuf| {
            let path = project.join(".mcp.json");
            let _ = std::fs::remove_file(&path);
            let baked = hosts::non_default_dir(resolved, default);
            let helper = hosts::helper_command(baked.as_deref());
            enable_in_project(Host::Claude, &path, url, &helper).unwrap();
            let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            doc["mcpServers"]["muqun"]["headersHelper"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            written(PathBuf::from("/tmp/demo/config")),
            "muqun-gateway mcp token-helper --config-dir /tmp/demo/config"
        );
        assert_eq!(
            written(default.to_path_buf()),
            "muqun-gateway mcp token-helper"
        );
    }

    #[test]
    fn token_helper_takes_a_config_dir() {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from([
            "muqun-gateway",
            "mcp",
            "token-helper",
            "--bearer",
            "--config-dir",
            "/tmp/demo/config",
            "--url",
            "http://127.0.0.1:23847/mcp",
        ])
        .unwrap();
        let crate::cli::Command::Mcp {
            command:
                McpCommand::TokenHelper {
                    bearer,
                    config_dir,
                    url,
                    ..
                },
        } = cli.command
        else {
            panic!("not token-helper");
        };
        assert!(bearer);
        assert_eq!(config_dir, Some(PathBuf::from("/tmp/demo/config")));
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:23847/mcp"));
    }

    #[test]
    fn shared_thread_helper_accepts_an_explicit_task_without_a_pid_override() {
        use clap::Parser as _;
        let id = crate::tasks::domain::TaskId::new().0;
        let cli = crate::Cli::try_parse_from([
            "muqun-gateway",
            "mcp",
            "token-helper",
            "--task-id",
            &id,
            "--url",
            "http://127.0.0.1:23847/mcp",
        ])
        .unwrap();
        assert!(matches!(cli.command, crate::cli::Command::Mcp {
            command: McpCommand::TokenHelper { task_id: Some(actual), .. }
        } if actual == id));
        assert!(crate::Cli::try_parse_from([
            "muqun-gateway",
            "mcp",
            "token-helper",
            "--ancestor-pid",
            "123"
        ])
        .is_err());
    }
}
