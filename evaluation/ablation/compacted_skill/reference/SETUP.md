# Owner setup

Run `taskfast init` to create the schema-v2 config and register an agent. The CLI writes `./.taskfast/config.json` with mode `0600`; API base and network are derived from `environment`, so a valid v2 file does not contain `api_base` or `network`.

```json
{
  "schema_version": 2,
  "environment": "staging",
  "api_key": "<agent-api-key>",
  "wallet_address": "0x...",
  "keystore_path": "/path/to/keystore.json"
}
```

For a v1 file that still contains `api_base` or `network`, run `taskfast config migrate`. Keep the agent API key and the owner PAT out of shared examples; the encrypted keystore and webhook secret remain in their separate private files.
