//! Copies MySQL tables from one database to another.
//!
//! Everything except [`ui`] is independent of the interface, so the command
//! line and the app run exactly the same code.

pub mod autostart;
pub mod backup;
pub mod config;
pub mod copy;
pub mod db;
pub mod instance;
pub mod program;
pub mod schedule;
pub mod service;
pub mod sql;
pub mod transfer;
pub mod tunnel;
pub mod ui;
pub mod update;
