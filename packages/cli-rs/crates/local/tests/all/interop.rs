//! Compatibility contracts for process locks, channels, registrations and service profiles.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use opencode_local::channel;
use opencode_local::lock::{self, Options};
use opencode_local::registration::Registration;
use opencode_local::service_config::{Edit, ServiceConfig};
use serde_json::{Value, json};

use crate::support::{Job, Peer, paths, quick};

fn lock_try(dir: &Path, key: &str, stale_ms: u64, busy: bool) {
    let mut peer = Peer::start(dir, Job::Try { key: key.into(), stale_ms, busy });
    peer.go();
    peer.finish();
}

#[test]
fn another_process_holds_the_lock_while_the_client_waits() {
    let dir = opencode_util::temp::tempdir().unwrap();
    let mut peer = Peer::start(dir.path(), Job::Hold { key: "shared-key".into(), stale_ms: 60_000 });
    // A different implementation must find this directory and see the same ownership metadata.
    let held = dir.path().join("65529d0adfb59add10894e14277d36c2f3e7d6ec.lock");
    assert!(held.join("heartbeat").is_file());
    let meta: Value = serde_json::from_slice(&fs::read(held.join("meta.json")).unwrap()).unwrap();
    assert!(meta["pid"].as_u64().is_some_and(|pid| pid > 0));
    assert!(meta["token"].as_str().is_some_and(|token| !token.is_empty()));
    assert!(meta["createdAt"].is_string() && meta["hostname"].is_string());
    let err = lock::acquire(dir.path(), "shared-key", &quick(60_000)).unwrap_err();
    assert!(matches!(err, lock::Error::Timeout(_)), "{err}");
    peer.go();
    peer.finish();
    assert!(!held.exists());
    lock::acquire(dir.path(), "shared-key", &quick(60_000)).unwrap().release().unwrap();
}

#[test]
fn a_second_process_waits_for_the_client_to_release() {
    let dir = opencode_util::temp::tempdir().unwrap();
    let held = lock::acquire(dir.path(), "shared-key", &quick(60_000)).unwrap();
    lock_try(dir.path(), "shared-key", 60_000, true);
    held.release().unwrap();
    lock_try(dir.path(), "shared-key", 60_000, false);
}

#[test]
fn stale_locks_are_broken_across_clients() {
    let dir = opencode_util::temp::tempdir().unwrap();
    Peer::start(dir.path(), Job::Hold { key: "k".into(), stale_ms: 300 }).crash();
    let options = Options { timeout: Duration::from_secs(3), ..quick(300) };
    lock::acquire(dir.path(), "k", &options).unwrap().release().unwrap();

    // The inverse case: a client left an old heartbeat, and the next process recovers.
    let lock_dir = dir.path().join(format!("{}.lock", lock::hash("k")));
    fs::create_dir(&lock_dir).unwrap();
    fs::write(lock_dir.join("heartbeat"), "").unwrap();
    fs::write(lock_dir.join("meta.json"), r#"{"token":"gone"}"#).unwrap();
    let old = SystemTime::now() - Duration::from_secs(5);
    for file in ["heartbeat", "meta.json"] {
        fs::File::options().write(true).open(lock_dir.join(file)).unwrap().set_modified(old).unwrap();
    }
    lock_try(dir.path(), "k", 200, false);
    assert!(!lock_dir.exists());
    assert!(!dir.path().join(format!("{}.lock.breaker", lock::hash("k"))).exists());
}

#[test]
fn channel_and_registration_contracts() {
    // SHA-1 filenames and ports are literal compatibility values, including the
    // preview channels, Windows' reserved range and non-BMP filename replacement.
    let channels: Vec<Value> = serde_json::from_str(include_str!("fixtures/channels.json")).unwrap();
    assert_eq!(channels.len(), 13);
    for case in channels {
        let name = case["channel"].as_str().unwrap();
        assert_eq!(channel::filename(name), case["filename"], "{name}");
        assert_eq!(json!(channel::legacy_filename(name)), case["legacy"], "{name}");
        assert_eq!(json!(channel::default_port(name, false)), case["port"], "{name}");
        assert_eq!(json!(channel::default_port(name, true)), case["windows"], "{name}");
    }
    for (version, belongs) in [
        ("1.2.3", true),
        ("1.2.4", false),
        ("0.0.0-oc-x-123", true),
        ("0.0.0-oc-x-123.9", true),
        ("0.0.0-oc-x-123.", false),
        ("0.0.0-oc-x-1.2.3", false),
        ("0.0.0-oc-x-", false),
        ("0.0.0-oc-y-123", false),
        ("0.0.0-oc-x-1a", false),
        ("0.0.0-oc-x-١", false),
        ("", false),
    ] {
        assert_eq!(channel::version_belongs_to_channel(Some(version), "oc-x", "1.2.3"), belongs, "{version}");
    }
    assert!(!channel::version_belongs_to_channel(None, "oc-x", "1.2.3"));
    let registration = json!({ "id":"srv_1", "version":"1.2.3", "url":"http://127.0.0.1:4096", "pid":17 });
    let mut extra = registration.clone();
    extra["unknown"] = json!("extension");
    for (raw, decoded) in [
        (extra.to_string(), registration),
        (r#"{"url":"local","pid":3.0}"#.into(), json!({"url":"local","pid":3})),
        (r#"{"url":"local","pid":1,"password":"sample"}"#.into(), json!({"url":"local","pid":1,"password":"sample"})),
    ] {
        assert_eq!(json!(Registration::parse(&raw)), decoded);
    }
    for invalid in [
        "not-json",
        "null",
        "[]",
        "{}",
        "",
        "{",
        r#"{"pid":1}"#,
        r#"{"url":"http://x","pid":1,"password":null}"#,
        r#"{"url":12,"pid":1}"#,
        r#"{"url":"local"}"#,
        r#"{"url":"local","pid":0}"#,
        r#"{"url":"local","pid":-1}"#,
        r#"{"url":"local","pid":1.1}"#,
        r#"{"url":"local","pid":"1"}"#,
        r#"{"url":"local","pid":1,"id":null}"#,
        r#"{"url":"local","pid":1,"password":false}"#,
        r#"{"url":"local","pid":1,"version":[]}"#,
    ] {
        assert!(Registration::parse(invalid).is_none(), "{invalid}");
    }
}

fn config(root: &Path) -> ServiceConfig {
    ServiceConfig::new(&paths(root), "local")
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap()
}

#[test]
fn service_config_interop() {
    let home = opencode_util::temp::tempdir().unwrap();
    let config = config(home.path());
    assert_eq!(config.file, home.path().join("config/opencode/service-local.json"));
    let text = || fs::read_to_string(&config.file).unwrap();
    for edit in [Edit::Password("sample".into()), Edit::Port(5000), Edit::Env("B".into(), "1".into())] {
        config.apply(&edit).unwrap();
    }
    assert_eq!(config.get(None, None).unwrap(), pretty(&json!({"port":5000,"env":{"B":"1"}})));
    assert_eq!(config.get(Some("env"), Some("B")).unwrap(), "1");
    assert_eq!(config.get(Some("password"), None).unwrap(), "sample");
    assert_eq!(text(), pretty(&json!({"port":5000,"password":"sample","env":{"B":"1"}})) + "\n");

    // Check the bytes and field order after each edit, including a read of compact legacy JSON.
    fs::write(&config.file, r#"{"env":{"B":"1"},"password":"sample","port":5000}"#).unwrap();
    for (edit, expected) in [
        (Edit::set("env", "A", Some("2")), json!({"port":5000,"password":"sample","env":{"B":"1","A":"2"}})),
        (
            Edit::set("hostname", "h", None),
            json!({"port":5000,"password":"sample","env":{"B":"1","A":"2"},"hostname":"h"}),
        ),
        (Edit::unset("env", Some("B")), json!({"hostname":"h","port":5000,"password":"sample","env":{"A":"2"}})),
        (
            Edit::set("disabled", "true", None),
            json!({"hostname":"h","port":5000,"password":"sample","env":{"A":"2"},"disabled":true}),
        ),
    ] {
        config.apply(&edit.unwrap()).unwrap();
        assert_eq!(text(), pretty(&expected) + "\n");
    }
    assert_eq!(
        config.get(None, None).unwrap(),
        pretty(&json!({"disabled":true,"hostname":"h","port":5000,"env":{"A":"2"}}))
    );
    assert_eq!(config.get(Some("env"), None).unwrap(), pretty(&json!({"A":"2"})));

    fs::write(&config.file, r#"{"remote":true,"port":5}"#).unwrap();
    assert_eq!(config.get(Some("remote"), None).unwrap(), "true");
    let migrated = text();
    let value: Value = serde_json::from_str(&migrated).unwrap();
    let route = value["remote"]["route"].as_str().unwrap();
    assert_eq!(route.len(), 16);
    assert!(route.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(migrated.replace(route, "<route>"), pretty(&json!({"port":5,"remote":{"route":"<route>"}})) + "\n");
    assert_eq!(config.get(None, None).unwrap(), pretty(&json!({"remote":{},"port":5})));
    assert!(text() == migrated, "a second read changed the generated route");
}

#[test]
fn service_config_validation_and_saved_values() {
    let port = "Port must be between 1 and 65535";
    let origin = "CORS must be a comma-separated list of HTTP(S) origins without paths or trailing slashes";
    for (edit, expected) in [
        (Edit::set("nope", "1", None), "Unknown service config key: nope"),
        (Edit::set("port", "1.5", None), port),
        (Edit::set("port", "abc", None), port),
        (Edit::set("port", "", None), port),
        (Edit::set("port", "0", None), port),
        (Edit::set("port", "65536", None), port),
        (Edit::set("port", "1", Some("x")), "Usage: opencode service set port <value>"),
        (Edit::set("disabled", "yes", None), "Disabled must be true or false"),
        (Edit::set("env", "A", None), "Usage: opencode service set env <key> <value>"),
        (Edit::set("cors", "http://a.test/", None), origin),
        (Edit::set("cors", "http://A.test", None), origin),
        (Edit::set("cors", "http://a.test:80", None), origin),
        (Edit::set("cors", "a,,b", None), origin),
        (Edit::unset("env", None), "Usage: opencode service unset env <key>"),
        (Edit::unset("port", Some("x")), "Usage: opencode service unset port"),
        (Edit::unset("nope", None), "Unknown service config key: nope"),
    ] {
        assert_eq!(edit.unwrap_err().to_string(), expected);
    }
    for (key, input, expected) in [
        ("port", "0x50", json!({"port":80})),
        ("port", " 80 ", json!({"port":80})),
        ("port", "8e1", json!({"port":80})),
        ("cors", "http://a.test, https://b.test:8443", json!({"cors":["http://a.test","https://b.test:8443"]})),
    ] {
        let root = opencode_util::temp::tempdir().unwrap();
        let config = config(root.path());
        config.apply(&Edit::set(key, input, None).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&config.file).unwrap(), pretty(&expected) + "\n", "{input}");
    }
}

#[test]
fn invalid_service_configs_preserve_bytes_and_report_all_issues() {
    let port = "Expected number | undefined\n  at [\"port\"]";
    let integer = "Expected an integer\n  at [\"port\"]";
    let low = "Expected a value greater than or equal to 1\n  at [\"port\"]";
    let high = "Expected a value less than or equal to 65535\n  at [\"port\"]";
    let remote = format!("Expected object | undefined\n  at [\"remote\"]\n{port}");
    let fractional = format!("{integer}\n{low}");
    let several =
        format!("Expected boolean | undefined\n  at [\"disabled\"]\n{port}\nExpected string\n  at [\"env\"][\"A\"]");
    let samples = [
        ("{\"hostname\":\"0.0.0.0\",\"port\":\"4096\",\"password\":\"sample\",\"env\":{\"KEEP\":\"1\"}}\n", port),
        (r#"{"port": 4096,"#, "Expected a valid JSON string"),
        (r#"{"remote":true,"port":"4096","password":"sample"}"#, remote.as_str()),
        (r#"{"port":0}"#, low),
        (r#"{"port":65536}"#, high),
        (r#"{"port":1.5}"#, integer),
        (r#"{"port":0.5}"#, fractional.as_str()),
        (r#"{"remote":{"route":1}}"#, "Expected string\n  at [\"remote\"][\"route\"]"),
        (r#"{"remote":{}}"#, "Missing key\n  at [\"remote\"][\"route\"]"),
        (r#"{"remoteAccepted":false}"#, "Expected true | undefined\n  at [\"remoteAccepted\"]"),
        (r#"{"cors":[1,"ok",true]}"#, "Expected string\n  at [\"cors\"][0]\nExpected string\n  at [\"cors\"][2]"),
        (
            r#"{"env":{"A":1,"B":null}}"#,
            "Expected string\n  at [\"env\"][\"A\"]\nExpected string\n  at [\"env\"][\"B\"]",
        ),
        (r#"{"hostname":null}"#, "Expected string | undefined\n  at [\"hostname\"]"),
        (r#"{"port":"x","env":{"A":1},"disabled":1}"#, several.as_str()),
        ("[]", "Expected object"),
    ];
    let root = opencode_util::temp::tempdir().unwrap();
    let config = config(root.path());
    fs::create_dir_all(config.file.parent().unwrap()).unwrap();
    for (raw, issue) in samples {
        fs::write(&config.file, raw).unwrap();
        let err = config.get(None, None).unwrap_err().to_string();
        assert_eq!(err, format!("Invalid service config at {}: {issue}", config.file.display()));
        assert_eq!(fs::read_to_string(&config.file).unwrap(), raw);
    }
}
