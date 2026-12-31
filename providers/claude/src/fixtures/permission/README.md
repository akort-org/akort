# Claude permission frames

Recorded on 2026-12-31 with Claude Code 2.1.358, model `claude-haiku-5-5`. Each line is `{"dir":"in"|"out","frame":{...}}` in the order the driver saw it: `in` went to the CLI's stdin, `out` came from its stdout.

**The model side is scripted, except in `initialize.jsonl`.** The owner's login was at its weekly limit, so the CLI ran with an empty config folder against a loopback stand-in for the Messages API that returned fixed tool calls. The CLI itself produced every `out` frame. Assistant text, tool inputs, `toolu_mock*` and `msg_mock*` ids and usage numbers are not real model output.

| File | Scenario |
|---|---|
| `initialize.jsonl` | `initialize` and its answer, with the real login |
| `default_mode_denied.jsonl` | No permission flags: Write and Bash are denied without an ask |
| `manual_allow.jsonl` | Allow for Write, Bash, a failing Bash and a Read outside the folder; `ls` runs without an ask |
| `manual_deny.jsonl` | Deny for Write and Bash |
| `interrupt_open_ask.jsonl` | `interrupt` sent while an ask is open |
| `mcp_allowed.jsonl` | A tool of an MCP server named in `--allowedTools`: no ask |
| `allow_updated_input_forms.jsonl` | Allow without `updatedInput`, then with `{}` |

All runs used `-p --input-format stream-json --output-format stream-json --verbose --strict-mcp-config --mcp-config <probe> --disallowedTools <list> --session-id <uuid> --no-session-persistence --setting-sources project`. All but `initialize` and `default_mode_denied` added `--permission-mode manual --permission-prompt-tool stdio --allowedTools mcp__probe`; `manual_allow` also `--effort low`.

The `initialize` exchange is left out of the other files. Account data, session ids, UUIDs, the host name, the process id and local paths are replaced; equal UUIDs stay equal within a file.
