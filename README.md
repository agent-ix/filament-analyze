# Filament Analyze

[![Discord](https://img.shields.io/badge/Discord-Join%20us-5865F2?logo=discord&logoColor=white)](https://discord.gg/k8DVhuYBR2)
[![Filament](https://img.shields.io/badge/Filament-Specification%20Language-1F6FEB)](https://github.com/agent-ix/filament-spec-language)

Filament Analyze is a Rust library and command-line tool that checks requirement
contracts with an SMT solver.

It reads requirement contracts from
[Contract IR](https://github.com/agent-ix/filament-contract-ir), checks whether
they are consistent and whether one implies another, and returns a typed answer.
A conflict comes with a model naming the clauses and values involved, re-checked
before it is reported. Undecided, timed-out and wrong-solver runs are reported
as their own states.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/hero-dark.svg">
  <img alt="Filament Analyze turns Contract IR clauses into an analysis request, lowers it to an SMT-LIB query over Booleans and linear integers, runs a configured solver (Z3 or cvc5) and classifies the reply. The answer is satisfied, refuted with a verified witness model, unknown, timeout, unsupported or tool-error." src="docs/images/hero-light.svg">
</picture>

> **Status: public prerelease.** The crate is at 0.1.0, its API is not stable
> and it is not published to any registry. Solver execution is Linux-only; on
> other platforms the library builds and reports `unsupported`. Expect breaking
> changes.

## Analysis kinds

An analysis request names its statements by role. The role decides what is
asserted, and the kind of question decides how a solver reply is read. For
consistency, a `sat` reply means satisfied. For the other four, `unsat` means
satisfied and `sat` is a counterexample. Consistency, contradiction and dead
antecedent assert their statements as written; implication negates the
consequent and redundancy negates the candidate.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/kinds-dark.svg">
  <img alt="Each of the five analysis kinds asserts a fixed set of statements and reads the solver's reply in a fixed way. Consistency is satisfied when the solver answers sat. Consistency, contradiction and dead antecedent assert their statements as written, while implication and redundancy assert the consequent or candidate negated. For all but consistency, unsat means satisfied and sat is a counterexample." src="docs/images/kinds-light.svg">
</picture>

| Constructor on `AnalysisRequest` | Question | Witness model on `sat` |
| --- | --- | --- |
| `consistency` | Can the selected clauses all hold together, given the assumptions? | `Shared`: one assignment satisfying them all |
| `contradiction` | Can the left and right groups hold at once? | `Common`: an assignment where both hold |
| `implication` | Do the antecedents force the consequent? | `Counterexample`: antecedents hold, consequent fails |
| `redundancy` | Do the peers already force the candidate? | `Distinguishing`: peers hold, candidate fails |
| `dead_antecedent` | Can the antecedent ever be true? | `Activation`: an assignment that makes it true |

## Supported constructs

Queries are in SMT-LIB 2.6 under profile `filament.smtlib2/v2`, logic `QF_LIA` without
datatypes and `ALL` when the query declares an enum, record or option datatype.
Lowering accepts Boolean literals, value references, `not`, `and`, `or` (both
short-circuit and total forms), implication, and Boolean equality and inequality,
plus linear integer arithmetic: integer literals and references, negation,
addition, subtraction, multiplication by a constant, and the six comparisons, plus
enum literals, enum value references, and enum equality and inequality (membership is a
disjunction of equalities), plus records and options: record literals, field access,
option `none`, `some`, presence and `Unwrap` (only under a presence proof), and equality and
inequality of both. Models of datatype-sorted queries are replayed against the declared enum, record and option types before they are published as verified.
For every datatype-sorted variable the query asserts the declared range of each integer part
through one non-recursive range predicate (define-fun) per typed shape, a datatype sort together
with the integer ranges of its parts (two options over integer payloads of different ranges share
a sort but not a predicate). A record predicate is the conjunction of its integer field ranges and
of the predicates of its record and option fields; an option predicate is `(=> ((_ is some) x)
<payload range or payload predicate>)`. The definitions follow the datatype declarations in
dependency order, ties broken by the predicate symbol. Each variable gets one unnamed assertion of
its predicate, outside the assertion map and report assertions[], following the FR-010 integer
range block, ordered by ascending variable symbol.
Declared integer ranges are asserted as unnamed assertions after the declarations.
Contract packages may also contain finite collection quantifiers (`forall` and `exists`)
over literal Boolean, enum or bounded-integer values. The analyzer expands these domains
before generating the solver query, with a limit of 1,024 elements. Unbounded quantifiers
and unsupported collection forms are refused. See [Analyze a quantified package](docs/how-to-analyze-a-quantified-package.md).
Any other construct is refused when the request is lowered, with a typed error
naming it: non-linear products, integer division and remainder, saturating
arithmetic, rationals, text, enum ordering, records or options that nest text or
collections, other collections, unbounded quantifiers,
pure function calls and local references. (The authoritative list is
`CAPABILITY_CONTRACT` in [`src/smt.rs`](src/smt.rs).)

Lowering is deterministic. The same clauses in a different order produce the
same query bytes and the same digests, and every assertion in the query carries
a name that maps back to the package, requirement, revision and clause it came
from. A sample is in [`tests/golden/boolean-v2.smt2`](tests/golden/boolean-v2.smt2).

## Outcomes

Every analysis ends in one `AnalysisStatus`. Only `satisfied` and `refuted` are answers.

| Status | Meaning |
| --- | --- |
| `satisfied` | The property holds (consistent, or the implication is valid). |
| `refuted` | The property fails; a verified witness model is attached when the solver produced one. |
| `unknown` | The solver answered `unknown`. |
| `timeout` | The wall-clock limit was reached, or the run was cancelled. |
| `unsupported` | The platform cannot run the solver adapter. |
| `tool-error` | Anything else: a missing executable, a failed version probe, malformed or contradictory output, an exceeded input or output limit, a nonzero exit, or a query that does not match the solver record. |

The adapter uses the configured solver path and records its observed version. It runs
with fixed arguments and bounded input, output, model and time limits
(`AdapterLimits`), and records its raw stdout, stderr and exit. A model is
verified by parsing it, checking it assigns exactly the declared symbols, and
replaying every assertion against it; if that fails the answer stays
conclusive, the explanation is marked `Incomplete`, and a differential run does
not count it as an agreement.

## Usage

This example is from the test `model_decode_mapping_and_replay_are_fail_closed`
in [`tests/analysis_semantics.rs`](tests/analysis_semantics.rs). The helpers
`statement` and `execute_response` build a clause from a Contract IR package
and run a stand-in solver script; they live in the same test file.

```rust
let request = AnalysisRequest::consistency(
    vec![],
    vec![statement("mapped-model", value("ready"), &["ready"])],
    vec![],
)
.expect("request");
let query = lower_analysis_request(&request).expect("lower");
let symbol = query.variables()[0].symbol.clone();
let valid = execute_response(&query, &model_response(&query, true));
let conclusion = classify_analysis(&query, &valid);
assert_eq!(conclusion.status(), AnalysisStatus::Satisfied);
assert_eq!(conclusion.explanation(), ExplanationState::Verified);
let model = conclusion.verified_model().expect("verified model");
assert_eq!(model.purpose(), ModelPurpose::Shared);
```

To run a real solver, build a `SolverConfig` from the engine, the executable
path and `AdapterLimits`,
then call `execute_solver(&query, &config, &CancellationToken::default())`.
The same file shows it in `nonconclusive_adapter_states_remain_nonconclusive`:

```rust
let config = SolverConfig::new(
    SolverEngine::Z3,
    &executable,
    AdapterLimits::default(),
)
.expect("config");
let cancelled_record = execute_solver(&query, &config, &cancellation);
let cancelled = classify_analysis(&query, &cancelled_record);
assert_eq!(cancelled.status(), AnalysisStatus::Timeout);
```

## Differential runs

`execute_differential` runs the same query on Z3 and cvc5 and keeps both
records, and compares them.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/differential-dark.svg">
  <img alt="One SMT-LIB query is sent to both Z3 and cvc5 and each reply is classified. The pair is an agreement only when both are conclusive, equal and any witness model is verified; otherwise it is a disagreement, unavailable or inconclusive. The CLI exits 0 or 1 on an agreement and 3 on anything else." src="docs/images/differential-light.svg">
</picture>

| Disposition | When |
| --- | --- |
| `agreement` | Both conclusive, same status, and any witness model verified. |
| `disagreement` | Both conclusive, opposite statuses. |
| `unavailable` | A solver is missing or unsupported on this platform. |
| `inconclusive` | Anything else, such as `unknown`, a timeout, or an unverified model. |

`render_differential_report` writes the run as a canonical-JSON
`filament.differential-report/v2` document (schema in
[`schemas/`](schemas/differential-report-v2.schema.json)). `validate_report_document`
checks its closed shape, canonical bytes, request-to-query binding, and conclusions
against retained solver output. `validate_differential_report` also compares it
with the authoritative query and run, rejecting changed evidence.
`publish_report_new` writes it atomically and does not overwrite an existing file.

## Command line

`run-package` analyzes a contract package ([Differential runs](#differential-runs)),
and `publish-report` validates an existing differential report and publishes a copy
to a new path. `--version` prints the application version:

```
filament-analyze publish-report --input REPORT.json --output NEW_REPORT.json
filament-analyze --version
```

The exit codes of `publish-report`:

| Exit | Meaning |
| --- | --- |
| 0 | Agreement, and the agreed status is `satisfied`. |
| 1 | Agreement, and the agreed status is `refuted`. |
| 2 | Bad usage, or the input is not a valid bounded report. |
| 3 | The report is a disagreement, unavailable or inconclusive. |
| 4 | Publication failed; the destination was not overwritten. |

## Hybrid reachability and synthesis

Two further providers return typed non-conclusions. `reach_hybrid`, in
[`src/hybrid_tool.rs`](src/hybrid_tool.rs), delegates bounded hybrid reachability
to an external PHAVer tool through producer-execute. `synthesize`, in
[`src/hybrid_synthesis.rs`](src/hybrid_synthesis.rs), searches a finite
canonical space and returns a candidate that `validate_candidate` must confirm
independently. Both report `incomplete`, `failed` or `refused` when they cannot succeed. Their shared result vocabulary lives in the small
`filament-analyze-method-contract` crate in [`crates/method-contract`](crates/method-contract),
which has no dependency on the rest of Filament.

## Filament ecosystem

Filament Analyze is a backend. It reads the Contract IR that the language layer
produces and answers questions about it. It depends on
[filament-contract-ir](https://github.com/agent-ix/filament-contract-ir) for the
contract model, and its method-outcome crate is shared with filament-verification, which plans which verification technique to use for each requirement.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/ecosystem-dark.svg">
  <img alt="The Filament repositories. The main chain runs from the standard, filament-specification, to the compiler, filament-spec-language, then filament-contract-ir, filament-contract-codegen and filament-contract-runtime. filament-spec-language also feeds filament-protocol, and filament-contract-ir feeds filament-analyze. filament-observation feeds filament-protocol and filament-mltl. Above the chain, filament-driver runs it, filament-integration tests it and filament-verification plans verification. Below it, shared libraries used throughout: filament-eval, filament-exact, filament-semantic-value, filament-walk, quire-canonical and filament-verification-contracts." src="docs/images/ecosystem-light.svg">
</picture>

## Dependency versions

Before the alpha cut, pin each Agent IX Git dependency to a full commit revision
from `main`. Package-manager pins are also allowed where published. At the cut,
per-crate release tags become the supported form. Existing tags remain and may
lag `main`; check the latest tag before choosing one.

## Building and testing

Everything runs through `make`; see `make help` for the full list.

| Command | What it does |
| --- | --- |
| `make test` | `cargo test`. Most solver tests use stand-in scripts and run on Linux only. |
| `make lint` | Clippy with warnings denied. |
| `make fmt-check` | Verify formatting. |
| `make spec` | Validate the specification and plan with `quire validate`. |
| `make ci` | Every gate: format, lint, test, license and advisory checks, unsafe-comment audit, spec, declared MSRV compatibility on Rust 1.100.0, rustdoc and the coverage floor. |

One test, `official_z3_cvc5_differential_corpus_agrees`, is ignored by default.
Run it with the real binaries by setting `FILAMENT_Z3` and `FILAMENT_CVC5` to their
paths and passing `--ignored`.

The ignored PHAVer tests in `src/hybrid_tool.rs` read `FILAMENT_PHAVER` (the PHAVer
executable), `FILAMENT_PRODUCER_EXECUTE` (the engineering-assurance executable) and
`FILAMENT_PHAVER_LIBRARY_PATH` (the PHAVer runtime library directory, passed to the tool
as `LD_LIBRARY_PATH`). An unset variable fails the test with its name.

The specification that drives the crate is under [`spec/`](spec); start at
[`spec/index.md`](spec/index.md).

## Contributing

Every contribution needs a signed CLA ([`CLA.md`](CLA.md)); the bot on your
first pull request walks you through it. Requirements and acceptance criteria
are updated before implementation, the repository's gates must pass, and a
human maintainer reviews and owns release decisions. Agent-assisted
contributions meet the same bar. See [`CONTRIBUTING.md`](CONTRIBUTING.md).

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
