# Optional local-model consultation

Shipyard can ask an OpenAI-compatible local endpoint for advisory JSON. It is
disabled unless a use is explicitly configured.

```toml
[local_model]
endpoint = "http://127.0.0.1:11234/v1"
model = "Qwen4-35B-A3B"
timeout_ms = 5000

[local_model.uses]
pre_review = "off"
log_summary = "off"
alert_dedupe = "off"
severity_tiebreak = "off"
backlog_overlap = "off"
```

Candidate uses are a pre-review first pass, failure-log summaries for repair
lanes, relay alert deduplication, red-lane severity tie-breaks, and backlog
overlap tags. `shipyard consult --use pre_review --prompt '...'` performs one
read-only consultation. Health checks, requests, answers, latency, and
abstentions are appended as JSONL under the Shipyard state directory.

Replaying 60 pull request heads that drew a reviewer HOLD, and 30 clean heads, through a local Qwen4-35B-A3B model reproduced none of the reviewer's findings (0/60 head recall, against 38% for the default agent), so `pre_review` stays `off`; no use is switched on until its own replay clears a preregistered bar.

The provider never gates, merges, retries, or posts. A disabled use, endpoint
failure, timeout, invalid response, or missing schema-constrained answer yields
the same explicit abstention shape.

The endpoint must be a plain `http://` loopback address (`127.0.0.1`, `localhost` or `[::1]`); any other host abstains without a request, so a repository config cannot redirect prompts off the machine.
