// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Screen capture on macOS, over ScreenCaptureKit and the system's picker.
//!
//! [`ScreenCapture::pick`] shows the system's content picker and captures
//! the screen, window or application the person picks, with its sound. Each
//! frame is the system's own pixel buffer, as a [`CapturedFrame`]: nothing
//! copies its pixels on the way to the encoder or to a renderer. The system
//! picker needs no Screen Recording permission.

use std::{
    ffi::{c_char, c_void},
    ptr::{self, NonNull},
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol, ProtocolObject},
    AnyThread, DefinedClass,
};
use objc2_core_audio_types::{kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
use objc2_foundation::NSError;
use objc2_screen_capture_kit::{
    SCContentFilter, SCContentSharingPicker, SCContentSharingPickerObserver, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamErrorCode, SCStreamErrorDomain,
    SCStreamOutput, SCStreamOutputType,
};

pub use crate::camera_capture::CapturedFrame;

/// The sample rate the content's sound is captured at.
pub const SOUND_RATE: u32 = 48_000;
/// The channels the content's sound is captured in.
pub const SOUND_CHANNELS: u32 = 2;
/// The samples in the 10 ms the content's sound is reported in.
const SOUND_CHUNK: usize = (SOUND_RATE / 100 * SOUND_CHANNELS) as usize;

/// How large and how often the content is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLimits {
    /// The most rows of pixels a frame has; taller content is scaled down to
    /// it. `None` captures the content at its own size.
    pub max_height: Option<u32>,
    /// The most pixels either side of a frame has; larger content is scaled
    /// down to it. `None` sets no such limit.
    pub max_side: Option<u32>,
    /// The most frames captured in a second.
    pub frames_a_second: u32,
}

/// What a capture was doing when the system failed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStep {
    /// Showing the picker.
    Pick,
    /// Starting to capture what was picked.
    Start,
    /// Capturing, after it had started.
    Capture,
}

/// A capture the system failed, whole: the error's domain, its code in that
/// domain, and its description.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} ({domain} error {code})")]
pub struct CaptureFailure {
    pub step: CaptureStep,
    pub domain: String,
    pub code: i64,
    pub message: String,
}

impl CaptureFailure {
    fn at(step: CaptureStep, error: &NSError) -> Self {
        Self {
            step,
            domain: error.domain().to_string(),
            // An `NSInteger`, 64 bits wide on every Mac.
            code: error.code() as i64,
            message: error.localizedDescription().to_string(),
        }
    }
}

/// Why a capture is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The person closed the picker before picking anything.
    NotPicked,
    /// The person stopped the capture from the system's own controls.
    ByPerson,
    /// The system failed it.
    Failed(CaptureFailure),
}

impl CaptureEnd {
    /// Why a stream that stopped with `error` is over.
    fn of_stopped(error: &NSError) -> Self {
        // SAFETY: The domain is ScreenCaptureKit's own constant.
        let is_stream_error = *error.domain() == *unsafe { SCStreamErrorDomain };
        if is_stream_error && error.code() == SCStreamErrorCode::UserStopped.0 {
            Self::ByPerson
        } else {
            Self::Failed(CaptureFailure::at(CaptureStep::Capture, error))
        }
    }
}

/// What a capture reports. Events come from the main thread and from queues
/// of the system's and of the capture's own.
pub enum CaptureEvent<'a> {
    /// The content is captured at this size, in pixels, from here on:
    /// reported once the first pick is captured, and again once a new pick
    /// or new limits have been taken.
    Sized { width: u32, height: u32 },
    /// The content changed and the system took a frame of it.
    Frame(CapturedFrame),
    /// 10 ms of the content's sound: interleaved 16-bit samples at
    /// [`SOUND_RATE`] in [`SOUND_CHANNELS`] channels.
    Sound(&'a [i16]),
    /// The capture is over. Reported once.
    Ended(CaptureEnd),
}

/// The size `content` is captured at with at most `max_height` rows and at
/// most `max_side` pixels a side: its own size when it fits, otherwise scaled
/// down to the limit it passes furthest, with its shape kept. Sizes are
/// even, as the pixel format's half-size colour plane needs.
fn captured_size(content: (u32, u32), max_height: Option<u32>, max_side: Option<u32>) -> (u32, u32) {
    let (width, height) = content;
    let even = |length: u32| (length.max(2) / 2) * 2;
    // The most rows, and the most columns, the limits leave.
    let rows = max_height.into_iter().chain(max_side).min().unwrap_or(height);
    let columns = max_side.unwrap_or(width);
    // Scaling to the rows would leave this many columns.
    let columns_at_rows = u64::from(width) * u64::from(rows) / u64::from(height.max(1));
    if height > rows && columns_at_rows <= u64::from(columns) {
        (even(columns_at_rows as u32), even(rows))
    } else if width > columns {
        let scaled = u64::from(height) * u64::from(columns) / u64::from(width);
        (even(columns), even(scaled as u32))
    } else {
        (even(width), even(height))
    }
}

/// A 32-bit float sample as a 16-bit one; a sample past full scale is held at it.
fn as_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

/// Adds to `samples` the sound in `planar`, which holds `channels` channels
/// of 32-bit float samples one after another, interleaved as 16-bit samples.
fn interleave_into(samples: &mut Vec<i16>, planar: &[f32], channels: usize) {
    let frames = planar.len().checked_div(channels).unwrap_or(0);
    samples.reserve(frames * channels);
    for frame in 0..frames {
        for channel in 0..channels {
            samples.push(as_i16(planar[channel * frames + frame]));
        }
    }
}

/// The content's sound on its way out. Its buffers are kept from one
/// stretch of sound to the next, so taking sound in allocates nothing once
/// they have grown.
#[derive(Default)]
struct PendingSound {
    /// Interleaved 16-bit samples not yet reported.
    samples: Vec<i16>,
    /// Room for a stretch's samples when they can't be read where they lie.
    copied: Vec<f32>,
}

impl PendingSound {
    /// Adds the sound `sample_buffer` carries. Adds nothing when it isn't
    /// 32-bit float sound at [`SOUND_RATE`] in [`SOUND_CHANNELS`] channels,
    /// the format the stream is configured for.
    fn add(&mut self, sample_buffer: &CMSampleBuffer) {
        // SAFETY: The sample buffer is live for the length of the call, and the
        // description pointer is read while the format description is held.
        let read = unsafe {
            sample_buffer.format_description().and_then(|description| {
                let format =
                    CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref()?;
                Some((*format, sample_buffer.num_samples() as usize, sample_buffer.data_buffer()?))
            })
        };
        let Some((format, frames, block)) = read else {
            return;
        };
        let channels = SOUND_CHANNELS as usize;
        let is_float = format.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        let is_as_configured =
            format.mChannelsPerFrame == SOUND_CHANNELS && format.mSampleRate as u32 == SOUND_RATE;
        if !is_float || format.mBitsPerChannel != 32 || !is_as_configured || frames == 0 {
            return;
        }
        let count = frames * channels;
        let bytes = count * size_of::<f32>();
        // SAFETY: A plain length read.
        if unsafe { block.data_length() } < bytes {
            return;
        }
        let mut reachable = 0usize;
        let mut start: *mut c_char = ptr::null_mut();
        // SAFETY: Both out-pointers are live locals; the total length isn't asked for.
        let status = unsafe { block.data_pointer(0, &mut reachable, ptr::null_mut(), &mut start) };
        let start = start.cast::<f32>();
        let floats = if status == 0 && reachable >= bytes && !start.is_null() && start.is_aligned()
        {
            // SAFETY: The block holds `bytes` bytes in one piece from `start`,
            // aligned as `f32`, and is held for as long as the slice is read.
            unsafe { slice::from_raw_parts(start, count) }
        } else {
            self.copied.resize(count, 0.0);
            let Some(room) = NonNull::new(self.copied.as_mut_ptr().cast::<c_void>()) else {
                return;
            };
            // SAFETY: `copied` has room for `bytes` bytes, and the block was
            // just checked to hold at least that many.
            if unsafe { block.copy_data_bytes(0, bytes, room) } != 0 {
                return;
            }
            self.copied.as_slice()
        };
        if format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0 {
            // The channels' planes lie one after another in the block.
            interleave_into(&mut self.samples, floats, channels);
        } else {
            self.samples.extend(floats.iter().copied().map(as_i16));
        }
    }
}

type EventHandler = dyn for<'a> Fn(CaptureEvent<'a>) + Send + Sync;

/// What the capture and the object the system calls back share.
struct Shared {
    on_event: Box<EventHandler>,
    ended: AtomicBool,
    state: Mutex<State>,
    /// The sound not yet reported; only the capture's queue takes it.
    sound: Mutex<PendingSound>,
    queue: DispatchRetained<DispatchQueue>,
}

struct State {
    limits: CaptureLimits,
    /// What is captured, once something was picked.
    picked: Option<Picked>,
}

/// The picked content and the stream that captures it.
struct Picked {
    /// The content's size in pixels.
    content: (u32, u32),
    stream: Stream,
}

/// A stream, to move across threads.
#[derive(Clone)]
struct Stream(Retained<SCStream>);

// SAFETY: A stream is used here from whichever thread holds the capture and
// from the main queue, one call at a time under the state's lock or after
// it. ScreenCaptureKit names no thread its calls must come from, and itself
// calls the stream's outputs and completion handlers on other queues.
unsafe impl Send for Stream {}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report(&self, event: CaptureEvent<'_>) {
        if !self.ended.load(Ordering::SeqCst) {
            (self.on_event)(event);
        }
    }

    fn end(&self, end: CaptureEnd) {
        if !self.ended.swap(true, Ordering::SeqCst) {
            (self.on_event)(CaptureEvent::Ended(end));
        }
    }

    /// Takes in the sound `sample_buffer` carries and reports every whole
    /// 10 ms there now is; what is left over waits for the next.
    fn report_sound(&self, sample_buffer: &CMSampleBuffer) {
        let mut sound = self.sound.lock().unwrap_or_else(PoisonError::into_inner);
        sound.add(sample_buffer);
        let whole = sound.samples.len() / SOUND_CHUNK * SOUND_CHUNK;
        for chunk in sound.samples[..whole].chunks_exact(SOUND_CHUNK) {
            self.report(CaptureEvent::Sound(chunk));
        }
        sound.samples.drain(..whole);
    }

    /// Asks `stream` to capture `content` within `limits`, and reports the
    /// size it is captured at once the stream has taken it. A change the
    /// stream doesn't take leaves it capturing as it was, and reports nothing.
    fn resize(self: &Arc<Self>, stream: &Stream, content: (u32, u32), limits: CaptureLimits) {
        let (configuration, (width, height)) = configuration(content, limits);
        let shared = Arc::clone(self);
        let resized = RcBlock::new(move |error: *mut NSError| {
            if error.is_null() {
                shared.report(CaptureEvent::Sized { width, height });
            }
        });
        // SAFETY: The stream and configuration are live; the block is copied by the system.
        unsafe { stream.0.updateConfiguration_completionHandler(&configuration, Some(&resized)) };
    }

    /// Asks the running `stream` to capture what `filter` stands for, at
    /// that content's size once the stream has taken it. A change the
    /// stream doesn't take leaves it capturing as it was.
    fn capture_other_content(self: &Arc<Self>, stream: &Stream, filter: &SCContentFilter) {
        let content = content_size(filter);
        let shared = Arc::clone(self);
        let moved = stream.clone();
        let taken = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                return;
            }
            let mut state = shared.state();
            let limits = state.limits;
            if let Some(picked) = &mut state.picked {
                picked.content = content;
            }
            drop(state);
            shared.resize(&moved, content, limits);
        });
        // SAFETY: The stream and filter are live; the block is copied by the system.
        unsafe { stream.0.updateContentFilter_completionHandler(filter, Some(&taken)) };
    }
}

/// The configuration that captures `content` within `limits`, and the size
/// in pixels it captures at.
fn configuration(
    content: (u32, u32),
    limits: CaptureLimits,
) -> (Retained<SCStreamConfiguration>, (u32, u32)) {
    let (width, height) = captured_size(content, limits.max_height, limits.max_side);
    // SAFETY: Setting plain properties of a configuration this function made.
    let configuration = unsafe {
        let configuration = SCStreamConfiguration::new();
        configuration.setWidth(width as usize);
        configuration.setHeight(height as usize);
        configuration.setScalesToFit(true);
        configuration.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        configuration.setShowsCursor(true);
        configuration.setMinimumFrameInterval(CMTime::new(1, limits.frames_a_second.max(1) as i32));
        configuration.setCapturesAudio(true);
        configuration.setExcludesCurrentProcessAudio(true);
        configuration.setSampleRate(SOUND_RATE as isize);
        configuration.setChannelCount(SOUND_CHANNELS as isize);
        configuration
    };
    (configuration, (width, height))
}

/// The size in pixels of what `filter` captures.
fn content_size(filter: &SCContentFilter) -> (u32, u32) {
    // SAFETY: Plain property reads of a live filter.
    let (rect, scale) = unsafe { (filter.contentRect(), f64::from(filter.pointPixelScale())) };
    ((rect.size.width * scale).round() as u32, (rect.size.height * scale).round() as u32)
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Receiver` does
    // not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<Shared>]
    struct Receiver;

    // SAFETY: `NSObjectProtocol` asks nothing beyond what `NSObject` gives.
    unsafe impl NSObjectProtocol for Receiver {}

    // SAFETY: Each method has the selector and the argument types the
    // picker's observer protocol declares.
    unsafe impl SCContentSharingPickerObserver for Receiver {
        #[unsafe(method(contentSharingPicker:didCancelForStream:))]
        fn did_cancel(&self, _picker: &SCContentSharingPicker, _stream: Option<&SCStream>) {
            let shared = self.ivars();
            // Closed over a running capture, the capture goes on.
            if shared.state().picked.is_none() {
                shared.end(CaptureEnd::NotPicked);
            }
        }

        #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
        fn did_update(
            &self,
            _picker: &SCContentSharingPicker,
            filter: &SCContentFilter,
            _stream: Option<&SCStream>,
        ) {
            self.capture(filter);
        }

        #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
        fn start_did_fail(&self, error: &NSError) {
            let shared = self.ivars();
            if shared.state().picked.is_none() {
                shared.end(CaptureEnd::Failed(CaptureFailure::at(CaptureStep::Pick, error)));
            }
        }
    }

    // SAFETY: The method has the selector and the argument types the
    // stream's output protocol declares.
    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            let shared = self.ivars();
            if kind == SCStreamOutputType::Screen {
                // A buffer with no picture says the content didn't change.
                if let Some(frame) = CapturedFrame::of(sample_buffer) {
                    shared.report(CaptureEvent::Frame(frame));
                }
            } else if kind == SCStreamOutputType::Audio {
                shared.report_sound(sample_buffer);
            }
        }
    }

    // SAFETY: The method has the selector and the argument types the
    // stream's delegate protocol declares.
    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            self.ivars().end(CaptureEnd::of_stopped(error));
        }
    }
);

// SAFETY: The receiver's only state is an `Arc<Shared>`, which is `Send` and
// `Sync`, and its methods take `&self`; retaining and releasing an object is
// safe from any thread.
unsafe impl Send for Receiver {}
// SAFETY: As above.
unsafe impl Sync for Receiver {}

impl Receiver {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: `init` is NSObject's designated initializer, and the ivars are set.
        unsafe { msg_send![super(this), init] }
    }

    /// Captures what `filter` stands for: starts the stream the first time,
    /// and moves the running stream to it after. Does nothing once the
    /// capture is over.
    fn capture(&self, filter: &SCContentFilter) {
        let shared = self.ivars();
        let mut state = shared.state();
        // Read under the lock the drop takes the stream under, so a pick
        // that lands as the capture is dropped starts no stream.
        if shared.ended.load(Ordering::SeqCst) {
            return;
        }
        if let Some(picked) = &state.picked {
            let stream = picked.stream.clone();
            drop(state);
            return shared.capture_other_content(&stream, filter);
        }
        let content = content_size(filter);
        let (configuration, (width, height)) = configuration(content, state.limits);
        // SAFETY: The filter and configuration are live, and the stream
        // does not outlive its delegate: the capture holds both.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                &configuration,
                Some(ProtocolObject::from_ref(self)),
            )
        };
        for kind in [SCStreamOutputType::Screen, SCStreamOutputType::Audio] {
            // SAFETY: The output and the queue are live for as long as the stream.
            let added = unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(self),
                    kind,
                    Some(&shared.queue),
                )
            };
            if let Err(error) = added {
                drop(state);
                return shared
                    .end(CaptureEnd::Failed(CaptureFailure::at(CaptureStep::Start, &error)));
            }
        }
        let started = {
            let shared = Arc::clone(shared);
            RcBlock::new(move |error: *mut NSError| {
                // SAFETY: The system passes a live error or null.
                match unsafe { error.as_ref() } {
                    Some(error) => {
                        shared
                            .end(CaptureEnd::Failed(CaptureFailure::at(CaptureStep::Start, error)));
                    }
                    None => shared.report(CaptureEvent::Sized { width, height }),
                }
            })
        };
        // SAFETY: The stream is configured; the block is copied by the system.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        state.picked = Some(Picked { content, stream: Stream(stream) });
    }
}

/// A screen, window or application being picked or captured. Dropping it
/// stops the capture and takes the system's sharing item away.
pub struct ScreenCapture {
    shared: Arc<Shared>,
    receiver: Retained<Receiver>,
}

impl ScreenCapture {
    /// Shows the system's picker and captures what the person picks, within
    /// `limits`: frames in NV12 with full-range levels, the cursor drawn in,
    /// and the content's sound without this process's own.
    ///
    /// `on_event` gets [`CaptureEvent::Sized`] once the first pick is
    /// captured, then frames and sound, and [`CaptureEvent::Ended`] once; a
    /// frame or sound on its way as the capture ends can follow it. A
    /// pick made later, here or from the system's sharing item, replaces the
    /// content and the capture goes on. Do not drop the capture from inside
    /// `on_event`.
    pub fn pick(
        limits: CaptureLimits,
        on_event: impl for<'a> Fn(CaptureEvent<'a>) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            on_event: Box::new(on_event),
            ended: AtomicBool::new(false),
            state: Mutex::new(State { limits, picked: None }),
            sound: Mutex::default(),
            queue: DispatchQueue::new("io.livekit.screen-capture", None),
        });
        let receiver = Receiver::new(Arc::clone(&shared));
        let observer = receiver.clone();
        DispatchQueue::main().exec_async(move || {
            // SAFETY: The picker is the system's shared one, used on the main queue.
            unsafe {
                let picker = SCContentSharingPicker::sharedPicker();
                picker.addObserver(ProtocolObject::from_ref(&*observer));
                picker.setActive(true);
                picker.present();
            }
        });
        Self { shared, receiver }
    }

    /// Shows the picker again for the running capture; what is picked
    /// replaces the content. Does nothing before the first pick.
    pub fn pick_again(&self) {
        let Some(stream) = self.shared.state().picked.as_ref().map(|picked| picked.stream.clone())
        else {
            return;
        };
        DispatchQueue::main().exec_async(move || {
            let stream = stream;
            // SAFETY: The picker is the system's shared one, used on the main queue.
            unsafe { SCContentSharingPicker::sharedPicker().presentPickerForStream(&stream.0) };
        });
    }

    /// Captures within `limits` from here on, the running capture too.
    pub fn set_limits(&self, limits: CaptureLimits) {
        let mut state = self.shared.state();
        state.limits = limits;
        let Some(Picked { content, stream }) = &state.picked else {
            return;
        };
        let (content, stream) = (*content, stream.clone());
        drop(state);
        self.shared.resize(&stream, content, limits);
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        // No event follows the drop.
        self.shared.ended.store(true, Ordering::SeqCst);
        let picked = self.shared.state().picked.take();
        if let Some(Picked { stream, .. }) = &picked {
            // The stream's delegate and outputs live until it has stopped.
            let held = self.receiver.clone();
            let stopped = RcBlock::new(move |_error: *mut NSError| {
                let _ = &held;
            });
            // SAFETY: The stream is live; the block is copied by the system.
            unsafe { stream.0.stopCaptureWithCompletionHandler(Some(&stopped)) };
        }
        let observer = self.receiver.clone();
        DispatchQueue::main().exec_async(move || {
            // SAFETY: The picker is the system's shared one, used on the main queue.
            unsafe {
                let picker = SCContentSharingPicker::sharedPicker();
                picker.removeObserver(ProtocolObject::from_ref(&*observer));
                picker.setActive(false);
            }
        });
        // Wait for a frame already being handled.
        self.shared.queue.exec_sync(|| {});
    }
}

#[cfg(test)]
mod tests {
    use objc2_foundation::NSString;

    use super::*;

    #[test]
    fn content_that_fits_is_captured_at_its_own_size() {
        assert_eq!(captured_size((1280, 720), Some(1080), None), (1280, 720));
        assert_eq!(captured_size((4112, 2580), None, None), (4112, 2580));
        assert_eq!(captured_size((4096, 2304), None, Some(4096)), (4096, 2304));
    }

    #[test]
    fn taller_content_is_scaled_to_the_height_with_its_shape_kept() {
        assert_eq!(captured_size((4112, 2580), Some(1080), None), (1720, 1080));
        assert_eq!(captured_size((3840, 2160), Some(720), None), (1280, 720));
    }

    #[test]
    fn content_with_a_side_past_the_limit_is_scaled_to_it_with_its_shape_kept() {
        // Wide, tall, and past both.
        assert_eq!(captured_size((5120, 2880), None, Some(4096)), (4096, 2304));
        assert_eq!(captured_size((2304, 5120), None, Some(4096)), (1842, 4096));
        assert_eq!(captured_size((6016, 3384), None, Some(4096)), (4096, 2304));
    }

    #[test]
    fn the_limit_content_passes_furthest_decides_its_size() {
        assert_eq!(captured_size((5120, 2880), Some(1080), Some(4096)), (1920, 1080));
        // A strip wider than the side allows at the rows asked for.
        assert_eq!(captured_size((10000, 1200), Some(1080), Some(4096)), (4096, 490));
    }

    #[test]
    fn an_odd_size_is_captured_one_pixel_smaller() {
        assert_eq!(captured_size((1281, 721), None, None), (1280, 720));
    }

    #[test]
    fn two_planes_are_interleaved_frame_by_frame() {
        // Left then right, two frames each.
        let planar = [0.0, 0.5, -0.5, 1.0];
        let mut samples = vec![7];

        interleave_into(&mut samples, &planar, 2);

        assert_eq!(samples, [7, 0, -16383, 16383, 32767]);
    }

    #[test]
    fn samples_past_full_scale_are_held_at_full_scale() {
        assert_eq!([as_i16(2.0), as_i16(-2.0)], [i16::MAX, -i16::MAX]);
    }

    /// The error `code` in `domain`, as the system would report it.
    fn error_in(domain: &NSString, code: isize) -> Retained<NSError> {
        // SAFETY: An error with no user info is valid in any domain.
        unsafe { NSError::errorWithDomain_code_userInfo(domain, code, None) }
    }

    #[test]
    fn a_stream_the_person_stopped_was_ended_by_the_person() {
        // SAFETY: The domain is ScreenCaptureKit's own constant.
        let stopped = error_in(unsafe { SCStreamErrorDomain }, SCStreamErrorCode::UserStopped.0);

        assert_eq!(CaptureEnd::of_stopped(&stopped), CaptureEnd::ByPerson);
    }

    #[test]
    fn a_stream_the_system_stopped_keeps_its_domain_and_code() {
        let domain = NSString::from_str("NSOSStatusErrorDomain");
        let other = error_in(&domain, SCStreamErrorCode::UserStopped.0);

        assert!(matches!(
            CaptureEnd::of_stopped(&other),
            CaptureEnd::Failed(CaptureFailure { step: CaptureStep::Capture, domain, code, message: _ })
                if domain == "NSOSStatusErrorDomain" && code == SCStreamErrorCode::UserStopped.0 as i64
        ));
    }
}
