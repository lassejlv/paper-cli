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
    ScreenshotTarget, ToolCatalog, apply_file_id, apply_resolved_node, capture_screenshot, inspect,
    missing_required_arguments, read_context, resolve_node, resolve_tree_root, stick_open_file,
    with_file_open_hint,
};
use html::{base_dir_for_html_source, emit_preflight, prepare_html, working_dir};
use mcp::McpClient;
use output::{
    PreparedOutput, extract_text, file_names_text, prepare_tool_output, print_name_ids,
    select_pointer, unwrap_tool_result,
};
use serde_json::{Map, Value, json};
use state::FileSource;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:29979/mcp";
const DEFAULT_SETTLE_MS: u64 = 200;

/// Use every tool exposed by Paper Desktop from a terminal or coding agent.
#[derive(Debug, Parser)]
#[command(name = "paper", version, about)]
struct Cli {
    /// Paper Desktop's Streamable HTTP MCP endpoint.
    #[arg(
        long,
        global = true,
        env = "PAPER_MCP_URL",
        default_value = DEFAULT_ENDPOINT
    )]
    url: String,

    /// Per-request timeout in seconds.
    #[arg(long, global = true, default_value_t = 120)]
    timeout: u64,

    /// Print JSON on one line instead of formatting it.
    #[arg(long, global = true)]
    compact: bool,

    /// Paper file ID when more than one file is open.
    #[arg(long, global = true)]
    file_id: Option<String>,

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
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ArtboardSize {
    Desktop,
    Tablet,
    Mobile,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Update this CLI and the globally installed use-paper-cli skill.
    Upgrade,

    /// Remember a Paper file ID for later `paper` processes.
    #[command(group(
        ArgGroup::new("use_target")
            .required(true)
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

    /// List open and recently accessed Paper files.
    Files {
        /// Maximum number of files to return.
        #[arg(
            long,
            default_value_t = 50,
            value_parser = clap::value_parser!(u16).range(1..=200)
        )]
        limit: u16,

        /// Print only file names, one per line.
        #[arg(long)]
        names: bool,
    },

    /// Open a Paper file by ID or URL.
    Open {
        /// Paper file ID, route, or URL.
        file_id_or_url: String,

        /// Page to switch to after opening the file.
        #[arg(long)]
        page_id: Option<String>,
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
    if matches!(&cli.command, Command::Upgrade) {
        print_json(&upgrade::run()?, cli.compact)?;
        return Ok(());
    }
    if let Command::Use { file_id, clear } = &cli.command {
        return run_use(file_id.as_deref(), *clear, cli.compact);
    }

    let timeout = Duration::from_secs(cli.timeout);
    let short_status = matches!(&cli.command, Command::Status { short: true });
    let doctor = matches!(&cli.command, Command::Doctor);
    let connection = McpClient::connect(&cli.url, timeout);
    let (mut client, initialize_result) = match connection {
        Ok(connection) => connection,
        Err(error) if short_status || doctor => {
            if doctor {
                print_json(&doctor_output(&cli, None, None, None), cli.compact)?;
            } else {
                print_json(&status_output(&cli.url, None, true), cli.compact)?;
            }
            return Err(error).context("failed to connect to Paper Desktop");
        }
        Err(error) => return Err(error).context("failed to connect to Paper Desktop"),
    };

    let resolved = state::resolve_file_id(cli.file_id.as_deref());
    let file_id = resolved.id.clone();
    let file_id = file_id.as_deref();
    if needs_sticky_file(&cli.command)
        && let Some(id) = file_id
    {
        stick_open_file(&mut client, id)?;
    }

    let output = match &cli.command {
        Command::Upgrade | Command::Use { .. } => {
            unreachable!("upgrade and use are handled before connecting to Paper")
        }
        Command::Status { short } => {
            Some(status_output(&cli.url, Some(&initialize_result), *short))
        }
        Command::Inspect => Some(merge_objects(
            status_output(&cli.url, Some(&initialize_result), true),
            inspect(&mut client, file_id, resolved.source)?,
        )),
        Command::Doctor => Some(doctor_report(
            &cli,
            &mut client,
            &initialize_result,
            file_id,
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
            name.clone(),
            arguments.clone(),
            *text,
            output.clone(),
            *force,
            resolve_node.clone(),
        )?,
        Command::Batch { steps } => {
            let steps = read_json(steps.as_deref(), Value::Null)?;
            let outcome = run_batch(&mut client, steps, file_id, cli.dry_run)?;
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
            run_html(&cli, &mut client, file_id, source, into, mode)?
        }
        Command::Tree { target, depth } => {
            run_tree(&cli, &mut client, file_id, target.as_deref(), *depth)?
        }
        Command::New { name, open } => run_new(&cli, &mut client, file_id, name, *open)?,
        Command::Artboard {
            name,
            size,
            width,
            height,
        } => run_artboard(&cli, &mut client, file_id, name, *size, *width, *height)?,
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
            let result = capture_screenshot(&mut client, target, file_id, *scale);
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
            let context = read_context(&mut client, file_id);
            Some(with_file_open_hint(&mut client, context)?.output(*short))
        }
        Command::Files { limit, names } => {
            let result = client.call_tool("list_files", json!({ "limit": limit }))?;
            if *names {
                print!("{}", file_names_text(&result)?);
                None
            } else {
                Some(unwrap_output(result, cli.raw))
            }
        }
        Command::Open {
            file_id_or_url,
            page_id,
        } => {
            let mut arguments = Map::new();
            arguments.insert("fileId".into(), Value::String(file_id_or_url.clone()));
            if let Some(page_id) = page_id {
                arguments.insert("pageId".into(), Value::String(page_id.clone()));
            }
            let result = client.call_tool("open_file", Value::Object(arguments))?;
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

fn run_use(file_id: Option<&str>, clear: bool, compact: bool) -> Result<()> {
    if clear {
        state::clear_active_file()?;
        print_json(&json!({ "cleared": true }), compact)?;
        return Ok(());
    }
    let file_id = file_id.context("pass a file ID or --clear")?;
    state::write_active_file(file_id)?;
    print_json(
        &json!({
            "fileId": file_id,
            "source": FileSource::State.as_str()
        }),
        compact,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_call(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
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
    if let Some(target) = resolve_name {
        let node_id = resolve_node(client, &target, file_id)?;
        arguments = apply_resolved_node(arguments, &name, &node_id, &catalog);
    }
    arguments = apply_file_id(arguments, &name, file_id, &catalog);
    arguments = preflight_html_argument(arguments, &working_dir());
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
    source: &str,
    into: &str,
    mode: &str,
) -> Result<Option<Value>> {
    let raw = read_html(source)?;
    let prepared = prepare_html(&raw, &base_dir_for_html_source(source));
    emit_preflight(&prepared);
    let target_node_id = resolve_node(client, into, file_id)?;
    let mut arguments = json!({
        "html": prepared.html,
        "targetNodeId": target_node_id,
        "mode": mode
    });
    let catalog = ToolCatalog::load(client)?;
    catalog.require("write_html")?;
    arguments = apply_file_id(arguments, "write_html", file_id, &catalog);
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
    target: Option<&str>,
    depth: Option<u32>,
) -> Result<Option<Value>> {
    let node_id = resolve_tree_root(client, target, file_id)?;
    let catalog = ToolCatalog::load(client)?;
    catalog.require("get_tree_summary")?;
    let mut arguments = json!({ "nodeId": node_id });
    if let Some(depth) = depth
        && catalog.has_property("get_tree_summary", "depth")
    {
        arguments["depth"] = json!(depth);
    }
    arguments = apply_file_id(arguments, "get_tree_summary", file_id, &catalog);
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
    match extract_text(&result) {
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
) -> Result<Option<Value>> {
    let catalog = ToolCatalog::load(client)?;
    catalog.require("create_file")?;
    let mut arguments = json!({ "name": name });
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
    catalog.require("open_file")?;
    let created_id = created_file_id(&created)?;
    client.call_tool("open_file", json!({ "fileId": created_id.clone() }))?;
    state::write_active_file(&created_id)?;
    settle(cli.settle);
    Ok(Some(inspect(client, Some(&created_id), FileSource::State)?))
}

fn run_artboard(
    cli: &Cli,
    client: &mut McpClient,
    file_id: Option<&str>,
    name: &str,
    size: ArtboardSize,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<Option<Value>> {
    let catalog = ToolCatalog::load(client)?;
    catalog.require("create_artboard")?;
    let mut arguments = artboard_arguments(name, size, width, height);
    arguments = apply_file_id(arguments, "create_artboard", file_id, &catalog);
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

fn doctor_report(
    cli: &Cli,
    client: &mut McpClient,
    initialize_result: &Value,
    file_id: Option<&str>,
    file_source: FileSource,
) -> Result<Value> {
    let inspect = inspect(client, file_id, file_source).ok();
    Ok(doctor_output(
        cli,
        Some(initialize_result),
        inspect.as_ref(),
        file_id,
    ))
}

fn doctor_output(
    cli: &Cli,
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
    json!({
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "endpoint": cli.url,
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
    })
}

fn needs_sticky_file(command: &Command) -> bool {
    matches!(
        command,
        Command::Inspect
            | Command::Call { .. }
            | Command::Batch { .. }
            | Command::Html { .. }
            | Command::Tree { .. }
            | Command::New { .. }
            | Command::Artboard { .. }
            | Command::Doctor
            | Command::Screenshot { .. }
            | Command::Context { .. }
    )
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
    file_id_from_target(target)
}

fn file_id_from_target(target: &str) -> String {
    let trimmed = target.trim();
    let path = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if path.contains("/file/") || path.starts_with("http://") || path.starts_with("https://") {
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
                names: true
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
        assert!(matches!(
            Cli::try_parse_from([
                "paper",
                "open",
                "https://app.paper.design/file/file-1",
                "--page-id",
                "1-0"
            ])
            .unwrap()
            .command,
            Command::Open {
                file_id_or_url,
                page_id: Some(page_id)
            } if file_id_or_url == "https://app.paper.design/file/file-1" && page_id == "1-0"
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
            Command::New { name, open: true } if name == "Demo"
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
        assert_eq!(file_id_from_target("file-1"), "file-1");
    }

    #[test]
    fn settle_zero_skips_sleep() {
        let started = std::time::Instant::now();
        settle(0);
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
