# Live mode: GitHub webhooks

`shipyard daemon` can receive GitHub webhooks through a Tailscale Funnel, so
that waits react to an event instead of the next poll. It is off by default, and
everything works without it: waits poll GitHub.

## Not ready to enable

Do not set `[daemon] public_ingress = true` yet. This is finished first:

- **Events only wake the daemon.** It asks GitHub before it changes a ship
  record, and accepts events only for repositories it watches.
- **No waiting on the daemon loop.** Archiving a finished pull request must not
  wait for a validation that is still running.
- **Handle a missing event header.** A delivery is remembered only once it
  decodes as the event it names.
- **Match the job before archiving.** A record that belongs to a newer ship of
  the same commit is kept.
- **Renamed repositories.** Events must keep arriving under the new name.
- **Tests for the whole path** from a received event to an archived record.
- **One recorded public route.** The daemon must never replace or remove a
  Tailscale route that it did not create, and must remove its own after a crash.

After that, setup, status, test and off commands follow, and this page will say
how to turn webhooks on.
