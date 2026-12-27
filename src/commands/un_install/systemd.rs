//! Talks to systemd through its D-Bus API.

use std::path::Path;

use futures_util::StreamExt;
use zbus::{
    proxy,
    zvariant::{OwnedObjectPath, OwnedValue},
    Connection,
};

use super::RestartOutcome;
use crate::constants::SERVICE_NAME;

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1",
    gen_blocking = false
)]
trait Manager {
    fn subscribe(&self) -> zbus::Result<()>;
    fn load_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
    fn restart_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    #[zbus(signal)]
    fn job_removed(
        &self,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1",
    gen_blocking = false
)]
trait Unit {
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
}

/// An entry of `ExecStart`: path, arguments, whether to ignore failures, and the start/exit
/// times, PID and exit status of the last run.
type ExecCommand = (String, Vec<String>, bool, u64, u64, u64, u64, u32, i32, i32);

#[proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1",
    gen_blocking = false
)]
trait Service {
    #[zbus(property)]
    fn exec_start(&self) -> zbus::Result<OwnedValue>;
}

/// Restarts the systemd service if it is running from `exe_path`. A stopped service stays stopped.
pub async fn restart(exe_path: &Path) -> Result<RestartOutcome, Box<dyn std::error::Error>> {
    // The documented way to check whether systemd is the init system, see sd_booted(3).
    if !Path::new("/run/systemd/system").exists() {
        return Ok(RestartOutcome::NotRunning);
    }

    let unit_name = format!("{}.service", SERVICE_NAME);
    let connection = Connection::system().await?;
    let manager = ManagerProxy::new(&connection).await?;

    // Also succeeds for a unit that does not exist; that one is inactive.
    let unit_path = manager.load_unit(&unit_name).await?;
    let unit = UnitProxy::new(&connection, &unit_path).await?;
    // "activating" includes a service waiting for its automatic restart after a crash.
    if !matches!(
        unit.active_state().await?.as_str(),
        "active" | "activating" | "reloading"
    ) {
        return Ok(RestartOutcome::NotRunning);
    }

    let service = ServiceProxy::new(&connection, &unit_path).await?;
    let commands: Vec<ExecCommand> = service.exec_start().await?.try_into()?;
    if !commands
        .iter()
        .any(|command| is_same_executable(Path::new(&command.0), exe_path))
    {
        return Ok(RestartOutcome::NotRunning);
    }

    // `restart_unit` only queues the restart, its result arrives as a signal.
    let mut finished_jobs = manager.receive_job_removed().await?;
    manager.subscribe().await?;
    let job = manager.restart_unit(&unit_name, "replace").await?;
    while let Some(signal) = finished_jobs.next().await {
        let finished = signal.args()?;
        if finished.job == job {
            return match finished.result.as_str() {
                "done" => Ok(RestartOutcome::Restarted),
                result => Err(format!("restarting {} ended with: {}", unit_name, result).into()),
            };
        }
    }
    Err("lost the connection to systemd".into())
}

/// The service may point at the executable through a symlink.
fn is_same_executable(service_exe: &Path, exe_path: &Path) -> bool {
    service_exe == exe_path
        || service_exe
            .canonicalize()
            .is_ok_and(|path| path == exe_path)
}

#[cfg(test)]
mod tests {
    use super::is_same_executable;
    use std::path::Path;

    #[test]
    fn matches_the_same_executable_only() {
        let exe = Path::new("/usr/bin/ubihome/ubihome");
        assert!(is_same_executable(exe, exe));
        assert!(!is_same_executable(exe, Path::new("/home/pi/ubihome")));
    }

    #[test]
    fn follows_symlinks() {
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let link = std::env::temp_dir().join(format!("ubihome-link-{}", std::process::id()));
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        let same = is_same_executable(&link, &exe);
        std::fs::remove_file(&link).unwrap();
        assert!(same);
    }
}
