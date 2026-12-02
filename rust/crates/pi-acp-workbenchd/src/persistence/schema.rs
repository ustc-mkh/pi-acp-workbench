//! Connection creation and schema initialization run only on the DB OS thread.
use super::{database::StoreError, format};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

const SCHEMA: &str = include_str!("schema.sql");
const TABLES: &[&str] = &[
    "turn_outcomes",
    "history_clear_jobs",
    "history_clear_targets",
    "archive_roots",
    "store_meta",
    "removed_sessions",
    "sessions",
    "session_metadata",
    "naming_settings",
    "model_settings",
    "provider_preferences",
    "usage_facts",
    "turn_diffs",
    "contents",
    "entries",
    "session_entries",
    "tools",
    "operations",
    "deliveries",
    "delivery_entries",
    "telegram_meta",
    "telegram_bindings",
    "telegram_topic_preferences",
    "telegram_history_cursors",
    "telegram_prompt_attempts",
    "telegram_turn_receipts",
    "telegram_history_exports",
    "telegram_inbox",
    "telegram_callbacks",
    "telegram_effects",
];

pub(super) fn open(root: &Path) -> Result<Connection, StoreError> {
    let initializing = format::prepare_database(root)?;
    let path = root.join("workbench.sqlite3");
    for name in [
        "workbench.sqlite3",
        "workbench.sqlite3-wal",
        "workbench.sqlite3-shm",
        "workbench.sqlite3-journal",
    ] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(meta) if !meta.is_file() => {
                return Err(StoreError::Invalid("database files must be regular"))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if initializing && !path.try_exists()? {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?
            .sync_all()?;
    }
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != 3 {
        let count: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if !initializing || version != 0 || count != 0 {
            return Err(StoreError::Invalid(
                "unsupported or incomplete database schema",
            ));
        }
    }
    connection.busy_timeout(Duration::from_millis(5000))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    if version == 0 {
        let tx = connection.transaction()?;
        tx.execute_batch(SCHEMA)?;
        crate::diagnostics::sqlite_commit(tx)?;
    }
    let journal: String = connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    let synchronous: u32 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    let foreign_keys: u32 =
        connection.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    let busy: u32 = connection.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if journal != "wal" || synchronous != 2 || foreign_keys != 1 || busy != 5000 || version != 3 {
        return Err(StoreError::Invalid(
            "required SQLite PRAGMA was not applied",
        ));
    }
    for name in TABLES {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::Invalid("required database table is missing"));
        }
    }
    connection
        .prepare("SELECT bot_id,chat,thread,notifications,silent FROM telegram_topic_preferences LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported Telegram preferences schema"))?;
    connection
        .prepare(
            "SELECT delivery_id,bot_id,chat,thread,session FROM telegram_turn_receipts LIMIT 0",
        )
        .map_err(|_| StoreError::Invalid("unsupported Telegram turn receipt schema"))?;
    for statement in [
        "SELECT session,title,source,attempted FROM session_metadata LIMIT 0",
        "SELECT policy,model FROM naming_settings WHERE id=1",
        "SELECT harness,config_json FROM provider_preferences LIMIT 0",
        "SELECT harness,model,hidden,price,default_price,context_window FROM model_settings LIMIT 0",
        "SELECT id,session,session_number,harness,model,kind,occurred_at,input,output,cache_read,cache_write,source FROM usage_facts LIMIT 0",
    ] {
        connection.prepare(statement).map_err(|_|StoreError::Invalid("unsupported management schema"))?;
    }
    connection
        .prepare("SELECT session,turn,diff_json FROM turn_diffs LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported turn diff schema"))?;
    connection
        .prepare("SELECT activity_seq FROM sessions LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported activity-order schema"))?;
    connection
        .prepare("SELECT value FROM store_meta WHERE key='activity_seq'")
        .map_err(|_| StoreError::Invalid("unsupported activity sequence"))?;
    connection
        .prepare("SELECT export_id,delivery_id FROM telegram_history_exports LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported Telegram history export schema"))?;
    connection
        .prepare("SELECT bot_id,chat,thread,session,last_seq FROM telegram_history_cursors LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported Telegram history schema"))?;
    connection
        .prepare("SELECT action_kind FROM telegram_callbacks LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported Telegram callback schema"))?;
    connection
        .prepare("SELECT bot_id,update_id,operation FROM telegram_prompt_attempts LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported Telegram queue schema"))?;
    // No migration or format guessing for pre-release v3 roots lacking the
    // immutable image descriptor. Such roots must be recreated explicitly.
    connection
        .prepare("SELECT image_ref_json FROM contents LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported contents schema"))?;
    let delivery_index_sql: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='index' AND name='deliveries_topic_order'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if delivery_index_sql.as_deref() != Some("CREATE INDEX deliveries_topic_order ON deliveries(target_key, status, order_seq) WHERE status='Pending'")
    {
        return Err(StoreError::Invalid("unsupported delivery index"));
    }
    connection
        .prepare("SELECT revision FROM deliveries LIMIT 0")
        .map_err(|_| StoreError::Invalid("unsupported delivery schema"))?;
    let inbox_index = connection
        .prepare("PRAGMA index_info(telegram_inbox_pending)")?
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<Result<Vec<_>, _>>()?;
    if inbox_index != ["bot_id", "status", "update_id"] {
        return Err(StoreError::Invalid("unsupported Telegram inbox index"));
    }
    let integrity: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(StoreError::Invalid("SQLite quick_check failed"));
    }
    if connection.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StoreError::Invalid("SQLite foreign key integrity failed"));
    }
    // Additive settings upgrade only after validating the complete existing v3 root.
    // Old overrides remain untouched; no journal/history migration or replay.
    let columns = connection
        .prepare("PRAGMA table_info(model_settings)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    let projection_version: u32 =
        connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let projection_tables:u32=connection.query_row("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('model_context_clock','model_context_intents')",[],|r|r.get(0))?;
    if ![0, 1346978609].contains(&projection_version)
        || projection_tables == 1
        || (projection_version == 1346978609 && projection_tables != 2)
    {
        return Err(StoreError::Invalid(
            "incomplete model context projection schema",
        ));
    }
    if projection_tables == 2 {
        connection.prepare(
            "SELECT model,revision,context_window,state,error FROM model_context_intents LIMIT 0",
        )?;
        let clock: i64 = connection.query_row(
            "SELECT revision FROM model_context_clock WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        let latest: i64 = connection.query_row(
            "SELECT COALESCE(max(revision),0) FROM model_context_intents",
            [],
            |r| r.get(0),
        )?;
        if clock < latest {
            return Err(StoreError::Invalid("model context revision regressed"));
        }
    }
    let needs_multiplier = !columns.iter().any(|c| c == "price_multiplier");
    let needs_context = !columns.iter().any(|c| c == "context_override");
    let needs_catalogue = !connection
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='pi_model_catalogue'")?
        .exists([])?;
    if projection_version != 1346978609 || needs_multiplier || needs_context || needs_catalogue {
        let tx = connection.transaction()?;
        if needs_catalogue {
            tx.execute_batch(
                "CREATE TABLE pi_model_catalogue (
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    models_json TEXT NOT NULL CHECK(json_valid(models_json) AND json_type(models_json)='array')
                ) STRICT",
            )?;
        }
        if needs_multiplier {
            tx.execute_batch("ALTER TABLE model_settings ADD COLUMN price_multiplier REAL NOT NULL DEFAULT 1 CHECK(price_multiplier >= 0 AND price_multiplier <= 1000000)")?;
        }
        if needs_context {
            tx.execute_batch("ALTER TABLE model_settings ADD COLUMN context_override INTEGER CHECK(context_override IS NULL OR (context_override > 0 AND context_override <= 100000000))")?;
        }
        if projection_tables == 0 {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS model_context_clock (\n    id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL CHECK(revision BETWEEN 0 AND 9007199254740991)\n) STRICT;\nINSERT OR IGNORE INTO model_context_clock VALUES(1,0);\nCREATE TABLE IF NOT EXISTS model_context_intents (\n    model TEXT PRIMARY KEY CHECK(length(model) BETWEEN 1 AND 300),\n    revision INTEGER NOT NULL UNIQUE CHECK(revision BETWEEN 1 AND 9007199254740991),\n    context_window INTEGER CHECK(context_window IS NULL OR (context_window > 0 AND context_window <= 100000000)),\n    state TEXT NOT NULL CHECK(state IN ('pending','applied')), error TEXT\n) STRICT;\n")?;
        }
        tx.pragma_update(None, "application_id", 1346978609u32)?;
        crate::diagnostics::sqlite_commit(tx)?;
    }
    // Preserve the final display name in the existing durable removal marker.
    // Older validated roots get a nullable column; already lost names remain unknown.
    if !connection
        .prepare("SELECT 1 FROM pragma_table_info('removed_sessions') WHERE name='title'")?
        .exists([])?
    {
        let tx = connection.transaction()?;
        tx.execute_batch("ALTER TABLE removed_sessions ADD COLUMN title TEXT CHECK(title IS NULL OR length(title)<=320)")?;
        crate::diagnostics::sqlite_commit(tx)?;
    }
    expand_session_harness(&mut connection)?;
    if initializing {
        format::complete_database(root)?;
    }
    Ok(connection)
}

/// SQLite requires a table rebuild to widen a CHECK constraint. The startup
/// lease excludes other writers. Disable cascading deletes during the swap,
/// then verify all references before committing.
fn expand_session_harness(connection: &mut Connection) -> Result<(), StoreError> {
    let ddl: String = connection.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='sessions'",
        [],
        |r| r.get(0),
    )?;
    if ddl.contains("CHECK (harness IN ('Pi', 'Codex', 'Claude', 'Antigravity'))") {
        return Ok(());
    }
    // Only rewrite the known legacy table. Refuse an unfamiliar layout before
    // a copy could discard extra columns or constraints.
    let sessions = SCHEMA
        .split(';')
        .map(str::trim)
        .find(|statement| statement.starts_with("CREATE TABLE sessions ("))
        .expect("sessions table in bundled schema");
    if ddl != sessions.replace(", 'Antigravity'", "") {
        return Err(StoreError::Invalid(
            "unsupported session harness constraint",
        ));
    }
    connection.pragma_update(None, "foreign_keys", false)?;
    let tx = connection.transaction()?;
    // Preserve any additional indexes or triggers owned by the sessions table.
    // Implicit primary-key and unique indexes come from its CREATE TABLE.
    let objects = tx.prepare("SELECT sql FROM sqlite_schema WHERE tbl_name='sessions' AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY type,name")?
        .query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    tx.execute(
        &sessions.replacen("TABLE sessions", "TABLE sessions_new", 1),
        [],
    )?;
    tx.execute_batch(
        "INSERT INTO sessions_new SELECT * FROM sessions;
         DROP TABLE sessions;
         ALTER TABLE sessions_new RENAME TO sessions;",
    )?;
    for sql in objects {
        tx.execute(&sql, [])?;
    }
    if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StoreError::Invalid(
            "session harness upgrade failed foreign key check",
        ));
    }
    crate::diagnostics::sqlite_commit(tx)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

/// Readers never initialize schema, change journal mode or run maintenance.
pub(super) fn open_reader(root: &Path) -> Result<Connection, StoreError> {
    let connection = Connection::open_with_flags(
        root.join("workbench.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(5000))?;
    connection.pragma_update(None, "query_only", true)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != 3 {
        return Err(StoreError::Invalid("unsupported readonly schema"));
    }
    Ok(connection)
}
