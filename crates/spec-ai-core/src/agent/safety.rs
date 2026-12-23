use crate::agent::model::{GenerationConfig, TokenUsage};
use crate::config::SafetyConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A concrete safety limit that stopped or constrained a run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SafetyLimitHit {
    pub limit: String,
    pub configured: u64,
    pub observed: u64,
    pub message: String,
}

impl SafetyLimitHit {
    fn new(limit: impl Into<String>, configured: u64, observed: u64) -> Self {
        let limit = limit.into();
        Self {
            message: format!(
                "Stopped because recursion/cost safety limit was reached: {} (configured {}, observed {}).",
                limit, configured, observed
            ),
            limit,
            configured,
            observed,
        }
    }

    fn with_token_breakdown(
        limit: impl Into<String>,
        configured: u64,
        observed: u64,
        stats: &SafetyStats,
        cached_weight: Option<f64>,
    ) -> Self {
        let limit = limit.into();
        let breakdown = match cached_weight {
            Some(weight) => format!(
                "tokens: input={}, cached={}, uncached={}, output={}, total={}, cached_weight={}",
                stats.input_tokens,
                stats.cached_tokens,
                stats.uncached_tokens,
                stats.output_tokens,
                stats.total_tokens,
                weight
            ),
            None => format!(
                "tokens: input={}, cached={}, uncached={}, output={}, total={}",
                stats.input_tokens,
                stats.cached_tokens,
                stats.uncached_tokens,
                stats.output_tokens,
                stats.total_tokens
            ),
        };
        Self {
            message: format!(
                "Stopped because recursion/cost safety limit was reached: {} (configured {}, observed {}; {}).",
                limit, configured, observed, breakdown
            ),
            limit,
            configured,
            observed,
        }
    }

    pub fn finish_reason(&self) -> String {
        format!("safety_limit:{}", self.limit)
    }
}

/// Safety counters reported with each agent output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SafetyStats {
    pub enabled: bool,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub loop_iterations: usize,
    pub repeated_tool_calls: usize,
    pub prompt_bytes: usize,
    pub tool_output_bytes: usize,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub uncached_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(skip)]
    discountable_cached_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_hit: Option<SafetyLimitHit>,
}

impl SafetyStats {
    /// Effective total tokens after applying an optional weight in `[0.0, 1.0]`
    /// to cached input tokens. When `cached_token_budget_weight` is `None`,
    /// returns raw `total_tokens` (1:1 backwards-compatible behavior).
    pub fn effective_total_tokens(&self, cached_token_budget_weight: Option<f64>) -> u64 {
        let Some(weight) = cached_token_budget_weight else {
            return self.total_tokens;
        };
        let weight = if weight.is_finite() {
            weight.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let effective_cached = self
            .discountable_cached_tokens
            .min(self.input_tokens)
            .min(self.total_tokens);
        let weighted_cached = ((effective_cached as f64) * weight).round() as u64;
        let discount = effective_cached.saturating_sub(weighted_cached);
        self.total_tokens.saturating_sub(discount)
    }
}

#[derive(Debug)]
struct SafetyState {
    config: SafetyConfig,
    stats: SafetyStats,
    repeated_tool_calls: HashMap<String, usize>,
    reserved: spec_ai_supervisor::BudgetAllowance,
}

/// Shared, cloneable safety budget for all cost-bearing work in one run.
#[derive(Debug, Clone)]
pub struct RunSafetyBudget {
    inner: Arc<Mutex<SafetyState>>,
}

impl RunSafetyBudget {
    pub fn new(config: SafetyConfig) -> Self {
        let stats = SafetyStats {
            enabled: config.enabled,
            ..SafetyStats::default()
        };
        Self {
            inner: Arc::new(Mutex::new(SafetyState {
                config,
                stats,
                repeated_tool_calls: HashMap::new(),
                reserved: Default::default(),
            })),
        }
    }

    pub fn config(&self) -> SafetyConfig {
        self.inner
            .lock()
            .expect("safety budget poisoned")
            .config
            .clone()
    }

    pub fn stats(&self) -> SafetyStats {
        self.inner
            .lock()
            .expect("safety budget poisoned")
            .stats
            .clone()
    }

    pub fn limit_hit(&self) -> Option<SafetyLimitHit> {
        self.inner
            .lock()
            .expect("safety budget poisoned")
            .stats
            .limit_hit
            .clone()
    }

    pub fn safety_response(hit: &SafetyLimitHit) -> String {
        hit.message.clone()
    }

    pub fn clamp_generation_config(&self, config: &GenerationConfig) -> GenerationConfig {
        let state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return config.clone();
        }

        let mut clamped = config.clone();
        let max = state.config.max_output_tokens_per_call;
        clamped.max_tokens = Some(config.max_tokens.map(|v| v.min(max)).unwrap_or(max));
        clamped
    }

    #[spec_ai_otel::dataflow_span(
        name = "agent.safety.loop_iteration",
        kind = "internal",
        flow = "boundary",
        parent = "agent.model_loop",
        reads = ["safety_budget"],
        writes = ["safety_budget"],
        state = "budget_checked",
        trigger = "loop_iteration"
    )]
    pub fn record_loop_iteration(&self) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        state.stats.loop_iterations += 1;
        crate::agent::telemetry::record_safety_usage("loop_iterations", 1);
        spec_ai_otel::instrument::record_counter("agent.loop.iterations", 1, &[]);
        let observed = state.stats.loop_iterations;
        let configured = state.config.max_tool_loop_iterations as u64;
        if observed as u64 > configured {
            tracing::Span::current().record("otel.status_code", "error");
            return Err(Self::set_hit(
                &mut state,
                "max_tool_loop_iterations",
                configured,
                observed as u64,
            ));
        }
        Ok(())
    }

    pub fn record_model_call(&self, prompt: &str) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        state.stats.model_calls += 1;
        crate::agent::telemetry::record_safety_usage("model_calls", 1);
        let model_calls = state
            .stats
            .model_calls
            .saturating_add(state.reserved.model_calls as usize);
        let configured = state.config.max_model_calls_per_run as u64;
        if model_calls as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_model_calls_per_run",
                configured,
                model_calls as u64,
            ));
        }

        state.stats.prompt_bytes = state.stats.prompt_bytes.saturating_add(prompt.len());
        let prompt_bytes = state
            .stats
            .prompt_bytes
            .saturating_add(state.reserved.prompt_bytes as usize);
        let configured = state.config.max_prompt_bytes_per_run as u64;
        if prompt_bytes as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_prompt_bytes_per_run",
                configured,
                prompt_bytes as u64,
            ));
        }

        Ok(())
    }

    pub fn record_token_usage(&self, usage: &TokenUsage) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        let input_tokens = usage.prompt_tokens as u64;
        let cached_tokens = usage.cached_tokens as u64;
        let output_tokens = usage.completion_tokens as u64;
        let discountable_cached = cached_tokens.min(input_tokens);
        let uncached_tokens = input_tokens
            .saturating_sub(cached_tokens)
            .saturating_add(output_tokens);

        state.stats.input_tokens = state.stats.input_tokens.saturating_add(input_tokens);
        state.stats.cached_tokens = state.stats.cached_tokens.saturating_add(cached_tokens);
        state.stats.discountable_cached_tokens = state
            .stats
            .discountable_cached_tokens
            .saturating_add(discountable_cached);
        state.stats.uncached_tokens = state.stats.uncached_tokens.saturating_add(uncached_tokens);
        state.stats.output_tokens = state.stats.output_tokens.saturating_add(output_tokens);
        state.stats.total_tokens = state
            .stats
            .total_tokens
            .saturating_add(usage.total_tokens as u64);

        crate::agent::telemetry::record_safety_usage("tokens", usage.total_tokens as u64);

        if let Some(configured_uncached) = state.config.max_uncached_tokens_per_run {
            let observed_uncached = state.stats.uncached_tokens;
            if observed_uncached > configured_uncached {
                return Err(Self::set_hit(
                    &mut state,
                    "max_uncached_tokens_per_run",
                    configured_uncached,
                    observed_uncached,
                ));
            }
        }

        let effective_total_tokens = state
            .stats
            .effective_total_tokens(state.config.cached_token_budget_weight)
            .saturating_add(state.reserved.total_tokens);
        let configured = state.config.max_total_tokens_per_run;
        if effective_total_tokens > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_total_tokens_per_run",
                configured,
                effective_total_tokens,
            ));
        }

        Ok(())
    }

    pub fn record_tool_call(&self, tool_name: &str, args: &Value) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        state.stats.tool_calls += 1;
        crate::agent::telemetry::record_safety_usage("tool_calls", 1);
        let tool_calls = state
            .stats
            .tool_calls
            .saturating_add(state.reserved.tool_calls as usize);
        let configured = state.config.max_tool_calls_per_run as u64;
        if tool_calls as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_tool_calls_per_run",
                configured,
                tool_calls as u64,
            ));
        }

        let key = tool_fingerprint(tool_name, args);
        let repeat_count = {
            let count = state.repeated_tool_calls.entry(key).or_insert(0);
            *count += 1;
            *count
        };
        state.stats.repeated_tool_calls = state.stats.repeated_tool_calls.max(repeat_count);
        let configured = state.config.max_repeated_tool_calls as u64;
        if repeat_count as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_repeated_tool_calls",
                configured,
                repeat_count as u64,
            ));
        }

        Ok(())
    }

    pub fn record_tool_output(&self, tool_output: &str) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        state.stats.tool_output_bytes = state
            .stats
            .tool_output_bytes
            .saturating_add(tool_output.len());
        crate::agent::telemetry::record_safety_usage("tool_output_bytes", tool_output.len() as u64);
        let output_bytes = state.stats.tool_output_bytes;
        let configured = state.config.max_tool_output_bytes as u64;
        if output_bytes as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_tool_output_bytes",
                configured,
                output_bytes as u64,
            ));
        }

        Ok(())
    }

    pub fn check_delegation_depth(&self, depth: usize) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        let configured = state.config.max_delegation_depth as u64;
        if depth as u64 > configured {
            return Err(Self::set_hit(
                &mut state,
                "max_delegation_depth",
                configured,
                depth as u64,
            ));
        }

        Ok(())
    }

    /// Atomically reserves all four cost dimensions for a child. The reservation
    /// survives the foreground turn and is reconciled only after cleanup.
    pub fn reserve_child(
        &self,
        allowance: spec_ai_supervisor::BudgetAllowance,
    ) -> Result<ChildBudget, SafetyLimitHit> {
        let mut s = self.inner.lock().expect("safety budget poisoned");
        let gates = [
            (
                "max_model_calls_per_run",
                s.config.max_model_calls_per_run as u64,
                s.stats.model_calls as u64,
                s.reserved.model_calls,
                allowance.model_calls,
            ),
            (
                "max_tool_calls_per_run",
                s.config.max_tool_calls_per_run as u64,
                s.stats.tool_calls as u64,
                s.reserved.tool_calls,
                allowance.tool_calls,
            ),
            (
                "max_total_tokens_per_run",
                s.config.max_total_tokens_per_run,
                s.stats
                    .effective_total_tokens(s.config.cached_token_budget_weight),
                s.reserved.total_tokens,
                allowance.total_tokens,
            ),
            (
                "max_prompt_bytes_per_run",
                s.config.max_prompt_bytes_per_run as u64,
                s.stats.prompt_bytes as u64,
                s.reserved.prompt_bytes,
                allowance.prompt_bytes,
            ),
        ];
        for (name, max, used, reserved, requested) in gates {
            let observed = used.saturating_add(reserved).saturating_add(requested);
            if s.config.enabled && observed > max {
                return Err(SafetyLimitHit::new(name, max, observed));
            }
        }
        s.reserved.model_calls += allowance.model_calls;
        s.reserved.tool_calls += allowance.tool_calls;
        s.reserved.total_tokens += allowance.total_tokens;
        s.reserved.prompt_bytes += allowance.prompt_bytes;
        Ok(ChildBudget {
            parent: self.clone(),
            allowance,
            state: Mutex::new(ChildBudgetState::default()),
        })
    }

    fn record_child_token_breakdown(&self, usage: &TokenUsage) -> Result<(), SafetyLimitHit> {
        let mut state = self.inner.lock().expect("safety budget poisoned");
        if !state.config.enabled {
            return Ok(());
        }

        let input_tokens = usage.prompt_tokens as u64;
        let cached_tokens = usage.cached_tokens as u64;
        let output_tokens = usage.completion_tokens as u64;
        let uncached_tokens = input_tokens
            .saturating_sub(cached_tokens)
            .saturating_add(output_tokens);

        state.stats.input_tokens = state.stats.input_tokens.saturating_add(input_tokens);
        state.stats.cached_tokens = state.stats.cached_tokens.saturating_add(cached_tokens);
        state.stats.uncached_tokens = state.stats.uncached_tokens.saturating_add(uncached_tokens);
        state.stats.output_tokens = state.stats.output_tokens.saturating_add(output_tokens);

        if let Some(configured_uncached) = state.config.max_uncached_tokens_per_run {
            let observed_uncached = state.stats.uncached_tokens;
            if observed_uncached > configured_uncached {
                return Err(Self::set_hit(
                    &mut state,
                    "max_uncached_tokens_per_run",
                    configured_uncached,
                    observed_uncached,
                ));
            }
        }

        Ok(())
    }

    fn set_hit(
        state: &mut SafetyState,
        limit: &str,
        configured: u64,
        observed: u64,
    ) -> SafetyLimitHit {
        let is_token_limit =
            limit == "max_total_tokens_per_run" || limit == "max_uncached_tokens_per_run";
        let hit = if is_token_limit || state.stats.total_tokens > 0 {
            let cached_weight = if limit == "max_total_tokens_per_run" {
                state.config.cached_token_budget_weight
            } else {
                None
            };
            SafetyLimitHit::with_token_breakdown(
                limit,
                configured,
                observed,
                &state.stats,
                cached_weight,
            )
        } else {
            SafetyLimitHit::new(limit, configured, observed)
        };
        if state.stats.limit_hit.is_none() {
            state.stats.limit_hit = Some(hit.clone());
        }
        // A23: count + event for the first limit that fired this run.
        crate::agent::telemetry::record_safety_limit_hit(limit);
        hit
    }
}

#[derive(Debug, Default)]
struct ChildBudgetState {
    usage: spec_ai_supervisor::JobUsage,
    discountable_cached_tokens: u64,
}

/// Parent reservation and conservative, single-charge accounting for one worker.
#[derive(Debug)]
pub struct ChildBudget {
    parent: RunSafetyBudget,
    pub allowance: spec_ai_supervisor::BudgetAllowance,
    state: Mutex<ChildBudgetState>,
}

impl ChildBudget {
    pub fn usage(&self) -> spec_ai_supervisor::JobUsage {
        self.state.lock().expect("child budget poisoned").usage
    }

    /// Reserves a dispatched call's worst-case token count before contacting a
    /// provider. Missing usage or a failed/ambiguous call retains this charge.
    pub fn model_call(&self, prompt: &str, config: &GenerationConfig) -> anyhow::Result<u64> {
        let mut s = self.state.lock().expect("child budget poisoned");
        let u = &mut s.usage;
        let estimate = prompt.len() as u64 + u64::from(config.max_tokens.unwrap_or(2048));
        anyhow::ensure!(
            u.model_calls < self.allowance.model_calls,
            "child model-call allowance exhausted"
        );
        anyhow::ensure!(
            u.prompt_bytes.saturating_add(prompt.len() as u64) <= self.allowance.prompt_bytes,
            "child prompt allowance exhausted"
        );
        anyhow::ensure!(
            u.total_tokens.saturating_add(estimate) <= self.allowance.total_tokens,
            "child token allowance exhausted"
        );
        u.model_calls += 1;
        u.prompt_bytes += prompt.len() as u64;
        u.total_tokens += estimate;
        Ok(estimate)
    }

    pub fn reconcile_tokens(
        &self,
        estimate: u64,
        actual: Option<&TokenUsage>,
    ) -> anyhow::Result<()> {
        let child_total = {
            let mut s = self.state.lock().expect("child budget poisoned");
            if let Some(actual) = actual {
                s.usage.total_tokens = s
                    .usage
                    .total_tokens
                    .saturating_sub(estimate)
                    .saturating_add(actual.total_tokens as u64);
                let discountable_cached =
                    (actual.cached_tokens as u64).min(actual.prompt_tokens as u64);
                s.discountable_cached_tokens = s
                    .discountable_cached_tokens
                    .saturating_add(discountable_cached);
            }
            s.usage.total_tokens
        };

        if let Some(actual) = actual {
            self.parent
                .record_child_token_breakdown(actual)
                .map_err(|hit| anyhow::anyhow!(hit.message))?;
        }

        anyhow::ensure!(
            child_total <= self.allowance.total_tokens,
            "provider exceeded child token allowance"
        );
        Ok(())
    }

    pub fn tool_call(&self) -> anyhow::Result<()> {
        let mut s = self.state.lock().expect("child budget poisoned");
        let u = &mut s.usage;
        anyhow::ensure!(
            u.tool_calls < self.allowance.tool_calls,
            "child tool-call allowance exhausted"
        );
        u.tool_calls += 1;
        Ok(())
    }
}

impl Drop for ChildBudget {
    fn drop(&mut self) {
        let (usage, discountable_cached_tokens) = {
            let s = self.state.lock().expect("child budget poisoned");
            (s.usage, s.discountable_cached_tokens)
        };
        let mut s = self.parent.inner.lock().expect("safety budget poisoned");
        s.reserved.model_calls -= self.allowance.model_calls;
        s.reserved.tool_calls -= self.allowance.tool_calls;
        s.reserved.total_tokens -= self.allowance.total_tokens;
        s.reserved.prompt_bytes -= self.allowance.prompt_bytes;
        s.stats.model_calls = s
            .stats
            .model_calls
            .saturating_add(usage.model_calls as usize);
        s.stats.tool_calls = s.stats.tool_calls.saturating_add(usage.tool_calls as usize);
        s.stats.total_tokens = s.stats.total_tokens.saturating_add(usage.total_tokens);
        s.stats.discountable_cached_tokens = s
            .stats
            .discountable_cached_tokens
            .saturating_add(discountable_cached_tokens);
        s.stats.prompt_bytes = s
            .stats
            .prompt_bytes
            .saturating_add(usage.prompt_bytes as usize);
    }
}

fn tool_fingerprint(tool_name: &str, args: &Value) -> String {
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
    let hash = blake3::hash(args_json.as_bytes()).to_hex().to_string();
    format!("{}:{}", tool_name, hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: u32, cached: u32, completion: u32) -> TokenUsage {
        TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cached_tokens: cached,
        }
    }

    #[test]
    fn raw_max_total_tokens_enforces_backwards_compatible_budget_and_reports_breakdown() {
        let budget = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 500_000,
            cached_token_budget_weight: None,
            ..SafetyConfig::default()
        });

        // 400k input (300k cached) + 50k output = 450k total -> within 500k raw limit.
        budget
            .record_token_usage(&usage(400_000, 300_000, 50_000))
            .unwrap();
        let stats = budget.stats();
        assert_eq!(stats.input_tokens, 400_000);
        assert_eq!(stats.cached_tokens, 300_000);
        assert_eq!(stats.uncached_tokens, 150_000);
        assert_eq!(stats.output_tokens, 50_000);
        assert_eq!(stats.total_tokens, 450_000);

        // Next call pushes raw total to 550k -> exceeds 500k even though uncached is only 180k.
        let hit = budget
            .record_token_usage(&usage(80_000, 70_000, 20_000))
            .unwrap_err();
        assert_eq!(hit.limit, "max_total_tokens_per_run");
        assert_eq!(hit.configured, 500_000);
        assert_eq!(hit.observed, 550_000);
        assert_eq!(hit.finish_reason(), "safety_limit:max_total_tokens_per_run");
        assert!(hit.message.contains("input=480000"));
        assert!(hit.message.contains("cached=370000"));
        assert!(hit.message.contains("uncached=180000"));
        assert!(hit.message.contains("output=70000"));
        assert!(hit.message.contains("total=550000"));
    }

    #[test]
    fn max_uncached_tokens_allows_high_cached_input_and_stops_when_uncached_exceeded() {
        let budget = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 2_000_000,
            max_uncached_tokens_per_run: Some(300_000),
            ..SafetyConfig::default()
        });

        // Benchmark Turn 1: 733,307 input (491,520 cached) + 40,974 output = 282,761 uncached.
        budget
            .record_token_usage(&usage(733_307, 491_520, 40_974))
            .unwrap();
        let stats = budget.stats();
        assert_eq!(stats.input_tokens, 733_307);
        assert_eq!(stats.cached_tokens, 491_520);
        assert_eq!(stats.uncached_tokens, 282_761);
        assert_eq!(stats.output_tokens, 40_974);
        assert_eq!(stats.total_tokens, 774_281);

        // Another heavily cached call adding 20,000 uncached (10k uncached input + 10k output)
        // pushes uncached to 302,761 > 300,000 while raw total is still well below 2,000,000.
        let hit = budget
            .record_token_usage(&usage(110_000, 100_000, 10_000))
            .unwrap_err();
        assert_eq!(hit.limit, "max_uncached_tokens_per_run");
        assert_eq!(hit.configured, 300_000);
        assert_eq!(hit.observed, 302_761);
        assert_eq!(
            hit.finish_reason(),
            "safety_limit:max_uncached_tokens_per_run"
        );
        assert!(hit.message.contains("input=843307"));
        assert!(hit.message.contains("cached=591520"));
        assert!(hit.message.contains("uncached=302761"));
        assert!(hit.message.contains("output=50974"));
        assert!(hit.message.contains("total=894281"));
    }

    #[test]
    fn cached_token_budget_weight_discounts_cached_tokens_against_max_total_tokens() {
        // Weight = 0.1: benchmark turn has 282,761 uncached + 49,152 (10% of 491,520) = 331,913 effective.
        let generous = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 400_000,
            cached_token_budget_weight: Some(0.1),
            ..SafetyConfig::default()
        });
        generous
            .record_token_usage(&usage(733_307, 491_520, 40_974))
            .unwrap();
        assert_eq!(generous.stats().effective_total_tokens(Some(0.1)), 331_913);

        let tighter = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 300_000,
            cached_token_budget_weight: Some(0.1),
            ..SafetyConfig::default()
        });
        let hit = tighter
            .record_token_usage(&usage(733_307, 491_520, 40_974))
            .unwrap_err();
        assert_eq!(hit.limit, "max_total_tokens_per_run");
        assert_eq!(hit.configured, 300_000);
        assert_eq!(hit.observed, 331_913);
        assert!(hit.message.contains("input=733307"));
        assert!(hit.message.contains("cached=491520"));
        assert!(hit.message.contains("uncached=282761"));
        assert!(hit.message.contains("output=40974"));
        assert!(hit.message.contains("total=774281"));
        assert!(hit.message.contains("cached_weight=0.1"));

        // Weight = 0.0 treats cached tokens as free (effective == uncached).
        assert_eq!(generous.stats().effective_total_tokens(Some(0.0)), 282_761);
        // Weight = 1.0 matches raw total tokens.
        assert_eq!(generous.stats().effective_total_tokens(Some(1.0)), 774_281);
    }

    #[test]
    fn uncached_tokens_saturates_when_cached_exceeds_prompt() {
        let budget = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 100_000,
            max_uncached_tokens_per_run: Some(10_000),
            cached_token_budget_weight: Some(0.0),
            ..SafetyConfig::default()
        });

        budget
            .record_token_usage(&usage(1_000, 1_500, 500))
            .unwrap();
        let stats = budget.stats();
        assert_eq!(stats.uncached_tokens, 500);
        assert_eq!(stats.input_tokens, 1_000);
        assert_eq!(stats.cached_tokens, 1_500);
        assert_eq!(stats.output_tokens, 500);
        // Anomalous cached > input must never discount output_tokens.
        assert_eq!(stats.effective_total_tokens(Some(0.0)), 500);

        // Subsequent normal call must not inherit leftover excess cached tokens from the anomalous call.
        budget.record_token_usage(&usage(1_000, 0, 500)).unwrap();
        let stats = budget.stats();
        assert_eq!(stats.uncached_tokens, 2_000);
        assert_eq!(stats.effective_total_tokens(Some(0.0)), 2_000);
    }

    #[test]
    fn child_budget_forwards_token_breakdown_and_enforces_parent_uncached_limit_without_double_counting()
     {
        let parent = RunSafetyBudget::new(SafetyConfig {
            max_total_tokens_per_run: 100_000,
            max_uncached_tokens_per_run: Some(3_000),
            cached_token_budget_weight: Some(0.0),
            ..SafetyConfig::default()
        });

        // Parent consumes 1,000 uncached tokens (2,000 input with 1,500 cached + 500 output = 2,500 total).
        parent
            .record_token_usage(&usage(2_000, 1_500, 500))
            .unwrap();

        let allowance = spec_ai_supervisor::BudgetAllowance {
            model_calls: 2,
            tool_calls: 4,
            total_tokens: 16_000,
            prompt_bytes: 32_000,
        };
        let gen_cfg = GenerationConfig {
            max_tokens: Some(1_000),
            ..GenerationConfig::default()
        };

        // First child call adds 1,500 uncached (5,000 input with 4,000 cached + 500 output = 5,500 total).
        // Combined uncached = 2,500 <= 3,000.
        let child = parent.reserve_child(allowance).unwrap();
        let est1 = child.model_call("hello", &gen_cfg).unwrap();
        child
            .reconcile_tokens(est1, Some(&usage(5_000, 4_000, 500)))
            .unwrap();
        drop(child);

        let stats = parent.stats();
        assert_eq!(stats.input_tokens, 7_000);
        assert_eq!(stats.cached_tokens, 5_500);
        assert_eq!(stats.output_tokens, 1_000);
        assert_eq!(stats.uncached_tokens, 2_500);
        // Raw total must be 2,500 (parent) + 5,500 (child) = 8,000 (not double-counted).
        assert_eq!(stats.total_tokens, 8_000);
        // With cached_token_budget_weight = 0.0, effective total equals uncached (2,500).
        assert_eq!(stats.effective_total_tokens(Some(0.0)), 2_500);
        assert!(parent.limit_hit().is_none());

        // Second child call adds 1,000 uncached (1,500 input with 1,000 cached + 500 output = 2,000 total).
        // Combined uncached = 3,500 > 3,000 -> fails with parent's max_uncached_tokens_per_run.
        let child2 = parent.reserve_child(allowance).unwrap();
        let est2 = child2.model_call("world", &gen_cfg).unwrap();
        let err = child2
            .reconcile_tokens(est2, Some(&usage(1_500, 1_000, 500)))
            .unwrap_err();
        assert!(
            err.to_string().contains("max_uncached_tokens_per_run"),
            "unexpected error: {err}"
        );
        drop(child2);

        let hit = parent
            .limit_hit()
            .expect("parent should record max_uncached_tokens_per_run hit");
        assert_eq!(hit.limit, "max_uncached_tokens_per_run");
        assert_eq!(hit.configured, 3_000);
        assert_eq!(hit.observed, 3_500);

        let final_stats = parent.stats();
        // Raw total must be 8,000 + 2,000 = 10,000 (still not double-counted).
        assert_eq!(final_stats.total_tokens, 10_000);
        assert_eq!(final_stats.uncached_tokens, 3_500);
        assert_eq!(final_stats.effective_total_tokens(Some(0.0)), 3_500);
    }
}
