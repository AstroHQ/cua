//! `screen_stream` daemon method: the per-connection socket task, and the CLI client that pipes the
//! raw frames to stdout.

use std::sync::atomic::{AtomicUsize, Ordering};

use cua_driver_core::daemon::screen_stream::{StreamArgs, MAX_CONCURRENT_STREAMS};
use cua_driver_core::daemon::DaemonResponse;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

static ACTIVE_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// One of the concurrent stream slots; released on drop.
struct StreamSlot;

impl StreamSlot {
    fn acquire() -> Option<Self> {
        let mut current = ACTIVE_STREAMS.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONCURRENT_STREAMS {
                return None;
            }
            match ACTIVE_STREAMS.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(seen) => current = seen,
            }
        }
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        ACTIVE_STREAMS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
pub fn active_streams() -> usize {
    ACTIVE_STREAMS.load(Ordering::Acquire)
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, response: &DaemonResponse) -> bool {
    let line = serde_json::to_string(response).unwrap() + "\n";
    writer.write_all(line.as_bytes()).await.is_ok() && writer.flush().await.is_ok()
}

/// Take over the connection after the request line. Writes one ack (or error) line, then frames
/// until the client closes its end or a write fails.
pub async fn serve<R, W>(args: Option<&serde_json::Value>, reader: R, mut writer: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let args = match StreamArgs::from_value(args) {
        Ok(args) => args,
        Err(error) => {
            write_line(&mut writer, &DaemonResponse::err(error, 64)).await;
            return;
        }
    };
    let Some(slot) = StreamSlot::acquire() else {
        write_line(
            &mut writer,
            &DaemonResponse::err(
                format!("screen_stream limit reached ({MAX_CONCURRENT_STREAMS} active)"),
                69,
            ),
        )
        .await;
        return;
    };
    run(args, reader, writer).await;
    drop(slot);
}

#[cfg(target_os = "macos")]
async fn run<R, W>(args: StreamArgs, mut reader: R, mut writer: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use cua_driver_core::daemon::screen_stream::{encode_frame, FLAG_KEYFRAME};
    use platform_macos::screen_stream::{FramePayload, ScreenStream};
    use tokio::io::AsyncReadExt;

    // SCShareableContent::get and start_capture block on SCK's queues
    let opened = tokio::task::spawn_blocking(move || ScreenStream::open(args)).await;
    let (stream, mut frames) = match opened {
        Ok(Ok(opened)) => opened,
        Ok(Err(error)) => {
            write_line(&mut writer, &DaemonResponse::err(error.to_string(), 70)).await;
            return;
        }
        Err(error) => {
            write_line(
                &mut writer,
                &DaemonResponse::err(format!("screen_stream open task failed: {error}"), 70),
            )
            .await;
            return;
        }
    };
    let ack = stream.ack.clone();
    tracing::info!(
        target: "screen_stream",
        format = ack.format.as_str(),
        width = ack.width,
        height = ack.height,
        fps = ack.fps,
        "screen stream started"
    );
    if !write_line(
        &mut writer,
        &DaemonResponse::ok(serde_json::to_value(&ack).unwrap()),
    )
    .await
    {
        return;
    }

    let started = std::time::Instant::now();
    let mut sent_frames = 0u64;
    let mut sent_bytes = 0u64;
    let mut discard = [0u8; 256];
    loop {
        tokio::select! {
            frame = frames.recv() => {
                let Some(frame) = frame else { break };
                let payload = match frame.payload {
                    FramePayload::H264(bytes) => bytes,
                    FramePayload::Bgra { width, height, bytes_per_row, data } => {
                        let quality = args.quality;
                        let encoded = tokio::task::spawn_blocking(move || {
                            cua_driver_core::image_utils::encode_bgra_to_jpeg(
                                &data, width, height, bytes_per_row, quality,
                            )
                        })
                        .await;
                        match encoded {
                            Ok(Ok(bytes)) => bytes,
                            Ok(Err(error)) => {
                                tracing::debug!(target: "screen_stream", "jpeg encode failed: {error}");
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                };
                let flags = if frame.keyframe { FLAG_KEYFRAME } else { 0 };
                let wire = encode_frame(frame.capture_time_ms, flags, &payload);
                if writer.write_all(&wire).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
                sent_frames += 1;
                sent_bytes += wire.len() as u64;
            }
            // the client never sends anything after the request; a read of 0 is its close
            read = reader.read(&mut discard) => {
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    }

    let dropped = stream.dropped_frames();
    let elapsed = started.elapsed();
    let _ = tokio::task::spawn_blocking(move || stream.stop()).await;
    tracing::info!(
        target: "screen_stream",
        format = ack.format.as_str(),
        frames = sent_frames,
        bytes = sent_bytes,
        dropped,
        seconds = elapsed.as_secs_f64(),
        "screen stream stopped"
    );
}

#[cfg(not(target_os = "macos"))]
async fn run<R, W>(_args: StreamArgs, _reader: R, mut writer: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    write_line(
        &mut writer,
        &cua_driver_core::daemon::screen_stream::unsupported_error(std::env::consts::OS),
    )
    .await;
}

// ── CLI client ─────────────────────────────────────────────────────────────

/// `cua-driver screen-stream`: send the request, echo the ack line to stderr, copy the binary
/// frames to stdout until either side closes. Exit code is the daemon's on an error line.
pub fn run_screen_stream_cmd(args: serde_json::Value, socket_path: &str) -> i32 {
    use std::io::{Read, Write};

    let mut stream = match connect(socket_path) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("screen-stream: {error}");
            return 69;
        }
    };
    let request = cua_driver_core::daemon::DaemonRequest {
        method: cua_driver_core::daemon::screen_stream::METHOD.to_owned(),
        name: None,
        args: Some(args),
        session_id: None,
        observation_origin: None,
        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
    };
    let line = serde_json::to_string(&request).unwrap() + "\n";
    if let Err(error) = stream.write_all(line.as_bytes()) {
        eprintln!("screen-stream: write request: {error}");
        return 69;
    }

    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let newline = loop {
        if let Some(index) = buffer.iter().position(|&byte| byte == b'\n') {
            break index;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                eprintln!("screen-stream: daemon closed connection without response");
                return 69;
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                eprintln!("screen-stream: read ack: {error}");
                return 69;
            }
        }
    };
    let ack_line = String::from_utf8_lossy(&buffer[..newline]).into_owned();
    eprintln!("{ack_line}");
    let response: DaemonResponse = match serde_json::from_str(&ack_line) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("screen-stream: malformed ack: {error}");
            return 70;
        }
    };
    if !response.ok {
        return response.exit_code.unwrap_or(1);
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    // stdout closing (head, a dead pipe) is the normal way to stop; not an error
    if out.write_all(&buffer[newline + 1..]).is_err() {
        return 0;
    }
    let _ = std::io::copy(&mut stream, &mut out);
    let _ = out.flush();
    0
}

#[cfg(unix)]
fn connect(socket_path: &str) -> anyhow::Result<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(socket_path)
        .map_err(|error| anyhow::anyhow!("connect to {socket_path}: {error}"))
}

#[cfg(not(any(unix, windows)))]
fn connect(socket_path: &str) -> anyhow::Result<std::fs::File> {
    anyhow::bail!("daemon client not supported on this platform (socket path: {socket_path})")
}

#[cfg(windows)]
fn connect(socket_path: &str) -> anyhow::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(socket_path)
        .map_err(|error| anyhow::anyhow!("connect to named pipe {socket_path}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::daemon::screen_stream::FRAME_HEADER_LEN;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn bad_args_get_an_error_line_and_no_frames() {
        let (client, server) = tokio::io::duplex(4096);
        let (server_reader, server_writer) = tokio::io::split(server);
        let args = serde_json::json!({"format": "gif"});
        let task =
            tokio::spawn(async move { serve(Some(&args), server_reader, server_writer).await });
        let (mut client_reader, _client_writer) = tokio::io::split(client);
        let mut bytes = Vec::new();
        client_reader.read_to_end(&mut bytes).await.unwrap();
        task.await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let response: DaemonResponse = serde_json::from_str(text.trim_end()).unwrap();
        assert!(!response.ok);
        assert!(response
            .error
            .unwrap()
            .contains("invalid screen_stream args"));
        assert_eq!(text.matches('\n').count(), 1);
        assert_eq!(active_streams(), 0);
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn unsupported_platform_reports_its_os() {
        let (client, server) = tokio::io::duplex(4096);
        let (server_reader, server_writer) = tokio::io::split(server);
        let task = tokio::spawn(async move { serve(None, server_reader, server_writer).await });
        let (mut client_reader, _client_writer) = tokio::io::split(client);
        let mut bytes = Vec::new();
        client_reader.read_to_end(&mut bytes).await.unwrap();
        task.await.unwrap();
        let response: DaemonResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            response.error.as_deref(),
            Some(format!("screen_stream is not supported on {}", std::env::consts::OS).as_str())
        );
        assert_eq!(response.exit_code, Some(70));
        assert_eq!(active_streams(), 0);
    }

    #[test]
    fn slots_cap_concurrent_streams() {
        let held: Vec<StreamSlot> = (0..MAX_CONCURRENT_STREAMS)
            .map(|_| StreamSlot::acquire().expect("slot"))
            .collect();
        assert!(StreamSlot::acquire().is_none());
        drop(held);
        assert_eq!(active_streams(), 0);
        let _ = FRAME_HEADER_LEN;
    }
}
