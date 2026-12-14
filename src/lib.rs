mod backend;
mod encode;
mod import;
mod vpp;
mod packed;
mod packed_defaults;
mod log;
pub mod va;

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    mem::{size_of, zeroed},
    os::fd::IntoRawFd,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::{atomic::{AtomicUsize, Ordering}, mpsc, Arc, Condvar, Mutex, MutexGuard},
    thread,
};
use va::*;
/// VA displays open in this process.
static INSTANCES: AtomicUsize = AtomicUsize::new(0);
type R<T = ()> = Result<T, VAStatus>;
const INVALID: VAStatus = VA_STATUS_ERROR_INVALID_PARAMETER as VAStatus;
const FAILED: VAStatus = VA_STATUS_ERROR_OPERATION_FAILED as VAStatus;
const UNIMPL: VAStatus = VA_STATUS_ERROR_UNIMPLEMENTED as VAStatus;
const NV12: u32 = u32::from_le_bytes(*b"NV12");
const P010: u32 = u32::from_le_bytes(*b"P010");
const P012: u32 = u32::from_le_bytes(*b"P012");
const P016: u32 = u32::from_le_bytes(*b"P016");
const YUV444P: u32 = u32::from_le_bytes(*b"444P");
const Q416: u32 = u32::from_le_bytes(*b"Q416");
/// Packed RGB formats are named by their byte order, not a little-endian integer word.
const RGB_BGRA: [u32; 2] = [VA_FOURCC_BGRA, VA_FOURCC_BGRX];
const RGB_ARGB: [u32; 2] = [VA_FOURCC_ARGB, VA_FOURCC_XRGB];
const RGB_RGBA: [u32; 2] = [VA_FOURCC_RGBA, VA_FOURCC_RGBX];
const ENC_MAX_DIM: u32 = 8192;
const MAX_DIM: u32 = 8192;

/// NVIDIA EGL exposes interleaved Cb/Cr as raw R/G samples under RG88/RG32.
/// Keep this vendor ABI for EGL and FFmpeg's high-depth DRM import; the aggregate VA
/// NV12/P01x format, physical sample order and allocation geometry remain authoritative.
fn chroma_layer_format(bytes_per_sample: u32) -> u32 {
    if bytes_per_sample == 1 { u32::from_le_bytes(*b"RG88") } else { u32::from_le_bytes(*b"RG32") }
}
/// Decode profiles, as the C driver reports them on NVDEC hardware that decodes them all (VP9 and
/// AV1 profiles above 0 4:2:0, and the 4:2:2 profiles, do not exist on NVDEC).
const PROFILES: [VAProfile; 21] = [
    VAProfileMPEG2Simple,
    VAProfileMPEG2Main,
    VAProfileMPEG4Simple,
    VAProfileMPEG4AdvancedSimple,
    VAProfileMPEG4Main,
    VAProfileVC1Simple,
    VAProfileVC1Main,
    VAProfileVC1Advanced,
    VAProfileVP8Version0_3,
    VAProfileH264ConstrainedBaseline,
    VAProfileH264Main,
    VAProfileH264High,
    VAProfileHEVCMain,
    VAProfileHEVCMain10,
    VAProfileHEVCMain12,
    VAProfileHEVCMain444,
    VAProfileHEVCMain444_10,
    VAProfileHEVCMain444_12,
    VAProfileVP9Profile0,
    VAProfileVP9Profile2,
    VAProfileAV1Profile0,
];
fn codec_of(profile: VAProfile) -> R<backend::Codec> {
    use backend::Codec::*;
    Ok(match profile {
        va::VAProfileH264ConstrainedBaseline | va::VAProfileH264Main | va::VAProfileH264High => H264,
        va::VAProfileHEVCMain | va::VAProfileHEVCMain10 | va::VAProfileHEVCMain12 | va::VAProfileHEVCMain444 | va::VAProfileHEVCMain444_10 | va::VAProfileHEVCMain444_12 => Hevc,
        va::VAProfileVP9Profile0 | va::VAProfileVP9Profile2 => Vp9,
        va::VAProfileAV1Profile0 => Av1,
        va::VAProfileMPEG2Simple | va::VAProfileMPEG2Main => Mpeg2,
        va::VAProfileMPEG4Simple | va::VAProfileMPEG4AdvancedSimple | va::VAProfileMPEG4Main => Mpeg4,
        va::VAProfileVC1Simple | va::VAProfileVC1Main | va::VAProfileVC1Advanced => Vc1,
        va::VAProfileVP8Version0_3 => Vp8,
        _ => return Err(VA_STATUS_ERROR_UNSUPPORTED_PROFILE as VAStatus),
    })
}
/// Render-target formats a decode profile accepts, as the C driver reports them in VAConfigAttribRTFormat.
fn profile_rt(profile: VAProfile) -> u32 {
    let (c420, c444) = (VA_RT_FORMAT_YUV420, VA_RT_FORMAT_YUV444);
    match profile {
        va::VAProfileHEVCMain10 => c420 | VA_RT_FORMAT_YUV420_10,
        va::VAProfileHEVCMain12 | va::VAProfileVP9Profile2 => c420 | VA_RT_FORMAT_YUV420_10 | VA_RT_FORMAT_YUV420_12,
        va::VAProfileAV1Profile0 => c420 | VA_RT_FORMAT_YUV420_10,
        va::VAProfileHEVCMain444 => c420 | c444,
        va::VAProfileHEVCMain444_10 => c420 | VA_RT_FORMAT_YUV420_10 | c444 | VA_RT_FORMAT_YUV444_10,
        va::VAProfileHEVCMain444_12 => c420 | VA_RT_FORMAT_YUV420_10 | VA_RT_FORMAT_YUV420_12 | c444 | VA_RT_FORMAT_YUV444_10 | VA_RT_FORMAT_YUV444_12,
        _ => c420,
    }
}

/// Pixel format of a surface. 10/12-bit samples sit in the high bits of 16-bit containers
/// (P010/P012, Q416), exactly as the engine writes them; 12-bit 4:2:0 is P012, 4:4:4 above 8 bits
/// is Q416 (three planes), as in the C driver. RGB surfaces (VideoProc only) hold one plane of
/// 4-byte pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Format {
    pub fourcc: u32,
    pub bit_depth: u32,
    pub chroma_444: bool,
}
impl Format {
    pub const NV12: Self = Self { fourcc: NV12, bit_depth: 8, chroma_444: false };
    /// The format of surfaces created with exactly this `VA_RT_FORMAT_*`.
    pub fn of_rt(rt: u32) -> Option<Self> {
        let (fourcc, bit_depth, chroma_444) = match rt {
            VA_RT_FORMAT_YUV420 => (NV12, 8, false),
            VA_RT_FORMAT_YUV420_10 => (P010, 10, false),
            VA_RT_FORMAT_YUV420_12 => (P012, 12, false),
            VA_RT_FORMAT_YUV444 => (YUV444P, 8, true),
            VA_RT_FORMAT_YUV444_10 => (Q416, 10, true),
            VA_RT_FORMAT_YUV444_12 => (Q416, 12, true),
            _ => return None,
        };
        Some(Self { fourcc, bit_depth, chroma_444 })
    }
    /// The container a surface of this fourcc holds (the depth of 16-bit formats is the lowest it carries).
    pub fn of_fourcc(fourcc: u32) -> Option<Self> {
        match fourcc {
            NV12 => Some(Self::NV12),
            P010 => Self::of_rt(VA_RT_FORMAT_YUV420_10),
            P012 => Self::of_rt(VA_RT_FORMAT_YUV420_12),
            YUV444P => Self::of_rt(VA_RT_FORMAT_YUV444),
            Q416 => Self::of_rt(VA_RT_FORMAT_YUV444_10),
            f if RGB_BGRA.contains(&f) || RGB_RGBA.contains(&f) || RGB_ARGB.contains(&f) => Some(Self { fourcc, bit_depth: 8, chroma_444: false }),
            _ => None,
        }
    }
    /// Whether this is a packed RGB format.
    pub fn rgb(self) -> bool {
        RGB_BGRA.contains(&self.fourcc) || RGB_RGBA.contains(&self.fourcc) || RGB_ARGB.contains(&self.fourcc)
    }
    /// The DRM format of an RGB surface's one plane.
    fn rgb_drm(self) -> u32 {
        match self.fourcc {
            VA_FOURCC_BGRX => u32::from_le_bytes(*b"XR24"),
            VA_FOURCC_RGBA => u32::from_le_bytes(*b"AB24"),
            VA_FOURCC_RGBX => u32::from_le_bytes(*b"XB24"),
            VA_FOURCC_ARGB => u32::from_le_bytes(*b"BA24"),
            VA_FOURCC_XRGB => u32::from_le_bytes(*b"BX24"),
            _ => u32::from_le_bytes(*b"AR24"),
        }
    }
    pub fn rt(self) -> u32 {
        if self.rgb() {
            return VA_RT_FORMAT_RGB32;
        }
        match (self.chroma_444, self.bit_depth) {
            (false, 8) => VA_RT_FORMAT_YUV420,
            (false, 10) => VA_RT_FORMAT_YUV420_10,
            (false, _) => VA_RT_FORMAT_YUV420_12,
            (true, 8) => VA_RT_FORMAT_YUV444,
            (true, 10) => VA_RT_FORMAT_YUV444_10,
            (true, _) => VA_RT_FORMAT_YUV444_12,
        }
    }
    pub fn bytes_per_sample(self) -> u32 {
        if self.rgb() { 4 } else if self.bit_depth > 8 { 2 } else { 1 }
    }
    /// Planes in memory: luma + interleaved CbCr, luma + Cb + Cr, or one RGB plane.
    pub fn planes(self) -> usize {
        if self.rgb() { 1 } else if self.chroma_444 { 3 } else { 2 }
    }
    /// The RM copy-out target format.
    pub fn target(self) -> u32 {
        match (self.chroma_444, self.bit_depth) {
            (false, 8) => nvrm::video::FORMAT_NV12,
            (false, 10) => nvrm::video::FORMAT_P010,
            (false, _) => nvrm::video::FORMAT_P016,
            (true, 8) => nvrm::video::FORMAT_YUV444P,
            (true, _) => nvrm::video::FORMAT_YUV444P16,
        }
    }
    /// Rows of each chroma plane for `height` luma rows.
    pub fn chroma_rows(self, height: u32) -> u32 {
        if self.chroma_444 { height } else { height.div_ceil(2) }
    }
    /// CPU layout of a tightly packed picture: (pitch, plane offsets, total size).
    pub fn packed(self, width: u32, height: u32) -> (u32, [u32; 3], usize) {
        let pitch = width * self.bytes_per_sample();
        let luma = pitch * height;
        let chroma = pitch * self.chroma_rows(height);
        let offsets = [0, luma, if self.chroma_444 { luma + chroma } else { 0 }];
        (pitch, offsets, (luma + chroma * (self.planes() as u32 - 1)) as usize)
    }
    /// DRM formats of separately exported planes, including the NVIDIA chroma view ABI.
    pub fn layer_formats(self) -> [u32; 3] {
        let r8 = u32::from_le_bytes(*b"R8  ");
        let r16 = u32::from_le_bytes(*b"R16 ");
        let uv = chroma_layer_format(self.bytes_per_sample());
        if self.rgb() {
            return [self.rgb_drm(), 0, 0];
        }
        match (self.chroma_444, self.bytes_per_sample()) {
            (false, 1) => [r8, uv, 0],
            (false, _) => [r16, uv, 0],
            (true, 1) => [r8; 3],
            (true, _) => [r16; 3],
        }
    }
    /// `VADRMPRIMESurfaceDescriptor::fourcc`: P012 is described as P016 (the same two-plane layout
    /// of 16-bit containers, which more importers accept), as in the C driver.
    pub fn descriptor_fourcc(self) -> u32 {
        if self.fourcc == P012 { P016 } else { self.fourcc }
    }
    /// The single DRM format of a composed layer, if one exists (Q416 has none).
    pub fn composed_format(self) -> Option<u32> {
        if self.rgb() {
            return Some(self.rgb_drm());
        }
        match self.fourcc {
            NV12 => Some(NV12),
            P010 => Some(P010),
            P012 => Some(P016),
            YUV444P => Some(u32::from_le_bytes(*b"YU24")),
            _ => None,
        }
    }
}
/// Element sizes of the codec's picture, IQ-matrix and slice parameter buffers.
fn parameter_sizes(codec: backend::Codec) -> (usize, Option<usize>, usize) {
    use backend::Codec::*;
    match codec {
        H264 => (size_of::<VAPictureParameterBufferH264>(), Some(size_of::<VAIQMatrixBufferH264>()), size_of::<VASliceParameterBufferH264>()),
        Hevc => (size_of::<VAPictureParameterBufferHEVC>(), Some(size_of::<VAIQMatrixBufferHEVC>()), size_of::<VASliceParameterBufferHEVC>()),
        Vp9 => (size_of::<VADecPictureParameterBufferVP9>(), None, size_of::<VASliceParameterBufferVP9>()),
        Av1 => (size_of::<VADecPictureParameterBufferAV1>(), None, size_of::<VASliceParameterBufferAV1>()),
        Vp8 => (size_of::<VAPictureParameterBufferVP8>(), Some(size_of::<VAIQMatrixBufferVP8>()), size_of::<VASliceParameterBufferVP8>()),
        Vc1 => (size_of::<VAPictureParameterBufferVC1>(), None, size_of::<VASliceParameterBufferVC1>()),
        Mpeg4 => (size_of::<VAPictureParameterBufferMPEG4>(), Some(size_of::<VAIQMatrixBufferMPEG4>()), size_of::<VASliceParameterBufferMPEG4>()),
        Mpeg2 => (size_of::<VAPictureParameterBufferMPEG2>(), Some(size_of::<VAIQMatrixBufferMPEG2>()), size_of::<VASliceParameterBufferMPEG2>()),
    }
}

/// Buffers rendered for one picture, kept raw: the codec backend interprets the parameters.
struct Frame {
    target: u32,
    pic: Option<Vec<u8>>,
    iq: Option<Vec<u8>>,
    groups: Vec<Vec<Vec<u8>>>, // slice parameter buffers, one entry per element
    data: Vec<Vec<u8>>,
    events: Vec<(bool, usize)>, // true: parameter group, false: data buffer
}
/// Outcome of work queued on a decoder thread. VA calls wait on it without holding the driver lock.
struct Completion {
    result: Mutex<Option<R>>,
    ready: Condvar,
    /// Asks the producer to settle the work now; taken by the first wait or poll that finds the
    /// result missing (a decode whose engine status the worker confirms on demand).
    nudge: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Completion {
    fn new() -> Arc<Self> {
        Arc::new(Self { result: Mutex::new(None), ready: Condvar::new(), nudge: Mutex::new(None) })
    }
    fn with_nudge(nudge: Box<dyn FnOnce() + Send>) -> Arc<Self> {
        Arc::new(Self { result: Mutex::new(None), ready: Condvar::new(), nudge: Mutex::new(Some(nudge)) })
    }
    fn done(result: R) -> Arc<Self> {
        Arc::new(Self { result: Mutex::new(Some(result)), ready: Condvar::new(), nudge: Mutex::new(None) })
    }
    fn set(&self, result: R) {
        if let Ok(mut slot) = self.result.lock() {
            slot.get_or_insert(result);
            self.ready.notify_all();
        }
    }
    fn nudge(&self) {
        if self.result.lock().map_or(true, |r| r.is_some()) {
            return;
        }
        let nudge = self.nudge.lock().ok().and_then(|mut n| n.take());
        if let Some(nudge) = nudge {
            nudge();
        }
    }
    fn poll(&self) -> Option<R> {
        self.nudge();
        *self.result.lock().ok()?
    }
    /// Like `wait`, but gives up after `timeout`: `None` if the work is still running.
    fn wait_timeout(&self, timeout: std::time::Duration) -> Option<R> {
        self.nudge();
        let deadline = std::time::Instant::now().checked_add(timeout);
        let mut slot = self.result.lock().ok()?;
        loop {
            if let Some(result) = *slot {
                return Some(result);
            }
            let remaining = match deadline {
                Some(deadline) => deadline.checked_duration_since(std::time::Instant::now())?,
                None => std::time::Duration::from_secs(3600),
            };
            if remaining.is_zero() {
                return None;
            }
            slot = self.ready.wait_timeout(slot, remaining).ok()?.0;
        }
    }
    fn wait(&self) -> R {
        self.nudge();
        let mut slot = self.result.lock().map_err(|_| FAILED)?;
        loop {
            if let Some(result) = *slot {
                return result;
            }
            slot = self.ready.wait(slot).map_err(|_| FAILED)?;
        }
    }
}
/// The worker's handle on a Completion: dropping it unfinished (worker exit or panic) fails the work,
/// so no VA call waits forever.
struct Pending(Arc<Completion>);
impl Pending {
    fn finish(self, result: R) {
        self.0.set(result);
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.0.set(Err(FAILED));
    }
}
/// A caller-owned byte range the worker fills. The caller blocks on the reply, keeping the
/// range alive and otherwise untouched, until the worker is done with it.
struct Destination(*mut u8, usize);
// SAFETY: see above; the range is accessed by one thread at a time.
unsafe impl Send for Destination {}
enum Command {
    Decode(backend::Picture, Pending),
    Copy(u32, Arc<backend::Export>, Pending),
    Readback(u32, backend::Rect, Destination, mpsc::Sender<Result<(), String>>),
    Release(u32),
    /// A waiter needs the decode of this target settled.
    Confirm(u32),
    Quit,
}
/// Decodes a worker submits ahead of their status confirmation (NVDEC runs them in order).
const MAX_UNCONFIRMED: usize = 4;
/// Owns one context's RM decoder; executes commands in submission order, so a picture's decode
/// precedes its copies, read-backs and release, and references precede the pictures using them.
struct Worker {
    tx: mpsc::Sender<Command>,
    join: Option<thread::JoinHandle<()>>,
}
fn gpu<T>(r: Result<T, String>) -> R<T> {
    r.map_err(|e| {
        eprintln!("rustnv: {e}");
        FAILED
    })
}
impl Worker {
    fn new(codec: backend::Codec, pci: [u32; 4], w: u32, h: u32, surfaces: usize, format: Format) -> R<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("rustnv-nvdec".into())
            .spawn(move || {
                let mut decoder = match backend::Decoder::new(codec, pci, w, h, surfaces, format) {
                    Ok(d) => {
                        let _ = ready_tx.send(Ok(()));
                        d
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Decodes whose engine status is not confirmed yet, in submission order. A decode
                // is only submitted; its Completion finishes once the picture is checked, so further
                // decodes and the copies after it queue on the GPU without a CPU wait in between.
                let mut unconfirmed: Vec<(u32, Pending)> = Vec::new();
                // Confirm the oldest decodes up to and including `target`'s (all with None).
                let confirm = |decoder: &mut backend::Decoder, unconfirmed: &mut Vec<(u32, Pending)>, target: Option<u32>| {
                    let n = match target {
                        Some(t) => match unconfirmed.iter().position(|(u, _)| *u == t) {
                            Some(i) => i + 1,
                            None => return,
                        },
                        None => unconfirmed.len(),
                    };
                    for (target, done) in unconfirmed.drain(..n) {
                        done.finish(decoder.finish(target).map_err(|e| {
                            eprintln!("rustnv: {e}");
                            VA_STATUS_ERROR_DECODING_ERROR as VAStatus
                        }));
                    }
                };
                loop {
                    let Ok(cmd) = rx.recv() else { break };
                    match cmd {
                        Command::Decode(picture, done) => {
                            // Decoding into the target again replaces its picture.
                            confirm(&mut decoder, &mut unconfirmed, Some(picture.target));
                            match decoder.decode(&picture) {
                                Ok(()) => unconfirmed.push((picture.target, done)),
                                Err(e) => {
                                    eprintln!("rustnv: {e}");
                                    done.finish(Err(VA_STATUS_ERROR_DECODING_ERROR as VAStatus));
                                }
                            }
                            // Bound the decodes in flight ahead of their confirmation.
                            if unconfirmed.len() > MAX_UNCONFIRMED {
                                let oldest = unconfirmed[0].0;
                                confirm(&mut decoder, &mut unconfirmed, Some(oldest));
                            }
                        }
                        // The copy is ordered after the decode on the GPU and checks the picture
                        // once it completed; the decode's own confirmation then needs no wait.
                        Command::Copy(id, output, done) => {
                            let result = decoder
                                .copy_into(id, &output)
                                .and_then(|fence| fence.map_or(Ok(()), |f| backend::wait_fence(&f)))
                                .and_then(|()| decoder.finish(id));
                            done.finish(gpu(result));
                            confirm(&mut decoder, &mut unconfirmed, Some(id));
                        }
                        Command::Readback(id, rect, dest, reply) => {
                            // SAFETY: `Destination` documents the caller keeps the range valid.
                            let dest = unsafe { std::slice::from_raw_parts_mut(dest.0, dest.1) };
                            let _ = reply.send(decoder.readback(id, rect, dest));
                            confirm(&mut decoder, &mut unconfirmed, Some(id));
                        }
                        Command::Release(id) => {
                            confirm(&mut decoder, &mut unconfirmed, Some(id));
                            decoder.release_surface(id);
                        }
                        Command::Confirm(id) => confirm(&mut decoder, &mut unconfirmed, Some(id)),
                        Command::Quit => break,
                    }
                }
                confirm(&mut decoder, &mut unconfirmed, None);
            })
            .map_err(|_| FAILED)?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                join: Some(join),
            }),
            result => {
                let _ = join.join();
                match result {
                    Ok(Err(e)) => gpu(Err(e)),
                    _ => Err(FAILED),
                }
            }
        }
    }
    /// Queues the decode of `picture`. The worker only submits it; the first wait on the returned
    /// Completion asks the worker to confirm the picture's engine status.
    fn decode(&self, picture: backend::Picture) -> Arc<Completion> {
        let (tx, target) = (self.tx.clone(), picture.target);
        let done = Completion::with_nudge(Box::new(move || {
            let _ = tx.send(Command::Confirm(target));
        }));
        let _ = self.tx.send(Command::Decode(picture, Pending(done.clone())));
        done
    }
    /// Queues work whose outcome is reported through the returned Completion.
    fn queue(&self, command: impl FnOnce(Pending) -> Command) -> Arc<Completion> {
        let done = Completion::new();
        // A dead worker drops the command, and with it the Pending, failing the work.
        let _ = self.tx.send(command(Pending(done.clone())));
        done
    }
    fn readback(&self, id: u32, rect: backend::Rect, dest: &mut [u8]) -> R<()> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Command::Readback(id, rect, Destination(dest.as_mut_ptr(), dest.len()), tx))
            .map_err(|_| FAILED)?;
        gpu(rx.recv().map_err(|_| FAILED)?)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Quit);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
enum OutputCommand {
    Export(u32, u32, u32, Format, bool, mpsc::Sender<Result<backend::Export, String>>),
    Release(u32),
    Quit,
}
// The pool and its RM objects never leave this thread. Only duplicated dma-buf
// handles cross threads; retaining the pool pins already exported allocations.
struct OutputWorker {
    tx: mpsc::Sender<OutputCommand>,
    join: Option<thread::JoinHandle<()>>,
}
impl OutputWorker {
    fn new(pci: [u32; 4]) -> R<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("rustnv-output".into())
            .spawn(move || {
                let mut pool = match backend::OutputPool::new(pci) {
                    Ok(pool) => {
                        let _ = ready_tx.send(Ok(()));
                        pool
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok(command) = rx.recv() {
                    match command {
                        OutputCommand::Export(id, w, h, format, separate, reply) => {
                            let _ = reply.send(pool.export(id, w, h, format, separate));
                        }
                        OutputCommand::Release(id) => pool.release(id),
                        OutputCommand::Quit => break,
                    }
                }
            })
            .map_err(|_| FAILED)?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                join: Some(join),
            }),
            result => {
                let _ = join.join();
                match result {
                    Ok(Err(e)) => gpu(Err(e)),
                    _ => Err(FAILED),
                }
            }
        }
    }
    fn export(&self, id: u32, w: u32, h: u32, format: Format, separate: bool) -> R<backend::Export> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(OutputCommand::Export(id, w, h, format, separate, tx))
            .map_err(|_| FAILED)?;
        gpu(rx.recv().map_err(|_| FAILED)?)
    }
}
impl Drop for OutputWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(OutputCommand::Quit);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
struct Context {
    codec: backend::Codec,
    format: Format,
    /// The config named no render-target format and the context's surfaces did not settle one
    /// (VP9 profile 2, AV1): the decoder is rebuilt when a picture targets a surface of another format.
    adaptive: bool,
    worker: Arc<Worker>,
    width: u32,
    height: u32,
    targets: HashSet<u32>,
    frame: Option<Frame>,
}
// A VA surface can outlive its decoding context (FFmpeg drains its last output afterward).
struct Surface {
    width: u32,
    height: u32,
    fourcc: u32,
    owner: Option<u32>,
    worker: Option<Arc<Worker>>,
    extent: (u32, u32),
    /// Latest queued decode (None until the first EndPicture), and the copy into `output` after it.
    decode: Option<Arc<Completion>>,
    copy: Option<Arc<Completion>>,
    output: Option<Arc<backend::Export>>,
    output_dirty: bool,
    /// CPU picture -> stable backing mirror, independent of picture authority.
    cpu_dirty: bool,
    upload: Option<Arc<Completion>>,
    input: Option<encode::Input>,
    /// Latest queued VideoProc output into this surface; its picture is then in `import` or the
    /// `backing` of `output`, and `decode` / `input` no longer apply.
    processed: Option<Arc<Completion>>,
    /// A client's DRM PRIME buffer this surface was created over; the encoder reads it in place.
    import: Option<Arc<import::Dma>>,
    /// The GPU view of `output` (encoder, VideoProc), created on first use.
    backing: Option<Arc<import::Dma>>,
    /// A client exported the surface for writing: from then on the picture lives in the backing,
    /// and encoding, VideoProc and read-back read what the client wrote there.
    writable: bool,
}
impl Surface {
    fn pending(&self) -> Vec<Arc<Completion>> {
        self.decode.iter().chain(&self.copy).chain(&self.processed).chain(&self.upload).cloned().collect()
    }
    /// The rules that make the picture's location unambiguous; checked after every call in debug
    /// builds. The picture is the newest of a decode, a VideoProc output, a CPU upload and a write
    /// through a writable export; each of those clears what the older ones left behind.
    #[cfg(debug_assertions)]
    fn violations(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        let mut rule = |broken: bool, what| if broken { v.push(what) };
        rule(self.decode.is_some() as u8 + self.processed.is_some() as u8 + self.input.is_some() as u8 > 1, "more than one of decode, processed, input");
        rule(self.copy.is_some() && self.decode.is_none(), "copy without decode");
        rule(self.backing.is_some() && self.output.is_none(), "backing without output");
        rule(self.writable && self.output.is_none(), "writable without output");
        rule(self.writable && self.input.is_some(), "writable with a CPU picture");
        rule(
            self.import.is_some() && (self.decode.is_some() || self.input.is_some() || self.output.is_some() || self.writable),
            "imported surface with a picture of its own",
        );
        v
    }
}
struct Buffer {
    context: Option<u32>,
    kind: VABufferType,
    size: u32,
    count: u32,
    bytes: Vec<u8>,
    mapped: bool,
    writing: bool,
    coded: Option<Box<VACodedBufferSegment>>,
    derived: Option<u32>,
}
struct Driver {
    /// The NVIDIA GPU behind the DRM device libva opened for this display.
    pci: [u32; 4],
    next: u32,
    /// Decode configs: profile and the render-target formats the client asked for (0: unspecified).
    configs: HashMap<u32, (VAProfile, u32)>,
    enc_configs: HashMap<u32, (VAProfile, u32, u32)>,
    enc_contexts: HashMap<u32, encode::Session>,
    surfaces: HashMap<u32, Surface>,
    contexts: HashMap<u32, Context>,
    buffers: HashMap<u32, Buffer>,
    images: HashMap<u32, VAImage>,
    output_worker: Option<OutputWorker>,
    vpp_configs: HashSet<u32>,
    vpp_contexts: HashMap<u32, vpp::Context>,
    vpp: Option<vpp::Worker>,
    /// Whether this GPU runs VideoProc, probed on first query.
    vpp_ok: Option<bool>,
}
impl Driver {
    fn new(pci: [u32; 4]) -> Self {
        Self {
            pci,
            next: 1,
            configs: HashMap::new(),
            surfaces: HashMap::new(),
            enc_configs: HashMap::new(),
            enc_contexts: HashMap::new(),
            contexts: HashMap::new(),
            buffers: HashMap::new(),
            images: HashMap::new(),
            output_worker: None,
            vpp_configs: HashSet::new(),
            vpp_contexts: HashMap::new(),
            vpp: None,
            vpp_ok: None,
        }
    }
    fn id(&mut self) -> R<u32> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or(VA_STATUS_ERROR_MAX_NUM_EXCEEDED as VAStatus)?;
        Ok(id)
    }
    fn surface(&self, id: u32) -> R<&Surface> {
        self.surfaces
            .get(&id)
            .ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)
    }
    fn context(&self, id: u32) -> R<&Context> {
        self.contexts
            .get(&id)
            .ok_or(VA_STATUS_ERROR_INVALID_CONTEXT as VAStatus)
    }
    fn buffer(&self, id: u32) -> R<&Buffer> {
        self.buffers
            .get(&id)
            .ok_or(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus)
    }
    /// Allocates the decode surface's stable exported backing on first use and queues the copy of
    /// the latest decode into it.
    fn ensure_output(&mut self, id: u32, separate_layers: bool) -> R {
        let s = self.surface(id)?;
        if s.output.is_none() {
            // mpv imports decoded layers as individual Vulkan images. On NVIDIA a
            // nonzero chroma offset can sample luma instead. Pre-exported pools
            // also request separate layers but may bind only the first fd for NV12.
            let separate = separate_layers && s.decode.is_some();
            let (w, h) = (s.width, s.height);
            let format = Format::of_fourcc(s.fourcc).ok_or(FAILED)?;
            if self.output_worker.is_none() {
                self.output_worker = Some(OutputWorker::new(self.pci)?);
            }
            let output = self.output_worker.as_ref().unwrap().export(id, w, h, format, separate)?;
            let s = self.surfaces.get_mut(&id).unwrap();
            s.output = Some(Arc::new(output));
            s.output_dirty = s.decode.is_some();
        }
        self.update_output(id)
    }
    /// Queues the copy into the exported backing after the latest decode and waits for it.
    /// Importers may never call vaSyncSurface again (Chrome syncs once, at export) and the NVIDIA
    /// GL driver ignores the dma-buf's implicit fences, so the picture has to be in the backing
    /// when vaEndPicture returns. A failed picture still reports at vaSyncSurface.
    fn update_output(&mut self, id: u32) -> R {
        let s = self.surfaces.get_mut(&id).ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)?;
        if s.decode.is_none() || !s.output_dirty {
            return s.copy.as_ref().map_or(Ok(()), |work| work.wait());
        }
        let Some(output) = s.output.as_ref() else {
            return Ok(());
        };
        let output = Arc::clone(output);
        let worker = s.worker.as_ref().ok_or(FAILED)?;
        let copy = worker.queue(|done| Command::Copy(id, output, done));
        let result = copy.wait();
        s.copy = Some(copy);
        s.output_dirty = false;
        result
    }
    fn vpp_supported(&mut self) -> bool {
        let pci = self.pci;
        *self.vpp_ok.get_or_insert_with(|| {
            nvrm::video::vpp::Processor::supported(pci).unwrap_or_else(|e| {
                log::log!("VideoProc unavailable: {e}");
                false
            })
        })
    }
    fn vpp_worker(&mut self) -> R<&vpp::Worker> {
        if self.vpp.is_none() {
            self.vpp = Some(vpp::Worker::new(self.pci)?);
        }
        Ok(self.vpp.as_ref().unwrap())
    }
    /// The GPU view of the surface's exported backing, created on first use.
    fn backing(&mut self, id: u32) -> R<Arc<import::Dma>> {
        let s = self.surfaces.get_mut(&id).ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)?;
        if s.backing.is_none() {
            let o = s.output.as_ref().ok_or(FAILED)?;
            let dma = import::Dma::from_backing(s.fourcc, o, s.width, s.height)?;
            s.backing = Some(Arc::new(dma));
        }
        Ok(s.backing.clone().unwrap())
    }
    /// Where the GPU reads the picture on `id` (the client's imported buffer, or the exported
    /// backing of a decoded or processed surface), with the work that must complete first; `None`
    /// for a surface whose picture only exists in CPU memory.
    fn gpu_view(&mut self, id: u32) -> R<Option<(Arc<import::Dma>, Vec<Arc<Completion>>)>> {
        let s = self.surface(id)?;
        if let Some(dma) = &s.import {
            return Ok(Some((dma.clone(), s.pending())));
        }
        if s.decode.is_none() && s.processed.is_none() && !s.writable {
            return Ok(None);
        }
        self.ensure_output(id, false)?;
        let dma = self.backing(id)?;
        Ok(Some((dma, self.surface(id)?.pending())))
    }
    /// Where VideoProc writes the picture of `id`, with the work on it that must complete first.
    fn target_view(&mut self, id: u32) -> R<(Arc<import::Dma>, Vec<Arc<Completion>>)> {
        let s = self.surface(id)?;
        if let Some(dma) = &s.import {
            return Ok((dma.clone(), s.pending()));
        }
        self.ensure_output(id, false)?;
        let dma = self.backing(id)?;
        Ok((dma, self.surface(id)?.pending()))
    }
}

/// Lends a derived image's actual CPU storage to GetImage, including across unlocked GPU waits.
fn image_write(d: &mut Driver, buffer: u32, begin: bool) -> R {
    let b = d.buffer(buffer)?;
    if begin && (b.mapped || b.writing) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    if let Some(surface) = b.derived {
        if begin && busy(d, surface) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
        let s = d.surfaces.get_mut(&surface).ok_or(INVALID)?;
        let input = s.input.as_mut().ok_or(INVALID)?;
        let b = d.buffers.get_mut(&buffer).unwrap();
        std::mem::swap(&mut input.bytes, &mut b.bytes);
        if !begin { s.cpu_dirty = true; s.upload = None; }
    }
    d.buffers.get_mut(&buffer).unwrap().writing = begin;
    Ok(())
}
unsafe fn array<'a, T>(p: *const T, n: usize) -> R<&'a [T]> {
    if n == 0 {
        return Ok(&[]);
    }
    if p.is_null() || n > isize::MAX as usize / size_of::<T>().max(1) {
        return Err(INVALID);
    }
    Ok(slice::from_raw_parts(p, n))
}
unsafe fn out<T>(p: *mut T, value: T) -> R {
    if p.is_null() {
        Err(INVALID)
    } else {
        p.write(value);
        Ok(())
    }
}
fn count(n: i32) -> R<usize> {
    usize::try_from(n).map_err(|_| INVALID)
}
fn dimensions(w: u32, h: u32, max: u32) -> R {
    if w == 0 || h == 0 || w > max || h > max || w % 2 != 0 || h % 2 != 0 {
        Err(VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED as VAStatus)
    } else {
        Ok(())
    }
}
fn supported(p: VAProfile, e: VAEntrypoint) -> R {
    if !PROFILES.contains(&p) {
        Err(VA_STATUS_ERROR_UNSUPPORTED_PROFILE as VAStatus)
    } else if e != VAEntrypointVLD {
        Err(VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT as VAStatus)
    } else {
        Ok(())
    }
}
fn max_decode_dim(profile: VAProfile) -> u32 {
    match profile {
        va::VAProfileMPEG2Simple | va::VAProfileMPEG2Main => 4080,
        va::VAProfileMPEG4Simple | va::VAProfileMPEG4AdvancedSimple | va::VAProfileMPEG4Main | va::VAProfileVC1Simple | va::VAProfileVC1Main | va::VAProfileVC1Advanced => 2048,
        va::VAProfileH264ConstrainedBaseline | va::VAProfileH264Main | va::VAProfileH264High | va::VAProfileVP8Version0_3 => 4096,
        _ => MAX_DIM,
    }
}
fn attribute(profile: VAProfile, t: VAConfigAttribType) -> u32 {
    match t {
        va::VAConfigAttribRTFormat => profile_rt(profile),
        // What cuvidGetDecoderCaps reports on Ada NVDEC (H.264 and VP8 4096, MPEG-2 4080, MPEG-4 and VC-1 2048, the rest 8192).
        va::VAConfigAttribMaxPictureWidth | va::VAConfigAttribMaxPictureHeight => max_decode_dim(profile),
        _ => VA_ATTRIB_NOT_SUPPORTED,
    }
}
/// Failed calls are traced under `NVD_LOG`.
fn logged(name: &str, status: VAStatus) -> VAStatus {
    if status != 0 {
        log::log!("{name} failed: status {status}");
    }
    status
}
unsafe fn invoke(ctx: VADriverContextP, f: impl FnOnce(&mut Driver) -> R) -> VAStatus {
    invoke_unlocked(ctx, |m| f(&mut *lock(m)?))
}
/// For calls that wait on GPU work: the closure takes the driver lock itself and must not hold it
/// while waiting, so other threads keep decoding and exporting meanwhile.
unsafe fn invoke_unlocked(ctx: VADriverContextP, f: impl FnOnce(&Mutex<Driver>) -> R) -> VAStatus {
    if ctx.is_null() || (*ctx).pDriverData.is_null() {
        return VA_STATUS_ERROR_INVALID_DISPLAY as VAStatus;
    }
    let m = &*((*ctx).pDriverData as *const Mutex<Driver>);
    let status = match catch_unwind(AssertUnwindSafe(|| f(m))) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => FAILED,
    };
    #[cfg(debug_assertions)]
    check_surfaces(m);
    status
}
/// Debug builds: aborts on a surface whose picture location is ambiguous, so a test cannot miss it.
#[cfg(debug_assertions)]
fn check_surfaces(m: &Mutex<Driver>) {
    let Ok(d) = m.lock() else { return };
    for (id, s) in &d.surfaces {
        let broken = s.violations();
        if !broken.is_empty() {
            eprintln!("rustnv: surface {id} state invariant broken: {}", broken.join(", "));
            std::process::abort();
        }
    }
}
fn lock(m: &Mutex<Driver>) -> R<MutexGuard<'_, Driver>> {
    m.lock().map_err(|_| FAILED)
}
/// Fills `dest` with the `rect` of a surface (see [`Format::packed`] for the layout) once its
/// latest decode completed. Waits for the decode without the driver lock; `dest` is borrowed from
/// the driver, so the caller holds the lock for the short copy.
fn readback(d: &mut MutexGuard<'_, Driver>, id: u32, rect: backend::Rect, buffer: u32) -> R<()> {
    let s = d.surface(id)?;
    let invalid = VA_STATUS_ERROR_INVALID_SURFACE as VAStatus;
    let worker = s.worker.clone().ok_or(invalid)?;
    let dest = d.buffers.get_mut(&buffer).ok_or(VA_STATUS_ERROR_INVALID_IMAGE as VAStatus)?;
    if dest.mapped { return Err(INVALID); }
    worker.readback(id, rect, &mut dest.bytes)
}
/// The latest decode of a surface; waiting on it needs no driver lock.
fn decoded(m: &Mutex<Driver>, id: u32) -> R<Arc<Completion>> {
    let d = lock(m)?;
    d.surface(id)?.decode.clone().ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)
}
macro_rules! callback {
    ($name:ident($ctx:ident $(, $arg:ident : $ty:ty)*) |$d:ident| $body:block) => {
        unsafe extern "C" fn $name($ctx: VADriverContextP, $($arg: $ty),*) -> VAStatus { log::debug!("{}", stringify!($name)); logged(stringify!($name), invoke($ctx, |$d| $body)) }
    };
}
macro_rules! callback_unlocked {
    ($name:ident($ctx:ident $(, $arg:ident : $ty:ty)*) |$m:ident| $body:block) => {
        unsafe extern "C" fn $name($ctx: VADriverContextP, $($arg: $ty),*) -> VAStatus { log::debug!("{}", stringify!($name)); logged(stringify!($name), invoke_unlocked($ctx, |$m| $body)) }
    };
}
callback!(query_profiles(ctx, list: *mut VAProfile, n: *mut i32) |d| {
    let vpp = d.vpp_supported();
    encode::query_profiles(list, n, vpp)
});
callback!(query_entrypoints(ctx, p: VAProfile, list: *mut VAEntrypoint, n: *mut i32) |d| {
    let vpp = p == VAProfileNone && d.vpp_supported();
    encode::query_entrypoints(p, list, n, vpp)
});
callback!(get_config_attributes(ctx, p: VAProfile, e: VAEntrypoint, attrs: *mut VAConfigAttrib, n: i32) |d| {
    if e == VAEntrypointEncSlice { return encode::get_attributes(p, attrs, n); }
    if e == VAEntrypointVideoProc { return vpp::get_attributes(d, p, attrs, n); }
    supported(p, e)?; for i in 0..count(n)? { let a = array(attrs, count(n)?)?[i]; (*attrs.add(i)).value = attribute(p, a.type_); } Ok(())
});
callback!(create_config(ctx, p: VAProfile, e: VAEntrypoint, attrs: *mut VAConfigAttrib, n: i32, id: *mut u32) |d| {
    if e == VAEntrypointEncSlice { return encode::create_config(d, p, attrs, n, id); }
    if e == VAEntrypointVideoProc { return vpp::create_config(d, p, attrs, n, id); }
    supported(p, e)?; if id.is_null() { return Err(INVALID); }
    let mut rt = 0;
    // As the C driver, only the render-target formats matter: the client names those it will use, and they must be among the profile's.
    for a in array(attrs, count(n)?)? {
        if a.type_ != va::VAConfigAttribRTFormat { continue; }
        let value = attribute(p, a.type_);
        if a.value & !value != 0 || a.value == 0 { return Err(VA_STATUS_ERROR_ATTR_NOT_SUPPORTED as VAStatus); }
        rt = a.value;
    }
    let key = d.id()?; d.configs.insert(key, (p, rt)); out(id, key)
});
callback!(destroy_config(ctx, id: u32) |d| { if d.enc_configs.remove(&id).is_some() || d.vpp_configs.remove(&id) { return Ok(()); } d.configs.remove(&id).ok_or(VA_STATUS_ERROR_INVALID_CONFIG as VAStatus)?; Ok(()) });
callback!(query_config(ctx, id: u32, p: *mut VAProfile, e: *mut VAEntrypoint, attrs: *mut VAConfigAttrib, n: *mut i32) |d| {
    if let Some(&config) = d.enc_configs.get(&id) { return encode::query_config(config, p, e, attrs, n); }
    if d.vpp_configs.contains(&id) { return vpp::query_config(p, e, attrs, n); }
    let (profile, _) = *d.configs.get(&id).ok_or(VA_STATUS_ERROR_INVALID_CONFIG as VAStatus)?;
    if p.is_null() || e.is_null() || attrs.is_null() || n.is_null() { return Err(INVALID); }
    out(p, profile)?; out(e, VAEntrypointVLD)?;
    out(attrs, VAConfigAttrib { type_: VAConfigAttribRTFormat, value: profile_rt(profile) })?; out(n, 1)
});
/// Surface creation parameters from `VASurfaceAttrib`: the picture format, and the client's DRM
/// PRIME buffer when the surfaces wrap one (dimensions then come from the descriptor).
unsafe fn surface_attributes(attrs: &[VASurfaceAttrib], format: u32, w: &mut u32, h: &mut u32) -> R<(u32, Option<Arc<import::Dma>>)> {
    let mut fourcc = if format == VA_RT_FORMAT_RGB32 { VA_FOURCC_BGRA } else { Format::of_rt(format).map_or(NV12, |f| f.fourcc) };
    let (mut memory, mut descriptor) = (0, ptr::null_mut());
    for a in attrs {
        if a.flags & VA_SURFACE_ATTRIB_SETTABLE == 0 { continue; }
        match a.type_ {
            va::VASurfaceAttribPixelFormat | va::VASurfaceAttribMemoryType | va::VASurfaceAttribUsageHint if a.value.type_ != VAGenericValueTypeInteger => return Err(INVALID),
            va::VASurfaceAttribExternalBufferDescriptor if a.value.type_ != VAGenericValueTypePointer => return Err(INVALID),
            va::VASurfaceAttribPixelFormat if encode::INPUT_FORMATS.contains(&(a.value.value.i as u32)) || Format::of_fourcc(a.value.value.i as u32).is_some_and(Format::rgb) => fourcc = a.value.value.i as u32,
            va::VASurfaceAttribPixelFormat if import::Kind::of(a.value.value.i as u32).is_some() => (),
            va::VASurfaceAttribMemoryType => memory = a.value.value.i as u32,
            va::VASurfaceAttribExternalBufferDescriptor => descriptor = a.value.value.p,
            va::VASurfaceAttribUsageHint => (),
            _ => return Err(VA_STATUS_ERROR_ATTR_NOT_SUPPORTED as VAStatus),
        }
    }
    let supported = VA_SURFACE_ATTRIB_MEM_TYPE_VA | VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME | VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2;
    if memory & !supported != 0 { return Err(VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE as VAStatus); }
    let dma = if descriptor.is_null() || memory & (VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME | VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2) == 0 {
        None
    } else if memory & VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 != 0 {
        Some(import::Dma::from_prime2(&*descriptor.cast::<VADRMPRIMESurfaceDescriptor>())?)
    } else {
        Some(import::Dma::from_prime(&*descriptor.cast::<VASurfaceAttribExternalBuffers>(), drm_prime_assume_linear())?)
    };
    if let Some(dma) = &dma {
        fourcc = dma.fourcc;
        if dma.width > 0 { *w = dma.width; }
        if dma.height > 0 { *h = dma.height; }
    }
    Ok((fourcc, dma.map(Arc::new)))
}
/// Legacy DRM_PRIME carries no modifier, so it is honoured (as linear) only on request, as in the C driver.
pub(crate) fn drm_prime_assume_linear() -> bool {
    std::env::var("NVD_DRM_PRIME_ASSUME_LINEAR").is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}
/// Memory types offered to clients. Legacy DRM_PRIME stays hidden unless it can be honoured: Chrome imports
/// through whatever is offered and would otherwise fail instead of falling back to vaPutImage.
pub(crate) fn offered_memory_types() -> u32 {
    let legacy = if drm_prime_assume_linear() { VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME } else { 0 };
    VA_SURFACE_ATTRIB_MEM_TYPE_VA | VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 | legacy
}
callback!(create_surfaces2(ctx, format: u32, w: u32, h: u32, surfaces: *mut u32, n: u32, attrs: *mut VASurfaceAttrib, na: u32) |d| {
    if format & !(VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV420_10 | VA_RT_FORMAT_YUV420_12 | VA_RT_FORMAT_YUV444 | VA_RT_FORMAT_YUV444_10 | VA_RT_FORMAT_YUV444_12 | VA_RT_FORMAT_RGB32) != 0 || format == 0 {
        return Err(VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT as VAStatus);
    }
    if n == 0 || surfaces.is_null() { return Err(INVALID); }
    let (mut w, mut h) = (w, h);
    let (fourcc, import) = surface_attributes(array(attrs, na as usize)?, format, &mut w, &mut h)?;
    if import.is_some() && n != 1 { return Err(INVALID); }
    if format == VA_RT_FORMAT_RGB32 && !Format::of_fourcc(fourcc).is_some_and(Format::rgb) && import.is_none() { return Err(VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT as VAStatus); }
    dimensions(w, h, ENC_MAX_DIM)?;
    for i in 0..n as usize {
        let id = d.id()?;
        d.surfaces.insert(id, Surface {
            width: w, height: h, fourcc, owner: None, worker: None, extent: (w, h),
            decode: None, copy: None, output: None, output_dirty: false, cpu_dirty: false, upload: None, input: None, processed: None,
            import: import.clone(), backing: None, writable: false,
        });
        surfaces.add(i).write(id);
    }
    Ok(())
});
unsafe extern "C" fn create_surfaces(
    ctx: VADriverContextP,
    w: i32,
    h: i32,
    format: i32,
    n: i32,
    surfaces: *mut u32,
) -> VAStatus {
    if w < 0 || h < 0 || n < 0 {
        return INVALID;
    }
    create_surfaces2(
        ctx,
        format as u32,
        w as u32,
        h as u32,
        surfaces,
        n as u32,
        ptr::null_mut(),
        0,
    )
}
callback!(destroy_surfaces(ctx, ids: *mut u32, n: i32) |d| {
    let ids = array(ids, count(n)?)?; let mut seen = HashSet::new();
    for id in ids { d.surface(*id)?; if !seen.insert(*id) { return Err(INVALID); }
        if busy(d, *id) || derived(d, *id) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    }
    for id in ids {
        let s = d.surfaces.remove(id).unwrap();
        if let Some(worker) = s.worker { worker.tx.send(Command::Release(*id)).map_err(|_| FAILED)?; }
        if s.output.is_some() { d.output_worker.as_ref().ok_or(FAILED)?.tx.send(OutputCommand::Release(*id)).map_err(|_| FAILED)?; }
        for c in d.contexts.values_mut() { c.targets.remove(id); }
        for session in d.enc_contexts.values() { session.forget(*id); }
        if let Some(vpp) = &d.vpp { vpp.forget(*id); }
    }
    Ok(())
});
callback!(create_context(ctx, config: u32, w: i32, h: i32, flags: i32, targets: *mut u32, n: i32, id: *mut u32) |d| {
    if let Some(&config) = d.enc_configs.get(&config) { return encode::create_context(d, config, w, h, targets, n, id); }
    if d.vpp_configs.contains(&config) { return vpp::create_context(d, w, h, id); }
    if !d.configs.contains_key(&config) { return Err(VA_STATUS_ERROR_INVALID_CONFIG as VAStatus); }
    if id.is_null() || w <= 0 || h <= 0 { return Err(INVALID); } dimensions(w as u32, h as u32, MAX_DIM)?;
    if flags & !(VA_PROGRESSIVE as i32) != 0 { return Err(VA_STATUS_ERROR_FLAG_NOT_SUPPORTED as VAStatus); }
    let targets: HashSet<u32> = array(targets, count(n)?)?.iter().copied().collect();
    for target in &targets { let s = d.surface(*target)?; if s.width < w as u32 || s.height < h as u32 { return Err(INVALID); } }
    let (profile, rt) = d.configs[&config];
    let codec = codec_of(profile)?;
    let (format, adaptive) = context_format(d, profile, rt, &targets)?;
    let worker = Arc::new(Worker::new(codec, d.pci, w as u32, h as u32, targets.len(), format)?); let key = d.id()?;
    log::log!("decode context {key}: {codec:?} {w}x{h} {} targets", targets.len());
    d.contexts.insert(key, Context { codec, format, adaptive, worker, width: w as u32, height: h as u32, targets, frame: None }); out(id, key)
});
/// The surface format a decode context produces. The profile fixes it, except VP9 profile 2 and
/// AV1 (10 or 12-bit streams): then the config's render-target format decides, else the format of
/// the context's surfaces, else the profile's usual depth (VP9 profile 2: 10-bit; AV1: 8-bit), as
/// the C driver does.
fn context_format(d: &Driver, profile: VAProfile, rt: u32, targets: &HashSet<u32>) -> R<(Format, bool)> {
    let mut adaptive = false;
    let fixed = match profile {
        va::VAProfileHEVCMain10 => VA_RT_FORMAT_YUV420_10,
        va::VAProfileHEVCMain12 => VA_RT_FORMAT_YUV420_12,
        va::VAProfileHEVCMain444 => VA_RT_FORMAT_YUV444,
        va::VAProfileHEVCMain444_10 => VA_RT_FORMAT_YUV444_10,
        va::VAProfileHEVCMain444_12 => VA_RT_FORMAT_YUV444_12,
        va::VAProfileVP9Profile2 | va::VAProfileAV1Profile0 => {
            // The config's RTFormat is only a hint (Chrome asks for YUV420 and then creates 10-bit surfaces, as the C
            // driver tolerates): the decoder follows the surfaces, and is rebuilt when a picture targets another format.
            adaptive = true;
            let from_targets = || targets.iter().filter_map(|t| d.surfaces.get(t)).find_map(|s| Format::of_fourcc(s.fourcc)).map(Format::rt);
            let wanted = |mask: u32| [VA_RT_FORMAT_YUV420_12, VA_RT_FORMAT_YUV420_10, VA_RT_FORMAT_YUV420].into_iter().find(|f| mask & f != 0);
            from_targets().and_then(wanted).or_else(|| wanted(rt)).unwrap_or(VA_RT_FORMAT_YUV420)
        }
        _ => VA_RT_FORMAT_YUV420,
    };
    let format = Format::of_rt(fixed).ok_or(INVALID)?;
    for t in targets.iter().filter(|_| !adaptive) {
        // 16-bit containers hold any depth above 8: P010 surfaces serve 10-bit streams, P012 12-bit ones.
        let s = d.surface(*t)?;
        if Format::of_fourcc(s.fourcc).is_none_or(|f| f.fourcc != format.fourcc || f.chroma_444 != format.chroma_444) {
            return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus);
        }
    }
    Ok((format, adaptive))
}
/// Rebuilds an adaptive context's decoder for the format of the surface a picture targets.
fn retarget(d: &mut Driver, id: u32, target: u32) -> R {
    let fourcc = d.surface(target)?.fourcc;
    let c = d.context(id)?;
    if !c.adaptive || fourcc == c.format.fourcc { return Ok(()); }
    let format = Format::of_fourcc(fourcc).filter(|f| !f.chroma_444 && !f.rgb()).ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)?;
    let worker = Arc::new(Worker::new(c.codec, d.pci, c.width, c.height, c.targets.len(), format)?);
    let c = d.contexts.get_mut(&id).unwrap();
    c.worker = worker;
    c.format = format;
    Ok(())
}
callback!(destroy_context(ctx, id: u32) |d| {
    if d.enc_contexts.remove(&id).is_some() || d.vpp_contexts.remove(&id).is_some() {
        d.buffers.retain(|_, b| b.context != Some(id));
        return Ok(());
    }
    d.contexts.remove(&id).ok_or(VA_STATUS_ERROR_INVALID_CONTEXT as VAStatus)?;
    d.buffers.retain(|_, b| b.context != Some(id));
    Ok(())
});
fn buffer_shape(codec: backend::Codec, kind: VABufferType, size: u32) -> bool {
    let (pic, iq, slice) = parameter_sizes(codec);
    let size = size as usize;
    // HEVC clients above Main 10 send the range-extension structs, which start with the base ones.
    let extended = codec == backend::Codec::Hevc;
    let (pic_ext, slice_ext) = (size_of::<VAPictureParameterBufferHEVCExtension>(), size_of::<VASliceParameterBufferHEVCExtension>());
    match kind {
        va::VAPictureParameterBufferType => size == pic || extended && size == pic_ext,
        va::VAIQMatrixBufferType => iq == Some(size),
        va::VASliceParameterBufferType => size == slice || extended && size == slice_ext,
        va::VASliceDataBufferType => size != 0,
        va::VABitPlaneBufferType => codec == backend::Codec::Vc1 && size != 0,
        va::VAProbabilityBufferType => codec == backend::Codec::Vp8 && size as usize == size_of::<VAProbabilityDataBufferVP8>(),
        _ => false,
    }
}
callback!(create_buffer(ctx, context: u32, kind: VABufferType, size: u32, n: u32, data: *mut c_void, id: *mut u32) |d| {
    if id.is_null() || n == 0 { return Err(INVALID); }
    if d.vpp_contexts.contains_key(&context) {
        if !vpp::buffer_shape(kind, size) { return Err(VA_STATUS_ERROR_UNSUPPORTED_BUFFERTYPE as VAStatus); }
    } else if !d.enc_contexts.contains_key(&context) {
        let codec = d.context(context)?.codec;
        if !buffer_shape(codec, kind, size) { return Err(VA_STATUS_ERROR_UNSUPPORTED_BUFFERTYPE as VAStatus); }
    }
    let len = (size as usize).checked_mul(n as usize).filter(|v| *v <= isize::MAX as usize).ok_or(INVALID)?;
    let mut bytes = Vec::new(); bytes.try_reserve_exact(len).map_err(|_| VA_STATUS_ERROR_ALLOCATION_FAILED as VAStatus)?; bytes.resize(len, 0);
    if !data.is_null() { ptr::copy_nonoverlapping(data as *const u8, bytes.as_mut_ptr(), len); }
    let key = d.id()?;
    d.buffers.insert(key, Buffer {
        context: Some(context), kind, size, count: n, bytes, mapped: false, writing: false,
        coded: if kind == VAEncCodedBufferType { Some(Box::default()) } else { None },
        derived: None,
    });
    out(id, key)
});
callback!(set_buffer_elements(ctx, id: u32, n: u32) |d| {
    let b = d.buffers.get_mut(&id).ok_or(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus)?;
    if b.mapped || b.context.is_none() || n == 0 || (b.size as usize).checked_mul(n as usize).is_none_or(|v| v > b.bytes.len()) { return Err(INVALID); } b.count = n; Ok(())
});
callback!(map_buffer(ctx, id: u32, p: *mut *mut c_void) |d| {
    encode::map_buffer(d, id, p)
});
callback!(unmap_buffer(ctx, id: u32) |d| { encode::unmap_buffer(d, id) });
callback!(destroy_buffer(ctx, id: u32) |d| { let b = d.buffer(id)?; if b.mapped || b.context.is_none() { return Err(INVALID); } d.buffers.remove(&id); Ok(()) });
callback!(buffer_info(ctx, id: u32, kind: *mut VABufferType, size: *mut u32, n: *mut u32) |d| { let b = d.buffer(id)?; out(kind, b.kind)?; out(size, b.size)?; out(n, b.count) });
callback!(begin_picture(ctx, id: u32, target: u32) |d| {
    if d.vpp_contexts.contains_key(&id) { return vpp::begin_picture(d, id, target); }
    if d.enc_contexts.contains_key(&id) {
        d.surface(target)?;
        if busy(d, target) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
        return d.enc_contexts.get_mut(&id).unwrap().begin(target);
    }
    d.surface(target)?; d.context(id)?;
    if busy(d, target) || derived(d, target) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    if d.context(id)?.frame.is_none() { retarget(d, id, target)?; }
    let s = d.surface(target)?; let c = d.context(id)?;
    if s.import.is_some() || s.fourcc != c.format.fourcc { return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus); }
    if c.frame.is_some() { return Err(INVALID); }
    if (!c.targets.is_empty() && !c.targets.contains(&target)) || s.width < c.width || s.height < c.height { return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus); }
    if s.owner.is_some_and(|owner| owner != id) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    let worker = c.worker.clone(); let extent = (c.width,c.height);
    d.contexts.get_mut(&id).unwrap().frame = Some(Frame { target, pic: None, iq: None, groups: Vec::new(), data: Vec::new(), events: Vec::new() });
    let s = d.surfaces.get_mut(&target).unwrap();
    // A surface moving to another decoder must not keep its picture alive in the previous one.
    if let Some(previous) = s.worker.replace(worker.clone()).filter(|p| !Arc::ptr_eq(p, &worker)) { let _ = previous.tx.send(Command::Release(target)); }
    s.owner = Some(id); s.extent = extent; s.decode = None; s.copy = None; s.processed = None; s.input = None; s.upload = None; s.cpu_dirty = false; s.output_dirty = true; Ok(())
});
callback!(render_picture(ctx, id: u32, ids: *mut u32, n: i32) |d| {
    if d.vpp_contexts.contains_key(&id) { return vpp::render_picture(d, id, ids, n); }
    if d.enc_contexts.contains_key(&id) { return encode::render_picture(d, id, ids, n); }
    if d.context(id)?.frame.is_none() { return Err(INVALID); }
    let ids = array(ids, count(n)?)?;
    for key in ids { let b = d.buffer(*key)?; if b.context != Some(id) || b.mapped { return Err(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus); } }
    for key in ids {
        let b = d.buffers.get(key).unwrap(); let f = d.contexts.get_mut(&id).unwrap().frame.as_mut().unwrap();
        match b.kind {
            va::VAPictureParameterBufferType => { if f.pic.is_some() || b.count != 1 { return Err(INVALID); } f.pic = Some(b.bytes[..b.size as usize].to_vec()); }
            va::VAIQMatrixBufferType => { if f.iq.is_some() || b.count != 1 { return Err(INVALID); } f.iq = Some(b.bytes[..b.size as usize].to_vec()); }
            va::VASliceParameterBufferType => { let group = b.bytes[..b.size as usize * b.count as usize].chunks_exact(b.size as usize).map(<[u8]>::to_vec).collect(); f.events.push((true,f.groups.len())); f.groups.push(group); }
            va::VASliceDataBufferType => { f.events.push((false,f.data.len())); f.data.push(b.bytes[..b.size as usize * b.count as usize].to_vec()); }
            // The engine reads VP8 probabilities from the frame itself.
            va::VAProbabilityBufferType => {}
            // The engine parses the VC-1 bitplanes from the slice data.
            va::VABitPlaneBufferType => {}
            _ => return Err(VA_STATUS_ERROR_UNSUPPORTED_BUFFERTYPE as VAStatus),
        }
    } Ok(())
});
/// Pairs every slice parameter element with its bytes, gathered into one contiguous data buffer.
/// Every libva slice parameter struct starts with slice_data_size, slice_data_offset, slice_data_flag.
/// `whole_frame`: Chrome submits VP8 frames whole, with the offset past the frame header and the
/// size of the whole frame; a size that only fits counted from the buffer start is read that way.
fn prepare(f: &mut Frame, whole_frame: bool) -> R<backend::Picture> {
    let params = f.pic.take().ok_or(INVALID)?;
    if f.groups.is_empty() || f.data.is_empty() { return Err(INVALID); }
    // Offsets are relative to the associated data buffer. Preserve submission
    // boundaries even across RenderPicture calls and multiple parameter groups.
    let mut association = vec![usize::MAX; f.groups.len()];
    if f.data.len() == 1 { association.fill(0); }
    else if f.events.first().is_some_and(|e| e.0) {
        let mut pending = Vec::new();
        for &(parameter,index) in &f.events {
            if parameter { pending.push(index); }
            else { if pending.is_empty() { return Err(INVALID); } for group in pending.drain(..) { association[group] = index; } }
        }
        if !pending.is_empty() { return Err(INVALID); }
    } else {
        let mut current = None; let mut used = HashSet::new();
        for &(parameter,index) in &f.events {
            if parameter { let data = current.ok_or(INVALID)?; association[index] = data; used.insert(data); }
            else { current = Some(index); }
        }
        if used.len() != f.data.len() { return Err(INVALID); }
    }
    let field = |p: &[u8], i: usize| u32::from_ne_bytes(p[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
    let mut slices = Vec::new(); let mut data = Vec::new();
    for (i, group) in f.groups.drain(..).enumerate() {
        let source = &f.data[association[i]];
        for param in group {
            let (size, offset, flag) = (field(&param, 0), field(&param, 1), field(&param, 2));
            if flag != VA_SLICE_DATA_FLAG_ALL as usize || size == 0 { return Err(INVALID); }
            let mut end = offset.checked_add(size).ok_or(INVALID)?;
            if whole_frame && end > source.len() && size <= source.len() { end = size; }
            let bytes = source.get(offset..end).ok_or(INVALID)?;
            let start = data.len(); data.extend_from_slice(bytes);
            slices.push(backend::Slice { param, data: start..data.len() });
        }
    }
    f.data.clear();
    Ok(backend::Picture { target: f.target, params, iq: f.iq.take(), slices, data })
}
/// Encodes the picture on a surface. A decoded surface (through its exported backing) and a client's
/// imported buffer are read by the GPU in place; any other surface uses the planes the client uploaded.
fn encode_picture(d: &mut Driver, id: u32) -> R {
    let c = d.enc_contexts.get_mut(&id).ok_or(INVALID)?;
    let target = c.target.take().ok_or(INVALID)?;
    let coded = c.coded.ok_or(INVALID)?;
    let (w, h) = d.surface(target)?.extent;
    let fourcc = d.surface(target)?.fourcc;
    let c = d.enc_contexts.get_mut(&id).unwrap();
    // Validate the complete client syntax before a backing copy or encoder submission.
    c.cfg.width = c.cfg.width.min(w as i32);
    c.cfg.height = c.cfg.height.min(h as i32);
    c.prepare(fourcc)?;
    let frame = match d.gpu_view(target)? {
        Some((dma, ready)) => encode::Frame::Dma { key: target, dma, ready },
        None => encode::Frame::Cpu(d.surfaces.get_mut(&target).unwrap().input.take().ok_or(INVALID)?),
    };
    let c = d.enc_contexts.get_mut(&id).unwrap();
    let output = std::mem::take(&mut d.buffers.get_mut(&coded).ok_or(INVALID)?.bytes);
    let (input, output, status) = c.encode(frame, output)?;
    if input.is_some() {
        d.surfaces.get_mut(&target).unwrap().input = input;
    }
    d.buffers.get_mut(&coded).unwrap().bytes = output;
    status
}
// Queues the decode and returns; its outcome is reported by vaSyncSurface.
callback!(end_picture(ctx, id: u32) |d| {
    if d.vpp_contexts.contains_key(&id) { return vpp::end_picture(d, id); }
    if d.enc_contexts.contains_key(&id) {
        return encode_picture(d, id);
    }
    let c = d.contexts.get_mut(&id).ok_or(VA_STATUS_ERROR_INVALID_CONTEXT as VAStatus)?;
    let mut f = c.frame.take().ok_or(INVALID)?;
    let (worker, target, vp8) = (c.worker.clone(), f.target, c.codec == backend::Codec::Vp8);
    let (decode, status) = match prepare(&mut f, vp8) {
        Ok(picture) => (worker.decode(picture), Ok(())),
        Err(e) => (Completion::done(Err(e)), Err(e)),
    };
    let s = d.surfaces.get_mut(&target).ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)?;
    s.decode = Some(decode); s.copy = None;
    status?;
    d.update_output(target)
});
fn busy(d: &Driver, id: u32) -> bool {
    d.contexts.values().any(|c| c.frame.as_ref().is_some_and(|f| f.target == id))
        || d.enc_contexts.values().any(|c| c.target == Some(id))
        || d.vpp_contexts.values().any(|c| c.target == Some(id))
        || d.buffers.values().any(|b| b.derived == Some(id) && (b.mapped || b.writing))
}
fn derived(d: &Driver, id: u32) -> bool {
    d.buffers.values().any(|b| b.derived == Some(id))
}
callback_unlocked!(sync_surface(ctx, id: u32) |m| {
    let pending = { let mut d = lock(m)?; d.surface(id)?; if busy(&d, id) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); } if d.surface(id)?.output.is_some() { vpp::upload_input(&mut d, id)?; } d.surface(id)?.pending() };
    for work in pending { work.wait()?; }
    Ok(())
});
// vaSyncSurface2: `timeout_ns` 0 only queries, u64::MAX waits as long as it takes; work still running when it
// expires gives VA_STATUS_ERROR_TIMEDOUT.
callback_unlocked!(sync_surface2(ctx, id: u32, timeout_ns: u64) |m| {
    let pending = { let mut d = lock(m)?; d.surface(id)?; if busy(&d, id) { return Err(if timeout_ns == 0 { VA_STATUS_ERROR_TIMEDOUT as VAStatus } else { VA_STATUS_ERROR_SURFACE_BUSY as VAStatus }); } if d.surface(id)?.output.is_some() { vpp::upload_input(&mut d, id)?; } d.surface(id)?.pending() };
    let timeout = std::time::Duration::from_nanos(timeout_ns);
    let start = std::time::Instant::now();
    for work in pending {
        let left = timeout.saturating_sub(start.elapsed());
        match if timeout_ns == u64::MAX { Some(work.wait()) } else { work.wait_timeout(left) } {
            Some(result) => result?,
            None => return Err(VA_STATUS_ERROR_TIMEDOUT as VAStatus),
        }
    }
    Ok(())
});
callback!(query_status(ctx, id: u32, status: *mut VASurfaceStatus) |d| {
    let s = d.surface(id)?;
    let rendering = busy(d, id) || s.pending().iter().any(|work| work.poll().is_none());
    out(status, if rendering { VASurfaceRendering } else { VASurfaceReady })
});
callback!(query_surface_error(ctx, id: u32, _status: VAStatus, _info: *mut *mut c_void) |d| { d.surface(id)?; Err(UNIMPL) });
/// `VAImageFormat` of `fourcc`, with the C driver's bits per pixel; RGB with its channel masks
/// (of the little-endian pixel word).
fn image_format(fourcc: u32) -> VAImageFormat {
    let mut format = VAImageFormat {
        fourcc,
        byte_order: VA_LSB_FIRST,
        bits_per_pixel: match fourcc {
            P010 | P012 | P016 | YUV444P => 24,
            Q416 => 48,
            _ => 12,
        },
        ..Default::default()
    };
    if Format::of_fourcc(fourcc).is_some_and(Format::rgb) {
        let alpha = matches!(fourcc, VA_FOURCC_BGRA | VA_FOURCC_ARGB | VA_FOURCC_RGBA);
        let (r, g, b, a) = if RGB_ARGB.contains(&fourcc) { (0xff00, 0xff_0000, 0xff00_0000, 0xff) }
            else if RGB_RGBA.contains(&fourcc) { (0xff, 0xff00, 0xff_0000, 0xff00_0000) }
            else { (0xff_0000, 0xff00, 0xff, 0xff00_0000) };
        format.bits_per_pixel = 32;
        format.depth = if alpha { 32 } else { 24 };
        format.red_mask = r;
        format.green_mask = g;
        format.blue_mask = b;
        format.alpha_mask = if alpha { a } else { 0 };
    }
    format
}
/// Image formats for surfaces: what decode surfaces read back as, encoder inputs upload as, and
/// VideoProc reads and writes.
pub(crate) const IMAGE_FORMATS: [u32; 12] = vpp::FORMATS;
fn new_input(fourcc: u32, w: u32, h: u32) -> encode::Input {
    let format = packed_format(fourcc);
    let (pitch, offsets, size) = format.packed(w, h);
    encode::Input {
        bytes: vec![0; size],
        fourcc,
        pitch: pitch as usize,
        offsets: offsets.map(|v| v as usize),
    }
}
/// The CPU layout of an image of `fourcc` (P016 is laid out like P010).
fn packed_format(fourcc: u32) -> Format {
    Format::of_fourcc(if fourcc == P016 { P010 } else { fourcc }).unwrap_or(Format::NV12)
}
fn input_image(d: &mut Driver, input: &encode::Input, w: u32, h: u32) -> R<VAImage> {
    let mut image = allocate_image(d, w, h, input.fourcc)?;
    let format = packed_format(input.fourcc);
    image.num_planes = format.planes() as u32;
    image.pitches = [input.pitch as u32; 3];
    if !format.chroma_444 {
        image.pitches[2] = 0;
    }
    if format.rgb() {
        image.pitches[1] = 0;
    }
    image.offsets = input.offsets.map(|v| v as u32);
    image.data_size = input.bytes.len() as u32;
    d.images.insert(image.image_id, image);
    Ok(image)
}
fn allocate_image(d: &mut Driver, w: u32, h: u32, fourcc: u32) -> R<VAImage> {
    dimensions(w, h, ENC_MAX_DIM)?;
    let (pitch, offsets, size) = packed_format(fourcc).packed(w, h);
    let id = d.id()?;
    let buffer = d.id()?;
    let format = packed_format(fourcc);
    let image = VAImage {
        image_id: id,
        format: image_format(fourcc),
        buf: buffer,
        width: w as u16,
        height: h as u16,
        data_size: size as u32,
        num_planes: format.planes() as u32,
        pitches: [pitch, if format.planes() > 1 { pitch } else { 0 }, if format.planes() > 2 { pitch } else { 0 }],
        offsets,
        ..Default::default()
    };
    d.buffers.insert(
        buffer,
        Buffer {
            context: None,
            kind: VAImageBufferType,
            size: size as u32,
            count: 1,
            bytes: Vec::new(),
            mapped: false,
            writing: false,
            coded: None,
            derived: None,
        },
    );
    d.images.insert(id, image);
    Ok(image)
}
callback!(query_images(ctx, formats: *mut VAImageFormat, n: *mut i32) |_d| { encode::query_images(formats, n) });
callback!(create_image(ctx, format: *mut VAImageFormat, w: i32, h: i32, image: *mut VAImage) |d| {
    encode::create_image(d, format, w, h, image)
});
callback!(derive_image(ctx, surface: u32, image: *mut VAImage) |d| {
    if image.is_null() { return Err(INVALID); }
    if busy(d, surface) || derived(d, surface) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    let value = encode::derive_input_image(d, surface)?.ok_or(VA_STATUS_ERROR_OPERATION_FAILED as VAStatus)?;
    out(image, value)
});
callback!(destroy_image(ctx, id: u32) |d| {
    let image = d.images.get(&id).ok_or(VA_STATUS_ERROR_INVALID_IMAGE as VAStatus)?; let b = d.buffer(image.buf)?; if b.mapped || b.writing { return Err(INVALID); }
    let image = d.images.remove(&id).unwrap(); d.buffers.remove(&image.buf); Ok(())
});
callback_unlocked!(get_image(ctx, surface: u32, x: i32, y: i32, w: u32, h: u32, id: u32) |m| {
    let (image, (cw, ch), fourcc) = { let d = lock(m)?; let s = d.surface(surface)?; if busy(&d, surface) || derived(&d, surface) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); } (*d.images.get(&id).ok_or(VA_STATUS_ERROR_INVALID_IMAGE as VAStatus)?, s.extent, s.fourcc) };
    if x < 0 || y < 0 || x % 2 != 0 || y % 2 != 0 || w % 2 != 0 || h % 2 != 0 || w == 0 || h == 0 || image.width as u32 != w || image.height as u32 != h || (x as u32).checked_add(w).is_none_or(|v| v > cw) || (y as u32).checked_add(h).is_none_or(|v| v > ch) { return Err(INVALID); }
    // The copy engine converts neither depth nor chroma format: the image is the surface's own format.
    if image.format.fourcc != fourcc && !(fourcc == P010 && image.format.fourcc == P016) && !(fourcc == P012 && image.format.fourcc == P016) { return Err(VA_STATUS_ERROR_INVALID_IMAGE_FORMAT as VAStatus); }
    image_write(&mut *lock(m)?, image.buf, true)?;
    let result = (|| {
        if encode::get_input_image(&mut *lock(m)?, surface, (x as u32, y as u32, w, h), &image)? { return Ok(()); }
        if { let d = lock(m)?; let s = d.surface(surface)?; s.processed.is_some() || s.import.is_some() || s.writable } {
            return vpp::readback(m, surface, nvrm::video::vpp::Rect { x, y, width: w, height: h }, image.buf);
        }
        decoded(m, surface)?.wait()?;
        readback(&mut lock(m)?, surface, backend::Rect { x: x as u32, y: y as u32, w, h }, image.buf)
    })();
    image_write(&mut *lock(m)?, image.buf, false)?;
    result
});
fn surface_attr(kind: VASurfaceAttribType, value: u32, settable: bool) -> VASurfaceAttrib {
    let mut attr: VASurfaceAttrib = Default::default();
    attr.type_ = kind;
    attr.flags = VA_SURFACE_ATTRIB_GETTABLE
        | if settable {
            VA_SURFACE_ATTRIB_SETTABLE
        } else {
            0
        };
    attr.value.type_ = VAGenericValueTypeInteger;
    attr.value.value.i = value as i32;
    attr
}
/// `VASurfaceAttribExternalBufferDescriptor`: a pointer the client sets on creation.
fn external_buffer_attr() -> VASurfaceAttrib {
    let mut attr: VASurfaceAttrib = Default::default();
    attr.type_ = VASurfaceAttribExternalBufferDescriptor;
    attr.flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE;
    attr.value.type_ = VAGenericValueTypePointer;
    attr.value.value.p = ptr::null_mut();
    attr
}
callback!(query_surface_attrs(ctx, config: u32, attrs: *mut VASurfaceAttrib, n: *mut u32) |d| {
    encode::query_surface_attributes(d, config, attrs, n)
});
callback!(export_surface(ctx, id: u32, mem_type: u32, flags: u32, descriptor: *mut c_void) |d| {
    if mem_type != VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 { return Err(VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE as VAStatus); }
    if flags & !(VA_EXPORT_SURFACE_READ_WRITE | VA_EXPORT_SURFACE_SEPARATE_LAYERS | VA_EXPORT_SURFACE_COMPOSED_LAYERS) != 0 || flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS != 0 && flags & VA_EXPORT_SURFACE_SEPARATE_LAYERS != 0 { return Err(VA_STATUS_ERROR_FLAG_NOT_SUPPORTED as VAStatus); }
    if descriptor.is_null() { return Err(INVALID); }
    // An imported surface's picture already is the client's buffer, written or not.
    if let Some(dma) = &d.surface(id)?.import { return out(descriptor.cast(), dma.export(flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS != 0)?); }
    let format = Format::of_fourcc(d.surface(id)?.fourcc).ok_or(INVALID)?;
    let composed = flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS != 0;
    let composed_format = format.composed_format();
    if composed && composed_format.is_none() { return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus); }
    if busy(d, id) || flags & VA_EXPORT_SURFACE_WRITE_ONLY != 0 && derived(d, id) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    // Any export granting reads materializes the CPU picture without taking its authority.
    if flags & VA_EXPORT_SURFACE_READ_ONLY != 0 { vpp::upload_input(d, id)?; }
    d.ensure_output(id, flags == (VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS))?;
    let export = d.surface(id)?.output.as_ref().ok_or(FAILED)?.clone();
    let fds = export.duplicate_fds().map_err(|_| FAILED)?;
    for work in d.surface(id)?.pending() { work.wait()?; }
    if flags & VA_EXPORT_SURFACE_WRITE_ONLY != 0 {
        let s = d.surfaces.get_mut(&id).unwrap();
        s.writable = true;
        s.input = None;
        s.decode = None;
        s.copy = None;
        s.processed = None;
        s.upload = None;
        s.cpu_dirty = false;
        s.output_dirty = false;
    }
    let s = d.surface(id)?;
    let planes = format.planes();
    let mut desc = VADRMPRIMESurfaceDescriptor {
        fourcc: format.descriptor_fourcc(), width: s.extent.0, height: s.extent.1,
        num_objects: fds.len() as u32, num_layers: if composed { 1 } else { planes as u32 },
        ..Default::default()
    };
    let layer_formats = format.layer_formats();
    for (i, &drm_format) in layer_formats.iter().enumerate().take(planes) {
        let (l, p) = if composed { (0, i) } else { (i, 0) };
        let layer = &mut desc.layers[l];
        layer.drm_format = if composed { composed_format.unwrap() } else { drm_format };
        layer.num_planes = if composed { planes as u32 } else { 1 };
        layer.object_index[p] = export.object_index(i) as u32;
        layer.offset[p] = export.offsets[i];
        layer.pitch[p] = export.pitches[i];
    }
    for (i, fd) in fds.into_iter().enumerate() {
        desc.objects[i].fd = fd.into_raw_fd();
        desc.objects[i].size = export.objects[i].size;
        desc.objects[i].drm_format_modifier = export.modifier;
    }
    out(descriptor.cast(), desc)
});
// libva requires the legacy dispatch slots even when a feature is unsupported.
// Keep these typed: incompatible function-pointer casts are undefined behavior.
macro_rules! unsupported {
    ($name:ident($($arg:ident : $ty:ty),* $(,)?)) => {
        unsafe extern "C" fn $name(_ctx: VADriverContextP, $($arg: $ty),*) -> VAStatus { $(let _ = $arg;)* UNIMPL }
    };
}
unsupported!(
    put_surface(
        surface: u32,
        draw: *mut c_void,
        sx: i16,
        sy: i16,
        sw: u16,
        sh: u16,
        dx: i16,
        dy: i16,
        dw: u16,
        dh: u16,
        clips: *mut VARectangle,
        n: u32,
        flags: u32,
    )
);
unsupported!(set_palette(image: u32, palette: *mut u8));
callback!(put_image(ctx, surface: u32, image: u32, sx: i32, sy: i32, sw: u32, sh: u32, dx: i32, dy: i32, dw: u32, dh: u32) |d| {
    encode::put_image(d, surface, image, (sx, sy, sw, sh), (dx, dy, dw, dh))
});
unsupported!(create_subpicture(image: u32, sub: *mut u32));
unsupported!(destroy_subpicture(sub: u32));
unsupported!(set_subpicture_image(sub: u32, image: u32));
unsupported!(set_subpicture_chroma(sub: u32, min: u32, max: u32, mask: u32));
unsupported!(set_subpicture_alpha(sub: u32, alpha: f32));
unsupported!(
    associate_subpicture(
        sub: u32,
        surfaces: *mut u32,
        n: i32,
        sx: i16,
        sy: i16,
        sw: u16,
        sh: u16,
        dx: i16,
        dy: i16,
        dw: u16,
        dh: u16,
        flags: u32,
    )
);
unsupported!(deassociate_subpicture(sub: u32, surfaces: *mut u32, n: i32));
unsupported!(get_display_attributes(attrs: *mut VADisplayAttribute, n: i32));
unsupported!(set_display_attributes(attrs: *mut VADisplayAttribute, n: i32));
unsupported!(
    lock_surface(
        surface: u32,
        fourcc: *mut u32,
        ys: *mut u32,
        us: *mut u32,
        vs: *mut u32,
        yo: *mut u32,
        uo: *mut u32,
        vo: *mut u32,
        name: *mut u32,
        data: *mut *mut c_void,
    )
);
unsupported!(unlock_surface(surface: u32));
unsupported!(get_surface_attributes(config: u32, attrs: *mut VASurfaceAttrib, n: u32));
unsupported!(acquire_buffer(id: u32, info: *mut VABufferInfo));
unsupported!(release_buffer(id: u32));
unsupported!(create_mf(id: *mut u32));
unsupported!(mf_add(mf: u32, context: u32));
unsupported!(mf_release(mf: u32, context: u32));
unsupported!(mf_submit(mf: u32, contexts: *mut u32, n: i32));
unsupported!(
    create_buffer2(
        context: u32,
        kind: VABufferType,
        w: u32,
        h: u32,
        size: *mut u32,
        pitch: *mut u32,
        id: *mut u32,
    )
);
unsupported!(query_processing(config: u32, param: *mut VAProcessingRateParameter, rate: *mut u32));
callback!(sync_buffer(ctx, id: u32, _timeout: u64) |d| { d.buffer(id)?; Ok(()) });
unsupported!(copy_object(dst: *mut VACopyObject, src: *mut VACopyObject, option: VACopyOption));
callback!(query_subpictures(ctx, _formats:*mut VAImageFormat, _flags:*mut u32, n:*mut u32) |_d| { out(n,0) });
callback!(query_display_attributes(ctx, _attrs:*mut VADisplayAttribute, n:*mut i32) |_d| { out(n,0) });
unsafe extern "C" fn map_buffer2(
    ctx: VADriverContextP,
    id: u32,
    data: *mut *mut c_void,
    flags: u32,
) -> VAStatus {
    if flags & !(VA_MAPBUFFER_FLAG_READ | VA_MAPBUFFER_FLAG_WRITE) != 0 {
        return INVALID;
    }
    map_buffer(ctx, id, data)
}

unsafe extern "C" fn terminate(ctx: VADriverContextP) -> VAStatus {
    if ctx.is_null() || (*ctx).pDriverData.is_null() {
        return VA_STATUS_ERROR_INVALID_DISPLAY as VAStatus;
    }
    let data = (*ctx).pDriverData;
    (*ctx).pDriverData = ptr::null_mut();
    INSTANCES.fetch_sub(1, Ordering::SeqCst);
    match catch_unwind(AssertUnwindSafe(|| {
        drop(Box::from_raw(data as *mut Mutex<Driver>))
    })) {
        Ok(()) => 0,
        Err(_) => FAILED,
    }
}

/// PCI address of an NVIDIA DRM device given by its device number. Uses only the sysfs file under
/// /sys/dev/char/<major>:<minor>, which sandboxed GPU processes (Chrome's broker) still permit.
fn pci_of_rdev(rdev: u64) -> Result<[u32; 4], String> {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    let path = format!("/sys/dev/char/{major}:{minor}/device/uevent");
    let uevent = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let value = |key: &str| uevent.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let driver = value("DRIVER").unwrap_or_default();
    if driver != "nvidia" {
        return Err(format!("DRM device {major}:{minor} is driven by {driver:?}, not nvidia"));
    }
    let bdf = value("PCI_SLOT_NAME").ok_or_else(|| format!("{path}: no PCI_SLOT_NAME"))?;
    let fields: Vec<u32> = bdf
        .split([':', '.'])
        .map(|f| u32::from_str_radix(f, 16))
        .collect::<Result<_, _>>()
        .map_err(|_| format!("unexpected PCI address {bdf:?}"))?;
    fields.try_into().map_err(|_| format!("unexpected PCI address {bdf:?}"))
}
/// The GPU to decode on, chosen as the C driver does: the NVIDIA DRM device libva opened for this display,
/// unless `NVD_GPU` names an index; otherwise (a display on another vendor's GPU, or none) the
/// `NVD_GPU`-th (default first) NVIDIA render node in /dev/dri/renderD128.. order.
unsafe fn select_gpu(ctx: VADriverContextP) -> Result<[u32; 4], String> {
    use std::os::{fd::BorrowedFd, unix::fs::MetadataExt};
    let wanted = std::env::var("NVD_GPU").ok().map(|v| v.trim().parse::<i32>().unwrap_or(0));
    let state = (*ctx).drm_state as *const drm_state;
    if wanted.is_none() && !state.is_null() && (*state).fd >= 0 {
        let fd = BorrowedFd::borrow_raw((*state).fd);
        let from_fd = fd
            .try_clone_to_owned()
            .map_err(|e| format!("DRM fd: {e}"))
            .and_then(|fd| std::fs::File::from(fd).metadata().map_err(|e| format!("DRM fd: {e}")))
            .and_then(|m| pci_of_rdev(m.rdev()));
        match from_fd {
            Ok(pci) => return Ok(pci),
            Err(e) => log::log!("display DRM device ignored: {e}"),
        }
    }
    let index = usize::try_from(wanted.unwrap_or(0)).map_err(|_| "NVD_GPU must not be negative".to_string())?;
    let mut nodes = 0;
    for minor in 128..192 {
        let Ok(meta) = std::fs::metadata(format!("/dev/dri/renderD{minor}")) else { continue };
        let Ok(pci) = pci_of_rdev(meta.rdev()) else { continue };
        if nodes == index {
            log::log!("NVIDIA GPU {index} is /dev/dri/renderD{minor}");
            return Ok(pci);
        }
        nodes += 1;
    }
    Err(format!("no NVIDIA GPU {index} found ({nodes} NVIDIA render nodes)"))
}

// Chromium imports encoder input frames with the legacy DRM_PRIME descriptor, which carries no format
// modifier, unless the vendor string names a driver it trusts with DRM_PRIME_2 (media/gpu/vaapi/
// vaapi_wrapper.cc, VendorStringToImplementationType). NVIDIA GBM hands Chromium block-linear NV12, so the
// legacy path cannot be honoured. In a Chromium GPU process the "Chromium fake libva driver" prefix, as in
// the C driver, switches that import to DRM_PRIME_2; Chromium keys nothing else on it.
fn vendor_string() -> &'static std::ffi::CStr {
    // Chromium rewrites its argv into one space-joined string, so search the raw bytes.
    let chromium = std::fs::read("/proc/self/cmdline")
        .is_ok_and(|c| c.windows(18).any(|w| w == b"--type=gpu-process"));
    if chromium {
        c"Chromium fake libva driver compatible: Rust NVIDIA RM NVDEC/NVENC driver"
    } else {
        c"Rust NVIDIA RM NVDEC/NVENC driver"
    }
}

#[no_mangle]
pub unsafe extern "C" fn __vaDriverInit_1_0(ctx: VADriverContextP) -> VAStatus {
    if ctx.is_null() || (*ctx).vtable.is_null() || !(*ctx).pDriverData.is_null() {
        return INVALID;
    }
    let pci = match select_gpu(ctx) {
        Ok(pci) => pci,
        Err(e) => {
            eprintln!("rustnv: {e}");
            return VA_STATUS_ERROR_INVALID_DISPLAY as VAStatus;
        }
    };
    // NVD_MAX_INSTANCES caps the VA displays open in this process at once, as in the C driver.
    let max = std::env::var("NVD_MAX_INSTANCES").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
    let open = INSTANCES.fetch_add(1, Ordering::SeqCst);
    log::log!("now have {} ({max} max) instances", open + 1);
    if max > 0 && open >= max {
        INSTANCES.fetch_sub(1, Ordering::SeqCst);
        return VA_STATUS_ERROR_HW_BUSY as VAStatus;
    }
    log::log!("initialising on PCI {pci:02x?}");
    let status = match catch_unwind(AssertUnwindSafe(|| {
        let mut table: VADriverVTable = zeroed();
        table.vaTerminate = Some(terminate);
        table.vaQueryConfigProfiles = Some(query_profiles);
        table.vaQueryConfigEntrypoints = Some(query_entrypoints);
        table.vaGetConfigAttributes = Some(get_config_attributes);
        table.vaCreateConfig = Some(create_config);
        table.vaDestroyConfig = Some(destroy_config);
        table.vaQueryConfigAttributes = Some(query_config);
        table.vaCreateSurfaces = Some(create_surfaces);
        table.vaCreateSurfaces2 = Some(create_surfaces2);
        table.vaDestroySurfaces = Some(destroy_surfaces);
        table.vaCreateContext = Some(create_context);
        table.vaDestroyContext = Some(destroy_context);
        table.vaCreateBuffer = Some(create_buffer);
        table.vaBufferSetNumElements = Some(set_buffer_elements);
        table.vaMapBuffer = Some(map_buffer);
        table.vaUnmapBuffer = Some(unmap_buffer);
        table.vaDestroyBuffer = Some(destroy_buffer);
        table.vaBufferInfo = Some(buffer_info);
        table.vaBeginPicture = Some(begin_picture);
        table.vaRenderPicture = Some(render_picture);
        table.vaEndPicture = Some(end_picture);
        table.vaSyncSurface = Some(sync_surface);
        table.vaSyncSurface2 = Some(sync_surface2);
        table.vaQuerySurfaceStatus = Some(query_status);
        table.vaQuerySurfaceError = Some(query_surface_error);
        table.vaQueryImageFormats = Some(query_images);
        table.vaCreateImage = Some(create_image);
        table.vaDeriveImage = Some(derive_image);
        table.vaDestroyImage = Some(destroy_image);
        table.vaGetImage = Some(get_image);
        table.vaQuerySurfaceAttributes = Some(query_surface_attrs);
        table.vaExportSurfaceHandle = Some(export_surface);
        table.vaPutSurface = Some(put_surface);
        table.vaSetImagePalette = Some(set_palette);
        table.vaPutImage = Some(put_image);
        table.vaQuerySubpictureFormats = Some(query_subpictures);
        table.vaCreateSubpicture = Some(create_subpicture);
        table.vaDestroySubpicture = Some(destroy_subpicture);
        table.vaSetSubpictureImage = Some(set_subpicture_image);
        table.vaSetSubpictureChromakey = Some(set_subpicture_chroma);
        table.vaSetSubpictureGlobalAlpha = Some(set_subpicture_alpha);
        table.vaAssociateSubpicture = Some(associate_subpicture);
        table.vaDeassociateSubpicture = Some(deassociate_subpicture);
        table.vaQueryDisplayAttributes = Some(query_display_attributes);
        table.vaGetDisplayAttributes = Some(get_display_attributes);
        table.vaSetDisplayAttributes = Some(set_display_attributes);
        table.vaLockSurface = Some(lock_surface);
        table.vaUnlockSurface = Some(unlock_surface);
        table.vaGetSurfaceAttributes = Some(get_surface_attributes);
        table.vaAcquireBufferHandle = Some(acquire_buffer);
        table.vaReleaseBufferHandle = Some(release_buffer);
        table.vaCreateMFContext = Some(create_mf);
        table.vaMFAddContext = Some(mf_add);
        table.vaMFReleaseContext = Some(mf_release);
        table.vaMFSubmit = Some(mf_submit);
        table.vaCreateBuffer2 = Some(create_buffer2);
        table.vaQueryProcessingRate = Some(query_processing);
        table.vaSyncBuffer = Some(sync_buffer);
        table.vaCopy = Some(copy_object);
        table.vaMapBuffer2 = Some(map_buffer2);
        if let Some(vpp_table) = (*ctx).vtable_vpp.as_mut() {
            vpp_table.vaQueryVideoProcFilters = Some(vpp::query_filters);
            vpp_table.vaQueryVideoProcFilterCaps = Some(vpp::query_filter_caps);
            vpp_table.vaQueryVideoProcPipelineCaps = Some(vpp::query_pipeline_caps);
        }
        (*ctx).version_major = VA_MAJOR_VERSION as i32;
        (*ctx).version_minor = VA_MINOR_VERSION as i32;
        (*ctx).max_profiles = (PROFILES.len() + encode::PROFILES.len() + 1) as i32;
        (*ctx).max_entrypoints = 2;
        (*ctx).max_attributes = 64;
        (*ctx).max_image_formats = IMAGE_FORMATS.len() as i32;
        (*ctx).max_subpic_formats = 1;
        (*ctx).max_display_attributes = 1;
        (*ctx).str_vendor = vendor_string().as_ptr();
        (*ctx).pDriverData = Box::into_raw(Box::new(Mutex::new(Driver::new(pci)))).cast();
        (*ctx).vtable.write(table);
    })) {
        Ok(()) => 0,
        Err(_) => FAILED,
    };
    if status != 0 {
        INSTANCES.fetch_sub(1, Ordering::SeqCst);
    }
    status
}
