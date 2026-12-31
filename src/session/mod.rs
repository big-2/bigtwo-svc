// Public API - what other modules can use
pub use handlers::{create_session, get_online_count, link_routes, set_avatar, validate_session};
pub use middleware::jwt_auth;
pub use types::SessionClaims;

// Internal modules
pub(crate) mod cleanup_task;
mod creator;
mod generators;
mod handlers;
pub mod link;
mod middleware;
pub mod models;
pub mod repository;
pub mod service;
mod token;
mod types;
