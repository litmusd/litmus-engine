//! Perception, navigation and bot execution. Use [`nav`] with [`vision::FogOfWar`]
//! for offline planning, or [`runtime::WorldView`] for local perception inputs.
//! The live [`engine::Gateway`] requires a Server v1 socket and SHM arena.

/// Public messages for clients and alternative implementations of Engine v1.
pub mod engine_v1 {
    include!(concat!(env!("OUT_DIR"), "/litmus.engine.v1.rs"));
}

pub mod action;
pub mod control;
pub mod engine;
pub mod ipc;
pub mod nav;
pub mod operation;
pub mod reflex;
pub mod runtime;
pub mod vision;
