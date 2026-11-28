# Errors and warnings never print an endpoint value

Every error, warning and log field the CLI itself formats from an API base, RPC URL or WebSocket URL prints the fixed text `<redacted endpoint>` and a hint naming the flag or env var to check (for example `--api-base` / `TASKFAST_API`, or `--rpc-url`). No scheme, host, port, path, query or userinfo is shown.

Earlier rounds tried to print a sanitized `scheme://host:port`. A URL parser can still be steered into returning a secret: an operator who drops part of the authority separator (`https:///route-token`, `https:/route-token`) or the scheme (`token@host`) makes the parser treat the secret as the host or scheme. Redaction by parsing is only as safe as every malformed input it will meet, while a constant cannot leak.

The cost is that an operator cannot read the offending host from the message and must look at the flag or env var the hint names.

Covered: the `security_warnings` message, the stream unsupported-scheme and invalid-ws-url errors, the endpoint guard, the `tempo_rpc_url` refusals, the network-config, chain-id and off-host RPC errors, the `init` refusal note, the submission-fee signing line, and transport errors from the TaskFast API client (the request URL is stripped with `reqwest::Error::without_url`). The WebSocket handshake log of `tungstenite` is switched off in both log formats because it contains the API key.

Not covered: error text produced inside dependencies for JSON-RPC calls (for example a node connection failure raised by the RPC client), and the server-provided Terms of Service URL shown by `init`.
