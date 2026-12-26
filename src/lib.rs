//! depup - 多言語対応の依存関係アップデーターライブラリ
//!
//! 複数のプログラミング言語の依存関係更新に必要なコア機能を提供する:
//! - Node.js（package.json）対応
//! - Python（pyproject.toml）対応
//! - Rust（Cargo.toml）対応
//! - Go（go.mod）対応
//! - Ruby（Gemfile）対応
//! - PHP（composer.json）対応
//! - Java（build.gradle / build.gradle.kts）対応

pub mod cargo_rollback;
mod cargo_scope;
pub mod cli;
pub mod config;
pub mod domain;
pub mod error;
mod file_snapshot;
pub mod global_config;
pub mod install;
pub mod manifest;
pub mod node_lock;
mod node_scope;
pub mod orchestrator;
pub mod osv;
pub mod output;
pub mod package_manager;
pub mod parser;
mod pnpm_overrides;
mod process_probe;
pub mod progress;
pub mod registry;
mod registry_sources;
mod submodules;
pub mod tauri_sync;
#[cfg(test)]
pub(crate) mod test_support;
pub mod update;
mod user_path;
