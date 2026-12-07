pub mod bluez;
mod config;
mod dashboard;
mod notify;
mod store;
mod trend;
pub use config::{Config, valid_adapter};
pub use dashboard::dashboard;
pub use notify::Publisher;
pub use store::{Sample, Store};

pub fn unix_now() -> anyhow::Result<i64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

/// Checks reception loss and expiry once per period, skipping checks while readings wait for storage, since the newest of them decides a loss.
pub async fn timers(
    store: &std::sync::Mutex<Store>,
    backlog: &bluez::Backlog,
    period: std::time::Duration,
) -> anyhow::Result<()> {
    let mut clock = tokio::time::interval(period);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        if backlog.is_drained() {
            store
                .lock()
                .map_err(|_| anyhow::anyhow!("database lock poisoned"))?
                .tick(unix_now()?)?;
        }
    }
}
