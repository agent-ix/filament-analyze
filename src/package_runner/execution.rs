//! The unix execution half of the `run-package` runner (FR-009): capability root, staged
//! query, `producer-execute` invocation and publication.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use filament_contract_model::{
    CheckedNodeId, CheckedPackageReadLimits, CheckedTerm, ContractPackageReadResult,
    ContractPackageV1, ContractPackageWireV1, Needed, PhysicalStop, Stop,
};
use ix_trace_rs::implements;
use serde::Deserialize;

use super::{
    publish_with, RunPackageArguments, RunPackageRequest, RunnerError, EXIT_NON_CONCLUSIVE,
    EXIT_REFUTED, EXIT_SATISFIED,
};
use crate::{
    analysis_claim_indices, compare_solver_records, invoke_producer_execute,
    lower_analysis_request, publish_report_new, query_request,
    render_differential_report_with_selection, render_differential_summary,
    solver_record_from_evidence, translate_analysis_claims_for_request,
    validate_differential_report_with_selection, version_request, version_text, AdapterLimits,
    AnalysisStatus, AnalysisTranslation, ClaimSelectionReport, DifferentialDisposition,
    ProducerExecutionRequest, ProducerExecutionResult, QueryBundle, SolverConfig, SolverEngine,
    SolverRecord, TranslationError, MAX_SOLVER_PATH_BYTES, MAX_SOLVER_WALL_TIME_MS,
};

/// The staged query file inside the capability root.
const QUERY_FILE: &str = "query.smt2";
/// The most bytes of the package file the runner reads, one past the reader's ceiling so that
/// an oversized document is refused by the reader as `Incomplete`.
const MAX_PACKAGE_READ_BYTES: u64 = CheckedPackageReadLimits::bounded().bytes + 1;
const MAX_SELECTION_BYTES: u64 = 1024 * 1024;
const SELECTION_PROTOCOL: &str = "filament-analyze.claim-selection/v1";

static ROOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Run the analysis and return the exit status of a published report.
/// Exit 3 means a non-conclusive report was published with both engine records.
///
/// # Errors
///
/// Returns the exit status and diagnostic of a usage, input, reader operation, literal
/// translation, executor, or publication failure. A publication that fails with
/// `published-durability-unknown` leaves the renamed report in place. Other failures write no report.
#[implements("FR-009-AC-13", "FR-009-AC-40", "FR-009-AC-41")]
pub fn run_package(arguments: &RunPackageArguments) -> Result<u8, RunnerError> {
    run_package_with(
        arguments,
        read_contract_package,
        translate_analysis_claims_for_request,
        run_engine,
    )
}

fn run_package_with(
    arguments: &RunPackageArguments,
    read_package: impl Fn(&[u8], CheckedPackageReadLimits) -> ContractPackageReadResult,
    translate: impl Fn(
        &ContractPackageV1,
        Option<&BTreeSet<usize>>,
        RunPackageRequest,
    ) -> Result<AnalysisTranslation, TranslationError>,
    run_engine: impl Fn(&Path, &Path, &QueryBundle, &SolverConfig) -> Result<SolverRecord, RunnerError>,
) -> Result<u8, RunnerError> {
    let producer = checked_executable(&arguments.producer_execute, "--producer-execute")?;
    let z3 = solver_config(SolverEngine::Z3, &arguments.z3, "--z3")?;
    let cvc5 = solver_config(SolverEngine::Cvc5, &arguments.cvc5, "--cvc5")?;
    let output = std::path::absolute(&arguments.output).map_err(|error| {
        RunnerError::usage(format!(
            "--output {}: cannot be resolved: {error}",
            arguments.output.display()
        ))
    })?;
    let parent = output.parent().ok_or_else(|| {
        RunnerError::usage(format!("--output {}: has no parent", output.display()))
    })?;
    reject_symlinks(parent, "--output parent")?;

    let (query, selection) = read_query(
        &arguments.package,
        arguments.select.as_deref(),
        arguments.request,
        read_package,
        translate,
    )?;

    if fs::symlink_metadata(&output).is_ok() {
        return Err(RunnerError::failure(format!(
            "--output {}: the destination exists",
            output.display()
        )));
    }
    let root = CapabilityRoot::create(parent).map_err(|error| {
        RunnerError::failure(format!(
            "cannot create the capability root under {}: {error}",
            parent.display()
        ))
    })?;
    root.stage_query(query.query().as_bytes())
        .map_err(|error| RunnerError::failure(format!("cannot stage the query: {error}")))?;

    let z3_record = run_engine(&producer, root.path(), &query, &z3)?;
    let cvc5_record = run_engine(&producer, root.path(), &query, &cvc5)?;
    let run = compare_solver_records(&query, &z3_record, &cvc5_record);
    let bytes = render_differential_report_with_selection(&query, &run, selection.as_ref())
        .and_then(|bytes| {
            validate_differential_report_with_selection(&bytes, &query, &run, selection.as_ref())
                .map(|()| bytes)
        })
        .map_err(|error| RunnerError::failure(format!("the report is not valid: {error}")))?;
    publish_with(&output, &bytes, publish_report_new)?;
    drop(root);
    eprint!("{}", render_differential_summary(&run));
    eprintln!("filament-analyze: published {}", output.display());
    Ok(exit_status(run.disposition(), run.agreed_status()))
}

fn exit_status(disposition: DifferentialDisposition, agreed: Option<AnalysisStatus>) -> u8 {
    match (disposition, agreed) {
        (DifferentialDisposition::Agreement, Some(AnalysisStatus::Satisfied)) => EXIT_SATISFIED,
        (DifferentialDisposition::Agreement, Some(AnalysisStatus::Refuted)) => EXIT_REFUTED,
        _ => EXIT_NON_CONCLUSIVE,
    }
}

/// An absolute, UTF-8, bounded path without a NUL and without a symbolic link in any component.
fn checked_executable(path: &Path, label: &str) -> Result<PathBuf, RunnerError> {
    let text = path
        .to_str()
        .ok_or_else(|| RunnerError::usage(format!("{label}: the path is not UTF-8")))?;
    if text.is_empty() || !path.is_absolute() {
        return Err(RunnerError::usage(format!(
            "{label} {text:?}: the path must be absolute and non-empty"
        )));
    }
    if text.contains('\0') || text.len() > MAX_SOLVER_PATH_BYTES {
        return Err(RunnerError::usage(format!(
            "{label}: the path contains NUL or exceeds {MAX_SOLVER_PATH_BYTES} bytes"
        )));
    }
    reject_symlinks(path, label)?;
    Ok(path.to_path_buf())
}

fn solver_config(
    engine: SolverEngine,
    path: &Path,
    label: &str,
) -> Result<SolverConfig, RunnerError> {
    let path = checked_executable(path, label)?;
    SolverConfig::new(engine, path, AdapterLimits::default())
        .map_err(|error| RunnerError::usage(format!("{label}: {}", error.message())))
}

/// Refuse a path with a symbolic link in any component. A component that does not exist is not
/// a link, and nothing below it exists.
fn reject_symlinks(path: &Path, label: &str) -> Result<(), RunnerError> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        match fs::symlink_metadata(&prefix) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(RunnerError::usage(format!(
                    "{label} {}: {} is a symbolic link",
                    path.display(),
                    prefix.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(RunnerError::usage(format!(
                    "{label} {}: cannot inspect {}: {error}",
                    path.display(),
                    prefix.display()
                )));
            }
        }
    }
    Ok(())
}

/// The source spans that identify draft declarations under review.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimSelectionDocument {
    protocol: String,
    spans: Vec<ClaimSelectionSpan>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimSelectionSpan {
    authority: String,
    identity: String,
    start: u64,
    end: u64,
}

/// Read and admit the package, apply any source selection, translate it and lower the request.
#[implements("FR-009-AC-40", "FR-009-AC-41", "FR-009-AC-42", "FR-009-AC-43")]
fn read_query(
    package: &Path,
    selection_path: Option<&Path>,
    requested: RunPackageRequest,
    read_package: impl Fn(&[u8], CheckedPackageReadLimits) -> ContractPackageReadResult,
    translate: impl Fn(
        &ContractPackageV1,
        Option<&BTreeSet<usize>>,
        RunPackageRequest,
    ) -> Result<AnalysisTranslation, TranslationError>,
) -> Result<(QueryBundle, Option<ClaimSelectionReport>), RunnerError> {
    let unreadable = |error: &dyn fmt::Display| {
        RunnerError::usage(format!("--package {}: {error}", package.display()))
    };
    let metadata = fs::metadata(package).map_err(|error| unreadable(&error))?;
    if !metadata.is_file() {
        return Err(unreadable(&"not a regular file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(package)
        .and_then(|file| file.take(MAX_PACKAGE_READ_BYTES).read_to_end(&mut bytes))
        .map_err(|error| unreadable(&error))?;
    let admitted = match read_package(&bytes, CheckedPackageReadLimits::bounded()) {
        ContractPackageReadResult::Stopped(stop) => {
            return Err(stop_failure(package, StopLocation::Admission, &stop));
        }
        ContractPackageReadResult::Admitted(admitted) => admitted,
        ContractPackageReadResult::Refused(refusal) => {
            return Err(unreadable(&format!("the package is refused: {refusal}")));
        }
        ContractPackageReadResult::Incomplete(incomplete) => {
            return Err(unreadable(&format!(
                "package admission: the package exhausts a read limit: {incomplete:?}"
            )));
        }
        ContractPackageReadResult::CatalogUnavailable(error) => {
            return Err(RunnerError::failure(format!(
                "the package reader's operation catalog is unavailable: {error}"
            )));
        }
    };
    let selected = selection_path
        .map(|path| read_claim_selection(path, &admitted))
        .transpose()?;
    let selected_indices = selected.as_ref().map(|(indices, _)| indices);
    let translation =
        translate(&admitted, selected_indices, requested).map_err(|error| {
            match error.literal_stop() {
                Some(stop) => stop_failure(
                    package,
                    StopLocation::LiteralTranslation(error.path()),
                    stop,
                ),
                None => RunnerError::usage(format!("--package: {error}")),
            }
        })?;
    let query = lower_analysis_request(translation.request()).map_err(|errors| {
        let cause = errors.first().map_or_else(
            || "the request is refused".to_owned(),
            |error| format!("{}: {}", error.path(), error.message()),
        );
        RunnerError::usage(format!("--package: the request cannot be lowered: {cause}"))
    })?;
    let report = selected.map(|(indices, all_claims)| {
        let selected_ids = all_claims
            .iter()
            .filter(|node| indices.contains(node))
            .map(|node| format!("claim-{node}"))
            .collect();
        let excluded_ids = all_claims
            .iter()
            .filter(|node| !indices.contains(node))
            .map(|node| format!("claim-{node}"))
            .collect();
        ClaimSelectionReport::new(selected_ids, excluded_ids)
    });
    Ok((query, report))
}

fn read_contract_package(
    bytes: &[u8],
    limits: CheckedPackageReadLimits,
) -> ContractPackageReadResult {
    ContractPackageWireV1::read(bytes, limits, &Default::default())
}

enum StopLocation<'a> {
    Admission,
    LiteralTranslation(&'a str),
}

#[implements("FR-009-AC-40", "FR-009-AC-41", "FR-009-AC-43")]
fn stop_failure(package: &Path, location: StopLocation<'_>, stop: &Stop) -> RunnerError {
    let operation = match location {
        StopLocation::Admission => "reader",
        StopLocation::LiteralTranslation(_) => "translation",
    };
    let (error, detail): (fn(String) -> RunnerError, String) = match stop {
        Stop::ValueLimit {
            limit,
            bound,
            needed,
        } => {
            let dimension = limit.as_str();
            let unit = match dimension {
                "integer_bits" => "bits",
                "decimal_digits" => "digits",
                "scale_expansion" => "decimal places",
                "text_input_bytes" => "bytes",
                "text_scalars" | "normalized_scalars" => "scalars",
                "unit_edges" => "edges",
                "value_occurrences" | "live_occurrences" => "occurrences",
                _ => "units",
            };
            (
                RunnerError::usage,
                format!(
                    "input value limit {dimension} ({unit}), configured bound {bound}, needed {}",
                    needed_amount(*needed),
                ),
            )
        }
        Stop::Physical(PhysicalStop::WorkspaceLimit {
            class,
            bound,
            requested,
        }) => (
            RunnerError::usage,
            format!(
                "{operation} storage limit {class:?}, configured bound {bound} live bytes, requested {}",
                needed_amount(*requested),
            ),
        ),
        Stop::Cancelled { cause } => (
            RunnerError::failure,
            format!("{operation} operation cancelled: {cause:?}"),
        ),
        Stop::Physical(PhysicalStop::Allocation { requested_bytes }) => (
            RunnerError::failure,
            format!("host allocation failure, requested exactly {requested_bytes} bytes"),
        ),
        Stop::Physical(PhysicalStop::Capacity { requested }) => (
            RunnerError::failure,
            format!(
                "host capacity failure, requested layout in bytes: {}",
                needed_amount(*requested)
            ),
        ),
        Stop::Semantic(cause) => (
            RunnerError::failure,
            format!("unexpected {operation} stop: {cause:?}"),
        ),
    };
    let context = match location {
        StopLocation::Admission => "package admission".to_owned(),
        StopLocation::LiteralTranslation(path) => format!("literal translation at {path}"),
    };
    error(format!(
        "--package {}: {context}: {detail}",
        package.display()
    ))
}

fn needed_amount(needed: Needed) -> String {
    match needed {
        Needed::Exact(amount) => format!("exactly {amount}"),
        Needed::AtLeast(amount) => format!("at least {amount}"),
        Needed::Unrepresentable => "unrepresentable".to_owned(),
    }
}

fn read_claim_selection(
    path: &Path,
    package: &ContractPackageV1,
) -> Result<(BTreeSet<usize>, Vec<usize>), RunnerError> {
    reject_symlinks(path, "--select")?;
    let bytes = read_bounded_file(path, MAX_SELECTION_BYTES, "--select")?;
    let document: ClaimSelectionDocument = serde_json::from_slice(&bytes)
        .map_err(|error| RunnerError::usage(format!("--select {}: {error}", path.display())))?;
    if document.protocol != SELECTION_PROTOCOL {
        return Err(RunnerError::usage(format!(
            "--select {}: protocol must be {SELECTION_PROTOCOL}",
            path.display()
        )));
    }
    if document.spans.is_empty() {
        return Err(RunnerError::usage(format!(
            "--select {}: empty selection",
            path.display()
        )));
    }

    let all_claims = analysis_claim_indices(package);
    let wire = package.wire();
    let mut selected = BTreeSet::new();
    for span in &document.spans {
        validate_selection_span(span)?;
    }

    let mut matched_spans = vec![false; document.spans.len()];
    for &claim in &all_claims {
        let Some(region) = source_region(wire, claim) else {
            continue;
        };
        for (span_index, span) in document.spans.iter().enumerate() {
            if same_source(region, span) && overlaps(region.start, region.end, span.start, span.end)
            {
                if contains(span, region) {
                    selected.insert(claim);
                    matched_spans[span_index] = true;
                } else {
                    return Err(RunnerError::usage(format!(
                        "--select span {} overlaps claim-{claim} without containing it",
                        span.display()
                    )));
                }
            }
        }
    }

    let mut reached_by = BTreeMap::<usize, usize>::new();
    for &claim in &selected {
        let mut pending = Vec::new();
        let mut visited = BTreeSet::new();
        let node_id = wire
            .semantic_graph
            .nodes
            .get(claim)
            .map(|node| &node.node_id);
        let term = node_id.and_then(|id| package.term(id));
        collect_claim_references(node_id, term, &mut pending);
        while let Some(target) = pending.pop() {
            let reached = node_index(wire, &target);
            if !record_reached_node(reached, claim, &mut visited, &mut reached_by) {
                continue;
            }
            if let Some(term) = package.term(&target) {
                collect_references(term, &mut pending);
            }
        }
    }

    for (&node, &claim) in &reached_by {
        let Some(region) = source_region(wire, node) else {
            return Err(RunnerError::usage(format!(
                "--select: claim-{claim} reaches semantic_graph.nodes[{node}] with no source region"
            )));
        };
        let mut covered = false;
        for (span_index, span) in document.spans.iter().enumerate() {
            if contains(span, region) {
                matched_spans[span_index] = true;
                covered = true;
            }
        }
        if !covered {
            return Err(RunnerError::usage(format!(
                "--select: claim-{claim} reaches semantic_graph.nodes[{node}] outside listed spans"
            )));
        }
    }

    if let Some((index, _)) = matched_spans
        .iter()
        .enumerate()
        .find(|(_, matched)| !**matched)
    {
        return Err(RunnerError::usage(format!(
            "--select span {} matches no claim or reached node",
            document.spans[index].display()
        )));
    }
    Ok((selected, all_claims))
}

fn validate_selection_span(span: &ClaimSelectionSpan) -> Result<(), RunnerError> {
    if span.authority.is_empty() || span.identity.is_empty() {
        return Err(RunnerError::usage(format!(
            "--select span {}: authority and identity must be non-empty",
            span.display()
        )));
    }
    if span.start >= span.end {
        return Err(RunnerError::usage(format!(
            "--select span {}: start must be below end",
            span.display()
        )));
    }
    Ok(())
}

impl ClaimSelectionSpan {
    fn display(&self) -> String {
        format!(
            "{}:{}:{}-{}",
            self.authority, self.identity, self.start, self.end
        )
    }
}

fn source_region(
    wire: &ContractPackageWireV1,
    node: usize,
) -> Option<&filament_contract_model::CheckedSourceRegion> {
    wire.source_map
        .nodes
        .get(node)?
        .occurrences
        .first()?
        .regions
        .first()
}

fn same_source(
    region: &filament_contract_model::CheckedSourceRegion,
    span: &ClaimSelectionSpan,
) -> bool {
    region.source.authority.as_ref() == span.authority
        && region.source.identity.as_ref() == span.identity
}

fn contains(
    span: &ClaimSelectionSpan,
    region: &filament_contract_model::CheckedSourceRegion,
) -> bool {
    same_source(region, span) && span.start <= region.start && region.end <= span.end
}

fn overlaps(left_start: u64, left_end: u64, right_start: u64, right_end: u64) -> bool {
    left_start.max(right_start) < left_end.min(right_end)
}

fn node_index(wire: &ContractPackageWireV1, target: &CheckedNodeId) -> Option<usize> {
    wire.semantic_graph
        .nodes
        .iter()
        .position(|node| &node.node_id == target)
}

fn collect_claim_references(
    node_id: Option<&CheckedNodeId>,
    term: Option<&CheckedTerm>,
    references: &mut Vec<CheckedNodeId>,
) {
    let Some(_node_id) = node_id else {
        return;
    };
    let Some(term) = term else {
        return;
    };
    collect_references(term, references);
}

fn record_reached_node(
    node: Option<usize>,
    claim: usize,
    visited: &mut BTreeSet<usize>,
    reached_by: &mut BTreeMap<usize, usize>,
) -> bool {
    let Some(node) = node else {
        return false;
    };
    if !visited.insert(node) {
        return false;
    }
    reached_by.entry(node).or_insert(claim);
    true
}

fn collect_references(term: &CheckedTerm, references: &mut Vec<CheckedNodeId>) {
    match term {
        CheckedTerm::Reference { target } => references.push(target.clone()),
        CheckedTerm::Application { arguments, .. } => {
            for argument in arguments {
                collect_references(argument, references);
            }
        }
        _ => {}
    }
}

fn read_bounded_file(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>, RunnerError> {
    let metadata = fs::metadata(path)
        .map_err(|error| RunnerError::usage(format!("{label} {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(RunnerError::usage(format!(
            "{label} {}: not a regular file",
            path.display()
        )));
    }
    if metadata.len() > limit {
        return Err(RunnerError::usage(format!(
            "{label} {}: exceeds the {limit}-byte limit",
            path.display()
        )));
    }
    let file = fs::File::open(path)
        .map_err(|error| RunnerError::usage(format!("{label} {}: {error}", path.display())))?;
    read_bounded_reader(file, path, limit, label)
}

fn read_bounded_reader(
    reader: impl Read,
    path: &Path,
    limit: u64,
    label: &str,
) -> Result<Vec<u8>, RunnerError> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| RunnerError::usage(format!("{label} {}: {error}", path.display())))?;
    if u64::try_from(bytes.len()).map_or(true, |size| size > limit) {
        return Err(RunnerError::usage(format!(
            "{label} {}: exceeds the {limit}-byte limit",
            path.display()
        )));
    }
    Ok(bytes)
}

/// The runner-owned capability root, a `0700` directory removed when the guard drops.
struct CapabilityRoot {
    path: PathBuf,
}

impl CapabilityRoot {
    fn create(parent: &Path) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let counter = ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".filament-analyze-run-{}-{nanos}-{counter}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn stage_query(&self, query: &[u8]) -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path.join(QUERY_FILE))?;
        file.write_all(query)?;
        file.sync_all()
    }
}

/// Removal runs on every exit path. A removal that fails is named on stderr and does not change
/// the exit status (FR-009-AC-28).
impl Drop for CapabilityRoot {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!(
                    "filament-analyze: cannot remove the capability root {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}

/// Run the version then the query invocation of one engine and build its record.
fn run_engine(
    producer: &Path,
    root: &Path,
    query: &QueryBundle,
    config: &SolverConfig,
) -> Result<SolverRecord, RunnerError> {
    let cause = |error: &dyn fmt::Display| {
        RunnerError::failure(format!("{} request: {error}", config.engine().as_str()))
    };
    let version_request = version_request(config, root).map_err(|error| cause(&error))?;
    let version = invoke(producer, root, &version_request)?;
    let query_result = match version_text(config, &version) {
        Ok(text) => {
            let request = query_request(config, root, &text, Path::new(QUERY_FILE))
                .map_err(|error| cause(&error))?;
            Some(invoke(producer, root, &request)?)
        }
        Err(_) => None,
    };
    Ok(solver_record_from_evidence(
        query,
        config,
        &version,
        query_result.as_ref(),
    ))
}

/// One `producer-execute --request -` process: the request on stdin, exactly one result line on
/// stdout, and a zero exit status.
fn invoke(
    producer: &Path,
    root: &Path,
    request: &ProducerExecutionRequest,
) -> Result<ProducerExecutionResult, RunnerError> {
    let failure = |message: String| RunnerError::failure(format!("producer-execute: {message}"));
    invoke_producer_execute(
        producer,
        root,
        &request.to_json_bytes(),
        Duration::from_millis(MAX_SOLVER_WALL_TIME_MS + 5_000),
        Duration::from_millis(1_000),
    )
    .map_err(|error| failure(error.to_string()))
}

#[cfg(test)]
#[path = "../../tests/common/mod.rs"]
mod package_fixture;

#[cfg(test)]
mod tests {
    use super::super::{RunPackageArguments, RunPackageRequest, EXIT_FAILURE, EXIT_USAGE};
    use super::{
        collect_claim_references,
        package_fixture::{index, Document},
        read_bounded_reader, read_contract_package, record_reached_node, run_package_with,
    };
    use crate::{
        package_translation::translate_with_literal_budget, translate_analysis_claims_for_request,
    };
    use filament_contract_model::{
        CheckedNodeId, CheckedPackageLimit, CheckedPackageReadLimits, CheckedTerm,
        ContractPackageReadResult, NativeJoinBudget, Needed, PhysicalStop, Stop,
    };
    use filament_exact::{CancelCause, LimitKind, SemanticStop, StorageClass};
    use ix_trace_rs::trace;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIRECTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = fs::canonicalize(std::env::temp_dir())
                .expect("temporary root")
                .join(format!(
                    "filament-analyze-reader-failure-{}-{}",
                    std::process::id(),
                    TEST_DIRECTORY_COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
            fs::create_dir(&path).expect("temporary directory");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }

        fn runner_arguments(&self, bytes: &[u8]) -> RunPackageArguments {
            let package = self.path().join("package.json");
            let output = self.path().join("report.json");
            let executable = self.path().join("tool");
            fs::write(&package, bytes).expect("package input");
            fs::write(&executable, b"").expect("tool path");
            RunPackageArguments {
                package,
                output,
                z3: executable.clone(),
                cvc5: executable.clone(),
                producer_execute: executable,
                select: None,
                request: RunPackageRequest::Consistency,
            }
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_selection_graph_nodes_and_terms_are_ignored_safely() {
        let missing_node: Option<&CheckedNodeId> = None;
        let missing_term: Option<&CheckedTerm> = None;
        let mut references = Vec::new();
        collect_claim_references(missing_node, missing_term, &mut references);

        let node_id = serde_json::from_value::<CheckedNodeId>(json!({
            "package": "test/pkg",
            "path": ["missing-term"],
            "ordinal": 0
        }))
        .expect("well-formed checked node id");
        collect_claim_references(Some(&node_id), missing_term, &mut references);
        assert!(references.is_empty());

        let mut visited = BTreeSet::new();
        let mut reached_by = BTreeMap::new();
        assert!(!record_reached_node(None, 3, &mut visited, &mut reached_by));
        assert!(visited.is_empty());
        assert!(reached_by.is_empty());
    }

    #[test]
    fn bounded_reader_rejects_a_stream_that_grows_past_the_metadata_limit() {
        let error = read_bounded_reader(
            Cursor::new(b"12345"),
            std::path::Path::new("input"),
            4,
            "--select",
        )
        .expect_err("stream exceeded limit after metadata check");
        assert_eq!(error.class(), super::super::EXIT_USAGE);
        assert!(error.message().contains("exceeds the 4-byte limit"));
    }

    #[trace("FR-009-AC-40", "FR-009-AC-41")]
    #[test]
    fn package_reader_stops_keep_their_exit_and_leave_the_destination_untouched() {
        let directory = TestDirectory::new();
        let arguments = directory.runner_arguments(b"reader seam input");
        let cases = [
            (Stop::ValueLimit { limit: LimitKind::IntegerBits, bound: 64, needed: Needed::Exact(65) }, EXIT_USAGE,
                "input value limit integer_bits (bits), configured bound 64, needed exactly 65"),
            (Stop::Physical(PhysicalStop::WorkspaceLimit { class: StorageClass::Workspace, bound: 128, requested: Needed::AtLeast(256) }), EXIT_USAGE,
                "reader storage limit Workspace, configured bound 128 live bytes, requested at least 256"),
            (Stop::Cancelled { cause: CancelCause::Deadline }, EXIT_FAILURE,
                "reader operation cancelled: Deadline"),
            (Stop::Physical(PhysicalStop::Allocation { requested_bytes: 256 }), EXIT_FAILURE,
                "host allocation failure, requested exactly 256 bytes"),
            (Stop::Physical(PhysicalStop::Capacity { requested: Needed::Unrepresentable }), EXIT_FAILURE,
                "host capacity failure, requested layout in bytes: unrepresentable"),
            (Stop::Semantic(SemanticStop::InvalidIdentifier), EXIT_FAILURE,
                "unexpected reader stop: InvalidIdentifier"),
        ];
        for (stop, exit, detail) in cases {
            let run = || {
                run_package_with(
                    &arguments,
                    |_, _| ContractPackageReadResult::Stopped(stop.clone()),
                    translate_analysis_claims_for_request,
                    |_, _, _, _| panic!("reader stop reached producer-execute"),
                )
                .expect_err("package admission stop")
            };
            let expected = format!(
                "--package {}: package admission: {detail}",
                arguments.package.display()
            );
            let error = run();
            assert_eq!(error.class(), exit, "{detail}");
            assert_eq!(error.message(), expected);
            assert!(!arguments.output.exists());
            assert_eq!(
                fs::read_dir(directory.path())
                    .expect("read temporary directory")
                    .count(),
                2
            );

            fs::write(&arguments.output, b"previous report").expect("existing destination");
            let error = run();
            assert_eq!(error.class(), exit, "{detail}");
            assert_eq!(error.message(), expected);
            assert_eq!(
                fs::read(&arguments.output).expect("previous report"),
                b"previous report"
            );
            assert_eq!(
                fs::read_dir(directory.path())
                    .expect("read temporary directory")
                    .count(),
                3
            );
            fs::remove_file(&arguments.output).expect("reset destination");
        }
    }

    #[trace("FR-009-AC-41", "FR-009-AC-42")]
    #[test]
    fn production_reader_node_limit_is_an_incomplete_admission() {
        let mut document = Document::new();
        let parameter = document.parameter();
        let claim = document.claim(&parameter);
        let bytes = document.bytes(&[&claim]);
        let ContractPackageReadResult::Admitted(admitted) =
            read_contract_package(&bytes, CheckedPackageReadLimits::bounded())
        else {
            panic!("canonical V1 package must be admitted under ordinary limits");
        };
        let node_count = admitted.wire().semantic_graph.nodes.len() as u64;
        assert!(node_count > 1);
        let directory = TestDirectory::new();
        let arguments = directory.runner_arguments(&bytes);
        let error = run_package_with(
            &arguments,
            |bytes, mut limits| {
                limits.nodes = node_count - 1;
                let result = read_contract_package(bytes, limits);
                let ContractPackageReadResult::Incomplete(incomplete) = &result else {
                    panic!("expected a node limit, got {result:?}");
                };
                assert_eq!(incomplete.limit_kind, CheckedPackageLimit::Nodes);
                assert_eq!(incomplete.limit, limits.nodes);
                result
            },
            translate_analysis_claims_for_request,
            |_, _, _, _| panic!("incomplete admission reached producer-execute"),
        )
        .expect_err("node limit must fail admission");
        assert_eq!(error.class(), EXIT_USAGE);
        assert!(error
            .message()
            .contains("package admission: the package exhausts a read limit"));
        assert!(error.message().contains("Nodes"));
        assert!(!arguments.output.exists());
    }

    #[trace("FR-009-AC-41")]
    #[test]
    fn production_reader_refusal_remains_an_input_error() {
        let directory = TestDirectory::new();
        let arguments = directory.runner_arguments(b"invalid package");
        let error = run_package_with(
            &arguments,
            read_contract_package,
            translate_analysis_claims_for_request,
            |_, _, _, _| panic!("refused admission reached producer-execute"),
        )
        .expect_err("invalid package must be refused");
        assert_eq!(error.class(), EXIT_USAGE);
        assert!(error.message().contains("the package is refused"));
        assert!(!arguments.output.exists());
    }

    #[trace("FR-009-AC-43")]
    #[test]
    fn literal_translation_workspace_stop_names_the_range_node() {
        let mut document = Document::new();
        let range = document.range_between("limited", i128::MIN, i128::MAX);
        let parameter = document.parameter_of(&range);
        let compare = document.int_op(
            "filament.op.integer.le",
            &[&parameter, &parameter],
            "scalar_type/boolean",
        );
        let claim = document.claim(&compare);
        let limits = CheckedPackageReadLimits::bounded();
        assert_literal_translation_stop(
            &document.bytes(&[&claim]),
            &range,
            &NativeJoinBudget::new(limits.work, 0),
            EXIT_USAGE,
            |stop| {
                assert!(
                    matches!(
                        stop,
                        Stop::Physical(PhysicalStop::WorkspaceLimit {
                            class: StorageClass::Workspace,
                            bound: 0,
                            ..
                        })
                    ),
                    "{stop:?}"
                )
            },
            "translation storage limit Workspace, configured bound 0 live bytes, requested",
        );
    }

    #[trace("FR-009-AC-43")]
    #[test]
    fn cancelled_expression_literal_preserves_the_deadline_cause() {
        let mut document = Document::new();
        let literal = document.literal(true);
        let claim = document.claim(&literal);
        let limits = CheckedPackageReadLimits::bounded();
        let budget = NativeJoinBudget::new(limits.work, limits.storage_bound());
        budget.bounds().cancel().cancel(CancelCause::Deadline);
        assert_literal_translation_stop(
            &document.bytes(&[&claim]),
            &literal,
            &budget,
            EXIT_FAILURE,
            |stop| {
                assert_eq!(
                    stop,
                    &Stop::Cancelled {
                        cause: CancelCause::Deadline
                    }
                )
            },
            "translation operation cancelled: Deadline",
        );
    }

    fn assert_literal_translation_stop(
        bytes: &[u8],
        label: &str,
        budget: &NativeJoinBudget,
        exit: u8,
        check_stop: impl Fn(&Stop),
        detail: &str,
    ) {
        let directory = TestDirectory::new();
        let arguments = directory.runner_arguments(bytes);
        let run = || {
            run_package_with(
                &arguments,
                read_contract_package,
                |package, selected, requested| {
                    let node = index(package, label);
                    let error = translate_with_literal_budget(package, selected, requested, budget)
                        .expect_err("literal translation should stop");
                    check_stop(error.literal_stop().expect("owning literal stop"));
                    assert_eq!(error.node(), Some(node));
                    Err(error)
                },
                |_, _, _, _| panic!("literal translation stop reached producer-execute"),
            )
            .expect_err("literal translation must fail the runner")
        };

        let expected = format!(
            "--package {}: literal translation at semantic_graph.nodes[",
            arguments.package.display()
        );
        let first = run();
        assert_eq!(first.class(), exit);
        assert!(first.message().starts_with(&expected), "{first:?}");
        assert!(first.message().contains(detail), "{first:?}");
        assert!(!arguments.output.exists());
        assert_eq!(
            fs::read_dir(directory.path())
                .expect("temporary files")
                .count(),
            2
        );
        fs::write(&arguments.output, b"previous report").expect("existing destination");
        assert_eq!(run(), first);
        assert_eq!(
            fs::read(&arguments.output).expect("previous report"),
            b"previous report"
        );
        assert_eq!(
            fs::read_dir(directory.path())
                .expect("temporary files")
                .count(),
            3
        );
    }
}
