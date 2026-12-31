mod api;
mod app;
#[allow(dead_code)]
mod audio;
mod branding;
mod cache;
mod config;
mod connection;
mod dash;
mod dates;
mod hls;
mod icy;
mod js;
mod json_error;
mod letras;
mod limits;
mod logger;
mod lyrics;
mod matching;
mod meanings;
mod metrics;
mod net;
mod player;
mod plugins;
mod profiling;
mod resuming;
mod route_planner;
mod scripting;
mod server;
mod sessions;
mod sources;
mod stats;
mod streams;
#[cfg(test)]
mod testing;
mod track;
mod translate;
mod voice;
mod web;
mod websocket;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::app::App;
use crate::cache::Cache;

#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DEFAULT_PASSWORD: &str = "youshallnotpass";
const CACHE_PURGE: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            log!("error", "Server", "Failed to start server: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run()) {
        Ok(code) => code,
        Err(reason) => {
            log!("error", "Server", "Uncaught Exception: {reason}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode, String> {
    let mut bootstrap = config::load()?;
    branding::print_banner(bootstrap.cluster_enabled);
    tokio::spawn(branding::check_for_updates());

    config::validate(&mut bootstrap.config)?;
    let app = App::new(bootstrap.config, bootstrap.cluster_enabled);
    if app.cluster_enabled && app.enabled("sources.youtube.getOAuthToken") {
        let signed_in = sources::youtube::oauth::sign_in(&app).await;
        return Ok(if signed_in { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }
    let header = format!(
        "Version: {}\nGit Branch: {}\nGit Commit: {}\nOS: {}\nNode.js: {}\n",
        app::VERSION,
        app.git.branch,
        app.git.commit,
        std::env::consts::OS,
        app::NODE_VERSION
    );
    logger::init(&app.config, &header);
    log!("info", "Server", "version {}", app::VERSION);
    let committed = logger::iso_time(app.git.commit_time);
    log!("info", "Server", "git branch: {}, commit: {}, committed on: {committed}", app.git.branch, app.git.commit);

    if app.password == DEFAULT_PASSWORD {
        log!(
            "warn",
            "Server",
            "The password is the public default. Change server.password before others can reach this server."
        );
    }

    let host = app.setting("server.host").as_str().filter(|host| !host.is_empty()).unwrap_or("0.0.0.0").to_owned();
    let port = app.setting("server.port").as_u64().and_then(|port| u16::try_from(port).ok()).unwrap_or(2333);
    app.plugins.start(&app).await;
    log!("info", "Server", "Attempting to listen on host: {host}, port: {port}");
    let listener = TcpListener::bind((host.as_str(), port)).await.map_err(|error| match error.kind() {
        std::io::ErrorKind::AddrInUse => format!("Port {port} is already in use."),
        std::io::ErrorKind::AddrNotAvailable => format!("The address {host} is not available on this machine."),
        _ => format!("Failed to start server: {error}"),
    })?;
    log!("started", "Server", "Successfully listening on host {host}, port {port}");

    spawn_maintenance(&app, &header);
    let sources = Arc::clone(&app);
    tokio::spawn(async move {
        sources.plugins.follow(&sources).await;
        sources.sources.run(&sources).await;
    });
    tokio::spawn(sessions::watch(Arc::clone(&app)));
    let network = Arc::clone(&app);
    tokio::spawn(async move { network.connection.watch(&network).await });
    let serving = tokio::spawn(server::serve(Arc::clone(&app), listener));
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    app.plugins.shutdown().await;
    log!("info", "Server", "Shutdown signal received. Releasing resources...");
    app.sessions.close_all(&app);
    serving.abort();
    app.credentials.save();
    app.track_cache.save();
    log!("info", "Server", "HTTP server closed.");
    Ok(ExitCode::SUCCESS)
}

fn spawn_maintenance(app: &Arc<App>, header: &str) {
    let limits = Arc::clone(app);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(limits.rate_limits.cleanup_interval_ms()));
        loop {
            timer.tick().await;
            limits.rate_limits.cleanup();
        }
    });
    let visitors = Arc::clone(app);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(visitors.dos_protection.cleanup_interval_ms()));
        loop {
            timer.tick().await;
            visitors.dos_protection.cleanup();
        }
    });
    let caches = [app.credentials.clone(), app.track_cache.clone()];
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(CACHE_PURGE);
        loop {
            timer.tick().await;
            caches.iter().for_each(Cache::purge);
        }
    });
    if logger::writes_files() {
        let header = header.to_owned();
        tokio::spawn(async move {
            let mut hours = tokio::time::interval(Duration::from_secs(60 * 60));
            hours.tick().await;
            loop {
                hours.tick().await;
                if logger::file_rotation_seconds().is_some() {
                    logger::rotate(&header);
                }
                logger::clean_old_logs();
            }
        });
    }
}
