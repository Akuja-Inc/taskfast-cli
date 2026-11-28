# Errors and warnings never print an endpoint value

Every error, warning and log field the CLI itself formats from an API base, RPC URL or WebSocket URL prints the fixed text `<redacted endpoint>` and a hint naming the flag or env var to check (for example `--api-base` / `TASKFAST_API`, or `--rpc-url`). No scheme, host, port, path, query or userinfo is shown.

Earlier rounds tried to print a sanitized `scheme://host:port`. A URL parser can still be steered into returning a secret: an operator who drops part of the authority separator (`https:///route-token`, `https:/route-token`) or the scheme (`token@host`) makes the parser treat the secret as the host or scheme. Redaction by parsing is only as safe as every malformed input it will meet, while a constant cannot leak.

The cost is that an operator cannot read the offending host from the message and must look at the flag or env var the hint names.

Covered: the `security_warnings` message, the stream unsupported-scheme and invalid-ws-url errors (checked before any connection, with the request built once), the endpoint guard, the `tempo_rpc_url` refusals, the network-config, missing-network, chain-id and off-host RPC errors, the `ping` 404 diagnosis, the `init` refusal note and funding warning (which no longer looks up or prints an RPC URL), and the submission-fee signing line. Transport errors from the TaskFast API client, `ping`, `events schema`, the JSON-RPC client and the faucet client drop the request URL with `reqwest::Error::without_url`. The log targets `tungstenite`, `tokio_tungstenite`, `hyper`, `hyper_util`, `h2`, `reqwest` and `rustls` are removed by a filter layer that no `--verbose` directive can override, because the WebSocket handshake log contains the API key.

Not covered: the `base_url` field that `ping` returns as data (the operator's own value), the server-provided Terms of Service URL shown by `init`, and `Display` of the client library's error types for callers that use them without the CLI.
