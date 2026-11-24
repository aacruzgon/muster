# Sources

- [SurrealDB `doc/UPGRADING.md` at v4.0.1](https://github.com/surrealdb/surrealdb/blob/v4.0.1/doc/UPGRADING.md), the primary release notes (the GitHub release bodies are empty): SurrealKV as the only engine in the standard binary, TiKV moved to `surreal-tikv`, serializable isolation refused by SurrealKV, `ALTER FIELD … MIGRATE`, compatibility levels, 4.0.1 fixes
- [SurrealDB source at v4.0.1](https://github.com/surrealdb/surrealdb/tree/v4.0.1): the parser (one field per `FULLTEXT` index, no `BETWEEN`), the language tests (nested fields in `SCHEMAFULL` objects, named migrations, isolation levels), export roles, `SHOW CHANGES` limits, the capability flags
- [SurrealDB transactions and isolation](https://surrealdb.com/docs/transactions-and-isolation): snapshot isolation, write-write conflicts at commit, retries
- [SurrealDB license](https://github.com/surrealdb/surrealdb/blob/main/LICENSE): BSL 1.1, no database-as-a-service use, Change Date 2030-11-03
- [SurrealDB releases](https://github.com/surrealdb/surrealdb/releases): 4.0.0 on 2026-11-03, 4.0.1 on 2026-11-09
- [Beads](https://github.com/gastownhall/beads) and its [IDE setup docs](https://github.com/gastownhall/beads/blob/main/docs/getting-started/ide-setup.md)
- [beads\_rust](https://github.com/Dicklesworthstone/beads_rust), its [LICENSE](https://github.com/Dicklesworthstone/beads_rust/blob/main/LICENSE) and its [storage engine operating model](https://github.com/Dicklesworthstone/beads_rust/blob/main/docs/reliability/ENGINE_OPERATING_MODEL.md)
- [Turso](https://github.com/tursodatabase/turso) and [libSQL](https://github.com/tursodatabase/libsql)
- [Backlog.md](https://github.com/MrLesk/Backlog.md)
- [age](https://github.com/FiloSottile/age)
- [OpenAPI Specification 3.2](https://spec.openapis.org/oas/v3.2) and [sequential media types](https://learn.openapis.org/specification/media-types), for server-sent events with `itemSchema`
- [utoipa changelog](https://github.com/juhaku/utoipa/blob/master/utoipa/CHANGELOG.md): 6.0.0 (2026-09-23) adds OpenAPI 3.2 and SSE modelling, opt-in with `OpenApiVersion::Version32` (the default stays 3.1.0)
- [oasdiff](https://github.com/oasdiff/oasdiff), breaking-change detection between OpenAPI versions, and its [issue #1167](https://github.com/oasdiff/oasdiff/issues/1167): changes inside an `itemSchema` aren't classified
- [draft-ietf-httpapi-idempotency-key-header-09](https://datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header/09/): the `Idempotency-Key` header, a Structured Field String
- [systemd.exec(5)](https://www.freedesktop.org/software/systemd/man/257/systemd.exec.html) and [loginctl(1)](https://www.freedesktop.org/software/systemd/man/257/loginctl.html), systemd 257 as shipped in Debian 13: `LoadCredential=`, `RuntimeDirectory=`, `StateDirectory=`, `ProtectSystem=strict`, lingering
- [Tailscale v1.106.0](https://github.com/tailscale/tailscale/tree/v1.106.0): the local API's WhoIs and its socket permissions on Linux and macOS
- `launchd.plist(5)` on macOS: `StartCalendarInterval` runs a missed job at the next wake; `StartInterval` skips runs while asleep
- [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457), Problem Details for HTTP APIs
