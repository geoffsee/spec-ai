use super::*;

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
        // still run compact `[Repo Graph]` recall against existing `project.db` hubs
        // so Turn-1 receives cross-session workspace knowledge.
        if self.conversation_history.is_empty() && recent_messages.is_empty() {
            let mut messages = Vec::new();
            if self.profile.enable_graph && self.profile.graph_memory {
                let mut graph_expanded = Vec::new();
                self.expand_semantic_graph_messages(query, &[], graph_depth, &mut graph_expanded)?;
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
        let messages = self.persistence.list_messages(&self.session_id, limit)?;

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
                return Ok(RecallResult {
                    messages: context,
                    stats: None,
                });
            },
        };
        let Some(query_embedding) = embeddings.pop().filter(|embedding| !embedding.is_empty())
        else {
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
        let recalled =
            self.persistence
                .recall_top_k(&self.session_id, &query_embedding, memory_k)?;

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
                &semantic_context,
                graph_depth,
                &mut graph_expanded,
            )?;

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

    fn expand_semantic_graph_messages(
        &self,
        query: &str,
        semantic_context: &[Message],
        graph_depth: usize,
        graph_expanded: &mut Vec<Message>,
    ) -> Result<()> {
        let salience_on = self.graph_salience_enabled();

        // When GraphSalienceHead is enabled, apply negative self-supervised
        // feedback to hubs recalled on the previous turn that were never touched.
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

        // Collect unique candidate nodes: (canonical_key, node, hop_depth, edge_weight, query_match)
        let mut candidates: HashMap<String, (crate::persistence::GraphNode, usize, f32, bool)> =
            HashMap::new();
        self.collect_project_entity_candidates(&query_keys, &mut candidates);
        self.collect_semantic_neighbor_candidates(
            semantic_context,
            graph_depth,
            &query_keys,
            &mut candidates,
        );

        let cortex_novelty = self
            .cortex
            .as_ref()
            .filter(|c| c.last_signals.healthy && c.last_signals.novelty.is_finite())
            .map(|c| c.last_signals.novelty.clamp(0.0, 1.0))
            .unwrap_or(0.5);

        let candidates_total = candidates.len();
        let mut scored: Vec<(
            f32,
            bool,
            String,
            crate::persistence::GraphNode,
            [f32; crate::neocortex::SALIENCE_DIM],
        )> = {
            let head = self
                .graph_salience
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            candidates
                .into_iter()
                .map(|(key, (node, hop, weight, matched))| {
                    let is_cross_session = node.session_id != self.session_id;
                    let feats = build_salience_features(
                        &node,
                        hop,
                        weight,
                        matched,
                        is_cross_session,
                        cortex_novelty,
                    );
                    let score = if salience_on {
                        head.score(&feats)
                    } else {
                        heuristic_hub_score(
                            &node,
                            hop,
                            weight,
                            matched,
                            is_cross_session,
                            cortex_novelty,
                        )
                    };
                    (score, matched, key, node, feats)
                })
                .collect()
        };

        // Deterministic tie-breaker on canonical key when scores match.
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2)));

        // Pack the top 6 recalled hubs into a single compact `[Repo Graph]` system
        // message with actionable `File -> Symbol` summaries.
        let mut recalled_map = self
            .recalled_graph_hubs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut lines = Vec::new();
        for (score, matched, key, neighbor, feats) in scored {
            if lines.len() >= 6 {
                break;
            }
            if neighbor.label != "File" && !matched && score < 0.55 {
                continue;
            }
            if salience_on {
                recalled_map.insert(key, feats);
            }
            lines.push(format_compact_hub_line(&neighbor, &self.session_id));
        }

        if !lines.is_empty() {
            let graph_content = format!(
                "[Repo Graph — top recalled workspace hubs]\n{}",
                lines.join("\n")
            );
            let scorer = if salience_on {
                "salience_head"
            } else {
                "fixed_prior"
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
                novelty = cortex_novelty,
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

    fn collect_project_entity_candidates(
        &self,
        query_keys: &HashSet<String>,
        candidates: &mut HashMap<String, (crate::persistence::GraphNode, usize, f32, bool)>,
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
        candidates: &mut HashMap<String, (crate::persistence::GraphNode, usize, f32, bool)>,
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
                candidates
                    .entry(key)
                    .or_insert((neighbor, hop, weight, matched));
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
        match self
            .persistence
            .insert_memory_vector(&self.session_id, Some(message_id), &embedding)
        {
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

fn insert_project_entity_candidates(
    nodes: Vec<crate::persistence::GraphNode>,
    query_keys: &HashSet<String>,
    candidates: &mut HashMap<String, (crate::persistence::GraphNode, usize, f32, bool)>,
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
        candidates
            .entry(key)
            .or_insert((node, hop, weight, matched));
    }
}

fn build_salience_features(
    node: &crate::persistence::GraphNode,
    hop: usize,
    weight: f32,
    matched: bool,
    is_cross_session: bool,
    cortex_novelty: f32,
) -> [f32; crate::neocortex::SALIENCE_DIM] {
    let touch_count = node
        .properties
        .get("touch_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as f32;
    [
        if matched { 1.0 } else { 0.35 },
        1.0 / (hop as f32).max(1.0),
        weight.clamp(0.0, 1.0),
        0.8,
        (touch_count.ln_1p() / 4.0).clamp(0.0, 1.0),
        if node.label == "File" { 1.0 } else { 0.0 },
        if node.label == "Symbol" { 1.0 } else { 0.0 },
        if node.node_type == NodeType::Fact {
            1.0
        } else {
            0.0
        },
        if node.node_type == NodeType::Goal {
            1.0
        } else {
            0.0
        },
        if is_cross_session { 1.0 } else { 0.0 },
        cortex_novelty.clamp(0.0, 1.0),
        1.0,
    ]
}

/// Deterministic fixed-prior hub scorer used for compact `[Repo Graph]` recall
/// before any learned salience head is enabled.
fn heuristic_hub_score(
    node: &crate::persistence::GraphNode,
    hop: usize,
    weight: f32,
    matched: bool,
    is_cross_session: bool,
    cortex_novelty: f32,
) -> f32 {
    let touch_count = node
        .properties
        .get("touch_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as f32;
    let semantic = if matched { 1.0 } else { 0.35 };
    let inv_hop = 1.0 / (hop as f32).max(1.0);
    let touch_norm = (touch_count.ln_1p() / 4.0).clamp(0.0, 1.0);
    let is_file = if node.label == "File" { 1.0 } else { 0.0 };
    let is_symbol = if node.label == "Symbol" { 1.0 } else { 0.0 };
    let is_fact = if node.node_type == NodeType::Fact {
        1.0
    } else {
        0.0
    };
    let is_goal = if node.node_type == NodeType::Goal {
        1.0
    } else {
        0.0
    };
    let cross = if is_cross_session { 1.0 } else { 0.0 };

    let logit = 0.80 * semantic
        + 0.50 * inv_hop
        + 0.40 * weight.clamp(0.0, 1.0)
        + 0.30 * 0.8
        + 0.35 * touch_norm
        + 0.45 * is_file
        + 0.35 * is_symbol
        + 0.30 * is_fact
        + 0.25 * is_goal
        + 0.20 * cross
        + 0.10 * cortex_novelty.clamp(0.0, 1.0)
        - 0.60;
    1.0 / (1.0 + (-logit).exp())
}

fn format_compact_hub_line(neighbor: &crate::persistence::GraphNode, session_id: &str) -> String {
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
    let symbols: Vec<&str> = neighbor
        .properties
        .get("symbols")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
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
    fn heuristic_hub_score_ranks_matched_file_above_unmatched_concept() {
        let file_node = sample_node("File", "src/lib.rs", "sess-1", json!({"touch_count": 4}));
        let other_node = sample_node("Command", "cargo test", "sess-2", json!({"touch_count": 1}));
        let s_file = heuristic_hub_score(&file_node, 1, 1.0, true, true, 0.5);
        let s_other = heuristic_hub_score(&other_node, 2, 0.5, false, false, 0.5);
        assert!(s_file > s_other, "expected {s_file} > {s_other}");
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
}
