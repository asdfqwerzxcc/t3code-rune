//! Read-only workspace file access for the HelmR host.
//!
//! Every request is resolved against the host's project root; traversal components, absolute
//! paths and symlink escapes are rejected. Binary, oversized and unreadable files return typed
//! errors rather than fabricated content.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 5000;
const MAX_SEARCH_VISITED: usize = 5000;

pub fn error(failure: &str, operation: &str, message: &str, path: Option<&str>) -> Value {
    let mut value = json!({
        "type": "workspace_error",
        "failure": failure,
        "operation": operation,
        "message": message,
    });
    if let Some(path) = path {
        value["operationPath"] = json!(path);
        value["resolvedPath"] = json!(path);
    }
    value
}

pub(crate) fn normalize_relative(relative: &str) -> Option<String> {
    if relative.contains('\0') {
        return None;
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let part = part.to_str()?.to_string();
                if part.is_empty() || part.contains('\0') {
                    return None;
                }
                parts.push(part);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn join_relative(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn canonical_root(cwd: &Path) -> Result<PathBuf, Value> {
    std::fs::canonicalize(cwd).map_err(|_| {
        error(
            "operation_failed",
            "realpath-workspace-root",
            "The workspace folder could not be accessed.",
            Some(&cwd.display().to_string()),
        )
    })
}

pub fn resolve_existing(
    cwd: &Path,
    relative: &str,
    operation: &str,
) -> Result<(PathBuf, PathBuf, String), Value> {
    let Some(relative) = normalize_relative(relative) else {
        return Err(error(
            "workspace_path_outside_root",
            operation,
            "The requested path is outside the workspace.",
            Some(relative),
        ));
    };
    let root = canonical_root(cwd)?;
    let candidate = if relative.is_empty() {
        root.clone()
    } else {
        cwd.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    let resolved = std::fs::canonicalize(&candidate).map_err(|_| {
        error(
            "operation_failed",
            operation,
            "The path could not be accessed. It may be missing or unreadable.",
            Some(&relative),
        )
    })?;
    if !resolved.starts_with(&root) {
        return Err(error(
            "resolved_path_outside_root",
            operation,
            "The path resolves to a location outside the workspace.",
            Some(&relative),
        ));
    }
    Ok((root, resolved, relative))
}

fn listing_kind(path: &Path) -> Option<&'static str> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = std::fs::metadata(path).ok()?;
        return if target.is_dir() {
            Some("directory")
        } else if target.is_file() {
            Some("file")
        } else {
            None
        };
    }
    if kind.is_dir() {
        Some("directory")
    } else if kind.is_file() {
        Some("file")
    } else {
        None
    }
}

fn entry_kind(path: &Path) -> Option<&'static str> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        return None;
    }
    if kind.is_dir() {
        Some("directory")
    } else if kind.is_file() {
        Some("file")
    } else {
        None
    }
}

pub fn list_entries(cwd: &Path, directory_path: &str) -> Value {
    let (root, resolved, relative) = match resolve_existing(cwd, directory_path, "list") {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !resolved.is_dir() {
        return error(
            "path_not_directory",
            "list",
            "The requested path is not a directory.",
            Some(&relative),
        );
    }
    let Ok(read) = std::fs::read_dir(&resolved) else {
        return error(
            "operation_failed",
            "list",
            "The folder could not be read. It may be missing or inaccessible.",
            Some(&relative),
        );
    };
    let mut entries: Vec<Value> = Vec::new();
    let mut truncated = false;
    for item in read {
        let Ok(item) = item else { continue };
        let Some(name) = item.file_name().to_str().map(str::to_string) else { continue };
        if name == ".git" {
            continue;
        }
        let Some(kind) = listing_kind(&item.path()) else { continue };
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        let path = join_relative(&relative, &name);
        let _ = &root;
        entries.push(json!({ "path": path, "kind": kind, "ignored": false }));
    }
    entries.sort_by(|a, b| {
        let ad = a["kind"] == "directory";
        let bd = b["kind"] == "directory";
        bd.cmp(&ad).then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
    });
    json!({ "entries": entries, "truncated": truncated })
}

fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut data = input.to_vec();
    let bit_len = (input.len() as u64) * 8;
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

pub fn revision(text: &str) -> String {
    format!("{}:{}", text.encode_utf16().count(), sha256_hex(text.as_bytes()))
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 63) as usize] as char } else { '=' });
    }
    out
}

pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return Err("invalid base64 length".into());
    }
    let value = |byte: u8| -> Result<u8, String> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character".into()),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks_exact(4) {
        let a = value(chunk[0])? as u32;
        let b = value(chunk[1])? as u32;
        let c = if chunk[2] == b'=' { 0 } else { value(chunk[2])? as u32 };
        let d = if chunk[3] == b'=' { 0 } else { value(chunk[3])? as u32 };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 255) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 255) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 255) as u8);
        }
    }
    Ok(out)
}

fn resolve_for_write(
    cwd: &Path,
    relative: &str,
    operation: &str,
) -> Result<(PathBuf, PathBuf, String), Value> {
    let Some(relative) = normalize_relative(relative) else {
        return Err(error(
            "workspace_path_outside_root",
            operation,
            "The requested path is outside the workspace.",
            Some(relative),
        ));
    };
    if relative.is_empty() {
        return Err(error(
            "operation_failed",
            operation,
            "The requested file path is empty.",
            Some(relative.as_str()),
        ));
    }
    let root = canonical_root(cwd)?;
    let mut current = root.clone();
    for part in relative.split('/') {
        current.push(part);
        match std::fs::canonicalize(&current) {
            Ok(resolved) => {
                if !resolved.starts_with(&root) {
                    return Err(error(
                        "resolved_path_outside_root",
                        operation,
                        "The path resolves to a location outside the workspace.",
                        Some(&relative),
                    ));
                }
                current = resolved;
            }
            Err(_) => {
                if std::fs::symlink_metadata(&current).is_ok() {
                    return Err(error(
                        "resolved_path_outside_root",
                        operation,
                        "The path resolves to a location outside the workspace.",
                        Some(&relative),
                    ));
                }
            }
        }
    }
    Ok((root, current, relative))
}

pub fn write_file(
    cwd: &Path,
    relative_path: &str,
    contents: &str,
    if_revisions: Option<&[String]>,
) -> Value {
    let (_root, target, relative) = match resolve_for_write(cwd, relative_path, "write") {
        Ok(value) => value,
        Err(error) => return error,
    };
    if contents.len() as u64 > MAX_TEXT_BYTES {
        return error(
            "file_too_large",
            "write",
            "This text is too large to save in HelmR (limit 2 MiB).",
            Some(&relative),
        );
    }
    if target.is_dir() {
        return error(
            "path_not_file",
            "write",
            "The path is a directory, not a regular file.",
            Some(&relative),
        );
    }
    let existed = target.is_file();
    if let Some(revisions) = if_revisions.filter(|list| !list.is_empty()) {
        let current = std::fs::read(&target)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|text| revision(&text));
        if current
            .as_ref()
            .is_none_or(|current| !revisions.iter().any(|allowed| allowed == current))
        {
            return error(
                "changed_on_disk",
                "write",
                "The file changed on disk while it was being edited.",
                Some(&relative),
            );
        }
    }
    if let Some(parent) = target.parent()
        && let Err(io_error) = std::fs::create_dir_all(parent)
    {
        return error(
            "operation_failed",
            "write",
            &format!("The parent folder could not be created: {io_error}"),
            Some(&relative),
        );
    }
    let permissions = std::fs::metadata(&target).ok().map(|meta| meta.permissions());
    if let Err(io_error) = std::fs::write(&target, contents.as_bytes()) {
        return error(
            "operation_failed",
            "write",
            &format!("The file could not be written: {io_error}"),
            Some(&relative),
        );
    }
    if let Some(permissions) = permissions {
        let _ = std::fs::set_permissions(&target, permissions);
    }
    json!({
        "ok": true,
        "exists": true,
        "created": !existed,
        "byteLength": contents.len(),
        "revision": revision(contents),
    })
}

pub fn read_file(cwd: &Path, relative_path: &str) -> Value {
    let (_root, resolved, relative) = match resolve_existing(cwd, relative_path, "read") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let meta = match std::fs::metadata(&resolved) {
        Ok(meta) => meta,
        Err(_) => {
            return error(
                "operation_failed",
                "read",
                "The file could not be accessed.",
                Some(&relative),
            );
        }
    };
    if !meta.is_file() {
        return error(
            "path_not_file",
            "read",
            "The path is a directory or special file, not a regular file.",
            Some(&relative),
        );
    }
    if meta.len() > MAX_TEXT_BYTES {
        return error(
            "file_too_large",
            "read",
            "This file is too large to open in HelmR (limit 2 MiB).",
            Some(&relative),
        );
    }
    let bytes = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(_) => {
            return error(
                "operation_failed",
                "read",
                "The file could not be read. It may be missing or inaccessible.",
                Some(&relative),
            );
        }
    };
    if bytes.contains(&0) {
        return error(
            "binary_file_text",
            "read",
            "The file is binary and cannot be displayed as text.",
            Some(&relative),
        );
    }
    let contents = match String::from_utf8(bytes) {
        Ok(contents) => contents,
        Err(_) => {
            return error(
                "binary_file_text",
                "read",
                "The file is binary and cannot be displayed as text.",
                Some(&relative),
            );
        }
    };
    json!({
        "contents": contents,
        "byteLength": contents.len(),
        "truncated": false,
        "exists": true,
        "readOnly": false,
        "revision": revision(&contents),
    })
}

pub fn search_entries(cwd: &Path, query: &str, limit: usize) -> Value {
    let query = query.trim().to_lowercase();
    let limit = limit.clamp(1, 200);
    let Ok(root) = canonical_root(cwd) else {
        return error(
            "operation_failed",
            "search",
            "The workspace folder could not be accessed.",
            Some(&cwd.display().to_string()),
        );
    };
    let mut entries = Vec::new();
    let mut visited = 0usize;
    let mut truncated = false;
    let mut stack = vec![(root.clone(), String::new())];
    while let Some((folder, relative)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for item in read {
            let Ok(item) = item else { continue };
            let Some(name) = item.file_name().to_str().map(str::to_string) else { continue };
            if name == ".git" {
                continue;
            }
            let path = item.path();
            let Some(kind) = entry_kind(&path) else { continue };
            let rel = join_relative(&relative, &name);
            visited += 1;
            if visited > MAX_SEARCH_VISITED {
                truncated = true;
                break;
            }
            if !query.is_empty() && rel.to_lowercase().contains(&query) {
                if entries.len() >= limit {
                    truncated = true;
                } else {
                    entries.push(json!({ "path": rel, "kind": kind, "ignored": false }));
                }
            }
            if kind == "directory" {
                children.push((name, path));
            }
        }
        if truncated && entries.len() >= limit && visited > MAX_SEARCH_VISITED {
            break;
        }
        children.sort_by(|a, b| b.0.cmp(&a.0));
        for (name, path) in children {
            let rel = join_relative(&relative, &name);
            stack.push((path, rel));
        }
    }
    entries.sort_by(|a, b| {
        let ad = a["kind"] == "directory";
        let bd = b["kind"] == "directory";
        bd.cmp(&ad).then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
    });
    json!({ "entries": entries, "truncated": truncated })
}

fn utf16_len(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.encode_utf16().count() }
}

fn contains_whole_word(haystack: &str, needle_lower: &str, start_byte: usize) -> bool {
    let end_byte = start_byte + needle_lower.len();
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let before = haystack[..start_byte].chars().next_back().is_some_and(is_word);
    let after = haystack[end_byte..].chars().next().is_some_and(is_word);
    !before && !after
}

pub fn search_contents(
    cwd: &Path,
    query: &str,
    limit: usize,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Value {
    if use_regex {
        return error(
            "operation_failed",
            "search",
            "Regex content search is not supported by helmr-host yet.",
            None,
        );
    }
    let query = query.trim();
    if query.is_empty() {
        return json!({ "matches": [], "truncated": false, "regexFallbackError": null });
    }
    let limit = limit.clamp(1, 500);
    let Ok(root) = canonical_root(cwd) else {
        return error(
            "operation_failed",
            "search",
            "The workspace folder could not be accessed.",
            Some(&cwd.display().to_string()),
        );
    };
    let needle = if case_sensitive { query.to_string() } else { query.to_lowercase() };
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut visited = 0usize;
    let mut files = 0usize;
    let mut stack = vec![(root.clone(), String::new())];
    while let Some((folder, relative)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        for item in read {
            let Ok(item) = item else { continue };
            let Some(name) = item.file_name().to_str().map(str::to_string) else { continue };
            if name == ".git" {
                continue;
            }
            let path = item.path();
            let Some(kind) = entry_kind(&path) else { continue };
            let rel = join_relative(&relative, &name);
            visited += 1;
            if visited > MAX_SEARCH_VISITED || files > 2000 {
                truncated = true;
                break;
            }
            if kind == "directory" {
                stack.push((path, rel));
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if meta.len() > 512 * 1024 {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else { continue };
            files += 1;
            for (index, line) in text.lines().enumerate() {
                let haystack = if case_sensitive { line.to_string() } else { line.to_lowercase() };
                let mut from = 0usize;
                while let Some(at) = haystack[from..].find(&needle) {
                    let start = from + at;
                    let end = start + needle.len();
                    if whole_word && !contains_whole_word(&haystack, &needle, start) {
                        from = start + 1;
                        continue;
                    }
                    if matches.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let start_u = utf16_len(&line[..start]);
                    let end_u = start_u + utf16_len(&line[start..end]);
                    matches.push(json!({
                        "path": rel,
                        "lineNumber": index + 1,
                        "lineContent": line,
                        "matchRanges": [{
                            "start": start_u,
                            "end": end_u,
                        }],
                    }));
                    from = end.max(start + 1);
                }
                if truncated {
                    break;
                }
            }
            if truncated {
                break;
            }
        }
        if truncated {
            break;
        }
    }
    json!({ "matches": matches, "truncated": truncated, "regexFallbackError": null })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("helmr-ws-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("readme.txt"), "hello world\nsecond line\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("binary.bin"), [0u8, 1, 2, 3, 255]).unwrap();
        std::fs::write(root.join("large.txt"), vec![b'L'; MAX_TEXT_BYTES as usize + 1]).unwrap();
        root
    }

    #[test]
    fn lists_and_reads_real_workspace_files() {
        let root = scratch("list-read");
        let listed = list_entries(&root, "");
        let entries = listed["entries"].as_array().unwrap();
        let names: Vec<(&str, &str)> = entries
            .iter()
            .map(|entry| (entry["path"].as_str().unwrap(), entry["kind"].as_str().unwrap()))
            .collect();
        assert!(names.contains(&("readme.txt", "file")));
        assert!(names.contains(&("src", "directory")));
        let nested = list_entries(&root, "src");
        assert_eq!(nested["entries"][0]["path"], "src/main.rs");
        let read = read_file(&root, "readme.txt");
        assert_eq!(read["contents"], "hello world\nsecond line\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_traversal_absolute_missing_binary_and_large_paths() {
        let root = scratch("errors");
        assert_eq!(read_file(&root, "../outside.txt")["failure"], "workspace_path_outside_root");
        assert_eq!(
            read_file(&root, "src/../../outside.txt")["failure"],
            "workspace_path_outside_root"
        );
        assert_eq!(
            read_file(&root, "C:/Windows/win.ini")["failure"],
            "workspace_path_outside_root"
        );
        assert_eq!(read_file(&root, "missing.txt")["failure"], "operation_failed");
        assert_eq!(read_file(&root, "binary.bin")["failure"], "binary_file_text");
        assert_eq!(read_file(&root, "large.txt")["failure"], "file_too_large");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn revision_matches_t3_utf16_length_and_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            revision("abc"),
            "3:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(revision("a😀").starts_with("3:"));
    }

    #[test]
    fn writes_real_files_with_revision_checks_and_containment() {
        let root = scratch("write");
        let read = read_file(&root, "readme.txt");
        assert_eq!(read["readOnly"], false);
        let rev = read["revision"].as_str().unwrap().to_string();
        let saved =
            write_file(&root, "readme.txt", "changed line\nsecond line\n", Some(&[rev.clone()]));
        assert_eq!(saved["ok"], true);
        assert_eq!(
            std::fs::read_to_string(root.join("readme.txt")).unwrap(),
            "changed line\nsecond line\n"
        );
        let stale = write_file(&root, "readme.txt", "stale", Some(&[rev]));
        assert_eq!(stale["failure"], "changed_on_disk");
        assert_eq!(
            std::fs::read_to_string(root.join("readme.txt")).unwrap(),
            "changed line\nsecond line\n"
        );
        let nested = write_file(&root, "new/dir/file.txt", "created\n", None);
        assert_eq!(nested["ok"], true);
        assert_eq!(nested["created"], true);
        assert_eq!(std::fs::read_to_string(root.join("new/dir/file.txt")).unwrap(), "created\n");
        assert_eq!(
            write_file(&root, "../escape.txt", "no", None)["failure"],
            "workspace_path_outside_root"
        );
        assert_eq!(
            write_file(&root, "C:/Windows/evil.txt", "no", None)["failure"],
            "workspace_path_outside_root"
        );
        let large = "x".repeat(MAX_TEXT_BYTES as usize + 1);
        assert_eq!(write_file(&root, "readme.txt", &large, None)["failure"], "file_too_large");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_junction_escape_on_write() {
        let root = scratch("junction");
        let outside = scratch("junction-outside");
        let link = root.join("link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .is_ok_and(|output| output.status.success());
        if !made {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&outside);
            return;
        }
        let refused = write_file(&root, "link/evil.txt", "no", None);
        assert_eq!(refused["failure"], "resolved_path_outside_root");
        assert!(!outside.join("evil.txt").exists());
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
