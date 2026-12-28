//! Node.js bindings for Ruvector via NAPI-RS
//!
//! High-performance Rust vector database with zero-copy buffer sharing,
//! async/await support, and complete TypeScript type definitions.

#![allow(clippy::all)]
#![allow(clippy::pedantic)]

use napi::bindgen_prelude::*;
use napi::JsObject;
use napi_derive::napi;
use ruvector_core::{
    types::{DbOptions, HnswConfig, QuantizationConfig},
    DistanceMetric, RuvectorError, SearchQuery, SearchResult, VectorDB as CoreVectorDB,
    VectorEntry,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

// Import new crates
use ruvector_collections::CollectionManager as CoreCollectionManager;
use ruvector_filter::FilterExpression;
use ruvector_metrics::{gather_metrics, HealthChecker, HealthStatus};
use std::path::PathBuf;

/// Distance metric for similarity calculation
#[napi(string_enum)]
#[derive(Debug)]
pub enum JsDistanceMetric {
    /// Euclidean (L2) distance
    Euclidean,
    /// Cosine similarity (converted to distance)
    Cosine,
    /// Dot product (converted to distance for maximization)
    DotProduct,
    /// Manhattan (L1) distance
    Manhattan,
}

impl From<JsDistanceMetric> for DistanceMetric {
    fn from(metric: JsDistanceMetric) -> Self {
        match metric {
            JsDistanceMetric::Euclidean => DistanceMetric::Euclidean,
            JsDistanceMetric::Cosine => DistanceMetric::Cosine,
            JsDistanceMetric::DotProduct => DistanceMetric::DotProduct,
            JsDistanceMetric::Manhattan => DistanceMetric::Manhattan,
        }
    }
}

/// Quantization configuration
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsQuantizationConfig {
    /// Quantization type: "none", "scalar", "product", "binary"
    pub r#type: String,
    /// Number of subspaces (for product quantization)
    pub subspaces: Option<u32>,
    /// Codebook size (for product quantization)
    pub k: Option<u32>,
}

impl From<JsQuantizationConfig> for QuantizationConfig {
    fn from(config: JsQuantizationConfig) -> Self {
        match config.r#type.as_str() {
            "none" => QuantizationConfig::None,
            "scalar" => QuantizationConfig::Scalar,
            "product" => QuantizationConfig::Product {
                subspaces: config.subspaces.unwrap_or(16) as usize,
                k: config.k.unwrap_or(256) as usize,
            },
            "binary" => QuantizationConfig::Binary,
            // Turbo4 (ADR-296): applied 4-bit quantization. Seed/multiplier
            // use the core defaults; a full JS surface can extend this later.
            "turbo4" => QuantizationConfig::Turbo4 {
                rotation_seed: ruvector_core::types::default_turbo4_rotation_seed(),
                rescore_multiplier: ruvector_core::types::default_turbo4_rescore_multiplier(),
                policy: ruvector_core::types::SearchPolicy::default(),
                search_quantization: ruvector_core::types::SearchQuantization::default(),
            },
            _ => QuantizationConfig::Scalar,
        }
    }
}

/// HNSW index configuration
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsHnswConfig {
    /// Number of connections per layer (M)
    pub m: Option<u32>,
    /// Size of dynamic candidate list during construction
    pub ef_construction: Option<u32>,
    /// Size of dynamic candidate list during search
    pub ef_search: Option<u32>,
    /// Maximum number of elements
    pub max_elements: Option<u32>,
}

impl From<JsHnswConfig> for HnswConfig {
    fn from(config: JsHnswConfig) -> Self {
        HnswConfig {
            m: config.m.unwrap_or(32) as usize,
            ef_construction: config.ef_construction.unwrap_or(200) as usize,
            ef_search: config.ef_search.unwrap_or(100) as usize,
            max_elements: config.max_elements.unwrap_or(10_000_000) as usize,
        }
    }
}

/// Database configuration options
#[napi(object)]
#[derive(Debug)]
pub struct JsDbOptions {
    /// Vector dimensions
    pub dimensions: u32,
    /// Distance metric
    pub distance_metric: Option<JsDistanceMetric>,
    /// Storage path
    pub storage_path: Option<String>,
    /// HNSW configuration
    pub hnsw_config: Option<JsHnswConfig>,
    /// Quantization configuration
    pub quantization: Option<JsQuantizationConfig>,
    /// Open an existing store read-only: nothing reaches its file, and
    /// insert, insertBatch and delete reject with "the database is open
    /// read-only". Takes a shared lock, so read-only opens coexist, a writer
    /// is refused while one holds the file and a reader while a writer does,
    /// in this process or another. Never stored.
    pub read_only: Option<bool>,
}

impl From<JsDbOptions> for DbOptions {
    fn from(options: JsDbOptions) -> Self {
        DbOptions {
            dimensions: options.dimensions as usize,
            distance_metric: options
                .distance_metric
                .map(Into::into)
                .unwrap_or(DistanceMetric::Cosine),
            storage_path: options
                .storage_path
                .unwrap_or_else(|| "./ruvector.db".to_string()),
            hnsw_config: options.hnsw_config.map(Into::into),
            quantization: options.quantization.map(Into::into),
        }
    }
}

/// Vector entry
#[napi(object)]
pub struct JsVectorEntry {
    /// Optional ID (auto-generated if not provided)
    pub id: Option<String>,
    /// Vector data as Float32Array or array of numbers
    pub vector: Float32Array,
    /// Optional metadata as JSON string (use JSON.stringify on objects)
    pub metadata: Option<String>,
}

/// Parse an optional JSON object without silently dropping invalid user input.
///
/// Malformed metadata must not turn into a metadata-free write, and malformed
/// search filters must not accidentally turn a constrained query into an
/// unconstrained one.
fn parse_optional_json_object(
    field: &str,
    raw: Option<&str>,
) -> Result<Option<std::collections::HashMap<String, serde_json::Value>>> {
    raw.map(|s| {
        serde_json::from_str::<std::collections::HashMap<String, serde_json::Value>>(s)
            .map_err(|err| Error::from_reason(format!("Invalid {field} JSON object: {err}")))
    })
    .transpose()
}

impl JsVectorEntry {
    fn to_core(&self) -> Result<VectorEntry> {
        let metadata = parse_optional_json_object("metadata", self.metadata.as_deref())?;

        Ok(VectorEntry {
            id: self.id.clone(),
            vector: self.vector.to_vec(),
            metadata,
        })
    }
}

/// Search query parameters
#[napi(object)]
pub struct JsSearchQuery {
    /// Query vector as Float32Array or array of numbers
    pub vector: Float32Array,
    /// Number of results to return (top-k)
    pub k: u32,
    /// Optional ef_search parameter for HNSW
    pub ef_search: Option<u32>,
    /// Optional metadata filter as JSON string (use JSON.stringify on objects)
    pub filter: Option<String>,
}

impl JsSearchQuery {
    fn to_core(&self) -> Result<SearchQuery> {
        let filter = parse_optional_json_object("filter", self.filter.as_deref())?;

        Ok(SearchQuery {
            vector: self.vector.to_vec(),
            k: self.k as usize,
            filter,
            ef_search: self.ef_search.map(|v| v as usize),
        })
    }
}

/// Search result with similarity score
#[napi(object)]
#[derive(Clone)]
pub struct JsSearchResult {
    /// Vector ID
    pub id: String,
    /// Distance/similarity score (lower is better for distance metrics)
    pub score: f64,
    /// Vector data (if requested)
    pub vector: Option<Float32Array>,
    /// Metadata as JSON string (use JSON.parse to convert to object)
    pub metadata: Option<String>,
}

impl From<SearchResult> for JsSearchResult {
    fn from(result: SearchResult) -> Self {
        // Convert Vec<f32> to Float32Array
        let vector = result.vector.map(|v| Float32Array::new(v));

        // Convert HashMap to JSON string
        let metadata = result.metadata.and_then(|m| serde_json::to_string(&m).ok());

        JsSearchResult {
            id: result.id,
            score: f64::from(result.score),
            vector,
            metadata,
        }
    }
}

/// High-performance vector database with HNSW indexing
#[napi]
pub struct VectorDB {
    /// `None` once `close()` has released the database.
    inner: Arc<RwLock<Option<CoreVectorDB>>>,
    /// The calls issued on this handle that have not finished yet.
    calls: Arc<Calls>,
}

/// Run `f` against the open database, or fail as closed: `inner` is `None`
/// for a call issued after `close()`, and holds `None` once `close()` has
/// released the database.
fn with_open<T>(
    inner: Option<&RwLock<Option<CoreVectorDB>>>,
    f: impl FnOnce(&CoreVectorDB) -> ruvector_core::Result<T>,
) -> ruvector_core::Result<T> {
    let closed = || {
        Err(RuvectorError::StorageError(
            "the database is closed".to_string(),
        ))
    };
    let Some(inner) = inner else {
        return closed();
    };
    let guard = inner.read().expect("RwLock poisoned");
    match guard.as_ref() {
        Some(db) => f(db),
        None => closed(),
    }
}

#[derive(Default)]
struct CallState {
    in_flight: usize,
    closed: bool,
}

/// Counts the calls issued on one handle, so `close()` can wait for them.
///
/// A call registers synchronously at the JS call site, before its promise is
/// returned: the work itself starts later on another thread, so registering
/// there would let a `close()` issued after the call overtake it.
#[derive(Default)]
struct Calls {
    state: Mutex<CallState>,
    idle: Condvar,
}

/// Keeps `close()` waiting until the call holding it has finished its work.
/// Empty for a call issued after `close()`, which then fails as closed.
struct CallGuard(Option<Arc<Calls>>);

impl Calls {
    // A poisoned lock only means a panic elsewhere; the counter stays valid.
    fn lock(&self) -> MutexGuard<'_, CallState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(self: &Arc<Self>) -> CallGuard {
        let mut state = self.lock();
        if state.closed {
            return CallGuard(None);
        }
        state.in_flight += 1;
        CallGuard(Some(Arc::clone(self)))
    }

    /// Refuse every call registered from now on.
    fn close(&self) {
        self.lock().closed = true;
    }

    /// Wait until every call registered before `close()` has finished.
    fn wait_idle(&self) {
        let mut state = self.lock();
        while state.in_flight > 0 {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl CallGuard {
    fn is_registered(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(calls) = self.0.take() {
            let mut state = calls.lock();
            state.in_flight -= 1;
            if state.in_flight == 0 {
                calls.idle.notify_all();
            }
        }
    }
}

impl VectorDB {
    fn open(db: CoreVectorDB) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Some(db))),
            calls: Arc::new(Calls::default()),
        }
    }

    /// Register a call now and return the promise of its result.
    ///
    /// `work` runs on the blocking pool, converts its arguments there, and
    /// releases the registration when it returns. A call issued after
    /// `close()` gets no database, so it fails as closed even when it runs
    /// before `close()` has dropped the engine. `resolve` builds the JS value
    /// on the JS thread.
    fn call<T, V>(
        &self,
        env: Env,
        work: impl FnOnce(Option<&RwLock<Option<CoreVectorDB>>>) -> Result<T> + Send + 'static,
        resolve: impl FnOnce(T) -> Result<V> + 'static,
    ) -> Result<JsObject>
    where
        T: Send + 'static,
        V: ToNapiValue + 'static,
    {
        let registration = self.calls.register();
        let db = registration
            .is_registered()
            .then(|| Arc::clone(&self.inner));
        env.execute_tokio_future(
            async move {
                tokio::task::spawn_blocking(move || {
                    let result = work(db.as_deref());
                    drop(registration);
                    result
                })
                .await
                .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
            },
            move |_env, value| resolve(value),
        )
    }
}

#[napi]
impl VectorDB {
    /// Create a new vector database with the given options
    ///
    /// # Example
    /// ```javascript
    /// const db = new VectorDB({
    ///   dimensions: 384,
    ///   distanceMetric: 'Cosine',
    ///   storagePath: './vectors.db',
    ///   hnswConfig: {
    ///     m: 32,
    ///     efConstruction: 200,
    ///     efSearch: 100
    ///   }
    /// });
    /// ```
    #[napi(constructor)]
    pub fn new(options: JsDbOptions) -> Result<Self> {
        let read_only = options.read_only.unwrap_or(false);
        let core_options: DbOptions = options.into();
        let db = if read_only {
            CoreVectorDB::open_read_only(core_options).map_err(|e| {
                Error::from_reason(format!("Failed to open database read-only: {}", e))
            })?
        } else {
            CoreVectorDB::new(core_options)
                .map_err(|e| Error::from_reason(format!("Failed to create database: {}", e)))?
        };

        Ok(Self::open(db))
    }

    /// Create a vector database with default options
    ///
    /// # Example
    /// ```javascript
    /// const db = VectorDB.withDimensions(384);
    /// ```
    #[napi(factory)]
    pub fn with_dimensions(dimensions: u32) -> Result<Self> {
        let db = CoreVectorDB::with_dimensions(dimensions as usize)
            .map_err(|e| Error::from_reason(format!("Failed to create database: {}", e)))?;

        Ok(Self::open(db))
    }

    /// Insert a vector entry into the database
    ///
    /// Returns the ID of the inserted vector (auto-generated if not provided)
    ///
    /// # Example
    /// ```javascript
    /// const id = await db.insert({
    ///   vector: new Float32Array([1.0, 2.0, 3.0]),
    ///   metadata: { text: 'example' }
    /// });
    /// ```
    #[napi(ts_return_type = "Promise<string>")]
    pub fn insert(&self, env: Env, entry: JsVectorEntry) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                let core_entry = entry.to_core()?;
                with_open(db, |db| db.insert(core_entry))
                    .map_err(|e| Error::from_reason(format!("Insert failed: {}", e)))
            },
            Ok,
        )
    }

    /// Insert multiple vectors in a batch
    ///
    /// Returns an array of IDs for the inserted vectors
    ///
    /// # Example
    /// ```javascript
    /// const ids = await db.insertBatch([
    ///   { vector: new Float32Array([1, 2, 3]) },
    ///   { vector: new Float32Array([4, 5, 6]) }
    /// ]);
    /// ```
    #[napi(ts_return_type = "Promise<Array<string>>")]
    pub fn insert_batch(&self, env: Env, entries: Vec<JsVectorEntry>) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                let core_entries: Vec<VectorEntry> = entries
                    .iter()
                    .map(JsVectorEntry::to_core)
                    .collect::<Result<_>>()?;
                with_open(db, |db| db.insert_batch(core_entries))
                    .map_err(|e| Error::from_reason(format!("Batch insert failed: {}", e)))
            },
            Ok,
        )
    }

    /// Search for similar vectors
    ///
    /// Returns an array of search results sorted by similarity
    ///
    /// # Example
    /// ```javascript
    /// const results = await db.search({
    ///   vector: new Float32Array([1, 2, 3]),
    ///   k: 10,
    ///   filter: { category: 'example' }
    /// });
    /// ```
    #[napi(ts_return_type = "Promise<Array<JsSearchResult>>")]
    pub fn search(&self, env: Env, query: JsSearchQuery) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                let core_query = query.to_core()?;
                with_open(db, |db| db.search(core_query))
                    .map_err(|e| Error::from_reason(format!("Search failed: {}", e)))
            },
            |results| {
                Ok(results
                    .into_iter()
                    .map(JsSearchResult::from)
                    .collect::<Vec<_>>())
            },
        )
    }

    /// Delete a vector by ID
    ///
    /// Returns true if the vector was deleted, false if not found
    ///
    /// # Example
    /// ```javascript
    /// const deleted = await db.delete('vector-id');
    /// ```
    #[napi(ts_return_type = "Promise<boolean>")]
    pub fn delete(&self, env: Env, id: String) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                with_open(db, |db| db.delete(&id))
                    .map_err(|e| Error::from_reason(format!("Delete failed: {}", e)))
            },
            Ok,
        )
    }

    /// Get a vector by ID
    ///
    /// Returns the vector entry if found, null otherwise
    ///
    /// # Example
    /// ```javascript
    /// const entry = await db.get('vector-id');
    /// if (entry) {
    ///   console.log('Found:', entry.metadata);
    /// }
    /// ```
    #[napi(ts_return_type = "Promise<JsVectorEntry | null>")]
    pub fn get(&self, env: Env, id: String) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                with_open(db, |db| db.get(&id))
                    .map_err(|e| Error::from_reason(format!("Get failed: {}", e)))
            },
            |result| {
                Ok(result.map(|entry| {
                    // Convert HashMap to JSON string
                    let metadata = entry.metadata.and_then(|m| serde_json::to_string(&m).ok());

                    JsVectorEntry {
                        id: entry.id,
                        vector: Float32Array::new(entry.vector),
                        metadata,
                    }
                }))
            },
        )
    }

    /// Get the number of vectors in the database
    ///
    /// # Example
    /// ```javascript
    /// const count = await db.len();
    /// console.log(`Database contains ${count} vectors`);
    /// ```
    #[napi(ts_return_type = "Promise<number>")]
    pub fn len(&self, env: Env) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                with_open(db, |db| db.len())
                    .map_err(|e| Error::from_reason(format!("Len failed: {}", e)))
            },
            |len| Ok(len as u32),
        )
    }

    /// Check if the database is empty
    ///
    /// # Example
    /// ```javascript
    /// if (await db.isEmpty()) {
    ///   console.log('Database is empty');
    /// }
    /// ```
    #[napi(ts_return_type = "Promise<boolean>")]
    pub fn is_empty(&self, env: Env) -> Result<JsObject> {
        self.call(
            env,
            move |db| {
                with_open(db, |db| db.is_empty())
                    .map_err(|e| Error::from_reason(format!("IsEmpty failed: {}", e)))
            },
            Ok,
        )
    }

    /// Close the database and release its storage file
    ///
    /// Any call issued after `close()` rejects with "the database is closed";
    /// calls issued before it finish normally. The returned promise resolves
    /// once those calls have finished and the database is released, without
    /// blocking the JS thread meanwhile; it waits as long as they take. The
    /// store's file lock is released when the last handle on that file in
    /// this process closes. Calling it again returns a promise that resolves
    /// no earlier than the first.
    ///
    /// # Example
    /// ```javascript
    /// await db.close();
    /// const reopened = new VectorDB({ dimensions: 384, storagePath: './vectors.db' });
    /// ```
    #[napi(ts_return_type = "Promise<void>")]
    pub fn close(&self, env: Env) -> Result<JsObject> {
        self.calls.close();
        let calls = Arc::clone(&self.calls);
        let db = Arc::clone(&self.inner);
        env.execute_tokio_future(
            async move {
                tokio::task::spawn_blocking(move || {
                    calls.wait_idle();
                    // Dropped while the lock is held, so a second close(),
                    // which takes the lock too, resolves no earlier than this.
                    let mut slot = db.write().unwrap_or_else(PoisonError::into_inner);
                    drop(slot.take());
                })
                .await
                .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))
            },
            |_env, ()| Ok(()),
        )
    }
}

/// Get the version of the Ruvector library
#[napi]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Test function to verify the bindings are working
#[napi]
pub fn hello() -> String {
    "Hello from Ruvector Node.js bindings!".to_string()
}

/// Filter for metadata-based search
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsFilter {
    /// Field name to filter on
    pub field: String,
    /// Operator: "eq", "ne", "gt", "gte", "lt", "lte", "in", "match"
    pub operator: String,
    /// Value to compare against (JSON string)
    pub value: String,
}

impl JsFilter {
    fn to_filter_expression(&self) -> Result<FilterExpression> {
        let value: serde_json::Value = serde_json::from_str(&self.value)
            .map_err(|e| Error::from_reason(format!("Invalid JSON value: {}", e)))?;

        Ok(match self.operator.as_str() {
            "eq" => FilterExpression::eq(&self.field, value),
            "ne" => FilterExpression::ne(&self.field, value),
            "gt" => FilterExpression::gt(&self.field, value),
            "gte" => FilterExpression::gte(&self.field, value),
            "lt" => FilterExpression::lt(&self.field, value),
            "lte" => FilterExpression::lte(&self.field, value),
            "match" => FilterExpression::Match {
                field: self.field.clone(),
                text: value.as_str().unwrap_or("").to_string(),
            },
            _ => FilterExpression::eq(&self.field, value),
        })
    }
}

/// Collection configuration
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsCollectionConfig {
    /// Vector dimensions
    pub dimensions: u32,
    /// Distance metric
    pub distance_metric: Option<JsDistanceMetric>,
    /// HNSW configuration
    pub hnsw_config: Option<JsHnswConfig>,
    /// Quantization configuration
    pub quantization: Option<JsQuantizationConfig>,
}

impl From<JsCollectionConfig> for ruvector_collections::CollectionConfig {
    fn from(config: JsCollectionConfig) -> Self {
        ruvector_collections::CollectionConfig {
            dimensions: config.dimensions as usize,
            distance_metric: config
                .distance_metric
                .map(Into::into)
                .unwrap_or(DistanceMetric::Cosine),
            hnsw_config: config.hnsw_config.map(Into::into),
            quantization: config.quantization.map(Into::into),
            on_disk_payload: true,
        }
    }
}

/// Collection statistics
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsCollectionStats {
    /// Number of vectors in the collection
    pub vectors_count: u32,
    /// Disk space used in bytes
    pub disk_size_bytes: i64,
    /// RAM space used in bytes
    pub ram_size_bytes: i64,
}

impl From<ruvector_collections::CollectionStats> for JsCollectionStats {
    fn from(stats: ruvector_collections::CollectionStats) -> Self {
        JsCollectionStats {
            vectors_count: stats.vectors_count as u32,
            disk_size_bytes: stats.disk_size_bytes as i64,
            ram_size_bytes: stats.ram_size_bytes as i64,
        }
    }
}

/// Collection alias
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsAlias {
    /// Alias name
    pub alias: String,
    /// Collection name
    pub collection: String,
}

impl From<(String, String)> for JsAlias {
    fn from(tuple: (String, String)) -> Self {
        JsAlias {
            alias: tuple.0,
            collection: tuple.1,
        }
    }
}

/// Collection manager for multi-collection support
#[napi]
pub struct CollectionManager {
    inner: Arc<RwLock<CoreCollectionManager>>,
}

#[napi]
impl CollectionManager {
    /// Create a new collection manager
    ///
    /// # Example
    /// ```javascript
    /// const manager = new CollectionManager('./collections');
    /// ```
    #[napi(constructor)]
    pub fn new(base_path: Option<String>) -> Result<Self> {
        let path = PathBuf::from(base_path.unwrap_or_else(|| "./collections".to_string()));
        let manager = CoreCollectionManager::new(path).map_err(|e| {
            Error::from_reason(format!("Failed to create collection manager: {}", e))
        })?;

        Ok(Self {
            inner: Arc::new(RwLock::new(manager)),
        })
    }

    /// Create a new collection
    ///
    /// # Example
    /// ```javascript
    /// await manager.createCollection('my_vectors', {
    ///   dimensions: 384,
    ///   distanceMetric: 'Cosine'
    /// });
    /// ```
    #[napi]
    pub async fn create_collection(&self, name: String, config: JsCollectionConfig) -> Result<()> {
        let core_config: ruvector_collections::CollectionConfig = config.into();
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.write().expect("RwLock poisoned");
            manager.create_collection(&name, core_config)
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
        .map_err(|e| Error::from_reason(format!("Failed to create collection: {}", e)))
    }

    /// List all collections
    ///
    /// # Example
    /// ```javascript
    /// const collections = await manager.listCollections();
    /// console.log('Collections:', collections);
    /// ```
    #[napi]
    pub async fn list_collections(&self) -> Result<Vec<String>> {
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.read().expect("RwLock poisoned");
            manager.list_collections()
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))
    }

    /// Delete a collection
    ///
    /// # Example
    /// ```javascript
    /// await manager.deleteCollection('my_vectors');
    /// ```
    #[napi]
    pub async fn delete_collection(&self, name: String) -> Result<()> {
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.write().expect("RwLock poisoned");
            manager.delete_collection(&name)
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
        .map_err(|e| Error::from_reason(format!("Failed to delete collection: {}", e)))
    }

    /// Get collection statistics
    ///
    /// # Example
    /// ```javascript
    /// const stats = await manager.getStats('my_vectors');
    /// console.log(`Vectors: ${stats.vectorsCount}`);
    /// ```
    #[napi]
    pub async fn get_stats(&self, name: String) -> Result<JsCollectionStats> {
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.read().expect("RwLock poisoned");
            manager.collection_stats(&name)
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
        .map_err(|e| Error::from_reason(format!("Failed to get stats: {}", e)))
        .map(Into::into)
    }

    /// Create an alias for a collection
    ///
    /// # Example
    /// ```javascript
    /// await manager.createAlias('latest', 'my_vectors_v2');
    /// ```
    #[napi]
    pub async fn create_alias(&self, alias: String, collection: String) -> Result<()> {
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.write().expect("RwLock poisoned");
            manager.create_alias(&alias, &collection)
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
        .map_err(|e| Error::from_reason(format!("Failed to create alias: {}", e)))
    }

    /// Delete an alias
    ///
    /// # Example
    /// ```javascript
    /// await manager.deleteAlias('latest');
    /// ```
    #[napi]
    pub async fn delete_alias(&self, alias: String) -> Result<()> {
        let manager = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let manager = manager.write().expect("RwLock poisoned");
            manager.delete_alias(&alias)
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?
        .map_err(|e| Error::from_reason(format!("Failed to delete alias: {}", e)))
    }

    /// List all aliases
    ///
    /// # Example
    /// ```javascript
    /// const aliases = await manager.listAliases();
    /// for (const alias of aliases) {
    ///   console.log(`${alias.alias} -> ${alias.collection}`);
    /// }
    /// ```
    #[napi]
    pub async fn list_aliases(&self) -> Result<Vec<JsAlias>> {
        let manager = self.inner.clone();

        let aliases = tokio::task::spawn_blocking(move || {
            let manager = manager.read().expect("RwLock poisoned");
            manager.list_aliases()
        })
        .await
        .map_err(|e| Error::from_reason(format!("Task failed: {}", e)))?;

        Ok(aliases.into_iter().map(Into::into).collect())
    }
}

/// Health response
#[napi(object)]
#[derive(Debug, Clone)]
pub struct JsHealthResponse {
    /// Status: "healthy", "degraded", or "unhealthy"
    pub status: String,
    /// Version string
    pub version: String,
    /// Uptime in seconds
    pub uptime_seconds: i64,
}

/// Get Prometheus metrics
///
/// # Example
/// ```javascript
/// const metrics = getMetrics();
/// console.log(metrics);
/// ```
#[napi]
pub fn get_metrics() -> String {
    gather_metrics()
}

/// Get health status
///
/// # Example
/// ```javascript
/// const health = getHealth();
/// console.log(`Status: ${health.status}`);
/// console.log(`Uptime: ${health.uptimeSeconds}s`);
/// ```
#[napi]
pub fn get_health() -> JsHealthResponse {
    let checker = HealthChecker::new();
    let health = checker.health();

    JsHealthResponse {
        status: match health.status {
            HealthStatus::Healthy => "healthy".to_string(),
            HealthStatus::Degraded => "degraded".to_string(),
            HealthStatus::Unhealthy => "unhealthy".to_string(),
        },
        version: health.version,
        uptime_seconds: health.uptime_seconds as i64,
    }
}

#[cfg(test)]
mod strict_json_boundary_tests {
    use super::*;

    #[test]
    fn valid_optional_metadata_and_filter_objects_parse() {
        assert!(parse_optional_json_object("filter", None)
            .unwrap()
            .is_none());
        let parsed = parse_optional_json_object("filter", Some(r#"{"tenant":"A"}"#))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.get("tenant"), Some(&serde_json::json!("A")));
        let empty = parse_optional_json_object("metadata", Some("{}"))
            .unwrap()
            .unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn malformed_or_nonobject_json_is_not_silently_ignored() {
        for field in ["metadata", "filter"] {
            for raw in ["{broken", "null", "[]", "42", r#""string""#] {
                let err = parse_optional_json_object(field, Some(raw)).unwrap_err();
                assert!(
                    err.to_string().contains("Invalid"),
                    "invalid {field} input must have a useful error: {err}"
                );
            }
        }
    }
}

#[cfg(test)]
mod filter_end_to_end_tests {
    use super::*;

    fn entry(id: &str, v: [f32; 2], metadata: Option<&str>) -> JsVectorEntry {
        JsVectorEntry {
            id: Some(id.to_string()),
            vector: Float32Array::new(v.to_vec()),
            metadata: metadata.map(str::to_string),
        }
    }

    fn search(filter: Option<&str>) -> JsSearchQuery {
        JsSearchQuery {
            vector: Float32Array::new(vec![0.0, 0.0]),
            k: 10,
            ef_search: None,
            filter: filter.map(str::to_string),
        }
    }

    #[test]
    fn a_rejected_filter_never_returns_the_unfiltered_set() {
        let db = CoreVectorDB::new(DbOptions {
            dimensions: 2,
            distance_metric: DistanceMetric::Euclidean,
            storage_path: "memory://".to_string(),
            hnsw_config: Some(HnswConfig::default()),
            quantization: None,
        })
        .unwrap();
        for (i, cat) in ["A", "B", "B", "B"].iter().enumerate() {
            let md = format!(r#"{{"category": "{cat}"}}"#);
            db.insert(
                entry(&format!("v{i}"), [i as f32, 0.0], Some(&md))
                    .to_core()
                    .unwrap(),
            )
            .unwrap();
        }
        let hits = db
            .search(search(Some(r#"{"category": "A"}"#)).to_core().unwrap())
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["v0"]
        );
        // Before #1310 this parsed to `None` and searched unfiltered, returning all four vectors.
        assert!(search(Some(r#"{"category": "A""#)).to_core().is_err());
        assert!(entry("x", [0.0, 0.0], Some("[1]")).to_core().is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::{CallGuard, Calls};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::Duration;

    const STILL_WAITING: Duration = Duration::from_millis(100);
    const RELEASED: Duration = Duration::from_secs(5);

    fn in_flight(calls: &Calls) -> usize {
        calls.lock().in_flight
    }

    /// Start `wait_idle` on another thread; the receiver hears when it returns.
    fn waiter(calls: &Arc<Calls>) -> mpsc::Receiver<()> {
        let (done, heard) = mpsc::channel();
        let calls = Arc::clone(calls);
        thread::spawn(move || {
            calls.wait_idle();
            done.send(()).unwrap();
        });
        heard
    }

    #[test]
    fn a_call_registered_before_close_holds_the_waiter_until_it_finishes() {
        let calls = Arc::new(Calls::default());
        let guard = calls.register();
        assert!(guard.is_registered());
        calls.close();

        let heard = waiter(&calls);
        assert!(
            heard.recv_timeout(STILL_WAITING).is_err(),
            "the waiter returned with a call in flight"
        );

        drop(guard);
        heard
            .recv_timeout(RELEASED)
            .expect("the waiter was not released when the call finished");
        assert_eq!(in_flight(&calls), 0);
    }

    #[test]
    fn the_waiter_is_released_only_by_the_last_call() {
        let calls = Arc::new(Calls::default());
        let guards: Vec<CallGuard> = (0..3).map(|_| calls.register()).collect();
        assert_eq!(in_flight(&calls), 3);
        calls.close();

        let heard = waiter(&calls);
        let mut guards = guards.into_iter();
        for _ in 0..2 {
            drop(guards.next());
            assert!(
                heard.recv_timeout(STILL_WAITING).is_err(),
                "the waiter returned with calls in flight"
            );
        }
        let last = thread::spawn(move || drop(guards.next()));
        heard
            .recv_timeout(RELEASED)
            .expect("the last call's finish did not release the waiter");
        last.join().unwrap();
        assert_eq!(in_flight(&calls), 0);
    }

    #[test]
    fn a_call_registered_after_close_is_not_counted() {
        let calls = Arc::new(Calls::default());
        calls.close();
        let guard = calls.register();
        assert!(!guard.is_registered());
        assert_eq!(in_flight(&calls), 0);

        let heard = waiter(&calls);
        heard
            .recv_timeout(RELEASED)
            .expect("the waiter waited on a call issued after close");
        drop(guard);
        assert_eq!(in_flight(&calls), 0);
    }

    #[test]
    fn a_second_wait_after_the_calls_finish_returns_at_once() {
        let calls = Arc::new(Calls::default());
        drop(calls.register());
        calls.close();
        calls.wait_idle();
        waiter(&calls)
            .recv_timeout(RELEASED)
            .expect("a second wait blocked");
    }
}
