# SPDX-License-Identifier: Apache-2.0
"""Read-only before/after M328 usage observation; emits aggregates only."""
import argparse
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import sqlite3


def report(db, start, end):
    rows = db.execute("""
        SELECT session_id, COUNT(DISTINCT model), COUNT(*),
               SUM(lower(endpoint) = 'openai' OR lower(endpoint) LIKE 'openai-%'),
               SUM(MAX(0, MIN(cached_tokens, input_tokens))), SUM(input_tokens)
        FROM model_usage_events
        WHERE source = 'provider_usage' AND surface = 'interactive'
          AND julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)
        GROUP BY session_id
    """, (start.isoformat(), end.isoformat())).fetchall()
    switched = sum(row[1] > 1 for row in rows)
    cached, inputs = (sum(row[i] for row in rows) for i in (4, 5))
    return dict(sessions=len(rows), switched_model=switched,
                switch_rate=switched / len(rows) if rows else None,
                requests=sum(row[2] for row in rows), openai_api_requests=sum(row[3] for row in rows),
                cached_tokens=cached, input_tokens=inputs, cache_hit_rate=cached / inputs if inputs else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('database', type=Path)
    parser.add_argument('installed_at', type=datetime.fromisoformat)
    args = parser.parse_args()
    cut = args.installed_at
    day = timedelta(days=1)
    if cut.tzinfo is None or datetime.now(timezone.utc) < cut + day:
        parser.error('requires a timezone-aware installation timestamp and a completed 24-hour window')
    with sqlite3.connect(args.database.resolve().as_uri() + '?mode=ro', uri=True) as db:
        print(json.dumps(dict(before=report(db, cut - day, cut), after=report(db, cut, cut + day)), indent=2))


if __name__ == '__main__':
    main()
