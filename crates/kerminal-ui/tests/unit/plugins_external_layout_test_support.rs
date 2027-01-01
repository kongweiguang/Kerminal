//! This is the geometry-related code entry used for testing `plugins::external::layout`.
//!
//! Regression testing requires distinguishing between "matrix side length" and "drawing range
//! including static areas", and ensuring that the origin is aligned with device pixels. These
//! methods are placed in `tests/unit` because this file is compiled as a sub-module of `layout`,
//! allowing it to access private fields of the parent module. In `src`, only
//! `#[cfg(test)] #[path] mod` references are retained.
//!
//! @author kongweiguang

use super::QrLayout;

impl<'a> QrLayout<'a> {
    /// The side length of the original matrix (excluding the static areas) is used solely for interpreting plugin data. It does not contribute to the rendering process at all.
    ///
    /// Retaining the independent naming convention helps to clearly distinguish between “matrix
    /// side length” and “drawing range including static areas”. This is precisely the reason why
    /// the drawing was truncated in the past.
    ///
    /// @author kongweiguang
    pub(in crate::plugins::external) fn matrix_side(&self) -> usize {
        self.rows.len()
    }

    /// Return the coordinates that are aligned with the device’s pixel units, and ensure that they
    /// do not exceed the absolute upper-left corner of the canvas. The drawing segment already
    /// includes this origin point; this is merely used for testing purposes to verify the
    /// alignment.
    ///
    /// @author kongweiguang
    pub(in crate::plugins::external) fn origin(&self) -> (f32, f32) {
        (self.origin_x, self.origin_y)
    }
}
