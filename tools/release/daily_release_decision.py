"""Daily release policy only. No clock, Git, scheduler or dispatch access."""
from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from typing import TYPE_CHECKING, Mapping, Sequence

if TYPE_CHECKING:
    from .plan_release import ReleasePlan


BEIJING = timezone(timedelta(hours=8))
BUILD_WINDOW_START = timedelta(hours=23, minutes=30)


@dataclass(frozen=True)
class Publication:
    at: datetime
    formal: bool
    downloadable: bool
    covered: frozenset[str] | None


@dataclass(frozen=True)
class Decision:
    action: str
    reason: str
    pending: frozenset[str] = frozenset()


def _aware(value: datetime) -> bool:
    return isinstance(value, datetime) and value.utcoffset() is not None


def decide(*, now: datetime, plan: ReleasePlan, products: Mapping[str, datetime],
           checks: bool | None, chain: str, publications: Sequence[Publication] | None,
           unblocked: bool = False) -> Decision:
    """Evaluate one coherent snapshot, not a lock or authorization to dispatch.

    products maps product IDs to original main arrival times. Supply the existing
    batch plan for outstanding changes, including all applicable guards. Provide
    today's publications and any earlier ones covering candidate IDs. Only use
    'absent' after checking tags and runs under the caller's concurrency guard.
    unblocked denotes a verified transition after a previous block.
    """
    if plan is None:
        return Decision('verify', 'missing-plan')
    if plan.hold or plan.invalid_urgency:
        return Decision('block', 'guarded-batch')
    if checks is False:
        return Decision('block', 'failed-checks')
    if chain in {'requested', 'waiting', 'pending', 'queued', 'in_progress',
                 'tagged', 'failed', 'cancelled'}:
        return Decision('follow', chain)
    if chain != 'absent' or publications is None or products is None or not _aware(now):
        return Decision('verify', 'incomplete-snapshot')

    local = now.astimezone(BEIJING)
    covered = set()
    published_today = False
    for release in publications:
        if (release.formal is not True or release.downloadable is not True
                or release.covered is None or not _aware(release.at) or release.at > now):
            return Decision('verify', 'publication-evidence')
        published_today |= release.at.astimezone(BEIJING).date() == local.date()
        for key in release.covered:
            if key in products:
                if not _aware(products[key]) or products[key] > release.at:
                    return Decision('verify', 'inconsistent-coverage')
                covered.add(key)

    pending = frozenset(products).difference(covered)
    if not pending:
        if covered:
            return Decision('covered', 'published-artifacts')
        if plan.slot == 'none':
            return Decision('empty', 'no-products')
        return Decision('verify', 'missing-products')
    if plan.skip or plan.slot == 'none' or checks is not True:
        return Decision('verify', 'batch-evidence', pending)
    if any(not key or not _aware(products[key]) or products[key] > now for key in pending):
        return Decision('verify', 'arrival-evidence', pending)

    first = min(products[key].astimezone(BEIJING) for key in pending)
    morning = local.replace(hour=9, minute=0, second=0, microsecond=0)
    if plan.immediate:
        return Decision('start', 'immediate', pending)
    if local - first >= BUILD_WINDOW_START:
        return Decision('start', 'build-window', pending)
    if unblocked:
        return Decision('start', 'cleared', pending)
    if not published_today:
        if local.hour >= 22:
            return Decision('start', 'evening', pending)
        if first <= morning and local >= morning:
            if local < morning + timedelta(minutes=1):
                return Decision('start', 'morning', pending)
            if local >= morning + timedelta(minutes=10):
                return Decision('start', 'missing-run', pending)
    return Decision('wait', 'next-cycle', pending)
