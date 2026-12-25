# App icon in macOS's dark icon style

Branch: `dark-app-icon`, from `main` at `4f6e1c8403`.

## Problem

`AppIcon.icon` had one near-black pebble (`#17130F`) on a cream fill and nothing
specific to dark mode. When macOS shows dark icons (System Settings → Appearance),
it replaces the fill with its own near-black gradient but keeps the pebble, so the
icon was black on black. The official Suzuri 1.35.0 app has the same catalog and the
same problem.

## Change

In the dark style the pebble is now cream (`#EFE6D5`, the normal icon's background).
The normal and tinted styles are unchanged.

| File | Change |
| --- | --- |
| `crates/zed/resources/AppIcon.icon/Assets/pebble-dark.svg` | New: `pebble.svg` with a cream fill |
| `crates/zed/resources/AppIcon.icon/icon.json` | The pebble layer uses `pebble-dark.svg` for the dark appearance |
| `crates/zed/resources/AppIcon.car` | The compiled catalog that the app ships, with the same change |
| `script/suzuri-dark-app-icon.m` | New: makes that change to the catalog without Xcode |
| `script/bundle-mac` | One comment line pointing to the script |

`AppIcon.car` is what macOS reads; editing `AppIcon.icon` alone changes nothing until
the catalog is rebuilt.

## Reapplying after an update

- If Suzuri ships its own dark icon, take its files and drop this change.
- If `AppIcon.car` conflicts, take Suzuri's version, then run the commands at the top
  of `script/suzuri-dark-app-icon.m`. It stops with an error if the catalog no longer
  has the layout it expects.
- With full Xcode, run the `actool` command in `script/bundle-mac` instead. That has
  not been tried with the new `icon.json`, because this Mac has no Xcode.

## Checked

- macOS drew the old and new catalogs from throwaway app bundles with the dark icon
  style on: the old pebble is nearly invisible, the new one is clear.
- A record-by-record comparison of the two catalogs shows one added image and one
  changed reference, in the dark group. Every other record is identical.
- Not checked: a full Suzuri bundle built with the new catalog.
