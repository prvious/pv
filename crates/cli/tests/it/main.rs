//! The CLI's integration tests, in one binary so they compile and link once.

#![cfg(test)]

mod ca;
mod composer;
mod daemon;
mod dns;
mod doctor;
#[cfg(unix)]
#[path = "../../../daemon/tests/it/file_events.rs"]
mod file_events;
mod init;
mod jobs;
mod linux_daemon_registration;
mod linux_daemon_registration_system;
mod linux_dns;
mod linux_helper_system;
mod list;
mod logs;
mod mailpit;
mod mysql;
mod php;
mod postgres;
mod presentation;
mod project_env;
mod project_open;
mod project_unlink;
mod redis;
mod rustfs;
mod setup;
mod status;
mod support;
mod update;
