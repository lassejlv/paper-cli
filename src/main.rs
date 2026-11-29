mod auth;
mod batch;
mod context;
mod errors;
mod html;
mod mcp;
mod output;
mod state;
mod upgrade;

use std::{
    env, fs,
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use batch::run_batch;
use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use context::{
    ScreenshotTarget, ToolCatalog, apply_file_id, apply_page_id, apply_resolved_node,
    capture_screenshot, ensure_file_id, file_id_from_url, inspect, is_workspace_tool,
    missing_required_arguments, read_context, resolve_node_with_file, resolve_tree_root_with_file,
    stick_open_file, with_file_open_hint,
};
use html::{base_dir_for_html_source, emit_preflight, prepare_html, working_dir};
use mcp::McpClient;
use output::{
    PreparedOutput, extract_tree_text, file_names_text, paper_meta_file_id, prepare_tool_output,
    print_name_ids, select_pointer, unwrap_tool_result,
};
use serde_json::{Map, Value, json};
use state::FileSource;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:29979/mcp";
const DEFAULT_SETTLE_MS: u64 = 200;

/// Use every tool exposed by Paper Desktop or Paper Remote MCP from a terminal or coding agent.
#[derive(Debug, Parser)]
#[command(name = "paper", version, about)]
struct Cli {
    /// Paper Streamable HTTP MCP endpoint (defaults to local Paper Desktop, or the remembered endpoint after `paper login`).
    #[arg(long, global = true, env = "PAPER_MCP_URL")]
    url: Option<String>,

    /// Connect to Paper's hosted Remote MCP server (https://mcp.paper.design).
    #[arg(long, global = true, conflicts_with = "local")]
    remote: bool,

    /// Connect to local Paper Desktop (http://127.0.0.1:29979/mcp), overriding remembered remote mode.
    #[arg(long, global = true, conflicts_with = "remote")]
    local: bool,

    /// Per-request timeout in seconds.
    #[arg(long, global = true, default_value_t = 120)]
    timeout: u64,

    /// Print JSON on one line instead of formatting it.
    #[arg(long, global = true)]
    compact: bool,

    /// Paper file ID when more than one file is open.
    #[arg(long, global = true)]
    file_id: Option<String>,

    /// Paper page ID for page-scoped commands and tools.
    #[arg(long, global = true)]
    page_id: Option<String>,

    /// Print the raw MCP envelope instead of unwrapping it.
    #[arg(long, global = true)]
    raw: bool,

    /// Print a JSON pointer subtree of the unwrapped result.
    #[arg(long, global = true, value_name = "JSON_POINTER")]
    select: Option<String>,

    /// Print a name → id map from node arrays.
    #[arg(long, global = true, value_name = "MODE", value_parser = ["ids"])]
    print: Option<String>,

    /// Shorthand for `--print ids`.
    #[arg(long, global = true)]
    quiet: bool,

    /// Print the arguments that would be sent and do not call the tool.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Milliseconds to wait before a screenshot or after a mutation. 0 disables.
    #[arg(long, global = true, default_value_t = DEFAULT_SETTLE_MS)]
    settle: u64,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn print_ids(&self) -> bool {
        self.quiet || self.print.as_deref() == Some("ids")
    }

    fn endpoint(&self) -> String {
        if self.local {
            return DEFAULT_ENDPOINT.to_owned();
        }
        if self.remote {
            return auth::REMOTE_ENDPOINT.to_owned();
        }
        if let Some(url) = self.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            return url.to_owned();
        }
        if let Ok(Some(saved)) = state::read_active_endpoint() {
            return saved;
        }
        if auth::read_stored_auth(auth::REMOTE_ENDPOINT)
            .ok()
            .flatten()
            .is_some()
        {
            return auth::REMOTE_ENDPOINT.to_owned();
        }
        DEFAULT_ENDPOINT.to_owned()
    }

    fn auth_endpoint(&self) -> String {
        if self.remote {
            return auth::REMOTE_ENDPOINT.to_owned();
        }
        if let Some(url) = self.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            return url.to_owned();
        }
        auth::REMOTE_ENDPOINT.to_owned()
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ArtboardSize {
    Desktop,
    Tablet,
    Mobile,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Sign in to Paper's hosted Remote MCP server (https://mcp.paper.design) via OAuth.
    Login {
        /// Print the sign-in URL without opening a browser automatically.
        #[arg(long)]
        no_browser: bool,

        /// Print the current sign-in status without starting a new login.
        #[arg(long)]
        status: bool,
    },

    /// Sign out and remove stored credentials for Paper's Remote MCP server.
    Logout,

    /// Update this CLI and the globally installed use-paper-cli skill.
    Upgrade,

    /// Remember a Paper file ID and/or endpoint (--remote or --local) for later `paper` processes.
    #[command(group(
        ArgGroup::new("use_target")
            .multiple(false)
            .args(["file_id", "clear"])
    ))]
    Use {
        /// Paper file ID to remember.
        file_id: Option<String>,

        /// Forget the remembered file ID.
        #[arg(long)]
        clear: bool,
    },

    /// Connect and print Paper's server information and capabilities.
    Status {
        /// Print only connection and protocol details.
        #[arg(long)]
        short: bool,
    },

    /// Print file, page, artboards, and selection, including IDs.
    Inspect,

    /// List every tool currently exposed by Paper.
    Tools {
        /// Print only tool names, one per line.
        #[arg(long, conflicts_with = "schemas")]
        names: bool,

        /// Print a compact catalog for planning: name, required, hints, fileId.
        #[arg(long, conflicts_with = "names")]
        schemas: bool,
    },

    /// Print the live JSON schema for one Paper tool.
    Schema {
        /// Tool name, as shown by `paper tools`.
        name: String,
    },

    /// Call any Paper tool.
    Call {
        /// Tool name, as shown by `paper tools`.
        name: String,

        /// JSON object, @path to a JSON file, or - to read JSON from stdin.
        #[arg(value_name = "ARGUMENTS")]
        arguments: Option<String>,

        /// Print only text content returned by the tool.
        #[arg(long, conflicts_with = "output")]
        text: bool,

        /// Decode exactly one returned image to this file.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,

        /// Overwrite an existing output file.
        #[arg(long, requires = "output")]
        force: bool,

        /// Resolve this exact artboard or layer name into nodeId/targetNodeId.
        #[arg(long, value_name = "NAME")]
        resolve_node: Option<String>,
    },

    /// Call several Paper tools in one MCP session.
    Batch {
        /// JSON array, @path to a JSON file, or - to read JSON from stdin.
        #[arg(value_name = "STEPS")]
        steps: Option<String>,
    },

    /// Write HTML into a named artboard or layer.
    Html {
        /// HTML file path, or - to read HTML from stdin.
        source: String,

        /// Exact artboard or unique layer name, or a raw node ID.
        #[arg(long)]
        into: String,

        /// write_html mode.
        #[arg(long, default_value = "insert-children")]
        mode: String,
    },

    /// Print a tree summary for an artboard, selection, or named node.
    Tree {
        /// Exact artboard or unique layer name, or a raw node ID.
        target: Option<String>,

        /// Maximum depth forwarded to get_tree_summary when the schema accepts it.
        #[arg(long)]
        depth: Option<u32>,
    },

    /// Create a new Paper file.
    New {
        /// File name.
        name: String,

        /// Open the file, remember it, and print inspect.
        #[arg(long)]
        open: bool,

        /// Folder ID to create the file inside.
        #[arg(long)]
        parent_id: Option<String>,

        /// Existing file ID to clone from.
        #[arg(long)]
        clone_file_id: Option<String>,
    },

    /// Create an artboard on the active page.
    Artboard {
        /// Artboard name.
        name: String,

        /// Preset size.
        #[arg(long, value_enum, default_value_t = ArtboardSize::Desktop)]
        size: ArtboardSize,

        /// Override preset width.
        #[arg(long)]
        width: Option<u32>,

        /// Override preset height.
        #[arg(long)]
        height: Option<u32>,
    },

    /// Print CLI, connection, file, and skill diagnostics.
    Doctor,

    /// Capture a Paper node directly to an image file.
    #[command(group(
        ArgGroup::new("screenshot_target")
            .required(true)
            .multiple(false)
            .args(["node_id", "selected", "active_artboard", "artboard"])
    ))]
    Screenshot {
        /// ID of the node to capture.
        node_id: Option<String>,

        /// Capture the single currently selected node.
        #[arg(long)]
        selected: bool,

        /// Capture the selected node's artboard, or the page's only artboard.
        #[arg(long)]
        active_artboard: bool,

        /// Capture an artboard whose full name matches exactly.
        #[arg(long, value_name = "EXACT_NAME")]
        artboard: Option<String>,

        /// Destination image path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,

        /// Paper render scale, commonly 1 or 2.
        #[arg(long)]
        scale: Option<f64>,

        /// Overwrite an existing output file.
        #[arg(long)]
        force: bool,
    },

    /// Print the current Paper file, page, artboards, and selection.
    Context {
        /// Omit raw MCP results and raw node IDs.
        #[arg(long)]
        short: bool,
    },

    /// List open and recently accessed Paper files and folders.
    Files {
        /// Maximum number of files and folders to return.
        #[arg(
            long,
            default_value_t = 50,
            value_parser = clap::value_parser!(u16).range(1..=200)
        )]
        limit: u16,

        /// Print only file names, one per line.
        #[arg(long)]
        names: bool,

        /// Folder ID to list resources inside.
        #[arg(long)]
        parent_id: Option<String>,

        /// Include archived files and folders.
        #[arg(long)]
        include_archived: bool,
    },

    /// Open a Paper file by ID or URL.
    Open {
        /// Paper file ID, route, or URL.
        file_id_or_url: String,
    },

    /// Send any MCP JSON-RPC request after initialization.
    Request {
        /// MCP method, such as prompts/list or resources/list.
        method: String,

        /// JSON value, @path to a JSON file, or - to read JSON from stdin.
        #[arg(value_name = "PARAMS")]
        params: Option<String>,
    },

    /// Send an MCP JSON-RPC notification after initialization.
    Notify {
        /// MCP notification method.
        method: String,

        /// JSON value, @path to a JSON file, or - to read JSON from stdin.
        #[arg(value_name = "PARAMS")]
        params: Option<String>,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            errors::print_stderr(&error);
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let timeout = Duration::from_secs(cli.timeout);
    if let Command::Login { no_browser, status } = &cli.command {
        let endpoint = cli.auth_endpoint();
        let output = if *status {
            auth::auth_status(&endpoint)
        } else {
            auth::login(&endpoint, *no_browser, timeout)?
        };
        print_json(&output, cli.compact)?;
        return Ok(());
    }
    if matches!(&cli.command, Command::Logout) {
        let endpoint = cli.auth_endpoint();
        print_json(&auth::logout(&endpoint, timeout)?, cli.compact)?;
        return Ok(());
    }
    if matches!(&cli.command, Command::Upgrade) {
        print_json(&upgrade::run()?, cli.compact)?;
        return Ok(());
    }
    if let Command::Use { file_id, clear } = &cli.command {
        return run_use(&cli, file_id.as_deref(), *clear);
    }

    let endpoint = cli.endpoint();
    let short_status = matches!(&cli.command, Command::Status { short: true });
    let doctor = matches!(&cli.command, Command::Doctor);
    let connection = connect_mcp(&endpoint, timeout);
    let (mut client, initialize_result) = match connection {
        Ok(connection) => connection,
        Err(error) if short_status || doctor => {
            if doctor {
                print_json(
                    &doctor_output(&cli, &endpoint, None, None, None),
                    cli.compact,
                )?;
            } else {
                print_json(&status_output(&endpoint, None, true), cli.compact)?;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };

    let resolved = state::resolve_file_id(cli.file_id.as_deref());
    let file_id = resolved.id.clone();
    let file_id = file_id.as_deref();
    let page_id = cli.page_id.as_deref();

    let output = match &cli.command {
        Command::Login { .. } | Command::Logout | Command::Upgrade | Command::Use { .. } => {
            unreachable!("login, logout, upgrade, and use are handled before connecting to Paper")
        }
        Command::Status { short } => {
            Some(status_output(&endpoint, Some(&initialize_result), *short))
        }
        Command::Inspect => Some(merge_objects(
            status_output(&endpoint, Some(&initialize_result), true),
            inspect(&mut client, file_id, page_id, resolved.source)?,
        )),
        Command::Doctor => Some(doctor_report(
            &cli,
            &endpoint,
            &mut client,
            &initialize_result,
            file_id,
            page_id,
            resolved.source,
        )?),
        Command::Tools { names, schemas } => {
            if *schemas {
                let catalog = ToolCatalog::load(&mut client)?;
                Some(json!(catalog.schemas()))
            } else {
                let tools = client.list_tools()?;
                if *names {
                    for tool in tools {
                        let name = tool
                            .get("name")
                            .and_then(Value::as_str)
                            .context("Paper returned a tool without a name")?;
                        println!("{name}");
                    }
                    None
                } else {
                    Some(json!({ "tools": tools }))
                }
            }
        }
        Command::Schema { name } => {
            let schema = client
                .list_tools()?
                .into_iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name.as_str()))
                .with_context(|| format!("Paper does not expose a tool named `{name}`"))?;
            Some(schema)
        }
        Command::Call {
            name,
            arguments,
            text,
            output,
            force,
            resolve_node,
        } => run_call(
            &cli,
            &mut client,
            file_id,
            page_id,
            name.clone(),
            arguments.clone(),
            *text,
            output.clone(),
            *force,
            resolve_node.clone(),
        )?,
        Command::Batch { steps } => {
            let steps = read_json(steps.as_deref(), Value::Null)?;
            let outcome = run_batch(&mut client, steps, file_id, page_id, cli.dry_run)?;
            let value = present_json(outcome.output, &cli)?;
            print_json(&value, cli.compact)?;
            if !cli.dry_run {
                settle(cli.settle);
            }
            if let Some(error) = outcome.error {
                return Err(error);
            }
            None
        }
        Command::Html { source, into, mode } => {
            run_html(&cli, &mut client, file_id, page_id, source, into, mode)?
        }
        Command::Tree { target, depth } => run_tree(
            &cli,
            &mut client,
            file_id,
            page_id,
            target.as_deref(),
            *depth,
        )?,
        Command::New {
            name,
            open,
            parent_id,
            clone_file_id,
        } => run_new(
            &cli,
            &mut client,
            file_id,
            name,
            *open,
            parent_id.as_deref(),
            clone_file_id.as_deref(),
        )?,
        Command::Artboard {
            name,
            size,
            width,
            height,
        } => run_artboard(
            &cli,
            &mut client,
            file_id,
            page_id,
            name,
            *size,
            *width,
            *height,
        )?,
        Command::Screenshot {
            node_id,
            selected,
            active_artboard,
            artboard,
            output,
            scale,
            force,
        } => {
            let target = match (
                node_id.as_deref(),
                *selected,
                *active_artboard,
                artboard.as_deref(),
            ) {
                (Some(node_id), false, false, None) => ScreenshotTarget::NodeId(node_id.to_owned()),
                (None, true, false, None) => ScreenshotTarget::Selected,
                (None, false, true, None) => ScreenshotTarget::ActiveArtboard,
                (None, false, false, Some(name)) => ScreenshotTarget::Artboard(name.to_owned()),
                _ => unreachable!("Clap enforces exactly one screenshot target"),
            };
            settle(cli.settle);
            let result = capture_screenshot(&mut client, target, file_id, page_id, *scale);
            let result = with_file_open_hint(&mut client, result)?;
            emit_prepared_output(prepare_tool_output(
                result,
                false,
                Some(output),
                *force,
                cli.raw,
            )?)?
        }
        Command::Context { short } => {
            let context = read_context(&mut client, file_id, page_id);
            Some(with_file_open_hint(&mut client, context)?.output(*short))
        }
        Command::Files {
            limit,
            names,
            parent_id,
            include_archived,
        } => {
            let catalog = ToolCatalog::load(&mut client)?;
            let list_tool = catalog.file_list_tool()?;
            let mut arguments = Map::new();
            arguments.insert("limit".into(), json!(limit));
            if let Some(parent_id) = parent_id
                && catalog.has_property(list_tool, "parentId")
            {
                arguments.insert("parentId".into(), Value::String(parent_id.clone()));
            }
            if *include_archived && catalog.has_property(list_tool, "includeArchived") {
                arguments.insert("includeArchived".into(), Value::Bool(true));
            }
            let result = client.call_tool(list_tool, Value::Object(arguments))?;
            if *names {
                print!("{}", file_names_text(&result)?);
                None
            } else {
                Some(unwrap_output(result, cli.raw))
            }
        }
        Command::Open { file_id_or_url } => {
            let catalog = ToolCatalog::load(&mut client)?;
            let mut arguments = Map::new();
            let target_id = if catalog.has_tool("open_file") {
                file_id_or_url.clone()
            } else {
                file_id_from_target(file_id_or_url)
            };
            arguments.insert("fileId".into(), Value::String(target_id));
            if let Some(page_id) = page_id {
                arguments.insert("pageId".into(), Value::String(page_id.to_owned()));
            }
            let tool_name = if catalog.has_tool("open_file") {
                "open_file"
            } else {
                catalog.require("get_basic_info")?;
                "get_basic_info"
            };
            let result = client.call_tool(tool_name, Value::Object(arguments))?;
            let remembered = file_id_from_open(file_id_or_url, &result);
            state::write_active_file(&remembered)?;
            Some(unwrap_output(result, cli.raw))
        }
        Command::Request { method, params } => {
            let params = params
                .as_deref()
                .map(|value| read_json(Some(value), Value::Null))
                .transpose()?;
            Some(client.request(method, params)?)
        }
        Command::Notify { method, params } => {
            let params = params
                .as_deref()
                .map(|value| read_json(Some(value), Value::Null))
                .transpose()?;
            client.notify(method, params)?;
            Some(json!({ "accepted": true }))
        }
    };

    if let Some(output) = output {
        print_json(&present_json(output, &cli)?, cli.compact)?;
    }

    client.close();
    Ok(())
}

fn run_use(cli: &Cli, file_id: Option<&str>, clear: bool) -> Result<()> {
    let endpoint_override = if cli.remote {
        Some(auth::REMOTE_ENDPOINT)
    } else if cli.local {
        Some(DEFAULT_ENDPOINT)
    } else {
        None
    };

    if endpoint_override.is_none() && file_id.is_none() && !clear {
        bail!("pass a file ID, --clear, --remote, or --local");
    }

    let mut output = Map::new();
    if let Some(endpoint) = endpoint_override {
        state::write_active_endpoint(endpoint)?;
        output.insert("endpoint".into(), Value::String(endpoint.to_owned()));
        output.insert(
            "endpointSource".into(),
            Value::String(FileSource::State.as_str().to_owned()),
        );
    }
    if clear {
        state::clear_active_file()?;
        output.insert("cleared".into(), Value::Bool(true));
    } else if let Some(file_id) = file_id {
        state::write_active_file(file_id)?;
        output.insert("fileId".into(), Value::String(file_id.to_owned()));
        output.insert(
            "source".into(),
            Value::String(FileSource::State.as_str().to_owned()),
        );
    }
    print_json(&Value::Object(output), cli.compact)
}

#[allow(clippy::too_many_arguments)]
fn run_call(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    page_id: Option<&str>,
    name: String,
    arguments: Option<String>,
    text: bool,
    output: Option<PathBuf>,
    force: bool,
    resolve_name: Option<String>,
) -> Result<Option<Value>> {
    let mut arguments = read_json(arguments.as_deref(), json!({}))?;
    if !arguments.is_object() {
        bail!("tool arguments must be a JSON object");
    }
    let catalog = ToolCatalog::load(client)?;
    catalog.require(&name)?;
    let mut effective_file_id = file_id.map(str::to_owned);
    if let Some(target) = resolve_name {
        let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
        let (node_id, discovered) =
            resolve_node_with_file(client, &target, effective_file_id.as_deref(), basic_page_id)?;
        if effective_file_id.is_none() {
            effective_file_id = discovered;
        }
        arguments = apply_resolved_node(arguments, &name, &node_id, &catalog);
    }
    let (resolved_args, discovered) = ensure_file_id(
        client,
        &catalog,
        &name,
        arguments,
        effective_file_id.as_deref(),
    )?;
    if effective_file_id.is_none() {
        effective_file_id = discovered;
    }
    let arguments = apply_page_id(resolved_args, &name, page_id, &catalog);
    let arguments = preflight_html_argument(arguments, &working_dir());
    let missing = missing_required_arguments(&catalog, &name, &arguments);
    if !missing.is_empty() {
        bail!(
            "INVALID_ARGS: `{name}` is missing required arguments: {}",
            missing.join(", ")
        );
    }
    if cli.dry_run {
        return Ok(Some(json!({
            "dryRun": true,
            "name": name,
            "arguments": arguments
        })));
    }

    if let Some(id) = effective_file_id.as_deref()
        && !is_workspace_tool(&name)
        && !catalog.accepts_file_id(&name)
        && catalog.has_tool("open_file")
    {
        stick_open_file(client, id)?;
    }

    let screenshot_output = name == "get_screenshot" && output.is_some();
    if screenshot_output {
        settle(cli.settle);
    }
    let result = client.call_tool(&name, arguments);
    let result = with_file_open_hint(client, result)?;
    if !screenshot_output && !catalog.is_read_only(&name) {
        settle(cli.settle);
    }
    emit_prepared_output(prepare_tool_output(
        result,
        text,
        output.as_deref(),
        force,
        cli.raw,
    )?)
}

fn run_html(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    page_id: Option<&str>,
    source: &str,
    into: &str,
    mode: &str,
) -> Result<Option<Value>> {
    let raw = read_html(source)?;
    let prepared = prepare_html(&raw, &base_dir_for_html_source(source));
    emit_preflight(&prepared);
    let catalog = ToolCatalog::load(client)?;
    catalog.require("write_html")?;
    let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
    let (target_node_id, discovered_file_id) =
        resolve_node_with_file(client, into, file_id, basic_page_id)?;
    let effective_file_id = file_id.map(str::to_owned).or(discovered_file_id);
    let arguments = json!({
        "html": prepared.html,
        "targetNodeId": target_node_id,
        "mode": mode
    });
    let (arguments, _) = ensure_file_id(
        client,
        &catalog,
        "write_html",
        arguments,
        effective_file_id.as_deref(),
    )?;
    if cli.dry_run {
        return Ok(Some(json!({
            "dryRun": true,
            "name": "write_html",
            "arguments": arguments
        })));
    }
    let result = client.call_tool("write_html", arguments);
    let result = with_file_open_hint(client, result)?;
    settle(cli.settle);
    emit_prepared_output(prepare_tool_output(result, false, None, false, cli.raw)?)
}

fn run_tree(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    page_id: Option<&str>,
    target: Option<&str>,
    depth: Option<u32>,
) -> Result<Option<Value>> {
    let catalog = ToolCatalog::load(client)?;
    catalog.require("get_tree_summary")?;
    let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
    let (node_id, discovered_file_id) =
        resolve_tree_root_with_file(client, target, file_id, basic_page_id)?;
    let effective_file_id = file_id.map(str::to_owned).or(discovered_file_id);
    let mut arguments = json!({ "nodeId": node_id });
    if let Some(depth) = depth
        && catalog.has_property("get_tree_summary", "depth")
    {
        arguments["depth"] = json!(depth);
    }
    let (arguments, _) = ensure_file_id(
        client,
        &catalog,
        "get_tree_summary",
        arguments,
        effective_file_id.as_deref(),
    )?;
    if cli.dry_run {
        return Ok(Some(json!({
            "dryRun": true,
            "name": "get_tree_summary",
            "arguments": arguments
        })));
    }
    let result = client.call_tool("get_tree_summary", arguments);
    let result = with_file_open_hint(client, result)?;
    if cli.raw {
        return emit_prepared_output(prepare_tool_output(result, false, None, false, true)?);
    }
    match extract_tree_text(&result) {
        Ok(text) => {
            print!("{text}");
            Ok(None)
        }
        Err(_) => emit_prepared_output(prepare_tool_output(result, false, None, false, false)?),
    }
}

fn run_new(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    name: &str,
    open: bool,
    parent_id: Option<&str>,
    clone_file_id: Option<&str>,
) -> Result<Option<Value>> {
    let catalog = ToolCatalog::load(client)?;
    catalog.require("create_file")?;
    let mut arguments = json!({ "name": name });
    if let Some(parent_id) = parent_id
        && catalog.has_property("create_file", "parentId")
    {
        arguments["parentId"] = json!(parent_id);
    }
    if let Some(clone_file_id) = clone_file_id
        && catalog.has_property("create_file", "cloneFileId")
    {
        arguments["cloneFileId"] = json!(clone_file_id);
    }
    arguments = apply_file_id(arguments, "create_file", file_id, &catalog);
    if cli.dry_run {
        return Ok(Some(json!({
            "dryRun": true,
            "name": "create_file",
            "arguments": arguments,
            "open": open
        })));
    }
    let created = client.call_tool("create_file", arguments)?;
    if !open {
        settle(cli.settle);
        return Ok(Some(unwrap_output(created, cli.raw)));
    }
    let created_id = created_file_id(&created)?;
    if catalog.has_tool("open_file") {
        client.call_tool("open_file", json!({ "fileId": created_id.clone() }))?;
    }
    state::write_active_file(&created_id)?;
    settle(cli.settle);
    Ok(Some(inspect(
        client,
        Some(&created_id),
        None,
        FileSource::State,
    )?))
}

#[allow(clippy::too_many_arguments)]
fn run_artboard(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    page_id: Option<&str>,
    name: &str,
    size: ArtboardSize,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<Option<Value>> {
    let catalog = ToolCatalog::load(client)?;
    catalog.require("create_artboard")?;
    let arguments = artboard_arguments(name, size, width, height);
    let (arguments, _) = ensure_file_id(client, &catalog, "create_artboard", arguments, file_id)?;
    let arguments = apply_page_id(arguments, "create_artboard", page_id, &catalog);
    if cli.dry_run {
        return Ok(Some(json!({
            "dryRun": true,
            "name": "create_artboard",
            "arguments": arguments
        })));
    }
    let result = client.call_tool("create_artboard", arguments);
    let result = with_file_open_hint(client, result)?;
    settle(cli.settle);
    emit_prepared_output(prepare_tool_output(result, false, None, false, cli.raw)?)
}

fn connect_mcp(endpoint: &str, timeout: Duration) -> Result<(McpClient, Value)> {
    let token = auth::resolve_bearer_token(endpoint, timeout)?;
    let had_token = token.is_some();
    match McpClient::connect(endpoint, timeout, token) {
        Ok(connection) => Ok(connection),
        Err(error) if mcp::is_unauthorized(&error) => {
            if had_token
                && let Ok(Some(refreshed)) = auth::force_refresh_bearer_token(endpoint, timeout)
                && let Ok(connection) = McpClient::connect(endpoint, timeout, Some(refreshed))
            {
                return Ok(connection);
            }
            Err(error).context(format!(
                "authentication required for {endpoint}; run `paper login`"
            ))
        }
        Err(error) => {
            let label = if auth::is_local_endpoint(endpoint) {
                "Paper Desktop"
            } else {
                "Paper Remote MCP"
            };
            Err(error).context(format!("failed to connect to {label}"))
        }
    }
}

fn doctor_report(
    cli: &Cli,
    endpoint: &str,
    client: &mut McpClient,
    initialize_result: &Value,
    file_id: Option<&str>,
    page_id: Option<&str>,
    file_source: FileSource,
) -> Result<Value> {
    let inspect = inspect(client, file_id, page_id, file_source).ok();
    Ok(doctor_output(
        cli,
        endpoint,
        Some(initialize_result),
        inspect.as_ref(),
        file_id,
    ))
}

fn doctor_output(
    cli: &Cli,
    endpoint: &str,
    initialize_result: Option<&Value>,
    inspect: Option<&Value>,
    implied_file_id: Option<&str>,
) -> Value {
    let server_info = initialize_result.and_then(|result| result.get("serverInfo"));
    let files = inspect
        .and_then(|value| value.get("files"))
        .and_then(Value::as_array);
    let open_count = files
        .map(|files| {
            files
                .iter()
                .filter(|file| file.get("open").and_then(Value::as_bool) == Some(true))
                .count()
        })
        .unwrap_or(0);
    let recent_count = files.map(Vec::len).unwrap_or(0);
    let mut output = json!({
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "endpoint": endpoint,
        "connected": initialize_result.is_some(),
        "protocolVersion": initialize_result.and_then(|result| result.get("protocolVersion")).cloned(),
        "server": {
            "name": server_info.and_then(|server| server.get("name")).cloned(),
            "version": server_info.and_then(|server| server.get("version")).cloned()
        },
        "fileOpen": inspect.and_then(|value| value.get("fileOpen")).cloned().unwrap_or(json!(false)),
        "fileSource": inspect
            .and_then(|value| value.get("fileSource"))
            .cloned()
            .unwrap_or_else(|| json!(state::resolve_file_id(cli.file_id.as_deref()).source.as_str())),
        "impliedFileId": inspect
            .and_then(|value| value.get("impliedFileId"))
            .cloned()
            .unwrap_or_else(|| json!(implied_file_id)),
        "openFileCount": open_count,
        "recentFileCount": recent_count,
        "skillPath": discover_skill_path()
    });
    if !auth::is_local_endpoint(endpoint)
        || auth::read_stored_auth(endpoint).ok().flatten().is_some()
    {
        output["auth"] = auth::auth_status(endpoint);
    }
    output
}

fn unwrap_output(result: Value, raw: bool) -> Value {
    if raw {
        result
    } else {
        unwrap_tool_result(result)
    }
}

fn present_json(value: Value, cli: &Cli) -> Result<Value> {
    let value = if let Some(pointer) = &cli.select {
        select_pointer(&value, pointer)?
    } else {
        value
    };
    if cli.print_ids() {
        print_name_ids(&value)
    } else {
        Ok(value)
    }
}

fn read_html(source: &str) -> Result<String> {
    let bytes = if source == "-" {
        let mut input = Vec::new();
        io::stdin()
            .read_to_end(&mut input)
            .context("failed to read HTML from stdin")?;
        input
    } else {
        fs::read(source).with_context(|| format!("failed to read HTML from {source}"))?
    };
    String::from_utf8(bytes).context("HTML input is not valid UTF-8")
}

fn file_id_from_open(target: &str, result: &Value) -> String {
    if let Some(id) = paper_meta_file_id(result) {
        return id;
    }
    let payload = unwrap_tool_result(result.clone());
    for key in ["fileId", "id"] {
        if let Some(id) = payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return id.to_owned();
        }
    }
    if let Some(id) = payload
        .pointer("/file/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return id.to_owned();
    }
    if let Some(id) = payload
        .get("url")
        .and_then(Value::as_str)
        .and_then(file_id_from_url)
    {
        return id;
    }
    file_id_from_target(target)
}

fn file_id_from_target(target: &str) -> String {
    if let Some(id) = file_id_from_url(target) {
        return id;
    }
    let trimmed = target.trim();
    let path = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.rsplit('/').next().unwrap_or(trimmed).to_owned();
    }
    trimmed.to_owned()
}

fn created_file_id(result: &Value) -> Result<String> {
    let payload = unwrap_tool_result(result.clone());
    for pointer in ["/fileId", "/id", "/file/id"] {
        if let Some(id) = payload
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return Ok(id.to_owned());
        }
    }
    bail!("create_file did not return a file ID")
}

fn artboard_dimensions(size: ArtboardSize, width: Option<u32>, height: Option<u32>) -> (u32, u32) {
    let (preset_width, preset_height) = match size {
        ArtboardSize::Desktop => (1440, 900),
        ArtboardSize::Tablet => (768, 1024),
        ArtboardSize::Mobile => (390, 844),
    };
    (
        width.unwrap_or(preset_width),
        height.unwrap_or(preset_height),
    )
}

/// `create_artboard` arguments. The live schema types `styles.width` and
/// `styles.height` as strings (`"1440px"`), so numeric dimensions are
/// formatted as whole-pixel values instead of being sent as JSON numbers.
fn artboard_arguments(
    name: &str,
    size: ArtboardSize,
    width: Option<u32>,
    height: Option<u32>,
) -> Value {
    let (width, height) = artboard_dimensions(size, width, height);
    json!({
        "name": name,
        "styles": {
            "width": format!("{width}px"),
            "height": format!("{height}px")
        }
    })
}

/// Run HTML preflight on a tool argument object carrying an `html` string.
/// Payloads without one pass through untouched.
fn preflight_html_argument(mut arguments: Value, base_dir: &Path) -> Value {
    let Some(html) = arguments
        .get("html")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return arguments;
    };
    let prepared = prepare_html(&html, base_dir);
    emit_preflight(&prepared);
    arguments["html"] = Value::String(prepared.html);
    arguments
}

fn settle(ms: u64) {
    if ms > 0 {
        thread::sleep(Duration::from_millis(ms));
    }
}

fn discover_skill_path() -> Option<String> {
    let home = env::var("HOME")
        .ok()
        .or_else(|| env::var("USERPROFILE").ok())?;
    let candidates = [
        ".agents/skills/use-paper-cli/SKILL.md",
        ".claude/skills/use-paper-cli/SKILL.md",
        ".codex/skills/use-paper-cli/SKILL.md",
        ".cursor/skills/use-paper-cli/SKILL.md",
        ".agents/skills/use-paper-cli",
        ".claude/skills/use-paper-cli",
    ];
    candidates.iter().find_map(|suffix| {
        let path = Path::new(&home).join(suffix);
        path.exists().then(|| path.display().to_string())
    })
}

fn read_json(source: Option<&str>, default: Value) -> Result<Value> {
    let Some(source) = source else {
        if !io::stdin().is_terminal() {
            let mut input = String::new();
            io::stdin()
                .read_to_string(&mut input)
                .context("failed to read JSON from stdin")?;
            if !input.trim().is_empty() {
                return parse_json(&input, "stdin");
            }
        }
        return Ok(default);
    };

    if source == "-" {
        let mut input = String::new();
        io::stdin()
            .read_to_string(&mut input)
            .context("failed to read JSON from stdin")?;
        return parse_json(&input, "stdin");
    }

    if let Some(path) = source.strip_prefix('@') {
        if path.is_empty() {
            bail!("expected a file path after @");
        }
        let input = fs::read_to_string(path)
            .with_context(|| format!("failed to read JSON from {}", Path::new(path).display()))?;
        return parse_json(&input, path);
    }

    parse_json(source, "command line")
}

fn parse_json(input: &str, source: &str) -> Result<Value> {
    serde_json::from_str(input).with_context(|| format!("invalid JSON from {source}"))
}

fn print_json(value: &Value, compact: bool) -> Result<()> {
    let rendered = if compact {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    }
    .context("failed to serialize Paper response")?;
    println!("{rendered}");
    Ok(())
}

fn emit_prepared_output(output: PreparedOutput) -> Result<Option<Value>> {
    match output {
        PreparedOutput::Json(value) => Ok(Some(value)),
        PreparedOutput::Text(text) => {
            print!("{text}");
            Ok(None)
        }
    }
}

fn merge_objects(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

fn status_output(endpoint: &str, initialize_result: Option<&Value>, short: bool) -> Value {
    if short {
        let server_info = initialize_result.and_then(|result| result.get("serverInfo"));
        return json!({
            "connected": initialize_result.is_some(),
            "endpoint": endpoint,
            "server": {
                "name": server_info.and_then(|server| server.get("name")).cloned(),
                "version": server_info.and_then(|server| server.get("version")).cloned()
            },
            "protocolVersion": initialize_result
                .and_then(|result| result.get("protocolVersion"))
                .cloned()
        });
    }

    let mut status = Map::new();
    status.insert("endpoint".into(), Value::String(endpoint.to_owned()));
    status.insert("connected".into(), Value::Bool(true));
    if let Some(object) = initialize_result.and_then(Value::as_object) {
        status.extend(object.clone());
    } else if let Some(initialize_result) = initialize_result {
        status.insert("initializeResult".into(), initialize_result.clone());
    }
    Value::Object(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_json() {
        let value = read_json(Some(r#"{"nodeId":"1-2"}"#), Value::Null).unwrap();
        assert_eq!(value["nodeId"], "1-2");
    }

    #[test]
    fn rejects_non_object_tool_arguments() {
        let value = read_json(Some("[]"), json!({})).unwrap();
        assert!(!value.is_object());
    }

    #[test]
    fn status_short_contains_only_connection_details() {
        let initialize = json!({
            "protocolVersion": "2025-06-18",
            "serverInfo": {
                "name": "paper-desktop",
                "version": "0.5.5"
            },
            "capabilities": { "tools": {} },
            "instructions": "long instructions"
        });

        assert_eq!(
            status_output("http://127.0.0.1:29979/mcp", Some(&initialize), true),
            json!({
                "connected": true,
                "endpoint": "http://127.0.0.1:29979/mcp",
                "server": {
                    "name": "paper-desktop",
                    "version": "0.5.5"
                },
                "protocolVersion": "2025-06-18"
            })
        );
    }

    #[test]
    fn full_status_preserves_initialize_response() {
        let initialize = json!({
            "protocolVersion": "2025-06-18",
            "serverInfo": {
                "name": "paper-desktop",
                "version": "0.5.5"
            },
            "capabilities": { "tools": {} },
            "instructions": "Paper instructions"
        });
        let status = status_output("http://127.0.0.1:29979/mcp", Some(&initialize), false);

        assert_eq!(status["connected"], true);
        assert_eq!(status["endpoint"], "http://127.0.0.1:29979/mcp");
        for key in [
            "protocolVersion",
            "serverInfo",
            "capabilities",
            "instructions",
        ] {
            assert_eq!(status[key], initialize[key]);
        }
    }

    #[test]
    fn existing_generic_commands_remain_compatible() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "call", "get_basic_info"])
                .unwrap()
                .command,
            Command::Call {
                name,
                arguments: None,
                text: false,
                output: None,
                force: false,
                resolve_node: None
            } if name == "get_basic_info"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "schema", "get_node_info"])
                .unwrap()
                .command,
            Command::Schema { name } if name == "get_node_info"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "request", "tools/list"])
                .unwrap()
                .command,
            Command::Request { method, params: None } if method == "tools/list"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "notify", "notifications/cancelled"])
                .unwrap()
                .command,
            Command::Notify { method, params: None } if method == "notifications/cancelled"
        ));
    }

    #[test]
    fn upgrade_command_parses_without_paper_arguments() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "upgrade"]).unwrap().command,
            Command::Upgrade
        ));
    }

    #[test]
    fn text_and_output_are_mutually_exclusive() {
        let error = Cli::try_parse_from([
            "paper",
            "call",
            "get_screenshot",
            "{}",
            "--text",
            "--output",
            "shot.png",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn file_and_screenshot_shortcuts_parse() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "files", "--names"])
                .unwrap()
                .command,
            Command::Files {
                limit: 50,
                names: true,
                parent_id: None,
                include_archived: false
            }
        ));
        let screenshot = Cli::try_parse_from([
            "paper",
            "screenshot",
            "1-2",
            "--output",
            "shot.png",
            "--scale",
            "1",
            "--file-id",
            "file-1",
            "--force",
        ])
        .unwrap();
        assert_eq!(screenshot.file_id.as_deref(), Some("file-1"));
        assert!(matches!(
            screenshot.command,
            Command::Screenshot {
                node_id: Some(node_id),
                selected: false,
                active_artboard: false,
                artboard: None,
                ref output,
                scale: Some(1.0),
                force: true
            } if node_id == "1-2" && output.as_path() == Path::new("shot.png")
        ));
        let open_cli = Cli::try_parse_from([
            "paper",
            "open",
            "https://app.paper.design/file/file-1",
            "--page-id",
            "1-0",
        ])
        .unwrap();
        assert_eq!(open_cli.page_id.as_deref(), Some("1-0"));
        assert!(matches!(
            open_cli.command,
            Command::Open { file_id_or_url } if file_id_or_url == "https://app.paper.design/file/file-1"
        ));
    }

    #[test]
    fn screenshot_target_modes_parse() {
        assert!(matches!(
            Cli::try_parse_from([
                "paper",
                "screenshot",
                "--selected",
                "--output",
                "selected.png"
            ])
            .unwrap()
            .command,
            Command::Screenshot {
                node_id: None,
                selected: true,
                active_artboard: false,
                artboard: None,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "paper",
                "screenshot",
                "--active-artboard",
                "--output",
                "artboard.jpg"
            ])
            .unwrap()
            .command,
            Command::Screenshot {
                node_id: None,
                selected: false,
                active_artboard: true,
                artboard: None,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "paper",
                "screenshot",
                "--artboard",
                "Dashboard — Desktop",
                "--output",
                "artboard.jpg"
            ])
            .unwrap()
            .command,
            Command::Screenshot {
                node_id: None,
                selected: false,
                active_artboard: false,
                artboard: Some(name),
                ..
            } if name == "Dashboard — Desktop"
        ));
    }

    #[test]
    fn screenshot_target_modes_conflict_before_execution() {
        let conflict = Cli::try_parse_from([
            "paper",
            "screenshot",
            "node-1",
            "--selected",
            "--output",
            "shot.jpg",
        ])
        .unwrap_err();
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);

        let missing =
            Cli::try_parse_from(["paper", "screenshot", "--output", "shot.jpg"]).unwrap_err();
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn short_context_flag_parses() {
        let cli =
            Cli::try_parse_from(["paper", "context", "--short", "--file-id", "file-1"]).unwrap();
        assert_eq!(cli.file_id.as_deref(), Some("file-1"));
        assert!(matches!(cli.command, Command::Context { short: true }));
    }

    #[test]
    fn inspect_and_batch_parse() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "inspect"]).unwrap().command,
            Command::Inspect
        ));
        let cli = Cli::try_parse_from([
            "paper",
            "--file-id",
            "file-1",
            "batch",
            r#"[{"name":"get_basic_info"}]"#,
        ])
        .unwrap();
        assert_eq!(cli.file_id.as_deref(), Some("file-1"));
        assert!(matches!(
            cli.command,
            Command::Batch { steps: Some(steps) } if steps == r#"[{"name":"get_basic_info"}]"#
        ));
    }

    #[test]
    fn short_status_flag_parses() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "status", "--short"])
                .unwrap()
                .command,
            Command::Status { short: true }
        ));
    }

    #[test]
    fn agent_economy_commands_parse() {
        assert!(matches!(
            Cli::try_parse_from(["paper", "use", "file-1"])
                .unwrap()
                .command,
            Command::Use { file_id: Some(id), clear: false } if id == "file-1"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "use", "--clear"])
                .unwrap()
                .command,
            Command::Use { clear: true, .. }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "paper",
                "html",
                "hero.html",
                "--into",
                "Test — Desktop"
            ])
            .unwrap()
            .command,
            Command::Html { source, into, mode } if source == "hero.html" && into == "Test — Desktop" && mode == "insert-children"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "tree", "--depth", "3"])
                .unwrap()
                .command,
            Command::Tree {
                target: None,
                depth: Some(3)
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "new", "Demo", "--open"])
                .unwrap()
                .command,
            Command::New {
                name,
                open: true,
                parent_id: None,
                clone_file_id: None
            } if name == "Demo"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "artboard", "Mobile", "--size", "mobile"])
                .unwrap()
                .command,
            Command::Artboard { name, size: ArtboardSize::Mobile, width: None, height: None } if name == "Mobile"
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "doctor"]).unwrap().command,
            Command::Doctor
        ));
        assert!(matches!(
            Cli::try_parse_from(["paper", "tools", "--schemas"])
                .unwrap()
                .command,
            Command::Tools {
                schemas: true,
                names: false
            }
        ));
        let cli = Cli::try_parse_from(["paper", "--settle", "0", "--dry-run", "inspect"]).unwrap();
        assert_eq!(cli.settle, 0);
        assert!(cli.dry_run);
        assert_eq!(
            Cli::try_parse_from(["paper", "inspect"]).unwrap().settle,
            200
        );
    }

    #[test]
    fn artboard_presets_and_overrides() {
        assert_eq!(
            artboard_dimensions(ArtboardSize::Desktop, None, None),
            (1440, 900)
        );
        assert_eq!(
            artboard_dimensions(ArtboardSize::Tablet, None, None),
            (768, 1024)
        );
        assert_eq!(
            artboard_dimensions(ArtboardSize::Mobile, Some(400), None),
            (400, 844)
        );
    }

    #[test]
    fn artboard_dimensions_are_sent_as_pixel_strings() {
        let arguments = artboard_arguments("Phone", ArtboardSize::Desktop, Some(390), Some(844));
        assert_eq!(arguments["name"], "Phone");
        assert_eq!(arguments["styles"]["width"], "390px");
        assert_eq!(arguments["styles"]["height"], "844px");

        let arguments = artboard_arguments("Pad", ArtboardSize::Tablet, None, None);
        assert_eq!(arguments["styles"]["width"], "768px");
        assert_eq!(arguments["styles"]["height"], "1024px");
    }

    #[test]
    fn preflight_leaves_non_html_arguments_untouched() {
        let arguments = json!({ "nodeId": "1-2" });
        assert_eq!(
            preflight_html_argument(arguments.clone(), Path::new("/base")),
            arguments
        );
    }

    #[test]
    fn open_target_extracts_file_id_from_url() {
        assert_eq!(
            file_id_from_target("https://app.paper.design/file/file-1?x=1"),
            "file-1"
        );
        assert_eq!(
            file_id_from_target("https://app.paper.design/file/file-1/p-4-0"),
            "file-1"
        );
        assert_eq!(file_id_from_target("file-1"), "file-1");
    }

    #[test]
    fn open_result_extracts_file_id_from_paper_0519_meta_or_url() {
        let two_block = json!({
            "content": [
                {"type": "text", "text": "{\"file\":{\"id\":\"file-meta\",\"name\":\"Demo\"}}"},
                {"type": "text", "text": "{\"fileName\":\"Demo\",\"url\":\"https://app.paper.design/file/file-url/p-1-0\"}"}
            ]
        });
        assert_eq!(file_id_from_open("input", &two_block), "file-meta");

        let url_only = json!({
            "content": [
                {"type": "text", "text": "{\"fileName\":\"Demo\",\"url\":\"https://app.paper.design/file/file-url/p-1-0\"}"}
            ]
        });
        assert_eq!(file_id_from_open("input", &url_only), "file-url");
    }

    #[test]
    fn settle_zero_skips_sleep() {
        let started = std::time::Instant::now();
        settle(0);
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn remote_and_auth_commands_parse_and_resolve_endpoints() {
        let _lock = state::tests::ENV_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let prev_state = env::var("PAPER_STATE_DIR").ok();
        let prev_url = env::var("PAPER_MCP_URL").ok();
        unsafe {
            env::set_var("PAPER_STATE_DIR", directory.path());
            env::remove_var("PAPER_MCP_URL");
        }

        let local = Cli::try_parse_from(["paper", "status"]).unwrap();
        assert_eq!(local.endpoint(), DEFAULT_ENDPOINT);

        let remote = Cli::try_parse_from(["paper", "--remote", "inspect"]).unwrap();
        assert!(remote.remote);
        assert_eq!(remote.endpoint(), auth::REMOTE_ENDPOINT);

        // Remembered endpoint in state becomes the default across commands.
        state::write_active_endpoint(auth::REMOTE_ENDPOINT).unwrap();
        assert_eq!(local.endpoint(), auth::REMOTE_ENDPOINT);

        // --local overrides a remembered remote endpoint for one command.
        let local_flag = Cli::try_parse_from(["paper", "--local", "status"]).unwrap();
        assert!(local_flag.local);
        assert_eq!(local_flag.endpoint(), DEFAULT_ENDPOINT);

        // Stored remote credentials without an explicit active-endpoint file also default to remote.
        state::clear_active_endpoint().unwrap();
        auth::write_stored_auth(&auth::StoredAuth {
            endpoint: auth::REMOTE_ENDPOINT.into(),
            resource: auth::REMOTE_ENDPOINT.into(),
            issuer: Some("https://login.paper.design".into()),
            token_endpoint: "https://login.paper.design/oauth2/token".into(),
            revocation_endpoint: None,
            client_id: "client-1".into(),
            client_secret: None,
            access_token: "token-1".into(),
            refresh_token: None,
            expires_at: None,
            scope: None,
        })
        .unwrap();
        assert_eq!(local.endpoint(), auth::REMOTE_ENDPOINT);

        // Explicitly choosing `paper use --local` switches default back to Desktop while staying logged in.
        state::write_active_endpoint(DEFAULT_ENDPOINT).unwrap();
        assert_eq!(local.endpoint(), DEFAULT_ENDPOINT);

        let use_remote = Cli::try_parse_from(["paper", "use", "--remote"]).unwrap();
        assert!(use_remote.remote);
        assert!(matches!(
            use_remote.command,
            Command::Use {
                file_id: None,
                clear: false
            }
        ));

        let use_local = Cli::try_parse_from(["paper", "use", "--local"]).unwrap();
        assert!(use_local.local);

        let custom = Cli::try_parse_from([
            "paper",
            "--url",
            "https://mcp.paper.design",
            "files",
            "--parent-id",
            "folder-1",
            "--include-archived",
        ])
        .unwrap();
        assert_eq!(custom.endpoint(), "https://mcp.paper.design");
        assert!(matches!(
            custom.command,
            Command::Files {
                limit: 50,
                names: false,
                parent_id: Some(ref parent),
                include_archived: true
            } if parent == "folder-1"
        ));

        let login = Cli::try_parse_from(["paper", "login", "--no-browser"]).unwrap();
        assert_eq!(login.auth_endpoint(), auth::REMOTE_ENDPOINT);
        assert!(matches!(
            login.command,
            Command::Login {
                no_browser: true,
                status: false
            }
        ));

        let login_status = Cli::try_parse_from(["paper", "login", "--status"]).unwrap();
        assert!(matches!(
            login_status.command,
            Command::Login {
                no_browser: false,
                status: true
            }
        ));

        let logout = Cli::try_parse_from(["paper", "logout"]).unwrap();
        assert_eq!(logout.auth_endpoint(), auth::REMOTE_ENDPOINT);
        assert!(matches!(logout.command, Command::Logout));

        let new_cmd = Cli::try_parse_from([
            "paper",
            "new",
            "Copy",
            "--parent-id",
            "folder-1",
            "--clone-file-id",
            "src-1",
        ])
        .unwrap();
        assert!(matches!(
            new_cmd.command,
            Command::New {
                ref name,
                open: false,
                parent_id: Some(ref parent),
                clone_file_id: Some(ref clone)
            } if name == "Copy" && parent == "folder-1" && clone == "src-1"
        ));

        unsafe {
            match prev_state {
                Some(v) => env::set_var("PAPER_STATE_DIR", v),
                None => env::remove_var("PAPER_STATE_DIR"),
            }
            match prev_url {
                Some(v) => env::set_var("PAPER_MCP_URL", v),
                None => env::remove_var("PAPER_MCP_URL"),
            }
        }
    }
}
