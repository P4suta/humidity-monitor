use anyhow::{Result, bail, ensure};
use futures_util::{
    FutureExt, TryStreamExt,
    future::{Fuse, FusedFuture},
};
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use switchbot_meter::{Address, Reading};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::mpsc::{self, error::TrySendError},
    task::JoinSet,
    time::MissedTickBehavior,
};
use zbus::{
    Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant, fdo::DBusProxy,
    message::Type,
};

const DEVICE: &str = "org.bluez.Device1";
const SERVICE: &str = "0000fd3d-0000-1000-8000-00805f9b34fb";
type Properties = HashMap<String, OwnedVariant>;

#[zbus::proxy(interface = "org.bluez.Adapter1")]
trait Adapter {
    fn set_discovery_filter(&self, filter: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
    fn start_discovery(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn discovering(&self) -> zbus::Result<bool>;
}

#[derive(Default)]
struct Parts {
    service: Option<Vec<u8>>,
    manufacturer: Option<Vec<u8>>,
    since: u64,
}

pub struct Advertisements {
    prefix: String,
    target: Option<Address>,
    pending: HashMap<Address, Parts>,
}

impl Advertisements {
    pub fn new(adapter: &str, target: Option<Address>) -> Self {
        Self {
            prefix: format!("/org/bluez/{adapter}/dev_"),
            target,
            pending: HashMap::new(),
        }
    }

    pub fn update(
        &mut self,
        path: &str,
        mut props: Properties,
        invalidated: &[String],
        ms: u64,
    ) -> Option<(Address, Reading)> {
        let address: Address = path
            .strip_prefix(&self.prefix)?
            .replace('_', ":")
            .parse()
            .ok()?;
        if self.target.is_some_and(|target| target != address) {
            return None;
        }
        if invalidated
            .iter()
            .any(|key| matches!(key.as_str(), "ManufacturerData" | "ServiceData"))
        {
            self.pending.remove(&address);
        }
        let service = props.remove("ServiceData");
        let manufacturer = props.remove("ManufacturerData");
        if service.is_none() && manufacturer.is_none() {
            return None;
        }
        self.pending
            .retain(|_, p| ms.saturating_sub(p.since) <= 2000);
        let parts = self.pending.entry(address).or_insert_with(|| Parts {
            since: ms,
            ..Parts::default()
        });
        if let Some(data) = service {
            parts.service = HashMap::<String, OwnedVariant>::try_from(data)
                .ok()
                .and_then(|mut map| map.remove(SERVICE))
                .and_then(|bytes| Vec::try_from(bytes).ok());
        }
        if let Some(data) = manufacturer {
            parts.manufacturer = HashMap::<u16, OwnedVariant>::try_from(data)
                .ok()
                .and_then(|mut map| map.remove(&2409))
                .and_then(|bytes| Vec::try_from(bytes).ok());
        }
        let result = Reading::decode(
            self.target.unwrap_or(address),
            address,
            parts.service.as_ref()?,
            parts.manufacturer.as_ref()?,
        );
        self.pending.remove(&address);
        result.map(|reading| (address, reading))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub health: Duration,
    pub reconnect: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            health: Duration::from_secs(15),
            reconnect: Duration::from_secs(5),
        }
    }
}

/// Bounds the readings that wait for storage and counts them, so loss checks can wait until storage has seen them.
#[derive(Clone, Debug)]
pub struct Backlog {
    capacity: NonZeroUsize,
    waiting: Arc<AtomicUsize>,
}

impl Backlog {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            waiting: Arc::default(),
        }
    }

    /// Reports whether storage has finished with every queued reading.
    pub fn is_drained(&self) -> bool {
        self.waiting.load(Ordering::Relaxed) == 0
    }
}

/// Scans on a runtime worker until the process stops and records each reading in arrival order on the calling thread, so slow storage writes never delay the signal loop.
/// While the backlog is full, it drops newer readings and reports their count through `dropped` once the queue empties.
pub async fn collect(
    connect: impl Fn() -> zbus::connection::Builder<'static> + Send + Sync + 'static,
    adapter: &str,
    target: Address,
    timing: Timing,
    backlog: Backlog,
    mut record: impl FnMut(i64, Reading) -> Result<()>,
    mut dropped: impl FnMut(usize),
) -> Result<()> {
    ensure!(
        Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread
            && tokio::task::try_id().is_none(),
        "collection must record on the thread that drives a multi-thread runtime"
    );
    let (queue, mut received) = mpsc::channel(backlog.capacity.get());
    let overflow = Arc::new(AtomicUsize::new(0));
    let adapter = adapter.to_owned();
    let mut radio = JoinSet::new();
    radio.spawn({
        let overflow = overflow.clone();
        let waiting = backlog.waiting.clone();
        async move {
            loop {
                let result = async {
                    let bus = connect().build().await?;
                    scan(&bus, &adapter, Some(target), timing.health, |_, reading| {
                        let now = crate::unix_now()?;
                        match queue.try_reserve() {
                            Ok(slot) => {
                                waiting.fetch_add(1, Ordering::Relaxed);
                                slot.send((now, reading));
                            }
                            Err(TrySendError::Full(())) => {
                                overflow.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Closed(())) => (),
                        }
                        Ok(())
                    })
                    .await
                }
                .await;
                if let Err(error) = result {
                    eprintln!("Bluetooth collection interrupted: {error:#}");
                }
                tokio::time::sleep(timing.reconnect).await;
            }
        }
    });
    while let Some((now, reading)) = received.recv().await {
        if let Err(error) = record(now, reading) {
            eprintln!("Recording interrupted: {error:#}");
        }
        backlog.waiting.fetch_sub(1, Ordering::Relaxed);
        if received.is_empty() {
            match overflow.swap(0, Ordering::Relaxed) {
                0 => (),
                count => dropped(count),
            }
        }
        // Timers, delivery and shutdown share this thread, so each write gives them a turn.
        tokio::task::yield_now().await;
    }
    radio.join_next().await.transpose()?;
    bail!("Bluetooth collection stopped")
}

pub async fn scan(
    connection: &Connection,
    adapter: &str,
    target: Option<Address>,
    health: Duration,
    mut received: impl FnMut(Address, Reading) -> Result<()>,
) -> Result<()> {
    ensure!(crate::valid_adapter(adapter), "invalid adapter name");
    let owner = DBusProxy::new(connection)
        .await?
        .get_name_owner("org.bluez".try_into()?)
        .await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(owner.as_str())
        .build()?;
    let mut signals =
        MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(256)).await?;
    let path = format!("/org/bluez/{adapter}");
    let proxy = AdapterProxy::builder(connection)
        .destination(owner.as_str())
        .path(path.as_str())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let filter = HashMap::from([
        ("Transport", Variant::from("le")),
        ("DuplicateData", Variant::from(true)),
    ]);
    proxy.set_discovery_filter(filter).await?;
    proxy.start_discovery().await?;
    let mut ads = Advertisements::new(adapter, target);
    let started = Instant::now();
    let mut health = tokio::time::interval(health);
    health.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut check = pin!(Fuse::terminated());
    loop {
        let message = tokio::select! {
            biased;
            discovering=&mut check=>{
                ensure!(discovering?, "BlueZ discovery stopped");
                continue;
            }
            _=health.tick()=>{
                ensure!(check.is_terminated(), "BlueZ did not answer the health check");
                check.set(proxy.discovering().fuse());
                continue;
            }
            result=signals.try_next()=>result?.ok_or_else(||anyhow::anyhow!("BlueZ signal stream closed"))?,
        };
        let header = message.header();
        let body = message.body();
        let observation = match (
            header.interface().map(|n| n.as_str()),
            header.member().map(|n| n.as_str()),
        ) {
            (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
                let (interface, properties, invalidated): (String, Properties, Vec<String>) =
                    body.deserialize()?;
                if interface != DEVICE {
                    continue;
                }
                let Some(device_path) = header.path() else {
                    continue;
                };
                (device_path.to_string(), properties, invalidated)
            }
            (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesAdded")) => {
                let (device_path, mut interfaces): (OwnedObjectPath, HashMap<String, Properties>) =
                    body.deserialize()?;
                let Some(properties) = interfaces.remove(DEVICE) else {
                    continue;
                };
                (device_path.to_string(), properties, Vec::new())
            }
            (Some("org.freedesktop.DBus.ObjectManager"), Some("InterfacesRemoved")) => {
                let (object, interfaces): (OwnedObjectPath, Vec<String>) = body.deserialize()?;
                if object.as_str() == path && interfaces.iter().any(|n| n == "org.bluez.Adapter1") {
                    bail!("Bluetooth adapter removed")
                }
                if interfaces.iter().any(|n| n == DEVICE)
                    && let Some(addr) = object
                        .as_str()
                        .strip_prefix(&ads.prefix)
                        .and_then(|p| p.replace('_', ":").parse::<Address>().ok())
                {
                    ads.pending.remove(&addr);
                }
                continue;
            }
            _ => continue,
        };
        if let Some((address, reading)) = ads.update(
            &observation.0,
            observation.1,
            &observation.2,
            started.elapsed().as_millis() as u64,
        ) {
            received(address, reading)?;
        }
    }
}
