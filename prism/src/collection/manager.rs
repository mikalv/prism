use crate::backends::{
    BackendStats, Document, HybridSearchCoordinator, Query, SearchBackend, SearchResults,
    SearchResultsWithAggs, ShardedGraphBackend, TextBackend, VectorBackend,
};
use crate::ranking::reranker::{RerankOptions, Reranker};
use crate::schema::{CollectionSchema, SchemaLoader, VectorBackendConfig};
use crate::schema::types::{EmbeddingGenerationConfig, VectorDistance};
use crate::{Error, Result};
use parking_lot::RwLock;
use prism_storage::SegmentStorage;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Per-collection outcome of a reindex run.
#[derive(Debug, Clone, Serialize)]
pub struct ReindexCollectionResult {
    pub collection: String,
    /// Documents that had a stale embedding stripped and were re-embedded.
    pub reembedded: usize,
    /// Documents that had no stored embedding (already clean or new).
    pub skipped: usize,
}

/// Aggregate outcome of a multi-collection reindex run.
#[derive(Debug, Clone, Serialize)]
pub struct ReindexSummary {
    pub collections: Vec<ReindexCollectionResult>,
    pub total_reembedded: usize,
    pub total_skipped: usize,
}

pub struct CollectionManager {
    schemas: RwLock<HashMap<String, CollectionSchema>>,
    per_collection_backends: RwLock<HashMap<String, Arc<dyn SearchBackend>>>,
    per_collection_rerankers: RwLock<HashMap<String, Arc<dyn Reranker>>>,
    per_collection_graphs: RwLock<HashMap<String, Arc<ShardedGraphBackend>>>,
    text_backend: Arc<TextBackend>,
    vector_backend: Arc<VectorBackend>,
    graph_storage: Option<Arc<dyn SegmentStorage>>,
    schemas_dir: PathBuf,
    /// ES-style index aliases: alias name -> concrete collection names.
    /// Populated via the es-compat `POST /_aliases` endpoint and resolved
    /// transparently by `expand_collection_patterns`.
    aliases: RwLock<HashMap<String, Vec<String>>>,
}

impl CollectionManager {
    pub fn new(
        schemas_dir: impl AsRef<Path>,
        text_backend: Arc<TextBackend>,
        vector_backend: Arc<VectorBackend>,
        graph_storage: Option<Arc<dyn SegmentStorage>>,
    ) -> Result<Self> {
        let schemas_dir_path = schemas_dir.as_ref().to_path_buf();
        let loader = SchemaLoader::new(schemas_dir);
        let schemas = loader.load_all()?;

        // Lint schemas at runtime and fail fast if critical issues found
        let lint_issues = SchemaLoader::lint_all(&schemas);
        if !lint_issues.is_empty() {
            // Aggregate messages
            let mut msgs = Vec::new();
            for (col, issues) in &lint_issues {
                for issue in issues {
                    msgs.push(format!("{}: {}", col, issue));
                }
            }
            return Err(Error::Schema(format!(
                "Schema lint errors:\n{}",
                msgs.join("\n")
            )));
        }

        let mut per_collection_backends = HashMap::new();
        let mut per_collection_rerankers = HashMap::new();
        let mut per_collection_graphs = HashMap::new();
        for (name, schema) in &schemas {
            let backend = Self::build_backend_for_schema(schema, &text_backend, &vector_backend)?;
            if let Some(b) = backend {
                per_collection_backends.insert(name.clone(), b);
            }
            if let Some(reranker) = Self::build_reranker_for_schema(schema) {
                per_collection_rerankers.insert(name.clone(), reranker);
            }
            if let Some(ref graph_config) = schema.backends.graph {
                let graph = ShardedGraphBackend::new(name, graph_config, graph_storage.clone());
                per_collection_graphs.insert(name.clone(), Arc::new(graph));
            }
        }

        Ok(Self {
            schemas: RwLock::new(schemas),
            per_collection_backends: RwLock::new(per_collection_backends),
            per_collection_rerankers: RwLock::new(per_collection_rerankers),
            per_collection_graphs: RwLock::new(per_collection_graphs),
            text_backend: text_backend.clone(),
            vector_backend: vector_backend.clone(),
            graph_storage,
            schemas_dir: schemas_dir_path,
            aliases: RwLock::new(HashMap::new()),
        })
    }

    /// Build the appropriate SearchBackend for a given schema.
    fn build_backend_for_schema(
        schema: &CollectionSchema,
        text_backend: &Arc<TextBackend>,
        vector_backend: &Arc<VectorBackend>,
    ) -> Result<Option<Arc<dyn SearchBackend>>> {
        let use_text = schema.backends.text.is_some();
        let use_vector = schema.backends.vector.is_some();

        if use_text && use_vector {
            let vw = schema
                .backends
                .vector
                .as_ref()
                .map(|v| v.vector_weight)
                .unwrap_or(0.5);
            if !(0.0..=1.0).contains(&vw) {
                return Err(Error::Schema(format!(
                    "vector_weight must be between 0.0 and 1.0 for collection {}",
                    schema.collection
                )));
            }
            let distance_metric = schema.backends.vector.as_ref().map(|v| v.distance.clone());
            let hybrid = if let Some(config) = &schema.hybrid {
                HybridSearchCoordinator::with_config(
                    text_backend.clone(),
                    vector_backend.clone(),
                    vw,
                    config,
                    distance_metric,
                )
            } else {
                HybridSearchCoordinator::new(text_backend.clone(), vector_backend.clone(), vw)
            };
            Ok(Some(Arc::new(hybrid) as Arc<dyn SearchBackend>))
        } else if use_text {
            Ok(Some(text_backend.clone() as Arc<dyn SearchBackend>))
        } else if use_vector {
            Ok(Some(vector_backend.clone() as Arc<dyn SearchBackend>))
        } else {
            Ok(None)
        }
    }

    /// Build a reranker from schema configuration. Returns None if no reranking is configured.
    fn build_reranker_for_schema(schema: &CollectionSchema) -> Option<Arc<dyn Reranker>> {
        let config = schema.reranking.as_ref()?;

        match config.reranker_type {
            crate::schema::RerankerType::ScoreFunction => {
                let expr = config.score_function.as_deref().unwrap_or("_score");
                match crate::ranking::ScoreFunctionReranker::new(expr) {
                    Ok(r) => {
                        tracing::info!(
                            "Built ScoreFunctionReranker for '{}': {}",
                            schema.collection,
                            expr
                        );
                        Some(Arc::new(r))
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to build ScoreFunctionReranker for '{}': {}",
                            schema.collection,
                            e
                        );
                        None
                    }
                }
            }
            crate::schema::RerankerType::CrossEncoder => {
                // CrossEncoder requires async construction (model download).
                // Return None here; the reranker will be built in initialize_rerankers()
                // or add_collection().
                tracing::info!(
                    "CrossEncoder reranker for '{}' deferred to async initialization",
                    schema.collection,
                );
                None
            }
        }
    }

    /// Initialize cross-encoder rerankers asynchronously (called from initialize())
    async fn initialize_rerankers(&self) {
        let schemas = self.schemas.read().clone();
        for (name, schema) in &schemas {
            if let Some(config) = &schema.reranking {
                if config.reranker_type == crate::schema::RerankerType::CrossEncoder {
                    let ce_config = config.cross_encoder.as_ref();
                    let model_id = ce_config
                        .map(|c| c.model_id.as_str())
                        .unwrap_or("cross-encoder/ms-marco-MiniLM-L-6-v2");
                    let max_length = ce_config.map(|c| c.max_length).unwrap_or(512);

                    match crate::ranking::CrossEncoderReranker::new(model_id, max_length).await {
                        Ok(reranker) => {
                            tracing::info!(
                                "Initialized CrossEncoder reranker for '{}' (model: {})",
                                name,
                                model_id
                            );
                            self.per_collection_rerankers
                                .write()
                                .insert(name.clone(), Arc::new(reranker));
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to initialize CrossEncoder reranker for '{}': {}. \
                                 Searches will proceed without reranking.",
                                name,
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    /// Resolve reranking configuration by merging schema defaults with per-request override.
    fn resolve_rerank_config(
        schema: &CollectionSchema,
        override_opts: Option<&RerankOptions>,
    ) -> Option<ResolvedRerankConfig> {
        // If there's an explicit override that disables reranking, return None
        if let Some(opts) = override_opts {
            if !opts.enabled {
                return None;
            }
        }

        // Check schema config
        let schema_config = schema.reranking.as_ref();

        // If no schema config and no override enabling it, no reranking
        if schema_config.is_none() && override_opts.is_none() {
            return None;
        }

        // If override exists with enabled=true but no schema config, use override defaults
        let candidates = override_opts
            .map(|o| o.candidates)
            .or_else(|| schema_config.map(|c| c.candidates))
            .unwrap_or(100);

        let text_fields = override_opts
            .and_then(|o| {
                if o.text_fields.is_empty() {
                    None
                } else {
                    Some(o.text_fields.clone())
                }
            })
            .or_else(|| {
                schema_config.and_then(|c| {
                    if c.text_fields.is_empty() {
                        None
                    } else {
                        Some(c.text_fields.clone())
                    }
                })
            })
            .unwrap_or_default();

        Some(ResolvedRerankConfig {
            candidates,
            text_fields,
        })
    }

    pub async fn initialize(&self) -> Result<()> {
        let schemas = self.schemas.read().clone();
        let total = schemas.len();
        let start = std::time::Instant::now();
        tracing::info!("Initializing {} collections...", total);

        // Phase 1: Initialize text backends (fast, mostly Index::open).
        // A single corrupted collection index must not take the whole server
        // down: that turns a local data problem into a crash-loop. Skip the
        // affected collection (with a loud error) so the server can start and
        // serve the healthy collections; the broken one can then be deleted
        // and re-created via the API.
        let mut failed_text: Vec<String> = Vec::new();
        for (name, schema) in &schemas {
            if schema.backends.text.is_some() {
                if let Err(e) = self.text_backend.initialize(name, schema).await {
                    tracing::error!(
                        collection = %name,
                        error = %e,
                        "Failed to initialize text backend; skipping collection \
                         (delete and re-create it to recover)"
                    );
                    failed_text.push(name.clone());
                }
            }
        }
        if !failed_text.is_empty() {
            tracing::warn!(
                collections = failed_text.join(", "),
                "Server starting with {} unavailable collection(s); \
                 they were removed from the schema set",
                failed_text.len()
            );
            let mut schemas = schemas.clone();
            for name in &failed_text {
                schemas.remove(name);
            }
            self.schemas.write().extend(schemas);
        }
        tracing::info!(
            "Text backends initialized in {:.1}s",
            start.elapsed().as_secs_f64()
        );

        // Phase 2: Initialize vector backends in parallel (HNSW rebuild is CPU-bound)
        let vector_start = std::time::Instant::now();
        let vector_collections: Vec<_> = schemas
            .iter()
            .filter(|(_, s)| s.backends.vector.is_some())
            .map(|(n, s)| (n.clone(), s.clone()))
            .collect();

        if !vector_collections.is_empty() {
            let vector_backend = self.vector_backend.clone();
            let mut handles = Vec::new();
            for (name, schema) in vector_collections {
                let vb = vector_backend.clone();
                handles.push(tokio::task::spawn(async move {
                    let coll_start = std::time::Instant::now();
                    let result = vb.initialize(&name, &schema).await;
                    let elapsed = coll_start.elapsed().as_secs_f64();
                    if elapsed > 1.0 {
                        tracing::info!("Vector '{}' loaded in {:.1}s", name, elapsed);
                    }
                    (name, result)
                }));
            }
            for handle in handles {
                let (name, result) = handle.await.map_err(|e| {
                    crate::Error::Backend(format!("Vector init task panicked: {}", e))
                })?;
                if let Err(e) = result {
                    tracing::error!("Failed to initialize vector backend for '{}': {}", name, e);
                    return Err(e);
                }
            }
            tracing::info!(
                "Vector backends initialized in {:.1}s",
                vector_start.elapsed().as_secs_f64()
            );
        }

        // Phase 3: Initialize graph backends in parallel
        let graph_entries: Vec<_> = {
            let graphs = self.per_collection_graphs.read();
            graphs.iter().map(|(n, g)| (n.clone(), g.clone())).collect()
        };
        if !graph_entries.is_empty() {
            let mut handles = Vec::new();
            for (name, graph) in graph_entries {
                handles.push(tokio::task::spawn(async move {
                    let result = graph.initialize().await;
                    (name, graph.num_shards(), result)
                }));
            }
            for handle in handles {
                let (name, num_shards, result) = handle.await.map_err(|e| {
                    crate::Error::Backend(format!("Graph init task panicked: {}", e))
                })?;
                result?;
                tracing::info!(
                    "Initialized graph backend for '{}' ({} shards)",
                    name,
                    num_shards
                );
            }
        }

        // Phase 4: Initialize async rerankers (cross-encoders)
        self.initialize_rerankers().await;

        // Update collections count gauge
        metrics::gauge!("prism_collections_count").set(schemas.len() as f64);

        tracing::info!(
            "All {} collections initialized in {:.1}s",
            total,
            start.elapsed().as_secs_f64()
        );

        Ok(())
    }

    /// Re-persist all vector indexes in the background. This converts any
    /// legacy JSON-serialized HNSW data to binary format for faster startup.
    pub async fn persist_vector_indexes(&self) {
        let start = std::time::Instant::now();
        let results = self.vector_backend.persist_all().await;
        let ok_count = results.iter().filter(|(_, r)| r.is_ok()).count();
        let err_count = results.iter().filter(|(_, r)| r.is_err()).count();
        for (name, result) in &results {
            if let Err(e) = result {
                tracing::warn!("Failed to re-persist vector index '{}': {}", name, e);
            }
        }
        tracing::info!(
            "Re-persisted {} vector indexes in {:.1}s ({} errors)",
            ok_count,
            start.elapsed().as_secs_f64(),
            err_count,
        );
    }

    /// Reindex one collection: scroll all documents from the text backend,
    /// strip the stored embedding field, and re-index them so auto-embedding
    /// regenerates vectors with the currently configured provider. Returns
    /// (collections processed, documents re-embedded, documents skipped).
    ///
    /// For text-only collections this is a no-op returning zero counts.
    #[tracing::instrument(name = "reindex_collection", skip(self), fields(collection = %collection))]
    pub async fn reindex_collection(
        &self,
        collection: &str,
        batch_size: usize,
    ) -> Result<(usize, usize, usize)> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();

        let embedding_fields = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            schema
                .embedding_generation
                .as_ref()
                .filter(|e| e.enabled)
                .map(|e| (e.source_field.clone(), e.target_field.clone()))
        };

        // Text-only collection: nothing to re-embed.
        let (source_field, target_field) = match embedding_fields {
            Some((s, t)) => (s, t),
            None => {
                tracing::info!(collection, "reindex: no embedding config, skipping");
                return Ok((1, 0, 0));
            }
        };
        let mut cursor = String::new();
        let mut reembedded = 0usize;
        let mut skipped = 0usize;
        loop {
            // Keyset scan by id: each page costs O(limit), independent of how
            // deep into the collection we are. (Offset pagination here made
            // full-collection backfills quadratic: tantivy fetches and scores
            // offset+limit docs per page.)
            let page = self
                .text_backend
                .scan_by_id(collection, &cursor, batch_size)
                .await?;
            if page.is_empty() {
                break;
            }
            cursor = page
                .last()
                .map(|d| d.id.clone())
                .unwrap_or_default();

            let batch: Vec<Document> = page
                .iter()
                .filter_map(|r| {
                    // Skip docs whose vector is already in the HNSW index:
                    // re-writing them through index() would re-embed (cached)
                    // and more importantly re-write HNSW + tantivy, which is
                    // what makes restarts quadratic. Embedding cache keeps
                    // the HTTP call cheap, but the write path is not.
                    if self.vector_backend.has_vector(collection, &r.id) {
                        skipped += 1;
                        return None;
                    }
                    let mut fields = r.fields.clone();
                    // Strip any stale vector cached in the stored fields; the
                    // live vector lives in the vector index and is overwritten
                    // by the upsert below.
                    fields.remove(&target_field);
                    let eligible = fields.contains_key(&source_field);
                    if eligible {
                        reembedded += 1;
                    } else {
                        skipped += 1;
                    }
                    if !eligible {
                        return None;
                    }
                    Some(Document {
                        id: r.id.clone(),
                        fields,
                    })
                })
                .collect();

            if !batch.is_empty() {
                self.index(collection, batch).await?;
            }

            if page.len() < batch_size {
                break;
            }
        }

        Ok((1, reembedded, skipped))
    }

    /// Add vector embedding to an existing text-only collection and
    /// backfill embeddings for all documents.
    ///
    /// Mutates the schema: sets `backends.vector` (dimension/model taken
    /// from the currently configured embedding provider when not supplied)
    /// and `embedding_generation` (source/target fields). Then re-initializes
    /// the collection's backend so the hybrid coordinator picks up vector
    /// search, persists the schema, and finally re-indexes every document
    /// through the normal index path — which triggers `VectorBackend::index`
    /// auto-embedding for docs that lack the target vector field.
    ///
    /// Returns (collections processed, docs re-embedded, docs skipped).
    #[tracing::instrument(name = "vectorize_collections", skip(self))]
    pub async fn vectorize_collections(
        &self,
        patterns: &[String],
        source_field: Option<String>,
        target_field: Option<String>,
        model: Option<String>,
        batch_size: usize,
    ) -> Result<ReindexSummary> {
        let collections = self.expand_collection_patterns(patterns);
        if collections.is_empty() {
            return Err(Error::InvalidQuery(format!(
                "No collections match patterns: {:?}",
                patterns
            )));
        }

        let mut summary = ReindexSummary {
            collections: Vec::with_capacity(collections.len()),
            total_reembedded: 0,
            total_skipped: 0,
        };

        for collection in collections {
            let (_n, reembedded, skipped) = self
                .vectorize_collection(
                    &collection,
                    source_field.as_deref(),
                    target_field.as_deref(),
                    model.as_deref(),
                    batch_size,
                )
                .await?;
            summary.total_reembedded += reembedded;
            summary.total_skipped += skipped;
            summary.collections.push(ReindexCollectionResult {
                collection,
                reembedded,
                skipped,
            });
        }

        Ok(summary)
    }

    /// Single-collection vectorize: see [`vectorize_collections`].
    #[tracing::instrument(name = "vectorize_collection", skip(self), fields(collection = %collection))]
    pub async fn vectorize_collection(
        &self,
        collection: &str,
        source_field: Option<&str>,
        target_field: Option<&str>,
        model: Option<&str>,
        batch_size: usize,
    ) -> Result<(usize, usize, usize)> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();

        // Mutate the schema: add vector backend + embedding generation.
        let schema = {
            let schemas = self.schemas.read();
            schemas
                .get(collection)
                .cloned()
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?
        };

        if schema.backends.vector.is_some()
            && schema
                .embedding_generation
                .as_ref()
                .map(|e| e.enabled)
                .unwrap_or(false)
        {
            // Already vector-enabled. If the configured model differs from
            // the active provider's model, embeddings would be a mix of two
            // different vector spaces — dimensions may even differ (nomic=768
            // vs mxbai/bge-m3=1024). Update the schema (model + dimension),
            // drop the in-memory index, re-init from the new config, and
            // re-embed everything. Otherwise a plain re-embed pass suffices.
            let active_model = self.vector_backend.embedding_provider_model();
            let active_dim = self.vector_backend.embedding_provider_dimensions();
            let schema_model = schema.embedding_generation.as_ref().map(|e| e.model.clone());
            let model_changed = active_model
                .as_deref()
                .zip(schema_model.as_deref())
                .map(|(a, s)| !a.is_empty() && !s.is_empty() && a != s)
                .unwrap_or(false);
            let dim_mismatch = active_dim
                .zip(schema.backends.vector.as_ref().map(|v| v.dimension))
                .map(|(a, s)| a != s)
                .unwrap_or(false);
            // Explicit request args override the schema: if the caller passes
            // source_field/target_field that differ from what's recorded,
            // update the schema and re-embed with the new fields (otherwise
            // a stale schema hint would silently ignore the request args).
            let schema_src = schema.embedding_generation.as_ref().map(|e| e.source_field.clone());
            let schema_tgt = schema.embedding_generation.as_ref().map(|e| e.target_field.clone());
            let source_changed = source_field
                .zip(schema_src.as_deref())
                .map(|(a, s)| a != s)
                .unwrap_or(false);
            let target_changed = target_field
                .zip(schema_tgt.as_deref())
                .map(|(a, s)| a != s)
                .unwrap_or(false);

            if !model_changed && !dim_mismatch && !source_changed && !target_changed {
                tracing::info!(collection, "vectorize: already vector-enabled with matching config, re-embedding");
                return self.reindex_collection(collection, batch_size).await;
            }

            tracing::info!(
                collection,
                model_changed,
                dim_mismatch,
                source_changed,
                target_changed,
                "vectorize: config changed, rebuilding vector index"
            );
            let mut new_schema = schema.clone();
            if let Some(m) = active_model {
                if let Some(e) = new_schema.embedding_generation.as_mut() {
                    e.model = m;
                }
            }
            if let Some(e) = new_schema.embedding_generation.as_mut() {
                if let Some(s) = source_field {
                    e.source_field = s.to_string();
                }
                if let Some(t) = target_field {
                    e.target_field = t.to_string();
                }
            }
            if let (Some(dim), Some(v)) = (active_dim, new_schema.backends.vector.as_mut()) {
                v.dimension = dim;
            }
            // Lint, re-init backend, persist, then fall through to the shared
            // backfill path below by treating new_schema as the working one.
            let issues = SchemaLoader::lint_schema(&new_schema);
            if !issues.is_empty() {
                return Err(Error::Schema(format!(
                    "Schema lint errors for '{}': {}",
                    collection,
                    issues.join("; ")
                )));
            }
            self.vector_backend.remove_collection(collection).await?;
            let backend =
                Self::build_backend_for_schema(&new_schema, &self.text_backend, &self.vector_backend)?;
            self.vector_backend.initialize(collection, &new_schema).await?;
            if let Some(b) = backend {
                self.per_collection_backends
                    .write()
                    .insert(collection.to_string(), b);
            }
            self.schemas
                .write()
                .insert(collection.to_string(), new_schema.clone());
            self.persist_schema(&new_schema)?;
            return self.reindex_collection(collection, batch_size).await;
        }

        // Resolve source/target from explicit args, then schema hints, then
        // document-backed defaults.
        let source_field = source_field
            .map(|s| s.to_string())
            .or_else(|| {
                schema
                    .embedding_generation
                    .as_ref()
                    .map(|e| e.source_field.clone())
            })
            .unwrap_or_else(|| "content".to_string());
        let target_field = target_field
            .map(|t| t.to_string())
            .unwrap_or_else(|| {
                schema
                    .embedding_generation
                    .as_ref()
                    .map(|e| e.target_field.clone())
                    .unwrap_or_else(|| "embedding".to_string())
            });

        let mut new_schema = schema.clone();
        new_schema.embedding_generation = Some(EmbeddingGenerationConfig {
            enabled: true,
            model: model.map(|m| m.to_string()).unwrap_or_default(),
            source_field: source_field.clone(),
            target_field: target_field.clone(),
        });
        if new_schema.backends.vector.is_none() {
            new_schema.backends.vector = Some(VectorBackendConfig {
                embedding_field: target_field.clone(),
                dimension: 0, // filled from provider below
                distance: VectorDistance::Cosine,
                hnsw_m: 16,
                hnsw_ef_construction: 200,
                hnsw_ef_search: 100,
                vector_weight: 0.5,
                num_shards: 1,
                shard_oversample: 2.5,
                compaction: Default::default(),
                wal: Default::default(),
            });
        }

        // Dimension must come from the active provider (e.g. 768 for
        // nomic-embed-text); a mismatch would break every vector query.
        let dim = self
            .vector_backend
            .embedding_provider_dimensions()
            .ok_or_else(|| {
                Error::InvalidQuery(
                    "No embedding provider configured on this server — cannot vectorize. \
                     Set [embedding] in prism.toml and restart."
                        .to_string(),
                )
            })?;
        if let Some(v) = new_schema.backends.vector.as_mut() {
            v.dimension = dim;
        }

        // Lint before applying so we fail loudly on bad config.
        let issues = SchemaLoader::lint_schema(&new_schema);
        if !issues.is_empty() {
            return Err(Error::Schema(format!(
                "Schema lint errors for '{}': {}",
                collection,
                issues.join("; ")
            )));
        }

        // Re-apply schema in memory: rebuild backend, re-init vector index.
        let backend =
            Self::build_backend_for_schema(&new_schema, &self.text_backend, &self.vector_backend)?;
        self.vector_backend.initialize(collection, &new_schema).await?;
        if let Some(b) = backend {
            self.per_collection_backends
                .write()
                .insert(collection.to_string(), b);
        }
        self.schemas
            .write()
            .insert(collection.to_string(), new_schema.clone());
        self.persist_schema(&new_schema)?;
        tracing::info!(
            collection,
            source = %source_field,
            target = %target_field,
            dim,
            "vectorize: schema updated, starting backfill"
        );

        // Backfill: stream all docs through index() which auto-embeds.
        // Reuse the existing reindex pass now that the schema is vector-enabled.
        self.reindex_collection(collection, batch_size).await
    }

    /// Reindex multiple collections (supports wildcards like `logs-*`).
    /// Processes collections sequentially and aggregates results. A failing
    /// collection aborts the run with the error; counts up to that point are
    /// lost (the caller can retry the remaining collections).
    #[tracing::instrument(name = "reindex_collections", skip(self))]
    pub async fn reindex_collections(
        &self,
        patterns: &[String],
        batch_size: usize,
    ) -> Result<ReindexSummary> {
        let collections = self.expand_collection_patterns(patterns);
        if collections.is_empty() {
            return Err(Error::InvalidQuery(format!(
                "No collections match patterns: {:?}",
                patterns
            )));
        }

        let mut summary = ReindexSummary {
            collections: Vec::with_capacity(collections.len()),
            total_reembedded: 0,
            total_skipped: 0,
        };

        for collection in collections {
            let (_n, reembedded, skipped) =
                self.reindex_collection(&collection, batch_size).await?;
            summary.total_reembedded += reembedded;
            summary.total_skipped += skipped;
            summary.collections.push(ReindexCollectionResult {
                collection,
                reembedded,
                skipped,
            });
        }

        Ok(summary)
    }

    pub async fn index(&self, collection: &str, docs: Vec<Document>) -> Result<()> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();
        let (has_backend, has_text) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let has_backend = backends.contains_key(collection);
            (has_backend, has_text)
        };

        if has_backend {
            let backend = self.per_collection_backends.read().get(collection).cloned();
            if let Some(backend) = backend {
                backend.index(collection, docs).await?;
                return Ok(());
            }
        }

        // Fallback: try text backend
        if has_text {
            self.text_backend.index(collection, docs).await?;
        } else if !has_backend {
            return Err(crate::error::Error::InvalidQuery(format!(
                "Collection '{}' has no document backend configured (graph-only collections cannot store documents directly)",
                collection
            )));
        }

        Ok(())
    }

    pub async fn search(
        &self,
        collection: &str,
        query: Query,
        rerank_override: Option<&RerankOptions>,
    ) -> Result<SearchResults> {
        let (backend, has_text, schema) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?
                .clone();
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let backend = backends.get(collection).cloned();
            (backend, has_text, schema)
        };

        // Resolve reranking config
        let rerank_config = Self::resolve_rerank_config(&schema, rerank_override);
        let reranker = if rerank_config.is_some() {
            self.per_collection_rerankers
                .read()
                .get(collection)
                .cloned()
        } else {
            None
        };

        // Phase 1: Retrieve candidates
        let original_limit = query.limit;
        let query_string_for_rerank = query.query_string.clone();
        let explain = query.explain;
        let mut phase1_query = query;
        if let (Some(ref config), Some(_)) = (&rerank_config, &reranker) {
            // Expand limit to retrieve more candidates for reranking
            phase1_query.limit = config.candidates.max(original_limit);
        }

        let mut results = if let Some(backend) = backend {
            backend.search(collection, phase1_query).await?
        } else if has_text {
            self.text_backend.search(collection, phase1_query).await?
        } else {
            return Err(Error::Backend(
                "No backend available for collection".to_string(),
            ));
        };

        // Phase 2: Rerank if configured
        if let (Some(config), Some(reranker)) = (rerank_config, reranker) {
            match reranker
                .rerank_results(
                    &query_string_for_rerank,
                    &results.results,
                    &config.text_fields,
                )
                .await
            {
                Ok(new_scores) => {
                    // Apply new scores, recording the rerank step in the
                    // score explanation when requested.
                    let reranker_name = reranker.name().to_string();
                    for (result, &new_score) in results.results.iter_mut().zip(new_scores.iter()) {
                        if explain {
                            let previous = result.score as f64;
                            let value = new_score as f64;
                            if let Some(ex) = result.score_explanation.as_mut() {
                                ex.components.push(crate::ranking::ScoreComponent {
                                    name: format!("rerank:{}", reranker_name),
                                    op: crate::ranking::ScoreOp::Replace { value, previous },
                                    note: None,
                                });
                                ex.final_score = value;
                            }
                        }
                        result.score = new_score;
                    }
                    // Re-sort by new scores (highest first)
                    results.results.sort_by(|a, b| {
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    // Truncate back to original limit
                    results.results.truncate(original_limit);

                    tracing::debug!(
                        "Reranked {} candidates down to {} results for collection '{}' using {}",
                        results.total,
                        original_limit,
                        collection,
                        reranker.name()
                    );
                }
                Err(e) => {
                    // Graceful degradation: log warning and return original results
                    tracing::warn!(
                        "Reranking failed for collection '{}': {}. Returning original results.",
                        collection,
                        e
                    );
                    results.results.truncate(original_limit);
                }
            }
        }

        Ok(results)
    }

    pub async fn search_with_aggs(
        &self,
        collection: &str,
        query: &Query,
        aggregations: Vec<crate::aggregations::AggregationRequest>,
    ) -> Result<SearchResultsWithAggs> {
        let (backend, has_text) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let backend = backends.get(collection).cloned();
            (backend, has_text)
        };

        if let Some(backend) = backend {
            return backend
                .search_with_aggs(collection, query, aggregations)
                .await;
        }

        if has_text {
            return self
                .text_backend
                .search_with_aggs(collection, query, aggregations)
                .await;
        }

        Err(Error::Backend(
            "No backend available for collection".to_string(),
        ))
    }

    pub async fn get(&self, collection: &str, id: &str) -> Result<Option<Document>> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();
        let (backend, has_text) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let backend = backends.get(collection).cloned();
            (backend, has_text)
        };

        if let Some(backend) = backend {
            return backend.get(collection, id).await;
        }

        if has_text {
            return self.text_backend.get(collection, id).await;
        }

        Ok(None)
    }

    pub async fn delete(&self, collection: &str, ids: Vec<String>) -> Result<()> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();
        let (backend, has_text) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let backend = backends.get(collection).cloned();
            (backend, has_text)
        };

        if let Some(backend) = backend {
            backend.delete(collection, ids).await?;
            return Ok(());
        }

        if has_text {
            self.text_backend.delete(collection, ids).await?;
        }

        Ok(())
    }

    pub async fn stats(&self, collection: &str) -> Result<BackendStats> {
        let resolved = self.resolve_collection_name(collection);
        let collection = resolved.as_str();
        let (backend, has_text) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            let has_text = schema.backends.text.is_some();
            let backends = self.per_collection_backends.read();
            let backend = backends.get(collection).cloned();
            (backend, has_text)
        };

        if let Some(backend) = backend {
            return backend.stats(collection).await;
        }

        if has_text {
            return self.text_backend.stats(collection).await;
        }

        Err(Error::Backend(
            "No backend available for collection".to_string(),
        ))
    }

    pub fn list_collections(&self) -> Vec<String> {
        self.schemas.read().keys().cloned().collect()
    }

    pub fn get_schema(&self, collection: &str) -> Option<CollectionSchema> {
        let resolved = self.resolve_collection_name(collection);
        self.schemas.read().get(resolved.as_str()).cloned()
    }

    /// Run schema linting at runtime and return map collection -> issues
    pub fn lint_schemas(&self) -> std::collections::HashMap<String, Vec<String>> {
        let schemas = self.schemas.read();
        let mut map = std::collections::HashMap::new();
        for (name, schema) in schemas.iter() {
            let issues = crate::schema::loader::SchemaLoader::lint_schema(schema);
            if !issues.is_empty() {
                map.insert(name.clone(), issues);
            }
        }
        map
    }

    /// Generate an embedding for query text using the collection's configured embedder.
    /// Requires embedding provider to be configured on the vector backend.
    pub async fn embed_query(&self, _collection: &str, text: &str) -> Result<Vec<f32>> {
        self.vector_backend.embed_text(text).await
    }

    /// Get embedding cache statistics (if cache is enabled)
    pub async fn cache_stats(&self) -> Option<crate::cache::EmbeddingCacheStats> {
        self.vector_backend.embedding_cache_stats().await
    }

    // ========================================================================
    // Runtime collection management (Issue #57)
    // ========================================================================

    /// Check if a collection exists
    pub fn collection_exists(&self, name: &str) -> bool {
        self.schemas.read().contains_key(name)
    }

    /// Check if a collection is hybrid (has both text and vector backends)
    pub fn is_hybrid(&self, collection: &str) -> bool {
        let schemas = self.schemas.read();
        if let Some(schema) = schemas.get(collection) {
            schema.backends.text.is_some() && schema.backends.vector.is_some()
        } else {
            false
        }
    }

    /// Validate collection name — alphanumeric, hyphens, underscores only
    pub fn validate_collection_name(name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::Schema("Collection name cannot be empty".into()));
        }
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::Schema(format!(
                "Collection name '{}' contains invalid characters (use alphanumeric, hyphens, underscores)",
                name
            )));
        }
        Ok(())
    }

    /// Persist schema to disk as YAML (atomic: write .tmp then rename)
    pub fn persist_schema(&self, schema: &CollectionSchema) -> Result<PathBuf> {
        let dir = &self.schemas_dir;
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.yaml", schema.collection));
        let tmp_path = dir.join(format!("{}.yaml.tmp", schema.collection));
        let yaml = serde_yaml::to_string(schema)?;
        std::fs::write(&tmp_path, &yaml)?;
        std::fs::rename(&tmp_path, &path)?;
        Ok(path)
    }

    /// Remove schema file from disk
    pub fn remove_schema_file(&self, name: &str) -> Result<()> {
        let path = self.schemas_dir.join(format!("{name}.yaml"));
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Remove a collection from the running server.
    ///
    /// Unloads the collection from all in-memory structures (schemas, backends,
    /// text index, vector index). Does NOT delete data from disk.
    pub async fn remove_collection(&self, name: &str) -> Result<()> {
        // Verify collection exists
        {
            let schemas = self.schemas.read();
            if !schemas.contains_key(name) {
                return Err(Error::CollectionNotFound(name.to_string()));
            }
        }

        // Remove from backends first (may need async for vector persist)
        self.text_backend.remove_collection(name);
        self.vector_backend.remove_collection(name).await?;

        // Remove from all manager maps atomically to prevent race conditions
        // where another thread sees a partial removal state
        {
            let mut backends = self.per_collection_backends.write();
            let mut rerankers = self.per_collection_rerankers.write();
            let mut graphs = self.per_collection_graphs.write();
            let mut schemas = self.schemas.write();
            backends.remove(name);
            rerankers.remove(name);
            graphs.remove(name);
            schemas.remove(name);
        }

        // Update gauge
        metrics::gauge!("prism_collections_count").set(self.schemas.read().len() as f64);

        tracing::info!("Collection '{}' removed from running server", name);
        Ok(())
    }

    /// Delete a collection's on-disk data. Call after [`remove_collection`]. The
    /// text backend owns the collection's data directory (which also contains any
    /// vector data), so it performs the deletion.
    ///
    /// [`remove_collection`]: Self::remove_collection
    pub fn delete_collection_data(&self, name: &str) -> Result<()> {
        self.text_backend.delete_collection_data(name)
    }

    /// Add a collection to the running server from a schema.
    ///
    /// Lints the schema, creates backend routing, and initializes indexes.
    pub async fn add_collection(&self, schema: CollectionSchema) -> Result<()> {
        let name = schema.collection.clone();

        // Lint the schema
        let issues = SchemaLoader::lint_schema(&schema);
        if !issues.is_empty() {
            return Err(Error::Schema(format!(
                "Schema lint errors for '{}': {}",
                name,
                issues.join("; ")
            )));
        }

        // Build backend
        let backend =
            Self::build_backend_for_schema(&schema, &self.text_backend, &self.vector_backend)?;

        // Initialize backend indexes
        if schema.backends.text.is_some() {
            self.text_backend.initialize(&name, &schema).await?;
        }
        if schema.backends.vector.is_some() {
            self.vector_backend.initialize(&name, &schema).await?;
        }

        // Insert into manager maps
        if let Some(b) = backend {
            self.per_collection_backends.write().insert(name.clone(), b);
        }
        // Build graph backend if configured
        if let Some(ref graph_config) = schema.backends.graph {
            let graph = ShardedGraphBackend::new(&name, graph_config, self.graph_storage.clone());
            graph.initialize().await?;
            tracing::info!(
                "Initialized graph backend for '{}' ({} shards)",
                name,
                graph.num_shards()
            );
            self.per_collection_graphs
                .write()
                .insert(name.clone(), Arc::new(graph));
        }
        // Build reranker if configured
        if let Some(reranker) = Self::build_reranker_for_schema(&schema) {
            self.per_collection_rerankers
                .write()
                .insert(name.clone(), reranker);
        }
        // Build async rerankers (cross-encoders)
        if let Some(config) = &schema.reranking {
            if config.reranker_type == crate::schema::RerankerType::CrossEncoder {
                let ce_config = config.cross_encoder.as_ref();
                let model_id = ce_config
                    .map(|c| c.model_id.as_str())
                    .unwrap_or("cross-encoder/ms-marco-MiniLM-L-6-v2");
                let max_length = ce_config.map(|c| c.max_length).unwrap_or(512);
                match crate::ranking::CrossEncoderReranker::new(model_id, max_length).await {
                    Ok(reranker) => {
                        self.per_collection_rerankers
                            .write()
                            .insert(name.clone(), Arc::new(reranker));
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to initialize CrossEncoder reranker for '{}': {}",
                            name,
                            e
                        );
                    }
                }
            }
        }
        self.schemas.write().insert(name.clone(), schema.clone());

        // Persist schema to disk so it survives restarts
        let schema_path = self.schemas_dir.join(format!("{}.yaml", name));
        if let Err(e) = std::fs::write(
            &schema_path,
            serde_yaml::to_string(&schema).unwrap_or_default(),
        ) {
            tracing::error!("Failed to persist schema for '{}': {}", name, e);
        }

        // Update gauge
        metrics::gauge!("prism_collections_count").set(self.schemas.read().len() as f64);

        tracing::info!("Collection '{}' added to running server", name);
        Ok(())
    }

    /// Get a reference to the text backend (for use by detach/attach operations).
    pub fn text_backend(&self) -> &Arc<TextBackend> {
        &self.text_backend
    }

    /// Get a reference to the vector backend (for use by detach/attach operations).
    pub fn vector_backend(&self) -> &Arc<VectorBackend> {
        &self.vector_backend
    }

    /// Fetch stored embedding vectors for the given result ids of a collection,
    /// resolved through the same backend that serves its searches. Best-effort:
    /// returns an empty map when the collection has no vector-bearing backend.
    /// Used by semantic near-duplicate collapse.
    pub async fn vectors_for(
        &self,
        collection: &str,
        ids: &[String],
    ) -> std::collections::HashMap<String, Vec<f32>> {
        let backend = self.per_collection_backends.read().get(collection).cloned();
        match backend {
            Some(b) => b.get_vectors(collection, ids).await.unwrap_or_default(),
            None => std::collections::HashMap::new(),
        }
    }

    /// Get the graph backend for a collection, if one is configured.
    pub fn graph_backend(&self, collection: &str) -> Option<Arc<ShardedGraphBackend>> {
        self.per_collection_graphs.read().get(collection).cloned()
    }

    /// Perform hybrid search combining text and vector search results.
    ///
    /// # Arguments
    /// * `collection` - Collection name
    /// * `text_query` - Text query string for full-text search
    /// * `vector` - Optional vector for semantic search
    /// * `limit` - Maximum number of results
    /// * `merge_strategy` - "rrf" (default) or "weighted"
    /// * `text_weight` - Weight for text results in weighted merge (default 0.5)
    /// * `vector_weight` - Weight for vector results in weighted merge (default 0.5)
    #[allow(clippy::too_many_arguments)]
    pub async fn hybrid_search(
        &self,
        collection: &str,
        text_query: &str,
        vector: Option<Vec<f32>>,
        limit: usize,
        merge_strategy: Option<&str>,
        text_weight: Option<f32>,
        vector_weight: Option<f32>,
    ) -> Result<SearchResults> {
        let (has_text, has_vector) = {
            let schemas = self.schemas.read();
            let schema = schemas
                .get(collection)
                .ok_or_else(|| Error::CollectionNotFound(collection.to_string()))?;
            (
                schema.backends.text.is_some(),
                schema.backends.vector.is_some(),
            )
        };

        // Text-only search
        if !has_vector || vector.is_none() {
            let query = Query {
                vector: None,
                query_string: text_query.to_string(),
                fields: vec![],
                limit,
                offset: 0,
                merge_strategy: None,
                text_weight: None,
                vector_weight: None,
                highlight: None,
                rrf_k: None,
                min_score: None,
                score_function: None,
                skip_ranking: false,
                sort: Vec::new(),
                exists_fields: Vec::new(),
                not_exists_fields: Vec::new(),
                explain: false,
            };
            return self.text_backend.search(collection, query).await;
        }

        // Vector-only search (no text backend configured)
        if !has_text {
            let vec = vector.unwrap();
            let query = Query {
                vector: None,
                query_string: serde_json::to_string(&vec).unwrap_or_default(),
                fields: vec![],
                limit,
                offset: 0,
                merge_strategy: None,
                text_weight: None,
                vector_weight: None,
                highlight: None,
                rrf_k: None,
                min_score: None,
                score_function: None,
                skip_ranking: false,
                sort: Vec::new(),
                exists_fields: Vec::new(),
                not_exists_fields: Vec::new(),
                explain: false,
            };
            return self.vector_backend.search(collection, query).await;
        }

        // Hybrid search: run both and merge
        let vec = vector.unwrap();

        let text_query_obj = Query {
            vector: None,
            query_string: text_query.to_string(),
            fields: vec![],
            limit,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: true,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
            explain: false,
        };
        let vec_query_obj = Query {
            vector: None,
            query_string: serde_json::to_string(&vec).unwrap_or_default(),
            fields: vec![],
            limit,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: false,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
            explain: false,
        };
        // Run searches in parallel
        let (text_results, vec_results) = tokio::join!(
            self.text_backend.search(collection, text_query_obj),
            self.vector_backend.search(collection, vec_query_obj)
        );

        let text_results = text_results?;
        let vec_results = vec_results?;

        // Merge results
        let merged = match merge_strategy {
            Some("weighted") => {
                let tw = text_weight.unwrap_or(0.5);
                let vw = vector_weight.unwrap_or(0.5);
                HybridSearchCoordinator::merge_weighted_public(
                    text_results,
                    vec_results,
                    tw,
                    vw,
                    limit,
                )
            }
            _ => {
                // Default to RRF
                HybridSearchCoordinator::merge_rrf_public(text_results, vec_results, 60, 0, limit)
            }
        };

        Ok(merged)
    }

    // ========================================================================
    // Index Inspection API (Issue #24)
    // ========================================================================

    /// Get top-k most frequent terms for a field.
    pub fn get_top_terms(
        &self,
        collection: &str,
        field: &str,
        limit: usize,
    ) -> Result<Vec<crate::backends::text::TermInfo>> {
        self.text_backend.get_top_terms(collection, field, limit)
    }

    /// Find documents similar to a given document or text.
    #[allow(clippy::too_many_arguments)]
    pub fn more_like_this(
        &self,
        collection: &str,
        doc_id: Option<&str>,
        like_text: Option<&str>,
        fields: &[String],
        min_term_freq: usize,
        min_doc_freq: u64,
        max_query_terms: usize,
        size: usize,
    ) -> Result<SearchResults> {
        self.text_backend.more_like_this(
            collection,
            doc_id,
            like_text,
            fields,
            min_term_freq,
            min_doc_freq,
            max_query_terms,
            size,
        )
    }

    /// Suggest terms from the index using prefix matching and optional fuzzy correction.
    pub fn suggest(
        &self,
        collection: &str,
        field: &str,
        prefix: &str,
        size: usize,
        fuzzy: bool,
        max_distance: usize,
    ) -> Result<Vec<crate::backends::text::SuggestEntry>> {
        self.text_backend
            .suggest_terms(collection, field, prefix, size, fuzzy, max_distance)
    }

    /// Get segment information for a collection.
    pub fn get_segments(&self, collection: &str) -> Result<crate::backends::text::SegmentsInfo> {
        self.text_backend.get_segments(collection)
    }

    /// Get detailed space usage for a single collection.
    pub fn space_usage(
        &self,
        collection: &str,
    ) -> Result<crate::backends::text::CollectionSpaceUsage> {
        self.text_backend.space_usage(collection)
    }

    /// Synchronously merge segments for a collection to reduce search latency.
    pub fn optimize(
        &self,
        collection: &str,
        max_segments: Option<usize>,
    ) -> Result<crate::backends::text::OptimizeResult> {
        self.text_backend.optimize(collection, max_segments)
    }

    /// Optimize all collections, skipping those already at or below max_segments.
    ///
    /// Small collections (< 1000 docs) are merged down to 1 segment since the
    /// merge is cheap and eliminates per-segment overhead. Larger collections
    /// use the configured `max_segments` threshold.
    ///
    /// When `max_segment_size_bytes` is set, the effective max_segments is raised
    /// so that merging never produces segments larger than the threshold.
    pub fn optimize_all(
        &self,
        max_segments: usize,
        max_segment_size_bytes: Option<u64>,
    ) -> Vec<(
        String,
        std::result::Result<crate::backends::text::OptimizeResult, crate::Error>,
    )> {
        let collections = self.list_collections();
        let mut results = Vec::new();

        for name in collections {
            // Check current segment count and sizes
            let info = match self.text_backend.get_segments(&name) {
                Ok(info) => info,
                Err(e) => {
                    tracing::warn!("Optimize: failed to get segments for '{}': {}", name, e);
                    results.push((name, Err(e)));
                    continue;
                }
            };

            // Small collections are cheap to merge — always compact to 1 segment.
            // Larger collections use the configured max_segments.
            let base_max = if info.total_docs < 1000 {
                1
            } else {
                max_segments
            };

            // Compute effective max_segments respecting size cap
            let effective_max = if let Some(max_bytes) = max_segment_size_bytes {
                let total_bytes: u64 = info.segments.iter().map(|s| s.size_bytes).sum();
                if total_bytes > 0 && max_bytes > 0 {
                    // Need at least ceil(total / max_bytes) segments to stay under the cap
                    let size_min = total_bytes.div_ceil(max_bytes) as usize;
                    base_max.max(size_min)
                } else {
                    base_max
                }
            } else {
                base_max
            };

            if info.segments.len() <= effective_max {
                tracing::debug!(
                    "Optimize skip '{}': {} segments <= effective max {}",
                    name,
                    info.segments.len(),
                    effective_max,
                );
                continue;
            }

            // Also merge when delete ratio is high (> 20%) to reclaim space
            let high_deletes = info.delete_ratio > 0.2;
            if !high_deletes && info.segments.len() <= effective_max {
                continue;
            }

            tracing::info!(
                "Optimize '{}': {} segments (max {}), {} docs, {:.0}% deleted",
                name,
                info.segments.len(),
                effective_max,
                info.total_docs,
                info.delete_ratio * 100.0,
            );

            let result = self.text_backend.optimize(&name, Some(effective_max));
            results.push((name, result));
        }

        results
    }

    /// Reconstruct a document showing stored fields and indexed terms.
    pub fn reconstruct_document(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<Option<crate::backends::text::ReconstructedDocument>> {
        self.text_backend.reconstruct_document(collection, id)
    }

    // ========================================================================
    // Multi-Collection Search (Issue #74)
    // ========================================================================

    /// Expand collection patterns to matching collection names.
    /// Supports wildcards like "logs-2026-*" or "products-*".
    pub fn expand_collection_patterns(&self, patterns: &[String]) -> Vec<String> {
        let schemas = self.schemas.read();
        let aliases = self.aliases.read();
        let mut result = Vec::new();
        let all_collections: Vec<&String> = schemas.keys().collect();

        for pattern in patterns {
            if pattern.contains('*') {
                // Simple glob matching: * matches any sequence of characters
                for collection in &all_collections {
                    if Self::glob_match(pattern, collection) && !result.contains(*collection) {
                        result.push((*collection).clone());
                    }
                }
            } else if schemas.contains_key(pattern) && !result.contains(pattern) {
                result.push(pattern.clone());
            }
            // Resolve ES-style aliases even when the alias name is also a
            // literal (no-op when absent).
            if let Some(targets) = aliases.get(pattern) {
                for target in targets {
                    if schemas.contains_key(target) && !result.contains(target) {
                        result.push(target.clone());
                    }
                }
            }
        }

        result
    }

    // ========================================================================
    // Index Aliases (ES `_aliases` compatibility)
    // ========================================================================

    /// Resolve a (possibly aliased) index name to a concrete collection name.
    ///
    /// ES semantics: if `name` is itself a registered collection, return it
    /// unchanged. Otherwise, if `name` is an alias, return its first
    /// (primary/writable) target. Falls back to `name` unchanged so the
    /// caller produces its usual `CollectionNotFound` when neither matches.
    ///
    /// This lets single-target document operations (`index`/`get`/`delete`/
    /// `get_schema`/`stats`) transparently follow aliases like
    /// `.kibana_task_manager` -> `.kibana_task_manager_9.5.0_001`. Multi-index
    /// search/discovery still uses `expand_collection_patterns`.
    fn resolve_collection_name(&self, name: &str) -> String {
        {
            let schemas = self.schemas.read();
            if schemas.contains_key(name) {
                return name.to_string();
            }
        }
        let aliases = self.aliases.read();
        if let Some(targets) = aliases.get(name) {
            if let Some(first) = targets.first() {
                return first.clone();
            }
        }
        name.to_string()
    }

    /// Add one or more concrete collections to an alias.
    pub fn add_alias(&self, alias: &str, indices: &[String]) {
        let mut aliases = self.aliases.write();
        let entry = aliases.entry(alias.to_string()).or_default();
        for idx in indices {
            if !entry.contains(idx) {
                entry.push(idx.clone());
            }
        }
    }

    /// Remove one or more concrete collections from an alias.
    pub fn remove_alias(&self, alias: &str, indices: &[String]) {
        let mut aliases = self.aliases.write();
        if let Some(entry) = aliases.get_mut(alias) {
            entry.retain(|i| !indices.contains(i));
            if entry.is_empty() {
                aliases.remove(alias);
            }
        }
    }

    /// Snapshot of all aliases (alias name -> concrete collection names).
    pub fn list_aliases(&self) -> Vec<(String, Vec<String>)> {
        self.aliases
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Simple glob pattern matching supporting only '*' wildcard.
    fn glob_match(pattern: &str, text: &str) -> bool {
        let pattern_chars: Vec<char> = pattern.chars().collect();
        let text_chars: Vec<char> = text.chars().collect();

        let mut dp = vec![vec![false; text_chars.len() + 1]; pattern_chars.len() + 1];
        dp[0][0] = true;

        // Handle leading wildcards
        for (i, &p) in pattern_chars.iter().enumerate() {
            if p == '*' {
                dp[i + 1][0] = dp[i][0];
            }
        }

        for (i, &p) in pattern_chars.iter().enumerate() {
            for (j, &t) in text_chars.iter().enumerate() {
                if p == '*' {
                    // * can match zero or more characters
                    dp[i + 1][j + 1] = dp[i][j + 1] || dp[i + 1][j];
                } else if p == '?' || p == t {
                    dp[i + 1][j + 1] = dp[i][j];
                }
            }
        }

        dp[pattern_chars.len()][text_chars.len()]
    }

    /// Search across multiple collections and merge results using RRF.
    ///
    /// # Arguments
    /// * `collections` - List of collection names or patterns (supports wildcards like "logs-*")
    /// * `query` - Search query
    /// * `rrf_k` - RRF constant (default 60, higher reduces rank influence)
    ///
    /// Returns merged search results with `_collection` field added to each result.
    pub async fn multi_search(
        &self,
        collections: &[String],
        query: Query,
        rrf_k: Option<usize>,
    ) -> Result<MultiSearchResults> {
        let start = std::time::Instant::now();
        let expanded = self.expand_collection_patterns(collections);

        if expanded.is_empty() {
            return Ok(MultiSearchResults {
                results: vec![],
                total: 0,
                collections_searched: vec![],
                errors: std::collections::HashMap::new(),
                latency_ms: 0,
            });
        }

        // Run searches in parallel across all collections
        let search_futures: Vec<_> = expanded
            .iter()
            .map(|collection| {
                let q = query.clone();
                let col = collection.clone();
                async move {
                    let result = self.search(&col, q, None).await;
                    (col, result)
                }
            })
            .collect();

        let results = futures::future::join_all(search_futures).await;

        // Collect successful results and add collection info
        let mut all_results: Vec<(String, SearchResults)> = Vec::new();
        let mut collections_searched = Vec::new();
        let mut errors = Vec::new();

        for (collection, result) in results {
            match result {
                Ok(search_results) => {
                    collections_searched.push(collection.clone());
                    all_results.push((collection, search_results));
                }
                Err(e) => {
                    errors.push((collection, e));
                }
            }
        }

        // Log any errors (but don't fail the entire request)
        let mut error_map = std::collections::HashMap::new();
        for (collection, error) in errors {
            tracing::warn!(
                "Multi-search: error in collection '{}': {:?}",
                collection,
                error
            );
            error_map.insert(collection, error.to_string());
        }

        // Merge results using RRF
        let k = rrf_k.unwrap_or(60);
        let merged = Self::merge_multi_collection_rrf(all_results, k, query.limit);

        let latency_ms = start.elapsed().as_millis() as u64;

        Ok(MultiSearchResults {
            results: merged.results,
            total: merged.total,
            collections_searched,
            errors: error_map,
            latency_ms,
        })
    }

    /// Merge results from multiple collections using Reciprocal Rank Fusion.
    /// Each result gets a `_collection` field indicating its source.
    fn merge_multi_collection_rrf(
        collection_results: Vec<(String, SearchResults)>,
        k: usize,
        limit: usize,
    ) -> MultiSearchMergedResults {
        use std::collections::HashMap;

        let mut scores: HashMap<String, f32> = HashMap::new();
        let mut result_data: HashMap<String, MultiSearchResult> = HashMap::new();

        for (collection, search_results) in collection_results {
            for (rank, result) in search_results.results.into_iter().enumerate() {
                let rank_score = 1.0_f32 / ((k as f32) + ((rank + 1) as f32));

                // Create unique key combining collection and doc ID
                let unique_key = format!("{}:{}", collection, result.id);

                *scores.entry(unique_key.clone()).or_insert(0.0) += rank_score;

                result_data
                    .entry(unique_key)
                    .or_insert_with(|| MultiSearchResult {
                        id: result.id,
                        collection: collection.clone(),
                        score: 0.0,
                        fields: result.fields,
                        highlight: result.highlight,
                    });
            }
        }

        // Apply final scores
        let mut merged: Vec<MultiSearchResult> = result_data
            .into_iter()
            .map(|(key, mut result)| {
                result.score = scores.get(&key).copied().unwrap_or(0.0);
                result
            })
            .collect();

        // Sort by score descending
        merged.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let total = merged.len();
        merged.truncate(limit);

        MultiSearchMergedResults {
            results: merged,
            total,
        }
    }
}

/// Resolved reranking configuration after merging schema + request overrides
struct ResolvedRerankConfig {
    candidates: usize,
    text_fields: Vec<String>,
}

/// Result from multi-collection search with collection source info
#[derive(Debug, Clone, serde::Serialize)]
pub struct MultiSearchResult {
    pub id: String,
    #[serde(rename = "_collection")]
    pub collection: String,
    pub score: f32,
    pub fields: std::collections::HashMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highlight: Option<std::collections::HashMap<String, Vec<String>>>,
}

/// Response for multi-collection search
#[derive(Debug, Clone, serde::Serialize)]
pub struct MultiSearchResults {
    pub results: Vec<MultiSearchResult>,
    pub total: usize,
    pub collections_searched: Vec<String>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty", default)]
    pub errors: std::collections::HashMap<String, String>,
    pub latency_ms: u64,
}

/// Internal struct for RRF merging
struct MultiSearchMergedResults {
    results: Vec<MultiSearchResult>,
    total: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::TextBackend;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    /// Helper to create a basic collection manager with a text-only collection.
    async fn setup_manager(temp: &TempDir, collection_name: &str) -> (CollectionManager, PathBuf) {
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&schemas_dir).unwrap();

        fs::write(
            schemas_dir.join(format!("{}.yaml", collection_name)),
            format!(
                r#"
collection: {collection_name}
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
      - name: content
        type: text
        indexed: true
        stored: true
"#
            ),
        )
        .unwrap();

        let text_backend = Arc::new(TextBackend::new(&data_dir).unwrap());
        let vector_backend = Arc::new(VectorBackend::new(&data_dir).unwrap());
        let manager =
            CollectionManager::new(&schemas_dir, text_backend, vector_backend, None).unwrap();
        manager.initialize().await.unwrap();

        (manager, schemas_dir)
    }

    fn make_query(q: &str, limit: usize) -> Query {
        Query {
            vector: None,
            query_string: q.to_string(),
            fields: vec![],
            limit,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: false,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
            explain: false,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_collection_manager_search() -> Result<()> {
        let temp = TempDir::new()?;
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");

        std::fs::create_dir_all(&schemas_dir)?;

        // Write schema
        fs::write(
            schemas_dir.join("articles.yaml"),
            r#"
collection: articles
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
      - name: content
        type: text
        indexed: true
"#,
        )?;

        let text_backend = Arc::new(TextBackend::new(&data_dir)?);
        let vector_backend = Arc::new(VectorBackend::new(&data_dir)?);
        let manager = CollectionManager::new(&schemas_dir, text_backend, vector_backend, None)?;
        manager.initialize().await?;

        // Index document
        let doc = Document {
            id: "article1".to_string(),
            fields: HashMap::from([
                ("title".to_string(), json!("Rust Programming")),
                ("content".to_string(), json!("Learn Rust today")),
            ]),
        };

        manager.index("articles", vec![doc]).await?;

        // Search
        let query = Query {
            vector: None,
            query_string: "rust".to_string(),
            fields: vec!["title".to_string(), "content".to_string()],
            limit: 10,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: false,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
            explain: false,
        };
        let results = manager.search("articles", query, None).await?;
        assert!(results.total > 0);

        Ok(())
    }

    /// End-to-end check of the ES-style dynamic mapping: fields absent from
    /// the configured schema are indexed into the `_dynamic` JSON catch-all
    /// and become queryable by their original name (including nested/dotted
    /// fields and range queries).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_dynamic_schema_indexes_and_queries_unknown_fields() -> Result<()> {
        let temp = TempDir::new()?;
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&schemas_dir)?;

        fs::write(
            schemas_dir.join("dynamic.yaml"),
            r#"
collection: dynamic
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
"#,
        )?;

        let text_backend = Arc::new(TextBackend::new(&data_dir)?);
        let vector_backend = Arc::new(VectorBackend::new(&data_dir)?);
        let manager = CollectionManager::new(&schemas_dir, text_backend, vector_backend, None)?;
        manager.initialize().await?;

        // Index a doc with one known field plus unknown flat and nested fields
        // (mirrors Kibana saved-object shapes like typeMigrationVersion and
        // migrationVersion.<plugin>).
        let doc = Document {
            id: "doc1".to_string(),
            fields: HashMap::from([
                ("title".to_string(), json!("Config")),
                ("typeMigrationVersion".to_string(), json!("7.14.1")),
                ("migrationVersion".to_string(), json!({"core-usage-stats": "7.14.1"})),
            ]),
        };
        manager.index("dynamic", vec![doc]).await?;

        let mk = |qs: &str| Query {
            vector: None,
            query_string: qs.to_string(),
            fields: vec!["title".to_string()],
            limit: 10,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: false,
            explain: false,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
        };

        // Term query on an unknown flat field resolves via _dynamic.
        let r = manager
            .search("dynamic", mk("typeMigrationVersion:7.14.1"), None)
            .await?;
        assert_eq!(
            r.total, 1,
            "unknown flat field should be queryable through _dynamic"
        );

        // Range query on an unknown field (Tantivy 0.26 fast-field JSON range).
        let r = manager
            .search("dynamic", mk("typeMigrationVersion:[* TO 8.0.0}"), None)
            .await?;
        assert_eq!(r.total, 1, "range on unknown field should match doc1");

        // Dotted/nested unknown field (expand_dots on _dynamic).
        let r = manager
            .search(
                "dynamic",
                mk("migrationVersion.core-usage-stats:7.14.1"),
                None,
            )
            .await?;
        assert_eq!(
            r.total, 1,
            "nested unknown field should be queryable via _dynamic subpath"
        );

        Ok(())
    }

    // ========================================================================
    // validate_collection_name tests
    // ========================================================================

    #[test]
    fn test_validate_collection_name_valid() {
        assert!(CollectionManager::validate_collection_name("articles").is_ok());
        assert!(CollectionManager::validate_collection_name("my-collection").is_ok());
        assert!(CollectionManager::validate_collection_name("my_collection").is_ok());
        assert!(CollectionManager::validate_collection_name("logs-2026-01").is_ok());
        assert!(CollectionManager::validate_collection_name("a").is_ok());
        assert!(CollectionManager::validate_collection_name("A-B_c-123").is_ok());
    }

    #[test]
    fn test_validate_collection_name_empty() {
        let err = CollectionManager::validate_collection_name("").unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn test_validate_collection_name_special_chars() {
        assert!(CollectionManager::validate_collection_name("has space").is_err());
        assert!(CollectionManager::validate_collection_name("has.dot").is_err());
        assert!(CollectionManager::validate_collection_name("has/slash").is_err());
        assert!(CollectionManager::validate_collection_name("has@at").is_err());
        assert!(CollectionManager::validate_collection_name("has!bang").is_err());
        assert!(CollectionManager::validate_collection_name("has#hash").is_err());
        assert!(CollectionManager::validate_collection_name("../escape").is_err());
    }

    // ========================================================================
    // delete tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_delete_documents() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        // Index two documents
        manager
            .index(
                "articles",
                vec![
                    Document {
                        id: "d1".to_string(),
                        fields: HashMap::from([("title".into(), json!("First"))]),
                    },
                    Document {
                        id: "d2".to_string(),
                        fields: HashMap::from([("title".into(), json!("Second"))]),
                    },
                ],
            )
            .await?;

        // Delete one document
        manager.delete("articles", vec!["d1".to_string()]).await?;

        // Verify the deleted document is gone
        let doc = manager.get("articles", "d1").await?;
        assert!(doc.is_none(), "Deleted document should not be found");

        // The other document should still exist
        let doc2 = manager.get("articles", "d2").await?;
        assert!(doc2.is_some(), "Non-deleted document should still exist");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_delete_nonexistent_collection() {
        let temp = TempDir::new().unwrap();
        let (manager, _) = setup_manager(&temp, "articles").await;

        let result = manager.delete("nonexistent", vec!["d1".to_string()]).await;
        assert!(result.is_err());
    }

    // ========================================================================
    // stats tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_stats_empty_collection() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let stats = manager.stats("articles").await?;
        assert_eq!(stats.document_count, 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_stats_after_indexing() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        manager
            .index(
                "articles",
                vec![Document {
                    id: "d1".to_string(),
                    fields: HashMap::from([("title".into(), json!("Test"))]),
                }],
            )
            .await?;

        let stats = manager.stats("articles").await?;
        assert_eq!(stats.document_count, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_stats_nonexistent_collection() {
        let temp = TempDir::new().unwrap();
        let (manager, _) = setup_manager(&temp, "articles").await;

        let result = manager.stats("nonexistent").await;
        assert!(result.is_err());
    }

    // ========================================================================
    // get tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_get_existing_document() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        manager
            .index(
                "articles",
                vec![Document {
                    id: "d1".to_string(),
                    fields: HashMap::from([("title".into(), json!("Hello World"))]),
                }],
            )
            .await?;

        let doc = manager.get("articles", "d1").await?;
        assert!(doc.is_some());
        let doc = doc.unwrap();
        assert_eq!(doc.id, "d1");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_get_missing_document() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let doc = manager.get("articles", "nonexistent").await?;
        assert!(doc.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_get_nonexistent_collection() {
        let temp = TempDir::new().unwrap();
        let (manager, _) = setup_manager(&temp, "articles").await;

        let result = manager.get("nonexistent", "d1").await;
        assert!(result.is_err());
    }

    // ========================================================================
    // search_with_aggs tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_search_with_aggs_nonexistent_collection() {
        let temp = TempDir::new().unwrap();
        let (manager, _) = setup_manager(&temp, "articles").await;

        let q = make_query("test", 10);
        let result = manager.search_with_aggs("nonexistent", &q, vec![]).await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_search_with_aggs_empty_aggregations() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        // Index a document
        manager
            .index(
                "articles",
                vec![Document {
                    id: "d1".to_string(),
                    fields: HashMap::from([("title".into(), json!("Test document"))]),
                }],
            )
            .await?;

        let q = make_query("test", 10);
        let result = manager.search_with_aggs("articles", &q, vec![]).await?;
        // With empty agg list, results should still have search results
        assert!(result.results.len() <= result.total as usize);
        Ok(())
    }

    // ========================================================================
    // add_collection / remove_collection / persist_schema / remove_schema_file
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_add_and_remove_collection() -> Result<()> {
        let temp = TempDir::new()?;
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&schemas_dir)?;

        let text_backend = Arc::new(TextBackend::new(&data_dir)?);
        let vector_backend = Arc::new(VectorBackend::new(&data_dir)?);
        let manager = CollectionManager::new(&schemas_dir, text_backend, vector_backend, None)?;
        manager.initialize().await?;

        // Initially no collections
        assert!(manager.list_collections().is_empty());

        // Add a collection dynamically
        let schema_yaml = r#"
collection: dynamic
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
"#;
        let schema: crate::schema::CollectionSchema = serde_yaml::from_str(schema_yaml)?;
        manager.add_collection(schema).await?;

        // Verify it was added
        assert!(manager.collection_exists("dynamic"));
        assert_eq!(manager.list_collections().len(), 1);

        // Index a document
        manager
            .index(
                "dynamic",
                vec![Document {
                    id: "d1".to_string(),
                    fields: HashMap::from([("title".into(), json!("Dynamic Doc"))]),
                }],
            )
            .await?;

        let results = manager
            .search("dynamic", make_query("dynamic", 10), None)
            .await?;
        assert!(results.total > 0);

        // Remove the collection
        manager.remove_collection("dynamic").await?;

        assert!(!manager.collection_exists("dynamic"));
        assert!(manager.list_collections().is_empty());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_remove_collection_nonexistent() {
        let temp = TempDir::new().unwrap();
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&schemas_dir).unwrap();

        let text_backend = Arc::new(TextBackend::new(&data_dir).unwrap());
        let vector_backend = Arc::new(VectorBackend::new(&data_dir).unwrap());
        let manager =
            CollectionManager::new(&schemas_dir, text_backend, vector_backend, None).unwrap();
        manager.initialize().await.unwrap();

        let result = manager.remove_collection("nonexistent").await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_persist_schema_and_remove() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, schemas_dir) = setup_manager(&temp, "articles").await;

        let schema = manager.get_schema("articles").unwrap();

        // Persist the schema
        let path = manager.persist_schema(&schema)?;
        assert!(path.exists());
        assert!(path.to_str().unwrap().ends_with("articles.yaml"));

        // Verify file content is valid YAML
        let content = fs::read_to_string(&path)?;
        let _: crate::schema::CollectionSchema = serde_yaml::from_str(&content)?;

        // Remove the schema file
        manager.remove_schema_file("articles")?;
        assert!(!schemas_dir.join("articles.yaml").exists());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_remove_schema_file_nonexistent() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        // Removing a schema file that does not exist should succeed (no-op)
        let result = manager.remove_schema_file("nonexistent");
        assert!(result.is_ok());

        Ok(())
    }

    // ========================================================================
    // collection_exists / get_schema / list_collections / lint_schemas
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_collection_exists() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        assert!(manager.collection_exists("articles"));
        assert!(!manager.collection_exists("nonexistent"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_get_schema() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let schema = manager.get_schema("articles");
        assert!(schema.is_some());
        assert_eq!(schema.unwrap().collection, "articles");

        let missing = manager.get_schema("nonexistent");
        assert!(missing.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_list_collections() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let collections = manager.list_collections();
        assert_eq!(collections.len(), 1);
        assert!(collections.contains(&"articles".to_string()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_lint_schemas_clean() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let issues = manager.lint_schemas();
        assert!(issues.is_empty(), "Valid schema should have no lint issues");
        Ok(())
    }

    // ========================================================================
    // merge_multi_collection_rrf tests
    // ========================================================================

    #[test]
    fn test_merge_multi_collection_rrf_empty() {
        let result = CollectionManager::merge_multi_collection_rrf(vec![], 60, 10);
        assert_eq!(result.total, 0);
        assert!(result.results.is_empty());
    }

    #[test]
    fn test_merge_multi_collection_rrf_single_collection() {
        let results = SearchResults {
            results: vec![
                crate::backends::SearchResult {
                    id: "d1".to_string(),
                    score: 1.0,
                    fields: HashMap::new(),
                    highlight: None,
                    score_explanation: None,
                },
                crate::backends::SearchResult {
                    id: "d2".to_string(),
                    score: 0.5,
                    fields: HashMap::new(),
                    highlight: None,
                    score_explanation: None,
                },
            ],
            total: 2,
            latency_ms: 0,
        };

        let merged = CollectionManager::merge_multi_collection_rrf(
            vec![("col1".to_string(), results)],
            60,
            10,
        );

        assert_eq!(merged.total, 2);
        assert_eq!(merged.results[0].collection, "col1");
        assert_eq!(merged.results[1].collection, "col1");
        // RRF score for rank 1 = 1/(60+1), rank 2 = 1/(60+2)
        assert!(merged.results[0].score > merged.results[1].score);
    }

    #[test]
    fn test_merge_multi_collection_rrf_limit_truncation() {
        let results = SearchResults {
            results: (0..20)
                .map(|i| crate::backends::SearchResult {
                    id: format!("d{}", i),
                    score: 1.0 - (i as f32 * 0.01),
                    fields: HashMap::new(),
                    highlight: None,
                    score_explanation: None,
                })
                .collect(),
            total: 20,
            latency_ms: 0,
        };

        let merged = CollectionManager::merge_multi_collection_rrf(
            vec![("col1".to_string(), results)],
            60,
            5,
        );

        assert_eq!(merged.results.len(), 5);
        assert_eq!(merged.total, 20);
    }

    // ========================================================================
    // glob_match tests
    // ========================================================================

    #[test]
    fn test_glob_match() {
        // Test exact match
        assert!(CollectionManager::glob_match("articles", "articles"));
        assert!(!CollectionManager::glob_match("articles", "products"));

        // Test wildcard at end
        assert!(CollectionManager::glob_match("logs-*", "logs-2026"));
        assert!(CollectionManager::glob_match("logs-*", "logs-2026-01"));
        assert!(!CollectionManager::glob_match("logs-*", "articles"));

        // Test wildcard at beginning
        assert!(CollectionManager::glob_match("*-products", "us-products"));
        assert!(CollectionManager::glob_match("*-products", "eu-products"));
        assert!(!CollectionManager::glob_match("*-products", "products-us"));

        // Test wildcard in middle
        assert!(CollectionManager::glob_match(
            "logs-*-backup",
            "logs-2026-backup"
        ));
        assert!(!CollectionManager::glob_match("logs-*-backup", "logs-2026"));

        // Test multiple wildcards
        assert!(CollectionManager::glob_match("*-logs-*", "us-logs-2026"));
        assert!(CollectionManager::glob_match("*-*", "a-b"));

        // Test empty patterns
        assert!(CollectionManager::glob_match("*", "anything"));
        assert!(CollectionManager::glob_match("*", ""));
    }

    #[test]
    fn test_glob_match_question_mark() {
        assert!(CollectionManager::glob_match("a?c", "abc"));
        assert!(!CollectionManager::glob_match("a?c", "ac"));
        assert!(!CollectionManager::glob_match("a?c", "abdc"));
    }

    // ========================================================================
    // expand_collection_patterns tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_expand_collection_patterns_exact() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let expanded = manager.expand_collection_patterns(&["articles".to_string()]);
        assert_eq!(expanded, vec!["articles".to_string()]);

        // Non-existent exact name should not be returned
        let expanded = manager.expand_collection_patterns(&["nonexistent".to_string()]);
        assert!(expanded.is_empty());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_expand_collection_patterns_no_duplicates() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let expanded =
            manager.expand_collection_patterns(&["articles".to_string(), "articles".to_string()]);
        assert_eq!(expanded.len(), 1);
        Ok(())
    }

    // ========================================================================
    // multi_search tests
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_multi_search() -> Result<()> {
        let temp = TempDir::new()?;
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");

        std::fs::create_dir_all(&schemas_dir)?;

        // Create two collections
        fs::write(
            schemas_dir.join("products.yaml"),
            r#"
collection: products
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
"#,
        )?;

        fs::write(
            schemas_dir.join("articles.yaml"),
            r#"
collection: articles
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
        stored: true
"#,
        )?;

        let text_backend = Arc::new(TextBackend::new(&data_dir)?);
        let vector_backend = Arc::new(VectorBackend::new(&data_dir)?);
        let manager = CollectionManager::new(&schemas_dir, text_backend, vector_backend, None)?;
        manager.initialize().await?;

        // Index documents in both collections
        manager
            .index(
                "products",
                vec![Document {
                    id: "p1".to_string(),
                    fields: HashMap::from([("title".to_string(), json!("Rust Book"))]),
                }],
            )
            .await?;

        manager
            .index(
                "articles",
                vec![Document {
                    id: "a1".to_string(),
                    fields: HashMap::from([("title".to_string(), json!("Learning Rust"))]),
                }],
            )
            .await?;

        // Multi-search across both collections
        let query = Query {
            vector: None,
            query_string: "rust".to_string(),
            fields: vec!["title".to_string()],
            limit: 10,
            offset: 0,
            merge_strategy: None,
            text_weight: None,
            vector_weight: None,
            highlight: None,
            rrf_k: None,
            min_score: None,
            score_function: None,
            skip_ranking: false,
            sort: Vec::new(),
            exists_fields: Vec::new(),
            not_exists_fields: Vec::new(),
            explain: false,
        };
        let results = manager
            .multi_search(
                &["products".to_string(), "articles".to_string()],
                query,
                None,
            )
            .await?;

        assert_eq!(results.total, 2);
        assert_eq!(results.collections_searched.len(), 2);

        // Verify results include collection info
        let collections: Vec<&String> = results.results.iter().map(|r| &r.collection).collect();
        assert!(collections.contains(&&"products".to_string()));
        assert!(collections.contains(&&"articles".to_string()));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_multi_search_empty_patterns() -> Result<()> {
        let temp = TempDir::new()?;
        let (manager, _) = setup_manager(&temp, "articles").await;

        let results = manager
            .multi_search(&["nonexistent-*".to_string()], make_query("test", 10), None)
            .await?;
        assert_eq!(results.total, 0);
        assert!(results.collections_searched.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_multi_search_with_wildcard() -> Result<()> {
        let temp = TempDir::new()?;
        let schemas_dir = temp.path().join("schemas");
        let data_dir = temp.path().join("data");

        std::fs::create_dir_all(&schemas_dir)?;

        // Create collections with pattern naming
        for month in ["01", "02", "03"] {
            fs::write(
                schemas_dir.join(format!("logs-2026-{}.yaml", month)),
                format!(
                    r#"
collection: logs-2026-{}
backends:
  text:
    fields:
      - name: message
        type: text
        indexed: true
        stored: true
"#,
                    month
                ),
            )?;
        }

        let text_backend = Arc::new(TextBackend::new(&data_dir)?);
        let vector_backend = Arc::new(VectorBackend::new(&data_dir)?);
        let manager = CollectionManager::new(&schemas_dir, text_backend, vector_backend, None)?;
        manager.initialize().await?;

        // Test pattern expansion
        let expanded = manager.expand_collection_patterns(&["logs-2026-*".to_string()]);
        assert_eq!(expanded.len(), 3);

        // Test non-matching pattern
        let empty = manager.expand_collection_patterns(&["nonexistent-*".to_string()]);
        assert!(empty.is_empty());

        Ok(())
    }

    // ========================================================================
    // resolve_rerank_config tests
    // ========================================================================

    #[test]
    fn test_resolve_rerank_config_none_when_no_config() {
        let schema_yaml = r#"
collection: test
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
"#;
        let schema: crate::schema::CollectionSchema = serde_yaml::from_str(schema_yaml).unwrap();
        let result = CollectionManager::resolve_rerank_config(&schema, None);
        assert!(result.is_none());
    }

    #[test]
    fn test_resolve_rerank_config_override_disables() {
        let schema_yaml = r#"
collection: test
backends:
  text:
    fields:
      - name: title
        type: text
        indexed: true
reranking:
  type: score_function
  score_function: "_score * 2"
  candidates: 50
"#;
        let schema: crate::schema::CollectionSchema = serde_yaml::from_str(schema_yaml).unwrap();
        let override_opts = crate::ranking::reranker::RerankOptions {
            enabled: false,
            candidates: 100,
            text_fields: vec![],
        };
        let result = CollectionManager::resolve_rerank_config(&schema, Some(&override_opts));
        assert!(result.is_none());
    }

    // ========================================================================
    // index error paths
    // ========================================================================

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_index_nonexistent_collection() {
        let temp = TempDir::new().unwrap();
        let (manager, _) = setup_manager(&temp, "articles").await;

        let result = manager
            .index(
                "nonexistent",
                vec![Document {
                    id: "d1".to_string(),
                    fields: HashMap::new(),
                }],
            )
            .await;
        assert!(result.is_err());
    }
}
