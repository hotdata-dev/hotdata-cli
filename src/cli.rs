use crate::commands::auth::AuthCommands;
use crate::commands::databases::DatabasesCommands;
use crate::commands::host::HostCommands;
use crate::commands::ingest::IngestCommands;
use crate::commands::jobs::JobsCommands;
use crate::commands::query::QueryCommands;
use crate::commands::rollups::RollupsCommands;
use crate::commands::search::SearchCommands;
use crate::commands::skill::SkillCommands;
use crate::commands::streams::StreamsCommands;
use crate::commands::support::SupportCommands;
use crate::commands::workspace::WorkspaceCommands;
use clap::Subcommand;

// Variant sizes differ, but a clap command tree is parsed once per invocation
// and boxing subcommand variants would complicate the derive and match arms.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum Commands {
    /// Authenticate or manage auth settings
    Auth {
        #[command(subcommand)]
        command: Option<AuthCommands>,
    },

    /// Manage workspaces
    Workspaces {
        #[command(subcommand)]
        command: WorkspaceCommands,
    },

    /// Instant databases, plus the tables, queries, results, and context inside them
    Databases {
        /// Database id or name (omit to use a subcommand)
        name_or_id: Option<String>,

        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,

        #[command(subcommand)]
        command: Option<DatabasesCommands>,
    },

    /// Execute a SQL query, or check a running query (shortcut for `databases query`)
    Query {
        /// SQL query string (omit when using a subcommand)
        sql: Option<String>,

        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w')]
        workspace_id: Option<String>,

        /// Run against a specific instant database, for this command only (defaults to the current database; switch with `databases use`)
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
        command: Option<QueryCommands>,
    },

    /// Manage background jobs
    Jobs {
        /// Job ID (omit to use a subcommand)
        id: Option<String>,

        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        /// Output format (used with job ID)
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,

        #[command(subcommand)]
        command: Option<JobsCommands>,
    },

    /// Saved load definitions and the external sources they read
    ///
    /// Add the source first (`hotdata ingest sources add`). Selector and
    /// destination are fixed at creation; `pause` stops the current run AND
    /// future ones; `resume` never runs anything immediately. There is no
    /// `run`/`run-now` verb — use `ingest schedule <id> --next now`.
    Ingest {
        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"], global = true)]
        output: String,

        #[command(subcommand)]
        command: IngestCommands,
    },

    /// Full-text and vector search — `search "text" --index <name>`, plus index management
    #[command(args_conflicts_with_subcommands = true)]
    Search {
        /// Text to search for (use with --index; omit when using a subcommand)
        query: Option<String>,

        /// Search index to query, by name (from `hotdata search list`)
        #[arg(long, visible_alias = "in")]
        index: Option<String>,

        /// Database the index lives in (id, catalog, or name; defaults to the current database)
        #[arg(long, short = 'd')]
        database: Option<String>,

        /// Columns to display (comma-separated). Defaults to the table's own
        /// columns; a vector index's generated embedding column is left out.
        /// Pass `--select '*'` to include it.
        #[arg(long)]
        select: Option<String>,

        /// Maximum number of results
        #[arg(long, default_value = "10")]
        limit: u32,

        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "csv"])]
        output: String,

        #[command(subcommand)]
        command: Option<SearchCommands>,
    },

    /// Rollups — keep a table pre-aggregated by time so aggregate queries over long ranges stay fast
    ///
    /// A rollup holds one row per time bucket and combination of dimension
    /// values, with the aggregates you choose. You keep querying the table:
    /// an aggregate query the rollup can answer reads it instead, with the
    /// same answer (percentiles are approximate), and `hotdata query` reports
    /// `rollup: used`.
    ///
    /// Creating a rollup restricts writes to its table; see `rollups create
    /// --help`. Guide: https://www.hotdata.dev/docs/rollups
    Rollups {
        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        #[command(subcommand)]
        command: RollupsCommands,
    },

    /// Streams — post JSON rows to a table without declaring its columns
    ///
    /// A stream is a table whose first rows set its columns: each key becomes
    /// a column typed from its values. Create one, then append rows from a
    /// file or a pipe. There is no `list`: keep the id `create` prints.
    Streams {
        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        #[command(subcommand)]
        command: StreamsCommands,
    },

    /// Account, configuration, and CLI maintenance
    Manage {
        #[command(subcommand)]
        command: ManageCommands,
    },

    /// Get help — file a support ticket with the HotData team
    Support {
        #[command(subcommand)]
        command: SupportCommands,
    },
}

/// Subcommands for `hotdata manage` — account and CLI utilities.
#[derive(Subcommand)]
pub enum ManageCommands {
    /// Show workspace usage: queries, bytes scanned, and stored bytes
    Usage {
        /// Only count usage since this RFC 3339 timestamp (e.g. 2026-06-01T00:00:00Z); defaults to the current billing window
        #[arg(long)]
        since: Option<String>,

        /// Workspace ID for this command only (defaults to the current workspace; switch with `workspaces use`)
        #[arg(long, short = 'w', global = true)]
        workspace_id: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Configure and switch between Hotdata hosts (hosted, staging, local, self-hosted)
    ///
    /// With no subcommand, opens a picker of saved hosts. Each host keeps its
    /// own login session and workspaces. HOTDATA_API_URL / HOTDATA_APP_URL,
    /// when set, take precedence over the saved host.
    Host {
        #[command(subcommand)]
        command: Option<HostCommands>,
    },

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: ShellChoice,
    },

    /// Upgrade the hotdata CLI to the latest release
    Upgrade,

    /// Manage the hotdata agent skill
    Skills {
        #[command(subcommand)]
        command: SkillCommands,
    },
}

#[derive(Clone, clap::ValueEnum)]
pub enum ShellChoice {
    Bash,
    Zsh,
    Fish,
}

impl From<ShellChoice> for clap_complete::Shell {
    fn from(s: ShellChoice) -> Self {
        match s {
            ShellChoice::Bash => clap_complete::Shell::Bash,
            ShellChoice::Zsh => clap_complete::Shell::Zsh,
            ShellChoice::Fish => clap_complete::Shell::Fish,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Commands;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        cmd: Commands,
    }

    fn parses(args: &[&str]) -> bool {
        Wrapper::try_parse_from(std::iter::once("t").chain(args.iter().copied())).is_ok()
    }

    #[test]
    fn query_accepts_each_server_dialect() {
        for dialect in ["hotsql", "duckdb", "postgres", "snowflake", "clickhouse"] {
            assert!(
                parses(&["query", "SELECT 1", "--dialect", dialect]),
                "query --dialect {dialect}"
            );
            assert!(
                parses(&["databases", "query", "SELECT 1", "--dialect", dialect]),
                "databases query --dialect {dialect}"
            );
        }
        assert!(!parses(&["query", "SELECT 1", "--dialect", "mysql"]));
    }

    #[test]
    fn rollups_create_takes_its_table_and_repeated_measures() {
        assert!(parses(&[
            "rollups",
            "create",
            "public.requests",
            "--time-column",
            "ts",
            "--bucket",
            "1h",
            "--by",
            "region,status",
            "--measure",
            "count",
            "--measure",
            "numeric:bytes",
            "--window",
            "6h",
            "--async",
        ]));
        // No measure, a kind that does not exist, and a zero-length bucket are
        // all refused before any request is made.
        let base = ["rollups", "create", "public.t", "--time-column", "ts"];
        assert!(!parses(&[&base[..], &["--bucket", "1h"]].concat()));
        assert!(!parses(
            &[&base[..], &["--bucket", "1h", "--measure", "avg:x"]].concat()
        ));
        assert!(!parses(
            &[&base[..], &["--bucket", "0", "--measure", "count"]].concat()
        ));
    }

    #[test]
    fn rollups_verbs_parse() {
        assert!(parses(&["rollups", "list", "--table", "public.requests"]));
        assert!(parses(&["rollups", "show", "rlup1", "-o", "json"]));
        assert!(parses(&["rollups", "rebuild", "rlup1", "--async"]));
        assert!(parses(&["rollups", "window", "public.requests", "6h"]));
        assert!(parses(&["rollups", "remove", "rlup1", "-d", "demo"]));
        assert!(!parses(&["rollups", "window", "public.requests"]));
    }

    #[test]
    fn streams_verbs_parse() {
        assert!(parses(&[
            "streams",
            "create",
            "--table",
            "traces",
            "--schema",
            "otel",
            "-d",
            "demo",
            "--time-column",
            "Timestamp",
            "--time-unit",
            "ns",
            "--column",
            "Body:string:large_text:indexed",
            "--column",
            "Duration:int64",
            "--retention-days",
            "30",
            "-o",
            "json",
        ]));
        assert!(parses(&["streams", "create", "--table", "logs"]));
        assert!(parses(&["streams", "show", "strm1", "-o", "yaml"]));
        assert!(parses(&["streams", "append", "strm1"]));
        assert!(parses(&[
            "streams",
            "append",
            "strm1",
            "--file",
            "rows.jsonl"
        ]));
        assert!(parses(&["streams", "remove", "strm1"]));
        assert!(parses(&[
            "streams", "update", "strm1", "--index", "Body", "--index", "Output"
        ]));
        assert!(!parses(&["streams", "update", "strm1"]));
        // A time column needs its unit and the other way round; units and
        // column hints are checked before any request.
        assert!(!parses(&[
            "streams",
            "create",
            "--table",
            "t",
            "--time-column",
            "ts"
        ]));
        assert!(!parses(&[
            "streams",
            "create",
            "--table",
            "t",
            "--time-unit",
            "ms"
        ]));
        assert!(!parses(&[
            "streams",
            "create",
            "--table",
            "t",
            "--time-column",
            "ts",
            "--time-unit",
            "days"
        ]));
        assert!(!parses(&[
            "streams", "create", "--table", "t", "--column", "x:text"
        ]));
        assert!(!parses(&[
            "streams",
            "create",
            "--table",
            "t",
            "--retention-days",
            "0"
        ]));
        assert!(!parses(&["streams", "create"]));
        assert!(!parses(&["streams", "list"]));
    }

    #[test]
    fn manage_host_verbs_parse() {
        assert!(parses(&["manage", "host"]));
        assert!(parses(&["manage", "host", "use"]));
        assert!(parses(&["manage", "host", "use", "localhost:8000"]));
        assert!(parses(&["manage", "host", "list", "-o", "json"]));
        assert!(parses(&[
            "manage",
            "host",
            "add",
            "http://localhost:8000",
            "--app-url",
            "http://localhost:3000",
            "--name",
            "local",
        ]));
        assert!(parses(&["manage", "host", "remove", "local"]));
        assert!(!parses(&["manage", "host", "add"]));
        assert!(!parses(&["manage", "host", "remove"]));
    }
}
