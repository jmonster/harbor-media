//! WebRTC Direct: browsers open WebRTC sessions to a native node without
//! signaling. The listener is an ICE-lite agent on one UDP port; the browser
//! builds the listener's SDP answer itself from a cached contact (address,
//! port and this node's DTLS certificate fingerprint) and leaves its own offer
//! untouched.
//!
//! The listener's ICE username fragment, which the browser chooses, carries
//! what the listener needs to rebuild the browser's offer:
//! `base64(version ‖ SHA-256 fingerprint of the browser's DTLS certificate)`
//! followed by the browser's ICE password. The listener's ICE password equals
//! the fragment. The browser pins this node's fixed certificate fingerprint;
//! the swarm is public, so the listener admits any browser and BitTorrent's
//! own handshake and Merkle checks govern what follows.
//!
//! The same port answers plain STUN Binding requests (no credentials), so
//! browsers learn their public address from the nodes they already use and
//! need no third-party STUN server for browser-to-browser sessions.
//!
//! The certificate derives from the node's Ed25519 key, so its fingerprint is
//! stable across restarts without stored state. Ported from Pixel Brite's
//! `iroh-webrtc-transport` LAN listener.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use data_encoding::BASE64_NOPAD;
use p256::ecdsa::{SigningKey, signature::Signer};
use p256::pkcs8::EncodePrivateKey;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::dtls::crypto::{Certificate, CryptoPrivateKey};
use webrtc::dtls_transport::dtls_role::DTLSRole;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice::udp_mux::{UDPMux, UDPMuxConn, UDPMuxConnParams, UDPMuxWriter};
use webrtc::ice::udp_network::UDPNetwork;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::certificate::RTCCertificate;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::stun::attributes::ATTR_USERNAME;
use webrtc::stun::fingerprint::FINGERPRINT;
use webrtc::stun::message::{BINDING_REQUEST, BINDING_SUCCESS, Message as StunMessage, Setter, is_message as is_stun_message};
use webrtc::stun::xoraddr::XorMappedAddress;
use webrtc::util::Conn;

/// The only fragment version.
pub const UFRAG_VERSION: u8 = 1;
const FIXED_BYTES: usize = 1 + 32;
const FIXED_CHARS: usize = (FIXED_BYTES * 4).div_ceil(3);
const MAX_UFRAG: usize = 256;
const MIN_PASSWORD: usize = 22;
/// Sessions that may wait for their ICE and DTLS handshakes at once.
const MAX_UNFINISHED: usize = 64;
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const PENDING_LIFETIME: Duration = Duration::from_secs(30);
const PENDING_PACKETS: usize = 8;
const RECEIVE_MTU: usize = 8192;

/// A browser's claim carried as the listener's username fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ufrag {
    pub fingerprint: [u8; 32],
    pub remote_password: String,
}

impl Ufrag {
    pub fn parse(ufrag: &str) -> Option<Self> {
        if ufrag.len() > MAX_UFRAG || !ufrag.bytes().all(is_ice_char) {
            return None;
        }
        let (fixed, password) = ufrag.split_at_checked(FIXED_CHARS)?;
        let fixed = BASE64_NOPAD.decode(fixed.as_bytes()).ok()?;
        if fixed.len() != FIXED_BYTES || fixed[0] != UFRAG_VERSION || password.len() < MIN_PASSWORD {
            return None;
        }
        Some(Self { fingerprint: fixed[1..].try_into().ok()?, remote_password: password.to_owned() })
    }

    pub fn format(fingerprint: [u8; 32], password: &str) -> String {
        let mut fixed = vec![UFRAG_VERSION];
        fixed.extend_from_slice(&fingerprint);
        BASE64_NOPAD.encode(&fixed) + password
    }
}

/// RFC 8839 `ice-char`.
fn is_ice_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

/// Formats a 32-byte fingerprint as an SDP `a=fingerprint` value.
pub fn sdp_fingerprint(digest: &[u8]) -> String {
    let hex: Vec<String> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
    format!("sha-256 {}", hex.join(":"))
}

/// The node's DTLS certificate, derived from its Ed25519 seed: a P-256 key
/// from a deterministic Ed25519 signature over a fixed label, and a
/// self-signed certificate with fixed fields and an RFC 6979 signature, so the
/// fingerprint is a function of the node key alone.
pub fn node_certificate(node_seed: &[u8; 32]) -> Result<RTCCertificate> {
    let signing = (0u8..=255)
        .find_map(|counter| {
            let mut label = b"harbor-media webrtc-direct dtls key 1 ".to_vec();
            label.push(counter);
            let derived = hm_core::sign::sign(node_seed, &label);
            SigningKey::from_bytes(derived[..32].into()).ok()
        })
        .ok_or_else(|| anyhow!("could not derive a DTLS key"))?;
    let pkcs8 = signing.to_pkcs8_der().map_err(|e| anyhow!("encode DTLS key: {e}"))?;
    let private_key = CryptoPrivateKey::from_key_pair(&rcgen::KeyPair::try_from(pkcs8.as_bytes())?)?;
    let public = signing.verifying_key().to_encoded_point(false).as_bytes().to_vec();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "harbor-media");
    params.serial_number = Some(rcgen::SerialNumber::from(vec![1]));
    params.not_before = rcgen::date_time_ymd(2026, 1, 1);
    params.not_after = rcgen::date_time_ymd(2126, 1, 1);
    let signer = rcgen::KeyPair::from_remote(Box::new(DeterministicSigner { key: signing, public }))?;
    let certificate = params.self_signed(&signer)?;
    Ok(RTCCertificate::from_existing(
        Certificate { certificate: vec![certificate.der().clone()], private_key },
        SystemTime::UNIX_EPOCH + Duration::from_secs(4_923_628_800),
    ))
}

struct DeterministicSigner {
    key: SigningKey,
    public: Vec<u8>,
}

impl rcgen::RemoteKeyPair for DeterministicSigner {
    fn public_key(&self) -> &[u8] {
        &self.public
    }
    fn sign(&self, message: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
        let signature: p256::ecdsa::Signature = self.key.sign(message);
        Ok(signature.to_der().as_bytes().to_vec())
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

/// Called for each data channel a browser opens; `session` tells apart two
/// sessions from one address.
pub type ChannelHandler = Arc<dyn Fn(Arc<RTCDataChannel>, SessionInfo) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct SessionInfo {
    pub session: u64,
}

pub struct ListenerConfig {
    pub bind: SocketAddr,
    pub node_seed: [u8; 32],
    pub on_channel: ChannelHandler,
    /// Connected sessions held at once.
    pub max_sessions: usize,
}

#[derive(Clone)]
pub struct Listener {
    inner: Arc<Inner>,
}

struct Inner {
    certificate: RTCCertificate,
    fingerprint: String,
    mux: Arc<Mux>,
    on_channel: ChannelHandler,
    max_sessions: usize,
    sessions: Mutex<Sessions>,
    closed: watch::Sender<bool>,
}

#[derive(Default)]
struct Sessions {
    next: u64,
    unfinished: usize,
    live: HashMap<u64, Arc<RTCPeerConnection>>,
}

impl Listener {
    pub async fn bind(config: ListenerConfig) -> Result<Self> {
        let socket = UdpSocket::bind(config.bind).await.with_context(|| format!("bind WebRTC Direct on {}", config.bind))?;
        let certificate = node_certificate(&config.node_seed)?;
        let fingerprint = certificate
            .get_fingerprints()
            .into_iter()
            .next()
            .map(|value| format!("{} {}", value.algorithm, value.value.to_uppercase()))
            .ok_or_else(|| anyhow!("DTLS certificate has no fingerprint"))?;
        let (unknown_tx, unknown_rx) = mpsc::channel(256);
        let mux = Mux::start(socket, unknown_tx)?;
        let inner = Arc::new(Inner {
            certificate,
            fingerprint,
            mux,
            on_channel: config.on_channel,
            max_sessions: config.max_sessions,
            sessions: Mutex::default(),
            closed: watch::channel(false).0,
        });
        tokio::spawn(accept_loop(Arc::downgrade(&inner), unknown_rx));
        Ok(Self { inner })
    }

    pub fn port(&self) -> u16 {
        self.inner.mux.local_addr.port()
    }

    /// The certificate's SDP fingerprint, `sha-256 AB:CD:…`.
    pub fn fingerprint(&self) -> &str {
        &self.inner.fingerprint
    }

    pub fn session_count(&self) -> usize {
        self.inner.sessions.lock().unwrap().live.len()
    }

    pub async fn close(&self) {
        self.inner.closed.send_replace(true);
        let peers: Vec<_> = self.inner.sessions.lock().unwrap().live.drain().map(|(_, p)| p).collect();
        for peer in peers {
            let _ = peer.close().await;
        }
        let _ = self.inner.mux.close().await;
    }
}

struct UnknownCheck {
    local_ufrag: String,
    remote_ufrag: String,
}

async fn accept_loop(inner: Weak<Inner>, mut unknown: mpsc::Receiver<UnknownCheck>) {
    while let Some(check) = unknown.recv().await {
        let Some(inner) = inner.upgrade() else { return };
        if *inner.closed.borrow() {
            return;
        }
        let Some(ufrag) = Ufrag::parse(&check.local_ufrag) else {
            inner.mux.refuse(&check.local_ufrag);
            continue;
        };
        let admitted = {
            let mut s = inner.sessions.lock().unwrap();
            (s.unfinished < MAX_UNFINISHED && s.live.len() < inner.max_sessions).then(|| {
                s.unfinished += 1;
                s.next += 1;
                s.next
            })
        };
        let Some(id) = admitted else {
            tracing::debug!("refusing a WebRTC Direct session over the listener's limits");
            inner.mux.refuse(&check.local_ufrag);
            continue;
        };
        tokio::spawn(async move {
            let local = check.local_ufrag.clone();
            if let Err(err) = open_session(&inner, id, ufrag, check).await {
                tracing::debug!(%err, "WebRTC Direct session failed to open");
                inner.mux.refuse(&local);
                let mut s = inner.sessions.lock().unwrap();
                s.unfinished -= 1;
                s.live.remove(&id);
            }
        });
    }
}

async fn open_session(inner: &Arc<Inner>, id: u64, ufrag: Ufrag, check: UnknownCheck) -> Result<()> {
    let mut settings = SettingEngine::default();
    settings.set_lite(true);
    settings.set_ice_credentials(check.local_ufrag.clone(), check.local_ufrag.clone());
    settings.set_udp_network(UDPNetwork::Muxed(inner.mux.clone()));
    settings.set_network_types(vec![NetworkType::Udp4]);
    // One host candidate on the shared socket: the agent answers checks from
    // any address through the mux, whatever local address the candidate names.
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
    settings.set_answering_dtls_role(DTLSRole::Server)?;
    let api = APIBuilder::new().with_setting_engine(settings).build();
    let peer = Arc::new(api.new_peer_connection(RTCConfiguration { certificates: vec![inner.certificate.clone()], ..Default::default() }).await?);
    inner.sessions.lock().unwrap().live.insert(id, peer.clone());

    let on_channel = inner.on_channel.clone();
    peer.on_data_channel(Box::new(move |channel| {
        on_channel(channel, SessionInfo { session: id });
        Box::pin(async {})
    }));

    let (connected_tx, connected_rx) = watch::channel(None::<bool>);
    let state_inner = Arc::downgrade(inner);
    peer.on_peer_connection_state_change(Box::new(move |state| {
        match state {
            RTCPeerConnectionState::Connected => {
                connected_tx.send_if_modified(|v| v.replace(true).is_none());
            }
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed | RTCPeerConnectionState::Disconnected => {
                connected_tx.send_if_modified(|v| v.replace(false).is_none());
                if let Some(inner) = state_inner.upgrade() {
                    if let Some(peer) = inner.sessions.lock().unwrap().live.remove(&id) {
                        tokio::spawn(async move {
                            let _ = peer.close().await;
                        });
                    }
                }
            }
            _ => {}
        }
        Box::pin(async {})
    }));

    peer.set_remote_description(RTCSessionDescription::offer(remote_offer(&check.remote_ufrag, &ufrag))?).await?;
    let answer = peer.create_answer(None).await?;
    // Applying the answer starts gathering, which registers the fragment with
    // the mux and delivers the checks that arrived meanwhile.
    peer.set_local_description(answer).await?;

    let inner = inner.clone();
    tokio::spawn(async move {
        let mut connected = connected_rx;
        let ok = tokio::time::timeout(CONNECT_DEADLINE, connected.wait_for(Option::is_some))
            .await
            .is_ok_and(|v| v.is_ok_and(|v| *v == Some(true)));
        inner.sessions.lock().unwrap().unfinished -= 1;
        if !ok {
            let peer = inner.sessions.lock().unwrap().live.remove(&id);
            if let Some(peer) = peer {
                let _ = peer.close().await;
            }
        }
    });
    Ok(())
}

/// The browser's offer as the listener reconstructs it.
fn remote_offer(remote_ufrag: &str, ufrag: &Ufrag) -> String {
    [
        "v=0",
        "o=- 0 0 IN IP4 0.0.0.0",
        "s=-",
        "t=0 0",
        "a=group:BUNDLE 0",
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
        "c=IN IP4 0.0.0.0",
        &format!("a=ice-ufrag:{remote_ufrag}"),
        &format!("a=ice-pwd:{}", ufrag.remote_password),
        &format!("a=fingerprint:{}", sdp_fingerprint(&ufrag.fingerprint)),
        "a=setup:actpass",
        "a=mid:0",
        "a=sctp-port:5000",
        "a=max-message-size:262144",
        "",
    ]
    .join("\r\n")
}

enum Pending {
    Waiting(Instant, Vec<(Vec<u8>, SocketAddr)>),
    Refused(Instant),
}

impl Pending {
    fn since(&self) -> Instant {
        match self {
            Self::Waiting(at, _) | Self::Refused(at) => *at,
        }
    }
}

/// One UDP socket shared by every session, routed by remote address or by
/// the ICE username fragment of a STUN check. Checks for a fragment no
/// session holds yet go to the listener, which creates the session or refuses it.
struct Mux {
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    weak: Weak<Mux>,
    conns: Mutex<HashMap<String, UDPMuxConn>>,
    addresses: Mutex<HashMap<SocketAddr, UDPMuxConn>>,
    pending: Mutex<HashMap<String, Pending>>,
    unknown: mpsc::Sender<UnknownCheck>,
    closed: watch::Sender<bool>,
}

impl Mux {
    fn start(socket: UdpSocket, unknown: mpsc::Sender<UnknownCheck>) -> Result<Arc<Self>> {
        let local_addr = socket.local_addr()?;
        let mux = Arc::new_cyclic(|weak| Self {
            socket: Arc::new(socket),
            local_addr,
            weak: weak.clone(),
            conns: Mutex::default(),
            addresses: Mutex::default(),
            pending: Mutex::default(),
            unknown,
            closed: watch::channel(false).0,
        });
        tokio::spawn(receive_loop(Arc::downgrade(&mux), mux.socket.clone(), mux.closed.subscribe()));
        Ok(mux)
    }

    /// Answers a credential-less STUN Binding request with the sender's address (RFC 5389).
    async fn answer_binding(&self, request: &StunMessage, from: SocketAddr) {
        let raw = {
            let mut response = StunMessage::new();
            let setters: [Box<dyn Setter>; 4] = [
                Box::new(BINDING_SUCCESS),
                Box::new(request.transaction_id),
                Box::new(XorMappedAddress { ip: from.ip(), port: from.port() }),
                Box::new(FINGERPRINT),
            ];
            if response.build(&setters).is_err() {
                return;
            }
            response.raw
        };
        let _ = self.socket.send_to(&raw, from).await;
    }

    fn refuse(&self, ufrag: &str) {
        self.pending.lock().unwrap().insert(ufrag.to_owned(), Pending::Refused(Instant::now()));
    }

    async fn route(&self, packet: &[u8], from: SocketAddr) {
        let known = self.addresses.lock().unwrap().get(&from).cloned();
        if let Some(conn) = known {
            let _ = conn.write_packet(packet, from).await;
            return;
        }
        if !is_stun_message(packet) {
            return;
        }
        let mut message = StunMessage::new();
        if message.unmarshal_binary(packet).is_err() {
            return;
        }
        let (attr, found) = message.attributes.get(ATTR_USERNAME);
        if !found {
            if message.typ == BINDING_REQUEST {
                self.answer_binding(&message, from).await;
            }
            return;
        }
        let Ok(username) = String::from_utf8(attr.value) else { return };
        let Some((local, remote)) = username.split_once(':') else { return };
        let conn = self.conns.lock().unwrap().get(local).cloned();
        if let Some(conn) = conn {
            let _ = conn.write_packet(packet, from).await;
            return;
        }
        if message.typ != BINDING_REQUEST {
            return;
        }
        let now = Instant::now();
        let first = {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|_, e| now.duration_since(e.since()) < PENDING_LIFETIME);
            match pending.get_mut(local) {
                Some(Pending::Refused(_)) => return,
                Some(Pending::Waiting(_, packets)) => {
                    if packets.len() < PENDING_PACKETS {
                        packets.push((packet.to_vec(), from));
                    }
                    false
                }
                None => {
                    if pending.len() >= MAX_UNFINISHED * 8 {
                        return;
                    }
                    pending.insert(local.to_owned(), Pending::Waiting(now, vec![(packet.to_vec(), from)]));
                    true
                }
            }
        };
        if first && self.unknown.try_send(UnknownCheck { local_ufrag: local.to_owned(), remote_ufrag: remote.to_owned() }).is_err() {
            self.pending.lock().unwrap().remove(local);
        }
    }
}

async fn receive_loop(mux: Weak<Mux>, socket: Arc<UdpSocket>, mut closed: watch::Receiver<bool>) {
    let mut buffer = vec![0u8; RECEIVE_MTU];
    loop {
        let received = tokio::select! {
            received = socket.recv_from(&mut buffer) => received,
            _ = closed.wait_for(|c| *c) => return,
        };
        let Some(mux) = mux.upgrade() else { return };
        match received {
            Ok((len, from)) => mux.route(&buffer[..len], from).await,
            // ICMP port-unreachable for an earlier send surfaces here on some systems.
            Err(err) if matches!(err.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused) => {}
            Err(err) => {
                tracing::warn!(%err, "WebRTC Direct socket failed");
                return;
            }
        }
    }
}

#[async_trait]
impl UDPMux for Mux {
    async fn close(&self) -> std::result::Result<(), webrtc::util::Error> {
        self.closed.send_replace(true);
        let conns: Vec<_> = self.conns.lock().unwrap().drain().map(|(_, c)| c).collect();
        for conn in conns {
            conn.close();
        }
        self.addresses.lock().unwrap().clear();
        Ok(())
    }

    async fn get_conn(self: Arc<Self>, ufrag: &str) -> std::result::Result<Arc<dyn Conn + Send + Sync>, webrtc::util::Error> {
        if *self.closed.borrow() {
            return Err(webrtc::util::Error::ErrUseClosedNetworkConn);
        }
        let (conn, created) = {
            let mut conns = self.conns.lock().unwrap();
            match conns.get(ufrag) {
                Some(conn) => (conn.clone(), false),
                None => {
                    let conn = UDPMuxConn::new(UDPMuxConnParams {
                        local_addr: self.local_addr,
                        key: ufrag.to_owned(),
                        udp_mux: self.weak.clone() as Weak<dyn UDPMuxWriter + Send + Sync>,
                    });
                    conns.insert(ufrag.to_owned(), conn.clone());
                    (conn, true)
                }
            }
        };
        if created {
            let mut close = conn.close_rx();
            let mux = self.clone();
            let key = ufrag.to_owned();
            tokio::spawn(async move {
                let _ = close.changed().await;
                mux.remove_conn_by_ufrag(&key).await;
            });
            let waiting = self.pending.lock().unwrap().remove(ufrag);
            if let Some(Pending::Waiting(_, packets)) = waiting {
                for (packet, from) in packets {
                    let _ = conn.write_packet(&packet, from).await;
                }
            }
        }
        Ok(Arc::new(conn))
    }

    async fn remove_conn_by_ufrag(&self, ufrag: &str) {
        let removed = self.conns.lock().unwrap().remove(ufrag);
        if let Some(conn) = removed {
            let mut addresses = self.addresses.lock().unwrap();
            for address in conn.get_addresses() {
                addresses.remove(&address);
            }
        }
    }
}

#[async_trait]
impl UDPMuxWriter for Mux {
    async fn register_conn_for_address(&self, conn: &UDPMuxConn, addr: SocketAddr) {
        if *self.closed.borrow() {
            return;
        }
        let mut addresses = self.addresses.lock().unwrap();
        if let Some(previous) = addresses.get(&addr) {
            if previous.key() != conn.key() {
                previous.remove_address(&addr);
            }
        }
        addresses.insert(addr, conn.clone());
    }

    async fn send_to(&self, buf: &[u8], target: &SocketAddr) -> std::result::Result<usize, webrtc::util::Error> {
        Ok(self.socket.send_to(buf, target).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_round_trips_and_rejects_garbage() {
        let password = "0123456789abcdef0123456789abcdef";
        let ufrag = Ufrag::format([7; 32], password);
        assert!(ufrag.len() <= MAX_UFRAG && ufrag.bytes().all(is_ice_char));
        assert_eq!(Ufrag::parse(&ufrag), Some(Ufrag { fingerprint: [7; 32], remote_password: password.into() }));
        assert_eq!(Ufrag::parse("not-a-fragment"), None);
        assert_eq!(Ufrag::parse(&Ufrag::format([7; 32], "short")), None);
    }

    #[test]
    fn the_certificate_is_a_function_of_the_node_key() {
        let fp = |seed: [u8; 32]| node_certificate(&seed).unwrap().get_fingerprints()[0].value.clone();
        assert_eq!(fp([1; 32]), fp([1; 32]));
        assert_ne!(fp([1; 32]), fp([2; 32]));
    }
}
