use super::*;
use mur_common::knowledge::*;
use tempfile::TempDir;

const TEST_DIM: i32 = 64;
/// Upper bound on waiting for a pruner to report it found the lock held.
const CONTENTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How often to check for that report while waiting.
const CONTENTION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

// Conformance suite — see store/vector/tests.rs
crate::vector_store_conformance!(LanceDbStore, make_store_for_conformance);

async fn make_store_for_conformance() -> LanceDbStore {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store.ensure_sources_table().await.unwrap();
    // Intentionally leak the TempDir: the LanceDB connection holds an open
    // handle and expects the directory to persist for the lifetime of the
    // `store` (which outlives this function). Conformance tests are few;
    // leaked temp dirs get cleaned by the OS on reboot.
    std::mem::forget(tmp);
    store
}

fn make_workflow(name: &str) -> Workflow {
    Workflow {
        base: mur_common::knowledge::KnowledgeBase {
            name: name.into(),
            description: format!("Workflow: {}", name),
            content: Content::Plain("workflow content".into()),
            ..Default::default()
        },
        steps: vec![],
        variables: vec![],
        source_sessions: vec![],
        trigger: String::new(),
        tools: vec![],
        published_version: 0,
        permission: Default::default(),
        schedule: None,
        id: None,
        notify: None,
        requires: vec![],
    }
}

fn random_embedding() -> Vec<f32> {
    (0..TEST_DIM as usize)
        .map(|i| (i as f32 * 0.01).sin())
        .collect()
}

#[tokio::test]
async fn test_build_and_search() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();

    let workflows = vec![
        (make_workflow("wf-a"), random_embedding()),
        (make_workflow("wf-b"), {
            let mut v = random_embedding();
            v[0] += 1.0;
            v
        }),
    ];

    store.build_unified_index(&workflows).await.unwrap();

    let results = store.search(&random_embedding(), 5, None).await.unwrap();
    assert!(!results.is_empty());
    assert_eq!(results[0].name, "wf-a");
    assert_eq!(results[0].item_type, "workflow");
}

#[tokio::test]
async fn test_empty_index() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let results = store.search(&random_embedding(), 5, None).await.unwrap();
    assert!(results.is_empty());
}

#[tokio::test]
async fn test_rebuild_index() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();

    let first = vec![(make_workflow("first"), random_embedding())];
    store.build_unified_index(&first).await.unwrap();

    let second = vec![
        (make_workflow("second"), random_embedding()),
        (make_workflow("third"), {
            let mut v = random_embedding();
            v[0] += 0.5;
            v
        }),
    ];
    store.build_unified_index(&second).await.unwrap();

    let results = store.search(&random_embedding(), 10, None).await.unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.name != "first"));
}

#[tokio::test]
async fn open_or_create_sources_table_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    // First call creates
    store.ensure_sources_table().await.unwrap();
    // Second call is a no-op
    store.ensure_sources_table().await.unwrap();
    // Row count zero
    let c = <LanceDbStore as VectorStore>::count(&store, None)
        .await
        .unwrap();
    assert_eq!(c, 0);
}

#[tokio::test]
async fn sources_upsert_and_search_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store.ensure_sources_table().await.unwrap();

    let now = chrono::Utc::now();
    let mk_chunk = |id: &str, ext: &str, text: &str, embed: Vec<f32>| -> super::EmbeddedChunk {
        super::EmbeddedChunk {
            chunk_id: id.into(),
            source_id: "obsidian:test".into(),
            external_id: ext.into(),
            ordinal: 0,
            text: text.into(),
            heading_path: vec!["Section".into()],
            char_range: (0, text.len()),
            updated_at: now,
            embedding: embed,
        }
    };

    let v_a: Vec<f32> = (0..TEST_DIM as usize)
        .map(|i| (i as f32 * 0.01).sin())
        .collect();
    let v_b: Vec<f32> = (0..TEST_DIM as usize)
        .map(|i| (i as f32 * 0.01).cos())
        .collect();

    <LanceDbStore as super::VectorStore>::upsert(
        &store,
        &[mk_chunk("c1", "doc-a", "alpha text", v_a.clone())],
    )
    .await
    .unwrap();
    <LanceDbStore as super::VectorStore>::upsert(
        &store,
        &[mk_chunk("c2", "doc-b", "bravo text", v_b.clone())],
    )
    .await
    .unwrap();

    let hits = <LanceDbStore as super::VectorStore>::search(
        &store,
        &v_a,
        5,
        &super::SearchFilter::default(),
    )
    .await
    .unwrap();
    assert!(!hits.is_empty(), "expected hits");
    assert_eq!(hits[0].chunk_id, "c1");
    assert_eq!(hits[0].source_id, "obsidian:test");
    assert_eq!(hits[0].external_id, "doc-a");
    assert_eq!(hits[0].heading_path, vec!["Section".to_string()]);
}

#[tokio::test]
async fn sources_list_external_ids_and_count_work() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let now = chrono::Utc::now();
    let zeros = vec![0.0_f32; TEST_DIM as usize];

    let chunks: Vec<super::EmbeddedChunk> = (0..3)
        .map(|i| super::EmbeddedChunk {
            chunk_id: format!("cid-{i}"),
            source_id: "obsidian:test".into(),
            external_id: format!("doc-{i}"),
            ordinal: 0,
            text: "x".into(),
            heading_path: vec![],
            char_range: (0, 1),
            updated_at: now,
            embedding: zeros.clone(),
        })
        .collect();

    <LanceDbStore as super::VectorStore>::upsert(&store, &chunks)
        .await
        .unwrap();

    let ids = <LanceDbStore as super::VectorStore>::list_external_ids(&store, "obsidian:test")
        .await
        .unwrap();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(sorted, vec!["doc-0", "doc-1", "doc-2"]);

    let all = <LanceDbStore as super::VectorStore>::count(&store, None)
        .await
        .unwrap();
    assert_eq!(all, 3);

    let scoped = <LanceDbStore as super::VectorStore>::count(&store, Some("obsidian:test"))
        .await
        .unwrap();
    assert_eq!(scoped, 3);

    let other = <LanceDbStore as super::VectorStore>::count(&store, Some("nope"))
        .await
        .unwrap();
    assert_eq!(other, 0);
}

fn dim_chunk(id: &str, dim: usize) -> super::EmbeddedChunk {
    super::EmbeddedChunk {
        chunk_id: id.into(),
        source_id: "skill".into(),
        external_id: id.into(),
        ordinal: 0,
        text: "t".into(),
        heading_path: vec![],
        char_range: (0, 1),
        updated_at: chrono::Utc::now(),
        embedding: vec![0.5_f32; dim],
    }
}

#[tokio::test]
async fn sources_upsert_rejects_wrong_embedding_len_without_deleting() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    <LanceDbStore as super::VectorStore>::upsert(&store, &[dim_chunk("c1", TEST_DIM as usize)])
        .await
        .unwrap();

    let err = <LanceDbStore as super::VectorStore>::upsert(
        &store,
        &[dim_chunk("c1", TEST_DIM as usize * 2)],
    )
    .await;
    assert!(err.is_err(), "mismatched embedding must be rejected");
    let c = <LanceDbStore as super::VectorStore>::count(&store, None)
        .await
        .unwrap();
    assert_eq!(c, 1, "existing row must survive a rejected upsert");
}

#[tokio::test]
async fn sources_upsert_rejects_table_dim_mismatch_without_deleting() {
    let tmp = TempDir::new().unwrap();
    // Table created at 2x dims (e.g. an old 2560-dim index)...
    let old = LanceDbStore::open(tmp.path(), TEST_DIM * 2).await.unwrap();
    <LanceDbStore as super::VectorStore>::upsert(&old, &[dim_chunk("c1", TEST_DIM as usize * 2)])
        .await
        .unwrap();
    drop(old);

    // ...then config changes to TEST_DIM (e.g. 1024).
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let err =
        <LanceDbStore as super::VectorStore>::upsert(&store, &[dim_chunk("c1", TEST_DIM as usize)])
            .await
            .expect_err("dimension mismatch with table must be rejected");
    assert!(
        err.to_string().contains("reindex-vec"),
        "error should say how to fix: {err}"
    );

    let reopened = LanceDbStore::open(tmp.path(), TEST_DIM * 2).await.unwrap();
    let c = <LanceDbStore as super::VectorStore>::count(&reopened, None)
        .await
        .unwrap();
    assert_eq!(c, 1, "existing row must survive a rejected upsert");
}

#[tokio::test]
async fn sources_delete_operations_work() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let now = chrono::Utc::now();
    let zeros = vec![0.0_f32; TEST_DIM as usize];

    let chunks: Vec<super::EmbeddedChunk> = (0..4)
        .map(|i| super::EmbeddedChunk {
            chunk_id: format!("cid-{i}"),
            source_id: if i < 2 {
                "src:a".into()
            } else {
                "src:b".into()
            },
            external_id: format!("doc-{i}"),
            ordinal: 0,
            text: "x".into(),
            heading_path: vec![],
            char_range: (0, 1),
            updated_at: now,
            embedding: zeros.clone(),
        })
        .collect();

    <LanceDbStore as super::VectorStore>::upsert(&store, &chunks)
        .await
        .unwrap();

    <LanceDbStore as super::VectorStore>::delete_by_external_ids(
        &store,
        "src:a",
        &["doc-0".to_string()],
    )
    .await
    .unwrap();
    let remaining_a = <LanceDbStore as super::VectorStore>::list_external_ids(&store, "src:a")
        .await
        .unwrap();
    assert_eq!(remaining_a, vec!["doc-1"]);

    <LanceDbStore as super::VectorStore>::delete_by_source(&store, "src:b")
        .await
        .unwrap();
    let remaining_b = <LanceDbStore as super::VectorStore>::list_external_ids(&store, "src:b")
        .await
        .unwrap();
    assert!(remaining_b.is_empty());

    let still_a = <LanceDbStore as super::VectorStore>::list_external_ids(&store, "src:a")
        .await
        .unwrap();
    assert_eq!(still_a, vec!["doc-1"]);
}

#[tokio::test]
async fn test_unified_index_filters_by_item_type() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();

    let workflows = vec![(make_workflow("wf-a"), random_embedding())];
    store.build_unified_index(&workflows).await.unwrap();

    let results = store.search(&random_embedding(), 10, None).await.unwrap();
    assert_eq!(results.len(), 1);

    // Pattern rows no longer exist: the legacy filter yields nothing.
    let pat_results = store
        .search(&random_embedding(), 10, Some("pattern"))
        .await
        .unwrap();
    assert!(pat_results.is_empty());

    let wf_results = store
        .search(&random_embedding(), 10, Some("workflow"))
        .await
        .unwrap();
    assert_eq!(wf_results.len(), 1);
    assert!(wf_results.iter().all(|r| r.item_type == "workflow"));
}

fn text_chunk(id: &str, text: &str) -> super::EmbeddedChunk {
    super::EmbeddedChunk {
        text: text.into(),
        ..dim_chunk(id, TEST_DIM as usize)
    }
}

async fn stored_text(store: &LanceDbStore, id: &str) -> Vec<String> {
    use futures::TryStreamExt;
    use lancedb::query::{ExecutableQuery, QueryBase};
    let table = store.db.open_table(SOURCES_TABLE).execute().await.unwrap();
    let batches: Vec<_> = table
        .query()
        .only_if(format!("chunk_id = '{}'", id.replace('\'', "''")))
        .execute()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let mut out = Vec::new();
    for b in &batches {
        let col = b.column_by_name("text").unwrap();
        let col = col.as_any().downcast_ref::<StringArray>().unwrap();
        out.extend((0..b.num_rows()).map(|i| col.value(i).to_string()));
    }
    out
}

#[tokio::test]
async fn sources_upsert_replaces_an_existing_chunk_in_place() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store
        .upsert(&[text_chunk("c1", "old"), text_chunk("c2", "keep")])
        .await
        .unwrap();
    store.upsert(&[text_chunk("c1", "new")]).await.unwrap();

    assert_eq!(stored_text(&store, "c1").await, vec!["new".to_string()]);
    assert_eq!(stored_text(&store, "c2").await, vec!["keep".to_string()]);
    assert_eq!(store.count(None).await.unwrap(), 2);
}

#[tokio::test]
async fn sources_upsert_collapses_a_repeated_chunk_id_in_one_batch() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store
        .upsert(&[text_chunk("dup", "first"), text_chunk("dup", "last")])
        .await
        .unwrap();

    assert_eq!(stored_text(&store, "dup").await, vec!["last".to_string()]);
    assert_eq!(store.count(None).await.unwrap(), 1);
}

/// Append rows as-is, bypassing upsert, to seed states upsert itself must not
/// produce (e.g. a chunk_id stored twice by the old delete-then-add path).
async fn append_raw(store: &LanceDbStore, chunks: &[super::EmbeddedChunk]) {
    store.ensure_sources_table().await.unwrap();
    let refs: Vec<&super::EmbeddedChunk> = chunks.iter().collect();
    let batch = store.sources_batch(&refs).unwrap();
    let schema = batch.schema();
    let reader: Box<dyn arrow_array::RecordBatchReader + Send> =
        Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema));
    let table = store.db.open_table(SOURCES_TABLE).execute().await.unwrap();
    table.add(reader).execute().await.unwrap();
}

async fn sources_version(store: &LanceDbStore) -> u64 {
    let table = store.db.open_table(SOURCES_TABLE).execute().await.unwrap();
    table.version().await.unwrap()
}

#[tokio::test]
async fn sources_upsert_collapses_duplicates_already_in_the_table() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    append_raw(&store, &[text_chunk("c1", "a"), text_chunk("c1", "b")]).await;
    assert_eq!(stored_text(&store, "c1").await.len(), 2, "seeded duplicate");

    store.upsert(&[text_chunk("c1", "new")]).await.unwrap();

    assert_eq!(stored_text(&store, "c1").await, vec!["new".to_string()]);
}

#[tokio::test]
async fn sources_upsert_commits_exactly_one_table_version() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store
        .upsert(&[text_chunk("c1", "old"), text_chunk("c2", "keep")])
        .await
        .unwrap();
    let before = sources_version(&store).await;

    // A replace plus an insert: delete-then-add would commit two versions,
    // leaving a readable state with c1 gone.
    store
        .upsert(&[text_chunk("c1", "new"), text_chunk("c3", "added")])
        .await
        .unwrap();

    assert_eq!(sources_version(&store).await, before + 1);
    assert_eq!(stored_text(&store, "c1").await, vec!["new".to_string()]);
    assert_eq!(stored_text(&store, "c2").await, vec!["keep".to_string()]);
    assert_eq!(stored_text(&store, "c3").await, vec!["added".to_string()]);
}

#[tokio::test]
async fn sources_upsert_collapses_a_batch_duplicate_of_an_existing_row() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store.upsert(&[text_chunk("dup", "stored")]).await.unwrap();

    store
        .upsert(&[text_chunk("dup", "first"), text_chunk("dup", "last")])
        .await
        .unwrap();

    assert_eq!(stored_text(&store, "dup").await, vec!["last".to_string()]);
    assert_eq!(store.count(None).await.unwrap(), 1);
}

#[tokio::test]
async fn sources_upsert_handles_a_quote_in_the_chunk_id() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    store.upsert(&[text_chunk("it's", "old")]).await.unwrap();
    store.upsert(&[text_chunk("it's", "new")]).await.unwrap();

    assert_eq!(stored_text(&store, "it's").await, vec!["new".to_string()]);
}

#[tokio::test]
async fn sources_upsert_concurrent_writers_of_one_new_key() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let a = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    a.ensure_sources_table().await.unwrap();
    let b = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();

    let (ca, cb) = ([text_chunk("k", "from-a")], [text_chunk("k", "from-b")]);
    let (ra, rb) = tokio::join!(a.upsert(&ca), b.upsert(&cb));
    ra.unwrap();
    rb.unwrap();

    let rows = stored_text(&a, "k").await;
    assert_eq!(rows.len(), 1, "two writers of one new key left {rows:?}");
    assert!(
        rows[0] == "from-a" || rows[0] == "from-b",
        "survivor must be one writer's row, got {rows:?}"
    );
}

async fn sources_table(store: &LanceDbStore) -> lancedb::Table {
    store.db.open_table(SOURCES_TABLE).execute().await.unwrap()
}

/// Row ids read before a compaction must not hit a different row after it.
/// Lance numbers compacted fragments above the old high-water mark, so a
/// stale address names a fragment that no longer exists.
#[tokio::test]
async fn delete_after_rewrite_deletes_nothing() {
    use lancedb::table::{CompactionOptions, OptimizeAction};
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    // Several fragments, one duplicate pair, so compaction has work to do.
    append_raw(&store, &[text_chunk("d", "first")]).await;
    append_raw(&store, &[text_chunk("d", "second")]).await;
    append_raw(&store, &[text_chunk("other", "x")]).await;
    let table = sources_table(&store).await;

    let stale = super::duplicate_row_ids(&table, &["d"]).await.unwrap();
    assert_eq!(stale.len(), 1, "one extra row for d");

    let stats = table
        .optimize(OptimizeAction::Compact {
            options: CompactionOptions::default(),
            remap_options: None,
        })
        .await
        .unwrap();
    let compaction = stats.compaction.expect("compaction ran");
    assert!(
        compaction.fragments_removed > 0,
        "rewrite happened: {compaction:?}"
    );

    let deleted = super::delete_row_ids(&table, &stale).await.unwrap();

    assert_eq!(deleted, 0, "stale row id must not match a rewritten row");
    assert_eq!(stored_text(&store, "d").await.len(), 2, "nothing lost");
    assert_eq!(stored_text(&store, "other").await, vec!["x".to_string()]);
}

#[tokio::test]
async fn cleanup_failure_is_tagged_as_committed() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    // A table with no chunk_id column makes the cleanup query fail.
    let schema = Arc::new(arrow_schema::Schema::new(vec![arrow_schema::Field::new(
        "other",
        arrow_schema::DataType::Utf8,
        false,
    )]));
    let table = store
        .db
        .create_empty_table("no_chunk_id", schema)
        .execute()
        .await
        .unwrap();

    let err = super::prune_after_merge(&table, &["k"], &store.prune_lock_path())
        .await
        .unwrap_err();

    assert!(
        err.downcast_ref::<super::DuplicateCleanupFailed>()
            .is_some(),
        "cleanup error must say the merge committed: {err:#}"
    );
    assert!(format!("{err}").contains("merge committed"), "{err}");
}

/// The state a failed cleanup leaves behind (the merge's rows stored, a
/// duplicate still present) is collapsed by simply retrying the upsert.
#[tokio::test]
async fn retry_after_failed_cleanup_converges() {
    use super::VectorStore;
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    append_raw(&store, &[text_chunk("k", "v2"), text_chunk("k", "v2")]).await;

    store.upsert(&[text_chunk("k", "v2")]).await.unwrap();
    store.upsert(&[text_chunk("k", "v2")]).await.unwrap();

    assert_eq!(stored_text(&store, "k").await, vec!["v2".to_string()]);
    assert_eq!(store.count(None).await.unwrap(), 1);
}

/// Two `d` rows in separate fragments, where a compaction rewrites only the
/// fragment holding the lowest-address one (its other row was deleted), so
/// that row moves to an address above the other copy.
async fn seed_partial_compaction(store: &LanceDbStore) -> lancedb::Table {
    append_raw(
        store,
        &[text_chunk("d", "first"), text_chunk("f", "filler")],
    )
    .await;
    append_raw(store, &[text_chunk("d", "second")]).await;
    let table = sources_table(store).await;
    table.delete("chunk_id = 'f'").await.unwrap();
    table
}

async fn compact_rewritten_fragments_only(table: &lancedb::Table) {
    use lancedb::table::{CompactionOptions, OptimizeAction};
    // target 1 row: no fragment is "small", so only the one over the
    // deletion threshold is rewritten.
    let options = CompactionOptions {
        target_rows_per_fragment: 1,
        ..CompactionOptions::default()
    };
    let stats = table
        .optimize(OptimizeAction::Compact {
            options,
            remap_options: None,
        })
        .await
        .unwrap();
    let c = stats.compaction.expect("compaction ran");
    assert_eq!(c.fragments_removed, 1, "partial rewrite: {c:?}");
}

/// The reviewer's interleaving, run with the bare primitives: A and B read
/// either side of a partial compaction, choose different survivors, and
/// together delete every copy. This is why pruning takes a lock.
#[tokio::test]
async fn unlocked_prune_can_lose_a_key_under_partial_compaction() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let table = seed_partial_compaction(&store).await;

    let a = super::duplicate_row_ids(&table, &["d"]).await.unwrap();
    compact_rewritten_fragments_only(&table).await;
    let b = super::duplicate_row_ids(&table, &["d"]).await.unwrap();
    assert_ne!(a, b, "survivor choice flipped across the rewrite");
    super::delete_row_ids(&table, &a).await.unwrap();
    super::delete_row_ids(&table, &b).await.unwrap();

    assert!(
        stored_text(&store, "d").await.is_empty(),
        "hazard reproduced"
    );
}

/// Same interleaving through `prune_after_merge`: B waits for A's lock and
/// re-reads after A's delete, so one copy of `d` survives.
#[tokio::test]
async fn locked_prune_keeps_the_key_under_partial_compaction() {
    let tmp = TempDir::new().unwrap();
    let store = LanceDbStore::open(tmp.path(), TEST_DIM).await.unwrap();
    let table = seed_partial_compaction(&store).await;
    let lock = store.prune_lock_path();

    // Pruner A, by hand, under the lock.
    let guard = super::acquire_prune_lock(&lock).await.unwrap();
    let a = super::duplicate_row_ids(&table, &["d"]).await.unwrap();
    compact_rewritten_fragments_only(&table).await;

    // Pruner B, through the real path, on its own handle.
    let b_table = sources_table(&store).await;
    let b_lock = lock.clone();
    let b = tokio::spawn(async move { super::prune_after_merge(&b_table, &["d"], &b_lock).await });
    // Wait for B to report that it found the lock held, rather than
    // sleeping and hoping it got that far (#2999). If pruning stops taking
    // the lock, B either finishes here or never contends, and this fails.
    let deadline = tokio::time::Instant::now() + CONTENTION_TIMEOUT;
    while !super::contended::take(&lock) {
        assert!(!b.is_finished(), "B finished without waiting for A's lock");
        assert!(
            tokio::time::Instant::now() < deadline,
            "B never contended for A's lock"
        );
        tokio::time::sleep(CONTENTION_POLL_INTERVAL).await;
    }
    assert!(!b.is_finished(), "B must wait for A's lock");

    super::delete_row_ids(&table, &a).await.unwrap();
    drop(guard);
    b.await.unwrap().unwrap();

    assert_eq!(stored_text(&store, "d").await.len(), 1, "one copy survives");
}
