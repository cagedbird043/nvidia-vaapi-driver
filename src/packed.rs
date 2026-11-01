//! VA packed-header framing and ownership. Codec parameter semantics live in nvrm.
use crate::{gpu, va::*, INVALID, R, UNIMPL};
use nvrm::video::enc::{packed::{PackedPicture, PackedSyntax, ParameterSets}, EncConfig, ENC_AV1, ENC_H264};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Position { Aud, Parameters, Prefix, Suffix }
#[derive(Debug)]
struct Unit { position: Position, bytes: Vec<u8> }
pub(super) struct Headers {
    pub syntax: Option<PackedSyntax>,
    pub picture: PackedPicture,
    pub client_parameters: bool,
    units: Vec<Unit>,
}
impl Headers {
    pub fn aud(&self, out: &mut Vec<u8>) {
        for unit in &self.units { if unit.position == Position::Aud { out.extend_from_slice(&unit.bytes); } }
    }
    pub fn prefix(&self, out: &mut Vec<u8>) {
        for position in [Position::Parameters, Position::Prefix] {
            for unit in &self.units { if unit.position == position { out.extend_from_slice(&unit.bytes); } }
        }
    }
    pub fn suffix(&self, out: &mut Vec<u8>) {
        for unit in &self.units { if unit.position == Position::Suffix { out.extend_from_slice(&unit.bytes); } }
    }
}
pub(super) struct State {
    pub parameters: crate::packed_defaults::Parameters,
    pub reference: bool,
    mask: u32,
    codec: i32,
    pending: Option<VAEncPackedHeaderParameterBuffer>,
    sets: ParameterSets,
    staged: Option<ParameterSets>,
    prepared_selection: Option<u32>,
    client_parameters: bool,
    changed: bool,
    failed: bool,
    selected: Option<u32>,
    units: Vec<Unit>,
}
impl State {
    pub fn new(codec: i32, mask: u32) -> Self {
        Self { parameters: Default::default(), reference: true, mask, codec, pending: None, sets: ParameterSets::new(codec), staged: None, prepared_selection: None, client_parameters: mask & (VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE) != 0, changed: true, failed: false, selected: None, units: Vec::new() }
    }
    pub fn begin(&mut self) { self.pending = None; self.failed = false; self.reference = true; self.staged = None; self.prepared_selection = None; self.units.clear(); }
    pub fn needs_defaults(&self) -> bool { (self.mask & VA_ENC_PACKED_HEADER_SEQUENCE != 0) != (self.mask & VA_ENC_PACKED_HEADER_PICTURE != 0) }
    pub fn invalidate(&mut self) { self.changed = true; self.staged = None; self.prepared_selection = None; }
    pub fn commit(&mut self) {
        if let Some(sets) = self.staged.take() { self.sets = sets; self.client_parameters = true; }
        self.selected = self.prepared_selection.take();
    }
    pub fn parameter(&mut self, p: VAEncPackedHeaderParameterBuffer) -> R {
        if self.failed { return Err(INVALID); }
        self.failed = true;
        let required = match p.type_ {
            1 => VA_ENC_PACKED_HEADER_SEQUENCE,
            2 => VA_ENC_PACKED_HEADER_PICTURE,
            4 => VA_ENC_PACKED_HEADER_RAW_DATA | if self.codec != ENC_AV1 { VA_ENC_PACKED_HEADER_MISC } else { 0 },
            0x8000_0001 if self.codec != ENC_AV1 => VA_ENC_PACKED_HEADER_MISC,
            _ => return Err(INVALID),
        };
        if self.pending.is_some() || self.mask & required == 0 || p.bit_length == 0 || p.bit_length % 8 != 0 || p.has_emulation_bytes > 1 { return Err(INVALID); }
        self.pending = Some(p);
        self.failed = false;
        Ok(())
    }
    pub fn data(&mut self, bytes: &[u8]) -> R {
        if self.failed { return Err(INVALID); }
        self.failed = true;
        let p = self.pending.take().ok_or(INVALID)?;
        let length = p.bit_length as usize / 8;
        if bytes.len() < length { return Err(INVALID); }
        let bytes = &bytes[..length];
        let units = if self.codec == ENC_AV1 { obu_units(bytes, p.type_)? } else { nal_units(bytes, self.codec == ENC_H264, p.type_, p.has_emulation_bytes != 0, Some((&self.sets, &mut self.staged)))? };
        if self.units.iter().chain(&units).filter(|u| u.position == Position::Aud).count() > 1 { return Err(INVALID); }
        if p.type_ == 4 && self.mask & VA_ENC_PACKED_HEADER_RAW_DATA == 0 && units.iter().any(|u| !matches!(u.position, Position::Prefix | Position::Suffix)) { return Err(INVALID); }
        if self.codec == ENC_AV1 && units.iter().any(|u| u.position == Position::Parameters) {
            let sets = self.staged.get_or_insert_with(|| self.sets.clone());
            for unit in &units {
                if unit.position == Position::Parameters { gpu(sets.update(&unit.bytes).map_err(|e| e.to_string()))?; }
            }
        }
        self.units.extend(units);
        self.failed = false;
        Ok(())
    }
    pub fn finish(&mut self, cfg: &EncConfig, picture: PackedPicture, pps_id: u32, pic_init_qp: i32) -> R<Headers> {
        if self.failed || self.pending.is_some() { return Err(INVALID); }
        if self.codec == ENC_H264 && !self.reference && (self.client_parameters || self.staged.is_some()) { return Err(UNIMPL); }
        let sequence = self.mask & VA_ENC_PACKED_HEADER_SEQUENCE != 0;
        let picture_header = self.mask & VA_ENC_PACKED_HEADER_PICTURE != 0;
        if sequence != picture_header && self.codec != ENC_AV1 {
            let defaults = self.parameters.resolve(cfg, pic_init_qp, !sequence, !picture_header)?;
            let sets = self.staged.get_or_insert_with(|| self.sets.clone());
            let generated = gpu(sets.complete_unrequested(cfg, sequence, picture_header, pps_id, pic_init_qp, Some(&defaults)).map_err(|e| e.to_string()))?;
            if !generated.is_empty() {
                let unit = Unit { position: Position::Parameters, bytes: generated };
                if sequence { self.units.push(unit); } else { self.units.insert(0, unit); }
            }
        }
        let client_parameters = self.client_parameters || self.staged.is_some();
        let syntax = if client_parameters && (self.changed || self.staged.is_some() || self.selected != Some(pps_id)) {
            let sets = self.staged.as_ref().unwrap_or(&self.sets);
            Some(gpu(sets.syntax_for_picture(cfg, pps_id).map_err(|e| e.to_string()))?)
        } else { None };
        self.changed = false;
        self.prepared_selection = Some(pps_id);
        Ok(Headers { syntax, picture, client_parameters, units: std::mem::take(&mut self.units) })
    }
}

fn unescaped_sei_end(bytes: &[u8], mut at: usize) -> R<usize> {
    let mut messages = 0;
    loop {
        let mut byte = *bytes.get(at).ok_or(INVALID)?;
        if byte == 0x80 && messages > 0 {
            let mut next = at + 1;
            while next < bytes.len() && bytes[next] == 0 && start(bytes, next).is_none() { next += 1; }
            if next == bytes.len() || start(bytes, next).is_some() { return Ok(at + 1); }
        }
        at += 1;
        while byte == 255 { byte = *bytes.get(at).ok_or(INVALID)?; at += 1; }
        let mut size = 0usize;
        loop {
            let byte = *bytes.get(at).ok_or(INVALID)?; at += 1;
            size = size.checked_add(usize::from(byte)).ok_or(INVALID)?;
            if byte != 255 { break; }
        }
        at = at.checked_add(size).filter(|end| *end <= bytes.len()).ok_or(INVALID)?;
        messages += 1;
    }
}

fn start(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i..i + 4) == Some(&[0, 0, 0, 1]) { Some(4) }
    else if bytes.get(i..i + 3) == Some(&[0, 0, 1]) { Some(3) } else { None }
}
fn nal_units(bytes: &[u8], h264: bool, kind: u32, escaped: bool, mut bank: Option<(&ParameterSets, &mut Option<ParameterSets>)>) -> R<Vec<Unit>> {
    let mut result = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let prefix = start(bytes, at).ok_or(INVALID)?;
        let from = at + prefix;
        let header = if h264 { 1 } else { 2 };
        let first = *bytes.get(from).ok_or(INVALID)?;
        let ty = if h264 { first & 31 } else { (first >> 1) & 63 };
        let end = if !escaped && (h264 && ty == 6 || !h264 && matches!(ty, 39 | 40)) {
            unescaped_sei_end(bytes, from + header)?
        } else if !escaped && (h264 && matches!(ty, 7 | 8) || !h264 && matches!(ty, 32..=34)) {
            let (base, staged) = bank.as_ref().ok_or(INVALID)?;
            let length = gpu(staged.as_ref().unwrap_or(base).unescaped_parameter_len(&bytes[from..]).map_err(|e| e.to_string()))?;
            from.checked_add(length).filter(|end| *end <= bytes.len()).ok_or(INVALID)?
        } else {
            let mut end = from;
            while end < bytes.len() && start(bytes, end).is_none() { end += 1; }
            end
        };
        let mut stop = end;
        while stop > from && bytes[stop - 1] == 0 { stop -= 1; }
        let nal = bytes.get(from..stop).filter(|n| n.len() > header).ok_or(INVALID)?;
        if nal[0] & 0x80 != 0 || !h264 && (nal[0] & 1 != 0 || nal[1] != 1) { return Err(INVALID); }
        let position = match (h264, ty) {
            (true, 9) | (false, 35) => Position::Aud,
            (true, 7 | 8) | (false, 32..=34) => Position::Parameters,
            (true, 6) | (false, 39) => Position::Prefix,
            (false, 40) => Position::Suffix,
            _ => return Err(INVALID),
        };
        if kind == 1 && position != Position::Parameters || kind == 2 && !(h264 && ty == 8 || !h264 && ty == 34) || kind == 0x8000_0001 && !matches!(position, Position::Prefix | Position::Suffix) { return Err(INVALID); }
        let mut data = Vec::with_capacity(nal.len() + 4);
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(&nal[..header]);
        let mut zeros = 0;
        let payload = &nal[header..];
        for (i, &byte) in payload.iter().enumerate() {
            if zeros >= 2 {
                if escaped {
                    if byte <= 2 || byte == 3 && payload.get(i + 1).is_none_or(|b| *b > 3) { return Err(INVALID); }
                    if byte == 3 { zeros = 0; data.push(byte); continue; }
                } else if byte <= 3 { data.push(3); zeros = 0; }
            }
            data.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        if matches!(position, Position::Prefix | Position::Suffix) { validate_sei(&data[4 + header..])?; }
        if position == Position::Aud && (nal.len() != header + 1 || nal[header] & 31 != 16 || !h264 && nal[header] >> 5 > 2) { return Err(INVALID); }
        if position == Position::Parameters {
            if let Some((base, staged)) = bank.as_mut() {
                let sets = staged.get_or_insert_with(|| ParameterSets::clone(base));
                gpu(sets.update(&data).map_err(|e| e.to_string()))?;
            }
        }
        result.push(Unit { position, bytes: data });
        at = end;
        while at < bytes.len() && bytes[at] == 0 && start(bytes, at).is_none() { at += 1; }
    }
    if result.is_empty() { return Err(INVALID); }
    Ok(result)
}

fn validate_sei(payload: &[u8]) -> R {
    let mut zeros = 0;
    let mut rbsp = payload.iter().copied().filter(move |byte| {
        if zeros == 2 && *byte == 3 { zeros = 0; return false; }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        true
    }).peekable();
    let mut messages = 0;
    loop {
        let mut byte = rbsp.next().ok_or(INVALID)?;
        if byte == 0x80 && rbsp.peek().is_none() { return if messages > 0 { Ok(()) } else { Err(INVALID) }; }
        while byte == 255 { byte = rbsp.next().ok_or(INVALID)?; }
        let mut size = 0usize;
        loop {
            let value = rbsp.next().ok_or(INVALID)?;
            size = size.checked_add(usize::from(value)).ok_or(INVALID)?;
            if value != 255 { break; }
        }
        for _ in 0..size { rbsp.next().ok_or(INVALID)?; }
        messages += 1;
    }
}
fn obu_units(bytes: &[u8], kind: u32) -> R<Vec<Unit>> {
    let mut units = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let from = at;
        let head = bytes[at]; at += 1;
        if head & 0x83 != 2 { return Err(INVALID); } // forbidden/reserved bits, explicit size required
        let ty = (head >> 3) & 15;
        if head & 4 != 0 { let extension = *bytes.get(at).ok_or(INVALID)?; if extension != 0 { return Err(INVALID); } at += 1; }
        let mut size = 0u64;
        let mut complete = false;
        for shift in (0..56).step_by(7) {
            let byte = *bytes.get(at).ok_or(INVALID)?; at += 1;
            size |= u64::from(byte & 127) << shift;
            if byte & 128 == 0 { complete = true; break; }
        }
        if !complete { return Err(INVALID); }
        at = at.checked_add(usize::try_from(size).map_err(|_| INVALID)?).filter(|end| *end <= bytes.len()).ok_or(INVALID)?;
        let position = match ty { 1 => Position::Parameters, 2 if size == 0 => Position::Aud, 5 => Position::Prefix, _ => return Err(INVALID) };
        if kind == 1 && ty != 1 { return Err(INVALID); }
        units.push(Unit { position, bytes: bytes[from..at].to_vec() });
    }
    if units.is_empty() { return Err(INVALID); }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nal_boundaries_and_order() {
        let units = nal_units(&[0,0,1,0x50,1,200,1,0x31,0x80,0,0,1,0x4e,1,200,1,0x32,0x80], false, 4, true, None).unwrap();
        assert_eq!(units[0].position, Position::Suffix);
        assert_eq!(units[1].position, Position::Prefix);
        assert!(nal_units(&[0,0,1,0x26,1,0x80], false, 4, true, None).is_err());
        assert!(nal_units(&[0,0,1,6,0,0,3], true, 4, true, None).is_err());
    }
    #[test]
    fn escaping_is_applied_once() {
        let raw = nal_units(&[0,0,1,6,200,3,0,0,2,0x80], true, 4, false, None).unwrap();
        assert_eq!(raw[0].bytes, [0,0,0,1,6,200,3,0,0,3,2,0x80]);
        let escaped = nal_units(&raw[0].bytes, true, 4, true, None).unwrap();
        assert_eq!(escaped[0].bytes, raw[0].bytes);
    }
    #[test]
    fn obu_extents() {
        assert!(obu_units(&[0x0a,2,0x80], 1).is_err());
        assert!(obu_units(&[0x0a,0x80], 1).is_err());
        assert!(obu_units(&[0x32,1,0], 1).is_err());
        assert_eq!(obu_units(&[0x12,0,0x2a,1,0x80], 4).unwrap().len(), 2);
    }
    #[test]
    fn pairing_failure_poison_and_new_picture() {
        let mut state = State::new(ENC_H264, VA_ENC_PACKED_HEADER_RAW_DATA | VA_ENC_PACKED_HEADER_MISC);
        let parameter = |type_, bytes: usize| VAEncPackedHeaderParameterBuffer { type_, bit_length: (bytes * 8) as u32, has_emulation_bytes: 1, ..Default::default() };
        let cfg = EncConfig { codec: ENC_H264, ..Default::default() };
        let pic = || PackedPicture::H264 { frame_num: 0, poc: 0 };
        state.parameter(parameter(4, 9)).unwrap();
        assert!(state.finish(&cfg, pic(), 0, 26).is_err()); // The parameter may span RenderPicture, never pictures.
        state.begin();
        assert!(state.data(&[0,0,1,6,200,1,0x31,0x80]).is_err());
        assert!(state.finish(&cfg, pic(), 0, 26).is_err());
        state.begin();
        state.parameter(parameter(0x8000_0001, 8)).unwrap();
        state.data(&[0,0,1,6,200,1,0x31,0x80]).unwrap();
        assert!(state.finish(&cfg, pic(), 0, 26).is_ok());
        state.begin();
        state.parameter(parameter(4, 9)).unwrap();
        assert!(state.data(&[0,0,1,6,200,1,0x31,0x80]).is_err());
        assert!(state.finish(&cfg, pic(), 0, 26).is_err());
        state.begin();
        assert!(state.parameter(parameter(3, 8)).is_err());
        assert!(state.finish(&cfg, pic(), 0, 26).is_err());
    }
    #[test]
    fn sei_payload_extent_and_trailing_bits() {
        assert!(validate_sei(&[200,3,1,2,0x80]).is_err());
        assert!(validate_sei(&[200,1,1]).is_err());
        assert!(validate_sei(&[0x80]).is_err());
        assert!(validate_sei(&[200,1,1,201,1,2,0x80]).is_ok());
    }
    fn submit_header(state: &mut State, kind: u32, data: &[u8], escaped: bool) {
        state.parameter(VAEncPackedHeaderParameterBuffer { type_: kind, bit_length: data.len() as u32 * 8, has_emulation_bytes: u8::from(escaped), ..Default::default() }).unwrap();
        state.data(data).unwrap();
    }
    fn config() -> EncConfig { EncConfig { codec: ENC_H264, width: 640, height: 360, bit_depth: 8, idr_period: 120, h264_profile: 100, h264_level: 40, cabac: true, num_refs: 1, qp_i: 26, qp_p: 26, fps: 30, ..Default::default() } }
    fn parameter_sets(cfg: &EncConfig, qp: i32) -> Vec<u8> {
        let defaults = nvrm::video::enc::packed::PackedDefaults::for_config(cfg, qp).unwrap();
        ParameterSets::new(ENC_H264).complete_unrequested(cfg, false, false, 0, qp, Some(&defaults)).unwrap()
    }
    fn initial_qp(sets: &ParameterSets, cfg: &EncConfig) -> i32 {
        match sets.syntax_for_picture(cfg, 0).unwrap() { PackedSyntax::H264 { pps, .. } => pps.pic_init_qp_minus26 + 26, _ => unreachable!() }
    }
    #[test]
    fn failed_picture_keeps_last_successful_parameter_semantics() {
        let cfg = config();
        let mut state = State::new(ENC_H264, VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE);
        submit_header(&mut state, 1, &parameter_sets(&cfg, 26), true);
        state.finish(&cfg, PackedPicture::H264 { frame_num: 0, poc: 0 }, 0, 26).unwrap(); state.commit();
        state.begin(); submit_header(&mut state, 1, &parameter_sets(&cfg, 31), true);
        assert!(state.parameter(VAEncPackedHeaderParameterBuffer { type_: 3, bit_length: 8, ..Default::default() }).is_err());
        assert!(state.finish(&cfg, PackedPicture::H264 { frame_num: 1, poc: 2 }, 0, 26).is_err());
        state.begin(); assert_eq!(initial_qp(&state.sets, &cfg), 26);
        submit_header(&mut state, 1, &parameter_sets(&cfg, 31), true);
        let prepared = state.finish(&cfg, PackedPicture::H264 { frame_num: 1, poc: 2 }, 0, 31).unwrap();
        match prepared.syntax.unwrap() { PackedSyntax::H264 { pps, .. } => assert_eq!(pps.pic_init_qp_minus26, 5), _ => unreachable!() }
        state.invalidate(); state.begin(); assert_eq!(initial_qp(&state.sets, &cfg), 26);
    }
    #[test]
    fn misc_capability_consumes_modern_raw_sei_and_raw_start_code_payload() {
        let mut state = State::new(ENC_H264, VA_ENC_PACKED_HEADER_MISC);
        submit_header(&mut state, 4, &[0,0,1,6,200,4,0,0,1,0x33,0x80], false);
        let headers = state.finish(&config(), PackedPicture::H264 { frame_num: 0, poc: 0 }, 0, 26).unwrap();
        assert_eq!(headers.units.len(), 1);
        assert!(nal_units(&headers.units[0].bytes, true, 4, true, None).is_ok());
        state.begin(); state.parameter(VAEncPackedHeaderParameterBuffer { type_: 4, bit_length: 40, ..Default::default() }).unwrap();
        assert!(state.data(&[0,0,1,9,0x10]).is_err());
    }
    #[test]
    fn independent_sequence_and_picture_masks_generate_only_the_other_class() {
        let cfg = config(); let bytes = parameter_sets(&cfg, 26);
        let units = nal_units(&bytes, true, 1, true, None).unwrap();
        let sps = &units.iter().find(|u| u.bytes[4] & 31 == 7).unwrap().bytes;
        let pps = &units.iter().find(|u| u.bytes[4] & 31 == 8).unwrap().bytes;
        let mut sequence = State::new(ENC_H264, VA_ENC_PACKED_HEADER_SEQUENCE);
        let mut p = VAEncPictureParameterBufferH264::default(); p.pic_init_qp = 31;
        p.chroma_qp_index_offset = 3; p.second_chroma_qp_index_offset = -2;
        unsafe { p.pic_fields.bits.set_entropy_coding_mode_flag(1); p.pic_fields.bits.set_transform_8x8_mode_flag(1); p.pic_fields.bits.set_deblocking_filter_control_present_flag(1); }
        sequence.parameters.h264_picture = Some(p); submit_header(&mut sequence, 1, sps, true);
        let headers = sequence.finish(&cfg, PackedPicture::H264 { frame_num: 0, poc: 0 }, 0, 31).unwrap();
        match headers.syntax.unwrap() { PackedSyntax::H264 { pps, .. } => { assert_eq!(pps.pic_init_qp_minus26, 5); assert_eq!((pps.chroma_qp_index_offset, pps.second_chroma_qp_index_offset), (3, -2)); }, _ => unreachable!() }
        let mut picture = State::new(ENC_H264, VA_ENC_PACKED_HEADER_PICTURE);
        let mut s = VAEncSequenceParameterBufferH264::default(); s.level_idc = 40; s.picture_width_in_mbs = 40; s.picture_height_in_mbs = 23; s.max_num_ref_frames = 1; s.frame_cropping_flag = 1; s.frame_crop_bottom_offset = 4;
        unsafe { s.seq_fields.bits.set_chroma_format_idc(1); s.seq_fields.bits.set_frame_mbs_only_flag(1); s.seq_fields.bits.set_direct_8x8_inference_flag(1); }
        s.vui_parameters_present_flag = 1; s.aspect_ratio_idc = 255; s.sar_width = 4; s.sar_height = 3;
        unsafe { s.vui_fields.bits.set_aspect_ratio_info_present_flag(1); }
        picture.parameters.h264_sequence = Some(s); submit_header(&mut picture, 2, pps, true);
        let headers = picture.finish(&cfg, PackedPicture::H264 { frame_num: 0, poc: 0 }, 0, 26).unwrap();
        match headers.syntax.unwrap() { PackedSyntax::H264 { sps, .. } => { assert_eq!(sps.log2_max_frame_num_minus4, 0); assert_eq!((sps.vui.aspect_ratio_idc, sps.vui.sar), (Some(255), [4, 3])); }, _ => unreachable!() }
    }
    #[test]
    fn unescaped_sps_timing_does_not_split_at_payload_start_code_bytes() {
        use nvrm::video::enc::packed::PackedDefaults;
        let cfg = config();
        let mut defaults = PackedDefaults::for_config(&cfg, 26).unwrap();
        if let PackedDefaults::H264 { sps, .. } = &mut defaults { sps.pic_order_cnt_type = 2; sps.vui.timing = Some((64, 3840, true)); }
        let mut generated = ParameterSets::new(ENC_H264);
        let bytes = generated.complete_unrequested(&cfg, false, false, 0, 26, Some(&defaults)).unwrap();
        let units = nal_units(&bytes, true, 1, true, None).unwrap();
        let mut raw = Vec::new();
        for unit in units {
            raw.extend_from_slice(&[0, 0, 0, 1]);
            let mut zeros = 0;
            let begin = raw.len();
            for byte in unit.bytes[4..].iter().copied() {
                if zeros >= 2 && byte == 3 { zeros = 0; continue; }
                raw.push(byte); zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
            if raw[begin] & 31 == 7 { assert!(raw[begin..].windows(3).any(|v| v == [0, 0, 1])); }
        }
        let mut state = State::new(ENC_H264, VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE);
        submit_header(&mut state, 1, &raw, false);
        let headers = state.finish(&cfg, PackedPicture::H264 { frame_num: 0, poc: 0 }, 0, 26).unwrap();
        assert_eq!(headers.units.len(), 2);
        match headers.syntax.unwrap() { PackedSyntax::H264 { sps, .. } => assert_eq!(sps.vui.timing, Some((64, 3840, true))), _ => unreachable!() }
    }
    #[test]
    fn nonreference_picture_is_rejected_only_when_client_owns_frame_numbers() {
        let cfg = config();
        let mut state = State::new(ENC_H264, VA_ENC_PACKED_HEADER_RAW_DATA);
        state.reference = false;
        submit_header(&mut state, 4, &[0,0,1,6,200,1,0x31,0x80], true);
        assert!(!state.finish(&cfg, PackedPicture::H264 { frame_num: 1, poc: 1 }, 0, 26).unwrap().client_parameters);
        state.begin(); state.reference = false;
        submit_header(&mut state, 4, &parameter_sets(&cfg, 26), true);
        assert_eq!(state.finish(&cfg, PackedPicture::H264 { frame_num: 1, poc: 1 }, 0, 26).err(), Some(UNIMPL));
    }
}
