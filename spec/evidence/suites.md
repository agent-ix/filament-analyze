---
id: SUR-001
title: Filament Analyze evidence suite registry
type: SuiteRegistry
---

# Filament Analyze evidence suite registry

## Suites

| ID | Name | Command | Tool | Evidence Kind |
|---|---|---|---|---|
| SUITE-004 | Real Z3 and cvc5 solver integration tests | `make real-tool-test` | cargo test with caller-supplied Z3 and cvc5 | Integration |

`make real-tool-test` runs the real-solver tests that ordinary `cargo test`
ignores. Set `FILAMENT_Z3` and `FILAMENT_CVC5` to absolute executable paths.
The other real-solver tests are not ignored and run under `make test`: the
integer, range and domain tests read the same two variables and fail naming the
unset one, and the `run-package` tests find `engineering-assurance`, `z3` and
`cvc5` on `PATH`.
