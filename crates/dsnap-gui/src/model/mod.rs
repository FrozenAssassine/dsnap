//! The interface's decisions, without drawing and without touching disks:
//! what is selected, what a backup or restore will do, what it costs and
//! what could go wrong. Everything here is unit tested on invented disks.

pub mod backup;
pub mod boxes;
pub mod restore;
