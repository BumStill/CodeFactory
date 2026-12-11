# M301: provider out of balance (402) is shown to users as "connection error" and retried indefinitely

## Live case (2026-11-27 12:47, v1.133.0, verified read-only)
- `model_route_attempts`:
  - deepseek returns `failure_code=QUOTA_EXCEEDED, provider_status=402, Insufficient Balance`;
  - openai is `DAILY_BUDGET_EXHAUSTED`;
  - openrouter is `CREDENTIAL_UNAVAILABLE`;
  - chatgpt is `subscription_quota_cap` 70%.
- But the session waiting reason (`thin_session_state.waiting_for`) and the UI show "DeepSeek connection error, retrying in 2 minutes (attempt 2)" and "openai connection error". Every 2 minutes, again and again.
- The user cannot tell this is an "out of balance / out of quota" problem that needs a top-up. The session sits in a limbo state, which violates the "no limbo states" principle.

## Spec (place at `docs/specs/feature-specs/m301-provider-exhaustion-wording.md`)
- R1: The waiting reason and UI copy are derived from the real failure category:
  - "Balance insufficient (top-up required)" for 402 / Insufficient Balance;
  - "Today's budget used up, resets at X";
  - "Not configured";
  - "Subscription quota reached, resets at X".
  - Only network-layer errors may say "connection error".
- R2: Balance insufficient and not-configured are **not** retried on a fixed 2-minute timer:
  - mark the endpoint unavailable until configuration/balance changes (detected by a cheap balance query or a configuration change event), or use long-interval probing (≥30 minutes);
  - the budget and subscription categories wait until their reset time.
- R3: When every endpoint is unavailable, the session shows one plain-language summary: what is used up, when it recovers, and what the user can do. This must not expose internal fields.

## Tests (red first)
- Using this live shape, the four kinds of failure each produce the correct wording and retry cadence.
- A network timeout still says "connection error" and retries quickly.

## Constraints and delivery
- Same as the template.
- Include the line `Release-Urgency: immediate`.
