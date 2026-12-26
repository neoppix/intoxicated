//! Runs the Windows build of Roblox Studio inside a native FreeBSD process.
//!
//! Studio's own machine code executes directly. Its DLLs, including the
//! Microsoft C++ runtime Roblox ships, are mapped by `modules`; everything it
//! asks of Windows is answered by the Rust functions in `dll`. See
//! docs/STUDIO.md for why it is built this way.

#![allow(unknown_lints, function_casts_as_integer, private_interfaces)]
#![cfg(all(target_os = "freebsd", target_arch = "x86_64"))]

pub mod abi;
pub mod diag;
pub mod dll;
pub mod vulkan;
mod vulkan_table;
pub mod win;
pub mod fault;
pub mod futex;
pub mod modules;
pub mod object;
pub mod pe;
pub mod registry;
pub mod seh;
pub mod shared;
pub mod teb;
pub mod unwind;
