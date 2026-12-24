//! Per-agent live inspection, quota and fallback.

use super::*;

// ---- Per-Agent Live Inspection & Quality Gates --------------------------------------------

pub(super) struct AgentLiveSnapshot {
    pub(super) status_label: String,
    pub(super) activity_line: String,
    pub(super) waiting_attention: bool,
}

fn summarize_tool_headline(call: &muqun_gateway::agents::ToolCall) -> String {
    call.title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| concise_excerpt(t, 44))
        .unwrap_or_else(|| readable_catalog_id(&call.name))
}

pub(super) fn inspect_agent_live(
    s: &UiState,
    _k: &Kit,
    asid: Option<&str>,
    is_active_role: bool,
    language: Language,
) -> AgentLiveSnapshot {
    let Some(id) = asid.filter(|id| !id.is_empty() && !id.starts_with("new-")) else {
        return AgentLiveSnapshot {
            status_label: tr(language, "Pending start"),
            activity_line: tr(language, "Waiting for session assignment…"),
            waiting_attention: false,
        };
    };

    let perms = s.waiting_perms.get(id).map_or(0, Vec::len);
    let forms = s.waiting_forms.get(id).map_or(0, Vec::len);
    let waiting_attention = perms + forms > 0;
    let session_status = s.session_by_id(id).map(|info| info.status);

    let mut tool_count = 0usize;
    let mut running_headline: Option<String> = None;
    let mut last_headline: Option<String> = None;

    if let Some(tl) = s.timelines.get(id) {
        for item in &tl.items {
            match &item.part {
                AgentPart::Tool(call) => {
                    tool_count += 1;
                    let head = summarize_tool_headline(call);
                    if matches!(
                        call.state,
                        ToolCallStatus::Pending
                            | ToolCallStatus::Streaming
                            | ToolCallStatus::Running
                    ) {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                AgentPart::Shell {
                    command, status, ..
                } => {
                    tool_count += 1;
                    let head = concise_excerpt(command, 44);
                    if status == "running" {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                _ => {}
            }
        }
    }

    let waiting_attention = is_active_role && waiting_attention;
    if !is_active_role {
        running_headline = None;
    }
    let is_busy = is_active_role
        && (matches!(
            session_status,
            Some(AgentSessionStatus::Busy | AgentSessionStatus::Retry)
        ) || running_headline.is_some()
            || session_status.is_none());

    let status_label = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Failed)) {
        tr(language, "Failed")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Interrupted)) {
        tr(language, "Stopped")
    } else if is_busy {
        tr(language, "Running")
    } else {
        tr(language, "Completed")
    };

    let activity_line = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if let Some(running) = running_headline {
        format!("{}: {running}", tr_ref(language, "Active tool"))
    } else if is_busy {
        match last_headline {
            Some(last) if tool_count > 0 => {
                format!("{tool_count} {} · {last}", tr_ref(language, "tool calls"))
            }
            _ => tr(language, "Working…"),
        }
    } else if tool_count > 0 {
        format!("{tool_count} {}", tr_ref(language, "tool calls"))
    } else {
        tr(language, "Completed")
    };

    AgentLiveSnapshot {
        status_label,
        activity_line,
        waiting_attention,
    }
}

pub(super) fn diff_totals(files: &[MaoDeliverableFile]) -> (usize, usize) {
    files.iter().fold((0usize, 0usize), |(a, d), f| {
        (a.saturating_add(f.additions), d.saturating_add(f.deletions))
    })
}

pub(super) fn gate_status_colors(k: &Kit, status: &'static str) -> (Color, Color, Color) {
    match status {
        "completed" => (
            k.c.success.icon.alpha(0.12),
            k.c.success.icon.alpha(0.45),
            k.c.success.fg,
        ),
        "running" => (
            k.c.bg_accent.alpha(0.14),
            k.c.bg_accent.alpha(0.55),
            k.c.text_base,
        ),
        "warning" => (
            k.c.warning.icon.alpha(0.14),
            k.c.warning.icon.alpha(0.45),
            k.c.warning.fg,
        ),
        "failed" => (
            k.c.danger.icon.alpha(0.14),
            k.c.danger.icon.alpha(0.45),
            k.c.danger.fg,
        ),
        _ => (k.c.layer_02, k.c.border_weak, k.c.text_muted),
    }
}

pub(super) fn session_display_title(s: &UiState, run: &MaoRun) -> String {
    if !run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-") {
        // The live session includes renames made on App or another Desktop.
        // A run's original title is only a fallback for legacy internal labels.
        if let Some(info) = s.session_by_id(&run.coder_asid) {
            let t = info.title.trim();
            if !t.is_empty()
                && t != run.coder_asid
                && !t.starts_with("[Shepherd ")
                && !t.starts_with("[MAO ")
            {
                return t.to_string();
            }
        }
        if let Some(preserved) = s
            .orchestration
            .preserved_titles
            .get(&run.coder_asid)
            .map(String::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != run.coder_asid)
        {
            return preserved.to_string();
        }
    }
    concise_excerpt(&run.goal, 64)
}

pub(super) fn route_badge_el(
    k: &Kit,
    decision: &MaoRouteDecision,
    language: Language,
) -> Option<El> {
    let (label, fg) = if decision.action == "switch" {
        (tr_ref(language, "Auto-switched"), k.c.warning.fg)
    } else if decision.skip_review || decision.action == "direct_fast" {
        (tr_ref(language, "Fast path"), k.c.success.fg)
    } else if decision.cache_warm {
        (tr_ref(language, "Warm cache"), k.c.info.fg)
    } else {
        return None;
    };
    Some(
        row()
            .h(20.0)
            .px(6.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_weak.alpha(0.6))
            .child(text(label).font(k.ty.small_medium).color(fg).single_line()),
    )
}

fn short_candidate_model(model: &str) -> String {
    let tail = model.rsplit('/').next().unwrap_or(model).trim();
    if tail.is_empty() {
        return String::new();
    }
    readable_catalog_id(tail)
}

pub(super) fn candidate_health_strip(
    s: &UiState,
    k: &Kit,
    candidates: &[MaoCandidateStatus],
    key_prefix: &str,
) -> Option<El> {
    if candidates.is_empty() {
        return None;
    }
    let agents_with_model: std::collections::HashSet<String> = candidates
        .iter()
        .filter(|c| c.model.as_deref().is_some_and(|m| !m.trim().is_empty()))
        .map(|c| c.agent.to_ascii_lowercase())
        .collect();
    let mut seen_labels = std::collections::HashSet::new();
    let mut filtered = Vec::new();
    for c in candidates {
        let has_model = c.model.as_deref().is_some_and(|m| !m.trim().is_empty());
        if !has_model && agents_with_model.contains(&c.agent.to_ascii_lowercase()) {
            continue;
        }
        let agent_label = s.agent_name(&c.agent);
        let label = match c.model.as_deref().map(short_candidate_model) {
            Some(m) if !m.is_empty() => format!("{agent_label} · {m}"),
            _ => agent_label,
        };
        if seen_labels.insert(label.to_ascii_lowercase()) {
            filtered.push((c, label));
        }
    }
    if filtered.is_empty() {
        return None;
    }
    let mut strip = row()
        .key(format!("mao-health-{key_prefix}"))
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y();
    for (idx, (c, label)) in filtered.into_iter().take(6).enumerate() {
        let dot = match c.health.as_str() {
            "healthy" => k.c.success.icon,
            "exhausted" => k.c.warning.icon,
            _ => k.c.text_faint,
        };
        strip = strip.child(
            row()
                .key(format!("mao-cand-{key_prefix}-{idx}"))
                .h(22.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02)
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
                .child(agents::mark(&c.agent, 11.0, s.dark))
                .child(
                    text(label)
                        .font(k.ty.small)
                        .color(if c.health == "healthy" {
                            k.c.text_base
                        } else {
                            k.c.text_faint
                        })
                        .single_line(),
                ),
        );
    }
    Some(strip)
}

pub(super) fn advisor_box_el(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    language: Language,
    key_prefix: &str,
) -> Option<El> {
    if !run.advisor_running && run.advisor_summary.is_empty() {
        return None;
    }
    let adv_name = run
        .advisor_agent
        .as_deref()
        .map(|a| s.agent_name(a))
        .unwrap_or_else(|| tr(language, "Advisor"));
    let mut header = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(if run.advisor_running {
                    k.c.text_accent
                } else {
                    k.c.info.icon
                }),
        )
        .children(
            run.advisor_agent
                .as_deref()
                .map(|a| agents::mark(a, 12.0, s.dark)),
        )
        .child(
            text(format!("{} · {adv_name}", tr_ref(language, "Advisor")))
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .grow(1.0),
        );
    if let Some(ref adv_asid) = run.advisor_asid {
        if !adv_asid.is_empty() && !adv_asid.starts_with("new-") {
            let jump = adv_asid.clone();
            let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let agent = run.advisor_agent.clone();
            header = header.child(
                Button::new(tr_ref(language, "Enter session"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.remember_subagent_context_with_agent(
                            &jump,
                            parent.as_deref(),
                            agent.as_deref(),
                        );
                        s.open_session(&jump);
                    })
                    .build(k)
                    .key(format!("mao-adv-open-{key_prefix}")),
            );
        }
    }
    Some(
        col()
            .key(format!("mao-advisor-{key_prefix}"))
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(5.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.info.icon.alpha(0.35))
            .child(header)
            .child(
                if run.advisor_running && run.advisor_summary.trim().is_empty() {
                    text(tr(language, "Advisor consulting…"))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full()
                } else {
                    mao_summary_markdown(
                        k,
                        &format!("mao-advisor-md-{key_prefix}"),
                        run.advisor_summary.trim(),
                    )
                },
            ),
    )
}

pub(super) fn mao_summary_markdown(k: &Kit, key: &str, body: &str) -> El {
    let highlights: Vec<_> = super::parts::prose_accents(body, k)
        .into_iter()
        .map(|(range, paint)| (vec![range], paint))
        .collect();
    let style = super::parts::message_style(k)
        .body_font(k.ty.small.lh(k.ty.small.size * 1.62))
        .table_cell_padding(10.0, 7.0)
        .table_margin(10.0, 12.0)
        .code_block(k.c.layer_02, k.c.border_muted.alpha(0.45))
        .code_block_padding(12.0, 10.0)
        .code_margin(8.0, 8.0);
    rune_kit::Markdown::new(body)
        .highlights(highlights)
        .style(style)
        .selectable(true)
        .on_link_tx(|s: &mut UiState, url: &str, tx: &mut rune::Tx| {
            super::parts::open_markdown_link(s, url, tx);
        })
        .build(k)
        .key(key.to_string())
        .w_full()
}

pub(super) fn full_or_saved_coder_summary<'a>(
    s: &'a UiState,
    run: &'a MaoRun,
) -> std::borrow::Cow<'a, str> {
    let saved = run.coder_summary.trim();
    if !run.is_active() && (saved.ends_with('…') || saved.ends_with("...")) {
        let prefix = saved
            .trim_end_matches('…')
            .trim_end_matches("...")
            .trim_end();
        if prefix.chars().count() >= 40 {
            if let Some((_, full)) = latest_assistant_entry(&s.timelines, &run.coder_asid) {
                let full_trimmed = full.trim();
                if full_trimmed.starts_with(prefix) && full_trimmed.len() > saved.len() {
                    return std::borrow::Cow::Owned(concise_excerpt(full_trimmed, 4000));
                }
            }
        }
    }
    std::borrow::Cow::Borrowed(saved)
}

pub(super) fn format_elapsed_short(created_ms: u64, now: u64) -> Option<String> {
    if created_ms == 0 || now <= created_ms {
        return None;
    }
    let secs = (now - created_ms) / 1000;
    if secs < 5 {
        return None;
    }
    if secs < 60 {
        Some(format!("{secs}s"))
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            Some(format!("{mins}m"))
        } else {
            Some(format!("{mins}m {rem}s"))
        }
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        Some(format!("{hrs}h {mins}m"))
    }
}

pub(super) fn role_model_short(s: &UiState, role: &MaoRole) -> Option<String> {
    let m = role.model.as_ref()?;
    let display = catalog_for_agent(s, &role.agent)
        .and_then(|v| catalog_model_info(v, m))
        .map(|i| i.name.as_str());
    let name = format_model_name(m, "", display);
    if name.trim().is_empty() {
        return None;
    }
    Some(match m.variant.as_deref() {
        Some(v) if !v.trim().is_empty() => format!("{name} · {}", readable_catalog_id(v)),
        _ => name,
    })
}

pub(super) fn open_run_inspector(s: &mut UiState, run_id: &str) {
    s.orchestration.selected_run = Some(run_id.to_string());
    s.orchestration.finding_severity_filter = None;
    s.open_plugin_drawer("mao");
}

pub fn session_banner(s: &UiState, k: &Kit) -> Option<El> {
    let current_asid = s.selected.as_deref()?;
    session_banner_for(s, k, current_asid, false)
}

fn grok_window_applies_bare(window_id: &str, target_bare: Option<&str>) -> bool {
    let wid = window_id.trim().to_ascii_lowercase();
    if !matches!(
        wid.as_str(),
        "grok-api" | "grok-auto" | "cursor-api" | "cursor-auto"
    ) {
        return true;
    }
    let Some(bare) = target_bare.map(str::trim).filter(|m| !m.is_empty()) else {
        return true;
    };
    let is_auto = bare == "auto"
        || bare == "default"
        || bare.starts_with("auto[")
        || bare.starts_with("composer");
    if wid == "grok-auto" || wid == "cursor-auto" {
        is_auto
    } else {
        !is_auto
    }
}

fn bucket_json_exhausted_reason(
    bucket: &serde_json::Value,
    target_bare: Option<&str>,
) -> Option<String> {
    if bucket
        .get("spend_control_reached")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Some(
            bucket
                .get("limit_reached_reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "spend control limit reached".into()),
        );
    }
    if let Some(reason) = bucket
        .get("limit_reached_reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        return Some(reason.to_string());
    }
    if bucket
        .pointer("/individual_limit/remaining_percent")
        .and_then(|v| v.as_f64())
        .is_some_and(|pct| pct <= 0.5)
    {
        return Some("individual quota exhausted".into());
    }
    let is_grok = bucket
        .get("id")
        .and_then(|v| v.as_str())
        .is_some_and(|id| id.eq_ignore_ascii_case("grok") || id.eq_ignore_ascii_case("cursor"));
    if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
        for w in windows {
            let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if is_grok && !grok_window_applies_bare(wid, target_bare) {
                continue;
            }
            let label = w
                .get("label")
                .and_then(|v| v.as_str())
                .or_else(|| (!wid.is_empty()).then_some(wid))
                .unwrap_or("quota");
            if w.get("remaining")
                .and_then(|v| v.as_f64())
                .is_some_and(|r| r <= 0.0)
            {
                return Some(format!("rate window `{label}` exhausted"));
            }
            if let (Some(used), Some(cap)) = (
                w.get("used").and_then(|v| v.as_f64()),
                w.get("limit").and_then(|v| v.as_f64()),
            ) {
                if cap > 0.0 && used >= cap {
                    return Some(format!("rate window `{label}` reached 100%"));
                }
            }
            if w.get("unit")
                .and_then(|v| v.as_str())
                .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                && w.get("used")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|u| u >= 99.5)
            {
                return Some(format!("rate window `{label}` reached 100%"));
            }
        }
    }
    None
}

fn antigravity_chat_bucket_group(id: &str) -> Option<&'static str> {
    if id == "antigravity-gemini" || id.starts_with("antigravity-gemini-") {
        Some("gemini")
    } else if id == "antigravity-3p"
        || id.starts_with("antigravity-3p-")
        || id.starts_with("antigravity-claude")
    {
        Some("3p")
    } else {
        None
    }
}

fn antigravity_model_chat_group(bare: &str) -> Option<&'static str> {
    if bare.starts_with("gemini") || bare.starts_with("orchestrator") {
        Some("gemini")
    } else if bare.starts_with("claude") || bare.starts_with("gpt") {
        Some("3p")
    } else {
        None
    }
}

fn provider_scoped_bucket(id: &str) -> Option<&'static str> {
    if id == "opencode-go" {
        Some("opencode-go")
    } else if id == "pi-deepseek" || id.starts_with("pi-deepseek-") {
        Some("deepseek")
    } else if id == "pi-openrouter" {
        Some("openrouter")
    } else if id == "pi-github-copilot" {
        Some("github-copilot")
    } else if id == "pi-openai-codex" {
        Some("openai-codex")
    } else if id == "pi-openai-chatgpt" {
        Some("openai-chatgpt")
    } else {
        None
    }
}

pub(crate) fn agent_min_remaining_pct(
    s: &UiState,
    agent_id: &str,
    model: Option<&ModelRef>,
) -> Option<f64> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    let ordinary_allowed = raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool());
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    let all_provider_scoped = !buckets.is_empty()
        && buckets.iter().all(|b| {
            b.get("id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| provider_scoped_bucket(id).is_some())
        });
    if !all_provider_scoped && ordinary_allowed == Some(false) {
        return Some(0.0);
    }
    if buckets.is_empty() {
        return None;
    }
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let target_provider = model
        .map(|m| m.provider_id.trim())
        .filter(|p| !p.is_empty());
    let all_agy = buckets.iter().all(|b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("antigravity-"))
    });
    let agy_group = target_bare
        .as_deref()
        .and_then(antigravity_model_chat_group);
    let mut bucket_pcts: Vec<f64> = Vec::new();
    for bucket in buckets {
        let bucket_id = bucket.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if all_agy {
            let Some(chat_group) = antigravity_chat_bucket_group(bucket_id) else {
                continue;
            };
            if let Some(wanted) = agy_group {
                if chat_group != wanted {
                    continue;
                }
            }
        } else if all_provider_scoped {
            if let Some(provider) = target_provider {
                if !provider_scoped_bucket(bucket_id)
                    .is_some_and(|p| p.eq_ignore_ascii_case(provider))
                {
                    continue;
                }
            }
        } else if let (Some(limit_model), Some(target)) = (
            bucket
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|m| {
                    m.rsplit('/')
                        .next()
                        .unwrap_or(m)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|m| !m.is_empty()),
            target_bare.as_deref(),
        ) {
            if limit_model != target
                && !limit_model.contains(target)
                && !target.contains(&limit_model)
            {
                continue;
            }
        }
        let mut bucket_min: Option<f64> = None;
        let mut observe = |pct: f64| {
            let clamped = pct.clamp(0.0, 100.0);
            bucket_min = Some(match bucket_min {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        if let Some(pct) = bucket
            .pointer("/individual_limit/remaining_percent")
            .and_then(|v| v.as_f64())
        {
            observe(pct);
        }
        let is_grok =
            bucket_id.eq_ignore_ascii_case("grok") || bucket_id.eq_ignore_ascii_case("cursor");
        if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
            for w in windows {
                let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if is_grok && !grok_window_applies_bare(wid, target_bare.as_deref()) {
                    continue;
                }
                if w.get("unit")
                    .and_then(|v| v.as_str())
                    .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                {
                    if let Some(rem) = w.get("remaining").and_then(|v| v.as_f64()) {
                        observe(rem);
                    } else if let Some(used) = w.get("used").and_then(|v| v.as_f64()) {
                        observe(100.0 - used);
                    }
                }
            }
        }
        if let Some(pct) = bucket_min {
            bucket_pcts.push(pct);
        }
    }
    if bucket_pcts.is_empty() {
        return None;
    }
    // Independent multi-group pools (Antigravity chat groups, Pi provider
    // buckets) report the best available group when no specific group/provider
    // is pinned; single-account agents always report the tightest constraint.
    let independent_unpinned =
        (all_agy && agy_group.is_none()) || (all_provider_scoped && target_provider.is_none());
    let pct = if independent_unpinned {
        bucket_pcts.into_iter().reduce(f64::max)?
    } else {
        bucket_pcts.into_iter().reduce(f64::min)?
    };
    if all_provider_scoped
        && target_provider.is_none()
        && pct <= 0.0
        && ordinary_allowed == Some(true)
    {
        return None;
    }
    Some(pct)
}

pub(crate) fn agent_limits_exhausted(
    s: &UiState,
    agent_id: &str,
    model: Option<&ModelRef>,
) -> Option<String> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    let ordinary_allowed = raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool());
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    let all_provider_scoped = !buckets.is_empty()
        && buckets.iter().all(|b| {
            b.get("id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| provider_scoped_bucket(id).is_some())
        });
    if !all_provider_scoped && ordinary_allowed == Some(false) {
        return Some("account usage limit reached".into());
    }
    if buckets.is_empty() {
        return None;
    }
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let target_provider = model
        .map(|m| m.provider_id.trim())
        .filter(|p| !p.is_empty());
    let all_agy = buckets.iter().all(|b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("antigravity-"))
    });
    if all_agy {
        let chat_buckets: Vec<_> = buckets
            .iter()
            .filter(|b| {
                b.get("id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| antigravity_chat_bucket_group(id).is_some())
            })
            .collect();
        if chat_buckets.is_empty() {
            return None;
        }
        if let Some(wanted) = target_bare
            .as_deref()
            .and_then(antigravity_model_chat_group)
        {
            let matching: Vec<_> = chat_buckets
                .iter()
                .copied()
                .filter(|b| {
                    b.get("id")
                        .and_then(|v| v.as_str())
                        .and_then(antigravity_chat_bucket_group)
                        == Some(wanted)
                })
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten();
        }
        let reasons: Vec<_> = chat_buckets
            .iter()
            .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
            .collect();
        return (reasons.len() == chat_buckets.len())
            .then(|| reasons.into_iter().next())
            .flatten();
    }
    if all_provider_scoped {
        if let Some(provider) = target_provider {
            let matching: Vec<_> = buckets
                .iter()
                .filter(|b| {
                    b.get("id")
                        .and_then(|v| v.as_str())
                        .and_then(provider_scoped_bucket)
                        .is_some_and(|p| p.eq_ignore_ascii_case(provider))
                })
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten();
        }
        if ordinary_allowed == Some(true) {
            return None;
        }
        let reasons: Vec<_> = buckets
            .iter()
            .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
            .collect();
        return (reasons.len() == buckets.len())
            .then(|| reasons.into_iter().next())
            .flatten();
    }

    for bucket in buckets {
        if let (Some(limit_model), Some(target)) = (
            bucket
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|m| {
                    m.rsplit('/')
                        .next()
                        .unwrap_or(m)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|m| !m.is_empty()),
            target_bare.as_deref(),
        ) {
            if limit_model != target
                && !limit_model.contains(target)
                && !target.contains(&limit_model)
            {
                continue;
            }
        }
        if let Some(reason) = bucket_json_exhausted_reason(bucket, target_bare.as_deref()) {
            return Some(reason);
        }
    }
    None
}

fn session_quota_exhausted_reason(s: &UiState, asid: &str) -> Option<String> {
    if asid.is_empty() || asid.starts_with("new-") {
        return None;
    }
    let info = s.session_by_id(asid)?;
    if let Some(reason) = agent_limits_exhausted(s, &info.agent_id, info.model.as_ref()) {
        return Some(reason);
    }
    if info.status == AgentSessionStatus::Failed {
        if let Some((_, last_text)) = latest_assistant_entry(&s.timelines, asid) {
            if muqun_gateway::orchestration::is_quota_or_capacity_error(&last_text) {
                return Some(concise_excerpt(&last_text, 120));
            }
        }
    }
    None
}

fn desktop_fallback_rank(agent: &str) -> u8 {
    match agent.trim().to_ascii_lowercase().as_str() {
        "codex" => 0,
        "opencode" => 1,
        "antigravity" => 2,
        "claude" => 3,
        "grok" | "cursor" => 4,
        "copilot" => 5,
        "fx" => 6,
        "deepseek" => 7,
        "pi" => 8,
        "qoder" => 9,
        _ => 10,
    }
}

pub fn next_healthy_fallback_role(s: &UiState, current_agent: &str) -> Option<MaoRole> {
    let pools = [&s.cfg.ui.mao.shepherd_pool, &s.cfg.ui.mao.agent_pool];
    for pool in pools {
        for prefer_different in [true, false] {
            for entry in pool {
                if entry.agent.trim().is_empty() {
                    continue;
                }
                let same = entry.agent.eq_ignore_ascii_case(current_agent);
                if prefer_different && same {
                    continue;
                }
                if !prefer_different && !same {
                    continue;
                }
                if entry.machine.is_none()
                    && !s.agents.iter().any(|a| {
                        a.id.eq_ignore_ascii_case(&entry.agent)
                            && Standing::of(a) == Standing::Usable
                    })
                {
                    continue;
                }
                if entry.machine.is_none()
                    && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_some()
                {
                    continue;
                }
                return Some(MaoRole {
                    agent: entry.agent.clone(),
                    model: entry.model.clone(),
                    machine: entry.machine.clone(),
                });
            }
        }
    }
    let mut candidates: Vec<(u8, u8, String)> = Vec::new();
    for agent in usable_agents(s) {
        if agent.id.eq_ignore_ascii_case(current_agent) {
            continue;
        }
        if agent_limits_exhausted(s, &agent.id, None).is_some() {
            continue;
        }
        let low_tier = match agent_min_remaining_pct(s, &agent.id, None) {
            Some(pct) if pct < 5.0 => 1,
            _ => 0,
        };
        candidates.push((low_tier, desktop_fallback_rank(&agent.id), agent.id));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().next().map(|(_, _, agent)| MaoRole {
        agent,
        model: None,
        machine: None,
    })
}

pub fn switch_session_to_fallback(s: &mut UiState, asid: &str) {
    let Some(info) = s.session_by_id(asid).cloned() else {
        return;
    };
    let Some(fallback) = next_healthy_fallback_role(s, &info.agent_id) else {
        s.notify(
            ToastLevel::Warning,
            tr(s.cfg.general.language, "No backup agent available"),
            None,
        );
        return;
    };
    let cwd = info.directory.clone().unwrap_or_default();
    let prev_name = s.agent_name(&info.agent_id);
    let next_name = s.agent_name(&fallback.agent);
    let orig_goal = s
        .timelines
        .get(asid)
        .and_then(|tl| {
            tl.items.iter().find_map(|item| {
                if item.role == TimelineRole::User {
                    if let AgentPart::Text { text } = &item.part {
                        let t = text.trim();
                        if !t.is_empty() {
                            return Some(concise_excerpt(t, 800));
                        }
                    }
                }
                None
            })
        })
        .unwrap_or_else(|| {
            let t = info.title.trim();
            if t.is_empty() {
                "Continue current development task".to_string()
            } else {
                t.to_string()
            }
        });
    let prev_summary = latest_assistant_entry(&s.timelines, asid)
        .map(|(_, t)| {
            format!(
                "\n\nLatest progress from {prev_name}:\n{}",
                concise_excerpt(&t, 900)
            )
        })
        .unwrap_or_default();
    let handoff_prompt = format!(
        "Previous agent ({prev_name}) reached its quota/usage limit. Inspect `git status` and `git diff` in this workspace so all completed edits are preserved, avoid redoing finished work, and continue the task:\n\n{orig_goal}{prev_summary}"
    );

    s.orchestration
        .dismissed_quota_banners
        .insert(asid.to_string());
    let token = s.token(Slot::Start);
    let pending_asid = format!("new-{token}");
    let title = if info.title.trim().is_empty() {
        concise_excerpt(&orig_goal, 40)
    } else {
        info.title.clone()
    };
    if let Ok(pending_info) = serde_json::from_value(serde_json::json!({
        "asid": pending_asid,
        "agent_id": fallback.agent,
        "title": title,
        "directory": cwd,
        "status": "idle",
        "updated_ms": now_ms(),
    })) {
        s.sessions.insert(0, pending_info);
    }
    s.echo_sent(&pending_asid, token, handoff_prompt.clone(), &[], None);
    let use_gateway_mao = (is_session_mao_enabled(s, asid) || fallback.machine.is_some())
        && !cwd.trim().is_empty()
        && dispatch_gateway_start_with_computers(
            s,
            &pending_asid,
            token,
            &handoff_prompt,
            &cwd,
            &fallback.agent,
            fallback.model.as_ref(),
            info.mode.as_deref(),
            None,
            &[],
            &[],
        );
    s.pending_start = Some((pending_asid.clone(), token));
    s.open_session_current(&pending_asid);
    s.timelines
        .entry(pending_asid)
        .or_default()
        .earlier_exhausted = true;
    if !use_gateway_mao {
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::New {
                agent: fallback.agent,
                cwd: PathBuf::from(cwd),
                model: fallback.model,
                mode: info.mode,
                worktree: false,
            },
            deliver: Deliver::Prompt(handoff_prompt),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: is_session_mao_enabled(s, asid),
        }));
    }
    s.notify(
        ToastLevel::Info,
        tr(s.cfg.general.language, "Switched to backup agent"),
        Some(format!("{prev_name} → {next_name}")),
    );
}

pub(super) fn quota_exhausted_banner_for(
    s: &UiState,
    k: &Kit,
    asid: &str,
    compact: bool,
) -> Option<El> {
    if s.orchestration.dismissed_quota_banners.contains(asid) {
        return None;
    }
    let reason = session_quota_exhausted_reason(s, asid)?;
    let info = s.session_by_id(asid)?;
    let fallback = next_healthy_fallback_role(s, &info.agent_id)?;
    let language = s.cfg.general.language;
    let cur_name = s.agent_name(&info.agent_id);
    let next_name = s.agent_name(&fallback.agent);
    let next_target = match fallback
        .model
        .as_ref()
        .map(|m| format_model_name(m, "Default", None))
    {
        Some(m) if !compact => format!("{next_name} ({m})"),
        _ => next_name.clone(),
    };
    let (p_fill, _, p_ink) = gate_status_colors(k, "warning");
    let pill = row()
        .key("mao-quota-pill")
        .h(22.0)
        .px(8.0)
        .center_y()
        .gap(5.0)
        .radius(k.radius.md)
        .fill(p_fill)
        .child(el().size(6.0, 6.0).radius(3.0).fill(k.c.warning.icon))
        .child(agents::mark(&info.agent_id, 11.0, s.dark))
        .child(
            text(format!(
                "{cur_name} · {}",
                tr_ref(language, "Quota limited")
            ))
            .font(k.ty.small_medium)
            .color(p_ink)
            .single_line(),
        );
    let detail = if compact {
        format!("→ {next_target}")
    } else {
        format!(
            "{} → {next_target} ({})",
            tr_ref(language, "Ready to continue"),
            clean_one_line(&reason)
        )
    };
    let switch_id = asid.to_string();
    let dismiss_id = asid.to_string();
    let switch_label = if compact {
        tr(language, "Switch")
    } else {
        format!("{} · {next_name}", tr_ref(language, "Switch & continue"))
    };
    Some(
        row()
            .key("mao-quota-switch-banner")
            .w_full()
            .h(34.0)
            .px(if compact { 10.0 } else { 14.0 })
            .gap(8.0)
            .center_y()
            .fill(
                s.look()
                    .tint(k.c.layer_01.mix(k.c.warning.icon, 0.08), 0.76),
            )
            .child(pill)
            .child(
                text(detail)
                    .font(k.ty.small)
                    .color(k.c.warning.fg)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(24.0),
            )
            .child(
                Button::new(switch_label)
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| switch_session_to_fallback(s, &switch_id))
                    .build(k)
                    .key("mao-quota-switch-btn"),
            )
            .child(
                super::icons::header_button(k.glyph.close, tr_ref(language, "Dismiss"))
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.orchestration
                            .dismissed_quota_banners
                            .insert(dismiss_id.clone());
                    })
                    .build(k)
                    .key("mao-quota-dismiss"),
            ),
    )
}
