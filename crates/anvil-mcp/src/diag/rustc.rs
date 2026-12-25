//! Cargo / rustc JSON.

use super::*;

pub(super) fn span_u32(span: &Value, key: &str) -> Option<u32> {
    span.get(key).and_then(Value::as_u64).map(|n| n as u32)
}

pub(super) fn span_file(span: &Value) -> Option<&str> {
    span.get("file_name").and_then(Value::as_str)
}

pub(super) fn span_loc(span: &Value) -> String {
    format!(
        "{}:{}:{}",
        span_file(span).unwrap_or("?"),
        span_u32(span, "line_start").unwrap_or(0),
        span_u32(span, "column_start").unwrap_or(0)
    )
}

pub(super) fn span_label(span: &Value) -> Option<&str> {
    span.get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.trim().is_empty())
}

pub(super) fn span_fix(span: &Value) -> Option<Fix> {
    let replacement = span.get("suggested_replacement").and_then(Value::as_str)?;
    Some(Fix {
        file: span_file(span)?.to_string(),
        line: span_u32(span, "line_start")?,
        col: span_u32(span, "column_start")?,
        end_line: span_u32(span, "line_end")?,
        end_col: span_u32(span, "column_end")?,
        replacement: replacement.to_string(),
        applicability: span
            .get("suggestion_applicability")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// One rustc `compiler-message` → diagnostic with label, help/note lines and fixes.
pub fn parse_rustc_message(msg: &Value) -> Option<CompilerDiagnostic> {
    let level = msg.get("level").and_then(Value::as_str).unwrap_or("info");
    if level == "failure-note" {
        return None;
    }
    let level = if level.starts_with("error") { "error" } else { level };
    let mut d = CompilerDiagnostic::new(level, msg.get("message").and_then(Value::as_str).unwrap_or(""));
    d.code = msg.pointer("/code/code").and_then(Value::as_str).map(str::to_string);

    let spans: &[Value] = msg.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let primary = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| spans.first());
    if let Some(p) = primary {
        d.file = span_file(p).map(str::to_string);
        d.line = span_u32(p, "line_start");
        d.col = span_u32(p, "column_start");
        d.end_line = span_u32(p, "line_end");
        d.end_col = span_u32(p, "column_end");
        d.label = span_label(p).map(str::to_string);
    }
    for s in spans {
        if let Some(fix) = span_fix(s) {
            d.fixes.push(fix);
        }
        let is_primary = s.get("is_primary").and_then(Value::as_bool) == Some(true);
        if !is_primary {
            if let Some(label) = span_label(s) {
                d.push_note(format!("note: {label} ({})", span_loc(s)));
            }
        }
    }

    let children: &[Value] = msg.get("children").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    for child in children {
        let clevel = child.get("level").and_then(Value::as_str).unwrap_or("note");
        let cmsg = child.get("message").and_then(Value::as_str).unwrap_or("").trim();
        let cspans: &[Value] = child.get("spans").and_then(Value::as_array).map_or(&[], Vec::as_slice);
        let fixes: Vec<Fix> = cspans.iter().filter_map(span_fix).collect();
        let mut note = format!("{clevel}: {cmsg}");
        if let [only] = fixes.as_slice() {
            if !only.replacement.contains('\n') && only.replacement.len() <= 120 {
                note.push_str(&format!(": `{}`", only.replacement));
            }
        } else if fixes.is_empty() {
            if let Some(s) = cspans.first() {
                let same_spot = span_file(s) == d.file.as_deref() && span_u32(s, "line_start") == d.line;
                if !same_spot {
                    note.push_str(&format!(" ({})", span_loc(s)));
                }
            }
        }
        if !cmsg.is_empty() {
            d.push_note(note);
        }
        d.fixes.extend(fixes);
    }
    d.fixes.dedup();
    if d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed") {
        let mut combined = d.message.clone();
        for n in &d.notes {
            combined.push('\n');
            combined.push_str(n);
        }
        for hint in linker_error_hints(&combined) {
            d.push_note(hint);
        }
    }
    Some(d)
}

/// Parse Cargo `--message-format=json*` lines into structured diagnostics, returning
/// them with every non-Cargo line (test harness output, program output) preserved.
pub fn parse_cargo_json_diagnostics(raw: &str) -> (Vec<CompilerDiagnostic>, String) {
    let mut diags: Vec<CompilerDiagnostic> = Vec::new();
    let mut non_json_lines = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            if !trimmed.is_empty() {
                non_json_lines.push(line.trim_end_matches('\r'));
            }
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            non_json_lines.push(line.trim_end_matches('\r'));
            continue;
        };
        match val.get("reason").and_then(Value::as_str) {
            Some("compiler-message") => {}
            Some("compiler-artifact" | "build-script-executed" | "build-finished") => continue,
            _ => {
                // Not a Cargo JSON message (e.g. JSON printed by a test): preserve in stdout.
                non_json_lines.push(line.trim_end_matches('\r'));
                continue;
            }
        }
        let Some(diag) = val.get("message").and_then(parse_rustc_message) else {
            continue;
        };
        // Summary lines ("aborting due to 2 previous errors", "N warnings emitted") add nothing.
        if diag.file.is_none()
            && (diag.message.starts_with("aborting due to")
                || diag.message.ends_with("warning emitted")
                || diag.message.ends_with("warnings emitted"))
        {
            continue;
        }
        push_diagnostic(&mut diags, diag);
    }

    (diags, non_json_lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Clang / clang-tidy / lld / CMake text output
// ---------------------------------------------------------------------------
