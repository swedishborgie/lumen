use std::collections::{HashSet, VecDeque};
use std::net::UdpSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use lumen_audio::OpusPacket;
use lumen_compositor::InputEvent;
use lumen_encode::EncodedFrame;
use str0m::{
    change::SdpOffer,
    channel::ChannelId,
    format::{Codec, PayloadParams},
    media::{Frequency, MediaKind, MediaTime, Mid, Pt},
    net::{Protocol, Receive},
    Candidate, Event, IceConnectionState, Input, Output, Rtc,
};
use tokio::sync::{mpsc, Notify};
use webrtc_util::conn::Conn;

use crate::types::SessionConfig;

/// Owns the internal relay and its bridge tasks for exactly one session.
struct TurnRelay {
    client: Option<turn::client::Client>,
    conn: Arc<dyn Conn + Send + Sync>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for TurnRelay {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some(client) = self.client.take() {
            let conn = self.conn.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    // Stop allocation refresh and explicitly release the relay port
                    // before stopping the TURN client's receive loop.
                    let _ = conn.close().await;
                    let _ = client.close().await;
                });
            }
        }
    }
}

/// A single WebRTC peer session backed by `str0m`.
pub struct WebRtcSession {
    rtc: Rtc,
    socket: Arc<UdpSocket>,
    /// The real IP:port addresses of our local ICE candidates (no 0.0.0.0).
    local_candidates: Vec<std::net::SocketAddr>,
    /// Video track mid; populated on first `Event::MediaAdded` for video.
    video_mid: Option<Mid>,
    /// Audio track mid; populated on first `Event::MediaAdded` for audio.
    audio_mid: Option<Mid>,
    input_events: Vec<InputEvent>,
    /// Scancodes of keys currently held down by this peer.
    /// Used to synthesize key-release events when the session ends abruptly.
    pressed_keys: HashSet<u32>,
    /// Outbound data channel messages queued for sending.
    pending_dc_out: VecDeque<Vec<u8>>,
    /// The data channel ID, populated when the browser opens the channel.
    dc_channel_id: Option<ChannelId>,
    connected: bool,
    /// Whether a keyframe was requested by the peer since last drain.
    pub keyframe_requested: bool,
    /// Wall-clock time of the last `push_video` call; used to log inter-frame spacing.
    last_push_video_at: Option<Instant>,
    /// Notified whenever a new video frame is written to str0m's queue.
    /// The drive task waits on this so it wakes up immediately after `push_video`
    /// rather than waiting for the fixed pacer-timeout sleep, eliminating the
    /// packet-burst starvation that causes Firefox FPS inconsistency.
    video_notify: Arc<Notify>,
    // ── TURN relay ────────────────────────────────────────────────────────────
    /// Relay address allocated from the TURN server (`None` when TURN is off).
    relay_addr: Option<std::net::SocketAddr>,
    /// Inbound packets forwarded from the TURN relay (async → sync bridge).
    relay_recv_rx: Option<mpsc::Receiver<(Vec<u8>, std::net::SocketAddr)>>,
    /// Channel to send outbound packets through the TURN relay.
    relay_send_tx: Option<mpsc::Sender<(Vec<u8>, std::net::SocketAddr)>>,
    /// Own the allocation and bridge tasks until session teardown.
    _turn_relay: Option<TurnRelay>,
}

impl WebRtcSession {
    /// Create a new session from a browser SDP offer.
    /// Returns `(session, answer_sdp_string)`.
    pub async fn new(config: SessionConfig, offer_sdp: &str) -> Result<(Self, String)> {
        let socket = UdpSocket::bind(config.bind_addr)
            .with_context(|| format!("Failed to bind UDP on {}", config.bind_addr))?;
        socket.set_nonblocking(true)?;
        let port = socket.local_addr()?.port();
        let socket = Arc::new(socket);

        // Explicit bindings (including SSH loopback) need no public-route probe.
        // For wildcard bindings, discover the outbound IP without sending packets.
        let outbound_ip = if !config.bind_addr.ip().is_unspecified() {
            config.bind_addr.ip()
        } else {
            let probe = UdpSocket::bind("0.0.0.0:0")?;
            probe.connect("8.8.8.8:80")?;
            probe.local_addr()?.ip()
        };

        // Build RTC with H265 configured at level 6.2 (level_id=186, the maximum).
        // str0m's default H265 uses level 5.2 (level_id=156), but Chrome offers
        // H265 at level 6.0 (level_id=180). The matching logic rejects offers whose
        // level exceeds the configured level, so we set the maximum to accept any offer.
        let mut rtc_config = Rtc::builder();
        {
            let cc = rtc_config.codec_config();
            cc.enable_h265(false); // remove the default level-5.2 entry
            cc.add_h265(
                Pt::new_with_value(102),
                Some(Pt::new_with_value(103)),
                1,
                0,
                186,
            ); // Main, Main tier, Level 6.2
        }
        let mut rtc = rtc_config.build(Instant::now());

        // Static literal — parsing can never fail.
        #[allow(clippy::expect_used)]
        let loopback: std::net::IpAddr = "127.0.0.1".parse().expect("static address");
        let loopback_addr = std::net::SocketAddr::new(loopback, port);
        let outbound_addr = std::net::SocketAddr::new(outbound_ip, port);

        let mut local_candidates = Vec::new();

        // Add loopback candidate for same-machine (localhost) connections.
        if let Ok(c) = Candidate::host(loopback_addr, "udp") {
            rtc.add_local_candidate(c);
            local_candidates.push(loopback_addr);
        }
        // Add LAN candidate for remote connections.
        if outbound_ip != loopback {
            if let Ok(c) = Candidate::host(outbound_addr, "udp") {
                rtc.add_local_candidate(c);
                local_candidates.push(outbound_addr);
            }
        }
        // Add explicitly configured reachable IPs (e.g. a tailnet address)
        // as extra host candidates so remote clients can connect directly
        // instead of taking the TURN relay hop.
        for extra_ip in &config.extra_candidate_ips {
            let extra_addr = std::net::SocketAddr::new(*extra_ip, port);
            // Skip loopback, the auto-detected outbound IP, and any IP we
            // already registered (e.g. duplicated in the config).
            if local_candidates.iter().any(|a| a.ip() == *extra_ip) {
                continue;
            }
            if let Ok(c) = Candidate::host(extra_addr, "udp") {
                rtc.add_local_candidate(c);
                local_candidates.push(extra_addr);
            } else {
                tracing::warn!(%extra_addr, "failed to add extra host candidate");
            }
        }

        // ── TURN relay candidate ─────────────────────────────────────────────
        let (relay_addr, relay_recv_rx, relay_send_tx, _turn_relay) =
            if let Some(ref tc) = config.turn {
                match Self::setup_turn_relay(tc, &mut rtc, &mut local_candidates).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("TURN relay setup failed (continuing without relay): {e:#}");
                        (None, None, None, None)
                    }
                }
            } else {
                (None, None, None, None)
            };

        let offer = SdpOffer::from_sdp_string(offer_sdp)
            .map_err(|e| anyhow!("SDP parse error: {:?}", e))?;

        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| anyhow!("accept_offer error: {:?}", e))?;

        let answer_str = answer.to_sdp_string();

        Ok((
            Self {
                rtc,
                socket,
                local_candidates,
                video_mid: None,
                audio_mid: None,
                input_events: Vec::new(),
                pressed_keys: HashSet::new(),
                pending_dc_out: VecDeque::new(),
                dc_channel_id: None,
                connected: false,
                keyframe_requested: false,
                last_push_video_at: None,
                video_notify: Arc::new(Notify::new()),
                relay_addr,
                relay_recv_rx,
                relay_send_tx,
                _turn_relay,
            },
            answer_str,
        ))
    }

    /// Allocate a TURN relay and register it as an ICE relay candidate.
    async fn setup_turn_relay(
        tc: &crate::types::TurnClientConfig,
        rtc: &mut Rtc,
        local_candidates: &mut Vec<std::net::SocketAddr>,
    ) -> Result<(
        Option<std::net::SocketAddr>,
        Option<mpsc::Receiver<(Vec<u8>, std::net::SocketAddr)>>,
        Option<mpsc::Sender<(Vec<u8>, std::net::SocketAddr)>>,
        Option<TurnRelay>,
    )> {
        use turn::client::{Client, ClientConfig};

        // Keep the internal TURN transport local, respecting an explicit listener IP.
        let bind_ip = if tc.server_addr.ip().is_loopback() {
            std::net::Ipv4Addr::LOCALHOST
        } else {
            std::net::Ipv4Addr::UNSPECIFIED
        };
        let turn_conn = Arc::new(
            tokio::net::UdpSocket::bind(std::net::SocketAddr::new(bind_ip.into(), 0))
                .await
                .context("Failed to bind TURN client socket")?,
        );
        let turn_local = turn_conn.local_addr()?;

        let client = Client::new(ClientConfig {
            stun_serv_addr: tc.server_addr.to_string(),
            turn_serv_addr: tc.server_addr.to_string(),
            username: tc.username.clone(),
            password: tc.password.clone(),
            realm: String::new(),
            software: String::from("lumen"),
            rto_in_ms: 0,
            conn: turn_conn as Arc<dyn Conn + Send + Sync>,
            vnet: None,
        })
        .await
        .context("Failed to create TURN client")?;

        client.listen().await.context("TURN client listen failed")?;

        // allocate() returns `impl Conn`; wrap in Arc so it can be shared
        // between the recv task and send task.
        let relay_conn: Arc<dyn Conn + Send + Sync> = match client.allocate().await {
            Ok(conn) => Arc::new(conn),
            Err(error) => {
                let _ = client.close().await;
                return Err(error).context("TURN allocation failed");
            }
        };
        let mut relay = TurnRelay {
            client: Some(client),
            conn: relay_conn.clone(),
            tasks: Vec::new(),
        };

        let relay_addr = relay_conn.local_addr().context("TURN relay local_addr")?;

        // Permissions are created automatically by the relay conn's send_to()
        // on first use, so no explicit pre-creation is needed here.

        // Add relay candidate to str0m.
        if let Ok(c) = Candidate::relayed(relay_addr, turn_local, "udp") {
            rtc.add_local_candidate(c);
            local_candidates.push(relay_addr);
            tracing::info!(relay = %relay_addr, "TURN relay candidate added");
        }

        // Spawn receiver task: relay_conn → channel (bridges async recv to sync session loop).
        let (recv_tx, recv_rx) = mpsc::channel::<(Vec<u8>, std::net::SocketAddr)>(1024);
        {
            let conn = relay_conn.clone();
            relay.tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 65535];
                loop {
                    match conn.recv_from(&mut buf).await {
                        Ok((n, src)) => {
                            if recv_tx.send((buf[..n].to_vec(), src)).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("TURN relay recv error: {e}");
                            break;
                        }
                    }
                }
            }));
        }

        // Spawn sender task: channel → relay_conn (bridges sync session loop to async send).
        let (send_tx, mut send_rx) = mpsc::channel::<(Vec<u8>, std::net::SocketAddr)>(1024);
        {
            let conn = relay_conn;
            relay.tasks.push(tokio::spawn(async move {
                while let Some((data, dest)) = send_rx.recv().await {
                    if let Err(e) = conn.send_to(&data, dest).await {
                        tracing::warn!("TURN relay send error: {e}");
                    }
                }
            }));
        }

        Ok((Some(relay_addr), Some(recv_rx), Some(send_tx), Some(relay)))
    }

    /// Returns a shareable handle to the video-ready notifier.
    /// The drive task clones this once at startup and waits on it in its sleep loop.
    pub fn video_notify(&self) -> Arc<Notify> {
        self.video_notify.clone()
    }

    /// Push an encoded H.264 frame to the video RTP track.
    pub fn push_video(&mut self, frame: &EncodedFrame) -> Result<()> {
        let mid = match self.video_mid {
            Some(m) if self.connected => m,
            Some(_) => {
                tracing::debug!("push_video: not yet connected, dropping frame");
                return Ok(());
            }
            None => {
                tracing::debug!("push_video: no video_mid yet, dropping frame");
                return Ok(());
            }
        };

        // Log inter-frame interval to help diagnose delivery jitter.
        let now = Instant::now();
        if let Some(prev) = self.last_push_video_at {
            let interval_ms = now.duration_since(prev).as_secs_f64() * 1000.0;
            tracing::debug!(
                interval_ms,
                pts_ms = frame.pts_ms,
                keyframe = frame.is_keyframe,
                "push_video interval"
            );
        }
        self.last_push_video_at = Some(now);

        let pts_90k = frame.pts_ms * 90;
        let rtp_time = MediaTime::new(pts_90k, Frequency::NINETY_KHZ);
        let writer = self
            .rtc
            .writer(mid)
            .ok_or_else(|| anyhow!("No video writer for {:?}", mid))?;
        let target_codec = match frame.codec {
            lumen_encode::VideoCodec::H264 => Codec::H264,
            lumen_encode::VideoCodec::H265 => Codec::H265,
            lumen_encode::VideoCodec::Vp9 => Codec::Vp9,
            lumen_encode::VideoCodec::Av1 => Codec::Av1,
        };
        let pt = writer
            .payload_params()
            .find(|p| p.spec().codec == target_codec)
            .map(PayloadParams::pt);
        let pt = match pt {
            Some(p) => p,
            None => {
                // The peer negotiated a different codec — skip this frame.
                // This can happen briefly after a codec change while the peer
                // is reconnecting with the new codec.
                tracing::debug!(
                    codec = ?frame.codec,
                    "No PT negotiated for {:?}; dropping frame (peer codec mismatch)",
                    frame.codec
                );
                return Ok(());
            }
        };
        let write_started = Instant::now();
        let result = writer
            .write(pt, frame.captured_at, rtp_time, frame.data.to_vec())
            .map_err(|e| anyhow!("Video write error: {:?}", e));
        if result.is_ok() {
            // Record the RTP-push hop into the frame trace (no-op unless
            // LUMEN_PROFILE=1). Offset is relative to the frame's own capture
            // instant so records stay self-contained.
            if frame.trace_seq != 0 {
                lumen_compositor::trace::registry().record_push(
                    frame.trace_seq,
                    u64::try_from(write_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
            }
            // Wake the drive task immediately so it can flush the queued RTP
            // packets without waiting for the pacer-timeout sleep to expire.
            self.video_notify.notify_one();
        }
        result
    }

    /// Push an Opus packet to the audio RTP track.
    pub fn push_audio(&mut self, packet: &OpusPacket) -> Result<()> {
        let mid = match self.audio_mid {
            Some(m) if self.connected => m,
            _ => return Ok(()),
        };
        let pts_48k = packet.pts_samples;
        let rtp_time = MediaTime::new(pts_48k, Frequency::FORTY_EIGHT_KHZ);
        let writer = self
            .rtc
            .writer(mid)
            .ok_or_else(|| anyhow!("No audio writer for {:?}", mid))?;
        let pt = writer
            .payload_params()
            .find(|p| matches!(p.spec().codec, Codec::Opus))
            .map(PayloadParams::pt)
            .ok_or_else(|| anyhow!("No Opus PT negotiated"))?;
        writer
            .write(pt, Instant::now(), rtp_time, packet.data.to_vec())
            .map_err(|e| anyhow!("Audio write error: {:?}", e))
    }

    /// Drain any [`InputEvent`]s received from the browser via the data channel.
    pub fn drain_input_events(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.input_events)
    }

    /// Drain the set of currently-pressed keys and return synthetic key-release
    /// events for each. Call this when a session ends to avoid stuck keys at the
    /// compositor level if the peer disconnected without sending keyup events.
    pub fn take_pressed_keys(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.pressed_keys)
            .into_iter()
            .map(|scancode| InputEvent::KeyboardKey { scancode, state: 0 })
            .collect()
    }

    /// Queue a message to be sent to the browser via the data channel.
    pub fn push_dc_message(&mut self, data: Vec<u8>) {
        self.pending_dc_out.push_back(data);
    }

    /// Returns true once the browser data channel is open and ready.
    pub fn is_dc_open(&self) -> bool {
        self.dc_channel_id.is_some()
    }

    /// Add a remote ICE candidate received over the signaling channel.
    pub fn add_remote_candidate(&mut self, candidate_str: &str) -> Result<()> {
        let c = Candidate::from_sdp_string(candidate_str)
            .map_err(|e| anyhow!("Candidate parse error: {:?}", e))?;
        self.rtc.add_remote_candidate(c);
        Ok(())
    }

    /// All local (host + relay) candidate addresses registered for this session.
    pub fn local_candidate_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.local_candidates.clone()
    }

    /// Resolve which local candidate address a packet from `source_ip` arrived on.
    ///
    /// Since the socket is bound to `0.0.0.0`, `local_addr()` returns `0.0.0.0:port`
    /// which str0m doesn't recognise. We pick the registered candidate whose IP
    /// is in the same address family and scope (loopback ↔ loopback, else LAN).
    fn resolve_local_addr(&self, source_ip: std::net::IpAddr) -> Option<std::net::SocketAddr> {
        // The socket is alive for the whole session lifetime; if querying its
        // local address ever fails there is nothing sensible to do with the
        // packet, so surface None and let the caller drop it.
        let local = self.socket.local_addr().ok()?;
        Some(resolve_local_addr_impl(
            &self.local_candidates,
            source_ip,
            local,
        ))
    }

    /// Drive the str0m I/O state machine once. Must be called in a tight loop.
    ///
    /// Returns the session state and the wall-clock `Instant` at which the
    /// caller should invoke `drive()` again. Sleeping until that deadline
    /// activates str0m's built-in RTP pacer, which smooths packet bursting.
    pub async fn drive(&mut self) -> Result<(SessionState, Instant)> {
        let now = Instant::now();
        // Default: wake up in at most 5ms if str0m doesn't give us a tighter deadline.
        let mut next_wakeup = now + Duration::from_millis(5);

        // ── Drain relay packets (TURN relay → str0m) ──────────────────────────
        if let (Some(ref mut relay_rx), Some(relay_addr)) =
            (&mut self.relay_recv_rx, self.relay_addr)
        {
            while let Ok((data, source_addr)) = relay_rx.try_recv() {
                let recv = Receive {
                    proto: Protocol::Udp,
                    source: source_addr,
                    destination: relay_addr,
                    contents: data
                        .as_slice()
                        .try_into()
                        .map_err(|_| anyhow!("Relay datagram too small"))?,
                };
                let _ = self.rtc.handle_input(Input::Receive(now, recv));
            }
        }

        // Drain incoming UDP packets (non-blocking).
        let mut buf = [0u8; 2048];
        loop {
            match self.socket.recv_from(&mut buf) {
                Ok((n, remote_addr)) => {
                    // Map the wildcard-bound socket address to the matching real
                    // local candidate IP so str0m can find the right candidate pair.
                    let Some(destination) = self.resolve_local_addr(remote_addr.ip()) else {
                        continue;
                    };
                    let recv = Receive {
                        proto: Protocol::Udp,
                        source: remote_addr,
                        destination,
                        contents: buf[..n]
                            .try_into()
                            .map_err(|_| anyhow!("Datagram too small"))?,
                    };
                    let _ = self.rtc.handle_input(Input::Receive(now, recv));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let _ = self.rtc.handle_input(Input::Timeout(now));

        // Drain str0m output events and transmissions.
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Transmit(t)) => {
                    // The selected local candidate determines the transport, including
                    // connectivity checks sent before any response has arrived.
                    if self.relay_addr == Some(t.source) {
                        if let Some(ref tx) = self.relay_send_tx {
                            if tx.try_send((t.contents.to_vec(), t.destination)).is_err() {
                                tracing::warn!(
                                    destination = %t.destination,
                                    len = t.contents.len(),
                                    "TURN relay send channel full — packet dropped"
                                );
                            }
                            continue;
                        }
                    }
                    let _ = self.socket.send_to(&t.contents, t.destination);
                }
                Ok(Output::Event(Event::Connected)) => {
                    tracing::info!("WebRTC peer connected");
                    self.connected = true;
                }
                Ok(Output::Event(Event::ChannelOpen(cid, label))) => {
                    tracing::info!("Data channel opened: id={:?} label={:?}", cid, label);
                    self.dc_channel_id = Some(cid);
                }
                Ok(Output::Event(Event::MediaAdded(added))) => match added.kind {
                    MediaKind::Video if self.video_mid.is_none() => {
                        tracing::info!("Video mid: {:?}", added.mid);
                        self.video_mid = Some(added.mid);
                    }
                    MediaKind::Audio if self.audio_mid.is_none() => {
                        tracing::info!("Audio mid: {:?}", added.mid);
                        self.audio_mid = Some(added.mid);
                    }
                    _ => {}
                },
                Ok(Output::Event(Event::IceConnectionStateChange(
                    IceConnectionState::Disconnected,
                ))) => {
                    return Ok((SessionState::Closed, next_wakeup));
                }
                Ok(Output::Event(Event::ChannelData(data))) => {
                    match serde_json::from_slice::<InputEvent>(&data.data) {
                        Ok(ev) => {
                            tracing::debug!("Data channel input: {:?}", ev);
                            if let InputEvent::KeyboardKey { scancode, state } = ev {
                                if state == 1 {
                                    self.pressed_keys.insert(scancode);
                                } else {
                                    self.pressed_keys.remove(&scancode);
                                }
                            }
                            self.input_events.push(ev);
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Data channel parse error: {} — raw: {:?}",
                                e,
                                String::from_utf8_lossy(&data.data)
                            );
                        }
                    }
                }
                Ok(Output::Event(Event::KeyframeRequest(_))) => {
                    self.keyframe_requested = true;
                }
                Ok(Output::Event(_)) => {}
                Ok(Output::Timeout(t)) => {
                    next_wakeup = t;
                    break;
                }
                Err(e) => {
                    tracing::debug!("str0m error: {:?}", e);
                    break;
                }
            }
        }

        // Send any queued outbound data channel messages.
        if let Some(cid) = self.dc_channel_id {
            while let Some(data) = self.pending_dc_out.pop_front() {
                if let Some(mut ch) = self.rtc.channel(cid) {
                    if ch.write(false, &data).is_err() {
                        // Channel not ready yet; re-queue and stop for this drive cycle.
                        self.pending_dc_out.push_front(data);
                        break;
                    }
                } else {
                    self.pending_dc_out.push_front(data);
                    break;
                }
            }
        }

        Ok((SessionState::Active, next_wakeup))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Closed,
}

/// Pure candidate-selection logic extracted from `RtcSession::resolve_local_addr`.
///
/// Picks the local candidate whose IP matches the source's scope (loopback for
/// loopback sources, first non-loopback otherwise). Falls back to the first
/// candidate, then to the socket's own address.
fn resolve_local_addr_impl(
    candidates: &[std::net::SocketAddr],
    source_ip: std::net::IpAddr,
    socket_addr: std::net::SocketAddr,
) -> std::net::SocketAddr {
    let prefer_loopback = source_ip.is_loopback();
    candidates
        .iter()
        .find(|a| a.ip().is_loopback() == prefer_loopback)
        .or_else(|| candidates.first())
        .copied()
        .unwrap_or(socket_addr)
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn addr(ip: &str, port: u16) -> std::net::SocketAddr {
        format!("{ip}:{port}").parse().unwrap()
    }

    #[test]
    fn loopback_source_prefers_loopback_candidate() {
        let candidates = vec![addr("192.168.1.10", 5000), addr("127.0.0.1", 5000)];
        let result = resolve_local_addr_impl(
            &candidates,
            "127.0.0.1".parse().unwrap(),
            addr("0.0.0.0", 5000),
        );
        assert_eq!(result.ip().to_string(), "127.0.0.1");
    }

    #[test]
    fn lan_source_prefers_lan_candidate() {
        let candidates = vec![addr("127.0.0.1", 5000), addr("192.168.1.10", 5000)];
        let result = resolve_local_addr_impl(
            &candidates,
            "192.168.1.20".parse().unwrap(),
            addr("0.0.0.0", 5000),
        );
        assert_eq!(result.ip().to_string(), "192.168.1.10");
    }

    #[test]
    fn falls_back_to_first_when_no_scope_match() {
        // Only LAN candidates, but source is loopback — no loopback match.
        let candidates = vec![addr("192.168.1.10", 5000)];
        let result = resolve_local_addr_impl(
            &candidates,
            "127.0.0.1".parse().unwrap(),
            addr("0.0.0.0", 5000),
        );
        assert_eq!(result.ip().to_string(), "192.168.1.10");
    }

    #[test]
    fn empty_candidates_falls_back_to_socket_addr() {
        let result =
            resolve_local_addr_impl(&[], "127.0.0.1".parse().unwrap(), addr("0.0.0.0", 9999));
        assert_eq!(result.port(), 9999);
    }
}
