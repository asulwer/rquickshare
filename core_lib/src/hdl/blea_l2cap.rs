//! The Nearby BLE socket over an L2CAP channel: sending to a phone that
//! advertises one, and taking a phone's connection on one of our own.
//!
//! `blea_send` reaches a phone through its GATT Weave characteristics, and on
//! Linux that link is stuck at 20-byte packets. BlueZ asks for the ATT MTU the
//! moment the link is up, before Android has attached Quick Share's GATT server
//! to the connection, so Quick Share is never told the answer and confirms
//! Weave's minimum. Measured against a Pixel 11: about 280 B/s, with
//! `onMtuChanged` never logged on the phone. A client cannot ask for the MTU
//! twice, so there is nothing to fix on that link.
//!
//! A phone showing its receive screen also listens on an LE connection-oriented
//! channel and puts its PSM in the advertisement header. That channel has no
//! ATT in it at all, which is why google/nearby prefers it when it is offered.
//!
//! The framing is google/nearby's, from `ble_l2cap_packet.cc`, `ble_socket.cc`
//! and, for what is actually on the wire, Apple's `GNCBLEL2CAPConnection.m`.
//! Every packet is `[u32 length][body]`:
//!
//! 1. `03`, REQUEST_DATA_CONNECTION. The peer answers `17`,
//!    RESPONSE_DATA_CONNECTION_READY.
//! 2. The introduction control packet, the same one the Weave path sends. It
//!    carries the service hash and a salt.
//! 3. Data packets, `[service hash(3)][bytes]`, each one acknowledged by
//!    whoever received it with a PACKET_ACKNOWLEDGEMENT.
//!
//! The two sides do not start out with the same hash on their packets. The
//! sender, who made the introduction, opens with the plain one. The receiver
//! answers under SHA-256(service id + salt)[:3], on its data and on its
//! acknowledgements alike, and the sender's packets follow suit. That is what
//! a Pixel does in either role, so it is what this does in either role.
//!
//! Every data packet has to be acknowledged, with its own length. A Pixel
//! keeps count of the bytes it has sent and not had acknowledged, and the
//! count outlives the channel: after one transfer here stalled with some
//! 56 KB of a packet never acknowledged, every data packet that phone sent on
//! any later channel waited two seconds first, until an acknowledgement large
//! enough to cover the debt cleared it.
//!
//! From the introduction on it is the stream `blea_send` carries, with a length
//! in front of each packet where Weave has its packet headers. Behind the
//! hashes the bytes are that stream, `[u32 length][OfflineFrame]` after
//! another, and a packet is not obliged to hold exactly one: we send one frame
//! a packet, but a Pixel sending a frame too large for its liking puts the
//! four length bytes in one packet and the frame in the next.
//!
//! Receiving is the same exchange from the other end. `L2capListener` takes a
//! channel number from the kernel, the receiver names it in its advertisement,
//! and a phone that sends to us may open it in place of the GATT socket. The
//! session it carries is the one `blea_recv_linux` runs for a Weave connection.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context};
use bluer::l2cap::stream::OwnedWriteHalf;
use bluer::l2cap::{Socket, SocketAddr, Stream, StreamListener};
use btleplug::api::{AddressType as PeerAddressType, Peripheral as _};
use btleplug::platform::Peripheral;
use futures::FutureExt;
use sha2::{Digest, Sha256};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, Interest};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ble_receiver::{ActivePeer, LE_DYNAMIC_PSMS};
use super::blea_recv_linux::{claim_session, run_inbound_session, splice_upgraded};
use super::blea_send::{build_multiplex_connection_request, BleChannel, NEARBY_SHARING_HASH};
use crate::channel::ChannelMessage;

const INNER_NAME: &str = "BleL2cap";

/// BleL2capPacket commands. Sending, the ones for fetching an advertisement are
/// not used: it has been read over GATT by now. Receiving, they are answered,
/// since the peer decides where it reads ours.
const REQUEST_ADVERTISEMENT: u8 = 1;
const REQUEST_ADVERTISEMENT_FINISH: u8 = 2;
const REQUEST_DATA_CONNECTION: u8 = 3;
const RESPONSE_ADVERTISEMENT: u8 = 21;
const RESPONSE_SERVICE_ID_NOT_FOUND: u8 = 22;
const RESPONSE_DATA_CONNECTION_READY: u8 = 23;
const RESPONSE_DATA_CONNECTION_FAILURE: u8 = 24;

/// What marks a packet body as a socket control frame rather than data.
const CONTROL_PACKET: [u8; 3] = [0x00, 0x00, 0x00];

/// SocketControlFrame types, from `proto/mediums/ble_frames.proto`.
const CONTROL_INTRODUCTION: u8 = 1;
const CONTROL_DISCONNECTION: u8 = 2;
const CONTROL_PACKET_ACKNOWLEDGEMENT: u8 = 3;

/// Largest packet body accepted from the peer: the same bound as a Weave
/// message, since it carries the same thing. The channel is open to any nearby
/// device without pairing, so a declared length must not size a buffer freely.
const MAX_PACKET: usize = super::ble_receiver::MAX_WEAVE_MESSAGE;

/// How long the peer has to answer the data-connection request once it has
/// accepted the channel. Stands in for the close a phone never sends when it
/// takes the channel and then says nothing on it: a Pixel 11 did exactly that
/// here, answering the connect with success and our request with silence, the
/// link up throughout. Opening the channel is not under this bound - the kernel
/// reports the peer's refusal, or the loss of the link, as the connect's result.
///
/// On a channel a peer opened to us, how long it has to make that request.
/// There it stands in for the close a peer never sends when it opens the
/// channel and walks off, which would otherwise hold it for as long as the
/// link lasts.
const SETUP_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// The largest L2CAP message (SDU) we take on a channel opened to us, chosen
/// by measurement: a Pixel 11 sending 1.5 MB with no Wi-Fi hand-over, rates
/// taken once the file was flowing.
///
/// - The kernel's default of 672 works, at about 72 KB/s.
/// - 4096 gives about 78 KB/s.
/// - The largest, 65535, hangs. The kernel stops granting credits once the
///   message it is reassembling outgrows what it reckons is left of the
///   socket's receive buffer, which is a small fraction of the buffer; the
///   phone sent one 65535-byte message, ran out of credits 56 KB into it and
///   was never given another.
///
/// So a size that is as fast as was seen, well short of the one that hangs.
const RECEIVE_MTU: u16 = 4096;

/// Channels the kernel holds for us between one `accept` and the next. A
/// phone opens them one at a time; this is room for a second phone.
const ACCEPT_BACKLOG: u32 = 4;

/// Write one `[u32 length][body]` packet.
async fn write_packet<W>(to: &mut W, body: &[u8]) -> Result<(), anyhow::Error>
where
    W: AsyncWrite + Unpin,
{
    let length = u32::try_from(body.len()).context("packet too large to frame")?;
    // In one buffer, so a write that fails part-way cannot leave a length on
    // the channel with no body behind it.
    let mut packet = Vec::with_capacity(4 + body.len());
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(body);
    to.write_all(&packet).await?;
    Ok(())
}

/// Read one `[u32 length][body]` packet and return its body.
async fn read_packet<R>(from: &mut R) -> Result<Vec<u8>, anyhow::Error>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0u8; 4];
    from.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_PACKET {
        return Err(anyhow!("peer declared a {length} B packet"));
    }
    let mut body = vec![0u8; length];
    from.read_exact(&mut body).await?;
    Ok(body)
}

/// A control packet body whose frame holds only the service hash and, for an
/// acknowledgement, the size received:
/// `00 00 00 | 08 <type> | <field> <n> { 0a 03 <hash> [10 <varint size>] }`.
fn build_control(frame_type: u8, hash: &[u8; 3], received: Option<u32>) -> Vec<u8> {
    let mut inner = vec![0x0a, 0x03];
    inner.extend_from_slice(hash);
    if let Some(mut size) = received {
        inner.push(0x10);
        while size >= 0x80 {
            inner.push((size & 0x7f) as u8 | 0x80);
            size >>= 7;
        }
        inner.push(size as u8);
    }

    // The frame's own field number is its type plus one: introduction is field
    // 2, disconnection 3, acknowledgement 4. Wire type 2, length-delimited.
    let field = ((frame_type + 1) << 3) | 0x02;
    let mut out = Vec::with_capacity(7 + inner.len());
    out.extend_from_slice(&CONTROL_PACKET);
    out.extend_from_slice(&[0x08, frame_type, field]);
    // At most 3 + 2 + 1 + 5 bytes, so it always fits the one length byte.
    out.push(inner.len() as u8);
    out.extend_from_slice(&inner);
    out
}

/// The SocketControlFrame type of a control packet body, if it has one.
fn control_type(body: &[u8]) -> Option<u8> {
    let frame = body.strip_prefix(&CONTROL_PACKET)?;
    match frame {
        [0x08, frame_type, ..] => Some(*frame_type),
        _ => None,
    }
}

/// The hash a receiver puts on its packets once the sender has introduced
/// itself with `salt`: SHA-256(service id + salt)[:3]. Checked against a
/// Pixel: for the salt `xloGCn2JTiN0gZvTE7omkl` it answered under `7c 4a d5`.
fn salted_service_hash(salt: &[u8]) -> [u8; 3] {
    let digest = Sha256::new()
        .chain_update(b"NearbySharing")
        .chain_update(salt)
        .finalize();
    [digest[0], digest[1], digest[2]]
}

/// The salt in an introduction to our service, if it is one and has one:
/// `00 00 00 | 08 01 | 12 <n> { 0a 03 <hash> | 10 <version> | 1a <m> <salt> }`.
///
/// Read field by field, since nothing obliges a peer to keep that order, and
/// only as far as single-byte tags and lengths go: a frame google/nearby would
/// read is under 128 bytes.
fn introduction_salt(packet: &[u8]) -> Option<&[u8]> {
    let frame = packet.strip_prefix(&CONTROL_PACKET)?;
    let [0x08, CONTROL_INTRODUCTION, 0x12, length, rest @ ..] = frame else {
        return None;
    };
    let mut fields = rest.get(..usize::from(*length))?;

    let mut ours = false;
    let mut salt = None;
    while let [tag, rest @ ..] = fields {
        match tag & 0x07 {
            // A varint: it ends at the first byte without the top bit.
            0 => {
                let end = rest.iter().position(|byte| byte & 0x80 == 0)?;
                fields = rest.get(end + 1..)?;
            }
            // Length-delimited.
            2 => {
                let (length, rest) = rest.split_first()?;
                if length & 0x80 != 0 {
                    return None;
                }
                let value = rest.get(..usize::from(*length))?;
                match tag >> 3 {
                    1 => ours = value == NEARBY_SHARING_HASH.as_slice(),
                    3 => salt = Some(value),
                    _ => {}
                }
                fields = rest.get(usize::from(*length)..)?;
            }
            _ => return None,
        }
    }
    if ours {
        salt.filter(|salt| !salt.is_empty())
    } else {
        None
    }
}

/// What a packet from the peer turned out to be.
#[derive(Debug, PartialEq, Eq)]
enum Inbound<'a> {
    /// A data packet: the hash it came under, and the bytes of the frame
    /// stream it carries, for the stack above to cut into frames.
    Data { hash: [u8; 3], bytes: &'a [u8] },
    /// The sender introducing itself, with the salt it gave if it gave one.
    Introduction(Option<&'a [u8]>),
    /// The peer is done with the session, whether it worked or it never
    /// wanted one.
    Goodbye,
    /// A control frame nothing waits on, or a packet with nothing in it.
    Nothing,
}

/// Sort one packet body.
fn sort_packet(packet: &[u8]) -> Inbound<'_> {
    if packet.starts_with(&CONTROL_PACKET) {
        return match control_type(packet) {
            Some(CONTROL_INTRODUCTION) => Inbound::Introduction(introduction_salt(packet)),
            Some(CONTROL_DISCONNECTION) => Inbound::Goodbye,
            // Its receipt for a packet of ours. The credits already paced
            // that send; nothing waits on it.
            Some(CONTROL_PACKET_ACKNOWLEDGEMENT) => Inbound::Nothing,
            other => {
                debug!(
                    "{INNER_NAME}: control frame {other:?}: {:02x?}",
                    packet.get(..packet.len().min(24))
                );
                Inbound::Nothing
            }
        };
    }

    // `[hash(3)][bytes]`. The bytes are not checked against the frame lengths
    // inside them: a frame may start in one packet and end in another, and
    // whoever reads the stream bounds every length it finds there.
    match packet.split_first_chunk::<3>() {
        Some((hash, bytes)) if !bytes.is_empty() => Inbound::Data { hash: *hash, bytes },
        _ => Inbound::Nothing,
    }
}

/// Which end of a channel we are. The sender is the one that opened it and
/// made the introduction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Sender,
    Receiver,
}

/// An open data channel, past the handshake: whole packets in, whole packets
/// out, and the service hash our own packets carry.
struct Link {
    /// Packets from the peer. They are read whole in a task of their own,
    /// because `read_exact` is not cancel-safe: sharing a `select!` with
    /// anything else would drop half a packet whenever the other branch won.
    /// The channel is small so a peer sending faster than the stack above
    /// reads is held back by L2CAP's own credits, not buffered here.
    packets: mpsc::Receiver<Vec<u8>>,
    reader: tokio::task::JoinHandle<()>,
    to_peer: OwnedWriteHalf,
    role: Role,
    /// The hash on what we send. The plain one until the session's is known:
    /// a receiver works it out from the salt in the introduction, and a
    /// sender takes it from the receiver's first packet, which also covers a
    /// receiver that never salts.
    hash: [u8; 3],
    heard_from_peer: bool,
}

impl Link {
    fn new(stream: Stream, role: Role) -> Self {
        let (mut from_peer, to_peer) = stream.into_split();
        let (packets_tx, packets) = mpsc::channel::<Vec<u8>>(4);
        let reader = tokio::spawn(async move {
            loop {
                match read_packet(&mut from_peer).await {
                    Ok(packet) => {
                        if packets_tx.send(packet).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        debug!("{INNER_NAME}: channel closed: {e}");
                        break;
                    }
                }
            }
        });
        Self {
            packets,
            reader,
            to_peer,
            role,
            hash: NEARBY_SHARING_HASH,
            heard_from_peer: false,
        }
    }

    /// Send every whole `[u32 length][frame]` message in `pending` as a data
    /// packet, leaving behind one that has not all arrived yet.
    async fn send_frames(&mut self, pending: &mut Vec<u8>) -> Result<(), anyhow::Error> {
        while let Some(prefix) = pending.first_chunk::<4>() {
            let len = u32::from_be_bytes(*prefix) as usize;
            if len == 0 || len > MAX_PACKET {
                return Err(anyhow!("refusing insane outbound frame length {len}"));
            }
            if pending.len() < 4 + len {
                break;
            }

            let mut body = Vec::with_capacity(3 + 4 + len);
            body.extend_from_slice(&self.hash);
            body.extend(pending.drain(..4 + len));
            // Returns once the kernel has taken the bytes, and it takes them
            // only as the peer grants credits - the backpressure the Weave
            // path gets from waiting on each write's acknowledgement.
            write_packet(&mut self.to_peer, &body)
                .await
                .context("send failed")?;
        }
        Ok(())
    }

    /// Take one packet from the peer: settle which hash our own packets go
    /// under, acknowledge it if it is data, and say what it was.
    async fn receive<'a>(&mut self, packet: &'a [u8]) -> Result<Inbound<'a>, anyhow::Error> {
        let inbound = sort_packet(packet);
        match inbound {
            Inbound::Introduction(Some(salt)) if self.role == Role::Receiver => {
                self.hash = salted_service_hash(salt);
                debug!(
                    "{INNER_NAME}: introduced with a salt; answering under {:02x?}",
                    self.hash
                );
            }
            Inbound::Data { hash, .. } => {
                if self.role == Role::Sender && self.hash != hash {
                    info!(
                        "{INNER_NAME}: peer is using service hash {hash:02x?} (was {:02x?})",
                        self.hash
                    );
                    self.hash = hash;
                }
                self.heard_from_peer = true;

                // Bounded by MAX_PACKET when it was read, so it fits.
                let received = packet.len() as u32;
                let ack = build_control(CONTROL_PACKET_ACKNOWLEDGEMENT, &self.hash, Some(received));
                write_packet(&mut self.to_peer, &ack)
                    .await
                    .context("could not acknowledge a packet")?;
            }
            _ => {}
        }
        Ok(inbound)
    }

    /// Tell the peer the session is over before the channel goes; it frees its
    /// side on this rather than on a timeout. Nothing rides on whether it
    /// arrives - the peer may already have closed.
    async fn say_goodbye(&mut self) {
        let goodbye = build_control(CONTROL_DISCONNECTION, &self.hash, None);
        if let Err(e) = write_packet(&mut self.to_peer, &goodbye).await {
            debug!("{INNER_NAME}: no goodbye sent: {e}");
        }
    }

    /// Let the channel go, and say whether the peer ever sent data on it.
    fn close(self) -> bool {
        self.reader.abort();
        self.heard_from_peer
    }
}

/// Wait for a channel `Stream::connect` has returned to really be connected.
///
/// bluer's connect waits for the socket to turn writable and then asks it for
/// an error. A socket that has not started connecting is writable, tokio can
/// have taken note of that before the connect began, and a connect still under
/// way has no error to report. Connect then returns at once with the channel
/// still being set up, and the first write is refused as not connected: about
/// one open in seven here, each one a transfer sent down the GATT socket
/// instead. Known to bluer as https://github.com/bluez/bluer/issues/163.
///
/// The kernel reports a connecting Bluetooth socket as writable only once it
/// is connected (`bt_sock_poll`), and wakes it with an error when the connect
/// fails. Readiness asked for from here on is therefore that event and nothing
/// older. bluer's own registration cannot be asked again from outside, so this
/// waits on a second handle to the same socket. A failed connect ends the wait
/// as well, and the write that follows reports it.
async fn channel_connected(stream: &Stream) -> Result<(), anyhow::Error> {
    // SAFETY: `stream` owns this descriptor and is borrowed for the whole
    // call, so it is open for as long as the borrow made here is used.
    let socket = unsafe { BorrowedFd::borrow_raw(stream.as_raw_fd()) }
        .try_clone_to_owned()
        .context("could not watch the channel connect")?;
    // SAFETY: `socket` is a descriptor of its own that the `AsyncFd` takes
    // ownership of, so it stays open, and stays the same one, until that is
    // dropped.
    let socket = unsafe { AsyncFd::register_with_interest(socket, Interest::WRITABLE) }
        .map_err(std::io::Error::from)
        .context("could not watch the channel connect")?;
    socket
        .writable()
        .await
        .map(drop)
        .context("could not watch the channel connect")
}

/// Open the peer's L2CAP channel, complete the data-connection handshake, and
/// return the channel `OutboundRequest` rides on.
///
/// The link is brought up through BlueZ first and the channel then joins it,
/// with discovery's scan held off meanwhile. The kernel starts an LE link only
/// when it next hears the peer advertise, and a running scan can put that off
/// for a whole scan window. Discovery has not always just had this peer
/// connected, either: one that broadcasts its full advertisement is listed
/// without a connection ever being made.
pub async fn open_l2cap(peripheral: Peripheral, psm: u16) -> Result<BleChannel, anyhow::Error> {
    let _pause = super::DiscoveryPause::new();
    if !peripheral.is_connected().await.unwrap_or(false) {
        peripheral.connect().await?;
    }

    let address: bluer::Address = peripheral
        .address()
        .to_string()
        .parse()
        .context("peer has no usable Bluetooth address")?;
    // A phone advertises from a random address. Only a device that says it is
    // public is reached as one.
    let public = peripheral
        .properties()
        .await?
        .and_then(|p| p.address_type)
        .is_some_and(|t| t == PeerAddressType::Public);
    let address_type = if public {
        bluer::AddressType::LePublic
    } else {
        bluer::AddressType::LeRandom
    };

    let setup = async {
        // Not bounded: a peer with nothing listening on the PSM refuses the
        // channel, and the kernel ends the connect with that refusal.
        let mut stream = Stream::connect(SocketAddr::new(address, address_type, psm)).await?;
        channel_connected(&stream).await?;
        write_packet(&mut stream, &[REQUEST_DATA_CONNECTION]).await?;
        let answer = tokio::time::timeout(SETUP_BOUND, read_packet(&mut stream))
            .await
            .map_err(|_| anyhow!("no answer from the peer"))??;
        if answer != [RESPONSE_DATA_CONNECTION_READY] {
            return Err(anyhow!(
                "peer answered the data-connection request with {:02x?}",
                answer.get(..answer.len().min(8))
            ));
        }
        write_packet(&mut stream, &build_multiplex_connection_request()).await?;
        Ok(stream)
    };
    let stream = setup
        .await
        .map_err(|e: anyhow::Error| e.context(format!("L2CAP channel {psm:#06x}")))?;
    info!(
        "{INNER_NAME}: channel {psm:#06x} open to {address}, sending up to {} B at a time",
        stream.as_ref().send_mtu().unwrap_or_default()
    );

    // Small for the reason `blea_send` gives: writes have to block until the
    // bytes are really on their way, or "finished" means nothing.
    let (near, mut far) = tokio::io::duplex(16 * 1024);

    tokio::spawn(async move {
        let mut link = Link::new(stream, Role::Sender);
        let mut pending: Vec<u8> = Vec::new();

        loop {
            let mut buf = [0u8; 8192];
            tokio::select! {
                // Outbound: whole `[u32 length][frame]` messages only.
                r = far.read(&mut buf) => {
                    match r {
                        Ok(0) | Err(_) => break,
                        Ok(n) => pending.extend_from_slice(&buf[..n]),
                    }
                    if let Err(e) = link.send_frames(&mut pending).await {
                        warn!("{INNER_NAME}: {e:#}");
                        break;
                    }
                }

                // Inbound.
                packet = link.packets.recv() => {
                    let Some(packet) = packet else { break };
                    match link.receive(&packet).await {
                        Ok(Inbound::Data { bytes, .. }) => {
                            if far.write_all(bytes).await.is_err() {
                                break;
                            }
                        }
                        Ok(Inbound::Goodbye) => {
                            info!("{INNER_NAME}: peer closed the session");
                            break;
                        }
                        Ok(Inbound::Introduction(_) | Inbound::Nothing) => {}
                        Err(e) => {
                            warn!("{INNER_NAME}: {e:#}");
                            break;
                        }
                    }
                }
            }
        }

        link.say_goodbye().await;
        let heard_from_peer = link.close();

        // The link was brought up through BlueZ, so it is BlueZ's to drop. A
        // phone we stay connected to stops being discoverable as a receiver.
        if let Err(e) = peripheral.disconnect().await {
            debug!("{INNER_NAME}: disconnect failed: {e}");
        }

        if heard_from_peer {
            info!("{INNER_NAME}: pump ended");
        } else {
            warn!(
                "{INNER_NAME}: peer accepted the channel then closed it without a word - it is \
                 advertising Nearby but is not on the Quick Share receiving screen"
            );
        }
    });

    Ok(BleChannel { stream: near })
}

/// What a channel opened to us needs from the receiver it belongs to.
#[derive(Clone)]
pub(super) struct L2capReceiver {
    /// The full advertisement, for a peer that asks for it here and not over
    /// GATT.
    pub(super) advertisement: Arc<[u8]>,
    /// Shared with the GATT socket: one BLE session at a time, whichever of
    /// the two it arrives on.
    pub(super) active: Arc<Mutex<ActivePeer>>,
    pub(super) adapter: bluer::Adapter,
    pub(super) sender: tokio::sync::broadcast::Sender<ChannelMessage>,
    /// Told of every channel opened to us, so the advertiser can put the
    /// advertisement back: see where `blea_recv_linux` waits on it.
    pub(super) connected: Arc<tokio::sync::Notify>,
}

/// The L2CAP channel a phone sending to us connects to.
pub(super) struct L2capListener {
    listener: StreamListener,
    psm: u16,
}

impl L2capListener {
    /// Listen on a channel number the kernel picks.
    pub(super) async fn bind() -> Result<Self, anyhow::Error> {
        let socket = Socket::<Stream>::new_stream()?;
        socket.bind(SocketAddr::any_le())?;
        // Not worth losing the channel over: without it transfers are slower,
        // nothing more.
        if let Err(e) = socket.set_recv_mtu(RECEIVE_MTU) {
            warn!("{INNER_NAME}: keeping the kernel's default receive MTU: {e}");
        }
        let listener = socket
            .listen(ACCEPT_BACKLOG)
            .context("could not listen for L2CAP connections")?;
        let psm = listener.as_ref().local_addr()?.psm;
        // A peer only dials a PSM in the LE dynamic range - ours turns down
        // any other too - so one outside it is not worth advertising.
        if !LE_DYNAMIC_PSMS.contains(&psm) {
            return Err(anyhow!(
                "the kernel assigned PSM {psm:#06x}, outside the LE dynamic range"
            ));
        }
        Ok(Self { listener, psm })
    }

    /// The channel number to advertise.
    pub(super) fn psm(&self) -> u16 {
        self.psm
    }

    /// Serve every channel a peer opens, until `ctk` is cancelled.
    pub(super) async fn serve(self, receiver: L2capReceiver, ctk: CancellationToken) {
        loop {
            let accepted = tokio::select! {
                _ = ctk.cancelled() => break,
                accepted = self.listener.accept() => accepted,
            };
            match accepted {
                Ok((stream, peer)) => {
                    receiver.connected.notify_one();
                    tokio::spawn(serve_channel(
                        stream,
                        peer.addr.to_string(),
                        receiver.clone(),
                    ));
                }
                // Not retried: an error here is the socket's, not one
                // connection's, and the GATT socket is still there.
                Err(e) => {
                    warn!("{INNER_NAME}: no longer taking L2CAP connections: {e}");
                    break;
                }
            }
        }
    }
}

/// The answer to a peer fetching our advertisement over the channel:
/// `[RESPONSE_ADVERTISEMENT][u16 length][advertisement]`.
fn build_advertisement_response(advertisement: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(advertisement.len()).ok()?;
    let mut out = Vec::with_capacity(3 + advertisement.len());
    out.push(RESPONSE_ADVERTISEMENT);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(advertisement);
    Some(out)
}

/// Answer a peer's requests on a channel it has just opened, returning when it
/// asks for the data connection. That request is left for the caller to
/// answer, since whether it is granted depends on who else is connected.
///
/// A peer may fetch our advertisement here first, the way it would from the
/// slot-0 characteristic: `[REQUEST_ADVERTISEMENT][u16 length = 3][service
/// hash]`. One that only wanted that closes the channel, which is the error.
async fn serve_requests<S>(stream: &mut S, advertisement: &[u8]) -> Result<(), anyhow::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let request = read_packet(stream).await?;
        match request.as_slice() {
            [REQUEST_DATA_CONNECTION] => return Ok(()),
            [REQUEST_ADVERTISEMENT, 0, 3, hash @ ..] if hash == NEARBY_SHARING_HASH => {
                let response = build_advertisement_response(advertisement)
                    .unwrap_or_else(|| vec![RESPONSE_SERVICE_ID_NOT_FOUND]);
                write_packet(stream, &response).await?;
                debug!("{INNER_NAME}: served our advertisement over the channel");
            }
            [REQUEST_ADVERTISEMENT, ..] => {
                write_packet(stream, &[RESPONSE_SERVICE_ID_NOT_FOUND]).await?;
            }
            [REQUEST_ADVERTISEMENT_FINISH] => {}
            other => {
                return Err(anyhow!(
                    "unexpected request {:02x?}",
                    other.get(..other.len().min(8))
                ));
            }
        }
    }
}

/// One channel a peer opened to us, from its first request to the end of the
/// session it carries.
async fn serve_channel(mut stream: Stream, device: String, receiver: L2capReceiver) {
    match tokio::time::timeout(
        SETUP_BOUND,
        serve_requests(&mut stream, &receiver.advertisement),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            debug!("{INNER_NAME}: {device} left without a data connection: {e:#}");
            return;
        }
        Err(_) => {
            debug!("{INNER_NAME}: {device} opened the channel and asked for nothing");
            return;
        }
    }

    // Outside the bound above: a claim made inside it would be lost, never
    // released, if the bound ran out between the claim and the answer.
    let Some(generation) = claim_session(&receiver.active, &receiver.adapter, &device).await else {
        info!(
            "{INNER_NAME}: refusing a data connection from {device}: another device's session \
             is active"
        );
        if let Err(e) = write_packet(&mut stream, &[RESPONSE_DATA_CONNECTION_FAILURE]).await {
            debug!("{INNER_NAME}: no refusal sent: {e:#}");
        }
        return;
    };
    let release = {
        let active = receiver.active.clone();
        // Free the receiver for the next device, unless a newer session
        // already took it.
        move || {
            if let Ok(mut active) = active.lock() {
                active.end(generation);
            }
        }
    };
    if let Err(e) = write_packet(&mut stream, &[RESPONSE_DATA_CONNECTION_READY]).await {
        warn!("{INNER_NAME}: could not accept the data connection from {device}: {e:#}");
        release();
        return;
    }
    info!(
        "{INNER_NAME}: data connection from {device}, receiving up to {} B at a time",
        stream.as_ref().recv_mtu().unwrap_or_default()
    );

    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    let (upgrade_tx, upgrade_rx) = mpsc::unbounded_channel();
    let (switch_tx, switch_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        run_inbound_session(theirs, receiver.sender, upgrade_tx, switch_tx).await;
        release();
    });

    pump_inbound(
        Link::new(stream, Role::Receiver),
        ours,
        upgrade_rx,
        switch_rx,
    )
    .await;
    info!("{INNER_NAME}: channel from {device} closed");
}

/// Carry a session between the peer's channel and `ours`, the duplex its
/// `InboundRequest` reads, until either ends or the session moves to the
/// socket a bandwidth upgrade opened.
async fn pump_inbound(
    mut link: Link,
    mut ours: DuplexStream,
    mut upgrade_rx: mpsc::UnboundedReceiver<tokio::net::TcpStream>,
    mut switch_rx: mpsc::UnboundedReceiver<()>,
) {
    let mut pending: Vec<u8> = Vec::new();
    let mut upgraded: Option<tokio::net::TcpStream> = None;

    loop {
        let mut buf = [0u8; 8192];
        tokio::select! {
            packet = link.packets.recv() => {
                let Some(packet) = packet else { break };
                match link.receive(&packet).await {
                    Ok(Inbound::Data { bytes, .. }) => {
                        if ours.write_all(bytes).await.is_err() {
                            break;
                        }
                    }
                    Ok(Inbound::Goodbye) => {
                        info!("{INNER_NAME}: peer closed the session");
                        break;
                    }
                    Ok(Inbound::Introduction(_) | Inbound::Nothing) => {}
                    Err(e) => {
                        warn!("{INNER_NAME}: {e:#}");
                        break;
                    }
                }
            }

            r = ours.read(&mut buf) => {
                match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => pending.extend_from_slice(&buf[..n]),
                }
                if let Err(e) = link.send_frames(&mut pending).await {
                    warn!("{INNER_NAME}: {e:#}");
                    break;
                }
            }

            Some(sock) = upgrade_rx.recv() => {
                info!("{INNER_NAME}: upgraded socket ready, holding for SAFE_TO_CLOSE");
                upgraded = Some(sock);
            }

            Some(()) = switch_rx.recv() => {
                let Some(sock) = upgraded.take() else {
                    warn!("{INNER_NAME}: asked to switch but no upgraded socket arrived");
                    continue;
                };
                // What is still owed to this channel. InboundRequest writes
                // SAFE_TO_CLOSE before it signals the switch, so it is already
                // in the duplex: stop at the first read that would wait.
                while let Some(Ok(n)) = ours.read(&mut buf).now_or_never() {
                    if n == 0 {
                        break;
                    }
                    pending.extend_from_slice(&buf[..n]);
                }
                if let Err(e) = link.send_frames(&mut pending).await {
                    warn!("{INNER_NAME}: {e:#}");
                }
                // The channel stays open under the upgraded socket: closing
                // it could discard what was just written and not yet sent.
                link.say_goodbye().await;
                splice_upgraded(sock, &mut ours).await;
                link.close();
                return;
            }
        }
    }

    link.say_goodbye().await;
    link.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_packet_round_trips_with_its_length_in_front() {
        let (mut a, mut b) = tokio::io::duplex(64);
        write_packet(&mut a, &[REQUEST_DATA_CONNECTION])
            .await
            .expect("writes");

        let mut raw = [0u8; 5];
        b.read_exact(&mut raw).await.expect("reads");
        assert_eq!(raw, [0, 0, 0, 1, 3]);

        write_packet(&mut a, b"hello").await.expect("writes");
        assert_eq!(read_packet(&mut b).await.expect("reads"), b"hello");
    }

    #[tokio::test]
    async fn a_packet_declared_empty_or_too_large_is_refused() {
        for declared in [0u32, MAX_PACKET as u32 + 1, u32::MAX] {
            let (mut a, mut b) = tokio::io::duplex(64);
            a.write_all(&declared.to_be_bytes()).await.expect("writes");
            assert!(
                read_packet(&mut b).await.is_err(),
                "{declared} was accepted"
            );
        }
    }

    #[tokio::test]
    async fn a_channel_that_ends_mid_packet_is_an_error() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 9, 1, 2]).await.expect("writes");
        drop(a);
        assert!(read_packet(&mut b).await.is_err());
    }

    #[test]
    fn acknowledgement_matches_the_proto() {
        // type = PACKET_ACKNOWLEDGEMENT, packet_acknowledgement (field 4)
        // { service_id_hash, received_size = 300 as a two-byte varint }.
        assert_eq!(
            build_control(
                CONTROL_PACKET_ACKNOWLEDGEMENT,
                &[0xfc, 0x9f, 0x5e],
                Some(300)
            ),
            [0, 0, 0, 0x08, 0x03, 0x22, 0x08, 0x0a, 0x03, 0xfc, 0x9f, 0x5e, 0x10, 0xac, 0x02]
        );
    }

    #[test]
    fn disconnection_matches_the_proto() {
        // type = DISCONNECTION, disconnection (field 3) { service_id_hash }.
        let goodbye = build_control(CONTROL_DISCONNECTION, &[0xfc, 0x9f, 0x5e], None);
        assert_eq!(
            goodbye,
            [0, 0, 0, 0x08, 0x02, 0x1a, 0x05, 0x0a, 0x03, 0xfc, 0x9f, 0x5e]
        );
        assert_eq!(control_type(&goodbye), Some(CONTROL_DISCONNECTION));
    }

    #[test]
    fn a_data_packet_gives_up_its_bytes_and_its_hash() {
        assert_eq!(
            sort_packet(&[1, 2, 3, 0, 0, 0, 2, 0xaa, 0xbb]),
            Inbound::Data {
                hash: [1, 2, 3],
                bytes: &[0, 0, 0, 2, 0xaa, 0xbb]
            }
        );
    }

    #[test]
    fn a_frame_split_across_packets_is_passed_on_as_it_comes() {
        // What a Pixel sent for a 65704-byte frame: the length on its own,
        // then the frame, each behind the hash.
        assert_eq!(
            sort_packet(&[0xfc, 0x9f, 0x5e, 0x00, 0x01, 0x00, 0xa8]),
            Inbound::Data {
                hash: NEARBY_SHARING_HASH,
                bytes: &[0x00, 0x01, 0x00, 0xa8]
            }
        );
        assert_eq!(
            sort_packet(&[0xfc, 0x9f, 0x5e, 0x0a, 0x82, 0x81]),
            Inbound::Data {
                hash: NEARBY_SHARING_HASH,
                bytes: &[0x0a, 0x82, 0x81]
            }
        );
    }

    #[test]
    fn a_packet_with_nothing_behind_the_hash_is_dropped() {
        for packet in [&[1, 2, 3][..], &[0xfc, 0x9f][..], &[][..]] {
            assert_eq!(sort_packet(packet), Inbound::Nothing, "{packet:02x?}");
        }
    }

    /// The introduction a Pixel 11 opened a channel to us with.
    const PIXEL_INTRODUCTION: [u8; 38] = [
        0x00, 0x00, 0x00, 0x08, 0x01, 0x12, 0x1f, 0x0a, 0x03, 0xfc, 0x9f, 0x5e, 0x10, 0x02, 0x1a,
        0x16, b'x', b'l', b'o', b'G', b'C', b'n', b'2', b'J', b'T', b'i', b'N', b'0', b'g', b'Z',
        b'v', b'T', b'E', b'7', b'o', b'm', b'k', b'l',
    ];

    #[test]
    fn the_salted_hash_is_the_one_a_pixel_answered_under() {
        assert_eq!(
            salted_service_hash(b"xloGCn2JTiN0gZvTE7omkl"),
            [0x7c, 0x4a, 0xd5]
        );
        // And without a salt it is the plain one.
        assert_eq!(salted_service_hash(b""), NEARBY_SHARING_HASH);
    }

    #[test]
    fn an_introduction_gives_up_its_salt() {
        assert_eq!(
            sort_packet(&PIXEL_INTRODUCTION),
            Inbound::Introduction(Some(b"xloGCn2JTiN0gZvTE7omkl"))
        );
        // Ours is the same frame with a salt of its own.
        let ours = build_multiplex_connection_request();
        assert_eq!(introduction_salt(&ours).map(<[u8]>::len), Some(22));
    }

    #[test]
    fn an_introduction_without_a_usable_salt_has_none() {
        // No salt field, as a peer from before salts sends it.
        let unsalted = [
            0, 0, 0, 0x08, 0x01, 0x12, 0x07, 0x0a, 0x03, 0xfc, 0x9f, 0x5e, 0x10, 0x02,
        ];
        assert_eq!(sort_packet(&unsalted), Inbound::Introduction(None));

        // Another service's.
        let mut other = PIXEL_INTRODUCTION;
        other[9] = 0x00;
        assert_eq!(sort_packet(&other), Inbound::Introduction(None));

        // Cut short anywhere, it is still an introduction and never a panic.
        for end in 5..PIXEL_INTRODUCTION.len() {
            assert_eq!(
                sort_packet(&PIXEL_INTRODUCTION[..end]),
                Inbound::Introduction(None),
                "cut at {end}"
            );
        }
        // A length that runs past the frame, and one with the top bit set.
        let mut long = PIXEL_INTRODUCTION;
        long[15] = 0x7f;
        assert_eq!(introduction_salt(&long), None);
        long[15] = 0x96;
        assert_eq!(introduction_salt(&long), None);
    }

    #[test]
    fn control_packets_are_sorted_by_type() {
        let hash = NEARBY_SHARING_HASH;
        let goodbye = build_control(CONTROL_DISCONNECTION, &hash, None);
        assert_eq!(sort_packet(&goodbye), Inbound::Goodbye);
        let ack = build_control(CONTROL_PACKET_ACKNOWLEDGEMENT, &hash, Some(300));
        assert_eq!(sort_packet(&ack), Inbound::Nothing);
    }

    /// Feed `requests` to `serve_requests` and return how it ended and what it
    /// wrote back.
    async fn serve(requests: &[&[u8]]) -> (Result<(), anyhow::Error>, Vec<u8>) {
        let (mut peer, mut ours) = tokio::io::duplex(1024);
        for request in requests {
            write_packet(&mut peer, request).await.expect("writes");
        }
        // The peer has nothing more to ask; a run still reading ends on this.
        peer.shutdown().await.expect("closes");
        let ended = serve_requests(&mut ours, b"advertisement").await;
        drop(ours);
        let mut written = Vec::new();
        peer.read_to_end(&mut written).await.expect("reads");
        (ended, written)
    }

    #[tokio::test]
    async fn a_data_connection_request_is_left_for_the_caller_to_answer() {
        let (ended, written) = serve(&[&[REQUEST_DATA_CONNECTION]]).await;
        assert!(ended.is_ok());
        assert!(written.is_empty());
    }

    #[tokio::test]
    async fn our_advertisement_is_served_to_a_peer_that_asks_for_it() {
        let request = [REQUEST_ADVERTISEMENT, 0, 3, 0xfc, 0x9f, 0x5e];
        let (ended, written) = serve(&[
            &request,
            &[REQUEST_ADVERTISEMENT_FINISH],
            &[REQUEST_DATA_CONNECTION],
        ])
        .await;
        assert!(ended.is_ok());
        let mut expected = vec![0, 0, 0, 16, RESPONSE_ADVERTISEMENT, 0, 13];
        expected.extend_from_slice(b"advertisement");
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn another_service_is_told_it_is_not_here() {
        let (ended, written) = serve(&[&[REQUEST_ADVERTISEMENT, 0, 3, 1, 2, 3]]).await;
        // It asked for nothing more, and closed.
        assert!(ended.is_err());
        assert_eq!(written, [0, 0, 0, 1, RESPONSE_SERVICE_ID_NOT_FOUND]);
    }

    #[tokio::test]
    async fn an_unknown_request_ends_the_channel() {
        for request in [
            &[RESPONSE_DATA_CONNECTION_READY][..],
            &[REQUEST_DATA_CONNECTION, 0][..],
            &[0xff][..],
        ] {
            let (ended, written) = serve(&[request]).await;
            assert!(ended.is_err(), "{request:02x?} was accepted");
            assert!(written.is_empty());
        }
    }

    #[test]
    fn control_type_wants_a_control_packet() {
        assert_eq!(control_type(&[0xfc, 0x9f, 0x5e, 0x08, 0x02]), None);
        assert_eq!(control_type(&[0, 0, 0]), None);
        assert_eq!(control_type(&[0, 0, 0, 0x08]), None);
        assert_eq!(control_type(&[]), None);
    }
}
