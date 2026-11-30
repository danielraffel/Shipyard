# Using Shipyard with Cirrus Orchard

Teams that run [Cirrus Orchard](https://github.com/cirruslabs/orchard) do not
need to switch to TartCI to use most of Shipyard.

Orchard places Tart VMs on worker hosts. It does not register GitHub runners,
assign jobs, or gate merges. If the VMs Orchard places run GitHub Actions
self-hosted runners, GitHub still assigns the jobs, and Shipyard acts on what
GitHub reports.

## What works without TartCI

These read GitHub check runs, pull requests, workflow runs and the runner API.
They do not read TartCI state.

- `shipyard wait`: waits on a release, pull request, run or job.
- `shipyard pr` and `shipyard ship`: open the pull request and follow it to the
  landing path. `shipyard pr` also checks that each self-hosted label set in the
  required workflows is advertised by a registered runner or a TartCI host
  attestation. Without attestations it relies on registered runners alone. If
  your runners register only for the length of a job, set
  `[landability] enabled = false` to turn that check off.
- The merge steward and exact-head admission: classify pull requests from their
  checks and an exact-head review verdict, then enqueue or merge the approved
  head. Capacity preemption is opt-in and reads workflow runs and jobs.
- `shipyard runner watch` and `shipyard runner status`: compare the GitHub
  runner API with the `Runner.Worker` processes on the host where the command
  runs, and can cancel stale queued runs. Run it inside the VM or on the host
  that owns the runner process.
- Failure classification and infra reruns: `shipyard diagnose` and the steward's
  `--infra-rerun` work from job conclusions, annotations and runner names on the
  workflow run.
- `shipyard metrics`: the pull request scorecard (`tools/metrics/pr_metrics.py`)
  and `metrics import github` read GitHub only.

## What needs TartCI

These depend on TartCI's host state or on the VM lifecycle it manages. They do
not apply to an Orchard fleet.

- Capacity leases, the gate reserve and fair share between lanes.
- ccache layers promoted on green.
- Fleet self-update, and the fleet status and fleet update commands that read
  `tartci doctor` output and host attestations.
- `shipyard metrics import tartci` and the fleet-capacity importer.

Orchard has its own scheduler, worker limits and upgrade path. Shipyard does
not manage them.

## Do not run both on one host

Do not run a TartCI pool and Orchard workers on the same host. Both place Tart
VMs against the same CPU, memory and Apple's limit of two macOS VMs per host,
and neither sees the other's VMs.

Our own fleet ran Orchard as a shadow scheduler and stopped using it, because
GitHub already chooses which queued job lands on a runner, and a second
placement layer claimed the same capacity without controlling that choice.
TartCI's note is in its
[reference](https://github.com/danielraffel/tartci/blob/main/docs/reference.md).
That is why the managed fleet keeps one scheduler. Your fleet can use Orchard.
