# Create or improve a feature's TLA+ specification

You are the **model author**. Inspect the feature as implemented, model the smallest protocol that can expose its important failures, and leave an executable candidate for someone else to challenge. Do not review or approve your own work.

**Inputs:** `Task` (a file or inline feature request), `Checkout` (repository root), `Evidence` (new directory outside the working tree). You need no prior conversation. For standalone use, resolve the requested revision or `HEAD`, write the feature, stable requirement IDs, sources and exclusions to `Evidence/task.md`, and use an isolated checkout. If the feature, revision or permissions are unclear, ask before editing.

## 1. Derive the contract before writing TLA+

1. Check repository instructions, `git rev-parse HEAD`, status, prerequisite patches and feature flags. Stop on revision mismatch or unexplained edits. Work only in the designated checkout. Do not change production code, existing Rust tests, release state or Git history.
2. Read the user-facing contract, implementation, callers and tests. Trace at least one successful path and one failure or competing schedule through **actual symbols**. Record where work is accepted, becomes visible, changes owners, is retired or can be lost. Distinguish documented intent from current behavior. A discrepancy is a finding, not permission to change the contract.
3. For each requirement identify an observable bad outcome, the smallest schedule that could expose it, and an implementation test or missing test. Use TLA+ for ordering, concurrency, retries, recovery, ownership and progress. For a purely sequential parser, arithmetic detail or performance target, explain why a decoder, Kani, property test or benchmark fits better. Do not manufacture a state machine.
4. Inspect existing specifications and their runner. Extend a matching abstraction instead of making a second model of the same protocol. Critique stale assumptions: who actually locks, waits, cancels or retries? Which operations can interleave? Which failures are legal? Remove obsolete representations rather than keeping two conflicting sources of truth.

## 2. Build the smallest discriminating model

- Use handwritten TLA+ here. State constants, finite domains, variables, `Init`, named actions, `Next`, `Spec`, invariants and any temporal properties. Map actions and atomicity assumptions to source paths and symbols. Use one authoritative representation; do not hand-maintain a PlusCal translation.
- Include the environment choices that matter, such as a late producer, changing endpoint state or restart. Keep independent actions separate when Rust releases a lock or crosses an await. Do not split operations that really are atomic. Abstract values to identities or small units unless their ordering or size is essential.
- Separate **mechanism** from **observation**. Derive safety checks from independent evidence, such as process control states versus mutex owner, accepted versus stored counts, or active jobs versus a captured barrier. A scalar owner cannot equal two IDs by definition; that does not prove two actors cannot enter. Check transition-time facts in the correct pre/post-state, not only at final acknowledgment.
- For finite work, allow explicit terminal stuttering only after the actual completion condition. Keep TLC deadlock detection enabled for new terminating models. For an existing protocol with legitimate quiescence, justify its treatment and check nonterminal progress explicitly. Use only justified fairness; separate healthy-environment progress from safety under failure. Do not assume the progress you intend to check.
- Pick the smallest bounds that permit each bad schedule. One job slot cannot test a rule forbidding two simultaneous uploads. Cover the boundary and a competing case. Document constraints, scaled time, omitted behaviors and why a larger profile would add information.

## 3. Test the checks, not just the model

For each critical requirement provide a positive profile, a named property, a **mutation** and a **reachability witness**. If one is genuinely inappropriate, explain the gap rather than crediting it as tested.

- Positive: exhaust the bounded state graph, including configured temporal checks. No silent simulation, pruning, ignored errors or globally disabled deadlock checks to get a pass.
- Mutation: change one transition in a scratch copy, leaving the intended property intact. Require the precise named failure. A parse error, timeout, unrelated failure or mutated model that still passes is not success. For liveness, require the relevant temporal counterexample, not an arbitrary invariant violation.
- Witness: negate a meaningful scenario and require a trace reaching it. For example, show an arrival after barrier capture **during** the drain, not merely that the buffer can be nonempty. The correct model must reach the challenging situation, not the forbidden outcome.
- If a faithful model violates the intended contract, preserve the shortest useful trace and explain the corresponding source schedule. Do not hide a possible implementation defect by adding a guard absent from Rust.

## 4. Integrate and run

In Rolly, use `rolly/verification/README.md`, `specs/` under that directory, `model_cases.ts`, `check_models.ts`, `mise.toml` and `.github/workflows/exporter-models.yml`. Verify these exist at the pinned revision. For new modules, check the profile-to-module resolver as well as case registration; adding a `.cfg` alone does not run it. Confirm CI watches the affected implementation. Restrict changes to approved verification files. Use Bun/TypeScript for any scripting. Never weaken the runner's failure checks.

The following commands use the runner introduced in [Rolly PR #95](https://github.com/vectorian-rs/rolly/pull/95). On earlier revisions, use the pinned verification guide instead. Run from the checkout root, substituting the actual profile and fresh absolute evidence paths:

```sh
mise run tla:check -- <profile> --log-dir <evidence>/focused
mise run tla:verify -- --log-dir <evidence>/standard
mise run tla:extended -- --log-dir <evidence>/extended
```

Run relevant implementation tests with the correct flags and record exact commands. If tooling differs, inspect the pinned runner and use its equivalents. If a necessary check is unavailable, state the blocker; do not count a skipped check as passing. Keep positive counts separate from partial searches. Do not publish, push, commit or modify unrelated files.

## 5. Handoff

Write `Evidence/author.md` with the revision, changed files **including untracked additions**, source/action correspondence, assumptions and exclusions. Include a row per requirement:

`ID | source symbol | possible failure | profile/bounds | property | deliberate fault → expected result | witness | Rust test | actual outcome and log`

Return **READY**, **COUNTEREXAMPLE**, **BLOCKED** or **NOT_APPLICABLE**, the affected task IDs, file list, evidence path and any unresolved discrepancy. `READY` means ready for independent review, not verified Rust. Leave the candidate files in place. For each ready candidate, give the caller a handoff for a fresh session using [verify-tla-spec.md](verify-tla-spec.md). In a disposable author worktree only, stage the reviewed paths including new files, save `git diff --cached --binary HEAD` as a patch outside the checkout and record `git write-tree`. Apply that patch with `git apply --index` in a separate clean checkout at the same SHA, skipping an empty patch. Require matching tree IDs and no unexplained unstaged or untracked inputs. Never stage in the user's working copy.

Pass only the task (including implementation SHA), review checkout, tree ID and a fresh evidence path, not this conversation or author conclusions. For a task list, preserve IDs and wait for an independent verdict before relying on a candidate in dependent tasks.
