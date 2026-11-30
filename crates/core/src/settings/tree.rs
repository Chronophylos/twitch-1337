pub(super) fn diff(
    a: &serde_json::Value,
    b: &serde_json::Value,
) -> Vec<(String, serde_json::Value, serde_json::Value)> {
    let mut out = Vec::new();
    diff_at("", a, b, &mut out);
    out
}

fn diff_at(
    path: &str,
    a: &serde_json::Value,
    b: &serde_json::Value,
    out: &mut Vec<(String, serde_json::Value, serde_json::Value)>,
) {
    match (a.as_object(), b.as_object()) {
        (Some(a_obj), Some(b_obj)) => {
            let mut keys: Vec<&String> = a_obj.keys().chain(b_obj.keys()).collect();
            keys.sort();
            keys.dedup();

            for key in keys {
                let child_a = a_obj.get(key).unwrap_or(&serde_json::Value::Null);
                let child_b = b_obj.get(key).unwrap_or(&serde_json::Value::Null);
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                diff_at(&child_path, child_a, child_b, out);
            }
        }
        _ => {
            if a != b {
                out.push((path.to_string(), a.clone(), b.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::diff;
    use serde_json::json;

    #[test]
    fn diff_reports_changed_leaves_by_dotted_path() {
        let cases = [
            (
                json!({ "cooldowns": { "ai": 30 } }),
                json!({ "cooldowns": { "ai": 30 } }),
                vec![],
            ),
            (
                json!({ "ai": { "web": { "timeout": 30 } } }),
                json!({ "ai": { "web": { "timeout": 60 } } }),
                vec![("ai.web.timeout", json!(30), json!(60))],
            ),
            // Null vs object is one entry, not recursed.
            (
                json!({ "ai": { "chat_logs": null } }),
                json!({ "ai": { "chat_logs": { "enabled": true } } }),
                vec![("ai.chat_logs", json!(null), json!({ "enabled": true }))],
            ),
            // Arrays diff wholesale.
            (
                json!({ "schedules": [1, 2, 3] }),
                json!({ "schedules": [1, 2, 4] }),
                vec![("schedules", json!([1, 2, 3]), json!([1, 2, 4]))],
            ),
            (
                json!({ "cooldowns": { "ai": 30 } }),
                json!({ "cooldowns": { "ai": 30, "news": 60 } }),
                vec![("cooldowns.news", json!(null), json!(60))],
            ),
        ];
        for (a, b, want) in cases {
            let want: Vec<_> = want
                .into_iter()
                .map(|(k, old, new)| (k.to_owned(), old, new))
                .collect();
            assert_eq!(diff(&a, &b), want, "{a} -> {b}");
        }
    }
}
