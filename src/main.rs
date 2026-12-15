mod updater;

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{watch, Mutex, Notify, RwLock},
};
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

const MDNS_SERVICE_TYPE: &str = "_obsdisplay._tcp.local.";
const DEFAULT_PORT: u16 = 8080;

struct WhipSession {
    id: String,
    pc: Arc<RTCPeerConnection>,
    video_ssrc: AtomicU64, // 0 if not yet known, else u32 stored in u64
}

struct RtpContinuity {
    initialized: AtomicBool,
    last_out_seq: AtomicU16,
    last_out_ts: AtomicU32,
}

impl RtpContinuity {
    fn new() -> Self {
        Self {
            initialized: AtomicBool::new(false),
            last_out_seq: AtomicU16::new(0),
            last_out_ts: AtomicU32::new(0),
        }
    }

    fn compute_session_offsets(&self, first_seq: u16, first_ts: u32, ts_step: u32) -> (u16, u32) {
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

    fn record_out(&self, out_seq: u16, out_ts: u32) {
        self.last_out_seq.store(out_seq, Ordering::Relaxed);
        self.last_out_ts.store(out_ts, Ordering::Relaxed);
    }
}

struct AppState {
    server_name: String,
    port: u16,
    lan_ips: Vec<Ipv4Addr>,
    webrtc_api: API,
    video_track: Arc<TrackLocalStaticRTP>,
    audio_track: Arc<TrackLocalStaticRTP>,
    video_continuity: RtpContinuity,
    audio_continuity: RtpContinuity,
    active_whip: RwLock<Option<Arc<WhipSession>>>,
    viewers: Mutex<HashMap<String, Arc<RTCPeerConnection>>>,
    stream_active: AtomicBool,
    video_packets: AtomicU64,
    audio_packets: AtomicU64,
    stream_epoch: AtomicU64,
    pli_tx: watch::Sender<u64>,
    updater: Arc<updater::Updater>,
}

#[derive(Serialize)]
struct ServerInfoResponse {
    server_name: String,
    version: &'static str,
    protocol_version: u32,
    port: u16,
    lan_ips: Vec<String>,
    whip_endpoint: String,
    whep_endpoint: String,
    stream_active: bool,
    stream_epoch: u64,
    viewer_count: usize,
    video_packets: u64,
    audio_packets: u64,
    update_ready_version: Option<String>,
}

#[derive(Serialize)]
struct UpdateStatusResponse {
    current_version: &'static str,
    protocol_version: u32,
    #[serde(flatten)]
    status: updater::UpdateStatus,
}

#[derive(Serialize)]
struct UpdateActionResponse {
    ok: bool,
    message: String,
    restarting_to: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "obs_lan_server=info".into()),
        )
        .init();

    // Capture current executable path & CLI args BEFORE any self_replace occurs
    let launch_exe = std::env::current_exe().ok();
    let launch_args: Vec<String> = std::env::args().skip(1).collect();

    let restart_notify = Arc::new(Notify::new());
    let updater = updater::Updater::new(restart_notify.clone())?;
    updater.spawn_background_loop();

    let port: u16 = std::env::var("OBS_SERVER_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PORT);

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

    let (pli_tx, _) = watch::channel(0u64);

    let state = Arc::new(AppState {
        server_name: host_label.clone(),
        port,
        lan_ips: lan_ips.clone(),
        webrtc_api,
        video_track,
        audio_track,
        video_continuity: RtpContinuity::new(),
        audio_continuity: RtpContinuity::new(),
        active_whip: RwLock::new(None),
        viewers: Mutex::new(HashMap::new()),
        stream_active: AtomicBool::new(false),
        video_packets: AtomicU64::new(0),
        audio_packets: AtomicU64::new(0),
        stream_epoch: AtomicU64::new(0),
        pli_tx,
        updater: updater.clone(),
    });

    // Allow pressing 'u' + Enter in terminal to apply a staged silent update & restart
    {
        let updater_stdin = updater.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let cmd = line.trim().to_lowercase();
                if cmd == "u" || cmd == "update" {
                    match updater_stdin.apply_and_schedule_restart().await {
                        Ok(ver) => println!("正在重启并升级到 v{} ...", ver),
                        Err(e) => println!("无法执行更新: {}", e),
                    }
                }
            }
        });
    }

    // Start mDNS broadcaster so mobile Flutter app discovers this desktop automatically
    let mdns_guard = start_mdns_advertisement(&host_label, port, &lan_ips);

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
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    println!("==========================================================");
    println!(
        "  OBS LAN Ultra-Low-Latency Streaming Server v{}",
        updater::CURRENT_VERSION
    );
    println!("==========================================================");
    println!("  Server Name   : {}", host_label);
    println!("  OBS WHIP URL  : http://127.0.0.1:{}/whip", port);
    for ip in &lan_ips {
        println!("  LAN WHEP URL  : http://{}:{}/whep", ip, port);
        println!("  Web Preview   : http://{}:{}/", ip, port);
    }
    println!(
        "  mDNS Service  : {} (auto-discovery active)",
        MDNS_SERVICE_TYPE
    );
    println!("==========================================================");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let should_restart = tokio::select! {
        res = axum::serve(listener, app) => {
            res?;
            false
        }
        _ = restart_notify.notified() => {
            // Brief pause so HTTP 200 response of POST /api/update/apply flushes cleanly
            tokio::time::sleep(Duration::from_millis(250)).await;
            true
        }
    };

    if let Some(mdns) = mdns_guard {
        let _ = mdns.shutdown();
    }

    if should_restart {
        if let Some(exe) = launch_exe {
            info!("Spawning updated executable: {:?}", exe);
            std::process::Command::new(exe)
                .args(&launch_args)
                .spawn()
                .context("Failed to spawn updated binary")?;
        }
    }

    Ok(())
}

fn build_webrtc_api() -> Result<API> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)?;

    let mut setting_engine = SettingEngine::default();
    // Enable loopback candidate so local preview AND Android Emulator (10.0.2.2 -> 127.0.0.1) work seamlessly
    setting_engine.set_include_loopback_candidate(true);

    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build();
    Ok(api)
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
                // Deprioritize WSL / Hyper-V / Docker virtual NICs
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

async fn get_info(State(state): State<Arc<AppState>>) -> Json<ServerInfoResponse> {
    let viewer_count = state.viewers.lock().await.len();
    let update_ready_version = state.updater.ready_version().await;
    Json(ServerInfoResponse {
        server_name: state.server_name.clone(),
        version: updater::CURRENT_VERSION,
        protocol_version: updater::PROTOCOL_VERSION,
        port: state.port,
        lan_ips: state.lan_ips.iter().map(|ip| ip.to_string()).collect(),
        whip_endpoint: "/whip".to_string(),
        whep_endpoint: "/whep".to_string(),
        stream_active: state.stream_active.load(Ordering::Relaxed),
        stream_epoch: state.stream_epoch.load(Ordering::Relaxed),
        viewer_count,
        video_packets: state.video_packets.load(Ordering::Relaxed),
        audio_packets: state.audio_packets.load(Ordering::Relaxed),
        update_ready_version,
    })
}

async fn get_update_status(State(state): State<Arc<AppState>>) -> Json<UpdateStatusResponse> {
    Json(UpdateStatusResponse {
        current_version: updater::CURRENT_VERSION,
        protocol_version: updater::PROTOCOL_VERSION,
        status: state.updater.status().await,
    })
}

async fn trigger_update_check(State(state): State<Arc<AppState>>) -> Json<UpdateActionResponse> {
    let updater = state.updater.clone();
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
    State(state): State<Arc<AppState>>,
) -> (StatusCode, Json<UpdateActionResponse>) {
    match state.updater.apply_and_schedule_restart().await {
        Ok(ver) => (
            StatusCode::OK,
            Json(UpdateActionResponse {
                ok: true,
                message: format!("正在重启并升级到 v{}", ver),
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

async fn request_keyframe(state: &AppState) {
    let next = state.pli_tx.borrow().wrapping_add(1);
    let _ = state.pli_tx.send(next);

    if let Some(whip) = state.active_whip.read().await.clone() {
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

/// OBS WHIP ingestion endpoint (`POST /whip` with `application/sdp`)
async fn handle_whip(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)> {
    let offer_sdp = String::from_utf8(body.to_vec())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid UTF-8 SDP: {}", e)))?;

    // Close any previous OBS WHIP session cleanly
    if let Some(prev) = state.active_whip.write().await.take() {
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

    // Monitor WHIP connection state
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

    // Forward incoming RTP packets directly to all connected WHEP mobile viewers (zero transcode)
    {
        let state_clone = state.clone();
        let whip_ref = whip_session.clone();
        pc.on_track(Box::new(
            move |track: Arc<TrackRemote>, _receiver, _transceiver| {
                let state_inner = state_clone.clone();
                let whip_inner = whip_ref.clone();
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

                        // Spawn periodic / on-demand PLI helper for instant keyframe when viewers join
                        let pc_pli = whip_inner.pc.clone();
                        let mut pli_rx = state_inner.pli_tx.subscribe();
                        tokio::spawn(async move {
                            // Request an immediate keyframe on stream start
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

                        // Tight zero-copy RTP forwarding loop with monotonic sequence/timestamp continuity
                        let out_track = state_inner.video_track.clone();
                        tokio::spawn(async move {
                            let mut offsets: Option<(u16, u32)> = None;
                            while let Ok((mut rtp_pkt, _)) = track.read_rtp().await {
                                let (seq_off, ts_off) = *offsets.get_or_insert_with(|| {
                                    state_inner.video_continuity.compute_session_offsets(
                                        rtp_pkt.header.sequence_number,
                                        rtp_pkt.header.timestamp,
                                        3000,
                                    )
                                });
                                rtp_pkt.header.sequence_number =
                                    rtp_pkt.header.sequence_number.wrapping_add(seq_off);
                                rtp_pkt.header.timestamp =
                                    rtp_pkt.header.timestamp.wrapping_add(ts_off);
                                state_inner.video_continuity.record_out(
                                    rtp_pkt.header.sequence_number,
                                    rtp_pkt.header.timestamp,
                                );

                                state_inner.video_packets.fetch_add(1, Ordering::Relaxed);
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

async fn delete_whip(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> StatusCode {
    let mut guard = state.active_whip.write().await;
    if guard.as_ref().map(|w| w.id == id).unwrap_or(false) {
        if let Some(whip) = guard.take() {
            info!("WHIP session {} closed via DELETE", id);
            state.stream_active.store(false, Ordering::Relaxed);
            let _ = whip.pc.close().await;
        }
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

/// Mobile App / Viewer WHEP playback endpoint (`POST /whep` with `application/sdp`)
async fn handle_whep(
    State(state): State<Arc<AppState>>,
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

    // Add video track (and audio track only if client offered audio m-line)
    let video_sender = pc
        .add_track(Arc::clone(&state.video_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Listen to incoming RTCP from mobile viewer (e.g. PLI requests on packet loss) and forward to OBS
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

    // Track viewer lifecycle & trigger instant keyframe burst once ICE connects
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
                        // Burst PLI requests so viewer gets an IDR keyframe immediately (<50ms)
                        request_keyframe(&state_inner).await;
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            request_keyframe(&state_inner).await;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            request_keyframe(&state_inner).await;
                        });
                    }
                    RTCIceConnectionState::Failed | RTCIceConnectionState::Closed => {
                        if let Some(removed) = state_inner.viewers.lock().await.remove(&vid_inner) {
                            let _ = removed.close().await;
                        }
                    }
                    _ => {}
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

    // Ensure all transceivers sending to viewer are marked SendOnly
    for t in pc.get_transceivers().await {
        t.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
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

    // Android Emulator bridge support: if client reached us via 10.0.2.2, expose 10.0.2.2 UDP candidates mapped from 127.0.0.1
    if host_header.starts_with("10.0.2.2") {
        answer_sdp = inject_android_emulator_candidates(&answer_sdp);
    }

    state.viewers.lock().await.insert(viewer_id.clone(), pc);
    info!(
        "Viewer [{}] connected via WHEP (Host: {})",
        viewer_id, host_header
    );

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

/// Duplicates `127.0.0.1` UDP host candidate lines as `10.0.2.2` so QEMU Android Emulator
/// SLIRP networking can reach the host loopback UDP socket directly without Firewall blocks.
fn inject_android_emulator_candidates(sdp: &str) -> String {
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

async fn delete_whep(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> StatusCode {
    if let Some(pc) = state.viewers.lock().await.remove(&id) {
        info!("Viewer [{}] disconnected via DELETE", id);
        let _ = pc.close().await;
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn index_page(State(state): State<Arc<AppState>>) -> Html<String> {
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
  #upd {{ display: none; background: #16a34a; color: #fff; border: none; border-radius: 999px; padding: 5px 12px; font-size: 12px; font-weight: 600; cursor: pointer; }}
  #upd:hover {{ background: #15803d; }}
</style>
</head>
<body>
  <video id="v" autoplay playsinline muted></video>
  <div id="hud">
    <span id="dot" class="dot"></span>
    <span id="status">正在连接 {name} (v{ver})...</span>
    <button id="upd" onclick="applyUpdate(event)">立即更新</button>
  </div>
<script>
const video = document.getElementById('v');
const statusEl = document.getElementById('status');
const dotEl = document.getElementById('dot');
const hudEl = document.getElementById('hud');
const updBtn = document.getElementById('upd');
let pc = null;

async function pollUpdate() {{
  try {{
    const res = await fetch('/api/update/status');
    const data = await res.json();
    if (data.state === 'ready' && data.version) {{
      updBtn.style.display = 'inline-block';
      updBtn.textContent = '新版本 v' + data.version + ' 已就绪 · 立即更新';
      hudEl.style.opacity = '1';
    }} else {{
      updBtn.style.display = 'none';
    }}
  }} catch (_) {{}}
}}
setInterval(pollUpdate, 6000);
pollUpdate();

async function applyUpdate(ev) {{
  ev.stopPropagation();
  updBtn.disabled = true;
  updBtn.textContent = '正在重启更新...';
  try {{
    await fetch('/api/update/apply', {{ method: 'POST' }});
    statusEl.textContent = '服务端正在重启升级，稍后自动重连...';
    setTimeout(() => location.reload(), 2000);
  }} catch (_) {{
    setTimeout(() => location.reload(), 2000);
  }}
}}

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
        ver = updater::CURRENT_VERSION
    );
    Html(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtp_continuity_across_restarts() {
        let cont = RtpContinuity::new();
        // First OBS session starts at seq=100, ts=90000
        let (seq_off1, ts_off1) = cont.compute_session_offsets(100, 90_000, 3_000);
        assert_eq!((seq_off1, ts_off1), (0, 0));
        cont.record_out(150, 240_000);

        // Second OBS session restarts with lower random seq=10, ts=5000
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
}
