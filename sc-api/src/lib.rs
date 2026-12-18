//! Unofficial SoundCloud internal (v2) API client.
//!
//! Requires no API key: the client discovers the public web `client_id`
//! from soundcloud.com automatically (cached in process). Authenticate
//! with an OAuth token for private endpoints.
//!
//! Based on the approach of [`rsoundcloud`](https://github.com/barthofu/rsoundcloud).

pub mod auth;
mod client;
mod error;
pub mod models;
pub mod stream;

pub use client::SoundCloudClient;
pub use error::{Error, Result};
pub use models::*;
pub use stream::{StreamInfo, StreamKind};
