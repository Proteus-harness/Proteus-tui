//! Fixed contracts for profile parsing, migration, edits and persistence.
//! All inputs are synthetic. The JSONC examples were evaluated with Microsoft's
//! jsonc-parser 3.3.1 (MIT), the version pinned in OpenCode v2.5.1 at d98c6c18.
//! Edits use two spaces and parsing allows trailing commas. The corpus contains
//! only input and output data. No reference implementation runs during a test.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use opencode_local::cli_config::{CliConfig, Decode, Info, Resolved};
use opencode_local::jsonc::{self, Segment};
use opencode_local::jsonl;
use opencode_local::lock::{self, Options};
use opencode_local::migrate::{self, V1};
use opencode_local::model_pref::{Model, ModelPreferences};
use opencode_local::storage::Storage;
use serde_json::{Value, json};

use crate::support::{Job, Peer, paths};

fn segments(path: &Value) -> Vec<Segment> {
    path.as_array()
        .unwrap()
        .iter()
        .map(|segment| match segment {
            Value::String(key) => Segment::Key(key.clone()),
            other => Segment::Index(other.as_u64().unwrap() as usize),
        })
        .collect()
}

#[test]
fn jsonc_edits_and_parse_preserve_exact_bytes_and_errors() {
    let fixtures: Value = serde_json::from_str(include_str!("fixtures/jsonc.json")).unwrap();
    let edits = fixtures["edits"].as_array().unwrap();
    let mut count = 0;
    for case in fixtures["cases"].as_array().unwrap() {
        let source = case["source"].as_str().unwrap();
        let expected = case["updated"].as_array().unwrap();
        assert_eq!(expected.len(), edits.len());
        for (op, result) in edits.iter().zip(expected) {
            let actual = jsonc::modify(source, &segments(&op["path"]), op.get("value")).map_err(|e| e.to_string());
            // null is a byte-for-byte no-op, not a missing expectation.
            let expected = match result {
                Value::Null => Ok(source.to_owned()),
                Value::String(text) => Ok(text.clone()),
                _ => Err(result["error"].as_str().unwrap().to_owned()),
            };
            assert_eq!(actual, expected, "source {source:?}, edit {op}");
            count += 1;
        }
        assert_eq!(jsonc::parse(source).unwrap_or(Value::Null), case["parsed"], "{source:?}");
        count += 1;
    }
    for source in fixtures["invalid"].as_array().unwrap() {
        assert!(jsonc::parse(source.as_str().unwrap()).is_none(), "{source}");
        count += 1;
    }
    // Parse the inputs as decimal strings so a fixture loader cannot round a
    // floating-point value on a fixed/scientific notation boundary.
    for pair in fixtures["numbers"].as_array().unwrap() {
        let input = pair[0].as_str().unwrap().parse::<f64>().unwrap();
        let expected = format!("{{\n  \"n\": {}\n}}", pair[1].as_str().unwrap());
        assert_eq!(jsonc::modify("{}", &["n".into()], Some(&json!(input))).unwrap(), expected, "{input}");
        count += 1;
    }
    let roots = [json!(1e300), json!(123456789012345680000.0), json!({"a": [1, {}], "b": "\u{1}"})];
    for (i, value) in roots.iter().enumerate() {
        assert_eq!(jsonc::modify("{}", &[], Some(value)).unwrap(), fixtures["roots"][i]);
        count += 1;
    }
    assert_eq!(count, 464);
}

#[test]
fn decode_and_resolve_profile_values() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/decode.json")).unwrap();
    assert_eq!(cases.len(), 46);
    let defaults = json!({
        "attention":{"notifications":false,"sound":false,"volume":0.4,"sound_pack":"opencode.default","sounds":{}},
        "leader":{"timeout":2000}, "mouse":true, "cursor":{"style":"block","blinking":true},
        "session":{"new_location":"launch","permissions":"prompt","tps":true},
        "tabs":{"mode":"auto","enabled":true,"scope":"cwd","layout":"auto","indicators":"status"}
    });
    let mut valid = 0;
    for case in cases {
        let input = &case["input"];
        if case["invalid"] == true {
            assert!(Info::decode(input).is_none(), "{input}");
            continue;
        }
        let decoded = case.get("decoded").unwrap_or(input);
        let info = Info::decode(input).unwrap_or_else(|| panic!("rejected {input}"));
        assert_eq!(jsonc::stringify(&info.to_value()), decoded.to_string(), "{input}");
        let resolved = Resolved::new(info.clone(), |_| None);
        assert_eq!(resolved.info, info, "resolving changed {input}");
        let mut expected = defaults.clone();
        if let Some(overrides) = case["resolved"].as_object() {
            for (key, value) in overrides {
                expected[key] = value.clone();
            }
        }
        let actual = json!({
            "attention":{
                "notifications":resolved.attention.notifications, "sound":resolved.attention.sound,
                "volume":jsonc::number(resolved.attention.volume),"sound_pack":resolved.attention.sound_pack,
                "sounds":resolved.attention.sounds,
            },
            "leader":{"timeout":resolved.leader_timeout.as_millis() as u64},
            "mouse":resolved.mouse,
            "cursor":{"style":resolved.cursor_style, "blinking":resolved.cursor_blinking},
            "session":{"new_location":resolved.new_location,"permissions":resolved.permissions,"tps":resolved.tps},
            "tabs":{
                "mode":resolved.tabs.mode,"enabled":resolved.tabs.enabled,"scope":resolved.tabs.scope,
                "layout":resolved.tabs.layout,"indicators":resolved.tabs.indicators,
            }
        });
        assert_eq!(actual, expected, "{input}");
        valid += 1;
    }
    assert_eq!(valid, 20);
}

fn roundtrip(value: &Value) {
    let actual = Info::decode(value).unwrap_or_else(|| panic!("rejected {value}")).to_value();
    assert_eq!(jsonc::stringify(&actual), value.to_string(), "{value}");
}

#[test]
fn every_persisted_profile_field_literal_and_keybind_is_kept() {
    let schema: Value = serde_json::from_str(include_str!("fixtures/schema.json")).unwrap();
    roundtrip(&schema["profile"]);
    // Isolate each field to show exactly which path failed.
    for (key, value) in schema["profile"].as_object().unwrap() {
        match value {
            Value::Object(fields) if key != "keybinds" => {
                for (name, field) in fields {
                    roundtrip(&json!({(key):{(name):field}}));
                }
            }
            _ => roundtrip(&json!({(key):value})),
        }
    }
    for (path, values) in schema["literals"].as_object().unwrap() {
        for value in values.as_array().unwrap() {
            roundtrip(&path.rsplit('.').fold(value.clone(), |inner, key| json!({(key):inner})));
        }
    }
    let bindings: Vec<String> = serde_json::from_str(include_str!("fixtures/keybinds.json")).unwrap();
    assert_eq!(bindings.len(), 253);
    for key in bindings {
        roundtrip(&json!({"keybinds":{(key):false}}));
    }
}

#[test]
fn migrate_v1_preserves_precedence_order_and_invalid_legacy_fallbacks() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/migration.json")).unwrap();
    assert_eq!(cases.len(), 13);
    for case in cases {
        let legacy = V1::decode(&case["legacy"]);
        let actual = migrate::migrate_v1(legacy.as_ref(), case["kv"].as_object().unwrap());
        assert_eq!(jsonc::stringify(&Value::Object(actual)), case["expected"].to_string(), "{case}");
    }
}

#[test]
fn jsonl_parsers_recover_whole_entries_in_file_order() {
    let mut history: String =
        (0..55).map(|i| format!("{{\"text\":\"p{i}\",\"pasted\":[],\"files\":[{{\"x\":{i}}}]}}\n")).collect();
    history.push_str("broken\n{\"text\":1,\"pasted\":[]}\n{\"text\":\"crlf\",\"pasted\":[]}\r\n\n\n");
    assert_eq!(jsonl::parse_history(&history), [json!({"text":"crlf","pasted":[]})]);

    let stash = r#"{"prompt":{"text":"a","pasted":[]},"timestamp":5,"extra":1}
{"prompt":{"text":"b"},"timestamp":6}
{"timestamp":"7","prompt":{"text":"c","pasted":[]}}
{"timestamp":8,"prompt":{"pasted":[],"text":"d"}}
"#;
    assert_eq!(
        jsonl::parse_stash(stash),
        [
            json!({"prompt":{"text":"a","pasted":[]},"timestamp":5}),
            json!({"prompt":{"pasted":[],"text":"d"},"timestamp":8}),
        ]
    );
    let frecency = r#"{"path":"/a","frequency":1,"lastOpen":10}
{"path":"/b","frequency":1,"lastOpen":30,"x":1}
{"path":"/a","frequency":2,"lastOpen":20}
nope
{"path":"/c","frequency":4,"lastOpen":20}
"#;
    assert_eq!(
        jsonl::parse_frecency(frecency),
        [
            json!({"path":"/b","frequency":1,"lastOpen":30,"x":1}),
            json!({"path":"/a","frequency":2,"lastOpen":20}),
            json!({"path":"/c","frequency":4,"lastOpen":20}),
        ]
    );
}

#[test]
fn large_frecency_preserves_entries_at_the_distinct_path_boundary() {
    use std::fmt::Write;

    let extra = "ёж".repeat(540);
    for distinct in [2047, 2048, 2049] {
        let mut text = String::new();
        for index in 0..distinct {
            let path = format!("/{index}");
            writeln!(
                text,
                "{}",
                json!({"path": path, "frequency": 1, "lastOpen": 42, "extra": extra})
            )
            .unwrap();
        }
        text.push_str("\n{\"path\":\"/0\",\"frequency\":2,\"lastOpen\":42,\"新\":[true,null]}\r\n");
        text.push_str(" {\"path\":\"/1\",\"frequency\":3,\"lastOpen\":42,\"broken\"\n");
        text.push_str("{\"path\":\"/3\",\"frequency\":4,\"lastOpen\":42,\"lastOpen\":42,\"tag\":\"tie\"}");
        assert!(text.len() >= 4 * 1024 * 1024);
        let actual = jsonl::parse_frecency(&text);
        assert_eq!(actual.len(), 1000);
        assert_eq!(actual[0], json!({"path":"/0","frequency":2,"lastOpen":42,"新":[true,null]}));
        assert_eq!(actual[1], json!({"path":"/1","frequency":1,"lastOpen":42,"extra":extra}));
        assert_eq!(actual[3], json!({"path":"/3","frequency":4,"lastOpen":42,"tag":"tie"}));
        assert!(actual.iter().enumerate().all(|(index, v)| v["path"] == format!("/{index}")));
    }
}

#[test]
fn flag_resolution_obeys_explicit_overrides_and_channel_restrictions() {
    use opencode_local::flag::Source::{Config, Default, Env};
    use opencode_local::generated::flags::FLAGS;

    let settings = [None, Some(true), Some(false)];
    for &key in FLAGS {
        let opt_in = matches!(key, "env_secrets" | "model_speeds" | "todo");
        // Fixed interpretations of the override strings, including whitespace,
        // collisions and the difference between a named flag and the wildcard.
        let wildcard = (!opt_in).then_some(true);
        let lists = [
            (None, None),
            (Some("all".to_owned()), wildcard),
            (Some("-all".to_owned()), None),
            (Some(key.to_owned()), Some(true)),
            (Some(format!("-{key}")), Some(false)),
            (Some(format!(" all , -{key} ")), Some(false)),
            (Some(format!("-{key},{key}")), Some(true)),
            (Some("todo,,rich_media".to_owned()), matches!(key, "todo" | "rich_media").then_some(true)),
        ];
        for channel in ["local", "dev", "latest", "beta", "oc-branch"] {
            let dev = matches!(channel, "local" | "dev");
            for (overrides, forced) in &lists {
                for own in settings {
                    for all in settings {
                        let mut values = indexmap::IndexMap::new();
                        if let Some(own) = own {
                            values.insert(key.to_owned(), own);
                        }
                        if let Some(all) = all {
                            values.insert("all_flags".to_owned(), all);
                        }
                        let expected = match (key, dev, *forced, own, all, opt_in) {
                            ("opencode_api", false, ..) => (false, Default),
                            (_, _, Some(on), ..) => (on, Env),
                            (_, _, _, Some(on), ..) => (on, Config),
                            (_, _, _, _, Some(true), false) => (true, Config),
                            _ => (dev && !opt_in, Default),
                        };
                        let state = opencode_local::flag::state(key, Some(&values), channel, overrides.as_deref());
                        assert_eq!(state, expected, "{key} {channel} {overrides:?} {values:?}");
                        assert_eq!(
                            state.1.as_str(),
                            match expected.1 {
                                Env => "env",
                                Config => "config",
                                Default => "default",
                            }
                        );
                    }
                }
            }
        }
    }
}

/// A malformed attachment discards its whole record. For the fixed six
/// batches, store only surviving row numbers and the two normalizations.
#[test]
fn history_files_preserve_origins_and_reject_malformed_records() {
    #[derive(serde::Deserialize)]
    struct Expected {
        kept: Vec<usize>,
        omit_files: Vec<usize>,
        unknown_server: Vec<(usize, usize)>,
    }
    let corpus: [Expected; 6] = serde_json::from_str(include_str!("fixtures/history.json")).unwrap();
    let uris = [json!("file:///a.mp4"), json!("FILE:///b"), json!("data:video/mp4;base64,AA"), json!(5), Value::Null];
    let paths = [Value::Null, json!(""), json!("/p"), json!(0), json!(1), json!(false), json!([])];
    let mentions = [Value::Null, json!({}), json!({"text":"@a"}), json!({"text":"a"}), json!("@"), json!({"text":3})];
    let servers = [Value::Null, json!(""), json!("http://127.0.0.1:4096")];
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for batch in corpus {
        let mut prompts: Vec<Value> = (0..40)
            .map(|line| {
                let files: Vec<Value> = (0..next(3))
                    .map(|_| {
                        let mut file = serde_json::Map::new();
                        for (key, pool) in [
                            ("uri", &uris[..]),
                            ("path", &paths[..]),
                            ("mention", &mentions[..]),
                            ("server", &servers[..]),
                        ] {
                            if next(3) > 0 {
                                file.insert(key.into(), pool[next(pool.len())].clone());
                            }
                        }
                        Value::Object(file)
                    })
                    .collect();
                let files = if next(8) == 0 { Value::Null } else { Value::Array(files) };
                json!({"text": format!("p{line}"), "pasted":[], "files": files})
            })
            .collect();
        let lines: String = prompts.iter().map(|prompt| format!("{prompt}\n")).collect();
        for row in batch.omit_files {
            assert_eq!(prompts[row].as_object_mut().unwrap().shift_remove("files"), Some(Value::Null));
        }
        for (row, file) in batch.unknown_server {
            prompts[row]["files"][file]["server"] = json!("");
        }
        let expected: Vec<_> = batch.kept.iter().map(|&row| prompts[row].clone()).collect();
        assert_eq!(jsonl::parse_history(&lines), expected);
    }
    let sample = json!({
        "text": "sample", "pasted": [], "files": [
            {"uri":"file:///project/a"}, {"uri":"file:///project/b","mention":{"text":"@b"}},
            {"uri":"file:///project/c","server":"workstation"}, {"uri":"file:///project/d","path":"/project/d"}
        ]
    });
    let mut expected = sample.clone();
    expected["files"][0]["server"] = json!("");
    assert_eq!(jsonl::parse_history(&sample.to_string()), [expected]);
}

fn update(draft: &mut Value, edits: &[Value]) {
    for edit in edits {
        let (last, parents) = edit[0].as_array().unwrap().split_last().unwrap();
        let parent = parents.iter().fold(&mut *draft, |node, key| {
            node.as_object_mut().unwrap().entry(key.as_str().unwrap()).or_insert_with(|| json!({}))
        });
        let map = parent.as_object_mut().unwrap();
        let key = last.as_str().unwrap();
        if edit[1].is_null() {
            map.shift_remove(key);
        } else {
            map.insert(key.to_owned(), edit[1].clone());
        }
    }
}

fn apply(config: &CliConfig, step: &Value, name: &str, index: usize) {
    let result = if step["get"] == true {
        config.get()
    } else {
        config.update_value(|draft| update(draft, step["update"].as_array().unwrap()))
    };
    if step["error"] == true {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to update CLI config: Invalid CLI config update",
            "{name} #{index}"
        );
    } else {
        assert_eq!(result.unwrap().to_value(), step["result"], "{name} #{index}");
    }
}

type Files = std::collections::BTreeMap<String, String>;

fn files_of(home: &Path) -> Files {
    let mut files = Files::new();
    let mut stack = vec![home.join("config"), home.join("state")];
    while let Some(dir) = stack.pop() {
        if !dir.exists() {
            continue;
        }
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().unwrap() != "locks" {
                    stack.push(path);
                }
            } else {
                let name = path.strip_prefix(home).unwrap().to_str().unwrap().replace('\\', "/");
                files.insert(name, fs::read_to_string(path).unwrap());
            }
        }
    }
    files
}

fn write(path: &Path, value: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}

#[test]
fn cli_config_files_match_each_saved_revision_and_survive_another_writer() {
    const CLI: &str = "config/opencode/cli.json";
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/profiles.json")).unwrap();
    let mut count = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let mut expected: Files = serde_json::from_value(case["initial"].clone()).unwrap();
        let live = opencode_util::temp::tempdir().unwrap();
        let mixed = opencode_util::temp::tempdir().unwrap();
        for home in [live.path(), mixed.path()] {
            for (path, contents) in &expected {
                write(&home.join(path), contents);
            }
        }
        let overlay = case["overlay"].as_str();
        let config = CliConfig::with_content(&paths(live.path()), overlay);
        let other = CliConfig::with_content(&paths(mixed.path()), overlay);
        for (index, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            apply(&config, step, name, index);
            if let Some(body) = step["written"].as_str() {
                expected.insert(CLI.to_owned(), body.to_owned());
            }
            assert_eq!(files_of(live.path()), expected, "{name} #{index}");
            // Every other revision in the second home arrives from an external
            // writer. The already-open client must see it on the next read.
            if index % 2 == 0 && step["error"] != true {
                if let Some(body) = step["written"].as_str() {
                    write(other.path(), body);
                }
                assert_eq!(other.get().unwrap().to_value(), step["result"], "{name} #{index}");
            } else {
                apply(&other, step, name, index);
            }
            assert_eq!(files_of(mixed.path()), expected, "{name} external #{index}");
            count += 1;
        }
    }
    assert_eq!(count, 25);
}

#[test]
fn model_and_storage_files_preserve_foreign_edits_and_exact_bytes() {
    let state = opencode_util::temp::tempdir().unwrap();
    let prefs = ModelPreferences::new(state.path());
    fs::write(prefs.path(), r#"{"x":1,"recent":[{"providerID":"z","modelID":"y","extra":1},5],"variant":{"":"a"}}"#)
        .unwrap();
    let a = Model::new("a", "b");
    let c = Model::new("c", "d");
    prefs.add_recent(&a).unwrap();
    prefs.add_recent(&c).unwrap();
    prefs.add_recent(&a).unwrap();
    prefs.set_favorite(&c, true).unwrap();
    let recent = json!([
        {"providerID":"a","modelID":"b"},{"providerID":"c","modelID":"d"},{"providerID":"z","modelID":"y"}
    ]);
    let mut doc = json!({"x":1,"recent":recent,"variant":{},"favorite":[{"providerID":"c","modelID":"d"}]});
    assert_eq!(fs::read_to_string(prefs.path()).unwrap(), doc.to_string());
    prefs.save_variant(&a, Some("high")).unwrap();
    doc["variant"] = json!({"a/b":"high"});
    assert_eq!(fs::read_to_string(prefs.path()).unwrap(), doc.to_string());
    // Another client has saved a property unknown to this build.
    doc["extra"] = json!({"sync":true});
    fs::write(prefs.path(), doc.to_string()).unwrap();
    prefs.save_variant(&c, None).unwrap();
    prefs.set_favorite(&c, false).unwrap();
    doc["variant"]["c/d"] = json!("default");
    doc["favorite"] = json!([]);
    assert_eq!(fs::read_to_string(prefs.path()).unwrap(), doc.to_string());
    let loaded = prefs.load();
    assert_eq!(loaded.recent.iter().map(Model::key).collect::<Vec<_>>(), ["a/b", "c/d", "z/y"]);
    assert!(loaded.favorite.is_empty());
    assert_eq!(json!(loaded.variant), doc["variant"]);

    let storage = Storage::new(state.path(), "dev").unwrap();
    let initial = json!({"pinned": [], "sort": "updated"});
    let file = state.path().join("dev/tui/session-list.json");
    let mut expected = initial.clone();
    for (i, patch) in [
        json!({"pinned": ["ses_1"]}),
        json!({"sort": "created", "extra": {"a": 1}}),
        json!({"pinned": ["ses_1", "ses_2"]}),
        json!({"sort": 1.5}),
    ]
    .into_iter()
    .enumerate()
    {
        for (key, value) in patch.as_object().unwrap() {
            expected[key] = value.clone();
        }
        if i % 2 == 0 {
            fs::write(&file, expected.to_string()).unwrap();
        } else {
            storage
                .update("session-list", &initial, |draft| {
                    for (key, value) in patch.as_object().unwrap() {
                        draft[key] = value.clone();
                    }
                })
                .unwrap();
        }
        assert_eq!(storage.load("session-list", &initial).unwrap(), expected);
        assert_eq!(fs::read_to_string(&file).unwrap(), expected.to_string());
    }
}

#[test]
fn concurrent_config_storage_and_model_clients_wait_for_the_correct_locks() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = paths(home.path());
    let config = CliConfig::with_content(&paths, None);
    let storage = Storage::new(&paths.state, "dev").unwrap();
    let prefs = ModelPreferences::new(&paths.state);
    let files = [config.path().to_path_buf(), storage.file("view").unwrap(), prefs.path().to_path_buf()];
    let dirs = [paths.locks(), paths.state.join("dev/locks"), paths.locks()];
    let held: Vec<_> = files
        .iter()
        .zip(&dirs)
        .map(|(file, dir)| lock::acquire(dir, &file.to_string_lossy(), &Options::default()).unwrap())
        .collect();
    let mut clients = [Job::Config, Job::View, Job::Model].map(|job| Peer::start(home.path(), job));
    for client in &mut clients {
        client.go();
    }
    // The pipe barrier above excludes process startup from this timeout.
    thread::sleep(Duration::from_millis(250));
    for (client, file) in clients.iter_mut().zip(&files) {
        assert!(client.running(), "{} finished before unlock", file.display());
        assert!(!file.exists(), "{} created before unlock", file.display());
    }
    for guard in held {
        guard.release().unwrap();
    }
    for client in clients {
        client.finish();
    }
    assert_eq!(config.get().unwrap().mouse, Some(false));
    assert_eq!(storage.load("view", &Value::Null).unwrap(), json!({"open": true}));
    assert_eq!(prefs.load().recent, [Model::new("a", "b")]);
}

/// `Global.layer` creates the config directory at startup, so the watcher sees a `cli.json` that
/// appears later.
#[test]
fn watch_reloads_a_config_file_created_in_a_missing_directory() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = paths(home.path());
    assert!(!paths.config.exists());
    let (sender, changed) = std::sync::mpsc::channel();
    let config = CliConfig::with_content(&paths, None);
    let _watch = config
        .watch(move || {
            let _ = sender.send(());
        })
        .expect("watching a missing directory");
    fs::write(config.path(), "{ \"mouse\": false }\n").unwrap();
    changed.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// Editing the target of a symlinked `cli.json` changes nothing in the config directory, so the
/// watcher also watches the target's directory.
#[cfg(unix)]
#[test]
fn watch_reloads_when_a_symlinked_config_target_changes() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = paths(home.path());
    let dotfiles = home.path().join("dotfiles");
    fs::create_dir_all(&paths.config).unwrap();
    fs::create_dir_all(&dotfiles).unwrap();
    let target = dotfiles.join("cli.json");
    fs::write(&target, "{ \"mouse\": true }\n").unwrap();
    let config = CliConfig::with_content(&paths, None);
    std::os::unix::fs::symlink(&target, config.path()).unwrap();
    let (sender, changed) = std::sync::mpsc::channel();
    let _watch = config
        .watch(move || {
            let _ = sender.send(());
        })
        .expect("watching the config directory");
    // The watch may start after the first write, so write again until it calls back.
    let reloaded = (0..20).any(|_| {
        fs::write(&target, "{ \"mouse\": false }\n").unwrap();
        changed.recv_timeout(Duration::from_millis(250)).is_ok()
    });
    assert!(reloaded, "editing the symlink target did not call back");
}
