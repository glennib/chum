//! ClickHouse-side bookkeeping: the table that records which migrations have
//! been applied.
//!
//! # Engine choice: plain `MergeTree`
//!
//! The bookkeeping table must be durable, deletable (for `revert`), and — for a
//! general tool — work unchanged on a managed/clustered ClickHouse. That last
//! requirement is what decides the engine:
//!
//! * `Memory` is ruled out — applied state must survive a restart.
//! * `TinyLog` / `Log` / `StripeLog` are ruled out — they support no mutations
//!   (so no `DELETE` for revert), no replication, and a `Replicated` database
//!   rejects or fails to replicate them. (golang-migrate uses `TinyLog`, which
//!   is exactly why it needs an `x-migrations-table-engine=MergeTree` override
//!   on managed clusters.)
//! * `EmbeddedRocksDB` is node-local; `KeeperMap` needs Keeper configured.
//!
//! Plain `MergeTree` is durable, supports lightweight `DELETE`, and on a
//! `Replicated` database is auto-promoted to `ReplicatedMergeTree` — so the
//! *same* DDL gives consistent, replicated bookkeeping on a local single node
//! and on a managed cluster. (A non-`Replicated` cluster wanting an explicit
//! `ReplicatedMergeTree` + `ON CLUSTER` would need a configurable engine; that
//! is deliberately out of scope for the single-node-first v1.)
//!
//! Within the family we use plain `MergeTree` rather than `ReplacingMergeTree`:
//! an **append-only** table read with `argMax(col, seq)` (where `seq` is a
//! server-assigned nanosecond counter) is correct regardless of merge timing
//! (no `FINAL` needed), avoids the tie-ambiguity of a version column when the
//! dirty and success markers land in the same millisecond, and keeps a full
//! audit trail of every apply / revert / force attempt.
//!
//! Apply flow for one migration (each statement is its own HTTP request, since
//! ClickHouse executes one statement per request):
//!
//! 1. append a `success = false` marker (the version is now *dirty*),
//! 2. run each split statement,
//! 3. append a `success = true` marker with the elapsed time.
//!
//! If step 2 fails partway, the latest marker stays `success = false` and the
//! version reads as dirty until resolved with `chum reset` or `chum force`.
//!
//! # Upgrading a table an older chum created
//!
//! [`ensure_table`] creates the current schema, but `CREATE TABLE IF NOT
//! EXISTS` leaves a table an older chum created as it was. Each release so far
//! has only added columns:
//!
//! | chum           | columns added                                |
//! |----------------|----------------------------------------------|
//! | 0.1.0 – 0.2.5  | `version` … `seq` (the base schema)          |
//! | 0.3.0 – 0.5.0  | `vars`                                       |
//! | after 0.5.0    | `unset`, `records_unsets`                    |
//!
//! [`upgrade_table`] adds whichever of [`ADDED_COLUMNS`] are missing, so it
//! brings a table from any of these up to date; read-only commands read a
//! missing column as its default instead (see [`list_applied`]). An older chum
//! keeps writing to the upgraded table, since it names its columns on insert
//! and select; its rows get each added column's
//! default.
//!
//! `records_unsets` tells a row with no unsets apart from a row written before
//! unsets were recorded: it is `false` for every row an older chum wrote,
//! before or after the upgrade, and `true` for every row this chum writes.
//!
//! The table's comment declares its format (`chum bookkeeping format 1`),
//! which only changes for a change an older chum can't follow; see [`FORMAT`].
//! The upgrade sets it on a table an older chum created. Before reading or
//! writing, every command checks the declared format and the columns' types.
//!
//! # Cross-replica consistency
//!
//! The append-only + `argMax` design above makes a read correct regardless of
//! *merge timing within a node*. It does **not**, on its own, guarantee
//! *read-after-write across replicas*: on a managed/`Replicated` cluster behind
//! a load-balanced endpoint, a later command can be routed to a replica that
//! has not yet replicated an earlier command's write, making chum re-apply a
//! migration or misreport state. That guarantee comes from a bundle of session
//! settings (opt-in via `--strict-consistency`) applied client-wide where the
//! client is built (see `build_client` in the `chum` binary), not from anything
//! in this module. The bundle is **off by default** because its `insert_quorum`
//! settings were found to hang every bookkeeping `INSERT` against the Aiven
//! cluster (the `INSERT` blocks until `insert_quorum_timeout`):
//!
//! * `insert_quorum=auto` + `insert_quorum_parallel=0` +
//!   `select_sequential_consistency=1` — the INSERT waits for a majority of
//!   replicas and the SELECT refuses to read behind it (the three are a single
//!   bundle; sequential consistency is inert without non-parallel quorum);
//! * `lightweight_deletes_sync=2` — the revert `DELETE` waits for all replicas;
//! * `async_insert=0` + `wait_end_of_query=1` — the bookkeeping insert is never
//!   server-buffered and the HTTP response waits until it is committed.
//!
//! None of this requires a table-DDL or cluster-config change: the bookkeeping
//! table being `ReplicatedMergeTree` is supplied automatically by the
//! `Replicated` database engine (the reason for the plain-`MergeTree` choice
//! above). These settings are inert no-ops on a single node; their
//! cross-replica behavior is documented but not yet exercised against the Aiven
//! cluster.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::error::ChumError;
use crate::error::Result;
use crate::migration::AppliedMigration;
use crate::migration::Migration;

/// Where chum keeps its bookkeeping: the dedicated database plus the table
/// within it. Every bookkeeping statement is fully-qualified as
/// `<database>.<table>`, so bookkeeping never depends on the *app* database
/// (the connection's session default) existing — a migration is free to create
/// its own database.
///
/// Both identifiers are validated at construction ([`Bookkeeping::new`]) since
/// they are interpolated into SQL directly, not bound as query parameters.
#[derive(Debug, Clone)]
pub struct Bookkeeping {
    database: String,
    table: String,
}

impl Bookkeeping {
    /// Build a bookkeeping target, validating both identifiers.
    ///
    /// # Errors
    ///
    /// Returns [`ChumError::Source`] if either identifier is not a bare
    /// `[A-Za-z0-9_]` SQL identifier.
    pub fn new(database: impl Into<String>, table: impl Into<String>) -> Result<Self> {
        let database = database.into();
        let table = table.into();
        validate_ident(&database, "bookkeeping database")?;
        validate_ident(&table, "bookkeeping table")?;
        Ok(Self { database, table })
    }

    /// The bookkeeping database name.
    #[must_use]
    pub fn database(&self) -> &str {
        &self.database
    }

    /// The bookkeeping table name (unqualified).
    #[must_use]
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The fully-qualified `<database>.<table>` reference used in SQL.
    #[must_use]
    fn qualified(&self) -> String {
        format!("{}.{}", self.database, self.table)
    }
}

/// Validate that `ident` is a bare SQL identifier.
///
/// Database and table names cannot be bound as query parameters, so they are
/// interpolated into SQL directly; this guards against injection. `kind` names
/// the identifier in the error message (e.g. `"bookkeeping table"`).
fn validate_ident(ident: &str, kind: &str) -> Result<()> {
    let ok = !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(ChumError::Source(format!(
            "invalid {kind} name {ident:?}: expected [A-Za-z0-9_]"
        )))
    }
}

/// Row shape read back from the bookkeeping table. Fields are read by
/// position, so the [`ADDED_COLUMNS`] come last, in their order.
#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct AppliedRow {
    version: i64,
    description: String,
    checksum: String,
    execution_ms: u64,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    applied_at: chrono::DateTime<chrono::Utc>,
    success: bool,
    succeeded_before: bool,
    vars: Vec<(String, String)>,
    unset: Vec<String>,
    records_unsets: bool,
}

/// Create the bookkeeping database if it does not already exist.
///
/// This runs before [`ensure_table`] so the fully-qualified bookkeeping table
/// has a database to live in. Like the table, it is chum's own object and is
/// created idempotently on every run (unlike user migrations, which
/// deliberately omit `IF NOT EXISTS`). It never depends on the app database, so
/// a migration is free to create its own.
///
/// ClickHouse checks the `CREATE DATABASE` grant even when `IF NOT EXISTS`
/// would make the statement a no-op, so it is only issued when the database is
/// missing: a user granted just a pre-created bookkeeping database can migrate.
///
/// # Errors
///
/// Returns [`ChumError::ClickHouse`] if the query or the DDL fails.
pub async fn ensure_database(client: &clickhouse::Client, bookkeeping: &Bookkeeping) -> Result<()> {
    let existing: u64 = client
        .query("SELECT count() FROM system.databases WHERE name = ?")
        .bind(&bookkeeping.database)
        .fetch_one()
        .await?;
    if existing == 0 {
        let ddl = format!("CREATE DATABASE IF NOT EXISTS {}", bookkeeping.database);
        client.query(&ddl).execute().await?;
    }
    Ok(())
}

/// A column of the bookkeeping table.
struct Column {
    name: &'static str,
    /// The type, spelled as `system.columns` reports it.
    ty: &'static str,
    /// The `DEFAULT` expression, if the column has one.
    default: Option<&'static str>,
}

impl Column {
    const fn new(name: &'static str, ty: &'static str) -> Self {
        Self {
            name,
            ty,
            default: None,
        }
    }

    const fn with_default(self, default: &'static str) -> Self {
        Self {
            default: Some(default),
            ..self
        }
    }

    /// The column's definition in `CREATE TABLE` and `ADD COLUMN`.
    fn definition(&self) -> String {
        match self.default {
            Some(default) => format!("{} {} DEFAULT {default}", self.name, self.ty),
            None => format!("{} {}", self.name, self.ty),
        }
    }

    /// What a row reads for the column in a table that lacks it: the value an
    /// older chum's inserts get once the column is added, so a row reads the
    /// same before and after the upgrade.
    fn missing_value(&self) -> String {
        match self.default {
            Some(default) => format!("CAST({default}, '{}')", self.ty),
            None => format!("defaultValueOfTypeName('{}')", self.ty),
        }
    }
}

/// The columns of the table chum 0.1.0 created, which every bookkeeping table
/// has.
const BASE_COLUMNS: [Column; 7] = [
    Column::new("version", "Int64"),
    Column::new("description", "String"),
    Column::new("checksum", "String"),
    Column::new("execution_ms", "UInt64"),
    Column::new("success", "Bool"),
    Column::new("applied_at", "DateTime64(3, 'UTC')").with_default("now64(3)"),
    Column::new("seq", "UInt64"),
];

/// The columns added since chum 0.1.0, oldest first: `vars` (the recorded
/// variable values), `unset` (the `this.*` names a version was applied
/// without) and `records_unsets` (whether the row fills `unset`).
///
/// A new column goes at the end, with a `DEFAULT` that is right for the rows an
/// older chum keeps writing without it, and in [`AppliedRow`] at the same
/// position. [`ensure_table`], [`upgrade_statements`] and [`list_applied`]
/// follow from this list.
const ADDED_COLUMNS: [Column; 3] = [
    Column::new("vars", "Map(String, String)"),
    Column::new("unset", "Array(String)"),
    Column::new("records_unsets", "Bool").with_default("false"),
];

/// The bookkeeping format this chum reads and writes, declared in the table's
/// comment ([`format_comment`]).
///
/// Adding a column doesn't change it. Bump it only for a change an older chum
/// would read or write wrongly: every chum after 0.5 refuses a table that
/// declares a format newer than its own. chum 0.5 and earlier don't read the
/// comment, so such a change must still assume they may write to the table.
const FORMAT: u32 = 1;

const FORMAT_COMMENT_PREFIX: &str = "chum bookkeeping format ";

/// The table comment that declares [`FORMAT`].
fn format_comment() -> String {
    format!("{FORMAT_COMMENT_PREFIX}{FORMAT}")
}

/// Create the bookkeeping table if it does not already exist.
///
/// Unlike user migrations (which deliberately omit `IF NOT EXISTS`), this is
/// chum's internal table and is created idempotently on every run. The table is
/// fully-qualified to the bookkeeping database, so [`ensure_database`] must run
/// first. A table an older chum created is left as it was; see
/// [`upgrade_table`].
///
/// ClickHouse checks the `CREATE TABLE` grant even when `IF NOT EXISTS` would
/// make the statement a no-op, so it is only issued when the table is missing:
/// a user granted just `SELECT` and `INSERT` on a pre-created bookkeeping
/// table can migrate.
///
/// # Errors
///
/// Returns [`ChumError::ClickHouse`] if the query or the DDL fails.
pub async fn ensure_table(client: &clickhouse::Client, bookkeeping: &Bookkeeping) -> Result<()> {
    let existing: u64 = client
        .query("SELECT count() FROM system.tables WHERE database = ? AND name = ?")
        .bind(&bookkeeping.database)
        .bind(&bookkeeping.table)
        .fetch_one()
        .await?;
    if existing > 0 {
        return Ok(());
    }
    let columns: Vec<String> = BASE_COLUMNS
        .iter()
        .chain(&ADDED_COLUMNS)
        .map(Column::definition)
        .collect();
    let ddl = format!(
        "CREATE TABLE IF NOT EXISTS {} ({}) ENGINE = MergeTree ORDER BY (version, seq) \
         COMMENT '{}'",
        bookkeeping.qualified(),
        columns.join(", "),
        format_comment()
    );
    client.query(&ddl).execute().await?;
    Ok(())
}

/// The statements that add every column in [`ADDED_COLUMNS`] to a bookkeeping
/// table created by an older chum and declare [`FORMAT`] in its comment, in
/// the order to run them. They are idempotent, so they upgrade a table missing
/// any subset of the columns.
///
/// Each is its own `ALTER`, since a `Replicated` database refuses one that
/// mixes replicated changes (`ADD COLUMN`) with non-replicated ones (`MODIFY
/// COMMENT`).
#[must_use]
pub fn upgrade_statements(bookkeeping: &Bookkeeping) -> Vec<String> {
    let adds: Vec<String> = ADDED_COLUMNS
        .iter()
        .map(|c| format!("ADD COLUMN IF NOT EXISTS {}", c.definition()))
        .collect();
    vec![
        format!(
            "ALTER TABLE {} {}",
            bookkeeping.qualified(),
            adds.join(", ")
        ),
        format!(
            "ALTER TABLE {} MODIFY COMMENT '{}'",
            bookkeeping.qualified(),
            format_comment()
        ),
    ]
}

/// The [`upgrade_statements`] as one script, separated by `; `.
#[must_use]
pub fn upgrade_statement(bookkeeping: &Bookkeeping) -> String {
    upgrade_statements(bookkeeping).join("; ")
}

/// What [`inspect`] found in a bookkeeping table that passed its checks.
#[derive(Debug, Default)]
struct Inspection {
    /// Which of [`ADDED_COLUMNS`] the table has.
    added: BTreeSet<String>,
    /// Whether the table's comment declares a format; see [`FORMAT`].
    marked: bool,
}

/// Check the bookkeeping table's declared format and its columns.
///
/// A table that doesn't exist passes, so the query that needs it reports that.
async fn inspect(client: &clickhouse::Client, bookkeeping: &Bookkeeping) -> Result<Inspection> {
    let comment: Option<String> = client
        .query("SELECT comment FROM system.tables WHERE database = ? AND name = ?")
        .bind(bookkeeping.database())
        .bind(bookkeeping.table())
        .fetch_optional()
        .await?;
    let Some(comment) = comment else {
        return Ok(Inspection::default());
    };
    let format = declared_format(bookkeeping, &comment)?;
    if let Some(format) = format
        && format > FORMAT
    {
        return Err(ChumError::BookkeepingTooNew {
            table: bookkeeping.qualified(),
            format,
            supported: FORMAT,
        });
    }
    let columns: Vec<(String, String)> = client
        .query("SELECT name, type FROM system.columns WHERE database = ? AND table = ?")
        .bind(bookkeeping.database())
        .bind(bookkeeping.table())
        .fetch_all()
        .await?;
    Ok(Inspection {
        added: check_columns(bookkeeping, &columns.into_iter().collect())?,
        marked: format.is_some(),
    })
}

/// The format a table's comment declares, or `None` for an empty comment: a
/// table chum 0.5 or earlier created and no later chum has written to yet.
fn declared_format(bookkeeping: &Bookkeeping, comment: &str) -> Result<Option<u32>> {
    if comment.is_empty() {
        return Ok(None);
    }
    match comment
        .strip_prefix(FORMAT_COMMENT_PREFIX)
        .and_then(|n| n.parse().ok())
    {
        Some(format) => Ok(Some(format)),
        None => Err(ChumError::BookkeepingSchema {
            table: bookkeeping.qualified(),
            problems: vec![format!(
                "the table comment {comment:?} is not chum's `{FORMAT_COMMENT_PREFIX}<n>`"
            )],
        }),
    }
}

/// Check `actual` (column name to type) against the columns chum knows: every
/// one of [`BASE_COLUMNS`] must be there, and each known column must have its
/// type. Other columns are allowed, since a newer chum may have added them.
/// Returns which of [`ADDED_COLUMNS`] the table has.
fn check_columns(
    bookkeeping: &Bookkeeping,
    actual: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>> {
    let mut problems = Vec::new();
    for column in &BASE_COLUMNS {
        if !actual.contains_key(column.name) {
            problems.push(format!("column `{}` is missing", column.name));
        }
    }
    for column in BASE_COLUMNS.iter().chain(&ADDED_COLUMNS) {
        if let Some(ty) = actual.get(column.name)
            && ty != column.ty
        {
            problems.push(format!(
                "column `{}` is `{ty}`, expected `{}`",
                column.name, column.ty
            ));
        }
    }
    if !problems.is_empty() {
        return Err(ChumError::BookkeepingSchema {
            table: bookkeeping.qualified(),
            problems,
        });
    }
    Ok(ADDED_COLUMNS
        .iter()
        .filter(|c| actual.contains_key(c.name))
        .map(|c| c.name.to_owned())
        .collect())
}

/// Whether the bookkeeping table has the `vars` column.
///
/// # Errors
///
/// Returns [`ChumError::BookkeepingTooNew`] for a table a newer chum declared
/// a newer format for, [`ChumError::BookkeepingSchema`] if a column is missing
/// or mistyped, or [`ChumError::ClickHouse`] if the query fails.
pub async fn has_vars_column(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
) -> Result<bool> {
    Ok(inspect(client, bookkeeping).await?.added.contains("vars"))
}

/// Whether the bookkeeping table has the `unset` column.
///
/// # Errors
///
/// Returns [`ChumError::BookkeepingTooNew`] for a table a newer chum declared
/// a newer format for, [`ChumError::BookkeepingSchema`] if a column is missing
/// or mistyped, or [`ChumError::ClickHouse`] if the query fails.
pub async fn has_unset_column(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
) -> Result<bool> {
    Ok(inspect(client, bookkeeping).await?.added.contains("unset"))
}

/// Add the columns in [`ADDED_COLUMNS`] to a bookkeeping table that lacks any
/// of them and declare [`FORMAT`] in its comment, returning the statements
/// that were run, separated by `; `, or `None` when the table was already up
/// to date.
///
/// Only commands that write bookkeeping rows call this; read-only commands
/// read a missing column as empty (see [`list_applied`]), so inspecting a
/// database never alters it. The change is additive: an older chum names its
/// columns on insert and select, so it keeps working against the upgraded
/// table.
///
/// # Errors
///
/// Returns [`ChumError::BookkeepingTooNew`] for a table a newer chum declared
/// a newer format for, [`ChumError::BookkeepingSchema`] if a column is missing
/// or mistyped, [`ChumError::BookkeepingUpgrade`], carrying the refused
/// statement and those after it, if an `ALTER` is refused, or
/// [`ChumError::ClickHouse`] if the lookup fails.
pub async fn upgrade_table(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
) -> Result<Option<String>> {
    let found = inspect(client, bookkeeping).await?;
    if found.marked && ADDED_COLUMNS.iter().all(|c| found.added.contains(c.name)) {
        return Ok(None);
    }
    let statements = upgrade_statements(bookkeeping);
    for (i, statement) in statements.iter().enumerate() {
        client.query(statement).execute().await.map_err(|source| {
            ChumError::BookkeepingUpgrade {
                statement: statements[i..].join("; "),
                source,
            }
        })?;
    }
    Ok(Some(statements.join("; ")))
}

/// Return the latest recorded state of each version, ordered ascending.
///
/// A table without the `vars` or `unset` column reads every version's values
/// or unset names as empty, and one without `records_unsets` reads it as
/// `false`, the value an older chum's rows get. An unset name reads as a
/// `None` value.
///
/// A dirty version with an earlier `success = true` marker reads as
/// [`reverting`](AppliedMigration::reverting): only a revert appends a `false`
/// marker after a `true` one, since `run` only applies versions with no rows.
///
/// # Errors
///
/// Returns [`ChumError::BookkeepingTooNew`] for a table a newer chum declared
/// a newer format for, [`ChumError::BookkeepingSchema`] if a column is missing
/// or mistyped, or [`ChumError::ClickHouse`] if the query fails.
pub async fn list_applied(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
) -> Result<Vec<AppliedMigration>> {
    let table = bookkeeping.qualified();
    let present = inspect(client, bookkeeping).await?.added;
    let added: Vec<String> = ADDED_COLUMNS
        .iter()
        .map(|c| {
            let value = if present.contains(c.name) {
                format!("argMax({}, seq)", c.name)
            } else {
                c.missing_value()
            };
            format!("{value} AS {}", c.name)
        })
        .collect();
    let added = added.join(",\n                ");
    // `bk.success` names the column: a bare `success` inside `max` resolves to
    // the `argMax` alias, which ClickHouse rejects as a nested aggregate.
    let sql = format!(
        "SELECT version,
                argMax(description, seq)  AS description,
                argMax(checksum, seq)     AS checksum,
                argMax(execution_ms, seq) AS execution_ms,
                argMax(applied_at, seq)   AS applied_at,
                argMax(success, seq)      AS success,
                max(bk.success)           AS succeeded_before,
                {added}
         FROM {table} AS bk
         GROUP BY version
         ORDER BY version"
    );
    let rows = client.query(&sql).fetch_all::<AppliedRow>().await?;
    Ok(rows
        .into_iter()
        .map(|r| AppliedMigration {
            version: r.version,
            description: r.description,
            checksum: r.checksum,
            execution_ms: r.execution_ms,
            applied_at: r.applied_at,
            success: r.success,
            reverting: !r.success && r.succeeded_before,
            vars: r
                .vars
                .into_iter()
                .map(|(k, v)| (k, Some(v)))
                .chain(r.unset.into_iter().map(|k| (k, None)))
                .collect(),
            records_unsets: r.records_unsets,
        })
        .collect())
}

/// Append a marker row recording an apply attempt or completion of
/// `migration`, with the variables it used: values in `vars`, and the names
/// it was applied without (`None`) in `unset`.
///
/// `applied_at` falls back to its `DEFAULT now64(3)`; `seq` is a server-side
/// nanosecond counter so the latest marker per version is unambiguous. The
/// table must have every column in [`ADDED_COLUMNS`] (see [`upgrade_table`]).
///
/// # Errors
///
/// Returns [`ChumError::ClickHouse`] if the insert fails.
pub async fn record(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
    migration: &Migration,
    execution_ms: u64,
    success: bool,
    vars: &BTreeMap<String, Option<String>>,
) -> Result<()> {
    let marker = Marker {
        version: migration.version,
        description: &migration.description,
        checksum: &migration.checksum,
        execution_ms,
        success,
        vars,
        records_unsets: true,
    };
    insert_marker(client, bookkeeping, &marker).await
}

/// Append a `success = false` marker for an applied version that is about to
/// be reverted, so it reads as dirty if the revert fails partway. The marker
/// repeats what `applied` recorded, so a later `force` restores it as applied.
///
/// # Errors
///
/// Returns [`ChumError::ClickHouse`] if the insert fails.
pub(crate) async fn record_revert_started(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
    applied: &AppliedMigration,
) -> Result<()> {
    let marker = Marker {
        version: applied.version,
        description: &applied.description,
        checksum: &applied.checksum,
        execution_ms: 0,
        success: false,
        vars: &applied.vars,
        records_unsets: applied.records_unsets,
    };
    insert_marker(client, bookkeeping, &marker).await
}

/// One bookkeeping row to append.
struct Marker<'a> {
    version: i64,
    description: &'a str,
    checksum: &'a str,
    execution_ms: u64,
    success: bool,
    vars: &'a BTreeMap<String, Option<String>>,
    /// Whether `vars` lists every name the version was applied without; see
    /// [`AppliedMigration::records_unsets`].
    records_unsets: bool,
}

async fn insert_marker(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
    marker: &Marker<'_>,
) -> Result<()> {
    let table = bookkeeping.qualified();
    let sql = format!(
        "INSERT INTO {table}
             (version, description, checksum, execution_ms, success, seq, vars, unset,
              records_unsets)
         SELECT ?, ?, ?, ?, ?, toUnixTimestamp64Nano(now64(9)),
                CAST(mapFromArrays(?, ?), 'Map(String, String)'),
                CAST(?, 'Array(String)'), ?"
    );
    let (keys, values): (Vec<&str>, Vec<&str>) = marker
        .vars
        .iter()
        .filter_map(|(k, v)| Some((k.as_str(), v.as_deref()?)))
        .unzip();
    let unset: Vec<&str> = marker
        .vars
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.as_str())
        .collect();
    client
        .query(&sql)
        .bind(marker.version)
        .bind(marker.description)
        .bind(marker.checksum)
        .bind(marker.execution_ms)
        .bind(marker.success)
        .bind(keys)
        .bind(values)
        .bind(unset)
        .bind(marker.records_unsets)
        .execute()
        .await?;
    Ok(())
}

/// Remove all bookkeeping rows for a version (used when reverting it).
///
/// # Errors
///
/// Returns [`ChumError::ClickHouse`] if the delete fails.
pub async fn delete_version(
    client: &clickhouse::Client,
    bookkeeping: &Bookkeeping,
    version: i64,
) -> Result<()> {
    let table = bookkeeping.qualified();
    let sql = format!("DELETE FROM {table} WHERE version = ?");
    client.query(&sql).bind(version).execute().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::ADDED_COLUMNS;
    use super::BASE_COLUMNS;
    use super::Bookkeeping;
    use super::FORMAT;
    use super::check_columns;
    use super::declared_format;
    use super::format_comment;
    use crate::error::ChumError;

    fn bk() -> Bookkeeping {
        Bookkeeping::new("_chum", "_chum_migrations").expect("valid identifiers")
    }

    fn table(columns: &[&super::Column]) -> BTreeMap<String, String> {
        columns
            .iter()
            .map(|c| (c.name.to_owned(), c.ty.to_owned()))
            .collect()
    }

    #[test]
    fn every_schema_an_older_chum_created_passes() {
        let base: Vec<_> = BASE_COLUMNS.iter().collect();
        assert!(check_columns(&bk(), &table(&base)).unwrap().is_empty());

        let with_vars: Vec<_> = BASE_COLUMNS.iter().chain(&ADDED_COLUMNS[..1]).collect();
        let present = check_columns(&bk(), &table(&with_vars)).unwrap();
        assert_eq!(present.into_iter().collect::<Vec<_>>(), ["vars"]);

        let current: Vec<_> = BASE_COLUMNS.iter().chain(&ADDED_COLUMNS).collect();
        let mut actual = table(&current);
        assert_eq!(
            check_columns(&bk(), &actual).unwrap().len(),
            ADDED_COLUMNS.len()
        );

        // A column a newer chum added is fine.
        actual.insert("added_later".to_owned(), "String".to_owned());
        assert!(check_columns(&bk(), &actual).is_ok());
    }

    #[test]
    fn the_comment_declares_the_format() {
        assert_eq!(declared_format(&bk(), "").unwrap(), None);
        assert_eq!(
            declared_format(&bk(), &format_comment()).unwrap(),
            Some(FORMAT)
        );
        assert_eq!(
            declared_format(&bk(), "chum bookkeeping format 7").unwrap(),
            Some(7)
        );
        for foreign in ["chum bookkeeping format x", "migrations"] {
            let err = declared_format(&bk(), foreign).unwrap_err();
            assert!(
                matches!(&err, ChumError::BookkeepingSchema { .. }),
                "{foreign}: {err}"
            );
        }
    }

    #[test]
    fn missing_base_columns_and_wrong_types_are_reported_together() {
        let current: Vec<_> = BASE_COLUMNS.iter().chain(&ADDED_COLUMNS).collect();
        let mut actual = table(&current);
        actual.remove("seq");
        actual.insert("unset".to_owned(), "String".to_owned());
        let err = check_columns(&bk(), &actual).unwrap_err();
        let ChumError::BookkeepingSchema { table, problems } = &err else {
            panic!("expected BookkeepingSchema, got {err}");
        };
        assert_eq!(table, "_chum._chum_migrations");
        assert_eq!(
            problems,
            &[
                "column `seq` is missing",
                "column `unset` is `String`, expected `Array(String)`",
            ]
        );
    }

    #[test]
    fn bookkeeping_new_accepts_bare_identifiers_and_qualifies() {
        let bk = Bookkeeping::new("_chum", "_chum_migrations").expect("valid identifiers");
        assert_eq!(bk.database(), "_chum");
        assert_eq!(bk.table(), "_chum_migrations");
        assert_eq!(bk.qualified(), "_chum._chum_migrations");
    }

    #[test]
    fn bookkeeping_new_rejects_injection_and_empty_identifiers() {
        // The database and table are interpolated into SQL, so anything that is
        // not a bare `[A-Za-z0-9_]` identifier must be rejected at construction.
        assert!(Bookkeeping::new("a.b", "t").is_err(), "dotted database");
        assert!(Bookkeeping::new("db", "a.b").is_err(), "dotted table");
        assert!(Bookkeeping::new("", "t").is_err(), "empty database");
        assert!(Bookkeeping::new("db", "").is_err(), "empty table");
        assert!(
            Bookkeeping::new("db; DROP DATABASE x", "t").is_err(),
            "injection attempt"
        );
        assert!(
            Bookkeeping::new("db", "t`").is_err(),
            "backtick in identifier"
        );
    }
}
