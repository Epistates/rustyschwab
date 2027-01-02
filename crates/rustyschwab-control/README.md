# rustyschwab-control

Shared control plane for `rustyschwab-mcp`, `rustyschwab-console`, and
`rustyschwab-dash`, without pulling in the MCP server, HTTP transport,
authentication, or schema generation stack.

Modules:

- `policy`: per-principal authorization, exposure accounting, and intent digests
- `delegation`: operator-granted runtime approval modes and ceilings
- `guardrails`: symbol lists, price collars, and daily trading budgets
- `backend`: unified live Schwab and paper execution backend
- `approvals`: sanitized human-readable descriptions and renderings of intents
- `contract`: transport-agnostic failure codes, dispositions, and `ToolFailure`
- `dispatch`: dispatch evidence encoding/parsing and rationale validation
- `redact`: unconditional credential/identity removal and account masking
- `text`: terminal/display sanitization for untrusted strings
