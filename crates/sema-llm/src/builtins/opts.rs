use super::*;

/// Parse one `llm/with-fallback` chain element into a [`FallbackEntry`].
///
/// Accepted shapes:
/// - `:provider` / `"provider"` — bare name, uses the provider's default model
/// - `[:provider "model"]` — pair, with a per-provider model override
/// - `{:provider :name :model "model"}` — map form, `:model` optional
pub(super) fn parse_fallback_entry(v: &Value) -> Result<FallbackEntry, SemaError> {
    // Bare keyword or string.
    if let Some(name) = v.as_keyword().or_else(|| v.as_str().map(|s| s.to_string())) {
        return Ok(FallbackEntry {
            provider: name,
            model: None,
        });
    }
    // Map form: {:provider .. :model ..}. The :provider value may be a keyword or
    // a string.
    if let Some(map) = v.as_map_ref() {
        let provider = map
            .get(&Value::keyword("provider"))
            .and_then(|p| p.as_keyword().or_else(|| p.as_str().map(|s| s.to_string())))
            .ok_or_else(|| {
                SemaError::eval("fallback map entry must have a :provider key (keyword or string)")
            })?;
        return Ok(FallbackEntry {
            provider,
            model: map.opt_str("model"),
        });
    }
    // Pair form: [:provider "model"].
    if let Some(seq) = v.as_seq() {
        if seq.len() != 2 {
            return Err(SemaError::eval(
                "fallback pair entry must be [provider model]",
            ));
        }
        let provider = seq[0]
            .as_keyword()
            .or_else(|| seq[0].as_str().map(|s| s.to_string()))
            .ok_or_else(|| SemaError::type_error("keyword or string", seq[0].type_name()))?;
        let model = seq[1]
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| SemaError::type_error("string model", seq[1].type_name()))?;
        return Ok(FallbackEntry {
            provider,
            model: Some(model),
        });
    }
    Err(SemaError::type_error(
        "keyword, string, [provider model] pair, or map",
        v.type_name(),
    ))
}

/// Read an optional per-call `:timeout` (milliseconds) from a call's options argument.
pub(super) fn opt_timeout_ms(opts_arg: Option<&Value>) -> Option<u64> {
    opts_arg
        .and_then(|v| v.opt_int("timeout"))
        .filter(|&n| n > 0)
        .map(|n| n as u64)
}

/// Read an optional positive integer `:max-tokens` from an options map.
/// `None` (key absent) and `nil` both return `Ok(None)`. Non-positive or
/// non-integer values return an error.
pub(super) fn parse_opt_max_tokens(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<Option<u32>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("max-tokens")) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(Some(None));
    }
    let n = v
        .as_int()
        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
    let positive = u32::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| SemaError::eval(":max-tokens must be a positive integer"))?;
    Ok(Some(Some(positive)))
}

/// Read an optional positive integer `:timeout` (milliseconds) from an options map.
pub(super) fn parse_opt_timeout_ms(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<Option<u64>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("timeout")) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(Some(None));
    }
    let n = v
        .as_int()
        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
    let positive = u64::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| SemaError::eval(":timeout must be a positive integer (ms)"))?;
    Ok(Some(Some(positive)))
}

/// Read an optional `:temperature` from an options map.
pub(super) fn parse_opt_temperature(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<Option<f64>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("temperature")) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(Some(None));
    }
    let t = v
        .as_float()
        .ok_or_else(|| SemaError::type_error("number", v.type_name()))?;
    Ok(Some(Some(t)))
}

/// Read an optional `:on-max-tokens` override from an options map.
pub(super) fn parse_opt_on_max_tokens(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<sema_core::OnMaxTokens>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("on-max-tokens")) else {
        return Ok(None);
    };
    sema_core::OnMaxTokens::from_value(v)
}

/// Read an optional positive integer u32 option (`None` = absent, `Some(None)` = nil,
/// `Some(Some(n))` = positive value).
pub(super) fn parse_opt_positive_u32(
    opts: &BTreeMap<Value, Value>,
    key: &str,
) -> Result<Option<Option<u32>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword(key)) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(Some(None));
    }
    let n = v
        .as_int()
        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
    let positive = u32::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| SemaError::eval(format!(":{key} must be a positive integer")))?;
    Ok(Some(Some(positive)))
}

/// Read an optional positive integer bound (`None` = absent, `Some(None)` = nil/unlimited,
/// `Some(Some(n))` = explicit cap).
pub(super) fn parse_opt_bound(
    opts: &BTreeMap<Value, Value>,
    key: &str,
) -> Result<Option<Option<usize>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword(key)) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(Some(None));
    }
    let n = v
        .as_int()
        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
    let positive = usize::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| SemaError::eval(format!(":{key} must be a positive integer or nil")))?;
    Ok(Some(Some(positive)))
}

/// Read an optional `:compaction` setting (`#t`/`#f`/`:auto`/`:none`).
pub(super) fn parse_opt_compaction(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<bool>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("compaction")) else {
        return Ok(None);
    };
    if v.is_nil() {
        return Ok(None);
    }
    if let Some(b) = v.as_bool() {
        return Ok(Some(b));
    }
    let mode = v
        .as_keyword()
        .or_else(|| v.as_str().map(str::to_string))
        .ok_or_else(|| SemaError::type_error("boolean or keyword", v.type_name()))?;
    match mode.as_str() {
        "none" | "off" | "disabled" => Ok(Some(false)),
        "auto" | "on" | "enabled" => Ok(Some(true)),
        other => Err(SemaError::eval(format!(
            "invalid :compaction value '{other}' (expected #t, #f, :auto, or :none)"
        ))),
    }
}

/// Read an optional `:prompt-cache` setting (`None` = absent, `Some(None)` = nil,
/// `Some(Some(mode))` = explicit policy).
pub(super) fn parse_opt_prompt_cache(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<Option<sema_core::PromptCacheMode>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("prompt-cache")) else {
        return Ok(None);
    };
    Ok(Some(sema_core::PromptCacheMode::from_value(v)?))
}

/// Read an optional Ollama `:keep-alive` value (`None` = absent, `Some(None)` = nil,
/// `Some(Some(val))` = duration string or integer seconds).
pub(super) fn parse_opt_keep_alive(
    opts: &BTreeMap<Value, Value>,
) -> Result<Option<Option<serde_json::Value>>, SemaError> {
    let Some(v) = opts.get(&Value::keyword("keep-alive")) else {
        return Ok(None);
    };
    Ok(Some(sema_core::parse_keep_alive_value(v)?))
}

/// Read an optional list-of-strings option for observability tags: `:tags ["a" "b"]`,
/// or a lone string `:tags "a"`. Non-string elements are skipped.
pub(super) fn get_opt_string_list(opts: &BTreeMap<Value, Value>, key: &str) -> Vec<String> {
    match opts.get(&Value::keyword(key)) {
        Some(v) if v.as_seq().is_some() => v
            .as_seq()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()).or_else(|| x.as_keyword()))
            .collect(),
        Some(v) => v
            .as_str()
            .map(|s| vec![s.to_string()])
            .or_else(|| v.as_keyword().map(|s| vec![s]))
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Read an optional `string -> string` map option for observability metadata:
/// `:metadata {:env "prod" :team "ml"}`. Keyword keys are de-coloned (`:env` -> `env`);
/// values are stringified.
pub(super) fn get_opt_str_map(opts: &BTreeMap<Value, Value>, key: &str) -> Vec<(String, String)> {
    let Some(m) = opts.get(&Value::keyword(key)).and_then(|v| v.as_map_rc()) else {
        return Vec::new();
    };
    m.iter()
        .map(|(k, val)| {
            let ks = k
                .as_keyword()
                .or_else(|| k.as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| k.to_string());
            let vs = val
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| val.to_string());
            (ks, vs)
        })
        .collect()
}
