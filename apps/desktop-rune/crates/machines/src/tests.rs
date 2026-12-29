use serde::Deserialize;
use serde_json::{Value, json};

use crate::add::is_target;
use crate::health::{Health, Kind, Level, Reason, Silence, SilenceKind, judge};
use crate::live::grants;
use crate::model::*;
use crate::state::*;
use crate::words::plain_reason;

fn event(value: Value) -> MachinesEvent {
    MachinesEvent::deserialize(value).expect("a machines event")
}

fn card(id: &str, kind: &str, hostname: &str, status: &str) -> Value {
    json!({ "id": id, "kind": kind, "label": hostname, "hostname": hostname, "status": status })
}

fn cards(cards: Vec<Value>) -> Option<Cards> {
    let mut state = None;
    apply(&mut state, event(json!({ "type": "cards", "cards": cards })));
    state
}

fn source(id: &str, label: &str, machines: Option<Cards>) -> Source {
    Source {
        environment: id.into(),
        label: label.into(),
        connected: true,
        stale: false,
        machines,
        linked: Vec::new(),
    }
}

fn sample(at: i64, cpu: f64, free_gib: u64) -> MachinesEvent {
    let gib = 1u64 << 30;
    event(json!({ "type": "sample", "id": "local", "pressure": {}, "latencyMs": 4,
        "snapshot": { "sampledAt": at, "cpu": { "count": 8, "utilization": cpu },
            "memory": { "totalBytes": 16 * gib, "availableBytes": 8 * gib },
            "disks": [{ "mount": "/", "freeBytes": free_gib * gib, "totalBytes": 500 * gib,
                "isT3Storage": true }] },
        "point": { "sampledAt": at, "cpuUtilization": cpu, "memoryUsedBytes": 8 * gib } }))
}

#[test]
fn events_before_the_first_list_are_dropped_and_later_ones_fold_in() {
    let mut state = None;
    apply(&mut state, sample(1, 0.1, 100));
    assert!(state.is_none());

    let mut state = cards(vec![card("local", "local", "one", "online")]);
    apply(&mut state, sample(0, 0.1, 100));
    apply(&mut state, sample(HOUR, 0.2, 100));
    let known = state.as_ref().unwrap();
    assert_eq!(known.cards[0].latency_ms, Some(4));
    // A reading exactly an hour old has left the last hour.
    assert_eq!(known.history["local"].iter().map(|it| it.sampled_at).collect::<Vec<_>>(), [HOUR]);

    apply(&mut state, event(json!({ "type": "removed", "id": "local" })));
    let known = state.unwrap();
    assert!(known.cards.is_empty() && known.history.is_empty());
}

#[test]
fn a_machine_reached_two_ways_shows_once() {
    let own = cards(vec![
        card("local", "local", "Alpha.local", "online"),
        card("ssh-1", "ssh", "beta", "offline"),
        card("ssh-2", "ssh", "gamma", "offline"),
    ]);
    let mut first = source("a", "Alpha", own);
    first.linked.push(Linked {
        environment: "b".into(),
        label: "Beta".into(),
        machines: cards(vec![
            card("local", "local", "beta", "online"),
            card("ssh-9", "ssh", "gamma", "online"),
        ]),
        error: None,
    });
    let entries = merge(&[first.clone()]);
    let keys: Vec<_> = entries.iter().map(|entry| entry.key.as_str()).collect();
    // The SSH card of beta gives way to its own server, and of gamma's two the online one stays.
    assert_eq!(keys, ["environment:a", "environment:b", "ssh:b:ssh-9"]);
    assert_eq!(entries[1].via.as_deref(), Some("Alpha"));

    let direct = source("b", "Beta", cards(vec![card("local", "local", "beta", "online")]));
    let entries = merge(&[first, direct]);
    assert_eq!(entries[1].via, None);
}

fn entry(state: &Option<Cards>) -> Entry {
    merge(&[source("a", "Alpha", state.clone())]).remove(0)
}

#[test]
fn a_problem_starts_and_ends_at_different_readings() {
    let mut state = cards(vec![card("local", "local", "alpha", "online")]);
    let mut previous: Option<Health> = None;
    let mut read = |at: i64, cpu: f64, free: u64| {
        apply(&mut state, sample(at, cpu, free));
        let health = judge(&entry(&state), previous.as_ref(), None);
        previous = Some(health.clone());
        health
    };
    // A single high reading is no problem until it lasted a minute.
    assert_eq!(read(1_000, 0.95, 100).level, Level::Good);
    assert_eq!(read(31_000, 0.95, 100).level, Level::Good);
    assert!(read(61_000, 0.95, 100).severity(&[Kind::Cpu]).is_some());
    assert!(read(76_000, 0.85, 100).severity(&[Kind::Cpu]).is_some());
    assert_eq!(read(91_000, 0.7, 100).level, Level::Good);

    assert_eq!(read(106_000, 0.1, 4).level, Level::Critical);
    assert_eq!(read(121_000, 0.1, 6).level, Level::Critical);
    assert_eq!(read(136_000, 0.1, 24).level, Level::Warning);
    assert_eq!(read(151_000, 0.1, 26).level, Level::Good);
}

#[test]
fn a_machine_that_is_gone_stays_offline_while_the_server_retries() {
    let mut offline = card("ssh-1", "ssh", "beta", "offline");
    offline["error"] = json!("connect: Connection refused");
    let ssh = |card: Value| merge(&[source("a", "Alpha", cards(vec![card]))]).remove(1);
    let gone = judge(&ssh(offline), None, None);
    assert_eq!(gone.level, Level::Offline);
    let retrying = ssh(card("ssh-1", "ssh", "beta", "connecting"));
    assert_eq!(judge(&retrying, Some(&gone), None), gone);
    let first = judge(&retrying, None, None);
    assert_eq!(first.silence.map(|it| it.kind), Some(SilenceKind::Connecting));
}

#[test]
fn a_lan_paired_device_stays_distinct_with_its_connection_state() {
    let mut lan = card("lan-dev-1", "lan", "LAPTOP", "connecting");
    lan["connectionState"] = json!("reconnecting");
    lan["lastSeenMs"] = json!(1_700_000_000_000_i64);
    lan["address"] = json!("192.168.1.20:51234");
    lan["snapshot"] = json!({
        "sampledAt": 1, "cpu": {"count": 8, "utilization": 0.25},
        "memory": {"totalBytes": 100, "availableBytes": 60},
        "disks": [{"mount": "C:\\", "freeBytes": 40, "totalBytes": 100, "isT3Storage": true}]
    });
    let entries = merge(&[source(
        "a",
        "This PC",
        cards(vec![card("local", "local", "LAPTOP", "online"), lan]),
    )]);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].key, "environment:a");
    assert_eq!(entries[1].key, "lan:a:lan-dev-1");
    let paired = entries[1].card.as_ref().unwrap();
    assert_eq!(paired.kind, CardKind::Lan);
    assert_eq!(paired.connection_state.as_deref(), Some("reconnecting"));
    assert_eq!(paired.last_seen_ms, Some(1_700_000_000_000_i64));
    assert_eq!(paired.address.as_deref(), Some("192.168.1.20:51234"));
    assert_eq!(entries[1].snapshot(), None);
}

#[test]
fn permissions_come_from_the_scopes_a_session_has() {
    let parent = Some("orchestration:operate");
    let older = json!({ "authenticated": true, "auth": {}, "scopes": ["orchestration:operate"] });
    assert!(grants(&older, "settings:write", parent));
    let current = json!({ "authenticated": true, "auth": { "serverUpdateScope": "x" },
        "scopes": ["orchestration:operate"] });
    assert!(!grants(&current, "settings:write", parent));
    assert!(grants(&current, "orchestration:operate", None));
    let narrowed = json!({ "authenticated": true, "permissions": [],
        "scopes": ["orchestration:operate"] });
    assert!(!grants(&narrowed, "orchestration:operate", None));
}

#[test]
fn ssh_targets_and_reasons() {
    assert!(is_target("dev@host") && is_target("nas"));
    assert!(!is_target("") && !is_target("-oProxyCommand=x") && !is_target("a b"));
    assert_eq!(
        plain_reason("ssh: connect to host x port 22: Connection refused"),
        Some("Refused the SSH connection")
    );
    assert_eq!(plain_reason("something new"), None);
}

#[test]
fn hc_retry_errors_read_as_a_short_card_status_and_keep_the_raw_cause_for_details() {
    let raw = "cannot reach <target redacted>: doriface-host connect: desktop-4uklfuj is offline (4404 ×155); next try in 226 s";
    assert_eq!(crate::words::retry_wait(raw), Some(226));
    assert_eq!(crate::words::retry_words(226), "3m");
    assert_eq!(crate::words::retry_words(45), "45s");
    assert_eq!(crate::words::retry_words(7200), "2h");
    assert_eq!(crate::words::retry_wait("offline without a retry hint"), None);
    assert_eq!(crate::words::retry_wait("next try in soon"), None);
    let mut app = t3_core::App::default();
    t3_prefs::register_in(&mut app, std::path::Path::new("/nonexistent/t3-machines-test"));
    let silence = Silence { kind: SilenceKind::Offline, reason: Some(Reason::Error(raw.into())) };
    assert_eq!(crate::words::silence(&app, &silence), "Offline · retry in 3m");
    assert_eq!(crate::words::silence_detail(&silence).as_deref(), Some(raw));
    assert!(!crate::words::silence(&app, &silence).contains("target redacted"));
}
