use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use humidity_monitor::{
    Config, Publisher, Store, bluez, dashboard, timers, unix_now, valid_adapter,
};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, time::sleep};

#[derive(Parser)]
#[command(version, about = "Read SwitchBot outdoor meters using BlueZ")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// List nearby outdoor meters with complete readings.
    Discover {
        #[arg(default_value = "hci0")]
        adapter: String,
    },
    /// Record a registered meter and serve its humidity history.
    Serve { config: PathBuf },
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Action::Discover { adapter } => {
            ensure!(valid_adapter(&adapter), "invalid adapter name");
            let bus = zbus::Connection::system()
                .await
                .context("open system bus")?;
            let mut seen = HashSet::new();
            tokio::select! {
                result=bluez::scan(&bus,&adapter,None,bluez::Timing::default().health,|address,reading|{
                    if seen.insert(address){println!("{address}  {:.1} °C  {}% RH  {}% battery",f64::from(reading.tenths_c())/10.0,reading.humidity(),reading.battery());}
                    Ok(())
                })=>result,
                result=tokio::signal::ctrl_c()=>Ok(result?),
            }
        }
        Action::Serve { config } => {
            serve(Config::parse(
                &std::fs::read_to_string(config).context("read configuration")?,
            )?)
            .await
        }
    }
}

type Database = Arc<Mutex<Store>>;

fn lock(db: &Database) -> Result<std::sync::MutexGuard<'_, Store>> {
    db.lock()
        .map_err(|_| anyhow::anyhow!("database lock poisoned"))
}

async fn serve(config: Config) -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let now = unix_now()?;
    let store = Store::open(
        &config.database,
        config.address,
        now,
        config.policy,
        config.retention_days,
    )?;
    let reader = Arc::new(Mutex::new(store.clone()));
    let writer = Arc::new(Mutex::new(store.with_notifications(config.ntfy.is_some())));
    let publisher = config
        .ntfy
        .as_ref()
        .map(|n| Publisher::new(&n.url, &n.token_file, &config.label))
        .transpose()?;
    let config = Arc::new(config);
    let listener = TcpListener::bind(config.listen)
        .await
        .context("bind HTTP listener")?;
    let app = dashboard(reader, config.clone());
    // One reading per second is about three times the fastest rate observed from one meter.
    let backlog = bluez::Backlog::new(usize::try_from(config.policy.loss_seconds)?.try_into()?);
    tokio::select! {
        result=axum::serve(listener,app).into_future()=>Ok(result?),
        result=collect(&config,&writer,backlog.clone())=>result,
        result=timers(&writer,&backlog,Duration::from_secs(1))=>result,
        result=deliver(&writer,publisher)=>result,
        _=terminate.recv()=>Ok(()),
        result=tokio::signal::ctrl_c()=>Ok(result?),
    }
}

async fn collect(config: &Config, db: &Database, backlog: bluez::Backlog) -> Result<()> {
    bluez::collect(
        zbus::connection::Builder::system,
        &config.adapter,
        config.address,
        bluez::Timing::default(),
        backlog,
        |now, reading| lock(db)?.record(now, reading),
        |count| eprintln!("Dropped {count} readings while storage stalled"),
    )
    .await
}

async fn deliver(db: &Database, publisher: Option<Publisher>) -> Result<()> {
    let Some(publisher) = publisher else {
        return std::future::pending().await;
    };
    loop {
        let pending = lock(db)?.pending()?;
        if let Some((id, event, at)) = pending {
            if let Err(error) = publisher.send(event, at).await {
                eprintln!("Notification {id} remains pending: {error}");
                sleep(Duration::from_secs(15)).await;
                continue;
            }
            lock(db)?.acknowledge(id)?;
        } else {
            sleep(Duration::from_secs(1)).await;
        }
    }
}
