//! Live screen stream source (macOS): one SCStream per subscriber, frames handed to a bounded
//! channel as either raw BGRA (jpeg mode) or Annex-B h264 from a VideoToolbox session.
//!
//! This is deliberately separate from the recorder in `video_sckit.rs`. SCK runs several streams at
//! once, and the recorder's stream must keep writing its mp4 while a viewer is attached.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex};
use core_foundation::base::{kCFAllocatorDefault, CFRelease, TCFType};
use core_foundation::boolean::{CFBoolean, CFBooleanRef};
use core_foundation::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use core_foundation::number::CFBooleanGetValue;
use core_foundation::number::CFNumber;
use cua_driver_core::daemon::screen_stream::{unix_time_ms, StreamAck, StreamArgs, StreamFormat};
use screencapturekit::cm::CMTime as SckTime;
use screencapturekit::cm::SCFrameStatus;
use screencapturekit::prelude::{
    CMSampleBuffer, CMSampleBufferExt, CMSampleBufferSCExt, PixelFormat, SCContentFilter,
    SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutputTrait, SCStreamOutputType,
};
use tokio::sync::mpsc;

use crate::vt_ffi as vt;

pub enum FramePayload {
    /// Tightly packed rows are not guaranteed; `bytes_per_row` is the CVPixelBuffer stride.
    Bgra {
        width: u32,
        height: u32,
        bytes_per_row: usize,
        data: Vec<u8>,
    },
    /// Annex-B, SPS/PPS prepended on keyframes.
    H264(Vec<u8>),
}

pub struct Frame {
    pub capture_time_ms: u64,
    pub keyframe: bool,
    pub payload: FramePayload,
}

const H264_PTS_TIMESCALE: i32 = 1000;

/// Seconds between forced IDR frames. Short so a viewer that joins late, or loses a frame at the
/// channel, recovers quickly.
const KEYFRAME_INTERVAL_SECS: u32 = 2;

pub struct ScreenStream {
    stream: SCStream,
    // add_output_handler takes the handler by value but the SCK callbacks reference it through the
    // stream registry; keeping our own Arc means a stream dropped mid-frame cannot free the sink
    // under a running callback.
    sink: Arc<Sink>,
    pub ack: StreamAck,
    stopped: bool,
}

impl ScreenStream {
    /// Resolve the main display, open the SCStream and (for h264) the encoder, and start capture.
    /// Blocks on SCShareableContent, so call from a blocking thread.
    pub fn open(args: StreamArgs) -> anyhow::Result<(Self, mpsc::Receiver<Frame>)> {
        let content = SCShareableContent::get()
            .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;
        let display = content
            .displays()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no displays available for ScreenCaptureKit"))?;
        let (width, height) = args.scaled_size(display.width(), display.height());

        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build();

        // 420v goes straight into the hardware encoder; BGRA is what the jpeg path reads back
        let pixel_format = match args.format {
            StreamFormat::Jpeg => PixelFormat::BGRA,
            StreamFormat::H264 => PixelFormat::YCbCr_420v,
        };
        let config = SCStreamConfiguration::new()
            .with_width(width)
            .with_height(height)
            .with_scales_to_fit(true)
            .with_pixel_format(pixel_format)
            .with_queue_depth(3)
            .with_minimum_frame_interval(&SckTime::new(1, args.fps as i32))
            .with_shows_cursor(true);

        // latest wins: a full channel drops the frame in the SCK callback instead of queueing
        let (tx, rx) = mpsc::channel(1);
        let encoder = match args.format {
            StreamFormat::Jpeg => None,
            StreamFormat::H264 => Some(H264Encoder::new(width, height, args, tx.clone())?),
        };
        let sink = Arc::new(Sink {
            tx,
            encoder,
            dropped: AtomicU64::new(0),
        });

        let mut stream = SCStream::new(&filter, &config);
        stream.add_output_handler(HandlerRef(sink.clone()), SCStreamOutputType::Screen);
        stream
            .start_capture()
            .map_err(|e| anyhow::anyhow!("SCStream::start_capture failed: {e}"))?;

        let ack = StreamAck {
            format: args.format,
            width,
            height,
            fps: args.fps,
        };
        Ok((
            Self {
                stream,
                sink,
                ack,
                stopped: false,
            },
            rx,
        ))
    }

    pub fn dropped_frames(&self) -> u64 {
        self.sink.dropped.load(Ordering::Relaxed)
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Err(error) = self.stream.stop_capture() {
            tracing::warn!(target: "screen_stream", "SCStream::stop_capture failed: {error}");
        }
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        // stop SCK first so no callback can reach the encoder while it tears down
        self.stop_inner();
    }
}

struct Sink {
    tx: mpsc::Sender<Frame>,
    encoder: Option<H264Encoder>,
    dropped: AtomicU64,
}

struct HandlerRef(Arc<Sink>);

impl SCStreamOutputTrait for HandlerRef {
    fn did_output_sample_buffer(&self, sample: CMSampleBuffer, of_type: SCStreamOutputType) {
        if of_type != SCStreamOutputType::Screen {
            return;
        }
        // Idle still carries the last image; Blank/Suspended/Stopped do not
        match sample.frame_status() {
            Some(SCFrameStatus::Complete | SCFrameStatus::Idle | SCFrameStatus::Started) | None => {
            }
            Some(_) => return,
        }
        let Some(pixel_buffer) = sample.image_buffer() else {
            return;
        };
        let capture_time_ms = unix_time_ms();
        let sink = &self.0;
        match &sink.encoder {
            Some(encoder) => encoder.encode(&pixel_buffer, capture_time_ms),
            None => {
                let Ok(guard) = pixel_buffer.lock_read_only() else {
                    return;
                };
                let bytes_per_row = guard.bytes_per_row();
                let (width, height) = (guard.width(), guard.height());
                let needed = bytes_per_row * height;
                let slice = guard.as_slice();
                if slice.len() < needed || width == 0 || height == 0 {
                    return;
                }
                let data = slice[..needed].to_vec();
                drop(guard);
                let frame = Frame {
                    capture_time_ms,
                    keyframe: false,
                    payload: FramePayload::Bgra {
                        width: width as u32,
                        height: height as u32,
                        bytes_per_row,
                        data,
                    },
                };
                if sink.tx.try_send(frame).is_err() {
                    sink.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// State the VT output callback sees. Boxed and handed to VT as the refcon; freed after the
/// session is invalidated so no late callback can touch it.
struct VtOutput {
    tx: mpsc::Sender<Frame>,
    dropped: AtomicU64,
}

struct H264Encoder {
    session: vt::VTCompressionSessionRef,
    output: *mut VtOutput,
    started: Instant,
    frame_duration: vt::CMTime,
}

// VT sessions are thread safe; the raw pointers are only ever used through the FFI calls below
unsafe impl Send for H264Encoder {}
unsafe impl Sync for H264Encoder {}

impl H264Encoder {
    fn new(
        width: u32,
        height: u32,
        args: StreamArgs,
        tx: mpsc::Sender<Frame>,
    ) -> anyhow::Result<Self> {
        let output = Box::into_raw(Box::new(VtOutput {
            tx,
            dropped: AtomicU64::new(0),
        }));
        let mut session: vt::VTCompressionSessionRef = std::ptr::null_mut();
        let status = unsafe {
            vt::VTCompressionSessionCreate(
                kCFAllocatorDefault as _,
                width as i32,
                height as i32,
                vt::kCMVideoCodecType_H264,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                Some(vt_output_callback),
                output.cast(),
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            unsafe { drop(Box::from_raw(output)) };
            anyhow::bail!("VTCompressionSessionCreate failed: OSStatus {status}");
        }
        let encoder = Self {
            session,
            output,
            started: Instant::now(),
            frame_duration: vt::CMTime::new(
                i64::from(H264_PTS_TIMESCALE) / i64::from(args.fps.max(1)),
                H264_PTS_TIMESCALE,
            ),
        };

        let fps = i64::from(args.fps);
        unsafe {
            encoder.set_bool(vt::kVTCompressionPropertyKey_RealTime, true)?;
            encoder.set_bool(vt::kVTCompressionPropertyKey_AllowFrameReordering, false)?;
            encoder.set_raw(
                vt::kVTCompressionPropertyKey_ProfileLevel,
                vt::kVTProfileLevel_H264_Main_AutoLevel as _,
            )?;
            encoder.set_number(
                vt::kVTCompressionPropertyKey_AverageBitRate,
                i64::from(args.bitrate_kbps) * 1000,
            )?;
            encoder.set_number(vt::kVTCompressionPropertyKey_ExpectedFrameRate, fps)?;
            encoder.set_number(
                vt::kVTCompressionPropertyKey_MaxKeyFrameInterval,
                fps * i64::from(KEYFRAME_INTERVAL_SECS),
            )?;
            encoder.set_number(
                vt::kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                i64::from(KEYFRAME_INTERVAL_SECS),
            )?;
            let status = vt::VTCompressionSessionPrepareToEncodeFrames(session);
            if status != 0 {
                anyhow::bail!(
                    "VTCompressionSessionPrepareToEncodeFrames failed: OSStatus {status}"
                );
            }
        }
        Ok(encoder)
    }

    unsafe fn set_raw(
        &self,
        key: core_foundation::string::CFStringRef,
        value: core_foundation::base::CFTypeRef,
    ) -> anyhow::Result<()> {
        let status = vt::VTSessionSetProperty(self.session, key, value);
        if status != 0 {
            anyhow::bail!("VTSessionSetProperty failed: OSStatus {status}");
        }
        Ok(())
    }

    unsafe fn set_bool(
        &self,
        key: core_foundation::string::CFStringRef,
        value: bool,
    ) -> anyhow::Result<()> {
        let value = CFBoolean::from(value);
        self.set_raw(key, value.as_CFTypeRef())
    }

    unsafe fn set_number(
        &self,
        key: core_foundation::string::CFStringRef,
        value: i64,
    ) -> anyhow::Result<()> {
        let value = CFNumber::from(value);
        self.set_raw(key, value.as_CFTypeRef())
    }

    /// Runs on the SCK queue. No copy: VT retains the pixel buffer for as long as it needs it.
    fn encode(&self, pixel_buffer: &screencapturekit::cv::CVPixelBuffer, capture_time_ms: u64) {
        let pts = vt::CMTime::new(
            self.started.elapsed().as_millis() as i64,
            H264_PTS_TIMESCALE,
        );
        let refcon = Box::into_raw(Box::new(capture_time_ms));
        let status = unsafe {
            vt::VTCompressionSessionEncodeFrame(
                self.session,
                pixel_buffer.as_ptr(),
                pts,
                self.frame_duration,
                std::ptr::null(),
                refcon.cast(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            // VT never calls back for a frame it refused, so the refcon is ours again
            unsafe { drop(Box::from_raw(refcon)) };
            tracing::debug!(target: "screen_stream", "VTCompressionSessionEncodeFrame: OSStatus {status}");
        }
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            // CompleteFrames blocks until every pending callback has run, so the refcon box is
            // safe to free once Invalidate returns
            vt::VTCompressionSessionCompleteFrames(self.session, vt::CMTime::INVALID);
            vt::VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
            drop(Box::from_raw(self.output));
        }
    }
}

unsafe extern "C" fn vt_output_callback(
    output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: vt::OSStatus,
    info_flags: vt::VTEncodeInfoFlags,
    sample_buffer: vt::CMSampleBufferRef,
) {
    let capture_time_ms = if source_frame_refcon.is_null() {
        unix_time_ms()
    } else {
        *Box::from_raw(source_frame_refcon.cast::<u64>())
    };
    if output_refcon.is_null() {
        return;
    }
    let output = &*output_refcon.cast::<VtOutput>();
    if status != 0 || info_flags & vt::kVTEncodeInfo_FrameDropped != 0 || sample_buffer.is_null() {
        output.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let keyframe = is_keyframe(sample_buffer);
    let Some(annex_b) = annex_b_from_sample(sample_buffer, keyframe) else {
        return;
    };
    let frame = Frame {
        capture_time_ms,
        keyframe,
        payload: FramePayload::H264(annex_b),
    };
    if output.tx.try_send(frame).is_err() {
        output.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// A sample without the NotSync attachment is a sync sample (IDR).
unsafe fn is_keyframe(sample_buffer: vt::CMSampleBufferRef) -> bool {
    let attachments = vt::CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
        return true;
    }
    let dict = CFArrayGetValueAtIndex(attachments, 0) as CFDictionaryRef;
    if dict.is_null() {
        return true;
    }
    let not_sync = CFDictionaryGetValue(dict, vt::kCMSampleAttachmentKey_NotSync as _);
    if not_sync.is_null() {
        return true;
    }
    !CFBooleanGetValue(not_sync as CFBooleanRef)
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// AVCC (length-prefixed NALs) to Annex-B, with SPS/PPS in front on keyframes.
unsafe fn annex_b_from_sample(
    sample_buffer: vt::CMSampleBufferRef,
    keyframe: bool,
) -> Option<Vec<u8>> {
    let data_buffer = vt::CMSampleBufferGetDataBuffer(sample_buffer);
    if data_buffer.is_null() {
        return None;
    }
    let len = vt::CMBlockBufferGetDataLength(data_buffer);
    let mut avcc = vec![0u8; len];
    if vt::CMBlockBufferCopyDataBytes(data_buffer, 0, len, avcc.as_mut_ptr().cast()) != 0 {
        return None;
    }

    let mut out = Vec::with_capacity(len + 128);
    let mut nal_len_size = 4usize;
    let desc = vt::CMSampleBufferGetFormatDescription(sample_buffer);
    if !desc.is_null() {
        let mut count = 0usize;
        let mut header_len = 4i32;
        // index 0 also reports the total count and the NAL length prefix size
        let mut index = 0usize;
        loop {
            let mut ptr: *const u8 = std::ptr::null();
            let mut size = 0usize;
            let status = vt::CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                desc,
                index,
                &mut ptr,
                &mut size,
                &mut count,
                &mut header_len,
            );
            if status != 0 || ptr.is_null() {
                break;
            }
            if index == 0 {
                nal_len_size = header_len.clamp(1, 4) as usize;
            }
            if keyframe {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(std::slice::from_raw_parts(ptr, size));
            }
            index += 1;
            if index >= count {
                break;
            }
        }
    }

    let mut offset = 0usize;
    while offset + nal_len_size <= avcc.len() {
        let mut nal_len = 0usize;
        for byte in &avcc[offset..offset + nal_len_size] {
            nal_len = (nal_len << 8) | usize::from(*byte);
        }
        offset += nal_len_size;
        let end = offset.checked_add(nal_len)?.min(avcc.len());
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&avcc[offset..end]);
        offset = end;
    }
    Some(out)
}
