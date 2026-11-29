use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::context::{
    PaperTools, ToolCatalog, apply_page_id, ensure_file_id, explain_no_file_open, is_no_file_open,
    is_workspace_tool, resolve_node_with_file, stick_open_file,
};
use crate::errors;
use crate::html::{base_dir_for_path, emit_preflight, prepare_html, working_dir};
use crate::output::{PreparedOutput, prepare_tool_output};

pub struct BatchOutcome {
    pub output: Value,
    pub error: Option<anyhow::Error>,
}

#[derive(Debug)]
struct BatchStep {
    name: String,
    arguments: Value,
    output: Option<PathBuf>,
    force: bool,
    html_file: Option<PathBuf>,
}

pub fn run_batch(
    tools: &mut impl PaperTools,
    payload: Value,
    file_id: Option<&str>,
    page_id: Option<&str>,
    dry_run: bool,
) -> Result<BatchOutcome> {
    let (defaults, steps) = parse_batch(payload)?;
    let catalog = ToolCatalog::load(tools)?;
    let mut results = Vec::new();
    let mut unwrapped = Vec::new();
    let mut prepared = Vec::new();
    let mut resolved_file_id = file_id.map(str::to_owned);
    let mut sticky_opened = false;

    for (index, mut step) in steps.into_iter().enumerate() {
        step = merge_defaults(&defaults, step);
        catalog.require(&step.name)?;
        let mut html_base_dir = working_dir();
        if let Some(path) = step.html_file.take() {
            html_base_dir = base_dir_for_path(&path);
            let html = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read HTML from {}", path.display()))?;
            insert_string_argument(&mut step.arguments, "html", html);
        }
        let target_page_id = step
            .arguments
            .get("pageId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| page_id.map(str::to_owned));
        let basic_page_id = target_page_id
            .as_deref()
            .filter(|_| catalog.accepts_page_id("get_basic_info"));
        if let Some(discovered) = resolve_into_targets(
            tools,
            &mut step.arguments,
            resolved_file_id.as_deref(),
            basic_page_id,
        )? && resolved_file_id.is_none()
        {
            resolved_file_id = Some(discovered);
        }
        resolve_step_refs(&mut step.arguments, &unwrapped)?;
        preflight_step_html(&mut step.arguments, &html_base_dir);
        let (arguments, discovered) = ensure_file_id(
            tools,
            &catalog,
            &step.name,
            step.arguments,
            resolved_file_id.as_deref(),
        )?;
        if resolved_file_id.is_none() {
            resolved_file_id = discovered;
        }
        let arguments = apply_page_id(arguments, &step.name, page_id, &catalog);
        if dry_run {
            prepared.push(json!({
                "index": index,
                "name": step.name,
                "arguments": arguments,
                "output": step.output.as_ref().map(|path| path.display().to_string()),
                "force": step.force
            }));
            unwrapped.push(Value::Null);
            continue;
        }

        if !sticky_opened
            && let Some(id) = resolved_file_id.as_deref()
            && !is_workspace_tool(&step.name)
            && !catalog.accepts_file_id(&step.name)
            && catalog.has_tool("open_file")
        {
            stick_open_file(tools, id)?;
            sticky_opened = true;
        }

        match tools.call_tool(&step.name, arguments) {
            Ok(result) => match render_step_result(result, step.output.as_deref(), step.force) {
                Ok(result) => {
                    unwrapped.push(result.clone());
                    results.push(step_result(index, &step.name, true, result, None));
                }
                Err(error) => {
                    let error = rewrite_no_file_open(tools, error);
                    results.push(step_result(
                        index,
                        &step.name,
                        false,
                        Value::Null,
                        Some(errors::to_json(&error)),
                    ));
                    return Ok(failed_batch(index, &step.name, results, error));
                }
            },
            Err(error) => {
                let error = rewrite_no_file_open(tools, error);
                results.push(step_result(
                    index,
                    &step.name,
                    false,
                    Value::Null,
                    Some(errors::to_json(&error)),
                ));
                return Ok(failed_batch(index, &step.name, results, error));
            }
        }
    }

    if dry_run {
        return Ok(BatchOutcome {
            output: json!({
                "dryRun": true,
                "steps": prepared
            }),
            error: None,
        });
    }

    Ok(BatchOutcome {
        output: json!({
            "ok": true,
            "results": results
        }),
        error: None,
    })
}

fn parse_batch(value: Value) -> Result<(Value, Vec<BatchStep>)> {
    match value {
        Value::Array(_) => Ok((json!({}), parse_steps(value)?)),
        Value::Object(object) => {
            if !object.contains_key("steps") {
                bail!("batch object must contain a steps array");
            }
            for key in object.keys() {
                if !matches!(key.as_str(), "defaults" | "steps") {
                    bail!(
                        "batch object has unknown field `{key}`; allowed fields are defaults, steps"
                    );
                }
            }
            let defaults = object.get("defaults").cloned().unwrap_or_else(|| json!({}));
            if !defaults.is_object() && !defaults.is_null() {
                bail!("batch defaults must be a JSON object");
            }
            let defaults = if defaults.is_null() {
                json!({})
            } else {
                defaults
            };
            let steps = object
                .get("steps")
                .cloned()
                .unwrap_or(Value::Array(Vec::new()));
            Ok((defaults, parse_steps(steps)?))
        }
        _ => bail!("batch arguments must be a JSON array of tool calls or an object with steps"),
    }
}

fn parse_steps(value: Value) -> Result<Vec<BatchStep>> {
    let Value::Array(items) = value else {
        bail!("batch arguments must be a JSON array of tool calls");
    };
    if items.is_empty() {
        bail!("batch requires at least one tool call");
    }
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| parse_step(index, item))
        .collect()
}

fn parse_step(index: usize, item: Value) -> Result<BatchStep> {
    let object = item
        .as_object()
        .with_context(|| format!("batch step {index} must be a JSON object"))?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "name" | "arguments" | "output" | "force" | "htmlFile" | "into"
        ) {
            bail!(
                "batch step {index} has unknown field `{key}`; allowed fields are name, arguments, output, force, htmlFile, into"
            );
        }
    }

    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .with_context(|| format!("batch step {index} is missing a tool name"))?
        .to_owned();
    let mut arguments = match object.get("arguments") {
        None => json!({}),
        Some(Value::Object(_)) => object["arguments"].clone(),
        Some(_) => bail!("batch step {index} arguments must be a JSON object"),
    };
    if let Some(into) = object.get("into").and_then(Value::as_str) {
        insert_string_argument(&mut arguments, "into", into.to_owned());
    }
    let output = match object.get("output") {
        None => None,
        Some(Value::String(path)) if !path.is_empty() => Some(PathBuf::from(path)),
        Some(_) => bail!("batch step {index} output must be a file path string"),
    };
    let force = match object.get("force") {
        None => false,
        Some(Value::Bool(force)) => *force,
        Some(_) => bail!("batch step {index} force must be a boolean"),
    };
    let html_file = match object.get("htmlFile") {
        None => None,
        Some(Value::String(path)) if !path.is_empty() => Some(PathBuf::from(path)),
        Some(_) => bail!("batch step {index} htmlFile must be a file path string"),
    };

    Ok(BatchStep {
        name,
        arguments,
        output,
        force,
        html_file,
    })
}

fn merge_defaults(defaults: &Value, mut step: BatchStep) -> BatchStep {
    let Some(defaults) = defaults.as_object() else {
        return step;
    };
    if let Some(name) = defaults.get("name").and_then(Value::as_str)
        && step.name.is_empty()
    {
        step.name = name.to_owned();
    }
    if step.output.is_none()
        && let Some(output) = defaults.get("output").and_then(Value::as_str)
    {
        step.output = Some(PathBuf::from(output));
    }
    if let Some(force) = defaults.get("force").and_then(Value::as_bool) {
        step.force |= force;
    }
    if step.html_file.is_none()
        && let Some(path) = defaults.get("htmlFile").and_then(Value::as_str)
    {
        step.html_file = Some(PathBuf::from(path));
    }
    if let Some(into) = defaults.get("into").and_then(Value::as_str) {
        let object = step.arguments.as_object();
        let missing = object.is_none_or(|object| {
            !object.contains_key("into") && !object.contains_key("targetNodeId")
        });
        if missing {
            insert_string_argument(&mut step.arguments, "into", into.to_owned());
        }
    }
    if let Some(default_arguments) = defaults.get("arguments").and_then(Value::as_object) {
        merge_objects(&mut step.arguments, default_arguments);
    }
    for (key, value) in defaults {
        if matches!(
            key.as_str(),
            "name" | "arguments" | "output" | "force" | "htmlFile" | "into" | "steps"
        ) {
            continue;
        }
        if let Some(object) = step.arguments.as_object_mut()
            && !object.contains_key(key)
        {
            object.insert(key.clone(), value.clone());
        }
    }
    step
}

fn merge_objects(target: &mut Value, defaults: &Map<String, Value>) {
    let Some(object) = target.as_object_mut() else {
        return;
    };
    for (key, value) in defaults {
        if !object.contains_key(key) {
            object.insert(key.clone(), value.clone());
        }
    }
}

/// Run HTML preflight on a step carrying an `html` string argument.
/// Steps without one pass through untouched.
fn preflight_step_html(arguments: &mut Value, base_dir: &std::path::Path) {
    let Some(html) = arguments
        .get("html")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let prepared = prepare_html(&html, base_dir);
    emit_preflight(&prepared);
    arguments["html"] = Value::String(prepared.html);
}

fn insert_string_argument(arguments: &mut Value, key: &str, value: String) {
    if !arguments.is_object() {
        *arguments = json!({});
    }
    if let Some(object) = arguments.as_object_mut()
        && !object.contains_key(key)
    {
        object.insert(key.to_owned(), Value::String(value));
    }
}

fn resolve_into_targets(
    tools: &mut impl PaperTools,
    arguments: &mut Value,
    file_id: Option<&str>,
    page_id: Option<&str>,
) -> Result<Option<String>> {
    let Some(object) = arguments.as_object_mut() else {
        return Ok(None);
    };
    if let Some(Value::String(into)) = object.remove("into") {
        if into.starts_with("$steps[") {
            if !object.contains_key("targetNodeId") {
                object.insert("targetNodeId".into(), Value::String(into));
            }
            return Ok(None);
        }
        let (resolved, discovered_file_id) =
            resolve_node_with_file(tools, &into, file_id, page_id)?;
        if !object.contains_key("targetNodeId") {
            object.insert("targetNodeId".into(), Value::String(resolved));
        }
        return Ok(discovered_file_id);
    } else if let Some(Value::String(target)) = object.get("targetNodeId").cloned() {
        if target.starts_with("$steps[") {
            return Ok(None);
        }
        let (resolved, discovered_file_id) =
            resolve_node_with_file(tools, &target, file_id, page_id)?;
        object.insert("targetNodeId".into(), Value::String(resolved));
        return Ok(discovered_file_id);
    }
    Ok(None)
}

fn resolve_step_refs(value: &mut Value, prior: &[Value]) -> Result<()> {
    match value {
        Value::String(text) => {
            if let Some(resolved) = lookup_step_ref(text, prior)? {
                *value = resolved;
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_step_refs(item, prior)?;
            }
        }
        Value::Object(object) => {
            for item in object.values_mut() {
                resolve_step_refs(item, prior)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn lookup_step_ref(text: &str, prior: &[Value]) -> Result<Option<Value>> {
    let Some(rest) = text.strip_prefix("$steps[") else {
        return Ok(None);
    };
    let close = rest
        .find(']')
        .context("INVALID_ARGS: $steps reference is missing a closing bracket")?;
    let index = rest[..close]
        .parse::<usize>()
        .context("INVALID_ARGS: $steps reference has a non-numeric index")?;
    if index >= prior.len() {
        bail!("$steps[{index}] references a missing prior step");
    }
    let pointer = &rest[close + 1..];
    if pointer.is_empty() {
        return Ok(Some(prior[index].clone()));
    }
    let pointer = if pointer.starts_with('/') {
        pointer.to_owned()
    } else if let Some(rest) = pointer.strip_prefix('.') {
        rest.split('.')
            .filter(|segment| !segment.is_empty())
            .map(|segment| format!("/{segment}"))
            .collect::<String>()
    } else {
        bail!("INVALID_ARGS: $steps[{index}] path must start with `/` or `.`");
    };
    prior[index]
        .pointer(&pointer)
        .cloned()
        .map(Some)
        .with_context(|| format!("$steps[{index}]{pointer} did not match the prior result"))
}

fn render_step_result(
    result: Value,
    output: Option<&std::path::Path>,
    force: bool,
) -> Result<Value> {
    match prepare_tool_output(result, false, output, force, false)? {
        PreparedOutput::Json(value) => Ok(value),
        PreparedOutput::Text(text) => Ok(json!(text)),
    }
}

fn step_result(index: usize, name: &str, ok: bool, result: Value, error: Option<Value>) -> Value {
    let mut value = json!({
        "index": index,
        "name": name,
        "ok": ok
    });
    if ok {
        value["result"] = result;
    }
    if let Some(error) = error {
        value["error"] = error;
    }
    value
}

fn failed_batch(
    index: usize,
    name: &str,
    results: Vec<Value>,
    error: anyhow::Error,
) -> BatchOutcome {
    BatchOutcome {
        output: json!({
            "ok": false,
            "failedStep": index,
            "results": results
        }),
        error: Some(error.context(format!("batch step {index} `{name}` failed"))),
    }
}

fn rewrite_no_file_open(tools: &mut impl PaperTools, error: anyhow::Error) -> anyhow::Error {
    if is_no_file_open(&error) {
        explain_no_file_open(tools, error)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;

    use tempfile::tempdir;

    struct MockTools {
        available: Vec<&'static str>,
        responses: VecDeque<(&'static str, Value)>,
        calls: Vec<(String, Value)>,
    }

    impl MockTools {
        fn new(available: Vec<&'static str>, responses: Vec<(&'static str, Value)>) -> Self {
            Self {
                available,
                responses: responses.into(),
                calls: Vec::new(),
            }
        }
    }

    impl PaperTools for MockTools {
        fn list_tools(&mut self) -> Result<Vec<Value>> {
            Ok(self
                .available
                .iter()
                .map(|name| {
                    let mut tool = json!({ "name": name });
                    if *name != "list_files" && *name != "get_font_family_info" {
                        tool["inputSchema"] = json!({
                            "properties": {
                                "fileId": { "type": "string" },
                                "nodeId": { "type": "string" },
                                "targetNodeId": { "type": "string" }
                            }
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

    fn text_result(payload: Value) -> Value {
        json!({
            "content": [{
                "type": "text",
                "text": payload.to_string()
            }]
        })
    }

    fn basic_info(artboards: Value) -> Value {
        text_result(json!({
            "fileName": "Example file",
            "pageName": "Page 1",
            "artboards": artboards,
            "artboardCount": artboards.as_array().map_or(0, Vec::len)
        }))
    }

    #[test]
    fn rejects_non_array_batch_payloads() {
        let Err(error) = parse_batch(json!({"name": "get_basic_info"})) else {
            panic!("expected a parse error");
        };
        assert!(error.to_string().contains("steps array"));
    }

    #[test]
    fn rejects_unknown_step_fields() {
        let Err(error) = parse_steps(json!([{"name": "get_basic_info", "tool": "nope"}])) else {
            panic!("expected a parse error");
        };
        assert!(error.to_string().contains("unknown field `tool`"));
    }

    #[test]
    fn runs_all_steps_in_one_session_and_injects_file_id() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_selection"],
            vec![
                ("get_basic_info", text_result(json!({"ok": true}))),
                ("get_selection", text_result(json!({"ok": true}))),
            ],
        );

        let outcome = run_batch(
            &mut tools,
            json!([
                {"name": "get_basic_info"},
                {"name": "get_selection", "arguments": {"includeHidden": false}}
            ]),
            Some("file-1"),
            None,
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        assert_eq!(outcome.output["results"][0]["ok"], true);
        assert_eq!(outcome.output["results"][1]["name"], "get_selection");
        assert!(outcome.error.is_none());
        assert_eq!(tools.calls[0].1["fileId"], "file-1");
        assert_eq!(tools.calls[1].1["fileId"], "file-1");
        assert_eq!(tools.calls[1].1["includeHidden"], false);
    }

    #[test]
    fn stops_after_the_first_failure_and_keeps_prior_results() {
        let mut tools = MockTools::new(
            vec!["get_basic_info", "get_node_info"],
            vec![
                ("get_basic_info", text_result(json!({"ok": true}))),
                (
                    "get_node_info",
                    json!({"__error": "Paper tool `get_node_info` failed: missing node"}),
                ),
            ],
        );

        let outcome = run_batch(
            &mut tools,
            json!([
                {"name": "get_basic_info"},
                {"name": "get_node_info", "arguments": {"nodeId": "1-2"}},
                {"name": "get_basic_info"}
            ]),
            None,
            None,
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], false);
        assert_eq!(outcome.output["failedStep"], 1);
        assert_eq!(outcome.output["results"].as_array().unwrap().len(), 2);
        assert_eq!(outcome.output["results"][0]["ok"], true);
        assert_eq!(outcome.output["results"][1]["ok"], false);
        assert!(outcome.error.unwrap().to_string().contains("batch step 1"));
        assert_eq!(tools.calls.len(), 2);
    }

    #[test]
    fn writes_a_single_image_for_a_step_output_path() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("shot.jpg");
        let mut tools = MockTools::new(
            vec!["get_screenshot"],
            vec![(
                "get_screenshot",
                json!({
                    "content": [{
                        "type": "image",
                        "mimeType": "image/jpeg",
                        "data": "/9j/2Q=="
                    }]
                }),
            )],
        );

        let outcome = run_batch(
            &mut tools,
            json!([{
                "name": "get_screenshot",
                "arguments": {"nodeId": "1-2"},
                "output": path.to_string_lossy()
            }]),
            None,
            None,
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        assert_eq!(
            outcome.output["results"][0]["result"]["path"],
            path.to_string_lossy().as_ref()
        );
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xd8, 0xff, 0xd9]);
    }

    #[test]
    fn batch_rewrites_no_file_open_errors_in_json() {
        let mut tools = MockTools::new(
            vec!["get_font_family_info", "list_files"],
            vec![
                (
                    "get_font_family_info",
                    json!({
                        "__error": "Paper tool `get_font_family_info` failed: Open a Paper file to use this tool."
                    }),
                ),
                (
                    "list_files",
                    json!({
                        "content": [{
                            "type": "text",
                            "text": "{\"files\":[{\"id\":\"file-1\",\"name\":\"Demo\"}],\"count\":1}"
                        }]
                    }),
                ),
            ],
        );

        let outcome = run_batch(
            &mut tools,
            json!([{
                "name": "get_font_family_info",
                "arguments": {"familyNames": ["Inter"]}
            }]),
            None,
            None,
            false,
        )
        .unwrap();

        let error = &outcome.output["results"][0]["error"];
        assert_eq!(error["code"], "NO_FILE_OPEN");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("no Paper file is open"));
        assert!(message.contains("paper open file-1"));
        assert!(message.contains("Demo"));
        assert_eq!(tools.calls[0].0, "get_font_family_info");
        assert_eq!(tools.calls[1].0, "list_files");
    }

    #[test]
    fn object_form_merges_defaults_html_file_and_step_refs() {
        let directory = tempdir().unwrap();
        let html_path = directory.path().join("hero.html");
        fs::write(&html_path, "<section>Hero</section>").unwrap();

        let mut tools = MockTools::new(
            vec!["get_basic_info", "write_html", "get_node_info"],
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Activity",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                (
                    "write_html",
                    text_result(json!({"nodes": [{"id": "9-9", "name": "Hero"}]})),
                ),
                ("get_node_info", text_result(json!({"ok": true}))),
            ],
        );

        let outcome = run_batch(
            &mut tools,
            json!({
                "defaults": {
                    "mode": "insert-children"
                },
                "steps": [
                    {
                        "name": "write_html",
                        "into": "Activity",
                        "htmlFile": html_path.to_string_lossy()
                    },
                    {
                        "name": "get_node_info",
                        "arguments": {"nodeId": "$steps[0]/nodes/0/id"}
                    }
                ]
            }),
            Some("file-1"),
            None,
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        assert_eq!(tools.calls[1].0, "write_html");
        assert_eq!(tools.calls[1].1["html"], "<section>Hero</section>");
        assert_eq!(tools.calls[1].1["targetNodeId"], "1-0");
        assert_eq!(tools.calls[1].1["mode"], "insert-children");
        assert_eq!(tools.calls[2].1["nodeId"], "9-9");
    }

    #[test]
    fn html_file_images_are_rewritten_relative_to_the_html_file() {
        let directory = tempdir().unwrap();
        let html_path = directory.path().join("hero.html");
        let asset_path = directory.path().join("photo.jpg");
        fs::write(&asset_path, b"fake-jpeg").unwrap();
        fs::write(&html_path, "<div><img src=\"photo.jpg\" /></div>").unwrap();

        let mut tools = MockTools::new(
            vec!["get_basic_info", "write_html"],
            vec![
                (
                    "get_basic_info",
                    basic_info(json!([{
                        "id": "1-0",
                        "name": "Activity",
                        "width": 1440,
                        "height": 900
                    }])),
                ),
                ("write_html", text_result(json!({"ok": true}))),
            ],
        );

        let outcome = run_batch(
            &mut tools,
            json!([{
                "name": "write_html",
                "into": "Activity",
                "htmlFile": html_path.to_string_lossy(),
                "arguments": {"mode": "insert-children"}
            }]),
            Some("file-1"),
            None,
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        let html = tools.calls[1].1["html"].as_str().unwrap();
        assert!(
            html.contains("paper-asset://"),
            "local img should be rewritten: {html}"
        );
        assert!(
            html.contains(&asset_path.to_string_lossy().replace('\\', "/")),
            "img should resolve against the html file: {html}"
        );
    }

    #[test]
    fn dry_run_does_not_call_step_tools() {
        let mut tools = MockTools::new(vec!["get_basic_info"], vec![]);
        let outcome = run_batch(
            &mut tools,
            json!([{"name": "get_basic_info", "arguments": {"includeHidden": true}}]),
            Some("file-1"),
            None,
            true,
        )
        .unwrap();

        assert_eq!(outcome.output["dryRun"], true);
        assert_eq!(outcome.output["steps"][0]["arguments"]["fileId"], "file-1");
        assert!(tools.calls.is_empty());
    }

    #[test]
    fn batch_handles_paper_0519_two_block_step_refs_and_required_file_id() {
        struct Paper0519Mock {
            calls: Vec<(String, Value)>,
            responses: VecDeque<(&'static str, Value)>,
        }
        impl PaperTools for Paper0519Mock {
            fn list_tools(&mut self) -> Result<Vec<Value>> {
                Ok(vec![
                    json!({
                        "name": "get_basic_info",
                        "inputSchema": {
                            "properties": {"fileId": {"type": "string"}, "pageId": {"type": "string"}},
                            "required": []
                        }
                    }),
                    json!({
                        "name": "create_artboard",
                        "inputSchema": {
                            "properties": {
                                "fileId": {"type": "string"},
                                "pageId": {"type": "string"},
                                "name": {"type": "string"},
                                "styles": {"type": "object"}
                            },
                            "required": ["name", "styles", "fileId"]
                        }
                    }),
                    json!({
                        "name": "write_html",
                        "inputSchema": {
                            "properties": {
                                "fileId": {"type": "string"},
                                "html": {"type": "string"},
                                "targetNodeId": {"type": "string"},
                                "mode": {"type": "string"}
                            },
                            "required": ["html", "targetNodeId", "mode", "fileId"]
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

        let meta =
            json!({"type": "text", "text": "{\"file\":{\"id\":\"active-1\",\"name\":\"Demo\"}}"});
        let mut tools = Paper0519Mock {
            calls: Vec::new(),
            responses: VecDeque::from([
                (
                    "get_basic_info",
                    json!({
                        "content": [
                            meta.clone(),
                            {"type": "text", "text": "{\"fileName\":\"Demo\",\"pageName\":\"Page 1\",\"artboards\":[]}"}
                        ]
                    }),
                ),
                (
                    "create_artboard",
                    json!({
                        "content": [
                            meta.clone(),
                            {"type": "text", "text": "{\"nodeId\":\"AB-1\",\"name\":\"Hero\"}"}
                        ]
                    }),
                ),
                (
                    "write_html",
                    json!({
                        "content": [
                            meta,
                            {"type": "text", "text": "{\"nodes\":[{\"id\":\"CD-1\",\"name\":\"Card\"}]}"}
                        ]
                    }),
                ),
            ]),
        };

        let outcome = run_batch(
            &mut tools,
            json!([
                {"name": "create_artboard", "arguments": {"name": "Hero", "styles": {"width": "1440px", "height": "900px"}}},
                {"name": "write_html", "arguments": {"targetNodeId": "$steps[0]/nodeId", "html": "<div>Hi</div>", "mode": "insert-children"}}
            ]),
            None,
            Some("p-2-0"),
            false,
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        assert_eq!(tools.calls[0].0, "get_basic_info");
        assert_eq!(tools.calls[1].0, "create_artboard");
        assert_eq!(tools.calls[1].1["fileId"], "active-1");
        assert_eq!(tools.calls[1].1["pageId"], "p-2-0");
        assert_eq!(tools.calls[2].0, "write_html");
        assert_eq!(tools.calls[2].1["fileId"], "active-1");
        assert_eq!(tools.calls[2].1["targetNodeId"], "AB-1");
        assert!(tools.calls[2].1.get("pageId").is_none());
    }
}
