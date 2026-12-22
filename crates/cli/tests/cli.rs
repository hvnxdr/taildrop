//! End-to-end CLI integration tests for the `taildrop` binary.
//!
//! Every command runs with isolated `TAILDROP_CONFIG_DIR` / `TAILDROP_DOWNLOAD_DIR`
//! (or `--config-dir`) and without the real `tailscale` CLI on `PATH`, so these tests
//! never touch the user's real config/download directories or require Tailscale.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use taildrop_core::identity::current_os;
use taildrop_core::{
    DeviceIdentity, DropEvent, NodeConfig, OfferStatus, TaildropNode, TrustPolicy, TrustStore,
    TrustedPeer,
};
use taildrop_core::{DropStatus, control::start_control_server};
use tempfile::TempDir;
use uuid::Uuid;

struct TestEnv {
    config_dir: TempDir,
    download_dir: TempDir,
}

impl TestEnv {
    fn new() -> Self {
        Self {
            config_dir: tempfile::tempdir().expect("create config tempdir"),
            download_dir: tempfile::tempdir().expect("create download tempdir"),
        }
    }

    fn config_dir(&self) -> &Path {
        self.config_dir.path()
    }

    fn download_dir(&self) -> &Path {
        self.download_dir.path()
    }

    fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("taildrop").expect("locate taildrop binary");
        cmd.env("TAILDROP_CONFIG_DIR", self.config_dir())
            .env("TAILDROP_DOWNLOAD_DIR", self.download_dir())
            // Hide any real `tailscale` binary so discovery fails fast instead of
            // depending on (or probing) the host's Tailscale installation.
            .env("PATH", self.config_dir())
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("TAILDROP_LOG")
            .env_remove("TAILDROP_PORT")
            .env_remove("TAILDROP_AUTO_ACCEPT")
            .env_remove("TAILDROP_DEFAULT_PEER")
            .env_remove("TAILDROP_DEVICE_NAME")
            .env_remove("TAILDROP_LOCAL_IP")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE");
        cmd
    }
}

fn parse_kv(stdout: &str) -> BTreeMap<String, String> {
    stdout
        .lines()
        .map(|line| {
            let (key, value) = line
                .split_once('\t')
                .unwrap_or_else(|| panic!("expected tab-separated key/value line, got {line:?}"));
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn json_stdout(output: &Output) -> Value {
    let stdout = std::str::from_utf8(&output.stdout).expect("stdout must be UTF-8");
    serde_json::from_str(stdout).unwrap_or_else(|err| {
        panic!("stdout must be one clean JSON document ({err}); stdout={stdout:?}")
    })
}

fn json_error_envelope(stderr: &str) -> Value {
    stderr
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .unwrap_or_else(|| panic!("expected a JSON error envelope on stderr, got {stderr:?}"))
}

async fn start_receiver(
    config_dir: PathBuf,
    download_dir: PathBuf,
    ephemeral_identity: bool,
) -> TaildropNode {
    TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        config_dir,
        download_dir,
        device_name: Some("receiver-test".into()),
        auto_accept_default: true,
        auto_accept_from_config: false,
        ephemeral_identity,
        tailscale_discovery: false,
    })
    .await
    .expect("start receiver node")
}

async fn wait_for_transfer_completed(
    rx: &mut tokio::sync::broadcast::Receiver<DropEvent>,
) -> Vec<PathBuf> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.recv().await {
                Ok(DropEvent::TransferCompleted { saved_paths, .. }) => return saved_paths,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("receiver event stream closed before transfer completed")
                }
            }
        }
    })
    .await
    .expect("receiver should emit TransferCompleted")
}

#[test]
fn deleted_legacy_commands_fail_with_clap_usage_exit_code() {
    let env = TestEnv::new();
    for args in [vec!["info"], vec!["add-peer", "127.0.0.1"]] {
        env.cmd()
            .args(&args)
            .assert()
            .code(2)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("unrecognized subcommand"));
    }
}

#[test]
fn status_plain_stdout_is_clean_tab_separated_key_values() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_DEVICE_NAME", "status-plain-device")
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not())
        .stderr(predicate::str::is_empty());

    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout UTF-8");
    assert!(
        stdout.ends_with('\n'),
        "status stdout must end with a newline: {stdout:?}"
    );

    let mut keys = BTreeMap::new();
    for line in stdout.lines() {
        assert!(
            !line.contains('\u{1b}'),
            "unexpected ANSI escape in status stdout: {line:?}"
        );
        let (key, value) = line
            .split_once('\t')
            .unwrap_or_else(|| panic!("expected tab-separated key/value line, got {line:?}"));
        assert!(!key.is_empty(), "empty key in {line:?}");
        assert!(!value.contains('\t'), "unexpected extra tab in {line:?}");
        assert!(
            keys.insert(key.to_string(), value.to_string()).is_none(),
            "duplicate key {key:?} in status output"
        );
    }

    assert_eq!(
        keys.get("Device Name").map(String::as_str),
        Some("status-plain-device")
    );
    let device_id = keys.get("Device ID").expect("Device ID key");
    assert_eq!(device_id.len(), 16);
    assert!(device_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(keys.get("OS").map(String::as_str), Some(current_os()));
    assert!(keys.contains_key("Tailscale"));
    assert_eq!(
        keys.get("Config Dir").map(String::as_str),
        env.config_dir().to_str()
    );
    assert_eq!(
        keys.get("Config Path").map(String::as_str),
        env.config_path().to_str()
    );
    assert_eq!(
        keys.get("Downloads").map(String::as_str),
        env.download_dir().to_str()
    );
    let default_port = taildrop_core::DEFAULT_PORT.to_string();
    assert_eq!(keys.get("Port"), Some(&default_port));
    assert_eq!(keys.get("Saved Peers").map(String::as_str), Some("0"));
    assert_eq!(keys.get("Trusted Peers").map(String::as_str), Some("0"));
}

#[test]
fn status_json_stdout_is_pure_valid_json() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_DEVICE_NAME", "status-json-device")
        .args(["status", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("{"))
        .stderr(predicate::str::is_empty());

    let output = assert.get_output();
    let stdout = std::str::from_utf8(&output.stdout).expect("stdout UTF-8");
    assert!(
        stdout.trim_end().ends_with('}'),
        "unexpected non-JSON trailing bytes: {stdout:?}"
    );
    let json = json_stdout(output);

    assert_eq!(json["device_name"], "status-json-device");
    let device_id = json["device_id"].as_str().expect("device_id string");
    assert_eq!(device_id.len(), 16);
    assert!(device_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(json["os"], current_os());
    assert_eq!(json["config_dir"], env.config_dir().display().to_string());
    assert_eq!(json["config_path"], env.config_path().display().to_string());
    assert_eq!(
        json["download_dir"],
        env.download_dir().display().to_string()
    );
    assert_eq!(
        json["port"].as_u64(),
        Some(u64::from(taildrop_core::DEFAULT_PORT))
    );
    assert_eq!(json["saved_peers"].as_u64(), Some(0));
    assert_eq!(json["trusted_peers"].as_u64(), Some(0));

    let tailscale = json["tailscale"].as_object().expect("tailscale object");
    assert!(tailscale["available"].is_boolean());
    assert!(tailscale["backend_state"].is_string());
    assert!(tailscale.contains_key("ip"));
    assert!(tailscale.contains_key("dns_name"));
    assert!(tailscale.contains_key("error"));
}

#[test]
fn config_path_prints_config_file_path_from_flag() {
    let env = TestEnv::new();
    let expected = env.config_path().display().to_string();
    let assert = env
        .cmd()
        .env_remove("TAILDROP_CONFIG_DIR")
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["config", "path"])
        .assert()
        .success()
        .stdout(predicate::str::contains(expected.clone()));

    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout must be UTF-8");
    assert_eq!(
        stdout.lines().count(),
        1,
        "config path should print one line: {stdout:?}"
    );
    assert_eq!(
        stdout.trim_end().rsplit('\t').next(),
        Some(expected.as_str())
    );
}

#[test]
fn config_set_get_list_unset_roundtrip() {
    let env = TestEnv::new();

    env.cmd()
        .args(["config", "set", "port", "8443"])
        .assert()
        .success()
        .stdout(predicate::str::contains("8443"));
    let saved = taildrop_core::AppConfig::load(env.config_dir()).unwrap();
    assert_eq!(saved.port, Some(8443));

    let assert = env.cmd().args(["config", "get", "port"]).assert().success();
    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout UTF-8");
    let fields = parse_kv(stdout);
    assert_eq!(fields.get("key").map(String::as_str), Some("port"));
    assert_eq!(fields.get("value").map(String::as_str), Some("8443"));
    assert_eq!(fields.get("effective").map(String::as_str), Some("8443"));

    let assert = env
        .cmd()
        .args(["config", "list", "--json"])
        .assert()
        .success();
    let list = json_stdout(assert.get_output());
    let entries = list.as_array().expect("config list JSON array");
    let keys: Vec<&str> = entries
        .iter()
        .map(|entry| entry["key"].as_str().expect("entry key"))
        .collect();
    for expected in [
        "port",
        "download_dir",
        "auto_accept",
        "default_peer",
        "cli.format",
        "cli.color",
    ] {
        assert!(
            keys.contains(&expected),
            "missing config key {expected} in {keys:?}"
        );
    }
    let port_entry = entries
        .iter()
        .find(|entry| entry["key"].as_str() == Some("port"))
        .expect("port entry");
    assert_eq!(port_entry["value"], "8443");
    assert_eq!(port_entry["effective"], "8443");

    env.cmd()
        .args(["config", "unset", "port"])
        .assert()
        .success();

    let assert = env
        .cmd()
        .args(["config", "get", "port", "--json"])
        .assert()
        .success();
    let get_json = json_stdout(assert.get_output());
    assert_eq!(get_json["key"], "port");
    assert!(get_json["value"].is_null());
    assert_eq!(
        get_json["effective"],
        taildrop_core::DEFAULT_PORT.to_string()
    );

    let reloaded = taildrop_core::AppConfig::load(env.config_dir()).unwrap();
    assert_eq!(reloaded.port, None);
}

#[test]
fn config_set_dry_run_does_not_modify_config_file() {
    let env = TestEnv::new();

    // Fresh directory: a dry-run must not create config.toml.
    let assert = env
        .cmd()
        .args(["config", "set", "port", "9999", "--dry-run", "--json"])
        .assert()
        .success();
    let dry = json_stdout(assert.get_output());
    assert_eq!(dry["action"], "config_set");
    assert_eq!(dry["key"], "port");
    assert_eq!(dry["value"], "9999");
    assert_eq!(dry["effective"], "9999");
    assert_eq!(dry["dry_run"].as_bool(), Some(true));
    assert_eq!(dry["saved"].as_bool(), Some(false));
    assert!(
        !env.config_path().exists(),
        "dry-run should not create config.toml"
    );

    // Existing config.toml: bytes must stay identical.
    env.cmd()
        .args(["config", "set", "port", "8443"])
        .assert()
        .success();
    let before = fs::read(env.config_path()).expect("config.toml was written");
    env.cmd()
        .args(["config", "set", "port", "9999", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Dry Run"));
    let after = fs::read(env.config_path()).expect("config.toml still exists");
    assert_eq!(before, after, "dry-run modified config.toml");
    let reloaded = taildrop_core::AppConfig::load(env.config_dir()).unwrap();
    assert_eq!(reloaded.port, Some(8443));
}

#[test]
fn config_get_unknown_key_exits_2_with_json_error_envelope() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .args(["config", "get", "nonexistent", "--json"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty());

    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    assert_eq!(
        stderr.trim().lines().count(),
        1,
        "stderr should be a single JSON error envelope: {stderr:?}"
    );
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "usage_error");
    let message = envelope["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("unknown config key 'nonexistent'"),
        "unexpected message: {message}"
    );
    assert!(envelope["error"]["hint"].is_null());

    // Without --json the same failure still uses the usage exit code.
    env.cmd()
        .args(["config", "get", "nonexistent"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("error:"));
}

#[test]
fn trust_list_empty_is_json_array() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .args(["trust", "list", "--json"])
        .assert()
        .success();
    assert_eq!(json_stdout(assert.get_output()), serde_json::json!([]));
}

#[test]
fn trust_set_dry_run_then_persist_list_and_remove() {
    let env = TestEnv::new();
    let device_id = "0123456789abcdef";
    let mut store = TrustStore::load_or_create(env.config_dir()).unwrap();
    store
        .set_peer(TrustedPeer {
            device_id: device_id.to_string(),
            name: "Alice Laptop".to_string(),
            public_key_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
            policy: TrustPolicy::AutoAccept,
        })
        .unwrap();
    let trust_path = env.config_dir().join("trusted_peers.json");
    let before = fs::read(&trust_path).expect("seeded trusted_peers.json");

    // --dry-run must not persist the new policy.
    let assert = env
        .cmd()
        .args(["trust", "set", device_id, "block", "--dry-run", "--json"])
        .assert()
        .success();
    let dry = json_stdout(assert.get_output());
    assert_eq!(dry["action"], "trust_set");
    assert_eq!(dry["device_id"], device_id);
    assert_eq!(dry["name"], "Alice Laptop");
    assert_eq!(dry["policy"], "block");
    assert_eq!(dry["dry_run"].as_bool(), Some(true));
    assert_eq!(dry["saved"].as_bool(), Some(false));
    assert_eq!(dry["trusted_peers"].as_u64(), Some(1));
    let after_dry = fs::read(&trust_path).expect("trusted_peers.json still exists");
    assert_eq!(
        before, after_dry,
        "trust set --dry-run modified trusted_peers.json"
    );

    // Without --dry-run the policy persists.
    let assert = env
        .cmd()
        .args(["trust", "set", device_id, "block", "--json"])
        .assert()
        .success();
    let set = json_stdout(assert.get_output());
    assert_eq!(set["action"], "trust_set");
    assert_eq!(set["policy"], "block");
    assert_eq!(set["dry_run"].as_bool(), Some(false));
    assert_eq!(set["saved"].as_bool(), Some(true));

    let assert = env
        .cmd()
        .args(["trust", "list", "--json"])
        .assert()
        .success();
    let list = json_stdout(assert.get_output());
    let peers = list.as_array().expect("trust list JSON array");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0]["device_id"], device_id);
    assert_eq!(peers[0]["name"], "Alice Laptop");
    assert_eq!(peers[0]["policy"], "block");

    env.cmd()
        .args(["trust", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(device_id))
        .stdout(predicate::str::contains("block"));

    let assert = env
        .cmd()
        .args(["trust", "remove", device_id, "--json"])
        .assert()
        .success();
    let removed = json_stdout(assert.get_output());
    assert_eq!(removed["action"], "trust_remove");
    assert_eq!(removed["device_id"], device_id);
    assert_eq!(removed["removed"].as_bool(), Some(true));
    assert_eq!(removed["dry_run"].as_bool(), Some(false));
    assert_eq!(removed["trusted_peers"].as_u64(), Some(0));

    let assert = env
        .cmd()
        .args(["trust", "list", "--json"])
        .assert()
        .success();
    assert_eq!(json_stdout(assert.get_output()), serde_json::json!([]));
    assert!(
        TrustStore::load_or_create(env.config_dir())
            .unwrap()
            .list()
            .is_empty()
    );
}

#[test]
fn completions_bash_and_zsh_emit_scripts() {
    let env = TestEnv::new();
    for (shell, marker) in [("bash", "_taildrop"), ("zsh", "#compdef taildrop")] {
        let assert = env
            .cmd()
            .args(["completions", shell])
            .assert()
            .success()
            .stderr(predicate::str::is_empty())
            .stdout(predicate::str::is_empty().not());
        let stdout =
            std::str::from_utf8(&assert.get_output().stdout).expect("stdout must be UTF-8");
        assert!(
            stdout.len() > 200,
            "{shell} completion script unexpectedly short ({} bytes)",
            stdout.len()
        );
        assert!(
            stdout.contains(marker),
            "{shell} completion script missing marker {marker:?}"
        );
        assert!(stdout.contains("taildrop"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_text_json_returns_accepted_offer() {
    let receiver_env = TestEnv::new();
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        true,
    )
    .await;
    let sender_env = TestEnv::new();
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .args(["send", addr.as_str(), "--text", "hello world", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .success();
    let json = json_stdout(assert.get_output());

    assert_eq!(json["status"], "accepted");
    assert_eq!(json["kind"], "text");
    assert_eq!(json["target"], addr);
    assert_eq!(json["addr"], addr);
    assert_eq!(json["completed"].as_bool(), Some(true));
    assert_eq!(json["dry_run"].as_bool(), Some(false));
    assert_eq!(json["bytes"].as_u64(), Some(0));
    let offer_id = json["offer_id"].as_str().expect("offer_id string");
    Uuid::parse_str(offer_id).expect("offer_id must be a UUID");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_file_json_completes_promptly_and_receiver_saves_exact_bytes() {
    let receiver_env = TestEnv::new();
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        true,
    )
    .await;
    let mut rx = receiver.subscribe();
    let sender_env = TestEnv::new();
    let source_dir = tempfile::tempdir().unwrap();
    let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let src = source_dir.path().join("prompt.bin");
    fs::write(&src, &payload).unwrap();
    let addr = receiver.listen_addr.to_string();

    let started = Instant::now();
    let assert = sender_env
        .cmd()
        .args(["send", addr.as_str(), src.to_str().unwrap(), "--json"])
        .timeout(Duration::from_secs(5))
        .assert()
        .success();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "file send took {elapsed:?}, expected well under 5s (old 120s sleep must be gone)"
    );

    let json = json_stdout(assert.get_output());
    assert_eq!(json["status"], "accepted");
    assert_eq!(json["kind"], "files");
    assert_eq!(json["completed"].as_bool(), Some(true));
    assert_eq!(json["dry_run"].as_bool(), Some(false));
    assert_eq!(json["bytes"].as_u64(), Some(payload.len() as u64));
    let offer_id = json["offer_id"].as_str().expect("offer_id string");
    Uuid::parse_str(offer_id).expect("offer_id must be a UUID");

    let saved_paths = wait_for_transfer_completed(&mut rx).await;
    assert_eq!(
        saved_paths,
        vec![receiver_env.download_dir().join("prompt.bin")]
    );
    let saved = fs::read(&saved_paths[0]).expect("read received file");
    assert_eq!(saved, payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_stdin_with_filename_prints_offer_id_and_saves_exact_file() {
    let receiver_env = TestEnv::new();
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        true,
    )
    .await;
    let mut rx = receiver.subscribe();
    let sender_env = TestEnv::new();
    let payload = b"piped bytes \x00\x01\xfe\xff with newline\n".to_vec();
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .args(["send", addr.as_str(), "--filename", "piped.txt"])
        .write_stdin(payload.clone())
        .timeout(Duration::from_secs(5))
        .assert()
        .success();
    let output = assert.get_output();
    let stdout = std::str::from_utf8(&output.stdout).expect("stdout must be UTF-8");
    assert_eq!(
        stdout.lines().count(),
        1,
        "plain stdout should be a single offer ID line: {stdout:?}"
    );
    let trimmed = stdout.trim();
    Uuid::parse_str(trimmed).expect("plain stdout must be just the UUID offer_id");

    let saved_paths = wait_for_transfer_completed(&mut rx).await;
    assert_eq!(
        saved_paths,
        vec![receiver_env.download_dir().join("piped.txt")]
    );
    assert_eq!(fs::read(&saved_paths[0]).unwrap(), payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_dry_run_json_does_not_contact_receiver() {
    let receiver_env = TestEnv::new();
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        true,
    )
    .await;
    let mut rx = receiver.subscribe();
    let sender_env = TestEnv::new();
    let source_dir = tempfile::tempdir().unwrap();
    let src = source_dir.path().join("not-sent.txt");
    fs::write(&src, b"dry run").unwrap();
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .args([
            "send",
            addr.as_str(),
            src.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .timeout(Duration::from_secs(5))
        .assert()
        .success();
    let json = json_stdout(assert.get_output());
    assert_eq!(json["dry_run"].as_bool(), Some(true));
    assert_eq!(json["status"], "dry_run");
    assert_eq!(json["completed"].as_bool(), Some(false));
    assert!(json["offer_id"].is_null());
    assert_eq!(json["kind"], "files");
    assert_eq!(json["bytes"].as_u64(), Some(7));

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        receiver.records().await.is_empty(),
        "dry-run must not deliver an offer to the receiver"
    );
    assert!(
        rx.try_recv().is_err(),
        "dry-run must not emit any receiver event"
    );
    assert_eq!(
        fs::read_dir(receiver_env.download_dir()).unwrap().count(),
        0,
        "dry-run must not download any file"
    );
}

#[test]
fn send_to_unreachable_port_exits_with_code_3() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .args(["send", "127.0.0.1:1", "--text", "nope", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .code(3)
        .stdout(predicate::str::is_empty());

    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "peer_unreachable");
    let message = envelope["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("failed to reach"),
        "unexpected error message: {message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_to_blocking_receiver_exits_with_code_4() {
    let sender_env = TestEnv::new();
    let receiver_env = TestEnv::new();

    // The sender CLI node loads its identity from its config dir. Pre-create it so
    // the receiver's trust store can block that exact device id.
    let sender_identity =
        DeviceIdentity::load_or_create(sender_env.config_dir(), Some("blocked-sender".to_string()))
            .unwrap();
    let mut trust = TrustStore::load_or_create(receiver_env.config_dir()).unwrap();
    trust
        .set_peer(TrustedPeer {
            device_id: sender_identity.device_id.clone(),
            name: sender_identity.name.clone(),
            public_key_b64: sender_identity.public_key_b64(),
            policy: TrustPolicy::Block,
        })
        .unwrap();

    // Non-ephemeral so the receiver uses the on-disk trust store seeded above.
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        false,
    )
    .await;
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .args(["send", addr.as_str(), "--text", "blocked payload", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .code(4)
        .stdout(predicate::str::is_empty());

    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "offer_rejected");
    let message = envelope["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("rejected offer"),
        "unexpected error message: {message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_no_wait_file_with_running_daemon_delivers_exact_bytes() {
    let daemon_env = TestEnv::new();
    let receiver_env = TestEnv::new();
    let sender_env = TestEnv::new();
    let daemon = start_ephemeral_node(
        daemon_env.config_dir().to_path_buf(),
        daemon_env.download_dir().to_path_buf(),
        "no-wait-daemon",
        true,
    )
    .await;
    let receiver = start_ephemeral_node(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        "no-wait-receiver",
        true,
    )
    .await;
    let mut rx = receiver.subscribe();
    let socket_path = sender_env.config_dir().join("control.sock");
    let handle = start_control_server(daemon.clone(), socket_path)
        .await
        .expect("start daemon control server");

    let workdir = tempfile::tempdir().expect("create workdir");
    let payload: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(workdir.path().join("relative.bin"), &payload).expect("write source file");
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .current_dir(workdir.path())
        .args(["send", addr.as_str(), "relative.bin", "--no-wait", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .success();
    let json = json_stdout(assert.get_output());
    assert_eq!(json["status"], "accepted");
    assert_eq!(json["kind"], "files");
    assert_eq!(json["completed"].as_bool(), Some(false));
    assert_eq!(json["bytes"].as_u64(), Some(payload.len() as u64));
    Uuid::parse_str(json["offer_id"].as_str().expect("offer_id string"))
        .expect("offer_id must be a UUID");

    let saved_paths = wait_for_transfer_completed(&mut rx).await;
    assert_eq!(
        saved_paths,
        vec![receiver_env.download_dir().join("relative.bin")]
    );
    assert_eq!(fs::read(&saved_paths[0]).expect("read saved file"), payload);
    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_no_wait_file_without_daemon_exits_6_and_sends_nothing() {
    let sender_env = TestEnv::new();
    let receiver_env = TestEnv::new();
    let receiver = start_ephemeral_node(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        "no-wait-no-daemon-receiver",
        false,
    )
    .await;
    let mut rx = receiver.subscribe();
    let workdir = tempfile::tempdir().expect("create workdir");
    fs::write(workdir.path().join("note.txt"), b"not sent").expect("write source file");
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .current_dir(workdir.path())
        .args(["send", addr.as_str(), "note.txt", "--no-wait", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .code(6)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "unavailable");
    assert!(envelope["error"]["hint"].is_string());
    assert!(receiver.pending_incoming().await.is_empty());
    assert!(rx.try_recv().is_err(), "receiver must not get an offer");

    // Text travels inside the offer, so it needs no daemon.
    sender_env
        .cmd()
        .args(["send", addr.as_str(), "--text", "hi", "--no-wait"])
        .timeout(Duration::from_secs(10))
        .assert()
        .success();
    assert_eq!(receiver.pending_incoming().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_follows_config_auto_accept_live_unless_a_flag_pins_it() {
    let sender_env = TestEnv::new();
    let sender = start_ephemeral_node(
        sender_env.config_dir().to_path_buf(),
        sender_env.download_dir().to_path_buf(),
        "policy-sender",
        false,
    )
    .await;

    use OfferStatus::{Accepted, Pending};
    for (flag, with_true, with_false) in [
        (None, Accepted, Pending),
        (Some("--prompt"), Pending, Pending),
        (Some("--auto-accept"), Accepted, Accepted),
    ] {
        let env = TestEnv::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], free_local_port()));
        let mut daemon = isolated_child_command(&env)
            .args(["daemon", "--bind", &addr.to_string()])
            .args(flag)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start daemon");
        wait_for_tcp_listener(addr).await;

        for (value, expected) in [("true", with_true), ("false", with_false)] {
            env.cmd()
                .args(["config", "set", "auto_accept", value])
                .assert()
                .success();
            let resp = sender
                .send_text(addr, "daemon".into(), "hi".into())
                .await
                .expect("send text");
            assert_eq!(resp.status, expected, "{flag:?} with auto_accept={value}");
        }
        daemon.kill().await.expect("stop daemon");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_no_wait_file_rejected_by_receiver_exits_4() {
    let daemon_env = TestEnv::new();
    let receiver_env = TestEnv::new();
    let sender_env = TestEnv::new();
    let daemon = start_ephemeral_node(
        daemon_env.config_dir().to_path_buf(),
        daemon_env.download_dir().to_path_buf(),
        "no-wait-reject-daemon",
        true,
    )
    .await;
    let mut trust = TrustStore::load_or_create(receiver_env.config_dir()).unwrap();
    trust
        .set_peer(TrustedPeer {
            device_id: daemon.identity.device_id.clone(),
            name: daemon.identity.name.clone(),
            public_key_b64: daemon.identity.public_key_b64(),
            policy: TrustPolicy::Block,
        })
        .unwrap();
    let receiver = start_receiver(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        false,
    )
    .await;
    let socket_path = sender_env.config_dir().join("control.sock");
    let _handle = start_control_server(daemon, socket_path)
        .await
        .expect("start daemon control server");

    let workdir = tempfile::tempdir().expect("create workdir");
    fs::write(workdir.path().join("blocked.txt"), b"blocked").expect("write source file");
    let addr = receiver.listen_addr.to_string();

    let assert = sender_env
        .cmd()
        .current_dir(workdir.path())
        .args(["send", addr.as_str(), "blocked.txt", "--no-wait", "--json"])
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .code(4)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "offer_rejected");
}

#[test]
fn send_no_wait_file_standalone_and_stdin_are_usage_errors() {
    let env = TestEnv::new();
    let workdir = tempfile::tempdir().expect("create workdir");
    fs::write(workdir.path().join("note.txt"), b"x").expect("write source file");

    let assert = env
        .cmd()
        .current_dir(workdir.path())
        .args([
            "send",
            "127.0.0.1:1",
            "note.txt",
            "--no-wait",
            "--standalone",
            "--json",
        ])
        .assert()
        .failure()
        .code(2)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "usage_error");
    assert!(envelope["error"]["hint"].is_string());

    let assert = env
        .cmd()
        .args([
            "send",
            "127.0.0.1:1",
            "--filename",
            "piped.bin",
            "--no-wait",
            "--json",
        ])
        .write_stdin(b"piped file")
        .assert()
        .failure()
        .code(2)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "usage_error");
}

#[test]
fn service_install_dry_run_json_reports_unit_without_writing_real_unit() {
    let env = TestEnv::new();
    let home = tempfile::tempdir().expect("create isolated HOME tempdir");

    let assert = env
        .cmd()
        .env("HOME", home.path())
        .arg("--config-dir")
        .arg(env.config_dir())
        .args([
            "service",
            "install",
            "--port",
            "8443",
            "--dry-run",
            "--json",
        ])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
    let json = json_stdout(assert.get_output());

    assert_eq!(json["action"], "service_install");
    assert_eq!(json["dry_run"].as_bool(), Some(true));
    assert_eq!(json["installed"].as_bool(), Some(false));
    assert_eq!(json["enabled"].as_bool(), Some(false));
    assert_eq!(json["started"].as_bool(), Some(false));
    assert_eq!(json["platform"], "systemd");
    assert_eq!(json["service"], "taildrop.service");

    let content = json["content"].as_str().expect("content string");
    assert!(
        content.contains("[Unit]") && content.contains("ExecStart="),
        "unit content missing systemd sections: {content:?}"
    );
    assert!(
        content.contains("daemon"),
        "unit content missing daemon: {content:?}"
    );
    assert!(
        content.contains("--port 8443"),
        "unit content missing --port 8443: {content:?}"
    );

    let expected_unit_path = home.path().join(".config/systemd/user/taildrop.service");
    let unit_path = PathBuf::from(json["unit_path"].as_str().expect("unit_path string"));
    assert_eq!(json["path"], json["unit_path"]);
    assert_eq!(unit_path, expected_unit_path);
    assert!(
        !unit_path.exists(),
        "dry-run must not create unit file at {unit_path:?}"
    );
}

#[test]
fn service_status_json_is_clean_json_without_stdout_logs() {
    let env = TestEnv::new();
    let home = tempfile::tempdir().expect("create isolated HOME tempdir");

    let assert = env
        .cmd()
        .env("HOME", home.path())
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["service", "status", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
    let output = assert.get_output();
    let stdout = std::str::from_utf8(&output.stdout).expect("stdout must be UTF-8");
    assert!(
        stdout.trim_start().starts_with('{'),
        "service status stdout leaked non-JSON: {stdout:?}"
    );
    assert!(
        stdout.trim_end().ends_with('}'),
        "service status stdout has trailing non-JSON bytes: {stdout:?}"
    );
    let json = json_stdout(output);

    assert_eq!(json["action"], "service_status");
    assert_eq!(json["platform"], "systemd");
    assert_eq!(json["service"], "taildrop.service");
    assert_eq!(json["path"], json["unit_path"]);
    assert_eq!(json["installed"].as_bool(), Some(false));
    assert_eq!(json["active"].as_bool(), Some(false));
    assert_eq!(json["state"], "not-installed");
    assert!(json["executable"].is_null());
    assert!(json["exec_start"].is_null());

    let unit_path = Path::new(json["unit_path"].as_str().expect("unit_path string"));
    assert_eq!(
        unit_path,
        home.path().join(".config/systemd/user/taildrop.service")
    );
}

fn file_mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("read file metadata")
        .permissions()
        .mode()
        & 0o777
}

fn doctor_checks(output: &Output) -> Vec<Value> {
    let json = json_stdout(output);
    let checks = json
        .as_array()
        .unwrap_or_else(|| panic!("doctor --json must emit a checks array, got {json}"))
        .clone();
    assert!(!checks.is_empty(), "doctor checks array must not be empty");
    for check in &checks {
        let object = check
            .as_object()
            .unwrap_or_else(|| panic!("doctor check must be an object: {check}"));
        for field in ["id", "name", "status", "detail"] {
            assert!(
                object.get(field).and_then(Value::as_str).is_some(),
                "doctor check field {field:?} missing or non-string: {check}"
            );
        }
        for field in ["fixable", "fixed"] {
            assert!(
                object.get(field).and_then(Value::as_bool).is_some(),
                "doctor check field {field:?} missing or non-bool: {check}"
            );
        }
        assert!(
            object.contains_key("hint"),
            "doctor check missing hint key: {check}"
        );
    }
    checks
}

fn doctor_check<'a>(checks: &'a [Value], id: &str) -> &'a Value {
    checks
        .iter()
        .find(|check| check["id"].as_str() == Some(id))
        .unwrap_or_else(|| {
            let ids: Vec<&str> = checks
                .iter()
                .map(|check| check["id"].as_str().unwrap_or("<non-string>"))
                .collect();
            panic!("missing doctor check {id:?}; got {ids:?}")
        })
}

#[test]
fn doctor_fix_repairs_identity_permissions_and_download_dir() {
    let env = TestEnv::new();
    let home = tempfile::tempdir().expect("create isolated HOME tempdir");

    DeviceIdentity::load_or_create(env.config_dir(), Some("doctor-test".to_string()))
        .expect("create identity.json");
    let identity_path = env.config_dir().join("identity.json");
    fs::set_permissions(&identity_path, fs::Permissions::from_mode(0o644))
        .expect("chmod identity.json to 0644");
    assert_eq!(file_mode(&identity_path), 0o644);

    let missing_download = env.download_dir().join("doctor-downloads-not-created");
    assert!(!missing_download.exists());

    let run_doctor = |args: &[&str]| -> Output {
        env.cmd()
            .env("HOME", home.path())
            .env("TAILDROP_DOWNLOAD_DIR", &missing_download)
            .arg("--config-dir")
            .arg(env.config_dir())
            .args(args)
            .output()
            .expect("run taildrop doctor")
    };

    // Plain `doctor --json` reports structured checks and does not mutate state.
    let plain = run_doctor(&["doctor", "--json"]);
    let plain_checks = doctor_checks(&plain);
    let plain_config_dir = doctor_check(&plain_checks, "config_dir_identity");
    assert_eq!(plain_config_dir["status"], "warn");
    let plain_config_file = doctor_check(&plain_checks, "config_file");
    assert_eq!(plain_config_file["status"], "pass");
    let plain_download = doctor_check(&plain_checks, "download_dir");
    assert_eq!(plain_download["status"], "warn");
    assert_eq!(plain_download["fixable"].as_bool(), Some(true));
    assert_eq!(plain_download["fixed"].as_bool(), Some(false));
    assert_eq!(file_mode(&identity_path), 0o644);
    assert!(!missing_download.exists());

    // Dry-run fix must report checks without modifying permissions or creating dirs.
    let dry = run_doctor(&["doctor", "--fix", "--dry-run", "--json"]);
    let dry_checks = doctor_checks(&dry);
    let dry_identity = doctor_check(&dry_checks, "config_dir_identity");
    assert_eq!(dry_identity["status"], "warn");
    assert_eq!(dry_identity["fixable"].as_bool(), Some(true));
    assert_eq!(dry_identity["fixed"].as_bool(), Some(false));
    let dry_config_file = doctor_check(&dry_checks, "config_file");
    assert_eq!(dry_config_file["status"], "pass");
    let dry_download = doctor_check(&dry_checks, "download_dir");
    assert_eq!(dry_download["status"], "warn");
    assert_eq!(dry_download["fixable"].as_bool(), Some(true));
    assert_eq!(dry_download["fixed"].as_bool(), Some(false));
    assert_eq!(
        file_mode(&identity_path),
        0o644,
        "doctor --fix --dry-run must not change identity.json permissions"
    );
    assert!(
        !missing_download.exists(),
        "doctor --fix --dry-run must not create download dir"
    );

    // Actual fix repairs both issues (exit code may be non-zero if Tailscale is down).
    let fixed = run_doctor(&["doctor", "--fix", "--json"]);
    let fixed_checks = doctor_checks(&fixed);
    let fixed_identity = doctor_check(&fixed_checks, "config_dir_identity");
    let fixed_config_file = doctor_check(&fixed_checks, "config_file");
    let fixed_download = doctor_check(&fixed_checks, "download_dir");

    assert_eq!(fixed_config_file["status"], "pass");
    assert_eq!(fixed_identity["status"], "pass");
    assert_eq!(fixed_identity["fixed"].as_bool(), Some(true));
    assert_eq!(
        file_mode(&identity_path),
        0o600,
        "doctor --fix must chmod identity.json to 0600"
    );

    assert_eq!(fixed_download["status"], "pass");
    assert_eq!(fixed_download["fixed"].as_bool(), Some(true));
    assert!(
        missing_download.is_dir(),
        "doctor --fix must create download dir {}",
        missing_download.display()
    );
}

fn seed_uninstall_prefix() -> (TempDir, Vec<PathBuf>) {
    let prefix = tempfile::tempdir().expect("create temp install prefix");
    let relative_paths = [
        "bin/taildrop",
        "bin/taildrop-app",
        "share/applications/taildrop.desktop",
        "share/icons/hicolor/scalable/apps/taildrop.svg",
    ];
    let files = relative_paths
        .iter()
        .map(|relative| {
            let path = prefix.path().join(relative);
            fs::create_dir_all(path.parent().expect("target has parent"))
                .expect("create prefix subdir");
            fs::write(&path, b"dummy taildrop install file").expect("write dummy install file");
            path
        })
        .collect();
    (prefix, files)
}

fn seed_uninstall_config() -> (TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("create temp config root");
    let config_dir = root.path().join("taildrop-config");
    fs::create_dir_all(&config_dir).expect("create temp config dir");
    fs::write(config_dir.join("identity.json"), b"{}").expect("seed temp identity.json");
    (root, config_dir)
}

fn json_string_array(value: &Value, field: &str) -> Vec<String> {
    value[field]
        .as_array()
        .unwrap_or_else(|| panic!("expected JSON array field {field:?} in {value}"))
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_else(|| panic!("expected string entry in {field:?}: {entry}"))
                .to_string()
        })
        .collect()
}

#[test]
fn uninstall_dry_run_json_reports_targets_and_preserves_files() {
    let env = TestEnv::new();
    let home = tempfile::tempdir().expect("create isolated HOME tempdir");
    let (prefix, files) = seed_uninstall_prefix();
    let (_config_root, config_dir) = seed_uninstall_config();

    let run = |args: &[&str]| -> Output {
        env.cmd()
            .env("HOME", home.path())
            .env("TAILDROP_PREFIX", prefix.path())
            .env_remove("TAILDROP_CONFIG_DIR")
            .arg("--config-dir")
            .arg(&config_dir)
            .args(args)
            .output()
            .expect("run taildrop uninstall")
    };

    let dry_output = run(&["uninstall", "--dry-run", "--json"]);
    assert!(
        dry_output.status.success(),
        "uninstall --dry-run should exit 0, stderr={}",
        String::from_utf8_lossy(&dry_output.stderr)
    );
    let dry = json_stdout(&dry_output);
    assert_eq!(dry["action"], "uninstall");
    assert_eq!(dry["dry_run"].as_bool(), Some(true));
    assert_eq!(dry["purge"].as_bool(), Some(false));
    assert_eq!(dry["service_removed"].as_bool(), Some(false));
    let would_remove = json_string_array(&dry, "would_remove");
    for file in &files {
        let expected = file.display().to_string();
        assert!(
            would_remove.contains(&expected),
            "dry-run would_remove missing {expected:?}: {would_remove:?}"
        );
    }
    assert!(json_string_array(&dry, "removed").is_empty());
    assert_eq!(dry["config_preserved"].as_bool(), Some(true));
    assert_eq!(dry["config_removed"].as_bool(), Some(false));
    assert_eq!(dry["config_dir"], config_dir.display().to_string());
    for file in &files {
        assert!(
            file.exists(),
            "uninstall --dry-run must leave {} in place",
            file.display()
        );
    }
    assert!(config_dir.exists());

    let purge_output = run(&["uninstall", "--purge", "--dry-run", "--json"]);
    assert!(
        purge_output.status.success(),
        "uninstall --purge --dry-run should exit 0, stderr={}",
        String::from_utf8_lossy(&purge_output.stderr)
    );
    let purge = json_stdout(&purge_output);
    assert_eq!(purge["action"], "uninstall");
    assert_eq!(purge["dry_run"].as_bool(), Some(true));
    assert_eq!(purge["purge"].as_bool(), Some(true));
    let purge_would_remove = json_string_array(&purge, "would_remove");
    for file in &files {
        let expected = file.display().to_string();
        assert!(
            purge_would_remove.contains(&expected),
            "purge dry-run would_remove missing {expected:?}: {purge_would_remove:?}"
        );
    }
    let config_dir_display = config_dir.display().to_string();
    assert!(
        purge_would_remove.contains(&config_dir_display),
        "purge dry-run should include config dir {config_dir_display:?}: {purge_would_remove:?}"
    );
    assert!(json_string_array(&purge, "removed").is_empty());
    assert_eq!(purge["config_preserved"].as_bool(), Some(false));
    assert_eq!(purge["config_removed"].as_bool(), Some(false));
    for file in &files {
        assert!(
            file.exists(),
            "uninstall --purge --dry-run must leave {} in place",
            file.display()
        );
    }
    assert!(config_dir.join("identity.json").exists());
}

#[test]
fn uninstall_json_removes_prefix_files_and_keeps_config_dir() {
    let env = TestEnv::new();
    let home = tempfile::tempdir().expect("create isolated HOME tempdir");
    let (prefix, files) = seed_uninstall_prefix();
    let (_config_root, config_dir) = seed_uninstall_config();

    let output = env
        .cmd()
        .env("HOME", home.path())
        .env("TAILDROP_PREFIX", prefix.path())
        .env_remove("TAILDROP_CONFIG_DIR")
        .arg("--config-dir")
        .arg(&config_dir)
        .args(["uninstall", "--json"])
        .output()
        .expect("run taildrop uninstall");
    assert!(
        output.status.success(),
        "uninstall should exit 0, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = json_stdout(&output);
    assert_eq!(json["action"], "uninstall");
    assert_eq!(json["dry_run"].as_bool(), Some(false));
    assert_eq!(json["purge"].as_bool(), Some(false));
    assert_eq!(json["service_removed"].as_bool(), Some(false));
    let removed = json_string_array(&json, "removed");
    for file in &files {
        let expected = file.display().to_string();
        assert!(
            removed.contains(&expected),
            "uninstall removed list missing {expected:?}: {removed:?}"
        );
        assert!(
            !file.exists(),
            "uninstall should have removed {}",
            file.display()
        );
    }
    assert!(json_string_array(&json, "would_remove").is_empty());
    assert_eq!(json["config_preserved"].as_bool(), Some(true));
    assert_eq!(json["config_removed"].as_bool(), Some(false));
    assert_eq!(json["config_dir"], config_dir.display().to_string());
    assert!(
        config_dir.exists(),
        "uninstall without --purge must keep config dir"
    );
    assert_eq!(
        fs::read(config_dir.join("identity.json")).expect("config identity preserved"),
        b"{}"
    );
}

#[test]
fn pair_json_reports_port_device_id_and_address() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_LOCAL_IP", "100.64.1.42")
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["pair", "--port", "7444", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
    let json = json_stdout(assert.get_output());

    assert_eq!(json["port"].as_u64(), Some(7444));
    let device_id = json["device_id"].as_str().expect("device_id string");
    assert_eq!(device_id.len(), 16);
    assert!(device_id.chars().all(|c| c.is_ascii_hexdigit()));
    let addr = json["addr"].as_str().expect("addr string");
    assert!(
        addr.ends_with(":7444"),
        "pair addr should end with :7444, got {addr:?}"
    );
    let parsed: SocketAddr = addr
        .parse()
        .expect("pair addr must be a valid socket address");
    assert_eq!(parsed.port(), 7444);
    assert_eq!(json["os"], current_os());
    assert!(
        json["device_name"]
            .as_str()
            .is_some_and(|name| !name.is_empty()),
        "pair JSON should include a non-empty device_name"
    );
}

#[test]
fn pair_plain_piped_stdout_is_single_address_line() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_LOCAL_IP", "100.64.1.42")
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["pair", "--port", "7444"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout must be UTF-8");
    assert!(
        stdout.ends_with('\n'),
        "piped pair stdout should end with newline: {stdout:?}"
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "piped pair stdout should be a single line: {stdout:?}"
    );
    let addr = lines[0].trim_end();
    assert!(
        addr.ends_with(":7444"),
        "piped pair address should end with :7444, got {addr:?}"
    );
    let parsed: SocketAddr = addr
        .parse()
        .expect("piped pair output must be a socket address");
    assert_eq!(parsed.port(), 7444);
}

#[test]
fn pair_table_renders_unicode_qr_and_address() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_LOCAL_IP", "100.64.1.42")
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["pair", "--port", "7444", "--format", "table"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout must be UTF-8");
    assert!(
        stdout.contains("Address"),
        "table pair output missing Address: {stdout:?}"
    );
    assert!(
        stdout.contains(":7444"),
        "table pair output missing :7444: {stdout:?}"
    );
    assert!(
        stdout.chars().any(|c| matches!(c, '▀' | '▄' | '█')),
        "table pair output missing Unicode QR block characters: {stdout:?}"
    );
}

#[test]
fn pair_table_no_qr_prints_address_without_qr_blocks() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .env("TAILDROP_LOCAL_IP", "100.64.1.42")
        .arg("--config-dir")
        .arg(env.config_dir())
        .args(["pair", "--port", "7444", "--format", "table", "--no-qr"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    let stdout = std::str::from_utf8(&assert.get_output().stdout).expect("stdout must be UTF-8");
    assert!(
        stdout.contains("Address"),
        "pair --no-qr output missing Address: {stdout:?}"
    );
    assert!(
        stdout.contains(":7444"),
        "pair --no-qr output missing :7444: {stdout:?}"
    );
    assert!(
        !stdout.chars().any(|c| matches!(c, '▀' | '▄' | '█')),
        "pair --no-qr output must not contain QR blocks: {stdout:?}"
    );
}

async fn start_ephemeral_node(
    config_dir: PathBuf,
    download_dir: PathBuf,
    device_name: &str,
    auto_accept_default: bool,
) -> TaildropNode {
    TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        config_dir,
        download_dir,
        device_name: Some(device_name.into()),
        auto_accept_default,
        auto_accept_from_config: false,
        ephemeral_identity: true,
        tailscale_discovery: false,
    })
    .await
    .expect("start ephemeral test node")
}

fn isolated_child_command(env: &TestEnv) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_taildrop"));
    cmd.env("TAILDROP_CONFIG_DIR", env.config_dir())
        .env("TAILDROP_DOWNLOAD_DIR", env.download_dir())
        .env("PATH", env.config_dir())
        .env("NO_COLOR", "1")
        .env_remove("RUST_LOG")
        .env_remove("TAILDROP_LOG")
        .env_remove("TAILDROP_PORT")
        .env_remove("TAILDROP_AUTO_ACCEPT")
        .env_remove("TAILDROP_DEFAULT_PEER")
        .env_remove("TAILDROP_DEVICE_NAME")
        .env_remove("TAILDROP_LOCAL_IP")
        .env_remove("TAILDROP_SOCKET")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd
}

fn free_local_port() -> u16 {
    let listener =
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral local port");
    listener.local_addr().expect("local addr").port()
}

async fn wait_for_tcp_listener(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            // The receiver announces itself right after subscribing; give it a brief
            // moment so no early offer event can be missed.
            tokio::time::sleep(Duration::from_millis(100)).await;
            return;
        }
        assert!(
            Instant::now() < deadline,
            "process did not start listening on {addr} within 5s"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn an_unreadable_file_is_a_usage_error_not_an_unreachable_peer() {
    let env = TestEnv::new();
    let file = env.download_dir().join("secret");
    fs::write(&file, "x").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&file).is_ok() {
        return; // root can read it anyway
    }
    env.cmd()
        .args(["send", "127.0.0.1:1"])
        .arg(&file)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("unreadable"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_reject_all_handles_offers_left_out_of_the_listing() {
    let env = TestEnv::new();
    let receiver = start_ephemeral_node(
        env.config_dir().to_path_buf(),
        env.download_dir().to_path_buf(),
        "receiver",
        false,
    )
    .await;
    let socket = env.config_dir().join("control.sock");
    let _handle = start_control_server(receiver.clone(), socket.clone())
        .await
        .expect("start control server");
    let sender_env = TestEnv::new();
    let sender = start_ephemeral_node(
        sender_env.config_dir().to_path_buf(),
        sender_env.download_dir().to_path_buf(),
        "sender",
        false,
    )
    .await;
    // Five of these exceed the 8 MiB a listing can hold.
    for _ in 0..5 {
        sender
            .send_text(
                receiver.listen_addr,
                "receiver".into(),
                "a".repeat(1_900_000),
            )
            .await
            .expect("send large text");
    }

    let reject_all = |extra: &[&str]| {
        let assert = env
            .cmd()
            .args(["inbox", "reject", "--all", "--json", "--socket"])
            .arg(&socket)
            .args(extra)
            .assert()
            .success();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        (json_stdout(assert.get_output())["count"].as_u64(), stderr)
    };
    let (count, stderr) = reject_all(&["--dry-run"]);
    assert_eq!(count, Some(4));
    assert!(stderr.contains("1 more pending"), "{stderr}");
    assert_eq!(reject_all(&[]), (Some(5), String::new()));
    assert!(receiver.pending_incoming().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_control_socket_status_inbox_and_history_end_to_end() {
    let receiver_env = TestEnv::new();
    let receiver = start_ephemeral_node(
        receiver_env.config_dir().to_path_buf(),
        receiver_env.download_dir().to_path_buf(),
        "daemon-receiver",
        false,
    )
    .await;
    let socket_path = receiver_env.config_dir().join("control.sock");
    let handle = start_control_server(receiver.clone(), socket_path.clone())
        .await
        .expect("start control server");

    let config_arg = receiver_env
        .config_dir()
        .to_str()
        .expect("UTF-8 config dir");
    let socket_arg = socket_path.to_str().expect("UTF-8 socket path");

    // `status` sees the running daemon and an empty inbox.
    let assert = receiver_env
        .cmd()
        .args([
            "status",
            "--config-dir",
            config_arg,
            "--socket",
            socket_arg,
            "--json",
        ])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
    let status = json_stdout(assert.get_output());
    assert_eq!(status["daemon_running"].as_bool(), Some(true));
    assert_eq!(status["pending_inbox"].as_u64(), Some(0));
    assert_eq!(status["daemon_addr"], receiver.listen_addr.to_string());

    // Send a text offer from a second node; it stays pending because auto-accept is off.
    let sender_env = TestEnv::new();
    let sender = start_ephemeral_node(
        sender_env.config_dir().to_path_buf(),
        sender_env.download_dir().to_path_buf(),
        "daemon-sender",
        false,
    )
    .await;
    let response = sender
        .send_text(
            receiver.listen_addr,
            "daemon-receiver".into(),
            "pending text".into(),
        )
        .await
        .expect("send pending text offer");
    assert_eq!(response.status, OfferStatus::Pending);
    let offer_id = response.offer_id;
    let offer_id_str = offer_id.to_string();
    let prefix = &offer_id_str[..8];

    let list_inbox = || -> Value {
        let assert = receiver_env
            .cmd()
            .args([
                "inbox",
                "list",
                "--config-dir",
                config_arg,
                "--socket",
                socket_arg,
                "--json",
            ])
            .assert()
            .success();
        json_stdout(assert.get_output())
    };

    // The pending offer is listed with its offer_id.
    let inbox = list_inbox();
    let entries = inbox.as_array().expect("inbox JSON array");
    assert_eq!(entries.len(), 1, "expected one pending offer: {inbox}");
    assert_eq!(entries[0]["offer_id"].as_str(), Some(offer_id_str.as_str()));

    // Dry-run accept reports the match but leaves the inbox untouched.
    let assert = receiver_env
        .cmd()
        .args([
            "inbox",
            "accept",
            prefix,
            "--dry-run",
            "--config-dir",
            config_arg,
            "--socket",
            socket_arg,
            "--json",
        ])
        .assert()
        .success();
    let dry = json_stdout(assert.get_output());
    assert_eq!(dry["action"], "accept");
    assert_eq!(dry["dry_run"].as_bool(), Some(true));
    assert_eq!(dry["offer_id"].as_str(), Some(offer_id_str.as_str()));
    assert_eq!(dry["count"].as_u64(), Some(1));
    let inbox = list_inbox();
    assert_eq!(
        inbox.as_array().expect("inbox JSON array").len(),
        1,
        "dry-run accept must not remove the pending offer: {inbox}"
    );

    // Accepting by 8-char prefix removes it from the inbox.
    let assert = receiver_env
        .cmd()
        .args([
            "inbox",
            "accept",
            prefix,
            "--config-dir",
            config_arg,
            "--socket",
            socket_arg,
            "--json",
        ])
        .assert()
        .success();
    let accepted = json_stdout(assert.get_output());
    assert_eq!(accepted["action"], "accept");
    assert_eq!(accepted["dry_run"].as_bool(), Some(false));
    assert_eq!(accepted["offer_id"].as_str(), Some(offer_id_str.as_str()));
    assert_eq!(accepted["count"].as_u64(), Some(1));
    assert_eq!(list_inbox(), serde_json::json!([]));

    // Wait for the node's background record task to mark the accepted offer completed.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let completed = receiver.records().await.iter().any(|record| {
                record.offer_id == offer_id && record.status == DropStatus::Completed
            });
            if completed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("receiver history record should become completed");

    let assert = receiver_env
        .cmd()
        .args([
            "history",
            "--config-dir",
            config_arg,
            "--socket",
            socket_arg,
            "--json",
        ])
        .assert()
        .success();
    let history = json_stdout(assert.get_output());
    let records = history.as_array().expect("history JSON array");
    let record = records
        .iter()
        .find(|record| record["offer_id"].as_str() == Some(offer_id_str.as_str()))
        .unwrap_or_else(|| panic!("history should list accepted offer {offer_id_str}: {history}"));
    assert_eq!(record["direction"], "incoming");
    assert_eq!(record["status"], "completed");

    handle.shutdown();
    assert!(!socket_path.exists());
}

#[test]
fn inbox_and_history_without_running_daemon_exit_with_code_6() {
    let env = TestEnv::new();
    let missing_socket = env.config_dir().join("missing-control.sock");
    assert!(!missing_socket.exists());
    let missing_arg = missing_socket.to_str().expect("UTF-8 socket path");

    let inbox_assert = env
        .cmd()
        .args(["inbox", "--socket", missing_arg, "--json"])
        .assert()
        .failure()
        .code(6)
        .stdout(predicate::str::is_empty());
    let output = inbox_assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "unavailable");

    let history_assert = env
        .cmd()
        .args(["history", "--socket", missing_arg, "--json"])
        .assert()
        .failure()
        .code(6)
        .stdout(predicate::str::is_empty());
    let output = history_assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "unavailable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_stdout_writes_exact_text_bytes() {
    let receive_env = TestEnv::new();
    let port = free_local_port();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let addr_arg = addr.to_string();

    let child = isolated_child_command(&receive_env)
        .args([
            "receive",
            "--bind",
            &addr_arg,
            "--stdout",
            "--timeout",
            "10",
        ])
        .kill_on_drop(true)
        .spawn()
        .expect("spawn taildrop receive");
    wait_for_tcp_listener(addr).await;

    let sender_env = TestEnv::new();
    let sender = start_ephemeral_node(
        sender_env.config_dir().to_path_buf(),
        sender_env.download_dir().to_path_buf(),
        "receive-text-sender",
        false,
    )
    .await;
    let text = "exact raw text\nwith two lines ✓";
    let response = sender
        .send_text(addr, "receiver".into(), text.to_string())
        .await
        .expect("send text to receive process");
    assert_eq!(response.status, OfferStatus::Accepted);

    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("receive should exit after text")
        .expect("wait for receive process");
    assert!(
        output.status.success(),
        "receive --stdout failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, text.as_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_stdout_writes_exact_file_bytes() {
    let receive_env = TestEnv::new();
    let port = free_local_port();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let addr_arg = addr.to_string();

    let child = isolated_child_command(&receive_env)
        .args([
            "receive",
            "--bind",
            &addr_arg,
            "--stdout",
            "--timeout",
            "10",
        ])
        .kill_on_drop(true)
        .spawn()
        .expect("spawn taildrop receive");
    wait_for_tcp_listener(addr).await;

    let sender_env = TestEnv::new();
    let sender = start_ephemeral_node(
        sender_env.config_dir().to_path_buf(),
        sender_env.download_dir().to_path_buf(),
        "receive-file-sender",
        false,
    )
    .await;
    let source_dir = tempfile::tempdir().expect("create source tempdir");
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let src = source_dir.path().join("payload.bin");
    fs::write(&src, &payload).expect("write source payload");

    let response = sender
        .send_files(addr, "receiver".into(), vec![src])
        .await
        .expect("send file to receive process");
    assert_eq!(response.status, OfferStatus::Accepted);

    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("receive should exit after file")
        .expect("wait for receive process");
    assert!(
        output.status.success(),
        "receive --stdout failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, payload);
}

#[test]
fn receive_times_out_with_exit_code_5() {
    let env = TestEnv::new();
    let assert = env
        .cmd()
        .args([
            "receive",
            "--bind",
            "127.0.0.1:0",
            "--timeout",
            "1",
            "--json",
        ])
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .code(5)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "timeout");
}

#[test]
fn cli_search_finds_commands_by_intent() {
    let env = TestEnv::new();

    let assert = env
        .cmd()
        .args(["cli", "search", "qr", "--json"])
        .assert()
        .success();
    let hits = json_stdout(assert.get_output());
    let names: Vec<&str> = hits
        .as_array()
        .expect("search JSON array")
        .iter()
        .filter_map(|hit| hit["name"].as_str())
        .collect();
    assert!(
        names.contains(&"taildrop pair"),
        "search for 'qr' should match taildrop pair: {names:?}"
    );

    let assert = env
        .cmd()
        .args(["cli", "search", "accept pending", "--json"])
        .assert()
        .success();
    let hits = json_stdout(assert.get_output());
    let names: Vec<&str> = hits
        .as_array()
        .expect("search JSON array")
        .iter()
        .filter_map(|hit| hit["name"].as_str())
        .collect();
    assert!(
        names.contains(&"taildrop inbox accept"),
        "search for 'accept pending' should match taildrop inbox accept: {names:?}"
    );
}

#[test]
fn schema_send_describes_args_and_unknown_command_exits_2() {
    let env = TestEnv::new();

    let assert = env
        .cmd()
        .args(["schema", "send", "--json"])
        .assert()
        .success();
    let schema = json_stdout(assert.get_output());
    assert_eq!(schema["name"], "taildrop send");
    assert_eq!(schema["path"], serde_json::json!(["taildrop", "send"]));
    let arg_ids: Vec<&str> = schema["args"]
        .as_array()
        .expect("schema args array")
        .iter()
        .filter_map(|arg| arg["id"].as_str())
        .collect();
    assert!(
        arg_ids.contains(&"text"),
        "schema send args missing text: {arg_ids:?}"
    );
    assert!(
        arg_ids.contains(&"filename"),
        "schema send args missing filename: {arg_ids:?}"
    );

    let assert = env
        .cmd()
        .args(["schema", "nonexistent", "--json"])
        .assert()
        .failure()
        .code(2)
        .stdout(predicate::str::is_empty());
    let output = assert.get_output();
    let stderr = std::str::from_utf8(&output.stderr).expect("stderr UTF-8");
    let envelope = json_error_envelope(stderr);
    assert_eq!(envelope["error"]["code"], "usage_error");
}

#[test]
fn app_dry_run_json_reports_command_without_spawning() {
    let env = TestEnv::new();
    let fake_bin_dir = tempfile::tempdir().expect("create fake bin tempdir");
    let fake_app = fake_bin_dir.path().join("taildrop-app");
    fs::write(&fake_app, b"#!/bin/sh\nexit 0\n").expect("write fake taildrop-app");
    fs::set_permissions(&fake_app, fs::Permissions::from_mode(0o755))
        .expect("chmod fake taildrop-app");

    let assert = env
        .cmd()
        .env("PATH", fake_bin_dir.path())
        .args(["app", "--dry-run", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
    let json = json_stdout(assert.get_output());
    assert_eq!(json["action"], "app");
    assert_eq!(json["dry_run"].as_bool(), Some(true));
    assert_eq!(json["spawned"].as_bool(), Some(false));
    assert!(json["pid"].is_null());
    let binary = json["binary"].as_str().expect("binary string");
    assert!(
        binary.ends_with("taildrop-app"),
        "unexpected app binary path: {binary:?}"
    );
    let command = json["command"].as_str().expect("command string");
    assert!(
        command.contains("taildrop-app"),
        "unexpected app command line: {command:?}"
    );
}
