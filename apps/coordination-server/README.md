# Akort coordination server

A small, stateless-by-design Rust (actix-web) service that lets Akort nodes and mobile apps find each other without trusting the server. It provides four things:

- **Rendezvous**: a one-shot drop for an encrypted pairing offer.
- **Tunnel relay**: forwards opaque ciphertext frames between nodes (WebSocket and HTTP POST).
- **Push wakeup broker**: turns a signed "wake" request into a content-free push notification.
- **Revocation relay**: stores and serves operator-signed device revocations verbatim.

It also exposes health, readiness and Prometheus metrics, plus a bearer-gated API for the operator portal: read-only views and one mutation, the server-wide wake policy (`PUT /v1/admin/wake-policy`).

## Zero-knowledge posture

The server is a mailbox, not an authority.

| The server sees | The server never sees |
| --- | --- |
| Opaque rendezvous handles and ciphertext length | Pairing secrets, or any plaintext of an offer (it never generates handles or secrets) |
| `environment_id`, `device_id`, `node_id` (a hash of a public key) | Prompts, repo names, file paths, transcripts, push bodies |
| Public keys and signatures, `wake_kind` (one of four coarse values) | Private keys; ciphertext content, which it never decrypts or inspects beyond length |
| Frame sizes, timestamps, push tokens, the client IP (rate limiting only) | Anything inside a tunnel frame |

Consequences worth knowing:

- Every signature the server checks (tunnel hello, relay POST, push registration, wakeup, revocation) only filters garbage. Authority stays with the origin daemon, which pins the keys it trusts.
- Revocation envelopes are stored and returned exactly as posted. The server cannot create or alter one.
- A wakeup payload carries exactly `environment_id`, `wake_kind` and `opaque_nonce`; any extra request field is a 400. The wake policy can force every wakeup to `generic`.
- Metrics never carry IDs as labels.
- Accepted residual: the server can observe the Mode 2 `PairStartResponse` metadata, which reveals the pairing audience, the scopes and the origin's direct TLS SPKI hash. It carries no secrets: no code, prompts, paths or credentials.

## Endpoints

| Method and path | Purpose |
| --- | --- |
| `POST /v1/rendezvous`, `GET /v1/rendezvous/{handle}` | Store an offer (TTL at most 10 minutes) and take it exactly once. Per-IP rate limit and lockout. |
| `GET /v1/tunnel` | WebSocket relay (challenge, hello, welcome, acknowledged frames; see below). |
| `POST /v1/relay` | Send one frame over HTTP, signed with `X-Akort-Node-Pub` and `X-Akort-Node-Sig` (relay v2 string below). |
| `PUT` / `DELETE /v1/push/registrations` | Register or remove a push token (at most 512 bytes) for an environment (sender key pinned on first use). |
| `POST /v1/wakeups` | Signed wakeup, fanned out to the environment's registrations. |
| `POST /v1/revocations` | Submit a signed revocation. Per-IP rate limit, shared with rendezvous (429 `rate_limited`). 202 `{"accepted":true}`; 400 `bad_signature`; 409 `replay`; 503 `capacity`. |
| `GET /v1/revocations/{environment_id}?since_ms=&operator_pub_b64=` | List stored envelopes with `issued_at_ms >= since_ms`, oldest first. With `operator_pub_b64` only that signer's envelopes are returned; without it, every signer's. |
| `POST /v2/ns/{ns}/signers` | Enroll an operator key into namespace `ns = hex(SHA-256(env_pub))`, signed by `env_pub`. 200 `{"enrolled":true}`; 409 `stale_enrollment` when `issued_at_ms` is more than 5 minutes old, more than 30 seconds ahead of the server clock, or not above the last accepted enrollment; 403 `namespace_mismatch` when `env_pub` does not hash to `ns`; 400 `bad_signature`; 503 `capacity`. |
| `POST /v2/ns/{ns}/revocations` | Submit a revocation whose signature binds `ns`. 202 `{"accepted":true}`; 403 `signer_not_enrolled`; 400 `bad_signature`; 409 `replay`; 429 `namespace_quota` when this is the namespace's first live envelope and its creating address already has 16 live namespaces; 503 `capacity`. |
| `GET /v2/ns/{ns}/revocations?since_ms=` | List the namespace's envelopes, oldest first. 403 `signer_not_enrolled` when the namespace has no enrollment (for example after a relay restart), which tells the daemon to re-enroll. |
| `GET /healthz`, `GET /readyz`, `GET /metrics` | Liveness, readiness (503 unless ready, see below), Prometheus text. |
| `GET /v1/admin/overview`, `GET /v1/admin/environments`, `PUT /v1/admin/wake-policy` | Operator portal API. Requires `Authorization: Bearer <COORD_ADMIN_TOKEN>`. `PUT` takes `{"mode":"typed"\|"generic"}` and sets the server-wide wake policy at runtime (not persisted; `generic` overrides every environment). |

Revocations are isolated per signer: each `(environment_id, operator_pub_b64)` keeps at most 256 envelopes (oldest evicted), an environment accepts at most 16 signers (a new signer beyond that gets 503 `capacity`; an existing signer's log is never evicted), at most 10,000 environments are tracked, and envelopes expire 30 days after the server received them. The replay set for `(environment_id, operator, nonce)` is kept for the full 30 days even after the envelope is evicted. The daemon should pass its pinned operator key as `operator_pub_b64` so a foreign signer's envelopes never reach it. Errors are always `{"error":"<code>"}`, including body-size and JSON failures. The full wire contract is in `src/wire.rs`.

Global bounds (v3): the server holds at most `MAX_REVOCATIONS_TOTAL = 100,000` envelopes and at most 100,000 replay records across all environments. A post that would exceed either gets 503 `capacity` before any state changes; the server never evicts another signer's envelopes or forgets a nonce to make room, and a replayed nonce still gets 409 `replay`. Space frees as 30-day entries expire (swept at most once per minute). `POST /v1/revocations` passes through the same per-IP token bucket as rendezvous (30 requests per minute per IP, 429 `rate_limited` with `Retry-After`) before its body is read, and the body is capped at 4 KiB.

**Legacy v1 residual risk.** v1 revocations are verified only against the self-declared `operator_pub_b64`, so an attacker who knows an `environment_id` can occupy its 16 signer slots there. v1 stays for the shipped portal and is unchanged; the daemon never reads it.

**v2 namespaces close this.** A namespace is `hex(SHA-256(env_pub))` of the origin's Ed25519 key, so only the origin can enroll operators into it, and only enrolled operators can post. Every revocation signature binds `ns`, so an envelope cannot be replayed into another namespace. Storage, replay protection and caps are per namespace (16 operators, 256 envelopes per operator, at most 10,000 namespaces), and all three v2 routes pass through the per-IP token bucket before their query or body is parsed. An attacker who reuses the victim's `environment_id` inside its own namespace stays in that namespace.

- **Reservation.** Each namespace may hold `NS_RESERVED_ENTRIES = 8` envelopes and 8 replay records that do not count against the shared pool. Only usage above that is bounded by the shared v2 pool of `MAX_NS_SHARED_ENTRIES = 10,000` envelopes and `MAX_NS_SHARED_REPLAY = 10,000` replay records, so other namespaces filling the pool cannot lock an enrolled operator out of its first 8 posts. Past that, a post gets 503 `capacity`.
- **Freshness.** An enrollment's signed `issued_at_ms` must satisfy `now - 5 min <= issued_at_ms <= now + 30 s` on the server clock (`ENROLL_MAX_AGE_MS`, `ENROLL_MAX_SKEW_MS`), and exceed the namespace's high-water mark of accepted enrollments; otherwise 409 `stale_enrollment`. The window is asymmetric on purpose: a future-dated enrollment would also pin the high-water mark ahead of every honest enrollment. A zero or ancient timestamp is outside the window. Daemons therefore enroll with their current time (clock skew beyond 30 s ahead is rejected), strictly increasing per namespace. A rejected enrollment creates no state, so the namespace stays unknown (GET 403).
- **Namespace quota.** Namespaces are free to mint, and one live envelope makes a namespace unevictable, so pinning them is limited per source: at most `MAX_LIVE_NAMESPACES_PER_SOURCE = 16` namespaces with a live envelope per client address, keyed by IPv4 /32 or IPv6 /64 as resolved for the rate limiter (the peer, or `X-Forwarded-For` with `COORD_TRUST_PROXY=true`). A namespace is charged to the source that enrolled it only while it holds at least one live envelope: the charge is taken by its first post and released when its last envelope expires. Enrolling never charges, so abandoned enrollments cannot lock an address out; they are idle slots, evicted first at the namespace cap. The first post of a 17th namespace gets 429 `namespace_quota` (not `rate_limited`, which has `Retry-After`; not 503 `capacity`) and stores nothing. The check, the charge and the insert are one critical section, so concurrent first posts cannot overshoot. A namespace whose envelopes expired and that is posted to again is charged again, with the same 429 if its source filled up meanwhile. The per-source table holds at most 10,000 sources; a first post from a source that does not fit is refused with 503 `capacity`, and live counts are never evicted. The limit is a constant in `src/revocation.rs` (`Limits`, `RevocationStore::with_limits`), not an environment variable yet.
- **Eviction.** At the 10,000 namespace cap, a new enrollment evicts the least-recently-active namespace (last enroll or post) that holds no live envelopes; that daemon recovers through the 403 then re-enroll path. Only when every namespace holds live envelopes does the enrollment get 503 `capacity`. Eviction forgets the high-water mark, so the freshness window is what bounds replay of a captured enrollment afterwards (constant space, no nonce log): it can be replayed until 5 minutes after its own `issued_at_ms`, which is up to 5 min 30 s after the origin sent it (a timestamp may be 30 s ahead), and only re-enrolls an operator the origin itself enrolled.
- **Quota trade-offs.** The quota is per address, not per person. Clients behind one NAT or carrier-grade NAT share 16 live namespaces, so a deployment where more than 16 origins enroll from one address sees 429 `namespace_quota` on the first post of the rest until their envelopes expire (30 days); raise `MAX_LIVE_NAMESPACES_PER_SOURCE` there. Residual: an attacker with many addresses (a botnet, or one IPv6 network handing out many /64s) can still pin up to 16 namespaces per address, so the quota raises the cost of exhausting the 10,000 slots rather than making it impossible. That is acceptable for the same reason v2 stays small: the daemon is the authority, and revocations also travel over the mesh, so a full relay delays but never blocks a revocation. The per-IP bucket still applies to every v2 route.
- **Expiry is exact.** Every v2 request first reaps all expired records through an index of namespaces by their oldest record, touching only those that are due, before it decides anything. A quota, shared-pool or eviction decision therefore never sees an expired but unswept envelope as live; there is no 60 second window of false 429 `namespace_quota` or 503 `capacity`.
- **Post-eviction replay and the quota.** A namespace is charged to the source that *enrolled* it, and a later enrollment does not change that. Residual: after a namespace is evicted, a captured enrollment replayed from another address within the replay window (up to 5 min 30 s) recreates it charged to the replaying address. If that address already holds 16 live namespaces, the real operator's first post into the recreated namespace gets 429 `namespace_quota`, and this outlasts the replay window: it persists until the namespace is evicted again (only idle namespaces are, and only at the 10,000 cap) or its charge moves with a fresh enrollment after an eviction. The replayer needs a captured, validly signed enrollment and 16 live namespaces of its own, and the effect is a delayed revocation on the relay, not a lost one: the daemon is the authority and revocations also travel over the mesh.

All of this state is in memory, like everything else: after a relay restart the daemon re-enrolls with a fresh timestamp.

### Signing strings (v2)

All signatures are Ed25519 over UTF-8 text joined with `\n` and no trailing newline. Builders live in `src/crypto.rs`.

- Relay POST: `akort-relay-v2\n{source_id}\n{dest_id}\n{session_id}\n{signal_kind or "-"}\n{timestamp_ms}\n{hex_sha256(ciphertext)}`. It binds the whole routing envelope, so a captured signature cannot be replayed to another destination, session or signal kind.
- Push registration `PUT` / `DELETE`: `akort-push-v2\n{register|unregister}\n{environment_id}\n{platform}\n{push_token}\n{privacy_mode}\n{issued_at_ms}`. It binds the operation, so a captured register cannot be replayed as an unregister or the reverse. Mutations are monotonic per `(environment_id, push_token)`: `issued_at_ms` at or below the last accepted one gets 409 `stale_mutation`. The sender key pinned for an environment survives deleting its last token and is released after 30 days without a mutation.
- Operator enrollment: `akort-enroll-v2\n{ns}\n{operator_pub_b64}\n{issued_at_ms}\n{nonce_b64}`, signed by `env_pub`.
- Namespaced revocation: `akort-revocation-v2\n{ns}\n{environment_id}\n{device_id}\n{issued_at_ms}\n{nonce_b64}`, signed by an enrolled operator.
- Tunnel hello, wakeup and v1 revocation strings are unchanged from v1.

### Tunnel delivery: sequence numbers and acks (v3)

Delivery over `GET /v1/tunnel` is acknowledged and flow-controlled.

- Every server-to-client `data` and `signal` frame carries an added `seq: u64`. It is monotonic per destination `node_id` queue, survives reconnects of that node, and is never reused while the queue lives. All other fields are forwarded unchanged.
- `signal` kind `session_close` ends one session: its 1-byte ciphertext is a reason code, and it is forwarded like any other signal. Peers send it so the other end fails in-flight work at once (for IK sessions it is the only close: data frames carry raw Noise bytes with arbitrary chunking, so no in-band marker is unambiguous). A signal of an unknown kind is refused as `invalid_body`, one strike.
- `welcome` carries `relay_instance_id` (16 random bytes, base64url), generated once per server process. `seq` restarts when it changes.
- The client sends `{"type":"ack","seq":N}`. It is cumulative: it frees every queued frame for that node with `seq <= N`. A frame becomes ack-eligible as its write to the socket starts (a fast client may ack before that write returns); a failed write reverts it to pending, and pending frames are requeued on teardown. An ack must name a `seq` written on this connection and not yet acked, or repeat the connection's previous ack exactly; anything else (a `seq` sent to another destination, never sent, or older than the last ack) is a protocol violation (`invalid_ack`) and counts as a strike.
- Sent-but-unacked frames stay charged (including the added `seq` field) to the queue budgets (64 frames and 8 MiB per destination, 64 MiB total) and to the connection's window until acked or until that connection's task ends. The 60 second TTL and budget eviction drop only frames not yet sent; a destination whose budget is full of in-flight frames gets `capacity` for new frames. A replacing connection starts sending only after the old connection's teardown (at most the 5 second close timeout) returns its unacked frames to the queue.
- Flow window: a connection's writer sends only while unacked sent bytes are at most 2 MiB (`TUNNEL_INFLIGHT_WINDOW_BYTES`), but always allows at least one frame in flight. That keeps the fixed 32-slot outbound channel of the WebSocket library from growing past one window per socket.
- Delivery is at-least-once. After a reconnect or a handoff to a new connection, the new writer resends from the oldest unacked frame, so a frame may arrive twice. **Receivers must dedupe on `(relay_instance_id, seq)`**, reset dedupe state when `relay_instance_id` changes, and ack cumulatively after processing.
- Closing a session is bounded: `close()` has a 5 second timeout, and the connection slot and registry entry are released whether or not the peer answers. Expired sessions are filtered out of admin reads at read time, and the session sweep runs at most once per 60 seconds, never per insert at capacity.
- Ingress is bounded: at most `MAX_CONNECTIONS = 1024` live sockets (503 `capacity` before upgrade), a global `INGRESS_BUDGET_BYTES = 64 MiB` reassembly budget shared by all connections (fragments are copied into owned buffers; when the budget is exhausted the socket closes 1013 immediately, including during hello, and clients should reconnect with backoff), and at most 256 fragments per message (close 1009). A message over 2 MiB closes 1002.

### Push storage bounds and tombstones (v3)

- `push_token` is at most 512 bytes (400 `invalid_push_token` beyond that).
- Each live registration reserves the slot its tombstone will use. An environment holds at most 32 live registrations, and registrations plus retired tombstones are capped at 64 per environment and `MAX_REGISTRATIONS_TOTAL = 20,000` globally; beyond that a new registration gets 503 `capacity`. A deleted token's slot stays reserved until its tombstone expires (at least 10 minutes), and global reclamation of expired tombstones can lag expiry by up to one 60 second sweep interval.
- An unregister leaves a tombstone that records the last mutation's `issued_at_ms`, which is what makes stale-mutation rejection survive a delete. Deleting a registered token converts it in place and never fails for capacity. Deleting a token with no live registration uses a separate pool (16 per environment, 4,096 globally); when full, the request gets 503 `capacity` before any state changes, except that a newer delete for a token that already has a tombstone refreshes it in place. Live tombstones are never evicted, and tombstones are keyed by a SHA-256 digest of the token.
- A tombstone lives until its `issued_at_ms` plus the 300 second skew window plus 1 second, measured on the server clock, and at least 10 minutes from receipt. That is strictly longer than any delayed request the skew check would still admit, so a captured older register can never resurrect a deleted token.

### Cross-origin access and caching

- `COORD_PORTAL_ORIGINS` is an exact-match CORS allowlist applied to `/v1/admin/*` and `/v1/revocations*` (GET, POST, `OPTIONS` preflight, `Content-Type` header; admin also allows `Authorization`). Every other route sends no CORS headers. CORS is not authentication: admin routes still need the bearer token and revocations still need a valid signature.
- Every rendezvous response (201, 200, 400, 404, 409, 429, 503) carries `Cache-Control: no-store`, so an intermediary never stores or replays a one-shot offer.
- Request bodies are only read after the gate passes: the per-IP rate limit (rendezvous and `POST /v1/revocations`) and the admin bearer check run first, then the body is read up to a per-route cap. A body over the cap is 413 `payload_too_large`.

### Known limitation

Wakeup signatures carry no issued-at time (`akort-wakeup-v1\n{environment_id}\n{wake_kind}\n{opaque_nonce}`), so a captured wakeup can be replayed once the 10-minute nonce cache has forgotten it. The effect is a spurious content-free wake; no data is exposed. A signed timestamp is a recorded follow-up.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `COORD_BIND` | `0.0.0.0:8080` | Listen address. |
| `COORD_ADMIN_TOKEN` | unset | Bearer token for `/v1/admin/*`. When unset those routes return 404. Treat it as a secret; never bake it into an image. |
| `COORD_PORTAL_ORIGINS` | none | Comma-separated CORS origins allowed on `/v1/admin/*` and `/v1/revocations*`, such as `https://portal.example.com`. |
| `COORD_TRUST_PROXY` | `false` | Use `X-Forwarded-For` as the client IP. Enable only behind a proxy you control. |
| `COORD_PUSH_SINK` | `memory` | `memory`, `apns` or `fcm`. The `apns` and `fcm` sinks are log-only stubs and report not ready. |
| `COORD_RENDEZVOUS_MAX` | `4000` | Maximum live rendezvous offers (503 `capacity` beyond it). Each +1000 offers costs up to about 15 MiB; see Memory sizing. |
| `COORD_WAKE_POLICY` | `typed` | `typed` or `generic`. `generic` overrides every environment. It can be changed at runtime through the admin API. |
| `RUST_LOG` | `info` | Log filter. |

## Run with Docker

```sh
docker build -t akort-coordination-server apps/coordination-server
docker run --rm -p 8080:8080 \
  --read-only --user 65532:65532 \
  -e COORD_ADMIN_TOKEN="$(openssl rand -hex 32)" \
  -e COORD_PORTAL_ORIGINS=https://portal.example.com \
  akort-coordination-server
```

The image is a multi-stage build (`rust:1.100.1`) onto `gcr.io/distroless/cc-debian12:nonroot`. It runs as uid 65532 and listens on 8080. No secrets are baked in; pass them at runtime.

## Run on Kubernetes

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: akort-coordination
spec:
  replicas: 1
  strategy:
    type: Recreate
  selector:
    matchLabels: { app: akort-coordination }
  template:
    metadata:
      labels: { app: akort-coordination }
    spec:
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: server
          image: registry.example.com/akort-coordination-server:0.1.0
          ports:
            - containerPort: 8080
          env:
            - name: COORD_ADMIN_TOKEN
              valueFrom:
                secretKeyRef: { name: akort-coordination, key: admin-token }
            - name: COORD_PORTAL_ORIGINS
              value: https://portal.example.com
            - name: COORD_TRUST_PROXY
              value: "true"
          securityContext:
            readOnlyRootFilesystem: true
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          livenessProbe:
            httpGet: { path: /healthz, port: 8080 }
          readinessProbe:
            httpGet: { path: /readyz, port: 8080 }
          resources:
            requests: { cpu: 50m, memory: 256Mi }
            limits: { memory: 512Mi }
```

Keep `replicas: 1` (see below) and size memory as described there. Terminate TLS at the ingress and set `COORD_TRUST_PROXY=true` only when the ingress overwrites `X-Forwarded-For`.

## State is in memory only

Nothing is persisted. A restart or reschedule drops all rendezvous offers, tunnel mailboxes, push registrations, wakeup nonces, rate-limit state and stored revocations, and resets the runtime wake policy to `COORD_WAKE_POLICY`. This is deliberate: offers live at most 10 minutes and mailboxes 60 seconds. Clients re-register push tokens and re-post revocations after a restart. Daemons re-enroll their v2 operators on every `welcome` with a new `relay_instance_id`, before fetching revocations, and once more after a 403 on a fetch. Because state is per process and tunnel routes cross environments (any node can message any other), run exactly one replica until a shared store exists. Do not shard by environment.

### Memory sizing

Every store is bounded; the dominant one is the tunnel mailbox for offline destinations. Worst-case budget at the default settings:

| Store | Bound | Budget |
| --- | --- | --- |
| Tunnel queues (in-flight frames included) | 64 frames and 60 s per destination, 8 MiB per destination, 64 MiB total, 4096 destinations (`src/tunnel.rs`) | 64 MiB |
| Tunnel outbound copies | At most one 2 MiB window per socket; charged to the queue budget until ack or teardown | within the 64 MiB queue budget |
| Tunnel ingress | 64 MiB global reassembly budget, 1024 sockets | 64 MiB (+ framework decode buffers, see below) |
| Push registrations and tombstones | 20,000 slots (registrations + retired tombstones), 512-byte tokens, 4,096 unseen-token tombstones, sender pins (`src/push.rs`) | about 16 MiB |
| Revocations, v1 | 100,000 envelopes and 100,000 replay records, 4 KiB request cap (`src/revocation.rs`) | about 127 MiB (measured) |
| Revocations, v2 namespaces | 10,000 namespaces of at most 16 operator keys (22.5 MiB); 8 reserved envelopes and replay records per namespace (80,000, about 108 MiB); a shared pool of 10,000 envelopes and 10,000 replay records above the reservations (about 14 MiB) | about 139 MiB (measured) |
| Rate limiter, sessions, wakeup nonces | 65,536 tracked IPs, 65,536 tracked sessions, 100,000 wakeup nonces | about 25 MiB |
| Rendezvous | `COORD_RENDEZVOUS_MAX` offers of at most 16 KiB; offers expire within 10 minutes | mostly empty in practice |

The sum of the always-resident stores plus the transient outbound copies is about 435 MiB (64 + 64 + 16 + 127 + 139 + 25). A rendezvous store filled at the default `COORD_RENDEZVOUS_MAX=4000` adds about 61 MiB, for an in-memory store subtotal of about 496 MiB under the 512Mi limit; framework and runtime buffers (per-socket decode and outbound buffers, allocator overhead) come on top of that subtotal. `COORD_RENDEZVOUS_MAX` is the knob: each +1000 offers adds up to about 15 MiB, so raising it means raising the memory limit too (10,000 offers needs at least 640Mi). The Kubernetes example above requests 256Mi (typical resident set: far below the worst case, since the stores are rarely all full) and limits at 512Mi. Notes:

- The revocation rows are measured, not estimated, with maximum-size records (64-character ids, 43-character key, 86-character nonce and signature) and every allocation rounded up to glibc's 16-byte chunks. Signers are attacker-chosen, so the worst case is many tiny logs, not full ones. Measured across logs of 1, 2, 3, 5 and 8 records (v1 at 100,000 records; v2 at 80,000 reserved plus 10,000 shared records): one-record logs are the maximum, 127 MiB for v1 and 139 MiB for v2 (full logs cost about 91 MiB and 107 MiB). The case that exposed an earlier undercount is partial expiry: with two records per log, v1 measures 104 MiB full and 63 MiB after one record of each log expires (v2: 117 MiB and 81 MiB). Before the fix the same run measured 121 MiB and 89 MiB for v1 and 130 MiB and 102 MiB for v2, because a log's queues never dropped below four slots. Queues now grow 1, 2, 4, ... and are shrunk to fit whenever a sweep leaves them at most half full, so capacity stays within twice the length (within one slot after a single expiry), and a once-full log does not keep its peak buffers.
- v2 had a shared 100,000-record pool in an earlier revision; the reservation of 8 per namespace makes the worst case 80,000 records on its own, so the shared pool was lowered to 10,000. Raising `NS_RESERVED_ENTRIES` or the shared pool raises the v2 row by about 1.3 KB per record per namespace (reservation) or per record (pool).

- Live tunnel connections are capped at 1024. Known limits tracked for the daemon integration wave: the framework's own per-socket decode buffer (up to 2 MiB) is outside the ingress budget, a stalled dead socket can keep one window in the framework's outbound buffer until the HTTP connection is dropped, and a peer holding unfinished fragmented messages can occupy the ingress budget so other clients get 1013 (no reassembly deadline yet). The push `MemorySink` keeps only the most recent 1024 deliveries; the real sinks keep none.
- When the rate limiter is full, only fully idle entries are evicted and new IPs get 429 until space frees up.
- A rendezvous offer costs up to about 16 KB at maximum size (10,000 full offers measured about 160 MB); the budget above scales that per offer.

### Readiness

`GET /readyz` is 200 only when the push sink reports ready AND every in-memory store responds: its lock can be acquired (retried briefly) and was not poisoned by a panic. Otherwise it is 503 `{"status":"not_ready"}`. `GET /healthz` is liveness only and never checks the stores.

## Development

All commands run inside `apps/coordination-server` with the pinned toolchain:

```sh
export RUSTUP_TOOLCHAIN=1.100.1
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
cargo run   # listens on COORD_BIND, default 0.0.0.0:8080
```

Time-dependent rules (TTLs, lockouts, nonce expiry) read a `Clock` from `AppState`; tests use `testing::harness` with a manual clock and never sleep.
