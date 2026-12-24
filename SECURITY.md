# Security Policy

## Reporting a Vulnerability

Please **do not** open public GitHub issues for security vulnerabilities.

Instead, report vulnerabilities privately via **GitHub Security Advisories** ("Report a vulnerability" under the repository's **Security** tab at `https://github.com/akort-org/akort/security/advisories/new`).

Please include:
- A clear description of the vulnerability and affected component (`akort-daemon`, `containment`, `mcp`, `mesh`, `coordination-server`, `akort-client`, `akort-gpui`, or another `akort-daemon-*`, `akort-provider*`, `akort-client-*` or `akort-ui-*` crate).
- Exact reproduction steps or a minimal proof of concept.
- The security boundary violated and expected impact.

## Key Security Boundaries

1. **Local worker containment (`daemon/containment/src/containment/`):** Locally spawned workers must not reach host `$STATE_DIR` (`akortd.sock`, `session.token`, `akortd.sqlite3`), host loopback, host abstract Unix sockets, or owner processes.
2. **Service-layer authorization (`daemon/authz/src/authz.rs`):** Every gRPC and MCP call must enforce authenticated principal, role, mission, and subtree scope inside `AkortDaemon::read` / `AkortDaemon::submit`.
3. **Zero-knowledge coordination server (`apps/coordination-server/`):** The relay must never observe plaintext code, prompts, file paths, or credentials, and cannot unilaterally authorize or revoke paired devices.
4. **Quarantined Git bundles & Single-Owner Refresh (`docs/architecture/08-coordination-server-and-mesh.md`):** Dispatched bundles must verify inside OS containment with `protocol.file.allow=never` and `env_clear()`; rotating OAuth refresh tokens must never leave their single owner daemon.
