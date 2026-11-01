//! External DRM PRIME buffers as VA surfaces. `Dma` is the validated, immutable description of a
//! dma-buf-backed picture (a client's buffer, or a decode surface's exported backing); the encoder
//! thread ingests it on the copy engine without touching the pixels on the CPU.
use crate::{va::*, FAILED, INVALID, NV12, P010, Q416, R, YUV444P};
use nvrm::video::{enc::ingest, vpp};
use std::{
    os::{fd::{AsRawFd, BorrowedFd, OwnedFd}, unix::fs::MetadataExt},
};

/// DRM RGB formats name the little-endian pixel word; VA formats name bytes in memory.
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AB24: u32 = u32::from_le_bytes(*b"AB24");
const XB24: u32 = u32::from_le_bytes(*b"XB24");
const BA24: u32 = u32::from_le_bytes(*b"BA24");
const BX24: u32 = u32::from_le_bytes(*b"BX24");
const P012: u32 = VA_FOURCC_P012;
const P016: u32 = VA_FOURCC_P016;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const UNSUPPORTED_MEMORY: VAStatus = VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE as VAStatus;
const ALLOCATION: VAStatus = VA_STATUS_ERROR_ALLOCATION_FAILED as VAStatus;

/// Samples of a picture the encoder can ingest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 8-bit 4:2:0, interleaved CbCr.
    Nv12,
    /// 16-bit containers holding 10..16 significant bits in the high bits, interleaved CbCr.
    P01x,
    /// 8-bit 4:4:4, three planes (444P).
    Yuv444,
    /// 16-bit 4:4:4 with the samples in the high bits, three planes (Q416).
    Q416,
    /// 8-bit B, G, R, A in memory order.
    Bgra,
    /// 8-bit R, G, B, A/X in memory order.
    Rgba,
    /// 8-bit A/X, R, G, B in memory order.
    Argb,
}
impl Kind {
    pub fn of(fourcc: u32) -> Option<Self> {
        match fourcc {
            NV12 => Some(Kind::Nv12),
            P010 | P012 | P016 => Some(Kind::P01x),
            YUV444P => Some(Kind::Yuv444),
            Q416 => Some(Kind::Q416),
            VA_FOURCC_BGRA | VA_FOURCC_BGRX | AR24 | XR24 => Some(Kind::Bgra),
            VA_FOURCC_RGBA | VA_FOURCC_RGBX | AB24 | XB24 => Some(Kind::Rgba),
            VA_FOURCC_ARGB | VA_FOURCC_XRGB | BA24 | BX24 => Some(Kind::Argb),
            _ => None,
        }
    }
    fn planes(self) -> usize {
        match self {
            Kind::Bgra | Kind::Rgba | Kind::Argb => 1,
            Kind::Nv12 | Kind::P01x => 2,
            Kind::Yuv444 | Kind::Q416 => 3,
        }
    }
    fn bytes_per_sample(self) -> u32 {
        match self {
            Kind::Nv12 | Kind::Yuv444 => 1,
            Kind::P01x | Kind::Q416 => 2,
            Kind::Bgra | Kind::Rgba | Kind::Argb => 4,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub object: usize,
    pub offset: u32,
    pub pitch: u32,
}

pub struct Dma {
    pub fourcc: u32,
    pub kind: Kind,
    pub width: u32,
    pub height: u32,
    objects: Vec<OwnedFd>,
    sizes: Vec<u32>,
    modifiers: Vec<u64>,
    /// Luma and CbCr for 4:2:0, luma, Cb and Cr for 4:4:4, one plane for packed RGB.
    planes: Vec<Plane>,
}

fn duplicate(fd: i32) -> R<OwnedFd> {
    if fd < 0 {
        return Err(INVALID);
    }
    // SAFETY: the client lends a descriptor valid for the duration of the call.
    unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .map_err(|_| INVALID)
}

fn rgb_drm(fourcc: u32) -> Option<u32> {
    Some(match fourcc {
        VA_FOURCC_BGRA | AR24 => AR24,
        VA_FOURCC_BGRX | XR24 => XR24,
        VA_FOURCC_RGBA | AB24 => AB24,
        VA_FOURCC_RGBX | XB24 => XB24,
        VA_FOURCC_ARGB | BA24 => BA24,
        VA_FOURCC_XRGB | BX24 => BX24,
        _ => return None,
    })
}

fn dma_buf_size(fd: &OwnedFd) -> R<u32> {
    // SAFETY: lseek on a live descriptor; dma-bufs implement SEEK_END as their size.
    let size = unsafe { libc_lseek(fd.as_raw_fd(), 0, 2) };
    u32::try_from(size).ok().filter(|s| *s > 0).ok_or(INVALID)
}
extern "C" {
    #[link_name = "lseek"]
    fn libc_lseek(fd: i32, offset: i64, whence: i32) -> i64;
}

impl Dma {
    fn new(
        fourcc: u32,
        width: u32,
        height: u32,
        objects: Vec<OwnedFd>,
        modifiers: Vec<u64>,
        mut planes: Vec<Plane>,
        bounds: Option<&[u32]>,
    ) -> R<Self> {
        let kind = Kind::of(fourcc).ok_or_else(|| {
            eprintln!("rustnv: unsupported external fourcc {fourcc:#x}");
            UNSUPPORTED_MEMORY
        })?;
        let wanted = kind.planes();
        if planes.len() != wanted || objects.is_empty() || modifiers.len() != objects.len() || planes.iter().any(|p| p.object >= objects.len()) {
            return Err(INVALID);
        }
        let mut unique = Vec::new();
        let mut identities = Vec::new();
        let mut sizes: Vec<u32> = Vec::new();
        let mut mods = Vec::new();
        let mut indices = Vec::with_capacity(objects.len());
        for (i, fd) in objects.into_iter().enumerate() {
            let actual = dma_buf_size(&fd)?;
            let size = bounds.map_or(actual, |bounds| bounds[i]);
            if size == 0 || size > actual { return Err(INVALID); }
            let file = std::fs::File::from(fd);
            let stat = file.metadata().map_err(|_| INVALID)?;
            let identity = (stat.dev(), stat.ino());
            if let Some(index) = identities.iter().position(|id| *id == identity) {
                if mods[index] != modifiers[i] { return Err(INVALID); }
                sizes[index] = sizes[index].min(size);
                indices.push(index);
            } else {
                indices.push(unique.len());
                identities.push(identity);
                unique.push(OwnedFd::from(file));
                sizes.push(size);
                mods.push(modifiers[i]);
            }
        }
        for plane in &mut planes { plane.object = indices[plane.object]; }
        let dma = Self { fourcc, kind, width, height, objects: unique, sizes, modifiers: mods, planes };
        dma.validate()?;
        Ok(dma)
    }
    /// `VADRMPRIMESurfaceDescriptor`: layers are flattened into one plane list, so a client may
    /// describe NV12 as one two-plane layer or as separate R8 and GR88 layers.
    pub unsafe fn from_prime2(desc: &VADRMPRIMESurfaceDescriptor) -> R<Self> {
        let objects = desc.num_objects as usize;
        if objects == 0 || objects > desc.objects.len() || desc.num_layers == 0 || desc.num_layers as usize > desc.layers.len() {
            return Err(INVALID);
        }
        let fds = desc.objects[..objects].iter().map(|o| duplicate(o.fd)).collect::<R<Vec<_>>>()?;
        let modifiers = desc.objects[..objects].iter().map(|o| o.drm_format_modifier).collect();
        let mut planes = Vec::new();
        for layer in &desc.layers[..desc.num_layers as usize] {
            if layer.num_planes == 0 || layer.num_planes as usize > layer.object_index.len() { return Err(INVALID); }
            for p in 0..(layer.num_planes as usize).min(layer.object_index.len()) {
                planes.push(Plane { object: layer.object_index[p] as usize, offset: layer.offset[p], pitch: layer.pitch[p] });
            }
        }
        let sizes: Vec<_> = desc.objects[..objects].iter().map(|o| o.size).collect();
        Self::new(desc.fourcc, desc.width, desc.height, fds, modifiers, planes, Some(&sizes))
    }
    /// Legacy `VASurfaceAttribExternalBuffers` carry no modifier: only buffers the client vouches for
    /// as linear (`NVD_DRM_PRIME_ASSUME_LINEAR`, as in the C driver) are imported.
    pub unsafe fn from_prime(ext: &VASurfaceAttribExternalBuffers, assume_linear: bool) -> R<Self> {
        if !assume_linear {
            eprintln!(
                "rustnv: DRM_PRIME import needs DRM_PRIME_2 to carry modifiers; set NVD_DRM_PRIME_ASSUME_LINEAR=1 for linear callers"
            );
            return Err(UNSUPPORTED_MEMORY);
        }
        let buffers = ext.num_buffers as usize;
        if ext.buffers.is_null() || buffers == 0 || buffers > 4 || ext.num_planes == 0 || ext.num_planes > 4 {
            return Err(INVALID);
        }
        let fds = std::slice::from_raw_parts(ext.buffers, buffers)
            .iter()
            .map(|fd| duplicate(*fd as i32))
            .collect::<R<Vec<_>>>()?;
        let planes = (0..ext.num_planes as usize)
            .map(|p| Plane {
                object: if buffers == 1 { 0 } else { p.min(buffers - 1) },
                offset: ext.offsets[p],
                pitch: ext.pitches[p],
            })
            .collect();
        let modifiers = vec![DRM_FORMAT_MOD_LINEAR; buffers];
        Self::new(ext.pixel_format, ext.width, ext.height, fds, modifiers, planes, None)
    }
    /// A decode surface's exported backing: one dma-buf holding luma then the chroma planes at
    /// `offsets[1]` (CbCr) for 4:2:0, or `offsets[1]` (Cb) and `offsets[2]` (Cr) for 4:4:4.
    #[allow(clippy::too_many_arguments)]
    pub fn from_backing(fourcc: u32, fd: &OwnedFd, size: u32, modifier: u64, pitch: u32, offsets: [u32; 3], width: u32, height: u32) -> R<Self> {
        let kind = Kind::of(fourcc).ok_or(INVALID)?;
        let planes = offsets[..kind.planes()].iter().map(|&offset| Plane { object: 0, offset, pitch }).collect();
        let objects = vec![fd.try_clone().map_err(|_| FAILED)?];
        let dma = Self { fourcc, kind, width, height, objects, sizes: vec![size], modifiers: vec![modifier], planes };
        dma.validate()?;
        Ok(dma)
    }
    fn layout(&self) -> R<ingest::Layout> {
        let first = ingest::layout_from_modifier(self.modifiers[self.planes[0].object]);
        let layout = first.ok_or_else(|| {
            eprintln!("rustnv: unsupported dma-buf modifier {:#x}", self.modifiers[self.planes[0].object]);
            ALLOCATION
        })?;
        for plane in &self.planes[..self.kind.planes()] {
            if ingest::layout_from_modifier(self.modifiers[plane.object]) != Some(layout) {
                return Err(ALLOCATION);
            }
        }
        Ok(layout)
    }
    fn validate(&self) -> R {
        if self.width == 0 || self.height == 0 { return Err(INVALID); }
        let layout = self.layout()?;
        let line = self.width.checked_mul(self.kind.bytes_per_sample()).ok_or(INVALID)?;
        for (i, plane) in self.planes.iter().enumerate() {
            let line = if i > 0 && matches!(self.kind, Kind::Nv12 | Kind::P01x) { self.width.div_ceil(2).checked_mul(2).and_then(|w| w.checked_mul(self.kind.bytes_per_sample())).ok_or(INVALID)? } else { line };
            let rows = if i == 0 || matches!(self.kind, Kind::Yuv444 | Kind::Q416) { self.height } else { self.height.div_ceil(2) };
            let description = ingest::Plane { fd: self.objects[plane.object].as_raw_fd(), offset: u64::from(plane.offset), pitch: plane.pitch };
            crate::gpu(ingest::check_plane(layout, &description, line, rows, u64::from(self.sizes[plane.object])).map_err(|e| e.to_string()))?;
        }
        Ok(())
    }
    /// The description the RM ingests; borrows the validated buffer's descriptors.
    pub fn source(&self) -> R<ingest::Source> {
        let layout = self.layout()?;
        let plane = |i: usize| {
            let p = self.planes[i.min(self.planes.len() - 1)];
            ingest::Plane { fd: self.objects[p.object].as_raw_fd(), offset: u64::from(p.offset), pitch: p.pitch }
        };
        Ok(ingest::Source {
            planes: [plane(0), plane(1), plane(2)],
            layout,
            bytes_per_sample: self.kind.bytes_per_sample(),
            chroma444: matches!(self.kind, Kind::Yuv444 | Kind::Q416),
        })
    }
    /// Waits for the implicit write fences on every object: a client that rendered into the buffer
    /// (EGL on an exported surface) may hand it over with the rendering still in flight.
    pub fn wait_writers(&self) -> R {
        self.wait_fences(crate::backend::wait_writers)
    }
    /// Waits for every implicit fence (readers and writers) before the driver writes the buffer.
    pub fn wait_users(&self) -> R {
        self.wait_fences(crate::backend::wait_users)
    }
    fn wait_fences(&self, wait: fn(&OwnedFd) -> Result<(), String>) -> R {
        for object in &self.objects {
            wait(object).map_err(|e| {
                eprintln!("rustnv: {e}");
                FAILED
            })?;
        }
        Ok(())
    }
    /// The VideoProc view of this buffer's samples.
    pub fn pixels(&self) -> vpp::Pixels {
        match self.kind {
            Kind::Nv12 => vpp::Pixels::Yuv420 { bits: 8 },
            Kind::P01x => vpp::Pixels::Yuv420 { bits: match self.fourcc { P010 => 10, P012 => 12, _ => 16 } },
            Kind::Yuv444 => vpp::Pixels::Yuv444 { bits: 8 },
            Kind::Q416 => vpp::Pixels::Yuv444 { bits: 10 },
            Kind::Bgra => vpp::Pixels::Rgb(vpp::RgbOrder::Bgra),
            Kind::Rgba => vpp::Pixels::Rgb(vpp::RgbOrder::Rgba),
            Kind::Argb => vpp::Pixels::Rgb(vpp::RgbOrder::Argb),
        }
    }
    /// The VideoProc picture of this buffer, named `key` in the import cache; borrows the descriptors.
    pub fn picture(&self, key: u64) -> R<vpp::Picture<'_>> {
        let source = self.source()?;
        Ok(vpp::Picture {
            pixels: self.pixels(),
            width: self.width,
            height: self.height,
            memory: vpp::Memory::Dma { key, planes: source.planes, layout: source.layout },
        })
    }
    /// Duplicated objects and per-plane geometry for `vaExportSurfaceHandle`.
    pub fn export(&self, composed: bool) -> R<VADRMPRIMESurfaceDescriptor> {
        let planes = self.kind.planes();
        let composed_format = match self.kind {
            Kind::Bgra | Kind::Rgba | Kind::Argb => Some(rgb_drm(self.fourcc).ok_or(INVALID)?),
            Kind::Yuv444 => Some(u32::from_le_bytes(*b"YU24")),
            Kind::Q416 => None,
            Kind::Nv12 | Kind::P01x => Some(self.fourcc),
        };
        let layers = if composed || planes == 1 { 1 } else { planes };
        let layer_format = if layers == 1 {
            composed_format.ok_or(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus)?
        } else {
            0
        };
        let mut desc = VADRMPRIMESurfaceDescriptor { fourcc: self.fourcc, width: self.width, height: self.height, num_objects: self.objects.len() as u32, ..Default::default() };
        let copies = self.objects.iter().map(|fd| fd.try_clone().map_err(|_| FAILED)).collect::<R<Vec<_>>>()?;
        for (i, copy) in copies.into_iter().enumerate() {
            desc.objects[i].fd = std::os::fd::IntoRawFd::into_raw_fd(copy);
            desc.objects[i].size = self.sizes[i];
            desc.objects[i].drm_format_modifier = self.modifiers[i];
        }
        let drm = |p: usize| match (self.kind, p) {
            (Kind::Nv12 | Kind::Yuv444, 0) | (Kind::Yuv444, _) => u32::from_le_bytes(*b"R8  "),
            (Kind::Nv12, _) => crate::chroma_layer_format(1),
            (Kind::P01x | Kind::Q416, 0) | (Kind::Q416, _) => u32::from_le_bytes(*b"R16 "),
            (Kind::P01x, _) => crate::chroma_layer_format(2),
            (Kind::Bgra | Kind::Rgba | Kind::Argb, _) => layer_format,
        };
        desc.num_layers = layers as u32;
        for (l, layer) in desc.layers[..layers].iter_mut().enumerate() {
            let covered = if layers == 1 { planes } else { 1 };
            layer.drm_format = if layers == 1 { layer_format } else { drm(l) };
            layer.num_planes = covered as u32;
            for k in 0..covered {
                let p = self.planes[if layers == 1 { k } else { l }];
                layer.object_index[k] = p.object as u32;
                layer.offset[k] = p.offset;
                layer.pitch[k] = p.pitch;
            }
        }
        Ok(desc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(Kind::of(NV12), Some(Kind::Nv12));
        assert_eq!(Kind::of(P010), Some(Kind::P01x));
        assert_eq!(Kind::of(VA_FOURCC_P016), Some(Kind::P01x));
        assert_eq!(Kind::of(AR24), Some(Kind::Bgra));
        assert_eq!(Kind::of(VA_FOURCC_ARGB), Some(Kind::Argb));
        assert_eq!(Kind::of(u32::from_le_bytes(*b"444P")), Some(Kind::Yuv444));
        assert_eq!(Kind::of(u32::from_le_bytes(*b"Q416")), Some(Kind::Q416));
        assert_eq!(Kind::of(u32::from_le_bytes(*b"YUY2")), None);
    }

    fn allocation(size: u64) -> OwnedFd {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("rustnv-dma-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file.set_len(size).unwrap();
        file.into()
    }

    #[test]
    fn distinct_object_identity_and_export_lifetime() {
        use std::os::fd::FromRawFd;
        let fd = allocation(64);
        let duplicate = fd.try_clone().unwrap();
        let dma = Dma::new(NV12, 8, 4, vec![fd, duplicate], vec![0, 0], vec![Plane { object: 0, offset: 0, pitch: 8 }, Plane { object: 1, offset: 32, pitch: 8 }], None).unwrap();
        assert_eq!(dma.objects.len(), 1);
        for composed in [false, true] {
            let desc = dma.export(composed).unwrap();
            assert_eq!(desc.num_objects, 1);
            let uv = if composed { &desc.layers[0] } else { &desc.layers[1] };
            let p = usize::from(composed);
            assert_eq!((uv.object_index[p], uv.offset[p], uv.pitch[p]), (0, 32, 8));
            // The caller owns each returned descriptor independently of the surface's object.
            let exported = unsafe { OwnedFd::from_raw_fd(desc.objects[0].fd) };
            assert_eq!(std::fs::File::from(exported).metadata().unwrap().len(), 64);
        }
        let desc = dma.export(true).unwrap();
        drop(dma);
        let exported = unsafe { OwnedFd::from_raw_fd(desc.objects[0].fd) };
        assert_eq!(std::fs::File::from(exported).metadata().unwrap().len(), 64);
    }

    #[test]
    fn actual_and_declared_extent_are_both_enforced() {
        let planes = || vec![Plane { object: 0, offset: 0, pitch: 8 }, Plane { object: 0, offset: 32, pitch: 8 }];
        assert!(Dma::new(NV12, 8, 4, vec![allocation(47)], vec![0], planes(), None).is_err());
        assert!(Dma::new(NV12, 8, 4, vec![allocation(64)], vec![0], planes(), Some(&[47])).is_err());
        assert!(Dma::new(NV12, 8, 4, vec![allocation(64)], vec![0], planes(), Some(&[65])).is_err());
        assert!(Dma::new(NV12, 9, 4, vec![allocation(64)], vec![0], planes(), None).is_err());
        assert!(Dma::new(NV12, 8, 0, vec![allocation(64)], vec![0], planes(), None).is_err());
    }
}
