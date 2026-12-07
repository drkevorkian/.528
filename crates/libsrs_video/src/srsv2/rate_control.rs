//! Encoder-side rate control: QP selection for benchmarks and future encode loops.

use super::deblock::SrsV2LoopFilterMode;
use super::error::SrsV2Error;
use super::limits::{
    MAX_MOTION_SEARCH_RADIUS, MAX_MOTION_VECTOR_PELS, MAX_SUBPEL_REFINEMENT_RADIUS,
};

/// Experimental residual coefficient context entropy (`TAG_CONTEXT_RANS_AC` in intra plane payloads and **P** luma chunks).
///
/// **Intra** uses **`FR2` rev29** when combined with adaptive residual entropy. **P** uses **`FR2` rev30** for strict
/// residual ContextV1 under [`SrsV2EncodeSettings::validate_residual_context_inter_residual`]; fixed-grid **P** with
/// [`SrsV2CoeffLayoutMode::CompactV1`] (no residual ContextV1) emits **`FR2` rev33** when **[`SrsV2TransformGroupingMode::Legacy8x8`]**, else **`FR2` rev35** for fixed-grid **P**. **B** encode rejects ContextV1 until **rev31**
/// ([`SrsV2EncodeSettings::validate_residual_context_b_frame`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2ResidualContextMode {
    /// Legacy behavior: [`ResidualEntropy`] only (explicit / static rANS / auto).
    #[default]
    Off,
    /// Multi-context static rANS over [`super::residual_tokens`] alphabet (opt-in; requires [`ResidualEntropy::Auto`] or [`ResidualEntropy::Rans`]).
    ContextV1,
}

/// How 8×8 residual blocks choose explicit tuples vs static rANS (`FR2` rev 3/4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResidualEntropy {
    /// Pick the smaller on-wire representation per block (never larger than explicit tuples).
    #[default]
    Auto,
    /// Legacy tuple stream only (`FR2` rev 1 / rev 2 layout).
    Explicit,
    /// Prefer rANS where coefficients fit the static alphabet (fails encode if not).
    Rans,
}

/// Opt-in experimental residual byte packing using [`super::residual_token_v2`] (**structured `FR2` tail tag**).
///
/// **Default** [`SrsV2ResidualTokenMode::Legacy`] preserves historical explicit / rANS / context block tails.
/// [`SrsV2ResidualTokenMode::TokenV2`] emits [`super::residual_entropy::TAG_RESIDUAL_TOKEN_V3`] and **does not** fall back
/// on encode failure (caller gets [`crate::srsv2::SrsV2Error`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2ResidualTokenMode {
    #[default]
    Legacy,
    TokenV2,
}

/// Opt-in counters for the legacy adaptive intra and non-RDO fixed-grid P audit.
#[derive(Debug, Clone, Default)]
pub struct LegacyResidualAudit {
    pub intra_blocks: u64,
    pub intra_nonzero: u64,
    pub inter_blocks: u64,
    pub inter_nonzero: u64,
    /// P chunk bodies only, excluding their outer length fields and skip masks.
    pub inter_chunk_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ResidualEncodeStats {
    /// None for regular encodes. The audit harness checks the actual FR2 revisions.
    pub legacy_residual_audit: Option<LegacyResidualAudit>,
    pub intra_explicit_blocks: u64,
    pub intra_rans_blocks: u64,
    /// Intra blocks coded with [`SrsV2ResidualContextMode::ContextV1`] (`TAG_CONTEXT_RANS_AC`).
    pub intra_context_residual_blocks: u64,
    /// Populated when **`FR2` rev32** intra CompactV1 ran on this encode call.
    pub intra_coeff_layout_mode: Option<SrsV2CoeffLayoutMode>,
    /// Settings scan mode recorded for rev32 telemetry (`Auto` = wire tag **3**).
    pub intra_coeff_scan_mode: Option<SrsV2CoeffScanMode>,
    pub intra_tx4x4_blocks: u64,
    pub intra_tx8x8_blocks: u64,
    /// Sum of per-block compact coefficient payloads + headers: rev32 intra (`pred` + resolved `scan` + `u16` len + body),
    /// plus rev33/rev35 fixed-grid **P** luma chunks (**`5`** bytes before body for rev33: tag + pred + scan + `u16` len; **`6`** before body for rev35: tag + grouping + scan + pred + `u16` len).
    pub coeff_layout_bytes: u64,
    /// Sum of [`crate::srsv2::transform_layout::estimate_coeff_layout_bytes`] (**Legacy**) per compact block/chunk,
    /// plus rev32 **`1` byte per plane** header (and per-MB transform tag when mixed).
    pub coeff_legacy_estimated_bytes: u64,
    /// Per-block `(legacy_estimate − compact_wire)` sum (may be negative when compact is larger).
    pub coeff_layout_savings_bytes: i64,
    /// `100 * coeff_layout_savings_bytes / coeff_legacy_estimated_bytes`, or `0` if estimate is zero.
    pub coeff_layout_savings_percent: f64,
    pub p_explicit_chunks: u64,
    pub p_rans_chunks: u64,
    /// **`FR2` rev33**/**rev35** P luma 8×8 chunks using [`super::residual_entropy::TAG_P_RESIDUAL_COMPACT_V1`] or [`super::residual_entropy::TAG_P_RESIDUAL_TRANSFORM_GROUP_V35`] (compact bitmap + scan-ordered coeffs).
    pub p_compact_coeff_chunks: u64,
    /// Sum of on-wire bytes for [`Self::p_compact_coeff_chunks`] (chunk payload only, excluding outer `u32` length).
    pub p_compact_coeff_payload_bytes: u64,

    /// True when [`SrsV2ResidualContextMode::ContextV1`] was enabled for this encode call (intra and/or P).
    pub residual_context_enabled: bool,
    /// Count of **`TAG_CONTEXT_RANS_AC`** tails (intra blocks + **P** adaptive chunks).
    pub residual_context_blocks: u64,
    /// Sum of context residual tail bytes (`1` tag + `2` length + blob) for [`Self::residual_context_blocks`].
    pub residual_context_bytes: u64,
    /// Sum of per-block estimates of the smaller non-context tail (`min`(explicit AC tail, static rANS tail)).
    pub residual_static_bytes_estimate: u64,
    /// Aggregate `max(0, estimate − context_tail)` over context blocks (best-effort “would have spent more” proxy).
    pub residual_context_savings_bytes: u64,
    /// `100 * residual_context_savings_bytes / residual_static_bytes_estimate`, or `0` if estimate is zero.
    pub residual_context_savings_percent: f64,
    /// Context blocks whose tail was larger than [`Self::residual_static_bytes_estimate`] contribution for that block.
    pub residual_context_failed_blocks: u64,

    /// Populated when **`FR2` rev34** intra or **`FR2` rev35** **P** compact (transform grouping) ran on this encode call.
    pub intra_transform_grouping_mode: Option<SrsV2TransformGroupingMode>,
    /// Populated when **`FR2` rev34** intra ran on this encode call.
    pub intra_transform_decision_mode: Option<SrsV2TransformDecisionMode>,
    /// Rev34 intra / rev35 **P** chunks: **8×8** regions coded as **Tx8×8** / Single8×8.
    pub single_8x8_blocks: u64,
    /// Rev34 intra / rev35 **P** chunks: **8×8** regions coded as **Tx4×4** / Four4×4.
    pub four_4x4_blocks: u64,
    /// Sum of rev34 plane headers + per-MB `(grouping + scan + pred + u16 len + compact body)` bytes (Y+U+V), plus rev35 **P** per-chunk grouping overhead (no plane header).
    pub transform_grouping_bytes: u64,
    /// Sum of per-block [`crate::srsv2::transform_layout::estimate_coeff_layout_bytes`] (**Legacy**) for rev34/rev35 grouping blocks.
    pub legacy_transform_estimated_bytes: u64,
    /// `legacy_transform_estimated_bytes − transform_grouping_bytes` contribution per MB (may be negative).
    pub transform_grouping_savings_bytes: i64,
    /// `100 * transform_grouping_savings_bytes / legacy_transform_estimated_bytes`, or **`0`** if legacy estimate is zero.
    pub transform_grouping_savings_percent: f64,

    /// Sum of static **rANS AC blob** lengths (**excluding** tag/symbol-count wrappers) for blocks where v1 tokenization fits (**[`super::residual_tokens`]** range).
    ///
    /// Paired with [`Self::residual_token_v2_ac_body_bytes`] on the **same** subset (**[`Self::residual_token_compare_block_count`]** blocks).
    pub residual_token_v1_rans_ac_body_bytes: u64,
    /// Experimental [`super::residual_token_v2`] simulated AC payload sizes on that subset.
    pub residual_token_v2_ac_body_bytes: u64,
    /// Blocks counted toward residual-token v1 vs v2 simulation (**subset where legacy rANS symbols fit**).
    pub residual_token_compare_block_count: u64,

    /// Intra / adaptive **P** 8×8 blocks whose residual tail used [`super::residual_entropy::TAG_RESIDUAL_TOKEN_V3`].
    pub residual_token_v2_wire_blocks: u64,

    /// Set by [`super::frame_codec::encode_yuv420_intra_payload`] for **`FR2` rev36** only; gates rev36 telemetry in residual encode.
    pub(crate) intra_rev36_residual_wire: bool,
    /// Set by [`super::p_frame_codec::encode_yuv420_p_payload`] for **`FR2` rev37** only; gates strict TokenV2 tail telemetry (includes outer **`0x01`** wrapper byte per **P** chunk).
    pub(crate) p_rev37_residual_token_v2_wire: bool,
    /// Populated on **`FR2` rev36** intra: [`SrsV2ResidualTokenMode::TokenV2`].
    pub residual_token_mode: Option<SrsV2ResidualTokenMode>,
    /// Sum of per-block intra residual tails (`mode` + DC + [`super::residual_entropy::TAG_RESIDUAL_TOKEN_V3`] + `u16` len + structured v3 blob) for rev36.
    pub residual_token_v2_bytes: u64,
    /// Sum of per-block `min`(explicit tuples size, static rANS size) estimates aligned to the same rev36 blocks.
    pub residual_legacy_estimated_bytes: u64,
    /// `residual_legacy_estimated_bytes − residual_token_v2_bytes` contribution per block (may be negative).
    pub residual_token_v2_savings_bytes: i64,
    /// `100 * residual_token_v2_savings_bytes / residual_legacy_estimated_bytes`, or **`0`** if legacy estimate is zero.
    pub residual_token_v2_savings_percent: f64,
    /// Count of zero-run tokens across rev36 TokenV2 blocks.
    pub token_v2_zero_runs: u64,
    /// Count of [`super::residual_token_v2::ResidualTokenV2::EndOfBlock`] tokens across rev36 blocks.
    pub token_v2_eob_count: u64,
    /// Count of large-magnitude coefficient tokens across rev36 blocks.
    pub token_v2_large_coeff_count: u64,
}

impl ResidualEncodeStats {
    /// Recompute [`Self::residual_context_savings_percent`] from accumulated byte counters (call after a frame).
    pub fn finalize_residual_context_derived(&mut self) {
        self.residual_context_savings_percent = if self.residual_static_bytes_estimate > 0 {
            100.0 * self.residual_context_savings_bytes as f64
                / self.residual_static_bytes_estimate as f64
        } else {
            0.0
        };
    }

    /// Recompute [`Self::coeff_layout_savings_percent`] after rev32 intra and/or rev33/rev35 **P** compact encode (uses [`Self::coeff_legacy_estimated_bytes`]).
    pub fn finalize_coeff_layout_derived(&mut self) {
        self.coeff_layout_savings_percent = if self.coeff_legacy_estimated_bytes > 0 {
            100.0 * self.coeff_layout_savings_bytes as f64
                / self.coeff_legacy_estimated_bytes as f64
        } else {
            0.0
        };
    }

    /// Recompute [`Self::transform_grouping_savings_percent`] after **`FR2` rev34** intra or **rev35** **P** encode.
    pub fn finalize_transform_grouping_derived(&mut self) {
        self.transform_grouping_savings_percent = if self.legacy_transform_estimated_bytes > 0 {
            100.0 * self.transform_grouping_savings_bytes as f64
                / self.legacy_transform_estimated_bytes as f64
        } else {
            0.0
        };
    }

    /// Recompute [`Self::residual_token_v2_savings_percent`] after **`FR2` rev36** intra or **rev37** **P** encode (uses [`Self::residual_legacy_estimated_bytes`]).
    pub fn finalize_residual_token_v2_derived(&mut self) {
        self.residual_token_v2_savings_percent = if self.residual_legacy_estimated_bytes > 0 {
            100.0 * self.residual_token_v2_savings_bytes as f64
                / self.residual_legacy_estimated_bytes as f64
        } else {
            0.0
        };
    }
}

/// High-level rate-control strategy (bench / encoder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2RateControlMode {
    /// Use [`SrsV2EncodeSettings::quantizer`] for every frame (clamped to min/max QP).
    #[default]
    FixedQp,
    /// Use [`SrsV2EncodeSettings::quality`] as the QP index directly (CRF-like: **lower number ⇒ lower QP ⇒ higher quality**), clamped.
    ConstantQuality,
    /// Adapt QP toward [`SrsV2EncodeSettings::target_bitrate_kbps`] using per-frame payload sizes.
    TargetBitrate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrsV2RateControlError {
    InvalidQpRange { min_qp: u8, max_qp: u8 },
    ZeroTargetBitrate,
    QualityRequiredForConstantQuality,
    TargetBitrateRequiredForTargetBitrateMode,
    InvalidFps { fps_num: u32, fps_den: u32 },
}

impl std::fmt::Display for SrsV2RateControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidQpRange { min_qp, max_qp } => {
                write!(f, "min_qp ({min_qp}) must be <= max_qp ({max_qp})")
            }
            Self::ZeroTargetBitrate => write!(f, "target_bitrate_kbps must be non-zero"),
            Self::QualityRequiredForConstantQuality => {
                write!(f, "constant-quality mode requires settings.quality")
            }
            Self::TargetBitrateRequiredForTargetBitrateMode => {
                write!(
                    f,
                    "target-bitrate mode requires settings.target_bitrate_kbps"
                )
            }
            Self::InvalidFps { fps_num, fps_den } => {
                write!(f, "invalid fps {fps_num}/{fps_den} (fps_num must be > 0)")
            }
        }
    }
}

impl std::error::Error for SrsV2RateControlError {}

/// Experimental adaptive quantization mode (frame-level effective QP in this slice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2AdaptiveQuantizationMode {
    #[default]
    Off,
    Activity,
    EdgeAware,
    ScreenAware,
}

/// Per-**8×8** QP delta on wire (`FR2` rev **7**/**8**/**9**). Legacy payloads omit deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2BlockAqMode {
    #[default]
    Off,
    /// Same bitstream as **`Off`**; label for “frame QP only” tooling.
    FrameOnly,
    /// Emit versioned block **`qp_delta`** syntax (requires adaptive residual path where defined).
    BlockDelta,
}

/// Sub-pixel motion refinement (luma). **`Off`** keeps legacy `FR2` rev **2**/**4** integer MVs only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2SubpelMode {
    #[default]
    Off,
    /// Half-pel on the quarter-pel grid (`FR2` rev **5**/**6**); chroma uses integer `mv_q/8`.
    HalfPel,
}

/// Integer-pel motion search strategy for experimental P-frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2MotionSearchMode {
    /// Full search within [`SrsV2EncodeSettings::motion_search_radius`] (legacy behavior).
    #[default]
    ExhaustiveSmall,
    None,
    Diamond,
    Hex,
    Hierarchical,
}

/// Experimental **inter macroblock header** packing (`FR2` rev **15**/**17** P, **16**/**18** B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2InterSyntaxMode {
    /// Legacy fixed-width MV tuples (`FR2` rev **2**/**4**/**5**/**6**/**8**/**9**).
    #[default]
    RawLegacy,
    /// Varint MV deltas after median prediction (`FR2` rev **15** P / **16** B).
    CompactV1,
    /// Compact MV bytes wrapped with static rANS (`FR2` rev **17** P / **18** B).
    EntropyV1,
}

/// Which **inter MV entropy** tables apply (**rev17**/**23**, **18**/**24**, **20**/**25** families).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2EntropyModelMode {
    /// Single static rANS model over MV bytes (**`FR2` rev17 / rev18 / rev20**).
    #[default]
    StaticV1,
    /// Deterministic per-context static frequency tables (**`FR2` rev23 / rev24 / rev25**); experimental, not CABAC-class.
    ContextV1,
}

/// Experimental **rate–distortion** mode pick (bounded candidates; not production RDO).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2RdoMode {
    #[default]
    Off,
    /// Compare a tiny candidate set per MB (e.g. ME MV vs zero MV) using λ·estimated bits + distortion proxy.
    Fast,
}

/// Experimental **inter luma partition** per 16×16 macroblock (`FR2` rev **19**–**22** only).
///
/// **`Fixed16x16`** keeps legacy **`FR2` rev 2–17** wiring; other modes require compact/entropy inter syntax and emit **rev 19+**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2InterPartitionMode {
    /// Legacy single MV + four 8×8 residual slots (`FR2` rev **2**–**17** family).
    #[default]
    Fixed16x16,
    /// Four 8×8 partitions with independent MVs each.
    Split8x8,
    /// Two horizontal 16×8 partitions.
    Rect16x8,
    /// Two vertical 8×16 partitions.
    Rect8x16,
    /// Bounded heuristic: compare 16×16 vs 8×8 first; optionally adds rect partitions when cheap.
    AutoFast,
}

/// Residual transform size for **`FR2` rev 19+** partition payloads (per 8×8 luma sub-region unless noted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrsV2TransformSize {
    /// Four 4×4 DCT blocks inside each 8×8 residual region.
    Tx4x4,
    /// Single 8×8 DCT (baseline SRSV2 path).
    Tx8x8,
    /// Parser marker only in this slice — encoder must not emit; decoder rejects if signaled.
    Tx16x16Candidate,
}

/// Encoder transform selection for partitioned **P**/**B** (`FR2` rev **19**+).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2TransformSizeMode {
    /// Pick **Tx8x8** vs **Tx4x4** per 8×8 region using a deterministic detail heuristic.
    #[default]
    Auto,
    Force4x4,
    Force8x8,
}

/// Coefficient **layout** container for optional telemetry / future wire (`transform_layout` module).
///
/// Does **not** alter `FR2` payloads until explicitly integrated; defaults match legacy encoder paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2CoeffLayoutMode {
    /// Legacy scanned coefficient ordering assumptions (current behavior).
    #[default]
    Legacy,
    /// Experimental sparse bitmap layout (`S2TL`); opt-in only.
    CompactV1,
}

/// Scan order hint for coefficient layout (paired with [`SrsV2CoeffLayoutMode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2CoeffScanMode {
    #[default]
    ZigZag,
    GroupedLowFirst,
    RunOptimized,
    /// Per-block heuristic when wired to [`crate::srsv2::transform_layout::choose_coeff_scan`].
    Auto,
}

/// Per **8×8** luma residual: baseline single **8×8** spectral layout vs **four 4×4** vs automatic choice (`FR2` rev32 intra compact when wired).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2TransformGroupingMode {
    /// Historical baseline: uniform **Tx8×8** macroblocks (no per-MB transform byte on rev32 plane tag **`1`**).
    #[default]
    Legacy8x8,
    /// Opt-in: every macroblock uses **Tx4×4** (rev32 plane tag **`2`** with per-MB transform **`0`**).
    Four4x4,
    /// Opt-in: encoder chooses **Tx8×8** vs **Tx4×4** per macroblock via [`SrsV2TransformDecisionMode`] (requires [`SrsV2TransformDecisionMode::ResidualAware`] or [`SrsV2TransformDecisionMode::RdoFast`]).
    AutoByResidual,
}

/// Transform-size **decision** policy for layout / future coefficient packaging (orthogonal to [`SrsV2TransformSizeMode`] on inter).
///
/// Encoder paths still read [`SrsV2TransformSizeMode`] for partitioned inter; this enum reserves **intra / layout**
/// steering without changing emitted bytes until explicitly wired. **[`Legacy`]** matches historical baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2TransformDecisionMode {
    /// Historical baseline: deterministic intra/residual behavior unchanged from pre-settings wiring.
    #[default]
    Legacy,
    /// Prefer **Tx8×8** on smooth blocks and **Tx4×4** on high-detail blocks using [`crate::srsv2::transform_layout`] heuristics when integrated (pair with [`SrsV2TransformGroupingMode::Four4x4`] or [`SrsV2TransformGroupingMode::AutoByResidual`]).
    ResidualAware,
    /// Align transform picks with fast encoder RDO — requires [`SrsV2RdoMode::Fast`].
    RdoFast,
}

/// Structured failures from [`SrsV2EncodeSettings::validate_coeff_layout_settings`] and related layout hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrsV2CoeffLayoutSettingsError {
    /// [`SrsV2TransformDecisionMode::RdoFast`] requires [`SrsV2RdoMode::Fast`].
    RdoFastRequiresRdoModeFast,
    /// [`SrsV2TransformSize::Tx16x16Candidate`] is wire/parser-only until a full encoder path exists.
    Tx16x16TransformNotImplemented,
    /// [`SrsV2TransformDecisionMode::Legacy`] pairs only with [`SrsV2TransformGroupingMode::Legacy8x8`]; opt-in grouping requires [`SrsV2TransformDecisionMode::ResidualAware`] or [`SrsV2TransformDecisionMode::RdoFast`].
    InconsistentTransformGroupingAndDecision,
}

impl std::fmt::Display for SrsV2CoeffLayoutSettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RdoFastRequiresRdoModeFast => {
                write!(f, "transform_decision_mode RdoFast requires rdo_mode Fast",)
            }
            Self::Tx16x16TransformNotImplemented => write!(
                f,
                "Tx16x16 transform size is not implemented for encode (use Tx4x4 or Tx8x8)"
            ),
            Self::InconsistentTransformGroupingAndDecision => write!(
                f,
                "transform_grouping_mode and transform_decision_mode are inconsistent (Legacy pairs only with Legacy8x8; Four4x4/AutoByResidual require ResidualAware or RdoFast)",
            ),
        }
    }
}

impl std::error::Error for SrsV2CoeffLayoutSettingsError {}

impl SrsV2TransformSize {
    /// Returns [`Ok`] for transform sizes the encoder may emit today (**Tx4×4**, **Tx8×8**).
    ///
    /// [`SrsV2TransformSize::Tx16x16Candidate`] remains unsupported for encode until fully implemented.
    pub fn validate_supported_for_encode(self) -> Result<(), SrsV2CoeffLayoutSettingsError> {
        match self {
            Self::Tx4x4 | Self::Tx8x8 => Ok(()),
            Self::Tx16x16Candidate => {
                Err(SrsV2CoeffLayoutSettingsError::Tx16x16TransformNotImplemented)
            }
        }
    }
}

impl From<SrsV2CoeffLayoutSettingsError> for SrsV2Error {
    fn from(e: SrsV2CoeffLayoutSettingsError) -> Self {
        match e {
            SrsV2CoeffLayoutSettingsError::RdoFastRequiresRdoModeFast => SrsV2Error::Unsupported(
                "coeff_layout: transform_decision_mode RdoFast requires rdo_mode Fast",
            ),
            SrsV2CoeffLayoutSettingsError::Tx16x16TransformNotImplemented => {
                SrsV2Error::Unsupported(
                    "coeff_layout: Tx16x16 transform size is not implemented for encode",
                )
            }
            SrsV2CoeffLayoutSettingsError::InconsistentTransformGroupingAndDecision => {
                SrsV2Error::Unsupported(
                    "coeff_layout: transform_grouping_mode and transform_decision_mode are inconsistent",
                )
            }
        }
    }
}

/// How **`AutoFast`** weighs **SAD** vs estimated side-information (`FR2` rev **19**+).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2PartitionCostModel {
    /// Legacy **AutoFast**: **SAD** plus fixed integer penalties — identical to pre–cost-model behavior.
    #[default]
    SadOnly,
    /// **SAD + λ ×** isolated compact **MV** bytes + configurable PU / split penalties (no residual re-encode).
    HeaderAware,
    /// **SAD + λ ×** (**MV** + isolated residual body bytes) per macroblock (**bounded** buffers).
    RdoFast,
}

/// **`FR2` rev19** partition map encoding on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2PartitionMapEncoding {
    /// One byte per macroblock (original layout).
    #[default]
    LegacyPerMb,
    /// Run-length map using **`P_INTER_FLAG_PACKED_PART_MAP`** (flags bit **3**).
    RleRuns,
}

/// Macroblock partition **map** layout for variable **`P`** (`FR2` rev **19**–**20**/**25** vs **27**–**28**).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2PartitionSyntaxMode {
    /// Legacy inline or RLE-packed map per rev **19** / **20** / **25**.
    #[default]
    V1Legacy,
    /// Length-prefixed [`crate::srsv2::partition_syntax_v2`] map + MV-share blob prefix (`FR2` rev **27** / **28**).
    V2RleMvShare,
}

/// Experimental **B-frame** motion / blend search (`FR2` rev **13** integer MVs, rev **14** half-pel MVs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SrsV2BMotionSearchMode {
    /// Zero MVs; per-MB blend chosen by SAD among forward / backward / average (`FR2` rev **13**).
    #[default]
    Off,
    /// Reserved alias for tooling; currently identical to [`Off`].
    ReuseP,
    /// Independent integer search on backward ref **A** and forward ref **B**, then pick blend by SAD.
    IndependentForwardBackward,
    /// Like [`IndependentForwardBackward`], then half-pel refinement on the quarter-pel grid (`FR2` rev **14**).
    IndependentForwardBackwardHalfPel,
}

#[derive(Debug, Clone)]
pub struct SrsV2EncodeSettings {
    pub quantizer: u8,
    pub rate_control_mode: SrsV2RateControlMode,
    /// **ConstantQuality**: treated as QP index 1..=51 — lower value ⇒ lower QP ⇒ higher quality (CRF-like).
    pub quality: Option<u8>,
    pub target_bitrate_kbps: Option<u32>,
    pub max_bitrate_kbps: Option<u32>,
    pub min_qp: u8,
    pub max_qp: u8,
    /// Maximum QP delta magnitude applied in one frame for [`SrsV2RateControlMode::TargetBitrate`].
    pub qp_step_limit_per_frame: u8,
    /// Force an I-frame every N frames (1 = all-intra). Frame 0 is always I.
    pub keyframe_interval: u32,
    /// Half-side of integer-pel ME window for experimental P-frames (clamped in encoder).
    pub motion_search_radius: i16,
    pub tune_quality_vs_speed: u8,
    pub residual_entropy: ResidualEntropy,
    /// Intra-only experimental context residual entropy (**default** [`SrsV2ResidualContextMode::Off`]).
    pub residual_context_mode: SrsV2ResidualContextMode,
    /// Experimental [`super::residual_token_v2`] block tails on intra / adaptive **P** paths (**default** [`SrsV2ResidualTokenMode::Legacy`]).
    pub residual_token_mode: SrsV2ResidualTokenMode,

    pub adaptive_quantization_mode: SrsV2AdaptiveQuantizationMode,
    pub aq_strength: u8,
    pub min_block_qp_delta: i8,
    pub max_block_qp_delta: i8,

    pub motion_search_mode: SrsV2MotionSearchMode,
    /// Experimental B-frame motion search (`FR2` rev **13**/**14**).
    pub b_motion_search_mode: SrsV2BMotionSearchMode,
    /// Per-MB weighted prediction candidates (`FR2` rev **14** only on wire); **`false`** preserves rev **13** behavior.
    pub b_weighted_prediction: bool,
    /// When non-zero, motion search may stop early once best SAD ≤ threshold.
    pub early_exit_sad_threshold: u32,
    pub enable_skip_blocks: bool,

    pub subpel_mode: SrsV2SubpelMode,
    /// Half-pel refinement radius: **`0`** skips the eight half-pel probes; **`1`** runs one ring (default).
    pub subpel_refinement_radius: u8,

    pub block_aq_mode: SrsV2BlockAqMode,

    pub loop_filter_mode: SrsV2LoopFilterMode,
    /// Written to the sequence header when [`SrsV2LoopFilterMode::SimpleDeblock`] is selected; **`0`** uses codec default strength.
    pub deblock_strength: u8,

    /// Experimental compact / entropy inter MV syntax (**default** [`SrsV2InterSyntaxMode::RawLegacy`]).
    pub inter_syntax_mode: SrsV2InterSyntaxMode,
    /// Experimental fast RDO (**default** [`SrsV2RdoMode::Off`]).
    pub rdo_mode: SrsV2RdoMode,
    /// Fixed-point λ scale for [`SrsV2RdoMode::Fast`] (**256 ≈ 1.0**).
    pub rdo_lambda_scale: u16,

    /// Experimental variable inter partitions (**default** [`SrsV2InterPartitionMode::Fixed16x16`]).
    pub inter_partition_mode: SrsV2InterPartitionMode,
    /// Reserved partition-tree depth cap (**`0`** = default non-recursive layouts only).
    pub max_partition_depth: u8,
    /// Extra λ scale for partition-mode decisions (**256 ≈ 1.0**); multiplied with [`rdo_lambda_effective`].
    pub partition_rdo_lambda_scale: u16,
    /// Transform choice for **`FR2` rev 19+** partitioned residuals.
    pub transform_size_mode: SrsV2TransformSizeMode,

    /// **`AutoFast`** cost model (**default** [`SrsV2PartitionCostModel::SadOnly`] — legacy behavior).
    pub partition_cost_model: SrsV2PartitionCostModel,
    /// Fixed-point scale (**256 ≈ 1.0**) — extra disincentive for **split8×8** vs **16×16** in [`SrsV2PartitionCostModel::HeaderAware`].
    pub partition_split_penalty: u16,
    /// Fixed-point weight (**256 ≈ 1.0**) on isolated **MV** compact bytes in [`SrsV2PartitionCostModel::HeaderAware`].
    pub partition_mv_penalty: u16,
    /// Fixed-point weight on extra partition-units (beyond one) in [`SrsV2PartitionCostModel::HeaderAware`].
    pub partition_header_penalty: u16,
    /// Fixed-point scale on (**MV + residual**) byte term in [`SrsV2PartitionCostModel::RdoFast`].
    pub partition_quality_bias: u16,
    /// **`FR2` rev19** partition map packing (**default** legacy one-byte-per-MB).
    pub partition_map_encoding: SrsV2PartitionMapEncoding,
    /// Partition map serializer for variable-inter-**P** (**default** [`SrsV2PartitionSyntaxMode::V1Legacy`]).
    pub partition_syntax_mode: SrsV2PartitionSyntaxMode,

    /// Inter MV entropy (**default** [`SrsV2EntropyModelMode::StaticV1`]).
    pub entropy_model_mode: SrsV2EntropyModelMode,
    /// Fixed-point bias (**256 ≈ 1 “byte”**) added to partition **RDO** byte estimates (`FR2` rev19+ tools).
    pub rdo_partition_byte_bias: i16,

    /// Coefficient layout telemetry / future wire (**default** [`SrsV2CoeffLayoutMode::Legacy`] — no output change).
    pub coeff_layout_mode: SrsV2CoeffLayoutMode,
    /// Coefficient scan for layout (**default** [`SrsV2CoeffScanMode::ZigZag`]).
    pub coeff_scan_mode: SrsV2CoeffScanMode,
    /// Transform grouping for layout (**default** [`SrsV2TransformGroupingMode::Legacy8x8`] — same bytes as before this setting existed).
    pub transform_grouping_mode: SrsV2TransformGroupingMode,
    /// Transform decision for layout (**default** [`SrsV2TransformDecisionMode::Legacy`]).
    pub transform_decision_mode: SrsV2TransformDecisionMode,
}

impl Default for SrsV2EncodeSettings {
    fn default() -> Self {
        Self {
            quantizer: 24,
            rate_control_mode: SrsV2RateControlMode::FixedQp,
            quality: None,
            target_bitrate_kbps: None,
            max_bitrate_kbps: None,
            min_qp: 4,
            max_qp: 51,
            qp_step_limit_per_frame: 2,
            keyframe_interval: 60,
            motion_search_radius: 16,
            tune_quality_vs_speed: 50,
            residual_entropy: ResidualEntropy::Auto,
            residual_context_mode: SrsV2ResidualContextMode::Off,
            residual_token_mode: SrsV2ResidualTokenMode::Legacy,

            adaptive_quantization_mode: SrsV2AdaptiveQuantizationMode::Off,
            aq_strength: 4,
            min_block_qp_delta: -6,
            max_block_qp_delta: 6,

            motion_search_mode: SrsV2MotionSearchMode::ExhaustiveSmall,
            b_motion_search_mode: SrsV2BMotionSearchMode::Off,
            b_weighted_prediction: false,
            early_exit_sad_threshold: 0,
            enable_skip_blocks: true,

            subpel_mode: SrsV2SubpelMode::Off,
            subpel_refinement_radius: 1,

            block_aq_mode: SrsV2BlockAqMode::Off,

            loop_filter_mode: SrsV2LoopFilterMode::Off,
            deblock_strength: 0,

            inter_syntax_mode: SrsV2InterSyntaxMode::RawLegacy,
            rdo_mode: SrsV2RdoMode::Off,
            rdo_lambda_scale: 256,

            inter_partition_mode: SrsV2InterPartitionMode::Fixed16x16,
            max_partition_depth: 0,
            partition_rdo_lambda_scale: 256,
            transform_size_mode: SrsV2TransformSizeMode::Auto,

            partition_cost_model: SrsV2PartitionCostModel::SadOnly,
            partition_split_penalty: 3072,
            partition_mv_penalty: 256,
            partition_header_penalty: 512,
            partition_quality_bias: 256,
            partition_map_encoding: SrsV2PartitionMapEncoding::LegacyPerMb,
            partition_syntax_mode: SrsV2PartitionSyntaxMode::V1Legacy,

            entropy_model_mode: SrsV2EntropyModelMode::StaticV1,
            rdo_partition_byte_bias: 0,

            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            coeff_scan_mode: SrsV2CoeffScanMode::ZigZag,
            transform_grouping_mode: SrsV2TransformGroupingMode::Legacy8x8,
            transform_decision_mode: SrsV2TransformDecisionMode::Legacy,
        }
    }
}

/// Effective λ for [`SrsV2RdoMode::Fast`] combining QP-derived scale and [`SrsV2EncodeSettings::rdo_lambda_scale`].
#[inline]
pub fn rdo_lambda_effective(settings: &SrsV2EncodeSettings, qp: u8) -> i64 {
    rdo_lambda_fp_from_qp(qp).saturating_mul(i64::from(settings.rdo_lambda_scale)) / 256
}

/// Integer λ≈ `0.85 * 2^((qp-12)/3)` scaled by **256** (clamped).
pub fn rdo_lambda_fp_from_qp(qp: u8) -> i64 {
    let q = i64::from(qp);
    let exp = ((q - 12) / 3).clamp(-8, 16);
    let mut pow = 256i64;
    if exp >= 0 {
        pow <<= exp.min(16);
    } else {
        pow >>= (-exp).min(8);
    }
    (217 * pow) / 256
}

impl SrsV2EncodeSettings {
    /// [`SrsV2TransformDecisionMode::Legacy`] iff [`SrsV2TransformGroupingMode::Legacy8x8`]; opt-in grouping requires [`SrsV2TransformDecisionMode::ResidualAware`] or [`SrsV2TransformDecisionMode::RdoFast`].
    pub fn transform_grouping_matches_decision_mode(&self) -> bool {
        matches!(
            (self.transform_decision_mode, self.transform_grouping_mode),
            (
                SrsV2TransformDecisionMode::Legacy,
                SrsV2TransformGroupingMode::Legacy8x8
            )
        ) || matches!(
            (self.transform_decision_mode, self.transform_grouping_mode,),
            (
                SrsV2TransformDecisionMode::ResidualAware | SrsV2TransformDecisionMode::RdoFast,
                SrsV2TransformGroupingMode::Four4x4 | SrsV2TransformGroupingMode::AutoByResidual,
            )
        )
    }

    /// [`SrsV2ResidualContextMode::ContextV1`] requires adaptive residual entropy (not [`ResidualEntropy::Explicit`]).
    pub fn validate_residual_context_mode(&self) -> Result<(), SrsV2Error> {
        match self.residual_context_mode {
            SrsV2ResidualContextMode::Off => Ok(()),
            SrsV2ResidualContextMode::ContextV1 => {
                if matches!(self.residual_entropy, ResidualEntropy::Explicit) {
                    Err(SrsV2Error::syntax(
                        "residual_context_mode ContextV1 requires residual_entropy Auto or Rans",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// **`P`** frames may use [`SrsV2ResidualContextMode::ContextV1`] only when emitting **`FR2` rev30**
    /// (`EntropyV1` inter syntax + [`SrsV2EntropyModelMode::ContextV1`] MV + fixed **16×16** partitions).
    ///
    /// **`B`** frames: use [`Self::validate_residual_context_b_frame`] on B encode entry points (**`FR2` rev31** reserved).
    pub fn validate_residual_context_inter_residual(&self) -> Result<(), SrsV2Error> {
        if !matches!(
            (self.residual_context_mode, self.residual_entropy),
            (
                SrsV2ResidualContextMode::ContextV1,
                ResidualEntropy::Auto | ResidualEntropy::Rans
            )
        ) {
            return Ok(());
        }
        if self.inter_partition_mode != SrsV2InterPartitionMode::Fixed16x16 {
            return Err(SrsV2Error::syntax(
                "residual_context_mode ContextV1 for P requires fixed 16×16 partitions (FR2 rev30)",
            ));
        }
        if self.inter_syntax_mode != SrsV2InterSyntaxMode::EntropyV1 {
            return Err(SrsV2Error::syntax(
                "residual_context_mode ContextV1 for P requires inter_syntax_mode EntropyV1 (FR2 rev30)",
            ));
        }
        if self.entropy_model_mode != SrsV2EntropyModelMode::ContextV1 {
            return Err(SrsV2Error::syntax(
                "residual_context_mode ContextV1 for P requires entropy_model_mode ContextV1 (FR2 rev30)",
            ));
        }
        Ok(())
    }

    /// **B** encode rejects [`SrsV2ResidualContextMode::ContextV1`] until **`FR2` rev31** residual wiring exists.
    pub fn validate_residual_context_b_frame(&self) -> Result<(), SrsV2Error> {
        if !matches!(
            (self.residual_context_mode, self.residual_entropy),
            (
                SrsV2ResidualContextMode::ContextV1,
                ResidualEntropy::Auto | ResidualEntropy::Rans
            )
        ) {
            return Ok(());
        }
        Err(SrsV2Error::Unsupported(
            "residual_context_mode ContextV1 for B frames is not implemented in this slice (FR2 rev31 reserved)",
        ))
    }

    /// [`SrsV2EntropyModelMode::ContextV1`] requires [`SrsV2InterSyntaxMode::EntropyV1`] (no silent downgrade).
    pub fn validate_entropy_model_inter(&self) -> Result<(), SrsV2Error> {
        match self.entropy_model_mode {
            SrsV2EntropyModelMode::StaticV1 => Ok(()),
            SrsV2EntropyModelMode::ContextV1 => {
                if self.inter_syntax_mode != SrsV2InterSyntaxMode::EntropyV1 {
                    Err(SrsV2Error::syntax(
                        "ContextV1 entropy requires inter_syntax_mode EntropyV1",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// [`SrsV2PartitionSyntaxMode::V2RleMvShare`] applies only on the variable-partition **P** path — reject incoherent pairings early.
    pub fn validate_partition_syntax_inter(&self) -> Result<(), SrsV2Error> {
        match self.partition_syntax_mode {
            SrsV2PartitionSyntaxMode::V1Legacy => Ok(()),
            SrsV2PartitionSyntaxMode::V2RleMvShare => {
                if self.inter_partition_mode == SrsV2InterPartitionMode::Fixed16x16 {
                    Err(SrsV2Error::syntax(
                        "V2RleMvShare requires a non-fixed inter_partition_mode",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Validate coefficient layout settings (encoding entry points should call this).
    ///
    /// Rejects incoherent combinations early; defaults preserve legacy output.
    ///
    /// - **[`SrsV2CoeffLayoutMode::CompactV1`]** is **opt-in** (default remains **[`Legacy`]** — same bytes as before these settings existed).
    /// - **[`SrsV2TransformDecisionMode::Legacy`]** pairs only with [`SrsV2TransformGroupingMode::Legacy8x8`]; **[`SrsV2TransformGroupingMode::Four4x4`]**
    ///   / **[`AutoByResidual`]** require **[`SrsV2TransformDecisionMode::ResidualAware`]** or **[`RdoFast`]** (with **`rdo_mode`** **`Fast`** for **`RdoFast`**).
    /// - **[`SrsV2TransformSize::Tx16x16Candidate`]** is not encode-supported; use [`SrsV2TransformSize::validate_supported_for_encode`]
    ///   when wiring partition/residual paths that select a concrete transform tag.
    pub fn validate_coeff_layout_settings(&self) -> Result<(), SrsV2Error> {
        if matches!(
            self.transform_decision_mode,
            SrsV2TransformDecisionMode::RdoFast
        ) && !matches!(self.rdo_mode, SrsV2RdoMode::Fast)
        {
            return Err(SrsV2CoeffLayoutSettingsError::RdoFastRequiresRdoModeFast.into());
        }
        if !self.transform_grouping_matches_decision_mode() {
            return Err(
                SrsV2CoeffLayoutSettingsError::InconsistentTransformGroupingAndDecision.into(),
            );
        }
        let _ = (
            self.coeff_layout_mode,
            self.coeff_scan_mode,
            self.transform_grouping_mode,
            self.transform_decision_mode,
        );
        self.validate_residual_token_settings()?;
        Ok(())
    }

    /// Reject [`SrsV2ResidualTokenMode::TokenV2`] combinations that are not wired or contradict other modes.
    pub fn validate_residual_token_settings(&self) -> Result<(), SrsV2Error> {
        match self.residual_token_mode {
            SrsV2ResidualTokenMode::Legacy => Ok(()),
            SrsV2ResidualTokenMode::TokenV2 => {
                if matches!(self.residual_entropy, ResidualEntropy::Explicit) {
                    return Err(SrsV2Error::syntax(
                        "residual_token_mode TokenV2 requires residual_entropy Auto or Rans",
                    ));
                }
                if !matches!(self.coeff_layout_mode, SrsV2CoeffLayoutMode::Legacy) {
                    return Err(SrsV2Error::syntax(
                        "residual_token_mode TokenV2 requires coeff_layout_mode Legacy (compact intra/P residual paths are separate)",
                    ));
                }
                if matches!(
                    self.residual_context_mode,
                    SrsV2ResidualContextMode::ContextV1
                ) {
                    return Err(SrsV2Error::syntax(
                        "residual_token_mode TokenV2 is incompatible with residual_context_mode ContextV1",
                    ));
                }
                Ok(())
            }
        }
    }

    /// Search radius bounded for hostile-input-safe encode (`≤ MAX_MOTION_SEARCH_RADIUS`).
    pub fn clamped_motion_search_radius(&self) -> i16 {
        self.motion_search_radius
            .clamp(0, MAX_MOTION_SEARCH_RADIUS)
            .min(MAX_MOTION_VECTOR_PELS)
    }

    pub fn clamped_subpel_refinement_radius(&self) -> u8 {
        self.subpel_refinement_radius
            .min(MAX_SUBPEL_REFINEMENT_RADIUS)
    }

    pub fn clamp_qp(&self, qp: u8) -> u8 {
        qp.clamp(self.min_qp, self.max_qp)
    }

    /// Validate rate-control-related fields (deterministic checks only).
    pub fn validate_rate_control(&self) -> Result<(), SrsV2RateControlError> {
        if self.min_qp > self.max_qp {
            return Err(SrsV2RateControlError::InvalidQpRange {
                min_qp: self.min_qp,
                max_qp: self.max_qp,
            });
        }
        match self.rate_control_mode {
            SrsV2RateControlMode::FixedQp | SrsV2RateControlMode::ConstantQuality => {}
            SrsV2RateControlMode::TargetBitrate => {
                let Some(tb) = self.target_bitrate_kbps else {
                    return Err(SrsV2RateControlError::TargetBitrateRequiredForTargetBitrateMode);
                };
                if tb == 0 {
                    return Err(SrsV2RateControlError::ZeroTargetBitrate);
                }
            }
        }
        if self.rate_control_mode == SrsV2RateControlMode::ConstantQuality && self.quality.is_none()
        {
            return Err(SrsV2RateControlError::QualityRequiredForConstantQuality);
        }
        Ok(())
    }
}

/// Stats for the frame **just encoded**, supplied when asking QP for the **next** frame.
#[derive(Debug, Clone, Copy)]
pub struct PreviousFrameRcStats {
    pub encoded_bytes: u32,
    pub is_keyframe: bool,
}

/// Encoder-side QP controller (deterministic first pass).
pub struct SrsV2RateController {
    settings: SrsV2EncodeSettings,
    fps_num: u32,
    fps_den: u32,
    current_qp: u8,
}

impl SrsV2RateController {
    pub fn new(
        settings: &SrsV2EncodeSettings,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<Self, SrsV2RateControlError> {
        settings.validate_rate_control()?;
        if fps_num == 0 || fps_den == 0 {
            return Err(SrsV2RateControlError::InvalidFps { fps_num, fps_den });
        }

        let current_qp = match settings.rate_control_mode {
            SrsV2RateControlMode::FixedQp => settings.clamp_qp(settings.quantizer),
            SrsV2RateControlMode::ConstantQuality => {
                let q = settings.quality.unwrap_or(settings.quantizer);
                settings.clamp_qp(q)
            }
            SrsV2RateControlMode::TargetBitrate => settings.clamp_qp(settings.quantizer),
        };

        Ok(Self {
            settings: settings.clone(),
            fps_num,
            fps_den,
            current_qp,
        })
    }

    /// QP to use when encoding `frame_index`.
    /// For [`SrsV2RateControlMode::TargetBitrate`], call [`observe_frame`] after each encode so the next frame picks an updated QP; `previous` is ignored in that mode.
    pub fn qp_for_frame(
        &mut self,
        _frame_index: u32,
        previous: Option<PreviousFrameRcStats>,
    ) -> u8 {
        match self.settings.rate_control_mode {
            SrsV2RateControlMode::FixedQp => self.settings.clamp_qp(self.settings.quantizer),
            SrsV2RateControlMode::ConstantQuality => {
                let q = self.settings.quality.unwrap_or(self.settings.quantizer);
                self.settings.clamp_qp(q)
            }
            SrsV2RateControlMode::TargetBitrate => {
                // Caller updates state via [`observe_frame`] after each encode; `previous` is unused here.
                let _ = previous;
                self.settings.clamp_qp(self.current_qp)
            }
        }
    }

    /// After encoding a frame, feed payload size and keyframe flag so [`SrsV2RateControlMode::TargetBitrate`] can adjust QP for the next frame.
    pub fn observe_frame(&mut self, _frame_index: u32, encoded_bytes: usize, is_keyframe: bool) {
        if self.settings.rate_control_mode != SrsV2RateControlMode::TargetBitrate {
            return;
        }
        self.adjust_qp_target_bitrate(PreviousFrameRcStats {
            encoded_bytes: encoded_bytes.try_into().unwrap_or(u32::MAX),
            is_keyframe,
        });
    }

    fn adjust_qp_target_bitrate(&mut self, prev: PreviousFrameRcStats) {
        let Some(tb) = self.settings.target_bitrate_kbps else {
            return;
        };
        let target = target_payload_bytes(tb, self.fps_num, self.fps_den, prev.is_keyframe);
        let actual = u64::from(prev.encoded_bytes);
        let lim = self.settings.qp_step_limit_per_frame.max(1) as i16;

        let delta: i16 = if actual > target {
            lim
        } else if actual < target {
            -lim
        } else {
            0
        };

        let next = (self.current_qp as i16).saturating_add(delta);
        self.current_qp = next.clamp(
            i16::from(self.settings.min_qp),
            i16::from(self.settings.max_qp),
        ) as u8;
    }
}

/// Expected payload bytes for one frame at `target_bitrate_kbps`. I-frames get a simple 3× allowance vs P.
pub fn target_payload_bytes(kbps: u32, fps_num: u32, fps_den: u32, is_keyframe: bool) -> u64 {
    let num = u64::from(kbps)
        .saturating_mul(1000)
        .saturating_mul(u64::from(fps_den));
    let den = 8u64.saturating_mul(u64::from(fps_num.max(1)));
    let base = (num / den.max(1)).max(1);
    if is_keyframe {
        base.saturating_mul(3)
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb_settings(kbps: u32, q0: u8) -> SrsV2EncodeSettings {
        SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::TargetBitrate,
            target_bitrate_kbps: Some(kbps),
            quantizer: q0,
            min_qp: 4,
            max_qp: 51,
            qp_step_limit_per_frame: 2,
            ..Default::default()
        }
    }

    #[test]
    fn fixed_qp_returns_same_qp() {
        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::FixedQp,
            quantizer: 28,
            min_qp: 10,
            max_qp: 40,
            ..Default::default()
        };
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        assert_eq!(rc.qp_for_frame(0, None), 28);
        assert_eq!(
            rc.qp_for_frame(
                1,
                Some(PreviousFrameRcStats {
                    encoded_bytes: 9999,
                    is_keyframe: false,
                })
            ),
            28
        );
    }

    #[test]
    fn constant_quality_maps_deterministically() {
        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::ConstantQuality,
            quality: Some(22),
            min_qp: 10,
            max_qp: 40,
            ..Default::default()
        };
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        assert_eq!(rc.qp_for_frame(0, None), 22);
    }

    #[test]
    fn target_bitrate_increases_qp_after_oversized_frame() {
        // 1 kbps @ 30 fps => ~4 byte P-frame budget; pretend we emitted far more => raise QP.
        let s = tb_settings(1, 10);
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        assert_eq!(rc.current_qp, 10);
        let _ = rc.qp_for_frame(0, None);
        let tiny_target = target_payload_bytes(1, 30, 1, false);
        let big = tiny_target.saturating_mul(100).min(u32::MAX as u64) as usize;
        rc.observe_frame(0, big, false);
        let qp1 = rc.qp_for_frame(1, None);
        assert!(qp1 > 10);
    }

    #[test]
    fn target_bitrate_decreases_qp_after_undersized_frame() {
        let s = tb_settings(10_000, 40);
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        let _ = rc.qp_for_frame(0, None);
        rc.observe_frame(0, 1, false);
        let qp1 = rc.qp_for_frame(1, None);
        assert!(qp1 < 40);
    }

    #[test]
    fn qp_stays_inside_min_max() {
        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::FixedQp,
            quantizer: 99,
            min_qp: 10,
            max_qp: 20,
            ..Default::default()
        };
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        assert_eq!(rc.qp_for_frame(0, None), 20);
    }

    #[test]
    fn qp_step_limit_respected_magnitude() {
        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::TargetBitrate,
            target_bitrate_kbps: Some(1),
            quantizer: 20,
            min_qp: 4,
            max_qp: 51,
            qp_step_limit_per_frame: 3,
            ..Default::default()
        };
        let mut rc = SrsV2RateController::new(&s, 30, 1).unwrap();
        let _ = rc.qp_for_frame(0, None);
        let before = rc.current_qp;
        let tiny = target_payload_bytes(1, 30, 1, false);
        let big = tiny.saturating_mul(50).min(u32::MAX as u64) as usize;
        rc.observe_frame(0, big, false);
        let after = rc.qp_for_frame(1, None);
        assert!(after <= before + 3);
    }

    #[test]
    fn invalid_settings_errors() {
        let s = SrsV2EncodeSettings {
            min_qp: 40,
            max_qp: 10,
            ..Default::default()
        };
        assert!(s.validate_rate_control().is_err());

        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::TargetBitrate,
            target_bitrate_kbps: Some(0),
            ..Default::default()
        };
        assert!(s.validate_rate_control().is_err());

        let s = SrsV2EncodeSettings {
            rate_control_mode: SrsV2RateControlMode::ConstantQuality,
            quality: None,
            ..Default::default()
        };
        assert!(s.validate_rate_control().is_err());
    }

    #[test]
    fn invalid_fps_rejected() {
        let s = SrsV2EncodeSettings::default();
        assert!(SrsV2RateController::new(&s, 0, 1).is_err());
        assert!(SrsV2RateController::new(&s, 30, 0).is_err());
    }

    #[test]
    fn motion_radius_tests_negative_clamps() {
        let s = SrsV2EncodeSettings {
            motion_search_radius: -40,
            ..Default::default()
        };
        assert_eq!(s.clamped_motion_search_radius(), 0);
    }

    #[test]
    fn motion_radius_tests_oversized_clamps() {
        let s = SrsV2EncodeSettings {
            motion_search_radius: i16::MAX,
            ..Default::default()
        };
        assert_eq!(s.clamped_motion_search_radius(), MAX_MOTION_SEARCH_RADIUS);
    }

    #[test]
    fn motion_radius_tests_default_stable() {
        let s = SrsV2EncodeSettings::default();
        assert_eq!(s.motion_search_radius, 16);
        assert_eq!(s.clamped_motion_search_radius(), 16);
    }

    #[test]
    fn static_v1_entropy_validate_ok_with_any_inter_syntax() {
        assert!(SrsV2EncodeSettings::default()
            .validate_entropy_model_inter()
            .is_ok());
        let compact = SrsV2EncodeSettings {
            entropy_model_mode: SrsV2EntropyModelMode::StaticV1,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        assert!(compact.validate_entropy_model_inter().is_ok());
    }

    #[test]
    fn context_v1_entropy_requires_entropy_inter_syntax() {
        let s = SrsV2EncodeSettings {
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            entropy_model_mode: SrsV2EntropyModelMode::ContextV1,
            ..Default::default()
        };
        assert!(s.validate_entropy_model_inter().is_err());
        let ok = SrsV2EncodeSettings {
            inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
            entropy_model_mode: SrsV2EntropyModelMode::ContextV1,
            ..Default::default()
        };
        assert!(ok.validate_entropy_model_inter().is_ok());
    }

    #[test]
    fn v2_partition_syntax_requires_non_fixed_inter_partition() {
        let s = SrsV2EncodeSettings {
            partition_syntax_mode: SrsV2PartitionSyntaxMode::V2RleMvShare,
            ..Default::default()
        };
        assert!(s.validate_partition_syntax_inter().is_err());
        let ok = SrsV2EncodeSettings {
            partition_syntax_mode: SrsV2PartitionSyntaxMode::V2RleMvShare,
            inter_partition_mode: SrsV2InterPartitionMode::Split8x8,
            inter_syntax_mode: SrsV2InterSyntaxMode::CompactV1,
            ..Default::default()
        };
        assert!(ok.validate_partition_syntax_inter().is_ok());
    }

    #[test]
    fn subpel_refinement_radius_clamps_to_max() {
        use super::super::limits::MAX_SUBPEL_REFINEMENT_RADIUS;
        let s = SrsV2EncodeSettings {
            subpel_refinement_radius: 255,
            ..Default::default()
        };
        assert_eq!(
            s.clamped_subpel_refinement_radius(),
            MAX_SUBPEL_REFINEMENT_RADIUS
        );
    }

    #[test]
    fn residual_context_mode_defaults_off() {
        let s = SrsV2EncodeSettings::default();
        assert_eq!(s.residual_context_mode, SrsV2ResidualContextMode::Off);
    }

    #[test]
    fn residual_context_context_v1_validates_with_auto_or_rans() {
        let ok_auto = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Auto,
            ..Default::default()
        };
        assert!(ok_auto.validate_residual_context_mode().is_ok());
        let ok_rans = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Rans,
            ..Default::default()
        };
        assert!(ok_rans.validate_residual_context_mode().is_ok());
    }

    #[test]
    fn residual_context_context_v1_with_explicit_rejected() {
        let s = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Explicit,
            ..Default::default()
        };
        assert!(s.validate_residual_context_mode().is_err());
    }

    #[test]
    fn residual_context_inter_residual_rejects_context_v1_with_adaptive_entropy() {
        let s = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Auto,
            ..Default::default()
        };
        assert!(s.validate_residual_context_inter_residual().is_err());
        let s_rans = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Rans,
            ..Default::default()
        };
        assert!(s_rans.validate_residual_context_inter_residual().is_err());
        let s_off = SrsV2EncodeSettings::default();
        assert!(s_off.validate_residual_context_inter_residual().is_ok());
    }

    #[test]
    fn residual_context_inter_residual_allows_fr2_rev30_stack() {
        let s = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Rans,
            inter_syntax_mode: SrsV2InterSyntaxMode::EntropyV1,
            entropy_model_mode: SrsV2EntropyModelMode::ContextV1,
            inter_partition_mode: SrsV2InterPartitionMode::Fixed16x16,
            ..Default::default()
        };
        assert!(s.validate_residual_context_inter_residual().is_ok());
    }

    #[test]
    fn residual_context_b_frame_rejects_context_v1_until_rev31() {
        use crate::srsv2::error::SrsV2Error;
        let s = SrsV2EncodeSettings {
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            residual_entropy: ResidualEntropy::Rans,
            ..Default::default()
        };
        assert!(matches!(
            s.validate_residual_context_b_frame(),
            Err(SrsV2Error::Unsupported(_))
        ));
        assert!(SrsV2EncodeSettings::default()
            .validate_residual_context_b_frame()
            .is_ok());
    }

    #[test]
    fn coeff_layout_defaults_preserve_legacy_encoder_baseline() {
        let d = SrsV2EncodeSettings::default();
        assert_eq!(d.coeff_layout_mode, SrsV2CoeffLayoutMode::Legacy);
        assert_eq!(d.coeff_scan_mode, SrsV2CoeffScanMode::ZigZag);
        assert_eq!(
            d.transform_grouping_mode,
            SrsV2TransformGroupingMode::Legacy8x8
        );
        assert_eq!(
            d.transform_decision_mode,
            SrsV2TransformDecisionMode::Legacy
        );
        d.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn coeff_layout_compact_v1_allows_auto_scan_for_rev32() {
        let s = SrsV2EncodeSettings {
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            coeff_scan_mode: SrsV2CoeffScanMode::Auto,
            ..Default::default()
        };
        s.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn coeff_layout_rdo_fast_requires_rdo_mode_fast() {
        use crate::srsv2::error::SrsV2Error;
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::AutoByResidual,
            transform_decision_mode: SrsV2TransformDecisionMode::RdoFast,
            rdo_mode: SrsV2RdoMode::Off,
            ..Default::default()
        };
        assert!(matches!(
            s.validate_coeff_layout_settings(),
            Err(SrsV2Error::Unsupported(
                "coeff_layout: transform_decision_mode RdoFast requires rdo_mode Fast",
            ))
        ));
    }

    #[test]
    fn coeff_layout_rdo_fast_ok_when_rdo_mode_fast() {
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::AutoByResidual,
            transform_decision_mode: SrsV2TransformDecisionMode::RdoFast,
            rdo_mode: SrsV2RdoMode::Fast,
            ..Default::default()
        };
        s.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn coeff_layout_residual_aware_auto_grouping_validates() {
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::AutoByResidual,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            ..Default::default()
        };
        s.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn coeff_layout_four4x4_with_residual_aware_validates() {
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::Four4x4,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            ..Default::default()
        };
        s.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn coeff_layout_legacy_with_four4x4_rejected() {
        use crate::srsv2::error::SrsV2Error;
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::Four4x4,
            transform_decision_mode: SrsV2TransformDecisionMode::Legacy,
            ..Default::default()
        };
        assert!(matches!(
            s.validate_coeff_layout_settings(),
            Err(SrsV2Error::Unsupported(_))
        ));
    }

    #[test]
    fn coeff_layout_residual_aware_with_legacy8x8_rejected() {
        use crate::srsv2::error::SrsV2Error;
        let s = SrsV2EncodeSettings {
            transform_grouping_mode: SrsV2TransformGroupingMode::Legacy8x8,
            transform_decision_mode: SrsV2TransformDecisionMode::ResidualAware,
            ..Default::default()
        };
        assert!(matches!(
            s.validate_coeff_layout_settings(),
            Err(SrsV2Error::Unsupported(_))
        ));
    }

    #[test]
    fn coeff_layout_settings_error_maps_to_srsv2_error() {
        use crate::srsv2::error::SrsV2Error;
        let e = SrsV2CoeffLayoutSettingsError::RdoFastRequiresRdoModeFast;
        let mapped: SrsV2Error = e.into();
        assert!(matches!(
            mapped,
            SrsV2Error::Unsupported(
                "coeff_layout: transform_decision_mode RdoFast requires rdo_mode Fast",
            )
        ));
    }

    #[test]
    fn coeff_layout_compact_v1_is_opt_in_not_default() {
        let d = SrsV2EncodeSettings::default();
        assert_ne!(d.coeff_layout_mode, SrsV2CoeffLayoutMode::CompactV1);
    }

    #[test]
    fn tx16x16_transform_size_rejected_for_encode_validation() {
        assert!(matches!(
            SrsV2TransformSize::Tx16x16Candidate.validate_supported_for_encode(),
            Err(SrsV2CoeffLayoutSettingsError::Tx16x16TransformNotImplemented)
        ));
        assert!(SrsV2TransformSize::Tx8x8
            .validate_supported_for_encode()
            .is_ok());
        assert!(SrsV2TransformSize::Tx4x4
            .validate_supported_for_encode()
            .is_ok());
    }

    #[test]
    fn tx16x16_settings_error_maps_to_srsv2_error() {
        use crate::srsv2::error::SrsV2Error;
        let mapped: SrsV2Error =
            SrsV2CoeffLayoutSettingsError::Tx16x16TransformNotImplemented.into();
        assert!(matches!(
            mapped,
            SrsV2Error::Unsupported(
                "coeff_layout: Tx16x16 transform size is not implemented for encode",
            )
        ));
    }

    #[test]
    fn residual_token_mode_default_is_legacy() {
        assert_eq!(
            SrsV2EncodeSettings::default().residual_token_mode,
            SrsV2ResidualTokenMode::Legacy
        );
    }

    #[test]
    fn residual_token_v2_validates_with_legacy_coeff_layout() {
        let s = SrsV2EncodeSettings {
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            residual_entropy: ResidualEntropy::Auto,
            coeff_layout_mode: SrsV2CoeffLayoutMode::Legacy,
            residual_context_mode: SrsV2ResidualContextMode::Off,
            ..Default::default()
        };
        s.validate_residual_token_settings().unwrap();
        s.validate_coeff_layout_settings().unwrap();
    }

    #[test]
    fn residual_token_v2_rejected_with_explicit_entropy() {
        let s = SrsV2EncodeSettings {
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            residual_entropy: ResidualEntropy::Explicit,
            ..Default::default()
        };
        assert!(s.validate_residual_token_settings().is_err());
    }

    #[test]
    fn residual_token_v2_rejected_with_compact_coeff_layout() {
        let s = SrsV2EncodeSettings {
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            residual_entropy: ResidualEntropy::Auto,
            coeff_layout_mode: SrsV2CoeffLayoutMode::CompactV1,
            ..Default::default()
        };
        assert!(s.validate_residual_token_settings().is_err());
    }

    #[test]
    fn residual_token_v2_rejected_with_residual_context_v1() {
        let s = SrsV2EncodeSettings {
            residual_token_mode: SrsV2ResidualTokenMode::TokenV2,
            residual_entropy: ResidualEntropy::Auto,
            residual_context_mode: SrsV2ResidualContextMode::ContextV1,
            ..Default::default()
        };
        assert!(s.validate_residual_token_settings().is_err());
    }
}
