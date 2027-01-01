//! Bounded memory and cross-chunk VT byte contract of the OSC filter.
//!
//! @author kongweiguang

use super::{MAX_OSC_BYTES, OscInputFilter};
use vte::{Parser, Perform};

/// Records OSC dispatches and printable content that actually reach VTE, avoiding asserting only the filter's own state.
#[derive(Default)]
struct Recorder {
    osc: usize,
    text: String,
}

impl Perform for Recorder {
    /// Accumulates only visible characters, making it easy to confirm normal stream recovery after the terminator.
    ///
    /// @author kongweiguang
    fn print(&mut self, character: char) {
        self.text.push(character);
    }

    /// Counts any OSC dispatch; an overlong sequence must not trigger host actions with a truncated prefix.
    ///
    /// @author kongweiguang
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
        self.osc += 1;
    }
}

/// Different commands and terminators must all keep a fixed cache, and must not dispatch a dangerous truncated prefix to VTE.
///
/// @author kongweiguang
#[test]
fn oversized_unterminated_osc_is_bounded_and_never_dispatched() {
    for prefix in [b"9;".as_slice(), b"777;notify;t;", b"52;c;", b"0;", b"999;"] {
        for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
            let mut filter = OscInputFilter::default();
            let mut parser = Parser::new();
            let mut recorder = Recorder::default();
            let input = [b"before\x1b]".as_slice(), prefix].concat();
            let initial = filter.advance(&input);
            parser.advance(&mut recorder, &initial);
            assert_eq!(initial.as_ref(), b"before\x1b");
            let mut forwarded = Vec::new();
            for _ in 0..1024 {
                let accepted = filter.advance(&[b'A'; 4096]);
                assert!(filter.payload.len() <= MAX_OSC_BYTES);
                parser.advance(&mut recorder, &accepted);
                forwarded.extend_from_slice(&accepted);
            }
            assert_eq!(forwarded, b"\x18");
            assert_eq!(recorder.osc, 0);
            for byte in terminator {
                let single = [*byte];
                let accepted = filter.advance(&single);
                parser.advance(&mut recorder, &accepted);
            }
            let accepted = filter.advance(b"after\x1b]0;ok\x07");
            parser.advance(&mut recorder, &accepted);
            assert_eq!(recorder.osc, 1);
            assert_eq!(recorder.text, "beforeafter");
        }
    }
}

/// A payload exactly at the limit is still dispatchable; adding one byte must drop it without dispatch.
///
/// @author kongweiguang
#[test]
fn exact_osc_budget_is_accepted_but_one_extra_byte_is_discarded() {
    for extra in [false, true] {
        let mut filter = OscInputFilter::default();
        let mut parser = Parser::new();
        let mut recorder = Recorder::default();
        parser.advance(&mut recorder, &filter.advance(b"\x1b]0;"));
        let payload = vec![b'x'; MAX_OSC_BYTES - 2];
        parser.advance(&mut recorder, &filter.advance(&payload));
        assert_eq!(filter.payload.len(), MAX_OSC_BYTES);
        if extra {
            parser.advance(&mut recorder, &filter.advance(b"x"));
            assert!(filter.payload.is_empty());
        }
        parser.advance(&mut recorder, &filter.advance(b"\x07"));
        assert_eq!(recorder.osc, usize::from(!extra));
    }
}

/// VTE keeps control characters and DEL after ESC; the filter must sync that state to catch an OSC that appears afterward.
///
/// @author kongweiguang
#[test]
fn escape_intervening_controls_cannot_bypass_the_budget() {
    for control in [0x00, 0x07, 0x19, 0x1f, 0x7f, 0x80, 0xff] {
        let mut filter = OscInputFilter::default();
        let mut parser = Parser::new();
        let mut recorder = Recorder::default();
        let input = [0x1b, control];
        let first = filter.advance(&input);
        parser.advance(&mut recorder, &first);
        let start = filter.advance(b"]52;c;");
        parser.advance(&mut recorder, &start);
        assert!(start.is_empty());
        for _ in 0..32 {
            let accepted = filter.advance(&[b'A'; 2048]);
            parser.advance(&mut recorder, &accepted);
            assert!(filter.payload.len() <= MAX_OSC_BYTES);
        }
        assert_eq!(recorder.osc, 0);
        let accepted = filter.advance(b"\x07ok");
        parser.advance(&mut recorder, &accepted);
        assert_eq!(recorder.osc, 0);
        assert!(recorder.text.ends_with("ok"));
    }
}

/// Every split point of a valid sequence must replay the original bytes, keeping OSC, color, and UTF-8 semantics.
///
/// @author kongweiguang
#[test]
fn legal_sequences_preserve_bytes_at_every_chunk_boundary() {
    let bytes = "中\x1b]52;c;aGk=\x07x\x1b]9;hello\x1b\\\x1b[31mred\x1b[0m".as_bytes();
    for split in 0..=bytes.len() {
        let mut filter = OscInputFilter::default();
        let mut actual = filter.advance(&bytes[..split]).into_owned();
        actual.extend_from_slice(&filter.advance(&bytes[split..]));
        assert_eq!(actual, bytes, "split at {split}");
    }
}

/// After over-limit, embedded ESC, cancel bytes, and fake OSC must not recover early; only a real BEL/ST can end isolation.
///
/// @author kongweiguang
#[test]
fn oversized_sequence_ignores_nested_controls_until_terminator() {
    let mut filter = OscInputFilter::default();
    assert_eq!(filter.advance(b"\x1b]52;c;").as_ref(), b"\x1b");
    assert_eq!(filter.advance(&vec![b'A'; MAX_OSC_BYTES]).as_ref(), b"\x18");
    assert!(filter.advance(b"\x1b]9;fake\x18\x1a").is_empty());
    assert!(filter.advance(b"\x1b").is_empty());
    assert_eq!(filter.advance(b"\\visible").as_ref(), b"visible");
}
