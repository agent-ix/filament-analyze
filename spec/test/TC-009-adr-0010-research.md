---
id: TC-009
title: "Verify ADR-0010 identity measurements"
type: TC
relationships:
  - target: ix://agent-ix/filament-analyze/FR-001
    type: verifies
---
# TC-009: Verify ADR-0010 identity measurements

## Description

Reproduce the shared-variable candidate measurements.

## Test Procedure

Exhaustively compare every pair in the retained 11-reference adversarial fixture under complete IR,
name-only, typed-name, and explicit-binding rules. Inject structurally incompatible binding members.

## Expected Results

Candidate results are respectively `(0, 0, 2)`, `(2, 12, 0)`, `(2, 3, 0)`, and `(2, 0, 0)`.
Incompatible type, kind, observation, or execution-point members reject.
