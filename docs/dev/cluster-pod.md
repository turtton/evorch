# The evorch core in a cluster pod (S1)

> **Status (2026-12-26): paused and archived.** The procedure on this page is paused for the same reason as the cluster-lane path: the local homelab k8s cluster cannot currently handle Rust builds. The PoC cluster resources are being removed. See [cloud-sandbox-research.md](cloud-sandbox-research.md) §12.

One evorch core runs in a StatefulSet pod on a Kubernetes cluster, with its Web UI
reachable over Tailscale. This page covers the **image**; the manifests live in
`turtton/infra` (`clusters/main/apps/evorch/`) and the runbook sections are added
with that change.

## The image

`nix build .#evorch-pod-image` (x86_64-linux) builds an **OCI image layout**
(`oci-layout`, `index.json`, `blobs/sha256/`) from `nix/pod-image.nix`. The build
fails unless the layout is well formed: the media types are OCI, every blob's name
is its sha256, and the config has the expected `User`, `Env` and `Cmd`.

- The image runs as uid 1000 and carries a whole `/nix/store` closure: the core
  (`evorch`, `evorch-js-worker`, the process guard), the pinned Agent SDK bridge,
  `nix`, `git`, `jq`, `curl`, `socat` (bubblewrap comes through the core wrapper's `PATH`) and the `evorch-pod-*`
  scripts in `/bin` (sources in `nix/pod/`, checked with shellcheck at build time).
- There is no `evorch` on `PATH`. `evorch-pod-cli` runs a **copy** of the CLI whose
  neighbouring `evorch-core` is a stub that only says the core belongs to the
  StatefulSet, so a CLI call can never start a second core. Always call the CLI as
  `evorch-pod-cli … --user-config ~/.config/evorch`. `evorch-pod-cli inspect …` and
  `maintenance …` run the `evorch-offline` linked beside the copy (it stays in the
  core's store, with its process guard bundle). The wrapper does not wait for the core
  before these local tools (`inspect`, `benchmark`, `eval clean`, `maintenance` except
  `backfill-events`), because database maintenance needs the core to be stopped; every
  other command still refuses a core that is not ready.
- No Nix daemon and no socket are installed. `/etc/nix/nix.conf` has
  `sandbox = false` and `build-users-group =` (single-user Nix on a volume owned by
  uid 1000); the lane's isolated shell sees `/nix` read-only.

Publish with the `pod-image` workflow (`workflow_dispatch`, `main` only). It pushes
`ghcr.io/turtton/evorch-pod:sha-<commit>` with `skopeo copy --preserve-digests`,
checks that the pushed manifest digest equals the built one, and prints
`ghcr.io/turtton/evorch-pod@sha256:<digest>`. The pod pulls **by that digest**.
The package must be public (no `imagePullSecrets`).

### Startup contract

| step | what it does |
|---|---|
| `volume-owner` (init, uid 0) | makes the root of each volume `1000:1000 0755`, not recursively |
| `nix-seed` (init, uid 1000) | `evorch-pod-seed`: copies the closure from the image into the `/nix` volume, registers it with `nix-store --load-db`, verifies every path with `--verify-path`, links GC roots, and only then writes `/nix/var/evorch/verified/<generation>`. The home volume part (config dir `0700`, `config.toml` from the seed, anonymous clone of `~/src/evorch`, state dir) always runs and creates only what is missing. |
| (no init for the dev shell) | the dev shell environment for lanes is **not** published at start; see "Preparing the dev shell". The image still carries `evorch-pod-devenv-warm`, which is unused by the manifests |
| `core`, `aux` | refuse to start without the marker of this image generation (`pod_gate`); the marker is never created by hand |

`core` starts `evorch-core --config-dir ~/.config/evorch --web --foreground`
under `tini -g` (a stop signal reaches the whole group; the exit status is the core's),
so that the orphans of the Agent SDK sessions (bubblewrap outlives its parent) are
reaped by an init and do not pile up as zombies. This did **not** make the clean stop
with a live SDK session finish (see "Known limits"). `evorch-pod-cli` sets `EVORCH_CLI_NO_START=1`: the CLI only connects to a
running core and, when none answers, fails without taking the launch lock, reading
or writing the crash ledger or removing a socket, so it cannot get in the way of the
core's own start. (The stub `evorch-core` beside the copied CLI stays as a second
barrier.) The seed puts `/nix/store` back to `0755` on every start, including the
fast path, and fails the pod when the store database cannot be checked.
`/nix/store` must stay `0755` and owned by uid 1000: the CLI refuses a sibling core
binary below a directory others can write.

### Setup

`kubectl exec -it evorch-0 -c aux -- evorch-pod-setup` (repeatable):

1. checks that the core is ready and that Extra Usage is off for the account;
2. login with the pinned Claude Code in this pod (you open the URL on your own
   device). The finished `.credentials.json` is moved into the SDK store with one
   `rename` from a scratch directory *outside* the store. Before that, the config is
   read as TOML by Nix (`builtins.fromTOML`, so comments, inline tables and quoted
   keys give the real values) and the login is accepted only if either there is no
   `[providers.claude]`, no other profile uses the store and the store is empty
   (first login), or `[providers.claude]` is a live SDK profile whose `store` and
   `expected_account` are exactly this store and this account. Anything else (an
   unreadable or invalid config, `include`, an explicit `backend`, a store shared
   with another profile, credentials without a profile) aborts and changes nothing.
   The profile is written first, the credentials last;
3. writes the `[providers.claude]` profile (`sdk_live`) and one route per role; an
   existing profile only gets its bundle path and the missing routes, and the new
   file is read back before it replaces the config;
4. `core stop` (waits for the seal confirmation), then waits for the restarted core;
5. creates the first thread the way the Web UI sends a message: `send_chat` with a new
   thread id on the project of `~/src/evorch` (the core registers its working
   directory at start). `evorch-pod-cli run` is not used: a CLI run ends when it
   returns, which releases the Agent SDK session of the run, and the thread then
   cannot be continued from the Web. The thread id and the submission id are written
   to `bootstrap.attempt` and synced before the first send. The core applies a
   submission id once and answers a repeat with `already_applied`, so a send whose
   outcome is unknown is sent again with the same ids. When the core refuses it for
   good, setup stops with the ids kept. A `bootstrap.pending` left by an earlier version
   of the script (which used the CLI) is not migrated: setup stops without sending and
   says what to do (record the thread if it exists, or remove the file).

### Updating the image

1. Run the `pod-image` workflow on `main` and take the digest it reports.
2. In turtton/infra, replace the digest of the four containers in
   `clusters/main/apps/evorch/statefulset.yaml` (only that). Merging it recreates
   `evorch-0`; the volumes stay. The new core then does not adopt the clean stop of the
   old one when the build changed the storage version: the log says
   `cold startup did not adopt clean stop seal reason_kind="storage_version mismatch"`.
   That is the boundary of the update, not a fault.
3. **Replace the bridge path and restart the core**, as soon as the pod is 2/2. The
   `bundle` of `[providers.claude].sdk_live` in `~/.config/evorch/config.toml` still
   names the bridge of the old image, and every SDK session fails with
   `the bridge bundle speaks protocol N but this core speaks protocol M` until it is
   replaced:

   ```sh
   kubectl -n evorch exec -it evorch-0 -c aux -- bash
   cd ~/.config/evorch && cp -p config.toml config.toml.pre-bundle-update
   evorch-pod-setup configure "$(sed -n 's/.*expected_account = "\([^"]*\)".*/\1/p' config.toml)"
   evorch-pod-setup restart-core
   ```

   `configure` takes the new path from `$EVORCH_SDK_BRIDGE`, changes nothing but that
   one `bundle = "…"` value (and refuses when more would change), and does not touch the
   credentials. Nothing does this by itself (#1738).

## Preparing the dev shell

**Not verified end to end.** The first attempt, run as an init container, was stopped
before it finished (see "What is not verified"), so the steps below come from the
script (`.agents/skills/sandbox-build/scripts/with-dev-env.sh`) and from what was
measured, not from a complete run.

A lane's isolated shell has a read-only `/nix` and no network, so `with-dev-env.sh`
there can only **use** an environment that was published earlier
(`/nix/var/evorch/devenv/<key>.sh`, `<key>` from `flake.nix`, `flake.lock` and
`rust-toolchain.toml`). Without it the lane is told to ask for an unsandboxed shell and
run `with-dev-env.sh --publish`. Publish it by hand when it is first needed and after
those files change:

1. **Pick a quiet time.** The node also carries database volumes (`forgejo-db-1` was
   on it during the tests); the publish is I/O heavy and must not run next to a busy
   database. Look at the node first (replace `<node>` with the node of `evorch-0`, from
   `kubectl -n evorch get pod evorch-0 -o wide`):
   `kubectl get --raw /api/v1/nodes/<node>/proxy/stats/summary | jq '.node | {mem_full10: .memory.psi.full.avg10, io_full10: .io.psi.full.avg10}'`
2. **Run it in the `core` container**, not `aux` (`aux` has a 512Mi limit; `core` has
   7Gi, which lanes' unsandboxed shells share):

   ```sh
   kubectl -n evorch exec -it evorch-0 -c core -- \
     env NIX_CONFIG=$'max-jobs = 1\ncores = 2' \
     bash -c 'cd ~/src/evorch && git pull --ff-only && .agents/skills/sandbox-build/scripts/with-dev-env.sh --publish'
   ```

   `max-jobs = 1` and `cores = 2` keep the builds to one at a time.
3. **Watch it** from a second terminal with the command in step 1 every few seconds.
   Stop it when `mem_full10` is above 5, or `io_full10` stays above 20 for a minute:
   `kubectl -n evorch exec evorch-0 -c core -- pkill -x nix`. Stop and look at the
   volumes (`kubectl -n longhorn-system get volumes.longhorn.io`) if anything is not
   `healthy`.
4. **Check:** `kubectl -n evorch exec evorch-0 -c core -- ls -l /nix/var/evorch/devenv/`
   shows `<key>.sh`, and `with-dev-env.sh cargo --version` works in a lane's isolated
   shell.

Measured while trying it as an init container on `toliworker-3` (see
`docs/dev/cloud-sandbox-research.md` §12.7): the closure is about 5.15 GiB
(5,524,740,760 B, 299 paths) and the nix evaluation alone needs about 2 GB of
memory. A **2Gi** limit was OOM-killed and the node came under memory pressure;
**6Gi** removed the memory problem (memory PSI stayed 0) but the writes drove the
node's `io full avg10` to 40–50% for more than a minute, so the run was stopped. Use
a memory limit of about 6Gi, `max-jobs = 1`, `cores = 2`, and avoid a node that has
database volumes busy at that time.

### What is not verified

- That the publish **completes**, how long it takes and how much I/O it needs in total.
- That the manual procedure above works as written.

Tracked in #1737 (candidates: push the
closure to attic beforehand, use a dedicated node, limit the I/O).

## Known limits

- **A clean stop with a live SDK session does not finish** (#1763): `evorch-pod-cli core
  stop --yes`, and so also `kubectl delete pod` and a node drain, leave the core in the
  `reap` stage until the watchdog ends it (about 85 s), nothing is sealed, and the next
  core reports `needs attention` with one more run "without committed capture
  evidence". The cause is a zombie of the core itself (the guard's launch helper of an
  idle SDK session), which `tini` cannot reap. With no live SDK session the stop seals
  in about 100 ms. Until the product is fixed, expect lanes that were running at a pod
  deletion not to resume by themselves.
- A lane cannot be stopped from the Web API: `stop_chat` is refused for a lane whose
  root waits for the user, `stop_run` says the agent is not active, and `close_lane`
  (discard) only closes its ledger entry; the running worker goes on.
- After an image update the bridge path in `config.toml` must be replaced (see
  "Updating the image").
- A client started by the shell tools of a lane (`network`, `unsandboxed`) can reach
  the loopback Web API and the pod's port 8080, as on a local machine.
- `EVORCH_CLI_NO_START=1` makes the CLI connect-only (a small change in
  `crates/evorch/src/cli/core_client.rs`; the default behaviour of the CLI, the core
  and the launcher is unchanged). It is set only by `evorch-pod-cli`.

## Sizes (measured on the build of the merged tree)

| | |
|---|---|
| OCI layers, compressed | 525 MiB (549,996,084 B; 64 layers) |
| `/nix/store` closure of the image (NAR) | 1.30 GiB (1,399,287,480 B; 232 paths) |
| dev shell closure (`devShells.default.inputDerivation`, `nix path-info -S`; 299 paths) | 5.15 GiB (5,524,740,760 B) |

## Tests

- `scripts/tests/test_pod_seed.sh` — seed fixtures: first run, fast path, kill in the
  middle of a copy, kill after `load-db`, a modified registered path, an unregistered
  path, an unverifiable registration, an empty home volume with a verified store, a
  kill right after the marker, an unreadable store database, a `0775` store.
- `scripts/tests/test_pod_setup.sh` — account check (also next to other profiles), a
  kill before the credentials rename, store contents, config, and the
  first thread (`send_chat` against a mock of the Web API: a lost reply, a refusal,
  no project).
- `scripts/tests/test_pod_init.sh` — the core script under `tini` in a PID namespace: an
  orphan is reaped (and stays a zombie without the init), the exit status, SIGTERM.
- `scripts/tests/test_pod_cli_stub.sh` — the stub client with the real binaries
  (needs `EVORCH_POD_TEST_CLIENT`, `EVORCH_POD_TEST_CORE` and a `tini`, and a host that sees
  root-owned store paths as root).
