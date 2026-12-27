//! A legacy writer races the client over the same isolated files. A third
//! reader validates each observed intermediate state, including during trim.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use opencode_local::{jsonl, pins};
use serde_json::{Value, json};

use crate::support::{Job, Peer};

const WRITES: usize = 20;
const PINS: &str = "session.json";
const HISTORY: &str = "prompt-history.jsonl";
const STASH: &str = "prompt-stash.jsonl";
const FREQUENCY: &str = "frecency.jsonl";

fn document(file: &Path) -> Value {
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

/// The peer replaces its startup pin list without locking and appends one
/// record at a time to journals. It does not use the client's file APIs.
pub(super) fn write_peer(dir: &Path, name: &str, prefix: &str, count: usize) {
    let file = dir.join(name);
    let mut pins: Vec<String> = if name == PINS && file.exists() {
        serde_json::from_value(document(&file)["pinned"].clone()).unwrap()
    } else {
        Vec::new()
    };
    for n in 0..count {
        let label = format!("{prefix}-{n}");
        let now = opencode_util::time::now_ms();
        if name == PINS {
            pins.push(label);
            let staged = dir.join("peer.session.tmp");
            fs::write(&staged, json!({"pinned": pins}).to_string()).unwrap();
            opencode_util::busy::rename(&staged, &file).unwrap();
        } else {
            let prompt = json!({"text": label, "pasted": []});
            let record = match name {
                HISTORY => prompt,
                STASH => json!({"prompt": prompt, "timestamp": now}),
                FREQUENCY => json!({"path": format!("/w/{label}"), "frequency": 1, "lastOpen": now}),
                _ => panic!("unexpected state file"),
            };
            let line = format!("{record}\n");
            fs::OpenOptions::new().create(true).append(true).open(&file).unwrap().write_all(line.as_bytes()).unwrap();
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn writer(dir: &Path, file: &str, prefix: &str, count: usize) -> Peer {
    let mut peer = Peer::start(dir, Job::Shared { file: file.into(), prefix: prefix.into(), count });
    peer.go();
    peer
}

fn records(text: &str) -> Vec<Value> {
    assert!(text.is_empty() || text.ends_with('\n'), "partial line");
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn rows(dir: &Path, file: &str) -> Vec<Value> {
    records(&fs::read_to_string(dir.join(file)).unwrap())
}

/// Close the channel even on a panic so the reader never outlives the race.
fn watch(dir: &Path, file: &str, minimum: usize, write: impl FnOnce()) {
    let path = dir.join(file);
    if !path.exists() {
        fs::write(&path, if file == PINS { r#"{"pinned":[]}"# } else { "" }).unwrap();
    }
    thread::scope(|scope| {
        let (done, stop) = mpsc::channel::<()>();
        let reader = scope.spawn(move || {
            let mut reads = 0;
            loop {
                match fs::read_to_string(&path) {
                    Ok(text) => {
                        if file == PINS {
                            let value: Value = serde_json::from_str(&text).unwrap();
                            assert!(value["pinned"].as_array().unwrap().iter().all(Value::is_string));
                        } else {
                            assert!(records(&text).len() >= minimum);
                        }
                        reads += 1;
                    }
                    Err(error) => panic!("reading {file}: {error}"),
                }
                if !matches!(stop.recv_timeout(Duration::from_micros(200)), Err(mpsc::RecvTimeoutError::Timeout)) {
                    return reads;
                }
            }
        });
        write();
        drop(done);
        assert!(reader.join().unwrap() > 0);
    });
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().ends_with(".tmp"), "leftover {name:?}");
    }
}

/// A stale whole-list save can supersede a racing edit. Once the peer stops,
/// the next pin must preserve its whole list, including the newest entry.
#[test]
fn session_json_under_contention() {
    let root = opencode_util::temp::tempdir().unwrap();
    let dir = root.path();
    watch(dir, PINS, 0, || {
        let peer = writer(dir, PINS, "peer", WRITES);
        for i in 0..WRITES {
            let pin = format!("local-{i}");
            assert_eq!(pins::set(dir, &pin, true).unwrap().last(), Some(&pin));
            thread::sleep(Duration::from_millis(1));
        }
        peer.finish();
    });
    let mut kept = pins::load(dir);
    for (i, pin) in kept.iter().filter(|pin| pin.starts_with("peer-")).enumerate() {
        assert_eq!(pin, &format!("peer-{i}"));
    }
    writer(dir, PINS, "late", 1).finish();
    kept.push("late-0".into());
    assert_eq!(document(&dir.join(PINS))["pinned"], json!(kept));
    let written = pins::set(dir, "local-last", true).unwrap();
    kept.push("local-last".into());
    assert_eq!(written, kept);
    assert_eq!(fs::read_to_string(dir.join(PINS)).unwrap(), json!({ "pinned": kept }).to_string());
}

#[test]
fn prompt_history_under_contention() {
    let root = opencode_util::temp::tempdir().unwrap();
    let dir = root.path();
    for (round, minimum) in [("a", 0), ("b", 50)] {
        let file = dir.join(HISTORY);
        if minimum != 0 {
            let full: String = (0..minimum).map(|n| format!("{{\"text\":\"old-{n}\",\"pasted\":[]}}\n")).collect();
            fs::write(&file, full).unwrap();
        }
        watch(dir, HISTORY, minimum, || {
            let peer = writer(dir, HISTORY, &format!("{round}-peer"), WRITES);
            for n in 0..WRITES {
                let entry = json!({ "text": format!("{round}-local-{n}"), "pasted": [] });
                jsonl::save_history(dir, &entry).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
            peer.finish();
        });
        let all = rows(dir, HISTORY);
        assert_eq!(all.len(), minimum + 2 * WRITES);
        let newest = &all[all.len().saturating_sub(50)..];
        let seen: HashSet<_> = newest.iter().map(|entry| entry["text"].as_str().unwrap()).collect();
        for side in ["local", "peer"] {
            for n in 0..WRITES {
                assert!(seen.contains(format!("{round}-{side}-{n}").as_str()));
            }
        }
        assert!(jsonl::History::load(dir).entries().iter().map(std::sync::Arc::as_ref).eq(newest));
        assert_eq!(rows(dir, HISTORY).as_slice(), newest);
    }
}

#[test]
fn frecency_at_the_limit_under_contention() {
    let root = opencode_util::temp::tempdir().unwrap();
    let dir = root.path();
    let full: String =
        (0..1000).map(|n| format!("{{\"path\":\"/w/old-{n}\",\"frequency\":1,\"lastOpen\":{n}}}\n")).collect();
    fs::write(dir.join(FREQUENCY), full).unwrap();
    let mut local = jsonl::Frecency::load(dir, Path::new("/w"));
    watch(dir, FREQUENCY, 1000, || {
        let peer = writer(dir, FREQUENCY, "peer", WRITES);
        for n in 0..WRITES {
            local.update(&format!("local-{n}"), opencode_util::time::now_ms());
            thread::sleep(Duration::from_millis(1));
        }
        peer.finish();
        local.update("peer-0", opencode_util::time::now_ms());
    });
    // Keep the last line per path, then the newest thousand distinct paths.
    let all = rows(dir, FREQUENCY);
    assert_eq!(all.len(), 1000 + 2 * WRITES + 1);
    let mut latest = BTreeMap::new();
    for row in all {
        let path = row["path"].as_str().unwrap().to_owned();
        latest.insert(path, (row["lastOpen"].as_f64().unwrap(), row["frequency"].as_f64().unwrap() as i64));
    }
    let mut latest: Vec<_> = latest.into_iter().collect();
    latest.sort_by(|(_, (a, _)), (_, (b, _))| b.total_cmp(a));
    let expected: BTreeMap<_, _> = latest.into_iter().take(1000).map(|(path, (_, n))| (path, n)).collect();
    for side in ["peer", "local"] {
        for n in 0..WRITES {
            assert!(expected.contains_key(&format!("/w/{side}-{n}")));
        }
    }
    assert_eq!(expected["/w/peer-0"], 2);
    let loaded = jsonl::Frecency::load(dir, Path::new("/w"));
    let actual: BTreeMap<_, _> =
        loaded.data().iter().map(|(path, visit)| (path.clone(), visit.frequency as i64)).collect();
    assert_eq!(actual, expected);
    assert_eq!(rows(dir, FREQUENCY).len(), 1000);
}

#[test]
fn prompt_stash_under_contention() {
    let root = opencode_util::temp::tempdir().unwrap();
    let dir = root.path();
    let mut stash = jsonl::Stash::load(dir);
    watch(dir, STASH, 0, || {
        let peer = writer(dir, STASH, "peer", WRITES);
        for n in 0..WRITES {
            let prompt = json!({ "text": format!("local-{n}"), "pasted": [] });
            stash.push(prompt, opencode_util::time::now_ms());
            thread::sleep(Duration::from_millis(1));
        }
        peer.finish();
        // Only pop once the unlocked appender has closed its last file.
        for _ in 0..WRITES / 2 {
            stash.pop();
        }
    });
    let kept = rows(dir, STASH);
    let texts: HashSet<_> = kept.iter().map(|row| row["prompt"]["text"].as_str().unwrap()).collect();
    assert_eq!(texts.len(), WRITES + WRITES / 2);
    for i in 0..WRITES {
        assert!(texts.contains(format!("peer-{i}").as_str()));
        assert_eq!(texts.contains(format!("local-{i}").as_str()), i < WRITES / 2);
    }
    assert_eq!(jsonl::Stash::load(dir).list(), kept.as_slice());
}
