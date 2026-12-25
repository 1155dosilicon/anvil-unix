//! Typed access to tool arguments.

use super::*;

pub(super) fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

pub(super) fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

pub(super) fn u32_arg(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
        .and_then(|n| u32::try_from(n).ok())
}

pub(super) fn limit_arg(args: &Value, default: usize) -> usize {
    args.get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_LIST_LIMIT))
        .unwrap_or(default)
}

pub(super) fn timeout_arg(args: &Value, default_secs: u64) -> Duration {
    Duration::from_secs(
        args.get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(default_secs)
            .clamp(1, 1800),
    )
}

pub(super) fn env_map_checked(args: &Value, key: &str) -> Result<BTreeMap<String, String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                if k.trim().is_empty() || k.contains('=') || k.contains('\0') {
                    return Err(format!("invalid environment variable name in `{key}`: `{k}`"));
                }
                match v.as_str() {
                    Some(s) => {
                        out.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return Err(format!(
                            "invalid parameter `{key}`: every value must be a string (key `{k}`)"
                        ))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!(
            "invalid parameter `{key}`: expected an object mapping strings to strings"
        )),
    }
}

pub(super) fn string_vec_checked(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(format!("invalid parameter `{key}`: every element must be a string")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("invalid parameter `{key}`: expected an array of strings")),
    }
}
