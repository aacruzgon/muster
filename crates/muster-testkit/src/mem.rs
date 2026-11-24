//! `MemStore`, an in-memory `Store` that follows the core's rules, idempotent replay
//! included, so the server and CLI lanes can start before the real store lands. Filled by T0.
