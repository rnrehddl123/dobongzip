//! Everything that the engine wants from Windows, apart from the library of 7-Zip in [`crate::sevenzip`]. `scripts\boundary.ps1`
//! makes sure that nobody asks for it anywhere else.
//!
//! In here is only how to ask. What to do with the answer, and what people get to read about it, is up to whoever asks. That is why
//! nothing in here has a text for people, and why errors are those of the system.

pub mod crypto;
pub mod file;
pub mod library;
pub mod path;
pub mod recycle;
pub mod system;
pub mod text;
pub mod time;
pub mod volume;
