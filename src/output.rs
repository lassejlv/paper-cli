use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

#[derive(Debug)]
pub enum PreparedOutput {
    Json(Value),
    Text(String),
}

pub fn prepare_tool_output(
    result: Value,
    text: bool,
    output: Option<&Path>,
    force: bool,
    raw: bool,
) -> Result<PreparedOutput> {
    if text && output.is_some() {
        bail!("--text and --output cannot be used together");
    }

    if let Some(output) = output {
        let written = write_image(&result, output, force)?;
        return Ok(PreparedOutput::Json(json!({
            "path": written.path,
            "mimeType": written.mime_type,
            "bytes": written.bytes
        })));
    }

    if text {
        return Ok(PreparedOutput::Text(extract_text(&result)?));
    }

    let value = if raw {
        result
    } else {
        unwrap_tool_result(result)
    };
    Ok(PreparedOutput::Json(value))
}

pub fn unwrap_tool_result(result: Value) -> Value {
    if let Some(payload) = result.get("structuredContent") {
        return payload.clone();
    }

    let Some(content) = result.get("content").and_then(Value::as_array) else {
        return result;
    };
    let payload_items = payload_content(content);
    let has_non_text = payload_items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) != Some("text"));
    if has_non_text {
        return result;
    }
    let texts = payload_items
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>();
    if let [text] = texts.as_slice()
        && let Ok(payload) = serde_json::from_str::<Value>(text)
    {
        return payload;
    }
    result
}

/// Paper Desktop 0.5.19+ prepends a file-context metadata JSON block
/// (`{"file": {"id": ..., "name": ...}, "contentHash": ...}`) to every
/// file-scoped tool response. Return the slice of payload items without that
/// leading block when another content item follows it.
pub fn payload_content(content: &[Value]) -> &[Value] {
    if paper_meta_from_content(content).is_some() {
        &content[1..]
    } else {
        content
    }
}

/// Extract the file ID from Paper Desktop's leading file-context metadata
/// block, if present.
pub fn paper_meta_file_id(result: &Value) -> Option<String> {
    let content = result.get("content").and_then(Value::as_array)?;
    let meta = paper_meta_from_content(content)?;
    meta.pointer("/file/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn paper_meta_from_content(content: &[Value]) -> Option<Value> {
    if content.len() < 2 {
        return None;
    }
    let first = &content[0];
    if first.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let text = first.get("text").and_then(Value::as_str)?;
    let parsed: Value = serde_json::from_str(text).ok()?;
    is_paper_meta_block(&parsed).then_some(parsed)
}

fn is_paper_meta_block(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(file) = object.get("file").and_then(Value::as_object) else {
        return false;
    };
    if file
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        return false;
    }
    object
        .keys()
        .all(|key| matches!(key.as_str(), "file" | "contentHash"))
}

pub fn select_pointer(value: &Value, pointer: &str) -> Result<Value> {
    let pointer = if pointer.starts_with('/') {
        pointer.to_owned()
    } else {
        format!("/{pointer}")
    };
    value
        .pointer(&pointer)
        .cloned()
        .with_context(|| format!("JSON pointer `{pointer}` did not match the result"))
}

pub fn print_name_ids(value: &Value) -> Result<Value> {
    let mut pairs = serde_json::Map::new();
    collect_name_ids(value, &mut pairs);
    if pairs.is_empty() {
        bail!("no name/id pairs found in the result; omit --print ids");
    }
    Ok(Value::Object(pairs))
}

fn collect_name_ids(value: &Value, pairs: &mut serde_json::Map<String, Value>) {
    match value {
        Value::Array(items) => {
            for item in items {
                if let (Some(name), Some(id)) = (
                    item.get("name").and_then(Value::as_str),
                    item.get("id").and_then(Value::as_str),
                ) {
                    pairs.insert(name.to_owned(), json!(id));
                } else {
                    collect_name_ids(item, pairs);
                }
            }
        }
        Value::Object(object) => {
            for nested in object.values() {
                collect_name_ids(nested, pairs);
            }
        }
        _ => {}
    }
}

pub fn file_names_text(result: &Value) -> Result<String> {
    if let Some(files) = result
        .get("structuredContent")
        .and_then(|content| content.get("resources").or_else(|| content.get("files")))
        .and_then(Value::as_array)
    {
        return render_file_names(files);
    }

    let content = payload_content(content_array(result)?);
    for item in content {
        let Some(text) = item.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(files) = payload
            .get("resources")
            .or_else(|| payload.get("files"))
            .and_then(Value::as_array)
        {
            return render_file_names(files);
        }
    }

    bail!("file list response does not contain a resources or files array")
}

struct WrittenImage {
    path: String,
    mime_type: String,
    bytes: usize,
}

struct EncodedImage<'a> {
    data: &'a str,
    mime_type: &'a str,
}

fn write_image(result: &Value, requested_path: &Path, force: bool) -> Result<WrittenImage> {
    let image = extract_single_image(result)?;
    let mime_type = normalize_mime_type(image.mime_type);
    let output_path = resolve_output_path(requested_path, &mime_type)?;
    let bytes = STANDARD
        .decode(image.data)
        .context("Paper returned invalid base64 image data")?;

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create output directory {}",
                parent.to_string_lossy()
            )
        })?;
    }

    let mut options = OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }

    let mut file = match options.open(&output_path) {
        Ok(file) => file,
        Err(error) if !force && error.kind() == ErrorKind::AlreadyExists => {
            bail!(
                "output file {} already exists; pass --force to overwrite it",
                output_path.display()
            )
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to open output file {}", output_path.display()));
        }
    };
    file.write_all(&bytes)
        .with_context(|| format!("failed to write image to {}", output_path.display()))?;

    Ok(WrittenImage {
        path: output_path.to_string_lossy().into_owned(),
        mime_type,
        bytes: bytes.len(),
    })
}

fn extract_single_image(result: &Value) -> Result<EncodedImage<'_>> {
    let content = content_array(result)?;
    let image_items = content
        .iter()
        .filter(|item| {
            item.get("type").and_then(Value::as_str) == Some("image")
                || embedded_resource_mime(item).is_some_and(is_image_mime)
        })
        .collect::<Vec<_>>();

    match image_items.len() {
        0 => bail!(
            "tool response contains no writable image; omit --output to inspect structured JSON"
        ),
        1 => {}
        count => bail!(
            "tool response contains {count} images; --output requires exactly one writable image"
        ),
    }

    let item = image_items[0];
    if item.get("type").and_then(Value::as_str) == Some("image") {
        let data = item
            .get("data")
            .and_then(Value::as_str)
            .context("image content is missing base64 data")?;
        let mime_type = item
            .get("mimeType")
            .and_then(Value::as_str)
            .context("image content is missing a MIME type")?;
        if !is_image_mime(mime_type) {
            bail!("image content has incompatible MIME type `{mime_type}`");
        }
        return Ok(EncodedImage { data, mime_type });
    }

    let resource = item
        .get("resource")
        .and_then(Value::as_object)
        .context("embedded image resource is malformed")?;
    let data = resource
        .get("blob")
        .and_then(Value::as_str)
        .context("embedded image resource is missing base64 data")?;
    let mime_type = resource
        .get("mimeType")
        .and_then(Value::as_str)
        .context("embedded image resource is missing a MIME type")?;
    Ok(EncodedImage { data, mime_type })
}

pub fn extract_text(result: &Value) -> Result<String> {
    let content = payload_content(content_array(result)?);
    let non_text_types = content
        .iter()
        .filter_map(|item| {
            let content_type = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            (content_type != "text").then_some(content_type)
        })
        .collect::<Vec<_>>();

    if !non_text_types.is_empty() {
        let kinds = non_text_types.join(", ");
        bail!(
            "tool returned non-text MCP content ({kinds}); omit --text for structured JSON or use --output <path> to write a single image"
        );
    }

    let mut output = String::new();
    for item in content {
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .context("Paper returned text content without a text value")?;
        output.push_str(text);
        if !text.ends_with('\n') {
            output.push('\n');
        }
    }

    if output.is_empty() {
        bail!("tool returned no text content; omit --text to see the full JSON");
    }
    Ok(output)
}

/// Extract a readable tree summary from `get_tree_summary`.
/// Paper Desktop 0.5.19+ wraps the indented tree in a JSON `{"summary": ...}`
/// payload after the file-context metadata block; older versions returned plain text.
pub fn extract_tree_text(result: &Value) -> Result<String> {
    if let Some(payload) = result.get("structuredContent") {
        if let Some(text) = payload.as_str() {
            return Ok(ensure_trailing_newline(text));
        }
        if let Some(text) = payload
            .get("summary")
            .or_else(|| payload.get("text"))
            .and_then(Value::as_str)
        {
            return Ok(ensure_trailing_newline(text));
        }
    }

    let unwrapped = unwrap_tool_result(result.clone());
    if let Some(summary) = unwrapped
        .get("summary")
        .or_else(|| unwrapped.get("text"))
        .and_then(Value::as_str)
    {
        return Ok(ensure_trailing_newline(summary));
    }

    extract_text(result)
}

fn ensure_trailing_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

fn content_array(result: &Value) -> Result<&Vec<Value>> {
    result
        .get("content")
        .and_then(Value::as_array)
        .context("tool result has no MCP content array; omit output options to see the full JSON")
}

fn embedded_resource_mime(item: &Value) -> Option<&str> {
    if item.get("type").and_then(Value::as_str) != Some("resource") {
        return None;
    }
    item.get("resource")?.get("mimeType")?.as_str()
}

fn is_image_mime(mime_type: &str) -> bool {
    normalize_mime_type(mime_type).starts_with("image/")
}

fn normalize_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase()
}

fn resolve_output_path(requested_path: &Path, mime_type: &str) -> Result<PathBuf> {
    let (preferred, compatible): (&str, &[&str]) = match mime_type {
        "image/jpeg" | "image/jpg" => ("jpg", &["jpg", "jpeg"]),
        "image/png" => ("png", &["png"]),
        "image/webp" => ("webp", &["webp"]),
        "image/gif" => ("gif", &["gif"]),
        "image/svg+xml" => ("svg", &["svg"]),
        "image/avif" => ("avif", &["avif"]),
        "image/tiff" => ("tiff", &["tif", "tiff"]),
        "image/bmp" => ("bmp", &["bmp"]),
        "image/x-icon" | "image/vnd.microsoft.icon" => ("ico", &["ico"]),
        _ => bail!("unsupported image MIME type `{mime_type}`"),
    };

    let Some(extension) = requested_path.extension() else {
        return Ok(requested_path.with_extension(preferred));
    };
    let extension = extension
        .to_str()
        .context("output file extension is not valid UTF-8")?
        .to_ascii_lowercase();
    if !compatible.contains(&extension.as_str()) {
        let corrected = requested_path.with_extension(preferred);
        eprintln!(
            "note: requested .{extension} but Paper returned `{mime_type}`; writing {} instead",
            corrected.display()
        );
        return Ok(corrected);
    }

    Ok(requested_path.to_owned())
}

fn render_file_names(files: &[Value]) -> Result<String> {
    let mut output = String::new();
    for file in files {
        if let Some(kind) = file.get("type").and_then(Value::as_str)
            && kind != "file"
        {
            continue;
        }
        let name = file
            .get("name")
            .and_then(Value::as_str)
            .context("file list returned a file without a name")?;
        output.push_str(name);
        output.push('\n');
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use tempfile::tempdir;

    const JPEG_DATA: &str = "/9j/2Q==";
    const PNG_DATA: &str = "iVBORw0KGgo=";

    fn image_result(mime_type: &str, data: &str) -> Value {
        json!({
            "content": [{
                "type": "image",
                "mimeType": mime_type,
                "data": data
            }]
        })
    }

    #[test]
    fn writes_jpeg_image_to_nested_directory() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("captures/shot.jpg");
        let prepared = prepare_tool_output(
            image_result("image/jpeg", JPEG_DATA),
            false,
            Some(&path),
            false,
            false,
        )
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xd8, 0xff, 0xd9]);
        let PreparedOutput::Json(metadata) = prepared else {
            panic!("expected JSON metadata");
        };
        assert_eq!(metadata["path"], path.to_string_lossy().as_ref());
        assert_eq!(metadata["mimeType"], "image/jpeg");
        assert_eq!(metadata["bytes"], 4);
    }

    #[test]
    fn writes_png_image_and_infers_extension() {
        let directory = tempdir().unwrap();
        let requested = directory.path().join("shot");
        let actual = directory.path().join("shot.png");
        prepare_tool_output(
            image_result("image/png", PNG_DATA),
            false,
            Some(&requested),
            false,
            false,
        )
        .unwrap();

        assert_eq!(
            fs::read(actual).unwrap(),
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        );
    }

    #[test]
    fn refuses_to_overwrite_without_force() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("shot.jpg");
        fs::write(&path, b"existing").unwrap();

        let error = prepare_tool_output(
            image_result("image/jpeg", JPEG_DATA),
            false,
            Some(&path),
            false,
            false,
        )
        .unwrap_err();

        assert!(error.to_string().contains("already exists"));
        assert_eq!(fs::read(path).unwrap(), b"existing");
    }

    #[test]
    fn overwrites_with_force() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("shot.jpg");
        fs::write(&path, b"existing").unwrap();

        prepare_tool_output(
            image_result("image/jpeg", JPEG_DATA),
            false,
            Some(&path),
            true,
            false,
        )
        .unwrap();

        assert_eq!(fs::read(path).unwrap(), [0xff, 0xd8, 0xff, 0xd9]);
    }

    #[test]
    fn rejects_text_for_image_content() {
        let error = prepare_tool_output(
            image_result("image/png", PNG_DATA),
            true,
            None,
            false,
            false,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("non-text MCP content (image)"));
        assert!(message.contains("--output <path>"));
    }

    #[test]
    fn rejects_text_for_embedded_resource_content() {
        let error = prepare_tool_output(
            json!({
                "content": [{
                    "type": "resource",
                    "resource": {
                        "uri": "paper://image",
                        "mimeType": "image/png",
                        "blob": PNG_DATA
                    }
                }]
            }),
            true,
            None,
            false,
            false,
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("non-text MCP content (resource)")
        );
    }

    #[test]
    fn rejects_output_when_no_image_exists() {
        let directory = tempdir().unwrap();
        let error = prepare_tool_output(
            json!({"content": [{"type": "text", "text": "hello"}]}),
            false,
            Some(&directory.path().join("shot.png")),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("no writable image"));
    }

    #[test]
    fn rejects_ambiguous_multiple_images() {
        let directory = tempdir().unwrap();
        let error = prepare_tool_output(
            json!({
                "content": [
                    {"type": "image", "mimeType": "image/png", "data": PNG_DATA},
                    {"type": "image", "mimeType": "image/jpeg", "data": JPEG_DATA}
                ]
            }),
            false,
            Some(&directory.path().join("shot.png")),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("2 images"));
        assert!(error.to_string().contains("exactly one"));
    }

    #[test]
    fn preserves_json_without_output_options() {
        let result = image_result("image/png", PNG_DATA);
        let PreparedOutput::Json(actual) =
            prepare_tool_output(result.clone(), false, None, false, false).unwrap()
        else {
            panic!("expected JSON output");
        };
        assert_eq!(actual, result);
    }

    #[test]
    fn corrects_extension_on_mime_mismatch() {
        let directory = tempdir().unwrap();
        let requested = directory.path().join("shot.jpg");
        let corrected = directory.path().join("shot.png");
        let prepared = prepare_tool_output(
            image_result("image/png", PNG_DATA),
            false,
            Some(&requested),
            false,
            false,
        )
        .unwrap();

        assert!(!requested.exists());
        assert_eq!(
            fs::read(&corrected).unwrap(),
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        );
        let PreparedOutput::Json(metadata) = prepared else {
            panic!("expected JSON metadata");
        };
        assert_eq!(metadata["path"], corrected.to_string_lossy().as_ref());
        assert_eq!(metadata["mimeType"], "image/png");
    }

    #[test]
    fn corrected_path_keeps_overwrite_protection() {
        let directory = tempdir().unwrap();
        let corrected = directory.path().join("shot.png");
        fs::write(&corrected, b"existing").unwrap();

        let error = prepare_tool_output(
            image_result("image/png", PNG_DATA),
            false,
            Some(&directory.path().join("shot.jpg")),
            false,
            false,
        )
        .unwrap_err();

        assert!(error.to_string().contains("already exists"));
        assert_eq!(fs::read(&corrected).unwrap(), b"existing");
    }

    #[test]
    fn file_names_are_rendered_one_per_line() {
        let result = json!({
            "content": [{
                "type": "text",
                "text": "{\"files\":[{\"id\":\"1\",\"name\":\"First file\"},{\"id\":\"2\",\"name\":\"Second file\"}]}"
            }]
        });
        assert_eq!(
            file_names_text(&result).unwrap(),
            "First file\nSecond file\n"
        );
    }

    #[test]
    fn unwraps_structured_content_by_default() {
        let result = json!({
            "content": [{"type": "text", "text": "ignore"}],
            "structuredContent": {"files": [{"name": "Demo"}]}
        });
        let PreparedOutput::Json(actual) =
            prepare_tool_output(result, false, None, false, false).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(actual["files"][0]["name"], "Demo");
    }

    #[test]
    fn unwraps_single_json_text_block() {
        let result = json!({
            "content": [{"type": "text", "text": "{\"count\": 2}"}]
        });
        let PreparedOutput::Json(actual) =
            prepare_tool_output(result, false, None, false, false).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(actual["count"], 2);
    }

    #[test]
    fn raw_preserves_the_mcp_envelope() {
        let result = json!({
            "content": [{"type": "text", "text": "{\"count\": 2}"}]
        });
        let PreparedOutput::Json(actual) =
            prepare_tool_output(result.clone(), false, None, false, true).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(actual, result);
    }

    #[test]
    fn print_ids_maps_name_to_id() {
        let value = json!({
            "nodes": [
                {"id": "1-0", "name": "Hero"},
                {"id": "2-0", "name": "Footer"}
            ]
        });
        assert_eq!(
            print_name_ids(&value).unwrap(),
            json!({"Hero": "1-0", "Footer": "2-0"})
        );
    }

    #[test]
    fn select_pointer_returns_a_subtree() {
        let value = json!({"nodes": [{"id": "1-0"}]});
        assert_eq!(
            select_pointer(&value, "/nodes").unwrap(),
            json!([{"id": "1-0"}])
        );
    }

    #[test]
    fn unwraps_paper_0519_two_block_json_and_extracts_meta_file_id() {
        let result = json!({
            "content": [
                {
                    "type": "text",
                    "text": "{\"file\":{\"id\":\"file-42\",\"name\":\"Demo\"},\"contentHash\":{\"tokens\":\"abc\"}}"
                },
                {
                    "type": "text",
                    "text": "{\"selectedNodes\":[],\"count\":0}"
                }
            ]
        });
        assert_eq!(paper_meta_file_id(&result).as_deref(), Some("file-42"));
        let unwrapped = unwrap_tool_result(result);
        assert_eq!(unwrapped, json!({"selectedNodes": [], "count": 0}));
    }

    #[test]
    fn extract_text_skips_paper_0519_metadata_block() {
        let result = json!({
            "content": [
                {
                    "type": "text",
                    "text": "{\"file\":{\"id\":\"file-42\",\"name\":\"Demo\"},\"contentHash\":{\"tokens\":\"abc\"}}"
                },
                {
                    "type": "text",
                    "text": ":root {\n  --color-ink: #111;\n}"
                }
            ]
        });
        assert_eq!(
            extract_text(&result).unwrap(),
            ":root {\n  --color-ink: #111;\n}\n"
        );
    }

    #[test]
    fn extract_tree_text_unwraps_summary_json_with_metadata_block() {
        let result = json!({
            "content": [
                {
                    "type": "text",
                    "text": "{\"file\":{\"id\":\"file-42\",\"name\":\"Demo\"}}"
                },
                {
                    "type": "text",
                    "text": "{\"summary\":\"Frame \\\"Hero\\\" (DV-0) 1440×900\\n  Text \\\"Title\\\" (IH-0)\",\"nodeId\":\"DV-0\",\"depth\":2}"
                }
            ]
        });
        assert_eq!(
            extract_tree_text(&result).unwrap(),
            "Frame \"Hero\" (DV-0) 1440×900\n  Text \"Title\" (IH-0)\n"
        );
    }

    #[test]
    fn writes_image_from_paper_0519_two_block_screenshot_response() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("shot.jpg");
        let result = json!({
            "content": [
                {
                    "type": "text",
                    "text": "{\"file\":{\"id\":\"file-42\",\"name\":\"Demo\"}}"
                },
                {
                    "type": "image",
                    "mimeType": "image/jpeg",
                    "data": JPEG_DATA
                }
            ]
        });
        let prepared =
            prepare_tool_output(result.clone(), false, Some(&path), false, false).unwrap();
        let PreparedOutput::Json(metadata) = prepared else {
            panic!("expected JSON metadata");
        };
        assert_eq!(metadata["mimeType"], "image/jpeg");
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xd8, 0xff, 0xd9]);

        // Without --output, raw image content is still preserved as JSON.
        let PreparedOutput::Json(raw_like) =
            prepare_tool_output(result.clone(), false, None, false, false).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(raw_like, result);

        // --text still rejects image payloads even when a metadata text block precedes them.
        let error = prepare_tool_output(result, true, None, false, false).unwrap_err();
        assert!(error.to_string().contains("non-text MCP content (image)"));
    }

    #[test]
    fn file_names_reads_list_resources_and_skips_folders() {
        let result = json!({
            "content": [{
                "type": "text",
                "text": "{\"resources\":[{\"id\":\"1\",\"name\":\"First file\",\"type\":\"file\"},{\"id\":\"f1\",\"name\":\"Work\",\"type\":\"folder\"},{\"id\":\"2\",\"name\":\"Second file\",\"type\":\"file\"}],\"count\":3}"
            }]
        });
        assert_eq!(
            file_names_text(&result).unwrap(),
            "First file\nSecond file\n"
        );
    }
}
