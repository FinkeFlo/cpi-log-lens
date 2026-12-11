//! The routes of the API (`backend/app/api/`). Each module adds its own; the phases of the plan add more.

mod fetch;
mod tenants;

use crate::AppState;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new().merge(tenants::routes()).merge(fetch::routes())
}
