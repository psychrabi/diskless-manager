//! The client's screen as a VNC server for the boot server's browser relay.
//!
//! It accepts one address, the boot server's, and a password made up for this
//! run. It runs as a process of its own, so a graphics driver that crashes
//! while the screen is read does not take the rest of Diskless Client with it.

mod capture;
mod gl;
mod input;
mod rfb;
mod server;

pub use capture::cards;
pub use server::serve;
