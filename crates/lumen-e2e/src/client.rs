//! The headless WebRTC client itself.
//!
//! Mirrors the browser flow in `web/lumen-client.mjs`:
//! 1. Connect to the signaling WebSocket (`/ws/signal`).
//! 2. Create an SDP offer with recvonly video/audio transceivers and an
//!    `input` data channel; send it as `{"type":"offer","sdp":...}`.
//! 3. Receive the answer (`{"type":"answer","sdp":...,"session_id":...}`) and
//!    apply it with str0m's `accept_answer`.
//! 4. Exchange ICE candidates (trickle via `{"type":"candidate",...}`).
//! 5. Drive the session: receive media, open the data channel, send input.

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use str0m::{
    change::{SdpAnswer, SdpPendingOffer},
    channel::ChannelId,
    format::Codec,
    media::{Direction, MediaData, MediaKind},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::input::Event as InputEvent;
use crate::metrics_sink::MetricsSink;

/// Events emitted by [`E2eClient`] for the test harness to observe.
#[derive(Debug, Clone)]
pub enum E2eEvent {
    /// ICE/DTLS connection established.
    Connected,
    /// The `input` data channel opened.
    DataChannelOpen,
    /// A media track was negotiated (video or audio).
    TrackAdded(MediaKind),
    /// A video frame was received and fed to the sink.
    VideoFrame { bytes: usize },
    /// An Opus audio packet was received.
    AudioPacket { bytes: usize },
    /// A JSON message arrived on the data channel (cursor/clipboard replay).
    DataChannelMessage(String),
}

/// Headless WebRTC peer for end-to-end tests.
pub struct E2eClient {
    rtc: Rtc,
    socket: Arc<UdpSocket>,
    /// Real local candidate addresses (no 0.0.0.0).
    local_candidates: Vec<SocketAddr>,
    video_mid: Option<str0m::media::Mid>,
    audio_mid: Option<str0m::media::Mid>,
    dc_channel_id: Option<ChannelId>,
    connected: bool,
    /// Data channel open flag (server side confirms via ChannelOpen).
    dc_open: bool,
    sink: MetricsSink,
    /// Received candidate strings from the server (not used for lumen, which
    /// does not trickle candidates back, but kept for protocol fidelity).
    remote_candidates: HashSet<String>,
    session_id: Option<String>,
    /// Events queued for the harness.
    events: Vec<E2eEvent>,
}

impl E2eClient {
    /// Create a client bound to an ephemeral UDP port.
    ///
    /// `sink` receives reassembled media; pass `MetricsSink::new()` for
    /// counters-only or `MetricsSink::with_decoder(w, h)` to also decode video
    /// with ffmpeg.
    pub fn new(sink: MetricsSink) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").context("bind e2e UDP socket")?;
        socket.set_nonblocking(true)?;
        let port = socket.local_addr()?.port();
        let socket = Arc::new(socket);

        let mut rtc = Rtc::builder().build(Instant::now());

        // Register the loopback host candidate (same-machine testing).
        let loopback: SocketAddr = ([127, 0, 0, 1], port).into();
        if let Ok(c) = Candidate::host(loopback, "udp") {
            rtc.add_local_candidate(c);
        }

        // Also register the outbound LAN IP when available so tests running
        // against a container on a different network namespace can connect.
        let mut local_candidates = vec![loopback];
        if let Ok(probe) = UdpSocket::bind("0.0.0.0:0") {
            if probe.connect("8.8.8.8:80").is_ok() {
                if let Ok(ip) = probe.local_addr() {
                    let lan: SocketAddr = (ip.ip(), port).into();
                    if lan.ip() != loopback.ip() {
                        if let Ok(c) = Candidate::host(lan, "udp") {
                            rtc.add_local_candidate(c);
                            local_candidates.push(lan);
                        }
                    }
                }
            }
        }

        Ok(Self {
            rtc,
            socket,
            local_candidates,
            video_mid: None,
            audio_mid: None,
            dc_channel_id: None,
            connected: false,
            dc_open: false,
            sink,
            remote_candidates: HashSet::new(),
            session_id: None,
            events: Vec::new(),
        })
    }

    /// Create the SDP offer (recvonly video + audio, `input` data channel) and
    /// return `(offer_sdp, pending)`. The caller sends `offer_sdp` over
    /// signaling; apply the answer with [`E2eClient::apply_answer`], passing
    /// the returned `pending` handle.
    pub fn create_offer(&mut self) -> Result<(String, SdpPendingOffer)> {
        let mut changes = self.rtc.sdp_api();
        // recvonly video + audio, matching the browser client's transceivers.
        changes.add_media(
            MediaKind::Video,
            Direction::RecvOnly,
            Some("lumen-e2e".into()),
            Some("video".into()),
            None,
        );
        changes.add_media(
            MediaKind::Audio,
            Direction::RecvOnly,
            Some("lumen-e2e".into()),
            Some("audio".into()),
            None,
        );
        // The browser opens the `input` data channel; str0m negotiates it via
        // SDP m=application. Adding it here means the server's answer includes
        // the SCTP association and ChannelOpen fires without a re-negotiation.
        changes.add_channel("input".into());

        let (offer, pending) = changes
            .apply()
            .ok_or_else(|| anyhow!("no SDP offer produced"))?;
        Ok((offer.to_sdp_string(), pending))
    }

    /// Apply the server's answer SDP.
    pub fn apply_answer(&mut self, pending: SdpPendingOffer, answer_sdp: &str) -> Result<()> {
        let answer = SdpAnswer::from_sdp_string(answer_sdp)
            .map_err(|e| anyhow!("parse answer SDP: {e:?}"))?;
        self.rtc.sdp_api().accept_answer(pending, answer)?;
        Ok(())
    }

    /// Add a remote ICE candidate string (server-trickled candidates).
    pub fn add_remote_candidate(&mut self, candidate: &str) {
        if let Ok(c) = Candidate::from_sdp_string(candidate) {
            self.rtc.add_remote_candidate(c);
            self.remote_candidates.insert(candidate.to_string());
        }
    }

    /// Record the session id from the answer message.
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = Some(id);
    }

    /// The session id received with the answer, if any.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Whether ICE + DTLS are connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Whether the data channel is open.
    #[must_use]
    pub fn is_dc_open(&self) -> bool {
        self.dc_open
    }

    /// Immutable access to the metrics sink.
    #[must_use]
    pub fn sink(&self) -> &MetricsSink {
        &self.sink
    }

    /// Mutable access to the metrics sink (for decoder control).
    pub fn sink_mut(&mut self) -> &mut MetricsSink {
        &mut self.sink
    }

    /// Send an input event on the data channel if it is open.
    ///
    /// Returns `false` when the channel is not open or the write was rejected.
    pub fn send_input(&mut self, ev: InputEvent) -> bool {
        let Some(cid) = self.dc_channel_id else {
            return false;
        };
        let json = serde_json::to_vec(&ev.to_json()).unwrap_or_default();
        let result = match self.rtc.channel(cid) {
            Some(mut channel) => channel.write(false, &json).unwrap_or(false),
            None => false,
        };
        result
    }

    /// Drain queued events for the harness.
    pub fn drain_events(&mut self) -> Vec<E2eEvent> {
        std::mem::take(&mut self.events)
    }

    /// Drive the session once: feed pending UDP packets into str0m, process
    /// outputs, and return whether another immediate drive is warranted.
    ///
    /// Mirrors `WebRtcSession::drive()` from lumen-webrtc.
    pub fn drive(&mut self) -> Result<bool> {
        let now = Instant::now();

        // Drain incoming UDP (non-blocking).
        let mut buf = [0u8; 2048];
        loop {
            match self.socket.recv_from(&mut buf) {
                Ok((n, remote_addr)) => {
                    let destination = self.resolve_local_addr(remote_addr.ip());
                    let recv = Receive {
                        proto: Protocol::Udp,
                        source: remote_addr,
                        destination,
                        contents: (&buf[..n]).try_into()?,
                    };
                    let _ = self.rtc.handle_input(Input::Receive(now, recv));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let _ = self.rtc.handle_input(Input::Timeout(now));

        // Drain str0m output.
        let mut more_work = false;
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Transmit(t)) => {
                    let _ = self.socket.send_to(&t.contents, t.destination);
                    more_work = true;
                }
                Ok(Output::Timeout(next)) => {
                    if next <= now {
                        more_work = true;
                    }
                    break;
                }
                Ok(Output::Event(event)) => {
                    self.handle_event(event)?;
                    more_work = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(more_work)
    }

    /// Run the drive loop until `duration` elapses or `stop` fires.
    pub async fn run_for(&mut self, duration: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let more = self.drive()?;
            if more {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        Ok(())
    }

    fn handle_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Connected => {
                tracing::info!("e2e client: ICE + DTLS connected");
                self.connected = true;
                self.events.push(E2eEvent::Connected);
            }
            Event::IceConnectionStateChange(state) => {
                tracing::debug!("e2e client: ICE state {state:?}");
            }
            Event::ChannelOpen(cid, label) => {
                tracing::info!("e2e client: data channel open (id={cid:?}, label={label})");
                self.dc_channel_id = Some(cid);
                self.dc_open = true;
                self.events.push(E2eEvent::DataChannelOpen);
            }
            Event::ChannelClose(cid) => {
                tracing::warn!("e2e client: data channel closed (id={cid:?})");
                if self.dc_channel_id == Some(cid) {
                    self.dc_open = false;
                }
            }
            Event::ChannelData(data) => {
                let text = String::from_utf8_lossy(&data.data).into_owned();
                self.events.push(E2eEvent::DataChannelMessage(text));
            }
            Event::MediaAdded(added) => {
                tracing::info!("e2e client: media added {:?} ({:?})", added.mid, added.kind);
                match added.kind {
                    MediaKind::Video => self.video_mid = Some(added.mid),
                    MediaKind::Audio => self.audio_mid = Some(added.mid),
                }
                self.events.push(E2eEvent::TrackAdded(added.kind));
            }
            Event::MediaData(data) => {
                self.handle_media_data(data)?;
            }
            Event::KeyframeRequest(_) => {
                tracing::debug!("e2e client: keyframe requested by remote");
            }
            Event::Closed => {
                tracing::warn!("e2e client: session closed by remote");
            }
            _ => {}
        }
        Ok(())
    }

    #[allow(clippy::needless_pass_by_value)]
    fn handle_media_data(&mut self, data: MediaData) -> Result<()> {
        // str0m does not emit MediaAdded for the offerer's own recvonly
        // tracks, so video_mid/audio_mid may be unset. Classify incoming
        // media by codec instead: H264/H265 → video, Opus → audio.
        let codec = data.params.spec().codec;
        match codec {
            Codec::H264 | Codec::H265 => {
                if self.video_mid.is_none() {
                    self.video_mid = Some(data.mid);
                }
                self.sink.push_video_frame(&data.data);
                self.events.push(E2eEvent::VideoFrame {
                    bytes: data.data.len(),
                });
            }
            Codec::Opus => {
                if self.audio_mid.is_none() {
                    self.audio_mid = Some(data.mid);
                }
                self.sink.push_audio_packet(&data.data);
                self.events.push(E2eEvent::AudioPacket {
                    bytes: data.data.len(),
                });
            }
            other => {
                tracing::debug!("e2e client: ignoring media codec {other:?}");
            }
        }
        Ok(())
    }

    /// Resolve which local candidate address a packet from `source_ip` arrived on.
    fn resolve_local_addr(&self, source_ip: std::net::IpAddr) -> SocketAddr {
        let prefer_loopback = source_ip.is_loopback();
        self.local_candidates
            .iter()
            .find(|a| a.ip().is_loopback() == prefer_loopback)
            .or_else(|| self.local_candidates.first())
            .copied()
            .unwrap_or_else(|| {
                self.socket
                    .local_addr()
                    .unwrap_or(([127, 0, 0, 1], 0).into())
            })
    }
}

/// Connect to a lumen signaling WebSocket and run the full handshake.
///
/// Returns the connected client (caller must drive it via [`E2eClient::drive`]
/// or [`E2eClient::run_for`]) and the session id from the answer message.
///
/// **Important:** the signaling WebSocket is kept alive for the lifetime of
/// the returned handle — lumen tears down the session when the WS closes, so
/// the caller must not drop it until done. Use [`SignalingConnection`] which
/// bundles both.
pub async fn connect_and_handshake(
    signal_url: &str,
    sink: MetricsSink,
) -> Result<(SignalingConnection, String)> {
    let (ws_stream, _) = connect_async(signal_url)
        .await
        .with_context(|| format!("connect signaling {signal_url}"))?;
    let (mut ws_sink, mut ws_stream) = ws_stream.split();

    let mut client = E2eClient::new(sink)?;
    let (offer, pending) = client.create_offer()?;
    let offer_msg = serde_json::json!({ "type": "offer", "sdp": offer });
    ws_sink
        .send(Message::Text(offer_msg.to_string().into()))
        .await?;

    // Wait for the answer.
    let session_id;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("timed out waiting for SDP answer"));
        }
        match tokio::time::timeout(remaining, ws_stream.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let msg: serde_json::Value = serde_json::from_str(&text)?;
                match msg["type"].as_str() {
                    Some("answer") => {
                        let sdp = msg["sdp"]
                            .as_str()
                            .ok_or_else(|| anyhow!("answer missing sdp"))?;
                        client.apply_answer(pending, sdp)?;
                        session_id = msg["session_id"].as_str().map(String::from);
                        if let Some(id) = &session_id {
                            client.set_session_id(id.clone());
                        }
                        break;
                    }
                    Some("candidate") => {
                        if let Some(c) = msg["candidate"].as_str() {
                            client.add_remote_candidate(c);
                        }
                    }
                    Some("error") => {
                        return Err(anyhow!(
                            "server error: {}",
                            msg["message"].as_str().unwrap_or("unknown")
                        ));
                    }
                    _ => {}
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => return Err(anyhow!("websocket error: {e}")),
            Ok(None) => return Err(anyhow!("signaling closed before answer")),
            Err(_) => return Err(anyhow!("timed out waiting for SDP answer")),
        }
    }

    Ok((
        SignalingConnection {
            client,
            ws_sink,
            ws_stream,
        },
        session_id.unwrap_or_default(),
    ))
}

/// A connected lumen session: the WebRTC client plus the live signaling
/// WebSocket. Both must stay alive together — dropping the WS tears down the
/// server-side session.
pub struct SignalingConnection {
    /// The WebRTC client (drive it, send input, read events).
    pub client: E2eClient,
    /// Signaling sink half — used to send resize/settings and kept alive so the
    /// WebSocket is not dropped.
    ws_sink: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    /// Signaling stream half — kept alive; also usable to read server pushes
    /// (metrics, spaces, etc.).
    pub ws_stream: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
}

impl SignalingConnection {
    /// Send a raw JSON signaling message (e.g. `resize`, `request_settings`).
    ///
    /// Returns `false` if the send failed (e.g. the socket is closed).
    pub async fn send_signal(&mut self, msg: serde_json::Value) -> bool {
        use futures_util::SinkExt;
        self.ws_sink
            .send(Message::Text(msg.to_string().into()))
            .await
            .is_ok()
    }
}
