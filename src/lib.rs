//! FIFO queue and MCP stdio proxy for coordinating multiple AI agents sharing Roblox Studio.
//!
//! [`run`] is the whole program, so that another program can have it inside.

mod cli;
mod client;
mod config;
mod console;
mod doctor;
mod json;
mod live;
mod playtest;
mod process;
mod proxy;
mod queue;
mod rpc;
mod state;
mod studio;
mod tools;
mod wake;

pub use cli::run;
