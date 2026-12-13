#![allow(unused_imports, clippy::new_without_default, dead_code)]
pub mod challenge;
pub mod empty;
pub mod reference;
pub mod testing;
pub mod tutorial;

pub const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/builtin-ai.tar.gz"));
