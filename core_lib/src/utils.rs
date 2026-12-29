// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use hkdf::Hkdf;
use if_addrs::get_if_addrs;
use num_bigint::{BigUint, ToBigInt};
use p256::elliptic_curve::Generate;
use p256::{PublicKey, SecretKey};
use rand::{Rng, RngExt};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt};
use ts_rs::TS;

use crate::{CUSTOM_DEVICE_NAME, CUSTOM_DOWNLOAD};

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize, TS)]
#[ts(export)]
pub enum DeviceType {
    Unknown = 0,
    Phone = 1,
    Tablet = 2,
    Laptop = 3,
}

impl DeviceType {
    pub fn from_raw_value(value: u8) -> Self {
        match value {
            0 => DeviceType::Unknown,
            1 => DeviceType::Phone,
            2 => DeviceType::Tablet,
            3 => DeviceType::Laptop,
            _ => DeviceType::Unknown,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct RemoteDeviceInfo {
    pub name: String,
    pub device_type: DeviceType,
}

impl RemoteDeviceInfo {
    pub fn serialize(&self) -> Vec<u8> {
        // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bit)
        let mut endpoint_info: Vec<u8> = vec![((self.device_type.clone() as u8) << 1) & 0b111];

        // 16 bytes: unknown random bytes
        endpoint_info.extend((0..16).map(|_| rand::rng().random_range(0..=255)));

        // Device name in UTF-8 prefixed with 1-byte length
        let mut name_chars = self.name.as_bytes().to_vec();
        if name_chars.len() > 255 {
            name_chars.truncate(255);
        }
        endpoint_info.push(name_chars.len() as u8);
        endpoint_info.extend(name_chars);

        endpoint_info
    }
}

pub fn gen_mdns_name(endpoint_id: [u8; 4]) -> String {
    let mut name_b = Vec::new();

    let pcp: [u8; 1] = [0x23];
    name_b.extend_from_slice(&pcp);

    name_b.extend_from_slice(&endpoint_id);

    let service_id: [u8; 3] = [0xFC, 0x9F, 0x5E];
    name_b.extend_from_slice(&service_id);

    let unknown_bytes: [u8; 2] = [0x00, 0x00];
    name_b.extend_from_slice(&unknown_bytes);

    URL_SAFE_NO_PAD.encode(&name_b)
}

/// Longest device name we can advertise, in bytes.
///
/// Both the mDNS endpoint-info record and the connection-request
/// `endpoint_info` prefix the name with a single length byte, so there is no
/// way to describe anything longer.
pub const MAX_DEVICE_NAME_LEN: usize = 255;

/// Truncate to [`MAX_DEVICE_NAME_LEN`] bytes on a char boundary, so a name that
/// is too long stays valid UTF-8 instead of being cut mid-codepoint.
pub fn truncate_device_name(name: &str) -> String {
    if name.len() <= MAX_DEVICE_NAME_LEN {
        return name.to_owned();
    }

    let mut end = MAX_DEVICE_NAME_LEN;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }

    name[..end].to_owned()
}

/// The name to advertise to peers: the user's chosen name if they set one,
/// otherwise the machine hostname.
///
/// This is the *display* name only. It deliberately does not feed the mDNS host
/// record or the WiFi Direct device name, both of which have to keep matching
/// what the OS actually answers to - see those call sites.
pub fn device_name() -> String {
    let custom = match CUSTOM_DEVICE_NAME.read() {
        Ok(guard) => guard.clone(),
        // A poisoned lock only means another thread panicked while setting the
        // name; falling back to the hostname beats propagating that.
        Err(e) => e.into_inner().clone(),
    };

    let name = custom.unwrap_or_else(|| {
        ::hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| String::from("rquickshare"))
    });

    truncate_device_name(&name)
}

pub fn gen_mdns_endpoint_info(device_type: u8, device_name: &str) -> String {
    let mut record = Vec::new();

    // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bits)
    // Device types: unknown=0, phone=1, tablet=2, laptop=3
    record.push(device_type << 1);

    let unknown_bytes = rand::rng().random::<[u8; 16]>();
    record.extend_from_slice(&unknown_bytes);

    let device_name = truncate_device_name(device_name);
    let device_name = device_name.as_bytes();
    let length = device_name.len() as u8;
    record.push(length);
    record.extend_from_slice(device_name);

    URL_SAFE_NO_PAD.encode(&record)
}

/// TLV record type carrying QR-code data (the advertising token, or the
/// AES-GCM encrypted device name when the peer is hidden).
pub const TLV_TYPE_QR_CODE: u8 = 1;

/// Parsed contents of the mDNS `n` (endpoint info) TXT record.
///
/// Layout:
/// - byte 0: version(3 bits) | visibility(1 bit) | device type(3 bits) | reserved(1 bit)
/// - bytes 1..17: 2-byte salt + 14-byte encrypted metadata key. This identifies
///   the advertiser's account, but is only meaningful to someone holding the
///   matching certificate from Google, so we don't interpret it.
/// - only when *visible*: 1-byte name length, then the UTF-8 device name.
/// - then: optional TLV records (1-byte type, 1-byte length, value).
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointInfoRecord {
    pub device_type: DeviceType,
    /// Set when the advertiser is hidden; such a peer publishes no plaintext
    /// name (it may instead carry an encrypted one in a QR TLV).
    pub hidden: bool,
    /// Plaintext device name. Always `None` when `hidden`.
    pub device_name: Option<String>,
    /// TLV records following the name, as (type, value).
    pub tlvs: Vec<(u8, Vec<u8>)>,
}

impl EndpointInfoRecord {
    /// Value of the first TLV record with `ttype`, if present.
    pub fn tlv(&self, ttype: u8) -> Option<&[u8]> {
        self.tlvs
            .iter()
            .find(|(t, _)| *t == ttype)
            .map(|(_, v)| v.as_slice())
    }
}

/// Parse a base64 (URL-safe, unpadded) endpoint info record.
pub fn parse_endpoint_info(encoded_str: &str) -> Result<EndpointInfoRecord, anyhow::Error> {
    let decoded_bytes = URL_SAFE_NO_PAD.decode(encoded_str)?;
    parse_endpoint_info_bytes(&decoded_bytes)
}

/// Parse a raw (already base64-decoded) endpoint info record.
pub fn parse_endpoint_info_bytes(bytes: &[u8]) -> Result<EndpointInfoRecord, anyhow::Error> {
    // The flag byte plus the 16 identity bytes are always present.
    if bytes.len() < 17 {
        return Err(anyhow!("Endpoint info too short: {} bytes", bytes.len()));
    }

    let flags = bytes[0];
    let hidden = (flags >> 4) & 0x1 == 1;
    let device_type = DeviceType::from_raw_value((flags >> 1) & 0x7);

    let mut i = 17usize;

    // A hidden advertiser omits the plaintext name entirely.
    let device_name = if hidden {
        None
    } else {
        let name_length = *bytes.get(i).ok_or_else(|| anyhow!("Missing name length"))? as usize;
        i += 1;
        let end = i
            .checked_add(name_length)
            .filter(|e| *e <= bytes.len())
            .ok_or_else(|| anyhow!("Invalid name length {name_length}"))?;
        let name = String::from_utf8(bytes[i..end].to_vec())?;
        i = end;
        Some(name)
    };

    // Optional TLV records. A malformed/truncated one only costs us the
    // remainder - keep whatever parsed cleanly rather than failing the peer.
    let mut tlvs = Vec::new();
    while i + 2 <= bytes.len() {
        let ttype = bytes[i];
        let tlen = bytes[i + 1] as usize;
        i += 2;

        let end = match i.checked_add(tlen) {
            Some(e) if e <= bytes.len() => e,
            _ => break,
        };
        tlvs.push((ttype, bytes[i..end].to_vec()));
        i = end;
    }

    Ok(EndpointInfoRecord {
        device_type,
        hidden,
        device_name,
        tlvs,
    })
}

pub async fn stream_read_exact<S: AsyncRead + Unpin>(
    socket: &mut S,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    match socket.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn gen_ecdsa_keypair() -> (SecretKey, PublicKey) {
    let secret_key = SecretKey::generate();
    let public_key = secret_key.public_key();

    (secret_key, public_key)
}

pub fn encode_point(unsigned: Bytes) -> Result<Vec<u8>, anyhow::Error> {
    let big_int = BigUint::from_bytes_be(&unsigned)
        .to_bigint()
        .ok_or_else(|| anyhow!("Failed to convert to bigint"))?;

    Ok(big_int.to_signed_bytes_be())
}

/// Reads a coordinate written like `encode_point` (and by phones, which use
/// Java's `BigInteger`) back into the 32 bytes a SEC1 point needs. The signed
/// form can carry a leading 0x00 sign byte, and drops leading zero bytes, so
/// about one coordinate in 256 arrives shorter than 32 bytes.
pub fn decode_point(signed: &[u8]) -> Result<[u8; 32], anyhow::Error> {
    let start = signed.iter().position(|&b| b != 0).unwrap_or(signed.len());
    let magnitude = &signed[start..];
    if magnitude.len() > 32 {
        return Err(anyhow!(
            "EC coordinate is {} bytes, more than 32",
            magnitude.len()
        ));
    }

    let mut coordinate = [0u8; 32];
    coordinate[32 - magnitude.len()..].copy_from_slice(magnitude);
    Ok(coordinate)
}

pub fn hkdf_extract_expand(
    salt: &[u8],
    input: &[u8],
    info: &[u8],
    output_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), input);
    let mut okm = vec![0u8; output_len];
    hkdf.expand(info, &mut okm)
        .map_err(|e| anyhow!("HKDF expand failed: {}", e))?;
    Ok(okm)
}

/// The session keys derived from a completed UKEY2 exchange.
///
/// Both peers run the same ladder and arrive at the same four keys; only the
/// roles differ. The receiver decrypts with the client key and encrypts with
/// the server key; the sender does the opposite.
pub struct D2DKeys {
    pub auth_string: Vec<u8>,
    pub client_key: Vec<u8>,
    pub client_hmac_key: Vec<u8>,
    pub server_key: Vec<u8>,
    pub server_hmac_key: Vec<u8>,
}

/// Derive the D2D session keys from a completed UKEY2 exchange.
///
/// `derived_secret` is SHA-256 of the ECDH shared secret. `ukey_info` is the
/// client init frame followed by the server init frame, byte for byte as they
/// went over the wire.
///
/// Every label and salt here is fixed by the protocol: getting any of them
/// wrong yields keys that decrypt nothing, with no clue as to which step
/// drifted. The known-answer test in `hdl::tests` pins the whole ladder to a
/// real Pixel session for exactly that reason.
pub fn derive_d2d_keys(derived_secret: &[u8], ukey_info: &[u8]) -> Result<D2DKeys, anyhow::Error> {
    let auth_string = hkdf_extract_expand(b"UKEY2 v1 auth", derived_secret, ukey_info, 32)?;
    let next_secret = hkdf_extract_expand(b"UKEY2 v1 next", derived_secret, ukey_info, 32)?;

    let salt = hex::decode("82AA55A0D397F88346CA1CEE8D3909B95F13FA7DEB1D4AB38376B8256DA85510")
        .map_err(|e| anyhow!("Failed to decode salt_hex: {e}"))?;
    let d2d_client = hkdf_extract_expand(&salt, &next_secret, b"client", 32)?;
    let d2d_server = hkdf_extract_expand(&salt, &next_secret, b"server", 32)?;

    let key_salt = hex::decode("BF9D2A53C63616D75DB0A7165B91C1EF73E537F2427405FA23610A4BE657642E")
        .map_err(|e| anyhow!("Failed to decode key_salt_hex: {e}"))?;

    Ok(D2DKeys {
        auth_string,
        client_key: hkdf_extract_expand(&key_salt, &d2d_client, b"ENC:2", 32)?,
        client_hmac_key: hkdf_extract_expand(&key_salt, &d2d_client, b"SIG:1", 32)?,
        server_key: hkdf_extract_expand(&key_salt, &d2d_server, b"ENC:2", 32)?,
        server_hmac_key: hkdf_extract_expand(&key_salt, &d2d_server, b"SIG:1", 32)?,
    })
}

pub fn to_four_digit_string(bytes: &Vec<u8>) -> String {
    let k_hash_modulo = 9973;
    let k_hash_base_multiplier = 31;

    let mut hash = 0;
    let mut multiplier = 1;
    for &byte in bytes {
        let byte = byte as i8 as i32;
        hash = (hash + byte * multiplier) % k_hash_modulo;
        multiplier = (multiplier * k_hash_base_multiplier) % k_hash_modulo;
    }

    format!("{:04}", hash.abs())
}

pub fn gen_random(size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    rand::rng().fill_bytes(&mut data);

    data
}

pub fn get_download_dir() -> PathBuf {
    // A writer that panicked can't have left a half-written PathBuf behind, so
    // a poisoned lock still holds a usable value.
    let custom = CUSTOM_DOWNLOAD.read().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = custom.as_ref() {
        return dir.clone();
    }
    drop(custom);

    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(dd) = user_dirs.download_dir() {
            return dd.to_path_buf();
        }

        return user_dirs.home_dir().to_path_buf();
    }

    // No home directory at all (a service account, a broken profile). The temp
    // directory is always writable by us; the drive root, which this used to
    // be, usually isn't, and filling it with received files would be worse.
    warn!("no download or home directory; saving received files to the temp directory");
    std::env::temp_dir()
}

/// Turns a file name sent by a peer into one that is safe to create inside the
/// download directory.
///
/// The name comes straight off the wire. Pushed onto a `PathBuf` as-is, an
/// absolute name replaces the download directory and `..` climbs out of it,
/// so a nearby device could write anywhere the user can - a Startup-folder
/// script on Windows, `~/.config/autostart` on Linux. Only the last path
/// component survives here, with the characters and names Windows can't
/// create (or would read as an alternate data stream or a device) replaced.
/// The same rules apply on every OS so a transfer saves under the same name
/// everywhere.
pub fn sanitize_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();

    let mut clean: String = last
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    // Windows drops trailing dots and spaces, which would make "a.txt." and
    // "a.txt" the same file.
    let trimmed_len = clean.trim_end_matches(['.', ' ']).len();
    clean.truncate(trimmed_len);

    if clean.is_empty() {
        return "file".to_owned();
    }

    let stem = clean.split('.').next().unwrap_or_default();
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
    ) || (stem.len() == 4
        && (stem[..3].eq_ignore_ascii_case("COM") || stem[..3].eq_ignore_ascii_case("LPT"))
        && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        clean.insert(0, '_');
    }

    clean
}

/// Whether the app runs inside a Flatpak. Flatpak puts `/.flatpak-info` at the
/// root of every sandbox and sets `FLATPAK_ID` for the app; either is enough.
pub fn is_flatpak() -> bool {
    #[cfg(target_os = "linux")]
    return Path::new("/.flatpak-info").exists() || std::env::var_os("FLATPAK_ID").is_some();
    #[cfg(not(target_os = "linux"))]
    false
}

/// Gets `dir` ready for received files, creating it if it's missing. Only the
/// folder itself: a missing parent is more likely a drive that isn't connected.
pub fn prepare_download_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if is_flatpak() {
        check_outlives_sandbox(dir)?;
    }

    if dir.is_dir() {
        return Ok(());
    }
    match std::fs::create_dir(dir) {
        // Another transfer got there first.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        result => result,
    }
}

/// Fails if files in `dir` would be gone once the app quits. A Flatpak's root,
/// the home folder included, is a temporary filesystem; the folders it was
/// given access to are mounted over it, so they are on another device.
#[cfg(target_os = "linux")]
fn check_outlives_sandbox(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let existing = match dir.parent() {
        Some(parent) if !dir.exists() => parent,
        _ => dir,
    };
    if std::fs::metadata(existing)?.dev() == std::fs::metadata("/")?.dev() {
        return Err(std::io::Error::other(
            "the Flatpak has no access to it, so the files would be lost when the app quits",
        ));
    }
    Ok(())
}

/// Creates `name` in `dir` without touching anything already there, prefixing
/// `1_`, `2_`, ... until a free name is found. `create_new` makes the check
/// and the creation one step, so a file that appears while the user is
/// deciding, or a second file of the same name in this transfer, is never
/// truncated.
pub fn create_unique_file(dir: &Path, name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut candidate = dir.join(name);
    let mut counter = 0u32;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                counter += 1;
                candidate = dir.join(format!("{counter}_{name}"));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Tags a received file the way Windows tags a download: a `Zone.Identifier`
/// stream with zone 3 (Internet). Without it a received `.exe` or script runs
/// with no SmartScreen prompt and Office opens received documents outside
/// Protected View, as if they were the user's own. Best effort: a volume
/// without alternate data streams (FAT32, exFAT) just can't carry the tag.
#[cfg(target_os = "windows")]
pub fn mark_as_downloaded(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    if let Err(e) = std::fs::write(&stream, "[ZoneTransfer]\r\nZoneId=3\r\n") {
        warn!("Could not mark {path:?} as downloaded: {e}");
    }
}

pub fn is_not_self_ip(ip_address: &IpAddr) -> bool {
    if let Ok(if_addrs) = get_if_addrs() {
        for if_addr in if_addrs {
            if if_addr.ip() == *ip_address {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gen_and_parse_mdns_info() {
        let device_name = "a_device_name";
        let device_type = DeviceType::Laptop;

        let info = gen_mdns_endpoint_info(device_type.clone() as u8, device_name);
        let record = parse_endpoint_info(&info).unwrap();

        assert_eq!(record.device_name.as_deref(), Some(device_name));
        assert_eq!(record.device_type, device_type);
    }

    /// Renaming has to reach the advertised record, not just the global.
    ///
    /// Single test rather than several, because `CUSTOM_DEVICE_NAME` is process
    /// global and cargo runs tests in parallel; the other tests here pass names
    /// explicitly and never read it, so this one owns it for its duration.
    #[test]
    fn test_device_name_override_reaches_the_endpoint_record() {
        fn advertised_name() -> Option<String> {
            let info = gen_mdns_endpoint_info(DeviceType::Laptop as u8, &device_name());
            parse_endpoint_info(&info).unwrap().device_name
        }

        let hostname = ::hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| String::from("rquickshare"));

        // No override: we advertise the hostname.
        assert_eq!(
            advertised_name().as_deref(),
            Some(&*truncate_device_name(&hostname))
        );

        // With one: we advertise that instead.
        *CUSTOM_DEVICE_NAME.write().unwrap() = Some(String::from("Aaron's Desk"));
        assert_eq!(device_name(), "Aaron's Desk");
        assert_eq!(advertised_name().as_deref(), Some("Aaron's Desk"));

        // Clearing it falls back to the hostname again.
        *CUSTOM_DEVICE_NAME.write().unwrap() = None;
        assert_eq!(
            advertised_name().as_deref(),
            Some(&*truncate_device_name(&hostname))
        );
    }

    #[test]
    fn test_truncate_device_name_leaves_short_names_alone() {
        assert_eq!(truncate_device_name("Aaron's Laptop"), "Aaron's Laptop");
        assert_eq!(truncate_device_name(""), "");
    }

    #[test]
    fn test_truncate_device_name_clamps_to_the_length_byte() {
        let long = "a".repeat(MAX_DEVICE_NAME_LEN + 50);
        let got = truncate_device_name(&long);

        assert_eq!(got.len(), MAX_DEVICE_NAME_LEN);
        // The record prefixes the name with a single byte, so the clamped
        // length has to survive the cast that writes it.
        assert_eq!(got.len() as u8 as usize, MAX_DEVICE_NAME_LEN);
    }

    #[test]
    fn test_truncate_device_name_cuts_on_a_char_boundary() {
        // Each 'é' is two bytes, so a naive cut at 255 would split the 128th
        // one and leave invalid UTF-8.
        let long = "é".repeat(200);
        let got = truncate_device_name(&long);

        assert!(got.len() <= MAX_DEVICE_NAME_LEN);
        assert!(got.chars().all(|c| c == 'é'));
        // 255 is odd, so the last whole char has to land at 254.
        assert_eq!(got.len(), MAX_DEVICE_NAME_LEN - 1);
    }

    /// An over-long name must not wrap the length byte and desync the record.
    #[test]
    fn test_endpoint_info_survives_an_over_long_name() {
        let long = "n".repeat(MAX_DEVICE_NAME_LEN + 10);
        let info = gen_mdns_endpoint_info(DeviceType::Laptop as u8, &long);
        let record = parse_endpoint_info(&info).unwrap();

        assert_eq!(
            record.device_name.as_deref(),
            Some(&*"n".repeat(MAX_DEVICE_NAME_LEN))
        );
    }

    #[test]
    fn test_parse_visible_endpoint_has_name_and_no_tlvs() {
        let info = gen_mdns_endpoint_info(DeviceType::Laptop as u8, "a_device_name");
        let record = parse_endpoint_info(&info).unwrap();

        assert!(!record.hidden);
        assert_eq!(record.device_name.as_deref(), Some("a_device_name"));
        assert_eq!(record.device_type, DeviceType::Laptop);
        assert!(record.tlvs.is_empty());
    }

    /// Real capture: a hidden Pixel 10 advertising QR data after scanning our
    /// code. 63 bytes = 1 flag + 16 identity + TLV(type 1, len 44).
    #[test]
    fn test_parse_hidden_endpoint_with_qr_tlv() {
        let bytes = hex::decode(
            "3288608fe48bf1d142fee5c7e4225c5974012cc95cc656ef7d2ceef9c9025cf1e4\
             7c1d28ec4e31ad31b4e977413ab8d1720ddff6a36e670fdf2e56f16028fb",
        )
        .unwrap();
        let record = parse_endpoint_info_bytes(&bytes).unwrap();

        // Hidden peers publish no plaintext name...
        assert!(record.hidden);
        assert_eq!(record.device_name, None);
        assert_eq!(record.device_type, DeviceType::Phone);

        // ...but do carry the QR TLV: 12-byte IV + 16-byte ciphertext + 16-byte tag.
        let qr = record.tlv(TLV_TYPE_QR_CODE).expect("QR TLV present");
        assert_eq!(qr.len(), 44);
    }

    /// Real capture: a hidden peer with no QR data (a nearby phone that never
    /// saw our code). Must parse, and must not invent a TLV.
    #[test]
    fn test_parse_hidden_endpoint_without_tlvs() {
        let bytes = hex::decode("328900d62e98303608c6f2654f36e9b2b5").unwrap();
        let record = parse_endpoint_info_bytes(&bytes).unwrap();

        assert!(record.hidden);
        assert_eq!(record.device_name, None);
        assert!(record.tlvs.is_empty());
        assert_eq!(record.tlv(TLV_TYPE_QR_CODE), None);
    }

    #[test]
    fn test_truncated_tlv_is_ignored_not_fatal() {
        // Flag + 16 identity + a TLV claiming 200 bytes but carrying 2.
        let mut bytes = vec![0x32];
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&[TLV_TYPE_QR_CODE, 200, 0xaa, 0xbb]);

        let record = parse_endpoint_info_bytes(&bytes).unwrap();
        assert!(record.tlvs.is_empty());
    }

    #[test]
    fn test_too_short_endpoint_info_errors() {
        assert!(parse_endpoint_info_bytes(&[0x32, 0x00]).is_err());
    }

    #[test]
    fn test_device_type_from_raw_value() {
        assert_eq!(DeviceType::from_raw_value(0), DeviceType::Unknown);
        assert_eq!(DeviceType::from_raw_value(1), DeviceType::Phone);
        assert_eq!(DeviceType::from_raw_value(2), DeviceType::Tablet);
        assert_eq!(DeviceType::from_raw_value(3), DeviceType::Laptop);

        // The field is 3 bits wide, so a peer can hand us 4..=7. Those must
        // degrade to Unknown rather than panic.
        for v in 4..=7 {
            assert_eq!(DeviceType::from_raw_value(v), DeviceType::Unknown);
        }
    }

    #[test]
    fn test_remote_device_info_serialize_round_trips() {
        let rdi = RemoteDeviceInfo {
            name: "Aaron's PC".to_owned(),
            device_type: DeviceType::Laptop,
        };

        let record = parse_endpoint_info_bytes(&rdi.serialize()).unwrap();
        assert!(!record.hidden);
        assert_eq!(record.device_name.as_deref(), Some("Aaron's PC"));
        assert_eq!(record.device_type, DeviceType::Laptop);
    }

    #[test]
    fn test_serialize_truncates_overlong_name() {
        let rdi = RemoteDeviceInfo {
            name: "a".repeat(300),
            device_type: DeviceType::Phone,
        };

        // The name length is a single byte, so it cannot exceed 255.
        let bytes = rdi.serialize();
        assert_eq!(bytes[17], 255);

        let record = parse_endpoint_info_bytes(&bytes).unwrap();
        assert_eq!(record.device_name.unwrap().len(), 255);
    }

    #[test]
    fn test_gen_mdns_name_layout() {
        let raw = URL_SAFE_NO_PAD
            .decode(gen_mdns_name([0x41, 0x42, 0x43, 0x44]))
            .unwrap();

        assert_eq!(raw.len(), 10);
        assert_eq!(raw[0], 0x23); // PCP
        assert_eq!(&raw[1..5], &[0x41, 0x42, 0x43, 0x44]); // endpoint id
        assert_eq!(&raw[5..8], &[0xFC, 0x9F, 0x5E]); // Quick Share service id
        assert_eq!(&raw[8..], &[0x00, 0x00]);
    }

    #[test]
    fn test_gen_ecdsa_keypair_is_consistent_and_unique() {
        let (secret, public) = gen_ecdsa_keypair();
        assert_eq!(secret.public_key(), public);

        let (other, _) = gen_ecdsa_keypair();
        assert_ne!(secret.to_bytes(), other.to_bytes());
    }

    // `encode_point` follows Java BigInteger semantics: it encodes a *value*,
    // not a fixed-width coordinate.

    #[test]
    fn test_encode_point_prefixes_zero_when_high_bit_set() {
        // 0xff alone would read as -1, so a leading zero keeps it positive.
        assert_eq!(
            encode_point(Bytes::from_static(&[0xff])).unwrap(),
            vec![0x00, 0xff]
        );
    }

    #[test]
    fn test_encode_point_leaves_positive_value_alone() {
        assert_eq!(
            encode_point(Bytes::from_static(&[0x7f])).unwrap(),
            vec![0x7f]
        );
    }

    #[test]
    fn test_encode_point_strips_leading_zeros() {
        assert_eq!(
            encode_point(Bytes::from_static(&[0x00, 0x00, 0x01])).unwrap(),
            vec![0x01]
        );
    }

    #[test]
    fn test_encode_point_zero() {
        assert_eq!(
            encode_point(Bytes::from_static(&[0x00])).unwrap(),
            vec![0x00]
        );
    }

    /// RFC 5869 A.1 (SHA-256, basic case). A real known-answer test: it pins
    /// our HKDF wiring to the RFC rather than to itself, so a bad crate upgrade
    /// fails here instead of on the phone.
    #[test]
    fn test_hkdf_matches_rfc5869_test_case_1() {
        let ikm = hex::decode("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b").unwrap();
        let salt = hex::decode("000102030405060708090a0b0c").unwrap();
        let info = hex::decode("f0f1f2f3f4f5f6f7f8f9").unwrap();

        let okm = hkdf_extract_expand(&salt, &ikm, &info, 42).unwrap();
        assert_eq!(
            hex::encode(okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf\
             34007208d5b887185865"
        );
    }

    /// RFC 5869 A.3 (SHA-256, empty salt and info).
    #[test]
    fn test_hkdf_matches_rfc5869_test_case_3() {
        let ikm = hex::decode("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b").unwrap();

        let okm = hkdf_extract_expand(&[], &ikm, &[], 42).unwrap();
        assert_eq!(
            hex::encode(okm),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d\
             9d201395faa4b61a96c8"
        );
    }

    #[test]
    fn test_hkdf_rejects_output_longer_than_255_hashes() {
        // HKDF-SHA256 can emit at most 255 * HashLen bytes.
        assert!(hkdf_extract_expand(b"salt", b"ikm", b"info", 255 * 32).is_ok());
        assert!(hkdf_extract_expand(b"salt", b"ikm", b"info", 255 * 32 + 1).is_err());
    }

    #[test]
    fn test_to_four_digit_string_known_values() {
        assert_eq!(to_four_digit_string(&vec![]), "0000");
        assert_eq!(to_four_digit_string(&vec![0, 0, 0, 0]), "0000");
        assert_eq!(to_four_digit_string(&vec![1]), "0001");

        // 1*1 + 1*31 = 32
        assert_eq!(to_four_digit_string(&vec![1, 1]), "0032");

        // Bytes are read as *signed*: 0xff is -1, and the result is abs()'d.
        assert_eq!(to_four_digit_string(&vec![0xff]), "0001");
    }

    #[test]
    fn test_gen_random_length_and_distinctness() {
        assert_eq!(gen_random(0).len(), 0);
        assert_eq!(gen_random(32).len(), 32);
        assert_ne!(gen_random(32), gen_random(32));
    }

    #[test]
    fn test_is_not_self_ip_for_documentation_address() {
        // TEST-NET-3: reserved for documentation, never on a real interface.
        assert!(is_not_self_ip(&"203.0.113.1".parse().unwrap()));
    }

    #[test]
    fn sanitize_file_name_keeps_only_the_last_component() {
        assert_eq!(sanitize_file_name("photo.jpg"), "photo.jpg");
        assert_eq!(
            sanitize_file_name("../../.config/autostart/x.desktop"),
            "x.desktop"
        );
        assert_eq!(
            sanitize_file_name(r"..\..\AppData\Roaming\Microsoft\x.bat"),
            "x.bat"
        );
        assert_eq!(sanitize_file_name(r"C:\Windows\evil.dll"), "evil.dll");
        assert_eq!(sanitize_file_name("/etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name(".."), "file");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name("dir/"), "file");
    }

    #[test]
    fn sanitize_file_name_replaces_what_windows_cannot_create() {
        assert_eq!(sanitize_file_name("a:stream"), "a_stream");
        assert_eq!(sanitize_file_name("what?.txt"), "what_.txt");
        assert_eq!(sanitize_file_name("tab\there"), "tab_here");
        assert_eq!(sanitize_file_name("trailing.txt. "), "trailing.txt");
        assert_eq!(sanitize_file_name("CON"), "_CON");
        assert_eq!(sanitize_file_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_file_name("COM1.log"), "_COM1.log");
        assert_eq!(sanitize_file_name("COMPUTER.txt"), "COMPUTER.txt");
        assert_eq!(sanitize_file_name("résumé.pdf"), "résumé.pdf");
    }

    #[test]
    fn create_unique_file_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("rqs-unique-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let (first, _) = create_unique_file(&dir, "same.txt").unwrap();
        std::fs::write(&first, b"keep me").unwrap();
        let (second, _) = create_unique_file(&dir, "same.txt").unwrap();
        let (third, _) = create_unique_file(&dir, "same.txt").unwrap();

        assert_eq!(first.file_name().unwrap(), "same.txt");
        assert_eq!(second.file_name().unwrap(), "1_same.txt");
        assert_eq!(third.file_name().unwrap(), "2_same.txt");
        assert_eq!(std::fs::read(&first).unwrap(), b"keep me");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_download_folder_itself_is_created() {
        let base = std::env::temp_dir().join(format!("rqs-prepare-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();

        let dir = base.join("QuickShare");
        prepare_download_dir(&dir).unwrap();
        assert!(dir.is_dir());
        prepare_download_dir(&dir).unwrap();

        assert!(prepare_download_dir(&base.join("drive").join("QuickShare")).is_err());
        assert!(!base.join("drive").exists());

        let file = base.join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(prepare_download_dir(&file).is_err());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_folder_on_the_sandboxs_own_filesystem_is_refused() {
        assert!(check_outlives_sandbox(Path::new("/")).is_err());
        assert!(check_outlives_sandbox(Path::new("/rqs-missing")).is_err());
        // Always a mount of its own.
        assert!(check_outlives_sandbox(Path::new("/proc")).is_ok());
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn mark_as_downloaded_writes_the_internet_zone() {
        let dir = std::env::temp_dir().join(format!("rqs-motw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, _) = create_unique_file(&dir, "received.exe").unwrap();

        mark_as_downloaded(&path);

        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let tag = std::fs::read_to_string(&stream).unwrap();
        assert!(tag.contains("ZoneId=3"), "{tag:?}");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
