Use `mcp_server_search` unless given an exact ID or `@server` reference; retrieve the canonical ID directly with `mcp_server_get`. Get safe metadata before `mcp_call`; current surface and retrieved context must identify a callable server/tool pair. Lookup grants no tools, starts no transport, clears no blacklist; empty guidance is valid.

Derive arguments from evidence. If ambiguous, proceed without MCP. After timeout/protocol failure require new evidence before retrying.
