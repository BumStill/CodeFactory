// SPDX-License-Identifier: Apache-2.0
//! Read-only presentation adapter. Never renew a lease or change the dispatch flag.
use super::SessionListItem;
use crate::agent::turn_view::{now, TurnView};
use sqlx::SqlitePool;

#[derive(Debug, serde::Serialize)]
pub(super) struct Receipt {
    root_turn_id: String,
    state: &'static str,
    expires_at: i64,
}

#[derive(sqlx::FromRow)]
struct Evidence {
    session_id: String,
    root_turn_id: String,
    status: String,
    run_id: Option<String>,
    approval: Option<i64>,
    owner_kind: Option<String>,
    deadline_at: Option<i64>,
    channel_alive: Option<bool>,
    lease_root: Option<String>,
}

// Join on the most recent user turn, not the most recently updated old turn.
// Query once for the visible list. No message bodies or prompt arguments cross IPC.
const QUERY: &str = "
SELECT s.id session_id, t.root_turn_id, t.status,
       (SELECT r.run_instance_id FROM chat_run_controls r
        WHERE r.session_id=s.id AND r.root_turn_id=t.root_turn_id
          AND r.status='active' ORDER BY r.created_at DESC LIMIT 1) run_id,
       (SELECT MAX(p.expires_at) FROM permission_intents p JOIN objectives o
         ON o.id=p.objective_id AND o.session_id=p.session_id AND o.revision=p.objective_revision
        WHERE p.session_id=s.id AND o.root_turn_id=t.root_turn_id AND p.status='pending'
          AND o.status IN ('active','waiting_authorization')) approval,
       l.owner_kind, l.deadline_at, l.channel_alive, l.root_turn_id lease_root
FROM sessions s JOIN chat_turn_state t ON t.session_id=s.id AND t.root_turn_id=(
    SELECT m.id FROM messages m WHERE m.session_id=s.id AND m.role='user'
    ORDER BY m.seq DESC LIMIT 1)
LEFT JOIN session_liveness_leases l ON l.session_id=s.id AND l.status='active'
WHERE s.id IN (SELECT value FROM json_each(?))";

impl Evidence {
    fn receipt(self, at: i64, executing: bool) -> Option<Receipt> {
        // A foreground observation can survive one missed two-second refresh,
        // but never extend the actual approval/lease deadline.
        let mut expires_at = at + 4_000;
        let state = if self.status == "interrupted" {
            "interrupted"
        } else if !matches!(self.status.as_str(), "running" | "working" | "waiting" | "active") {
            return None;
        } else if let Some(end) = self.approval {
            expires_at = expires_at.min(end);
            "waiting_user"
        } else {
            if !executing || self.status == "waiting" {
                return None;
            }
            if let Some(deadline) = self.deadline_at {
                if self.lease_root.as_deref() != Some(self.root_turn_id.as_str())
                    || self.channel_alive == Some(false)
                    || !matches!(self.owner_kind.as_deref(), Some("model" | "tool" | "delivery" | "background_task"))
                {
                    return None;
                }
                expires_at = expires_at.min(deadline);
            }
            "running"
        };
        (expires_at > at).then_some(Receipt { root_turn_id: self.root_turn_id, state, expires_at })
    }
}

pub(super) async fn attach(db: &SqlitePool, sessions: &mut [SessionListItem]) -> sqlx::Result<()> {
    let ids: Vec<_> = sessions.iter().map(|item| &item.session.id).collect();
    let at = now();
    let rows = sqlx::query_as::<_, Evidence>(QUERY)
        .bind(sqlx::types::Json(ids))
        .fetch_all(db).await?;
    for row in rows {
        let Some(item) = sessions.iter_mut().find(|item| item.session.id == row.session_id) else { continue };
        // A model/system wait is not an approval. A persisted active control
        // without its live process-local executor is not proof after restart.
        let executing = row.run_id.as_deref().is_some_and(crate::chat_run_executor_alive)
            && crate::session_executor_view(&row.session_id).is_some_and(|view| {
                view.lock().is_ok_and(|v| matches!(*v, TurnView::Running { .. }))
            });
        item.sidebar_receipt = row.receipt(at, executing);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sidebar_receipts_are_bound_to_turn_and_owner() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sessions(id TEXT); INSERT INTO sessions VALUES('s');
            CREATE TABLE messages(id TEXT,session_id TEXT,role TEXT,seq INTEGER);
            INSERT INTO messages VALUES('old','s','user',1),('r','s','user',2);
            CREATE TABLE chat_turn_state(session_id TEXT,root_turn_id TEXT,status TEXT);
            INSERT INTO chat_turn_state VALUES('s','old','interrupted'),('s','r','running');
            CREATE TABLE objectives(id TEXT,session_id TEXT,revision INTEGER,root_turn_id TEXT,status TEXT);
            INSERT INTO objectives VALUES('o','s',2,'r','active');
            CREATE TABLE chat_run_controls(session_id TEXT,root_turn_id TEXT,status TEXT,run_instance_id TEXT,created_at INTEGER);
            INSERT INTO chat_run_controls VALUES('s','r','active','run',1);
            CREATE TABLE permission_intents(session_id TEXT,objective_id TEXT,objective_revision INTEGER,status TEXT,expires_at INTEGER);
            INSERT INTO permission_intents VALUES('s','o',1,'pending',999);
            CREATE TABLE session_liveness_leases(session_id TEXT,root_turn_id TEXT,status TEXT,owner_kind TEXT,deadline_at INTEGER,channel_alive INTEGER);
            INSERT INTO session_liveness_leases VALUES('s','r','active','model',100,1);")
            .execute(&db).await.unwrap();
        let read = || sqlx::query_as::<_, Evidence>(QUERY).bind("[\"s\"]").fetch_one(&db);
        let row = read().await.unwrap();
        assert_eq!(row.run_id.as_deref(), Some("run"));
        assert_eq!(row.receipt(90, true).unwrap().state, "running");
        assert!(read().await.unwrap().receipt(100, true).is_none());
        assert!(read().await.unwrap().receipt(90, false).is_none());
        sqlx::query("UPDATE session_liveness_leases SET root_turn_id='old'").execute(&db).await.unwrap();
        assert!(read().await.unwrap().receipt(90, true).is_none());
        sqlx::query("UPDATE permission_intents SET objective_revision=2").execute(&db).await.unwrap();
        assert_eq!(read().await.unwrap().receipt(90, true).unwrap().state, "waiting_user");
        assert!(read().await.unwrap().receipt(999, true).is_none());
        sqlx::query("UPDATE chat_turn_state SET status='interrupted' WHERE root_turn_id='r'").execute(&db).await.unwrap();
        assert_eq!(read().await.unwrap().receipt(90, false).unwrap().state, "interrupted");
        sqlx::query("UPDATE chat_turn_state SET status='completed'").execute(&db).await.unwrap();
        assert!(read().await.unwrap().receipt(90, true).is_none());
    }
}
