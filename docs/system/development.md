---
title: "Development"
subject: development
keywords: [build, test, rust, validation]
part_of: overview
describes: [Cargo.toml, Makefile, rzn_tools_core, rzn_tools_cli, rzn_tools_mcp]
status: canonical
created: 2026-08-23
last_verified: 2026-08-23 @ working-tree
read_when: "You need to build, test, or change this repository."
skip_when: "You only need to install the command."
---

# Development

Use the project build rules for all development work.

Use a Make target for each Rust build, run, check, test, lint, format, and documentation command.
The Makefile configures `sccache`.

```bash
make build CARGO_ARGS="-p rzn_tools_cli"
make build-release CARGO_ARGS="-p rzn_tools_cli --features server-full"
make run CARGO_ARGS="-p rzn_tools_cli -- list"
make check CARGO_ARGS="--workspace"
make test CARGO_ARGS="--workspace --features server-full"
make fmt
make fmt-check
make clippy CARGO_ARGS="--all-targets --all-features -- -D warnings"
RUSTDOCFLAGS="-D warnings" make doc CARGO_ARGS="--workspace"
```

Run the smallest check that covers your change. Run the complete checks before a release.

## Apple Silicon

CI has no Apple Silicon job. Its macOS tests run on an Intel Mac. CI and the release workflow build
the `aarch64-apple-darwin` CLI there without running it.

**Why.** GitHub often has no Apple Silicon Mac free. On 22 and 23 December 2026, 11 of 18 `macos-26`
jobs got no machine and all 9 `macos-26-intel` jobs did. GitHub calls it
[a capacity problem with no end date](https://github.com/actions/runner-images/issues/15291), and its
`macos-15` label has it too.

**Required before each release.** Run the tests on the Air, on the commit to be released. This is the
only Apple Silicon result. Pushes do not wait for it: they need their ticket's checks, and CI runs in
full on every push.

```bash
make test CARGO_ARGS="--workspace --features server-full --no-fail-fast"
```

- Do not tag a release until it passes. Record it in the release's ticket, as a row in its
  Verification table: the command, the commit it ran on, and how many tests passed and failed. Name it
  when you ask for the release.
- After the release, run the published `aarch64-apple-darwin` binary's `--version` on the Air and
  record it in the same row: no job has run that binary.
- Commits between the tested one and the tag may change only the version, docs and ticket files.
- Do not make the Air a GitHub runner. This repository is public, so a stranger's pull request could
  run code on it.

**Move back when GitHub's capacity recovers.** Check both:

1. The issue above says that it is fixed.
2. Five runs on five different days each get a machine for `Test (macos-26)`:

   ```bash
   gh workflow run ci.yml --ref main -f mac_runner=macos-26
   gh run list --workflow ci.yml --event workflow_dispatch
   ```

Then set the test job in `.github/workflows/ci.yml`, and the `aarch64-apple-darwin` build there and
in `.github/workflows/release.yml`, to `macos-26`, and delete this section's required step.

## When a CI job gets no Mac

The job ends `cancelled` after about 15 to 30 minutes, with no steps, and the run reads as failed. Its
note says "The job was not acquired by Runner of type hosted". Nothing in the commit causes it. Intel
jobs, which CI and releases use, rarely have it.

1. Read the other jobs. A cancelled job does not hide a failure in them.
2. Rerun only the cancelled job. This works for 30 days and can take more than one try.

   ```bash
   gh run view <run-id> --json jobs --jq '.jobs[] | select(.conclusion == "cancelled") | [.databaseId, .name] | @tsv'
   gh run rerun <run-id> --job <job-id>
   ```

3. If it is cancelled again, report the job as not run, and give the Air result as an Air result.

## Source map

| Path | Purpose |
| --- | --- |
| [`rzn_tools_core/src/lib.rs`](../../rzn_tools_core/src/lib.rs) | Connector trait and registry. |
| [`rzn_tools_core/src/connectors/`](../../rzn_tools_core/src/connectors/) | Provider and local-source adapters. |
| [`rzn_tools_core/src/resolver.rs`](../../rzn_tools_core/src/resolver.rs) | URL and ID routing. |
| [`rzn_tools_core/src/ingest.rs`](../../rzn_tools_core/src/ingest.rs) | Normalized records. |
| [`rzn_tools_core/src/display/`](../../rzn_tools_core/src/display/) | Display records and conversion. |
| [`rzn_tools_core/src/federated/`](../../rzn_tools_core/src/federated/) | Multi-source search. |
| [`rzn_tools_cli/src/cli.rs`](../../rzn_tools_cli/src/cli.rs) | CLI grammar. |
| [`rzn_tools_cli/src/commands/`](../../rzn_tools_cli/src/commands/) | CLI behavior. |
| [`rzn_tools_mcp/src/`](../../rzn_tools_mcp/src/) | MCP startup and HTTP transport. |
| [`resources/`](../../resources/) | Installed system assets. |
| [`examples/`](../../examples/) | Quickstarts and examples. |

## Change rules

- Mock remote provider calls in tests.
- Do not use personal data in automated tests.
- Keep connector calls inside the connector module.
- Keep shared behavior in the core library.
- Add a typed CLI command only when it gives useful input checks.
- Use one public name for each connector and tool.
- Update the canonical page when public behavior changes.

## Proof

A focused test proves only its tested path. It does not prove a live provider, an installed package, a release, or user acceptance.

## Documentation

`docs/system/` is the only product documentation corpus. Use short sentences. Use one term for one thing. State side effects and limits.

After a documentation change, run:

```bash
tusker docs map --json
tusker validate --json
```
