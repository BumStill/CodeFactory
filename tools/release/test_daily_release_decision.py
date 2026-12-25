"""CF-DOT-036W: fixed clocks, no workflow or Git calls."""
import unittest
from dataclasses import replace
from datetime import datetime, timedelta, timezone

if __package__:
    from .plan_release import ReleasePlan
    from .daily_release_decision import decide, Publication
else:
    from plan_release import ReleasePlan
    from daily_release_decision import decide, Publication


MORNING = datetime(2026, 1, 1, 1, tzinfo=timezone.utc)
PLAN = ReleasePlan('patch', False, '', 0, 0, 0)
FIRST = MORNING - timedelta(minutes=5)


def check(minutes=0, **changes):
    inputs = dict(now=MORNING + timedelta(minutes=minutes), plan=PLAN,
                  products={'a': FIRST}, checks=True, chain='absent', publications=())
    return decide(**{**inputs, **changes})


class DailyDecisionTest(unittest.TestCase):
    def test_morning(self):
        for minute, action in [(-1, 'wait'), (0, 'start'), (9, 'wait'), (10, 'start')]:
            self.assertEqual(check(minute).action, action)
        self.assertEqual(check(10).reason, 'missing-run')

    def test_late_arrivals(self):
        later = {'b': MORNING + timedelta(minutes=1)}
        for minute in (10, 779):
            self.assertEqual(check(minute, products=later).action, 'wait')
        self.assertEqual(check(780, products=later).action, 'start')
        self.assertEqual(check(781, products={'c': MORNING + timedelta(minutes=781)}).action, 'start')
        self.assertEqual(check(900, products=later).action, 'wait')  # midnight

    def test_oldest_survives_new_merge_and_date_change(self):
        products = {'new': FIRST, 'old': MORNING - timedelta(hours=24)}
        products['new'] = MORNING - timedelta(hours=1)
        self.assertEqual(check(-31, products=products).action, 'wait')
        self.assertEqual(check(-30, products=products).reason, 'build-window')
        self.assertEqual(check(-30, products=products).action, 'start')

    def test_guards_and_empty(self):
        urgent = replace(PLAN, immediate=1)
        self.assertEqual(check(-1, plan=urgent).action, 'start')
        for plan in (replace(urgent, hold=1), replace(urgent, invalid_urgency=1)):
            self.assertEqual(check(plan=plan).action, 'block')
        self.assertEqual(check(plan=replace(PLAN, slot='none', skip=True), products={}).action, 'empty')
        self.assertEqual(check(checks=False).action, 'block')
        for missing in (dict(checks=None), dict(products={}), dict(chain='unknown'),
                        dict(publications=None), dict(products={'a': FIRST.replace(tzinfo=None)})):
            self.assertEqual(check(**missing).action, 'verify')

    def test_never_start_another_chain(self):
        for state in ('queued', 'in_progress', 'tagged', 'failed'):
            for minute in (0, 10, 780):
                self.assertEqual(check(minute, chain=state).action, 'follow')

    def test_formal_artifact_and_actual_coverage(self):
        release = Publication(MORNING, True, True, frozenset({'a'}))
        for partial in (replace(release, formal=False), replace(release, downloadable=False),
                        replace(release, covered=None)):
            self.assertEqual(check(10, publications=(partial,)).action, 'verify')
        self.assertEqual(check(10, publications=(release,)).action, 'covered')
        products = {'a': FIRST, 'b': MORNING + timedelta(minutes=1)}
        result = check(780, products=products, publications=(release,))
        self.assertEqual((result.action, result.pending), ('wait', frozenset({'b'})))
        self.assertEqual(check(1440, products=products, publications=(release,)).action, 'start')
        self.assertEqual(check(780, products=products, publications=(release,),
                               plan=replace(PLAN, immediate=1)).action, 'start')


if __name__ == '__main__':
    unittest.main()
