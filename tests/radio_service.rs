use anyhow::{Context, Result, ensure};
use humidity_monitor::{
    Store,
    bluez::{self, Backlog, Timing},
    timers, unix_now,
};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    num::NonZeroUsize,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};
use switchbot_meter::{Address, AlertState, Event, Policy, Reading};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, connection::Builder};

const PATH: &str = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
const TIMING: Timing = Timing {
    health: Duration::from_millis(200),
    reconnect: Duration::from_millis(100),
};
const FLOOD: usize = 1000;
const BACKLOG: NonZeroUsize = NonZeroUsize::new(16).unwrap();

fn target() -> Address {
    "AA:BB:CC:DD:EE:FF".parse().unwrap()
}

struct Bus(Child);
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Radio {
    starts: AtomicUsize,
    checks: AtomicUsize,
    unanswered: AtomicUsize,
}

struct Adapter(Arc<Radio>);
#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn set_discovery_filter(&self, filter: HashMap<String, OwnedVariant>) -> zbus::fdo::Result<()> {
        if filter
            .get("Transport")
            .and_then(|v| <&str>::try_from(v).ok())
            != Some("le")
            || filter
                .get("DuplicateData")
                .and_then(|v| bool::try_from(v).ok())
                != Some(true)
        {
            return Err(zbus::fdo::Error::InvalidArgs(
                "expected duplicate LE data".into(),
            ));
        }
        Ok(())
    }
    fn start_discovery(&self) {
        self.0.starts.fetch_add(1, SeqCst);
    }
    #[zbus(property)]
    async fn discovering(&self) -> bool {
        self.0.checks.fetch_add(1, SeqCst);
        if self
            .0
            .unanswered
            .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            std::future::pending::<()>().await;
        }
        self.0.starts.load(SeqCst) > 0
    }
}

struct BlueZ {
    connection: Connection,
    radio: Arc<Radio>,
    address: String,
    _daemon: Bus,
}

impl BlueZ {
    async fn start() -> Result<Self> {
        let mut daemon = Bus(Command::new("dbus-daemon")
            .args([
                "--session",
                "--address=unix:tmpdir=/tmp",
                "--nofork",
                "--print-address=1",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .context("start private D-Bus daemon")?);
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut address)?;
        let address = address.trim().to_owned();
        let radio = Arc::new(Radio::default());
        let connection = Builder::address(address.as_str())
            .name("org.bluez")
            .serve_at("/org/bluez/hci0", Adapter(radio.clone()))
            .build()
            .await?;
        Ok(Self {
            connection,
            radio,
            address,
            _daemon: daemon,
        })
    }

    fn connect(&self) -> impl Fn() -> Builder<'static> + Send + 'static {
        let address = self.address.clone();
        move || Builder::address(address.as_str())
    }

    fn starts(&self) -> usize {
        self.radio.starts.load(SeqCst)
    }

    fn checks(&self) -> usize {
        self.radio.checks.load(SeqCst)
    }

    async fn changed(&self, path: &str, properties: HashMap<&str, Variant<'_>>) -> Result<()> {
        self.connection
            .emit_signal(
                None::<&str>,
                path,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &("org.bluez.Device1", properties, Vec::<String>::new()),
            )
            .await?;
        Ok(())
    }

    async fn reading(&self, humidity: u8) -> Result<()> {
        self.changed(PATH, advertisement(humidity)).await
    }

    async fn flood(&self) -> Result<()> {
        for _ in 0..FLOOD {
            self.changed(PATH, HashMap::from([("RSSI", Variant::from(-65i16))]))
                .await?;
        }
        Ok(())
    }
}

fn advertisement(humidity: u8) -> HashMap<&'static str, Variant<'static>> {
    let service = HashMap::from([(
        "0000fd3d-0000-1000-8000-00805f9b34fb",
        Variant::from(vec![b'w', 0, 100]),
    )]);
    let manufacturer = HashMap::from([(
        2409u16,
        Variant::from(vec![
            0xaa_u8, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x36, 3, 2, 0x96, humidity, 0,
        ]),
    )]);
    HashMap::from([
        ("ManufacturerData", Variant::from(manufacturer)),
        ("ServiceData", Variant::from(service)),
    ])
}

async fn until(condition: impl Fn() -> bool, unmet: impl FnOnce() -> String) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        ensure!(Instant::now() < deadline, unmet());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// A store whose first write blocks until the test releases it.
struct StalledStore {
    stalled: Arc<AtomicBool>,
    release: mpsc::Sender<()>,
    recorded: tokio::sync::mpsc::UnboundedReceiver<(i64, u8)>,
}

impl StalledStore {
    fn new() -> (
        Self,
        impl FnMut(i64, Reading) -> Result<()> + Send + 'static,
    ) {
        let stalled = Arc::new(AtomicBool::new(false));
        let (release, released) = mpsc::channel();
        let (sender, recorded) = tokio::sync::mpsc::unbounded_channel();
        let mut stall = Some((stalled.clone(), released));
        let record = move |now, reading: Reading| {
            if let Some((stalled, released)) = stall.take() {
                stalled.store(true, SeqCst);
                released.recv()?;
            }
            Ok(sender.send((now, reading.humidity()))?)
        };
        let store = Self {
            stalled,
            release,
            recorded,
        };
        (store, record)
    }

    async fn stall_on(&self, bluez: &BlueZ, humidity: u8) -> Result<()> {
        until(
            || bluez.starts() == 1,
            || "the collector never started discovery".into(),
        )
        .await?;
        bluez.reading(humidity).await?;
        until(
            || self.stalled.load(SeqCst),
            || "the store never received the first reading".into(),
        )
        .await
    }

    async fn next_stamped(&mut self) -> Result<(i64, u8)> {
        tokio::time::timeout(Duration::from_secs(5), self.recorded.recv())
            .await
            .context("no reading reached the store within five seconds")?
            .context("the collector dropped the store")
    }

    async fn next(&mut self) -> Result<u8> {
        Ok(self.next_stamped().await?.1)
    }
}

/// Waits until BlueZ answers two more health checks, which the scan only asks for while it keeps polling signals.
async fn drained(bluez: &BlueZ, after: &str) -> Result<()> {
    let checks = bluez.checks();
    until(
        || bluez.checks() >= checks + 2,
        || {
            format!(
                "health checks stopped {after}: {} answered",
                bluez.checks() - checks
            )
        },
    )
    .await?;
    ensure!(
        bluez.starts() == 1,
        "the scan reconnected instead of draining {after}"
    );
    Ok(())
}

/// Runs the collector as the receiver's `main` does, on the thread that drives a one-worker runtime, so a blocked collector can't stall the test's runtime.
/// Dropping it stops the collector.
struct Collector {
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Collector {
    fn start(
        bluez: &BlueZ,
        backlog: NonZeroUsize,
        record: impl FnMut(i64, Reading) -> Result<()> + Send + 'static,
        dropped: impl FnMut(usize) + Send + 'static,
    ) -> Self {
        let connect = bluez.connect();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || -> Result<()> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            runtime.block_on(async {
                tokio::select! {
                    result = bluez::collect(connect, "hci0", target(), TIMING, Backlog::new(backlog), record, dropped) => result,
                    _ = stopped => Ok(()),
                }
            })
        });
        Self { _stop: stop }
    }
}

/// Two seconds leave a whole second between the last queued reading and a real loss, since readings carry whole seconds.
const LOSS: i64 = 2;
const TICK: Duration = Duration::from_millis(50);

/// Runs collection and loss timers on one thread as the receiver's `serve` does, with a store whose first write stalls.
struct Receiver {
    store: Store,
    stalled: StalledStore,
    _dir: tempfile::TempDir,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Receiver {
    fn start(bluez: &BlueZ) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let policy = Policy {
            high_above: 90,
            high_seconds: 1,
            recovery_seconds: 1,
            loss_seconds: LOSS,
        };
        let store = Store::open(
            &dir.path().join("meter.redb"),
            target(),
            unix_now()?,
            policy,
            365,
        )?;
        let (stalled, mut stall) = StalledStore::new();
        let writer = Arc::new(Mutex::new(store.clone()));
        let connect = bluez.connect();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || -> Result<()> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let backlog = Backlog::new(BACKLOG);
            let recorder = writer.clone();
            let record = move |now, reading| {
                stall(now, reading)?;
                recorder.lock().unwrap().record(now, reading)
            };
            runtime.block_on(async {
                tokio::select! {
                    result = bluez::collect(connect, "hci0", target(), TIMING, backlog.clone(), record, |_| ()) => result,
                    result = timers(&writer, &backlog, TICK) => result,
                    _ = stopped => Ok(()),
                }
            })
        });
        Ok(Self {
            store,
            stalled,
            _dir: dir,
            _stop: stop,
        })
    }

    /// Stalls the first write past the loss threshold while later readings wait, and returns the stamp of the last one.
    async fn outlast_the_loss_threshold(&mut self, bluez: &BlueZ) -> Result<i64> {
        self.stalled.stall_on(bluez, 40).await?;
        // Readings arrive every half second for longer than the threshold, so the meter never falls silent.
        for humidity in 41..=45 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            bluez.reading(humidity).await?;
        }
        drained(bluez, "while the store stalled").await?;
        self.stalled.release.send(())?;
        let mut last = 0;
        for humidity in 40..=45 {
            let (at, recorded) = self.stalled.next_stamped().await?;
            assert_eq!(recorded, humidity);
            last = at;
        }
        Ok(last)
    }

    fn events(&mut self) -> Result<Vec<(Event, i64)>> {
        let mut events = Vec::new();
        while let Some((id, event, at)) = self.store.pending()? {
            events.push((event, at));
            self.store.acknowledge(id)?;
        }
        Ok(events)
    }
}

#[test]
fn collection_refuses_to_record_on_a_thread_that_runs_the_scan() -> Result<()> {
    let collect = || async {
        tokio::time::timeout(
            Duration::from_secs(5),
            bluez::collect(
                Builder::session,
                "hci0",
                target(),
                TIMING,
                Backlog::new(BACKLOG),
                |_, _| Ok(()),
                |_| (),
            ),
        )
        .await
    };
    let single = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let shared = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    for (runtime, result) in [
        ("a current-thread runtime", single.block_on(collect())),
        (
            "a worker task",
            shared.block_on(async { tokio::spawn(collect()).await })?,
        ),
    ] {
        let error = result
            .with_context(|| format!("collection started on {runtime}"))?
            .expect_err("collection returned without an error");
        assert!(error.to_string().contains("thread"), "{error:#}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn isolated_bluez_signals_reach_sqlite_and_incomplete_updates_do_not_refresh_it() -> Result<()>
{
    let bluez = BlueZ::start().await?;
    let client = Builder::address(bluez.address.as_str()).build().await?;
    let target = target();
    let (seen, mut events) = tokio::sync::mpsc::unbounded_channel::<Reading>();
    let scan = tokio::spawn(async move {
        bluez::scan(
            &client,
            "hci0",
            Some(target),
            Duration::from_secs(15),
            |_, r| Ok(seen.send(r)?),
        )
        .await
    });
    until(|| bluez.starts() > 0, || "discovery never started".into()).await?;
    let props = advertisement(55);
    let object = OwnedObjectPath::try_from(PATH)?;
    bluez
        .connection
        .emit_signal(
            None::<&str>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesAdded",
            &(
                object,
                HashMap::from([("org.bluez.Device1", props.clone())]),
            ),
        )
        .await?;
    let first = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await?
        .context("radio task stopped")?;
    let cfg = humidity_monitor::Config::parse(
        "address='AA:BB:CC:DD:EE:FF'\ndatabase='meter.sqlite'\n[policy]\nhigh_above=55\nhigh_seconds=1800\nrecovery_seconds=300\nloss_seconds=600",
    )?;
    let dir = tempfile::tempdir()?;
    let mut store = humidity_monitor::Store::open(
        &dir.path().join("meter.sqlite"),
        target,
        0,
        cfg.policy,
        365,
    )?;
    store.record(100, first)?;
    bluez
        .changed(
            PATH,
            HashMap::from([("ServiceData", props["ServiceData"].clone())]),
        )
        .await?;
    bluez
        .changed("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01", props.clone())
        .await?;
    ensure!(
        tokio::time::timeout(Duration::from_millis(200), events.recv())
            .await
            .is_err(),
        "incomplete update refreshed reception"
    );
    assert_eq!(store.latest()?.unwrap().received, 100);
    bluez.changed(PATH, props).await?;
    let second = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await?
        .context("collector stopped")?;
    store.record(180, second)?;
    assert_eq!(store.history(0, 181, 10)?.len(), 2);
    scan.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_resumes_after_a_store_stall_outlasts_a_health_check() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let (mut store, record) = StalledStore::new();
    let _collector = Collector::start(&bluez, BACKLOG, record, |_| ());
    store.stall_on(&bluez, 40).await?;
    bluez.flood().await?;
    tokio::time::sleep(TIMING.health * 3).await;
    let checks = bluez.checks();
    store.release.send(())?;
    assert_eq!(store.next().await?, 40);
    bluez.reading(60).await?;
    let next = store.next().await.with_context(|| {
        format!(
            "collection stopped after the store recovered: BlueZ answered {} health checks after the stall and started discovery {} times",
            bluez.checks() - checks,
            bluez.starts(),
        )
    })?;
    assert_eq!(next, 60);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_store_leaves_the_scan_draining_signals() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let (mut store, record) = StalledStore::new();
    let _collector = Collector::start(&bluez, BACKLOG, record, |_| ());
    store.stall_on(&bluez, 40).await?;
    bluez.flood().await?;
    bluez.reading(50).await?;
    bluez.reading(60).await?;
    drained(&bluez, &format!("after {FLOOD} signals")).await?;
    store.release.send(())?;
    for humidity in [40, 50, 60] {
        assert_eq!(store.next().await?, humidity);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_store_still_confirms_high_humidity_from_every_reading() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let (mut store, record) = StalledStore::new();
    let _collector = Collector::start(&bluez, BACKLOG, record, |_| ());
    store.stall_on(&bluez, 56).await?;
    // The next whole second completes a one-second confirmation.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    bluez.reading(57).await?;
    bluez.reading(40).await?;
    drained(&bluez, "while the store stalled").await?;
    store.release.send(())?;
    let mut recorded = Vec::new();
    while recorded.last().is_none_or(|&(_, humidity)| humidity != 40) {
        recorded.push(store.next_stamped().await?);
    }
    let mut alerts = AlertState::new(
        recorded[0].0,
        Policy {
            high_above: 55,
            high_seconds: 1,
            recovery_seconds: 1,
            loss_seconds: 600,
        },
    );
    let events: Vec<_> = recorded
        .iter()
        .flat_map(|&(at, humidity)| alerts.advance(at, Some(humidity)))
        .collect();
    let humidity: Vec<_> = recorded.iter().map(|&(_, humidity)| humidity).collect();
    assert_eq!((humidity, events), (vec![56, 57, 40], vec![Event::High]));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_queue_drops_the_newest_readings_and_reports_how_many() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let (store, mut record) = StalledStore::new();
    let (log, mut logged) = tokio::sync::mpsc::unbounded_channel();
    let recorded = log.clone();
    let _collector = Collector::start(
        &bluez,
        NonZeroUsize::new(2).unwrap(),
        move |now, reading| {
            record(now, reading)?;
            Ok(recorded.send(Ok(reading.humidity()))?)
        },
        move |count| log.send(Err(count)).unwrap(),
    );
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(5), logged.recv())
            .await?
            .context("the collector stopped")
    };
    store.stall_on(&bluez, 40).await?;
    for humidity in 41..=45 {
        bluez.reading(humidity).await?;
    }
    drained(&bluez, "with a full queue").await?;
    store.release.send(())?;
    let mut entries = Vec::new();
    for _ in 0..4 {
        entries.push(next().await?);
    }
    // The count follows the last queued reading, so it waits until the queue empties.
    assert_eq!(entries, [Ok(40), Ok(41), Ok(42), Err(3)]);
    bluez.reading(60).await?;
    assert_eq!(next().await?, Ok(60));
    Ok(())
}

/// Shutdown and timers share the collector's thread, so they must run between two queued writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_draining_queue_lets_shutdown_run_between_two_records() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let (store, mut record) = StalledStore::new();
    let (log, mut logged) = tokio::sync::mpsc::unbounded_channel();
    let (shutdown, requested) = tokio::sync::oneshot::channel();
    let mut shutdown = Some(shutdown);
    let recorded = log.clone();
    let record = move |now, reading: Reading| {
        record(now, reading)?;
        recorded.send(Some(reading.humidity()))?;
        if reading.humidity() == 41
            && let Some(shutdown) = shutdown.take()
        {
            let _ = shutdown.send(());
        }
        Ok(())
    };
    let connect = bluez.connect();
    std::thread::spawn(move || -> Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            tokio::select! {
                biased;
                _ = requested => Ok(log.send(None)?),
                result = bluez::collect(connect, "hci0", target(), TIMING, Backlog::new(BACKLOG), record, |_| ()) => result,
            }
        })
    });
    store.stall_on(&bluez, 40).await?;
    for humidity in 41..=45 {
        bluez.reading(humidity).await?;
    }
    drained(&bluez, "while the store stalled").await?;
    store.release.send(())?;
    let mut entries = Vec::new();
    while entries.last() != Some(&None) {
        let entry = tokio::time::timeout(Duration::from_secs(5), logged.recv())
            .await?
            .context("the collector stopped without shutting down")?;
        entries.push(entry);
    }
    assert_eq!(entries, [Some(40), Some(41), None]);
    Ok(())
}

/// The newest reading decides a loss, so a tick between queued writes must not judge from an older recorded one.
#[tokio::test(flavor = "multi_thread")]
async fn a_tick_between_queued_writes_declares_no_loss_that_the_queue_disproves() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let mut receiver = Receiver::start(&bluez)?;
    receiver.outlast_the_loss_threshold(&bluez).await?;
    // Ticks after the last write stay within a second of its reading, short of a real loss.
    tokio::time::sleep(TICK * 4).await;
    assert_eq!(receiver.events()?, []);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silence_after_the_queue_drains_declares_a_loss_at_the_next_tick() -> Result<()> {
    let bluez = BlueZ::start().await?;
    let mut receiver = Receiver::start(&bluez)?;
    let last = receiver.outlast_the_loss_threshold(&bluez).await?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = receiver.events()?;
    while events.is_empty() {
        ensure!(
            Instant::now() < deadline,
            "no loss was declared after the queue drained"
        );
        tokio::time::sleep(TICK).await;
        events = receiver.events()?;
    }
    let [(Event::Lost, at)] = events[..] else {
        panic!("expected one loss after the reading at {last}, got {events:?}");
    };
    // A tick in the first second of the silence declares it, unless the thread misses that whole second.
    assert!(
        (last + LOSS..=last + LOSS + 1).contains(&at),
        "the loss at {at} does not follow the reading at {last} by {LOSS} seconds"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_health_check_ends_the_scan_and_the_collector_reconnects() -> Result<()> {
    let bluez = BlueZ::start().await?;
    bluez.radio.unanswered.store(1, SeqCst);
    let client = Builder::address(bluez.address.as_str()).build().await?;
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        bluez::scan(
            &client,
            "hci0",
            Some(target()),
            TIMING.health,
            |_, _| Ok(()),
        ),
    )
    .await
    .context("the scan kept waiting for an unanswered health check")?
    .expect_err("the scan ignored an unanswered health check");
    assert!(error.to_string().contains("health check"), "{error:#}");

    bluez.radio.unanswered.store(1, SeqCst);
    let starts = bluez.starts();
    let (sender, mut recorded) = tokio::sync::mpsc::unbounded_channel();
    let _collector = Collector::start(
        &bluez,
        BACKLOG,
        move |_, reading| Ok(sender.send(reading.humidity())?),
        |_| (),
    );
    until(
        || bluez.starts() == starts + 2,
        || "the collector did not reconnect after an unanswered health check".into(),
    )
    .await?;
    bluez.reading(60).await?;
    let next = tokio::time::timeout(Duration::from_secs(5), recorded.recv()).await?;
    assert_eq!(next, Some(60));
    Ok(())
}
