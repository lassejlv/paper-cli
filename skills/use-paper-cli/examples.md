# Paper CLI Examples

Replace values in angle brackets before running commands. For generic tools,
always run `paper schema <tool-name>` first and adapt the JSON to the live
schema. Prefer `inspect` / `use` / `html` / `tree` / `batch` over `@file` JSON.

## 1. Check connectivity and active context

Use `paper inspect` as the default first call. It returns connection details,
open/recent files, `fileSource`, and the current file, page, `pages`,
`fontFamilies`, artboards, and selection with IDs in one session:

```sh
paper inspect
paper use <file-id>
paper inspect --file-id <file-id> --page-id <page-id>
```

For Paper's hosted Remote MCP server (`https://mcp.paper.design`), sign in once
with `paper login` — the CLI remembers Remote MCP as the default endpoint until
you run `paper use --local` or `paper logout` (use `--local` or `--remote` to
override for a single command):

```sh
paper login
paper login --status
paper files
paper use <file-id>
paper inspect
```

Do not continue with a mutation if `fileOpen` is false or the reported file,
page, or selection is not the user's intended target. If `fileOpen` is false,
use the `open` field, `paper open <file-id>`, or `paper use <file-id>` and
inspect again. Call `get_font_family_info` before your first typographic styling
in a session, preferring families already listed in `inspect`. Keep node IDs
out of the user-facing reply.

`paper doctor` is the diagnostics dump (CLI version, endpoint, file state,
remote auth status, skill path). `paper status --short` remains a
connectivity-only health check. `paper context --short` is the human-facing
summary without raw node IDs.

## 2. List files and open one explicitly

List structured file data when IDs are needed:

```sh
paper files --limit 50
```

List names only for a quick interactive overview:

```sh
paper files --names
```

Open by file ID (also writes sticky state for later processes):

```sh
paper open <file-id>
paper use <file-id>
```

Open a specific page through a full URL:

```sh
paper open 'https://app.paper.design/file/<file-id>' --page-id <page-id>
```

Create a file or artboard:

```sh
paper new "Demo" --open
paper artboard "Desktop" --size desktop
```

Verify the new context:

```sh
paper inspect
paper tree
```

There is intentionally no fuzzy name matching. If two files have similar names,
inspect the structured list and choose an exact ID or URL.

## 3. Discover an unfamiliar tool

Search the live catalog:

```sh
paper tools --names
paper tools --schemas
```

Read a tool's exact schema:

```sh
paper schema find_nodes
```

Build arguments only after reading the schema. `--dry-run` prints what would be
sent:

```sh
paper --dry-run call find_nodes '{"query":"example"}'
```

If Paper rejects the arguments, do not keep guessing. Re-read the schema and
correct the JSON. Use `@file` only when `html` / `htmlFile` cannot carry the
payload.

## 4. Inspect one selected design surface

Start from `paper inspect` so you already have selection IDs. Prefer `paper
tree` and `paper batch` for the evidence pack so initialize and the Paper guide
run once:

```sh
paper tree
paper schema get_node_info
paper schema get_screenshot
paper --file-id <file-id> batch @/tmp/paper-evidence.json
```

Example `paper-evidence.json`:

```json
{
  "defaults": {},
  "steps": [
    {"name": "get_node_info", "arguments": {"nodeId": "<node-id>"}},
    {"name": "get_tree_summary", "arguments": {"nodeId": "<node-id>"}},
    {"name": "get_screenshot", "arguments": {"nodeId": "<node-id>", "scale": 1}, "output": "captures/selection.jpg"}
  ]
}
```

Replace the example fields with the live schema before running. If a step fails,
stdout still contains prior results with `"ok": false` on the failed step; do
not continue mutating from a partial pack.

Write HTML without shell JSON escaping:

```sh
paper html hero.html --into "Test — Desktop" --mode insert-children
```

Single-tool calls remain valid:

```sh
paper call get_node_info '{"nodeId":"<node-id>"}' --text
```

For tools with larger or evolving argument objects, use a file:

```sh
cat > /tmp/paper-styles.json <<'JSON'
{
  "replace": "with arguments from paper schema get_computed_styles"
}
JSON

paper call get_computed_styles @/tmp/paper-styles.json
```

Use hierarchy and computed styles for exact values. A screenshot is supporting
visual evidence, not the only source for dimensions, colors, or typography.

## 5. Capture a screenshot directly to disk

Generic tool workflow:

```sh
paper schema get_screenshot
paper call get_screenshot '{"nodeId":"<node-id>","scale":1}' \
  --output captures/current-state.jpg
```

Equivalent convenience command:

```sh
paper screenshot --active-artboard \
  --output captures/artboard.jpg \
  --scale 1

paper screenshot --selected \
  --output captures/selection.png

paper screenshot --artboard "Dashboard — Desktop" \
  --output captures/dashboard.jpg \
  --file-id <file-id>

paper screenshot <node-id> \
  --output captures/current-state.jpg
```

Supply exactly one of the positional node ID, `--selected`,
`--active-artboard`, or `--artboard`.

- Use `--selected` when one visible design node is selected.
- Use `--active-artboard` when the selection belongs to the desired artboard,
  or when the active page has only one artboard.
- Use `--artboard` when several artboards exist and the exact full name is
  known.
- Use a raw node ID for automation that already resolved a specific node, or
  for a node that is not naturally addressed by selection or artboard name.

The CLI does not guess when multiple nodes are selected, multiple artboards are
possible, or duplicate artboard names exist. It reports human-readable names
and asks for a narrower target.

The success response is concise JSON:

```json
{
  "bytes": 41509,
  "mimeType": "image/jpeg",
  "path": "captures/current-state.jpg"
}
```

If the expected format is unknown, omit the extension:

```sh
paper screenshot <node-id> --output captures/current-state
```

The CLI adds a supported extension from the returned MIME type. A mismatched
extension is corrected the same way (for example `shot.png` becomes `shot.jpg`
for JPEG data) with a stderr note — no trial and error needed.

To replace an existing capture only after confirming the path:

```sh
paper screenshot <node-id> \
  --output captures/current-state.jpg \
  --scale 1 \
  --force
```

Never combine `--text` and `--output`.

## 6. Preserve raw image JSON for automation

Omit output flags to keep the complete MCP result:

```sh
paper --compact call get_screenshot '{"nodeId":"<node-id>","scale":1}' \
  > /tmp/paper-screenshot.json
```

This intentionally preserves image base64 and annotations in structured JSON.
Do not use `--text`; image content is not terminal text.

## 7. Export an asset

Discover the current export schema:

```sh
paper schema export
```

Create an arguments file that exactly matches it:

```sh
cat > /tmp/paper-export.json <<'JSON'
{
  "replace": "with the live export arguments and destination"
}
JSON

paper call export @/tmp/paper-export.json
```

After export, verify the returned paths and inspect the actual files. Prefer SVG
for flat vector assets and an appropriately scaled raster format for
photographic or alpha-heavy content.

## 8. Make a targeted text or style edit

First verify the file and target:

```sh
paper call get_basic_info --text
paper call get_selection --text
paper call get_node_info '{"nodeId":"<node-id>"}' --text
```

Read the mutation schema:

```sh
paper schema set_text_content
paper schema update_styles
```

Create arguments from the live schema:

```sh
cat > /tmp/paper-edit.json <<'JSON'
{
  "replace": "with one focused update matching the live schema"
}
JSON

paper call <set_text_content-or-update_styles> @/tmp/paper-edit.json
```

Verify the result:

```sh
paper call get_node_info '{"nodeId":"<node-id>"}' --text
paper screenshot <verification-node-id> \
  --output captures/after-edit.jpg \
  --scale 1
```

Finish the editing lifecycle:

```sh
paper schema finish_working_on_nodes
paper call finish_working_on_nodes '{}'
```

Follow the live schema if it requires arguments.

## 9. Add a coherent visual group with HTML

Use this only when the user has authorized a design mutation.

```sh
paper call get_basic_info --text
paper call get_selection --text
paper schema write_html
```

Keep large markup out of the shell command:

```sh
cat > /tmp/paper-write-html.json <<'JSON'
{
  "replace": "with one visual group and the live write_html arguments"
}
JSON

paper call write_html @/tmp/paper-write-html.json
```

Then inspect returned nodes, capture the changed region, and call
`finish_working_on_nodes`. Do not add several unrelated page sections in one
`write_html` call.

### Embedding local images

Reference the file by path in the HTML; the CLI rewrites it to the
`paper-asset://` absolute URL Paper requires, resolved against the HTML file's
directory:

```html
<img src="assets/photo.jpg" style="width: 320px" layer-name="Photo" />
```

```sh
paper html /tmp/card/hero.html --into "Test — Desktop"
```

Remote `https://` URLs and `paper-gen://` URLs need no rewriting. Base64
data-URIs are materialized to a temp asset automatically, since Paper renders
them as 0×0 rects. Watch stderr for preflight warnings: empty `<span>`
elements are dropped by Paper, `<span>` with `display: block` is flattened
into the parent text (use `<div>`), and `display: grid`, `display: inline`,
`margin`, and `<table>` are unsupported.

## 10. Work with comments

Discover comment tools from the live catalog:

```sh
paper tools --names
paper schema list_comment_threads
```

List threads using arguments from the schema:

```sh
paper call list_comment_threads '<arguments-from-live-schema>'
```

Before changing a thread's status, inspect both the thread and the mutation
schema:

```sh
paper schema get_comment_thread
paper schema set_comment_thread_status
```

Do not resolve or reopen comments unless the user asked for that state change.

## 11. Handle an existing output file

The safe default refuses replacement:

```sh
paper screenshot <node-id> --output captures/review.jpg
```

Typical error:

```text
error: output file captures/review.jpg already exists; pass --force to overwrite it
```

Choose a new name when history matters:

```sh
paper screenshot <node-id> --output captures/review-2.jpg
```

Use `--force` only when the existing artifact is intentionally disposable:

```sh
paper screenshot <node-id> --output captures/review.jpg --force
```

## 12. Recover from common failures

### Paper is disconnected

```sh
paper status --short
```

Confirm Paper Desktop is running and a file is open. A disconnected short
status exits nonzero and reports null server/protocol details.

### A tool is unknown

```sh
paper tools --names
```

Use the live name; do not assume an old name still exists.

### Arguments are invalid

```sh
paper schema <tool-name>
```

Rebuild the JSON from that schema.

### `--text` rejects the response

Keep structured JSON:

```sh
paper call <tool-name> '<arguments>'
```

Or write one returned image:

```sh
paper call <tool-name> '<arguments>' --output <image-path>
```

### Multiple images were returned

Do not force them into one output file. Preserve the raw JSON and process each
image deliberately:

```sh
paper --compact call <tool-name> '<arguments>' > /tmp/paper-result.json
```

## 13. Final verification report

After completing the work, report:

```text
Paper file/page:
Target surface:
Read tools used:
Mutation tools used:
Verification performed:
Remaining uncertainty:
```

Describe nodes by their visible role or name. Do not expose raw node IDs in the
user-facing report.
