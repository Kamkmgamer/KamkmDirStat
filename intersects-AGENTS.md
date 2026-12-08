## Windows (intersects)

This project must work on Windows, and you are on a Mac/Linux machine. Use the `intersects` MCP tools
(or the `intersects` CLI) to check and drive it on a real Windows machine. Don't ask the human to test.

- After changing anything that spawns processes, builds paths, reads env vars, touches npm scripts,
  install steps or file names: run `scan` (instant), then `check_start` (real Windows, a few
  minutes). Fix every finding marked error and run again until it passes.
- Long tools return a `jobId` at once: read the result with `job_status` (`mode: "wait"` waits).
- For UI/UX work on a desktop app: `session_start` (pass its `sessionId` to every session tool),
  `launch`, then loop `ui_snapshot` (read the element tree; a new snapshot expires old refs),
  `ui_act` (click, type, key or scroll by ref), `window` (resize to test layouts), `wait_for`,
  `ui_screenshot`. After code changes use `sync` then `exec` to rebuild. Always end with
  `session_stop`; it writes the replay page for the human.
- Treat `layout_issues`, `proc.orphan`, `mcp.*` and `spawn.*` findings as bugs to fix, not noise.
- Windows runs use the organization's shared monthly GitHub Actions minutes. Start `check_start` or a
  session only when you need to test on Windows, batch fixes before running again, stop sessions as
  soon as you're done, and check `budget` if you're unsure. A GitHub Windows session lives at
  most 8 minutes and closes after 3 idle minutes: plan the steps first, work without pauses, and call
  `session_stop` as soon as a reply has `session_warning`. If a run is refused for the
  budget, tell the human instead of retrying.

### Without an MCP host

From the project folder, use `intersects computers --json` and
`intersects session list --json` before starting a computer. Start with
`intersects session start --session ID --machine NAME --json` (or `--instabox`).
Use `intersects session status --session ID --json`,
`intersects session call METHOD '{"field":"value"}' --session ID --json`,
`intersects session sync --session ID --json`, then
`intersects session stop --session ID --json`. Calls use driver methods such as
`launch`, `tree`, `click`, `type`, `window` and `screenshot`; MCP snapshot refs
belong to their server and cannot be reused here. CLI commands wait for their
result, so there is no MCP job to poll. Never retry uncertain input.

`intersects projects list --json`, `intersects reports --json` and
`intersects setup status --json` show saved projects, reports and prerequisites.
Pause and resume are person controls. An agent waits for the person to resume;
it never runs `session resume` or changes full access to get past a hold.
Send report requires the person's preview and consent in the app each time.
