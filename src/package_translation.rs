//! Translation of the `analysis_claim` nodes of a contract package into analysis
//! statements (FR-009, "Translation of an analysis_claim to an analysis statement").
//!
//! A [`ContractPackageV1`] holds a graph of checked terms and names no analysis
//! request. [`translate_analysis_claims`] builds, in memory, one
//! `ContractPackage<TypedExpression>` with one requirement and one clause per
//! analysable clause, and takes one consistency request from it. Nothing is
//! written to disk.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use filament_contract_model::{
    BooleanOperator, BoundedDomainForm, CheckedJson, CheckedLiteralValue, CheckedNodeId,
    CheckedNodeKind, CheckedPackageReadLimits, CheckedSemanticNodeV2, CheckedTerm, ClaimForm,
    Clause, ClauseId, ClauseKind, CollectionType, ComparisonOperator, CompositeTypeForm,
    ContractPackage, ContractPackageV1, DeclarationEnvironment, Diagnostic, EnumDeclaration,
    EnumVariantDeclaration, ExecutionPoint, ExecutionPointName, Expression, ExpressionForm,
    ExpressionKind, IntegerDomain, IntegerType, NumericOperator, OverflowPolicy, PackageId,
    QuantifierDomain, QuantifierKind, RecordDeclaration, RecordFieldDeclaration, Requirement,
    RequirementId, RequirementRef, RequirementRevision, ScalarTypeForm, SchemaVersion,
    SourceDocumentId, SourceIdentity, SourceLocation, SourceRevision, SourceSpan, StateObservation,
    Stop, SymbolName, TypeDeclaration, TypedExpression, ValueDeclaration, ValueDeclarationKind,
    ValueForm, ValueType, MAX_EXPRESSION_NODES,
};

use filament_exact::{Bounds, Cancel, StorageBudget, StorageClass, ValueLimits};
use ix_trace_rs::implements;

use crate::{
    lower_boolean_statements, smt::MAX_EXPRESSION_DEPTH, AnalysisRequest, RunPackageRequest,
    StatementInput,
};
use crate::{AnalysisFormula, CollectionKind, DomainElement, DomainQuantifier};

const SOURCE_DOCUMENT: &str = "contract-package";
const REQUIREMENT_ID: &str = "analysis";
const ANCHOR_NAME: &str = "analysis";

/// The most `Expression` nodes the translation produces across all claims of a package.
const MAX_TOTAL_EXPRESSIONS: u32 = 100_000;

const OP_NOT: &str = "filament.op.boolean.not";
const OP_AND: &str = "filament.op.boolean.and";
const OP_OR: &str = "filament.op.boolean.or";
const OP_IMPLIES: &str = "filament.op.boolean.implies";
const OP_EQ: &str = "filament.op.boolean.eq";
const OP_NE: &str = "filament.op.boolean.ne";
const OP_INT_NEGATE: &str = "filament.op.integer.negate";
const OP_INT_ADD: &str = "filament.op.integer.add";
const OP_INT_SUB: &str = "filament.op.integer.sub";
const OP_INT_MUL: &str = "filament.op.integer.mul";
const OP_INT_EQ: &str = "filament.op.integer.eq";
const OP_INT_NE: &str = "filament.op.integer.ne";
const OP_INT_LT: &str = "filament.op.integer.lt";
const OP_INT_LE: &str = "filament.op.integer.le";
const OP_INT_GT: &str = "filament.op.integer.gt";
const OP_INT_GE: &str = "filament.op.integer.ge";
const OP_INT_DIV: &str = "filament.op.integer.div";
const OP_INT_REM: &str = "filament.op.integer.rem";
const OP_INT_MOD: &str = "filament.op.integer.mod";
const OP_ENUM_EQ: &str = "filament.op.enum.eq";
const OP_ENUM_NE: &str = "filament.op.enum.ne";
const OP_STRUCTURAL_EQ: &str = "filament.op.structural.eq";
const OP_STRUCTURAL_NE: &str = "filament.op.structural.ne";
const OP_RECORD_PROJECT: &str = "filament.op.record.project";
const OP_OPTION_PRESENT: &str = "filament.op.option.present";
const OP_OPTION_VALUE: &str = "filament.op.option.value";
const OP_FORALL: &str = "filament.op.collection.forall";
const OP_EXISTS: &str = "filament.op.collection.exists";

/// Why a package cannot be translated. Each kind is a distinct, stable cause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranslationErrorKind {
    /// `ContractProvenanceV1.source.name` is not a valid package id.
    PackageName,
    /// The package holds no node of kind `claim` with form `analysis_claim`.
    NoAnalysableClause,
    /// An `analysis_claim` body is not a Boolean-typed term.
    NonBooleanClaim,
    /// A term the translation cannot lower: an unsupported or non-linear operation, a
    /// Boolean/integer operand mismatch, or a reference cycle.
    CannotLower,
    /// The translated tree of a clause exceeds the expression node bound.
    ExpressionNodeBound,
    /// The translated trees of all claims together exceed the total expression bound.
    ExpressionTotalBound,
    /// The translated tree of a clause exceeds the expression depth bound.
    ExpressionDepthBound,
    /// A node has no usable source region.
    SourceRegion,
    /// An analysis constructor or validator refused a clause.
    ClauseRejected,
    /// A package, environment, or request constructor refused the whole build.
    Construction,
}

/// A package that cannot be translated, with the node or clause it concerns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslationError {
    kind: TranslationErrorKind,
    node: Option<usize>,
    clause: Option<String>,
    path: String,
    message: String,
    literal_stop: Option<Box<Stop>>,
}

impl TranslationError {
    fn at_node(kind: TranslationErrorKind, node: usize, message: impl Into<String>) -> Self {
        Self {
            kind,
            node: Some(node),
            clause: None,
            path: format!("semantic_graph.nodes[{node}]"),
            message: message.into(),
            literal_stop: None,
        }
    }

    fn at_clause(node: usize, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: TranslationErrorKind::ClauseRejected,
            node: Some(node),
            clause: Some(clause_name(node)),
            path: path.into(),
            message: message.into(),
            literal_stop: None,
        }
    }

    fn general(
        kind: TranslationErrorKind,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            node: None,
            clause: None,
            path: path.into(),
            message: message.into(),
            literal_stop: None,
        }
    }

    fn stopped_literal(node: usize, stop: Stop) -> Self {
        let mut error = cannot_lower(node, format!("literal translation stopped: {stop:?}"));
        error.literal_stop = Some(Box::new(stop));
        error
    }

    /// The stable failure code.
    pub const fn kind(&self) -> TranslationErrorKind {
        self.kind
    }

    /// The zero-based index in `semantic_graph.nodes` the error names, if any.
    pub const fn node(&self) -> Option<usize> {
        self.node
    }

    /// The clause id `claim-N` the error names, if any.
    pub fn clause(&self) -> Option<&str> {
        self.clause.as_deref()
    }

    /// The path of the error: `semantic_graph.nodes[N]` for a node error, the
    /// path of the refusing validator for a clause error.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The human-readable cause.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The owning typed stop, when literal decoding or decimal rendering stopped.
    pub fn literal_stop(&self) -> Option<&Stop> {
        self.literal_stop.as_deref()
    }
}

impl fmt::Display for TranslationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.clause {
            Some(clause) => write!(formatter, "{clause} at {}: {}", self.path, self.message),
            None if self.path.is_empty() => formatter.write_str(&self.message),
            None => write!(formatter, "{}: {}", self.path, self.message),
        }
    }
}

impl std::error::Error for TranslationError {}

/// The bounded value profile and the one live workspace owner that literal
/// decoding and decimal rendering borrow for a translation.
pub(crate) struct LiteralBudget {
    pub(crate) bounds: Bounds,
    pub(crate) storage: StorageBudget,
}

impl LiteralBudget {
    /// The reader's bounded value profile over a workspace of `storage_bound` live bytes.
    #[implements("FR-009-AC-43")]
    pub(crate) fn new(storage_bound: u64) -> Self {
        let limits = CheckedPackageReadLimits::bounded();
        let values = ValueLimits {
            integer_bits: limits.bytes.saturating_mul(4),
            decimal_digits: limits.bytes,
            scale_expansion: limits.bytes,
            text_input_bytes: limits.bytes,
            text_scalars: limits.bytes,
            normalized_scalars: limits.bytes,
            unit_edges: limits.edges,
            value_occurrences: limits.occurrences,
        };
        Self {
            bounds: Bounds::new(values, Cancel::new()),
            storage: StorageBudget::new(StorageClass::Workspace, storage_bound),
        }
    }
}

/// The in-memory result of translating a contract package.
#[derive(Clone, Debug)]
pub struct AnalysisTranslation {
    package: ContractPackage<TypedExpression>,
    environment: DeclarationEnvironment,
    request: AnalysisRequest,
}

impl AnalysisTranslation {
    /// The package of one requirement holding one clause per analysable clause.
    pub fn package(&self) -> &ContractPackage<TypedExpression> {
        &self.package
    }

    /// The declarations of the parameters and the enum and record types the clauses reach.
    pub fn environment(&self) -> &DeclarationEnvironment {
        &self.environment
    }

    /// The request built from the translated claims, without assumptions or bindings.
    pub fn request(&self) -> &AnalysisRequest {
        &self.request
    }

    /// The consistency request, consuming the translation.
    pub fn into_request(self) -> AnalysisRequest {
        self.request
    }
}

fn clause_name(node: usize) -> String {
    format!("claim-{node}")
}

fn diagnostic_error(node: usize, diagnostic: &Diagnostic) -> TranslationError {
    TranslationError::at_clause(node, diagnostic.path.clone(), diagnostic.message.clone())
}

fn construction(diagnostic: &Diagnostic) -> TranslationError {
    TranslationError::general(
        TranslationErrorKind::Construction,
        diagnostic.path.clone(),
        diagnostic.message.clone(),
    )
}

/// Translates every `analysis_claim` of an admitted package into one consistency
/// request.
///
/// The clauses are the claim nodes in graph order, with clause id `claim-N` for
/// node `N`, all under requirement `analysis` revision `1` and the synthetic
/// `Handler` anchor `analysis`. Each clause is lowered once on its own so that a
/// lowering refusal names its `claim-N`. `Expression` nodes are counted in pre-order
/// (an application before its operands), and the operation identity is read with
/// `CheckedApplicationOperation::identity`, because `read()` returns `NotAdmitted` for a
/// package read by `ContractPackageWireV1::read`. The function is pure: the same package
/// yields the same clauses, identities, declarations and spans.
pub fn translate_analysis_claims(
    package: &ContractPackageV1,
) -> Result<AnalysisTranslation, TranslationError> {
    translate_analysis_claims_for_request(package, None, RunPackageRequest::Consistency)
}

/// The node indices of every `analysis_claim`, in semantic graph order.
pub(crate) fn analysis_claim_indices(package: &ContractPackageV1) -> Vec<usize> {
    let wire = package.wire();
    let nodes = wire.semantic_graph.nodes.as_slice();
    let kinds = nodes
        .iter()
        .map(|node| package.node_kind(&node.node_id))
        .collect::<Vec<_>>();
    kinds
        .iter()
        .enumerate()
        .filter(|(_, kind)| matches!(kind, Some(CheckedNodeKind::Claim(ClaimForm::AnalysisClaim))))
        .map(|(index, _)| index)
        .collect()
}

/// Translates package claims and builds the requested analysis.
///
/// When `selected_claims` is present, its node indices identify the draft under review; all
/// remaining claims are the approved set. Consistency analyzes only selected claims. Contradiction
/// compares approved claims on the left with draft claims on the right. Redundancy checks the one
/// selected draft against all remaining claims as peers.
#[implements("FR-034-AC-1")]
#[implements("FR-034-AC-2")]
#[implements("FR-034-AC-3")]
#[implements("FR-034-AC-4")]
#[implements("FR-034-AC-5")]
#[implements("FR-034-AC-6")]
#[implements("FR-034-AC-7")]
#[implements("FR-034-AC-8")]
pub fn translate_analysis_claims_for_request(
    package: &ContractPackageV1,
    selected_claims: Option<&BTreeSet<usize>>,
    requested: RunPackageRequest,
) -> Result<AnalysisTranslation, TranslationError> {
    let literal_budget = LiteralBudget::new(CheckedPackageReadLimits::bounded().storage_bound());
    translate_with_literal_budget(package, selected_claims, requested, &literal_budget)
}

#[implements("FR-009-AC-43", "FR-009-AC-44")]
pub(crate) fn translate_with_literal_budget(
    package: &ContractPackageV1,
    selected_claims: Option<&BTreeSet<usize>>,
    requested: RunPackageRequest,
    literal_budget: &LiteralBudget,
) -> Result<AnalysisTranslation, TranslationError> {
    let claims = analysis_claim_indices(package);
    if claims.is_empty() {
        return Err(TranslationError::general(
            TranslationErrorKind::NoAnalysableClause,
            "semantic_graph.nodes",
            "the package holds no analysis_claim node",
        ));
    }
    let selected = selected_claims
        .cloned()
        .unwrap_or_else(|| claims.iter().copied().collect());
    if selected.iter().any(|node| !claims.contains(node)) {
        return Err(TranslationError::general(
            TranslationErrorKind::Construction,
            "selection",
            "selection names a node that is not an analysis_claim",
        ));
    }
    if requested != RunPackageRequest::Consistency && selected_claims.is_none() {
        return Err(TranslationError::general(
            TranslationErrorKind::Construction,
            "selection",
            "contradiction and redundancy require a selection",
        ));
    }
    let approved_count = claims
        .iter()
        .filter(|node| !selected.contains(node))
        .count();
    let draft_count = selected.len();
    match requested {
        RunPackageRequest::Consistency if draft_count == 0 => {
            return Err(TranslationError::general(
                TranslationErrorKind::Construction,
                "selection",
                "selection does not contain an analysis_claim",
            ));
        }
        RunPackageRequest::Contradiction if approved_count == 0 || draft_count == 0 => {
            return Err(TranslationError::general(
                TranslationErrorKind::Construction,
                "selection",
                "contradiction requires at least one approved claim and one draft claim",
            ));
        }
        RunPackageRequest::Redundancy if approved_count == 0 || draft_count != 1 => {
            return Err(TranslationError::general(
                TranslationErrorKind::Construction,
                "selection",
                "redundancy requires one draft claim and at least one approved claim",
            ));
        }
        _ => {}
    }
    let translated_claims = match requested {
        RunPackageRequest::Consistency => claims
            .iter()
            .copied()
            .filter(|node| selected.contains(node))
            .collect::<Vec<_>>(),
        RunPackageRequest::Contradiction | RunPackageRequest::Redundancy => claims.clone(),
    };

    let wire = package.wire();
    let nodes = wire.semantic_graph.nodes.as_slice();
    let kinds = nodes
        .iter()
        .map(|node| package.node_kind(&node.node_id))
        .collect::<Vec<_>>();
    let name = &*wire.package.source.name;
    let package_id = PackageId::new(name).map_err(|diagnostic| {
        TranslationError::general(
            TranslationErrorKind::PackageName,
            "package.source.name",
            format!("package name {name:?}: {}", diagnostic.message),
        )
    })?;
    let source = SourceIdentity::new(
        SourceDocumentId::new(SOURCE_DOCUMENT).map_err(|diagnostic| construction(&diagnostic))?,
        SourceRevision::new(1).map_err(|diagnostic| construction(&diagnostic))?,
    );
    let spans = SpanSource {
        package,
        identity: &source,
    };

    let mut walker = Walker {
        spans: &spans,
        literal_budget,
        types: BTreeMap::new(),
        declaring: BTreeSet::new(),
        nodes,
        terms: nodes
            .iter()
            .map(|node| package.term(&node.node_id))
            .collect(),
        kinds: &kinds,
        index: nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (&node.node_id, position))
            .collect(),
        in_progress: BTreeSet::new(),
        entered: Vec::new(),
        produced: 0,
        total: 0,
        parameters: BTreeMap::new(),
        saw_parameter: false,
        locals: Vec::new(),
        quantifier_kinds: BTreeMap::new(),
        span: zero_span(&source)?,
    };
    let mut bodies = Vec::with_capacity(translated_claims.len());
    for &claim in &translated_claims {
        let span = spans.node(claim)?;
        bodies.push((claim, span.clone(), walker.claim(claim, span)?));
    }

    let mut declarations = Vec::with_capacity(walker.parameters.len());
    for (&parameter, value_type) in &walker.parameters {
        declarations.push(ValueDeclaration::new(
            parameter_symbol(parameter, parameter)?,
            ValueDeclarationKind::Input,
            value_type.clone(),
            spans.node(parameter)?,
        ));
    }

    let requirement_id = RequirementId::new(REQUIREMENT_ID).map_err(|d| construction(&d))?;
    let revision = RequirementRevision::new(1).map_err(|d| construction(&d))?;
    let owner = RequirementRef::new(package_id.clone(), requirement_id.clone(), revision);
    let types = std::mem::take(&mut walker.types).into_values().collect();
    let quantifier_kinds = std::mem::take(&mut walker.quantifier_kinds);
    let environment = DeclarationEnvironment::new(owner, types, declarations, vec![])
        .map_err(|diagnostics| first_construction(&diagnostics))?;
    let anchor = ExecutionPoint::Handler {
        name: ExecutionPointName::new(ANCHOR_NAME).map_err(|d| construction(&d))?,
    };

    let mut clauses = Vec::with_capacity(bodies.len());
    for (claim, span, expression) in bodies {
        let typed = environment
            .check_expression(&expression, &ValueType::Boolean, &anchor, true)
            .map_err(|diagnostics| first_clause(claim, &diagnostics))?;
        let id = ClauseId::new(clause_name(claim)).map_err(|d| diagnostic_error(claim, &d))?;
        clauses.push(
            Clause::new(id, ClauseKind::Assertion, Some(anchor.clone()), span, typed)
                .map_err(|d| diagnostic_error(claim, &d))?,
        );
    }
    let requirement_span = zero_span(&source)?;
    let requirement = Requirement::<TypedExpression>::new(
        &package_id,
        requirement_id,
        revision,
        requirement_span,
        clauses,
    )
    .map_err(|d| construction(&d))?;
    let contract = ContractPackage::new(package_id, SchemaVersion::V1_1, source, vec![requirement])
        .map_err(|diagnostics| first_construction(&diagnostics))?;

    let requirement = &contract.requirements()[0];
    let mut statements = Vec::with_capacity(translated_claims.len());
    for (&claim, clause) in translated_claims.iter().zip(requirement.clauses()) {
        let mut statement =
            StatementInput::from_clause(&contract, requirement, clause, environment.clone())
                .map_err(|errors| first_lowering(claim, &errors))?;
        if let Some(formula) = package_formula(statement.expression(), &quantifier_kinds) {
            statement = statement
                .with_formula(formula)
                .map_err(|errors| first_lowering(claim, &errors))?;
        }
        lower_boolean_statements(std::slice::from_ref(&statement), &[])
            .map_err(|errors| first_lowering(claim, &errors))?;
        statements.push(statement);
    }
    let request = match requested {
        RunPackageRequest::Consistency => {
            AnalysisRequest::consistency(Vec::new(), statements, Vec::new())
        }
        RunPackageRequest::Contradiction => {
            let mut approved = Vec::with_capacity(approved_count);
            let mut draft = Vec::with_capacity(draft_count);
            for (claim, statement) in translated_claims.into_iter().zip(statements) {
                if selected.contains(&claim) {
                    draft.push(statement);
                } else {
                    approved.push(statement);
                }
            }
            AnalysisRequest::contradiction(Vec::new(), approved, draft, Vec::new())
        }
        RunPackageRequest::Redundancy => {
            let (candidate, peers) = redundancy_candidate(
                translated_claims.into_iter().zip(statements),
                &selected,
                approved_count,
            )?;
            AnalysisRequest::redundancy(Vec::new(), peers, candidate, Vec::new())
        }
    }
    .map_err(|errors| {
        let first = errors.first();
        TranslationError::general(
            TranslationErrorKind::Construction,
            first.map_or("", |error| error.path()),
            first.map_or("the request is refused", |error| error.message()),
        )
    })?;
    Ok(AnalysisTranslation {
        package: contract,
        environment,
        request,
    })
}

fn redundancy_candidate(
    claims: impl IntoIterator<Item = (usize, StatementInput)>,
    selected: &BTreeSet<usize>,
    approved_count: usize,
) -> Result<(StatementInput, Vec<StatementInput>), TranslationError> {
    let mut candidate = None;
    let mut peers = Vec::with_capacity(approved_count);
    for (claim, statement) in claims {
        if selected.contains(&claim) {
            candidate = Some(statement);
        } else {
            peers.push(statement);
        }
    }
    let Some(candidate) = candidate else {
        return Err(TranslationError::general(
            TranslationErrorKind::Construction,
            "selection",
            "redundancy requires one selected draft claim",
        ));
    };
    Ok((candidate, peers))
}

#[cfg(test)]
mod tests {
    use super::{redundancy_candidate, TranslationErrorKind};
    use std::collections::BTreeSet;

    #[test]
    fn redundancy_refuses_when_its_selected_candidate_is_missing() {
        let selected = BTreeSet::from([7]);
        let error = redundancy_candidate([], &selected, 1)
            .expect_err("a missing candidate must not produce a redundancy request");
        assert_eq!(error.kind(), TranslationErrorKind::Construction);
        assert!(error.message().contains("one selected draft claim"));
    }
}

fn first_construction(diagnostics: &[Diagnostic]) -> TranslationError {
    diagnostics.first().map_or_else(
        || {
            TranslationError::general(
                TranslationErrorKind::Construction,
                "",
                "the package is refused",
            )
        },
        construction,
    )
}

fn first_clause(node: usize, diagnostics: &[Diagnostic]) -> TranslationError {
    diagnostics.first().map_or_else(
        || TranslationError::at_clause(node, "", "the clause is refused"),
        |diagnostic| diagnostic_error(node, diagnostic),
    )
}

fn first_lowering(node: usize, errors: &[crate::LoweringError]) -> TranslationError {
    errors.first().map_or_else(
        || TranslationError::at_clause(node, "", "the clause is refused"),
        |error| TranslationError::at_clause(node, error.path(), error.message()),
    )
}

fn zero_span(source: &SourceIdentity) -> Result<SourceSpan, TranslationError> {
    let location = SourceLocation::new(source.clone(), 1, 1, 0).map_err(|d| construction(&d))?;
    SourceSpan::new(location.clone(), location).map_err(|d| construction(&d))
}

fn parameter_symbol(parameter: usize, node: usize) -> Result<SymbolName, TranslationError> {
    SymbolName::new(format!("n{parameter}")).map_err(|diagnostic| {
        TranslationError::at_node(TranslationErrorKind::CannotLower, node, diagnostic.message)
    })
}

/// Spans of graph nodes, built from the first region of their first occurrence.
struct SpanSource<'a> {
    package: &'a ContractPackageV1,
    identity: &'a SourceIdentity,
}

impl SpanSource<'_> {
    /// The first authored source region for a graph node.
    fn region(&self, node: usize) -> Option<&filament_contract_model::CheckedSourceRegion> {
        self.package
            .wire()
            .source_map
            .nodes
            .get(node)?
            .occurrences
            .first()?
            .regions
            .first()
    }

    /// Whether the node has a first source region.
    fn has_region(&self, node: usize) -> bool {
        self.region(node).is_some()
    }

    fn node(&self, node: usize) -> Result<SourceSpan, TranslationError> {
        let region = self
            .package
            .wire()
            .source_map
            .nodes
            .get(node)
            .and_then(|entry| entry.occurrences.first())
            .and_then(|occurrence| occurrence.regions.first())
            .ok_or_else(|| {
                TranslationError::at_node(
                    TranslationErrorKind::SourceRegion,
                    node,
                    "the node has no source region",
                )
            })?;
        let location = |offset| {
            SourceLocation::new(self.identity.clone(), 1, 1, offset).map_err(|diagnostic| {
                TranslationError::at_node(
                    TranslationErrorKind::SourceRegion,
                    node,
                    diagnostic.message,
                )
            })
        };
        SourceSpan::new(location(region.start)?, location(region.end)?).map_err(|diagnostic| {
            TranslationError::at_node(TranslationErrorKind::SourceRegion, node, diagnostic.message)
        })
    }
}

/// The recursive translation of one claim at a time.
struct Walker<'a> {
    spans: &'a SpanSource<'a>,
    literal_budget: &'a LiteralBudget,
    /// The enum and record declarations of the types reached, by type node, in node order.
    types: BTreeMap<usize, TypeDeclaration>,
    /// Record type nodes whose fields are being declared, to refuse a cycle.
    declaring: BTreeSet<usize>,
    nodes: &'a [CheckedSemanticNodeV2<CheckedJson>],
    terms: Vec<Option<&'a CheckedTerm>>,
    kinds: &'a [Option<CheckedNodeKind>],
    index: BTreeMap<&'a CheckedNodeId, usize>,
    /// Nodes whose body is being translated, including the claim itself.
    in_progress: BTreeSet<usize>,
    /// Nodes entered through references by the translation in progress, in order.
    entered: Vec<usize>,
    /// `Expression` nodes produced for the current claim, each inlined copy counted.
    produced: u32,
    /// `Expression` nodes produced for all claims so far, never reset between claims.
    total: u32,
    /// Distinct `value/parameter` nodes reached by any claim, with their declared type.
    parameters: BTreeMap<usize, ValueType>,
    /// Parameters currently bound by package quantifiers, innermost first.
    locals: Vec<(usize, SymbolName)>,
    /// Domain collection metadata that the contract expression's collection type does not retain.
    quantifier_kinds: BTreeMap<SymbolName, (CollectionKind, String)>,
    /// Whether a parameter was produced since the flag was last cleared.
    saw_parameter: bool,
    /// The span every `Expression` of the current claim carries.
    span: SourceSpan,
}

impl<'a> Walker<'a> {
    #[implements("FR-034-AC-7")]
    fn claim(&mut self, claim: usize, span: SourceSpan) -> Result<Expression, TranslationError> {
        self.span = span;
        self.produced = 0;
        self.in_progress.clear();
        self.entered.clear();
        self.locals.clear();
        let Some(body) = self.terms[claim] else {
            return Err(cannot_lower(claim, "the node has no typed body"));
        };
        if !self.is_boolean_term(body) {
            if let CheckedTerm::Reference { target } = body {
                if let Some(node) = self.lookup(target) {
                    if self.kind(node)
                        == Some(CheckedNodeKind::Expression(ExpressionForm::Collection))
                    {
                        return Err(cannot_lower(
                            node,
                            "a collection term is only admitted in a quantifier domain",
                        ));
                    }
                }
            }
            return Err(TranslationError::at_node(
                TranslationErrorKind::NonBooleanClaim,
                claim,
                "the analysis_claim body is not a Boolean-typed term",
            ));
        }
        self.in_progress.insert(claim);
        self.expression(body, claim, 1, Class::Boolean)
    }

    fn lookup(&self, id: &CheckedNodeId) -> Option<usize> {
        self.index.get(id).copied()
    }

    fn kind(&self, node: usize) -> Option<CheckedNodeKind> {
        self.kinds.get(node).copied().flatten()
    }

    fn is_boolean_type(&self, id: &CheckedNodeId) -> bool {
        self.lookup(id).and_then(|node| self.kind(node))
            == Some(CheckedNodeKind::ScalarType(ScalarTypeForm::Boolean))
    }

    /// The type of a term per FR-009: a literal's `type`, the `semantic_type` of
    /// a reference target, an application's `result_type`.
    fn is_boolean_term(&self, term: &CheckedTerm) -> bool {
        match term {
            CheckedTerm::Literal { type_id, .. } => self.is_boolean_type(type_id),
            CheckedTerm::Reference { target } => self
                .lookup(target)
                .is_some_and(|node| self.is_boolean_type(&self.nodes[node].semantic_type)),
            CheckedTerm::Application { result_type, .. } => self.is_boolean_type(result_type),
            _ => false,
        }
    }

    /// The class of the scalar type node `id`, if it is a Boolean or an integer type.
    fn class_of_type(&self, id: &CheckedNodeId) -> Option<Class> {
        match self.lookup(id).and_then(|node| self.kind(node))? {
            CheckedNodeKind::ScalarType(ScalarTypeForm::Boolean) => Some(Class::Boolean),
            CheckedNodeKind::ScalarType(ScalarTypeForm::Integer)
            | CheckedNodeKind::BoundedDomain(BoundedDomainForm::IntegerRange) => {
                Some(Class::Integer)
            }
            CheckedNodeKind::ScalarType(ScalarTypeForm::Enum)
            | CheckedNodeKind::CompositeType(
                CompositeTypeForm::Record | CompositeTypeForm::Option,
            ) => Some(Class::Datatype),
            _ => None,
        }
    }

    /// The integer type of the type node `id`: an `integer_range` keeps its bounds, the bare
    /// integer scalar type takes the 128-bit signed range. The domain is signed and the
    /// overflow policy rejects, because the package carries neither.
    fn integer_type(
        &self,
        id: &CheckedNodeId,
        node: usize,
    ) -> Result<IntegerType, TranslationError> {
        let (minimum, maximum) = match self.lookup(id).and_then(|node| self.kind(node)) {
            Some(CheckedNodeKind::ScalarType(ScalarTypeForm::Integer)) => (i128::MIN, i128::MAX),
            Some(CheckedNodeKind::BoundedDomain(BoundedDomainForm::IntegerRange)) => {
                self.range_bounds(id, node)?
            }
            _ => return Err(cannot_lower(node, "the type is not an integer type")),
        };
        IntegerType::new(
            IntegerDomain::Signed,
            minimum,
            maximum,
            OverflowPolicy::Reject,
        )
        .map_err(|diagnostic| cannot_lower(node, diagnostic.message))
    }

    /// The datatype of the type node `id`: an enum, a record or an option over a supported
    /// payload. The enum and record declarations it needs are recorded for the environment.
    #[implements("FR-034-AC-7")]
    fn datatype(
        &mut self,
        id: &CheckedNodeId,
        node: usize,
        depth: usize,
    ) -> Result<ValueType, TranslationError> {
        let Some(type_node) = self.lookup(id) else {
            return Err(cannot_lower(node, "the type is not a node"));
        };
        if depth > MAX_EXPRESSION_DEPTH {
            return Err(cannot_lower(
                type_node,
                format!("the type nests deeper than {MAX_EXPRESSION_DEPTH}"),
            ));
        }
        match self.kind(type_node) {
            Some(CheckedNodeKind::ScalarType(ScalarTypeForm::Enum)) => self
                .enum_type(type_node)
                .map(|name| ValueType::Enum { name }),
            Some(CheckedNodeKind::CompositeType(CompositeTypeForm::Record)) => self
                .record_type(type_node, depth)
                .map(|name| ValueType::Record { name }),
            Some(CheckedNodeKind::CompositeType(CompositeTypeForm::Option)) => {
                let payload = match self.terms[type_node] {
                    Some(CheckedTerm::Aggregate {
                        members,
                        temporal_profile: None,
                    }) => match members.as_slice() {
                        [CheckedTerm::Reference { target }] => target,
                        _ => return Err(cannot_lower(type_node, "the option has no payload")),
                    },
                    _ => return Err(cannot_lower(type_node, "the option has no payload")),
                };
                Ok(ValueType::option(self.payload(
                    payload,
                    type_node,
                    depth + 1,
                )?))
            }
            _ => Err(cannot_lower(
                type_node,
                "the type is not an enum, a record or an option",
            )),
        }
    }

    /// The type of a record field or option payload: a Boolean, an integer, or a datatype.
    fn payload(
        &mut self,
        id: &CheckedNodeId,
        owner: usize,
        depth: usize,
    ) -> Result<ValueType, TranslationError> {
        let Some(type_node) = self.lookup(id) else {
            return Err(cannot_lower(owner, "the type is not a node"));
        };
        match self.class_of_type(id) {
            Some(Class::Boolean) => Ok(ValueType::Boolean),
            Some(Class::Integer) => Ok(ValueType::integer(self.integer_type(id, type_node)?)),
            Some(Class::Datatype) => self.datatype(id, owner, depth),
            None => Err(cannot_lower(
                type_node,
                "a record field or option payload of this type is not supported",
            )),
        }
    }

    /// The span of a type node, or the span of the claim in translation when the type node has
    /// no source region. A region that builds no valid span is an error.
    fn type_span(&self, type_node: usize) -> Result<SourceSpan, TranslationError> {
        if self.spans.has_region(type_node) {
            self.spans.node(type_node)
        } else {
            Ok(self.span.clone())
        }
    }

    fn quantifier_refusal(&self, node: usize, reason: &str, detail: &str) -> TranslationError {
        let Some(region) = self.spans.region(node) else {
            return TranslationError::at_node(
                TranslationErrorKind::SourceRegion,
                node,
                "the node has no source region",
            );
        };
        cannot_lower(
            node,
            format!(
                "{reason}: {detail} (source {}:{} bytes {}..{})",
                region.source.authority, region.source.identity, region.start, region.end
            ),
        )
    }

    /// The type node a term of an application argument has: the `semantic_type` of a reference
    /// target, the `result_type` of an application, the `type` of a literal.
    fn term_type(&self, term: &'a CheckedTerm) -> Option<&'a CheckedNodeId> {
        let nodes = self.nodes;
        match term {
            CheckedTerm::Reference { target } => Some(&nodes[self.lookup(target)?].semantic_type),
            CheckedTerm::Application { result_type, .. } => Some(result_type),
            CheckedTerm::Literal { type_id, .. } => Some(type_id),
            _ => None,
        }
    }

    /// Refuses an application whose operand is not of the sort its identity takes.
    fn check_sorts(
        &self,
        identity: &str,
        arguments: &'a [CheckedTerm],
        node: usize,
    ) -> Result<(), TranslationError> {
        let Some(accepts) = operand_sort(identity) else {
            return Ok(());
        };
        for argument in arguments {
            let kind = self
                .term_type(argument)
                .and_then(|id| self.lookup(id))
                .and_then(|type_node| self.kind(type_node));
            if !kind.is_some_and(accepts) {
                return Err(cannot_lower(
                    node,
                    format!("operation {identity} does not apply to the type of its operand"),
                ));
            }
        }
        Ok(())
    }

    /// The field named by the `field` member of the `filament.op.record.project` application at
    /// `node`, which must declare the record type of its operand. A package read by
    /// `ContractPackageWireV1::read` carries no admitted operation views, so the member is read
    /// from the wire body.
    fn projected_field(
        &self,
        node: usize,
        operand: &'a CheckedTerm,
    ) -> Result<SymbolName, TranslationError> {
        let body = serde_json::to_value(&self.nodes[node].body)
            .map_err(|error| cannot_lower(node, error.to_string()))?;
        let member = &body["operation"]["member"];
        if member["kind"].as_str() != Some("field") {
            return Err(cannot_lower(node, "the projection member is not a field"));
        }
        let declaration = serde_json::from_value::<CheckedNodeId>(member["declaration"].clone())
            .map_err(|_| cannot_lower(node, "the projection declares no record"))?;
        if self.term_type(operand) != Some(&declaration) {
            return Err(cannot_lower(
                node,
                "the projection declares a record other than the type of its operand",
            ));
        }
        let name = member["name"]
            .as_str()
            .ok_or_else(|| cannot_lower(node, "the projection names no field"))?;
        SymbolName::new(name).map_err(|diagnostic| cannot_lower(node, diagnostic.message))
    }

    fn type_symbol(type_node: usize) -> Result<SymbolName, TranslationError> {
        SymbolName::new(format!("t{type_node}"))
            .map_err(|diagnostic| cannot_lower(type_node, diagnostic.message))
    }

    fn enum_type(&mut self, type_node: usize) -> Result<SymbolName, TranslationError> {
        let name = Self::type_symbol(type_node)?;
        if self.types.contains_key(&type_node) {
            return Ok(name);
        }
        let Some(CheckedTerm::NominalBody(body)) = self.terms[type_node] else {
            return Err(cannot_lower(type_node, "the enum has no declaration body"));
        };
        let Some((_, members)) = body.enum_details() else {
            return Err(cannot_lower(type_node, "the enum has no declaration body"));
        };
        let span = self.type_span(type_node)?;
        let variants = members
            .iter()
            .map(|member| {
                SymbolName::new(&**member)
                    .map(|variant| EnumVariantDeclaration::new(variant, span.clone()))
                    .map_err(|diagnostic| cannot_lower(type_node, diagnostic.message))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let declaration = EnumDeclaration::new(name.clone(), span, variants)
            .map_err(|diagnostics| first_cannot_lower(type_node, &diagnostics))?;
        self.types
            .insert(type_node, TypeDeclaration::Enum { declaration });
        Ok(name)
    }

    fn record_type(
        &mut self,
        type_node: usize,
        depth: usize,
    ) -> Result<SymbolName, TranslationError> {
        let name = Self::type_symbol(type_node)?;
        if self.types.contains_key(&type_node) {
            return Ok(name);
        }
        if !self.declaring.insert(type_node) {
            return Err(cannot_lower(type_node, "the record type contains itself"));
        }
        let result = self.record_fields(type_node, &name, depth);
        self.declaring.remove(&type_node);
        let declaration = result?;
        self.types
            .insert(type_node, TypeDeclaration::Record { declaration });
        Ok(name)
    }

    #[implements("FR-034-AC-7")]
    fn record_fields(
        &mut self,
        type_node: usize,
        name: &SymbolName,
        depth: usize,
    ) -> Result<RecordDeclaration, TranslationError> {
        let Some(CheckedTerm::Aggregate {
            members,
            temporal_profile: None,
        }) = self.terms[type_node]
        else {
            return Err(cannot_lower(type_node, "the record has no field list"));
        };
        let span = self.type_span(type_node)?;
        let mut fields = Vec::with_capacity(members.len());
        for member in members {
            let CheckedTerm::Binding {
                name: field,
                binder: None,
                value,
            } = member
            else {
                return Err(cannot_lower(type_node, "the record field is not a binding"));
            };
            let CheckedTerm::Reference { target } = &**value else {
                return Err(cannot_lower(type_node, "the record field has no type"));
            };
            let field = SymbolName::new(field.as_ref())
                .map_err(|diagnostic| cannot_lower(type_node, diagnostic.message))?;
            let value_type = self.payload(target, type_node, depth + 1)?;
            fields.push(RecordFieldDeclaration::new(field, value_type, span.clone()));
        }
        RecordDeclaration::new(name.clone(), span, fields)
            .map_err(|diagnostics| first_cannot_lower(type_node, &diagnostics))
    }

    #[implements("FR-034-AC-1")]
    fn range_bounds(
        &self,
        id: &CheckedNodeId,
        node: usize,
    ) -> Result<(i128, i128), TranslationError> {
        let bad = || cannot_lower(node, "the integer_range bounds are not 128-bit integers");
        let range_node = self.lookup(id).ok_or_else(bad)?;
        let Some(CheckedTerm::Aggregate {
            members,
            temporal_profile: None,
        }) = self.terms[range_node]
        else {
            return Err(bad());
        };
        let bound = |name: &str| -> Result<i128, TranslationError> {
            for member in members {
                let CheckedTerm::Binding {
                    name: found,
                    binder: None,
                    value,
                } = member
                else {
                    continue;
                };
                if found.as_ref() != name {
                    continue;
                }
                if let Some(literal) = self.read_literal(value, range_node)? {
                    if let Some(integer) = self.signed_integer(literal, range_node)? {
                        return Ok(integer);
                    }
                }
            }
            Err(bad())
        };
        Ok((bound("min")?, bound("max")?))
    }

    fn read_literal<'term>(
        &self,
        term: &'term CheckedTerm,
        node: usize,
    ) -> Result<Option<CheckedLiteralValue<'term>>, TranslationError> {
        term.literal_read(&self.literal_budget.bounds, &self.literal_budget.storage)
            .map(|read| read.map(|read| read.value))
            .map_err(|stop| TranslationError::stopped_literal(node, stop))
    }

    fn signed_integer(
        &self,
        literal: CheckedLiteralValue<'_>,
        node: usize,
    ) -> Result<Option<i128>, TranslationError> {
        let CheckedLiteralValue::Integer(number) = literal else {
            return Ok(None);
        };
        if number.magnitude_bits() > u64::from(i128::BITS) {
            return Ok(None);
        }
        let decimal = number
            .to_decimal_text(&self.literal_budget.bounds, &self.literal_budget.storage)
            .map_err(|stop| TranslationError::stopped_literal(node, stop))?;
        Ok(decimal.as_str().parse().ok())
    }

    /// Translates `term`, a term of the body of `node`, at tree depth `depth`, where a term of
    /// class `want` is required.
    fn expression(
        &mut self,
        term: &'a CheckedTerm,
        node: usize,
        depth: usize,
        want: Class,
    ) -> Result<Expression, TranslationError> {
        let mark = self.entered.len();
        let result = self.follow(term, node, depth, want);
        for entered in self.entered.drain(mark..) {
            self.in_progress.remove(&entered);
        }
        result
    }

    /// Follows reference hops to an expression or literal node in a loop, so that a
    /// long chain of references does not deepen the stack; only operands recurse.
    #[implements("FR-034-AC-3")]
    fn follow(
        &mut self,
        mut term: &'a CheckedTerm,
        mut node: usize,
        depth: usize,
        want: Class,
    ) -> Result<Expression, TranslationError> {
        loop {
            let CheckedTerm::Reference { target } = term else {
                return self.produce(term, node, depth, want);
            };
            let Some(target_node) = self.lookup(target) else {
                return Err(cannot_lower(node, "the reference target is not a node"));
            };
            match self.kind(target_node) {
                Some(
                    CheckedNodeKind::Expression(_)
                    | CheckedNodeKind::Value(ValueForm::Literal | ValueForm::EnumValue),
                ) => {
                    if !self.in_progress.insert(target_node) {
                        return Err(cannot_lower(target_node, "reference cycle"));
                    }
                    self.entered.push(target_node);
                    term = self.terms[target_node]
                        .ok_or_else(|| cannot_lower(target_node, "the node has no typed body"))?;
                    node = target_node;
                }
                Some(CheckedNodeKind::Value(ValueForm::Parameter)) => {
                    if let Some((_, name)) = self
                        .locals
                        .iter()
                        .rev()
                        .find(|(parameter, _)| *parameter == target_node)
                    {
                        let name = name.clone();
                        self.count(node, depth)?;
                        return Ok(self.make(ExpressionKind::LocalReference { name }));
                    }
                    let nodes = self.nodes;
                    let semantic = &nodes[target_node].semantic_type;
                    let value_type = match want {
                        Class::Datatype => self.datatype(semantic, target_node, 1)?,
                        Class::Boolean if self.is_boolean_type(semantic) => ValueType::Boolean,
                        Class::Boolean => {
                            return Err(cannot_lower(target_node, "the parameter is not Boolean"))
                        }
                        Class::Integer
                            if self.lookup(semantic).and_then(|index| self.kind(index))
                                == Some(CheckedNodeKind::BoundedDomain(
                                    BoundedDomainForm::IntegerRange,
                                )) =>
                        {
                            ValueType::integer(self.integer_type(semantic, target_node)?)
                        }
                        Class::Integer => {
                            return Err(cannot_lower(
                                target_node,
                                "the parameter is not an integer_range",
                            ))
                        }
                    };
                    self.count(node, depth)?;
                    self.parameters.insert(target_node, value_type);
                    self.saw_parameter = true;
                    return Ok(self.make(ExpressionKind::ValueReference {
                        name: parameter_symbol(target_node, node)?,
                        observation: StateObservation::Current,
                    }));
                }
                _ => {
                    return Err(cannot_lower(
                        target_node,
                        "the node is neither an expression, a literal nor a parameter",
                    ))
                }
            }
        }
    }

    /// Lowers a literal term. It stays out of line so that its locals are not part
    /// of the stack frame `produce` holds at every level of the expression tree.
    #[inline(never)]
    fn literal(
        &mut self,
        term: &'a CheckedTerm,
        type_id: &CheckedNodeId,
        node: usize,
        depth: usize,
        want: Class,
    ) -> Result<Expression, TranslationError> {
        let kind = match (self.read_literal(term, node)?, want) {
            (Some(CheckedLiteralValue::Boolean(value)), Class::Boolean)
                if self.is_boolean_type(type_id) =>
            {
                ExpressionKind::BooleanLiteral { value }
            }
            (Some(literal @ CheckedLiteralValue::Integer(_)), Class::Integer)
                if self.class_of_type(type_id) == Some(Class::Integer) =>
            {
                let value = self
                    .signed_integer(literal, node)?
                    .ok_or_else(|| cannot_lower(node, "the literal exceeds 128 bits"))?;
                ExpressionKind::IntegerLiteral {
                    value,
                    value_type: self.integer_type(type_id, node)?,
                }
            }
            (Some(CheckedLiteralValue::Enum(variant)), Class::Datatype) => {
                let ValueType::Enum { name } = self.datatype(type_id, node, 1)? else {
                    return Err(cannot_lower(node, "the enum literal is not of an enum"));
                };
                ExpressionKind::EnumLiteral {
                    enumeration: name,
                    variant: SymbolName::new(variant)
                        .map_err(|diagnostic| cannot_lower(node, diagnostic.message))?,
                }
            }
            (Some(CheckedLiteralValue::None), Class::Datatype) => {
                let value_type = self.datatype(type_id, node, 1)?;
                if !matches!(value_type, ValueType::Option { .. }) {
                    return Err(cannot_lower(node, "the none literal is not of an option"));
                }
                ExpressionKind::OptionNone { value_type }
            }
            _ => {
                return Err(cannot_lower(
                    node,
                    format!("the literal is not {} literal", want.name()),
                ))
            }
        };
        self.count(node, depth)?;
        Ok(self.make(kind))
    }

    #[implements("FR-034-AC-1")]
    #[implements("FR-034-AC-2")]
    #[implements("FR-034-AC-7")]
    #[implements("FR-034-AC-8")]
    fn produce(
        &mut self,
        term: &'a CheckedTerm,
        node: usize,
        depth: usize,
        want: Class,
    ) -> Result<Expression, TranslationError> {
        match term {
            CheckedTerm::Literal { type_id, .. } => self.literal(term, type_id, node, depth, want),
            CheckedTerm::Application {
                operation,
                arguments,
                result_type,
                ..
            } => {
                let Some(identity) = operation.identity() else {
                    return Err(cannot_lower(node, "the operation has no catalog identity"));
                };
                if matches!(identity, OP_FORALL | OP_EXISTS) {
                    return self.quantifier(identity, arguments, result_type, node, depth, want);
                }
                let Some(operation_kind) = Operation::from_identity(identity) else {
                    let message = match identity {
                        OP_INT_DIV | OP_INT_REM | OP_INT_MOD => {
                            format!("operation {identity} is not linear integer arithmetic")
                        }
                        _ => format!("operation {identity} is outside the supported subset"),
                    };
                    return Err(cannot_lower(node, message));
                };
                let declared = self.class_of_type(result_type);
                let yields = operation_kind.result().or(declared);
                if yields != Some(want) || declared != Some(want) {
                    return Err(cannot_lower(
                        node,
                        format!(
                            "operation {identity} yields {} where {} is required",
                            yields.map_or("an unsupported type", Class::name),
                            want.name()
                        ),
                    ));
                }
                if arguments.len() != operation_kind.arity() {
                    return Err(cannot_lower(
                        node,
                        format!(
                            "operation {identity} takes {} arguments",
                            operation_kind.arity()
                        ),
                    ));
                }
                self.check_sorts(identity, arguments, node)?;
                let field = if matches!(operation_kind, Operation::Project) {
                    Some(self.projected_field(node, &arguments[0])?)
                } else {
                    None
                };
                self.count(node, depth)?;
                let outer = std::mem::replace(&mut self.saw_parameter, false);
                let mut operands = Vec::with_capacity(arguments.len());
                let mut parametric = 0_usize;
                for argument in arguments {
                    self.saw_parameter = false;
                    operands.push(self.expression(
                        argument,
                        node,
                        depth + 1,
                        operation_kind.operand(),
                    )?);
                    parametric += usize::from(self.saw_parameter);
                }
                self.saw_parameter = outer || parametric > 0;
                if operation_kind.is_product() && parametric > 1 {
                    return Err(cannot_lower(
                        node,
                        "a product of two terms that contain parameters is not linear",
                    ));
                }
                let kind = operation_kind
                    .build(operands, field)
                    .ok_or_else(|| cannot_lower(node, "the operand count is wrong"))?;
                Ok(self.make(kind))
            }
            _ => Err(cannot_lower(node, "the term form cannot be lowered")),
        }
    }

    #[implements("FR-034-AC-1")]
    #[implements("FR-034-AC-2")]
    #[implements("FR-034-AC-6")]
    #[implements("FR-034-AC-7")]
    #[implements("FR-034-AC-8")]
    fn quantifier(
        &mut self,
        identity: &str,
        arguments: &'a [CheckedTerm],
        result_type: &'a CheckedNodeId,
        node: usize,
        depth: usize,
        want: Class,
    ) -> Result<Expression, TranslationError> {
        if want != Class::Boolean || arguments.len() != 2 || !self.is_boolean_type(result_type) {
            return Err(cannot_lower(
                node,
                "the quantifier is not a Boolean binary operation",
            ));
        }
        let (domain_node, domain_arguments, domain_result, domain_identity) = match &arguments[0] {
            CheckedTerm::Reference { target } => {
                let Some(domain_node) = self.lookup(target) else {
                    return Err(cannot_lower(node, "the quantifier domain is not a node"));
                };
                let Some(CheckedTerm::Application {
                    operation,
                    arguments,
                    result_type,
                    ..
                }) = self.terms[domain_node]
                else {
                    return Err(cannot_lower(
                        node,
                        "the quantifier domain is not a collection literal",
                    ));
                };
                let Some(domain_identity) = operation.identity() else {
                    return Err(cannot_lower(node, "the collection has no catalog identity"));
                };
                (
                    domain_node,
                    arguments.as_slice(),
                    result_type,
                    domain_identity,
                )
            }
            CheckedTerm::Application {
                operation,
                arguments,
                result_type,
                ..
            } => {
                let Some(domain_identity) = operation.identity() else {
                    return Err(cannot_lower(node, "the collection has no catalog identity"));
                };
                (node, arguments.as_slice(), result_type, domain_identity)
            }
            _ => {
                return Err(cannot_lower(
                    node,
                    "the quantifier domain is not a collection literal",
                ))
            }
        };
        let collection_form = match domain_identity {
            "filament.op.collection.set" => CompositeTypeForm::Set,
            "filament.op.collection.ordered_set" => CompositeTypeForm::OrderedSet,
            "filament.op.collection.sequence" => CompositeTypeForm::Sequence,
            "filament.op.collection.bag" => CompositeTypeForm::Bag,
            _ => {
                return Err(cannot_lower(
                    node,
                    "the quantifier domain is not an admitted collection",
                ))
            }
        };
        let Some(domain_type_node) = self.lookup(domain_result) else {
            return Err(cannot_lower(node, "the collection type is not a node"));
        };
        let collection_type_id = if self.kind(domain_type_node)
            == Some(CheckedNodeKind::BoundedDomain(
                BoundedDomainForm::CollectionBounds,
            )) {
            &self.nodes[domain_type_node].semantic_type
        } else {
            domain_result
        };
        let Some(collection_type_node) = self.lookup(collection_type_id) else {
            return Err(cannot_lower(node, "the collection type is not a node"));
        };
        if self.kind(collection_type_node) != Some(CheckedNodeKind::CompositeType(collection_form))
        {
            return Err(cannot_lower(
                node,
                "the collection constructor and type disagree",
            ));
        }
        let Some(CheckedTerm::Aggregate {
            members,
            temporal_profile: None,
        }) = self.terms[collection_type_node]
        else {
            return Err(cannot_lower(
                node,
                "the collection type has no element type",
            ));
        };
        let [CheckedTerm::Reference {
            target: element_type_id,
        }] = members.as_slice()
        else {
            return Err(cannot_lower(
                node,
                "the collection type has no single element type",
            ));
        };
        let Some(element_type_node) = self.lookup(element_type_id) else {
            return Err(cannot_lower(
                node,
                "the collection element type is not a node",
            ));
        };
        let element_type_kind = self.kind(element_type_node);
        if !matches!(
            element_type_kind,
            Some(
                CheckedNodeKind::ScalarType(ScalarTypeForm::Boolean | ScalarTypeForm::Enum)
                    | CheckedNodeKind::BoundedDomain(BoundedDomainForm::IntegerRange)
            )
        ) {
            if element_type_kind
                == Some(CheckedNodeKind::BoundedDomain(
                    BoundedDomainForm::TextBounds,
                ))
            {
                return Err(self.quantifier_refusal(
                    node,
                    "text-domain",
                    "the collection element type is not supported",
                ));
            }
            return Err(cannot_lower(
                node,
                "the collection element type is not supported",
            ));
        }
        let element_type = self.payload(element_type_id, node, 1)?;

        let mut items = Vec::with_capacity(domain_arguments.len());
        for item in domain_arguments {
            match item {
                CheckedTerm::Literal { .. } => {}
                CheckedTerm::Reference { target } => {
                    let Some(position) = self.lookup(target) else {
                        return Err(cannot_lower(
                            node,
                            "the collection contains a missing element",
                        ));
                    };
                    if !matches!(
                        self.kind(position),
                        Some(CheckedNodeKind::Value(
                            ValueForm::Literal | ValueForm::EnumValue
                        ))
                    ) {
                        return Err(cannot_lower(
                            node,
                            "the collection contains a non-literal element",
                        ));
                    }
                    let _ = position;
                }
                _ => {
                    return Err(cannot_lower(
                        node,
                        "the collection contains a non-literal element",
                    ))
                }
            }
            if self.term_type(item) != Some(element_type_id) {
                return Err(cannot_lower(
                    node,
                    "the collection literal element has a different type",
                ));
            }
            let class = self.class_of_type(element_type_id).ok_or_else(|| {
                cannot_lower(node, "the collection element type is not supported")
            })?;
            items.push(self.expression(item, domain_node, depth + 2, class)?);
        }
        let maximum_items = u32::try_from(items.len().max(1))
            .map_err(|_| cannot_lower(node, "the collection literal exceeds the item bound"))?;
        let collection_value_type = CollectionType::new(element_type.clone(), maximum_items)
            .map_err(|diagnostic| cannot_lower(node, diagnostic.message))?;
        self.count(domain_node, depth + 1)?;
        let collection = Expression::new(
            ExpressionKind::CollectionLiteral {
                value_type: collection_value_type,
                items,
            },
            self.spans.node(domain_node)?,
        );

        let CheckedTerm::Binding {
            name,
            binder: None,
            value,
        } = &arguments[1]
        else {
            return Err(cannot_lower(
                node,
                "the quantifier body is not a named binder",
            ));
        };
        let binder_name = name.as_ref();
        let mut binder = None;
        for (position, kind) in self.kinds.iter().enumerate() {
            if *kind != Some(CheckedNodeKind::Value(ValueForm::Parameter)) {
                continue;
            }
            let Some(CheckedTerm::Aggregate {
                members,
                temporal_profile: None,
            }) = self.terms[position]
            else {
                continue;
            };
            let parameter_name = members.iter().find_map(|member| match member {
                CheckedTerm::Binding {
                    name,
                    binder: None,
                    value,
                } if name.as_ref() == "name" => match value.as_ref() {
                    CheckedTerm::Literal { value, .. } => value.as_str(),
                    _ => None,
                },
                _ => None,
            });
            if parameter_name == Some(binder_name) && binder.replace(position).is_some() {
                return Err(cannot_lower(
                    node,
                    "the quantifier binder name is ambiguous",
                ));
            }
        }
        let Some(binder_node) = binder else {
            return Err(cannot_lower(node, "the quantifier binder has no parameter"));
        };
        if self.nodes[binder_node].semantic_type != *element_type_id || !self.is_boolean_term(value)
        {
            return Err(cannot_lower(
                node,
                "the quantifier binder or body has the wrong type",
            ));
        }
        let local = SymbolName::new(format!("q{node}_{binder_name}"))
            .map_err(|diagnostic| cannot_lower(node, diagnostic.message))?;
        let collection_kind = match collection_form {
            CompositeTypeForm::Set => CollectionKind::Set,
            CompositeTypeForm::OrderedSet => CollectionKind::OrderedSet,
            CompositeTypeForm::Sequence => CollectionKind::Sequence,
            CompositeTypeForm::Bag => CollectionKind::Bag,
            _ => {
                return Err(cannot_lower(
                    node,
                    "the quantifier domain is not a collection",
                ))
            }
        };
        self.quantifier_kinds.insert(
            local.clone(),
            (collection_kind, format!("semantic_graph.nodes[{node}]")),
        );
        let local_source = self.spans.node(binder_node)?;
        self.locals.push((binder_node, local.clone()));
        let predicate = self.expression(value, node, depth + 2, Class::Boolean);
        self.locals.pop();
        let predicate = predicate?;
        self.count(node, depth)?;
        let quantifier = if identity == OP_FORALL {
            QuantifierKind::ForAll
        } else {
            QuantifierKind::Exists
        };
        Ok(Expression::new(
            ExpressionKind::Quantifier {
                quantifier,
                domain: QuantifierDomain::Elements,
                collection: Box::new(collection),
                local,
                local_source,
                predicate: Box::new(predicate),
            },
            self.spans.node(node)?,
        ))
    }

    /// Counts one produced `Expression` at `depth`, refusing the first over a bound.
    fn count(&mut self, node: usize, depth: usize) -> Result<(), TranslationError> {
        self.produced = self.produced.saturating_add(1);
        self.total = self.total.saturating_add(1);
        if self.produced > MAX_EXPRESSION_NODES {
            return Err(TranslationError::at_node(
                TranslationErrorKind::ExpressionNodeBound,
                node,
                format!("the translation exceeds {MAX_EXPRESSION_NODES} expression nodes"),
            ));
        }
        if self.total > MAX_TOTAL_EXPRESSIONS {
            return Err(TranslationError::at_node(
                TranslationErrorKind::ExpressionTotalBound,
                node,
                format!("the claims together exceed {MAX_TOTAL_EXPRESSIONS} expression nodes"),
            ));
        }
        if depth > MAX_EXPRESSION_DEPTH {
            return Err(TranslationError::at_node(
                TranslationErrorKind::ExpressionDepthBound,
                node,
                format!("the translation exceeds depth {MAX_EXPRESSION_DEPTH}"),
            ));
        }
        Ok(())
    }

    fn make(&self, kind: ExpressionKind) -> Expression {
        Expression::new(kind, self.span.clone())
    }
}

#[implements("FR-034-AC-1")]
#[implements("FR-034-AC-4")]
fn package_formula(
    expression: &Expression,
    quantifier_kinds: &BTreeMap<SymbolName, (CollectionKind, String)>,
) -> Option<AnalysisFormula> {
    let term = |expression: &Expression| AnalysisFormula::Term(Box::new(expression.clone()));
    match expression.kind() {
        ExpressionKind::Quantifier {
            quantifier,
            collection,
            local,
            predicate,
            ..
        } => {
            let (kind, identity) = quantifier_kinds.get(local)?;
            let ExpressionKind::CollectionLiteral { value_type, items } = collection.kind() else {
                return None;
            };
            let elements = items
                .iter()
                .map(|item| match item.kind() {
                    ExpressionKind::BooleanLiteral { value } => {
                        Some(DomainElement::Boolean(*value))
                    }
                    ExpressionKind::IntegerLiteral { value, .. } => {
                        Some(DomainElement::Integer(*value))
                    }
                    ExpressionKind::EnumLiteral {
                        enumeration,
                        variant,
                    } => Some(DomainElement::Enum {
                        enumeration: enumeration.clone(),
                        variant: variant.clone(),
                    }),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let body =
                package_formula(predicate, quantifier_kinds).unwrap_or_else(|| term(predicate));
            Some(AnalysisFormula::Domain(Box::new(DomainQuantifier {
                identity: identity.clone(),
                kind: *quantifier,
                local: local.clone(),
                local_type: value_type.element().clone(),
                domain: crate::QuantifierDomain::Collection {
                    kind: *kind,
                    elements,
                },
                body,
            })))
        }
        ExpressionKind::BooleanNot { operand } => package_formula(operand, quantifier_kinds)
            .map(|operand| AnalysisFormula::Not(Box::new(operand))),
        ExpressionKind::Boolean {
            operator,
            left,
            right,
        } => {
            let left_formula = package_formula(left, quantifier_kinds);
            let right_formula = package_formula(right, quantifier_kinds);
            if left_formula.is_none() && right_formula.is_none() {
                return None;
            }
            let left = Box::new(left_formula.unwrap_or_else(|| term(left)));
            let right = Box::new(right_formula.unwrap_or_else(|| term(right)));
            Some(match operator {
                BooleanOperator::ShortCircuitAnd | BooleanOperator::TotalAnd => {
                    AnalysisFormula::And(left, right)
                }
                BooleanOperator::ShortCircuitOr | BooleanOperator::TotalOr => {
                    AnalysisFormula::Or(left, right)
                }
                BooleanOperator::Implication => AnalysisFormula::Implies(left, right),
            })
        }
        _ => None,
    }
}

fn is_enum(kind: CheckedNodeKind) -> bool {
    kind == CheckedNodeKind::ScalarType(ScalarTypeForm::Enum)
}

fn is_record(kind: CheckedNodeKind) -> bool {
    kind == CheckedNodeKind::CompositeType(CompositeTypeForm::Record)
}

fn is_option(kind: CheckedNodeKind) -> bool {
    kind == CheckedNodeKind::CompositeType(CompositeTypeForm::Option)
}

/// The operand sort test of a datatype identity, `None` for any other identity.
fn operand_sort(identity: &str) -> Option<fn(CheckedNodeKind) -> bool> {
    Some(match identity {
        OP_ENUM_EQ | OP_ENUM_NE => is_enum,
        OP_STRUCTURAL_EQ | OP_STRUCTURAL_NE => {
            |kind| is_enum(kind) || is_record(kind) || is_option(kind)
        }
        OP_RECORD_PROJECT => is_record,
        OP_OPTION_PRESENT | OP_OPTION_VALUE => is_option,
        _ => return None,
    })
}

fn first_cannot_lower(node: usize, diagnostics: &[Diagnostic]) -> TranslationError {
    cannot_lower(
        node,
        diagnostics
            .first()
            .map_or("the declaration is refused", |diagnostic| {
                diagnostic.message.as_str()
            }),
    )
}

fn cannot_lower(node: usize, message: impl Into<String>) -> TranslationError {
    TranslationError::at_node(TranslationErrorKind::CannotLower, node, message)
}

/// The class of a term: what a Boolean, integer or datatype operation takes and yields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Class {
    Boolean,
    Integer,
    /// An enum, a record or an option.
    Datatype,
}

impl Class {
    /// The class named with its article, for messages.
    const fn name(self) -> &'static str {
        match self {
            Self::Boolean => "a Boolean",
            Self::Integer => "an integer",
            Self::Datatype => "a datatype",
        }
    }
}

/// A supported operation, by catalog identity.
#[derive(Clone, Copy)]
enum Operation {
    Not,
    Negate,
    Binary(Binary),
    /// `filament.op.record.project`: the field of a record.
    Project,
    /// `filament.op.option.present`.
    Present,
    /// `filament.op.option.value`.
    Value,
}

#[derive(Clone, Copy)]
enum Binary {
    Boolean(BooleanOperator),
    /// A comparison of two terms of the given class.
    Compare(ComparisonOperator, Class),
    Numeric(NumericOperator),
}

impl Operation {
    fn from_identity(identity: &str) -> Option<Self> {
        use Class::{Boolean, Datatype, Integer};
        Some(match identity {
            OP_NOT => Self::Not,
            OP_AND => Self::Binary(Binary::Boolean(BooleanOperator::TotalAnd)),
            OP_OR => Self::Binary(Binary::Boolean(BooleanOperator::TotalOr)),
            OP_IMPLIES => Self::Binary(Binary::Boolean(BooleanOperator::Implication)),
            OP_EQ => Self::Binary(Binary::Compare(ComparisonOperator::Equal, Boolean)),
            OP_NE => Self::Binary(Binary::Compare(ComparisonOperator::NotEqual, Boolean)),
            OP_ENUM_EQ | OP_STRUCTURAL_EQ => {
                Self::Binary(Binary::Compare(ComparisonOperator::Equal, Datatype))
            }
            OP_ENUM_NE | OP_STRUCTURAL_NE => {
                Self::Binary(Binary::Compare(ComparisonOperator::NotEqual, Datatype))
            }
            OP_RECORD_PROJECT => Self::Project,
            OP_OPTION_PRESENT => Self::Present,
            OP_OPTION_VALUE => Self::Value,
            OP_INT_NEGATE => Self::Negate,
            OP_INT_ADD => Self::Binary(Binary::Numeric(NumericOperator::Add)),
            OP_INT_SUB => Self::Binary(Binary::Numeric(NumericOperator::Subtract)),
            OP_INT_MUL => Self::Binary(Binary::Numeric(NumericOperator::Multiply)),
            OP_INT_EQ => Self::Binary(Binary::Compare(ComparisonOperator::Equal, Integer)),
            OP_INT_NE => Self::Binary(Binary::Compare(ComparisonOperator::NotEqual, Integer)),
            OP_INT_LT => Self::Binary(Binary::Compare(ComparisonOperator::Less, Integer)),
            OP_INT_LE => Self::Binary(Binary::Compare(ComparisonOperator::LessEqual, Integer)),
            OP_INT_GT => Self::Binary(Binary::Compare(ComparisonOperator::Greater, Integer)),
            OP_INT_GE => Self::Binary(Binary::Compare(ComparisonOperator::GreaterEqual, Integer)),
            _ => return None,
        })
    }

    const fn arity(self) -> usize {
        match self {
            Self::Not | Self::Negate | Self::Project | Self::Present | Self::Value => 1,
            Self::Binary(_) => 2,
        }
    }

    /// The class of the result; `None` where it is the declared type of the application.
    const fn result(self) -> Option<Class> {
        match self {
            Self::Negate | Self::Binary(Binary::Numeric(_)) => Some(Class::Integer),
            Self::Project | Self::Value => None,
            _ => Some(Class::Boolean),
        }
    }

    /// The class of every operand.
    const fn operand(self) -> Class {
        match self {
            Self::Not | Self::Binary(Binary::Boolean(_)) => Class::Boolean,
            Self::Negate | Self::Binary(Binary::Numeric(_)) => Class::Integer,
            Self::Binary(Binary::Compare(_, class)) => class,
            Self::Project | Self::Present | Self::Value => Class::Datatype,
        }
    }

    const fn is_product(self) -> bool {
        matches!(
            self,
            Self::Binary(Binary::Numeric(NumericOperator::Multiply))
        )
    }

    /// The expression over the translated operands, `None` for a wrong operand count.
    fn build(
        self,
        mut operands: Vec<Expression>,
        field: Option<SymbolName>,
    ) -> Option<ExpressionKind> {
        let single = |operands: &mut Vec<Expression>| -> Option<Box<Expression>> {
            Some(Box::new(operands.pop().filter(|_| operands.is_empty())?))
        };
        match self {
            Self::Project => Some(ExpressionKind::FieldAccess {
                base: single(&mut operands)?,
                field: field?,
            }),
            Self::Present => Some(ExpressionKind::IsPresent {
                option: single(&mut operands)?,
            }),
            Self::Value => Some(ExpressionKind::Unwrap {
                option: single(&mut operands)?,
            }),
            Self::Not => Some(ExpressionKind::BooleanNot {
                operand: Box::new(operands.pop().filter(|_| operands.is_empty())?),
            }),
            Self::Negate => Some(ExpressionKind::NumericNegate {
                operand: Box::new(operands.pop().filter(|_| operands.is_empty())?),
            }),
            Self::Binary(binary) => {
                let right = Box::new(operands.pop()?);
                let left = Box::new(operands.pop().filter(|_| operands.is_empty())?);
                Some(match binary {
                    Binary::Boolean(operator) => ExpressionKind::Boolean {
                        operator,
                        left,
                        right,
                    },
                    Binary::Compare(operator, _) => ExpressionKind::Compare {
                        operator,
                        left,
                        right,
                    },
                    Binary::Numeric(operator) => ExpressionKind::Numeric {
                        operator,
                        left,
                        right,
                    },
                })
            }
        }
    }
}
