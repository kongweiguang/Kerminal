<!-- @author kongweiguang -->

# Vendored source

`russh` 0.65.1 is copied from the resolved Cargo registry source at `russh-0.65.1`:

- Upstream: https://github.com/Eugeny/russh
- Crate version: `russh 0.65.1`
- License: Apache-2.0 (see `LICENSE-2.0.txt`)

## Local patch retained on 0.65.1

1. **RFC 4254 §5.3 two-way `SSH_MSG_CHANNEL_CLOSE` handshake & half-closed channel tracking**
   (`src/lib_inner.rs`, `src/session.rs`, `src/client/encrypted.rs`, `src/server/encrypted.rs`):
   - Upstream `russh 0.63.3`–`0.65.4` checks `self.common.is_established_channel(channel_num)`
     before handling an incoming `SSH_MSG_CHANNEL_CLOSE`, while `Encrypted::close()` removed
     the channel from `enc.channels` as soon as the local side sent `SSH_MSG_CHANNEL_CLOSE`.
   - Whenever a client or server closed a single channel (e.g. closing one SSH PTY tab on a
     shared connection), the peer's RFC 4254 §5.3 `SSH_MSG_CHANNEL_CLOSE` reply was silently
     dropped, leaving `Session.channels` leaked and `ChannelReadHalf::wait()` hanging forever.
   - Adds `ChannelParams::local_close_sent: bool`, keeps the established channel in
     `enc.channels` after sending local `CHANNEL_CLOSE` (blocking further outgoing data/EOF/window
     updates on that channel), and adds `Encrypted::close_from_peer()` (which removes the
     channel, drops any unsent pending data per GHSA-m6v5-wqxv-mffh, and replies with
     `CHANNEL_CLOSE` only if `!local_close_sent`).
   - Verification:
     - `cargo test -p kerminal-infrastructure --test ssh_connections`
