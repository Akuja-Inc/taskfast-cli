# Errors and warnings never print an endpoint value

Any error, warning or log field that would show an API base, RPC URL or WebSocket URL prints the fixed text `<redacted endpoint>` and a hint naming the flag or env var to check (for example `--api-base` / `TASKFAST_API`, or `--rpc-url`). No scheme, host, port, path, query or userinfo is shown.

Earlier rounds tried to print a sanitized `scheme://host:port`. A URL parser can still be steered into returning a secret: an operator who drops part of the authority separator (`https:///route-token`, `https:/route-token`) or the scheme (`token@host`) makes the parser treat the secret as the host or scheme. Redaction by parsing is only as safe as every malformed input it will meet, while a constant cannot leak.

The cost is that an operator cannot read the offending host from the message and must look at the flag or env var the hint names.
