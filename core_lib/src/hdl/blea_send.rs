//! BLE *client* side of the Nearby Weave socket, for sending to a phone whose
//! WiFi is off.
//!
//! The mirror of `blea_recv_win.rs`. There we are the GATT server: the phone
//! writes to our client-tx characteristic and we notify on server-tx. Here the
//! phone is the server, so we write to *its* client-tx and subscribe to *its*
//! server-tx. Same UUIDs, opposite direction.
//!
//! Uses btleplug rather than WinRT: it already backs `BleListener`, needs far
//! less ceremony than `BluetoothLEDevice`, and works on Linux - so unlike the
//! receive path this is cross-platform.
//!
//! The result carries exactly the `[u32 len][OfflineFrame]` stream that
//! `OutboundRequest` expects, so the Nearby stack rides it unchanged.

use btleplug::api::{Characteristic, Peripheral as _, WriteType};
use btleplug::platform::Peripheral;
use futures::stream::StreamExt;
use rand::distr::Alphanumeric;
use rand::RngExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::{uuid, Uuid};

const INNER_NAME: &str = "BleSender";

/// Nearby's copresence service, advertised by a discoverable receiver.
pub const COPRESENCE_SERVICE_UUID: Uuid = uuid!("0000fef3-0000-1000-8000-00805f9b34fb");

/// client -> server. We write here.
const BLE_SOCKET_CLIENT_TX_UUID: Uuid = uuid!("00000100-0004-1000-8000-001a11000101");
/// server -> client. We subscribe here.
const BLE_SOCKET_SERVER_TX_UUID: Uuid = uuid!("00000100-0004-1000-8000-001a11000102");

/// SHA-256("NearbySharing")[:3].
pub(super) const NEARBY_SHARING_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];

/// 512-byte ATT MTU ceiling minus the 3-byte ATT header. An upper bound on what
/// we may ask for, never a value to ask for on its own - see `proposed_packet_size`.
const MAX_PACKET_SIZE: u16 = 509;

/// What to ask for when the negotiated MTU cannot be read.
///
/// The 23-byte MTU every LE link must support, minus the ATT header. Slow, but
/// it is the only size guaranteed to arrive, and a slow transfer beats a
/// handshake that dies. Platforms that can report the real MTU never use this.
///
/// Windows-only because only Windows asks for the negotiated MTU at all;
/// elsewhere the sender offers `MAX_PACKET_SIZE`.
#[cfg(target_os = "windows")]
const FALLBACK_PACKET_SIZE: u16 = 20;

/// The salted service hash in a multiplex CONNECTION_RESPONSE, read from the
/// control frame after its `00 00 00` prefix:
/// `08 02` (CONNECTION_RESPONSE) `1a <len> { 0a 03 <hash> ... }`.
///
/// On a fresh link the phone sends none before its first data. It sends one
/// first when the link still holds the previous session - Windows keeps a link
/// up for a few seconds after we let go - and then refuses the new one: its log
/// says "failed to create a new BLE ... socket for service ID hash [ 0xfc 0x9f
/// 0x5e ] because there is already an active BLE socket under the same service
/// ID", and nothing more ever comes.
fn multiplex_response_hash(control: &[u8]) -> Option<[u8; 3]> {
    if control.get(..3)? != [0x08, 0x02, 0x1a] {
        return None;
    }
    let len = usize::from(*control.get(3)?);
    let body = control.get(4..4 + len)?;
    if body.get(..2)? != [0x0a, 0x03] {
        return None;
    }
    body.get(2..5)?.try_into().ok()
}

/// The largest packet we can honestly say we are able to receive.
///
/// Weave has each side state its maximum and the peer sends notifications up to
/// that size, so this number is a promise about the link, not a preference.
/// Claiming the 509-byte ceiling on a link that negotiated less does not fail
/// here - the stack fragments our writes for us - it fails at the peer, whose
/// oversized notification dies with GATT status 133 and takes the Weave socket
/// with it, mid-UKEY2, with no prompt ever shown.
#[cfg(target_os = "windows")]
async fn proposed_packet_size(peripheral: &Peripheral) -> u16 {
    // A hook to override this size once existed, to test whether the handshake
    // failures were about notification size. They are not: the handshake failed
    // and succeeded identically at 509 B and at 100 B. Removed rather than left
    // lying around, since it answers a question that has been answered.
    let addr = peripheral.address().into_inner();
    let address = u64::from_be_bytes([0, 0, addr[0], addr[1], addr[2], addr[3], addr[4], addr[5]]);
    match crate::hdl::negotiated_att_mtu(address).await {
        Some(mtu) => {
            let size = mtu.saturating_sub(3).min(MAX_PACKET_SIZE);
            info!("{INNER_NAME}: link negotiated a {mtu} B ATT MTU; proposing {size} B packets");
            size
        }
        None => {
            warn!(
                "{INNER_NAME}: could not read the negotiated ATT MTU; proposing \
                 {FALLBACK_PACKET_SIZE} B packets, which every LE link can carry"
            );
            FALLBACK_PACKET_SIZE
        }
    }
}

/// Sanity bound on a frame length, matching the rest of the stack.
const SANE_FRAME_LENGTH: usize = 5 * 1024 * 1024;

/// A BLE Weave socket plus the hooks needed to upgrade off it.
///
/// A phone acting as receiver will not offer us an upgrade - asked directly with
/// UPGRADE_PATH_REQUEST it answers nothing - so if a send is to leave BLE, *we*
/// must host the new medium and this transport must be able to adopt it.
pub struct BleChannel {
    /// Hand to `OutboundRequest`.
    pub stream: tokio::io::DuplexStream,
    // The upgrade hooks. Only Windows can move a send onto WiFi (it joins the
    // phone's hotspot), so elsewhere there is nothing to hand them to.
    /// Where the upgrade listener delivers the socket the peer connected on.
    #[cfg(target_os = "windows")]
    pub upgrade_tx: tokio::sync::mpsc::UnboundedSender<tokio::net::TcpStream>,
    /// Signals that the old channel is released and the stream may move, with
    /// how many bytes the sender had written by then: all of them go out over
    /// BLE before the move.
    #[cfg(target_os = "windows")]
    pub switch_tx: tokio::sync::mpsc::UnboundedSender<u64>,
    /// Fired once the upgraded socket is actually spliced in.
    ///
    /// The sender must not write payload between asking for the switch and this
    /// firing: the peer promotes its own channel as soon as it sees
    /// CLIENT_INTRODUCTION, so anything still going out over BLE in that window
    /// is written to a link nobody reads - yet counted as sent, leaving our
    /// offsets megabytes ahead of what the peer actually received.
    #[cfg(target_os = "windows")]
    pub switched: std::sync::Arc<tokio::sync::Notify>,
}

/// The multiplex ConnectionRequest the peer expects before any Nearby data.
///
/// Byte-for-byte the frame the phone sends us when it is the client:
/// `00 00 00 | 08 01 | 12 1f { 0a 03 <hash> | 10 02 | 1a 16 <22-byte token> }`.
pub(super) fn build_multiplex_connection_request() -> Vec<u8> {
    let token: Vec<u8> = rand::rng().sample_iter(Alphanumeric).take(22).collect();

    let mut inner = Vec::new();
    inner.extend_from_slice(&[0x0a, 0x03]);
    inner.extend_from_slice(&NEARBY_SHARING_HASH);
    inner.extend_from_slice(&[0x10, 0x02, 0x1a]);
    inner.push(token.len() as u8);
    inner.extend_from_slice(&token);

    let mut out = Vec::new();
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x08, 0x01, 0x12]);
    out.push(inner.len() as u8);
    out.extend_from_slice(&inner);
    out
}

fn find_characteristic(peripheral: &Peripheral, uuid: Uuid) -> Option<Characteristic> {
    peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == uuid)
}

/// Open a Weave socket to the peer discovery found at this address.
///
/// Deliberately does *not* scan. These are resolvable private addresses that
/// rotate, so re-finding one by address is unreliable by design, and a second
/// concurrent scan on a fresh adapter does not reliably repopulate
/// `peripherals()` - every attempt failed with "no longer advertising".
///
/// Ends early when `cancel` fires, so shutting down mid-connect doesn't wait
/// out the connect and its refresh.
pub async fn open_ble_by_address(
    address: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<BleChannel, anyhow::Error> {
    let peripheral = super::discovered_peripheral(address).ok_or_else(|| {
        anyhow::anyhow!(
            "BLE peer {address} was not found by discovery this session; rescan and try again"
        )
    })?;

    // L2CAP first where the peer offers it - `blea_l2cap` says why the GATT
    // socket below is not the one to want on Linux. Failure falls through to
    // it: the PSM is only as current as the advertisement it came from.
    //
    // Twice, when the link itself is up. A Pixel re-registering its listening
    // socket took our channel and never answered on it, while a channel opened
    // a moment later would have been served; and what the fallback costs on
    // Linux is a transfer at a few hundred bytes a second. With no link there
    // is nothing a second try would find different.
    //
    // The second try runs only while the link is still up, so it is a new
    // channel on that link and not a second link. That is not the case Windows
    // avoids, where a failed link lingers and the phone refuses the session a
    // new one asks for.
    #[cfg(target_os = "linux")]
    if let Some(psm) = super::discovered_psm(address) {
        for attempt in 1..=2 {
            let opened = tokio::select! {
                r = super::open_l2cap(peripheral.clone(), psm) => r,
                _ = cancel.cancelled() => {
                    return Err(anyhow::anyhow!("cancelled while connecting to {address}"));
                }
            };
            match opened {
                Ok(channel) => return Ok(channel),
                Err(e) if attempt == 1 && peripheral.is_connected().await.unwrap_or(false) => {
                    warn!("{INNER_NAME}: {e:#}; trying the channel once more");
                }
                Err(e) => {
                    warn!("{INNER_NAME}: {e:#}; falling back to the GATT socket");
                    break;
                }
            }
        }
    }

    // Try the cached handle, then refresh once.
    //
    // Handles go stale: these addresses rotate every couple of minutes, and once
    // the peer has moved the cached handle fails with "Not connected" even
    // though the peer is present and healthy. Discovery only refreshes while it
    // is running, which it is not once the user has stopped scanning - so a send
    // shortly after a scan works and one a few minutes later does not.
    let attempt = async {
        match open(peripheral).await {
            Ok(channel) => Ok(channel),
            Err(first) => {
                warn!("{INNER_NAME}: {first}; the handle may have gone stale, rescanning");
                let fresh = super::refresh_peripheral(address)
                    .await
                    .ok_or_else(|| anyhow::anyhow!("{first}"))?;
                open(fresh).await
            }
        }
    };
    tokio::select! {
        r = attempt => r,
        _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled while connecting to {address}")),
    }
}

/// Connect, complete the Weave handshake as the client, and return the channel.
pub async fn open(peripheral: Peripheral) -> Result<BleChannel, anyhow::Error> {
    // Was the link already held? If a send fails right after a receive, this
    // says whether we were contending with a connection that should have been
    // dropped - which is the standing theory for why alternating directions is
    // unreliable.
    let already = peripheral.is_connected().await.unwrap_or(false);
    info!("{INNER_NAME}: peer already connected = {already}");
    if !already {
        peripheral.connect().await?;
    }
    peripheral.discover_services().await?;

    let client_tx =
        find_characteristic(&peripheral, BLE_SOCKET_CLIENT_TX_UUID).ok_or_else(|| {
            anyhow::anyhow!("peer has no Nearby BLE socket client-tx characteristic (...0101)")
        })?;
    let server_tx =
        find_characteristic(&peripheral, BLE_SOCKET_SERVER_TX_UUID).ok_or_else(|| {
            anyhow::anyhow!("peer has no Nearby BLE socket server-tx characteristic (...0102)")
        })?;

    peripheral.subscribe(&server_tx).await?;
    let mut notifications = peripheral.notifications().await?;
    info!("{INNER_NAME}: subscribed to server-tx");

    // Weave ConnectionRequest. Counter 0 - control and data share one counter
    // per direction, which the receive path learned the hard way.
    // Only Windows reads the negotiated MTU; elsewhere we offer the ceiling.
    #[cfg(target_os = "windows")]
    let proposed = proposed_packet_size(&peripheral).await;
    #[cfg(not(target_os = "windows"))]
    let proposed = MAX_PACKET_SIZE;
    let request = [
        0x80,
        0x00,
        0x01,
        0x00,
        0x01,
        (proposed >> 8) as u8,
        proposed as u8,
    ];
    // WithResponse, like every write after it.
    //
    // This was the one fire-and-forget write in the session, and it is the
    // *first* - a write command carries no delivery or ordering guarantee, so
    // it can be dropped or overtaken by the acknowledged writes that follow,
    // misaligning the peer's Weave stream from the very first byte. The phone
    // then discards a frame with "Protocol message contained an invalid tag
    // (zero)" and the handshake dies without ever prompting the user. It also
    // matches the shape of the failures: the *first* connection is the flaky
    // one.
    peripheral
        .write(&client_tx, &request, WriteType::WithResponse)
        .await?;
    info!("{INNER_NAME}: sent Weave ConnectionRequest");

    // Bounded: the bound stands in for a peer that took the GATT connection and
    // the subscribe but never answers Weave, which nothing reports.
    let packet_size = loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), notifications.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for Weave ConnectionConfirm"))?
            .ok_or_else(|| anyhow::anyhow!("notification stream ended during handshake"))?;

        if n.uuid != BLE_SOCKET_SERVER_TX_UUID || n.value.is_empty() {
            continue;
        }
        let header = n.value[0];
        if header & 0x80 == 0 {
            warn!("{INNER_NAME}: data packet before ConnectionConfirm, ignoring");
            continue;
        }
        match header & 0x0f {
            1 if n.value.len() >= 5 => {
                // Clamp to what we proposed, not to the ceiling: the peer must
                // not send us packets larger than we said we could receive.
                let size = u16::from_be_bytes([n.value[3], n.value[4]]).min(proposed);
                info!("{INNER_NAME}: Weave ConnectionConfirm, packet size {size}");
                break size;
            }
            2 => return Err(anyhow::anyhow!("peer refused the Weave connection (Error)")),
            other => warn!("{INNER_NAME}: unexpected control command {other} during handshake"),
        }
    };

    // Small on purpose: writes must block until bytes are genuinely on their
    // way, so progress and "finished" mean something. See the git history - a
    // 256 KB buffer let OutboundRequest report Finished in one second while the
    // radio was minutes behind.
    // 16 KB, and measured to be the sweet spot (2026-07-21). Tried larger both
    // ways - 1 MB chunks and a 256 KB duplex - and both were *slower* over the
    // upgraded WiFi link, not faster. The small duplex keeps OutboundRequest
    // tightly coupled to actual send progress, so data streams smoothly in
    // TCP-sized pieces rather than in bursts; it is also what keeps "Finished"
    // honest on BLE-only transfers. Don't enlarge this without a measurement
    // showing it helps.
    let (near, far) = tokio::io::duplex(16 * 1024);

    let (upgrade_tx, mut upgrade_rx) =
        tokio::sync::mpsc::unbounded_channel::<tokio::net::TcpStream>();
    let (switch_tx, mut switch_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    let switched = std::sync::Arc::new(tokio::sync::Notify::new());
    let pump_switched = switched.clone();

    // One task, not two.
    //
    // Reading and writing the duplex have to end up in the same place, because
    // an upgrade splices a TCP socket onto *both* halves - and two independent
    // pumps also meant that when the peer closed, the sender stayed blocked on
    // an acknowledgement that would never come, hanging the transfer with no
    // error and no way for cancel to reach it.
    tokio::spawn(async move {
        let (mut far_rd, mut far_wr) = tokio::io::split(far);

        // Counter 0 was the ConnectionRequest, so data starts at 1.
        let mut counter: u8 = 1;
        let max_payload = (packet_size as usize).saturating_sub(1).max(1);
        let mut hash = NEARBY_SHARING_HASH;
        let mut pending: Vec<u8> = Vec::new();
        // Bytes taken off the duplex so far, to match against what the sender
        // says it wrote when it asks for the switch.
        let mut taken: u64 = 0;
        let mut acc: Vec<u8> = Vec::new();
        // The peer's Weave counter, so a dropped packet is caught rather than
        // spliced silently into the middle of a reassembled frame. The peer's
        // ConnectionConfirm was its counter 0, so its data starts at 1.
        //
        // Without this a lost packet is invisible here and surfaces far away as
        // "SecureMessage.header_and_body: invalid wire type" - a protobuf error
        // for what is really a hole in the byte stream. Measured seven seconds
        // after the WiFi Direct association came up, which is the moment BLE
        // starts contending with WiFi for the 2.4 GHz radio.
        let mut peer_counter: u8 = 1;
        let mut upgraded: Option<tokio::net::TcpStream> = None;
        // A Quick Share receiver answers our multiplex ConnectionRequest. One
        // that completes the handshake then closes without a word is
        // advertising Nearby presence but is not on the receiving screen.
        let mut heard_from_peer = false;
        // The peer refused this session because the link still holds the last
        // one; see `multiplex_response_hash`.
        let mut refused = false;

        // The pump proper. Every way out of it - including the `return`s after a
        // failed write and at the end of an upgraded transfer - lands on the
        // disconnect below. Most of them used to return straight past it and
        // leave the GATT link open, which stops the phone listing this PC.
        let pump = async {
            let mux = build_multiplex_connection_request();
            if let Err(e) =
                send_weave(&peripheral, &client_tx, &mux, &mut counter, max_payload).await
            {
                warn!("{INNER_NAME}: failed to send multiplex ConnectionRequest: {e}");
                return;
            }

            loop {
                let mut buf = [0u8; 8192];
                tokio::select! {
                    // Outbound. `read` is cancel-safe; `read_exact` is not, which
                    // matters now that it shares a select with other branches.
                    r = far_rd.read(&mut buf) => {
                        let n = match r {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        taken += n as u64;
                        pending.extend_from_slice(&buf[..n]);

                        // Keep transmitting even once the upgraded socket is in
                        // hand, right up until the switch is asked for.
                        //
                        // Tempting to hold everything back here the moment the
                        // socket lands, on the grounds that the peer has already
                        // promoted its channel. It is wrong: LAST_WRITE_TO_PRIOR
                        // _CHANNEL has to go out over *this* channel, and holding it
                        // back carried it onto the upgraded socket instead, where
                        // the peer never saw it - so the peer sat waiting for the
                        // old channel to be released, never started reading payload,
                        // and reset the WiFi socket 65s later. The sender stops
                        // writing payload on its own between LAST_WRITE and the
                        // peer's SAFE_TO_CLOSE, which is the right place for that
                        // decision: it knows which frames are protocol and which are
                        // payload, and down here it is all opaque ciphertext.
                        //
                        // Send whole frames only. Nothing is read while a frame is
                        // going out, because send_weave awaits each acknowledged
                        // write - that is the backpressure.
                        if let Err(e) = send_whole_frames(
                            &peripheral, &client_tx, &mut pending, &hash, &mut counter, max_payload,
                        ).await {
                            warn!("{INNER_NAME}: {e:#}");
                            return;
                        }
                    }

                    // Inbound.
                    note = notifications.next() => {
                        let Some(n) = note else { break };
                        if n.uuid != BLE_SOCKET_SERVER_TX_UUID || n.value.is_empty() {
                            continue;
                        }
                        let header = n.value[0];

                        // Check the counter before anything else: it is 3 bits, it
                        // wraps, and control and data share one sequence per
                        // direction - so a control packet consumes one too and
                        // skipping it here would desynchronise the check itself.
                        let got = (header >> 4) & 0x07;
                        let expected = peer_counter;
                        let lost = got != expected;
                        // Resynchronise on what actually arrived, so one lost packet
                        // costs one frame rather than every frame after it.
                        peer_counter = (got + 1) & 0x07;

                        if header & 0x80 != 0 {
                            // Weave has no graceful close, so a completed transfer
                            // ends with an Error just as a failed one does.
                            if header & 0x0f == 2 {
                                info!("{INNER_NAME}: peer closed the Weave connection");
                                break;
                            }
                            continue;
                        }

                        if lost {
                            // Reassembling across a hole produces bytes that are not
                            // a frame at all. Say so here, where it is a lost BLE
                            // packet, instead of letting it become an unexplained
                            // protobuf failure several layers up.
                            warn!(
                                "{INNER_NAME}: lost a Weave packet from the peer (expected counter \
                                 {expected}, got {got}); dropping the partial frame"
                            );
                            acc.clear();
                            continue;
                        }

                        if header & 0x08 != 0 {
                            acc.clear();
                        }
                        acc.extend_from_slice(&n.value[1..]);
                        if acc.len() > super::ble_receiver::MAX_WEAVE_MESSAGE {
                            warn!(
                                "{INNER_NAME}: Weave message from the peer passed {} B without ending; dropping it",
                                super::ble_receiver::MAX_WEAVE_MESSAGE
                            );
                            acc.clear();
                            continue;
                        }
                        if header & 0x04 == 0 {
                            continue;
                        }

                        let msg = std::mem::take(&mut acc);
                        if msg.len() <= 3 {
                            continue;
                        }
                        // `00 00 00` is multiplex control, which the stack above
                        // must not see. Anything else is the peer's service hash -
                        // not always fc9f5e, and per-session.
                        if msg[..3] == [0x00, 0x00, 0x00] {
                            debug!(
                                "{INNER_NAME}: multiplex control {:02x?}",
                                &msg[..msg.len().min(24)]
                            );
                            // A response before any data is the phone refusing a
                            // second session on a link that still holds the last
                            // one. Nothing else comes, so end here: the send fails
                            // now instead of hanging, and blocking every later send
                            // to this phone. One after data is the phone closing a
                            // session that worked, and changes nothing.
                            if !heard_from_peer && multiplex_response_hash(&msg[3..]).is_some() {
                                refused = true;
                                break;
                            }
                            continue;
                        }
                        // Sanity-check the frame length that follows the service
                        // hash before handing anything up.
                        //
                        // A reassembled message is [3-byte hash][4-byte length]
                        // [frame]. If that length is not plausible then this is not
                        // a data frame at all and forwarding it puts bytes into the
                        // protobuf layer that were never a frame - which is how a
                        // stray multiplex control frame surfaced far away as
                        // "SecureMessage.header_and_body: invalid wire type: Varint",
                        // 0x08 being the first byte of a control body rather than
                        // the 0x0A that starts a SecureMessage. Report it here, with
                        // the bytes, where it can still be identified.
                        if msg.len() >= 7 {
                            let len =
                                u32::from_be_bytes([msg[3], msg[4], msg[5], msg[6]]) as usize;
                            if len == 0 || len > SANE_FRAME_LENGTH || len > msg.len() - 7 {
                                warn!(
                                    "{INNER_NAME}: inbound frame is not a data frame - declared \
                                     length {len} against {} B of body; dropping. First bytes: \
                                     {:02x?}",
                                    msg.len().saturating_sub(7),
                                    &msg[..msg.len().min(32)]
                                );
                                continue;
                            }
                        }

                        if hash != msg[..3] {
                            let learned: [u8; 3] = [msg[0], msg[1], msg[2]];
                            info!(
                                "{INNER_NAME}: peer is using service hash {learned:02x?} \
                                 (was {hash:02x?})"
                            );
                            hash = learned;
                        }
                        heard_from_peer = true;
                        if far_wr.write_all(&msg[3..]).await.is_err() {
                            break;
                        }
                    }

                    // The peer connected on the medium we offered. Hold it: it will
                    // not use the socket until the old channel is released.
                    Some(sock) = upgrade_rx.recv() => {
                        info!("{INNER_NAME}: upgraded socket ready, holding for release");
                        upgraded = Some(sock);
                    }

                    // The old channel has been released.
                    Some(written) = switch_rx.recv() => {
                        // The socket is sent before the switch is asked for, but
                        // `select!` may pick the switch first when both are ready,
                        // so take it from its channel here if it is waiting.
                        match upgraded.take().or_else(|| upgrade_rx.try_recv().ok()) {
                            Some(mut sock) => {
                                // Finish the old channel before leaving it.
                                //
                                // Everything the sender wrote before asking for the
                                // switch - our SAFE_TO_CLOSE last - was framed and
                                // encrypted for BLE, and the peer reads it there.
                                // Moving what was still queued onto the upgraded
                                // socket put encrypted frames on a channel the peer
                                // runs unencrypted, and it dropped them: the file
                                // arrived at full size with a hole where those
                                // chunks belonged (16 KB of a 180 KB JPEG, measured
                                // 2026-12-15). The sender writes nothing more until
                                // `switched` fires, so the count it sent is exactly
                                // what belongs here.
                                let left = written.saturating_sub(taken) + pending.len() as u64;
                                if left > 0 {
                                    info!(
                                        "{INNER_NAME}: sending the last {left} B over BLE before \
                                         switching"
                                    );
                                }
                                while taken < written {
                                    let mut buf = [0u8; 8192];
                                    let n = match far_rd.read(&mut buf).await {
                                        Ok(0) | Err(_) => return,
                                        Ok(n) => n,
                                    };
                                    taken += n as u64;
                                    pending.extend_from_slice(&buf[..n]);
                                    if let Err(e) = send_whole_frames(
                                        &peripheral, &client_tx, &mut pending, &hash, &mut counter,
                                        max_payload,
                                    ).await {
                                        warn!("{INNER_NAME}: {e:#}");
                                        return;
                                    }
                                }
                                // The sender writes whole frames, so none is left
                                // half-taken once its count is reached.
                                if !pending.is_empty() {
                                    warn!(
                                        "{INNER_NAME}: {} B of a frame left over at the switch; \
                                         ending the transfer",
                                        pending.len()
                                    );
                                    return;
                                }

                                info!("{INNER_NAME}: switching the stream onto the upgraded socket");

                                // Close the multiplex *service channel*, and only
                                // that. The GATT link stays up.
                                //
                                // The peer promotes its endpoint channel the moment
                                // it reads CLIENT_INTRODUCTION, but its reader keeps
                                // draining the old channel until that channel ends -
                                // its log shows "replaced endpoint's channel from
                                // ENCRYPTED_BLE to ENCRYPTED_WIFI_HOTSPOT", then
                                // KEEP_ALIVE frames still arriving "on channel
                                // ENCRYPTED_BLE" afterwards, and then nothing at all
                                // once we splice: sixty seconds of silence and
                                // "Time's up!" with bytesReceived stuck at the 98304
                                // BLE had delivered. Leaving the channel open is
                                // what strands it.
                                //
                                // An earlier attempt to close "BLE" dropped the GATT
                                // connection outright, which tore down the peer's
                                // Weave socket and failed the same way for the
                                // opposite reason. The distinction matters: this
                                // sends the multiplex DISCONNECT for our service and
                                // nothing more. The frame is the one the peer itself
                                // sends when it closes a service on us, observed as
                                // 00 00 00 08 02 1a 05 0a 03 <hash> - control prefix,
                                // command 2, then the service hash.
                                let mut disconnect = vec![0x00, 0x00, 0x00, 0x08, 0x02, 0x1a, 0x05,
                                                         0x0a, 0x03];
                                disconnect.extend_from_slice(&hash);
                                if let Err(e) = send_weave(
                                    &peripheral, &client_tx, &disconnect, &mut counter, max_payload,
                                ).await {
                                    warn!("{INNER_NAME}: could not close the multiplex channel: {e}");
                                } else {
                                    info!(
                                        "{INNER_NAME}: closed the multiplex channel for {hash:02x?}; \
                                         the GATT link stays up"
                                    );
                                }

                                // Rejoin the halves: TCP framing is exactly what is
                                // already flowing, so nothing needs translating.
                                let mut joined = tokio::io::join(far_rd, far_wr);

                                // The splice is live from here. Release the sender,
                                // which has been holding payload back precisely so
                                // nothing was written to BLE after the peer stopped
                                // reading it.
                                pump_switched.notify_waiters();
                                match tokio::io::copy_bidirectional(&mut sock, &mut joined).await {
                                    Ok((from_peer, to_peer)) => info!(
                                        "{INNER_NAME}: upgraded socket closed \
                                         ({from_peer} B in, {to_peer} B out)"
                                    ),
                                    Err(e) => warn!("{INNER_NAME}: upgraded socket failed: {e}"),
                                }
                                return;
                            }
                            // Nothing to switch onto. The sender is waiting on
                            // `switched`, which would never fire; ending the pump
                            // ends its stream, so the transfer fails instead of
                            // hanging.
                            None => {
                                warn!(
                                    "{INNER_NAME}: asked to switch with no upgraded socket; ending the transfer"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        };
        pump.await;

        // Let go of the peer.
        //
        // We hold a GATT *client* connection for the whole send and never
        // released it, so after a PC -> phone transfer the phone stayed
        // connected to us - and stopped being discoverable as a receiver. The
        // symptom was the PC vanishing from the phone's list and phone -> PC
        // failing until something reset the link.
        if let Err(e) = peripheral.disconnect().await {
            debug!("{INNER_NAME}: disconnect failed: {e}");
        }

        if heard_from_peer {
            info!("{INNER_NAME}: pump ended");
        } else if refused {
            warn!(
                "{INNER_NAME}: peer refused the session: the link still holds the previous \
                 one, which Windows drops a few seconds after a send ends; send again then"
            );
        } else {
            warn!(
                "{INNER_NAME}: peer accepted the Weave connection then closed it without a word - \
                 it is advertising Nearby but is not on the Quick Share receiving screen"
            );
        }
    });

    // Without a taker for the upgrade hooks, close them now: the pump's
    // upgrade and switch branches then end instead of waiting forever.
    #[cfg(not(target_os = "windows"))]
    drop((upgrade_tx, switch_tx, switched));

    Ok(BleChannel {
        stream: near,
        #[cfg(target_os = "windows")]
        upgrade_tx,
        #[cfg(target_os = "windows")]
        switch_tx,
        #[cfg(target_os = "windows")]
        switched,
    })
}

/// The first whole length-prefixed frame at the front of `pending`, taken off
/// it, or `None` while only part of one has arrived.
fn take_frame(pending: &mut Vec<u8>) -> Result<Option<Vec<u8>>, anyhow::Error> {
    let Some(prefix) = pending.first_chunk::<4>() else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(*prefix) as usize;
    if len == 0 || len > SANE_FRAME_LENGTH {
        return Err(anyhow::anyhow!(
            "refusing insane outbound frame length {len}"
        ));
    }
    if pending.len() < 4 + len {
        return Ok(None);
    }
    Ok(Some(pending.drain(..4 + len).collect()))
}

/// Send every whole frame in `pending` to the peer as one multiplex message
/// each, leaving a frame that has only partly arrived for later.
async fn send_whole_frames(
    peripheral: &Peripheral,
    client_tx: &Characteristic,
    pending: &mut Vec<u8>,
    hash: &[u8; 3],
    counter: &mut u8,
    max_payload: usize,
) -> Result<(), anyhow::Error> {
    while let Some(frame) = take_frame(pending)? {
        let mut msg = Vec::with_capacity(hash.len() + frame.len());
        msg.extend_from_slice(hash);
        msg.extend_from_slice(&frame);

        // One log line per multiplex message actually emitted, with the counter
        // it goes out under and how many Weave packets it will take.
        //
        // The peer discarded a frame with "invalid tag (zero)", and the only
        // zero bytes this side emits are the four-byte length prefix - so at
        // that moment the peer was reading our prefix as frame content, four
        // bytes out of step. Whether that is one message emitted as two, two
        // merged into one, or a lost packet cannot be told from the duplex side
        // alone; this counts what leaves, so it can be matched against what the
        // peer reads.
        trace!(
            "{INNER_NAME}: mux out: {} B total, declared len {}, counter {}, {} packet(s), \
             beginning {:02x?}",
            msg.len(),
            frame.len() - 4,
            counter,
            msg.len().div_ceil(max_payload),
            &msg[..msg.len().min(16)]
        );

        send_weave(peripheral, client_tx, &msg, counter, max_payload)
            .await
            .map_err(|e| e.context("weave send failed"))?;
    }
    Ok(())
}

/// Fragment `bytes` into Weave data packets and write them to the peer.
///
/// Header: `(counter << 4) | (first << 3) | (last << 2)`, the counter shared
/// across control and data, wrapping mod 8.
async fn send_weave(
    peripheral: &Peripheral,
    characteristic: &Characteristic,
    bytes: &[u8],
    counter: &mut u8,
    max_payload: usize,
) -> Result<(), anyhow::Error> {
    let chunks: Vec<&[u8]> = bytes.chunks(max_payload).collect();
    let n = chunks.len();
    for (i, chunk) in chunks.into_iter().enumerate() {
        let header = ((*counter & 0x07) << 4)
            | if i == 0 { 0x08 } else { 0 }
            | if i + 1 == n { 0x04 } else { 0 };
        *counter = counter.wrapping_add(1) & 0x07;

        let mut pkt = Vec::with_capacity(1 + chunk.len());
        pkt.push(header);
        pkt.extend_from_slice(chunk);

        // WithResponse, not WithoutResponse. A write command is fire-and-forget:
        // the stack accepts every packet instantly and queues it, so this
        // returned immediately while the radio was minutes behind. Waiting for
        // the peer's ATT acknowledgement is the only real backpressure here.
        //
        // Bounded, because a write to a peer that has gone away otherwise waits
        // forever - which turned a dead link into a hung transfer. The bound
        // stands in for the link-loss event, which the stack does not deliver
        // to a write already waiting.
        match tokio::time::timeout(
            std::time::Duration::from_secs(20),
            peripheral.write(characteristic, &pkt, WriteType::WithResponse),
        )
        .await
        {
            Ok(r) => r?,
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "peer did not acknowledge a write within 20s; treating the link as dead"
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn takes_whole_frames_in_order_and_leaves_a_partial_one() {
        let mut pending = framed(b"first");
        pending.extend_from_slice(&framed(b"second"));
        let third = framed(b"third");
        pending.extend_from_slice(&third[..6]);

        assert_eq!(take_frame(&mut pending).unwrap(), Some(framed(b"first")));
        assert_eq!(take_frame(&mut pending).unwrap(), Some(framed(b"second")));
        assert_eq!(take_frame(&mut pending).unwrap(), None);
        assert_eq!(pending, third[..6]);

        pending.extend_from_slice(&third[6..]);
        assert_eq!(take_frame(&mut pending).unwrap(), Some(third));
        assert!(pending.is_empty());
    }

    #[test]
    fn waits_for_the_length_prefix() {
        let mut pending = vec![0, 0];
        assert_eq!(take_frame(&mut pending).unwrap(), None);
        assert_eq!(pending, [0, 0]);
    }

    #[test]
    fn refuses_an_empty_or_oversized_frame() {
        assert!(take_frame(&mut vec![0, 0, 0, 0]).is_err());
        let too_long = (SANE_FRAME_LENGTH as u32 + 1).to_be_bytes().to_vec();
        assert!(take_frame(&mut too_long.clone()).is_err());
    }

    #[test]
    fn reads_the_hash_a_multiplex_response_assigns() {
        // Two responses a Pixel sent on retried links, after the 00 00 00.
        let first = [0x08, 0x02, 0x1a, 0x05, 0x0a, 0x03, 0x1d, 0xf2, 0x54];
        let second = [0x08, 0x02, 0x1a, 0x05, 0x0a, 0x03, 0x64, 0x1b, 0x45];
        assert_eq!(multiplex_response_hash(&first), Some([0x1d, 0xf2, 0x54]));
        assert_eq!(multiplex_response_hash(&second), Some([0x64, 0x1b, 0x45]));
    }

    #[test]
    fn ignores_other_control_frames_and_short_ones() {
        // Our own ConnectionRequest is control type 1, not a response.
        assert_eq!(
            multiplex_response_hash(&build_multiplex_connection_request()[3..]),
            None
        );
        let response = [0x08, 0x02, 0x1a, 0x05, 0x0a, 0x03, 0x1d, 0xf2, 0x54];
        for n in 0..response.len() {
            assert_eq!(multiplex_response_hash(&response[..n]), None);
        }
        // A body that claims more than is there.
        assert_eq!(
            multiplex_response_hash(&[0x08, 0x02, 0x1a, 0x7f, 0x0a, 0x03, 0x1d]),
            None
        );
    }
}
