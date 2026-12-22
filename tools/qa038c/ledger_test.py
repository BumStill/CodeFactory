# SPDX-License-Identifier: Apache-2.0
import sqlite3, tempfile, unittest, pathlib, concurrent.futures

ROOT = pathlib.Path(__file__).resolve().parents[2]/'src-tauri/src/commands'
class Ledger(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory(); self.addCleanup(tmp.cleanup)
        self.path=tmp.name+'/synthetic.db'
        self.db=sqlite3.connect(self.path,isolation_level=None); self.addCleanup(self.db.close)
        self.db.execute('create table update_install_receipts(id text primary key,target_version text,target_build text,status text)')
        self.db.execute("insert into update_install_receipts values('prior','1','A','applied')")
        self.old=self.db.execute('select * from update_install_receipts').fetchall()
        self.sql=dict(part.strip().split('\n',1) for part in (ROOT/'workspace.sql').read_text().split('-- @') if part.strip())
        self.db.executescript(self.sql['schema'])
    def runq(self,op,*args):return self.db.execute(self.sql[op],args).fetchall()
    def test_old(self):
        self.db.executescript(self.sql['schema'])
        self.assertEqual(self.old,self.db.execute('select * from update_install_receipts').fetchall())
        self.assertEqual([r[1] for r in self.db.execute('pragma table_info(update_workspace)')],['generation','receipt','version','build','phase','expires'])
    def test_race(self):
        def reserve(i):
            db=sqlite3.connect(self.path,isolation_level=None)
            try:return db.execute(self.sql['reserve'],(str(i),'2','B',200)).fetchall()
            finally:db.close()
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            self.assertEqual(sum(bool(r) for r in pool.map(reserve,range(4))),1)
    def test_reentry_cancel(self):
        self.assertTrue(self.runq('reserve','g','2','B',200))
        self.assertTrue(self.runq('reserve','g','2','B',200))
        self.assertFalse(self.runq('reserve','h','3','C',200))
        self.assertFalse(self.runq('cancel','h'))
        self.assertTrue(self.runq('cancel','g'))
        self.assertTrue(self.runq('reserve','h','3','C',200))
    def test_abandoned(self):
        self.runq('reserve','old','2','B',200)
        self.assertFalse(self.runq('expire',199))
        self.assertEqual(self.runq('expire',200),[('old',)])
        self.assertTrue(self.runq('reserve','fresh','2','B',300))
        self.db.execute("insert into update_install_receipts values('r','2','B','install_started')")
        self.assertFalse(self.runq('bind','r','old','2','B',201))
        self.assertTrue(self.runq('bind','r','fresh','2','B',201))
        self.assertFalse(self.runq('expire',301))
    def test_crash(self):
        self.runq('reserve','g','2','B',200)
        for end in ['rollback','commit']:
            self.db.execute('begin')
            self.db.execute("insert into update_install_receipts values('r','2','B','install_started')")
            self.assertTrue(self.runq('bind','r','g','2','B',100))
            self.db.execute(end)
        self.assertFalse(self.runq('cancel','g'))
        self.assertFalse(self.runq('claim','r','2','B',100))
        self.db.execute("update update_install_receipts set status='applied' where id='r'")
        for _ in range(2):self.assertEqual(self.runq('claim','r','2','B',100),[('g',)])
        self.assertFalse(self.runq('claim','r','2','B',200))
        self.assertTrue(self.runq('ack','r','g'))
        self.assertFalse(self.runq('claim','r','2','B',101))
        self.assertFalse(self.runq('ack','r','g'))
if __name__=='__main__':unittest.main()
