//! Transactional schema upgrades and reader compatibility.
use super::StorageError;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

fn column_exists(connection: &Connection, table: &str, column: &str) -> Result<bool, StorageError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        params![table, column],
        |row| row.get(0),
    )?)
}

/// One schema step. It runs inside the transaction that also advances
/// `PRAGMA user_version`, so a failed step leaves the previous version.
pub(super) struct Migration {
    pub(super) apply: fn(&Connection) -> Result<(), StorageError>,
    /// Lowest schema version a build must support to keep using the
    /// database after this step. An additive step (new tables or nullable
    /// columns that older code ignores) keeps 1, so older builds still open
    /// it; only a step that breaks older readers raises it.
    pub(super) min_reader_version: i64,
}

/// Ordered schema steps; step `n` (0-based) upgrades `user_version` `n` to
/// `n + 1`. Append new steps; never edit or reorder released ones.
pub(super) const MIGRATIONS: &[Migration] = &[
    Migration {
        apply: migrate_v1_baseline,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v2_settings_backups,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v3_metric_context,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v4_take_spans,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v5_dictionary_learning,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v6_decision_origin,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v7_take_route,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v8_lookup_indexes,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v9_capture_spool_imports,
        min_reader_version: 1,
    },
    Migration {
        apply: migrate_v10_standard_quiet_mode,
        min_reader_version: 1,
    },
];

/// Version 10: quiet mode became the standard processing. Every settings save
/// stored the earlier default `false`, so a stored `false` is not a choice to
/// keep; one made after this step is. The row before it is backed up.
fn migrate_v10_standard_quiet_mode(connection: &Connection) -> Result<(), StorageError> {
    const STORED_OFF: &str = "key = 'app_settings'
         AND CASE WHEN json_valid(value) THEN json_type(value, '$.quietMode') END = 'false'";
    connection.execute(
        &format!(
            "INSERT INTO settings_backups(key, value, reason, created_at)
             SELECT key, value, 'standard_quiet_mode', strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             FROM settings WHERE {STORED_OFF}"
        ),
        [],
    )?;
    connection.execute(
        &format!(
            "UPDATE settings SET value = json_set(value, '$.quietMode', json('true'))
             WHERE {STORED_OFF}"
        ),
        [],
    )?;
    Ok(())
}

fn migrate_v9_capture_spool_imports(connection: &Connection) -> Result<(), StorageError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS imported_capture_spools (
           token TEXT PRIMARY KEY NOT NULL,
           imported_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS capture_spool_state (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           epoch INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO capture_spool_state (id, epoch) VALUES (1, 0);",
    )?;
    Ok(())
}

/// Version 8: indexes for foreign-key child lookups and the metrics
/// retention purge. With `foreign_keys` on, deleting a history row looks up
/// `retry_of_id` and `dictionary_candidates.history_id` children; without
/// these indexes each deleted row scans both tables. Indexes are invisible
/// to older builds.
fn migrate_v8_lookup_indexes(connection: &Connection) -> Result<(), StorageError> {
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_history_retry_of_id ON dictation_history(retry_of_id);
         CREATE INDEX IF NOT EXISTS idx_dictionary_candidates_history_id ON dictionary_candidates(history_id);
         CREATE INDEX IF NOT EXISTS idx_metrics_created_at ON metrics(created_at);",
    )?;
    Ok(())
}

/// Version 7: additive `take_spans` columns for Smart Dictate/Edit and
/// latency analysis: the stop-to-final-transcript span, the Smart route code
/// and the shortcut presses of a take. Older rows keep them NULL (missing,
/// never zero), so `TAKE_SPAN_VERSION` is unchanged; older builds ignore them.
fn migrate_v7_take_route(connection: &Connection) -> Result<(), StorageError> {
    for (column, definition) in [
        ("stop_to_final_ms", "INTEGER"),
        ("route", "TEXT"),
        ("key_presses", "INTEGER"),
    ] {
        if !column_exists(connection, "take_spans", column)? {
            connection.execute(
                &format!("ALTER TABLE take_spans ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Version 6 (Issue #85): the origin of each confirm/reject decision, so
/// deleting learned data also forgets decisions on edit suggestions. A
/// separate step because databases already at version 5 lack the column.
/// Older builds ignore it.
fn migrate_v6_decision_origin(connection: &Connection) -> Result<(), StorageError> {
    if !column_exists(connection, "dictionary_candidate_decisions", "origin")? {
        connection.execute(
            "ALTER TABLE dictionary_candidate_decisions ADD COLUMN origin TEXT NOT NULL DEFAULT 'correction'",
            [],
        )?;
    }
    Ok(())
}

/// Version 5 (Issue #85): optional per-entry text modes (NULL = every mode)
/// and the origin of a suggestion. Older builds ignore both columns, so an
/// entry limited to some modes applies to every mode there and a learned
/// entry reads as auto-added.
fn migrate_v5_dictionary_learning(connection: &Connection) -> Result<(), StorageError> {
    if !column_exists(connection, "dictionary_entries", "modes")? {
        connection.execute("ALTER TABLE dictionary_entries ADD COLUMN modes TEXT", [])?;
    }
    if !column_exists(connection, "dictionary_candidates", "origin")? {
        connection.execute(
            "ALTER TABLE dictionary_candidates ADD COLUMN origin TEXT NOT NULL DEFAULT 'correction'",
            [],
        )?;
    }
    Ok(())
}

/// Version 4: one content-free row per recording take (spans and a terminal
/// outcome under a random take id). Kept apart from `metrics` so historical
/// summaries keep their meaning; `version` separates later record shapes.
/// Span columns are NULL when the span did not happen on that take.
///
/// The step stays readable by older builds (`min_reader_version` 1) so a
/// downgrade still starts, but their Delete all, History off and retention
/// purges do not know this table. Every open therefore reconciles it with
/// `metrics`, which those purges do clear (`metrics::reconcile_take_spans`).
fn migrate_v4_take_spans(connection: &Connection) -> Result<(), StorageError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS take_spans (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           take_id TEXT NOT NULL UNIQUE,
           version INTEGER NOT NULL,
           created_at TEXT NOT NULL,
           mode TEXT,
           outcome TEXT NOT NULL,
           stage TEXT,
           record_ready_ms INTEGER,
           model_ensure_ms INTEGER,
           audio_stop_ms INTEGER,
           live_drain_ms INTEGER,
           asr_ms INTEGER,
           shortcut_release_ms INTEGER,
           route_ms INTEGER,
           plan_ms INTEGER,
           ai_ms INTEGER,
           first_output_ms INTEGER,
           settle_ms INTEGER,
           paste_ms INTEGER,
           helper_exit_ms INTEGER,
           history_save_ms INTEGER,
           completion_job_ms INTEGER,
           stop_to_delivery_ms INTEGER,
           stop_to_next_take_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_take_spans_created_at ON take_spans(created_at);",
    )?;
    Ok(())
}

fn migrate_v3_metric_context(connection: &Connection) -> Result<(), StorageError> {
    if !column_exists(connection, "metrics", "mode")? {
        connection.execute("ALTER TABLE metrics ADD COLUMN mode TEXT", [])?;
    }
    if !column_exists(connection, "metrics", "app_category")? {
        connection.execute("ALTER TABLE metrics ADD COLUMN app_category TEXT", [])?;
    }
    Ok(())
}

/// Key in `schema_meta` holding the highest `min_reader_version` of every
/// applied step.
pub(super) const MIN_READER_VERSION_KEY: &str = "min_reader_version";

/// The compatibility marker a database declares; 1 when it has none.
pub(super) fn stored_min_reader_version(connection: &Connection) -> Result<i64, StorageError> {
    let has_meta: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        return Ok(1);
    }
    Ok(connection
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [MIN_READER_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(1))
}

/// Applies every step above the stored `user_version`, one transaction per
/// step, and records the steps' compatibility marker with it.
///
/// A database from a newer build (a higher `user_version`) is opened as is
/// when its marker says this build can still use it: no unknown step runs
/// and `user_version` is never lowered. It is refused only when the marker
/// exceeds this build's version.
pub(super) fn run_migrations(
    connection: &mut Connection,
    migrations: &[Migration],
) -> Result<(), StorageError> {
    let supported = i64::try_from(migrations.len()).unwrap_or(i64::MAX);
    loop {
        // IMMEDIATE takes the write lock before the version is read, so two
        // processes cannot both apply the same step.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == supported {
            return Ok(());
        }
        let Some(step) = usize::try_from(version)
            .ok()
            .and_then(|index| migrations.get(index))
        else {
            let min_reader_version = stored_min_reader_version(&transaction)?;
            if version < 0 || min_reader_version > supported {
                return Err(StorageError::IncompatibleSchema {
                    version,
                    min_reader_version,
                    supported,
                });
            }
            eprintln!(
                "Database schema version {version} is newer than this build's {supported}; opening it because it remains compatible with version {min_reader_version}."
            );
            return Ok(());
        };
        (step.apply)(&transaction)?;
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_meta (
               key TEXT PRIMARY KEY NOT NULL,
               value INTEGER NOT NULL
             );",
        )?;
        let min_reader_version =
            stored_min_reader_version(&transaction)?.max(step.min_reader_version);
        transaction.execute(
            "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![MIN_READER_VERSION_KEY, min_reader_version],
        )?;
        transaction.pragma_update(None, "user_version", version + 1)?;
        transaction.commit()?;
    }
}

/// Version 1: the schema as it stood before versioning. Databases from
/// earlier builds have `user_version` 0 and any earlier additive shape, so
/// every step probes and is idempotent.
fn migrate_v1_baseline(connection: &Connection) -> Result<(), StorageError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (
           key TEXT PRIMARY KEY NOT NULL,
           value TEXT NOT NULL,
           updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS dictionary_entries (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           reading TEXT NOT NULL,
           surface TEXT NOT NULL,
           category TEXT,
           aliases TEXT NOT NULL DEFAULT '[]',
           priority INTEGER NOT NULL DEFAULT 0,
           app_scope TEXT,
           source TEXT NOT NULL DEFAULT 'manual',
           created_at TEXT NOT NULL,
           updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS dictionary_candidates (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           original_span TEXT NOT NULL,
           preferred_span TEXT NOT NULL,
           confidence REAL NOT NULL,
           history_id INTEGER,
           created_at TEXT NOT NULL,
           updated_at TEXT NOT NULL,
           FOREIGN KEY(history_id) REFERENCES dictation_history(id) ON DELETE SET NULL
         );
         CREATE INDEX IF NOT EXISTS idx_dictionary_candidates_created_at ON dictionary_candidates(created_at DESC);
         CREATE TABLE IF NOT EXISTS dictionary_candidate_decisions (
           original_span TEXT NOT NULL,
           preferred_span TEXT NOT NULL,
           created_at TEXT NOT NULL,
           PRIMARY KEY(original_span, preferred_span)
         );
         CREATE TABLE IF NOT EXISTS dictation_history (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           transcript_text TEXT NOT NULL,
           processed_text TEXT,
           source_text TEXT,
           instruction_text TEXT,
           action_kind TEXT,
           search_site TEXT,
           mode TEXT NOT NULL,
           asr_provider TEXT NOT NULL,
           llm_provider TEXT,
           target_language TEXT,
           app_category TEXT,
           duration_ms INTEGER,
           latency_ms INTEGER,
           created_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_history_created_at ON dictation_history(created_at DESC);
         CREATE TABLE IF NOT EXISTS pending_audio_deletions (
           filename TEXT PRIMARY KEY NOT NULL,
           created_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS metrics (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           event_type TEXT NOT NULL,
           provider TEXT,
           duration_ms INTEGER,
           success INTEGER NOT NULL,
           error_code TEXT,
           created_at TEXT NOT NULL
         );",
    )?;
    if !column_exists(connection, "dictation_history", "target_language")? {
        connection.execute(
            "ALTER TABLE dictation_history ADD COLUMN target_language TEXT",
            [],
        )?;
    }
    for column in [
        "source_text",
        "instruction_text",
        "action_kind",
        "search_site",
        "insertion_result",
        "insertion_detail",
    ] {
        if !column_exists(connection, "dictation_history", column)? {
            connection.execute(
                &format!("ALTER TABLE dictation_history ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    for (column, definition) in [
        ("audio_filename", "TEXT"),
        ("expires_at", "TEXT"),
        (
            "retry_of_id",
            "INTEGER REFERENCES dictation_history(id) ON DELETE SET NULL",
        ),
    ] {
        if !column_exists(connection, "dictation_history", column)? {
            connection.execute(
                &format!("ALTER TABLE dictation_history ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    // A legacy/corrupt database may have shared a filename before this
    // ownership invariant existed. Preserve the oldest association and
    // clear later duplicates so the new partial unique index can migrate.
    connection.execute(
        "UPDATE dictation_history SET audio_filename = NULL
         WHERE audio_filename IS NOT NULL AND id NOT IN (
           SELECT MIN(id) FROM dictation_history
           WHERE audio_filename IS NOT NULL GROUP BY audio_filename
         )",
        [],
    )?;
    connection.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_history_audio_filename
         ON dictation_history(audio_filename) WHERE audio_filename IS NOT NULL",
        [],
    )?;
    if !column_exists(connection, "dictionary_entries", "source")? {
        connection.execute(
            "ALTER TABLE dictionary_entries ADD COLUMN source TEXT NOT NULL DEFAULT 'manual'",
            [],
        )?;
    }
    connection.execute("UPDATE dictionary_entries SET source = 'manual' WHERE source IS NULL OR source NOT IN ('manual', 'auto')", [])?;
    if !column_exists(connection, "dictionary_candidate_decisions", "created_at")? {
        // An unreleased development database may have the old table. Its
        // undated private spans cannot be retained under a time policy.
        connection.execute(
            "ALTER TABLE dictionary_candidate_decisions ADD COLUMN created_at TEXT",
            [],
        )?;
    }
    Ok(())
}

/// Version 2: raw settings rows kept before a repair rewrites them, so a
/// value this build could not read is never lost.
fn migrate_v2_settings_backups(connection: &Connection) -> Result<(), StorageError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings_backups (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           key TEXT NOT NULL,
           value TEXT NOT NULL,
           reason TEXT NOT NULL,
           created_at TEXT NOT NULL
         );",
    )?;
    Ok(())
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn a_stored_quiet_mode_default_turns_on_once() {
        for (stored, expected, backups) in [
            (
                r#"{"theme":"dark","quietMode":false,"unknown":1.50}"#,
                r#"{"theme":"dark","quietMode":true,"unknown":1.50}"#,
                1,
            ),
            (r#"{"quietMode":true}"#, r#"{"quietMode":true}"#, 0),
            (r#"{"theme":"dark"}"#, r#"{"theme":"dark"}"#, 0),
            (r#"{"quietMode":"no"}"#, r#"{"quietMode":"no"}"#, 0),
            ("{damaged", "{damaged", 0),
        ] {
            let mut connection = Connection::open_in_memory().unwrap();
            run_migrations(&mut connection, &MIGRATIONS[..9]).unwrap();
            let save = |connection: &Connection, value: &str| {
                connection
                    .execute(
                        "INSERT OR REPLACE INTO settings(key, value, updated_at)
                         VALUES ('app_settings', ?1, '2026-12-22')",
                        [value],
                    )
                    .unwrap();
            };
            let read = |connection: &Connection, sql: &str| -> String {
                connection.query_row(sql, [], |row| row.get(0)).unwrap()
            };
            const VALUE: &str = "SELECT value FROM settings WHERE key = 'app_settings'";
            save(&connection, stored);
            run_migrations(&mut connection, MIGRATIONS).unwrap();
            assert_eq!(read(&connection, VALUE), expected);
            let kept: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM settings_backups
                     WHERE reason = 'standard_quiet_mode' AND value = ?1",
                    [stored],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(kept, backups, "{stored}");
            // Turning it off afterwards is a choice and stays.
            save(&connection, r#"{"quietMode":false}"#);
            run_migrations(&mut connection, MIGRATIONS).unwrap();
            assert_eq!(read(&connection, VALUE), r#"{"quietMode":false}"#);
        }
    }

    #[test]
    fn legacy_and_text_quality_databases_gain_nullable_smart_spans_without_data_loss() {
        for prior_version in [4, 6] {
            let mut connection = Connection::open_in_memory().unwrap();
            run_migrations(&mut connection, &MIGRATIONS[..prior_version]).unwrap();
            connection.execute(
                "INSERT INTO take_spans(take_id, version, created_at, outcome) VALUES ('before', 1, '2026-11-15', 'pasted')",
                [],
            ).unwrap();
            run_migrations(&mut connection, MIGRATIONS).unwrap();
            run_migrations(&mut connection, MIGRATIONS).unwrap();
            let row: (String, Option<i64>, Option<String>, Option<i64>) = connection.query_row(
                "SELECT outcome, stop_to_final_ms, route, key_presses FROM take_spans WHERE take_id = 'before'",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).unwrap();
            assert_eq!(row, ("pasted".into(), None, None, None));
            for (table, column) in [
                ("dictionary_entries", "modes"),
                ("dictionary_candidates", "origin"),
                ("dictionary_candidate_decisions", "origin"),
            ] {
                assert!(column_exists(&connection, table, column).unwrap());
            }
            let version: i64 = connection
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, MIGRATIONS.len() as i64);
        }
    }
}
