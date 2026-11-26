//! 内置 RDP 标签、画布与输入边界。
//!
//! @author kongweiguang

mod canvas;
pub mod content;
#[allow(dead_code)] // 保留阶段 3A 的完整编码契约供后续输入适配和测试复用。
pub(crate) mod input;
mod password;
mod toolbar;
pub mod view;
