//! FIFO queue and MCP stdio proxy for coordinating multiple AI agents sharing Roblox Studio.
//!
//! `studio-queue` can be run as a standalone CLI / MCP proxy binary or embedded as a Rust library
//! (for example inside **Roade**) to inspect active holders/waiters, promote or remove waiters,
//! force-clear stuck locks, or host the MCP proxy directly.
//!
//! # Embedding example
//!
//! ```no_run
//! use studio_queue::{QueueConfig, StudioQueue};
//!
//! let queue = StudioQueue::new(QueueConfig::default());
//! for studio in queue.list_studios()? {
//!     println!("{}: holder={:?}, waiters={}", studio.studio_id, studio.holder, studio.waiters.len());
//! }
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod playtest;
pub mod process;
pub mod proxy;
pub mod queue;
pub mod tools;

pub use proxy::{run_proxy, run_proxy_with_options, ProxyOptions};
pub use queue::{
    default_state_dir, AcquireOutcome, ActiveEdit, ActiveOp, EditRecord, EditScope, HoldKind,
    Holder, QueueConfig, QueueState, StudioQueue, Waiter,
};
