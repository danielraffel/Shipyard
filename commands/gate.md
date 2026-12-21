# Gate queue

`shipyard gate submit --repo OWNER/REPO --gate NAME` records a committed
head in the durable state queue and publishes `refs/shipyard/pending/<ticket>`.
Use `--priority mq|approved-repair|repair|new`, `--notify SURFACE`, or
`--result-file PATH` for completion delivery.

Inspect a ticket with `shipyard gate status <ticket>`, wait with
`shipyard gate wait <ticket>`, and cancel queued work with
`shipyard gate cancel <ticket>`.
