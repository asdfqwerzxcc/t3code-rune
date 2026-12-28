//! HelmR LAN direct device pairing, Goat2-style.
//!
//! Pairing uses a one-time six-digit code shown by the accepting host while a bounded LAN TCP
//! listener is open. Both devices authenticate the code over an ephemeral P-256 ECDH handshake;
//! after mutual approval and a matching SAS both persist a paired record. A separate authenticated
//! session endpoint (only reachable by already-paired identity keys) exchanges encrypted real OS
//! telemetry and supports reconnect/unpair. Pairing codes, proofs, keys and SAS are never logged.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, ECDH_P256};
use ring::digest;
use ring::hkdf::{self, KeyType};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{self, EcdsaKeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::remote_status;

const PROTOCOL_VERSION: u8 = 1;
const MAX_PLAIN_FRAME: usize = 8 * 1024;
const MAX_ENC_FRAME: usize = 12 * 1024;
const MAX_PLAINTEXT: usize = 4 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_TIMEOUT: Duration = Duration::from_millis(150);

const DEFAULT_TTL_SECS: u64 = 120;
const MIN_TTL_SECS: u64 = 2;
const MAX_TTL_SECS: u64 = 300;
const DEFAULT_DISCOVERY_PORT: u16 = 47821;
const MAX_ATTEMPTS: u32 = 5;
const LOCKOUT_MS: u64 = 30_000;
const MAX_PAIR_WORKERS: usize = 4;
const RECONNECT_GRACE_MS: u64 = 5_000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

const IDENTITY_FILE: &str = "device-identity.json";
const PAIRED_FILE: &str = "paired-devices.json";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if out.chars().count() >= max_chars {
            break;
        }
        out.push(ch);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

fn hex_decode(value: &str) -> Result<Vec<u8>, String> {
    if value.len() % 2 != 0 || value.len() > MAX_ENC_FRAME * 2 {
        return Err("invalid hex length".into());
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = nibble(pair[0]).ok_or("non-hex character")?;
        let lo = nibble(pair[1]).ok_or("non-hex character")?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

fn random_bytes(rng: &SystemRandom, len: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; len];
    rng.fill(&mut out).map_err(|_| "secure random failed".to_string())?;
    Ok(out)
}

fn random_hex(len: usize) -> Result<String, String> {
    let rng = SystemRandom::new();
    Ok(hex_encode(&random_bytes(&rng, len)?))
}

fn random_code(rng: &SystemRandom) -> Result<String, String> {
    let bytes = random_bytes(rng, 4)?;
    let num = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    Ok(format!("{num:06}"))
}

fn is_lan_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local()
}

fn parse_lan_ipv4(ip: IpAddr) -> Result<Ipv4Addr, String> {
    match ip {
        IpAddr::V4(v4) if is_lan_ipv4(v4) => Ok(v4),
        _ => {
            Err("HelmR LAN pairing only accepts private, link-local or loopback IPv4 addresses"
                .into())
        }
    }
}

/// The LAN IPv4 used for this host's listeners. Never returns 0.0.0.0 or a public address.
fn best_lan_ipv4() -> Ipv4Addr {
    if let Ok(raw) = std::env::var("HELMR_PAIR_BIND_IP")
        && let Ok(ip) = raw.trim().parse::<Ipv4Addr>()
        && is_lan_ipv4(ip)
    {
        return ip;
    }
    if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && socket.connect("192.0.2.1:9").is_ok()
        && let Ok(local) = socket.local_addr()
        && let Ok(ip) = parse_lan_ipv4(local.ip())
    {
        return ip;
    }
    Ipv4Addr::LOCALHOST
}

fn discovery_port() -> u16 {
    std::env::var("HELMR_PAIR_DISCOVERY_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(DEFAULT_DISCOVERY_PORT)
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = digest::digest(&digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&key, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

struct OkmLen(usize);
impl KeyType for OkmLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf32(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<[u8; 32], String> {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt);
    let prk = salt.extract(ikm);
    let info = [info];
    let okm = prk.expand(&info, OkmLen(32)).map_err(|_| "HKDF expand failed".to_string())?;
    let mut out = [0u8; 32];
    okm.fill(&mut out).map_err(|_| "HKDF fill failed".to_string())?;
    Ok(out)
}

fn fingerprint_bytes(bytes: &[u8]) -> [u8; 16] {
    let digest = sha256(bytes);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn format_fingerprint(bytes: &[u8; 16]) -> String {
    let hex = hex_encode(bytes).to_ascii_uppercase();
    hex.as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(" ")
}

fn fingerprint_pubkey(pubkey_hex: &str) -> Result<String, String> {
    let bytes = hex_decode(pubkey_hex)?;
    Ok(format_fingerprint(&fingerprint_bytes(&bytes)))
}

fn ephemeral_public(key: &agreement::EphemeralPrivateKey) -> Result<Vec<u8>, String> {
    key.compute_public_key()
        .map(|key| key.as_ref().to_vec())
        .map_err(|_| "ECDH public key failed".into())
}

fn ecdh_shared(
    private: agreement::EphemeralPrivateKey,
    peer_public: &[u8],
) -> Result<[u8; 32], String> {
    let peer = agreement::UnparsedPublicKey::new(&ECDH_P256, peer_public);
    agreement::agree_ephemeral(private, &peer, |secret| {
        if secret.len() != 32 {
            return Err("unexpected ECDH secret length".to_string());
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(secret);
        Ok(out)
    })
    .map_err(|_| "ECDH agreement failed".to_string())?
}

fn generate_identity_keypair() -> Result<(Vec<u8>, Vec<u8>), String> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| "identity key generation failed".to_string())?;
    let key =
        EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
            .map_err(|_| "identity key parse failed".to_string())?;
    Ok((pkcs8.as_ref().to_vec(), key.public_key().as_ref().to_vec()))
}

fn sign_bytes(key: &EcdsaKeyPair, message: &[u8]) -> Result<Vec<u8>, String> {
    let rng = SystemRandom::new();
    key.sign(&rng, message).map(|sig| sig.as_ref().to_vec()).map_err(|_| "signature failed".into())
}

fn verify_bytes(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let key = UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, public_key);
    key.verify(message, signature).is_ok()
}

fn sign_message(key: &EcdsaKeyPair, domain: &str, fields: &[&str]) -> Result<String, String> {
    let mut data = Vec::new();
    data.extend_from_slice(domain.as_bytes());
    for field in fields {
        data.push(0);
        data.extend_from_slice(field.as_bytes());
    }
    Ok(hex_encode(&sign_bytes(key, &data)?))
}

fn verify_signed_message(
    public_key: &[u8],
    domain: &str,
    fields: &[&str],
    signature_hex: &str,
) -> bool {
    let Ok(signature) = hex_decode(signature_hex) else { return false };
    let mut data = Vec::new();
    data.extend_from_slice(domain.as_bytes());
    for field in fields {
        data.push(0);
        data.extend_from_slice(field.as_bytes());
    }
    verify_bytes(public_key, &data, &signature)
}

// ---------------------------------------------------------------------------------------------
// Identity

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    id: String,
    name: String,
    private_key_pkcs8: String,
    public_key: String,
    fingerprint: String,
    #[serde(default)]
    session_port: Option<u16>,
    created_at: u64,
}

struct Identity {
    id: String,
    name: String,
    public_key_hex: String,
    fingerprint: String,
    pkcs8_hex: String,
    key_pair: EcdsaKeyPair,
    session_port: Mutex<Option<u16>>,
    created_at: u64,
}

impl Identity {
    fn stored(&self) -> StoredIdentity {
        StoredIdentity {
            id: self.id.clone(),
            name: self.name.clone(),
            private_key_pkcs8: self.pkcs8_hex.clone(),
            public_key: self.public_key_hex.clone(),
            fingerprint: self.fingerprint.clone(),
            session_port: *self.session_port.lock().unwrap_or_else(|p| p.into_inner()),
            created_at: self.created_at,
        }
    }
}

fn near_text(value: Option<&Value>, key: &str, max_chars: usize) -> Option<String> {
    let text = value?.get(key)?.as_str()?;
    let text = sanitize(text, max_chars);
    (!text.is_empty()).then_some(text)
}

fn load_or_create_identity(state_dir: &Path) -> Result<Identity, String> {
    crate::secure_fs::secure_dir(state_dir)
        .map_err(|error| format!("cannot create state dir: {error}"))?;
    let path = state_dir.join(IDENTITY_FILE);
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(stored) = serde_json::from_slice::<StoredIdentity>(&bytes)
        && let Ok(pkcs8) = hex_decode(&stored.private_key_pkcs8)
        && let Ok(key_pair) = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &pkcs8,
            &SystemRandom::new(),
        )
    {
        let public_key = key_pair.public_key().as_ref().to_vec();
        if hex_encode(&public_key) == stored.public_key {
            let fp = format_fingerprint(&fingerprint_bytes(&public_key));
            let name = sanitize(&stored.name, 64);
            let name = if name.is_empty() { "HelmR device".to_string() } else { name };
            return Ok(Identity {
                id: sanitize(&stored.id, 80),
                name,
                public_key_hex: stored.public_key,
                fingerprint: fp,
                pkcs8_hex: stored.private_key_pkcs8,
                key_pair,
                session_port: Mutex::new(stored.session_port),
                created_at: stored.created_at,
            });
        }
    }
    let (pkcs8, public_key) = generate_identity_keypair()?;
    let pkcs8_hex = hex_encode(&pkcs8);
    let key_pair = EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        &pkcs8,
        &SystemRandom::new(),
    )
    .map_err(|_| "identity key parse failed".to_string())?;
    let public_key_hex = hex_encode(&public_key);
    let fingerprint = format_fingerprint(&fingerprint_bytes(&public_key));
    let id = format!("dev-{}", random_hex(16)?);
    let name = std::env::var("HELMR_DEVICE_NAME")
        .ok()
        .map(|value| sanitize(&value, 64))
        .filter(|value| !value.is_empty())
        .or_else(|| {
            remote_status::local_device().and_then(|local| near_text(Some(&local), "name", 64))
        })
        .unwrap_or_else(|| {
            let name = std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "HelmR device".into());
            let name = sanitize(&name, 64);
            if name.is_empty() { "HelmR device".into() } else { name }
        });
    let identity = Identity {
        id,
        name,
        public_key_hex,
        fingerprint,
        pkcs8_hex,
        key_pair,
        session_port: Mutex::new(None),
        created_at: now_ms(),
    };
    persist_identity(state_dir, &identity)?;
    eprintln!(
        "helmr-host: created local device identity id={} name={} fingerprint={}",
        identity.id, identity.name, identity.fingerprint
    );
    Ok(identity)
}

fn persist_identity(state_dir: &Path, identity: &Identity) -> Result<(), String> {
    let path = state_dir.join(IDENTITY_FILE);
    let tmp = state_dir.join(format!("{IDENTITY_FILE}.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&identity.stored()).map_err(|e| e.to_string())?;
    crate::secure_fs::write_private(&tmp, &bytes)
        .map_err(|e| format!("cannot write identity: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace identity: {e}"))
}

// ---------------------------------------------------------------------------------------------
// Wire framing and encryption

struct Conn {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    pending: Vec<u8>,
}

enum FrameEvent {
    Frame(Vec<u8>),
    Timeout,
    Closed,
}

impl Conn {
    fn new(stream: TcpStream) -> Result<Self, String> {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(POLL_TIMEOUT));
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let reader =
            BufReader::new(stream.try_clone().map_err(|e| format!("stream clone failed: {e}"))?);
        Ok(Self { reader, writer: stream, pending: Vec::new() })
    }

    fn write_json(&mut self, value: &Value) -> Result<(), String> {
        let mut bytes =
            serde_json::to_vec(value).map_err(|e| format!("invalid outbound frame: {e}"))?;
        if bytes.len() > MAX_PLAIN_FRAME {
            return Err("outbound frame exceeded the size cap".into());
        }
        bytes.push(b'\n');
        self.writer.write_all(&bytes).map_err(|e| format!("connection write failed: {e}"))?;
        self.writer.flush().map_err(|e| format!("connection flush failed: {e}"))
    }

    fn read_frame(&mut self, cap: usize, deadline: Instant) -> Result<FrameEvent, String> {
        loop {
            if let Some(pos) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line = self.pending[..pos].to_vec();
                self.pending.drain(..=pos);
                if line.len() > cap {
                    return Err("frame exceeded the size cap".into());
                }
                return Ok(FrameEvent::Frame(line));
            }
            if self.pending.len() > cap {
                return Err("frame exceeded the size cap".into());
            }
            match self.reader.fill_buf() {
                Ok([]) => return Ok(FrameEvent::Closed),
                Ok(chunk) => {
                    let len = chunk.len();
                    self.pending.extend_from_slice(chunk);
                    self.reader.consume(len);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Ok(FrameEvent::Timeout);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(format!("connection read failed: {error}")),
            }
        }
    }

    fn read_json(&mut self, cap: usize, deadline: Instant) -> Result<Value, String> {
        match self.read_frame(cap, deadline)? {
            FrameEvent::Frame(line) => {
                serde_json::from_slice(&line).map_err(|_| "invalid JSON frame".into())
            }
            FrameEvent::Timeout => Err("connection timed out".into()),
            FrameEvent::Closed => Err("connection closed".into()),
        }
    }
}

struct SessionCipher {
    send_key: LessSafeKey,
    recv_key: LessSafeKey,
    send_seq: u64,
    recv_seq: u64,
    send_dir: &'static str,
    recv_dir: &'static str,
}

fn aead_nonce(seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn aad_text(dir: &str, seq: u64) -> String {
    format!("helmr-lan-v1|{dir}|{seq}")
}

impl SessionCipher {
    fn new(
        send_key: [u8; 32],
        recv_key: [u8; 32],
        send_dir: &'static str,
        recv_dir: &'static str,
    ) -> Result<Self, String> {
        let send_key = UnboundKey::new(&aead::AES_256_GCM, &send_key)
            .map(LessSafeKey::new)
            .map_err(|_| "session key setup failed".to_string())?;
        let recv_key = UnboundKey::new(&aead::AES_256_GCM, &recv_key)
            .map(LessSafeKey::new)
            .map_err(|_| "session key setup failed".to_string())?;
        Ok(Self { send_key, recv_key, send_seq: 1, recv_seq: 1, send_dir, recv_dir })
    }

    fn seal_payload(&mut self, payload: &Value) -> Result<Value, String> {
        let mut plain =
            serde_json::to_vec(payload).map_err(|e| format!("plaintext encode failed: {e}"))?;
        if plain.len() > MAX_PLAINTEXT {
            return Err("encrypted payload exceeded the size cap".into());
        }
        let seq = self.send_seq;
        let nonce = Nonce::assume_unique_for_key(aead_nonce(seq));
        let aad = aad_text(self.send_dir, seq);
        self.send_key
            .seal_in_place_append_tag(nonce, Aad::from(aad.as_bytes()), &mut plain)
            .map_err(|_| "encryption failed".to_string())?;
        self.send_seq = seq.wrapping_add(1);
        Ok(json!({ "t": "enc", "seq": seq, "data": hex_encode(&plain) }))
    }

    fn open_payload(&mut self, frame: &Value) -> Result<Value, String> {
        if frame.get("t").and_then(Value::as_str) != Some("enc") {
            return Err("unexpected encrypted frame".into());
        }
        let seq = frame.get("seq").and_then(Value::as_u64).ok_or("missing encrypted sequence")?;
        if seq != self.recv_seq {
            return Err("encrypted frame replayed or out of order".into());
        }
        let data_hex = frame.get("data").and_then(Value::as_str).ok_or("missing encrypted data")?;
        let mut data = hex_decode(data_hex)?;
        if data.len() > MAX_PLAINTEXT + 16 || data.len() < 16 {
            return Err("encrypted frame size invalid".into());
        }
        let nonce = Nonce::assume_unique_for_key(aead_nonce(seq));
        let aad = aad_text(self.recv_dir, seq);
        let plain = self
            .recv_key
            .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut data)
            .map_err(|_| "encrypted frame failed authentication".to_string())?;
        self.recv_seq = seq.wrapping_add(1);
        serde_json::from_slice(plain).map_err(|_| "encrypted JSON invalid".into())
    }

    fn send(&mut self, conn: &mut Conn, payload: &Value) -> Result<(), String> {
        let frame = self.seal_payload(payload)?;
        conn.write_json(&frame)
    }

    fn receive(&mut self, frame: &Value) -> Result<Value, String> {
        self.open_payload(frame)
    }
}

// ---------------------------------------------------------------------------------------------
// Pairing transcript

#[derive(Serialize)]
struct PairTranscript<'a> {
    v: u8,
    requester_id: &'a str,
    requester_name: &'a str,
    requester_public_key: &'a str,
    requester_ephemeral: &'a str,
    requester_nonce: &'a str,
    requester_session_port: u16,
    acceptor_id: &'a str,
    acceptor_name: &'a str,
    acceptor_public_key: &'a str,
    acceptor_ephemeral: &'a str,
    acceptor_nonce: &'a str,
    acceptor_session_port: u16,
}

struct PairKeys {
    requester_proof: [u8; 32],
    acceptor_proof: [u8; 32],
    sas: String,
    requester_cipher: SessionCipher,
    acceptor_cipher: SessionCipher,
}

fn derive_pair_keys(
    shared: [u8; 32],
    transcript_json: &[u8],
    code: &str,
) -> Result<PairKeys, String> {
    let transcript = sha256(transcript_json);
    let salt_input = [b"helmr-lan-pair-salt-v1".as_slice(), &transcript].concat();
    let salt = sha256(&salt_input);
    let code_key = hkdf32(&shared, &salt, b"helmr-lan-pair-code-v1")?;
    let requester_proof = hmac_sha256(
        &code_key,
        &[b"requester".as_slice(), transcript.as_slice(), code.as_bytes()].concat(),
    );
    let acceptor_proof = hmac_sha256(
        &code_key,
        &[b"acceptor".as_slice(), transcript.as_slice(), code.as_bytes()].concat(),
    );
    let sas_raw = hkdf32(&shared, &salt, b"helmr-lan-pair-sas-v1")?;
    let sas_num = u32::from_be_bytes([sas_raw[0], sas_raw[1], sas_raw[2], sas_raw[3]]) % 1_000_000;
    let sas = format!("{sas_num:06}");
    let req_key = hkdf32(&shared, &salt, b"helmr-lan-pair-key-requester-v1")?;
    let acc_key = hkdf32(&shared, &salt, b"helmr-lan-pair-key-acceptor-v1")?;
    Ok(PairKeys {
        requester_proof,
        acceptor_proof,
        sas,
        requester_cipher: SessionCipher::new(req_key, acc_key, "requester", "acceptor")?,
        acceptor_cipher: SessionCipher::new(acc_key, req_key, "acceptor", "requester")?,
    })
}

// ---------------------------------------------------------------------------------------------
// Paired store and service state

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairedRecord {
    id: String,
    name: String,
    public_key: String,
    fingerprint: String,
    address: String,
    paired_at: u64,
    #[serde(default)]
    last_seen: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingPeer {
    id: String,
    name: String,
    fingerprint: String,
    address: String,
    sas: String,
}

struct AcceptWindow {
    generation: u64,
    ttl_secs: u64,
    code: String,
    lan_ip: Ipv4Addr,
    tcp_addr: SocketAddr,
    expires_at: u64,
    status: String,
    peer: Option<PendingPeer>,
    approved: bool,
    rejected: bool,
    error: Option<String>,
    discovery_error: Option<String>,
    cancel: Arc<AtomicBool>,
    close: Arc<AtomicBool>,
}

struct RequesterState {
    generation: u64,
    address: String,
    status: String,
    peer: Option<PendingPeer>,
    approved: bool,
    rejected: bool,
    cancelled: bool,
    error: Option<String>,
    expires_at: u64,
}

struct AttemptCounter {
    failures: u32,
    blocked_until: u64,
}

enum SessionCmd {
    Ping,
    Unpair,
    Close,
    SendMessage { message_id: String, text: String },
    SendReply { inbound_id: String, message_id: String, text: String },
}

pub type SessionMessageHandler = Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

struct SessionControl {
    id: u64,
    tx: mpsc::Sender<SessionCmd>,
}

struct DeviceRuntime {
    session: Option<SessionControl>,
    had_session: bool,
    last_disconnect_at: Option<u64>,
    attempting: bool,
    last_attempt_at: Option<u64>,
    telemetry: Option<Value>,
    os_name: Option<String>,
    version: Option<String>,
    latency_ms: Option<u64>,
    error: Option<String>,
}

impl Default for DeviceRuntime {
    fn default() -> Self {
        Self {
            session: None,
            had_session: false,
            last_disconnect_at: None,
            attempting: false,
            last_attempt_at: None,
            telemetry: None,
            os_name: None,
            version: None,
            latency_ms: None,
            error: None,
        }
    }
}

struct ListenerControl {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct State {
    devices: Vec<PairedRecord>,
    runtime: HashMap<String, DeviceRuntime>,
    accept: Option<AcceptWindow>,
    requester: Option<RequesterState>,
    attempts: HashMap<IpAddr, AttemptCounter>,
    next_accept_gen: u64,
    next_requester_gen: u64,
    next_session_id: u64,
}

struct Inner {
    state_dir: PathBuf,
    bind_ip: Option<Ipv4Addr>,
    identity: Identity,
    state: Mutex<State>,
    listener: Mutex<Option<ListenerControl>>,
    stop: AtomicBool,
    supervisor_started: AtomicBool,
    message_handler: Mutex<Option<SessionMessageHandler>>,
}

pub struct DevicePairing {
    inner: Arc<Inner>,
}

impl Inner {
    fn bind_ip(&self) -> Ipv4Addr {
        self.bind_ip.unwrap_or_else(best_lan_ipv4)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn persist_devices_locked(&self, state: &State) {
        let path = self.state_dir.join(PAIRED_FILE);
        let tmp = self.state_dir.join(format!("{PAIRED_FILE}.tmp-{}", std::process::id()));
        match serde_json::to_vec_pretty(&state.devices) {
            Ok(bytes) => {
                if let Err(error) = crate::secure_fs::write_private(&tmp, &bytes) {
                    eprintln!("helmr-host: cannot write paired devices: {error}");
                    return;
                }
                if let Err(error) = std::fs::rename(&tmp, &path) {
                    eprintln!("helmr-host: cannot replace paired devices: {error}");
                }
            }
            Err(error) => eprintln!("helmr-host: cannot encode paired devices: {error}"),
        }
    }

    fn is_blocked_locked(
        attempts: &mut HashMap<IpAddr, AttemptCounter>,
        ip: IpAddr,
        now: u64,
    ) -> bool {
        if let Some(entry) = attempts.get(&ip) {
            if entry.blocked_until > now {
                return true;
            }
            if entry.blocked_until != 0 && entry.blocked_until <= now {
                attempts.remove(&ip);
            }
        }
        false
    }

    fn record_failure_locked(
        attempts: &mut HashMap<IpAddr, AttemptCounter>,
        ip: IpAddr,
        now: u64,
    ) -> bool {
        let entry = attempts.entry(ip).or_insert(AttemptCounter { failures: 0, blocked_until: 0 });
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_ATTEMPTS {
            entry.failures = 0;
            entry.blocked_until = now.saturating_add(LOCKOUT_MS);
            true
        } else {
            false
        }
    }

    fn clear_attempts_locked(attempts: &mut HashMap<IpAddr, AttemptCounter>, ip: IpAddr) {
        attempts.remove(&ip);
    }

    fn session_port_ensure(self: &Arc<Self>) -> Result<u16, String> {
        if let Some(control) = self.listener.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            return Ok(control.addr.port());
        }
        let bind_ip = self.bind_ip();
        let env_port = std::env::var("HELMR_DEVICE_SESSION_PORT")
            .ok()
            .and_then(|value| value.trim().parse::<u16>().ok())
            .filter(|port| *port > 0);
        let saved_port = *self.identity.session_port.lock().unwrap_or_else(|p| p.into_inner());
        let (listener, port) = if let Some(port) = env_port.or(saved_port) {
            match TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), port)) {
                Ok(listener) => (listener, port),
                Err(error) if env_port.is_some() => {
                    return Err(format!(
                        "Could not bind the paired session listener on {bind_ip}:{port}: {error}"
                    ));
                }
                Err(_) => {
                    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))
                        .map_err(|error| {
                            format!(
                                "Could not bind the paired session listener on {bind_ip}: {error}"
                            )
                        })?;
                    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
                    (listener, port)
                }
            }
        } else {
            let listener =
                TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)).map_err(|error| {
                    format!("Could not bind the paired session listener on {bind_ip}: {error}")
                })?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            (listener, port)
        };
        let _ = listener.set_nonblocking(true);
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        *self.identity.session_port.lock().unwrap_or_else(|p| p.into_inner()) = Some(port);
        if let Err(error) = persist_identity(&self.state_dir, &self.identity) {
            eprintln!("helmr-host: could not persist device session port: {error}");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let inner = self.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) && !inner.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, addr)) => {
                        let inner = inner.clone();
                        thread::spawn(move || {
                            if let Err(error) = handle_session_inbound(inner, stream, addr) {
                                eprintln!(
                                    "helmr-host: paired session rejected peer={addr}: {error}"
                                );
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(30));
                    }
                    Err(_) => break,
                }
            }
        });
        *self.listener.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(ListenerControl { addr, stop, handle: Some(handle) });
        Ok(port)
    }

    fn stop_listener(self: &Arc<Self>) {
        let control = self.listener.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(control) = control {
            control.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = control.handle {
                let _ = handle.join();
            }
        }
    }

    fn start_supervisor(self: &Arc<Self>) {
        if self.supervisor_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.clone();
        thread::spawn(move || {
            while !inner.stop.load(Ordering::SeqCst) {
                let now = now_ms();
                let candidates: Vec<PairedRecord> = {
                    let state = inner.state();
                    state
                        .devices
                        .iter()
                        .filter(|device| inner.identity.id < device.id)
                        .cloned()
                        .collect()
                };
                for device in candidates {
                    let should_attempt = {
                        let mut state = inner.state();
                        let runtime = state.runtime.entry(device.id.clone()).or_default();
                        runtime.session.is_none()
                            && !runtime.attempting
                            && now.saturating_sub(runtime.last_attempt_at.unwrap_or(0)) >= 1_000
                    };
                    if !should_attempt {
                        continue;
                    }
                    {
                        let mut state = inner.state();
                        let runtime = state.runtime.entry(device.id.clone()).or_default();
                        runtime.attempting = true;
                        runtime.last_attempt_at = Some(now);
                    }
                    let inner = inner.clone();
                    let device = device.clone();
                    thread::spawn(move || {
                        let result = connect_session(&inner, &device);
                        let mut state = inner.state();
                        if let Some(runtime) = state.runtime.get_mut(&device.id) {
                            runtime.attempting = false;
                            if let Err(error) = result {
                                runtime.error = Some(error);
                            }
                        }
                    });
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
    }
}

fn ensure_initial_service(inner: &Arc<Inner>) {
    let has_devices = !inner.state().devices.is_empty();
    if has_devices {
        if let Err(error) = inner.session_port_ensure() {
            eprintln!("helmr-host: paired session listener unavailable: {error}");
        }
        inner.start_supervisor();
    }
}

fn load_paired(state_dir: &Path) -> Vec<PairedRecord> {
    let path = state_dir.join(PAIRED_FILE);
    let Ok(bytes) = std::fs::read(&path) else { return Vec::new() };
    serde_json::from_slice::<Vec<PairedRecord>>(&bytes).unwrap_or_default()
}

fn device_public_json(record: &PairedRecord, runtime: Option<&DeviceRuntime>, now: u64) -> Value {
    let default_runtime = DeviceRuntime::default();
    let runtime = runtime.unwrap_or(&default_runtime);
    let state = runtime_state(runtime, record, now);
    json!({
        "id": record.id,
        "name": record.name,
        "publicKey": record.public_key,
        "fingerprint": record.fingerprint,
        "address": record.address,
        "pairedAt": record.paired_at,
        "lastSeen": record.last_seen,
        "state": state.0,
        "connected": state.0 == "connected",
        "error": runtime.error,
        "latencyMs": runtime.latency_ms,
        "osName": runtime.os_name,
        "version": runtime.version,
        "telemetry": runtime.telemetry,
    })
}

fn runtime_state(runtime: &DeviceRuntime, record: &PairedRecord, now: u64) -> (&'static str, bool) {
    if runtime.session.is_some() {
        return ("connected", true);
    }
    if runtime.attempting {
        if runtime.had_session {
            return ("reconnecting", false);
        }
        // A fresh host process retrying a persisted peer is only "connecting" right after pairing;
        // once that short window passes with the peer still gone it is honestly offline.
        if now.saturating_sub(record.paired_at) < 2_000 {
            return ("connecting", false);
        }
        return ("offline", false);
    }
    if runtime.had_session || runtime.last_disconnect_at.is_some() {
        let dropped = runtime.last_disconnect_at.unwrap_or(record.last_seen);
        if now.saturating_sub(dropped) < RECONNECT_GRACE_MS {
            return ("reconnecting", false);
        }
        return ("offline", false);
    }
    if now.saturating_sub(record.paired_at) < RECONNECT_GRACE_MS {
        return ("connecting", false);
    }
    ("offline", false)
}

fn pending_peer_json(peer: &PendingPeer) -> Value {
    json!({
        "id": peer.id,
        "name": peer.name,
        "fingerprint": peer.fingerprint,
        "address": peer.address,
        "sas": peer.sas,
    })
}

fn accept_json(window: &AcceptWindow, now: u64) -> Value {
    let active = matches!(window.status.as_str(), "waiting" | "pending" | "waiting_other");
    let mut peer = window.peer.as_ref().map(pending_peer_json);
    if window.status != "pending" && window.status != "waiting_other" {
        peer = None;
    }
    json!({
        "active": active,
        "status": window.status,
        "code": if window.status == "waiting" { window.code.clone() } else { String::new() },
        "lanAddress": window.tcp_addr.to_string(),
        "lanIp": window.lan_ip.to_string(),
        "port": window.tcp_addr.port(),
        "ttlSecs": window.ttl_secs,
        "expiresAt": window.expires_at,
        "ttlRemainingMs": window.expires_at.saturating_sub(now),
        "peer": peer,
        "approved": window.approved,
        "error": window.error,
        "discoveryError": window.discovery_error,
    })
}

fn requester_json(req: &RequesterState, now: u64) -> Value {
    let active = matches!(req.status.as_str(), "connecting" | "pending" | "waiting_other");
    json!({
        "active": active,
        "status": req.status,
        "address": req.address,
        "peer": req.peer.as_ref().map(pending_peer_json),
        "approved": req.approved,
        "expiresAt": req.expires_at,
        "remainingMs": req.expires_at.saturating_sub(now),
        "error": req.error,
    })
}

impl DevicePairing {
    pub fn new(state_dir: &Path) -> Self {
        Self::new_with_bind(state_dir, None)
    }

    pub(crate) fn new_with_bind(state_dir: &Path, bind_ip: Option<Ipv4Addr>) -> Self {
        let identity = load_or_create_identity(state_dir).unwrap_or_else(|error| {
            eprintln!("helmr-host: device identity setup failed: {error}");
            panic!("device identity setup failed: {error}");
        });
        let devices = load_paired(state_dir);
        let inner = Arc::new(Inner {
            state_dir: state_dir.to_path_buf(),
            bind_ip,
            identity,
            state: Mutex::new(State {
                devices,
                runtime: HashMap::new(),
                accept: None,
                requester: None,
                attempts: HashMap::new(),
                next_accept_gen: 0,
                next_requester_gen: 0,
                next_session_id: 1,
            }),
            listener: Mutex::new(None),
            stop: AtomicBool::new(false),
            supervisor_started: AtomicBool::new(false),
            message_handler: Mutex::new(None),
        });
        ensure_initial_service(&inner);
        Self { inner }
    }

    /// Installs the host-side sink for authenticated paired-device bot messages and replies.
    pub fn set_message_handler(&self, handler: SessionMessageHandler) {
        *self.inner.message_handler.lock().unwrap_or_else(|p| p.into_inner()) = Some(handler);
    }

    /// Encrypts and sends a bot message to a currently connected paired device. Offline is an error,
    /// never a silent drop or a fake inbound row.
    pub fn send_bot_message(
        &self,
        device_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), String> {
        let tx = {
            let state = self.inner.state();
            if !state.devices.iter().any(|device| device.id == device_id) {
                return Err("paired device is not known".into());
            }
            state
                .runtime
                .get(device_id)
                .and_then(|runtime| runtime.session.as_ref())
                .map(|session| session.tx.clone())
        };
        let Some(tx) = tx else {
            return Err("paired device is offline; message was not sent".into());
        };
        tx.send(SessionCmd::SendMessage {
            message_id: message_id.to_string(),
            text: text.to_string(),
        })
        .map_err(|_| "paired device session closed before the message could be sent".to_string())
    }

    /// Sends an answer back over the authenticated E2EE session of the originating device.
    pub fn send_bot_reply(
        &self,
        device_id: &str,
        inbound_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), String> {
        let tx = {
            let state = self.inner.state();
            state
                .runtime
                .get(device_id)
                .and_then(|runtime| runtime.session.as_ref())
                .map(|session| session.tx.clone())
        };
        let Some(tx) = tx else {
            return Err("paired device is offline; reply was not delivered".into());
        };
        tx.send(SessionCmd::SendReply {
            inbound_id: inbound_id.to_string(),
            message_id: message_id.to_string(),
            text: text.to_string(),
        })
        .map_err(|_| "paired device session closed before the reply could be sent".to_string())
    }

    pub fn status(&self) -> Value {
        let now = now_ms();
        let state = self.inner.state();
        let accept = state.accept.as_ref().map(|window| accept_json(window, now));
        let requester = state.requester.as_ref().map(|req| requester_json(req, now));
        let session_port =
            *self.inner.identity.session_port.lock().unwrap_or_else(|p| p.into_inner());
        json!({
            "type": "pair_status",
            "local": {
                "id": self.inner.identity.id,
                "name": self.inner.identity.name,
                "fingerprint": self.inner.identity.fingerprint,
                "publicKey": self.inner.identity.public_key_hex,
                "sessionPort": session_port,
            },
            "accept": accept,
            "requester": requester,
        })
    }

    pub fn start_accept(&self, ttl_secs: Option<u64>) -> Result<Value, String> {
        let ttl = ttl_secs.unwrap_or(DEFAULT_TTL_SECS).clamp(MIN_TTL_SECS, MAX_TTL_SECS);
        self.start_accept_on(ttl, self.inner.bind_ip(), discovery_port())
    }

    fn start_accept_on(
        &self,
        ttl: u64,
        bind_ip: Ipv4Addr,
        discovery_port: u16,
    ) -> Result<Value, String> {
        let session_port = self.inner.session_port_ensure()?;
        let _ = session_port;
        let tcp_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))
            .map_err(|error| format!("Could not open the LAN pairing listener on {bind_ip}: {error}. Check Windows Firewall and LAN connectivity."))?;
        let _ = tcp_listener.set_nonblocking(true);
        let tcp_addr = tcp_listener.local_addr().map_err(|error| error.to_string())?;
        let mut discovery_error = None;
        let discovery = if discovery_port == 0 {
            None
        } else {
            match UdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), discovery_port)) {
                Ok(socket) => {
                    let _ = socket.set_nonblocking(true);
                    Some(socket)
                }
                Err(error) => {
                    discovery_error = Some(format!(
                        "LAN discovery is unavailable on UDP {bind_ip}:{discovery_port} ({error}); use the LAN address manually."
                    ));
                    None
                }
            }
        };
        let rng = SystemRandom::new();
        let code = random_code(&rng)?;
        let now = now_ms();
        let cancel = Arc::new(AtomicBool::new(false));
        let close = Arc::new(AtomicBool::new(false));
        let (generation, expires_at) = {
            let mut state = self.inner.state();
            if let Some(old) = state.accept.as_ref() {
                old.cancel.store(true, Ordering::SeqCst);
                old.close.store(true, Ordering::SeqCst);
            }
            state.next_accept_gen = state.next_accept_gen.saturating_add(1);
            let generation = state.next_accept_gen;
            let expires_at = now.saturating_add(ttl.saturating_mul(1000));
            state.accept = Some(AcceptWindow {
                generation,
                ttl_secs: ttl,
                code,
                lan_ip: bind_ip,
                tcp_addr,
                expires_at,
                status: "waiting".into(),
                peer: None,
                approved: false,
                rejected: false,
                error: None,
                discovery_error: discovery_error.clone(),
                cancel: cancel.clone(),
                close: close.clone(),
            });
            (generation, expires_at)
        };
        eprintln!(
            "helmr-host: pairing window opened id={} addr={} ttlSecs={}",
            self.inner.identity.id, tcp_addr, ttl
        );
        let inner = self.inner.clone();
        let cancel_thread = cancel.clone();
        let close_thread = close.clone();
        thread::spawn(move || {
            accept_loop(
                inner,
                generation,
                tcp_listener,
                discovery,
                expires_at,
                cancel_thread,
                close_thread,
            );
        });
        Ok(self.status())
    }

    pub fn cancel(&self) -> Value {
        let mut state = self.inner.state();
        let mut stop_listener = false;
        if let Some(window) = state.accept.as_mut()
            && matches!(window.status.as_str(), "waiting" | "pending" | "waiting_other")
        {
            window.status = "cancelled".into();
            window.code.clear();
            window.error = Some("Pairing cancelled.".into());
            window.cancel.store(true, Ordering::SeqCst);
            window.close.store(true, Ordering::SeqCst);
            stop_listener = true;
        }
        if let Some(req) = state.requester.as_mut()
            && matches!(req.status.as_str(), "connecting" | "pending" | "waiting_other")
        {
            req.status = "cancelled".into();
            req.cancelled = true;
            req.error = Some("Pairing cancelled.".into());
        }
        drop(state);
        if stop_listener {
            self.inner.stop_listener();
        }
        self.status()
    }

    pub fn discover(&self, timeout_ms: Option<u64>) -> Value {
        self.discover_on(self.inner.bind_ip(), discovery_port(), timeout_ms.unwrap_or(1200))
    }

    fn discover_on(&self, bind_ip: Ipv4Addr, port: u16, timeout_ms: u64) -> Value {
        let timeout = Duration::from_millis(timeout_ms.clamp(250, 4000));
        let socket = match UdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)) {
            Ok(socket) => socket,
            Err(error) => {
                return json!({
                    "type": "pair_discover",
                    "peers": [],
                    "error": format!("Could not open LAN discovery socket on {bind_ip}: {error}"),
                });
            }
        };
        let _ = socket.set_broadcast(true);
        let _ = socket.set_read_timeout(Some(Duration::from_millis(90)));
        let Ok(nonce) = random_hex(8) else {
            return json!({ "type": "pair_discover", "peers": [], "error": "secure random failed" });
        };
        let request = json!({
            "magic": "helmr-pair-discover-v1",
            "v": PROTOCOL_VERSION,
            "nonce": nonce,
            "deviceId": self.inner.identity.id,
            "name": self.inner.identity.name,
        })
        .to_string();
        let mut send_error = None;
        let broadcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port);
        if let Err(error) = socket.send_to(request.as_bytes(), broadcast) {
            send_error = Some(error.to_string());
        }
        let _ = socket.send_to(request.as_bytes(), SocketAddr::new(IpAddr::V4(bind_ip), port));
        let deadline = Instant::now() + timeout;
        let mut peers = Vec::new();
        let mut seen = HashSet::new();
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            match socket.recv_from(&mut buf) {
                Ok((len, source)) if len <= 2048 => {
                    let Ok(value) = serde_json::from_slice::<Value>(&buf[..len]) else { continue };
                    if value.get("magic").and_then(Value::as_str) != Some("helmr-pair-announce-v1")
                        || value.get("nonce").and_then(Value::as_str) != Some(nonce.as_str())
                    {
                        continue;
                    }
                    let Some(id) = value.get("deviceId").and_then(Value::as_str) else { continue };
                    if id == self.inner.identity.id || seen.contains(id) {
                        continue;
                    }
                    let Some(address) = value.get("address").and_then(Value::as_str) else {
                        continue;
                    };
                    let Ok(parsed) = address.parse::<SocketAddr>() else { continue };
                    if !matches!(parsed.ip(), IpAddr::V4(v4) if is_lan_ipv4(v4))
                        || parsed.ip() != source.ip()
                    {
                        continue;
                    }
                    let Some(public_key) = value.get("publicKey").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(fingerprint) = value.get("fingerprint").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(name) = value.get("name").and_then(Value::as_str) else { continue };
                    let Ok(public_bytes) = hex_decode(public_key) else { continue };
                    if public_bytes.len() != 65
                        || fingerprint_pubkey(public_key)
                            .map(|fp| fp != fingerprint)
                            .unwrap_or(true)
                    {
                        continue;
                    }
                    let session_port =
                        value.get("sessionPort").and_then(Value::as_u64).unwrap_or(0);
                    let ttl_remaining =
                        value.get("ttlRemainingMs").and_then(Value::as_u64).unwrap_or(0);
                    let version = value.get("version").and_then(Value::as_str).unwrap_or("");
                    let signature = value.get("signature").and_then(Value::as_str).unwrap_or("");
                    let session_port_text = session_port.to_string();
                    let ttl_text = ttl_remaining.to_string();
                    if session_port == 0
                        || !verify_signed_message(
                            &public_bytes,
                            "helmr-lan-discovery-announce-v1",
                            &[
                                nonce.as_str(),
                                id,
                                name,
                                fingerprint,
                                address,
                                &session_port_text,
                                &ttl_text,
                                version,
                            ],
                            signature,
                        )
                    {
                        continue;
                    }
                    let clean_name = sanitize(name, 64);
                    seen.insert(id.to_string());
                    peers.push(json!({
                        "id": sanitize(id, 80),
                        "name": if clean_name.is_empty() { "HelmR device".to_string() } else { clean_name },
                        "fingerprint": fingerprint,
                        "address": parsed.to_string(),
                        "defaultRoute": source.ip().to_string(),
                        "ttlRemainingMs": ttl_remaining,
                    }));
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                            // Windows reports ICMP port-unreachable from the self-unicast probe
                            // (no listening host on this PC's own discovery port) as
                            // WSAECONNRESET on the next recv_from; keep listening for real replies.
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => {
                    send_error.get_or_insert(error.to_string());
                    break;
                }
            }
        }
        let error = if peers.is_empty() { send_error } else { None };
        json!({ "type": "pair_discover", "peers": peers, "error": error })
    }

    pub fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Result<Value, String> {
        let code = code.trim().to_string();
        if code.len() != 6 || !code.chars().all(|ch| ch.is_ascii_digit()) {
            return Err("Enter the 6-digit pairing code.".into());
        }
        let address = address.trim();
        let socket_addr: SocketAddr = address.parse().map_err(|_| {
            "Use the device's LAN address as IP:port, for example 192.168.0.12:54321.".to_string()
        })?;
        parse_lan_ipv4(socket_addr.ip())?;
        let name = name.map(|value| sanitize(value, 64)).filter(|value| !value.is_empty());
        self.connect_to(socket_addr, code, name)
    }

    fn connect_to(
        &self,
        address: SocketAddr,
        code: String,
        _name: Option<String>,
    ) -> Result<Value, String> {
        self.inner.session_port_ensure()?;
        let expires_at = now_ms().saturating_add(APPROVAL_TIMEOUT.as_millis() as u64);
        let generation = {
            let mut state = self.inner.state();
            if let Some(req) = &state.requester
                && matches!(req.status.as_str(), "connecting" | "pending" | "waiting_other")
            {
                return Err("A pairing attempt is already in progress.".into());
            }
            state.next_requester_gen = state.next_requester_gen.saturating_add(1);
            let generation = state.next_requester_gen;
            state.requester = Some(RequesterState {
                generation,
                address: address.to_string(),
                status: "connecting".into(),
                peer: None,
                approved: false,
                rejected: false,
                cancelled: false,
                error: None,
                expires_at,
            });
            generation
        };
        eprintln!(
            "helmr-host: requesting LAN pairing to {address} from device={}",
            self.inner.identity.id
        );
        let inner = self.inner.clone();
        thread::spawn(move || requester_thread(inner, generation, address, code));
        Ok(self.status())
    }

    pub fn approve(&self) -> Value {
        {
            let mut state = self.inner.state();
            mark_approved(&mut state);
        }
        self.status()
    }

    pub fn reject(&self) -> Value {
        {
            let mut state = self.inner.state();
            if let Some(window) = state.accept.as_mut()
                && matches!(window.status.as_str(), "pending" | "waiting_other")
            {
                window.rejected = true;
                window.status = "rejected".into();
                window.error = Some("Pairing rejected on this device.".into());
            }
            if let Some(req) = state.requester.as_mut()
                && matches!(req.status.as_str(), "pending" | "waiting_other")
            {
                req.rejected = true;
                req.status = "rejected".into();
                req.error = Some("Pairing rejected on this device.".into());
            }
        }
        self.status()
    }

    pub fn devices_list(&self) -> Value {
        self.devices_status(false)
    }

    pub fn device_status(&self, ping: bool) -> Value {
        if ping {
            let state = self.inner.state();
            for runtime in state.runtime.values() {
                if let Some(session) = &runtime.session {
                    let _ = session.tx.send(SessionCmd::Ping);
                }
            }
        }
        self.devices_status(ping)
    }

    fn devices_status(&self, _pinged: bool) -> Value {
        let now = now_ms();
        let state = self.inner.state();
        let devices = state
            .devices
            .iter()
            .map(|record| device_public_json(record, state.runtime.get(&record.id), now))
            .collect::<Vec<_>>();
        let session_port =
            *self.inner.identity.session_port.lock().unwrap_or_else(|p| p.into_inner());
        json!({
            "type": "devices_status",
            "local": {
                "id": self.inner.identity.id,
                "name": self.inner.identity.name,
                "fingerprint": self.inner.identity.fingerprint,
                "publicKey": self.inner.identity.public_key_hex,
                "sessionPort": session_port,
            },
            "devices": devices,
        })
    }

    pub fn unpair(&self, device_id: &str) -> Value {
        let device_id = device_id.trim().trim_start_matches("lan-").trim_start_matches("pair-");
        if device_id.is_empty() {
            return self.devices_status(false);
        }
        let (removed, tx, empty) = {
            let mut state = self.inner.state();
            let removed = match state.devices.iter().position(|device| device.id == device_id) {
                Some(index) => state.devices.remove(index),
                None => return self.devices_status(false),
            };
            let tx = state
                .runtime
                .remove(&removed.id)
                .and_then(|runtime| runtime.session.map(|session| session.tx));
            self.inner.persist_devices_locked(&state);
            (removed, tx, state.devices.is_empty())
        };
        eprintln!("helmr-host: unpairing device id={}", removed.id);
        if let Some(tx) = tx {
            let _ = tx.send(SessionCmd::Unpair);
        }
        if empty {
            self.inner.stop_listener();
        }
        self.devices_status(false)
    }

    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let txs: Vec<_> = {
            let state = self.inner.state();
            state
                .runtime
                .values()
                .filter_map(|runtime| runtime.session.as_ref().map(|session| session.tx.clone()))
                .collect()
        };
        for tx in txs {
            let _ = tx.send(SessionCmd::Close);
        }
        self.inner.stop_listener();
    }
}

fn mark_approved(state: &mut State) {
    if let Some(req) = state.requester.as_mut()
        && req.status == "pending"
    {
        req.approved = true;
    }
    if let Some(window) = state.accept.as_mut()
        && window.status == "pending"
    {
        window.approved = true;
    }
}

// ---------------------------------------------------------------------------------------------
// Pairing acceptor

fn accept_loop(
    inner: Arc<Inner>,
    generation: u64,
    listener: TcpListener,
    discovery: Option<UdpSocket>,
    expires_at: u64,
    cancel: Arc<AtomicBool>,
    close: Arc<AtomicBool>,
) {
    let workers = Arc::new(AtomicUsize::new(0));
    let mut discovery_buf = [0u8; 1024];
    loop {
        if close.load(Ordering::SeqCst)
            || cancel.load(Ordering::SeqCst)
            || inner.stop.load(Ordering::SeqCst)
            || now_ms() >= expires_at
        {
            break;
        }
        if let Some(udp) = &discovery {
            loop {
                match udp.recv_from(&mut discovery_buf) {
                    Ok((len, source)) if len <= 1024 => {
                        handle_discovery_request(
                            &inner,
                            generation,
                            &discovery_buf[..len],
                            source,
                            udp,
                            expires_at,
                        );
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        let status = {
            let state = inner.state();
            state
                .accept
                .as_ref()
                .filter(|window| window.generation == generation)
                .map(|window| window.status.clone())
        };
        if status.as_deref() != Some("waiting") {
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        match listener.accept() {
            Ok((stream, addr)) => {
                // Handshakes and approvals run on bounded workers so a silent or slow peer can
                // never stall UDP discovery or the accept loop. Excess connections are dropped.
                let permitted = workers
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                        (count < MAX_PAIR_WORKERS).then_some(count + 1)
                    })
                    .is_ok();
                if !permitted {
                    drop(stream);
                    continue;
                }
                let inner = inner.clone();
                let gen_conn = generation;
                let slot = workers.clone();
                thread::spawn(move || {
                    if let Err(error) =
                        handle_accept_connection(inner.clone(), gen_conn, stream, addr)
                    {
                        let mut state = inner.state();
                        if let Some(window) = state.accept.as_mut()
                            && window.generation == gen_conn
                            && window.status == "waiting"
                            && window.error.is_none()
                        {
                            window.error = Some(error);
                        }
                    }
                    slot.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    let mut state = inner.state();
    if let Some(window) = state.accept.as_mut()
        && window.generation == generation
    {
        if matches!(window.status.as_str(), "waiting" | "pending" | "waiting_other") {
            if now_ms() >= expires_at {
                window.status = "expired".into();
                window.error = Some("The pairing code expired.".into());
                window.cancel.store(true, Ordering::SeqCst);
            } else if cancel.load(Ordering::SeqCst) {
                window.status = "cancelled".into();
                window.error = Some("Pairing cancelled.".into());
            }
        }
        if matches!(
            window.status.as_str(),
            "expired" | "cancelled" | "rejected" | "locked" | "paired"
        ) {
            window.code.clear();
        }
    }
    let status = state
        .accept
        .as_ref()
        .filter(|window| window.generation == generation)
        .map(|window| window.status.clone())
        .unwrap_or_default();
    drop(state);
    eprintln!("helmr-host: pairing window closed status={status}");
}

fn handle_discovery_request(
    inner: &Arc<Inner>,
    generation: u64,
    bytes: &[u8],
    source: SocketAddr,
    udp: &UdpSocket,
    expires_at: u64,
) {
    let Ok(request) = serde_json::from_slice::<Value>(bytes) else { return };
    if request.get("magic").and_then(Value::as_str) != Some("helmr-pair-discover-v1") {
        return;
    }
    let Some(nonce) = request.get("nonce").and_then(Value::as_str) else { return };
    let Ok(nonce_bytes) = hex_decode(nonce) else { return };
    if nonce_bytes.len() != 8 {
        return;
    }
    let Ok(_) = parse_lan_ipv4(source.ip()) else { return };
    let (address, session_port, ttl_remaining) = {
        let state = inner.state();
        let Some(window) = state.accept.as_ref().filter(|window| window.generation == generation)
        else {
            return;
        };
        if window.status != "waiting" {
            return;
        }
        let remaining = expires_at.saturating_sub(now_ms());
        if remaining == 0 {
            return;
        }
        let session_port =
            inner.identity.session_port.lock().unwrap_or_else(|p| p.into_inner()).unwrap_or(0);
        (window.tcp_addr.to_string(), session_port, remaining)
    };
    let response = {
        let session_port_text = session_port.to_string();
        let ttl_text = ttl_remaining.to_string();
        let version = env!("CARGO_PKG_VERSION");
        let Ok(signature) = sign_message(
            &inner.identity.key_pair,
            "helmr-lan-discovery-announce-v1",
            &[
                nonce,
                &inner.identity.id,
                &inner.identity.name,
                &inner.identity.fingerprint,
                &address,
                &session_port_text,
                &ttl_text,
                version,
            ],
        ) else {
            return;
        };
        json!({
            "magic": "helmr-pair-announce-v1",
            "v": PROTOCOL_VERSION,
            "nonce": nonce,
            "deviceId": inner.identity.id,
            "name": inner.identity.name,
            "fingerprint": inner.identity.fingerprint,
            "publicKey": inner.identity.public_key_hex,
            "address": address,
            "sessionPort": session_port,
            "ttlRemainingMs": ttl_remaining,
            "version": version,
            "signature": signature,
        })
    };
    if let Ok(bytes) = serde_json::to_vec(&response) {
        let _ = udp.send_to(&bytes, source);
    }
}

fn handle_accept_connection(
    inner: Arc<Inner>,
    generation: u64,
    stream: TcpStream,
    peer_addr: SocketAddr,
) -> Result<(), String> {
    let mut conn = Conn::new(stream)?;
    let hello = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if hello.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION as u64)
        || hello.get("type").and_then(Value::as_str) != Some("pair_hello")
    {
        return Err("unexpected pairing hello".into());
    }
    let requester_id =
        hello.get("deviceId").and_then(Value::as_str).map(|s| sanitize(s, 80)).unwrap_or_default();
    let requester_name =
        hello.get("name").and_then(Value::as_str).map(|s| sanitize(s, 64)).unwrap_or_default();
    let requester_public =
        hello.get("publicKey").and_then(Value::as_str).unwrap_or_default().to_string();
    let requester_eph =
        hello.get("ephemeral").and_then(Value::as_str).unwrap_or_default().to_string();
    let requester_nonce =
        hello.get("nonce").and_then(Value::as_str).unwrap_or_default().to_string();
    let requester_session_port =
        hello.get("sessionPort").and_then(Value::as_u64).unwrap_or(0) as u16;
    if requester_id.is_empty()
        || requester_name.is_empty()
        || requester_session_port == 0
        || hex_decode(&requester_public).map(|b| b.len()) != Ok(65)
        || hex_decode(&requester_eph).map(|b| b.len()) != Ok(65)
        || hex_decode(&requester_nonce).map(|b| b.len()) != Ok(16)
        || !peer_addr.ip().is_ipv4()
        || !matches!(peer_addr.ip(), IpAddr::V4(v4) if is_lan_ipv4(v4))
    {
        return Err("invalid pairing hello".into());
    }
    let (code, expires_at, cancel, close, blocked, waiting_error) = {
        let mut state = inner.state();
        let now = now_ms();
        if Inner::is_blocked_locked(&mut state.attempts, peer_addr.ip(), now) {
            (String::new(), 0, None, None, true, None)
        } else {
            let Some(window) =
                state.accept.as_ref().filter(|window| window.generation == generation)
            else {
                return Err("pairing window is closed".into());
            };
            if window.status != "waiting" || now >= window.expires_at {
                return Err("pairing window is not accepting".into());
            }
            (
                window.code.clone(),
                window.expires_at,
                Some(window.cancel.clone()),
                Some(window.close.clone()),
                false,
                window.error.clone(),
            )
        }
    };
    let _ = waiting_error;
    if blocked {
        let _ = conn.write_json(&json!({ "type": "pair_failed", "reason": "locked", "message": "Too many wrong code attempts. Try again shortly." }));
        return Err("pairing IP is temporarily locked out".into());
    }
    let Some(cancel) = cancel else { return Err("pairing window missing".into()) };
    let Some(_close) = close else { return Err("pairing window missing".into()) };

    let rng = SystemRandom::new();
    let responder_eph = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "ephemeral key generation failed".to_string())?;
    let responder_eph_pub = ephemeral_public(&responder_eph)?;
    let responder_nonce = random_hex(16)?;
    let session_port = inner.session_port_ensure()?;
    let acceptor_public_hex = inner.identity.public_key_hex.clone();
    let acceptor_id = inner.identity.id.clone();
    let acceptor_name = inner.identity.name.clone();
    let challenge = json!({
        "v": PROTOCOL_VERSION,
        "type": "pair_challenge",
        "deviceId": acceptor_id,
        "name": acceptor_name,
        "publicKey": acceptor_public_hex,
        "ephemeral": hex_encode(&responder_eph_pub),
        "nonce": responder_nonce,
        "sessionPort": session_port,
    });
    conn.write_json(&challenge)?;
    let transcript = PairTranscript {
        v: PROTOCOL_VERSION,
        requester_id: &requester_id,
        requester_name: &requester_name,
        requester_public_key: &requester_public,
        requester_ephemeral: &requester_eph,
        requester_nonce: &requester_nonce,
        requester_session_port,
        acceptor_id: &acceptor_id,
        acceptor_name: &acceptor_name,
        acceptor_public_key: &inner.identity.public_key_hex,
        acceptor_ephemeral: &hex_encode(&responder_eph_pub),
        acceptor_nonce: &responder_nonce,
        acceptor_session_port: session_port,
    };
    let transcript_json = serde_json::to_vec(&transcript).map_err(|e| e.to_string())?;
    let requester_eph_bytes = hex_decode(&requester_eph)?;
    let shared = ecdh_shared(responder_eph, &requester_eph_bytes)?;
    let keys = derive_pair_keys(shared, &transcript_json, &code)?;
    let proof_frame = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if proof_frame.get("type").and_then(Value::as_str) != Some("pair_proof") {
        return Err("missing code proof".into());
    }
    let provided = proof_frame.get("proof").and_then(Value::as_str).unwrap_or_default();
    let provided = hex_decode(provided).unwrap_or_default();
    let proof_ok = ct_eq(&provided, &keys.requester_proof);
    if !proof_ok {
        let now = now_ms();
        let locked = {
            let mut state = inner.state();
            let locked = Inner::record_failure_locked(&mut state.attempts, peer_addr.ip(), now);
            if locked {
                if let Some(window) =
                    state.accept.as_mut().filter(|window| window.generation == generation)
                {
                    window.error = Some(
                        "Too many wrong codes from this address. Other devices can still pair until the code expires."
                            .into(),
                    );
                }
            } else {
                let attempts =
                    state.attempts.get(&peer_addr.ip()).map(|entry| entry.failures).unwrap_or(0);
                if let Some(window) =
                    state.accept.as_mut().filter(|window| window.generation == generation)
                {
                    window.error =
                        Some(format!("Wrong pairing code ({attempts}/{MAX_ATTEMPTS} attempts)."));
                }
            }
            locked
        };
        eprintln!("helmr-host: pairing code rejected peer={peer_addr} locked={locked}");
        let _ = conn.write_json(&json!({
            "type": "pair_failed",
            "reason": if locked { "locked" } else { "invalid_code" },
            "message": if locked { "Too many wrong code attempts. Try again shortly." } else { "The pairing code is wrong or expired." },
        }));
        return Err("invalid pairing code".into());
    }
    {
        let mut state = inner.state();
        Inner::clear_attempts_locked(&mut state.attempts, peer_addr.ip());
    }
    conn.write_json(&json!({
        "type": "pair_verify",
        "proof": hex_encode(&keys.acceptor_proof),
    }))?;

    let peer = PendingPeer {
        id: requester_id.clone(),
        name: requester_name.clone(),
        fingerprint: fingerprint_pubkey(&requester_public)?,
        address: format!("{}:{requester_session_port}", peer_addr.ip()),
        sas: keys.sas.clone(),
    };
    let mut cipher = keys.acceptor_cipher;
    cipher.send(&mut conn, &json!({ "t": "pending", "sas": keys.sas }))?;
    {
        let mut state = inner.state();
        let Some(window) = state.accept.as_mut().filter(|window| window.generation == generation)
        else {
            return Err("pairing window closed".into());
        };
        if window.status != "waiting" || cancel.load(Ordering::SeqCst) {
            return Err("pairing window closed".into());
        }
        window.status = "pending".into();
        window.code.clear();
        window.peer = Some(peer.clone());
        window.error = None;
    }
    let approval_deadline =
        Instant::now() + Duration::from_millis(APPROVAL_TIMEOUT.as_millis() as u64);
    let mut local_approved_sent = false;
    let mut peer_approved = false;

    loop {
        if inner.stop.load(Ordering::SeqCst)
            || Instant::now() >= approval_deadline
            || now_ms() >= expires_at
        {
            finish_accept(&inner, generation, "expired", "The pairing code expired.", false);
            let _ = cipher.send(&mut conn, &json!({ "t": "reject", "reason": "expired" }));
            return Err("pairing expired".into());
        }
        let (local_approved, rejected, cancelled, current) = {
            let state = inner.state();
            match state.accept.as_ref().filter(|window| window.generation == generation) {
                Some(window) => (
                    window.approved,
                    window.rejected,
                    window.cancel.load(Ordering::SeqCst),
                    window.status.clone(),
                ),
                None => (false, false, true, "cancelled".into()),
            }
        };
        if cancelled || current == "cancelled" {
            return Err("pairing cancelled".into());
        }
        if rejected || current == "rejected" {
            let _ = cipher.send(&mut conn, &json!({ "t": "reject" }));
            finish_accept(&inner, generation, "rejected", "Pairing rejected on this device.", true);
            return Err("pairing rejected".into());
        }
        if local_approved && !local_approved_sent {
            cipher.send(&mut conn, &json!({ "t": "approve" }))?;
            local_approved_sent = true;
            let mut state = inner.state();
            if let Some(window) =
                state.accept.as_mut().filter(|window| window.generation == generation)
                && window.status == "pending"
            {
                window.status = "waiting_other".into();
            }
        }
        if local_approved && peer_approved {
            let record = PairedRecord {
                id: peer.id.clone(),
                name: peer.name.clone(),
                public_key: requester_public.clone(),
                fingerprint: peer.fingerprint.clone(),
                address: peer.address.clone(),
                paired_at: now_ms(),
                last_seen: now_ms(),
            };
            record_paired(&inner, record);
            let _ = cipher.send(&mut conn, &json!({ "t": "paired" }));
            finish_accept(&inner, generation, "paired", "", true);
            let _ = conn.read_frame(MAX_ENC_FRAME, Instant::now() + Duration::from_millis(500));
            return Ok(());
        }
        match conn.read_frame(MAX_ENC_FRAME, Instant::now() + POLL_TIMEOUT) {
            Ok(FrameEvent::Timeout) => continue,
            Ok(FrameEvent::Closed) => {
                finish_accept(&inner, generation, "failed", "The other device disconnected.", true);
                return Err("peer disconnected during approval".into());
            }
            Ok(FrameEvent::Frame(line)) => {
                let frame: Value = serde_json::from_slice(&line)
                    .map_err(|_| "invalid encrypted frame".to_string())?;
                let payload = cipher.receive(&frame).map_err(|error| {
                    finish_accept(
                        &inner,
                        generation,
                        "failed",
                        "Encrypted pairing message failed verification.",
                        true,
                    );
                    error
                })?;
                match payload.get("t").and_then(Value::as_str) {
                    Some("approve") => peer_approved = true,
                    Some("reject") => {
                        finish_accept(
                            &inner,
                            generation,
                            "rejected",
                            "The other device rejected the pairing.",
                            true,
                        );
                        return Err("peer rejected pairing".into());
                    }
                    Some("paired") => {}
                    _ => {}
                }
            }
            Err(error) => {
                finish_accept(&inner, generation, "failed", "The other device disconnected.", true);
                return Err(error);
            }
        }
    }
}

fn finish_accept(
    inner: &Arc<Inner>,
    generation: u64,
    status: &str,
    error: &str,
    stop_listener: bool,
) {
    let mut state = inner.state();
    if let Some(window) = state.accept.as_mut().filter(|window| window.generation == generation) {
        if !matches!(window.status.as_str(), "paired") || status == "paired" {
            window.status = status.into();
        }
        window.code.clear();
        if !error.is_empty() {
            window.error = Some(error.into());
        }
        window.cancel.store(true, Ordering::SeqCst);
        if stop_listener {
            window.close.store(true, Ordering::SeqCst);
        }
        if matches!(status, "paired" | "rejected" | "failed" | "expired" | "locked" | "cancelled") {
            window.peer = if status == "paired" { window.peer.clone() } else { None };
        }
    }
    if matches!(status, "paired" | "rejected" | "failed" | "expired" | "locked" | "cancelled") {
        inner.persist_devices_locked(&state);
    }
    drop(state);
}

// ---------------------------------------------------------------------------------------------
// Pairing requester

fn requester_thread(inner: Arc<Inner>, generation: u64, address: SocketAddr, code: String) {
    let result = run_requester(&inner, generation, address, &code);
    if let Err(error) = result {
        let mut state = inner.state();
        if let Some(req) = state.requester.as_mut().filter(|req| req.generation == generation) {
            if matches!(req.status.as_str(), "connecting" | "pending" | "waiting_other") {
                req.status = "failed".into();
                req.error = Some(error);
                req.peer = None;
            }
        }
    }
}

fn set_requester(inner: &Inner, generation: u64, f: impl FnOnce(&mut RequesterState)) {
    let mut state = inner.state();
    if let Some(req) = state.requester.as_mut().filter(|req| req.generation == generation) {
        f(req);
    }
}

fn run_requester(
    inner: &Arc<Inner>,
    generation: u64,
    address: SocketAddr,
    code: &str,
) -> Result<(), String> {
    let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|error| {
        format!(
            "Could not reach {address} ({error}). Check the address, LAN connection and Windows Firewall on the accepting device."
        )
    })?;
    let mut conn = Conn::new(stream)?;
    let rng = SystemRandom::new();
    let requester_eph = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "ephemeral key generation failed".to_string())?;
    let requester_eph_pub = ephemeral_public(&requester_eph)?;
    let requester_nonce = random_hex(16)?;
    let session_port = inner.session_port_ensure()?;
    conn.write_json(&json!({
        "v": PROTOCOL_VERSION,
        "type": "pair_hello",
        "deviceId": inner.identity.id,
        "name": inner.identity.name,
        "publicKey": inner.identity.public_key_hex,
        "ephemeral": hex_encode(&requester_eph_pub),
        "nonce": requester_nonce,
        "sessionPort": session_port,
    }))?;
    let challenge = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if challenge.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION as u64)
        || challenge.get("type").and_then(Value::as_str) != Some("pair_challenge")
    {
        // A pair_failed response can arrive instead of a challenge.
        if challenge.get("type").and_then(Value::as_str) == Some("pair_failed") {
            return Err(pair_failure_message(&challenge));
        }
        return Err("Unexpected response from the accepting device.".into());
    }
    let acceptor_id = challenge
        .get("deviceId")
        .and_then(Value::as_str)
        .map(|s| sanitize(s, 80))
        .unwrap_or_default();
    let acceptor_name =
        challenge.get("name").and_then(Value::as_str).map(|s| sanitize(s, 64)).unwrap_or_default();
    let acceptor_public =
        challenge.get("publicKey").and_then(Value::as_str).unwrap_or_default().to_string();
    let acceptor_eph =
        challenge.get("ephemeral").and_then(Value::as_str).unwrap_or_default().to_string();
    let acceptor_nonce =
        challenge.get("nonce").and_then(Value::as_str).unwrap_or_default().to_string();
    let acceptor_session_port =
        challenge.get("sessionPort").and_then(Value::as_u64).unwrap_or(0) as u16;
    if acceptor_id.is_empty()
        || acceptor_name.is_empty()
        || acceptor_session_port == 0
        || hex_decode(&acceptor_public).map(|b| b.len()) != Ok(65)
        || hex_decode(&acceptor_eph).map(|b| b.len()) != Ok(65)
        || hex_decode(&acceptor_nonce).map(|b| b.len()) != Ok(16)
    {
        return Err("Invalid pairing challenge from the accepting device.".into());
    }
    let transcript = PairTranscript {
        v: PROTOCOL_VERSION,
        requester_id: &inner.identity.id,
        requester_name: &inner.identity.name,
        requester_public_key: &inner.identity.public_key_hex,
        requester_ephemeral: &hex_encode(&requester_eph_pub),
        requester_nonce: &requester_nonce,
        requester_session_port: session_port,
        acceptor_id: &acceptor_id,
        acceptor_name: &acceptor_name,
        acceptor_public_key: &acceptor_public,
        acceptor_ephemeral: &acceptor_eph,
        acceptor_nonce: &acceptor_nonce,
        acceptor_session_port,
    };
    let transcript_json = serde_json::to_vec(&transcript).map_err(|e| e.to_string())?;
    let acceptor_eph_bytes = hex_decode(&acceptor_eph)?;
    let shared = ecdh_shared(requester_eph, &acceptor_eph_bytes)?;
    let keys = derive_pair_keys(shared, &transcript_json, code)?;
    conn.write_json(&json!({ "type": "pair_proof", "proof": hex_encode(&keys.requester_proof) }))?;
    let verify = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    match verify.get("type").and_then(Value::as_str) {
        Some("pair_failed") => return Err(pair_failure_message(&verify)),
        Some("pair_verify") => {
            let provided = verify.get("proof").and_then(Value::as_str).unwrap_or_default();
            let provided = hex_decode(provided).unwrap_or_default();
            if !ct_eq(&provided, &keys.acceptor_proof) {
                return Err("The accepting device could not be verified.".into());
            }
        }
        _ => return Err("Unexpected pairing response.".into()),
    }
    let mut cipher = keys.requester_cipher;
    let pending = match conn.read_frame(MAX_ENC_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)? {
        FrameEvent::Frame(line) => {
            let frame: Value =
                serde_json::from_slice(&line).map_err(|_| "invalid encrypted frame".to_string())?;
            cipher.receive(&frame)?
        }
        FrameEvent::Timeout => return Err("Timed out waiting for the accepting device.".into()),
        FrameEvent::Closed => return Err("The accepting device closed the connection.".into()),
    };
    if pending.get("t").and_then(Value::as_str) != Some("pending") {
        return Err("Unexpected pairing state.".into());
    }
    let peer = PendingPeer {
        id: acceptor_id,
        name: acceptor_name,
        fingerprint: fingerprint_pubkey(&acceptor_public)?,
        address: format!("{}:{acceptor_session_port}", address.ip()),
        sas: keys.sas.clone(),
    };
    set_requester(inner, generation, |req| {
        req.status = "pending".into();
        req.peer = Some(peer.clone());
        req.error = None;
    });
    let deadline = Instant::now() + APPROVAL_TIMEOUT;
    let mut approved_sent = false;
    let mut peer_approved = false;
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            set_requester(inner, generation, |req| {
                req.status = "failed".into();
                req.error = Some("Pairing stopped.".into());
            });
            return Err("pairing stopped".into());
        }
        if Instant::now() >= deadline {
            set_requester(inner, generation, |req| {
                req.status = "failed".into();
                req.error = Some("Pairing timed out waiting for approval.".into());
            });
            let _ = cipher.send(&mut conn, &json!({ "t": "reject", "reason": "timeout" }));
            return Err("pairing timed out".into());
        }
        let snapshot = {
            let state = inner.state();
            state
                .requester
                .as_ref()
                .filter(|req| req.generation == generation)
                .map(|req| (req.approved, req.rejected, req.cancelled, req.status.clone()))
        };
        let Some((approved, rejected, cancelled, status)) = snapshot else {
            return Err("pairing cancelled".into());
        };
        if cancelled || status == "cancelled" {
            let _ = cipher.send(&mut conn, &json!({ "t": "reject" }));
            return Err("pairing cancelled".into());
        }
        if rejected || status == "rejected" {
            let _ = cipher.send(&mut conn, &json!({ "t": "reject" }));
            return Err("pairing rejected".into());
        }
        if approved && !approved_sent {
            cipher.send(&mut conn, &json!({ "t": "approve" }))?;
            approved_sent = true;
            set_requester(inner, generation, |req| {
                if req.status == "pending" {
                    req.status = "waiting_other".into();
                }
            });
        }
        if approved && peer_approved {
            let record = PairedRecord {
                id: peer.id.clone(),
                name: peer.name.clone(),
                public_key: acceptor_public.clone(),
                fingerprint: peer.fingerprint.clone(),
                address: peer.address.clone(),
                paired_at: now_ms(),
                last_seen: now_ms(),
            };
            record_paired(inner, record);
            let _ = cipher.send(&mut conn, &json!({ "t": "paired" }));
            set_requester(inner, generation, |req| {
                req.status = "paired".into();
                req.error = None;
            });
            let _ = conn.read_frame(MAX_ENC_FRAME, Instant::now() + Duration::from_millis(500));
            return Ok(());
        }
        match conn.read_frame(MAX_ENC_FRAME, Instant::now() + POLL_TIMEOUT) {
            Ok(FrameEvent::Timeout) => continue,
            Ok(FrameEvent::Closed) => {
                set_requester(inner, generation, |req| {
                    req.status = "failed".into();
                    req.error = Some("The other device closed the pairing connection.".into());
                });
                return Err("peer closed during approval".into());
            }
            Ok(FrameEvent::Frame(line)) => {
                let frame: Value = serde_json::from_slice(&line)
                    .map_err(|_| "invalid encrypted frame".to_string())?;
                let payload = cipher.receive(&frame).map_err(|error| {
                    set_requester(inner, generation, |req| {
                        req.status = "failed".into();
                        req.error = Some("Encrypted pairing message failed verification.".into());
                    });
                    error
                })?;
                match payload.get("t").and_then(Value::as_str) {
                    Some("approve") => peer_approved = true,
                    Some("reject") => {
                        set_requester(inner, generation, |req| {
                            req.status = "rejected".into();
                            req.error = Some("The other device rejected the pairing.".into());
                        });
                        return Err("peer rejected pairing".into());
                    }
                    Some("paired") => {}
                    _ => {}
                }
            }
            Err(error) => {
                set_requester(inner, generation, |req| {
                    req.status = "failed".into();
                    req.error = Some("The other device disconnected.".into());
                });
                return Err(error);
            }
        }
    }
}

fn pair_failure_message(frame: &Value) -> String {
    match frame.get("reason").and_then(Value::as_str) {
        Some("locked") => "Too many wrong code attempts. Try again shortly.".into(),
        Some("invalid_code") => "The pairing code is wrong or expired.".into(),
        _ => frame
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "The pairing code is wrong or expired.".into()),
    }
}

fn record_paired(inner: &Arc<Inner>, record: PairedRecord) {
    {
        let mut state = inner.state();
        if let Some(existing) = state.devices.iter_mut().find(|device| device.id == record.id) {
            *existing = record.clone();
        } else {
            state.devices.push(record.clone());
        }
        let runtime = state.runtime.entry(record.id.clone()).or_default();
        runtime.session = None;
        runtime.had_session = false;
        runtime.last_disconnect_at = None;
        runtime.attempting = false;
        runtime.last_attempt_at = None;
        runtime.telemetry = None;
        runtime.os_name = None;
        runtime.version = None;
        runtime.error = None;
        inner.persist_devices_locked(&state);
    }
    eprintln!(
        "helmr-host: paired device id={} name={} address={}",
        record.id, record.name, record.address
    );
    inner.start_supervisor();
}

// ---------------------------------------------------------------------------------------------
// Paired E2EE sessions and telemetry

#[derive(Serialize)]
struct SessionTranscript<'a> {
    v: u8,
    initiator_id: &'a str,
    target_id: &'a str,
    initiator_ephemeral: &'a str,
    initiator_nonce: &'a str,
    initiator_session_port: u16,
    responder_id: &'a str,
    responder_ephemeral: &'a str,
    responder_nonce: &'a str,
    responder_session_port: u16,
}

fn session_keys(
    shared: [u8; 32],
    transcript_json: &[u8],
) -> Result<(SessionCipher, SessionCipher), String> {
    let transcript = sha256(transcript_json);
    let salt = sha256(&[b"helmr-lan-session-salt-v1".as_slice(), &transcript].concat());
    let init_key = hkdf32(
        &shared,
        &salt,
        &[b"helmr-lan-session-init2resp-v1".as_slice(), &transcript].concat(),
    )?;
    let resp_key = hkdf32(
        &shared,
        &salt,
        &[b"helmr-lan-session-resp2init-v1".as_slice(), &transcript].concat(),
    )?;
    Ok((
        SessionCipher::new(init_key, resp_key, "initiator", "responder")?,
        SessionCipher::new(resp_key, init_key, "responder", "initiator")?,
    ))
}

fn handle_session_inbound(
    inner: Arc<Inner>,
    stream: TcpStream,
    peer_addr: SocketAddr,
) -> Result<(), String> {
    let mut conn = Conn::new(stream)?;
    let hello = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if hello.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION as u64)
        || hello.get("type").and_then(Value::as_str) != Some("session_hello")
    {
        return Err("unexpected session hello".into());
    }
    let initiator_id =
        hello.get("deviceId").and_then(Value::as_str).unwrap_or_default().to_string();
    if initiator_id.is_empty()
        || hello.get("targetId").and_then(Value::as_str) != Some(inner.identity.id.as_str())
    {
        return Err("session target mismatch".into());
    }
    let initiator_eph =
        hello.get("ephemeral").and_then(Value::as_str).unwrap_or_default().to_string();
    let initiator_nonce =
        hello.get("nonce").and_then(Value::as_str).unwrap_or_default().to_string();
    let initiator_port = hello.get("listenPort").and_then(Value::as_u64).unwrap_or(0) as u16;
    let signature = hello.get("signature").and_then(Value::as_str).unwrap_or_default().to_string();
    if initiator_port == 0
        || hex_decode(&initiator_eph).map(|b| b.len()) != Ok(65)
        || hex_decode(&initiator_nonce).map(|b| b.len()) != Ok(16)
    {
        return Err("invalid session hello fields".into());
    }
    let record = {
        let state = inner.state();
        state.devices.iter().find(|device| device.id == initiator_id).cloned()
    };
    let Some(record) = record else { return Err("unknown device".into()) };
    let public = hex_decode(&record.public_key)?;
    if !verify_signed_message(
        &public,
        "helmr-lan-session-hello-v1",
        &[
            &initiator_id,
            &inner.identity.id,
            &initiator_eph,
            &initiator_nonce,
            &initiator_port.to_string(),
        ],
        &signature,
    ) {
        return Err("session hello signature invalid".into());
    }
    if !session_slot_free(&inner, &initiator_id) {
        return Err("device already has an active session".into());
    }
    let rng = SystemRandom::new();
    let responder_eph = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "ephemeral key generation failed".to_string())?;
    let responder_eph_pub = ephemeral_public(&responder_eph)?;
    let responder_nonce = random_hex(16)?;
    let listen_port = inner.session_port_ensure()?;
    let transcript = SessionTranscript {
        v: PROTOCOL_VERSION,
        initiator_id: &initiator_id,
        target_id: &inner.identity.id,
        initiator_ephemeral: &initiator_eph,
        initiator_nonce: &initiator_nonce,
        initiator_session_port: initiator_port,
        responder_id: &inner.identity.id,
        responder_ephemeral: &hex_encode(&responder_eph_pub),
        responder_nonce: &responder_nonce,
        responder_session_port: listen_port,
    };
    let transcript_json = serde_json::to_vec(&transcript).map_err(|e| e.to_string())?;
    let transcript_hash = hex_encode(&sha256(&transcript_json));
    let signature = sign_message(
        &inner.identity.key_pair,
        "helmr-lan-session-challenge-v1",
        &[&transcript_hash],
    )?;
    conn.write_json(&json!({
        "v": PROTOCOL_VERSION,
        "type": "session_challenge",
        "deviceId": inner.identity.id,
        "ephemeral": hex_encode(&responder_eph_pub),
        "nonce": responder_nonce,
        "listenPort": listen_port,
        "signature": signature,
    }))?;
    let initiator_eph_bytes = hex_decode(&initiator_eph)?;
    let shared = ecdh_shared(responder_eph, &initiator_eph_bytes)?;
    let (_init_cipher, mut cipher) = session_keys(shared, &transcript_json)?;
    // Bind the session to the responder's fresh challenge before trusting the hello: only the
    // holder of the initiator ephemeral key can answer with a valid encrypted confirmation, so
    // a replayed session_hello cannot overwrite the paired address or claim the session slot.
    let confirm_frame = match conn.read_frame(MAX_ENC_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)? {
        FrameEvent::Frame(line) => serde_json::from_slice::<Value>(&line)
            .map_err(|_| "invalid encrypted frame".to_string())?,
        FrameEvent::Timeout => return Err("session confirmation timed out".into()),
        FrameEvent::Closed => return Err("session confirmation closed".into()),
    };
    let confirm = cipher
        .receive(&confirm_frame)
        .map_err(|error| format!("session confirmation failed: {error}"))?;
    if confirm.get("t").and_then(Value::as_str) != Some("session_confirm")
        || confirm.get("challenge").and_then(Value::as_str) != Some(responder_nonce.as_str())
    {
        return Err("session confirmation invalid".into());
    }
    let peer_address = format!("{}:{initiator_port}", peer_addr.ip());
    {
        let mut state = inner.state();
        if let Some(device) = state.devices.iter_mut().find(|device| device.id == initiator_id) {
            device.address = peer_address.clone();
        }
        inner.persist_devices_locked(&state);
    }
    run_session(inner, record, peer_address, &mut conn, &mut cipher)
}

fn session_slot_free(inner: &Arc<Inner>, device_id: &str) -> bool {
    let state = inner.state();
    state.runtime.get(device_id).is_none_or(|runtime| runtime.session.is_none())
}

fn connect_session(inner: &Arc<Inner>, device: &PairedRecord) -> Result<(), String> {
    let address: SocketAddr =
        device.address.parse().map_err(|_| "invalid paired address".to_string())?;
    parse_lan_ipv4(address.ip())?;
    let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(|error| format!("connect {} failed: {error}", device.address))?;
    let mut conn = Conn::new(stream)?;
    let rng = SystemRandom::new();
    let initiator_eph = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "ephemeral key generation failed".to_string())?;
    let initiator_eph_pub = ephemeral_public(&initiator_eph)?;
    let initiator_nonce = random_hex(16)?;
    let listen_port = inner.session_port_ensure()?;
    let signature = sign_message(
        &inner.identity.key_pair,
        "helmr-lan-session-hello-v1",
        &[
            &inner.identity.id,
            &device.id,
            &hex_encode(&initiator_eph_pub),
            &initiator_nonce,
            &listen_port.to_string(),
        ],
    )?;
    conn.write_json(&json!({
        "v": PROTOCOL_VERSION,
        "type": "session_hello",
        "deviceId": inner.identity.id,
        "targetId": device.id,
        "ephemeral": hex_encode(&initiator_eph_pub),
        "nonce": initiator_nonce,
        "listenPort": listen_port,
        "signature": signature,
    }))?;
    let challenge = conn.read_json(MAX_PLAIN_FRAME, Instant::now() + HANDSHAKE_TIMEOUT)?;
    if challenge.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION as u64)
        || challenge.get("type").and_then(Value::as_str) != Some("session_challenge")
        || challenge.get("deviceId").and_then(Value::as_str) != Some(device.id.as_str())
    {
        return Err("invalid session challenge".into());
    }
    let responder_eph =
        challenge.get("ephemeral").and_then(Value::as_str).unwrap_or_default().to_string();
    let responder_nonce =
        challenge.get("nonce").and_then(Value::as_str).unwrap_or_default().to_string();
    let responder_port = challenge.get("listenPort").and_then(Value::as_u64).unwrap_or(0) as u16;
    let signature =
        challenge.get("signature").and_then(Value::as_str).unwrap_or_default().to_string();
    if responder_port == 0
        || hex_decode(&responder_eph).map(|b| b.len()) != Ok(65)
        || hex_decode(&responder_nonce).map(|b| b.len()) != Ok(16)
    {
        return Err("invalid session challenge fields".into());
    }
    let transcript = SessionTranscript {
        v: PROTOCOL_VERSION,
        initiator_id: &inner.identity.id,
        target_id: &device.id,
        initiator_ephemeral: &hex_encode(&initiator_eph_pub),
        initiator_nonce: &initiator_nonce,
        initiator_session_port: listen_port,
        responder_id: &device.id,
        responder_ephemeral: &responder_eph,
        responder_nonce: &responder_nonce,
        responder_session_port: responder_port,
    };
    let transcript_json = serde_json::to_vec(&transcript).map_err(|e| e.to_string())?;
    let transcript_hash = hex_encode(&sha256(&transcript_json));
    let public = hex_decode(&device.public_key)?;
    if !verify_signed_message(
        &public,
        "helmr-lan-session-challenge-v1",
        &[&transcript_hash],
        &signature,
    ) {
        return Err("session challenge signature invalid".into());
    }
    let responder_eph_bytes = hex_decode(&responder_eph)?;
    let shared = ecdh_shared(initiator_eph, &responder_eph_bytes)?;
    let (mut cipher, _resp_cipher) = session_keys(shared, &transcript_json)?;
    // Prove possession of the fresh initiator ephemeral key by answering the responder's
    // challenge before the session runs (the responder requires this confirmation).
    cipher.send(&mut conn, &json!({ "t": "session_confirm", "challenge": responder_nonce }))?;
    run_session(inner.clone(), device.clone(), device.address.clone(), &mut conn, &mut cipher)
}

fn local_telemetry_payload(identity: &Identity) -> Value {
    let local = remote_status::local_device();
    let os_name = local.as_ref().and_then(|value| value.get("osName")).and_then(Value::as_str);
    let snapshot =
        local.as_ref().and_then(|value| value.get("snapshot")).cloned().unwrap_or(Value::Null);
    json!({
        "t": "telemetry",
        "name": identity.name,
        "version": env!("CARGO_PKG_VERSION"),
        "osName": os_name,
        "snapshot": snapshot,
    })
}

fn update_runtime_telemetry(inner: &Inner, device_id: &str, payload: &Value) {
    let now = now_ms();
    let snapshot = payload.get("snapshot").cloned().filter(|value| value.is_object());
    let os_name = payload.get("osName").and_then(Value::as_str).map(|s| sanitize(s, 64));
    let version = payload.get("version").and_then(Value::as_str).map(|s| sanitize(s, 32));
    let name = payload.get("name").and_then(Value::as_str).map(|s| sanitize(s, 64));
    let mut state = inner.state();
    if let Some(record) = state.devices.iter_mut().find(|device| device.id == device_id) {
        record.last_seen = now;
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            record.name = name;
        }
    } else {
        return;
    }
    let runtime = state.runtime.entry(device_id.to_string()).or_default();
    runtime.telemetry = snapshot;
    runtime.os_name = os_name;
    runtime.version = version;
    runtime.error = None;
    inner.persist_devices_locked(&state);
}

fn remove_paired_local(inner: &Arc<Inner>, device_id: &str) {
    let empty = {
        let mut state = inner.state();
        state.devices.retain(|device| device.id != device_id);
        state.runtime.remove(device_id);
        inner.persist_devices_locked(&state);
        state.devices.is_empty()
    };
    eprintln!("helmr-host: removed paired device id={device_id}");
    if empty {
        inner.stop_listener();
    }
}

fn run_session(
    inner: Arc<Inner>,
    device: PairedRecord,
    peer_address: String,
    conn: &mut Conn,
    cipher: &mut SessionCipher,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<SessionCmd>();
    let session_id = {
        let mut state = inner.state();
        if state.devices.iter().all(|known| known.id != device.id) {
            return Err("device is no longer paired".into());
        }
        if state.runtime.get(&device.id).is_some_and(|runtime| runtime.session.is_some()) {
            return Err("device already has an active session".into());
        }
        let id = state.next_session_id;
        state.next_session_id = id.saturating_add(1);
        let runtime = state.runtime.entry(device.id.clone()).or_default();
        runtime.session = Some(SessionControl { id, tx });
        runtime.had_session = true;
        runtime.last_disconnect_at = None;
        runtime.attempting = false;
        runtime.error = None;
        id
    };
    eprintln!("helmr-host: paired session connected id={} address={}", device.id, peer_address);
    let mut seq_ok = true;
    let send_telemetry = |conn: &mut Conn, cipher: &mut SessionCipher| -> Result<(), String> {
        cipher.send(conn, &local_telemetry_payload(&inner.identity))
    };
    let result = (|| -> Result<(), String> {
        send_telemetry(conn, cipher)?;
        let mut last_send = Instant::now();
        let mut ping_sent: Option<(String, Instant)> = None;
        loop {
            if inner.stop.load(Ordering::SeqCst) {
                break;
            }
            while let Ok(command) = rx.try_recv() {
                match command {
                    SessionCmd::Ping => {
                        let nonce = random_hex(8)?;
                        cipher.send(conn, &json!({ "t": "ping", "nonce": nonce }))?;
                        ping_sent = Some((nonce, Instant::now()));
                    }
                    SessionCmd::Unpair => {
                        let _ = cipher.send(conn, &json!({ "t": "unpair" }));
                        // Wait briefly for the peer's encrypted acknowledgement so the remote
                        // record is removed before this socket closes (avoids a Windows RST).
                        let deadline = Instant::now() + Duration::from_millis(800);
                        while Instant::now() < deadline {
                            match conn.read_frame(
                                MAX_ENC_FRAME,
                                Instant::now() + Duration::from_millis(100),
                            ) {
                                Ok(FrameEvent::Frame(line)) => {
                                    if let Ok(frame) = serde_json::from_slice::<Value>(&line)
                                        && let Ok(payload) = cipher.receive(&frame)
                                        && payload.get("t").and_then(Value::as_str)
                                            == Some("unpair_ack")
                                    {
                                        break;
                                    }
                                }
                                Ok(FrameEvent::Timeout) => continue,
                                _ => break,
                            }
                        }
                        return Ok(());
                    }
                    SessionCmd::Close => return Ok(()),
                    SessionCmd::SendMessage { message_id, text } => {
                        cipher.send(
                            conn,
                            &json!({ "t": "bot_message", "messageId": message_id, "text": text }),
                        )?;
                    }
                    SessionCmd::SendReply { inbound_id, message_id, text } => {
                        cipher.send(
                            conn,
                            &json!({
                                "t": "bot_reply",
                                "inboundId": inbound_id,
                                "messageId": message_id,
                                "text": text,
                            }),
                        )?;
                    }
                }
            }
            if last_send.elapsed() >= HEARTBEAT_INTERVAL {
                send_telemetry(conn, cipher)?;
                last_send = Instant::now();
            }
            match conn.read_frame(MAX_ENC_FRAME, Instant::now() + POLL_TIMEOUT) {
                Ok(FrameEvent::Timeout) => continue,
                Ok(FrameEvent::Closed) => break,
                Ok(FrameEvent::Frame(line)) => {
                    let frame: Value = serde_json::from_slice(&line)
                        .map_err(|_| "invalid encrypted frame".to_string())?;
                    let payload = cipher.receive(&frame)?;
                    match payload.get("t").and_then(Value::as_str) {
                        Some("telemetry") => update_runtime_telemetry(&inner, &device.id, &payload),
                        Some("hello_ack") => update_runtime_telemetry(&inner, &device.id, &payload),
                        Some("ping") => {
                            if let Some(nonce) = payload.get("nonce").and_then(Value::as_str) {
                                let _ = cipher.send(conn, &json!({ "t": "pong", "nonce": nonce }));
                            }
                        }
                        Some("pong") => {
                            if let Some((nonce, sent)) = &ping_sent
                                && payload.get("nonce").and_then(Value::as_str)
                                    == Some(nonce.as_str())
                            {
                                let latency = sent.elapsed().as_millis() as u64;
                                let mut state = inner.state();
                                if let Some(runtime) = state.runtime.get_mut(&device.id) {
                                    runtime.latency_ms = Some(latency);
                                }
                                ping_sent = None;
                            }
                        }
                        Some("unpair") => {
                            let _ = cipher.send(conn, &json!({ "t": "unpair_ack" }));
                            let _ = conn.writer.flush();
                            thread::sleep(Duration::from_millis(40));
                            remove_paired_local(&inner, &device.id);
                            return Ok(());
                        }
                        Some("bot_message") => {
                            let handler = inner
                                .message_handler
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone();
                            let message_id =
                                payload.get("messageId").and_then(Value::as_str).unwrap_or("");
                            let result = match handler {
                                Some(handler) => handler(&device.id, &payload),
                                None => Err("inbound store is unavailable".into()),
                            };
                            match result {
                                Ok(answer) => {
                                    let mut ack = json!({
                                        "t": "bot_message_ack",
                                        "messageId": message_id,
                                    });
                                    if let (Some(target), Some(source)) =
                                        (ack.as_object_mut(), answer.as_object())
                                    {
                                        for (key, value) in source {
                                            target.insert(key.clone(), value.clone());
                                        }
                                    }
                                    cipher.send(conn, &ack)?;
                                }
                                Err(error) => {
                                    let error = error.chars().take(180).collect::<String>();
                                    cipher.send(
                                        conn,
                                        &json!({
                                            "t": "bot_message_nack",
                                            "messageId": message_id,
                                            "error": error,
                                        }),
                                    )?;
                                }
                            }
                        }
                        Some("bot_message_ack") | Some("bot_message_nack") | Some("bot_reply") => {
                            let handler = inner
                                .message_handler
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone();
                            if let Some(handler) = handler
                                && let Err(error) = handler(&device.id, &payload)
                            {
                                eprintln!(
                                    "helmr-host: paired session message handler error id={} kind={} error={}",
                                    device.id,
                                    payload.get("t").and_then(Value::as_str).unwrap_or("?"),
                                    error
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Err(error) => {
                    seq_ok = false;
                    return Err(error);
                }
            }
        }
        Ok(())
    })();
    let mut state = inner.state();
    if let Some(runtime) = state.runtime.get_mut(&device.id)
        && runtime.session.as_ref().is_some_and(|session| session.id == session_id)
    {
        runtime.session = None;
        runtime.last_disconnect_at = Some(now_ms());
        if let Err(error) = &result {
            runtime.error = Some(error.clone());
        }
    }
    drop(state);
    eprintln!(
        "helmr-host: paired session ended id={} result={} seqOk={seq_ok}",
        device.id,
        if result.is_ok() { "closed" } else { "error" }
    );
    result
}

// ---------------------------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("helmr-device-pair-{name}-{}", random_hex(6).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        check()
    }

    fn accept_status(service: &DevicePairing) -> Value {
        service.status()["accept"].clone()
    }

    fn requester_status(service: &DevicePairing) -> Value {
        service.status()["requester"].clone()
    }

    fn devices(service: &DevicePairing) -> Vec<Value> {
        service.devices_list()["devices"].as_array().cloned().unwrap_or_default()
    }

    fn signed_discovery_announce(
        key_pair: &EcdsaKeyPair,
        public_key_hex: &str,
        fingerprint: &str,
        nonce: &str,
        device_id: &str,
        name: &str,
        address: &str,
        session_port: u16,
        ttl_remaining_ms: u64,
        version: &str,
    ) -> Value {
        let session_port_text = session_port.to_string();
        let ttl_text = ttl_remaining_ms.to_string();
        let signature = sign_message(
            key_pair,
            "helmr-lan-discovery-announce-v1",
            &[nonce, device_id, name, fingerprint, address, &session_port_text, &ttl_text, version],
        )
        .unwrap();
        json!({
            "magic": "helmr-pair-announce-v1",
            "v": PROTOCOL_VERSION,
            "nonce": nonce,
            "deviceId": device_id,
            "name": name,
            "fingerprint": fingerprint,
            "publicKey": public_key_hex,
            "address": address,
            "sessionPort": session_port,
            "ttlRemainingMs": ttl_remaining_ms,
            "version": version,
            "signature": signature,
        })
    }

    #[test]
    fn identity_persists_and_fingerprint_is_stable() {
        let dir = temp_dir("identity");
        let first = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::LOCALHOST));
        let first_id = first.status()["local"]["id"].as_str().unwrap().to_string();
        let first_fp = first.status()["local"]["fingerprint"].as_str().unwrap().to_string();
        assert!(first_fp.contains(' '));
        drop(first);
        let second = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::LOCALHOST));
        assert_eq!(second.status()["local"]["id"], first_id);
        assert_eq!(second.status()["local"]["fingerprint"], first_fp);
        second.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_code_is_rejected_and_five_wrong_attempts_lock_out() {
        let mut attempts = HashMap::new();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let now = 1_000_000u64;
        for _ in 0..4 {
            assert!(!Inner::record_failure_locked(&mut attempts, ip, now));
        }
        assert!(Inner::record_failure_locked(&mut attempts, ip, now));
        assert!(Inner::is_blocked_locked(&mut attempts, ip, now + 1));
        assert!(!Inner::is_blocked_locked(&mut attempts, ip, now + LOCKOUT_MS));
    }

    #[test]
    fn code_expires_after_ttl() {
        let dir = temp_dir("expire");
        let accepting = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::LOCALHOST));
        let status = accepting.start_accept_on(1, Ipv4Addr::LOCALHOST, 0).unwrap();
        assert_eq!(status["accept"]["status"], "waiting");
        assert_eq!(status["accept"]["code"].as_str().unwrap().len(), 6);
        assert!(
            wait_until(Duration::from_secs(3), || accept_status(&accepting)["status"] == "expired")
        );
        assert_eq!(accept_status(&accepting)["code"], "");
        accepting.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn full_pairing_mutual_approval_telemetry_ping_and_unpair() {
        let dir_a = temp_dir("a");
        let dir_b = temp_dir("b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, 0).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, code, None).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            accept_status(&accepting)["status"] == "pending"
                && requester_status(&requesting)["status"] == "pending"
        }));
        // Both sides must approve before anything is persisted.
        accepting.approve();
        assert!(devices(&accepting).is_empty() && devices(&requesting).is_empty());
        requesting.approve();
        assert!(wait_until(Duration::from_secs(5), || {
            accept_status(&accepting)["status"] == "paired"
                && requester_status(&requesting)["status"] == "paired"
        }));
        assert_eq!(devices(&accepting).len(), 1);
        assert_eq!(devices(&requesting).len(), 1);
        assert!(wait_until(Duration::from_secs(8), || {
            devices(&accepting)[0]["state"] == "connected"
                && devices(&requesting)[0]["state"] == "connected"
        }));
        // Real telemetry arrives over the authenticated E2EE session.
        assert!(wait_until(Duration::from_secs(5), || {
            devices(&accepting)[0]["telemetry"].is_object()
                && devices(&requesting)[0]["telemetry"].is_object()
        }));
        let telemetry = &devices(&accepting)[0]["telemetry"];
        assert!(telemetry["cpu"]["count"].as_u64().unwrap_or(0) > 0);
        assert!(telemetry["memory"]["totalBytes"].as_u64().unwrap_or(0) > 0);
        assert!(!telemetry["disks"].as_array().unwrap().is_empty());
        accepting.device_status(true);
        assert!(wait_until(Duration::from_secs(2), || {
            devices(&accepting)[0]["latencyMs"].is_number()
        }));
        // Unpair removes the record on both sides and closes links.
        let device_id = devices(&accepting)[0]["id"].as_str().unwrap().to_string();
        accepting.unpair(&device_id);
        assert!(wait_until(Duration::from_secs(3), || {
            devices(&accepting).is_empty() && devices(&requesting).is_empty()
        }));
        accepting.shutdown();
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn wrong_code_fails_and_does_not_pair() {
        let dir_a = temp_dir("wrong-a");
        let dir_b = temp_dir("wrong-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(10, Ipv4Addr::LOCALHOST, 0).unwrap();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, "000000".into(), None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            requester_status(&requesting)["status"] == "failed"
        }));
        assert!(requester_status(&requesting)["error"].as_str().unwrap().contains("wrong"));
        assert!(devices(&accepting).is_empty() && devices(&requesting).is_empty());
        accepting.shutdown();
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn rejected_approval_cleans_up_and_never_registers() {
        let dir_a = temp_dir("reject-a");
        let dir_b = temp_dir("reject-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(10, Ipv4Addr::LOCALHOST, 0).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, code, None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            accept_status(&accepting)["status"] == "pending"
                && requester_status(&requesting)["status"] == "pending"
        }));
        accepting.reject();
        assert!(wait_until(Duration::from_secs(4), || {
            accept_status(&accepting)["status"] == "rejected"
                && requester_status(&requesting)["status"] == "rejected"
        }));
        assert!(devices(&accepting).is_empty() && devices(&requesting).is_empty());
        accepting.shutdown();
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn wrong_code_lockout_blocks_ip_and_keeps_window_open() {
        let dir_a = temp_dir("lock-a");
        let dir_b = temp_dir("lock-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, 0).unwrap();
        let real_code = started["accept"]["code"].as_str().unwrap().to_string();
        let bad = if real_code == "000000" { "111111" } else { "000000" };
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        for _ in 0..MAX_ATTEMPTS {
            requesting.connect_to(addr, bad.to_string(), None).unwrap();
            assert!(wait_until(Duration::from_secs(4), || {
                requester_status(&requesting)["status"] == "failed"
            }));
        }
        // The locked IP is still refused, but the pairing window stays open with its code for
        // other peers instead of being torn down.
        requesting.connect_to(addr, bad.to_string(), None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            requester_status(&requesting)["status"] == "failed"
        }));
        let error = requester_status(&requesting)["error"].as_str().unwrap_or("").to_string();
        assert!(error.contains("Too many wrong code"), "{error}");
        let status = accept_status(&accepting);
        assert_eq!(status["status"], "waiting", "lockout must not close the window: {status}");
        assert_eq!(status["code"], json!(real_code), "window code must stay live: {status}");
        assert!(devices(&accepting).is_empty() && devices(&requesting).is_empty());
        let mut attempts = HashMap::new();
        let locked_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let other_ip: IpAddr = "127.0.0.2".parse().unwrap();
        for _ in 0..MAX_ATTEMPTS {
            Inner::record_failure_locked(&mut attempts, locked_ip, 1_000);
        }
        assert!(Inner::is_blocked_locked(&mut attempts, locked_ip, 1_001));
        assert!(!Inner::is_blocked_locked(&mut attempts, other_ip, 1_001));
        assert!(!Inner::is_blocked_locked(&mut attempts, locked_ip, 1_000 + LOCKOUT_MS));
        accepting.shutdown();
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn peer_gone_before_approval_cleans_up() {
        let dir_a = temp_dir("gone-a");
        let dir_b = temp_dir("gone-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, 0).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, code, None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            requester_status(&requesting)["status"] == "pending"
        }));
        requesting.shutdown();
        assert!(wait_until(Duration::from_secs(3), || {
            accept_status(&accepting)["status"] == "failed"
        }));
        assert!(devices(&accepting).is_empty() && devices(&requesting).is_empty());
        accepting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn unreachable_peer_reports_honest_failure() {
        let dir = temp_dir("unreachable");
        let requesting = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::LOCALHOST));
        // Reserve a port then close it so nothing listens there.
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let _ =
            requesting.connect_to(SocketAddr::from(([127, 0, 0, 1], port)), "123456".into(), None);
        assert!(wait_until(Duration::from_secs(6), || {
            requester_status(&requesting)["status"] == "failed"
        }));
        let error = requester_status(&requesting)["error"].as_str().unwrap_or("").to_string();
        assert!(error.contains("Could not reach") || error.contains("Firewall"), "{error}");
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_restart_goes_offline_then_reconnects() {
        let dir_a = temp_dir("reconn-a");
        let dir_b = temp_dir("reconn-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, 0).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, code, None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            accept_status(&accepting)["status"] == "pending"
                && requester_status(&requesting)["status"] == "pending"
        }));
        accepting.approve();
        requesting.approve();
        assert!(wait_until(Duration::from_secs(6), || {
            accept_status(&accepting)["status"] == "paired"
                && requester_status(&requesting)["status"] == "paired"
        }));
        assert!(wait_until(Duration::from_secs(8), || {
            devices(&accepting)[0]["state"] == "connected"
                && devices(&requesting)[0]["state"] == "connected"
        }));
        let peer_id = devices(&accepting)[0]["id"].as_str().unwrap().to_string();
        requesting.shutdown();
        assert!(wait_until(Duration::from_secs(2), || {
            let state = devices(&accepting)[0]["state"].as_str().unwrap_or("").to_string();
            state == "reconnecting" || state == "offline"
        }));
        assert!(wait_until(Duration::from_secs(9), || {
            devices(&accepting)[0]["state"] == "offline"
        }));
        let restarting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        assert!(wait_until(Duration::from_secs(10), || {
            devices(&accepting)[0]["state"] == "connected"
                && devices(&restarting)[0]["state"] == "connected"
        }));
        assert!(wait_until(Duration::from_secs(4), || {
            devices(&accepting)[0]["telemetry"].is_object()
        }));
        accepting.unpair(&peer_id);
        assert!(wait_until(Duration::from_secs(3), || {
            devices(&accepting).is_empty() && devices(&restarting).is_empty()
        }));
        accepting.shutdown();
        restarting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn e2ee_round_trip_rejects_tamper_and_replay() {
        let rng = SystemRandom::new();
        let a = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let b = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let a_pub = ephemeral_public(&a).unwrap();
        let b_pub = ephemeral_public(&b).unwrap();
        let a_shared = ecdh_shared(a, &b_pub).unwrap();
        let b_shared = ecdh_shared(b, &a_pub).unwrap();
        assert_eq!(a_shared, b_shared);
        let transcript = br#"{"v":1}"#;
        let (mut init, mut resp) = session_keys(a_shared, transcript).unwrap();
        let frame = init.seal_payload(&json!({ "t": "telemetry", "seq": 1 })).unwrap();
        let opened = resp.open_payload(&frame).unwrap();
        assert_eq!(opened["t"], "telemetry");
        assert!(resp.open_payload(&frame).is_err());
        let frame2 = init.seal_payload(&json!({ "t": "telemetry", "seq": 2 })).unwrap();
        let mut tampered = frame2.clone();
        let mut data = hex_decode(tampered["data"].as_str().unwrap()).unwrap();
        data[0] ^= 0x80;
        tampered["data"] = json!(hex_encode(&data));
        assert!(resp.open_payload(&tampered).is_err());
        assert_eq!(resp.open_payload(&frame2).unwrap()["seq"], 2);
        let keys = derive_pair_keys(a_shared, transcript, "123456").unwrap();
        let wrong = derive_pair_keys(a_shared, transcript, "654321").unwrap();
        assert_ne!(keys.requester_proof, wrong.requester_proof);
        let mut changed_transcript = transcript.to_vec();
        changed_transcript.push(b'x');
        let changed = derive_pair_keys(a_shared, &changed_transcript, "123456").unwrap();
        assert_ne!(keys.sas, changed.sas);
    }

    #[test]
    fn discovery_ignores_self_port_reset_and_collects_remote_announce() {
        // Two-PC case: the requester's own bind IP has no discovery listener, so its self-unicast
        // probe gets ICMP port unreachable (WSAECONNRESET on Windows). A real peer on another
        // address still answers the broadcast, so discovery must keep listening instead of
        // treating the reset as fatal.
        let dir = temp_dir("discover-reset");
        let requester = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::new(127, 0, 0, 2)));
        let port = {
            let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let responder = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 3], port))).unwrap();
        let (pkcs8, public) = generate_identity_keypair().unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &pkcs8,
            &SystemRandom::new(),
        )
        .unwrap();
        let public_hex = hex_encode(&public);
        let fingerprint = format_fingerprint(&fingerprint_bytes(&public));
        let responder_thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let Ok((len, source)) = responder.recv_from(&mut buf) else { continue };
                let Ok(request) = serde_json::from_slice::<Value>(&buf[..len]) else { continue };
                if request.get("magic").and_then(Value::as_str) != Some("helmr-pair-discover-v1") {
                    continue;
                }
                let Some(nonce) = request.get("nonce").and_then(Value::as_str) else { continue };
                // Reply after the requester's self-unicast ICMP reset would already have arrived.
                thread::sleep(Duration::from_millis(250));
                let announce = signed_discovery_announce(
                    &key_pair,
                    &public_hex,
                    &fingerprint,
                    nonce,
                    "dev-remote-peer",
                    "Remote PC",
                    "127.0.0.3:55555",
                    55556,
                    10_000,
                    "test",
                );
                let _ = responder.send_to(&serde_json::to_vec(&announce).unwrap(), source);
                break;
            }
        });
        let result = requester.discover_on(Ipv4Addr::new(127, 0, 0, 2), port, 1500);
        responder_thread.join().unwrap();
        let peers = result["peers"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            result["error"],
            Value::Null,
            "discovery must not abort on self-port reset: {result}"
        );
        assert_eq!(peers.len(), 1, "remote announce must be collected: {result}");
        assert_eq!(peers[0]["id"], "dev-remote-peer");
        assert_eq!(peers[0]["address"], "127.0.0.3:55555");
        requester.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn silent_peer_does_not_stall_discovery_or_accept() {
        let dir_a = temp_dir("silent-a");
        let dir_b = temp_dir("silent-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let discover_port = {
            let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, discover_port).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let accept_addr: SocketAddr =
            started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        // A silent peer connects and sends nothing. The old accept loop blocked inside this
        // handshake for the whole handshake timeout before polling discovery/accept again.
        let silent = TcpStream::connect(accept_addr).unwrap();
        thread::sleep(Duration::from_millis(200));
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.set_read_timeout(Some(Duration::from_millis(1_200))).unwrap();
        let nonce = "0102030405060708";
        let request = json!({
            "magic": "helmr-pair-discover-v1",
            "v": PROTOCOL_VERSION,
            "nonce": nonce,
            "deviceId": "dev-probe",
            "name": "Probe",
        })
        .to_string();
        let sent_at = Instant::now();
        probe
            .send_to(
                request.as_bytes(),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), discover_port),
            )
            .unwrap();
        let mut buf = [0u8; 2048];
        let (len, _) = probe
            .recv_from(&mut buf)
            .expect("discovery must answer while a silent peer is connected");
        assert!(
            sent_at.elapsed() < Duration::from_secs(2),
            "discovery reply took too long: {:?}",
            sent_at.elapsed()
        );
        let announce: Value = serde_json::from_slice(&buf[..len]).unwrap();
        assert_eq!(announce["magic"], "helmr-pair-announce-v1");
        assert_eq!(announce["nonce"], nonce);
        // A real peer must still be accepted and reach pending while the silent socket is held.
        requesting.connect_to(accept_addr, code, None).unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || {
                accept_status(&accepting)["status"] == "pending"
                    && requester_status(&requesting)["status"] == "pending"
            }),
            "pairing stalled behind silent peer: accept={} requester={}",
            accept_status(&accepting),
            requester_status(&requesting)
        );
        drop(silent);
        accepting.shutdown();
        requesting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn replayed_session_hello_cannot_overwrite_address_or_occupy_slot() {
        let dir_a = temp_dir("replay-a");
        let dir_b = temp_dir("replay-b");
        let accepting = DevicePairing::new_with_bind(&dir_a, Some(Ipv4Addr::LOCALHOST));
        let requesting = DevicePairing::new_with_bind(&dir_b, Some(Ipv4Addr::LOCALHOST));
        let started = accepting.start_accept_on(30, Ipv4Addr::LOCALHOST, 0).unwrap();
        let code = started["accept"]["code"].as_str().unwrap().to_string();
        let addr: SocketAddr = started["accept"]["lanAddress"].as_str().unwrap().parse().unwrap();
        requesting.connect_to(addr, code, None).unwrap();
        assert!(wait_until(Duration::from_secs(4), || {
            accept_status(&accepting)["status"] == "pending"
                && requester_status(&requesting)["status"] == "pending"
        }));
        accepting.approve();
        requesting.approve();
        assert!(wait_until(Duration::from_secs(6), || {
            accept_status(&accepting)["status"] == "paired"
                && requester_status(&requesting)["status"] == "paired"
        }));
        let b_id = requesting.inner.identity.id.clone();
        let acceptor_id = accepting.inner.identity.id.clone();
        let captured_eph =
            agreement::EphemeralPrivateKey::generate(&ECDH_P256, &SystemRandom::new()).unwrap();
        let captured_eph_pub = ephemeral_public(&captured_eph).unwrap();
        let captured_nonce = random_hex(16).unwrap();
        let captured_port = 45678u16;
        let captured_port_text = captured_port.to_string();
        let signature = sign_message(
            &requesting.inner.identity.key_pair,
            "helmr-lan-session-hello-v1",
            &[
                &b_id,
                &acceptor_id,
                &hex_encode(&captured_eph_pub),
                &captured_nonce,
                &captured_port_text,
            ],
        )
        .unwrap();
        let replayed_hello = json!({
            "v": PROTOCOL_VERSION,
            "type": "session_hello",
            "deviceId": b_id,
            "targetId": acceptor_id,
            "ephemeral": hex_encode(&captured_eph_pub),
            "nonce": captured_nonce,
            "listenPort": captured_port,
            "signature": signature,
        });
        // End the live session so the slot is free, then record the paired address.
        requesting.shutdown();
        assert!(wait_until(Duration::from_secs(6), || {
            let state = accepting.inner.state();
            state.runtime.get(&b_id).is_none_or(|runtime| runtime.session.is_none())
        }));
        let original_address = {
            let state = accepting.inner.state();
            state.devices.iter().find(|device| device.id == b_id).unwrap().address.clone()
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        attacker.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let inner_clone = accepting.inner.clone();
        let attacker_addr: SocketAddr = SocketAddr::from(([127, 0, 0, 2], 45679));
        let worker = thread::spawn(move || {
            handle_session_inbound(inner_clone, server_stream, attacker_addr)
        });
        let mut attacker_writer = attacker.try_clone().unwrap();
        let mut attacker_reader = BufReader::new(attacker);
        attacker_writer.write_all(&serde_json::to_vec(&replayed_hello).unwrap()).unwrap();
        attacker_writer.write_all(b"\n").unwrap();
        attacker_writer.flush().unwrap();
        let mut challenge_line = String::new();
        attacker_reader.read_line(&mut challenge_line).unwrap();
        let challenge: Value = serde_json::from_str(&challenge_line).unwrap();
        assert_eq!(challenge["type"], "session_challenge", "{challenge}");
        // The replayer does not hold the initiator ephemeral key, so it cannot answer the
        // challenge-bound confirmation. It must neither rewrite the paired address nor hold the
        // session slot while waiting.
        thread::sleep(Duration::from_millis(600));
        {
            let state = accepting.inner.state();
            let record = state.devices.iter().find(|device| device.id == b_id).unwrap();
            assert_eq!(
                record.address, original_address,
                "replayed session_hello overwrote the paired address"
            );
            assert!(
                state.runtime.get(&b_id).is_none_or(|runtime| runtime.session.is_none()),
                "replayed session_hello occupied the session slot"
            );
        }
        drop(attacker_writer);
        drop(attacker_reader);
        let result = worker.join().unwrap();
        assert!(result.is_err(), "unconfirmed session hello must be rejected: {result:?}");
        accepting.shutdown();
        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn discovery_rejects_unsigned_and_spoofed_announces() {
        let dir = temp_dir("discover-spoof");
        let requester = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::new(127, 0, 0, 2)));
        let port = {
            let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let responder = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 3], port))).unwrap();
        let (pkcs8, public) = generate_identity_keypair().unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &pkcs8,
            &SystemRandom::new(),
        )
        .unwrap();
        let public_hex = hex_encode(&public);
        let fingerprint = format_fingerprint(&fingerprint_bytes(&public));
        let responder_thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let Ok((len, source)) = responder.recv_from(&mut buf) else { continue };
                let Ok(request) = serde_json::from_slice::<Value>(&buf[..len]) else { continue };
                if request.get("magic").and_then(Value::as_str) != Some("helmr-pair-discover-v1") {
                    continue;
                }
                let Some(nonce) = request.get("nonce").and_then(Value::as_str) else { continue };
                let unsigned = json!({
                    "magic": "helmr-pair-announce-v1",
                    "v": PROTOCOL_VERSION,
                    "nonce": nonce,
                    "deviceId": "dev-unsigned",
                    "name": "Unsigned",
                    "fingerprint": "AAAA BBBB CCCC DDDD",
                    "address": "127.0.0.3:55555",
                    "sessionPort": 55556,
                    "ttlRemainingMs": 10_000,
                    "version": "test",
                });
                let _ = responder.send_to(&serde_json::to_vec(&unsigned).unwrap(), source);
                let spoofed = signed_discovery_announce(
                    &key_pair,
                    &public_hex,
                    &fingerprint,
                    nonce,
                    "dev-spoof",
                    "Spoof",
                    "192.168.9.9:55555",
                    55556,
                    10_000,
                    "test",
                );
                let _ = responder.send_to(&serde_json::to_vec(&spoofed).unwrap(), source);
                let mut tampered = signed_discovery_announce(
                    &key_pair,
                    &public_hex,
                    &fingerprint,
                    nonce,
                    "dev-tamper",
                    "Good Name",
                    "127.0.0.3:55555",
                    55556,
                    10_000,
                    "test",
                );
                tampered["name"] = json!("Evil Name");
                let _ = responder.send_to(&serde_json::to_vec(&tampered).unwrap(), source);
                let valid = signed_discovery_announce(
                    &key_pair,
                    &public_hex,
                    &fingerprint,
                    nonce,
                    "dev-real",
                    "Real PC",
                    "127.0.0.3:55557",
                    55558,
                    10_000,
                    "test",
                );
                let _ = responder.send_to(&serde_json::to_vec(&valid).unwrap(), source);
                break;
            }
        });
        let result = requester.discover_on(Ipv4Addr::new(127, 0, 0, 2), port, 1500);
        responder_thread.join().unwrap();
        let peers = result["peers"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            peers.len(),
            1,
            "only the signed announce with a matching source address is accepted: {result}"
        );
        assert_eq!(peers[0]["id"], "dev-real");
        assert_eq!(peers[0]["address"], "127.0.0.3:55557");
        requester.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn assert_user_only(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(path).unwrap();
            let mode = meta.permissions().mode() & 0o777;
            let expected = if meta.is_dir() { 0o700 } else { 0o600 };
            assert_eq!(mode, expected, "{} must be user-only: {:o}", path.display(), mode);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let output = std::process::Command::new("icacls")
                .arg(path)
                .creation_flags(0x0800_0000)
                .output()
                .expect("icacls");
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            assert!(output.status.success(), "icacls failed for {}: {text}", path.display());
            let aces: Vec<&str> = text.lines().filter(|line| line.contains(":(")).collect();
            assert_eq!(aces.len(), 1, "{} must have one user ACE: {text}", path.display());
            assert!(!aces[0].contains("(I)"), "{} must not inherit ACEs: {text}", path.display());
            assert!(aces[0].contains("(F)"), "{} must grant full control: {text}", path.display());
        }
        #[cfg(not(any(unix, windows)))]
        let _ = path;
    }

    #[test]
    fn identity_and_paired_files_are_user_only() {
        let dir = temp_dir("perms");
        let pairing = DevicePairing::new_with_bind(&dir, Some(Ipv4Addr::LOCALHOST));
        {
            let state = pairing.inner.state();
            pairing.inner.persist_devices_locked(&state);
        }
        let identity = dir.join(IDENTITY_FILE);
        let paired = dir.join(PAIRED_FILE);
        assert!(identity.exists(), "identity file missing");
        assert!(paired.exists(), "paired file missing");
        assert_user_only(&dir);
        assert_user_only(&identity);
        assert_user_only(&paired);
        pairing.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
