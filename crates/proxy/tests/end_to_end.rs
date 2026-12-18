use std::fs;
use std::io::Write;
use std::net::{SocketAddrV4, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use remote_ops_agent::service::handle_connection;
use remote_ops_agent::tools::jobs::JobManager;
use remote_ops_protocol::{
    BUILTIN_PSK, DEFAULT_MAX_CONTROL_BYTES, DEFAULT_MAX_TRANSFER_BYTES, FrameType,
    INTERNAL_PING_OPERATION, PROTOCOL_VERSION, RemoteRequest, RemoteResponse, Session,
    SessionOptions, hex_lower,
};
use remote_ops_proxy::client::RemoteClient;
use remote_ops_proxy::deployment::{self, SyncOptions};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BACKGROUND_JOB_TEST_ROLE: &str = "REMOTE_OPS_BACKGROUND_E2E_ROLE";

#[test]
fn background_job_output_survives_proxy_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let jobs = JobManager::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
        }
    });
    let program = std::env::current_exe().unwrap();
    let program = program.to_string_lossy().into_owned();
    let mut first_client = RemoteClient::new(
        address.to_string().parse().unwrap(),
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    let started = first_client
        .call(
            "process_start",
            json!({
                "program": program,
                "args": ["--exact", "background_job_end_to_end_helper", "--nocapture"],
                "env": {"REMOTE_OPS_BACKGROUND_E2E_ROLE": "1"},
                "timeout_ms": 5_000
            }),
        )
        .unwrap();
    let job_id = started["job_id"].as_u64().unwrap();
    assert_eq!(started["state"], "running");

    let system = first_client.call("system_info", json!({})).unwrap();
    assert!(!system["hostname"].as_str().unwrap().is_empty());
    assert!(system["os"].is_object());
    assert!(system["cpu"]["logical_cores"].as_u64().unwrap() > 0);
    assert!(system["network"]["interfaces"]["items"].is_array());
    assert!(system["filesystems"]["mounts"].is_array());
    assert!(system["time"]["unix_seconds"].as_u64().unwrap() > 0);
    assert!(system["time"]["iso"].as_str().unwrap().len() >= 19);
    assert!(system["toolchains"]["items"].is_array());

    let agent = first_client.call("agent_info", json!({})).unwrap();
    assert!(agent["runtime"]["started_at_iso"].as_str().unwrap().len() >= 19);

    let deadline = Instant::now() + Duration::from_secs(5);
    let first_output = loop {
        let output = first_client
            .call(
                "process_output",
                json!({"job_id":job_id,"stdout_cursor":0,"stderr_cursor":0}),
            )
            .unwrap();
        if output["stdout"].as_str().unwrap().contains("e2e-first") {
            break output;
        }
        assert!(
            Instant::now() < deadline,
            "first job output was not observed"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(first_output["state"], "running");
    let stdout_cursor = first_output["next_stdout_cursor"].as_u64().unwrap();
    let stderr_cursor = first_output["next_stderr_cursor"].as_u64().unwrap();
    drop(first_client);

    let mut second_client = RemoteClient::new(
        address.to_string().parse().unwrap(),
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    let finished = second_client
        .call("process_wait", json!({"job_id":job_id,"wait_ms":5_000}))
        .unwrap();
    assert_eq!(finished["state"], "exited");
    assert_eq!(finished["exit_code"], 6);
    let remaining = second_client
        .call(
            "process_output",
            json!({
                "job_id":job_id,
                "stdout_cursor":stdout_cursor,
                "stderr_cursor":stderr_cursor
            }),
        )
        .unwrap();
    assert!(remaining["stdout"].as_str().unwrap().contains("e2e-second"));
    assert!(remaining["stderr"].as_str().unwrap().contains("e2e-error"));
    assert_eq!(remaining["stdout_truncated"], false);
    assert_eq!(
        second_client
            .call("process_close", json!({"job_id":job_id}))
            .unwrap()["closed"],
        true
    );
    drop(second_client);
    server.join().unwrap();
}

#[test]
fn background_job_end_to_end_helper() {
    if std::env::var_os(BACKGROUND_JOB_TEST_ROLE).is_none() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "e2e-first").unwrap();
    stdout.flush().unwrap();
    thread::sleep(Duration::from_secs(1));
    writeln!(stdout, "e2e-second").unwrap();
    stdout.flush().unwrap();
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "e2e-error").unwrap();
    stderr.flush().unwrap();
    std::process::exit(6);
}

#[test]
fn binary_file_round_trip_crosses_multiple_chunks() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });

    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let source = local.path().join("source.bin");
    let remote_file = remote.path().join("remote.bin");
    let downloaded = local.path().join("downloaded.bin");
    let bytes: Vec<u8> = (0..150_000).map(|index| (index % 251) as u8).collect();
    fs::write(&source, &bytes).unwrap();

    {
        let mut client = RemoteClient::new(
            address.to_string().parse().unwrap(),
            Duration::from_secs(5),
            DEFAULT_MAX_TRANSFER_BYTES,
        );
        let upload = client
            .upload(
                &source.to_string_lossy(),
                &remote_file.to_string_lossy(),
                true,
                if cfg!(unix) { Some(0o750) } else { None },
                false,
            )
            .unwrap();
        assert_eq!(upload["bytes_transferred"], 150_000);
        assert_eq!(fs::read(&remote_file).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&remote_file).unwrap().permissions().mode() & 0o7777,
                0o750
            );
        }

        let stat = client.call("stat", json!({"path": remote_file})).unwrap();
        assert_eq!(stat["size"], 150_000);
        assert_eq!(stat["kind"], "file");
        let mode_str = stat["mode_str"].as_str().unwrap();
        assert_eq!(mode_str.len(), 10);
        assert!(mode_str.starts_with('-'));
        let iso = stat["mtime_iso"].as_str().unwrap().as_bytes();
        assert!(iso.len() >= 25, "unexpected mtime_iso length");
        assert_eq!(iso[4], b'-');
        assert_eq!(iso[7], b'-');
        assert_eq!(iso[10], b'T');
        assert_eq!(iso[13], b':');
        assert_eq!(iso[16], b':');
        assert!(iso[19] == b'+' || iso[19] == b'-');

        let download = client
            .download(
                &remote_file.to_string_lossy(),
                &downloaded.to_string_lossy(),
                true,
                false,
            )
            .unwrap();
        assert_eq!(download["bytes_transferred"], 150_000);
        assert_eq!(upload["sha256"], download["sha256"]);
        assert_eq!(fs::read(downloaded).unwrap(), bytes);
    }
    server.join().unwrap();
}

#[test]
fn resumable_transfers_verify_existing_prefixes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let source = local.path().join("source.bin");
    let remote_file = remote.path().join("remote.bin");
    let downloaded = local.path().join("downloaded.bin");
    let bytes: Vec<u8> = (0..180_000).map(|index| (index % 239) as u8).collect();
    fs::write(&source, &bytes).unwrap();
    let sha256 = hex_lower(Sha256::digest(&bytes));
    let upload_partial = remote.path().join(format!(
        ".remoteops-upload-remote.bin-{}.part",
        &sha256[..16]
    ));
    fs::write(&upload_partial, &bytes[..70_000]).unwrap();

    let mut client = RemoteClient::new(
        address.to_string().parse().unwrap(),
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    let upload = client
        .upload(
            &source.to_string_lossy(),
            &remote_file.to_string_lossy(),
            true,
            None,
            true,
        )
        .unwrap();
    assert_eq!(upload["resumed_from"], 70_000);
    assert_eq!(upload["bytes_transferred"], 110_000);
    assert_eq!(fs::read(&remote_file).unwrap(), bytes);

    let download_partial = local.path().join(".remoteops-download-downloaded.bin.part");
    fs::write(&download_partial, &bytes[..90_000]).unwrap();
    let download = client
        .download(
            &remote_file.to_string_lossy(),
            &downloaded.to_string_lossy(),
            true,
            true,
        )
        .unwrap();
    assert_eq!(download["resumed_from"], 90_000);
    assert_eq!(download["bytes_transferred"], 90_000);
    assert_eq!(download["sha256"], sha256);
    assert_eq!(fs::read(&downloaded).unwrap(), bytes);
    drop(client);
    server.join().unwrap();
}

#[test]
fn directory_sync_transfers_only_changes_and_retains_previous_tree() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    fs::create_dir_all(local.path().join("bin")).unwrap();
    fs::create_dir_all(local.path().join("ignored")).unwrap();
    fs::write(local.path().join("bin/app"), "v1").unwrap();
    fs::write(local.path().join("config"), "same").unwrap();
    fs::write(local.path().join("ignored/cache"), "skip").unwrap();
    let destination = remote.path().join("release");
    let options = || SyncOptions {
        excludes: vec!["ignored".to_string()],
        max_files: 100,
        max_total_bytes: 1024,
        max_depth: 8,
    };
    let mut client = RemoteClient::new(
        address.to_string().parse().unwrap(),
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    let first = deployment::sync_directory(
        &mut client,
        &local.path().to_string_lossy(),
        &destination.to_string_lossy(),
        options(),
    )
    .unwrap();
    assert_eq!(first["files_transferred"], 2);
    assert!(!destination.join("ignored").exists());

    fs::write(local.path().join("bin/app"), "v2").unwrap();
    let second = deployment::sync_directory(
        &mut client,
        &local.path().to_string_lossy(),
        &destination.to_string_lossy(),
        options(),
    )
    .unwrap();
    assert_eq!(second["files_transferred"], 1);
    assert_eq!(second["files_reused"], 1);
    assert_eq!(
        fs::read_to_string(destination.join("bin/app")).unwrap(),
        "v2"
    );
    let backup = second["backup_path"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(PathBuf::from(backup).join("bin/app")).unwrap(),
        "v1"
    );
    drop(client);
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn release_deployment_switches_atomically_and_rolls_back_failed_health() {
    use std::collections::BTreeMap;

    use remote_ops_protocol::CommandSpec;
    use remote_ops_proxy::deployment::DeployOptions;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    let local_v1 = tempfile::tempdir().unwrap();
    let local_v2 = tempfile::tempdir().unwrap();
    fs::write(local_v1.path().join("version"), "v1").unwrap();
    fs::write(local_v2.path().join("version"), "v2").unwrap();
    let remote = tempfile::tempdir().unwrap();
    let releases = remote.path().join("releases");
    let current = remote.path().join("current");
    let command = |program: &str| CommandSpec {
        program: program.to_string(),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        timeout_ms: 5_000,
    };
    let options = |local: &PathBuf, release_id: &str, health: &str| DeployOptions {
        local_path: local.to_string_lossy().into_owned(),
        releases_path: releases.to_string_lossy().into_owned(),
        current_path: current.to_string_lossy().into_owned(),
        release_id: release_id.to_string(),
        expected_arch: Some(std::env::consts::ARCH.to_string()),
        min_free_bytes: 0,
        dependencies: vec!["true".to_string()],
        stop: Some(command("true")),
        start: command("true"),
        health: command(health),
        rollback_start: Some(command("true")),
        sync: SyncOptions {
            excludes: Vec::new(),
            max_files: 100,
            max_total_bytes: 1024,
            max_depth: 8,
        },
    };
    let mut client = RemoteClient::new(
        address.to_string().parse().unwrap(),
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    let first = deployment::deploy_release(
        &mut client,
        options(&local_v1.path().to_path_buf(), "v1", "true"),
    )
    .unwrap();
    assert_eq!(first["status"], "deployed");
    let first_target = fs::read_link(&current).unwrap();
    assert_eq!(fs::read_to_string(current.join("version")).unwrap(), "v1");

    let second = deployment::deploy_release(
        &mut client,
        options(&local_v2.path().to_path_buf(), "v2", "false"),
    )
    .unwrap();
    assert_eq!(second["status"], "rolled_back");
    assert_eq!(second["rolled_back"], true);
    assert_eq!(fs::read_link(&current).unwrap(), first_target);
    assert_eq!(fs::read_to_string(current.join("version")).unwrap(), "v1");
    drop(client);
    server.join().unwrap();
}

#[test]
fn file_discovery_tools_cross_the_remote_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    let remote = tempfile::tempdir().unwrap();
    fs::create_dir_all(remote.path().join("src/nested")).unwrap();
    fs::write(
        remote.path().join("src/main.rs"),
        "first\nremote needle\nthird\n",
    )
    .unwrap();
    fs::write(remote.path().join("src/nested/lib.rs"), "no match\n").unwrap();

    {
        let mut client = RemoteClient::new(
            address.to_string().parse().unwrap(),
            Duration::from_secs(5),
            DEFAULT_MAX_TRANSFER_BYTES,
        );
        let lines = client
            .call(
                "read_file_lines",
                json!({
                    "path": remote.path().join("src/main.rs"),
                    "start_line": 2,
                    "end_line": 2
                }),
            )
            .unwrap();
        assert_eq!(lines["text"], "remote needle\n");

        let search = client
            .call(
                "grep",
                json!({"path":remote.path(),"pattern":"needle","glob":"*.rs"}),
            )
            .unwrap();
        assert_eq!(search["matches"].as_array().unwrap().len(), 1);
        assert_eq!(search["matches"][0]["path"], "src/main.rs");

        let listing = client
            .call(
                "list_files",
                json!({"path":remote.path(),"recursive":true,"pattern":"*.rs"}),
            )
            .unwrap();
        assert_eq!(listing["entries"].as_array().unwrap().len(), 2);
        assert_eq!(listing["entries"][0]["name"], "src/main.rs");
        assert_eq!(listing["entries"][1]["name"], "src/nested/lib.rs");
        for entry in listing["entries"].as_array().unwrap() {
            assert!(entry["mtime"].as_i64().is_some());
            assert!(entry["mtime_iso"].as_str().unwrap().len() >= 19);
            assert_eq!(entry["mode_str"].as_str().unwrap().len(), 10);
        }
    }
    server.join().unwrap();
}

#[test]
fn proxy_binary_speaks_mcp_stdio_without_connecting_for_discovery() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_remote-ops-proxy"))
        .args(["--timeout-ms", "100"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"remote_status","arguments":{}}})
    )
    .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 40);
    assert_eq!(
        lines[2]["result"]["structuredContent"]["address"],
        "192.168.43.106:8022"
    );
    assert_eq!(lines[2]["result"]["structuredContent"]["connected"], false);
    assert!(output.stderr.is_empty());
}

#[test]
fn batch_runs_readonly_tools_in_order_and_rejects_mutating_calls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });

    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("sample.txt"), b"payload").unwrap();
    let sample = root.path().join("sample.txt");

    let mut child = Command::new(env!("CARGO_BIN_EXE_remote-ops-proxy"))
        .args(["--timeout-ms", "100"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_remote","arguments":{"ip":"127.0.0.1","port":address.port()}}})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"batch","arguments":{"calls":[
            {"tool":"stat","arguments":{"path": sample}},
            {"tool":"list_files","arguments":{"path": root.path()}},
            {"tool":"agent_info","arguments":{}}
        ]}}})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"batch","arguments":{"calls":[
            {"tool":"write_text","arguments":{"path":"x.txt","content":"y"}}
        ]}}})
    )
    .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);

    assert_eq!(
        lines[1]["result"]["structuredContent"]["address"],
        format!("127.0.0.1:{}", address.port())
    );
    let results = &lines[2]["result"]["structuredContent"]["results"];
    assert_eq!(results.as_array().unwrap().len(), 3);
    assert_eq!(results[0]["tool"], "stat");
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[0]["result"]["size"], 7);
    assert_eq!(results[0]["result"]["kind"], "file");
    assert_eq!(results[1]["tool"], "list_files");
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[1]["result"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(results[2]["tool"], "agent_info");
    assert_eq!(results[2]["ok"], true);
    assert_eq!(results[2]["result"]["protocol_version"], PROTOCOL_VERSION);

    assert_eq!(lines[3]["error"]["code"], -32602);
    assert!(
        lines[3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not allowed in batch")
    );
    drop(root);
    server.join().unwrap();
}

#[test]
fn upload_rejection_before_chunks_remains_structured() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, 64, &jobs).unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("too-large.bin");
    let destination = directory.path().join("must-not-exist.bin");
    fs::write(&source, vec![0xabu8; 128]).unwrap();
    {
        let mut client = RemoteClient::new(
            address.to_string().parse().unwrap(),
            Duration::from_secs(5),
            DEFAULT_MAX_TRANSFER_BYTES,
        );
        let error = client
            .upload(
                &source.to_string_lossy(),
                &destination.to_string_lossy(),
                true,
                None,
                false,
            )
            .unwrap_err();
        assert_eq!(error.kind, "invalid_params");
        assert!(error.message.contains("transfer limit"));
        assert!(!destination.exists());
    }
    server.join().unwrap();
}

#[test]
fn agent_answers_internal_health_checks_without_exposing_an_mcp_tool() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    {
        let mut session = Session::connect(
            address,
            BUILTIN_PSK,
            SessionOptions::proxy(Duration::from_secs(2)),
            DEFAULT_MAX_CONTROL_BYTES,
        )
        .unwrap();
        session
            .send_json(
                FrameType::Request,
                1,
                &RemoteRequest {
                    operation: INTERNAL_PING_OPERATION.to_string(),
                    arguments: Value::Null,
                },
            )
            .unwrap();
        let response: RemoteResponse = session.receive_json(FrameType::Response, 1).unwrap();
        assert!(response.ok);
        assert_eq!(
            response.result.unwrap()["protocol_version"],
            PROTOCOL_VERSION
        );
    }
    server.join().unwrap();
}

#[test]
fn context_checked_patch_is_applied_over_the_remote_protocol() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let jobs = JobManager::new();
        handle_connection(stream, DEFAULT_MAX_TRANSFER_BYTES, &jobs).unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("remote.txt");
    let path_string = path.to_string_lossy().into_owned();
    fs::write(&path, "name = old\nenabled = true\n").unwrap();

    {
        let mut client = RemoteClient::new(
            address.to_string().parse().unwrap(),
            Duration::from_secs(5),
            DEFAULT_MAX_TRANSFER_BYTES,
        );
        let before = client
            .call("file_hash", json!({"path": path_string}))
            .unwrap()["digest"]
            .as_str()
            .unwrap()
            .to_string();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {path_string}\n@@\n-name = old\n+name = new\n enabled = true\n*** End Patch"
        );
        let result = client
            .call(
                "apply_patch",
                json!({"path":path_string,"patch":patch,"expected_sha256":before}),
            )
            .unwrap();
        assert_eq!(result["hunks_applied"], 1);
        assert_eq!(result["sha256_before"], before);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "name = new\nenabled = true\n"
        );

        let stale = client
            .call(
                "apply_patch",
                json!({"path":path_string,"patch":patch,"expected_sha256":before}),
            )
            .unwrap_err();
        assert_eq!(stale.kind, "invalid_params");
        assert!(stale.message.contains("does not match"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "name = new\nenabled = true\n"
        );
    }
    server.join().unwrap();
}

#[test]
fn remote_can_switch_between_authenticated_endpoints() {
    fn responder(listener: TcpListener, expected_request_ids: &[u64], marker: &'static str) {
        for expected_request_id in expected_request_ids {
            let (stream, _) = listener.accept().unwrap();
            let mut session = Session::accept(
                stream,
                BUILTIN_PSK,
                SessionOptions::agent(),
                DEFAULT_MAX_CONTROL_BYTES,
            )
            .unwrap();
            let request: RemoteRequest = session
                .receive_json(FrameType::Request, *expected_request_id)
                .unwrap();
            assert_eq!(request.operation, "marker");
            session
                .send_json(
                    FrameType::Response,
                    *expected_request_id,
                    &RemoteResponse::success(json!({"marker": marker})),
                )
                .unwrap();
        }
    }

    let first_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let first_address = first_listener.local_addr().unwrap();
    let first_remote: SocketAddrV4 = first_address.to_string().parse().unwrap();
    let first_server = thread::spawn(move || responder(first_listener, &[1, 2], "first"));
    let second_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let second_address = second_listener.local_addr().unwrap();
    let second_remote: SocketAddrV4 = second_address.to_string().parse().unwrap();
    let second_server = thread::spawn(move || responder(second_listener, &[3], "second"));

    let mut client = RemoteClient::new(
        first_remote,
        Duration::from_secs(5),
        DEFAULT_MAX_TRANSFER_BYTES,
    );
    assert_eq!(client.remote_status()["connected"], false);
    assert_eq!(client.call("marker", json!({})).unwrap()["marker"], "first");
    assert_eq!(client.remote_status()["connected"], true);

    // Re-pointing at the same address drops the cached session, so the next call
    // reconnects to the same endpoint.
    let unchanged = client
        .set_remote(*first_remote.ip(), first_remote.port(), None)
        .unwrap();
    assert_eq!(unchanged["connected"], false);
    assert_eq!(unchanged["address"], first_address.to_string());
    assert_eq!(unchanged["custom_psk"], false);
    assert_eq!(unchanged["psk_fallback"], false);
    assert_eq!(client.call("marker", json!({})).unwrap()["marker"], "first");

    let switched = client
        .set_remote(*second_remote.ip(), second_remote.port(), None)
        .unwrap();
    assert_eq!(switched["connected"], false);
    assert_eq!(switched["address"], second_address.to_string());
    assert_eq!(switched["custom_psk"], false);
    assert_eq!(switched["psk_fallback"], false);
    assert_eq!(
        client.call("marker", json!({})).unwrap()["marker"],
        "second"
    );

    first_server.join().unwrap();
    second_server.join().unwrap();
}

#[test]
fn stdio_proxy_rejects_cli_psk_and_supports_runtime_psk_and_fallback() {
    let rejected = Command::new(env!("CARGO_BIN_EXE_remote-ops-proxy"))
        .args(["--psk", "secret"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());

    let custom_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let custom_addr = custom_listener.local_addr().unwrap();
    let default_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let default_addr = default_listener.local_addr().unwrap();

    let custom_server = thread::spawn(move || {
        // 1. Default PSK probe fails authentication.
        let (stream, _) = custom_listener.accept().unwrap();
        assert!(
            Session::accept(
                stream,
                b"e2e-secret",
                SessionOptions::agent(),
                DEFAULT_MAX_CONTROL_BYTES,
            )
            .is_err()
        );
        // 2. Runtime set_remote with the matching PSK succeeds.
        let (stream, _) = custom_listener.accept().unwrap();
        let mut session = Session::accept(
            stream,
            b"e2e-secret",
            SessionOptions::agent(),
            DEFAULT_MAX_CONTROL_BYTES,
        )
        .unwrap();
        let frame = session.receive().unwrap();
        let request: RemoteRequest = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.operation, INTERNAL_PING_OPERATION);
        session
            .send_json(
                FrameType::Response,
                frame.request_id,
                &RemoteResponse::success(json!({
                    "name": "remote-ops-agent",
                    "runtime": {"instance_id": "custom-endpoint"},
                    "supported_operations": []
                })),
            )
            .unwrap();
    });

    let default_server = thread::spawn(move || {
        // 1. Wrong custom PSK fails authentication.
        let (stream, _) = default_listener.accept().unwrap();
        assert!(
            Session::accept(
                stream,
                BUILTIN_PSK,
                SessionOptions::agent(),
                DEFAULT_MAX_CONTROL_BYTES,
            )
            .is_err()
        );
        // 2. Automatic fallback to BUILTIN_PSK succeeds.
        let (stream, _) = default_listener.accept().unwrap();
        let mut session = Session::accept(
            stream,
            BUILTIN_PSK,
            SessionOptions::agent(),
            DEFAULT_MAX_CONTROL_BYTES,
        )
        .unwrap();
        let frame = session.receive().unwrap();
        let request: RemoteRequest = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.operation, INTERNAL_PING_OPERATION);
        session
            .send_json(
                FrameType::Response,
                frame.request_id,
                &RemoteResponse::success(json!({
                    "name": "remote-ops-agent",
                    "runtime": {"instance_id": "default-endpoint"},
                    "supported_operations": []
                })),
            )
            .unwrap();
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_remote-ops-proxy"))
        .args(["--remote", &custom_addr.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"remote_probe","arguments":{"timeout_ms":1000}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"set_remote","arguments":{"ip":"127.0.0.1","port":custom_addr.port(),"psk":"e2e-secret"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"remote_probe","arguments":{"timeout_ms":1000}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"set_remote","arguments":{"ip":"127.0.0.1","port":default_addr.port(),"psk":"wrong-secret"}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"remote_probe","arguments":{"timeout_ms":1000}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"remote_status","arguments":{}}}),
    ] {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 6);

    let first_probe = &lines[0]["result"]["structuredContent"];
    assert_eq!(first_probe["reachable"], false);
    assert_eq!(first_probe["custom_psk"], false);
    assert_eq!(first_probe["psk_fallback"], false);

    let set_custom = &lines[1]["result"]["structuredContent"];
    assert_eq!(set_custom["custom_psk"], true);
    assert_eq!(set_custom["psk_fallback"], false);

    let custom_probe = &lines[2]["result"]["structuredContent"];
    assert_eq!(custom_probe["reachable"], true);
    assert_eq!(custom_probe["custom_psk"], true);
    assert_eq!(custom_probe["psk_fallback"], false);
    assert_eq!(
        custom_probe["agent_info"]["runtime"]["instance_id"],
        "custom-endpoint"
    );

    let set_fallback_target = &lines[3]["result"]["structuredContent"];
    assert_eq!(set_fallback_target["custom_psk"], true);
    assert_eq!(set_fallback_target["psk_fallback"], false);

    let fallback_probe = &lines[4]["result"]["structuredContent"];
    assert_eq!(fallback_probe["reachable"], true);
    assert_eq!(fallback_probe["custom_psk"], false);
    assert_eq!(fallback_probe["psk_fallback"], true);
    assert_eq!(
        fallback_probe["agent_info"]["runtime"]["instance_id"],
        "default-endpoint"
    );

    let final_status = &lines[5]["result"]["structuredContent"];
    assert_eq!(final_status["custom_psk"], false);
    assert_eq!(final_status["psk_fallback"], true);

    custom_server.join().unwrap();
    default_server.join().unwrap();
}
