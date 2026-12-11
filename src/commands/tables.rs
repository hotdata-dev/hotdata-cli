use crate::client::sdk::{Api, block_with_wakeup};
use hotdata::models::TableInfo;
use serde::Serialize;

#[derive(Serialize)]
struct Column {
    name: String,
    data_type: String,
    nullable: bool,
}

fn full_name(t: &TableInfo) -> String {
    format!("{}.{}.{}", t.connection, t.schema, t.table)
}

#[derive(Serialize)]
struct TableRow {
    table: String,
    synced: bool,
    last_sync: Option<String>,
}

#[derive(Serialize)]
struct TableWithColumns {
    table: String,
    layout: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    columns: Vec<Column>,
}

pub fn list(
    workspace_id: &str,
    schema: Option<&str>,
    table_filter: Option<&str>,
    limit: Option<u32>,
    cursor: Option<&str>,
    format: &str,
) {
    let api = Api::new(Some(workspace_id));

    let body = block_with_wakeup(
        &api,
        "Loading tables…",
        api.client().information_schema().get(
            None,
            schema,
            table_filter,
            None,
            limit.map(|l| l as i32),
            cursor,
        ),
    )
    .unwrap_or_else(|e| e.exit());

    let has_more = body.has_more;
    let next_cursor = body.next_cursor.flatten();

    let mut out: Vec<TableRow> = body
        .tables
        .iter()
        .map(|t| TableRow {
            table: full_name(t),
            synced: t.synced,
            last_sync: t.last_sync.clone().flatten(),
        })
        .collect();
    out.sort_by(|a, b| a.table.cmp(&b.table));
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&out).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&out).unwrap()),
        "table" => {
            if out.is_empty() {
                use crossterm::style::Stylize;
                eprintln!("{}", "No tables found.".dark_grey());
            } else {
                let rows: Vec<Vec<String>> = out
                    .iter()
                    .map(|r| {
                        vec![
                            r.table.clone(),
                            r.synced.to_string(),
                            r.last_sync
                                .as_deref()
                                .map(crate::util::format_date)
                                .unwrap_or_else(|| "-".to_string()),
                        ]
                    })
                    .collect();
                crate::output::table::print(&["TABLE", "SYNCED", "LAST_SYNC"], &rows);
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

pub fn show(workspace_id: &str, database: Option<&str>, table_ref: &str, format: &str) {
    let api = Api::new(Some(workspace_id));

    // Accept "table" (public schema) or "schema.table" in --database or the
    // current database, or "catalog.schema.table".
    let mut parts: Vec<&str> = table_ref.splitn(3, '.').collect();
    if parts.len() == 1 {
        parts.insert(0, "public");
    }
    let (connection_id, display_catalog, schema, table_name) = match parts.as_slice() {
        [schema, table] if !schema.is_empty() && !table.is_empty() => {
            // Two-part: resolve the database's connection.
            let db_id = database
                .map(|d| crate::commands::databases::resolve_database_flag(&api, d))
                .or_else(|| api.database_id().map(str::to_string))
                .unwrap_or_else(|| {
                    use crossterm::style::Stylize;
                    eprintln!(
                        "{}",
                        "error: use catalog.schema.table, pass --database <id>, or set a \
                         current database with `hotdata databases use <id>`."
                            .red()
                    );
                    std::process::exit(1);
                });
            let db =
                crate::commands::databases::get_database(&api, &db_id).unwrap_or_else(|e| e.exit());
            let catalog = db
                .default_catalog
                .unwrap_or_else(|| db.name.unwrap_or_else(|| "default".to_string()));
            (
                db.default_connection_id,
                catalog,
                schema.to_string(),
                table.to_string(),
            )
        }
        [catalog, schema, table] => {
            // Three-part: resolve the catalog/name as a database or connection.
            let conn_id = crate::commands::connections::resolve_connection_id(&api, catalog);
            (
                conn_id,
                catalog.to_string(),
                schema.to_string(),
                table.to_string(),
            )
        }
        _ => {
            use crossterm::style::Stylize;
            eprintln!(
                "{}",
                "error: name the table as table, schema.table, or catalog.schema.table".red()
            );
            std::process::exit(1);
        }
    };

    let body = block_with_wakeup(
        &api,
        "Loading table…",
        api.client().information_schema().get(
            Some(&connection_id),
            Some(&schema),
            Some(&table_name),
            Some(true),
            None,
            None,
        ),
    )
    .unwrap_or_else(|e| e.exit());

    let t = body
        .tables
        .into_iter()
        .find(|t| t.table == table_name)
        .unwrap_or_else(|| {
            use crossterm::style::Stylize;
            eprintln!("{}", format!("Table '{table_ref}' not found.").red());
            std::process::exit(1);
        });

    let out = TableWithColumns {
        table: format!("{display_catalog}.{}.{}", t.schema, t.table),
        layout: t.layout.to_string(),
        columns: t
            .columns
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .map(|c| Column {
                name: c.name,
                data_type: c.data_type,
                nullable: c.nullable,
            })
            .collect(),
    };

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&out).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&out).unwrap()),
        "table" => {
            if out.columns.is_empty() {
                use crossterm::style::Stylize;
                eprintln!("{}", "No columns found.".dark_grey());
            } else {
                let rows: Vec<Vec<String>> = out
                    .columns
                    .iter()
                    .map(|c| {
                        vec![
                            out.table.clone(),
                            c.name.clone(),
                            c.data_type.clone(),
                            c.nullable.to_string(),
                        ]
                    })
                    .collect();
                crate::output::table::print(&["TABLE", "COLUMN", "DATA_TYPE", "NULLABLE"], &rows);
                use crossterm::style::Stylize;
                eprintln!("{}", format!("layout: {}", out.layout).dark_grey());
            }
        }
        _ => unreachable!(),
    }
}
