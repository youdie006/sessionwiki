# GitHub Copilot CLI Fixtures

Redacted synthetic fixtures modeling GitHub Copilot CLI (`@github/copilot`)
session storage under `~/.copilot/session-state/`:

- `18f37928-7b41-4fc2-b157-6e9bfb6eee3e/`: current per-session directory layout
  (`workspace.yaml` + `events.jsonl`), including system/hook boilerplate,
  `transformedContent`, streaming deltas, opaque reasoning blobs, paired tool
  calls and results (deduplicated between `assistant.message.toolRequests` and
  `tool.execution_start`), an error-only tool completion (`error.message`
  without `result`), a failed edit excluded from provenance, a standalone
  `tool.execution_start` file creation, multi-block user/assistant messages, and
  a deliberately malformed JSONL line.
- `9a1b2c3d-4e5f-4a6b-8c7d-0e1f2a3b4c5d.jsonl`: legacy flat JSONL layout without
  `workspace.yaml`, exercising `session.start` context fallback, leading
  `<current_datetime>` stripping, `apply_patch` provenance, and malformed line
  recovery.
