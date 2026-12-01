#![forbid(unsafe_op_in_unsafe_fn)]

pub mod audit;
pub mod backend;
pub mod borg;
pub mod broker;
pub mod config;
pub mod doctor;
pub mod domain;
pub mod index;
pub mod items;
pub mod jobs;
pub mod packages;
pub mod pause;
pub mod recovery;
pub mod rehearsal;
pub mod restore;
pub mod setup;
pub mod system;
pub mod ui;

pub use backend::{Backend, DiffStream, FileStream};
pub use borg::BorgBackend;
pub use config::Config;

mod pipe;
