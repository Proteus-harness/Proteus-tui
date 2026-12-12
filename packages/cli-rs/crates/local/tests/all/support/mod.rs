//! A second client is the same test executable with an isolated root. A pipe
//! barrier separates process startup from the race being exercised.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use opencode_local::cli_config::CliConfig;
use opencode_local::lock::{self, Options};
use opencode_local::model_pref::{Model, ModelPreferences};
use opencode_local::paths::Paths;
use opencode_local::storage::Storage;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub fn paths(home: &Path) -> Paths {
    Paths::from_vars(|name| {
        Some(match name {
            "HOME" => home.into(),
            "XDG_CONFIG_HOME" => home.join("config").into(),
            "XDG_STATE_HOME" => home.join("state").into(),
            "XDG_DATA_HOME" => home.join("data").into(),
            "XDG_CACHE_HOME" => home.join("cache").into(),
            _ => return None,
        })
    })
    .unwrap()
}

pub fn quick(stale_ms: u64) -> Options {
    Options {
        stale: Duration::from_millis(stale_ms),
        timeout: Duration::from_millis(300),
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(50),
    }
}

#[derive(Serialize, Deserialize)]
pub enum Job {
    Hold { key: String, stale_ms: u64 },
    Try { key: String, stale_ms: u64, busy: bool },
    Config,
    View,
    Model,
    Shared { file: String, prefix: String, count: usize },
}

const TASK: &str = "PROTEUS_TEST_LOCAL_JOB";
const READY: &str = "profile-worker-ready";

pub struct Peer(Child);

impl Peer {
    pub fn start(dir: &Path, job: Job) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "support::isolated_profile", "--nocapture", "--test-threads=1"])
            .env("PROTEUS_TEST_LOCAL_ROOT", dir)
            .env(TASK, serde_json::to_string(&job).unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut peer = Self(child);
        let mut out = BufReader::new(peer.0.stdout.take().unwrap());
        let mut ready = false;
        for line in (&mut out).lines() {
            if line.unwrap() == READY {
                ready = true;
                break;
            }
        }
        assert!(ready, "profile worker exited before the startup barrier");
        // Keep the pipe open for the rest of the test runner's output.
        peer.0.stdout = Some(out.into_inner());
        peer
    }

    pub fn go(&mut self) {
        self.0.stdin.take().unwrap().write_all(b"go\n").unwrap();
    }

    pub fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    pub fn finish(mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.running() {
            assert!(Instant::now() < deadline, "profile worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = self.0.wait().unwrap();
        assert!(status.success(), "profile worker failed: {status}");
    }

    pub fn crash(mut self) {
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success());
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn isolated_profile() {
    let Ok(job) = std::env::var(TASK) else {
        let root = opencode_util::temp::tempdir().unwrap();
        let mut client = Peer::start(root.path(), Job::Config);
        client.go();
        client.finish();
        let config = root.path().join("config/opencode/cli.json");
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
        assert_eq!(doc, json!({"$schema":"https://opencode.ai/v2/cli.json", "mouse":false}));
        return;
    };
    let job: Job = serde_json::from_str(&job).unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("PROTEUS_TEST_LOCAL_ROOT").unwrap());
    let held = match &job {
        Job::Hold { key, stale_ms } => Some(lock::acquire(&dir, key, &quick(*stale_ms)).unwrap()),
        _ => None,
    };
    println!("\n{READY}");
    std::io::stdout().flush().unwrap();
    let mut signal = String::new();
    std::io::stdin().read_line(&mut signal).unwrap();
    assert_eq!(signal, "go\n");
    let paths = paths(&dir);
    match job {
        Job::Hold { .. } => held.unwrap().release().unwrap(),
        Job::Try { key, stale_ms, busy } => {
            let result = lock::acquire(&dir, &key, &quick(stale_ms));
            if busy {
                assert!(matches!(result, Err(lock::Error::Timeout(_))), "{result:?}");
            } else {
                result.unwrap().release().unwrap();
            }
        }
        Job::Config => {
            CliConfig::with_content(&paths, None).update(|info| info.mouse = Some(false)).unwrap();
        }
        Job::View => {
            Storage::new(&paths.state, "dev")
                .unwrap()
                .update("view", &json!({}), |value| {
                    value["open"] = json!(true);
                })
                .unwrap();
        }
        Job::Model => ModelPreferences::new(&paths.state).add_recent(&Model::new("a", "b")).unwrap(),
        Job::Shared { file, prefix, count } => crate::shared_files::write_peer(&dir, &file, &prefix, count),
    }
}
