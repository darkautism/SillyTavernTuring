//! Lifts every program hidden in a SillyTavern card into one tree, runs that
//! tree with its state unknown, and reads off what is left: text that never
//! changes, state, the rules between them, and the parts not understood.

pub mod card;
pub mod expr;
pub mod extract;
pub mod initvar;
pub mod machine;
mod macros;
pub mod mvu;
pub mod reduce;
pub mod script;
pub mod template;

pub use extract::{Extraction, extract, extract_with};
