//! The resources crate's integration tests, in one binary so they compile and link once.

mod artifact_cache_download;
mod artifact_install;
mod managed_resource_commands;
mod manifest_foundation;
mod php_defaults;
mod php_extensions;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod php_trust;
mod resource_allocations;
mod runtime_adapters;
