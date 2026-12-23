use std::fs::{self, File};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context};
use daemonize::Daemonize;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tracing::{info, warn};
use tracing_subscriber::fmt::format::FmtSpan;

use crate::{certs, config, proxy};

fn state_dir() -> anyhow::Result<PathBuf> {
    Ok(dirs::home_dir()
        .ok_or_else(|| anyhow!("could not resolve $HOME"))?
        .join(".config/claude-proxy"))
}

fn log_dir() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("log"))
}

fn pid_dir() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("pids"))
}

pub fn start(config_path: Option<PathBuf>, port: Option<u16>) -> anyhow::Result<()> {
    let log_dir = log_dir()?;
    let pid_dir = pid_dir()?;
    fs::create_dir_all(&log_dir)?;
    fs::create_dir_all(&pid_dir)?;

    // Up before the config is loaded, so its warnings aren't dropped. Writes to
    // stdout: the terminal until the fork, the log file after it.
    tracing_subscriber::fmt()
        .with_span_events(FmtSpan::NONE)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,claude_proxy=debug")),
        )
        .init();

    // Load config up front (before the fork) so the config `port` can feed the
    // bind, then reuse the same config in the child. Loading here also resolves a
    // relative `--config`/`./config.toml` against the current cwd, which is the
    // same cwd `Daemonize` keeps below.
    let cfg = config::load_config(config_path.clone());
    let (listener, port) = proxy::bind_listener(config::resolve_port(port, &cfg))?;

    let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let log_path = log_dir.join(format!("{epoch}.log"));
    let pid_path = pid_dir.join(format!("{port}.pid"));

    if pid_path.exists() {
        return Err(anyhow!(
            "pidfile {} already exists; another daemon may be running on port {}",
            pid_path.display(),
            port
        ));
    }

    let log_file = File::create(&log_path)
        .with_context(|| format!("creating log file {}", log_path.display()))?;
    let err_file = log_file.try_clone()?;

    println!("claude-proxy: listening on 127.0.0.1:{port}");
    println!("claude-proxy: log -> {}", log_path.display());
    println!("claude-proxy: pid -> {}", pid_path.display());

    let cwd = std::env::current_dir()?;

    Daemonize::new()
        .pid_file(&pid_path)
        .chown_pid_file(false)
        .working_directory(&cwd)
        .stdout(log_file)
        .stderr(err_file)
        .start()
        .context("daemonize failed")?;

    // ---- We are now in the child. ----

    info!(
        "Starting Claude Local Proxy (daemon, pid={})",
        std::process::id()
    );
    // Loaded again only to put its warnings in the log too. What runs is the copy
    // from before the fork, so a file that no longer loads isn't fatal.
    if let Err(e) = config::try_load_config(config_path) {
        warn!("Config no longer loads, running on the copy read at start: {e}");
    }

    let result = (|| -> anyhow::Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        let terminated = {
            let _in_runtime = rt.enter();
            termination_signal()
        };
        let ca = certs::get_or_create_ca(&cfg)?;
        rt.block_on(async {
            tokio::select! {
                r = proxy::run_proxy_with_listener(listener, ca, cfg) => r,
                sig = terminated => {
                    info!("Received {sig}; shutting down");
                    Ok(())
                }
            }
        })
    })();
    // A signal that can't be caught (SIGKILL, a jetsam kill) leaves no line here.
    info!("Daemon exiting");

    // `restart` may have already started the next daemon, whose pid is there now.
    let own_pid = std::process::id().to_string();
    if fs::read_to_string(&pid_path).is_ok_and(|pid| pid.trim() == own_pid) {
        let _ = fs::remove_file(&pid_path);
    }
    result
}

/// Resolves with the name of the first catchable termination signal. Without
/// this the default action kills the daemon before it can log anything. Catches
/// them from the call on, not from the first poll.
fn termination_signal() -> impl std::future::Future<Output = &'static str> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
    let mut hup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
    let mut quit = signal(SignalKind::quit()).expect("install SIGQUIT handler");
    async move {
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
            _ = hup.recv() => "SIGHUP",
            _ = quit.recv() => "SIGQUIT",
        }
    }
}

pub fn stop(port: Option<u16>) -> anyhow::Result<()> {
    let pid_dir = pid_dir()?;
    if !pid_dir.exists() {
        return Err(anyhow!("no pid directory at {}", pid_dir.display()));
    }

    let mut killed = 0usize;
    for entry in fs::read_dir(&pid_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name().and_then(|s| s.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let stem = match name.strip_suffix(".pid") {
            Some(s) => s,
            None => continue,
        };
        let entry_port: u16 = match stem.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if let Some(want) = port {
            if entry_port != want {
                continue;
            }
        }

        let pid_str =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let pid: i32 = pid_str
            .trim()
            .parse()
            .with_context(|| format!("parsing pid in {}", path.display()))?;

        match kill(Pid::from_raw(pid), Signal::SIGTERM) {
            Ok(()) => {
                println!("claude-proxy: stopped pid {} (port {})", pid, entry_port);
                killed += 1;
                let _ = fs::remove_file(&path);
            }
            Err(nix::errno::Errno::ESRCH) => {
                println!(
                    "claude-proxy: stale pidfile {} (no such process); removing",
                    path.display()
                );
                let _ = fs::remove_file(&path);
            }
            Err(e) => {
                eprintln!("claude-proxy: failed to signal pid {}: {}", pid, e);
            }
        }
    }

    if killed == 0 {
        return Err(anyhow!(
            "no running daemon{} found",
            port.map(|p| format!(" on port {p}")).unwrap_or_default()
        ));
    }
    Ok(())
}

pub fn restart(config_path: Option<PathBuf>, port: Option<u16>) -> anyhow::Result<()> {
    // Load the config before stopping anything: one that can't be read or parsed
    // exits here, leaving the running daemon up rather than stopping it with
    // nothing to start in its place. Resolve the probe port the same way `start`
    // will (CLI > config > default) so a config-set port is probed correctly
    // when no `--port` is given.
    let probe_port = config::resolve_port(port, &config::load_config(config_path.clone()));

    match stop(port) {
        Ok(()) => {}
        Err(e) => {
            // Not fatal — daemon may simply not be running. Log and continue.
            eprintln!("claude-proxy: stop step skipped ({e})");
        }
    }

    // Wait for the OS to release the listening socket(s) before re-binding.
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if std::net::TcpListener::bind(("127.0.0.1", probe_port)).is_ok() {
            break;
        }
    }

    start(config_path, port)
}
