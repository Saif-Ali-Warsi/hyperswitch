# SPEC: Skip merchant connector accounts during a scheduled maintenance window (v1 payments routing)

## 1. Rule

A merchant connector account (MCA) can have one optional maintenance window, stored at `metadata.scheduled_maintenance`. During v1 routing of a fresh payment whose connector list comes from the profile default order, an MCA is skipped when:

```
start <= now < end        (UTC; the window is half-open)
```

- **Order is preserved.** Removing an MCA never reorders the others, and the filter never adds a connector.
- **Every skip is logged** with `reason=scheduled_maintenance`.
- **If no connector remains**, routing returns the existing `IncorrectPaymentMethodConfiguration` (`IR_39`) error before any provider is called.
- **Fail closed.** If routing cannot confirm that a candidate is outside a window, the candidate is dropped and is never sent to a provider (§6).

All code references are to `crates/router/src/core/` unless the path says otherwise.

## 2. Configuration: `metadata.scheduled_maintenance`

### Shape

```json
{
  "metadata": {
    "scheduled_maintenance": {
      "start": "2026-12-10T02:00:00Z",
      "end":   "2026-12-10T04:00:00Z"
    }
  }
}
```

- The key is optional, and an MCA has at most one window.
- The window lives inside the MCA's existing `metadata` JSON (`MerchantConnectorAccountWithoutEncrypted.metadata`, `hyperswitch_domain_models/src/merchant_connector_account.rs:647`). No schema migration is needed. The list routing already loads (step 5 in §3) includes `metadata`, so routing can read the window without an extra query.
- Define one shared type, `ScheduledMaintenanceWindow { start, end }`, with `#[serde(deny_unknown_fields)]`. Admin validation (below) and routing (§5) use the same parser.
- `api_models::payments::ConnectorMetadata` (`api_models/src/payments.rs:10977`) does not deny unknown fields. Existing metadata parsing for connectors therefore ignores the new key.

### Validation on create and update

Validation runs in `create_connector` (`admin.rs:2774`, next to `validate_apple_pay_certificates_in_mca_metadata` at `admin.rs:2825`) and in `update_connector` (`admin.rs:3098`, before `create_domain_model_from_request` at `admin.rs:3143`). On update it runs only when the request includes `metadata`.

When `metadata.scheduled_maintenance` is present, the request is rejected with `ApiErrorResponse::InvalidRequestData` (`IR_06`) unless all of these hold:

| Check | Rejected example | Error message |
|---|---|---|
| The value is an object with exactly `start` and `end` | `null`, `"2026-12-10"`, `{ "start": … }`, an extra field | `metadata.scheduled_maintenance must be an object with start and end` |
| `start` is an RFC 3339 timestamp with a UTC offset (`Z` or `+00:00`) | `"2026-12-10T02:00:00"`, `"2026-12-10T07:30:00+05:30"` | `metadata.scheduled_maintenance.start must be an RFC 3339 UTC timestamp` |
| `end` passes the same check | as above | `metadata.scheduled_maintenance.end must be an RFC 3339 UTC timestamp` |
| `start < end` | `start == end`, or `start > end` | `metadata.scheduled_maintenance.start must be earlier than end` |

- A window in the past is allowed. It simply never matches.
- On update, `metadata` replaces the stored object (`metadata: self.metadata`). To remove a window, send `metadata` without the key. To keep it, resend it alongside the other keys.
- After a successful update, `update_connector` already clears the cgraph and routing caches (`admin.rs:3175` onward). No new cache invalidation is needed.

## 3. How a fresh confirmed payment uses the profile default order today

| # | Step | Location | What happens |
|---|------|----------|--------------|
| 1 | Entry | `payments_operation_core` (v1, `payments.rs:792`) → `choose_connector` (`payments.rs:969`) | For create and confirm, the caller's allowed connectors (`eligible_connectors`) are the request's `connector` field (`routes/payments.rs:3020`, `api_models/src/payments.rs:1307`). |
| 2 | Load the default order | `payments.rs:12091` → `routing/helpers.rs:80` `get_merchant_default_config` | Reads the profile's ordered `Vec<RoutableConnectorChoice>` (the fallback config). Entries added on MCA create include the MCA id (`admin.rs:1787-1791`). |
| 3 | Decide | `payments.rs:12158` → `perform_routing_for_connector_selection` (`12444`) → `decide_connector` (`12730`) | |
| 4 | Not pre-decided | `payments.rs:12753-12797` | A fresh attempt has no connector and no pre-routing result, so routing continues. |
| 5 | Load active MCAs | `payments.rs:12874-12886` → `payments/routing.rs:4483` | Today only `.get_ids()` is kept. |
| 6 | Default order chosen | `static_dynamic_routing_v1_for_payments` (`payments.rs:14010`) → `perform_static_routing_locally` (`payments/routing.rs:851`) | With no algorithm, or when the algorithm returns nothing, `resolve_or_fallback_with_approach` (`payments/routing.rs:741`) returns the fallback config with `RoutingApproach::DefaultFallback`. If static routing errors, `fallback_outcome` (`payments.rs:12844`) is used, also with `DefaultFallback`. |
| 7 | Eligibility | `payments.rs:12922-12968` → `perform_eligibility_analysis_with_fallback` (`payments/routing.rs:2837`) | `filter_connector_choices` (`payments/routing.rs:2557`) keeps list order. It drops choices with no MCA id, choices whose MCA is not active, choices not in `eligible_connectors`, and choices that fail the constraint graph. |
| 8 | **Eligibility finishes** | `payments.rs:12968` | `final_connectors` is fixed. |
| 9 | **First provider selected** | `plan_payment_execution_after_routing` (`payments.rs:13005`) | Every arm takes `first()` and returns `IncorrectPaymentMethodConfiguration` when the list is empty: the default arm at `13112-13116`, the PPT-mandate arm at `13065-13084`, and the token-MIT arm at `13183-13186`. |
| 10 | Provider call | `payments.rs:1389-1403` | Calls the first entry. The rest are kept for retries. Debit routing (`payments.rs:1029`) only filters or expands the list it receives (`debit_routing.rs:544-644`); it never adds an MCA back. |

## 4. Scope: fresh v1 default-route payments only

Maintenance filtering applies only when all three conditions hold:

1. **The payment is fresh.** It is a v1 payment and its attempt has no connector yet (§4.1).
2. **It is not straight-through.** This holds even if straight-through routing errored or later fell back (§4.2).
3. **After eligibility, the final list came from the profile default order** (§4.3).

The scope decision is a value computed once per routing decision:

```text
enum MaintenanceScope { Applies, NotApplicable(ScopeExclusion) }
enum ScopeExclusion { NotFresh, StraightThrough, RuleSurvivors, NotDefaultOrder }
```

The filter in §5 runs only for `Applies`. For every other value, routing behaves exactly as it does today: no filtering, no skip logs, and no changes to allowed connectors.

### 4.1 Fresh

In `decide_connector`, the payment is fresh when routing gets past the early returns at `payments.rs:12753-12797`:

- `try_get_attempt_connector` found no `payment_attempt.connector` (`payments/routing.rs:1229`);
- `try_get_mandate_connector` found no mandate connector (`payments/routing.rs:1267`);
- `try_pre_routing_connectors` returned nothing (`payments/routing.rs:1442`).

Those early returns already exit `decide_connector`, so every list that reaches the filter point is fresh. The direct fallback is different: it skips these checks, so it repeats them explicitly (§4.4).

### 4.2 Straight-through is always excluded

`decide_connector` already computes `has_straight_through_routing` (`payments.rs:12850`). It is true when either of these is present:

- the request carried a straight-through algorithm (`request_straight_through`, which is `ConnectorChoice::StraightThrough` at `payments.rs:12139`);
- the attempt stored one (`routing_data.routing_info.algorithm`, `payments.rs:12829-12838`).

When it is true, the scope is `NotApplicable(StraightThrough)`. That holds in every case below, including when the final list actually contains profile defaults:

| Straight-through case | Where | Scope |
|---|---|---|
| Straight-through succeeds, eligibility not required | `payments.rs:12967` (`_ => connectors`) | excluded |
| Straight-through succeeds and eligibility runs | `payments.rs:12926` | excluded |
| Straight-through errors, so `fallback_outcome` (the profile defaults) is used | `payments.rs:12919-12920` | **excluded** |
| Eligibility errors, so the code falls back to `fallback_config` | `payments.rs:12965` | **excluded** |
| Active-MCA fetch fails, so `get_eligibility_fallback_config` is used | `payments.rs:12937-12953` | **excluded** |
| Eligibility leaves no straight-through survivors, so the appended defaults take over | `payments/routing.rs:2919-2928` | **excluded** |

### 4.3 Tracking where the final list came from

The question is where the list *after eligibility* came from, not which routing approach was attempted. Today `perform_eligibility_analysis_with_fallback` (`payments/routing.rs:2837-2934`) builds its result in two parts:

1. **route survivors:** `perform_eligibility_analysis(chosen, …)`, which is the routed candidates that passed eligibility, in order;
2. **default tail:** `perform_fallback_routing(…)`, which is the eligible profile defaults that are not already in part 1, appended after it.

It returns only the merged `Vec`, so the caller cannot tell the two parts apart. Required change:

- Add a v1 variant that returns the two parts separately, for example `EligibilityOutcome { connectors, route_survivor_count }`.
- The existing function becomes a thin wrapper, so payouts and the other callers are unchanged.
- `decide_connector` calls the new variant and passes its existing `active_mca_ids`, so the internal MCA-fetch-failure branch (`payments/routing.rs:2861-2897`) is never reached from this path.

`decide_connector` then sets `final_source` as follows. The routed approach is the one returned at `payments.rs:12919`.

| Path to `final_connectors` | Routed approach | Route survivors | `final_source` | Scope |
|---|---|---|---|---|
| Eligibility ran (`payments.rs:12926`) | `DefaultFallback`: no algorithm, the algorithm returned nothing, or static/dynamic routing errored and `fallback_outcome` was used | any | `DefaultOrder`: the routed candidates *were* the profile defaults, so the tail adds nothing | **Applies** |
| Eligibility ran | a rule (static algorithm, hybrid or Decision Engine, preferred connector) | **0** | `DefaultOrder`: every entry is from the default tail, because the defaults took over | **Applies** |
| Eligibility ran | a rule | **≥ 1** | `RuleSurvivors` | `NotApplicable(RuleSurvivors)`: the whole list, *including the default tail after the survivors*, is left as it is today |
| Eligibility errored, so `fallback_config` is used (`payments.rs:12955-12965`) | any non-straight-through approach | n/a | `DefaultOrder` | **Applies** |
| Active-MCA fetch failed, so `get_eligibility_fallback_config` is used (`payments.rs:12937-12953`) | any non-straight-through approach | n/a | `DefaultOrder` | **Applies**, and fails closed (§6) |
| Eligibility skipped (`payments.rs:12967`) | only reachable with straight-through | n/a | n/a | excluded by §4.2 |

Additional notes:

- **One decision per list.** The scope is decided for the whole list, never per entry. A rule-routed list keeps its default tail unfiltered. Filtering only the tail would make the feature's behaviour depend on how many rule candidates survived.
- **Logging.** Record the decision on the routing log line as `maintenance_scope=applies|not_fresh|straight_through|rule_survivors|not_default_order` so a demo can show why a list was or was not filtered.
- **`routing_approach` is not changed.** The value stored on the attempt (`payments.rs:12987`) stays as it is today. Nothing reports defaults taking over as a new approach.

### 4.4 The direct fallback in `choose_connector` uses the same check

The branch at `payments.rs:12204-12208` (§7) returns `fallback_config` without calling `decide_connector`. It therefore skips the early returns in §4.1, so it evaluates the scope directly:

| Condition | Source | If it fails |
|---|---|---|
| `connector_choice` is `ConnectorChoice::Decide` | `payments.rs:12071-12079` | `StraightThrough` (for `StraightThrough`) or `NotDefaultOrder` (for `SessionMultiple`) |
| `payment_attempt.straight_through_algorithm` has no `algorithm` | same field that `perform_routing_for_connector_selection` reads at `payments.rs:12478-12489` | `StraightThrough` |
| `payment_attempt.connector` is `None` and `get_mandate_connector()` is `None` | the §4.1 checks | `NotFresh` |
| No pre-routing result for the attempt's `payment_method_type` | `routing_info.pre_routing_results` | `NotFresh` |
| `should_call_connector(...)` is true | `payments.rs:12111` | `NotFresh`: no provider call follows, so the list is returned as it is today |

When all conditions hold, the list is `fallback_config`, so `final_source = DefaultOrder` and the scope is `Applies`. §7 then runs the shared filter. Otherwise this branch returns `Retryable(fallback_config)` unchanged, exactly as it does today.

## 5. Where the filter goes and what it does

**Location:** `decide_connector`, after the `final_connectors` match (`payments.rs:12968`) and before `log_connectors("eligibility", …)` (`payments.rs:12970`), only when the scope from §4 is `Applies`. An empty result then reaches the existing `IR_39` check in step 9. Keep the MCA list from step 5 (the accounts, not only `.get_ids()`) so each window can be looked up.

```text
let now = common_utils::date_time::now();                 // read once per decision; UTC
final_connectors = restrict_to_allowed(final_connectors, eligible_connectors);  // §8
final_connectors.retain(|choice| match classify(choice, &active_mcas, now) {
    Keep                    => true,
    Skip(reason, details)   => { log_skip(choice, reason, details, now); false }
});
```

`classify` decides each choice in order. The first matching row wins:

| Condition | Result | `reason` | Log level |
|---|---|---|---|
| Active MCA data could not be loaded | drop | `merchant_connector_accounts_unavailable` | `error` (once per decision) |
| `merchant_connector_id` is `None` | drop | `missing_merchant_connector_id` | `warn` |
| The id is not in the loaded active-MCA list | drop | `merchant_connector_account_not_active` | `warn` |
| `metadata.scheduled_maintenance` is present but does not parse as a valid window | drop | `invalid_scheduled_maintenance` | `error` |
| Valid window and `start <= now < end` | drop | **`scheduled_maintenance`** | `info` |
| No window, or `now` is outside it | keep | n/a | n/a |

Every skip log carries `reason`, `connector`, `merchant_connector_id` (when present), `profile_id`, and `payment_id`. A `scheduled_maintenance` skip also logs `window_start`, `window_end`, and `now`:

```text
logger::info!(
    reason = "scheduled_maintenance",
    connector = %choice.connector, merchant_connector_id = %mca_id,
    profile_id = %profile_id, payment_id = %payment_id,
    window_start = %w.start, window_end = %w.end, now = %now,
    "euclid: skipping merchant connector account"
);
```

After filtering, the existing `log_connectors("eligibility", …)` logs the list that remains.

## 6. Missing account data and missing account IDs

Both cases could let a payment reach a provider that is in maintenance, so both fail closed.

**Account data cannot be loaded.** This means the active-MCA fetch at step 5 failed (`payments.rs:12937`). Today this degrades to the fallback config *with no eligibility check*. No window can be read in that state. If the list were let through, a payment could go to PhonyPay during its window. Downstream also offers no protection: `call_connector_service_prerequisites` loads the MCA again but does not check a window.

- **Behaviour:** every candidate is dropped with `reason=merchant_connector_accounts_unavailable`, the list is empty, and the response is `IR_39`. No provider is called.
- **Trade-off:** today a transient DB error during the MCA fetch still lets default-order payments through. After this change, those payments fail with `IR_39`.
- **Which payments this affects:** a failed fetch always produces a list taken from the profile defaults (§4.3), so fresh payments fail closed whether or not they were routed by a rule. Straight-through payments are excluded (§4.2) and keep today's behaviour.

**A candidate has no MCA id.** On the normal eligibility path, `filter_connector_choices` already drops such choices (`payments/routing.rs:2567`). They survive only on the two eligibility-fallback branches and the direct fallback. Downstream, a missing id is resolved by `find_merchant_connector_account_by_profile_id_connector_name` (`payments/helpers.rs:5320`, the no-id branch). That lookup can return any MCA for the connector name, including one in maintenance, so routing cannot check the window of the account that would actually be used.

- **Behaviour:** drop the candidate with `reason=missing_merchant_connector_id`. This matches what the normal eligibility path already does.
- **Not in the active list:** a candidate whose id is not in the active-MCA list is dropped the same way. This covers disabled MCAs that the eligibility-error fallback passes through unchecked today.

## 7. The direct fallback in `choose_connector`

`payments.rs:12204-12208`: when `routing::make_dsl_input` returns `Err`, `choose_connector` skips `decide_connector` and returns `ConnectorCallType::Retryable(fallback_config)` directly.

**It is not reachable today.** The v1 `make_dsl_input` (`payments/routing.rs:374-707`) never returns an error: it has no `?` and no `Err`, and its one fallible parse (`routing_parameters` metadata, `payments/routing.rs:691-696`) ends in `.unwrap_or(None)`. Its signature returns `RoutingResult`, so the branch still compiles and could become reachable if someone adds a fallible step later.

If it did become reachable, today's code would:
- ignore the caller's allowed connectors (`eligible_connectors` is not used);
- skip MCA active-status checks and maintenance windows;
- on an empty fallback config, fail later in `get_connector_data` (`payments.rs:2964`) with `InternalServerError`, not `IR_39`.

**Required behaviour.** First run the scope check in §4.4. If the scope is not `Applies`, return `Retryable(fallback_config)` unchanged. If it is `Applies`, use the same helper as §5:
1. Restrict to allowed connectors (§8).
2. Load the active MCAs and apply `classify`, including the fail-closed rules in §6.
3. If the list is empty, return `IncorrectPaymentMethodConfiguration` here, so `IR_39` is returned before any provider call.
4. Otherwise return `Retryable(list)` in the original order.

## 8. Preserving the caller's allowed connectors

The allowed connectors are the request's `connector` list (`eligible_connectors`), a set of connector *names*. Installments narrow it further through `update_eligible_connectors_for_installments` (`payments/routing.rs:2672`).

- `restrict_to_allowed` keeps only choices whose `connector` is in that set, in their original order. If the set is `None`, nothing is restricted.
- It runs **before** the maintenance filter, on every in-scope source:
  - the eligibility success path, which already restricts;
  - the MCA-fetch-failure path, which already restricts through `get_eligibility_fallback_config`;
  - **the eligibility-error fallback at `payments.rs:12965`, which returns the unrestricted `fallback_config` today and must now be restricted;**
  - the direct fallback in §7.
- The maintenance filter never replaces a skipped connector with one outside the allowed set. When the allowed connectors are all skipped, the result is empty and the response is `IR_39`.

## 9. Worked example: PhonyPay first, FauxPay second

Profile default order:

```json
[
  { "connector": "phonypay", "merchant_connector_id": "mca_phony" },
  { "connector": "fauxpay",  "merchant_connector_id": "mca_faux"  }
]
```

`mca_phony` is configured with:

```json
{ "scheduled_maintenance": { "start": "2026-12-10T02:00:00Z", "end": "2026-12-10T04:00:00Z" } }
```

Both MCAs are enabled, eligible, and have no routing algorithm.

### Timing

| `now` (UTC) | PhonyPay in window? | After filtering | Provider called | Skip log |
|---|---|---|---|---|
| `01:59:59` | no (`now < start`) | `[PhonyPay, FauxPay]` | PhonyPay | none |
| `02:00:00` | **yes** (`start <= now`) | `[FauxPay]` | FauxPay | `reason=scheduled_maintenance`, `mca_phony` |
| `03:59:59.999` | **yes** | `[FauxPay]` | FauxPay | `reason=scheduled_maintenance`, `mca_phony` |
| `04:00:00` | no (`now == end`, end is exclusive) | `[PhonyPay, FauxPay]` | PhonyPay | none |

### Other scenarios (`now` is `03:00:00Z` unless stated)

| Scenario | After filtering | Result |
|---|---|---|
| Request has `"connector": ["phonypay"]` | allowed set leaves `[PhonyPay]`; maintenance leaves `[]` | **`IR_39`, no provider called.** FauxPay is not used as a substitute. |
| Request has `"connector": ["phonypay"]`, `now` = `04:00:00Z` | `[PhonyPay]` | PhonyPay |
| Only FauxPay has a window covering `now` | `[PhonyPay]` | PhonyPay. FauxPay is not used for retries. |
| Both MCAs are in a window | `[]` | `IR_39`, two `scheduled_maintenance` logs, no provider called |
| Active-MCA fetch fails | `[]` | `IR_39`, one `merchant_connector_accounts_unavailable` error log, no provider called |
| Eligibility errors, and the default config has PhonyPay without an MCA id | FauxPay only | FauxPay, plus a `missing_merchant_connector_id` log for PhonyPay |
| A routing algorithm returns `[PhonyPay]` | not filtered (out of scope, §4) | PhonyPay |

### Demo steps

1. Create the two MCAs. PhonyPay first puts it first in the profile default order.
2. `POST /account/{merchant_id}/connectors/{mca_phony}` with the `scheduled_maintenance` metadata above, using a window that covers the current time.
3. Confirm a payment. It routes to FauxPay, and the logs show `reason=scheduled_maintenance`.
4. Confirm a payment with `"connector": ["phonypay"]`. The response is `IR_39`, and the connector logs show no PhonyPay request.
5. Update the metadata again without `scheduled_maintenance`, then confirm a payment. It routes to PhonyPay.

## 10. Out of scope

- Pre-determined connectors (sync, capture, the external-3DS retry expansion), pre-routing results, lists produced by an algorithm, Decision Engine, or straight-through, v2 routing, session-token routing, and payouts.
- More than one window per MCA, recurring windows, and API or dashboard fields beyond the metadata key.

## 11. Acceptance tests

**Validation** (create and update):
1. A valid window is accepted, and the stored metadata still contains it.
2. Each row of the validation table in §2 returns `IR_06` with the listed message, on create and on update.
3. An update without `metadata` leaves an existing window unchanged.

**Routing:**

4. All four timing rows in §9 produce the listed list and provider.
5. `"connector": ["phonypay"]` with PhonyPay in its window returns `IR_39`, and the connector mock records zero calls.
6. Order is preserved: for `[A, B, C, D]` with B in a window, the result is `[A, C, D]`.
7. Exactly one `reason=scheduled_maintenance` log is emitted per skipped MCA, and none when nothing is skipped.
8. MCA fetch failure returns `IR_39` with zero provider calls.
9. On the eligibility-error fallback:
   - a no-id candidate is dropped;
   - an inactive MCA is dropped;
   - the allowed connectors are now enforced.
10. Invalid stored window data (written directly to the DB) drops that MCA with `reason=invalid_scheduled_maintenance`.
**Scope (§4).** Every case uses the setup from §9: the default order is `[PhonyPay, FauxPay]`, `now = 03:00:00Z`, and PhonyPay is in its window.

11. **A rule has no eligible survivors, so the profile defaults take over.**
    - Setup: the active routing algorithm returns `[FauxPay]`, and FauxPay's MCA does not enable the payment's method, so the constraint graph rejects it.
    - Eligibility result: route survivors = 0, and the default tail is `[PhonyPay]` (FauxPay is rejected there too).
    - Expected: `final_source = DefaultOrder`, scope `Applies`, PhonyPay skipped with `reason=scheduled_maintenance`, list `[]`, `IR_39`, and zero provider calls.
    - Variant: when FauxPay's MCA enables the method but its rule condition is not met, so the rule returns nothing (`DefaultFallback`), the result is `[FauxPay]` and FauxPay is called.
12. **A rule candidate survives, so the route stays outside this feature.**
    - Setup: the routing algorithm returns `[PhonyPay]`, and PhonyPay passes eligibility.
    - Expected: `final_source = RuleSurvivors`, scope `NotApplicable(RuleSurvivors)`, list `[PhonyPay, FauxPay]` (survivor plus default tail), PhonyPay is called, no `scheduled_maintenance` log, and `maintenance_scope=rule_survivors` is logged.
    - Variant: when the rule returns `[FauxPay]` and it survives, the list is `[FauxPay, PhonyPay]` and is *not* filtered. PhonyPay stays as a retry candidate.
13. **A straight-through request is excluded, including after fallback.** Request `routing` = straight-through `[PhonyPay]`:
    - (a) it succeeds;
    - (b) it errors, so `fallback_outcome` is used;
    - (c) eligibility errors, so `fallback_config` is used;
    - (d) eligibility leaves no straight-through survivors, so the default tail takes over.

    In every case: scope `NotApplicable(StraightThrough)`, no maintenance filtering, and today's routing result.
14. **A straight-through algorithm stored on the attempt** (`straight_through_algorithm.algorithm` set, request carries none) is excluded the same way as 13.
15. **No-algorithm default route:** all four timing rows in §9 apply, with `maintenance_scope=applies` logged.
16. **Direct fallback scope (§4.4)**, with `make_dsl_input` forced to `Err` through a test seam:
    - (a) `ConnectorChoice::Decide` on a fresh attempt: the allowed connectors are enforced, PhonyPay is skipped, and the result is `[FauxPay]`. With `"connector": ["phonypay"]` the result is `IR_39` and zero provider calls.
    - (b) `ConnectorChoice::StraightThrough`: `Retryable(fallback_config)` unchanged.
    - (c) a stored straight-through algorithm: unchanged.
    - (d) `payment_attempt.connector` already set: unchanged.
    - (e) `should_call_connector` false: unchanged.
17. **Unavailable account data:** behaviour stays as documented in §6. A failed MCA fetch on a fresh rule-routed or default-routed payment gives `IR_39`, zero provider calls, and one `merchant_connector_accounts_unavailable` log. The same failure on a straight-through payment keeps today's degrade-to-fallback behaviour.
