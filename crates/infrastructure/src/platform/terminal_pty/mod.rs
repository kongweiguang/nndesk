//! 持久化远程 PTY 终端能力域。
//!
//! @author kongweiguang

pub mod pty_buffer;
pub(crate) mod pty_reader;
pub mod pty_session;

pub use pty_buffer::{
    ConhostFilterOutcome, ConhostHandshakeFilter, PTY_REATTACH_REDRAW_DELAY,
    PTY_REPLAY_RING_CAPACITY_BYTES, PtyReplayRingBuffer, ResolvedShellSpec, Utf8ChunkAccumulator,
    decorate_shell_program, resolve_shell_spec,
};
pub use pty_session::{PersistentPtyManager, PtyTeardownObserver, PtyTeardownPhase};
