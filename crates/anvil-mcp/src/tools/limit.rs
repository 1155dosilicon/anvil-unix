//! Last line of defence on response size.
//!
//! Each tool limits its own fields; this cap covers what slips through (one runaway
//! backtrace used to answer with 6.5 MB). The result stays valid JSON, small fields
//! survive intact, and every cut is listed in `response_truncated`.

use std::io;

use serde_json::Map;

use super::*;

pub(super) const MAX_RESPONSE_BYTES: usize = 48 << 10;
pub(super) const MAX_VERBOSE_RESPONSE_BYTES: usize = 192 << 10;
/// Room kept for the `response_truncated` notice itself.
const NOTICE_BYTES: usize = 2 << 10;
/// Cut fields named in the notice; the others are only counted.
const MAX_LISTED_CUTS: usize = 8;

/// Shrink `payload` until it serializes to at most the limit for this verbosity.
pub(super) fn cap_payload(payload: &mut Value, verbose: bool) {
    let max = if verbose {
        MAX_VERBOSE_RESPONSE_BYTES
    } else {
        MAX_RESPONSE_BYTES
    };
    let original = encoded_len(payload);
    if original <= max {
        return;
    }
    let mut cuts = Vec::new();
    shrink(payload, max - NOTICE_BYTES, "", &mut cuts);
    if !payload.is_object() || encoded_len(payload) > max - NOTICE_BYTES {
        // Pathological shapes (deep nesting of tiny values): keep only what tells the outcome.
        let mut kept = Map::new();
        for key in ["ok", "summary", "error"] {
            if let Some(v) = payload.get(key).filter(|v| encoded_len(v) < max / 4) {
                kept.insert(key.into(), v.clone());
            }
        }
        *payload = Value::Object(kept);
        cuts = vec![("*".into(), "every other field dropped".into())];
    }

    let mut cut = Map::new();
    for (path, what) in cuts.iter().take(MAX_LISTED_CUTS) {
        cut.insert(path.chars().take(80).collect(), json!(what));
    }
    let mut notice = json!({ "limit_bytes": max, "full_bytes": original, "cut": cut });
    if cuts.len() > MAX_LISTED_CUTS {
        notice["more_cuts"] = json!(cuts.len() - MAX_LISTED_CUTS);
    }
    notice["hint"] = json!(if verbose {
        "narrow the request (filter, limit, one file)"
    } else {
        "narrow the request (filter, limit, one file) or pass verbose: true for a higher limit"
    });
    let map = payload.as_object_mut().expect("payload is an object");
    // Near the front, so a client that shows only the start of the text still shows it.
    let at = map.len().min(1);
    map.shift_insert(at, "response_truncated".into(), notice);
}

struct Counter(usize);

impl io::Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Length of the compact JSON text of `value`.
fn encoded_len(value: &Value) -> usize {
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("JSON values always serialize");
    counter.0
}

/// Cut `value`, which is larger than `budget`, down to about `budget` bytes of JSON.
fn shrink(value: &mut Value, budget: usize, path: &str, cuts: &mut Vec<(String, String)>) {
    match value {
        Value::String(text) => {
            let omitted = clip_middle(text, budget);
            cuts.push((path.to_string(), format!("{omitted} bytes omitted")));
        }
        Value::Array(items) => {
            let total = items.len();
            // One huge element must not push out all the ones after it.
            let per_item = budget.saturating_sub(2) / total.clamp(1, 4);
            let mut used = 2;
            let mut keep = 0;
            for item in items.iter() {
                let next = used + encoded_len(item).min(per_item) + 1;
                if next > budget {
                    break;
                }
                used = next;
                keep += 1;
            }
            items.truncate(keep);
            if keep < total {
                cuts.push((path.to_string(), format!("first {keep} of {total} items shown")));
            }
            for (i, item) in items.iter_mut().enumerate() {
                if encoded_len(item) > per_item {
                    shrink(item, per_item, &format!("{path}[{i}]"), cuts);
                }
            }
        }
        Value::Object(map) => shrink_object(map, budget, path, cuts),
        _ => {}
    }
}

fn shrink_object(map: &mut Map<String, Value>, budget: usize, path: &str, cuts: &mut Vec<(String, String)>) {
    // Quotes, colon and comma around each key, plus a minimal value.
    let key_cost = |k: &str| encoded_len(&json!(k)) + 2;
    let total = map.len();
    let mut overhead = 2;
    let mut keep = 0;
    for key in map.keys() {
        if overhead + key_cost(key) + 8 * (keep + 1) > budget {
            break;
        }
        overhead += key_cost(key);
        keep += 1;
    }
    if keep < total {
        let mut index = 0;
        map.retain(|_, _| {
            index += 1;
            index <= keep
        });
        let place = if path.is_empty() { "*" } else { path };
        cuts.push((place.to_string(), format!("first {keep} of {total} keys shown")));
    }

    // Fair share: small fields stay whole, the large ones split what is left.
    let mut sizes: Vec<usize> = map.values().map(encoded_len).collect();
    sizes.sort_unstable();
    let mut left = budget.saturating_sub(overhead);
    let mut share = usize::MAX;
    for (i, size) in sizes.iter().enumerate() {
        let level = left / (sizes.len() - i);
        if *size > level {
            share = level;
            break;
        }
        left -= size;
    }
    let before = cuts.len();
    for (key, value) in map.iter_mut() {
        if encoded_len(value) > share {
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            shrink(value, share, &child, cuts);
        }
    }
    // Never leave `truncated: false` next to a list that was just cut.
    if (cuts.len() > before || keep < total) && map.get("truncated") == Some(&Value::Bool(false)) {
        map.insert("truncated".into(), Value::Bool(true));
    }
}

/// Bytes `c` takes inside a JSON string.
fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Keep the start and the end of `text`; returns how many bytes were removed.
fn clip_middle(text: &mut String, budget: usize) -> usize {
    let half = budget.saturating_sub(48) / 2;
    let within = |chars: &mut dyn Iterator<Item = char>| {
        let mut cost = 0;
        chars
            .take_while(|c| {
                cost += escaped_len(*c);
                cost <= half
            })
            .map(char::len_utf8)
            .sum::<usize>()
    };
    let head = within(&mut text.chars());
    let tail = text.len() - within(&mut text.chars().rev()).min(text.len() - head);
    let omitted = tail - head;
    *text = format!(
        "{}\n[... {omitted} bytes omitted ...]\n{}",
        &text[..head],
        &text[tail..]
    );
    omitted
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    fn capped(mut payload: Value, verbose: bool) -> Value {
        cap_payload(&mut payload, verbose);
        let max = if verbose {
            MAX_VERBOSE_RESPONSE_BYTES
        } else {
            MAX_RESPONSE_BYTES
        };
        assert!(encoded_len(&payload) <= max, "{} bytes", encoded_len(&payload));
        payload
    }

    #[test]
    fn small_payloads_are_untouched() {
        let payload = json!({ "ok": true, "stdout": "x".repeat(40_000) });
        assert_eq!(capped(payload.clone(), false), payload);
    }

    #[test]
    fn long_lists_keep_their_start_and_report_the_cut() {
        let frames: Vec<Value> = (0..80_000).map(|i| json!({ "index": i, "function": "f" })).collect();
        let out = capped(
            json!({ "ok": false, "summary": "stack overflow", "truncated": false, "total": 80_000, "backtrace": frames }),
            false,
        );
        let kept = out["backtrace"].as_array().unwrap().len();
        assert!(kept > 500, "{kept}");
        assert_eq!(out["summary"], "stack overflow");
        assert_eq!(out["total"], 80_000);
        assert_eq!(out["truncated"], true, "a cut list must not say truncated: false");
        assert_eq!(
            out["response_truncated"]["cut"]["backtrace"],
            format!("first {kept} of 80000 items shown")
        );
        assert_eq!(out.as_object().unwrap().keys().nth(1).unwrap(), "response_truncated");
    }

    #[test]
    fn long_text_keeps_both_ends_and_counts_escapes() {
        // Control bytes take six bytes each in JSON.
        let text = format!("START{}END", "\u{1}".repeat(100_000));
        let out = capped(json!({ "ok": true, "stdout": text, "stderr": "short" }), false);
        let stdout = out["stdout"].as_str().unwrap();
        assert!(stdout.starts_with("START") && stdout.ends_with("END") && stdout.contains("bytes omitted"));
        assert_eq!(out["stderr"], "short");
        assert!(capped(json!({ "stdout": "é".repeat(400_000) }), true)["stdout"].is_string());
    }

    #[test]
    fn one_huge_item_does_not_hide_the_others() {
        let mut failures: Vec<Value> = (0..5)
            .map(|i| json!({ "name": format!("t{i}"), "message": "m" }))
            .collect();
        failures[1]["message"] = json!("x".repeat(500_000));
        let out = capped(json!({ "ok": false, "tests": { "failures": failures } }), false);
        assert_eq!(out["tests"]["failures"].as_array().unwrap().len(), 5);
        assert!(
            out["response_truncated"]["cut"]["tests.failures[1].message"].is_string(),
            "{out}"
        );
    }

    #[test]
    fn pathological_shapes_still_fit() {
        let many_keys: Map<String, Value> = (0..50_000).map(|i| (format!("k{i}"), json!(i))).collect();
        assert!(capped(Value::Object(many_keys), false)["response_truncated"].is_object());
        let mut nested = json!(0);
        for _ in 0..60 {
            nested = json!([nested.clone(), "y".repeat(2000)]);
        }
        assert_eq!(capped(json!({ "ok": true, "n": nested }), false)["ok"], true);
    }
}
