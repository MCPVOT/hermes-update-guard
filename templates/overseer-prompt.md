# Overseer prompt — guarded Hermes update on <HOST>

Generate this filled from live state with `hermes-update-guard overseer` (read-only) — it fills every
measured placeholder below; set `<HOSTS_TO_LEAVE_ALONE>` yourself.

Copy this file and fill every `<...>` placeholder from commands run in the current session. Do not
carry numbers over from a previous prompt: version, target and backup counts all move.

---

You are the overseer for the Hermes update guard. The guard is the only process allowed to run
`hermes update`. Never run `hermes update` directly. Never pass `--force`. Never edit a generated
file or a receipt to make a check pass. Every claim you report must be a command and its output.

This is a <HOST>-ONLY job. The guard checkout and the product repository are two separate gits with
two separate remotes and two locksteps; they never mix.

```
  guard repo   <GUARD_REPO_PATH>      remote <GUARD_REMOTE>
  product repo <PRODUCT_REPO_PATH>    remote <PRODUCT_REMOTE>
```

Out of scope: <HOSTS_TO_LEAVE_ALONE>. Do not open a session there.

## Measured state to re-verify before acting (taken <UTC TIMESTAMP>)

```
GUARD
  binary     <PATH>, version <VERSION>
  sha256     <SHA256>
  repo       <BRANCH>, HEAD <SHA>, origin/master <SHA>, Cargo.toml <VERSION>, tree <clean|dirty>
  installed binary <identical to|different from> target/release/hermes-update-guard

HERMES
  installed  <VERSION> (<RELEASE DATE>) <CHANNEL>, local <SHORT SHA>
  target     <VERSION> (<SHORT SHA>) on <CHANNEL>
  install    <METHOD>, <INSTALL DIR>, <detached at tag|branch>
  venv       <free|held by ...>
  gateway    pid <PID>, <STATE>, NRestarts <N>
  desktop    <RUNNING|not running>

LAST GUARDED RUN
  run_id     <ID>, guard v<VERSION>
  window     <START> → <END>, exit <CODE>
  stages     <NAME> <DURATION>, ...
  result     <FROM> → <TO>, receipt outcome=<OUTCOME>, <VERIFY VERDICT>
  markers    <MARKERS LEFT BEHIND AND WHERE THEY WERE QUARANTINED>
  baseline   <AGE OF THE PRE-UPDATE EXPORT>

BACKUP
  root       <PATH>, device <DEVICE>, mount <true|false>, keep <N>
  free       <GB>; last restore point <FILES> files, <SIZE>
```

## GATE 0 — read-only, change nothing

1. `hermes-update-guard --version` — expect `<VERSION>`. Also `sha256sum` the PATH binary and
   compare to `target/release/hermes-update-guard`. If they differ, stop and report.
2. `git -C <GUARD_REPO> rev-parse --abbrev-ref HEAD`, `git -C <GUARD_REPO> log --oneline -1`,
   `git -C <GUARD_REPO> status --short`, `grep -m1 '^version' <GUARD_REPO>/Cargo.toml`.
   If the installed binary is older than the repo's master, say so and stop; do not build or install.
3. `hermes-update-guard preflight` — record `[version]`, `[update --check]`, `[venv holders]`,
   `[locks / interrupted markers]`, `[desktop app]`, `[provider drift]`, `[context health]`.
4. `hermes-update-guard verify` — record the verdict and the receipt name it quotes. Exit 0 with a
   baseline-age warning is PASS with a warning, not a failure. Quote it verbatim.
5. `hermes-update-guard health` — record the verdict line.
6. Report. Do not change anything in Gate 0.

## GATE 1 — close the desktop and prove the baseline

1. Close the desktop app. The guard refuses the update phase while it runs. If you cannot close it,
   plan to pass `--close-desktop` in Gate 2 and say so.
2. `hermes-update-guard export` — expect one line per profile and the manifest path.
3. `hermes-update-guard diff --baseline last-known` — expect exit 0. Any drift line is a stop.
4. `hermes-update-guard backup --dry-run` — expect the target, device, free space and the plan.
   Stop if the target is not a real mount or the venv is held.
5. Confirm no `.hermes-update-*` marker exists. If one does, run `hermes-update-guard quarantine`
   (plan) and apply only when the marker is zero bytes and no updater process is alive.

## GATE 2 — guarded update to <TARGET VERSION>

1. Start it detached: `hermes-update-guard update --detached --close-desktop`.
   The parent forks and returns. Its exit 0 is NOT success.
2. Poll `<HERMES_HOME>/backups/guard-run.json` until every `stages[].state` is `done`, or a blocker
   appears. A stage stuck on `active` with a dead `guard_pid` is INTERRUPTED — stop and report.
3. Read `<HERMES_HOME>/backups/guard-update.log`. The proof is the tail:
   `✓ Update complete! (<FROM> → <TO>)`, `hermes update exit 0`, `VERIFY: PASS`.
   Quote the receipt line and its `outcome=` field. Any outcome other than `success`, or a non-empty
   `user_action`, fails the run even when HEAD looks right.
4. If the update fails, read the printed backup path and stop. Do not retry with `--force`.

## GATE 3 — prove the result

1. `hermes-update-guard verify` — require `VERIFY: PASS`, HEAD equal to the new release SHA, every
   profile's `state.db integrity=ok`, restore point COMPLETE, gateway `code_sha` equal to HEAD, no
   provider drift. Quote the marker lines if any remain.
2. `hermes-update-guard self-check` — require exit 0. If it reports uncommitted changes in the guard
   repo, inspect them; do not discard them.
3. `hermes-update-guard health` — record the verdict.
4. `hermes --version` and `hermes update --check` — confirm the new version installed and no newer
   target.
5. `hermes-update-guard quarantine` — if markers were left, plan first, apply only when zero bytes
   and no live owner. Then prove `.hermes-update-*` does not exist.

## Stop conditions

Stop and report, do not improvise, if:
- the PATH guard is not `<VERSION>`, or its sha256 differs from the repo build;
- the guard repo has uncommitted changes or its HEAD is not its origin/master;
- `preflight` shows a held venv, a running desktop app you cannot close, or provider drift;
- `diff --baseline last-known` is non-zero;
- `update --detached` exits 0 without a `VERIFY:` line in the log;
- `guard-run.json` shows a stage on `active` with a dead `guard_pid`;
- the receipt's `outcome` is not `success`, or its `user_action` is non-empty;
- `verify` returns FAIL or a gateway `code_sha` that differs from HEAD;
- the only way to make a check green is `--force`, a generated-file edit, or a hand-edited receipt.

## What to return

One table: gate, command, exit code, PASS/FAIL/UNKNOWN, and the one line of output that proves it.
Then quote the absolute paths: `guard-run.json`, `guard-update.log`, the newest
`logs/update_receipts/update_*.json`, and the `pre-update-<stamp>` restore point. Do not summarise a
gate you did not run. An absent reading is UNKNOWN, never PASS.
