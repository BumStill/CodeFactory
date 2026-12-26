# SPDX-License-Identifier: Apache-2.0
"""028-R 隔离验收。验证回执续读约束，不连接已安装的应用或用户数据库。

在仓库根目录执行 python3 tools/verify/receipt_replay.py。
事件源使用仓库迁移。接收端仅为测试夹具，处理结果用计数代表。
"""
from contextlib import closing
import multiprocessing
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest


MIGRATION = (Path(__file__).resolve().parents[2] / "src-tauri" / "migrations"
             / "0007_unified_objective_control_plane.sql")
CRASH = 23


class SnapshotRequired(Exception):
    """源记录已丢失，需要从原任务与远端证据重建状态。"""


def consume(source, inbox, scope, fault=None):
    """仅重读这一工作项的保留记录。时间和 ID 只用于页内排序。"""
    with closing(sqlite3.connect(inbox.as_uri(), uri=True)) as db:
        db.execute("ATTACH DATABASE ? AS src", (source.as_uri() + "?mode=ro",))
        with db:
            db.execute("BEGIN")
            present = db.execute("SELECT 1 FROM src.objectives WHERE id=?", (scope,)).fetchone()
            gap = db.execute("""
                SELECT 1 FROM seen s WHERE s.scope=? AND NOT EXISTS (
                    SELECT 1 FROM src.objective_events e
                    WHERE e.objective_id=s.scope AND e.id=s.event AND e.revision=s.revision
                ) LIMIT 1
            """, (scope,)).fetchone()
            if not present or gap:
                raise SnapshotRequired
            rows = db.execute("""
                SELECT e.id, e.revision FROM src.objective_events e
                WHERE e.objective_id=? AND NOT EXISTS (
                    SELECT 1 FROM seen s WHERE s.scope=e.objective_id AND s.event=e.id
                )
                ORDER BY e.created_at, e.id LIMIT 100
            """, (scope,)).fetchall()
            for event, revision in rows:
                db.execute("INSERT INTO seen VALUES(?,?,?)", (scope, event, revision))
                if fault == "between":
                    os._exit(CRASH)
                changed = db.execute("UPDATE projection SET applied=applied+1 WHERE scope=?", (scope,))
                if changed.rowcount != 1:
                    raise SnapshotRequired
        if fault == "committed":
            os._exit(CRASH)
    return len(rows)


class ReceiptReplay(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.source = Path(tmp.name) / "events.db"
        self.inbox = Path(tmp.name) / "receiver.db"
        with closing(sqlite3.connect(self.source)) as db, db:
            db.executescript(MIGRATION.read_text(encoding="utf-8"))
            db.executemany("""
                INSERT INTO objectives(id,kind,status,decision_type,domain,requested_acceptance,
                                       created_at,updated_at)
                VALUES (?,'delivery','active','continue','chat','merged',1,1)
            """, [("one",), ("two",)])
        with closing(sqlite3.connect(self.inbox)) as db:
            db.executescript("""
                CREATE TABLE seen(scope TEXT, event TEXT, revision INTEGER,
                                  PRIMARY KEY(scope,event));
                CREATE TABLE projection(scope TEXT PRIMARY KEY, applied INTEGER);
                INSERT INTO projection VALUES ('one',0), ('two',0);
            """)

    def emit(self, event, scope="one", when=1000):
        with closing(sqlite3.connect(self.source)) as db, db:
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("""
                INSERT INTO objective_events(id,objective_id,revision,event_type,domain,created_at)
                SELECT ?,id,revision,'project_tests_v1',domain,? FROM objectives WHERE id=?
            """, (event, when, scope))

    def read(self, scope="one"):
        return consume(self.source, self.inbox, scope)

    def progress(self, scope="one"):
        with closing(sqlite3.connect(self.inbox)) as db:
            count = db.execute("SELECT applied FROM projection WHERE scope=?", (scope,)).fetchone()[0]
            keys = db.execute("SELECT event FROM seen WHERE scope=?", (scope,))
            return count, {row[0] for row in keys}

    def crash(self, fault):
        child = multiprocessing.get_context("spawn").Process(
            target=consume, args=(self.source, self.inbox, "one", fault))
        child.start()
        child.join(15)
        if child.is_alive():
            child.terminate()
            child.join(5)
            self.fail("receiver did not reach the requested interruption")
        self.assertEqual(child.exitcode, CRASH)

    def test_late_event_same_revision_and_millisecond(self):
        self.emit("z")
        self.crash("committed")
        self.emit("a")
        with closing(sqlite3.connect(self.source)) as db:
            # 同一毫秒后到的随机 ID 可以比已确认的小。
            for predicate in ("revision>1", "created_at>1000", "(created_at,id)>(1000,'z')"):
                lost = db.execute("SELECT id FROM objective_events WHERE " + predicate).fetchall()
                self.assertEqual(lost, [])
        self.assertEqual(self.read(), 1)
        self.assertEqual(self.progress(), (2, {"a", "z"}))
        for _ in range(5):
            self.assertEqual(self.read(), 0)

    def test_crash_between_ack_and_effect_rolls_back_both(self):
        self.emit("one-1")
        self.crash("between")
        self.assertEqual(self.progress(), (0, set()))
        self.assertEqual(self.read(), 1)
        self.assertEqual(self.read(), 0)
        self.assertEqual(self.progress(), (1, {"one-1"}))

    def test_retained_page_can_change_after_first_read(self):
        for i in range(101):
            self.emit(f"event-{i:03d}")
        self.emit("elsewhere", scope="two")
        self.assertEqual(self.read(), 100)
        self.emit("late", when=999)
        self.assertEqual(self.read(), 2)
        self.assertEqual(self.read(), 0)
        self.assertEqual(self.progress(), (102, {"late"} | {f"event-{i:03d}" for i in range(101)}))
        self.assertEqual(self.progress("two"), (0, set()))
        self.assertEqual(self.read("two"), 1)
        self.assertEqual(self.progress("two"), (1, {"elsewhere"}))

    def test_missing_receiver_does_not_acknowledge(self):
        self.emit("one-1")
        with closing(sqlite3.connect(self.inbox)) as db, db:
            db.execute("DELETE FROM projection WHERE scope='one'")
        with self.assertRaises(SnapshotRequired):
            self.read()
        with closing(sqlite3.connect(self.inbox)) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM seen").fetchone()[0], 0)

    def test_missing_acknowledged_source_cannot_look_idle(self):
        self.emit("pruned")
        self.assertEqual(self.read(), 1)
        with closing(sqlite3.connect(self.source)) as db, db:
            db.execute("DELETE FROM objective_events WHERE id='pruned'")
        self.emit("later")
        with self.assertRaises(SnapshotRequired):
            self.read()
        self.assertEqual(self.progress(), (1, {"pruned"}))

    def test_cascade_requires_reconciliation(self):
        self.emit("seen")
        self.assertEqual(self.read(), 1)
        self.emit("unseen")
        with closing(sqlite3.connect(self.source)) as db, db:
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("DELETE FROM objectives WHERE id='one'")
            self.assertEqual(db.execute("SELECT count(*) FROM objective_events").fetchone()[0], 0)
        with self.assertRaises(SnapshotRequired):
            self.read()
        self.assertEqual(self.progress(), (1, {"seen"}))


if __name__ == "__main__":
    unittest.main()
