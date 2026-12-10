//! Live tests: real calls to Resend's and Meta's sandboxes.
//!
//! Built only with `--features live`, and skipped unless `MILD_LIVE_TESTS=1`
//! (or `MILD_LIVE_TEST=1`). Keys come from the process environment only.
//! See `README.md` next to this file for the command and the variables.

#[path = "../common/mod.rs"]
mod common;

mod email;
mod harness;
mod whatsapp;
