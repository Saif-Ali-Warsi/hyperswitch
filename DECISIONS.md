# Decisions: scheduled maintenance for v1 payment routing

Branch `feature/scheduled-maintenance`. The rule is specified in `SPEC.md`; this page records why it looks the way it does.

## What we built

- **Configuration.** Each merchant connector account (MCA) can have one optional window under `metadata.scheduled_maintenance` (`start`, `end`). Create and update reject it with `IR_06` unless both bounds are RFC 3339 UTC timestamps and `start < end`.
- **Routing rule.** For fresh v1 payments whose final connector list came from the profile default order, an MCA is skipped while `start <= now < end`. This covers payments with no routing rule, and rule-routed payments where no rule candidate survived eligibility. The remaining connectors keep their order, and each skip is logged with `reason=scheduled_maintenance`. If nothing remains, routing returns `IR_39` before any connector is called.
- **One filter, two paths.** `decide_connector` and the defensive fallback in `choose_connector` call the same code in `payments/routing/maintenance.rs`. If the fallback cannot parse the attempt's stored routing info, it returns the same internal error as the normal path (`HE_00`) instead of routing.
- **Tests.**
  - 12 unit tests: four fixed-time window cases (before start, exact start, exact end, both accounts in maintenance), plus tests for both paths.
  - 1 test through the payments API: PhonyPay-only payment during maintenance gives `IR_39` and zero PhonyPay or FauxPay calls, with a positive control after the window ends.

## Why these choices

- **Per MCA, not per profile or connector.** Maintenance belongs to one account and its credentials. Routing candidates are already MCA ids, and the active-MCA list routing loads already includes `metadata`. So there is no migration and no extra query. A per-connector switch would also take down a merchant's other accounts on the same processor.
- **`start <= now < end` in UTC.** Half-open windows chain without gaps or overlaps: a payment at exactly `end` is routed again. UTC-only bounds remove time-zone and DST ambiguity, and validation rejects non-UTC offsets. The clock is read once per decision through `common_utils::date_time::now`, so every candidate is judged at the same instant and the read can be replayed.
- **The caller's allowlist wins.** The request's `connector` list limits which processors may take the payment. Maintenance only removes connectors; it never substitutes one outside that list. So a PhonyPay-only payment during PhonyPay's maintenance gets `IR_39`, not FauxPay. This also closes an older gap: the eligibility-error fallback ignored the allowlist. That is fixed only for in-scope lists; straight-through behaviour is unchanged.

## Trade-off: account data cannot be loaded

If the active-MCA fetch fails, no window can be checked. We fail closed: every candidate is dropped and the payment gets `IR_39`. The same applies to a candidate with no MCA id, an inactive MCA, or an unparseable stored window. The cost is availability: a transient database error now fails default-route payments that previously fell back to the profile defaults. We accepted that because the alternative can send a payment to a provider during its maintenance. Straight-through payments keep the old behaviour.

## What we skipped, and why

- **Lists where a rule candidate survived, straight-through, pre-determined and pre-routed connectors.** A rule or straight-through choice is explicit merchant intent, and the spec limits the rule to the default order.
- **v2 routing, session-token routing and payouts.** Out of scope.
- **More than one window, recurring windows, and dashboard or API fields beyond the metadata key.** They would need schema and UI work; one optional window covers the requirement.
- **Tests SPEC.md lists but we have not written:**
  - admin validation (the `IR_06` cases);
  - exactly one log per skip;
  - eligibility-fallback drops for a missing MCA id or an inactive MCA;
  - an invalid stored window.
- **SPEC.md is behind the code.** `IR_39` now fails in `decide_connector` instead of `plan_payment_execution_after_routing` (same code), and unreadable stored routing info now fails with `HE_00`. SPEC.md describes neither change.

## What is observed and what is still unverified

- **Observed, from CI logs you shared:**
  - The formatting check failed on `c4fbd1ad1`. Its diff was applied in `05d64cc68`.
  - A later hosted run failed in `AppState::with_storage`, before any payment, with "Primary experiment fetch failed and no fallback configured supporting experiments".
- **Not observed:** any passing run of formatting, clippy, the unit tests or the API test, or any demo. The code has never been compiled or run on this machine, which has no Rust toolchain.
- **Unverified fix:** the seeded Superposition service for the API test, copied from the Cypress jobs, is uncommitted and has not run.
- **Assumed but untested:**
  - that the in-memory store supports the whole confirm flow;
  - that the dummy-connector accounts pass constraint-graph eligibility (the positive control is there to catch this);
  - that the code added after the formatting log is already rustfmt-clean.

## With another four hours

1. Commit and push the Superposition fix. Get the formatting check, clippy, the unit tests and the API test passing, including the positive control, and read each log.
2. Write the four missing tests listed above.
3. Update SPEC.md for the `IR_39` location and the `HE_00` decision.
4. Run the SPEC.md §9 demo against the local Docker setup and record the actual responses and skip logs.
