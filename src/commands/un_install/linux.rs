use log::debug;
use shell_exec::{Execution, Shell};
use std::str;
use std::{env, fs};
use std::{path::Path, time::Duration};
use tokio::process::Command;

use super::RestartOutcome;

fn service_file() -> String {
    use crate::constants::SERVICE_NAME;
    format!("{}.service", SERVICE_NAME)
}

pub const SYSTEMD_FILE_PATH: &str = "/etc/systemd/system";

pub async fn install(location: &str) {
    use crate::constants::SERVICE_DESCRIPTION;

    // TODO: Run update logic if already installed (e.g. stop service before copy)
    println!("Installing UbiHome:");
    println!(" - Creating Folder at {}", location);
    fs::create_dir_all(location).expect("Unable to create directory");

    let current_exe = env::current_exe().unwrap();
    let new_path = Path::new(location).join("ubihome");

    // Compare against the canonicalized target directory (not `new_path` itself) so this
    // also works when no binary exists at the target location yet. Overwriting the binary
    // that is currently executing fails with "Text file busy" on Linux/macOS.
    let already_in_place = new_path
        .parent()
        .and_then(|dir| dir.canonicalize().ok())
        .map(|dir| dir.join("ubihome"))
        .and_then(|target| current_exe.canonicalize().ok().map(|exe| exe == target))
        .unwrap_or(false);

    if already_in_place {
        println!(
            " - Binary is already at {}, skipping copy",
            new_path.display()
        );
    } else {
        println!(" - Copying Binary to {}", new_path.display());
        fs::copy(&current_exe, &new_path).expect("Unable to copy file");
    }

    let service_file = service_file();

    let systemd_file_path = Path::new(SYSTEMD_FILE_PATH).join(&service_file);
    println!(
        " - Creating Systemd Service file {}",
        systemd_file_path.to_string_lossy()
    );
    let systemd_file: String = format!(
        "[Unit]
Description={}
After=network-online.target

[Service]
Type=simple
Restart=always
RestartSec=10
ExecStart={}/ubihome run
StandardOutput=journal
WorkingDirectory={}


[Install]
WantedBy=multi-user.target",
        SERVICE_DESCRIPTION, location, location
    );

    fs::write(systemd_file_path, systemd_file).expect("Unable to write file");
    println!("- Installing Systemd Service");
    execute_command("systemctl daemon-reload").await;
    println!("  - Enabling Service");
    execute_command(format!("systemctl enable {}", service_file).as_str()).await;
    println!("  - Starting Service");
    execute_command(format!("systemctl start {}", service_file).as_str()).await;

    let config_path = Path::new(location).join("config.yaml");
    if crate::DEFAULT_CONFIG.is_none() && !config_path.exists() {
        println!(
            "WARNING: No embedded default configuration and no config.yaml found. The service will fail to start until you place a config.yaml at {}",
            config_path.display()
        );
    }

    println!("Successfully installed and started!");
    println!("Query the status via `systemctl status {}`", service_file);
    println!("Or follow the log with `journalctl -u {}`", service_file);
}

async fn execute_command(command: &str) {
    let execution = Execution::builder()
        .shell(Shell::default())
        .timeout(Duration::from_secs(5))
        .cmd(command.to_string())
        .build();

    let output = execution.execute(b"").await;
    match output {
        Ok(output) => {
            let output_string = str::from_utf8(&output).unwrap_or("");
            debug!("Command executed successfully: {}", output_string);
        }
        Err(e) => {
            debug!("Error executing command: {}", e);
        }
    }
}

pub async fn uninstall(location: &str) {
    if location.chars().filter(|c| *c == '/').count() < 2 {
        println!("To not shoot yourself in the foot, please provide a longer path");
        return;
    }

    println!("Uninstalling UbiHome:");

    println!("- Removing Systemd Service");
    let service_file = service_file();
    execute_command(format!("systemctl stop {}", service_file).as_str()).await;
    execute_command(format!("systemctl disable {}", service_file).as_str()).await;
    let systemd_file_path = Path::new(SYSTEMD_FILE_PATH).join(&service_file);
    fs::remove_file(systemd_file_path).expect("Unable to remove file");

    execute_command("systemctl daemon-reload").await;

    println!(" - Remove Folder at {}", location);
    fs::remove_dir(location).unwrap();

    println!("Successfully uninstalled UbiHome.");
}

/// Restarts the systemd service if it is running from `exe_path`. A stopped service stays stopped.
pub async fn restart(exe_path: &Path) -> Result<RestartOutcome, String> {
    let service_file = service_file();

    let output = match Command::new("systemctl")
        .args(["show", "--property=ActiveState,ExecStart", &service_file])
        .output()
        .await
    {
        Ok(output) => output,
        // No systemd on this machine, so there is no service either.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RestartOutcome::NotRunning)
        }
        Err(e) => return Err(format!("failed to run systemctl: {}", e)),
    };
    if !output.status.success() {
        // e.g. inside a container: systemctl exists, but systemd is not running.
        debug!(
            "systemctl show failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Ok(RestartOutcome::NotRunning);
    }
    if !runs_executable(&String::from_utf8_lossy(&output.stdout), exe_path) {
        return Ok(RestartOutcome::NotRunning);
    }

    // stdio is inherited so systemctl can ask for authentication when not run as root.
    let status = Command::new("systemctl")
        .args(["restart", &service_file])
        .status()
        .await
        .map_err(|e| format!("failed to run systemctl: {}", e))?;
    if status.success() {
        Ok(RestartOutcome::Restarted)
    } else {
        Err(format!(
            "`systemctl restart {}` failed ({})",
            service_file, status
        ))
    }
}

/// Checks the output of `systemctl show` for a running service that starts `exe_path`.
fn runs_executable(properties: &str, exe_path: &Path) -> bool {
    let property = |name: &str| {
        properties
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };

    // "activating" includes a service waiting for its automatic restart after a crash.
    let running = matches!(
        property("ActiveState"),
        Some("active" | "activating" | "reloading")
    );
    // ExecStart={ path=/usr/bin/ubihome/ubihome ; argv[]=/usr/bin/ubihome/ubihome run ; ... }
    let service_exe = property("ExecStart")
        .and_then(|value| value.strip_prefix("{ path="))
        .and_then(|value| value.split(" ; ").next())
        .map(Path::new);

    // The service may point at the executable through a symlink.
    running
        && service_exe.is_some_and(|path| {
            path == exe_path || path.canonicalize().is_ok_and(|path| path == exe_path)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(state: &str) -> String {
        format!(
            "ExecStart={{ path=/usr/bin/ubihome/ubihome ; argv[]=/usr/bin/ubihome/ubihome run ; ignore_errors=no ; pid=0 }}\nActiveState={}\n",
            state
        )
    }

    #[test]
    fn matches_running_service_of_executable() {
        let exe = Path::new("/usr/bin/ubihome/ubihome");
        assert!(runs_executable(&properties("active"), exe));
        assert!(runs_executable(&properties("activating"), exe));
    }

    #[test]
    fn ignores_stopped_missing_and_unrelated_services() {
        let exe = Path::new("/usr/bin/ubihome/ubihome");
        assert!(!runs_executable(&properties("inactive"), exe));
        assert!(!runs_executable(&properties("failed"), exe));
        assert!(!runs_executable("ActiveState=inactive\n", exe));
        assert!(!runs_executable(
            &properties("active"),
            Path::new("/home/pi/ubihome")
        ));
    }
}
