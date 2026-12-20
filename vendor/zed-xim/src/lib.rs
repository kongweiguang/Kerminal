//! Implements the X Input Method (XIM) protocol.
//!
//! XIM is the input method framework used for X11 applications. To clarify, it provides
//! a strategy for users of non-English keyboard to type symbols using only keys that are
//! available on the keyboard. XIM involves two processes. One is the server, which waits
//! for keyboard input in order to compose it into a symbol. The other is the client, which
//! is usually a normal X11 application that waits for and acts on XIM events.
//!
//! This crate provides the following features:
//!
//! - An implementation of an XIM client, via the [`Client`] trait (requires the `client`
//!   feature).
//! - An implementation of an XIM server, via the [`Server`] trait (requires the `server`
//!   feature).
//! - A wrapper around [`x11rb`](x11rb-library), the X rust bindings. See the [`x11rb`] module
//!   for more information (requires the `x11rb-client` or `x11rb-server` feature).
//! - A wrapper around [`x11-dl`](x11dl-library), the standard X11 library. See the [`xlib`]
//!   module for more information (requires the `xlib-client` feature).
//!
//! [x11rb-library]: https://crates.io/crates/x11rb
//! [x11dl-library]: https://crates.io/crates/x11-dl

#![no_std]
#![allow(clippy::uninlined_format_args, clippy::too_many_arguments)]
#![cfg_attr(not(feature = "xlib-client"), forbid(unsafe_code))]
#![forbid(future_incompatible)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "server")]
mod server;

#[cfg(any(feature = "x11rb-server", feature = "x11rb-client"))]
pub mod x11rb;
#[cfg(feature = "xlib-client")]
pub mod xlib;

#[cfg(feature = "client")]
pub use crate::client::{Client, ClientError, ClientHandler};

#[cfg(feature = "server")]
pub const ALL_LOCALES: &str = include_str!("./all_locales.txt");

#[cfg(feature = "server")]
pub use crate::server::{
    InputContext, InputMethod, Server, ServerCore, ServerError, ServerHandler, UserInputContext,
    XimConnection, XimConnections,
};
pub type AHashMap<K, V> = hashbrown::HashMap<K, V, ahash::RandomState>;
pub use xim_parser::*;

/// 将客户端消息拆成 20 字节帧；最后一帧补零，空输入也生成一帧协议消息。
pub(crate) fn client_message_frames(buf: &[u8]) -> Vec<(bool, [u8; 20])> {
    if buf.is_empty() {
        return vec![(false, [0; 20])];
    }

    let mut frames = Vec::new();
    let mut chunks = buf.chunks(20).peekable();
    while let Some(chunk) = chunks.next() {
        let is_more = chunks.peek().is_some();
        let mut frame = [0; 20];
        frame[..chunk.len()].copy_from_slice(chunk);
        frames.push((is_more, frame));
    }
    frames
}

#[allow(non_snake_case, dead_code)]
struct Atoms<Atom> {
    XIM_SERVERS: Atom,
    LOCALES: Atom,
    TRANSPORT: Atom,
    XIM_XCONNECT: Atom,
    XIM_PROTOCOL: Atom,
    XIM_MOREDATA: Atom,
}

impl<Atom> Atoms<Atom> {
    /// 使用不带 NUL 的名称初始化 XIM 原子，包含多帧消息所需的 MOREDATA。
    #[allow(unused)]
    pub fn new<E, F>(f: F) -> Result<Self, E>
    where
        F: Fn(&'static str) -> Result<Atom, E>,
    {
        Ok(Self {
            XIM_SERVERS: f("XIM_SERVERS")?,
            LOCALES: f("LOCALES")?,
            TRANSPORT: f("TRANSPORT")?,
            XIM_XCONNECT: f("_XIM_XCONNECT")?,
            XIM_PROTOCOL: f("_XIM_PROTOCOL")?,
            XIM_MOREDATA: f("_XIM_MOREDATA")?,
        })
    }

    /// 使用以 NUL 结尾的名称初始化 XIM 原子，供 Xlib 查询接口复用。
    #[allow(unused)]
    pub fn new_null<E, F>(f: F) -> Result<Self, E>
    where
        F: Fn(&'static str) -> Result<Atom, E>,
    {
        Ok(Self {
            XIM_SERVERS: f("XIM_SERVERS\0")?,
            LOCALES: f("LOCALES\0")?,
            TRANSPORT: f("TRANSPORT\0")?,
            XIM_XCONNECT: f("_XIM_XCONNECT\0")?,
            XIM_PROTOCOL: f("_XIM_PROTOCOL\0")?,
            XIM_MOREDATA: f("_XIM_MOREDATA\0")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::client_message_frames;
    use alloc::vec::Vec;

    /// 构造测试期望的补零帧，保持边界断言独立于生产分帧逻辑。
    fn padded_frame(bytes: &[u8]) -> [u8; 20] {
        let mut frame = [0; 20];
        frame[..bytes.len()].copy_from_slice(bytes);
        frame
    }

    /// 覆盖空输入、整帧边界和多帧尾部补零及 MOREDATA 标记。
    #[test]
    fn client_message_frames_cover_boundary_lengths() {
        let cases = [(0usize, 1usize), (1, 1), (20, 1), (21, 2), (40, 2), (45, 3)];

        for &(len, expected_count) in &cases {
            let input: Vec<u8> = (0..len).map(|index| (index % 251) as u8).collect();
            let frames = client_message_frames(&input);
            assert_eq!(
                frames.len(),
                expected_count,
                "unexpected frame count for length {}",
                len
            );

            for (index, (is_more, frame)) in frames.iter().enumerate() {
                assert_eq!(
                    *is_more,
                    index + 1 < expected_count,
                    "unexpected MOREDATA flag for length {} frame {}",
                    len,
                    index
                );

                let start = index * 20;
                let end = core::cmp::min(start + 20, len);
                let expected = padded_frame(&input[start..end]);
                assert_eq!(
                    frame, &expected,
                    "unexpected payload for length {} frame {}",
                    len, index
                );

                if end - start < 20 {
                    assert!(
                        frame[end - start..].iter().all(|byte| *byte == 0),
                        "missing zero padding for length {} frame {}",
                        len,
                        index
                    );
                }
            }
        }
    }
}
