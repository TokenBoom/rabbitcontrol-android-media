#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! H.264 / HEVC Annex-B NAL unit & AV1 OBU inspector for MediaCodec CSD extraction,
//! IDR detection, and dynamic resolution tracking.

/// Parsed summary of a single H.264 Annex-B access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnitInfo {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub has_idr: bool,
    pub has_vcl: bool,
}

impl AccessUnitInfo {
    pub fn has_csd(&self) -> bool {
        self.sps.is_some() && self.pps.is_some()
    }
}

/// Parsed summary of a single HEVC (H.265) Annex-B access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcAccessUnitInfo {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub has_idr: bool,
    pub has_vcl: bool,
}

impl HevcAccessUnitInfo {
    pub fn has_csd(&self) -> bool {
        self.vps.is_some() && self.sps.is_some() && self.pps.is_some()
    }

    #[allow(dead_code)]
    pub fn combined_csd0(&self) -> Option<Vec<u8>> {
        let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) else {
            return None;
        };
        let mut out = Vec::with_capacity(vps.len() + sps.len() + pps.len());
        out.extend_from_slice(vps);
        out.extend_from_slice(sps);
        out.extend_from_slice(pps);
        Some(out)
    }
}

fn split_annexb_nals(data: &[u8]) -> Vec<(usize, usize)> {
    let len = data.len();
    let mut i = 0usize;
    let mut nal_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cur_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 4 <= len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = cur_start {
                if start < i {
                    nal_ranges.push((start, i));
                }
            }
            cur_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let Some(start) = cur_start {
        if start < len {
            nal_ranges.push((start, len));
        }
    }
    nal_ranges
}

/// Inspects an Annex-B byte stream and extracts the first SPS/PPS (including start code
/// `00 00 00 01` as expected by Android MediaCodec `csd-0` / `csd-1`) plus IDR/VCL flags.
pub fn inspect_annexb(data: &[u8]) -> AccessUnitInfo {
    let mut info = AccessUnitInfo {
        sps: None,
        pps: None,
        has_idr: false,
        has_vcl: false,
    };

    for (start, end) in split_annexb_nals(data) {
        let nal = &data[start..end];
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        match nal_type {
            1..=4 => {
                info.has_vcl = true;
            }
            5 => {
                info.has_idr = true;
                info.has_vcl = true;
            }
            7 => {
                if info.sps.is_none() {
                    let mut buf = Vec::with_capacity(4 + nal.len());
                    buf.extend_from_slice(&[0, 0, 0, 1]);
                    buf.extend_from_slice(nal);
                    info.sps = Some(buf);
                }
            }
            8 if info.pps.is_none() => {
                let mut buf = Vec::with_capacity(4 + nal.len());
                buf.extend_from_slice(&[0, 0, 0, 1]);
                buf.extend_from_slice(nal);
                info.pps = Some(buf);
            }
            _ => {}
        }
    }
    info
}

/// Inspects an HEVC Annex-B byte stream and extracts VPS/SPS/PPS plus IRAP/VCL flags.
pub fn inspect_hevc_annexb(data: &[u8]) -> HevcAccessUnitInfo {
    let mut info = HevcAccessUnitInfo {
        vps: None,
        sps: None,
        pps: None,
        has_idr: false,
        has_vcl: false,
    };

    for (start, end) in split_annexb_nals(data) {
        let nal = &data[start..end];
        if nal.len() < 2 {
            continue;
        }
        let nal_type = (nal[0] >> 1) & 0x3F;
        match nal_type {
            0..=15 => {
                info.has_vcl = true;
            }
            16..=21 => {
                info.has_idr = true;
                info.has_vcl = true;
            }
            22..=31 => {
                info.has_vcl = true;
            }
            32 => {
                if info.vps.is_none() {
                    let mut buf = Vec::with_capacity(4 + nal.len());
                    buf.extend_from_slice(&[0, 0, 0, 1]);
                    buf.extend_from_slice(nal);
                    info.vps = Some(buf);
                }
            }
            33 => {
                if info.sps.is_none() {
                    let mut buf = Vec::with_capacity(4 + nal.len());
                    buf.extend_from_slice(&[0, 0, 0, 1]);
                    buf.extend_from_slice(nal);
                    info.sps = Some(buf);
                }
            }
            34 if info.pps.is_none() => {
                let mut buf = Vec::with_capacity(4 + nal.len());
                buf.extend_from_slice(&[0, 0, 0, 1]);
                buf.extend_from_slice(nal);
                info.pps = Some(buf);
            }
            _ => {}
        }
    }
    info
}

/// Zero-allocation Annex-B keyframe codec classifier used to guard against cross-codec
/// transition bleed (H.264 <-> HEVC) and silent runtime encoder fallback.
///
/// Classification rules (strictly fail-open `None` on ambiguous / CSD-less / synthetic buffers):
/// - H.264: SPS (7) + PPS (8) + IDR (5) with `forbidden_zero_bit == 0`.
/// - HEVC: SPS (33) + PPS (34) + IRAP (16..=21) with `forbidden_zero_bit == 0` and
///   `nuh_temporal_id_plus1 != 0` (VPS 32 is optional because some Android OEM encoders omit it).
/// - Returns `None` if neither or both match.
pub fn detect_keyframe_codec(data: &[u8]) -> Option<rc_encode::Codec> {
    let len = data.len();
    let mut i = 0usize;
    let mut cur_start: Option<usize> = None;

    let mut h264_sps = false;
    let mut h264_pps = false;
    let mut h264_idr = false;
    let mut hevc_sps = false;
    let mut hevc_pps = false;
    let mut hevc_irap = false;

    let mut inspect_nal = |nal: &[u8]| {
        if nal.is_empty() || (nal[0] & 0x80) != 0 {
            return;
        }
        match nal[0] & 0x1F {
            5 => h264_idr = true,
            7 => h264_sps = true,
            8 => h264_pps = true,
            _ => {}
        }
        if nal.len() >= 2 && (nal[1] & 0x07) != 0 {
            match (nal[0] >> 1) & 0x3F {
                16..=21 => hevc_irap = true,
                33 => hevc_sps = true,
                34 => hevc_pps = true,
                _ => {}
            }
        }
    };

    while i < len {
        let sc_len = if i + 4 <= len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = cur_start {
                if start < i {
                    inspect_nal(&data[start..i]);
                }
            }
            cur_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let Some(start) = cur_start {
        if start < len {
            inspect_nal(&data[start..len]);
        }
    }

    let is_h264 = h264_sps && h264_pps && h264_idr;
    let is_hevc = hevc_sps && hevc_pps && hevc_irap;
    match (is_hevc, is_h264) {
        (true, false) => Some(rc_encode::Codec::Hevc),
        (false, true) => Some(rc_encode::Codec::H264),
        _ => None,
    }
}

/// Parsed summary of a single AV1 temporal unit (OBU stream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1TemporalUnitInfo {
    pub sequence_header: Option<Vec<u8>>,
    pub dimensions: Option<(u32, u32)>,
    pub has_frame: bool,
}

fn strip_annexb_start_code(nal: &[u8]) -> &[u8] {
    if nal.starts_with(&[0, 0, 0, 1]) {
        &nal[4..]
    } else if nal.starts_with(&[0, 0, 1]) {
        &nal[3..]
    } else {
        nal
    }
}

fn strip_emulation_prevention(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len());
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = 7 - (self.bit_pos & 7);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some((byte >> bit_idx) & 1)
    }

    fn read_bool(&mut self) -> Option<bool> {
        self.read_bit().map(|b| b != 0)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut acc = 0u32;
        for _ in 0..n {
            acc = (acc << 1) | u32::from(self.read_bit()?);
        }
        Some(acc)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        let end = self.bit_pos.checked_add(n)?;
        if end > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let suffix = if zeros == 0 {
            0
        } else {
            self.read_bits(zeros as u8)?
        };
        ((1u64 << zeros) - 1)
            .checked_add(u64::from(suffix))
            .and_then(|v| u32::try_from(v).ok())
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        if k == u32::MAX {
            return None;
        }
        let k = k as i64;
        Some(if k % 2 == 1 {
            ((k + 1) / 2) as i32
        } else {
            -((k / 2) as i32)
        })
    }

    fn read_uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.read_bit()? == 0 {
            leading_zeros = leading_zeros.saturating_add(1);
            if leading_zeros > 32 {
                return None;
            }
        }
        if leading_zeros >= 32 {
            return Some(u32::MAX);
        }
        let value = self.read_bits(leading_zeros as u8)?;
        let base = (1u32 << leading_zeros) - 1;
        value.checked_add(base)
    }
}

/// Parses coded pixel dimensions `(width, height)` from an H.264 SPS NAL unit (with or without
/// Annex-B start code). Returns `None` if malformed or unsupported (e.g. scaling matrices).
pub fn h264_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];
    let nal = strip_annexb_start_code(sps_nal);
    let body = strip_emulation_prevention(nal.get(1..)?);
    let mut r = BitReader::new(&body);

    let profile_idc = r.read_bits(8)? as u8;
    let _constraint_flags = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.ue()?;

    let mut chroma_format_idc = 1u32;
    if HIGH_PROFILES.contains(&profile_idc) {
        chroma_format_idc = r.ue()?;
        let mut separate_colour_planes = false;
        if chroma_format_idc == 3 {
            separate_colour_planes = r.read_bool()?;
        }
        if separate_colour_planes {
            chroma_format_idc = 0;
        }
        let _bit_depth_luma = r.ue()?;
        let _bit_depth_chroma = r.ue()?;
        let _qp_prime_bypass = r.read_bool()?;
        if r.read_bool()? {
            return None;
        }
    }

    let _log2_max_frame_num = r.ue()?;
    let pic_order_cnt_type = r.ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb = r.ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = r.read_bool()?;
        let _offset_to_non_ref_pic = r.se()?;
        let _offset_to_top_bottom = r.se()?;
        let cycle = r.ue()?;
        for _ in 0..cycle {
            let _offset_for_ref = r.se()?;
        }
    }

    let _max_num_ref_frames = r.ue()?;
    let _gaps_in_frame_num = r.read_bool()?;
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only_flag = r.read_bool()?;
    if !frame_mbs_only_flag {
        let _mb_adaptive = r.read_bool()?;
    }
    let _direct_8x8 = r.read_bool()?;
    let frame_cropping_flag = r.read_bool()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag {
        (r.ue()?, r.ue()?, r.ue()?, r.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let frame_mbs_only = u32::from(frame_mbs_only_flag);
    let width_mbs = u64::from(pic_width_in_mbs_minus1) + 1;
    let height_map = u64::from(pic_height_in_map_units_minus1) + 1;
    let crop_unit_y_factor = 2 - frame_mbs_only;
    let (crop_unit_x, crop_unit_y) = match chroma_format_idc {
        1 => (2u64, 2 * u64::from(crop_unit_y_factor)),
        2 => (2, u64::from(crop_unit_y_factor)),
        _ => (1, u64::from(crop_unit_y_factor)),
    };

    let width = width_mbs
        .checked_mul(16)?
        .checked_sub(u64::from(crop_left) * crop_unit_x)?
        .checked_sub(u64::from(crop_right) * crop_unit_x)?;
    let height = height_map
        .checked_mul(16 * u64::from(crop_unit_y_factor))?
        .checked_sub(u64::from(crop_top) * crop_unit_y)?
        .checked_sub(u64::from(crop_bottom) * crop_unit_y)?;

    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    (width >= 2 && height >= 2).then_some((width, height))
}

/// Parses coded pixel dimensions `(width, height)` from an HEVC SPS NAL unit (with or without
/// Annex-B start code). Returns `None` if malformed.
pub fn hevc_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    let nal = strip_annexb_start_code(sps_nal);
    let body = strip_emulation_prevention(nal.get(2..)?);
    let mut r = BitReader::new(&body);

    let _sps_vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let _temporal_id_nesting = r.read_bool()?;

    // profile_tier_level(1, max_sub_layers_minus1): 96 bits general PTL
    r.skip_bits(96)?;
    if max_sub_layers_minus1 > 0 {
        let mut sub_profile = [false; 6];
        let mut sub_level = [false; 6];
        for i in 0..max_sub_layers_minus1 {
            sub_profile[i] = r.read_bool()?;
            sub_level[i] = r.read_bool()?;
        }
        for _ in max_sub_layers_minus1..8 {
            r.skip_bits(2)?;
        }
        for i in 0..max_sub_layers_minus1 {
            if sub_profile[i] {
                r.skip_bits(88)?;
            }
            if sub_level[i] {
                r.skip_bits(8)?;
            }
        }
    }

    let _sps_id = r.ue()?;
    let mut chroma_format_idc = r.ue()?;
    if chroma_format_idc == 3 && r.read_bool()? {
        chroma_format_idc = 0;
    }
    let pic_width = u64::from(r.ue()?);
    let pic_height = u64::from(r.ue()?);
    let conformance_window_flag = r.read_bool()?;
    let (win_left, win_right, win_top, win_bottom) = if conformance_window_flag {
        (r.ue()?, r.ue()?, r.ue()?, r.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let (sub_width_c, sub_height_c) = match chroma_format_idc {
        1 => (2u64, 2u64),
        2 => (2, 1),
        _ => (1, 1),
    };
    let width = pic_width
        .checked_sub(u64::from(win_left) * sub_width_c)?
        .checked_sub(u64::from(win_right) * sub_width_c)?;
    let height = pic_height
        .checked_sub(u64::from(win_top) * sub_height_c)?
        .checked_sub(u64::from(win_bottom) * sub_height_c)?;

    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    (width >= 2 && height >= 2).then_some((width, height))
}

fn read_leb128(input: &[u8]) -> Option<(u32, usize)> {
    let mut value = 0u64;
    for (idx, &byte) in input.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (idx * 7);
        if (byte & 0x80) == 0 {
            let v32 = u32::try_from(value).ok()?;
            return Some((v32, idx + 1));
        }
    }
    None
}

/// Parses `max_frame_width` and `max_frame_height` from an AV1 `OBU_SEQUENCE_HEADER` payload.
pub fn parse_av1_sequence_header_dimensions(payload: &[u8]) -> Option<(u32, u32)> {
    let mut br = BitReader::new(payload);
    let seq_profile = br.read_bits(3)? as u8;
    if seq_profile > 2 {
        return None;
    }
    let _still_picture = br.read_bool()?;
    let reduced_still_picture_header = br.read_bool()?;

    if reduced_still_picture_header {
        let _seq_level_idx_0 = br.read_bits(5)?;
    } else {
        let timing_info_present_flag = br.read_bool()?;
        let mut decoder_model_info_present_flag = false;
        let mut buffer_delay_length_minus_1 = 0u8;
        if timing_info_present_flag {
            let _num_units_in_display_tick = br.read_bits(32)?;
            let _time_scale = br.read_bits(32)?;
            let equal_picture_interval = br.read_bool()?;
            if equal_picture_interval {
                let _num_ticks_per_picture_minus_1 = br.read_uvlc()?;
            }
            decoder_model_info_present_flag = br.read_bool()?;
            if decoder_model_info_present_flag {
                buffer_delay_length_minus_1 = br.read_bits(5)? as u8;
                let _num_units_in_decoding_tick = br.read_bits(32)?;
                let _buffer_removal_time_length_minus_1 = br.read_bits(5)?;
                let _frame_presentation_time_length_minus_1 = br.read_bits(5)?;
            }
        }
        let initial_display_delay_present_flag = br.read_bool()?;
        let operating_points_cnt_minus_1 = br.read_bits(5)? as u8;
        for _ in 0..=operating_points_cnt_minus_1 {
            let _operating_point_idc = br.read_bits(12)?;
            let level_idx = br.read_bits(5)? as u8;
            if level_idx > 7 {
                let _tier = br.read_bits(1)?;
            }
            if decoder_model_info_present_flag && br.read_bool()? {
                let n = buffer_delay_length_minus_1 + 1;
                let _decoder_buffer_delay = br.read_bits(n)?;
                let _encoder_buffer_delay = br.read_bits(n)?;
                let _low_delay_mode_flag = br.read_bool()?;
            }
            if initial_display_delay_present_flag && br.read_bool()? {
                let _op_delay_minus_1 = br.read_bits(4)?;
            }
        }
    }

    let frame_width_bits_minus_1 = br.read_bits(4)? as u8;
    let frame_height_bits_minus_1 = br.read_bits(4)? as u8;
    let max_frame_width = br.read_bits(frame_width_bits_minus_1 + 1)?.checked_add(1)?;
    let max_frame_height = br
        .read_bits(frame_height_bits_minus_1 + 1)?
        .checked_add(1)?;
    (max_frame_width >= 2 && max_frame_height >= 2).then_some((max_frame_width, max_frame_height))
}

/// Inspects an AV1 OBU temporal unit for `OBU_SEQUENCE_HEADER` bytes, dimensions, and frame OBUs.
pub fn inspect_av1_obus(data: &[u8]) -> Av1TemporalUnitInfo {
    const OBU_SEQUENCE_HEADER: u8 = 1;
    const OBU_FRAME_HEADER: u8 = 3;
    const OBU_TILE_GROUP: u8 = 4;
    const OBU_FRAME: u8 = 6;
    const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;

    let mut info = Av1TemporalUnitInfo {
        sequence_header: None,
        dimensions: None,
        has_frame: false,
    };

    let mut pos = 0usize;
    while pos < data.len() {
        let header = data[pos];
        if (header & 0x80) != 0 {
            break;
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;

        let mut cursor = pos + 1;
        if has_extension {
            if cursor >= data.len() {
                break;
            }
            cursor += 1;
        }

        let (payload_start, payload_end) = if has_size_field {
            let Some((size_u32, leb_len)) = read_leb128(&data[cursor..]) else {
                break;
            };
            let start = cursor + leb_len;
            let Some(end) = start.checked_add(size_u32 as usize) else {
                break;
            };
            if end > data.len() {
                break;
            }
            (start, end)
        } else {
            (cursor, data.len())
        };

        match obu_type {
            OBU_SEQUENCE_HEADER => {
                if info.sequence_header.is_none() {
                    info.sequence_header = Some(data[pos..payload_end].to_vec());
                    info.dimensions =
                        parse_av1_sequence_header_dimensions(&data[payload_start..payload_end]);
                }
            }
            OBU_FRAME_HEADER | OBU_TILE_GROUP | OBU_FRAME | OBU_REDUNDANT_FRAME_HEADER => {
                info.has_frame = true;
            }
            _ => {}
        }
        pos = payload_end;
    }

    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sps_pps_and_idr_from_annexb() {
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28]);
        au.extend_from_slice(&[0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        let info = inspect_annexb(&au);
        assert!(info.has_idr);
        assert!(info.has_vcl);
        assert_eq!(
            info.sps.as_deref(),
            Some(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28][..])
        );
        assert_eq!(
            info.pps.as_deref(),
            Some(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80][..])
        );
    }

    #[test]
    fn distinguishes_p_frame_and_garbage() {
        let p_frame = [0, 0, 0, 1, 0x41, 0x9A, 0x22];
        let info = inspect_annexb(&p_frame);
        assert!(!info.has_idr);
        assert!(info.has_vcl);
        assert!(!info.has_csd());

        let fake_payload = b"FAKE_FRAME_DATA_12345";
        let fake = inspect_annexb(fake_payload);
        assert!(!fake.has_idr);
        assert!(!fake.has_vcl);
        assert!(!fake.has_csd());
    }

    #[test]
    fn parses_hevc_vps_sps_pps_and_idr() {
        let mut au = Vec::new();
        // VPS (32 << 1 = 0x40), SPS (33 << 1 = 0x42), PPS (34 << 1 = 0x44), IDR_W_RADL (19 << 1 = 0x26)
        au.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC0]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF]);
        let info = inspect_hevc_annexb(&au);
        assert!(info.has_idr);
        assert!(info.has_vcl);
        assert!(info.has_csd());
        assert!(info.combined_csd0().is_some());
    }

    struct BitWriter {
        bytes: Vec<u8>,
        bit_len: usize,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bit_len: 0,
            }
        }

        fn push_bit(&mut self, bit: u8) {
            if self.bit_len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if bit != 0 {
                let idx = self.bit_len / 8;
                let shift = 7 - (self.bit_len % 8);
                self.bytes[idx] |= 1 << shift;
            }
            self.bit_len += 1;
        }

        fn push_bits(&mut self, val: u32, n: u8) {
            for i in (0..n).rev() {
                self.push_bit(((val >> i) & 1) as u8);
            }
        }

        fn push_ue(&mut self, val: u32) {
            let v = val + 1;
            let bits = 32 - v.leading_zeros();
            for _ in 1..bits {
                self.push_bit(0);
            }
            self.push_bits(v, bits as u8);
        }
    }

    fn build_h264_sps(width_mbs: u32, height_mbs: u32, crop_bottom: u32) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.push_bits(66, 8); // Baseline
        bw.push_bits(0, 8);
        bw.push_bits(40, 8);
        bw.push_ue(0); // sps_id
        bw.push_ue(0); // log2_max_frame_num_minus4
        bw.push_ue(2); // pic_order_cnt_type
        bw.push_ue(1); // max_num_ref_frames
        bw.push_bit(0); // gaps
        bw.push_ue(width_mbs - 1);
        bw.push_ue(height_mbs - 1);
        bw.push_bit(1); // frame_mbs_only
        bw.push_bit(1); // direct_8x8
        if crop_bottom > 0 {
            bw.push_bit(1);
            bw.push_ue(0);
            bw.push_ue(0);
            bw.push_ue(0);
            bw.push_ue(crop_bottom);
        } else {
            bw.push_bit(0);
        }
        let mut nal = vec![0, 0, 0, 1, 0x67];
        nal.extend_from_slice(&bw.bytes);
        nal
    }

    fn build_hevc_sps(width: u32, height: u32, crop_bottom: u32) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.push_bits(0, 4); // vps_id
        bw.push_bits(0, 3); // max_sub_layers_minus1 = 0
        bw.push_bit(1); // temporal_id_nesting
        for _ in 0..12 {
            bw.push_bits(0, 8); // 96-bit general profile_tier_level
        }
        bw.push_ue(0); // sps_id
        bw.push_ue(1); // chroma_format_idc = 1 (4:2:0)
        bw.push_ue(width);
        bw.push_ue(height);
        if crop_bottom > 0 {
            bw.push_bit(1);
            bw.push_ue(0);
            bw.push_ue(0);
            bw.push_ue(0);
            bw.push_ue(crop_bottom);
        } else {
            bw.push_bit(0);
        }
        let mut nal = vec![0, 0, 0, 1, 0x42, 0x01];
        nal.extend_from_slice(&bw.bytes);
        nal
    }

    fn build_av1_seq_obu(width: u32, height: u32) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.push_bits(0, 3); // seq_profile = 0
        bw.push_bit(0); // still_picture
        bw.push_bit(1); // reduced_still_picture_header
        bw.push_bits(8, 5); // seq_level_idx_0
        bw.push_bits(11, 4); // frame_width_bits_minus_1 = 11 (12 bits)
        bw.push_bits(11, 4); // frame_height_bits_minus_1 = 11 (12 bits)
        bw.push_bits(width - 1, 12);
        bw.push_bits(height - 1, 12);
        let payload = bw.bytes;
        let mut obu = vec![(1u8 << 3) | 0x02]; // OBU_SEQUENCE_HEADER + has_size_field
        obu.push(payload.len() as u8);
        obu.extend_from_slice(&payload);
        obu
    }

    #[test]
    fn parses_h264_and_hevc_sps_dimensions_with_cropping() {
        let h264 = build_h264_sps(120, 68, 4); // 1920x1088 cropped by 8 -> 1920x1080
        assert_eq!(h264_sps_dimensions(&h264), Some((1920, 1080)));
        assert_eq!(h264_sps_dimensions(&h264[4..]), Some((1920, 1080)));

        let hevc = build_hevc_sps(2560, 1448, 4); // 2560x1448 cropped by 8 -> 2560x1440
        assert_eq!(hevc_sps_dimensions(&hevc), Some((2560, 1440)));
    }

    #[test]
    fn parses_av1_sequence_header_dimensions_and_detects_change() {
        let mut tu1 = build_av1_seq_obu(1920, 1080);
        tu1.extend_from_slice(&[(6u8 << 3) | 0x02, 2, 0xAA, 0xBB]); // OBU_FRAME
        let info1 = inspect_av1_obus(&tu1);
        assert_eq!(info1.dimensions, Some((1920, 1080)));
        assert!(info1.has_frame);
        assert!(info1.sequence_header.is_some());

        let mut tu2 = build_av1_seq_obu(2560, 1440);
        tu2.extend_from_slice(&[(6u8 << 3) | 0x02, 2, 0xCC, 0xDD]);
        let info2 = inspect_av1_obus(&tu2);
        assert_eq!(info2.dimensions, Some((2560, 1440)));
        assert_ne!(info1.sequence_header, info2.sequence_header);
    }

    #[test]
    fn detect_keyframe_codec_classifies_h264_hevc_and_fails_open() {
        // H.264 4-byte start code: SPS(0x67) + PPS(0x68) + IDR(0x65)
        let h264_4b = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0, 0, 0, 1, 0x65,
            0x88, 0x84,
        ];
        assert_eq!(
            detect_keyframe_codec(&h264_4b),
            Some(rc_encode::Codec::H264)
        );

        // H.264 3-byte start code
        let h264_3b = [
            0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xCE, 0, 0, 1, 0x65, 0x88,
        ];
        assert_eq!(
            detect_keyframe_codec(&h264_3b),
            Some(rc_encode::Codec::H264)
        );

        // HEVC with VPS(0x40) + SPS(0x42) + PPS(0x44) + IDR_W_RADL(0x26)
        let hevc_full = [
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0, 0, 0, 1, 0x42, 0x01, 0x01, 0, 0, 0, 1, 0x44, 0x01,
            0xC1, 0, 0, 0, 1, 0x26, 0x01, 0xAF,
        ];
        assert_eq!(
            detect_keyframe_codec(&hevc_full),
            Some(rc_encode::Codec::Hevc)
        );

        // HEVC without VPS (OEM encoder omitting VPS): SPS(0x42) + PPS(0x44) + IDR_N_LP(0x28)
        let hevc_no_vps = [
            0, 0, 1, 0x42, 0x01, 0x01, 0, 0, 1, 0x44, 0x01, 0xC1, 0, 0, 1, 0x28, 0x01, 0xAF,
        ];
        assert_eq!(
            detect_keyframe_codec(&hevc_no_vps),
            Some(rc_encode::Codec::Hevc)
        );

        // Corrupted forbidden_zero_bit == 1 must be ignored -> fail-open None
        let bad_forbidden = [
            0, 0, 0, 1, 0xE7, 0x64, 0, 0, 0, 1, 0xE8, 0xEE, 0, 0, 0, 1, 0xE5,
        ];
        assert_eq!(detect_keyframe_codec(&bad_forbidden), None);

        // Synthetic / CSD-less keyframe (used by unit tests) -> fail-open None
        let synthetic_idr = [0, 0, 0, 1, 0x65, 0x01];
        assert_eq!(detect_keyframe_codec(&synthetic_idr), None);
        assert_eq!(detect_keyframe_codec(&[]), None);
    }
}
