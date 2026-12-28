//! One machine on two servers.
//!
//! The machine has the memory of both. Its processors run on one server at a time, all of them, and cross together to
//! where the memory they work on is; the few pages both servers need lie on both, and go along when they changed
//! ([`pages`]). Its devices stay on the server it was started on, its home, and touch its memory only while its
//! processors are there: they are stopped as the processors leave and go on as they come back, each as a pause and a
//! resume do it. What the machine asks of a device from the other server takes its processors home, and so does what
//! comes in for it from outside.
//!
//! To the machine a crossing is an instruction that took long. Neither its kernel nor its programs know of it.

pub mod carried;
pub mod hunger;
pub mod link;
pub mod pages;
pub mod served;

pub use super::bus::lock;
