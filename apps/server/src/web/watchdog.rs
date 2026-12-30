//! Tells systemd that the process still works. A process which ended is started
//! again anyway, one which hangs only when nobody reports for it.
use super::Web;
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// How long a change of the gateway or a round of upkeep can take. Installing
/// a plugin or finishing open requests is slow, but not a failure.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

pub(super) fn start() -> Arc<OnceLock<Arc<Web>>> {
    let watched = Arc::<OnceLock<Arc<Web>>>::default();
    if let Some((every, report)) = supervisor() {
        let watched = watched.clone();
        tokio::spawn(async move {
            let begun = Instant::now();
            let mut waiting = None;
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let well = match watched.get() {
                    None => begun.elapsed() < PATIENCE,
                    Some(web) => tokio::time::timeout(every, web.works(&mut waiting)).await.unwrap_or(false),
                };
                if well {
                    report();
                } else {
                    tracing::warn!("Self check failed. The service manager restarts the process if this lasts.");
                }
            }
        });
    }
    watched
}

impl Web {
    async fn works(&self, waiting: &mut Option<Instant>) -> bool {
        // Stopping has its own time limit.
        if self.shutdown.is_cancelled() {
            return true;
        }
        if self.rounds.lock().is_ok_and(|at| at.elapsed() > PATIENCE) {
            return false;
        }
        let Ok(run) = self.run.try_lock() else {
            return waiting.get_or_insert_with(Instant::now).elapsed() < PATIENCE;
        };
        *waiting = None;
        // One that failed to start is tried again by the monitor.
        let pulse = run.gateway.as_ref().filter(|g| !g.is_finished()).map(|g| g.pulse());
        drop(run);
        match pulse {
            Some(pulse) => pulse.answers().await,
            None => true,
        }
    }
}

#[cfg(target_os = "linux")]
fn supervisor() -> Option<(Duration, impl Fn() + Send + 'static)> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    };
    let limit: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    if std::env::var("WATCHDOG_PID").is_ok_and(|pid| pid != std::process::id().to_string()) {
        return None;
    }
    let name = std::env::var("NOTIFY_SOCKET").ok()?;
    let address = match name.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(&name),
    }
    .ok()?;
    let socket = UnixDatagram::unbound().ok()?;
    socket.set_nonblocking(true).ok()?;
    // Several checks have to fail before the time is up.
    let every = Duration::from_micros(limit / 5).clamp(Duration::from_millis(200), Duration::from_secs(30));
    Some((every, move || {
        let _ = socket.send_to_addr(b"WATCHDOG=1", &address);
    }))
}
#[cfg(not(target_os = "linux"))]
fn supervisor() -> Option<(Duration, fn())> {
    None
}
