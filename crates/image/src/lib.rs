//! Images, and the things that travel as images.
//!
//! Two halves. Pulling a reference, talking to a registry and fetching a
//! model are plain network and file work and build anywhere. Extracting
//! layers into a store a container can run from is Linux's: it is made
//! of `openat2`, device nodes and overlay attributes. The first half is
//! what a non-Linux build of this project has, and all it has.

pub mod model;
pub mod osv;
pub mod reference;
pub mod registry;

#[cfg(target_os = "linux")]
pub mod extract;
#[cfg(target_os = "linux")]
mod store;
#[cfg(target_os = "linux")]
pub use store::*;

#[cfg(not(target_os = "linux"))]
pub use reference::Reference;
