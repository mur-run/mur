//! LanceDB-backed implementation of the `VectorStore` trait.
//!
//! YAML remains the source of truth. LanceDB is a rebuildable index.

use anyhow::{Context, Result};
use arrow_array::{
    FixedSizeListArray, Float32Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lancedb::query::{ExecutableQuery, QueryBase};
use mur_common::workflow::Workflow;
use std::path::Path;
use std::sync::Arc;

const TABLE_NAME: &str = "patterns";

/// Name of the LanceDB table that stores source chunks (separate from `patterns`).
pub const SOURCES_TABLE: &str = "sources";

/// Arrow schema for the sources table.
pub fn sources_schema(dimensions: i32) -> Schema {
    Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("source_id", DataType::Utf8, false),
        Field::new("external_id", DataType::Utf8, false),
        Field::new("ordinal", DataType::UInt64, false),
        Field::new("text", DataType::Utf8, false),
        Field::new("heading_path", DataType::Utf8, false), // JSON-encoded array
        Field::new("char_start", DataType::UInt64, false),
        Field::new("char_end", DataType::UInt64, false),
        Field::new("updated_at_ms", DataType::Int64, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dimensions,
            ),
            false,
        ),
    ])
}

/// File name of the sources prune lock, under the database directory.
const PRUNE_LOCK_FILE: &str = "sources.prune.lock";

/// LanceDB-backed vector index for patterns and workflows.
pub struct LanceDbStore {
    db: lancedb::Connection,
    dimensions: i32,
}

impl LanceDbStore {
    /// Open or create the LanceDB database at the given path.
    pub async fn open(db_path: &Path, dimensions: i32) -> Result<Self> {
        let db = lancedb::connect(db_path.to_str().unwrap())
            .execute()
            .await
            .context("opening LanceDB")?;
        Ok(Self { db, dimensions })
    }

    /// Lock serialising duplicate pruning across processes. It sits next to
    /// the tables; LanceDB only lists `<name>.lance` directories, so a loose
    /// file is never mistaken for a table.
    fn prune_lock_path(&self) -> std::path::PathBuf {
        Path::new(self.db.uri()).join(PRUNE_LOCK_FILE)
    }

    /// On-disk directory of `table`, used only in error messages.
    fn table_path(&self, table: &str) -> std::path::PathBuf {
        Path::new(self.db.uri()).join(format!("{table}.lance"))
    }

    /// Build/rebuild the knowledge index from workflows and their embeddings.
    ///
    /// The index used to carry Pattern rows too (`item_type = "pattern"`);
    /// those were retired with the Pattern store (Tier C3). Skills have their
    /// own index under `skill_index/`.
    pub async fn build_unified_index(&self, workflows: &[(Workflow, Vec<f32>)]) -> Result<()> {
        // Drop existing table if any
        let tables = self.db.table_names().execute().await?;
        if tables.contains(&TABLE_NAME.to_string()) {
            self.db.drop_table(TABLE_NAME, &[]).await?;
        }

        if workflows.is_empty() {
            return Ok(());
        }

        let schema = Self::schema(self.dimensions);

        let mut names: Vec<String> = Vec::with_capacity(workflows.len());
        let mut descriptions: Vec<String> = Vec::with_capacity(workflows.len());
        let mut contents: Vec<String> = Vec::with_capacity(workflows.len());
        let mut tiers: Vec<String> = Vec::with_capacity(workflows.len());
        let mut importances: Vec<f32> = Vec::with_capacity(workflows.len());
        let mut item_types: Vec<String> = Vec::with_capacity(workflows.len());
        let mut all_vectors: Vec<f32> = Vec::new();

        for (w, v) in workflows {
            names.push(w.name.clone());
            descriptions.push(w.description.clone());
            contents.push(w.content.as_text().into_owned());
            tiers.push(format!("{:?}", w.tier).to_lowercase());
            importances.push(w.importance as f32);
            item_types.push("workflow".into());
            all_vectors.extend(v.iter());
        }

        let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        let desc_refs: Vec<&str> = descriptions.iter().map(|s| s.as_str()).collect();
        let content_refs: Vec<&str> = contents.iter().map(|s| s.as_str()).collect();
        let tier_refs: Vec<&str> = tiers.iter().map(|s| s.as_str()).collect();
        let type_refs: Vec<&str> = item_types.iter().map(|s| s.as_str()).collect();

        let values = Float32Array::from(all_vectors);
        let field = Arc::new(Field::new("item", DataType::Float32, true));
        let vector_array = FixedSizeListArray::new(field, self.dimensions, Arc::new(values), None);

        let batch = RecordBatch::try_new(
            Arc::new(schema.clone()),
            vec![
                Arc::new(StringArray::from(name_refs)),
                Arc::new(StringArray::from(desc_refs)),
                Arc::new(StringArray::from(content_refs)),
                Arc::new(StringArray::from(tier_refs)),
                Arc::new(Float32Array::from(importances)),
                Arc::new(StringArray::from(type_refs)),
                Arc::new(vector_array),
            ],
        )?;

        let batches = RecordBatchIterator::new(vec![Ok(batch)], Arc::new(schema));
        let reader: Box<dyn arrow_array::RecordBatchReader + Send> = Box::new(batches);
        self.db.create_table(TABLE_NAME, reader).execute().await?;

        Ok(())
    }

    /// Search for similar items by embedding vector.
    /// Optionally filter by item_type (`"workflow"`; `"pattern"` rows no longer exist).
    pub async fn search(
        &self,
        query_embedding: &[f32],
        limit: usize,
        item_type: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        let table_path = self.table_path(TABLE_NAME);
        super::unreadable::guard(TABLE_NAME, &table_path, async move {
            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&TABLE_NAME.to_string()) {
                return Ok(vec![]);
            }

            let table = self.db.open_table(TABLE_NAME).execute().await?;

            let mut query = table
                .vector_search(query_embedding)
                .context("vector search")?;

            if let Some(t) = item_type {
                query = query.only_if(format!("item_type = '{}'", t));
            }

            let results = query
                .limit(limit)
                .execute()
                .await?
                .try_collect::<Vec<_>>()
                .await?;

            let mut search_results = Vec::new();
            for batch in &results {
                let names = batch
                    .column_by_name("name")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                let distances = batch
                    .column_by_name("_distance")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .unwrap();
                let types = batch
                    .column_by_name("item_type")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());

                for i in 0..batch.num_rows() {
                    search_results.push(SearchResult {
                        name: names.value(i).to_string(),
                        distance: distances.value(i),
                        similarity: 1.0 / (1.0 + distances.value(i)),
                        item_type: types
                            .map(|t| t.value(i).to_string())
                            .unwrap_or_else(|| "pattern".into()),
                    });
                }
            }

            Ok(search_results)
        })
        .await
    }

    fn schema(dimensions: i32) -> Schema {
        Schema::new(vec![
            Field::new("name", DataType::Utf8, false),
            Field::new("description", DataType::Utf8, false),
            Field::new("content", DataType::Utf8, false),
            Field::new("tier", DataType::Utf8, false),
            Field::new("importance", DataType::Float32, false),
            Field::new("item_type", DataType::Utf8, false),
            Field::new(
                "vector",
                DataType::FixedSizeList(
                    Arc::new(Field::new("item", DataType::Float32, true)),
                    dimensions,
                ),
                false,
            ),
        ])
    }

    /// Create the `sources` table if it doesn't exist. Idempotent.
    pub async fn ensure_sources_table(&self) -> Result<()> {
        let tables = self.db.table_names().execute().await?;
        if tables.contains(&SOURCES_TABLE.to_string()) {
            return Ok(());
        }
        let schema = sources_schema(self.dimensions);
        let empty: Vec<std::result::Result<RecordBatch, arrow_schema::ArrowError>> = Vec::new();
        let reader = RecordBatchIterator::new(empty, Arc::new(schema));
        self.db
            .create_table(
                SOURCES_TABLE,
                Box::new(reader) as Box<dyn arrow_array::RecordBatchReader + Send>,
            )
            .execute()
            .await
            .context("creating sources table")?;
        Ok(())
    }
}

/// Result of a vector search.
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub name: String,
    #[allow(dead_code)] // Exposed for callers that need raw distance
    pub distance: f32,
    pub similarity: f32,
    #[allow(dead_code)] // Public API for callers that filter by type
    pub item_type: String,
}

use super::{EmbeddedChunk, Hit, SearchFilter, VectorStore};
use async_trait::async_trait;

#[async_trait]
impl VectorStore for LanceDbStore {
    async fn upsert(&self, chunks: &[EmbeddedChunk]) -> Result<()> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            if chunks.is_empty() {
                return Ok(());
            }
            // Validate dimensions BEFORE touching the table, so a bad batch is
            // rejected with a clear error instead of a LanceDB schema failure.
            let want = self.dimensions as usize;
            if let Some(bad) = chunks.iter().find(|c| c.embedding.len() != want) {
                anyhow::bail!(
                    "embedding for chunk '{}' has {} dimensions, store expects {}",
                    bad.chunk_id,
                    bad.embedding.len(),
                    want
                );
            }
            self.ensure_sources_table().await?;
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            self.check_sources_dims(&table).await?;

            // `merge_insert` rejects a source that names one key twice. The
            // previous delete-then-add silently stored both rows, so collapse
            // duplicates first; the last occurrence of a chunk_id wins.
            let mut last_for: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::with_capacity(chunks.len());
            for (i, c) in chunks.iter().enumerate() {
                last_for.insert(c.chunk_id.as_str(), i);
            }
            let chunks: Vec<&EmbeddedChunk> = chunks
                .iter()
                .enumerate()
                .filter(|(i, c)| last_for.get(c.chunk_id.as_str()) == Some(i))
                .map(|(_, c)| c)
                .collect();

            let batch = self.sources_batch(&chunks)?;
            let schema = batch.schema();
            let batches = RecordBatchIterator::new(vec![Ok(batch)], schema);
            let reader: Box<dyn arrow_array::RecordBatchReader + Send> = Box::new(batches);
            // One atomic commit: matched rows are replaced, new ones inserted.
            // A crash can no longer land between a delete and an add, and a
            // failure is returned instead of dropped.
            let mut merge = table.merge_insert(&["chunk_id"]);
            merge
                .when_matched_update_all(None)
                .when_not_matched_insert_all();
            merge.execute(reader).await?;
            let ids: Vec<&str> = chunks.iter().map(|c| c.chunk_id.as_str()).collect();
            prune_after_merge(&table, &ids, &self.prune_lock_path()).await
        })
        .await
    }

    async fn search(&self, query_vec: &[f32], k: usize, filter: &SearchFilter) -> Result<Vec<Hit>> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            use futures::TryStreamExt;
            use lancedb::query::{ExecutableQuery, QueryBase};

            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(vec![]);
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;

            let mut query = table
                .vector_search(query_vec.to_vec())
                .context("vector_search")?;

            // Build WHERE predicate from filter.
            let mut predicates: Vec<String> = Vec::new();
            if let Some(ids) = &filter.source_ids
                && !ids.is_empty()
            {
                let escaped: Vec<String> = ids
                    .iter()
                    .map(|s| format!("'{}'", s.replace('\'', "''")))
                    .collect();
                predicates.push(format!("source_id IN ({})", escaped.join(",")));
            }
            if let Some(since) = filter.since {
                predicates.push(format!("updated_at_ms >= {}", since.timestamp_millis()));
            }
            if !predicates.is_empty() {
                query = query.only_if(predicates.join(" AND "));
            }

            let results = query
                .limit(k)
                .execute()
                .await?
                .try_collect::<Vec<_>>()
                .await?;

            let mut hits: Vec<Hit> = Vec::new();
            for batch in &results {
                use arrow_array::{Int64Array, StringArray};
                let chunk_ids = batch
                    .column_by_name("chunk_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column chunk_id missing or wrong type")?;
                let source_ids = batch
                    .column_by_name("source_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column source_id missing")?;
                let external_ids = batch
                    .column_by_name("external_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column external_id missing")?;
                let texts = batch
                    .column_by_name("text")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column text missing")?;
                let heading_paths = batch
                    .column_by_name("heading_path")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column heading_path missing")?;
                let updated_at_ms = batch
                    .column_by_name("updated_at_ms")
                    .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
                    .context("column updated_at_ms missing")?;
                let distances = batch
                    .column_by_name("_distance")
                    .and_then(|c| c.as_any().downcast_ref::<Float32Array>())
                    .context("column _distance missing")?;

                for i in 0..batch.num_rows() {
                    let d = distances.value(i);
                    let score = 1.0 / (1.0 + d);
                    let hp: Vec<String> =
                        serde_json::from_str(heading_paths.value(i)).unwrap_or_default();
                    let ms = updated_at_ms.value(i);
                    let ts = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
                        .unwrap_or_else(chrono::Utc::now);
                    hits.push(Hit {
                        chunk_id: chunk_ids.value(i).to_string(),
                        source_id: source_ids.value(i).to_string(),
                        external_id: external_ids.value(i).to_string(),
                        score,
                        text: texts.value(i).to_string(),
                        heading_path: hp,
                        updated_at: ts,
                    });
                }
            }
            Ok(hits)
        })
        .await
    }

    async fn delete_by_external_ids(&self, source_id: &str, external_ids: &[String]) -> Result<()> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            if external_ids.is_empty() {
                return Ok(());
            }
            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(());
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            let escaped: Vec<String> = external_ids
                .iter()
                .map(|e| format!("'{}'", e.replace('\'', "''")))
                .collect();
            let predicate = format!(
                "source_id = '{}' AND external_id IN ({})",
                source_id.replace('\'', "''"),
                escaped.join(",")
            );
            table.delete(&predicate).await?;
            Ok(())
        })
        .await
    }

    async fn delete_by_source(&self, source_id: &str) -> Result<()> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(());
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            let predicate = format!("source_id = '{}'", source_id.replace('\'', "''"));
            table.delete(&predicate).await?;
            Ok(())
        })
        .await
    }

    async fn list_external_ids(&self, source_id: &str) -> Result<Vec<String>> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            use futures::TryStreamExt;
            use lancedb::query::{ExecutableQuery, QueryBase};

            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(vec![]);
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            let batches = table
                .query()
                .only_if(format!("source_id = '{}'", source_id.replace('\'', "''")))
                .select(lancedb::query::Select::Columns(vec![
                    "external_id".to_string(),
                ]))
                .execute()
                .await?
                .try_collect::<Vec<_>>()
                .await?;

            let mut set: std::collections::HashSet<String> = std::collections::HashSet::new();
            for batch in &batches {
                let col = batch
                    .column_by_name("external_id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    .context("column external_id missing")?;
                for i in 0..batch.num_rows() {
                    set.insert(col.value(i).to_string());
                }
            }
            Ok(set.into_iter().collect())
        })
        .await
    }

    async fn count(&self, source_id: Option<&str>) -> Result<usize> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(0);
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            let total = match source_id {
                None => table.count_rows(None).await?,
                Some(sid) => {
                    table
                        .count_rows(Some(format!("source_id = '{}'", sid.replace('\'', "''"))))
                        .await?
                }
            };
            Ok(total)
        })
        .await
    }

    async fn rebuild_index(&self) -> Result<()> {
        anyhow::bail!("LanceDbStore::rebuild_index (trait) is a stub until P1.3 orchestrates")
    }

    async fn check_writable(&self) -> Result<()> {
        let table_path = self.table_path(SOURCES_TABLE);
        super::unreadable::guard(SOURCES_TABLE, &table_path, async move {
            let tables = self.db.table_names().execute().await?;
            if !tables.contains(&SOURCES_TABLE.to_string()) {
                return Ok(());
            }
            let table = self.db.open_table(SOURCES_TABLE).execute().await?;
            self.check_sources_dims(&table).await
        })
        .await
    }
}

impl LanceDbStore {
    /// Reject a `sources` table whose vector width differs from the
    /// configured embedding dimension; nothing written into it could land.
    async fn check_sources_dims(&self, table: &lancedb::Table) -> Result<()> {
        let existing = table.schema().await?;
        if let Ok(field) = existing.field_with_name("vector")
            && let DataType::FixedSizeList(_, n) = field.data_type()
            && *n != self.dimensions
        {
            anyhow::bail!(
                "sources table has {n}-dimensional vectors but the configured embedding \
                 dimension is {}; move the table aside and run `mur skill reindex-vec` \
                 to rebuild it",
                self.dimensions
            );
        }
        Ok(())
    }
}

// Compile-time assertion that LanceDbStore implements VectorStore.
const _: () = {
    fn _assert_impl<T: VectorStore>() {}
    fn _check() {
        _assert_impl::<LanceDbStore>();
    }
};

/// The sources merge committed but the duplicate cleanup after it did not.
/// The new rows are stored; at worst a duplicate is left, which the next
/// upsert of that chunk_id collapses. Callers can tell this apart from a
/// failed write with `err.downcast_ref::<DuplicateCleanupFailed>()`.
#[derive(Debug)]
pub struct DuplicateCleanupFailed;

impl std::fmt::Display for DuplicateCleanupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sources merge committed; duplicate cleanup failed")
    }
}

/// Second step of an upsert: runs after the merge has committed, so a failure
/// here is tagged [`DuplicateCleanupFailed`] rather than reported as a lost
/// write.
///
/// Pruners run one at a time under an exclusive file lock, and each reads the
/// latest table version only once it holds the lock. Without that, two
/// pruners reading either side of a partial compaction can pick different
/// survivors and delete each other's, losing the key (pinned by
/// `unlocked_prune_can_lose_a_key_under_partial_compaction`). Under the lock
/// a single pruner's own deletions never include its survivor, and a
/// compaction between its read and its delete only moves the survivor to a
/// fresh address, so the worst case is a duplicate left in place.
async fn prune_after_merge(table: &lancedb::Table, ids: &[&str], lock_path: &Path) -> Result<()> {
    async {
        let _guard = acquire_prune_lock(lock_path).await?;
        table.checkout_latest().await?;
        let extra = duplicate_row_ids(table, ids).await?;
        delete_row_ids(table, &extra).await
    }
    .await
    .map(drop)
    .context(DuplicateCleanupFailed)
}

/// Block (off the async runtime) until the exclusive prune lock is held. The
/// lock is released when the returned file is dropped, or by the OS if the
/// process dies.
async fn acquire_prune_lock(path: &Path) -> Result<std::fs::File> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            // Only a held lock counts as contention; any other error falls
            // through to the blocking call, which reports it with context.
            Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                #[cfg(test)]
                contended::record(&path);
                tracing::debug!(path = %path.display(), "waiting for the sources prune lock");
            }
            Err(_) => {}
        }
        fs2::FileExt::lock_exclusive(&file)
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(file)
    })
    .await
    .context("prune lock task")?
}

/// `merge_insert` updates every target row that matches a key, so a
/// chunk_id already stored twice (the old delete-then-add path allowed it)
/// stays twice, and two writers inserting one new key both succeed. Return
/// the `_rowid` of every row for `ids` except the lowest per chunk_id. The
/// choice is deterministic within one snapshot only; across pruners, safety
/// comes from [`prune_after_merge`] serialising them on a fresh snapshot.
///
/// Why a row id read here can be deleted later without hitting another row
/// (checked against lance 14.0.2 / lance-table 14.0.2):
/// - Without stable row ids, `_rowid` is the row address
///   `fragment_id << 32 | offset` (`lance-core` `RowAddress::new_from_parts`).
///   A deletion only marks offsets in a deletion file, so the offsets of the
///   remaining rows in a fragment never shift.
/// - Fragment ids are a dataset-wide high-water mark and are never reused:
///   new fragments, including the ones compaction writes, are numbered from
///   `max_fragment_id + 1` (`transaction/manifest_build.rs`, "an id must
///   never name two different sets of rows"). So an address read before a
///   compaction names a fragment that no longer exists, and the delete
///   matches nothing rather than a different row.
/// - With stable row ids, `_rowid` survives compaction and still names the
///   same row.
///
/// So a deletion target read before a compaction deletes nothing
/// (`delete_after_rewrite_deletes_nothing`). This alone does not make two
/// concurrent pruners agree on the survivor; [`prune_after_merge`] serialises
/// them for that.
async fn duplicate_row_ids(table: &lancedb::Table, ids: &[&str]) -> Result<Vec<u64>> {
    use lancedb::query::Select;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let list: Vec<String> = ids
        .iter()
        .map(|id| format!("'{}'", id.replace('\'', "''")))
        .collect();
    let batches: Vec<RecordBatch> = table
        .query()
        .only_if(format!("chunk_id IN ({})", list.join(",")))
        .select(Select::columns(&["chunk_id"]))
        .with_row_id()
        .execute()
        .await?
        .try_collect()
        .await?;
    let mut keep: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut all: Vec<(String, u64)> = Vec::new();
    for b in &batches {
        let ids = b
            .column_by_name("chunk_id")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
            .context("sources query returned no chunk_id column")?;
        let rows = b
            .column_by_name("_rowid")
            .and_then(|c| c.as_any().downcast_ref::<arrow_array::UInt64Array>())
            .context("sources query returned no _rowid column")?;
        for i in 0..b.num_rows() {
            let (id, row) = (ids.value(i).to_string(), rows.value(i));
            keep.entry(id.clone())
                .and_modify(|k| *k = (*k).min(row))
                .or_insert(row);
            all.push((id, row));
        }
    }
    Ok(all
        .into_iter()
        .filter(|(id, row)| keep.get(id) != Some(row))
        .map(|(_, row)| row)
        .collect())
}

/// Delete rows by `_rowid`; returns how many were deleted. The predicate is
/// built from integers only, never from a chunk_id.
async fn delete_row_ids(table: &lancedb::Table, rows: &[u64]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let list: Vec<String> = rows.iter().map(u64::to_string).collect();
    let res = table
        .delete(&format!("_rowid IN ({})", list.join(",")))
        .await
        .context("pruning duplicate chunk rows")?;
    Ok(res.num_deleted_rows)
}

impl LanceDbStore {
    /// Arrow batch for `chunks` in the sources schema. Callers have already
    /// checked every embedding against `self.dimensions`.
    fn sources_batch(&self, chunks: &[&EmbeddedChunk]) -> Result<RecordBatch> {
        // Build column arrays.
        let chunk_ids: Vec<&str> = chunks.iter().map(|c| c.chunk_id.as_str()).collect();
        let source_ids: Vec<&str> = chunks.iter().map(|c| c.source_id.as_str()).collect();
        let external_ids: Vec<&str> = chunks.iter().map(|c| c.external_id.as_str()).collect();
        let ordinals: Vec<u64> = chunks.iter().map(|c| c.ordinal as u64).collect();
        let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        let heading_paths: Vec<String> = chunks
            .iter()
            .map(|c| serde_json::to_string(&c.heading_path).unwrap_or_else(|_| "[]".into()))
            .collect();
        let heading_path_refs: Vec<&str> = heading_paths.iter().map(|s| s.as_str()).collect();
        let char_starts: Vec<u64> = chunks.iter().map(|c| c.char_range.0 as u64).collect();
        let char_ends: Vec<u64> = chunks.iter().map(|c| c.char_range.1 as u64).collect();
        let updated_at_ms: Vec<i64> = chunks
            .iter()
            .map(|c| c.updated_at.timestamp_millis())
            .collect();

        let all_vectors: Vec<f32> = chunks.iter().flat_map(|c| c.embedding.clone()).collect();
        let values = Float32Array::from(all_vectors);
        let item_field = Arc::new(Field::new("item", DataType::Float32, true));
        let vector_array =
            FixedSizeListArray::new(item_field, self.dimensions, Arc::new(values), None);

        let schema = sources_schema(self.dimensions);
        use arrow_array::{Int64Array, UInt64Array};
        Ok(RecordBatch::try_new(
            Arc::new(schema),
            vec![
                Arc::new(StringArray::from(chunk_ids)),
                Arc::new(StringArray::from(source_ids)),
                Arc::new(StringArray::from(external_ids)),
                Arc::new(UInt64Array::from(ordinals)),
                Arc::new(StringArray::from(texts)),
                Arc::new(StringArray::from(heading_path_refs)),
                Arc::new(UInt64Array::from(char_starts)),
                Arc::new(UInt64Array::from(char_ends)),
                Arc::new(Int64Array::from(updated_at_ms)),
                Arc::new(vector_array),
            ],
        )?)
    }
}

/// Test-only record of prune-lock paths a caller found held and had to wait
/// on, so tests can observe "blocked on the lock" without sleeping (#2999).
#[cfg(test)]
mod contended {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static SEEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn record(path: &Path) {
        SEEN.lock().unwrap().push(path.to_path_buf());
    }

    /// Report whether `path` was recorded, consuming the record so a later
    /// use of the same path cannot read a stale entry.
    pub(super) fn take(path: &Path) -> bool {
        let mut seen = SEEN.lock().unwrap();
        let before = seen.len();
        seen.retain(|p| p != path);
        seen.len() != before
    }
}

#[cfg(test)]
mod tests;
