//! `screen_stream` daemon method: request args, ack, and the binary frame framing.
//!
//! One JSON request line, one JSON ack line, then the connection is binary until the client closes
//! it. Everything about the wire shape lives here so the daemon, the CLI client, and bary agree.

use serde::{Deserialize, Serialize};

pub const METHOD: &str = "screen_stream";

/// Bytes before each payload: u32 be length, u64 be capture time (unix ms), u8 flags.
pub const FRAME_HEADER_LEN: usize = 4 + 8 + 1;

/// flags bit 0: this h264 frame is an IDR with SPS/PPS prepended. Always 0 for jpeg.
pub const FLAG_KEYFRAME: u8 = 1;

pub const DEFAULT_FPS: u32 = 5;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 15;
pub const DEFAULT_MAX_DIM: u32 = 1280;
pub const DEFAULT_QUALITY: u8 = 60;
pub const MIN_QUALITY: u8 = 20;
pub const MAX_QUALITY: u8 = 90;
pub const DEFAULT_BITRATE_KBPS: u32 = 1500;
pub const MIN_BITRATE_KBPS: u32 = 200;
pub const MAX_BITRATE_KBPS: u32 = 20_000;

/// How many subscribers one daemon serves at once. Each one is its own SCStream, and for h264 its
/// own hardware encoder session.
pub const MAX_CONCURRENT_STREAMS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StreamFormat {
    #[default]
    Jpeg,
    H264,
}

impl StreamFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::H264 => "h264",
        }
    }
}

/// Resolved, clamped stream request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamArgs {
    pub format: StreamFormat,
    pub fps: u32,
    /// Longest side after scaling. 0 keeps the native size.
    pub max_dim: u32,
    /// jpeg only
    pub quality: u8,
    /// h264 only
    pub bitrate_kbps: u32,
}

impl Default for StreamArgs {
    fn default() -> Self {
        Self {
            format: StreamFormat::Jpeg,
            fps: DEFAULT_FPS,
            max_dim: DEFAULT_MAX_DIM,
            quality: DEFAULT_QUALITY,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct RawArgs {
    format: Option<StreamFormat>,
    fps: Option<u32>,
    max_dim: Option<u32>,
    quality: Option<u8>,
    bitrate_kbps: Option<u32>,
}

impl StreamArgs {
    /// Parse `args` from the request. Missing fields take defaults, out of range values clamp, an
    /// unknown format is an error.
    pub fn from_value(args: Option<&serde_json::Value>) -> Result<Self, String> {
        let raw: RawArgs = match args {
            None | Some(serde_json::Value::Null) => RawArgs::default(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| format!("invalid screen_stream args: {error}"))?,
        };
        let defaults = Self::default();
        Ok(Self {
            format: raw.format.unwrap_or(defaults.format),
            fps: raw.fps.unwrap_or(defaults.fps).clamp(MIN_FPS, MAX_FPS),
            max_dim: raw.max_dim.unwrap_or(defaults.max_dim),
            quality: raw
                .quality
                .unwrap_or(defaults.quality)
                .clamp(MIN_QUALITY, MAX_QUALITY),
            bitrate_kbps: raw
                .bitrate_kbps
                .unwrap_or(defaults.bitrate_kbps)
                .clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS),
        })
    }

    pub fn to_value(self) -> serde_json::Value {
        serde_json::json!({
            "format": self.format,
            "fps": self.fps,
            "max_dim": self.max_dim,
            "quality": self.quality,
            "bitrate_kbps": self.bitrate_kbps,
        })
    }

    /// Output size for a display of `width`x`height` pixels. Keeps aspect, never upscales, and rounds
    /// down to even because the h264 encoder wants even dimensions in 4:2:0.
    pub fn scaled_size(self, width: u32, height: u32) -> (u32, u32) {
        let longest = width.max(height);
        let (w, h) = if self.max_dim == 0 || longest <= self.max_dim {
            (width, height)
        } else {
            let scale = f64::from(self.max_dim) / f64::from(longest);
            (
                (f64::from(width) * scale).round() as u32,
                (f64::from(height) * scale).round() as u32,
            )
        };
        ((w & !1).max(2), (h & !1).max(2))
    }
}

/// The `result` object of the ack line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamAck {
    pub format: StreamFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub payload_len: u32,
    pub capture_time_ms: u64,
    pub flags: u8,
}

impl FrameHeader {
    pub fn encode(self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[..4].copy_from_slice(&self.payload_len.to_be_bytes());
        out[4..12].copy_from_slice(&self.capture_time_ms.to_be_bytes());
        out[12] = self.flags;
        out
    }

    pub fn decode(bytes: &[u8; FRAME_HEADER_LEN]) -> Self {
        Self {
            payload_len: u32::from_be_bytes(bytes[..4].try_into().unwrap()),
            capture_time_ms: u64::from_be_bytes(bytes[4..12].try_into().unwrap()),
            flags: bytes[12],
        }
    }

    pub fn is_keyframe(self) -> bool {
        self.flags & FLAG_KEYFRAME != 0
    }
}

/// Header + payload as one write.
pub fn encode_frame(capture_time_ms: u64, flags: u8, payload: &[u8]) -> Vec<u8> {
    let header = FrameHeader {
        payload_len: payload.len() as u32,
        capture_time_ms,
        flags,
    };
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(payload);
    out
}

/// Split one frame off the front of `buf`. Returns None when more bytes are needed.
pub fn decode_frame(buf: &[u8]) -> Option<(FrameHeader, &[u8], usize)> {
    if buf.len() < FRAME_HEADER_LEN {
        return None;
    }
    let header = FrameHeader::decode(buf[..FRAME_HEADER_LEN].try_into().unwrap());
    let end = FRAME_HEADER_LEN + header.payload_len as usize;
    if buf.len() < end {
        return None;
    }
    Some((header, &buf[FRAME_HEADER_LEN..end], end))
}

/// The error line for platforms without a capture backend.
pub fn unsupported_error(os: &str) -> super::DaemonResponse {
    super::DaemonResponse::err(format!("screen_stream is not supported on {os}"), 70)
}

pub fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips_through_the_framing() {
        let payload = b"\xFF\xD8hello";
        let bytes = encode_frame(1_700_000_000_123, FLAG_KEYFRAME, payload);
        assert_eq!(bytes.len(), FRAME_HEADER_LEN + payload.len());
        let (header, body, used) = decode_frame(&bytes).unwrap();
        assert_eq!(header.payload_len as usize, payload.len());
        assert_eq!(header.capture_time_ms, 1_700_000_000_123);
        assert!(header.is_keyframe());
        assert_eq!(body, payload);
        assert_eq!(used, bytes.len());

        // partial input waits for more
        assert!(decode_frame(&bytes[..bytes.len() - 1]).is_none());
        assert!(decode_frame(&bytes[..3]).is_none());
    }

    #[test]
    fn header_is_big_endian_with_trailing_flags() {
        let header = FrameHeader {
            payload_len: 0x0102_0304,
            capture_time_ms: 0x0A0B_0C0D_0E0F_1011,
            flags: 0,
        };
        assert_eq!(
            header.encode(),
            [1, 2, 3, 4, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11, 0]
        );
        assert!(!header.is_keyframe());
    }

    #[test]
    fn args_default_and_clamp() {
        let args = StreamArgs::from_value(None).unwrap();
        assert_eq!(args, StreamArgs::default());
        assert_eq!(args.format, StreamFormat::Jpeg);

        let args = StreamArgs::from_value(Some(&serde_json::json!({
            "format": "h264", "fps": 60, "max_dim": 0, "quality": 1, "bitrate_kbps": 1
        })))
        .unwrap();
        assert_eq!(args.format, StreamFormat::H264);
        assert_eq!(args.fps, MAX_FPS);
        assert_eq!(args.max_dim, 0);
        assert_eq!(args.quality, MIN_QUALITY);
        assert_eq!(args.bitrate_kbps, MIN_BITRATE_KBPS);

        let args =
            StreamArgs::from_value(Some(&serde_json::json!({"fps": 0, "quality": 200}))).unwrap();
        assert_eq!(args.fps, MIN_FPS);
        assert_eq!(args.quality, MAX_QUALITY);

        let error =
            StreamArgs::from_value(Some(&serde_json::json!({"format": "gif"}))).unwrap_err();
        assert!(error.contains("invalid screen_stream args"), "{error}");
    }

    #[test]
    fn scaled_size_keeps_aspect_and_even_dims() {
        let args = StreamArgs {
            max_dim: 1280,
            ..StreamArgs::default()
        };
        assert_eq!(args.scaled_size(2560, 1600), (1280, 800));
        assert_eq!(args.scaled_size(1000, 700), (1000, 700));
        assert_eq!(args.scaled_size(3024, 1964), (1280, 830));
        let native = StreamArgs {
            max_dim: 0,
            ..StreamArgs::default()
        };
        assert_eq!(native.scaled_size(3025, 1965), (3024, 1964));
    }

    #[test]
    fn unsupported_platform_error_is_explicit() {
        let response = unsupported_error("linux");
        assert!(!response.ok);
        assert_eq!(
            response.error.as_deref(),
            Some("screen_stream is not supported on linux")
        );
        assert_eq!(response.exit_code, Some(70));
    }

    #[test]
    fn ack_serializes_lowercase_format() {
        let ack = StreamAck {
            format: StreamFormat::H264,
            width: 1280,
            height: 800,
            fps: 15,
        };
        let value = serde_json::to_value(&ack).unwrap();
        assert_eq!(value["format"], "h264");
        assert_eq!(value["width"], 1280);
    }
}
