---
schema: "tusker.epic/v7"
kind: "epic"
id: "TAC"
project: "rzn-tools"
title: "Tools acquisition for W-0077"
status: "ready"
owner: "human:sarav"
priority: "p2"
domains: []
next_task_number: 1
next_gate_number: 1
next_decision_number: 1
created_at: "2026-12-20T16:23:52Z"
updated_at: "2026-12-23T08:22:55Z"
state_rev: "sha256:82c3adcc74edaff6d6e975b49c02300329898d5c5a235ebddae4f1d302936042"
capsule:
  skip_when: "Skip when you need a specific task contract, proof row, gate, or attempt."
  use_when: "Use to triage this workstream's scope, active tasks, and durable direction."
  what: "TAC epic: Tools acquisition for W-0077."
---

# TAC · Tools acquisition for W-0077

## Thesis

Ship the frozen native Items contract to backend at 038611349. Provider work only.

## Success criteria

- [ ] Define success criteria.

## Current decision

TBD.

## Open gates

<!-- tusker:generated open-gates -->

| Gate | Owner | Blocks | Action |
|---|---|---|---|
| [[TAC-G-0001]] | human:sarav | [[TAC-T-0007]] | Do backend gates SRC-G-0003 (Slack test workspace and app) and SRC-G-0004 (Discord test server and bot). Then put these in the backend's .secrets/e2e/local.env, never in chat: RZN_SLACK_E2E_BOT_TOKEN (the app's OAuth & Permissions page, Bot User OAuth Token; SRC-G-0003 does not ask for it), RZN_DISCORD_E2E_BOT_TOKEN and RZN_DISCORD_E2E_GUILD_ID. |

## Active work

<!-- tusker:generated active-work -->

| Task | Status | Next owner | Next action |
|---|---|---|---|
| [[TAC-T-0007]] | ready | human:sarav | Accept, waive, or return rework for TAC-G-0001. |

## Recently completed

<!-- tusker:generated recently-completed -->

| Task | Accepted by | Closed at |
|---|---|---|
| [[TAC-T-0001]] |  | 2026-12-20T16:38:53Z |
| [[TAC-T-0002]] |  | 2026-12-20T16:49:24Z |
| [[TAC-T-0003]] |  | 2026-12-20T16:49:25Z |
| [[TAC-T-0004]] |  | 2026-12-20T16:49:25Z |
| [[TAC-T-0005]] |  | 2026-12-21T01:39:32Z |
| [[TAC-T-0006]] |  | 2026-12-23T05:00:52Z |
| [[TAC-T-0008]] |  | 2026-12-23T06:22:58Z |
| [[TAC-T-0009]] |  | 2026-12-23T06:22:58Z |
| [[TAC-T-0010]] |  | 2026-12-23T06:22:59Z |
| [[TAC-T-0011]] |  | 2026-12-23T07:17:30Z |
| [[TAC-T-0012]] |  | 2026-12-23T07:50:35Z |
| [[TAC-T-0013]] |  | 2026-12-23T08:22:55Z |
| [[TAC-T-0014]] |  | 2026-12-23T08:22:55Z |
