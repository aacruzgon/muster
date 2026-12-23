# muster-testkit

Test support for the workspace (docs/testing.md): starting a throwaway SurrealDB server, a TCP fault proxy that delays, drops and cuts connections, writing stand-in scripts a test can run at once, a procedure run as large as one can be, a sandbox that keeps a test's `musterd` away from the one its user runs, and fake workers that fire real `rex-agent` hooks. Phase 1 fills it in.
