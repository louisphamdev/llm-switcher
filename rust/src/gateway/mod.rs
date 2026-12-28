//! The gateway: Claude Code, Codex and agy send their requests here, and each goes to the profile of its
//! tool, in the format that the provider speaks.

pub mod contract;
pub mod goalcheck;
pub mod idle;
pub mod request;
pub mod store;
pub mod windows;
