# JSON-RPC calls clear the trace request id and never record one

The trace line joins to a server log through the `x-request-id` of the last TaskFast API call. JSON-RPC calls, whether through the deployment's `/rpc/{network}` proxy or to a direct RPC URL, used to leave that id alone, so a chain failure could carry the id of an earlier REST call.

`TempoRpcClient` now clears the stored id before every RPC request and never reads a response header into it. A chain failure therefore has no request id rather than a wrong one. Non-RPC TaskFast API calls record and clear exactly as before.

No reviewed document says the proxy sends `x-request-id`, so recording it would assume server behavior. If the server team confirms the proxy sends one, a later change can record the proxy's id (only for same-origin proxy URLs, never for a direct RPC host). The cost of this choice is that a command that makes a REST call and then an RPC call loses the REST call's id in its trace.

An RPC call clears the earlier correlation id and adds none. The stdout envelope's `correlation_id` comes from the same slot, so it is absent when the last call was an RPC call; a later REST response (for example in `post`) can still set one.

Decided by the operator on #270 (D4, option 3).
