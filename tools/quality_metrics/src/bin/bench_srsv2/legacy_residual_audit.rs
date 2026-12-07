//! Test-only diagnostics for the pinned RawLegacy FR2 rev3/rev4 I/P path.
use super::*;

fn measure(raw: &[u8], width: u32, height: u32, frames: u32, qp: u8) -> serde_json::Value {
    let args = Args::parse_from([
        "bench_srsv2",
        "--width",
        &width.to_string(),
        "--height",
        &height.to_string(),
        "--frames",
        &frames.to_string(),
        "--fps",
        "60",
        "--keyint",
        &frames.to_string(),
        "--motion-radius",
        "4",
        "--qp",
        &qp.to_string(),
        "--residual-token",
        "legacy",
        "--residual-entropy",
        "auto",
    ]);
    let frame_bytes = yuv420_frame_bytes(width, height).unwrap();
    assert_eq!(raw.len(), frame_bytes * frames as usize);
    let settings = build_settings(&args, ResidualEntropy::Auto).unwrap();
    let seq = build_seq_header(&args, &settings);
    let pass =
        run_srsv2_numbers_with_audit(&args, &seq, raw, &settings, frame_bytes, true).unwrap();
    let plain = run_srsv2_numbers(&args, &seq, raw, &settings, frame_bytes).unwrap();
    assert!(plain.enc_stats.legacy_residual_audit.is_none());
    assert_eq!(
        plain.payloads, pass.payloads,
        "audit changed the coded payload"
    );
    assert_eq!(pass.qp_hist, vec![qp; frames as usize]);
    assert_eq!(pass.payloads.len(), frames as usize);

    let [intra, inter @ ..] = pass.payloads.as_slice() else {
        panic!("missing intra payload");
    };
    assert_eq!(intra.get(..4), Some(&b"FR2\x03"[..]));
    assert!(inter.iter().all(|f| f.get(..4) == Some(&b"FR2\x04"[..])));
    let audit = pass.enc_stats.legacy_residual_audit.as_ref().unwrap();
    let mb_count = u64::from(width / 16) * u64::from(height / 16) * inter.len() as u64;
    let intra_bytes = intra_plane_chunks_payload_sum(intra).unwrap();
    let intra_headers = 21;
    let skipped = pass.motion_agg.skip_subblocks;
    let inter_masks = mb_count;
    let inter_lengths = audit.inter_blocks * 4;
    let inter_headers_mv = inter.len() as u64 * 9 + mb_count * 4;
    let inter_residual = audit.inter_chunk_bytes + inter_lengths + inter_masks;
    let total: u64 = pass.byte_hist.iter().sum();

    let luma_blocks = u64::from(width.div_ceil(8)) * u64::from(height.div_ceil(8));
    let chroma_blocks =
        u64::from(width.div_ceil(2).div_ceil(8)) * u64::from(height.div_ceil(2).div_ceil(8));
    assert_eq!(audit.intra_blocks, luma_blocks + 2 * chroma_blocks);
    assert_eq!(audit.inter_blocks + skipped, mb_count * 4);
    assert_eq!(
        audit.intra_blocks,
        pass.enc_stats.intra_explicit_blocks + pass.enc_stats.intra_rans_blocks
    );
    assert_eq!(
        audit.inter_blocks,
        pass.enc_stats.p_explicit_chunks + pass.enc_stats.p_rans_chunks
    );
    assert!(audit.intra_nonzero <= audit.intra_blocks * 64);
    assert!(audit.inter_nonzero <= audit.inter_blocks * 64);
    assert_eq!(intra_bytes + intra_headers, intra.len() as u64);
    assert_eq!(inter_residual, pass.motion_agg.residual_payload_bytes_p);
    assert_eq!(inter_headers_mv, pass.motion_agg.inter_header_bytes_p);
    assert_eq!(
        total,
        intra_bytes + intra_headers + inter_residual + inter_headers_mv
    );

    serde_json::json!({
        "qp": qp,
        "intra_blocks": audit.intra_blocks,
        "intra_nonzero": audit.intra_nonzero,
        "intra_plane_bytes": intra_bytes,
        "intra_frame_headers_bytes": intra_headers,
        "inter_coded_blocks": audit.inter_blocks,
        "inter_skipped_blocks": skipped,
        "inter_nonzero": audit.inter_nonzero,
        "inter_chunk_bytes": audit.inter_chunk_bytes,
        "inter_length_bytes": inter_lengths,
        "inter_skip_mask_bytes": inter_masks,
        "inter_frame_headers_and_mv_bytes": inter_headers_mv,
        "total_payload_bytes": total,
    })
}

#[test]
fn legacy_audit_preserves_payload_and_counts_identical_frame_skips() {
    let raw = vec![128; 2 * 16 * 16 * 3 / 2];
    let row = measure(&raw, 16, 16, 2, 28);
    assert_eq!(row["intra_blocks"], 6);
    assert_eq!(row["intra_nonzero"], 0);
    assert_eq!(row["inter_skipped_blocks"], 4);
    assert_eq!(row["inter_coded_blocks"], 0);
    assert_eq!(row["inter_chunk_bytes"], 0);
}

#[test]
fn legacy_audit_counts_coded_inter_coefficients() {
    let frame_bytes = 16 * 16 * 3 / 2;
    let mut raw = vec![128; 2 * frame_bytes];
    raw[frame_bytes..frame_bytes + 16 * 16].fill(64);
    let row = measure(&raw, 16, 16, 2, 28);
    assert_eq!(row["inter_coded_blocks"], 4);
    assert_eq!(row["inter_skipped_blocks"], 0);
    assert_eq!(row["inter_nonzero"], 4);
    assert!(row["inter_chunk_bytes"].as_u64().unwrap() > 0);
}

#[test]
#[ignore = "requires the hash-verified 24-frame vidyo1 YUV fixture"]
fn pinned_vidyo1_legacy_audit() {
    let raw =
        fs::read(std::env::var_os("SRSV2_AUDIT_INPUT").expect("set SRSV2_AUDIT_INPUT")).unwrap();
    for qp in [18, 28, 51] {
        let row = measure(&raw, 1280, 720, 24, qp);
        println!("{row}");
        // The exact prior QP 28 baseline is documented; other rates were rounded there.
        if qp == 28 {
            assert_eq!(row["total_payload_bytes"], 2_436_345);
        }
    }
}
