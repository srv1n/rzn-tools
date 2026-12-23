# rzn-tools — agent bootstrap

Map: `docs/system/INDEX.md`. Search: `tusker docs find <terms>`. Commands and source map:
`docs/system/development.md`.

## Builds
- Every Rust build, check, test, lint, format, doc build and run goes through a Make target
  (`make help`); the Makefile owns `sccache`. Pass crates and features in `CARGO_ARGS`, e.g.
  `make test CARGO_ARGS="-p rzn_tools_core"`.
- Start with the smallest check that covers the change; the full path (`make fmt-check`,
  `make clippy`, `make test`, `make doc`) is for releases and changes across core, CLI and MCP.
- Before each release, run the tests on the Air and record the result: CI has no Apple Silicon job.
  Command and place: `docs/system/development.md`, "Apple Silicon".

## Standing rulings
- **Personal data:** reading real mail, notes, messages, reminders, contacts or other personal data
  through a connector needs Sarav's explicit permission. Without it, build the code and hand him the
  exact test command.
- **Test copies on the Air:** delete the ones you made yourself when you finish, without asking
  (Sarav, 23 Dec 2026). Any other build cache still needs his OK.
- **Docs:** a change to public behaviour updates its page in `docs/system/` (connectors, cli, mcp,
  security).

## Read before you act
| Before | Read |
|---|---|
| Changing the runtime, a connector, the CLI or MCP server | `.agents/skills/rzn-tools/SKILL.md` |
| Changing an agent-facing tool contract | `.claude/skills/tool-design/SKILL.md` |
| Building or publishing the plugin bundle | `.agents/skills/rzn-tools/references/plugin-release.md`: done means published and verified locally, then on cloud |
| Shipping a feature or learning a usage number | update `DOSSIER.md` this session |

<!-- tusker:epic-index:begin -->
## Tusker

Before answering how or why, run `tusker docs find <2-4 keywords>` and read the hit before grepping code.

Use the `tusker` skill for tracked work. Project knowledge lives in `docs/system/`: map `docs/system/INDEX.md`, search `tusker docs find <terms>` (a weak hit prints the docs tree).

- Pick work with `tusker list --next`; read the whole ticket with `tusker show <TASK-ID>`, never through `head` or `tail`: its header counts the rows and checks, and it ends with `end of ticket` or a `+N lines` footer (neither means it was cut; rerun it).
- Run `tusker start <TASK-ID> --by agent:<you>` when you begin (status views show it as running). Implement it yourself and commit, then run `tusker done <TASK-ID> --by agent:<you>`. Run the checks yourself first; `done` reruns nothing, records them as passing at your HEAD, lists every acceptance row with its proof (an UNPROVEN row is not done) and closes the task (or sends it to review when a requirement has no proof). Never launch a daemon or a nested worker.
- Handing a task to a subagent: pass the task ID and have it run `tusker show <TASK-ID>` itself and read all of it; never paraphrase the ticket. A report is not the ticket: compare it with the rows `tusker show` prints before you accept the work.
- A person is needed only for credentials, OAuth or account access, payment, or a destructive external action: add a gate with `tusker new gate --blocks <TASK-ID>` and continue other work.
- Do not read `.tusker/events`, `_generated`, `attempts`, `evidence`, `Attachments`, raw logs, or full task files unless the task requires it.
- Put noisy logs in `.tusker/scratch/<TASK-ID>/`; `tusker gc` reclaims a task's scratch 7 days after it closes.
- Record concise Tusker/product friction with `tusker feedback add`; skip routine progress reports.
<!-- tusker:epic-index:end -->
