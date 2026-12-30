//! 仅本机合成图验收。应用和普通浏览器回环不采集任何新增数据。
//! @author kongweiguang

use super::super::{
    Arc, CaptureOutcome, CapturedFrame, Duration, FileTransferService, IrohTransportEndpoint,
    LiveViewerSession, Mutex, SessionPhase, ShutdownDeadline, StreamProfile, TransportEndpoint,
    ViewerConnectRequest, ViewerSessionInit, current_device_os, now_unix_us,
};
use super::{MOTION, RESUME, Recording, SECOND, STOP, Seen, assess, chart, offset};
use nndesk_application::{
    AuthMethod,
    ports::media::{DecodedFrame, PixelFormat},
};
use nndesk_domain::{AccessMode, TransportPathKind};
use nndesk_media::probe_local_codecs;
use nndesk_transport::EndpointConfig;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

const LEFT: usize = 64;
const TOP: usize = 128;
const SAMPLE_US: u64 = SECOND / 8;
const FINISH: u64 = RESUME + MOTION + SECOND;

pub(in super::super) struct Trial {
    pub(in super::super) scene: Arc<Scene>,
    pub(in super::super) native: bool,
    direct: bool,
    profile: super::Profile,
    dir: PathBuf,
}

pub(in super::super) struct Scene {
    dense: bool,
    panel: Vec<u8>,
    sources: Mutex<Vec<u64>>,
}

impl Scene {
    /// 只记录真正提交给采集管线的合成帧。停下时提交一次最终位置，其余静止时间按正常保活处理。
    pub(in super::super) fn paint(&self, mut frame: CapturedFrame) -> CaptureOutcome {
        let mut sent = self.sources.lock().unwrap();
        let now = now_unix_us();
        let epoch = *sent.first().unwrap_or(&now);
        let elapsed = now - epoch;
        if sent.is_empty() {
            println!("LAB_ORIGIN {epoch}");
        }
        if (STOP..RESUME).contains(&elapsed) && sent.last().is_some_and(|&t| t >= epoch + STOP) {
            return CaptureOutcome::Unchanged;
        }
        sent.push(now);
        drop(sent);
        frame.capture_timestamp_us = now;
        let stride = frame.stride as usize;
        let width = chart::WIDTH * 4;
        if self.dense {
            // 多列各自以不同速度滚动，避免把局部文字测试等同于整屏运动。
            for (column, x) in (LEFT..=frame.width as usize - chart::WIDTH)
                .step_by(640)
                .enumerate()
            {
                let shift = (elapsed * (333 + 83 * column as u64) / SECOND) as usize;
                for y in 24..frame.height as usize - 24 {
                    let from = (shift + y) % chart::HEIGHT * width;
                    let to = y * stride + x * 4;
                    frame.data[to..to + width].copy_from_slice(&self.panel[from..from + width]);
                }
            }
        }
        let shift = offset(elapsed);
        for y in 0..chart::HEIGHT {
            let from = (y + shift) % chart::HEIGHT * width;
            let to = (TOP + y) * stride + LEFT * 4;
            frame.data[to..to + width].copy_from_slice(&self.panel[from..from + width]);
        }
        CaptureOutcome::Frame(frame)
    }
}

impl Trial {
    /// 只有独立的本机验收入口能使用这些环境变量。低速档按出口限速选取，直连不继承中继上限。
    pub(in super::super) fn from_env() -> Self {
        let route = env::var("NNDESK_QUALITY_ROUTE").expect("缺少路径");
        let (native, direct) = match route.as_str() {
            "native-direct" => (true, true),
            "native-relay" => (true, false),
            "web-direct" => (false, true),
            "web-relay" => (false, false),
            _ => panic!("未知路径 {route}"),
        };
        let kbps = env::var("NNDESK_QUALITY_EGRESS").expect("缺少出口速率");
        let profile = match kbps.as_str() {
            "3000" | "5000" if !direct => super::Profile::Office,
            "0" => super::Profile::Fast,
            _ => panic!("出口限速必须与路径一致"),
        };
        let dir = PathBuf::from(env::var_os("NNDESK_QUALITY_DIR").expect("缺少结果目录"));
        assert!(dir.is_absolute() && dir.is_dir());
        assert!(matches!(
            env::var("NNDESK_LAB_SIZE").as_deref(),
            Ok("2k" | "4k")
        ));
        let dense = match env::var("NNDESK_LAB_MOTION").as_deref() {
            Ok("scroll") => false,
            Ok("dense") => true,
            _ => panic!("需指定滚动内容"),
        };
        // 浏览器不能猜测采样位置和时间，直接使用原生端的采样约定。
        if !native {
            let spec = serde_json::json!({
                "left": LEFT, "top": TOP, "width": chart::WIDTH, "height": chart::HEIGHT,
                "periodUs": SAMPLE_US, "stopUs": STOP, "resumeUs": RESUME, "finishUs": FINISH
            });
            println!("LAB_SAMPLE {spec}");
        }
        // 同一份绿通道用作合成灰度源和比较基准，避免测试本身引入色彩转换误差。
        let panel = chart::reference()
            .iter()
            .flat_map(|&v| [v, v, v, 255])
            .collect();
        let scene = Arc::new(Scene {
            dense,
            panel,
            sources: Mutex::default(),
        });
        Self {
            scene,
            native,
            direct,
            profile,
            dir,
        }
    }

    /// 只有原生直连使用回环 UDP。浏览器在原生中继之上自行协商 WebRTC。
    pub(in super::super) fn configure(&self, mut config: EndpointConfig) -> EndpointConfig {
        assert!(config.bind_loopback_only, "联合验收只允许回环地址");
        let force = !(self.native && self.direct);
        config.oob_timing.exercise_loopback_relay = force;
        config.with_force_relay(force)
    }

    /// 不启用键鼠、文件、剪贴板或音频，只从真实控制端取最新解码画面。
    pub(in super::super) async fn receive(
        &self,
        endpoint: &IrohTransportEndpoint,
        viewer: Arc<IrohTransportEndpoint>,
        relay: String,
        temp: &Path,
        size: (u32, u32),
    ) -> Recording {
        let mut target = endpoint.local_peer_address().unwrap();
        if self.direct {
            assert!(!target.direct_addrs.is_empty());
            target.relay_url = None;
        } else {
            target.direct_addrs.clear();
            target.relay_url = Some(relay);
        }
        let mut profile = StreamProfile::balanced();
        profile.target_fps = 60;
        profile.clipboard_sync = false;
        profile.audio_enabled = false;
        let session = LiveViewerSession::create(ViewerSessionInit {
            device_name: "Quality viewer".to_owned(),
            runtime: tokio::runtime::Handle::current(),
            endpoint: Arc::clone(&viewer) as Arc<dyn TransportEndpoint>,
            request: ViewerConnectRequest {
                target,
                device_id: None,
                access_mode: AccessMode::ViewOnly,
                profile,
                auth_method: AuthMethod::TrustedPeerKey,
                credential: b"trusted-peer".to_vec(),
                capabilities: probe_local_codecs().viewer_capabilities(),
                client_name: "Quality viewer".to_owned(),
                client_os: current_device_os(),
            },
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            diagnostics_dir: temp.join("viewer"),
            prefer_hardware_decoder: true,
            enable_audio_playback: false,
        })
        .unwrap();
        let connected = session
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(15)))
            .await
            .unwrap();
        assert_eq!(connected.phase, SessionPhase::Streaming);
        let mut recording = Recording::default();
        let mut tick = tokio::time::interval(Duration::from_millis(3));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous_bucket = None;
        let mut resumed = false;
        let mut next_check = 0;
        let mut direct = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            tick.tick().await;
            assert!(tokio::time::Instant::now() < deadline, "未启动合成采集");
            let Some(&origin) = self.scene.sources.lock().unwrap().first() else {
                continue;
            };
            let now = now_unix_us();
            if now >= origin + FINISH {
                break;
            }
            if now >= next_check {
                let snap = session.snapshot();
                assert_eq!(snap.phase, SessionPhase::Streaming);
                let t = &snap.telemetry;
                direct = matches!(
                    t.path_kind,
                    TransportPathKind::DirectLan | TransportPathKind::DirectWan
                );
                if now >= origin + STOP - MOTION {
                    assert!(t.hw_accelerated);
                    assert!(direct || t.path_kind == TransportPathKind::Relay);
                    assert_eq!(direct, self.direct);
                }
                next_check = now + SAMPLE_US;
            }
            if let Some(frame) = session.take_latest_decoded_frame_for_render() {
                assert_eq!((frame.width, frame.height), size);
                let bucket = now / SAMPLE_US;
                let after_idle = frame.capture_timestamp_us >= origin + RESUME;
                let sampled = previous_bucket != Some(bucket)
                    || (origin + STOP..origin + RESUME).contains(&frame.capture_timestamp_us)
                    || (after_idle && !resumed);
                resumed |= after_idle;
                previous_bucket = Some(bucket);
                recording.frames.push(Seen {
                    at_us: now_unix_us(),
                    source_us: frame.capture_timestamp_us,
                    direct,
                    sampled,
                });
                if sampled {
                    record_pixels(&frame, &mut recording.pixels);
                }
            }
        }
        let limit = ShutdownDeadline::from_timeout(Duration::from_secs(8));
        let stopped = session
            .disconnect_and_stop("结束合成测试", limit)
            .await
            .unwrap();
        assert_eq!(stopped.phase, SessionPhase::Closed);
        viewer.shutdown(limit.as_instant()).await.unwrap();
        recording
    }

    /// 两个入口共用一份判据。采集和解码已经结束，再计算逐字分数，避免影响实际帧率。
    pub(in super::super) fn check(&self, native: Option<Recording>) {
        let recording = native.unwrap_or_else(|| Recording {
            frames: serde_json::from_slice(
                &fs::read(self.dir.join("frames.json")).expect("缺浏览器绘制记录"),
            )
            .unwrap(),
            pixels: fs::read(self.dir.join("green.bin")).expect("缺浏览器文字样本"),
        });
        let sources = self.scene.sources.lock().unwrap();
        let origin = *sources.first().expect("没有合成画面");
        assert!(
            sources.last().unwrap() - origin >= RESUME + MOTION,
            "合成运动提前结束"
        );
        fs::write(
            self.dir.join("timeline.json"),
            serde_json::to_vec(&serde_json::json!({
                "sources": &*sources,
                "frames": &recording.frames,
            }))
            .unwrap(),
        )
        .unwrap();
        let updates = recording
            .align(origin, &sources, self.direct)
            .expect("采样证据无效");
        let report = assess(&updates, self.profile);
        recording.save_samples(&self.dir, &updates, report.resume_us);
        let json = serde_json::to_vec_pretty(&report).unwrap();
        fs::write(self.dir.join("quality.json"), json).unwrap();
        println!("LAB_QUALITY {}", serde_json::to_string(&report).unwrap());
        assert!(report.passed, "同一场次的文字和流畅度须同时达标");
    }
}

/// 只截取预定的合成文字区，和浏览器的绿通道像素顺序保持一致。
fn record_pixels(frame: &DecodedFrame, output: &mut Vec<u8>) {
    assert_eq!(frame.pixel_format, PixelFormat::Bgra8);
    for y in TOP..TOP + chart::HEIGHT {
        let i = y * frame.stride as usize + LEFT * 4;
        output.extend(frame.data[i + 1..i + 4 * chart::WIDTH].iter().step_by(4));
    }
}
