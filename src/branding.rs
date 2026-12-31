use tokio::process::Command;

use crate::app::VERSION;
use crate::log;

pub fn print_banner(cluster: bool) {
    let mode = if cluster { "Cluster Mode" } else { "Single Process" };
    println!("\x1b[32mrustlink v{VERSION}, {mode}\x1b[0m");
}

async fn git(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("git").args(arguments).output().await.map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(format!("Command failed: git {}\n{reason}", arguments.join(" ")))
}

pub async fn check_for_updates() {
    log!("info", "Git", "Checking for updates...");
    if let Err(reason) = compare_with_remote().await {
        log!("warn", "Git", "Failed to check for updates: {reason}");
    }
}

async fn compare_with_remote() -> Result<(), String> {
    git(&["fetch"]).await?;
    let local = git(&["rev-parse", "HEAD"]).await?;
    let remote = git(&["rev-parse", "@{u}"]).await?;
    if local == remote {
        log!("info", "Git", "You are running the latest version.");
        return Ok(());
    }
    let behind = git(&["rev-list", "--right-only", "--count", "HEAD...@{u}"]).await?;
    let latest = git(&["log", "-1", "--pretty=format:%h - %s (%cr)", "@{u}"]).await?;
    log!("warn", "Git", "Your version is {behind} commits behind the remote.");
    log!("warn", "Git", "Latest commit: {latest}");
    log!("warn", "Git", "Please run \"git pull\" to update.");
    Ok(())
}
