// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

#[macro_use]
extern crate log;

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::anyhow;
use channel::ChannelMessage;
#[cfg(all(
    feature = "experimental",
    any(target_os = "linux", target_os = "windows")
))]
use hdl::BleAdvertiser;
use hdl::MDnsDiscovery;
use rand::distr::Alphanumeric;
use rand::RngExt;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(feature = "experimental")]
use crate::hdl::BleListener;
use crate::hdl::MDnsServer;
use crate::manager::TcpServer;

/// Bind a TCP listener that accepts both IPv4 and IPv6 peers.
///
/// Windows (and some BSDs) default `IPV6_V6ONLY` to on, which would make an
/// `[::]` socket refuse IPv4 connections, so clear it explicitly to get a
/// single dual-stack socket.
fn bind_dual_stack(port: u32) -> Result<TcpListener, anyhow::Error> {
    let port: u16 = port
        .try_into()
        .map_err(|_| anyhow!("invalid port number: {port}"))?;
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;

    Ok(TcpListener::from_std(socket.into())?)
}

/// Log panics before they reach a foreign callback boundary.
///
/// A panic inside a WinRT `TypedEventHandler` cannot unwind across the
/// `extern "system"` boundary, so the runtime aborts instead - and Windows
/// reports that abort as STATUS_STACK_BUFFER_OVERRUN, which surfaces to the
/// user as a "buffer overrun" crash with *nothing* in the log. The hook runs
/// before unwinding starts, so it is the only place the real message and
/// location survive. Also goes to stderr, because the file logger may never
/// get a chance to flush.
fn install_panic_logger() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let loc = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "unknown location".to_string());
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic payload>".to_string());
            eprintln!("PANIC at {loc}: {msg}");
            error!("PANIC at {loc}: {msg}");
            default(info);
        }));
    });
}

pub mod channel;
mod errors;
mod hdl;
mod manager;
mod qr;
mod utils;

#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use hdl::bluez_experimental;
pub use hdl::{EndpointInfo, OutboundPayload, State, TextPayloadType, Visibility};
pub use manager::SendInfo;
pub use utils::{device_name, is_flatpak, truncate_device_name, DeviceType, MAX_DEVICE_NAME_LEN};

pub mod sharing_nearby {
    include!(concat!(env!("OUT_DIR"), "/sharing.nearby.rs"));
}

pub mod securemessage {
    include!(concat!(env!("OUT_DIR"), "/securemessage.rs"));
}

pub mod securegcm {
    include!(concat!(env!("OUT_DIR"), "/securegcm.rs"));
}

pub mod location_nearby_connections {
    include!(concat!(env!("OUT_DIR"), "/location.nearby.connections.rs"));
}

static CUSTOM_DOWNLOAD: RwLock<Option<PathBuf>> = RwLock::new(None);

/// User-chosen name to advertise instead of the machine hostname.
///
/// `None` means "fall back to the hostname"; see [`utils::device_name`], which
/// is the only thing that should read this.
pub(crate) static CUSTOM_DEVICE_NAME: RwLock<Option<String>> = RwLock::new(None);

#[derive(Debug)]
pub struct RQS {
    tracker: Option<TaskTracker>,
    ctoken: Option<CancellationToken>,
    // Discovery token is different than ctoken because he is on his own
    // - can be cancelled while the ctoken is still active
    discovery_ctk: Option<CancellationToken>,

    // Used to trigger a change in the mDNS visibility (and later on, BLE)
    pub visibility_sender: Arc<Mutex<watch::Sender<Visibility>>>,
    visibility_receiver: watch::Receiver<Visibility>,

    // Only used to send the info "a nearby device is sharing"
    ble_sender: broadcast::Sender<()>,

    // Whether to listen for that at all. Where nothing passive is available,
    // listening scans, which can keep Bluetooth mice and keyboards from
    // reconnecting.
    nearby_alerts_sender: watch::Sender<bool>,

    // Tells the mDNS server that `device_name()` changed so it can re-announce
    // under the new name. Only a tick: the name itself lives in
    // CUSTOM_DEVICE_NAME, which stays the single source of truth.
    device_name_sender: watch::Sender<()>,
    device_name_receiver: watch::Receiver<()>,

    // Tells the mDNS server to re-announce the current service record without
    // any change to it. Fired when the window is (re)opened so a peer that
    // began browsing after our one startup announcement can still find us -
    // mdns-sd only announces unsolicited on `register`. Only a tick.
    reannounce_sender: watch::Sender<()>,
    reannounce_receiver: watch::Receiver<()>,

    port_number: Option<u32>,

    // Peers that scanned one of our QR codes, with the key that lets a send to
    // them skip the phone's accept prompt. Discovery adds to it, sends read it.
    qr_peers: qr::QrPeers,

    pub message_sender: broadcast::Sender<ChannelMessage>,
}

impl Default for RQS {
    fn default() -> Self {
        Self::new(Visibility::Visible, None, None)
    }
}

impl RQS {
    pub fn new(
        visibility: Visibility,
        port_number: Option<u32>,
        download_path: Option<PathBuf>,
    ) -> Self {
        let mut guard = CUSTOM_DOWNLOAD.write().unwrap();
        *guard = download_path;

        let (message_sender, _) = broadcast::channel(50);
        let (ble_sender, _) = broadcast::channel(5);
        let (device_name_sender, device_name_receiver) = watch::channel(());
        let (reannounce_sender, reannounce_receiver) = watch::channel(());
        let (nearby_alerts_sender, _) = watch::channel(true);

        // Define default visibility as per the args inside the new()
        let (visibility_sender, visibility_receiver) = watch::channel(Visibility::Invisible);
        let _ = visibility_sender.send(visibility);

        Self {
            tracker: None,
            ctoken: None,
            discovery_ctk: None,
            visibility_sender: Arc::new(Mutex::new(visibility_sender)),
            visibility_receiver,
            ble_sender,
            nearby_alerts_sender,
            device_name_sender,
            device_name_receiver,
            reannounce_sender,
            reannounce_receiver,
            port_number,
            qr_peers: qr::QrPeers::default(),
            message_sender,
        }
    }

    pub async fn run(
        &mut self,
    ) -> Result<(mpsc::Sender<SendInfo>, broadcast::Receiver<()>), anyhow::Error> {
        install_panic_logger();

        let tracker = TaskTracker::new();
        let ctoken = CancellationToken::new();
        self.tracker = Some(tracker.clone());
        self.ctoken = Some(ctoken.clone());

        let endpoint_id: Vec<u8> = rand::rng().sample_iter(Alphanumeric).take(4).collect();
        // Bind dual-stack so peers can reach us over IPv4 or IPv6. If the
        // platform won't hand us a dual-stack socket, fall back to IPv4-only
        // rather than failing to start.
        let port = self.port_number.unwrap_or(0);
        let tcp_listener = match bind_dual_stack(port) {
            Ok(listener) => listener,
            Err(e) => {
                warn!("Dual-stack bind failed ({e}), falling back to IPv4-only");
                TcpListener::bind(format!("0.0.0.0:{port}")).await?
            }
        };
        let binded_addr = tcp_listener.local_addr()?;
        info!("TcpListener on: {}", binded_addr);

        // MPSC for the TcpServer
        let send_channel = mpsc::channel(10);
        // Start TcpServer in own "task"
        let mut server = TcpServer::new(
            endpoint_id[..4].try_into()?,
            tcp_listener,
            self.message_sender.clone(),
            send_channel.1,
            self.qr_peers.clone(),
        )?;
        let ctk = ctoken.clone();
        tracker.spawn(async move {
            if let Err(e) = server.run(ctk).await {
                error!("TcpServer: stopped with an error: {e}");
            }
        });

        #[cfg(feature = "experimental")]
        {
            // Don't threat BleListener error as fatal, it's a nice to have.
            if let Ok(ble) = BleListener::new(
                self.ble_sender.clone(),
                self.nearby_alerts_sender.subscribe(),
            )
            .await
            {
                let ctk = ctoken.clone();
                tracker.spawn(async move {
                    if let Err(e) = ble.run(ctk).await {
                        error!("BleListener: stopped with an error: {e}");
                    }
                });
            }
        }

        // Start MDnsServer in own "task"
        let mut mdns = MDnsServer::new(
            endpoint_id[..4].try_into()?,
            binded_addr.port(),
            self.ble_sender.subscribe(),
            self.visibility_sender.clone(),
            self.visibility_receiver.clone(),
            self.device_name_receiver.clone(),
            self.reannounce_receiver.clone(),
        )?;
        let ctk = ctoken.clone();
        // Log the outcome rather than dropping it. These `run` methods return
        // Result and use `?` internally (e.g. `daemon.register(..)?`), so a
        // single failure ends the task - and with the Result discarded, the
        // service just silently stops existing. That is exactly how a bare
        // hostname failing mdns-sd's `.local.` check looked: "service starting",
        // "visibility changed: Visible", then nothing, forever, with no error.
        tracker.spawn(async move {
            if let Err(e) = mdns.run(ctk).await {
                error!("MDnsServer: stopped with an error: {e}");
            }
        });

        // BLE receiver advertiser (issue #425). Broadcasts the 0xFEF3
        // discoverable-endpoint header so a phone doing BLE-only discovery (WiFi
        // off) can list us. Milestone M1 is just "header on-air, visible to nRF
        // Connect"; getting the phone to actually list us (M2) needs the full
        // advertisement served over GATT or extended advertising - next step.
        // Non-fatal: like BleListener, it's a nice-to-have.
        #[cfg(all(
            feature = "experimental",
            any(target_os = "linux", target_os = "windows")
        ))]
        {
            let ble_recv = crate::hdl::BleReceiverAdvertiser::new(
                endpoint_id[..4].try_into()?,
                crate::utils::DeviceType::Laptop as u8,
                crate::utils::device_name(),
                self.message_sender.clone(),
                // Both pause advertising while hidden; Windows only once no
                // phone is connected, since `StopAdvertising` drops connected
                // GATT clients and would cut an inbound transfer.
                self.visibility_receiver.clone(),
            );
            let ctk = ctoken.clone();
            tracker.spawn(async move {
                if let Err(e) = ble_recv.run(ctk).await {
                    error!("BleReceiverAdvertiser: stopped with an error: {e}");
                }
            });
        }

        tracker.close();

        Ok((send_channel.0, self.ble_sender.subscribe()))
    }

    pub fn discovery(
        &mut self,
        sender: broadcast::Sender<EndpointInfo>,
    ) -> Result<(), anyhow::Error> {
        self.start_discovery(sender, None)
    }

    /// Start discovery and return a QR URL to display to the peer.
    ///
    /// A phone that opens this URL starts advertising **even while hidden**, so
    /// this is how we reach a device that isn't set to "Everyone" visibility -
    /// the scan itself is the authorization. The returned peer arrives on
    /// `sender` like any other, with the name recovered from its QR data.
    pub fn discovery_with_qr(
        &mut self,
        sender: broadcast::Sender<EndpointInfo>,
    ) -> Result<String, anyhow::Error> {
        let session = qr::QrSession::new(self.qr_peers.clone())?;
        let url = session.url.clone();
        self.start_discovery(sender, Some(session))?;

        Ok(url)
    }

    fn start_discovery(
        &mut self,
        sender: broadcast::Sender<EndpointInfo>,
        qr_session: Option<qr::QrSession>,
    ) -> Result<(), anyhow::Error> {
        let tracker = self
            .tracker
            .as_ref()
            .ok_or_else(|| anyhow!("The service wasn't first started"))?;

        let ctk = CancellationToken::new();
        self.discovery_ctk = Some(ctk.clone());

        // A peer that scanned an earlier code can't be found under it again:
        // each code has its own key, and the old one is no longer shown. Not
        // cleared on stop, because the front end stops discovery as soon as it
        // has started a send, which may not have picked up its key yet.
        if let Ok(mut peers) = self.qr_peers.lock() {
            peers.clear();
        }

        #[cfg(all(
            feature = "experimental",
            any(target_os = "linux", target_os = "windows")
        ))]
        {
            let ctk_blea = ctk.clone();
            tracker.spawn(async move {
                let blea = match BleAdvertiser::new().await {
                    Ok(b) => b,
                    Err(e) => {
                        error!("Couldn't init BleAdvertiser: {}", e);
                        return;
                    }
                };

                if let Err(e) = blea.run(ctk_blea).await {
                    error!("Couldn't start BleAdvertiser: {}", e);
                }
            });
        }

        // Discover BLE receivers alongside mDNS. mDNS only ever finds peers
        // that share a network with us; a phone with WiFi off is invisible to
        // it and reachable only over BLE.
        #[cfg(feature = "experimental")]
        {
            // Fresh start: a peer that has left the network must not stay
            // suppressed from the BLE list by a stale entry.
            crate::hdl::clear_lan_peers();
            let ctk_bled = ctk.clone();
            let ble_sender = sender.clone();
            tracker.spawn(async move {
                match crate::hdl::BleDiscovery::new(ble_sender).await {
                    Ok(d) => {
                        if let Err(e) = d.run(ctk_bled).await {
                            error!("BleDiscovery: stopped with an error: {e}");
                        }
                    }
                    Err(e) => error!("Couldn't init BleDiscovery: {e}"),
                }
            });
        }

        let mut discovery = MDnsDiscovery::new(sender)?;
        if let Some(session) = qr_session {
            discovery = discovery.with_qr_session(session);
        }
        tracker.spawn(async move {
            if let Err(e) = discovery.run(ctk.clone()).await {
                error!("MDnsDiscovery: stopped with an error: {e}");
            }
        });

        Ok(())
    }

    pub fn stop_discovery(&mut self) {
        if let Some(discovert_ctk) = &self.discovery_ctk {
            discovert_ctk.cancel();
            self.discovery_ctk = None;
        }
    }

    pub fn change_visibility(&mut self, nv: Visibility) {
        self.visibility_sender
            .lock()
            .unwrap()
            .send_modify(|state| *state = nv);
    }

    pub async fn stop(&mut self) {
        self.stop_discovery();

        if let Some(ctoken) = &self.ctoken {
            ctoken.cancel();
        }

        if let Some(tracker) = &self.tracker {
            tracker.wait().await;
        }

        self.ctoken = None;
        self.tracker = None;
    }

    /// Set the name advertised to peers. `None` restores the hostname.
    ///
    /// Takes effect immediately: the mDNS server re-announces under the new
    /// name, so a phone already listing us picks it up without a restart.
    pub fn set_device_name(&self, name: Option<String>) {
        // An all-whitespace name would advertise as blank, so treat it as
        // "unset" and fall back to the hostname.
        let name = name.and_then(|n| {
            let trimmed = n.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(utils::truncate_device_name(trimmed))
            }
        });

        debug!("Setting the device name to {name:?}");
        {
            let mut guard = match CUSTOM_DEVICE_NAME.write() {
                Ok(guard) => guard,
                Err(e) => e.into_inner(),
            };
            *guard = name;
        }

        // Wakes the mDNS server even if no one else is listening.
        let _ = self.device_name_sender.send(());
    }

    /// Force a fresh mDNS announcement of the current service record.
    ///
    /// mdns-sd only sends an unsolicited announcement on `register`, so a peer
    /// that starts browsing after our single startup announcement never sees
    /// us. Call this when the window is (re)opened to re-announce. Has no effect
    /// while the visibility is `Invisible` - the mDNS server ignores the tick
    /// in that case.
    pub fn reannounce(&self) {
        let _ = self.reannounce_sender.send(());
    }

    /// Turn the "a nearby device is sharing" alert on or off.
    ///
    /// Off stops the Bluetooth listening behind it, which is a scan unless the
    /// platform can listen passively. Takes effect immediately.
    pub fn set_nearby_alerts(&self, enabled: bool) {
        debug!("Setting the nearby sharing alerts to {enabled}");
        self.nearby_alerts_sender.send_replace(enabled);
    }

    // Setting None here will resume the default settings
    pub fn set_download_path(&self, p: Option<PathBuf>) {
        debug!("Setting the download path to {:?}", p);
        let mut guard = CUSTOM_DOWNLOAD.write().unwrap();
        *guard = p;
    }
}
