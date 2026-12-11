# Federation: lanes on a cluster core

A local evorch core (the **local core**, which keeps the lead, your GitHub
credentials and your signing keys) can start lanes on another `evorch-core` that
runs on a cluster (the **cluster core**), so the lanes keep working while your PC
is off. The lead opens, instructs, answers and closes those lanes with its usual
lane tools; their notices arrive in its conversation like those of local lanes.
The design is [ADR 0050](../intents/evorch/decisions/0050-core-federation-for-cluster-lanes.md).

Federation is off by default. It needs a cluster core with
`[federation] accept_peers = true` and a registration in the local core's config.
Both sections are read only from the default and user config layers, so a project
file or an environment variable cannot enable federation or register a cluster.

What S2a does not include: `rebind`, a per-thread target override, a
`federation status` command, detach / revise / policy / verify / stop of a remote
lane (they return `federation_unsupported`), and pushing from the cluster. Real
cluster checks come after the cluster deployment (S1).

## Configuration

On the cluster core:

```toml
[federation]
accept_peers = true
```

On the local core, one `[[federation.clusters]]` table per cluster:

```toml
[[federation.clusters]]
name = "homelab"
kind = "kubectl"
kube_context = "admin@homelab"            # registration: (kube_context, namespace)
namespace = "evorch"
target = "statefulset/evorch-core"        # a locator, not part of the registration
container = "core"
remote_config_dir = "/data/evorch/config" # optional; passed as --config-dir
projects = [
  { local = "/home/me/src/evorch", remote = "<project id on the cluster core>", default = true },
]
```

- The unit you approve is `(kube_context, namespace)`. Inside it the cluster core,
  its pods and its provider login are trusted; there is no review of what is sent
  and no confirmation step. Changing only `target`, `container` or the config dir
  keeps queued work going; changing the context or namespace does not reroute it.
- The local core runs
  `kubectl --context C --namespace N exec -i TARGET -c CONTAINER -- evorch-core connect-stdio`
  and talks over its stdio. `kubectl` must be on the `PATH` of the local core.
- What is sent to the cluster: the brief, instructions, answers, close notes and
  identifiers. No snapshot, history or thread title is sent.
- `kind = "local"` (with `local_config_dir`) relays to a core on the same machine.
  It exists for tests and proves nothing about `kubectl` or pod isolation.
- A cluster name is unique; one `(kube_context, namespace)` is registered once; a
  local project has at most one `default = true` cluster.

## Which target a lane gets

`lane_open` has no target argument. When the lead opens a lane:

1. A `default = true` mapping whose `local` equals the lead's project root puts
   the lane on that cluster.
2. Otherwise the lane is local.

The choice is made once, when the intent is created. Asking again with the same
creation key returns the same lane, wherever it was placed, even if the config
changed. After the registration, no user action is needed for new threads.

A remote `lane_open` returns at once with `execution.state = "opening"`. The link
sends the open in the background and the lane becomes `open` when the cluster
answers. Operations on a remote lane (`lane_send`, `lane_close`, `lane_answer`)
return `queued` until the cluster has settled them.

## When a link stops

A binding (one registered cluster) stops, and stays stopped, when it cannot trust
what it reads: the cluster's instance id changed, its journal is shorter than what
was accepted, an accepted row differs, a row is missing, or a control envelope is
unreadable. For a stopped binding nothing is sent or retried again; notices
already accepted are still delivered, and other bindings keep running. A row whose
body alone is unreadable is set aside and reported without stopping anything.

The lead sees this in two places:

- a `binding_halted` notice, once per lead and binding, which wakes the lead;
- the `execution` object of every remote entry in `lane_list`:

| Field | Meaning |
|---|---|
| `cluster`, `state` | the cluster name and the lane state (`opening`, `open`, `closed`, `ended`, `open_failed`, `lost`) |
| `pending_ops` | queued operations that will be sent |
| `not_sent_ops` | operations of a stopped binding that never left; they will not be sent |
| `unknown_ops` | operations that were attempted when the binding stopped; the cluster may or may not have applied them |
| `halted`, `halted_detail` | the stop reason (for example `instance_mismatch`) and its detail |
| `quarantined` | notices set aside because their body was unreadable |

A tool call on a stopped binding says so: an operation queued before the stop
reads `not_sent` (or `unknown`) when asked about again, and a new operation or a
new open on that cluster is refused with `binding_halted`. `lane_list` entries
stay readable.

## After restoring a cluster core's database

A cluster core whose database is restored from a backup may have forgotten
notices the local core already accepted. Declare the restore before the core
serves anything:

1. Stop the cluster core.
2. Restore the database.
3. Run `evorch-core federation rotate-instance [--config-dir DIR]` against the
   restored config. It takes the launch guard, so it fails while a core runs. It
   writes a new federation instance id.
4. Start the cluster core.

Operations that were sent before the restore and arrive late are refused because
they name the old instance id. The local core sees the new id and stops that
binding with `instance_mismatch`; its pending operations show as `not_sent` or
`unknown`, as above.

**`rebind` is not implemented in S2a.** A stopped binding stays stopped; its lanes
stay visible but no new lane can be opened on that cluster until a later change
adds a way out. A restore that is not declared with `rotate-instance` is not
covered: if the restored journal happens to reach the old head with a matching
anchor, nothing is detected.
