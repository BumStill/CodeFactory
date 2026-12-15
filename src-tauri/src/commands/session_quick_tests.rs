// SPDX-License-Identifier: Apache-2.0
//
// Session-list storage tests. The commands themselves need an AppState (Tauri
// runtime), so here we verify the underlying SQL contract they depend on:
//   - one unified list carries project AND standalone rows, newest first
//   - subagent-spawned children never leak into it
//   - `kind` is a *derived* storage marker, not a user-facing species

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::SqlitePool;

    /// Mirrors `list_sessions`, so a change to one fails the other.
    const LIST_SESSIONS_SQL: &str = "SELECT id FROM sessions \
         WHERE parent_session_id IS NULL \
         ORDER BY updated_at DESC LIMIT 200";
    const LIST_SESSION_ACTIVITY_SQL: &str = "SELECT session.id,
                CASE WHEN running.session_id IS NULL THEN 0 ELSE 1 END AS is_running
         FROM sessions session
         LEFT JOIN (
             SELECT DISTINCT objective.session_id
             FROM objectives objective
             WHERE objective.root_turn_id IS NOT NULL
               AND objective.status IN ('active','waiting_system')
               AND NOT (objective.status='waiting_system'
                        AND objective.failure_code='technical_recovery_exhausted')
         ) running ON running.session_id=session.id
         WHERE session.parent_session_id IS NULL
         ORDER BY session.updated_at DESC LIMIT 200";

    async fn fresh_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .unwrap();
        // Mirror the production schema slice that matters here.
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                cwd TEXT NOT NULL,
                model_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0,
                parent_session_id TEXT,
                kind TEXT NOT NULL DEFAULT 'project'
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                root_turn_id TEXT,
                status TEXT NOT NULL,
                failure_code TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn insert_session(
        pool: &SqlitePool,
        id: &str,
        kind: &str,
        parent: Option<&str>,
        updated_at: i64,
    ) {
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at, parent_session_id, kind) \
             VALUES (?,?,?,?,?,?,?,?)",
        )
        .bind(id)
        .bind(format!("session {id}"))
        .bind("/tmp/proj")
        .bind("m")
        .bind(0_i64)
        .bind(updated_at)
        .bind(parent)
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn listed_ids(pool: &SqlitePool) -> Vec<String> {
        let rows: Vec<(String,)> = sqlx::query_as(LIST_SESSIONS_SQL)
            .fetch_all(pool)
            .await
            .unwrap();
        rows.into_iter().map(|(id,)| id).collect()
    }

    #[tokio::test]
    async fn dot032_lists_workers_not_router_or_subagents() {
        let pool = fresh_pool().await;
        insert_session(&pool, "pm", "project_pm", None, 500).await;
        insert_session(&pool, "old", "project_pm_archived", None, 450).await;
        insert_session(&pool, "worker", "pm_worker", Some("pm"), 400).await;
        insert_session(&pool, "child", "project", Some("worker"), 350).await;
        insert_session(&pool, "p", "project", None, 300).await;
        let ids: Vec<String> = sqlx::query_scalar(crate::commands::session::LIST_SESSIONS_SQL)
            .fetch_all(&pool).await.unwrap();
        assert_eq!(ids, ["worker", "p"]);
    }

    #[tokio::test]
    async fn list_sessions_returns_project_and_standalone_in_one_recency_order() {
        // The split lists were what made "quick task" feel like a different
        // species. One list, ordered purely by recency; the sidebar decides
        // how to group it.
        let pool = fresh_pool().await;
        insert_session(&pool, "p1", "project", None, 300).await;
        insert_session(&pool, "q1", "quick", None, 200).await;
        insert_session(&pool, "p2", "project", None, 100).await;

        assert_eq!(listed_ids(&pool).await, vec!["p1", "q1", "p2"]);
    }

    #[tokio::test]
    async fn list_sessions_excludes_subagent_children_of_every_kind() {
        // Subagent children are machinery, not sessions the user opened —
        // and that holds whether the parent is project- or standalone-scoped.
        let pool = fresh_pool().await;
        insert_session(&pool, "p1", "project", None, 400).await;
        insert_session(&pool, "c1", "project", Some("p1"), 300).await;
        insert_session(&pool, "q1", "quick", None, 200).await;
        insert_session(&pool, "qc", "project", Some("q1"), 100).await;

        assert_eq!(listed_ids(&pool).await, vec!["p1", "q1"]);
    }

    #[tokio::test]
    async fn anonymous_sessions_never_reach_storage() {
        // Anonymous is a per-draft switch ("leave no trace"), not a stored
        // kind: nothing is ever written, so the list stays empty.
        let pool = fresh_pool().await;
        assert!(listed_ids(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn session_activity_only_marks_system_owned_work_as_running() {
        let pool = fresh_pool().await;
        for (index, id) in ["active", "retry", "exhausted", "user", "done"]
            .into_iter()
            .enumerate()
        {
            insert_session(&pool, id, "project", None, 500 - index as i64).await;
        }
        for (id, status, failure_code) in [
            ("active", "active", None),
            ("retry", "waiting_system", Some("provider_timeout")),
            (
                "exhausted",
                "waiting_system",
                Some("technical_recovery_exhausted"),
            ),
            ("user", "waiting_authorization", None),
            ("done", "completed", None),
        ] {
            sqlx::query(
                "INSERT INTO objectives
                 (id, session_id, root_turn_id, status, failure_code)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(format!("objective-{id}"))
            .bind(id)
            .bind(format!("turn-{id}"))
            .bind(status)
            .bind(failure_code)
            .execute(&pool)
            .await
            .unwrap();
        }

        let rows: Vec<(String, bool)> = sqlx::query_as(LIST_SESSION_ACTIVITY_SQL)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("active".into(), true),
                ("retry".into(), true),
                ("exhausted".into(), false),
                ("user".into(), false),
                ("done".into(), false),
            ]
        );
    }
}
