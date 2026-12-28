//! GitLab withheld-file helpers: diff-entry patch building, raw-diff section selection, and reply
//! shapes shared with the host handler and cross-crate tests.

use serde_json::{Value, json};

/// One page or slice of a GitLab diff, with the paths whose hunks GitLab withheld.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatchSlice {
    pub patch: String,
    pub truncated: bool,
    pub withheld_paths: Vec<String>,
}

fn field_str(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn quote_git_path(path: &str) -> String {
    let plain = !path.is_empty()
        && path.chars().all(|c| !c.is_whitespace() && !c.is_control() && c != '"' && c != '\\');
    if plain {
        return path.to_string();
    }
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\t' => quoted.push_str("\\t"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Builds a unified patch from GitLab diff entries. An entry whose hunks GitLab withheld
/// (`too_large` or `collapsed`) keeps its header with no hunks, which the UI renders as a withheld
/// file, and marks the slice truncated. Entries that are not objects also mark it truncated.
pub fn build_patch_entries(entries: &[Value]) -> PatchSlice {
    let mut sections: Vec<String> = Vec::new();
    let mut withheld_paths: Vec<String> = Vec::new();
    let mut truncated = false;
    for entry in entries {
        if !entry.is_object() {
            truncated = true;
            continue;
        }
        let old_path = field_str(entry, "old_path");
        let new_path = match entry.get("new_path").and_then(Value::as_str) {
            Some(path) => path.to_string(),
            None => old_path.clone(),
        };
        let new_file = entry.get("new_file").and_then(Value::as_bool).unwrap_or(false);
        let deleted = entry.get("deleted_file").and_then(Value::as_bool).unwrap_or(false);
        let renamed = entry.get("renamed_file").and_then(Value::as_bool).unwrap_or(false);
        let hunks = entry.get("diff").and_then(Value::as_str).unwrap_or("");
        let too_large = entry.get("too_large").and_then(Value::as_bool).unwrap_or(false);
        let collapsed = entry.get("collapsed").and_then(Value::as_bool).unwrap_or(false);
        let withheld = hunks.is_empty() && (too_large || collapsed);
        let a_mode = entry.get("a_mode").and_then(Value::as_str).filter(|mode| !mode.is_empty());
        let b_mode = entry.get("b_mode").and_then(Value::as_str).filter(|mode| !mode.is_empty());
        let mut header: Vec<String> = Vec::new();
        header.push(format!(
            "diff --git {} {}",
            quote_git_path(&format!("a/{old_path}")),
            quote_git_path(&format!("b/{new_path}"))
        ));
        if new_file {
            header.push(format!("new file mode {}", b_mode.unwrap_or("100644")));
        }
        if deleted {
            header.push(format!("deleted file mode {}", a_mode.unwrap_or("100644")));
        }
        if !new_file
            && !deleted
            && let (Some(a_mode), Some(b_mode)) = (a_mode, b_mode)
            && a_mode != b_mode
        {
            header.push(format!("old mode {a_mode}"));
            header.push(format!("new mode {b_mode}"));
        }
        if renamed {
            // GitLab /diffs supplies no similarity percentage. A pure rename (no hunks) is
            // exactly 100%; renamed-with-hunks/withheld entries omit the unknown line rather
            // than fabricating a 0% similarity index.
            if hunks.is_empty() && !withheld {
                header.push("similarity index 100%".to_string());
            }
            header.push(format!("rename from {}", quote_git_path(&old_path)));
            header.push(format!("rename to {}", quote_git_path(&new_path)));
        }
        header.push(format!(
            "--- {}",
            if new_file {
                "/dev/null".to_string()
            } else {
                quote_git_path(&format!("a/{old_path}"))
            }
        ));
        header.push(format!(
            "+++ {}",
            if deleted {
                "/dev/null".to_string()
            } else {
                quote_git_path(&format!("b/{new_path}"))
            }
        ));
        if withheld {
            truncated = true;
            withheld_paths.push(new_path.clone());
        }
        let mut section = header.join("\n");
        if !hunks.is_empty() {
            section.push('\n');
            section.push_str(hunks.trim_end_matches('\n'));
        }
        sections.push(section);
    }
    let patch =
        if sections.is_empty() { String::new() } else { format!("{}\n", sections.join("\n")) };
    PatchSlice { patch, truncated, withheld_paths }
}

/// The JSON reply the host sends for a GitLab diff page.
pub fn pr_diff_page_reply(
    project_id: &str,
    repository: &str,
    host: &str,
    slice: PatchSlice,
    next_cursor: Option<String>,
    withheld_files_readable: bool,
) -> Value {
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "projectId": project_id,
        "repository": repository,
        "host": host,
        "patch": slice.patch,
        "truncated": slice.truncated,
        "withheldPaths": slice.withheld_paths,
        "nextCursor": next_cursor,
        "withheldFilesReadable": withheld_files_readable,
    })
}

/// The JSON reply the host sends for one expanded withheld file section.
pub fn withheld_file_reply(
    project_id: &str,
    repository: &str,
    host: &str,
    path: &str,
    patch: &str,
) -> Value {
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "projectId": project_id,
        "repository": repository,
        "host": host,
        "path": path,
        "commit": Value::Null,
        "patch": patch,
        "truncated": false,
        "withheldPaths": [],
        "nextCursor": Value::Null,
        "withheldFilesReadable": true,
    })
}

fn decode_git_path_token(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.starts_with('"') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut index = 1usize;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'"' => break,
            b'\\' => {
                index += 1;
                if index >= bytes.len() {
                    break;
                }
                let escaped = bytes[index];
                match escaped {
                    b'n' => {
                        out.push(b'\n');
                        index += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        index += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        index += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        index += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        index += 1;
                    }
                    b'0'..=b'7' => {
                        let mut value = 0u32;
                        let mut count = 0;
                        while count < 3
                            && index < bytes.len()
                            && (b'0'..=b'7').contains(&bytes[index])
                        {
                            value = value * 8 + u32::from(bytes[index] - b'0');
                            index += 1;
                            count += 1;
                        }
                        out.push(value as u8);
                    }
                    other => {
                        out.push(b'\\');
                        out.push(other);
                        index += 1;
                    }
                }
            }
            _ => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn take_quoted_git_path(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if !text.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (index, ch) in text.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            let end = index + 1;
            return Some((&text[..end], text[end..].trim_start()));
        }
    }
    None
}

fn strip_diff_side(path: &str, side: char) -> String {
    let prefix = format!("{side}/");
    path.strip_prefix(&prefix).unwrap_or(path).to_string()
}

/// Adds both path candidates from a `diff --git` header remainder the way git writes it:
/// quoted paths carry C escapes, while spaces are left unquoted. Equal unquoted paths split in
/// the middle; different paths use the single ` b/` (or ` "b/`) boundary and are considered
/// ambiguous when that separator appears more than once.
fn push_git_header_paths(rest: &str, push: &mut impl FnMut(String)) {
    let rest = rest.trim_end();
    if rest.is_empty() {
        return;
    }
    if rest.starts_with('"') {
        let Some((first, tail)) = take_quoted_git_path(rest) else {
            return;
        };
        push(strip_diff_side(&decode_git_path_token(first), 'a'));
        let tail = tail.trim();
        if tail.is_empty() {
            return;
        }
        let second = if tail.starts_with('"') {
            take_quoted_git_path(tail).map(|(token, _)| decode_git_path_token(token))
        } else {
            Some(decode_git_path_token(tail))
        };
        if let Some(second) = second {
            push(strip_diff_side(&second, 'b'));
        }
        return;
    }
    let bytes = rest.as_bytes();
    let half = rest.len() / 2;
    if rest.len() % 2 == 1
        && bytes.get(half) == Some(&b' ')
        && rest.is_char_boundary(half)
        && rest.is_char_boundary(half + 1)
        && let (Some(a), Some(b)) =
            (rest[..half].strip_prefix("a/"), rest[half + 1..].strip_prefix("b/"))
        && a == b
    {
        push(strip_diff_side(&rest[..half], 'a'));
        push(strip_diff_side(&rest[half + 1..], 'b'));
        return;
    }
    let mut boundaries: Vec<(usize, &str)> = rest
        .match_indices(" b/")
        .map(|(at, _)| (at, &rest[at + 1..]))
        .chain(rest.match_indices(" \"b/").map(|(at, _)| (at, &rest[at + 1..])))
        .collect();
    if boundaries.len() != 1 {
        return;
    }
    let (at, right) = boundaries.remove(0);
    push(strip_diff_side(&decode_git_path_token(&rest[..at]), 'a'));
    push(strip_diff_side(&decode_git_path_token(right), 'b'));
}

fn raw_section_paths(section: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut push = |path: String| {
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
        }
    };
    for line in section.lines() {
        // Only the file header block names paths; hunk content can contain "---"/"+++" lines.
        if line.starts_with("@@") {
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            push_git_header_paths(rest, &mut push);
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            push(decode_git_path_token(rest));
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            push(decode_git_path_token(rest));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let token = decode_git_path_token(rest);
            if token != "/dev/null" {
                push(strip_diff_side(&token, 'a'));
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let token = decode_git_path_token(rest);
            if token != "/dev/null" {
                push(strip_diff_side(&token, 'b'));
            }
        }
    }
    paths
}

pub fn raw_diff_section<'a>(text: &'a str, path: &str) -> Option<&'a str> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(text.len());
        let section = &text[*start..end];
        if raw_section_paths(section).iter().any(|candidate| candidate == path) {
            return Some(section);
        }
    }
    None
}

/// Whether the file header says this is a binary patch. Hunk text is not inspected, so a text
/// change whose added line mentions a binary marker is still a text patch.
pub fn section_is_binary(section: &str) -> bool {
    for line in section.lines() {
        if line.starts_with("@@") {
            break;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            return true;
        }
    }
    false
}
