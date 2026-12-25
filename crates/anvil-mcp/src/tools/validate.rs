//! Argument validation against the tool's own schema, in one place, before dispatch.
//!
//! A misspelt or mistyped argument used to be ignored, so a call could report success
//! for something it never did (`lsp_rename` with `apply: "false"` wrote the files).

use serde_json::Map;

use super::schema::input_schema;
use super::*;

/// Errors listed in one answer; the others are only counted.
const MAX_ERRORS: usize = 10;
/// Characters of an unknown parameter name quoted back.
const MAX_NAME_CHARS: usize = 60;

/// Check `args` for tool `name` and return them with aliases resolved to the advertised
/// names. Unknown tools pass through (the dispatcher reports them).
pub(super) fn normalize_args(name: &str, args: &Value) -> Result<Value, String> {
    let Some(schema) = input_schema(name) else {
        return Ok(args.clone());
    };
    let empty = Map::new();
    let given = match args {
        Value::Null => &empty,
        Value::Object(map) => map,
        other => return Err(format!("`arguments` must be an object, got {}", describe(other))),
    };
    let props = schema["properties"].as_object().expect("schema has properties");

    let mut out = Map::new();
    let mut errors = Vec::new();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // Some models fill in every optional parameter, with "" for the ones they do not need.
    let blank_choice = |key: &str, value: &Value| {
        value.as_str().is_some_and(|s| s.trim().is_empty())
            && find_prop(key, props).is_some_and(|(name, p)| p["enum"].is_array() && !required.contains(&name))
    };
    for (key, value) in given.iter().filter(|(k, v)| !v.is_null() && !blank_choice(k, v)) {
        let (canonical, value) = match resolve(name, key, value, props) {
            Ok(v) => v,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        match out.get(&canonical) {
            Some(previous) if *previous != value && canonical == "apply" => {
                errors.push("`apply` and `dry_run` contradict each other: pass one of them, not both".into());
            }
            Some(previous) if *previous != value => errors.push(format!(
                "`{key}` is another name for `{canonical}`: pass one of them, not both"
            )),
            _ => {
                out.insert(canonical, value);
            }
        }
    }
    for required in required {
        let mistyped = errors.iter().any(|e| e.contains(&format!("`{required}`")));
        if !out.contains_key(required) && !mistyped {
            errors.push(format!("missing required parameter `{required}`"));
        }
    }
    if errors.len() > MAX_ERRORS {
        let more = errors.len() - MAX_ERRORS;
        errors.truncate(MAX_ERRORS);
        errors.push(format!("and {more} more errors"));
    }
    if errors.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(format!("{} (nothing was run)", errors.join("; ")))
    }
}

/// The advertised name and schema of parameter `key`, which may be an alias.
fn find_prop<'a>(key: &str, props: &'a Map<String, Value>) -> Option<(&'a str, &'a Value)> {
    let is_alias = |p: &Value| p["x-alias"].as_array().is_some_and(|a| a.iter().any(|v| v == key));
    props
        .get_key_value(key)
        .or_else(|| props.iter().find(|(_, p)| is_alias(p)))
        .map(|(name, prop)| (name.as_str(), prop))
}

/// Map one argument to its advertised name and checked value.
fn resolve(tool: &str, key: &str, value: &Value, props: &Map<String, Value>) -> Result<(String, Value), String> {
    if let Some((canonical, prop)) = find_prop(key, props) {
        return Ok((canonical.to_string(), check(key, value, prop)?));
    }
    let boolean = || value.as_bool().ok_or_else(|| mistyped(key, "true or false", value));
    match key {
        // Every tool accepts `verbose`: it also raises the response size limit.
        "verbose" => Ok((key.to_string(), json!(boolean()?))),
        "dry_run" if tool == "lsp_rename" => Ok(("apply".to_string(), json!(!boolean()?))),
        _ => Err(unknown(key, props)),
    }
}

fn describe(value: &Value) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => return "an array".into(),
        Value::Object(_) => return "an object".into(),
    };
    let text: String = value.to_string().chars().take(40).collect();
    format!("{kind} {text}")
}

fn mistyped(key: &str, expected: &str, value: &Value) -> String {
    format!(
        "invalid parameter `{key}`: expected {expected}, got {}",
        describe(value)
    )
}

fn check(key: &str, value: &Value, prop: &Value) -> Result<Value, String> {
    let bad = |expected: &str| Err(mistyped(key, expected, value));
    match prop["type"].as_str().unwrap_or_default() {
        "boolean" if !value.is_boolean() => bad("true or false"),
        "string" => match value.as_str() {
            None => bad("a string"),
            Some(text) => check_choice(key, text, prop),
        },
        "integer" => {
            // JSON has one number type: `5.0` is a valid integer.
            let number = value
                .as_i64()
                .or_else(|| value.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64));
            let (min, max) = (
                prop["minimum"].as_i64().unwrap_or(0),
                prop["maximum"].as_i64().unwrap_or(i64::from(u32::MAX)),
            );
            match number {
                None => bad("an integer"),
                Some(n) if n < min => bad(&format!("an integer >= {min}")),
                Some(n) if n > max => bad(&format!("an integer <= {max}")),
                Some(n) => Ok(json!(n)),
            }
        }
        "array" if !value.as_array().is_some_and(|a| a.iter().all(Value::is_string)) => bad("an array of strings"),
        "object" if !value.as_object().is_some_and(|o| o.values().all(Value::is_string)) => {
            bad("an object whose values are all strings")
        }
        _ => Ok(value.clone()),
    }
}

/// Enumerated strings: exact values, matched without regard to case or surrounding spaces.
fn check_choice(key: &str, text: &str, prop: &Value) -> Result<Value, String> {
    let Some(choices) = prop["enum"].as_array() else {
        return Ok(json!(text));
    };
    let wanted = text.trim();
    let also = prop["x-also"].as_array();
    let found = choices
        .iter()
        .chain(also.into_iter().flatten())
        .find(|c| c.as_str().is_some_and(|c| c.eq_ignore_ascii_case(wanted)));
    match found {
        Some(choice) => Ok(choice.clone()),
        None => {
            let list: Vec<&str> = choices.iter().filter_map(Value::as_str).collect();
            Err(mistyped(key, &format!("one of {}", list.join(", ")), &json!(text)))
        }
    }
}

/// Names models commonly use for ours, tried in order against the tool's parameters.
const SYNONYMS: &[(&[&str], &[&str])] = &[
    (
        &[
            "cwd",
            "dir",
            "directory",
            "root",
            "project",
            "project_dir",
            "path",
            "workdir",
            "working_dir",
        ],
        &["workspace", "file"],
    ),
    (&["timeout", "timeout_ms", "timeout_s"], &["timeout_secs", "wait_ms"]),
    (
        &["test", "test_name", "name", "tests", "pattern"],
        &["test_filter", "filter", "symbol", "query"],
    ),
    (&["path", "filename", "file_path", "uri", "source"], &["file", "files"]),
    (&["sources", "source"], &["files"]),
    (&["column", "character"], &["col"]),
    (&["identifier"], &["symbol"]),
    (&["to", "new"], &["new_name"]),
    (&["max", "max_results", "count"], &["limit"]),
    (&["command", "executable", "binary", "exe"], &["program"]),
    (&["argv", "arguments", "program_args"], &["args", "extra_args"]),
    (&["environment", "env_vars"], &["env"]),
    (&["input"], &["stdin"]),
    (&["profile", "release", "config"], &["release", "build_type"]),
    (&["crate"], &["package"]),
    (&["preview"], &["apply"]),
];

/// Settings that have no parameter of their own because `extra_args` covers them.
const FLAG_LIKE: &[&str] = &[
    "std",
    "features",
    "all_features",
    "no_default_features",
    "all_targets",
    "cflags",
    "cxxflags",
    "ldflags",
    "flags",
    "defines",
    "include_dirs",
    "libs",
    "opt_level",
    "optimize",
    "jobs",
    "bin",
    "lib",
    "example",
    "checks",
    "style",
    "warnings",
];

fn unknown(key: &str, props: &Map<String, Value>) -> String {
    let clipped = key
        .char_indices()
        .nth(MAX_NAME_CHARS)
        .map(|(end, _)| format!("{}…", &key[..end]));
    let key = clipped.as_deref().unwrap_or(key);
    let advertised = || {
        props
            .iter()
            .filter(|(_, p)| p.get("x-hidden").is_none())
            .map(|(k, _)| k.as_str())
    };
    let squash = |s: &str| s.replace(['_', '-'], "").to_ascii_lowercase();
    let wanted = squash(key);
    let same_word = |name: &str| {
        let name = squash(name);
        let distance = edit_distance(&wanted, &name);
        distance == 0 || (wanted.len() >= 4 && distance <= 1 + wanted.len() / 6)
    };
    let suggestion = advertised().find(|n| same_word(n)).or_else(|| {
        SYNONYMS
            .iter()
            .filter(|(from, _)| from.iter().any(|f| squash(f) == wanted))
            .flat_map(|(_, to)| to.iter().copied())
            .find(|to| props.contains_key(*to))
    });
    if let Some(name) = suggestion {
        return format!("unknown parameter `{key}`; did you mean `{name}`?");
    }
    if props.contains_key("extra_args") && FLAG_LIKE.iter().any(|f| squash(f) == wanted) {
        return format!("unknown parameter `{key}`; pass the flag in `extra_args`");
    }
    let names: Vec<&str> = advertised().collect();
    if names.is_empty() {
        return format!("unknown parameter `{key}`; this tool takes none");
    }
    format!("unknown parameter `{key}`; valid: {}", names.join(", "))
}

/// Levenshtein distance over bytes (parameter names are ASCII).
fn edit_distance(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.bytes().enumerate() {
            let substitute = diagonal + usize::from(ca != cb);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    fn err(tool: &str, args: Value) -> String {
        normalize_args(tool, &args).expect_err("must be rejected")
    }

    #[test]
    fn unknown_parameters_are_rejected_with_a_suggestion() {
        for (tool, args, hint) in [
            ("run_program", json!({ "program": "pwd", "cwd": "/usr" }), "`workspace`"),
            (
                "run_program",
                json!({ "program": "pwd", "timeout": 1 }),
                "`timeout_secs`",
            ),
            (
                "rust_cargo",
                json!({ "action": "test", "test_name": "a" }),
                "`test_filter`",
            ),
            (
                "rust_cargo",
                json!({ "action": "check", "features": ["x"] }),
                "`extra_args`",
            ),
            ("cc_build", json!({ "files": ["a.c"], "std": "c99" }), "`extra_args`"),
            (
                "cc_build",
                json!({ "files": ["a.c"], "extra_arg": ["-Werror"] }),
                "`extra_args`",
            ),
            (
                "debug_run",
                json!({ "program": "a", "breakpoint": "main" }),
                "`breakpoints`",
            ),
            ("lsp_hover", json!({ "file": "a.rs", "line": 1, "column": 2 }), "`col`"),
            (
                "lsp_rename",
                json!({ "file": "a", "line": 1, "newName": "b" }),
                "`new_name`",
            ),
            (
                "lsp_diagnostics",
                json!({ "file": "a", "zzz": 1 }),
                "valid: file, limit, wait_ms",
            ),
            ("skill_list", json!({ "zzz": 1 }), "takes none"),
        ] {
            let e = err(tool, args);
            assert!(e.contains("unknown parameter") && e.contains(hint), "{tool}: {e}");
            assert!(e.contains("nothing was run") && e.len() < 250, "{e}");
        }
    }

    #[test]
    fn wrong_types_and_values_are_rejected() {
        for (tool, args, hint) in [
            (
                "run_program",
                json!({ "program": "a", "timeout_secs": "1" }),
                "an integer, got string \"1\"",
            ),
            (
                "run_program",
                json!({ "program": "a", "timeout_secs": 3600 }),
                "<= 1800",
            ),
            ("run_program", json!({ "program": "a", "timeout_secs": -1 }), ">= 1"),
            ("run_program", json!({ "program": "a", "stdin": 5 }), "a string"),
            ("run_program", json!({ "program": "a", "env": { "A": 1 } }), "strings"),
            (
                "run_program",
                json!({ "program": "a", "runner": "perf" }),
                "one of direct, valgrind, strace",
            ),
            ("cc_build", json!({ "files": "a.c" }), "an array of strings"),
            ("cc_build", json!({ "static_link": "true" }), "true or false"),
            ("lsp_hover", json!({ "file": "a", "line": 0 }), ">= 1"),
            ("lsp_hover", json!({ "file": "a", "line": 1.5 }), "an integer"),
            ("rust_cargo", json!([]), "must be an object"),
            ("rust_cargo", json!({}), "missing required parameter `action`"),
        ] {
            let e = err(tool, args);
            assert!(e.contains(hint), "{tool}: {e}");
        }
    }

    #[test]
    fn a_blank_optional_choice_is_the_same_as_none() {
        let ok = |tool: &str, args: Value| normalize_args(tool, &args).unwrap();
        for (tool, args, key) in [
            ("run_program", json!({ "program": "a" }), "runner"),
            ("debug_run", json!({ "program": "a" }), "debugger"),
            ("cc_build", json!({ "files": ["a.c"] }), "compiler"),
            ("cc_build", json!({ "files": ["a.c"] }), "build_system"),
            (
                "cc_lint_format",
                json!({ "tool": "clang-tidy", "files": ["a.c"] }),
                "mode",
            ),
            ("lsp_symbols", json!({ "query": "a" }), "language"),
            ("lsp_call_hierarchy", json!({ "file": "a", "line": 1 }), "direction"),
        ] {
            for blank in ["", " "] {
                let mut with = args.clone();
                with[key] = json!(blank);
                assert_eq!(ok(tool, with), args, "{tool} {key}");
            }
        }
        // A required choice, or an unknown name, is still an error.
        assert!(err("rust_cargo", json!({ "action": "" })).contains("one of"));
        assert!(err("run_program", json!({ "program": "a", "runer": "" })).contains("`runner`"));
    }

    #[test]
    fn the_macro_expansion_example_of_the_rust_guide_gives_a_position() {
        let guide = include_str!("../../../../skills/rust-systems.md");
        let (before, _) = guide.split_once("expand_macro: true").unwrap();
        let (_, call) = before.rsplit_once("lsp_hover(").unwrap();
        assert!(call.contains("line") && call.contains("symbol:"), "{call}");
    }

    #[test]
    fn absurd_input_gets_a_short_error() {
        let long = "é".repeat(100_000);
        let e = err("run_program", json!({ "program": "ls", &long: 1 }));
        assert!(e.contains("unknown parameter `éé") && e.len() < 1_000, "{}", e.len());

        let mut many: Map<String, Value> = (0..20_000).map(|i| (format!("zzz{i}"), json!(1))).collect();
        many.insert("program".into(), json!("ls"));
        let e = err("run_program", Value::Object(many));
        assert!(e.contains("and 19990 more errors") && e.len() < 5_000, "{e}");
    }

    #[test]
    fn valid_arguments_pass_and_aliases_become_canonical() {
        let ok = |tool: &str, args: Value| normalize_args(tool, &args).unwrap();
        assert_eq!(ok("skill_list", Value::Null), json!({}));
        assert_eq!(
            ok(
                "rust_cargo",
                json!({ "action": "test", "filter": "a", "package": null })
            ),
            json!({ "action": "test", "test_filter": "a" })
        );
        assert_eq!(
            ok("cc_build", json!({ "file": "a.c", "compiler": "G++" }))["compiler"],
            "g++"
        );
        assert_eq!(
            ok("lsp_hover", json!({ "file": "a", "line": 5.0 }))["line"].as_u64(),
            Some(5)
        );
        // `verbose` is harmless everywhere, advertised or not.
        assert_eq!(
            ok("lsp_definition", json!({ "file": "a", "line": 1, "verbose": true }))["verbose"],
            true
        );
    }

    #[test]
    fn rename_preview_is_never_mistaken_for_apply() {
        let base = |extra: Value| {
            let mut args = json!({ "file": "a.rs", "line": 1, "symbol": "x", "new_name": "y" });
            for (k, v) in extra.as_object().unwrap() {
                args[k] = v.clone();
            }
            normalize_args("lsp_rename", &args)
        };
        assert_eq!(base(json!({ "dry_run": true })).unwrap()["apply"], false);
        assert_eq!(base(json!({ "dry_run": false })).unwrap()["apply"], true);
        assert_eq!(
            base(json!({ "dry_run": true, "apply": false })).unwrap()["apply"],
            false
        );
        assert!(base(json!({ "dry_run": true, "apply": true }))
            .unwrap_err()
            .contains("not both"));
        assert!(base(json!({ "apply": "false" })).unwrap_err().contains("true or false"));
        assert!(base(json!({ "dry_run": "true" }))
            .unwrap_err()
            .contains("true or false"));
    }
}
