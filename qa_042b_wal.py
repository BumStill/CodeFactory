"""042B/007：只测合成 SQLite 交错，不调用应用或工具。"""
import sqlite3 as db
from tempfile import TemporaryDirectory
from contextlib import closing

with TemporaryDirectory(dir='.') as d, closing(db.connect(d+'/wal.db', isolation_level=None, timeout=.05)) as a, closing(db.connect(d+'/wal.db', isolation_level=None, timeout=.05)) as b:
    assert a.execute('pragma journal_mode=wal').fetchone()==('wal',)
    a.executescript('''CREATE TABLE objectives(id,revision,state);
    INSERT INTO objectives VALUES('o',2,'active');
    CREATE TABLE noise(n); INSERT INTO noise VALUES(0);
    CREATE TABLE permission_intents(intent_id,objective_id,objective_revision,binding_id,resource_generation,action_signature,prompt_generation,status,consumed_at,expires_at);
    INSERT INTO permission_intents VALUES('i','o',2,'b',3,'sig',4,'pending',NULL,60);''')
    def state(c):
        return c.execute('select status,consumed_at,expires_at-14,revision,state from permission_intents cross join objectives').fetchone()
    b.execute('begin')
    b.execute("update permission_intents set status='allowed'")
    assert state(a)[0]=='pending'
    b.commit()
    allowed=('allowed',None,46,2,'active')
    assert state(a)==allowed
    calls=[]
    def start(c):
        c.execute('begin deferred')
        assert c.execute("select count(*) from objectives where id='o' and revision=2 and state='active'").fetchone()==(1,)
    def finish(c,gen=4,cancel=False):
        try:
            n=c.execute('''UPDATE permission_intents SET status='consumed', consumed_at=14
                WHERE intent_id=? AND objective_id=? AND objective_revision=? AND binding_id=? AND resource_generation=? AND action_signature=? AND prompt_generation=? AND status='allowed' ''',('i','o',2,'b',3,'sig',gen)).rowcount
            if cancel:
                c.rollback()
                return 'cancel'
            c.commit()
            if n==1:
                calls.append(gen)  # sentinel only
            return n
        except db.OperationalError as e:
            c.rollback()
            assert 'locked' in str(e) or 'busy' in str(e)
            return getattr(e,'sqlite_errorcode','locked')
    for held in (False,True):
        start(a)
        if held: b.execute('begin immediate')
        b.execute('update noise set n=n+1')
        result=finish(a)
        b.rollback()
        assert result in (('locked',5) if held else ('locked',517)) and state(b)==allowed and not calls
        print('held' if held else 'intervening commit',result,state(b),len(calls))
    start(a); assert finish(a,3)==0 and state(b)==allowed and not calls
    start(a); assert finish(a,cancel=True)=='cancel' and state(b)==allowed and not calls
    start(a); start(b)
    assert finish(b)==1 and finish(a) in ('locked',517)
    start(a); assert finish(a)==0 and calls==[4] and state(b)==('consumed',14,46,2,'active')
    print(db.sqlite_version,'visibility, old generation, cancel rollback, overlapping CAS and replay passed; sentinel count',len(calls))
