use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::mcp::McpClient;
use crate::output::{extract_tree_text, paper_meta_file_id, payload_content};

pub trait PaperTools {
    fn list_tools(&mut self) -> Result<Vec<Value>>;
    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value>;
}

impl PaperTools for McpClient {
    fn list_tools(&mut self) -> Result<Vec<Value>> {
        McpClient::list_tools(self)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        McpClient::call_tool(self, name, arguments)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScreenshotTarget {
    NodeId(String),
    Selected,
    ActiveArtboard,
    Artboard(String),
}

pub fn capture_screenshot(
    tools: &mut impl PaperTools,
    target: ScreenshotTarget,
    file_id: Option<&str>,
    page_id: Option<&str>,
    scale: Option<f64>,
) -> Result<Value> {
    let (node_id, effective_file_id) = match target {
        ScreenshotTarget::NodeId(node_id) => {
            if let Some(file_id) = file_id {
                (node_id, Some(file_id.to_owned()))
            } else {
                let catalog = ToolCatalog::load(tools)?;
                let resolved = if catalog.requires_file_id("get_screenshot") {
                    Some(resolve_active_file_id(tools, &catalog)?)
                } else {
                    None
                };
                (node_id, resolved)
            }
        }
        target => {
            let catalog = ToolCatalog::load(tools)?;
            catalog.require("get_screenshot")?;
            let (node_id, mut resolved_file_id) =
                resolve_screenshot_target(tools, &catalog, target, file_id, page_id)?;
            if resolved_file_id.is_none() && catalog.requires_file_id("get_screenshot") {
                resolved_file_id = Some(resolve_active_file_id(tools, &catalog)?);
            }
            (node_id, resolved_file_id)
        }
    };

    let mut arguments = context_arguments(effective_file_id.as_deref(), None);
    arguments.insert("nodeId".into(), Value::String(node_id));
    if let Some(scale) = scale {
        arguments.insert("scale".into(), json!(scale));
    }
    tools.call_tool("get_screenshot", Value::Object(arguments))
}

pub fn read_context(
    tools: &mut impl PaperTools,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<PaperContext> {
    let catalog = ToolCatalog::load(tools)?;
    catalog.require("get_basic_info")?;
    catalog.require("get_selection")?;

    let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
    let basic_raw = tools.call_tool(
        "get_basic_info",
        Value::Object(context_arguments(file_id, basic_page_id)),
    )?;
    let selection_raw = tools.call_tool(
        "get_selection",
        Value::Object(context_arguments(file_id, None)),
    )?;
    let basic = BasicInfo::parse(&basic_raw)?;
    let selection = Selection::parse(&selection_raw)?;

    Ok(PaperContext {
        basic_raw,
        selection_raw,
        basic,
        selection,
    })
}

pub fn inspect(
    tools: &mut impl PaperTools,
    file_id: Option<&str>,
    page_id: Option<&str>,
    file_source: crate::state::FileSource,
) -> Result<Value> {
    let catalog = ToolCatalog::load(tools)?;
    let list_tool = catalog.file_list_tool()?;
    catalog.require("get_basic_info")?;

    let files = list_paper_files_with_tool(tools, list_tool)?;
    require_file_id_if_ambiguous(&files, file_id)?;

    if file_id.is_none() && catalog.requires_file_id("get_basic_info") {
        return Ok(inspect_output(
            false,
            files,
            None,
            None,
            file_id,
            file_source,
        ));
    }

    let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
    let basic = match call_basic_info(tools, file_id, basic_page_id) {
        Ok(basic) => basic,
        Err(error) if file_id.is_none() && is_no_file_open(&error) => {
            return Ok(inspect_output(
                false,
                files,
                None,
                None,
                file_id,
                file_source,
            ));
        }
        Err(error) => return Err(error),
    };
    let effective_file_id = file_id.or(basic.file_id.as_deref());
    let selection = if catalog.has_tool("get_selection") {
        call_selection(tools, effective_file_id)?
    } else {
        Selection {
            file_id: effective_file_id.map(str::to_owned),
            nodes: Vec::new(),
        }
    };
    Ok(inspect_output(
        true,
        files,
        Some(basic),
        Some(selection),
        file_id,
        file_source,
    ))
}

pub fn merge_file_id(mut arguments: Value, file_id: Option<&str>) -> Value {
    let Some(file_id) = file_id else {
        return arguments;
    };
    let Some(object) = arguments.as_object_mut() else {
        return arguments;
    };
    if !object.contains_key("fileId") {
        object.insert("fileId".into(), Value::String(file_id.to_owned()));
    }
    arguments
}

pub fn apply_file_id(
    arguments: Value,
    name: &str,
    file_id: Option<&str>,
    catalog: &ToolCatalog,
) -> Value {
    if file_id.is_some() && catalog.accepts_file_id(name) {
        merge_file_id(arguments, file_id)
    } else {
        arguments
    }
}

pub fn apply_page_id(
    mut arguments: Value,
    name: &str,
    page_id: Option<&str>,
    catalog: &ToolCatalog,
) -> Value {
    let Some(page_id) = page_id else {
        return arguments;
    };
    if !catalog.accepts_page_id(name) {
        return arguments;
    }
    let Some(object) = arguments.as_object_mut() else {
        return arguments;
    };
    if !object.contains_key("pageId") {
        object.insert("pageId".into(), Value::String(page_id.to_owned()));
    }
    arguments
}

/// Ensure a tool that requires `fileId` receives one. If `arguments` already
/// includes `fileId` or `file_id` is set, no extra tool call is made.
/// Otherwise, for Paper Desktop 0.5.19+ where most tools require `fileId`,
/// resolves the active open file's ID from Paper Desktop.
pub fn ensure_file_id(
    tools: &mut impl PaperTools,
    catalog: &ToolCatalog,
    name: &str,
    arguments: Value,
    file_id: Option<&str>,
) -> Result<(Value, Option<String>)> {
    if arguments
        .get("fileId")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
    {
        return Ok((arguments, None));
    }
    if let Some(id) = file_id {
        return Ok((
            apply_file_id(arguments, name, Some(id), catalog),
            Some(id.to_owned()),
        ));
    }
    if catalog.requires_file_id(name) {
        let active_id = resolve_active_file_id(tools, catalog)?;
        let arguments = apply_file_id(arguments, name, Some(&active_id), catalog);
        return Ok((arguments, Some(active_id)));
    }
    Ok((arguments, None))
}

pub fn resolve_active_file_id(
    tools: &mut impl PaperTools,
    catalog: &ToolCatalog,
) -> Result<String> {
    if catalog.has_tool("get_basic_info") {
        let basic = call_basic_info(tools, None, None)?;
        if let Some(id) = basic.file_id {
            return Ok(id);
        }
        if let Ok(list_tool) = catalog.file_list_tool()
            && let Ok(files) = list_paper_files_with_tool(tools, list_tool)
        {
            if let Some(id) = unique_active_or_open_file_id(&files) {
                return Ok(id);
            }
            if let Some(id) = unique_file_id_by_name(&files, &basic.file_name) {
                return Ok(id);
            }
        }
    } else if let Ok(list_tool) = catalog.file_list_tool() {
        let files = list_paper_files_with_tool(tools, list_tool)?;
        require_file_id_if_ambiguous(&files, None)?;
        if let Some(id) = unique_active_or_open_file_id(&files) {
            return Ok(id);
        }
    }

    bail!(
        "could not determine the active Paper file ID; pass --file-id <id> or run `paper use <id>`"
    )
}

pub fn is_workspace_tool(name: &str) -> bool {
    matches!(
        name,
        "list_resources"
            | "list_files"
            | "create_file"
            | "create_folder"
            | "rename_resource"
            | "archive_resources"
            | "unarchive_resources"
            | "move_resources"
            | "get_guide"
            | "open_file"
    )
}

pub fn file_id_from_url(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let path = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if let Some((_, rest)) = path.split_once("/file/") {
        let id = rest.split('/').next().unwrap_or("").trim();
        if !id.is_empty() {
            return Some(id.to_owned());
        }
    }
    None
}

pub fn is_no_file_open(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    text.contains("open a paper file")
        || text.contains("no paper file is open")
        || text.contains("no file is open")
        || text.contains("no active file")
}

pub fn with_file_open_hint<T>(tools: &mut impl PaperTools, result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if is_no_file_open(&error) {
            explain_no_file_open(tools, error)
        } else {
            error
        }
    })
}

pub fn explain_no_file_open(tools: &mut impl PaperTools, error: anyhow::Error) -> anyhow::Error {
    let tool = tool_name_from_error(&error);
    let files = list_paper_files(tools).ok();
    anyhow::anyhow!(no_file_open_message(&tool, files.as_deref()))
}

pub struct PaperContext {
    basic_raw: Value,
    selection_raw: Value,
    basic: BasicInfo,
    selection: Selection,
}

impl PaperContext {
    pub fn output(self, short: bool) -> Value {
        if !short {
            return json!({
                "basicInfo": self.basic_raw,
                "selection": self.selection_raw
            });
        }

        let artboards = self
            .basic
            .artboards
            .into_iter()
            .map(|artboard| {
                json!({
                    "name": artboard.name,
                    "width": artboard.width,
                    "height": artboard.height
                })
            })
            .collect::<Vec<_>>();
        let selected_nodes = self
            .selection
            .nodes
            .into_iter()
            .map(|node| Value::String(node.name))
            .collect::<Vec<_>>();
        let selected_node_count = selected_nodes.len();

        json!({
            "fileName": self.basic.file_name,
            "pageName": self.basic.page_name,
            "artboards": artboards,
            "selectedNodes": selected_nodes,
            "selectedNodeCount": selected_node_count
        })
    }
}

fn resolve_screenshot_target(
    tools: &mut impl PaperTools,
    catalog: &ToolCatalog,
    target: ScreenshotTarget,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<(String, Option<String>)> {
    match target {
        ScreenshotTarget::NodeId(node_id) => Ok((node_id, file_id.map(str::to_owned))),
        ScreenshotTarget::Selected => {
            catalog.require("get_selection")?;
            let selection = call_selection(tools, file_id)?;
            let effective_file_id = file_id.map(str::to_owned).or(selection.file_id);
            match selection.nodes.as_slice() {
                [] => bail!(
                    "no nodes are selected; select one node in Paper or use --active-artboard, --artboard <exact-name>, or a node ID"
                ),
                [node] => Ok((node.id.clone(), effective_file_id)),
                nodes => bail!(
                    "multiple nodes are selected ({}); select one node or use another screenshot target mode",
                    quoted_names(nodes.iter().map(|node| node.name.as_str()))
                ),
            }
        }
        ScreenshotTarget::ActiveArtboard => {
            catalog.require("get_selection")?;
            let selection = call_selection(tools, file_id)?;
            let selection_file_id = file_id.map(str::to_owned).or(selection.file_id);
            if let [node] = selection.nodes.as_slice()
                && let Some(artboard_id) = node.artboard_id.as_ref()
            {
                return Ok((artboard_id.clone(), selection_file_id));
            }

            catalog.require("get_basic_info")?;
            let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
            let basic = call_basic_info(tools, file_id, basic_page_id)?;
            let effective_file_id = selection_file_id.or(basic.file_id);
            match basic.artboards.as_slice() {
                [] => bail!("the active page contains no artboards"),
                [artboard] => Ok((artboard.id.clone(), effective_file_id)),
                artboards => bail!(
                    "the active page contains multiple artboards ({}); use --artboard \"<exact-name>\"",
                    quoted_names(artboards.iter().map(|artboard| artboard.name.as_str()))
                ),
            }
        }
        ScreenshotTarget::Artboard(name) => {
            let basic_page_id = page_id.filter(|_| catalog.accepts_page_id("get_basic_info"));
            resolve_node_with_file(tools, &name, file_id, basic_page_id)
        }
    }
}

fn call_selection(tools: &mut impl PaperTools, file_id: Option<&str>) -> Result<Selection> {
    let result = tools.call_tool(
        "get_selection",
        Value::Object(context_arguments(file_id, None)),
    )?;
    Selection::parse(&result)
}

fn call_basic_info(
    tools: &mut impl PaperTools,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<BasicInfo> {
    let result = tools.call_tool(
        "get_basic_info",
        Value::Object(context_arguments(file_id, page_id)),
    )?;
    BasicInfo::parse(&result)
}

fn context_arguments(file_id: Option<&str>, page_id: Option<&str>) -> Map<String, Value> {
    let mut arguments = Map::new();
    if let Some(file_id) = file_id {
        arguments.insert("fileId".into(), Value::String(file_id.to_owned()));
    }
    if let Some(page_id) = page_id {
        arguments.insert("pageId".into(), Value::String(page_id.to_owned()));
    }
    arguments
}

pub struct ToolCatalog {
    tools: HashMap<String, ToolInfo>,
}

struct ToolInfo {
    accepts_file_id: bool,
    accepts_page_id: bool,
    required: Vec<String>,
    properties: Vec<String>,
    read_only: Option<bool>,
    destructive: Option<bool>,
}

impl ToolCatalog {
    pub fn load(tools: &mut impl PaperTools) -> Result<Self> {
        let tools = tools
            .list_tools()
            .context("failed to read Paper's live tool catalog")?
            .into_iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?.to_owned();
                Some((
                    name,
                    ToolInfo {
                        accepts_file_id: tool_accepts_property(&tool, "fileId"),
                        accepts_page_id: tool_accepts_property(&tool, "pageId"),
                        required: tool_required(&tool),
                        properties: tool_properties(&tool),
                        read_only: tool_annotation(&tool, "readOnlyHint"),
                        destructive: tool_annotation(&tool, "destructiveHint"),
                    },
                ))
            })
            .collect();
        Ok(Self { tools })
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn file_list_tool(&self) -> Result<&'static str> {
        if self.has_tool("list_resources") {
            return Ok("list_resources");
        }
        if self.has_tool("list_files") {
            return Ok("list_files");
        }
        bail!(
            "Paper does not expose the required `list_resources` (or legacy `list_files`) tool; run `paper tools --names` and update Paper Desktop if needed"
        )
    }

    pub fn require(&self, name: &str) -> Result<()> {
        if self.tools.contains_key(name) {
            return Ok(());
        }
        bail!(
            "Paper does not expose the required `{name}` tool; run `paper tools --names` and update Paper Desktop if needed"
        )
    }

    pub fn accepts_file_id(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.accepts_file_id)
    }

    pub fn requires_file_id(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.required.iter().any(|key| key == "fileId"))
    }

    pub fn accepts_page_id(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.accepts_page_id)
    }

    pub fn required(&self, name: &str) -> &[String] {
        self.tools
            .get(name)
            .map(|tool| tool.required.as_slice())
            .unwrap_or(&[])
    }

    pub fn schemas(&self) -> Vec<Value> {
        let mut names = self.tools.keys().cloned().collect::<Vec<_>>();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let tool = &self.tools[&name];
                json!({
                    "name": name,
                    "required": tool.required,
                    "acceptsFileId": tool.accepts_file_id,
                    "acceptsPageId": tool.accepts_page_id,
                    "readOnlyHint": tool.read_only,
                    "destructiveHint": tool.destructive
                })
            })
            .collect()
    }

    pub fn has_property(&self, name: &str, property: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.properties.iter().any(|item| item == property))
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .and_then(|tool| tool.read_only)
            .unwrap_or(false)
    }
}

pub fn missing_required_arguments(
    catalog: &ToolCatalog,
    name: &str,
    arguments: &Value,
) -> Vec<String> {
    let Some(object) = arguments.as_object() else {
        return catalog.required(name).to_vec();
    };
    catalog
        .required(name)
        .iter()
        .filter(|key| !object.contains_key(key.as_str()))
        .cloned()
        .collect()
}

pub fn stick_open_file(tools: &mut impl PaperTools, file_id: &str) -> Result<()> {
    tools
        .call_tool("open_file", json!({ "fileId": file_id }))
        .with_context(|| format!("failed to open Paper file `{file_id}` in this session"))?;
    Ok(())
}

pub fn apply_resolved_node(
    mut arguments: Value,
    name: &str,
    node_id: &str,
    catalog: &ToolCatalog,
) -> Value {
    let Some(object) = arguments.as_object_mut() else {
        return arguments;
    };
    for key in ["nodeId", "targetNodeId"] {
        if catalog.has_property(name, key) && !object.contains_key(key) {
            object.insert(key.to_owned(), Value::String(node_id.to_owned()));
        }
    }
    arguments
}

#[cfg(test)]
pub fn resolve_node(
    tools: &mut impl PaperTools,
    target: &str,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<String> {
    resolve_node_with_file(tools, target, file_id, page_id).map(|(node_id, _)| node_id)
}

pub fn resolve_node_with_file(
    tools: &mut impl PaperTools,
    target: &str,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<(String, Option<String>)> {
    let basic = call_basic_info(tools, file_id, page_id)?;
    let effective_file_id = file_id.map(str::to_owned).or_else(|| basic.file_id.clone());
    let artboard_matches = basic
        .artboards
        .iter()
        .filter(|artboard| artboard.name == target)
        .collect::<Vec<_>>();
    match artboard_matches.as_slice() {
        [artboard] => return Ok((artboard.id.clone(), effective_file_id)),
        [] => {}
        _ => bail!(
            "multiple artboards are named {target:?}; rename the duplicates or use a raw node ID"
        ),
    }

    if let Some(root) = tree_search_root(&basic, tools, effective_file_id.as_deref())? {
        let layers = named_layers(tools, &root, effective_file_id.as_deref())?;
        let layer_matches = layers
            .iter()
            .filter(|(name, _)| name == target)
            .collect::<Vec<_>>();
        match layer_matches.as_slice() {
            [(_, id)] => return Ok(((*id).clone(), effective_file_id)),
            [] => {}
            matches => {
                let names = quoted_names(matches.iter().map(|(name, _)| name.as_str()));
                bail!("multiple nodes are named {target:?} ({names}); use a raw node ID")
            }
        }
    }

    Ok((target.to_owned(), effective_file_id))
}

pub fn resolve_tree_root_with_file(
    tools: &mut impl PaperTools,
    target: Option<&str>,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<(String, Option<String>)> {
    if let Some(target) = target {
        return resolve_node_with_file(tools, target, file_id, page_id);
    }

    let basic = call_basic_info(tools, file_id, page_id)?;
    let effective_file_id = file_id.map(str::to_owned).or_else(|| basic.file_id.clone());
    match basic.artboards.as_slice() {
        [artboard] => Ok((artboard.id.clone(), effective_file_id)),
        artboards => {
            let selection = call_selection(tools, effective_file_id.as_deref())?;
            let effective_file_id = effective_file_id.or(selection.file_id);
            if let [node] = selection.nodes.as_slice() {
                return Ok((node.id.clone(), effective_file_id));
            }
            if artboards.is_empty() {
                bail!("the active page contains no artboards; pass a target name or node ID");
            }
            bail!(
                "multiple artboards are available ({}); pass a target name or node ID",
                quoted_names(artboards.iter().map(|artboard| artboard.name.as_str()))
            )
        }
    }
}

fn tree_search_root(
    basic: &BasicInfo,
    tools: &mut impl PaperTools,
    file_id: Option<&str>,
) -> Result<Option<String>> {
    if let [artboard] = basic.artboards.as_slice() {
        return Ok(Some(artboard.id.clone()));
    }
    let selection = call_selection(tools, file_id)?;
    match selection.nodes.as_slice() {
        [node] => Ok(Some(
            node.artboard_id.clone().unwrap_or_else(|| node.id.clone()),
        )),
        _ => Ok(None),
    }
}

fn named_layers(
    tools: &mut impl PaperTools,
    node_id: &str,
    file_id: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut arguments = context_arguments(file_id, None);
    arguments.insert("nodeId".into(), Value::String(node_id.to_owned()));
    let result = match tools.call_tool("get_tree_summary", Value::Object(arguments)) {
        Ok(result) => result,
        Err(_) => return Ok(Vec::new()),
    };
    Ok(parse_tree_names(&tree_summary_text(&result)))
}

fn tree_summary_text(result: &Value) -> String {
    extract_tree_text(result).unwrap_or_default()
}

pub fn parse_tree_names(text: &str) -> Vec<(String, String)> {
    text.lines().filter_map(parse_tree_line).collect()
}

fn parse_tree_line(line: &str) -> Option<(String, String)> {
    let (name, after_name) = quoted_name_with_rest(line)?;
    let id = node_id_in_line(after_name).or_else(|| node_id_in_line(line))?;
    Some((name, id))
}

fn quoted_name_with_rest(line: &str) -> Option<(String, &str)> {
    let start = line.find('"')?;
    let rest = &line[start + 1..];
    let end = rest.find('"')?;
    let name = &rest[..end];
    if name.is_empty() {
        None
    } else {
        Some((name.to_owned(), &rest[end + 1..]))
    }
}

fn node_id_in_line(line: &str) -> Option<String> {
    for (open, close) in [('(', ')'), ('[', ']')] {
        let mut rest = line;
        while let Some(start) = rest.find(open) {
            let after_open = &rest[start + 1..];
            let Some(end) = after_open.find(close) else {
                break;
            };
            let candidate = after_open[..end].trim();
            if looks_like_node_id(candidate) {
                return Some(candidate.to_owned());
            }
            rest = &after_open[end + 1..];
        }
    }
    line.split_whitespace()
        .rev()
        .find(|token| looks_like_node_id(token))
        .map(str::to_owned)
}

fn looks_like_node_id(value: &str) -> bool {
    let mut parts = value.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    let rest = parts.collect::<Vec<_>>();
    !rest.is_empty()
        && !first.is_empty()
        && first.chars().all(|ch| ch.is_ascii_alphanumeric())
        && rest
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_alphanumeric()))
}

fn tool_accepts_property(tool: &Value, property: &str) -> bool {
    tool.get("inputSchema")
        .and_then(|schema| schema.get("properties"))
        .and_then(|properties| properties.get(property))
        .is_some()
}

fn tool_required(tool: &Value) -> Vec<String> {
    tool.get("inputSchema")
        .and_then(|schema| schema.get("required"))
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn tool_properties(tool: &Value) -> Vec<String> {
    tool.get("inputSchema")
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default()
}

fn tool_annotation(tool: &Value, key: &str) -> Option<bool> {
    tool.get("annotations")
        .and_then(|annotations| annotations.get(key))
        .and_then(Value::as_bool)
}

fn list_paper_files(tools: &mut impl PaperTools) -> Result<Vec<PaperFile>> {
    let catalog = ToolCatalog::load(tools)?;
    let tool_name = catalog.file_list_tool()?;
    list_paper_files_with_tool(tools, tool_name)
}

fn list_paper_files_with_tool(
    tools: &mut impl PaperTools,
    tool_name: &str,
) -> Result<Vec<PaperFile>> {
    let result = tools.call_tool(tool_name, json!({ "limit": 50 }))?;
    let payload = tool_payload(&result, tool_name)?;
    let items = payload
        .get("resources")
        .or_else(|| payload.get("files"))
        .and_then(Value::as_array)
        .with_context(|| format!("{tool_name} response is missing resources/files"))?;
    items
        .iter()
        .filter(|item| {
            item.get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "file")
        })
        .map(|item| PaperFile::parse(item, tool_name))
        .collect()
}

fn require_file_id_if_ambiguous(files: &[PaperFile], file_id: Option<&str>) -> Result<()> {
    if file_id.is_some() {
        return Ok(());
    }
    let open = files
        .iter()
        .filter(|file| file.open == Some(true))
        .collect::<Vec<_>>();
    if open.len() > 1 {
        let active_count = open.iter().filter(|file| file.active == Some(true)).count();
        if active_count == 1 {
            return Ok(());
        }
        bail!(
            "multiple Paper files are open ({}); pass --file-id <id>",
            quoted_names(open.iter().map(|file| file.name.as_str()))
        );
    }
    Ok(())
}

fn unique_active_or_open_file_id(files: &[PaperFile]) -> Option<String> {
    let active = files
        .iter()
        .filter(|file| file.active == Some(true))
        .collect::<Vec<_>>();
    if let [file] = active.as_slice() {
        return Some(file.id.clone());
    }
    let open = files
        .iter()
        .filter(|file| file.open == Some(true))
        .collect::<Vec<_>>();
    if let [file] = open.as_slice() {
        return Some(file.id.clone());
    }
    None
}

fn inspect_output(
    file_open: bool,
    files: Vec<PaperFile>,
    basic: Option<BasicInfo>,
    selection: Option<Selection>,
    implied_file_id: Option<&str>,
    file_source: crate::state::FileSource,
) -> Value {
    let files_json = files.iter().map(PaperFile::to_json).collect::<Vec<_>>();
    if !file_open {
        let mut output = json!({
            "fileOpen": false,
            "fileSource": file_source.as_str(),
            "impliedFileId": implied_file_id,
            "hint": "No Paper file is open. Open one before calling design tools such as get_font_family_info.",
            "files": files_json
        });
        if let Some(file) = files.first() {
            output["open"] = json!(format!("paper open {}", file.id));
        }
        return output;
    }

    let basic = basic.expect("open inspect reports include basic info");
    let selection = selection.expect("open inspect reports include selection");
    let file_id = basic
        .file_id
        .clone()
        .or_else(|| selection.file_id.clone())
        .or_else(|| unique_file_id_by_name(&files, &basic.file_name));
    let artboards = basic
        .artboards
        .into_iter()
        .map(|artboard| {
            json!({
                "id": artboard.id,
                "name": artboard.name,
                "width": artboard.width,
                "height": artboard.height
            })
        })
        .collect::<Vec<_>>();
    let selected = selection
        .nodes
        .iter()
        .map(|node| {
            let mut value = json!({
                "id": node.id,
                "name": node.name
            });
            if let Some(artboard_id) = &node.artboard_id {
                value["artboardId"] = json!(artboard_id);
            }
            value
        })
        .collect::<Vec<_>>();
    let selected_count = selected.len();

    let mut page = json!({
        "id": basic.page_id,
        "name": basic.page_name
    });
    if let Some(root_node_id) = basic.root_node_id {
        page["rootNodeId"] = json!(root_node_id);
    }

    let mut output = json!({
        "fileOpen": true,
        "fileSource": file_source.as_str(),
        "impliedFileId": implied_file_id,
        "file": {
            "id": file_id,
            "name": basic.file_name
        },
        "page": page,
        "artboards": artboards,
        "selection": selected,
        "selectedCount": selected_count,
        "files": files_json
    });
    if !basic.pages.is_empty() {
        output["pages"] = Value::Array(basic.pages);
    }
    if !basic.font_families.is_empty() {
        output["fontFamilies"] = json!(basic.font_families);
    }
    if let Some(token_count) = basic.token_count {
        output["tokenCount"] = json!(token_count);
    }
    output
}

fn unique_file_id_by_name(files: &[PaperFile], name: &str) -> Option<String> {
    let matches = files
        .iter()
        .filter(|file| file.name == name)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [file] => Some(file.id.clone()),
        _ => None,
    }
}

struct PaperFile {
    id: String,
    name: String,
    open: Option<bool>,
    active: Option<bool>,
    archived: Option<bool>,
    draft: Option<bool>,
    parent_id: Option<String>,
}

impl PaperFile {
    fn parse(value: &Value, tool_name: &str) -> Result<Self> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .with_context(|| format!("{tool_name} returned a file without an ID"))?
            .to_owned();
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .with_context(|| format!("{tool_name} returned a file without a name"))?
            .to_owned();
        let open = value
            .get("isOpen")
            .or_else(|| value.get("open"))
            .and_then(Value::as_bool);
        let active = value.get("active").and_then(Value::as_bool);
        let archived = value.get("archived").and_then(Value::as_bool);
        let draft = value.get("draft").and_then(Value::as_bool);
        let parent_id = optional_id(value, "parentId");
        Ok(Self {
            id,
            name,
            open,
            active,
            archived,
            draft,
            parent_id,
        })
    }

    fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "name": self.name
        });
        if let Some(open) = self.open {
            value["open"] = json!(open);
        }
        if let Some(active) = self.active {
            value["active"] = json!(active);
        }
        if let Some(archived) = self.archived {
            value["archived"] = json!(archived);
        }
        if let Some(draft) = self.draft {
            value["draft"] = json!(draft);
        }
        if let Some(parent_id) = &self.parent_id {
            value["parentId"] = json!(parent_id);
        }
        value
    }
}

fn tool_name_from_error(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    if let Some(rest) = text.split("Paper tool `").nth(1)
        && let Some(name) = rest.split('`').next()
        && !name.is_empty()
    {
        return name.to_owned();
    }
    "this tool".to_owned()
}

fn no_file_open_message(tool: &str, files: Option<&[PaperFile]>) -> String {
    let mut message = format!(
        "no Paper file is open; `{tool}` cannot run until one is.\nOpen a file, then retry:"
    );
    match files {
        Some(files) if !files.is_empty() => {
            message.push_str(&format!("\n  paper open {}", files[0].id));
            message.push_str("\n  paper inspect");
            let recent = files
                .iter()
                .take(5)
                .map(|file| format!("{:?} ({})", file.name, file.id))
                .collect::<Vec<_>>()
                .join(", ");
            message.push_str(&format!("\nRecent files: {recent}"));
        }
        _ => {
            message.push_str("\n  paper inspect");
            message.push_str("\n  paper open <file-id>");
        }
    }
    message
}

struct Selection {
    file_id: Option<String>,
    nodes: Vec<SelectedNode>,
}

impl Selection {
    fn parse(result: &Value) -> Result<Self> {
        let payload = tool_payload(result, "get_selection")?;
        let nodes = payload
            .get("selectedNodes")
            .and_then(Value::as_array)
            .context("get_selection response is missing selectedNodes")?
            .iter()
            .map(SelectedNode::parse)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            file_id: paper_meta_file_id(result).or_else(|| optional_id(&payload, "fileId")),
            nodes,
        })
    }
}

struct SelectedNode {
    id: String,
    name: String,
    artboard_id: Option<String>,
}

impl SelectedNode {
    fn parse(value: &Value) -> Result<Self> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .context("get_selection returned a selected node without an ID")?
            .to_owned();
        let name = human_name(value, "Unnamed node");
        let artboard_id = value
            .get("artboardId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self {
            id,
            name,
            artboard_id,
        })
    }
}

struct BasicInfo {
    file_id: Option<String>,
    file_name: String,
    page_id: Option<String>,
    page_name: String,
    root_node_id: Option<String>,
    artboards: Vec<Artboard>,
    pages: Vec<Value>,
    font_families: Vec<String>,
    token_count: Option<usize>,
}

impl BasicInfo {
    fn parse(result: &Value) -> Result<Self> {
        let payload = tool_payload(result, "get_basic_info")?;
        let file_name = payload
            .get("fileName")
            .and_then(Value::as_str)
            .context("get_basic_info response is missing fileName")?
            .to_owned();
        let page_name = payload
            .get("pageName")
            .and_then(Value::as_str)
            .context("get_basic_info response is missing pageName")?
            .to_owned();
        let artboards = payload
            .get("artboards")
            .and_then(Value::as_array)
            .context("get_basic_info response is missing artboards")?
            .iter()
            .map(Artboard::parse)
            .collect::<Result<Vec<_>>>()?;
        let file_id = optional_id(&payload, "fileId")
            .or_else(|| paper_meta_file_id(result))
            .or_else(|| {
                payload
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(file_id_from_url)
            });
        let pages = payload
            .get("pages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let font_families = payload
            .get("fontFamilies")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let token_count = payload
            .pointer("/tokens/items")
            .and_then(Value::as_array)
            .map(Vec::len);
        Ok(Self {
            file_id,
            file_name,
            page_id: optional_id(&payload, "pageId"),
            page_name,
            root_node_id: optional_id(&payload, "rootNodeId"),
            artboards,
            pages,
            font_families,
            token_count,
        })
    }
}

fn optional_id(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

struct Artboard {
    id: String,
    name: String,
    width: Value,
    height: Value,
}

impl Artboard {
    fn parse(value: &Value) -> Result<Self> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .context("get_basic_info returned an artboard without an ID")?
            .to_owned();
        Ok(Self {
            id,
            name: human_name(value, "Unnamed artboard"),
            width: value.get("width").cloned().unwrap_or(Value::Null),
            height: value.get("height").cloned().unwrap_or(Value::Null),
        })
    }
}

fn human_name(value: &Value, fallback: &str) -> String {
    for key in ["name", "component"] {
        if let Some(name) = value.get(key).and_then(Value::as_str)
            && !name.trim().is_empty()
        {
            return name.to_owned();
        }
    }
    fallback.to_owned()
}

fn tool_payload(result: &Value, tool_name: &str) -> Result<Value> {
    if let Some(payload) = result.get("structuredContent") {
        return Ok(payload.clone());
    }

    let content = result
        .get("content")
        .and_then(Value::as_array)
        .with_context(|| format!("{tool_name} returned no MCP content"))?;
    for item in payload_content(content) {
        let Some(text) = item.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(payload) = serde_json::from_str(text) {
            return Ok(payload);
        }
    }
    bail!("{tool_name} returned no structured JSON content")
}

fn quoted_names<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct MockTools {
        available: Vec<&'static str>,
        responses: VecDeque<(&'static str, Value)>,
        calls: Vec<(String, Value)>,
        list_calls: usize,
    }

    impl MockTools {
        fn new(available: Vec<&'static str>, responses: Vec<(&'static str, Value)>) -> Self {
            Self {
                available,
                responses: responses.into(),
                calls: Vec::new(),
                list_calls: 0,
            }
        }
    }

    impl PaperTools for MockTools {
        fn list_tools(&mut self) -> Result<Vec<Value>> {
            self.list_calls += 1;
            Ok(self
                .available
                .iter()
                .map(|name| {
                    let mut tool = json!({ "name": name });
                    if *name == "write_html" {
                        tool["inputSchema"] = json!({
                            "properties": {
                                "html": { "type": "string" },
                                "targetNodeId": { "type": "string" },
                                "mode": { "type": "string" },
                                "fileId": { "type": "string" }
                            },
                            "required": ["html", "targetNodeId", "mode"]
                        });
                    } else if *name != "list_files"
                        && *name != "list_resources"
                        && *name != "get_guide"
                        && *name != "get_font_family_info"
                    {
                        let mut properties = json!({
                            "fileId": { "type": "string" },
                            "nodeId": { "type": "string" },
                            "targetNodeId": { "type": "string" }
                        });
                        if *name == "get_basic_info" || *name == "create_artboard" {
                            properties["pageId"] = json!({ "type": "string" });
                        }
                        tool["inputSchema"] = json!({
                            "properties": properties
                        });
                    }
                    tool
                })
                .collect())
        }

        fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
            self.calls.push((name.to_owned(), arguments));
            let Some((expected_name, response)) = self.responses.pop_front() else {
                bail!("unexpected call to {name}");
            };
            if expected_name != name {
                bail!("expected call to {expected_name}, got {name}");
            }
            if let Some(message) = response.get("__error").and_then(Value::as_str) {
                bail!("{message}");
            }
            Ok(response)
        }
    }

    fn tool_result(payload: Value) -> Value {
        json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&payload).unwrap()
            }]
        })
    }

    fn selection(nodes: Value) -> Value {
        let count = nodes.as_array().map_or(0, Vec::len);
        tool_result(json!({
            "selectedNodes": nodes,
            "count": count
        }))
    }

    fn basic_info(artboards: Value) -> Value {
        let artboard_count = artboards.as_array().map_or(0, Vec::len);
        tool_result(json!({
            "fileName": "Example file",
            "pageName": "Page 1",
            "artboards": artboards,
            "artboardCount": artboard_count
        }))
    }

    fn image_result() -> Value {
        json!({
            "content": [{
                "type": "image",
                "mimeType": "image/jpeg",
                "data": "/9j/2Q=="
            }]
        })
    }

    fn all_tools() -> Vec<&'static str> {
        vec!["get_selection", "get_basic_info", "get_screenshot"]
    }

    fn inspect_tools() -> Vec<&'static str> {
        vec![
            "list_files",
            "get_selection",
            "get_basic_info",
            "get_screenshot",
        ]
    }

    fn list_files_result(files: Value) -> Value {
        let count = files.as_array().map_or(0, Vec::len);
        tool_result(json!({
            "files": files,
            "count": count
        }))
    }

    #[test]
    fn positional_node_id_preserves_existing_screenshot_behavior() {
        let mut tools = MockTools::new(vec![], vec![("get_screenshot", image_result())]);

        capture_screenshot(
            &mut tools,
            ScreenshotTarget::NodeId("node-secret".into()),
            Some("file-1"),
            None,
            Some(2.0),
        )
        .unwrap();

        assert_eq!(tools.list_calls, 0);
        assert_eq!(
            tools.calls,
            vec![(
                "get_screenshot".into(),
                json!({"nodeId": "node-secret", "fileId": "file-1", "scale": 2.0})
            )]
        );
    }

    #[test]
    fn selected_resolves_exactly_one_node() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                (
                    "get_selection",
                    selection(json!([{
                        "id": "node-secret",
                        "name": "Search field",
                        "artboardId": "artboard-secret"
                    }])),
                ),
                ("get_screenshot", image_result()),
            ],
        );

        capture_screenshot(&mut tools, ScreenshotTarget::Selected, None, None, None).unwrap();

        assert_eq!(tools.calls[1].1["nodeId"], "node-secret");
    }

    #[test]
    fn selected_rejects_empty_selection() {
        let mut tools = MockTools::new(all_tools(), vec![("get_selection", selection(json!([])))]);
        let error = capture_screenshot(&mut tools, ScreenshotTarget::Selected, None, None, None)
            .unwrap_err();

        assert!(error.to_string().contains("no nodes are selected"));
        assert_eq!(tools.calls.len(), 1);
    }

    #[test]
    fn selected_rejects_multiple_nodes_without_exposing_ids() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![(
                "get_selection",
                selection(json!([
                    {"id": "secret-1", "name": "Header"},
                    {"id": "secret-2", "name": "Footer"}
                ])),
            )],
        );
        let error = capture_screenshot(&mut tools, ScreenshotTarget::Selected, None, None, None)
            .unwrap_err();
        let message = error.to_string();

        assert!(message.contains("\"Header\", \"Footer\""));
        assert!(!message.contains("secret-1"));
        assert!(!message.contains("secret-2"));
    }

    #[test]
    fn active_artboard_resolves_from_selected_child() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                (
                    "get_selection",
                    selection(json!([{
                        "id": "child-secret",
                        "name": "Title",
                        "artboardId": "artboard-secret"
                    }])),
                ),
                ("get_screenshot", image_result()),
            ],
        );

        capture_screenshot(
            &mut tools,
            ScreenshotTarget::ActiveArtboard,
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(tools.calls[1].1["nodeId"], "artboard-secret");
        assert!(!tools.calls.iter().any(|(name, _)| name == "get_basic_info"));
    }

    #[test]
    fn active_artboard_falls_back_to_only_artboard() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                ("get_selection", selection(json!([]))),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "artboard-secret",
                        "name": "Dashboard",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                ("get_screenshot", image_result()),
            ],
        );

        capture_screenshot(
            &mut tools,
            ScreenshotTarget::ActiveArtboard,
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(tools.calls[2].1["nodeId"], "artboard-secret");
    }

    #[test]
    fn active_artboard_rejects_ambiguous_artboards() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                ("get_selection", selection(json!([]))),
                (
                    "get_basic_info",
                    basic_info(json!([
                        {"id": "secret-1", "name": "Desktop", "width": 1440, "height": 900},
                        {"id": "secret-2", "name": "Mobile", "width": 390, "height": 844}
                    ])),
                ),
            ],
        );
        let error = capture_screenshot(
            &mut tools,
            ScreenshotTarget::ActiveArtboard,
            None,
            None,
            None,
        )
        .unwrap_err();
        let message = error.to_string();

        assert!(message.contains("\"Desktop\", \"Mobile\""));
        assert!(message.contains("--artboard"));
        assert!(!message.contains("secret-1"));
    }

    #[test]
    fn active_artboard_rejects_page_without_artboards() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                ("get_selection", selection(json!([]))),
                ("get_basic_info", basic_info(json!([]))),
            ],
        );
        let error = capture_screenshot(
            &mut tools,
            ScreenshotTarget::ActiveArtboard,
            None,
            None,
            None,
        )
        .unwrap_err();

        assert!(error.to_string().contains("contains no artboards"));
    }

    #[test]
    fn named_artboard_resolves_one_exact_match() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([
                        {"id": "desktop-secret", "name": "Dashboard — Desktop", "width": 1440, "height": 900},
                        {"id": "mobile-secret", "name": "Dashboard — Mobile", "width": 390, "height": 844}
                    ])),
                ),
                ("get_screenshot", image_result()),
            ],
        );

        capture_screenshot(
            &mut tools,
            ScreenshotTarget::Artboard("Dashboard — Desktop".into()),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(tools.calls[1].1["nodeId"], "desktop-secret");
    }

    #[test]
    fn named_artboard_falls_back_to_raw_id_when_no_match_exists() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([
                        {"id": "secret-1", "name": "Desktop", "width": 1440, "height": 900},
                        {"id": "secret-2", "name": "Mobile", "width": 390, "height": 844}
                    ])),
                ),
                ("get_selection", selection(json!([]))),
                ("get_screenshot", image_result()),
            ],
        );
        capture_screenshot(
            &mut tools,
            ScreenshotTarget::Artboard("Tablet".into()),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(tools.calls.last().unwrap().1["nodeId"], "Tablet");
    }

    #[test]
    fn named_artboard_rejects_duplicate_exact_names() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![(
                "get_basic_info",
                basic_info(json!([
                    {"id": "secret-1", "name": "Dashboard", "width": 1440, "height": 900},
                    {"id": "secret-2", "name": "Dashboard", "width": 390, "height": 844}
                ])),
            )],
        );
        let error = capture_screenshot(
            &mut tools,
            ScreenshotTarget::Artboard("Dashboard".into()),
            None,
            None,
            None,
        )
        .unwrap_err();

        assert!(error.to_string().contains("multiple artboards are named"));
        assert!(!error.to_string().contains("secret-1"));
    }

    #[test]
    fn file_id_is_propagated_to_every_required_tool_call() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                ("get_selection", selection(json!([]))),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "artboard-secret",
                        "name": "Dashboard",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                ("get_screenshot", image_result()),
            ],
        );

        capture_screenshot(
            &mut tools,
            ScreenshotTarget::ActiveArtboard,
            Some("file-1"),
            None,
            Some(1.0),
        )
        .unwrap();

        assert_eq!(tools.calls.len(), 3);
        for (_, arguments) in &tools.calls {
            assert_eq!(arguments["fileId"], "file-1");
        }
        assert_eq!(tools.calls[2].1["scale"], 1.0);
    }

    #[test]
    fn missing_required_tool_is_actionable() {
        let mut tools = MockTools::new(vec!["get_screenshot"], vec![]);
        let error = capture_screenshot(&mut tools, ScreenshotTarget::Selected, None, None, None)
            .unwrap_err();

        assert!(error.to_string().contains("required `get_selection` tool"));
        assert!(error.to_string().contains("paper tools --names"));
    }

    #[test]
    fn short_context_contains_names_and_dimensions_without_ids() {
        let mut tools = MockTools::new(
            all_tools(),
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "artboard-secret",
                        "name": "Dashboard — Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_selection",
                    selection(json!([{
                        "id": "node-secret",
                        "name": "Search field",
                        "artboardId": "artboard-secret"
                    }])),
                ),
            ],
        );

        let output = read_context(&mut tools, Some("file-1"), None)
            .unwrap()
            .output(true);
        let rendered = serde_json::to_string(&output).unwrap();

        assert_eq!(output["fileName"], "Example file");
        assert_eq!(output["pageName"], "Page 1");
        assert_eq!(output["artboards"][0]["name"], "Dashboard — Desktop");
        assert_eq!(output["artboards"][0]["width"], 1440);
        assert_eq!(output["selectedNodes"][0], "Search field");
        assert_eq!(output["selectedNodeCount"], 1);
        assert!(!rendered.contains("secret"));
        for (_, arguments) in &tools.calls {
            assert_eq!(arguments["fileId"], "file-1");
        }
    }

    #[test]
    fn inspect_includes_ids_and_resolves_file_id_from_name() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![
                (
                    "list_files",
                    list_files_result(json!([{
                        "id": "file-1",
                        "name": "Example file"
                    }])),
                ),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "artboard-1",
                        "name": "Dashboard — Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_selection",
                    selection(json!([{
                        "id": "node-1",
                        "name": "Search field",
                        "artboardId": "artboard-1"
                    }])),
                ),
            ],
        );

        let output = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap();

        assert_eq!(output["fileOpen"], true);
        assert_eq!(output["file"]["id"], "file-1");
        assert_eq!(output["file"]["name"], "Example file");
        assert_eq!(output["artboards"][0]["id"], "artboard-1");
        assert_eq!(output["selection"][0]["id"], "node-1");
        assert_eq!(output["selection"][0]["artboardId"], "artboard-1");
        assert_eq!(output["selectedCount"], 1);
        assert_eq!(output["files"][0]["id"], "file-1");
        assert_eq!(tools.calls[0].0, "list_files");
    }

    #[test]
    fn inspect_preserves_explicit_file_id_and_page_id() {
        let mut basic = basic_info(json!([{
            "id": "artboard-1",
            "name": "Desktop",
            "width": 1440,
            "height": 900
        }]));
        let payload: Value =
            serde_json::from_str(basic["content"][0]["text"].as_str().unwrap()).unwrap();
        let mut payload = payload;
        payload["fileId"] = json!("explicit-file");
        payload["pageId"] = json!("page-9");
        basic["content"][0]["text"] = json!(payload.to_string());

        let mut tools = MockTools::new(
            inspect_tools(),
            vec![
                (
                    "list_files",
                    list_files_result(json!([{
                        "id": "other-file",
                        "name": "Example file"
                    }])),
                ),
                ("get_basic_info", basic),
                ("get_selection", selection(json!([]))),
            ],
        );

        let output = inspect(
            &mut tools,
            Some("explicit-file"),
            Some("page-9"),
            crate::state::FileSource::Flag,
        )
        .unwrap();
        assert_eq!(output["file"]["id"], "explicit-file");
        assert_eq!(output["fileSource"], "flag");
        assert_eq!(output["impliedFileId"], "explicit-file");
        assert_eq!(output["page"]["id"], "page-9");
        assert_eq!(tools.calls[1].1["fileId"], "explicit-file");
        assert_eq!(tools.calls[1].1["pageId"], "page-9");
        assert_eq!(tools.calls[2].1["fileId"], "explicit-file");
    }

    #[test]
    fn inspect_reports_when_no_file_is_open() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![
                ("list_files", list_files_result(json!([]))),
                (
                    "get_basic_info",
                    json!({
                        "__error": "Paper tool `get_basic_info` failed: Open a Paper file to use this tool."
                    }),
                ),
            ],
        );

        let output = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap();
        assert_eq!(output["fileOpen"], false);
        assert_eq!(output["fileSource"], "none");
        assert!(output["impliedFileId"].is_null());
        assert!(
            output["hint"]
                .as_str()
                .unwrap()
                .contains("get_font_family_info")
        );
        assert!(output.get("open").is_none());
        assert_eq!(tools.calls.len(), 2);
    }

    #[test]
    fn inspect_closed_state_includes_open_example() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![
                (
                    "list_files",
                    list_files_result(json!([{
                        "id": "01M26FFCWR019QQK2BAW2RC1XB",
                        "name": "Mintlify.com — UI Kit"
                    }])),
                ),
                (
                    "get_basic_info",
                    json!({
                        "__error": "Paper tool `get_basic_info` failed: Open a Paper file to use this tool."
                    }),
                ),
            ],
        );

        let output = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap();
        assert_eq!(output["fileOpen"], false);
        assert_eq!(output["open"], "paper open 01M26FFCWR019QQK2BAW2RC1XB");
    }

    #[test]
    fn explain_no_file_open_lists_recent_files_and_open_command() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![(
                "list_files",
                list_files_result(json!([{
                    "id": "01M26FFCWR019QQK2BAW2RC1XB",
                    "name": "Mintlify.com — UI Kit"
                }])),
            )],
        );
        let error = anyhow::anyhow!(
            "Paper tool `get_font_family_info` failed: Open a Paper file to use this tool."
        );

        let message = explain_no_file_open(&mut tools, error).to_string();
        assert!(message.starts_with("no Paper file is open; `get_font_family_info` cannot run"));
        assert!(message.contains("paper open 01M26FFCWR019QQK2BAW2RC1XB"));
        assert!(message.contains("paper inspect"));
        assert!(message.contains("Mintlify.com — UI Kit"));
        assert_eq!(tools.calls[0].0, "list_files");
    }

    #[test]
    fn explain_no_file_open_falls_back_when_list_files_fails() {
        let mut tools = MockTools::new(vec!["get_font_family_info"], vec![]);
        let error = anyhow::anyhow!(
            "Paper tool `get_font_family_info` failed: Open a Paper file to use this tool."
        );

        let message = explain_no_file_open(&mut tools, error).to_string();
        assert!(message.contains("no Paper file is open"));
        assert!(message.contains("paper inspect"));
        assert!(message.contains("paper open <file-id>"));
        assert!(!message.contains("Recent files:"));
    }

    #[test]
    fn inspect_requires_file_id_when_multiple_files_are_open() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![(
                "list_files",
                list_files_result(json!([
                    {"id": "file-1", "name": "One", "isOpen": true},
                    {"id": "file-2", "name": "Two", "isOpen": true}
                ])),
            )],
        );

        let error = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("multiple Paper files are open"));
        assert!(message.contains("\"One\", \"Two\""));
        assert!(message.contains("--file-id"));
        assert_eq!(tools.calls.len(), 1);
    }

    #[test]
    fn inspect_ignores_recent_files_that_are_not_marked_open() {
        let mut tools = MockTools::new(
            inspect_tools(),
            vec![
                (
                    "list_files",
                    list_files_result(json!([
                        {"id": "file-1", "name": "Example file"},
                        {"id": "file-2", "name": "Recent other"}
                    ])),
                ),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "artboard-1",
                        "name": "Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                ("get_selection", selection(json!([]))),
            ],
        );

        let output = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap();
        assert_eq!(output["fileOpen"], true);
        assert_eq!(output["file"]["id"], "file-1");
    }

    #[test]
    fn apply_file_id_only_injects_when_the_tool_accepts_it() {
        let mut tools = MockTools::new(inspect_tools(), vec![]);
        let catalog = ToolCatalog::load(&mut tools).unwrap();

        assert_eq!(
            apply_file_id(json!({}), "get_basic_info", Some("file-1"), &catalog),
            json!({"fileId": "file-1"})
        );
        assert_eq!(
            apply_file_id(
                json!({"fileId": "already"}),
                "get_basic_info",
                Some("file-1"),
                &catalog
            ),
            json!({"fileId": "already"})
        );
        assert_eq!(
            apply_file_id(json!({}), "list_files", Some("file-1"), &catalog),
            json!({})
        );
    }

    #[test]
    fn schemas_summarize_live_catalog_without_full_schema() {
        let mut tools = MockTools::new(vec!["get_basic_info", "get_font_family_info"], vec![]);
        let catalog = ToolCatalog::load(&mut tools).unwrap();
        let schemas = catalog.schemas();
        assert_eq!(schemas[0]["name"], "get_basic_info");
        assert_eq!(schemas[0]["acceptsFileId"], true);
        assert_eq!(schemas[0]["acceptsPageId"], true);
        assert_eq!(schemas[1]["name"], "get_font_family_info");
        assert_eq!(schemas[1]["acceptsFileId"], false);
        assert_eq!(schemas[1]["acceptsPageId"], false);
        assert!(schemas[0].get("inputSchema").is_none());
    }

    #[test]
    fn missing_required_arguments_lists_absent_keys() {
        let mut tools = MockTools::new(vec!["write_html"], vec![]);
        let catalog = ToolCatalog::load(&mut tools).unwrap();
        assert_eq!(
            missing_required_arguments(&catalog, "write_html", &json!({})),
            vec!["html", "targetNodeId", "mode"]
        );
        assert!(
            missing_required_arguments(
                &catalog,
                "write_html",
                &json!({
                    "html": "<div></div>",
                    "targetNodeId": "1-0",
                    "mode": "insert-children"
                })
            )
            .is_empty()
        );
    }

    #[test]
    fn resolve_node_prefers_unique_artboard_then_unique_layer_then_raw_id() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_selection", "get_tree_summary"],
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Test — Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Test — Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_tree_summary",
                    json!({
                        "content": [{
                            "type": "text",
                            "text": "\"Test — Desktop\" (1-0)\n  \"Hero\" (1-1)\n  \"Footer\" (1-2)"
                        }]
                    }),
                ),
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Test — Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_tree_summary",
                    json!({
                        "content": [{
                            "type": "text",
                            "text": "\"Test — Desktop\" (1-0)\n  \"Hero\" (1-1)"
                        }]
                    }),
                ),
            ],
        );

        assert_eq!(
            resolve_node(&mut tools, "Test — Desktop", None, None).unwrap(),
            "1-0"
        );
        assert_eq!(resolve_node(&mut tools, "Hero", None, None).unwrap(), "1-1");
        assert_eq!(resolve_node(&mut tools, "H-9", None, None).unwrap(), "H-9");
    }

    #[test]
    fn resolve_node_rejects_ambiguous_layer_names() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_selection", "get_tree_summary"],
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Desktop",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "get_tree_summary",
                    json!({
                        "content": [{
                            "type": "text",
                            "text": "\"Hero\" (1-1)\n  \"Hero\" (1-2)"
                        }]
                    }),
                ),
            ],
        );
        let error = resolve_node(&mut tools, "Hero", None, None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("multiple nodes are named"));
        assert!(message.contains("\"Hero\""));
        assert!(!message.contains("1-1"));
    }

    #[test]
    fn resolve_tree_root_uses_the_only_artboard() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_selection"],
            vec![(
                "get_basic_info",
                basic_info(json!([{
                    "id": "1-0",
                    "name": "Desktop",
                    "width": 1440,
                    "height": 900
                }])),
            )],
        );
        assert_eq!(
            resolve_tree_root_with_file(&mut tools, None, None, None)
                .unwrap()
                .0,
            "1-0"
        );
    }

    #[test]
    fn parse_tree_names_reads_quoted_name_and_id() {
        assert_eq!(
            parse_tree_names("\"Hero\" (1-1)\n  \"Footer\" [2-0]"),
            vec![
                ("Hero".into(), "1-1".into()),
                ("Footer".into(), "2-0".into())
            ]
        );
    }

    #[test]
    fn parse_tree_names_prefers_node_id_over_trailing_text_preview() {
        let tree = concat!(
            "Frame \"Landing — Hero (Desktop)\" (DV-0) 1440×900\n",
            "  Text \"Headline\" (IH-0) 680×171 \"Design faster (opt-in) now\""
        );
        assert_eq!(
            parse_tree_names(tree),
            vec![
                ("Landing — Hero (Desktop)".into(), "DV-0".into()),
                ("Headline".into(), "IH-0".into())
            ]
        );
    }

    #[test]
    fn inspect_supports_paper_0519_list_resources_multi_tab_and_two_block_envelopes() {
        let mut tools = MockTools::new(
            vec![
                "list_resources",
                "get_basic_info",
                "get_selection",
                "get_screenshot",
            ],
            vec![
                (
                    "list_resources",
                    tool_result(json!({
                        "count": 4,
                        "resources": [
                            {"id": "file-bg", "name": "UI Kit", "type": "file", "open": true},
                            {"id": "file-active", "name": "Hangar", "type": "file", "open": true, "active": true, "parentId": "folder-1"},
                            {"id": "folder-1", "name": "Work", "type": "folder"},
                            {"id": "file-closed", "name": "Portfolio", "type": "file"}
                        ]
                    })),
                ),
                (
                    "get_basic_info",
                    json!({
                        "content": [
                            {"type": "text", "text": "{\"file\":{\"id\":\"file-active\",\"name\":\"Hangar\"},\"contentHash\":{\"tokens\":\"585f\"}}"},
                            {"type": "text", "text": json!({
                                "fileName": "Hangar",
                                "pageName": "Desktop",
                                "pageId": "p-4-0",
                                "url": "https://app.paper.design/file/file-active/p-4-0",
                                "rootNodeId": "root_node_p-4-0",
                                "artboards": [{"id": "MIC-1", "name": "Chat · Dark", "width": 1440, "height": 960}],
                                "pages": [
                                    {"type": "page", "id": "p-1-0", "name": "Cover", "isActive": false},
                                    {"type": "divider", "id": "p-8-0"},
                                    {"type": "page", "id": "p-4-0", "name": "Desktop", "isActive": true}
                                ],
                                "fontFamilies": ["Inter", "System Sans-Serif"],
                                "tokens": {"items": [{"name": "--color-ground", "value": "#0A0A0A"}]}
                            }).to_string()}
                        ]
                    }),
                ),
                (
                    "get_selection",
                    json!({
                        "content": [
                            {"type": "text", "text": "{\"file\":{\"id\":\"file-active\",\"name\":\"Hangar\"},\"contentHash\":{\"tokens\":\"585f\"}}"},
                            {"type": "text", "text": "{\"selectedNodes\":[],\"count\":0}"}
                        ]
                    }),
                ),
            ],
        );

        let output = inspect(&mut tools, None, None, crate::state::FileSource::None).unwrap();
        assert_eq!(output["fileOpen"], true);
        assert_eq!(output["file"]["id"], "file-active");
        assert_eq!(output["file"]["name"], "Hangar");
        assert_eq!(output["page"]["id"], "p-4-0");
        assert_eq!(output["page"]["rootNodeId"], "root_node_p-4-0");
        assert_eq!(output["pages"].as_array().unwrap().len(), 3);
        assert_eq!(
            output["fontFamilies"],
            json!(["Inter", "System Sans-Serif"])
        );
        assert_eq!(output["tokenCount"], 1);
        // Folder must be filtered out of files.
        assert_eq!(output["files"].as_array().unwrap().len(), 3);
        assert_eq!(output["files"][1]["active"], true);
        assert_eq!(output["files"][1]["parentId"], "folder-1");
        assert_eq!(tools.calls[0].0, "list_resources");
    }

    #[test]
    fn ensure_file_id_auto_resolves_required_file_id_from_active_tab() {
        struct RequiredFileIdMock {
            calls: Vec<(String, Value)>,
            responses: VecDeque<(&'static str, Value)>,
        }
        impl PaperTools for RequiredFileIdMock {
            fn list_tools(&mut self) -> Result<Vec<Value>> {
                Ok(vec![
                    json!({
                        "name": "get_basic_info",
                        "inputSchema": {
                            "properties": { "fileId": {"type": "string"}, "pageId": {"type": "string"} },
                            "required": []
                        }
                    }),
                    json!({
                        "name": "get_node_info",
                        "inputSchema": {
                            "properties": { "fileId": {"type": "string"}, "nodeId": {"type": "string"} },
                            "required": ["nodeId", "fileId"]
                        }
                    }),
                ])
            }
            fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
                self.calls.push((name.to_owned(), arguments));
                let (expected, response) = self.responses.pop_front().unwrap();
                assert_eq!(expected, name);
                Ok(response)
            }
        }

        let mut tools = RequiredFileIdMock {
            calls: Vec::new(),
            responses: VecDeque::from([(
                "get_basic_info",
                json!({
                    "content": [
                        {"type": "text", "text": "{\"file\":{\"id\":\"active-1\",\"name\":\"Demo\"}}"},
                        {"type": "text", "text": "{\"fileName\":\"Demo\",\"pageName\":\"Page 1\",\"artboards\":[]}"}
                    ]
                }),
            )]),
        };
        let catalog = ToolCatalog::load(&mut tools).unwrap();
        let (args, resolved) = ensure_file_id(
            &mut tools,
            &catalog,
            "get_node_info",
            json!({"nodeId": "DV-0"}),
            None,
        )
        .unwrap();
        assert_eq!(resolved.as_deref(), Some("active-1"));
        assert_eq!(args["fileId"], "active-1");
        assert_eq!(args["nodeId"], "DV-0");
    }

    #[test]
    fn resolve_node_passes_discovered_file_id_to_get_tree_summary() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_tree_summary"],
            vec![
                (
                    "get_basic_info",
                    json!({
                        "content": [
                            {"type": "text", "text": "{\"file\":{\"id\":\"active-1\",\"name\":\"Demo\"}}"},
                            {"type": "text", "text": "{\"fileName\":\"Demo\",\"pageName\":\"Page 1\",\"artboards\":[{\"id\":\"DV-0\",\"name\":\"Desktop\",\"width\":1440,\"height\":900}]}"}
                        ]
                    }),
                ),
                (
                    "get_tree_summary",
                    json!({
                        "content": [
                            {"type": "text", "text": "{\"file\":{\"id\":\"active-1\",\"name\":\"Demo\"}}"},
                            {"type": "text", "text": "{\"summary\":\"Frame \\\"Desktop\\\" (DV-0) 1440×900\\n  Frame \\\"Hero\\\" (IG-0) 1312×654\",\"nodeId\":\"DV-0\",\"depth\":3}"}
                        ]
                    }),
                ),
            ],
        );

        let (node_id, resolved_file) =
            resolve_node_with_file(&mut tools, "Hero", None, None).unwrap();
        assert_eq!(node_id, "IG-0");
        assert_eq!(resolved_file.as_deref(), Some("active-1"));
        assert_eq!(tools.calls[1].0, "get_tree_summary");
        assert_eq!(tools.calls[1].1["fileId"], "active-1");
    }

    #[test]
    fn file_id_from_url_handles_file_and_page_routes() {
        assert_eq!(
            file_id_from_url("https://app.paper.design/file/01M6BR6DTBVP6CMWX8PS7859SD/p-1-0")
                .as_deref(),
            Some("01M6BR6DTBVP6CMWX8PS7859SD")
        );
        assert_eq!(
            file_id_from_url("/file/01M6BR6DTBVP6CMWX8PS7859SD/p-4-0?foo=1").as_deref(),
            Some("01M6BR6DTBVP6CMWX8PS7859SD")
        );
        assert_eq!(
            file_id_from_url("https://app.paper.design/file/file-1").as_deref(),
            Some("file-1")
        );
        assert_eq!(file_id_from_url("bare-id"), None);
    }
}
