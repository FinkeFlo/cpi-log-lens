//! SQL of the tables, one module per table (`backend/app/repositories/`). Plain functions on a connection: the
//! caller decides whether it is the writer or a reader.

pub mod fetch_runs;
pub mod file_imports;
pub mod logs;
pub mod schedules;
pub mod settings;
pub mod tenants;
