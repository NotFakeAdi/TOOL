# Phase completion report format

Review item 15. Every phase ends with a report in `docs/phases/NN-<name>.md`
containing all eight sections below. A phase is not complete until its report
exists and its acceptance criteria are demonstrably met.

---

## Rules

1. **Nothing is claimed without evidence.** "Tests pass" means the command was
   run in this environment and its output was seen. Not "should pass".
2. **Unrun checks are listed as unrun**, with the reason. A missing toolchain
   is a valid reason; silence is not.
3. **No production-readiness claim** until the stated acceptance criteria are
   demonstrated. "Working" and "implemented" are not synonyms.
4. **Measurements are measurements.** Latency numbers come from histograms,
   reported as p50/p90/p99/max, never averages, never estimates presented as
   results.
5. **Known limitations are written by me, before you ask.** A limitation
   discovered by you in review is a reporting failure.

---

## Template

```markdown
# Phase NN — <name>

**Status**: complete | incomplete (with reason)
**Date**:
**Commit range**: <sha>..<sha>

## 1. Files changed
| File | Change | Lines |
Summary of what was added, modified, deleted, and why each exists.

## 2. Tests executed
Exact commands run, in this environment:
```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
npm run typecheck && npm run lint && npm test
<phase-specific suites>
```

## 3. Tests passed / failed
| Suite | Passed | Failed | Skipped | Notes |
Every failure named, with whether it blocks the phase.
**Not run**: <list, with reasons>

## 4. Acceptance criteria status
| # | Criterion (verbatim from 13-plan.md) | Status | Evidence |
Status is met / not met / partially met. Evidence is a test name, output
excerpt, or measurement — never a restatement of the criterion.

## 5. Known limitations
What does not work, what is unproven, what was deferred and to where.
Including anything that cannot be verified in this environment.

## 6. Security review
Checked against 12-threat-model.md and the checklist in 13-plan.md §12:
- Key exposure paths (logs, Debug, serialization, bundles)
- Signer boundary integrity and message revalidation
- Crate dependency rule results
- New dependencies added, and why each was trusted
- Input validation on anything crossing a trust boundary
- Secrets handling in config, tests and fixtures

## 7. Performance / latency measurements
Where applicable: p50/p90/p99/max per stage, method of measurement, sample
size, and what the numbers do not cover.
"Not applicable this phase" is a valid entry.

## 8. Next-phase prerequisites
Exactly what must exist before the next phase starts: decisions needed from
you, credentials, infrastructure, and any unresolved blocker from this phase.
```

---

## Correctness checklist

Every report's §6 also answers the checklist in [13-plan.md](13-plan.md) §12:
race conditions, signing, stale blockhash, account locks, failed transactions,
duplicate execution, and PnL accounting.
