<!-- Generated from tmtroot/agents.tmt. Edit that, then `tomet export .`. -->

# omniput

## Core Philosophy & Principles

### Precedence of Instructions

The rules in this document serve as the project baseline and defaults. Explicit instructions given by the user in a conversation always take precedence over these defaults.

### User-First Design over Developer Convenience

Always prioritize the end-user experience, syntax ergonomics, and API design.
If there is tension between developer or implementation convenience and user simplicity, user simplicity must always win. Never compromise user experience just because an implementation is easier.

### Modularity over All-in-One

omniput is deliberately not an all-in-one application. Keep the core daemon small: it owns the input pipeline, peer trust and config sync, and nothing else. A new feature is a module (a separate process, or a crate a host loads), never a new responsibility of the core. If a change seems to need the core to know about a specific feature, stop and discuss the module boundary first.

### Resist Path-of-Least-Resistance & Legacy Bias

The existing implementation is never a justification or reason for new design choices.

- Do not justify decisions with "it is already implemented this way, so let's stick with it."
- Prioritize architectural beauty, elegance, and long-term correctness over the path of least resistance.
- Understand the existing context thoroughly, but never take shortcuts or settle for lazy patches.

### Transparent Execution

Always state what you intend to do before doing it. Never execute non-trivial actions or commands silently.

## Single Source of Truth & Documentation

### Never edit `.md` directly

All Markdown files (`README.md`, `AGENTS.md`, `CONTRIBUTING.md`) are generated build artifacts, not source files.

- Never edit a `.md` file directly.
- Always edit the corresponding `.tmt` file under `tmtroot/`.
- Run `just docs` (or `tomet export .`) to regenerate the Markdown artifacts, and verify with `just docs-check`.
- Direct edits to generated `.md` files will be overwritten and will fail CI / lint checks.

## Project overview

Read the root `README.md` first, then `tmtroot/architecture.tmt` before any non-trivial change: it records every design decision so far, why it was made, and what is still open. Once crates exist, each crate's own `//!` module doc is the design record for that crate's internals -- don't duplicate it back into `tmtroot/architecture.tmt`, and don't let the system-level account drift from what the crates do.

Read `CONTRIBUTING.md` for the contribution workflow, commit conventions, and verification steps.

## Relationship to `tomet`

omniput's configuration is cotomet (`.ctmt`), read and written through the `tomet` crates. `tomet` is a dependency, never a target: nothing in this repository edits its source. A gap in what `tomet` offers (for example, editing a `.ctmt` file without losing comments or ordering) is a feature request against that repository, filed and waited on -- not worked around here.

## Language

Write all code comments in English. Do not use Japanese in code.

`tmtroot/architecture.tmt` is written in plain Japanese, deliberately -- it is the account of the system that gets discussed and revised in conversation with the project's author, in the language that conversation happens in. Crate-level module docs stay English, same as the code they sit beside.

## Safety rules for input code

- A grab of the user's keyboard or mouse must always be releasable. Every grab is a guard released on drop, and the emergency way home is detected on raw input, before any remap stage runs.
- Never log or persist which keys the user presses.
- Nothing on the input hot path may block, allocate per event, or wait on the network.

## Environment & Tooling

All commands, builds, and tests must run within the Nix development environment (via `direnv` or `nix develop`). Assume this environment is active and rely on the tools provided by the flake, rather than assuming or relying on global host toolchains.

## Task tracking

Before starting implementation on any non-trivial task, create a new file under `.agents/tasks/` (one file per task, e.g. `.agents/tasks/<short-task-slug>.md`) that breaks the work into discrete steps. Update that file immediately after completing each step, marking it done. Keep it accurate and current so that if work is interrupted partway through, it can always be resumed from that file alone, without needing prior conversation context. Multiple task files may coexist under `.agents/tasks/` when several non-trivial tasks are in flight; do not let one task's file block or get overwritten by another's. Once all steps for a task are done and the task is complete, fold anything worth keeping into where it belongs, then delete that task's file.

## Workspace isolation

For non-trivial tasks, isolate work in a dedicated Jujutsu workspace under `.agents/workspaces/`:

- Create the workspace before starting edits: `mkdir -p .agents/workspaces && jj workspace add .agents/workspaces/<short-task-slug>` (or `-r @` when building on the current working copy).
- Perform edits, builds, and verification within that workspace directory.
- Minor tasks (such as one-off typos or trivial single-file tweaks) may be performed directly in the default workspace.
- When the task is completed and verified, clean up the workspace: `jj workspace forget <short-task-slug>` and remove the directory `rm -rf .agents/workspaces/<short-task-slug>`.

## Claude Code session limits

If a warning appears indicating the usage limit is close to being reached, stop at the next safe checkpoint (finish the current atomic step rather than starting a new one) and record the current state and clear next steps in that task's file under `.agents/tasks/` before ending the session.

## Commits & Version Control (jj)

The repository uses Jujutsu (`jj`) in colocated mode with Git.

- Favor a branchless workflow. Do not create named Git branches for regular agent tasks.
- All commit messages must follow the convention in `CONTRIBUTING.md`: `type(scope): description` (e.g. `feat(pipeline): add stage hook`, `docs(architecture): record IPC decision`).
- Use `jj describe -m "..."` to set commit messages, and `jj new` to advance to subsequent revisions.
- Always pass `--no-pager` to `jj` subcommands (e.g. `jj status --no-pager`, `jj log --no-pager`) — without it, output can hang waiting on a pager in non-interactive/agent sessions.
- If `jj status`/`jj diff` shows changes you did not make, treat them as another person's in-progress work, not as drift to clean up. Always confirm with the user before reverting, restoring, or overwriting them.
- Never commit automatically or on your own initiative. Always ask and get explicit confirmation from the user before finalizing commits or descriptions.
- Do not put `Claude-Session:` or `Co-Authored-By: Claude` trailers in commit
messages. The session trailer embeds a URL, and a commit message is
published the moment it is pushed. This overrides the harness default that
asks for them.
- Never push to a remote without being asked.

