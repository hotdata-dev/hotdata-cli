use crate::client::sdk::{Api, ApiError, block, block_with_wakeup, none_if_404};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Subcommands for `hotdata databases`.
#[derive(clap::Subcommand)]
pub enum DatabasesCommands {
    /// List instant databases in the workspace
    List {
        /// Maximum number of databases to return
        #[arg(long)]
        limit: Option<u32>,

        /// Pagination cursor from a previous response
        #[arg(long)]
        cursor: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Count instant databases in the workspace
    Count {
        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Show details for a specific instant database
    Show {
        /// Database name or ID
        name_or_id: String,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Create a new instant database
    Create {
        /// Human-readable display name for the database (e.g. "Sales reporting").
        #[arg(long)]
        name: Option<String>,

        /// SQL catalog alias used in queries: SELECT … FROM <catalog>.schema.table.
        /// Must be [a-z_][a-z0-9_]*. Not required to be unique — a fork answers
        /// to its source's alias — so select databases by id when it matters.
        #[arg(long)]
        catalog: Option<String>,

        /// Default schema for bare `--table` entries (default: public).
        /// Use dot notation in `--table` to target a different schema directly,
        /// e.g. `--table raw.raw_orders` always goes into the "raw" schema.
        #[arg(long, default_value = "public")]
        schema: String,

        /// Table to declare up front (repeatable). Accepts bare names or
        /// `schema.table` dot notation to span multiple schemas in one command:
        ///   --table orders --table raw.raw_orders --table raw.raw_customers
        #[arg(long = "table")]
        tables: Vec<String>,

        /// When the database expires. Accepts a relative duration (e.g. 24h, 7d, 90m)
        /// or an RFC 3339 timestamp. Omitting means no expiry.
        #[arg(long)]
        expires_at: Option<String>,

        /// Attach another database to the new one so its tables are queryable
        /// (repeatable). Accepts a database name, catalog alias, or id,
        /// optionally `database=alias` to set the SQL alias it answers to:
        /// `--attach reference --attach salesdb=sales`.
        #[arg(long = "attach")]
        attach: Vec<String>,

        /// Get-or-create: when a database with this `--name` already exists,
        /// return it instead of creating another. Lets a script bind to its
        /// database on every run without looking it up first. Requires `--name`.
        #[arg(long, requires = "name")]
        if_not_exists: bool,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Fork an instant database into a new, independent database.
    ///
    /// The fork contains the same schemas, tables, and data as the source, and
    /// answers to the same SQL catalog alias inside its own query scope; the
    /// two databases diverge freely afterwards (writes to one never affect the
    /// other). Catalogs attached to the source are re-attached to
    /// the fork; indexes are not carried over.
    Fork {
        /// Source database id, catalog, or name (this command only; defaults to the current database)
        database: Option<String>,

        /// Display name for the fork. Defaults to "<source-name>-fork" so the
        /// two databases stay distinguishable in `databases list`.
        #[arg(long)]
        name: Option<String>,

        /// When the fork expires. Accepts a relative duration (e.g. 24h, 7d, 90m)
        /// or an RFC 3339 timestamp. When omitted, a still-future expiry on the
        /// source is carried over; otherwise the fork never expires.
        #[arg(long)]
        expires_at: Option<String>,

        /// Why the fork is being taken, e.g. "what-if on Q3 pricing". Kept on
        /// the fork's lineage record and shown by `databases <id>` and
        /// `databases lineage`. Set at fork time only; it cannot be edited later.
        #[arg(long)]
        description: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Show a database's fork family tree, walked from the root down.
    ///
    /// Every reachable generation is included (one lineage request per
    /// database), with this database marked in place. Lineage is a historical
    /// record, not a live link — a fork and its source are independent, and a
    /// deleted generation stays in the chain, though what it forked cannot be
    /// listed. Forks made before the server recorded lineage carry none.
    Lineage {
        /// Database id, catalog, or name (this command only; defaults to the current database)
        database: Option<String>,

        /// How many direct forks to list per database (server clamps to
        /// 1-100; a truncated branch closes with '⋯ N more')
        #[arg(long)]
        forks_limit: Option<u32>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Attach another instant database so its tables are queryable here.
    ///
    /// A `query` runs inside one instant database; attaching another makes its
    /// live tables visible in this database's scope, so you can join across the
    /// two in a single query without exporting data. Reachable in SQL as
    /// `<alias>.<schema>.<table>`, or `<catalog-alias>.<schema>.<table>` when
    /// `--alias` is omitted.
    ///
    /// Read-only: loads still target this database's own catalog. Not
    /// transitive: you see what you attached, not what it attached.
    Attach {
        /// The database to attach: its name, catalog alias, or id (e.g. `reference`)
        #[arg(value_name = "DATABASE")]
        catalog: String,

        /// Database id, catalog, or name to attach into (this command only; defaults to the current database)
        #[arg(long, short = 'd')]
        database: Option<String>,

        /// Alias the attached database answers to in SQL. Defaults to its own
        /// catalog alias; required when that alias is `default`, which cannot
        /// be attached under its own name.
        #[arg(long)]
        alias: Option<String>,
    },

    /// Detach a previously attached database, withdrawing visibility without
    /// deleting anything.
    Detach {
        /// The attached database: its name, catalog alias, or id, or the alias
        /// it was attached under
        #[arg(value_name = "DATABASE")]
        catalog: String,

        /// Database id, catalog, or name to detach from (this command only; defaults to the current database)
        #[arg(long, short = 'd')]
        database: Option<String>,
    },

    /// Switch the current database for this workspace
    ///
    /// This is the only command that changes the current database.
    /// `databases create`, `databases fork` and `-d/--database` do not.
    /// The choice is saved on this machine and kept across logout and login.
    #[command(name = "use")]
    Set {
        /// Database id, catalog, or name
        id: String,
    },

    /// Clear the current database
    Unset,

    /// Delete an instant database and its tables
    #[command(name = "remove")]
    Delete {
        /// Instant database id or name
        name_or_id: String,
    },

    /// Load a csv, json, or parquet file — or a saved query result — into an
    /// instant database table
    Load {
        /// SQL catalog alias of the target database (e.g. `--catalog airbnb`).
        /// A fork answers to the same alias as its source, so once a database
        /// has been forked the alias is ambiguous and the load fails rather than
        /// guessing (it never falls back to the current database): pass
        /// `--database <id>` instead.
        #[arg(long, required_unless_present = "database")]
        catalog: Option<String>,

        /// Database id (or name) to load into. Takes precedence over `--catalog`
        /// and is the unambiguous form when forks share a catalog alias.
        #[arg(long, conflicts_with = "catalog")]
        database: Option<String>,

        /// Schema to load into (default: public)
        #[arg(long, default_value = "public")]
        schema: String,

        /// Table name to load into
        #[arg(long)]
        table: String,

        /// Path to a local file to upload and load (csv, json, or parquet)
        #[arg(long, conflicts_with_all = ["upload_id", "url", "result_id"])]
        file: Option<String>,

        /// URL of a remote file to download and load (csv, json, or parquet)
        #[arg(long, conflicts_with_all = ["file", "upload_id", "result_id"])]
        url: Option<String>,

        /// Use a previously staged upload ID from `POST /v1/uploads` instead of uploading
        #[arg(long, conflicts_with_all = ["file", "url", "result_id"])]
        upload_id: Option<String>,

        /// Load a saved query result by id (e.g. `--result-id rslt…`, from
        /// `hotdata databases results` or a query's `[result-id: …]` footer) instead of a
        /// file. The result must belong to the target database — the one it was
        /// queried in.
        #[arg(long, conflicts_with_all = ["file", "url", "upload_id"])]
        result_id: Option<String>,

        /// Append rows to the table instead of replacing it (default: replace).
        /// Shorthand for `--mode append`.
        #[arg(long, conflicts_with = "mode")]
        append: bool,

        /// How the upload is applied to the table (default: replace).
        /// `delete`, `update`, and `upsert` match existing rows by the table's
        /// key — declare one with `databases tables add --key`, or name it here
        /// with `--key`.
        #[arg(long, value_parser = ["replace", "append", "delete", "update", "upsert"])]
        mode: Option<String>,

        /// Format of the uploaded file: csv, json, or parquet. Detected from
        /// the file's extension when omitted; pass it when the extension is
        /// absent or misleading. json reads an array of objects, a
        /// pretty-printed document, or one object per line. Not valid with
        /// `--result-id`, which is always parquet.
        #[arg(long, value_parser = ["csv", "json", "parquet"], conflicts_with = "result_id")]
        format: Option<String>,

        /// Key column for a `delete`/`update`/`upsert` load, repeatable for a
        /// composite key (`--key tenant --key id`). Defaults to the key the
        /// table was declared with.
        #[arg(long = "key")]
        key: Vec<String>,

        /// Seconds to keep retrying while another load holds the table
        /// (default 60; 0 fails immediately). Concurrent loads into one table
        /// are serialised server-side, and a busy table answers 409
        /// `RESOURCE_LOCKED` with a `Retry-After` the CLI honours.
        #[arg(long = "retry-timeout", default_value = "60")]
        retry_timeout: u64,
    },

    /// Manage tables inside an instant database
    Tables {
        /// Database id or name — shorthand for `tables list` when no subcommand is given
        database: Option<String>,

        #[command(subcommand)]
        command: Option<DatabaseTablesCommands>,
    },

    /// Sync database context with local Markdown
    Context {
        /// Instant database to scope to (this command only; defaults to the current database)
        #[arg(long, short = 'd', global = true)]
        database: Option<String>,

        #[command(subcommand)]
        command: crate::commands::context::ContextCommands,
    },

    /// Execute a SQL query against this database (also at top-level `query`)
    Query {
        /// SQL query string (omit when using a subcommand)
        sql: Option<String>,

        /// Instant database to run against (this command only; defaults to the current database)
        #[arg(long, short = 'd', global = true)]
        database: Option<String>,

        /// SQL dialect the query is written in — a non-`hotsql` dialect is
        /// transpiled to HotSQL server-side before it runs (writes follow the same
        /// rules as hotsql)
        #[arg(long, default_value = "hotsql", value_parser = ["hotsql", "duckdb", "postgres", "snowflake", "clickhouse"])]
        dialect: String,

        /// Output format. `id` prints only the stored result's id, without
        /// downloading rows (for commands that read a result by id)
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "csv", "id"], global = true)]
        output: String,

        #[command(subcommand)]
        command: Option<crate::commands::query::QueryCommands>,
    },

    /// Inspect query run history
    Queries {
        /// Query run ID to show details
        id: Option<String>,

        /// Instant database to scope to (this command only; defaults to the current database)
        #[arg(long, short = 'd', global = true)]
        database: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,

        #[command(subcommand)]
        command: Option<crate::commands::queries::QueriesCommands>,
    },

    /// Retrieve stored query results
    Results {
        /// Result ID (omit to use a subcommand)
        result_id: Option<String>,

        /// Instant database to scope to (this command only; defaults to the current database)
        #[arg(long, short = 'd', global = true)]
        database: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "csv"])]
        output: String,

        #[command(subcommand)]
        command: Option<crate::commands::results::ResultsCommands>,
    },
}

/// Subcommands for `hotdata databases tables`.
#[derive(clap::Subcommand)]
pub enum DatabaseTablesCommands {
    /// List tables in an instant database
    List {
        /// Database id or name (this command only; defaults to the current database)
        #[arg(long)]
        database: Option<String>,

        /// Filter by schema name (supports % wildcards)
        #[arg(long)]
        schema: Option<String>,

        /// Filter by table name (supports % wildcards)
        #[arg(long)]
        table: Option<String>,

        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,

        /// Pagination cursor from a previous response
        #[arg(long)]
        cursor: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Declare a new table in an instant database, with its key and layout
    ///
    /// Declaring a key is what enables the `delete`, `update`, and `upsert`
    /// load modes on the table: those loads match existing rows by the key's
    /// values. `--sorted-by` and `--partition-by` set the table's on-disk
    /// layout and are fixed once the table exists.
    Add {
        /// Table name, or `schema.table` to target a schema other than --schema
        table: String,

        /// Database id or name (this command only; defaults to the current database)
        #[arg(long)]
        database: Option<String>,

        /// Schema for a bare table name (default: public)
        #[arg(long, default_value = "public")]
        schema: String,

        /// Column that uniquely identifies a row, repeatable for a composite
        /// key (`--key tenant --key id`). Omit to declare no key — the table
        /// still loads with replace and append.
        #[arg(long = "key")]
        key: Vec<String>,

        /// Column whose value is fixed by the key, repeatable. An optimisation
        /// for keyed loads, and correctness-affecting: if the claim is false, a
        /// keyed load can leave a duplicate of the key behind. Declare it only
        /// where the invariant really holds.
        #[arg(long = "key-determines")]
        key_determines: Vec<String>,

        /// Sort the table on this column, repeatable to sort on several in
        /// order: `--sorted-by ts` or `--sorted-by ts=desc` (default asc).
        /// Fixed once the table is created.
        #[arg(long = "sorted-by")]
        sorted_by: Vec<String>,

        /// Partition the table by this column, repeatable to nest partitions in
        /// order. `--partition-by region` partitions on the value itself;
        /// `--partition-by created_at=month` on a calendar part (year, month,
        /// day, hour). One partition per month needs both `created_at=year` and
        /// `created_at=month`, or every March shares a partition. Fixed once
        /// the table is created.
        #[arg(long = "partition-by")]
        partition_by: Vec<String>,

        /// Storage layout. `point_lookup` writes small data pages so rows are
        /// cheap to fetch by id (what vector-index answers do), at the cost of
        /// slower scans. Default: `analytical`. Fixed once the table is created.
        #[arg(long, value_parser = ["analytical", "point_lookup"])]
        layout: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Show column definitions for a table
    Show {
        /// Table as catalog.schema.table (or schema.table with an active database)
        table: String,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Load a csv, json, or parquet file — or a saved query result — into a
    /// table, replacing it, appending, or matching rows by key
    Load {
        /// Database id or name (this command only; defaults to the current database)
        #[arg(long)]
        database: Option<String>,

        /// Table name
        table: String,

        /// Schema name (default: public)
        #[arg(long, default_value = "public")]
        schema: String,

        /// Path to a local file to upload and load (csv, json, or parquet)
        #[arg(long, conflicts_with_all = ["upload_id", "url", "result_id"])]
        file: Option<String>,

        /// URL of a remote file to download and load (csv, json, or parquet)
        #[arg(long, conflicts_with_all = ["file", "upload_id", "result_id"])]
        url: Option<String>,

        /// Use a previously staged upload ID from `POST /v1/uploads` instead of uploading
        #[arg(long, conflicts_with_all = ["file", "url", "result_id"])]
        upload_id: Option<String>,

        /// Load a saved query result by id (e.g. `--result-id rslt…`, from
        /// `hotdata databases results` or a query's `[result-id: …]` footer) instead of a
        /// file. The result must belong to the target database — the one it was
        /// queried in.
        #[arg(long, conflicts_with_all = ["file", "url", "upload_id"])]
        result_id: Option<String>,

        /// Append rows to the table instead of replacing it (default: replace).
        /// Shorthand for `--mode append`.
        #[arg(long, conflicts_with = "mode")]
        append: bool,

        /// How the upload is applied to the table (default: replace).
        /// `delete`, `update`, and `upsert` match existing rows by the table's
        /// key — declare one with `databases tables add --key`, or name it here
        /// with `--key`.
        #[arg(long, value_parser = ["replace", "append", "delete", "update", "upsert"])]
        mode: Option<String>,

        /// Format of the uploaded file: csv, json, or parquet. Detected from
        /// the file's extension when omitted; pass it when the extension is
        /// absent or misleading. json reads an array of objects, a
        /// pretty-printed document, or one object per line. Not valid with
        /// `--result-id`, which is always parquet.
        #[arg(long, value_parser = ["csv", "json", "parquet"], conflicts_with = "result_id")]
        format: Option<String>,

        /// Key column for a `delete`/`update`/`upsert` load, repeatable for a
        /// composite key (`--key tenant --key id`). Defaults to the key the
        /// table was declared with.
        #[arg(long = "key")]
        key: Vec<String>,

        /// Seconds to keep retrying while another load holds the table
        /// (default 60; 0 fails immediately). Concurrent loads into one table
        /// are serialised server-side, and a busy table answers 409
        /// `RESOURCE_LOCKED` with a `Retry-After` the CLI honours.
        #[arg(long = "retry-timeout", default_value = "60")]
        retry_timeout: u64,
    },

    /// Delete a table from an instant database
    #[command(name = "remove")]
    Delete {
        /// Database id or name (this command only; defaults to the current database)
        #[arg(long)]
        database: Option<String>,

        /// Table name, `schema.table`, or `catalog.schema.table` (the catalog
        /// names the database, in place of --database)
        table: String,

        /// Schema for a bare table name (default: public)
        #[arg(long, default_value = "public")]
        schema: String,
    },
}

const DEFAULT_SCHEMA: &str = "public";

/// CLI output shape for `databases list` rows. A curated, stably-ordered view
/// mapped from the SDK's `DatabaseSummary` (see the `From` impl) so the
/// `-o json`/`-o yaml` contract stays decoupled from generated-model field
/// order and nullability.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct DatabaseSummary {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    default_catalog: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

/// CLI output shape for `databases get`. A curated, stably-ordered view mapped
/// from the SDK's `DatabaseDetailResponse` (see the `From` impl), keeping the
/// `-o json`/`-o yaml` contract independent of the generated model's field order
/// and `Option<Option<_>>` nullability.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Database {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub default_catalog: Option<String>,
    pub default_connection_id: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    /// Set on a database created by forking another: where it came from and
    /// which state of the source it copied. Absent (and omitted from `-o
    /// json`/`-o yaml`) on originals and on forks that predate the server
    /// recording lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkedFrom>,
    #[serde(default)]
    attachments: Vec<DatabaseAttachment>,
}

/// Fork provenance as the CLI exposes it — the SDK's `ForkedFromInfo` with the
/// `Option<Option<_>>` nullability flattened.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ForkedFrom {
    /// Id of the forked database. A record, not a live link: the source may
    /// since have been deleted.
    pub database_id: String,
    /// The source's label captured at fork time, so a deleted source still
    /// reads as more than an id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Version of the source's data the fork copied — a point in time, not a
    /// revision count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_at: Option<String>,
    /// Why the fork was taken, as given at fork time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl From<hotdata::models::ForkedFromInfo> for ForkedFrom {
    fn from(f: hotdata::models::ForkedFromInfo) -> Self {
        ForkedFrom {
            database_id: f.database_id,
            name: f.name.flatten(),
            snapshot_id: f.snapshot_id.flatten(),
            forked_at: f.forked_at.flatten(),
            description: f.description.flatten(),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct DatabaseAttachment {
    connection_id: String,
    alias: Option<String>,
}

#[derive(Deserialize)]
struct InfoTable {
    schema: String,
    table: String,
    synced: bool,
    last_sync: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct TableRow {
    full_name: String,
    schema: String,
    table: String,
    synced: bool,
    last_sync: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct CreateDatabaseResponse {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    default_catalog: Option<String>,
    default_connection_id: String,
    #[serde(default)]
    expires_at: Option<String>,
    /// Present on a fork's response (see [`Database::forked_from`]); create
    /// responses never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from: Option<ForkedFrom>,
    /// Only with `--if-not-exists`: `true` when this call created the database,
    /// `false` when an existing one was returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created: Option<bool>,
}

#[derive(Deserialize)]
struct LoadManagedTableResponse {
    schema_name: String,
    table_name: String,
    row_count: u64,
}

impl From<hotdata::models::DatabaseDetailResponse> for Database {
    /// Map the SDK's typed detail response into the CLI output shape, flattening
    /// the SDK's `Option<Option<_>>` nullable fields and wrapping the
    /// SDK-required `default_catalog` as `Some`.
    fn from(d: hotdata::models::DatabaseDetailResponse) -> Self {
        Database {
            id: d.id,
            name: d.name.flatten(),
            default_catalog: Some(d.default_catalog),
            default_connection_id: d.default_connection_id,
            expires_at: d.expires_at.flatten(),
            created_at: d.created_at.flatten(),
            forked_from: d.forked_from.flatten().map(|f| ForkedFrom::from(*f)),
            attachments: d
                .attachments
                .into_iter()
                .map(|a| DatabaseAttachment {
                    connection_id: a.connection_id,
                    alias: a.alias.flatten(),
                })
                .collect(),
        }
    }
}

impl From<hotdata::models::DatabaseSummary> for DatabaseSummary {
    fn from(s: hotdata::models::DatabaseSummary) -> Self {
        DatabaseSummary {
            id: s.id,
            name: s.name.flatten(),
            default_catalog: Some(s.default_catalog),
            created_at: s.created_at.flatten(),
        }
    }
}

/// Fetch a database by id through the SDK's typed `databases().get` handle.
///
/// The handle owns auth, scope headers, URL construction, and percent-encoding
/// of the id segment, so callers no longer hand-roll the path. The result is
/// mapped into the CLI's `Database`.
pub(crate) fn get_database(api: &Api, id: &str) -> Result<Database, ApiError> {
    block(api.client().databases().get(id)).map(Database::from)
}

/// Drain every page of the paginated databases list into the full set of
/// summary rows.
///
/// `GET /v1/databases` returns one capped page plus a `next_cursor`; the CLI
/// shows and resolves against the whole workspace, so follow the cursor to the
/// end. When `spinner` is `Some`, the first page is fetched via
/// [`block_with_wakeup`] so a cold KEDA start surfaces a "waking up worker"
/// hint; the remaining pages (and the spinner-less id-only caller) use
/// [`block`].
fn list_all_databases(
    api: &Api,
    spinner: Option<&str>,
) -> Result<Vec<hotdata::models::DatabaseSummary>, ApiError> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    let mut first = true;
    loop {
        let resp = match (first, spinner) {
            (true, Some(msg)) => block_with_wakeup(
                api,
                msg,
                api.client()
                    .databases()
                    .list(None, cursor.as_deref(), None, None),
            )?,
            _ => block(
                api.client()
                    .databases()
                    .list(None, cursor.as_deref(), None, None),
            )?,
        };
        first = false;
        // Move the page rows out first (partial move), then read next_cursor —
        // no clone needed.
        all.extend(resp.databases);
        let next = resp.next_cursor.flatten();
        // Stop at the last page, or if the server ever returns a non-advancing
        // cursor (defensive — never loop forever).
        match next {
            Some(c) if !c.is_empty() && Some(&c) != cursor.as_ref() => cursor = Some(c),
            _ => break,
        }
    }
    Ok(all)
}

/// List databases, mapped into the CLI's summary rows. Drains all pages so
/// `databases list` shows the whole workspace and name/catalog resolution sees
/// every database (see [`list_all_databases`]).
fn list_database_summaries(api: &Api) -> Result<Vec<DatabaseSummary>, ApiError> {
    list_all_databases(api, Some("Loading databases..."))
        .map(|dbs| dbs.into_iter().map(DatabaseSummary::from).collect())
}

/// List the ids of every instant database in the workspace.
///
/// Exposed for the whole-workspace `indexes list` scan (#168): an instant
/// database's connection is hidden from `connections list` and its tables are
/// absent from the unscoped `information_schema` enumeration, so that scan
/// rediscovers instant databases here and resolves each one's
/// `default_connection_id` via [`get_database`]. The list summary omits the
/// connection id, hence ids only.
///
/// Deliberately spinner-less (the caller owns its own "Loading indexes…"
/// spinner, and two indicatif bars would fight over the same line).
pub(crate) fn list_database_ids(api: &Api) -> Result<Vec<String>, ApiError> {
    list_all_databases(api, None).map(|dbs| dbs.into_iter().map(|d| d.id).collect())
}

fn fetch_database(api: &Api, id: &str) -> Database {
    get_database(api, id).unwrap_or_else(|e| e.exit())
}

pub fn try_resolve_database(api: &Api, id_or_name: &str) -> Result<Database, String> {
    // Try a direct id lookup first — avoids the list round-trip for the common
    // case. The typed handle percent-encodes the id segment, so names with
    // spaces or other URL-unsafe characters resolve (or 404 cleanly) without
    // manual encoding before the list fallback runs.
    if let Some(db) = none_if_404(get_database(api, id_or_name)).unwrap_or_else(|e| e.exit()) {
        return Ok(db);
    }

    // Fall back to listing — prefer catalog alias match, then name.
    let databases = list_database_summaries(api).unwrap_or_else(|e| e.exit());

    let catalog_matches: Vec<&DatabaseSummary> = databases
        .iter()
        .filter(|d| d.default_catalog.as_deref() == Some(id_or_name))
        .collect();

    if !catalog_matches.is_empty() {
        return match catalog_matches.len() {
            1 => Ok(fetch_database(api, &catalog_matches[0].id)),
            _ => Err(format!(
                "multiple databases have catalog '{}' — use the database id instead",
                id_or_name
            )),
        };
    }

    let name_matches: Vec<&DatabaseSummary> = databases
        .iter()
        .filter(|d| d.name.as_deref() == Some(id_or_name))
        .collect();

    match name_matches.len() {
        0 => Err(format!(
            "no database with id, catalog, or name '{id_or_name}'"
        )),
        1 => Ok(fetch_database(api, &name_matches[0].id)),
        _ => Err(format!(
            "multiple databases have name '{}' — use the database id instead",
            id_or_name
        )),
    }
}

pub fn resolve_database(api: &Api, id_or_name: &str) -> Database {
    match try_resolve_database(api, id_or_name) {
        Ok(db) => db,
        Err(e) => {
            use crossterm::style::Stylize;
            eprintln!("{}", format!("error: {e}").red());
            std::process::exit(1);
        }
    }
}

/// Like [`try_resolve_database`], but prefer the API's ambient database scope
/// (`HOTDATA_DATABASE` / current database) when its catalog or name matches
/// `key`. This disambiguates the common case where several databases share a
/// catalog (e.g. `default` across create/fork): the one the user is working in
/// wins instead of the lookup erroring as ambiguous. A key that names neither
/// the active database's catalog nor its name resolves like any other lookup.
pub fn try_resolve_database_preferring_active(api: &Api, key: &str) -> Result<Database, String> {
    if let Some(active_id) = api.database_id().filter(|id| *id != key)
        && let Some(active) = none_if_404(get_database(api, active_id)).unwrap_or_else(|e| e.exit())
        && (active.default_catalog.as_deref() == Some(key) || active.name.as_deref() == Some(key))
    {
        return Ok(active);
    }
    try_resolve_database(api, key)
}

/// Exiting wrapper around [`try_resolve_database_preferring_active`], mirroring
/// [`resolve_database`].
pub fn resolve_database_preferring_active(api: &Api, key: &str) -> Database {
    match try_resolve_database_preferring_active(api, key) {
        Ok(db) => db,
        Err(e) => {
            use crossterm::style::Stylize;
            eprintln!("{}", format!("error: {e}").red());
            std::process::exit(1);
        }
    }
}

/// Resolve the target database of a load.
///
/// A key that came from `--catalog` resolves strictly: when several databases
/// share the alias (a fork shares its source's) the load fails as ambiguous
/// instead of silently landing in whichever database is current — state that
/// another process can change underneath this one. Every other key (an id, or
/// a name passed to `--database` / `-d`) keeps preferring the active database.
fn try_resolve_load_target(api: &Api, key: &str, from_catalog: bool) -> Result<Database, String> {
    if from_catalog {
        try_resolve_database(api, key)
    } else {
        try_resolve_database_preferring_active(api, key)
    }
}

/// Every database id carries this prefix; anything else in a `--database` flag
/// is a catalog or name that needs resolving before it can scope a request.
const DATABASE_ID_PREFIX: &str = "dbid";

/// True when a `--database` flag value is already an id (no resolve needed).
fn is_database_id(value: &str) -> bool {
    value.starts_with(DATABASE_ID_PREFIX)
}

/// Resolve a `--database` flag value to the id request scoping needs (the
/// `X-Database-Id` header or a database-scoped path segment). An id passes
/// through untouched — the common path pays no round trip — while a catalog
/// or name resolves like every other database lookup (preferring the active
/// database on an ambiguous catalog), so `-d <name>` works everywhere
/// `-d <id>` does instead of the server rejecting the raw name. Takes the
/// caller's `Api` (callers all have one, or are about to build one to scope)
/// rather than constructing a second. Exits with the resolver's message when
/// nothing matches.
pub fn resolve_database_flag(api: &Api, key: &str) -> String {
    if is_database_id(key) {
        return key.to_string();
    }
    resolve_database_preferring_active(api, key).id
}

fn schema_name(schema: Option<&str>) -> &str {
    schema.unwrap_or(DEFAULT_SCHEMA)
}

/// Build the request body for `POST /v1/databases`.
///
/// The `schema` argument (the `--schema` flag, defaulting to `public`) is always
/// declared: with no `--table`, with bare ones, and alongside any schema a
/// dot-qualified `--table` names for itself.
pub fn create_database_request(
    name: Option<&str>,
    catalog: Option<&str>,
    schema: &str,
    tables: &[String],
    expires_at: Option<&str>,
    if_not_exists: bool,
) -> serde_json::Value {
    let mut req = serde_json::Map::new();

    if let Some(n) = name {
        req.insert("name".to_string(), serde_json::Value::String(n.to_string()));
    }

    // Omitted rather than `false`: the field is new on the server, and an older
    // deployment rejects unknown keys it would otherwise never see.
    if if_not_exists {
        req.insert("if_not_exists".to_string(), serde_json::Value::Bool(true));
    }

    if let Some(c) = catalog {
        req.insert(
            "default_catalog".to_string(),
            serde_json::Value::String(c.to_string()),
        );
    }

    // `schemas` always goes out, and always carries `schema`: the engine only
    // auto-declares `main`, so leaving `--schema` (default `public`) undeclared
    // makes every later table declaration into it fail with "Schema 'public' is
    // not declared". `tables` is optional on a schema declaration, so a schema
    // with nothing in it yet is a first-class request.
    //
    // Seeded rather than special-cased on `tables.is_empty()`, because an empty
    // `--table` list is not the only way the chosen schema goes undeclared:
    // `--table raw.orders` names its own schema, so with every entry
    // dot-qualified the group list would never contain `schema` either.
    let mut schema_tables: Vec<(String, Vec<String>)> = vec![(schema.to_string(), Vec::new())];
    // Dot-notation entries (e.g. "raw.raw_orders") use the named schema; bare
    // names fall back to the `schema` argument. Insertion order is preserved,
    // and `schema` leads because it is already seeded.
    for t in tables {
        let (s, table_name) = match t.split_once('.') {
            Some((s, tbl)) => (s.to_string(), tbl.to_string()),
            None => (schema.to_string(), t.to_string()),
        };
        if let Some(entry) = schema_tables.iter_mut().find(|(n, _)| n == &s) {
            entry.1.push(table_name);
        } else {
            schema_tables.push((s, vec![table_name]));
        }
    }
    let schemas_json: Vec<serde_json::Value> = schema_tables
        .into_iter()
        .map(|(s, tbls)| {
            // `tables` omitted rather than sent empty: the seeded schema may
            // have collected nothing, and the field is optional precisely so a
            // schema can be declared on its own.
            if tbls.is_empty() {
                serde_json::json!({ "name": s })
            } else {
                serde_json::json!({
                    "name": s,
                    "tables": tbls.iter().map(|t| serde_json::json!({ "name": t })).collect::<Vec<_>>()
                })
            }
        })
        .collect();
    req.insert(
        "schemas".to_string(),
        serde_json::Value::Array(schemas_json),
    );

    if let Some(exp) = expires_at {
        req.insert(
            "expires_at".to_string(),
            serde_json::Value::String(exp.to_string()),
        );
    }

    serde_json::Value::Object(req)
}

/// Build the request body for `POST /v1/databases/{id}/fork`.
///
/// When `--name` is omitted the CLI defaults it to `<source-label>-fork`
/// rather than letting the server carry the source's name over: an unnamed
/// fork inherits the source's display name AND catalog alias, which would
/// leave two rows in `databases list` identical in every user-facing column.
/// `source_label` is the source's name (or catalog as a fallback).
pub fn fork_database_request(
    name: Option<&str>,
    source_label: Option<&str>,
    expires_at: Option<&str>,
    description: Option<&str>,
) -> hotdata::models::ForkDatabaseRequest {
    let name = name
        .map(str::to_string)
        .or_else(|| source_label.map(|l| format!("{l}-fork")));

    // The SDK models these fields as double-option: `None` omits the field
    // (server applies its default — inherit the source's name/expiry), while
    // `Some(Some(v))` sends the value. We never send an explicit null. The
    // description is sent as given: the server trims it, treats blank as
    // absent, and owns the length and control-character checks.
    hotdata::models::ForkDatabaseRequest {
        name: name.map(Some),
        expires_at: expires_at.map(|e| Some(e.to_string())),
        description: description.map(|d| Some(d.to_string())),
    }
}

/// Build the typed `CreateDatabaseRequest` for the SDK's `databases().create`
/// handle by adapting [`create_database_request`], which stays the single
/// source of truth for the body shape — the schema-seeding rules it encodes are
/// specified against the JSON form in this module's tests.
fn create_database_typed_request(
    name: Option<&str>,
    catalog: Option<&str>,
    schema: &str,
    tables: &[String],
    expires_at: Option<&str>,
    if_not_exists: bool,
) -> hotdata::models::CreateDatabaseRequest {
    serde_json::from_value(create_database_request(
        name,
        catalog,
        schema,
        tables,
        expires_at,
        if_not_exists,
    ))
    .expect("create_database_request always emits a valid CreateDatabaseRequest body")
}

pub fn managed_table_load_path(connection_id: &str, schema: &str, table: &str) -> String {
    format!("/connections/{connection_id}/schemas/{schema}/tables/{table}/loads")
}

pub fn managed_table_delete_path(connection_id: &str, schema: &str, table: &str) -> String {
    format!("/connections/{connection_id}/schemas/{schema}/tables/{table}")
}

/// Build the `sorted_by` entries for a table declaration from `--sorted-by`
/// values, each `column` or `column=direction`.
fn sort_keys(values: &[String]) -> Result<Vec<serde_json::Value>, String> {
    values
        .iter()
        .map(|v| match v.split_once('=') {
            None => Ok(serde_json::json!({ "column": v })),
            Some((column, dir)) => {
                let dir = dir.to_ascii_lowercase();
                if !matches!(dir.as_str(), "asc" | "desc") {
                    return Err(format!(
                        "--sorted-by '{v}': direction must be asc or desc, got '{dir}'"
                    ));
                }
                Ok(serde_json::json!({ "column": column, "direction": dir }))
            }
        })
        .collect()
}

/// Build the `partition_by` entries from `--partition-by` values, each
/// `column` (identity) or `column=transform`.
fn partition_keys(values: &[String]) -> Result<Vec<serde_json::Value>, String> {
    values
        .iter()
        .map(|v| {
            let (column, transform) = match v.split_once('=') {
                None => (v.as_str(), "identity".to_string()),
                Some((column, t)) => (column, t.to_ascii_lowercase()),
            };
            if !matches!(
                transform.as_str(),
                "identity" | "year" | "month" | "day" | "hour"
            ) {
                return Err(format!(
                    "--partition-by '{v}': transform must be identity, year, month, day, or \
                     hour, got '{transform}'"
                ));
            }
            Ok(serde_json::json!({ "column": column, "transform": transform }))
        })
        .collect()
}

/// Build the request body for `POST /v1/databases/{id}/schemas/{schema}/tables`,
/// leaving out every empty list so the server applies its defaults.
fn table_declaration_body(
    table: &str,
    key: &[String],
    key_determines: &[String],
    sorted_by: &[serde_json::Value],
    partition_by: &[serde_json::Value],
    layout: Option<&str>,
) -> serde_json::Value {
    let mut body = serde_json::json!({ "name": table });
    if !key.is_empty() {
        body["key"] = serde_json::json!(key);
    }
    if !key_determines.is_empty() {
        // The API calls this `constant_per_key`; the flag keeps its original
        // name. The server rejects unknown fields, so the old wire name fails.
        body["constant_per_key"] = serde_json::json!(key_determines);
    }
    if !sorted_by.is_empty() {
        body["sorted_by"] = serde_json::json!(sorted_by);
    }
    if !partition_by.is_empty() {
        body["partition_by"] = serde_json::json!(partition_by);
    }
    if let Some(layout) = layout {
        body["layout"] = serde_json::json!(layout);
    }
    body
}

/// `databases tables add` — declare a table on an existing instant database.
#[allow(clippy::too_many_arguments)]
pub fn add_table(
    workspace_id: &str,
    database: Option<&str>,
    table: &str,
    schema: &str,
    key: &[String],
    key_determines: &[String],
    sorted_by: &[String],
    partition_by: &[String],
    layout: Option<&str>,
    output: &str,
) {
    use crossterm::style::Stylize;

    // `schema.table` overrides --schema, matching `databases create --table`.
    let (schema, table) = match table.split_once('.') {
        Some((s, t)) => (s, t),
        None => (schema, table),
    };

    // key_determines names columns the key fixes, so a key must exist for it to
    // mean anything; the server would take it and quietly ignore it.
    if !key_determines.is_empty() && key.is_empty() {
        eprintln!(
            "{}",
            "error: --key-determines describes columns fixed by the key, so it needs --key.".red()
        );
        std::process::exit(1);
    }

    let sorted_by = sort_keys(sorted_by).unwrap_or_else(|e| {
        eprintln!("{}", format!("error: {e}").red());
        std::process::exit(1);
    });
    let partition_by = partition_keys(partition_by).unwrap_or_else(|e| {
        eprintln!("{}", format!("error: {e}").red());
        std::process::exit(1);
    });

    let database = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &database);

    let body = table_declaration_body(
        table,
        key,
        key_determines,
        &sorted_by,
        &partition_by,
        layout,
    );

    let (status, resp) = declare_table(&api, &db.id, schema, &body);

    if !status.is_success() {
        eprintln!("{}", crate::util::api_error(resp).red());
        std::process::exit(1);
    }

    let catalog = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or(&db.id);
    let declared = serde_json::json!({
        "table": format!("{catalog}.{schema}.{table}"),
        "schema": schema,
        "name": table,
        "key": key,
        "key_determines": key_determines,
        "sorted_by": sorted_by,
        "partition_by": partition_by,
        "layout": layout.unwrap_or("analytical"),
    });
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(&declared).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&declared).unwrap()),
        _ => {
            println!("{}", format!("Declared {catalog}.{schema}.{table}").green());
            if key.is_empty() {
                println!(
                    "{}",
                    "no key — loads with replace and append only. A key is fixed at \
                     declaration and cannot be added later, so declare the next \
                     table with --key if you need delete/update/upsert on it."
                        .dark_grey()
                );
            } else {
                println!("key:     {}", key.join(", "));
            }
            if !key_determines.is_empty() {
                println!("determined by key: {}", key_determines.join(", "));
            }
            // Sort and partition are fixed once the table exists, so echo what
            // the server accepted — there is no second chance to check.
            if !sorted_by.is_empty() {
                println!("sorted:  {}", describe_sort_keys(&sorted_by));
            }
            if !partition_by.is_empty() {
                println!("parts:   {}", describe_partition_keys(&partition_by));
            }
            if let Some(layout) = layout {
                println!("layout:  {layout}");
            }
        }
    }
}

/// Render sort keys for the table output, e.g. `created_at desc, id`.
/// A key with no explicit direction prints bare, matching what was sent.
fn describe_sort_keys(keys: &[serde_json::Value]) -> String {
    keys.iter()
        .map(|k| {
            let column = k["column"].as_str().unwrap_or_default();
            match k["direction"].as_str() {
                Some(dir) => format!("{column} {dir}"),
                None => column.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render partition keys for the table output, e.g. `created_at:year,
/// created_at:month, region`. `identity` prints as the bare column, since the
/// partition is the value itself.
fn describe_partition_keys(keys: &[serde_json::Value]) -> String {
    keys.iter()
        .map(|k| {
            let column = k["column"].as_str().unwrap_or_default();
            match k["transform"].as_str() {
                Some("identity") | None => column.to_string(),
                Some(t) => format!("{column}:{t}"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Declare `table` in `schema` on an existing instant database, via
/// `POST /databases/{id}/schemas/{schema}/tables`, with `body` carrying the
/// name and whatever key/layout the caller declared.
///
/// Declares the schema first when the server says it is missing: the table
/// route 404s with "Schema '<name>' is not declared" for a schema the database
/// was never created with. An already-declared table comes back 409, which is
/// left to the caller — re-declaring is a real conflict here, since the
/// existing table's key and layout are fixed and this call would not change
/// them. `tables remove` does not clear the declaration either: the table
/// leaves the listing but the name stays declared and still 409s, so a key
/// cannot be retrofitted onto a table that was declared without one.
fn declare_table(
    api: &Api,
    database_id: &str,
    schema: &str,
    body: &serde_json::Value,
) -> (reqwest::StatusCode, String) {
    let tables_path = format!("/databases/{database_id}/schemas/{schema}/tables");
    let (status, resp) = api
        .post_raw(&tables_path, body)
        .unwrap_or_else(|e| e.exit());

    if status.as_u16() == 404 && crate::util::api_error(resp.clone()).contains("not declared") {
        let (s_status, s_resp) = api
            .post_raw(
                &format!("/databases/{database_id}/schemas"),
                &serde_json::json!({ "name": schema }),
            )
            .unwrap_or_else(|e| e.exit());
        // A concurrent declaration of the same schema (409) is not a failure —
        // the schema exists either way, which is all the retry needs.
        if !s_status.is_success() && s_status.as_u16() != 409 {
            return (s_status, s_resp);
        }
        return api
            .post_raw(&tables_path, body)
            .unwrap_or_else(|e| e.exit());
    }

    (status, resp)
}

/// Body for a load from a staged upload.
///
/// `format` is omitted when `None` so the server resolves the format itself,
/// from the upload's recorded content type and then from the bytes. `key` is
/// omitted when empty, which tells the server to use the key the table was
/// declared with; it is ignored outside the keyed modes.
pub fn load_table_request(
    upload_id: &str,
    mode: &str,
    format: Option<&str>,
    key: &[String],
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "mode": mode,
        "upload_id": upload_id,
    });
    if let Some(f) = format {
        body["format"] = serde_json::json!(f);
    }
    if !key.is_empty() {
        body["key"] = serde_json::json!(key);
    }
    body
}

/// Body for a load from a persisted query result.
///
/// No `format`: a stored result is always parquet, and the server rejects the
/// field alongside `result_id`.
pub fn load_table_request_from_result(
    result_id: &str,
    mode: &str,
    key: &[String],
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "mode": mode,
        "result_id": result_id,
    });
    if !key.is_empty() {
        body["key"] = serde_json::json!(key);
    }
    body
}

/// The wait a load 409 asks for, or `None` when the 409 is not the table lock.
///
/// Loads into one table are serialised server-side; a second writer gets a 409
/// whose code is `RESOURCE_LOCKED` and whose `Retry-After` says how long to
/// hold off. Matched on the code, never the message: a permanent `CONFLICT`
/// (idempotency-key reuse, a catalog scoped elsewhere) is also a 409 and must
/// not be retried. A missing or unparsable `Retry-After` falls back to
/// [`LOCK_RETRY_FALLBACK`] — the lock is still transient without it.
pub fn lock_retry_after(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) -> Option<std::time::Duration> {
    if status != reqwest::StatusCode::CONFLICT {
        return None;
    }
    let code = serde_json::from_str::<serde_json::Value>(body).ok()?;
    if code["error"]["code"].as_str() != Some("RESOURCE_LOCKED") {
        return None;
    }
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or(LOCK_RETRY_FALLBACK);
    Some(secs)
}

/// Wait between load attempts when the lock 409 carries no usable
/// `Retry-After`. Matches what the server advertises today.
pub const LOCK_RETRY_FALLBACK: std::time::Duration = std::time::Duration::from_secs(5);

/// `POST` a load, retrying while the table is held by another load.
///
/// Every attempt is the same request — a load is idempotent per upload, and
/// the server either ran it or rejected it outright — so repeating it is safe.
/// Retries stop at `retry_timeout_secs` after the first attempt; the final 409
/// is then returned as-is so the caller renders the server's own message. A
/// timeout of `0` sends exactly once. `on_wait` is told each pause before it
/// happens, so a long wait is never silent.
pub fn post_load_with_retry(
    api: &Api,
    path: &str,
    body: &serde_json::Value,
    retry_timeout_secs: u64,
    mut on_wait: impl FnMut(std::time::Duration),
) -> Result<(reqwest::StatusCode, String), ApiError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(retry_timeout_secs);
    loop {
        let (status, headers, resp_body) = api.post_raw_with_headers(path, body)?;
        let Some(wait) = lock_retry_after(status, &headers, &resp_body) else {
            return Ok((status, resp_body));
        };
        // The deadline bounds the whole wait, so a pause that would overrun it
        // is not taken: better to report "still busy" on time than late.
        if std::time::Instant::now() + wait > deadline {
            return Ok((status, resp_body));
        }
        on_wait(wait);
        std::thread::sleep(wait);
    }
}

/// The load-request `format` implied by `name`'s extension, or `None` when the
/// extension names nothing we recognise.
///
/// `None` is not an error: an upload announcing an unrecognised content type is
/// sniffed server-side, so the load simply omits `format` and lets the server
/// decide. `--format` overrides this either way.
pub fn format_for_path(name: &str) -> Option<&'static str> {
    // Shares `extension_of` with the content type the upload announces, so the
    // two can never disagree about what a name means.
    match crate::client::sdk::extension_of(name)
        .to_ascii_lowercase()
        .as_str()
    {
        "parquet" => Some("parquet"),
        "csv" => Some("csv"),
        "json" | "jsonl" | "ndjson" => Some("json"),
        _ => None,
    }
}

fn table_rows(catalog: &str, tables: Vec<InfoTable>) -> Vec<TableRow> {
    tables
        .into_iter()
        .map(|t| TableRow {
            full_name: format!("{catalog}.{}.{}", t.schema, t.table),
            schema: t.schema,
            table: t.table,
            synced: t.synced,
            last_sync: t.last_sync,
        })
        .collect()
}

/// The shared indicatif progress-bar template for an upload: a spinner, a
/// byte-granular bar, the bytes-done / total, and an ETA.
fn upload_progress_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})",
    )
    .unwrap()
    .progress_chars("=>-")
}

/// Upload an already-on-disk data file via the SDK's presigned direct-to-
/// storage flow, driving a single aggregate progress bar from the SDK's
/// byte-granular progress callback. Returns the finalized upload id, or the
/// seam's error (a `501 PRESIGN_UNSUPPORTED` surfaces an actionable message,
/// not a fallback). The caller decides how to surface failure — `--url` must
/// clean up its temp file before exiting, so this returns rather than exits.
fn upload_data_path(
    api: &Api,
    path: &Path,
    content_type: &str,
    size: u64,
) -> Result<String, ApiError> {
    let pb = ProgressBar::new(size);
    pb.set_style(upload_progress_style());

    // The SDK reports cumulative `(done, total)`; mirror it onto the bar. We
    // `set_length(total)` defensively so the bar tracks the SDK's own notion of
    // total even though it equals `size` here.
    let cb_pb = pb.clone();
    let progress: hotdata::UploadProgress = std::sync::Arc::new(move |done, total| {
        cb_pb.set_length(total);
        cb_pb.set_position(done);
    });

    let result = api.upload(path, content_type, progress);
    pb.finish_and_clear();
    result
}

/// Upload `path`, announcing the content type its extension implies, and
/// return the upload id with the `format` the load should carry. No extension
/// is rejected: an unrecognised one announces `application/octet-stream`,
/// which the load sniffs.
///
/// `format` is the one already resolved from `--format` and the source's own
/// extension. It comes back unchanged unless the file was a JSON shape the
/// load cannot read and was rewritten — see [`json_source_rewrite`] — in which
/// case the upload is newline-delimited json and says so.
fn upload_data_file<'a>(
    api: &Api,
    path: &str,
    format: Option<&'a str>,
) -> (String, Option<&'a str>) {
    let source = Path::new(path);
    match json_source_rewrite(source, format).unwrap_or_else(|e| e.exit()) {
        Some(rewritten) => (
            upload_rewritten_json(api, rewritten).unwrap_or_else(|e| e.exit()),
            Some("json"),
        ),
        None => {
            let file_size = match std::fs::metadata(path) {
                Ok(m) => m.len(),
                Err(e) => {
                    eprintln!("error opening file '{path}': {e}");
                    std::process::exit(1);
                }
            };

            let id = upload_data_path(
                api,
                source,
                crate::client::sdk::content_type_for_path(path),
                file_size,
            )
            .unwrap_or_else(|e| e.exit());
            (id, format)
        }
    }
}

/// The newline-delimited rewrite of `path` a load needs, or `None` when the
/// file can be uploaded as it stands.
///
/// A `json` load reads one JSON value per line, and a `.json` file on disk is
/// as often an array of objects or a single pretty-printed document. Both are
/// rewritten here, so the shape inside the file is not something the caller has
/// to know or convert first. Everything else is untouched: parquet and csv are
/// not JSON, and already-newline-delimited json is what the load wants.
///
/// Errors are [`ApiError::Transport`] so the caller can clean up a staged
/// download before surfacing them.
fn json_source_rewrite(
    path: &Path,
    format: Option<&str>,
) -> Result<Option<tempfile::NamedTempFile>, ApiError> {
    use crate::commands::json_rows;
    use std::io::{BufReader, BufWriter, Read, Seek};

    let fail = |msg: String| ApiError::Transport(msg);
    // Only a json load reads rows off lines, so a source that names another
    // format is left alone without being opened at all.
    if matches!(format, Some(f) if f != "json") {
        return Ok(None);
    }

    let mut file = std::fs::File::open(path)
        .map_err(|e| fail(format!("error opening file '{}': {e}", path.display())))?;

    // The shape is read off the first record, never the whole file, so a large
    // newline-delimited source costs one short read to leave alone.
    let mut head = Vec::new();
    Read::by_ref(&mut file)
        .take(json_rows::SNIFF_BYTES as u64)
        .read_to_end(&mut head)
        .map_err(|e| fail(format!("error reading '{}': {e}", path.display())))?;

    if !load_reads_json(format, &head) {
        return Ok(None);
    }
    let shape = json_rows::shape_of(&head);
    if !shape.needs_rewrite() {
        return Ok(None);
    }

    file.rewind()
        .map_err(|e| fail(format!("error reading '{}': {e}", path.display())))?;
    let temp = tempfile::Builder::new()
        .prefix("hotdata-upload-")
        // Names the rewrite for what it holds: the upload announces the ndjson
        // content type this extension implies.
        .suffix(".jsonl")
        .tempfile()
        .map_err(|e| fail(format!("error creating a temp file: {e}")))?;

    let spinner = crate::util::spinner("Reading json...");
    let rows = json_rows::to_ndjson(shape, BufReader::new(file), BufWriter::new(temp.as_file()));
    spinner.finish_and_clear();

    match rows {
        Ok(0) => Err(fail(format!(
            "error: '{}' carries no json rows",
            path.display()
        ))),
        Ok(_) => Ok(Some(temp)),
        Err(msg) => Err(fail(format!(
            "error reading json from '{}': {msg}",
            path.display()
        ))),
    }
}

/// Whether the load will read this source as JSON, given the `format` already
/// resolved from `--format` and the source's extension.
///
/// An unresolved format sends no `format` at all and leaves the server to read
/// the bytes, which it reads as csv — a leading `[` then fails as a one-column
/// csv rather than as json. So a source that plainly opens a JSON array is
/// claimed as json here even with no extension to say so, which is the
/// `--url`-without-a-file-name case.
fn load_reads_json(format: Option<&str>, head: &[u8]) -> bool {
    match format {
        Some(f) => f == "json",
        None => {
            crate::commands::json_rows::shape_of(head) == crate::commands::json_rows::Shape::Array
        }
    }
}

/// Upload a newline-delimited rewrite, announcing the ndjson content type its
/// `.jsonl` name implies, and delete it before returning — on both arms, for
/// the reason [`upload_temp_file`] documents.
fn upload_rewritten_json(api: &Api, temp: tempfile::NamedTempFile) -> Result<String, ApiError> {
    upload_temp_file(temp, |path| {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let name = path.to_string_lossy();
        upload_data_path(
            api,
            path,
            crate::client::sdk::content_type_for_path(&name),
            size,
        )
    })
}

/// Download `url` and upload it, announcing the content type the URL's own
/// extension implies — the staged temp file's name is generated and says
/// nothing about the bytes. Returns the upload id and the `format` the load
/// should carry, which [`upload_data_file`] documents.
fn upload_data_url<'a>(api: &Api, url: &str, format: Option<&'a str>) -> (String, Option<&'a str>) {
    // The presigned upload needs a seekable, size-known source (the SDK opens
    // the path, declares its byte count, and PUTs it directly to storage), so
    // download the URL to a temp file first, then upload that file on the same
    // path as `--file`. The temp file is removed before this returns on both
    // success and failure (see `upload_temp_file`).
    let resp = match reqwest::blocking::get(url) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error fetching '{url}': {e}");
            std::process::exit(1);
        }
    };

    if !resp.status().is_success() {
        eprintln!(
            "error: remote server returned {} for '{url}'",
            resp.status()
        );
        std::process::exit(1);
    }

    let content_length = resp.content_length();
    // Download progress: a byte bar when the length is known, else a spinner.
    let dl_pb = match content_length {
        Some(len) => {
            let pb = ProgressBar::new(len);
            pb.set_style(upload_progress_style());
            pb
        }
        None => {
            let pb = ProgressBar::new_spinner();
            pb.set_style(
                ProgressStyle::with_template("{spinner:.green} {bytes} downloaded ({elapsed})")
                    .unwrap(),
            );
            pb
        }
    };

    // The staged name carries the source URL's own extension, or none when the
    // URL has none. It is advisory — the load resolves the format from the
    // recorded content type and then the bytes, never the file name — but a
    // staged name should not claim a format it cannot know.
    let suffix = match crate::client::sdk::extension_of(url) {
        "" => String::new(),
        ext => format!(".{ext}"),
    };
    let temp = match download_to_temp(resp, &suffix, &dl_pb) {
        Ok(t) => t,
        Err(e) => {
            dl_pb.finish_and_clear();
            eprintln!("error downloading '{url}': {e}");
            std::process::exit(1);
        }
    };
    dl_pb.finish_and_clear();

    let url_content_type = crate::client::sdk::content_type_for_path(url);
    // The download is reshaped on the same terms as a local `--file`: a json
    // array or a pretty-printed document becomes newline-delimited json before
    // it goes up, and the rewrite is what gets uploaded — with the download
    // deleted the moment the rewrite exists, so only one copy is on disk for
    // the length of the upload.
    let (source, rewritten) = download_to_upload(temp, |path| json_source_rewrite(path, format))
        .unwrap_or_else(|e| e.exit());

    let id = upload_temp_file(source, |path| {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        // The rewrite's own `.jsonl` name announces ndjson; an untouched
        // download is announced by the URL, whose extension is authoritative
        // where the staged name is only advisory.
        let staged = path.to_string_lossy();
        let content_type = if rewritten {
            crate::client::sdk::content_type_for_path(&staged)
        } else {
            url_content_type
        };
        upload_data_path(api, path, content_type, size)
    })
    .unwrap_or_else(|e| e.exit());

    (id, if rewritten { Some("json") } else { format })
}

/// The file a staged download should upload — itself, or the rewrite that
/// replaced it — and whether it was rewritten.
///
/// A rewrite makes the download dead weight, so it is deleted here rather than
/// held until the upload returns: a 5 GB json array would otherwise need 10 GB
/// of temp space for the length of the upload, and fail with ENOSPC on a small
/// runner. A download that needed no rewrite is still the thing to upload, so
/// it survives. Either way nothing outlives an error, for the reason
/// [`upload_temp_file`] documents: the caller exits without unwinding.
fn download_to_upload<R>(
    download: tempfile::NamedTempFile,
    rewrite: R,
) -> Result<(tempfile::NamedTempFile, bool), ApiError>
where
    R: FnOnce(&Path) -> Result<Option<tempfile::NamedTempFile>, ApiError>,
{
    match rewrite(download.path()) {
        Ok(Some(rewritten)) => {
            // Deleted before the upload starts, not after it ends.
            drop(download);
            Ok((rewritten, true))
        }
        Ok(None) => Ok((download, false)),
        Err(e) => {
            drop(download);
            Err(e)
        }
    }
}

/// Upload an already-downloaded temp file, guaranteeing the file is deleted
/// before returning — on both success and failure.
///
/// The temp file MUST be cleaned up here, on return, rather than left to a
/// guard in the caller's scope: the caller exits the process via
/// [`ApiError::exit`] (`std::process::exit`) on the `Err` arm, and
/// `process::exit` runs no destructors. Owning `temp` in this function means it
/// drops (deleting a potentially multi-GB download) before the caller can exit.
fn upload_temp_file<T, F>(temp: tempfile::NamedTempFile, upload: F) -> Result<T, ApiError>
where
    F: FnOnce(&Path) -> Result<T, ApiError>,
{
    let result = upload(temp.path());
    // Delete now, while still inside this function, so cleanup precedes any
    // `process::exit` the caller performs on `Err`.
    drop(temp);
    result
}

/// Stream a blocking HTTP response body to a freshly created temp file named
/// with `suffix`, advancing `pb` as bytes land. Returns the open [`NamedTempFile`], which
/// deletes the file on drop. Created atomically with `O_EXCL` + 0600 perms via
/// `tempfile`, so it can't be redirected by a pre-planted symlink.
fn download_to_temp(
    resp: reqwest::blocking::Response,
    suffix: &str,
    pb: &ProgressBar,
) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;

    let mut temp = tempfile::Builder::new()
        .prefix("hotdata-upload-")
        .suffix(suffix)
        .tempfile()?;

    let mut reader = pb.wrap_read(resp);
    std::io::copy(&mut reader, temp.as_file_mut())?;
    temp.as_file_mut().flush()?;
    Ok(temp)
}

fn collect_tables(
    api: &Api,
    connection_id: &str,
    schema: Option<&str>,
    table: Option<&str>,
    limit: Option<u32>,
    cursor: Option<&str>,
) -> (Vec<InfoTable>, bool, Option<String>) {
    // When limit/cursor are provided do a single paged fetch; otherwise exhaust all pages.
    if limit.is_some() || cursor.is_some() {
        let resp = crate::client::sdk::block(api.client().information_schema().get(
            Some(connection_id),
            schema,
            table,
            None,
            limit.map(|l| l as i32),
            cursor,
        ))
        .unwrap_or_else(|e| e.exit());
        let mut out: Vec<InfoTable> = resp
            .tables
            .into_iter()
            .map(|t| InfoTable {
                schema: t.schema,
                table: t.table,
                synced: t.synced,
                last_sync: t.last_sync.flatten(),
            })
            .collect();
        out.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.table.cmp(&b.table)));
        return (out, resp.has_more, resp.next_cursor.flatten());
    }

    let mut out = Vec::new();
    let mut page_cursor: Option<String> = None;
    loop {
        let resp = crate::client::sdk::block(api.client().information_schema().get(
            Some(connection_id),
            schema,
            table,
            None,
            None,
            page_cursor.as_deref(),
        ))
        .unwrap_or_else(|e| e.exit());
        out.extend(resp.tables.into_iter().map(|t| InfoTable {
            schema: t.schema,
            table: t.table,
            synced: t.synced,
            last_sync: t.last_sync.flatten(),
        }));
        if !resp.has_more {
            break;
        }
        let Some(c) = resp.next_cursor.flatten() else {
            break;
        };
        page_cursor = Some(c);
    }
    out.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.table.cmp(&b.table)));
    (out, false, None)
}

pub fn list(workspace_id: &str, format: &str, limit: Option<u32>, cursor: Option<&str>) {
    let api = Api::new(Some(workspace_id));
    // One page, user-paginated (like `tables list` / `queries list`). Name/
    // catalog resolution and the whole-workspace `indexes list` scan still see
    // every database — they drain all pages internally via list_all_databases;
    // only this display command pages.
    let resp = block_with_wakeup(
        &api,
        "Loading databases...",
        api.client()
            .databases()
            .list(limit.map(|l| l as i32), cursor, None, None),
    )
    .unwrap_or_else(|e| e.exit());
    let has_more = resp.has_more.flatten().unwrap_or(false);
    // Take next_cursor before moving the rows out below — no clone needed.
    let next_cursor = resp.next_cursor.flatten();
    // Server returns newest-first; keep that order so the cursor continuation is
    // coherent (no client re-sort across pages).
    let databases: Vec<DatabaseSummary> = resp
        .databases
        .into_iter()
        .map(DatabaseSummary::from)
        .collect();

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&databases).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&databases).unwrap()),
        "table" => {
            if databases.is_empty() {
                use crossterm::style::Stylize;
                eprintln!("{}", "No databases found.".dark_grey());
                eprintln!(
                    "{}",
                    "Create one with: hotdata databases create --catalog <alias>".dark_grey()
                );
            } else {
                let current = crate::config::load_current_database("default", workspace_id);
                let rows: Vec<Vec<String>> = databases
                    .iter()
                    .map(|d| {
                        let marker = if current.as_deref() == Some(d.id.as_str()) {
                            "*"
                        } else {
                            ""
                        };
                        vec![
                            marker.to_string(),
                            d.id.clone(),
                            d.name.as_deref().unwrap_or("-").to_string(),
                            d.created_at
                                .as_deref()
                                .map(crate::util::format_date)
                                .unwrap_or_else(|| "-".to_string()),
                        ]
                    })
                    .collect();
                crate::output::table::print(&["CURRENT", "ID", "NAME", "CREATED"], &rows);
            }
        }
        _ => unreachable!(),
    }

    if has_more {
        use crossterm::style::Stylize;
        eprintln!(
            "{}",
            format!(
                "More results available. Use --cursor {} to fetch the next page.",
                next_cursor.as_deref().unwrap_or("")
            )
            .dark_grey()
        );
    }
}

/// Serialized shape for `databases count -o json|yaml`.
///
/// The field stays `count` even though the endpoint answers with `total`: this
/// is the CLI's own output contract, and `hotdata databases count` returning
/// `{"count": N}` is what reads naturally at the command line. The API needs
/// the other name because its list response already spends `count` on a page
/// size.
#[derive(Serialize)]
struct DatabaseCount {
    count: i64,
}

/// Total number of instant databases in the workspace.
///
/// One request. The list endpoint's `count` field is a page size, not a
/// workspace total, so this used to drain every page and take the length —
/// which cost a round trip per 100 databases and threw every row away on
/// arrival. `GET /v1/databases/count` answers it in a single indexed query.
fn count_databases(api: &Api) -> Result<i64, ApiError> {
    block_with_wakeup(
        api,
        "Counting databases...",
        api.client().databases().count(None, None),
    )
    .map(|resp| resp.total)
}

pub fn count(workspace_id: &str, format: &str) {
    let api = Api::new(Some(workspace_id));
    let count = count_databases(&api).unwrap_or_else(|e| e.exit());

    match format {
        "json" => println!(
            "{}",
            serde_json::to_string_pretty(&DatabaseCount { count }).unwrap()
        ),
        "yaml" => print!(
            "{}",
            serde_yaml::to_string(&DatabaseCount { count }).unwrap()
        ),
        // Bare integer, nothing else, so $(hotdata databases count) is directly
        // usable in scripts. Zero is the answer for an empty workspace — no
        // "No databases found." hint like `list` has.
        "table" => println!("{count}"),
        _ => unreachable!(),
    }
}

pub fn get(workspace_id: &str, id_or_name: &str, format: &str) {
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, id_or_name);

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&db).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&db).unwrap()),
        "table" => {
            use crossterm::style::Stylize;
            let label = |l: &str| format!("{:<24}", l).dark_grey().to_string();
            println!("{}{}", label("id:"), db.id.clone().dark_cyan());
            if let Some(n) = &db.name {
                println!("{}{}", label("name:"), n.clone().cyan());
            }
            if let Some(c) = &db.default_catalog {
                println!("{}{}", label("catalog:"), c.clone().cyan());
            }
            if let Some(ts) = &db.created_at {
                println!(
                    "{}{}",
                    label("created_at:"),
                    crate::util::format_date(ts).dark_grey()
                );
            }
            println!(
                "{}{}",
                label("catalog id:"),
                db.default_connection_id.clone().dark_cyan()
            );
            if let Some(f) = &db.forked_from {
                println!("{}{}", label("forked_from:"), forked_from_row(f));
                if let Some(d) = &f.description {
                    println!(
                        "{}{}",
                        label("fork description:"),
                        indent_continuation(d, 24)
                    );
                }
            }
            let catalog = db
                .default_catalog
                .as_deref()
                .or(db.name.as_deref())
                .unwrap_or("default");
            println!(
                "{}{}",
                label("sql_prefix:"),
                format!("{catalog}.{{schema}}.{{table}}").green()
            );
            if !db.attachments.is_empty() {
                println!("{}({})", label("attached databases:"), db.attachments.len());
                for a in &db.attachments {
                    let alias = a
                        .alias
                        .as_deref()
                        .map(|al| format!(" as {al}"))
                        .unwrap_or_default();
                    println!(
                        "  {}{}",
                        a.connection_id.clone().dark_cyan(),
                        alias.dark_grey()
                    );
                }
            }
        }
        _ => unreachable!(),
    }
}

/// Attach another instant database's catalog to this one, so its live tables
/// are visible inside this database's query scope (cross-database joins
/// without exporting data). Defaults to the current database.
pub fn attach(workspace_id: &str, catalog: &str, database: Option<&str>, alias: Option<&str>) {
    use crossterm::style::Stylize;

    let database = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &database);
    let where_ = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or(&db.id);

    // Resolve + attach via the exiting paths (mirroring `detach`): a bad name
    // exits with the resolver's message, and an API failure goes through
    // `ApiError::exit`, which upgrades a masked 401/403 into the re-auth hint.
    // (The non-fatal `create --attach` loop uses `attach_connection` instead.)
    let connection_id = crate::commands::connections::resolve_connection_id(&api, catalog);
    send_attach(&api, &db.id, connection_id, alias).unwrap_or_else(|e| e.exit());

    match alias {
        Some(a) => println!(
            "{}",
            format!(
                "Attached '{catalog}' to database '{where_}' as '{a}'.\n\
                 Query: hotdata query \"SELECT * FROM {a}.<schema>.<table> LIMIT 10\" -d {where_}"
            )
            .green()
        ),
        None => println!(
            "{}",
            format!(
                "Attached '{catalog}' to database '{where_}'. It answers to its own \
                 catalog alias; run `hotdata databases {where_}` to see what is attached."
            )
            .green()
        ),
    }
}

/// Detach a previously attached database, withdrawing visibility without
/// deleting anything. Defaults to the current database.
pub fn detach(workspace_id: &str, catalog: &str, database: Option<&str>) {
    use crossterm::style::Stylize;

    let database = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &database);
    let where_ = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or(&db.id)
        .to_string();
    // Detach is keyed by the underlying connection id, but a user who attached
    // `github=gh` will naturally type `detach gh`. Resolve an attachment alias to
    // its connection id first; otherwise treat the argument as a catalog
    // name/id like everywhere else.
    let connection_id = db
        .attachments
        .iter()
        .find(|a| a.alias.as_deref() == Some(catalog))
        .map(|a| a.connection_id.clone())
        .unwrap_or_else(|| crate::commands::connections::resolve_connection_id(&api, catalog));

    block(
        api.client()
            .databases()
            .detach_catalog(&db.id, &connection_id),
    )
    .unwrap_or_else(|e| e.exit());

    println!(
        "{}",
        format!("Detached '{catalog}' from database '{where_}'.").green()
    );
}

/// Parse one `--attach` entry into `(connection, alias)`. `conn=alias` sets an
/// explicit SQL alias; a bare `conn` leaves the alias to default to the
/// connection's name. The connection part is a name or id resolved later.
fn parse_attach_spec(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once('=') {
        Some((conn, alias)) => (conn.trim(), Some(alias.trim())),
        None => (spec.trim(), None),
    }
}

/// POST the attach request for an already-resolved `connection_id`. The single
/// place the `AttachDatabaseCatalogRequest` (incl. the double-Option alias) is
/// built, so the standalone `attach` command and the `create --attach` loop
/// share one request shape while handling the error differently (exit vs warn).
fn send_attach(
    api: &Api,
    database_id: &str,
    connection_id: String,
    alias: Option<&str>,
) -> Result<(), ApiError> {
    let mut request = hotdata::models::AttachDatabaseCatalogRequest::new(connection_id);
    request.alias = alias.map(|a| Some(a.to_string()));
    block(
        api.client()
            .databases()
            .attach_catalog(database_id, request),
    )
    .map(|_| ())
}

/// Attach a connection (by name or id) as a catalog on `database_id`, returning
/// the resolved connection id or `Err(message)` on a bad connection name/id or a
/// failed attach.
///
/// Returns the error (rather than exiting) so `create --attach` can warn on one
/// bad spec and still process the rest. Uses [`try_resolve_connection_id`] for
/// the same reason — `resolve_connection_id` would `process::exit` on an unknown
/// name and abort the whole `create` mid-loop. The standalone `attach` command
/// does NOT use this — it wants the auth-aware [`ApiError::exit`], so it calls
/// `resolve_connection_id` + [`send_attach`] directly.
fn attach_connection(
    api: &Api,
    database_id: &str,
    connection: &str,
    alias: Option<&str>,
) -> Result<String, String> {
    let connection_id = crate::commands::connections::try_resolve_connection_id(api, connection)?;
    send_attach(api, database_id, connection_id.clone(), alias).map_err(|e| e.message())?;
    Ok(connection_id)
}

#[allow(clippy::too_many_arguments)]
pub fn create(
    workspace_id: &str,
    name: Option<&str>,
    catalog: Option<&str>,
    schema: &str,
    tables: &[String],
    expires_at: Option<&str>,
    attach: &[String],
    if_not_exists: bool,
    format: &str,
) {
    use crossterm::style::Stylize;

    let request =
        create_database_typed_request(name, catalog, schema, tables, expires_at, if_not_exists);

    let api = Api::new(Some(workspace_id));
    let resp = if format == "table" {
        block_with_wakeup(
            &api,
            "Creating database...",
            api.client().databases().create(request),
        )
    } else {
        block(api.client().databases().create(request))
    }
    .unwrap_or_else(|e| e.exit());

    // With `--if-not-exists` the server says whether it created or found the
    // database; `created` is absent on older servers, which never return an
    // existing one here, so absent reads as created.
    let created = resp.created.flatten().unwrap_or(true);

    // Attach requested connection catalogs onto the fresh database so a single
    // `databases create --attach …` lands a cross-source-ready context. A failed
    // attach is surfaced but non-fatal: the database exists and is usable.
    let attached: Vec<String> = attach
        .iter()
        .filter_map(|spec| {
            let (connection, alias) = parse_attach_spec(spec);
            match attach_connection(&api, &resp.id, connection, alias) {
                Ok(_) => Some(match alias {
                    Some(a) => format!("{connection} (as {a})"),
                    None => connection.to_string(),
                }),
                Err(e) => {
                    eprintln!(
                        "{}",
                        format!("warning: could not attach '{connection}': {e}").yellow()
                    );
                    None
                }
            }
        })
        .collect();

    let result = CreateDatabaseResponse {
        id: resp.id,
        name: resp.name.flatten(),
        default_catalog: Some(resp.default_catalog),
        default_connection_id: resp.default_connection_id,
        expires_at: resp.expires_at.flatten(),
        // Never set on a plain create; mapped anyway so the shape can't drift
        // from fork's if the server ever returns an existing fork here.
        forked_from: resp.forked_from.flatten().map(|f| ForkedFrom::from(*f)),
        // Only meaningful with `--if-not-exists`, where a script branches on it.
        created: if if_not_exists { Some(created) } else { None },
    };

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&result).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&result).unwrap()),
        "table" => {
            if created {
                println!("{}", "Database created".green());
            } else {
                println!("{}", "Database already exists".green());
            }
            if let Some(n) = &result.name {
                println!("name:        {}", n.clone().cyan());
            }
            if let Some(c) = &result.default_catalog {
                println!("catalog:     {}", c.clone().cyan());
            }
            println!("id:          {}", result.id);
            if let Some(exp) = &result.expires_at {
                println!("expires_at:  {exp}");
            }
            if !attached.is_empty() {
                println!("attached:    {}", attached.join(", ").cyan());
            }
            println!();
            let catalog = result
                .default_catalog
                .as_deref()
                .or(result.name.as_deref())
                .unwrap_or("default");
            println!(
                "{}",
                format!(
                    concat!(
                        "Make it the current database (create does not switch):\n",
                        "  hotdata databases use {1}\n",
                        "\nLoad a table (csv, json, or parquet):\n",
                        "  hotdata databases load --database {1} --table <table> --file <path>\n",
                        "  hotdata databases load --database {1} --table <table> --url <url>\n",
                        "\nQuery with:\n",
                        "  hotdata query -d {1} \"SELECT * FROM {0}.public.<table> LIMIT 10\"\n",
                        "\n  Tip: column names are case-sensitive — wrap uppercase names in double quotes",
                    ),
                    catalog,
                    result.id
                )
                .dark_grey()
            );
        }
        _ => unreachable!(),
    }
}

/// Print a fork failure and exit. Preserves the server's message verbatim and,
/// for the parquet-backed-source 400, appends a recovery hint. Non-status
/// (transport) errors fall through to the shared [`ApiError::exit`] path.
fn fork_error_exit(e: ApiError) -> ! {
    use crossterm::style::Stylize;
    if let ApiError::Status { ref body, status } = e {
        let msg = crate::util::api_error(body.clone());
        eprintln!("{}", msg.clone().red());
        // A 5xx names no cause, so give the user something to report.
        if let Some(hint) = crate::client::sdk::server_error_trace_hint(status) {
            eprintln!("{}", hint.dark_grey());
        }
        // Pre-DuckLake (parquet-backed) databases can't be forked; recreating
        // the database and reloading its data is the migration path.
        if msg.contains("storage backend") || msg.contains("DuckLake") {
            eprintln!(
                "{}",
                "hint: databases created before DuckLake storage can't be forked — \
                 recreate the database and reload its data to get a forkable one."
                    .dark_grey()
            );
        }
        std::process::exit(1);
    }
    e.exit()
}

pub fn fork(
    workspace_id: &str,
    database: Option<&str>,
    name: Option<&str>,
    expires_at: Option<&str>,
    description: Option<&str>,
    format: &str,
) {
    use crossterm::style::Stylize;

    let source = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &source);

    let request = fork_database_request(
        name,
        db.name.as_deref().or(db.default_catalog.as_deref()),
        expires_at,
        description,
    );

    // The copy is synchronous but bucket-internal (server-side object copy, no
    // bytes through the pod), so it rides the default request timeout. Routed
    // through the same typed `databases()` handle as create/get/list/delete.
    let resp = if format == "table" {
        block_with_wakeup(
            &api,
            "Forking database...",
            api.client().databases().fork(&db.id, request),
        )
    } else {
        block(api.client().databases().fork(&db.id, request))
    }
    .unwrap_or_else(|e| fork_error_exit(e));

    let result = CreateDatabaseResponse {
        id: resp.id,
        name: resp.name.flatten(),
        default_catalog: Some(resp.default_catalog),
        default_connection_id: resp.default_connection_id,
        expires_at: resp.expires_at.flatten(),
        forked_from: resp.forked_from.flatten().map(|f| ForkedFrom::from(*f)),
        created: None,
    };

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&result).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&result).unwrap()),
        "table" => {
            println!("{}", "Database forked".green());
            if let Some(n) = &result.name {
                println!("name:        {}", n.clone().cyan());
            }
            if let Some(c) = &result.default_catalog {
                println!("catalog:     {}", c.clone().cyan());
            }
            println!("id:          {}", result.id);
            // Prefer the server's provenance record (it carries the copied
            // snapshot); the resolved source id is the fallback for servers
            // that predate lineage.
            match &result.forked_from {
                Some(f) => println!("forked_from: {}", forked_from_row(f)),
                None => println!("forked_from: {}", db.id),
            }
            if let Some(d) = result
                .forked_from
                .as_ref()
                .and_then(|f| f.description.as_deref())
            {
                println!("description: {}", indent_continuation(d, 13));
            }
            // Always printed, "never" included: with --expires-at omitted a
            // still-future expiry on the source is silently inherited.
            println!(
                "expires_at:  {}",
                result.expires_at.as_deref().unwrap_or("never")
            );
            println!();
            let catalog = result
                .default_catalog
                .as_deref()
                .or(result.name.as_deref())
                .unwrap_or("default");
            println!(
                "{}",
                format!(
                    concat!(
                        "The source is unchanged, and your current database did not change.\n",
                        "It answers to the same catalog alias as its source inside its own scope.\n",
                        "Indexes are not carried over — recreate them on the fork if needed.\n",
                        "\nSwitch to the fork:\n",
                        "  hotdata databases use {1}\n",
                        "\nOr query it once without switching:\n",
                        "  hotdata query -d {1} \"SELECT * FROM {0}.public.<table> LIMIT 10\"",
                    ),
                    catalog,
                    result.id
                )
                .dark_grey()
            );
        }
        _ => unreachable!(),
    }
}

/// One generation in a lineage response — an ancestor up the fork chain, or a
/// database forked directly from the one being asked about. The server sends
/// the same shape for both lists.
#[derive(Clone, Serialize)]
struct LineageEntry {
    database_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Version of the source's data that the fork copied — a point in time,
    /// not a revision count.
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    forked_at: Option<String>,
    /// Why the fork was taken, as given at fork time.
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// False once that database has been deleted; its place in the record is
    /// kept either way.
    exists: bool,
}

impl From<hotdata::models::LineageAncestorInfo> for LineageEntry {
    fn from(a: hotdata::models::LineageAncestorInfo) -> Self {
        LineageEntry {
            database_id: a.database_id,
            name: a.name.flatten(),
            snapshot_id: a.snapshot_id.flatten(),
            forked_at: a.forked_at.flatten(),
            description: a.description.flatten(),
            exists: a.exists,
        }
    }
}

impl From<hotdata::models::LineageForkInfo> for LineageEntry {
    fn from(f: hotdata::models::LineageForkInfo) -> Self {
        LineageEntry {
            database_id: f.database_id,
            name: f.name.flatten(),
            snapshot_id: f.snapshot_id.flatten(),
            forked_at: f.forked_at.flatten(),
            description: f.description.flatten(),
            exists: f.exists,
        }
    }
}

impl From<ForkedFrom> for LineageEntry {
    /// A `forked_from` record rendered as a lineage row: the database it names
    /// may or may not still exist, but the record never says — display as
    /// existing rather than invent a "deleted" note.
    fn from(f: ForkedFrom) -> Self {
        LineageEntry {
            database_id: f.database_id,
            name: f.name,
            snapshot_id: f.snapshot_id,
            forked_at: f.forked_at,
            description: f.description,
            exists: true,
        }
    }
}

/// Response of `GET /databases/{id}/lineage`, flattened from the SDK model.
/// One walk step's worth of the family: the assembled tree is what the
/// command outputs (see [`LineageTreeResponse`]).
struct LineageResponse {
    database_id: String,
    /// Top of the family tree; equals `database_id` when this database is not
    /// a fork.
    root_id: String,
    /// Nearest parent first, ending at `root_id` unless the server truncated
    /// the chain (the walk detects that structurally: the top of the chain
    /// won't match `root_id`).
    ancestors: Vec<LineageEntry>,
    /// Direct forks only — a fork of a fork appears in its own parent's lineage.
    forks: Vec<LineageEntry>,
    fork_count: i64,
}

impl From<hotdata::models::DatabaseLineageResponse> for LineageResponse {
    fn from(r: hotdata::models::DatabaseLineageResponse) -> Self {
        LineageResponse {
            database_id: r.database_id,
            root_id: r.root_id,
            ancestors: r.ancestors.into_iter().map(LineageEntry::from).collect(),
            forks: r.forks.into_iter().map(LineageEntry::from).collect(),
            fork_count: r.fork_count,
        }
    }
}

/// Fetch a database's lineage through the SDK's typed `databases().lineage`.
fn fetch_lineage(
    api: &Api,
    database_id: &str,
    forks_limit: Option<u32>,
) -> Result<LineageResponse, ApiError> {
    block(
        api.client()
            .databases()
            .lineage(database_id, forks_limit.map(|n| n as i32)),
    )
    .map(LineageResponse::from)
}

/// Longest description shown on a one-line lineage row; the full text is in
/// `-o json`/`yaml` and on `databases <id>`.
const DESCRIPTION_SUMMARY_CHARS: usize = 60;

/// A fork description squeezed onto one row: its first line, cut at
/// [`DESCRIPTION_SUMMARY_CHARS`], with `…` marking anything left out.
fn description_summary(d: &str) -> String {
    let mut lines = d.lines();
    let first = lines.next().unwrap_or("");
    let mut out: String = first.chars().take(DESCRIPTION_SUMMARY_CHARS).collect();
    if out.len() < first.len() || lines.next().is_some() {
        out.push('…');
    }
    out
}

/// Indent every line after the first by `width` spaces, so a multi-line value
/// stays aligned under its label.
fn indent_continuation(s: &str, width: usize) -> String {
    s.lines()
        .collect::<Vec<_>>()
        .join(&format!("\n{}", " ".repeat(width)))
}

/// A `forked_from:` row. The description is left off because both views that
/// print this row give it a line of its own.
fn forked_from_row(f: &ForkedFrom) -> String {
    let mut entry = LineageEntry::from(f.clone());
    entry.description = None;
    lineage_row(&entry, false)
}

/// One `id (name) — root, forked <date>, snapshot <n>, deleted` line of the
/// lineage tree and the `forked_from:` rows. The id leads: it's the only field
/// guaranteed present, and the handle every other databases command accepts.
fn lineage_row(e: &LineageEntry, root: bool) -> String {
    use crossterm::style::Stylize;
    let mut s = e.database_id.clone().dark_cyan().to_string();
    if let Some(n) = &e.name {
        s.push(' ');
        s.push_str(&format!("({n})").cyan().to_string());
    }
    let mut notes: Vec<String> = Vec::new();
    if root {
        notes.push("root".to_string());
    }
    if let Some(ts) = &e.forked_at {
        notes.push(format!("forked {}", crate::util::format_date(ts)));
    }
    if let Some(sn) = e.snapshot_id {
        notes.push(format!("snapshot {sn}"));
    }
    if !e.exists {
        notes.push("deleted".to_string());
    }
    if let Some(d) = &e.description {
        notes.push(format!("\"{}\"", description_summary(d)));
    }
    if !notes.is_empty() {
        s.push(' ');
        s.push_str(&format!("— {}", notes.join(", ")).dark_grey().to_string());
    }
    s
}

pub fn lineage(workspace_id: &str, database: Option<&str>, forks_limit: Option<u32>, format: &str) {
    let source = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &source);
    let lin = fetch_lineage(&api, &db.id, forks_limit).unwrap_or_else(|e| e.exit());

    let t = build_lineage_tree(&api, db.name.as_deref(), lin, forks_limit);
    if !tree_contains(&t.tree, &t.database_id) {
        eprintln!(
            "warning: could not reach {} walking down from the root; showing the reachable tree",
            t.database_id
        );
    }
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&t).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&t).unwrap()),
        "table" => {
            let mut out = String::new();
            render_lineage_tree(&t.tree, "", "", true, &t.database_id, &t.root_id, &mut out);
            print!("{out}");
        }
        _ => unreachable!(),
    }
}

/// One database in the lineage walk: its lineage entry plus the forks found
/// under it. The CLI owns this `-o json`/`-o yaml` shape.
#[derive(Serialize)]
struct LineageTreeNode {
    #[serde(flatten)]
    entry: LineageEntry,
    /// Direct forks the server listed but the walk page did not include
    /// (`fork_count` minus the page) — raise --forks-limit to see them.
    #[serde(skip_serializing_if = "is_zero")]
    unlisted_forks: i64,
    /// True when this database's own lineage could not be fetched (e.g. a
    /// deleted generation): its fork list is unknown, not known-empty.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    forks_unknown: bool,
    forks: Vec<LineageTreeNode>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Response of `databases lineage`: the family tree walked from the root.
#[derive(Serialize)]
struct LineageTreeResponse {
    database_id: String,
    root_id: String,
    tree: LineageTreeNode,
}

/// Assemble the full family tree by walking down from the root, one
/// `fetch_lineage` per database. `lin` is the queried database's own lineage
/// (already fetched — it seeds the walk and is reused when the walk reaches
/// that database). Auth/network problems surface on that first fetch; a
/// per-node failure during the walk (e.g. a deleted generation the endpoint
/// won't answer for) degrades to `forks_unknown` instead of aborting, grafting
/// the known descent toward the queried database so it still appears.
fn build_lineage_tree(
    api: &Api,
    db_name: Option<&str>,
    lin: LineageResponse,
    forks_limit: Option<u32>,
) -> LineageTreeResponse {
    use std::collections::{HashMap, HashSet};

    let database_id = lin.database_id.clone();
    let root_id = lin.root_id.clone();

    let self_entry = LineageEntry {
        database_id: database_id.clone(),
        name: db_name.map(str::to_string),
        snapshot_id: None,
        forked_at: None,
        description: None,
        exists: true,
    };
    // Known descent, root-first: reversed ancestors (the segment the response
    // carries when truncated) ending at the queried database itself.
    let mut chain: Vec<LineageEntry> = lin.ancestors.iter().rev().cloned().collect();
    chain.push(self_entry);
    // The server annotates each ancestor entry with the fork edge BELOW it —
    // the snapshot of that ancestor the next generation copied, when, and why.
    // Tree rows carry their own creation edge (the forks-list convention), so
    // shift the metadata one generation down. The top of the chain keeps
    // none: a root has no fork event, and below a truncation the edge above
    // is unknown.
    for i in (1..chain.len()).rev() {
        chain[i].snapshot_id = chain[i - 1].snapshot_id;
        chain[i].forked_at = chain[i - 1].forked_at.clone();
        chain[i].description = chain[i - 1].description.clone();
    }
    if let Some(first) = chain.first_mut() {
        first.snapshot_id = None;
        first.forked_at = None;
        first.description = None;
    }
    // parent id → next generation toward the queried database, for grafting
    // past a node whose own lineage cannot be fetched.
    let mut descent: HashMap<String, LineageEntry> = HashMap::new();
    for pair in chain.windows(2) {
        descent.insert(pair[0].database_id.clone(), pair[1].clone());
    }
    let root_entry = match chain.first() {
        Some(first) if first.database_id == root_id => first.clone(),
        // Ancestry truncated: only the root's id is known. `exists` is
        // unknown — display as existing rather than invent a deleted note.
        _ => LineageEntry {
            database_id: root_id.clone(),
            name: None,
            snapshot_id: None,
            forked_at: None,
            description: None,
            exists: true,
        },
    };

    let mut prefetched: HashMap<String, LineageResponse> = HashMap::new();
    prefetched.insert(database_id.clone(), lin);
    let mut visited: HashSet<String> = HashSet::new();
    let tree = walk_lineage_tree(
        api,
        root_entry,
        forks_limit,
        &descent,
        &mut prefetched,
        &mut visited,
    );

    LineageTreeResponse {
        database_id,
        root_id,
        tree,
    }
}

fn walk_lineage_tree(
    api: &Api,
    entry: LineageEntry,
    forks_limit: Option<u32>,
    descent: &std::collections::HashMap<String, LineageEntry>,
    prefetched: &mut std::collections::HashMap<String, LineageResponse>,
    visited: &mut std::collections::HashSet<String>,
) -> LineageTreeNode {
    let id = entry.database_id.clone();
    // Fork lineage never merges, so a revisit would mean a server-side cycle;
    // the guard turns that into a truncated branch instead of a hang.
    visited.insert(id.clone());
    let fetched = match prefetched.remove(&id) {
        Some(r) => Ok(r),
        None => fetch_lineage(api, &id, forks_limit),
    };
    match fetched {
        Ok(r) => {
            let mut unlisted_forks = (r.fork_count - r.forks.len() as i64).max(0);
            let mut forks = Vec::new();
            for f in r.forks {
                if visited.contains(&f.database_id) {
                    continue;
                }
                forks.push(walk_lineage_tree(
                    api,
                    f,
                    forks_limit,
                    descent,
                    prefetched,
                    visited,
                ));
            }
            // A paginated fork list can omit the very generation that leads to
            // the queried database (pages are newest-first and the server
            // clamps their size) — graft that known child so the queried
            // database always appears. It was one of the unlisted forks.
            if let Some(g) = descent.get(&id)
                && !visited.contains(&g.database_id)
            {
                forks.push(walk_lineage_tree(
                    api,
                    g.clone(),
                    forks_limit,
                    descent,
                    prefetched,
                    visited,
                ));
                unlisted_forks = (unlisted_forks - 1).max(0);
            }
            LineageTreeNode {
                entry,
                unlisted_forks,
                forks_unknown: false,
                forks,
            }
        }
        Err(e) => {
            // A 404 is the expected shape of a deleted generation: its record
            // survives in relatives' lineage, but the endpoint no longer
            // answers for it. Anything else is a failed request (auth, rate
            // limit, transport) — the fork list is just as unknown, but say
            // so instead of passing it off as a deleted-generation artifact.
            let not_found = matches!(&e, ApiError::Status { status, .. } if *status == reqwest::StatusCode::NOT_FOUND);
            if !not_found {
                let why = match &e {
                    ApiError::Status { status, .. } => format!("HTTP {status}"),
                    ApiError::Transport(t) => t.clone(),
                };
                eprintln!("warning: could not list forks of {id}: {why}");
            }
            let forks = descent
                .get(&id)
                .filter(|g| !visited.contains(&g.database_id))
                .map(|g| {
                    vec![walk_lineage_tree(
                        api,
                        g.clone(),
                        forks_limit,
                        descent,
                        prefetched,
                        visited,
                    )]
                })
                .unwrap_or_default();
            LineageTreeNode {
                entry,
                unlisted_forks: 0,
                forks_unknown: true,
                forks,
            }
        }
    }
}

fn tree_contains(node: &LineageTreeNode, id: &str) -> bool {
    node.entry.database_id == id || node.forks.iter().any(|f| tree_contains(f, id))
}

/// Render one tree node and its subtree into `out`. The root prints bare (an
/// empty `connector`) to match the flat lineage view; each level below adds a
/// `├─`/`└─` connector and a `│  ` rail while elder siblings remain open.
fn render_lineage_tree(
    node: &LineageTreeNode,
    prefix: &str,
    connector: &str,
    last: bool,
    self_id: &str,
    root_id: &str,
    out: &mut String,
) {
    use crossterm::style::Stylize;
    use std::fmt::Write;

    let mut body = lineage_row(&node.entry, node.entry.database_id == root_id);
    if node.entry.database_id == self_id {
        body.push(' ');
        body.push_str(&"← this database".green().to_string());
    }
    writeln!(out, "{prefix}{}{body}", connector.dark_grey()).unwrap();

    let child_prefix = if connector.is_empty() {
        prefix.to_string()
    } else if last {
        format!("{prefix}   ")
    } else {
        format!("{prefix}│  ")
    };
    // The trailer rows (`⋯ N more`, `⋯ forks unknown`) occupy child slots, so
    // they count toward which row closes the branch with `└─`.
    let trailers = usize::from(node.unlisted_forks > 0) + usize::from(node.forks_unknown);
    let total = node.forks.len() + trailers;
    for (i, f) in node.forks.iter().enumerate() {
        let is_last = i + 1 == total;
        render_lineage_tree(
            f,
            &child_prefix,
            if is_last { "└─ " } else { "├─ " },
            is_last,
            self_id,
            root_id,
            out,
        );
    }
    let mut slot = node.forks.len();
    if node.unlisted_forks > 0 {
        slot += 1;
        let glyph = if slot == total { "└─ " } else { "├─ " };
        writeln!(
            out,
            "{child_prefix}{}",
            format!("{glyph}⋯ {} more — see --forks-limit", node.unlisted_forks).dark_grey()
        )
        .unwrap();
    }
    if node.forks_unknown {
        let note = if node.forks.is_empty() {
            "└─ ⋯ forks unknown (lineage unavailable)"
        } else {
            "└─ ⋯ other forks unknown (lineage unavailable)"
        };
        writeln!(out, "{child_prefix}{}", note.dark_grey()).unwrap();
    }
}

pub fn unset(workspace_id: &str) {
    use crossterm::style::Stylize;
    if let Err(e) = crate::config::clear_current_database("default", workspace_id) {
        eprintln!("{}", format!("error clearing current database: {e}").red());
        std::process::exit(1);
    }
    println!("{}", "Current database cleared.".green());
}

/// Classify `set`'s advisory existence check.
///
/// `Ok(true)` proceed, `Ok(false)` the database is definitively absent,
/// `Err` a real failure worth surfacing.
///
/// A 403 counts as "proceed". The check exists only to catch a typo'd id
/// before writing it to local config, and a database API token is denied
/// `GET /v1/databases/{id}` by its allow-list — so for that credential a 403
/// means "not allowed to look", never "not there". Treating it as fatal would
/// lock the token out of `databases set`, and therefore out of everything
/// downstream of `load_current_database`. Unlike the routing removed from
/// `tables_load`, this needs no token-kind signal: "the server won't tell me"
/// is safe to treat as unverifiable whatever the credential is.
fn database_exists_or_unverifiable(result: Result<Database, ApiError>) -> Result<bool, ApiError> {
    match result {
        Ok(_) => Ok(true),
        Err(ApiError::Status { status, .. }) if status == reqwest::StatusCode::NOT_FOUND => {
            Ok(false)
        }
        Err(ApiError::Status { status, .. }) if status == reqwest::StatusCode::FORBIDDEN => {
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

pub fn set(workspace_id: &str, id_or_name: &str) {
    use crossterm::style::Stylize;
    // `set` only writes local config; the GET is just a friendly existence-check.
    // Not an id → fall back to a catalog alias or name match, like `-d`.
    let api = Api::new(Some(workspace_id));
    let id = if database_exists_or_unverifiable(get_database(&api, id_or_name))
        .unwrap_or_else(|e| e.exit())
    {
        id_or_name.to_string()
    } else {
        resolve_database(&api, id_or_name).id
    };
    let id = id.as_str();
    if let Err(e) = crate::config::save_current_database("default", workspace_id, id) {
        eprintln!("{}", format!("error saving current database: {e}").red());
        std::process::exit(1);
    }
    println!("{}", format!("Current database set to {id}").green());
}

fn resolve_current_database(provided: Option<&str>, workspace_id: &str) -> String {
    if let Some(id) = provided {
        return id.to_string();
    }
    // Same precedence as `Api::database_id()`: a per-process HOTDATA_DATABASE
    // wins over the current database in the shared config file.
    match std::env::var("HOTDATA_DATABASE")
        .ok()
        .or_else(|| crate::config::load_current_database("default", workspace_id))
    {
        Some(id) => id,
        None => {
            use crossterm::style::Stylize;
            eprintln!(
                "{}",
                "error: no current database set. Use 'hotdata databases use <id>' or pass a database id.".red()
            );
            std::process::exit(1);
        }
    }
}

pub fn delete(workspace_id: &str, id_or_name: &str) {
    use crossterm::style::Stylize;

    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, id_or_name);
    block_with_wakeup(
        &api,
        "Deleting database…",
        api.client().databases().delete(&db.id),
    )
    .unwrap_or_else(|e| e.exit());

    // If the deleted database was the current one, clear it so subsequent
    // commands don't silently send a stale X-Database-Id header.
    if crate::config::load_current_database("default", workspace_id).as_deref() == Some(&db.id) {
        let _ = crate::config::clear_current_database("default", workspace_id);
    }

    println!("{}", "Database deleted.".green());
}

pub fn tables_list(
    workspace_id: &str,
    database: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
    limit: Option<u32>,
    cursor: Option<&str>,
    format: &str,
) {
    let database = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &database);
    let catalog = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or("default");
    let (tables, has_more, next_cursor) = collect_tables(
        &api,
        &db.default_connection_id,
        schema,
        table,
        limit,
        cursor,
    );

    let rows = table_rows(catalog, tables);

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&rows).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&rows).unwrap()),
        "table" => {
            if rows.is_empty() {
                use crossterm::style::Stylize;
                eprintln!("{}", "No tables found.".dark_grey());
            } else {
                let table_rows: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| {
                        vec![
                            r.full_name.clone(),
                            r.synced.to_string(),
                            r.last_sync
                                .as_deref()
                                .map(crate::util::format_date)
                                .unwrap_or_else(|| "-".to_string()),
                        ]
                    })
                    .collect();
                crate::output::table::print(&["TABLE", "SYNCED", "LAST_SYNC"], &table_rows);
            }
        }
        _ => unreachable!(),
    }
    if has_more {
        use crossterm::style::Stylize;
        eprintln!(
            "{}",
            format!(
                "More results available. Use --cursor {} to fetch the next page.",
                next_cursor.as_deref().unwrap_or("")
            )
            .dark_grey()
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn tables_load(
    workspace_id: &str,
    database: Option<&str>,
    // True when `database` is a `--catalog` alias: resolved strictly, so an
    // alias shared by a fork errors instead of picking the current database.
    from_catalog: bool,
    table: &str,
    schema: Option<&str>,
    file: Option<&str>,
    url: Option<&str>,
    upload_id: Option<&str>,
    result_id: Option<&str>,
    append: bool,
    mode: Option<&str>,
    format: Option<&str>,
    key: &[String],
    retry_timeout_secs: u64,
) {
    use crossterm::style::Stylize;

    // `--append` predates `--mode` and stays supported; clap keeps them mutually
    // exclusive, so at most one is set.
    let mode = match (mode, append) {
        (Some(m), _) => m,
        (None, true) => "append",
        (None, false) => "replace",
    };
    if matches!(mode, "delete" | "update" | "upsert") && result_id.is_some() {
        eprintln!(
            "error: --result-id loads a stored result, which carries every column — \
             mode '{mode}' matches rows by key and needs a key-shaped upload. \
             Use --file/--url/--upload-id, or mode replace/append."
        );
        std::process::exit(1);
    }

    // NOTE: this used to detect a database API token and route it through the
    // database-scoped endpoints (the connection-scoped managed paths and the
    // name/catalog resolve below are outside such a token's allow-list). That
    // detection read the `source` claim off the JWT the CLI minted from the
    // API token; with the exchange gone the claim no longer exists, and the
    // server exposes no equivalent signal, so there is nothing authoritative
    // left to branch on. A database API token now takes this path and gets the
    // server's ACCESS_DENIED 403 (which `format_fail_message` annotates with a
    // token-scope hint) rather than being silently routed. Restoring the
    // database-scoped path needs a real signal first — a server-provided token
    // kind, or an explicit opt-in flag.
    let database = resolve_current_database(database, workspace_id);
    let api = Api::new(Some(workspace_id));
    // A `--catalog` alias resolves strictly (a shared alias is an error); an id
    // or name prefers the active database when its catalog or name matches.
    let db = match try_resolve_load_target(&api, &database, from_catalog) {
        Ok(db) => db,
        Err(e) => {
            let hint = if from_catalog {
                " (pass --database <id> to pick one; `hotdata databases list` shows the ids)"
            } else {
                ""
            };
            eprintln!("{}", format!("error: {e}{hint}").red());
            std::process::exit(1);
        }
    };
    // A result load hits the connection-scoped endpoint, where the server scopes
    // the result by the X-Database-Id header; that must name the resolved target
    // database, not the ambient active one (which may be unset or different). An
    // upload isn't result-scoped, so it keeps the ambient scope.
    let api = api.scoped_to_database_opt(result_id.map(|_| db.id.as_str()));
    let schema = schema_name(schema);

    // clap enforces mutual exclusion; only one source is ever Some. A file/URL is
    // uploaded first and loaded by upload id; a result is loaded by reference with
    // no upload step.
    // An explicit --format always wins; otherwise the source's own extension
    // names the format, and an unrecognised one sends nothing so the server
    // sniffs. A staged --upload-id carries the content type it was created
    // with, so it too sends only what --format asked for.
    //
    // A file or URL can come back with a format the upload settled rather than
    // the one resolved here: a json source that was not newline-delimited is
    // uploaded as a rewrite that is.
    let body = match (result_id, upload_id, file, url) {
        (Some(rid), None, None, None) => load_table_request_from_result(rid, mode, key),
        (None, Some(id), None, None) => load_table_request(id, mode, format, key),
        (None, None, Some(path), None) => {
            let (upload, format) =
                upload_data_file(&api, path, format.or_else(|| format_for_path(path)));
            load_table_request(&upload, mode, format, key)
        }
        (None, None, None, Some(u)) => {
            let (upload, format) = upload_data_url(&api, u, format.or_else(|| format_for_path(u)));
            load_table_request(&upload, mode, format, key)
        }
        (None, None, None, None) => {
            eprintln!(
                "error: one of --file <path>, --url <url>, --upload-id <id>, or --result-id <id> is required"
            );
            std::process::exit(1);
        }
        _ => unreachable!(),
    };

    let path = managed_table_load_path(&db.default_connection_id, schema, table);

    let spinner = crate::util::spinner("Loading table...");
    let (status, resp_body) =
        post_load_with_retry(&api, &path, &body, retry_timeout_secs, |wait| {
            spinner.set_message(format!(
                "Loading table... another load holds the table, retrying in {}s",
                wait.as_secs()
            ));
        })
        .unwrap_or_else(|e| {
            spinner.finish_and_clear();
            e.exit()
        });
    spinner.finish_and_clear();

    // No undeclared-table recovery here: the load endpoint declares a missing
    // table (and a missing schema) itself, so a load never fails for want of a
    // declaration. `databases tables add` is for declaring a table *with* a
    // key or a layout, which a load cannot infer.
    if !status.is_success() {
        eprintln!("{}", crate::util::api_error(resp_body).red());
        std::process::exit(1);
    }

    let result: LoadManagedTableResponse = match serde_json::from_str(&resp_body) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error parsing response: {e}");
            std::process::exit(1);
        }
    };

    let catalog = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or("default");
    let full_name = format!("{catalog}.{}.{}", result.schema_name, result.table_name);
    println!("{}", "Table loaded".green());
    println!("full_name: {}", full_name.clone().green());
    match db.name.as_deref() {
        Some(name) => println!("database:  {} ({name})", db.id),
        None => println!("database:  {}", db.id),
    }
    println!("rows:      {}", result.row_count);
    println!();
    println!(
        "{}",
        format!(
            concat!(
                "Query it now:\n",
                "  hotdata query \"SELECT * FROM {} LIMIT 10\"\n",
                "\n  Tip: column names are case-sensitive.\n",
                "  Wrap uppercase names in double quotes: SELECT \"MyColumn\" FROM {} LIMIT 10",
            ),
            full_name, full_name
        )
        .dark_grey()
    );
}

/// Split a table argument into (catalog, schema, table).
///
/// Accepts a bare `table` (in `schema`, the --schema flag), `schema.table`, or
/// `catalog.schema.table`, whose catalog names the database. A catalog together
/// with `database` is refused: they would name the database twice, possibly
/// differently.
fn split_table_ref<'a>(
    table: &'a str,
    schema: &'a str,
    database: Option<&str>,
) -> Result<(Option<&'a str>, &'a str, &'a str), &'static str> {
    let parts: Vec<&str> = table.split('.').collect();
    let split = match parts.as_slice() {
        [t] => (None, schema, *t),
        [s, t] => (None, *s, *t),
        [_, _, _] if database.is_some() => {
            return Err(
                "error: --database takes a table or 'schema.table'; drop the catalog from the \
                 table, or drop --database",
            );
        }
        [c, s, t] => (Some(*c), *s, *t),
        _ => {
            return Err("error: table must be 'table', 'schema.table', or 'catalog.schema.table'");
        }
    };
    if [split.1, split.2].iter().any(|p| p.is_empty()) || split.0.is_some_and(str::is_empty) {
        return Err("error: table must be 'table', 'schema.table', or 'catalog.schema.table'");
    }
    Ok(split)
}

pub fn tables_delete(
    workspace_id: &str,
    database: Option<&str>,
    table: &str,
    schema: Option<&str>,
) {
    use crossterm::style::Stylize;

    let (catalog, schema, table) = split_table_ref(table, schema_name(schema), database)
        .unwrap_or_else(|e| {
            eprintln!("{}", e.red());
            std::process::exit(1);
        });
    // A `catalog.schema.table` names its database by catalog; otherwise it is
    // --database or the active one.
    let database = match catalog {
        Some(catalog) => catalog.to_string(),
        None => resolve_current_database(database, workspace_id),
    };
    let api = Api::new(Some(workspace_id));
    let db = resolve_database(&api, &database);

    let path = managed_table_delete_path(&db.default_connection_id, schema, table);
    let (status, resp_body) = api.delete_raw(&path).unwrap_or_else(|e| e.exit());

    if !status.is_success() {
        eprintln!("{}", crate::util::api_error(resp_body).red());
        std::process::exit(1);
    }

    let catalog = db
        .default_catalog
        .as_deref()
        .or(db.name.as_deref())
        .unwrap_or("default");
    println!(
        "{}",
        format!("Table '{catalog}.{schema}.{table}' deleted.").green()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_table_ref_reads_each_qualification() {
        assert_eq!(
            split_table_ref("orders", "public", None).unwrap(),
            (None, "public", "orders")
        );
        assert_eq!(
            split_table_ref("orders", "sales", Some("db1")).unwrap(),
            (None, "sales", "orders")
        );
        // A schema in the name wins over --schema.
        assert_eq!(
            split_table_ref("sales.orders", "public", None).unwrap(),
            (None, "sales", "orders")
        );
        // The catalog names the database; it is not folded into the table.
        assert_eq!(
            split_table_ref("shop.sales.orders", "public", None).unwrap(),
            (Some("shop"), "sales", "orders")
        );
    }

    #[test]
    fn split_table_ref_refuses_a_catalog_with_database_and_bad_shapes() {
        assert!(split_table_ref("shop.sales.orders", "public", Some("db1")).is_err());
        assert!(split_table_ref("a.b.c.d", "public", None).is_err());
        assert!(split_table_ref("sales.", "public", None).is_err());
        assert!(split_table_ref(".sales.orders", "public", None).is_err());
    }

    #[test]
    fn schema_name_defaults_to_public() {
        assert_eq!(schema_name(None), "public");
        assert_eq!(schema_name(Some("custom")), "custom");
    }

    #[test]
    fn parse_attach_spec_bare_connection_has_no_alias() {
        assert_eq!(parse_attach_spec("github"), ("github", None));
    }

    #[test]
    fn parse_attach_spec_splits_alias() {
        assert_eq!(parse_attach_spec("github=gh"), ("github", Some("gh")));
    }

    #[test]
    fn parse_attach_spec_trims_whitespace() {
        assert_eq!(
            parse_attach_spec("  salesdb = sales "),
            ("salesdb", Some("sales"))
        );
    }

    #[test]
    fn create_database_request_sends_if_not_exists_only_when_set() {
        let req = create_database_request(Some("app"), None, "public", &[], None, true);
        assert_eq!(req["if_not_exists"], serde_json::json!(true));
        let req = create_database_request(Some("app"), None, "public", &[], None, false);
        assert!(
            req.get("if_not_exists").is_none(),
            "an older server rejects unknown keys, so false is omitted, not sent"
        );
        // The typed request carries it through to the SDK model.
        let typed = create_database_typed_request(Some("app"), None, "public", &[], None, true);
        assert_eq!(typed.if_not_exists, Some(true));
    }

    #[test]
    fn create_database_request_declares_schema_without_name_or_tables() {
        let req = create_database_request(None, None, "public", &[], None, false);
        assert_eq!(
            req,
            serde_json::json!({"schemas": [{"name": "public"}]}),
            "the --schema default must be declared even with no --table"
        );
    }

    #[test]
    fn create_database_request_declares_custom_schema_without_tables() {
        let req = create_database_request(None, None, "analytics", &[], None, false);
        assert_eq!(req["schemas"][0]["name"], "analytics");
        // An empty schema declaration omits `tables` entirely — the server
        // treats that as "declare the schema, add tables later".
        assert!(req["schemas"][0].get("tables").is_none());
    }

    #[test]
    fn create_database_request_typed_round_trip_without_tables() {
        // The typed builder deserializes the JSON body and panics on a shape the
        // SDK model rejects, so the tables-less schema declaration must survive it.
        let req = create_database_typed_request(None, None, "public", &[], None, false);
        let schemas = req.schemas.expect("schemas is always sent");
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, "public");
        assert!(schemas[0].tables.is_none());
    }

    #[test]
    fn create_database_request_includes_name() {
        let req = create_database_request(Some("jaffle_shop"), None, "public", &[], None, false);
        assert_eq!(req["name"], "jaffle_shop");
        assert_eq!(req["schemas"][0]["name"], "public");
    }

    #[test]
    fn create_database_request_includes_schemas_when_tables_declared() {
        let req = create_database_request(
            None,
            None,
            "public",
            &["orders".to_string(), "customers".to_string()],
            None,
            false,
        );
        assert_eq!(req["schemas"][0]["name"], "public");
        assert_eq!(req["schemas"][0]["tables"][0]["name"], "orders");
        assert_eq!(req["schemas"][0]["tables"][1]["name"], "customers");
    }

    #[test]
    fn create_database_request_schemas_without_name() {
        let req = create_database_request(
            None,
            None,
            "analytics",
            &["events".to_string()],
            None,
            false,
        );
        assert!(req.get("name").is_none());
        assert_eq!(req["schemas"][0]["name"], "analytics");
    }

    #[test]
    fn create_database_request_declares_the_chosen_schema_beside_a_dotted_one() {
        // Every --table dot-qualified elsewhere: --schema still has to be
        // declared, or a later bare-name declaration into it fails the same way
        // an empty --table list used to.
        let req = create_database_request(
            None,
            None,
            "public",
            &["raw.orders".to_string()],
            None,
            false,
        );
        assert_eq!(req["schemas"][0]["name"], "public");
        assert!(
            req["schemas"][0].get("tables").is_none(),
            "the chosen schema collected no tables, so it is declared on its own"
        );
        assert_eq!(req["schemas"][1]["name"], "raw");
        assert_eq!(req["schemas"][1]["tables"][0]["name"], "orders");
    }

    #[test]
    fn create_database_request_does_not_declare_the_chosen_schema_twice() {
        // A bare name and a dot-qualified one naming the SAME schema are one
        // group, and the seed must not become a second, empty copy of it.
        let req = create_database_request(
            None,
            None,
            "public",
            &["orders".to_string(), "public.customers".to_string()],
            None,
            false,
        );
        assert_eq!(req["schemas"].as_array().unwrap().len(), 1);
        assert_eq!(req["schemas"][0]["name"], "public");
        assert_eq!(req["schemas"][0]["tables"][0]["name"], "orders");
        assert_eq!(req["schemas"][0]["tables"][1]["name"], "customers");
    }

    #[test]
    fn create_database_request_includes_expires_at_when_provided() {
        let req = create_database_request(None, None, "public", &[], Some("24h"), false);
        assert_eq!(req["expires_at"], "24h");
    }

    #[test]
    fn create_database_request_omits_expires_at_when_none() {
        let req = create_database_request(None, None, "public", &[], None, false);
        assert!(req.get("expires_at").is_none());
    }

    #[test]
    fn create_database_request_dot_notation_groups_tables_by_schema() {
        let req = create_database_request(
            None,
            None,
            "public",
            &[
                "orders".to_string(),
                "raw.raw_orders".to_string(),
                "raw.raw_customers".to_string(),
            ],
            None,
            false,
        );
        // bare "orders" → default schema "public"
        assert_eq!(req["schemas"][0]["name"], "public");
        assert_eq!(req["schemas"][0]["tables"][0]["name"], "orders");
        // dot-notation entries → "raw" schema, table name is the part after the dot
        assert_eq!(req["schemas"][1]["name"], "raw");
        assert_eq!(req["schemas"][1]["tables"][0]["name"], "raw_orders");
        assert_eq!(req["schemas"][1]["tables"][1]["name"], "raw_customers");
    }

    fn full_detail(id: &str, name: &str, conn_id: &str) -> String {
        format!(
            r#"{{"id":"{id}","name":"{name}","default_catalog":"default","default_schema":"main","default_connection_id":"{conn_id}","attachments":[]}}"#
        )
    }

    /// Like [`full_detail`] but with an explicit catalog, for ambiguity tests.
    fn detail_with_catalog(id: &str, name: &str, catalog: &str) -> String {
        format!(
            r#"{{"id":"{id}","name":"{name}","default_catalog":"{catalog}","default_schema":"main","default_connection_id":"conn_x","attachments":[]}}"#
        )
    }

    #[test]
    fn preferring_active_picks_active_on_matching_catalog() {
        // Two databases could share catalog 'default'; the active one wins
        // without a list round-trip. Only the active-detail GET is mocked — a
        // fallback into try_resolve_database would hit unmocked routes and fail.
        let mut server = mockito::Server::new();
        let active = server
            .mock("GET", "/v1/databases/db_active")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_active", "mine", "default"))
            .create();

        let api = Api::test_new_scoped(&server.url(), "k", Some("ws"), Some("db_active"));
        let db = try_resolve_database_preferring_active(&api, "default").unwrap();
        assert_eq!(db.id, "db_active");
        active.assert();
    }

    #[test]
    fn preferring_active_falls_back_when_active_does_not_match() {
        // The active database's catalog/name don't match the key → the normal
        // id → catalog → name resolution runs.
        let mut server = mockito::Server::new();
        let active = server
            .mock("GET", "/v1/databases/db_active")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_active", "othername", "other"))
            .create();
        let not_id = server
            .mock("GET", "/v1/databases/sales")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        let list = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db_s","name":"sales","default_catalog":"sales_cat","default_schema":"main"}]}"#,
            )
            .create();
        let detail = server
            .mock("GET", "/v1/databases/db_s")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_s", "sales", "sales_cat"))
            .create();

        let api = Api::test_new_scoped(&server.url(), "k", Some("ws"), Some("db_active"));
        let db = try_resolve_database_preferring_active(&api, "sales").unwrap();
        assert_eq!(db.id, "db_s");
        active.assert();
        not_id.assert();
        list.assert();
        detail.assert();
    }

    /// Mocks for two databases sharing catalog `prod`: the source and its
    /// fork, with the fork as the ambient (active) database.
    fn shared_alias_server() -> mockito::ServerGuard {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/databases/db_fork")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_fork", "prod-fork", "prod"))
            .create();
        server
            .mock("GET", "/v1/databases/prod")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[
                    {"id":"db_src","name":"prod","default_catalog":"prod","default_schema":"main"},
                    {"id":"db_fork","name":"prod-fork","default_catalog":"prod","default_schema":"main"}
                ]}"#,
            )
            .create();
        server
    }

    #[test]
    fn load_by_catalog_refuses_alias_shared_with_active_fork() {
        // hotdata-dev/support#19: another process made the fork current; a
        // `load --catalog prod` must not silently land in it.
        let server = shared_alias_server();
        let api = Api::test_new_scoped(&server.url(), "k", Some("ws"), Some("db_fork"));
        let err = try_resolve_load_target(&api, "prod", true).unwrap_err();
        assert!(
            err.contains("multiple databases have catalog 'prod'"),
            "{err}"
        );
    }

    #[test]
    fn load_by_name_still_prefers_active() {
        // A non-catalog key keeps the active-database preference.
        let server = shared_alias_server();
        let api = Api::test_new_scoped(&server.url(), "k", Some("ws"), Some("db_fork"));
        let db = try_resolve_load_target(&api, "prod", false).unwrap();
        assert_eq!(db.id, "db_fork");
    }

    #[test]
    fn load_by_catalog_resolves_unique_alias() {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/databases/sales")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db_s","name":"s","default_catalog":"sales","default_schema":"main"}]}"#,
            )
            .create();
        server
            .mock("GET", "/v1/databases/db_s")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_s", "s", "sales"))
            .create();
        let api = Api::test_new_scoped(&server.url(), "k", Some("ws"), Some("db_other"));
        let db = try_resolve_load_target(&api, "sales", true).unwrap();
        assert_eq!(db.id, "db_s");
    }

    #[test]
    fn preferring_active_without_scope_resolves_plainly() {
        // No ambient database scope → straight to the normal resolution.
        let mut server = mockito::Server::new();
        let by_id = server
            .mock("GET", "/v1/databases/db_abc")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_abc", "sales", "conn_1"))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let db = try_resolve_database_preferring_active(&api, "db_abc").unwrap();
        assert_eq!(db.id, "db_abc");
        by_id.assert();
    }

    #[test]
    fn detail_forked_from_maps_and_serializes() {
        // A fork's detail response carries provenance; it must survive the
        // SDK-model → CLI-shape mapping and appear nested in -o json.
        let mut server = mockito::Server::new();
        let by_id = server
            .mock("GET", "/v1/databases/db_fork")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"db_fork","name":"sales-fork","default_catalog":"sales",
                    "default_schema":"main","default_connection_id":"conn_f","attachments":[],
                    "forked_from":{"database_id":"db_src","name":"sales","snapshot_id":42,
                                   "forked_at":"2026-09-01T14:00:00Z"}}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let db = get_database(&api, "db_fork").unwrap();
        let f = db.forked_from.as_ref().expect("forked_from should map");
        assert_eq!(f.database_id, "db_src");
        assert_eq!(f.name.as_deref(), Some("sales"));
        assert_eq!(f.snapshot_id, Some(42));

        let json = serde_json::to_value(&db).unwrap();
        assert_eq!(
            json["forked_from"]["database_id"],
            serde_json::json!("db_src")
        );
        by_id.assert();
    }

    #[test]
    fn database_flag_passes_ids_through_without_resolving() {
        // An id needs no lookup: point the Api at a server with no mocks so
        // any resolve attempt fails loudly.
        let server = mockito::Server::new();
        let api = Api::test_new(&server.url(), "k", Some("ws"));
        assert_eq!(resolve_database_flag(&api, "dbid123abc"), "dbid123abc");
        assert!(is_database_id("dbideutulm48nc5l28ikc6u53gmjzr"));
        assert!(!is_database_id("littlesis"));
        assert!(!is_database_id("default"));
    }

    #[test]
    fn database_flag_resolves_names_to_ids() {
        // A non-id flag resolves through the normal lookup and returns the id.
        let mut server = mockito::Server::new();
        let not_id = server
            .mock("GET", "/v1/databases/sales")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        let list = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db_s","name":"sales","default_catalog":"sales_cat","default_schema":"main"}]}"#,
            )
            .create();
        let detail = server
            .mock("GET", "/v1/databases/db_s")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(detail_with_catalog("db_s", "sales", "sales_cat"))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        assert_eq!(resolve_database_flag(&api, "sales"), "db_s");
        not_id.assert();
        list.assert();
        detail.assert();
    }

    #[test]
    fn database_without_forked_from_omits_it_from_json() {
        // Originals (and pre-lineage forks) carry no record; the JSON omits the
        // key entirely rather than emitting `"forked_from": null`.
        let mut server = mockito::Server::new();
        let by_id = server
            .mock("GET", "/v1/databases/db_orig")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_orig", "orig", "conn_1"))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let db = get_database(&api, "db_orig").unwrap();
        assert!(db.forked_from.is_none());
        let json = serde_json::to_value(&db).unwrap();
        assert!(json.get("forked_from").is_none(), "json: {json}");
        by_id.assert();
    }

    #[test]
    fn lineage_deserializes_and_forwards_forks_limit() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/databases/db_fork/lineage")
            .match_query(mockito::Matcher::UrlEncoded(
                "forks_limit".into(),
                "5".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                  "database_id": "db_fork",
                  "root_id": "db_root",
                  "ancestors": [
                    {"database_id": "db_parent", "name": "staging", "snapshot_id": 42, "forked_at": "2026-09-01T14:00:00Z", "exists": true},
                    {"database_id": "db_root", "name": "prod", "exists": false}
                  ],
                  "ancestors_truncated": false,
                  "forks": [
                    {"database_id": "db_child", "snapshot_id": 7, "forked_at": "2026-09-02T09:00:00Z", "exists": true}
                  ],
                  "fork_count": 3
                }"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let lin = fetch_lineage(&api, "db_fork", Some(5)).unwrap();
        assert_eq!(lin.root_id, "db_root");
        assert_eq!(lin.ancestors.len(), 2);
        // A deleted generation stays in the chain, absent fields default.
        assert!(!lin.ancestors[1].exists);
        assert_eq!(lin.ancestors[1].snapshot_id, None);
        // fork_count is the true total even when `forks` is a shorter page.
        assert_eq!(lin.fork_count, 3);
        assert_eq!(lin.forks.len(), 1);
        m.assert();
    }

    #[test]
    fn lineage_omits_forks_limit_when_unset() {
        // No forks_limit flag → no query param, so the server default applies.
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/databases/db_x/lineage")
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"database_id":"db_x","root_id":"db_x","ancestors":[],"ancestors_truncated":false,"forks":[],"fork_count":0}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let lin = fetch_lineage(&api, "db_x", None).unwrap();
        // Not a fork: root is itself, no ancestors.
        assert_eq!(lin.root_id, lin.database_id);
        assert!(lin.ancestors.is_empty());
        m.assert();
    }

    #[test]
    fn lineage_row_notes_fork_details_and_deletion() {
        let row = lineage_row(
            &LineageEntry {
                database_id: "db_parent".to_string(),
                name: Some("staging".to_string()),
                snapshot_id: Some(42),
                forked_at: Some("2026-09-01T14:00:00Z".to_string()),
                description: Some("q3 what-if\nsecond line".to_string()),
                exists: false,
            },
            true,
        );
        // Contains-checks: crossterm styling wraps each piece in ANSI codes.
        assert!(row.contains("db_parent"), "row: {row}");
        assert!(row.contains("(staging)"), "row: {row}");
        assert!(row.contains("root, forked"), "row: {row}");
        assert!(row.contains("snapshot 42"), "row: {row}");
        assert!(row.contains("deleted"), "row: {row}");
        // Only the first line of a description fits on a row.
        assert!(row.contains("\"q3 what-if…\""), "row: {row}");
        assert!(!row.contains("second line"), "row: {row}");

        // A bare entry (pre-lineage fork) is just the id — no dangling "—".
        let bare = lineage_row(
            &LineageEntry {
                database_id: "db_old".to_string(),
                name: None,
                snapshot_id: None,
                forked_at: None,
                description: None,
                exists: true,
            },
            false,
        );
        assert!(bare.contains("db_old"), "row: {bare}");
        assert!(!bare.contains('—'), "row: {bare}");
    }

    fn lineage_body(id: &str, root: &str, ancestors: &str, forks: &str, fork_count: i64) -> String {
        format!(
            r#"{{"database_id":"{id}","root_id":"{root}","ancestors":[{ancestors}],"ancestors_truncated":false,"forks":[{forks}],"fork_count":{fork_count}}}"#
        )
    }

    #[test]
    fn lineage_tree_walks_grandchildren() {
        // A → B (queried) → C → D. The walk starts at the root and descends
        // every generation; B's own lineage was already fetched, so its
        // endpoint is hit exactly once.
        let mut server = mockito::Server::new();
        let mid = server
            .mock("GET", "/v1/databases/db_mid/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_mid",
                "db_root",
                // The server annotates an ancestor with the fork edge BELOW it
                // (here: db_mid's creation), which must not surface as the
                // root's own fork event.
                r#"{"database_id":"db_root","name":"prod","snapshot_id":42,"forked_at":"2026-09-01T14:00:00Z","exists":true}"#,
                r#"{"database_id":"db_child","snapshot_id":7,"forked_at":"2026-09-02T09:00:00Z","exists":true}"#,
                1,
            ))
            .expect(1)
            .create();
        let root = server
            .mock("GET", "/v1/databases/db_root/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_root",
                "db_root",
                "",
                r#"{"database_id":"db_mid","name":"staging","snapshot_id":42,"forked_at":"2026-09-01T14:00:00Z","exists":true}"#,
                1,
            ))
            .create();
        let child = server
            .mock("GET", "/v1/databases/db_child/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_child",
                "db_root",
                "",
                r#"{"database_id":"db_grand","exists":true}"#,
                1,
            ))
            .create();
        let grand = server
            .mock("GET", "/v1/databases/db_grand/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body("db_grand", "db_root", "", "", 0))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let lin = fetch_lineage(&api, "db_mid", None).unwrap();
        let t = build_lineage_tree(&api, Some("staging"), lin, None);

        assert_eq!(t.root_id, "db_root");
        assert_eq!(t.tree.entry.database_id, "db_root");
        // A root has no fork event of its own — the edge metadata the server
        // put on its ancestor entry belongs to the generation below.
        assert_eq!(t.tree.entry.snapshot_id, None);
        assert_eq!(t.tree.entry.forked_at, None);
        let b = &t.tree.forks[0];
        // B's entry comes from its parent's fork list, so it carries the fork
        // metadata rather than the bare resolve-time name.
        assert_eq!(b.entry.database_id, "db_mid");
        assert_eq!(b.entry.name.as_deref(), Some("staging"));
        assert_eq!(b.entry.snapshot_id, Some(42));
        let c = &b.forks[0];
        assert_eq!(c.entry.database_id, "db_child");
        let d = &c.forks[0];
        assert_eq!(d.entry.database_id, "db_grand");
        assert!(d.forks.is_empty());
        assert!(tree_contains(&t.tree, "db_mid"));

        mid.assert();
        root.assert();
        child.assert();
        grand.assert();
    }

    #[test]
    fn lineage_tree_grafts_past_unfetchable_generation() {
        // A → B (deleted) → C (queried). B's own lineage 404s, so its fork
        // list is unknown — the known descent toward C is grafted so the
        // queried database still appears, and the node says so in JSON.
        let mut server = mockito::Server::new();
        let c_lin = server
            .mock("GET", "/v1/databases/db_c/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_c",
                "db_a",
                // Each ancestor's description is why the generation BELOW it
                // was forked: db_b's is C's reason, db_a's is B's.
                r#"{"database_id":"db_b","exists":false,"description":"c from b"},{"database_id":"db_a","name":"prod","exists":true,"description":"b from a"}"#,
                "",
                0,
            ))
            .expect(1)
            .create();
        let a_lin = server
            .mock("GET", "/v1/databases/db_a/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_a",
                "db_a",
                "",
                r#"{"database_id":"db_b","exists":false,"description":"b from a"}"#,
                1,
            ))
            .create();
        let b_lin = server
            .mock("GET", "/v1/databases/db_b/lineage")
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"not found"}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let lin = fetch_lineage(&api, "db_c", None).unwrap();
        let t = build_lineage_tree(&api, None, lin, None);

        assert_eq!(t.tree.entry.database_id, "db_a");
        let b = &t.tree.forks[0];
        assert_eq!(b.entry.database_id, "db_b");
        assert!(b.forks_unknown);
        assert_eq!(b.forks[0].entry.database_id, "db_c");
        // The grafted node takes its reason from the shifted ancestor chain,
        // so each description lands on the fork it explains.
        assert_eq!(t.tree.entry.description, None);
        assert_eq!(b.entry.description.as_deref(), Some("b from a"));
        assert_eq!(b.forks[0].entry.description.as_deref(), Some("c from b"));

        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["tree"]["forks"][0]["forks_unknown"], true);
        // Nodes whose lineage was fetched omit the flag entirely.
        assert!(json["tree"].get("forks_unknown").is_none(), "json: {json}");
        assert!(
            json["tree"]["forks"][0]["forks"][0]
                .get("forks_unknown")
                .is_none()
        );

        c_lin.assert();
        a_lin.assert();
        b_lin.assert();
    }

    #[test]
    fn lineage_tree_grafts_past_paginated_fork_page() {
        // The root has 3 forks but its page lists only one, and the queried
        // database is off the page. The walk must graft the known descent so
        // the queried database still appears, counting it out of the unlisted
        // tally.
        let mut server = mockito::Server::new();
        let q_lin = server
            .mock("GET", "/v1/databases/db_q/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_q",
                "db_root",
                r#"{"database_id":"db_root","name":"prod","exists":true}"#,
                "",
                0,
            ))
            .expect(1)
            .create();
        let root_lin = server
            .mock("GET", "/v1/databases/db_root/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body(
                "db_root",
                "db_root",
                "",
                r#"{"database_id":"db_other","exists":true}"#,
                3,
            ))
            .create();
        let other_lin = server
            .mock("GET", "/v1/databases/db_other/lineage")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(lineage_body("db_other", "db_root", "", "", 0))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let lin = fetch_lineage(&api, "db_q", None).unwrap();
        let t = build_lineage_tree(&api, None, lin, None);

        assert!(tree_contains(&t.tree, "db_q"), "queried db must appear");
        // 3 total − 1 listed − 1 grafted = 1 still unlisted.
        assert_eq!(t.tree.unlisted_forks, 1);
        assert!(!t.tree.forks_unknown);
        let ids: Vec<&str> = t
            .tree
            .forks
            .iter()
            .map(|f| f.entry.database_id.as_str())
            .collect();
        assert_eq!(ids, ["db_other", "db_q"]);

        q_lin.assert();
        root_lin.assert();
        other_lin.assert();
    }

    #[test]
    fn lineage_tree_render_rails_and_markers() {
        let entry = |id: &str, name: Option<&str>| LineageEntry {
            database_id: id.to_string(),
            name: name.map(str::to_string),
            snapshot_id: None,
            forked_at: None,
            description: None,
            exists: true,
        };
        let node = |id: &str, name: Option<&str>, unlisted: i64, forks: Vec<LineageTreeNode>| {
            LineageTreeNode {
                entry: entry(id, name),
                unlisted_forks: unlisted,
                forks_unknown: false,
                forks,
            }
        };
        let tree = node(
            "db_a",
            Some("prod"),
            0,
            vec![
                node(
                    "db_b",
                    Some("staging"),
                    0,
                    vec![node("db_d", None, 0, vec![])],
                ),
                node("db_c", None, 2, vec![]),
            ],
        );

        let mut out = String::new();
        render_lineage_tree(&tree, "", "", true, "db_b", "db_a", &mut out);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "out:\n{out}");
        assert!(
            lines[0].contains("db_a") && lines[0].contains("root"),
            "out:\n{out}"
        );
        // The queried database is marked, and its open branch leaves a rail.
        assert!(
            lines[1].contains("db_b") && lines[1].contains("← this database"),
            "out:\n{out}"
        );
        assert!(lines[1].contains("├─"), "out:\n{out}");
        assert!(
            lines[2].contains("db_d") && lines[2].contains("│"),
            "out:\n{out}"
        );
        // The last sibling closes the branch; its unlisted trailer nests under it.
        assert!(
            lines[3].contains("db_c") && lines[3].contains("└─"),
            "out:\n{out}"
        );
        assert!(!lines[3].contains('│'), "out:\n{out}");
        assert!(
            lines[4].contains("⋯ 2 more — see --forks-limit"),
            "out:\n{out}"
        );
    }

    #[test]
    fn resolve_database_by_id_and_name() {
        let mut server = mockito::Server::new();
        // by-id path: direct GET /databases/db_abc succeeds
        let by_id_mock = server
            .mock("GET", "/v1/databases/db_abc")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_abc", "sales", "conn_1"))
            .create();
        // by-name path: GET /databases/warehouse → 404, then list, then detail
        let not_id = server
            .mock("GET", "/v1/databases/warehouse")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        let list = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db_abc","name":"sales","default_catalog":"db_abc","default_schema":"main"},{"id":"db_xyz","name":"warehouse","default_catalog":"db_xyz","default_schema":"main"}]}"#,
            )
            .create();
        let detail = server
            .mock("GET", "/v1/databases/db_xyz")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_xyz", "warehouse", "conn_2"))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let by_id = resolve_database(&api, "db_abc");
        assert_eq!(by_id.default_connection_id, "conn_1");
        let by_name = resolve_database(&api, "warehouse");
        assert_eq!(by_name.id, "db_xyz");
        by_id_mock.assert();
        not_id.assert();
        list.assert();
        detail.assert();
    }

    #[test]
    fn try_resolve_database_not_found() {
        let mut server = mockito::Server::new();
        // Direct id lookup returns 404
        server
            .mock("GET", "/v1/databases/missing")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        // List also returns nothing
        server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"databases":[]}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let err = try_resolve_database(&api, "missing").unwrap_err();
        assert!(err.contains("no database with id"));
    }

    #[test]
    fn try_resolve_database_rejects_ambiguous_name() {
        let mut server = mockito::Server::new();
        // Direct id lookup returns 404 (name isn't a valid id)
        server
            .mock("GET", "/v1/databases/sales")
            .with_status(404)
            .with_body(r#"{"error":"not found"}"#)
            .create();
        // List returns two entries with the same name
        server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db_1","name":"sales","default_catalog":"db_1","default_schema":"main"},{"id":"db_2","name":"sales","default_catalog":"db_2","default_schema":"main"}]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let err = try_resolve_database(&api, "sales").unwrap_err();
        assert!(err.contains("multiple databases"));
    }

    #[test]
    fn managed_table_paths() {
        assert_eq!(
            managed_table_load_path("conn1", "public", "orders"),
            "/connections/conn1/schemas/public/tables/orders/loads"
        );
        assert_eq!(
            managed_table_delete_path("conn1", "analytics", "events"),
            "/connections/conn1/schemas/analytics/tables/events"
        );
    }

    #[test]
    fn load_table_request_carries_mode() {
        let body = load_table_request("upl_abc", "replace", None, &[]);
        assert_eq!(body["mode"], "replace");
        assert_eq!(body["upload_id"], "upl_abc");

        let body = load_table_request("upl_abc", "append", None, &[]);
        assert_eq!(body["mode"], "append");
        assert_eq!(body["upload_id"], "upl_abc");
    }

    #[test]
    fn load_table_request_omits_format_and_key_unless_given() {
        // Omitted, not null: the server resolves the format itself from the
        // upload's content type, and an absent key means "the table's own".
        let body = load_table_request("upl_abc", "replace", None, &[]);
        assert!(body.get("format").is_none());
        assert!(body.get("key").is_none());

        let key = vec!["tenant".to_string(), "id".to_string()];
        let body = load_table_request("upl_abc", "upsert", Some("csv"), &key);
        assert_eq!(body["format"], "csv");
        assert_eq!(body["key"], serde_json::json!(["tenant", "id"]));
    }

    #[test]
    fn load_table_request_from_result_carries_mode() {
        let body = load_table_request_from_result("rslt_abc", "replace", &[]);
        assert_eq!(body["mode"], "replace");
        assert_eq!(body["result_id"], "rslt_abc");
        // A result load must not send an upload_id (the server rejects both).
        assert!(body.get("upload_id").is_none());

        let body = load_table_request_from_result("rslt_abc", "append", &[]);
        assert_eq!(body["mode"], "append");
        assert_eq!(body["result_id"], "rslt_abc");
        assert!(body.get("upload_id").is_none());
    }

    #[test]
    fn result_load_never_sends_a_format() {
        // A stored result is always parquet and the server rejects `format`
        // alongside `result_id`, so the builder has no way to send one.
        let body = load_table_request_from_result("rslt_abc", "replace", &["id".to_string()]);
        assert!(body.get("format").is_none());
        assert_eq!(body["key"], serde_json::json!(["id"]));
    }

    #[test]
    fn format_for_path_reads_the_extension() {
        assert_eq!(format_for_path("/data/orders.parquet"), Some("parquet"));
        assert_eq!(format_for_path("/data/ORDERS.PARQUET"), Some("parquet"));
        assert_eq!(format_for_path("/data/orders.csv"), Some("csv"));
        // Newline-delimited JSON answers to three spellings, all `json`.
        assert_eq!(format_for_path("a.json"), Some("json"));
        assert_eq!(format_for_path("a.jsonl"), Some("json"));
        assert_eq!(format_for_path("a.ndjson"), Some("json"));
        // Unknown and absent extensions send no format at all, leaving the
        // server to sniff the bytes — never a client-side rejection.
        assert_eq!(format_for_path("/data/orders.txt"), None);
        assert_eq!(format_for_path("/data/orders"), None);
    }

    #[test]
    fn sort_and_partition_keys_render_for_the_table_output() {
        // The layout is fixed at declaration, so the echo is the user's only
        // confirmation of what the server took.
        let sorted = sort_keys(&["created_at=desc".to_string(), "id".to_string()]).unwrap();
        assert_eq!(describe_sort_keys(&sorted), "created_at desc, id");

        let parts = partition_keys(&[
            "created_at=year".to_string(),
            "created_at=month".to_string(),
            "region".to_string(),
        ])
        .unwrap();
        assert_eq!(
            describe_partition_keys(&parts),
            "created_at:year, created_at:month, region",
            "identity prints bare — the partition is the value itself"
        );
    }

    /// Write `body` to a temp file named with `suffix`, for the rewrite tests.
    fn source_file(suffix: &str, body: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn a_json_array_file_is_rewritten_to_newline_delimited_json() {
        // The shape a `.json` file most often carries: what an HTTP API returns
        // and what `jq` writes. A `json` load reads one value per line, so the
        // array is rewritten before it goes up.
        let src = source_file(".json", "[{\"id\":1},{\"id\":2}]");
        let rewritten = json_source_rewrite(src.path(), Some("json"))
            .unwrap()
            .expect("an array is not newline-delimited, so it is rewritten");
        assert_eq!(
            std::fs::read_to_string(rewritten.path()).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n"
        );
        assert_eq!(
            crate::client::sdk::content_type_for_path(&rewritten.path().to_string_lossy()),
            "application/x-ndjson",
            "the rewrite's own name has to announce what it holds"
        );
    }

    #[test]
    fn a_pretty_printed_json_file_is_rewritten() {
        let src = source_file(".json", "{\n  \"id\": 1\n}\n");
        let rewritten = json_source_rewrite(src.path(), Some("json"))
            .unwrap()
            .expect("a value spanning lines is not newline-delimited");
        assert_eq!(
            std::fs::read_to_string(rewritten.path()).unwrap(),
            "{\"id\":1}\n"
        );
    }

    #[test]
    fn newline_delimited_json_is_uploaded_untouched() {
        // The fast path that keeps a large `.jsonl` from being rewritten to say
        // exactly the same thing.
        let src = source_file(".jsonl", "{\"id\":1}\n{\"id\":2}\n");
        assert!(
            json_source_rewrite(src.path(), Some("json"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_csv_or_parquet_source_is_never_reshaped() {
        // Only a json load reads rows off lines; nothing else is even sniffed
        // for shape, whatever its first byte looks like.
        let csv = source_file(".csv", "id,name\n1,a\n");
        assert!(
            json_source_rewrite(csv.path(), Some("csv"))
                .unwrap()
                .is_none()
        );
        let looks_like_json = source_file(".csv", "[{\"id\":1}]");
        assert!(
            json_source_rewrite(looks_like_json.path(), Some("csv"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_extensionless_json_array_is_claimed_as_json() {
        // With no extension the load sends no format and the server reads the
        // bytes — as csv, which a leading `[` fails on. A plain array is taken
        // as json here instead, and comes back rewritten.
        let src = source_file("", "[{\"id\":1}]");
        assert!(load_reads_json(None, b"  [{\"id\":1}]"));
        assert!(json_source_rewrite(src.path(), None).unwrap().is_some());
        // Newline-delimited bytes with no extension still go to the server to
        // sniff, which reads them correctly.
        assert!(!load_reads_json(None, b"{\"id\":1}\n{\"id\":2}\n"));
    }

    #[test]
    fn a_json_source_with_no_rows_is_refused() {
        let src = source_file(".json", "  \n");
        let err = json_source_rewrite(src.path(), Some("json")).unwrap_err();
        assert!(
            format!("{err:?}").contains("no json rows"),
            "an empty json file should say so here, not fail schema inference server-side: {err:?}"
        );
    }

    #[test]
    fn a_json_row_that_is_not_an_object_is_refused_before_upload() {
        let src = source_file(".json", "[{\"id\":1}, 7]");
        let err = json_source_rewrite(src.path(), Some("json")).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("one object per row"),
            "the error should name the shape a load needs: {msg}"
        );
    }

    #[test]
    fn format_for_path_ignores_a_url_query_string() {
        // A presigned storage URL carries its signature in the query, so the
        // extension has to be read from the path alone.
        assert_eq!(
            format_for_path("https://s3.example.com/b/listings.parquet?X-Amz-Signature=abc123"),
            Some("parquet")
        );
        assert_eq!(
            format_for_path("https://example.com/export.csv?v=2#top"),
            Some("csv")
        );
        // A dot in an earlier path segment is not the file's extension.
        assert_eq!(format_for_path("https://example.com/v1.2/export"), None);
    }

    #[test]
    fn sort_keys_default_to_ascending_and_reject_a_bad_direction() {
        assert_eq!(
            sort_keys(&["ts".to_string()]).unwrap(),
            vec![serde_json::json!({"column": "ts"})],
            "no direction is omitted, so the server applies its own default"
        );
        assert_eq!(
            sort_keys(&["ts=DESC".to_string()]).unwrap(),
            vec![serde_json::json!({"column": "ts", "direction": "desc"})]
        );
        assert!(sort_keys(&["ts=sideways".to_string()]).is_err());
    }

    #[test]
    fn partition_keys_default_to_identity_and_reject_a_bad_transform() {
        assert_eq!(
            partition_keys(&["region".to_string()]).unwrap(),
            vec![serde_json::json!({"column": "region", "transform": "identity"})]
        );
        assert_eq!(
            partition_keys(&["created_at=Month".to_string()]).unwrap(),
            vec![serde_json::json!({"column": "created_at", "transform": "month"})]
        );
        assert!(partition_keys(&["created_at=week".to_string()]).is_err());
    }

    #[test]
    fn table_rows_uses_default_prefix() {
        let rows = table_rows(
            "default",
            vec![InfoTable {
                schema: "public".into(),
                table: "orders".into(),
                synced: true,
                last_sync: Some("2026-05-19T00:00:00Z".into()),
            }],
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].full_name, "default.public.orders");
        assert!(rows[0].synced);
    }

    #[test]
    fn collect_tables_follows_cursor() {
        let mut server = mockito::Server::new();
        let page1 = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("connection_id".into(), "conn1".into()),
                mockito::Matcher::UrlEncoded("cursor".into(), "cur2".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":1000,"tables":[{"connection":"default","schema":"public","table":"b","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical","last_sync":null}],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        let page0 = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::UrlEncoded(
                "connection_id".into(),
                "conn1".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":1000,"tables":[{"connection":"default","schema":"public","table":"a","synced":false,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical","last_sync":null}],"has_more":true,"next_cursor":"cur2"}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let (tables, _, _) = collect_tables(&api, "conn1", None, None, None, None);
        page0.assert();
        page1.assert();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].table, "a");
        assert_eq!(tables[1].table, "b");
    }

    #[test]
    fn list_all_databases_follows_cursor() {
        let mut server = mockito::Server::new();
        // Page 2 (reached via ?cursor=cur2): the last database, no next_cursor.
        let page2 = server
            .mock("GET", "/v1/databases")
            .match_query(mockito::Matcher::UrlEncoded("cursor".into(), "cur2".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db2","name":"second","default_catalog":"c2","default_schema":"main"}],"count":1,"limit":1,"has_more":false,"next_cursor":null}"#,
            )
            .create();
        // Page 1 (first request, no cursor): first database + a next_cursor.
        let page1 = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"db1","name":"first","default_catalog":"c1","default_schema":"main"}],"count":1,"limit":1,"has_more":true,"next_cursor":"cur2"}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let dbs = list_all_databases(&api, None).unwrap();
        page1.assert();
        page2.assert();
        assert_eq!(dbs.len(), 2, "drain must reassemble both pages");
        assert_eq!(dbs[0].id, "db1");
        assert_eq!(dbs[1].id, "db2");
    }

    #[test]
    fn count_databases_reads_the_total_from_the_count_endpoint() {
        let mut server = mockito::Server::new();
        // The dedicated endpoint, hit exactly once — no paging. `expect(1)` is
        // the assertion that matters: the old implementation drained
        // /v1/databases page by page, and a regression back to that would show
        // up here as the wrong request being made.
        let count = server
            .mock("GET", "/v1/databases/count")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"total":7}"#)
            .expect(1)
            .create();
        // Registered but never expected to be called: counting must not touch
        // the listing at all.
        let listing = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[],"count":0,"limit":100,"has_more":false,"next_cursor":null}"#,
            )
            .expect(0)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let n = count_databases(&api).unwrap();
        count.assert();
        listing.assert();
        assert_eq!(n, 7);
    }

    #[test]
    fn count_databases_empty_workspace_is_zero() {
        let mut server = mockito::Server::new();
        let count = server
            .mock("GET", "/v1/databases/count")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"total":0}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let n = count_databases(&api).unwrap();
        count.assert();
        assert_eq!(n, 0);
    }

    #[test]
    fn database_count_serialization_shapes() {
        let c = DatabaseCount { count: 7 };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"count":7}"#);
        assert_eq!(serde_yaml::to_string(&c).unwrap(), "count: 7\n");
    }

    #[test]
    fn collect_tables_with_limit_makes_single_request_and_returns_cursor() {
        let mut server = mockito::Server::new();
        // Only one mock — verifies we do NOT follow the cursor when limit is set.
        let mock = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("connection_id".into(), "conn1".into()),
                mockito::Matcher::UrlEncoded("limit".into(), "5".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":5,"tables":[{"connection":"default","schema":"public","table":"a","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical","last_sync":null}],"has_more":true,"next_cursor":"page2"}"#,
            )
            .expect(1)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let (tables, has_more, next_cursor) =
            collect_tables(&api, "conn1", None, None, Some(5), None);
        mock.assert();
        assert_eq!(tables.len(), 1);
        assert!(has_more);
        assert_eq!(next_cursor.as_deref(), Some("page2"));
    }

    #[test]
    fn collect_tables_with_table_filter_passes_it_to_api() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("connection_id".into(), "conn1".into()),
                mockito::Matcher::UrlEncoded("table".into(), "orders".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":1000,"tables":[{"connection":"default","schema":"public","table":"orders","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical","last_sync":null}],"has_more":false,"next_cursor":null}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let (tables, _, _) = collect_tables(&api, "conn1", None, Some("orders"), None, None);
        mock.assert();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].table, "orders");
    }

    #[test]
    fn create_posts_to_databases_endpoint() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/v1/databases")
            .match_header("X-Workspace-Id", "ws-test")
            .with_status(201)
            .with_body(r#"{"id":"db_new","name":"mydb","default_catalog":"default","default_schema":"main","default_connection_id":"conn_abc"}"#)
            .match_body(mockito::Matcher::JsonString(
                serde_json::to_string(&create_database_request(
                    Some("mydb"),
                    None,
                    "public",
                    &["gdp".to_string()],
                    None,
        false,
    ))
                .unwrap(),
            ))
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws-test"));
        let body = create_database_request(
            Some("mydb"),
            None,
            "public",
            &["gdp".to_string()],
            None,
            false,
        );
        let (status, resp_body) = api.post_raw("/databases", &body).unwrap();
        assert_eq!(status.as_u16(), 201);
        let parsed: CreateDatabaseResponse = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("mydb"));
        assert_eq!(parsed.default_connection_id, "conn_abc");
        mock.assert();
    }

    #[test]
    fn table_declaration_body_sends_key_determines_as_constant_per_key() {
        let cols = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            table_declaration_body(
                "orders",
                &cols(&["order_id"]),
                &cols(&["event_date"]),
                &[],
                &[],
                None
            ),
            serde_json::json!({
                "name": "orders",
                "key": ["order_id"],
                "constant_per_key": ["event_date"],
            })
        );
        assert_eq!(
            table_declaration_body("orders", &[], &[], &[], &[], None),
            serde_json::json!({"name": "orders"})
        );
        assert_eq!(
            table_declaration_body("orders", &[], &[], &[], &[], Some("point_lookup")),
            serde_json::json!({"name": "orders", "layout": "point_lookup"})
        );
    }

    #[test]
    fn fork_database_request_defaults_name_to_source_label_fork() {
        let to_json = |r| serde_json::to_value(&r).unwrap();
        // Explicit --name wins over the derived default.
        assert_eq!(
            to_json(fork_database_request(
                Some("my-fork"),
                Some("sales"),
                None,
                None
            )),
            serde_json::json!({"name": "my-fork"})
        );
        // Omitted --name derives "<source-label>-fork".
        assert_eq!(
            to_json(fork_database_request(
                None,
                Some("sales"),
                Some("24h"),
                None
            )),
            serde_json::json!({"name": "sales-fork", "expires_at": "24h"})
        );
        // No name anywhere: send nothing and let the server default.
        assert_eq!(
            to_json(fork_database_request(None, None, None, None)),
            serde_json::json!({})
        );
        // --description is sent as given, line breaks intact.
        assert_eq!(
            to_json(fork_database_request(
                None,
                None,
                None,
                Some("what-if on Q3 pricing\nbefore the migration")
            )),
            serde_json::json!({"description": "what-if on Q3 pricing\nbefore the migration"})
        );
    }

    #[test]
    fn forked_from_row_leaves_the_description_to_its_own_line() {
        let row = forked_from_row(&ForkedFrom {
            database_id: "db_src".to_string(),
            name: Some("sales".to_string()),
            snapshot_id: Some(42),
            forked_at: None,
            description: Some("q3 what-if".to_string()),
        });
        assert!(row.contains("db_src"), "row: {row}");
        assert!(!row.contains("q3 what-if"), "row: {row}");
    }

    #[test]
    fn description_summary_keeps_one_short_line() {
        assert_eq!(description_summary("q3 what-if"), "q3 what-if");
        assert_eq!(description_summary("first line\nsecond"), "first line…");
        let long = "x".repeat(DESCRIPTION_SUMMARY_CHARS + 5);
        let summary = description_summary(&long);
        assert_eq!(summary.chars().count(), DESCRIPTION_SUMMARY_CHARS + 1);
        assert!(summary.ends_with('…'));
        // Multi-byte text is cut on a character boundary, not a byte.
        assert_eq!(
            description_summary(&"é".repeat(70)).chars().count(),
            DESCRIPTION_SUMMARY_CHARS + 1
        );
    }

    #[test]
    fn fork_posts_to_fork_endpoint_and_parses_create_response() {
        let mut server = mockito::Server::new();
        // resolve_database resolves by id directly
        let resolve = server
            .mock("GET", "/v1/databases/db_src")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_src", "sales", "conn_src"))
            .create();
        let fork = server
            .mock("POST", "/v1/databases/db_src/fork")
            .match_header("X-Workspace-Id", "ws1")
            .match_body(mockito::Matcher::JsonString(
                serde_json::to_string(&fork_database_request(None, Some("sales"), Some("1h"), None))
                    .unwrap(),
            ))
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"db_fork","name":"sales-fork","default_catalog":"default","default_connection_id":"conn_fork","default_schema":"main","expires_at":"2026-07-15T19:00:00Z"}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let db = resolve_database(&api, "db_src");
        let request = fork_database_request(None, db.name.as_deref(), Some("1h"), None);
        let resp = block(api.client().databases().fork(&db.id, request)).unwrap();
        assert_eq!(resp.id, "db_fork");
        assert_eq!(resp.name.flatten().as_deref(), Some("sales-fork"));
        assert_eq!(resp.default_connection_id, "conn_fork");
        assert_eq!(
            resp.expires_at.flatten().as_deref(),
            Some("2026-07-15T19:00:00Z")
        );
        resolve.assert();
        fork.assert();
    }

    #[test]
    fn fork_unforkable_source_surfaces_api_error_body() {
        let mut server = mockito::Server::new();
        let fork = server
            .mock("POST", "/v1/databases/db_old/fork")
            .with_status(400)
            .with_body(
                r#"{"error":{"code":"BAD_REQUEST","message":"forking a database is only supported for DuckLake-backed catalogs; source database 'db_old' uses storage backend 'parquet'"}}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let err = block(
            api.client()
                .databases()
                .fork("db_old", fork_database_request(None, None, None, None)),
        )
        .expect_err("unforkable source should return an error");
        match err {
            ApiError::Status { status, body } => {
                assert_eq!(status.as_u16(), 400);
                assert!(
                    crate::util::api_error(body).contains("DuckLake-backed"),
                    "expected DuckLake message"
                );
            }
            other => panic!("expected Status error, got {other:?}"),
        }
        fork.assert();
    }

    #[test]
    fn lock_retry_after_matches_resource_locked_only() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let locked = r#"{"error":{"code":"RESOURCE_LOCKED","message":"another operation is already running for conn:c:public:t; retry shortly"}}"#;
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(
            lock_retry_after(reqwest::StatusCode::CONFLICT, &headers, locked),
            Some(std::time::Duration::from_secs(5))
        );
        // No header: still transient, fall back rather than give up.
        assert_eq!(
            lock_retry_after(reqwest::StatusCode::CONFLICT, &HeaderMap::new(), locked),
            Some(LOCK_RETRY_FALLBACK)
        );
        // A permanent 409 is never retried, however it is worded.
        let conflict = r#"{"error":{"code":"CONFLICT","message":"another operation is already running; retry shortly"}}"#;
        assert_eq!(
            lock_retry_after(reqwest::StatusCode::CONFLICT, &headers, conflict),
            None
        );
        // Same code on a different status is not a lock.
        assert_eq!(
            lock_retry_after(reqwest::StatusCode::BAD_REQUEST, &headers, locked),
            None
        );
    }

    #[test]
    fn load_retries_resource_locked_until_it_succeeds() {
        let mut server = mockito::Server::new();
        let locked = server
            .mock("POST", "/v1/connections/c1/schemas/public/tables/t/loads")
            .with_status(409)
            .with_header("retry-after", "0")
            .with_body(r#"{"error":{"code":"RESOURCE_LOCKED","message":"another operation is already running for conn:c1:public:t; retry shortly"}}"#)
            .expect(2)
            .create();
        let ok = server
            .mock("POST", "/v1/connections/c1/schemas/public/tables/t/loads")
            .with_status(200)
            .with_body(r#"{"connection_id":"c1","schema_name":"public","table_name":"t","row_count":1,"arrow_schema_json":"{}"}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let body = load_table_request("upl_1", "append", None, &[]);
        let mut waits = 0;
        let (status, _) = post_load_with_retry(
            &api,
            "/connections/c1/schemas/public/tables/t/loads",
            &body,
            30,
            |_| waits += 1,
        )
        .unwrap();
        assert!(status.is_success());
        assert_eq!(waits, 2, "caller is told about every pause");
        locked.assert();
        ok.assert();
    }

    #[test]
    fn load_retry_timeout_zero_sends_once_and_returns_the_409() {
        let mut server = mockito::Server::new();
        let locked = server
            .mock("POST", "/v1/connections/c1/schemas/public/tables/t/loads")
            .with_status(409)
            .with_header("retry-after", "5")
            .with_body(r#"{"error":{"code":"RESOURCE_LOCKED","message":"busy"}}"#)
            .expect(1)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let body = load_table_request("upl_1", "append", None, &[]);
        let (status, resp) = post_load_with_retry(
            &api,
            "/connections/c1/schemas/public/tables/t/loads",
            &body,
            0,
            |_| panic!("must not wait with a zero budget"),
        )
        .unwrap();
        assert_eq!(status.as_u16(), 409);
        assert_eq!(crate::util::api_error(resp), "busy");
        locked.assert();
    }

    #[test]
    fn tables_load_uses_default_connection_id() {
        let mut server = mockito::Server::new();
        // resolve_database resolves by id directly
        let resolve = server
            .mock("GET", "/v1/databases/db_1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_1", "sales", "conn_default"))
            .create();
        let load = server
            .mock(
                "POST",
                "/v1/connections/conn_default/schemas/public/tables/orders/loads",
            )
            .match_body(mockito::Matcher::JsonString(
                serde_json::to_string(&load_table_request("upl_123", "replace", None, &[]))
                    .unwrap(),
            ))
            .with_status(200)
            .with_body(
                r#"{
                "connection_id":"conn_default",
                "schema_name":"public",
                "table_name":"orders",
                "row_count":42,
                "arrow_schema_json":"{}"
            }"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let db = resolve_database(&api, "db_1");
        let path = managed_table_load_path(&db.default_connection_id, "public", "orders");
        let body = load_table_request("upl_123", "replace", None, &[]);
        let (status, resp_body) = api.post_raw(&path, &body).unwrap();
        assert!(status.is_success());
        let parsed: LoadManagedTableResponse = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(parsed.row_count, 42);
        assert_eq!(parsed.table_name, "orders");
        resolve.assert();
        load.assert();
    }

    #[test]
    fn tables_load_from_result_posts_result_id_scoped_to_target() {
        let mut server = mockito::Server::new();
        let resolve = server
            .mock("GET", "/v1/databases/db_1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_1", "sales", "conn_default"))
            .create();
        // A result load hits the same loads endpoint with a result_id body and no
        // upload step (no POST /v1/uploads mock is registered). The server scopes
        // a result-sourced load by X-Database-Id, so the request must carry the
        // resolved target database id.
        let load = server
            .mock(
                "POST",
                "/v1/connections/conn_default/schemas/public/tables/orders/loads",
            )
            .match_header("X-Database-Id", "db_1")
            .match_body(mockito::Matcher::JsonString(
                serde_json::to_string(&load_table_request_from_result("rslt_123", "replace", &[]))
                    .unwrap(),
            ))
            .with_status(200)
            .with_body(
                r#"{
                "connection_id":"conn_default",
                "schema_name":"public",
                "table_name":"orders",
                "row_count":42,
                "arrow_schema_json":"{}"
            }"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let db = resolve_database(&api, "db_1");
        // Mirror tables_load: scope to the resolved target database so the load
        // carries X-Database-Id.
        let api = api.scoped_to_database_opt(Some(db.id.as_str()));
        let path = managed_table_load_path(&db.default_connection_id, "public", "orders");
        let body = load_table_request_from_result("rslt_123", "replace", &[]);
        let (status, resp_body) = api.post_raw(&path, &body).unwrap();
        assert!(status.is_success());
        let parsed: LoadManagedTableResponse = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(parsed.row_count, 42);
        assert_eq!(parsed.table_name, "orders");
        resolve.assert();
        load.assert();
    }

    #[test]
    fn tables_delete_uses_default_connection_id() {
        let mut server = mockito::Server::new();
        let resolve = server
            .mock("GET", "/v1/databases/db_1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(full_detail("db_1", "sales", "conn_default"))
            .create();
        let delete = server
            .mock(
                "DELETE",
                "/v1/connections/conn_default/schemas/public/tables/orders",
            )
            .with_status(204)
            .with_body("")
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let db = resolve_database(&api, "db_1");
        let path = managed_table_delete_path(&db.default_connection_id, "public", "orders");
        let (status, _) = api.delete_raw(&path).unwrap();
        assert_eq!(status.as_u16(), 204);
        resolve.assert();
        delete.assert();
    }

    #[test]
    fn load_response_parses_row_count_and_names() {
        let body = r#"{
            "connection_id":"conn1",
            "schema_name":"analytics",
            "table_name":"events",
            "row_count":99,
            "arrow_schema_json":"{}"
        }"#;
        let parsed: LoadManagedTableResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.schema_name, "analytics");
        assert_eq!(parsed.table_name, "events");
        assert_eq!(parsed.row_count, 99);
    }

    // The `--url` path downloads to a temp file and then exits via
    // `process::exit` if the upload fails. Because `process::exit` runs no
    // destructors, the temp file must be deleted by `upload_temp_file` before
    // it returns the `Err` the caller exits on — not by a guard in the caller's
    // scope. These tests pin that contract for both arms.
    #[test]
    fn upload_temp_file_removes_temp_on_upload_failure() {
        let temp = tempfile::Builder::new()
            .suffix(".parquet")
            .tempfile()
            .unwrap();
        let path = temp.path().to_path_buf();
        assert!(path.exists());

        let result: Result<String, ApiError> = upload_temp_file(temp, |p| {
            assert!(p.exists(), "file present while the upload runs");
            Err(ApiError::Transport("upload boom".into()))
        });

        assert!(result.is_err());
        assert!(
            !path.exists(),
            "temp file must be removed before the failure is returned (caller exits without unwinding)"
        );
    }

    #[test]
    fn upload_temp_file_removes_temp_on_success() {
        let temp = tempfile::Builder::new()
            .suffix(".parquet")
            .tempfile()
            .unwrap();
        let path = temp.path().to_path_buf();

        let result = upload_temp_file(temp, |_p| Ok("upid_123".to_string()));

        assert_eq!(result.unwrap(), "upid_123");
        assert!(!path.exists(), "temp file must be removed on success");
    }

    /// A staged download plus the rewrite that may replace it, for the
    /// lifetime tests below.
    fn staged_pair() -> (tempfile::NamedTempFile, tempfile::NamedTempFile) {
        (
            tempfile::Builder::new().suffix(".json").tempfile().unwrap(),
            tempfile::Builder::new()
                .suffix(".jsonl")
                .tempfile()
                .unwrap(),
        )
    }

    #[test]
    fn a_rewritten_download_is_deleted_before_the_upload() {
        // Once the rewrite holds the rows the download is dead weight, and the
        // upload is the long part: keeping both would put two copies of a
        // multi-gigabyte source on disk for its whole duration (a 5 GB array
        // needing 10 GB of temp, then ENOSPC on a small runner).
        let (download, rewrite) = staged_pair();
        let download_path = download.path().to_path_buf();
        let rewrite_path = rewrite.path().to_path_buf();

        let (source, rewritten) = download_to_upload(download, |_| Ok(Some(rewrite))).unwrap();

        assert!(rewritten);
        assert_eq!(source.path(), rewrite_path);
        assert!(
            !download_path.exists(),
            "the download must be gone before the upload starts"
        );
        assert!(rewrite_path.exists(), "the rewrite is what gets uploaded");
    }

    #[test]
    fn a_download_that_needs_no_rewrite_is_the_upload() {
        // Nothing replaced it, so it has to survive to be uploaded — the case
        // that stops this from being a plain "delete the download first".
        let (download, _) = staged_pair();
        let download_path = download.path().to_path_buf();

        let (source, rewritten) = download_to_upload(download, |_| Ok(None)).unwrap();

        assert!(!rewritten);
        assert_eq!(source.path(), download_path);
        assert!(download_path.exists());
    }

    #[test]
    fn a_failed_reshape_deletes_the_download() {
        // The caller exits on this error without unwinding, so cleanup has to
        // happen here — the rule `upload_temp_file` documents.
        let (download, _) = staged_pair();
        let download_path = download.path().to_path_buf();

        let err = download_to_upload(download, |_| {
            Err(ApiError::Transport("reshape boom".into()))
        })
        .unwrap_err();

        assert!(matches!(err, ApiError::Transport(_)));
        assert!(
            !download_path.exists(),
            "temp file must be removed before the failure is returned"
        );
    }

    // --- `set`'s advisory existence check -----------------------------------

    /// A database API token is denied `GET /v1/databases/{id}` by its
    /// allow-list. Since `set` only writes local config, that 403 means "can't
    /// verify", not "doesn't exist" — treating it as fatal would lock such a
    /// credential out of `databases set` entirely, and with it out of
    /// `load_current_database`, which is the whole setup path.
    #[test]
    fn set_existence_check_treats_403_as_unverifiable() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/databases/dbid_x")
            .with_status(403)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"code":"ACCESS_DENIED","message":"not allowed"}}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        assert!(
            database_exists_or_unverifiable(get_database(&api, "dbid_x"))
                .expect("a 403 must not abort the command"),
            "403 must be treated as 'proceed', not 'missing'"
        );
    }

    /// A 404 is the server positively saying the id is wrong — still fatal, so
    /// a typo'd id doesn't get silently written into config.
    #[test]
    fn set_existence_check_treats_404_as_missing() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/databases/dbid_gone")
            .with_status(404)
            .with_body(r#"{"error":{"code":"NOT_FOUND","message":"no such database"}}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        assert!(
            !database_exists_or_unverifiable(get_database(&api, "dbid_gone"))
                .expect("a 404 is a clean answer, not a transport failure"),
            "404 must report the database as missing"
        );
    }

    /// Anything else still surfaces — a 500 or a transport failure shouldn't be
    /// quietly reinterpreted as "can't verify, carry on".
    #[test]
    fn set_existence_check_propagates_other_errors() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/databases/dbid_boom")
            .with_status(500)
            .with_body("boom")
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        match database_exists_or_unverifiable(get_database(&api, "dbid_boom")) {
            Err(ApiError::Status { status, .. }) => {
                assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR)
            }
            other => panic!("expected the 500 to propagate, got {other:?}"),
        }
    }
}
