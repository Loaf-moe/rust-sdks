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

//! Camera capture on macOS, over AVFoundation.
//!
//! [`cameras`] lists the cameras and [`CameraCapture::start`] captures one.
//! Each frame is the camera's own pixel buffer: [`CapturedFrame::native_buffer`]
//! wraps it for [`NativeVideoSource::capture_frame`], which hands it to the
//! encoder, and [`CapturedFrame::pixel_buffer`] gives it to a renderer. Neither
//! copies the pixels.
//!
//! [`NativeVideoSource::capture_frame`]: crate::video_source::native::NativeVideoSource::capture_frame

use std::{
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject},
    sel, AnyThread, ClassType, DefinedClass, Message,
};
// The external device type's older name: see `cameras`.
#[allow(deprecated)]
use objc2_av_foundation::AVCaptureDeviceTypeExternalUnknown;
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceType, AVCaptureDeviceTypeBuiltInWideAngleCamera,
    AVCaptureDeviceWasDisconnectedNotification, AVCaptureOutput, AVCaptureSession,
    AVCaptureSessionErrorKey, AVCaptureSessionPreset1280x720,
    AVCaptureSessionRuntimeErrorNotification, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVError, AVFoundationErrorDomain,
    AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNotificationName,
    NSNumber, NSProcessInfo, NSString,
};

use crate::video_frame::native::NativeBuffer;

/// A camera this Mac can capture from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    /// Identifies the camera across launches; what [`CameraCapture::start`] takes.
    pub unique_id: String,
    /// The camera's name as the system shows it.
    pub name: String,
}

impl CameraInfo {
    fn of(device: &AVCaptureDevice) -> Self {
        // SAFETY: Both are plain property reads of a live device.
        let (unique_id, name) = unsafe { (device.uniqueID(), device.localizedName()) };
        Self { unique_id: unique_id.to_string(), name: name.to_string() }
    }
}

/// The cameras connected now: built in, external, and an iPhone used as one.
pub fn cameras() -> Vec<CameraInfo> {
    // The names of the external and iPhone types that macOS 14 added are
    // symbols an older system does not have, and a program that names one
    // does not launch there. The external type's older name is on every
    // system and still finds external cameras; the iPhone type is spelled
    // out, and only asked for where the system knows it.
    #[allow(deprecated)]
    // SAFETY: These are device type constants AVFoundation exports on every macOS this builds for.
    let mut device_types: Vec<Retained<AVCaptureDeviceType>> = unsafe {
        vec![
            AVCaptureDeviceTypeBuiltInWideAngleCamera.retain(),
            AVCaptureDeviceTypeExternalUnknown.retain(),
        ]
    };
    if NSProcessInfo::processInfo().operatingSystemVersion().majorVersion >= 14 {
        device_types.push(NSString::from_str("AVCaptureDeviceTypeContinuityCamera"));
    }
    let device_types = NSArray::from_retained_slice(&device_types);
    // SAFETY: The array holds device types and the media type is AVFoundation's own constant.
    let devices = unsafe {
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &device_types,
            AVMediaTypeVideo,
            AVCaptureDevicePosition::Unspecified,
        )
        .devices()
    };
    devices.iter().map(|device| CameraInfo::of(&device)).collect()
}

/// The camera the system would pick: the one the person last chose in any
/// app's camera menu, else the best one connected.
pub fn default_camera() -> Option<CameraInfo> {
    // SAFETY: The selector was just checked, and the media type is AVFoundation's own constant.
    let device = unsafe {
        if has_system_preferred_camera() {
            AVCaptureDevice::systemPreferredCamera()
        } else {
            AVCaptureDevice::defaultDeviceWithMediaType(AVMediaTypeVideo?)
        }
    };
    device.map(|device| CameraInfo::of(&device))
}

/// Whether this macOS has `systemPreferredCamera`, which arrived in macOS 13.
fn has_system_preferred_camera() -> bool {
    // A class method: the metaclass is what answers for it.
    AVCaptureDevice::class().metaclass().responds_to(sel!(systemPreferredCamera))
}

/// Why a camera isn't capturing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    /// No connected camera has this id.
    #[error("no camera has the id {unique_id}")]
    NotFound { unique_id: String },
    /// The person, or a policy on this Mac, refused this application the camera.
    #[error("camera access is refused")]
    Refused,
    /// Another application holds the camera and does not share it.
    #[error("the camera is in use by another application")]
    InUse,
    /// The camera was unplugged or switched off.
    #[error("the camera was disconnected")]
    Disconnected,
    /// The capture session didn't take the camera as its input.
    #[error("the capture session refused the camera as an input")]
    InputRefused,
    /// The capture session didn't take a video output.
    #[error("the capture session refused a video output")]
    OutputRefused,
    /// The capture session stopped and gave no error.
    #[error("the capture session stopped with no error given")]
    StoppedWithoutError,
    /// Anything else the system reported, whole: the error's domain, its
    /// code in that domain, and its description.
    #[error("{message} ({domain} error {code})")]
    Other { domain: String, code: isize, message: String },
}

impl From<&NSError> for CaptureError {
    fn from(error: &NSError) -> Self {
        let domain = error.domain();
        // SAFETY: The domain is AVFoundation's own constant.
        let is_av_foundation = unsafe { AVFoundationErrorDomain }.is_some_and(|av| *av == *domain);
        match AVError(error.code()) {
            AVError::ApplicationIsNotAuthorizedToUseDevice if is_av_foundation => Self::Refused,
            AVError::DeviceInUseByAnotherApplication
            | AVError::DeviceAlreadyUsedByAnotherSession
                if is_av_foundation =>
            {
                Self::InUse
            }
            AVError::DeviceWasDisconnected | AVError::DeviceNotConnected if is_av_foundation => {
                Self::Disconnected
            }
            AVError(code) => Self::Other {
                domain: domain.to_string(),
                code,
                message: error.localizedDescription().to_string(),
            },
        }
    }
}

/// One frame from a camera or a screen: its pixel buffer, NV12 with full-range levels
/// (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`).
#[derive(Clone)]
pub struct CapturedFrame {
    pixel_buffer: CFRetained<CVPixelBuffer>,
    timestamp_us: i64,
}

// SAFETY: A pixel buffer is a Core Foundation object: retaining, releasing and
// reading its size are safe from any thread, and AVFoundation itself hands
// these buffers from its capture queue to whoever asked for them.
unsafe impl Send for CapturedFrame {}
// SAFETY: As above; a `CapturedFrame` only retains the buffer and reads its size.
unsafe impl Sync for CapturedFrame {}

impl CapturedFrame {
    /// The frame `sample_buffer` carries; `None` when it carries no picture.
    pub(crate) fn of(sample_buffer: &CMSampleBuffer) -> Option<Self> {
        // SAFETY: The caller passes a live sample buffer.
        let (pixel_buffer, time) =
            unsafe { (sample_buffer.image_buffer(), sample_buffer.presentation_time_stamp()) };
        let timestamp_us = if time.timescale > 0 {
            (i128::from(time.value) * 1_000_000 / i128::from(time.timescale)) as i64
        } else {
            0
        };
        Some(Self { pixel_buffer: pixel_buffer?, timestamp_us })
    }

    /// The frame's pixel buffer, retained, for a renderer.
    pub fn pixel_buffer(&self) -> CFRetained<CVPixelBuffer> {
        self.pixel_buffer.clone()
    }

    /// The pixel buffer as a buffer WebRTC encodes from, sharing its pixels.
    pub fn native_buffer(&self) -> NativeBuffer {
        let retained = CFRetained::into_raw(self.pixel_buffer.clone());
        // SAFETY: `retained` is a valid pixel buffer, and the reference the
        // clone just took is the one `from_cv_pixel_buffer` takes over.
        unsafe { NativeBuffer::from_cv_pixel_buffer(retained.as_ptr().cast()) }
    }

    /// When the camera took the frame, in microseconds on the host's clock.
    pub fn timestamp_us(&self) -> i64 {
        self.timestamp_us
    }

    /// The frame's width in pixels.
    pub fn width(&self) -> u32 {
        CVPixelBufferGetWidth(&self.pixel_buffer) as u32
    }

    /// The frame's height in pixels.
    pub fn height(&self) -> u32 {
        CVPixelBufferGetHeight(&self.pixel_buffer) as u32
    }
}

/// What a running capture reports, on a queue of its own.
pub enum CaptureEvent {
    /// The camera took a frame.
    Frame(CapturedFrame),
    /// The camera stopped giving frames, and will not start again. Reported once.
    Stopped(CaptureError),
}

type EventHandler = dyn Fn(CaptureEvent) + Send + Sync;

/// What the delegate and the notification observers share.
struct Reports {
    on_event: Box<EventHandler>,
    stopped: AtomicBool,
}

impl Reports {
    fn stop(&self, error: CaptureError) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            (self.on_event)(CaptureEvent::Stopped(error));
        }
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `FrameDelegate`
    // does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<Reports>]
    struct FrameDelegate;

    unsafe impl NSObjectProtocol for FrameDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for FrameDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output_sample_buffer(
            &self,
            _output: &AVCaptureOutput,
            sample_buffer: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            if let Some(frame) = CapturedFrame::of(sample_buffer) {
                (self.ivars().on_event)(CaptureEvent::Frame(frame));
            }
        }
    }
);

impl FrameDelegate {
    fn new(reports: Arc<Reports>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(reports);
        // SAFETY: `init` is NSObject's designated initializer, and the ivars are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// A camera being captured. Dropping it stops the camera.
pub struct CameraCapture {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    queue: DispatchRetained<DispatchQueue>,
    observers: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],
    // The output does not retain its delegate.
    _delegate: Retained<FrameDelegate>,
}

// SAFETY: A capture session and its output may be used from any thread as long
// as the calls don't overlap. `CameraCapture` has no methods: it is made on one
// thread and dropped on one.
unsafe impl Send for CameraCapture {}

impl CameraCapture {
    /// Starts capturing the camera `unique_id` names, at 1280 by 720 where
    /// the camera has that size and at its own default otherwise, frames in
    /// NV12 with full-range levels. A frame that arrives while `on_event`
    /// still handles the one before is dropped by AVFoundation.
    ///
    /// Ask the person for camera access first. Refused, this fails with
    /// [`CaptureError::Refused`]; not yet asked, it starts and no frame comes.
    ///
    /// `on_event` runs on a queue of this capture's own, one event at a time.
    /// No frame follows the drop of the capture; a `Stopped` the system
    /// reports while the capture is dropped can arrive just after it.
    /// Starting a camera takes the better part of a second; call this off the
    /// thread that draws. Do not drop the capture from inside `on_event`.
    pub fn start(
        unique_id: &str,
        on_event: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> Result<Self, CaptureError> {
        let reports = Arc::new(Reports { on_event: Box::new(on_event), stopped: false.into() });

        // SAFETY: A plain lookup by id.
        let device = unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(unique_id)) }
            .ok_or_else(|| CaptureError::NotFound { unique_id: unique_id.to_owned() })?;
        // SAFETY: The device is live.
        let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
            .map_err(|error| CaptureError::from(&*error))?;

        // SAFETY: Creating and configuring a session and an output this
        // function owns alone. Each `add` and the preset are asked about
        // first, since AVFoundation raises when one cannot be done.
        let (session, output, delegate, queue) = unsafe {
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
                session.setSessionPreset(AVCaptureSessionPreset1280x720);
            }
            if !session.canAddInput(&input) {
                return Err(CaptureError::InputRefused);
            }
            session.addInput(&input);

            let output = AVCaptureVideoDataOutput::new();
            let format =
                NSNumber::numberWithUnsignedInt(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
            let format_key = NSString::from_str(&kCVPixelBufferPixelFormatTypeKey.to_string());
            let settings: Retained<NSDictionary<NSString, AnyObject>> =
                NSDictionary::from_slices(&[&*format_key], &[format.as_ref()]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let delegate = FrameDelegate::new(reports.clone());
            let queue = DispatchQueue::new("io.livekit.camera-capture", None);
            output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*delegate)),
                Some(&queue),
            );
            if !session.canAddOutput(&output) {
                return Err(CaptureError::OutputRefused);
            }
            session.addOutput(&output);
            session.commitConfiguration();
            (session, output, delegate, queue)
        };

        // SAFETY: Both names are AVFoundation's own constants, and each
        // observer is removed when the capture is dropped.
        let observers = unsafe {
            [
                // A notification arrives on the thread that posts it; its
                // report goes to the capture's queue, where frames are reported.
                observe(AVCaptureDeviceWasDisconnectedNotification, &device, {
                    let (reports, queue) = (reports.clone(), queue.clone());
                    move |_| {
                        let reports = reports.clone();
                        queue.exec_async(move || reports.stop(CaptureError::Disconnected));
                    }
                }),
                observe(AVCaptureSessionRuntimeErrorNotification, &session, {
                    let (reports, queue) = (reports.clone(), queue.clone());
                    move |notification| {
                        let (reports, error) = (reports.clone(), runtime_error(notification));
                        queue.exec_async(move || reports.stop(error));
                    }
                }),
            ]
        };

        // SAFETY: The session is configured. This blocks until the camera runs.
        unsafe { session.startRunning() };
        Ok(Self { session, output, queue, observers, _delegate: delegate })
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in &self.observers {
            // SAFETY: The observer came from this notification centre.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
        // SAFETY: The session and output are live; stopping blocks until the
        // camera has stopped.
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
        // Wait for whatever the queue still holds, so no frame follows the drop.
        self.queue.exec_sync(|| {});
    }
}

/// Calls `handler` each time `object` posts the notification `name`.
///
/// # Safety
///
/// `name` must be a notification `object` posts.
unsafe fn observe(
    name: &NSNotificationName,
    object: &AnyObject,
    handler: impl Fn(&NSNotification) + Send + Sync + 'static,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        // SAFETY: The notification centre passes a live notification for the length of the call.
        handler(unsafe { notification.as_ref() });
    });
    // SAFETY: The block is copied by the notification centre and takes the argument it is called with.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(name),
            Some(object),
            None,
            &block,
        )
    }
}

/// The error a session's runtime-error notification carries.
fn runtime_error(notification: &NSNotification) -> CaptureError {
    // SAFETY: The key is AVFoundation's own constant.
    let key = unsafe { AVCaptureSessionErrorKey };
    notification
        .userInfo()
        .and_then(|info| info.objectForKey(key))
        .and_then(|error| error.downcast::<NSError>().ok())
        .map_or(CaptureError::StoppedWithoutError, |error| CaptureError::from(&*error))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error `code` in `domain`, as the system would report it.
    fn error_in(domain: &NSString, code: isize) -> Retained<NSError> {
        // SAFETY: An error with no user info is valid in any domain.
        unsafe { NSError::errorWithDomain_code_userInfo(domain, code, None) }
    }

    #[test]
    fn a_camera_another_application_holds_is_in_use() {
        // SAFETY: The domain is AVFoundation's own constant.
        let av_foundation = unsafe { AVFoundationErrorDomain }.expect("AVFoundation has a domain");
        let in_use = error_in(av_foundation, AVError::DeviceInUseByAnotherApplication.0);

        assert_eq!(CaptureError::from(&*in_use), CaptureError::InUse);
    }

    #[test]
    fn a_camera_the_system_refuses_or_lost_says_so() {
        // SAFETY: The domain is AVFoundation's own constant.
        let av_foundation = unsafe { AVFoundationErrorDomain }.expect("AVFoundation has a domain");
        let from = |code: AVError| CaptureError::from(&*error_in(av_foundation, code.0));

        assert_eq!(from(AVError::ApplicationIsNotAuthorizedToUseDevice), CaptureError::Refused);
        assert_eq!(from(AVError::DeviceWasDisconnected), CaptureError::Disconnected);
        assert_eq!(from(AVError::DeviceNotConnected), CaptureError::Disconnected);
        assert_eq!(from(AVError::DeviceAlreadyUsedByAnotherSession), CaptureError::InUse);
    }

    #[test]
    fn an_error_of_another_domain_keeps_its_domain_and_code() {
        let domain = NSString::from_str("NSOSStatusErrorDomain");
        let other = error_in(&domain, AVError::DeviceInUseByAnotherApplication.0);

        assert!(matches!(
            CaptureError::from(&*other),
            CaptureError::Other { domain, code, message: _ }
                if domain == "NSOSStatusErrorDomain"
                    && code == AVError::DeviceInUseByAnotherApplication.0
        ));
    }
}
