use serde_json::{Value, json};

pub fn diff_route_request(mut payload: Value) -> Value {
    payload["type"] = json!("github_pr_diff");
    payload
}

pub fn build_pr_diff_page(reply: &Value) -> Value {
    let next_cursor = reply.get("nextCursor").cloned().unwrap_or(Value::Null);
    let withheld_readable =
        reply.get("withheldFilesReadable").and_then(Value::as_bool).unwrap_or(false);
    let withheld_paths: Vec<&str> = reply
        .get("withheldPaths")
        .and_then(Value::as_array)
        .map(|paths| paths.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    json!({
        "patch": reply["patch"].as_str().unwrap_or(""),
        "truncated": reply["truncated"].as_bool().unwrap_or(false),
        "nextCursor": next_cursor,
        "omittedFileStats": [],
        "withheldFilesReadable": withheld_readable,
        "withheldPaths": withheld_paths,
    })
}
