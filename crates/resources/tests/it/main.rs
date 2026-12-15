//! The resources crate's integration tests, in one binary so they compile and link once.

#![cfg(test)]

mod app_update_manifest;
mod artifact_cache_download;
mod artifact_install;
mod download;
mod managed_resource_commands;
mod manifest_foundation;
mod php_defaults;
mod php_extensions;
mod resource_allocations;
mod runtime_adapters;
