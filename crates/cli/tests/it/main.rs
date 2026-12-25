//! The CLI's integration tests, in one binary so they compile and link once.

#![cfg(test)]

use pv_fake::file_events;

mod ca;
mod cleanup;
mod composer;
mod daemon;
mod dns;
mod doctor;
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
