# paper-cli

`paper-cli` gives terminal-based coding agents full access to the MCP server
inside [Paper Desktop](https://paper.design/) as well as Paper's hosted Remote
MCP server (`https://mcp.paper.design`). It is useful when an agent can run
shell commands but cannot connect to MCP servers itself.

The CLI does not hard-code a subset of Paper commands. It discovers the live
`tools/list` catalog and can invoke any tool Paper exposes, including tools added
by future Paper releases. Generic `request` and `notify` commands also expose
other MCP methods.

## Requirements

- **Local Paper Desktop** (default): Paper Desktop is running (serves MCP at
  `http://127.0.0.1:29979/mcp`) with a Paper file open.
- **Paper Remote MCP** (`--remote` / `https://mcp.paper.design`): sign in once
  with `paper login` (or supply `PAPER_TOKEN`). Paper Desktop does not need to
  be running.

## Install

Install the latest macOS or Linux binary:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://raw.githubusercontent.com/lassejlv/paper-cli/main/install.sh | sh
```

The installer detects Intel or ARM, verifies the release checksum, and installs
`paper` to `~/.local/bin`. Make sure that directory is on `PATH`. To choose
another install directory or pin a release, pass overrides to `sh`:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://raw.githubusercontent.com/lassejlv/paper-cli/main/install.sh |
  PAPER_INSTALL_DIR="$HOME/bin" PAPER_VERSION=v0.1.0 sh
```

Install the latest Windows binary from PowerShell:

```powershell
Invoke-RestMethod https://raw.githubusercontent.com/lassejlv/paper-cli/main/install.ps1 |
  Invoke-Expression
```

The PowerShell installer detects Intel or ARM, verifies the release checksum,
and installs `paper.exe` to `~\.local\bin`. Set `PAPER_INSTALL_DIR` or
`PAPER_VERSION` in the process environment before running it to choose another
directory or pin a release:

```powershell
$env:PAPER_INSTALL_DIR = "$HOME\bin"
$env:PAPER_VERSION = "v0.1.0"
Invoke-RestMethod https://raw.githubusercontent.com/lassejlv/paper-cli/main/install.ps1 |
  Invoke-Expression
```

To build and install from source instead, use a current stable Rust toolchain:

```sh
cargo install --git https://github.com/lassejlv/paper-cli --locked
```

Install the optional agent skill separately:

```sh
npx --yes skills add https://github.com/lassejlv/paper-cli
```

## Upgrade

Update both the globally installed `use-paper-cli` agent skill and the CLI:

```sh
paper upgrade
```

This command does not connect to Paper Desktop. It updates the skill with the
`skills` CLI, then runs the same checksum-verifying release installer shown
above in the directory containing the current `paper` executable. It requires
`npx`, internet access, and either a POSIX shell on macOS/Linux or Windows
PowerShell, but it does not require Cargo. Progress and subprocess diagnostics
go to stderr; successful stdout is concise JSON describing both components.

The skill must have been installed globally through `npx skills`. If either
prerequisite is missing, the command fails before changing either component.
On Windows, the command schedules the CLI installer to run immediately after
the current `paper.exe` exits, allowing the installer to replace the executable
without a file-lock conflict. The JSON result reports the CLI update as
scheduled; installer progress then appears in the same terminal.

## Remote MCP (`https://mcp.paper.design`)

Paper's hosted Remote MCP server requires OAuth sign-in first:

```sh
paper login
paper status --short
paper files
paper use 01M0YQM4F9KY2YBG2MFCP1J27Q
paper inspect
```

`paper login` discovers Paper's OAuth endpoints from `https://mcp.paper.design`,
registers a dynamic PKCE client, opens your browser to sign in (pass
`--no-browser` in headless environments to print only the URL), stores the
OAuth tokens in `$XDG_STATE_HOME/paper-cli/auth.json` (mode `0600` on Unix),
and remembers `https://mcp.paper.design` as the active endpoint in
`$XDG_STATE_HOME/paper-cli/active-endpoint`. Subsequent commands target Remote
MCP automatically with no extra flags. Expired access tokens refresh
automatically when a refresh token is present.

Switch between local Paper Desktop and Remote MCP, check auth status, or sign
out:

```sh
paper --local status --short   # override for one command
paper --remote status --short  # override for one command
paper use --local              # switch remembered default back to Paper Desktop
paper use --remote             # switch remembered default back to Remote MCP
paper login --status
paper logout                   # removes credentials and resets default to Paper Desktop
```

You can also set `PAPER_MCP_URL=https://mcp.paper.design` (and optionally
`PAPER_TOKEN` for non-interactive environments). Remote credentials are keyed
per endpoint and are never sent to local Paper Desktop.

## Check connectivity

Print Paper's complete initialization response:

```sh
paper status
paper --remote status
```

For a concise health check with only the endpoint, server, and protocol:

```sh
paper status --short
```

The short form emits JSON and exits nonzero if Paper cannot be reached or
requires authentication (`AUTH_REQUIRED`).

For agents, start with `inspect`, `use`, `html`, `tree`, and `batch`. Each
`paper` process is a new MCP session, so the CLI remembers the last file in
`$XDG_STATE_HOME/paper-cli/active-file` (override with `PAPER_STATE_DIR`).

```sh
paper inspect
paper use 01M0YQM4F9KY2YBG2MFCP1J27Q
paper html hero.html --into "Test — Desktop"
paper tree
paper batch @steps.json
```

`inspect` reports `fileSource` (`flag`, `env`, `state`, or `none`), the implied
file ID, the active file/page (plus `pages`, `fontFamilies`, `page.rootNodeId`,
and `tokenCount` when provided by Paper), artboards, selection, and open/recent
files. Resolve order is `--file-id` > `PAPER_FILE_ID` > the state file. `paper
open` writes that state after a successful open. `paper use --clear` forgets it.
The CLI does not guess a closed file when state is empty.

When multiple tabs are open in Paper Desktop and Paper marks one tab as
`active: true`, `inspect` targets that foreground tab automatically and lists
all open tabs in `files`. If multiple files are open with no unique active tab
and no file ID is resolved, `inspect` fails and lists the open file names. For
tools whose live schema requires `fileId` (Paper Desktop 0.5.19+), the CLI
automatically resolves the foreground active file's ID when no explicit or
remembered file ID is set. Pass `--page-id <id>` globally on page-scoped
commands (`inspect`, `context`, `artboard`, `html`, `tree`, `screenshot`,
`open`, `call`, `batch`) to work on another page without switching the user's
canvas.

Default tool output unwraps Paper's MCP envelope (`structuredContent`, or a
single JSON payload block — automatically stripping Paper 0.5.19's leading
file-context metadata block). Pass `--raw` for the full envelope. `--compact`
prints JSON on one line. The CLI does not wrap long lines; if a PTY wraps
output, use `--compact` or write large payloads to a file. `--select /pointer`
and `--print ids` (alias `--quiet`) trim unwrapped results for `call`, `html`,
and `batch`.

`paper context --short` remains the human-facing summary without raw node IDs:

```sh
paper context --short
paper context --short --file-id 01M0YQM4F9KY2YBG2MFCP1J27Q
```

Without `--short`, `paper context` preserves the raw `get_basic_info` and
`get_selection` MCP results as structured JSON.

## List and open files

List open and recently accessed Paper files and folders (`list_resources`, with
automatic fallback to legacy `list_files`):

```sh
paper files
paper files --limit 100
paper files --parent-id <folder-id>
paper files --include-archived
```

For an interactive name-only list of files (folders omitted):

```sh
paper files --names
```

Open a file by ID, route, or full Paper URL, optionally at a page:

```sh
paper open 01M0YQM4F9KY2YBG2MFCP1J27Q
paper open 'https://app.paper.design/file/01M0YQM4F9KY2YBG2MFCP1J27Q' --page-id p-1-0
paper use 01M0YQM4F9KY2YBG2MFCP1J27Q
```

`open` also remembers the file for later processes. `use` only updates that
memory and does not connect to Paper.

Create a file or artboard:

```sh
paper new "Demo" --open
paper new "Copy" --parent-id <folder-id> --clone-file-id <file-id>
paper artboard "Desktop" --size desktop
paper artboard "Phone" --size mobile --width 390 --height 844 --page-id p-2-0
```

Sizes are `desktop` (1440×900), `tablet` (768×1024), and `mobile` (390×844).
`--width` / `--height` override the preset. Dimensions are sent as whole-pixel
strings (`"390px"`), matching the live `create_artboard` schema.

## Write HTML and print trees

```sh
paper html hero.html --into "Test — Desktop" --mode insert-children
cat hero.html | paper html - --into Activity
paper tree
paper tree "Test — Desktop" --depth 3
```

`--into` and `tree` resolve an exact artboard name, then a unique exact layer
name, then a raw node ID. Duplicate names fail without guessing.

Before any `write_html` payload is sent (`paper html`, batch `htmlFile` /
inline `html`, or `paper call write_html`), the CLI runs an HTML preflight:

- Local `<img>` paths are rewritten to the `paper-asset://` absolute URLs
  Paper requires, resolved against the HTML file's directory (or the working
  directory for stdin and inline payloads). Missing files produce a warning.
- Base64 data-URI `<img>` sources — which Paper silently renders as 0×0
  rects — are materialized into a temp asset file and rewritten the same way.
- Remote `https://` URLs and `paper-gen://` URLs pass through untouched.
- Patterns Paper silently drops or flattens warn on stderr without failing:
  empty `<span>` elements, `<span>` with `display: block` (use `<div>`),
  `display: grid` / `display: inline`, `margin`, and `<table>`.

All preflight output goes to stderr; stdout stays machine-readable.

## Discover and call tools

Discover capabilities instead of guessing tool names or arguments:

```sh
paper tools --names
paper tools --schemas
paper schema get_node_info
paper schema get_screenshot
```

`paper tools --schemas` prints one JSON array of `name`, `required`,
`acceptsFileId`, `acceptsPageId`, `readOnlyHint`, and `destructiveHint` without
extra schema round trips.

Call any tool with an inline JSON object:

```sh
paper call get_basic_info
paper call get_selection
paper call get_node_info '{"nodeId":"1-2"}'
paper call get_screenshot '{"nodeId":"1-2"}' --output captures/screen.jpg
paper --dry-run call write_html '{"html":"<div></div>","targetNodeId":"1-0","mode":"insert-children"}'
```

Missing required arguments fail locally after `tools/list` (`INVALID_ARGS`).
`--dry-run` prints the arguments that would be sent (after file-id injection,
HTML reads, and name resolution) and does not call the tool.

Arguments can also come from a file or stdin. Prefer `paper html` for HTML so
the shell never JSON-escapes markup. `@file` remains a fallback for generic
`call` payloads:

```sh
paper call write_html @write-html.json
printf '%s' '{"nodeIds":["1-2"]}' | paper call get_computed_styles -
```

Run several tools in one MCP session so initialize and the Paper guide run
once. Fail-fast: later steps are skipped, stdout still includes results so far,
and the process exits nonzero.

```sh
paper batch @steps.json
paper --file-id 01M0YQM4F9KY2YBG2MFCP1J27Q batch '[
  {"name":"get_tree_summary","arguments":{"nodeId":"1-2"}},
  {"name":"get_screenshot","arguments":{"nodeId":"1-2"},"output":"captures/hero.jpg"}
]'
```

Array form still works. Object form is cheaper when several writes share a
target:

```json
{
  "defaults": { "mode": "insert-children" },
  "steps": [
    { "name": "write_html", "into": "Activity", "htmlFile": "hero.html" },
    { "name": "get_node_info", "arguments": { "nodeId": "$steps[0]/nodes/0/id" } }
  ]
}
```

Each step is an object with `name`, optional `arguments`, optional `output`
(decode exactly one image to that path), optional `force`, optional `htmlFile`,
and optional `into`. `defaults` merge under each step (step wins). `$steps[N]`
is a JSON pointer into a prior unwrapped result.

On failure, stderr is one JSON object with `code`, `tool`, `message`, and
`hint`. Codes include `AUTH_REQUIRED`, `NO_FILE_OPEN`, `INVALID_ARGS`,
`UNKNOWN_TOOL`, `AMBIGUOUS_TARGET`, `NOT_CONNECTED`, and `TOOL_FAILED`.

`paper doctor` prints CLI version, endpoint, connection, protocol, file state,
file counts, remote auth status (when using `--remote` or stored credentials),
and a best-effort skill path.

## Capture images

Decode a screenshot directly to disk through the generic `call` workflow:

```sh
paper call get_screenshot '{"nodeId":"1-2"}' --output captures/screenshot.jpg
```

The convenience command can resolve a human-friendly target before delegating
to that same live Paper tool and output path:

```sh
paper screenshot --active-artboard --output captures/artboard.jpg
paper screenshot --selected --output captures/selection.png
paper screenshot --artboard "Dashboard — Desktop" --output captures/dashboard.jpg
paper screenshot 1-2 --output captures/screenshot.jpg --scale 1
paper screenshot 1-2 --output captures/screenshot.jpg --file-id 01M0YQM4F9KY2YBG2MFCP1J27Q
```

After HTML writes, mutating `call`s, `batch`, and before `get_screenshot`
captures, the CLI waits 200ms so Paper can paint (`--settle 0` disables). The
first capture after a write can still be empty; there is no render-generation
signal in Paper's live catalog.

Supply exactly one target:

- `--selected` requires exactly one selected node.
- `--active-artboard` uses the single selected node's artboard, then falls back
  to the active page only when that page has exactly one artboard.
- `--artboard "<exact-name>"` matches one full artboard name without fuzzy
  matching.
- A positional node ID remains available when a known non-selection node is the
  intended target or automation already has its ID.

Ambiguous selections and artboard names fail without guessing. Errors list
human-readable names, not raw node IDs. Pass `--file-id` to keep selection,
artboard resolution, and capture scoped to the same Paper file.

If the path has no extension, the CLI infers one for supported image
formats. If the extension mismatches the returned MIME type, the CLI corrects
it (for example `shot.png` becomes `shot.jpg` for JPEG data), notes the final
path on stderr, and reports it in the JSON result. Parent directories are
created automatically. Existing files are protected by default:

```sh
# Fails if captures/screenshot.jpg already exists
paper screenshot 1-2 --output captures/screenshot.jpg

# Explicitly replace it
paper screenshot 1-2 --output captures/screenshot.jpg --force
```

On success, stdout contains concise JSON with the final path, MIME type, and
byte count.

## Choose an output mode

With no output option, responses remain structured JSON, preserving MCP text,
images, embedded resources, structured content, and annotations without loss:

```sh
paper call get_screenshot '{"nodeId":"1-2"}'
```

Use `--text` only when a tool returns text content:

```sh
paper call get_basic_info --text
```

The CLI rejects `--text` for images and other non-text MCP content so base64 is
not accidentally dumped to the terminal. Use `--output <path>` to decode one
image, `--raw` for the MCP envelope, or omit those options to print unwrapped
JSON.

Use compact JSON for scripts:

```sh
paper --compact call get_selection
```

Every process initializes a standards-compliant Streamable HTTP MCP session and
loads Paper's required `paper-mcp-instructions` guide once before the first
non-guide tool call. `inspect` and `batch` keep follow-up tools in that same
session.

## All MCP methods

`call` covers every Paper tool advertised by `tools/list`. The generic commands
can reach additional MCP capabilities if Paper advertises them in the future:

```sh
paper request prompts/list
paper request resources/read '{"uri":"paper://example"}'
paper notify notifications/cancelled '{"requestId":42,"reason":"cancelled"}'
```

Set a different endpoint with `--url` or `PAPER_MCP_URL`. Pass `--file-id` on
any command to pin file-scoped tools to one open Paper file:

```sh
PAPER_MCP_URL=http://127.0.0.1:29979/mcp paper status
paper --file-id 01M0YQM4F9KY2YBG2MFCP1J27Q call get_selection
```

Run `paper help` or `paper help call` for the complete command reference.

## Safety

The active Paper file is the target. Read-only tools inspect it, while tools
such as `write_html`, `update_styles`, and `delete_nodes` modify it immediately.
The CLI intentionally does not weaken or omit write capabilities; the calling
agent is responsible for confirming destructive actions and following Paper's
working-node lifecycle.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
```

## Releasing

Create a GitHub release for the intended tag and publish it as a prerelease. The
`Release binaries` workflow then:

1. Tests the tagged source.
2. Builds native Intel and ARM binaries for macOS, Linux, and Windows.
3. Packages each binary with this README and license.
4. Attaches all six archives and `SHA256SUMS` to the prerelease.
5. Promotes it to the normal/latest release only after every build and upload
   succeeds.

Release assets:

```text
paper-x86_64-apple-darwin.tar.gz
paper-aarch64-apple-darwin.tar.gz
paper-x86_64-unknown-linux-gnu.tar.gz
paper-aarch64-unknown-linux-gnu.tar.gz
paper-x86_64-pc-windows-msvc.zip
paper-aarch64-pc-windows-msvc.zip
SHA256SUMS
```

GitHub prereleases are already visible when the workflow starts. Promotion is
delayed until all assets exist, but the prerelease itself is not private during
the build.
