//! The game's executable as data: a PE loader and an x86 interpreter that
//! runs the game's logic code, with engine functions handled in Rust.

pub mod machine;
pub mod mem;
pub mod pe;
pub mod uop;

pub use machine::{Flow, Host, Machine, Stop};
pub use pe::Pe;
