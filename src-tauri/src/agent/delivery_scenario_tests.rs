// SPDX-License-Identifier: Apache-2.0
//! Synthetic backend prerequisite for CF-STG-R14/R29, not desktop E2E evidence.

use super::*;
use crate::util::process_tree::{isolate_std_process_tree, StdProcessTree};
use crate::util::no_window::NoWindow;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const WORKER: &str = "agent::delivery::scenario_tests::delivery_fake_forge_worker";
const DESCENDANT: &str = "agent::delivery::scenario_tests::owned_survivor_descendant";
const DIRTY: &str = "synthetic user edit: must remain uncommitted\n";

#[cfg(target_os = "macos")]
fn reserved_leader_is_only_member(
    count: i32,
    buffer: &[i32],
    leader: u32,
) -> std::io::Result<bool> {
    // proc_listpgrppids returns a PID count, unlike proc_listpids' byte count.
    // Apple libproc.c: proc_listpids(...) / sizeof(int), verified independently:
    // https://github.com/apple-oss-distributions/xnu/blob/main/libsyscall/wrappers/libproc/libproc.c#L70-L78
    // Reject absent leader, empty/unknown/truncated results and invalid entries.
    if count <= 0 || count as usize >= buffer.len() {
        return Err(std::io::Error::other(
            "owned process group result is empty, failed or truncated",
        ));
    }
    let members = &buffer[..count as usize];
    if members.iter().any(|pid| *pid <= 0)
        || !members.contains(&(leader as i32))
        || members.iter().copied().collect::<BTreeSet<_>>().len() != members.len()
    {
        return Err(std::io::Error::other(
            "owned process group lacks exact reserved leader or valid members",
        ));
    }
    Ok(members.len() == 1)
}

#[test]
#[cfg(target_os = "macos")]
fn owned_group_observation_rejects_empty_missing_leader_and_truncation() {
    assert!(reserved_leader_is_only_member(1, &[41, 0, 0], 41).unwrap());
    assert!(!reserved_leader_is_only_member(2, &[41, 42, 0], 41).unwrap());
    for (count, members) in [
        (-1, vec![41, 0]),
        (0, vec![0, 0]),
        (1, vec![0, 0]),
        (1, vec![42, 0]),
        (2, vec![41, 42]),
        (3, vec![41, 0]),
        (2, vec![41, 41, 0]),
        (4, vec![41, 0, 0, 0, 0]),
    ] {
        assert!(reserved_leader_is_only_member(count, &members, 41).is_err());
    }
}

/// A supervised worker fails only when it stops making progress. Each
/// `M256 stage=` line it logs restarts the stall window, so a slow runner that
/// is still moving through the fixture is not mistaken for a hang, while a
/// worker stuck inside one stage still fails after `WORKER_STAGE_STALL`.
/// `WORKER_TOTAL_CAP` bounds the whole worker regardless of progress.
///
/// The old single 45s budget for the whole worker sat at the real duration of
/// a fake-forge delivery on the shared Windows runner: under a slow full-suite
/// run, `success`, `wrong-tag` and `slice2-failure` workers all hit it inside
/// `delivery-run` while the rest of the suite still passed.
const WORKER_STAGE_STALL: Duration = Duration::from_secs(90);
const WORKER_TOTAL_CAP: Duration = Duration::from_secs(240);

fn worker_stage_count(log: &str) -> usize {
    log.matches("M256 stage=").count()
}

fn worker_deadline_passed(started: Instant, last_progress: Instant, now: Instant) -> bool {
    now >= last_progress + WORKER_STAGE_STALL || now >= started + WORKER_TOTAL_CAP
}

#[test]
fn m256_worker_deadline_tracks_stage_progress_not_total_time() {
    let started = Instant::now();
    let at = |secs: u64| started + Duration::from_secs(secs);
    // Still inside its first stage window.
    assert!(!worker_deadline_passed(started, started, at(89)));
    // No new stage for the whole stall window: a hang.
    assert!(worker_deadline_passed(started, started, at(90)));
    // A stage logged at 80s keeps a slow but moving worker alive past 90s.
    assert!(!worker_deadline_passed(started, at(80), at(120)));
    assert!(worker_deadline_passed(started, at(80), at(170)));
    // Progress never extends the worker past the total cap.
    assert!(worker_deadline_passed(started, at(230), at(240)));
    assert_eq!(worker_stage_count("running 1 test\n"), 0);
    assert_eq!(worker_stage_count("M256 stage=worker-enter pid=1\nM256 stage=runtime-build phase=x\n"), 2);
}

fn worker_diagnostic(phase: &str, pid: u32, elapsed: Duration, log: &str) -> String {
    let stage = log.lines().rev().find(|line| line.contains("M256 stage="))
        .unwrap_or("worker process startup");
    format!("worker deadline: phase={phase} pid={pid} elapsed={elapsed:?} stage={stage}\n{log}")
}

#[test]
fn m256_empty_worker_log_still_identifies_startup_phase() {
    for log in ["", "\nrunning 1 test\n"] {
        let diagnostic = worker_diagnostic("ci-pending", 256, Duration::from_secs(45), log);
        for required in ["ci-pending", "256", "45", "worker process startup"] {
            assert!(diagnostic.contains(required), "missing {required}: {diagnostic}");
        }
    }
    let diagnostic = worker_diagnostic("recover", 257, Duration::from_secs(45),
        "M256 stage=runtime-build\nM256 stage=git-world-init\n");
    assert!(diagnostic.contains("stage=M256 stage=git-world-init"), "{diagnostic}");
}

fn worker_runtime() -> tokio::runtime::Runtime {
    // Supervisors already run separate processes; avoid host-sized thread pools
    // in every concurrent worker (10 scheduler threads per worker on this Mac).
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn m256_worker_runtime_does_not_multiply_host_cpu_threads() {
    let runtime = worker_runtime();
    assert_eq!(runtime.metrics().num_workers(), 1,
        "each concurrent forge worker needs one async scheduler, not one per host CPU");
}

struct FakeForge {
    db: sqlx::SqlitePool,
    world: PathBuf,
}

impl FakeForge {
    async fn open(world: &Path) -> Self {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(world.join("forge.sqlite"))
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS mutations (identity TEXT PRIMARY KEY, payload TEXT NOT NULL)")
            .execute(&db).await.unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS requests (kind TEXT NOT NULL, identity TEXT NOT NULL)",
        )
        .execute(&db)
        .await
        .unwrap();
        Self {
            db,
            world: world.to_path_buf(),
        }
    }

    async fn record(&self, identity: &str, payload: &serde_json::Value) {
        sqlx::query("INSERT OR IGNORE INTO mutations(identity, payload) VALUES (?, ?)")
            .bind(identity)
            .bind(payload.to_string())
            .execute(&self.db)
            .await
            .unwrap();
        assert_eq!(
            self.observed(identity).await.as_ref(),
            Some(payload),
            "same forge identity must not silently acquire a different mutation"
        );
    }

    async fn observed(&self, identity: &str) -> Option<serde_json::Value> {
        sqlx::query_scalar::<_, String>("SELECT payload FROM mutations WHERE identity = ?")
            .bind(identity)
            .fetch_optional(&self.db)
            .await
            .unwrap()
            .map(|raw| serde_json::from_str(&raw).unwrap())
    }

    async fn request(&self, kind: &str, identity: &str) {
        sqlx::query("INSERT INTO requests(kind, identity) VALUES (?, ?)")
            .bind(kind)
            .bind(identity)
            .execute(&self.db)
            .await
            .unwrap();
    }

    async fn counts(&self) -> (usize, usize, usize) {
        // Recompute from persisted raw rows, never from adapter-supplied counters.
        let rows = sqlx::query_scalar::<_, String>("SELECT payload FROM mutations")
            .fetch_all(&self.db)
            .await
            .unwrap();
        let mut counts = (0, 0, 0);
        for raw in rows {
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            match value["kind"].as_str() {
                Some("pr") => counts.0 += 1,
                Some("merge") => counts.1 += 1,
                Some("release") => counts.2 += 1,
                _ => panic!("unknown persistent mutation"),
            }
        }
        counts
    }

    async fn assert_single_dispatches(&self) {
        for kind in ["pr", "merge", "release"] {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests WHERE kind = ?")
                .bind(kind)
                .fetch_one(&self.db)
                .await
                .unwrap();
            assert_eq!(
                count, 1,
                "production must not redispatch {kind} after receipt recovery"
            );
        }
        assert_eq!(self.counts().await, (1, 1, 1));
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&self.db)
            .await
            .unwrap();
        assert_eq!(integrity, "ok");
    }

    fn origin(&self) -> PathBuf {
        self.world.join("origin.git")
    }

    fn pr(value: &serde_json::Value) -> DeliveryPr {
        DeliveryPr {
            number: value["number"].as_u64().unwrap(),
            url: value["url"].as_str().unwrap().into(),
            title: value["title"].as_str().unwrap().into(),
            body: value["body"].as_str().unwrap().into(),
        }
    }
}

impl DeliveryRemote for FakeForge {
    fn capabilities(&self) -> DeliveryCapabilities {
        DeliveryCapabilities {
            review: true,
            ci: true,
            merge: true,
            release: true,
            live: true,
        }
    }

    async fn open_or_get_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        expected_head_sha: &str,
        permit: Option<&DeliveryMutationPermit>,
    ) -> Result<DeliveryPr, String> {
        assert!(
            permit.is_none(),
            "this slice does not exercise durable DeliveryRun permits"
        );
        let identity = format!("pr:{head}:{base}");
        self.request("pr_lookup", &identity).await;
        if let Some(value) = self.observed(&identity).await {
            assert_eq!(value["head_sha"], expected_head_sha);
            return Ok(Self::pr(&value));
        }
        assert_eq!(
            git(
                &self.origin(),
                &["rev-parse", &format!("refs/heads/{head}")]
            )?,
            expected_head_sha
        );
        self.request("pr", &identity).await;
        let value = json!({"kind": "pr", "number": 1, "url": "https://forge.invalid/pr/1",
            "title": title, "body": body, "head": head, "base": base, "head_sha": expected_head_sha});
        self.record(&identity, &value).await;
        Ok(Self::pr(&value))
    }

    async fn observe_open_pr(&self, head: &str, base: &str) -> Result<OpenPrObservation, String> {
        Ok(match self.observed(&format!("pr:{head}:{base}")).await {
            Some(value) => OpenPrObservation::Open(OpenPrState {
                pr: Self::pr(&value),
                head_branch: head.into(),
                base_branch: base.into(),
                head_sha: Some(value["head_sha"].as_str().unwrap().into()),
            }),
            None => OpenPrObservation::Absent,
        })
    }

    async fn ci_status(&self, sha: &str) -> Result<CiStatus, String> {
        self.request("ci", sha).await;
        assert_eq!(
            git(&self.origin(), &["rev-parse", "refs/heads/feat/synthetic"])?,
            sha
        );
        Ok(
            match std::fs::read_to_string(self.world.join("ci-state"))
                .unwrap()
                .as_str()
            {
                "success" => CiStatus::Success,
                "failure" => CiStatus::Failure("check:failure".into()),
                "pending" => CiStatus::Pending,
                _ => panic!("invalid synthetic CI state"),
            },
        )
    }

    async fn merge_pr(
        &self,
        number: u64,
        _method: MergeMethod,
        _message: Option<&MergeCommitMessage>,
        expected_head: &str,
        permit: Option<&DeliveryMutationPermit>,
    ) -> Result<MergeRequestResult, String> {
        assert!(permit.is_none());
        assert_eq!(number, 1);
        self.request("merge", expected_head).await;
        assert_eq!(
            std::fs::read_to_string(self.world.join("ci-state")).unwrap(),
            "success"
        );
        // Real fast-forward of the bare remote, not a made-up merge SHA.
        let previous = git(&self.origin(), &["rev-parse", "refs/heads/main"])?;
        git(
            &self.origin(),
            &["update-ref", "refs/heads/main", expected_head, &previous],
        )?;
        self.record(
            &format!("merge:{expected_head}"),
            &json!({"kind": "merge", "pr_number": number, "merge_sha": expected_head}),
        )
        .await;
        Ok(MergeRequestResult::Merged {
            merge_sha: expected_head.into(),
        })
    }

    async fn observe_merge(
        &self,
        number: u64,
        expected_head: &str,
    ) -> Result<MergeObservation, String> {
        assert_eq!(number, 1);
        Ok(
            if self
                .observed(&format!("merge:{expected_head}"))
                .await
                .is_some()
            {
                assert_eq!(
                    git(&self.origin(), &["rev-parse", "refs/heads/main"])?,
                    expected_head
                );
                MergeObservation::Merged {
                    merge_sha: expected_head.into(),
                }
            } else {
                MergeObservation::OpenSameHead { auto_merge: false }
            },
        )
    }

    fn release_dispatch_target(&self, sha: &str) -> Option<ReleaseDispatchTarget> {
        Some(ReleaseDispatchTarget {
            workflow: "synthetic-release.yml".into(),
            git_ref: "main".into(),
            head_sha: sha.into(),
        })
    }

    async fn observe_release_dispatch(
        &self,
        target: &ReleaseDispatchTarget,
    ) -> Result<ReleaseDispatchObservation, String> {
        Ok(match self.observed(&target.operation_key()).await {
            Some(value) => {
                assert_eq!(value["target"], serde_json::to_value(target).unwrap());
                let required = |field: &str| {
                    value[field]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .ok_or_else(|| format!("persisted dispatch lacks {field}"))
                };
                let head_sha = required("head_sha")?;
                if head_sha != target.head_sha {
                    return Ok(ReleaseDispatchObservation::HeadMismatch {
                        observed_heads: vec![head_sha],
                    });
                }
                ReleaseDispatchObservation::Triggered {
                    run_id: required("run_id")?,
                    status: required("status")?,
                    head_sha,
                    detail: "persisted synthetic release dispatch".into(),
                }
            }
            None => ReleaseDispatchObservation::Absent,
        })
    }

    async fn trigger_release(
        &self,
        sha: &str,
        permit: Option<&DeliveryMutationPermit>,
    ) -> Result<String, String> {
        assert!(permit.is_none());
        let target = self.release_dispatch_target(sha).unwrap();
        self.request("release", &target.operation_key()).await;
        assert_eq!(git(&self.origin(), &["rev-parse", "refs/heads/main"])?, sha);
        let artifact_head = if self.world.join("wrong-tag").exists() {
            std::fs::read_to_string(self.world.join("base-sha")).unwrap()
        } else {
            sha.into()
        };
        git(&self.origin(), &["tag", "synthetic-v1", &artifact_head])?;
        // Synthetic bytes come from the actual merged Git object, not the
        // requested head. A mismatched tag therefore cannot validate them.
        let content = git(&self.origin(), &["show", &format!("{artifact_head}:app.rs")])?;
        let digest = format!("{:x}", sha2::Sha256::digest(content.as_bytes()));
        std::fs::write(self.world.join("synthetic-artifact.txt"), content).unwrap();
        std::fs::write(self.world.join("artifact-receipt.json"),
            serde_json::to_vec(&json!({"synthetic": true, "merge_sha": artifact_head,
                "artifact_sha256": digest})).unwrap()).unwrap();
        self.record(&target.operation_key(), &json!({"kind": "release", "target": target,
            "run_id": "synthetic-run-1", "status": "completed", "head_sha": sha,
            "release": {"tagName": "synthetic-v1", "isDraft": false, "isPrerelease": false,
                "publishedAt": "2026-09-08T00:00:00Z", "assets": [{"name": "synthetic-artifact.txt"}]}})).await;
        if std::env::var("CF_DELIVERY_FIXTURE_PHASE").as_deref() == Ok("crash") {
            // COMMIT above is durable in WAL; production has only intent_release.
            let receipt = local_receipt(&self.world);
            assert_eq!(receipt.state, "intent_release");
            std::fs::write(
                self.world.join("release-persisted"),
                std::process::id().to_string(),
            )
            .unwrap();
            // Only SQLite threads remain here; no git/desktop/browser child is alive.
            tokio::time::sleep(Duration::from_secs(45)).await;
            panic!("supervisor failed to kill its paused worker");
        }
        Ok("synthetic release persisted".into())
    }

    async fn verify_live(
        &self,
        sha: &str,
        _url: Option<&str>,
    ) -> Result<ObservationStatus, String> {
        let target_head = git(&self.origin(), &["rev-parse", "refs/heads/main"])?;
        let target = self.release_dispatch_target(&target_head).unwrap();
        let value = self
            .observed(&target.operation_key())
            .await
            .expect("release must exist");
        // Production publication/tag validator + actual local Git ancestry.
        // This intentionally does NOT claim asset-byte/digest validation.
        github_release_live_from_value(&value["release"], sha, |tag| {
            Ok(git(&self.origin(), &["merge-base", sha, tag])? == sha)
        })
    }
}

#[tokio::test]
async fn forge_mutations_survive_a_fresh_connection() {
    let world = tempfile::tempdir().unwrap();
    let forge = FakeForge::open(world.path()).await;
    let receipt = json!({"number": 1, "head": "synthetic-head", "kind": "pr"});
    forge.record("pr:synthetic-head", &receipt).await;
    forge.db.close().await;
    let reopened = FakeForge::open(world.path()).await;
    assert_eq!(
        reopened.observed("pr:synthetic-head").await,
        Some(receipt),
        "a fresh connection must observe the committed forge mutation"
    );
    reopened.db.close().await;
}

#[tokio::test]
async fn release_observation_reloads_all_persisted_dispatch_fields() {
    let world = tempfile::tempdir().unwrap();
    let forge = FakeForge::open(world.path()).await;
    let target = forge
        .release_dispatch_target("synthetic-exact-head")
        .unwrap();
    forge
        .record(
            &target.operation_key(),
            &json!({"kind": "release", "target": target,
        "run_id": "persisted-run-29", "status": "in_progress", "head_sha": target.head_sha}),
        )
        .await;
    forge.db.close().await;
    let reopened = FakeForge::open(world.path()).await;
    match reopened.observe_release_dispatch(&target).await.unwrap() {
        ReleaseDispatchObservation::Triggered {
            run_id,
            status,
            head_sha,
            ..
        } => {
            assert_eq!(
                run_id, "persisted-run-29",
                "observer must not invent its run ID"
            );
            assert_eq!(
                status, "in_progress",
                "observer must not invent a completed state"
            );
            assert_eq!(head_sha, "synthetic-exact-head");
        }
        other => panic!("persisted exact dispatch was not observed: {other:?}"),
    }
    let mismatch = reopened
        .release_dispatch_target("different-exact-head")
        .unwrap();
    reopened
        .record(
            &mismatch.operation_key(),
            &json!({"kind": "release", "target": mismatch,
        "run_id": "persisted-run-30", "status": "completed", "head_sha": "observed-wrong-head"}),
        )
        .await;
    assert_eq!(
        reopened.observe_release_dispatch(&mismatch).await.unwrap(),
        ReleaseDispatchObservation::HeadMismatch {
            observed_heads: vec!["observed-wrong-head".into()]
        }
    );
    let missing = reopened
        .release_dispatch_target("missing-required-fields")
        .unwrap();
    reopened
        .record(
            &missing.operation_key(),
            &json!({"kind": "release", "target": missing,
        "head_sha": missing.head_sha}),
        )
        .await;
    assert!(reopened.observe_release_dispatch(&missing).await.is_err());
    reopened.db.close().await;
}

fn init_world(world: &Path) {
    let root = world.join("root");
    if root.exists() {
        return;
    }
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]).unwrap();
    git(&root, &["config", "user.name", "Synthetic Fixture"]).unwrap();
    git(
        &root,
        &["config", "user.email", "synthetic@invalid.example"],
    )
    .unwrap();
    std::fs::write(root.join("app.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("user-notes.txt"), "initial synthetic notes\n").unwrap();
    git(&root, &["add", "app.rs", "user-notes.txt"]).unwrap();
    git(&root, &["commit", "-q", "-m", "initial synthetic commit"]).unwrap();
    let base = git(&root, &["rev-parse", "HEAD"]).unwrap();
    std::fs::write(world.join("base-sha"), &base).unwrap();
    let origin = world.join("origin.git");
    git(&root, &["init", "--bare", "-q", origin.to_str().unwrap()]).unwrap();
    git(
        &root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    )
    .unwrap();
    git(&root, &["push", "-q", "origin", "main"]).unwrap();
    let checkout = world.join("delivery-worktree");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/synthetic",
            checkout.to_str().unwrap(),
        ],
    )
    .unwrap();
    // User dirt stays on root; the real delivery operates on an already isolated worktree.
    std::fs::write(root.join("user-notes.txt"), DIRTY).unwrap();
    std::fs::write(
        world.join("root-index-before"),
        std::fs::read(root.join(".git/index")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        checkout.join("feature.rs"),
        "pub fn synthetic_feature() {}\n",
    )
    .unwrap();
    std::fs::write(world.join("ci-state"), "success").unwrap();
}

fn assert_root_untouched(world: &Path) {
    let root = world.join("root");
    assert_eq!(
        std::fs::read_to_string(root.join("user-notes.txt")).unwrap(),
        DIRTY
    );
    // Read the exact index before status may refresh its stat cache.
    assert_eq!(
        std::fs::read(root.join(".git/index")).unwrap(),
        std::fs::read(world.join("root-index-before")).unwrap()
    );
    assert_eq!(
        git(&root, &["diff", "--name-only"]).unwrap(),
        "user-notes.txt"
    );
    assert_eq!(
        git(&root, &["rev-parse", "HEAD"]).unwrap(),
        std::fs::read_to_string(world.join("base-sha")).unwrap()
    );
}

fn local_receipt(world: &Path) -> DeliveryReceipt {
    let repo = resolve_repo(&world.join("delivery-worktree"), Some("main")).unwrap();
    let sha = git(&repo.root, &["rev-parse", "HEAD"]).unwrap();
    read_delivery_receipt(&repo, &sha).unwrap().unwrap()
}

async fn run_delivery(world: &Path, forge: &FakeForge) -> DeliveryOutcome {
    let result = deliver(
        &world.join("delivery-worktree"),
        DeliveryCeiling::ThroughRelease,
        MergeMethod::Merge,
        0,
        &DeliverOpts {
            title: Some("test: synthetic delivery prerequisite".into()),
            expect_branch: Some("feat/synthetic".into()),
            ..DeliverOpts::default()
        },
        Some(forge),
        Some("main"),
    )
    .await;
    result.validate_contract().unwrap();
    assert_root_untouched(world);
    result
}

#[tokio::test]
async fn empty_delivery_has_no_remote_writes() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path();
    init_world(world);
    let checkout = world.join("delivery-worktree");
    std::fs::remove_file(checkout.join("feature.rs")).unwrap();
    let forge = FakeForge::open(world).await;
    let origin = world.join("origin.git");
    git(&origin, &["config", "core.logAllRefUpdates", "true"]).unwrap();
    let push_count = || {
        std::fs::read_to_string(origin.join("logs/refs/heads/feat/synthetic"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let before = git(&checkout, &["rev-parse", "HEAD"]).unwrap();
    let outcome = run_delivery(world, &forge).await;
    assert_eq!((push_count(), forge.counts().await), (0, (0, 0, 0)));
    assert_eq!(outcome.final_state, "blocked");
    assert_eq!(outcome.code, "no_delivery_diff");
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).unwrap(), before);

    std::fs::write(checkout.join("feature.rs"), "pub fn feature() {}\n").unwrap();
    git(&checkout, &["add", "feature.rs"]).unwrap();
    git(&checkout, &["commit", "-qm", "feat: synthetic change"]).unwrap();
    let committed = git(&checkout, &["rev-parse", "HEAD"]).unwrap();
    let delivered = run_delivery(world, &forge).await;
    assert_eq!(delivered.commit_sha.as_deref(), Some(committed.as_str()));
    assert_eq!((push_count(), forge.counts().await.0), (1, 1));
}

fn assert_blocked(outcome: &DeliveryOutcome) {
    assert!(
        matches!(outcome.final_state.as_str(), "blocked" | "waiting"),
        "{outcome:?}"
    );
    assert_ne!(outcome.reached_state, "live_verified");
    assert!(!outcome
        .steps
        .iter()
        .any(|s| s.step == "live" && s.status == "ok"));
}

#[path = "delivery_scenario_repair.rs"]
mod repair;

#[path = "delivery_scenario_socket.rs"]
mod socket;

async fn slice2_prepare(world: &Path) -> serde_json::Value {
    let steers = vec!["accept: double(7) = 14", "correct: multiply, do not add"];
    // A real local HTTP disconnect, then the production bounded model retry.
    // The server accepts only loopback requests and is joined before delivery.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/chat/completions", listener.local_addr().unwrap());
    let expected = steers.clone();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut requests = 0;
        while requests < 2 {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket::configure_provider_socket(&socket).unwrap();
                    let mut bytes = Vec::new();
                    let mut buf = [0; 4096];
                    loop {
                        let n = socket.read(&mut buf).unwrap();
                        assert!(n > 0);
                        bytes.extend_from_slice(&buf[..n]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                            let size: usize = headers.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap();
                            if bytes.len() >= end + 4 + size { break; }
                        }
                    }
                    let request = String::from_utf8(bytes).unwrap();
                    for steer in &expected { assert!(request.contains(steer)); }
                    requests += 1;
                    if requests == 1 { continue; }
                    let body = r#"{"expression":"value * 2"}"#;
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "provider retry never arrived");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("synthetic provider: {e}"),
            }
        }
        requests
    });
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
    let response = crate::http_util::send_with_retry("synthetic provider reconnect", || client.post(&url).json(&json!({"messages": steers}))).await.unwrap();
    let patch: serde_json::Value = response.json().await.unwrap();
    assert_eq!(patch["expression"], "value * 2");
    let requests = server.join().unwrap();
    eprintln!("M256 stage=slice2-repair-loop");
    let (steers, exits) = repair::repair_in_loop(world, patch["expression"].as_str().unwrap()).await;
    let trace = json!({"steers": steers, "provider_requests": requests, "verification_exits": exits});
    std::fs::write(world.join("slice2-trace.json"), serde_json::to_vec(&trace).unwrap()).unwrap();
    trace
}

async fn slice2_run(world: &Path, forge: &FakeForge, phase: &str) -> (DeliveryOutcome, serde_json::Value) {
    use crate::agent::delivery_run::*;
    let db = SqlitePoolOptions::new().max_connections(1).connect_with(SqliteConnectOptions::new().filename(world.join("durable.sqlite")).create_if_missing(true)).await.unwrap();
    ensure_schema(&db).await.unwrap();
    crate::agent::objective::ensure_schema(&db).await.unwrap();
    let objectives = crate::agent::objective::ObjectiveStore::new(db.clone());
    if phase == "slice2-failure" {
        objectives.create(crate::agent::objective::CreateObjective {
            id: "synthetic-objective".into(), kind: crate::agent::objective::ObjectiveKind::Delivery,
            session_id: Some("synthetic-session".into()), root_turn_id: Some("synthetic-root".into()),
            domain: crate::agent::objective::RecoveryDomain::Delivery,
            requested_acceptance: "implement double, verify, and deliver once".into(), created_surface: "synthetic-fixture".into(),
        }).await.unwrap();
        eprintln!("M256 stage=slice2-prepare phase={phase}");
        slice2_prepare(world).await;
    }
    let objective = objectives.get("synthetic-objective").await.unwrap().unwrap();
    assert_eq!(objective.session_id.as_deref(), Some("synthetic-session"));
    let trace: serde_json::Value = serde_json::from_slice(&std::fs::read(world.join("slice2-trace.json")).unwrap()).unwrap();
    let source = std::fs::read(world.join("delivery-worktree/app.rs")).unwrap();
    let digest = format!("sha256:{:x}", sha2::Sha256::digest(&source));
    let head = git(&world.join("delivery-worktree"), &["rev-parse", "HEAD"]).unwrap();
    let original_head = if phase == "slice2-failure" {
        std::fs::write(world.join("slice2-original-head"), &head).unwrap(); head
    } else { std::fs::read_to_string(world.join("slice2-original-head")).unwrap() };
    let expected_head = if phase == "slice2-failure" { original_head } else {
        sqlx::query_scalar::<_, String>("SELECT expected_head_sha FROM delivery_runs WHERE id='synthetic-run'").fetch_one(&db).await.unwrap()
    };
    let run = NewDeliveryRun {
        id: "synthetic-run".into(), objective_id: "synthetic-objective".into(), run_kind: "deliver_changes".into(),
        session_id: Some("synthetic-session".into()), root_turn_id: Some("synthetic-root".into()), task_segment_id: None, task_id: None,
        workspace_path: world.join("delivery-worktree").to_string_lossy().into_owned(), worktree_identity: "synthetic-worktree".into(), repo_identity: "synthetic-repo".into(),
        base_branch: "main".into(), head_branch: "feat/synthetic".into(), change_set_digest: digest.clone(), expected_head_sha: expected_head,
        canonical_pr_number: None, canonical_pr_url: None, canonical_head_sha: None,
        requested_ceiling: "through_release".into(), reached_ceiling: "local".into(), stage: "delivery".into(), status: "waiting".into(),
        wait_class: Some("wait_retryable".into()), next_action: Some("observe_ci".into()), next_action_authorized: true, autonomous_completion: true,
    };
    let owner = ProcessIdentity::new(format!("worker-{}", std::process::id()), "synthetic", "synthetic");
    let epoch = create_delivery_run(&db, &run, &owner, 100, 90_000).await.unwrap();
    std::fs::write(world.join("ci-state"), if phase == "slice2-failure" { "failure" } else { "success" }).unwrap();
    eprintln!("M256 stage=slice2-deliver phase={phase}");
    let outcome = run_delivery(world, forge).await;
    eprintln!("M256 stage=slice2-record phase={phase}");
    assert!(mark_delivery_claim_reconciled(&db, &run.id, &owner, epoch, 101).await.unwrap());
    let next_head = outcome.commit_sha.clone().unwrap();
    let revision = if next_head != run.expected_head_sha {
        let mut revision = DeliveryIdentityRevision {
            receipt_id: String::new(), objective_id: run.objective_id.clone(), repo_identity: run.repo_identity.clone(),
            worktree_identity: run.worktree_identity.clone(), previous_expected_head_sha: run.expected_head_sha.clone(),
            previous_change_set_digest: digest.clone(), next_expected_head_sha: next_head.clone(), next_change_set_digest: digest.clone(),
        };
        revision.receipt_id = delivery_identity_revision_receipt_id(&run.id, &revision);
        Some(revision)
    } else { None };
    record_delivery_observation(&db, &run.id, &owner, epoch, &DeliveryObservation {
        head_branch: run.head_branch.clone(), stage: outcome.stage.clone(), status: "waiting".into(),
        wait_class: Some("wait_retryable".into()), next_action: Some("observe_ci".into()),
        reached_ceiling: outcome.reached_state.clone(), expected_head_sha: next_head,
        canonical_pr_number: outcome.pr_number.map(|n| n as i64), canonical_pr_url: outcome.pr_url.clone(),
        canonical_head_sha: outcome.commit_sha.clone(), failure_signature: None, core_input: None, identity_revision: revision,
    }, 105, 90_000).await.unwrap();
    assert!(release_delivery_lease(&db, &run.id, &owner, epoch, 110, "invocation_return").await.unwrap());
    let (objective, run_id, stored_digest, pr, url, lease): (String, String, String, Option<i64>, Option<String>, Option<String>) = sqlx::query_as("SELECT objective_id, id, change_set_digest, canonical_pr_number, canonical_pr_url, lease_owner FROM delivery_runs").fetch_one(&db).await.unwrap();
    assert_eq!(stored_digest, digest);
    let mut evidence = trace;
    for (key, value) in [("objective_id", json!(objective)), ("run_id", json!(run_id)), ("change_set_digest", json!(stored_digest)), ("canonical_pr_number", json!(pr)), ("canonical_pr_url", json!(url)), ("lease_owner", json!(lease))] {
        evidence[key] = value;
    }
    db.close().await;
    (outcome, evidence)
}

#[test]
#[ignore = "only the scoped supervisor may run this with a temporary world"]
fn delivery_fake_forge_worker() {
    eprintln!("M256 stage=worker-enter pid={}", std::process::id());
    let world = PathBuf::from(
        std::env::var_os("CF_DELIVERY_FIXTURE_WORLD").expect("supervised worker only"),
    );
    assert_eq!(
        std::fs::read_to_string(world.join("owner")).unwrap(),
        std::env::var("CF_DELIVERY_FIXTURE_OWNER").unwrap()
    );
    assert_eq!(
        PathBuf::from(std::env::var_os("HOME").unwrap()),
        world.join("home")
    );
    assert!(std::env::var_os("GH_TOKEN").is_none());
    assert!(std::env::var_os("GITHUB_TOKEN").is_none());
    let phase = std::env::var("CF_DELIVERY_FIXTURE_PHASE").unwrap();
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !world.join(format!("{phase}-start")).exists() {
        assert!(
            Instant::now() < start_deadline,
            "supervisor did not attach process-tree ownership"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    if phase == "survivor" {
        // Inherits only this worker's sanitized environment and owned group/job.
        let _descendant = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", DESCENDANT, "--ignored", "--nocapture"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !world.join("descendant-ready").exists() {
            assert!(Instant::now() < deadline, "descendant did not become ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        return; // The owner exits first; its live descendant must still be reclaimed.
    }
    eprintln!("M256 stage=runtime-build phase={phase}");
    worker_runtime().block_on(async {
        eprintln!("M256 stage=git-world-init phase={phase}");
        init_world(&world);
        eprintln!("M256 stage=forge-open phase={phase}");
        let forge = FakeForge::open(&world).await;
        eprintln!("M256 stage=delivery-run phase={phase}");
        if phase == "ci-failure" || phase == "ci-pending" {
            let state = if phase == "ci-failure" {
                "failure"
            } else {
                "pending"
            };
            std::fs::write(world.join("ci-state"), state).unwrap();
        }
        if phase == "ci-resume" {
            std::fs::write(world.join("ci-state"), "success").unwrap();
        }
        if phase == "wrong-tag" {
            std::fs::write(world.join("wrong-tag"), "synthetic").unwrap();
        }
        if phase == "recover" {
            assert_eq!(local_receipt(&world).state, "intent_release");
            assert_eq!(forge.counts().await, (1, 1, 1));
        }
        let (outcome, slice2) = if phase.starts_with("slice2-") {
            slice2_run(&world, &forge, &phase).await
        } else {
            (run_delivery(&world, &forge).await, serde_json::Value::Null)
        };
        if phase == "ci-failure" || phase == "ci-pending" || phase == "slice2-failure" {
            assert_blocked(&outcome);
            assert_eq!(forge.counts().await, (1, 0, 0));
            assert!(!outcome
                .steps
                .iter()
                .any(|s| ["merge", "release"].contains(&s.step.as_str()) && s.status == "ok"));
        } else if phase == "wrong-tag" {
            assert_blocked(&outcome);
            assert_eq!(outcome.reached_state, "release_triggered");
            assert!(
                outcome
                    .steps
                    .iter()
                    .any(|s| s.detail.contains("does not include delivery commit")),
                "{outcome:?}"
            );
            forge.assert_single_dispatches().await;
        } else {
            assert_eq!(outcome.final_state, "delivered", "{outcome:?}");
            assert_eq!(outcome.reached_state, "live_verified");
            forge.assert_single_dispatches().await;
            assert_eq!(local_receipt(&world).state, "release_triggered");
        }
        std::fs::write(
            world.join(format!("{phase}-result.json")),
            serde_json::to_vec(&json!({
                "pid": std::process::id(), "outcome": outcome, "slice2": slice2,
            }))
            .unwrap(),
        )
        .unwrap();
        forge.db.close().await;
    });
}

#[test]
#[ignore = "bounded owned descendant for supervisor cleanup regression"]
fn owned_survivor_descendant() {
    let world =
        PathBuf::from(std::env::var_os("CF_DELIVERY_FIXTURE_WORLD").expect("supervised only"));
    assert_eq!(
        std::fs::read_to_string(world.join("owner")).unwrap(),
        std::env::var("CF_DELIVERY_FIXTURE_OWNER").unwrap()
    );
    std::fs::write(
        world.join("descendant-ready"),
        std::process::id().to_string(),
    )
    .unwrap();
    // Safety net for the deliberately broken red-first supervisor: self-expire
    // without touching files again; never leave a permanent process on red.
    std::thread::sleep(Duration::from_secs(6));
}

struct Worker {
    child: Child,
    tree: StdProcessTree,
    reaped: bool,
    log: PathBuf,
    phase: String,
}

impl Worker {
    fn spawn(world: &Path, phase: &str) -> Self {
        let log = world.join(format!("{phase}.log"));
        let output = std::fs::File::create(&log).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", WORKER, "--ignored", "--nocapture"])
            .env_clear()
            .current_dir(world)
            .env("CF_DELIVERY_FIXTURE_WORLD", world)
            .env(
                "CF_DELIVERY_FIXTURE_OWNER",
                std::fs::read_to_string(world.join("owner")).unwrap(),
            )
            .env("CF_DELIVERY_FIXTURE_PHASE", phase)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", world.join("home"))
            .env("USERPROFILE", world.join("home"))
            .env("XDG_CONFIG_HOME", world.join("config"))
            .env("XDG_DATA_HOME", world.join("data"))
            .env("XDG_CACHE_HOME", world.join("cache"))
            .env("APPDATA", world.join("config"))
            .env("LOCALAPPDATA", world.join("data"))
            .env("TMPDIR", world.join("tmp"))
            .env("TMP", world.join("tmp"))
            .env("TEMP", world.join("tmp"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", world.join("empty-gitconfig"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_CONFIG_COUNT", "5")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", world.join("empty-hooks"))
            .env("GIT_CONFIG_KEY_1", "init.templateDir")
            .env("GIT_CONFIG_VALUE_1", world.join("empty-hooks"))
            .env("GIT_CONFIG_KEY_2", "credential.helper")
            .env("GIT_CONFIG_VALUE_2", "")
            .env("GIT_CONFIG_KEY_3", "commit.gpgSign")
            .env("GIT_CONFIG_VALUE_3", "false")
            .env("GIT_CONFIG_KEY_4", "tag.gpgSign")
            .env("GIT_CONFIG_VALUE_4", "false")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output);
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        isolate_std_process_tree(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let tree = match StdProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("could not own worker tree: {error}");
            }
        };
        // The worker cannot spawn git until its group/job is owned.
        let worker = Self {
            child,
            tree,
            reaped: false,
            log,
            phase: phase.into(),
        };
        std::fs::write(world.join(format!("{phase}-start")), "owned").unwrap();
        worker
    }

    fn wait(&mut self) {
        let started = Instant::now();
        let mut last_progress = started;
        let mut stages_seen = 0;
        loop {
            if self.exited_without_reaping().unwrap() {
                let status = self.terminate_then_reap().unwrap();
                self.assert_reaped();
                assert!(
                    status.success(),
                    "worker failed: {}",
                    std::fs::read_to_string(&self.log).unwrap()
                );
                return;
            }
            // Lossy: the worker may be mid-write when this polls its log.
            let log = String::from_utf8_lossy(&std::fs::read(&self.log).unwrap()).into_owned();
            let stages = worker_stage_count(&log);
            if stages > stages_seen {
                stages_seen = stages;
                last_progress = Instant::now();
            }
            assert!(
                !worker_deadline_passed(started, last_progress, Instant::now()),
                "{}",
                worker_diagnostic(&self.phase, self.child.id(), started.elapsed(), &log)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    fn exited_without_reaping(&mut self) -> std::io::Result<bool> {
        assert!(
            !self.reaped,
            "an already reaped PID grants no group-signal authority"
        );
        // WNOWAIT preserves this owned child's PID even when it is a zombie.
        // Therefore the PGID cannot be re-used until after our group cleanup.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { info.si_pid() } != 0)
    }

    #[cfg(not(unix))]
    fn exited_without_reaping(&mut self) -> std::io::Result<bool> {
        // On Windows the Job kernel handle, not a reusable PID, owns the tree.
        Ok(self.child.try_wait()?.is_some())
    }

    fn terminate_then_reap(&mut self) -> std::io::Result<std::process::ExitStatus> {
        assert!(
            !self.reaped,
            "never signal a group after releasing its leader PID"
        );
        #[cfg(target_os = "macos")]
        let no_signal_needed =
            self.exited_without_reaping()? && self.only_reserved_leader_remains()?;
        #[cfg(not(target_os = "macos"))]
        let no_signal_needed = false;
        if !no_signal_needed {
            self.tree.terminate(&mut self.child)?;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.exited_without_reaping()? {
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "terminated worker did not exit",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }

    #[cfg(target_os = "macos")]
    fn only_reserved_leader_remains(&self) -> std::io::Result<bool> {
        assert!(!self.reaped);
        // Darwin refuses SIGKILL with EPERM when the group contains only its
        // zombie leader. Ask libproc for this exact still-reserved group, not
        // all system processes. A full/failed observation is not permission.
        let mut pids = [0_i32; 256];
        let count = unsafe {
            libc::proc_listpgrppids(
                self.child.id() as i32,
                pids.as_mut_ptr().cast(),
                std::mem::size_of_val(&pids) as i32,
            )
        };
        reserved_leader_is_only_member(count, &pids, self.child.id())
    }

    fn assert_reaped(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.tree.active_process_count(&mut self.child).unwrap() != 0 {
            assert!(
                Instant::now() < deadline,
                "worker process tree was not reclaimed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !self.reaped {
            // No Unix path may call Child::try_wait first: even normal owner
            // exit retains its PID until this owned group has been terminated.
            let _ = self.terminate_then_reap();
        }
    }
}

fn supervised_world() -> tempfile::TempDir {
    let world = tempfile::Builder::new()
        .prefix("cf-delivery-forge-")
        .tempdir()
        .unwrap();
    for name in ["home", "config", "data", "cache", "tmp", "empty-hooks"] {
        std::fs::create_dir(world.path().join(name)).unwrap();
    }
    std::fs::write(world.path().join("owner"), uuid::Uuid::new_v4().to_string()).unwrap();
    std::fs::write(world.path().join("empty-gitconfig"), "").unwrap();
    world
}

fn result(world: &Path, phase: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(world.join(format!("{phase}-result.json"))).unwrap())
        .unwrap()
}

fn close_world(world: tempfile::TempDir) {
    // Windows refuses to delete a file or directory while any handle to it
    // lacks FILE_SHARE_DELETE, and it holds every process's working directory
    // that way. Workers and the survivor descendant run with this world as
    // their working directory. The Job's ActiveProcesses count (what
    // `active_process_count` reads) drops when a member leaves the job, which
    // can precede the kernel closing that member's handles; Defender may also
    // briefly open files we just wrote. Deleting the world in that window
    // fails with ERROR_SHARING_VIOLATION (os error 32) although the tree is
    // already reclaimed. Retry only that error and only for a bounded time:
    // any other error, or a violation that outlives the budget, still fails.
    let path = world.keep();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut backoff = Duration::from_millis(10);
    loop {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => break,
            Err(error) if is_sharing_violation(&error) && Instant::now() < deadline => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(250));
            }
            Err(error) => panic!("could not remove owned world {}: {error:?}", path.display()),
        }
    }
    assert!(
        !path.exists(),
        "only this owned world must be fully removed"
    );
}

#[cfg(windows)]
fn is_sharing_violation(error: &std::io::Error) -> bool {
    error.raw_os_error()
        == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
}

#[cfg(not(windows))]
fn is_sharing_violation(_error: &std::io::Error) -> bool {
    // Unix unlinks open files and working directories; raw 32 is EPIPE there.
    false
}

/// Opens `path` without FILE_SHARE_DELETE, exactly as Windows holds a process's
/// working directory: the handle a terminated survivor keeps on this world
/// until the kernel finishes closing its handles.
#[cfg(windows)]
fn hold_without_delete_sharing(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000; // required to open a directory
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap()
}

#[test]
#[cfg(windows)]
fn close_world_outlasts_a_transient_sharing_violation() {
    let world = supervised_world();
    let held = hold_without_delete_sharing(world.path());
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        drop(held);
    });
    close_world(world);
    release.join().unwrap();
}

#[test]
#[cfg(windows)]
fn close_world_still_fails_when_the_sharing_violation_persists() {
    let world = supervised_world();
    let path = world.path().to_path_buf();
    let held = hold_without_delete_sharing(&path);
    let started = Instant::now();
    let closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| close_world(world)));
    assert!(closed.is_err(), "a lasting sharing violation must still fail");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "teardown retry must stay bounded"
    );
    drop(held);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn ci_not_green_never_merges_or_releases() {
    for phase in ["ci-failure", "ci-pending"] {
        let world = supervised_world();
        Worker::spawn(world.path(), phase).wait();
        assert_eq!(result(world.path(), phase)["outcome"]["pr_number"], 1);
        close_world(world);
    }
}

#[test]
fn e2e004_ci_failure_recovers_same_pr_and_artifact() {
    let world = supervised_world();
    Worker::spawn(world.path(), "ci-failure").wait();
    let failed = result(world.path(), "ci-failure");
    Worker::spawn(world.path(), "ci-resume").wait();
    let resumed = result(world.path(), "ci-resume");
    assert_ne!(failed["pid"], resumed["pid"]);
    for field in ["branch", "commit_sha", "pr_number", "pr_url"] {
        assert_eq!(failed["outcome"][field], resumed["outcome"][field]);
        assert!(!resumed["outcome"][field].is_null());
    }
    let artifact: serde_json::Value = serde_json::from_slice(
        &std::fs::read(world.path().join("artifact-receipt.json")).unwrap(),
    ).unwrap();
    assert_eq!(artifact["merge_sha"], resumed["outcome"]["commit_sha"]);
    let content = std::fs::read(world.path().join("synthetic-artifact.txt")).unwrap();
    assert_eq!(artifact["artifact_sha256"], format!("{:x}", sha2::Sha256::digest(&content)));
    assert_eq!(String::from_utf8(content).unwrap(), git(
        &world.path().join("origin.git"),
        &["show", &format!("{}:app.rs", artifact["merge_sha"].as_str().unwrap())],
    ).unwrap());
    assert_eq!(artifact["synthetic"], true);
    assert_eq!(artifact.as_object().unwrap().len(), 3);
    Worker::spawn(world.path(), "retry").wait();
    assert_eq!(artifact, serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(world.path().join("artifact-receipt.json")).unwrap(),
    ).unwrap());
    close_world(world);
}

#[test]
fn e2e004_steer_reconnect_repair_resumes_same_durable_run() {
    let world = supervised_world();
    Worker::spawn(world.path(), "slice2-failure").wait();
    let failed = result(world.path(), "slice2-failure");
    assert_eq!(failed["outcome"]["pr_number"], 1);
    assert_ne!(failed["outcome"]["final_state"], "delivered");
    assert_eq!(failed["slice2"]["lease_owner"], serde_json::Value::Null);
    assert_eq!(failed["slice2"]["provider_requests"], 2);
    assert_eq!(failed["slice2"]["verification_exits"], json!([101, 0]));
    assert_eq!(failed["slice2"]["steers"], json!(["accept: double(7) = 14", "correct: multiply, do not add"]));
    Worker::spawn(world.path(), "slice2-resume").wait();
    let resumed = result(world.path(), "slice2-resume");
    assert_ne!(failed["pid"], resumed["pid"]);
    for field in ["objective_id", "run_id", "change_set_digest", "canonical_pr_number", "canonical_pr_url"] {
        assert_eq!(failed["slice2"][field], resumed["slice2"][field], "identity drift: {field}");
        assert!(!resumed["slice2"][field].is_null(), "missing identity: {field}");
    }
    assert_eq!(resumed["slice2"]["lease_owner"], serde_json::Value::Null);
    assert_eq!(resumed["outcome"]["final_state"], "delivered");
    let artifact: serde_json::Value = serde_json::from_slice(&std::fs::read(world.path().join("artifact-receipt.json")).unwrap()).unwrap();
    assert_eq!(artifact["merge_sha"], resumed["outcome"]["commit_sha"]);
    let content = std::fs::read(world.path().join("synthetic-artifact.txt")).unwrap();
    assert_eq!(artifact["artifact_sha256"], format!("{:x}", sha2::Sha256::digest(&content)));
    assert!(String::from_utf8(content).unwrap().contains("value * 2"));
    Worker::spawn(world.path(), "slice2-retry").wait();
    let retry = result(world.path(), "slice2-retry");
    assert_eq!(retry["slice2"], resumed["slice2"]);
    close_world(world);
}

#[test]
fn wrong_release_tag_head_never_claims_live() {
    let world = supervised_world();
    Worker::spawn(world.path(), "wrong-tag").wait();
    close_world(world);
}

#[test]
fn same_identity_retry_reopens_persistent_forge_without_duplicate_mutations() {
    let world = supervised_world();
    Worker::spawn(world.path(), "success").wait();
    Worker::spawn(world.path(), "retry").wait();
    let first = result(world.path(), "success");
    let second = result(world.path(), "retry");
    assert_ne!(first["pid"], second["pid"]);
    for field in [
        "branch",
        "commit_sha",
        "pr_number",
        "pr_url",
        "release_receipt",
    ] {
        assert_eq!(
            first["outcome"][field], second["outcome"][field],
            "identity drift: {field}"
        );
    }
    close_world(world);
}

#[test]
fn preexisting_dirty_file_survives_delivery() {
    let world = supervised_world();
    Worker::spawn(world.path(), "success").wait();
    close_world(world);
}

#[test]
fn supervisor_reclaims_owned_descendant_after_main_worker_exits() {
    let world = supervised_world();
    let mut worker = Worker::spawn(world.path(), "survivor");
    let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.wait()));
    let survivor_after_wait = worker.tree.active_process_count(&mut worker.child).unwrap() != 0;
    // Red-first safety: the old implementation has already reaped the leader.
    // Never signal that possibly reusable PGID. Let our fixed-duration child
    // self-expire, then clean this exact temp world and only then fail the test.
    let safety_deadline = Instant::now() + Duration::from_secs(8);
    while worker.tree.active_process_count(&mut worker.child).unwrap() != 0 {
        assert!(
            Instant::now() < safety_deadline,
            "bounded descendant did not self-expire"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(worker);
    // On Windows the reclaimed descendant's working-directory handle on this
    // world can outlive the Job's zero process count; close_world bounds that
    // sharing violation rather than relaxing the full-removal check.
    close_world(world);
    assert!(
        waited.is_ok() && !survivor_after_wait,
        "exited main worker must not exempt owned descendants from cleanup"
    );
}

#[test]
fn hardkill_after_forge_release_commit_reconciles_before_any_redispatch() {
    let world = supervised_world();
    let mut worker = Worker::spawn(world.path(), "crash");
    let old_pid = worker.child.id();
    let deadline = Instant::now() + Duration::from_secs(40);
    let marker = world.path().join("release-persisted");
    while !marker.exists() {
        assert!(
            !worker.exited_without_reaping().unwrap(),
            "worker exited before crash point: {}",
            std::fs::read_to_string(&worker.log).unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "no crash marker: {}",
            std::fs::read_to_string(&worker.log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        std::fs::read_to_string(marker)
            .unwrap()
            .parse::<u32>()
            .unwrap(),
        old_pid
    );
    assert!(!worker.terminate_then_reap().unwrap().success());
    worker.assert_reaped();
    assert!(
        !world.path().join("crash-result.json").exists(),
        "no completed local outcome may exist at crash point"
    );
    drop(worker);
    Worker::spawn(world.path(), "recover").wait();
    assert_ne!(result(world.path(), "recover")["pid"], old_pid);
    close_world(world);
}
