//! RM sessions behind the VA frontend. Each codec module turns a VA picture's parameter buffers
//! into input for the session's CodecDecoder; this module owns the session, the stable exported
//! surface storage and CPU read-back.
mod av1;
mod h264;
mod hevc;
mod mpeg2;
mod mpeg4;
mod vc1;
mod vp8;
mod vp9;

use crate::Format;
use nvrm::video::{
    self,
    session::{OutputAllocation, OutputAllocator, OutputMapping, Session, SessionInfo, Target},
    SurfaceLayout,
};
use std::{
    collections::HashMap,
    mem::size_of,
    ops::Range,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

/// Pitch granularity of a LINEAR copy-engine target.
const STAGING_PITCH_ALIGN: usize = 4;
/// Allocation granularity of the read-back staging buffer.
const STAGING_SIZE_ALIGN: usize = 65536;
const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6010;

/// Codec family of a VA decoding context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Vp9,
    Av1,
    Mpeg2,
    Mpeg4,
    Vc1,
    Vp8,
}

/// The luma-sample rectangle of a picture that a read-back copies.
#[derive(Clone, Copy)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// One VA picture as submitted: raw parameter buffers, and complete slices (or tiles) whose data
/// ranges index `data`.
pub struct Picture {
    pub target: u32,
    pub params: Vec<u8>,
    pub iq: Option<Vec<u8>>,
    pub slices: Vec<Slice>,
    pub data: Vec<u8>,
}
pub struct Slice {
    pub param: Vec<u8>,
    pub data: Range<usize>,
}

/// Reads a libva parameter struct from a buffer the frontend validated to be exactly its size.
fn read<T: Copy>(bytes: &[u8], what: &str) -> Result<T, String> {
    if bytes.len() != size_of::<T>() {
        return Err(format!("{what}: {} bytes, expected {}", bytes.len(), size_of::<T>()));
    }
    // SAFETY: libva parameter structs are plain integer data; any bit pattern is valid.
    Ok(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) })
}

/// Reads the leading libva parameter struct `T` from a buffer the frontend validated to be one of
/// `sizes` (the plain struct, or an extension struct that starts with it).
fn read_prefix<T: Copy>(bytes: &[u8], sizes: &[usize], what: &str) -> Result<T, String> {
    if !sizes.contains(&bytes.len()) || bytes.len() < size_of::<T>() {
        return Err(format!("{what}: {} bytes, expected one of {sizes:?}", bytes.len()));
    }
    // SAFETY: libva parameter structs are plain integer data; any bit pattern is valid.
    Ok(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) })
}

/// The codec half of a VA decoder: validates a picture and stages its parameters and references
/// for the session's CodecDecoder.
trait Frontend {
    /// Returns the bitstream unit the session submits for this picture.
    fn stage(&mut self, picture: &Picture) -> Result<Vec<u8>, String>;
    /// The client released `target`; forget its reference mapping.
    fn release(&mut self, target: u32);
}

pub struct ExportObject {
    pub fd: OwnedFd,
    pub size: u32,
}

/// Either one shared dma-buf or one dma-buf per plane, fixed on first use.
pub struct Export {
    pub objects: Vec<ExportObject>,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub modifier: u64,
}
impl Export {
    pub fn object_index(&self, plane: usize) -> usize {
        if self.objects.len() == 1 { 0 } else { plane }
    }

    pub fn duplicate_fds(&self) -> std::io::Result<Vec<OwnedFd>> {
        self.objects.iter().map(|o| o.fd.try_clone()).collect()
    }
}

const PLANE_ALIGN: usize = 1 << 16;

/// NVIDIA Vulkan reserves the rounded sum of tiled NV12 plane sizes, then maps
/// each plane separately at 64 KiB granularity. Pick the smallest advertised
/// block height (8 << h rows) for which both mappings fit that reservation.
fn nv12_layout(pitch: u32, height: u32) -> Option<(u32, usize, u64)> {
    let uv_rows = height.div_ceil(2);
    // FFmpeg may export 2160 visible rows from a 2176-row surface. A block
    // of at least 32 rows keeps the same UV offset in both views.
    let first = if height.is_multiple_of(32) { 2 } else { 1 };
    (first..=5u32)
        // The importer can reduce the block height for a short UV plane.
        .take_while(|&h| uv_rows > (4 << h))
        .find_map(|h| {
            let bytes = |rows: u32| pitch as usize * rows.next_multiple_of(8 << h) as usize;
            let (y, uv) = (bytes(height), bytes(uv_rows));
            let offset = y.next_multiple_of(PLANE_ALIGN);
            let size = offset + uv.next_multiple_of(PLANE_ALIGN);
            (size == (y + uv).next_multiple_of(PLANE_ALIGN))
                .then_some((offset as u32, size, BLOCK_LINEAR | u64::from(h)))
        })
}

/// Pitch, plane offsets, allocation size and DRM modifier of one block-linear backing.
fn backing_layout(width: u32, height: u32, format: Format) -> (u32, [u32; 3], usize, u64) {
    let layout = SurfaceLayout::new(width, height, format.bytes_per_sample());
    if format == Format::NV12 {
        // Keep the original layout when independent mappings cannot fit.
        if let Some((offset, size, modifier)) = nv12_layout(layout.pitch, height) {
            return (layout.pitch, [0, offset, 0], size, modifier);
        }
    }
    let plane = layout.chroma_offset as u32;
    let offsets = [0, plane, if format.chroma_444 { 2 * plane } else { 0 }];
    let size = if format.chroma_444 {
        3 * plane as usize
    } else if format.rgb() {
        plane as usize
    } else {
        layout.size
    };
    (layout.pitch, offsets, size.next_multiple_of(PLANE_ALIGN), BLOCK_LINEAR)
}

struct OutputBacking {
    allocations: Vec<(OutputAllocation, u32)>,
    pitch: u32,
    offsets: [u32; 3],
    modifier: u64,
    width: u32,
    height: u32,
    format: Format,
}

/// Stable VA surface storage, including surfaces exported before their first decode.
/// This allocator is thread-confined like the RM device it owns.
pub struct OutputPool {
    allocator: OutputAllocator,
    surfaces: HashMap<u32, OutputBacking>,
}
impl OutputPool {
    pub fn new(pci: [u32; 4]) -> Result<Self, String> {
        let dev = video::VideoDevice::open_on(Some(pci)).map_err(|e| e.to_string())?;
        if !matches!(dev.info.nvdec_class, 0xc4b0 | 0xc7b0 | 0xc9b0) {
            return Err(
                "VA export requires verified Turing/Ampere/Ada block-linear NV12 layout".into(),
            );
        }
        Ok(Self {
            allocator: OutputAllocator::new(&dev).map_err(|e| e.to_string())?,
            surfaces: HashMap::new(),
        })
    }

    pub fn export(&mut self, id: u32, width: u32, height: u32, format: Format, separate: bool) -> Result<Export, String> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err("output dimensions must be within 1..8192".into());
        }
        if let Some(backing) = self.surfaces.get(&id) {
            if (backing.width, backing.height, backing.format) != (width, height, format) {
                return Err("cannot change the dimensions or format of an existing surface backing".into());
            }
        } else {
            let (pitch, offsets, size, modifier) = backing_layout(width, height, format);
            // Keep the tiled pitch and block height. Each independent allocation
            // must cover its entire last tile, including the trailing padding.
            let count = if separate { format.planes() } else { 1 };
            let mut allocations = Vec::with_capacity(count);
            for p in 0..count {
                let end = if p + 1 < count { offsets[p + 1] as usize } else { size };
                let bytes = (end - offsets[p] as usize).next_multiple_of(PLANE_ALIGN);
                let allocation = self.allocator.allocate_zeroed(bytes).map_err(|e| e.to_string())?;
                allocations.push((allocation, bytes as u32));
            }
            let offsets = if separate { [0; 3] } else { offsets };
            self.surfaces.insert(
                id,
                OutputBacking { allocations, pitch, offsets, modifier, width, height, format },
            );
        }
        let backing = &self.surfaces[&id];
        let objects = backing.allocations.iter().map(|(allocation, size)| {
            Ok(ExportObject { fd: allocation.fd.try_clone()?, size: *size })
        }).collect::<std::io::Result<_>>().map_err(|e| e.to_string())?;
        Ok(Export {
            objects,
            pitches: [backing.pitch; 3],
            offsets: backing.offsets,
            modifier: backing.modifier,
        })
    }

    pub fn release(&mut self, id: u32) {
        self.surfaces.remove(&id);
    }
}

pub struct Decoder {
    session: Session,
    front: Box<dyn Frontend>,
    pictures: HashMap<u32, u64>,
    /// Linear CPU-readable copy target and its mapping, created on the first download and reused.
    staging: Option<(OutputAllocation, OutputMapping)>,
    width: u32,
    height: u32,
    format: Format,
}
impl Decoder {
    /// `surfaces` is the number of VA render targets bound to the context (0 when the client binds
    /// none up front). Each target retains at most one decoded picture and one more is being decoded.
    pub fn new(
        codec: Codec,
        pci: [u32; 4],
        width: u32,
        height: u32,
        surfaces: usize,
        format: Format,
    ) -> Result<Self, String> {
        let dev = video::VideoDevice::open_on(Some(pci)).map_err(|e| e.to_string())?;
        // These DRM modifiers describe the verified pre-Blackwell block-linear layout.
        if !matches!(dev.info.nvdec_class, 0xc4b0 | 0xc7b0 | 0xc9b0) {
            return Err(
                "VA export requires verified Turing/Ampere/Ada block-linear layout".into(),
            );
        }
        let class = dev.info.nvdec_class;
        let (front, codec) = match codec {
            Codec::H264 => h264::create(class, width, height)?,
            Codec::Hevc => hevc::create(class, width, height, format)?,
            Codec::Vp9 => vp9::create(class, width, height, format)?,
            Codec::Av1 => av1::create(class, width, height, format)?,
            Codec::Mpeg2 => mpeg2::create(width, height)?,
            Codec::Mpeg4 => mpeg4::create(width, height)?,
            Codec::Vc1 => vc1::create(width, height)?,
            Codec::Vp8 => vp8::create(width, height)?,
        };
        // The session pool holds dpb_size() + 2 surfaces before the extra slots.
        let base = codec.dpb_size() + 2;
        let session = Session::with_codec(
            &dev,
            SessionInfo {
                codec: codec.codec(),
                max_width: width,
                max_height: height,
                bit_depth: format.bit_depth,
                extra_output_slots: if surfaces == 0 {
                    32
                } else {
                    u32::try_from((surfaces + 1).saturating_sub(base))
                        .map_err(|_| "too many surfaces")?
                },
            },
            codec,
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            session,
            front,
            pictures: HashMap::new(),
            staging: None,
            width,
            height,
            format,
        })
    }
    /// Submits one picture into `picture.target`; runs on the worker. The engine status is
    /// confirmed later by [`Decoder::finish`] or by a copy of the picture.
    pub fn decode(&mut self, picture: &Picture) -> Result<(), String> {
        let bits = self.front.stage(picture)?;
        let target = picture.target;
        if let Some(id) = self.pictures.remove(&target) {
            self.session.release(id).map_err(|e| e.to_string())?;
        }
        self.session
            .decode(&bits, u64::from(target), 0)
            .map_err(|e| e.to_string())?;
        let (id, _, _) = self
            .session
            .next_picture()
            .ok_or("RM session produced no picture")?;
        self.pictures.insert(target, id);
        Ok(())
    }
    /// Waits for the decode of `target` and checks its engine status.
    pub fn finish(&mut self, target: u32) -> Result<(), String> {
        let id = *self.pictures.get(&target).ok_or("surface has not been decoded")?;
        self.session.wait_picture(id).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Queues the copy of the decoded pixels into the surface's stable externally shared storage
    /// and returns its fence (None: nothing left to wait for). The copy engine preserves the
    /// block-linear layout; no pixels cross the CPU. The copy first waits for the readers of the
    /// previous content (their fences on the dma-buf). The picture's engine status is not checked
    /// here; see [`Decoder::finish`].
    pub fn copy_into(&mut self, target: u32, output: &Export) -> Result<Option<OwnedFd>, String> {
        let id = *self
            .pictures
            .get(&target)
            .ok_or("surface has not been decoded")?;
        wait_users(output.objects.iter().map(|object| &object.fd))?;
        let mut fds = [-1; 3];
        for (p, fd) in fds.iter_mut().enumerate().take(self.format.planes()) {
            *fd = output.objects[output.object_index(p)].fd.as_raw_fd();
        }
        let target = Target {
            dmabuf_fd: fds,
            offset: output.offsets.map(u64::from),
            pitch: output.pitches,
            modifier: output.modifier,
            format: self.format.target(),
            width: self.width,
            height: self.height,
            acquire_fence_fd: -1,
        };
        self.session.copy_out_deferred(id, &target).map_err(|e| e.to_string())
    }
    /// Copies the `rect` of the picture into `dest`, laid out as [`Format::packed`] for the rect's
    /// size: the luma plane, then the interleaved CbCr plane (4:2:0) or the Cb and Cr planes
    /// (4:4:4). The copy engine writes a persistent CPU-cached system-memory staging buffer, so the
    /// CPU reads it at memory speed; each row goes straight into `dest`.
    pub fn readback(&mut self, target: u32, rect: Rect, dest: &mut [u8]) -> Result<(), String> {
        let id = *self
            .pictures
            .get(&target)
            .ok_or("surface has not been decoded")?;
        let (w, rows) = (self.width as usize, self.height as usize);
        let bps = self.format.bytes_per_sample() as usize;
        let (rx, ry, rw, rh) = (rect.x as usize, rect.y as usize, rect.w as usize, rect.h as usize);
        if rx + rw > w || ry + rh > rows || rx % 2 != 0 || ry % 2 != 0 || rw % 2 != 0 || rh % 2 != 0 {
            return Err("read-back rectangle outside the surface".into());
        }
        let (dpitch, doffsets, dsize) = self.format.packed(rect.w, rect.h);
        let dest = dest.get_mut(..dsize).ok_or("read-back destination is too small")?;
        // LINEAR copy targets need a 4-byte-aligned pitch.
        let pitch = (w * bps).next_multiple_of(STAGING_PITCH_ALIGN);
        let plane = pitch * rows;
        let chroma_rows = self.format.chroma_rows(self.height) as usize;
        let chroma_plane = pitch * chroma_rows;
        let planes = self.format.planes();
        if self.staging.is_none() {
            let size = plane + chroma_plane * (planes - 1);
            let alloc = self
                .session
                .allocate_readback(size.next_multiple_of(STAGING_SIZE_ALIGN))
                .map_err(|e| e.to_string())?;
            let map = alloc.map().map_err(|e| e.to_string())?;
            self.staging = Some((alloc, map));
        }
        let (alloc, map) = self.staging.as_ref().unwrap();
        let fd = alloc.fd.as_raw_fd();
        let t = Target {
            dmabuf_fd: [fd, fd, if planes == 3 { fd } else { -1 }],
            offset: [0, plane as u64, (plane + chroma_plane) as u64],
            pitch: [pitch as u32; 3],
            modifier: 0,
            format: self.format.target(),
            width: self.width,
            height: self.height,
            acquire_fence_fd: -1,
        };
        self.session
            .copy_out_wait(id, &t)
            .map_err(|e| e.to_string())?;
        let src = map.bytes().map_err(|e| e.to_string())?;
        let row_bytes = rw * bps;
        // (staging plane start, destination plane start, rows, first source row)
        let spans = [
            (0, doffsets[0] as usize, rh, ry),
            (plane, doffsets[1] as usize, self.format.chroma_rows(rect.h) as usize, if self.format.chroma_444 { ry } else { ry / 2 }),
            (plane + chroma_plane, doffsets[2] as usize, rh, ry),
        ];
        for &(start, base, count, first) in &spans[..planes] {
            for row in 0..count {
                let from = start + (first + row) * pitch + rx * bps;
                let to = base + row * dpitch as usize;
                dest[to..to + row_bytes].copy_from_slice(&src[from..from + row_bytes]);
            }
        }
        Ok(())
    }
    pub fn release_surface(&mut self, target: u32) {
        if let Some(id) = self.pictures.remove(&target) {
            let _ = self.session.release(id);
        }
        self.front.release(target);
    }
}

extern "C" {
    #[link_name = "ioctl"]
    fn libc_ioctl(fd: i32, request: u64, ...) -> i32;
}
/// `struct dma_buf_export_sync_file` (linux/dma-buf.h).
#[repr(C)]
struct DmaBufSyncFile {
    flags: u32,
    fd: i32,
}
const DMA_BUF_SYNC_READ: u32 = 1;
const DMA_BUF_SYNC_WRITE: u32 = 2;
/// _IOWR('b', 2, struct dma_buf_export_sync_file)
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: u64 = 0xc008_6202;

/// The implicit fences a user of `buf` with `access` (DMA_BUF_SYNC_READ / _WRITE) has to wait
/// for, or None when there are none.
fn dmabuf_sync_file(buf: &OwnedFd, access: u32) -> Result<Option<OwnedFd>, String> {
    let mut arg = DmaBufSyncFile { flags: access, fd: -1 };
    // SAFETY: valid dma-buf fd and argument struct of the ioctl's layout.
    if unsafe { libc_ioctl(buf.as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) } != 0 {
        return Err(format!("DMA_BUF_IOCTL_EXPORT_SYNC_FILE: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: the kernel returned a new sync_file fd that we now own.
    Ok((arg.fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(arg.fd) }))
}
pub fn wait_writers<'a>(buffers: impl IntoIterator<Item = &'a OwnedFd>) -> Result<(), String> {
    wait_objects(buffers, DMA_BUF_SYNC_READ)
}
pub fn wait_users<'a>(buffers: impl IntoIterator<Item = &'a OwnedFd>) -> Result<(), String> {
    wait_objects(buffers, DMA_BUF_SYNC_WRITE)
}

// A multi-object surface has one wait budget, not one per plane.
fn wait_objects<'a>(buffers: impl IntoIterator<Item = &'a OwnedFd>, access: u32) -> Result<(), String> {
    let deadline = fence_deadline();
    for buf in buffers {
        if let Some(fence) = dmabuf_sync_file(buf, access)? {
            wait_until(&fence, deadline)?;
        }
    }
    Ok(())
}

extern "C" {
    #[link_name = "poll"]
    fn libc_poll(fds: *mut PollFd, n: u64, timeout_ms: i32) -> i32;
}
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

/// Waits until the sync_file `fence` signals, at most 5 s.
pub fn wait_fence(fence: &OwnedFd) -> Result<(), String> {
    wait_until(fence, fence_deadline())
}

fn fence_deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(5)
}

fn wait_until(fence: &OwnedFd, deadline: std::time::Instant) -> Result<(), String> {
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let mut p = PollFd { fd: fence.as_raw_fd(), events: 1, revents: 0 }; // POLLIN
        // SAFETY: one valid pollfd.
        match unsafe { libc_poll(&mut p, 1, left.as_millis() as i32) } {
            1 if p.revents == 1 => return Ok(()),
            1 => return Err(format!("fence poll failed: {:#x}", p.revents)),
            0 => return Err("copy fence timed out".into()),
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
            _ => return Err(format!("poll on copy fence: {}", std::io::Error::last_os_error())),
        }
    }
}

#[test]
fn nv12_plane_mappings_fit_visible_image() {
    for (width, height, visible, h) in [
        (1920, 1080, 1080u32, 1u32), (3840, 2160, 2160, 1), (3840, 2176, 2160, 2),
        (1280, 720, 720, 3), (2560, 1440, 1440, 3), (2560, 1600, 1600, 4), (1366, 768, 768, 5),
    ] {
        let (pitch, offsets, size, modifier) = backing_layout(width, height, Format::NV12);
        assert_eq!(modifier, BLOCK_LINEAR | u64::from(h), "{width}x{height}");
        let bytes = |rows: u32| pitch as usize * rows.next_multiple_of(8 << h) as usize;
        let (y, uv) = (bytes(visible), bytes(visible.div_ceil(2)));
        assert_eq!(offsets[1] as usize, y.next_multiple_of(PLANE_ALIGN));
        assert_eq!(size, offsets[1] as usize + uv.next_multiple_of(PLANE_ALIGN));
        assert_eq!(size, (y + uv).next_multiple_of(PLANE_ALIGN));
    }
}

#[test]
fn small_nv12_keeps_the_original_layout_when_no_blocks_fit() {
    assert_eq!(backing_layout(2, 2, Format::NV12), (64, [0, 4096, 0], 65536, BLOCK_LINEAR));
}
