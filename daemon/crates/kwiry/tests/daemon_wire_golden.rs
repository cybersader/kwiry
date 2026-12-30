// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: MIT OR Apache-2.0
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin;
use kwiry_core::{DaemonState, DaemonStatus};
use serde_json::Value;
use tempfile::tempdir;

const FIXED_GENERATION: &str = "0000000000000000-00000000";
const FIXED_TIMESTAMP: &str = "2026-01-01T00:00:00Z";
const FIXED_FINGERPRINT: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const EXPECTED_FIXTURES: &[&str] = &[
    "error-invalid-query.json",
    "health.json",
    "search.json",
    "status.json",
];

struct RunningDaemon {
    child: Child,
    address: String,
}

impl RunningDaemon {
    fn start(config: &Path, data: &Path) -> Self {
        let mut child = Command::new(cargo_bin("kwiry"))
            .arg("--config")
            .arg(config)
            .arg("--data-dir")
            .arg(data)
            .args(["serve", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kwiry daemon");
        let stdout = child.stdout.take().expect("daemon stdout");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let _ = tx.send(reader.read_line(&mut line).map(|_| line));
        });
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("daemon startup line within 30s")
            .expect("read daemon startup line");
        reader.join().expect("join stdout reader");
        assert!(
            line.starts_with("kwiry listening on http://"),
            "unexpected startup line: {line:?}"
        );
        let address = line
            .split("http://")
            .nth(1)
            .expect("address in startup line")
            .split(';')
            .next()
            .expect("address before separator")
            .trim()
            .to_owned();
        Self { child, address }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../clients/obsidian/test/fixtures/daemon-wire")
}

fn http_request(
    address: &str,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let body = body.unwrap_or_default();
    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&address.parse().unwrap(), timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    let auth = token
        .map(|value| format!("Authorization: Bearer {value}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, body.to_owned())
}

fn normalize_status(mut value: Value) -> Value {
    let object = value.as_object_mut().expect("status JSON object");
    if object.get("generation").is_some_and(Value::is_string) {
        object.insert(
            "generation".to_owned(),
            Value::String(FIXED_GENERATION.to_owned()),
        );
    }
    if object.get("last_sync").is_some_and(Value::is_string) {
        object.insert(
            "last_sync".to_owned(),
            Value::String(FIXED_TIMESTAMP.to_owned()),
        );
    }
    assert_eq!(
        object
            .get("extraction_policy_fingerprint")
            .and_then(Value::as_str),
        Some(kwiry_core::extraction_policy_fingerprint()),
        "status extraction_policy_fingerprint must match active build"
    );
    object.insert(
        "extraction_policy_fingerprint".to_owned(),
        Value::String(FIXED_FINGERPRINT.to_owned()),
    );
    if let Some(policy) = object
        .get_mut("extraction_policy")
        .and_then(Value::as_object_mut)
        && let Some(pdf) = policy.get_mut("pdf")
    {
        assert!(
            matches!(pdf.as_str(), Some("portable" | "enhanced")),
            "unexpected pdf extraction profile: {pdf}"
        );
        *pdf = Value::String("portable".to_owned());
    }
    if let Some(identities) = object
        .get_mut("format_identities")
        .and_then(Value::as_object_mut)
    {
        let expected = serde_json::to_value(kwiry_core::owned_format_identities()).unwrap();
        assert_eq!(
            Value::Object(identities.clone()),
            expected,
            "status format_identities must match active build"
        );
        for digest in identities.values_mut() {
            *digest = Value::String(FIXED_FINGERPRINT.to_owned());
        }
    }
    if let Some(vaults) = object.get_mut("vaults").and_then(Value::as_array_mut) {
        for vault in vaults {
            if let Some(vault_obj) = vault.as_object_mut()
                && vault_obj.get("last_sync").is_some_and(Value::is_string)
            {
                vault_obj.insert(
                    "last_sync".to_owned(),
                    Value::String(FIXED_TIMESTAMP.to_owned()),
                );
            }
        }
    }
    value
}

fn normalize_search(mut value: Value) -> Value {
    let object = value.as_object_mut().expect("search JSON object");
    assert_eq!(
        object
            .get("extraction_policy_fingerprint")
            .and_then(Value::as_str),
        Some(kwiry_core::extraction_policy_fingerprint()),
        "search extraction_policy_fingerprint must match active build"
    );
    object.insert(
        "extraction_policy_fingerprint".to_owned(),
        Value::String(FIXED_FINGERPRINT.to_owned()),
    );
    value
}

#[test]
fn real_daemon_wire_responses_match_goldens() {
    let temporary = tempdir().unwrap();
    let config = temporary.path().join("config.toml");
    let data = temporary.path().join("data");
    let vault = temporary.path().join("vault");
    fs::create_dir_all(vault.join("notes")).unwrap();
    fs::write(
        vault.join("notes/hello.md"),
        "---\ntitle: Golden Lantern\ntags:\n  - fixture\nstatus: active\n---\n# Overview\nThe heliograph golden fixture.\n",
    )
    .unwrap();

    let registered = Command::new(cargo_bin("kwiry"))
        .arg("--config")
        .arg(&config)
        .arg("--data-dir")
        .arg(&data)
        .args(["vault", "add", "--id", "notes", "--path"])
        .arg(&vault)
        .status()
        .unwrap();
    assert!(registered.success());

    let daemon = RunningDaemon::start(&config, &data);
    let token = fs::read_to_string(config.with_extension("token"))
        .unwrap()
        .trim()
        .to_owned();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status_body = loop {
        let (code, body) = http_request(&daemon.address, Some(&token), "GET", "/v0/status", None);
        if code == 200
            && let Ok(parsed) = serde_json::from_str::<DaemonStatus>(&body)
            && parsed.state == DaemonState::Ready
            && parsed.documents == 1
        {
            break body;
        }
        assert!(Instant::now() < deadline, "daemon did not reach Ready");
        thread::sleep(Duration::from_millis(100));
    };

    let (health_code, health_body) = http_request(&daemon.address, None, "GET", "/v0/health", None);
    assert_eq!(health_code, 200, "{health_body}");

    let (search_code, search_body) = http_request(
        &daemon.address,
        Some(&token),
        "POST",
        "/v0/search",
        Some(r#"{"q":"heliograph","mode":"lexical","limit":20}"#),
    );
    assert_eq!(search_code, 200, "{search_body}");

    let (error_code, error_body) = http_request(
        &daemon.address,
        Some(&token),
        "POST",
        "/v0/search",
        Some(r#"{"q":"   ","mode":"lexical","limit":20}"#),
    );
    assert_eq!(error_code, 400, "{error_body}");

    drop(daemon);

    let generated: [(&str, Value); 4] = [
        ("health.json", serde_json::from_str(&health_body).unwrap()),
        (
            "status.json",
            normalize_status(serde_json::from_str(&status_body).unwrap()),
        ),
        (
            "search.json",
            normalize_search(serde_json::from_str(&search_body).unwrap()),
        ),
        (
            "error-invalid-query.json",
            serde_json::from_str(&error_body).unwrap(),
        ),
    ];

    let regenerate = std::env::var_os("KWIRY_REGENERATE_GOLDENS").is_some_and(|v| v == "1");
    let directory = fixture_directory();
    if regenerate {
        fs::create_dir_all(&directory).expect("create daemon wire golden directory");
    }
    let expected_names: BTreeSet<String> = EXPECTED_FIXTURES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    if regenerate {
        for (name, value) in &generated {
            let mut json = serde_json::to_string_pretty(value).expect("serialize golden");
            json.push('\n');
            fs::write(directory.join(name), json).expect("write golden fixture");
        }
    }
    let actual_names: BTreeSet<String> = fs::read_dir(&directory)
        .expect("read daemon wire golden directory")
        .map(|entry| entry.expect("read entry"))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .map(|entry| entry.file_name().into_string().expect("UTF-8 file name"))
        .collect();
    assert_eq!(actual_names, expected_names, "daemon wire golden inventory");

    for (name, value) in generated {
        let mut json = serde_json::to_string_pretty(&value).expect("serialize golden");
        json.push('\n');
        let expected = fs::read_to_string(directory.join(name))
            .expect("read daemon wire golden")
            .replace("\r\n", "\n");
        let first_difference = expected.lines().zip(json.lines()).position(|(a, b)| a != b);
        assert!(
            expected == json,
            "daemon wire golden drift in {name} (first differing line: {:?}); \
             regenerate with KWIRY_REGENERATE_GOLDENS=1 and commit the JSON with the daemon change",
            first_difference.map(|line| line + 1)
        );
    }
}
