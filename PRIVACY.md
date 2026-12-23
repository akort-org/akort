# Privacy Policy

Akort is local-first software. Akort collects **no off-device telemetry, analytics, crash reports, or personal user data**.

## Data Handling

- **Local storage only**: Projects, transcripts, orchestration state, credentials, and local usage/ROI ledger records stay strictly on your own device in your local Akort SQLite state directory (`akortd`) and are never transmitted to Akort maintainers.
- **No third-party analytics**: Akort includes no analytics SDKs, ad trackers, or phone-home telemetry endpoints.
- **Network requests**: Akort transmits data over the network only for:
  - **User-configured AI model providers and harnesses** (such as Claude Code, Codex, OpenCode, Antigravity, or custom OpenAI-compatible endpoints) when you run agent turns.
  - **Optional coordination server** (`apps/coordination-server`), only if you explicitly opt in to remote relay/wakeup; payloads relayed through the coordination server are end-to-end encrypted ciphertext.
  - **Signed release update checks**, which query the configured update feed (GitHub Releases by default) for signed release manifests—both on demand and automatically on a background schedule when the updater is configured/enabled.

## Contact

For privacy or security questions, see [SECURITY.md](SECURITY.md) or open an issue at [github.com/akort-org/akort](https://github.com/akort-org/akort).
