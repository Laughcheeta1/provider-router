//! Exercise the shipped executable and its local API from a separate client process.
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
const BIN: &str = env!("CARGO_BIN_EXE_provider-router");
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn cli(profile: &Path, args: &[&str]) -> Result<Value> {
    let output = Command::new(BIN)
        .arg("--data-dir")
        .arg(profile)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn saves_and_clears_the_document_extraction_limit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let show = ["network", "show"];
    assert!(cli(&profile, &show)?["document_extraction_limit"].is_null());
    cli(
        &profile,
        &["network", "set", "--document-extraction-limit", "2"],
    )?;
    assert_eq!(cli(&profile, &show)?["document_extraction_limit"], 2);

    let invalid = Command::new(BIN)
        .arg("--data-dir")
        .arg(&profile)
        .args(["network", "set", "--document-extraction-limit", "0"])
        .output()?;
    assert!(!invalid.status.success());
    assert_eq!(cli(&profile, &show)?["document_extraction_limit"], 2);

    cli(
        &profile,
        &["network", "set", "--clear-document-extraction-limit"],
    )?;
    assert!(cli(&profile, &show)?["document_extraction_limit"].is_null());
    Ok(())
}

#[test]
fn rejects_invalid_and_unassigned_bridge_hosts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let cases = [
        ("localhost", "invalid IP address"),
        ("0.0.0.0", "must be an RFC 1918"),
        ("8.8.8.8", "must be an RFC 1918"),
        ("127.0.0.1", "must be an RFC 1918"),
        ("fe80::1", "must be an RFC 1918"),
        (
            "fd4d:530d:76d4:2fb9::1407",
            if cfg!(target_os = "linux") {
                "not assigned to a local network interface"
            } else {
                "supported on Linux only"
            },
        ),
    ];
    for (host, message) in cases {
        let output = Command::new(BIN)
            .arg("--data-dir")
            .arg(&profile)
            .args(["network", "set", "--container-bridge-host", host])
            .output()?;
        assert!(!output.status.success(), "{host}");
        let error = String::from_utf8(output.stderr)?;
        assert!(error.contains(message), "{error}");
    }
    assert!(cli(&profile, &["network", "show"])?["container_bridge_host"].is_null());
    Ok(())
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn adds_and_removes_bridge_access_without_restarting_loopback() -> Result<()> {
    // Run this integration scenario where the Linux Docker bridge is visible.
    let Some(bridge_ip) = std::env::var_os("PROVIDER_ROUTER_TEST_DOCKER_BRIDGE_IP") else {
        return Ok(());
    };
    let bridge_ip: std::net::Ipv4Addr = bridge_ip.to_string_lossy().parse()?;
    let conflict = TcpListener::bind((bridge_ip, 0))?;
    let port = conflict.local_addr()?.port();
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    cli(&profile, &["network", "set", "--port", &port.to_string()])?;
    let mut server = Running(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(&profile)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()?;
    let loopback = format!("http://127.0.0.1:{port}");
    let bridge = format!("http://{bridge_ip}:{port}");
    let alias = format!("host.docker.internal:{port}");
    let first = wait_for_status(&profile, |status| status["endpoint"] == loopback).await?;
    let loopback_health = format!("{loopback}/health");
    assert_eq!(
        client
            .get(&loopback_health)
            .header("Host", &alias)
            .send()
            .await?
            .status(),
        403
    );
    let bridge_host = bridge_ip.to_string();
    cli(
        &profile,
        &["network", "set", "--container-bridge-host", &bridge_host],
    )?;
    assert_eq!(
        cli(&profile, &["network", "show"])?["container_bridge_host"],
        bridge_host
    );
    let unavailable = wait_for_status(&profile, |status| status["error"].is_string()).await?;
    assert!(
        unavailable["error"]
            .as_str()
            .unwrap()
            .contains("Docker bridge listener unavailable")
    );
    assert!(unavailable["container_bridge_endpoint"].is_null());
    assert_eq!(client.get(&loopback_health).send().await?.status(), 200);
    drop(conflict);
    let running = wait_for_status(&profile, |status| {
        status["container_bridge_endpoint"] == bridge
    })
    .await?;
    assert_eq!(running["endpoint"], loopback);
    assert!(running["error"].is_null());
    let bridge_health = format!("{bridge}/health");
    let ip_health = client
        .get(&bridge_health)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let local_health = client
        .get(&loopback_health)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(ip_health, local_health);
    assert_eq!(ip_health["instance_id"], first["instance_id"]);
    assert_eq!(ip_health["authentication_required"], false);
    let models = format!("{bridge}/v1/models");
    assert_eq!(
        client
            .get(&models)
            .header("Host", &alias)
            .send()
            .await?
            .status(),
        200
    );
    assert_eq!(
        client
            .get(&models)
            .header("Host", "unrelated.example")
            .send()
            .await?
            .status(),
        403
    );
    let rejected = client.get(&models).header("Origin", &bridge).send().await?;
    assert_eq!(rejected.status(), 403);
    assert_eq!(
        rejected.json::<Value>().await?["error"]["code"],
        "BROWSER_ORIGIN_REJECTED"
    );
    cli(
        &profile,
        &["network", "set", "--clear-container-bridge-host"],
    )?;
    let disabled = wait_for_status(&profile, |status| {
        status["container_bridge_endpoint"].is_null()
    })
    .await?;
    assert_eq!(disabled["endpoint"], loopback);
    assert!(disabled["network"]["container_bridge_host"].is_null());
    assert!(client.get(&bridge_health).send().await.is_err());
    assert_eq!(client.get(&loopback_health).send().await?.status(), 200);
    assert_eq!(
        client
            .get(&loopback_health)
            .header("Host", &alias)
            .send()
            .await?
            .status(),
        403
    );
    cli(&profile, &["stop"])?;
    assert!(server.0.wait()?.success());
    Ok(())
}
async fn wait_for_status(profile: &Path, ready: impl Fn(&Value) -> bool) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = cli(profile, &["status"])?;
            if ready(&status) {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn boot_recovers_when_the_configured_api_port_becomes_available() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let reservation = TcpListener::bind(("127.0.0.1", 0))?;
    let address = reservation.local_addr()?;
    drop(reservation);
    cli(
        &profile,
        &["network", "set", "--port", &address.port().to_string()],
    )?;
    let conflict = TcpListener::bind(address)?;
    let mut server = Running(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(&profile)
            .args(["__serve", "boot"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?,
    );

    let blocked = wait_for_status(&profile, |status| status["error"].is_string()).await?;
    assert!(blocked["endpoint"].is_null());
    drop(conflict);

    let endpoint = format!("http://{address}");
    let recovered = wait_for_status(&profile, |status| status["endpoint"] == endpoint).await?;
    assert!(recovered["error"].is_null());
    assert!(
        blocked["error"]
            .as_str()
            .unwrap()
            .contains(&address.to_string())
    );
    let health = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?
        .get(format!("{endpoint}/health"))
        .send()
        .await?;
    assert_eq!(health.status(), 200);
    cli(&profile, &["stop"])?;
    assert!(server.0.wait()?.success());
    Ok(())
}

#[tokio::test]
async fn applies_shared_client_and_network_settings_to_the_running_api() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let reservation = TcpListener::bind(("127.0.0.1", 0))?;
    let port = reservation.local_addr()?.port();
    drop(reservation);
    let idle = cli(&profile, &["status"])?;
    assert_eq!(idle["startup_mode"], "startup");
    assert!(idle["endpoint"].is_null());
    cli(
        &profile,
        &[
            "network",
            "set",
            "--port",
            &port.to_string(),
            "--require-key",
        ],
    )?;
    let mut server = Running(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(&profile)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let endpoint = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()?;
    let health_url = format!("{endpoint}/health");
    let health = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(response) = client.get(&health_url).send().await
                && response.status().is_success()
            {
                break response.json::<Value>().await;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await??;
    assert_eq!(health["instance_id"], idle["instance_id"]);
    assert_eq!(health["authentication_required"], true);
    let models = format!("{endpoint}/v1/models");
    assert_eq!(client.get(&models).send().await?.status(), 401);
    let grant = cli(&profile, &["clients", "create", "SDK client"])?;
    let token = grant["token"].as_str().unwrap();
    let id = grant["id"].as_str().unwrap();
    let active = client.get(&models).bearer_auth(token).send().await?;
    assert_eq!(active.status(), 200);
    assert_eq!(active.json::<Value>().await?["data"], serde_json::json!([]));
    let provider = cli(&profile, &["providers", "add", "codex"])?;
    let mut connection = provider.clone();
    connection["exposed"] = true.into();
    connection["models"] = serde_json::json!([{
        "id":"synthetic", "name":"Synthetic text model", "reasoning_efforts":[],
        "default_reasoning_effort":null, "context_window":64000, "max_output_tokens":2000,
        "tools":false, "structured_output":false, "input_modalities":["text"]
    }]);
    apply(
        &profile,
        serde_json::json!({"type":"save_connection", "connection":connection}),
    )?;
    let catalog: Value = client
        .get(&models)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let capabilities = &catalog["data"][0]["provider_router"];
    assert_eq!(capabilities["context_window"], 64_000);
    assert!(capabilities.get("max_output_tokens").is_none());

    let attachment = client.post(format!("{endpoint}/v1/attachment-checks"))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "model":format!("{}/synthetic", provider["id"].as_str().unwrap()),
            "messages":[{"role":"user","content":[{
                "type":"file","file":{"filename":"note.txt","file_data":"data:text/plain;base64,SGVsbG8h"}
            }]}]
        })).send().await?;
    assert_eq!(attachment.status(), 200);
    let check: Value = attachment.json().await?;
    assert_eq!(
        check["choices"][0]["message"]["content"],
        "Attachments fit the request."
    );
    assert_eq!(check["usage"]["total_tokens"], 0);

    let connectivity: Value = client
        .get(format!("{endpoint}/v1/connectivity"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(connectivity["file_references"], true);
    assert_eq!(connectivity["signed_file_uploads"], false);

    let import = || {
        client
            .post(format!("{endpoint}/v1/files"))
            .header("Content-Type", "multipart/form-data; boundary=router-test")
            .body(format!(
                concat!(
                    "--router-test\r\ncontent-disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n",
                    "--router-test\r\ncontent-disposition: form-data; name=\"file_url\"\r\n\r\nhttps://storage.example/note.txt?signature=test\r\n",
                    "--router-test\r\ncontent-disposition: form-data; name=\"filename\"\r\n\r\nnote.txt\r\n",
                    "--router-test\r\ncontent-disposition: form-data; name=\"sha256\"\r\n\r\n{}\r\n",
                    "--router-test--\r\n",
                ),
                "ab".repeat(32),
            ))
    };
    assert_eq!(import().send().await?.status(), 401);
    let rejected = import().bearer_auth(token).send().await?;
    assert_eq!(rejected.status(), 400);
    assert_eq!(
        rejected.json::<Value>().await?["error"]["code"],
        "INVALID_REQUEST"
    );
    for (path, payload) in [
        (
            "responses",
            serde_json::json!({
                "model":"synthetic",
                "input":[{"role":"user","content":[{
                    "type":"input_file","file_url":"https://storage.example/note.txt"
                }]}]
            }),
        ),
        (
            "inference",
            serde_json::json!({
                "model":"synthetic","connection_id":provider["id"],"request_id":uuid::Uuid::now_v7(),
                "messages":[{"role":"user","content":[{
                    "type":"file","file":{"file_url":"https://storage.example/note.txt?signature=test"}
                }]}]
            }),
        ),
    ] {
        let rejected = client
            .post(format!("{endpoint}/v1/{path}"))
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await?;
        assert_eq!(rejected.status(), 400);
        assert_eq!(
            rejected.json::<Value>().await?["error"]["code"],
            "INVALID_REQUEST"
        );
    }
    assert!(!profile.join("files").exists());

    let upload = || {
        client
            .post(format!("{endpoint}/v1/files"))
            .bearer_auth(token)
            .header("Content-Type", "multipart/form-data; boundary=router-test")
            .body(concat!(
                "--router-test\r\ncontent-disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n",
                "--router-test\r\ncontent-disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n",
                "content-type: text/plain\r\n\r\nHello\r\n--router-test--\r\n"
            ))
    };
    let stale: Value = upload().send().await?.error_for_status()?.json().await?;
    let stale_id = stale["id"].as_str().unwrap();
    client
        .delete(format!("{endpoint}/v1/files/{stale_id}"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?;
    let request_id = uuid::Uuid::now_v7().to_string();
    let check_reference = |file_id: &str| {
        client
            .post(format!("{endpoint}/v1/attachment-checks"))
            .bearer_auth(token)
            .header("X-Request-ID", &request_id)
            .json(&serde_json::json!({
                "model":format!("{}/synthetic", provider["id"].as_str().unwrap()),
                "messages":[{"role":"user","content":[{"type":"file","file":{"file_id":file_id}}]}]
            }))
    };
    let missing = check_reference(stale_id).send().await?;
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<Value>().await?["error"]["code"],
        "FILE_NOT_FOUND"
    );
    let replacement: Value = upload().send().await?.error_for_status()?.json().await?;
    let replacement_id = replacement["id"].as_str().unwrap();
    assert_ne!(replacement_id, stale_id);
    let retried = check_reference(replacement_id).send().await?;
    assert_eq!(retried.status(), 200);
    let duplicate = check_reference(replacement_id).send().await?;
    assert_eq!(duplicate.status(), 409);
    assert_eq!(
        duplicate.json::<Value>().await?["error"]["code"],
        "REQUEST_REPLAYED"
    );

    let clients = cli(&profile, &["clients", "list"])?;
    assert_eq!(clients[0]["name"], "SDK client");
    assert!(clients[0].get("token_hash").is_none());
    cli(&profile, &["clients", "revoke", id])?;
    assert_eq!(
        client
            .get(&models)
            .bearer_auth(token)
            .send()
            .await?
            .status(),
        401
    );
    let new_reservation = TcpListener::bind(("127.0.0.1", 0))?;
    let new_port = new_reservation.local_addr()?.port();
    drop(new_reservation);
    cli(
        &profile,
        &[
            "network",
            "set",
            "--port",
            &new_port.to_string(),
            "--no-require-key",
            "--origin",
            "https://example.com",
        ],
    )?;
    let new_models = format!("http://127.0.0.1:{new_port}/v1/models");
    let origin = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(response) = client
                .get(&new_models)
                .header("Origin", "https://example.com")
                .send()
                .await
            {
                break response;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await?;
    assert_eq!(origin.status(), 200);
    assert_eq!(
        origin.headers()["access-control-allow-origin"],
        "https://example.com"
    );
    assert_eq!(
        client
            .get(&new_models)
            .header("Origin", "https://other.example.com")
            .send()
            .await?
            .status(),
        403
    );
    cli(&profile, &["stop"])?;
    assert!(server.0.wait()?.success());
    assert!(cli(&profile, &["status"])?["endpoint"].is_null());
    Ok(())
}
fn apply(profile: &Path, command: Value) -> Result<()> {
    use std::io::Write;
    let mut child = Command::new(BIN)
        .arg("--data-dir")
        .arg(profile)
        .args(["settings", "apply"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&command)?)?;
    ensure!(child.wait()?.success(), "The settings command failed.");
    Ok(())
}
#[cfg(target_os = "linux")]
#[test]
fn stores_openrouter_credentials_without_printing_or_persisting_plaintext() -> Result<()> {
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let fake_key = "synthetic-openrouter-test-key";
    let mut child = Command::new(BIN)
        .arg("--data-dir")
        .arg(&profile)
        .args(["providers", "add", "openrouter", "--key-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    child.stdin.take().unwrap().write_all(fake_key.as_bytes())?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let providers = cli(&profile, &["providers", "list"])?;
    assert_eq!(providers[0]["method"], "openrouter_http");
    assert!(!String::from_utf8(output.stdout)?.contains(fake_key));
    assert!(!std::fs::read_to_string(profile.join("router.json"))?.contains(fake_key));
    Ok(())
}

#[test]
fn toggles_expose_all_models_via_cli_while_preserving_selected_models() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let added = cli(&profile, &["providers", "add", "codex"])?;
    let id = added["id"].as_str().unwrap().to_owned();
    assert_eq!(added["expose_all_models"], false);

    let mut connection = added.clone();
    connection["models"] = serde_json::json!([{
        "id": "gpt-manual",
        "name": "GPT Manual",
        "reasoning_efforts": ["low"],
        "default_reasoning_effort": "low",
        "context_window": 128000,
        "tools": true,
        "structured_output": true,
        "input_modalities": ["text"]
    }]);
    apply(
        &profile,
        serde_json::json!({
            "type": "save_connection",
            "connection": connection,
            "api_key": null
        }),
    )?;

    let all = cli(&profile, &["providers", "expose-all", &id])?;
    assert_eq!(all["expose_all_models"], true);
    assert_eq!(all["models"][0]["id"], "gpt-manual");

    let selected = cli(&profile, &["providers", "expose-selected", &id])?;
    assert_eq!(selected["expose_all_models"], false);
    assert_eq!(selected["models"][0]["id"], "gpt-manual");
    Ok(())
}
