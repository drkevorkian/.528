//! Experimental SRSV2 P-frame payload (`FR2` revision **2** legacy tuples, **4** adaptive entropy): 16×16 integer-pel MC + 8×8 residuals.
//!
//! Half-pel luma (`FR2` rev **5** explicit / **6** entropy) stores MVs in **quarter-pel units** (`±2` == half-pel).
//!
//! Chroma is predicted by copying reference U/V with integer MV (`mv/2` integer path; `mv_q/8` half-pel path).

use super::adaptive_quant::{accumulate_block_aq_wire_plane, SrsV2BlockAqWireStats};
use super::block_aq::{
    apply_qp_delta_clamped, choose_block_qp_delta, collect_p_subblock_variances,
    validate_qp_clip_range, validate_wire_qp_delta,
};
use super::context_inter_entropy::{decode_mv_context_v1_fixed, encode_mv_context_v1_fixed};
use super::dct::fdct_8x8;
use super::error::SrsV2Error;
use super::frame::{DecodedVideoFrameV2, VideoPlane, YuvFrame};
use super::inter_mv::{
    decode_mv_grid_compact, encode_mv_grid_compact, mv_compact_grid_delta_statistics,
    rans_decode_mv_bytes, rans_encode_mv_bytes, MV_PREDICTION_MODE_LABEL,
};
use super::intra_codec::{decode_residual_block_8x8, encode_residual_block_8x8, quantize};
use super::limits::{MAX_FRAME_PAYLOAD_BYTES, MAX_MOTION_VECTOR_PELS};
use super::model::{PixelFormat, VideoSequenceHeaderV2};
use super::motion_search::{pick_mv, sad_16x16, sample_u8_plane, SrsV2MotionEncodeStats};
use super::rate_control::{
    rdo_lambda_effective, ResidualEncodeStats, ResidualEntropy, SrsV2BlockAqMode,
    SrsV2CoeffLayoutMode, SrsV2EncodeSettings, SrsV2EntropyModelMode, SrsV2InterPartitionMode,
    SrsV2InterSyntaxMode, SrsV2ResidualContextMode, SrsV2ResidualTokenMode, SrsV2SubpelMode,
    SrsV2TransformGroupingMode,
};
use super::rdo::{
    choose_best_inter_mode_candidate, estimate_mv_delta_wire_bytes,
    p_subblock_skip_residual_is_rdo_cheaper, rdo_fast_enabled, RdoModeDecisionStats, RdoStats,
};
use super::residual_context_entropy::ResidualContextModel;
use super::residual_entropy::{
    decode_p_residual_chunk, decode_p_residual_chunk_compact_v33,
    decode_p_residual_chunk_compact_v35, decode_p_residual_chunk_strict_rev30,
    decode_p_residual_chunk_strict_rev37, encode_p_residual_chunk_compact_v33_wire,
    encode_p_residual_chunk_compact_v35_wire, encode_p_residual_chunk_with_opts,
    BlockResidualCoding, PResidualChunkEncodeOpts, PResidualChunkKind, ResidualPlane,
};
use super::residual_tokens::residual_token_model;
use super::subpel::{
    refine_half_pel_center, sad_16x16_qpel, sample_luma_bilinear_qpel, validate_mv_qpel_halfgrid,
};
use libsrs_bitio::RansModel;

pub const FRAME_PAYLOAD_MAGIC_P: [u8; 4] = [b'F', b'R', b'2', 2];
pub const FRAME_PAYLOAD_MAGIC_P_ENTROPY: [u8; 4] = [b'F', b'R', b'2', 4];
/// Half-pel P-frame, tuple residuals (same layout as rev **2** after MV width).
pub const FRAME_PAYLOAD_MAGIC_P_SUBPEL: [u8; 4] = [b'F', b'R', b'2', 5];
/// Half-pel P-frame, adaptive residual chunks (same layout as rev **4** after MV width).
pub const FRAME_PAYLOAD_MAGIC_P_SUBPEL_ENTROPY: [u8; 4] = [b'F', b'R', b'2', 6];
/// Integer MV P-frame + adaptive residuals + per-chunk **`qp_delta`** (clip range after base QP).
pub const FRAME_PAYLOAD_MAGIC_P_BLOCK_AQ: [u8; 4] = [b'F', b'R', b'2', 8];
/// Half-pel P-frame + adaptive residuals + per-chunk **`qp_delta`**.
pub const FRAME_PAYLOAD_MAGIC_P_SUBPEL_BLOCK_AQ: [u8; 4] = [b'F', b'R', b'2', 9];
/// P-frame **compact** MV deltas (`FR2` rev **15**).
pub const FRAME_PAYLOAD_MAGIC_P_COMPACT: [u8; 4] = [b'F', b'R', b'2', 15];
/// P-frame **entropy-coded** MV section (`FR2` rev **17**).
pub const FRAME_PAYLOAD_MAGIC_P_INTER_ENTROPY: [u8; 4] = [b'F', b'R', b'2', 17];
/// P-frame **context entropy V1** MV section (`FR2` rev **23**).
pub const FRAME_PAYLOAD_MAGIC_P_INTER_ENTROPY_CTX_V1: [u8; 4] = [b'F', b'R', b'2', 23];
/// **`P`** ContextV1 MV + strict residual ContextV1 (`FR2` rev **30**).
pub const FRAME_PAYLOAD_MAGIC_P_RESIDUAL_CTX_V1: [u8; 4] = [b'F', b'R', b'2', 30];
/// Fixed-grid **`P`** with [`crate::srsv2::rate_control::SrsV2CoeffLayoutMode::CompactV1`] luma residual chunks (`FR2` rev **33**):
/// [`crate::srsv2::residual_entropy::TAG_P_RESIDUAL_COMPACT_V1`] chunks use [`crate::srsv2::transform_layout`] scan + compact bitmap (**Tx8×8**).
pub const FRAME_PAYLOAD_MAGIC_P_RESIDUAL_COMPACT_V1: [u8; 4] = [b'F', b'R', b'2', 33];
/// Fixed-grid **`P`** [`SrsV2CoeffLayoutMode::CompactV1`] with **transform grouping** per **8×8** luma residual chunk (`FR2` rev **35**).
///
/// Emitted only when [`crate::srsv2::rate_control::SrsV2EncodeSettings::transform_grouping_mode`] is not [`SrsV2TransformGroupingMode::Legacy8x8`].
/// Chunks use [`crate::srsv2::residual_entropy::TAG_P_RESIDUAL_TRANSFORM_GROUP_V35`].
pub const FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TRANSFORM_GROUP_V35: [u8; 4] = [b'F', b'R', b'2', 35];
/// Fixed-grid **`P`** with mandatory [`crate::srsv2::residual_entropy::TAG_RESIDUAL_TOKEN_V3`] luma residual tails (`FR2` rev **37**).
///
/// Emitted only when [`crate::srsv2::rate_control::SrsV2EncodeSettings::residual_token_mode`] is [`SrsV2ResidualTokenMode::TokenV2`],
/// [`crate::srsv2::rate_control::SrsV2EncodeSettings::residual_entropy`] is adaptive (**`Auto`**/**`Rans`**), and the frame is not on the rev **33**/**35**/**30** strict residual paths.
pub const FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TOKEN_V2_REV37: [u8; 4] = [b'F', b'R', b'2', 37];

/// One macroblock worth of P residuals (MV stored separately for compact modes).
#[derive(Clone)]
pub(crate) struct PMacroblockEncoded {
    pub mvx_q: i32,
    pub mvy_q: i32,
    pub pattern: u8,
    pub residual_entries: Vec<(i8, Vec<u8>)>,
}

impl PMacroblockEncoded {
    #[allow(dead_code)] // Used by tooling / benchmarks for residual vs MV accounting.
    pub(crate) fn residual_payload_bytes(&self) -> usize {
        self.residual_entries.iter().map(|(_, c)| c.len()).sum()
    }
}

/// Default skip threshold when [`SrsV2EncodeSettings::enable_skip_blocks`] is true (Y only).
const SKIP_ABS_THRESH: i16 = 6;

/// [`FR2` rev **15**/**17**] flags byte after `base_qp` (only low 3 bits defined).
const P_INTER_FLAG_SUBPEL: u8 = 1;
const P_INTER_FLAG_BLOCK_AQ: u8 = 2;
const P_INTER_FLAG_ENTROPY_RESIDUAL: u8 = 4;
/// Rev **33**/**35**/**37** (when set): motion vectors use the entropy MV section (`sym_count` + blob) instead of raw compact deltas.
const P_INTER_FLAG_ENTROPY_MV: u8 = 8;
/// Rev **37** only (with [`P_INTER_FLAG_ENTROPY_MV`]): MV blob is [`super::context_inter_entropy::decode_mv_context_v1_fixed`]; when clear, static MV rANS is used.
const P_INTER_FLAG_MV_CONTEXT_V1: u8 = 16;

fn mb_luma_sad_with_mv_q(
    cur: &VideoPlane<u8>,
    refp: &VideoPlane<u8>,
    mb_x: u32,
    mb_y: u32,
    mvx_q: i32,
    mvy_q: i32,
    use_subpel: bool,
) -> u32 {
    if use_subpel {
        sad_16x16_qpel(cur, refp, mb_x, mb_y, mvx_q, mvy_q)
    } else {
        sad_16x16(cur, refp, mb_x, mb_y, mvx_q / 4, mvy_q / 4)
    }
}

fn p_mb_residual_wire_bytes(mb: &PMacroblockEncoded, block_aq_wire: bool) -> u64 {
    let mut n = 1_u64;
    for (_qp_delta, chunk) in &mb.residual_entries {
        if block_aq_wire {
            n += 1;
        }
        n += 4 + chunk.len() as u64;
    }
    n
}

fn validate_mv(mvx: i16, mvy: i16) -> Result<(), SrsV2Error> {
    if mvx.abs() > MAX_MOTION_VECTOR_PELS || mvy.abs() > MAX_MOTION_VECTOR_PELS {
        return Err(SrsV2Error::CorruptedMotionVector);
    }
    Ok(())
}

pub(crate) fn copy_chroma_mb8_qpel(
    ref_plane: &VideoPlane<u8>,
    out: &mut VideoPlane<u8>,
    mb_x: u32,
    mb_y: u32,
    mvx_q: i32,
    mvy_q: i32,
) {
    let mvxc = mvx_q / 8;
    let mvyc = mvy_q / 8;
    let base_x = (mb_x * 8) as i32;
    let base_y = (mb_y * 8) as i32;
    for ry in 0..8 {
        for rx in 0..8 {
            let sx = base_x + rx as i32 + mvxc;
            let sy = base_y + ry as i32 + mvyc;
            let v = sample_u8_plane(ref_plane, sx, sy);
            let ox = (mb_x * 8) as usize + rx;
            let oy = (mb_y * 8) as usize + ry;
            if ox < out.width as usize && oy < out.height as usize {
                out.samples[oy * out.stride + ox] = v;
            }
        }
    }
}

pub(crate) fn copy_chroma_mb8(
    ref_plane: &VideoPlane<u8>,
    out: &mut VideoPlane<u8>,
    mb_x: u32,
    mb_y: u32,
    mvx: i16,
    mvy: i16,
) {
    let mvxc = (mvx as i32) / 2;
    let mvyc = (mvy as i32) / 2;
    let base_x = (mb_x * 8) as i32;
    let base_y = (mb_y * 8) as i32;
    for ry in 0..8 {
        for rx in 0..8 {
            let sx = base_x + rx as i32 + mvxc;
            let sy = base_y + ry as i32 + mvyc;
            let v = sample_u8_plane(ref_plane, sx, sy);
            let ox = (mb_x * 8) as usize + rx;
            let oy = (mb_y * 8) as usize + ry;
            if ox < out.width as usize && oy < out.height as usize {
                out.samples[oy * out.stride + ox] = v;
            }
        }
    }
}

fn read_u32(data: &[u8], cur: &mut usize) -> Result<u32, SrsV2Error> {
    if data.len().saturating_sub(*cur) < 4 {
        return Err(SrsV2Error::Truncated);
    }
    let v = u32::from_le_bytes([data[*cur], data[*cur + 1], data[*cur + 2], data[*cur + 3]]);
    *cur += 4;
    Ok(v)
}

fn read_i16(data: &[u8], cur: &mut usize) -> Result<i16, SrsV2Error> {
    if data.len().saturating_sub(*cur) < 2 {
        return Err(SrsV2Error::Truncated);
    }
    let v = i16::from_le_bytes([data[*cur], data[*cur + 1]]);
    *cur += 2;
    Ok(v)
}

fn read_i32(data: &[u8], cur: &mut usize) -> Result<i32, SrsV2Error> {
    if data.len().saturating_sub(*cur) < 4 {
        return Err(SrsV2Error::Truncated);
    }
    let v = i32::from_le_bytes([data[*cur], data[*cur + 1], data[*cur + 2], data[*cur + 3]]);
    *cur += 4;
    Ok(v)
}

fn read_u8(data: &[u8], cur: &mut usize) -> Result<u8, SrsV2Error> {
    if *cur >= data.len() {
        return Err(SrsV2Error::Truncated);
    }
    let v = data[*cur];
    *cur += 1;
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
fn encode_p_subblock_residual_chunk(
    cur_pixels: &[[i16; 8]; 8],
    spatial_residual: &[[i16; 8]; 8],
    qf_tx8x8: &[i16; 64],
    eff_qp: i16,
    settings: &SrsV2EncodeSettings,
    rans_model: &RansModel,
    ctx_model: Option<&ResidualContextModel>,
    luma_nz_grid: &mut [bool],
    luma_grid_bw: usize,
    mbx: u32,
    mby: u32,
    si: usize,
    strict_rev30_residual: bool,
    residual_encode_stats: Option<&mut ResidualEncodeStats>,
) -> Result<(Vec<u8>, PResidualChunkKind), SrsV2Error> {
    let bx = (mbx * 2 + (si as u32 % 2)) as usize;
    let by = (mby * 2 + (si as u32 / 2)) as usize;
    let idx_b = by * luma_grid_bw + bx;

    if matches!(settings.coeff_layout_mode, SrsV2CoeffLayoutMode::CompactV1) {
        if settings.transform_grouping_mode == SrsV2TransformGroupingMode::Legacy8x8 {
            let wire = encode_p_residual_chunk_compact_v33_wire(
                qf_tx8x8,
                settings,
                residual_encode_stats,
            )?;
            let nz_ac = qf_tx8x8.iter().skip(1).any(|&v| v != 0);
            luma_nz_grid[idx_b] = nz_ac;
            return Ok((wire, PResidualChunkKind::CompactCoeffV1));
        }
        let (wire, nz_ac) = encode_p_residual_chunk_compact_v35_wire(
            cur_pixels,
            spatial_residual,
            eff_qp,
            settings,
            residual_encode_stats,
        )?;
        luma_nz_grid[idx_b] = nz_ac;
        return Ok((wire, PResidualChunkKind::CompactCoeffV1));
    }

    let left_nz = bx > 0 && luma_nz_grid[idx_b - 1];
    let above_nz = by > 0 && luma_nz_grid[idx_b - luma_grid_bw];
    let opts = PResidualChunkEncodeOpts {
        residual_context_mode: settings.residual_context_mode,
        residual_token_mode: settings.residual_token_mode,
        context_model: ctx_model,
        plane: ResidualPlane::Y,
        left_neighbor_nonzero: left_nz,
        above_neighbor_nonzero: above_nz,
        strict_fr2_rev30_residual: strict_rev30_residual,
    };
    let (c, k) = encode_p_residual_chunk_with_opts(
        qf_tx8x8,
        settings.residual_entropy,
        rans_model,
        &opts,
        residual_encode_stats,
    )?;
    let nz_ac = qf_tx8x8.iter().skip(1).any(|&v| v != 0);
    luma_nz_grid[idx_b] = nz_ac;
    Ok((c, k))
}

#[inline]
fn mark_p_subblock_luma_nz(
    luma_nz_grid: &mut [bool],
    luma_grid_bw: usize,
    mbx: u32,
    mby: u32,
    si: usize,
    nz_ac: bool,
) {
    let bx = (mbx * 2 + (si as u32 % 2)) as usize;
    let by = (mby * 2 + (si as u32 / 2)) as usize;
    let idx_b = by * luma_grid_bw + bx;
    luma_nz_grid[idx_b] = nz_ac;
}

#[allow(clippy::too_many_arguments)]
fn encode_p_macroblock(
    cur: &YuvFrame,
    reference: &YuvFrame,
    mbx: u32,
    mby: u32,
    mb_cols: u32,
    mvx_q: i32,
    mvy_q: i32,
    use_subpel: bool,
    allow_skip: bool,
    qp: u8,
    block_aq_wire: bool,
    sub_vars: &[u32],
    median_var: u64,
    settings: &SrsV2EncodeSettings,
    rans_model: &RansModel,
    stats: &mut Option<&mut ResidualEncodeStats>,
    ms: &mut SrsV2MotionEncodeStats,
    block_wire_acc: &mut Option<&mut SrsV2BlockAqWireStats>,
    ctx_model: Option<&ResidualContextModel>,
    luma_nz_grid: &mut [bool],
    luma_grid_bw: usize,
    strict_rev30_residual: bool,
) -> Result<PMacroblockEncoded, SrsV2Error> {
    let mvx_i = (mvx_q / 4) as i16;
    let mvy_i = (mvy_q / 4) as i16;
    let mut pattern = 0_u8;
    let mut residual_entries: Vec<(i8, Vec<u8>)> = Vec::new();

    let sub_offsets = [(0_u32, 0_u32), (8, 0), (0, 8), (8, 8)];
    for (si, &(dx, dy)) in sub_offsets.iter().enumerate() {
        let mut cur_px = [[0_i16; 8]; 8];
        let mut blk = [[0_i16; 8]; 8];
        let mut max_abs = 0_i16;
        for row in 0..8 {
            for col in 0..8 {
                let lx = mbx * 16 + dx + col;
                let ly = mby * 16 + dy + row;
                let cx = cur.y.samples[ly as usize * cur.y.stride + lx as usize] as i16;
                cur_px[row as usize][col as usize] = cx;
                let pred = if use_subpel {
                    sample_luma_bilinear_qpel(&reference.y, lx as i32, ly as i32, mvx_q, mvy_q)
                        as i16
                } else {
                    let rx = lx as i32 + mvx_i as i32;
                    let ry = ly as i32 + mvy_i as i32;
                    sample_u8_plane(&reference.y, rx, ry) as i16
                };
                let d = cx - pred;
                blk[row as usize][col as usize] = d;
                max_abs = max_abs.max(d.abs());
            }
        }
        let idx = ((mby * mb_cols + mbx) * 4 + si as u32) as usize;
        let qp_delta = if block_aq_wire {
            let bv = sub_vars[idx];
            choose_block_qp_delta(
                bv,
                median_var,
                settings.aq_strength,
                settings.min_block_qp_delta,
                settings.max_block_qp_delta,
            )
        } else {
            0_i8
        };
        if block_aq_wire {
            validate_wire_qp_delta(qp_delta)?;
        }
        let eff_qp_u8 = if block_aq_wire {
            apply_qp_delta_clamped(qp, qp_delta, settings.min_qp, settings.max_qp)
        } else {
            qp
        };
        let eff_i = eff_qp_u8.max(1) as i16;

        if allow_skip && max_abs <= SKIP_ABS_THRESH {
            if rdo_fast_enabled(settings.rdo_mode) {
                let (chunk, kind) =
                    if matches!(settings.residual_entropy, ResidualEntropy::Explicit) {
                        let mut linear = [0_i16; 64];
                        for r in 0..8 {
                            for c in 0..8 {
                                linear[r * 8 + c] = blk[r][c];
                            }
                        }
                        let f = fdct_8x8(&linear);
                        let qf = quantize(&f, eff_i);
                        let mut c = Vec::new();
                        encode_residual_block_8x8(&blk, eff_i, &mut c)?;
                        mark_p_subblock_luma_nz(
                            luma_nz_grid,
                            luma_grid_bw,
                            mbx,
                            mby,
                            si,
                            qf.iter().skip(1).any(|&v| v != 0),
                        );
                        (c, None)
                    } else {
                        let mut linear = [0_i16; 64];
                        for r in 0..8 {
                            for c in 0..8 {
                                linear[r * 8 + c] = blk[r][c];
                            }
                        }
                        let f = fdct_8x8(&linear);
                        let qf = quantize(&f, eff_i);
                        let rs = stats.as_mut().map(|slot| &mut **slot);
                        let (c, k) = encode_p_subblock_residual_chunk(
                            &cur_px,
                            &blk,
                            &qf,
                            eff_i,
                            settings,
                            rans_model,
                            ctx_model,
                            luma_nz_grid,
                            luma_grid_bw,
                            mbx,
                            mby,
                            si,
                            strict_rev30_residual,
                            rs,
                        )?;
                        (c, Some(k))
                    };
                let wire_res = (4 + chunk.len()) as i64 + if block_aq_wire { 1 } else { 0 };
                let lam = rdo_lambda_effective(settings, qp);
                ms.rdo.candidates_tested += 2;
                ms.rdo.estimated_bits_used_for_decision = ms
                    .rdo
                    .estimated_bits_used_for_decision
                    .saturating_add(wire_res.max(0) as u64);
                if p_subblock_skip_residual_is_rdo_cheaper(max_abs, lam, wire_res) {
                    pattern |= 1 << si;
                    ms.skip_subblocks += 1;
                    ms.rdo.skip_decisions += 1;
                    ms.rdo.no_residual_decisions += 1;
                    mark_p_subblock_luma_nz(luma_nz_grid, luma_grid_bw, mbx, mby, si, false);
                    continue;
                }
                ms.rdo.residual_decisions += 1;
                if matches!(settings.residual_entropy, ResidualEntropy::Explicit) {
                    if let Some(s) = stats.as_mut() {
                        s.p_explicit_chunks += 1;
                    }
                } else if let Some(k) = kind {
                    if let Some(s) = stats.as_mut() {
                        match k {
                            PResidualChunkKind::LegacyTuple => s.p_explicit_chunks += 1,
                            PResidualChunkKind::Adaptive(BlockResidualCoding::ExplicitTuples) => {
                                s.p_explicit_chunks += 1;
                            }
                            PResidualChunkKind::Adaptive(BlockResidualCoding::RansV1) => {
                                s.p_rans_chunks += 1;
                            }
                            PResidualChunkKind::Adaptive(BlockResidualCoding::ContextRansV1) => {
                                s.p_rans_chunks += 1;
                            }
                            PResidualChunkKind::Adaptive(
                                BlockResidualCoding::TokenV2StructuredV3,
                            ) => {
                                s.p_rans_chunks += 1;
                            }
                            PResidualChunkKind::CompactCoeffV1 => {}
                        }
                    }
                }
                if block_aq_wire {
                    if let Some(acc) = block_wire_acc.as_mut() {
                        let pos = u32::from(qp_delta > 0);
                        let neg = u32::from(qp_delta < 0);
                        let zero = u32::from(qp_delta == 0);
                        accumulate_block_aq_wire_plane(
                            acc,
                            1,
                            u64::from(eff_qp_u8),
                            eff_qp_u8,
                            eff_qp_u8,
                            pos,
                            neg,
                            zero,
                        );
                    }
                    residual_entries.push((qp_delta, chunk));
                } else {
                    residual_entries.push((0, chunk));
                }
                continue;
            }
            pattern |= 1 << si;
            ms.skip_subblocks += 1;
            mark_p_subblock_luma_nz(luma_nz_grid, luma_grid_bw, mbx, mby, si, false);
            continue;
        }

        let chunk = if matches!(settings.residual_entropy, ResidualEntropy::Explicit) {
            let mut linear = [0_i16; 64];
            for r in 0..8 {
                for c in 0..8 {
                    linear[r * 8 + c] = blk[r][c];
                }
            }
            let f = fdct_8x8(&linear);
            let qf = quantize(&f, eff_i);
            let mut c = Vec::new();
            encode_residual_block_8x8(&blk, eff_i, &mut c)?;
            mark_p_subblock_luma_nz(
                luma_nz_grid,
                luma_grid_bw,
                mbx,
                mby,
                si,
                qf.iter().skip(1).any(|&v| v != 0),
            );
            if let Some(s) = stats.as_mut() {
                s.p_explicit_chunks += 1;
            }
            c
        } else {
            let mut linear = [0_i16; 64];
            for r in 0..8 {
                for c in 0..8 {
                    linear[r * 8 + c] = blk[r][c];
                }
            }
            let f = fdct_8x8(&linear);
            let qf = quantize(&f, eff_i);
            let rs = stats.as_mut().map(|slot| &mut **slot);
            let (c, kind) = encode_p_subblock_residual_chunk(
                &cur_px,
                &blk,
                &qf,
                eff_i,
                settings,
                rans_model,
                ctx_model,
                luma_nz_grid,
                luma_grid_bw,
                mbx,
                mby,
                si,
                strict_rev30_residual,
                rs,
            )?;
            if let Some(s) = stats.as_mut() {
                // This branch emits the chunk; speculative RDO candidates are not counted.
                if let Some(audit) = s.legacy_residual_audit.as_mut() {
                    audit.inter_blocks += 1;
                    audit.inter_nonzero += qf.iter().filter(|&&v| v != 0).count() as u64;
                    audit.inter_chunk_bytes += c.len() as u64;
                }
                match kind {
                    PResidualChunkKind::LegacyTuple => s.p_explicit_chunks += 1,
                    PResidualChunkKind::Adaptive(BlockResidualCoding::ExplicitTuples) => {
                        s.p_explicit_chunks += 1;
                    }
                    PResidualChunkKind::Adaptive(BlockResidualCoding::RansV1) => {
                        s.p_rans_chunks += 1;
                    }
                    PResidualChunkKind::Adaptive(BlockResidualCoding::ContextRansV1) => {
                        s.p_rans_chunks += 1;
                    }
                    PResidualChunkKind::Adaptive(BlockResidualCoding::TokenV2StructuredV3) => {
                        s.p_rans_chunks += 1;
                    }
                    PResidualChunkKind::CompactCoeffV1 => {}
                }
            }
            c
        };
        if block_aq_wire {
            if let Some(acc) = block_wire_acc.as_mut() {
                let pos = u32::from(qp_delta > 0);
                let neg = u32::from(qp_delta < 0);
                let zero = u32::from(qp_delta == 0);
                accumulate_block_aq_wire_plane(
                    acc,
                    1,
                    u64::from(eff_qp_u8),
                    eff_qp_u8,
                    eff_qp_u8,
                    pos,
                    neg,
                    zero,
                );
            }
            residual_entries.push((qp_delta, chunk));
        } else {
            residual_entries.push((0, chunk));
        }
    }

    Ok(PMacroblockEncoded {
        mvx_q,
        mvy_q,
        pattern,
        residual_entries,
    })
}

fn append_p_mb_residual_body(
    out: &mut Vec<u8>,
    mb: &PMacroblockEncoded,
    block_aq_wire: bool,
) -> Result<(), SrsV2Error> {
    out.push(mb.pattern);
    for (qp_delta, chunk) in &mb.residual_entries {
        if block_aq_wire {
            out.push(*qp_delta as u8);
        }
        let len = u32::try_from(chunk.len()).map_err(|_| SrsV2Error::Overflow("chunk"))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(chunk);
    }
    Ok(())
}

/// Encode one P-frame (`FR2` rev 2 or 4). Caller must supply a valid reference of matching dimensions.
#[allow(clippy::too_many_arguments)]
pub fn encode_yuv420_p_payload(
    seq: &VideoSequenceHeaderV2,
    cur: &YuvFrame,
    reference: &YuvFrame,
    frame_index: u32,
    qp: u8,
    settings: &SrsV2EncodeSettings,
    mut stats: Option<&mut ResidualEncodeStats>,
    motion_stats: Option<&mut SrsV2MotionEncodeStats>,
    mut block_wire_acc: Option<&mut SrsV2BlockAqWireStats>,
) -> Result<Vec<u8>, SrsV2Error> {
    if seq.pixel_format != PixelFormat::Yuv420p8
        || cur.format != PixelFormat::Yuv420p8
        || reference.format != PixelFormat::Yuv420p8
    {
        return Err(SrsV2Error::Unsupported("P-frame encode requires YUV420p8"));
    }
    if seq.max_ref_frames == 0 {
        return Err(SrsV2Error::Unsupported(
            "sequence max_ref_frames must be >= 1 for P-frame",
        ));
    }
    let w = seq.width;
    let h = seq.height;
    if !w.is_multiple_of(16) || !h.is_multiple_of(16) {
        return Err(SrsV2Error::syntax(
            "P-frame prototype requires width and height divisible by 16",
        ));
    }
    if cur.y.width != w || reference.y.width != w || cur.y.height != h || reference.y.height != h {
        return Err(SrsV2Error::syntax("plane geometry mismatch"));
    }
    settings.validate_entropy_model_inter()?;
    settings.validate_partition_syntax_inter()?;
    settings.validate_residual_context_inter_residual()?;
    settings.validate_coeff_layout_settings()?;

    if let Some(ac) = stats.as_mut() {
        ac.p_rev37_residual_token_v2_wire = false;
    }

    let p_coeff_compact_v1 = matches!(settings.coeff_layout_mode, SrsV2CoeffLayoutMode::CompactV1);
    let p_rev35_compact_residuals = p_coeff_compact_v1
        && settings.transform_grouping_mode != SrsV2TransformGroupingMode::Legacy8x8;
    if p_coeff_compact_v1 {
        if matches!(settings.residual_entropy, ResidualEntropy::Explicit) {
            return Err(SrsV2Error::syntax(
                "FR2 rev33/rev35 P compact coefficients require residual_entropy Auto or Rans",
            ));
        }
        if matches!(
            settings.residual_context_mode,
            SrsV2ResidualContextMode::ContextV1
        ) {
            return Err(SrsV2Error::syntax(
                "FR2 rev33/rev35 P compact coefficients are incompatible with residual_context_mode ContextV1",
            ));
        }
        if matches!(settings.inter_syntax_mode, SrsV2InterSyntaxMode::RawLegacy) {
            return Err(SrsV2Error::syntax(
                "FR2 rev33/rev35 P compact coefficients require inter_syntax_mode CompactV1 or EntropyV1",
            ));
        }
        if matches!(settings.inter_syntax_mode, SrsV2InterSyntaxMode::EntropyV1)
            && matches!(
                settings.entropy_model_mode,
                SrsV2EntropyModelMode::ContextV1
            )
        {
            return Err(SrsV2Error::syntax(
                "FR2 rev33/rev35 P compact coefficients require entropy_model_mode StaticV1",
            ));
        }
    }

    let block_aq_wire = matches!(settings.block_aq_mode, SrsV2BlockAqMode::BlockDelta)
        && matches!(
            settings.residual_entropy,
            ResidualEntropy::Auto | ResidualEntropy::Rans
        );
    if matches!(settings.block_aq_mode, SrsV2BlockAqMode::BlockDelta)
        && matches!(settings.residual_entropy, ResidualEntropy::Explicit)
    {
        return Err(SrsV2Error::syntax(
            "block AQ (FR2 rev 8/9) requires adaptive residual entropy (Auto or Rans)",
        ));
    }

    if settings.inter_partition_mode != SrsV2InterPartitionMode::Fixed16x16 {
        if p_coeff_compact_v1 {
            return Err(SrsV2Error::syntax(
                "FR2 rev33/rev35 P compact coefficients require inter_partition_mode Fixed16x16",
            ));
        }
        if matches!(settings.inter_syntax_mode, SrsV2InterSyntaxMode::RawLegacy) {
            return Err(SrsV2Error::syntax(
                "variable inter partitions require compact or entropy inter syntax (FR2 rev15+); raw legacy cannot represent partitioned MV",
            ));
        }
        return super::p_var_partition::encode_yuv420_p_payload_var_partition(
            seq,
            cur,
            reference,
            frame_index,
            qp,
            settings,
            stats,
            motion_stats,
            block_wire_acc,
        );
    }

    let p_rev37_token_v2 = matches!(
        settings.residual_token_mode,
        SrsV2ResidualTokenMode::TokenV2
    ) && !p_rev35_compact_residuals
        && !p_coeff_compact_v1
        && !matches!(
            settings.residual_context_mode,
            SrsV2ResidualContextMode::ContextV1
        )
        && matches!(
            settings.residual_entropy,
            ResidualEntropy::Auto | ResidualEntropy::Rans
        );
    if let Some(ac) = stats.as_mut() {
        ac.p_rev37_residual_token_v2_wire = p_rev37_token_v2;
    }

    let radius = settings.clamped_motion_search_radius();
    let mb_cols = w / 16;
    let mb_rows = h / 16;
    let allow_skip = settings.enable_skip_blocks;

    let mut motion_discard = SrsV2MotionEncodeStats::default();
    let ms = match motion_stats {
        Some(r) => r,
        None => &mut motion_discard,
    };
    ms.motion_search_mode = settings.motion_search_mode;
    ms.sad_evaluations = 0;
    ms.skip_subblocks = 0;
    ms.nonzero_motion_macroblocks = 0;
    ms.sum_mv_l1 = 0;
    ms.inter_mv = Default::default();
    ms.rdo = Default::default();
    let use_subpel = matches!(settings.subpel_mode, SrsV2SubpelMode::HalfPel);
    ms.subpel_enabled = use_subpel;
    ms.subpel_blocks_tested = 0;
    ms.subpel_blocks_selected = 0;
    ms.additional_subpel_evaluations = 0;
    ms.sum_abs_frac_qpel = 0;
    ms.partition = crate::srsv2::motion_search::SrsV2PartitionEncodeStats {
        inter_partition_mode_label: "fixed16x16",
        partition_16x16_count: (mb_cols as u64).saturating_mul(mb_rows as u64),
        ..Default::default()
    };

    let sub_vars = if block_aq_wire {
        collect_p_subblock_variances(&cur.y, mb_cols, mb_rows)
    } else {
        Vec::new()
    };
    let median_var = if block_aq_wire {
        let mut s = sub_vars.clone();
        s.sort_unstable();
        let mid = s.len() / 2;
        if s.is_empty() {
            0_u64
        } else if s.len().is_multiple_of(2) {
            (s[mid - 1] as u64 + s[mid] as u64) / 2
        } else {
            s[mid] as u64
        }
    } else {
        0_u64
    };

    let rans_model = residual_token_model();
    let ctx_model_storage = if matches!(
        settings.residual_context_mode,
        SrsV2ResidualContextMode::ContextV1
    ) {
        Some(ResidualContextModel::new())
    } else {
        None
    };
    let ctx_ref = ctx_model_storage.as_ref();
    let block_bw_luma = (mb_cols * 2) as usize;
    let mut luma_nz_grid = vec![false; block_bw_luma.saturating_mul(mb_rows as usize * 2)];
    let strict_rev30_residual = matches!(
        settings.residual_context_mode,
        SrsV2ResidualContextMode::ContextV1
    );

    let n_mb = (mb_cols as usize).saturating_mul(mb_rows as usize);
    let mut me_mvs: Vec<(i32, i32)> = Vec::with_capacity(n_mb);
    for mby in 0..mb_rows {
        for mbx in 0..mb_cols {
            let mut mb_evals = 0_u64;
            let mv_me = if use_subpel {
                let (ix, iy) = pick_mv(
                    settings.motion_search_mode,
                    &cur.y,
                    &reference.y,
                    mbx,
                    mby,
                    radius,
                    settings.early_exit_sad_threshold,
                    Some(&mut mb_evals),
                );
                ms.sad_evaluations += mb_evals;
                let mut ev = 0_u64;
                let mut tested = 0_u64;
                let sub_r = settings.clamped_subpel_refinement_radius();
                let (qx, qy) = refine_half_pel_center(
                    &cur.y,
                    &reference.y,
                    mbx,
                    mby,
                    ix,
                    iy,
                    sub_r,
                    &mut ev,
                    &mut tested,
                );
                validate_mv_qpel_halfgrid(qx, qy)?;
                ms.additional_subpel_evaluations += ev;
                ms.subpel_blocks_tested += tested;
                if qx != ix as i32 * 4 || qy != iy as i32 * 4 {
                    ms.subpel_blocks_selected += 1;
                }
                let fx = qx.rem_euclid(4) as u32;
                let fy = qy.rem_euclid(4) as u32;
                ms.sum_abs_frac_qpel += (fx + fy) as u64;
                (qx, qy)
            } else {
                let (mvx, mvy) = pick_mv(
                    settings.motion_search_mode,
                    &cur.y,
                    &reference.y,
                    mbx,
                    mby,
                    radius,
                    settings.early_exit_sad_threshold,
                    Some(&mut mb_evals),
                );
                ms.sad_evaluations += mb_evals;
                (mvx as i32 * 4, mvy as i32 * 4)
            };
            me_mvs.push(mv_me);
        }
    }

    let lam_mv = if rdo_fast_enabled(settings.rdo_mode) {
        rdo_lambda_effective(settings, qp)
    } else {
        0
    };
    let mut grid_pred: Vec<(i32, i32)> = vec![(0, 0); n_mb];
    let mut mbs: Vec<PMacroblockEncoded> = Vec::with_capacity(n_mb);
    for mby in 0..mb_rows {
        for mbx in 0..mb_cols {
            let idx = (mby * mb_cols + mbx) as usize;
            let mv_me = me_mvs[idx];
            let mv_use = if rdo_fast_enabled(settings.rdo_mode) {
                let sad_me = mb_luma_sad_with_mv_q(
                    &cur.y,
                    &reference.y,
                    mbx,
                    mby,
                    mv_me.0,
                    mv_me.1,
                    use_subpel,
                );
                let sad_z = mb_luma_sad_with_mv_q(&cur.y, &reference.y, mbx, mby, 0, 0, use_subpel);
                let cost_me = estimate_mv_delta_wire_bytes(
                    settings.inter_syntax_mode,
                    use_subpel,
                    mbx,
                    mby,
                    mb_cols,
                    &grid_pred,
                    mv_me,
                );
                let cost_z = estimate_mv_delta_wire_bytes(
                    settings.inter_syntax_mode,
                    use_subpel,
                    mbx,
                    mby,
                    mb_cols,
                    &grid_pred,
                    (0, 0),
                );
                let mut rdo_mv = RdoStats::default();
                let dec = choose_best_inter_mode_candidate(
                    lam_mv,
                    &[(sad_z, cost_z), (sad_me, cost_me)],
                    Some(&mut rdo_mv),
                )
                .expect("two MV RDO candidates");
                rdo_mv.merge_into_bench(&mut ms.rdo);
                let mut mode_mv = RdoModeDecisionStats::default();
                mode_mv.record_inter_mv_pick(dec.chosen_index == 0);
                mode_mv.merge_into_bench(&mut ms.rdo);
                if dec.chosen_index == 0 {
                    (0, 0)
                } else {
                    mv_me
                }
            } else {
                mv_me
            };
            grid_pred[idx] = mv_use;

            let enc = encode_p_macroblock(
                cur,
                reference,
                mbx,
                mby,
                mb_cols,
                mv_use.0,
                mv_use.1,
                use_subpel,
                allow_skip,
                qp,
                block_aq_wire,
                &sub_vars,
                median_var,
                settings,
                &rans_model,
                &mut stats,
                ms,
                &mut block_wire_acc,
                ctx_ref,
                &mut luma_nz_grid,
                block_bw_luma,
                strict_rev30_residual,
            )?;
            mbs.push(enc);
        }
    }

    ms.nonzero_motion_macroblocks =
        mbs.iter().filter(|m| m.mvx_q != 0 || m.mvy_q != 0).count() as u32;
    ms.sum_mv_l1 = mbs
        .iter()
        .map(|m| ((m.mvx_q.unsigned_abs() + m.mvy_q.unsigned_abs()) / 4) as u64)
        .sum();

    let entropy_residual = matches!(
        settings.residual_entropy,
        ResidualEntropy::Auto | ResidualEntropy::Rans
    );

    let mut out = Vec::new();
    match settings.inter_syntax_mode {
        SrsV2InterSyntaxMode::RawLegacy => {
            let magic = match (use_subpel, block_aq_wire) {
                (true, true) => FRAME_PAYLOAD_MAGIC_P_SUBPEL_BLOCK_AQ,
                (false, true) => FRAME_PAYLOAD_MAGIC_P_BLOCK_AQ,
                (true, false) => match settings.residual_entropy {
                    ResidualEntropy::Explicit => FRAME_PAYLOAD_MAGIC_P_SUBPEL,
                    ResidualEntropy::Auto | ResidualEntropy::Rans => {
                        FRAME_PAYLOAD_MAGIC_P_SUBPEL_ENTROPY
                    }
                },
                (false, false) => match settings.residual_entropy {
                    ResidualEntropy::Explicit => FRAME_PAYLOAD_MAGIC_P,
                    ResidualEntropy::Auto | ResidualEntropy::Rans => FRAME_PAYLOAD_MAGIC_P_ENTROPY,
                },
            };
            out.extend_from_slice(&magic);
            out.extend_from_slice(&frame_index.to_le_bytes());
            out.push(qp);
            if block_aq_wire {
                validate_qp_clip_range(settings.min_qp, settings.max_qp)?;
                out.push(settings.min_qp);
                out.push(settings.max_qp);
            }
            for mb in &mbs {
                if use_subpel {
                    out.extend_from_slice(&mb.mvx_q.to_le_bytes());
                    out.extend_from_slice(&mb.mvy_q.to_le_bytes());
                } else {
                    let mvx = (mb.mvx_q / 4) as i16;
                    let mvy = (mb.mvy_q / 4) as i16;
                    out.extend_from_slice(&mvx.to_le_bytes());
                    out.extend_from_slice(&mvy.to_le_bytes());
                }
                append_p_mb_residual_body(&mut out, mb, block_aq_wire)?;
            }
        }
        SrsV2InterSyntaxMode::CompactV1 => {
            let magic = if p_rev35_compact_residuals {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TRANSFORM_GROUP_V35
            } else if p_coeff_compact_v1 {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_COMPACT_V1
            } else if p_rev37_token_v2 {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TOKEN_V2_REV37
            } else {
                FRAME_PAYLOAD_MAGIC_P_COMPACT
            };
            out.extend_from_slice(&magic);
            out.extend_from_slice(&frame_index.to_le_bytes());
            out.push(qp);
            let mut flags = 0_u8;
            if use_subpel {
                flags |= P_INTER_FLAG_SUBPEL;
            }
            if block_aq_wire {
                flags |= P_INTER_FLAG_BLOCK_AQ;
            }
            if entropy_residual {
                flags |= P_INTER_FLAG_ENTROPY_RESIDUAL;
            }
            out.push(flags);
            if block_aq_wire {
                validate_qp_clip_range(settings.min_qp, settings.max_qp)?;
                out.push(settings.min_qp);
                out.push(settings.max_qp);
            }
            let mvs: Vec<(i32, i32)> = mbs.iter().map(|m| (m.mvx_q, m.mvy_q)).collect();
            let mv_compact = encode_mv_grid_compact(&mvs, mb_cols, mb_rows);
            out.extend_from_slice(&mv_compact);
            for mb in &mbs {
                append_p_mb_residual_body(&mut out, mb, block_aq_wire)?;
            }
        }
        SrsV2InterSyntaxMode::EntropyV1 => {
            let magic_p_entropy = if p_rev35_compact_residuals {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TRANSFORM_GROUP_V35
            } else if p_coeff_compact_v1 {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_COMPACT_V1
            } else if matches!(
                settings.residual_context_mode,
                SrsV2ResidualContextMode::ContextV1
            ) {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_CTX_V1
            } else if p_rev37_token_v2 {
                FRAME_PAYLOAD_MAGIC_P_RESIDUAL_TOKEN_V2_REV37
            } else {
                match settings.entropy_model_mode {
                    SrsV2EntropyModelMode::StaticV1 => FRAME_PAYLOAD_MAGIC_P_INTER_ENTROPY,
                    SrsV2EntropyModelMode::ContextV1 => FRAME_PAYLOAD_MAGIC_P_INTER_ENTROPY_CTX_V1,
                }
            };
            out.extend_from_slice(&magic_p_entropy);
            out.extend_from_slice(&frame_index.to_le_bytes());
            out.push(qp);
            let mut flags = 0_u8;
            if use_subpel {
                flags |= P_INTER_FLAG_SUBPEL;
            }
            if block_aq_wire {
                flags |= P_INTER_FLAG_BLOCK_AQ;
            }
            if entropy_residual {
                flags |= P_INTER_FLAG_ENTROPY_RESIDUAL;
            }
            if p_coeff_compact_v1 || p_rev37_token_v2 {
                flags |= P_INTER_FLAG_ENTROPY_MV;
            }
            if p_rev37_token_v2
                && matches!(
                    settings.entropy_model_mode,
                    SrsV2EntropyModelMode::ContextV1
                )
            {
                flags |= P_INTER_FLAG_MV_CONTEXT_V1;
            }
            out.push(flags);
            if block_aq_wire {
                validate_qp_clip_range(settings.min_qp, settings.max_qp)?;
                out.push(settings.min_qp);
                out.push(settings.max_qp);
            }
            let mvs: Vec<(i32, i32)> = mbs.iter().map(|m| (m.mvx_q, m.mvy_q)).collect();
            let mv_compact = encode_mv_grid_compact(&mvs, mb_cols, mb_rows);
            let mv_blob = match settings.entropy_model_mode {
                SrsV2EntropyModelMode::StaticV1 => rans_encode_mv_bytes(&mv_compact)?,
                SrsV2EntropyModelMode::ContextV1 => {
                    encode_mv_context_v1_fixed(&mv_compact, mb_cols, mb_rows)?
                }
            };
            let sym_count = u32::try_from(mv_compact.len())
                .map_err(|_| SrsV2Error::Overflow("mv compact symbol count"))?;
            let blob_len = u32::try_from(mv_blob.len())
                .map_err(|_| SrsV2Error::Overflow("mv rans blob length"))?;
            out.extend_from_slice(&sym_count.to_le_bytes());
            out.extend_from_slice(&blob_len.to_le_bytes());
            out.extend_from_slice(&mv_blob);
            for mb in &mbs {
                append_p_mb_residual_body(&mut out, mb, block_aq_wire)?;
            }
        }
    }

    let mvs_final: Vec<(i32, i32)> = mbs.iter().map(|m| (m.mvx_q, m.mvy_q)).collect();
    let compact_tmp = encode_mv_grid_compact(&mvs_final, mb_cols, mb_rows);
    let (z0, zn, sum_abs, avg_abs) = mv_compact_grid_delta_statistics(&mvs_final, mb_cols, mb_rows);
    let residual_total: u64 = mbs
        .iter()
        .map(|mb| p_mb_residual_wire_bytes(mb, block_aq_wire))
        .sum();
    let mv_entropy_section =
        if matches!(settings.inter_syntax_mode, SrsV2InterSyntaxMode::EntropyV1) {
            let blob = match settings.entropy_model_mode {
                SrsV2EntropyModelMode::StaticV1 => rans_encode_mv_bytes(&compact_tmp)?,
                SrsV2EntropyModelMode::ContextV1 => {
                    encode_mv_context_v1_fixed(&compact_tmp, mb_cols, mb_rows)?
                }
            };
            8_u64.saturating_add(blob.len() as u64)
        } else {
            0
        };
    let (ent_ctx, ent_sym) =
        if matches!(settings.inter_syntax_mode, SrsV2InterSyntaxMode::EntropyV1) {
            let sym = compact_tmp.len() as u64;
            let ctx = match settings.entropy_model_mode {
                SrsV2EntropyModelMode::StaticV1 => 0,
                SrsV2EntropyModelMode::ContextV1 => sym,
            };
            (ctx, sym)
        } else {
            (0, 0)
        };
    ms.inter_mv.mv_prediction_mode = MV_PREDICTION_MODE_LABEL;
    ms.inter_mv.mv_raw_bytes_estimate = n_mb as u64 * if use_subpel { 8 } else { 4 };
    ms.inter_mv.mv_compact_bytes = compact_tmp.len() as u64;
    ms.inter_mv.mv_entropy_section_bytes = mv_entropy_section;
    ms.inter_mv.entropy_context_count = ent_ctx;
    ms.inter_mv.entropy_symbol_count = ent_sym;
    ms.inter_mv.mv_delta_zero_varints = z0;
    ms.inter_mv.mv_delta_nonzero_varints = zn;
    ms.inter_mv.mv_delta_sum_abs_components = sum_abs;
    ms.inter_mv.mv_delta_avg_abs = avg_abs;
    ms.inter_mv.residual_payload_bytes = residual_total;
    ms.inter_mv.inter_header_bytes = out.len() as u64 - residual_total;

    if out.len() > MAX_FRAME_PAYLOAD_BYTES {
        return Err(SrsV2Error::AllocationLimit {
            context: "encoded P-frame",
        });
    }
    if let Some(s) = stats.as_mut() {
        if matches!(
            settings.residual_context_mode,
            SrsV2ResidualContextMode::ContextV1
        ) {
            s.residual_context_enabled = true;
        }
        s.finalize_residual_context_derived();
        s.finalize_coeff_layout_derived();
        if p_rev35_compact_residuals {
            s.finalize_transform_grouping_derived();
        }
        if s.p_rev37_residual_token_v2_wire {
            s.finalize_residual_token_v2_derived();
        }
    }
    Ok(out)
}

/// Decode fixed-grid **`FR2` rev 2–9 / 15–17 / 23 / 30 / 33 / 35 / 37** **P**-frame into **reconstructed** YUV420p8 (no loop filter).
///
/// Caller applies [`crate::srsv2::frame_codec::apply_reconstruction_filter_if_enabled`] before display/reference refresh when using raw decode entry points.
pub fn decode_yuv420_p_payload(
    seq: &VideoSequenceHeaderV2,
    payload: &[u8],
    reference: &YuvFrame,
) -> Result<DecodedVideoFrameV2, SrsV2Error> {
    if seq.pixel_format != PixelFormat::Yuv420p8 || reference.format != PixelFormat::Yuv420p8 {
        return Err(SrsV2Error::Unsupported("P-frame decode requires YUV420p8"));
    }
    if seq.max_ref_frames == 0 {
        return Err(SrsV2Error::Unsupported(
            "inter frame in sequence with max_ref_frames=0",
        ));
    }
    let w = seq.width;
    let h = seq.height;
    if !w.is_multiple_of(16) || !h.is_multiple_of(16) {
        return Err(SrsV2Error::syntax("bad dimensions for P-frame"));
    }
    if reference.y.width != w || reference.y.height != h {
        return Err(SrsV2Error::syntax("reference geometry mismatch"));
    }

    if payload.len() < 4 + 4 + 1 {
        return Err(SrsV2Error::Truncated);
    }
    let rev = payload[3];
    if payload.len() < 4 || &payload[0..3] != b"FR2" {
        return Err(SrsV2Error::BadMagic);
    }
    if matches!(rev, 19 | 20 | 25 | 27 | 28) {
        return super::p_var_partition::decode_yuv420_p_payload_var_partition(
            seq, payload, reference, rev,
        );
    }
    if !matches!(
        rev,
        2 | 4 | 5 | 6 | 8 | 9 | 15 | 17 | 23 | 30 | 33 | 35 | 37
    ) {
        return Err(SrsV2Error::BadMagic);
    }
    let inter_compact = matches!(rev, 15 | 17 | 23 | 30 | 33 | 35 | 37);
    let rev33_compact_coeff = rev == 33;
    let rev35_compact_coeff = rev == 35;
    let rev37_token_v2 = rev == 37;
    let rev30_residual = rev == 30;

    let mut cur = 4usize;
    let frame_index = read_u32(payload, &mut cur)?;
    let qp = read_u8(payload, &mut cur)?;

    let (use_qpel, block_aq_wire, entropy_chunks, inter_entropy_mv, inter_entropy_ctx_v1) =
        if inter_compact {
            let flags = read_u8(payload, &mut cur)?;
            let allowed_mask = if rev == 37 {
                0x1Fu8
            } else if matches!(rev, 33 | 35) {
                0xFu8
            } else {
                0x7u8
            };
            if flags & !allowed_mask != 0 {
                return Err(SrsV2Error::syntax("unknown P inter compact flags"));
            }
            let use_qpel = flags & P_INTER_FLAG_SUBPEL != 0;
            let block_aq_wire = flags & P_INTER_FLAG_BLOCK_AQ != 0;
            let entropy_chunks = flags & P_INTER_FLAG_ENTROPY_RESIDUAL != 0;
            if matches!(rev, 33 | 35 | 37) && !entropy_chunks {
                return Err(SrsV2Error::syntax(
                    "FR2 rev33/rev35/rev37 requires entropy-coded residual chunks",
                ));
            }
            if rev == 37
                && (flags & P_INTER_FLAG_MV_CONTEXT_V1 != 0)
                && (flags & P_INTER_FLAG_ENTROPY_MV == 0)
            {
                return Err(SrsV2Error::syntax(
                    "FR2 rev37 MV context flag requires entropy MV section",
                ));
            }
            let inter_entropy_mv = if matches!(rev, 33 | 35 | 37) {
                flags & P_INTER_FLAG_ENTROPY_MV != 0
            } else {
                matches!(rev, 17 | 23 | 30)
            };
            let inter_entropy_ctx_v1 =
                matches!(rev, 23 | 30) || (rev == 37 && flags & P_INTER_FLAG_MV_CONTEXT_V1 != 0);
            (
                use_qpel,
                block_aq_wire,
                entropy_chunks,
                inter_entropy_mv,
                inter_entropy_ctx_v1,
            )
        } else {
            (
                matches!(rev, 5 | 6 | 9),
                matches!(rev, 8 | 9),
                matches!(rev, 4 | 6 | 8 | 9),
                matches!(rev, 17 | 23 | 30),
                matches!(rev, 23 | 30),
            )
        };

    let qp_i = qp.max(1) as i16;
    let (clip_min, clip_max) = if block_aq_wire {
        let a = read_u8(payload, &mut cur)?;
        let b = read_u8(payload, &mut cur)?;
        validate_qp_clip_range(a, b)?;
        (a, b)
    } else {
        (1_u8, 51_u8)
    };

    let mb_cols = w / 16;
    let mb_rows = h / 16;
    let block_bw_luma = (mb_cols * 2) as usize;
    let mut luma_nz_grid = vec![false; block_bw_luma.saturating_mul(mb_rows as usize * 2)];

    let mv_grid: Option<Vec<(i32, i32)>> = if inter_compact {
        let validate_mv_wire = |mx: i32, my: i32| -> Result<(), SrsV2Error> {
            if use_qpel {
                validate_mv_qpel_halfgrid(mx, my)
            } else if mx % 4 != 0 || my % 4 != 0 {
                Err(SrsV2Error::syntax("P MV not on integer pel grid"))
            } else {
                validate_mv((mx / 4) as i16, (my / 4) as i16)
            }
        };
        let grid = if inter_entropy_mv {
            let sym_count = read_u32(payload, &mut cur)? as usize;
            let blob_len = read_u32(payload, &mut cur)? as usize;
            let max_compact = (mb_cols as usize)
                .saturating_mul(mb_rows as usize)
                .saturating_mul(16)
                .min(MAX_FRAME_PAYLOAD_BYTES);
            if sym_count > max_compact {
                return Err(SrsV2Error::syntax("P MV compact length out of range"));
            }
            let blob_end = cur
                .checked_add(blob_len)
                .ok_or(SrsV2Error::Overflow("mv rans blob"))?;
            if blob_end > payload.len() {
                return Err(SrsV2Error::Truncated);
            }
            let blob = &payload[cur..blob_end];
            cur = blob_end;
            let budget = blob_len.saturating_mul(64).min(512_000);
            let compact = if inter_entropy_ctx_v1 {
                decode_mv_context_v1_fixed(blob, sym_count, mb_cols, mb_rows, budget)?
            } else {
                rans_decode_mv_bytes(blob, sym_count, budget)?
            };
            if compact.len() != sym_count {
                return Err(SrsV2Error::syntax("P MV rANS output length mismatch"));
            }
            let mut cc = 0usize;
            let g = decode_mv_grid_compact(&compact, &mut cc, mb_cols, mb_rows, validate_mv_wire)?;
            if cc != compact.len() {
                return Err(SrsV2Error::syntax("P MV compact trailing bytes"));
            }
            g
        } else {
            let mut cc = cur;
            let g = decode_mv_grid_compact(payload, &mut cc, mb_cols, mb_rows, validate_mv_wire)?;
            cur = cc;
            g
        };
        Some(grid)
    } else {
        None
    };

    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let mut y_plane = VideoPlane::<u8>::try_new(w, h, w as usize)?;
    let mut u_plane = VideoPlane::<u8>::try_new(cw, ch, cw as usize)?;
    let mut v_plane = VideoPlane::<u8>::try_new(cw, ch, cw as usize)?;

    for mby in 0..mb_rows {
        for mbx in 0..mb_cols {
            let idx_mb = (mby * mb_cols + mbx) as usize;
            let (mvx_q, mvy_q) = if let Some(ref grid) = mv_grid {
                grid[idx_mb]
            } else if use_qpel {
                let mvx_q = read_i32(payload, &mut cur)?;
                let mvy_q = read_i32(payload, &mut cur)?;
                validate_mv_qpel_halfgrid(mvx_q, mvy_q)?;
                (mvx_q, mvy_q)
            } else {
                let mvx = read_i16(payload, &mut cur)?;
                let mvy = read_i16(payload, &mut cur)?;
                validate_mv(mvx, mvy)?;
                (mvx as i32 * 4, mvy as i32 * 4)
            };
            let pattern = read_u8(payload, &mut cur)?;

            let sub_offsets = [(0_u32, 0_u32), (8, 0), (0, 8), (8, 8)];
            for (si, &(dx, dy)) in sub_offsets.iter().enumerate() {
                let bx = (mbx * 2 + (si as u32 % 2)) as usize;
                let by = (mby * 2 + (si as u32 / 2)) as usize;
                let idx_blk = by * block_bw_luma + bx;
                let skip = (pattern & (1 << si)) != 0;
                if skip {
                    for row in 0..8 {
                        for col in 0..8 {
                            let lx = mbx * 16 + dx + col;
                            let ly = mby * 16 + dy + row;
                            let pv = sample_luma_bilinear_qpel(
                                &reference.y,
                                lx as i32,
                                ly as i32,
                                mvx_q,
                                mvy_q,
                            );
                            y_plane.samples[ly as usize * y_plane.stride + lx as usize] = pv;
                        }
                    }
                    luma_nz_grid[idx_blk] = false;
                } else {
                    let eff_i = if block_aq_wire {
                        let d = read_u8(payload, &mut cur)? as i8;
                        validate_wire_qp_delta(d)?;
                        let eff = apply_qp_delta_clamped(qp, d, clip_min, clip_max);
                        eff.max(1) as i16
                    } else {
                        qp_i
                    };
                    let chunk_len = read_u32(payload, &mut cur)? as usize;
                    let chunk_start = cur;
                    let chunk_end = chunk_start
                        .checked_add(chunk_len)
                        .ok_or(SrsV2Error::Overflow("p residual chunk"))?;
                    if chunk_end > payload.len() {
                        return Err(SrsV2Error::Truncated);
                    }
                    let chunk = &payload[chunk_start..chunk_end];
                    let res = if entropy_chunks {
                        if rev30_residual {
                            let left_nz = bx > 0 && luma_nz_grid[idx_blk - 1];
                            let above_nz = by > 0 && luma_nz_grid[idx_blk - block_bw_luma];
                            let (res, nz_ac) = decode_p_residual_chunk_strict_rev30(
                                chunk,
                                eff_i,
                                ResidualPlane::Y,
                                left_nz,
                                above_nz,
                            )?;
                            luma_nz_grid[idx_blk] = nz_ac;
                            res
                        } else if rev33_compact_coeff {
                            let (res, nz_ac) = decode_p_residual_chunk_compact_v33(chunk, eff_i)?;
                            luma_nz_grid[idx_blk] = nz_ac;
                            res
                        } else if rev35_compact_coeff {
                            let (res, nz_ac) = decode_p_residual_chunk_compact_v35(chunk, eff_i)?;
                            luma_nz_grid[idx_blk] = nz_ac;
                            res
                        } else if rev37_token_v2 {
                            let left_nz = bx > 0 && luma_nz_grid[idx_blk - 1];
                            let above_nz = by > 0 && luma_nz_grid[idx_blk - block_bw_luma];
                            let (res, nz_ac) = decode_p_residual_chunk_strict_rev37(
                                chunk,
                                eff_i,
                                ResidualPlane::Y,
                                left_nz,
                                above_nz,
                            )?;
                            luma_nz_grid[idx_blk] = nz_ac;
                            res
                        } else {
                            decode_p_residual_chunk(chunk, eff_i)?
                        }
                    } else {
                        let mut c = 0usize;
                        let r = decode_residual_block_8x8(chunk, &mut c, eff_i)?;
                        if c != chunk.len() {
                            return Err(SrsV2Error::syntax("residual chunk length mismatch"));
                        }
                        r
                    };
                    cur = chunk_end;
                    for row in 0..8 {
                        for col in 0..8 {
                            let lx = mbx * 16 + dx + col;
                            let ly = mby * 16 + dy + row;
                            let pred = sample_luma_bilinear_qpel(
                                &reference.y,
                                lx as i32,
                                ly as i32,
                                mvx_q,
                                mvy_q,
                            ) as i32;
                            let pv = (pred + res[row as usize][col as usize] as i32).clamp(0, 255);
                            y_plane.samples[ly as usize * y_plane.stride + lx as usize] = pv as u8;
                        }
                    }
                }
            }

            if use_qpel {
                copy_chroma_mb8_qpel(&reference.u, &mut u_plane, mbx, mby, mvx_q, mvy_q);
                copy_chroma_mb8_qpel(&reference.v, &mut v_plane, mbx, mby, mvx_q, mvy_q);
            } else {
                let mvx = (mvx_q / 4) as i16;
                let mvy = (mvy_q / 4) as i16;
                copy_chroma_mb8(&reference.u, &mut u_plane, mbx, mby, mvx, mvy);
                copy_chroma_mb8(&reference.v, &mut v_plane, mbx, mby, mvx, mvy);
            }
        }
    }

    if cur != payload.len() {
        return Err(SrsV2Error::syntax("trailing P-frame bytes"));
    }

    Ok(DecodedVideoFrameV2 {
        frame_index,
        width: w,
        height: h,
        is_displayable: true,
        yuv: YuvFrame {
            format: PixelFormat::Yuv420p8,
            y: y_plane,
            u: u_plane,
            v: v_plane,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::srsv2::color::{gray8_packed_to_yuv420p8_neutral, rgb888_full_to_yuv420_bt709};
    use crate::srsv2::frame_codec::{
        decode_yuv420_srsv2_payload, encode_yuv420_inter_payload, encode_yuv420_intra_payload,
    };
    use crate::srsv2::model::{
        ChromaSiting, ColorPrimaries, ColorRange, MatrixCoefficients, SrsVideoProfile,
        TransferFunction,
    };
    use crate::srsv2::rate_control::{
        ResidualEncodeStats, ResidualEntropy, SrsV2BlockAqMode, SrsV2CoeffLayoutMode,
        SrsV2EncodeSettings, SrsV2EntropyModelMode, SrsV2InterPartitionMode, SrsV2InterSyntaxMode,
        SrsV2MotionSearchMode, SrsV2PartitionSyntaxMode, SrsV2RdoMode, SrsV2ResidualContextMode,
        SrsV2ResidualTokenMode, SrsV2SubpelMode, SrsV2TransformDecisionMode,
        SrsV2TransformGroupingMode,
    };
    use crate::srsv2::residual_entropy::{
        TAG_P_RESIDUAL_TRANSFORM_GROUP_V35, TAG_RESIDUAL_TOKEN_V3,
    };

    fn seq_inter(w: u32, h: u32) -> VideoSequenceHeaderV2 {
        VideoSequenceHeaderV2 {
            width: w,
            height: h,
            profile: SrsVideoProfile::Main,
            pixel_format: PixelFormat::Yuv420p8,
            color_primaries: ColorPrimaries::Bt709,
            transfer: TransferFunction::Sdr,
            matrix: MatrixCoefficients::Bt709,
            chroma_siting: ChromaSiting::Center,
            range: ColorRange::Limited,
            disable_loop_filter: true,
            deblock_strength: 0,
            max_ref_frames: 1,
        }
    }

    /// Advance past **`CompactV1`** inter header fields through the **MV grid** (or MV entropy blob),
    /// matching [`decode_yuv420_p_payload`] for fixed-grid revisions.
    fn compact_inter_payload_cursor_after_mv_grid(
        payload: &[u8],
        rev: u8,
        mb_cols: u32,
        mb_rows: u32,
    ) -> usize {
        assert!(payload.len() >= 10, "need magic + frame_index + qp + flags");
        assert_eq!(&payload[0..3], b"FR2");
        assert_eq!(payload[3], rev);
        let mut cur = 10usize;
        let flags = payload[9];
        let block_aq_wire = flags & P_INTER_FLAG_BLOCK_AQ != 0;
        if block_aq_wire {
            cur += 2;
        }
        let use_qpel = flags & P_INTER_FLAG_SUBPEL != 0;
        let inter_entropy_mv = if matches!(rev, 33 | 35 | 37) {
            flags & P_INTER_FLAG_ENTROPY_MV != 0
        } else {
            matches!(rev, 17 | 23 | 30)
        };
        if inter_entropy_mv {
            let _sym_count = read_u32(payload, &mut cur).unwrap() as usize;
            let blob_len = read_u32(payload, &mut cur).unwrap() as usize;
            cur = cur.checked_add(blob_len).expect("mv blob");
            assert!(cur <= payload.len(), "MV entropy blob exceeds payload");
        } else {
            decode_mv_grid_compact(payload, &mut cur, mb_cols, mb_rows, |mx, my| {
                if use_qpel {
                    validate_mv_qpel_halfgrid(mx, my)
                } else if mx % 4 != 0 || my % 4 != 0 {
                    Err(SrsV2Error::syntax("P MV not on integer pel grid"))
                } else {
                    validate_mv((mx / 4) as i16, (my / 4) as i16)
                }
            })
            .expect("MV compact grid");
        }
        cur
    }

    fn first_compact_rev35_residual_grouping_scan_offsets(
        payload: &[u8],
        mb_cols: u32,
        mb_rows: u32,
    ) -> Option<(usize, usize)> {
        if payload.get(3).copied()? != 35 {
            return None;
        }
        let flags = *payload.get(9)?;
        let block_aq_wire = flags & P_INTER_FLAG_BLOCK_AQ != 0;
        let mut cur = compact_inter_payload_cursor_after_mv_grid(payload, 35, mb_cols, mb_rows);
        for _ in 0..mb_rows {
            for _ in 0..mb_cols {
                let pattern = *payload.get(cur)?;
                cur += 1;
                for si in 0..4 {
                    let skip = (pattern & (1 << si)) != 0;
                    if skip {
                        continue;
                    }
                    if block_aq_wire {
                        cur += 1;
                    }
                    let chunk_len = read_u32(payload, &mut cur).ok()? as usize;
                    let chunk_start = cur;
                    let chunk_end = chunk_start.checked_add(chunk_len)?;
                    if chunk_end > payload.len() {
                        return None;
                    }
                    if payload.get(chunk_start).copied()? == TAG_P_RESIDUAL_TRANSFORM_GROUP_V35 {
                        return Some((chunk_start + 1, chunk_start + 2));
                    }
                    cur = chunk_end;
                }
            }
        }
        None
    }

    #[test]
    fn p_payload_rdo_off_matches_default_encode_settings() {
        let w = 64u32;
        let h = 64u32;
        let seq = seq_inter(w, h);
        let rgb = vec![128_u8; (w * h * 3) as usize];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, w, h, ColorRange::Limited).unwrap();
        let mut s_off = SrsV2EncodeSettings {
            keyframe_interval: 30,
            motion_search_radius: 16,
            ..Default::default()
        };
        s_off.rdo_mode = SrsV2RdoMode::Off;
        let s_def = SrsV2EncodeSettings {
            keyframe_interval: 30,
            motion_search_radius: 16,
            ..Default::default()
        };
        assert_eq!(s_def.rdo_mode, SrsV2RdoMode::Off);
        let p0 =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &s_off, None, None, None).unwrap();
        let p1 =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &s_def, None, None, None).unwrap();
        assert_eq!(
            p0, p1,
            "RDO off path must be bit-identical to default (RDO off)"
        );
    }

    #[test]
    fn identical_frames_p_smaller_than_i() {
        let w = 64u32;
        let h = 64u32;
        let seq = seq_inter(w, h);
        let rgb = vec![200_u8; (w * h * 3) as usize];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, w, h, ColorRange::Limited).unwrap();
        let qp = 28_u8;
        let settings = SrsV2EncodeSettings {
            keyframe_interval: 30,
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let i_payload =
            encode_yuv420_intra_payload(&seq, &yuv, 0, qp, &settings, None, None).unwrap();
        let p_payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, qp, &settings, None, None, None).unwrap();
        assert!(
            p_payload.len() < i_payload.len(),
            "expected P payload smaller than I for identical texture: p={} i={}",
            p_payload.len(),
            i_payload.len()
        );
    }

    #[test]
    fn moving_square_decodes_different_frames() {
        let w = 64u32;
        let h = 64u32;
        let seq = seq_inter(w, h);
        let mut rgb0 = vec![20_u8; (w * h * 3) as usize];
        for y in 20..44 {
            for x in 20..44 {
                let i = ((y * w + x) * 3) as usize;
                rgb0[i] = 240;
                rgb0[i + 1] = 240;
                rgb0[i + 2] = 240;
            }
        }
        let mut rgb1 = vec![20_u8; (w * h * 3) as usize];
        for y in 20..44 {
            for x in 24..48 {
                let i = ((y * w + x) * 3) as usize;
                rgb1[i] = 240;
                rgb1[i + 1] = 240;
                rgb1[i + 2] = 240;
            }
        }
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, w, h, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, w, h, ColorRange::Limited).unwrap();
        let qp = 24_u8;
        let settings = SrsV2EncodeSettings {
            keyframe_interval: 30,
            motion_search_radius: 16,
            ..Default::default()
        };
        let p_payload =
            encode_yuv420_p_payload(&seq, &y1, &y0, 1, qp, &settings, None, None, None).unwrap();
        let dec = decode_yuv420_p_payload(&seq, &p_payload, &y0).unwrap();
        let mean_dec: u32 = dec.yuv.y.samples.iter().map(|&x| x as u32).sum::<u32>()
            / dec.yuv.y.samples.len() as u32;
        let mean_tgt: u32 =
            y1.y.samples.iter().map(|&x| x as u32).sum::<u32>() / y1.y.samples.len() as u32;
        assert!(
            (mean_dec as i32 - mean_tgt as i32).abs() < 40,
            "mean luma should be loosely tracked"
        );
    }

    #[test]
    fn corrupted_mv_rejected() {
        let w = 64u32;
        let h = 64u32;
        let seq = seq_inter(w, h);
        let rgb = vec![128_u8; (w * h * 3) as usize];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, w, h, ColorRange::Limited).unwrap();
        let mut payload = encode_yuv420_p_payload(
            &seq,
            &yuv,
            &yuv,
            1,
            28,
            &SrsV2EncodeSettings::default(),
            None,
            None,
            None,
        )
        .unwrap();
        // Corrupt first MV after header (offset 4+4+1 = 9): i16 LE 300 > MAX_MOTION_VECTOR_PELS
        if payload.len() > 11 {
            payload[9] = 0x2c;
            payload[10] = 0x01;
        }
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::CorruptedMotionVector));
    }

    fn compare_luma_mae(a: &VideoPlane<u8>, b: &VideoPlane<u8>) -> f64 {
        assert_eq!(a.width, b.width);
        assert_eq!(a.height, b.height);
        let mut sum = 0u64;
        let mut n = 0u64;
        for y in 0..a.height {
            for x in 0..a.width {
                sum += a.samples[y as usize * a.stride + x as usize]
                    .abs_diff(b.samples[y as usize * b.stride + x as usize])
                    as u64;
                n += 1;
            }
        }
        sum as f64 / n.max(1) as f64
    }

    fn compare_luma_max_abs(a: &VideoPlane<u8>, b: &VideoPlane<u8>) -> u8 {
        assert_eq!(a.width, b.width);
        assert_eq!(a.height, b.height);
        let mut m = 0_u8;
        for y in 0..a.height {
            for x in 0..a.width {
                let d = a.samples[y as usize * a.stride + x as usize]
                    .abs_diff(b.samples[y as usize * b.stride + x as usize]);
                m = m.max(d);
            }
        }
        m
    }

    #[test]
    fn identical_frames_skip_enabled_emits_skipped_subblocks() {
        let seq = seq_inter(64, 64);
        let rgb = vec![200_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: true,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut ms = SrsV2MotionEncodeStats::default();
        encode_yuv420_p_payload(
            &seq,
            &yuv,
            &yuv,
            1,
            28,
            &settings,
            None,
            Some(&mut ms),
            None,
        )
        .unwrap();
        assert!(ms.skip_subblocks > 0);
    }

    #[test]
    fn identical_frames_skip_disabled_emits_zero_skipped_subblocks() {
        let seq = seq_inter(64, 64);
        let rgb = vec![200_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: false,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut ms = SrsV2MotionEncodeStats::default();
        encode_yuv420_p_payload(
            &seq,
            &yuv,
            &yuv,
            1,
            28,
            &settings,
            None,
            Some(&mut ms),
            None,
        )
        .unwrap();
        assert_eq!(ms.skip_subblocks, 0);
    }

    #[test]
    fn skip_disabled_tracks_small_dc_bias_closer_than_skip_enabled() {
        // Same geometry with MV (0,0): tiny uniform residual (≤ SKIP_ABS_THRESH) is skipped when
        // enable_skip_blocks, wiping the bias; disabled path keeps quantized residuals.
        let seq = seq_inter(64, 64);
        let rgb = vec![120_u8; 64 * 64 * 3];
        let y_ref = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let mut y_cur = y_ref.clone();
        for y in 0..64 {
            for x in 0..64 {
                let ix = y as usize * y_ref.y.stride + x as usize;
                y_cur.y.samples[ix] = y_ref.y.samples[ix].saturating_add(4);
            }
        }
        let qp = 26_u8;
        let on = SrsV2EncodeSettings {
            enable_skip_blocks: true,
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let off = SrsV2EncodeSettings {
            enable_skip_blocks: false,
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let p_on =
            encode_yuv420_p_payload(&seq, &y_cur, &y_ref, 1, qp, &on, None, None, None).unwrap();
        let p_off =
            encode_yuv420_p_payload(&seq, &y_cur, &y_ref, 1, qp, &off, None, None, None).unwrap();
        let dec_on = decode_yuv420_p_payload(&seq, &p_on, &y_ref).unwrap();
        let dec_off = decode_yuv420_p_payload(&seq, &p_off, &y_ref).unwrap();
        let mae_on = compare_luma_mae(&y_cur.y, &dec_on.yuv.y);
        let mae_off = compare_luma_mae(&y_cur.y, &dec_off.yuv.y);
        assert!(
            mae_off < mae_on - 0.25,
            "skip disabled should preserve small residuals: off={mae_off} on={mae_on}"
        );
    }

    #[test]
    fn skip_disabled_decode_differs_from_reference_plane() {
        let seq = seq_inter(64, 64);
        let rgb0 = vec![40_u8; 64 * 64 * 3];
        let mut rgb1 = vec![40_u8; 64 * 64 * 3];
        for y in 10..54 {
            for x in 10..54 {
                let i = ((y * 64 + x) * 3) as usize;
                rgb1[i] = 220;
                rgb1[i + 1] = 180;
                rgb1[i + 2] = 140;
            }
        }
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 64, 64, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: false,
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &y1, &y0, 1, 26, &settings, None, None, None).unwrap();
        let dec = decode_yuv420_p_payload(&seq, &payload, &y0).unwrap();
        assert!(
            compare_luma_max_abs(&dec.yuv.y, &y0.y) > 8,
            "decoded P should diverge from raw reference when current differs"
        );
    }

    #[test]
    fn corrupted_skip_pattern_errors_as_syntax_or_truncated() {
        let seq = seq_inter(16, 16);
        let rgb = vec![100_u8; 16 * 16 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: false,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        let pat_idx = 9 + 4;
        payload[pat_idx] = 0x0F;
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(
            matches!(err, SrsV2Error::Truncated | SrsV2Error::Syntax(_)),
            "unexpected err: {err:?}"
        );
    }

    #[test]
    fn corrupted_residual_chunk_length_errors_truncated() {
        let seq = seq_inter(16, 16);
        let rgb = vec![100_u8; 16 * 16 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: false,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        let chunk_len_idx = 9 + 4 + 1;
        payload[chunk_len_idx..chunk_len_idx + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(
            err,
            SrsV2Error::Truncated | SrsV2Error::Overflow(_)
        ));
    }

    #[test]
    fn identical_p_decode_near_source_with_quant_tolerance() {
        let seq = seq_inter(64, 64);
        let rgb = vec![180_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            enable_skip_blocks: true,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        let dec = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap();
        assert!(
            compare_luma_max_abs(&yuv.y, &dec.yuv.y) <= 8,
            "identical MC + tiny residuals should reconstruct within small tolerance"
        );
    }

    #[test]
    fn excessive_max_ref_in_header_rejected() {
        let mut hdr = [0_u8; 64];
        hdr[0..4].copy_from_slice(b"SRS2");
        hdr[4] = 1;
        hdr[8..12].copy_from_slice(&64u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&64u32.to_le_bytes());
        hdr[24] = 99;
        let err = crate::srsv2::model::decode_sequence_header_v2(&hdr).unwrap_err();
        assert!(matches!(err, SrsV2Error::ExcessiveReferenceFrames(99)));
    }

    #[test]
    fn subpel_off_keeps_fr2_rev2_explicit() {
        let seq = seq_inter(64, 64);
        let rgb = vec![200_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            subpel_mode: SrsV2SubpelMode::Off,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let p =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        assert_eq!(p[3], 2);
    }

    #[test]
    fn subpel_half_emits_fr2_rev5_explicit_residual() {
        let seq = seq_inter(64, 64);
        let rgb = vec![200_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            subpel_mode: SrsV2SubpelMode::HalfPel,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let p =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        assert_eq!(p[3], 5);
    }

    #[test]
    fn rev5_odd_qpel_mv_rejected_as_syntax() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            subpel_mode: SrsV2SubpelMode::HalfPel,
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        let mv_off = 9;
        payload[mv_off..mv_off + 4].copy_from_slice(&1i32.to_le_bytes());
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Syntax(_)));
    }

    #[test]
    fn half_pel_dispatcher_matches_raw_p_decode_when_loop_filter_off() {
        let mut seq = seq_inter(64, 64);
        seq.disable_loop_filter = true;
        let mut rgb0 = vec![20_u8; 64 * 64 * 3];
        for y in 20..44 {
            for x in 20..44 {
                let i = (y * 64 + x) * 3;
                rgb0[i] = 240;
                rgb0[i + 1] = 240;
                rgb0[i + 2] = 240;
            }
        }
        let mut rgb1 = vec![20_u8; 64 * 64 * 3];
        for y in 20..44 {
            for x in 24..48 {
                let i = (y * 64 + x) * 3;
                rgb1[i] = 240;
                rgb1[i + 1] = 240;
                rgb1[i + 2] = 240;
            }
        }
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 64, 64, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 64, 64, ColorRange::Limited).unwrap();
        let qp = 24_u8;
        let settings = SrsV2EncodeSettings {
            subpel_mode: SrsV2SubpelMode::HalfPel,
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let i_payload =
            encode_yuv420_intra_payload(&seq, &y0, 0, qp, &settings, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &i_payload, &mut slot).unwrap();
        let ref_y = slot.as_ref().unwrap();
        let p_payload =
            encode_yuv420_p_payload(&seq, &y1, ref_y, 1, qp, &settings, None, None, None).unwrap();
        assert_eq!(p_payload[3], 5);
        let mut slot2 = Some(ref_y.clone());
        let via_disp = decode_yuv420_srsv2_payload(&seq, &p_payload, &mut slot2).unwrap();
        let dec_raw = decode_yuv420_p_payload(&seq, &p_payload, ref_y).unwrap();
        assert_eq!(via_disp.yuv.y.samples, dec_raw.yuv.y.samples);
    }

    #[test]
    fn p_compact_rev15_roundtrip_matches_raw_legacy_luma() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let base = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let raw_settings = SrsV2EncodeSettings {
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::RawLegacy,
            ..base.clone()
        };
        let compact_settings = SrsV2EncodeSettings {
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..base
        };
        let p_raw =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &raw_settings, None, None, None)
                .unwrap();
        let p_co =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &compact_settings, None, None, None)
                .unwrap();
        assert_eq!(p_co[3], 15);
        let d_raw = decode_yuv420_p_payload(&seq, &p_raw, &yuv).unwrap();
        let d_co = decode_yuv420_p_payload(&seq, &p_co, &yuv).unwrap();
        assert_eq!(d_raw.yuv.y.samples, d_co.yuv.y.samples);
    }

    #[test]
    fn p_entropy_rev17_roundtrip_matches_compact_luma() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let compact_settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        let entropy_settings = SrsV2EncodeSettings {
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::EntropyV1,
            ..compact_settings.clone()
        };
        let p_co =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &compact_settings, None, None, None)
                .unwrap();
        let p_en =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &entropy_settings, None, None, None)
                .unwrap();
        assert_eq!(p_en[3], 17);
        let d_co = decode_yuv420_p_payload(&seq, &p_co, &yuv).unwrap();
        let d_en = decode_yuv420_p_payload(&seq, &p_en, &yuv).unwrap();
        assert_eq!(d_co.yuv.y.samples, d_en.yuv.y.samples);
    }

    #[test]
    fn p_entropy_rev23_context_v1_roundtrip_matches_compact_luma() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let compact_settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        let entropy_ctx_settings = SrsV2EncodeSettings {
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::EntropyV1,
            entropy_model_mode: crate::srsv2::rate_control::SrsV2EntropyModelMode::ContextV1,
            ..compact_settings.clone()
        };
        let p_co =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &compact_settings, None, None, None)
                .unwrap();
        let p_ctx = encode_yuv420_p_payload(
            &seq,
            &yuv,
            &yuv,
            1,
            28,
            &entropy_ctx_settings,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p_ctx[3], 23);
        let d_co = decode_yuv420_p_payload(&seq, &p_co, &yuv).unwrap();
        let d_ctx = decode_yuv420_p_payload(&seq, &p_ctx, &yuv).unwrap();
        assert_eq!(d_co.yuv.y.samples, d_ctx.yuv.y.samples);
    }

    #[test]
    fn p_compact_reserved_flags_rejected() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        payload[9] |= 0x08;
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Syntax(_)));
    }

    #[test]
    fn p_compact_rev15_truncated_mv_stream_fails() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        assert_eq!(payload[3], 15);
        payload.truncate(10);
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Truncated));
    }

    #[test]
    fn p_compact_rev15_mv_varint_truncated_fails() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        payload.truncate(11);
        payload.push(0x80);
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Truncated));
    }

    #[test]
    fn p_entropy_rev17_mv_sym_count_out_of_range_fails() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::EntropyV1,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        assert_eq!(payload[3], 17);
        payload[10..14].copy_from_slice(&5000u32.to_le_bytes());
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Syntax(_)));
    }

    #[test]
    fn p_entropy_rev17_mv_blob_truncated_fails() {
        let seq = seq_inter(64, 64);
        let rgb = vec![128_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_radius: 16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::EntropyV1,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        let blob_len_idx = 14;
        let declared =
            u32::from_le_bytes(payload[blob_len_idx..blob_len_idx + 4].try_into().unwrap());
        payload[blob_len_idx..blob_len_idx + 4]
            .copy_from_slice(&(declared.saturating_add(4096)).to_le_bytes());
        let err = decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap_err();
        assert!(matches!(err, SrsV2Error::Truncated));
    }

    #[test]
    fn subpel_encode_populates_motion_stats() {
        let seq = seq_inter(64, 64);
        let rgb = vec![130_u8; 64 * 64 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            subpel_mode: SrsV2SubpelMode::HalfPel,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            ..Default::default()
        };
        let mut ms = SrsV2MotionEncodeStats::default();
        encode_yuv420_p_payload(
            &seq,
            &yuv,
            &yuv,
            1,
            28,
            &settings,
            None,
            Some(&mut ms),
            None,
        )
        .unwrap();
        assert!(ms.subpel_enabled);
        assert!(ms.subpel_blocks_tested > 0);
        assert!(ms.additional_subpel_evaluations > 0);
    }

    #[test]
    fn p_var_partition_split8x8_rev19_roundtrip_smoke() {
        let seq = seq_inter(16, 16);
        let mut rgb_cur = vec![80_u8; 16 * 16 * 3];
        let rgb_ref = vec![120_u8; 16 * 16 * 3];
        for y in 0..16 {
            for x in 8..16 {
                let i = (y * 16 + x) * 3;
                rgb_cur[i] = 200;
                rgb_cur[i + 1] = 200;
                rgb_cur[i + 2] = 200;
            }
        }
        let y_cur = rgb888_full_to_yuv420_bt709(&rgb_cur, 16, 16, ColorRange::Limited).unwrap();
        let y_ref = rgb888_full_to_yuv420_bt709(&rgb_ref, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            transform_size_mode: crate::srsv2::rate_control::SrsV2TransformSizeMode::Force8x8,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &y_cur, &y_ref, 1, 28, &settings, None, None, None)
                .unwrap();
        assert_eq!(payload[3], 19);
        let dec = decode_yuv420_p_payload(&seq, &payload, &y_ref).unwrap();
        assert_eq!(dec.frame_index, 1);
    }

    #[test]
    fn p_var_partition_raw_inter_syntax_errors() {
        let seq = seq_inter(16, 16);
        let rgb = vec![128_u8; 16 * 16 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::RawLegacy,
            ..Default::default()
        };
        assert!(
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).is_err()
        );
    }

    #[test]
    fn p_var_partition_reserved_partition_byte_rejected() {
        let seq = seq_inter(16, 16);
        let rgb = vec![100_u8; 16 * 16 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            ..Default::default()
        };
        let mut payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        payload[10] |= 0x04;
        assert!(decode_yuv420_p_payload(&seq, &payload, &yuv).is_err());
    }

    #[test]
    fn p_var_partition_auto_fast_can_pick_split8x8() {
        let seq = seq_inter(16, 16);
        // Reference luma is spatially varying; current frame matches ref under ±4 horizontal
        // shifts on the left/right 8×8 halves respectively — one 16×16 MV cannot match both.
        let mut g_ref = vec![0_u8; 16 * 16];
        for y in 0..16usize {
            for x in 0..16usize {
                g_ref[y * 16 + x] =
                    ((x.wrapping_mul(17)).wrapping_add(y.wrapping_mul(5)) & 255) as u8;
            }
        }
        let mut g_cur = vec![0_u8; 16 * 16];
        for y in 0..16usize {
            for x in 0..16usize {
                let sx = if x < 8 { x + 4 } else { x - 4 };
                g_cur[y * 16 + x] = g_ref[y * 16 + sx];
            }
        }
        let y_ref = gray8_packed_to_yuv420p8_neutral(&g_ref, 16, 16).unwrap();
        let y_cur = gray8_packed_to_yuv420p8_neutral(&g_cur, 16, 16).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::ExhaustiveSmall,
            motion_search_radius: 8,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::AutoFast,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            transform_size_mode: crate::srsv2::rate_control::SrsV2TransformSizeMode::Force8x8,
            ..Default::default()
        };
        let mut ms = SrsV2MotionEncodeStats::default();
        encode_yuv420_p_payload(
            &seq,
            &y_cur,
            &y_ref,
            1,
            28,
            &settings,
            None,
            Some(&mut ms),
            None,
        )
        .unwrap();
        assert!(
            ms.partition.partition_8x8_count >= 1,
            "expected AutoFast to emit at least one 8×8 partition on mixed-motion synthetic"
        );
    }

    #[test]
    fn p_var_partition_rev20_entropy_mv_roundtrip_smoke() {
        let seq = seq_inter(16, 16);
        let rgb = vec![128_u8; 16 * 16 * 3];
        let yuv = rgb888_full_to_yuv420_bt709(&rgb, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::EntropyV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Auto,
            enable_skip_blocks: false,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &yuv, &yuv, 1, 28, &settings, None, None, None).unwrap();
        assert_eq!(payload[3], 20);
        decode_yuv420_p_payload(&seq, &payload, &yuv).unwrap();
    }

    #[test]
    fn p_var_partition_rect16x8_rev19_roundtrip_smoke() {
        let seq = seq_inter(16, 16);
        let mut rgb_cur = vec![80_u8; 16 * 16 * 3];
        let rgb_ref = vec![120_u8; 16 * 16 * 3];
        for y in 0..8 {
            for x in 0..16 {
                let i = (y * 16 + x) * 3;
                rgb_cur[i] = 200;
                rgb_cur[i + 1] = 200;
                rgb_cur[i + 2] = 200;
            }
        }
        let y_cur = rgb888_full_to_yuv420_bt709(&rgb_cur, 16, 16, ColorRange::Limited).unwrap();
        let y_ref = rgb888_full_to_yuv420_bt709(&rgb_ref, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Rect16x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            transform_size_mode: crate::srsv2::rate_control::SrsV2TransformSizeMode::Force8x8,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &y_cur, &y_ref, 1, 28, &settings, None, None, None)
                .unwrap();
        assert_eq!(payload[3], 19);
        decode_yuv420_p_payload(&seq, &payload, &y_ref).unwrap();
    }

    #[test]
    fn p_var_partition_rect8x16_rev19_roundtrip_smoke() {
        let seq = seq_inter(16, 16);
        let mut rgb_cur = vec![80_u8; 16 * 16 * 3];
        let rgb_ref = vec![120_u8; 16 * 16 * 3];
        for y in 0..16 {
            for x in 0..8 {
                let i = (y * 16 + x) * 3;
                rgb_cur[i] = 200;
                rgb_cur[i + 1] = 200;
                rgb_cur[i + 2] = 200;
            }
        }
        let y_cur = rgb888_full_to_yuv420_bt709(&rgb_cur, 16, 16, ColorRange::Limited).unwrap();
        let y_ref = rgb888_full_to_yuv420_bt709(&rgb_ref, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Rect8x16,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            transform_size_mode: crate::srsv2::rate_control::SrsV2TransformSizeMode::Force8x8,
            ..Default::default()
        };
        let payload =
            encode_yuv420_p_payload(&seq, &y_cur, &y_ref, 1, 28, &settings, None, None, None)
                .unwrap();
        assert_eq!(payload[3], 19);
        decode_yuv420_p_payload(&seq, &payload, &y_ref).unwrap();
    }

    #[test]
    fn p_var_partition_force4x4_rev19_roundtrip_smoke() {
        let seq = seq_inter(16, 16);
        let mut rgb_cur = vec![40_u8; 16 * 16 * 3];
        for y in 0..16usize {
            for x in 0..16usize {
                let v = (((x ^ y) & 1) * 200 + 40) as u8;
                let i = (y * 16 + x) * 3;
                rgb_cur[i] = v;
                rgb_cur[i + 1] = v;
                rgb_cur[i + 2] = v;
            }
        }
        let rgb_ref = vec![128_u8; 16 * 16 * 3];
        let y_cur = rgb888_full_to_yuv420_bt709(&rgb_cur, 16, 16, ColorRange::Limited).unwrap();
        let y_ref = rgb888_full_to_yuv420_bt709(&rgb_ref, 16, 16, ColorRange::Limited).unwrap();
        let settings = SrsV2EncodeSettings {
            motion_search_mode: crate::srsv2::rate_control::SrsV2MotionSearchMode::None,
            inter_syntax_mode: crate::srsv2::rate_control::SrsV2InterSyntaxMode::CompactV1,
            // FR2 rev19 wire (`p_var_partition`) — required for per-subblock transform tagging.
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Explicit,
            enable_skip_blocks: false,
            transform_size_mode: crate::srsv2::rate_control::SrsV2TransformSizeMode::Force4x4,
            ..Default::default()
        };
        let mut ms = crate::srsv2::motion_search::SrsV2MotionEncodeStats::default();
        let payload = encode_yuv420_p_payload(
            &seq,
            &y_cur,
            &y_ref,
            1,
            28,
            &settings,
            None,
            Some(&mut ms),
            None,
        )
        .unwrap();
        assert_eq!(payload[3], 19);
        assert!(
            ms.partition.transform_4x4_count >= 1,
            "Force4x4 should emit at least one 4×4 residual unit"
        );
        decode_yuv420_p_payload(&seq, &payload, &y_ref).unwrap();
    }

    #[test]
    fn fr2_rev33_p_compact_inter_syntax_roundtrip_moving_square_like() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        assert_eq!(intra[3], 3);
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut rs = ResidualEncodeStats::default();
        let mut ms = crate::srsv2::motion_search::SrsV2MotionEncodeStats::default();
        let p = encode_yuv420_inter_payload(
            &seq,
            &y1,
            slot.as_ref(),
            1,
            24,
            &st_p,
            Some(&mut rs),
            None,
            Some(&mut ms),
        )
        .unwrap();
        assert_eq!(p[3], 33);
        assert!(rs.p_compact_coeff_chunks > 0, "expected compact P chunks");
        assert!(
            rs.p_compact_coeff_payload_bytes > 0,
            "expected nonzero compact coeff bytes"
        );
        assert!(
            rs.coeff_layout_bytes > 0 && rs.coeff_legacy_estimated_bytes > 0,
            "coeff_layout telemetry should include rev33 P chunks"
        );
        assert!(
            ms.inter_mv.residual_payload_bytes > 0,
            "expected residual bytes accounted in motion stats"
        );
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev35_p_compact_inter_syntax_roundtrip_moving_square_like() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            transform_grouping_mode: SrsV2TransformGroupingMode::AutoByResidual,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        assert_eq!(intra[3], 3);
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut rs = ResidualEncodeStats::default();
        let p = encode_yuv420_inter_payload(
            &seq,
            &y1,
            slot.as_ref(),
            1,
            24,
            &st_p,
            Some(&mut rs),
            None,
            None,
        )
        .unwrap();
        assert_eq!(p[3], 35);
        assert!(rs.p_compact_coeff_chunks > 0);
        assert!(rs.transform_grouping_bytes > 0);
        rs.finalize_transform_grouping_derived();
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev35_p_identical_ref_skip_pattern_decodes() {
        let seq = seq_inter(64, 64);
        let rgb = vec![118_u8; 64 * 64 * 3];
        let y = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            transform_grouping_mode: SrsV2TransformGroupingMode::Four4x4,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y, None, 0, 28, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p =
            encode_yuv420_inter_payload(&seq, &y, slot.as_ref(), 1, 28, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 35);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev35_malformed_grouping_tag_fails_decode() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            transform_grouping_mode: SrsV2TransformGroupingMode::Four4x4,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            enable_skip_blocks: false,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let ref_y = slot.clone().unwrap();
        let mut p =
            encode_yuv420_inter_payload(&seq, &y1, slot.as_ref(), 1, 24, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 35);
        let (g_off, _) = first_compact_rev35_residual_grouping_scan_offsets(&p, 2, 2)
            .expect("expected at least one rev35 transform-group residual chunk");
        p[g_off] = 99;
        assert!(decode_yuv420_p_payload(&seq, &p, &ref_y).is_err());
    }

    #[test]
    fn fr2_rev35_malformed_scan_tag_fails_decode() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            transform_grouping_mode: SrsV2TransformGroupingMode::Four4x4,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            enable_skip_blocks: false,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let ref_y = slot.clone().unwrap();
        let mut p =
            encode_yuv420_inter_payload(&seq, &y1, slot.as_ref(), 1, 24, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 35);
        let (_, s_off) = first_compact_rev35_residual_grouping_scan_offsets(&p, 2, 2)
            .expect("expected at least one rev35 transform-group residual chunk");
        p[s_off] = 99;
        assert!(decode_yuv420_p_payload(&seq, &p, &ref_y).is_err());
    }

    #[test]
    fn fr2_rev33_p_entropy_inter_syntax_roundtrip() {
        let seq = seq_inter(48, 48);
        let rgb0 = vec![90_u8; 48 * 48 * 3];
        let mut rgb1 = vec![90_u8; 48 * 48 * 3];
        for y in 0..48usize {
            for x in 0..48usize {
                let i = (y * 48 + x) * 3;
                let v = (40 + (x + y) % 50) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 48, 48, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 48, 48, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 60,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
            keyframe_interval: 60,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 22, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p =
            encode_yuv420_inter_payload(&seq, &y1, slot.as_ref(), 1, 22, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 33);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev33_malformed_compact_residual_fails_decode() {
        let seq = seq_inter(32, 32);
        let rgb = vec![108_u8; 32 * 32 * 3];
        let y = rgb888_full_to_yuv420_bt709(&rgb, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y, None, 0, 20, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut p =
            encode_yuv420_inter_payload(&seq, &y, slot.as_ref(), 1, 20, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 33);
        let at = p.len().saturating_sub(18).max(20);
        p[at] ^= 0x55;
        assert!(decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).is_err());
    }

    #[test]
    fn fr2_rev33_p_identical_ref_skip_pattern_decodes() {
        let seq = seq_inter(64, 64);
        let rgb = vec![118_u8; 64 * 64 * 3];
        let y = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y, None, 0, 28, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p =
            encode_yuv420_inter_payload(&seq, &y, slot.as_ref(), 1, 28, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 33);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_legacy_p_revisions_still_decode_after_rev33() {
        let seq = seq_inter(32, 32);
        let rgb0 = vec![70_u8; 32 * 32 * 3];
        let rgb1 = vec![95_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_legacy = crate::srsv2::rate_control::SrsV2EncodeSettings {
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 21, &st_legacy, None, None, None)
                .unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p = encode_yuv420_inter_payload(
            &seq,
            &y1,
            slot.as_ref(),
            1,
            21,
            &st_legacy,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p[3], 15);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev37_p_token_v2_compact_inter_roundtrip() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut rs = ResidualEncodeStats::default();
        let p = encode_yuv420_inter_payload(
            &seq,
            &y1,
            slot.as_ref(),
            1,
            24,
            &st_p,
            Some(&mut rs),
            None,
            None,
        )
        .unwrap();
        assert_eq!(p[3], 37);
        assert!(rs.residual_token_v2_bytes > 0);
        assert!(rs.residual_token_mode == Some(SrsV2ResidualTokenMode::TokenV2));
        assert!(rs.token_v2_eob_count > 0 || rs.token_v2_zero_runs > 0);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_rev37_malformed_inner_residual_tag_fails_decode() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut p =
            encode_yuv420_inter_payload(&seq, &y1, slot.as_ref(), 1, 24, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 37);
        let mb_cols = 2u32;
        let mb_rows = 2u32;
        let mut cur = compact_inter_payload_cursor_after_mv_grid(&p, 37, mb_cols, mb_rows);
        let flags = p[9];
        let block_aq_wire = flags & P_INTER_FLAG_BLOCK_AQ != 0;
        let mut corrupted = false;
        'outer: for _ in 0..mb_rows {
            for _ in 0..mb_cols {
                let pattern = p[cur];
                cur += 1;
                for si in 0..4usize {
                    let skip = (pattern & (1 << si)) != 0;
                    if skip {
                        continue;
                    }
                    if block_aq_wire {
                        cur += 1;
                    }
                    let chunk_len = read_u32(&p, &mut cur).unwrap() as usize;
                    let chunk_start = cur;
                    let tag_ix = chunk_start + 4;
                    if tag_ix < p.len() && p[chunk_start] == 1 && p[tag_ix] == TAG_RESIDUAL_TOKEN_V3
                    {
                        p[tag_ix] = 99;
                        corrupted = true;
                        break 'outer;
                    }
                    cur = chunk_start.saturating_add(chunk_len);
                }
            }
        }
        assert!(corrupted, "expected a TokenV2 residual chunk to corrupt");
        assert!(decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).is_err());
    }

    #[test]
    fn fr2_rev37_p_identical_ref_skip_blocks_decode() {
        let seq = seq_inter(64, 64);
        let rgb = vec![118_u8; 64 * 64 * 3];
        let y = rgb888_full_to_yuv420_bt709(&rgb, 64, 64, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            enable_skip_blocks: true,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y, None, 0, 28, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p =
            encode_yuv420_inter_payload(&seq, &y, slot.as_ref(), 1, 28, &st_p, None, None, None)
                .unwrap();
        assert_eq!(p[3], 37);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_default_p_still_not_rev37_without_token_v2() {
        let seq = seq_inter(32, 32);
        let mut rgb1 = vec![40_u8; 32 * 32 * 3];
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 3;
                let v = ((x.wrapping_mul(11)) ^ (y.wrapping_mul(17))) as u8;
                rgb1[i] = v;
                rgb1[i + 1] = v;
                rgb1[i + 2] = v;
            }
        }
        let rgb0 = vec![55_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_token_mode: SrsV2ResidualTokenMode::Legacy,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let p =
            encode_yuv420_inter_payload(&seq, &y1, slot.as_ref(), 1, 24, &st_p, None, None, None)
                .unwrap();
        assert_ne!(p[3], 37);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn moving_square_like_fr2_rev37_populates_token_v2_stats() {
        let w = 64u32;
        let h = 64u32;
        let seq = seq_inter(w, h);
        let mut rgb0 = vec![20_u8; (w * h * 3) as usize];
        for y in 20..44 {
            for x in 20..44 {
                let i = ((y * w + x) * 3) as usize;
                rgb0[i] = 240;
                rgb0[i + 1] = 240;
                rgb0[i + 2] = 240;
            }
        }
        let mut rgb1 = vec![20_u8; (w * h * 3) as usize];
        for y in 20..44 {
            for x in 24..48 {
                let i = ((y * w + x) * 3) as usize;
                rgb1[i] = 240;
                rgb1[i + 1] = 240;
                rgb1[i + 2] = 240;
            }
        }
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, w, h, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, w, h, ColorRange::Limited).unwrap();
        let st_key = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval: 30,
            motion_search_radius: 16,
            ..Default::default()
        };
        let st_p = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            keyframe_interval: 30,
            motion_search_radius: 16,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, 24, &st_key, None, None, None).unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let mut rs = ResidualEncodeStats::default();
        let p = encode_yuv420_inter_payload(
            &seq,
            &y1,
            slot.as_ref(),
            1,
            24,
            &st_p,
            Some(&mut rs),
            None,
            None,
        )
        .unwrap();
        assert_eq!(p[3], 37);
        assert!(rs.residual_token_v2_bytes > 0);
        assert!(rs.residual_token_v2_wire_blocks > 0);
        decode_yuv420_p_payload(&seq, &p, &slot.unwrap()).unwrap();
    }

    #[test]
    fn fr2_legacy_p_wire_revisions_decode_matrix_block1() {
        let seq = seq_inter(32, 32);
        let rgb0 = vec![70_u8; 32 * 32 * 3];
        let rgb1 = vec![95_u8; 32 * 32 * 3];
        let y0 = rgb888_full_to_yuv420_bt709(&rgb0, 32, 32, ColorRange::Limited).unwrap();
        let y1 = rgb888_full_to_yuv420_bt709(&rgb1, 32, 32, ColorRange::Limited).unwrap();
        let qp = 22_u8;
        let keyframe_interval = 30_u32;
        let motion_none = SrsV2MotionSearchMode::None;

        let intra_st = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            keyframe_interval,
            motion_search_mode: motion_none,
            ..Default::default()
        };
        let intra =
            encode_yuv420_inter_payload(&seq, &y0, None, 0, qp, &intra_st, None, None, None)
                .unwrap();
        let mut slot = None;
        decode_yuv420_srsv2_payload(&seq, &intra, &mut slot).unwrap();
        let ref_y = slot.unwrap();

        let check = |expect_rev: u8, st: SrsV2EncodeSettings| {
            let p =
                encode_yuv420_inter_payload(&seq, &y1, Some(&ref_y), 1, qp, &st, None, None, None)
                    .unwrap();
            assert_eq!(
                p[3], expect_rev,
                "unexpected revision byte for legacy matrix row"
            );
            decode_yuv420_p_payload(&seq, &p, &ref_y).unwrap();
        };

        check(
            2,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::Off,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            4,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Auto,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::Off,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            5,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::HalfPel,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            6,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Auto,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::HalfPel,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            8,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Auto,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::Off,
                block_aq_mode: SrsV2BlockAqMode::BlockDelta,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            9,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Auto,
                inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
                subpel_mode: SrsV2SubpelMode::HalfPel,
                block_aq_mode: SrsV2BlockAqMode::BlockDelta,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            15,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            17,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            19,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
                inter_partition_mode: SrsV2InterPartitionMode::Split8x8,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            20,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Explicit,
                inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
                entropy_model_mode: SrsV2EntropyModelMode::StaticV1,
                inter_partition_mode: SrsV2InterPartitionMode::Split8x8,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            25,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Auto,
                inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
                entropy_model_mode: SrsV2EntropyModelMode::ContextV1,
                inter_partition_mode: SrsV2InterPartitionMode::Split8x8,
                partition_syntax_mode: SrsV2PartitionSyntaxMode::V1Legacy,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            30,
            SrsV2EncodeSettings {
                residual_entropy: ResidualEntropy::Rans,
                residual_context_mode: SrsV2ResidualContextMode::ContextV1,
                inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
                entropy_model_mode: SrsV2EntropyModelMode::ContextV1,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
        check(
            33,
            SrsV2EncodeSettings {
                coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
                inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
                residual_entropy: ResidualEntropy::Auto,
                motion_search_mode: motion_none,
                enable_skip_blocks: false,
                keyframe_interval,
                ..Default::default()
            },
        );
    }

    #[test]
    fn fr2_rev33_rejects_var_partition_settings() {
        let seq = seq_inter(16, 16);
        let y = rgb888_full_to_yuv420_bt709(&vec![88_u8; 16 * 16 * 3], 16, 16, ColorRange::Limited)
            .unwrap();
        let st = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            inter_partition_mode: crate::srsv2::rate_control::SrsV2InterPartitionMode::Split8x8,
            residual_entropy: crate::srsv2::rate_control::ResidualEntropy::Auto,
            motion_search_mode: SrsV2MotionSearchMode::None,
            ..Default::default()
        };
        assert!(encode_yuv420_p_payload(&seq, &y, &y, 1, 22, &st, None, None, None).is_err());
    }
}
