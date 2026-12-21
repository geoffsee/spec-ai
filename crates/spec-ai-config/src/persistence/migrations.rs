use anyhow::{Context, Result};
use duckdb::Connection;

struct Migration {
    version: i64,
    filename: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        filename: "0001_create_core_message_tables.sql",
        sql: include_str!("migrations/0001_create_core_message_tables.sql"),
    },
    Migration {
        version: 2,
        filename: "0002_add_tool_telemetry_columns.sql",
        sql: include_str!("migrations/0002_add_tool_telemetry_columns.sql"),
    },
    Migration {
        version: 3,
        filename: "0003_create_knowledge_graph_tables.sql",
        sql: include_str!("migrations/0003_create_knowledge_graph_tables.sql"),
    },
    Migration {
        version: 4,
        filename: "0004_create_transcriptions_table.sql",
        sql: include_str!("migrations/0004_create_transcriptions_table.sql"),
    },
    Migration {
        version: 5,
        filename: "0005_create_tokenized_file_cache.sql",
        sql: include_str!("migrations/0005_create_tokenized_file_cache.sql"),
    },
    Migration {
        version: 6,
        filename: "0006_create_mesh_networking_tables.sql",
        sql: include_str!("migrations/0006_create_mesh_networking_tables.sql"),
    },
    Migration {
        version: 7,
        filename: "0007_add_graph_synchronization.sql",
        sql: include_str!("migrations/0007_add_graph_synchronization.sql"),
    },
    Migration {
        version: 8,
        filename: "0008_add_mesh_message_ids.sql",
        sql: include_str!("migrations/0008_add_mesh_message_ids.sql"),
    },
    Migration {
        version: 9,
        filename: "0009_create_collective_intelligence_tables.sql",
        sql: include_str!("migrations/0009_create_collective_intelligence_tables.sql"),
    },
    Migration {
        version: 10,
        filename: "0010_create_neocortex_telemetry_table.sql",
        sql: include_str!("migrations/0010_create_neocortex_telemetry_table.sql"),
    },
    Migration {
        version: 11,
        filename: "0011_create_supervised_jobs.sql",
        sql: include_str!("migrations/0011_create_supervised_jobs.sql"),
    },
    Migration {
        version: 12,
        filename: "0012_create_sessions.sql",
        sql: include_str!("migrations/0012_create_sessions.sql"),
    },
    Migration {
        version: 13,
        filename: "0013_create_file_checkpoints.sql",
        sql: include_str!("migrations/0013_create_file_checkpoints.sql"),
    },
    Migration {
        version: 14,
        filename: "0014_create_model_usage.sql",
        sql: include_str!("migrations/0014_create_model_usage.sql"),
    },
    Migration {
        version: 15,
        filename: "0015_add_session_effort_and_compactions.sql",
        sql: include_str!("migrations/0015_add_session_effort_and_compactions.sql"),
    },
    Migration {
        version: 16,
        filename: "0016_create_goals.sql",
        sql: include_str!("migrations/0016_create_goals.sql"),
    },
    Migration {
        version: 17,
        filename: "0017_create_a2a_tasks.sql",
        sql: include_str!("migrations/0017_create_a2a_tasks.sql"),
    },
    Migration {
        version: 18,
        filename: "0018_add_session_cwd.sql",
        sql: include_str!("migrations/0018_add_session_cwd.sql"),
    },
    Migration {
        version: 19,
        filename: "0019_remove_graph_edges_foreign_keys.sql",
        sql: include_str!("migrations/0019_remove_graph_edges_foreign_keys.sql"),
    },
    Migration {
        version: 20,
        filename: "0020_add_model_usage_cached_tokens.sql",
        sql: include_str!("migrations/0020_add_model_usage_cached_tokens.sql"),
    },
    Migration {
        version: 21,
        filename: "0021_add_memory_vectors_embedding_model.sql",
        sql: include_str!("migrations/0021_add_memory_vectors_embedding_model.sql"),
    },
];

pub fn run(conn: &Connection) -> Result<()> {
    let started = std::time::Instant::now();
    let result = run_inner(conn);
    let outcome = if result.is_ok() {
        spec_ai_otel::Outcome::Success
    } else {
        spec_ai_otel::Outcome::Error
    };
    spec_ai_otel::instrument::record_histogram(
        "db.migrate",
        started.elapsed().as_secs_f64() * 1000.0,
        &[
            spec_ai_otel::KeyValue::new("db.system", "duckdb"),
            spec_ai_otel::KeyValue::new("outcome", outcome.as_str()),
        ],
    );
    result
}

fn run_inner(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        );
        "#,
    )
    .context("creating schema_migrations table")?;

    let current = current_version(conn)?;
    let mut migrations_applied = false;

    for migration in MIGRATIONS {
        if current < migration.version {
            conn.execute_batch(migration.sql)
                .with_context(|| format!("applying migration {}", migration.filename))?;
            set_version(conn, migration.version)?;
            migrations_applied = true;
        }
    }

    // Force checkpoint after migrations to ensure WAL is merged into the database file.
    // This prevents ALTER TABLE operations from being stuck in the WAL, which can cause
    // "no default database set" errors during WAL replay on subsequent startups.
    // See: https://github.com/duckdb/duckdb/discussions/10200
    if migrations_applied {
        let checkpoint_result = conn
            .execute_batch("FORCE CHECKPOINT;")
            .context("forcing checkpoint after migrations");
        // CFG10: post-migration checkpoint failures leave WAL/schema inconsistency.
        spec_ai_otel::instrument::record_counter(
            "db.migrate.checkpoint",
            1,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if checkpoint_result.is_ok() {
                    "success"
                } else {
                    "error"
                },
            )],
        );
        checkpoint_result?;
    }

    Ok(())
}

fn current_version(conn: &Connection) -> Result<i64> {
    let mut stmt = conn.prepare("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")?;
    let v: i64 = stmt.query_row([], |row| row.get(0))?;
    Ok(v)
}

fn set_version(conn: &Connection, v: i64) -> Result<()> {
    conn.execute("INSERT INTO schema_migrations (version) VALUES (?)", [v])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_ordered_and_uniquely_versioned() {
        for pair in MIGRATIONS.windows(2) {
            assert!(pair[0].version < pair[1].version);
        }

        let mut versions: Vec<_> = MIGRATIONS
            .iter()
            .map(|migration| migration.version)
            .collect();
        versions.sort_unstable();
        versions.dedup();
        assert_eq!(versions.len(), MIGRATIONS.len());
    }

    #[test]
    fn applies_all_migrations_to_a_fresh_database() {
        let conn = Connection::open_in_memory().expect("open in-memory DuckDB");

        run(&conn).expect("apply migrations");

        let telemetry_table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM information_schema.tables
                 WHERE table_name = 'neocortex_telemetry'",
                [],
                |row| row.get(0),
            )
            .expect("inspect migration 10 schema");
        assert!(
            telemetry_table_exists,
            "migration 10 must create telemetry storage"
        );
        let mut stmt = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .expect("prepare migration history query");
        let versions: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .expect("query migration history")
            .collect::<duckdb::Result<_>>()
            .expect("read migration history");
        let expected_versions: Vec<_> = MIGRATIONS
            .iter()
            .map(|migration| migration.version)
            .collect();
        assert_eq!(versions, expected_versions);

        assert_eq!(
            current_version(&conn).expect("read schema version"),
            MIGRATIONS.last().expect("at least one migration").version
        );
        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count applied migrations");
        assert_eq!(applied, MIGRATIONS.len() as i64);
    }

    #[test]
    fn upgrades_an_existing_v7_database_without_losing_core_messages() {
        let conn = Connection::open_in_memory().expect("open in-memory DuckDB");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .expect("create migration history");
        for migration in MIGRATIONS.iter().take(7) {
            conn.execute_batch(migration.sql)
                .expect("apply initial migration");
            set_version(&conn, migration.version).expect("record initial migration");
        }
        conn.execute(
            "INSERT INTO messages (session_id, role, content) VALUES ('session', 'user', 'keep me')",
            [],
        )
        .expect("insert existing message");

        run(&conn).expect("upgrade database");

        assert_eq!(
            current_version(&conn).expect("read schema version"),
            MIGRATIONS.last().expect("at least one migration").version
        );
        let content: String = conn
            .query_row("SELECT content FROM messages", [], |row| row.get(0))
            .expect("read existing message");
        assert_eq!(content, "keep me");
        let message_id_column_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM information_schema.columns
                 WHERE table_name = 'mesh_messages' AND column_name = 'message_id'",
                [],
                |row| row.get(0),
            )
            .expect("inspect mesh message schema");
        assert!(message_id_column_exists);
    }

    #[test]
    fn upgrades_a_v9_database_with_migration_10_telemetry_storage() {
        let conn = Connection::open_in_memory().expect("open in-memory DuckDB");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .expect("create migration history");
        for migration in MIGRATIONS.iter().filter(|migration| migration.version <= 9) {
            conn.execute_batch(migration.sql)
                .expect("apply pre-telemetry migration");
            set_version(&conn, migration.version).expect("record pre-telemetry migration");
        }
        assert_eq!(current_version(&conn).expect("read initial version"), 9);

        run(&conn).expect("upgrade database with telemetry storage");
        run(&conn).expect("rerun migrations without duplicating migration 10");

        let telemetry_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM neocortex_telemetry", [], |row| {
                row.get(0)
            })
            .expect("query telemetry storage created by migration 10");
        assert_eq!(telemetry_rows, 0);
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 10",
                [],
                |row| row.get(0),
            )
            .expect("count migration 10 applications");
        assert_eq!(applied, 1);
        let telemetry_indexes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM duckdb_indexes()
                 WHERE table_name = 'neocortex_telemetry'
                 AND index_name IN ('idx_neocortex_telemetry_session_id',
                                    'idx_neocortex_telemetry_session_turn',
                                    'idx_neocortex_telemetry_created_at')",
                [],
                |row| row.get(0),
            )
            .expect("inspect migration 10 indexes");
        assert_eq!(telemetry_indexes, 3);
    }

    #[test]
    fn migrations_leave_no_indexes_for_dropped_tables() {
        let conn = Connection::open_in_memory().expect("open in-memory DuckDB");

        run(&conn).expect("apply migrations");

        let mut stmt = conn
            .prepare("SELECT index_name, table_name FROM duckdb_indexes() ORDER BY index_name")
            .expect("prepare index catalog query");
        let indexes: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("list indexes without dangling table references")
            .collect::<duckdb::Result<_>>()
            .expect("read index catalog");
        let mesh_message_indexes: Vec<_> = indexes
            .iter()
            .filter(|(_, table)| table == "mesh_messages")
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            mesh_message_indexes,
            [
                "idx_mesh_messages_message_id_unique",
                "idx_mesh_messages_status"
            ]
        );
    }

    #[test]
    fn migrated_database_file_reopens_after_restart() {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let db_path = temp_dir.path().join("restart.duckdb");
        {
            let conn = Connection::open(&db_path).expect("open database file");
            run(&conn).expect("apply migrations");
        }

        let conn = Connection::open(&db_path).expect("reopen migrated database file");
        run(&conn).expect("rerun migrations after restart");

        assert_eq!(
            current_version(&conn).expect("read schema version"),
            MIGRATIONS.last().expect("at least one migration").version
        );
    }

    #[test]
    fn rerunning_migrations_does_not_apply_them_twice() {
        let conn = Connection::open_in_memory().expect("open in-memory DuckDB");
        run(&conn).expect("apply migrations");

        run(&conn).expect("rerun migrations");

        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count applied migrations");
        assert_eq!(applied, MIGRATIONS.len() as i64);
    }

    #[test]
    fn upgrades_v18_database_so_referenced_goal_nodes_can_be_updated_and_reopened() {
        let temp_dir = tempfile::TempDir::new().expect("create temp dir");
        let db_path = temp_dir.path().join("v18_graph_fk.duckdb");

        let (goal_id, other_id, outgoing_edge_id, incoming_edge_id) = {
            let conn = Connection::open(&db_path).expect("open v18 database file");
            conn.execute_batch(
                "CREATE TABLE schema_migrations (
                    version INTEGER PRIMARY KEY,
                    applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                )",
            )
            .expect("create migration history");
            for migration in MIGRATIONS.iter().filter(|m| m.version <= 18) {
                conn.execute_batch(migration.sql)
                    .expect("apply pre-v19 migration");
                set_version(&conn, migration.version).expect("record pre-v19 migration");
            }

            let goal_id: i64 = conn
                .query_row(
                    "INSERT INTO graph_nodes (session_id, node_type, label, properties)
                     VALUES ('sess-1', 'goal', 'Goal', '{\"status\":\"pending\"}')
                     RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .expect("insert goal node");
            let other_id: i64 = conn
                .query_row(
                    "INSERT INTO graph_nodes (session_id, node_type, label, properties)
                     VALUES ('sess-1', 'tool_result', 'read_file', '{}')
                     RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .expect("insert tool node");

            let outgoing_edge_id: i64 = conn
                .query_row(
                    "INSERT INTO graph_edges (session_id, source_id, target_id, edge_type, predicate, properties, weight)
                     VALUES ('sess-1', ?, ?, 'RELATES_TO', 'uses_tool', '{\"step\":1}', 0.75)
                     RETURNING id",
                    duckdb::params![goal_id, other_id],
                    |row| row.get(0),
                )
                .expect("insert outgoing edge");
            let incoming_edge_id: i64 = conn
                .query_row(
                    "INSERT INTO graph_edges (session_id, source_id, target_id, edge_type, predicate, properties, weight)
                     VALUES ('sess-1', ?, ?, 'CAUSED_BY', 'satisfies', '{\"step\":2}', 1.0)
                     RETURNING id",
                    duckdb::params![other_id, goal_id],
                    |row| row.get(0),
                )
                .expect("insert incoming edge");

            // Confirm pre-migration v18 reproduces the DuckDB FK error on UPDATE
            // (DuckDB executes UPDATE as DELETE + INSERT when modifying an indexed
            // column such as last_modified_by, which update_graph_node always sets).
            let pre_update = conn.execute(
                "UPDATE graph_nodes
                 SET properties = '{\"status\":\"in_progress\"}',
                     vector_clock = '{\"test\":1}',
                     last_modified_by = 'test-instance',
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?",
                [goal_id],
            );
            assert!(
                pre_update.is_err(),
                "expected v18 schema to fail updating a node referenced by graph_edges"
            );

            // Apply migration 19 (and FORCE CHECKPOINT).
            run(&conn).expect("upgrade v18 database to latest");
            assert_eq!(
                current_version(&conn).expect("read schema version"),
                MIGRATIONS.last().expect("at least one migration").version
            );

            // Updating the referenced goal node (including indexed last_modified_by) now succeeds.
            conn.execute(
                "UPDATE graph_nodes
                 SET properties = '{\"status\":\"in_progress\"}',
                     vector_clock = '{\"test\":1}',
                     last_modified_by = 'test-instance',
                     updated_at = CURRENT_TIMESTAMP
                 WHERE id = ?",
                [goal_id],
            )
            .expect("update goal status after migration 19");

            (goal_id, other_id, outgoing_edge_id, incoming_edge_id)
        };

        // Reopen after checkpoint to ensure no orphaned indexes or WAL issues.
        let conn = Connection::open(&db_path).expect("reopen upgraded database");
        run(&conn).expect("rerun migrations after reopen");

        // Finalize goal status after reopen (also modifying indexed last_modified_by).
        conn.execute(
            "UPDATE graph_nodes
             SET properties = '{\"status\":\"completed\"}',
                 vector_clock = '{\"test\":2}',
                 last_modified_by = 'test-instance-2',
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?",
            [goal_id],
        )
        .expect("finalize goal status after reopen");

        let props: String = conn
            .query_row(
                "SELECT properties FROM graph_nodes WHERE id = ?",
                [goal_id],
                |row| row.get(0),
            )
            .expect("read updated goal properties");
        assert_eq!(props, r#"{"status":"completed"}"#);

        // Verify both pre-existing edges survived with original IDs and fields.
        let edge_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM graph_edges WHERE id IN (?, ?)",
                duckdb::params![outgoing_edge_id, incoming_edge_id],
                |row| row.get(0),
            )
            .expect("count preserved edges");
        assert_eq!(edge_count, 2);

        // Verify sequence continues cleanly for new inserts.
        let new_edge_id: i64 = conn
            .query_row(
                "INSERT INTO graph_edges (session_id, source_id, target_id, edge_type)
                 VALUES ('sess-1', ?, ?, 'MENTIONS')
                 RETURNING id",
                duckdb::params![goal_id, other_id],
                |row| row.get(0),
            )
            .expect("insert new edge after migration 19");
        assert!(new_edge_id > incoming_edge_id);

        // Verify all 8 graph_edges indexes exist and catalog is healthy.
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM duckdb_indexes() WHERE table_name = 'graph_edges'",
                [],
                |row| row.get(0),
            )
            .expect("count graph_edges indexes");
        assert_eq!(index_count, 8);
    }
}
