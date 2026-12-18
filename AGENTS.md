# AGENTS.md

## Verification: two kinds, do not confuse them

1. **Deterministic checks** — `scripts/check.sh` (boundary check, fmt,
   clippy `-D warnings`, tests). Code either passes or it does not. Run it
   before claiming any change is done; report the exit code.
2. **Runtime verification via feature map** — judgement work that needs
   LLM inference. It cannot be reduced to a deterministic check, and no
   script can certify a map is true. A green check.sh says nothing about
   whether user-facing features actually work when driven.

## Feature map

If this repo has `.agents/skills/verify*/` (SKILL.md + `features/*.md`),
that is the feature map: one short file per user-facing feature saying what
exists, how a user reaches it, how to drive it live, what result to
observe, and the gotchas.

Rules for agents working in this repo:

- Before claiming a feature works, load its feature file, drive it live
  the recorded way (local/dev only, never production), and show the
  observed result. No drive, no Done.
- Only record steps you actually performed and observed in this run as
  `verified`, with `verified_sha` set to the commit you drove. Everything
  else is `unverified: <reason>`. A wrong step is worse than none, because
  the next agent will trust it.
- If a feature has no entry, or its entry is stale (paths changed since
  `verified_sha`), say so plainly instead of improvising from memory.
  Building or refreshing the map is the `feature-map` skill's job; it runs
  only when the owner invokes it by name.
- Periodically, the map is audited by the `maintain-verification-skill`
  pass: source readers per feature, one live session driving every
  feature, outcome clean / changed (one PR of proven corrections) /
  blocked. That pass never edits product code: a behaviour the map
  describes that the app no longer does is doc drift or a product
  regression — report which, do not paper over it.
- Gaps that need code changes to be drivable (no stable selector, human-
  only output, missing test hook) go in the map's Findings, one line each
  with a receipt. Do not fix them silently inside a map update.
- Never write secrets into the map; environment-variable names only.
  Ask before destructive or external actions while driving.

## Trust

Nuance and ambiguity lead to slop. Prefer loaded context over memory,
constraints and lint rules over comments, and code that runs and checks
over markdown that merely asserts. This file is context for agents, not
enforcement: enforcement lives in check.sh, types, tests, and gates that
cannot be skipped. Verification — deterministic, runtime, and where the
stakes justify it, formal — is the most important thing.
