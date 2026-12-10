//! HTTP routes that receive provider status reports and write them into
//! `notify_deliveries`.
//!
//! Mount them into the service's axum app, e.g.
//! `app.merge(webhook::whatsapp::router(db, config))`.

pub mod resend;
pub mod status;
pub mod whatsapp;
