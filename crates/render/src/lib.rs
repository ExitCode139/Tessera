//! Phase 2 产品级渲染面：libghostty-vt RenderState → 软件光栅化 → winit 窗口（Windows 首增量）。
//!
//! Task 1 脚手架：crate 注册 + libghostty-vt 1.1.0 provisioning/链接（见 build.rs）。
//! 模块自 T2 起填充——跨平台编译：`ffi`/`error`/`snapshot`/`render`/`font`；
//! 仅 Windows（extern FFI / winit）：`terminal`/`extract`/`input`/`app`/`window`。
//! 见 docs/plans/2026-12-26-phase2-render-surface-plan.md。
//!
//! `not(windows)` 的 dead_code allow 自 T2 起 load-bearing：unix 侧跨平台模块编译
//! 但因 terminal 缺失而未被使用，Linux prebuilt 链接属后续增量（设计 §12.3）。

#![cfg_attr(not(windows), allow(dead_code))]

pub mod error;
pub mod ffi;
pub mod snapshot;
pub mod font;
pub mod render;
#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod extract;
#[cfg(windows)]
pub mod input;
#[cfg(windows)]
pub mod terminal;
#[cfg(windows)]
pub mod window;
