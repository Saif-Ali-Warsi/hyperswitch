//! Scheduled maintenance windows for merchant connector accounts in v1 payments routing.
//!
//! A merchant connector account can carry one optional window under
//! `metadata.scheduled_maintenance`. For fresh default-route payments, an account is skipped
//! while `start <= now < end` (UTC). See `SPEC.md` for the full rule and its scope.

use std::collections::HashMap;

use api_models::{
    enums::{PaymentMethodType, RoutableConnectors},
    routing::RoutableConnectorChoice,
};
use common_utils::{id_type, pii};
use error_stack::{report, ResultExt};
use hyperswitch_domain_models::routing::PaymentRoutingInfo;
use hyperswitch_masking::PeekInterface;
use time::PrimitiveDateTime;

use crate::{
    core::{
        errors::{self, RouterResult},
        routing as core_routing,
    },
    logger,
    types::domain,
    utils::ValueExt,
    SessionState,
};

/// Key under a merchant connector account's `metadata` that holds its maintenance window.
pub const SCHEDULED_MAINTENANCE_METADATA_KEY: &str = "scheduled_maintenance";

/// A validated maintenance window. Both bounds are UTC and `start < end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledMaintenanceWindow {
    pub start: PrimitiveDateTime,
    pub end: PrimitiveDateTime,
}

impl ScheduledMaintenanceWindow {
    /// The window is half-open: `start <= now < end`.
    pub fn contains(&self, now: PrimitiveDateTime) -> bool {
        self.start <= now && now < self.end
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScheduledMaintenanceWindow {
    start: String,
    end: String,
}

/// Why a `metadata.scheduled_maintenance` value was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledMaintenanceError {
    InvalidShape,
    InvalidStart,
    InvalidEnd,
    StartNotBeforeEnd,
}

impl ScheduledMaintenanceError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidShape => {
                "metadata.scheduled_maintenance must be an object with start and end"
            }
            Self::InvalidStart => {
                "metadata.scheduled_maintenance.start must be an RFC 3339 UTC timestamp"
            }
            Self::InvalidEnd => {
                "metadata.scheduled_maintenance.end must be an RFC 3339 UTC timestamp"
            }
            Self::StartNotBeforeEnd => {
                "metadata.scheduled_maintenance.start must be earlier than end"
            }
        }
    }
}

/// Parses one `scheduled_maintenance` value.
pub fn parse_scheduled_maintenance(
    value: &serde_json::Value,
) -> Result<ScheduledMaintenanceWindow, ScheduledMaintenanceError> {
    let raw: RawScheduledMaintenanceWindow = serde_json::from_value(value.clone())
        .map_err(|_| ScheduledMaintenanceError::InvalidShape)?;
    let start = parse_utc_timestamp(&raw.start).ok_or(ScheduledMaintenanceError::InvalidStart)?;
    let end = parse_utc_timestamp(&raw.end).ok_or(ScheduledMaintenanceError::InvalidEnd)?;

    if start < end {
        Ok(ScheduledMaintenanceWindow { start, end })
    } else {
        Err(ScheduledMaintenanceError::StartNotBeforeEnd)
    }
}

/// Accepts RFC 3339 timestamps whose offset is UTC (`Z` or `+00:00`).
fn parse_utc_timestamp(raw: &str) -> Option<PrimitiveDateTime> {
    let parsed =
        time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339).ok()?;
    if parsed.offset().is_utc() {
        Some(PrimitiveDateTime::new(parsed.date(), parsed.time()))
    } else {
        None
    }
}

/// Reads the window from an account's metadata. `Ok(None)` means no window is configured.
pub fn scheduled_maintenance_from_metadata(
    metadata: Option<&serde_json::Value>,
) -> Result<Option<ScheduledMaintenanceWindow>, ScheduledMaintenanceError> {
    metadata
        .and_then(|metadata| metadata.get(SCHEDULED_MAINTENANCE_METADATA_KEY))
        .map(parse_scheduled_maintenance)
        .transpose()
}

/// Validation used by merchant connector account create and update.
pub fn validate_scheduled_maintenance_metadata(
    metadata: Option<&pii::SecretSerdeValue>,
) -> Result<(), ScheduledMaintenanceError> {
    scheduled_maintenance_from_metadata(metadata.map(|metadata| metadata.peek())).map(|_| ())
}

/// One active account's id and metadata, as read from the account record.
pub type AccountMetadata<'a> = (
    id_type::MerchantConnectorAccountId,
    Option<&'a serde_json::Value>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountWindow {
    NotConfigured,
    Configured(ScheduledMaintenanceWindow),
    Invalid,
}

/// Maintenance windows of the active merchant connector accounts, keyed by account id.
#[derive(Debug, Clone, Default)]
pub struct MaintenanceAccounts {
    windows: HashMap<id_type::MerchantConnectorAccountId, AccountWindow>,
}

impl MaintenanceAccounts {
    pub fn from_metadata<'a>(accounts: impl IntoIterator<Item = AccountMetadata<'a>>) -> Self {
        let windows = accounts
            .into_iter()
            .map(|(merchant_connector_id, metadata)| {
                let window = match scheduled_maintenance_from_metadata(metadata) {
                    Ok(Some(window)) => AccountWindow::Configured(window),
                    Ok(None) => AccountWindow::NotConfigured,
                    Err(_) => AccountWindow::Invalid,
                };
                (merchant_connector_id, window)
            })
            .collect();
        Self { windows }
    }

    pub fn from_merchant_connector_accounts(
        accounts: &domain::MerchantConnectorAccountsWithoutEncrypted,
    ) -> Self {
        Self::from_metadata(accounts.iter().map(|account| {
            (
                account.get_id(),
                account.metadata.as_ref().map(|metadata| metadata.peek()),
            )
        }))
    }
}

/// Why a candidate was removed from a default-route connector list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceSkipReason {
    ScheduledMaintenance,
    MerchantConnectorAccountsUnavailable,
    MissingMerchantConnectorId,
    MerchantConnectorAccountNotActive,
    InvalidScheduledMaintenance,
}

impl MaintenanceSkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScheduledMaintenance => "scheduled_maintenance",
            Self::MerchantConnectorAccountsUnavailable => "merchant_connector_accounts_unavailable",
            Self::MissingMerchantConnectorId => "missing_merchant_connector_id",
            Self::MerchantConnectorAccountNotActive => "merchant_connector_account_not_active",
            Self::InvalidScheduledMaintenance => "invalid_scheduled_maintenance",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SkippedConnector {
    pub choice: RoutableConnectorChoice,
    pub reason: MaintenanceSkipReason,
    pub window: Option<ScheduledMaintenanceWindow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MaintenanceFilterOutcome {
    /// Remaining candidates, in their original order.
    pub connectors: Vec<RoutableConnectorChoice>,
    /// Removed candidates, in their original order.
    pub skipped: Vec<SkippedConnector>,
}

/// Restricts `candidates` to the caller's allowed connectors, then removes every candidate that
/// is not provably outside a maintenance window at `now`. `accounts` is `None` when the active
/// merchant connector accounts could not be loaded, in which case every candidate is removed.
/// Order is preserved and nothing is added.
pub fn filter_connectors_for_maintenance(
    candidates: Vec<RoutableConnectorChoice>,
    allowed_connectors: Option<&[RoutableConnectors]>,
    accounts: Option<&MaintenanceAccounts>,
    now: PrimitiveDateTime,
) -> MaintenanceFilterOutcome {
    let mut connectors = Vec::with_capacity(candidates.len());
    let mut skipped = Vec::new();

    for choice in candidates {
        if allowed_connectors.is_some_and(|allowed| !allowed.contains(&choice.connector)) {
            continue;
        }
        match classify_candidate(&choice, accounts, now) {
            None => connectors.push(choice),
            Some((reason, window)) => skipped.push(SkippedConnector {
                choice,
                reason,
                window,
            }),
        }
    }

    MaintenanceFilterOutcome {
        connectors,
        skipped,
    }
}

fn classify_candidate(
    choice: &RoutableConnectorChoice,
    accounts: Option<&MaintenanceAccounts>,
    now: PrimitiveDateTime,
) -> Option<(MaintenanceSkipReason, Option<ScheduledMaintenanceWindow>)> {
    let Some(accounts) = accounts else {
        return Some((
            MaintenanceSkipReason::MerchantConnectorAccountsUnavailable,
            None,
        ));
    };
    let Some(merchant_connector_id) = choice.merchant_connector_id.as_ref() else {
        return Some((MaintenanceSkipReason::MissingMerchantConnectorId, None));
    };

    match accounts.windows.get(merchant_connector_id) {
        None => Some((
            MaintenanceSkipReason::MerchantConnectorAccountNotActive,
            None,
        )),
        Some(AccountWindow::Invalid) => {
            Some((MaintenanceSkipReason::InvalidScheduledMaintenance, None))
        }
        Some(AccountWindow::Configured(window)) if window.contains(now) => {
            Some((MaintenanceSkipReason::ScheduledMaintenance, Some(*window)))
        }
        Some(AccountWindow::Configured(_)) | Some(AccountWindow::NotConfigured) => None,
    }
}

/// Where the final connector list came from, after eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalListSource {
    /// Eligibility ran on the routed candidates; the profile defaults were appended after the
    /// `route_survivor_count` routed candidates that passed eligibility.
    RouteEligibility {
        routed_by_default_order: bool,
        route_survivor_count: usize,
    },
    /// Eligibility errored, so the profile defaults were used.
    EligibilityFallback,
    /// The active merchant connector accounts could not be loaded, so the profile defaults
    /// were used.
    AccountsUnavailableFallback,
    /// `choose_connector` returned the profile defaults directly, without routing.
    DirectFallback,
    /// Eligibility did not run.
    WithoutEligibility,
}

impl FinalListSource {
    /// Source of a list produced by eligibility analysis.
    pub fn from_eligibility(routed_by_default_order: bool, route_survivor_count: usize) -> Self {
        Self::RouteEligibility {
            routed_by_default_order,
            route_survivor_count,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeExclusion {
    NotFresh,
    StraightThrough,
    RuleSurvivors,
    NotDefaultOrder,
}

/// Whether maintenance filtering applies to one routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceScope {
    Applies,
    NotApplicable(ScopeExclusion),
}

impl MaintenanceScope {
    pub fn decide(
        is_fresh: bool,
        has_straight_through_routing: bool,
        final_list_source: FinalListSource,
    ) -> Self {
        if !is_fresh {
            return Self::NotApplicable(ScopeExclusion::NotFresh);
        }
        if has_straight_through_routing {
            return Self::NotApplicable(ScopeExclusion::StraightThrough);
        }
        match final_list_source {
            FinalListSource::RouteEligibility {
                routed_by_default_order: true,
                ..
            }
            | FinalListSource::RouteEligibility {
                route_survivor_count: 0,
                ..
            }
            | FinalListSource::EligibilityFallback
            | FinalListSource::AccountsUnavailableFallback
            | FinalListSource::DirectFallback => Self::Applies,
            FinalListSource::RouteEligibility { .. } => {
                Self::NotApplicable(ScopeExclusion::RuleSurvivors)
            }
            FinalListSource::WithoutEligibility => {
                Self::NotApplicable(ScopeExclusion::NotDefaultOrder)
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applies => "applies",
            Self::NotApplicable(ScopeExclusion::NotFresh) => "not_fresh",
            Self::NotApplicable(ScopeExclusion::StraightThrough) => "straight_through",
            Self::NotApplicable(ScopeExclusion::RuleSurvivors) => "rule_survivors",
            Self::NotApplicable(ScopeExclusion::NotDefaultOrder) => "not_default_order",
        }
    }
}

/// The connector choice an operation asked for, reduced to what the scope check needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorChoiceKind {
    Decide,
    StraightThrough,
    SessionMultiple,
}

/// What the attempt's stored routing info says, reduced to what the scope check needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredRouting {
    pub has_straight_through_algorithm: bool,
    pub has_pre_routing_result: bool,
}

impl StoredRouting {
    /// Reads the attempt's stored routing info. Unreadable info fails with the same internal
    /// error as `perform_routing_for_connector_selection`, so no connector is called.
    pub fn from_attempt(
        straight_through_algorithm: Option<serde_json::Value>,
        payment_method_type: Option<PaymentMethodType>,
    ) -> RouterResult<Self> {
        let routing_info = straight_through_algorithm
            .map(|value| value.parse_value::<PaymentRoutingInfo>("PaymentRoutingInfo"))
            .transpose()
            .change_context(errors::ApiErrorResponse::InternalServerError)
            .attach_printable(
                "Invalid straight through algorithm format found in payment attempt",
            )?;

        let has_straight_through_algorithm = routing_info
            .as_ref()
            .is_some_and(|routing_info| routing_info.algorithm.is_some());
        let has_pre_routing_result = routing_info
            .as_ref()
            .and_then(|routing_info| routing_info.pre_routing_results.as_ref())
            .zip(payment_method_type)
            .is_some_and(|(results, method_type)| results.contains_key(&method_type));

        Ok(Self {
            has_straight_through_algorithm,
            has_pre_routing_result,
        })
    }
}

/// Inputs to the scope check for the direct fallback in `choose_connector`. That fallback
/// skips `decide_connector`, so it repeats the pre-determined and pre-routing checks here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectFallbackContext {
    pub connector_choice: ConnectorChoiceKind,
    pub will_call_connector: bool,
    pub attempt_has_connector: bool,
    pub has_mandate_connector: bool,
    pub stored_routing: StoredRouting,
}

impl DirectFallbackContext {
    pub fn scope(&self) -> MaintenanceScope {
        let is_fresh = self.will_call_connector
            && !self.attempt_has_connector
            && !self.has_mandate_connector
            && !self.stored_routing.has_pre_routing_result;
        let has_straight_through_routing = self.stored_routing.has_straight_through_algorithm
            || self.connector_choice == ConnectorChoiceKind::StraightThrough;
        let final_list_source = match self.connector_choice {
            ConnectorChoiceKind::SessionMultiple => FinalListSource::WithoutEligibility,
            ConnectorChoiceKind::Decide | ConnectorChoiceKind::StraightThrough => {
                FinalListSource::DirectFallback
            }
        };

        MaintenanceScope::decide(is_fresh, has_straight_through_routing, final_list_source)
    }
}

/// Everything the filter reads, gathered once per routing decision.
#[derive(Debug, Clone)]
pub struct MaintenanceInputs {
    pub allowed_connectors: Option<Vec<RoutableConnectors>>,
    /// `None` when the active merchant connector accounts could not be loaded.
    pub accounts: Option<MaintenanceAccounts>,
    pub now: PrimitiveDateTime,
}

impl MaintenanceInputs {
    /// Narrows the caller's allowlist for installments and reads the clock once.
    pub fn load(
        state: &SessionState,
        transaction_data: &core_routing::TransactionData<'_>,
        eligible_connectors: Option<&Vec<RoutableConnectors>>,
        active_accounts: Option<&domain::MerchantConnectorAccountsWithoutEncrypted>,
    ) -> Self {
        Self {
            allowed_connectors: super::update_eligible_connectors_for_installments(
                state,
                transaction_data,
                eligible_connectors.cloned(),
            ),
            accounts: active_accounts.map(MaintenanceAccounts::from_merchant_connector_accounts),
            now: common_utils::date_time::now(),
        }
    }
}

/// Result of the maintenance step for one routing decision.
#[derive(Debug, Clone, PartialEq)]
pub struct MaintenanceDecision {
    pub scope: MaintenanceScope,
    /// Remaining candidates, in their original order.
    pub connectors: Vec<RoutableConnectorChoice>,
    /// Removed candidates, in their original order. Empty unless the scope applies.
    pub skipped: Vec<SkippedConnector>,
    /// The single clock read, taken only when the scope applies.
    pub now: Option<PrimitiveDateTime>,
}

impl MaintenanceDecision {
    /// Returns the connectors to route to. When the scope applies and nothing remains, fails
    /// with `IncorrectPaymentMethodConfiguration` (`IR_39`) before any connector call is
    /// planned. Out-of-scope lists are returned unchanged.
    pub fn into_connectors(self) -> RouterResult<Vec<RoutableConnectorChoice>> {
        if self.scope == MaintenanceScope::Applies && self.connectors.is_empty() {
            let error = report!(errors::ApiErrorResponse::IncorrectPaymentMethodConfiguration);
            return Err(error.attach_printable("no connector left after maintenance filtering"));
        }
        Ok(self.connectors)
    }

    pub fn log(&self, profile_id: &id_type::ProfileId, payment_id: &id_type::PaymentId) {
        logger::info!(
            maintenance_scope = self.scope.as_str(),
            remaining_connectors = ?core_routing::format_connectors_for_logging(&self.connectors),
            "euclid: scheduled maintenance decision"
        );
        if let Some(now) = self.now {
            log_skipped_connectors(&self.skipped, profile_id, payment_id, now);
        }
    }
}

/// Maintenance step run by `decide_connector` on the list eligibility produced. That payment
/// is fresh: `decide_connector` has already returned for pre-determined and pre-routed
/// connectors.
pub fn apply_after_eligibility(
    has_straight_through_routing: bool,
    final_list_source: FinalListSource,
    candidates: Vec<RoutableConnectorChoice>,
    load_inputs: impl FnOnce() -> MaintenanceInputs,
) -> MaintenanceDecision {
    let scope = MaintenanceScope::decide(true, has_straight_through_routing, final_list_source);
    apply_for_scope(scope, candidates, load_inputs)
}

/// Maintenance step run by the direct fallback in `choose_connector`.
pub fn apply_direct_fallback(
    context: &DirectFallbackContext,
    fallback_config: Vec<RoutableConnectorChoice>,
    load_inputs: impl FnOnce() -> MaintenanceInputs,
) -> MaintenanceDecision {
    apply_for_scope(context.scope(), fallback_config, load_inputs)
}

/// Out of scope, the list is returned unchanged and no inputs are loaded (no clock read).
fn apply_for_scope(
    scope: MaintenanceScope,
    candidates: Vec<RoutableConnectorChoice>,
    load_inputs: impl FnOnce() -> MaintenanceInputs,
) -> MaintenanceDecision {
    if scope != MaintenanceScope::Applies {
        return MaintenanceDecision {
            scope,
            connectors: candidates,
            skipped: Vec::new(),
            now: None,
        };
    }

    let inputs = load_inputs();
    let outcome = filter_connectors_for_maintenance(
        candidates,
        inputs.allowed_connectors.as_deref(),
        inputs.accounts.as_ref(),
        inputs.now,
    );
    MaintenanceDecision {
        scope,
        connectors: outcome.connectors,
        skipped: outcome.skipped,
        now: Some(inputs.now),
    }
}

fn log_skipped_connectors(
    skipped: &[SkippedConnector],
    profile_id: &id_type::ProfileId,
    payment_id: &id_type::PaymentId,
    now: PrimitiveDateTime,
) {
    let unavailable = skipped
        .iter()
        .filter(|skip| skip.reason == MaintenanceSkipReason::MerchantConnectorAccountsUnavailable)
        .map(|skip| skip.choice.clone())
        .collect::<Vec<_>>();
    if !unavailable.is_empty() {
        logger::error!(
            reason = MaintenanceSkipReason::MerchantConnectorAccountsUnavailable.as_str(),
            profile_id = %profile_id.get_string_repr(),
            payment_id = %payment_id.get_string_repr(),
            skipped_connectors = ?core_routing::format_connectors_for_logging(&unavailable),
            "euclid: merchant connector accounts unavailable; skipping default-route connectors"
        );
    }

    for skip in skipped
        .iter()
        .filter(|skip| skip.reason != MaintenanceSkipReason::MerchantConnectorAccountsUnavailable)
    {
        let connector = skip.choice.connector.to_string();
        let merchant_connector_id = skip
            .choice
            .merchant_connector_id
            .as_ref()
            .map(|id| id.get_string_repr().to_owned())
            .unwrap_or_default();
        match (skip.reason, skip.window) {
            (MaintenanceSkipReason::ScheduledMaintenance, Some(window)) => logger::info!(
                reason = skip.reason.as_str(),
                connector = %connector,
                merchant_connector_id = %merchant_connector_id,
                profile_id = %profile_id.get_string_repr(),
                payment_id = %payment_id.get_string_repr(),
                window_start = %window.start,
                window_end = %window.end,
                now = %now,
                "euclid: skipping merchant connector account"
            ),
            (MaintenanceSkipReason::InvalidScheduledMaintenance, _) => logger::error!(
                reason = skip.reason.as_str(),
                connector = %connector,
                merchant_connector_id = %merchant_connector_id,
                profile_id = %profile_id.get_string_repr(),
                payment_id = %payment_id.get_string_repr(),
                "euclid: skipping merchant connector account"
            ),
            _ => logger::warn!(
                reason = skip.reason.as_str(),
                connector = %connector,
                merchant_connector_id = %merchant_connector_id,
                profile_id = %profile_id.get_string_repr(),
                payment_id = %payment_id.get_string_repr(),
                "euclid: skipping merchant connector account"
            ),
        }
    }
}
