use anyhow::Error;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    AuthRequired,
    NoFileOpen,
    InvalidArgs,
    UnknownTool,
    AmbiguousTarget,
    NotConnected,
    ToolFailed,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthRequired => "AUTH_REQUIRED",
            Self::NoFileOpen => "NO_FILE_OPEN",
            Self::InvalidArgs => "INVALID_ARGS",
            Self::UnknownTool => "UNKNOWN_TOOL",
            Self::AmbiguousTarget => "AMBIGUOUS_TARGET",
            Self::NotConnected => "NOT_CONNECTED",
            Self::ToolFailed => "TOOL_FAILED",
        }
    }
}

pub fn to_json(error: &Error) -> Value {
    let text = format!("{error:#}");
    let code = classify(&text);
    let tool = tool_name(&text);
    json!({
        "code": code.as_str(),
        "tool": tool,
        "message": text,
        "hint": hint(code, &text)
    })
}

pub fn print_stderr(error: &Error) {
    match serde_json::to_string(&to_json(error)) {
        Ok(payload) => eprintln!("{payload}"),
        Err(_) => eprintln!("error: {error:#}"),
    }
}

fn classify(text: &str) -> ErrorCode {
    let lower = text.to_ascii_lowercase();
    if lower.contains("authentication required")
        || text.contains("HTTP 401")
        || lower.contains("no token provided")
    {
        ErrorCode::AuthRequired
    } else if text.contains("failed to connect to Paper") || text.contains("could not reach") {
        ErrorCode::NotConnected
    } else if lower.contains("no paper file is open")
        || lower.contains("open a paper file")
        || lower.contains("no file is open")
        || lower.contains("no active file")
    {
        ErrorCode::NoFileOpen
    } else if text.contains("does not expose a tool named")
        || text.contains("does not expose the required")
    {
        ErrorCode::UnknownTool
    } else if text.contains("multiple")
        && (text.contains("artboard") || text.contains("node") || text.contains("files are open"))
    {
        ErrorCode::AmbiguousTarget
    } else if text.contains("invalid JSON")
        || text.contains("must be a JSON")
        || text.contains("INVALID_ARGS")
        || text.contains("missing required arguments")
        || (text.contains("missing")
            && (text.contains("required")
                || text.contains("tool name")
                || text.contains("familyNames")
                || text.contains("nodeId")))
    {
        ErrorCode::InvalidArgs
    } else {
        ErrorCode::ToolFailed
    }
}

fn tool_name(text: &str) -> Value {
    if let Some(rest) = text.split("Paper tool `").nth(1)
        && let Some(name) = rest.split('`').next()
        && !name.is_empty()
    {
        return json!(name);
    }
    if let Some(rest) = text.split("tool named `").nth(1)
        && let Some(name) = rest.split('`').next()
        && !name.is_empty()
    {
        return json!(name);
    }
    if let Some(rest) = text.split("; `").nth(1)
        && let Some(name) = rest.split('`').next()
        && !name.is_empty()
    {
        return json!(name);
    }
    Value::Null
}

fn hint(code: ErrorCode, text: &str) -> Value {
    match code {
        ErrorCode::AuthRequired => {
            json!("Run `paper login` to sign in to Paper's remote MCP server, then retry.")
        }
        ErrorCode::NoFileOpen => {
            if text.contains("paper open") {
                json!("Run the paper open command from this message, then retry.")
            } else {
                json!("Run `paper inspect` or `paper open <file-id>`, then retry.")
            }
        }
        ErrorCode::NotConnected => {
            json!(
                "Start Paper Desktop (or pass `--remote` after `paper login`), then retry `paper inspect`."
            )
        }
        ErrorCode::UnknownTool => {
            json!("Run `paper tools --names` and retry with a live tool name.")
        }
        ErrorCode::AmbiguousTarget => {
            json!("Pass a unique name, a raw node ID, or `--file-id` when several files are open.")
        }
        ErrorCode::InvalidArgs => {
            json!("Run `paper schema <tool>` and supply every required argument.")
        }
        ErrorCode::ToolFailed => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn classifies_no_file_open() {
        let error = anyhow!(
            "no Paper file is open; `get_font_family_info` cannot run until one is.\n  paper open file-1"
        );
        let payload = to_json(&error);
        assert_eq!(payload["code"], "NO_FILE_OPEN");
        assert_eq!(payload["tool"], "get_font_family_info");
        assert!(payload["hint"].as_str().unwrap().contains("paper open"));
    }

    #[test]
    fn classifies_not_connected() {
        let error = anyhow!("failed to connect to Paper Desktop");
        assert_eq!(to_json(&error)["code"], "NOT_CONNECTED");
    }

    #[test]
    fn classifies_unknown_tool() {
        let error = anyhow!("Paper does not expose a tool named `nope`");
        let payload = to_json(&error);
        assert_eq!(payload["code"], "UNKNOWN_TOOL");
        assert_eq!(payload["tool"], "nope");
    }

    #[test]
    fn classifies_invalid_args() {
        let error = anyhow!("INVALID_ARGS: `write_html` is missing required arguments: html");
        assert_eq!(to_json(&error)["code"], "INVALID_ARGS");
    }

    #[test]
    fn classifies_auth_required() {
        let error = anyhow!("failed to connect to Paper: authentication required (HTTP 401)");
        let payload = to_json(&error);
        assert_eq!(payload["code"], "AUTH_REQUIRED");
        assert!(payload["hint"].as_str().unwrap().contains("paper login"));
    }
}
