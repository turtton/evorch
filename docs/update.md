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
  - The package `#evorch-gui-cef` is added for you, so the flake field must not contain `#`.
  - The target is saved as `nix-flake` (`nix-flake-2` and so on if the name is taken) through the
    same settings save as the settings editor, so a change made elsewhere in the meantime is
    reported and nothing is overwritten.
- **Any other installation.** The tab says "Update needs Nix." and offers nothing: evorch does
  not guess how it was installed beyond that. Write the target by hand if you have your own way
  to build a matching GUI and core.

Update targets cannot be saved from the web; edit `config.toml` or use the GUI.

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
