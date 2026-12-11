# Updating evorch from the GUI

The Update tab replaces the running core and GUI with a build you name, after showing what the
swap will interrupt. This page covers what the tab offers, what it leaves alone, and how to keep
an update after it is done.

## Adding an update target

The tab needs one `core.restart.targets.<id>` table of the update kind (`argv`, `gui_suffix`,
`core_suffix`, optional `resolve_timeout_secs`). When there is none, the tab says so.

- **Installed with Nix.** evorch looks at where the running GUI lives. If it is under
  `/nix/store`, the tab offers **Add Nix flake target…**. The form starts with
  `github:turtton/evorch` and the first `nix` it finds (`/run/current-system/sw/bin/nix`, the
  user and default profiles, `/usr/bin/nix`); both can be edited.
  - The package (`#evorch-gui-cef`, or `#evorch` when only the restart target is chosen) is added for you, so the flake field must not contain `#`.
  - The form lists what it will register before anything is saved, with a checkbox each; both
    are on by default and at least one is needed:
    - **Update target (GUI and core)**, saved as `nix-flake`: builds `<flake>#evorch-gui-cef`.
    - **Restart target (core only)**, saved as `nix-core`: builds `<flake>#evorch` with
      `nix build --no-link --print-out-paths` and starts `bin/evorch-core` of it. It is used from
      the **Restart** tab of the same dialog (see below).
  - A name that is taken gets a number (`nix-flake-2`, `nix-core-2`, …). Both are saved in one
    step through the same settings save as the settings editor, so a change made elsewhere in
    the meantime is reported and nothing is overwritten.
- **Any other installation.** The tab says "Update needs Nix." and offers nothing: evorch does
  not guess how it was installed beyond that. Write the target by hand if you have your own way
  to build a matching GUI and core.

Update targets cannot be saved from the web; edit `config.toml` or use the GUI.

## Restart with a new core only

The **Restart** tab restarts the core in place (a *hot* restart) from the build a restart target
names: the window stays open and the core takes over what was running. The `nix-core` target
above builds the `evorch` package, which holds the core and the `evorch-js-worker` that `run_js` needs
beside it, but no GUI, so it is much quicker than a whole GUI. (`#evorch-core` alone has no worker.)

**A hot restart works only when the new core speaks the same protocol version as the running
one.** A core of another version cannot take over the running one; use **Update** for that, which
stops the core cleanly and starts the new build cold. The window of a restarted core is still the
old build.

## It is a one-time swap

The new build runs because the Update tab started it. Nothing about how evorch starts changes:
the installed launcher still starts the installed build, and a core that is not running is
started by the installed GUI. To keep the new version, update what you installed it with:

| Installed with | Update by |
|---|---|
| `nix profile` | `nix profile upgrade` (or remove and install again) |
| NixOS | update the flake input and `nixos-rebuild switch` |
| home-manager | update the flake input and `home-manager switch` |

## Starting an older build afterwards

If you start a build an Update replaced, and the build the Update started still exists, the GUI
shows a banner and a line in the Update tab pointing at it. **Open new build** starts it; nothing
is started for you, and the core that starts automatically is still the one beside the GUI you
opened. The record is `<config dir>/update/last.json`. It keeps the build the chain started from
and the most recent ones, so updating many times without updating your profile still points the
original build at the newest one. Builds in the middle of a long chain are not named. It shows
nothing when the newer build has been garbage collected, or for a build the chain never started
from.

## Cleaning up

Each successful Update leaves a link to its result under `<config dir>/update/links/`. It keeps
the new build from being garbage collected, so the swap survives `nix-collect-garbage`. The next
Update removes the previous link. To drop the last one yourself, delete the link and then run
`nix-collect-garbage`; the link of an interrupted Update is left behind and can be deleted the
same way.
