# HTTP/1 diagnostic evidence

Offline review of archived records only. No run was repeated. This is not acceptance, qualification, or authorization.

- **Runner: PASS, 10/10, exit 0.** The recorded run was non-synthetic. Client response integrity passed, including all five deferred HTTP/1 Content-Length GETs. For those five responses, server audit recorded **5 aborted, 0 completed, 0 missing or other**. Aborted was not counted as completed; the audit is not a body-poll trace.
- **Typed bundle reconciliation: PASS, exit 0.** The archived reconciliation recorded exact typed agreement with the runner verdict, matching runner exit and resource limits, and no failures. This applies only to the recovered runner bundle.
- **Outer run: FAIL_OR_INCONCLUSIVE, exit 1 (`CLEANFAIL`).** Scratch was retained at the original run because the cleanup gate did not establish ownership or namespace clearance. Both postchecks exited 1; the independent check exited 0 but reported scratch present and zero live private namespaces. The contemporaneous evidence does not establish which process, if any, caused the cleanup gate to fail. These records do not establish teardown or current host state.
- **Historical failures stand.** The earlier batch remains FAIL under its original criterion: all ten HTTP cases passed, but five audit outcomes mismatched. The first duplex attempt remains failed with unexpected EOF. A subsequent cleanup attempt recorded STOP with no deletion; it did not change the original verdict.
