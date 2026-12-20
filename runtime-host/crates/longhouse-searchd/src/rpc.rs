//! LHR2 RPC dispatcher, strict parameter validation, writer lane, and reader pool.

use crate::dense::ResidentDenseIndex;
use crate::store::{SearchStore, StoreError};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use longhouse_core::catalog_rpc::{
    monotonic_ns_now, CatalogRpcErrorBody, CatalogRpcRequest, CatalogRpcResponse, PROTOCOL_VERSION,
};
use longhouse_search_core::episodes::{
    decode_f32_le, validate_unit_vector, VectorValidity, ACTIVE_EMBEDDING_DIMS,
    ACTIVE_EMBEDDING_MODEL,
};
use longhouse_search_core::visibility::SessionScopeFilter;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use uuid::Uuid;

type WriterJob = Box<dyn FnOnce(&mut SearchStore) + Send + 'static>;

pub struct SearchDaemonState {
    pub writer_tx: mpsc::Sender<WriterJob>,
    pub readers: Vec<Arc<Mutex<SearchStore>>>,
    pub worklog_reader: Arc<Mutex<SearchStore>>,
    pub dense: Arc<ResidentDenseIndex>,
    pub store_id: String,
    pub schema_generation: String,
    pub e2e_reset_enabled: bool,
    reader_rr: std::sync::atomic::AtomicUsize,
}

/// One anchor-hydration request executed inside [`SearchDaemonState::recall_context_batch`].
#[derive(Debug, Clone)]
pub struct RecallContextBatchItem {
    pub owner_id: String,
    pub session_id: String,
    pub generation_id: String,
    pub search_event_id: Option<i64>,
    pub start_order_time_us: Option<i64>,
    pub before_turns: usize,
    pub after_turns: usize,
    pub max_content_bytes: usize,
    pub preview_query: Option<String>,
}

impl SearchDaemonState {
    pub fn new(
        writer_tx: mpsc::Sender<WriterJob>,
        readers: Vec<SearchStore>,
        worklog_reader: SearchStore,
        dense: Arc<ResidentDenseIndex>,
        store_id: String,
        schema_generation: String,
        e2e_reset_enabled: bool,
    ) -> Self {
        Self {
            writer_tx,
            readers: readers
                .into_iter()
                .map(|s| Arc::new(Mutex::new(s)))
                .collect(),
            worklog_reader: Arc::new(Mutex::new(worklog_reader)),
            dense,
            store_id,
            schema_generation,
            e2e_reset_enabled,
            reader_rr: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    async fn run_write<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut SearchStore) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: WriterJob = Box::new(move |store| {
            let _ = tx.send(f(store));
        });
        self.writer_tx
            .send(job)
            .await
            .map_err(|_| StoreError::InvalidRequest("writer lane closed".into()))?;
        rx.await
            .map_err(|_| StoreError::InvalidRequest("writer lane dropped".into()))?
    }

    async fn run_read<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut SearchStore) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let idx = self
            .reader_rr
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % self.readers.len();
        let reader = Arc::clone(&self.readers[idx]);
        tokio::task::spawn_blocking(move || {
            let mut guard = reader.blocking_lock();
            f(&mut guard)
        })
        .await
        .map_err(|e| StoreError::InvalidRequest(format!("reader task failed: {e}")))?
    }

    async fn run_worklog<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut SearchStore) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let reader = Arc::clone(&self.worklog_reader);
        tokio::task::spawn_blocking(move || {
            let mut guard = reader.blocking_lock();
            f(&mut guard)
        })
        .await
        .map_err(|e| StoreError::InvalidRequest(format!("worklog task failed: {e}")))?
    }

    /// Ensure the resident dense index is loaded, lazily rebuilding it from SQLite
    /// on a reader connection if it was previously evicted for idle memory reclamation.
    pub async fn ensure_dense_loaded(&self) -> Result<(), RpcDispatchError> {
        if self.dense.ready() {
            return Ok(());
        }
        let dense = Arc::clone(&self.dense);
        self.run_read(move |store| {
            if !dense.ready() {
                dense.refresh_from_db(&store.conn).map_err(|e| {
                    StoreError::InvalidRequest(format!("dense index reload failed: {e}"))
                })?;
            }
            Ok(())
        })
        .await
        .map_err(RpcDispatchError::from)
    }

    /// Evict the resident dense index if it has not been accessed for at least `idle_ttl`.
    /// Returns reclaimed resident bytes (`0` if still active or already unloaded).
    pub fn evict_idle_dense_indexes(&self, idle_ttl: Duration) -> usize {
        if !self.dense.ready() {
            return 0;
        }
        let is_idle = match self.dense.last_accessed() {
            Some(ts) => ts.elapsed() >= idle_ttl,
            None => true,
        };
        if is_idle {
            self.dense.evict()
        } else {
            0
        }
    }

    /// Unconditionally evict the resident dense index, returning reclaimed bytes.
    pub fn evict_all_dense_indexes(&self) -> usize {
        self.dense.evict()
    }

    /// Trim SQLite page-cache memory across writer, reader pool, and worklog connections.
    pub async fn shrink_memory(&self) {
        let _ = self
            .run_write(|store| {
                store.shrink_memory();
                Ok(())
            })
            .await;
        for reader in &self.readers {
            let reader = Arc::clone(reader);
            let _ = tokio::task::spawn_blocking(move || {
                let mut guard = reader.blocking_lock();
                guard.shrink_memory();
            })
            .await;
        }
        let _ = self
            .run_worklog(|store| {
                store.shrink_memory();
                Ok(())
            })
            .await;
    }

    /// Direct in-process dense vector search operating on `&[f32]` with zero base64
    /// encoding/decoding or RPC request serialization overhead.
    ///
    /// Lazily reloads the resident dense index from SQLite if it was evicted while idle.
    /// Returns the exact JSON payload shape of `search.embedding.query.v2`.
    pub async fn dense_search_direct(
        &self,
        model: &str,
        dims: usize,
        query_vec: &[f32],
        filter: &SessionScopeFilter<'_>,
        limit: usize,
    ) -> Result<Value, RpcDispatchError> {
        if model != self.dense.model || dims != self.dense.dims {
            return Err(RpcDispatchError::code(
                "embedding_space_mismatch",
                "the requested embedding model or dimensions do not match the resident index",
            ));
        }
        if query_vec.len() != dims {
            return Err(RpcDispatchError::invalid("query_embedding dims mismatch"));
        }
        if !query_vec.iter().all(|x| x.is_finite()) {
            return Err(RpcDispatchError::invalid("query_embedding must be finite"));
        }
        let norm: f64 = query_vec
            .iter()
            .map(|&x| (x as f64) * (x as f64))
            .sum::<f64>()
            .sqrt();
        if norm <= 1e-6 {
            return Err(RpcDispatchError::invalid("query vector must be nonzero"));
        }
        let inv = (1.0 / norm) as f32;
        let query: Vec<f32> = query_vec.iter().map(|&x| x * inv).collect();

        if !self.dense.ready() {
            self.ensure_dense_loaded().await?;
        }

        let hits = self.dense.search(&query, filter, limit).map_err(|code| {
            if code == "embedding_coverage_incomplete" {
                RpcDispatchError::with_details(
                    code,
                    "the active embedding corpus is incomplete",
                    serde_json::to_value(self.dense.coverage()).unwrap_or(json!({})),
                )
            } else {
                RpcDispatchError::code(code, "the resident vector index is not loaded")
            }
        })?;
        let results: Vec<Value> = hits
            .into_iter()
            .map(|h| {
                json!({
                    "session_id": h.session_id,
                    "episode_ordinal": h.episode_ordinal,
                    "score": h.score,
                    "event_index_start": h.event_index_start,
                    "event_index_end": h.event_index_end,
                    "generation_id": h.generation_id,
                    "start_order_time_us": if h.start_order_time_us < 0 { Value::Null } else { Value::from(h.start_order_time_us) },
                    "device_id": h.device_id,
                    "project": h.project,
                    "provider": h.provider,
                    "started_at": h.started_at,
                })
            })
            .collect();
        Ok(json!({
            "results": results,
            "coverage": self.dense.coverage(),
            "store_id": self.store_id,
            "schema_generation": self.schema_generation,
        }))
    }

    /// Hydrate a batch of recall context anchors inside a single SQLite reader blocking
    /// task, sharing one reader connection and prepared-statement cache across all hits.
    pub async fn recall_context_batch(
        &self,
        items: Vec<RecallContextBatchItem>,
        deadline_ns: u64,
    ) -> Vec<Result<Value, RpcDispatchError>> {
        if items.is_empty() {
            return Vec::new();
        }
        let count = items.len();
        let batch_res = self
            .run_read(move |store| {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if item.search_event_id.is_some() == item.start_order_time_us.is_some() {
                        out.push(Err(RpcDispatchError::invalid(
                            "exactly one of search_event_id or start_order_time_us is required",
                        )));
                        continue;
                    }
                    let res = store
                        .recall_context(
                            &item.owner_id,
                            &item.session_id,
                            &item.generation_id,
                            item.search_event_id,
                            item.start_order_time_us,
                            item.before_turns,
                            item.after_turns,
                            item.max_content_bytes,
                            item.preview_query.as_deref(),
                            deadline_ns,
                        )
                        .map_err(RpcDispatchError::from);
                    out.push(res);
                }
                Ok(out)
            })
            .await;

        match batch_res {
            Ok(results) => results,
            Err(err) => {
                let rpc_err = RpcDispatchError::from(err);
                (0..count)
                    .map(|_| {
                        Err(RpcDispatchError {
                            code: rpc_err.code.clone(),
                            message: rpc_err.message.clone(),
                            retryable: rpc_err.retryable,
                            details: rpc_err.details.clone(),
                        })
                    })
                    .collect()
            }
        }
    }

    pub async fn dispatch(&self, req: CatalogRpcRequest) -> CatalogRpcResponse {
        let deadline_ns: u64 = match req.deadline_mono_ns.parse() {
            Ok(v) => v,
            Err(_) => {
                return err_resp(
                    &req.id,
                    "invalid_request",
                    "invalid deadline_mono_ns",
                    false,
                    json!({}),
                );
            }
        };
        if monotonic_ns_now() > deadline_ns {
            return err_resp(
                &req.id,
                "deadline_exceeded",
                "request deadline exceeded",
                true,
                json!({}),
            );
        }

        let res = self
            .dispatch_inner(&req.method, req.params, deadline_ns)
            .await;
        match res {
            Ok(val) => CatalogRpcResponse {
                v: PROTOCOL_VERSION,
                id: req.id,
                result: Some(val),
                error: None,
            },
            Err(err) => err.into_response(&req.id),
        }
    }

    async fn dispatch_inner(
        &self,
        method: &str,
        params: Value,
        deadline_ns: u64,
    ) -> Result<Value, RpcDispatchError> {
        if method.starts_with("search.embedding.") && !self.dense.enabled() {
            return Err(RpcDispatchError::code(
                "semantic_search_disabled",
                "Embeddings are disabled for this search index.",
            ));
        }
        match method {
            "search.ping.v2" => {
                let mut ping = self.run_read(|s| s.ping()).await?;
                let cov = serde_json::to_value(self.dense.coverage()).unwrap_or(json!({}));
                if let Some(obj) = ping.as_object_mut() {
                    obj.insert("pid".into(), Value::from(std::process::id()));
                    obj.insert("embedding_coverage".into(), cov);
                    obj.insert("dense_index_ready".into(), Value::Bool(self.dense.ready()));
                }
                Ok(ping)
            }
            "search.coverage.v2" => {
                let owner_id = req_str(&params, "owner_id")?.to_string();
                Ok(self.run_read(move |s| s.search_coverage(&owner_id)).await?)
            }
            "search.index.object.v2" => {
                validate_index_object(&params)?;
                Ok(self.run_write(move |s| s.index_object(&params)).await?)
            }
            "search.index.objects.v2" => {
                let objs = params
                    .get("objects")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcDispatchError::invalid("objects must be a list"))?
                    .clone();
                if objs.is_empty() || objs.len() > 256 {
                    return Err(RpcDispatchError::invalid("objects batch size out of range"));
                }
                for o in &objs {
                    validate_index_object(o)?;
                }
                Ok(self.run_write(move |s| s.index_objects(&objs)).await?)
            }
            "search.index.objects.reuse.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let generation_id = req_uuid(&params, "generation_id")?;
                let desired_revision = req_revision(&params, "desired_revision")?;
                let object_ids: Vec<String> = params
                    .get("object_ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcDispatchError::invalid("object_ids must be a list"))?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| RpcDispatchError::invalid("object_id must be string"))
                    })
                    .collect::<Result<_, _>>()?;
                let after_object_id = opt_str(&params, "after_object_id").map(str::to_string);
                let through_end = params
                    .get("through_end")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                Ok(self
                    .run_write(move |s| {
                        s.reuse_indexed_objects(
                            &session_id,
                            &generation_id,
                            desired_revision,
                            &object_ids,
                            after_object_id.as_deref(),
                            through_end,
                        )
                    })
                    .await?)
            }
            "search.index.publish.v2" => {
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.publish_generation(&params)?;
                        if out.get("device_identity_changed").and_then(Value::as_bool) == Some(true)
                        {
                            if let Some(sid) = params.get("session_id").and_then(Value::as_str) {
                                let _ = dense.refresh_session_from_db(&s.conn, sid);
                            }
                        }
                        Ok(out)
                    })
                    .await?)
            }
            "search.embedding.write.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let owner_id = req_str(&params, "owner_id")?.to_string();
                let generation_id = req_uuid(&params, "generation_id")?;
                let revision = req_revision(&params, "revision")?;
                let model = req_str(&params, "model")?.to_string();
                let dims = params
                    .get("dims")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcDispatchError::invalid("dims invalid"))?
                    as usize;
                if model != ACTIVE_EMBEDDING_MODEL || dims != ACTIVE_EMBEDDING_DIMS {
                    return Err(RpcDispatchError::code(
                        "embedding_space_mismatch",
                        "embedding space mismatch",
                    ));
                }
                let complete = params
                    .get("complete")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcDispatchError::invalid("complete must be bool"))?;
                let desired_ordinals: Option<Vec<i64>> =
                    match params.get("desired_episode_ordinals") {
                        Some(Value::Null) | None => None,
                        Some(Value::Array(arr)) => Some(
                            arr.iter()
                                .map(|v| {
                                    v.as_i64()
                                        .ok_or_else(|| RpcDispatchError::invalid("ordinal invalid"))
                                })
                                .collect::<Result<_, _>>()?,
                        ),
                        _ => {
                            return Err(RpcDispatchError::invalid(
                                "desired_episode_ordinals invalid",
                            ))
                        }
                    };
                if complete != desired_ordinals.is_some() {
                    return Err(RpcDispatchError::invalid(
                        "complete requires desired_episode_ordinals",
                    ));
                }
                let raw_eps = params
                    .get("episodes")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcDispatchError::invalid("episodes must be a list"))?;
                let mut parsed_eps = Vec::with_capacity(raw_eps.len());
                for ep in raw_eps {
                    let ord = ep
                        .get("episode_ordinal")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| RpcDispatchError::invalid("episode_ordinal invalid"))?;
                    let ev_s = ep
                        .get("event_index_start")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| RpcDispatchError::invalid("event_index_start invalid"))?;
                    let ev_e = ep
                        .get("event_index_end")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| RpcDispatchError::invalid("event_index_end invalid"))?;
                    let start_us = ep
                        .get("start_order_time_us")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| RpcDispatchError::invalid("start_order_time_us invalid"))?;
                    let hash = req_str(ep, "content_hash")?.to_string();
                    let b64 = req_str(ep, "embedding")?;
                    let bytes = B64
                        .decode(b64)
                        .map_err(|_| RpcDispatchError::invalid("embedding must be base64"))?;
                    let vec = decode_f32_le(&bytes, dims)
                        .ok_or_else(|| RpcDispatchError::invalid("embedding dims mismatch"))?;
                    match validate_unit_vector(&vec) {
                        VectorValidity::Valid => {}
                        VectorValidity::NonFinite => {
                            return Err(RpcDispatchError::invalid("embedding must be finite"))
                        }
                        VectorValidity::Unnormalized => {
                            return Err(RpcDispatchError::invalid(
                                "embedding must be L2-normalized",
                            ))
                        }
                    }
                    parsed_eps.push((ord, ev_s, ev_e, start_us, hash, bytes));
                }
                let raw_reused = params
                    .get("reused_episodes")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcDispatchError::invalid("reused_episodes must be a list"))?;
                let mut parsed_reused = Vec::with_capacity(raw_reused.len());
                for ep in raw_reused {
                    let ord = ep
                        .get("episode_ordinal")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            RpcDispatchError::invalid("reused episode_ordinal invalid")
                        })?;
                    let ev_s = ep
                        .get("event_index_start")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            RpcDispatchError::invalid("reused event_index_start invalid")
                        })?;
                    let ev_e = ep
                        .get("event_index_end")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            RpcDispatchError::invalid("reused event_index_end invalid")
                        })?;
                    let start_us = ep
                        .get("start_order_time_us")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            RpcDispatchError::invalid("reused start_order_time_us invalid")
                        })?;
                    let hash = req_str(ep, "content_hash")?.to_string();
                    parsed_reused.push((ord, ev_s, ev_e, start_us, hash));
                }
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.write_episode_embeddings(
                            &session_id,
                            &owner_id,
                            &generation_id,
                            revision,
                            &model,
                            dims,
                            complete,
                            desired_ordinals.as_deref(),
                            &parsed_eps,
                            &parsed_reused,
                        )?;
                        if complete {
                            let _ = dense.refresh_session_from_db(&s.conn, &session_id);
                        }
                        Ok(out)
                    })
                    .await?)
            }
            "search.embedding.hashes.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let model = req_str(&params, "model")?.to_string();
                let dims = params
                    .get("dims")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcDispatchError::invalid("dims invalid"))?;
                if model != ACTIVE_EMBEDDING_MODEL || dims as usize != ACTIVE_EMBEDDING_DIMS {
                    return Err(RpcDispatchError::code(
                        "embedding_space_mismatch",
                        "embedding space mismatch",
                    ));
                }
                Ok(self
                    .run_read(move |s| s.read_episode_embedding_hashes(&session_id, &model, dims))
                    .await?)
            }
            "search.embedding.source.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let exp_gen = opt_str(&params, "expected_generation_id").map(str::to_string);
                let exp_rev = params.get("expected_revision").and_then(|v| {
                    if v.is_null() {
                        None
                    } else {
                        v.as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                            .or_else(|| v.as_i64())
                    }
                });
                let after = match params.get("after") {
                    Some(Value::Null) | None => None,
                    Some(Value::Array(a)) if a.len() == 8 => Some((
                        a[0].as_i64()
                            .ok_or_else(|| RpcDispatchError::invalid("after[0] invalid"))?,
                        a[1].as_str()
                            .ok_or_else(|| RpcDispatchError::invalid("after[1] invalid"))?
                            .to_string(),
                        a[2].as_str()
                            .ok_or_else(|| RpcDispatchError::invalid("after[2] invalid"))?
                            .to_string(),
                        a[3].as_str()
                            .ok_or_else(|| RpcDispatchError::invalid("after[3] invalid"))?
                            .to_string(),
                        a[4].as_str()
                            .ok_or_else(|| RpcDispatchError::invalid("after[4] invalid"))?
                            .to_string(),
                        a[5].as_i64()
                            .ok_or_else(|| RpcDispatchError::invalid("after[5] invalid"))?,
                        a[6].as_i64()
                            .ok_or_else(|| RpcDispatchError::invalid("after[6] invalid"))?,
                        a[7].as_i64()
                            .ok_or_else(|| RpcDispatchError::invalid("after[7] invalid"))?,
                    )),
                    _ => {
                        return Err(RpcDispatchError::invalid(
                            "embedding source cursor is invalid",
                        ))
                    }
                };
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcDispatchError::invalid("limit invalid"))?
                    as usize;
                Ok(self
                    .run_read(move |s| {
                        s.read_embedding_source(
                            &session_id,
                            exp_gen.as_deref(),
                            exp_rev,
                            after.as_ref(),
                            limit,
                            deadline_ns,
                        )
                    })
                    .await?)
            }
            "search.embedding.query.v2" => {
                let model = req_str(&params, "model")?;
                let dims = params
                    .get("dims")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcDispatchError::invalid("dims invalid"))?
                    as usize;
                let owner_id = req_str(&params, "owner_id")?;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcDispatchError::invalid("limit invalid"))?
                    as usize;
                let b64 = req_str(&params, "query_embedding")?;
                let bytes = B64
                    .decode(b64)
                    .map_err(|_| RpcDispatchError::invalid("query_embedding must be base64"))?;
                let query = decode_f32_le(&bytes, dims)
                    .ok_or_else(|| RpcDispatchError::invalid("query_embedding dims mismatch"))?;
                let exclude_envs: Option<Vec<String>> = params
                    .get("exclude_environments")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    });
                let filter = SessionScopeFilter {
                    owner_id,
                    device_id: opt_str(&params, "device_id"),
                    project: opt_str(&params, "project"),
                    provider: opt_str(&params, "provider"),
                    environment: opt_str(&params, "environment"),
                    exclude_environments: exclude_envs.as_deref(),
                    since_iso: opt_str(&params, "since_iso"),
                    include_origin_hidden: params
                        .get("include_origin_hidden")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    include_test: params
                        .get("include_test")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                self.dense_search_direct(model, dims, &query, &filter, limit)
                    .await
            }
            "search.query.v2" => {
                let owner_id = req_str(&params, "owner_id")?.to_string();
                let device_id = opt_str(&params, "device_id").map(str::to_string);
                let query = req_str(&params, "query")?.to_string();
                let project = opt_str(&params, "project").map(str::to_string);
                let provider = opt_str(&params, "provider").map(str::to_string);
                let environment = opt_str(&params, "environment").map(str::to_string);
                let window_start_us = params.get("window_start_us").and_then(Value::as_i64);
                let window_end_us = params.get("window_end_us").and_then(Value::as_i64);
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcDispatchError::invalid("limit invalid"))?
                    as usize;
                let include_snippets = params
                    .get("include_snippets")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let include_origin_hidden = params
                    .get("include_origin_hidden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let include_test = params
                    .get("include_test")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(self
                    .run_read(move |s| {
                        s.search(
                            &owner_id,
                            device_id.as_deref(),
                            &query,
                            project.as_deref(),
                            provider.as_deref(),
                            environment.as_deref(),
                            window_start_us,
                            window_end_us,
                            limit,
                            include_snippets,
                            include_origin_hidden,
                            include_test,
                            deadline_ns,
                        )
                    })
                    .await?)
            }
            "search.context.v2" => {
                let owner_id = req_str(&params, "owner_id")?.to_string();
                let session_id = req_uuid(&params, "session_id")?;
                let generation_id = req_uuid(&params, "generation_id")?;
                let search_event_id = params.get("search_event_id").and_then(Value::as_i64);
                let start_order_time_us = params.get("start_order_time_us").and_then(Value::as_i64);
                if search_event_id.is_some() == start_order_time_us.is_some() {
                    return Err(RpcDispatchError::invalid(
                        "exactly one of search_event_id or start_order_time_us is required",
                    ));
                }
                let before_turns = params
                    .get("before_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let after_turns = params
                    .get("after_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let preview_query = params
                    .get("preview_query")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let max_content_bytes = params
                    .get("max_content_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(2000) as usize;
                Ok(self
                    .run_read(move |s| {
                        s.recall_context(
                            &owner_id,
                            &session_id,
                            &generation_id,
                            search_event_id,
                            start_order_time_us,
                            before_turns,
                            after_turns,
                            max_content_bytes,
                            preview_query.as_deref(),
                            deadline_ns,
                        )
                    })
                    .await?)
            }
            "worklog.day.v2" => {
                let owner_id = req_str(&params, "owner_id")?.to_string();
                let window_start_us = params
                    .get("window_start_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcDispatchError::invalid("window_start_us invalid"))?;
                let window_end_us = params
                    .get("window_end_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcDispatchError::invalid("window_end_us invalid"))?;
                let include_test = params
                    .get("include_test")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let section = req_str(&params, "section")?.to_string();
                let snapshot_id = opt_str(&params, "snapshot_id").map(str::to_string);
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                Ok(self
                    .run_worklog(move |s| {
                        s.worklog_day(
                            &owner_id,
                            window_start_us,
                            window_end_us,
                            include_test,
                            &section,
                            snapshot_id.as_deref(),
                            offset,
                            limit,
                            deadline_ns,
                        )
                    })
                    .await?)
            }
            "worklog.snapshot.release.v2" => {
                let snapshot_id = req_uuid(&params, "snapshot_id")?;
                let owner_id = req_str(&params, "owner_id")?.to_string();
                Ok(self
                    .run_worklog(move |s| Ok(s.release_worklog_snapshot(&snapshot_id, &owner_id)))
                    .await?)
            }
            "search.session.reclassify_origin.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let origin_kind = req_str(&params, "origin_kind")?.to_string();
                if !matches!(origin_kind.as_str(), "hatch_automation" | "test_or_canary") {
                    return Err(RpcDispatchError::invalid("origin_kind invalid"));
                }
                let observed_at = opt_str(&params, "observed_at").map(str::to_string);
                let seq = params
                    .get("source_commit_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.reclassify_session_origin(
                            &session_id,
                            &origin_kind,
                            observed_at.as_deref(),
                            seq,
                        )?;
                        let _ = dense.refresh_session_from_db(&s.conn, &session_id);
                        Ok(out)
                    })
                    .await?)
            }
            "search.session.reconcile_visibility.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let sys_hidden = params
                    .get("system_hidden")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcDispatchError::invalid("system_hidden invalid"))?;
                let test_vis = params
                    .get("test_scope_visible")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let user_hidden = params
                    .get("user_hidden_from_timeline")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        RpcDispatchError::invalid("user_hidden_from_timeline invalid")
                    })?;
                let seq = params
                    .get("source_commit_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.reconcile_session_visibility(
                            &session_id,
                            sys_hidden,
                            test_vis,
                            user_hidden,
                            seq,
                        )?;
                        let _ = dense.refresh_session_from_db(&s.conn, &session_id);
                        Ok(out)
                    })
                    .await?)
            }
            "search.session.delete.v2" => {
                let session_id = req_uuid(&params, "session_id")?;
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.delete_session(&session_id)?;
                        if out.get("changed").and_then(Value::as_bool) == Some(true) {
                            let _ = dense.refresh_session_from_db(&s.conn, &session_id);
                        }
                        Ok(out)
                    })
                    .await?)
            }
            "test.user_data.reset.v2" if self.e2e_reset_enabled => {
                let dense = Arc::clone(&self.dense);
                Ok(self
                    .run_write(move |s| {
                        let out = s.reset_e2e_user_data()?;
                        let _ = dense.refresh_from_db(&s.conn);
                        Ok(out)
                    })
                    .await?)
            }
            _ => Err(RpcDispatchError::code(
                "unknown_method",
                "searchd method is unknown",
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RpcDispatchError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub details: Value,
}

impl RpcDispatchError {
    fn invalid(msg: impl Into<String>) -> Self {
        Self {
            code: "invalid_request".into(),
            message: msg.into(),
            retryable: false,
            details: json!({}),
        }
    }

    fn code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: msg.into(),
            retryable: false,
            details: json!({}),
        }
    }

    fn with_details(code: impl Into<String>, msg: impl Into<String>, details: Value) -> Self {
        Self {
            code: code.into(),
            message: msg.into(),
            retryable: false,
            details,
        }
    }

    fn into_response(self, id: &str) -> CatalogRpcResponse {
        err_resp(id, &self.code, &self.message, self.retryable, self.details)
    }
}

impl From<StoreError> for RpcDispatchError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::InvalidRequest(m) => Self::invalid(m),
            StoreError::DeadlineExceeded => Self {
                code: "deadline_exceeded".into(),
                message: "search read deadline exceeded".into(),
                retryable: true,
                details: json!({}),
            },
            StoreError::RecordTooLarge(m) => Self::code("record_too_large", m),
            StoreError::WorklogSnapshot { code, message } => Self {
                code: code.into(),
                message,
                retryable: matches!(code, "snapshot_capacity" | "stale_snapshot"),
                details: json!({}),
            },
            StoreError::Sqlite(e) => Self {
                code: "internal".into(),
                message: format!("sqlite error: {e}"),
                retryable: false,
                details: json!({}),
            },
        }
    }
}

fn err_resp(
    id: &str,
    code: &str,
    message: &str,
    retryable: bool,
    details: Value,
) -> CatalogRpcResponse {
    CatalogRpcResponse {
        v: PROTOCOL_VERSION,
        id: id.to_string(),
        result: None,
        error: Some(CatalogRpcErrorBody {
            code: code.to_string(),
            message: message.to_string(),
            retryable,
            retry_after_ms: None,
            details,
        }),
    }
}

fn req_str<'a>(val: &'a Value, key: &str) -> Result<&'a str, RpcDispatchError> {
    val.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcDispatchError::invalid(format!("{key} must be a non-empty string")))
}

fn opt_str<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn req_uuid(val: &Value, key: &str) -> Result<String, RpcDispatchError> {
    let raw = req_str(val, key)?;
    Uuid::parse_str(raw)
        .map(|u| u.to_string())
        .map_err(|_| RpcDispatchError::invalid(format!("{key} must be a valid UUID")))
}

fn req_revision(val: &Value, key: &str) -> Result<i64, RpcDispatchError> {
    match val.get(key) {
        Some(Value::String(s)) => s.parse::<i64>().ok().filter(|&v| v >= 0).ok_or_else(|| {
            RpcDispatchError::invalid(format!("{key} must be a decimal i63 string"))
        }),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|&v| v >= 0)
            .ok_or_else(|| RpcDispatchError::invalid(format!("{key} invalid"))),
        _ => Err(RpcDispatchError::invalid(format!(
            "{key} must be a decimal i63 string"
        ))),
    }
}

fn validate_index_object(val: &Value) -> Result<(), RpcDispatchError> {
    let _ = req_uuid(val, "session_id")?;
    let _ = req_uuid(val, "generation_id")?;
    let obj_id = req_str(val, "object_id")?;
    if obj_id.len() != 64
        || !obj_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(RpcDispatchError::invalid(
            "object_id must be a lowercase SHA-256 hash",
        ));
    }
    let _ = req_revision(val, "desired_revision")?;
    let _ = req_str(val, "provider")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{open_reader_database, open_writer_database};

    #[tokio::test]
    async fn disabled_index_rejects_embedding_requests_before_accessing_storage() {
        let (tx, _rx) = mpsc::channel::<WriterJob>(1);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let state = SearchDaemonState::new(
            tx,
            vec![],
            SearchStore::new(db, Default::default()),
            Arc::new(ResidentDenseIndex::disabled()),
            "store".into(),
            "gen".into(),
            false,
        );
        for method in ["write", "hashes", "source", "query"] {
            let err = state
                .dispatch_inner(&format!("search.embedding.{method}.v2"), json!({}), u64::MAX)
                .await
                .unwrap_err();
            assert_eq!(err.code, "semantic_search_disabled");
        }
    }

    #[tokio::test]
    async fn dense_search_direct_lazily_reloads_after_eviction_and_shrink_memory_succeeds() {
        let dir = std::env::temp_dir().join(format!("searchd-rpc-lazy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("search.db");
        let objects_root = dir.join("objects");
        std::fs::create_dir_all(&objects_root).unwrap();

        let writer_conn = open_writer_database(&db_path).unwrap();
        let sid = "00000000-0000-4000-8000-0000000000aa";
        writer_conn
            .execute(
                "INSERT INTO sessions (session_id, generation_id, owner_id, desired_revision,
                     indexed_through, object_count, object_set_hash, event_count, user_messages,
                     assistant_messages, tool_calls, is_sidechain, provider, environment,
                     started_at, published_at)
                 VALUES (?1, 'gen', '1', 1, 1, 1, 'h', 10, 1, 1, 0, 0, 'codex', 'dev',
                     '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')",
                [sid],
            )
            .unwrap();
        let blob: Vec<u8> = [1.0f32, 0.0f32]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        writer_conn
            .execute(
                "INSERT INTO episode_embeddings (session_id, owner_id, generation_id, revision,
                     episode_ordinal, event_index_start, event_index_end, start_order_time_us,
                     model, dims, content_hash, embedding, updated_at)
                 VALUES (?1, '1', 'gen', 1, 0, 0, 1, 100, 'test-model', 2, 'hash-0', ?2, 'now')",
                rusqlite::params![sid, blob],
            )
            .unwrap();
        writer_conn
            .execute(
                "INSERT INTO embedding_publications (session_id, model, dims, generation_id,
                     revision, expected_episode_count, completed_at)
                 VALUES (?1, 'test-model', 2, 'gen', 1, 1, 'now')",
                [sid],
            )
            .unwrap();

        let dense = Arc::new(ResidentDenseIndex::new("test-model", 2));
        dense.refresh_from_db(&writer_conn).unwrap();
        assert!(dense.ready());

        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterJob>(16);
        let mut writer_store = SearchStore::new(writer_conn, objects_root.clone());
        let writer_handle = std::thread::spawn(move || {
            while let Some(job) = writer_rx.blocking_recv() {
                job(&mut writer_store);
            }
        });

        let reader = SearchStore::new(open_reader_database(&db_path).unwrap(), objects_root.clone());
        let worklog = SearchStore::new(open_reader_database(&db_path).unwrap(), objects_root);
        let state = SearchDaemonState::new(
            writer_tx,
            vec![reader],
            worklog,
            Arc::clone(&dense),
            "store-1".into(),
            "gen-1".into(),
            false,
        );

        let filter = SessionScopeFilter {
            owner_id: "1",
            ..Default::default()
        };
        let before = state
            .dense_search_direct("test-model", 2, &[1.0, 0.0], &filter, 5)
            .await
            .unwrap();
        assert_eq!(before["results"].as_array().unwrap().len(), 1);

        // Evict resident dense index and trim SQLite memory.
        let reclaimed = state.evict_all_dense_indexes();
        assert!(reclaimed > 0);
        assert!(!dense.ready());
        state.shrink_memory().await;

        // Next dense_search_direct must lazily reload from SQLite and return identical results.
        let after = state
            .dense_search_direct("test-model", 2, &[1.0, 0.0], &filter, 5)
            .await
            .unwrap();
        assert!(dense.ready());
        assert_eq!(after["results"], before["results"]);

        drop(state);
        let _ = writer_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
