// SPDX-License-Identifier: MIT
//! H.264 parameter sets and slice headers (ITU-T H.264 7.3), written for
//! the encoder's fixed choices: progressive, POC type 2 (output order is
//! decode order), one reference frame, constant QP, no reordering.
//!
//! VA drivers append the slice data to the packed slice header and copy
//! the packed SPS/PPS as they are.

pub struct BitWriter {
    buf: Vec<u8>,
    cur: u64,
    nbits: u32,
    total: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        BitWriter { buf: Vec::new(), cur: 0, nbits: 0, total: 0 }
    }

    pub fn u(&mut self, bits: u32, v: u32) {
        for i in (0..bits).rev() {
            self.cur = (self.cur << 1) | ((v >> i) & 1) as u64;
            self.nbits += 1;
            self.total += 1;
            if self.nbits == 8 {
                self.buf.push(self.cur as u8);
                self.cur = 0;
                self.nbits = 0;
            }
        }
    }

    pub fn flag(&mut self, b: bool) {
        self.u(1, b as u32);
    }

    /// Exp-Golomb, unsigned.
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0);
        for i in (0..len).rev() {
            self.u(1, ((x >> i) & 1) as u32);
        }
    }

    /// Exp-Golomb, signed.
    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 });
    }

    pub fn bit_len(&self) -> usize {
        self.total
    }

    /// rbsp_trailing_bits, then the bytes.
    pub fn finish_rbsp(mut self) -> Vec<u8> {
        self.u(1, 1);
        while self.nbits != 0 {
            self.u(1, 0);
        }
        self.buf
    }

    /// The bytes, the last one padded with zeros (bit_len() says how many count).
    pub fn finish_bits(mut self) -> Vec<u8> {
        let total = self.total;
        while self.nbits != 0 {
            self.u(1, 0);
        }
        self.total = total;
        self.buf
    }
}

/// Start code, NAL header, payload with emulation prevention.
pub fn nal(ref_idc: u8, nal_type: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, (ref_idc << 5) | nal_type];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    ConstrainedBaseline,
    Main,
    High,
}

pub struct Params {
    pub profile: Profile,
    pub level_idc: u8,
    pub mb_w: u32,
    pub mb_h: u32,
    pub crop_right: u32,
    pub crop_bottom: u32,
    pub fps: u32,
    pub qp: u8,
    /// CABAC entropy coding (Main/High); otherwise CAVLC, which the iMac
    /// decodes about 40% faster (measured: 5 ms vs 9 ms for a ~200 KB frame).
    pub cabac: bool,
    pub log2_max_frame_num: u32,
}

pub fn sps(p: &Params) -> Vec<u8> {
    let mut w = BitWriter::new();
    let (profile_idc, constraints) = match p.profile {
        Profile::ConstrainedBaseline => (66, 0b1100_0000),
        Profile::Main => (77, 0),
        Profile::High => (100, 0),
    };
    w.u(8, profile_idc);
    w.u(8, constraints);
    w.u(8, p.level_idc as u32);
    w.ue(0); // seq_parameter_set_id
    if p.profile == Profile::High {
        w.ue(1); // chroma_format_idc 4:2:0
        w.ue(0); // bit_depth_luma_minus8
        w.ue(0); // bit_depth_chroma_minus8
        w.flag(false); // qpprime_y_zero_transform_bypass_flag
        w.flag(false); // seq_scaling_matrix_present_flag
    }
    w.ue(p.log2_max_frame_num - 4);
    w.ue(2); // pic_order_cnt_type
    w.ue(1); // max_num_ref_frames
    w.flag(false); // gaps_in_frame_num_value_allowed_flag
    w.ue(p.mb_w - 1);
    w.ue(p.mb_h - 1);
    w.flag(true); // frame_mbs_only_flag
    w.flag(true); // direct_8x8_inference_flag
    let crop = p.crop_right != 0 || p.crop_bottom != 0;
    w.flag(crop);
    if crop {
        w.ue(0);
        w.ue(p.crop_right / 2);
        w.ue(0);
        w.ue(p.crop_bottom / 2);
    }
    w.flag(true); // vui_parameters_present_flag
    w.flag(false); // aspect_ratio_info_present_flag
    w.flag(false); // overscan_info_present_flag
    w.flag(true); // video_signal_type_present_flag
    w.u(3, 5); // video_format: unspecified
    w.flag(false); // video_full_range_flag: limited
    w.flag(true); // colour_description_present_flag
    w.u(8, 1); // colour_primaries BT.709
    w.u(8, 1); // transfer_characteristics BT.709
    w.u(8, 1); // matrix_coefficients BT.709
    w.flag(false); // chroma_loc_info_present_flag
    w.flag(true); // timing_info_present_flag
    w.u(32, 1); // num_units_in_tick
    w.u(32, 2 * p.fps); // time_scale
    w.flag(false); // fixed_frame_rate_flag
    w.flag(false); // nal_hrd_parameters_present_flag
    w.flag(false); // vcl_hrd_parameters_present_flag
    w.flag(false); // pic_struct_present_flag
    w.flag(true); // bitstream_restriction_flag
    w.flag(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0); // max_bytes_per_pic_denom
    w.ue(0); // max_bits_per_mb_denom
    w.ue(15); // log2_max_mv_length_horizontal
    w.ue(15); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames: the decoder outputs at once
    w.ue(1); // max_dec_frame_buffering
    nal(3, 7, &w.finish_rbsp())
}

pub fn pps(p: &Params) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.flag(p.cabac); // entropy_coding_mode_flag
    w.flag(false); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.flag(false); // weighted_pred_flag
    w.u(2, 0); // weighted_bipred_idc
    w.se(p.qp as i32 - 26); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.flag(true); // deblocking_filter_control_present_flag
    w.flag(false); // constrained_intra_pred_flag
    w.flag(false); // redundant_pic_cnt_present_flag
    if p.profile == Profile::High {
        w.flag(true); // transform_8x8_mode_flag
        w.flag(false); // pic_scaling_matrix_present_flag
        w.se(0); // second_chroma_qp_index_offset
    }
    nal(3, 8, &w.finish_rbsp())
}

/// A slice header as a packed header: (bytes, bit length). The driver
/// appends the slice data.
pub fn slice_header(p: &Params, first_mb: u32, idr: bool, frame_num: u32, idr_pic_id: u16) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    // NAL header: IDR (type 5) or non-IDR reference slice (type 1).
    w.u(32, 1);
    w.u(8, if idr { 0x65 } else { 0x41 });
    w.ue(first_mb);
    w.ue(if idr { 2 } else { 0 }); // slice_type I or P
    w.ue(0); // pic_parameter_set_id
    w.u(p.log2_max_frame_num, frame_num);
    if idr {
        w.ue(idr_pic_id as u32);
    } else {
        w.flag(false); // num_ref_idx_active_override_flag
        w.flag(false); // ref_pic_list_modification_flag_l0
    }
    // dec_ref_pic_marking (every picture is a reference)
    if idr {
        w.flag(false); // no_output_of_prior_pics_flag
        w.flag(false); // long_term_reference_flag
    } else {
        w.flag(false); // adaptive_ref_pic_marking_mode_flag
    }
    if p.cabac && !idr {
        w.ue(0); // cabac_init_idc
    }
    w.se(0); // slice_qp_delta
    w.ue(0); // disable_deblocking_filter_idc
    w.se(0); // slice_alpha_c0_offset_div2
    w.se(0); // slice_beta_offset_div2
    let bits = w.bit_len();
    (w.finish_bits(), bits)
}
