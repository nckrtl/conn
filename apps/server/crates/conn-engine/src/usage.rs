//! A thread's token usage by model, read from its stored provider turns, for a sidecar that
//! pulls it (Orbit's agent; `GET /api/orbit/threads/{threadId}/usage` in `conn-server`).
//!
//! - Tokens come from each provider turn's `turnTokenUsage`, which the provider mappers write
//!   when a turn ends: the main agent's tokens for that turn, plus `otherUsage` (a subagent or
//!   a background task the provider counted apart).
//! - A turn names its `model`; a turn without one counts under `"unknown"`. A turn whose
//!   usage is `unavailable`, or that has none yet (it still runs), counts in
//!   `turnsWithoutUsage` and adds no tokens.
//! - Cost: a provider thread's `contextUsage.cost` in USD is what a provider reported for that
//!   session (ACP). Their sum is `costUsd`; with none, `costUsd` is null and `costSource`
//!   is `unreported`, so the reader prices the tokens itself.
//!
//! Nothing here reads message text: only counts, model names and provider names.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::store::{StoreRead, StoreResult};

/// Token counts. Every field is a sum of non-negative counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Totals {
    input: u64,
    cached_input: u64,
    cache_creation: u64,
    output: u64,
    reasoning: u64,
    other_input: u64,
    other_output: u64,
    turns: u64,
}

impl Totals {
    fn add(&mut self, usage: &Value) {
        let n = |v: &Value| v.as_i64().map_or(0, |n| u64::try_from(n).unwrap_or(0));
        self.input += n(&usage["inputTokens"]);
        self.cached_input += n(&usage["cachedInputTokens"]);
        self.cache_creation += n(&usage["cacheCreationTokens"]);
        self.output += n(&usage["outputTokens"]);
        self.reasoning += n(&usage["reasoningTokens"]);
        self.other_input += n(&usage["otherUsage"]["inputTokens"]);
        self.other_output += n(&usage["otherUsage"]["outputTokens"]);
        self.turns += 1;
    }

    fn json(&self) -> Value {
        json!({
            "inputTokens": self.input,
            "cachedInputTokens": self.cached_input,
            "cacheCreationTokens": self.cache_creation,
            "outputTokens": self.output,
            "reasoningTokens": self.reasoning,
            "otherInputTokens": self.other_input,
            "otherOutputTokens": self.other_output,
            "turns": self.turns,
        })
    }
}

/// The usage document for one thread from its `providerTurns` and `providerThreads` rows.
pub(crate) fn summarize(thread_id: &str, turns: &[Value], provider_threads: &[Value]) -> Value {
    let driver_of = |provider_thread_id: &Value| {
        provider_threads
            .iter()
            .find(|pt| pt["id"] == *provider_thread_id)
            .and_then(|pt| pt["driver"].as_str())
            .unwrap_or("unknown")
            .to_owned()
    };
    let mut total = Totals::default();
    let mut by_model: BTreeMap<(String, String), Totals> = BTreeMap::new();
    let mut without_usage = 0u64;
    for turn in turns {
        let usage = &turn["turnTokenUsage"];
        let counted = usage.is_object() && usage["usageStatus"] != "unavailable";
        if !counted {
            without_usage += 1;
            continue;
        }
        let model = turn["model"]
            .as_str()
            .or_else(|| usage["models"].get(0).and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_owned();
        let provider = driver_of(&turn["providerThreadId"]);
        total.add(usage);
        by_model.entry((provider, model)).or_default().add(usage);
    }
    let costs: Vec<f64> = provider_threads
        .iter()
        .filter_map(|pt| {
            let cost = &pt["contextUsage"]["cost"];
            (cost["currency"].as_str()?.eq_ignore_ascii_case("usd"))
                .then(|| cost["amount"].as_f64())
                .flatten()
                .filter(|a| a.is_finite() && *a >= 0.0)
        })
        .collect();
    let (cost, source) = if costs.is_empty() {
        (Value::Null, "unreported")
    } else {
        (json!(costs.iter().sum::<f64>()), "provider_reported")
    };
    json!({
        "threadId": thread_id,
        "totals": total.json(),
        "models": by_model
            .into_iter()
            .map(|((provider, model), totals)| {
                let mut row = totals.json();
                row["provider"] = json!(provider);
                row["model"] = json!(model);
                row
            })
            .collect::<Vec<_>>(),
        "turnsWithoutUsage": without_usage,
        "costUsd": cost,
        "costSource": source,
    })
}

impl StoreRead<'_> {
    /// [`summarize`] for a stored thread; `None` when it does not exist or was deleted.
    pub(crate) fn thread_usage(&self, thread_id: &str) -> StoreResult<Option<Value>> {
        if !self.thread_exists(thread_id)? {
            return Ok(None);
        }
        let turns = self.entities(thread_id, "providerTurns")?;
        let provider_threads = self.entities(thread_id, "providerThreads")?;
        Ok(Some(summarize(thread_id, &turns, &provider_threads)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_sums_turns_by_provider_and_model() {
        let turns = vec![
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": true, "usageStatus": "complete",
                "inputTokens": 100, "cachedInputTokens": 40, "cacheCreationTokens": 10,
                "outputTokens": 20, "reasoningTokens": 5,
                "otherUsage": {"inputTokens": 7, "outputTokens": 3}}}),
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "partial",
                "inputTokens": 50, "outputTokens": 5}}),
            json!({"providerThreadId": "pt2", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "complete",
                "models": ["gpt-6"], "inputTokens": 1, "outputTokens": 2}}),
            // Still running: no usage yet.
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5"}),
            json!({"providerThreadId": "pt1", "model": "claude-opus-5-5", "turnTokenUsage": {
                "usageScope": "main_agent", "hasSubagents": false, "usageStatus": "unavailable"}}),
        ];
        let provider_threads = vec![
            json!({"id": "pt1", "driver": "claudeAgent"}),
            json!({"id": "pt2", "driver": "codex"}),
        ];
        let usage = summarize("t1", &turns, &provider_threads);
        assert_eq!(
            usage,
            json!({
                "threadId": "t1",
                "totals": {"inputTokens": 151, "cachedInputTokens": 40,
                    "cacheCreationTokens": 10, "outputTokens": 27, "reasoningTokens": 5,
                    "otherInputTokens": 7, "otherOutputTokens": 3, "turns": 3},
                "models": [
                    {"provider": "claudeAgent", "model": "claude-opus-5-5", "inputTokens": 150,
                     "cachedInputTokens": 40, "cacheCreationTokens": 10, "outputTokens": 25,
                     "reasoningTokens": 5, "otherInputTokens": 7, "otherOutputTokens": 3,
                     "turns": 2},
                    {"provider": "codex", "model": "gpt-6", "inputTokens": 1,
                     "cachedInputTokens": 0, "cacheCreationTokens": 0, "outputTokens": 2,
                     "reasoningTokens": 0, "otherInputTokens": 0, "otherOutputTokens": 0,
                     "turns": 1},
                ],
                "turnsWithoutUsage": 2,
                "costUsd": null,
                "costSource": "unreported",
            })
        );
    }

    #[test]
    fn reported_usd_costs_are_summed_and_others_ignored() {
        let provider_threads = vec![
            json!({"id": "a", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 0.25, "currency": "USD"}}}),
            json!({"id": "b", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 0.5, "currency": "usd"}}}),
            json!({"id": "c", "driver": "grok", "contextUsage": {"usedTokens": 1,
                "cost": {"amount": 9.0, "currency": "EUR"}}}),
            json!({"id": "d", "driver": "grok", "contextUsage": null}),
        ];
        let usage = summarize("t", &[], &provider_threads);
        assert_eq!(usage["costUsd"], json!(0.75));
        assert_eq!(usage["costSource"], "provider_reported");
        assert_eq!(usage["totals"]["turns"], 0);
    }

    #[test]
    fn negative_counts_never_subtract() {
        let turns = vec![json!({"model": "m", "turnTokenUsage": {
            "usageStatus": "complete", "inputTokens": -5, "outputTokens": 3}})];
        let usage = summarize("t", &turns, &[]);
        assert_eq!(usage["totals"]["inputTokens"], 0);
        assert_eq!(usage["models"][0]["provider"], "unknown");
    }
}
