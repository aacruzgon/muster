#![doc = include_str!("../README.md")]

mod dto;
mod problem;

pub use dto::{
    BlockBody, ClaimBody, ClaimResponse, CloseBody, CreateTaskBody, LinkBody, NoteBody,
    ReleaseBody, RenewBody, RenewResponse, TaskList,
};
pub use problem::Problem;

/// The API's major version: the `/v1` prefix. Breaking changes need a new one (ADR 0002).
pub const API_VERSION: u16 = 1;

/// Response header carrying the API version.
pub const HEADER_API_VERSION: &str = "Muster-API-Version";
/// Response header carrying the database schema version.
pub const HEADER_SCHEMA_VERSION: &str = "Muster-Schema-Version";
/// Request header carrying a write's idempotency key.
pub const HEADER_IDEMPOTENCY_KEY: &str = "Idempotency-Key";
/// Request header naming the agent, `machine:name`.
pub const HEADER_AGENT: &str = "Muster-Agent";
/// The media type of problem details.
pub const PROBLEM_JSON: &str = "application/problem+json";
