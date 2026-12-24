//! VA-API encoding parameters and a thread-confined native RM session.
#![allow(non_upper_case_globals)] // Match libva's public ABI constant spelling.
use crate::{
    Completion, Driver, ENC_MAX_DIM, FAILED, IMAGE_FORMATS, INVALID, MAX_DIM, NV12, P010, P012, P016, Q416, R, UNIMPL, YUV444P, array, count, dimensions, external_buffer_attr, gpu, image_format, import::{Dma, Kind}, input_image, new_input, out, profile_rt, surface_attr, va::*,
};
use nvrm::video::enc::{EncConfig, Encoder, ENC_AV1, ENC_H264, ENC_HEVC};
use nvrm::video::enc::packed::PackedPicture;
use std::{mem::size_of, sync::{mpsc, Arc}, thread};

pub const PROFILES: &[VAProfile] = &[
    VAProfileH264ConstrainedBaseline,
    VAProfileH264Main,
    VAProfileH264High,
    VAProfileHEVCMain,
    VAProfileHEVCMain10,
    VAProfileHEVCMain444,
    VAProfileHEVCMain444_10,
    VAProfileAV1Profile0,
];
pub fn rt(p: VAProfile) -> u32 {
    match p {
        VAProfileH264High => VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV444,
        VAProfileHEVCMain10 => VA_RT_FORMAT_YUV420_10,
        VAProfileHEVCMain444 => VA_RT_FORMAT_YUV444,
        VAProfileHEVCMain444_10 => VA_RT_FORMAT_YUV444_10,
        VAProfileAV1Profile0 => VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_YUV420_10,
        _ => VA_RT_FORMAT_YUV420,
    }
}
pub fn attribute(p: VAProfile, t: VAConfigAttribType) -> u32 {
    match t {
        VAConfigAttribRTFormat => rt(p),
        VAConfigAttribRateControl => VA_RC_CQP | VA_RC_CBR | VA_RC_VBR,
        VAConfigAttribEncPackedHeaders => {
            if p == VAProfileAV1Profile0 {
                VA_ENC_PACKED_HEADER_SEQUENCE
            } else {
                VA_ENC_PACKED_HEADER_SEQUENCE
                    | VA_ENC_PACKED_HEADER_PICTURE
                    | VA_ENC_PACKED_HEADER_MISC
                    | VA_ENC_PACKED_HEADER_RAW_DATA
            }
        }
        VAConfigAttribEncMaxRefFrames
        | VAConfigAttribEncMaxSlices
        | VAConfigAttribPredictionDirection => 1,
        VAConfigAttribMaxPictureWidth | VAConfigAttribMaxPictureHeight => ENC_MAX_DIM,
        VAConfigAttribEncAV1 if p == VAProfileAV1Profile0 => 0,
        VAConfigAttribEncAV1Ext1 if p == VAProfileAV1Profile0 => {
            let mut v = VAConfigAttribValEncAV1Ext1::default();
            unsafe {
                v.bits.set_min_segid_block_size_accepted(32);
                v.value
            }
        }
        VAConfigAttribEncAV1Ext2 if p == VAProfileAV1Profile0 => {
            let mut v = VAConfigAttribValEncAV1Ext2::default();
            unsafe {
                v.bits.set_obu_size_bytes_minus1(3);
                v.bits.set_tx_mode_support(4);
                v.bits.set_max_tile_num_minus1(63);
                v.value
            }
        }
        VAConfigAttribEncHEVCFeatures
            if matches!(
                p,
                VAProfileHEVCMain
                    | VAProfileHEVCMain10
                    | VAProfileHEVCMain444
                    | VAProfileHEVCMain444_10
            ) =>
        {
            let mut v = VAConfigAttribValEncHEVCFeatures::default();
            unsafe {
                v.bits.set_amp(1);
                v.bits.set_sao(1);
                v.bits.set_strong_intra_smoothing(1);
                v.bits.set_constrained_intra_pred(1);
                v.bits.set_transform_skip(u32::from(matches!(p, VAProfileHEVCMain | VAProfileHEVCMain444)));
                v.bits.set_cu_qp_delta(1);
                v.bits.set_deblocking_filter_disable(1);
                v.value
            }
        }
        VAConfigAttribEncHEVCBlockSizes
            if matches!(
                p,
                VAProfileHEVCMain
                    | VAProfileHEVCMain10
                    | VAProfileHEVCMain444
                    | VAProfileHEVCMain444_10
            ) =>
        {
            let mut v = VAConfigAttribValEncHEVCBlockSizes::default();
            unsafe {
                v.bits.set_log2_max_coding_tree_block_size_minus3(2);
                v.bits.set_log2_min_coding_tree_block_size_minus3(2);
                // VA sessions use the native FAST partition templates (minimum CU 16).
                v.bits.set_log2_min_luma_coding_block_size_minus3(1);
                v.bits.set_log2_max_luma_transform_block_size_minus2(3);
                v.bits.set_max_max_transform_hierarchy_depth_inter(3);
                v.bits.set_max_max_transform_hierarchy_depth_intra(3);
                v.value
            }
        }
        _ => VA_ATTRIB_NOT_SUPPORTED,
    }
}
fn record<T>(b: &[u8]) -> R<T> {
    if b.len() < size_of::<T>() {
        Err(INVALID)
    } else {
        Ok(unsafe { b.as_ptr().cast::<T>().read_unaligned() })
    }
}
#[derive(Clone)]
pub struct Input {
    pub bytes: Vec<u8>,
    pub fourcc: u32,
    pub pitch: usize,
    pub offsets: [usize; 3],
}
/// What the encoder reads for one picture: CPU-uploaded planes, or a dma-buf (a decode surface's
/// exported backing or a client's imported buffer) that the copy engine ingests, once the work that
/// produces it completed.
pub enum Frame {
    Cpu(Input),
    Dma { key: u32, dma: Arc<Dma>, ready: Vec<Arc<Completion>> },
}
enum Message {
    Encode(Request),
    /// A surface was destroyed: drop its cached import.
    Forget(u32),
}
struct Request {
    cfg: EncConfig,
    force: bool,
    frame: Frame,
    output: Vec<u8>,
    packed: Option<crate::packed::Headers>,
    reply: mpsc::Sender<(Option<Input>, Vec<u8>, R)>,
}
pub struct Session {
    tx: mpsc::Sender<Message>,
    join: Option<thread::JoinHandle<()>>,
    pub cfg: EncConfig,
    pub target: Option<u32>,
    pub coded: Option<u32>,
    force: bool,
    pic_qp: i32,
    misc_qp: bool,
    packed: Option<Box<crate::packed::State>>,
    picture: Option<PackedPicture>,
    pps_id: u32,
    headers: Option<crate::packed::Headers>,
    failed: bool,
}
impl Session {
    pub fn new(p: VAProfile, rc: u32, packed: u32, pci: [u32; 4], w: u32, h: u32) -> R<Self> {
        let cfg = EncConfig {
            codec: match p {
                VAProfileAV1Profile0 => ENC_AV1,
                VAProfileH264ConstrainedBaseline | VAProfileH264Main | VAProfileH264High => {
                    ENC_H264
                }
                _ => ENC_HEVC,
            },
            width: w as i32,
            height: h as i32,
            qp_i: 26,
            qp_p: 26,
            num_refs: 1,
            fps: 30,
            idr_period: 120,
            bitrate: 4_000_000,
            rc_mode: if rc & VA_RC_CBR != 0 {
                2
            } else if rc & VA_RC_VBR != 0 {
                1
            } else {
                0
            },
            bit_depth: if matches!(p, VAProfileHEVCMain10 | VAProfileHEVCMain444_10) {
                10
            } else {
                8
            },
            chroma444: matches!(p, VAProfileHEVCMain444 | VAProfileHEVCMain444_10),
            h264_profile: match p {
                VAProfileH264ConstrainedBaseline => 66,
                VAProfileH264Main => 77,
                _ => 100,
            },
            cabac: p != VAProfileH264ConstrainedBaseline,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel::<Message>();
        let join = thread::Builder::new()
            .name("rustnv-nvenc".into())
            .spawn(move || {
                let mut enc: Option<Encoder> = None;
                let mut first = true;
                let mut since_idr = 0u32;
                let mut chroma = Vec::new();
                while let Ok(message) = rx.recv() {
                    let mut r = match message {
                        Message::Encode(r) => r,
                        Message::Forget(key) => {
                            if let Some(e) = enc.as_mut() {
                                e.forget_dmabuf(u64::from(key));
                            }
                            continue;
                        }
                    };
                    let mut previous_syntax: Option<Option<nvrm::video::enc::packed::PackedSyntax>> = None;
                    let mut previous_settings = None;
                    let mut result = (|| {
                        if enc.is_none() {
                            enc = Some(gpu(
                                Encoder::open_on(&r.cfg, Some(pci)).map_err(|e| e.to_string())
                            )?);
                        }
                        let e = enc.as_mut().unwrap();
                        previous_settings = Some((e.cfg.qp_i, e.cfg.qp_p, e.cfg.min_qp, e.cfg.max_qp, e.frame_only()));
                        e.cfg.qp_i = r.cfg.qp_i;
                        e.cfg.qp_p = r.cfg.qp_p;
                        e.cfg.min_qp = r.cfg.min_qp;
                        e.cfg.max_qp = r.cfg.max_qp;
                        match &r.frame {
                            Frame::Cpu(input) => upload(e, input, &mut chroma)?,
                            Frame::Dma { key, dma, ready } => ingest(e, *key, dma, ready)?,
                        }
                        if let Some(headers) = &mut r.packed {
                            if let Some(syntax) = headers.syntax.take() { previous_syntax = Some(gpu(e.replace_packed_syntax(Some(syntax)).map_err(|e| e.to_string()))?); }
                            gpu(e.set_frame_only(true).map_err(|e| e.to_string()))?;
                        }
                        if let Some(headers) = &r.packed { if headers.client_parameters { gpu(e.set_packed_picture(headers.picture.clone()).map_err(|e| e.to_string()))?; } }
                        r.output.clear();
                        let submitted = if r.packed.as_ref().is_none_or(|p| !p.client_parameters) { e.submit(r.force) }
                            else { e.submit_ex(r.force, false, -1) };
                        let t = gpu(submitted.map_err(|e| e.to_string()))?;
                        if let Some(headers) = &r.packed { headers.aud(&mut r.output); }
                        if r.packed.as_ref().is_none_or(|p| !p.client_parameters) && (first
                            || r.force
                            || (e.cfg.idr_period > 0 && since_idr >= e.cfg.idr_period as u32))
                        {
                            e.headers(&mut r.output);
                        }
                        if let Some(headers) = &r.packed { headers.prefix(&mut r.output); }
                        let frame = gpu(e.wait(t, &mut r.output).map_err(|e| e.to_string()))?;
                        if let Some(headers) = &r.packed { headers.suffix(&mut r.output); }
                        first = false;
                        since_idr = if frame.idr { 1 } else { since_idr + 1 };
                        if frame.ucode_error != 0 {
                            return Err(FAILED);
                        }
                        Ok(())
                    })();
                    if result.is_err() {
                        if let Some(e) = enc.as_mut() {
                            if let Some((qp_i, qp_p, min_qp, max_qp, frame_only)) = previous_settings {
                                e.cfg.qp_i = qp_i; e.cfg.qp_p = qp_p; e.cfg.min_qp = min_qp; e.cfg.max_qp = max_qp;
                                let _ = e.take_packed_picture();
                                if let Some(previous) = previous_syntax { if let Err(error) = gpu(e.replace_packed_syntax(previous).map_err(|e| e.to_string())) { result = Err(error); } }
                                if let Err(error) = gpu(e.set_frame_only(frame_only).map_err(|e| e.to_string())) { result = Err(error); }
                            }
                        }
                    }
                    let input = match r.frame {
                        Frame::Cpu(input) => Some(input),
                        Frame::Dma { .. } => None,
                    };
                    let _ = r.reply.send((input, r.output, result));
                }
            })
            .map_err(|_| FAILED)?;
        Ok(Self {
            tx,
            join: Some(join),
            packed: (packed != 0).then(|| Box::new(crate::packed::State::new(cfg.codec, packed))),
            cfg,
            picture: None,
            pps_id: 0,
            headers: None,
            failed: false,
            target: None,
            coded: None,
            force: false,
            pic_qp: 26,
            misc_qp: false,
        })
    }
    pub fn begin(&mut self, target: u32) -> R {
        if self.target.is_some() {
            return Err(INVALID);
        }
        self.target = Some(target);
        self.coded = None;
        self.force = false;
        self.picture = None;
        self.pps_id = 0;
        if self.headers.is_some() { if let Some(packed) = &mut self.packed { packed.invalidate(); } }
        self.headers = None;
        self.failed = false;
        if let Some(packed) = &mut self.packed { packed.begin(); }
        Ok(())
    }
    fn qp(&mut self, q: i32) {
        if q > 0 && !self.misc_qp {
            let q = q.clamp(1, if self.cfg.codec == ENC_AV1 { 255 } else { 51 });
            self.cfg.qp_i = q;
            self.cfg.qp_p = q;
        }
    }
    pub fn render(&mut self, kind: VABufferType, b: &[u8]) -> R {
        match kind {
            VAEncPackedHeaderParameterBufferType => {
                if b.len() != size_of::<VAEncPackedHeaderParameterBuffer>() { return Err(INVALID); }
                self.packed.as_mut().ok_or(INVALID)?.parameter(record(b)?)?;
            }
            VAEncPackedHeaderDataBufferType => self.packed.as_mut().ok_or(INVALID)?.data(b)?,
            VAEncSequenceParameterBufferType => match self.cfg.codec {
                ENC_H264 => {
                    let s: VAEncSequenceParameterBufferH264 = record(b)?;
                    if let Some(state) = self.packed.as_mut().filter(|s| s.needs_defaults()) { state.parameters.h264_sequence = Some(s); }
                    let crop: u32 = if s.frame_cropping_flag == 0 {
                        0
                    } else if unsafe { s.seq_fields.bits.chroma_format_idc() } == 3 {
                        1
                    } else {
                        2
                    };
                    let extent = |coded: u32, first: u32, last: u32| first.checked_add(last).and_then(|v| v.checked_mul(crop)).and_then(|v| coded.checked_sub(v)).filter(|v| *v > 0).ok_or(INVALID);
                    self.cfg.width = extent(u32::from(s.picture_width_in_mbs) * 16, s.frame_crop_left_offset, s.frame_crop_right_offset)? as i32;
                    self.cfg.height = extent(u32::from(s.picture_height_in_mbs) * 16, s.frame_crop_top_offset, s.frame_crop_bottom_offset)? as i32;
                    self.cfg.idr_period = if s.intra_idr_period > 0 {
                        s.intra_idr_period
                    } else {
                        s.intra_period
                    } as i32;
                    if s.bits_per_second > 0 {
                        self.cfg.bitrate = s.bits_per_second as i32;
                    }
                    self.cfg.h264_level = s.level_idc as i32;
                    if s.time_scale > 0
                        && unsafe { s.vui_fields.bits.timing_info_present_flag() } != 0
                    {
                        let den = u64::from(s.num_units_in_tick.max(1)) * 2;
                        self.cfg.fps = ((u64::from(s.time_scale) + den / 2) / den).max(1) as i32;
                    }
                }
                ENC_HEVC => {
                    let s: VAEncSequenceParameterBufferHEVC = record(b)?;
                    if unsafe { s.seq_fields.bits.sps_temporal_mvp_enabled_flag() } != 0 { return Err(UNIMPL); }
                    if let Some(state) = self.packed.as_mut().filter(|s| s.needs_defaults()) { state.parameters.hevc_sequence = Some(s); }
                    self.cfg.width = s.pic_width_in_luma_samples as i32;
                    self.cfg.height = s.pic_height_in_luma_samples as i32;
                    self.cfg.idr_period = if s.intra_idr_period > 0 {
                        s.intra_idr_period
                    } else {
                        s.intra_period
                    } as i32;
                    if s.bits_per_second > 0 {
                        self.cfg.bitrate = s.bits_per_second as i32;
                    }
                    if s.vui_time_scale > 0
                        && unsafe { s.vui_fields.bits.vui_timing_info_present_flag() } != 0
                    {
                        let den = s.vui_num_units_in_tick.max(1);
                        self.cfg.fps = ((s.vui_time_scale + den / 2) / den).max(1) as i32;
                    }
                }
                _ => {
                    let s: VAEncSequenceParameterBufferAV1 = record(b)?;
                    if self.packed.is_some() && (s.hierarchical_flag != 0 || s.ip_period > 1) { return Err(INVALID); }
                    self.cfg.idr_period = s.intra_period as i32;
                    if s.bits_per_second > 0 {
                        self.cfg.bitrate = s.bits_per_second as i32;
                    }
                }
            },
            VAEncPictureParameterBufferType => match self.cfg.codec {
                ENC_H264 => {
                    let p: VAEncPictureParameterBufferH264 = record(b)?;
                    if let Some(state) = self.packed.as_mut() {
                        state.reference = unsafe { p.pic_fields.bits.reference_pic_flag() != 0 };
                        if state.needs_defaults() { state.parameters.h264_picture = Some(p); }
                    }
                    self.coded = Some(p.coded_buf);
                    self.force = unsafe { p.pic_fields.bits.idr_pic_flag() != 0 };
                    self.pic_qp = p.pic_init_qp as i32;
                    self.picture = Some(PackedPicture::H264 { frame_num: u32::from(p.frame_num), poc: p.CurrPic.TopFieldOrderCnt });
                    self.pps_id = u32::from(p.pic_parameter_set_id);
                    if self.cfg.rc_mode == 0 {
                        self.qp(self.pic_qp)
                    }
                }
                ENC_HEVC => {
                    let p: VAEncPictureParameterBufferHEVC = record(b)?;
                    if let Some(state) = self.packed.as_mut().filter(|s| s.needs_defaults()) { state.parameters.hevc_picture = Some(p); }
                    self.coded = Some(p.coded_buf);
                    self.force = unsafe { p.pic_fields.bits.idr_pic_flag() != 0 };
                    self.pic_qp = p.pic_init_qp as i32;
                    self.picture = Some(PackedPicture::Hevc { poc: p.decoded_curr_pic.pic_order_cnt });
                    self.pps_id = u32::from(p.slice_pic_parameter_set_id);
                    if self.cfg.rc_mode == 0 {
                        self.qp(self.pic_qp)
                    }
                }
                _ => {
                    let p: VAEncPictureParameterBufferAV1 = record(b)?;
                    if self.packed.is_some() && unsafe { p.picture_flags.bits.frame_type() } > 1 { return Err(INVALID); }
                    self.cfg.width = p.frame_width_minus_1 as i32 + 1;
                    self.cfg.height = p.frame_height_minus_1 as i32 + 1;
                    self.coded = Some(p.coded_buf);
                    self.force = unsafe { p.picture_flags.bits.frame_type() == 0 };
                    self.picture = Some(PackedPicture::Av1 { order_hint: u32::from(p.order_hint) });
                    if self.cfg.rc_mode == 0 {
                        self.qp(p.base_qindex as i32)
                    }
                }
            },
            VAEncSliceParameterBufferType => match self.cfg.codec {
                ENC_H264 => {
                    let s: VAEncSliceParameterBufferH264 = record(b)?;
                    if self.packed.is_some() && s.slice_type % 5 == 1 { return Err(INVALID); }
                    if self.cfg.rc_mode == 0 { self.qp(self.pic_qp + s.slice_qp_delta as i32) }
                }
                ENC_HEVC => {
                    let s: VAEncSliceParameterBufferHEVC = record(b)?;
                    if unsafe { s.slice_fields.bits.slice_temporal_mvp_enabled_flag() } != 0 { return Err(UNIMPL); }
                    if self.packed.is_some() && s.slice_type == 0 { return Err(INVALID); }
                    if self.cfg.rc_mode == 0 { self.qp(self.pic_qp + s.slice_qp_delta as i32) }
                }
                _ => {}
            },
            VAEncMiscParameterBufferType => {
                let m: VAEncMiscParameterBuffer = record(b)?;
                let b = &b[size_of::<VAEncMiscParameterBuffer>()..];
                match m.type_ {
                    VAEncMiscParameterTypeRateControl => {
                        let r: VAEncMiscParameterRateControl = record(b)?;
                        if r.bits_per_second > 0 {
                            self.cfg.max_bitrate = r.bits_per_second as i32;
                            self.cfg.bitrate = (r.bits_per_second as u64
                                * if r.target_percentage == 0 {
                                    100
                                } else {
                                    r.target_percentage.min(100)
                                } as u64
                                / 100) as i32;
                        }
                        let limit = if self.cfg.codec == ENC_AV1 { 255 } else { 51 };
                        if r.min_qp > 0 {
                            self.cfg.min_qp = Some(r.min_qp.min(limit) as u8);
                        }
                        if r.max_qp > 0 {
                            self.cfg.max_qp =
                                Some(r.max_qp.min(limit).max(r.min_qp.min(limit)) as u8);
                        }
                        if r.initial_qp > 0 {
                            self.cfg.qp_i = r.initial_qp as i32;
                            self.cfg.qp_p = r.initial_qp as i32;
                            self.misc_qp = true;
                        }
                    }
                    VAEncMiscParameterTypeHRD if self.cfg.rc_mode != 0 => {
                        let hrd: VAEncMiscParameterHRD = record(b)?;
                        if hrd.initial_buffer_fullness > hrd.buffer_size || hrd.buffer_size > (i32::MAX / 16) as u32 {
                            return Err(INVALID);
                        }
                        self.cfg.vbv_bits = hrd.buffer_size as i32;
                        self.cfg.initial_cpb_bits = (hrd.buffer_size != 0).then_some(hrd.initial_buffer_fullness);
                    }
                    VAEncMiscParameterTypeFrameRate => {
                        let f: VAEncMiscParameterFrameRate = record(b)?;
                        let n = f.framerate & 65535;
                        let d = (f.framerate >> 16).max(1);
                        if n > 0 {
                            self.cfg.fps = ((n + d / 2) / d).max(1) as i32;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub fn prepare(&mut self, fourcc: u32) -> R {
        if self.failed { self.target = None; return Err(INVALID); }
        self.cfg.bit_depth = if matches!(fourcc, P010 | Q416) || Kind::of(fourcc) == Some(Kind::P01x) {
            10
        } else {
            8
        };
        self.cfg.chroma444 = matches!(fourcc, YUV444P | Q416);
        let lo = self.cfg.min_qp.unwrap_or(0) as i32;
        let hi = (self
            .cfg
            .max_qp
            .unwrap_or(if self.cfg.codec == ENC_AV1 { 255 } else { 51 }) as i32)
            .max(lo);
        self.cfg.qp_i = self.cfg.qp_i.clamp(lo, hi);
        self.cfg.qp_p = self.cfg.qp_p.clamp(lo, hi);
        self.headers = match &mut self.packed {
            Some(state) => match state.finish(&self.cfg, self.picture.clone().ok_or(INVALID)?, self.pps_id, self.pic_qp) {
                Ok(headers) => Some(headers),
                Err(error) => { self.target = None; return Err(error); }
            },
            None => None,
        };
        Ok(())
    }
    pub fn encode(&mut self, frame: Frame, output: Vec<u8>) -> R<(Option<Input>, Vec<u8>, R)> {
        let packed = self.headers.take();
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Message::Encode(Request {
                cfg: self.cfg.clone(),
                force: self.force,
                frame,
                output,
                packed,
                reply: tx,
            }))
            .map_err(|_| FAILED)?;
        let (i, o, r) = rx.recv().map_err(|_| FAILED)?;
        if let Some(state) = &mut self.packed { if r.is_ok() { state.commit(); } else { state.invalidate(); } }
        Ok((i, o, r))
    }
    /// A surface was destroyed: its cached GPU import is dropped by the encoder thread.
    pub fn forget(&self, surface: u32) {
        let _ = self.tx.send(Message::Forget(surface));
    }
}

#[test]
fn hrd_rejects_invalid_budgets_without_changing_the_previous_request() {
    let hrd = |initial: u32, size: u32| {
        let mut bytes = VAEncMiscParameterTypeHRD.to_ne_bytes().to_vec();
        bytes.extend(initial.to_ne_bytes());
        bytes.extend(size.to_ne_bytes());
        bytes.resize(size_of::<VAEncMiscParameterBuffer>() + size_of::<VAEncMiscParameterHRD>(), 0);
        bytes
    };
    for profile in [VAProfileH264High, VAProfileHEVCMain, VAProfileAV1Profile0] {
        for mode in [VA_RC_CBR, VA_RC_VBR] {
            let mut session = Session::new(profile, mode, 0, [0; 4], 640, 360).unwrap();
            session.begin(1).unwrap();
            session.render(VAEncMiscParameterBufferType, &hrd(0, 8_000_000)).unwrap();
            for invalid in [hrd(9, 8), hrd(1, 0), hrd(1, 1 << 27)] {
                assert_eq!(session.render(VAEncMiscParameterBufferType, &invalid), Err(INVALID));
            }
            assert_eq!((session.cfg.vbv_bits, session.cfg.initial_cpb_bits), (8_000_000, Some(0)));
            session.render(VAEncMiscParameterBufferType, &hrd(0, 0)).unwrap();
            assert_eq!((session.cfg.vbv_bits, session.cfg.initial_cpb_bits), (0, None));
        }
    }
}

/// CPU-side upload of planes the client wrote through `vaPutImage` or a derived image.
fn upload(e: &mut Encoder, i: &Input, chroma: &mut Vec<u8>) -> R {
    let y = &i.bytes[i.offsets[0]..];
    if crate::Format::of_fourcc(i.fourcc).is_none_or(|f| f.rgb()) && i.fourcc != P016 {
        return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus);
    }
    let uv = &i.bytes[i.offsets[1]..];
    gpu(match i.fourcc {
        P010 | P012 | P016 => e.load_p010(y, i.pitch, uv, i.pitch),
        YUV444P => e.load_yuv444(y, i.pitch, uv, i.pitch, &i.bytes[i.offsets[2]..], i.pitch),
        Q416 => {
            let w = e.cfg.width as usize;
            let h = e.cfg.height as usize;
            chroma.resize(w * h * 4, 0);
            let v = &i.bytes[i.offsets[2]..];
            for row in 0..h {
                for x in 0..w {
                    let s = row * i.pitch + 2 * x;
                    let d = row * w * 4 + 4 * x;
                    chroma[d..d + 2].copy_from_slice(&uv[s..s + 2]);
                    chroma[d + 2..d + 4].copy_from_slice(&v[s..s + 2]);
                }
            }
            e.load_x444(y, i.pitch, chroma, w * 4)
        }
        _ => e.load_nv12(y, i.pitch, uv, i.pitch),
    }
    .map_err(|e| e.to_string()))
}
/// GPU-side ingest of a dma-buf once the decode and copy that produce it completed.
fn ingest(e: &mut Encoder, key: u32, dma: &Dma, ready: &[Arc<Completion>]) -> R {
    for work in ready {
        work.wait()?;
    }
    dma.wait_writers()?;
    let source = dma.source()?;
    gpu(match dma.kind {
        Kind::Nv12 | Kind::P01x | Kind::Yuv444 | Kind::Q416 => e.load_dmabuf(u64::from(key), &source),
        Kind::Bgra => e.load_dmabuf_rgb(u64::from(key), &source, nvrm::video::vpp::RgbOrder::Bgra),
        Kind::Rgba => e.load_dmabuf_rgb(u64::from(key), &source, nvrm::video::vpp::RgbOrder::Rgba),
        Kind::Argb => e.load_dmabuf_rgb(u64::from(key), &source, nvrm::video::vpp::RgbOrder::Argb),
    }
    .map_err(|e| e.to_string()))
}
impl Drop for Session {
    fn drop(&mut self) {
        let (dummy, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.tx, dummy));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub(super) const INPUT_FORMATS: [u32; 4] = [NV12, P010, YUV444P, Q416];

pub(super) unsafe fn query_profiles(list: *mut VAProfile, n: *mut i32, vpp: bool) -> R {
    if list.is_null() {
        return Err(INVALID);
    }
    let mut profiles = crate::PROFILES.to_vec();
    for profile in PROFILES {
        if !profiles.contains(profile) {
            profiles.push(*profile);
        }
    }
    if vpp {
        profiles.push(VAProfileNone);
    }
    std::ptr::copy_nonoverlapping(profiles.as_ptr(), list, profiles.len());
    out(n, profiles.len() as i32)
}

pub(super) unsafe fn query_entrypoints(
    profile: VAProfile,
    list: *mut VAEntrypoint,
    n: *mut i32,
    vpp: bool,
) -> R {
    let mut entries = Vec::new();
    if vpp {
        entries.push(VAEntrypointVideoProc);
    }
    if crate::PROFILES.contains(&profile) {
        entries.push(VAEntrypointVLD);
    }
    if PROFILES.contains(&profile) {
        entries.push(VAEntrypointEncSlice);
    }
    if entries.is_empty() {
        return Err(VA_STATUS_ERROR_UNSUPPORTED_PROFILE as VAStatus);
    }
    if list.is_null() {
        return Err(INVALID);
    }
    std::ptr::copy_nonoverlapping(entries.as_ptr(), list, entries.len());
    out(n, entries.len() as i32)
}

pub(super) unsafe fn get_attributes(profile: VAProfile, attrs: *mut VAConfigAttrib, n: i32) -> R {
    if !PROFILES.contains(&profile) {
        return Err(VA_STATUS_ERROR_UNSUPPORTED_PROFILE as VAStatus);
    }
    for i in 0..count(n)? {
        let attr = array(attrs, count(n)?)?[i];
        (*attrs.add(i)).value = attribute(profile, attr.type_);
    }
    Ok(())
}

pub(super) unsafe fn create_config(
    d: &mut Driver,
    profile: VAProfile,
    attrs: *mut VAConfigAttrib,
    n: i32,
    id: *mut u32,
) -> R {
    if !PROFILES.contains(&profile) {
        return Err(VA_STATUS_ERROR_UNSUPPORTED_PROFILE as VAStatus);
    }
    let mut rc = VA_RC_CQP;
    let mut packed = 0;
    for attr in array(attrs, count(n)?)? {
        let supported = attribute(profile, attr.type_);
        if supported == VA_ATTRIB_NOT_SUPPORTED || attr.value & !supported != 0 {
            return Err(VA_STATUS_ERROR_ATTR_NOT_SUPPORTED as VAStatus);
        }
        if attr.type_ == VAConfigAttribRateControl {
            rc = attr.value;
        }
        if attr.type_ == VAConfigAttribEncPackedHeaders { packed = attr.value; }
    }
    let key = d.id()?;
    d.enc_configs.insert(key, (profile, rc, packed));
    out(id, key)
}

pub(super) unsafe fn query_config(
    config: (VAProfile, u32, u32),
    p: *mut VAProfile,
    e: *mut VAEntrypoint,
    attrs: *mut VAConfigAttrib,
    n: *mut i32,
) -> R {
    let (profile, rc, packed) = config;
    out(p, profile)?;
    out(e, VAEntrypointEncSlice)?;
    if attrs.is_null() { return Err(INVALID); }
    for (i, (type_, value)) in [(VAConfigAttribRTFormat, rt(profile)), (VAConfigAttribRateControl, rc), (VAConfigAttribEncPackedHeaders, packed)].into_iter().enumerate() {
        attrs.add(i).write(VAConfigAttrib { type_, value });
    }
    out(n, 3)
}

pub(super) unsafe fn create_context(
    d: &mut Driver,
    config: (VAProfile, u32, u32),
    w: i32,
    h: i32,
    targets: *mut u32,
    n: i32,
    id: *mut u32,
) -> R {
    if id.is_null() || w <= 0 || h <= 0 {
        return Err(INVALID);
    }
    dimensions(w as u32, h as u32, ENC_MAX_DIM)?;
    for target in array(targets, count(n)?)? {
        d.surface(*target)?;
    }
    let key = d.id()?;
    let (profile, rc, packed) = config;
    d.enc_contexts
        .insert(key, Session::new(profile, rc, packed, d.pci, w as u32, h as u32)?);
    out(id, key)
}

pub(super) unsafe fn render_picture(d: &mut Driver, id: u32, ids: *mut u32, n: i32) -> R {
    let result = (|| {
        for key in array(ids, count(n)?)? {
            let buffer = d.buffers.get(key).ok_or(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus)?;
            if buffer.context != Some(id) || buffer.mapped || d.enc_contexts[&id].target.is_none() { return Err(INVALID); }
            let bytes = &buffer.bytes[..buffer.size as usize * buffer.count as usize];
            d.enc_contexts.get_mut(&id).unwrap().render(buffer.kind, bytes)?;
        }
        Ok(())
    })();
    if result.is_err() { d.enc_contexts.get_mut(&id).unwrap().failed = true; }
    result
}

pub(super) unsafe fn map_buffer(d: &mut Driver, id: u32, p: *mut *mut std::ffi::c_void) -> R {
    if p.is_null() { return Err(INVALID); }
    if let Some(surface) = d.buffer(id)?.derived {
        if crate::busy(d, surface) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
        let buffer = d.buffers.get_mut(&id).unwrap();
        if buffer.mapped || buffer.writing {
            return Err(INVALID);
        }
        let input = d
            .surfaces
            .get_mut(&surface)
            .ok_or(INVALID)?
            .input
            .as_mut()
            .ok_or(INVALID)?;
        std::mem::swap(&mut input.bytes, &mut buffer.bytes);
    }
    let buffer = d
        .buffers
        .get_mut(&id)
        .ok_or(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus)?;
    if buffer.mapped || buffer.writing {
        return Err(INVALID);
    }
    let mapped = if let Some(segment) = buffer.coded.as_mut() {
        segment.buf = buffer.bytes.as_mut_ptr().cast();
        segment.size = buffer.bytes.len() as u32;
        // A segment carries the complete access unit, including any parameter sets and metadata.
        segment.status = 0;
        segment.as_mut() as *mut VACodedBufferSegment as *mut std::ffi::c_void
    } else {
        buffer.bytes.as_mut_ptr().cast()
    };
    out(p, mapped)?;
    buffer.mapped = true;
    Ok(())
}

pub(super) fn unmap_buffer(d: &mut Driver, id: u32) -> R {
    let buffer = d
        .buffers
        .get_mut(&id)
        .ok_or(VA_STATUS_ERROR_INVALID_BUFFER as VAStatus)?;
    if !buffer.mapped {
        return Err(INVALID);
    }
    buffer.mapped = false;
    if let Some(surface) = buffer.derived {
        let input = d
            .surfaces
            .get_mut(&surface)
            .ok_or(INVALID)?
            .input
            .as_mut()
            .ok_or(INVALID)?;
        std::mem::swap(&mut input.bytes, &mut buffer.bytes);
        let s = d.surfaces.get_mut(&surface).unwrap();
        s.cpu_dirty = true;
        s.upload = None;
    }
    Ok(())
}

pub(super) unsafe fn query_images(formats: *mut VAImageFormat, n: *mut i32) -> R {
    if formats.is_null() {
        return Err(INVALID);
    }
    for (i, fourcc) in IMAGE_FORMATS.iter().enumerate() {
        formats.add(i).write(image_format(*fourcc));
    }
    out(n, IMAGE_FORMATS.len() as i32)
}

pub(super) unsafe fn create_image(
    d: &mut Driver,
    format: *mut VAImageFormat,
    w: i32,
    h: i32,
    image: *mut VAImage,
) -> R {
    if format.is_null() || image.is_null() || w <= 0 || h <= 0 {
        return Err(INVALID);
    }
    if !IMAGE_FORMATS.contains(&(*format).fourcc) {
        return Err(VA_STATUS_ERROR_INVALID_IMAGE_FORMAT as VAStatus);
    }
    let input = new_input((*format).fourcc, w as u32, h as u32);
    let value = input_image(d, &input, w as u32, h as u32)?;
    d.buffers.get_mut(&value.buf).unwrap().bytes = input.bytes;
    out(image, value)
}

pub(super) fn derive_input_image(d: &mut Driver, surface: u32) -> R<Option<VAImage>> {
    let s = d.surface(surface)?;
    // A GPU/block-linear picture has no truthful shared CPU mapping; GetImage provides readback.
    if s.import.is_some() || s.decode.is_some() || s.processed.is_some() || s.writable {
        return Ok(None);
    }
    let (w, h, fourcc) = (s.width, s.height, s.fourcc);
    let input = d
        .surfaces
        .get_mut(&surface)
        .unwrap()
        .input
        .take()
        .unwrap_or_else(|| new_input(fourcc, w, h));
    let image = input_image(d, &input, w, h)?;
    d.buffers.get_mut(&image.buf).unwrap().derived = Some(surface);
    d.surfaces.get_mut(&surface).unwrap().input = Some(input);
    d.surfaces.get_mut(&surface).unwrap().cpu_dirty = true;
    Ok(Some(image))
}

pub(super) fn put_image(
    d: &mut Driver,
    surface: u32,
    image: u32,
    src: (i32, i32, u32, u32),
    dst: (i32, i32, u32, u32),
) -> R {
    let image = *d
        .images
        .get(&image)
        .ok_or(VA_STATUS_ERROR_INVALID_IMAGE as VAStatus)?;
    let buffer = d.buffer(image.buf)?;
    let s = d.surface(surface)?;
    if crate::busy(d, surface) || crate::derived(d, surface) { return Err(VA_STATUS_ERROR_SURFACE_BUSY as VAStatus); }
    // The picture of an imported or writably exported surface is the client's to write.
    if s.import.is_some() || s.writable {
        return Err(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus);
    }
    let (sx, sy, sw, sh) = src;
    let (dx, dy, dw, dh) = dst;
    if sx != 0
        || sy != 0
        || dx != 0
        || dy != 0
        || sw != dw
        || sh != dh
        || dw != s.width
        || dh != s.height
        || sw != image.width as u32
        || sh != image.height as u32
        || buffer.mapped
        || buffer.writing
    {
        return Err(INVALID);
    }
    let origin = buffer.derived;
    if let Some(origin) = origin { d.surface(origin)?.input.as_ref().ok_or(INVALID)?; }
    let mut input = d.surfaces.get_mut(&surface).unwrap().input.take().unwrap_or_else(|| Input {
        bytes: Vec::new(),
        fourcc: image.format.fourcc,
        pitch: image.pitches[0] as usize,
        offsets: image.offsets.map(|v| v as usize),
    });
    let bytes = origin.map_or_else(|| &d.buffers[&image.buf].bytes, |origin| &d.surfaces[&origin].input.as_ref().unwrap().bytes);
    input.bytes.resize(bytes.len(), 0);
    input.bytes.copy_from_slice(bytes);
    input.fourcc = image.format.fourcc;
    input.pitch = image.pitches[0] as usize;
    input.offsets = image.offsets.map(|v| v as usize);
    let s = d.surfaces.get_mut(&surface).unwrap();
    s.input = Some(input);
    // The upload is now the picture: an earlier decode or VideoProc output no longer is, nor the
    // decode's visible extent (the upload covers the whole surface).
    s.processed = None;
    s.decode = None;
    s.copy = None;
    s.cpu_dirty = true;
    s.upload = None;
    s.extent = (s.width, s.height);
    Ok(())
}

/// Copies the `rect` (x, y, w, h) of a surface's CPU picture (a vaPutImage upload or derived image)
/// into `image`. `Ok(false)`: the surface holds no CPU picture.
pub(super) fn get_input_image(d: &mut Driver, surface: u32, rect: (u32, u32, u32, u32), image: &VAImage) -> R<bool> {
    let Some(input) = d.surfaces.get(&surface).ok_or(INVALID)?.input.as_ref() else { return Ok(false) };
    // The copy converts nothing: the image has the upload's own format.
    if input.fourcc != image.format.fourcc {
        return Err(VA_STATUS_ERROR_INVALID_IMAGE_FORMAT as VAStatus);
    }
    let from = super::packed_format(input.fourcc);
    let (x, y, w, h) = rect;
    let bps = from.bytes_per_sample() as usize;
    let (column, row_bytes) = (x as usize * bps, w as usize * bps);
    let dest = d.buffers.get_mut(&image.buf).ok_or(VA_STATUS_ERROR_INVALID_IMAGE as VAStatus)?;
    if dest.mapped {
        return Err(INVALID);
    }
    for plane in 0..from.planes() {
        let rows = if plane == 0 || from.chroma_444 { y..y + h } else { y / 2..(y + h).div_ceil(2) };
        for (i, row) in rows.clone().enumerate() {
            let src = input.offsets[plane] + row as usize * input.pitch + column;
            let dst = image.offsets[plane] as usize + i * image.pitches[plane] as usize;
            let src = input.bytes.get(src..src + row_bytes).ok_or(INVALID)?;
            dest.bytes.get_mut(dst..dst + row_bytes).ok_or(INVALID)?.copy_from_slice(src);
        }
    }
    Ok(true)
}

pub(super) unsafe fn query_surface_attributes(
    d: &Driver,
    config: u32,
    attrs: *mut VASurfaceAttrib,
    n: *mut u32,
) -> R {
    if !d.configs.contains_key(&config) && !d.enc_configs.contains_key(&config) && !d.vpp_configs.contains(&config) {
        return Err(VA_STATUS_ERROR_INVALID_CONFIG as VAStatus);
    }
    if n.is_null() {
        return Err(INVALID);
    }
    let mut values = vec![
        surface_attr(VASurfaceAttribPixelFormat, NV12, true),
        surface_attr(VASurfaceAttribMinWidth, 2, false),
        surface_attr(VASurfaceAttribMinHeight, 2, false),
        surface_attr(VASurfaceAttribMaxWidth, MAX_DIM, false),
        surface_attr(VASurfaceAttribMaxHeight, MAX_DIM, false),
        surface_attr(VASurfaceAttribMemoryType, crate::offered_memory_types(), true),
        surface_attr(
            VASurfaceAttribUsageHint,
            VA_SURFACE_ATTRIB_USAGE_HINT_DECODER,
            true,
        ),
        external_buffer_attr(),
    ];
    if let Some(&(profile, _)) = d.configs.get(&config) {
        // As the C driver: the formats of the profile's chroma format, any of which a client may name.
        let formats: &[u32] = if profile_rt(profile) & VA_RT_FORMAT_YUV444 != 0 { &[YUV444P, Q416] } else { &[NV12, P010, P012, P016] };
        values.retain(|value| value.type_ != VASurfaceAttribPixelFormat);
        values.extend(formats.iter().map(|f| surface_attr(VASurfaceAttribPixelFormat, *f, true)));
    }
    if let Some(&(profile, _, _)) = d.enc_configs.get(&config) {
        values[3] = surface_attr(VASurfaceAttribMaxWidth, ENC_MAX_DIM, false);
        values[4] = surface_attr(VASurfaceAttribMaxHeight, ENC_MAX_DIM, false);
        values[6] = surface_attr(
            VASurfaceAttribUsageHint,
            VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER,
            true,
        );
        let rt = rt(profile);
        values.retain(|value| value.type_ != VASurfaceAttribPixelFormat);
        for (mask, fourcc) in [
            (VA_RT_FORMAT_YUV420, NV12),
            (VA_RT_FORMAT_YUV420_10, P010),
            (VA_RT_FORMAT_YUV444, YUV444P),
            (VA_RT_FORMAT_YUV444_10, Q416),
        ] {
            if rt & mask != 0 {
                values.push(surface_attr(VASurfaceAttribPixelFormat, fourcc, true));
            }
        }
        if matches!(profile, VAProfileHEVCMain | VAProfileHEVCMain10 | VAProfileHEVCMain444 | VAProfileHEVCMain444_10) {
            // NVENC codes complete CTBs; consumers must signal and crop that coded extent.
            let mut alignment = VASurfaceAttribAlignmentStruct::default();
            alignment.bits.set_log2_width_alignment(5);
            alignment.bits.set_log2_height_alignment(5);
            values.push(surface_attr(VASurfaceAttribAlignmentSize, alignment.value, false));
        }
    }
    if d.vpp_configs.contains(&config) {
        values[3] = surface_attr(VASurfaceAttribMaxWidth, ENC_MAX_DIM, false);
        values[4] = surface_attr(VASurfaceAttribMaxHeight, ENC_MAX_DIM, false);
        values[6] = surface_attr(
            VASurfaceAttribUsageHint,
            VA_SURFACE_ATTRIB_USAGE_HINT_VPP_READ | VA_SURFACE_ATTRIB_USAGE_HINT_VPP_WRITE,
            true,
        );
        values.retain(|value| value.type_ != VASurfaceAttribPixelFormat);
        values.extend(crate::vpp::FORMATS.iter().map(|f| surface_attr(VASurfaceAttribPixelFormat, *f, true)));
    }
    if attrs.is_null() {
        return out(n, values.len() as u32);
    }
    let available = *n;
    out(n, values.len() as u32)?;
    if available < values.len() as u32 {
        return Err(VA_STATUS_ERROR_MAX_NUM_EXCEEDED as VAStatus);
    }
    std::ptr::copy_nonoverlapping(values.as_ptr(), attrs, values.len());
    Ok(())
}
