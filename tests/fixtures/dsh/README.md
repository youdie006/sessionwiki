# DeepSeek Harness native fixture

`dsh-0.1.2-rc.1-linux/` contains one fresh headless session recorded on Linux with installed `@deepseek-ai/dsh` version `0.1.2-rc.1`. The prompt was “Read sample.txt, replace beta with gamma in that file, and reply Done.” The file initially contained `alpha\nbeta\n`, and after capture contained `alpha\ngamma\n`. The session was recorded in a disposable rootless Podman container, with an isolated project, HOME, and DSH_HOME. Only the profile's `.credentials.yaml` was copied into the disposable DSH_HOME; no live session stores or SessionWiki index were read. No failed tool outcome was captured.

Capture command (credential copy omitted). Set `NODE_RUNTIME` to the installation prefix containing `bin/node`, `bin/dsh`, and the installed DSH package:

```sh
printf 'alpha\nbeta\n' > /tmp/dsh-fixture-check/project/sample.txt
podman run --rm --pull=never --userns=keep-id \
  -v ${NODE_RUNTIME}:/opt/node:ro \
  -v /tmp/dsh-fixture-check:/capture -w /capture/project \
  -e HOME=/capture/home -e DSH_HOME=/capture/dsh \
  -e PATH=/opt/node/bin:/usr/local/bin:/usr/bin:/bin \
  docker.io/library/python:3.12-slim /opt/node/bin/dsh --profile headless \
  'Read sample.txt, replace beta with gamma in that file, and reply Done.'
```

The native generated path was `$DSH_HOME/sessions/--capture-project--/session-<uuid>/session.jsonl.zstd`. Its header has `type: session`, `version: 0`, `createdAt` in milliseconds, `cwd`, and `delegationDepth`; subsequent events have `type`, `seq`, `time`, and `data`, with packed chunk variants using `seq0`/`time0`. The compressed log contained concatenated Zstandard frames; `zstd -dc` decoded all frames. The fixture is stored as `session.jsonl`, the same native JSONL after decompression and sanitization; the installed persistence plugin supports plaintext as well as zstd. No native physical compression or frame layout is represented by this fixture.

Sanitization: UUIDs and tool call IDs consistently replaced with synthetic IDs, timestamps shifted uniformly, strings over 500 characters replaced by `[elided from fixture]` (notably request system instructions and tool descriptions). The container workspace `/capture/project` is already a synthetic non-host path; it is retained, including fragmented streaming chunks. JSON keys, row types, ordering, nesting, tool arguments and results otherwise remain captured. All 50 rows retained. The fixture includes a runtime-context user message sourced from a plugin, distinct from the human prompt.

Useful checks: identify the human message by `data.source.kind=user`, read and edit `tool/call` arguments JSON, match `callId` to the corresponding `tool/result` by `message.source.callId` and `toolCallId`, observe `isError: false`, and assert edit result `meta.diffs` gives `/capture/project/sample.txt` with `alpha\nbeta` → `alpha\ngamma`. The final `assistant/message` text is `Done`. The capture supplies no evidence for ACP outcome statuses.

Scanner: compared all credential string values of at least eight characters against the decompressed sanitized JSONL without printing them (one value checked); checked for host username paths, temporary capture host path, email addresses, and common long `sk-`/`api-` token patterns. All checks found zero matches. This is a targeted scan, not proof against every secret format. Parsed all 50 JSONL records. Temporary credential, container and capture directory removed after verification.
