use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::Serialize;
use tokio::sync::{watch, Mutex, RwLock};
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info, warn};
use uuid::Uuid;
use webrtc::{
    api::{
        interceptor_registry::register_default_interceptors,
        media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS},
        setting_engine::SettingEngine,
        APIBuilder, API,
    },
    ice_transport::ice_connection_state::RTCIceConnectionState,
    interceptor::registry::Registry,
    peer_connection::{
        configuration::RTCConfiguration, peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription, RTCPeerConnection,
    },
    rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication,
    rtp_transceiver::{
        rtp_codec::{RTCRtpCodecCapability, RTPCodecType},
        rtp_transceiver_direction::RTCRtpTransceiverDirection,
        RTCPFeedback,
    },
    track::{
        track_local::{track_local_static_rtp::TrackLocalStaticRTP, TrackLocal, TrackLocalWriter},
        track_remote::TrackRemote,
    },
};

use crate::updater::{AppUpdater, UpdateStatus, CURRENT_VERSION, PROTOCOL_VERSION};

pub const MDNS_SERVICE_TYPE: &str = "_obsdisplay._tcp.local.";
pub const DEFAULT_PORT: u16 = 8080;

struct WhipSession {
    id: String,
    pc: Arc<RTCPeerConnection>,
    video_ssrc: AtomicU64,
}

pub struct RtpContinuity {
    initialized: AtomicBool,
    last_out_seq: AtomicU16,
    last_out_ts: AtomicU32,
}

impl RtpContinuity {
    pub fn new() -> Self {
        Self {
            initialized: AtomicBool::new(false),
            last_out_seq: AtomicU16::new(0),
            last_out_ts: AtomicU32::new(0),
        }
    }

    pub fn compute_session_offsets(
        &self,
        first_seq: u16,
        first_ts: u32,
        ts_step: u32,
    ) -> (u16, u32) {
        if !self.initialized.swap(true, Ordering::SeqCst) {
            self.last_out_seq.store(first_seq, Ordering::Relaxed);
            self.last_out_ts.store(first_ts, Ordering::Relaxed);
            (0, 0)
        } else {
            let target_seq = self.last_out_seq.load(Ordering::Relaxed).wrapping_add(1);
            let target_ts = self
                .last_out_ts
                .load(Ordering::Relaxed)
                .wrapping_add(ts_step);
            (
                target_seq.wrapping_sub(first_seq),
                target_ts.wrapping_sub(first_ts),
            )
        }
    }

    pub fn record_out(&self, out_seq: u16, out_ts: u32) {
        self.last_out_seq.store(out_seq, Ordering::Relaxed);
        self.last_out_ts.store(out_ts, Ordering::Relaxed);
    }

    pub fn next_seq(&self, first_seq_hint: u16) -> u16 {
        if !self.initialized.swap(true, Ordering::SeqCst) {
            self.last_out_seq.store(first_seq_hint, Ordering::Relaxed);
            first_seq_hint
        } else {
            let next = self.last_out_seq.load(Ordering::Relaxed).wrapping_add(1);
            self.last_out_seq.store(next, Ordering::Relaxed);
            next
        }
    }

    pub fn compute_ts_offset(&self, first_ts: u32, ts_step: u32) -> u32 {
        let prev_ts = self.last_out_ts.load(Ordering::Relaxed);
        if prev_ts == 0 {
            0
        } else {
            prev_ts.wrapping_add(ts_step).wrapping_sub(first_ts)
        }
    }

    pub fn record_ts(&self, out_ts: u32) {
        self.last_out_ts.store(out_ts, Ordering::Relaxed);
    }
}

/// Caches H.264 SPS (NAL 7) and PPS (NAL 8) from SDP `sprop-parameter-sets` and live RTP packets,
/// and synthesizes an RFC 6184 STAP-A (NAL 24) `[SPS, PPS]` payload before IDR keyframes whenever
/// the upstream encoder (e.g. NVENC without repeat_headers) omits in-band parameter sets.
#[derive(Default)]
pub struct H264ParamCache {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    saw_params_before_idr: bool,
}

impl H264ParamCache {
    pub fn seed_from_sdp(&mut self, sdp: &str) {
        for line in sdp.lines() {
            if let Some(idx) = line.find("sprop-parameter-sets=") {
                let rest = &line[idx + "sprop-parameter-sets=".len()..];
                let param_str = rest.split(';').next().unwrap_or("").trim();
                let mut parts = param_str.split(',');
                if let (Some(b64_sps), Some(b64_pps)) = (parts.next(), parts.next()) {
                    if let Ok(sps_bytes) = BASE64_STANDARD.decode(b64_sps.trim()) {
                        if !sps_bytes.is_empty() && (sps_bytes[0] & 0x1F) == 7 {
                            self.sps = Some(sps_bytes);
                        }
                    }
                    if let Ok(pps_bytes) = BASE64_STANDARD.decode(b64_pps.trim()) {
                        if !pps_bytes.is_empty() && (pps_bytes[0] & 0x1F) == 8 {
                            self.pps = Some(pps_bytes);
                        }
                    }
                }
            }
        }
    }

    /// Inspects an incoming H.264 RTP payload. If it is the start of an IDR keyframe and
    /// SPS/PPS were not just emitted in-band, returns a ready-to-send RFC 6184 STAP-A payload.
    pub fn inspect_and_maybe_build_stap_a(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        let nal_type = payload[0] & 0x1F;
        match nal_type {
            7 => {
                self.sps = Some(payload.to_vec());
                self.saw_params_before_idr = true;
                None
            }
            8 => {
                self.pps = Some(payload.to_vec());
                self.saw_params_before_idr = true;
                None
            }
            24 => {
                // STAP-A: [header(1B), len(2B), nalu..., len(2B), nalu...]
                let mut pos = 1usize;
                let mut has_idr = false;
                while pos + 2 <= payload.len() {
                    let nalu_len = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                    pos += 2;
                    if nalu_len == 0 || pos + nalu_len > payload.len() {
                        break;
                    }
                    let nalu = &payload[pos..pos + nalu_len];
                    let inner_type = nalu[0] & 0x1F;
                    if inner_type == 7 {
                        self.sps = Some(nalu.to_vec());
                        self.saw_params_before_idr = true;
                    } else if inner_type == 8 {
                        self.pps = Some(nalu.to_vec());
                        self.saw_params_before_idr = true;
                    } else if inner_type == 5 {
                        has_idr = true;
                    }
                    pos += nalu_len;
                }
                if has_idr && !self.saw_params_before_idr {
                    self.build_stap_a()
                } else {
                    if has_idr {
                        self.saw_params_before_idr = false;
                    }
                    None
                }
            }
            5 => {
                let inject = if !self.saw_params_before_idr {
                    self.build_stap_a()
                } else {
                    None
                };
                self.saw_params_before_idr = false;
                inject
            }
            28 if payload.len() >= 2 => {
                // FU-A fragmented NALU
                let fu_header = payload[1];
                let is_start = (fu_header & 0x80) != 0;
                let inner_type = fu_header & 0x1F;
                if is_start && inner_type == 5 {
                    let inject = if !self.saw_params_before_idr {
                        self.build_stap_a()
                    } else {
                        None
                    };
                    self.saw_params_before_idr = false;
                    inject
                } else {
                    if is_start && (1..=4).contains(&inner_type) {
                        self.saw_params_before_idr = false;
                    }
                    None
                }
            }
            1..=4 => {
                self.saw_params_before_idr = false;
                None
            }
            _ => None,
        }
    }

    fn build_stap_a(&self) -> Option<Vec<u8>> {
        let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
            return None;
        };
        if sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
            return None;
        }
        let mut out = Vec::with_capacity(1 + 2 + sps.len() + 2 + pps.len());
        out.push(0x78); // F=0, NRI=3 (0x60), Type=24 STAP-A (0x18)
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
        Some(out)
    }
}

pub struct ViewerRecord {
    pub id: String,
    pub client_key: Option<String>,
    pub remote_ip: String,
    pub connected_at: Instant,
    pub pc: Arc<RTCPeerConnection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ViewerSummary {
    pub full_id: String,
    pub id: String,
    pub remote_ip: String,
    pub connected_secs: u64,
}

pub struct StreamingState {
    pub server_name: String,
    pub port: u16,
    pub lan_ips: Vec<Ipv4Addr>,
    pub mdns_active: bool,
    webrtc_api: API,
    video_track: Arc<TrackLocalStaticRTP>,
    audio_track: Arc<TrackLocalStaticRTP>,
    video_continuity: RtpContinuity,
    audio_continuity: RtpContinuity,
    active_whip: RwLock<Option<Arc<WhipSession>>>,
    viewers: Mutex<HashMap<String, ViewerRecord>>,
    pub stream_active: AtomicBool,
    pub video_packets: AtomicU64,
    pub video_bytes: AtomicU64,
    pub video_bitrate_kbps: AtomicU64,
    pub audio_packets: AtomicU64,
    pub stream_epoch: AtomicU64,
    pli_tx: watch::Sender<u64>,
    pub updater: Arc<AppUpdater>,
}

#[derive(Serialize)]
pub struct ServerInfoResponse {
    pub server_name: String,
    pub version: &'static str,
    pub protocol_version: u32,
    pub port: u16,
    pub lan_ips: Vec<String>,
    pub mdns_active: bool,
    pub whip_endpoint: String,
    pub whep_endpoint: String,
    pub stream_active: bool,
    pub stream_epoch: u64,
    pub viewer_count: usize,
    pub viewers: Vec<ViewerSummary>,
    pub video_packets: u64,
    pub video_bitrate_kbps: u64,
    pub audio_packets: u64,
    pub update_ready_version: Option<String>,
}

#[derive(Serialize)]
struct UpdateStatusResponse {
    current_version: &'static str,
    protocol_version: u32,
    #[serde(flatten)]
    status: UpdateStatus,
}

#[derive(Serialize)]
struct UpdateActionResponse {
    ok: bool,
    message: String,
    restarting_to: Option<String>,
}

impl StreamingState {
    pub async fn disconnect_viewer(&self, target_id: &str) -> bool {
        let removed = {
            let mut guard = self.viewers.lock().await;
            let found_key = guard
                .keys()
                .find(|k| *k == target_id || k.starts_with(target_id))
                .cloned();
            found_key.and_then(|k| guard.remove(&k))
        };
        if let Some(rec) = removed {
            let _ = rec.pc.close().await;
            true
        } else {
            false
        }
    }

    pub async fn snapshot(&self) -> ServerInfoResponse {
        let viewers_guard = self.viewers.lock().await;
        let now = Instant::now();
        let mut viewers: Vec<ViewerSummary> = viewers_guard
            .values()
            .map(|v| ViewerSummary {
                full_id: v.id.clone(),
                id: v.id.chars().take(8).collect(),
                remote_ip: v.remote_ip.clone(),
                connected_secs: now.duration_since(v.connected_at).as_secs(),
            })
            .collect();
        viewers.sort_by_key(|v| v.connected_secs);

        ServerInfoResponse {
            server_name: self.server_name.clone(),
            version: CURRENT_VERSION,
            protocol_version: PROTOCOL_VERSION,
            port: self.port,
            lan_ips: self.lan_ips.iter().map(|ip| ip.to_string()).collect(),
            mdns_active: self.mdns_active,
            whip_endpoint: "/whip".to_string(),
            whep_endpoint: "/whep".to_string(),
            stream_active: self.stream_active.load(Ordering::Relaxed),
            stream_epoch: self.stream_epoch.load(Ordering::Relaxed),
            viewer_count: viewers.len(),
            viewers,
            video_packets: self.video_packets.load(Ordering::Relaxed),
            video_bitrate_kbps: self.video_bitrate_kbps.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            update_ready_version: self.updater.ready_version().await,
        }
    }
}

pub async fn start_streaming_server(
    port: u16,
    updater: Arc<AppUpdater>,
) -> Result<(Arc<StreamingState>, Option<ServiceDaemon>)> {
    let host_label = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "OBS-Desktop".to_string());

    let lan_ips = detect_lan_ipv4s();
    let webrtc_api = build_webrtc_api()?;

    let video_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![
                RTCPFeedback {
                    typ: "nack".to_owned(),
                    parameter: String::new(),
                },
                RTCPFeedback {
                    typ: "nack".to_owned(),
                    parameter: "pli".to_owned(),
                },
            ],
        },
        "video".to_owned(),
        "obs-lan-stream".to_owned(),
    ));

    let audio_track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48000,
            channels: 2,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![],
        },
        "audio".to_owned(),
        "obs-lan-stream".to_owned(),
    ));

    let mdns_guard = start_mdns_advertisement(&host_label, port, &lan_ips);
    let mdns_active = mdns_guard.is_some();

    let (pli_tx, _) = watch::channel(0u64);

    let state = Arc::new(StreamingState {
        server_name: host_label,
        port,
        lan_ips,
        mdns_active,
        webrtc_api,
        video_track,
        audio_track,
        video_continuity: RtpContinuity::new(),
        audio_continuity: RtpContinuity::new(),
        active_whip: RwLock::new(None),
        viewers: Mutex::new(HashMap::new()),
        stream_active: AtomicBool::new(false),
        video_packets: AtomicU64::new(0),
        video_bytes: AtomicU64::new(0),
        video_bitrate_kbps: AtomicU64::new(0),
        audio_packets: AtomicU64::new(0),
        stream_epoch: AtomicU64::new(0),
        pli_tx,
        updater,
    });

    // Spawn 1-second bitrate meter task
    {
        let meter_state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut prev_bytes = meter_state.video_bytes.load(Ordering::Relaxed);
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let curr_bytes = meter_state.video_bytes.load(Ordering::Relaxed);
                let delta_bytes = curr_bytes.saturating_sub(prev_bytes);
                prev_bytes = curr_bytes;
                let kbps = (delta_bytes * 8) / 1000;
                meter_state
                    .video_bitrate_kbps
                    .store(kbps, Ordering::Relaxed);
            }
        });
    }

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers(Any);

    let app = Router::new()
        .route("/", get(index_page))
        .route("/api/info", get(get_info))
        .route("/api/update/status", get(get_update_status))
        .route("/api/update/check", post(trigger_update_check))
        .route("/api/update/apply", post(apply_update))
        .route("/whip", post(handle_whip))
        .route("/whip/:id", delete(delete_whip))
        .route("/whep", post(handle_whep))
        .route("/whep/:id", delete(delete_whep))
        .layer(cors)
        .with_state(Arc::clone(&state));

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("端口 {} 绑定失败，请检查是否已被占用", port))?;

    tokio::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            error!("HTTP/WebRTC server exited with error: {}", e);
        }
    });

    Ok((state, mdns_guard))
}

fn build_webrtc_api() -> Result<API> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)?;

    let mut setting_engine = SettingEngine::default();
    setting_engine.set_include_loopback_candidate(true);

    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build())
}

fn detect_lan_ipv4s() -> Vec<Ipv4Addr> {
    let mut primary = Vec::new();
    let mut secondary = Vec::new();

    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (name, ip) in ifaces {
            if let IpAddr::V4(v4) = ip {
                if v4.is_loopback() || v4.is_link_local() {
                    continue;
                }
                let lower = name.to_lowercase();
                let is_virtual = lower.contains("vethernet")
                    || lower.contains("wsl")
                    || lower.contains("docker")
                    || lower.contains("vmware")
                    || lower.contains("virtualbox");
                if is_virtual {
                    secondary.push(v4);
                } else if !primary.contains(&v4) {
                    primary.push(v4);
                }
            }
        }
    }

    if primary.is_empty() {
        if let Ok(IpAddr::V4(v4)) = local_ip_address::local_ip() {
            if !v4.is_loopback() {
                primary.push(v4);
            }
        }
        for ip in secondary {
            if !primary.contains(&ip) {
                primary.push(ip);
            }
        }
    }
    primary
}

fn start_mdns_advertisement(
    host_label: &str,
    port: u16,
    lan_ips: &[Ipv4Addr],
) -> Option<ServiceDaemon> {
    let mdns = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            warn!("Failed to start mDNS daemon: {}", e);
            return None;
        }
    };

    let clean_host: String = host_label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let hostname = format!("{}.local.", clean_host);
    let instance_name = format!("OBS-{}", clean_host);

    let ips: Vec<IpAddr> = lan_ips.iter().copied().map(IpAddr::V4).collect();
    let properties = [
        ("path", "/whep"),
        ("info", "/api/info"),
        ("proto", "whep"),
        ("name", host_label),
    ];

    let service_info = if ips.is_empty() {
        ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &hostname,
            "",
            port,
            &properties[..],
        )
        .map(|s| s.enable_addr_auto())
    } else {
        ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &hostname,
            ips.as_slice(),
            port,
            &properties[..],
        )
    };

    match service_info {
        Ok(info) => {
            if let Err(e) = mdns.register(info) {
                warn!("Failed to register mDNS service: {}", e);
            } else {
                info!(
                    "mDNS service registered as '{}' on port {}",
                    instance_name, port
                );
            }
        }
        Err(e) => warn!("Invalid mDNS service info: {}", e),
    }

    Some(mdns)
}

async fn get_info(State(state): State<Arc<StreamingState>>) -> Json<ServerInfoResponse> {
    Json(state.snapshot().await)
}

async fn get_update_status(State(state): State<Arc<StreamingState>>) -> Json<UpdateStatusResponse> {
    Json(UpdateStatusResponse {
        current_version: CURRENT_VERSION,
        protocol_version: PROTOCOL_VERSION,
        status: state.updater.status().await,
    })
}

async fn trigger_update_check(
    State(state): State<Arc<StreamingState>>,
) -> Json<UpdateActionResponse> {
    let updater = Arc::clone(&state.updater);
    tokio::spawn(async move {
        let _ = updater.check_and_stage().await;
    });
    Json(UpdateActionResponse {
        ok: true,
        message: "已触发后台更新检查".to_string(),
        restarting_to: None,
    })
}

async fn apply_update(
    State(state): State<Arc<StreamingState>>,
) -> (StatusCode, Json<UpdateActionResponse>) {
    match state.updater.apply_staged_update().await {
        Ok(ver) => (
            StatusCode::OK,
            Json(UpdateActionResponse {
                ok: true,
                message: format!("正在安装并重启升级至 v{}", ver),
                restarting_to: Some(ver),
            }),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(UpdateActionResponse {
                ok: false,
                message: e.to_string(),
                restarting_to: None,
            }),
        ),
    }
}

async fn request_keyframe(state: &StreamingState) {
    let next = state.pli_tx.borrow().wrapping_add(1);
    let _ = state.pli_tx.send(next);

    let maybe_whip = { state.active_whip.read().await.clone() };
    if let Some(whip) = maybe_whip {
        let ssrc = whip.video_ssrc.load(Ordering::Relaxed) as u32;
        if ssrc != 0 {
            let pli = PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc: ssrc,
            };
            if let Err(e) = whip.pc.write_rtcp(&[Box::new(pli)]).await {
                warn!("Failed to send RTCP PLI to OBS: {}", e);
            }
        }
    }
}

async fn handle_whip(
    State(state): State<Arc<StreamingState>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)> {
    let offer_sdp = String::from_utf8(body.to_vec())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid UTF-8 SDP: {}", e)))?;

    let prev_whip = { state.active_whip.write().await.take() };
    if let Some(prev) = prev_whip {
        info!("Closing previous WHIP session {}", prev.id);
        let _ = prev.pc.close().await;
    }

    let pc = Arc::new(
        state
            .webrtc_api
            .new_peer_connection(RTCConfiguration {
                ice_servers: vec![],
                ..Default::default()
            })
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
    );

    let session_id = Uuid::new_v4().to_string();
    let whip_session = Arc::new(WhipSession {
        id: session_id.clone(),
        pc: pc.clone(),
        video_ssrc: AtomicU64::new(0),
    });

    {
        let state_clone = state.clone();
        let sid = session_id.clone();
        pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
            let state_inner = state_clone.clone();
            let sid_inner = sid.clone();
            Box::pin(async move {
                info!("OBS WHIP [{}] peer connection state: {}", sid_inner, s);
                match s {
                    RTCPeerConnectionState::Connected => {
                        state_inner.stream_active.store(true, Ordering::Relaxed);
                        state_inner.stream_epoch.fetch_add(1, Ordering::Relaxed);
                    }
                    RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Closed => {
                        let current_matches = state_inner
                            .active_whip
                            .read()
                            .await
                            .as_ref()
                            .map(|w| w.id == sid_inner)
                            .unwrap_or(false);
                        if current_matches {
                            state_inner.stream_active.store(false, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
            })
        }));
    }

    let offer_sdp_for_params = offer_sdp.clone();

    {
        let state_clone = state.clone();
        let whip_ref = whip_session.clone();
        pc.on_track(Box::new(
            move |track: Arc<TrackRemote>, _receiver, _transceiver| {
                let state_inner = state_clone.clone();
                let whip_inner = whip_ref.clone();
                let sdp_copy = offer_sdp_for_params.clone();
                Box::pin(async move {
                    let kind = track.kind();
                    let ssrc = track.ssrc();
                    let mime = track.codec().capability.mime_type;
                    info!(
                        "OBS WHIP track arrived: kind={}, codec={}, ssrc={}",
                        kind, mime, ssrc
                    );

                    if kind == RTPCodecType::Video {
                        whip_inner.video_ssrc.store(ssrc as u64, Ordering::Relaxed);
                        state_inner.stream_active.store(true, Ordering::Relaxed);

                        let pc_pli = whip_inner.pc.clone();
                        let mut pli_rx = state_inner.pli_tx.subscribe();
                        tokio::spawn(async move {
                            let _ = pc_pli
                                .write_rtcp(&[Box::new(PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc: ssrc,
                                })])
                                .await;
                            while pli_rx.changed().await.is_ok() {
                                let _ = pc_pli
                                    .write_rtcp(&[Box::new(PictureLossIndication {
                                        sender_ssrc: 0,
                                        media_ssrc: ssrc,
                                    })])
                                    .await;
                            }
                        });

                        let out_track = state_inner.video_track.clone();
                        tokio::spawn(async move {
                            let mut ts_offset: Option<u32> = None;
                            let mut param_cache = H264ParamCache::default();
                            param_cache.seed_from_sdp(&sdp_copy);

                            while let Ok((mut rtp_pkt, _)) = track.read_rtp().await {
                                let ts_off = *ts_offset.get_or_insert_with(|| {
                                    state_inner
                                        .video_continuity
                                        .compute_ts_offset(rtp_pkt.header.timestamp, 3000)
                                });
                                let mapped_ts = rtp_pkt.header.timestamp.wrapping_add(ts_off);
                                state_inner.video_continuity.record_ts(mapped_ts);

                                // Auto-inject cached SPS+PPS (STAP-A) before IDR keyframes so late-joining phones decode instantly!
                                if let Some(stap_payload) = param_cache
                                    .inspect_and_maybe_build_stap_a(rtp_pkt.payload.as_ref())
                                {
                                    let mut stap_pkt = rtp_pkt.clone();
                                    stap_pkt.header.marker = false;
                                    stap_pkt.header.timestamp = mapped_ts;
                                    stap_pkt.header.sequence_number = state_inner
                                        .video_continuity
                                        .next_seq(rtp_pkt.header.sequence_number);
                                    stap_pkt.payload = stap_payload.into();
                                    let _ = out_track.write_rtp(&stap_pkt).await;
                                }

                                rtp_pkt.header.timestamp = mapped_ts;
                                rtp_pkt.header.sequence_number = state_inner
                                    .video_continuity
                                    .next_seq(rtp_pkt.header.sequence_number);

                                state_inner.video_packets.fetch_add(1, Ordering::Relaxed);
                                state_inner
                                    .video_bytes
                                    .fetch_add(rtp_pkt.payload.len() as u64, Ordering::Relaxed);
                                if let Err(e) = out_track.write_rtp(&rtp_pkt).await {
                                    error!("Error writing video RTP: {}", e);
                                    break;
                                }
                            }
                            info!("OBS video track ended");
                        });
                    } else if kind == RTPCodecType::Audio {
                        let out_track = state_inner.audio_track.clone();
                        tokio::spawn(async move {
                            let mut offsets: Option<(u16, u32)> = None;
                            while let Ok((mut rtp_pkt, _)) = track.read_rtp().await {
                                let (seq_off, ts_off) = *offsets.get_or_insert_with(|| {
                                    state_inner.audio_continuity.compute_session_offsets(
                                        rtp_pkt.header.sequence_number,
                                        rtp_pkt.header.timestamp,
                                        960,
                                    )
                                });
                                rtp_pkt.header.sequence_number =
                                    rtp_pkt.header.sequence_number.wrapping_add(seq_off);
                                rtp_pkt.header.timestamp =
                                    rtp_pkt.header.timestamp.wrapping_add(ts_off);
                                state_inner.audio_continuity.record_out(
                                    rtp_pkt.header.sequence_number,
                                    rtp_pkt.header.timestamp,
                                );

                                state_inner.audio_packets.fetch_add(1, Ordering::Relaxed);
                                if let Err(e) = out_track.write_rtp(&rtp_pkt).await {
                                    error!("Error writing audio RTP: {}", e);
                                    break;
                                }
                            }
                            info!("OBS audio track ended");
                        });
                    }
                })
            },
        ));
    }

    let offer = RTCSessionDescription::offer(offer_sdp)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid SDP offer: {}", e)))?;

    pc.set_remote_description(offer).await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("set_remote_description failed: {}", e),
        )
    })?;

    let mut gather_complete = pc.gathering_complete_promise().await;

    let answer = pc
        .create_answer(None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    pc.set_local_description(answer)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let _ = tokio::time::timeout(Duration::from_secs(2), gather_complete.recv()).await;

    let local_desc = pc
        .local_description()
        .await
        .context("Missing local description")
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    *state.active_whip.write().await = Some(whip_session);

    let location = format!("/whip/{}", session_id);
    Ok((
        StatusCode::CREATED,
        [
            (header::CONTENT_TYPE, "application/sdp".to_string()),
            (header::LOCATION, location),
        ],
        local_desc.sdp,
    )
        .into_response())
}

async fn delete_whip(
    State(state): State<Arc<StreamingState>>,
    Path(id): Path<String>,
) -> StatusCode {
    let taken = {
        let mut guard = state.active_whip.write().await;
        if guard.as_ref().map(|w| w.id == id).unwrap_or(false) {
            guard.take()
        } else {
            None
        }
    };
    if let Some(whip) = taken {
        info!("WHIP session {} closed via DELETE", id);
        state.stream_active.store(false, Ordering::Relaxed);
        let _ = whip.pc.close().await;
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn handle_whep(
    State(state): State<Arc<StreamingState>>,
    ConnectInfo(remote_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)> {
    let offer_sdp = String::from_utf8(body.to_vec())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid UTF-8 SDP: {}", e)))?;

    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let client_id_header = headers
        .get("x-viewer-client-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let pc = Arc::new(
        state
            .webrtc_api
            .new_peer_connection(RTCConfiguration {
                ice_servers: vec![],
                ..Default::default()
            })
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
    );

    let viewer_id = Uuid::new_v4().to_string();

    let video_sender = pc
        .add_track(Arc::clone(&state.video_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    {
        let state_rtcp = state.clone();
        tokio::spawn(async move {
            let mut rtcp_buf = vec![0u8; 1500];
            while let Ok((pkts, _)) = video_sender.read(&mut rtcp_buf).await {
                for pkt in pkts {
                    if pkt
                        .as_any()
                        .downcast_ref::<PictureLossIndication>()
                        .is_some()
                    {
                        request_keyframe(&state_rtcp).await;
                    }
                }
            }
        });
    }

    if offer_sdp.contains("m=audio") {
        let audio_sender = pc
            .add_track(Arc::clone(&state.audio_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        tokio::spawn(async move {
            let mut rtcp_buf = vec![0u8; 1500];
            while audio_sender.read(&mut rtcp_buf).await.is_ok() {}
        });
    }

    {
        let state_clone = state.clone();
        let vid = viewer_id.clone();
        pc.on_ice_connection_state_change(Box::new(move |ice_state: RTCIceConnectionState| {
            let state_inner = state_clone.clone();
            let vid_inner = vid.clone();
            Box::pin(async move {
                info!("Mobile viewer [{}] ICE state: {}", vid_inner, ice_state);
                match ice_state {
                    RTCIceConnectionState::Connected => {
                        request_keyframe(&state_inner).await;
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            request_keyframe(&state_inner).await;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            request_keyframe(&state_inner).await;
                        });
                    }
                    RTCIceConnectionState::Disconnected
                    | RTCIceConnectionState::Failed
                    | RTCIceConnectionState::Closed => {
                        let removed = { state_inner.viewers.lock().await.remove(&vid_inner) };
                        if let Some(removed) = removed {
                            let _ = removed.pc.close().await;
                        }
                    }
                    _ => {}
                }
            })
        }));
    }

    {
        let state_clone = state.clone();
        let vid = viewer_id.clone();
        pc.on_peer_connection_state_change(Box::new(move |pc_state: RTCPeerConnectionState| {
            let state_inner = state_clone.clone();
            let vid_inner = vid.clone();
            Box::pin(async move {
                if matches!(
                    pc_state,
                    RTCPeerConnectionState::Disconnected
                        | RTCPeerConnectionState::Failed
                        | RTCPeerConnectionState::Closed
                ) {
                    let removed = { state_inner.viewers.lock().await.remove(&vid_inner) };
                    if let Some(removed) = removed {
                        let _ = removed.pc.close().await;
                    }
                }
            })
        }));
    }

    let offer = RTCSessionDescription::offer(offer_sdp)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid SDP offer: {}", e)))?;

    pc.set_remote_description(offer).await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("set_remote_description failed: {}", e),
        )
    })?;

    for t in pc.get_transceivers().await {
        let _ = t.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
    }

    let mut gather_complete = pc.gathering_complete_promise().await;

    let answer = pc
        .create_answer(None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    pc.set_local_description(answer)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let _ = tokio::time::timeout(Duration::from_secs(2), gather_complete.recv()).await;

    let local_desc = pc
        .local_description()
        .await
        .context("Missing local description")
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut answer_sdp = local_desc.sdp;
    if host_header.starts_with("10.0.2.2") {
        answer_sdp = inject_android_emulator_candidates(&answer_sdp);
    }

    let remote_label = if remote_addr.ip().is_loopback() && host_header.starts_with("10.0.2.2") {
        "Android 模拟器 (10.0.2.2)".to_string()
    } else if remote_addr.ip().is_loopback() {
        "本机预览 (127.0.0.1)".to_string()
    } else {
        remote_addr.ip().to_string()
    };

    let client_key = if let Some(cid) = client_id_header {
        Some(format!("cid:{}", cid))
    } else if remote_addr.ip().is_loopback() && host_header.starts_with("10.0.2.2") {
        Some("emu:10.0.2.2".to_string())
    } else if !remote_addr.ip().is_loopback() {
        Some(format!("ip:{}", remote_addr.ip()))
    } else {
        None
    };

    // Evict any superseded zombie session from the exact same client/device immediately
    let mut evicted_pcs = Vec::new();
    {
        let mut guard = state.viewers.lock().await;
        if let Some(ref key) = client_key {
            let stale_ids: Vec<String> = guard
                .iter()
                .filter(|(_, rec)| rec.client_key.as_deref() == Some(key.as_str()))
                .map(|(k, _)| k.clone())
                .collect();
            for sid in stale_ids {
                if let Some(old_rec) = guard.remove(&sid) {
                    evicted_pcs.push(old_rec.pc);
                }
            }
        }

        guard.insert(
            viewer_id.clone(),
            ViewerRecord {
                id: viewer_id.clone(),
                client_key,
                remote_ip: remote_label,
                connected_at: Instant::now(),
                pc,
            },
        );
    }

    if !evicted_pcs.is_empty() {
        tokio::spawn(async move {
            for old_pc in evicted_pcs {
                let _ = old_pc.close().await;
            }
        });
    }

    let location = format!("/whep/{}", viewer_id);
    Ok((
        StatusCode::CREATED,
        [
            (header::CONTENT_TYPE, "application/sdp".to_string()),
            (header::LOCATION, location),
        ],
        answer_sdp,
    )
        .into_response())
}

pub fn inject_android_emulator_candidates(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len() + 256);
    for line in sdp.lines() {
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("a=candidate:") && line.contains(" 127.0.0.1 ") {
            let emu_line = line.replace(" 127.0.0.1 ", " 10.0.2.2 ");
            out.push_str(&emu_line);
            out.push_str("\r\n");
        }
    }
    out
}

async fn delete_whep(
    State(state): State<Arc<StreamingState>>,
    Path(id): Path<String>,
) -> StatusCode {
    let removed = { state.viewers.lock().await.remove(&id) };
    if let Some(record) = removed {
        info!("Viewer [{}] disconnected via DELETE", id);
        let _ = record.pc.close().await;
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn index_page(State(state): State<Arc<StreamingState>>) -> Html<String> {
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no" />
<title>OBS LAN Display - {name}</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  body {{ background: #000; color: #eee; font-family: system-ui, sans-serif; height: 100vh; overflow: hidden; display: flex; align-items: center; justify-content: center; }}
  video {{ width: 100vw; height: 100vh; object-fit: contain; background: #000; }}
  #hud {{ position: fixed; top: 14px; left: 14px; display: flex; align-items: center; gap: 10px; background: rgba(15,15,20,0.78); backdrop-filter: blur(8px); padding: 10px 14px; border-radius: 10px; font-size: 13px; border: 1px solid rgba(255,255,255,0.12); transition: opacity 0.3s; }}
  .dot {{ display: inline-block; width: 8px; height: 8px; border-radius: 50%; background: #f59e0b; }}
  .dot.live {{ background: #22c55e; }}
</style>
</head>
<body>
  <video id="v" autoplay playsinline muted></video>
  <div id="hud">
    <span id="dot" class="dot"></span>
    <span id="status">正在连接 {name} (v{ver})...</span>
  </div>
<script>
const video = document.getElementById('v');
const statusEl = document.getElementById('status');
const dotEl = document.getElementById('dot');
const hudEl = document.getElementById('hud');
let pc = null;

async function connect() {{
  try {{
    if (pc) pc.close();
    pc = new RTCPeerConnection();
    pc.addTransceiver('video', {{ direction: 'recvonly' }});
    pc.addTransceiver('audio', {{ direction: 'recvonly' }});
    pc.ontrack = (ev) => {{
      if (ev.streams && ev.streams[0]) video.srcObject = ev.streams[0];
      dotEl.classList.add('live');
      statusEl.textContent = '实时画面传输中（双击全屏）';
      setTimeout(() => hudEl.style.opacity = '0', 2500);
    }};
    pc.oniceconnectionstatechange = () => {{
      if (['failed', 'disconnected', 'closed'].includes(pc.iceConnectionState)) {{
        dotEl.classList.remove('live');
        hudEl.style.opacity = '1';
        statusEl.textContent = '连接断开，重连中...';
        setTimeout(connect, 1500);
      }}
    }};
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    const res = await fetch('/whep', {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/sdp' }},
      body: offer.sdp
    }});
    const answerSdp = await res.text();
    await pc.setRemoteDescription({{ type: 'answer', sdp: answerSdp }});
  }} catch (e) {{
    statusEl.textContent = '等待服务就绪...';
    setTimeout(connect, 1500);
  }}
}}
document.body.addEventListener('dblclick', () => {{
  if (!document.fullscreenElement) document.documentElement.requestFullscreen();
  else document.exitFullscreen();
}});
document.body.addEventListener('click', () => {{
  hudEl.style.opacity = hudEl.style.opacity === '0' ? '1' : '0';
}});
connect();
</script>
</body>
</html>"#,
        name = state.server_name,
        ver = CURRENT_VERSION
    );
    Html(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtp_continuity_across_restarts() {
        let cont = RtpContinuity::new();
        let (seq_off1, ts_off1) = cont.compute_session_offsets(100, 90_000, 3_000);
        assert_eq!((seq_off1, ts_off1), (0, 0));
        cont.record_out(150, 240_000);

        let (seq_off2, ts_off2) = cont.compute_session_offsets(10, 5_000, 3_000);
        assert_eq!(10u16.wrapping_add(seq_off2), 151);
        assert_eq!(5_000u32.wrapping_add(ts_off2), 243_000);
    }

    #[test]
    fn test_emulator_candidate_injection() {
        let sample_sdp = "v=0\r\na=candidate:1 1 udp 2130706431 127.0.0.1 60405 typ host\r\n";
        let out = inject_android_emulator_candidates(sample_sdp);
        assert!(out.contains(" 127.0.0.1 60405 "));
        assert!(out.contains(" 10.0.2.2 60405 "));
    }

    #[test]
    fn test_h264_param_cache_stap_a_injection() {
        let mut cache = H264ParamCache::default();
        let sps = vec![0x67, 0x42, 0x00, 0x28];
        let pps = vec![0x68, 0xCE, 0x3C, 0x80];

        // First frame emits SPS + PPS + IDR -> already in-band, no extra injection
        assert!(cache.inspect_and_maybe_build_stap_a(&sps).is_none());
        assert!(cache.inspect_and_maybe_build_stap_a(&pps).is_none());
        let idr_fu_start = vec![0x7C, 0x85, 0xAA, 0xBB]; // FU-A (28), Start=1, Type=5 (IDR)
        assert!(cache
            .inspect_and_maybe_build_stap_a(&idr_fu_start)
            .is_none());

        // Subsequent P-frame (NAL 1) followed by bare IDR without in-band SPS/PPS -> injects STAP-A!
        assert!(cache
            .inspect_and_maybe_build_stap_a(&[0x41, 0x9A])
            .is_none());
        let injected = cache
            .inspect_and_maybe_build_stap_a(&idr_fu_start)
            .expect("should inject STAP-A before bare IDR");
        assert_eq!(injected[0], 0x78); // STAP-A header
        assert_eq!(injected.len(), 1 + 2 + sps.len() + 2 + pps.len());
    }
}
