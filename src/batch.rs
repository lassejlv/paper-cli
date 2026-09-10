use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::context::{PaperTools, ToolCatalog, apply_file_id};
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
}

pub fn run_batch(
    tools: &mut impl PaperTools,
    steps: Value,
    file_id: Option<&str>,
) -> Result<BatchOutcome> {
    let steps = parse_steps(steps)?;
    let catalog = ToolCatalog::load(tools)?;
    let mut results = Vec::new();

    for (index, step) in steps.into_iter().enumerate() {
        catalog.require(&step.name)?;
        let arguments = apply_file_id(step.arguments, &step.name, file_id, &catalog);
        match tools.call_tool(&step.name, arguments) {
            Ok(result) => match render_step_result(result, step.output.as_deref(), step.force) {
                Ok(result) => results.push(step_result(index, &step.name, true, result, None)),
                Err(error) => {
                    results.push(step_result(
                        index,
                        &step.name,
                        false,
                        Value::Null,
                        Some(error.to_string()),
                    ));
                    return Ok(failed_batch(index, &step.name, results, error));
                }
            },
            Err(error) => {
                results.push(step_result(
                    index,
                    &step.name,
                    false,
                    Value::Null,
                    Some(error.to_string()),
                ));
                return Ok(failed_batch(index, &step.name, results, error));
            }
        }
    }

    Ok(BatchOutcome {
        output: json!({
            "ok": true,
            "results": results
        }),
        error: None,
    })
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
        if !matches!(key.as_str(), "name" | "arguments" | "output" | "force") {
            bail!(
                "batch step {index} has unknown field `{key}`; allowed fields are name, arguments, output, force"
            );
        }
    }

    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .with_context(|| format!("batch step {index} is missing a tool name"))?
        .to_owned();
    let arguments = match object.get("arguments") {
        None => json!({}),
        Some(Value::Object(_)) => object["arguments"].clone(),
        Some(_) => bail!("batch step {index} arguments must be a JSON object"),
    };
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

    Ok(BatchStep {
        name,
        arguments,
        output,
        force,
    })
}

fn render_step_result(
    result: Value,
    output: Option<&std::path::Path>,
    force: bool,
) -> Result<Value> {
    match prepare_tool_output(result, false, output, force)? {
        PreparedOutput::Json(value) => Ok(value),
        PreparedOutput::Text(text) => Ok(json!(text)),
    }
}

fn step_result(index: usize, name: &str, ok: bool, result: Value, error: Option<String>) -> Value {
    let mut value = json!({
        "index": index,
        "name": name,
        "ok": ok
    });
    if ok {
        value["result"] = result;
    }
    if let Some(error) = error {
        value["error"] = json!(error);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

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
                    if *name != "list_files" {
                        tool["inputSchema"] = json!({
                            "properties": { "fileId": { "type": "string" } }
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

    #[test]
    fn rejects_non_array_batch_payloads() {
        let Err(error) = parse_steps(json!({"name": "get_basic_info"})) else {
            panic!("expected a parse error");
        };
        assert!(error.to_string().contains("JSON array"));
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
        )
        .unwrap();

        assert_eq!(outcome.output["ok"], true);
        assert_eq!(
            outcome.output["results"][0]["result"]["path"],
            path.to_string_lossy().as_ref()
        );
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xd8, 0xff, 0xd9]);
    }
}
