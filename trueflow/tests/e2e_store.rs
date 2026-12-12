use anyhow::{Context, Result};
use std::fs;
use std::future::Future;
use std::sync::{Arc, Barrier};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::thread;

use trueflow::store::{FileStore, ReviewStore, StoreBackendKind};
use trueflow_test_support::*;

fn block_on_local<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = TaskContext::from_waker(&waker);
    let mut future = std::pin::pin!(future);

    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

fn approved_repo_with_backend(name: &str, backend: StoreBackendKind) -> Result<TestRepo> {
    let repo = TestRepo::new(name)?;

    if backend == StoreBackendKind::Jsonl {
        repo.write(
            "trueflow.toml",
            "[store]\nbackend = \"jsonl\"\n[scan]\nignore_names = [\"trueflow.toml\"]\n",
        )?;
    }

    repo.write("src/lib.rs", "pub fn core() {}\n")?;
    repo.commit_all("Add lib")?;

    let output = repo.run(&["review", "--all", "--json"])?;
    let (hash, path) = first_block_info(&output)?;
    repo.run(&[
        "mark",
        "--fingerprint",
        &hash,
        "--verdict",
        "approved",
        "--path",
        &path,
    ])?;

    let output = repo.run(&["review", "--all", "--json"])?;
    assert!(json_array(&output)?.is_empty());
    Ok(repo)
}

#[test]
fn test_review_fails_closed_after_malformed_rejection() -> Result<()> {
    let repo = approved_repo_with_backend("malformed_rejection", StoreBackendKind::Jsonl)?;
    let store = FileStore::for_root(&repo.path)?;
    assert_eq!(store.backend_kind(), StoreBackendKind::Jsonl);
    let approval = store.read_history()?.remove(0);
    let mut rejection = serde_json::to_value(&approval)?;
    rejection["id"] = serde_json::json!("malformed-rejection");
    rejection["verdict"] = serde_json::json!("rejected");
    rejection["timestamp"] = serde_json::json!(approval.timestamp + 1);
    rejection["identity"] = serde_json::json!({"type": "email"});

    // A blank line must not shift the reported physical line of the bad record.
    let content = format!(
        "{}\n\n{}\n",
        serde_json::to_string(&approval)?,
        serde_json::to_string(&rejection)?,
    );
    fs::write(store.db_path(), &content)?;

    let stderr = repo.run_err(&["review", "--all", "--json"])?;
    assert!(
        stderr.contains("line 3"),
        "history corruption must identify its physical line: {stderr}"
    );
    let error = store
        .read_history()
        .err()
        .context("a malformed rejection must not leave the earlier approval authoritative")?;
    assert!(
        error.to_string().contains("line 3"),
        "history corruption must identify its physical line: {error:#}"
    );
    assert_eq!(fs::read_to_string(store.db_path())?, content);
    Ok(())
}

#[test]
fn test_review_fails_closed_on_truncated_db_tail() -> Result<()> {
    let repo = approved_repo_with_backend("truncated_db_tail", StoreBackendKind::Jsonl)?;
    let store = FileStore::for_root(&repo.path)?;
    assert_eq!(store.backend_kind(), StoreBackendKind::Jsonl);
    let mut content = fs::read_to_string(store.db_path())?;
    // Invalid JSON has no decoded declaration shape, but is still authoritative
    // history corruption rather than an ignorable interrupted write.
    content.push_str("{\"verdict\":\"rejected\",\"id\":\"torn\"");
    fs::write(store.db_path(), &content)?;

    let stderr = repo.run_err(&["review", "--all", "--json"])?;
    assert!(
        stderr.contains("line 2"),
        "the truncated tail must identify its physical line: {stderr}"
    );
    let error = store
        .read_history()
        .err()
        .context("syntactically malformed JSON must fail history loading")?;
    assert!(
        error.to_string().contains("line 2"),
        "the truncated tail must identify its physical line: {error:#}"
    );
    assert_eq!(fs::read_to_string(store.db_path())?, content);
    Ok(())
}

#[test]
fn turso_store_fails_closed_on_corrupted_database_file() -> Result<()> {
    let repo = approved_repo_with_backend("turso_corrupted_db", StoreBackendKind::Turso)?;
    let store = FileStore::open_readonly_for_root(&repo.path)?;
    assert_eq!(store.backend_kind(), StoreBackendKind::Turso);
    let db_path = store.db_path();
    assert!(db_path.is_file());

    let garbage = b"not a valid sqlite or turso database file at all";
    fs::write(&db_path, garbage)?;

    let stderr = repo.run_err(&["review", "--all", "--json"])?;
    assert!(
        !stderr.trim().is_empty(),
        "corrupted TursoDB must report an error"
    );
    assert!(
        store.read_history().is_err(),
        "corrupted TursoDB must fail closed rather than returning empty history"
    );
    assert_eq!(
        fs::read(&db_path)?,
        garbage,
        "corrupted TursoDB file must not be silently wiped or rewritten"
    );

    Ok(())
}

#[test]
fn turso_store_fails_closed_on_unsupported_schema_version() -> Result<()> {
    let repo = approved_repo_with_backend("turso_unsupported_schema", StoreBackendKind::Turso)?;
    let store = FileStore::open_readonly_for_root(&repo.path)?;
    let db_path = store.db_path();
    let db_path_str = db_path.to_str().context("utf-8 db path")?.to_string();

    block_on_local(async move {
        let db = turso::Builder::new_local(&db_path_str).build().await?;
        let conn = db.connect()?;
        conn.execute(
            "UPDATE schema_meta SET value = '99' WHERE key = 'schema_version'",
            (),
        )
        .await?;
        drop(conn);
        drop(db);
        Ok::<(), anyhow::Error>(())
    })?;

    let stderr = repo.run_err(&["review", "--all", "--json"])?;
    assert!(
        stderr.contains("unsupported TursoDB schema version 99"),
        "expected unsupported schema version error, got: {stderr}"
    );
    let log_err = repo.run_err(&["log"])?;
    assert!(
        log_err.contains("unsupported TursoDB schema version 99"),
        "expected unsupported schema version error on log, got: {log_err}"
    );

    Ok(())
}

#[test]
fn dual_backend_e2e_parity_mark_review_log_feedback_reset_verify() -> Result<()> {
    struct WorkflowSnapshot {
        unreviewed_after_approve: Vec<serde_json::Value>,
        log_verdicts: Vec<String>,
        first_feedback_notes: Vec<String>,
        reset_removed_count: u64,
        log_after_reset_count: usize,
        second_feedback_notes: Vec<String>,
        verify_stdout: String,
    }

    let run_workflow = |name: &str, backend: StoreBackendKind| -> Result<WorkflowSnapshot> {
        let repo = TestRepo::new(name)?;

        if backend == StoreBackendKind::Jsonl {
            repo.write(
                "trueflow.toml",
                "[store]\nbackend = \"jsonl\"\n[scan]\nignore_names = [\"trueflow.toml\"]\n",
            )?;
        }

        repo.git(&["config", "user.email", "alice@example.com"])?;
        repo.write(
            "src/lib.rs",
            "pub fn alpha() -> i32 { 1 }\n\npub fn beta() -> i32 { 2 }\n",
        )?;
        repo.commit_all("Commit 1")?;

        let scan1 = json_array(&repo.run(&["scan", "--json"])?)?;
        let blocks = scan1[0]["blocks"].as_array().context("blocks array")?;
        let alpha_hash = blocks[0]["hash"]
            .as_str()
            .context("alpha hash")?
            .to_string();
        let alpha_line = blocks[0]["start_line"]
            .as_u64()
            .context("alpha line")?
            .to_string();
        let beta_hash = blocks[1]["hash"].as_str().context("beta hash")?.to_string();
        let beta_line = blocks[1]["start_line"]
            .as_u64()
            .context("beta line")?
            .to_string();

        repo.run(&[
            "mark",
            "--fingerprint",
            &alpha_hash,
            "--verdict",
            "approved",
            "--path",
            "src/lib.rs",
            "--line",
            &alpha_line,
        ])?;
        repo.run(&[
            "mark",
            "--fingerprint",
            &beta_hash,
            "--verdict",
            "comment",
            "--path",
            "src/lib.rs",
            "--line",
            &beta_line,
            "--note",
            "check beta overflow",
        ])?;

        let unreviewed_after_approve = json_array(&repo.run(&["review", "--all", "--json"])?)?;
        let log_items = json_array(&repo.run(&["log", "--all", "--json"])?)?;
        let log_verdicts = log_items
            .iter()
            .map(|item| item["verdict"].as_str().unwrap_or_default().to_string())
            .collect();

        let first_feedback =
            json_array(&repo.run(&["feedback", "--since", "last", "--format", "json"])?)?;
        let first_feedback_notes = first_feedback
            .iter()
            .flat_map(|entry| entry["reviews"].as_array().into_iter().flatten())
            .filter_map(|review| review["note"].as_str().map(str::to_string))
            .collect();

        // Advance to Commit 2 with a new comment from Alice and another from
        // Bob, then reset Alice.
        repo.write(
            "src/lib.rs",
            "pub fn alpha() -> i32 { 1 }\n\npub fn beta() -> i32 { 3 }\n",
        )?;
        repo.commit_all("Commit 2")?;
        let scan2 = json_array(&repo.run(&["scan", "--json"])?)?;
        let beta2_hash = scan2[0]["blocks"][1]["hash"]
            .as_str()
            .context("beta2 hash")?
            .to_string();
        let beta2_line = scan2[0]["blocks"][1]["start_line"]
            .as_u64()
            .context("beta2 line")?
            .to_string();

        repo.git(&["config", "user.email", "bob@example.com"])?;
        repo.run(&[
            "mark",
            "--fingerprint",
            &beta2_hash,
            "--verdict",
            "comment",
            "--path",
            "src/lib.rs",
            "--line",
            &beta2_line,
            "--note",
            "bob survives reset",
        ])?;

        repo.git(&["config", "user.email", "alice@example.com"])?;
        repo.run(&[
            "mark",
            "--fingerprint",
            &beta2_hash,
            "--verdict",
            "comment",
            "--path",
            "src/lib.rs",
            "--line",
            &beta2_line,
            "--note",
            "alice removed on reset",
        ])?;

        let reset_json: serde_json::Value = serde_json::from_str(&repo.run(&["reset", "--json"])?)?;
        let reset_removed_count = reset_json["removed_count"]
            .as_u64()
            .context("removed_count")?;
        let log_after_reset_count = json_array(&repo.run(&["log", "--all", "--json"])?)?.len();

        let second_feedback =
            json_array(&repo.run(&["feedback", "--since", "last", "--format", "json"])?)?;
        let second_feedback_notes = second_feedback
            .iter()
            .flat_map(|entry| entry["reviews"].as_array().into_iter().flatten())
            .filter_map(|review| review["note"].as_str().map(str::to_string))
            .collect();

        let verify_stdout = repo.run(&["verify", "--all"])?;

        match backend {
            StoreBackendKind::Turso => {
                assert!(repo.path.join(".trueflow/cache/trueflow.db").is_file());
                assert!(!repo.path.join(".trueflow/reviews.jsonl").exists());
                assert!(!repo.path.join(".trueflow/feedback.cursor").exists());
            }
            StoreBackendKind::Jsonl => {
                assert!(repo.path.join(".trueflow/reviews.jsonl").is_file());
                assert!(repo.path.join(".trueflow/feedback.cursor").is_file());
                assert!(!repo.path.join(".trueflow/cache/trueflow.db").exists());
            }
        }

        Ok(WorkflowSnapshot {
            unreviewed_after_approve,
            log_verdicts,
            first_feedback_notes,
            reset_removed_count,
            log_after_reset_count,
            second_feedback_notes,
            verify_stdout,
        })
    };

    let turso = run_workflow("dual_parity_turso", StoreBackendKind::Turso)?;
    let jsonl = run_workflow("dual_parity_jsonl", StoreBackendKind::Jsonl)?;

    assert_eq!(
        turso.unreviewed_after_approve,
        jsonl.unreviewed_after_approve
    );
    assert_eq!(turso.log_verdicts, jsonl.log_verdicts);
    assert_eq!(turso.first_feedback_notes, jsonl.first_feedback_notes);
    assert_eq!(turso.reset_removed_count, jsonl.reset_removed_count);
    assert_eq!(turso.log_after_reset_count, jsonl.log_after_reset_count);
    assert_eq!(turso.second_feedback_notes, jsonl.second_feedback_notes);
    assert_eq!(turso.verify_stdout, jsonl.verify_stdout);
    Ok(())
}

#[test]
fn store_backend_and_path_precedence_cli_over_env_over_config() -> Result<()> {
    let repo = TestRepo::new("store_precedence_e2e")?;
    let config_db = repo.path.join("custom-stores/from-config.jsonl");
    let env_db = repo.path.join("custom-stores/from-env.db");
    let cli_db = repo.path.join("custom-stores/from-cli.db");

    repo.write(
        "trueflow.toml",
        "[store]\nbackend = \"jsonl\"\npath = \"custom-stores/from-config.jsonl\"\n",
    )?;
    repo.write("src/lib.rs", "pub fn alpha() {}\n")?;
    repo.commit_all("Initial")?;

    let hash_cfg = "1111111111111111111111111111111111111111111111111111111111111111";
    let hash_env = "2222222222222222222222222222222222222222222222222222222222222222";
    let hash_cli = "3333333333333333333333333333333333333333333333333333333333333333";

    // 1. Config selects JSONL at custom-stores/from-config.jsonl.
    repo.run(&["mark", "--fingerprint", hash_cfg, "--verdict", "approved"])?;
    assert!(config_db.is_file());
    assert_eq!(read_review_records(&config_db)?.len(), 1);

    // 2. Env overrides config to Turso at from-env.db.
    let env_db_str = env_db.to_str().context("env_db utf-8")?;
    repo.run_with_env(
        &["mark", "--fingerprint", hash_env, "--verdict", "approved"],
        &[
            ("TRUEFLOW_STORE_BACKEND", "turso"),
            ("TRUEFLOW_STORE_PATH", env_db_str),
        ],
    )?;
    assert!(env_db.is_file());
    let env_log = json_array(&repo.run_with_env(
        &["log", "--all", "--json"],
        &[
            ("TRUEFLOW_STORE_BACKEND", "turso"),
            ("TRUEFLOW_STORE_PATH", env_db_str),
        ],
    )?)?;
    assert_eq!(env_log.len(), 1);
    assert_eq!(env_log[0]["target"]["hash"].as_str(), Some(hash_env));

    // 3. CLI overrides env to Turso at from-cli.db.
    let cli_db_str = cli_db.to_str().context("cli_db utf-8")?;
    repo.run_with_env(
        &[
            "--store-backend",
            "turso",
            "--store-path",
            cli_db_str,
            "mark",
            "--fingerprint",
            hash_cli,
            "--verdict",
            "approved",
        ],
        &[
            ("TRUEFLOW_STORE_BACKEND", "jsonl"),
            ("TRUEFLOW_STORE_PATH", env_db_str),
        ],
    )?;
    assert!(cli_db.is_file());
    let cli_log = json_array(&repo.run(&[
        "--store-backend",
        "turso",
        "--store-path",
        cli_db_str,
        "log",
        "--all",
        "--json",
    ])?)?;
    assert_eq!(cli_log.len(), 1);
    assert_eq!(cli_log[0]["target"]["hash"].as_str(), Some(hash_cli));

    Ok(())
}

#[test]
fn invalid_config_fails_store_commands_before_opening_default_store() -> Result<()> {
    let repo = TestRepo::new("store_invalid_config")?;
    repo.write(
        "trueflow.toml",
        "[store]\nbackend = \"jsonl\"\n[tui]\nnot_a_real_key = true\n",
    )?;
    repo.write("src/lib.rs", "pub fn alpha() {}\n")?;
    repo.commit_all("Initial")?;

    let hash = "4444444444444444444444444444444444444444444444444444444444444444";
    let commands: [&[&str]; 3] = [
        &["log"],
        &["reset", "--dry-run"],
        &[
            "mark",
            "--fingerprint",
            hash,
            "--deleted-in",
            "HEAD",
            "--path",
            "src/lib.rs",
            "--line",
            "0",
        ],
    ];

    for args in commands {
        let stderr = repo.run_err(args)?;
        assert!(
            stderr.contains("Failed to parse merged config") && stderr.contains("not_a_real_key"),
            "{args:?} stderr: {stderr}"
        );
    }

    assert!(!repo.path.join(".trueflow/cache/trueflow.db").exists());
    assert!(!repo.path.join(".trueflow/reviews.jsonl").exists());
    Ok(())
}

#[test]
fn turso_store_concurrent_multiprocess_marks_preserve_every_record() -> Result<()> {
    let repo = TestRepo::new("turso_concurrent_multiprocess_marks")?;
    repo.write("src/lib.rs", "pub fn alpha() {}\n")?;
    repo.commit_all("Initial")?;

    let worker_count = 6usize;
    let barrier = Arc::new(Barrier::new(worker_count));
    let hashes: Vec<String> = (0..worker_count).map(|idx| format!("{idx:064x}")).collect();

    thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(worker_count);

        for hash in &hashes {
            let barrier = Arc::clone(&barrier);
            let repo = &repo;
            handles.push(scope.spawn(move || -> Result<()> {
                barrier.wait();
                repo.run(&["mark", "--fingerprint", hash, "--verdict", "approved"])?;

                Ok(())
            }));
        }

        for handle in handles {
            handle
                .join()
                .map_err(|panic| anyhow::anyhow!("concurrent mark worker panicked: {panic:?}"))??;
        }

        Ok(())
    })?;

    let records = read_repo_review_records(&repo.path)?;
    assert_eq!(
        records.len(),
        worker_count,
        "all concurrent subprocess marks must persist without loss"
    );
    let mut persisted_hashes: Vec<String> = records
        .iter()
        .map(|record| record_target_key(record).to_string())
        .collect();
    persisted_hashes.sort();
    let mut expected_hashes = hashes;
    expected_hashes.sort();
    assert_eq!(persisted_hashes, expected_hashes);
    Ok(())
}
