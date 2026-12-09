//! Scheduled maintenance tests. The profile default order is PhonyPay first, FauxPay second,
//! and PhonyPay's window is 2026-12-10T02:00:00Z to 2026-12-10T04:00:00Z.
//!
//! The path tests run the same functions `decide_connector` and the direct fallback in
//! `choose_connector` call, so they fail if either path stops filtering or stops returning
//! `IR_39` for an emptied default-route list.

use api_models::{
    enums::PaymentMethodType,
    routing::{RoutableChoiceKind, RoutableConnectorChoice},
};
use common_utils::id_type;
use euclid::enums::RoutableConnectors;
use serde_json::json;
use time::{macros::datetime, PrimitiveDateTime};

use super::super::{
    maintenance::{
        apply_after_eligibility, apply_direct_fallback, filter_connectors_for_maintenance,
        ConnectorChoiceKind, DirectFallbackContext, FinalListSource, MaintenanceAccounts,
        MaintenanceDecision, MaintenanceFilterOutcome, MaintenanceInputs, MaintenanceScope,
        MaintenanceSkipReason, ScopeExclusion, SkippedConnector, StoredRouting,
    },
    merge_route_survivors_with_default_tail,
};
use crate::core::errors::ApiErrorResponse;

const PHONYPAY: RoutableConnectors = RoutableConnectors::DummyConnector1;
const FAUXPAY: RoutableConnectors = RoutableConnectors::DummyConnector2;
const PHONYPAY_MCA: &str = "mca_phonypay";
const FAUXPAY_MCA: &str = "mca_fauxpay";

fn mca_id(id: &str) -> id_type::MerchantConnectorAccountId {
    id_type::MerchantConnectorAccountId::wrap(id.to_string()).expect("valid account id")
}

fn choice(connector: RoutableConnectors, id: &str) -> RoutableConnectorChoice {
    RoutableConnectorChoice {
        choice_kind: RoutableChoiceKind::FullStruct,
        connector,
        merchant_connector_id: Some(mca_id(id)),
    }
}

fn phonypay() -> RoutableConnectorChoice {
    choice(PHONYPAY, PHONYPAY_MCA)
}

fn fauxpay() -> RoutableConnectorChoice {
    choice(FAUXPAY, FAUXPAY_MCA)
}

fn default_order() -> Vec<RoutableConnectorChoice> {
    vec![phonypay(), fauxpay()]
}

fn maintenance_metadata() -> serde_json::Value {
    json!({
        "scheduled_maintenance": {
            "start": "2026-12-10T02:00:00Z",
            "end": "2026-12-10T04:00:00Z"
        }
    })
}

fn accounts(
    phonypay_metadata: &serde_json::Value,
    fauxpay_metadata: &serde_json::Value,
) -> MaintenanceAccounts {
    MaintenanceAccounts::from_metadata([
        (mca_id(PHONYPAY_MCA), Some(phonypay_metadata)),
        (mca_id(FAUXPAY_MCA), Some(fauxpay_metadata)),
    ])
}

/// PhonyPay in maintenance, FauxPay without a window, read at `now`.
fn phonypay_in_maintenance(
    allowed_connectors: Option<Vec<RoutableConnectors>>,
    now: PrimitiveDateTime,
) -> MaintenanceInputs {
    MaintenanceInputs {
        allowed_connectors,
        accounts: Some(accounts(&maintenance_metadata(), &json!({}))),
        now,
    }
}

/// The active merchant connector accounts could not be loaded.
fn accounts_unavailable() -> MaintenanceInputs {
    MaintenanceInputs {
        allowed_connectors: None,
        accounts: None,
        now: datetime!(2026-12-10 01:00:00),
    }
}

/// Out of scope, the paths must not load inputs (and so must not read the clock).
fn inputs_must_not_load() -> MaintenanceInputs {
    panic!("maintenance inputs must not be loaded for an out-of-scope list")
}

fn filter_default_order(
    accounts: &MaintenanceAccounts,
    now: PrimitiveDateTime,
) -> MaintenanceFilterOutcome {
    filter_connectors_for_maintenance(default_order(), None, Some(accounts), now)
}

fn skip_reasons(skipped: &[SkippedConnector]) -> Vec<(RoutableConnectors, MaintenanceSkipReason)> {
    skipped
        .iter()
        .map(|skip| (skip.choice.connector, skip.reason))
        .collect()
}

/// The steps `decide_connector` runs after routing: merge eligibility's route survivors with
/// the default tail, record where the list came from, then apply maintenance.
fn decide_connector_after_eligibility(
    route_survivors: Vec<RoutableConnectorChoice>,
    default_tail: Vec<RoutableConnectorChoice>,
    routed_by_default_order: bool,
    has_straight_through_routing: bool,
    load_inputs: impl FnOnce() -> MaintenanceInputs,
) -> MaintenanceDecision {
    let merged = merge_route_survivors_with_default_tail(route_survivors, default_tail);
    let source =
        FinalListSource::from_eligibility(routed_by_default_order, merged.route_survivor_count);
    apply_after_eligibility(
        has_straight_through_routing,
        source,
        merged.connectors,
        load_inputs,
    )
}

fn readable(has_straight_through_algorithm: bool, has_pre_routing_result: bool) -> StoredRouting {
    StoredRouting {
        has_straight_through_algorithm,
        has_pre_routing_result,
    }
}

fn fresh_direct_fallback() -> DirectFallbackContext {
    DirectFallbackContext {
        connector_choice: ConnectorChoiceKind::Decide,
        will_call_connector: true,
        attempt_has_connector: false,
        has_mandate_connector: false,
        stored_routing: readable(false, false),
    }
}

/// `IR_39` is returned as an error, so the path never builds a connector call.
fn assert_ir_39_without_connectors(decision: MaintenanceDecision) {
    assert_eq!(decision.scope, MaintenanceScope::Applies);
    assert!(decision.connectors.is_empty());
    let error = decision
        .into_connectors()
        .expect_err("an emptied default-route list must not reach a provider");
    assert!(matches!(
        error.current_context(),
        ApiErrorResponse::IncorrectPaymentMethodConfiguration
    ));
    assert_eq!(error.current_context().error_code(), "IR_39");
}

#[test]
fn before_window_start_keeps_default_order() {
    let accounts = accounts(&maintenance_metadata(), &json!({}));

    let outcome = filter_default_order(&accounts, datetime!(2026-12-10 01:59:59));

    assert_eq!(outcome.connectors, vec![phonypay(), fauxpay()]);
    assert!(outcome.skipped.is_empty());
}

#[test]
fn exact_window_start_skips_account_and_keeps_order() {
    let accounts = accounts(&maintenance_metadata(), &json!({}));

    let outcome = filter_default_order(&accounts, datetime!(2026-12-10 02:00:00));

    assert_eq!(outcome.connectors, vec![fauxpay()]);
    assert_eq!(
        skip_reasons(&outcome.skipped),
        vec![(PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance)]
    );
    assert_eq!(
        MaintenanceSkipReason::ScheduledMaintenance.as_str(),
        "scheduled_maintenance"
    );
}

#[test]
fn exact_window_end_is_exclusive() {
    let accounts = accounts(&maintenance_metadata(), &json!({}));

    let outcome = filter_default_order(&accounts, datetime!(2026-12-10 04:00:00));

    assert_eq!(outcome.connectors, vec![phonypay(), fauxpay()]);
    assert!(outcome.skipped.is_empty());
}

#[test]
fn both_accounts_in_maintenance_leaves_no_connector() {
    let accounts = accounts(&maintenance_metadata(), &maintenance_metadata());

    let outcome = filter_default_order(&accounts, datetime!(2026-12-10 03:00:00));

    assert!(outcome.connectors.is_empty());
    assert_eq!(
        skip_reasons(&outcome.skipped),
        vec![
            (PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance),
            (FAUXPAY, MaintenanceSkipReason::ScheduledMaintenance),
        ]
    );
}

#[test]
fn decide_connector_default_route_skips_maintenance_and_keeps_order() {
    let decision =
        decide_connector_after_eligibility(default_order(), default_order(), true, false, || {
            phonypay_in_maintenance(None, datetime!(2026-12-10 02:00:00))
        });

    assert_eq!(decision.scope, MaintenanceScope::Applies);
    assert_eq!(decision.now, Some(datetime!(2026-12-10 02:00:00)));
    assert_eq!(
        skip_reasons(&decision.skipped),
        vec![(PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance)]
    );
    assert_eq!(
        decision.into_connectors().expect("FauxPay remains"),
        vec![fauxpay()]
    );
}

#[test]
fn decide_connector_rule_without_survivors_falls_back_to_defaults_and_skips_maintenance() {
    // The rule chose FauxPay and eligibility rejected it in both parts, so the profile
    // defaults took over with only PhonyPay, which is in maintenance.
    let decision =
        decide_connector_after_eligibility(Vec::new(), vec![phonypay()], false, false, || {
            phonypay_in_maintenance(None, datetime!(2026-12-10 03:00:00))
        });
    assert_eq!(
        skip_reasons(&decision.skipped),
        vec![(PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance)]
    );
    assert_ir_39_without_connectors(decision);

    // When FauxPay is eligible in the default tail, PhonyPay is skipped and FauxPay is used.
    let decision =
        decide_connector_after_eligibility(Vec::new(), default_order(), false, false, || {
            phonypay_in_maintenance(None, datetime!(2026-12-10 03:00:00))
        });
    assert_eq!(decision.scope, MaintenanceScope::Applies);
    assert_eq!(
        decision.into_connectors().expect("FauxPay remains"),
        vec![fauxpay()]
    );
}

#[test]
fn decide_connector_surviving_rule_keeps_original_order_and_is_not_filtered() {
    // The rule ordered FauxPay before PhonyPay; both survived, so the default tail adds nothing.
    let decision = decide_connector_after_eligibility(
        vec![fauxpay(), phonypay()],
        default_order(),
        false,
        false,
        inputs_must_not_load,
    );
    assert_eq!(
        decision.scope,
        MaintenanceScope::NotApplicable(ScopeExclusion::RuleSurvivors)
    );
    assert!(decision.skipped.is_empty());
    assert_eq!(decision.now, None);
    assert_eq!(
        decision
            .into_connectors()
            .expect("rule list is returned unchanged"),
        vec![fauxpay(), phonypay()]
    );

    // Only FauxPay survived: the default tail follows it and is not filtered either.
    let decision = decide_connector_after_eligibility(
        vec![fauxpay()],
        default_order(),
        false,
        false,
        inputs_must_not_load,
    );
    assert_eq!(
        decision
            .into_connectors()
            .expect("rule list is returned unchanged"),
        vec![fauxpay(), phonypay()]
    );
}

#[test]
fn straight_through_is_never_filtered_even_after_falling_back_to_defaults() {
    for source in [
        FinalListSource::from_eligibility(true, 0),
        FinalListSource::from_eligibility(false, 0),
        FinalListSource::from_eligibility(false, 1),
        FinalListSource::EligibilityFallback,
        FinalListSource::AccountsUnavailableFallback,
        FinalListSource::WithoutEligibility,
    ] {
        let decision = apply_after_eligibility(true, source, default_order(), inputs_must_not_load);
        assert_eq!(
            decision.scope,
            MaintenanceScope::NotApplicable(ScopeExclusion::StraightThrough),
            "{source:?}"
        );
        assert_eq!(
            decision.into_connectors().expect("list is unchanged"),
            default_order()
        );
    }
}

#[test]
fn phonypay_only_allowlist_in_maintenance_returns_ir_39_on_both_paths() {
    let allowed = || Some(vec![PHONYPAY]);

    // decide_connector: FauxPay is in the default order but is not substituted.
    let decision =
        decide_connector_after_eligibility(default_order(), default_order(), true, false, || {
            phonypay_in_maintenance(allowed(), datetime!(2026-12-10 03:00:00))
        });
    assert_eq!(
        skip_reasons(&decision.skipped),
        vec![(PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance)]
    );
    assert_ir_39_without_connectors(decision);

    // Direct fallback in choose_connector: same result.
    let decision = apply_direct_fallback(&fresh_direct_fallback(), default_order(), || {
        phonypay_in_maintenance(allowed(), datetime!(2026-12-10 03:00:00))
    });
    assert_eq!(
        skip_reasons(&decision.skipped),
        vec![(PHONYPAY, MaintenanceSkipReason::ScheduledMaintenance)]
    );
    assert_ir_39_without_connectors(decision);

    // After the window ends, PhonyPay is routed on both paths.
    let decision =
        decide_connector_after_eligibility(default_order(), default_order(), true, false, || {
            phonypay_in_maintenance(allowed(), datetime!(2026-12-10 04:00:00))
        });
    assert_eq!(
        decision.into_connectors().expect("PhonyPay remains"),
        vec![phonypay()]
    );
    let decision = apply_direct_fallback(&fresh_direct_fallback(), default_order(), || {
        phonypay_in_maintenance(allowed(), datetime!(2026-12-10 04:00:00))
    });
    assert_eq!(
        decision.into_connectors().expect("PhonyPay remains"),
        vec![phonypay()]
    );
}

#[test]
fn direct_fallback_filters_only_fresh_default_route_payments() {
    let decision = apply_direct_fallback(&fresh_direct_fallback(), default_order(), || {
        phonypay_in_maintenance(None, datetime!(2026-12-10 02:00:00))
    });
    assert_eq!(decision.scope, MaintenanceScope::Applies);
    assert_eq!(
        decision.into_connectors().expect("FauxPay remains"),
        vec![fauxpay()]
    );

    let out_of_scope = [
        (
            DirectFallbackContext {
                connector_choice: ConnectorChoiceKind::StraightThrough,
                ..fresh_direct_fallback()
            },
            ScopeExclusion::StraightThrough,
        ),
        (
            DirectFallbackContext {
                stored_routing: readable(true, false),
                ..fresh_direct_fallback()
            },
            ScopeExclusion::StraightThrough,
        ),
        (
            DirectFallbackContext {
                stored_routing: readable(false, true),
                ..fresh_direct_fallback()
            },
            ScopeExclusion::NotFresh,
        ),
        (
            DirectFallbackContext {
                attempt_has_connector: true,
                ..fresh_direct_fallback()
            },
            ScopeExclusion::NotFresh,
        ),
        (
            DirectFallbackContext {
                has_mandate_connector: true,
                ..fresh_direct_fallback()
            },
            ScopeExclusion::NotFresh,
        ),
        (
            DirectFallbackContext {
                will_call_connector: false,
                ..fresh_direct_fallback()
            },
            ScopeExclusion::NotFresh,
        ),
        (
            DirectFallbackContext {
                connector_choice: ConnectorChoiceKind::SessionMultiple,
                ..fresh_direct_fallback()
            },
            ScopeExclusion::NotDefaultOrder,
        ),
    ];
    for (context, exclusion) in out_of_scope {
        let decision = apply_direct_fallback(&context, default_order(), inputs_must_not_load);
        assert_eq!(
            decision.scope,
            MaintenanceScope::NotApplicable(exclusion),
            "{context:?}"
        );
        assert_eq!(
            decision.into_connectors().expect("list is unchanged"),
            default_order()
        );
    }
}

#[test]
fn direct_fallback_rejects_unreadable_stored_routing_before_any_connector_call() {
    // The fallback reads stored routing info first; maintenance and the connector call follow
    // only if that succeeds. Unreadable info must stop it with the normal path's error.
    let stored_routing = StoredRouting::from_attempt(Some(json!("not routing info")), None);
    let result = stored_routing.map(|stored_routing| {
        let context = DirectFallbackContext {
            stored_routing,
            ..fresh_direct_fallback()
        };
        apply_direct_fallback(&context, default_order(), || {
            panic!("unreadable routing info must stop the fallback before maintenance")
        })
    });

    let error = result.expect_err("unreadable stored routing info must fail");
    assert!(matches!(
        error.current_context(),
        ApiErrorResponse::InternalServerError
    ));
    assert_eq!(error.current_context().error_code(), "HE_00");

    // Readable info with no straight-through algorithm or pre-routing result stays in scope.
    let stored_routing = StoredRouting::from_attempt(
        Some(json!({ "algorithm": null, "pre_routing_results": null })),
        Some(PaymentMethodType::Credit),
    )
    .expect("readable stored routing info");
    assert_eq!(stored_routing, readable(false, false));
}

#[test]
fn unavailable_account_data_fails_closed_on_both_paths() {
    let expected = [
        (
            PHONYPAY,
            MaintenanceSkipReason::MerchantConnectorAccountsUnavailable,
        ),
        (
            FAUXPAY,
            MaintenanceSkipReason::MerchantConnectorAccountsUnavailable,
        ),
    ];

    let decision = apply_after_eligibility(
        false,
        FinalListSource::AccountsUnavailableFallback,
        default_order(),
        accounts_unavailable,
    );
    assert_eq!(skip_reasons(&decision.skipped), expected);
    assert_ir_39_without_connectors(decision);

    let decision = apply_direct_fallback(
        &fresh_direct_fallback(),
        default_order(),
        accounts_unavailable,
    );
    assert_eq!(skip_reasons(&decision.skipped), expected);
    assert_ir_39_without_connectors(decision);
}
