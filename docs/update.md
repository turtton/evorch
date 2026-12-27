# Updating evorch from the GUI

The Update tab replaces the running core and GUI with a build you name, after showing what the
swap will interrupt. This page covers what the tab offers, what it leaves alone, and how to keep
an update after it is done.

## Adding an update target

The tab needs one `core.restart.targets.<id>` table of the update kind (`argv`, `gui_suffix`,
`core_suffix`, optional `resolve_timeout_secs`). When there is none, the tab says so. The two
cases below are for Linux; a Mac writes its target by hand (see
[On a Mac with Apple Silicon](#on-a-mac-with-apple-silicon)).

- **Installed with Nix.** evorch looks at where the running GUI lives. If it is under
  `/nix/store`, the tab offers **Add Nix flake target…**. The form starts with
  `github:turtton/evorch` and the first `nix` it finds (`/run/current-system/sw/bin/nix`, the
  user and default profiles, `/usr/bin/nix`); both can be edited.
  - The package (`#evorch-gui-cef`) is added for you, so the flake field must not contain `#`.
  - The form shows what it will register before anything is saved: the **Update target (GUI and
    core)**, saved as `nix-flake`, which builds `<flake>#evorch-gui-cef`. A name that is taken
    gets a number (`nix-flake-2`, …). It is saved through the same settings save as the
    settings editor, so a change made elsewhere in the meantime is reported and nothing is
    overwritten.
- **Any other installation.** The tab says "Update needs Nix." and offers nothing: evorch does
  not guess how it was installed beyond that. Write the target by hand if you have your own way
  to build a matching GUI and core.

Update targets cannot be saved from the web; edit `config.toml` or use the GUI.

### On a Mac with Apple Silicon

Update works on Apple Silicon Macs (aarch64-darwin) as it does on Linux: the tab builds the
target, the core checks the new core before anything is stopped, the core stops cleanly, and the
new core and window start. Intel Macs have no Update.

- **No built-in target.** The flake has no macOS GUI package, so the tab does not offer
  **Add Nix flake target…** and says to add a target to the configuration instead. Write the
  update kind by hand, with an `argv` that builds a matching GUI and core for this Mac:

  ```toml
  [core.restart.targets.mac]
  argv = ["/path/to/your/build-script", "{out_link}"]
  gui_suffix = "bin/evorch-gui"
  core_suffix = "bin/evorch-core"
  ```

  The build prints the output directory; `gui_suffix` and `core_suffix` name the two
  executables below it. `{out_link}` is a path under `<config dir>/update/links/` that does not
  exist yet. To keep the result after the Update (see [Cleaning up](#cleaning-up)), the script
  creates a symbolic link to the output directory at that path, as `nix build --out-link` does;
  a script that only prints the directory works too, and leaves no link.
- **What is checked before the stop.** The new core is started once in a mode that only
  describes itself (its platform and the database versions it can open), so a core that macOS
  refuses to run (an invalid signature, a quarantined download) fails there, before anything
  stops. The new GUI is only checked as a file, as on Linux; a GUI that macOS refuses to run fails
  after the new core is up, and this window stays open and says so.
- **What a stop guarantees on macOS.** A clean stop confirms that every process that stayed in a
  tool's process group is gone, not that no process left its group
  ([ADR 0054](adr/0054-core-restart-stop-and-update-on-macos.md)), the same level as
  [the macOS sandbox](config/evorch-core.md#the-macos-sandbox-seatbelt).

## Restarting the core in place

The **Restart** tab restarts the core in place (a *hot* restart) with the build it is running
(the `current` target): the window stays open and the core takes over what was running. It has no
target choice; choosing which build to run is done on the **Update** tab. A restart into another
build of the core only is still available from the command line, with a restart target saved by
hand: `evorch core restart request --target <id>`.

**A hot restart works only when the new core speaks the same protocol version as the running
one.** A core of another version cannot take over the running one; use **Update** for that, which
stops the core cleanly and starts the new build cold.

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

Each successful Update leaves a link to its result under `<config dir>/update/links/` (a target
written by hand leaves one only when its script creates the `{out_link}` symbolic link). It keeps
the new build from being garbage collected, so the swap survives `nix-collect-garbage`. The next
Update removes the previous link. To drop the last one yourself, delete the link and then run
`nix-collect-garbage`; the link of an interrupted Update is left behind and can be deleted the
same way.
