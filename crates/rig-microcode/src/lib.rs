//! Lets a model speak in statements of eight bytes.
//!
//! A statement is a head of four bytes, each a word of a [`Codebook`], and two
//! numbers of earlier thoughts: `head[a, b]`, for example
//! `causes.causal.insight[3, 7]`. Any of 65,535 thoughts of a [`Talk`] can be meant
//! with two bytes, and a statement is a thought itself, so there can be
//! statements about statements.
//!
//! The model never sees the bytes. It is asked for named fields, gets back the
//! numbers its statements were given, and reads them as words. A model does not
//! pay by the byte: base64 is one of the shortest ways to write the bytes, and
//! the slowest and least reliable one to read. The numbers are in README.md.
//!
//! The crate knows no words. Whoever speaks brings the codebook, and two sides
//! speak the same one if its [`mark`](Codebook::mark) is the same: packed
//! statements start with it, and others are not read.

mod codebook;
mod talk;

pub use codebook::{Codebook, Statement, Words, Wrong};
pub use talk::{MOST_THOUGHTS, Talk, Thought};
