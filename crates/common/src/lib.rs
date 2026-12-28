//! What both the engine and the program need, whatever system they run on. Nothing in here asks the system for anything that the
//! standard library does not know, and nothing from elsewhere is needed to build it.

pub mod error;
pub mod lang;
pub mod sync;
pub mod util;