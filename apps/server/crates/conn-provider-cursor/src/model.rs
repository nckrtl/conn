//! Model selections and the model catalog, as T3's `sdkModel.ts` and `status.ts` build them:
//! the SDK's `ModelSelection` for a Conn selection, the context window of a selection, and the
//! `ServerProviderModel` list from the SDK's `SDKModel` list.

use serde_json::{Map, Value, json};

/// `CURSOR_SDK_PARAMETER_TO_PROVIDER_OPTION`.
pub(crate) fn provider_option_id(parameter_id: &str) -> &str {
    match parameter_id {
        "context" => "contextWindow",
        "fast" => "fastMode",
        other => other,
    }
}

/// `PROVIDER_OPTION_TO_CURSOR_SDK_PARAMETER`.
fn sdk_parameter_id(option_id: &str) -> &str {
    match option_id {
        "contextWindow" => "context",
        "fastMode" => "fast",
        other => other,
    }
}

/// `cursorSdkParameterPriority`.
fn parameter_priority(parameter_id: &str) -> u8 {
    match parameter_id {
        "effort" | "reasoning" => 0,
        "context" => 1,
        "fast" => 2,
        "thinking" => 3,
        _ => 4,
    }
}

fn descriptors<'a>(models: &'a [Value], slug: &str) -> &'a [Value] {
    models
        .iter()
        .find(|model| model["slug"].as_str() == Some(slug))
        .and_then(|model| model["capabilities"]["optionDescriptors"].as_array())
        .map_or(&[], Vec::as_slice)
}

/// `getProviderOptionCurrentValue(descriptor)` without a selection.
fn current_value(descriptor: &Value) -> Option<Value> {
    if descriptor["type"] == "boolean" {
        return descriptor
            .get("currentValue")
            .filter(|v| v.is_boolean())
            .cloned();
    }
    if let Some(current) = descriptor["currentValue"]
        .as_str()
        .filter(|v| !v.is_empty())
    {
        return Some(json!(current));
    }
    descriptor["options"]
        .as_array()?
        .iter()
        .find(|option| option["isDefault"] == true)
        .and_then(|option| option.get("id").cloned())
}

/// `String(option.value)`.
fn option_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// `cursorSdkMaxMode`: the SDK infers Max Mode from a model list it never refreshes.
fn max_mode(sdk_model: Option<&Value>, params: &[(String, String)]) -> bool {
    if params.is_empty() {
        return false;
    }
    let variants: Vec<&Value> = sdk_model
        .and_then(|m| m["variants"].as_array())
        .map(|v| v.iter().collect())
        .unwrap_or_default();
    let matching: Vec<&&Value> = variants
        .iter()
        .filter(|variant| {
            params.iter().all(|(id, value)| {
                variant["params"].as_array().is_some_and(|candidates| {
                    candidates.iter().any(|c| {
                        c["id"].as_str().map(str::trim) == Some(id.trim())
                            && c["value"].as_str().map(str::trim) == Some(value.trim())
                    })
                })
            })
        })
        .collect();
    !matching.is_empty() && matching.iter().all(|v| v["isMaxMode"] == true)
}

/// `cursorSdkModelSelection`: the SDK's `ModelSelection` for a Conn model selection (JSON).
pub(crate) fn sdk_model_selection(
    selection: &Value,
    models: &[Value],
    sdk_models: &[Value],
) -> Value {
    let model = selection["model"].as_str().unwrap_or_default();
    let explicit: Vec<(String, Value)> = selection["options"]
        .as_array()
        .map(|options| {
            options
                .iter()
                .filter_map(|o| Some((o["id"].as_str()?.to_owned(), o.get("value")?.clone())))
                .collect()
        })
        .unwrap_or_default();
    // Some Cursor plans reject runs that leave a catalog parameter unset; Fast stays off until picked.
    let defaults: Vec<(String, Value)> = descriptors(models, model)
        .iter()
        .filter_map(|descriptor| {
            let id = descriptor["id"].as_str()?;
            if explicit.iter().any(|(e, _)| e == id) {
                return None;
            }
            let value = if id == "fastMode" {
                Some(json!(false))
            } else {
                current_value(descriptor)
            }?;
            Some((id.to_owned(), value))
        })
        .collect();
    let params: Vec<(String, String)> = explicit
        .iter()
        .chain(defaults.iter())
        .map(|(id, value)| (sdk_parameter_id(id).to_owned(), option_text(value)))
        .collect();
    let sdk_model = sdk_models.iter().find(|m| {
        m["id"].as_str() == Some(model)
            || m["aliases"]
                .as_array()
                .is_some_and(|aliases| aliases.iter().any(|a| a.as_str() == Some(model)))
    });
    let mut out = Map::new();
    out.insert(
        "id".into(),
        json!(if model == "auto" { "default" } else { model }),
    );
    if !params.is_empty() {
        out.insert(
            "params".into(),
            Value::Array(
                params
                    .iter()
                    .map(|(id, value)| json!({"id": id, "value": value}))
                    .collect(),
            ),
        );
    }
    if max_mode(sdk_model, &params) {
        out.insert("maxMode".into(), json!(true));
    }
    Value::Object(out)
}

/// `cursorContextWindowTokens`.
pub fn context_window_tokens(selection: &Value, models: &[Value]) -> Option<u64> {
    let explicit = selection["options"]
        .as_array()
        .and_then(|options| options.iter().find(|o| o["id"] == "contextWindow"));
    let value = match explicit {
        Some(option) => option.get("value").cloned(),
        None => descriptors(models, selection["model"].as_str().unwrap_or_default())
            .iter()
            .find(|d| d["id"] == "contextWindow")
            .and_then(current_value),
    }?;
    let text = value.as_str()?.trim();
    let (digits, unit) = text.split_at(text.len().checked_sub(1)?);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let factor = match unit {
        "k" | "K" => 1_000,
        "m" | "M" => 1_000_000,
        _ => return None,
    };
    let tokens = digits.parse::<u64>().ok()?.checked_mul(factor)?;
    // `Number.isSafeInteger`.
    (tokens > 0 && tokens <= 9_007_199_254_740_991).then_some(tokens)
}

/// `toTitleCaseWords`.
fn title_case_words(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let first = chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>())
                .unwrap_or_default();
            format!("{first}{}", chars.as_str().to_lowercase())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn trimmed_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `cursorSdkDefaultParameterValue`.
fn default_parameter_value(model: &Value, parameter_id: &str) -> Option<String> {
    model["variants"]
        .as_array()?
        .iter()
        .find(|variant| variant["isDefault"] == true)?["params"]
        .as_array()?
        .iter()
        .find(|p| p["id"].as_str() == Some(parameter_id))
        .and_then(|p| p["value"].as_str().map(str::to_owned))
}

/// `buildCursorCapabilitiesFromSdkModel`.
pub(crate) fn capabilities_from_sdk_model(model: &Value) -> Value {
    let mut parameters: Vec<(usize, &Value)> = model["parameters"]
        .as_array()
        .map(|p| p.iter().enumerate().collect())
        .unwrap_or_default();
    parameters.sort_by(|(li, l), (ri, r)| {
        parameter_priority(l["id"].as_str().unwrap_or_default())
            .cmp(&parameter_priority(r["id"].as_str().unwrap_or_default()))
            .then(li.cmp(ri))
    });
    let mut seen = std::collections::HashSet::new();
    let mut descriptors = Vec::new();
    for (_, parameter) in parameters {
        let native = parameter["id"].as_str().unwrap_or_default().trim();
        let id = provider_option_id(native);
        if native.is_empty() || id.is_empty() || seen.contains(id) {
            continue;
        }
        seen.insert(id.to_owned());
        let values: Vec<(String, String)> = parameter["values"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|entry| {
                        let value = trimmed_str(&entry["value"])?;
                        let label =
                            trimmed_str(&entry["displayName"]).unwrap_or_else(|| value.clone());
                        Some((value, label))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if values.is_empty() {
            continue;
        }
        let label = trimmed_str(&parameter["displayName"]).unwrap_or_else(|| title_case_words(id));
        let default = default_parameter_value(model, native);
        let lower: std::collections::HashSet<String> =
            values.iter().map(|(v, _)| v.to_lowercase()).collect();
        if values.len() == 2 && lower.contains("true") && lower.contains("false") {
            let mut descriptor = json!({"id": id, "label": label, "type": "boolean"});
            if let Some(default) = default.as_deref().filter(|d| *d == "true" || *d == "false") {
                descriptor["currentValue"] = json!(default == "true");
            }
            descriptors.push(descriptor);
            continue;
        }
        let options: Vec<Value> = values
            .iter()
            .map(|(value, label)| {
                let mut option = json!({"id": value, "label": label});
                if default.as_deref() == Some(value.as_str()) {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        let mut descriptor =
            json!({"id": id, "label": label, "type": "select", "options": options});
        if let Some(current) = options_default(&descriptor) {
            descriptor["currentValue"] = json!(current);
        }
        descriptors.push(descriptor);
    }
    json!({ "optionDescriptors": descriptors })
}

fn options_default(descriptor: &Value) -> Option<String> {
    descriptor["options"]
        .as_array()?
        .iter()
        .find(|o| o["isDefault"] == true)
        .and_then(|o| o["id"].as_str().map(str::to_owned))
}

/// `buildCursorDiscoveredModelsFromSdk`.
pub(crate) fn discovered_models(models: &[Value]) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    models
        .iter()
        .filter_map(|model| {
            let slug = trimmed_str(&model["id"])?;
            let name = trimmed_str(&model["displayName"])?;
            if !seen.insert(slug.clone()) {
                return None;
            }
            let aliases: Vec<String> = model["aliases"]
                .as_array()
                .map(|a| a.iter().filter_map(trimmed_str).collect())
                .unwrap_or_default();
            let mut entry = Map::new();
            entry.insert("slug".into(), json!(slug));
            entry.insert("name".into(), json!(name));
            if !aliases.is_empty() {
                entry.insert("aliases".into(), json!(aliases));
            }
            entry.insert("isCustom".into(), json!(false));
            entry.insert("capabilities".into(), capabilities_from_sdk_model(model));
            Some(Value::Object(entry))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk_model() -> Value {
        json!({
            "id": "grok-4.6", "displayName": "Grok 4.6", "aliases": ["grok"],
            "parameters": [
                {"id": "fast", "values": [{"value": "true"}, {"value": "false"}]},
                {"id": "thinking", "displayName": "Thinking", "values": [{"value": "low"}, {"value": "high", "displayName": "High"}]},
                {"id": "context", "values": [{"value": "200k"}, {"value": "1m"}]},
            ],
            "variants": [
                {"params": [{"id": "context", "value": "200k"}, {"id": "thinking", "value": "low"}, {"id": "fast", "value": "false"}], "displayName": "Default", "isDefault": true},
                {"params": [{"id": "context", "value": "1m"}], "displayName": "Max", "isMaxMode": true},
            ],
        })
    }

    /// `buildCursorCapabilitiesFromSdkModel`: priority order, renamed ids, defaults.
    #[test]
    fn capabilities_follow_t3() {
        assert_eq!(
            capabilities_from_sdk_model(&sdk_model()),
            json!({"optionDescriptors": [
                {"id": "contextWindow", "label": "Contextwindow", "type": "select",
                 "options": [{"id": "200k", "label": "200k", "isDefault": true}, {"id": "1m", "label": "1m"}],
                 "currentValue": "200k"},
                {"id": "fastMode", "label": "Fastmode", "type": "boolean", "currentValue": false},
                {"id": "thinking", "label": "Thinking", "type": "select",
                 "options": [{"id": "low", "label": "low", "isDefault": true}, {"id": "high", "label": "High"}],
                 "currentValue": "low"},
            ]})
        );
    }

    #[test]
    fn discovered_models_keep_aliases_and_skip_duplicates() {
        let models = discovered_models(&[
            sdk_model(),
            sdk_model(),
            json!({"id": " ", "displayName": "x"}),
        ]);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "grok-4.6");
        assert_eq!(models[0]["aliases"], json!(["grok"]));
        assert_eq!(models[0]["isCustom"], false);
    }

    /// `cursorSdkModelSelection`: catalog defaults fill unset options, Fast stays off, and
    /// Max Mode follows the variants.
    #[test]
    fn selections_follow_t3() {
        let models = discovered_models(&[sdk_model()]);
        let selection = json!({"instanceId": "cursor", "model": "grok-4.6", "options": [{"id": "contextWindow", "value": "1m"}]});
        assert_eq!(
            sdk_model_selection(&selection, &models, &[sdk_model()]),
            json!({"id": "grok-4.6", "params": [
                {"id": "context", "value": "1m"},
                {"id": "fast", "value": "false"},
                {"id": "thinking", "value": "low"},
            ]})
        );
        let only_context = json!({"instanceId": "cursor", "model": "grok", "options": [{"id": "contextWindow", "value": "1m"}]});
        assert_eq!(
            sdk_model_selection(&only_context, &[], &[sdk_model()]),
            json!({"id": "grok", "params": [{"id": "context", "value": "1m"}], "maxMode": true})
        );
        assert_eq!(
            sdk_model_selection(&json!({"instanceId": "cursor", "model": "auto"}), &[], &[]),
            json!({"id": "default"})
        );
    }

    #[test]
    fn context_windows_follow_t3() {
        let models = discovered_models(&[sdk_model()]);
        let selection = |options: Value| json!({"model": "grok-4.6", "options": options});
        assert_eq!(
            context_window_tokens(&selection(json!([])), &models),
            Some(200_000)
        );
        assert_eq!(
            context_window_tokens(
                &selection(json!([{"id": "contextWindow", "value": "1M"}])),
                &models
            ),
            Some(1_000_000)
        );
        assert_eq!(
            context_window_tokens(
                &selection(json!([{"id": "contextWindow", "value": "big"}])),
                &models
            ),
            None
        );
        assert_eq!(context_window_tokens(&json!({"model": "x"}), &models), None);
    }
}
