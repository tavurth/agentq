//! Cargo's side of the queue: requests read apart for merging, its JSON
//! messages read back, and compile errors put to the agent claiming the file.

pub mod args;
pub mod attribute;
pub mod json;
