//! The routes of the API. Each module adds its own.

mod admin;
mod fetch;
mod logs;
mod query;
mod query_schema;
mod schedules;
mod stats;
mod tenants;

use crate::AppState;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(admin::routes())
        .merge(tenants::routes())
        .merge(fetch::routes())
        .merge(logs::routes())
        .merge(query::routes())
        .merge(schedules::routes())
        .merge(stats::routes())
}
