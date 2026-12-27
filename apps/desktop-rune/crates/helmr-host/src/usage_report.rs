//! Real usage aggregation over the isolated OmO session transcripts the host already owns:
//! `<state_dir>/sessions/<thread>/*.jsonl`. Only assistant messages that carry a `usage` object
//! are counted; tokens and cost are the real values OmO recorded. Rate limits and quotas are not
//! fabricated here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const CONTRACT: u32 = 6;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

fn number(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m, d)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Milliseconds since the Unix epoch as UTC calendar parts.
fn utc_parts(ms: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let days = ms.div_euclid(DAY_MS);
    let rem = ms.rem_euclid(DAY_MS);
    let (year, month, day) = civil_from_days(days);
    (year, month, day, rem / HOUR_MS, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}

fn iso(ms: i64) -> String {
    let (year, month, day, hour, minute, second, milli) = utc_parts(ms);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Parses the ISO-8601 timestamps session transcripts write (`...T07:56:58.731Z`, with an optional
/// numeric offset) into epoch milliseconds.
fn parse_iso_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |start: usize, end: usize| -> Option<i64> { text.get(start..end)?.parse().ok() };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let mut rest = &text[19..];
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction.chars().take_while(char::is_ascii_digit).collect();
        rest = &fraction[digits.len()..];
        let padded = format!("{digits:0<3}");
        millis = padded.get(0..3)?.parse().ok()?;
    }
    let offset_minutes =
        if let Some(zone) = rest.strip_prefix('Z').or_else(|| rest.strip_prefix('z')) {
            let _ = zone;
            0
        } else if let Some(zone) = rest.strip_prefix('+').or_else(|| rest.strip_prefix('-')) {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            let (oh, om) = zone.split_once(':').unwrap_or((zone, "0"));
            let oh: i64 = oh.parse().ok()?;
            let om: i64 = om.parse().ok()?;
            sign * (oh * 60 + om)
        } else if rest.is_empty() {
            0
        } else {
            return None;
        };
    let days = days_from_civil(year, month, day);
    let ms = days * DAY_MS + hour * HOUR_MS + minute * 60_000 + second * 1000 + millis;
    Some(ms - offset_minutes * 60_000)
}

#[cfg(windows)]
fn local_day(ms: i64) -> String {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SystemTimeToTzSpecificLocalTime(
            time_zone: *const std::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
    }
    let (year, month, day, hour, minute, second, milli) = utc_parts(ms);
    let utc = SystemTime {
        year: year as u16,
        month: month as u16,
        day_of_week: 0,
        day: day as u16,
        hour: hour as u16,
        minute: minute as u16,
        second: second as u16,
        milliseconds: milli as u16,
    };
    let mut local = SystemTime::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) };
    if ok != 0 {
        format!("{:04}-{:02}-{:02}", local.year, local.month, local.day)
    } else {
        format!("{year:04}-{month:02}-{day:02}")
    }
}

#[cfg(not(windows))]
fn local_day(ms: i64) -> String {
    let (year, month, day, ..) = utc_parts(ms);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The T3 usage contract only names its nine provider enums. Map the real OmO provider ids onto
/// them; ambiguous multi-family providers fall back to the model family, then to `opencode`.
fn t3_provider(provider: &str, model: &str) -> &'static str {
    let provider = provider.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();
    let by_model = || -> &'static str {
        if model.contains("claude") {
            "claude"
        } else if model.contains("gpt")
            || model.contains("codex")
            || model.starts_with("o3")
            || model.starts_with("o4")
        {
            "codex"
        } else if model.contains("grok") {
            "grok"
        } else if model.contains("gemini") {
            "antigravity"
        } else {
            "opencode"
        }
    };
    match provider.as_str() {
        "" => by_model(),
        "opencode" | "opencode-go" | "opencode_zen" | "opencode-zen" => "opencode",
        "chatgpt-subscription" | "chatgpt" | "codex" | "openai" | "openai-codex" => "codex",
        "anthropic" | "claude" | "claude-code" => "claude",
        "xai" | "grok" => "grok",
        "cursor" => "cursor",
        "antigravity" => "antigravity",
        "pi" => "pi",
        "copilot" | "github-copilot" | "githubcopilot" => "githubCopilot",
        "muse" => "muse",
        // Command Code and other aggregators span several model families: follow the model.
        _ => by_model(),
    }
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 || out.len() >= 5000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else { continue };
        if metadata.is_dir() {
            collect_jsonl(&path, out, depth + 1);
        } else if metadata.is_file()
            && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
        {
            out.push(path);
        }
    }
}

#[derive(Default)]
struct Agg {
    day: String,
    hour: Option<String>,
    provider: &'static str,
    model: String,
    input: f64,
    cached: f64,
    cache_write: f64,
    output: f64,
    reasoning: f64,
    cost: f64,
    cat_input: f64,
    cat_cache_read: f64,
    cat_cache_write: f64,
    cat_output: f64,
    records: f64,
    unpriced_records: f64,
    unpriced_tokens: f64,
    priced_any: bool,
}

impl Agg {
    fn json(&self, source_path: &str) -> Value {
        let priced = self.records > 0.0 && self.unpriced_records == 0.0;
        let cost_source = if priced || self.priced_any {
            "modelPriced"
        } else if self.records > 0.0 {
            "unpriced"
        } else {
            "modelPriced"
        };
        let category = if self.priced_any {
            json!({
                "input": self.cat_input,
                "cacheRead": self.cat_cache_read,
                "cacheWrite": self.cat_cache_write,
                "output": self.cat_output,
            })
        } else {
            Value::Null
        };
        json!({
            "day": self.day,
            "hourStart": self.hour,
            "provider": self.provider,
            "model": self.model,
            "sourcePath": source_path,
            "totals": {
                "uncachedInputTokens": self.input,
                "cachedInputTokens": self.cached,
                "cacheCreationTokens": self.cache_write,
                "outputTokens": self.output,
                "reasoningTokens": self.reasoning,
            },
            "costUsd": self.cost,
            "t3CostUsd": 0.0,
            "cacheSavingsUsd": 0.0,
            // Savings against a list price are not known from the session records alone.
            "pricedCachedInputTokens": if self.cached > 0.0 { json!(0.0) } else { Value::Null },
            "categoryCostUsd": category,
            "fastCostUsd": Value::Null,
            "ultrafastCostUsd": Value::Null,
            "speedPremiumUsd": Value::Null,
            "costSource": cost_source,
            "records": self.records,
            "unpricedRecords": self.unpriced_records,
            "unpricedTokens": self.unpriced_tokens,
        })
    }
}

fn hash64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Aggregates the real OmO session transcript usage for the requested day or hour window.
pub fn summary(sessions_root: &Path, request: &Value) -> Value {
    let resolution = request.get("resolution").and_then(Value::as_str).unwrap_or("day");
    let hourly = resolution == "hour";
    let since_day = request.get("sinceDay").and_then(Value::as_str);
    let until_day = request.get("untilDay").and_then(Value::as_str);
    let since_time =
        request.get("sinceTime").and_then(Value::as_str).and_then(parse_iso_ms).filter(|_| hourly);
    let until_time =
        request.get("untilTime").and_then(Value::as_str).and_then(parse_iso_ms).filter(|_| hourly);
    let source_path = sessions_root.to_string_lossy().replace('\\', "/");

    let mut files = Vec::new();
    collect_jsonl(sessions_root, &mut files, 0);

    let mut buckets: BTreeMap<String, Agg> = BTreeMap::new();
    let mut sessions: HashMap<&'static str, HashSet<String>> = HashMap::new();
    let mut unknown_malformed = 0u64;

    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        let file_key = file.to_string_lossy().to_string();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                unknown_malformed += 1;
                continue;
            };
            if value.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let Some(message) = value.get("message") else { continue };
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(usage) = message.get("usage").filter(|usage| usage.is_object()) else {
                continue;
            };
            let timestamp = message.get("timestamp").or_else(|| value.get("timestamp"));
            let Some(ts) = timestamp.and_then(|value| match value {
                Value::String(text) => parse_iso_ms(text),
                Value::Number(number) => {
                    number.as_i64().or_else(|| number.as_f64().map(|n| n as i64))
                }
                _ => None,
            }) else {
                unknown_malformed += 1;
                continue;
            };
            let model = message
                .get("model")
                .or_else(|| value.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .trim()
                .to_string();
            let provider = message
                .get("provider")
                .or_else(|| value.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider = t3_provider(provider, &model);
            let day = local_day(ts);
            let hour = if hourly {
                let (Some(since), Some(until)) = (since_time, until_time) else { continue };
                if ts < since || ts >= until {
                    continue;
                }
                Some(iso(since + (ts - since).div_euclid(HOUR_MS) * HOUR_MS))
            } else {
                if since_day.is_some_and(|since| day.as_str() < since) {
                    continue;
                }
                if until_day.is_some_and(|until| day.as_str() > until) {
                    continue;
                }
                None
            };

            let input = number(usage.get("input"));
            let output = number(usage.get("output"));
            let cached = number(usage.get("cacheRead"));
            let cache_write = number(usage.get("cacheWrite"));
            let reasoning = number(usage.get("reasoning"));
            let cost_object = usage.get("cost").filter(|cost| cost.is_object());
            let priced = cost_object.is_some();
            let cat_input = number(cost_object.and_then(|cost| cost.get("input")));
            let cat_output = number(cost_object.and_then(|cost| cost.get("output")));
            let cat_cache_read = number(cost_object.and_then(|cost| cost.get("cacheRead")));
            let cat_cache_write = number(cost_object.and_then(|cost| cost.get("cacheWrite")));
            let cost = cost_object
                .and_then(|cost| cost.get("total"))
                .and_then(Value::as_f64)
                .unwrap_or(cat_input + cat_output + cat_cache_read + cat_cache_write);

            let key = format!("{}|{}|{}|{}", day, hour.as_deref().unwrap_or(""), provider, model);
            let agg = buckets.entry(key).or_insert_with(|| Agg {
                day: day.clone(),
                hour: hour.clone(),
                provider,
                model: model.clone(),
                ..Agg::default()
            });
            agg.input += input;
            agg.cached += cached;
            agg.cache_write += cache_write;
            agg.output += output;
            agg.reasoning += reasoning;
            agg.records += 1.0;
            agg.cat_input += cat_input;
            agg.cat_output += cat_output;
            agg.cat_cache_read += cat_cache_read;
            agg.cat_cache_write += cat_cache_write;
            if priced {
                agg.cost += cost;
                agg.priced_any = true;
            } else {
                agg.unpriced_records += 1.0;
                agg.unpriced_tokens += input + cached + cache_write + output;
            }
            sessions.entry(provider).or_default().insert(file_key.clone());
        }
    }

    let mut provider_list: Vec<&'static str> = sessions.keys().copied().collect();
    provider_list.sort_unstable();
    let first_provider = provider_list.first().copied();
    let mut bucket_values = Vec::with_capacity(buckets.len());
    for agg in buckets.values() {
        bucket_values.push(agg.json(&source_path));
    }
    let sources: Vec<Value> = provider_list
        .iter()
        .map(|provider| {
            let count = sessions.get(provider).map_or(0, HashSet::len);
            let bad = if Some(*provider) == first_provider { unknown_malformed } else { 0 };
            json!({
                "fingerprint": {
                    "hostId": "helmr-host",
                    "provider": provider,
                    "resolvedHomePath": source_path,
                    "volumeId": "local",
                    "physicalSourceId": Value::Null,
                },
                "status": "ok",
                "malformedRecords": bad,
                "distinctSessions": count,
                "message": Value::Null,
                "refreshing": false,
            })
        })
        .collect();

    let mut hasher_input = serde_json::to_vec(&bucket_values).unwrap_or_default();
    hasher_input.extend(serde_json::to_vec(&sources).unwrap_or_default());
    let revision = format!("{:016x}", hash64(&hasher_input));

    json!({
        "type": "usage_summary",
        "contractVersion": CONTRACT,
        "readAt": iso(now_ms()),
        "buckets": bucket_values,
        "sources": sources,
        "modelFilter": request.get("modelFilter").cloned().unwrap_or(Value::Null),
        "accessRequests": [],
        "revision": revision,
        "notModified": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(dir: &Path, name: &str, lines: &[Value]) {
        let session_dir = dir.join("sessions").join(name);
        std::fs::create_dir_all(&session_dir).unwrap();
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(session_dir.join(format!("{name}.jsonl")), body).unwrap();
    }

    fn real_sample() -> Value {
        json!({
            "type": "message",
            "id": "a1",
            "parentId": null,
            "timestamp": "2026-12-26T22:56:58.731Z",
            "message": {
                "role": "assistant",
                "provider": "opencode-go",
                "model": "deepseek-v4.1-flash",
                "usage": {
                    "input": 7477, "output": 50, "cacheRead": 2048, "cacheWrite": 0,
                    "reasoning": 39, "totalTokens": 9575,
                    "cost": {"input": 0.00112155, "output": 0.00003, "cacheRead": 0.000006144, "cacheWrite": 0, "total": 0.001157694}
                }
            }
        })
    }

    #[test]
    fn aggregates_real_omo_usage_records_without_fabricating_limits() {
        let base = std::env::temp_dir().join(format!(
            "helmr-usage-report-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let sessions = base.join("sessions");
        write_session(
            &base,
            "thread-a",
            &[
                json!({"type": "session", "id": "s1"}),
                real_sample(),
                json!({"type": "message", "timestamp": "2026-12-26T22:57:00.000Z", "message": {"role": "user", "text": "hi"}}),
            ],
        );
        let mut unpriced = real_sample();
        unpriced["id"] = json!("a2");
        unpriced["message"]["model"] = json!("glm-5.3-flash");
        unpriced["message"].as_object_mut().unwrap().remove("usage");
        unpriced["message"]["usage"] = json!({"input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0, "reasoning": 0, "totalTokens": 110});
        write_session(&base, "thread-b", &[json!({"type": "session"}), unpriced]);
        std::fs::write(sessions.join("thread-b").join("garbage.jsonl"), "not json\n").unwrap();

        let request = json!({
            "sinceDay": "2026-12-20",
            "untilDay": "2026-12-31",
            "resolution": "day",
        });
        let day = summary(&sessions, &request);
        assert_eq!(day["contractVersion"], 6);
        let buckets = day["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 2);
        let first = buckets.iter().find(|b| b["model"] == "deepseek-v4.1-flash").unwrap();
        assert_eq!(first["provider"], "opencode");
        assert_eq!(first["totals"]["uncachedInputTokens"], 7477.0);
        assert_eq!(first["totals"]["cachedInputTokens"], 2048.0);
        assert_eq!(first["totals"]["outputTokens"], 50.0);
        assert_eq!(first["totals"]["reasoningTokens"], 39.0);
        assert_eq!(first["records"], 1.0);
        assert_eq!(first["costSource"], "modelPriced");
        assert!((first["costUsd"].as_f64().unwrap() - 0.001157694).abs() < 1e-12);
        assert!(
            (first["categoryCostUsd"]["cacheRead"].as_f64().unwrap() - 0.000006144).abs() < 1e-12
        );
        let second = buckets.iter().find(|b| b["model"] == "glm-5.3-flash").unwrap();
        assert_eq!(second["costSource"], "unpriced");
        assert_eq!(second["unpricedRecords"], 1.0);
        assert_eq!(second["unpricedTokens"], 110.0);
        assert_eq!(second["costUsd"], 0.0);
        let sources = day["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1, "one mapped provider source");
        assert_eq!(sources[0]["fingerprint"]["provider"], "opencode");
        assert_eq!(sources[0]["distinctSessions"], 2);
        assert_eq!(sources[0]["status"], "ok");
        assert!(day["buckets"][0]["day"].as_str().unwrap().len() == 10);
        assert!(day.get("limits").is_none(), "no fabricated rate limits");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn numeric_message_timestamps_from_real_omo_files_are_aggregated() {
        let base = std::env::temp_dir().join(format!(
            "helmr-usage-numeric-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let sessions = base.join("sessions");
        let mut sample = real_sample();
        sample.as_object_mut().unwrap().remove("timestamp");
        sample["message"]["timestamp"] = json!(1_798_325_818_731i64);
        write_session(&base, "thread-real", &[sample]);
        let day = summary(
            &sessions,
            &json!({"sinceDay": "2026-12-20", "untilDay": "2026-12-31", "resolution": "day"}),
        );
        let buckets = day["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["provider"], "opencode");
        assert_eq!(buckets[0]["totals"]["uncachedInputTokens"], 7477.0);
        assert_eq!(buckets[0]["records"], 1.0);
        assert_eq!(day["sources"][0]["distinctSessions"], 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hour_windows_follow_the_requested_span_and_provider_mapping() {
        let base = std::env::temp_dir().join(format!(
            "helmr-usage-hour-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let sessions = base.join("sessions");
        write_session(&base, "t", &[real_sample()]);
        let since = "2026-12-26T22:30:00.000Z";
        let until = "2026-12-26T23:30:00.000Z";
        let hourly = summary(
            &sessions,
            &json!({"resolution": "hour", "sinceTime": since, "untilTime": until}),
        );
        let buckets = hourly["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        // Bucketed from the window's start minute, the same instants the Usage chart asks for.
        assert_eq!(buckets[0]["hourStart"], "2026-12-26T22:30:00.000Z");
        let outside = summary(
            &sessions,
            &json!({"resolution": "hour", "sinceTime": "2026-12-26T23:30:00.000Z", "untilTime": "2026-12-27T00:30:00.000Z"}),
        );
        assert!(outside["buckets"].as_array().unwrap().is_empty());
        assert_eq!(t3_provider("opencode-go", "deepseek-v4.1-flash"), "opencode");
        assert_eq!(t3_provider("commandcode", "claude-opus-5-5"), "claude");
        assert_eq!(t3_provider("chatgpt-subscription", "gpt-5.5"), "codex");
        assert_eq!(parse_iso_ms("2026-12-26T22:56:58.731Z"), Some(1_798_325_818_731));
        let _ = std::fs::remove_dir_all(&base);
    }
}
