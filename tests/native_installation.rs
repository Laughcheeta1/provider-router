//! Exercise manual installation with the same executable commands used by the packages.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_provider-router");

struct Installation {
    temp: tempfile::TempDir,
    config: PathBuf,
    profile: PathBuf,
    executable: PathBuf,
}

impl Installation {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("config");
        let profile = temp.path().join("profile");
        let executable = temp.path().join("installed apps/provider-router");
        Ok(Self {
            temp,
            config,
            profile,
            executable,
        })
    }

    fn command(&self, binary: impl AsRef<Path>) -> Command {
        let mut command = Command::new(binary.as_ref());
        command
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_RUNTIME_DIR", self.temp.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-session", self.temp.path().display()),
            )
            .arg("--data-dir")
            .arg(&self.profile);
        command
    }

    fn setup(&self) -> Result<Output> {
        Ok(self
            .command(BIN)
            .arg("__install")
            .arg("--destination")
            .arg(&self.executable)
            .output()?)
    }

    fn settings(&self) -> Result<Vec<u8>> {
        Ok(fs::read(self.profile.join("router.json"))?)
    }

    fn status(&self) -> Result<Value> {
        let output = self.command(BIN).arg("status").output()?;
        success(&output)?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn set_unused_port(&self) -> Result<()> {
        let reservation = TcpListener::bind(("127.0.0.1", 0))?;
        let port = reservation.local_addr()?.port();
        drop(reservation);
        success(
            &self
                .command(BIN)
                .args(["network", "set", "--port", &port.to_string()])
                .output()?,
        )
    }

    fn serve(&self) -> Result<Running> {
        Ok(Running(
            self.command(&self.executable)
                .arg("serve")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()?,
        ))
    }

    async fn wait_for_endpoint(&self) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let status = self.status()?;
                if status["endpoint"].is_string() {
                    return Ok::<_, anyhow::Error>(status);
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        })
        .await?
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        let _ = self.command(BIN).arg("stop").output();
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn success(output: &Output) -> Result<()> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn fresh_install_and_live_upgrade_preserve_settings_and_startup() -> Result<()> {
    let install = Installation::new()?;
    install.set_unused_port()?;
    let before = install.settings()?;
    success(&install.setup()?)?;
    assert_eq!(install.settings()?, before);
    assert!(install.status()?["endpoint"].is_null());

    let services = install.config.join("systemd/user");
    let service = fs::read_dir(&services)?
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|value| value == "service")
        })
        .expect("startup service was registered")
        .path();
    assert!(fs::read_to_string(&service)?.contains(install.executable.to_str().unwrap()));

    let old = install.serve()?;
    let previous = install.wait_for_endpoint().await?;
    success(&install.setup()?)?;
    let current = install.wait_for_endpoint().await?;
    assert_eq!(current["endpoint"], previous["endpoint"]);
    assert_eq!(install.settings()?, before);
    drop(old);

    success(
        &install
            .command(&install.executable)
            .arg("__uninstall")
            .output()?,
    )?;
    assert!(install.status()?["endpoint"].is_null());
    assert!(!service.exists());
    assert_eq!(install.settings()?, before);
    Ok(())
}

#[tokio::test]
async fn public_uninstall_stops_the_router_and_preserves_profile_data() -> Result<()> {
    let install = Installation::new()?;
    install.set_unused_port()?;
    success(&install.setup()?)?;
    let before = install.settings()?;
    let _running = install.serve()?;
    install.wait_for_endpoint().await?;

    success(
        &install
            .command(&install.executable)
            .arg("--uninstall")
            .output()?,
    )?;

    assert!(!install.executable.exists());
    assert!(install.status()?["endpoint"].is_null());
    assert_eq!(install.settings()?, before);
    let startup = install.config.join("systemd/user");
    assert_eq!(
        fs::read_dir(startup.join("default.target.wants"))?.count(),
        0
    );
    assert_eq!(fs::read_dir(startup)?.count(), 1);
    Ok(())
}

#[test]
fn dev_uninstall_can_delete_router_data_from_a_custom_profile() -> Result<()> {
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    let install = Installation::new()?;
    fs::create_dir_all(install.executable.parent().unwrap())?;
    fs::copy(BIN, &install.executable)?;
    success(
        &install
            .command(&install.executable)
            .args(["startup", "startup"])
            .output()?,
    )?;
    fs::create_dir(install.profile.join("files"))?;
    let upload = install
        .profile
        .join("files")
        .join(format!("{}.upload", Uuid::now_v7()));
    let stored = serde_json::json!({
        "owner": Uuid::now_v7(),
        "filename": "attachment.txt",
        "bytes": 6,
        "created_at": 1,
        "expires_at": null,
    });
    fs::write(&upload, format!("{stored}\nupload"))?;
    let notes = install
        .profile
        .join("files")
        .join(format!("{}.upload", Uuid::now_v7()));
    fs::write(&notes, b"unrelated contents")?;
    fs::create_dir_all(install.profile.join("updates/notes"))?;
    fs::write(install.profile.join("updates/notes/plan.txt"), b"keep plan")?;
    let digest = hex::encode(Sha256::digest(b"downloaded executable"));
    let update = install
        .profile
        .join("updates")
        .join(format!("router-0.1.1-{digest}"));
    fs::write(&update, b"downloaded executable")?;
    let update_state = install.profile.join("updates/state.json");
    fs::write(
        &update_state,
        br#"{"highest":"0.1.1","active":null,"previous":null}"#,
    )?;
    fs::write(install.profile.join("personal.txt"), b"keep me")?;

    let missing_uninstall = install
        .command(&install.executable)
        .arg("--delete-user-data")
        .output()?;
    assert!(!missing_uninstall.status.success());
    assert!(install.profile.join("router.json").exists());

    success(
        &install
            .command(&install.executable)
            .args(["--uninstall", "--delete-user-data"])
            .output()?,
    )?;
    assert!(!install.executable.exists());
    assert!(!install.profile.join("router.json").exists());
    assert!(!upload.exists());
    assert!(!update.exists());
    assert!(!update_state.exists());
    assert_eq!(fs::read(&notes)?, b"unrelated contents");
    assert_eq!(
        fs::read(install.profile.join("updates/notes/plan.txt"))?,
        b"keep plan"
    );
    assert_eq!(fs::read(install.profile.join("personal.txt"))?, b"keep me");
    Ok(())
}

#[tokio::test]
async fn uninstall_stops_every_profile_using_that_executable() -> Result<()> {
    let install = Installation::new()?;
    install.set_unused_port()?;
    success(&install.setup()?)?;

    let mut additional = Installation::new()?;
    additional.config = install.config.clone();
    additional.executable = install.executable.clone();
    additional.set_unused_port()?;
    success(
        &additional
            .command(&install.executable)
            .args(["startup", "startup"])
            .output()?,
    )?;

    let mut other = Installation::new()?;
    other.config = install.config.clone();
    other.set_unused_port()?;
    success(&other.setup()?)?;

    let _first = install.serve()?;
    let _second = additional.serve()?;
    let _unrelated = other.serve()?;
    install.wait_for_endpoint().await?;
    additional.wait_for_endpoint().await?;
    let other_endpoint = other.wait_for_endpoint().await?;
    let first_settings = install.settings()?;
    let second_settings = additional.settings()?;

    let mut uninstaller = Installation::new()?;
    uninstaller.config = install.config.clone();
    success(
        &uninstaller
            .command(&install.executable)
            .arg("--uninstall")
            .output()?,
    )?;
    assert!(!uninstaller.profile.exists());
    assert!(!install.executable.exists());
    assert!(install.status()?["endpoint"].is_null());
    assert!(additional.status()?["endpoint"].is_null());
    assert_eq!(install.settings()?, first_settings);
    assert_eq!(additional.settings()?, second_settings);
    assert_eq!(other.status()?["endpoint"], other_endpoint["endpoint"]);
    assert!(other.executable.exists());

    let services = install.config.join("systemd/user");
    assert_eq!(
        fs::read_dir(services.join("default.target.wants"))?.count(),
        1
    );
    let unit = fs::read_dir(services)?
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().ends_with(".service"))
        .unwrap();
    assert!(fs::read_to_string(unit.path())?.contains(other.executable.to_str().unwrap()));
    Ok(())
}

#[tokio::test]
async fn unsuccessful_upgrade_restores_the_previous_executable_and_service() -> Result<()> {
    let install = Installation::new()?;
    install.set_unused_port()?;
    success(&install.setup()?)?;
    fs::OpenOptions::new()
        .append(true)
        .open(&install.executable)?
        .write_all(b"previous installation marker")?;
    let before = install.settings()?;
    let old = install.serve()?;
    let previous = install.wait_for_endpoint().await?;
    let services = install.config.join("systemd/user");
    fs::remove_dir_all(&services)?;
    fs::write(&services, b"force startup registration to fail")?;

    let failure = install.setup()?;
    assert!(!failure.status.success());
    assert!(
        String::from_utf8_lossy(&failure.stderr)
            .contains("Could not register Provider Router for startup")
    );
    assert!(fs::read(&install.executable)?.ends_with(b"previous installation marker"));
    let current = install.wait_for_endpoint().await?;
    assert_eq!(current["endpoint"], previous["endpoint"]);
    assert_eq!(install.settings()?, before);
    drop(old);
    Ok(())
}

#[test]
fn an_older_installer_leaves_a_newer_executable_in_place() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let install = Installation::new()?;
    fs::create_dir_all(install.executable.parent().unwrap())?;
    let newer = b"#!/bin/sh\nprintf 'provider-router 999.0.0\\n'\n";
    fs::write(&install.executable, newer)?;
    fs::set_permissions(&install.executable, fs::Permissions::from_mode(0o700))?;

    let failure = install.setup()?;
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("999.0.0 is newer"));
    assert_eq!(fs::read(&install.executable)?, newer);
    Ok(())
}

#[tokio::test]
async fn a_router_running_from_another_location_is_left_running() -> Result<()> {
    let install = Installation::new()?;
    install.set_unused_port()?;
    let mut original = Running(
        install
            .command(BIN)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let before = install.wait_for_endpoint().await?;

    let failure = install.setup()?;
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("running from another location"));
    assert!(original.0.try_wait()?.is_none());
    assert!(!install.executable.exists());
    assert_eq!(install.status()?["endpoint"], before["endpoint"]);
    Ok(())
}
