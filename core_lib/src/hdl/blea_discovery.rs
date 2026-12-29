// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

//! Discover phones that are advertising as Quick Share *receivers* over BLE, so
//! we can send to one whose WiFi is off.
//!
//! `BleListener` already scans, but for a different purpose and a different
//! service: it watches `0xFE2C` to notice that *someone nearby is sharing* and
//! raises a one-bit signal. This one watches `0xFEF3` - the copresence service a
//! discoverable receiver advertises, the same one we advertise in
//! `blea_recv_win` - and surfaces each peer as an `EndpointInfo` the UI can list
//! and the send path can connect to.
//!
//! Addressing: a BLE peer has no IP, so it is reported as `ip = "ble"` and
//! `port = <bluetooth address>`. The frontend builds its target as
//! `ip + ":" + port`, giving `ble:<address>`, which `TcpServer::connect`
//! recognises and routes down the BLE path instead of `TcpStream::connect`.

use std::collections::HashMap;

use anyhow::anyhow;
use btleplug::api::{
    Central, CentralEvent, CentralState, Manager as _, Peripheral as _, ScanFilter,
};
use btleplug::platform::{Adapter, Manager};
use futures::stream::StreamExt;
use tokio::sync::broadcast::Sender;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::EndpointInfo;
use crate::utils::DeviceType;

const INNER_NAME: &str = "BleDiscovery";

/// Peripherals we have discovered this session, by address.
///
/// The send path must not re-find a peer by scanning again: BLE addresses here
/// are random resolvable private addresses that rotate, so by the time the user
/// picks a target its address may already be stale - and a second concurrent
/// scan on a fresh adapter doesn't reliably repopulate `peripherals()` anyway.
/// Every attempt failed with "no longer advertising" for exactly that reason.
/// Hold the handle discovery already has instead.
static DISCOVERED: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, btleplug::platform::Peripheral>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Every address a given device name has been seen at this session.
///
/// BLE addresses here are resolvable private addresses and **rotate** - one
/// Pixel produced three in two minutes. Each rotation looks like a new device,
/// which is why the same phone appeared in the list repeatedly, and why picking
/// an older entry failed with "Not connected": that address no longer exists.
/// The device *name* is the stable identity, so remember which addresses belong
/// to it and repoint all of them at the newest peripheral.
static NAME_ADDRESSES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Vec<String>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The L2CAP channel each listed device takes Nearby connections on, by name.
///
/// By name for the same reason as `NAME_ADDRESSES`: the address the PSM was
/// advertised from has usually rotated by the time the user picks the device.
/// Linux only, because only there does the send path open that channel - see
/// `blea_l2cap`.
#[cfg(target_os = "linux")]
static PEER_PSMS: std::sync::Mutex<PeerPsms> = std::sync::Mutex::new(PeerPsms::new());

/// Most channels remembered at once.
///
/// The names are whatever nearby devices advertise, to anyone and before any
/// authentication, so one device making names up must not be able to grow the
/// list without end. Far more than the phones in range of one scan; a real one
/// pushed out by invented names is sent to over the GATT socket instead.
#[cfg(target_os = "linux")]
const MAX_PEER_PSMS: usize = 64;

/// Device names and their channels, oldest first, never more than
/// `MAX_PEER_PSMS` of them.
#[cfg(target_os = "linux")]
struct PeerPsms(std::collections::VecDeque<(String, u16)>);

#[cfg(target_os = "linux")]
impl PeerPsms {
    const fn new() -> Self {
        Self(std::collections::VecDeque::new())
    }

    /// Record the channel `name` advertises now, dropping the one recorded
    /// longest ago when the list is full.
    fn remember(&mut self, name: String, psm: u16) {
        self.0.retain(|(known, _)| *known != name);
        if self.0.len() >= MAX_PEER_PSMS {
            self.0.pop_front();
        }
        self.0.push_back((name, psm));
    }

    fn get(&self, name: &str) -> Option<u16> {
        self.0
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, psm)| *psm)
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// The L2CAP channel advertised by the device listed at `address`, if any.
#[cfg(target_os = "linux")]
pub fn discovered_psm(address: &str) -> Option<u16> {
    let name = name_for_address(address)?;
    PEER_PSMS.lock().ok().and_then(|p| p.get(&name))
}

/// Record a peripheral under `name`, and repoint every address previously seen
/// for that name at it, so a stale entry in the UI still connects.
fn remember_peer(name: &str, address: &str, peripheral: &btleplug::platform::Peripheral) {
    let addresses = {
        let Ok(mut names) = NAME_ADDRESSES.lock() else {
            return;
        };
        let entry = names.entry(name.to_string()).or_default();
        if !entry.iter().any(|a| a == address) {
            entry.push(address.to_string());
        }
        entry.clone()
    };

    if let Ok(mut found) = DISCOVERED.lock() {
        for a in addresses {
            found.insert(a, peripheral.clone());
        }
    }
}

/// True if this name has already been listed, i.e. this is a rotated address for
/// a device the user can already see.
fn already_listed(name: &str) -> bool {
    NAME_ADDRESSES
        .lock()
        .map(|n| n.contains_key(name))
        .unwrap_or(false)
}

/// The peripheral discovery found at this address, if it is still known.
pub fn discovered_peripheral(address: &str) -> Option<btleplug::platform::Peripheral> {
    DISCOVERED.lock().ok().and_then(|m| m.get(address).cloned())
}

/// The device name we listed this address under, if any.
fn name_for_address(address: &str) -> Option<String> {
    NAME_ADDRESSES.lock().ok().and_then(|n| {
        n.iter()
            .find(|(_, addrs)| addrs.iter().any(|a| a == address))
            .map(|(name, _)| name.clone())
    })
}

/// Scan briefly and return a *fresh* handle for whatever device was listed at
/// `address`.
///
/// Handles go stale. These are resolvable private addresses that rotate every
/// couple of minutes, and the handle we cached at discovery time stops working
/// once the peer has moved - `connect()` then fails with "Not connected" even
/// though nothing is wrong with the peer or the link. Discovery only refreshes
/// while it is running, which it is not once the user has stopped scanning.
///
/// Matching is by *name*, because that is the only stable identity here - the
/// address we were given is by definition the one that expired.
pub async fn refresh_peripheral(address: &str) -> Option<btleplug::platform::Peripheral> {
    let wanted = name_for_address(address)?;
    info!("{INNER_NAME}: refreshing a stale handle for {wanted}");

    let manager = Manager::new().await.ok()?;
    let adapter = manager.adapters().await.ok()?.into_iter().next()?;
    // Subscribed before the scan starts, so its first advertisements are seen.
    let mut events = adapter.events().await.ok()?;
    if let Err(e) = start_scan(&adapter).await {
        warn!("{INNER_NAME}: could not scan to refresh {wanted}: {e}");
        return None;
    }

    // Driven by advertisements as they arrive; this used to poll
    // `peripherals()` every 400 ms. Each advertiser is identified the way
    // discovery does it: by the name in its 0xFEF3 service data when the
    // advertisement carries one, and over GATT only for the fast form, which
    // has none. The old refresh only ever read GATT, which never found a phone
    // that puts its full advertisement in the service data. One that could not
    // be read gets another go on its next advertisement.
    //
    // The bound stands in for the phone having gone out of range, which no
    // event reports: without it a send to a phone that left would sit in
    // "Connecting..." for good. It bounds the wait for advertisements and not a
    // read already under way, which has `IDENTIFY_BOUND` of its own: a read cut
    // off from outside never gets to disconnect.
    let gone = tokio::time::sleep(REFRESH_BOUND);
    tokio::pin!(gone);
    let mut scanning = true;
    let mut identified = std::collections::HashSet::new();
    let found = loop {
        let event = tokio::select! {
            biased;
            _ = &mut gone => break None,
            event = events.next() => event,
        };
        let Some(event) = event else {
            break None;
        };
        let CentralEvent::ServiceDataAdvertisement { id, service_data } = event else {
            continue;
        };
        let Some(data) = service_data.get(&SERVICE_UUID_COPRESENCE) else {
            continue;
        };
        if identified.contains(&id) {
            continue;
        }
        // The name when the advertisement carries one, otherwise how
        // many GATT slots to look for it in: one for the fast form, the
        // header's own count when a header is all there is.
        let (advertised_name, slots) = match super::parse_peer_advertisement(data) {
            Some(advertised) => (advertised.name, 1),
            None => match readable_header(data) {
                Some(header) => (None, header.slots),
                None => {
                    // Some other use of the copresence service.
                    identified.insert(id);
                    continue;
                }
            },
        };
        let Ok(p) = adapter.peripheral(&id).await else {
            continue;
        };
        let name = match advertised_name {
            Some(name) => Some(name),
            None => {
                // This scan is the one left running during a send, and it
                // would hold the read's connection off like any other.
                if SCAN_HOLDS_OFF_CONNECT && scanning {
                    if let Err(e) = adapter.stop_scan().await {
                        debug!("{INNER_NAME}: could not stop the refresh scan: {e}");
                    }
                    scanning = false;
                }
                read_peer_advertisement(&p, slots)
                    .await
                    .map(|(name, _)| name)
            }
        };
        if name.as_deref() == Some(wanted.as_str()) {
            break Some(p);
        }
        // One that could not be read is looked at again on its next
        // advertisement.
        if name.is_some() {
            identified.insert(id);
        }
        if !scanning {
            if let Err(e) = start_scan(&adapter).await {
                warn!("{INNER_NAME}: could not go on scanning for {wanted}: {e}");
                break None;
            }
            scanning = true;
        }
    };

    if scanning {
        if let Err(e) = adapter.stop_scan().await {
            debug!("{INNER_NAME}: could not stop the refresh scan: {e}");
        }
    }
    match &found {
        Some(p) => {
            let addr = p.address().to_string();
            remember_peer(&wanted, &addr, p);
            info!("{INNER_NAME}: {wanted} is now at {addr}");
        }
        None => warn!("{INNER_NAME}: could not find {wanted} again; it may be out of range"),
    }
    found
}

/// The copresence service a discoverable Quick Share receiver advertises.
const SERVICE_UUID_COPRESENCE: Uuid = super::COPRESENCE_SERVICE_UUID;

/// Slot 0 of the copresence service: a peer's full BleAdvertisement. Slot `n`
/// is the same UUID with `n` in its low bits (google/nearby
/// `GenerateAdvertisementUuid`), one slot per service the peer advertises.
const ADV_SLOT0_UUID: Uuid = uuid::uuid!("00000000-0000-3000-8000-000000000000");

/// Whether a peer that advertises only a header is connected to and read.
///
/// On Linux only, where it was built and run. Reading one opens a GATT
/// connection to a phone discovery used to pass over, and on Windows a GATT read
/// that meets the phone's own session has failed transfers before. Nobody has
/// run this against a phone there, so such a peer is still left alone as some
/// other use of the copresence service.
const READ_HEADER_ONLY_PEERS: bool = cfg!(target_os = "linux");

/// The header of a peer whose advertisement is a header and nothing else, if
/// it is one we read.
fn readable_header(advertised: &[u8]) -> Option<super::ble_receiver::AdvertisementHeader> {
    if !READ_HEADER_ONLY_PEERS {
        return None;
    }
    super::parse_advertisement_header(advertised)
}

/// How many times a peer advertising only a header is read before it is given
/// up on. Stands in for "this is not a Quick Share receiver", which a read that
/// fails cannot tell from a link that dropped: the retries are driven by the
/// peer's own advertisements, and this stops a device whose bloom filter merely
/// collides with ours from being connected to for as long as it is in range.
const MAX_HEADER_READS: u8 = 3;

/// How long reading a peer's advertisement may take. Stands in for the answer
/// a device that accepts a connection and then says nothing never sends, which
/// no event marks as missing.
const IDENTIFY_BOUND: std::time::Duration = std::time::Duration::from_secs(8);

/// How long a refresh looks for the peer before the send is told it is gone.
/// Stands in for the phone having left range, which no event reports.
const REFRESH_BOUND: std::time::Duration = std::time::Duration::from_secs(8);

/// Whether a running scan holds off a connection, so that scans stop for one.
///
/// On Linux the kernel starts an LE connection when it next hears the peer
/// advertise, and while a scan runs the controller reports each advertiser once
/// per scan window: 10.24 s, then a new window. A connect made inside the window
/// the peer was just reported in waits for the next, and was dropped before it
/// began ("Connect Failed ... Disconnected" in btmon, with no LE Create
/// Connection before it). With every scan of ours stopped the kernel listens
/// afresh and connects at once. Windows connects through a running scan, and
/// stopping one there would only hide other peers for the length of the read.
const SCAN_HOLDS_OFF_CONNECT: bool = cfg!(target_os = "linux");

/// Which advertisement slot a characteristic serves, if it is one of the first
/// `slots`.
fn advertisement_slot(uuid: Uuid, slots: u8) -> Option<u8> {
    let offset = uuid.as_u128().checked_sub(ADV_SLOT0_UUID.as_u128())?;
    u8::try_from(offset).ok().filter(|slot| *slot < slots)
}

/// Connect briefly, read the peer's first `slots` advertisement slots, and pull
/// the device name and type out of the one that is NearbySharing. `None` if it
/// isn't a Quick Share receiver.
///
/// A phone advertising in the fast form keeps NearbySharing in slot 0. One
/// advertising only a header has a slot per service, in no promised order, so
/// each is read until one parses.
///
/// The connection is dropped afterwards: the send path reconnects when the user
/// actually picks this target. Bounded, because a device that accepts a
/// connection and then never answers would otherwise stall discovery; the bound
/// stands in for that answer, which a silent device never sends and no event
/// marks as missing.
async fn read_peer_advertisement(
    peripheral: &btleplug::platform::Peripheral,
    slots: u8,
) -> Option<(String, u8)> {
    // Stops discovery's scan and the alert listener's for the length of the
    // read - see `SCAN_HOLDS_OFF_CONNECT`. A refresh stops its own.
    #[cfg(target_os = "linux")]
    let _pause = DiscoveryPause::new();

    let work = async {
        if !peripheral.is_connected().await.ok()? {
            if let Err(e) = peripheral.connect().await {
                debug!("{INNER_NAME}: could not connect to read an advertisement: {e}");
                return None;
            }
        }
        if let Err(e) = peripheral.discover_services().await {
            debug!("{INNER_NAME}: could not list a peer's GATT services: {e}");
            return None;
        }
        let mut read = 0usize;
        for slot in peripheral
            .characteristics()
            .into_iter()
            .filter(|c| advertisement_slot(c.uuid, slots).is_some())
        {
            // A slot that won't read belongs to a service that has stopped
            // advertising; the next one may still be ours.
            let Ok(value) = peripheral.read(&slot).await else {
                continue;
            };
            read += 1;
            if let Some(found) = super::parse_full_advertisement(&value) {
                return Some(found);
            }
        }
        debug!("{INNER_NAME}: none of the {read} advertisement slot(s) read was NearbySharing");
        None
    };

    let result = match tokio::time::timeout(IDENTIFY_BOUND, work).await {
        Ok(found) => found,
        Err(_) => {
            debug!("{INNER_NAME}: no answer reading a peer's advertisement, giving up on it");
            None
        }
    };

    // Don't hold connections to every device in range.
    let _ = peripheral.disconnect().await;
    result
}

/// Names already reported over mDNS this session.
///
/// A phone with WiFi on is found by *both* transports and would otherwise be
/// listed twice, with no way for the user to tell which entry is which. LAN wins
/// when it is available: it is orders of magnitude faster than BLE's ~20 KB/s,
/// so a BLE entry for a peer we can already reach over the network is never the
/// one to pick.
static LAN_NAMES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Where to publish endpoint changes, so a peer that turns up on the LAN can
/// retract its own BLE listing. Set while `BleDiscovery` is running.
static BLE_SENDER: std::sync::Mutex<Option<Sender<EndpointInfo>>> = std::sync::Mutex::new(None);

/// Record a peer found over mDNS, and retract any BLE entry for the same device.
///
/// Event-driven supersede, replacing a fixed head start. BLE advertisements
/// arrive in about a second while an mDNS service takes longer to resolve, so
/// the old code simply *waited* 4s before listing anything over BLE, hoping mDNS
/// would win. That is a guess with a timer: too short and a LAN peer still gets
/// listed as a slow BLE target, too long and every genuinely BLE-only peer is
/// delayed for nothing.
///
/// Instead, list BLE immediately and let this retract it when the mDNS event
/// actually arrives. The user sees peers ~4s sooner, and LAN still wins whenever
/// it is available - decided by the event rather than by a deadline.
pub fn note_lan_peer(name: &str) {
    let newly_known = LAN_NAMES
        .lock()
        .map(|mut s| s.insert(name.to_string()))
        .unwrap_or(false);
    if !newly_known {
        return;
    }

    // Drop any BLE entries already shown for this device. The frontend removes
    // an endpoint sent with only its id, the same way mDNS reports a service
    // going away.
    let addresses = NAME_ADDRESSES
        .lock()
        .ok()
        .and_then(|n| n.get(name).cloned())
        .unwrap_or_default();
    if addresses.is_empty() {
        return;
    }
    if let Ok(guard) = BLE_SENDER.lock() {
        if let Some(sender) = guard.as_ref() {
            for id in addresses {
                debug!("{INNER_NAME}: {name} is on the LAN now, retracting its BLE entry {id}");
                let _ = sender.send(EndpointInfo {
                    id,
                    ..Default::default()
                });
            }
        }
    }
}

/// Forget the LAN peers seen so far. Called when discovery restarts, so a peer
/// that has since left the network isn't suppressed forever.
pub fn clear_lan_peers() {
    if let Ok(mut s) = LAN_NAMES.lock() {
        s.clear();
    }
    // Also forget which addresses belonged to which device: a new scan should
    // list what is actually in range now, not what was here an hour ago.
    if let Ok(mut n) = NAME_ADDRESSES.lock() {
        n.clear();
    }
    if let Ok(mut d) = DISCOVERED.lock() {
        d.clear();
    }
    #[cfg(target_os = "linux")]
    if let Ok(mut p) = PEER_PSMS.lock() {
        p.clear();
    }
}

fn known_on_lan(name: &str) -> bool {
    LAN_NAMES.lock().map(|s| s.contains(name)).unwrap_or(false)
}

/// How many transfers are in flight. Discovery stops scanning while any are.
///
/// A BLE scan and a BLE connection compete for the same radio: scanning through
/// a transfer cut throughput from ~20 KB/s to 3-4 KB/s, and a starved link
/// during connection setup is also the likeliest source of the first-connection
/// handshake failures. A `watch` rather than a Notify because discovery must not
/// miss the change - once scanning stops there are no BLE events to wake it, so
/// a lost wakeup would suppress scanning permanently.
static TRANSFER_COUNT: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0usize).0);

/// Pauses BLE discovery for as long as it is held.
///
/// RAII on purpose: a transfer can end by completion, error, cancel or a dropped
/// task, and every one of those must release the pause. A manual
/// `transfer_finished()` would eventually be missed on some error path and leave
/// the app permanently unable to discover anything.
pub struct DiscoveryPause;

impl DiscoveryPause {
    pub fn new() -> Self {
        TRANSFER_COUNT.send_modify(|n| *n += 1);
        Self
    }
}

impl Default for DiscoveryPause {
    fn default() -> Self {
        Self::new()
    }
}

/// Follows how many `DiscoveryPause`s are held, for the alert listener's scan
/// to stand down with discovery's.
#[cfg(target_os = "linux")]
pub fn discovery_pauses() -> tokio::sync::watch::Receiver<usize> {
    TRANSFER_COUNT.subscribe()
}

/// Held by whichever of our scans is asking BlueZ to start, until BlueZ has
/// answered.
///
/// BlueZ keeps a single start request waiting on the controller
/// (`adapter->client` in its `start_discovery`). A second client asking before
/// the first is answered takes that place, and the first is never answered.
/// Discovery, a refresh and the alert listener are separate clients, and they
/// start again at the same moment: when a `DiscoveryPause` is released.
#[cfg(target_os = "linux")]
static SCAN_STARTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A turn at asking BlueZ to start a scan - see `SCAN_STARTS`.
#[cfg(target_os = "linux")]
pub async fn scan_start_turn() -> tokio::sync::MutexGuard<'static, ()> {
    SCAN_STARTS.lock().await
}

/// Starts an unfiltered scan on `adapter`.
async fn start_scan(adapter: &Adapter) -> btleplug::Result<()> {
    #[cfg(target_os = "linux")]
    let _turn = scan_start_turn().await;
    adapter.start_scan(ScanFilter::default()).await
}

/// Outbound BLE transfers only - see `AdvertisePause`. A `watch` so the Linux
/// advertiser can wait on it rather than poll.
static BLE_SEND_COUNT: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0usize).0);

/// Pauses the BLE *receiver advertisement* while we are sending over BLE.
///
/// Deliberately separate from `DiscoveryPause` rather than sharing its counter.
/// `DiscoveryPause` is also held by inbound sessions, and stopping the
/// advertisement is exactly how we drop a peer's GATT connection (see the
/// recycle in `blea_recv_win`) - so pausing on an inbound transfer would tear
/// down the very session being paused for. This counts outbound BLE sends only,
/// where our GATT server has no session to lose.
pub struct AdvertisePause;

impl AdvertisePause {
    pub fn new() -> Self {
        BLE_SEND_COUNT.send_modify(|n| *n += 1);
        Self
    }
}

impl Default for AdvertisePause {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AdvertisePause {
    fn drop(&mut self) {
        BLE_SEND_COUNT.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Follows how many BLE sends are running.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn ble_sends() -> tokio::sync::watch::Receiver<usize> {
    BLE_SEND_COUNT.subscribe()
}

/// Whether a BLE send is under way, from before its connection is made.
///
/// Discovery starts no connection of its own while one is. A phone can
/// advertise from two addresses at once - a Pixel 11 does, its full
/// advertisement from one and its header from another - so the device a read
/// would connect to may be the one being sent to. The read then gets the
/// link, and the send's connection to the other address sat unanswered until
/// the kernel gave up on it, twenty seconds later.
///
/// Linux only, where that was seen and where BlueZ makes one connection at a
/// time; the other platforms keep reading as they did.
#[cfg(target_os = "linux")]
fn sending_over_ble() -> bool {
    *BLE_SEND_COUNT.borrow() > 0
}

impl Drop for DiscoveryPause {
    fn drop(&mut self) {
        TRANSFER_COUNT.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Publish a peer, unless it is reachable over the LAN or already listed.
///
/// Free-standing so the concurrent identification tasks can call it; the shared
/// maps are global and mutex-guarded, so this is safe from any task.
fn list_peer(
    sender: &Sender<EndpointInfo>,
    name: String,
    device_type: u8,
    address: &str,
    peripheral: &btleplug::platform::Peripheral,
) {
    // Already reachable over the network - don't offer a second, far slower way
    // to reach the same phone. `RQS_LIST_BLE_ON_LAN` lists it anyway, so the
    // BLE-initiated send can be tested with a phone that stays on the LAN.
    if known_on_lan(&name) && std::env::var_os("RQS_LIST_BLE_ON_LAN").is_none() {
        debug!("{INNER_NAME}: {name} is already on the LAN, not listing it over BLE");
        return;
    }

    // A rotated address for a device already in the list. Point its old
    // addresses at this peripheral so the entry the user is looking at still
    // works, but don't list it again.
    if already_listed(&name) {
        remember_peer(&name, address, peripheral);
        debug!("{INNER_NAME}: {name} reappeared at {address}, refreshed");
        return;
    }
    remember_peer(&name, address, peripheral);

    let ei = EndpointInfo {
        fullname: address.to_string(),
        id: address.to_string(),
        name: Some(name),
        ip: Some("ble".to_string()),
        port: Some(address.to_string()),
        rtype: Some(DeviceType::from_raw_value(device_type)),
        present: Some(true),
        qr_match: Some(false),
    };
    info!("{INNER_NAME}: discovered BLE receiver: {ei:?}");
    let _ = sender.send(ei);
}

pub struct BleDiscovery {
    adapter: Adapter,
    sender: Sender<EndpointInfo>,
}

impl BleDiscovery {
    pub async fn new(sender: Sender<EndpointInfo>) -> Result<Self, anyhow::Error> {
        let manager = Manager::new().await?;
        let adapters = manager.adapters().await?;
        if adapters.is_empty() {
            return Err(anyhow!("no bluetooth adapter"));
        }

        Ok(Self {
            adapter: adapters[0].clone(),
            sender,
        })
    }

    pub async fn run(self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("{INNER_NAME}: service starting");

        let mut events = self.adapter.events().await?;
        // Unfiltered. btleplug's ScanFilter is best-effort and the Windows
        // backend largely ignores it, so filtering at the adapter risks getting
        // nothing at all while looking like "no peer is advertising". Match on
        // the UUID below instead, where we can also log what we *did* see.
        start_scan(&self.adapter).await?;

        // Report each peer once. BLE advertisements repeat several times a
        // second, and a phone using a rotating random address would otherwise
        // pile up duplicates in the UI.
        // Peers already identified, and 0xFEF3 advertisers whose payload
        // turned out to be some other copresence service. Neither is looked at
        // again this session.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut not_sharing: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Reads attempted so far on peers that advertise only a header.
        let mut header_reads: HashMap<String, u8> = HashMap::new();

        // Publish through this while we run, so `note_lan_peer` can retract a
        // BLE entry the moment mDNS resolves the same device.
        if let Ok(mut guard) = BLE_SENDER.lock() {
            *guard = Some(self.sender.clone());
        }

        // Owns the concurrent identification tasks. A JoinSet rather than bare
        // `tokio::spawn` so they are reaped as they finish and, more
        // importantly, aborted when the scan stops - a cancelled scan must not
        // leave GATT connections being opened in the background.
        //
        // A task returns the address of a peer it could not read, so that
        // peer's next advertisement gets another go.
        let mut identifiers: tokio::task::JoinSet<Option<String>> = tokio::task::JoinSet::new();
        // Watch for transfers so we can get off the radio while one runs.
        let mut transfers = TRANSFER_COUNT.subscribe();
        let mut scanning = true;
        // Bluetooth turned off stops the scan for good; it is started again
        // when the adapter reports the radio back on.
        let mut radio_on = true;
        // Why the loop ended, if not because it was cancelled.
        let mut failure: Option<anyhow::Error> = None;
        // Peripherals an identification task currently holds open. Aborting a
        // task kills it at an await point, so its own `disconnect` never runs -
        // and a GATT connection we keep open stops the peer being discoverable
        // (measured yesterday: the PC vanished from the phone's list until the
        // link was released). Shutdown disconnects whatever is left here.
        let in_flight: std::sync::Arc<
            std::sync::Mutex<HashMap<String, btleplug::platform::Peripheral>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));

        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, breaking");
                    break;
                }
                // Get off the radio while a transfer is running, and back on
                // when it finishes. Scanning through a transfer starves the
                // connection - measured at 3-4 KB/s instead of ~20.
                Ok(()) = transfers.changed() => {
                    let busy = *transfers.borrow() > 0;
                    if busy && scanning {
                        info!("{INNER_NAME}: transfer in progress, pausing the scan");
                        let _ = self.adapter.stop_scan().await;
                        scanning = false;
                    } else if !busy && !scanning && radio_on {
                        info!("{INNER_NAME}: transfers finished, resuming the scan");
                        if let Err(e) = start_scan(&self.adapter).await {
                            warn!("{INNER_NAME}: could not resume scanning: {e}");
                        }
                        scanning = true;
                    }
                }
                // Reap finished identifications so the set doesn't grow for the
                // life of a long scan. Guarded because `join_next` on an empty
                // set returns immediately.
                Some(res) = identifiers.join_next(), if !identifiers.is_empty() => {
                    match res {
                        Ok(Some(unread)) => {
                            seen.remove(&unread);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if !e.is_cancelled() {
                                debug!("{INNER_NAME}: peer identification task failed: {e}");
                            }
                        }
                    }
                }
                e = events.next() => {
                    // An ended stream used to leave this branch dead and the
                    // scan silently over; say so instead.
                    let Some(e) = e else {
                        failure = Some(anyhow!("the Bluetooth adapter stopped reporting events"));
                        break;
                    };
                    if let CentralEvent::StateUpdate(state) = &e {
                        match state {
                            CentralState::PoweredOff if radio_on => {
                                info!("{INNER_NAME}: Bluetooth turned off; scanning again once it is back on");
                                radio_on = false;
                                scanning = false;
                            }
                            CentralState::PoweredOn if !radio_on => {
                                radio_on = true;
                                if *transfers.borrow() == 0 {
                                    match start_scan(&self.adapter).await {
                                        Ok(()) => {
                                            info!("{INNER_NAME}: Bluetooth back on, scanning again");
                                            scanning = true;
                                        }
                                        Err(e) => warn!("{INNER_NAME}: could not scan again: {e}"),
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    let mut advertised: Option<Vec<u8>> = None;
                    let id = match e {
                        CentralEvent::ServiceDataAdvertisement { id, service_data } => {
                            if let Some(data) = service_data.get(&SERVICE_UUID_COPRESENCE) {
                                // The bytes, not just the key. Logging only the
                                // UUID meant a parse failure was indistinguishable
                                // from an empty payload, and cost a test cycle.
                                trace!(
                                    "{INNER_NAME}: 0xFEF3 data from {id:?}: {:02x?}",
                                    data
                                );
                                advertised = Some(data.clone());
                            }
                            // Log every advertiser's services once we know we're
                            // seeing traffic at all. "No peer advertising" and
                            // "we never get the event" look identical without
                            // this, and cost a test cycle each time.
                            trace!(
                                "{INNER_NAME}: service data from {id:?}: {:?}",
                                service_data.keys().collect::<Vec<_>>()
                            );
                            if !service_data.contains_key(&SERVICE_UUID_COPRESENCE) {
                                continue;
                            }
                            id
                        }
                        // Windows often reports the UUID without the payload,
                        // because the advertisement hits the same 31-byte limit
                        // that strips our own (status 4). The UUID alone is
                        // enough to know it is worth connecting to.
                        CentralEvent::ServicesAdvertisement { id, services } => {
                            trace!("{INNER_NAME}: services from {id:?}: {services:?}");
                            if !services.contains(&SERVICE_UUID_COPRESENCE) {
                                continue;
                            }
                            id
                        }
                        _ => continue,
                    };

                    let peripheral = match self.adapter.peripheral(&id).await {
                        Ok(p) => p,
                        Err(e) => {
                            debug!("{INNER_NAME}: no peripheral for {id:?}: {e}");
                            continue;
                        }
                    };

                    let address = peripheral.address().to_string();
                    if seen.contains(&address) || not_sharing.contains(&address) {
                        continue;
                    }

                    // Identify from the advertisement first, and only fall back
                    // to a GATT read.
                    //
                    // Reading slot 0 was the wrong default: *we* serve it over
                    // GATT because Windows drops our 26-byte payload from the
                    // 31-byte advertisement (status 4), but Android fits the
                    // fast form inline and need not expose the characteristic at
                    // all. Connecting to 11 devices and failing to read any was
                    // that assumption, not 11 devices being uninteresting.
                    //
                    // 0xFEF3 is a shared copresence service, so a peer whose
                    // advertisement doesn't parse as NearbySharing isn't a
                    // target - one answered our multiplex request with service
                    // hash b7ef32 rather than fc9f5e.
                    let Some(p) = advertised
                        .as_deref()
                        .and_then(super::parse_peer_advertisement)
                    else {
                        // A header and nothing else: a Pixel showing its
                        // receive screen advertises this way, with its name and
                        // everything else behind GATT. Skipping it as "not
                        // NearbySharing" was why such a phone never appeared
                        // here once it was off the network. Read its slots the
                        // way the fast form's name is read, but with nothing to
                        // fall back on - a header carries no endpoint ID to
                        // list it under.
                        if let Some(header) = advertised.as_deref().and_then(readable_header) {
                            let slots = header.slots;
                            let tries = header_reads.entry(address.clone()).or_insert(0);
                            if *tries >= MAX_HEADER_READS {
                                debug!(
                                    "{INNER_NAME}: {address} advertises a header but could not \
                                     be read as NearbySharing, skipping"
                                );
                                not_sharing.insert(address);
                                continue;
                            }
                            // Not counted as a try, and not marked seen: its
                            // next advertisement after the send is looked at
                            // afresh.
                            #[cfg(target_os = "linux")]
                            if sending_over_ble() {
                                continue;
                            }
                            *tries += 1;
                            seen.insert(address.clone());
                            debug!(
                                "{INNER_NAME}: {address} advertises a {slots}-slot header, \
                                 reading it over GATT"
                            );

                            let sender = self.sender.clone();
                            let peripheral = peripheral.clone();
                            let in_flight = in_flight.clone();
                            if let Ok(mut m) = in_flight.lock() {
                                m.insert(address.clone(), peripheral.clone());
                            }
                            identifiers.spawn(async move {
                                let found = read_peer_advertisement(&peripheral, slots).await;
                                if let Ok(mut m) = in_flight.lock() {
                                    m.remove(&address);
                                }
                                match found {
                                    Some((name, device_type)) => {
                                        // Before it is listed, so a send
                                        // started the moment it appears
                                        // already knows the channel.
                                        #[cfg(target_os = "linux")]
                                        if let (Some(psm), Ok(mut psms)) =
                                            (header.psm, PEER_PSMS.lock())
                                        {
                                            psms.remember(name.clone(), psm);
                                        }
                                        list_peer(
                                            &sender,
                                            name,
                                            device_type,
                                            &address,
                                            &peripheral,
                                        );
                                        None
                                    }
                                    None => Some(address),
                                }
                            });
                            continue;
                        }

                        // Marking these seen up front lost real peers: a
                        // UUID-only advertisement has nothing to parse yet, and
                        // the one carrying the payload was then never looked at.
                        // Only a payload that is genuinely something else rules
                        // the device out.
                        if advertised.is_some() {
                            debug!(
                                "{INNER_NAME}: {address} advertises 0xFEF3 but not NearbySharing, \
                                 skipping"
                            );
                            not_sharing.insert(address);
                        }
                        continue;
                    };
                    // The fast form has to be read over GATT for its name; see
                    // `sending_over_ble` for why that waits. Left unseen, so it
                    // is read once the send is over.
                    #[cfg(target_os = "linux")]
                    if p.name.is_none() && sending_over_ble() {
                        continue;
                    }
                    seen.insert(address.clone());

                    match p.name {
                        // Full form: the name came with it, so publish straight
                        // away - no connection needed.
                        Some(name) => {
                            // Before it is listed, for the reason the header
                            // path gives above.
                            #[cfg(target_os = "linux")]
                            if let (Some(psm), Ok(mut psms)) = (
                                advertised
                                    .as_deref()
                                    .and_then(super::ble_receiver::advertised_psm),
                                PEER_PSMS.lock(),
                            ) {
                                psms.remember(name.clone(), psm);
                            }
                            list_peer(&self.sender, name, p.device_type, &address, &peripheral)
                        }
                        // Fast form carries no name, so it has to be read over
                        // GATT. Do that concurrently: the read costs a connect
                        // and is bounded at 8s, and inline it stalled the whole
                        // event loop - one unresponsive device delayed every
                        // other peer's listing behind it.
                        None => {
                            let sender = self.sender.clone();
                            let peripheral = peripheral.clone();
                            let address = address.clone();
                            let endpoint_id = p.endpoint_id;
                            let device_type = p.device_type;
                            let in_flight = in_flight.clone();
                            if let Ok(mut m) = in_flight.lock() {
                                m.insert(address.clone(), peripheral.clone());
                            }
                            identifiers.spawn(async move {
                                let (name, device_type) =
                                    match read_peer_advertisement(&peripheral, 1).await {
                                        Some(v) => v,
                                        None => (
                                            format!(
                                                "Quick Share device ({})",
                                                String::from_utf8_lossy(&endpoint_id)
                                            ),
                                            device_type,
                                        ),
                                    };
                                // Ran to completion, so it closed its own
                                // connection - nothing for shutdown to clean up.
                                if let Ok(mut m) = in_flight.lock() {
                                    m.remove(&address);
                                }
                                list_peer(&sender, name, device_type, &address, &peripheral);
                                None
                            });
                        }
                    }
                }
            }
        }

        // Abort any identification still in flight and wait for it to unwind,
        // so nothing is left opening GATT connections after the scan is over.
        identifiers.shutdown().await;

        // Release links the aborted tasks were holding. They died at an await,
        // so their own disconnect never ran.
        let stranded: Vec<btleplug::platform::Peripheral> = in_flight
            .lock()
            .map(|mut m| m.drain().map(|(_, p)| p).collect())
            .unwrap_or_default();
        for p in stranded {
            debug!("{INNER_NAME}: releasing a peripheral left connected by an aborted identify");
            let _ = p.disconnect().await;
        }

        let _ = self.adapter.stop_scan().await;
        // Stop retracting through a sender that is no longer being listened to.
        if let Ok(mut guard) = BLE_SENDER.lock() {
            *guard = None;
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{PeerPsms, MAX_PEER_PSMS};

    #[test]
    fn peer_psms_stay_bounded_and_drop_the_oldest() {
        let mut psms = PeerPsms::new();
        for n in 0..=MAX_PEER_PSMS {
            psms.remember(format!("invented {n}"), 0x0080);
        }
        assert_eq!(psms.0.len(), MAX_PEER_PSMS);
        assert_eq!(psms.get("invented 0"), None);
        assert_eq!(psms.get("invented 1"), Some(0x0080));
    }

    #[test]
    fn a_name_seen_again_keeps_one_entry_with_the_new_channel() {
        let mut psms = PeerPsms::new();
        psms.remember("Pixel".to_string(), 0x0081);
        psms.remember("Pixel".to_string(), 0x0083);
        assert_eq!(psms.0.len(), 1);
        assert_eq!(psms.get("Pixel"), Some(0x0083));
    }
}
