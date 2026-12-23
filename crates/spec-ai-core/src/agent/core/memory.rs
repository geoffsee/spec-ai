use super::*;

const LAZY_BACKFILL_LIMIT: usize = 200;
const LAZY_BACKFILL_BATCH_SIZE: usize = 64;

impl AgentCore {
    #[cfg(test)]
    pub(super) async fn recall_memories(&self, query: &str) -> Result<RecallResult> {
        self.recall_memories_with_embedding(
            query,
            None,
            self.profile.memory_k,
            self.profile.graph_depth,
            false,
        )
        .await
    }

    #[spec_ai_otel::dataflow_span(
        name = "agent.memory.recall",
        kind = "internal",
        flow = "boundary",
        parent = "agent.turn",
        edges = ["boundary:agent.prompt.build"],
        reads = [
            "messages",
            "memory_vectors",
            "context_compactions",
            "graph_nodes",
            "graph_edges",
            "worktree_index",
            "git_history_cache",
            "graph_salience",
            "recalled_graph_hubs",
            "conversation_history"
        ],
        writes = [
            "recalled_graph_hubs",
            "memory_vectors",
            "graph_salience",
            "worktree_index",
            "git_history_cache"
        ],
        state = "recalling",
        trigger = "turn_start"
    )]
    pub(super) async fn recall_memories_with_embedding(
        &self,
        query: &str,
        embedding: Option<&[f32]>,
        memory_k: usize,
        graph_depth: usize,
        embedding_attempted: bool,
    ) -> Result<RecallResult> {
        const RECENT_CONTEXT: i64 = 2;
        // const MIN_MESSAGES_FOR_SEMANTIC_RECALL: usize = 3;
        let mut context = Vec::new();
        let mut seen_ids = HashSet::new();

        if let (Some(c), messages) = self
            .persistence
            .active_context(&self.session_id, memory_k.max(2) as i64)?
        {
            // Summarized history must not re-enter through semantic or graph recall.
            let summary = Message {
                id: 0,
                session_id: self.session_id.clone(),
                role: MessageRole::System,
                content: format!(
                    "Context compaction summary:\n{}\nPreserved instruction provenance and goal state:\n{}",
                    c.summary,
                    c.provenance.as_deref().unwrap_or("{}")
                ),
                created_at: Utc::now(),
            };
            let mut context = vec![summary];
            context.extend(messages);
            return Ok(RecallResult {
                messages: context,
                stats: None,
            });
        }

        let recent_messages = self
            .persistence
            .list_messages(&self.session_id, RECENT_CONTEXT)?;

        // Optimization: Skip current-session semantic message recall for very new
        // sessions (first interaction only) to avoid redundant embedding calls when
        // there is no current-session history yet. When graph memory is enabled,
        // still run compact `[Repo Graph]` recall against the worktree index (and/or
        // existing `project.db` hubs) so Turn-1 receives workspace knowledge even on
        // a brand-new checkout with an empty `project.db`.
        if self.conversation_history.is_empty() && recent_messages.is_empty() {
            let mut messages = Vec::new();
            if self.profile.enable_graph && self.profile.graph_memory {
                let turn1_embedding_owned = self
                    .resolve_turn1_query_embedding(query, embedding, embedding_attempted)
                    .await;
                let query_embedding = embedding
                    .filter(|e| !e.is_empty())
                    .or(turn1_embedding_owned.as_deref());

                let mut graph_expanded = Vec::new();
                self.expand_semantic_graph_messages(
                    query,
                    query_embedding,
                    &[],
                    graph_depth,
                    &mut graph_expanded,
                )
                .await?;
                if !graph_expanded.is_empty() {
                    spec_ai_otel::instrument::record_counter(
                        "agent.memory.graph_expand",
                        graph_expanded.len() as u64,
                        &[spec_ai_otel::KeyValue::new("outcome", "expanded")],
                    );
                    messages.extend(graph_expanded);
                }
            }
            return Ok(RecallResult {
                messages,
                stats: Some(MemoryRecallStats {
                    strategy: MemoryRecallStrategy::RecentContext {
                        limit: RECENT_CONTEXT as usize,
                    },
                    matches: Vec::new(),
                }),
            });
        }

        for message in recent_messages {
            seen_ids.insert(message.id);
            context.push(message);
        }

        // If graph memory is enabled, expand context with graph-connected nodes
        if self.profile.enable_graph && self.profile.graph_memory {
            let mut graph_messages = Vec::new();

            self.expand_recent_graph_messages(
                &context,
                &mut seen_ids,
                graph_depth,
                &mut graph_messages,
            )?;

            // Add graph-expanded messages to context
            context.extend(graph_messages);
        }

        if let Some(client) = &self.embeddings_client {
            return self
                .recall_semantic_memories(
                    query,
                    (embedding, embedding_attempted),
                    memory_k,
                    graph_depth,
                    (context, seen_ids),
                    client,
                )
                .await;
        }

        // A40: embeddings-unavailable fallback rate.
        spec_ai_otel::instrument::record_counter(
            "agent.memory.recall.fallback",
            1,
            &[spec_ai_otel::KeyValue::new("outcome", "recent_context")],
        );
        // Fallback when embeddings are unavailable
        let limit = memory_k as i64;
        let mut messages = self.persistence.list_messages(&self.session_id, limit)?;
        if self.profile.enable_graph && self.profile.graph_memory {
            let mut recent_seen: HashSet<i64> = messages.iter().map(|m| m.id).collect();
            let mut recent_graph = Vec::new();
            self.expand_recent_graph_messages(
                &messages,
                &mut recent_seen,
                graph_depth,
                &mut recent_graph,
            )?;
            messages.extend(recent_graph);
            self.append_lexical_repo_graph(query, graph_depth, &mut messages)
                .await?;
        }

        let stats = if memory_k > 0 {
            Some(MemoryRecallStats {
                strategy: MemoryRecallStrategy::RecentContext { limit: memory_k },
                matches: Vec::new(),
            })
        } else {
            None
        };

        Ok(RecallResult { messages, stats })
    }

    async fn recall_semantic_memories(
        &self,
        query: &str,
        embedding_state: (Option<&[f32]>, bool),
        memory_k: usize,
        graph_depth: usize,
        context_state: (Vec<Message>, HashSet<i64>),
        client: &EmbeddingsClient,
    ) -> Result<RecallResult> {
        let (embedding, embedding_attempted) = embedding_state;
        let (mut context, mut seen_ids) = context_state;
        if memory_k == 0 || query.trim().is_empty() {
            self.append_lexical_repo_graph(query, graph_depth, &mut context)
                .await?;
            return Ok(RecallResult {
                messages: context,
                stats: None,
            });
        }

        let embed_timer = Instant::now();
        let embed_result = if let Some(embedding) = embedding {
            Ok(vec![embedding.to_vec()])
        } else if embedding_attempted {
            Ok(Vec::new())
        } else {
            client.embed_batch(&[query]).await
        };
        self.log_timing("recall_memories.embed_batch", embed_timer);
        let mut embeddings = match embed_result {
            Ok(embeddings) => embeddings,
            Err(err) => {
                warn!("Failed to embed recall query: {}", err);
                self.append_lexical_repo_graph(query, graph_depth, &mut context)
                    .await?;
                return Ok(RecallResult {
                    messages: context,
                    stats: None,
                });
            },
        };
        let Some(query_embedding) = embeddings.pop().filter(|embedding| !embedding.is_empty())
        else {
            self.append_lexical_repo_graph(query, graph_depth, &mut context)
                .await?;
            return Ok(RecallResult {
                messages: context,
                stats: Some(MemoryRecallStats {
                    strategy: MemoryRecallStrategy::Semantic {
                        requested: memory_k,
                        returned: 0,
                    },
                    matches: Vec::new(),
                }),
            });
        };
        let embedding_model = format!("{}:{}", client.provider_name(), client.model());
        self.backfill_missing_memory_vectors(client, &embedding_model)
            .await;
        let recalled = self.persistence.recall_top_k_for_model(
            &self.session_id,
            &query_embedding,
            memory_k,
            Some(&embedding_model),
        )?;

        let mut matches = Vec::new();
        let mut semantic_context = Vec::new();

        for (memory, score) in recalled {
            if let Some(message_id) = memory.message_id {
                if seen_ids.contains(&message_id) {
                    continue;
                }

                if let Some(message) = self.persistence.get_message(message_id)? {
                    seen_ids.insert(message.id);
                    matches.push(MemoryRecallMatch {
                        message_id: Some(message.id),
                        score,
                        role: message.role.clone(),
                        preview: preview_text(&message.content),
                    });
                    semantic_context.push(message);
                }
            } else {
                // Check if this is a transcription embedding
                if let Some(transcription_text) =
                    self.persistence.get_transcription_by_embedding(memory.id)?
                {
                    // Create a synthetic message for the transcription
                    let transcription_message = Message {
                        id: memory.id, // Use embedding ID as synthetic message ID
                        session_id: memory.session_id.clone(),
                        role: MessageRole::User, // Transcriptions are user input
                        content: format!("[Transcription] {}", transcription_text),
                        created_at: memory.created_at,
                    };

                    matches.push(MemoryRecallMatch {
                        message_id: None, // No actual message ID
                        score,
                        role: MessageRole::User,
                        preview: preview_text(&transcription_text),
                    });
                    semantic_context.push(transcription_message);
                }
            }
        }

        // If graph memory enabled, expand semantic matches with project-scoped
        // canonical hubs packed into a single compact `[Repo Graph]` message.
        if self.profile.enable_graph && self.profile.graph_memory {
            let mut graph_expanded = Vec::new();

            self.expand_semantic_graph_messages(
                query,
                Some(&query_embedding),
                &semantic_context,
                graph_depth,
                &mut graph_expanded,
            )
            .await?;

            // Combine semantic and graph-expanded context with weighted limits
            let total_slots = memory_k.max(1);
            let mut graph_limit =
                ((total_slots as f32) * self.profile.graph_weight).round() as usize;
            graph_limit = graph_limit.min(total_slots);
            if graph_limit == 0 && !graph_expanded.is_empty() {
                graph_limit = 1;
            }

            let mut semantic_limit = total_slots.saturating_sub(graph_limit);
            if semantic_limit == 0 && !semantic_context.is_empty() {
                semantic_limit = 1;
                graph_limit = graph_limit.saturating_sub(1);
            }

            let mut limited_semantic = semantic_context;
            if limited_semantic.len() > semantic_limit && semantic_limit > 0 {
                limited_semantic.truncate(semantic_limit);
            }

            let mut limited_graph = graph_expanded;
            if limited_graph.len() > graph_limit && graph_limit > 0 {
                limited_graph.truncate(graph_limit);
            }

            // A40: graph fanout cost.
            spec_ai_otel::instrument::record_counter(
                "agent.memory.graph_expand",
                limited_graph.len() as u64,
                &[spec_ai_otel::KeyValue::new("outcome", "expanded")],
            );
            context.extend(limited_semantic);
            context.extend(limited_graph);
        } else {
            context.extend(semantic_context);
        }

        Ok(RecallResult {
            messages: context,
            stats: Some(MemoryRecallStats {
                strategy: MemoryRecallStrategy::Semantic {
                    requested: memory_k,
                    returned: matches.len(),
                },
                matches,
            }),
        })
    }

    async fn backfill_missing_memory_vectors(
        &self,
        client: &EmbeddingsClient,
        embedding_model: &str,
    ) {
        self.backfill_missing_memory_vectors_with_limit(
            client,
            embedding_model,
            LAZY_BACKFILL_LIMIT,
        )
        .await;
    }

    async fn backfill_missing_memory_vectors_with_limit(
        &self,
        client: &EmbeddingsClient,
        embedding_model: &str,
        limit: usize,
    ) {
        if limit == 0 {
            return;
        }
        let mut missing = match self.persistence.list_messages_missing_embedding_for_model(
            &self.session_id,
            embedding_model,
            limit,
        ) {
            Ok(messages) => messages,
            Err(err) => {
                warn!(
                    session_id = %self.session_id,
                    embedding_model,
                    "Failed to list messages missing memory vectors: {}",
                    err
                );
                return;
            },
        };
        missing.retain(|m| !m.content.trim().is_empty());
        if missing.is_empty() {
            return;
        }

        let backfill_timer = Instant::now();
        let mut backfilled = 0usize;
        for chunk in missing.chunks(LAZY_BACKFILL_BATCH_SIZE) {
            let inputs: Vec<&str> = chunk.iter().map(|m| m.content.as_str()).collect();
            let embeddings = match client.embed_batch(&inputs).await {
                Ok(embeddings) => embeddings,
                Err(err) => {
                    warn!(
                        session_id = %self.session_id,
                        embedding_model,
                        batch_len = chunk.len(),
                        "Failed to batch-embed messages during lazy memory backfill: {}",
                        err
                    );
                    break;
                },
            };

            if embeddings.len() != chunk.len() {
                warn!(
                    session_id = %self.session_id,
                    embedding_model,
                    expected = chunk.len(),
                    actual = embeddings.len(),
                    "Embedding batch count mismatch during lazy memory backfill"
                );
            }

            for (message, embedding) in chunk.iter().zip(embeddings) {
                if embedding.is_empty() {
                    continue;
                }
                match self.persistence.insert_memory_vector_for_model(
                    &self.session_id,
                    Some(message.id),
                    &embedding,
                    Some(embedding_model),
                ) {
                    Ok(_) => {
                        backfilled += 1;
                    },
                    Err(err) => {
                        warn!(
                            session_id = %self.session_id,
                            message_id = message.id,
                            embedding_model,
                            "Failed to persist backfilled memory vector: {}",
                            err
                        );
                    },
                }
            }
        }

        self.log_timing("recall_memories.backfill_vectors", backfill_timer);
        if backfilled > 0 {
            debug!(
                session_id = %self.session_id,
                embedding_model,
                backfilled,
                candidates = missing.len(),
                "Lazily backfilled memory vectors for active embedding model"
            );
        }
    }

    async fn expand_semantic_graph_messages(
        &self,
        query: &str,
        query_embedding: Option<&[f32]>,
        semantic_context: &[Message],
        graph_depth: usize,
        graph_expanded: &mut Vec<Message>,
    ) -> Result<()> {
        let salience_on = self.graph_salience_enabled();

        // When opt-in online GraphSalienceHead adaptation is enabled, apply negative
        // self-supervised feedback to hubs recalled on the previous turn that were
        // never touched.
        if salience_on
            && let Ok(mut prev_recalled) = self.recalled_graph_hubs.lock()
            && !prev_recalled.is_empty()
            && let Ok(mut head) = self.graph_salience.lock()
        {
            let neg_count = prev_recalled.len() as u64;
            for (_key, feats) in prev_recalled.drain() {
                head.train(&feats, false);
            }
            spec_ai_otel::instrument::record_counter(
                "cortex.graph_salience.train",
                neg_count,
                &[spec_ai_otel::KeyValue::new("label", "neg")],
            );
        }

        let query_entities = self.extract_entities_from_text(query);
        let query_keys: HashSet<String> = query_entities
            .iter()
            .map(|e| graph_extract::canonical_entity_key(&e.entity_type, &e.name))
            .collect();
        let mentioned_paths: HashSet<String> = query_entities
            .iter()
            .filter(|e| e.entity_type == "File")
            .map(|e| {
                e.name
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_string()
            })
            .collect();

        // Stage 1 -> Stage 2 worktree pipeline when a workspace root is available.
        let (worktree_ranked, worktree_total) = if let Some(workspace_root) = self.workspace_root()
        {
            self.collect_worktree_candidates(
                &workspace_root,
                query,
                query_embedding,
                &mentioned_paths,
            )
            .await
        } else {
            (Vec::new(), 0)
        };
        let has_worktree = !worktree_ranked.is_empty();

        let mut worktree_file_keys = HashSet::with_capacity(worktree_ranked.len() * 2);
        let mut worktree_rel_paths = HashSet::with_capacity(worktree_ranked.len() * 2);
        for cand in &worktree_ranked {
            worktree_file_keys.insert(cand.canonical_key.clone());
            worktree_file_keys.insert(cand.canonical_key.to_ascii_lowercase());
            worktree_rel_paths.insert(cand.rel_path.clone());
            worktree_rel_paths.insert(cand.rel_path.to_ascii_lowercase());
        }

        // Always collect and score project.db entity + semantic-neighbor candidates so
        // semantic-neighbor Fact/Concept/Entity nodes and non-duplicate File/Symbol hubs
        // compete fairly alongside Stage-2 worktree candidates for the 6 [Repo Graph] slots.
        let mut db_candidates: HashMap<String, DbCandidateEntry> = HashMap::new();
        self.collect_project_entity_candidates(&query_keys, &mut db_candidates);
        self.collect_semantic_neighbor_candidates(
            semantic_context,
            graph_depth,
            &query_keys,
            &mut db_candidates,
        );

        let db_inputs: Vec<salience_rerank::DbCandidateInput> = db_candidates
            .into_iter()
            .map(|(key, entry)| salience_rerank::DbCandidateInput {
                key,
                node: entry.node,
                matched: entry.matched,
                from_semantic_neighbor: entry.from_semantic_neighbor,
                hop: entry.hop,
                edge_weight: entry.weight,
            })
            .collect();

        let db_scored = if db_inputs.is_empty() {
            Vec::new()
        } else {
            let head = self
                .graph_salience
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            salience_rerank::score_db_candidates(query, db_inputs, &head)
        };

        let db_file_nodes = if has_worktree {
            self.load_db_file_node_map()
        } else {
            HashMap::new()
        };

        struct MergedHubCandidate {
            score: f32,
            key: String,
            features: [f32; crate::neocortex::SALIENCE_DIM],
            line: String,
        }

        let mut primary_pool: Vec<MergedHubCandidate> =
            Vec::with_capacity(worktree_ranked.len() + 8);
        let mut backfill_pool: Vec<MergedHubCandidate> = Vec::new();

        for cand in worktree_ranked {
            let line = db_file_nodes.get(&cand.rel_path).map_or_else(
                || format_worktree_hub_line(&cand),
                |db_node| {
                    format_compact_hub_line_with_fallback_symbols(
                        db_node,
                        &self.session_id,
                        &cand.declarations,
                    )
                },
            );
            primary_pool.push(MergedHubCandidate {
                score: cand.score,
                key: cand.canonical_key,
                features: cand.features,
                line,
            });
        }

        let mut non_dup_db_total = 0usize;
        for db_cand in db_scored {
            let is_dup_worktree_file = db_cand.node.label == "File" && {
                let norm_name = db_cand
                    .node
                    .properties
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|n| n.replace('\\', "/").trim_start_matches("./").to_string());
                worktree_file_keys.contains(&db_cand.key)
                    || worktree_file_keys.contains(&db_cand.key.to_ascii_lowercase())
                    || norm_name.as_deref().is_some_and(|n| {
                        worktree_rel_paths.contains(n)
                            || worktree_rel_paths.contains(&n.to_ascii_lowercase())
                    })
            };
            if is_dup_worktree_file {
                continue;
            }
            non_dup_db_total += 1;

            if db_cand.node.label != "File"
                && !db_cand.matched
                && !db_cand.from_semantic_neighbor
                && db_cand.score < 0.55
            {
                continue;
            }

            let merged = MergedHubCandidate {
                score: db_cand.score,
                key: db_cand.key,
                features: db_cand.features,
                line: format_compact_hub_line(&db_cand.node, &self.session_id),
            };

            if has_worktree
                && !db_cand.matched
                && !db_cand.from_semantic_neighbor
                && !db_cand.has_lexical_hit
            {
                backfill_pool.push(merged);
            } else {
                primary_pool.push(merged);
            }
        }

        let candidates_total = worktree_total + non_dup_db_total;

        primary_pool.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
        backfill_pool.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));

        let mut lines = Vec::with_capacity(6);
        let mut recalled_map = self
            .recalled_graph_hubs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for item in primary_pool.into_iter().chain(backfill_pool).take(6) {
            if salience_on {
                recalled_map.insert(item.key, item.features);
            }
            lines.push(item.line);
        }
        drop(recalled_map);

        if !lines.is_empty() {
            let graph_content = format!(
                "[Repo Graph — top recalled workspace hubs]\n{}",
                lines.join("\n")
            );
            let scorer = if salience_on {
                "salience_head_online"
            } else {
                "salience_head_calibrated"
            };
            spec_ai_otel::instrument::record_counter(
                "agent.memory.repo_graph_injected",
                1,
                &[spec_ai_otel::KeyValue::new("scorer", scorer)],
            );
            spec_ai_otel::instrument::record_histogram(
                "agent.memory.repo_graph_bytes",
                graph_content.len() as f64,
                &[spec_ai_otel::KeyValue::new("scorer", scorer)],
            );
            spec_ai_otel::instrument::record_histogram(
                "agent.memory.repo_graph_hubs",
                lines.len() as f64,
                &[spec_ai_otel::KeyValue::new("scorer", scorer)],
            );
            tracing::debug!(
                target: "agent_memory",
                scorer,
                candidates_total,
                hubs_injected = lines.len(),
                bytes = graph_content.len(),
                "Injected compact [Repo Graph] context"
            );
            graph_expanded.push(Message {
                id: -1,
                session_id: self.session_id.clone(),
                role: MessageRole::System,
                content: graph_content,
                created_at: Utc::now(),
            });
        }

        Ok(())
    }

    async fn append_lexical_repo_graph(
        &self,
        query: &str,
        graph_depth: usize,
        context: &mut Vec<Message>,
    ) -> Result<()> {
        if !self.profile.enable_graph || !self.profile.graph_memory || query.trim().is_empty() {
            return Ok(());
        }
        let mut graph_expanded = Vec::new();
        self.expand_semantic_graph_messages(query, None, &[], graph_depth, &mut graph_expanded)
            .await?;
        if !graph_expanded.is_empty() {
            spec_ai_otel::instrument::record_counter(
                "agent.memory.graph_expand",
                graph_expanded.len() as u64,
                &[spec_ai_otel::KeyValue::new("outcome", "expanded")],
            );
            context.extend(graph_expanded);
        }
        Ok(())
    }

    async fn resolve_turn1_query_embedding(
        &self,
        query: &str,
        embedding: Option<&[f32]>,
        embedding_attempted: bool,
    ) -> Option<Vec<f32>> {
        if embedding.is_some_and(|e| !e.is_empty())
            || embedding_attempted
            || query.trim().is_empty()
            || self.workspace_root().is_none()
        {
            return None;
        }
        let client = self.embeddings_client.as_ref()?;
        if !worktree_index::is_local_worktree_embedding_provider(client) {
            return None;
        }
        let mut vecs = client.embed_batch(&[query]).await.ok()?;
        vecs.pop().filter(|v| !v.is_empty())
    }

    async fn collect_worktree_candidates(
        &self,
        workspace_root: &Path,
        query: &str,
        query_embedding: Option<&[f32]>,
        mentioned_paths: &HashSet<String>,
    ) -> (Vec<salience_rerank::Stage2WorktreeCandidate>, usize) {
        let local_worktree_client = self
            .embeddings_client
            .as_ref()
            .filter(|c| worktree_index::is_local_worktree_embedding_provider(c));
        let local_query_embedding = local_worktree_client.and(query_embedding);

        let shortlist = {
            let mut guard = self.worktree_index.lock().await;
            let needs_init = guard
                .as_ref()
                .is_none_or(|idx| idx.root() != workspace_root);
            if needs_init {
                *guard = Some(worktree_index::WorktreeIndex::new(workspace_root));
            }
            guard
                .as_mut()
                .expect("worktree index initialized")
                .shortlist_with_client(
                    query,
                    local_query_embedding,
                    local_worktree_client,
                    worktree_index::DEFAULT_SHORTLIST_LIMIT,
                )
                .await
        };

        if shortlist.is_empty() {
            return (Vec::new(), 0);
        }

        let candidates_total = shortlist.len();
        let git_history = salience_rerank::GitHistoryStats::load_or_cached(
            &self.git_history_cache,
            workspace_root,
        );
        let ranked = salience_rerank::rank_stage2_worktree_shortlist(
            workspace_root,
            query,
            local_query_embedding,
            local_worktree_client,
            &shortlist,
            mentioned_paths,
            git_history.as_ref(),
            &self.graph_salience,
        )
        .await;

        (ranked, candidates_total)
    }

    fn load_db_file_node_map(&self) -> HashMap<String, crate::persistence::GraphNode> {
        let mut db_file_nodes = HashMap::new();
        let Ok(file_nodes) = self.persistence.list_project_graph_nodes_by_labels(
            Some(NodeType::Entity),
            &["File"],
            Some(80),
        ) else {
            return db_file_nodes;
        };
        for node in file_nodes {
            let Some(name) = node.properties.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let norm = name.replace('\\', "/").trim_start_matches("./").to_string();
            db_file_nodes.entry(norm).or_insert(node);
        }
        db_file_nodes
    }

    fn collect_project_entity_candidates(
        &self,
        query_keys: &HashSet<String>,
        candidates: &mut HashMap<String, DbCandidateEntry>,
    ) {
        // Query `File` hubs with a dedicated budget so high-volume `Command`,
        // `ErrorCode`, `URL`, or `Symbol` entities cannot evict them inside LIMIT 80.
        if let Ok(file_nodes) = self.persistence.list_project_graph_nodes_by_labels(
            Some(NodeType::Entity),
            &["File"],
            Some(80),
        ) {
            insert_project_entity_candidates(file_nodes, query_keys, candidates);
        }

        if let Ok(symbol_nodes) = self.persistence.list_project_graph_nodes_by_labels(
            Some(NodeType::Entity),
            &["Symbol"],
            Some(40),
        ) {
            insert_project_entity_candidates(symbol_nodes, query_keys, candidates);
        }

        // Only query non-File/Symbol entity labels when the query itself explicitly
        // references one (e.g. an error code, command, or URL).
        let mut extra_labels = Vec::new();
        if query_keys.iter().any(|k| k.starts_with("errorcode:")) {
            extra_labels.push("ErrorCode");
        }
        if query_keys.iter().any(|k| k.starts_with("command:")) {
            extra_labels.push("Command");
        }
        if query_keys.iter().any(|k| k.starts_with("url:")) {
            extra_labels.push("URL");
        }
        if !extra_labels.is_empty()
            && let Ok(other_nodes) = self.persistence.list_project_graph_nodes_by_labels(
                Some(NodeType::Entity),
                &extra_labels,
                Some(40),
            )
        {
            insert_project_entity_candidates(other_nodes, query_keys, candidates);
        }
    }

    fn collect_semantic_neighbor_candidates(
        &self,
        semantic_context: &[Message],
        graph_depth: usize,
        query_keys: &HashSet<String>,
        candidates: &mut HashMap<String, DbCandidateEntry>,
    ) {
        if semantic_context.is_empty() {
            return;
        }
        let Ok(msg_nodes) = self
            .persistence
            .list_project_graph_nodes(Some(NodeType::Message), Some(100))
        else {
            return;
        };
        let msg_ids: HashSet<i64> = semantic_context.iter().map(|m| m.id).collect();
        for node in msg_nodes {
            let Some(mid) = node.properties["message_id"].as_i64() else {
                continue;
            };
            if !msg_ids.contains(&mid) {
                continue;
            }
            let Ok(neighbors) = self.persistence.traverse_project_neighbors(
                node.id,
                TraversalDirection::Both,
                graph_depth.min(2),
                24,
            ) else {
                continue;
            };
            for (neighbor, hop, weight) in neighbors {
                if !matches!(
                    neighbor.node_type,
                    NodeType::Fact | NodeType::Concept | NodeType::Entity
                ) {
                    continue;
                }
                let key = neighbor
                    .properties
                    .get("canonical_key")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("node:{}", neighbor.id));
                let matched = query_keys.contains(&key);
                let clean_weight = if weight.is_finite() { weight } else { 0.0 };
                candidates
                    .entry(key)
                    .and_modify(|existing| {
                        existing.from_semantic_neighbor = true;
                        existing.matched |= matched;
                        existing.hop = existing.hop.min(hop);
                        existing.weight = existing.weight.max(clean_weight);
                    })
                    .or_insert(DbCandidateEntry {
                        node: neighbor,
                        hop,
                        weight: clean_weight,
                        matched,
                        from_semantic_neighbor: true,
                    });
            }
        }
    }

    fn expand_recent_graph_messages(
        &self,
        context: &[Message],
        seen_ids: &mut HashSet<i64>,
        graph_depth: usize,
        graph_messages: &mut Vec<Message>,
    ) -> Result<()> {
        // For each recent message, find related nodes in the graph
        for msg in context {
            // Check if this message has a corresponding node in the graph
            let nodes = self.persistence.list_graph_nodes(
                &self.session_id,
                Some(NodeType::Message),
                Some(10),
            )?;

            for node in nodes {
                if node.properties["message_id"].as_i64() != Some(msg.id) {
                    continue;
                }
                self.collect_related_messages(node.id, graph_depth, seen_ids, graph_messages)?;
            }
        }

        Ok(())
    }

    fn collect_related_messages(
        &self,
        node_id: i64,
        graph_depth: usize,
        seen_ids: &mut HashSet<i64>,
        graph_messages: &mut Vec<Message>,
    ) -> Result<()> {
        // Traverse graph to find related nodes
        let neighbors = self.persistence.traverse_neighbors(
            &self.session_id,
            node_id,
            TraversalDirection::Both,
            graph_depth,
        )?;

        // Add messages from related nodes
        for neighbor in neighbors {
            if neighbor.node_type != NodeType::Message {
                continue;
            }
            let Some(related_msg_id) = neighbor.properties["message_id"].as_i64() else {
                continue;
            };
            if seen_ids.contains(&related_msg_id) {
                continue;
            }
            if let Some(related_msg) = self.persistence.get_message(related_msg_id)? {
                seen_ids.insert(related_msg.id);
                graph_messages.push(related_msg);
            }
        }

        Ok(())
    }

    pub(super) async fn store_message(&self, role: MessageRole, content: &str) -> Result<i64> {
        self.store_message_with_reasoning(role, content, None).await
    }

    /// Store a message in persistence with optional reasoning metadata
    pub(super) async fn store_message_with_reasoning(
        &self,
        role: MessageRole,
        content: &str,
        reasoning: Option<&str>,
    ) -> Result<i64> {
        self.store_message_with_embedding(role, content, reasoning, None)
            .await
    }

    pub(super) async fn store_message_with_embedding(
        &self,
        role: MessageRole,
        content: &str,
        reasoning: Option<&str>,
        embedding: Option<&[f32]>,
    ) -> Result<i64> {
        let message_id = self
            .persistence
            .insert_message(&self.session_id, role.clone(), content)
            .context("Failed to store message")?;

        let embedding_id = self
            .store_content_embedding(message_id, content, embedding)
            .await;

        // If auto_graph is enabled, create graph nodes and edges
        if self.profile.enable_graph && self.profile.auto_graph {
            self.build_graph_for_message_wrapper(
                message_id,
                role,
                content,
                embedding_id,
                reasoning,
            )?;
        }

        Ok(message_id)
    }

    async fn store_content_embedding(
        &self,
        message_id: i64,
        content: &str,
        embedding: Option<&[f32]>,
    ) -> Option<i64> {
        let client = self.embeddings_client.as_ref()?;
        if content.trim().is_empty() {
            return None;
        }
        let embed_timer = Instant::now();
        let embed_result = if let Some(embedding) = embedding {
            Ok(vec![embedding.to_vec()])
        } else {
            client.embed_batch(&[content]).await
        };
        self.log_timing("embeddings.message_content", embed_timer);
        let mut embeddings = match embed_result {
            Ok(embeddings) => embeddings,
            Err(err) => {
                warn!(
                    "Failed to create embedding for message {}: {}",
                    message_id, err
                );
                return None;
            },
        };
        let embedding = embeddings.pop().filter(|embedding| !embedding.is_empty())?;
        let embedding_model = format!("{}:{}", client.provider_name(), client.model());
        match self.persistence.insert_memory_vector_for_model(
            &self.session_id,
            Some(message_id),
            &embedding,
            Some(&embedding_model),
        ) {
            Ok(emb_id) => Some(emb_id),
            Err(err) => {
                warn!(
                    "Failed to persist embedding for message {}: {}",
                    message_id, err
                );
                None
            },
        }
    }

    /// Build graph nodes and edges for a new message
    fn build_graph_for_message_wrapper(
        &self,
        message_id: i64,
        role: MessageRole,
        content: &str,
        embedding_id: Option<i64>,
        reasoning: Option<&str>,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        let result =
            self.build_graph_for_message(message_id, role, content, embedding_id, reasoning);
        spec_ai_otel::instrument::record_histogram(
            "agent.graph.auto_build.duration",
            started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        crate::agent::telemetry::record_graph_auto_build(if result.is_ok() {
            spec_ai_otel::Outcome::Success
        } else {
            spec_ai_otel::Outcome::Error
        });
        result
    }

    fn build_graph_for_message(
        &self,
        message_id: i64,
        role: MessageRole,
        content: &str,
        embedding_id: Option<i64>,
        reasoning: Option<&str>,
    ) -> Result<()> {
        use serde_json::json;

        // Create a node for the message
        let mut message_props = json!({
            "message_id": message_id,
            "role": role.as_str(),
            "content_preview": preview_text(content),
            "timestamp": Utc::now().to_rfc3339(),
        });

        // Add reasoning preview if available
        if let Some(reasoning_text) = reasoning {
            if !reasoning_text.is_empty() {
                message_props["has_reasoning"] = json!(true);
                message_props["reasoning_preview"] = json!(preview_text(reasoning_text));
            }
        }

        let message_node_id = self.persistence.insert_graph_node(
            &self.session_id,
            NodeType::Message,
            &format!("{:?}Message", role),
            &message_props,
            embedding_id,
        )?;

        // Extract entities and concepts from the message content
        let mut entities = self.extract_entities_from_text(content);
        let mut concepts = graph_extract::extract_concepts(&entities);

        // Also extract entities and concepts from reasoning if available
        // This provides richer context for the knowledge graph
        if let Some(reasoning_text) = reasoning.filter(|text| !text.is_empty()) {
            debug!(
                "Extracting entities/concepts from reasoning for message {}",
                message_id
            );
            let reasoning_entities = self.extract_entities_from_text(reasoning_text);
            let reasoning_concepts = graph_extract::extract_concepts(&reasoning_entities);

            // Merge reasoning entities with content entities (boosting confidence for duplicates)
            for mut reasoning_entity in reasoning_entities {
                // Check if this entity was already extracted from content
                if let Some(existing) = entities.iter_mut().find(|e| {
                    e.name.to_lowercase() == reasoning_entity.name.to_lowercase()
                        && e.entity_type == reasoning_entity.entity_type
                }) {
                    // Boost confidence if entity appears in both content and reasoning
                    existing.confidence =
                        (existing.confidence + reasoning_entity.confidence * 0.5).min(1.0);
                } else {
                    // New entity from reasoning, add with slightly lower confidence
                    reasoning_entity.confidence *= 0.8;
                    entities.push(reasoning_entity);
                }
            }

            // Merge reasoning concepts with content concepts
            for mut reasoning_concept in reasoning_concepts {
                if let Some(existing) = concepts
                    .iter_mut()
                    .find(|c| c.name.to_lowercase() == reasoning_concept.name.to_lowercase())
                {
                    existing.relevance =
                        (existing.relevance + reasoning_concept.relevance * 0.5).min(1.0);
                } else {
                    reasoning_concept.relevance *= 0.8;
                    concepts.push(reasoning_concept);
                }
            }
        }

        // Create or upsert canonical hub nodes for entities across sessions
        for entity in entities {
            let key = graph_extract::canonical_entity_key(&entity.entity_type, &entity.name);
            let entity_node_id = self.persistence.upsert_canonical_graph_node(
                &self.session_id,
                NodeType::Entity,
                &entity.entity_type,
                &key,
                &json!({
                    "name": entity.name,
                    "type": entity.entity_type,
                    "extracted_from": message_id,
                }),
                None,
            )?;

            // Create edge from message to canonical entity hub
            self.persistence.insert_graph_edge(
                &self.session_id,
                message_node_id,
                entity_node_id,
                EdgeType::Mentions,
                Some("mentions"),
                Some(&json!({"confidence": entity.confidence})),
                entity.confidence,
            )?;
        }

        // Create or upsert canonical hub nodes for concepts across sessions
        for concept in concepts {
            let key = format!("concept:{}", concept.name.to_lowercase());
            let concept_node_id = self.persistence.upsert_canonical_graph_node(
                &self.session_id,
                NodeType::Concept,
                "Concept",
                &key,
                &json!({
                    "name": concept.name,
                    "extracted_from": message_id,
                }),
                None,
            )?;

            // Create edge from message to canonical concept hub
            self.persistence.insert_graph_edge(
                &self.session_id,
                message_node_id,
                concept_node_id,
                EdgeType::RelatesTo,
                Some("discusses"),
                Some(&json!({"relevance": concept.relevance})),
                concept.relevance,
            )?;
        }

        // Link to previous message in conversation flow
        let recent_messages = self.persistence.list_messages(&self.session_id, 2)?;
        if recent_messages.len() > 1 {
            // Find the previous message node
            let nodes = self.persistence.list_graph_nodes(
                &self.session_id,
                Some(NodeType::Message),
                Some(10),
            )?;

            for node in nodes {
                let Some(prev_msg_id) = node.properties["message_id"].as_i64() else {
                    continue;
                };
                if prev_msg_id != message_id && prev_msg_id == recent_messages[0].id {
                    // Create conversation flow edge
                    self.persistence.insert_graph_edge(
                        &self.session_id,
                        node.id,
                        message_node_id,
                        EdgeType::FollowsFrom,
                        Some("conversation_flow"),
                        None,
                        1.0,
                    )?;
                    break;
                }
            }
        }

        Ok(())
    }

    // Deterministic code & workspace entity extraction (zero LLM calls).
    fn extract_entities_from_text(&self, text: &str) -> Vec<ExtractedEntity> {
        graph_extract::extract_entities(text, self.working_dir.as_deref())
    }
}

struct DbCandidateEntry {
    node: crate::persistence::GraphNode,
    hop: usize,
    weight: f32,
    matched: bool,
    from_semantic_neighbor: bool,
}

fn insert_project_entity_candidates(
    nodes: Vec<crate::persistence::GraphNode>,
    query_keys: &HashSet<String>,
    candidates: &mut HashMap<String, DbCandidateEntry>,
) {
    for node in nodes {
        let Some(key) = node
            .properties
            .get("canonical_key")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            continue;
        };
        let matched = query_keys.contains(&key);
        if !matched && !matches!(node.label.as_str(), "File" | "Symbol") {
            continue;
        }
        let (hop, weight) = if matched { (1, 1.0) } else { (2, 0.7) };
        candidates.entry(key).or_insert(DbCandidateEntry {
            node,
            hop,
            weight,
            matched,
            from_semantic_neighbor: false,
        });
    }
}

fn format_compact_hub_line(neighbor: &crate::persistence::GraphNode, session_id: &str) -> String {
    format_compact_hub_line_with_fallback_symbols(neighbor, session_id, &[])
}

fn format_compact_hub_line_with_fallback_symbols(
    neighbor: &crate::persistence::GraphNode,
    session_id: &str,
    fallback_symbols: &[String],
) -> String {
    let name = neighbor
        .properties
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(&neighbor.label);
    let touches = neighbor
        .properties
        .get("touch_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let scope = if neighbor.session_id != session_id {
        "prior session"
    } else {
        "current session"
    };
    let line_info = neighbor
        .properties
        .get("line_count")
        .and_then(|v| v.as_u64())
        .map(|n| format!("{n} lines, "))
        .unwrap_or_default();
    let mut symbols: Vec<&str> = neighbor
        .properties
        .get("symbols")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    if symbols.is_empty() && !fallback_symbols.is_empty() {
        symbols.extend(fallback_symbols.iter().take(8).map(String::as_str));
    }
    if symbols.is_empty() {
        format!(
            "- {} `{}` ({}touched {}x, {})",
            neighbor.label, name, line_info, touches, scope
        )
    } else {
        format!(
            "- {} `{}` ({}touched {}x, {}): {}",
            neighbor.label,
            name,
            line_info,
            touches,
            scope,
            symbols.join(", ")
        )
    }
}

fn format_worktree_hub_line(cand: &salience_rerank::Stage2WorktreeCandidate) -> String {
    let line_info = cand
        .line_count
        .map(|n| format!("{n} lines, "))
        .unwrap_or_default();
    let touch_info = if cand.git_touches > 0 {
        format!("git {}x, ", cand.git_touches)
    } else {
        String::new()
    };
    if cand.declarations.is_empty() {
        format!(
            "- File `{}` ({}{}worktree)",
            cand.rel_path, line_info, touch_info
        )
    } else {
        let decls: Vec<&str> = cand
            .declarations
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        format!(
            "- File `{}` ({}{}worktree): {}",
            cand.rel_path,
            line_info,
            touch_info,
            decls.join(", ")
        )
    }
}

#[cfg(test)]
mod compact_recall_tests {
    use super::*;

    fn sample_node(
        label: &str,
        name: &str,
        session_id: &str,
        props: serde_json::Value,
    ) -> crate::persistence::GraphNode {
        crate::persistence::GraphNode {
            id: 1,
            session_id: session_id.to_string(),
            node_type: NodeType::Entity,
            label: label.to_string(),
            properties: props,
            embedding_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn compact_hub_line_includes_file_symbols_and_cross_session_scope() {
        let node = sample_node(
            "File",
            "src/policy.rs",
            "sess-1",
            json!({
                "name": "src/policy.rs",
                "touch_count": 5,
                "line_count": 120,
                "symbols": ["struct PolicyEngine", "fn from_dsl"]
            }),
        );
        let line = format_compact_hub_line(&node, "sess-2");
        assert_eq!(
            line,
            "- File `src/policy.rs` (120 lines, touched 5x, prior session): struct PolicyEngine, fn from_dsl"
        );
    }

    #[test]
    fn calibrated_fallback_scorer_ranks_matched_file_above_unmatched_concept() {
        let file_node = sample_node(
            "File",
            "src/policy_engine.rs",
            "sess-1",
            json!({"name": "src/policy_engine.rs", "touch_count": 4}),
        );
        let other_node = sample_node(
            "Command",
            "cargo test",
            "sess-2",
            json!({"name": "cargo test", "touch_count": 1}),
        );
        let head = crate::neocortex::GraphSalienceHead::default();
        let scored = salience_rerank::score_fallback_db_candidates(
            "Inspect src/policy_engine.rs",
            vec![
                ("file:src/policy_engine.rs".to_string(), file_node, true),
                ("command:cargo test".to_string(), other_node, false),
            ],
            &head,
        );
        assert_eq!(scored[0].2, "file:src/policy_engine.rs");
        assert!(scored[0].0 > scored[1].0);
    }

    fn build_graph_test_agent(
        db_path: &std::path::Path,
        session_id: &str,
        enable_graph: bool,
        graph_memory: bool,
    ) -> AgentCore {
        let persistence = Persistence::new(db_path).expect("persistence");
        let profile = AgentProfile {
            prompt: Some("You are a helpful assistant.".to_string()),
            memory_k: 5,
            enable_graph,
            graph_memory,
            auto_graph: enable_graph,
            graph_depth: 2,
            graph_weight: 0.5,
            ..Default::default()
        };
        let provider = Arc::new(crate::agent::providers::MockProvider::new("ok"));
        let tool_registry = Arc::new(crate::tools::ToolRegistry::new());
        let policy_engine = Arc::new(PolicyEngine::new());
        AgentCore::new(
            profile,
            provider,
            None,
            persistence,
            session_id.to_string(),
            Some(session_id.to_string()),
            tool_registry,
            policy_engine,
            false,
            Vec::new(),
        )
    }

    #[tokio::test]
    async fn turn1_fresh_session_recalls_prior_session_repo_graph_hubs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("project.duckdb");

        // Pre-populate project.db from a prior session
        let prior = Persistence::new(&db_path).expect("prior persistence");
        prior
            .upsert_canonical_graph_node(
                "sess-prior",
                NodeType::Entity,
                "File",
                "file:src/policy.rs",
                &json!({
                    "name": "src/policy.rs",
                    "type": "File",
                    "line_count": 140,
                    "symbols": ["struct PolicyEngine", "fn from_dsl"],
                }),
                None,
            )
            .expect("upsert prior file hub");
        drop(prior);

        // Fresh session with zero messages and empty conversation_history
        let agent = build_graph_test_agent(&db_path, "sess-fresh-turn1", true, true);
        let recalled = agent
            .recall_memories("Inspect `src/policy.rs` and explain `PolicyEngine`")
            .await
            .expect("turn-1 recall");

        assert_eq!(recalled.messages.len(), 1);
        let msg = &recalled.messages[0];
        assert_eq!(msg.role, MessageRole::System);
        assert!(
            msg.content.contains("[Repo Graph"),
            "expected [Repo Graph] header, got: {}",
            msg.content
        );
        assert!(
            msg.content.contains("src/policy.rs"),
            "expected prior session File hub in Turn-1 recall, got: {}",
            msg.content
        );
        assert!(
            msg.content.contains("prior session"),
            "expected prior session scope marker, got: {}",
            msg.content
        );
    }

    #[tokio::test]
    async fn turn1_fresh_session_returns_empty_when_project_db_has_no_hubs_or_graph_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("empty_project.duckdb");

        // Graph enabled, but project.db has no hubs yet -> empty recall
        let agent_empty = build_graph_test_agent(&db_path, "sess-empty", true, true);
        let recalled_empty = agent_empty
            .recall_memories("hello world")
            .await
            .expect("empty recall");
        assert!(recalled_empty.messages.is_empty());

        // Populate a File hub, then test with graph_memory disabled -> empty recall
        agent_empty
            .persistence
            .upsert_canonical_graph_node(
                "sess-prior",
                NodeType::Entity,
                "File",
                "file:src/lib.rs",
                &json!({"name": "src/lib.rs", "type": "File"}),
                None,
            )
            .expect("upsert file hub");
        drop(agent_empty);

        let agent_disabled = build_graph_test_agent(&db_path, "sess-disabled", true, false);
        let recalled_disabled = agent_disabled
            .recall_memories("Check `src/lib.rs`")
            .await
            .expect("disabled recall");
        assert!(recalled_disabled.messages.is_empty());
    }

    #[tokio::test]
    async fn turn1_repo_graph_resists_limit_80_entity_dilution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("dilution.duckdb");

        let prior = Persistence::new(&db_path).expect("prior persistence");
        prior
            .upsert_canonical_graph_node(
                "sess-prior",
                NodeType::Entity,
                "File",
                "file:src/core_engine.rs",
                &json!({
                    "name": "src/core_engine.rs",
                    "type": "File",
                    "symbols": ["struct CoreEngine"],
                }),
                None,
            )
            .expect("upsert file hub");

        // Insert >80 non-File entities after the File hub
        for i in 0..95 {
            let (label, prefix) = match i % 3 {
                0 => ("Command", "command"),
                1 => ("ErrorCode", "errorcode"),
                _ => ("URL", "url"),
            };
            prior
                .upsert_canonical_graph_node(
                    "sess-noisy",
                    NodeType::Entity,
                    label,
                    &format!("{prefix}:noise_{i}"),
                    &json!({"name": format!("noise_{i}"), "type": label}),
                    None,
                )
                .expect("upsert noisy entity");
        }
        drop(prior);

        let agent = build_graph_test_agent(&db_path, "sess-fresh-after-noise", true, true);
        let recalled = agent
            .recall_memories("Explain the architecture")
            .await
            .expect("recall after dilution");

        assert_eq!(recalled.messages.len(), 1);
        assert!(
            recalled.messages[0].content.contains("src/core_engine.rs"),
            "expected File hub to survive >80 non-File entities, got: {}",
            recalled.messages[0].content
        );
    }

    #[tokio::test]
    async fn turn1_empty_project_db_recalls_top6_worktree_files_via_stage1_stage2() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(repo_root.join("src")).unwrap();
        for i in 0..8 {
            std::fs::write(
                repo_root.join(format!("src/module_{i}.rs")),
                format!("pub fn helper_{i}() -> usize {{ {i} }}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            repo_root.join("src/rate_limiter.rs"),
            "pub struct TokenBucketLimiter;\n\
             impl TokenBucketLimiter {\n\
                 pub fn refill_tokens(&mut self, delta: u64) -> u64 { delta }\n\
             }\n",
        )
        .unwrap();

        // Brand-new empty project.db, but working_dir points at the checkout.
        let db_path = dir.path().join("fresh_project.duckdb");
        let mut agent = build_graph_test_agent(&db_path, "sess-turn1-worktree", true, true);
        agent.set_working_dir(Some(repo_root));

        let recalled = agent
            .recall_memories("Fix refill_tokens bug in TokenBucketLimiter")
            .await
            .expect("turn-1 worktree recall");

        assert_eq!(recalled.messages.len(), 1);
        let content = &recalled.messages[0].content;
        assert!(content.contains("[Repo Graph"));
        let hub_lines: Vec<&str> = content.lines().skip(1).collect();
        assert_eq!(
            hub_lines.len(),
            6,
            "expected exactly top-6 hubs, got: {content}"
        );
        assert!(
            hub_lines[0].contains("src/rate_limiter.rs"),
            "expected src/rate_limiter.rs ranked #1, got: {}",
            hub_lines[0]
        );
        assert!(
            hub_lines[0].contains("TokenBucketLimiter"),
            "expected extracted declarations in worktree hub line, got: {}",
            hub_lines[0]
        );
    }

    #[tokio::test]
    async fn turn2_plus_runs_lexical_repo_graph_without_embeddings_or_on_embed_failure_and_respects_compaction()
     {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;

        struct FailingEmbeddingsService;
        #[async_trait]
        impl EmbeddingsService for FailingEmbeddingsService {
            async fn create_embeddings(
                &self,
                _model: &str,
                _inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                anyhow::bail!("simulated embedding provider outage")
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        struct EmptyVectorEmbeddingsService;
        #[async_trait]
        impl EmbeddingsService for EmptyVectorEmbeddingsService {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                Ok(vec![Vec::new(); inputs.len()])
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(repo_root.join("src")).unwrap();
        std::fs::write(
            repo_root.join("src/circuit_breaker.rs"),
            "pub struct CircuitBreaker;\npub fn trip_breaker() {}\n",
        )
        .unwrap();

        let db_path = dir.path().join("turn2_lexical.duckdb");
        let mut agent = build_graph_test_agent(&db_path, "sess-turn2", true, true);
        agent.set_working_dir(Some(repo_root.clone()));

        // Seed Turn-1 messages so Turn-2+ takes the non-empty history paths.
        agent
            .store_message(MessageRole::User, "Hello on turn 1")
            .await
            .unwrap();
        agent
            .store_message(MessageRole::Assistant, "Hi there")
            .await
            .unwrap();

        // 1. `embeddings_client == None` on Turn 2+
        let recall_none = agent
            .recall_memories("Inspect trip_breaker in CircuitBreaker")
            .await
            .unwrap();
        assert!(
            recall_none
                .messages
                .iter()
                .any(|m| m.content.contains("[Repo Graph")
                    && m.content.contains("src/circuit_breaker.rs")),
            "expected Turn-2+ lexical [Repo Graph] without embeddings client, got: {:?}",
            recall_none.messages
        );

        // 2. `embeddings_client` errors on Turn 2+
        agent.embeddings_client = Some(EmbeddingsClient::with_service(
            "local-fail",
            Arc::new(FailingEmbeddingsService),
        ));
        let recall_err = agent
            .recall_memories("Inspect trip_breaker in CircuitBreaker")
            .await
            .unwrap();
        assert!(
            recall_err
                .messages
                .iter()
                .any(|m| m.content.contains("[Repo Graph")
                    && m.content.contains("src/circuit_breaker.rs")),
            "expected Turn-2+ lexical [Repo Graph] on embedding error, got: {:?}",
            recall_err.messages
        );

        // 3. `embeddings_client` returns an empty vector on Turn 2+
        agent.embeddings_client = Some(EmbeddingsClient::with_service(
            "local-empty",
            Arc::new(EmptyVectorEmbeddingsService),
        ));
        let recall_empty_vec = agent
            .recall_memories("Inspect trip_breaker in CircuitBreaker")
            .await
            .unwrap();
        assert!(
            recall_empty_vec
                .messages
                .iter()
                .any(|m| m.content.contains("[Repo Graph")
                    && m.content.contains("src/circuit_breaker.rs")),
            "expected Turn-2+ lexical [Repo Graph] on empty query embedding, got: {:?}",
            recall_empty_vec.messages
        );

        // 4. Compaction guard preserved: once compacted, recall returns compaction summary without re-entering graph recall.
        let compaction = crate::persistence::compactions::CompactionRecord::new(
            "sess-turn2",
            "Compacted summary of turn 1.",
        );
        agent.persistence.insert_compaction(&compaction).unwrap();
        let recall_compacted = agent
            .recall_memories("Inspect trip_breaker in CircuitBreaker")
            .await
            .unwrap();
        assert!(
            recall_compacted
                .messages
                .iter()
                .all(|m| !m.content.contains("[Repo Graph")),
            "compaction guard must prevent graph recall re-entry after compaction"
        );
    }

    #[tokio::test]
    async fn merges_worktree_shortlist_with_semantic_neighbor_facts_and_matched_db_hubs_without_duplicates()
     {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;

        struct LocalSemanticService;
        #[async_trait]
        impl EmbeddingsService for LocalSemanticService {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                Ok(inputs
                    .into_iter()
                    .map(|text| {
                        let lower = text.to_ascii_lowercase();
                        if lower.contains("lease") || lower.contains("fencing") {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        }
                    })
                    .collect())
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(repo_root.join("src")).unwrap();
        for i in 0..7 {
            std::fs::write(
                repo_root.join(format!("src/filler_{i}.rs")),
                format!("pub fn unrelated_filler_{i}() -> usize {{ {i} }}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            repo_root.join("src/lease_manager.rs"),
            "pub struct LeaseManager;\npub fn renew_lease() {}\n",
        )
        .unwrap();

        let db_path = dir.path().join("merged_graph.duckdb");
        let prior = Persistence::new(&db_path).expect("prior persistence");
        // Duplicate File hub that ALSO exists in the worktree -> should decorate once, never appear twice.
        prior
            .upsert_canonical_graph_node(
                "sess-prior",
                NodeType::Entity,
                "File",
                "file:src/lease_manager.rs",
                &json!({
                    "name": "src/lease_manager.rs",
                    "type": "File",
                    "touch_count": 6,
                    "symbols": ["struct LeaseManager", "fn renew_lease"],
                }),
                None,
            )
            .unwrap();
        // Explicitly matched File hub absent from the current worktree checkout.
        prior
            .upsert_canonical_graph_node(
                "sess-prior",
                NodeType::Entity,
                "File",
                "file:src/archived_fencing.rs",
                &json!({
                    "name": "src/archived_fencing.rs",
                    "type": "File",
                    "touch_count": 4,
                    "symbols": ["struct ArchivedFencingToken"],
                }),
                None,
            )
            .unwrap();
        drop(prior);

        let mut agent = build_graph_test_agent(&db_path, "sess-merge", true, true);
        agent.set_working_dir(Some(repo_root));
        agent.embeddings_client = Some(EmbeddingsClient::with_service(
            "blink-local",
            Arc::new(LocalSemanticService),
        ));

        // Seed an earlier message that will be semantically recalled on Turn 2+ (outside RECENT_CONTEXT = 2),
        // and attach a semantic-neighbor Fact node to its Message graph node.
        let older_msg_id = agent
            .store_message(
                MessageRole::User,
                "We enforce monotonic lease fencing tokens across failovers.",
            )
            .await
            .unwrap();
        let fact_node_id = agent
            .persistence
            .insert_graph_node(
                "sess-merge",
                NodeType::Fact,
                "ArchitectureFact",
                &json!({
                    "name": "MonotonicFencingInvariant",
                    "canonical_key": "fact:monotonic_fencing_invariant",
                    "summary": "Fencing tokens increase monotonically on every lease acquisition",
                }),
                None,
            )
            .unwrap();
        let msg_nodes = agent
            .persistence
            .list_project_graph_nodes(Some(NodeType::Message), Some(20))
            .unwrap();
        let older_msg_node = msg_nodes
            .into_iter()
            .find(|n| n.properties["message_id"].as_i64() == Some(older_msg_id))
            .expect("message graph node created");
        agent
            .persistence
            .insert_graph_edge(
                "sess-merge",
                older_msg_node.id,
                fact_node_id,
                EdgeType::RelatesTo,
                Some("states_fact"),
                None,
                0.95,
            )
            .unwrap();

        // Add enough recent filler messages (> graph_depth = 2 FollowsFrom hops) so
        // `older_msg_id` is recalled via vector search into `semantic_context`.
        for turn in 0..4 {
            agent
                .store_message(MessageRole::User, &format!("Unrelated recent ping {turn}"))
                .await
                .unwrap();
            agent
                .store_message(
                    MessageRole::Assistant,
                    &format!("Unrelated recent pong {turn}"),
                )
                .await
                .unwrap();
        }

        let recalled = agent
            .recall_memories("Check lease fencing in `src/archived_fencing.rs` and `LeaseManager`")
            .await
            .unwrap();

        let repo_graph_msg = recalled
            .messages
            .iter()
            .find(|m| m.content.contains("[Repo Graph"))
            .expect("expected [Repo Graph] message");
        let graph_text = &repo_graph_msg.content;

        // 1. Worktree file `src/lease_manager.rs` is decorated from project.db and NOT duplicated.
        let lease_mentions = graph_text
            .lines()
            .filter(|line| line.contains("src/lease_manager.rs"))
            .count();
        assert_eq!(
            lease_mentions, 1,
            "duplicate File hub must appear at most once, got:\n{graph_text}"
        );
        assert!(
            graph_text.contains("touched 6x, prior session"),
            "worktree File hub should preserve project.db decoration, got:\n{graph_text}"
        );

        // 2. Explicitly matched `src/archived_fencing.rs` (absent from checkout) is preserved!
        assert!(
            graph_text.contains("src/archived_fencing.rs"),
            "explicitly matched project.db File hub absent from checkout must survive non-empty worktree shortlist, got:\n{graph_text}"
        );

        // 3. Semantic-neighbor `Fact` node `MonotonicFencingInvariant` competes and survives!
        assert!(
            graph_text.contains("MonotonicFencingInvariant"),
            "semantic-neighbor Fact node must compete and survive alongside non-empty worktree shortlist, got:\n{graph_text}"
        );
    }

    #[tokio::test]
    async fn remote_openai_embeddings_provider_receives_zero_worktree_file_body_calls() {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;

        struct InspectingOpenAiEmbeddings {
            recorded_inputs: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl EmbeddingsService for InspectingOpenAiEmbeddings {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                self.recorded_inputs
                    .lock()
                    .unwrap()
                    .extend(inputs.iter().cloned());
                Ok(vec![vec![1.0, 0.0]; inputs.len()])
            }

            fn provider_name(&self) -> &str {
                "openai"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let repo_root = dir.path().join("repo");
        std::fs::create_dir_all(repo_root.join("src")).unwrap();
        std::fs::write(
            repo_root.join("src/vault_credentials.rs"),
            "pub struct VaultSigner;\npub fn TOP_SECRET_WORKTREE_MARKER() {}\n",
        )
        .unwrap();
        std::fs::write(
            repo_root.join("src/other.rs"),
            "pub fn PUBLIC_WORKTREE_HELPER() {}\n",
        )
        .unwrap();

        let recorded_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let remote_client = EmbeddingsClient::with_service(
            "text-embedding-3-small",
            Arc::new(InspectingOpenAiEmbeddings {
                recorded_inputs: Arc::clone(&recorded_inputs),
            }),
        );

        let db_path = dir.path().join("remote_gate.duckdb");
        let mut agent = build_graph_test_agent(&db_path, "sess-remote-gate", true, true);
        agent.set_working_dir(Some(repo_root));
        agent.embeddings_client = Some(remote_client);

        // Turn 1: zero remote embedding calls at all, while lexical [Repo Graph] still works locally!
        let turn1 = agent
            .recall_memories("Inspect VaultSigner")
            .await
            .expect("turn-1 recall");
        assert_eq!(turn1.messages.len(), 1);
        assert!(
            turn1.messages[0]
                .content
                .contains("src/vault_credentials.rs")
        );
        assert!(
            recorded_inputs.lock().unwrap().is_empty(),
            "Turn-1 [Repo Graph] must make zero remote 'openai' embedding calls"
        );

        // Turn 2+: remote provider may embed conversation messages and the user query for session
        // memory recall, but must NEVER receive any worktree file body or W_decl summary!
        agent
            .store_message(MessageRole::User, "Earlier conversation message")
            .await
            .unwrap();
        agent
            .store_message(MessageRole::Assistant, "Earlier assistant reply")
            .await
            .unwrap();
        recorded_inputs.lock().unwrap().clear();

        let turn2_query = "Explain VaultSigner usage";
        let turn2 = agent
            .recall_memories(turn2_query)
            .await
            .expect("turn-2 recall");
        assert!(
            turn2
                .messages
                .iter()
                .any(|m| m.content.contains("[Repo Graph")
                    && m.content.contains("src/vault_credentials.rs")),
            "Turn-2+ [Repo Graph] should still rank worktree locally with remote embeddings configured"
        );

        let sent = recorded_inputs.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![turn2_query.to_string()],
            "remote 'openai' provider must only embed the user recall query, never worktree W_decl or W_full files: {sent:?}"
        );
    }

    #[tokio::test]
    async fn lazy_backfill_reembeds_null_and_cross_model_messages_preserving_fk_rows() {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;

        struct TrackingEmbeddings {
            recorded_inputs: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl EmbeddingsService for TrackingEmbeddings {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                self.recorded_inputs
                    .lock()
                    .unwrap()
                    .extend(inputs.iter().cloned());
                Ok(inputs
                    .into_iter()
                    .map(|text| {
                        let lower = text.to_ascii_lowercase();
                        if lower.contains("quartz") {
                            vec![1.0, 0.0]
                        } else if lower.contains("basalt") {
                            vec![0.8, 0.2]
                        } else {
                            vec![0.0, 1.0]
                        }
                    })
                    .collect())
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("lazy_backfill.duckdb");
        let mut agent = build_graph_test_agent(&db_path, "sess-backfill", false, false);
        let recorded_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));
        agent.embeddings_client = Some(EmbeddingsClient::with_service(
            "blink-local",
            Arc::new(TrackingEmbeddings {
                recorded_inputs: Arc::clone(&recorded_inputs),
            }),
        ));
        let active_model = "model2vec:blink-local";

        // 1. Pre-upgrade message with NULL embedding_model and a graph_nodes FK referencing it.
        let legacy_msg_id = agent
            .persistence
            .insert_message(
                "sess-backfill",
                MessageRole::User,
                "Quartz scheduler runs every hour.",
            )
            .unwrap();
        let legacy_vec_id = agent
            .persistence
            .insert_memory_vector("sess-backfill", Some(legacy_msg_id), &[0.25, 0.25, 0.25])
            .unwrap();
        let fk_node_id = agent
            .persistence
            .insert_graph_node(
                "sess-backfill",
                NodeType::Message,
                "UserMessage",
                &json!({"message_id": legacy_msg_id}),
                Some(legacy_vec_id),
            )
            .unwrap();

        // 2. Cross-model message tagged with an older OpenAI model.
        let cross_msg_id = agent
            .persistence
            .insert_message(
                "sess-backfill",
                MessageRole::Assistant,
                "Basalt cache invalidation policy.",
            )
            .unwrap();
        let cross_vec_id = agent
            .persistence
            .insert_memory_vector_for_model(
                "sess-backfill",
                Some(cross_msg_id),
                &[0.1, 0.2, 0.3, 0.4],
                Some("openai:text-embedding-3-small"),
            )
            .unwrap();

        // 3. Message already embedded for the active model (should not be re-embedded).
        let already_msg_id = agent
            .persistence
            .insert_message(
                "sess-backfill",
                MessageRole::User,
                "Already embedded under active model.",
            )
            .unwrap();
        agent
            .persistence
            .insert_memory_vector_for_model(
                "sess-backfill",
                Some(already_msg_id),
                &[0.0, 1.0],
                Some(active_model),
            )
            .unwrap();

        // 4. Empty/whitespace message (should be ignored by backfill).
        agent
            .persistence
            .insert_message("sess-backfill", MessageRole::User, "   \n\t  ")
            .unwrap();

        // 5. Recent filler messages so legacy_msg_id and cross_msg_id are outside RECENT_CONTEXT=2.
        for i in 0..3 {
            let filler_id = agent
                .persistence
                .insert_message(
                    "sess-backfill",
                    MessageRole::User,
                    &format!("Recent unrelated ping {i}"),
                )
                .unwrap();
            agent
                .persistence
                .insert_memory_vector_for_model(
                    "sess-backfill",
                    Some(filler_id),
                    &[0.0, 1.0],
                    Some(active_model),
                )
                .unwrap();
        }

        // First recall triggers lazy backfill for legacy + cross-model messages and recalls them.
        let recalled = agent
            .recall_memories("Tell me about quartz and basalt")
            .await
            .unwrap();
        let recalled_ids: Vec<i64> = recalled.messages.iter().map(|m| m.id).collect();
        assert!(
            recalled_ids.contains(&legacy_msg_id),
            "expected pre-upgrade NULL-model message to be backfilled and recalled, got: {recalled_ids:?}"
        );
        assert!(
            recalled_ids.contains(&cross_msg_id),
            "expected cross-model message to be backfilled and recalled, got: {recalled_ids:?}"
        );

        let first_inputs = recorded_inputs.lock().unwrap().clone();
        assert!(
            first_inputs
                .iter()
                .any(|s| s == "Quartz scheduler runs every hour.")
        );
        assert!(
            first_inputs
                .iter()
                .any(|s| s == "Basalt cache invalidation policy.")
        );
        assert!(
            !first_inputs
                .iter()
                .any(|s| s == "Already embedded under active model."),
            "already-embedded message should not be re-embedded: {first_inputs:?}"
        );

        // Old FK-referenced memory_vectors rows and cross-model rows must be preserved.
        let fk_node = agent
            .persistence
            .get_graph_node(fk_node_id)
            .unwrap()
            .expect("FK-referenced graph node must remain intact");
        assert_eq!(fk_node.embedding_id, Some(legacy_vec_id));

        let cross_scoped = agent
            .persistence
            .recall_top_k_for_model(
                "sess-backfill",
                &[0.1, 0.2, 0.3, 0.4],
                5,
                Some("openai:text-embedding-3-small"),
            )
            .unwrap();
        assert_eq!(cross_scoped.len(), 1);
        assert_eq!(cross_scoped[0].0.id, cross_vec_id);

        // Second recall should perform zero backfill embedding calls (only the query).
        recorded_inputs.lock().unwrap().clear();
        let _recalled_again = agent.recall_memories("quartz follow up").await.unwrap();
        let second_inputs = recorded_inputs.lock().unwrap().clone();
        assert_eq!(second_inputs, vec!["quartz follow up".to_string()]);
    }

    #[tokio::test]
    async fn lazy_backfill_handles_embed_error_gracefully_and_never_scores_incompatible_vectors() {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FailOnBackfillEmbeddings {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl EmbeddingsService for FailOnBackfillEmbeddings {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    // First call is the query embedding.
                    Ok(vec![vec![1.0, 0.0]; inputs.len()])
                } else {
                    anyhow::bail!("simulated backfill provider outage")
                }
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("backfill_err.duckdb");
        let mut agent = build_graph_test_agent(&db_path, "sess-err", false, false);
        agent.embeddings_client = Some(EmbeddingsClient::with_service(
            "blink-local",
            Arc::new(FailOnBackfillEmbeddings {
                calls: AtomicUsize::new(0),
            }),
        ));

        // Seed an older message with a NULL-model vector matching [1.0, 0.0] and a cross-model
        // vector also matching [1.0, 0.0], plus 2 recent filler messages so neither is in RECENT_CONTEXT.
        let legacy_msg_id = agent
            .persistence
            .insert_message("sess-err", MessageRole::User, "Legacy secret note")
            .unwrap();
        agent
            .persistence
            .insert_memory_vector("sess-err", Some(legacy_msg_id), &[1.0, 0.0])
            .unwrap();
        let cross_msg_id = agent
            .persistence
            .insert_message("sess-err", MessageRole::User, "Cross-model secret note")
            .unwrap();
        agent
            .persistence
            .insert_memory_vector_for_model(
                "sess-err",
                Some(cross_msg_id),
                &[1.0, 0.0],
                Some("openai:text-embedding-3-small"),
            )
            .unwrap();
        for i in 0..2 {
            let filler_id = agent
                .persistence
                .insert_message("sess-err", MessageRole::User, &format!("Recent filler {i}"))
                .unwrap();
            agent
                .persistence
                .insert_memory_vector_for_model(
                    "sess-err",
                    Some(filler_id),
                    &[0.0, 1.0],
                    Some("model2vec:blink-local"),
                )
                .unwrap();
        }

        // Backfill fails, but recall must succeed and must NOT score NULL-model or cross-model vectors.
        let recalled = agent
            .recall_memories("Legacy secret note")
            .await
            .expect("recall must not fail when lazy backfill fails");
        let recalled_ids: Vec<i64> = recalled.messages.iter().map(|m| m.id).collect();
        assert!(!recalled_ids.contains(&legacy_msg_id));
        assert!(!recalled_ids.contains(&cross_msg_id));
    }

    #[tokio::test]
    async fn lazy_backfill_respects_per_call_limit() {
        use crate::embeddings::EmbeddingsService;
        use async_trait::async_trait;

        struct ConstantEmbeddings;
        #[async_trait]
        impl EmbeddingsService for ConstantEmbeddings {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                Ok(vec![vec![1.0, 0.0]; inputs.len()])
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("backfill_limit.duckdb");
        let agent = build_graph_test_agent(&db_path, "sess-limit", false, false);
        let client = EmbeddingsClient::with_service("blink-local", Arc::new(ConstantEmbeddings));
        let active_model = "model2vec:blink-local";

        let mut msg_ids = Vec::new();
        for i in 0..5 {
            msg_ids.push(
                agent
                    .persistence
                    .insert_message("sess-limit", MessageRole::User, &format!("Message {i}"))
                    .unwrap(),
            );
        }

        // First bounded pass backfills only the 2 most recent messages.
        agent
            .backfill_missing_memory_vectors_with_limit(&client, active_model, 2)
            .await;
        let remaining = agent
            .persistence
            .list_messages_missing_embedding_for_model("sess-limit", active_model, 10)
            .unwrap();
        let remaining_ids: Vec<i64> = remaining.iter().map(|m| m.id).collect();
        assert_eq!(remaining_ids, vec![msg_ids[2], msg_ids[1], msg_ids[0]]);
    }
}
