//! Bridges the effective configuration into the plain `*Settings` structs of the
//! consuming crates (§27.3): `dg-providers::ProviderSettings`, `dg-tools::ToolSettings`
//! and `dg_agents::AgentSettings`.

use std::collections::HashMap;

use super::layers::EffectiveConfig;

/// Provider/retry/network settings (§28.5, §28.11).
#[must_use]
pub fn provider_settings(c: &EffectiveConfig) -> dg_providers::ProviderSettings {
    dg_providers::ProviderSettings {
        max_concurrent: c.u("model.max_concurrent") as usize,
        per_endpoint: c.u("model.per_endpoint") as usize,
        main_fallback_chain: c.b("model.main_fallback_chain"),
        main_retries: c.u("model.main_retries") as u32,
        temperature: c.opt_f("model.temperature").map(|f| f as f32),
        max_output_tokens: c.opt_u("model.max_output_tokens").map(|n| n as u32),
        cache_hints: c.b("model.cache_hints"),
        chain_max_failures: c.u("chain.max_failures") as u32,
        stream_idle_timeout_s: c.u("stream.idle_timeout_s"),
        connect_timeout_s: c.u("stream.connect_timeout_s"),
        request_timeout_main_s: c.u("request.timeout_main_s"),
        request_timeout_sub_s: c.u("request.timeout_sub_s"),
        backoff_base_ms: c.u("backoff.base_ms"),
        backoff_cap_s: c.u("backoff.cap_s"),
        backoff_jitter: c.f("backoff.jitter"),
        retry_after_max_s: c.u("backoff.retry_after_max_s"),
        key_cooldown_429_s: c.u("key.cooldown_429_s"),
        key_cooldown_quota_s: c.u("key.cooldown_quota_s"),
        cache_price_fallback: c.s("usage.cache_price_fallback"),
        net_proxy: c.s("net.proxy"),
        wait_max_min: c.u("net.wait_max_min"),
        circuit_failures: c.u("net.circuit_failures") as u32,
        circuit_open_s: c.u("net.circuit_open_s"),
        probe_min_s: c.u("net.probe_min_s"),
        probe_max_s: c.u("net.probe_max_s"),
        tcp_keepalive_s: c.u("net.tcp_keepalive_s"),
        http2_keepalive_s: c.u("net.http2_keepalive_s"),
        pool_idle_s: c.u("net.pool_idle_s"),
    }
}

/// Per-tool timeouts from the `tools.timeout` table: `<tool>` = seconds.
fn tool_timeouts(c: &EffectiveConfig) -> HashMap<String, u64> {
    let mut map: HashMap<String, u64> = dg_tools::ToolSettings::default().tool_timeouts_s;
    if let Some(table) = c.value("tools.timeout").as_object() {
        for (name, secs) in table {
            if let Some(n) = secs.as_u64() {
                map.insert(name.clone(), n);
            }
        }
    }
    map
}

/// Tool/guard/shell settings (§28.3, §28.6).
#[must_use]
pub fn tool_settings(c: &EffectiveConfig) -> dg_tools::ToolSettings {
    let d = dg_tools::ToolSettings::default();
    dg_tools::ToolSettings {
        max_result_chars: c.u("tools.max_result_chars") as usize,
        read_default_limit: c.u("tools.read_file.default_limit") as u32,
        read_max_line_chars: c.u("tools.read_file.max_line_chars") as usize,
        read_whole_max_mb: c.u("tools.read_file.whole_max_mb"),
        grep_head_limit: c.u("tools.grep.head_limit") as u32,
        glob_max_results: c.u("tools.glob.max_results") as u32,
        list_dir_max_entries: c.u("tools.list_dir.max_entries") as u32,
        outline_default_depth: c.u("tools.outline.default_depth") as u32,
        repo_map_default_tokens: c.u("tools.repo_map.default_tokens") as u32,
        mass_delete_ratio: c.f("guard.mass_delete_ratio"),
        mass_delete_min_lines: c.u("guard.mass_delete_min_lines") as u32,
        stale_check_max_files: c.u("guard.stale_check_max_files") as u32,
        snapshots_enabled: c.b("snapshots.enabled"),
        edit_no_match_hint: c.b("edit.no_match_hint"),
        shell_foreground_timeout_s: c.u("shell.foreground_timeout_s"),
        shell_on_timeout: c.s("shell.on_timeout"),
        shell_path: Some(c.s("shell.path")).filter(|p| p != "auto"),
        shell_profile: c.b("shell.profile"),
        shell_env: c
            .value("shell.env")
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default(),
        shell_max_timeout_s: c.u("shell.max_timeout_s"),
        shell_wait_max_s: c.u("shell.wait_max_s"),
        shell_output_tail_lines: d.shell_output_tail_lines,
        shell_promote_tail_lines: c.u("shell.output_tail_lines") as u32,
        shell_max_output_chars: d.shell_max_output_chars,
        shell_max_live: c.u("shell.max_live") as usize,
        shell_max_persistent: c.u("shell.max_persistent") as usize,
        shell_log_cap_mb: c.u("shell.log_cap_mb"),
        shell_ring_buffer_kb: c.u("shell.ring_buffer_kb") as usize,
        shell_line_max_chars: c.u("shell.line_max_chars") as usize,
        shell_idle_prompt_s: c.u("shell.idle_prompt_s"),
        tool_timeouts_s: tool_timeouts(c),
    }
}

/// Agent-loop settings (§28.1–§28.4).
#[must_use]
pub fn agent_settings(c: &EffectiveConfig) -> dg_agents::AgentSettings {
    dg_agents::AgentSettings {
        max_steps_main: c.u("agent.max_steps_main") as u32,
        max_steps_sub: c.u("agent.max_steps_sub") as u32,
        empty_response_retries: c.u("agent.empty_response_retries") as u32,
        auto_compact: c.b("context.auto_compact"),
        compact_threshold: c.f("context.compact_threshold"),
        keep_turns: c.u("context.keep_turns") as u32,
        summary_max_tokens: c.u("context.summary_max_tokens") as u32,
        fallback_window_tokens: c.u("context.fallback_window_tokens") as u32,
        prune_result_chars: c.u("context.prune_result_chars") as usize,
        image_tokens_estimate: c.u("context.image_tokens_estimate") as u32,
        ctx_warn_yellow: c.f("ctx.warn_yellow"),
        ctx_warn_red: c.f("ctx.warn_red"),
        tools_parallel_max: c.u("tools.parallel_max") as usize,
        stale_check_max_files: c.u("guard.stale_check_max_files") as u32,
        date_reminder: c.b("prompt.date_reminder"),
        wake_on_shell_exit: c.b("agent.wake_on_shell_exit"),
        cache_hints: c.b("model.cache_hints"),
        git_path: c.s("git.path"),
        git_status_timeout_ms: c.u("git.status_timeout_ms"),
    }
}
