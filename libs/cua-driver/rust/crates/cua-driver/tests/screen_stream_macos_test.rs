//! Live `screen_stream` checks against an installed, TCC-authorized CuaDriver.app.
//!
//! Run with `cargo test -p cua-driver --test screen_stream_macos_test -- --ignored` on an unlocked
//! desktop. The daemon is launched through `open` so TCC attributes the capture to the app bundle,
//! not to the test binary.

#![cfg(target_os = "macos")]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_core::daemon::screen_stream::{
    decode_frame, FrameHeader, StreamAck, StreamFormat, MAX_CONCURRENT_STREAMS,
};
use cua_driver_core::daemon::{DaemonRequest, DaemonResponse};
use cua_driver_testkit::{driver_binary, Driver, McpDriver};
use serde_json::json;

struct StopDaemon<'a> {
    binary: &'a Path,
    socket: &'a Path,
}

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        let _ = Command::new(self.binary)
            .args(["stop", "--socket"])
            .arg(self.socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn launch_installed_daemon<'a>(binary: &'a Path, socket: &'a Path) -> StopDaemon<'a> {
    let app = binary.ancestors().nth(3).expect("installed app bundle");
    assert_eq!(app.extension().and_then(|s| s.to_str()), Some("app"));
    let stop = StopDaemon { binary, socket };
    assert!(Command::new("/usr/bin/open")
        .args(["-n", "-g", "--env", "CUA_DRIVER_RS_TELEMETRY_ENABLED=false"])
        .arg(app)
        .args(["--args", "serve", "--socket"])
        .arg(socket)
        .args([
            "--permission-mode",
            "unrestricted",
            "--dangerously-bypass-approvals",
            "--no-overlay"
        ])
        .status()
        .expect("launch the installed app")
        .success());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "owned daemon did not create its socket"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    stop
}

/// One subscriber: the socket plus whatever bytes arrived after the ack line.
struct Subscriber {
    stream: UnixStream,
    buffer: Vec<u8>,
}

fn subscribe(socket: &Path, args: serde_json::Value) -> (DaemonResponse, Subscriber) {
    let mut stream = UnixStream::connect(socket).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = DaemonRequest {
        method: "screen_stream".into(),
        name: None,
        args: Some(args),
        session_id: None,
        observation_origin: None,
        client_kind: None,
    };
    stream
        .write_all((serde_json::to_string(&request).unwrap() + "\n").as_bytes())
        .unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 65536];
    let newline = loop {
        if let Some(index) = buffer.iter().position(|&b| b == b'\n') {
            break index;
        }
        let read = stream.read(&mut chunk).expect("read ack");
        assert!(read > 0, "daemon closed before the ack");
        buffer.extend_from_slice(&chunk[..read]);
    };
    let response: DaemonResponse =
        serde_json::from_slice(&buffer[..newline]).expect("ack is a daemon response line");
    let rest = buffer.split_off(newline + 1);
    (
        response,
        Subscriber {
            stream,
            buffer: rest,
        },
    )
}

impl Subscriber {
    fn next_frame(&mut self, timeout: Duration) -> (FrameHeader, Vec<u8>) {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0u8; 65536];
        loop {
            if let Some((header, payload, used)) = decode_frame(&self.buffer) {
                let payload = payload.to_vec();
                self.buffer.drain(..used);
                return (header, payload);
            }
            assert!(Instant::now() < deadline, "no frame within {timeout:?}");
            let read = self.stream.read(&mut chunk).expect("read frame");
            assert!(read > 0, "daemon closed the stream");
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

fn ack_of(response: &DaemonResponse) -> StreamAck {
    assert!(response.ok, "{:?}", response.error);
    serde_json::from_value(response.result.clone().unwrap()).expect("ack shape")
}

fn nal_types(annex_b: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 4 < annex_b.len() {
        if annex_b[i..i + 4] == [0, 0, 0, 1] {
            types.push(annex_b[i + 4] & 0x1F);
            i += 4;
        } else {
            i += 1;
        }
    }
    types
}

fn ffprobe_dimensions(path: &Path) -> Option<(u32, u32)> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.trim().split(',');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[test]
#[ignore = "requires an unlocked macOS desktop and a TCC-authorized installed driver"]
fn jpeg_stream_frames_match_the_ack_and_coexist_with_recording() {
    let binary = driver_binary().canonicalize().expect("installed driver");
    let output = tempfile::tempdir_in("/tmp").unwrap();
    let socket = output.path().join("d.sock");
    let _stop = launch_installed_daemon(&binary, &socket);

    let (response, mut subscriber) =
        subscribe(&socket, json!({"fps": 5, "max_dim": 1280, "quality": 60}));
    let ack = ack_of(&response);
    assert_eq!(ack.format, StreamFormat::Jpeg);
    assert_eq!(ack.fps, 5);
    assert!(ack.width.max(ack.height) <= 1280, "{ack:?}");
    assert!(ack.width % 2 == 0 && ack.height % 2 == 0, "{ack:?}");

    for _ in 0..3 {
        let (header, payload) = subscriber.next_frame(Duration::from_secs(5));
        assert_eq!(&payload[..2], &[0xFF, 0xD8], "jpeg magic");
        assert!(!header.is_keyframe());
        assert!(header.capture_time_ms > 1_600_000_000_000);
        let image = image::load_from_memory(&payload).expect("decode jpeg frame");
        assert_eq!((image.width(), image.height()), (ack.width, ack.height));
    }

    // the recorder opens its own SCStream; it must work while a viewer is attached
    let mut driver = McpDriver::spawn_daemon_proxy_unrecorded(socket.to_str().unwrap())
        .expect("connect to the owned daemon");
    let recording_dir = output.path().join("rec");
    let started = driver.call(
        "start_recording",
        json!({"output_dir": recording_dir, "record_video": true}),
    );
    assert!(!started.is_error(), "{}", started.text());
    let (_, payload) = subscriber.next_frame(Duration::from_secs(5));
    assert_eq!(&payload[..2], &[0xFF, 0xD8]);
    std::thread::sleep(Duration::from_secs(2));
    let stopped = driver.call("stop_recording", json!({}));
    assert!(!stopped.is_error(), "{}", stopped.text());
    let mp4 = recording_dir.join("recording.mp4");
    let size = std::fs::metadata(&mp4).expect("recording.mp4 exists").len();
    assert!(size > 0, "recording.mp4 is empty");
    if let Some(dims) = ffprobe_dimensions(&mp4) {
        eprintln!("recording.mp4 probed at {}x{}", dims.0, dims.1);
    }

    // closing the client must free the slot: with the cap filled by fresh subscribers, one more is
    // refused, and that only works out if the first subscriber's stream was torn down
    drop(subscriber);
    std::thread::sleep(Duration::from_millis(500));
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_STREAMS {
        let (response, subscriber) = subscribe(&socket, json!({"fps": 1, "max_dim": 320}));
        ack_of(&response);
        held.push(subscriber);
    }
    let (refused, _) = subscribe(&socket, json!({"fps": 1, "max_dim": 320}));
    assert!(!refused.ok);
    assert!(
        refused.error.as_deref().unwrap_or("").contains("limit"),
        "{refused:?}"
    );
    drop(held);
}

#[test]
#[ignore = "requires an unlocked macOS desktop and a TCC-authorized installed driver"]
fn h264_stream_starts_with_a_decodable_keyframe() {
    let binary = driver_binary().canonicalize().expect("installed driver");
    let output = tempfile::tempdir_in("/tmp").unwrap();
    let socket = output.path().join("d.sock");
    let _stop = launch_installed_daemon(&binary, &socket);

    let (response, mut subscriber) = subscribe(
        &socket,
        json!({"format": "h264", "fps": 15, "max_dim": 1280, "bitrate_kbps": 1500}),
    );
    let ack = ack_of(&response);
    assert_eq!(ack.format, StreamFormat::H264);
    assert_eq!(ack.fps, 15);

    let (first, payload) = subscriber.next_frame(Duration::from_secs(5));
    assert!(first.is_keyframe(), "first frame must be an IDR");
    let types = nal_types(&payload);
    assert!(types.contains(&7), "SPS missing: {types:?}");
    assert!(types.contains(&8), "PPS missing: {types:?}");
    assert!(types.contains(&5), "IDR missing: {types:?}");
    let keyframe_path = output.path().join("first.h264");
    std::fs::write(&keyframe_path, &payload).unwrap();
    match ffprobe_dimensions(&keyframe_path) {
        Some(dims) => assert_eq!(dims, (ack.width, ack.height)),
        None => eprintln!("ffprobe unavailable; skipped keyframe decode check"),
    }

    // a second keyframe within the interval, non-keyframes in between carry no parameter sets
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut keyframes = 1;
    let mut frames = 1;
    while keyframes < 2 {
        assert!(Instant::now() < deadline, "no second keyframe in 10s");
        let (header, payload) = subscriber.next_frame(Duration::from_secs(5));
        frames += 1;
        let types = nal_types(&payload);
        if header.is_keyframe() {
            keyframes += 1;
            assert!(types.contains(&5), "{types:?}");
        } else {
            assert!(!types.contains(&7), "SPS on a P-frame: {types:?}");
        }
    }
    eprintln!("{frames} h264 frames until the second keyframe");
}
