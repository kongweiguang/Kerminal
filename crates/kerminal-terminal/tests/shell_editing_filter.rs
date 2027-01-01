//! Verifies private edit snapshots can be safely stripped across arbitrary output splits before logging and terminal parsing.
//!
//! @author kongweiguang

use kerminal_terminal::shell_editing::{
    MAX_SHELL_EDITING_FRAME_BYTES, SHELL_EDITING_FRAME_PREFIX, ShellEditingFrameFilter,
};

/// Every split point keeps ordinary output order, and private body appears only in explicit frame results.
///
/// @author kongweiguang
#[test]
fn private_frame_is_removed_across_every_two_chunk_split() {
    let mut wire = b"before\x1b[31m".to_vec();
    wire.extend_from_slice(SHELL_EDITING_FRAME_PREFIX);
    wire.extend_from_slice(b"nonce;secret-command\x07after");
    for split in 0..=wire.len() {
        let mut filter = ShellEditingFrameFilter::default();
        let first = filter.advance(&wire[..split]);
        let second = filter.advance(&wire[split..]);
        let visible = [first.visible, second.visible, filter.finish()].concat();
        assert_eq!(visible, b"before\x1b[31mafter", "split {split}");
        assert_eq!(
            first
                .frames
                .into_iter()
                .chain(second.frames)
                .map(|frame| frame.payload)
                .collect::<Vec<_>>(),
            vec![b"nonce;secret-command".to_vec()],
            "split {split}"
        );
    }
}

/// Ordinary OSC and repeated ESC adjacent to the private prefix must both fall back byte by byte.
///
/// @author kongweiguang
#[test]
fn ordinary_escape_sequences_and_incomplete_prefix_are_preserved() {
    let wire = b"\x1b\x1b]7;file:///tmp\x07\x1b]6977;other\x07\x1b]6977;Ker";
    let mut filter = ShellEditingFrameFilter::default();
    let mut visible = Vec::new();
    for byte in wire {
        let result = filter.advance(&[*byte]);
        assert!(result.frames.is_empty());
        visible.extend(result.visible);
    }
    visible.extend(filter.finish());
    assert_eq!(visible, wire);
}

/// Over-limit content and unclosed frames must not leak into ordinary output even without successful decoding.
///
/// @author kongweiguang
#[test]
fn oversized_and_unterminated_frames_are_dropped_without_leaking() {
    let mut filter = ShellEditingFrameFilter::default();
    let mut wire = SHELL_EDITING_FRAME_PREFIX.to_vec();
    wire.extend(vec![b'x'; MAX_SHELL_EDITING_FRAME_BYTES + 1]);
    let first = filter.advance(&wire);
    assert!(first.visible.is_empty());
    assert!(first.frames.is_empty());
    assert!(first.overflowed);
    let second = filter.advance(b"secret-tail\x1b\\ok");
    assert_eq!(second.visible, b"ok");
    assert!(second.frames.is_empty());

    let mut incomplete = SHELL_EDITING_FRAME_PREFIX.to_vec();
    incomplete.extend_from_slice(b"private-unfinished");
    assert!(filter.advance(&incomplete).visible.is_empty());
    assert!(filter.finish().is_empty());
}

/// ST can span chunks; an illegal ESC is only private frame body and does not mix into terminal output.
///
/// @author kongweiguang
#[test]
fn split_st_and_embedded_escape_stay_inside_the_private_frame() {
    let mut filter = ShellEditingFrameFilter::default();
    let mut first = SHELL_EDITING_FRAME_PREFIX.to_vec();
    first.extend_from_slice(b"a\x1bXb\x1b");
    let first = filter.advance(&first);
    let second = filter.advance(b"\\ordinary");
    assert!(first.visible.is_empty());
    assert_eq!(second.visible, b"ordinary");
    assert_eq!(second.frames.len(), 1);
    assert_eq!(second.frames[0].visible_offset, 0);
    assert_eq!(second.frames[0].payload, b"a\x1bXb");
}

/// When visible content and multiple private frames interleave, relative positions must be preserved, avoiding associating an old prompt snapshot with a new prompt.
///
/// @author kongweiguang
#[test]
fn frame_offsets_preserve_original_order() {
    let mut wire = b"a".to_vec();
    wire.extend_from_slice(SHELL_EDITING_FRAME_PREFIX);
    wire.extend_from_slice(b"one\x07bc");
    wire.extend_from_slice(SHELL_EDITING_FRAME_PREFIX);
    wire.extend_from_slice(b"two\x07d");
    let output = ShellEditingFrameFilter::default().advance(&wire);
    assert_eq!(output.visible, b"abcd");
    assert_eq!(output.frames.len(), 2);
    assert_eq!(output.frames[0].visible_offset, 1);
    assert_eq!(output.frames[1].visible_offset, 3);
}

/// Unknown or corrupted versions still belong to the private namespace; their body must never pass through to logs and display paths.
///
/// @author kongweiguang
#[test]
fn unknown_version_is_filtered_before_validation() {
    let mut wire = SHELL_EDITING_FRAME_PREFIX.to_vec();
    wire.extend_from_slice(b"999;private-command\x07visible");
    for split in 0..=wire.len() {
        let mut filter = ShellEditingFrameFilter::default();
        let first = filter.advance(&wire[..split]);
        let second = filter.advance(&wire[split..]);
        assert_eq!(
            [first.visible, second.visible, filter.finish()].concat(),
            b"visible"
        );
        assert_eq!(first.frames.len() + second.frames.len(), 1);
    }
}
