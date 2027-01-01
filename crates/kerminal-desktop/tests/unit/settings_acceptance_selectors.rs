//! Acceptance selectors must recognize Kit's real input identity and keep container scope.
//!
//! @author kongweiguang

use super::{Bounds, ElementId, bounds_inside_viewport, is_scoped_input_path, point, px, size};

/// Ordinary and numeric inputs have different entity numbers but both must be recognized inside the target container.
///
/// @author kongweiguang
#[test]
fn scoped_input_accepts_named_and_entity_identifiers() {
    let parent = ElementId::from("terminal-font-size");
    assert!(is_scoped_input_path(
        &[parent.clone(), ElementId::from("input")],
        &parent
    ));
    assert!(is_scoped_input_path(
        &[parent.clone(), ElementId::from(("input", 42_u64))],
        &parent
    ));
}

/// Another field or stepper button on the same page must not be mistaken for the current field's editable input.
///
/// @author kongweiguang
#[test]
fn scoped_input_rejects_other_fields_and_step_buttons() {
    let parent = ElementId::from("terminal-font-size");
    assert!(!is_scoped_input_path(
        &[
            ElementId::from("terminal-line-height"),
            ElementId::from(("input", 42_u64))
        ],
        &parent
    ));
    assert!(!is_scoped_input_path(
        &[parent.clone(), ElementId::from("increment")],
        &parent
    ));
}

/// Real 150% scale coordinates once produced boundary differences under a thousandth of a pixel; the locating wheel must not keep spinning.
///
/// @author kongweiguang
#[test]
fn viewport_accepts_fractional_scale_rounding() {
    let viewport = Bounds::new(
        point(px(243.333_33), px(455.333_34)),
        size(px(519.333_3), px(103.999_97)),
    );
    let field = Bounds::new(
        point(px(255.333_33), px(527.333_4)),
        size(px(495.333_34), px(32.)),
    );
    assert!(bounds_inside_viewport(field, viewport));
}

/// Rounding tolerance cannot relax fully-visible requirements; real four-edge clipping, overly tall controls, and empty areas are rejected.
///
/// @author kongweiguang
#[test]
fn viewport_rejects_real_clipping_and_empty_regions() {
    let viewport = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(64.)));
    for origin in [
        point(px(-0.01), px(0.)),
        point(px(0.01), px(0.)),
        point(px(0.), px(-0.01)),
        point(px(0.), px(0.01)),
    ] {
        assert!(!bounds_inside_viewport(
            Bounds::new(origin, viewport.size),
            viewport
        ));
    }
    let short = Bounds::new(viewport.origin, size(px(100.), px(39.5)));
    assert!(!bounds_inside_viewport(viewport, short));
    let empty = Bounds::new(viewport.origin, size(px(100.), px(0.)));
    assert!(!bounds_inside_viewport(viewport, empty));
    assert!(!bounds_inside_viewport(empty, viewport));
}
