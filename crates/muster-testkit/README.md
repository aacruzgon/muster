# muster-testkit

Test support for the workspace (docs/testing.md): an in-memory `Store`, a checker for the histories the concurrency tests record, starting a throwaway SurrealDB server, a TCP fault proxy that delays, drops and cuts connections, writing stand-in scripts a test can run at once, a procedure run as large as one can be, and a sandbox that keeps a test's `musterd` away from the one its user runs.
