use std::fs;
use std::process::Command;

use serde::Deserialize;

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub os: OsReport,
    pub wifi: WifiReport,
}

#[derive(Clone, Debug, Default)]
pub struct OsReport {
    pub steamos: bool,
    pub version: Option<String>,
    pub build: Option<String>,
    pub branch: Option<String>,
    pub update_status: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct WifiReport {
    pub device: Option<String>,
    pub bssid: Option<String>,
    pub pinned: Option<String>,
    pub error: Option<String>,
}

struct WifiIdentity {
    uuid: String,
    device: String,
    bssid: String,
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    buildid: String,
}

pub fn scan() -> Report {
    Report {
        os: scan_os(),
        wifi: scan_wifi(),
    }
}

fn scan_os() -> OsReport {
    let release = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let steamos = release.lines().any(|line| line.trim() == "ID=steamos");
    let manifest = fs::read_to_string("/etc/steamos-atomupd/manifest.json")
        .ok()
        .and_then(|data| serde_json::from_str::<Manifest>(&data).ok());
    let branch = fs::read_to_string("/etc/steamos-atomupd/preferences.conf")
        .ok()
        .and_then(|data| {
            data.lines()
                .find_map(|line| line.trim().strip_prefix("Branch="))
                .map(str::to_owned)
        });
    let update_status = Command::new("atomupd-manager")
        .arg("get-update-status")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    OsReport {
        steamos,
        version: manifest.as_ref().map(|m| m.version.clone()),
        build: manifest.as_ref().map(|m| m.buildid.clone()),
        branch,
        update_status,
    }
}

fn scan_wifi() -> WifiReport {
    let Some(identity) = wifi_identity() else {
        return WifiReport {
            error: if cfg!(target_os = "linux") {
                Some("No active Wi-Fi connection found.".into())
            } else {
                Some("Wi-Fi checks are available on Linux only.".into())
            },
            ..WifiReport::default()
        };
    };
    let pinned = read_pinned_bssid(&identity.uuid).ok().flatten();
    WifiReport {
        device: Some(identity.device),
        bssid: Some(identity.bssid),
        pinned,
        error: None,
    }
}

fn wifi_identity() -> Option<WifiIdentity> {
    let out = Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "UUID,DEVICE,TYPE",
            "connection",
            "show",
            "--active",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let connections = String::from_utf8_lossy(&out.stdout);
    let (uuid, device) = connections.lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let uuid = parts.next()?;
        let device = parts.next()?;
        let kind = parts.next()?;
        (kind == "802-11-wireless").then(|| (uuid.to_owned(), device.to_owned()))
    })?;
    let link = Command::new("iw")
        .args(["dev", &device, "link"])
        .output()
        .ok()?;
    let link = String::from_utf8_lossy(&link.stdout);
    let bssid = link
        .lines()
        .find_map(|line| line.strip_prefix("Connected to "))
        .and_then(|rest| rest.split_whitespace().next())?
        .to_owned();
    Some(WifiIdentity {
        uuid,
        device,
        bssid,
    })
}

fn read_pinned_bssid(uuid: &str) -> Result<Option<String>, String> {
    let out = Command::new("nmcli")
        .args(["-g", "802-11-wireless.bssid", "connection", "show", uuid])
        .output()
        .map_err(|error| error.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let value = String::from_utf8_lossy(&out.stdout);
    let value = value.trim();
    Ok((!value.is_empty() && value != "--").then(|| value.to_owned()))
}

pub fn pin_wifi() -> Result<String, String> {
    let identity = wifi_identity().ok_or_else(|| "No active Wi-Fi connection found.".to_owned())?;
    privileged(
        "nmcli",
        &[
            "connection",
            "modify",
            &identity.uuid,
            "802-11-wireless.bssid",
            &identity.bssid,
        ],
    )?;
    privileged("nmcli", &["connection", "up", &identity.uuid])?;
    tracing::info!(
        device = identity.device,
        bssid = identity.bssid,
        "pinned Wi-Fi BSSID for background scan suppression"
    );
    Ok("Wi-Fi is locked to the current access point.".into())
}

pub fn unpin_wifi() -> Result<String, String> {
    let identity = wifi_identity().ok_or_else(|| "No active Wi-Fi connection found.".to_owned())?;
    privileged(
        "nmcli",
        &[
            "connection",
            "modify",
            &identity.uuid,
            "802-11-wireless.bssid",
            "",
        ],
    )?;
    privileged("nmcli", &["connection", "up", &identity.uuid])?;
    Ok("Wi-Fi roaming is enabled again.".into())
}

pub fn reboot() -> Result<String, String> {
    privileged("steamos-reboot", &[])?;
    Ok("Rebooting to activate the staged update.".into())
}

pub fn install_preview() -> Result<String, String> {
    privileged("atomupd-manager", &["switch-branch", "preview"])?;
    privileged("atomupd-manager", &["update"])?;
    Ok("SteamOS preview update installed. Reboot to activate it.".into())
}

fn privileged(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new("pkexec")
        .arg(program)
        .args(args)
        .output()
        .map_err(|error| format!("Could not start pkexec: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = if !stderr.trim().is_empty() {
        stderr.trim()
    } else if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        "Authorization or command failed."
    };
    Err(message.to_owned())
}
