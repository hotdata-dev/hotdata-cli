use crate::client::sdk::{Api, ApiError, block, block_with_wakeup, none_if_404};
use crate::commands::databases;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::ControlFlow;

#[derive(Deserialize, Serialize)]
struct Index {
    index_name: String,
    index_type: String,
    columns: Vec<String>,
    metric: Option<String>,
    /// Source text column for an embedding-backed vector index. Queries name it
    /// in `vector_distance(<source_column>, …)`, whereas `columns` holds the
    /// generated embedding column. Absent for BM25, sorted, and direct
    /// (existing-column) vector indexes. Older servers omit it entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_column: Option<String>,
    /// How a vector index organises its vectors: `hnsw` or `ivf`. Absent for
    /// BM25 and sorted indexes, and from servers that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    algorithm: Option<String>,
    /// Share of an `ivf` index a search reads, when the index was created with
    /// an explicit one. Absent means the server's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe_fraction: Option<f64>,
    /// Stored precision of a vector index, when created with an explicit one.
    /// Absent means the column's own precision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vector_precision: Option<String>,
    /// Number of clusters an `ivf` index was built with — what the build
    /// fitted, which can be fewer than the `--nlist` requested. Absent for
    /// every other kind of index, and from servers that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nlist: Option<u64>,
    status: String,
    created_at: String,
    updated_at: String,
}

impl Index {
    /// Column a search query targets: the embedding **source** column when the
    /// index is auto-embed (`source_column` set), otherwise the first indexed
    /// column. For auto-embed indexes `columns` holds the generated embedding
    /// column, which the server's `vector_distance` rewrite does not match —
    /// the source column is what callers must name.
    fn search_column(&self) -> Option<String> {
        self.source_column
            .clone()
            .or_else(|| self.columns.first().cloned())
    }

    /// Columns this index added to the table. Only an auto-embed vector index
    /// has any: `source_column` is the text it reads, and `columns` is the
    /// embedding column it wrote. A direct vector, BM25, or sorted index
    /// indexes columns that were already there, so it generated none.
    fn generated_columns(&self) -> Vec<String> {
        match self.source_column {
            Some(_) => self.columns.clone(),
            None => Vec::new(),
        }
    }
}

#[derive(Serialize)]
struct IndexRow {
    #[serde(flatten)]
    inner: Index,
    #[serde(skip_serializing_if = "Option::is_none")]
    table: Option<String>,
}

#[derive(Deserialize)]
struct ListResponse {
    indexes: Vec<Index>,
}

#[derive(Deserialize)]
struct InfoTable {
    connection: String,
    schema: String,
    table: String,
}

#[derive(Deserialize)]
struct ConnectionRef {
    id: String,
    name: String,
}

fn connection_label_to_id_map(connections: &[ConnectionRef]) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for c in connections {
        m.insert(c.name.clone(), c.id.clone());
    }
    m
}

fn connection_lookup(api: &Api) -> Result<HashMap<String, String>, ApiError> {
    let resp = block(api.client().connections().list())?;
    let refs: Vec<ConnectionRef> = resp
        .connections
        .into_iter()
        .map(|c| ConnectionRef {
            id: c.id,
            name: c.name,
        })
        .collect();
    Ok(connection_label_to_id_map(&refs))
}

/// Pick the connection id to address a per-table index call with during a
/// connection-wide scan.
///
/// Prefers the caller-supplied `--connection-id`: it always resolves, including
/// for a database-scoped connection whose `information_schema` `label`
/// (`__db_*`) is absent from `connections list` (that listing hides
/// database-scoped connections, so `name_to_id` can't map it — #161). The scan's
/// tables are already filtered to that connection, so the supplied id is correct
/// for every row. With no `--connection-id` (the list-everything case), maps the
/// label back to an id, falling back to the label itself.
fn scan_connection_id<'a>(
    supplied: Option<&'a str>,
    label: &'a str,
    name_to_id: &'a HashMap<String, String>,
) -> &'a str {
    supplied
        .or_else(|| name_to_id.get(label).map(String::as_str))
        .unwrap_or(label)
}

/// One table to scan for indexes, paired with the connection id its per-table
/// index call must address and the catalog its rows are labelled under.
/// `table.connection` is what `information_schema` reports, which for an
/// instant database is its internal `__db_*` label; `label` is the database's
/// catalog instead, the name its tables are queried by.
struct ScanTarget {
    conn_id: String,
    label: String,
    table: InfoTable,
}

/// The catalog an instant database's tables are queried under: its
/// `default_catalog`, else its name, else `default`.
pub(crate) fn database_catalog(db: &databases::Database) -> String {
    catalog_label(db.default_catalog.as_deref(), db.name.as_deref())
}

fn catalog_label(default_catalog: Option<&str>, name: Option<&str>) -> String {
    default_catalog.or(name).unwrap_or("default").to_string()
}

/// An instant database's own connection and the catalog its tables are
/// labelled under in `search list`.
pub struct DatabaseConnection<'a> {
    pub connection_id: &'a str,
    pub catalog: &'a str,
}

/// Resolve the `default_connection_id` and catalog of every instant database
/// in the workspace, in parallel.
///
/// These are exactly the connections the whole-workspace `information_schema`
/// enumeration omits and `connections list` hides (#168), so the unscoped scan
/// can't discover them any other way. `databases list` summaries don't carry the
/// connection id, so each database needs a `databases get`; a database deleted
/// between the list and the get (404) is skipped, any other error surfaces
/// loudly to match the rest of this path.
fn managed_db_connections(api: &Api) -> Result<Vec<(String, String)>, ApiError> {
    let ids = databases::list_database_ids(api)?;
    let conns: Result<Vec<Option<(String, String)>>, ApiError> = ids
        .par_iter()
        .map(|id| {
            Ok(none_if_404(databases::get_database(api, id))?.map(|db| {
                let catalog = database_catalog(&db);
                (db.default_connection_id, catalog)
            }))
        })
        .collect();
    Ok(conns?.into_iter().flatten().collect())
}

/// Build the per-table scan list for a whole-workspace (unscoped) `indexes
/// list`.
///
/// The workspace-wide `information_schema` enumeration returns only
/// regular-connection tables — instant-database catalogs never appear there, and
/// `connections list` hides their connections (#168). So instant databases are
/// discovered separately via [`managed_db_connections`] and each is scanned
/// with a connection-scoped `information_schema` call, exactly like the
/// `--connection-id` path. The two table sets are disjoint: an instant database's
/// connection is never returned by `connections list`.
fn workspace_scan_targets(
    api: &Api,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<Vec<ScanTarget>, ApiError> {
    // Regular connections: one workspace-wide enumeration, label (= connection
    // name) mapped back to its id, falling back to the label itself (#161).
    let name_to_id = connection_lookup(api)?;
    let mut targets: Vec<ScanTarget> = collect_tables(api, None, schema, table)?
        .into_iter()
        .map(|t| {
            let conn_id = scan_connection_id(None, &t.connection, &name_to_id).to_string();
            ScanTarget {
                conn_id,
                label: t.connection.clone(),
                table: t,
            }
        })
        .collect();

    // Instant databases: discover their hidden connections, then scan each
    // scoped (the per-connection enumeration is what surfaces `__db_*` tables).
    let db_conns = managed_db_connections(api)?;
    let managed: Result<Vec<Vec<ScanTarget>>, ApiError> = db_conns
        .par_iter()
        .map(|(conn, catalog)| {
            collect_tables(api, Some(conn), schema, table).map(|tables| {
                tables
                    .into_iter()
                    .map(|t| ScanTarget {
                        conn_id: conn.clone(),
                        label: catalog.clone(),
                        table: t,
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    targets.extend(managed?.into_iter().flatten());
    Ok(targets)
}

/// Gather index rows across a connection's (or the workspace's) tables — the
/// `indexes list` path when no full `connection.schema.table` triple is given.
///
/// With a database's connection, enumerates that connection's tables and
/// fetches each table's indexes against it (the database-scoped case fixed in
/// #161), labelling rows with the database's catalog.
/// Without one, [`workspace_scan_targets`] assembles the list across both
/// regular connections and instant databases (#168). Skipped connections /
/// missing tables surface as no rows for that table, not an error.
fn collect_connection_wide(
    api: &Api,
    database: Option<&DatabaseConnection<'_>>,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<Vec<IndexRow>, ApiError> {
    let targets = match database {
        Some(db) => collect_tables(api, Some(db.connection_id), schema, table)?
            .into_iter()
            .map(|t| ScanTarget {
                conn_id: db.connection_id.to_string(),
                label: db.catalog.to_string(),
                table: t,
            })
            .collect(),
        None => workspace_scan_targets(api, schema, table)?,
    };
    let per_table: Result<Vec<(String, Vec<Index>)>, ApiError> = targets
        .par_iter()
        .map(|tg| {
            let t = &tg.table;
            let full = format!("{}.{}.{}", tg.label, t.schema, t.table);
            let indexes = list_one_table_scan(api, &tg.conn_id, &t.schema, &t.table)?;
            Ok((full, indexes))
        })
        .collect();
    let mut rows: Vec<IndexRow> = Vec::new();
    for (full, indexes) in per_table? {
        for i in indexes {
            rows.push(IndexRow {
                inner: i,
                table: Some(full.clone()),
            });
        }
    }
    Ok(rows)
}

/// How to continue after merging one `/information_schema` page.
fn information_schema_followup(
    has_more: bool,
    next_cursor: Option<String>,
) -> ControlFlow<(), String> {
    if !has_more {
        return ControlFlow::Break(());
    }
    let Some(c) = next_cursor else {
        return ControlFlow::Break(());
    };
    ControlFlow::Continue(c)
}

fn sort_info_tables(tables: &mut [InfoTable]) {
    tables.sort_by(|a, b| {
        a.connection
            .cmp(&b.connection)
            .then_with(|| a.schema.cmp(&b.schema))
            .then_with(|| a.table.cmp(&b.table))
    });
}

fn collect_tables(
    api: &Api,
    connection_id: Option<&str>,
    schema: Option<&str>,
    table: Option<&str>,
) -> Result<Vec<InfoTable>, ApiError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let resp = block(api.client().information_schema().get(
            connection_id,
            schema,
            table,
            None,
            None,
            cursor.as_deref(),
        ))?;
        out.extend(resp.tables.into_iter().map(|t| InfoTable {
            connection: t.connection,
            schema: t.schema,
            table: t.table,
        }));
        let next_cursor = resp.next_cursor.flatten();
        match information_schema_followup(resp.has_more, next_cursor) {
            ControlFlow::Break(()) => break,
            ControlFlow::Continue(c) => cursor = Some(c),
        }
    }
    sort_info_tables(&mut out);
    Ok(out)
}

fn list_one_table(
    api: &Api,
    connection_id: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<Index>, ApiError> {
    // The SDK's typed `IndexInfoResponse.status` is a closed `ready`/`pending`
    // enum; the CLI accepts any status string for display. Keep the CLI's own
    // tolerant deserialization via the seam's untyped GET escape hatch.
    let path = format!("/connections/{connection_id}/tables/{schema}/{table}/indexes");
    let body: ListResponse = api.get_json(&path, &[])?;
    Ok(body.indexes)
}

fn list_one_table_scan(
    api: &Api,
    connection_id: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<Index>, ApiError> {
    let path = format!("/connections/{connection_id}/tables/{schema}/{table}/indexes");
    match none_if_404(api.get_json::<ListResponse>(&path, &[]))? {
        Some(body) => Ok(body.indexes),
        None => Ok(Vec::new()),
    }
}

pub fn list(
    workspace_id: &str,
    database: Option<&DatabaseConnection<'_>>,
    schema: Option<&str>,
    table: Option<&str>,
    format: &str,
) {
    let api = Api::new(Some(workspace_id));

    // One spinner over the whole fetch — the unscoped path is a
    // whole-workspace scan (many requests) that otherwise sits silent.
    // The database discovery inside is deliberately spinner-less
    // (databases::list_database_ids) so nothing fights for the line.
    let spinner = crate::util::spinner("Loading indexes…");
    let result = match (database, schema, table) {
        (Some(db), Some(sch), Some(tbl)) => {
            list_one_table(&api, db.connection_id, sch, tbl).map(|indexes| {
                let rows: Vec<IndexRow> = indexes
                    .into_iter()
                    .map(|i| IndexRow {
                        inner: i,
                        table: None,
                    })
                    .collect();
                (rows, false)
            })
        }
        _ => collect_connection_wide(&api, database, schema, table).map(|rows| (rows, true)),
    };
    // An index appears in the listing only once its build has finished, so an
    // `--async` build still running would otherwise leave no trace here. The
    // jobs listing carries no index name or table, so this can only say how
    // many builds are active in the workspace. Best-effort: a failed lookup
    // just leaves the note out.
    let active_builds = if format == "table" && result.is_ok() {
        crate::commands::jobs::active_index_builds(&api)
    } else {
        None
    };
    spinner.finish_and_clear();
    let (rows, multi_table) = result.unwrap_or_else(|e| e.exit());

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&rows).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&rows).unwrap()),
        "table" => {
            if rows.is_empty() {
                use crate::style::Stylize;
                eprintln!("{}", "No indexes found.".dark_grey());
            } else {
                let table_rows: Vec<Vec<String>> =
                    rows.iter().map(|r| list_row(r, multi_table)).collect();
                crate::output::table::print(list_headers(multi_table), &table_rows);
            }
            if let Some(note) = active_builds.and_then(active_builds_note) {
                use crate::style::Stylize;
                eprintln!("{}", note.dark_grey());
            }
        }
        _ => unreachable!(),
    }
}

/// The note `search list` prints while index builds are still running, or
/// `None` when there are none.
fn active_builds_note(count: usize) -> Option<String> {
    let lead = match count {
        0 => return None,
        1 => "1 index build is".to_string(),
        n => format!("{n} index builds are"),
    };
    Some(format!(
        "{lead} still running in this workspace; an index is listed once its build \
         finishes. Track builds with 'hotdata jobs list --job-type create_index'."
    ))
}

/// Column headers for `search list`'s table output. A connection-wide listing
/// spans tables, so it leads with the table each index belongs to.
fn list_headers(multi_table: bool) -> &'static [&'static str] {
    const MULTI: &[&str] = &[
        "TABLE",
        "NAME",
        "TYPE",
        "COLUMNS",
        "METRIC",
        "ALGORITHM",
        "NLIST",
        "STATUS",
        "CREATED",
    ];
    if multi_table { MULTI } else { &MULTI[1..] }
}

/// One `search list` table row, matching `list_headers`. Settings an index
/// does not have (a BM25 index's metric, an hnsw index's `nlist`) are blank.
fn list_row(r: &IndexRow, multi_table: bool) -> Vec<String> {
    let mut row = Vec::with_capacity(9);
    if multi_table {
        row.push(r.table.clone().unwrap_or_default());
    }
    row.extend([
        r.inner.index_name.clone(),
        r.inner.index_type.clone(),
        list_columns(&r.inner),
        r.inner.metric.clone().unwrap_or_default(),
        r.inner.algorithm.clone().unwrap_or_default(),
        r.inner.nlist.map(|n| n.to_string()).unwrap_or_default(),
        r.inner.status.clone(),
        crate::util::format_date(&r.inner.created_at),
    ]);
    row
}

/// The `COLUMNS` cell of `search list`. An embedding-backed vector index
/// indexes the column it generated, so the cell also names the text column the
/// embeddings come from — the column a search names.
fn list_columns(index: &Index) -> String {
    let columns = index.columns.join(", ");
    match &index.source_column {
        Some(source) => format!("{columns} (from {source})"),
        None => columns,
    }
}

/// Where an index is being created or deleted.
pub enum IndexScope<'a> {
    Connection {
        connection_id: &'a str,
        schema: &'a str,
        table: &'a str,
    },
}

impl IndexScope<'_> {
    fn create_path(&self) -> String {
        match self {
            IndexScope::Connection {
                connection_id,
                schema,
                table,
            } => format!("/connections/{connection_id}/tables/{schema}/{table}/indexes"),
        }
    }

    // Retained only for path-shape regression tests; delete now routes through
    // the SDK `indexes()` handle by scope variant rather than a formatted path.
    // `#[cfg(test)]` keeps it as a test guard without shipping it in the binary.
    #[cfg(test)]
    fn delete_path(&self, index_name: &str) -> String {
        match self {
            IndexScope::Connection {
                connection_id,
                schema,
                table,
            } => {
                format!("/connections/{connection_id}/tables/{schema}/{table}/indexes/{index_name}")
            }
        }
    }
}

/// How a vector index stores and searches its vectors. Every field is
/// optional and is sent only when set, so leaving them all unset sends the
/// same request as before these options existed and the server applies its
/// defaults (an `hnsw` index). The server validates combinations — e.g. `nlist`
/// without `algorithm = ivf` — and its message is surfaced as-is.
#[derive(Default)]
pub struct VectorIndexOptions<'a> {
    pub algorithm: Option<&'a str>,
    pub nlist: Option<u32>,
    pub probe_fraction: Option<f64>,
    pub vector_precision: Option<&'a str>,
}

/// Build the JSON body for `POST .../indexes`. Optional fields are omitted
/// rather than sent as `null`.
#[allow(clippy::too_many_arguments)]
fn create_body(
    name: &str,
    cols: &[&str],
    index_type: &str,
    metric: Option<&str>,
    async_mode: bool,
    embedding_provider_id: Option<&str>,
    dimensions: Option<u32>,
    output_column: Option<&str>,
    description: Option<&str>,
    vector: &VectorIndexOptions<'_>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "index_name": name,
        "columns": cols,
        "index_type": index_type,
        "async": async_mode,
    });
    if let Some(m) = metric {
        body["metric"] = serde_json::json!(m);
    }
    if let Some(p) = embedding_provider_id {
        body["embedding_provider_id"] = serde_json::json!(p);
    }
    if let Some(d) = dimensions {
        body["dimensions"] = serde_json::json!(d);
    }
    if let Some(o) = output_column {
        body["output_column"] = serde_json::json!(o);
    }
    if let Some(d) = description {
        body["description"] = serde_json::json!(d);
    }
    if let Some(a) = vector.algorithm {
        body["algorithm"] = serde_json::json!(a);
    }
    if let Some(n) = vector.nlist {
        body["nlist"] = serde_json::json!(n);
    }
    if let Some(f) = vector.probe_fraction {
        body["probe_fraction"] = serde_json::json!(f);
    }
    if let Some(p) = vector.vector_precision {
        body["vector_precision"] = serde_json::json!(p);
    }
    body
}

#[allow(clippy::too_many_arguments)]
pub fn create(
    workspace_id: &str,
    scope: IndexScope<'_>,
    name: &str,
    columns: &str,
    index_type: &str,
    metric: Option<&str>,
    async_mode: bool,
    embedding_provider_id: Option<&str>,
    dimensions: Option<u32>,
    output_column: Option<&str>,
    description: Option<&str>,
    vector: &VectorIndexOptions<'_>,
    output: &str,
) {
    use crate::style::Stylize;

    let cols: Vec<&str> = columns.split(',').map(str::trim).collect();

    let auto_embed_set = embedding_provider_id.is_some()
        || dimensions.is_some()
        || output_column.is_some()
        || description.is_some();
    if auto_embed_set && index_type != "vector" {
        eprintln!(
            "{}",
            "--embedding-provider-id, --dimensions, --output-column, and --description are only valid with --type vector".red()
        );
        std::process::exit(1);
    }
    if index_type == "vector" && cols.len() != 1 {
        eprintln!(
            "{}",
            "--type vector requires exactly one column in --columns".red()
        );
        std::process::exit(1);
    }

    let api = Api::new(Some(workspace_id));

    let body = create_body(
        name,
        &cols,
        index_type,
        metric,
        async_mode,
        embedding_provider_id,
        dimensions,
        output_column,
        description,
        vector,
    );

    // POST stays on the seam's raw helper: the SDK's `create_index` deserializes
    // into `IndexInfoResponse`, which has no job `id` field, so the async-mode
    // `job_id` output below could not be recovered from the typed model.
    let (status, resp_body) = api
        .post_raw(&scope.create_path(), &body)
        .unwrap_or_else(|e| e.exit());

    if !status.is_success() {
        eprintln!("{}", crate::util::api_error(resp_body).red());
        std::process::exit(1);
    }

    if let Some(rendered) = render_create_response(&resp_body, async_mode, output) {
        print!("{rendered}");
        return;
    }

    if async_mode {
        let parsed: serde_json::Value = serde_json::from_str(&resp_body).unwrap_or_default();
        let job_id = parsed["id"].as_str().unwrap_or("unknown");
        println!("{}", "Index creation submitted.".green());
        println!("job_id: {}", job_id);
        println!(
            "{}",
            format!("Use 'hotdata jobs {}' to check status.", job_id).dark_grey()
        );
    } else {
        println!("{}", "Index created.".green());
    }
}

/// The structured form of a create-index response: the API body as-is, plus a
/// top-level `job_id` alias of the job's `id` in async mode so scripts have a
/// stable field to read.
pub(crate) fn create_response_value(resp_body: &str, async_mode: bool) -> serde_json::Value {
    let mut value: serde_json::Value =
        serde_json::from_str(resp_body).unwrap_or(serde_json::Value::Null);
    if async_mode {
        let job_id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
        match value.as_object_mut() {
            Some(obj) => {
                obj.entry("job_id").or_insert(job_id);
            }
            None => value = serde_json::json!({ "job_id": job_id }),
        }
    }
    value
}

/// Render a create-index response for `-o json|yaml` (newline-terminated);
/// `None` for the human `table` output.
pub(crate) fn render_create_response(
    resp_body: &str,
    async_mode: bool,
    output: &str,
) -> Option<String> {
    let value = create_response_value(resp_body, async_mode);
    match output {
        "json" => Some(format!(
            "{}\n",
            serde_json::to_string_pretty(&value).unwrap()
        )),
        "yaml" => Some(serde_yaml::to_string(&value).unwrap()),
        _ => None,
    }
}

/// A search index located by name within an instant database, for `search`'s
/// by-name addressing. Carries the database's real ids (never a `__db_*` label).
pub struct LocatedIndex {
    pub database_id: String,
    pub connection_id: String,
    pub catalog: String,
    pub schema: String,
    pub table: String,
    pub index_type: String,
    pub search_column: String,
    /// Source text column of an embedding-backed vector index — one created
    /// over a text column with an embedding provider, whose vectors the server
    /// generates. `None` for every other index, including a vector index over
    /// a column that already holds vectors.
    pub source_column: Option<String>,
    /// Columns the index generated on the table rather than columns that were
    /// already there — the `{column}_embedding` an auto-embed vector index
    /// materialises. Empty for every other index kind. A search excludes these
    /// from its default projection: they are 1536-wide float lists nobody
    /// asked for.
    pub generated_columns: Vec<String>,
    pub status: String,
    pub metric: Option<String>,
    pub algorithm: Option<String>,
    pub probe_fraction: Option<f64>,
    pub vector_precision: Option<String>,
    /// Clusters an `ivf` index was built with; `None` for other indexes.
    pub nlist: Option<u64>,
}

/// Find a search index by name within an instant database.
///
/// The database is required and addressed by id — an explicit `--database`, or
/// the active one set via `hotdata databases use <id>`. There is no
/// workspace-wide scan and no fallback to the internal `__db_*` connection
/// label: the database's own `default_connection_id` addresses the index API and
/// its `default_catalog` builds search SQL. Errors on no database, no match, or
/// an ambiguous name.
pub fn locate_by_name(
    workspace_id: &str,
    database: Option<&str>,
    name: &str,
) -> Result<LocatedIndex, String> {
    let api = Api::new(Some(workspace_id));
    let db_id = database
        .map(str::to_string)
        .or_else(|| {
            crate::config::load_current_database(&crate::config::active_profile_key(), workspace_id)
        })
        .ok_or_else(|| {
            "no database — pass --database <id> or set one with `hotdata databases use <id>`"
                .to_string()
        })?;
    let db = databases::get_database(&api, &db_id).unwrap_or_else(|e| e.exit());
    let catalog = database_catalog(&db);
    let connection_id = db.default_connection_id;

    let rows = collect_connection_wide(
        &api,
        Some(&DatabaseConnection {
            connection_id: &connection_id,
            catalog: &catalog,
        }),
        None,
        None,
    )
    .unwrap_or_else(|e| e.exit());
    let matches: Vec<&IndexRow> = rows.iter().filter(|r| r.inner.index_name == name).collect();
    match matches.as_slice() {
        [] => Err(format!(
            "No search index named '{name}' in this database — run 'hotdata search list' to see indexes."
        )),
        [one] => {
            let loc = one.table.clone().unwrap_or_default();
            let parts: Vec<&str> = loc.splitn(3, '.').collect();
            let (schema, table) = match parts.as_slice() {
                [_conn, s, t] => (s.to_string(), t.to_string()),
                _ => return Err(format!("Could not resolve the table for index '{name}'.")),
            };
            let search_column = one
                .inner
                .search_column()
                .ok_or_else(|| format!("Index '{name}' has no columns."))?;
            Ok(LocatedIndex {
                database_id: db_id,
                connection_id,
                catalog,
                schema,
                table,
                index_type: one.inner.index_type.clone(),
                search_column,
                source_column: one.inner.source_column.clone(),
                generated_columns: one.inner.generated_columns(),
                status: one.inner.status.clone(),
                metric: one.inner.metric.clone(),
                algorithm: one.inner.algorithm.clone(),
                probe_fraction: one.inner.probe_fraction,
                vector_precision: one.inner.vector_precision.clone(),
                nlist: one.inner.nlist,
            })
        }
        _ => Err(format!(
            "Multiple indexes named '{name}' on this database — this by-name form needs a unique name."
        )),
    }
}

pub fn delete(workspace_id: &str, scope: IndexScope<'_>, index_name: &str) {
    use crate::style::Stylize;

    let api = Api::new(Some(workspace_id));
    let result = match scope {
        IndexScope::Connection {
            connection_id,
            schema,
            table,
        } => block_with_wakeup(
            &api,
            "Deleting index…",
            api.client()
                .indexes()
                .delete_index(connection_id, schema, table, index_name),
        ),
    };

    if let Err(e) = result {
        let body = match e {
            crate::client::sdk::ApiError::Status { body, .. } => body,
            crate::client::sdk::ApiError::Transport(msg) => msg,
        };
        eprintln!("{}", crate::util::api_error(body).red());
        std::process::exit(1);
    }

    println!("{}", format!("Index '{}' deleted.", index_name).green());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_response_async_json_exposes_job_id() {
        let body = r#"{"id":"job_abc","status":"pending","job_type":"create_index"}"#;
        let out = render_create_response(body, true, "json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["job_id"], "job_abc");
        assert_eq!(v["id"], "job_abc");
        assert_eq!(v["status"], "pending");
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn create_response_sync_json_is_the_index_record() {
        let body =
            r#"{"index_name":"t_c_bm25","index_type":"bm25","columns":["c"],"status":"ready"}"#;
        let v: serde_json::Value =
            serde_json::from_str(&render_create_response(body, false, "json").unwrap()).unwrap();
        assert_eq!(v["index_name"], "t_c_bm25");
        assert!(v.get("job_id").is_none());
    }

    #[test]
    fn create_response_yaml_and_table() {
        let body = r#"{"id":"job_abc","status":"pending"}"#;
        let y = render_create_response(body, true, "yaml").unwrap();
        assert!(y.contains("job_id: job_abc"), "{y}");
        assert!(render_create_response(body, true, "table").is_none());
    }

    #[test]
    fn create_response_async_non_object_body_still_has_job_id_key() {
        let v = create_response_value("", true);
        assert!(v.get("job_id").is_some());
        assert!(v["job_id"].is_null());
    }

    #[test]
    fn information_schema_followup_terminates_when_not_has_more() {
        assert!(matches!(
            information_schema_followup(false, Some("c".into())),
            ControlFlow::Break(())
        ));
    }

    #[test]
    fn index_scope_connection_paths() {
        let scope = IndexScope::Connection {
            connection_id: "conn1",
            schema: "public",
            table: "users",
        };
        assert_eq!(
            scope.create_path(),
            "/connections/conn1/tables/public/users/indexes"
        );
        assert_eq!(
            scope.delete_path("idx_email"),
            "/connections/conn1/tables/public/users/indexes/idx_email"
        );
    }

    #[test]
    fn information_schema_followup_breaks_when_more_but_no_cursor() {
        assert!(matches!(
            information_schema_followup(true, None),
            ControlFlow::Break(())
        ));
    }

    #[test]
    fn information_schema_followup_continues_with_cursor() {
        assert!(matches!(
            information_schema_followup(true, Some("next".into())),
            ControlFlow::Continue(ref s) if s == "next"
        ));
    }

    #[test]
    fn sort_info_tables_orders_by_connection_schema_table() {
        let mut tables = vec![
            InfoTable {
                connection: "b".into(),
                schema: "s".into(),
                table: "t2".into(),
            },
            InfoTable {
                connection: "a".into(),
                schema: "s".into(),
                table: "t1".into(),
            },
        ];
        sort_info_tables(&mut tables);
        assert_eq!(tables[0].table, "t1");
        assert_eq!(tables[1].table, "t2");
    }

    #[test]
    fn connection_label_to_id_map_maps_names_only() {
        let connections = vec![
            ConnectionRef {
                id: "conn-id".into(),
                name: "Warehouse".into(),
            },
            ConnectionRef {
                id: "other".into(),
                name: "Lake".into(),
            },
        ];
        let m = connection_label_to_id_map(&connections);
        assert_eq!(m.get("Warehouse").map(String::as_str), Some("conn-id"));
        assert_eq!(m.get("Lake").map(String::as_str), Some("other"));
        assert!(!m.contains_key("conn-id"));
    }

    #[test]
    fn scan_connection_id_prefers_supplied_id_over_label_map() {
        // #161: an instant database's catalog surfaces under an internal
        // `__db_*` label that `connections list` hides, so the name→id map is
        // empty for it. The supplied --connection-id must win regardless.
        let empty = HashMap::new();
        assert_eq!(
            scan_connection_id(Some("conn-real"), "__db_jz50abc", &empty),
            "conn-real"
        );
        // Even when the label *is* in the map, the supplied id takes precedence.
        let mut m = HashMap::new();
        m.insert("__db_jz50abc".to_string(), "conn-mapped".to_string());
        assert_eq!(
            scan_connection_id(Some("conn-real"), "__db_jz50abc", &m),
            "conn-real"
        );
    }

    #[test]
    fn scan_connection_id_maps_label_when_no_supplied_id() {
        let mut m = HashMap::new();
        m.insert("Warehouse".to_string(), "conn-id".to_string());
        assert_eq!(scan_connection_id(None, "Warehouse", &m), "conn-id");
    }

    #[test]
    fn scan_connection_id_falls_back_to_label_when_unmapped() {
        let empty = HashMap::new();
        assert_eq!(scan_connection_id(None, "Warehouse", &empty), "Warehouse");
    }

    #[test]
    fn collect_connection_wide_uses_supplied_id_for_db_scoped_label() {
        // #161 regression: information_schema reports an instant database's
        // catalog under an internal `__db_*` label, but the per-table index
        // call must use the supplied --connection-id. The indexes endpoint is
        // mocked ONLY for the real id (`conn-real`); had the scan used the
        // `__db_*` label (the old behavior), it would miss this mock. No
        // `connections list` mock is needed — a supplied id skips that lookup.
        // Rows are labelled with the database's catalog, never the `__db_*`
        // label, so `search list` names tables the way they are queried.
        let mut server = mockito::Server::new();
        let info = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":100,"tables":[
                {"connection":"__db_abc","schema":"public","table":"vec_mid","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"}
            ],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        let idx = server
            .mock(
                "GET",
                "/v1/connections/conn-real/tables/public/vec_mid/indexes",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{"index_name":"vec_mid_idx","index_type":"vector",
                "columns":["c"],"metric":"cosine","status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"}]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let scope = DatabaseConnection {
            connection_id: "conn-real",
            catalog: "shop",
        };
        let rows = collect_connection_wide(&api, Some(&scope), None, None).unwrap();
        info.assert();
        idx.assert();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].inner.index_name, "vec_mid_idx");
        assert_eq!(rows[0].table.as_deref(), Some("shop.public.vec_mid"));
    }

    #[test]
    fn collect_connection_wide_unscoped_discovers_managed_db_indexes() {
        // #168: unscoped `indexes list` in an instant-database-only workspace (the real
        // production shape — `connections list` is empty because it hides
        // database-scoped connections, and the workspace-wide
        // `information_schema` returns no managed tables). The scan must
        // rediscover the instant database via `databases list` → `databases get`
        // → default_connection_id, then a connection-scoped `information_schema`
        // surfaces its `__db_*` table and the per-table indexes call resolves.
        let mut server = mockito::Server::new();
        // No regular connections.
        let conns = server
            .mock("GET", "/v1/connections")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"connections":[]}"#)
            .create();
        // Workspace-wide enumeration (no connection_id query) → no tables.
        let info_ws = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::Exact(String::new()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"count":0,"limit":100,"tables":[],"has_more":false,"next_cursor":null}"#)
            .create();
        // The instant database is discovered here.
        let dbs = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"dbidabc","name":"airbnb","default_catalog":"airbnb_cat","default_schema":"main"}]}"#,
            )
            .create();
        let db = server
            .mock("GET", "/v1/databases/dbidabc")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"dbidabc","name":"airbnb","default_catalog":"airbnb_cat","default_schema":"main",
                "default_connection_id":"conn-managed","attachments":[]}"#,
            )
            .create();
        // Connection-scoped enumeration surfaces the managed table.
        let info_scoped = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::UrlEncoded(
                "connection_id".into(),
                "conn-managed".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":100,"tables":[
                {"connection":"__db_abc","schema":"public","table":"listings","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"}
            ],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        let idx = server
            .mock(
                "GET",
                "/v1/connections/conn-managed/tables/public/listings/indexes",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{"index_name":"listings_desc_bm25","index_type":"bm25",
                "columns":["description"],"metric":null,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"}]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let rows = collect_connection_wide(&api, None, None, None).unwrap();
        conns.assert();
        info_ws.assert();
        dbs.assert();
        db.assert();
        info_scoped.assert();
        idx.assert();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].inner.index_name, "listings_desc_bm25");
        assert_eq!(rows[0].table.as_deref(), Some("airbnb_cat.public.listings"));
    }

    #[test]
    fn collect_connection_wide_unscoped_unions_regular_and_managed() {
        // The unscoped scan unions regular-connection tables (workspace-wide
        // enumeration, label = connection name mapped to its id) with instant
        // databases (discovered separately, #168). The two sets are disjoint, so
        // both indexes appear exactly once.
        let mut server = mockito::Server::new();
        let conns = server
            .mock("GET", "/v1/connections")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"connections":[{"id":"conn-reg","name":"Warehouse","source_type":"postgres"}]}"#,
            )
            .create();
        // Workspace-wide enumeration returns the regular connection's table.
        let info_ws = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::Exact(String::new()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":100,"tables":[
                {"connection":"Warehouse","schema":"public","table":"events","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"}
            ],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        let reg_idx = server
            .mock(
                "GET",
                "/v1/connections/conn-reg/tables/public/events/indexes",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{"index_name":"events_bm25","index_type":"bm25",
                "columns":["body"],"metric":null,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"}]}"#,
            )
            .create();
        let dbs = server
            .mock("GET", "/v1/databases")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"databases":[{"id":"dbidabc","name":"airbnb","default_catalog":"airbnb_cat","default_schema":"main"}]}"#,
            )
            .create();
        let db = server
            .mock("GET", "/v1/databases/dbidabc")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"dbidabc","name":"airbnb","default_catalog":"airbnb_cat","default_schema":"main",
                "default_connection_id":"conn-managed","attachments":[]}"#,
            )
            .create();
        let info_scoped = server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::UrlEncoded(
                "connection_id".into(),
                "conn-managed".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":100,"tables":[
                {"connection":"__db_abc","schema":"public","table":"listings","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"}
            ],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        let managed_idx = server
            .mock(
                "GET",
                "/v1/connections/conn-managed/tables/public/listings/indexes",
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{"index_name":"listings_desc_bm25","index_type":"bm25",
                "columns":["description"],"metric":null,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"}]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let mut rows = collect_connection_wide(&api, None, None, None).unwrap();
        conns.assert();
        info_ws.assert();
        reg_idx.assert();
        dbs.assert();
        db.assert();
        info_scoped.assert();
        managed_idx.assert();
        rows.sort_by(|a, b| a.inner.index_name.cmp(&b.inner.index_name));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].inner.index_name, "events_bm25");
        assert_eq!(rows[0].table.as_deref(), Some("Warehouse.public.events"));
        assert_eq!(rows[1].inner.index_name, "listings_desc_bm25");
        assert_eq!(rows[1].table.as_deref(), Some("airbnb_cat.public.listings"));
    }

    #[test]
    fn collect_tables_single_page() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/information_schema")
            .match_header("Authorization", "Bearer k")
            .match_header("X-Workspace-Id", "ws1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":2,"limit":100,"tables":[
                {"connection":"c1","schema":"public","table":"z","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"},
                {"connection":"c1","schema":"public","table":"a","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical"}
            ],"has_more":false,"next_cursor":null}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws1"));
        let tables = collect_tables(&api, None, None, None).unwrap();
        mock.assert();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].table, "a");
        assert_eq!(tables[1].table, "z");
    }

    #[test]
    fn list_one_table_scan_returns_empty_on_404() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/v1/connections/.+/tables/.+/.+/indexes$".into()),
            )
            .match_header("Authorization", "Bearer k")
            .with_status(404)
            .create();

        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let rows = list_one_table_scan(&api, "cid", "sch", "tbl").unwrap();
        mock.assert();
        assert!(rows.is_empty());
    }

    #[test]
    fn list_one_table_returns_indexes() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/connections/cid/tables/sch/tbl/indexes")
            .match_header("Authorization", "Bearer k")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{
                "index_name":"ix1",
                "index_type":"btree",
                "columns":["c1"],
                "metric":null,
                "status":"ready",
                "created_at":"2020-01-01T00:00:00Z",
                "updated_at":"2020-01-01T00:00:00Z"
            }]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let rows = list_one_table(&api, "cid", "sch", "tbl").unwrap();
        mock.assert();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].index_name, "ix1");
    }

    #[test]
    fn list_one_table_keeps_non_enum_status_via_untyped_parse() {
        // Regression: the SDK's typed `IndexStatus` only models `ready`/`pending`.
        // The CLI's untyped `get_json` path must still accept any status string so
        // the list display never breaks on a backend status the SDK can't model.
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/connections/cid/tables/sch/tbl/indexes")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{
                "index_name":"ix1",
                "index_type":"bm25",
                "columns":["c1"],
                "metric":null,
                "status":"building",
                "created_at":"2020-01-01T00:00:00Z",
                "updated_at":"2020-01-01T00:00:00Z"
            }]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let rows = list_one_table(&api, "cid", "sch", "tbl").unwrap();
        mock.assert();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "building");
    }

    #[test]
    fn list_one_table_scan_returns_indexes_on_200() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/connections/x/tables/s/t/indexes")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"indexes":[]}"#)
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let rows = list_one_table_scan(&api, "x", "s", "t").unwrap();
        mock.assert();
        assert!(rows.is_empty());
    }

    fn vector_body(vector: &VectorIndexOptions<'_>) -> serde_json::Value {
        create_body(
            "docs_embedding_vector",
            &["embedding"],
            "vector",
            Some("cosine"),
            false,
            None,
            None,
            None,
            None,
            vector,
        )
    }

    #[test]
    fn create_body_without_vector_options_sends_no_algorithm_fields() {
        // Leaving the options unset must send exactly the request the CLI sent
        // before they existed, so the server applies its default (hnsw).
        let body = vector_body(&VectorIndexOptions::default());
        assert_eq!(
            body,
            serde_json::json!({
                "index_name": "docs_embedding_vector",
                "columns": ["embedding"],
                "index_type": "vector",
                "async": false,
                "metric": "cosine",
            })
        );
    }

    #[test]
    fn create_body_carries_ivf_algorithm_and_options() {
        let body = vector_body(&VectorIndexOptions {
            algorithm: Some("ivf"),
            nlist: Some(1024),
            probe_fraction: Some(0.05),
            vector_precision: Some("int8"),
        });
        assert_eq!(body["algorithm"], "ivf");
        assert_eq!(body["nlist"], 1024);
        assert_eq!(body["probe_fraction"], 0.05);
        assert_eq!(body["vector_precision"], "int8");
        assert_eq!(body["metric"], "cosine");
    }

    #[test]
    fn create_body_sends_only_the_options_that_are_set() {
        // `--algorithm ivf` alone leaves nlist, probe_fraction and precision to
        // the server's defaults: they are omitted, never sent as null.
        let body = vector_body(&VectorIndexOptions {
            algorithm: Some("ivf"),
            ..Default::default()
        });
        let obj = body.as_object().unwrap();
        assert_eq!(obj["algorithm"], "ivf");
        for key in ["nlist", "probe_fraction", "vector_precision"] {
            assert!(!obj.contains_key(key), "{key} should be omitted: {body}");
        }
    }

    #[test]
    fn create_posts_ivf_request_body() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/v1/connections/cid/tables/public/docs/indexes")
            .match_header("Authorization", "Bearer k")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "index_name": "docs_embedding_vector",
                "columns": ["embedding"],
                "index_type": "vector",
                "async": false,
                "metric": "cosine",
                "algorithm": "ivf",
                "nlist": 256,
                "probe_fraction": 0.1,
                "vector_precision": "float32",
            })))
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body("{}")
            .create();

        let scope = IndexScope::Connection {
            connection_id: "cid",
            schema: "public",
            table: "docs",
        };
        let body = vector_body(&VectorIndexOptions {
            algorithm: Some("ivf"),
            nlist: Some(256),
            probe_fraction: Some(0.1),
            vector_precision: Some("float32"),
        });
        let api = Api::test_new(&server.url(), "k", Some("ws"));
        let (status, _) = api.post_raw(&scope.create_path(), &body).unwrap();
        mock.assert();
        assert!(status.is_success());
    }

    #[test]
    fn list_one_table_carries_vector_index_settings() {
        // `search list -o json` and `search show` report how a vector index was
        // built; a field the API leaves out stays out of the JSON too.
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/v1/connections/cid/tables/sch/tbl/indexes")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{
                "index_name":"docs_ivf","index_type":"vector","columns":["embedding"],
                "metric":"cosine","algorithm":"ivf","probe_fraction":0.05,
                "vector_precision":"int8","nlist":256,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"
            },{
                "index_name":"docs_body","index_type":"bm25","columns":["body"],
                "metric":null,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"
            }]}"#,
            )
            .create();

        let api = Api::test_new(&server.url(), "k", None);
        let rows = list_one_table(&api, "cid", "sch", "tbl").unwrap();
        mock.assert();
        assert_eq!(rows[0].algorithm.as_deref(), Some("ivf"));
        assert_eq!(rows[0].probe_fraction, Some(0.05));
        assert_eq!(rows[0].vector_precision.as_deref(), Some("int8"));

        let ivf = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(ivf["algorithm"], "ivf");
        assert_eq!(ivf["probe_fraction"], 0.05);
        assert_eq!(ivf["vector_precision"], "int8");
        assert_eq!(ivf["nlist"], 256);

        let bm25 = serde_json::to_value(&rows[1]).unwrap();
        let bm25 = bm25.as_object().unwrap();
        for key in ["algorithm", "probe_fraction", "vector_precision", "nlist"] {
            assert!(!bm25.contains_key(key), "{key} should be omitted: {bm25:?}");
        }
    }

    fn index_row(algorithm: Option<&str>, nlist: Option<u64>, table: Option<&str>) -> IndexRow {
        IndexRow {
            inner: Index {
                index_name: "docs_vec".into(),
                index_type: "vector".into(),
                columns: vec!["embedding".into()],
                metric: Some("l2".into()),
                source_column: None,
                algorithm: algorithm.map(str::to_string),
                probe_fraction: None,
                vector_precision: None,
                nlist,
                status: "ready".into(),
                created_at: "2020-01-01T00:00:00Z".into(),
                updated_at: "2020-01-01T00:00:00Z".into(),
            },
            table: table.map(str::to_string),
        }
    }

    #[test]
    fn list_row_shows_nlist_under_its_header() {
        for multi_table in [false, true] {
            let headers = list_headers(multi_table);
            let nlist_at = headers.iter().position(|h| *h == "NLIST").unwrap();

            let ivf = list_row(
                &index_row(Some("ivf"), Some(256), Some("shop.public.docs")),
                multi_table,
            );
            assert_eq!(ivf.len(), headers.len());
            assert_eq!(ivf[nlist_at], "256");

            let hnsw = list_row(
                &index_row(Some("hnsw"), None, Some("shop.public.docs")),
                multi_table,
            );
            assert_eq!(hnsw[nlist_at], "");
        }
        assert_eq!(list_headers(true)[0], "TABLE");
        assert_eq!(
            list_row(&index_row(None, None, Some("shop.public.docs")), true)[0],
            "shop.public.docs"
        );
        assert_eq!(list_headers(false)[0], "NAME");
    }

    #[test]
    fn list_row_names_the_source_column_of_an_embedding_backed_index() {
        let headers = list_headers(false);
        let columns_at = headers.iter().position(|h| *h == "COLUMNS").unwrap();

        let mut embedded = index_row(Some("ivf"), Some(256), None);
        embedded.inner.columns = vec!["body_embedding".into()];
        embedded.inner.source_column = Some("body".into());
        assert_eq!(
            list_row(&embedded, false)[columns_at],
            "body_embedding (from body)"
        );

        // A vector index over a column that already holds vectors names only it.
        let direct = index_row(Some("ivf"), Some(256), None);
        assert_eq!(list_row(&direct, false)[columns_at], "embedding");
    }

    #[test]
    fn active_builds_note_counts_running_builds() {
        assert_eq!(active_builds_note(0), None);
        let one = active_builds_note(1).unwrap();
        assert!(one.starts_with("1 index build is still running"), "{one}");
        assert!(
            one.contains("hotdata jobs list --job-type create_index"),
            "{one}"
        );
        let two = active_builds_note(2).unwrap();
        assert!(two.starts_with("2 index builds are still running"), "{two}");
    }

    #[test]
    fn database_catalog_prefers_default_catalog_then_name() {
        assert_eq!(catalog_label(Some("shop"), Some("Shop DB")), "shop");
        assert_eq!(catalog_label(None, Some("shopdb")), "shopdb");
        assert_eq!(catalog_label(None, None), "default");
    }
}
